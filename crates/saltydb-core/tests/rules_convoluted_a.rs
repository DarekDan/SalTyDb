//! Convoluted cube rules, part A: uncommon string, date, math and element
//! functions, deeply nested branching, `CONTINUE` fallthrough, `STET`
//! carve-outs, control-flag driven logic, computed element names and mixed
//! string and numeric cells, read at leaves and totals, after writes, through
//! sandboxes and through MDX.
//!
//! Every expected value is worked out without the engine: by hand in a
//! comment, or by a plain Rust re-implementation of the rule over the input
//! data. Where docs/rules.md is silent on a function's semantics the test's
//! doc comment states what it assumes.

use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{AllowAll, MdxOptions};
use saltydb_core::{
    AttrValue, AttributeKind, CellValue, CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Op,
};

const N: ElementType = ElementType::Numeric;
const C: ElementType = ElementType::Consolidated;
const S: ElementType = ElementType::String;

struct M {
    db: Arc<Database>,
    _dir: tempfile::TempDir,
}

fn new() -> M {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Convoluted", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    M { db: Database::open(c).unwrap(), _dir: dir }
}

fn leaves(names: &[String]) -> Vec<(String, ElementType)> {
    names.iter().map(|n| (n.clone(), N)).collect()
}

fn names(prefix: &str, n: usize) -> Vec<String> {
    (0..n).map(|i| format!("{prefix}{i}")).collect()
}

impl M {
    fn exec(&self, ops: Vec<Op>) {
        self.db.execute(ops).unwrap();
    }

    fn dim<T: AsRef<str>>(&self, name: &str, elems: &[(T, ElementType)]) {
        self.exec(vec![Op::CreateDimension { name: name.into() }]);
        self.add(name, elems);
    }

    fn add<T: AsRef<str>>(&self, dim: &str, elems: &[(T, ElementType)]) {
        let ops = elems
            .iter()
            .map(|(e, t)| Op::AddElement {
                dimension: dim.into(),
                hierarchy: String::new(),
                name: e.as_ref().into(),
                element_type: *t,
            })
            .collect();
        self.exec(ops);
    }

    fn edges<T: AsRef<str>>(&self, dim: &str, parent: &str, kids: &[T]) {
        let w: Vec<(&str, f64)> = kids.iter().map(|k| (k.as_ref(), 1.0)).collect();
        self.wedges(dim, parent, &w);
    }

    fn wedges(&self, dim: &str, parent: &str, kids: &[(&str, f64)]) {
        let ops = kids
            .iter()
            .map(|(k, w)| Op::AddEdge {
                dimension: dim.into(),
                hierarchy: String::new(),
                parent: parent.into(),
                child: (*k).into(),
                weight: *w,
            })
            .collect();
        self.exec(ops);
    }

    fn attr(&self, dim: &str, name: &str, kind: AttributeKind) {
        self.exec(vec![Op::AddAttribute { dimension: dim.into(), name: name.into(), kind }]);
    }

    fn set_attr(&self, dim: &str, el: &str, attr: &str, v: AttrValue) {
        self.exec(vec![Op::SetAttribute {
            dimension: dim.into(),
            hierarchy: String::new(),
            element: el.into(),
            attribute: attr.into(),
            value: Some(v),
        }]);
    }

    fn sattr(&self, dim: &str, el: &str, attr: &str, v: &str) {
        self.set_attr(dim, el, attr, AttrValue::Text(v.into()));
    }

    fn nattr(&self, dim: &str, el: &str, attr: &str, v: f64) {
        self.set_attr(dim, el, attr, AttrValue::Number(v));
    }

    fn cube(&self, name: &str, dims: &[&str]) {
        self.exec(vec![Op::CreateCube { name: name.into(), dimensions: dims.iter().map(|d| (*d).into()).collect() }]);
    }

    fn coords(&self, cube: &str, at: &[&str]) -> Vec<u32> {
        let model = self.db.model();
        let specs: Vec<ElementSpec> = at.iter().map(|e| ElementSpec::new(*e)).collect();
        model.resolve(model.cube(cube).unwrap(), &specs).unwrap()
    }

    fn try_put(&self, cube: &str, at: &[&str], v: impl Into<CellValue>) -> saltydb_core::Result<()> {
        let coords = self.coords(cube, at);
        self.db
            .execute(vec![Op::WriteCells { cube: cube.into(), cells: vec![CellWrite { coords, value: v.into() }] }])
            .map(|_| ())
    }

    fn put(&self, cube: &str, at: &[&str], v: impl Into<CellValue>) {
        self.try_put(cube, at, v).unwrap_or_else(|e| panic!("write {cube} {at:?}: {e:?}"));
    }

    /// Many cells in one write.
    fn put_many<V: Into<CellValue>>(&self, cube: &str, cells: Vec<(Vec<String>, V)>) {
        let cells = cells
            .into_iter()
            .map(|(at, v)| {
                let at: Vec<&str> = at.iter().map(String::as_str).collect();
                CellWrite { coords: self.coords(cube, &at), value: v.into() }
            })
            .collect();
        self.exec(vec![Op::WriteCells { cube: cube.into(), cells }]);
    }

    /// Sets rules, insisting that they compile (rules that do not compile
    /// are stored inactive, which would make every check below meaningless).
    fn rules(&self, cube: &str, text: &str) {
        let model = self.db.model();
        let errors = saltydb_core::rules::check(text, &model, model.cube(cube).unwrap());
        assert!(errors.is_empty(), "rules of {cube} do not compile: {errors:?}");
        self.exec(vec![Op::SetRules { cube: cube.into(), rules: Some(text.into()) }]);
    }

    fn cell(&self, cube: &str, at: &[&str]) -> CellValue {
        let specs: Vec<ElementSpec> = at.iter().map(|e| ElementSpec::new(*e)).collect();
        self.db.read_cell(cube, &specs).unwrap_or_else(|e| panic!("read {cube} {at:?}: {e:?}"))
    }

    fn n(&self, cube: &str, at: &[&str]) -> f64 {
        match self.cell(cube, at) {
            CellValue::Number(n) => n,
            other => panic!("{cube} {at:?} is not a number: {other:?}"),
        }
    }

    fn s(&self, cube: &str, at: &[&str]) -> String {
        match self.cell(cube, at) {
            CellValue::String(s) => s.to_string(),
            other => panic!("{cube} {at:?} is not text: {other:?}"),
        }
    }

    /// Several cells read together (one evaluation, as a view reads them).
    fn many(&self, cube: &str, cells: &[Vec<&str>]) -> Vec<f64> {
        let model = self.db.model();
        let ids: Vec<Vec<u32>> = cells.iter().map(|c| self.coords(cube, c)).collect();
        let refs: Vec<&[u32]> = ids.iter().map(Vec::as_slice).collect();
        model.read_many(model.cube(cube).unwrap(), &refs).unwrap().iter().map(|v| v.as_number().unwrap()).collect()
    }

    fn sandbox(&self, owner: &str, name: &str) {
        self.exec(vec![Op::CreateSandbox { owner: owner.into(), name: name.into() }]);
    }

    fn sb_put(&self, owner: &str, name: &str, cube: &str, at: &[&str], v: impl Into<CellValue>) {
        let coords = self.coords(cube, at);
        self.exec(vec![Op::SandboxWrite {
            owner: owner.into(),
            name: name.into(),
            cube: cube.into(),
            cells: vec![CellWrite { coords, value: v.into() }],
        }]);
    }

    fn sb_n(&self, owner: &str, name: &str, cube: &str, at: &[&str]) -> f64 {
        let model = self.db.model();
        let view = model.sandbox(owner, name).unwrap().view(&model);
        let c = view.cube(cube).unwrap();
        let coords = self.coords(cube, at);
        view.read_cell(c, &coords).unwrap().as_number().unwrap()
    }

    fn mdx(&self, q: &str) -> Vec<String> {
        let query = saltydb_core::mdx::parse_query(q).unwrap();
        let r = saltydb_core::mdx::execute(&self.db.model(), &query, MdxOptions::default(), &AllowAll).unwrap();
        r.cells
            .iter()
            .map(|c| match &c.value {
                _ if c.is_null => "null".to_string(),
                CellValue::Number(n) => format!("{n}"),
                CellValue::String(s) => format!("'{s}'"),
            })
            .collect()
    }
}

fn approx(got: f64, want: f64, what: &str) {
    assert!((got - want).abs() <= 1e-9 * want.abs().max(1.0), "{what}: got {got}, expected {want}");
}

/// How the `@` comparisons see text (engine's documented reference
/// behaviour in scalar.rs: case and spaces do not count).
fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect()
}

// Civil dates (proleptic Gregorian), independent of the engine.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Serial date: days since 1960-01-01 (docs/rules.md).
fn serial(y: i64, m: i64, d: i64) -> i64 {
    days_from_civil(y, m, d) - days_from_civil(1960, 1, 1)
}

fn ymd(serial: i64) -> (i64, i64, i64) {
    civil_from_days(serial + days_from_civil(1960, 1, 1))
}

// ---------------------------------------------------------------------------
// String functions and computed element names
// ---------------------------------------------------------------------------

/// A ledger whose elimination centers mirror their twin with the sign
/// turned, the twin's name rebuilt by `DELET(!Center, SCAN('Echo', ...), 4)
/// | 'Main'`; other centers `STET` so they take written values. Hazards: a
/// computed name that does not exist (reads 0), totals mixing rule cells and
/// stored STET cells, and a write to the twin reaching the mirrored total.
#[test]
fn elimination_twin_named_by_delet_and_scan_mirrors_its_pre_center() {
    let m = new();
    let centers = ["North Main", "North Echo", "South Main", "South Echo", "West Main", "East Echo"];
    let mut el: Vec<(&str, ElementType)> = centers.iter().map(|c| (*c, N)).collect();
    el.push(("All Centers", C));
    m.dim("Center", &el);
    m.edges("Center", "All Centers", &centers);
    m.dim("Book", &[("Rev", N), ("Cost", N)]);
    m.dim("LedgerM", &[("Amt", N), ("Net", N)]);
    m.cube("Ledger", &["Center", "Book", "LedgerM"]);
    for (c, a, v) in [
        ("North Main", "Rev", 100.0),
        ("North Main", "Cost", 40.0),
        ("South Main", "Rev", 70.0),
        ("West Main", "Rev", 5.0),
        ("North Echo", "Rev", 999.0),
    ] {
        m.put("Ledger", &[c, a, "Amt"], v);
    }
    m.rules(
        "Ledger",
        "['Net'] = N: IF(SCAN('Echo', !Center) > 0,
            - DB('Ledger', DELET(!Center, SCAN('Echo', !Center), 4) | 'Main', !Book, 'Amt'),
            STET);",
    );
    // STET cells take writes.
    m.put("Ledger", &["North Main", "Rev", "Net"], 11.0);
    m.put("Ledger", &["West Main", "Rev", "Net"], 3.0);
    assert!(m.try_put("Ledger", &["North Echo", "Rev", "Net"], 1.0).is_err(), "a mirrored cell is a rule cell");
    // 'North Echo': SCAN = 7, DELET('North Echo', 7, 4) = 'North ', + 'Main'.
    assert_eq!(m.n("Ledger", &["North Echo", "Rev", "Net"]), -100.0);
    assert_eq!(m.n("Ledger", &["North Echo", "Cost", "Net"]), -40.0);
    assert_eq!(m.n("Ledger", &["South Echo", "Rev", "Net"]), -70.0);
    assert_eq!(m.n("Ledger", &["East Echo", "Rev", "Net"]), 0.0, "'East Main' does not exist");
    assert_eq!(m.n("Ledger", &["North Main", "Rev", "Net"]), 11.0);
    // 11 - 100 + 0 - 70 + 3 + 0.
    assert_eq!(m.n("Ledger", &["All Centers", "Rev", "Net"]), -156.0);
    assert_eq!(m.n("Ledger", &["All Centers", "Cost", "Net"]), -40.0);
    m.put("Ledger", &["South Main", "Rev", "Amt"], 90.0);
    assert_eq!(m.n("Ledger", &["South Echo", "Rev", "Net"]), -90.0);
    assert_eq!(m.n("Ledger", &["All Centers", "Rev", "Net"]), -176.0);

    // At scale (kernels evaluate totals over 256 leaves or more), with the
    // centers added after the rules were set.
    let pairs = 150;
    let mut el = Vec::new();
    for k in 0..pairs {
        el.push((format!("P{k} Main"), N));
        el.push((format!("P{k} Echo"), N));
    }
    m.add("Center", &el);
    let kids: Vec<String> = el.iter().map(|(e, _)| e.clone()).collect();
    m.edges("Center", "All Centers", &kids);
    let mut cells = Vec::new();
    let mut want = -176.0;
    for k in 0..pairs {
        let v = (k + 1) as f64;
        cells.push((vec![format!("P{k} Main"), "Rev".into(), "Amt".into()], v));
        want -= v;
        if k % 3 == 0 {
            // A STET cell's own value.
            cells.push((vec![format!("P{k} Main"), "Rev".into(), "Net".into()], 1000.0 + k as f64));
            want += 1000.0 + k as f64;
        }
        if k % 4 == 0 {
            // Not read by the mirror.
            cells.push((vec![format!("P{k} Echo"), "Rev".into(), "Amt".into()], 5.0));
        }
    }
    m.put_many("Ledger", cells);
    assert_eq!(m.n("Ledger", &["P7 Echo", "Rev", "Net"]), -8.0);
    assert_eq!(m.n("Ledger", &["All Centers", "Rev", "Net"]), want, "total over 306 centers");
    m.put("Ledger", &["P8 Main", "Rev", "Amt"], 109.0);
    assert_eq!(m.n("Ledger", &["All Centers", "Rev", "Net"]), want - 100.0, "after a Main write");
}

/// A version's fiscal year is the digits after 'FY' in a text attribute,
/// cut out with `SUBST(a, 3, LONG(a) - 2)` and read by `NUMBR`; the branch
/// and a second, shorter `SUBST` (which catches a space in 'FY 2027' and so
/// reads ' 202') decide. Hazards: SUBST one past the end ('FY' gives ''),
/// NUMBR of a part with a space, and an attribute write changing the branch.
#[test]
fn fiscal_year_cut_from_an_attribute_by_subst_and_long_drives_the_branch() {
    let m = new();
    m.dim("Edition", &[("V1", N), ("V2", N), ("V3", N), ("V4", N), ("All Editions", C)]);
    m.edges("Edition", "All Editions", &["V1", "V2", "V3", "V4"]);
    m.attr("Edition", "Fiscal", AttributeKind::String);
    for (v, f) in [("V1", "FY2025"), ("V2", "FY2026"), ("V3", "FY 2027"), ("V4", "FY")] {
        m.sattr("Edition", v, "Fiscal", f);
    }
    m.dim("PlanM", &[("Base", N), ("Out", N)]);
    m.cube("Plan", &["Edition", "PlanM"]);
    for (v, b) in [("V1", 10.0), ("V2", 3.0), ("V3", 2.0), ("V4", 7.0)] {
        m.put("Plan", &[v, "Base"], b);
    }
    m.rules(
        "Plan",
        "['Out'] = N: IF(NUMBR(SUBST(ATTRS('Edition', !Edition, 'Fiscal'), 3,
                LONG(ATTRS('Edition', !Edition, 'Fiscal')) - 2)) >= 2026,
            ['Base'] * (NUMBR(SUBST(ATTRS('Edition', !Edition, 'Fiscal'), 3, 4)) - 2020),
            -['Base']);",
    );
    // V1: 2025 < 2026: -10. V2: 3 * (2026 - 2020) = 18. V3: ' 2027' >= 2026,
    // SUBST(.., 3, 4) = ' 202': 2 * (202 - 2020) = -3636. V4: '' -> 0: -7.
    for (v, want) in [("V1", -10.0), ("V2", 18.0), ("V3", -3636.0), ("V4", -7.0)] {
        assert_eq!(m.n("Plan", &[v, "Out"]), want, "{v}");
    }
    assert_eq!(m.n("Plan", &["All Editions", "Out"]), -3635.0);
    m.sattr("Edition", "V1", "Fiscal", "FY2030");
    // V1: 10 * 10 = 100; total 100 + 18 - 3636 - 7.
    assert_eq!(m.n("Plan", &["V1", "Out"]), 100.0);
    assert_eq!(m.n("Plan", &["All Editions", "Out"]), -3525.0);
}

/// A label put together from TRIM, LOWER, CAPIT, UPPER, SUBST, LONG and STR,
/// at leaves and at a total (S: statements hold every level). Assumes, as
/// the reference documents, that TRIM removes leading and trailing blanks
/// only (inner double spaces stay) and that CAPIT capitalises the first
/// letter of every space-separated word (the text is lowered first, so what
/// it does to later letters does not matter).
#[test]
fn label_from_trim_lower_capit_upper_subst_and_str_at_every_level() {
    let m = new();
    m.dim("Item", &[("kiln01", N), ("glaze7", N), ("x", N), ("All", C)]);
    m.edges("Item", "All", &["kiln01", "glaze7", "x"]);
    m.attr("Item", "Desc", AttributeKind::String);
    m.sattr("Item", "kiln01", "Desc", "  hot KILN  ware ");
    m.sattr("Item", "glaze7", "Desc", "GLAZE");
    m.dim("KitM", &[("Qty", N), ("Label", S)]);
    m.cube("Kit", &["Item", "KitM"]);
    m.rules(
        "Kit",
        "['Label'] = S: CAPIT(LOWER(TRIM(ATTRS('Item', !Item, 'Desc')))) | '-' | UPPER(SUBST(!Item, 1, 3))
            | STR(LONG(!Item), 2, 0);",
    );
    assert_eq!(m.s("Kit", &["kiln01", "Label"]), "Hot Kiln  Ware-KIL 6");
    assert_eq!(m.s("Kit", &["glaze7", "Label"]), "Glaze-GLA 6");
    assert_eq!(m.s("Kit", &["x", "Label"]), "-X 1", "no description; SUBST past the end gives what there is");
    assert_eq!(m.s("Kit", &["All", "Label"]), "-ALL 3");
}

/// A zero-padded code: `FILL('0', 6 - LONG(TRIM(STR(n, 6, 0)))) | TRIM(STR(...))`.
/// STR right-justifies in the width and rounds (7.6 -> 8); a negative keeps
/// its sign inside the padding; an empty input is '0'.
#[test]
fn zero_padded_code_from_fill_long_trim_and_str() {
    let m = new();
    m.dim("Item", &[("i1", N), ("i2", N), ("i3", N), ("i4", N), ("i5", N)]);
    m.dim("CodeM", &[("Seq", N), ("Code", S)]);
    m.cube("Codes", &["Item", "CodeM"]);
    for (i, v) in [("i1", 42.0), ("i2", 123_456.0), ("i3", 7.6), ("i5", -3.0)] {
        m.put("Codes", &[i, "Seq"], v);
    }
    m.rules("Codes", "['Code'] = S: FILL('0', 6 - LONG(TRIM(STR(['Seq'], 6, 0)))) | TRIM(STR(['Seq'], 6, 0));");
    for (i, want) in [("i1", "000042"), ("i2", "123456"), ("i3", "000008"), ("i4", "000000"), ("i5", "0000-3")] {
        assert_eq!(m.s("Codes", &[i, "Code"]), want, "{i}");
    }
    m.put("Codes", &["i4", "Seq"], 99.0);
    assert_eq!(m.s("Codes", &["i4", "Code"]), "000099", "a write reaches a text rule over a number");
}

/// A tag made of `INSRT('-', !Part, 3)` and a check letter
/// `CHAR(65 + MOD(CODE(!Part, 1) + CODE(!Part, 2), 26))`; INSRT at one past
/// the end appends. Expected values from the character codes in plain Rust.
#[test]
fn tag_with_insrt_and_a_check_letter_from_code_mod_char() {
    let m = new();
    let parts = ["AB12", "ZZ9", "kq"];
    let el: Vec<(&str, ElementType)> = parts.iter().map(|p| (*p, N)).collect();
    m.dim("Part", &el);
    m.dim("TagM", &[("Tag", S)]);
    m.cube("Tags", &["Part", "TagM"]);
    m.rules("Tags", "['Tag'] = S: INSRT('-', !Part, 3) | CHAR(65 + MOD(CODE(!Part, 1) + CODE(!Part, 2), 26));");
    for p in parts {
        let cs: Vec<char> = p.chars().collect();
        let mut tag: String = cs[..2].iter().collect();
        tag.push('-');
        tag.extend(cs[2..].iter());
        let check = 65 + (cs[0] as u32 + cs[1] as u32) % 26;
        tag.push(char::from_u32(check).unwrap());
        assert_eq!(m.s("Tags", &[p, "Tag"]), tag, "{p}");
    }
    // By hand for one: A(65) + B(66) = 131, 131 mod 26 = 1, CHAR(66) = 'B'.
    assert_eq!(m.s("Tags", &["AB12", "Tag"]), "AB-12B");
}

/// Numbers read out of text cells by NUMBR (documented: characters that
/// cannot be part of a number are dropped, parentheses negate, '1e3' is
/// 1000, text without a number is 0) multiply a quantity; the total follows
/// a later write of a text cell (a text write must reach a numeric rule).
#[test]
fn numbr_of_text_cells_feeds_a_numeric_total_that_follows_text_writes() {
    let m = new();
    let lines = ["l1", "l2", "l3", "l4", "l5"];
    let mut el: Vec<(&str, ElementType)> = lines.iter().map(|l| (*l, N)).collect();
    el.push(("All", C));
    m.dim("Line", &el);
    m.edges("Line", "All", &lines);
    m.dim("RawM", &[("Raw", S), ("Qty", N), ("Val", N)]);
    m.cube("Raws", &["Line", "RawM"]);
    for (l, raw) in [("l1", "(1,250.50)"), ("l2", "$300"), ("l3", "12%"), ("l4", "1e3"), ("l5", "n/a")] {
        m.put("Raws", &[l, "Raw"], raw);
        m.put("Raws", &[l, "Qty"], 2.0);
    }
    m.rules("Raws", "['Val'] = N: NUMBR(['Raw']) * ['Qty'];");
    for (l, want) in [("l1", -2501.0), ("l2", 600.0), ("l3", 24.0), ("l4", 2000.0), ("l5", 0.0)] {
        assert_eq!(m.n("Raws", &[l, "Val"]), want, "{l}");
    }
    // -2501 + 600 + 24 + 2000 + 0.
    assert_eq!(m.n("Raws", &["All", "Val"]), 123.0);
    m.put("Raws", &["l2", "Raw"], "$1,000");
    assert_eq!(m.n("Raws", &["All", "Val"]), 1523.0);
}

fn band(score: f64) -> &'static str {
    match score {
        s if s >= 95.0 => "A+",
        s if s >= 90.0 => "A",
        s if s >= 85.0 => "B+",
        s if s >= 80.0 => "B",
        s if s >= 75.0 => "C+",
        s if s >= 70.0 => "C",
        s if s >= 60.0 => "D",
        s if s > 0.0 => "F",
        s if s < 0.0 => "ERR",
        _ => "NONE",
    }
}

fn points(b: &str) -> f64 {
    match b {
        "A+" => 4.3,
        "A" => 4.0,
        "B+" => 3.3,
        "B" => 3.0,
        "C+" | "C" => 2.0,
        "NONE" => 0.0,
        "ERR" => -1.0,
        _ => 0.5,
    }
}

/// A text band from a ten-deep IF chain over a number, read back by two
/// numeric rules (`SUBST(['Band'], 1, 1) @= 'A'` and a seven-deep chain with
/// SCAN), and their totals over 300 students (kernels): numbers to text to
/// numbers.
#[test]
fn ten_deep_text_band_read_back_by_numeric_rules_and_totals() {
    let m = new();
    let scores = [
        96.0, 95.0, 94.99, 90.0, 89.999, 85.0, 84.0, 80.0, 79.5, 75.0, 74.0, 70.0, 69.0, 60.0, 59.9, 0.1, 0.0, -5.0,
        100.0, 88.0, 77.0, 66.0, 55.0, 44.0, 33.0, 22.0, 11.0, 91.0, 82.0, 73.0,
    ];
    let scores: Vec<f64> =
        scores.iter().copied().chain((0..270).map(|k| ((k * 37) % 1100) as f64 / 10.0 - 5.0)).collect();
    let studs = names("s", scores.len());
    let mut el = leaves(&studs);
    el.push(("All".into(), C));
    m.dim("Stu", &el);
    m.edges("Stu", "All", &studs);
    m.dim("GradeM", &[("Score", N), ("Band", S), ("IsA", N), ("Pts", N)]);
    m.cube("Grades", &["Stu", "GradeM"]);
    let cells: Vec<(Vec<String>, f64)> = studs
        .iter()
        .zip(&scores)
        .filter(|(_, v)| **v != 0.0)
        .map(|(s, v)| (vec![s.clone(), "Score".into()], *v))
        .collect();
    m.put_many("Grades", cells);
    m.rules(
        "Grades",
        "['Band'] = S: IF(['Score'] >= 95, 'A+', IF(['Score'] >= 90, 'A', IF(['Score'] >= 85, 'B+',
            IF(['Score'] >= 80, 'B', IF(['Score'] >= 75, 'C+', IF(['Score'] >= 70, 'C',
            IF(['Score'] >= 60, 'D', IF(['Score'] > 0, 'F', IF(['Score'] < 0, 'ERR', 'NONE')))))))));
         ['IsA'] = N: IF(SUBST(['Band'], 1, 1) @= 'A', 1, 0);
         ['Pts'] = N: IF(['Band'] @= 'A+', 4.3, IF(['Band'] @= 'A', 4, IF(['Band'] @= 'B+', 3.3,
            IF(['Band'] @= 'B', 3, IF(SCAN('C', ['Band']) = 1, 2, IF(['Band'] @= 'NONE', 0,
            IF(['Band'] @= 'ERR', -1, 0.5)))))));",
    );
    let is_a = |b: &str| if b.starts_with('A') { 1.0 } else { 0.0 };
    // The totals first, before any leaf has been read on its own.
    let total_a: f64 = scores.iter().map(|v| is_a(band(*v))).sum();
    let total_pts: f64 = scores.iter().map(|v| points(band(*v))).sum();
    assert_eq!(m.n("Grades", &["All", "IsA"]), total_a);
    approx(m.n("Grades", &["All", "Pts"]), total_pts, "total points");
    for (s, v) in studs.iter().zip(scores.iter().copied()) {
        let b = band(v);
        assert_eq!(m.s("Grades", &[s, "Band"]), b, "{s} {v}");
        assert_eq!(m.n("Grades", &[s, "IsA"]), is_a(b), "{s}");
        approx(m.n("Grades", &[s, "Pts"]), points(b), s);
    }
    // (A write that moves a band: see
    // `a_total_over_a_numeric_rule_reading_a_text_rule_follows_its_inputs`.)
}

/// Text bands (an S: rule over a stored number) read by a numeric rule:
/// after the number under one band is written, the leaf reads the new band
/// and a total read before must follow it, whether read alone or with a leaf
/// (a slice), and whether the text rule is in the same cube or read through
/// `DB` from another. Expected: 20 leaves of 1; the written one becomes 4,
/// so the total goes from 20 to 23.
#[test]
#[ignore = "finding: a total over a numeric rule reading a text rule cell keeps its old value after the text rule's input is written"]
fn a_total_over_a_numeric_rule_reading_a_text_rule_follows_its_inputs() {
    let build = |measures: &[(&str, ElementType)]| {
        let m = new();
        let items = names("k", 20);
        let mut el = leaves(&items);
        el.push(("All".into(), C));
        m.dim("Item", &el);
        m.edges("Item", "All", &items);
        m.dim("GM", measures);
        m.cube("G", &["Item", "GM"]);
        let cells: Vec<(Vec<String>, f64)> = items.iter().map(|i| (vec![i.clone(), "Score".into()], 50.0)).collect();
        m.put_many("G", cells);
        m
    };
    // The same cube, read alone.
    let m = build(&[("Score", N), ("Band", S), ("Pts", N)]);
    m.rules("G", "['Band'] = S: IF(['Score'] >= 95, 'A', 'F');\n['Pts'] = N: IF(['Band'] @= 'A', 4, 1);");
    assert_eq!(m.n("G", &["All", "Pts"]), 20.0);
    m.put("G", &["k0", "Score"], 99.0);
    assert_eq!(m.s("G", &["k0", "Band"]), "A");
    assert_eq!(m.n("G", &["k0", "Pts"]), 4.0);
    assert_eq!(m.n("G", &["All", "Pts"]), 23.0, "same cube, total read alone");
    // Read with a leaf (a slice).
    assert_eq!(m.many("G", &[vec!["All", "Pts"], vec!["k1", "Pts"]]), [23.0, 1.0]);
    m.put("G", &["k1", "Score"], 96.0);
    assert_eq!(m.many("G", &[vec!["All", "Pts"], vec!["k1", "Pts"]]), [26.0, 4.0], "same cube, slice");
    // The text rule in another cube, read through DB.
    let m = build(&[("Score", N), ("Band", S)]);
    m.dim("BM", &[("Pts", N)]);
    m.cube("B", &["Item", "BM"]);
    m.rules("G", "['Band'] = S: IF(['Score'] >= 95, 'A', 'F');");
    m.rules("B", "['Pts'] = N: IF(DB('G', !Item, 'Band') @= 'A', 4, 1);");
    assert_eq!(m.n("B", &["All", "Pts"]), 20.0);
    m.put("G", &["k0", "Score"], 99.0);
    assert_eq!(m.n("B", &["k0", "Pts"]), 4.0);
    assert_eq!(m.n("B", &["All", "Pts"]), 23.0, "other cube");
}

/// `@=`, `@<` and `@<>` on attribute text in a three-deep chain. Assumes
/// the reference's text comparison (documented in the engine's scalar.rs):
/// case and spaces do not count, so 'COSTCENTER' and ' cost  center ' equal
/// 'cost center'; an unset attribute is '' and sorts before 'm'.
#[test]
fn text_comparisons_without_case_or_spaces_in_a_branch_chain() {
    let m = new();
    let units = ["u1", "u2", "u3", "u4", "u5", "u6"];
    let mut el: Vec<(&str, ElementType)> = units.iter().map(|u| (*u, N)).collect();
    el.push(("All", C));
    m.dim("Unit", &el);
    m.edges("Unit", "All", &units);
    m.attr("Unit", "Kind", AttributeKind::String);
    let kinds = ["Cost Center", "COSTCENTER", " cost  center ", "labour", "zinc", ""];
    for (u, k) in units.iter().zip(kinds) {
        if !k.is_empty() {
            m.sattr("Unit", u, "Kind", k);
        }
    }
    m.dim("UnitM", &[("Code", N)]);
    m.cube("Units", &["Unit", "UnitM"]);
    m.rules(
        "Units",
        "['Code'] = N: IF(ATTRS('Unit', !Unit, 'Kind') @= 'cost center', 1,
            IF(ATTRS('Unit', !Unit, 'Kind') @< 'm', 2, IF(ATTRS('Unit', !Unit, 'Kind') @<> '', 3, 4)));",
    );
    let mut total = 0.0;
    for (u, k) in units.iter().zip(kinds) {
        let want = if norm(k) == norm("cost center") {
            1.0
        } else if norm(k) < norm("m") {
            2.0
        } else if !norm(k).is_empty() {
            3.0
        } else {
            4.0
        };
        assert_eq!(m.n("Units", &[u, "Code"]), want, "{u} {k:?}");
        total += want;
    }
    // 1 + 1 + 1 + 2 + 3 + 2.
    assert_eq!(total, 10.0);
    assert_eq!(m.n("Units", &["All", "Code"]), total);
}

// ---------------------------------------------------------------------------
// Time offsets
// ---------------------------------------------------------------------------

/// A balance rolled forward where the period before is
/// `DIMNM('Span', DIMIX(...) - 1)` but the dimension's order interleaves
/// half-year totals with the months: `DTYPE(...) @= 'C'` detects a total in
/// the way and steps back two (or seeds January). Hazards: reading the
/// chain at leaves and totals, and a mid-year write rolling to every later
/// month.
#[test]
fn balance_rolled_over_interleaved_totals_with_dtype_guard() {
    let m = new();
    m.dim(
        "Span",
        &[("Year", C), ("H1", C), ("Mo1", N), ("Mo2", N), ("Mo3", N), ("H2", C), ("Mo4", N), ("Mo5", N), ("Mo6", N)],
    );
    m.edges("Span", "H1", &["Mo1", "Mo2", "Mo3"]);
    m.edges("Span", "H2", &["Mo4", "Mo5", "Mo6"]);
    m.edges("Span", "Year", &["H1", "H2"]);
    m.dim("Depot", &[("d1", N), ("d2", N), ("All Depots", C)]);
    m.edges("Depot", "All Depots", &["d1", "d2"]);
    m.dim("BalM", &[("Seed", N), ("Flow", N), ("Open", N), ("Close", N)]);
    m.cube("Bal", &["Depot", "Span", "BalM"]);
    let months = ["Mo1", "Mo2", "Mo3", "Mo4", "Mo5", "Mo6"];
    let mut flows = [[10.0, -5.0, 0.0, 7.0, 3.0, -20.0], [0.0, 4.0, 0.0, 0.0, 1.0, 0.0]];
    let seeds = [100.0, 0.0];
    m.put("Bal", &["d1", "Mo1", "Seed"], seeds[0]);
    for (d, f) in ["d1", "d2"].iter().zip(flows) {
        for (mo, v) in months.iter().zip(f) {
            if v != 0.0 {
                m.put("Bal", &[d, mo, "Flow"], v);
            }
        }
    }
    m.rules(
        "Bal",
        "['Open'] = N: IF(DTYPE('Span', DIMNM('Span', DIMIX('Span', !Span) - 1)) @= 'C',
                IF(!Span @= 'Mo1', ['Seed'], DB('Bal', !Depot, DIMNM('Span', DIMIX('Span', !Span) - 2), 'Close')),
                DB('Bal', !Depot, DIMNM('Span', DIMIX('Span', !Span) - 1), 'Close'));
         ['Close'] = N: ['Open'] + ['Flow'];",
    );
    let check = |flows: &[[f64; 6]; 2], what: &str| {
        let mut all_year = 0.0;
        for (di, d) in ["d1", "d2"].iter().enumerate() {
            let mut bal = seeds[di];
            let mut closes = Vec::new();
            for (mi, mo) in months.iter().enumerate() {
                assert_eq!(m.n("Bal", &[d, mo, "Open"]), bal, "{what} {d} {mo} open");
                bal += flows[di][mi];
                assert_eq!(m.n("Bal", &[d, mo, "Close"]), bal, "{what} {d} {mo} close");
                closes.push(bal);
            }
            let h1: f64 = closes[..3].iter().sum();
            let year: f64 = closes.iter().sum();
            assert_eq!(m.n("Bal", &[d, "H1", "Close"]), h1, "{what} {d} H1");
            assert_eq!(m.n("Bal", &[d, "Year", "Close"]), year, "{what} {d} Year");
            all_year += year;
        }
        assert_eq!(m.n("Bal", &["All Depots", "Year", "Close"]), all_year, "{what} all");
    };
    check(&flows, "before");
    m.put("Bal", &["d1", "Mo2", "Flow"], 50.0);
    flows[0][1] = 50.0;
    check(&flows, "after a February write");
}

/// The last month of a quarter is found by
/// `ELCOMP(parent, ELCOMPN(parent)) @= !Span` (quarters of 3 and 2
/// months) and takes the quarter's total read from the consolidated parent;
/// the year of it equals the year's flow. A write to a quarter's first month
/// reaches its last month's value.
#[test]
fn quarter_end_found_by_elcomp_of_elpar_takes_the_quarter_total() {
    let m = new();
    m.dim("Item", &[("a", N), ("b", N), ("All", C)]);
    m.edges("Item", "All", &["a", "b"]);
    m.dim("Span", &[("m1", N), ("m2", N), ("m3", N), ("m4", N), ("m5", N), ("Qa", C), ("Qb", C), ("Year", C)]);
    m.edges("Span", "Qa", &["m1", "m2", "m3"]);
    m.edges("Span", "Qb", &["m4", "m5"]);
    m.edges("Span", "Year", &["Qa", "Qb"]);
    m.dim("QM", &[("Flow", N), ("QEnd", N)]);
    m.cube("Qtr", &["Item", "Span", "QM"]);
    for (p, v) in [("m1", 1.0), ("m2", 2.0), ("m3", 3.0), ("m4", 4.0), ("m5", 5.0)] {
        m.put("Qtr", &["a", p, "Flow"], v);
    }
    m.put("Qtr", &["b", "m2", "Flow"], 10.0);
    m.put("Qtr", &["b", "m4", "Flow"], 20.0);
    m.rules(
        "Qtr",
        "['QEnd'] = N: IF(ELCOMP('Span', ELPAR('Span', !Span, 1),
                ELCOMPN('Span', ELPAR('Span', !Span, 1))) @= !Span,
            DB('Qtr', !Item, ELPAR('Span', !Span, 1), 'Flow'), 0);",
    );
    for (i, p, want) in [("a", "m3", 6.0), ("a", "m5", 9.0), ("b", "m3", 10.0), ("b", "m5", 20.0), ("a", "m2", 0.0)] {
        assert_eq!(m.n("Qtr", &[i, p, "QEnd"]), want, "{i} {p}");
    }
    assert_eq!(m.n("Qtr", &["All", "Qa", "QEnd"]), 16.0);
    assert_eq!(m.n("Qtr", &["All", "Year", "QEnd"]), 45.0);
    assert_eq!(m.n("Qtr", &["All", "Year", "QEnd"]), m.n("Qtr", &["All", "Year", "Flow"]));
    m.put("Qtr", &["a", "m1", "Flow"], 100.0);
    assert_eq!(m.n("Qtr", &["a", "m3", "QEnd"]), 105.0);
    assert_eq!(m.n("Qtr", &["All", "Year", "QEnd"]), 144.0);
}

/// ELPAR with an index and ELPARN on an element with two parents (added in
/// the same order as elements and edges, so either ordering gives the same
/// first parent), and a rule multiplying by the parent count, summed over a
/// total that holds the element through both parents.
#[test]
fn elpar_and_elparn_on_an_element_with_two_parents() {
    let m = new();
    m.dim("Org", &[("GroupA", C), ("GroupB", C), ("Top", C), ("Shared", N), ("Solo", N)]);
    m.edges("Org", "GroupA", &["Shared", "Solo"]);
    m.edges("Org", "GroupB", &["Shared"]);
    m.edges("Org", "Top", &["GroupA", "GroupB"]);
    m.dim("OrgM", &[("Amt", N), ("Dbl", N), ("Path", S)]);
    m.cube("Orgs", &["Org", "OrgM"]);
    m.put("Orgs", &["Shared", "Amt"], 5.0);
    m.put("Orgs", &["Solo", "Amt"], 3.0);
    m.rules(
        "Orgs",
        "['Path'] = S: ELPAR('Org', !Org, 1) | '/' | ELPAR('Org', !Org, 2) | '/' | STR(ELPARN('Org', !Org), 1, 0);
         ['Dbl'] = N: ['Amt'] * ELPARN('Org', !Org);",
    );
    assert_eq!(m.s("Orgs", &["Shared", "Path"]), "GroupA/GroupB/2");
    assert_eq!(m.s("Orgs", &["Solo", "Path"]), "GroupA//1");
    assert_eq!(m.s("Orgs", &["GroupA", "Path"]), "Top//1");
    assert_eq!(m.s("Orgs", &["Top", "Path"]), "//0");
    assert_eq!(m.n("Orgs", &["Shared", "Dbl"]), 10.0);
    assert_eq!(m.n("Orgs", &["GroupA", "Dbl"]), 13.0);
    assert_eq!(m.n("Orgs", &["GroupB", "Dbl"]), 10.0);
    // Top = GroupA + GroupB.
    assert_eq!(m.n("Orgs", &["Top", "Dbl"]), 23.0);
    assert_eq!(m.n("Orgs", &["Top", "Amt"]), 13.0);
}

/// One unqualified statement with a formula per level (`ELLEV` 0, 1 and
/// higher): at totals `['Num']` and `['Den']` read the consolidated values, so
/// the ratio is a ratio of sums, not a sum of ratios.
#[test]
fn level_dependent_ratio_from_one_unqualified_statement() {
    let m = new();
    m.dim("Item", &[("a", N), ("b", N), ("c", N), ("G1", C), ("Top", C)]);
    m.edges("Item", "G1", &["a", "b"]);
    m.edges("Item", "Top", &["G1", "c"]);
    m.dim("RM", &[("Num", N), ("Den", N), ("R", N)]);
    m.cube("Ratios", &["Item", "RM"]);
    for (i, a, b) in [("a", 3.0, 2.0), ("b", 1.0, 0.0), ("c", 5.0, 6.0)] {
        m.put("Ratios", &[i, "Num"], a);
        if b != 0.0 {
            m.put("Ratios", &[i, "Den"], b);
        }
    }
    m.rules(
        "Ratios",
        r"['R'] = IF(ELLEV('Item', !Item) = 0, ['Num'] \ ['Den'],
            IF(ELLEV('Item', !Item) = 1, (['Num'] \ ['Den']) * 100, ROUND((['Num'] \ ['Den']) * 1000)));",
    );
    approx(m.n("Ratios", &["a", "R"]), 1.5, "a");
    assert_eq!(m.n("Ratios", &["b", "R"]), 0.0, "\\ by zero");
    approx(m.n("Ratios", &["c", "R"]), 5.0 / 6.0, "c");
    // G1: Num 4, Den 2: 2 * 100. Top (level 2): Num 9, Den 8: 1.125 * 1000.
    approx(m.n("Ratios", &["G1", "R"]), 200.0, "G1");
    approx(m.n("Ratios", &["Top", "R"]), 1125.0, "Top");
}

// ---------------------------------------------------------------------------
// Control flags, CONTINUE and STET
// ---------------------------------------------------------------------------

/// Edition (Booked, Plan, Draft; Current Set = Booked + Plan; Plan backfills),
/// Line (Tweak, Base, Rest), a flags cube and a Flow cube whose Figure is
/// decided by three statements chained by CONTINUE.
fn flag_model(m: &M) {
    m.dim("Edition", &[("Booked", N), ("Plan", N), ("Draft", N), ("Current Set", C)]);
    m.edges("Edition", "Current Set", &["Booked", "Plan"]);
    m.attr("Edition", "Refill", AttributeKind::Numeric);
    m.nattr("Edition", "Plan", "Refill", 1.0);
    m.dim("Line", &[("Tweak", N), ("Base", N), ("Rest", N), ("Lines", C)]);
    m.edges("Line", "Lines", &["Tweak", "Base", "Rest"]);
    m.dim("FlowM", &[("Figure", N), ("Src", N)]);
    m.dim("FlagM", &[("Lit", N)]);
    m.cube("Flags", &["Edition", "Line", "FlagM"]);
    m.cube("Flow", &["Edition", "Line", "FlowM"]);
    for (vi, v) in VERSIONS.iter().enumerate() {
        for (li, l) in LINES.iter().enumerate() {
            m.put("Flow", &[v, l, "Src"], src(vi, li));
            m.put("Flow", &[v, l, "Figure"], stored(vi, li));
        }
    }
    m.put("Flags", &["Booked", "Tweak", "Lit"], 1.0);
    m.put("Flags", &["Draft", "Tweak", "Lit"], 1.0);
    m.rules(
        "Flow",
        "['Tweak', 'Figure'] = N: IF(ELISANC('Edition', 'Current Set', !Edition) = 1
                & DB('Flags', !Edition, !Line, 'Lit') = 1, ['Src'] * 10, CONTINUE);
         ['Figure'] = N: IF(ATTRN('Edition', !Edition, 'Refill') = 1, ['Src'] + 1000, CONTINUE);
         [{'Tweak', 'Base'}, 'Figure'] = N: IF(!Edition @= 'DRAFT', ['Src'] - 1, CONTINUE);",
    );
}

const VERSIONS: [&str; 3] = ["Booked", "Plan", "Draft"];
const LINES: [&str; 3] = ["Tweak", "Base", "Rest"];

fn src(vi: usize, li: usize) -> f64 {
    (vi * 3 + li + 1) as f64 * 1.5
}

fn stored(vi: usize, li: usize) -> f64 {
    (100 * (vi + 1) + li) as f64
}

/// The Flow rules in plain Rust.
fn flag_amount(v: &str, l: &str, shown: bool, src: f64, stored: f64) -> f64 {
    let live = v == "Booked" || v == "Plan";
    if l == "Tweak" && live && shown {
        src * 10.0
    } else if v == "Plan" {
        src + 1000.0
    } else if (l == "Tweak" || l == "Base") && v == "Draft" {
        src - 1.0
    } else {
        stored
    }
}

/// Checks every leaf and total of Flow's Figure against the plain-Rust
/// rules, through `read` (the base data or a sandbox).
fn check_flags(read: &dyn Fn(&[&str]) -> f64, shown: &dyn Fn(&str, &str) -> bool, srcs: &dyn Fn(usize, usize) -> f64) {
    let mut lines_total = [0.0; 3];
    let mut live_lines = 0.0;
    for (vi, v) in VERSIONS.iter().enumerate() {
        for (li, l) in LINES.iter().enumerate() {
            let want = flag_amount(v, l, shown(v, l), srcs(vi, li), stored(vi, li));
            assert_eq!(read(&[v, l, "Figure"]), want, "{v} {l}");
            lines_total[vi] += want;
            if vi < 2 {
                live_lines += want;
            }
        }
        assert_eq!(read(&[v, "Lines", "Figure"]), lines_total[vi], "{v} Lines");
    }
    assert_eq!(read(&["Current Set", "Lines", "Figure"]), live_lines, "Current Set Lines");
}

/// Flag-driven classification with CONTINUE falling through three
/// statements to the stored value, read at every leaf and total; then the
/// flags flip (a write in another cube) and every cell follows.
#[test]
fn control_flags_gate_a_continue_chain_of_three_statements() {
    let m = new();
    flag_model(&m);
    let read = |at: &[&str]| m.n("Flow", at);
    check_flags(&read, &|v, l| l == "Tweak" && (v == "Booked" || v == "Draft"), &src);
    m.put("Flags", &["Plan", "Tweak", "Lit"], 1.0);
    m.put("Flags", &["Booked", "Tweak", "Lit"], 0.0);
    check_flags(&read, &|v, l| l == "Tweak" && (v == "Plan" || v == "Draft"), &src);
}

/// A sandbox flips a flag and changes a source in the Flow model: what it
/// shows follows the CONTINUE chain with its own cells, while the base data
/// keeps its own answer.
#[test]
fn a_sandbox_flipping_a_control_flag_sees_its_own_continue_chain() {
    let m = new();
    flag_model(&m);
    m.sandbox("ann", "What If");
    m.sb_put("ann", "What If", "Flags", &["Plan", "Tweak", "Lit"], 1.0);
    m.sb_put("ann", "What If", "Flow", &["Plan", "Tweak", "Src"], 4.0);
    let sb = |at: &[&str]| m.sb_n("ann", "What If", "Flow", at);
    let sb_src = |vi: usize, li: usize| if (vi, li) == (1, 0) { 4.0 } else { src(vi, li) };
    // Every version's Tweak is shown now (Booked and Draft in the base data).
    check_flags(&sb, &|_, l| l == "Tweak", &sb_src);
    // Plan Tweak: 4 * 10 in the sandbox, 6 + 1000 (backfill) outside it.
    assert_eq!(sb(&["Plan", "Tweak", "Figure"]), 40.0);
    let base = |at: &[&str]| m.n("Flow", at);
    check_flags(&base, &|v, l| l == "Tweak" && (v == "Booked" || v == "Draft"), &src);
    assert_eq!(base(&["Plan", "Tweak", "Figure"]), 1006.0);
}

/// `['A'] * IF(..., CONTINUE, 3)` where A is 0: docs/rules.md says the
/// factor after a 0 is not worked out, so CONTINUE is not reached and the
/// statement gives 0 (the next statement's 5 applies only where A is
/// non-zero and the condition holds). Read cell by cell and as a total of
/// 300 leaves (evaluated by kernels); both must agree with plain Rust.
#[test]
fn a_zero_factor_keeps_a_continue_in_the_next_factor_from_being_reached() {
    let m = new();
    let items = names("i", 300);
    let mut el = leaves(&items);
    el.push(("All".into(), C));
    m.dim("Item", &el);
    m.edges("Item", "All", &items);
    m.dim("XM", &[("A", N), ("X", N)]);
    m.cube("Xs", &["Item", "XM"]);
    let a = |k: usize| if k.is_multiple_of(3) { 0.0 } else { k as f64 };
    for (k, i) in items.iter().enumerate() {
        if a(k) != 0.0 {
            m.put("Xs", &[i, "A"], a(k));
        }
    }
    m.rules(
        "Xs",
        "['X'] = N: ['A'] * IF(MOD(DIMIX('Item', !Item), 2) = 0, CONTINUE, 3);
         ['X'] = N: 5;",
    );
    // DIMIX(i_k) = k + 1 (the leaves come first).
    let want = |k: usize| {
        if a(k) == 0.0 {
            0.0
        } else if (k + 1).is_multiple_of(2) {
            5.0
        } else {
            a(k) * 3.0
        }
    };
    let total: f64 = (0..300).map(want).sum();
    assert_eq!(m.n("Xs", &["All", "X"]), total, "total over kernels");
    for k in [0, 1, 2, 3, 4, 5, 6, 297, 298, 299] {
        assert_eq!(m.n("Xs", &[&items[k], "X"]), want(k), "i{k}");
    }
}

fn stet_out(grade: f64, tag: &str, inp: f64) -> Option<f64> {
    if grade > 3.0 {
        if norm(tag) == "lock" {
            None
        } else if inp < 0.0 {
            Some(0.0)
        } else if grade % 2.0 == 0.0 {
            if inp > 100.0 {
                None
            } else {
                Some(inp * 2.0)
            }
        } else if tag.contains('x') {
            None
        } else {
            Some(inp + 1.0)
        }
    } else if grade == 0.0 {
        None
    } else {
        Some(-inp)
    }
}

/// STET reached at depth one to five of a six-deep IF chain over attributes
/// and a cell, over 300 cells (a total kernels evaluate): exactly the cells where the rule gives STET take writes (the
/// rest refuse them), the total mixes written and calculated cells, and an
/// input write that moves a cell out of its STET branch hides what was
/// written there and makes it refuse writes.
#[test]
fn stet_deep_in_a_branch_chain_decides_which_cells_take_writes() {
    let m = new();
    let n = 300;
    let cells = names("c", n);
    let mut el = leaves(&cells);
    el.push(("All".into(), C));
    m.dim("Cell", &el);
    m.edges("Cell", "All", &cells);
    m.attr("Cell", "Grade", AttributeKind::Numeric);
    m.attr("Cell", "Tag", AttributeKind::String);
    let tags = ["lock", "box", "", "xy", "plain"];
    let grade = |i: usize| (i % 7) as f64;
    let tag = |i: usize| tags[i % 5];
    let mut inp: Vec<f64> = (0..n).map(|i| ((i * 37) % 250) as f64 - 20.0).collect();
    for (i, c) in cells.iter().enumerate() {
        m.nattr("Cell", c, "Grade", grade(i));
        if !tag(i).is_empty() {
            m.sattr("Cell", c, "Tag", tag(i));
        }
    }
    m.dim("SM", &[("In", N), ("Out", N)]);
    m.cube("Stets", &["Cell", "SM"]);
    for (c, v) in cells.iter().zip(&inp) {
        m.put("Stets", &[c, "In"], *v);
    }
    m.rules(
        "Stets",
        "['Out'] = N: IF(ATTRN('Cell', !Cell, 'Grade') > 3,
            IF(ATTRS('Cell', !Cell, 'Tag') @= 'lock', STET,
              IF(['In'] < 0, 0,
                IF(MOD(ATTRN('Cell', !Cell, 'Grade'), 2) = 0,
                  IF(['In'] > 100, STET, ['In'] * 2),
                  IF(SCAN('x', ATTRS('Cell', !Cell, 'Tag')) > 0, STET, ['In'] + 1)))),
            IF(ATTRN('Cell', !Cell, 'Grade') = 0, STET, -['In']));",
    );
    let mut total = 0.0;
    for (i, c) in cells.iter().enumerate() {
        let want = stet_out(grade(i), tag(i), inp[i]);
        let wrote = m.try_put("Stets", &[c, "Out"], 1000.0 + i as f64);
        assert_eq!(wrote.is_ok(), want.is_none(), "{c}: writable only where the rule gives STET ({wrote:?})");
        let v = want.unwrap_or(1000.0 + i as f64);
        assert_eq!(m.n("Stets", &[c, "Out"]), v, "{c}");
        total += v;
    }
    assert!(total != 0.0);
    assert_eq!(m.n("Stets", &["All", "Out"]), total);
    // A cell held by `IF(['In'] > 100, STET, ...)` leaves its STET branch.
    let i = (0..n)
        .find(|&i| grade(i) > 3.0 && grade(i) % 2.0 == 0.0 && tag(i) != "lock" && inp[i] > 100.0)
        .expect("a cell kept by In > 100");
    m.put("Stets", &[&cells[i], "In"], 50.0);
    inp[i] = 50.0;
    assert_eq!(m.n("Stets", &[&cells[i], "Out"]), 100.0);
    assert!(m.try_put("Stets", &[&cells[i], "Out"], 1.0).is_err(), "now a rule cell");
    let total: f64 = (0..n).map(|i| stet_out(grade(i), tag(i), inp[i]).unwrap_or(1000.0 + i as f64)).sum();
    assert_eq!(m.n("Stets", &["All", "Out"]), total);
}

/// A statement with an `N:` and a `C:` formula, both able to CONTINUE,
/// then a `C:` and an `N:` statement: each kind of cell skips the formulas
/// of the other kind (docs/rules.md, Semantics), and a total that falls past
/// the last statement is the sum of its rule-calculated leaves.
#[test]
fn continue_in_n_and_c_formulas_crosses_to_the_right_kind_of_statement() {
    let m = new();
    m.dim("Item", &[("a", N), ("b", N), ("c", N), ("d", N), ("G1", C), ("G2", C), ("Top", C)]);
    m.edges("Item", "G1", &["a", "b"]);
    m.edges("Item", "G2", &["c", "d"]);
    m.edges("Item", "Top", &["G1", "G2"]);
    m.dim("VM", &[("V", N), ("R", N)]);
    m.cube("Kinds", &["Item", "VM"]);
    for (i, v) in [("a", 5.0), ("b", 20.0), ("c", 11.0)] {
        m.put("Kinds", &[i, "V"], v);
    }
    m.rules(
        "Kinds",
        "['R'] = N: IF(['V'] > 10, CONTINUE, ['V'] + 1); C: IF(ELLEV('Item', !Item) = 1, CONTINUE, 100);
         ['R'] = C: IF(!Item @= 'G2', CONTINUE, 5);
         ['R'] = N: ['V'] * 2;",
    );
    // a: 5 + 1; b: 20 > 10, on to N: 40; c: 22; d: 0 + 1.
    for (i, want) in [("a", 6.0), ("b", 40.0), ("c", 22.0), ("d", 1.0)] {
        assert_eq!(m.n("Kinds", &[i, "R"]), want, "{i}");
    }
    assert_eq!(m.n("Kinds", &["Top", "R"]), 100.0, "level 2");
    assert_eq!(m.n("Kinds", &["G1", "R"]), 5.0, "level 1, not G2");
    assert_eq!(m.n("Kinds", &["G2", "R"]), 23.0, "past the last statement: 22 + 1");
}

/// A `C:` override of a group read by a leaf rule through
/// `DB(cube, ELPAR(!Item, 1), ...)`: the leaves divide by the overridden
/// 1000, not by their sum (300 leaves, so kernels read the total), while
/// the grand total stays the sum of leaves (C: rules on intermediate
/// consolidations do not change higher ones).
#[test]
fn leaves_share_of_an_overridden_parent_read_through_elpar() {
    let m = new();
    let g = names("g", 300);
    let o = names("o", 10);
    let mut el = leaves(&g);
    el.extend(leaves(&o));
    el.extend([("Grp1".to_string(), C), ("Grp2".to_string(), C), ("Top".to_string(), C)]);
    m.dim("Item", &el);
    m.edges("Item", "Grp1", &g);
    m.edges("Item", "Grp2", &o);
    m.edges("Item", "Top", &["Grp1", "Grp2"]);
    m.dim("ShM", &[("M", N), ("Share", N)]);
    m.cube("Shr", &["Item", "ShM"]);
    for (k, i) in g.iter().enumerate() {
        m.put("Shr", &[i, "M"], (k + 1) as f64);
    }
    for i in &o {
        m.put("Shr", &[i, "M"], 2.0);
    }
    m.rules(
        "Shr",
        r"['Grp1', 'M'] = C: 1000;
          ['Share'] = N: ['M'] \ DB('Shr', ELPAR('Item', !Item, 1), 'M');",
    );
    let sum_g: f64 = (1..=300).map(f64::from).sum(); // 45150
    assert_eq!(m.n("Shr", &["Grp1", "M"]), 1000.0);
    assert_eq!(m.n("Shr", &["Top", "M"]), sum_g + 20.0);
    approx(m.n("Shr", &["g0", "Share"]), 0.001, "g0");
    approx(m.n("Shr", &["o3", "Share"]), 0.1, "o3");
    approx(m.n("Shr", &["Grp1", "Share"]), sum_g / 1000.0, "Grp1 share");
    approx(m.n("Shr", &["Top", "Share"]), sum_g / 1000.0 + 1.0, "Top share");
    m.put("Shr", &["g0", "M"], 101.0);
    assert_eq!(m.n("Shr", &["Grp1", "M"]), 1000.0);
    approx(m.n("Shr", &["g0", "Share"]), 0.101, "g0 after");
    approx(m.n("Shr", &["Grp1", "Share"]), (sum_g + 100.0) / 1000.0, "Grp1 after");
    assert_eq!(m.n("Shr", &["Top", "M"]), sum_g + 120.0);
}

/// STET in a `C:` formula at level-one totals under Top: they show the sum
/// of their rule-calculated leaves; other totals (Top itself, and a level-one
/// total outside Top) take -1.
#[test]
fn stet_in_a_consolidated_formula_gives_the_sum_of_rule_leaves() {
    let m = new();
    m.dim("Item", &[("a", N), ("b", N), ("c", N), ("d", N), ("G1", C), ("G2", C), ("Top", C), ("Alt", C)]);
    m.edges("Item", "G1", &["a", "b"]);
    m.edges("Item", "G2", &["c", "d"]);
    m.edges("Item", "Top", &["G1", "G2"]);
    m.edges("Item", "Alt", &["a", "c"]);
    m.dim("MM", &[("In", N), ("M", N)]);
    m.cube("Stc", &["Item", "MM"]);
    for (i, v) in [("a", 1.0), ("b", 2.0), ("c", 3.0), ("d", 4.0)] {
        m.put("Stc", &[i, "In"], v);
    }
    m.rules(
        "Stc",
        "['M'] = N: ['In'] * 3; C: IF(ELISANC('Item', 'Top', !Item) = 1 & ELLEV('Item', !Item) = 1, STET, -1);",
    );
    assert_eq!(m.n("Stc", &["G1", "M"]), 9.0);
    assert_eq!(m.n("Stc", &["G2", "M"]), 21.0);
    assert_eq!(m.n("Stc", &["Top", "M"]), -1.0);
    assert_eq!(m.n("Stc", &["Alt", "M"]), -1.0);
    m.put("Stc", &["b", "In"], 10.0);
    assert_eq!(m.n("Stc", &["G1", "M"]), 33.0);
}

fn wide_out(k: usize, q: f64, p: f64) -> f64 {
    let kinds = ["retail", "Wholesale", "EXPORT", "retail ", "internal"];
    let kind = norm(kinds[k % 5]);
    let tier = ((k / 5) % 5) as f64;
    let sign = |x: f64| {
        if x > 0.0 {
            1.0
        } else if x < 0.0 {
            -1.0
        } else {
            0.0
        }
    };
    if q == 0.0 {
        0.0
    } else if kind == "internal" {
        q * 100.0
    } else if p <= 0.0 {
        // (~(P > 0): no NaN inputs here.)
        -q.abs()
    } else if kind == "export" && tier >= 3.0 {
        q * p * 0.9
    } else if kind == "export" {
        q * p * 0.95
    } else if (q.floor() as i64) % 4 == 0 || tier == 0.0 {
        q * p + sign(q - 50.0) * 7.0
    } else if kind == "wholesale" && q > 40.0 {
        (q * p * 0.8).round()
    } else if kind == "wholesale" {
        q * p * 0.85
    } else if q > 70.0 && p < 3.0 {
        q * 2.0
    } else if q > 70.0 {
        q * p - 5.0
    } else if tier == 1.0 || tier == 2.0 {
        q + p
    } else {
        q * p
    }
}

/// A twelve-deep IF chain mixing `@=` on attributes, `&`, `%`, `~`, MOD,
/// INT, ABS, SIGN and ROUND, with a CONTINUE branch to a second statement,
/// over 400 leaves: the total (kernels) and every leaf (one at a time) must
/// equal the same chain written in Rust, also after writes.
#[test]
fn twelve_deep_classification_over_400_leaves_matches_plain_rust() {
    let m = new();
    let items = names("k", 400);
    let mut el = leaves(&items);
    el.push(("All".into(), C));
    m.dim("Item", &el);
    m.edges("Item", "All", &items);
    m.attr("Item", "Kind", AttributeKind::String);
    m.attr("Item", "Rank", AttributeKind::Numeric);
    let kinds = ["retail", "Wholesale", "EXPORT", "retail ", "internal"];
    for (k, i) in items.iter().enumerate() {
        m.sattr("Item", i, "Kind", kinds[k % 5]);
        let tier = ((k / 5) % 5) as f64;
        if tier != 0.0 {
            m.nattr("Item", i, "Rank", tier);
        }
    }
    m.dim("WM", &[("Qn", N), ("P", N), ("Out", N)]);
    m.cube("Wide", &["Item", "WM"]);
    let mut q: Vec<f64> =
        (0..400).map(|k| if k % 7 == 3 { 0.0 } else { ((k * 13) % 97) as f64 + 0.5 * (k % 2) as f64 }).collect();
    let p: Vec<f64> = (0..400)
        .map(|k| {
            if k % 11 == 0 {
                0.0
            } else if k % 13 == 0 {
                -2.0
            } else {
                (k % 6) as f64 + 0.5
            }
        })
        .collect();
    let model = m.db.model();
    let cube = model.cube("Wide").unwrap();
    let mut cells = Vec::new();
    for (k, i) in items.iter().enumerate() {
        for (meas, v) in [("Qn", q[k]), ("P", p[k])] {
            if v != 0.0 {
                let coords = model.resolve(cube, &[ElementSpec::new(i.as_str()), ElementSpec::new(meas)]).unwrap();
                cells.push(CellWrite { coords, value: v.into() });
            }
        }
    }
    drop(model);
    m.exec(vec![Op::WriteCells { cube: "Wide".into(), cells }]);
    m.rules(
        "Wide",
        "['Out'] = N:
          IF(['Qn'] = 0, 0,
          IF(ATTRS('Item', !Item, 'Kind') @= 'internal', CONTINUE,
          IF(~(['P'] > 0), ABS(['Qn']) * -1,
          IF(ATTRS('Item', !Item, 'Kind') @= 'export' & ATTRN('Item', !Item, 'Rank') >= 3, ['Qn'] * ['P'] * 0.9,
          IF(ATTRS('Item', !Item, 'Kind') @= 'export', ['Qn'] * ['P'] * 0.95,
          IF(MOD(INT(['Qn']), 4) = 0 % ATTRN('Item', !Item, 'Rank') = 0, ['Qn'] * ['P'] + SIGN(['Qn'] - 50) * 7,
          IF(ATTRS('Item', !Item, 'Kind') @= 'wholesale' & ['Qn'] > 40, ROUND(['Qn'] * ['P'] * 0.8),
          IF(ATTRS('Item', !Item, 'Kind') @= 'wholesale', ['Qn'] * ['P'] * 0.85,
          IF(['Qn'] > 70 & ['P'] < 3, ['Qn'] * 2,
          IF(['Qn'] > 70, ['Qn'] * ['P'] - 5,
          IF(ATTRN('Item', !Item, 'Rank') = 1 % ATTRN('Item', !Item, 'Rank') = 2, ['Qn'] + ['P'],
          ['Qn'] * ['P'])))))))))));
         ['Out'] = N: ['Qn'] * 100;",
    );
    let total = |q: &[f64]| -> f64 { (0..400).map(|k| wide_out(k, q[k], p[k])).sum() };
    approx(m.n("Wide", &["All", "Out"]), total(&q), "total");
    for (k, i) in items.iter().enumerate() {
        approx(m.n("Wide", &[i, "Out"]), wide_out(k, q[k], p[k]), i);
    }
    for (k, v) in [(3usize, 44.0), (8, 0.0), (10, 72.0), (21, 8.0)] {
        m.put("Wide", &[&items[k], "Qn"], v);
        q[k] = v;
    }
    approx(m.n("Wide", &["All", "Out"]), total(&q), "total after writes");
}

/// Logic with `~` applied to compound conditions and to plain values (a
/// value is true where non-zero), every operator group parenthesised, over
/// the eight combinations of three inputs; the truth table is computed in
/// Rust.
#[test]
fn negated_compound_conditions_over_a_full_truth_table() {
    let m = new();
    let combos = names("c", 8);
    let mut el = leaves(&combos);
    el.push(("All".into(), C));
    m.dim("Combo", &el);
    m.edges("Combo", "All", &combos);
    m.dim("LM", &[("a", N), ("b", N), ("c", N), ("Out", N)]);
    m.cube("Logic", &["Combo", "LM"]);
    let vals = |k: usize| {
        let a = (k & 1) as f64;
        let b = if k & 2 != 0 { 3.0 } else { 0.0 };
        let c = if k & 4 != 0 { -1.0 } else { 0.0 };
        (a, b, c)
    };
    for (k, e) in combos.iter().enumerate() {
        let (a, b, c) = vals(k);
        for (meas, v) in [("a", a), ("b", b), ("c", c)] {
            if v != 0.0 {
                m.put("Logic", &[e, meas], v);
            }
        }
    }
    m.rules(
        "Logic",
        "['Out'] = N: IF(~((['a'] = 1 & ['b'] <> 0) % ~(['c'] < 0)), 1, 0)
            + 10 * IF((~['a']) % (['b'] & (~(~['c']))), 1, 0);",
    );
    let mut total = 0.0;
    for (k, e) in combos.iter().enumerate() {
        let (a, b, c) = vals(k);
        let first = !((a == 1.0 && b != 0.0) || c >= 0.0);
        let second = a == 0.0 || (b != 0.0 && c != 0.0);
        let want = f64::from(u8::from(first)) + 10.0 * f64::from(u8::from(second));
        assert_eq!(m.n("Logic", &[e, "Out"]), want, "combo {k}: a {a} b {b} c {c}");
        total += want;
    }
    assert_eq!(m.n("Logic", &["All", "Out"]), total);
}

/// Error cells consumed inside branches: a non-zero over zero is an
/// infinity that comparisons see as such; ISUND is 1 for it, for MOD(a, 0),
/// SQRT of a negative and LN of 0 (docs/rules.md, Error cells), and 0 over 0
/// is 0. The rules' results are finite, so the totals are numbers.
#[test]
fn error_cells_compared_and_tested_inside_branches_leave_finite_totals() {
    let m = new();
    m.dim("Item", &[("i0", N), ("i1", N), ("i2", N), ("i3", N), ("i4", N), ("All", C)]);
    m.edges("Item", "All", &["i0", "i1", "i2", "i3", "i4"]);
    m.dim("EM", &[("x", N), ("y", N), ("R1", N), ("R2", N)]);
    m.cube("Errs", &["Item", "EM"]);
    for (i, x, y) in [("i0", 5.0, 0.0), ("i1", -5.0, 0.0), ("i2", 4.0, 2.0), ("i3", 0.0, -1.0)] {
        if x != 0.0 {
            m.put("Errs", &[i, "x"], x);
        }
        if y != 0.0 {
            m.put("Errs", &[i, "y"], y);
        }
    }
    m.rules(
        "Errs",
        "['R1'] = N: IF(['x'] / ['y'] > 1000, 1, IF(['x'] / ['y'] < -1000, -1, 0));
         ['R2'] = N: ISUND(['x'] / ['y']) + 10 * ISUND(MOD(['x'], ['y'])) + 100 * ISUND(SQRT(['x']))
            + 1000 * ISUND(LN(['y'] + 1));",
    );
    // i0: +inf: R1 1; R2 1 + 10 (MOD(5, 0)). i1: -inf: R1 -1; R2 1 + 10 +
    // 100 (SQRT(-5)). i2: 2: 0; LN(3) fine: 0. i3: 0 / -1: 0; LN(0): 1000.
    // i4: nothing: 0 / 0 = 0, LN(1) = 0.
    for (i, r1, r2) in [("i0", 1.0, 11.0), ("i1", -1.0, 111.0), ("i2", 0.0, 0.0), ("i3", 0.0, 1000.0), ("i4", 0.0, 0.0)]
    {
        assert_eq!(m.n("Errs", &[i, "R1"]), r1, "{i} R1");
        assert_eq!(m.n("Errs", &[i, "R2"]), r2, "{i} R2");
    }
    assert_eq!(m.n("Errs", &["All", "R1"]), 0.0);
    assert_eq!(m.n("Errs", &["All", "R2"]), 1122.0);
}

/// Overlapping areas written four ways (a set, an unquoted dimension
/// qualifier, a quoted qualifier with a set over two dimensions, a measure
/// alone with CONTINUE): the first statement holding a cell decides, and
/// cells no statement gives keep their stored values.
#[test]
fn overlapping_set_and_qualified_areas_are_decided_in_order() {
    let m = new();
    let regions = ["n", "s", "e", "w"];
    m.dim("Region", &[("n", N), ("s", N), ("e", N), ("w", N), ("All", C)]);
    m.edges("Region", "All", &regions);
    let meas = ["x", "y", "z"];
    m.dim("Measure", &[("x", N), ("y", N), ("z", N)]);
    m.cube("Areas", &["Region", "Measure"]);
    let stored = |ri: usize, mi: usize| (100 + ri * 10 + mi) as f64;
    for (ri, r) in regions.iter().enumerate() {
        for (mi, me) in meas.iter().enumerate() {
            m.put("Areas", &[r, me], stored(ri, mi));
        }
    }
    m.rules(
        "Areas",
        "[{'n', 's'}, 'x'] = N: 1;
         [Region:'s'] = N: 2;
         ['Region':{'e', 's'}, {'x', 'y'}] = N: 3;
         ['Measure':'z'] = N: IF(!Region @= 'w', 4, CONTINUE);",
    );
    let want = |r: &str, me: &str, st: f64| -> f64 {
        match (r, me) {
            ("n" | "s", "x") => 1.0,
            ("s", _) => 2.0,
            ("e", "x" | "y") => 3.0,
            ("w", "z") => 4.0,
            _ => st,
        }
    };
    for (mi, me) in meas.iter().enumerate() {
        let mut total = 0.0;
        for (ri, r) in regions.iter().enumerate() {
            let w = want(r, me, stored(ri, mi));
            assert_eq!(m.n("Areas", &[r, me]), w, "{r} {me}");
            total += w;
        }
        assert_eq!(m.n("Areas", &["All", me]), total, "All {me}");
    }
}

// ---------------------------------------------------------------------------
// Chains across cubes, lookups with fallbacks
// ---------------------------------------------------------------------------

/// Units (a rule of its own) -> Price (a depot's price, else the Default
/// depot's) -> Fx (a rate by the depot's currency attribute, 1 where there
/// is none) -> Report. Writes at every stage, and an attribute change, must
/// reach the report's grand total.
#[test]
fn four_cube_chain_with_price_and_rate_fallbacks_follows_every_stage() {
    let m = new();
    m.dim("Depot", &[("d1", N), ("d2", N), ("d3", N), ("Default", N), ("All Depots", C)]);
    m.edges("Depot", "All Depots", &["d1", "d2", "d3"]);
    m.attr("Depot", "Cur", AttributeKind::String);
    let mut cur = vec![("d1", "EUR".to_string()), ("d2", "GBP".to_string()), ("d3", "XYZ".to_string())];
    for (d, c) in &cur {
        m.sattr("Depot", d, "Cur", c);
    }
    m.dim("Item", &[("x", N), ("y", N), ("All Items", C)]);
    m.edges("Item", "All Items", &["x", "y"]);
    m.dim("UM", &[("Base", N), ("Extra", N), ("Qty", N)]);
    m.dim("PM", &[("P", N)]);
    m.dim("Cur", &[("EUR", N), ("GBP", N), ("CHF", N)]);
    m.dim("FM", &[("Tariff", N)]);
    m.dim("RM", &[("Local", N), ("Home", N)]);
    m.cube("Units", &["Depot", "Item", "UM"]);
    m.cube("Price", &["Depot", "Item", "PM"]);
    m.cube("Fx", &["Cur", "FM"]);
    m.cube("Report", &["Depot", "Item", "RM"]);
    let mut base = vec![(("d1", "x"), 10.0), (("d1", "y"), 5.0), (("d2", "x"), 3.0), (("d3", "y"), 8.0)];
    let extra = [(("d1", "x"), 1.0), (("d3", "x"), 4.0)];
    let mut price = vec![(("d1", "x"), 2.0), (("Default", "x"), 7.0), (("Default", "y"), 9.0), (("d2", "y"), 100.0)];
    let mut fx = vec![("EUR", 1.1), ("GBP", 1.3)];
    for ((d, i), v) in &base {
        m.put("Units", &[d, i, "Base"], *v);
    }
    for ((d, i), v) in &extra {
        m.put("Units", &[d, i, "Extra"], *v);
    }
    for ((d, i), v) in &price {
        m.put("Price", &[d, i, "P"], *v);
    }
    for (c, v) in &fx {
        m.put("Fx", &[c, "Tariff"], *v);
    }
    m.rules("Units", "['Qty'] = N: ['Base'] + ['Extra'];");
    m.rules(
        "Report",
        "['Local'] = N: DB('Units', !Depot, !Item, 'Qty') * IF(DB('Price', !Depot, !Item, 'P') <> 0,
                DB('Price', !Depot, !Item, 'P'), DB('Price', 'Default', !Item, 'P'));
         ['Home'] = N: ['Local'] * IF(DB('Fx', ATTRS('Depot', !Depot, 'Cur'), 'Tariff') = 0, 1,
                DB('Fx', ATTRS('Depot', !Depot, 'Cur'), 'Tariff'));",
    );
    type Cells<'a> = Vec<((&'a str, &'a str), f64)>;
    let get =
        |cells: &Cells, d: &str, i: &str| cells.iter().find(|((cd, ci), _)| *cd == d && *ci == i).map_or(0.0, |c| c.1);
    let expect = |base: &Cells, price: &Cells, fx: &[(&str, f64)], cur: &[(&str, String)]| -> f64 {
        let mut total = 0.0;
        for d in ["d1", "d2", "d3"] {
            for i in ["x", "y"] {
                let qty = get(base, d, i) + get(&extra.to_vec(), d, i);
                let p = if get(price, d, i) != 0.0 { get(price, d, i) } else { get(price, "Default", i) };
                let c = &cur.iter().find(|(cd, _)| *cd == d).unwrap().1;
                let r = fx.iter().find(|(fc, _)| fc == c).map_or(0.0, |f| f.1);
                total += qty * p * if r == 0.0 { 1.0 } else { r };
            }
        }
        total
    };
    // By hand: 22 * 1.1 + 45 * 1.1 + 21 * 1.3 + 28 + 72 = 201.
    approx(m.n("Report", &["All Depots", "All Items", "Home"]), 201.0, "by hand");
    approx(m.n("Report", &["All Depots", "All Items", "Home"]), expect(&base, &price, &fx, &cur), "start");
    m.put("Fx", &["EUR", "Tariff"], 2.0);
    fx[0].1 = 2.0;
    approx(m.n("Report", &["All Depots", "All Items", "Home"]), expect(&base, &price, &fx, &cur), "rate");
    m.put("Price", &["Default", "x", "P"], 1.0);
    price[1].1 = 1.0;
    approx(m.n("Report", &["All Depots", "All Items", "Home"]), expect(&base, &price, &fx, &cur), "default price");
    m.put("Units", &["d2", "x", "Base"], 0.0);
    base[2].1 = 0.0;
    approx(m.n("Report", &["All Depots", "All Items", "Home"]), expect(&base, &price, &fx, &cur), "units");
    m.sattr("Depot", "d3", "Cur", "GBP");
    cur[2].1 = "GBP".into();
    approx(m.n("Report", &["All Depots", "All Items", "Home"]), expect(&base, &price, &fx, &cur), "currency");
    approx(m.n("Report", &["d3", "All Items", "Home"]), (4.0 * 1.0 + 8.0 * 9.0) * 1.3, "d3 in GBP");
}

/// A conversion rate taken from the period, else the period before (an
/// attribute), else the one before that (an attribute of an attribute),
/// else 1; a rate written later changes the periods that fell back to it.
#[test]
fn rate_falls_back_through_attribute_of_attribute_periods() {
    let m = new();
    m.dim("Cur", &[("EUR", N), ("JPY", N)]);
    let periods = ["p1", "p2", "p3", "p4"];
    m.dim("Span", &[("p1", N), ("p2", N), ("p3", N), ("p4", N), ("Year", C)]);
    m.edges("Span", "Year", &periods);
    m.attr("Span", "Prev", AttributeKind::String);
    for (p, prev) in [("p2", "p1"), ("p3", "p2"), ("p4", "p3")] {
        m.sattr("Span", p, "Prev", prev);
    }
    m.dim("RateM", &[("Tariff", N)]);
    m.dim("SalesM", &[("Amt", N), ("Conv", N)]);
    m.cube("Tariff", &["Cur", "Span", "RateM"]);
    m.cube("Sales", &["Cur", "Span", "SalesM"]);
    let mut rates: Vec<(&str, &str, f64)> = vec![("EUR", "p1", 1.1), ("EUR", "p3", 1.2), ("JPY", "p1", 150.0)];
    for (c, p, r) in &rates {
        m.put("Tariff", &[c, p, "Tariff"], *r);
    }
    for c in ["EUR", "JPY"] {
        for p in periods {
            m.put("Sales", &[c, p, "Amt"], 10.0);
        }
    }
    m.rules(
        "Sales",
        "['Conv'] = N: ['Amt'] * IF(DB('Tariff', !Cur, !Span, 'Tariff') <> 0, DB('Tariff', !Cur, !Span, 'Tariff'),
            IF(DB('Tariff', !Cur, ATTRS('Span', !Span, 'Prev'), 'Tariff') <> 0,
                DB('Tariff', !Cur, ATTRS('Span', !Span, 'Prev'), 'Tariff'),
            IF(DB('Tariff', !Cur, ATTRS('Span', ATTRS('Span', !Span, 'Prev'), 'Prev'), 'Tariff') <> 0,
                DB('Tariff', !Cur, ATTRS('Span', ATTRS('Span', !Span, 'Prev'), 'Prev'), 'Tariff'), 1)));",
    );
    let check = |rates: &[(&str, &str, f64)], what: &str| {
        let rate = |c: &str, p: &str| rates.iter().find(|(rc, rp, _)| *rc == c && *rp == p).map_or(0.0, |r| r.2);
        let prev = |p: &str| match p {
            "p2" => "p1",
            "p3" => "p2",
            "p4" => "p3",
            _ => "",
        };
        for c in ["EUR", "JPY"] {
            let mut year = 0.0;
            for p in periods {
                let r = [rate(c, p), rate(c, prev(p)), rate(c, prev(prev(p)))]
                    .into_iter()
                    .find(|r| *r != 0.0)
                    .unwrap_or(1.0);
                approx(m.n("Sales", &[c, p, "Conv"]), 10.0 * r, &format!("{what} {c} {p}"));
                year += 10.0 * r;
            }
            approx(m.n("Sales", &[c, "Year", "Conv"]), year, &format!("{what} {c} Year"));
        }
    };
    // By hand, JPY: 1500, 1500, 1500 (two back), 10 (none within two).
    approx(m.n("Sales", &["JPY", "Year", "Conv"]), 4510.0, "by hand");
    check(&rates, "start");
    m.put("Tariff", &["JPY", "p2", "Tariff"], 140.0);
    rates.push(("JPY", "p2", 140.0));
    check(&rates, "after a p2 rate");
    approx(m.n("Sales", &["JPY", "Year", "Conv"]), 5700.0, "1500 + 3 x 1400");
}

/// `ELISANC('Line:' | ATTRS('Edition', !Edition, 'Tree'), 'Var', !Line)`:
/// each version names the alternate hierarchy whose 'Var' total decides
/// which lines double; a version naming none ('Line:') doubles nothing.
#[test]
fn hierarchy_named_by_an_attribute_decides_an_elisanc_branch() {
    let m = new();
    let lines = ["l1", "l2", "l3", "l4"];
    m.dim("Line", &[("l1", N), ("l2", N), ("l3", N), ("l4", N), ("Sum Lines", C)]);
    m.edges("Line", "Sum Lines", &lines);
    let mut ops = Vec::new();
    for (h, kids) in [("Alpha", &["l1", "l2"][..]), ("Beta", &["l3"][..])] {
        ops.push(Op::CreateHierarchy { dimension: "Line".into(), name: h.into() });
        ops.push(Op::AddElement { dimension: "Line".into(), hierarchy: h.into(), name: "Var".into(), element_type: C });
        for k in kids {
            ops.push(Op::AddElement {
                dimension: "Line".into(),
                hierarchy: h.into(),
                name: (*k).into(),
                element_type: N,
            });
            ops.push(Op::AddEdge {
                dimension: "Line".into(),
                hierarchy: h.into(),
                parent: "Var".into(),
                child: (*k).into(),
                weight: 1.0,
            });
        }
    }
    m.exec(ops);
    let versions = ["v1", "v2", "v3"];
    m.dim("Edition", &[("v1", N), ("v2", N), ("v3", N)]);
    m.attr("Edition", "Tree", AttributeKind::String);
    m.sattr("Edition", "v1", "Tree", "Alpha");
    m.sattr("Edition", "v2", "Tree", "Beta");
    m.dim("XM", &[("In", N), ("Out", N)]);
    m.cube("Medley", &["Edition", "Line", "XM"]);
    let inp = |vi: usize, li: usize| ((vi + 1) * 10 + li + 1) as f64;
    for (vi, v) in versions.iter().enumerate() {
        for (li, l) in lines.iter().enumerate() {
            m.put("Medley", &[v, l, "In"], inp(vi, li));
        }
    }
    m.rules(
        "Medley",
        "['Out'] = N: IF(ELISANC('Line:' | ATTRS('Edition', !Edition, 'Tree'), 'Var', !Line) = 1,
            ['In'] * 2, ['In']);",
    );
    let doubled = |v: &str, l: &str| matches!((v, l), ("v1", "l1" | "l2") | ("v2", "l3"));
    for (vi, v) in versions.iter().enumerate() {
        let mut total = 0.0;
        for (li, l) in lines.iter().enumerate() {
            let want = inp(vi, li) * if doubled(v, l) { 2.0 } else { 1.0 };
            assert_eq!(m.n("Medley", &[v, l, "Out"]), want, "{v} {l}");
            total += want;
        }
        assert_eq!(m.n("Medley", &[v, "Sum Lines", "Out"]), total, "{v} Total");
    }
}

/// A text control cell in another cube picks where a value comes from
/// ('copy' the Booked version, 'half' of its own, '' its own, anything else
/// STET): writes of the text switch the branch, and STET cells take writes
/// only while their control says so.
#[test]
fn text_control_cell_selects_the_source_version_and_stet() {
    let m = new();
    let versions = ["Booked", "Fcst1", "Fcst2"];
    m.dim("Edition", &[("Booked", N), ("Fcst1", N), ("Fcst2", N)]);
    m.dim("Span", &[("p1", N), ("p2", N), ("p3", N), ("Year", C)]);
    m.edges("Span", "Year", &["p1", "p2", "p3"]);
    m.dim("CtlM", &[("Mode", S)]);
    m.dim("PlanM", &[("Amt", N), ("Out", N)]);
    m.cube("Ctl", &["Edition", "CtlM"]);
    m.cube("Plan", &["Edition", "Span", "PlanM"]);
    let amt = [[10.0, 20.0, 30.0], [1.0, 2.0, 3.0], [100.0, 200.0, 300.0]];
    for (vi, v) in versions.iter().enumerate() {
        for (pi, p) in ["p1", "p2", "p3"].iter().enumerate() {
            m.put("Plan", &[v, p, "Amt"], amt[vi][pi]);
        }
    }
    m.put("Ctl", &["Fcst1", "Mode"], "COPY");
    m.put("Ctl", &["Fcst2", "Mode"], "half");
    m.rules(
        "Plan",
        r"['Out'] = N: IF(DB('Ctl', !Edition, 'Mode') @= 'copy', DB('Plan', 'Booked', !Span, 'Amt'),
            IF(DB('Ctl', !Edition, 'Mode') @= 'half', ['Amt'] \ 2,
            IF(LONG(DB('Ctl', !Edition, 'Mode')) = 0, ['Amt'], STET)));",
    );
    assert_eq!(m.n("Plan", &["Booked", "Year", "Out"]), 60.0);
    assert_eq!(m.n("Plan", &["Fcst1", "p2", "Out"]), 20.0, "copied from Booked");
    assert_eq!(m.n("Plan", &["Fcst1", "Year", "Out"]), 60.0);
    assert_eq!(m.n("Plan", &["Fcst2", "Year", "Out"]), 300.0);
    assert!(m.try_put("Plan", &["Fcst2", "p1", "Out"], 7.0).is_err(), "half is a rule");
    m.put("Ctl", &["Fcst2", "Mode"], "freeze");
    m.put("Plan", &["Fcst2", "p1", "Out"], 7.0);
    m.put("Plan", &["Fcst2", "p2", "Out"], 8.0);
    assert_eq!(m.n("Plan", &["Fcst2", "Year", "Out"]), 15.0);
    m.put("Ctl", &["Fcst1", "Mode"], "");
    assert_eq!(m.n("Plan", &["Fcst1", "Year", "Out"]), 6.0);
    m.put("Ctl", &["Fcst2", "Mode"], "Half");
    assert_eq!(m.n("Plan", &["Fcst2", "Year", "Out"]), 300.0, "written values hidden again");
}

/// A text attribute calculated by an S: rule on the attributes cube
/// (`UPPER(TRIM(['Raw']))`) names the element another cube's rule reads
/// with `DB`; writing the raw attribute reaches that rule's total.
#[test]
fn attribute_rule_builds_the_element_name_another_cube_looks_up() {
    let m = new();
    let items = ["i1", "i2", "i3"];
    m.dim("Item", &[("i1", N), ("i2", N), ("i3", N), ("All", C)]);
    m.edges("Item", "All", &items);
    m.attr("Item", "Raw", AttributeKind::String);
    m.attr("Item", "Key", AttributeKind::String);
    for (i, r) in [("i1", " alpha"), ("i2", "Beta "), ("i3", "delta")] {
        m.sattr("Item", i, "Raw", r);
    }
    m.dim("Code", &[("ALPHA", N), ("BETA", N), ("GAMMA", N)]);
    m.dim("LM", &[("Val", N)]);
    m.dim("SM", &[("Qty", N), ("Out", N)]);
    m.cube("Lookup", &["Code", "LM"]);
    m.cube("Sales", &["Item", "SM"]);
    for (c, v) in [("ALPHA", 2.0), ("BETA", 3.0), ("GAMMA", 5.0)] {
        m.put("Lookup", &[c, "Val"], v);
    }
    for (i, q) in [("i1", 10.0), ("i2", 20.0), ("i3", 30.0)] {
        m.put("Sales", &[i, "Qty"], q);
    }
    m.rules("}ElementAttributes_Item", "['Key'] = S: UPPER(TRIM(['Raw']));");
    m.rules("Sales", "['Out'] = N: ['Qty'] * DB('Lookup', ATTRS('Item', !Item, 'Key'), 'Val');");
    assert_eq!(m.s("}ElementAttributes_Item", &["i2", "Key"]), "BETA");
    // 10 * 2 + 20 * 3 + 30 * 0 ('DELTA' is no code).
    assert_eq!(m.n("Sales", &["All", "Out"]), 80.0);
    m.sattr("Item", "i3", "Raw", "gamma ");
    assert_eq!(m.n("Sales", &["i3", "Out"]), 150.0);
    assert_eq!(m.n("Sales", &["All", "Out"]), 230.0);
}

/// Main and Echo centers that read each other through names rebuilt with
/// SUBST and SCAN: Main's Net reads Echo's Amt, Echo's Net reads Main's Net.
/// Circular-looking, not circular: no error cell, and writes to either side
/// reach both.
#[test]
fn twin_centers_reading_each_other_are_not_circular() {
    let m = new();
    let centers = ["Aa Main", "Aa Echo", "Bb Main", "Bb Echo"];
    let mut el: Vec<(&str, ElementType)> = centers.iter().map(|c| (*c, N)).collect();
    el.push(("All", C));
    m.dim("Center", &el);
    m.edges("Center", "All", &centers);
    m.dim("TM", &[("Amt", N), ("Net", N)]);
    m.cube("Twin", &["Center", "TM"]);
    for (c, v) in [("Aa Main", 10.0), ("Aa Echo", 4.0), ("Bb Echo", 6.0)] {
        m.put("Twin", &[c, "Amt"], v);
    }
    m.rules(
        "Twin",
        "['Net'] = N: IF(SCAN(' Echo', !Center) > 0,
            -DB('Twin', SUBST(!Center, 1, SCAN(' Echo', !Center) - 1) | ' Main', 'Net'),
            ['Amt'] + DB('Twin', SUBST(!Center, 1, SCAN(' Main', !Center) - 1) | ' Echo', 'Amt') * 0.5);",
    );
    // Aa Main: 10 + 4 / 2 = 12; Bb Main: 0 + 3.
    for (c, want) in [("Aa Main", 12.0), ("Aa Echo", -12.0), ("Bb Main", 3.0), ("Bb Echo", -3.0)] {
        assert_eq!(m.n("Twin", &[c, "Net"]), want, "{c}");
    }
    assert_eq!(m.n("Twin", &["All", "Net"]), 0.0);
    m.put("Twin", &["Aa Echo", "Amt"], 8.0);
    assert_eq!(m.n("Twin", &["Aa Main", "Net"]), 14.0);
    assert_eq!(m.n("Twin", &["Aa Echo", "Net"]), -14.0);
    m.put("Twin", &["Bb Main", "Amt"], 1.0);
    assert_eq!(m.n("Twin", &["Bb Echo", "Net"]), -4.0);
    assert_eq!(m.n("Twin", &["All", "Amt"]), 25.0, "10 + 8 + 1 + 6");

    // At scale: totals of 300 Main and 300 Echo centers (kernels), each leaf
    // a rule cell reading a rule cell of its twin.
    let pairs = 300;
    let mut el = Vec::new();
    for k in 0..pairs {
        el.push((format!("Q{k} Main"), N));
        el.push((format!("Q{k} Echo"), N));
    }
    el.push(("Mains".into(), C));
    el.push(("Echoes".into(), C));
    m.add("Center", &el);
    let pres: Vec<String> = (0..pairs).map(|k| format!("Q{k} Main")).collect();
    let elims: Vec<String> = (0..pairs).map(|k| format!("Q{k} Echo")).collect();
    m.edges("Center", "Mains", &pres);
    m.edges("Center", "Echoes", &elims);
    let pre_amt = |k: usize| if k.is_multiple_of(5) { 0.0 } else { k as f64 };
    let mut elim_amt: Vec<f64> = (0..pairs).map(|k| if k % 3 == 0 { 0.0 } else { (2 * k + 1) as f64 }).collect();
    let mut cells = Vec::new();
    for k in 0..pairs {
        if pre_amt(k) != 0.0 {
            cells.push((vec![pres[k].clone(), "Amt".into()], pre_amt(k)));
        }
        if elim_amt[k] != 0.0 {
            cells.push((vec![elims[k].clone(), "Amt".into()], elim_amt[k]));
        }
    }
    m.put_many("Twin", cells);
    let pre_net = |elim_amt: &[f64]| -> f64 { (0..pairs).map(|k| pre_amt(k) + elim_amt[k] * 0.5).sum() };
    approx(m.n("Twin", &["Mains", "Net"]), pre_net(&elim_amt), "Mains");
    approx(m.n("Twin", &["Echoes", "Net"]), -pre_net(&elim_amt), "Echoes");
    m.put("Twin", &["Q3 Echo", "Amt"], 100.0);
    elim_amt[3] = 100.0;
    approx(m.n("Twin", &["Echoes", "Net"]), -pre_net(&elim_amt), "Echoes after a write");
    approx(m.n("Twin", &["Q3 Echo", "Net"]), -(3.0 + 50.0), "Q3 Echo");
}

/// Base (stored) -> Mid (a weight attribute times Base) -> Board, whose
/// leaves read Mid at a total named by a region's attribute plus DIMIX.
fn chain_model(m: &M) {
    m.dim("Item", &[("a", N), ("b", N), ("c", N), ("G1", C), ("All", C)]);
    m.edges("Item", "G1", &["a", "b"]);
    m.edges("Item", "All", &["G1", "c"]);
    m.attr("Item", "Wt", AttributeKind::Numeric);
    for (i, w) in [("a", 10.0), ("b", 100.0), ("c", 1000.0)] {
        m.nattr("Item", i, "Wt", w);
    }
    m.dim("Region", &[("r1", N), ("r2", N), ("Regions", C)]);
    m.edges("Region", "Regions", &["r1", "r2"]);
    m.attr("Region", "Cluster", AttributeKind::String);
    m.sattr("Region", "r1", "Cluster", "G1");
    m.sattr("Region", "r2", "Cluster", "All");
    m.dim("BM", &[("v", N)]);
    m.dim("MidM", &[("w", N)]);
    m.dim("BoardM", &[("z", N)]);
    m.cube("Base", &["Item", "BM"]);
    m.cube("Mid", &["Item", "MidM"]);
    m.cube("Board", &["Region", "BoardM"]);
    for (i, v) in [("a", 1.0), ("b", 2.0), ("c", 4.0)] {
        m.put("Base", &[i, "v"], v);
    }
    m.rules("Mid", "['w'] = N: DB('Base', !Item, 'v') * ATTRN('Item', !Item, 'Wt');");
    m.rules("Board", "['z'] = N: DB('Mid', ATTRS('Region', !Region, 'Cluster'), 'w') + DIMIX('Region', !Region);");
}

/// Three cubes chained through totals: a leaf of the last reads a
/// consolidation of rule leaves of the second, which read the first. Writes
/// to the first cube and to the weight attribute reach the last cube's total.
#[test]
fn three_cube_chain_through_consolidated_reads_follows_writes() {
    let m = new();
    chain_model(&m);
    // Mid: 10, 200, 4000; G1 210; All 4210. r1 210 + 1; r2 4210 + 2.
    assert_eq!(m.n("Board", &["r1", "z"]), 211.0);
    assert_eq!(m.n("Board", &["r2", "z"]), 4212.0);
    assert_eq!(m.n("Board", &["Regions", "z"]), 4423.0);
    m.put("Base", &["b", "v"], 3.0);
    // G1 310, All 4310.
    assert_eq!(m.n("Board", &["Regions", "z"]), 311.0 + 4312.0);
    m.nattr("Item", "c", "Wt", 0.0);
    // All 310.
    assert_eq!(m.n("Board", &["r2", "z"]), 312.0);
    assert_eq!(m.n("Board", &["Regions", "z"]), 623.0);
}

/// The same chain seen through a sandbox that changed the first cube: the
/// sandbox's last-cube total follows its own input; the base data's does not.
#[test]
fn sandbox_input_in_the_first_cube_reaches_the_third_through_totals() {
    let m = new();
    chain_model(&m);
    assert_eq!(m.n("Board", &["Regions", "z"]), 4423.0);
    m.sandbox("bob", "Try");
    m.sb_put("bob", "Try", "Base", &["c", "v"], 5.0);
    // Mid c 5000: All 5210. r2 5212.
    assert_eq!(m.sb_n("bob", "Try", "Board", &["r2", "z"]), 5212.0);
    assert_eq!(m.sb_n("bob", "Try", "Board", &["Regions", "z"]), 211.0 + 5212.0);
    assert_eq!(m.n("Board", &["Regions", "z"]), 4423.0, "the base data is as it was");
    m.put("Base", &["a", "v"], 2.0);
    // Base: G1 220 (both); sandbox All 5220.
    assert_eq!(m.n("Board", &["Regions", "z"]), 221.0 + 4222.0);
    assert_eq!(m.sb_n("bob", "Try", "Board", &["Regions", "z"]), 221.0 + 5222.0);
}

/// A grid of a numeric rule and a text rule driven by it, asked for by MDX
/// with a total on the rows: each cell as reading it alone gives, and as the
/// rules say (a total's text compares the total).
#[test]
fn mdx_grid_of_numeric_and_text_rules_with_a_total_row() {
    let m = new();
    m.dim("Item", &[("a", N), ("b", N), ("c", N), ("d", N), ("All", C)]);
    m.edges("Item", "All", &["a", "b", "c", "d"]);
    m.dim("KM", &[("Qty", N), ("Price", N), ("Val", N), ("Grade", S)]);
    m.cube("Kit", &["Item", "KM"]);
    for (i, q, p) in [("a", 10.0, 20.0), ("b", 3.0, 5.0), ("c", 1.0, 9.0)] {
        m.put("Kit", &[i, "Qty"], q);
        m.put("Kit", &[i, "Price"], p);
    }
    m.rules(
        "Kit",
        "['Val'] = N: ['Qty'] * ['Price'];
         ['Grade'] = S: IF(['Val'] > 100, 'big', IF(['Val'] > 0, 'small', 'none'));",
    );
    let got = m.mdx(
        "SELECT {[KM].[KM].[Val], [KM].[KM].[Grade]} ON 0, {[Item].[Item].[a], [Item].[Item].[b], [Item].[Item].[c], [Item].[Item].[All]} ON 1 FROM [Kit]",
    );
    // a 200 big; b 15 small; c 9 small; All 224 big.
    let want = ["200", "'big'", "15", "'small'", "9", "'small'", "224", "'big'"];
    assert_eq!(got, want);
    assert_eq!(m.s("Kit", &["d", "Grade"]), "none");
    m.put("Kit", &["c", "Qty"], 20.0);
    let got = m.mdx(
        "SELECT {[KM].[KM].[Val], [KM].[KM].[Grade]} ON 0, {[Item].[Item].[c], [Item].[Item].[All]} ON 1 FROM [Kit]",
    );
    assert_eq!(got, ["180", "'big'", "395", "'big'"]);
}

/// A balance over 24 months named 'T1-01'..'T2-12' where the month before
/// is put together from text: SUBST and NUMBR take the month apart, STR,
/// TRIM, LONG and FILL pad it back to two digits, and January reaches
/// December of the year before ('Y' | STR(year - 1) | '-12'). A write early
/// in the first year must roll through to the end of the second.
#[test]
fn balance_rolled_by_text_built_period_names_across_a_year_boundary() {
    let m = new();
    let periods: Vec<String> = (1..=2).flat_map(|y| (1..=12).map(move |mo| format!("T{y}-{mo:02}"))).collect();
    let mut el = leaves(&periods);
    el.extend([("T1".to_string(), C), ("T2".to_string(), C), ("All Years".to_string(), C)]);
    m.dim("Span", &el);
    m.edges("Span", "T1", &periods[..12]);
    m.edges("Span", "T2", &periods[12..]);
    m.edges("Span", "All Years", &["T1", "T2"]);
    m.dim("Depot", &[("d1", N), ("d2", N), ("Both", C)]);
    m.edges("Depot", "Both", &["d1", "d2"]);
    m.dim("RollM", &[("Flow", N), ("Bal", N)]);
    m.cube("Roll", &["Depot", "Span", "RollM"]);
    let mut flows = [[0.0; 24]; 2];
    for k in 0..24 {
        flows[0][k] = ((k * 7) % 11) as f64 - 3.0;
        flows[1][k] = if k % 6 == 0 { k as f64 + 1.0 } else { 0.0 };
    }
    for (di, d) in ["d1", "d2"].iter().enumerate() {
        for (k, p) in periods.iter().enumerate() {
            if flows[di][k] != 0.0 {
                m.put("Roll", &[d, p, "Flow"], flows[di][k]);
            }
        }
    }
    m.rules(
        "Roll",
        "['Bal'] = N: ['Flow'] + IF(SUBST(!Span, 4, 2) @= '01',
            IF(SUBST(!Span, 2, 1) @= '1', 0,
               DB('Roll', !Depot, 'T' | TRIM(STR(NUMBR(SUBST(!Span, 2, 1)) - 1, 1, 0)) | '-12', 'Bal')),
            DB('Roll', !Depot, SUBST(!Span, 1, 3)
                | FILL('0', 2 - LONG(TRIM(STR(NUMBR(SUBST(!Span, 4, 2)) - 1, 2, 0))))
                | TRIM(STR(NUMBR(SUBST(!Span, 4, 2)) - 1, 2, 0)), 'Bal'));",
    );
    let check = |flows: &[[f64; 24]; 2], what: &str| {
        let mut both_all = 0.0;
        for (di, d) in ["d1", "d2"].iter().enumerate() {
            let mut bal = 0.0;
            let mut bals = Vec::new();
            for (k, p) in periods.iter().enumerate() {
                bal += flows[di][k];
                assert_eq!(m.n("Roll", &[d, p, "Bal"]), bal, "{what} {d} {p}");
                bals.push(bal);
            }
            let y1: f64 = bals[..12].iter().sum();
            let all: f64 = bals.iter().sum();
            assert_eq!(m.n("Roll", &[d, "T1", "Bal"]), y1, "{what} {d} T1");
            assert_eq!(m.n("Roll", &[d, "All Years", "Bal"]), all, "{what} {d} all");
            both_all += all;
        }
        assert_eq!(m.n("Roll", &["Both", "All Years", "Bal"]), both_all, "{what} both");
    };
    check(&flows, "start");
    m.put("Roll", &["d1", "T1-05", "Flow"], 100.0);
    flows[0][4] = 100.0;
    check(&flows, "after a T1-05 write");
}

// ---------------------------------------------------------------------------
// Dates and math
// ---------------------------------------------------------------------------

/// Dates moved by a number of days and taken apart again: DAYNO of a text
/// attribute, DATE with four- and two-digit years, YEAR/MONTH/DAY of the
/// text, DATES putting a two-digit date back together. Leap days (2024,
/// 2000) and a non-leap century (2100) and a year end; expected values from
/// a civil-date algorithm in plain Rust.
#[test]
fn dates_moved_by_days_and_taken_apart_across_leap_days_and_centuries() {
    let m = new();
    let starts = [(2024, 2, 28, 2), (2023, 12, 31, 1), (1999, 12, 31, 0), (2000, 2, 28, 1), (2100, 2, 28, 1)];
    let items = names("e", starts.len());
    let mut el = leaves(&items);
    el.push(("All".into(), C));
    m.dim("Item", &el);
    m.edges("Item", "All", &items);
    m.attr("Item", "Start", AttributeKind::String);
    m.dim("DM", &[("Days", N), ("Serial", N), ("Ymd", N), ("End", S), ("Short", S)]);
    m.cube("Dates", &["Item", "DM"]);
    for (i, (y, mo, d, days)) in items.iter().zip(starts) {
        m.sattr("Item", i, "Start", &format!("{y:04}-{mo:02}-{d:02}"));
        if days != 0 {
            m.put("Dates", &[i, "Days"], f64::from(days));
        }
    }
    m.rules(
        "Dates",
        "['Serial'] = N: DAYNO(ATTRS('Item', !Item, 'Start')) + ['Days'];
         ['End'] = S: DATE(DAYNO(ATTRS('Item', !Item, 'Start')) + ['Days'], 1);
         ['Ymd'] = N: YEAR(DATE(['Serial'], 1)) * 10000 + MONTH(DATE(['Serial'], 1)) * 100 + DAY(DATE(['Serial'], 1));
         ['Short'] = S: DATES(YEAR(DATE(['Serial'])), MONTH(DATE(['Serial'])), DAY(DATE(['Serial'])));",
    );
    let mut total = 0.0;
    for (i, (y, mo, d, days)) in items.iter().zip(starts) {
        let s = serial(y, mo, d) + i64::from(days);
        let (ey, em, ed) = ymd(s);
        assert_eq!(m.n("Dates", &[i, "Serial"]), s as f64, "{i}");
        assert_eq!(m.s("Dates", &[i, "End"]), format!("{ey:04}-{em:02}-{ed:02}"), "{i}");
        assert_eq!(m.n("Dates", &[i, "Ymd"]), (ey * 10000 + em * 100 + ed) as f64, "{i}");
        assert_eq!(m.s("Dates", &[i, "Short"]), format!("{:02}-{em:02}-{ed:02}", ey % 100), "{i}");
        total += s as f64;
    }
    // By hand: 2024-02-28 + 2 is 2024-03-01; 2100-02-28 + 1 is 2100-03-01.
    assert_eq!(m.s("Dates", &["e0", "End"]), "2024-03-01");
    assert_eq!(m.s("Dates", &["e3", "End"]), "2000-02-29");
    assert_eq!(m.s("Dates", &["e4", "Short"]), "00-03-01");
    assert_eq!(m.n("Dates", &["All", "Serial"]), total);
}

/// TIMST with year, month, day, hour, minute, month-name and day codes, and
/// TIMVL parts, of serial dates with exact fractions of a day (13:30 is
/// 0.5625, so no rounding of the time is involved). Month names are the
/// upper-case abbreviations.
#[test]
fn timst_and_timvl_of_serial_dates_with_exact_times() {
    let m = new();
    let stamps = [(2025, 7, 4, 0.5625, 13, 30), (1961, 1, 9, 0.25, 6, 0), (2048, 2, 29, 0.75, 18, 0)];
    m.dim("Item", &[("t0", N), ("t1", N), ("t2", N), ("All", C)]);
    m.edges("Item", "All", &["t0", "t1", "t2"]);
    m.attr("Item", "At", AttributeKind::Numeric);
    let mon = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
    for (k, (y, mo, d, f, ..)) in stamps.iter().enumerate() {
        m.nattr("Item", &format!("t{k}"), "At", serial(*y, *mo, *d) as f64 + f);
    }
    m.dim("TM", &[("Stamp", S), ("Hour", N), ("Mon", N)]);
    m.cube("Times", &["Item", "TM"]);
    m.rules(
        "Times",
        r"['Stamp'] = S: TIMST(ATTRN('Item', !Item, 'At'), '\Y/\m/\d \h:\i \M \D');
          ['Hour'] = N: TIMVL(ATTRN('Item', !Item, 'At'), 'H') * 100 + TIMVL(ATTRN('Item', !Item, 'At'), 'I');
          ['Mon'] = N: TIMVL(ATTRN('Item', !Item, 'At'), 'Y') * 100 + TIMVL(ATTRN('Item', !Item, 'At'), 'M');",
    );
    let (mut hours, mut mons) = (0.0, 0.0);
    for (k, (y, mo, d, _, h, mi)) in stamps.iter().enumerate() {
        let t = format!("t{k}");
        let want = format!("{y:04}/{mo:02}/{d:02} {h:02}:{mi:02} {} {d}", mon[(*mo - 1) as usize]);
        assert_eq!(m.s("Times", &[&t, "Stamp"]), want, "{t}");
        let hour = (h * 100 + mi) as f64;
        let month = (y * 100 + mo) as f64;
        assert_eq!(m.n("Times", &[&t, "Hour"]), hour, "{t}");
        assert_eq!(m.n("Times", &[&t, "Mon"]), month, "{t}");
        hours += hour;
        mons += month;
    }
    assert_eq!(m.s("Times", &["t0", "Stamp"]), "2025/07/04 13:30 JUL 4");
    assert_eq!(m.n("Times", &["All", "Hour"]), hours);
    assert_eq!(m.n("Times", &["All", "Mon"]), mons);
}

/// Aging buckets from text due dates against an as-of date held in a text
/// cell of a control cube: DAYNO differences, a missing due date (LONG = 0)
/// flagged, totals per bucket over 300 invoices (kernels); then the as-of date and one due date change
/// and every bucket total follows.
#[test]
fn aging_buckets_from_text_dates_follow_the_as_of_date() {
    let m = new();
    let inv = names("n", 300);
    let mut el = leaves(&inv);
    el.push(("All".into(), C));
    m.dim("Inv", &el);
    m.edges("Inv", "All", &inv);
    m.dim("AgeM", &[("Due", S), ("Amt", N), ("Age", N), ("B30", N), ("B60", N), ("Over", N)]);
    m.dim("CtlDim", &[("Main", N)]);
    m.dim("CtlM", &[("AsOf", S)]);
    m.cube("Aging", &["Inv", "AgeM"]);
    m.cube("Ctl", &["CtlDim", "CtlM"]);
    let date = |s: i64| {
        let (y, mo, d) = ymd(s);
        format!("{y:04}-{mo:02}-{d:02}")
    };
    let asof0 = serial(2025, 3, 31);
    let mut due: Vec<Option<i64>> =
        (0..300).map(|k| if k % 5 == 4 { None } else { Some(asof0 - ((k * 9) % 400) as i64) }).collect();
    let amt = |k: usize| ((k + 1) * 10) as f64;
    let mut texts = Vec::new();
    let mut amts = Vec::new();
    for (k, i) in inv.iter().enumerate() {
        if let Some(d) = due[k] {
            texts.push((vec![i.clone(), "Due".into()], date(d)));
        }
        amts.push((vec![i.clone(), "Amt".into()], amt(k)));
    }
    m.put_many("Aging", texts);
    m.put_many("Aging", amts);
    m.put("Ctl", &["Main", "AsOf"], date(asof0).as_str());
    m.rules(
        "Aging",
        "['Age'] = N: IF(LONG(['Due']) = 0, -1, DAYNO(DB('Ctl', 'Main', 'AsOf')) - DAYNO(['Due']));
         ['B30'] = N: IF(['Age'] >= 0 & ['Age'] <= 30, ['Amt'], 0);
         ['B60'] = N: IF(['Age'] > 30 & ['Age'] <= 60, ['Amt'], 0);
         ['Over'] = N: IF(['Age'] > 60, ['Amt'], IF(LONG(['Due']) = 0, ['Amt'] * 1000, 0));",
    );
    let check = |asof: i64, due: &[Option<i64>], what: &str| {
        let (mut age, mut b30, mut b60, mut over) = (0.0, 0.0, 0.0, 0.0);
        let ages: Vec<f64> = due.iter().map(|d| d.map_or(-1.0, |d| (asof - d) as f64)).collect();
        for k in 0..inv.len() {
            let a = ages[k];
            age += a;
            if (0.0..=30.0).contains(&a) {
                b30 += amt(k);
            }
            if a > 30.0 && a <= 60.0 {
                b60 += amt(k);
            }
            if a > 60.0 {
                over += amt(k);
            } else if due[k].is_none() {
                over += amt(k) * 1000.0;
            }
        }
        assert_eq!(m.n("Aging", &["All", "Age"]), age, "{what} age");
        assert_eq!(m.n("Aging", &["All", "B30"]), b30, "{what} B30");
        assert_eq!(m.n("Aging", &["All", "B60"]), b60, "{what} B60");
        assert_eq!(m.n("Aging", &["All", "Over"]), over, "{what} Over");
        for (k, i) in inv.iter().enumerate().step_by(7) {
            assert_eq!(m.n("Aging", &[i, "Age"]), ages[k], "{what} {i}");
        }
    };
    check(asof0, &due, "start");
    let asof1 = serial(2025, 5, 15);
    m.put("Ctl", &["Main", "AsOf"], date(asof1).as_str());
    check(asof1, &due, "new as-of");
    m.put("Aging", &["n4", "Due"], date(asof1 - 40).as_str());
    due[4] = Some(asof1 - 40);
    check(asof1, &due, "a due date filled in");
}

/// An allocation rounded to cents with ROUNDP, the rounding difference put
/// on the last child (found by `ELCOMP(parent, ELCOMPN(parent))`) by reading
/// the parent's total of the rounded rule leaves: the allocated total is
/// exactly the rounded budget, before and after a share changes.
#[test]
fn rounded_allocation_puts_the_rounding_difference_on_the_last_child() {
    let m = new();
    let items = ["p1", "p2", "p3", "p4", "p5", "p6", "p7"];
    let mut el: Vec<(&str, ElementType)> = items.iter().map(|i| (*i, N)).collect();
    el.push(("Pool", C));
    m.dim("Item", &el);
    m.edges("Item", "Pool", &items);
    m.dim("AM", &[("Share", N), ("Raw", N), ("Alloc", N)]);
    m.dim("PotDim", &[("Main", N)]);
    m.dim("PotM", &[("Budget", N)]);
    m.cube("Alloc", &["Item", "AM"]);
    m.cube("Pot", &["PotDim", "PotM"]);
    let budget = 1000.003;
    m.put("Pot", &["Main", "Budget"], budget);
    let mut shares: Vec<f64> = (1..=7).map(f64::from).collect();
    for (i, s) in items.iter().zip(&shares) {
        m.put("Alloc", &[i, "Share"], *s);
    }
    m.rules(
        "Alloc",
        r"['Raw'] = N: ROUNDP(DB('Pot', 'Main', 'Budget') * ['Share'] \ DB('Alloc', 'Pool', 'Share'), 2);
          ['Alloc'] = N: IF(ELCOMP('Item', ELPAR('Item', !Item, 1), ELCOMPN('Item', ELPAR('Item', !Item, 1))) @= !Item,
              ['Raw'] + ROUNDP(DB('Pot', 'Main', 'Budget'), 2) - DB('Alloc', 'Pool', 'Raw'),
              ['Raw']);",
    );
    let check = |shares: &[f64], what: &str| {
        let t: f64 = shares.iter().sum();
        let raw: Vec<f64> = shares.iter().map(|s| ((budget * s) / t * 100.0).round() / 100.0).collect();
        let sum_raw: f64 = raw.iter().sum();
        for (k, i) in items.iter().enumerate() {
            approx(m.n("Alloc", &[i, "Raw"]), raw[k], &format!("{what} {i} raw"));
            let want = if k == 6 { raw[k] + 1000.0 - sum_raw } else { raw[k] };
            approx(m.n("Alloc", &[i, "Alloc"]), want, &format!("{what} {i} alloc"));
        }
        approx(m.n("Alloc", &["Pool", "Raw"]), sum_raw, &format!("{what} raw total"));
        approx(m.n("Alloc", &["Pool", "Alloc"]), 1000.0, &format!("{what} allocated"));
    };
    check(&shares, "start");
    m.put("Alloc", &["p3", "Share"], 10.0);
    shares[2] = 10.0;
    check(&shares, "after a share change");
}

/// Compound growth written as `EXP(LN(1 + r) * n)` with the year number
/// from DIMIX, guarded by `ISUND(LN(...))` and `1 + r <= 0` (a rate of -1
/// gives LN(0), -2 gives LN(-1)), and SQRT/ABS of the difference; expected
/// values from `powi` in Rust.
#[test]
fn compound_growth_through_exp_ln_with_undefined_guards() {
    let m = new();
    m.dim("Item", &[("a", N), ("b", N), ("c", N), ("d", N), ("Items", C)]);
    m.edges("Item", "Items", &["a", "b", "c", "d"]);
    let years = names("y", 10);
    let mut el = leaves(&years);
    el.push(("AllYr".into(), C));
    m.dim("Yr", &el);
    m.edges("Yr", "AllYr", &years);
    m.dim("GM", &[("Base", N), ("Tariff", N), ("Val", N), ("Vol", N)]);
    m.cube("G", &["Item", "Yr", "GM"]);
    let inputs = [("a", 100.0, 0.05), ("b", 50.0, -1.0), ("c", 7.0, -2.0)];
    for (i, b, r) in inputs {
        m.put("G", &[i, "y0", "Base"], b);
        m.put("G", &[i, "y0", "Tariff"], r);
    }
    m.rules(
        "G",
        "['Val'] = N: IF(ISUND(LN(1 + DB('G', !Item, 'y0', 'Tariff'))) = 1 % (1 + DB('G', !Item, 'y0', 'Tariff')) <= 0, -1,
            DB('G', !Item, 'y0', 'Base') * EXP(LN(1 + DB('G', !Item, 'y0', 'Tariff')) * (DIMIX('Yr', !Yr) - 1)));
         ['Vol'] = N: SQRT(ABS(['Val'] - DB('G', !Item, 'y0', 'Base')));",
    );
    let mut all_val = 0.0;
    for (i, b, r) in inputs.iter().copied().chain([("d", 0.0, 0.0)]) {
        let mut year_val = 0.0;
        for (k, y) in years.iter().enumerate() {
            let val = if 1.0 + r <= 0.0 { -1.0 } else { b * (1.0 + r).powi(k as i32) };
            approx(m.n("G", &[i, y, "Val"]), val, &format!("{i} {y} val"));
            approx(m.n("G", &[i, y, "Vol"]), (val - b).abs().sqrt(), &format!("{i} {y} vol"));
            year_val += val;
        }
        approx(m.n("G", &[i, "AllYr", "Val"]), year_val, &format!("{i} all years"));
        all_val += year_val;
    }
    approx(m.n("G", &["Items", "AllYr", "Val"]), all_val, "grand total");
}

/// PAYMT, FV and PV with a rate of 0 guarded (an error cell otherwise, as
/// docs/rules.md says): the present value of the payments is the principal
/// again, an identity checked independently of the formulas.
#[test]
fn annuity_functions_with_a_zero_rate_guard_give_back_the_principal() {
    let m = new();
    let loans = ["l1", "l2", "l3", "l4"];
    let mut el: Vec<(&str, ElementType)> = loans.iter().map(|l| (*l, N)).collect();
    el.push(("All", C));
    m.dim("Loan", &el);
    m.edges("Loan", "All", &loans);
    m.dim("LoanM", &[("Principal", N), ("Tariff", N), ("Count", N), ("Pay", N), ("Fut", N), ("Worth", N)]);
    m.cube("Loans", &["Loan", "LoanM"]);
    let data = [("l1", 10_000.0, 0.01, 12.0), ("l2", 5000.0, 0.005, 60.0), ("l3", 1200.0, 0.0, 12.0)];
    for (l, p, r, n) in data {
        m.put("Loans", &[l, "Principal"], p);
        if r != 0.0 {
            m.put("Loans", &[l, "Tariff"], r);
        }
        m.put("Loans", &[l, "Count"], n);
    }
    m.rules(
        "Loans",
        r"['Pay'] = N: IF(['Tariff'] = 0, IF(['Count'] = 0, 0, ['Principal'] \ ['Count']),
              PAYMT(['Principal'], ['Tariff'], ['Count']));
          ['Fut'] = N: IF(['Tariff'] = 0, ['Pay'] * ['Count'], FV(['Pay'], ['Tariff'], ['Count']));
          ['Worth'] = N: IF(['Tariff'] = 0, ['Pay'] * ['Count'], PV(['Pay'], ['Tariff'], ['Count']));",
    );
    let mut total = 0.0;
    for (l, p, r, n) in data {
        let pay = if r == 0.0 { p / n } else { p * r / (1.0 - (1.0 + r).powf(-n)) };
        let fut = if r == 0.0 { pay * n } else { pay * ((1.0 + r).powf(n) - 1.0) / r };
        approx(m.n("Loans", &[l, "Pay"]), pay, &format!("{l} pay"));
        approx(m.n("Loans", &[l, "Fut"]), fut, &format!("{l} fut"));
        approx(m.n("Loans", &[l, "Worth"]), p, &format!("{l} present value is the principal"));
        total += p;
    }
    assert_eq!(m.n("Loans", &["l4", "Pay"]), 0.0);
    approx(m.n("Loans", &["All", "Worth"]), total, "total");
}

/// STR rounds a number from its exact binary value (halves away from zero;
/// engine comment, as the reference: 25.15 is 25.1499... and gives 25.1 at
/// one place), while ROUNDP works on the decimal value (documented 1.005 ->
/// 1.01, halves up). Joined in one text per value.
#[test]
fn str_rounds_the_binary_value_while_roundp_rounds_the_decimal_one() {
    let m = new();
    let vals = [("x1", 2.345), ("x2", 25.15), ("x3", 2.25), ("x4", -1.005), ("x5", 1.005)];
    let el: Vec<(&str, ElementType)> = vals.iter().map(|(x, _)| (*x, N)).collect();
    m.dim("Item", &el);
    m.dim("StrM", &[("v", N), ("A", S)]);
    m.cube("Strs", &["Item", "StrM"]);
    for (x, v) in vals {
        m.put("Strs", &[x, "v"], v);
    }
    m.rules(
        "Strs",
        "['A'] = S: TRIM(STR(['v'], 10, 2)) | '|' | TRIM(STR(ROUNDP(['v'], 2), 10, 2)) | '|' | TRIM(STR(['v'], 10, 1));",
    );
    // 2.345 is 2.34500000000000019...; 25.15 is 25.14999999999999857...;
    // 2.25 is exact; 1.005 is 1.00499999999999989...
    for (x, want) in [
        ("x1", "2.35|2.35|2.3"),
        ("x2", "25.15|25.15|25.1"),
        ("x3", "2.25|2.25|2.3"),
        ("x4", "-1.00|-1.00|-1.0"),
        ("x5", "1.00|1.01|1.0"),
    ] {
        assert_eq!(m.s("Strs", &[x, "A"]), want, "{x}");
    }
}

/// Text functions on names with characters outside ASCII (ü, Ø, €): SUBST,
/// DELET, LONG and SCAN count characters, not bytes; UPPER maps ü to Ü;
/// CHARW and CODEW are the Unicode code points.
#[test]
fn text_functions_count_characters_of_non_ascii_names() {
    let m = new();
    m.dim("Name", &[("Müller", N), ("Ølstue", N), ("abc€", N)]);
    m.dim("NM", &[("Out", S), ("Len", N), ("Cd", N)]);
    m.cube("Names", &["Name", "NM"]);
    m.rules(
        "Names",
        "['Out'] = S: UPPER(SUBST(!Name, 2, 3)) | CHARW(8364) | DELET(!Name, 1, 1);
         ['Len'] = N: LONG(!Name) * 100 + SCAN('l', !Name);
         ['Cd'] = N: CODEW(!Name, 2);",
    );
    for (n, out, len, cd) in
        [("Müller", "ÜLL€üller", 603.0, 252.0), ("Ølstue", "LST€lstue", 602.0, 108.0), ("abc€", "BC€€bc€", 400.0, 98.0)]
    {
        assert_eq!(m.s("Names", &[n, "Out"]), out, "{n}");
        assert_eq!(m.n("Names", &[n, "Len"]), len, "{n}");
        assert_eq!(m.n("Names", &[n, "Cd"]), cd, "{n}");
    }
}

/// ConsolidatedAvg/Min/Max/Count with flags 0..3 over rule-calculated
/// leaves of a total with weights 1, -1 and 0 (docs/rules.md: weight-0
/// leaves are not counted; flag 1 weights; flag 2 leaves out empty cells).
/// The rule gives 1 at a leaf whose input is empty and 0 at another; a cell
/// whose value is 0 is taken as empty.
#[test]
fn consolidated_statistics_over_rule_leaves_with_signed_and_zero_weights() {
    let m = new();
    m.dim("Item", &[("a", N), ("b", N), ("c", N), ("d", N), ("e", N), ("G", C)]);
    m.wedges("Item", "G", &[("a", 1.0), ("b", -1.0), ("c", 0.0), ("d", 1.0), ("e", 1.0)]);
    let stats = ["Avg0", "Avg1", "Avg2", "Avg3", "Min0", "Min1", "Min2", "Max0", "Max3", "Cnt0", "Cnt2"];
    let mut el = vec![("V", N), ("W", N)];
    el.extend(stats.iter().map(|s| (*s, N)));
    m.dim("StM", &el);
    m.cube("Stats", &["Item", "StM"]);
    for (i, v) in [("a", 4.0), ("b", 6.0), ("c", 100.0), ("e", -2.0)] {
        m.put("Stats", &[i, "V"], v);
    }
    m.rules(
        "Stats",
        "['W'] = N: IF(!Item @= 'e', 0, ['V'] + 1);
         ['Avg0'] = C: ConsolidatedAvg(0, '', !Item, 'W');
         ['Avg1'] = C: ConsolidatedAvg(1, '', !Item, 'W');
         ['Avg2'] = C: ConsolidatedAvg(2, '', !Item, 'W');
         ['Avg3'] = C: ConsolidatedAvg(3, '', !Item, 'W');
         ['Min0'] = C: ConsolidatedMin(0, '', !Item, 'W');
         ['Min1'] = C: ConsolidatedMin(1, '', !Item, 'W');
         ['Min2'] = C: ConsolidatedMin(2, '', !Item, 'W');
         ['Max0'] = C: ConsolidatedMax(0, '', !Item, 'W');
         ['Max3'] = C: ConsolidatedMax(3, '', !Item, 'W');
         ['Cnt0'] = C: ConsolidatedCount(0, '', !Item, 'W');
         ['Cnt2'] = C: ConsolidatedCount(2, '', !Item, 'W');",
    );
    // W: a 5, b 7, c 101 (weight 0: not counted), d 1, e 0.
    assert_eq!(m.n("Stats", &["d", "W"]), 1.0);
    assert_eq!(m.n("Stats", &["G", "W"]), -1.0, "5 - 7 + 0 x 101 + 1 + 0");
    let counted = [(5.0, 1.0), (7.0, -1.0), (1.0, 1.0), (0.0, 1.0)];
    let pick = |weighted: bool, skip_empty: bool| -> Vec<f64> {
        counted
            .iter()
            .filter(|(v, _)| !skip_empty || *v != 0.0)
            .map(|(v, w)| if weighted { v * w } else { *v })
            .collect()
    };
    let avg = |xs: Vec<f64>| xs.iter().sum::<f64>() / xs.len() as f64;
    let min = |xs: Vec<f64>| xs.into_iter().fold(f64::INFINITY, f64::min);
    let max = |xs: Vec<f64>| xs.into_iter().fold(f64::NEG_INFINITY, f64::max);
    approx(m.n("Stats", &["G", "Avg0"]), avg(pick(false, false)), "Avg0 = 13 / 4");
    approx(m.n("Stats", &["G", "Avg1"]), avg(pick(true, false)), "Avg1 = -1 / 4");
    approx(m.n("Stats", &["G", "Avg2"]), avg(pick(false, true)), "Avg2 = 13 / 3");
    approx(m.n("Stats", &["G", "Avg3"]), avg(pick(true, true)), "Avg3 = -1 / 3");
    assert_eq!(m.n("Stats", &["G", "Min0"]), min(pick(false, false)), "Min0 = 0");
    assert_eq!(m.n("Stats", &["G", "Min1"]), min(pick(true, false)), "Min1 = -7");
    assert_eq!(m.n("Stats", &["G", "Min2"]), min(pick(false, true)), "Min2 = 1");
    assert_eq!(m.n("Stats", &["G", "Max0"]), max(pick(false, false)), "Max0 = 7");
    assert_eq!(m.n("Stats", &["G", "Max3"]), max(pick(true, true)), "Max3 = 5");
    assert_eq!(m.n("Stats", &["G", "Cnt0"]), 4.0);
    assert_eq!(m.n("Stats", &["G", "Cnt2"]), 3.0);
}

/// ConsolidateChildren at a second parent of an overridden group sums the
/// children as they read (the override included), while the first parent
/// still sums the leaves (docs/rules.md).
#[test]
fn consolidate_children_takes_an_overridden_child_where_the_plain_total_does_not() {
    let m = new();
    m.dim("Item", &[("a", N), ("b", N), ("c", N), ("G1", C), ("G2", C), ("Top", C), ("Top2", C)]);
    m.edges("Item", "G1", &["a", "b"]);
    m.edges("Item", "G2", &["c"]);
    m.edges("Item", "Top", &["G1", "G2"]);
    m.edges("Item", "Top2", &["G1", "G2"]);
    m.dim("VM", &[("V", N)]);
    m.cube("Kids", &["Item", "VM"]);
    for (i, v) in [("a", 1.0), ("b", 2.0), ("c", 3.0)] {
        m.put("Kids", &[i, "V"], v);
    }
    m.rules(
        "Kids",
        "['G1', 'V'] = C: 100 + ELCOMPN('Item', !Item);
         ['Top2', 'V'] = C: ConsolidateChildren('Item');",
    );
    assert_eq!(m.n("Kids", &["G1", "V"]), 102.0);
    assert_eq!(m.n("Kids", &["Top", "V"]), 6.0, "leaves");
    assert_eq!(m.n("Kids", &["Top2", "V"]), 105.0, "children: 102 + 3");
    m.put("Kids", &["c", "V"], 10.0);
    assert_eq!(m.n("Kids", &["Top2", "V"]), 112.0);
    assert_eq!(m.n("Kids", &["Top", "V"]), 13.0);
}

// ---------------------------------------------------------------------------
// Element functions
// ---------------------------------------------------------------------------

/// A sign flip by `ELWEIGHT(dim, ELPAR(dim, !e, 1), !e)` over a chart of
/// accounts with -1 and 2 weights: the signed totals are the weighted sums
/// of the signed leaves; an account with no parent gets weight 0.
#[test]
fn elweight_of_the_first_parent_flips_signs_across_weighted_levels() {
    let m = new();
    m.dim(
        "Acct",
        &[("Rev1", N), ("Rev2", N), ("Cogs", N), ("Opex", N), ("Levy", N), ("Memo", N), ("Profit", C), ("Net", C)],
    );
    m.wedges("Acct", "Profit", &[("Rev1", 1.0), ("Rev2", 1.0), ("Cogs", -1.0), ("Opex", -1.0)]);
    m.wedges("Acct", "Net", &[("Profit", 2.0), ("Levy", -1.0)]);
    m.dim("AcM", &[("Amt", N), ("Signed", N)]);
    m.cube("Chart", &["Acct", "AcM"]);
    let amts = [("Rev1", 100.0), ("Rev2", 50.0), ("Cogs", 30.0), ("Opex", 20.0), ("Levy", 7.0), ("Memo", 9.0)];
    for (a, v) in amts {
        m.put("Chart", &[a, "Amt"], v);
    }
    m.rules("Chart", "['Signed'] = N: ['Amt'] * ELWEIGHT('Acct', ELPAR('Acct', !Acct, 1), !Acct);");
    for (a, want) in [("Rev1", 100.0), ("Cogs", -30.0), ("Levy", -7.0), ("Memo", 0.0)] {
        assert_eq!(m.n("Chart", &[a, "Signed"]), want, "{a}");
    }
    // Profit: 100 + 50 - (-30) - (-20); Net: 2 x 200 - (-7).
    assert_eq!(m.n("Chart", &["Profit", "Signed"]), 200.0);
    assert_eq!(m.n("Chart", &["Net", "Signed"]), 407.0);
    assert_eq!(m.n("Chart", &["Profit", "Amt"]), 100.0);
    assert_eq!(m.n("Chart", &["Net", "Amt"]), 193.0);
}

/// An annual amount spread by `DIMIX / ((DIMSIZ - 1) * DIMSIZ \ 2)`; adding
/// a period to the dimension changes DIMSIZ and DIMIX, and every spread
/// value and total must follow the new dimension (no stale figure).
#[test]
fn spread_by_dimix_and_dimsiz_follows_a_new_element() {
    let m = new();
    m.dim("Span", &[("q1", N), ("q2", N), ("q3", N), ("q4", N), ("FY", C)]);
    m.edges("Span", "FY", &["q1", "q2", "q3", "q4"]);
    m.dim("Item", &[("a", N), ("b", N)]);
    m.dim("PlM", &[("Annual", N)]);
    m.dim("SpM", &[("Amt", N)]);
    m.cube("PlanA", &["Item", "PlM"]);
    m.cube("Spread", &["Item", "Span", "SpM"]);
    m.put("PlanA", &["a", "Annual"], 1000.0);
    m.rules(
        "Spread",
        r"['Amt'] = N: DB('PlanA', !Item, 'Annual') * DIMIX('Span', !Span) \ ((DIMSIZ('Span') - 1) * DIMSIZ('Span') \ 2);",
    );
    // DIMSIZ 5: (4 x 5) \ 2 = 10.
    for (p, want) in [("q1", 100.0), ("q2", 200.0), ("q3", 300.0), ("q4", 400.0), ("FY", 1000.0)] {
        approx(m.n("Spread", &["a", p, "Amt"]), want, p);
    }
    assert_eq!(m.n("Spread", &["b", "FY", "Amt"]), 0.0);
    m.add("Span", &[("q5", N)]);
    m.edges("Span", "FY", &["q5"]);
    // DIMSIZ 6: (5 x 6) \ 2 = 15; q5 is element 6 (after FY).
    for (p, k) in [("q1", 1.0), ("q4", 4.0), ("q5", 6.0)] {
        approx(m.n("Spread", &["a", p, "Amt"]), 1000.0 * k / 15.0, p);
    }
    approx(m.n("Spread", &["a", "FY", "Amt"]), 1000.0 * 16.0 / 15.0, "FY after");
}

/// The org with a leaf under two parents at different depths
/// (x under Mid under Top, and under Alt).
fn org_model(m: &M, measure: (&str, ElementType)) {
    m.dim("Org", &[("x", N), ("y", N), ("Mid", C), ("Top", C), ("Alt", C)]);
    m.edges("Org", "Mid", &["x"]);
    m.edges("Org", "Top", &["Mid", "y"]);
    m.edges("Org", "Alt", &["x"]);
    m.dim("OM", &[measure]);
    m.cube("Orgs", &["Org", "OM"]);
}

/// ELISANC, ELISPAR and ELISCOMP with the element on either side, packed
/// into one number per element by an unqualified statement (leaves and
/// totals). Reference semantics: ELISANC(d, e1, e2) is e1 an ancestor of e2,
/// ELISPAR(d, e1, e2) is e1 a parent of e2, ELISCOMP(d, e1, e2) is e1 a
/// child of e2.
#[test]
fn ancestor_parent_and_component_tests_on_a_two_parent_leaf() {
    let m = new();
    org_model(&m, ("Code", N));
    m.rules(
        "Orgs",
        "['Code'] = ELISANC('Org', 'Top', !Org) + 2 * ELISPAR('Org', 'Mid', !Org) + 4 * ELISCOMP('Org', !Org, 'Alt')
            + 8 * ELISCOMP('Org', !Org, 'Top') + 16 * ELISANC('Org', !Org, 'x');",
    );
    // x: 1 + 2 + 4; y: 1 + 8; Mid: 1 + 8 + 16; Alt: 16; Top: 16.
    for (e, want) in [("x", 7.0), ("y", 9.0), ("Mid", 25.0), ("Alt", 16.0), ("Top", 16.0)] {
        assert_eq!(m.n("Orgs", &[e, "Code"]), want, "{e}");
    }
}

/// ISLEAF, DTYPE, ELPARN, ELCOMPN and ELLEV in one text statement held at
/// every level.
#[test]
fn isleaf_and_dtype_describe_each_element_in_a_text_rule() {
    let m = new();
    org_model(&m, ("Desc", S));
    m.rules(
        "Orgs",
        "['Desc'] = S: IF(ISLEAF = 1, 'L' | STR(ELPARN('Org', !Org), 1, 0),
            DTYPE('Org', !Org) | STR(ELCOMPN('Org', !Org), 1, 0) | STR(ELLEV('Org', !Org), 1, 0));",
    );
    for (e, want) in [("x", "L2"), ("y", "L1"), ("Mid", "C11"), ("Alt", "C11"), ("Top", "C22")] {
        assert_eq!(m.s("Orgs", &[e, "Desc"]), want, "{e}");
    }
}

/// DNEXT, TABDIM and DNLEV combined: the next element in dimension order
/// (none after the last), the cube's second dimension, the number of levels.
#[test]
fn dnext_of_tabdim_and_dnlev_walk_the_dimension() {
    let m = new();
    m.dim("Shelf", &[("s1", N), ("s2", N), ("s3", N), ("Rack", C), ("Wall", C)]);
    m.edges("Shelf", "Rack", &["s1", "s2"]);
    m.edges("Shelf", "Wall", &["Rack", "s3"]);
    m.dim("KilnM", &[("Info", S)]);
    m.cube("Kiln", &["Shelf", "KilnM"]);
    m.rules(
        "Kiln",
        "['Info'] = S: DNEXT(TABDIM('Kiln', 1), !Shelf) | ':' | TABDIM('Kiln', 2) | ':'
            | STR(DNLEV(TABDIM('Kiln', 1)), 1, 0);",
    );
    for (e, want) in [("s1", "s2:KilnM:3"), ("s3", "Rack:KilnM:3"), ("Rack", "Wall:KilnM:3"), ("Wall", ":KilnM:3")] {
        assert_eq!(m.s("Kiln", &[e, "Info"]), want, "{e}");
    }
}

/// A total written out child by child with `ELCOMP(..., k)` for k = 1..4
/// (the fourth names nothing and reads 0), with and without `ELWEIGHT`:
/// the weighted form equals the consolidation, the unweighted one does not,
/// one level and two levels up.
#[test]
fn children_summed_one_by_one_with_elcomp_and_elweight() {
    let m = new();
    m.dim("Item", &[("a", N), ("b", N), ("c", N), ("d", N), ("G", C), ("Top", C)]);
    m.wedges("Item", "G", &[("a", 1.0), ("b", 2.0), ("c", -1.0)]);
    m.wedges("Item", "Top", &[("G", 3.0), ("d", 1.0)]);
    m.dim("UnM", &[("V", N), ("Man", N), ("ManW", N)]);
    m.cube("Un", &["Item", "UnM"]);
    for (i, v) in [("a", 1.0), ("b", 10.0), ("c", 100.0), ("d", 5.0)] {
        m.put("Un", &[i, "V"], v);
    }
    let term = |k: usize, weighted: bool| {
        let db = format!("DB('Un', ELCOMP('Item', !Item, {k}), 'V')");
        if weighted {
            format!("ELWEIGHT('Item', !Item, ELCOMP('Item', !Item, {k})) * {db}")
        } else {
            db
        }
    };
    let sum = |weighted: bool| (1..=4).map(|k| term(k, weighted)).collect::<Vec<_>>().join(" + ");
    m.rules("Un", &format!("['Man'] = C: {};\n['ManW'] = C: {};", sum(false), sum(true)));
    // G: V = 1 + 20 - 100 = -79; Man = 111. Top: V = 3 x (-79) + 5 = -232;
    // Man = -79 + 5.
    assert_eq!(m.n("Un", &["G", "V"]), -79.0);
    assert_eq!(m.n("Un", &["G", "Man"]), 111.0);
    assert_eq!(m.n("Un", &["G", "ManW"]), -79.0);
    assert_eq!(m.n("Un", &["Top", "V"]), -232.0);
    assert_eq!(m.n("Un", &["Top", "Man"]), -74.0);
    assert_eq!(m.n("Un", &["Top", "ManW"]), -232.0);
}

// ---------------------------------------------------------------------------
// Cache invalidation
// ---------------------------------------------------------------------------

/// Every leaf of a 300-leaf total reads one fixed control cell of its own
/// cube (`['Ctl', 'Mode']`): a write of that one cell changes every leaf, so
/// a total kept from before (or brought up to date from the leaves the
/// changed cell "feeds") must be recomputed. Read alone and together with a
/// leaf (a slice), after each mode change.
#[test]
fn one_control_cell_read_by_every_leaf_invalidates_the_kept_total() {
    let m = new();
    let items = names("i", 300);
    let mut el = vec![("Ctl".to_string(), N)];
    el.extend(leaves(&items));
    el.push(("All".into(), C));
    m.dim("Item", &el);
    m.edges("Item", "All", &items);
    m.dim("CM", &[("Amt", N), ("Mode", N), ("Out", N)]);
    m.cube("Ctl", &["Item", "CM"]);
    let mut amt: Vec<f64> = (0..300).map(|k| if k % 10 == 9 { 0.0 } else { (k % 10 + 1) as f64 }).collect();
    for (k, i) in items.iter().enumerate() {
        if amt[k] != 0.0 {
            m.put("Ctl", &[i, "Amt"], amt[k]);
        }
    }
    m.rules(
        "Ctl",
        "['Out'] = N: IF(['Ctl', 'Mode'] = 1, ['Amt'] * 2,
            IF(['Ctl', 'Mode'] = 2, ['Amt'] + DIMIX('Item', !Item), ['Amt']));",
    );
    // DIMIX(i_k) = k + 2 ('Ctl' is first).
    let out = |mode: f64, k: usize, amt: &[f64]| match mode {
        1.0 => amt[k] * 2.0,
        2.0 => amt[k] + (k + 2) as f64,
        _ => amt[k],
    };
    let check = |mode: f64, amt: &[f64], what: &str| {
        let total: f64 = (0..300).map(|k| out(mode, k, amt)).sum();
        assert_eq!(m.n("Ctl", &["All", "Out"]), total, "{what}: alone");
        let both = m.many("Ctl", &[vec!["All", "Out"], vec!["i5", "Out"]]);
        assert_eq!(both, vec![total, out(mode, 5, amt)], "{what}: with a leaf");
    };
    check(0.0, &amt, "mode 0");
    for mode in [1.0, 2.0, 0.0, 2.0] {
        m.put("Ctl", &["Ctl", "Mode"], mode);
        check(mode, &amt, &format!("mode {mode}"));
    }
    m.put("Ctl", &["i9", "Amt"], 50.0);
    amt[9] = 50.0;
    check(2.0, &amt, "after an amount write");
}
