//! Query shapes that reporting clients generate, on a made-up model: sets
//! named in `WITH`, slicers picked out of sets, calculated members layered
//! by solve order, spacer members, subsets, alternate hierarchies, and
//! `NON EMPTY` over all of it. What a query must show is worked out here
//! from single cell reads, independently of the query engine.

use saltydb_core::name_prefix;

use saltydb_core::compat::NAME_PREFIX;

use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::{
    AttrValue, AttributeKind, CellValue, CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Op,
};

const MONTHS: [&str; 12] = ["M01", "M02", "M03", "M04", "M05", "M06", "M07", "M08", "M09", "M10", "M11", "M12"];
const DEPOTS: [&str; 5] = ["D1", "D2", "D3", "D4", "D5"];
const LINES: [&str; 4] = ["Fees", "Sales", "Wages", "Rent"];
const SCENARIOS: [&str; 3] = ["Booked", "Adjusted", "Plan"];

fn add(dim: &str, hier: &str, name: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: dim.into(), hierarchy: hier.into(), name: name.into(), element_type: t }
}

fn edge(dim: &str, hier: &str, p: &str, c: &str, w: f64) -> Op {
    Op::AddEdge { dimension: dim.into(), hierarchy: hier.into(), parent: p.into(), child: c.into(), weight: w }
}

/// The stored amount of a leaf cell (0: none).
fn amount(s: usize, m: usize, d: usize, l: usize) -> f64 {
    let x = (m * 7 + d * 13 + l * 5 + s * 3) % 11;
    if x < 4 {
        0.0
    } else {
        (x * 10) as f64
    }
}

/// Scenario: Reported{Booked, Adjusted}, Plan, Outlook.
/// Month: Year{H1{M01..M06}, H2{M07..M12}}; attributes Label, Sort.
/// Depot: All Depots{North{D1..D3}, South{D4, D5}}; hierarchy By Size:
/// Large{D1, D4}, Small{D2, D3, D5}; attributes Rank, Kind.
/// Line: Result{Income{Fees, Sales}, Costs{Wages, Rent}} (costs count
/// negative in Result). Figure: Amount, Units, Note (text). Cube Orders.
fn db() -> (tempfile::TempDir, Arc<Database>) {
    use ElementType::{Consolidated as C, Numeric as N};
    let dir = tempfile::tempdir().unwrap();
    let mut config = DatabaseConfig::in_dir("Shapes", dir.path());
    config.storage.sync_mode = SyncMode::Never;
    let db = Database::open(config).unwrap();
    let mut ops: Vec<Op> = ["Scenario", "Month", "Depot", "Line", "Figure"]
        .iter()
        .map(|d| Op::CreateDimension { name: (*d).into() })
        .collect();
    ops.push(add("Scenario", "", "Reported", C));
    for s in ["Booked", "Adjusted"] {
        ops.push(add("Scenario", "", s, N));
        ops.push(edge("Scenario", "", "Reported", s, 1.0));
    }
    ops.push(add("Scenario", "", "Plan", N));
    ops.push(add("Scenario", "", "Outlook", N));
    for c in ["Year", "H1", "H2"] {
        ops.push(add("Month", "", c, C));
    }
    ops.push(edge("Month", "", "Year", "H1", 1.0));
    ops.push(edge("Month", "", "Year", "H2", 1.0));
    for (i, m) in MONTHS.iter().enumerate() {
        ops.push(add("Month", "", m, N));
        ops.push(edge("Month", "", if i < 6 { "H1" } else { "H2" }, m, 1.0));
    }
    for c in ["All Depots", "North", "South"] {
        ops.push(add("Depot", "", c, C));
    }
    ops.push(edge("Depot", "", "All Depots", "North", 1.0));
    ops.push(edge("Depot", "", "All Depots", "South", 1.0));
    for (i, d) in DEPOTS.iter().enumerate() {
        ops.push(add("Depot", "", d, N));
        ops.push(edge("Depot", "", if i < 3 { "North" } else { "South" }, d, 1.0));
    }
    ops.push(Op::CreateHierarchy { dimension: "Depot".into(), name: "By Size".into() });
    for (group, members) in [("Large", ["D1", "D4"].as_slice()), ("Small", ["D2", "D3", "D5"].as_slice())] {
        ops.push(add("Depot", "By Size", group, C));
        for d in members {
            ops.push(add("Depot", "By Size", d, N));
            ops.push(edge("Depot", "By Size", group, d, 1.0));
        }
    }
    for c in ["Result", "Income", "Costs"] {
        ops.push(add("Line", "", c, C));
    }
    ops.push(edge("Line", "", "Result", "Income", 1.0));
    ops.push(edge("Line", "", "Result", "Costs", -1.0));
    for (i, l) in LINES.iter().enumerate() {
        ops.push(add("Line", "", l, N));
        ops.push(edge("Line", "", if i < 2 { "Income" } else { "Costs" }, l, 1.0));
    }
    ops.push(add("Figure", "", "Amount", N));
    ops.push(add("Figure", "", "Units", N));
    ops.push(add("Figure", "", "Note", ElementType::String));
    for (dim, name, kind) in [
        ("Month", "Label", AttributeKind::String),
        ("Month", "Sort", AttributeKind::Numeric),
        ("Depot", "Rank", AttributeKind::Numeric),
        ("Depot", "Kind", AttributeKind::String),
    ] {
        ops.push(Op::AddAttribute { dimension: dim.into(), name: name.into(), kind });
    }
    let set = |dim: &str, element: &str, attribute: &str, value: AttrValue| Op::SetAttribute {
        dimension: dim.into(),
        hierarchy: String::new(),
        element: element.into(),
        attribute: attribute.into(),
        value: Some(value),
    };
    for (d, rank, kind) in
        [("D1", 3.0, "own"), ("D2", 1.0, "own"), ("D3", 5.0, "leased"), ("D4", 2.0, "leased"), ("D5", 4.0, "leased")]
    {
        ops.push(set("Depot", d, "Rank", AttrValue::Number(rank)));
        ops.push(set("Depot", d, "Kind", AttrValue::Text(kind.into())));
    }
    for (i, m) in MONTHS.iter().enumerate() {
        ops.push(set("Month", m, "Label", AttrValue::Text(format!("Month {}", i + 1))));
        ops.push(set("Month", m, "Sort", AttrValue::Number((12 - i) as f64)));
    }
    let subset = |dim: &str, name: &str, elements: &[&str], expression: Option<&str>| Op::CreateSubset {
        dimension: dim.into(),
        hierarchy: String::new(),
        name: name.into(),
        expression: expression.map(String::from),
        elements: elements.iter().map(|e| (*e).to_string()).collect(),
    };
    ops.push(subset("Month", "Open Months", &["M03", "M02", "M01"], None));
    ops.push(subset("Month", "Half Two", &[], Some("{[Month].[Month].[H2].Children}")));
    ops.push(subset("Depot", "Watched", &["All Depots", "D1", "D4"], None));
    ops.push(subset("Line", "Shown", &["Result", "Fees", "Rent"], None));
    ops.push(Op::CreateCube {
        name: "Orders".into(),
        dimensions: ["Scenario", "Month", "Depot", "Line", "Figure"].map(String::from).to_vec(),
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Orders").unwrap();
    let mut cells = Vec::new();
    for (s, scenario) in SCENARIOS.iter().enumerate() {
        for (m, month) in MONTHS.iter().enumerate() {
            for (d, depot) in DEPOTS.iter().enumerate() {
                for (l, line) in LINES.iter().enumerate() {
                    let v = amount(s, m, d, l);
                    if v != 0.0 {
                        let coords = model
                            .resolve(
                                cube,
                                &[
                                    (*scenario).into(),
                                    (*month).into(),
                                    (*depot).into(),
                                    (*line).into(),
                                    "Amount".into(),
                                ],
                            )
                            .unwrap();
                        cells.push(CellWrite { coords, value: v.into() });
                    }
                }
            }
        }
    }
    let note = model.resolve(cube, &["Plan".into(), "M02".into(), "D1".into(), "Fees".into(), "Note".into()]).unwrap();
    cells.push(CellWrite { coords: note, value: CellValue::String("checked".into()) });
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Orders".into(), cells }]).unwrap();
    (dir, db)
}

/// One cell, read on its own. `depot` may name its hierarchy (`By Size:Large`).
fn at(db: &Database, scenario: &str, month: &str, depot: &str, line: &str) -> f64 {
    let depot = match depot.split_once(':') {
        Some((h, e)) => ElementSpec::in_hierarchy(h, e),
        None => ElementSpec::new(depot),
    };
    let address = [
        ElementSpec::new(scenario),
        ElementSpec::new(month),
        depot,
        ElementSpec::new(line),
        ElementSpec::new("Amount"),
    ];
    db.read_cell("Orders", &address).unwrap().as_number().unwrap_or(0.0)
}

fn run(db: &Database, q: &str, strict: bool) -> mdx::CellsetResult {
    let model = db.model();
    let query = mdx::parse_query(q).unwrap_or_else(|e| panic!("{e}\n{q}"));
    mdx::execute(&model, &query, MdxOptions { strict_names: strict, ..Default::default() }, &AllowAll)
        .unwrap_or_else(|e| panic!("{e}\n{q}"))
}

fn names(r: &mdx::CellsetResult, axis: usize) -> Vec<String> {
    r.axes[axis].tuples.iter().map(|t| t.iter().map(|m| m.name.to_string()).collect::<Vec<_>>().join("|")).collect()
}

/// The cells as numbers (empty: 0), row by row.
fn grid(r: &mdx::CellsetResult) -> Vec<Vec<f64>> {
    let cols = r.axes[0].tuples.len();
    let values: Vec<f64> =
        r.cells.iter().map(|c| if c.is_null { 0.0 } else { c.value.as_number().unwrap_or(f64::NAN) }).collect();
    if cols == 0 {
        return Vec::new();
    }
    values.chunks(cols).map(<[f64]>::to_vec).collect()
}

/// What `NON EMPTY` on both axes leaves of a grid: the kept row and column
/// labels and their cells.
fn suppress(rows: &[String], cols: &[String], cells: &[Vec<f64>]) -> (Vec<String>, Vec<String>, Vec<Vec<f64>>) {
    let keep_row: Vec<bool> = cells.iter().map(|r| r.iter().any(|v| *v != 0.0)).collect();
    let keep_col: Vec<bool> = (0..cols.len()).map(|c| cells.iter().any(|r| r[c] != 0.0)).collect();
    let pick = |labels: &[String], keep: &[bool]| {
        labels.iter().zip(keep).filter(|(_, k)| **k).map(|(l, _)| l.clone()).collect()
    };
    let kept: Vec<Vec<f64>> = cells
        .iter()
        .zip(&keep_row)
        .filter(|(_, k)| **k)
        .map(|(r, _)| r.iter().zip(&keep_col).filter(|(_, k)| **k).map(|(v, _)| *v).collect())
        .collect();
    (pick(rows, &keep_row), pick(cols, &keep_col), kept)
}

fn close(a: &[Vec<f64>], b: &[Vec<f64>]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| x.len() == y.len() && x.iter().zip(y).all(|(p, q)| (p - q).abs() < 1e-9))
}

/// Rows of an alternate hierarchy ordered by a numeric attribute, crossed
/// with a set of leaves; the slicer is a tuple taken out of a named set.
#[test]
fn ordered_rows_of_an_alternate_hierarchy() {
    let (_d, db) = db();
    let q = concat!(
        "WITH
        SET [w] AS {([Scenario].[Scenario].[Plan], [Figure].[Figure].[Amount])}
        SET [rows] AS Order(
            {[Depot].[By Size].[Large].Children, [Depot].[By Size].[Small].Children},
            [Depot].[By Size].CurrentMember.Properties(\"Rank\", TYPED), BASC)
        SET [lines] AS {{[Line].[Line].[Fees]}, ",
        name_prefix!(),
        "FilterByLevel(Descendants([Line].[Line].[Costs]), 0)}
        SET [cols] AS {[Month].[Month].[H1], [Month].[Month].[H1].Children}
        SELECT NON EMPTY({{[cols]}}) DIMENSION PROPERTIES MEMBER_NAME ON 0,
               NON EMPTY({{[rows] * [lines]}}) DIMENSION PROPERTIES [Depot].[By Size].[Kind], MEMBER_NAME ON 1
        FROM [Orders] WHERE [w].Item(0)"
    );
    let r = run(&db, q, true);
    // By rank: D2 (1), D4 (2), D1 (3), D5 (4), D3 (5).
    let months = ["H1", "M01", "M02", "M03", "M04", "M05", "M06"];
    let (mut rows, mut cells) = (Vec::new(), Vec::new());
    for depot in ["D2", "D4", "D1", "D5", "D3"] {
        for line in ["Fees", "Wages", "Rent"] {
            rows.push(format!("{depot}|{line}"));
            cells.push(months.iter().map(|m| at(&db, "Plan", m, depot, line)).collect::<Vec<f64>>());
        }
    }
    let cols: Vec<String> = months.iter().map(|m| (*m).to_string()).collect();
    let (rows, cols, cells) = suppress(&rows, &cols, &cells);
    assert_eq!(names(&r, 1), rows);
    assert_eq!(names(&r, 0), cols);
    assert!(close(&grid(&r), &cells));
    assert!(rows.len() > 5, "{}", rows.len());
    // The members carry the attributes their axis asked for.
    let first = &r.axes[1].tuples.at(0);
    assert_eq!(first[0].attributes_only.as_deref(), Some(&vec!["Kind".to_string()]));
    assert_eq!(first[1].attributes_only.as_deref(), Some(&Vec::new()));
    assert_eq!(names(&r, 2), ["Plan|Amount"]);
}

/// Calculated members on two dimensions, the higher solve order on top:
/// an aggregate over a calculated difference. The rows are the top lines
/// by that value; the slicer members are picked through `Intersect`.
#[test]
fn layered_calculated_members_and_top_rows() {
    let (_d, db) = db();
    let q = concat!("WITH
        SET [vs] AS {[Scenario].[Scenario].[Gap]}
        SET [fig] AS {[Figure].[Figure].[Amount], [Figure].[Figure].[Units]}
        SET [slice] AS {(
            {Intersect({[Figure].[Figure].[Amount]}, [fig]), [fig]}.Item(0).Item(0),
            {Intersect({[Scenario].[Scenario].[Gap]}, [vs]), [vs]}.Item(0).Item(0))}
        SET [top] AS {TopCount(Filter({{", name_prefix!(), "SubsetAll([Line].[Line])}}, IsLeaf([Line].[Line].CurrentMember)), 2, ([Depot].[Depot].[Pair]))}
        SET [pair] AS {[Depot].[Depot].[Pair]}
        SET [months] AS {", name_prefix!(), "FilterByLevel(", name_prefix!(), "SubsetAll([Month].[Month]), 0)}
        MEMBER [Scenario].[Scenario].[Gap] AS [Scenario].[Scenario].[Plan] - [Scenario].[Scenario].[Booked], SOLVE_ORDER=2
        MEMBER [Depot].[Depot].[Pair] AS Aggregate({[Depot].[Depot].[North], [Depot].[Depot].[D4], [Depot].[Depot].[All Depots^South^D5]}), SOLVE_ORDER=3
        SELECT NON EMPTY({{[pair] * [months]}}) DIMENSION PROPERTIES MEMBER_NAME ON 0,
               NON EMPTY({{[top]}}) DIMENSION PROPERTIES MEMBER_NAME ON 1
        FROM [Orders] WHERE [slice].Item(0) DIMENSION PROPERTIES MEMBER_NAME");
    let r = run(&db, q, true);
    // Pair of Gap = all depots, Plan less Booked.
    let gap = |month: &str, line: &str| {
        at(&db, "Plan", month, "All Depots", line) - at(&db, "Booked", month, "All Depots", line)
    };
    let mut ranked: Vec<(&str, f64)> = LINES.iter().map(|l| (*l, gap("Year", l))).collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    assert!(ranked[1].1 > ranked[2].1, "no tie at the cut: {ranked:?}");
    let rows: Vec<String> = ranked[..2].iter().map(|(l, _)| (*l).to_string()).collect();
    let cols: Vec<String> = MONTHS.iter().map(|m| format!("Pair|{m}")).collect();
    let cells: Vec<Vec<f64>> = rows.iter().map(|l| MONTHS.iter().map(|m| gap(m, l)).collect()).collect();
    let (rows, cols, cells) = suppress(&rows, &cols, &cells);
    assert_eq!(names(&r, 1), rows);
    assert_eq!(names(&r, 0), cols);
    assert!(close(&grid(&r), &cells));
    assert_eq!(names(&r, 2), ["Amount|Gap"]);
}

/// Public subsets, loose member names, and calculated members defined after
/// the sets that use them.
#[test]
fn subsets_and_loose_names() {
    let (_d, db) = db();
    let q = concat!(
        "WITH
        SET [slice] AS {([Scenario].[Scenario].[Booked], [Month].[Month].[M02], [Figure].[Figure].[Amount])}
        SET [lines] AS ",
        name_prefix!(),
        "SubsetToSet([Line].[Line], \"Shown\", \"PUBLIC\")
        SET [depots] AS {
            {[Depot].[Depot].[All Depots]}, {[Depot].[Rest]}, {[Depot].[Watched Total]},
            Except({Distinct(",
        name_prefix!(),
        "SubsetToSet([Depot], \"Watched\", \"PUBLIC\"))}, {{[Depot].[Depot].[All Depots]}})}
        MEMBER [Depot].[Rest] AS [Depot].[Watched Total] - [Depot].[All Depots], SOLVE_ORDER=7
        MEMBER [Depot].[Watched Total] AS Sum(Except(Distinct(",
        name_prefix!(),
        "SubsetToSet([Depot], \"Watched\", \"PUBLIC\")), {[Depot].[All Depots]})), SOLVE_ORDER=7
        SELECT {{[depots]}} DIMENSION PROPERTIES [Depot].[Depot].[Kind], MEMBER_NAME ON 0,
               {{[lines]}} DIMENSION PROPERTIES MEMBER_NAME ON 1
        FROM [Orders] WHERE [slice].Item(0) DIMENSION PROPERTIES MEMBER_NAME"
    );
    let r = run(&db, q, false);
    assert_eq!(names(&r, 0), ["All Depots", "Rest", "Watched Total", "D1", "D4"]);
    assert_eq!(names(&r, 1), ["Result", "Fees", "Rent"]);
    let expected: Vec<Vec<f64>> = ["Result", "Fees", "Rent"]
        .iter()
        .map(|line| {
            let v = |depot: &str| at(&db, "Booked", "M02", depot, line);
            let watched = v("D1") + v("D4");
            vec![v("All Depots"), watched - v("All Depots"), watched, v("D1"), v("D4")]
        })
        .collect();
    assert!(close(&grid(&r), &expected), "{:?}\n{expected:?}", grid(&r));
    // The same query needs the hierarchy named when names are strict.
    let model = db.model();
    assert!(mdx::execute(
        &model,
        &mdx::parse_query(q).unwrap(),
        MdxOptions { strict_names: true, ..Default::default() },
        &AllowAll
    )
    .is_err());
}

/// An axis put together from several crossjoins, one of them a spacer
/// column (a member that is always empty) under a calculated difference of
/// two tuples; the periods come from a subset and its neighbours.
#[test]
fn spacer_columns_and_period_differences() {
    let (_d, db) = db();
    let first = concat!(name_prefix!(), "SubsetToSet([Month].[Month], \"Open Months\", \"public\").Item(0).Item(0)");
    let q = format!(
        "WITH
        SET [prev] AS {{{{{first}.Lag(1)}}}}
        SET [booked] AS {{[Scenario].[Scenario].[Reported^Booked]}}
        SET [open] AS {{{NAME_PREFIX}SubsetToSet([Month].[Month], \"Open Months\", \"public\")}}
        SET [plan] AS {{[Scenario].[Scenario].[Plan]}}
        SET [blank] AS {{[Month].[Month].[Spacer]}}
        SET [move] AS {{[Scenario].[Scenario].[Move]}}
        SET [lines] AS {{[Line].[Line].[Result^Income^Fees], [Line].[Line].[Result^Costs], [Line].[Line].[Result], [Line].[Line].[Result^Income^Sales]}}
        MEMBER [Scenario].[Scenario].[Move] AS ({first}, [Scenario].[Scenario].[Plan]) - ({first}.Lag(1), [Scenario].[Scenario].[Reported^Booked]), SOLVE_ORDER=7
        MEMBER [Month].[Month].[Spacer] AS null, SOLVE_ORDER=6
        SELECT NON EMPTY({{{{[prev] * [booked]}}, {{[open] * [plan]}}, {{[blank] * [move]}}}}) DIMENSION PROPERTIES MEMBER_NAME ON 0,
               NON EMPTY({{{{[lines]}}}}) DIMENSION PROPERTIES MEMBER_NAME ON 1
        FROM [Orders] WHERE ([Depot].[Depot].[D3], [Figure].[Figure].[Amount])"
    );
    let r = run(&db, &q, true);
    // Open Months: M03, M02, M01. The first is M03; before it comes M02.
    let lines = ["Fees", "Costs", "Result", "Sales"];
    let cols: Vec<String> =
        ["M02|Booked", "M03|Plan", "M02|Plan", "M01|Plan", "Spacer|Move"].map(String::from).to_vec();
    let rows: Vec<String> = lines.map(String::from).to_vec();
    let cells: Vec<Vec<f64>> = lines
        .iter()
        .map(|l| {
            let v = |scenario: &str, month: &str| at(&db, scenario, month, "D3", l);
            vec![
                v("Booked", "M02"),
                v("Plan", "M03"),
                v("Plan", "M02"),
                v("Plan", "M01"),
                v("Plan", "M03") - v("Booked", "M02"),
            ]
        })
        .collect();
    let (rows, cols, cells) = suppress(&rows, &cols, &cells);
    assert_eq!(names(&r, 0), cols);
    assert_eq!(names(&r, 1), rows);
    assert!(close(&grid(&r), &cells), "{:?}\n{cells:?}", grid(&r));
    assert!(cols.contains(&"Spacer|Move".to_string()));
}

/// Conditions on the current member (by name, by identity, by attribute)
/// that blank a cell or flip its sign, and ratios of tuples.
#[test]
fn conditions_on_the_current_member() {
    let (_d, db) = db();
    let ratio = "([Line].[Line].CurrentMember, [Scenario].[Scenario].[Plan]) / ([Line].[Line].[Income], [Scenario].[Scenario].[Plan])";
    let q = |depot: &str| {
        format!(
            "WITH
            MEMBER [Scenario].[Scenario].[Share] AS IIF([Line].[Line].CurrentMember.Name = \"Result\" OR [Line].[Line].CurrentMember.Name = \"Rent\", NULL, {ratio}), SOLVE_ORDER=7
            MEMBER [Scenario].[Scenario].[Same] AS IIF([Line].[Line].CurrentMember IS [Line].[Line].[Result] OR [Line].[Line].CurrentMember IS [Line].[Line].[Rent], NULL, {ratio}), SOLVE_ORDER=7
            MEMBER [Scenario].[Scenario].[Signed] AS CASE WHEN [Depot].[Depot].CurrentMember.Properties(\"Kind\") = \"own\" THEN [Scenario].[Scenario].[Plan] ELSE [Scenario].[Scenario].[Plan] * -1 END, SOLVE_ORDER=7
            SELECT {{[Scenario].[Scenario].[Share], [Scenario].[Scenario].[Same], [Scenario].[Scenario].[Signed]}} ON 0,
                   {{[Line].[Line].Members}} ON 1
            FROM [Orders] WHERE ([Month].[Month].[H1], [Depot].[Depot].[{depot}], [Figure].[Figure].[Amount])"
        )
    };
    for (depot, sign) in [("D2", 1.0), ("D5", -1.0)] {
        let r = run(&db, &q(depot), true);
        let lines = ["Result", "Income", "Fees", "Sales", "Costs", "Wages", "Rent"];
        assert_eq!(names(&r, 1), lines);
        let income = at(&db, "Plan", "H1", depot, "Income");
        assert!(income != 0.0);
        let expected: Vec<Vec<f64>> = lines
            .iter()
            .map(|l| {
                let plan = at(&db, "Plan", "H1", depot, l);
                let share = if *l == "Result" || *l == "Rent" { 0.0 } else { plan / income };
                vec![share, share, plan * sign]
            })
            .collect();
        assert!(close(&grid(&r), &expected), "{depot}: {:?}\n{expected:?}", grid(&r));
        // The blanked cells are empty, not zero-valued numbers.
        assert!(r.cells.at(0).is_null && r.cells.at(1).is_null);
    }
}

/// A set built member by member from text, the text chosen by a condition
/// on each member; drill-downs and drill-ups nested in each other.
#[test]
fn generated_sets_and_drill_chains() {
    let (_d, db) = db();
    // Without strict names a unique name reads as the reference server
    // writes it, so the comparison a client generates holds.
    let q = "WITH SET [m] AS {Generate(
            {[Month].[Month].[M04], [Month].[Month].[M05], [Month].[Month].[M07]},
            StrToSet(CASE WHEN [Month].[Month].CurrentMember.Properties(\"MEMBER_UNIQUE_NAME\") = \"[Month].[M05]\"
                          THEN \"{[Month].[Month].[M05], [Month].[Month].[M06], [Month].[Month].[M04]}\"
                          ELSE \"{[Month].[Month].CurrentMember}\" END),
            ALL)}
        SELECT {[m]} ON 0 FROM [Orders] WHERE ([Scenario].[Scenario].[Plan], [Depot].[Depot].[D1], [Line].[Line].[Fees], [Figure].[Figure].[Amount])";
    let r = run(&db, q, false);
    assert_eq!(names(&r, 0), ["M04", "M05", "M06", "M04", "M07"]);
    // With strict names too: a member that occurs once is named alone.
    assert_eq!(names(&run(&db, q, true), 0), ["M04", "M05", "M06", "M04", "M07"]);
    let other = q.replace("\"[Month].[M05]\"", "\"[Month].[Year^H1^M05]\"");
    assert_eq!(names(&run(&db, &other, true), 0), ["M04", "M05", "M07"]);

    let q = "SELECT {DrilldownMember(
                DrillupMember(
                    DrilldownMember(DrilldownMember(DrilldownMember({[Line].[Line].[Result]}, {[Line].[Line].[Result]}), {[Line].[Line].[Income]}), {[Line].[Line].[Costs]}),
                    {[Line].[Line].[Income]}),
                {[Line].[Line].[Costs]})} ON 0
             FROM [Orders] WHERE ([Scenario].[Scenario].[Plan], [Month].[Month].[M01], [Depot].[Depot].[D1], [Figure].[Figure].[Amount])";
    let r = run(&db, q, true);
    // Income is drilled up again; Costs stays drilled down (once).
    assert_eq!(names(&r, 0), ["Result", "Income", "Costs", "Wages", "Rent"]);
    let q = "SELECT {DrillupMember(DrilldownMember({[Line].[Line].[Result]}, {[Line].[Line].[Result], [Line].[Line].[Income], [Line].[Line].[Costs]}, RECURSIVE), {[Line].[Line].[Costs], [Line].[Line].[Fees]})} ON 0
             FROM [Orders] WHERE ([Scenario].[Scenario].[Plan], [Month].[Month].[M01], [Depot].[Depot].[D1], [Figure].[Figure].[Amount])";
    assert_eq!(names(&run(&db, q, true), 0), ["Result", "Income", "Fees", "Sales", "Costs"]);
}

/// Averages and counts over a set of members, with and without the empty
/// cells, and a sum over a part of a set.
#[test]
fn averages_and_counts_over_members() {
    let (_d, db) = db();
    let q = "WITH
        MEMBER [Scenario].[Scenario].[Mean] AS Avg({[Scenario].[Scenario].[Booked], [Scenario].[Scenario].[Plan]}, CoalesceEmpty([Scenario].[Scenario].CurrentMember, 0)), SOLVE_ORDER=5
        MEMBER [Scenario].[Scenario].[Mean of filled] AS Avg({[Scenario].[Scenario].[Booked], [Scenario].[Scenario].[Plan]}), SOLVE_ORDER=5
        MEMBER [Scenario].[Scenario].[Filled] AS Count({[Scenario].[Scenario].[Booked], [Scenario].[Scenario].[Adjusted], [Scenario].[Scenario].[Plan], [Scenario].[Scenario].[Outlook]}, EXCLUDEEMPTY), SOLVE_ORDER=5
        MEMBER [Scenario].[Scenario].[All four] AS Count({[Scenario].[Scenario].[Booked], [Scenario].[Scenario].[Adjusted], [Scenario].[Scenario].[Plan], [Scenario].[Scenario].[Outlook]}, INCLUDEEMPTY), SOLVE_ORDER=5
        MEMBER [Scenario].[Scenario].[Later two] AS Sum(Subset({[Scenario].[Scenario].[Booked], [Scenario].[Scenario].[Adjusted], [Scenario].[Scenario].[Plan]}, 1)), SOLVE_ORDER=5
        SELECT {[Scenario].[Scenario].[Mean], [Scenario].[Scenario].[Mean of filled], [Scenario].[Scenario].[Filled], [Scenario].[Scenario].[All four], [Scenario].[Scenario].[Later two]} ON 0,
               {[Month].[Month].[H1].Children} ON 1
        FROM [Orders] WHERE ([Depot].[Depot].[D2], [Line].[Line].[Wages], [Figure].[Figure].[Amount])";
    let r = run(&db, q, true);
    let expected: Vec<Vec<f64>> = MONTHS[..6]
        .iter()
        .map(|m| {
            let v = |s: &str| at(&db, s, m, "D2", "Wages");
            let (b, a, p) = (v("Booked"), v("Adjusted"), v("Plan"));
            let filled: Vec<f64> = [b, p].into_iter().filter(|x| *x != 0.0).collect();
            let mean_filled = if filled.is_empty() { 0.0 } else { filled.iter().sum::<f64>() / filled.len() as f64 };
            vec![(b + p) / 2.0, mean_filled, [b, a, p].iter().filter(|x| **x != 0.0).count() as f64, 4.0, a + p]
        })
        .collect();
    assert!(close(&grid(&r), &expected), "{:?}\n{expected:?}", grid(&r));
    assert!(expected.iter().any(|row| row[0] != row[1]), "some month has one of the two empty");
}

/// A long list of members written out one by one, zero-suppressed against
/// a crossjoin on the other axis: the same answer whether the tuples are
/// found from the cube's cells or by reading the whole grid.
#[test]
fn long_explicit_sets_under_non_empty() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = DatabaseConfig::in_dir("Long", dir.path());
    config.storage.sync_mode = SyncMode::Never;
    let db = Database::open(config).unwrap();
    let items = 6000usize;
    let mut ops: Vec<Op> =
        ["Item", "Class", "Step", "Figure"].iter().map(|d| Op::CreateDimension { name: (*d).into() }).collect();
    for i in 0..items {
        ops.push(add("Item", "", &format!("{:05}", i + 1), ElementType::Numeric));
    }
    ops.push(add("Item", "", "No item", ElementType::Numeric));
    for c in ["Plant", "Tools", "Fittings", "Site"] {
        ops.push(add("Class", "", c, ElementType::Numeric));
    }
    ops.push(add("Step", "", "All steps", ElementType::Consolidated));
    for s in ["Q2", "Q3", "Q4", "Q5"] {
        ops.push(add("Step", "", s, ElementType::Numeric));
        ops.push(edge("Step", "", "All steps", s, 1.0));
    }
    for f in ["Life", "Received", "In use", "Paid"] {
        ops.push(add("Figure", "", f, ElementType::Numeric));
    }
    ops.push(add("Figure", "", "Remark", ElementType::String));
    ops.push(Op::CreateCube {
        name: "Assets".into(),
        dimensions: ["Item", "Class", "Step", "Figure"].map(String::from).to_vec(),
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Assets").unwrap();
    let mut seed = 11u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let mut cells = Vec::new();
    for _ in 0..1500 {
        let item = format!("{:05}", rnd(items) + 1);
        let class = ["Plant", "Tools", "Fittings", "Site"][rnd(4)];
        let step = ["Q2", "Q3", "Q4", "Q5"][rnd(4)];
        let figure = ["Life", "Received", "In use", "Paid"][rnd(4)];
        let coords = model.resolve(cube, &[item.as_str().into(), class.into(), step.into(), figure.into()]).unwrap();
        cells.push(CellWrite { coords, value: ((rnd(90) + 1) as f64).into() });
    }
    let remark = model.resolve(cube, &["00007".into(), "Site".into(), "Q3".into(), "Remark".into()]).unwrap();
    cells.push(CellWrite { coords: remark, value: CellValue::String("late".into()) });
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Assets".into(), cells }]).unwrap();

    let listed: Vec<String> = (0..items)
        .map(|i| format!("[Item].[Item].[{:05}]", i + 1))
        .chain(std::iter::once("[Item].[Item].[No item]".to_string()))
        .collect();
    let q = format!(
        "WITH
        SET [items] AS {{{}}}
        SET [classes] AS {{[Class].[Class].[Plant], [Class].[Class].[Tools], [Class].[Class].[Fittings], [Class].[Class].[Site]}}
        SET [figures] AS {{[Figure].[Figure].[Remark], [Figure].[Figure].[Life], [Figure].[Figure].[Received], [Figure].[Figure].[In use], [Figure].[Figure].[Paid]}}
        SET [steps] AS {{[Step].[Step].[All steps], [Step].[Step].[Q2], [Step].[Step].[Q3], [Step].[Step].[Q4], [Step].[Step].[Q5]}}
        SELECT NON EMPTY({{{{[figures] * [steps]}}}}) DIMENSION PROPERTIES MEMBER_NAME ON 0,
               NON EMPTY({{{{[items] * [classes]}}}}) DIMENSION PROPERTIES MEMBER_NAME ON 1
        FROM [Assets]",
        listed.join(", ")
    );
    let found = run(&db, &q, true);
    // A calculated member nobody shows makes the engine read the grid.
    let read = run(&db, &q.replacen("WITH", "WITH MEMBER [Figure].[Figure].[Unused] AS 1", 1), true);
    assert_eq!(names(&found, 0), names(&read, 0));
    assert_eq!(names(&found, 1), names(&read, 1));
    let values = |r: &mdx::CellsetResult| -> Vec<(CellValue, bool)> {
        r.cells.iter().map(|c| (c.value.clone(), c.is_null)).collect()
    };
    assert_eq!(values(&found), values(&read));
    let rows = names(&found, 1);
    assert!(rows.len() > 1000 && rows.len() < 1600, "{}", rows.len());
    assert!(rows.contains(&"00007|Site".to_string()));
    assert!(names(&found, 0).contains(&"Remark|Q3".to_string()));
    assert!(!rows.iter().any(|r| r.starts_with("No item")));
}

/// `LinkMember` finds a member's element in another hierarchy; `Format`
/// writes a number as text.
#[test]
fn link_member_and_format() {
    let (_d, db) = db();
    // Each depot under its size group, found from the default hierarchy.
    let q = "WITH MEMBER [Figure].[Figure].[Group] AS LinkMember([Depot].[Depot].CurrentMember, [Depot].[By Size]).Parent.Name
             MEMBER [Figure].[Figure].[Shown] AS Format([Figure].[Figure].[Amount], '#,##0.0')
             MEMBER [Figure].[Figure].[Share] AS Format([Figure].[Figure].[Amount] / ([Figure].[Figure].[Amount], [Depot].[Depot].[All Depots]), '0.0%')
             SELECT {[Figure].[Figure].[Group], [Figure].[Figure].[Shown], [Figure].[Figure].[Share]} ON 0,
                    {[Depot].[Depot].[D1], [Depot].[Depot].[D3], [Depot].[Depot].[North]} ON 1
             FROM [Orders] WHERE ([Scenario].[Scenario].[Plan], [Month].[Month].[Year], [Line].[Line].[Fees])";
    let r = run(&db, q, true);
    let text = |i: usize| match &r.cells.at(i).value {
        CellValue::String(s) => s.clone(),
        CellValue::Number(n) => format!("number {n}"),
    };
    let all = at(&db, "Plan", "Year", "All Depots", "Fees");
    for (row, (depot, group)) in [("D1", "Large"), ("D3", "Small"), ("North", "")].iter().enumerate() {
        let v = at(&db, "Plan", "Year", depot, "Fees");
        assert_eq!(text(row * 3), *group, "{depot}");
        assert_eq!(text(row * 3 + 1), saltydb_core::mdx::format::format_number(v, "#,##0.0"), "{depot}");
        assert_eq!(text(row * 3 + 2), saltydb_core::mdx::format::format_number(v / all, "0.0%"), "{depot}");
    }
    assert!(text(1).contains('.') && text(2).ends_with('%'), "{} {}", text(1), text(2));
    // A consolidation of one hierarchy has no counterpart in the other.
    let q = "SELECT {LinkMember([Depot].[Depot].[D4], [Depot].[By Size]), LinkMember([Depot].[Depot].[North], [Depot].[By Size])} ON 0 FROM [Orders]";
    assert_eq!(names(&run(&db, q, true), 0), ["D4"]);
}
