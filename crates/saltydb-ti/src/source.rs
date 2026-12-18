//! Data sources of the Metadata and Data procedures: delimited or
//! fixed-width text files, cube views and dimension subsets.

use std::collections::HashMap;
use std::sync::Arc;

use super::parse::Program;
use super::process::{DataSource, Process, VarKind};
use super::run::{axis_members, Env, Val};
use saltydb_core::cube::Cube;
use saltydb_core::dimension::{ElementId, ElementType};
use saltydb_core::mdx::eval::MAX_SET_TUPLES;
use saltydb_core::model::Model;
use saltydb_core::value::CellValue;
use saltydb_core::view::ViewExtract;

/// One record of a data source.
pub(crate) struct Record {
    /// Line (files) or record number.
    pub line: usize,
    pub data: RecordData,
}

pub(crate) enum RecordData {
    /// Field values by position.
    Fields(Vec<Field>),
    /// Unquoted delimited or fixed-width ASCII line stored in a single `String`
    /// with `(start, end)` byte slices per column, avoiding per-column heap
    /// allocations (especially for ignored/unreferenced columns).
    Sliced { raw: String, spans: Vec<(u32, u32)> },
}

impl RecordData {
    pub(crate) fn format_log_fields(&self) -> String {
        match self {
            RecordData::Fields(fields) => {
                fields.iter().map(|x| format!("\"{}\"", x.text())).collect::<Vec<_>>().join(",")
            }
            RecordData::Sliced { raw, spans } => spans
                .iter()
                .map(|&(s, e)| format!("\"{}\"", &raw[s as usize..e as usize]))
                .collect::<Vec<_>>()
                .join(","),
        }
    }

    pub(crate) fn into_cell_values(self) -> Vec<CellValue> {
        match self {
            RecordData::Fields(fields) => fields
                .into_iter()
                .map(|v| match v {
                    Field::Text(t) => CellValue::String(t),
                    Field::Number(n) => CellValue::Number(n),
                })
                .collect(),
            RecordData::Sliced { raw, spans } => {
                spans.into_iter().map(|(s, e)| CellValue::String(raw[s as usize..e as usize].to_string())).collect()
            }
        }
    }
}

impl Field {
    /// The field as the error log shows it.
    pub(crate) fn text(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Field::Text(t) => t.as_str().into(),
            Field::Number(n) => super::run::format_number(*n).into(),
        }
    }
}

pub(crate) enum Field {
    /// Text that numeric variables convert with the file's separators.
    Text(String),
    Number(f64),
}

/// Sets the implicit data source variables from the definition.
pub(crate) fn init_variables(vars: &mut [Val], program: &Program, ds: &DataSource) {
    let mut set = |name: &str, v: Val| {
        if let Some(i) = program.slot(name) {
            vars[i] = v;
        }
    };
    let text = |k: &str, default: &str| ds.text(k).unwrap_or_else(|| default.to_string());
    set("DatasourceType", Val::Str(if ds.is_none() { "NULL".into() } else { ds.kind.clone() }));
    set("DatasourceNameForServer", Val::Str(text("dataSourceNameForServer", "")));
    set("DatasourceNameForClient", Val::Str(text("dataSourceNameForClient", "")));
    set("DatasourceASCIIDelimiter", Val::Str(text("asciiDelimiterChar", ",")));
    set("DatasourceASCIIQuoteCharacter", Val::Str(text("asciiQuoteCharacter", "\"")));
    set("DatasourceASCIIDecimalSeparator", Val::Str(text("asciiDecimalSeparator", ".")));
    set("DatasourceASCIIThousandSeparator", Val::Str(text("asciiThousandSeparator", ",")));
    set("DatasourceASCIIHeaderRecords", Val::Num(ds.number("asciiHeaderRecords").unwrap_or(0.0)));
    set("DatasourceCubeview", Val::Str(text("view", "")));
    set("DatasourceDimensionSubset", Val::Str(text("subset", "")));
    set("DatasourceUsername", Val::Str(text("userName", "")));
    // (Opened where it was sealed as it was stored; left sealed where this
    // server cannot open it, for `open` to say so.)
    let password = text("password", "");
    set("DatasourcePassword", Val::Str(saltydb_core::secrets::open(&password).unwrap_or(password)));
    set("DatasourceQuery", Val::Str(text("query", "")));
    set("MinorErrorLogMax", Val::Num(1000.0));
}

fn var_text(vars: &[Val], program: &Program, name: &str) -> String {
    program
        .slot(name)
        .map(|i| match &vars[i] {
            Val::Str(s) => s.clone(),
            Val::Num(n) => super::run::format_number(*n),
        })
        .unwrap_or_default()
}

fn var_num(vars: &[Val], program: &Program, name: &str) -> f64 {
    program.slot(name).map_or(0.0, |i| match &vars[i] {
        Val::Num(n) => *n,
        Val::Str(s) => s.trim().parse().unwrap_or(0.0),
    })
}

type Records = Box<dyn Iterator<Item = Result<Record, String>>>;

/// Opens the data source, using the data source variables as the Prolog
/// left them.
pub(crate) fn open(
    model: &Model,
    process: &Process,
    vars: &[Val],
    program: &Program,
    env: &Env,
) -> Result<Records, String> {
    // The type the Prolog left in DatasourceType (the definition's when
    // the process never names the variable).
    let kind = match program.slot("DatasourceType") {
        Some(_) => var_text(vars, program, "DatasourceType"),
        None => process.data_source.kind.clone(),
    }
    .to_ascii_uppercase();
    let name = var_text(vars, program, "DatasourceNameForServer");
    match kind.as_str() {
        "ASCII" | "CHARACTERDELIMITED" => {
            let path = env.resolve(&name).map_err(|_| format!("Unable to open data source \"{name}\"."))?;
            // Read a line at a time: the process holds one record of the
            // file, whatever its size.
            let file =
                env.open_read(&path).map_err(|_| format!("Unable to open data source \"{}\".", path.display()))?;
            let mut reader = std::io::BufReader::with_capacity(1 << 16, file);
            let delimiter = var_text(vars, program, "DatasourceASCIIDelimiter");
            let quote = var_text(vars, program, "DatasourceASCIIQuoteCharacter");
            let headers = var_num(vars, program, "DatasourceASCIIHeaderRecords").max(0.0) as usize;
            let fixed =
                process.data_source.text("asciiDelimiterType").is_some_and(|t| t.eq_ignore_ascii_case("FixedWidth"));
            let widths = fixed_columns(
                &process
                    .variables
                    .iter()
                    .map(|v| (v.start_byte.max(0) as usize, v.end_byte.max(0) as usize))
                    .collect::<Vec<_>>(),
            );
            let delim_char = delimiter.chars().next().unwrap_or(',');
            let quote_char = quote.chars().next();
            let (mut buf, mut line, mut done) = (Vec::new(), 0usize, false);
            Ok(Box::new(std::iter::from_fn(move || {
                use std::io::BufRead;
                while !done {
                    buf.clear();
                    match reader.read_until(b'\n', &mut buf) {
                        // (A trailing newline does not make an empty record.)
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(e) => {
                            done = true;
                            return Some(Err(format!("Unable to read data source: {e}")));
                        }
                    }
                    line += 1;
                    if buf.last() == Some(&b'\n') {
                        buf.pop();
                    }
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                    // (An empty line is no record.)
                    if line <= headers || buf.is_empty() {
                        continue;
                    }
                    let mut owned = match std::str::from_utf8(&buf) {
                        Ok(s) => s.to_string(),
                        Err(_) => String::from_utf8_lossy(&buf).into_owned(),
                    };
                    if line == 1 && owned.starts_with('\u{feff}') {
                        owned.drain(..'\u{feff}'.len_utf8());
                    }
                    if fixed && owned.len() < u32::MAX as usize {
                        let b = owned.as_bytes();
                        if widths.iter().all(|&(start, end)| {
                            let from = start.saturating_sub(1).min(b.len());
                            let to = end.min(b.len()).max(from);
                            owned.is_char_boundary(from) && owned.is_char_boundary(to)
                        }) {
                            let spans = widths
                                .iter()
                                .map(|&(start, end)| {
                                    let from = start.saturating_sub(1).min(b.len());
                                    let to = end.min(b.len()).max(from);
                                    (from as u32, to as u32)
                                })
                                .collect();
                            return Some(Ok(Record { line, data: RecordData::Sliced { raw: owned, spans } }));
                        }
                    }
                    if !fixed && owned.len() < u32::MAX as usize && quote_char.is_none_or(|q| !owned.contains(q)) {
                        let mut spans = Vec::with_capacity(16);
                        let mut start = 0usize;
                        for (idx, ch) in owned.char_indices() {
                            if ch == delim_char {
                                spans.push((start as u32, idx as u32));
                                start = idx + ch.len_utf8();
                            }
                        }
                        spans.push((start as u32, owned.len() as u32));
                        return Some(Ok(Record { line, data: RecordData::Sliced { raw: owned, spans } }));
                    }
                    let fields =
                        if fixed { split_fixed(&owned, &widths) } else { split_delimited(&owned, &delimiter, &quote) };
                    return Some(Ok(Record {
                        line,
                        data: RecordData::Fields(fields.into_iter().map(Field::Text).collect()),
                    }));
                }
                done = true;
                None
            })))
        }
        // Type names as migrated process definitions carry them.
        crate::compat::CUBE_VIEW_SOURCE | "VIEW" => {
            let cube = model.cube(&name).map_err(|_| format!("Cube \"{name}\" Not Found"))?.clone();
            let view = var_text(vars, program, "DatasourceCubeview");
            if let Ok(v) = model.view(&cube, &view) {
                if let saltydb_core::view::ViewKind::Mdx { mdx } = &v.kind {
                    return Ok(Box::new(mdx_view_records(model, mdx)?.map(Ok)));
                }
            }
            // (What it gives and leaves out is the view's own setting.)
            let cells = view_cells(model, &cube, &view, None)?;
            let dims = model.cube_dimensions(&cube).map_err(|e| e.to_string())?.to_vec();
            // A record's names are built when it is its turn.
            Ok(Box::new(cells.into_iter().enumerate().map(move |(i, (coords, value))| {
                let mut values: Vec<Field> =
                    dims.iter().zip(&coords).map(|(d, id)| Field::Text(d.element_name(*id).to_string())).collect();
                values.push(match value {
                    CellValue::Number(n) => Field::Number(n),
                    CellValue::String(s) => Field::Text(s),
                });
                Ok(Record { line: i + 1, data: RecordData::Fields(values) })
            })))
        }
        crate::compat::SUBSET_SOURCE | "SUBSET" => {
            let subset = var_text(vars, program, "DatasourceDimensionSubset");
            let d = model.dimension(&name).map_err(|_| format!("Dimension \"{name}\" Not Found"))?;
            let h = d.default_hierarchy().ok_or("dimension has no hierarchy")?;
            let record =
                |i: usize, name: String| Ok(Record { line: i + 1, data: RecordData::Fields(vec![Field::Text(name)]) });
            // Every member, or a subset's own list: a record's name is
            // made when it is its turn, from the dimension as it was when
            // the source was opened (every name was copied into a list
            // before the first record).
            let all = subset.is_empty() || subset.eq_ignore_ascii_case("All");
            let listed = match h.subset(&subset) {
                _ if all => h.members().len(),
                Some(sub) if sub.expression.is_none() => sub.elements.len(),
                Some(_) => {
                    let axis = saltydb_core::view::ViewAxis {
                        dimension: d.name().to_string(),
                        hierarchy: h.name().to_string(),
                        subset: saltydb_core::view::SubsetRef::Named(subset.clone()),
                    };
                    let members = axis_members(model, &axis);
                    return Ok(Box::new(members.into_iter().enumerate().map(move |(i, m)| record(i, m))));
                }
                None => return Err(format!("Subset \"{subset}\" not found")),
            };
            let d = d.clone();
            Ok(Box::new((0..listed).map(move |i| {
                let h = d.default_hierarchy();
                let name = match all {
                    true => h.and_then(|h| h.member_at(i)).map(|e| d.element_name(e).to_string()),
                    false => h.and_then(|h| h.subset(&subset)).and_then(|sub| sub.elements.get(i).cloned()),
                };
                record(i, name.unwrap_or_default())
            })))
        }
        "ODBC" => {
            let user = var_text(vars, program, "DatasourceUsername");
            let password = var_text(vars, program, "DatasourcePassword");
            if saltydb_core::secrets::is_sealed(&password) {
                return Err(format!(
                    "The password of data source \"{name}\" is sealed with a secret key this server does not have (Server.SecretKeyFile)."
                ));
            }
            let query = var_text(vars, program, "DatasourceQuery");
            let conn = super::odbc::Connection::open(&name, &user, &password)
                .map_err(|_| format!("Unable to open data source \"{name}\"."))?;
            let rows = conn.query(&query).map_err(|_| format!("Error executing SQL query: \"{query}\""))?;
            Ok(Box::new(rows.enumerate().map(|(i, row)| {
                let row = row?;
                let values: Vec<Field> = row
                    .into_iter()
                    .map(|v| match v {
                        super::odbc::Value::Null => Field::Text(String::new()),
                        super::odbc::Value::Number(n) => Field::Number(n),
                        super::odbc::Value::Text(t) => Field::Text(t),
                    })
                    .collect();
                Ok(Record { line: i + 1, data: RecordData::Fields(values) })
            })))
        }
        "NULL" | "NONE" | "" => Ok(Box::new(std::iter::empty())),
        other => Err(format!("{other} data sources are not supported yet")),
    }
}

/// Splits a delimited line; quoted fields may contain the delimiter, and a
/// doubled quote stands for one.
fn split_delimited(line: &str, delimiter: &str, quote: &str) -> Vec<String> {
    let delim = delimiter.chars().next().unwrap_or(',');
    let q = quote.chars().next();
    if q.is_none_or(|q| !line.contains(q)) {
        return line.split(delim).map(str::to_string).collect();
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if Some(c) == q {
            if quoted && chars.peek() == q.as_ref() {
                cur.push(c);
                chars.next();
            } else {
                quoted = !quoted;
            }
        } else if c == delim && !quoted {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

/// The columns of a fixed-width file, as the reference server reads them
/// from its variables' bytes: the fields in the order of their first byte,
/// and the bytes between two fields that no variable has a column of their
/// own (a variable's position counts them: one at position 3 after fields
/// of bytes 1-2 and 3-5 reads byte 6, not its own 7). (A range that starts
/// at 0, or ends before it starts, is none.)
fn fixed_columns(fields: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = fields.iter().copied().filter(|&(s, e)| s > 0 && e >= s).collect();
    ranges.sort_unstable();
    ranges.dedup();
    let mut out = Vec::with_capacity(ranges.len() * 2);
    let mut next = 1usize;
    for (start, end) in ranges {
        if start < next {
            // (Overlapping another field: read as it is given.)
            out.push((start, end));
            next = next.max(end + 1);
            continue;
        }
        if start > next {
            out.push((next, start - 1));
        }
        out.push((start, end));
        next = end + 1;
    }
    out
}

/// Splits a fixed-width line by its columns' bytes: counted from 1, the
/// last one included, spaces and all.
fn split_fixed(line: &str, widths: &[(usize, usize)]) -> Vec<String> {
    let b = line.as_bytes();
    widths
        .iter()
        .map(|&(start, end)| {
            let field = start.checked_sub(1).and_then(|from| b.get(from..end.min(b.len()))).unwrap_or_default();
            String::from_utf8_lossy(field).into_owned()
        })
        .collect()
}

/// Assigns a record's fields to the data source variables.
/// Where a process's data source variables and the two separator variables
/// live: looked up once per data source, not per record.
pub(crate) struct Slots {
    variables: Vec<Option<usize>>,
    decimal: Option<usize>,
    thousand: Option<usize>,
    /// A view's records: `NValue`, `SValue` and `Value_Is_String`.
    value: Option<(Option<usize>, Option<usize>, Option<usize>)>,
    /// Whether the process can read `SValue`: a number is put into words
    /// for it, a third of what a record cost, only then.
    text_read: bool,
}

pub(crate) fn slots(program: &Program, process: &Process) -> Slots {
    Slots {
        variables: process.variables.iter().map(|v| program.slot(&v.name)).collect(),
        decimal: program.slot("DatasourceASCIIDecimalSeparator"),
        thousand: program.slot("DatasourceASCIIThousandSeparator"),
        text_read: crate::parse::Procedure::ALL.iter().any(|p| {
            let text = p.source(process).to_ascii_lowercase();
            text.contains("svalue") || text.contains("expand")
        }),
        value: matches!(
            process.data_source.kind.to_ascii_uppercase().as_str(),
            crate::compat::CUBE_VIEW_SOURCE | "VIEW"
        )
        .then(|| (program.slot("NValue"), program.slot("SValue"), program.slot("Value_Is_String"))),
    }
}

pub(crate) fn bind(vars: &mut [Val], slots: &Slots, process: &Process, data: &RecordData) -> Result<(), String> {
    // Borrow separators without cloning unless one of the variables being bound
    // overwrites the separator slot itself (impossible for normal variables,
    // handled safely by copying up to a tiny stack/Cow buffer only if needed).
    enum Sep {
        Empty,
        Dot,
        Comma,
        Owned(String),
    }
    impl Sep {
        fn from_val(v: Option<&Val>) -> Self {
            match v {
                None => Sep::Empty,
                Some(Val::Str(s)) => match s.as_str() {
                    "" => Sep::Empty,
                    "." => Sep::Dot,
                    "," => Sep::Comma,
                    other => Sep::Owned(other.to_string()),
                },
                Some(Val::Num(n)) => Sep::Owned(super::run::format_number(*n)),
            }
        }
        fn as_str(&self) -> &str {
            match self {
                Sep::Empty => "",
                Sep::Dot => ".",
                Sep::Comma => ",",
                Sep::Owned(s) => s.as_str(),
            }
        }
    }
    let decimal_sep = Sep::from_val(slots.decimal.map(|i| &vars[i]));
    let thousand_sep = Sep::from_val(slots.thousand.map(|i| &vars[i]));
    let decimal = decimal_sep.as_str();
    let thousand = thousand_sep.as_str();

    let parse_num_text = |t: &str, pos: usize| -> Result<Val, String> {
        let mut s = std::borrow::Cow::Borrowed(t.trim());
        if !thousand.is_empty() && thousand != decimal && s.contains(thousand) {
            s = s.replace(thousand, "").into();
        }
        if !decimal.is_empty() && decimal != "." && s.contains(decimal) {
            s = s.replace(decimal, ".").into();
        }
        if s.is_empty() {
            Ok(Val::Num(0.0))
        } else {
            s.parse::<f64>()
                .map(Val::Num)
                .map_err(|_| format!("Cannot convert field number {pos}, value {t} to a real number."))
        }
    };

    match data {
        RecordData::Fields(values) => {
            // A view's cell value (the last field) in the variables for either kind.
            if let (Some((n, s, is)), Some(last)) = (slots.value, values.last()) {
                let string_cell = matches!(last, Field::Text(_));
                let (num, text) = match last {
                    Field::Number(x) if slots.text_read => (*x, super::run::format_number(*x)),
                    Field::Number(x) => (*x, String::new()),
                    Field::Text(t) => (0.0, t.clone()),
                };
                for (slot, val) in
                    [(n, Val::Num(num)), (s, Val::Str(text)), (is, Val::Num(f64::from(u8::from(string_cell))))]
                {
                    if let Some(i) = slot {
                        vars[i] = val;
                    }
                }
            }
            for (v, slot) in process.variables.iter().zip(&slots.variables) {
                let Some(slot) = *slot else { continue };
                let pos = if v.position > 0 { v.position as usize } else { 0 };
                let field = pos.checked_sub(1).and_then(|i| values.get(i));
                vars[slot] = match (v.kind, field) {
                    (VarKind::String, Some(Field::Text(t))) => Val::Str(t.clone()),
                    (VarKind::String, Some(Field::Number(n))) => Val::Str(super::run::format_number(*n)),
                    (VarKind::String, None) => Val::Str(String::new()),
                    (VarKind::Numeric, Some(Field::Number(n))) => Val::Num(*n),
                    (VarKind::Numeric, None) => Val::Num(0.0),
                    (VarKind::Numeric, Some(Field::Text(t))) => parse_num_text(t, pos)?,
                };
            }
        }
        RecordData::Sliced { raw, spans } => {
            for (v, slot) in process.variables.iter().zip(&slots.variables) {
                let Some(slot) = *slot else { continue };
                let pos = if v.position > 0 { v.position as usize } else { 0 };
                let slice = pos.checked_sub(1).and_then(|i| spans.get(i)).map(|&(s, e)| &raw[s as usize..e as usize]);
                match (v.kind, slice) {
                    (VarKind::String, Some(t)) => {
                        if let Val::Str(existing) = &mut vars[slot] {
                            existing.clear();
                            existing.push_str(t);
                        } else {
                            vars[slot] = Val::Str(t.to_string());
                        }
                    }
                    (VarKind::String, None) => {
                        if let Val::Str(existing) = &mut vars[slot] {
                            existing.clear();
                        } else {
                            vars[slot] = Val::Str(String::new());
                        }
                    }
                    (VarKind::Numeric, None) => vars[slot] = Val::Num(0.0),
                    (VarKind::Numeric, Some(t)) => vars[slot] = parse_num_text(t, pos)?,
                }
            }
        }
    }
    Ok(())
}

/// Records of an MDX view used as a data source, like the reference server's:
/// one per cell of its cellset, in cellset order (the first axis varying
/// fastest); fields are the members of the cell's tuple, axis by axis (the
/// slicer's last), then the value. Zero and consolidated cells are
/// included (`NON EMPTY` in the query removes empty ones); the view
/// extract settings do not apply. A record is made when it is its turn,
/// from the result as it was when the source was opened. (Every record was
/// made before the first was used: a string a member a cell, hundreds of
/// bytes a cell beside the result's own twenty.)
fn mdx_view_records(model: &Model, mdx: &str) -> Result<impl Iterator<Item = Record>, String> {
    let q = saltydb_core::mdx::parse_query(mdx).map_err(|e| e.to_string())?;
    let r = saltydb_core::mdx::execute(
        model,
        &q,
        saltydb_core::mdx::MdxOptions { strict_names: false, ..Default::default() },
        &saltydb_core::mdx::AllowAll,
    )
    .map_err(|e| e.to_string())?;
    // The query's axes, then the slicer axis when there is one.
    let axes = q.axes.len().min(r.axes.len());
    let slicer: Vec<String> = r.axes[axes..]
        .iter()
        .filter_map(|a| a.tuples.first())
        .flat_map(|t| t.iter().map(|m| m.name.to_string()).collect::<Vec<_>>())
        .collect();
    Ok((0..r.cells.len()).map(move |n| {
        let mut values: Vec<Field> = Vec::new();
        let mut rest = n;
        for a in &r.axes[..axes] {
            let size = a.tuples.len().max(1);
            let i = rest % size;
            rest /= size;
            if let Some(t) = a.tuples.get(i) {
                values.extend(t.iter().map(|m| Field::Text(m.name.to_string())));
            }
        }
        values.extend(slicer.iter().map(|m| Field::Text(m.clone())));
        // (The value alone: no cell is put together for it.)
        values.push(match r.cells.value(n) {
            Some(CellValue::String(t)) => Field::Text(t),
            Some(CellValue::Number(x)) => Field::Number(x),
            None => Field::Number(0.0),
        });
        Record { line: n + 1, data: RecordData::Fields(values) }
    }))
}

/// The leaf cells of an MDX view that hold a value no rule gives
/// (`ViewZeroOut`).
pub(crate) fn mdx_view_leaves(
    model: &Model,
    cube: &Cube,
    mdx: &str,
) -> Result<Vec<(Vec<ElementId>, CellValue)>, String> {
    let q = saltydb_core::mdx::parse_query(mdx).map_err(|e| e.to_string())?;
    let opts = saltydb_core::mdx::MdxOptions { strict_names: false, ..Default::default() };
    let r = saltydb_core::mdx::execute(model, &q, opts, &saltydb_core::mdx::AllowAll).map_err(|e| e.to_string())?;
    let dims = model.cube_dims(cube).map_err(|e| e.to_string())?;
    let (query_axes, slicer) = r.axes.split_at(q.axes.len().min(r.axes.len()));
    let sizes: Vec<usize> = query_axes.iter().map(|a| a.tuples.len().max(1)).collect();
    let mut out = Vec::new();
    'cells: for n in 0..r.cells.len() {
        let empty = match r.cells.value(n) {
            Some(CellValue::Number(x)) => x == 0.0,
            Some(CellValue::String(t)) => t.is_empty(),
            None => true,
        };
        if empty {
            continue;
        }
        let mut coords: Vec<Option<ElementId>> = vec![None; dims.len()];
        let mut rest = n;
        let mut places = Vec::with_capacity(r.axes.len());
        for size in &sizes {
            places.push(rest % size);
            rest /= size;
        }
        places.resize(r.axes.len(), 0);
        for (a, i) in query_axes.iter().chain(slicer).zip(places) {
            for m in a.tuples.get(i).into_iter().flat_map(|t| t.iter().collect::<Vec<_>>()) {
                let Some(at) = dims.iter().position(|d| saltydb_core::name::names_equal(d.name(), m.dimension.name()))
                else {
                    continue;
                };
                // (A calculated member is no element.)
                let Ok(id) = dims[at].lookup(&m.hierarchy, &m.name) else { continue 'cells };
                coords[at] = Some(id);
            }
        }
        let Some(coords) = coords.into_iter().collect::<Option<Vec<ElementId>>>() else { continue };
        if coords.iter().zip(dims.iter()).any(|(e, d)| d.element_type(*e) == ElementType::Consolidated)
            || model.rule_applies(cube, &coords).map_err(|e| e.to_string())?
        {
            continue;
        }
        out.extend(r.cells.value(n).map(|v| (coords, v)));
    }
    Ok(out)
}

/// The cells a view extracts, in the view's order.
pub(crate) enum ViewCells {
    Listed(Vec<(Vec<ElementId>, CellValue)>),
    /// Stored cells by their place in the view (the place of a cell among
    /// all combinations of the view's members, which names its
    /// coordinates): 16 bytes a numeric cell, where a cell listed with its
    /// coordinates took 117. A source of a hundred million cells is held
    /// while its process runs.
    Placed {
        members: Vec<Vec<ElementId>>,
        numbers: Vec<(u64, f64)>,
        texts: Vec<(u64, String)>,
    },
}

/// The coordinates of a place in a view of these members.
fn coords_at(members: &[Vec<ElementId>], mut place: u64, coords: &mut [ElementId]) {
    for (c, m) in coords.iter_mut().zip(members).rev() {
        *c = m[(place % m.len() as u64) as usize];
        place /= m.len() as u64;
    }
}

pub(crate) struct ViewCellIter {
    listed: std::vec::IntoIter<(Vec<ElementId>, CellValue)>,
    members: Vec<Vec<ElementId>>,
    numbers: std::iter::Peekable<std::vec::IntoIter<(u64, f64)>>,
    texts: std::iter::Peekable<std::vec::IntoIter<(u64, String)>>,
}

impl Iterator for ViewCellIter {
    type Item = (Vec<ElementId>, CellValue);

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(cell) = self.listed.next() {
            return Some(cell);
        }
        // Numbers and strings, each in the view's order, in turn.
        let number = match (self.numbers.peek(), self.texts.peek()) {
            (Some((n, _)), Some((t, _))) => n < t,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => return None,
        };
        let (place, value) = if number {
            let (place, n) = self.numbers.next()?;
            (place, CellValue::Number(n))
        } else {
            let (place, s) = self.texts.next()?;
            (place, CellValue::String(s))
        };
        let mut coords = vec![0; self.members.len()];
        coords_at(&self.members, place, &mut coords);
        Some((coords, value))
    }
}

impl IntoIterator for ViewCells {
    type Item = (Vec<ElementId>, CellValue);
    type IntoIter = ViewCellIter;

    fn into_iter(self) -> ViewCellIter {
        let (listed, members, numbers, texts) = match self {
            ViewCells::Listed(cells) => (cells, Vec::new(), Vec::new(), Vec::new()),
            ViewCells::Placed { members, numbers, texts } => (Vec::new(), members, numbers, texts),
        };
        ViewCellIter {
            listed: listed.into_iter(),
            members,
            numbers: numbers.into_iter().peekable(),
            texts: texts.into_iter().peekable(),
        }
    }
}

/// Cells of a view read in one block.
const EXTRACT_BLOCK: usize = 1 << 16;

/// Whether a native view covers every stored cell of `cube` (all default
/// hierarchy members on every dimension, and no rule on the cube calculates
/// any cell that `ViewZeroOut` must leave untouched).
pub(crate) fn native_view_covers_entire_unruled_cube(model: &Model, cube: &Cube, view: &str) -> bool {
    use saltydb_core::view::ViewKind;
    if cube.attribute_dimension().is_some() || cube.name().starts_with('}') || model.calculates(cube) {
        return false;
    }
    let Ok(v) = model.view(cube, view) else { return false };
    let ViewKind::Native(nv) = &v.kind else { return false };
    let Ok(dims) = model.cube_dimensions(cube) else { return false };
    let entries: Vec<&saltydb_core::view::ViewAxis> =
        nv.columns.iter().chain(&nv.rows).chain(nv.titles.iter().map(|t| &t.axis)).collect();
    for d in &dims {
        let Some(h) = d.default_hierarchy() else { return false };
        let Some(e) = entries.iter().find(|e| e.dimension.eq_ignore_ascii_case(d.name())) else {
            // Unmentioned dimensions include all members of the default hierarchy.
            continue;
        };
        if !e.hierarchy.is_empty() && !e.hierarchy.eq_ignore_ascii_case(h.name()) {
            return false;
        }
        if matches!(&e.subset, saltydb_core::view::SubsetRef::Named(s) if s.is_empty() || s.eq_ignore_ascii_case("All"))
            && h.subset("All").is_none()
        {
            continue;
        }
        let listed: rustc_hash::FxHashSet<ElementId> =
            axis_members(model, e).iter().filter_map(|n| d.lookup_in(h, n).ok()).collect();
        if !h.members().all(|m| listed.contains(&m)) {
            return false;
        }
    }
    true
}

/// Streams stored non-empty leaf cells (plus non-empty consolidated strings)
/// of a native view that are not calculated by any rule, in bounded blocks
/// without sorting or holding the full view in memory (`ViewZeroOut`).
pub(crate) fn for_each_native_zero_out_block(
    model: &Model,
    cube: &Arc<Cube>,
    view: &str,
    mut on_block: impl FnMut(Vec<saltydb_core::ops::CellWrite>) -> Result<(), String>,
) -> Result<(), String> {
    use saltydb_core::ops::CellWrite;
    use saltydb_core::view::ViewKind;
    let v = model.view(cube, view).map_err(|_| format!("View \"{view}\" not found"))?;
    let ViewKind::Native(nv) = &v.kind else {
        return Err("MDX views are not native views".into());
    };
    let dims = model.cube_dimensions(cube).map_err(|e| e.to_string())?;
    let entries: Vec<&saltydb_core::view::ViewAxis> =
        nv.columns.iter().chain(&nv.rows).chain(nv.titles.iter().map(|t| &t.axis)).collect();
    let mut members: Vec<rustc_hash::FxHashSet<ElementId>> = Vec::with_capacity(dims.len());
    let mut region: Vec<Option<Vec<ElementId>>> = Vec::with_capacity(dims.len());
    for d in &dims {
        let h = d.default_hierarchy().ok_or("dimension has no hierarchy")?;
        let mut ids: Vec<ElementId> = match entries.iter().find(|e| e.dimension.eq_ignore_ascii_case(d.name())) {
            Some(e) => axis_members(model, e).iter().filter_map(|n| d.lookup_in(h, n).ok()).collect(),
            None => h.members().collect(),
        };
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(());
        }
        let set: rustc_hash::FxHashSet<ElementId> = ids.iter().copied().collect();
        region.push((ids.len() * 2 < d.id_capacity()).then_some(ids));
        members.push(set);
    }
    let has_rules = model.calculates(cube);
    let in_view = |k: &[ElementId]| k.len() == members.len() && k.iter().zip(&members).all(|(e, m)| m.contains(e));

    let mut batch: Vec<CellWrite> = Vec::with_capacity(EXTRACT_BLOCK.min(4096));
    let mut flush = |batch: &mut Vec<CellWrite>| -> Result<(), String> {
        if batch.is_empty() {
            return Ok(());
        }
        saltydb_core::cancel::check().map_err(|e| e.to_string())?;
        if has_rules {
            let refs: Vec<&[ElementId]> = batch.iter().map(|w| w.coords.as_slice()).collect();
            let ruled = model.rules_apply(cube, &refs).map_err(|e| e.to_string())?;
            let mut keep = ruled.into_iter();
            batch.retain(|_| !keep.next().unwrap_or(false));
        }
        if !batch.is_empty() {
            on_block(std::mem::take(batch))?;
        }
        Ok(())
    };

    let mut scan_err: Option<String> = None;
    cube.with_store(|s| {
        s.for_each_number_in(&region, |k, v| {
            if scan_err.is_some() || v == 0.0 || !in_view(k) || consolidated(&dims, k) {
                return;
            }
            batch.push(CellWrite { coords: k.to_vec(), value: CellValue::Number(0.0) });
            if batch.len() >= EXTRACT_BLOCK {
                if let Err(e) = flush(&mut batch) {
                    scan_err = Some(e);
                }
            }
        });
        if scan_err.is_some() {
            return;
        }
        s.for_each_text(|k, v| {
            if scan_err.is_some() || v.is_empty() || !in_view(k) {
                return;
            }
            batch.push(CellWrite { coords: k.to_vec(), value: CellValue::String(String::new()) });
            if batch.len() >= EXTRACT_BLOCK {
                if let Err(e) = flush(&mut batch) {
                    scan_err = Some(e);
                }
            }
        });
    });
    if let Some(e) = scan_err {
        return Err(e);
    }
    flush(&mut batch)
}

/// The cells a view extracts: every combination of its subsets' members
/// (all members for dimensions it does not mention), in cube dimension
/// order with the last dimension varying fastest. `ex`: what to leave out
/// (the view's own settings when `None`).
///
/// What is left out decides how the cells are found. Empty and
/// consolidated cells left out (the settings a view starts with): the
/// cells that can hold a value are listed, from the stored cells and from
/// what the rules for leaves can give, and only those are read; the view's
/// combinations are never walked (a view of every element of a cube's
/// dimensions has more combinations than can be walked, and nearly all
/// are empty). Otherwise the combinations are walked, the leaves alone
/// when consolidated cells are left out.
///
/// With consolidated cells left out, a consolidated coordinate still gives
/// the string stored at it (not an empty one), unless the view says to
/// leave those out too.
pub(crate) fn view_cells(
    model: &Model,
    cube: &Arc<Cube>,
    view: &str,
    ex: Option<ViewExtract>,
) -> Result<ViewCells, String> {
    use saltydb_core::view::ViewKind;
    let v = model.view(cube, view).map_err(|_| format!("View \"{view}\" not found"))?;
    let ViewKind::Native(nv) = &v.kind else {
        return Err("MDX views are not supported as data sources yet".into());
    };
    let ex = ex.unwrap_or(nv.extract);
    let dims = model.cube_dimensions(cube).map_err(|e| e.to_string())?;
    let entries: Vec<&saltydb_core::view::ViewAxis> =
        nv.columns.iter().chain(&nv.rows).chain(nv.titles.iter().map(|t| &t.axis)).collect();
    let mut members: Vec<Vec<ElementId>> = Vec::with_capacity(dims.len());
    for d in &dims {
        let h = d.default_hierarchy().ok_or("dimension has no hierarchy")?;
        // (In the order of the elements, each once, whatever the order of
        // the subset: as on the reference server.)
        let mut list: Vec<ElementId> = match entries.iter().find(|e| e.dimension.eq_ignore_ascii_case(d.name())) {
            Some(e) => axis_members(model, e).iter().filter_map(|n| d.lookup_in(h, n).ok()).collect(),
            None => h.members().collect(),
        };
        list.sort_by_cached_key(|e| h.index_of(*e));
        list.dedup();
        members.push(list);
    }
    let n = dims.len();
    let has_rules = model.cube_rules(cube).is_some();
    let order = Order::new(&members);
    if !(ex.skip_zeroes && ex.skip_calcs) {
        return walk(model, cube, &dims, &members, &order, ex, has_rules);
    }
    let mut found = Found::new(order.fits);
    if !has_rules || ex.skip_rule_values {
        // Only stored cells can hold a value: taken with their values in
        // one pass, put in the view's order by their places, and read no
        // second time (a rule can only take a stored cell out of the
        // extract here, which asking whether one applies tells).
        // (The numbers of the view's region only, found by the key ranges
        // its members allow: a view of one month of a cube of ten years
        // visited the ten years. A position asking for most of its
        // dimension is left open; what is outside is dropped by its place.)
        let region: Vec<Option<Vec<ElementId>>> = members
            .iter()
            .zip(dims.iter())
            .map(|(m, d)| {
                (m.len() * 2 < d.id_capacity()).then(|| {
                    let mut ids = m.clone();
                    ids.sort_unstable();
                    ids
                })
            })
            .collect();
        cube.with_store(|s| {
            s.for_each_number_in(&region, |k, v| {
                if v != 0.0 {
                    found.number(&order, k, v);
                }
            });
            s.for_each_text(|k, v| {
                if !v.is_empty() {
                    found.text(&order, k, v);
                }
            });
        });
        let mut coords = vec![0 as ElementId; n];
        found.retain(&members, &mut coords, |coords, text| {
            !consolidated(&dims, coords) || (text && !ex.skip_consolidated_strings)
        });
        if has_rules {
            // (Asked of a block of cells at a time: the rules and the
            // dimensions found once a block, not once a cell.)
            found.drop_ruled(&members, |cells| model.rules_apply(cube, cells).map_err(|e| e.to_string()))?;
        }
        return Ok(found.cells(members));
    }
    // Rules give cells too: the leaves that can hold a value are listed
    // (stored numbers, and what the statements for leaves can give from
    // the cells they read), and read in blocks. (Every combination of the
    // view's members was read, one cell at a time, the consolidated ones
    // computed to be left out: a view of all elements of a cube with rules
    // was refused past 20 million combinations.)
    let region: Vec<rustc_hash::FxHashSet<ElementId>> =
        members.iter().zip(dims.iter()).map(|(m, d)| leaves_of(m, d).into_iter().collect()).collect();
    let mut read = |keys: &[ElementId]| -> saltydb_core::error::Result<()> {
        for block in keys.chunks(EXTRACT_BLOCK * n.max(1)) {
            saltydb_core::cancel::check()?;
            let refs: Vec<&[ElementId]> = block.chunks_exact(n.max(1)).collect();
            for (k, value) in refs.iter().zip(model.read_many(cube, &refs)?) {
                match value {
                    CellValue::Number(x) if x != 0.0 => found.number(&order, k, x),
                    CellValue::String(s) if !s.is_empty() => found.text(&order, k, &s),
                    _ => {}
                }
            }
        }
        Ok(())
    };
    if !saltydb_core::rules::nonempty_leaves(model, cube, &region, &mut read).map_err(|e| e.to_string())? {
        // (Not to be listed: a statement gives values whatever the data.)
        return walk(model, cube, &dims, &members, &order, ex, has_rules);
    }
    // Stored strings: at leaves (the list holds numbers and what rules
    // give), and at consolidated coordinates.
    let mut stored: Vec<ElementId> = Vec::new();
    cube.with_store(|s| {
        s.for_each_text(|k, v| {
            let wanted = !consolidated(&dims, k) || !ex.skip_consolidated_strings;
            if !v.is_empty() && k.len() == n && wanted && order.index(k).is_some() {
                stored.extend_from_slice(k);
            }
        })
    });
    read(&stored).map_err(|e| e.to_string())?;
    Ok(found.cells(members))
}

fn consolidated(dims: &[Arc<saltydb_core::dimension::Dimension>], coords: &[ElementId]) -> bool {
    coords.iter().zip(dims).any(|(e, d)| d.element_type(*e) == ElementType::Consolidated)
}

fn leaves_of(members: &[ElementId], d: &saltydb_core::dimension::Dimension) -> Vec<ElementId> {
    members.iter().copied().filter(|e| d.element_type(*e) != ElementType::Consolidated).collect()
}

/// Where a cell stands among the combinations of a view's members.
struct Order {
    pos: Vec<HashMap<ElementId, usize>>,
    sizes: Vec<u64>,
    /// Whether the number of combinations fits one number (a view of every
    /// element of a dozen large dimensions does not).
    fits: bool,
}

impl Order {
    fn new(members: &[Vec<ElementId>]) -> Order {
        Order {
            pos: members.iter().map(|m| m.iter().enumerate().map(|(i, e)| (*e, i)).collect()).collect(),
            sizes: members.iter().map(|m| m.len() as u64).collect(),
            fits: members.iter().try_fold(1u64, |all, m| all.checked_mul(m.len() as u64)).is_some(),
        }
    }

    /// The cell's member indexes, or `None` for a cell outside the view.
    fn index(&self, k: &[ElementId]) -> Option<Vec<u32>> {
        if k.len() != self.pos.len() {
            return None;
        }
        k.iter().zip(&self.pos).map(|(e, p)| p.get(e).map(|i| *i as u32)).collect()
    }

    /// The cell's place as one number (only where `fits`).
    fn place(&self, k: &[ElementId]) -> Option<u64> {
        if k.len() != self.pos.len() {
            return None;
        }
        let mut place = 0u64;
        for ((e, p), size) in k.iter().zip(&self.pos).zip(&self.sizes) {
            place = place * size + *p.get(e)? as u64;
        }
        Some(place)
    }
}

/// The cells found for a view, to be put in its order: by place, 16 bytes
/// a number, or, where places do not fit a number, by member indexes.
struct Found {
    fits: bool,
    numbers: Vec<(u64, f64)>,
    texts: Vec<(u64, String)>,
    wide: Vec<(Vec<u32>, Vec<ElementId>, CellValue)>,
}

impl Found {
    fn new(fits: bool) -> Found {
        Found { fits, numbers: Vec::new(), texts: Vec::new(), wide: Vec::new() }
    }

    fn number(&mut self, order: &Order, k: &[ElementId], v: f64) {
        if self.fits {
            self.numbers.extend(order.place(k).map(|p| (p, v)));
        } else if let Some(i) = order.index(k) {
            self.wide.push((i, k.to_vec(), CellValue::Number(v)));
        }
    }

    fn text(&mut self, order: &Order, k: &[ElementId], v: &str) {
        if self.fits {
            self.texts.extend(order.place(k).map(|p| (p, v.to_string())));
        } else if let Some(i) = order.index(k) {
            self.wide.push((i, k.to_vec(), CellValue::String(v.to_string())));
        }
    }

    /// Keeps the cells `keep` passes (their coordinates, and whether it is
    /// a string).
    fn retain(
        &mut self,
        members: &[Vec<ElementId>],
        coords: &mut [ElementId],
        mut keep: impl FnMut(&[ElementId], bool) -> bool,
    ) {
        self.numbers.retain(|(place, _)| {
            coords_at(members, *place, coords);
            keep(coords, false)
        });
        self.texts.retain(|(place, _)| {
            coords_at(members, *place, coords);
            keep(coords, true)
        });
        self.wide.retain(|(_, k, v)| keep(k, matches!(v, CellValue::String(_))));
    }

    /// Leaves out the cells `ruled` says a rule gives, asked of a block of
    /// them at a time.
    fn drop_ruled(
        &mut self,
        members: &[Vec<ElementId>],
        ruled: impl Fn(&[&[ElementId]]) -> Result<Vec<bool>, String>,
    ) -> Result<(), String> {
        let n = members.len();
        let given = |places: &mut dyn Iterator<Item = u64>, len: usize| -> Result<Vec<bool>, String> {
            let mut flags = Vec::with_capacity(len);
            let mut flat = vec![0 as ElementId; EXTRACT_BLOCK.min(len) * n];
            let mut places = places.peekable();
            while places.peek().is_some() {
                saltydb_core::cancel::check().map_err(|e| e.to_string())?;
                let mut count = 0;
                for (place, slot) in places.by_ref().take(EXTRACT_BLOCK).zip(flat.chunks_exact_mut(n.max(1))) {
                    coords_at(members, place, slot);
                    count += 1;
                }
                let refs: Vec<&[ElementId]> = flat.chunks_exact(n.max(1)).take(count).collect();
                flags.extend(ruled(&refs)?);
            }
            Ok(flags)
        };
        let flags = given(&mut self.numbers.iter().map(|(p, _)| *p), self.numbers.len())?;
        let mut keep = flags.into_iter();
        self.numbers.retain(|_| !keep.next().unwrap_or(false));
        let flags = given(&mut self.texts.iter().map(|(p, _)| *p), self.texts.len())?;
        let mut keep = flags.into_iter();
        self.texts.retain(|_| !keep.next().unwrap_or(false));
        let mut flags = Vec::with_capacity(self.wide.len());
        for block in self.wide.chunks(EXTRACT_BLOCK) {
            let refs: Vec<&[ElementId]> = block.iter().map(|(_, k, _)| k.as_slice()).collect();
            flags.extend(ruled(&refs)?);
        }
        let mut keep = flags.into_iter();
        self.wide.retain(|_| !keep.next().unwrap_or(false));
        Ok(())
    }

    /// The cells in the view's order, each once.
    fn cells(mut self, members: Vec<Vec<ElementId>>) -> ViewCells {
        if !self.fits {
            self.wide.sort_by(|a, b| a.0.cmp(&b.0));
            self.wide.dedup_by(|a, b| a.0 == b.0);
            return ViewCells::Listed(self.wide.into_iter().map(|(_, k, v)| (k, v)).collect());
        }
        self.numbers.sort_unstable_by_key(|(place, _)| *place);
        self.numbers.dedup_by_key(|(place, _)| *place);
        self.texts.sort_by_key(|(place, _)| *place);
        self.texts.dedup_by_key(|(place, _)| *place);
        self.numbers.shrink_to_fit();
        ViewCells::Placed { members, numbers: self.numbers, texts: self.texts }
    }
}

/// The cells of a view by walking the combinations of its members (see
/// `view_cells`), read in blocks: the leaves alone when consolidated cells
/// are left out (every combination was read, the totals computed and then
/// left out), with the strings stored at consolidated coordinates. Kept by
/// their places as they are read, 16 bytes a number (each was listed with
/// its coordinates: a process reading a million walked cells held 80 MB
/// at most, now 31 MB).
fn walk(
    model: &Model,
    cube: &Arc<Cube>,
    dims: &[Arc<saltydb_core::dimension::Dimension>],
    members: &[Vec<ElementId>],
    order: &Order,
    ex: ViewExtract,
    has_rules: bool,
) -> Result<ViewCells, String> {
    let walked: Vec<Vec<ElementId>> =
        if ex.skip_calcs { members.iter().zip(dims).map(|(m, d)| leaves_of(m, d)).collect() } else { members.to_vec() };
    let total = walked.iter().try_fold(1usize, |acc, m| acc.checked_mul(m.len()));
    if total.is_none_or(|t| t > MAX_SET_TUPLES) {
        return Err(format!("the view has more than {MAX_SET_TUPLES} cells to walk"));
    }
    let empty = |value: &CellValue| match value {
        CellValue::Number(n) => *n == 0.0,
        CellValue::String(s) => s.is_empty(),
    };
    let mut found = Found::new(order.fits);
    let mut keep = |coords: &[ElementId], value: CellValue| match value {
        _ if ex.skip_zeroes && empty(&value) => {}
        CellValue::Number(x) => found.number(order, coords, x),
        CellValue::String(s) => {
            if !(ex.skip_consolidated_strings && !ex.skip_calcs && consolidated(dims, coords)) {
                found.text(order, coords, &s);
            }
        }
    };
    if !walked.iter().any(Vec::is_empty) {
        let mut idx = vec![0usize; walked.len()];
        let mut block: Vec<Vec<ElementId>> = Vec::with_capacity(EXTRACT_BLOCK.min(total.unwrap_or(0)));
        let mut done = false;
        while !done {
            saltydb_core::cancel::check().map_err(|e| e.to_string())?;
            while !done && block.len() < EXTRACT_BLOCK {
                block.push(idx.iter().zip(&walked).map(|(i, m)| m[*i]).collect());
                let mut k = walked.len();
                loop {
                    if k == 0 {
                        done = true;
                        break;
                    }
                    k -= 1;
                    idx[k] += 1;
                    if idx[k] < walked[k].len() {
                        break;
                    }
                    idx[k] = 0;
                }
            }
            if ex.skip_rule_values && has_rules {
                // Without what rules give: a cell a rule gives is left
                // out, and a total is the sum of what is stored beneath it
                // (as on the reference server; it was read with the rule
                // values the extract leaves out).
                // (Asked and read a block at a time: one cell at a time,
                // the rules and the dimensions were found again for each,
                // and a total was a slice of its own.)
                let refs: Vec<&[ElementId]> = block.iter().map(Vec::as_slice).collect();
                let given = model.rules_apply(cube, &refs).map_err(|e| e.to_string())?;
                let plain: Vec<&[ElementId]> = refs.iter().zip(&given).filter(|(_, g)| !**g).map(|(c, _)| *c).collect();
                let mut values = model.read_many_plain(cube, &plain).map_err(|e| e.to_string())?.into_iter();
                for (coords, g) in block.drain(..).zip(given) {
                    if g {
                        continue;
                    }
                    keep(&coords, values.next().expect("one each"));
                }
            } else {
                let refs: Vec<&[ElementId]> = block.iter().map(Vec::as_slice).collect();
                let values = model.read_many(cube, &refs).map_err(|e| e.to_string())?;
                for (coords, value) in block.drain(..).zip(values) {
                    keep(&coords, value);
                }
            }
        }
    }
    // The strings stored at consolidated coordinates (as the model reads
    // them: a rule may lie over one), put in their places among the walked
    // cells when the cells are put in the view's order.
    if ex.skip_calcs && !ex.skip_consolidated_strings {
        let mut at_totals: Vec<Vec<ElementId>> = Vec::new();
        cube.with_store(|s| {
            s.for_each_text(|k, v| {
                if !v.is_empty() && consolidated(dims, k) && order.index(k).is_some() {
                    at_totals.push(k.to_vec());
                }
            })
        });
        for k in at_totals {
            let (value, rule) = model.read_cell_ex(cube, &k).map_err(|e| e.to_string())?;
            if let CellValue::String(s) = &value {
                if !s.is_empty() && !(ex.skip_rule_values && rule) {
                    found.text(order, &k, s);
                }
            }
        }
    }
    Ok(found.cells(members.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cells held by their place in a view come out in the view's order,
    /// numbers and strings in turn, each with the coordinates its place
    /// names (the last dimension turning fastest).
    #[test]
    fn placed_cells_come_out_in_the_views_order() {
        let members = vec![vec![7, 3], vec![10, 20, 30], vec![5, 6]];
        // Places: ((first * 3) + second) * 2 + third.
        let cells = ViewCells::Placed {
            members,
            numbers: vec![(0, 1.5), (3, 2.5), (11, 3.5)],
            texts: vec![(1, "a".into()), (6, "b".into())],
        };
        let got: Vec<(Vec<ElementId>, CellValue)> = cells.into_iter().collect();
        assert_eq!(
            got,
            vec![
                (vec![7, 10, 5], CellValue::Number(1.5)),
                (vec![7, 10, 6], CellValue::String("a".into())),
                (vec![7, 20, 6], CellValue::Number(2.5)),
                (vec![3, 10, 5], CellValue::String("b".into())),
                (vec![3, 30, 6], CellValue::Number(3.5)),
            ]
        );
        let listed = ViewCells::Listed(vec![(vec![1, 2], CellValue::Number(4.0))]);
        assert_eq!(listed.into_iter().count(), 1);
    }

    /// A walked extract (zeros kept, or consolidated cells given) is held
    /// by the cells' places, 16 bytes a number, not listed with their
    /// coordinates, and comes out in the view's order, the strings stored
    /// at consolidated coordinates in their places among the leaves.
    #[test]
    fn walked_extracts_are_held_by_place_in_the_views_order() {
        use saltydb_core::config::{DatabaseConfig, SyncMode};
        use saltydb_core::ops::{CellWrite, Op};
        use saltydb_core::view::{NativeView, View, ViewKind};
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("T", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = saltydb_core::Database::open(c).unwrap();
        let add = |d: &str, name: &str, element_type| Op::AddElement {
            dimension: d.into(),
            hierarchy: String::new(),
            name: name.into(),
            element_type,
        };
        let mut ops = vec![Op::CreateDimension { name: "R".into() }, Op::CreateDimension { name: "M".into() }];
        ops.extend([add("R", "r0", ElementType::Numeric), add("R", "r1", ElementType::Numeric)]);
        ops.push(add("R", "all", ElementType::Consolidated));
        for child in ["r0", "r1"] {
            ops.push(Op::AddEdge {
                dimension: "R".into(),
                hierarchy: String::new(),
                parent: "all".into(),
                child: child.into(),
                weight: 1.0,
            });
        }
        ops.extend([add("M", "n", ElementType::Numeric), add("M", "s", ElementType::String)]);
        ops.push(Op::CreateCube { name: "C".into(), dimensions: vec!["R".into(), "M".into()] });
        db.execute(ops).unwrap();
        let model = db.model();
        let cube = model.cube("C").unwrap().clone();
        let at = |r: &str, m: &str| model.resolve(&cube, &[r.into(), m.into()]).unwrap();
        let cells = vec![
            CellWrite { coords: at("r1", "n"), value: CellValue::Number(2.5) },
            CellWrite { coords: at("all", "s"), value: CellValue::String("note".into()) },
            CellWrite { coords: at("r0", "s"), value: CellValue::String("leaf".into()) },
        ];
        db.execute(vec![Op::WriteCells { cube: "C".into(), cells }]).unwrap();
        let view = NativeView {
            columns: Vec::new(),
            rows: Vec::new(),
            titles: Vec::new(),
            suppress_empty_columns: false,
            suppress_empty_rows: false,
            format_string: String::new(),
            extract: ViewExtract::default(),
        };
        db.execute(vec![Op::CreateView {
            cube: "C".into(),
            view: View { name: "v".into(), kind: ViewKind::Native(view) },
        }])
        .unwrap();
        let model = db.model();
        let cube = model.cube("C").unwrap().clone();
        let names = |cells: ViewCells| -> Vec<(String, CellValue)> {
            assert!(matches!(cells, ViewCells::Placed { .. }), "held by place");
            let dims = model.cube_dimensions(&cube).unwrap();
            cells
                .into_iter()
                .map(|(k, v)| {
                    let names: Vec<&str> = k.iter().zip(&dims).map(|(e, d)| d.element_name(*e)).collect();
                    (names.join(":"), v)
                })
                .collect()
        };
        let n = CellValue::Number;
        let s = |t: &str| CellValue::String(t.into());
        // Zeros kept, consolidated cells left out: the leaves walked, the
        // string at the total in its place.
        let leaves = ViewExtract { skip_zeroes: false, skip_calcs: true, ..ViewExtract::default() };
        let got = names(view_cells(&model, &cube, "v", Some(leaves)).unwrap());
        assert_eq!(
            got,
            [
                ("r0:n".to_string(), n(0.0)),
                ("r0:s".to_string(), s("leaf")),
                ("r1:n".to_string(), n(2.5)),
                ("r1:s".to_string(), s("")),
                ("all:s".to_string(), s("note")),
            ]
        );
        // Every cell, the total computed.
        let all = ViewExtract { skip_zeroes: true, skip_calcs: false, ..ViewExtract::default() };
        let got = names(view_cells(&model, &cube, "v", Some(all)).unwrap());
        assert_eq!(
            got,
            [
                ("r0:s".to_string(), s("leaf")),
                ("r1:n".to_string(), n(2.5)),
                ("all:n".to_string(), n(2.5)),
                ("all:s".to_string(), s("note")),
            ]
        );
    }

    #[test]
    fn delimited_fields() {
        assert_eq!(split_delimited("a2,\"7\",y y", ",", "\""), ["a2", "7", "y y"]);
        assert_eq!(split_delimited("a2;\"x;y\"", ";", "\""), ["a2", "x;y"]);
        assert_eq!(split_delimited("\"say \"\"hi\"\"\",b", ",", "\""), ["say \"hi\"", "b"]);
        assert_eq!(split_fixed("abc  12", &[(1, 3), (6, 7)]), ["abc", "12"]);
        // Spaces are the field's; past the line's end, nothing.
        assert_eq!(split_fixed(" b  e", &[(1, 3), (4, 5), (5, 9)]), [" b ", " e", "e"]);
        // The bytes between two fields are a column (the reference server's).
        let columns = fixed_columns(&[(1, 2), (3, 5), (7, 7)]);
        assert_eq!(columns, [(1, 2), (3, 5), (6, 6), (7, 7)]);
        assert_eq!(split_fixed("AB123 x", &columns), ["AB", "123", " ", "x"]);
        assert_eq!(fixed_columns(&[(4, 5), (0, 2), (3, 2), (1, 3)]), [(1, 3), (4, 5)]);
    }
}
