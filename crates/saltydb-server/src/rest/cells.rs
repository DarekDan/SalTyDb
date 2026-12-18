//! Streaming a cellset's cells (large cellsets are written as they are sent).

use super::*;

/// Cellsets with more cells than this are streamed when their cells are
/// expanded.
const STREAM_CELLS: usize = 1_000;

/// A large cellset's response, written cell by cell as it is sent (the
/// reply's JSON is never built whole); `None` for small cellsets and
/// expansions the streamed form does not cover. A cell `$filter` or
/// `$orderby` picks the cells first, a node each (memory audit 19: every
/// cell was rendered into a JSON tree, several hundred bytes a cell).
pub(crate) fn stream_cellset(
    model: &Arc<Model>,
    cs: &Arc<Cellset>,
    opts: &QueryOptions,
    context: String,
    status: u16,
) -> R<Option<Reply>> {
    let n = cs.cells.read().len();
    if n < STREAM_CELLS {
        return Ok(None);
    }
    let items = expand_items(&Node::Cellset(cs.clone()), opts)?;
    let Some((_, cell_opts)) = items.iter().find(|(p, _)| p.eq_ignore_ascii_case("Cells")) else { return Ok(None) };
    if !streamable(cell_opts) {
        return Ok(None);
    }
    let cell_opts = cell_opts.clone();
    // (The compact format has no place for a count: the general form.)
    let compact_asked = compact_format() && cell_opts.expand.is_empty();
    if compact_asked && wants_count(&cell_opts) {
        return Ok(None);
    }
    let (pick, total) = picked_cells(model, cs, &cell_opts)?;
    let total = total.unwrap_or(n);
    let rest = QueryOptions {
        expand: opts.expand.iter().filter(|e| !e.property.eq_ignore_ascii_case("Cells")).cloned().collect(),
        ..opts.clone()
    };
    // Compact: `{"@odata.context", "value": [id, axes.., [cells]]}`.
    let compact = compact_format() && cell_opts.expand.is_empty();
    let head = match if compact { None } else { cellset_head(model, cs, &rest, &items, &context) } {
        Some(head) => head,
        None => Head {
            start: {
                let mut head = render_entity(model, &Node::Cellset(cs.clone()), &rest)?;
                prepend_context(&mut head, context);
                if compact {
                    strip_etags(&mut head);
                    head = compact_body(head);
                    COMPACT_WRITTEN.with(|c| c.set(true));
                }
                let mut start = serde_json::to_vec(&head).map_err(|e| Reply::error(500, "500", e.to_string()))?;
                start.pop();
                start
            },
            axes: None,
        },
    };
    let (model, cs) = (model.clone(), cs.clone());
    let write = move |w: &mut dyn std::io::Write| -> std::io::Result<()> {
        let start = &head.start;
        if compact {
            // The value array, reopened to append the cells.
            w.write_all(&start[..start.len() - 1])?;
            w.write_all(if start[start.len() - 2] == b'[' { b"[" } else { b",[" })?;
            write_cells(w, &model, &cs, &cell_opts, pick.as_deref())?;
            return w.write_all(b"]]}");
        }
        // The head object, reopened to append the cells.
        head.write(w, &model)?;
        w.write_all(if head.start.len() > 1 || head.axes.is_some() { b"," } else { b"" })?;
        if wants_count(&cell_opts) {
            write!(w, "\"Cells@odata.count\":{total},")?;
        }
        w.write_all(b"\"Cells\":[")?;
        write_cells(w, &model, &cs, &cell_opts, pick.as_deref())?;
        w.write_all(b"]}")
    };
    Ok(Some(Reply::new(status, Body::Stream(Arc::new(write)))))
}

/// A cellset's response before its cells: the object opened (`start`,
/// without its closing brace), then its long axes, written entity by entity
/// as the response is sent.
struct Head {
    start: Vec<u8>,
    axes: Option<(Vec<Node>, QueryOptions)>,
}

impl Head {
    /// The object so far, without its closing brace.
    fn write(&self, w: &mut dyn std::io::Write, model: &Model) -> std::io::Result<()> {
        w.write_all(&self.start)?;
        if let Some((list, axes)) = &self.axes {
            w.write_all(if self.start.len() > 1 { b",\"Axes\":[" } else { b"\"Axes\":[" })?;
            write_items(w, model, list, axes)?;
            w.write_all(b"]")?;
        }
        Ok(())
    }
}

/// Bytes of the long axes written before a response starts, to know they
/// can be written (see `cellset_head`).
const AXES_PROBE_BYTES: usize = 1 << 16;

/// What an axes probe writes: the bytes counted, and an end once enough
/// were (`Enough`).
struct Probe(usize);

#[derive(Debug)]
struct Enough;

impl std::fmt::Display for Enough {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("enough")
    }
}

impl std::error::Error for Enough {}

impl std::io::Write for Probe {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        if self.0 > AXES_PROBE_BYTES {
            return Err(std::io::Error::other(Enough));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A cellset without its cells as `render_entity` gives it, with the axes
/// written entity by entity (a long axis held as JSON values, a property
/// map behind every tuple and member, was most of such a response: 0.6 s
/// before the first byte for 200,000 rows) as the response is sent (they
/// were written into the head before it started and held until the last
/// cell was sent: peak memory audit 16). Their first `AXES_PROBE_BYTES`
/// are written before, to nowhere, to know they can be. `None` where that
/// does not apply or fails: the general rendering then answers, or says why
/// not.
fn cellset_head(
    model: &Model,
    cs: &Arc<Cellset>,
    rest: &QueryOptions,
    items: &[(&'static str, QueryOptions)],
    context: &str,
) -> Option<Head> {
    // The axes as the last of what is expanded beside the cells (they are
    // written after everything else), and all of them.
    let (_, axes) = items.iter().rfind(|(p, _)| !p.eq_ignore_ascii_case("Cells")).filter(|(p, _)| *p == "Axes")?;
    if axes.filter.is_some()
        || wants_count(axes)
        || !axes.orderby.is_empty()
        || axes.skip.is_some()
        || axes.top.is_some()
    {
        return None;
    }
    let node = Node::Cellset(cs.clone());
    let Some(Nav::Many(list)) = node.nav(model, "Axes") else { return None };
    if list.iter().all(|a| !matches!(a, Node::Axis(_, axis, _) if axis.tuples.len() >= STREAM_TUPLES)) {
        return None;
    }
    let others = QueryOptions {
        expand: rest.expand.iter().filter(|e| !e.property.eq_ignore_ascii_case("Axes")).cloned().collect(),
        ..rest.clone()
    };
    if others.expand.iter().any(|e| e.property == "*") {
        return None;
    }
    let mut head = render_entity(model, &node, &others).ok()?;
    prepend_context(&mut head, context.to_string());
    let mut start = serde_json::to_vec(&head).ok()?;
    start.pop();
    match write_items(&mut Probe(0), model, &list, axes) {
        Ok(()) => {}
        Err(e) if e.get_ref().is_some_and(|e| e.is::<Enough>()) => {}
        Err(_) => return None,
    }
    Some(Head { start, axes: Some((list, axes.clone())) })
}

/// `GET Cellsets('id')/Cells` for a large cellset, written cell by cell.
pub(super) fn stream_cell_collection(
    model: &Arc<Model>,
    cs: &Arc<Cellset>,
    opts: &QueryOptions,
    context: String,
) -> Option<Reply> {
    let n = cs.cells.read().len();
    if n < STREAM_CELLS || !streamable(opts) {
        return None;
    }
    // (A filter that cannot be worked out: the general form says why.)
    let (pick, total) = picked_cells(model, cs, opts).ok()?;
    let total = total.unwrap_or(n);
    let head = match wants_root_count(opts) {
        true => serde_json::to_vec(&json!({ "@odata.context": context, "@odata.count": total })).ok()?,
        false => serde_json::to_vec(&json!({ "@odata.context": context })).ok()?,
    };
    if compact_format() && opts.expand.is_empty() {
        COMPACT_WRITTEN.with(|c| c.set(true));
    }
    let (model, cs, opts) = (model.clone(), cs.clone(), opts.clone());
    let write = move |w: &mut dyn std::io::Write| -> std::io::Result<()> {
        w.write_all(&head[..head.len() - 1])?;
        w.write_all(b",\"value\":[")?;
        write_cells(w, &model, &cs, &opts, pick.as_deref())?;
        w.write_all(b"]}")
    };
    Some(Reply::new(200, Body::Stream(Arc::new(write))))
}

/// Cell options the streamed form covers: all of them (a `$filter` or an
/// `$orderby` picks the cells first, see `picked_cells`).
fn streamable(_: &QueryOptions) -> bool {
    true
}

/// The cells a cell `$filter` and `$orderby` leave, in their order (by
/// their numbers in the cellset), as far as the page asked for ends, and
/// how many they are; `None` for every cell in its own order. A cell is
/// a node here (an `Arc` and a number) while it is looked at, never a
/// JSON tree, and only its number is kept (a node was made for every cell
/// first, and every match kept as one: peak memory audit 20).
fn picked_cells(model: &Model, cs: &Arc<Cellset>, opts: &QueryOptions) -> R<(Option<Vec<usize>>, Option<usize>)> {
    if opts.filter.is_none() && opts.orderby.is_empty() {
        return Ok((None, None));
    }
    let n = cs.cells.read().len();
    let nodes = (0..n).map(|i| Node::Cell(cs.clone(), i));
    let (kept, total) = pick_items(model, nodes, opts, page_end(opts), true)?;
    let kept = kept
        .into_iter()
        .filter_map(|node| match node {
            Node::Cell(_, i) => Some(i),
            _ => None,
        })
        .collect();
    Ok((Some(kept), Some(total)))
}

/// The properties of a cell, in the order they are rendered.
const CELL_PROPS: [&str; 14] = [
    "Ordinal",
    "Status",
    "Value",
    "FormatString",
    "FormattedValue",
    "Updateable",
    "RuleDerived",
    "Annotated",
    "Consolidated",
    "NullIntersected",
    "Language",
    "HasPicklist",
    "PicklistValues",
    "HasDrillthrough",
];

/// Cells `from..to` without expansions, written straight from the cells:
/// the selected properties are worked out once (as `render_entity` selects
/// them for a cell), not a property map per cell.
fn write_cells_plain(
    w: &mut dyn std::io::Write,
    model: &Model,
    cs: &Arc<Cellset>,
    opts: &QueryOptions,
    from: usize,
    to: usize,
) -> std::io::Result<()> {
    write_cells_picked(w, model, cs, opts, from, to, None)
}

/// The cells of a box of a cellset (`GetPartition`): from one corner to
/// the other, in the order of their ordinals. The `k`th of them is worked
/// out when it is written (a list of the ordinals of every cell of the box
/// was made and held while they were sent).
pub(super) struct CellBox {
    /// The box's first cell, on each axis.
    lo: Vec<usize>,
    /// How many cells the box spans on each axis.
    extent: Vec<usize>,
    /// What a step along each axis adds to an ordinal.
    stride: Vec<usize>,
}

impl CellBox {
    /// The box between the cells at ordinals `a` and `b` of a cellset
    /// whose axes hold `sizes` tuples (the first axis fastest).
    pub(super) fn between(sizes: &[usize], a: usize, b: usize) -> CellBox {
        let coords = |mut o: usize| -> Vec<usize> {
            sizes
                .iter()
                .map(|s| {
                    let c = o % s;
                    o /= s;
                    c
                })
                .collect()
        };
        let (a, b) = (coords(a), coords(b));
        let lo: Vec<usize> = a.iter().zip(&b).map(|(x, y)| *x.min(y)).collect();
        let extent = a.iter().zip(&b).map(|(x, y)| x.max(y) - x.min(y) + 1).collect();
        let mut stride = Vec::with_capacity(sizes.len());
        let mut at = 1;
        for s in sizes {
            stride.push(at);
            at *= s;
        }
        CellBox { lo, extent, stride }
    }

    /// How many cells the box holds.
    pub(super) fn len(&self) -> usize {
        self.extent.iter().product()
    }

    /// The ordinal of the box's `k`th cell (the first axis fastest).
    pub(super) fn ordinal(&self, mut k: usize) -> usize {
        let mut ordinal = 0;
        for ((lo, extent), stride) in self.lo.iter().zip(&self.extent).zip(&self.stride) {
            ordinal += (lo + k % extent) * stride;
            k /= extent;
        }
        ordinal
    }
}

/// `GetPartition`'s answer: the cells of a box under `context`, written as
/// they are sent. With expansions a cell is rendered when it is its turn
/// (every cell of the box was rendered into one tree first, over two
/// kilobytes a cell with its members); the first is rendered
/// before the answer starts, to refuse what cannot be expanded.
pub(super) fn partition(
    model: &Model,
    cs: &Arc<Cellset>,
    opts: &QueryOptions,
    cells: CellBox,
    context: String,
) -> R<Reply> {
    let expanded = !opts.expand.is_empty();
    let cell = |model: &Model, cs: &Arc<Cellset>, opts: &QueryOptions, cells: &CellBox, k: usize| {
        render_entity(model, &Node::Cell(cs.clone(), cells.ordinal(k)), opts)
    };
    if expanded && compact_format() {
        // (Made compact as a whole: the general form.)
        let value = (0..cells.len()).map(|k| cell(model, cs, opts, &cells, k)).collect::<R<Vec<Value>>>()?;
        return Ok(Reply::json(200, json!({ "@odata.context": context, "value": value })));
    }
    if expanded {
        cell(model, cs, opts, &cells, 0)?;
    } else if compact_format() {
        // Written straight from the cells.
        COMPACT_WRITTEN.with(|c| c.set(true));
    }
    let head = serde_json::to_vec(&json!({ "@odata.context": context }))
        .map_err(|e| Reply::error(500, "500", e.to_string()))?;
    let (cs, opts, model) = (cs.clone(), opts.clone(), model.clone());
    let write = move |w: &mut dyn std::io::Write| -> std::io::Result<()> {
        w.write_all(&head[..head.len() - 1])?;
        w.write_all(b",\"value\":[")?;
        if expanded {
            let mut buf: Vec<u8> = Vec::with_capacity(1 << 16);
            for k in 0..cells.len() {
                if k > 0 {
                    buf.push(b',');
                }
                let v = cell(&model, &cs, &opts, &cells, k).map_err(|_| std::io::Error::other("cell"))?;
                serde_json::to_writer(&mut buf, &v)?;
                if buf.len() >= 1 << 15 {
                    w.write_all(&buf)?;
                    buf.clear();
                }
            }
            w.write_all(&buf)?;
        } else {
            write_cells_picked(w, &model, &cs, &opts, 0, cells.len(), Some(Pick::Within(&cells)))?;
        }
        w.write_all(b"]}")
    };
    Ok(Reply::new(200, Body::Stream(Arc::new(write))))
}

/// Which cells are written, where not all of them in order: those a list
/// names, or those of a box.
#[derive(Clone, Copy)]
pub(super) enum Pick<'a> {
    List(&'a [usize]),
    Within(&'a CellBox),
}

impl Pick<'_> {
    fn len(self) -> usize {
        match self {
            Pick::List(p) => p.len(),
            Pick::Within(b) => b.len(),
        }
    }

    fn at(self, k: usize) -> usize {
        match self {
            Pick::List(p) => p[k],
            Pick::Within(b) => b.ordinal(k),
        }
    }
}

/// [`write_cells_plain`] for the picked cells `from..to` when cells are
/// picked. In the compact format a cell is the array of its values.
pub(super) fn write_cells_picked(
    w: &mut dyn std::io::Write,
    model: &Model,
    cs: &Arc<Cellset>,
    opts: &QueryOptions,
    from: usize,
    to: usize,
    pick: Option<Pick<'_>>,
) -> std::io::Result<()> {
    let compact = compact_format();
    let explicit = opts.select.as_ref().filter(|sel| !sel.iter().any(|s| s == "*"));
    let chosen: Vec<usize> = match (&opts.select, explicit) {
        (_, Some(sel)) => {
            (0..CELL_PROPS.len()).filter(|i| sel.iter().any(|s| s.eq_ignore_ascii_case(CELL_PROPS[*i]))).collect()
        }
        // Cells show only Ordinal, Value and FormattedValue by default, or
        // what the query's CELL PROPERTIES named.
        (None, _) => (0..CELL_PROPS.len()).filter(|i| cs.cell_properties.contains(&CELL_PROPS[*i])).collect(),
        _ => (0..CELL_PROPS.len()).collect(),
    };
    // (What the query left out of its cells, where it is shown.)
    if chosen.iter().any(|p| Cellset::LAZY_PROPERTIES.contains(&CELL_PROPS[*p])) {
        cs.complete_flags(model);
    }
    // An entity whose key is not selected is identified by `@odata.id`.
    let with_id = !plain_metadata()
        && !compact
        && match (&opts.select, explicit) {
            (_, Some(sel)) => !sel.iter().any(|s| s.eq_ignore_ascii_case("Ordinal")),
            (None, _) => !cs.cell_properties.contains(&"Ordinal"),
            _ => false,
        };
    // (The id's start as JSON, made once: `"Cellsets('id')/Cells(`. A cell
    // adds its number and the end; a string was made and escaped per cell.)
    let mut id_start: Vec<u8> = Vec::new();
    serde_json::to_writer(&mut id_start, &format!("Cellsets{}/Cells(", key(&cs.id))).map_err(std::io::Error::other)?;
    id_start.pop();
    let mut buf: Vec<u8> = Vec::with_capacity(1 << 16);
    let text = |buf: &mut Vec<u8>, s: &str| serde_json::to_writer(buf, s).map_err(std::io::Error::other);
    let prop_prefixes: Vec<Vec<u8>> = chosen
        .iter()
        .enumerate()
        .map(|(idx, &p)| {
            let mut pre = Vec::new();
            if idx > 0 || with_id {
                pre.push(b',');
            }
            if !compact {
                pre.push(b'"');
                pre.extend_from_slice(CELL_PROPS[p].as_bytes());
                pre.extend_from_slice(b"\":");
            }
            pre
        })
        .collect();
    let default_three = !with_id && chosen.as_slice() == [0, 2, 4];
    let mut format_decimals: Vec<Option<usize>> = Vec::new();
    let mut at = from;
    while at < to {
        // The cells' lock is held for a stretch of cells, not for the
        // whole (possibly slow) transfer.
        let stop = to.min(at + 4096);
        {
            let cells = cs.cells.read();
            let (values, flags, fmt_ids, formats) = cells.raw_columns();
            if format_decimals.len() != formats.len() {
                format_decimals = formats.iter().map(|f| saltydb_core::mdx::format::plain_decimals(f)).collect();
            }
            if default_three {
                let (open, p0, p1, p2, close): (&[u8], &[u8], &[u8], &[u8], u8) = if compact {
                    (b"[", b"", b",", b",", b']')
                } else {
                    (b"{", b"\"Ordinal\":", b",\"Value\":", b",\"FormattedValue\":", b'}')
                };
                for k in at..stop {
                    let i = pick.map_or(k, |p| p.at(k));
                    let Some(&fl) = flags.get(i) else { break };
                    if k > from {
                        buf.push(b',');
                    }
                    buf.extend_from_slice(open);
                    buf.extend_from_slice(p0);
                    buf.extend_from_slice(itoa::Buffer::new().format(i).as_bytes());
                    buf.extend_from_slice(p1);
                    let raw = values[i];
                    let is_null = fl & crate::cellset::Cells::FLAG_NULL != 0;
                    let is_str = fl & crate::cellset::Cells::FLAG_STRING != 0;
                    if is_null {
                        buf.extend_from_slice(b"null");
                    } else if is_str {
                        text(&mut buf, cells.string_at(raw.to_bits()))?;
                    } else if raw.fract() == 0.0 && raw.abs() < 9.007_199_254_740_992e15 {
                        buf.extend_from_slice(itoa::Buffer::new().format(raw as i64).as_bytes());
                    } else if raw.is_finite() {
                        buf.extend_from_slice(zmij::Buffer::new().format_finite(raw).as_bytes());
                    } else {
                        buf.extend_from_slice(b"null");
                    }
                    buf.extend_from_slice(p2);
                    let hidden = fl & crate::cellset::Cells::FLAG_HIDDEN != 0;
                    if hidden {
                        buf.extend_from_slice(b"\"\"");
                    } else if is_str {
                        text(&mut buf, cells.string_at(raw.to_bits()))?;
                    } else {
                        let fidx = if fmt_ids.is_empty() { 0 } else { fmt_ids[i] as usize };
                        let x = if is_null { 0.0 } else { raw };
                        let plain = format_decimals.get(fidx).copied().flatten().is_some_and(|decimals| {
                            buf.push(b'"');
                            let done = saltydb_core::mdx::format::push_fixed(&mut buf, x, decimals);
                            if done {
                                buf.push(b'"');
                            } else {
                                buf.pop();
                            }
                            done
                        });
                        if !plain {
                            text(&mut buf, &saltydb_core::mdx::format::format_number(x, &formats[fidx]))?;
                        }
                    }
                    buf.push(close);
                }
            } else {
                for k in at..stop {
                    let i = pick.map_or(k, |p| p.at(k));
                    let Some(c) = cells.view(i) else { break };
                    let fidx = cells.format_index(i);
                    if k > from {
                        buf.push(b',');
                    }
                    buf.push(if compact { b'[' } else { b'{' });
                    if with_id {
                        buf.extend_from_slice(b"\"@odata.id\":");
                        buf.extend_from_slice(&id_start);
                        buf.extend_from_slice(itoa::Buffer::new().format(i).as_bytes());
                        buf.extend_from_slice(b")\"");
                    }
                    for (idx, &p) in chosen.iter().enumerate() {
                        buf.extend_from_slice(&prop_prefixes[idx]);
                        match p {
                            0 => buf.extend_from_slice(itoa::Buffer::new().format(i).as_bytes()),
                            1 => buf.extend_from_slice(if c.is_null { b"\"Null\"" } else { b"\"Data\"" }),
                            2 => match &c.value {
                                _ if c.is_null => buf.extend_from_slice(b"null"),
                                // (As `num` renders it: whole numbers as
                                // integers, the rest in their shortest form.)
                                crate::cellset::ValueView::Number(n)
                                    if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 =>
                                {
                                    buf.extend_from_slice(itoa::Buffer::new().format(*n as i64).as_bytes());
                                }
                                crate::cellset::ValueView::Number(n) if n.is_finite() => {
                                    buf.extend_from_slice(zmij::Buffer::new().format_finite(*n).as_bytes())
                                }
                                crate::cellset::ValueView::Number(_) => buf.extend_from_slice(b"null"),
                                crate::cellset::ValueView::String(s) => text(&mut buf, s)?,
                            },
                            3 => text(&mut buf, c.format_string)?,
                            // (A number in a plain format is written as its
                            // digits, with no string made of it.)
                            4 => {
                                let plain = match (&c.value, c.hidden) {
                                    (crate::cellset::ValueView::Number(n), false) => {
                                        format_decimals.get(fidx).copied().flatten().is_some_and(|decimals| {
                                            buf.push(b'"');
                                            let done = saltydb_core::mdx::format::push_fixed(
                                                &mut buf,
                                                if c.is_null { 0.0 } else { *n },
                                                decimals,
                                            );
                                            if done {
                                                buf.push(b'"');
                                            } else {
                                                buf.pop();
                                            }
                                            done
                                        })
                                    }
                                    _ => false,
                                };
                                if !plain {
                                    text(&mut buf, &c.formatted())?;
                                }
                            }
                            5 => {
                                let u: &[u8] = if c.restricted {
                                    b"268435713"
                                } else if c.calculated {
                                    b"268435460"
                                } else if c.rule_derived {
                                    b"268435716"
                                } else {
                                    b"258"
                                };
                                buf.extend_from_slice(u);
                            }
                            6 => buf.extend_from_slice(if c.calculated || c.rule_derived { b"true" } else { b"false" }),
                            8 => buf.extend_from_slice(if c.consolidated { b"true" } else { b"false" }),
                            10 => buf.extend_from_slice(b"1033"),
                            11 => buf.extend_from_slice(if c.picklist.is_some() { b"true" } else { b"false" }),
                            12 => {
                                let values: Vec<&String> = c.picklist.into_iter().flatten().collect();
                                serde_json::to_writer(&mut buf, &values).map_err(std::io::Error::other)?;
                            }
                            7 => buf.extend_from_slice(if c.annotated { b"true" } else { b"false" }),
                            13 => {
                                let coords = cells.coords(i);
                                buf.extend_from_slice(if has_drillthrough(model, cs, coords, c.hidden) {
                                    b"true"
                                } else {
                                    b"false"
                                });
                            }
                            // NullIntersected.
                            _ => buf.extend_from_slice(b"false"),
                        }
                    }
                    buf.push(if compact { b']' } else { b'}' });
                }
            }
        }
        w.write_all(&buf)?;
        buf.clear();
        at = stop;
    }
    Ok(())
}

/// Writes a cellset's cells (honoring `$skip` / `$top`), comma separated.
fn write_cells(
    w: &mut dyn std::io::Write,
    model: &Model,
    cs: &Arc<Cellset>,
    opts: &QueryOptions,
    pick: Option<&[usize]>,
) -> std::io::Result<()> {
    let pick = pick.map(Pick::List);
    let n = pick.map_or_else(|| cs.cells.read().len(), Pick::len);
    let skip = opts.skip.unwrap_or(0);
    let end = n.min(skip.saturating_add(opts.top.unwrap_or(usize::MAX)));
    if opts.expand.is_empty() {
        return match pick {
            Some(_) => write_cells_picked(w, model, cs, opts, skip.min(end), end, pick),
            None => write_cells_plain(w, model, cs, opts, skip.min(end), end),
        };
    }
    for k in skip.min(end)..end {
        if k > skip {
            w.write_all(b",")?;
        }
        let i = pick.map_or(k, |p| p.at(k));
        let v = render_entity(model, &Node::Cell(cs.clone(), i), opts).map_err(|_| std::io::Error::other("cell"))?;
        serde_json::to_writer(&mut *w, &v)?;
    }
    Ok(())
}

#[cfg(test)]
mod box_tests {
    use super::*;

    /// The cells of a box are those between its corners on every axis, in
    /// the order of their ordinals (the first axis fastest), whichever
    /// corner comes first.
    #[test]
    fn a_box_gives_the_ordinals_between_its_corners() {
        let sizes = [4, 3, 5];
        let coords = |o: usize| [o % 4, o / 4 % 3, o / 12];
        for (a, b) in [(0, 59), (59, 0), (5, 5), (6, 41), (41, 6), (3, 48), (13, 13 + 12 * 2 + 1)] {
            let (ca, cb) = (coords(a), coords(b));
            let within =
                |o: usize| (0..3).all(|x| coords(o)[x] >= ca[x].min(cb[x]) && coords(o)[x] <= ca[x].max(cb[x]));
            let expected: Vec<usize> = (0..60).filter(|o| within(*o)).collect();
            let cells = CellBox::between(&sizes, a, b);
            assert_eq!(cells.len(), expected.len(), "{a} {b}");
            assert_eq!((0..cells.len()).map(|k| cells.ordinal(k)).collect::<Vec<_>>(), expected, "{a} {b}");
        }
        // What a box holds does not grow with its cells.
        let large = CellBox::between(&[100_000, 100_000], 0, 100_000 * 100_000 - 1);
        assert_eq!((large.len(), large.ordinal(100_001)), (10_000_000_000, 100_001));
    }
}
