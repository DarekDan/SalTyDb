//! Edge cases of the rule engine, the consolidation engine, zero
//! suppression and the MDX engine: features that each work alone, used
//! together. Every expected value is worked out by hand in the comment
//! beside it (never taken from the engine). A test marked `#[ignore]` is a
//! failure found by the audit (see audit/engine-edge-cases.md).

use saltydb_core::name_prefix;

use saltydb_core::compat::NAME_PREFIX;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::{AttrValue, AttributeKind, CellValue, Database, DatabaseConfig, ElementSpec, ElementType, Op};

const N: ElementType = ElementType::Numeric;
const C: ElementType = ElementType::Consolidated;
const S: ElementType = ElementType::String;

fn add(dim: &str, hier: &str, name: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: dim.into(), hierarchy: hier.into(), name: name.into(), element_type: t }
}

fn edge(dim: &str, hier: &str, p: &str, c: &str, w: f64) -> Op {
    Op::AddEdge { dimension: dim.into(), hierarchy: hier.into(), parent: p.into(), child: c.into(), weight: w }
}

fn attr(dim: &str, element: &str, attribute: &str, value: AttrValue) -> Op {
    Op::SetAttribute {
        dimension: dim.into(),
        hierarchy: String::new(),
        element: element.into(),
        attribute: attribute.into(),
        value: Some(value),
    }
}

struct Shop {
    _dir: tempfile::TempDir,
    db: Arc<Database>,
}

/// The model of most tests.
///
/// Region: World{Europe{UK, France}, Asia{Japan}}, Net{UK, France -1},
/// Half{UK 0.5, Japan 2}, Nought{UK 0, Japan 1}, Hollow (no children),
/// Twice{Europe, UK}, Diamond{Europe 2, Net -1}; a second hierarchy
/// BySize: All Sizes{Big{UK, Japan}, Small{France}}. Attributes Currency
/// (UK GBP, France EUR, Japan JPY), Factor (UK 2, France 3) and the alias
/// Code (GB, FR, JP).
/// Month: Jan, Feb, Mar, Apr; Q1{Jan, Feb, Mar}, Q2{Apr}, Year{Q1, Q2},
/// Delta{Feb, Jan -1}. Attributes Prev (the month before) and Days.
/// Measure: Units, Price, Revenue, Cost, Profit{Revenue, Cost -1}, Flat,
/// Share, Bal, A, B, C1, D1, Note (S), Tag (S).
/// Cube Sales (Region, Month, Measure):
///   UK Jan: Units 10, Price 2, Cost 8, Note 'hot'
///   UK Feb: Units 5, Price 3
///   France Jan: Units 4, Price 5, Cost 20
///   Japan Mar: Units 7, Price 1, Cost 7
/// Cube Rates (Currency: GBP, EUR, JPY, All Cur; RateM: Rate, Label (S)):
///   GBP 1.5, EUR 1.25.
fn shop() -> Shop {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("E", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = vec![
        Op::CreateDimension { name: "Region".into() },
        Op::CreateDimension { name: "Month".into() },
        Op::CreateDimension { name: "Measure".into() },
        Op::CreateDimension { name: "Currency".into() },
        Op::CreateDimension { name: "RateM".into() },
    ];
    for (n, t) in [
        ("World", C),
        ("Europe", C),
        ("UK", N),
        ("France", N),
        ("Asia", C),
        ("Japan", N),
        ("Net", C),
        ("Half", C),
        ("Nought", C),
        ("Hollow", C),
        ("Twice", C),
        ("Diamond", C),
    ] {
        ops.push(add("Region", "", n, t));
    }
    for (p, ch, w) in [
        ("World", "Europe", 1.0),
        ("World", "Asia", 1.0),
        ("Europe", "UK", 1.0),
        ("Europe", "France", 1.0),
        ("Asia", "Japan", 1.0),
        ("Net", "UK", 1.0),
        ("Net", "France", -1.0),
        ("Half", "UK", 0.5),
        ("Half", "Japan", 2.0),
        ("Nought", "UK", 0.0),
        ("Nought", "Japan", 1.0),
        ("Twice", "Europe", 1.0),
        ("Twice", "UK", 1.0),
        ("Diamond", "Europe", 2.0),
        ("Diamond", "Net", -1.0),
    ] {
        ops.push(edge("Region", "", p, ch, w));
    }
    ops.push(Op::CreateHierarchy { dimension: "Region".into(), name: "BySize".into() });
    for (n, t) in [("All Sizes", C), ("Big", C), ("Small", C), ("UK", N), ("Japan", N), ("France", N)] {
        ops.push(add("Region", "BySize", n, t));
    }
    for (p, ch) in [("All Sizes", "Big"), ("All Sizes", "Small"), ("Big", "UK"), ("Big", "Japan"), ("Small", "France")]
    {
        ops.push(edge("Region", "BySize", p, ch, 1.0));
    }
    for (n, k) in
        [("Currency", AttributeKind::String), ("Factor", AttributeKind::Numeric), ("Code", AttributeKind::Alias)]
    {
        ops.push(Op::AddAttribute { dimension: "Region".into(), name: n.into(), kind: k });
    }
    for (e, cur, code) in [("UK", "GBP", "GB"), ("France", "EUR", "FR"), ("Japan", "JPY", "JP")] {
        ops.push(attr("Region", e, "Currency", AttrValue::Text(cur.into())));
        ops.push(attr("Region", e, "Code", AttrValue::Text(code.into())));
    }
    ops.push(attr("Region", "UK", "Factor", AttrValue::Number(2.0)));
    ops.push(attr("Region", "France", "Factor", AttrValue::Number(3.0)));

    for m in ["Jan", "Feb", "Mar", "Apr"] {
        ops.push(add("Month", "", m, N));
    }
    for m in ["Q1", "Q2", "Year", "Delta"] {
        ops.push(add("Month", "", m, C));
    }
    for (p, ch, w) in [
        ("Q1", "Jan", 1.0),
        ("Q1", "Feb", 1.0),
        ("Q1", "Mar", 1.0),
        ("Q2", "Apr", 1.0),
        ("Year", "Q1", 1.0),
        ("Year", "Q2", 1.0),
        ("Delta", "Feb", 1.0),
        ("Delta", "Jan", -1.0),
    ] {
        ops.push(edge("Month", "", p, ch, w));
    }
    ops.push(Op::AddAttribute { dimension: "Month".into(), name: "Prev".into(), kind: AttributeKind::String });
    ops.push(Op::AddAttribute { dimension: "Month".into(), name: "Days".into(), kind: AttributeKind::Numeric });
    for (m, p) in [("Feb", "Jan"), ("Mar", "Feb"), ("Apr", "Mar")] {
        ops.push(attr("Month", m, "Prev", AttrValue::Text(p.into())));
    }
    for (m, d) in [("Jan", 31.0), ("Feb", 28.0), ("Mar", 31.0), ("Apr", 30.0)] {
        ops.push(attr("Month", m, "Days", AttrValue::Number(d)));
    }

    for m in ["Units", "Price", "Revenue", "Cost"] {
        ops.push(add("Measure", "", m, N));
    }
    ops.push(add("Measure", "", "Profit", C));
    for m in ["Flat", "Share", "Bal", "A", "B", "C1", "D1"] {
        ops.push(add("Measure", "", m, N));
    }
    ops.push(add("Measure", "", "Note", S));
    ops.push(add("Measure", "", "Tag", S));
    ops.push(edge("Measure", "", "Profit", "Revenue", 1.0));
    ops.push(edge("Measure", "", "Profit", "Cost", -1.0));

    for c in ["GBP", "EUR", "JPY"] {
        ops.push(add("Currency", "", c, N));
    }
    ops.push(add("Currency", "", "All Cur", C));
    for c in ["GBP", "EUR", "JPY"] {
        ops.push(edge("Currency", "", "All Cur", c, 1.0));
    }
    ops.push(add("RateM", "", "Rate", N));
    ops.push(add("RateM", "", "Label", S));
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Region".into(), "Month".into(), "Measure".into()],
    });
    ops.push(Op::CreateCube { name: "Rates".into(), dimensions: vec!["Currency".into(), "RateM".into()] });
    db.execute(ops).unwrap();
    for (r, m, me, v) in [
        ("UK", "Jan", "Units", 10.0),
        ("UK", "Jan", "Price", 2.0),
        ("UK", "Jan", "Cost", 8.0),
        ("UK", "Feb", "Units", 5.0),
        ("UK", "Feb", "Price", 3.0),
        ("France", "Jan", "Units", 4.0),
        ("France", "Jan", "Price", 5.0),
        ("France", "Jan", "Cost", 20.0),
        ("Japan", "Mar", "Units", 7.0),
        ("Japan", "Mar", "Price", 1.0),
        ("Japan", "Mar", "Cost", 7.0),
    ] {
        put(&db, "Sales", &[r, m, me], v);
    }
    put_s(&db, "Sales", &["UK", "Jan", "Note"], "hot");
    put(&db, "Rates", &["GBP", "Rate"], 1.5);
    put(&db, "Rates", &["EUR", "Rate"], 1.25);
    Shop { _dir: dir, db }
}

/// `"Hier:Element"` names an element of another hierarchy.
fn specs(at: &[&str]) -> Vec<ElementSpec> {
    at.iter()
        .map(|e| match e.split_once("::") {
            Some((h, e)) => ElementSpec::in_hierarchy(h, e),
            None => ElementSpec::new(*e),
        })
        .collect()
}

fn put(db: &Database, cube: &str, at: &[&str], v: f64) {
    db.write_cell(cube, &specs(at), v).unwrap();
}

fn put_s(db: &Database, cube: &str, at: &[&str], v: &str) {
    db.write_cell(cube, &specs(at), v).unwrap();
}

fn cell(db: &Database, cube: &str, at: &[&str]) -> CellValue {
    db.read_cell(cube, &specs(at)).unwrap()
}

fn num(db: &Database, cube: &str, at: &[&str]) -> f64 {
    match cell(db, cube, at) {
        CellValue::Number(n) => n,
        CellValue::String(s) => panic!("a string {s:?} at {at:?}"),
    }
}

fn sales(db: &Database, r: &str, m: &str, me: &str) -> f64 {
    num(db, "Sales", &[r, m, me])
}

fn text(db: &Database, cube: &str, at: &[&str]) -> String {
    match cell(db, cube, at) {
        CellValue::String(s) => s,
        CellValue::Number(n) => panic!("a number {n} at {at:?}"),
    }
}

/// Sets rules that must compile (rules that do not are stored inactive).
fn rules(db: &Database, cube: &str, text: &str) {
    let model = db.model();
    let errors = saltydb_core::rules::check(text, &model, model.cube(cube).unwrap());
    assert!(errors.is_empty(), "rules do not compile: {errors:?}");
    db.execute(vec![Op::SetRules { cube: cube.into(), rules: Some(text.into()) }]).unwrap();
}

#[track_caller]
fn close(actual: f64, expected: f64, what: &str) {
    let tol = 1e-9 * expected.abs().max(1.0);
    assert!((actual - expected).abs() <= tol, "{what}: {actual} is not {expected}");
}

fn try_run(db: &Database, q: &str, opts: MdxOptions) -> saltydb_core::Result<mdx::CellsetResult> {
    let model = db.model();
    let query = mdx::parse_query(q)?;
    mdx::execute(&model, &query, opts, &AllowAll)
}

#[track_caller]
fn run(db: &Database, q: &str) -> mdx::CellsetResult {
    match try_run(db, q, MdxOptions::default()) {
        Ok(r) => r,
        Err(e) => panic!("{e}: {q}"),
    }
}

fn show(v: f64) -> String {
    // Twelve significant digits: enough to tell values apart, not to
    // trip over the last bit of a sum.
    let r = format!("{:.9}", v);
    let r = r.trim_end_matches('0').trim_end_matches('.').to_string();
    if r == "-0" {
        "0".into()
    } else {
        r
    }
}

fn values(r: &mdx::CellsetResult) -> Vec<String> {
    r.cells
        .iter()
        .map(|c| match &c.value {
            _ if c.is_null => "null".to_string(),
            // (An error cell: the server shows it empty.)
            CellValue::Number(n) if !n.is_finite() => "err".to_string(),
            CellValue::Number(n) => show(*n),
            CellValue::String(s) => format!("'{s}'"),
        })
        .collect()
}

fn names(r: &mdx::CellsetResult, axis: usize) -> Vec<String> {
    r.axes[axis].tuples.iter().map(|t| t.iter().map(|m| m.name.to_string()).collect::<Vec<_>>().join("|")).collect()
}

/// The ways a query is worked out; all must agree (see `zero_suppression`).
fn ways() -> [(&'static str, MdxOptions, u64); 4] {
    let d = MdxOptions::default();
    [
        ("grid", d, u64::MAX),
        ("cell by cell", MdxOptions { cell_by_cell: true, ..d }, u64::MAX),
        ("dense", MdxOptions { dense_non_empty: true, ..d }, u64::MAX),
        ("from the cells", d, 0),
    ]
}

/// A query's columns, rows and cell values, the same by every way.
#[track_caller]
fn grid(db: &Database, q: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut seen: Option<(Vec<String>, Vec<String>, Vec<String>)> = None;
    let mut first_way = "";
    for (way, opts, sparse_from) in ways() {
        mdx::eval::SPARSE_NON_EMPTY_CELLS.store(sparse_from, Ordering::Relaxed);
        let r = match try_run(db, q, opts) {
            Ok(r) => r,
            Err(e) => {
                mdx::eval::SPARSE_NON_EMPTY_CELLS.store(u64::MAX, Ordering::Relaxed);
                panic!("{way}: {e}: {q}")
            }
        };
        let rows = if r.axes.len() > 1 { names(&r, 1) } else { Vec::new() };
        let got = (names(&r, 0), rows, values(&r));
        match &seen {
            None => {
                seen = Some(got);
                first_way = way;
            }
            Some(first) => {
                if &got != first {
                    mdx::eval::SPARSE_NON_EMPTY_CELLS.store(u64::MAX, Ordering::Relaxed);
                    panic!("'{way}' differs from '{first_way}':\n {got:?}\n {first:?}\n {q}");
                }
            }
        }
    }
    mdx::eval::SPARSE_NON_EMPTY_CELLS.store(u64::MAX, Ordering::Relaxed);
    seen.unwrap()
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

const R: &str = "[Region].[Region]";
const BS: &str = "[Region].[BySize]";
const MO: &str = "[Month].[Month]";
const ME: &str = "[Measure].[Measure]";
const REVENUE: &str = "['Revenue'] = N: ['Units'] * ['Price'];\n";

// ---------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------

/// A product rule under every kind of rollup.
#[test]
fn r01_rule_leaves_under_weighted_rollups() {
    let s = shop();
    rules(&s.db, "Sales", REVENUE);
    let db = &s.db;
    // Revenue: UK Jan 10*2 = 20, UK Feb 5*3 = 15, France Jan 4*5 = 20, Japan Mar 7*1 = 7.
    assert_eq!(sales(db, "UK", "Jan", "Revenue"), 20.0);
    assert_eq!(sales(db, "World", "Year", "Revenue"), 62.0, "20 + 15 + 20 + 7");
    assert_eq!(sales(db, "Europe", "Q1", "Revenue"), 55.0, "20 + 15 + 20");
    assert_eq!(sales(db, "Net", "Jan", "Revenue"), 0.0, "20 - 20");
    assert_eq!(sales(db, "Net", "Year", "Revenue"), 15.0, "35 - 20");
    assert_eq!(sales(db, "Half", "Year", "Revenue"), 31.5, "0.5 * 35 + 2 * 7");
    assert_eq!(sales(db, "Nought", "Year", "Revenue"), 7.0, "0 * 35 + 7");
    assert_eq!(sales(db, "Twice", "Year", "Revenue"), 90.0, "(35 + 20) + 35");
    assert_eq!(sales(db, "Diamond", "Year", "Revenue"), 95.0, "2 * 55 - 15");
    assert_eq!(sales(db, "Hollow", "Year", "Revenue"), 0.0);
    // Profit = Revenue - Cost: 62 - (8 + 20 + 7).
    assert_eq!(sales(db, "World", "Year", "Profit"), 27.0);
    assert_eq!(sales(db, "Asia", "Year", "Profit"), 0.0, "7 - 7");
    assert_eq!(sales(db, "BySize::Big", "Year", "Revenue"), 42.0, "35 + 7");
    assert_eq!(sales(db, "BySize::Small", "Year", "Revenue"), 20.0);
    assert_eq!(sales(db, "BySize::All Sizes", "Year", "Profit"), 27.0);
    // Three weighted dimensions at once: Net = UK - France, Delta = Feb -
    // Jan, Profit = Revenue - Cost.
    // UK: Jan 20 - 8 = 12, Feb 15 - 0 = 15, Delta 3. France: Jan 20 - 20 = 0, Feb 0, Delta 0.
    assert_eq!(sales(db, "UK", "Delta", "Profit"), 3.0);
    assert_eq!(sales(db, "Net", "Delta", "Profit"), 3.0);
    // (Net, Delta, Revenue) = (15 - 20) - (0 - 20) = 15; Cost = (0 - 8) - (0 - 20) = 12.
    assert_eq!(sales(db, "Net", "Delta", "Revenue"), 15.0);
    assert_eq!(sales(db, "Net", "Delta", "Cost"), 12.0);
}

/// An average price at totals, from a rule total over a stored total.
#[test]
fn r02_a_ratio_at_totals_of_a_rule() {
    let s = shop();
    rules(&s.db, "Sales", &format!("{REVENUE}['Price'] = C: ['Revenue'] \\ ['Units'];\n"));
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "Price"), 2.0, "a leaf keeps its stored price");
    close(sales(db, "World", "Year", "Price"), 62.0 / 26.0, "World Year");
    close(sales(db, "UK", "Q1", "Price"), 35.0 / 15.0, "UK Q1");
    close(sales(db, "Europe", "Jan", "Price"), 40.0 / 14.0, "Europe Jan");
    assert_eq!(sales(db, "Net", "Jan", "Price"), 0.0, "0 \\ 6");
    assert_eq!(sales(db, "Nought", "Jan", "Price"), 0.0, "0 \\ 0");
    close(sales(db, "BySize::Big", "Year", "Price"), 42.0 / 22.0, "Big Year");
}

/// A `C:` value at a total is no part of the totals above it.
#[test]
fn r03_a_total_given_by_a_rule_is_not_summed_higher_up() {
    let s = shop();
    rules(&s.db, "Sales", "['Europe', 'Units'] = C: 1000;\n");
    let db = &s.db;
    assert_eq!(sales(db, "Europe", "Jan", "Units"), 1000.0);
    assert_eq!(sales(db, "Europe", "Year", "Units"), 1000.0);
    assert_eq!(sales(db, "World", "Jan", "Units"), 14.0, "10 + 4");
    assert_eq!(sales(db, "Twice", "Jan", "Units"), 24.0, "(10 + 4) + 10");
    assert_eq!(sales(db, "Diamond", "Jan", "Units"), 22.0, "2 * 14 - 6");
    assert_eq!(sales(db, "UK", "Year", "Units"), 15.0);
}

/// CONTINUE through three statements, one of them conditional on data.
#[test]
fn r04_continue_falls_through_statements() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['Flat'] = N: IF(!Region @= 'UK', CONTINUE, 1);\n\
         ['Flat', 'Jan'] = N: IF(['Units'] > 5, 100, CONTINUE);\n\
         ['Flat'] = N: 2;\n",
    );
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "Flat"), 100.0);
    assert_eq!(sales(db, "UK", "Feb", "Flat"), 2.0);
    assert_eq!(sales(db, "France", "Jan", "Flat"), 1.0);
    // Jan 100 + 1 + 1; Feb, Mar, Apr 2 + 1 + 1 each.
    assert_eq!(sales(db, "World", "Jan", "Flat"), 102.0);
    assert_eq!(sales(db, "World", "Year", "Flat"), 114.0);
    assert_eq!(sales(db, "Europe", "Year", "Flat"), 110.0, "UK 100 + 2 + 2 + 2, France 4");
    assert_eq!(sales(db, "Net", "Year", "Flat"), 102.0, "106 - 4");
}

/// STET keeps what is stored, and the cell can be written.
#[test]
fn r05_stet_keeps_the_stored_value() {
    let s = shop();
    rules(&s.db, "Sales", "['Cost'] = N: IF(['Units'] >= 7, STET, ['Units'] * 100);\n");
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "Cost"), 8.0);
    assert_eq!(sales(db, "UK", "Feb", "Cost"), 500.0);
    assert_eq!(sales(db, "France", "Jan", "Cost"), 400.0, "the stored 20 is hidden");
    assert_eq!(sales(db, "World", "Year", "Cost"), 915.0, "8 + 500 + 400 + 7");
    put(db, "Sales", &["UK", "Jan", "Cost"], 9.0);
    assert_eq!(sales(db, "World", "Year", "Cost"), 916.0);
    assert!(db.write_cell("Sales", &specs(&["UK", "Feb", "Cost"]), 1.0).is_err(), "a rule cell");
    // Units 5 -> 7: the cell falls back to its stored value, nothing.
    put(db, "Sales", &["UK", "Feb", "Units"], 7.0);
    assert_eq!(sales(db, "UK", "Feb", "Cost"), 0.0);
    assert_eq!(sales(db, "World", "Year", "Cost"), 416.0, "9 + 0 + 400 + 7");
}

/// A rate looked up by an attribute of the region, in another cube.
#[test]
fn r06_db_by_an_attribute() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['Revenue'] = N: ['Units'] * ['Price'] * DB('Rates', ATTRS('Region', !Region, 'Currency'), 'Rate');\n",
    );
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "Revenue"), 30.0, "20 * 1.5");
    assert_eq!(sales(db, "France", "Jan", "Revenue"), 25.0, "20 * 1.25");
    assert_eq!(sales(db, "Japan", "Mar", "Revenue"), 0.0, "no rate");
    assert_eq!(sales(db, "World", "Year", "Revenue"), 77.5, "30 + 22.5 + 25");
    put(db, "Rates", &["JPY", "Rate"], 2.0);
    assert_eq!(sales(db, "World", "Year", "Revenue"), 91.5, "+ 7 * 2");
    assert_eq!(sales(db, "Half", "Year", "Revenue"), 54.25, "0.5 * 52.5 + 2 * 14");
    // The attribute changes: France now trades in pounds.
    db.execute(vec![attr("Region", "France", "Currency", AttrValue::Text("GBP".into()))]).unwrap();
    assert_eq!(sales(db, "France", "Jan", "Revenue"), 30.0, "20 * 1.5");
    assert_eq!(sales(db, "World", "Year", "Revenue"), 96.5);
}

/// A leaf rule that reads a total of its own cube.
#[test]
fn r07_a_share_of_a_total() {
    let s = shop();
    rules(&s.db, "Sales", "['Share'] = N: ['Units'] / ['World', 'Year', 'Units'];\n");
    let db = &s.db;
    close(sales(db, "UK", "Jan", "Share"), 10.0 / 26.0, "UK Jan");
    close(sales(db, "World", "Year", "Share"), 1.0, "World Year");
    close(sales(db, "Europe", "Q1", "Share"), 19.0 / 26.0, "Europe Q1");
    close(sales(db, "Net", "Jan", "Share"), 6.0 / 26.0, "Net Jan");
    put(db, "Sales", &["Japan", "Apr", "Units"], 26.0);
    close(sales(db, "UK", "Jan", "Share"), 10.0 / 52.0, "UK Jan after a write elsewhere");
    close(sales(db, "World", "Year", "Share"), 1.0, "World Year");
}

/// A leaf rule that reads a total of rule cells.
#[test]
fn r08_a_share_of_a_rule_total() {
    let s = shop();
    rules(&s.db, "Sales", &format!("{REVENUE}['Share'] = N: ['Revenue'] \\ ['World', 'Revenue'];\n"));
    let db = &s.db;
    // World Revenue: Jan 40, Feb 15, Mar 7.
    assert_eq!(sales(db, "UK", "Jan", "Share"), 0.5);
    assert_eq!(sales(db, "UK", "Feb", "Share"), 1.0);
    assert_eq!(sales(db, "World", "Year", "Share"), 3.0, "0.5 + 0.5 + 1 + 1");
    assert_eq!(sales(db, "Net", "Q1", "Share"), 1.0, "(0.5 + 1) - 0.5");
}

fn balance_rolls_forward(text: &str) {
    let s = shop();
    rules(&s.db, "Sales", text);
    let db = &s.db;
    // UK 10, 15, 15, 15; France 4, 4, 4, 4; Japan 0, 0, 7, 7.
    assert_eq!(sales(db, "UK", "Jan", "Bal"), 10.0);
    assert_eq!(sales(db, "UK", "Apr", "Bal"), 15.0);
    assert_eq!(sales(db, "World", "Apr", "Bal"), 26.0, "15 + 4 + 7");
    assert_eq!(sales(db, "World", "Year", "Bal"), 85.0, "55 + 16 + 14");
    assert_eq!(sales(db, "Net", "Q1", "Bal"), 28.0, "40 - 12");
    assert_eq!(sales(db, "Japan", "Delta", "Bal"), 0.0);
    assert_eq!(sales(db, "UK", "Delta", "Bal"), 5.0, "15 - 10");
}

/// A balance rolled forward by the index of the month: before the first
/// month there is no element (`DIMNM` of place 0 is no name), so the
/// balance there is nothing.
#[test]
fn r09a_a_balance_rolled_forward_by_index() {
    balance_rolls_forward(
        "['Bal'] = N: DB('Sales', !Region, DIMNM('Month', DIMIX('Month', !Month) - 1), 'Bal') + ['Units'];\n",
    );
}

/// The same by an attribute naming the month before.
#[test]
fn r09b_a_balance_rolled_forward_by_attribute() {
    balance_rolls_forward("['Bal'] = N: DB('Sales', !Region, ATTRS('Month', !Month, 'Prev'), 'Bal') + ['Units'];\n");
}

/// The places before the first and past the last are no element: of the
/// dimension, of an element's parents, of its children.
#[test]
fn r09c_place_zero_is_no_element() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['Tag'] = S: '<' | DIMNM('Month', 0) | '><' | DIMNM('Month', 9) | '><' | ELPAR('Region', 'UK', 0) | '><' \
           | ELCOMP('Region', 'World', 0) | '><' | ELCOMP('Region', 'World', 3) | '><' | TABDIM('Sales', 0) | '><' | DIMNM('Month', 1) | '>';\n\
         ['A'] = N: DB('Sales', !Region, DIMNM('Month', DIMIX('Month', !Month) - 1), 'Units');\n",
    );
    let db = &s.db;
    assert_eq!(text(db, "Sales", &["UK", "Jan", "Tag"]), "<><><><><><><Jan>");
    // The units of the month before: nothing in Jan.
    assert_eq!(sales(db, "UK", "Jan", "A"), 0.0);
    assert_eq!(sales(db, "UK", "Feb", "A"), 10.0);
    assert_eq!(sales(db, "World", "Q1", "A"), 19.0, "Feb 14, Mar 5");
}

/// Text rules at every level, and a number rule that reads the text.
#[test]
fn r10_text_rules_and_numbers_from_text() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['Note'] = S: IF(['Units'] > 0, !Region | '-' | ATTRS('Region', !Region, 'Currency'), '');\n\
         ['Flat'] = N: IF(DB('Sales', !Region, !Month, 'Note') @= 'UK-GBP', 1, 0);\n",
    );
    let db = &s.db;
    assert_eq!(text(db, "Sales", &["UK", "Jan", "Note"]), "UK-GBP", "the stored 'hot' is hidden");
    assert_eq!(text(db, "Sales", &["World", "Jan", "Note"]), "World-");
    assert_eq!(text(db, "Sales", &["Japan", "Jan", "Note"]), "");
    assert_eq!(text(db, "Sales", &["Nought", "Jan", "Note"]), "", "0 * 10 units");
    assert_eq!(text(db, "Sales", &["Net", "Delta", "Note"]), "", "(5 - 0) - (10 - 4) = -1 units");
    assert_eq!(sales(db, "UK", "Feb", "Flat"), 1.0);
    assert_eq!(sales(db, "World", "Year", "Flat"), 2.0, "UK Jan and UK Feb");
}

/// Element functions over the hierarchy.
#[test]
fn r11_element_functions() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['A'] = ELLEV('Region', !Region) * 100 + ELCOMPN('Region', !Region) * 10 + ELPARN('Region', !Region);\n\
         ['B'] = ELWEIGHT('Region', 'Net', 'France') + ELWEIGHT('Region', 'Half', 'UK') \
           + 10 * ELISANC('Region', 'World', !Region) + 100 * ELISPAR('Region', 'Europe', !Region) \
           + 1000 * ELISANC('Region', !Region, !Region);\n\
         ['C1'] = DIMSIZ('Region') + DIMIX('Region', 'World') / 100 + DIMIX('Month', !Month) / 10;\n\
         ['Tag'] = S: ELPAR('Region', !Region, 1) | '/' | DTYPE('Region', !Region) | '/' | TABDIM('Sales', 2) \
           | '/' | ELCOMP('Region', !Region, 2) | '/' | DTYPE('Measure', 'Note') | '/' | DIMNM('Month', 2);\n",
    );
    let db = &s.db;
    // UK: level 0, no children, parents Europe, Net, Half, Nought, Twice.
    assert_eq!(sales(db, "UK", "Jan", "A"), 5.0);
    assert_eq!(sales(db, "Europe", "Jan", "A"), 123.0, "level 1, 2 children, parents World, Twice, Diamond");
    assert_eq!(sales(db, "World", "Jan", "A"), 220.0);
    assert_eq!(sales(db, "Twice", "Jan", "A"), 220.0, "above Europe: level 2");
    assert_eq!(sales(db, "Diamond", "Year", "A"), 220.0);
    close(sales(db, "UK", "Jan", "B"), -1.0 + 0.5 + 10.0 + 100.0, "UK");
    close(sales(db, "Japan", "Jan", "B"), -1.0 + 0.5 + 10.0, "Japan");
    close(sales(db, "World", "Jan", "B"), -0.5, "World is not its own ancestor");
    close(sales(db, "UK", "Feb", "C1"), 12.0 + 0.01 + 0.2, "12 regions, World first, Feb second");
    assert_eq!(text(db, "Sales", &["UK", "Jan", "Tag"]), "Europe/N/Month//S/Feb");
    assert_eq!(text(db, "Sales", &["Europe", "Jan", "Tag"]), "World/C/Month/France/S/Feb");
}

/// And, or, not, and a text comparison.
#[test]
fn r12_logic() {
    let s = shop();
    rules(&s.db, "Sales", "['A'] = N: IF((['Units'] > 4 & ['Price'] < 3) % ~(!Month @= 'Jan'), 1, 0);\n");
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "A"), 1.0);
    assert_eq!(sales(db, "France", "Jan", "A"), 0.0);
    assert_eq!(sales(db, "Japan", "Feb", "A"), 1.0);
    assert_eq!(sales(db, "World", "Year", "A"), 10.0, "UK Jan, and 3 regions in 3 months");
    assert_eq!(sales(db, "Net", "Year", "A"), 1.0, "UK 4 - France 3");
}

/// Text functions.
#[test]
fn r13_text_functions() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['Tag'] = S: SUBST('abcdef', 2, 3) | ',' | TRIM('  x ') | ',' | UPPER('q') | ',' | STR(3.14159, 6, 2) | ',' \
           | FILL('ab', 5) | ',' | DELET('abcdef', 2, 2) | ',' | INSRT('xy', 'abc', 2) | ',' | CHAR(66) | ',' | LOWER('Qq');\n\
         ['A'] = N: NUMBR('12.5') + LONG('hello') + SCAN('lo', 'hello') + CODE('A', 1) / 1000;\n",
    );
    let db = &s.db;
    assert_eq!(text(db, "Sales", &["UK", "Jan", "Tag"]), "bcd,x,Q,  3.14,ababa,adef,axybc,B,qq");
    close(sales(db, "UK", "Jan", "A"), 12.5 + 5.0 + 4.0 + 0.065, "A");
}

/// Number functions and operator precedence.
#[test]
fn r14_number_functions() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['A'] = N: ROUNDP(2.346, 2) + INT(-2.5) + MOD(7, 3) + ABS(-4) + SIGN(-9) + MAX(2, 3) + MIN(2, 3) \
           + ROUND(2.5) + 2 ^ 3 + SQRT(16) + 10 \\ 4;\n\
         ['B'] = N: 2 + 3 * 4 - 6 / 3 + (2 + 3) * 4 - 2 ^ 2 * 3;\n",
    );
    let db = &s.db;
    // 2.35 - 3 + 1 + 4 - 1 + 3 + 2 + 3 + 8 + 4 + 2.5
    close(sales(db, "UK", "Jan", "A"), 25.85, "A");
    close(sales(db, "World", "Year", "A"), 25.85 * 12.0, "A at 3 regions x 4 months");
    assert_eq!(sales(db, "UK", "Jan", "B"), 20.0, "2 + 12 - 2 + 20 - 12");
    close(sales(db, "Half", "Q1", "B"), 20.0 * 3.0 * 2.5, "(0.5 + 2) x 3 months");
}

/// A cycle is an error cell: the read succeeds, the cell and the totals
/// over it are empty, and the other cells are untouched.
#[test]
fn r15_a_cycle_is_an_error_cell() {
    let s = shop();
    rules(&s.db, "Sales", "['A', 'UK'] = N: ['B'] + 1;\n['B', 'UK'] = N: ['A'] + 1;\n['C1'] = N: 1;\n");
    let db = &s.db;
    let a = sales(db, "UK", "Jan", "A");
    assert!(!a.is_finite(), "the cycle's cell: {a}");
    let t = sales(db, "World", "Year", "A");
    assert!(!t.is_finite(), "a total over the cycle: {t}");
    assert_eq!(sales(db, "France", "Jan", "A"), 0.0);
    assert_eq!(sales(db, "World", "Year", "C1"), 12.0);
    let (_, _, v) = grid(
        db,
        &format!("SELECT {{{ME}.[A], {ME}.[C1]}} ON 0, {{{R}.[UK], {R}.[France], {R}.[World]}} ON 1 FROM [Sales] WHERE ({MO}.[Jan])"),
    );
    assert_eq!(v, ["err", "1", "null", "1", "err", "3"]);
}

/// Areas: a set, a dimension qualifier, and the order of the names.
#[test]
fn r16_area_forms() {
    let s = shop();
    rules(&s.db, "Sales", "['Flat', {'UK', 'France'}, Month:'Jan'] = N: 5;\n['Region':'Japan', 'Flat'] = N: 7;\n");
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "Flat"), 5.0);
    assert_eq!(sales(db, "UK", "Feb", "Flat"), 0.0);
    assert_eq!(sales(db, "Japan", "Apr", "Flat"), 7.0);
    assert_eq!(sales(db, "World", "Year", "Flat"), 38.0, "5 + 5 + 4 * 7");
    assert_eq!(sales(db, "Half", "Jan", "Flat"), 16.5, "0.5 * 5 + 2 * 7");
}

/// Names ignore case and spaces: of elements, cubes and dimensions.
#[test]
fn r17_names_ignore_case_and_spaces() {
    let s = shop();
    rules(&s.db, "Sales", "['FLAT'] = N: [' uni ts'] * DB('sa les', 'u k', !month, 'PRICE');\n");
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "Flat"), 20.0);
    assert_eq!(sales(db, "France", "Jan", "Flat"), 8.0, "4 * the UK's 2");
    assert_eq!(sales(db, "World", "Year", "Flat"), 43.0, "20 + 8 + 15 + 0");
}

/// An alias names an element: in an area, in a reference, in DB.
#[test]
fn r18_aliases_name_elements() {
    let s = shop();
    rules(&s.db, "Sales", "['Flat', 'GB'] = N: 9 + DB('Sales', 'FR', !Month, 'Units') + ['JP', 'Mar', 'Units'];\n");
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "Flat"), 20.0, "9 + 4 + 7");
    assert_eq!(sales(db, "UK", "Feb", "Flat"), 16.0, "9 + 0 + 7");
    assert_eq!(sales(db, "France", "Jan", "Flat"), 0.0);
    assert_eq!(sales(db, "World", "Year", "Flat"), 68.0, "20 + 16 + 16 + 16");
}

/// Rules and the second hierarchy of a dimension.
#[test]
fn r19_rules_and_a_second_hierarchy() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['BySize:Small', 'Flat'] = C: 77;\n['A'] = N: DB('Sales', 'BySize:Big', !Month, 'Units');\n",
    );
    let db = &s.db;
    assert_eq!(sales(db, "BySize::Small", "Jan", "Flat"), 77.0);
    assert_eq!(sales(db, "BySize::All Sizes", "Jan", "Flat"), 0.0);
    assert_eq!(sales(db, "France", "Jan", "Flat"), 0.0);
    assert_eq!(sales(db, "UK", "Jan", "A"), 10.0, "Big in Jan: 10 + 0");
    assert_eq!(sales(db, "World", "Jan", "A"), 30.0);
    assert_eq!(sales(db, "World", "Year", "A"), 66.0, "3 * (10 + 5 + 7)");
    assert_eq!(sales(db, "BySize::Big", "Year", "A"), 44.0, "2 * 22");
}

/// A leaf rule reads a total that a `C:` rule gives, which reads a rule
/// total.
#[test]
fn r20_a_leaf_rule_reads_a_total_given_by_a_rule() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        &format!(
            "{REVENUE}['Price'] = C: ['Revenue'] \\ ['Units'];\n['A'] = N: ['World', 'Year', 'Price'] * ['Units'];\n"
        ),
    );
    let db = &s.db;
    close(sales(db, "UK", "Jan", "A"), 62.0 / 26.0 * 10.0, "UK Jan");
    close(sales(db, "World", "Year", "A"), 62.0, "the average price times every unit");
    close(sales(db, "Net", "Jan", "A"), 62.0 / 26.0 * 6.0, "Net Jan");
}

/// Two cubes whose rules read each other (at other cells: no cycle).
#[test]
fn r21_rules_of_two_cubes_read_each_other() {
    let s = shop();
    rules(&s.db, "Rates", "['Rate'] = N: DB('Sales', 'World', 'Year', 'Units') / 13;\n");
    rules(&s.db, "Sales", "['Revenue'] = N: ['Units'] * DB('Rates', ATTRS('Region', !Region, 'Currency'), 'Rate');\n");
    let db = &s.db;
    assert_eq!(num(db, "Rates", &["JPY", "Rate"]), 2.0, "26 / 13; the stored rates are hidden");
    assert_eq!(num(db, "Rates", &["All Cur", "Rate"]), 6.0);
    assert_eq!(sales(db, "UK", "Jan", "Revenue"), 20.0);
    assert_eq!(sales(db, "World", "Year", "Revenue"), 52.0);
    put(db, "Sales", &["UK", "Apr", "Units"], 13.0);
    assert_eq!(num(db, "Rates", &["JPY", "Rate"]), 3.0, "39 / 13");
    assert_eq!(sales(db, "World", "Year", "Revenue"), 117.0, "39 * 3");
    assert_eq!(sales(db, "Net", "Year", "Revenue"), 72.0, "(28 - 4) * 3");
}

/// `C:` holds a cell consolidated in any dimension; a level test in an
/// unqualified statement.
#[test]
fn r22_rules_by_level() {
    let s = shop();
    rules(&s.db, "Sales", "['Flat'] = C: 1;\n['A'] = IF(ELLEV('Region', !Region) = 0, ['Units'], -1);\n");
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Q1", "Flat"), 1.0);
    assert_eq!(sales(db, "World", "Jan", "Flat"), 1.0);
    assert_eq!(sales(db, "UK", "Jan", "Flat"), 0.0);
    assert_eq!(sales(db, "UK", "Q1", "A"), 15.0, "the rule at (UK, Q1) reads Units there");
    assert_eq!(sales(db, "World", "Jan", "A"), -1.0);
    assert_eq!(sales(db, "Hollow", "Jan", "A"), -1.0, "a consolidated element, whatever its level");
}

/// ConsolidateChildren sums the children as their own rules give them.
#[test]
fn r23_consolidate_children() {
    let s = shop();
    rules(&s.db, "Sales", "['Flat'] = N: 1; C: ConsolidateChildren('Region') + 100;\n");
    let db = &s.db;
    assert_eq!(sales(db, "Europe", "Jan", "Flat"), 102.0, "1 + 1 + 100");
    assert_eq!(sales(db, "World", "Jan", "Flat"), 303.0, "102 + 101 + 100");
    assert_eq!(sales(db, "Twice", "Jan", "Flat"), 203.0, "102 + 1 + 100");
    assert_eq!(sales(db, "Net", "Jan", "Flat"), 100.0, "1 - 1 + 100");
    assert_eq!(sales(db, "Half", "Jan", "Flat"), 102.5, "0.5 + 2 + 100");
    assert_eq!(sales(db, "Diamond", "Jan", "Flat"), 204.0, "2 * 102 - 100 + 100");
}

/// Statistics over the leaves of a total.
#[test]
fn r24_consolidated_statistics() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['A'] = C: ConsolidatedMax(0, '', !Region, !Month, 'Units') * 1000 + ConsolidatedMin(2, '', !Region, !Month, 'Units') * 100 \
           + ConsolidatedCount(2, '', !Region, !Month, 'Units') * 10 + ConsolidatedAvg(2, '', !Region, !Month, 'Units');\n",
    );
    let db = &s.db;
    // Units 10, 5, 4, 7: max 10, min 4, count 4, average 6.5.
    assert_eq!(sales(db, "World", "Year", "A"), 10446.5);
    assert_eq!(sales(db, "Europe", "Jan", "A"), 10427.0, "10, 4: max 10, min 4, count 2, average 7");
}

/// A rule over stored values, taken away again.
#[test]
fn r25_rules_set_and_removed() {
    let s = shop();
    let db = &s.db;
    assert_eq!(sales(db, "World", "Year", "Units"), 26.0);
    rules(db, "Sales", "['Units'] = N: 1;\n");
    assert_eq!(sales(db, "UK", "Jan", "Units"), 1.0);
    assert_eq!(sales(db, "World", "Year", "Units"), 12.0);
    assert_eq!(sales(db, "Twice", "Q1", "Units"), 9.0, "(2 + 1) regions x 3 months");
    db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: None }]).unwrap();
    assert_eq!(sales(db, "UK", "Jan", "Units"), 10.0);
    assert_eq!(sales(db, "World", "Year", "Units"), 26.0);
    rules(db, "Sales", "['Units'] = N: ['Price'] + 1;\n");
    assert_eq!(sales(db, "World", "Year", "Units"), 23.0, "11 prices + 12 leaves");
}

/// An area naming a total: an `N:` statement gives nothing there and
/// nothing beneath; an unqualified one gives the total only.
#[test]
fn r26_an_area_at_a_total() {
    let s = shop();
    rules(&s.db, "Sales", "['Europe', 'Flat'] = N: 5;\n['Europe', 'A'] = 5;\n");
    let db = &s.db;
    assert_eq!(sales(db, "Europe", "Jan", "Flat"), 0.0);
    assert_eq!(sales(db, "UK", "Jan", "Flat"), 0.0);
    assert_eq!(sales(db, "Europe", "Jan", "A"), 5.0);
    assert_eq!(sales(db, "Europe", "Year", "A"), 5.0);
    assert_eq!(sales(db, "World", "Jan", "A"), 0.0);
    assert_eq!(sales(db, "UK", "Jan", "A"), 0.0);
    assert_eq!(sales(db, "Twice", "Jan", "A"), 0.0, "a sum of leaves");
}

/// Separate statements for leaves and totals.
#[test]
fn r27_separate_statements_for_leaves_and_totals() {
    let text = "['Flat'] = N: 1;\n['Flat'] = C: 50;\n";
    let s = shop();
    rules(&s.db, "Sales", text);
    assert_eq!(sales(&s.db, "UK", "Jan", "Flat"), 1.0);
    assert_eq!(sales(&s.db, "World", "Jan", "Flat"), 50.0);
    assert_eq!(sales(&s.db, "UK", "Year", "Flat"), 50.0);
}

/// A text rule for totals only, the leaves keeping what is stored.
#[test]
fn r28_a_text_rule_for_totals() {
    let s = shop();
    rules(&s.db, "Sales", "['Note'] = S: IF(ELLEV('Region', !Region) > 0, 'tot', CONTINUE);\n");
    let db = &s.db;
    assert_eq!(text(db, "Sales", &["UK", "Jan", "Note"]), "hot");
    assert_eq!(text(db, "Sales", &["World", "Jan", "Note"]), "tot");
    assert_eq!(text(db, "Sales", &["UK", "Feb", "Note"]), "");
    assert_eq!(text(db, "Sales", &["UK", "Q1", "Note"]), "", "a leaf region: nothing stored at the quarter");
}

/// Text read from another cube.
#[test]
fn r29_text_from_another_cube() {
    let s = shop();
    put_s(&s.db, "Rates", &["GBP", "Label"], "pound");
    rules(&s.db, "Sales", "['Note'] = S: DB('Rates', ATTRS('Region', !Region, 'Currency'), 'Label');\n");
    let db = &s.db;
    assert_eq!(text(db, "Sales", &["UK", "Feb", "Note"]), "pound");
    assert_eq!(text(db, "Sales", &["France", "Feb", "Note"]), "");
    put_s(db, "Rates", &["EUR", "Label"], "euro");
    assert_eq!(text(db, "Sales", &["France", "Year", "Note"]), "euro");
}

/// Text looked up at an element that is not there (a total has no
/// currency) is no text: the cell is empty, and its row is left out.
#[test]
fn r29b_text_looked_up_at_no_element_is_empty() {
    let s = shop();
    put_s(&s.db, "Rates", &["GBP", "Label"], "pound");
    rules(&s.db, "Sales", "['Note'] = S: DB('Rates', ATTRS('Region', !Region, 'Currency'), 'Label');\n");
    let db = &s.db;
    assert_eq!(text(db, "Sales", &["World", "Feb", "Note"]), "");
    let (_, rows, v) = grid(
        db,
        &q("SELECT {@F.[Note]} ON 0, NON EMPTY {@R.[UK], @R.[France], @R.[World]} ON 1 FROM [Sales] WHERE (@M.[Feb])"),
    );
    assert_eq!(rows, ["UK"]);
    assert_eq!(v, ["'pound'"]);
}

/// A value exactly where nothing is stored.
#[test]
fn r30_a_value_where_nothing_is_stored() {
    let s = shop();
    rules(&s.db, "Sales", "['Flat'] = N: IF(['Units'] = 0, 5, 0);\n");
    let db = &s.db;
    assert_eq!(sales(db, "World", "Year", "Flat"), 40.0, "8 of the 12 leaves have no units");
    assert_eq!(sales(db, "Europe", "Jan", "Flat"), 0.0);
    assert_eq!(sales(db, "Asia", "Jan", "Flat"), 5.0);
    assert_eq!(sales(db, "Net", "Feb", "Flat"), -5.0, "0 - 5");
    put(db, "Sales", &["France", "Feb", "Units"], 1.0);
    assert_eq!(sales(db, "World", "Year", "Flat"), 35.0);
    assert_eq!(sales(db, "Net", "Feb", "Flat"), 0.0);
}

/// The month before, by an attribute.
#[test]
fn r31_the_month_before() {
    let s = shop();
    rules(&s.db, "Sales", "['A'] = N: DB('Sales', !Region, ATTRS('Month', !Month, 'Prev'), 'Units');\n");
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Feb", "A"), 10.0);
    assert_eq!(sales(db, "Japan", "Apr", "A"), 7.0);
    assert_eq!(sales(db, "World", "Q1", "A"), 19.0, "Feb 14, Mar 5");
    assert_eq!(sales(db, "World", "Year", "A"), 26.0);
    assert_eq!(sales(db, "World", "Delta", "A"), 14.0, "Feb 14 - Jan 0");
}

/// Rule cells that read rule cells, one of them dense.
#[test]
fn r32_rule_cells_reading_rule_cells() {
    let s = shop();
    rules(&s.db, "Sales", "['A'] = N: ['Units'] * 2;\n['B'] = N: ['A'] + 1;\n['C1'] = N: IF(['B'] > 1, ['B'], 0);\n");
    let db = &s.db;
    assert_eq!(sales(db, "World", "Year", "B"), 64.0, "2 * 26 + 12");
    assert_eq!(sales(db, "World", "Year", "C1"), 56.0, "21 + 11 + 9 + 15");
    assert_eq!(sales(db, "Net", "Jan", "C1"), 12.0, "21 - 9");
    assert_eq!(sales(db, "Nought", "Year", "B"), 18.0, "Japan: 14 + 4");
}

/// The two divisions: `\` gives 0 over zero, `/` an error cell.
#[test]
fn r33_division_by_zero() {
    let s = shop();
    rules(&s.db, "Sales", "['A'] = N: ['Units'] \\ ['Price'];\n['B'] = N: ['Units'] / ['Cost'];\n");
    let db = &s.db;
    close(sales(db, "World", "Year", "A"), 5.0 + 5.0 / 3.0 + 0.8 + 7.0, "A");
    assert_eq!(sales(db, "UK", "Jan", "B"), 1.25);
    let b = sales(db, "UK", "Feb", "B");
    assert!(!b.is_finite(), "5 / 0 is an error cell: {b}");
    let t = sales(db, "World", "Year", "B");
    assert!(!t.is_finite(), "a total over an error cell: {t}");
    assert_eq!(sales(db, "Asia", "Year", "B"), 1.0, "7 / 7; no error cell under Asia");
}

// ---------------------------------------------------------------------
// Consolidation
// ---------------------------------------------------------------------

/// Weights, several parents, a second hierarchy: stored cells, read one
/// by one and as a grid.
#[test]
fn c01_weighted_rollups_of_stored_cells() {
    let s = shop();
    let db = &s.db;
    // Units in Jan: UK 10, France 4; Mar: Japan 7.
    let want = [
        ("World", 14.0, 7.0),
        ("Net", 6.0, 0.0),
        ("Half", 5.0, 14.0),
        ("Nought", 0.0, 7.0),
        ("Hollow", 0.0, 0.0),
        ("Twice", 24.0, 0.0),
        ("Diamond", 22.0, 0.0),
    ];
    for (r, jan, mar) in want {
        assert_eq!(sales(db, r, "Jan", "Units"), jan, "{r} Jan");
        assert_eq!(sales(db, r, "Mar", "Units"), mar, "{r} Mar");
    }
    let (_, rows, v) = grid(
        db,
        &format!(
            "SELECT {{{MO}.[Jan], {MO}.[Mar]}} ON 0, \
             {{{R}.[World], {R}.[Net], {R}.[Half], {R}.[Nought], {R}.[Hollow], {R}.[Twice], {R}.[Diamond]}} ON 1 \
             FROM [Sales] WHERE ({ME}.[Units])"
        ),
    );
    assert_eq!(rows.len(), 7);
    assert_eq!(v, ["14", "7", "6", "null", "5", "14", "null", "7", "null", "null", "24", "null", "22", "null"]);
    let (_, _, v) = grid(
        db,
        &format!(
            "SELECT {{{BS}.[Big], {BS}.[Small], {BS}.[All Sizes]}} ON 0 FROM [Sales] WHERE ({MO}.[Year], {ME}.[Units])"
        ),
    );
    assert_eq!(v, ["22", "4", "26"]);
}

/// A chain of 300 totals, each the negative of the one beneath plus a
/// leaf of its own; with and without a rule on the leaves.
#[test]
fn c02_a_deep_chain_of_negative_weights() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Deep", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let depth = 300usize;
    let mut ops = vec![Op::CreateDimension { name: "Chain".into() }, Op::CreateDimension { name: "Fig".into() }];
    ops.push(add("Chain", "", "s0", N));
    for k in 1..=depth {
        ops.push(add("Chain", "", &format!("p{k}"), C));
        ops.push(add("Chain", "", &format!("s{k}"), N));
        let below = if k == 1 { "s0".to_string() } else { format!("p{}", k - 1) };
        ops.push(edge("Chain", "", &format!("p{k}"), &below, -1.0));
        ops.push(edge("Chain", "", &format!("p{k}"), &format!("s{k}"), 1.0));
    }
    ops.push(add("Fig", "", "v", N));
    ops.push(add("Fig", "", "w", N));
    ops.push(Op::CreateCube { name: "Deep".into(), dimensions: vec!["Chain".into(), "Fig".into()] });
    db.execute(ops).unwrap();
    for k in 0..=depth {
        put(&db, "Deep", &[&format!("s{k}"), "v"], (k + 1) as f64);
    }
    rules(&db, "Deep", "['w'] = N: ['v'] * 2 + 1;\n");
    // p(k) = s(k) - p(k - 1), with p(0) = s(0).
    let (mut v, mut w) = (1.0f64, 3.0f64);
    for k in 1..=depth {
        v = (k + 1) as f64 - v;
        w = (2 * (k + 1) + 1) as f64 - w;
        if k == 1 || k == 2 || k == 157 || k == depth {
            assert_eq!(num(&db, "Deep", &[&format!("p{k}"), "v"]), v, "p{k} v");
            assert_eq!(num(&db, "Deep", &[&format!("p{k}"), "w"]), w, "p{k} w");
        }
    }
    let r = run(&db, "SELECT {[Fig].[Fig].[v], [Fig].[Fig].[w]} ON 0, {[Chain].[Chain].[p300], [Chain].[Chain].[p299]} ON 1 FROM [Deep]");
    // p300 = 151 (v), 303 - ... ; worked out by the loop above for 300, and for 299 here.
    let (mut v9, mut w9) = (1.0f64, 3.0f64);
    for k in 1..depth {
        v9 = (k + 1) as f64 - v9;
        w9 = (2 * (k + 1) + 1) as f64 - w9;
    }
    assert_eq!(values(&r), [show(v), show(w), show(v9), show(w9)]);
    let r =
        run(&db, "SELECT {[Fig].[Fig].[v]} ON 0, {Descendants([Chain].[Chain].[p300], 300, LEAVES)} ON 1 FROM [Deep]");
    assert_eq!(r.axes[1].tuples.len(), 301, "every leaf is under the top");
}

/// Elements and edges come and go between reads, with a rule in force.
#[test]
fn c03_structure_changes_between_reads() {
    let s = shop();
    rules(&s.db, "Sales", REVENUE);
    let db = &s.db;
    assert_eq!(sales(db, "World", "Jan", "Units"), 14.0);
    assert_eq!(sales(db, "World", "Jan", "Revenue"), 40.0);
    db.execute(vec![add("Region", "", "Spain", N), edge("Region", "", "Europe", "Spain", 1.0)]).unwrap();
    put(db, "Sales", &["Spain", "Jan", "Units"], 3.0);
    put(db, "Sales", &["Spain", "Jan", "Price"], 2.0);
    assert_eq!(sales(db, "World", "Jan", "Units"), 17.0);
    assert_eq!(sales(db, "World", "Jan", "Revenue"), 46.0);
    assert_eq!(sales(db, "Twice", "Jan", "Revenue"), 66.0, "46 + 20");
    db.execute(vec![Op::UpdateEdge {
        dimension: "Region".into(),
        hierarchy: String::new(),
        parent: "Europe".into(),
        child: "Spain".into(),
        weight: -1.0,
    }])
    .unwrap();
    assert_eq!(sales(db, "World", "Jan", "Units"), 11.0);
    assert_eq!(sales(db, "World", "Jan", "Revenue"), 34.0);
    assert_eq!(sales(db, "Diamond", "Jan", "Revenue"), 68.0, "2 * 34 - 0");
    db.execute(vec![Op::DeleteEdge {
        dimension: "Region".into(),
        hierarchy: String::new(),
        parent: "Europe".into(),
        child: "Spain".into(),
    }])
    .unwrap();
    assert_eq!(sales(db, "World", "Jan", "Revenue"), 40.0);
    assert_eq!(sales(db, "Spain", "Jan", "Revenue"), 6.0, "the element and its cells are still there");
    db.execute(vec![edge("Region", "", "Asia", "Spain", 2.0)]).unwrap();
    assert_eq!(sales(db, "World", "Jan", "Revenue"), 52.0);
    assert_eq!(sales(db, "Asia", "Year", "Units"), 13.0, "7 + 2 * 3");
    db.execute(vec![Op::DeleteElement { dimension: "Region".into(), hierarchy: String::new(), name: "Spain".into() }])
        .unwrap();
    assert_eq!(sales(db, "World", "Jan", "Revenue"), 40.0);
    assert_eq!(sales(db, "Asia", "Year", "Units"), 7.0);
    // Put back, it is the leaf it was: it stayed in `Leaves`.
    db.execute(vec![add("Region", "", "Spain", N), edge("Region", "", "Europe", "Spain", 1.0)]).unwrap();
    assert_eq!(sales(db, "Spain", "Jan", "Units"), 3.0);
    assert_eq!(sales(db, "World", "Jan", "Revenue"), 46.0);
    // Deleted from there and made again: a new element, without the old cells.
    db.execute(vec![Op::DeleteElement {
        dimension: "Region".into(),
        hierarchy: "Leaves".into(),
        name: "Spain".into(),
    }])
    .unwrap();
    assert_eq!(sales(db, "World", "Jan", "Revenue"), 40.0);
    db.execute(vec![add("Region", "", "Spain", N), edge("Region", "", "Europe", "Spain", 1.0)]).unwrap();
    assert_eq!(sales(db, "Spain", "Jan", "Units"), 0.0);
    assert_eq!(sales(db, "World", "Jan", "Revenue"), 40.0);
    assert_eq!(sales(db, "World", "Year", "Revenue"), 62.0);
}

/// A total in the middle of the hierarchy is deleted.
#[test]
fn c04_a_total_in_the_middle_is_deleted() {
    let s = shop();
    rules(&s.db, "Sales", REVENUE);
    let db = &s.db;
    assert_eq!(sales(db, "Diamond", "Jan", "Units"), 22.0);
    db.execute(vec![Op::DeleteElement { dimension: "Region".into(), hierarchy: String::new(), name: "Europe".into() }])
        .unwrap();
    assert_eq!(sales(db, "World", "Jan", "Units"), 0.0);
    assert_eq!(sales(db, "World", "Year", "Revenue"), 7.0);
    assert_eq!(sales(db, "Twice", "Jan", "Units"), 10.0, "the UK alone");
    assert_eq!(sales(db, "Diamond", "Jan", "Units"), -6.0, "-(10 - 4)");
    assert_eq!(sales(db, "Diamond", "Year", "Revenue"), -15.0);
    assert_eq!(sales(db, "UK", "Jan", "Units"), 10.0);
    let r = run(db, &format!("SELECT {{{R}.[Twice].Children}} ON 0 FROM [Sales] WHERE ({MO}.[Jan], {ME}.[Units])"));
    assert_eq!(names(&r, 0), ["UK"]);
}

/// A weight changes after the total was read.
#[test]
fn c05_a_weight_changes() {
    let s = shop();
    rules(&s.db, "Sales", REVENUE);
    let db = &s.db;
    assert_eq!(sales(db, "Net", "Jan", "Units"), 6.0);
    assert_eq!(sales(db, "Diamond", "Jan", "Revenue"), 80.0, "2 * 40 - 0");
    db.execute(vec![Op::UpdateEdge {
        dimension: "Region".into(),
        hierarchy: String::new(),
        parent: "Net".into(),
        child: "France".into(),
        weight: -2.0,
    }])
    .unwrap();
    assert_eq!(sales(db, "Net", "Jan", "Units"), 2.0, "10 - 8");
    assert_eq!(sales(db, "Net", "Jan", "Revenue"), -20.0, "20 - 40");
    assert_eq!(sales(db, "Diamond", "Jan", "Revenue"), 100.0, "80 + 20");
    db.execute(vec![Op::UpdateEdge {
        dimension: "Month".into(),
        hierarchy: String::new(),
        parent: "Year".into(),
        child: "Q1".into(),
        weight: 0.0,
    }])
    .unwrap();
    assert_eq!(sales(db, "World", "Year", "Revenue"), 0.0);
    assert_eq!(sales(db, "World", "Q1", "Revenue"), 62.0);
}

/// A total over 400 leaves (evaluated by kernels) against the same
/// arithmetic done here, for rule shapes of every kind.
#[test]
fn c06_large_totals_equal_the_arithmetic() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Big", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let n = 400usize;
    let mut ops = vec![
        Op::CreateDimension { name: "Item".into() },
        Op::CreateDimension { name: "Fig".into() },
        Op::CreateDimension { name: "F".into() },
    ];
    ops.push(add("Item", "", "Total", C));
    ops.push(add("Item", "", "Odd Less Even", C));
    ops.push(Op::AddAttribute { dimension: "Item".into(), name: "W".into(), kind: AttributeKind::Numeric });
    for i in 0..n {
        let name = format!("i{i}");
        ops.push(add("Item", "", &name, N));
        ops.push(edge("Item", "", "Total", &name, 1.0));
        ops.push(edge("Item", "", "Odd Less Even", &name, if i % 2 == 0 { -1.0 } else { 1.0 }));
        ops.push(attr("Item", &name, "W", AttrValue::Number((i % 3) as f64)));
    }
    for m in ["Units", "Price", "R1", "R2", "R3", "R4", "R5", "R6", "R7", "R8", "R9"] {
        ops.push(add("Fig", "", m, N));
    }
    ops.push(add("F", "", "f", N));
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["Item".into(), "Fig".into()] });
    ops.push(Op::CreateCube { name: "Aux".into(), dimensions: vec!["Item".into(), "F".into()] });
    db.execute(ops).unwrap();
    let units = |i: usize| (i % 7) as f64;
    let price = |i: usize| if !i.is_multiple_of(3) { (i % 5 + 1) as f64 } else { 0.0 };
    let kept = |i: usize| if i.is_multiple_of(10) { 500.0 } else { 0.0 };
    let aux = |i: usize| if i.is_multiple_of(8) { 0.5 } else { 0.0 };
    for i in 0..n {
        let name = format!("i{i}");
        if units(i) != 0.0 {
            put(&db, "Big", &[&name, "Units"], units(i));
        }
        if price(i) != 0.0 {
            put(&db, "Big", &[&name, "Price"], price(i));
        }
        if kept(i) != 0.0 {
            put(&db, "Big", &[&name, "R2"], kept(i));
        }
        if aux(i) != 0.0 {
            put(&db, "Aux", &[&name, "f"], aux(i));
        }
    }
    rules(
        &db,
        "Big",
        "['R1'] = N: ['Units'] * ['Price'];\n\
         ['R2'] = N: IF(['Units'] > 3, STET, ['Units']);\n\
         ['R3'] = N: IF(['Price'] = 0, CONTINUE, ['Price']);\n\
         ['R3'] = N: 7;\n\
         ['R4'] = N: IF(!Item @= 'i5' % ATTRN('Item', !Item, 'W') > 1, ['Units'] + 1, 0);\n\
         ['R5'] = N: DB('Aux', !Item, 'f') * ['Units'] + ['R1'];\n\
         ['R6'] = N: MAX(['Units'], ['Price']) - MIN(['Units'], ['Price']);\n\
         ['R7'] = N: ['Total', 'Units'] \\ 100 + ['Units'];\n\
         ['R8'] = N: IF(['Units'] > 0 & ['Price'] > 0, ['R1'] \\ ['Units'], -1);\n\
         ['R9'] = N: IF(DB('Big', !Item, 'R3') = 7, ['R2'], ['R6'] * -1);\n",
    );
    let total_units: f64 = (0..n).map(units).sum();
    let r1 = |i: usize| units(i) * price(i);
    let r2 = |i: usize| if units(i) > 3.0 { kept(i) } else { units(i) };
    let r3 = |i: usize| if price(i) == 0.0 { 7.0 } else { price(i) };
    let r4 = |i: usize| if i == 5 || (i % 3) as f64 > 1.0 { units(i) + 1.0 } else { 0.0 };
    let r5 = |i: usize| aux(i) * units(i) + r1(i);
    let r6 = |i: usize| units(i).max(price(i)) - units(i).min(price(i));
    let r7 = |i: usize| total_units / 100.0 + units(i);
    let r8 = |i: usize| if units(i) > 0.0 && price(i) > 0.0 { r1(i) / units(i) } else { -1.0 };
    let r9 = |i: usize| if r3(i) == 7.0 { r2(i) } else { -r6(i) };
    let shapes: [(&str, &dyn Fn(usize) -> f64); 9] = [
        ("R1", &r1),
        ("R2", &r2),
        ("R3", &r3),
        ("R4", &r4),
        ("R5", &r5),
        ("R6", &r6),
        ("R7", &r7),
        ("R8", &r8),
        ("R9", &r9),
    ];
    let mut wrong = Vec::new();
    for (m, f) in shapes {
        let total: f64 = (0..n).map(f).sum();
        let net: f64 = (0..n).map(|i| if i % 2 == 0 { -f(i) } else { f(i) }).sum();
        for (e, want) in [("Total", total), ("Odd Less Even", net)] {
            let got = num(&db, "Big", &[e, m]);
            if (got - want).abs() > 1e-6 {
                wrong.push(format!("{e} {m}: {got}, not {want}"));
            }
        }
        for i in [0usize, 5, 8, 30, 77, 399] {
            let got = num(&db, "Big", &[&format!("i{i}"), m]);
            if (got - f(i)).abs() > 1e-9 {
                wrong.push(format!("i{i} {m}: {got}, not {}", f(i)));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // The same totals as a grid.
    let r = run(
        &db,
        "SELECT {[Fig].[Fig].[R1], [Fig].[Fig].[R4], [Fig].[Fig].[R9]} ON 0, {[Item].[Item].[Total]} ON 1 FROM [Big]",
    );
    let want: Vec<String> =
        [&r1 as &dyn Fn(usize) -> f64, &r4, &r9].iter().map(|f| show((0..n).map(f).sum())).collect();
    assert_eq!(values(&r), want);
}

/// A total without children and the statements for it.
#[test]
fn c07_a_total_without_children() {
    let s = shop();
    rules(&s.db, "Sales", "['Flat'] = N: 1;\n['A'] = 1;\n['Tag'] = S: 'x';\n");
    let db = &s.db;
    assert_eq!(sales(db, "Hollow", "Jan", "Flat"), 0.0);
    assert_eq!(sales(db, "Hollow", "Year", "Flat"), 0.0);
    assert_eq!(sales(db, "Hollow", "Jan", "A"), 1.0);
    assert_eq!(text(db, "Sales", &["Hollow", "Jan", "Tag"]), "x");
    // It gets a child: then it is a total like any other.
    db.execute(vec![edge("Region", "", "Hollow", "Japan", 3.0)]).unwrap();
    assert_eq!(sales(db, "Hollow", "Year", "Flat"), 12.0, "3 * 4 months");
    assert_eq!(sales(db, "Hollow", "Mar", "Units"), 21.0);
}

// ---------------------------------------------------------------------
// Zero suppression
// ---------------------------------------------------------------------

/// Query text with the hierarchies written short: `@R` Region, `@B` its
/// second hierarchy, `@M` Month, `@F` Measure; `@ALL` every region in
/// index order, `@LEAVES` the three leaf regions.
fn q(text: &str) -> String {
    text.replace("@ALL", concat!("{", name_prefix!(), "SubsetAll([Region].[Region])}"))
        .replace("@LEAVES", "{[Region].[Region].[UK], [Region].[Region].[France], [Region].[Region].[Japan]}")
        .replace("@R", R)
        .replace("@B", BS)
        .replace("@M", MO)
        .replace("@F", ME)
}

/// Rule values under weighted rollups: a difference that cancels and a
/// weight of zero leave their rows out.
#[test]
fn z01_rule_values_under_rollups() {
    let s = shop();
    rules(&s.db, "Sales", REVENUE);
    let (_, rows, v) = grid(&s.db, &q("SELECT {@F.[Revenue]} ON 0, NON EMPTY @ALL ON 1 FROM [Sales] WHERE (@M.[Jan])"));
    // Revenue in Jan: UK 20, France 20. Net 20 - 20, Nought 0 * 20.
    assert_eq!(rows, ["World", "Europe", "UK", "France", "Half", "Twice", "Diamond"]);
    assert_eq!(v, ["40", "40", "20", "20", "10", "60", "80"]);
}

/// A rule value less a stored one, cancelling in a total of measures.
#[test]
fn z02_a_rule_value_cancels_a_stored_one() {
    let s = shop();
    rules(&s.db, "Sales", REVENUE);
    let db = &s.db;
    // Profit in Jan: UK 20 - 8 = 12, France 20 - 20 = 0.
    let (_, rows, v) = grid(db, &q("SELECT {@F.[Profit]} ON 0, NON EMPTY @ALL ON 1 FROM [Sales] WHERE (@M.[Jan])"));
    assert_eq!(rows, ["World", "Europe", "UK", "Net", "Half", "Twice", "Diamond"]);
    assert_eq!(v, ["12", "12", "12", "12", "6", "24", "12"]);
    // In Mar: Japan 7 - 7.
    let (_, rows, v) = grid(db, &q("SELECT {@F.[Profit]} ON 0, NON EMPTY @ALL ON 1 FROM [Sales] WHERE (@M.[Mar])"));
    assert_eq!(rows, Vec::<String>::new());
    assert!(v.is_empty());
    let (cols, rows, v) = grid(
        db,
        &q("SELECT NON EMPTY {@F.[Revenue], @F.[Cost], @F.[Profit]} ON 0, NON EMPTY @ALL ON 1 FROM [Sales] WHERE (@M.[Mar])"),
    );
    assert_eq!(cols, ["Revenue", "Cost"]);
    assert_eq!(rows, ["World", "Asia", "Japan", "Half", "Nought"]);
    assert_eq!(v, ["7", "7", "7", "7", "7", "7", "14", "14", "7", "7"]);
    // Over the year: UK 35 - 8, France 0, Japan 0.
    let (_, rows, v) = grid(db, &q("SELECT {@F.[Profit]} ON 0, NON EMPTY @ALL ON 1 FROM [Sales] WHERE (@M.[Year])"));
    assert_eq!(rows, ["World", "Europe", "UK", "Net", "Half", "Twice", "Diamond"]);
    assert_eq!(v, ["27", "27", "27", "27", "13.5", "54", "27"]);
}

/// A rule gives a value from another cube where this cube stores nothing.
#[test]
fn z03_a_value_from_another_cube_where_nothing_is_stored() {
    let s = shop();
    rules(&s.db, "Sales", "['Flat'] = N: DB('Rates', ATTRS('Region', !Region, 'Currency'), 'Rate');\n");
    let (_, rows, v) =
        grid(&s.db, &q("SELECT {@F.[Flat]} ON 0, NON EMPTY @ALL * {@M.[Jan], @M.[Apr]} ON 1 FROM [Sales]"));
    // UK 1.5, France 1.25, Japan nothing, every month.
    let regions = [
        ("World", "2.75"),
        ("Europe", "2.75"),
        ("UK", "1.5"),
        ("France", "1.25"),
        ("Net", "0.25"),
        ("Half", "0.75"),
        ("Twice", "4.25"),
        ("Diamond", "5.25"),
    ];
    let want_rows: Vec<String> = regions.iter().flat_map(|(r, _)| [format!("{r}|Jan"), format!("{r}|Apr")]).collect();
    let want: Vec<String> = regions.iter().flat_map(|(_, v)| [v.to_string(), v.to_string()]).collect();
    assert_eq!(rows, want_rows);
    assert_eq!(v, want);
}

/// Text a rule gives, at leaves and at totals, beside stored text.
#[test]
fn z04_text_from_a_rule() {
    let s = shop();
    rules(&s.db, "Sales", "['Tag'] = S: IF(['Units'] > 5, 'big', '');\n");
    let db = &s.db;
    // Units in Jan: UK 10, France 4; Net 6, Half 5, Twice 24, Diamond 22.
    let (_, rows, v) = grid(db, &q("SELECT {@F.[Tag]} ON 0, NON EMPTY @ALL ON 1 FROM [Sales] WHERE (@M.[Jan])"));
    assert_eq!(rows, ["World", "Europe", "UK", "Net", "Twice", "Diamond"]);
    assert_eq!(v, ["'big'"; 6]);
    let (cols, rows, v) = grid(
        db,
        &q("SELECT NON EMPTY {@F.[Tag], @F.[Note], @F.[Cost]} ON 0, NON EMPTY @ALL ON 1 FROM [Sales] WHERE (@M.[Feb])"),
    );
    // In Feb only Twice is over 5 (Europe 5 + UK 5) and nothing else is stored.
    assert_eq!((cols, rows, v), (strs(&["Tag"]), strs(&["Twice"]), strs(&["'big'"])));
    let (cols, rows, _) = grid(
        db,
        &q("SELECT NON EMPTY {@F.[Tag], @F.[Note], @F.[Flat]} ON 0, NON EMPTY {@R.[France], @R.[UK], @R.[Hollow]} ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(cols, ["Tag", "Note"]);
    assert_eq!(rows, ["UK"]);
}

/// Calculated columns: a product is empty where its cell is, a condition
/// with a value on both sides is nowhere empty (a calculated cell counts
/// by its value here; the reference server leaves such rows out).
#[test]
fn z05_calculated_columns() {
    let s = shop();
    let db = &s.db;
    let (_, rows, v) = grid(
        db,
        &q("WITH MEMBER @F.[U2] AS @F.[Units] * 2 SELECT {@F.[U2]} ON 0, NON EMPTY @LEAVES ON 1 FROM [Sales] WHERE (@M.[Mar])"),
    );
    assert_eq!(rows, ["Japan"]);
    assert_eq!(v, ["14"]);
    let (_, rows, v) = grid(
        db,
        &q("WITH MEMBER @F.[Flag] AS IIF(@F.[Units] > 0, 1, -1) SELECT {@F.[Flag]} ON 0, NON EMPTY @LEAVES ON 1 FROM [Sales] WHERE (@M.[Mar])"),
    );
    assert_eq!(rows, ["UK", "France", "Japan"]);
    assert_eq!(v, ["-1", "-1", "1"]);
    // A difference of a cell from itself is zero: empty.
    let (_, rows, _) = grid(
        db,
        &q("WITH MEMBER @F.[Diff] AS @F.[Units] - @F.[Units] SELECT {@F.[Diff]} ON 0, NON EMPTY @LEAVES ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(rows, Vec::<String>::new());
    // Two cells that cancel: UK Jan cost 8 against 0.8 of the units.
    let (_, rows, v) = grid(
        db,
        &q("WITH MEMBER @F.[Gap] AS @F.[Cost] - @F.[Units] * 0.8 SELECT {@F.[Gap]} ON 0, NON EMPTY @LEAVES ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(rows, ["France"]);
    assert_eq!(v, ["16.8"]);
}

/// A calculated member on the suppressed axis.
#[test]
fn z06_a_calculated_member_on_the_suppressed_axis() {
    let s = shop();
    let db = &s.db;
    let query = |month: &str| {
        q(&format!(
            "WITH MEMBER @R.[Both] AS @R.[UK] + @R.[France] \
             SELECT {{@F.[Units]}} ON 0, NON EMPTY {{@R.[UK], @R.[France], @R.[Japan], @R.[Both]}} ON 1 \
             FROM [Sales] WHERE (@M.[{month}])"
        ))
    };
    let (_, rows, v) = grid(db, &query("Feb"));
    assert_eq!(rows, ["UK", "Both"]);
    assert_eq!(v, ["5", "5"]);
    let (_, rows, v) = grid(db, &query("Mar"));
    assert_eq!(rows, ["Japan"]);
    assert_eq!(v, ["7"]);
    let (_, rows, _) = grid(db, &query("Apr"));
    assert_eq!(rows, Vec::<String>::new());
}

/// A calculated member in the slicer.
#[test]
fn z07_a_calculated_member_in_the_slicer() {
    let s = shop();
    let (_, rows, v) = grid(
        &s.db,
        &q("WITH MEMBER @M.[H] AS @M.[Jan] + @M.[Feb] \
            SELECT {@F.[Units], @F.[Price]} ON 0, NON EMPTY @LEAVES ON 1 FROM [Sales] WHERE (@M.[H])"),
    );
    assert_eq!(rows, ["UK", "France"]);
    assert_eq!(v, ["15", "5", "4", "5"]);
}

/// Both axes suppressed, each against the whole of the other.
#[test]
fn z08_both_axes() {
    let s = shop();
    let db = &s.db;
    let query = |m: &str| {
        q(&format!(
            "SELECT NON EMPTY {{@M.[Jan], @M.[Feb], @M.[Mar], @M.[Apr]}} ON 0, \
             NON EMPTY {{@R.[UK], @R.[France], @R.[Japan], @R.[Hollow]}} ON 1 FROM [Sales] WHERE (@F.[{m}])"
        ))
    };
    let (cols, rows, v) = grid(db, &query("Units"));
    assert_eq!(cols, ["Jan", "Feb", "Mar"]);
    assert_eq!(rows, ["UK", "France", "Japan"]);
    assert_eq!(v, ["10", "5", "null", "4", "null", "null", "null", "null", "7"]);
    let (cols, rows, v) = grid(db, &query("Cost"));
    assert_eq!(cols, ["Jan", "Mar"]);
    assert_eq!(rows, ["UK", "France", "Japan"]);
    assert_eq!(v, ["8", "null", "20", "null", "null", "7"]);
    let (cols, rows, v) = grid(db, &query("Revenue"));
    assert_eq!((cols.len(), rows.len(), v.len()), (0, 0, 0));
}

/// NonEmpty and NonEmptyCrossJoin over rule values.
#[test]
fn z09_non_empty_functions_over_rule_values() {
    let s = shop();
    rules(&s.db, "Sales", REVENUE);
    let db = &s.db;
    let (_, rows, v) = grid(
        db,
        &q("SELECT {@F.[Revenue]} ON 0, NonEmpty(@ALL, {(@M.[Mar], @F.[Revenue])}) ON 1 FROM [Sales] WHERE (@M.[Year])"),
    );
    assert_eq!(rows, ["World", "Asia", "Japan", "Half", "Nought"]);
    assert_eq!(v, ["62", "7", "7", "31.5", "7"]);
    let (_, rows, v) = grid(
        db,
        &q("SELECT {@F.[Revenue]} ON 0, NonEmptyCrossJoin(@LEAVES, {@M.[Jan], @M.[Feb], @M.[Mar], @M.[Apr]}) ON 1 FROM [Sales]"),
    );
    assert_eq!(rows, ["UK|Jan", "UK|Feb", "France|Jan", "Japan|Mar"]);
    assert_eq!(v, ["20", "15", "20", "7"]);
    // Nested: the regions with revenue in a month that has revenue in Asia.
    let (_, rows, _) = grid(
        db,
        &q("SELECT {@F.[Revenue]} ON 0, \
            NonEmpty(@LEAVES, NonEmpty({@M.[Jan], @M.[Feb], @M.[Mar]}, {(@R.[Asia], @F.[Revenue])}) * {@F.[Revenue]}) ON 1 \
            FROM [Sales] WHERE (@M.[Year])"),
    );
    assert_eq!(rows, ["Japan"]);
}

/// A value a `C:` statement gives where every leaf is empty.
#[test]
fn z11_a_value_at_totals_only() {
    let s = shop();
    rules(&s.db, "Sales", "['Flat'] = C: 9;\n");
    let (_, rows, v) = grid(&s.db, &q("SELECT {@F.[Flat]} ON 0, NON EMPTY @ALL ON 1 FROM [Sales] WHERE (@M.[Apr])"));
    assert_eq!(rows, ["World", "Europe", "Asia", "Net", "Half", "Nought", "Hollow", "Twice", "Diamond"]);
    assert_eq!(v, ["9"; 9]);
    let (cols, rows, _) = grid(
        &s.db,
        &q("SELECT NON EMPTY {@M.[Apr], @M.[Q2], @M.[Year]} ON 0, NON EMPTY @LEAVES ON 1 FROM [Sales] WHERE (@F.[Flat])"),
    );
    assert_eq!(cols, ["Q2", "Year"]);
    assert_eq!(rows, ["UK", "France", "Japan"]);
}

/// A value exactly where nothing is stored.
#[test]
fn z12_a_value_where_nothing_is_stored() {
    let s = shop();
    rules(&s.db, "Sales", "['Flat'] = N: IF(['Units'] = 0, 5, 0);\n");
    let (_, rows, v) =
        grid(&s.db, &q("SELECT {@F.[Flat]} ON 0, NON EMPTY @ALL * {@M.[Jan], @M.[Feb]} ON 1 FROM [Sales]"));
    // Jan: UK 0, France 0, Japan 5. Feb: UK 0, France 5, Japan 5.
    let want = [
        ("World|Jan", "5"),
        ("World|Feb", "10"),
        ("Europe|Feb", "5"),
        ("France|Feb", "5"),
        ("Asia|Jan", "5"),
        ("Asia|Feb", "5"),
        ("Japan|Jan", "5"),
        ("Japan|Feb", "5"),
        ("Net|Feb", "-5"),
        ("Half|Jan", "10"),
        ("Half|Feb", "10"),
        ("Nought|Jan", "5"),
        ("Nought|Feb", "5"),
        ("Twice|Feb", "5"),
        ("Diamond|Feb", "15"),
    ];
    assert_eq!(rows, want.iter().map(|(r, _)| r.to_string()).collect::<Vec<_>>());
    assert_eq!(v, want.iter().map(|(_, v)| v.to_string()).collect::<Vec<_>>());
}

/// A value made of attributes alone.
#[test]
fn z13_a_value_from_attributes() {
    let s = shop();
    rules(&s.db, "Sales", "['Flat'] = N: ATTRN('Region', !Region, 'Factor') * ATTRN('Month', !Month, 'Days');\n");
    let (_, rows, v) = grid(
        &s.db,
        &q("SELECT {@F.[Flat]} ON 0, NON EMPTY {@R.[UK], @R.[France], @R.[Japan], @R.[Asia], @R.[Europe]} ON 1 FROM [Sales] WHERE (@M.[Feb])"),
    );
    assert_eq!(rows, ["UK", "France", "Europe"]);
    assert_eq!(v, ["56", "84", "140"]);
    // The attribute goes: so does the row.
    s.db.execute(vec![Op::SetAttribute {
        dimension: "Region".into(),
        hierarchy: String::new(),
        element: "UK".into(),
        attribute: "Factor".into(),
        value: None,
    }])
    .unwrap();
    let (_, rows, v) = grid(
        &s.db,
        &q("SELECT {@F.[Flat]} ON 0, NON EMPTY {@R.[UK], @R.[France], @R.[Japan], @R.[Asia], @R.[Europe]} ON 1 FROM [Sales] WHERE (@M.[Feb])"),
    );
    assert_eq!(rows, ["France", "Europe"]);
    assert_eq!(v, ["84", "84"]);
}

/// STET shows what is stored; the other branch hides it.
#[test]
fn z14_stet_and_a_hidden_stored_value() {
    let s = shop();
    rules(&s.db, "Sales", "['Cost'] = N: IF(['Units'] >= 7, STET, 0);\n");
    let (_, rows, v) = grid(
        &s.db,
        &q("SELECT {@F.[Cost]} ON 0, NON EMPTY {@R.[UK], @R.[France], @R.[Japan], @R.[Europe], @R.[Net]} ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(rows, ["UK", "Europe", "Net"]);
    assert_eq!(v, ["8", "8", "8"]);
}

/// A leaf rule reading a total.
#[test]
fn z15_a_share_of_a_total() {
    let s = shop();
    rules(&s.db, "Sales", "['Share'] = N: ['Units'] \\ ['World', 'Units'];\n");
    let (_, rows, v) = grid(&s.db, &q("SELECT {@F.[Share]} ON 0, NON EMPTY @ALL ON 1 FROM [Sales] WHERE (@M.[Mar])"));
    assert_eq!(rows, ["World", "Asia", "Japan", "Half", "Nought"]);
    assert_eq!(v, ["1", "1", "1", "2", "1"]);
}

/// Filter inside NON EMPTY, over rule values.
#[test]
fn z22_filter_and_non_empty() {
    let s = shop();
    rules(&s.db, "Sales", REVENUE);
    let (_, rows, v) = grid(
        &s.db,
        &q("SELECT {@F.[Revenue]} ON 0, NON EMPTY Filter(@ALL, @F.[Revenue] > 10) ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(rows, ["World", "Europe", "UK", "France", "Twice", "Diamond"]);
    assert_eq!(v, ["40", "40", "20", "20", "60", "80"]);
}

/// 120 items by 120 sites: values from a price list, and values from
/// attributes alone where nothing is stored anywhere.
#[test]
fn z24_a_sparse_grid_with_rule_values() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Yard", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let n = 120usize;
    let mut ops = vec![
        Op::CreateDimension { name: "Item".into() },
        Op::CreateDimension { name: "Site".into() },
        Op::CreateDimension { name: "Fig".into() },
        Op::CreateDimension { name: "P".into() },
    ];
    ops.push(add("Item", "", "All Items", C));
    ops.push(add("Site", "", "All Sites", C));
    ops.push(Op::AddAttribute { dimension: "Item".into(), name: "Kind".into(), kind: AttributeKind::String });
    ops.push(Op::AddAttribute { dimension: "Site".into(), name: "Zone".into(), kind: AttributeKind::String });
    for i in 0..n {
        ops.push(add("Item", "", &format!("it{i}"), N));
        ops.push(edge("Item", "", "All Items", &format!("it{i}"), 1.0));
        ops.push(add("Site", "", &format!("s{i}"), N));
        ops.push(edge("Site", "", "All Sites", &format!("s{i}"), 1.0));
        if i % 40 == 3 {
            ops.push(attr("Item", &format!("it{i}"), "Kind", AttrValue::Text("x".into())));
        }
        if i % 60 == 7 {
            ops.push(attr("Site", &format!("s{i}"), "Zone", AttrValue::Text("z".into())));
        }
    }
    for f in ["Units", "Rev", "Flag", "Mix"] {
        ops.push(add("Fig", "", f, N));
    }
    ops.push(add("P", "", "p", N));
    ops.push(Op::CreateCube { name: "Yard".into(), dimensions: vec!["Item".into(), "Site".into(), "Fig".into()] });
    ops.push(Op::CreateCube { name: "Px".into(), dimensions: vec!["Item".into(), "P".into()] });
    db.execute(ops).unwrap();
    let units = |i: usize, j: usize| if (i * 7 + j * 13).is_multiple_of(97) { ((i + j) % 9 + 1) as f64 } else { 0.0 };
    let price = |i: usize| if i.is_multiple_of(2) { (i % 4 + 1) as f64 } else { 0.0 };
    let flag = |i: usize, j: usize| if i % 40 == 3 && j % 60 == 7 { 1.0 } else { 0.0 };
    for i in 0..n {
        if price(i) != 0.0 {
            put(&db, "Px", &[&format!("it{i}"), "p"], price(i));
        }
        for j in 0..n {
            if units(i, j) != 0.0 {
                put(&db, "Yard", &[&format!("it{i}"), &format!("s{j}"), "Units"], units(i, j));
            }
        }
    }
    rules(
        &db,
        "Yard",
        "['Rev'] = N: ['Units'] * DB('Px', !Item, 'p');\n\
         ['Flag'] = N: IF(ATTRS('Item', !Item, 'Kind') @= 'x' & ATTRS('Site', !Site, 'Zone') @= 'z', 1, 0);\n\
         ['Mix'] = N: ['Rev'] + ['Flag'] * 100;\n",
    );
    let rev = |i: usize, j: usize| units(i, j) * price(i);
    let mix = |i: usize, j: usize| rev(i, j) + flag(i, j) * 100.0;
    let leaves = concat!(
        "{",
        name_prefix!(),
        "FilterByLevel(",
        name_prefix!(),
        "SubsetAll([Item].[Item]), 0)} * {",
        name_prefix!(),
        "FilterByLevel(",
        name_prefix!(),
        "SubsetAll([Site].[Site]), 0)}"
    );
    let shapes: [(&str, &dyn Fn(usize, usize) -> f64); 3] = [("Rev", &rev), ("Flag", &flag), ("Mix", &mix)];
    for (fig, f) in shapes {
        let mut want_rows = Vec::new();
        let mut want = Vec::new();
        let mut total = 0.0;
        for i in 0..n {
            for j in 0..n {
                if f(i, j) != 0.0 {
                    want_rows.push(format!("it{i}|s{j}"));
                    want.push(show(f(i, j)));
                    total += f(i, j);
                }
            }
        }
        assert!(!want.is_empty());
        let (_, rows, v) =
            grid(&db, &format!("SELECT {{[Fig].[Fig].[{fig}]}} ON 0, NON EMPTY {leaves} ON 1 FROM [Yard]"));
        assert_eq!(rows, want_rows, "{fig}");
        assert_eq!(v, want, "{fig}");
        close(num(&db, "Yard", &["All Items", "All Sites", fig]), total, fig);
        // By site, at the total of items.
        let mut by_site = Vec::new();
        for j in 0..n {
            let t: f64 = (0..n).map(|i| f(i, j)).sum();
            if t != 0.0 {
                by_site.push((format!("All Items|s{j}"), show(t)));
            }
        }
        let (_, rows, v) = grid(
            &db,
            &format!(
                "SELECT {{[Fig].[Fig].[{fig}]}} ON 0, \
                 NON EMPTY {{[Item].[Item].[All Items]}} * {{{NAME_PREFIX}FilterByLevel({NAME_PREFIX}SubsetAll([Site].[Site]), 0)}} ON 1 FROM [Yard]"
            ),
        );
        assert_eq!(rows, by_site.iter().map(|(r, _)| r.clone()).collect::<Vec<_>>(), "{fig} by site");
        assert_eq!(v, by_site.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>(), "{fig} by site");
    }
}

/// A calculated column that reads the month before: a row is kept for a
/// value its own cells do not hold.
#[test]
fn z25_a_calculated_column_reading_another_month() {
    let s = shop();
    let db = &s.db;
    let query = |month: &str| {
        q(&format!(
            "WITH MEMBER @F.[PrevUnits] AS (@F.[Units], @M.CurrentMember.PrevMember) \
             SELECT {{@F.[PrevUnits]}} ON 0, NON EMPTY @LEAVES ON 1 FROM [Sales] WHERE (@M.[{month}])"
        ))
    };
    let (_, rows, v) = grid(db, &query("Apr"));
    assert_eq!(rows, ["Japan"]);
    assert_eq!(v, ["7"]);
    let (_, rows, v) = grid(db, &query("Feb"));
    assert_eq!(rows, ["UK", "France"]);
    assert_eq!(v, ["10", "4"]);
}

/// A calculated member inside the tuples of a suppressed crossjoin.
#[test]
fn z26_a_calculated_member_in_a_suppressed_crossjoin() {
    let s = shop();
    let (_, rows, v) = grid(
        &s.db,
        &q("WITH MEMBER @M.[H] AS @M.[Jan] + @M.[Feb] \
            SELECT {@F.[Units]} ON 0, NON EMPTY @LEAVES * {@M.[H], @M.[Mar]} ON 1 FROM [Sales]"),
    );
    assert_eq!(rows, ["UK|H", "France|H", "Japan|Mar"]);
    assert_eq!(v, ["15", "4", "7"]);
}

// ---------------------------------------------------------------------
// MDX
// ---------------------------------------------------------------------

/// A calculated member inside a tuple of another calculated member, and
/// of a cube lookup.
#[test]
fn m01_a_calculated_member_inside_a_tuple() {
    let s = shop();
    let db = &s.db;
    let query = |solve: &str| {
        q(&format!(
            "WITH MEMBER @R.[EU2] AS @R.[UK] + @R.[France] \
             MEMBER @F.[X] AS (@R.[EU2], @F.[Units]) * 2{solve} \
             SELECT {{@F.[Units], @F.[X]}} ON 0, {{@R.[Japan], @R.[EU2]}} ON 1 FROM [Sales] WHERE (@M.[Jan])"
        ))
    };
    // (EU2, X): of equal solve orders the earlier dimension's member
    // computes the cell: (UK, X) + (France, X) = 28 + 28.
    let (_, _, v) = grid(db, &query(""));
    assert_eq!(v, ["null", "28", "14", "56"]);
    let (_, _, v) = grid(db, &query(", SOLVE_ORDER = 5"));
    assert_eq!(v, ["null", "28", "14", "28"]);
    let (_, _, v) = grid(
        db,
        &q("WITH MEMBER @R.[EU2] AS @R.[UK] + @R.[France] \
            MEMBER @F.[Y] AS [Sales].(@R.[EU2], @F.[Units], @M.[Feb]) + 1, SOLVE_ORDER = 5 \
            SELECT {@F.[Y]} ON 0, {@R.[Japan], @R.[EU2]} ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(v, ["6", "6"]);
}

/// A calculated member in the slicer beside a ratio on an axis.
#[test]
fn m02_a_calculated_slicer_and_a_ratio() {
    let s = shop();
    let db = &s.db;
    let query = |solve: &str| {
        q(&format!(
            "WITH MEMBER @M.[H] AS @M.[Jan] + @M.[Feb] MEMBER @F.[UP] AS @F.[Units] / @F.[Price]{solve} \
             SELECT {{@F.[Units], @F.[UP]}} ON 0, {{@R.[UK], @R.[France]}} ON 1 FROM [Sales] WHERE (@M.[H])"
        ))
    };
    // Month comes before Measure: H adds the two months' ratios.
    let (_, _, v) = grid(db, &query(""));
    assert_eq!(v, ["15", &show(5.0 + 5.0 / 3.0), "4", "0.8"]);
    // With the higher solve order the ratio is of the two sums: 15 / 5, 4 / 5.
    let (_, _, v) = grid(db, &query(", SOLVE_ORDER = 1"));
    assert_eq!(v, ["15", "3", "4", "0.8"]);
}

/// Calculated members of two dimensions crossed on one axis.
#[test]
fn m03_calculated_members_in_a_crossjoin() {
    let s = shop();
    let (_, rows, v) = grid(
        &s.db,
        &q("WITH MEMBER @R.[EU2] AS @R.[UK] + @R.[France] MEMBER @M.[H] AS @M.[Jan] + @M.[Feb] \
            MEMBER @F.[UP] AS @F.[Units] / @F.[Price] \
            SELECT {@F.[Units], @F.[UP]} ON 0, CrossJoin({@R.[UK], @R.[EU2]}, {@M.[Jan], @M.[H]}) ON 1 FROM [Sales]"),
    );
    assert_eq!(rows, ["UK|Jan", "UK|H", "EU2|Jan", "EU2|H"]);
    // UP: UK Jan 5, UK Feb 5/3, France Jan 0.8. Region, then Month, then Measure.
    assert_eq!(v, ["10", "5", "15", &show(5.0 + 5.0 / 3.0), "14", "5.8", "19", &show(5.0 + 5.0 / 3.0 + 0.8)]);
}

/// Filter, Order, TopCount, Head and Tail over a set with a calculated
/// member, by a calculated measure.
#[test]
fn m04_set_functions_over_calculated_members() {
    let s = shop();
    let db = &s.db;
    let with = "WITH MEMBER @R.[EU2] AS @R.[UK] + @R.[France] MEMBER @F.[X2] AS @F.[Units] * 2, SOLVE_ORDER = 1 \
                SET [Four] AS {@R.[UK], @R.[France], @R.[Japan], @R.[EU2]} ";
    let rows = |set: &str| {
        let (_, rows, _) =
            grid(db, &q(&format!("{with} SELECT {{@F.[X2]}} ON 0, {set} ON 1 FROM [Sales] WHERE (@M.[Jan])")));
        rows
    };
    // X2 in Jan: UK 20, France 8, Japan nothing, EU2 28.
    assert_eq!(rows("Filter([Four], @F.[X2] > 10)"), ["UK", "EU2"]);
    assert_eq!(rows("Order([Four], @F.[Units], BDESC)"), ["EU2", "UK", "France", "Japan"]);
    assert_eq!(rows("TopCount([Four], 2, @F.[X2])"), ["EU2", "UK"]);
    assert_eq!(rows("Tail(Order([Four], @F.[X2], BASC), 1)"), ["EU2"]);
    assert_eq!(rows("Head(Order(Filter([Four], NOT IsEmpty(@F.[X2])), @F.[X2], BASC), 2)"), ["France", "UK"]);
    assert_eq!(rows("Except([Four], {@R.[EU2], @R.[Japan]})"), ["UK", "France"]);
    assert_eq!(rows("Union({@R.[UK], @R.[EU2]}, {@R.[EU2], @R.[France]})"), ["UK", "EU2", "France"]);
    assert_eq!(rows("Intersect([Four], {@R.[EU2], @R.[World]})"), ["EU2"]);
    assert_eq!(rows("Subset([Four], 2, 5)"), ["Japan", "EU2"]);
    assert_eq!(rows("{[Four].Item(3), [Four].Item(0)}"), ["EU2", "UK"]);
    assert_eq!(rows("Generate({@R.[UK], @R.[France]}, {@R.CurrentMember, @R.[EU2]})"), ["UK", "EU2", "France"]);
    assert_eq!(
        rows("Generate({@R.[UK], @R.[France]}, {@R.CurrentMember, @R.[EU2]}, ALL)"),
        ["UK", "EU2", "France", "EU2"]
    );
    assert_eq!(rows("NonEmpty([Four])"), ["UK", "France", "EU2"]);
    assert_eq!(rows("BottomCount(Filter([Four], @F.[Units] > 0), 1, @F.[X2])"), ["France"]);
    assert_eq!(rows("Distinct({[Four], @R.[EU2], @R.[UK]})"), ["UK", "France", "Japan", "EU2"]);
}

/// Generate with a set expression per member.
#[test]
fn m06_generate_per_member() {
    let s = shop();
    let (_, rows, v) = grid(
        &s.db,
        &q("SELECT {@F.[Units]} ON 0, \
            Generate({@R.[UK], @R.[France], @R.[Japan]}, TopCount({@R.CurrentMember} * {@M.[Jan], @M.[Feb], @M.[Mar]}, 1, @F.[Units])) ON 1 \
            FROM [Sales]"),
    );
    assert_eq!(rows, ["UK|Jan", "France|Jan", "Japan|Mar"]);
    assert_eq!(v, ["10", "4", "7"]);
}

/// Calculated members built on each other, with one of another dimension.
#[test]
fn m08_calculated_members_on_each_other() {
    let s = shop();
    let db = &s.db;
    let query = |solve: &str| {
        q(&format!(
            "WITH MEMBER @F.[M3] AS @F.[M2] * @F.[M2]{solve} MEMBER @F.[M2] AS @F.[M1] + 1 MEMBER @F.[M1] AS @F.[Units] * 2 \
             MEMBER @R.[EU2] AS @R.[UK] + @R.[France] \
             SELECT {{@F.[M1], @F.[M2], @F.[M3]}} ON 0, {{@R.[UK], @R.[EU2]}} ON 1 FROM [Sales] WHERE (@M.[Jan])"
        ))
    };
    // UK: 20, 21, 441. France: 8, 9, 81. EU2 adds them up.
    let (_, _, v) = grid(db, &query(""));
    assert_eq!(v, ["20", "21", "441", "28", "30", "522"]);
    // M3 last: the square of (EU2, M2) = 30.
    let (_, _, v) = grid(db, &query(", SOLVE_ORDER = 5"));
    assert_eq!(v, ["20", "21", "441", "28", "30", "900"]);
}

/// A share on a dimension that is not the measures'.
#[test]
fn m09_a_calculated_member_of_another_dimension() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @R.[Pct] AS @R.[UK] / @R.[World], FORMAT_STRING = '0.0%' \
            SELECT {@F.[Units], @F.[Price]} ON 0, {@R.[Pct]} ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(v, [show(10.0 / 14.0), show(2.0 / 7.0)]);
    let r = run(
        &s.db,
        &q("WITH MEMBER @R.[Pct] AS @R.[UK] / @R.[World], FORMAT_STRING = '0.0%' \
            MEMBER @F.[Big] AS 1234567.891, FORMAT_STRING = '#,##0.00' \
            SELECT {@F.[Units], @F.[Big]} ON 0, {@R.[Pct], @R.[UK]} ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(r.cells.at(0).formatted(), "71.4%");
    assert_eq!(r.cells.at(3).formatted(), "1,234,567.89");
}

/// Properties of the current member in calculated members.
#[test]
fn m10_member_properties() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @R.[EU2] AS @R.[UK] + @R.[France] \
            MEMBER @F.[Cur] AS @R.CurrentMember.Properties('Currency'), SOLVE_ORDER = 1 \
            MEMBER @F.[Fac] AS @R.CurrentMember.Properties('Factor', TYPED) * 10, SOLVE_ORDER = 1 \
            MEMBER @F.[Nm] AS @R.CurrentMember.Name, SOLVE_ORDER = 1 \
            MEMBER @F.[Kids] AS @R.CurrentMember.Children.Count, SOLVE_ORDER = 1 \
            SELECT {@F.[Cur], @F.[Fac], @F.[Nm], @F.[Kids]} ON 0, {@R.[UK], @R.[France], @R.[World], @R.[EU2]} ON 1 \
            FROM [Sales] WHERE (@M.[Jan])"),
    );
    let v: Vec<String> = v.into_iter().map(|x| if x == "''" { "null".into() } else { x }).collect();
    assert_eq!(
        v,
        [
            "'GBP'", "20", "'UK'", "null", "'EUR'", "30", "'France'", "null", "null", "null", "'World'", "2", "null",
            "null", "'EU2'", "null"
        ]
    );
}

/// A calculated member in the second hierarchy.
#[test]
fn m11_a_calculated_member_in_a_second_hierarchy() {
    let s = shop();
    let (_, rows, v) = grid(
        &s.db,
        &q("WITH MEMBER @B.[Gap] AS @B.[Big] - @B.[Small] \
            SELECT {@F.[Units]} ON 0, {@B.[Big], @B.[Small], @B.[Gap]} ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(rows, ["Big", "Small", "Gap"]);
    assert_eq!(v, ["10", "4", "6"]);
}

/// Names with brackets, quotes, spaces and signs: in MDX and in rules.
#[test]
fn m12_odd_names() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Odd", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let odd = ["A]B", "O'Brien", "Sp ace", "50% & more", "a.b", "{c}", "[d]", "semi;colon", "\"q\""];
    let mut ops = vec![Op::CreateDimension { name: "Odd Dim".into() }, Op::CreateDimension { name: "Fig".into() }];
    ops.push(add("Odd Dim", "", "All ]", C));
    for e in odd {
        ops.push(add("Odd Dim", "", e, N));
        ops.push(edge("Odd Dim", "", "All ]", e, 1.0));
    }
    ops.push(add("Fig", "", "v", N));
    ops.push(add("Fig", "", "w", N));
    ops.push(Op::CreateCube { name: "Odd Cube".into(), dimensions: vec!["Odd Dim".into(), "Fig".into()] });
    db.execute(ops).unwrap();
    for (i, e) in odd.iter().enumerate() {
        put(&db, "Odd Cube", &[e, "v"], (i + 1) as f64);
    }
    let h = "[Odd Dim].[Odd Dim]";
    let r = run(
        &db,
        &format!(
            "SELECT {{[Fig].[Fig].[v]}} ON 0, {{{h}.[A]]B], {h}.[O'Brien], [odd dim].[ODDDIM].[sp ACE], {h}.[50% & more], \
             {h}.[a.b], {h}.[{{c}}], {h}.[[d]]], {h}.[semi;colon], {h}.[\"q\"], {h}.[All ]]]}} ON 1 FROM [Odd Cube]"
        ),
    );
    let mut want: Vec<String> = odd.iter().map(|s| s.to_string()).collect();
    want.push("All ]".into());
    assert_eq!(names(&r, 1), want);
    assert_eq!(values(&r), ["1", "2", "3", "4", "5", "6", "7", "8", "9", "45"]);
    // A member's unique name names it again.
    for t in &r.axes[1].tuples {
        let again =
            run(&db, &format!("SELECT {{[Fig].[Fig].[v]}} ON 0, {{{}}} ON 1 FROM [Odd Cube]", t[0].unique_name));
        assert_eq!(names(&again, 1), [t[0].name.to_string()], "{}", t[0].unique_name);
        let by_text = run(
            &db,
            &format!(
                "SELECT {{[Fig].[Fig].[v]}} ON 0, {{StrToMember(\"{}\")}} ON 1 FROM [Odd Cube]",
                t[0].unique_name.replace('"', "\"\"")
            ),
        );
        assert_eq!(names(&by_text, 1), [t[0].name.to_string()], "StrToMember {}", t[0].unique_name);
    }
    let r = run(
        &db,
        &format!("SELECT {{[Fig].[Fig].[v]}} ON 0, {{{NAME_PREFIX}FilterByPattern({{{h}.[All ]]].Children}}, \"*]*\")}} ON 1 FROM [Odd Cube]"),
    );
    assert_eq!(names(&r, 1), ["A]B", "[d]"]);
    let r = run(
        &db,
        &format!("SELECT {{[Fig].[Fig].[v]}} ON 0, {{{NAME_PREFIX}FilterByPattern({{{h}.[All ]]].Children}}, \"?'*\")}} ON 1 FROM [Odd Cube]"),
    );
    assert_eq!(names(&r, 1), ["O'Brien"]);
    // A calculated member with such a name, used by another.
    let r = run(
        &db,
        &format!(
            "WITH MEMBER {h}.[My]] 'calc' %] AS {h}.[A]]B] + {h}.[[d]]] MEMBER [Fig].[Fig].[v x 2] AS [Fig].[Fig].[v] * 2, SOLVE_ORDER = 1 \
             SELECT {{[Fig].[Fig].[v], [Fig].[Fig].[V X 2]}} ON 0, {{{h}.[my]] 'CALC' %]}} ON 1 FROM [Odd Cube]"
        ),
    );
    assert_eq!(names(&r, 1), ["My] 'calc' %"]);
    assert_eq!(values(&r), ["8", "16"]);
    // The same names in rules.
    rules(
        &db,
        "Odd Cube",
        "['w', 'A]B'] = N: ['v', '50% & more'] + DB('Odd Cube', 'a.b', 'v') + ['[d]', 'v'] + ['v', 'semi;colon'];\n\
         ['w', '{c}'] = N: ['v', '\"q\"'] * 2 + ['SP ACE', 'v'];\n",
    );
    assert_eq!(num(&db, "Odd Cube", &["A]B", "w"]), 24.0, "4 + 5 + 7 + 8");
    assert_eq!(num(&db, "Odd Cube", &["{c}", "w"]), 21.0, "9 * 2 + 3");
    assert_eq!(num(&db, "Odd Cube", &["All ]", "w"]), 45.0);
}

/// Empty sets on an axis.
#[test]
fn m13_empty_sets() {
    let s = shop();
    let db = &s.db;
    let r = run(db, &q("SELECT {} ON 0, {@R.[UK]} ON 1 FROM [Sales]"));
    assert_eq!((r.axes[0].tuples.len(), r.cells.len()), (0, 0));
    let r =
        run(db, &q("SELECT {@F.[Units]} ON 0, Filter(@LEAVES, @F.[Units] > 1000) ON 1 FROM [Sales] WHERE (@M.[Jan])"));
    assert_eq!((r.axes[1].tuples.len(), r.cells.len()), (0, 0));
    let (cols, rows, v) = grid(
        db,
        &q("SELECT NON EMPTY {@F.[Units], @F.[Price]} ON 0, NON EMPTY Except(@LEAVES, @LEAVES) ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!((cols.len(), rows.len(), v.len()), (0, 0, 0));
    let r = run(
        db,
        &q("WITH SET [None] AS Intersect({@R.[UK]}, {@R.[France]}) MEMBER @F.[N] AS [None].Count \
            SELECT {@F.[N], @F.[Units]} ON 0, {@R.[UK]} ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(values(&r), ["null", "10"], "a count of 0 is an empty cell");
}

/// DIMENSION PROPERTIES on axes with calculated members and NON EMPTY.
#[test]
fn m14_dimension_properties() {
    let s = shop();
    let r = run(
        &s.db,
        &q("WITH MEMBER @R.[EU2] AS @R.[UK] + @R.[France] \
            SELECT {@F.[Units]} DIMENSION PROPERTIES MEMBER_NAME ON 0, \
            NON EMPTY {@R.[UK], @R.[Japan], @R.[EU2]} DIMENSION PROPERTIES @R.[Currency], MEMBER_NAME ON 1 \
            FROM [Sales] WHERE (@M.[Jan]) DIMENSION PROPERTIES @M.[Days]"),
    );
    assert_eq!(names(&r, 1), ["UK", "EU2"]);
    assert_eq!(values(&r), ["10", "14"]);
    let only = |axis: usize| r.axes[axis].tuples.at(0)[0].attributes_only.as_ref().map(|a| a.to_vec());
    assert_eq!(only(0), Some(Vec::<String>::new()));
    assert_eq!(only(1), Some(vec!["Currency".to_string()]));
    assert_eq!(only(2), Some(vec!["Days".to_string()]));
}

/// Sets made of sets, read by a calculated member.
#[test]
fn m16_sets_of_sets() {
    let s = shop();
    let (_, rows, v) = grid(
        &s.db,
        &q("WITH MEMBER @R.[EU2] AS @R.[UK] + @R.[France] \
            SET [S1] AS @LEAVES \
            SET [S2] AS Filter([S1], @F.[Units] > 4) \
            SET [S3] AS {[S2], @R.[EU2]} \
            SET [S4] AS Order(Union([S3], [S1]), @F.[Units], BDESC) \
            MEMBER @F.[Cnt] AS [S2].Count + [S4].Count * 10, SOLVE_ORDER = 1 \
            MEMBER @F.[Sum] AS Sum([S3], @F.[Units]), SOLVE_ORDER = 1 \
            SELECT {@F.[Units], @F.[Cnt], @F.[Sum]} ON 0, [S4] ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    // In Jan: S2 = {UK}; S3 = {UK, EU2}; S4 = EU2 14, UK 10, France 4, Japan.
    assert_eq!(rows, ["EU2", "UK", "France", "Japan"]);
    assert_eq!(v, ["14", "41", "24", "10", "41", "24", "4", "41", "24", "null", "41", "24"]);
}

/// Patterns and subsets, one subset made of another.
#[test]
fn m17_patterns_and_subsets() {
    let s = shop();
    let db = &s.db;
    let subset = |name: &str, expression: Option<&str>, elements: &[&str]| Op::CreateSubset {
        dimension: "Region".into(),
        hierarchy: String::new(),
        name: name.into(),
        expression: expression.map(String::from),
        elements: elements.iter().map(|e| e.to_string()).collect(),
    };
    db.execute(vec![
        subset("Pick", None, &["Japan", "UK"]),
        subset(
            "Dyn",
            Some(concat!("{", name_prefix!(), "FILTERBYLEVEL(", name_prefix!(), "SUBSETALL([Region].[Region]), 0)}")),
            &[],
        ),
        subset("Dyn 2", Some(concat!("{HEAD(", name_prefix!(), "SubsetToSet([Region].[Region], \"Dyn\"), 2)}")), &[]),
    ])
    .unwrap();
    let rows = |set: &str| {
        let r = run(db, &q(&format!("SELECT {{@F.[Units]}} ON 0, {set} ON 1 FROM [Sales] WHERE (@M.[Jan])")));
        names(&r, 1)
    };
    assert_eq!(
        rows(concat!(name_prefix!(), "FilterByPattern(@ALL, \"*a*\")")),
        ["France", "Asia", "Japan", "Half", "Diamond"]
    );
    assert_eq!(rows(concat!(name_prefix!(), "FilterByPattern(@ALL, \"g?\", \"Code\")")), ["UK"]);
    assert_eq!(rows(concat!(name_prefix!(), "SubsetToSet(@R, \"Pick\")")), ["Japan", "UK"]);
    assert_eq!(rows(concat!(name_prefix!(), "SubsetToSet(@R, \"dyn2\")")), ["UK", "France"]);
    assert_eq!(
        rows(concat!(
            "Except(",
            name_prefix!(),
            "SubsetToSet(@R, \"Dyn\"), ",
            name_prefix!(),
            "SubsetToSet(@R, \"Pick\"))"
        )),
        ["France"]
    );
    assert_eq!(
        rows(concat!(name_prefix!(), "Sort(", name_prefix!(), "SubsetToSet(@R, \"Dyn\"), DESC)")),
        ["UK", "Japan", "France"]
    );
    let (_, _, v) = grid(
        db,
        &q(concat!(
            "WITH MEMBER @R.[Mine] AS Sum(",
            name_prefix!(),
            "SubsetToSet(@R, \"Dyn 2\")) \
            MEMBER @F.[N] AS Count(",
            name_prefix!(),
            "SubsetToSet(@R, \"Dyn\")), SOLVE_ORDER = 1 \
            SELECT {@F.[Units], @F.[N]} ON 0, {@R.[Mine]} ON 1 FROM [Sales] WHERE (@M.[Jan])"
        )),
    );
    assert_eq!(v, ["14", "3"]);
}

/// A running total: by a range, and by a member that reads itself at the
/// month before.
#[test]
fn m18_running_totals() {
    let s = shop();
    let db = &s.db;
    let (_, _, v) = grid(
        db,
        &q("WITH MEMBER @F.[Cum] AS Sum({@M.[Jan] : @M.CurrentMember}, @F.[Units]) \
            SELECT {@M.[Jan], @M.[Feb], @M.[Mar], @M.[Apr]} ON 0, {@R.[UK], @R.[Japan]} ON 1 FROM [Sales] WHERE (@F.[Cum])"),
    );
    assert_eq!(v, ["10", "15", "15", "15", "null", "null", "7", "7"]);
    let (_, _, v) = grid(
        db,
        &q("WITH MEMBER @F.[Cum] AS @F.[Units] + IIF(@M.CurrentMember IS @M.[Jan], 0, (@F.[Cum], @M.CurrentMember.PrevMember)) \
            SELECT {@M.[Jan], @M.[Feb], @M.[Mar], @M.[Apr]} ON 0, {@R.[UK], @R.[Japan]} ON 1 FROM [Sales] WHERE (@F.[Cum])"),
    );
    assert_eq!(v, ["10", "15", "15", "15", "null", "null", "7", "7"]);
}

/// Rank, CASE and text.
#[test]
fn m19_rank_case_and_text() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @F.[Rk] AS Rank(@R.CurrentMember, Order(@LEAVES, @F.[Units], BDESC)) \
            MEMBER @F.[Size] AS CASE WHEN @F.[Units] > 5 THEN 'hi' WHEN @F.[Units] > 0 THEN 'lo' ELSE 'none' END \
            MEMBER @F.[Txt] AS UCase(Left(@R.CurrentMember.Name, 2)) + '-' + CStr(Len(@R.CurrentMember.Name)) \
            SELECT {@F.[Rk], @F.[Size], @F.[Txt]} ON 0, @LEAVES ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(v, ["1", "'hi'", "'UK-2'", "2", "'lo'", "'FR-6'", "3", "'none'", "'JA-5'"]);
}

/// A rollup made in the query, with rules at totals: alone, in a tuple of
/// another member, in the slicer.
#[test]
fn m20_aggregate_with_rules() {
    let s = shop();
    rules(&s.db, "Sales", &format!("{REVENUE}['Price'] = C: ['Revenue'] \\ ['Units'];\n"));
    let db = &s.db;
    let with =
        "WITH MEMBER @R.[Agg] AS Aggregate({@R.[UK], @R.[France]}) MEMBER @R.[Add] AS Sum({@R.[UK], @R.[France]}) ";
    let (_, _, v) = grid(
        db,
        &q(&format!("{with} SELECT {{@F.[Units], @F.[Revenue], @F.[Price]}} ON 0, {{@R.[Agg], @R.[Add]}} ON 1 FROM [Sales] WHERE (@M.[Jan])")),
    );
    // The total's price is 40 / 14; the sum of the two prices is 7.
    assert_eq!(v, ["14", "40", &show(40.0 / 14.0), "14", "40", "7"]);
    let (_, _, v) = grid(
        db,
        &q(&format!(
            "{with} MEMBER @F.[P2] AS (@R.[Agg], @F.[Price]) * 2, SOLVE_ORDER = 1 \
             SELECT {{@F.[P2]}} ON 0, {{@R.[Japan], @R.[Agg]}} ON 1 FROM [Sales] WHERE (@M.[Jan])"
        )),
    );
    assert_eq!(v, [show(80.0 / 14.0), show(80.0 / 14.0)]);
    let (_, _, v) = grid(
        db,
        &q(&format!("{with} SELECT {{@F.[Price]}} ON 0, {{@M.[Jan], @M.[Q1]}} ON 1 FROM [Sales] WHERE (@R.[Agg])")),
    );
    // Q1: (20 + 15 + 20) / (10 + 5 + 4).
    assert_eq!(v, [show(40.0 / 14.0), show(55.0 / 19.0)]);
    // Two rollups in one cell: regions and months.
    let (_, _, v) = grid(
        db,
        &q(&format!(
            "{with} MEMBER @M.[JF] AS Aggregate({{@M.[Jan], @M.[Feb]}}) \
             SELECT {{@F.[Price], @F.[Revenue]}} ON 0, {{@R.[Agg]}} * {{@M.[JF]}} ON 1 FROM [Sales]"
        )),
    );
    assert_eq!(v, [&show(55.0 / 19.0), "55"]);
}

/// Descendants and ranges where an element has several parents.
#[test]
fn m24_descendants_with_several_parents() {
    let s = shop();
    let db = &s.db;
    let rows = |set: &str| {
        let r = run(db, &q(&format!("SELECT {{@F.[Units]}} ON 0, {set} ON 1 FROM [Sales] WHERE (@M.[Jan])")));
        names(&r, 1)
    };
    assert_eq!(rows("Descendants(@R.[World], 2)"), ["UK", "France", "Japan"]);
    assert_eq!(rows("Descendants(@R.[Twice])"), ["Twice", "Europe", "UK", "France", "UK"]);
    assert_eq!(rows("Descendants(@R.[Diamond], 1, SELF_AND_BEFORE)"), ["Diamond", "Europe", "Net"]);
    let (_, _, v) = grid(
        db,
        &q("WITH MEMBER @F.[Leaves] AS Sum(Descendants(@R.[Twice], 9, LEAVES), @F.[Units]) \
            MEMBER @F.[Kids] AS Sum(@R.[Diamond].Children, @F.[Units]) \
            SELECT {@F.[Leaves], @F.[Kids]} ON 0 FROM [Sales] WHERE (@M.[Jan], @R.[Hollow])"),
    );
    // Twice's leaves: UK, France, and the UK again: 24. Diamond's children unweighted: 14 + 6.
    assert_eq!(v, ["24", "20"]);
}

/// Empty cells in arithmetic.
#[test]
fn m25_empty_cells_in_arithmetic() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @F.[Z] AS @F.[Units] / @F.[Cost] MEMBER @F.[NN] AS @F.[Cost] + @F.[Revenue] \
            MEMBER @F.[P1] AS @F.[Cost] + 1 MEMBER @F.[Neg] AS -@F.[Units] MEMBER @F.[Zero] AS @F.[Units] - 5 \
            MEMBER @F.[E] AS IIF(IsEmpty(@F.[Cost]), 'empty', 'full') MEMBER @F.[Co] AS CoalesceEmpty(@F.[Cost], @F.[Units]) \
            SELECT {@F.[Z], @F.[NN], @F.[P1], @F.[Neg], @F.[Zero], @F.[E], @F.[Co]} ON 0 FROM [Sales] WHERE (@R.[UK], @M.[Feb])"),
    );
    assert_eq!(v, ["null", "null", "1", "-5", "null", "'empty'", "5"]);
}

/// Members by text, of the query's own calculated members too.
#[test]
fn m27_members_by_text() {
    let s = shop();
    let (_, rows, v) = grid(
        &s.db,
        &q("WITH MEMBER @R.[EU2] AS @R.[UK] + @R.[France] \
            SELECT {@F.[Units]} ON 0, \
            {StrToMember(\"[Region].[Region].[EU2]\"), StrToSet(\"{[Region].[Region].[UK], [Region].[Region].[EU2]}\"), \
             StrToMember('[Region].[Region].[' + 'Ja' + 'pan]')} ON 1 FROM [Sales] WHERE (@M.[Year])"),
    );
    assert_eq!(rows, ["EU2", "UK", "EU2", "Japan"]);
    assert_eq!(v, ["19", "15", "19", "7"]);
}

/// Aggregates over a set with a calculated member.
#[test]
fn m30_aggregates_over_sets() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @R.[EU2] AS @R.[UK] + @R.[France] \
            MEMBER @F.[S] AS Sum({@R.[UK], @R.[EU2]}, @F.[Units]) \
            MEMBER @F.[Av] AS Avg(@LEAVES, @F.[Units]) \
            MEMBER @F.[Cn] AS Count(@LEAVES * {@F.[Units]}, EXCLUDEEMPTY) \
            MEMBER @F.[Ca] AS Count(@LEAVES * {@F.[Units]}) \
            MEMBER @F.[Mx] AS Max({@LEAVES, @R.[EU2]}, @F.[Units]) \
            MEMBER @F.[Mn] AS Min(@LEAVES, @F.[Units]) \
            SELECT {@F.[S], @F.[Av], @F.[Cn], @F.[Ca], @F.[Mx], @F.[Mn]} ON 0 FROM [Sales] WHERE (@R.[Hollow], @M.[Jan])"),
    );
    assert_eq!(v, ["24", "7", "2", "3", "14", "4"]);
}

/// Order by hierarchy, and the edges of TopCount.
#[test]
fn m34_order_and_topcount_edges() {
    let s = shop();
    let db = &s.db;
    let rows = |set: &str| {
        let r = run(db, &q(&format!("SELECT {{@F.[Units]}} ON 0, {set} ON 1 FROM [Sales] WHERE (@M.[Year])")));
        names(&r, 1)
    };
    let six = "{@R.[World], @R.[Europe], @R.[UK], @R.[France], @R.[Asia], @R.[Japan]}";
    // Year: World 26; Europe 19 (UK 15, France 4); Asia 7 (Japan 7).
    assert_eq!(rows(&format!("Order({six}, @F.[Units], DESC)")), ["World", "Europe", "UK", "France", "Asia", "Japan"]);
    assert_eq!(rows(&format!("Order({six}, @F.[Units], ASC)")), ["World", "Asia", "Japan", "Europe", "France", "UK"]);
    assert_eq!(rows(&format!("Order({six}, @F.[Units], BASC)"))[0], "France");
    assert_eq!(rows("TopCount(@LEAVES, 0, @F.[Units])"), Vec::<String>::new());
    assert_eq!(rows("TopCount(@LEAVES, 10, @F.[Units])"), ["UK", "Japan", "France"]);
    assert_eq!(rows("Hierarchize({@R.[UK], @R.[Asia], @R.[World], @R.[Europe]})"), ["World", "Europe", "UK", "Asia"]);
    assert_eq!(rows("Filter(@ALL, IsLeaf(@R.CurrentMember) AND @F.[Units] > 0)"), ["UK", "France", "Japan"]);
}

/// Lower case, comments and a formula in quotes.
#[test]
fn m36_spelling() {
    let s = shop();
    let r = run(
        &s.db,
        "with /* a */ member [measure].[MEASURE].[q] as '[Measure].[Measure].[Units] * 2' -- two\n\
         select {[measure].[measure].[Q], [ Measure ].[Mea sure].[ uni ts ]} on columns // c\n\
         from [sales] where ([month].[month].[jan], [region].[region].[u k])",
    );
    assert_eq!(values(&r), ["20", "10"]);
}

/// Cells of another cube, at a member worked out from an attribute.
#[test]
fn m39_another_cube_by_attribute() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @F.[Rate] AS [Rates].(StrToMember('[Currency].[Currency].[' + @R.CurrentMember.Properties('Currency') + ']'), [RateM].[RateM].[Rate]) \
            MEMBER @F.[Loc] AS @F.[Units] * @F.[Rate] \
            MEMBER @F.[Gbp] AS [Rates].([Currency].[Currency].[GBP], [RateM].[RateM].[Rate]) \
            SELECT {@F.[Rate], @F.[Loc], @F.[Gbp]} ON 0, @LEAVES ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(v, ["1.5", "15", "1.5", "1.25", "5", "1.5", "null", "null", "1.5"]);
}

/// The same element in the other hierarchy.
#[test]
fn m41_link_member() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @F.[Size] AS LinkMember(@R.CurrentMember, @B).Parent.Name \
            MEMBER @F.[Of Size] AS (LinkMember(@R.CurrentMember, @B).Parent, @F.[Units]) \
            SELECT {@F.[Size], @F.[Of Size]} ON 0, @LEAVES ON 1 FROM [Sales] WHERE (@M.[Year])"),
    );
    assert_eq!(v[0], "'Big'");
    assert_eq!(v[2], "'Small'");
    assert_eq!(v[4], "'Big'");
}

/// Runs a query that may be wrong: its values, its error, or `PANIC`.
fn outcome(db: &Database, query: &str) -> Result<Vec<String>, String> {
    let asked = q(query);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| try_run(db, &asked, MdxOptions::default()))) {
        Ok(Ok(r)) => Ok(values(&r)),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("PANIC".into()),
    }
}

/// Queries that are wrong are errors, not panics.
#[test]
fn m22_wrong_queries_do_not_panic() {
    let s = shop();
    let db = &s.db;
    let mut panics = Vec::new();
    for bad in [
        "SELECT {@R.[UK]} * {@M.[Jan]} ON 0, {@M.[Feb]} ON 1 FROM [Sales]",
        "WITH MEMBER @F.[X] AS @F.[Nope] SELECT {@F.[X]} ON 0 FROM [Sales]",
        "SELECT {@R.[UK]} ON 1 FROM [Sales]",
        "SELECT {@R.[UK].Children.Children} ON 0, {} ON 1 FROM [Nope]",
        "SELECT {@R.[UK]:@M.[Jan]} ON 0 FROM [Sales]",
        "SELECT TopCount(@LEAVES, -1, @F.[Units]) ON 0, Head(@LEAVES, -3) ON 1 FROM [Sales]",
        "SELECT {StrToMember('[Region].[Region].[')} ON 0 FROM [Sales]",
        "SELECT {StrToSet('{{{')} ON 0 FROM [Sales]",
        "SELECT Subset(@LEAVES, 99999999999, 99999999999) ON 0 FROM [Sales]",
        "SELECT {@F.[Units]} ON 0 FROM (SELECT {@R.[UK]} ON 0 FROM [Sales])",
        "SELECT {@R.[UK].Lag(99999999999999999999)} ON 0 FROM [Sales]",
        "SELECT {@R.[Hollow].FirstChild.Parent.Children} ON 0, {@R.[UK].Parent.Parent.Parent.Parent} ON 1 FROM [Sales]",
        "SELECT {Descendants(@R.[UK], -5)} ON 0 FROM [Sales]",
        "SELECT {LastPeriods(-99, @M.[Jan])} ON 0, {LastPeriods(0, @M.[Jan])} ON 1 FROM [Sales]",
        "SELECT {@LEAVES.Item(7)} ON 0, {@LEAVES.Item(-1)} ON 1 FROM [Sales]",
        "WITH MEMBER @F.[X] AS @LEAVES.Item(9).Item(4).Name SELECT {@F.[X]} ON 0 FROM [Sales]",
        "WITH MEMBER @F.[X] AS Rank(@R.[World], {}) + Sum({}) + Avg({}, @F.[Units]) SELECT {@F.[X]} ON 0 FROM [Sales]",
        "WITH MEMBER @F.[X] AS Mid('abc', -3, 99999999999) + Left('abc', -1) + Right('', 5) SELECT {@F.[X]} ON 0 FROM [Sales]",
        "SELECT {} ON 0, {} ON 1 FROM [Sales]",
        "SELECT NON EMPTY {} ON 0 FROM [Sales] WHERE (@R.[Hollow])",
        "SELECT {@R.[UK]} ON 0 FROM [Sales] WHERE ()",
        "SELECT {(@R.[UK])} * {(@M.[Jan], @F.[Units])} * {} ON 0 FROM [Sales]",
        "SELECT Generate(@LEAVES, {}) ON 0, Generate({}, @LEAVES) ON 1 FROM [Sales]",
    ] {
        if outcome(db, bad) == Err("PANIC".into()) {
            panics.push(bad);
        }
    }
    assert!(panics.is_empty(), "{panics:#?}");
    // A member that reads itself is an error in its cell, not in the query.
    let r = run(db, &q("WITH MEMBER @F.[Loop] AS @F.[Loop] + 1 SELECT {@F.[Loop], @F.[Units]} ON 0 FROM [Sales] WHERE (@R.[UK], @M.[Jan])"));
    assert_eq!(values(&r)[1], "10");
    let r = run(
        db,
        &q("WITH MEMBER @F.[A1] AS @F.[B1] + 1 MEMBER @F.[B1] AS @F.[A1] + 1 \
            SELECT {@F.[A1], @F.[Units]} ON 0 FROM [Sales] WHERE (@R.[UK], @M.[Jan])"),
    );
    assert_eq!(values(&r)[1], "10");
}

/// One hierarchy in two places of a query has no meaning: the reference
/// server refuses each of these (its errors 389, 381 and 33).
#[test]
fn m22a_one_hierarchy_in_two_places_is_refused() {
    let s = shop();
    let db = &s.db;
    let mut answered = Vec::new();
    for bad in [
        "SELECT {@R.[UK]} ON 0, {@R.[France]} ON 1 FROM [Sales]",
        "SELECT {(@R.[UK], @R.[France])} ON 0 FROM [Sales]",
        "SELECT {@R.[UK]} ON 0 FROM [Sales] WHERE (@R.[France])",
        "SELECT {@R.[UK]} ON 0 FROM [Sales] WHERE (@F.[Units], @F.[Price])",
    ] {
        if let Ok(v) = outcome(db, bad) {
            answered.push(format!("{v:?}: {bad}"));
        }
    }
    assert!(answered.is_empty(), "{answered:#?}");
}

/// A set of tuples of different shapes is an error (the reference
/// server's 45, "Tuple has incorrect dimensionality for its set").
#[test]
fn m22b_tuples_of_different_shapes_in_one_set() {
    let s = shop();
    let got = outcome(&s.db, "SELECT {@R.[UK], (@R.[UK], @M.[Jan])} ON 0 FROM [Sales]");
    assert!(matches!(&got, Err(e) if e != "PANIC"), "{got:?}");
    let got = outcome(&s.db, "SELECT {(@R.[UK], @M.[Jan]), @R.[UK]} ON 0 FROM [Sales]");
    assert!(matches!(&got, Err(e) if e != "PANIC"), "{got:?}");
    let got = outcome(&s.db, "SELECT Union({@R.[UK]}, {(@R.[UK], @M.[Jan])}) ON 0 FROM [Sales]");
    assert!(matches!(&got, Err(e) if e != "PANIC"), "{got:?}");
}

/// A set defined by itself is an error. (Running this test ends the test
/// process: the stack overflows.)
#[test]
fn m22c_a_set_that_names_itself() {
    let s = shop();
    assert!(outcome(&s.db, "WITH SET [S] AS [S] SELECT [S] ON 0 FROM [Sales]").is_err());
}

/// Two sets defined by each other. (Running this test ends the test
/// process if the stack overflows.)
#[test]
fn m22d_sets_that_name_each_other() {
    let s = shop();
    assert!(outcome(&s.db, "WITH SET [A] AS [B] SET [B] AS [A] SELECT [A] ON 0 FROM [Sales]").is_err());
}

/// The second hierarchy on an axis, alone.
#[test]
fn z16a_the_second_hierarchy_on_an_axis() {
    let s = shop();
    let db = &s.db;
    let (_, rows, v) =
        grid(db, &q("SELECT {@F.[Units]} ON 0, NON EMPTY {@B.Members} ON 1 FROM [Sales] WHERE (@M.[Feb])"));
    assert_eq!(rows, ["All Sizes", "Big", "UK"]);
    assert_eq!(v, ["5", "5", "5"]);
    s.db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: Some("['Flat'] = N: 1;\n".into()) }]).unwrap();
    let (_, rows, v) =
        grid(db, &q("SELECT {@F.[Flat]} ON 0, NON EMPTY {@B.Members} ON 1 FROM [Sales] WHERE (@M.[Jan])"));
    assert_eq!(rows, ["All Sizes", "Big", "UK", "Japan", "Small", "France"]);
    assert_eq!(v, ["3", "2", "1", "1", "1", "1"]);
}

/// A cell at members of both hierarchies of a dimension is the leaves
/// under both (the reference server's reading: Big and Europe share the
/// UK).
#[test]
fn z16b_two_hierarchies_of_one_dimension_on_two_axes() {
    let s = shop();
    let (cols, rows, v) = grid(
        &s.db,
        &q("SELECT {@R.[Europe], @R.[Asia]} ON 0, NON EMPTY {@B.Members} ON 1 FROM [Sales] WHERE (@M.[Year], @F.[Units])"),
    );
    assert_eq!(cols, ["Europe", "Asia"]);
    assert_eq!(rows, ["All Sizes", "Big", "UK", "Japan", "Small", "France"]);
    assert_eq!(v, ["19", "7", "15", "7", "15", "null", "null", "7", "4", "null", "4", "null"]);
}

/// The slicer in the second hierarchy, the rows in the first.
#[test]
fn z31_a_slicer_in_the_other_hierarchy() {
    let s = shop();
    let (_, rows, v) = grid(
        &s.db,
        &q("SELECT {@F.[Units]} ON 0, NON EMPTY {@R.[UK], @R.[France], @R.[Japan], @R.[World]} ON 1 FROM [Sales] WHERE (@M.[Year], @B.[Big])"),
    );
    // Big = {UK, Japan}.
    assert_eq!(rows, ["UK", "Japan", "World"]);
    assert_eq!(v, ["15", "7", "22"]);
}

/// A tuple naming the second hierarchy of the dimension on the rows: the
/// cell under both members (the reference server's reading).
#[test]
fn m53_a_tuple_in_the_other_hierarchy() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @F.[BigU] AS (@B.[Big], @F.[Units]) \
            SELECT {@F.[Units], @F.[BigU]} ON 0, {@R.[UK], @R.[France], @R.[World]} ON 1 FROM [Sales] WHERE (@M.[Year])"),
    );
    // Big = {UK, Japan}: under the UK 15, under France nothing, under World 22.
    assert_eq!(v, ["15", "15", "4", "null", "26", "22"]);
}

/// TopCount without a value keeps the first of the set, in its order
/// (the reference server's answer).
#[test]
fn m34b_topcount_without_a_value() {
    let s = shop();
    let r = run(&s.db, &q("SELECT {@F.[Units]} ON 0, TopCount(@LEAVES, 2) ON 1 FROM [Sales] WHERE (@M.[Year])"));
    assert_eq!(names(&r, 1), ["UK", "France"]);
    // (The last two, the last first: checked on the reference server.)
    let r = run(&s.db, &q("SELECT {@F.[Units]} ON 0, BottomCount(@LEAVES, 2) ON 1 FROM [Sales] WHERE (@M.[Year])"));
    assert_eq!(names(&r, 1), ["Japan", "France"]);
}

/// An element with a caret in its name.
#[test]
fn m12b_a_caret_in_a_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Caret", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    db.execute(vec![
        Op::CreateDimension { name: "Odd".into() },
        Op::CreateDimension { name: "Fig".into() },
        add("Odd", "", "x^y", N),
        add("Odd", "", "x", C),
        add("Odd", "", "y", N),
        edge("Odd", "", "x", "y", 1.0),
        add("Fig", "", "v", N),
        Op::CreateCube { name: "OddC".into(), dimensions: vec!["Odd".into(), "Fig".into()] },
    ])
    .unwrap();
    put(&db, "OddC", &["x^y", "v"], 8.0);
    put(&db, "OddC", &["y", "v"], 1.0);
    let r = run(
        &db,
        concat!("SELECT {[Fig].[Fig].[v]} ON 0, {", name_prefix!(), "SubsetAll([Odd].[Odd])} ON 1 FROM [OddC]"),
    );
    assert_eq!(values(&r), ["8", "1", "1"]);
    let r = run(&db, "SELECT {[Fig].[Fig].[v]} ON 0, {[Odd].[Odd].[x^y]} ON 1 FROM [OddC]");
    assert_eq!(names(&r, 1), ["x^y"]);
    assert_eq!(values(&r), ["8"]);
}

/// Long and deep expressions, within the parsers' limits (500 operators
/// in a row and 64 levels in MDX; 2,000 and 64 in rules).
#[test]
fn m43_long_and_deep_expressions() {
    let s = shop();
    let db = &s.db;
    let sum = vec!["@F.[Units]"; 450].join(" + ");
    let r = run(
        db,
        &q(&format!("WITH MEMBER @F.[Long] AS {sum} SELECT {{@F.[Long]}} ON 0 FROM [Sales] WHERE (@R.[UK], @M.[Jan])")),
    );
    assert_eq!(values(&r), ["4500"]);
    let deep = format!("{}@F.[Units]{}", "(".repeat(50), ")".repeat(50));
    let r = run(
        db,
        &q(&format!(
            "WITH MEMBER @F.[Deep] AS {deep} SELECT {{@F.[Deep]}} ON 0 FROM [Sales] WHERE (@R.[UK], @M.[Jan])"
        )),
    );
    assert_eq!(values(&r), ["10"]);
    let iif = format!("{}0{}", "IIF(@F.[Units] > 0, 1 + ".repeat(25), ", 0)".repeat(25));
    let r = run(
        db,
        &q(&format!("WITH MEMBER @F.[Iif] AS {iif} SELECT {{@F.[Iif]}} ON 0 FROM [Sales] WHERE (@R.[UK], @M.[Jan])")),
    );
    assert_eq!(values(&r), ["25"]);
    // A chain of 30 calculated members, each on the one before.
    let mut with = String::from("WITH MEMBER @F.[k0] AS @F.[Units] ");
    for i in 1..=30 {
        with.push_str(&format!("MEMBER @F.[k{i}] AS @F.[k{}] + 1 ", i - 1));
    }
    let r = run(db, &q(&format!("{with} SELECT {{@F.[k30]}} ON 0 FROM [Sales] WHERE (@R.[UK], @M.[Jan])")));
    assert_eq!(values(&r), ["40"]);
    // The same in rules.
    let terms = vec!["['Units']"; 1900].join(" + ");
    let nested = format!("{}0{}", "IF(['Units'] > 0, 1 + ".repeat(25), ", 0)".repeat(25));
    rules(db, "Sales", &format!("['A'] = N: {terms};\n['B'] = N: {nested};\n"));
    assert_eq!(sales(db, "UK", "Jan", "A"), 19000.0);
    assert_eq!(sales(db, "World", "Year", "A"), 49400.0);
    assert_eq!(sales(db, "UK", "Jan", "B"), 25.0);
    assert_eq!(sales(db, "World", "Year", "B"), 100.0);
}

/// A ladder of 100 conditions, as a mapping written out by hand is.
#[test]
fn m43b_a_ladder_of_a_hundred_conditions() {
    let s = shop();
    let db = &s.db;
    // 100 for a name that is none of 99 others, else its place.
    let mut ladder = String::from("100");
    for i in (1..100).rev() {
        ladder = format!("IF(!Region @= 'r{i}', {i}, {ladder})");
    }
    let text = format!("['A'] = N: {ladder};\n");
    let model = db.model();
    let errors = saltydb_core::rules::check(&text, &model, model.cube("Sales").unwrap());
    assert!(errors.is_empty(), "{errors:?}");
    rules(db, "Sales", &text);
    assert_eq!(sales(db, "UK", "Jan", "A"), 100.0);
    let mut ladder = String::from("100");
    for i in (1..100).rev() {
        ladder = format!("IIF(@R.CurrentMember.Name = 'r{i}', {i}, {ladder})");
    }
    let r = run(
        db,
        &q(&format!("WITH MEMBER @F.[L] AS {ladder} SELECT {{@F.[L]}} ON 0 FROM [Sales] WHERE (@R.[UK], @M.[Jan])")),
    );
    assert_eq!(values(&r), ["100"]);
}

// ---------------------------------------------------------------------
// Rules, further
// ---------------------------------------------------------------------

/// One statement with a formula for leaves and one for totals, CONTINUE
/// in the second.
#[test]
fn r34_two_formulas_and_continue() {
    let s = shop();
    rules(&s.db, "Sales", "['Flat'] = N: 1; C: IF(!Region @= 'World', CONTINUE, 50);\n['Flat'] = C: 7;\n");
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "Flat"), 1.0);
    assert_eq!(sales(db, "Europe", "Jan", "Flat"), 50.0);
    assert_eq!(sales(db, "UK", "Q1", "Flat"), 50.0);
    assert_eq!(sales(db, "World", "Jan", "Flat"), 7.0);
    assert_eq!(sales(db, "World", "Year", "Flat"), 7.0);
}

/// STET at a total: the sum of its leaves.
#[test]
fn r35_stet_at_a_total() {
    let s = shop();
    rules(&s.db, "Sales", "['Units'] = C: IF(!Region @= 'World', 99, STET);\n");
    let db = &s.db;
    assert_eq!(sales(db, "World", "Jan", "Units"), 99.0);
    assert_eq!(sales(db, "World", "Year", "Units"), 99.0);
    assert_eq!(sales(db, "Europe", "Jan", "Units"), 14.0);
    assert_eq!(sales(db, "Twice", "Year", "Units"), 34.0, "19 + 15");
    let (_, rows, v) = grid(db, &q("SELECT {@F.[Units]} ON 0, NON EMPTY @ALL ON 1 FROM [Sales] WHERE (@M.[Apr])"));
    assert_eq!(rows, ["World"]);
    assert_eq!(v, ["99"]);
}

/// Comments, text with the signs of the language in it, a statement over
/// several lines, a feeders section.
#[test]
fn r40_rule_text() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "SKIPCHECK;\n# a comment; with a semicolon ['Flat'] = N: 1;\n['Tag'] = S: 'a;b#c' | '[x]' | '=>';\n\n['Flat'] = N:\n   2\n   + 3;\nFEEDERS;\n['Units'] => ['Flat'];\n",
    );
    let db = &s.db;
    assert_eq!(text(db, "Sales", &["UK", "Jan", "Tag"]), "a;b#c[x]=>");
    assert_eq!(sales(db, "UK", "Jan", "Flat"), 5.0);
    assert_eq!(sales(db, "World", "Year", "Flat"), 60.0);
}

/// Statements that overlap: the first whose area holds the cell.
#[test]
fn r41_overlapping_statements() {
    let s = shop();
    rules(&s.db, "Sales", "['UK', 'Flat'] = N: 1;\n['Jan', 'Flat'] = N: 2;\n['Flat'] = N: 3;\n");
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "Flat"), 1.0);
    assert_eq!(sales(db, "France", "Jan", "Flat"), 2.0);
    assert_eq!(sales(db, "France", "Feb", "Flat"), 3.0);
    assert_eq!(sales(db, "World", "Year", "Flat"), 26.0, "UK 4, France 11, Japan 11");
    assert_eq!(sales(db, "Net", "Year", "Flat"), -7.0);
    assert_eq!(sales(db, "Half", "Delta", "Flat"), 2.0, "0.5 * (1 - 1) + 2 * (3 - 2)");
}

/// Attributes: an alias read as text, an element named by its alias, an
/// attribute that is not there.
#[test]
fn r42_attributes() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['Tag'] = S: ATTRS('Region', !Region, 'Code') | '/' | ATTRS('Region', 'GB', 'Currency') | '/' \
           | STR(ATTRN('Region', !Region, 'Factor'), 1, 0) | '/' | ATTRS('Month', !Month, 'Prev');\n",
    );
    let db = &s.db;
    assert_eq!(text(db, "Sales", &["UK", "Feb", "Tag"]), "GB/GBP/2/Jan");
    // (An alias that is not set is empty.)
    assert_eq!(text(db, "Sales", &["World", "Jan", "Tag"]), "/GBP/0/");
}

/// Element functions in the second hierarchy.
#[test]
fn r43_element_functions_in_a_second_hierarchy() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['A'] = N: ELISANC('Region:BySize', 'Big', !Region) + 10 * ELLEV('Region:BySize', 'All Sizes') \
           + 100 * ELCOMPN('Region:BySize', 'Big') + 1000 * ELISPAR('Region:BySize', 'Small', !Region);\n",
    );
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "A"), 221.0);
    assert_eq!(sales(db, "France", "Jan", "A"), 1220.0);
    assert_eq!(sales(db, "BySize::Big", "Jan", "A"), 442.0, "UK 221 + Japan 221");
}

/// A `C:` statement at a total of measures, on leaf regions and months.
#[test]
fn r44_a_rule_at_a_total_of_measures() {
    let s = shop();
    rules(&s.db, "Sales", &format!("{REVENUE}['Profit'] = C: ['Revenue'] * 0.1;\n['A'] = N: ['Profit'] * 2;\n"));
    let db = &s.db;
    close(sales(db, "UK", "Jan", "Profit"), 2.0, "UK Jan");
    close(sales(db, "World", "Year", "Profit"), 6.2, "World Year");
    close(sales(db, "UK", "Jan", "A"), 4.0, "A reads the rule's profit");
    close(sales(db, "World", "Year", "A"), 12.4, "A summed");
}

/// A leaf rule that reads a weighted total of measures (no rule on it).
#[test]
fn r45_a_leaf_rule_reads_a_total_of_measures() {
    let s = shop();
    rules(&s.db, "Sales", &format!("{REVENUE}['A'] = N: ['Profit'] * 2;\n"));
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "A"), 24.0, "(20 - 8) * 2");
    assert_eq!(sales(db, "France", "Jan", "A"), 0.0, "20 - 20");
    assert_eq!(sales(db, "World", "Year", "A"), 54.0, "24 + 30");
    let (_, rows, _) =
        grid(db, &q("SELECT {@F.[A]} ON 0, NON EMPTY @LEAVES * {@M.[Jan], @M.[Feb], @M.[Mar]} ON 1 FROM [Sales]"));
    assert_eq!(rows, ["UK|Jan", "UK|Feb"]);
}

/// A cycle through a total is an error cell, found in reasonable time.
#[test]
fn r50_a_cycle_through_a_total() {
    let s = shop();
    rules(&s.db, "Sales", "['A'] = N: ['World', 'A'] + 1;\n['B'] = N: ['Year', 'B'] + ['Units'];\n");
    let db = &s.db;
    let started = std::time::Instant::now();
    assert!(!sales(db, "UK", "Jan", "A").is_finite());
    assert!(!sales(db, "World", "Year", "A").is_finite());
    assert!(!sales(db, "UK", "Feb", "B").is_finite());
    assert!(started.elapsed().as_secs() < 30, "{:?}", started.elapsed());
    assert_eq!(sales(db, "World", "Year", "Units"), 26.0);
}

/// Text comparisons and numbers.
#[test]
fn r53_comparisons() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['A'] = N: IF('abc' @< 'abd', 1, 0) + IF('B' @= 'b', 10, 0) + IF(1 = 1.0, 100, 0) + IF('a' @>= 'b', 1000, 0) \
           + IF(2 <> 2, 10000, 0) + IF(~(3 <= 2), 100000, 0);\n",
    );
    assert_eq!(sales(&s.db, "UK", "Jan", "A"), 100111.0);
}

/// Text from a rule of another cube, joined with a number as text.
#[test]
fn r57_text_through_two_cubes() {
    let s = shop();
    rules(&s.db, "Rates", "['Label'] = S: 'L-' | !Currency;\n");
    rules(
        &s.db,
        "Sales",
        "['Tag'] = S: DB('Rates', ATTRS('Region', !Region, 'Currency'), 'Label') | STR(['Units'], 3, 0);\n",
    );
    let db = &s.db;
    assert_eq!(text(db, "Sales", &["UK", "Jan", "Tag"]), "L-GBP 10");
    assert_eq!(text(db, "Sales", &["France", "Feb", "Tag"]), "L-EUR  0");
}

/// One statement for two measures, told apart by the measure's name.
#[test]
fn r59_a_statement_for_two_measures() {
    let s = shop();
    rules(&s.db, "Sales", "[{'A', 'B'}] = N: IF(!Measure @= 'A', ['Units'], ['Price']);\n");
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "A"), 10.0);
    assert_eq!(sales(db, "UK", "Jan", "B"), 2.0);
    assert_eq!(sales(db, "World", "Year", "A"), 26.0);
    assert_eq!(sales(db, "World", "Year", "B"), 11.0);
    let (cols, rows, _) = grid(
        db,
        &q("SELECT NON EMPTY {@F.[A], @F.[B], @F.[C1]} ON 0, NON EMPTY @LEAVES ON 1 FROM [Sales] WHERE (@M.[Mar])"),
    );
    assert_eq!((cols, rows), (strs(&["A", "B"]), strs(&["Japan"])));
}

/// A leaf rule reading weighted totals through DB.
#[test]
fn r60_db_at_weighted_totals() {
    let s = shop();
    rules(&s.db, "Sales", "['A'] = N: DB('Sales', 'Net', !Month, 'Units') + DB('Sales', 'Half', 'Delta', 'Units');\n");
    let db = &s.db;
    // Net: Jan 6, Feb 5. (Half, Delta) = 2.5 - 5.
    assert_eq!(sales(db, "UK", "Jan", "A"), 3.5);
    assert_eq!(sales(db, "Japan", "Feb", "A"), 2.5);
    assert_eq!(sales(db, "UK", "Apr", "A"), -2.5);
    assert_eq!(sales(db, "World", "Year", "A"), 3.0, "3 * (6 + 5 - 4 * 2.5)");
    assert_eq!(sales(db, "Net", "Year", "A"), 0.0);
}

// ---------------------------------------------------------------------
// Consolidation, further
// ---------------------------------------------------------------------

/// An edge that would close a circle is refused, and nothing changes.
#[test]
fn c08_a_circle_is_refused() {
    let s = shop();
    let db = &s.db;
    assert!(db.execute(vec![edge("Region", "", "Europe", "World", 1.0)]).is_err());
    assert!(db.execute(vec![edge("Region", "", "World", "World", 1.0)]).is_err());
    assert!(db.execute(vec![edge("Region", "", "Net", "Diamond", 1.0)]).is_err());
    assert_eq!(sales(db, "World", "Jan", "Units"), 14.0);
    assert_eq!(sales(db, "Diamond", "Jan", "Units"), 22.0);
    // The same edge twice counts once.
    let _ = db.execute(vec![edge("Region", "", "Europe", "UK", 1.0)]);
    assert_eq!(sales(db, "Europe", "Jan", "Units"), 14.0);
}

/// A leaf with a stored value is given a child.
#[test]
fn c09_a_leaf_is_given_a_child() {
    let s = shop();
    let db = &s.db;
    db.execute(vec![add("Region", "", "London", N)]).unwrap();
    put(db, "Sales", &["London", "Jan", "Units"], 1.0);
    if db.execute(vec![edge("Region", "", "UK", "London", 1.0)]).is_ok() {
        // Then the UK is a total: of London alone.
        assert_eq!(sales(db, "UK", "Jan", "Units"), 1.0);
        assert_eq!(sales(db, "World", "Jan", "Units"), 5.0);
    } else {
        assert_eq!(sales(db, "UK", "Jan", "Units"), 10.0);
        assert_eq!(sales(db, "World", "Jan", "Units"), 14.0);
    }
}

/// An element that is in the second hierarchy only.
#[test]
fn c10_an_element_of_the_second_hierarchy_only() {
    let s = shop();
    rules(&s.db, "Sales", REVENUE);
    let db = &s.db;
    db.execute(vec![add("Region", "BySize", "Spain", N), edge("Region", "BySize", "Small", "Spain", 2.0)]).unwrap();
    put(db, "Sales", &["BySize::Spain", "Jan", "Units"], 3.0);
    put(db, "Sales", &["BySize::Spain", "Jan", "Price"], 2.0);
    assert_eq!(sales(db, "BySize::Small", "Jan", "Units"), 10.0, "4 + 2 * 3");
    assert_eq!(sales(db, "BySize::All Sizes", "Jan", "Units"), 20.0);
    assert_eq!(sales(db, "BySize::Small", "Jan", "Revenue"), 32.0, "20 + 2 * 6");
    assert_eq!(sales(db, "World", "Jan", "Units"), 14.0);
    let (_, rows, v) =
        grid(db, &q("SELECT {@F.[Revenue]} ON 0, NON EMPTY {@B.Members} ON 1 FROM [Sales] WHERE (@M.[Jan])"));
    assert_eq!(rows, ["All Sizes", "Big", "UK", "Small", "France", "Spain"]);
    assert_eq!(v, ["52", "20", "20", "32", "20", "6"]);
}

// ---------------------------------------------------------------------
// Zero suppression, further
// ---------------------------------------------------------------------

/// Three axes, each suppressed against the two others.
#[test]
fn z27_three_axes() {
    let s = shop();
    let (cols, rows, v) = grid(
        &s.db,
        &q("SELECT NON EMPTY {@F.[Units], @F.[Cost], @F.[Flat]} ON 0, NON EMPTY {@R.[UK], @R.[France], @R.[Japan], @R.[Hollow]} ON 1, \
            NON EMPTY {@M.[Jan], @M.[Feb], @M.[Mar], @M.[Apr]} ON 2 FROM [Sales]"),
    );
    assert_eq!(cols, ["Units", "Cost"]);
    assert_eq!(rows, ["UK", "France", "Japan"]);
    assert_eq!(
        v,
        [
            "10", "8", "4", "20", "null", "null", // Jan
            "5", "null", "null", "null", "null", "null", // Feb
            "null", "null", "null", "null", "7", "7", // Mar
        ]
    );
}

/// A `C:` statement that reads a total, in a crossjoin of leaves and totals.
#[test]
fn z35_a_rule_at_totals_in_a_crossjoin() {
    let s = shop();
    rules(&s.db, "Sales", "['Flat'] = C: IF(['Units'] > 0, 1, 0);\n");
    let (_, rows, v) = grid(
        &s.db,
        &q("SELECT {@F.[Flat]} ON 0, NON EMPTY {@R.[UK], @R.[Europe], @R.[Hollow]} * {@M.[Jan], @M.[Q1], @M.[Apr], @M.[Q2]} ON 1 FROM [Sales]"),
    );
    assert_eq!(rows, ["UK|Q1", "Europe|Jan", "Europe|Q1"]);
    assert_eq!(v, ["1", "1", "1"]);
}

/// A rollup made in the query, on a suppressed axis, with a rule at totals.
#[test]
fn z36_a_query_rollup_on_a_suppressed_axis() {
    let s = shop();
    rules(&s.db, "Sales", &format!("{REVENUE}['Price'] = C: ['Revenue'] \\ ['Units'];\n"));
    let (_, rows, v) = grid(
        &s.db,
        &q("WITH MEMBER @R.[Agg] AS Aggregate({@R.[UK], @R.[France]}) \
            SELECT {@F.[Price]} ON 0, NON EMPTY {@R.[Agg], @R.[Japan]} * {@M.[Jan], @M.[Feb], @M.[Apr]} ON 1 FROM [Sales]"),
    );
    assert_eq!(rows, ["Agg|Jan", "Agg|Feb"]);
    assert_eq!(v, [show(40.0 / 14.0), "3".to_string()]);
}

/// NonEmpty at the query's context, a calculated measure in the slicer.
#[test]
fn z37_non_empty_with_a_calculated_slicer() {
    let s = shop();
    let (_, rows, v) = grid(
        &s.db,
        &q("WITH MEMBER @F.[U2] AS @F.[Units] * 2 \
            SELECT {@M.[Jan], @M.[Mar]} ON 0, NonEmpty(@ALL, {@M.[Mar]}) ON 1 FROM [Sales] WHERE (@F.[U2])"),
    );
    assert_eq!(rows, ["World", "Asia", "Japan", "Half", "Nought"]);
    assert_eq!(v, ["28", "14", "null", "14", "null", "14", "10", "28", "null", "14"]);
}

// ---------------------------------------------------------------------
// MDX, further
// ---------------------------------------------------------------------

/// Calculated members in the slicer's tuple, of two dimensions, beside a
/// calculated measure.
#[test]
fn m26_calculated_members_in_the_slicer_tuple() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @R.[EU2] AS @R.[UK] + @R.[France] MEMBER @M.[H] AS @M.[Jan] + @M.[Feb] \
            MEMBER @F.[UP] AS @F.[Units] / @F.[Price] \
            SELECT {@F.[Units], @F.[UP]} ON 0 FROM [Sales] WHERE (@R.[EU2], @M.[H])"),
    );
    // Region first, then Month, then the ratio: 5 + 5/3 + 0.8.
    assert_eq!(v, ["19", &show(5.0 + 5.0 / 3.0 + 0.8)]);
}

/// Set functions asked about a calculated member.
#[test]
fn m05_set_functions_asked_about_a_calculated_member() {
    let s = shop();
    let db = &s.db;
    let rows = |set: &str| -> Result<Vec<String>, String> {
        let asked = q(&format!(
            "WITH MEMBER @R.[EU2] AS @R.[UK] + @R.[France] SELECT {{@F.[Units]}} ON 0, {set} ON 1 FROM [Sales] WHERE (@M.[Jan])"
        ));
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| try_run(db, &asked, MdxOptions::default()))) {
            Ok(Ok(r)) => Ok(names(&r, 1)),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("PANIC".into()),
        }
    };
    assert_eq!(
        rows(concat!(name_prefix!(), "FilterByPattern({@R.[UK], @R.[France], @R.[EU2]}, \"*U*\")")),
        Ok(strs(&["UK", "EU2"]))
    );
    assert_eq!(
        rows(concat!(name_prefix!(), "Sort({@R.[UK], @R.[EU2], @R.[France]}, ASC)")),
        Ok(strs(&["EU2", "France", "UK"]))
    );
    assert_eq!(rows("StripCalculatedMembers({@R.[UK], @R.[EU2]})"), Ok(strs(&["UK"])));
    assert_eq!(
        rows("DrilldownMember({@R.[World], @R.[EU2]}, {@R.[World], @R.[EU2]})"),
        Ok(strs(&["World", "Europe", "Asia", "EU2"]))
    );
    assert_eq!(rows("Hierarchize({@R.[EU2], @R.[Asia], @R.[World]})").map(|r| r.len()), Ok(3));
    for set in [
        "Descendants(@R.[EU2])",
        "{@R.[EU2].Children}",
        "{@R.[EU2].Parent}",
        "{@R.[EU2].Siblings}",
        "{@R.[EU2].PrevMember, @R.[EU2].NextMember, @R.[EU2].Lag(2)}",
        "Ascendants(@R.[EU2])",
        "{@R.[UK] : @R.[EU2]}",
        concat!(name_prefix!(), "FilterByLevel({@R.[UK], @R.[EU2]}, 0)"),
        concat!(name_prefix!(), "DrilldownMember({@R.[EU2]}, ALL, RECURSIVE)"),
        "{Ancestor(@R.[EU2], 1), Cousin(@R.[EU2], @R.[World])}",
        "Order({@R.[World], @R.[EU2], @R.[UK]}, @F.[Units], DESC)",
        "Exists({@R.[EU2]}, {@R.[UK]})",
        "{LinkMember(@R.[EU2], @B)}",
    ] {
        assert_ne!(rows(set), Err("PANIC".into()), "{set}");
    }
}

/// A share of the parent, where members have several parents.
#[test]
fn m60_a_share_of_the_parent() {
    let s = shop();
    let (_, rows, v) = grid(
        &s.db,
        &q("WITH MEMBER @F.[Pct] AS @F.[Units] / (@F.[Units], @R.CurrentMember.Parent) \
            SELECT {@F.[Pct]} ON 0, Descendants(@R.[Twice]) ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(rows, ["Twice", "Europe", "UK", "France", "UK"]);
    // A root over itself (the reference server's 1), then each under its own parent.
    assert_eq!(v, ["1".to_string(), show(14.0 / 24.0), show(10.0 / 14.0), show(4.0 / 14.0), show(10.0 / 24.0)]);
}

/// Members found by walking the months.
#[test]
fn m61_walking_a_hierarchy() {
    let s = shop();
    let db = &s.db;
    let rows = |set: &str| {
        let r = run(db, &q(&format!("SELECT {{@F.[Units]}} ON 0, {{{set}}} ON 1 FROM [Sales] WHERE (@R.[UK])")));
        names(&r, 1).join(",")
    };
    assert_eq!(rows("Ancestor(@M.[Feb], 1)"), "Q1");
    assert_eq!(rows("Ancestor(@M.[Feb], 2)"), "Year");
    assert_eq!(rows("LastPeriods(2, @M.[Mar])"), "Feb,Mar");
    assert_eq!(rows("LastPeriods(3, @M.[Apr])"), "Feb,Mar,Apr");
    assert_eq!(rows("PeriodsToDate(@M.[level001], @M.[Mar])"), "Jan,Feb,Mar");
    assert_eq!(rows("PeriodsToDate(@M.[level000], @M.[Apr])"), "Jan,Feb,Mar,Apr");
    assert_eq!(rows("ParallelPeriod(@M.[level001], 1, @M.[Apr])"), "Jan");
    assert_eq!(rows("Cousin(@M.[Apr], @M.[Q1])"), "Jan");
    assert_eq!(rows("OpeningPeriod(@M.[level002], @M.[Q1]), ClosingPeriod(@M.[level002], @M.[Q1])"), "Jan,Mar");
    assert_eq!(rows("@M.[Q1].FirstChild.NextMember, @M.[Mar].NextMember, @M.[Jan].Lead(3)"), "Feb,Apr,Apr");
    assert_eq!(rows("@M.[Q2].PrevMember, @M.[Jan].LastSibling, @M.[Apr].Parent"), "Q1,Mar,Q2");
    assert_eq!(rows("@M.[Feb].Siblings"), "Jan,Feb,Mar");
    assert_eq!(rows("@M.[Year].FirstChild.LastChild.Parent.Parent"), "Year");
}

/// Drilling a set.
#[test]
fn m62_drilling() {
    let s = shop();
    let db = &s.db;
    let rows = |set: &str| {
        let r = run(db, &q(&format!("SELECT {{@F.[Units]}} ON 0, {{{set}}} ON 1 FROM [Sales] WHERE (@M.[Jan])")));
        names(&r, 1).join(",")
    };
    assert_eq!(
        rows("DrilldownMember({@R.[World], @R.[Hollow]}, {@R.[World], @R.[Hollow]})"),
        "World,Europe,Asia,Hollow"
    );
    assert_eq!(rows("DrilldownLevel({@R.[World]})"), "World,Europe,Asia");
    assert_eq!(
        rows("DrilldownMember({@R.[World]}, {@R.[World], @R.[Europe]}, RECURSIVE)"),
        "World,Europe,UK,France,Asia"
    );
    assert_eq!(
        rows("DrillupMember({@R.[World], @R.[Europe], @R.[Asia], @R.[Japan]}, {@R.[Asia]})"),
        "World,Europe,Asia"
    );
    assert_eq!(rows("ToggleDrillState({@R.[World], @R.[Europe], @R.[Asia]}, {@R.[World]})"), "World");
    assert_eq!(rows("Ascendants(@R.[Japan])"), "Japan,Asia,World");
}

/// Sums over sets of two dimensions, and by the current member.
#[test]
fn m63_sums_by_the_current_member() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @F.[Tot] AS Sum({@R.[UK], @R.[France]} * {@M.[Jan], @M.[Feb]}, @F.[Units]) \
            MEMBER @F.[W] AS Sum(@LEAVES, @F.[Units] * @R.CurrentMember.Properties('Factor', TYPED)) \
            MEMBER @F.[NotUK] AS Sum(Filter(@LEAVES, @R.CurrentMember.Name <> 'UK'), @F.[Units]) \
            MEMBER @F.[Best] AS TopCount(@LEAVES, 1, @F.[Units]).Item(0).Item(0).Name \
            SELECT {@F.[Tot], @F.[W], @F.[NotUK], @F.[Best]} ON 0 FROM [Sales] WHERE (@M.[Jan], @R.[Hollow])"),
    );
    assert_eq!(v, ["19", "32", "4", "'UK'"]);
}

/// NULL, a simple CASE, logic and arithmetic.
#[test]
fn m64_values() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @F.[N1] AS IIF(@F.[Units] > 5, NULL, @F.[Units]) \
            MEMBER @F.[Cs] AS CASE @R.CurrentMember.Name WHEN 'UK' THEN 1 WHEN 'France' THEN 2 ELSE 3 END \
            MEMBER @F.[L1] AS IIF(1 > 0 XOR 2 > 1, 1, 2) \
            MEMBER @F.[L2] AS IIF(NOT (1 > 0) OR 2 > 1 AND 1 = 1, 1, 2) \
            MEMBER @F.[Ar] AS (2 + 3) * 4 - 10 / 4 \
            MEMBER @F.[T] AS Mid('abcdef', 2, 3) + Right('abc', 2) + LCase('Q') \
            MEMBER @F.[Feb] AS (@M.[Feb], @F.[Units]) \
            SELECT {@F.[N1], @F.[Cs], @F.[L1], @F.[L2], @F.[Ar], @F.[T], @F.[Feb]} ON 0, @LEAVES ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(
        v,
        [
            "null", "1", "2", "1", "17.5", "'bcdbcq'", "5", // UK
            "4", "2", "2", "1", "17.5", "'bcdbcq'", "null", // France
            "null", "3", "2", "1", "17.5", "'bcdbcq'", "null", // Japan
        ]
    );
}

/// Items of tuples, Extract, and three axes by name.
#[test]
fn m65_tuples_and_axes() {
    let s = shop();
    let db = &s.db;
    let (cols, rows, v) = grid(
        db,
        &q("SELECT {{(@R.[UK], @M.[Feb])}.Item(0).Item(1)} ON 0, \
            Extract({(@R.[UK], @M.[Jan]), (@R.[France], @M.[Jan])}, @R) ON 1 FROM [Sales] WHERE (@F.[Units])"),
    );
    assert_eq!((cols, rows, v), (strs(&["Feb"]), strs(&["UK", "France"]), strs(&["5", "null"])));
    let r =
        run(db, &q("SELECT {@F.[Units]} ON COLUMNS, {@R.[UK]} ON ROWS, {@M.[Jan], @M.[Feb]} ON PAGES FROM [Sales]"));
    assert_eq!(values(&r), ["10", "5"]);
    let r = run(
        db,
        &q("SELECT {@M.[Jan], @M.[Feb]} ON AXIS(1), {@F.[Units], @F.[Price]} ON AXIS(0) FROM [Sales] WHERE (@R.[UK])"),
    );
    assert_eq!(values(&r), ["10", "2", "5", "3"]);
}

/// Two calculated members of one name, in two hierarchies.
#[test]
fn m67_one_name_in_two_hierarchies() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @R.[X] AS @R.[UK] * 2 MEMBER @F.[X] AS @F.[Units] + 1 \
            SELECT {@F.[Units], @F.[X]} ON 0, {@R.[X], @R.[France]} ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(v, ["20", "22", "4", "5"]);
}

/// Filter and Order in the slicer's context, by tuples with calculated
/// members and by text.
#[test]
fn m70_filter_and_order_in_context() {
    let s = shop();
    let db = &s.db;
    let rows = |set: &str, month: &str| {
        let r = run(
            db,
            &q(&format!(
                "WITH MEMBER @M.[H] AS @M.[Jan] + @M.[Feb] MEMBER @F.[U2] AS @F.[Units] * 2, SOLVE_ORDER = 1 \
                 SELECT {{@F.[Price]}} ON 0, {set} ON 1 FROM [Sales] WHERE (@M.[{month}])"
            )),
        );
        names(&r, 1).join(",")
    };
    assert_eq!(rows("Filter(@LEAVES, @F.[Units] > 4)", "Feb"), "UK");
    assert_eq!(rows("Filter(@LEAVES, @F.[Units] > 3)", "Jan"), "UK,France");
    assert_eq!(rows("Filter(@LEAVES, (@M.[H], @F.[U2]) > 10)", "Mar"), "UK");
    assert_eq!(rows("Filter(@LEAVES, (@M.[H], @F.[U2]) > 10 OR @F.[Units] = 7)", "Mar"), "UK,Japan");
    assert_eq!(rows("Order(@LEAVES, @R.CurrentMember.Properties('Currency'), BASC)", "Jan"), "France,UK,Japan");
    assert_eq!(rows("Order(@LEAVES, @R.CurrentMember.Name, BDESC)", "Jan"), "UK,Japan,France");
    assert_eq!(rows("Order(@LEAVES, (@M.[H], @F.[U2]), BDESC)", "Mar"), "UK,France,Japan");
    assert_eq!(rows("Head(@LEAVES)", "Jan"), "UK");
    assert_eq!(rows("Tail(@LEAVES)", "Jan"), "Japan");
    assert_eq!(rows("Subset(@LEAVES, 1)", "Jan"), "France,Japan");
    assert_eq!(rows("{@R.[UK], @R.[UK]}", "Jan"), "UK,UK");
    assert_eq!(rows("Union({@R.[UK]}, {@R.[UK]}, ALL)", "Jan"), "UK,UK");
    assert_eq!(rows("Union({@R.[UK]}, {@R.[UK]})", "Jan"), "UK");
    assert_eq!(
        rows(concat!(name_prefix!(), "FilterByLevel({", name_prefix!(), "SubsetAll(@B)}, 1)"), "Jan"),
        "Big,Small"
    );
    assert_eq!(rows(concat!("{", name_prefix!(), "SubsetAll(@B)}"), "Jan"), "All Sizes,Big,Small,UK,Japan,France");
}

/// The name of the current member where it is a calculated member of the
/// slicer.
#[test]
fn m80_the_current_member_is_a_calculated_one() {
    let s = shop();
    let (_, _, v) = grid(
        &s.db,
        &q("WITH MEMBER @M.[H] AS @M.[Jan] + @M.[Feb] MEMBER @F.[Nm] AS @M.CurrentMember.Name, SOLVE_ORDER = 1 \
            MEMBER @F.[Lv] AS IIF(@M.CurrentMember IS @M.[H], 'is', 'not'), SOLVE_ORDER = 1 \
            SELECT {@F.[Nm], @F.[Lv], @F.[Units]} ON 0 FROM [Sales] WHERE (@M.[H], @R.[UK])"),
    );
    assert_eq!(v, ["'H'", "'is'", "15"]);
}

// ---------------------------------------------------------------------
// Totals kept up to date, larger grids, limits
// ---------------------------------------------------------------------

/// 400 items under `Total` and under `Odd Less Even` (even items weigh
/// -1), with nine rule measures; the stored values are kept here beside
/// the cube, so every rule can be worked out without it.
struct Big {
    _dir: tempfile::TempDir,
    db: Arc<Database>,
    units: Vec<f64>,
    price: Vec<f64>,
    kept: Vec<f64>,
    aux: Vec<f64>,
}

const BIG_RULES: &str = "['R1'] = N: ['Units'] * ['Price'];\n\
    ['R2'] = N: IF(['Units'] > 3, STET, ['Units']);\n\
    ['R3'] = N: IF(['Price'] = 0, CONTINUE, ['Price']);\n\
    ['R3'] = N: 7;\n\
    ['R4'] = N: IF(!Item @= 'i5' % ATTRN('Item', !Item, 'W') > 1, ['Units'] + 1, 0);\n\
    ['R5'] = N: DB('Aux', !Item, 'f') * ['Units'] + ['R1'];\n\
    ['R6'] = N: MAX(['Units'], ['Price']) - MIN(['Units'], ['Price']);\n\
    ['R7'] = N: ['Total', 'Units'] \\ 100 + ['Units'];\n\
    ['R8'] = N: IF(['Units'] > 0 & ['Price'] > 0, ['R1'] \\ ['Units'], -1);\n\
    ['R9'] = N: IF(DB('Big', !Item, 'R3') = 7, ['R2'], ['R6'] * -1);\n";

const BIG_MEASURES: [&str; 9] = ["R1", "R2", "R3", "R4", "R5", "R6", "R7", "R8", "R9"];

impl Big {
    fn new(n: usize) -> Big {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("Big", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        let mut ops = vec![
            Op::CreateDimension { name: "Item".into() },
            Op::CreateDimension { name: "Fig".into() },
            Op::CreateDimension { name: "F".into() },
        ];
        ops.push(add("Item", "", "Total", C));
        ops.push(add("Item", "", "Odd Less Even", C));
        ops.push(Op::AddAttribute { dimension: "Item".into(), name: "W".into(), kind: AttributeKind::Numeric });
        for i in 0..n {
            let name = format!("i{i}");
            ops.push(add("Item", "", &name, N));
            ops.push(edge("Item", "", "Total", &name, 1.0));
            ops.push(edge("Item", "", "Odd Less Even", &name, if i % 2 == 0 { -1.0 } else { 1.0 }));
            ops.push(attr("Item", &name, "W", AttrValue::Number((i % 3) as f64)));
        }
        for m in ["Units", "Price"].iter().chain(BIG_MEASURES.iter()) {
            ops.push(add("Fig", "", m, N));
        }
        ops.push(add("F", "", "f", N));
        ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["Item".into(), "Fig".into()] });
        ops.push(Op::CreateCube { name: "Aux".into(), dimensions: vec!["Item".into(), "F".into()] });
        db.execute(ops).unwrap();
        let big = Big {
            _dir: dir,
            db,
            units: (0..n).map(|i| (i % 7) as f64).collect(),
            price: (0..n).map(|i| if !i.is_multiple_of(3) { (i % 5 + 1) as f64 } else { 0.0 }).collect(),
            kept: (0..n).map(|i| if i.is_multiple_of(10) { 500.0 } else { 0.0 }).collect(),
            aux: (0..n).map(|i| if i.is_multiple_of(8) { 0.5 } else { 0.0 }).collect(),
        };
        for i in 0..n {
            let name = format!("i{i}");
            for (cube, fig, v) in [
                ("Big", "Units", big.units[i]),
                ("Big", "Price", big.price[i]),
                ("Big", "R2", big.kept[i]),
                ("Aux", "f", big.aux[i]),
            ] {
                if v != 0.0 {
                    put(&big.db, cube, &[&name, fig], v);
                }
            }
        }
        rules(&big.db, "Big", BIG_RULES);
        big
    }

    /// What the rules give at an item, worked out from the stored values.
    fn value(&self, m: &str, i: usize) -> f64 {
        let (u, p) = (self.units[i], self.price[i]);
        match m {
            "R1" => u * p,
            "R2" => {
                if u > 3.0 {
                    self.kept[i]
                } else {
                    u
                }
            }
            "R3" => {
                if p == 0.0 {
                    7.0
                } else {
                    p
                }
            }
            "R4" => {
                if i == 5 || (i % 3) as f64 > 1.0 {
                    u + 1.0
                } else {
                    0.0
                }
            }
            "R5" => self.aux[i] * u + u * p,
            "R6" => u.max(p) - u.min(p),
            "R7" => self.units.iter().sum::<f64>() / 100.0 + u,
            "R8" => {
                if u > 0.0 && p > 0.0 {
                    u * p / u
                } else {
                    -1.0
                }
            }
            "R9" => {
                if self.value("R3", i) == 7.0 {
                    self.value("R2", i)
                } else {
                    -self.value("R6", i)
                }
            }
            _ => unreachable!(),
        }
    }

    fn total(&self, m: &str) -> f64 {
        (0..self.units.len()).map(|i| self.value(m, i)).sum()
    }

    fn net(&self, m: &str) -> f64 {
        (0..self.units.len()).map(|i| if i % 2 == 0 { -self.value(m, i) } else { self.value(m, i) }).sum()
    }

    /// The totals of some measures, read cell by cell and as a grid,
    /// against the arithmetic.
    fn check(&self, measures: &[&str], when: &str, wrong: &mut Vec<String>) {
        for m in measures {
            for (e, want) in [("Total", self.total(m)), ("Odd Less Even", self.net(m))] {
                let got = num(&self.db, "Big", &[e, m]);
                if (got - want).abs() > 1e-6 {
                    wrong.push(format!("{when}: {e} {m}: {got}, not {want}"));
                }
            }
        }
        let cols: Vec<String> = measures.iter().map(|m| format!("[Fig].[Fig].[{m}]")).collect();
        let r = run(
            &self.db,
            &format!(
                "SELECT {{{}}} ON 0, {{[Item].[Item].[Total], [Item].[Item].[Odd Less Even]}} ON 1 FROM [Big]",
                cols.join(", ")
            ),
        );
        for (k, m) in measures.iter().enumerate() {
            for (row, want) in [(0, self.total(m)), (1, self.net(m))] {
                let c = r.cells.at(row * measures.len() + k);
                let got = if c.is_null { 0.0 } else { c.value.as_number().unwrap() };
                if (got - want).abs() > 1e-6 {
                    wrong.push(format!("{when}: grid row {row} {m}: {got}, not {want}"));
                }
            }
        }
    }
}

/// Totals read, then cells written one at a time (units, prices, values
/// under a rule that lets them through, a factor in another cube), the
/// totals read again after each: what is kept between reads must stay
/// what the leaves add up to.
#[test]
fn c11_totals_follow_writes() {
    let mut big = Big::new(400);
    let mut wrong = Vec::new();
    big.check(&BIG_MEASURES, "at first", &mut wrong);
    let mut seed = 12345u64;
    let mut next = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize
    };
    for step in 0..150 {
        let i = next() % 400;
        let v = (next() % 10) as f64;
        let name = format!("i{i}");
        match next() % 4 {
            1 => {
                put(&big.db, "Big", &[&name, "Price"], v);
                big.price[i] = v;
            }
            2 if big.units[i] > 3.0 => {
                put(&big.db, "Big", &[&name, "R2"], v * 100.0);
                big.kept[i] = v * 100.0;
            }
            3 => {
                put(&big.db, "Aux", &[&name, "f"], v / 2.0);
                big.aux[i] = v / 2.0;
            }
            _ => {
                put(&big.db, "Big", &[&name, "Units"], v);
                big.units[i] = v;
            }
        }
        let when = format!("after write {step} at {name}");
        if step % 10 == 9 {
            big.check(&BIG_MEASURES, &when, &mut wrong);
        } else {
            let pick = [BIG_MEASURES[step % 9], BIG_MEASURES[(step * 4 + 1) % 9]];
            big.check(&pick, &when, &mut wrong);
        }
        for m in BIG_MEASURES {
            let got = num(&big.db, "Big", &[&name, m]);
            if (got - big.value(m, i)).abs() > 1e-9 {
                wrong.push(format!("{when}: {name} {m}: {got}, not {}", big.value(m, i)));
            }
        }
        if wrong.len() > 20 {
            break;
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Zero suppression of the same model follows the writes too.
#[test]
fn z42_suppression_of_rule_values_follows_writes() {
    let mut big = Big::new(400);
    let leaves = concat!("{", name_prefix!(), "FilterByLevel(", name_prefix!(), "SubsetAll([Item].[Item]), 0)}");
    let mut seed = 777u64;
    let mut next = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize
    };
    for step in 0..12 {
        for m in ["R1", "R2", "R5", "R8", "R9"] {
            let mut want_rows = Vec::new();
            let mut want = Vec::new();
            for i in 0..400 {
                if big.value(m, i) != 0.0 {
                    want_rows.push(format!("i{i}"));
                    want.push(show(big.value(m, i)));
                }
            }
            let (_, rows, v) =
                grid(&big.db, &format!("SELECT {{[Fig].[Fig].[{m}]}} ON 0, NON EMPTY {leaves} ON 1 FROM [Big]"));
            assert_eq!(rows, want_rows, "{m} at step {step}");
            assert_eq!(v, want, "{m} at step {step}");
        }
        for _ in 0..25 {
            let i = next() % 400;
            let name = format!("i{i}");
            // Mostly zeros: rows must go as well as come.
            let v = if next() % 3 == 0 { (next() % 9 + 1) as f64 } else { 0.0 };
            if next() % 2 == 0 {
                put(&big.db, "Big", &[&name, "Units"], v);
                big.units[i] = v;
            } else {
                put(&big.db, "Big", &[&name, "Price"], v);
                big.price[i] = v;
            }
        }
    }
}

/// Suppressed rows of the small model come and go with writes and with
/// the rules.
#[test]
fn z40_suppression_follows_writes_and_rules() {
    let s = shop();
    rules(&s.db, "Sales", REVENUE);
    let db = &s.db;
    let by_leaf =
        q("SELECT {@F.[Revenue]} ON 0, NON EMPTY @LEAVES * {@M.[Jan], @M.[Feb], @M.[Mar], @M.[Apr]} ON 1 FROM [Sales]");
    let by_total =
        q("SELECT {@F.[Revenue]} ON 0, NON EMPTY {@R.[World], @R.[Europe], @R.[Asia], @R.[Net]} ON 1 FROM [Sales] WHERE (@M.[Year])");
    let (_, rows, v) = grid(db, &by_leaf);
    assert_eq!((rows, v), (strs(&["UK|Jan", "UK|Feb", "France|Jan", "Japan|Mar"]), strs(&["20", "15", "20", "7"])));
    put(db, "Sales", &["UK", "Jan", "Price"], 0.0);
    let (_, rows, _) = grid(db, &by_leaf);
    assert_eq!(rows, ["UK|Feb", "France|Jan", "Japan|Mar"]);
    put(db, "Sales", &["Japan", "Apr", "Units"], 2.0);
    put(db, "Sales", &["Japan", "Apr", "Price"], 3.0);
    let (_, rows, _) = grid(db, &by_leaf);
    assert_eq!(rows, ["UK|Feb", "France|Jan", "Japan|Mar", "Japan|Apr"]);
    // Net: UK 15 - France 20.
    let (_, rows, v) = grid(db, &by_total);
    assert_eq!((rows, v), (strs(&["World", "Europe", "Asia", "Net"]), strs(&["48", "35", "13", "-5"])));
    put(db, "Sales", &["France", "Jan", "Units"], 0.0);
    let (_, rows, v) = grid(db, &by_leaf);
    assert_eq!((rows, v), (strs(&["UK|Feb", "Japan|Mar", "Japan|Apr"]), strs(&["15", "7", "6"])));
    let (_, rows, v) = grid(db, &by_total);
    assert_eq!((rows, v), (strs(&["World", "Europe", "Asia", "Net"]), strs(&["28", "15", "13", "15"])));
    // France sells 3 at the UK's February revenue per unit of 5: Net cancels.
    put(db, "Sales", &["France", "Feb", "Units"], 3.0);
    put(db, "Sales", &["France", "Feb", "Price"], 5.0);
    let (_, rows, _) = grid(db, &by_total);
    assert_eq!(rows, ["World", "Europe", "Asia"]);
    db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: None }]).unwrap();
    let (_, rows, _) = grid(db, &by_leaf);
    assert_eq!(rows, Vec::<String>::new());
    let (_, rows, _) = grid(db, &by_total);
    assert_eq!(rows, Vec::<String>::new());
    rules(db, "Sales", REVENUE);
    let (_, rows, v) = grid(db, &by_leaf);
    assert_eq!((rows, v), (strs(&["UK|Feb", "France|Feb", "Japan|Mar", "Japan|Apr"]), strs(&["15", "15", "7", "6"])));
}

/// 120 items by 120 sites (see `z24`): the cube, and its figures here.
struct Yard {
    _dir: tempfile::TempDir,
    db: Arc<Database>,
}

const YARD: usize = 120;

fn yard_units(i: usize, j: usize) -> f64 {
    if (i * 7 + j * 13).is_multiple_of(97) {
        ((i + j) % 9 + 1) as f64
    } else {
        0.0
    }
}

fn yard_price(i: usize) -> f64 {
    if i.is_multiple_of(2) {
        (i % 4 + 1) as f64
    } else {
        0.0
    }
}

fn yard_flag(i: usize, j: usize) -> f64 {
    if i % 40 == 3 && j % 60 == 7 {
        1.0
    } else {
        0.0
    }
}

fn yard() -> Yard {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Yard", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let n = YARD;
    let mut ops = vec![
        Op::CreateDimension { name: "Item".into() },
        Op::CreateDimension { name: "Site".into() },
        Op::CreateDimension { name: "Fig".into() },
        Op::CreateDimension { name: "P".into() },
    ];
    ops.push(add("Item", "", "All Items", C));
    ops.push(add("Site", "", "All Sites", C));
    ops.push(Op::AddAttribute { dimension: "Item".into(), name: "Kind".into(), kind: AttributeKind::String });
    ops.push(Op::AddAttribute { dimension: "Site".into(), name: "Zone".into(), kind: AttributeKind::String });
    for i in 0..n {
        ops.push(add("Item", "", &format!("it{i}"), N));
        ops.push(edge("Item", "", "All Items", &format!("it{i}"), 1.0));
        ops.push(add("Site", "", &format!("s{i}"), N));
        ops.push(edge("Site", "", "All Sites", &format!("s{i}"), 1.0));
        if i % 40 == 3 {
            ops.push(attr("Item", &format!("it{i}"), "Kind", AttrValue::Text("x".into())));
        }
        if i % 60 == 7 {
            ops.push(attr("Site", &format!("s{i}"), "Zone", AttrValue::Text("z".into())));
        }
    }
    for f in ["Units", "Rev", "Flag", "Mix"] {
        ops.push(add("Fig", "", f, N));
    }
    ops.push(add("P", "", "p", N));
    ops.push(Op::CreateCube { name: "Yard".into(), dimensions: vec!["Item".into(), "Site".into(), "Fig".into()] });
    ops.push(Op::CreateCube { name: "Px".into(), dimensions: vec!["Item".into(), "P".into()] });
    db.execute(ops).unwrap();
    for i in 0..n {
        if yard_price(i) != 0.0 {
            put(&db, "Px", &[&format!("it{i}"), "p"], yard_price(i));
        }
        for j in 0..n {
            if yard_units(i, j) != 0.0 {
                put(&db, "Yard", &[&format!("it{i}"), &format!("s{j}"), "Units"], yard_units(i, j));
            }
        }
    }
    rules(
        &db,
        "Yard",
        "['Rev'] = N: ['Units'] * DB('Px', !Item, 'p');\n\
         ['Flag'] = N: IF(ATTRS('Item', !Item, 'Kind') @= 'x' & ATTRS('Site', !Site, 'Zone') @= 'z', 1, 0);\n\
         ['Mix'] = N: ['Rev'] + ['Flag'] * 100;\n",
    );
    Yard { _dir: dir, db }
}

/// Calculated columns over a suppressed crossjoin of 14,400 tuples: the
/// rows are those where the formula has a value, whichever cells it reads.
#[test]
fn z41_calculated_columns_over_a_sparse_crossjoin() {
    let y = yard();
    let db = &y.db;
    let rev = |i: usize, j: usize| yard_units(i, j) * yard_price(i);
    let f = "[Fig].[Fig]";
    let leaves = concat!(
        "{",
        name_prefix!(),
        "FilterByLevel(",
        name_prefix!(),
        "SubsetAll([Item].[Item]), 0)} * {",
        name_prefix!(),
        "FilterByLevel(",
        name_prefix!(),
        "SubsetAll([Site].[Site]), 0)}"
    );
    let r2 = |i: usize, j: usize| rev(i, j) * 2.0;
    let d = |i: usize, j: usize| rev(i, j) - yard_units(i, j);
    let qq = |i: usize, j: usize| if rev(i, j) != 0.0 { yard_units(i, j) / rev(i, j) } else { 0.0 };
    let iif = |i: usize, j: usize| if yard_flag(i, j) == 1.0 { 7.0 } else { rev(i, j) };
    let both = |i: usize, j: usize| if yard_flag(i, j) == 1.0 || rev(i, j) > 6.0 { 1.0 } else { 0.0 };
    let shapes: [(&str, String, &dyn Fn(usize, usize) -> f64); 5] = [
        ("R2", format!("{f}.[Rev] * 2"), &r2),
        ("D", format!("{f}.[Rev] - {f}.[Units]"), &d),
        ("Q", format!("{f}.[Units] / {f}.[Rev]"), &qq),
        ("I", format!("IIF({f}.[Flag] = 1, 7, {f}.[Rev])"), &iif),
        ("B", format!("IIF({f}.[Flag] = 1 OR {f}.[Rev] > 6, 1, 0)"), &both),
    ];
    for (name, formula, value) in shapes {
        let mut want_rows = Vec::new();
        let mut want = Vec::new();
        for i in 0..YARD {
            for j in 0..YARD {
                if value(i, j) != 0.0 {
                    want_rows.push(format!("it{i}|s{j}"));
                    want.push(show(value(i, j)));
                }
            }
        }
        assert!(!want.is_empty(), "{name}");
        let (_, rows, v) = grid(
            db,
            &format!("WITH MEMBER {f}.[{name}] AS {formula} SELECT {{{f}.[{name}]}} ON 0, NON EMPTY {leaves} ON 1 FROM [Yard]"),
        );
        assert_eq!(rows, want_rows, "{name}");
        assert_eq!(v, want, "{name}");
    }
    // A calculated member of the items on the suppressed axis.
    let pair = |fig: &dyn Fn(usize, usize) -> f64, j: usize| fig(3, j) + fig(43, j);
    let figures: [(&str, &dyn Fn(usize, usize) -> f64); 3] =
        [("Units", &yard_units), ("Flag", &yard_flag), ("Rev", &rev)];
    for (fig, value) in figures {
        let mut want_rows = Vec::new();
        let mut want = Vec::new();
        for j in 0..YARD {
            if pair(value, j) != 0.0 {
                want_rows.push(format!("Pair|s{j}"));
                want.push(show(pair(value, j)));
            }
        }
        let (_, rows, v) = grid(
            db,
            &format!(
                "WITH MEMBER [Item].[Item].[Pair] AS [Item].[Item].[it3] + [Item].[Item].[it43] \
                 SELECT {{{f}.[{fig}]}} ON 0, \
                 NON EMPTY {{[Item].[Item].[Pair]}} * {{{NAME_PREFIX}FilterByLevel({NAME_PREFIX}SubsetAll([Site].[Site]), 0)}} ON 1 FROM [Yard]"
            ),
        );
        assert_eq!(rows, want_rows, "Pair {fig}");
        assert_eq!(v, want, "Pair {fig}");
    }
}

/// STET and CONTINUE reached inside an expression end the statement.
#[test]
fn r61_stet_and_continue_inside_an_expression() {
    let s = shop();
    rules(
        &s.db,
        "Sales",
        "['Cost'] = N: 1 + IF(['Units'] > 5, STET, 0);\n\
         ['Flat'] = N: DB('Sales', IF(!Region @= 'UK', CONTINUE, !Region), !Month, 'Units') * 2;\n\
         ['Flat'] = N: 100;\n",
    );
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "Cost"), 8.0, "the stored value");
    assert_eq!(sales(db, "France", "Jan", "Cost"), 1.0);
    assert_eq!(sales(db, "Japan", "Mar", "Cost"), 7.0);
    assert_eq!(sales(db, "World", "Year", "Cost"), 25.0, "8 + 7 + 10 leaves of 1");
    assert_eq!(sales(db, "UK", "Feb", "Flat"), 100.0);
    assert_eq!(sales(db, "France", "Jan", "Flat"), 8.0);
    assert_eq!(sales(db, "World", "Year", "Flat"), 422.0, "400 + 8 + 14");
}

/// Twenty statements (indexed by element): the first whose area holds a
/// cell still decides.
#[test]
fn r62_many_statements_in_order() {
    let s = shop();
    let mut text = String::new();
    let mut k = 0;
    for r in ["UK", "France"] {
        for m in ["Jan", "Feb", "Mar", "Apr"] {
            k += 1;
            text.push_str(&format!("['Flat', '{r}', '{m}'] = N: {k};\n"));
        }
    }
    text.push_str(
        "['Flat', 'UK'] = N: 50;\n\
         ['Flat', 'Japan'] = N: IF(!Month @= 'Mar', CONTINUE, 60);\n\
         ['Flat', 'Mar'] = N: 70;\n\
         ['B', 'Jan'] = N: 1;\n['B', 'Feb'] = N: 2;\n['B', 'Mar'] = N: 3;\n['B', 'Apr'] = N: 4;\n\
         ['C1', 'UK'] = N: 1;\n['C1', 'France'] = N: 2;\n['C1', 'Japan'] = N: 3;\n\
         ['D1', 'Jan', 'UK'] = N: 9;\n\
         ['Flat'] = N: 90;\n\
         ['D1'] = N: ['Flat'] + ['B'];\n",
    );
    rules(&s.db, "Sales", &text);
    let db = &s.db;
    // Flat: UK 1, 2, 3, 4; France 5, 6, 7, 8; Japan 60, 60, 70, 60.
    assert_eq!(sales(db, "UK", "Mar", "Flat"), 3.0);
    assert_eq!(sales(db, "Japan", "Mar", "Flat"), 70.0);
    assert_eq!(sales(db, "Japan", "Apr", "Flat"), 60.0);
    assert_eq!(sales(db, "World", "Year", "Flat"), 286.0, "10 + 26 + 250");
    assert_eq!(sales(db, "Europe", "Q1", "Flat"), 24.0);
    assert_eq!(sales(db, "Net", "Year", "Flat"), -16.0);
    assert_eq!(sales(db, "Half", "Mar", "Flat"), 141.5, "0.5 * 3 + 2 * 70");
    assert_eq!(sales(db, "World", "Year", "B"), 30.0);
    assert_eq!(sales(db, "World", "Year", "C1"), 24.0);
    // D1: UK 9, 4, 6, 8; France 6, 8, 10, 12; Japan 61, 62, 73, 64.
    assert_eq!(sales(db, "UK", "Jan", "D1"), 9.0);
    assert_eq!(sales(db, "World", "Year", "D1"), 323.0, "27 + 36 + 260");
    assert_eq!(sales(db, "Nought", "Q1", "D1"), 196.0, "Japan: 61 + 62 + 73");
}

/// An attribute read through its cube, in a rule and in a query.
#[test]
fn r63_the_attribute_cube() {
    let s = shop();
    rules(&s.db, "Sales", "['A'] = N: DB('}ElementAttributes_Region', !Region, 'Factor') * ['Units'];\n");
    let db = &s.db;
    assert_eq!(sales(db, "UK", "Jan", "A"), 20.0);
    assert_eq!(sales(db, "World", "Year", "A"), 42.0, "15 * 2 + 4 * 3");
    db.execute(vec![attr("Region", "Japan", "Factor", AttrValue::Number(10.0))]).unwrap();
    assert_eq!(sales(db, "World", "Year", "A"), 112.0);
    let (_, _, v) = grid(
        db,
        &q("WITH MEMBER @F.[Fac] AS [}ElementAttributes_Region].([}ElementAttributes_Region].[Factor]) \
            MEMBER @F.[W] AS @F.[Units] * @F.[Fac] \
            SELECT {@F.[Fac], @F.[W], @F.[A]} ON 0, @LEAVES ON 1 FROM [Sales] WHERE (@M.[Jan])"),
    );
    assert_eq!(v, ["2", "20", "20", "3", "12", "12", "10", "null", "null"]);
}

/// Sixty periods, each holding its number.
fn run_of_sixty() -> Shop {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Run", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "T".into() }, Op::CreateDimension { name: "Fig".into() }];
    ops.push(add("T", "", "All T", C));
    for k in 1..=60 {
        ops.push(add("T", "", &format!("t{k:02}"), N));
        ops.push(edge("T", "", "All T", &format!("t{k:02}"), 1.0));
    }
    ops.push(add("Fig", "", "v", N));
    ops.push(Op::CreateCube { name: "Run".into(), dimensions: vec!["T".into(), "Fig".into()] });
    db.execute(ops).unwrap();
    for k in 1..=60 {
        put(&db, "Run", &[&format!("t{k:02}"), "v"], k as f64);
    }
    Shop { _dir: dir, db }
}

/// A running total over sixty periods, by a range.
#[test]
fn m18c_a_running_total_over_sixty_periods_by_range() {
    let s = run_of_sixty();
    let r = run(
        &s.db,
        "WITH MEMBER [Fig].[Fig].[Cum] AS Sum({[T].[T].[t01] : [T].[T].CurrentMember}, [Fig].[Fig].[v]) \
         SELECT {[Fig].[Fig].[Cum]} ON 0, {[T].[T].[t60], [T].[T].[t40], [T].[T].[t03]} ON 1 FROM [Run]",
    );
    // k (k + 1) / 2.
    assert_eq!(values(&r), ["1830", "820", "6"]);
}

/// The same by a member that reads itself at the period before (the
/// reference server answers this form; checked there over three periods).
#[test]
fn m18b_a_running_total_over_sixty_periods_by_itself() {
    let s = run_of_sixty();
    let r = run(
        &s.db,
        "WITH MEMBER [Fig].[Fig].[Cum] AS [Fig].[Fig].[v] + \
           IIF([T].[T].CurrentMember IS [T].[T].[t01], 0, ([Fig].[Fig].[Cum], [T].[T].CurrentMember.PrevMember)) \
         SELECT {[Fig].[Fig].[Cum]} ON 0, {[T].[T].[t60]} ON 1 FROM [Run]",
    );
    // (Asked for alone: beside t03 and t40 the total is reached in steps of fewer than 40.)
    assert_eq!(values(&r), ["1830"]);
}

/// Sixty calculated members, each built on the one before.
#[test]
fn m43c_sixty_calculated_members_on_each_other() {
    let s = shop();
    let mut with = String::from("WITH MEMBER @F.[k0] AS @F.[Units] ");
    for i in 1..=60 {
        with.push_str(&format!("MEMBER @F.[k{i}] AS @F.[k{}] + 1 ", i - 1));
    }
    let r = run(&s.db, &q(&format!("{with} SELECT {{@F.[k60]}} ON 0 FROM [Sales] WHERE (@R.[UK], @M.[Jan])")));
    assert_eq!(values(&r), ["70"]);
}

/// Sets of tuples through the set functions.
#[test]
fn m99_sets_of_tuples() {
    let s = shop();
    let db = &s.db;
    let rows = |set: &str| {
        let r = run(
            db,
            &q(&format!(
                "WITH MEMBER @M.[H] AS @M.[Jan] + @M.[Feb] SET [TS] AS {{(@R.[UK], @M.[Jan]), (@R.[France], @M.[Jan])}} \
                 SELECT {{@F.[Units]}} ON 0, {set} ON 1 FROM [Sales]"
            )),
        );
        names(&r, 1).join(",")
    };
    let three = "@LEAVES * {@M.[Jan], @M.[Feb], @M.[Mar]}";
    assert_eq!(rows("IIF(1 = 1, {@R.[UK]}, {@R.[France]})"), "UK");
    // (The measures are on the columns: a second set of them on the rows is
    // refused, as the reference server refuses a hierarchy on two axes.)
    let twice = try_run(
        db,
        &q("SELECT {@F.[Units]} ON 0, {(@R.[UK], @M.[Jan])} * {@F.[Price]} ON 1 FROM [Sales]"),
        MdxOptions::default(),
    );
    assert!(twice.unwrap_err().to_string().contains("on more than one axis"));
    assert_eq!(rows("Generate([TS], {(@R.CurrentMember, @M.CurrentMember.NextMember)})"), "UK|Feb,France|Feb");
    assert_eq!(rows("Except([TS], {(@R.[UK], @M.[Jan])})"), "France|Jan");
    assert_eq!(rows("Intersect([TS], {(@R.[France], @M.[Jan]), (@R.[France], @M.[Feb])})"), "France|Jan");
    assert_eq!(rows("Distinct({[TS], [TS]})"), "UK|Jan,France|Jan");
    assert_eq!(
        rows(&format!("Filter({three}, @F.[Units] > 4 AND @M.CurrentMember.Name <> 'Jan')")),
        "UK|Feb,Japan|Mar"
    );
    assert_eq!(rows(&format!("Head(Order({three}, @F.[Units], BDESC), 4)")), "UK|Jan,Japan|Mar,UK|Feb,France|Jan");
    assert_eq!(rows(&format!("TopCount({three}, 2, @F.[Units])")), "UK|Jan,Japan|Mar");
    assert_eq!(rows("Head(@LEAVES * {@M.[Jan], @M.[H]}, 3)"), "UK|Jan,UK|H,France|Jan");
    assert_eq!(rows("NonEmpty(@LEAVES * {@M.[H], @M.[Mar]})"), "UK|H,France|H,Japan|Mar");
    assert_eq!(rows("Extract(Filter(@LEAVES * {@M.[H]}, @F.[Units] > 4), @R)"), "UK");
    let (_, _, v) = grid(
        db,
        &q(&format!(
            "WITH MEMBER @F.[N] AS ({three}).Count MEMBER @F.[Ne] AS Count(Filter({three}, NOT IsEmpty(@F.[Units]))) \
             SELECT {{@F.[N], @F.[Ne]}} ON 0 FROM [Sales] WHERE (@R.[Hollow], @M.[Apr])"
        )),
    );
    assert_eq!(v, ["9", "4"]);
}

/// Calculated members of the slicer's hierarchy built on each other, and
/// a set ranked at such a slicer.
#[test]
fn m92_calculated_slicers_on_each_other() {
    let s = shop();
    let db = &s.db;
    let (_, rows, v) = grid(
        db,
        &q("WITH MEMBER @M.[H] AS @M.[Jan] + @M.[Feb] MEMBER @M.[HH] AS @M.[H] * 2 + @M.[Mar] \
            SET [Top] AS TopCount(@LEAVES, 2, @F.[Units]) \
            SELECT {@F.[Units]} ON 0, [Top] ON 1 FROM [Sales] WHERE (@M.[HH])"),
    );
    // HH: UK 30, France 8, Japan 7.
    assert_eq!(rows, ["UK", "France"]);
    assert_eq!(v, ["30", "8"]);
}

/// A reference that names two elements of one dimension reads the last
/// of them, as on the reference server (checked there: it takes the rule,
/// and the cell is France's), where an area that does is refused.
#[test]
fn r64_a_reference_naming_a_dimension_twice() {
    let s = shop();
    let model = s.db.model();
    let text = "['A'] = N: ['Units', 'UK', 'France'];\n";
    let errors = saltydb_core::rules::check(text, &model, model.cube("Sales").unwrap());
    assert!(errors.is_empty(), "{errors:?}");
    rules(&s.db, "Sales", text);
    assert_eq!(num(&s.db, "Sales", &["UK", "Jan", "A"]), 4.0);
}

/// Text that the source cube's own rules give, looked up by a text rule:
/// its rows are kept however the query is worked out. Two cubes whose text
/// rules read each other end.
#[test]
fn r29c_text_by_the_rules_of_another_cube() {
    let s = shop();
    // Rate: GBP 1.5, EUR 1.25, JPY none: so are the labels.
    rules(&s.db, "Rates", "['Label'] = S: IF(['Rate'] > 1.3, 'strong', IF(['Rate'] > 0, 'weak', ''));\n");
    rules(&s.db, "Sales", "['Note'] = S: DB('Rates', ATTRS('Region', !Region, 'Currency'), 'Label');\n");
    let (_, rows, v) = grid(
        &s.db,
        &q("SELECT {@F.[Note]} ON 0, NON EMPTY {@R.[UK], @R.[France], @R.[Japan], @R.[World]} ON 1 FROM [Sales] WHERE (@M.[Feb])"),
    );
    assert_eq!((rows, v), (vec!["UK".to_string(), "France".into()], vec!["'strong'".to_string(), "'weak'".into()]));
    // A text rule without a bound on its cells: every row has one.
    rules(&s.db, "Rates", "['Label'] = S: !Currency | '!';\n");
    let (_, rows, v) = grid(
        &s.db,
        &q("SELECT {@F.[Note]} ON 0, NON EMPTY {@R.[UK], @R.[France], @R.[Japan]} ON 1 FROM [Sales] WHERE (@M.[Feb])"),
    );
    assert_eq!(rows, ["UK", "France", "Japan"]);
    assert_eq!(v, ["'GBP!'", "'EUR!'", "'JPY!'"]);
}

/// What text a rule gives, and so which rows zero suppression keeps, is
/// the same however the query is worked out: text of names, of attributes,
/// of numbers (a zero is the text 0), of conditions over either, of other
/// text, at leaves and at totals.
#[test]
fn r29d_text_of_every_kind_counts_by_being_text() {
    // In Feb: UK has 5 units, the others none; the tag of UK is 't', the
    // tag stored at World is 'w'.
    let all = ["UK", "France", "Japan", "World"];
    let cases: &[(&str, &[&str], &[&str])] = &[
        ("!Region | '!'", &all, &["'UK!'", "'France!'", "'Japan!'", "'World!'"]),
        ("ATTRS('Region', !Region, 'Currency')", &all[..3], &["'GBP'", "'EUR'", "'JPY'"]),
        ("ATTRS('Region', !Region, 'Currency') | ''", &all[..3], &["'GBP'", "'EUR'", "'JPY'"]),
        ("SUBST(!Region, 1, 1)", &all, &["'U'", "'F'", "'J'", "'W'"]),
        ("IF(!Region @= 'UK', 'a', '')", &all[..1], &["'a'"]),
        ("IF(!Region @= 'World', 'top', '')", &all[3..], &["'top'"]),
        ("IF(!Region @= 'UK', 'a', 'b')", &all, &["'a'", "'b'", "'b'", "'b'"]),
        ("['Units']", &all, &["'5'", "'0'", "'0'", "'5'"]),
        ("['Units'] * 0", &all, &["'0'", "'0'", "'0'", "'0'"]),
        ("0", &all, &["'0'", "'0'", "'0'", "'0'"]),
        ("['Tag']", &["UK", "World"], &["'t'", "'w'"]),
        ("IF(['Units'] > 0, !Region, '')", &["UK", "World"], &["'UK'", "'World'"]),
        ("IF(['Units'] > 0, '', !Region)", &["France", "Japan"], &["'France'", "'Japan'"]),
        ("IF(['Tag'] @= 't', 'tagged', '')", &all[..1], &["'tagged'"]),
        ("IF(['Tag'] @<> '', 'tagged', '')", &["UK", "World"], &["'tagged'", "'tagged'"]),
        ("DB('Sales', !Region, !Month, 'Tag')", &["UK", "World"], &["'t'", "'w'"]),
        ("''", &[], &[]),
    ];
    for (rule, rows, values) in cases {
        let s = shop();
        put_s(&s.db, "Sales", &["UK", "Feb", "Tag"], "t");
        put_s(&s.db, "Sales", &["World", "Feb", "Tag"], "w");
        rules(&s.db, "Sales", &format!("['Note'] = S: {rule};\n"));
        let (_, r, v) = grid(
            &s.db,
            &q("SELECT {@F.[Note]} ON 0, NON EMPTY {@R.[UK], @R.[France], @R.[Japan], @R.[World]} ON 1 FROM [Sales] WHERE (@M.[Feb])"),
        );
        assert_eq!((r.join(","), v.join(",")), (rows.join(","), values.join(",")), "{rule}");
    }
}

/// A member that is the default member of its dimension (the first element
/// where there is no total), named by the query, narrows the cell as any
/// other does; where the query names none, the default narrows nothing.
#[test]
fn m53b_the_default_member_of_a_flat_hierarchy_meets_another() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Flat", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let el = |dimension: &str, hierarchy: &str, name: &str, element_type| Op::AddElement {
        dimension: dimension.into(),
        hierarchy: hierarchy.into(),
        name: name.into(),
        element_type,
    };
    let mut ops = vec![Op::CreateDimension { name: "Draft".into() }];
    for n in ["D1", "D2", "D3"] {
        ops.push(el("Draft", "", n, ElementType::Numeric));
    }
    ops.push(Op::CreateHierarchy { dimension: "Draft".into(), name: "Pairs".into() });
    for n in ["D1", "D2", "D3"] {
        ops.push(el("Draft", "Pairs", n, ElementType::Numeric));
    }
    for (p, kids) in [("First two", ["D1", "D2"]), ("Last two", ["D2", "D3"])] {
        ops.push(el("Draft", "Pairs", p, ElementType::Consolidated));
        for k in kids {
            ops.push(Op::AddEdge {
                dimension: "Draft".into(),
                hierarchy: "Pairs".into(),
                parent: p.into(),
                child: k.into(),
                weight: 1.0,
            });
        }
    }
    ops.push(Op::CreateDimension { name: "Fig".into() });
    ops.push(el("Fig", "", "v", ElementType::Numeric));
    ops.push(Op::CreateCube { name: "Drafts".into(), dimensions: vec!["Draft".into(), "Fig".into()] });
    db.execute(ops).unwrap();
    for (n, v) in [("D1", 1.0), ("D2", 20.0), ("D3", 300.0)] {
        put(&db, "Drafts", &[n, "v"], v);
    }
    let one = |slicer: &str| {
        let r = run(&db, &format!("SELECT {{[Fig].[Fig].[v]}} ON 0 FROM [Drafts] WHERE ({slicer})"));
        values(&r)[0].clone()
    };
    // First two = D1 + D2 = 21, Last two = 320; D1 is the default member.
    assert_eq!(one("[Draft].[Pairs].[Last two]"), "320");
    assert_eq!(one("[Draft].[Draft].[D2], [Draft].[Pairs].[Last two]"), "20");
    assert_eq!(one("[Draft].[Draft].[D1], [Draft].[Pairs].[First two]"), "1");
    assert_eq!(one("[Draft].[Draft].[D1], [Draft].[Pairs].[Last two]"), "null");
    assert_eq!(one("[Draft].[Pairs].[Last two], [Draft].[Draft].[D1]"), "null");
    assert_eq!(one("[Draft].[Draft].[D1]"), "1");
    // On two axes, and from the slicer against an axis.
    let (_, rows, v) = grid(
        &db,
        "SELECT {[Draft].[Draft].[D1], [Draft].[Draft].[D2]} ON 0, \
         NON EMPTY {[Draft].[Pairs].[First two], [Draft].[Pairs].[Last two]} ON 1 FROM [Drafts] WHERE ([Fig].[Fig].[v])",
    );
    assert_eq!(
        (rows, v),
        (vec!["First two".to_string(), "Last two".into()], ["1", "20", "null", "20"].map(String::from).to_vec())
    );
    let (_, rows, v) = grid(
        &db,
        "SELECT {[Fig].[Fig].[v]} ON 0, NON EMPTY {[Draft].[Pairs].[First two], [Draft].[Pairs].[Last two]} ON 1 \
         FROM [Drafts] WHERE ([Draft].[Draft].[D1])",
    );
    assert_eq!((rows, v), (vec!["First two".to_string()], vec!["1".to_string()]));
}

/// The slicer axis lists every member of the WHERE clause, in order, one
/// of another hierarchy of a dimension that is on an axis too, then the
/// default members (checked on the reference server).
#[test]
fn m54_every_member_of_the_where_clause_is_on_the_slicer_axis() {
    let s = shop();
    let last = |text: &str| {
        let r = run(&s.db, &q(text));
        names(&r, r.axes.len() - 1)
    };
    assert_eq!(last("SELECT {@F.[Units]} ON 0 FROM [Sales] WHERE (@B.[Big], @M.[Jan], @R.[UK])"), ["Big|Jan|UK"]);
    assert_eq!(last("SELECT {@R.[UK]} ON 0 FROM [Sales] WHERE (@F.[Units], @B.[Big])"), ["Units|Big|Year"]);
}
