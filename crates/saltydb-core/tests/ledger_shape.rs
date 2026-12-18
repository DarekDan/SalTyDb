//! A report query as a client generates it, on a made-up ledger: 24 named
//! sets, 46 calculated members on two dimensions layered by solve order
//! (differences, ratios, sign flips by an attribute, lookups of the cube's
//! own cells through other calculated members, members that are always
//! empty put in as spacers), columns put together from twelve crossjoins,
//! one of them drilled through `Generate` and `StrToSet`. The reference
//! server answers the query the same every time without `NON EMPTY` on the
//! columns (its answer is `data/harbor_ledger.tsv`); with it, its columns
//! come and go from run to run.

use saltydb_core::compat::NAME_PREFIX;

use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::{AttrValue, AttributeKind, CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Op};

const QUERY: &str = include_str!("data/harbor_ledger.mdx");
const ANSWER: &str = include_str!("data/harbor_ledger.tsv");
const ORDER: [&str; 8] = ["Tide", "Scale", "Coin", "Watch", "Tally", "Wharf", "Berth", "Gauge"];

fn add(dim: &str, name: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: dim.into(), hierarchy: String::new(), name: name.into(), element_type: t }
}

fn edge(dim: &str, p: &str, c: &str, w: f64) -> Op {
    Op::AddEdge { dimension: dim.into(), hierarchy: String::new(), parent: p.into(), child: c.into(), weight: w }
}

/// Tide: Working Outlook{Actual, Outlook Work}, Outlooks{Spring Lock, Winter
/// Lock}, Booked Sets{Two Years{Actual}}. Watch: All Watches{Yr A{A Q1..},
/// Yr B{B Q1..}}, Unspecified. Tally: the lines of a result, with ratios
/// that rules give at every level. Amounts for three tides, each over the
/// quarters it holds; a sixth of the cells empty.
fn db() -> (tempfile::TempDir, Arc<Database>) {
    use ElementType::{Consolidated as C, Numeric as N};
    let dir = tempfile::tempdir().unwrap();
    let mut config = DatabaseConfig::in_dir("Ledger", dir.path());
    config.storage.sync_mode = SyncMode::Never;
    let db = Database::open(config).unwrap();
    let mut ops: Vec<Op> = ORDER.iter().map(|d| Op::CreateDimension { name: (*d).into() }).collect();
    let mut dim = |d: &str, leaves: &[&str], totals: &[&str], edges: &[(&str, &str, f64)]| {
        for l in leaves {
            ops.push(add(d, l, N));
        }
        for t in totals {
            ops.push(add(d, t, C));
        }
        for (p, c, w) in edges {
            ops.push(edge(d, p, c, *w));
        }
    };
    dim(
        "Tide",
        &["Actual", "Outlook Work", "Spring Lock", "Winter Lock"],
        &["Working Outlook", "Outlooks", "Two Years", "Booked Sets"],
        &[
            ("Working Outlook", "Actual", 1.0),
            ("Working Outlook", "Outlook Work", 1.0),
            ("Outlooks", "Spring Lock", 1.0),
            ("Outlooks", "Winter Lock", 1.0),
            ("Two Years", "Actual", 1.0),
            ("Booked Sets", "Two Years", 1.0),
        ],
    );
    dim("Scale", &["Keel", "Local"], &[], &[]);
    dim("Coin", &["Crown", "Mark"], &["All Coins"], &[("All Coins", "Crown", 1.0), ("All Coins", "Mark", 1.0)]);
    dim(
        "Watch",
        &["A Q1", "A Q2", "A Q3", "A Q4", "B Q1", "B Q2", "B Q3", "B Q4", "Unspecified"],
        &["Yr A", "Yr B", "All Watches"],
        &[
            ("Yr A", "A Q1", 1.0),
            ("Yr A", "A Q2", 1.0),
            ("Yr A", "A Q3", 1.0),
            ("Yr A", "A Q4", 1.0),
            ("Yr B", "B Q1", 1.0),
            ("Yr B", "B Q2", 1.0),
            ("Yr B", "B Q3", 1.0),
            ("Yr B", "B Q4", 1.0),
            ("All Watches", "Yr A", 1.0),
            ("All Watches", "Yr B", 1.0),
        ],
    );
    dim(
        "Tally",
        &[
            "Goods Sold",
            "Services Sold",
            "Boards",
            "Casings",
            "Scrap",
            "Freight",
            "Labour",
            "Supplies",
            "Parts %",
            "Margin %",
            "Scrap % of Parts",
            "Staff % of Margin",
            "Price Gap",
            "Owed To Us",
            "Stock",
            "Owed By Us",
            "Line Heads",
            "Desk Heads",
        ],
        &[
            "Takings",
            "Parts",
            "Scrap and Freight",
            "Parts Cost",
            "Parts Margin",
            "Yard Cost",
            "Yard Result",
            "Pass View",
            "Price View",
            "Working Funds",
            "Cash View",
            "Board Views",
            "Heads",
        ],
        &[
            ("Takings", "Goods Sold", 1.0),
            ("Takings", "Services Sold", 1.0),
            ("Parts", "Boards", 1.0),
            ("Parts", "Casings", 1.0),
            ("Scrap and Freight", "Scrap", 1.0),
            ("Scrap and Freight", "Freight", 1.0),
            ("Parts Cost", "Parts", 1.0),
            ("Parts Cost", "Scrap and Freight", 1.0),
            ("Parts Margin", "Takings", 1.0),
            ("Parts Margin", "Parts Cost", -1.0),
            ("Yard Cost", "Labour", 1.0),
            ("Yard Cost", "Supplies", 1.0),
            ("Yard Result", "Parts Margin", 1.0),
            ("Yard Result", "Yard Cost", -1.0),
            ("Pass View", "Takings", 1.0),
            ("Pass View", "Parts", 1.0),
            ("Pass View", "Scrap and Freight", 1.0),
            ("Pass View", "Parts Margin", 1.0),
            ("Pass View", "Margin %", 1.0),
            ("Pass View", "Yard Cost", 1.0),
            ("Pass View", "Yard Result", 1.0),
            ("Price View", "Parts %", 1.0),
            ("Price View", "Price Gap", 1.0),
            ("Working Funds", "Owed To Us", 1.0),
            ("Working Funds", "Stock", 1.0),
            ("Working Funds", "Owed By Us", -1.0),
            ("Cash View", "Working Funds", 1.0),
            ("Board Views", "Pass View", 1.0),
            ("Board Views", "Price View", 1.0),
            ("Board Views", "Cash View", 1.0),
            ("Heads", "Line Heads", 1.0),
            ("Heads", "Desk Heads", 1.0),
        ],
    );
    dim(
        "Wharf",
        &["w1", "w2", "w3"],
        &["ALL WHARVES"],
        &[("ALL WHARVES", "w1", 1.0), ("ALL WHARVES", "w2", 1.0), ("ALL WHARVES", "w3", 1.0)],
    );
    dim(
        "Berth",
        &["Pier 9", "Pier 4"],
        &["All Berths"],
        &[("All Berths", "Pier 9", 1.0), ("All Berths", "Pier 4", 1.0)],
    );
    dim(
        "Gauge",
        &["Net", "Adj"],
        &["NetAdj", "NetOutside"],
        &[("NetAdj", "Net", 1.0), ("NetAdj", "Adj", 1.0), ("NetOutside", "NetAdj", 1.0)],
    );
    for (d, name) in [("Watch", "Watch Label"), ("Tally", "Favour"), ("Tally", "Code Label"), ("Berth", "Berth Label")]
    {
        ops.push(Op::AddAttribute { dimension: d.into(), name: name.into(), kind: AttributeKind::String });
    }
    // (The lines a rise is good news for.)
    for favoured in
        ["Takings", "Goods Sold", "Services Sold", "Parts Margin", "Yard Result", "Margin %", "Working Funds"]
    {
        ops.push(Op::SetAttribute {
            dimension: "Tally".into(),
            hierarchy: String::new(),
            element: favoured.into(),
            attribute: "Favour".into(),
            value: Some(AttrValue::Text("1".into())),
        });
    }
    for (d, name, elements) in [
        ("Tide", "Current Lock", &["Spring Lock"][..]),
        ("Watch", "Outlook Quarters", &["B Q1", "B Q2", "B Q3", "B Q4", "Unspecified"][..]),
    ] {
        ops.push(Op::CreateSubset {
            dimension: d.into(),
            hierarchy: String::new(),
            name: name.into(),
            expression: None,
            elements: elements.iter().map(|e| (*e).to_string()).collect(),
        });
    }
    ops.push(Op::CreateCube {
        name: "Harbor Ledger".into(),
        dimensions: ORDER.iter().map(|d| (*d).to_string()).collect(),
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Harbor Ledger").unwrap();
    let mut cells = Vec::new();
    let mut put = |coords: [&str; 8], v: f64| {
        let spec: Vec<ElementSpec> = coords.iter().map(|c| ElementSpec::new(*c)).collect();
        cells.push(CellWrite { coords: model.resolve(cube, &spec).unwrap(), value: v.into() });
    };
    let holds: [(&str, &[&str]); 3] = [
        ("Actual", &["A Q1", "A Q2", "A Q3", "A Q4", "B Q1"]),
        ("Outlook Work", &["B Q2", "B Q3", "B Q4"]),
        ("Spring Lock", &["A Q1", "A Q2", "A Q3", "A Q4", "B Q1", "B Q2"]),
    ];
    let stored: [(&str, f64); 11] = [
        ("Goods Sold", 10.0),
        ("Services Sold", 4.0),
        ("Boards", 5.0),
        ("Casings", 2.0),
        ("Scrap", 0.3),
        ("Freight", 0.4),
        ("Labour", 1.5),
        ("Supplies", 0.6),
        ("Owed To Us", 3.0),
        ("Stock", 2.5),
        ("Owed By Us", 2.0),
    ];
    let mut n = 0u64;
    for (tide, watches) in holds {
        for watch in watches {
            for coin in ["Crown", "Mark"] {
                for (tally, share) in stored {
                    for wharf in ["w1", "w2", "w3"] {
                        for berth in ["Pier 9", "Pier 4"] {
                            for gauge in ["Net", "Adj"] {
                                n += 1;
                                if (n * 7919).is_multiple_of(6) {
                                    continue;
                                }
                                let base = 40.0 + f64::from((n * 2_654_435_761) as u32 % 900);
                                let v = (base * share * if gauge == "Adj" { 0.1 } else { 1.0 } * 4.0).round() / 4.0;
                                put([tide, "Keel", coin, watch, tally, wharf, berth, gauge], v);
                            }
                        }
                    }
                }
            }
        }
    }
    put(["Actual", "Keel", "Crown", "A Q4", "Price Gap", "w1", "Pier 9", "Net"], 12.5);
    assert_eq!(cells.len(), 3081);
    db.execute(vec![Op::WriteCells { cube: "Harbor Ledger".into(), cells }]).unwrap();
    // A second cube over two of the ledger's dimensions: a rate per tide
    // and quarter.
    db.execute(vec![Op::CreateCube { name: "Harbor Rates".into(), dimensions: vec!["Tide".into(), "Watch".into()] }])
        .unwrap();
    let model = db.model();
    let rates = model.cube("Harbor Rates").unwrap();
    let mut cells = Vec::new();
    for (i, tide) in ["Actual", "Outlook Work", "Spring Lock"].iter().enumerate() {
        for (k, watch) in ["A Q1", "A Q2", "A Q3", "A Q4", "B Q1", "B Q2", "B Q3", "B Q4"].iter().enumerate() {
            let coords = model.resolve(rates, &[ElementSpec::new(*tide), ElementSpec::new(*watch)]).unwrap();
            cells.push(CellWrite { coords, value: (((i + 1) * 100 + k) as f64).into() });
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Harbor Rates".into(), cells }]).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Harbor Ledger".into(),
        rules: Some(
            "['Parts %'] = ['Parts'] \\ ['Takings'];\n['Margin %'] = ['Parts Margin'] \\ ['Takings'];\n\
             ['Scrap % of Parts'] = ['Scrap'] \\ ['Parts'];\n['Staff % of Margin'] = ['Labour'] \\ ['Parts Margin'];\n"
                .into(),
        ),
    }])
    .unwrap();
    (dir, db)
}

fn run(db: &Database, q: &str) -> mdx::CellsetResult {
    let model = db.model();
    let query = mdx::parse_query(q).unwrap_or_else(|e| panic!("{e}"));
    mdx::execute(&model, &query, MdxOptions { strict_names: false, ..Default::default() }, &AllowAll)
        .unwrap_or_else(|e| panic!("{e}"))
}

fn names(r: &mdx::CellsetResult, axis: usize) -> Vec<String> {
    r.axes[axis].tuples.iter().map(|t| t.iter().map(|m| m.name.to_string()).collect::<Vec<_>>().join("|")).collect()
}

/// The cells as numbers (empty: 0), row by row.
fn grid(r: &mdx::CellsetResult) -> Vec<Vec<f64>> {
    let cols = r.axes[0].tuples.len();
    let values: Vec<f64> =
        r.cells.iter().map(|c| if c.is_null { 0.0 } else { c.value.as_number().unwrap_or(f64::NAN) }).collect();
    values.chunks(cols.max(1)).map(<[f64]>::to_vec).collect()
}

/// The reference server's answer: columns, rows, cells (empty: 0).
fn answer() -> (Vec<String>, Vec<String>, Vec<Vec<f64>>) {
    let mut lines = ANSWER.lines().filter(|l| !l.starts_with('#'));
    let split = |l: &str| l.split('\t').map(String::from).collect::<Vec<_>>();
    let cols = split(lines.next().unwrap());
    let rows = split(lines.next().unwrap());
    let cells: Vec<Vec<f64>> =
        lines.map(|l| l.split('\t').map(|v| if v.is_empty() { 0.0 } else { v.parse().unwrap() }).collect()).collect();
    assert_eq!(cells.len(), rows.len());
    assert!(cells.iter().all(|r| r.len() == cols.len()));
    (cols, rows, cells)
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0)
}

/// The slicer the query picks out of its sets, with a tide, a watch and a
/// line: one cell, read by itself.
fn at(db: &Database, tide: &str, watch: &str, tally: &str) -> f64 {
    let address: Vec<ElementSpec> =
        [tide, "Keel", "All Coins", watch, tally, "ALL WHARVES", "Pier 9", "NetAdj"].map(ElementSpec::new).to_vec();
    db.read_cell("Harbor Ledger", &address).unwrap().as_number().unwrap_or(0.0)
}

/// Without `NON EMPTY` on the columns every cell is the reference server's:
/// 64 columns by 24 rows, among them cells of calculated members that look
/// the cube's own cells up through other calculated members.
#[test]
fn the_report_is_the_reference_servers() {
    let (_d, db) = db();
    let (cols, rows, cells) = answer();
    let r = run(&db, QUERY);
    assert_eq!(names(&r, 0), cols);
    assert_eq!(names(&r, 1), rows);
    let got = grid(&r);
    let mut wrong = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        for (k, col) in cols.iter().enumerate() {
            if !close(got[i][k], cells[i][k]) {
                wrong.push(format!("{col} @ {row}: {} for {}", got[i][k], cells[i][k]));
            }
        }
    }
    assert!(wrong.is_empty(), "{} cells differ:\n{}", wrong.len(), wrong.join("\n"));
    // Worked out here as well, not only taken from the reference server:
    // the columns of two stored members are the cells read one by one.
    let tides = ["Working Outlook", "Spring Lock", "Two Years"];
    let watches = ["Yr A", "Yr B", "A Q2", "A Q3", "A Q4", "B Q1", "B Q2", "B Q3", "B Q4", "Unspecified"];
    let lines = [
        "Takings",
        "Parts",
        "Parts %",
        "Scrap and Freight",
        "Scrap",
        "Parts Margin",
        "Margin %",
        "Yard Result",
        "Stock",
    ];
    let mut checked = 0;
    for (k, col) in cols.iter().enumerate() {
        let Some((tide, watch)) = col.split_once('|') else { continue };
        if !tides.contains(&tide) || !watches.contains(&watch) {
            continue;
        }
        for (i, row) in rows.iter().enumerate().filter(|(_, row)| lines.contains(&row.as_str())) {
            assert!(close(got[i][k], at(&db, tide, watch, row)), "{col} @ {row}");
            checked += 1;
        }
    }
    assert!(checked >= 140, "{checked}");
    // And two calculated ones, by their formulas: the working outlook less
    // the spring lock (through a member that is the lock plus nothing), and
    // that with its sign turned for the lines a rise is bad news for.
    let find = |name: &str| cols.iter().position(|c| c == name).unwrap_or_else(|| panic!("{name}"));
    let (less, signed) = (find("bc858e07bc9e20ddd04918f5c22c9e52|Yr B"), find("32fdc039bde0da5da18932e6b20ab82c|Yr B"));
    for (i, row) in rows.iter().enumerate().filter(|(_, row)| lines.contains(&row.as_str())) {
        let d = at(&db, "Working Outlook", "Yr B", row) - at(&db, "Spring Lock", "Yr B", row);
        assert!(close(got[i][less], d), "{row}: {} for {d}", got[i][less]);
        let favoured = ["Takings", "Parts Margin", "Yard Result", "Margin %"].contains(&row.as_str());
        assert!(close(got[i][signed], if favoured { d } else { -d }), "{row}");
    }
}

/// A cell of the query's own cube named with the cube (`[cube].(tuple)`)
/// is the tuple's cell also at a calculated member: one named in the
/// tuple, and the current member of a dimension the tuple takes it from.
#[test]
fn a_cube_named_tuple_reads_calculated_members() {
    let (_d, db) = db();
    let slicer = "([Wharf].[Wharf].[ALL WHARVES], [Berth].[Berth].[Pier 9], [Scale].[Scale].[Keel], \
                  [Gauge].[Gauge].[NetAdj], [Coin].[Coin].[All Coins])";
    let rest = "[Scale].[Scale].[Keel], [Coin].[Coin].[All Coins], [Wharf].[Wharf].[ALL WHARVES], \
                [Berth].[Berth].[Pier 9], [Gauge].[Gauge].[NetAdj], [Tally].[Tally].[Takings]";
    let lock = |watch: &str| at(&db, "Spring Lock", watch, "Takings");
    assert!(lock("Yr B") != 0.0 && lock("Yr A") != 0.0);
    // Named in the tuple.
    let q = format!(
        "WITH MEMBER [Tide].[Tide].[Same] AS [Tide].[Tide].[Outlooks^Spring Lock] + 0, SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[Looked Up] AS [Harbor Ledger].([Watch].[Watch].CurrentMember, [Tide].[Tide].[Same], {rest}), SOLVE_ORDER=6
         SELECT {{[Tide].[Tide].[Looked Up]}} * {{[Watch].[Watch].[All Watches^Yr B], [Watch].[Watch].[All Watches^Yr A]}} ON 0,
                {{[Tally].[Tally].[Takings], [Tally].[Tally].[Parts]}} ON 1 FROM [Harbor Ledger] WHERE {slicer}"
    );
    let got = grid(&run(&db, &q));
    assert_eq!(got, vec![vec![lock("Yr B"), lock("Yr A")]; 2]);
    // The current member of the tide, from a member of the watch.
    let q = format!(
        "WITH MEMBER [Tide].[Tide].[Same] AS [Tide].[Tide].[Outlooks^Spring Lock] + 0, SOLVE_ORDER=6
         MEMBER [Watch].[Watch].[Next Year] AS [Harbor Ledger].([Tide].[Tide].CurrentMember, [Watch].[Watch].[Yr B], {rest}), SOLVE_ORDER=7
         SELECT {{[Tide].[Tide].[Outlooks^Spring Lock], [Tide].[Tide].[Same], [Tide].[Tide].[Working Outlook]}} * {{[Watch].[Watch].[Next Year]}} ON 0,
                {{[Tally].[Tally].[Takings], [Tally].[Tally].[Parts]}} ON 1 FROM [Harbor Ledger] WHERE {slicer}"
    );
    let got = grid(&run(&db, &q));
    assert_eq!(got, vec![vec![lock("Yr B"), lock("Yr B"), at(&db, "Working Outlook", "Yr B", "Takings")]; 2]);
}

/// With `NON EMPTY` on the columns the query gives the same columns every
/// time: those of the answer without it that hold a value in some row, in
/// their order, with their cells. (The reference server gave seven
/// different lists of columns in forty runs, none of them this one.)
#[test]
fn non_empty_columns_are_the_ones_with_a_value_every_time() {
    let (_d, db) = db();
    let (cols, rows, cells) = answer();
    let keep: Vec<usize> = (0..cols.len()).filter(|k| cells.iter().any(|r| r[*k] != 0.0)).collect();
    assert_eq!((cols.len(), keep.len()), (64, 58));
    // (Whatever line ends the file was checked out with.)
    let query = QUERY.replace("\r\n", "\n");
    let suppressed = query.replacen("SELECT\n({", "SELECT\nNON EMPTY ({", 1);
    assert_ne!(suppressed, query);
    let want: Vec<String> = keep.iter().map(|k| cols[*k].clone()).collect();
    for round in 0..5 {
        let r = run(&db, &suppressed);
        assert_eq!(names(&r, 0), want, "round {round}");
        assert_eq!(names(&r, 1), rows);
        let got = grid(&r);
        for (i, row) in rows.iter().enumerate() {
            for (n, k) in keep.iter().enumerate() {
                assert!(close(got[i][n], cells[i][*k]), "round {round}: {} @ {row}", cols[*k]);
            }
        }
    }
}

/// The slicer of the queries below, and the rate of a tide over a watch.
const SLICER: &str = "[Wharf].[Wharf].[ALL WHARVES], [Berth].[Berth].[Pier 9], [Scale].[Scale].[Keel], \
                      [Gauge].[Gauge].[NetAdj], [Coin].[Coin].[All Coins]";

fn rate(db: &Database, tide: &str, watch: &str) -> f64 {
    db.read_cell("Harbor Rates", &[ElementSpec::new(tide), ElementSpec::new(watch)]).unwrap().as_number().unwrap_or(0.0)
}

/// The grid of a query against what is worked out from single cells.
#[track_caller]
fn expect(db: &Database, q: &str, want: &[&[f64]]) {
    let got = grid(&run(db, q));
    assert_eq!(got.len(), want.len(), "{got:?}");
    for (g, w) in got.iter().zip(want) {
        assert_eq!(g.len(), w.len(), "{got:?}");
        assert!(g.iter().zip(*w).all(|(a, b)| close(*a, *b)), "{got:?}\nfor {want:?}");
    }
}

/// Two calculated members in one cube-named tuple, a difference of tides
/// and a difference of watches: the one of the higher solve order is
/// worked out first, as in a plain tuple, and the same holds for the
/// calculated members of the cell the lookup is read from.
#[test]
fn a_cube_named_tuple_of_two_calculated_members() {
    let (_d, db) = db();
    let t = |tide: &str, watch: &str| at(&db, tide, watch, "Takings");
    let (wa, wb, sa, sb) = (
        t("Working Outlook", "Yr A"),
        t("Working Outlook", "Yr B"),
        t("Spring Lock", "Yr A"),
        t("Spring Lock", "Yr B"),
    );
    let members = "MEMBER [Tide].[Tide].[Gap] AS [Tide].[Tide].[Working Outlook] - [Tide].[Tide].[Outlooks^Spring Lock], SOLVE_ORDER=6
        MEMBER [Watch].[Watch].[Rise] AS [Watch].[Watch].[All Watches^Yr B] - [Watch].[Watch].[All Watches^Yr A], SOLVE_ORDER=7";
    // The gap's rise: the rise (7) of the gap (6).
    let look = (wb - sb) - (wa - sa);
    let q = format!(
        "WITH {members}
         MEMBER [Tally].[Tally].[Look] AS [Harbor Ledger].([Tide].[Tide].[Gap], [Watch].[Watch].[Rise], [Tally].[Tally].[Takings]), SOLVE_ORDER=5
         SELECT {{[Tide].[Tide].[Working Outlook], [Tide].[Tide].[Gap]}} * {{[Watch].[Watch].[All Watches^Yr A], [Watch].[Watch].[Rise]}} ON 0,
                {{[Tally].[Tally].[Look], [Tally].[Tally].[Takings]}} ON 1 FROM [Harbor Ledger] WHERE ({SLICER})"
    );
    // The lookup is the same under every column, so a column that is
    // itself a difference (of a higher solve order than the row) shows 0.
    expect(&db, &q, &[&[look, 0.0, 0.0, 0.0], &[wa, wb - wa, wa - sa, look]]);
    // A ratio of tides against the difference of watches: by solve order
    // the difference of the ratios, or the ratio of the differences.
    let q = format!(
        "WITH MEMBER [Tide].[Tide].[Share] AS [Tide].[Tide].[Outlooks^Spring Lock] / [Tide].[Tide].[Working Outlook], SOLVE_ORDER=6
         MEMBER [Watch].[Watch].[Rise] AS [Watch].[Watch].[All Watches^Yr B] - [Watch].[Watch].[All Watches^Yr A], SOLVE_ORDER=7
         MEMBER [Tide].[Tide].[Share Late] AS [Tide].[Tide].[Outlooks^Spring Lock] / [Tide].[Tide].[Working Outlook], SOLVE_ORDER=8
         MEMBER [Tally].[Tally].[Early] AS [Harbor Ledger].([Tide].[Tide].[Share], [Watch].[Watch].[Rise], [Tally].[Tally].[Takings]), SOLVE_ORDER=5
         MEMBER [Tally].[Tally].[Late] AS [Harbor Ledger].([Tide].[Tide].[Share Late], [Watch].[Watch].[Rise], [Tally].[Tally].[Takings]), SOLVE_ORDER=5
         SELECT {{[Tide].[Tide].[Working Outlook]}} * {{[Watch].[Watch].[All Watches^Yr A]}} ON 0,
                {{[Tally].[Tally].[Early], [Tally].[Tally].[Late]}} ON 1 FROM [Harbor Ledger] WHERE ({SLICER})"
    );
    expect(&db, &q, &[&[sb / wb - sa / wa], &[(sb - sa) / (wb - wa)]]);
    // A calculated line (a ratio of two lines, solve order 9) with the
    // calculated tide: the ratio of the gaps.
    let p = |tide: &str| at(&db, tide, "Yr A", "Parts");
    let q = format!(
        "WITH {members}
         MEMBER [Tally].[Tally].[Cost Share] AS [Tally].[Tally].[Parts] / [Tally].[Tally].[Takings], SOLVE_ORDER=9
         MEMBER [Watch].[Watch].[Look] AS [Harbor Ledger].([Tally].[Tally].[Cost Share], [Tide].[Tide].[Gap], [Watch].[Watch].[All Watches^Yr A]), SOLVE_ORDER=8
         SELECT {{[Watch].[Watch].[Look]}} ON 0, {{[Tally].[Tally].[Takings], [Tally].[Tally].[Heads]}} ON 1
         FROM [Harbor Ledger] WHERE ([Tide].[Tide].[Working Outlook], {SLICER})"
    );
    let share = (p("Working Outlook") - p("Spring Lock")) / (wa - sa);
    expect(&db, &q, &[&[share], &[share]]);
}

/// Calculated members that are lookups themselves, that sum a subset and
/// turn their sign by an attribute of the current line, in a cube-named
/// tuple; and a tuple that leaves a dimension to a calculated row.
#[test]
fn a_cube_named_tuple_of_members_that_look_up_and_decide() {
    let (_d, db) = db();
    // A lookup of a lookup, the inner one a member named in the outer tuple.
    let q = format!(
        "WITH MEMBER [Tide].[Tide].[Inner] AS [Harbor Ledger].([Tide].[Tide].[Outlooks^Spring Lock], [Watch].[Watch].[All Watches^Yr A], [Tally].[Tally].[Parts]), SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[Outer] AS [Harbor Ledger].([Tide].[Tide].[Inner], [Watch].[Watch].[All Watches^Yr B]) + [Harbor Ledger].([Tide].[Tide].[Working Outlook], [Tally].[Tally].[Scrap]), SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[Twice Over] AS [Harbor Ledger].([Tide].[Tide].[Outer]) * 2, SOLVE_ORDER=6
         SELECT {{[Tide].[Tide].[Inner], [Tide].[Tide].[Outer], [Tide].[Tide].[Twice Over]}} ON 0, {{[Tally].[Tally].[Takings], [Tally].[Tally].[Labour]}} ON 1
         FROM [Harbor Ledger] WHERE ([Watch].[Watch].[All Watches^Yr B^B Q1], {SLICER})"
    );
    let inner = at(&db, "Spring Lock", "Yr A", "Parts");
    let outer = inner + at(&db, "Working Outlook", "B Q1", "Scrap");
    assert!(inner != 0.0 && outer != inner);
    expect(&db, &q, &[&[inner, outer, outer * 2.0], &[inner, outer, outer * 2.0]]);
    // The sum of a subset, its sign by an attribute of the line: the line
    // of the row where the tuple names none, the tuple's where it does.
    let q = format!(
        "WITH MEMBER [Tide].[Tide].[Locks] AS Sum({{{NAME_PREFIX}SubsetToSet([Tide].[Tide], \"Current Lock\", \"public\")}}), SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[Signed] AS CASE WHEN [TALLY].[TALLY].CurrentMember.Properties(\"Favour\") = \"1\" THEN [Tide].[Tide].[Locks] ELSE ([Tide].[Tide].[Locks]) * -1 END, SOLVE_ORDER=6
         MEMBER [Watch].[Watch].[Seen] AS [Harbor Ledger].([Tide].[Tide].[Signed], [Watch].[Watch].[All Watches^Yr A]), SOLVE_ORDER=7
         MEMBER [Watch].[Watch].[Seen At Parts] AS [Harbor Ledger].([Tide].[Tide].[Signed], [Watch].[Watch].[All Watches^Yr A], [Tally].[Tally].[Parts]), SOLVE_ORDER=7
         SELECT {{[Watch].[Watch].[Seen], [Watch].[Watch].[Seen At Parts]}} ON 0,
                {{[Tally].[Tally].[Takings], [Tally].[Tally].[Parts], [Tally].[Tally].[Parts Margin]}} ON 1
         FROM [Harbor Ledger] WHERE ([Tide].[Tide].[Working Outlook], {SLICER})"
    );
    let lock = |line: &str| at(&db, "Spring Lock", "Yr A", line);
    expect(
        &db,
        &q,
        &[
            &[lock("Takings"), -lock("Parts")],
            &[-lock("Parts"), -lock("Parts")],
            &[lock("Parts Margin"), -lock("Parts")],
        ],
    );
    // The tuple leaves the line to the row, and the row is calculated.
    let q = format!(
        "WITH MEMBER [Tally].[Tally].[Twice] AS [Tally].[Tally].[Takings] * 2, SOLVE_ORDER=5
         MEMBER [Tally].[Tally].[Blank] AS null, SOLVE_ORDER=5
         MEMBER [Tide].[Tide].[Lock] AS [Harbor Ledger].([Tide].[Tide].[Outlooks^Spring Lock], [Watch].[Watch].[All Watches^Yr A]), SOLVE_ORDER=6
         SELECT {{[Tide].[Tide].[Lock]}} ON 0, {{[Tally].[Tally].[Takings], [Tally].[Tally].[Twice], [Tally].[Tally].[Blank]}} ON 1
         FROM [Harbor Ledger] WHERE ([Watch].[Watch].[All Watches^Yr B], {SLICER})"
    );
    expect(&db, &q, &[&[lock("Takings")], &[2.0 * lock("Takings")], &[0.0]]);
    // A lookup at a calculated member in the condition of a set.
    let q = format!(
        "WITH MEMBER [Watch].[Watch].[Rise] AS [Watch].[Watch].[All Watches^Yr B] - [Watch].[Watch].[All Watches^Yr A], SOLVE_ORDER=7
         SELECT {{Filter({{[Tide].[Tide].[Working Outlook], [Tide].[Tide].[Outlooks^Spring Lock], [Tide].[Tide].[Outlooks^Winter Lock], [Tide].[Tide].[Booked Sets^Two Years]}},
                        [Harbor Ledger].([Tide].[Tide].CurrentMember, [Watch].[Watch].[Rise], [Tally].[Tally].[Takings]) < -80000)}} ON 0,
                {{[Tally].[Tally].[Takings]}} ON 1 FROM [Harbor Ledger] WHERE ([Watch].[Watch].[All Watches^Yr A], {SLICER})"
    );
    let rise = |tide: &str| at(&db, tide, "Yr B", "Takings") - at(&db, tide, "Yr A", "Takings");
    let below: Vec<&str> = ["Working Outlook", "Spring Lock", "Winter Lock", "Two Years"]
        .into_iter()
        .filter(|t| rise(t) < -80_000.0)
        .collect();
    assert_eq!(below, ["Spring Lock", "Two Years"]);
    assert_eq!(names(&run(&db, &q), 0), below);
}

/// A calculated member in a tuple of another cube that has its dimension
/// too is worked out in that cube: a difference of two tides looked up in
/// the cube of rates is the difference of their rates, whether the tuple
/// names the member or takes it from the column the cell is under.
#[test]
fn a_calculated_member_in_a_tuple_of_another_cube() {
    let (_d, db) = db();
    let (working, lock) = (rate(&db, "Working Outlook", "Yr A"), rate(&db, "Spring Lock", "Yr A"));
    assert_eq!((working, lock), (1212.0, 1206.0));
    let q = format!(
        "WITH MEMBER [Tide].[Tide].[Gap] AS [Tide].[Tide].[Working Outlook] - [Tide].[Tide].[Outlooks^Spring Lock], SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[Gap Share] AS [Tide].[Tide].[Gap] / [Tide].[Tide].[Working Outlook], SOLVE_ORDER=6
         MEMBER [Tally].[Tally].[Rate] AS [Harbor Rates].([Tide].[Tide].[Outlooks^Spring Lock], [Watch].[Watch].[All Watches^Yr A]), SOLVE_ORDER=5
         MEMBER [Tally].[Tally].[Rate Of Gap] AS [Harbor Rates].([Tide].[Tide].[Gap], [Watch].[Watch].[All Watches^Yr A]), SOLVE_ORDER=5
         MEMBER [Tally].[Tally].[Rate Of Share] AS [Harbor Rates].([Tide].[Tide].[Gap Share], [Watch].[Watch].[All Watches^Yr A]), SOLVE_ORDER=5
         MEMBER [Tally].[Tally].[Rate Here] AS [Harbor Rates].([Watch].[Watch].[All Watches^Yr A]), SOLVE_ORDER=5
         MEMBER [Tally].[Tally].[Rate Here Late] AS [Harbor Rates].([Watch].[Watch].[All Watches^Yr A]), SOLVE_ORDER=9
         SELECT {{[Tide].[Tide].[Working Outlook], [Tide].[Tide].[Gap]}} ON 0,
                {{[Tally].[Tally].[Rate], [Tally].[Tally].[Rate Of Gap], [Tally].[Tally].[Rate Of Share], [Tally].[Tally].[Rate Here], [Tally].[Tally].[Rate Here Late]}} ON 1
         FROM [Harbor Ledger] WHERE ([Watch].[Watch].[All Watches^Yr B], {SLICER})"
    );
    let gap = working - lock;
    expect(
        &db,
        &q,
        &[
            // (Under the gap's column a row of a lower solve order is the
            // gap of that row's cells: of two equal lookups, nothing.)
            &[lock, 0.0],
            &[gap, 0.0],
            &[gap / working, 0.0],
            &[working, gap],
            // (Of a higher one: the lookup itself, at the gap.)
            &[working, gap],
        ],
    );
}

/// A cell whose member leads back to the cell itself (by its own name, in
/// a tuple, through a lookup in this cube or another, or through a second
/// member) shows an error, as on the reference server; the other cells of
/// the query are answered, and what is computed from such a cell is
/// nothing.
#[test]
fn a_member_that_leads_back_to_itself_is_an_error_cell() {
    let (_d, db) = db();
    let shown = |q: &str| -> Vec<String> {
        run(&db, q)
            .cells
            .iter()
            .map(|c| {
                if c.is_null {
                    String::new()
                } else {
                    match &c.value {
                        saltydb_core::CellValue::Number(n) => n.to_string(),
                        saltydb_core::CellValue::String(t) => t.clone(),
                    }
                }
            })
            .collect()
    };
    let error = "#error (recursion)";
    let q = format!(
        "WITH MEMBER [Tide].[Tide].[Self] AS [Tide].[Tide].[Self], SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[In A Tuple] AS ([Tide].[Tide].[In A Tuple], [Watch].[Watch].[All Watches^Yr A]), SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[Looked Up] AS [Harbor Ledger].([Tide].[Tide].[Looked Up], [Watch].[Watch].[All Watches^Yr A]), SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[Rated] AS [Harbor Rates].([Tide].[Tide].[Rated], [Watch].[Watch].[All Watches^Yr A]), SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[Ping] AS [Harbor Ledger].([Tide].[Tide].[Pong]), SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[Pong] AS [Harbor Ledger].([Tide].[Tide].[Ping]), SOLVE_ORDER=6
         SELECT {{[Tide].[Tide].[Working Outlook], [Tide].[Tide].[Self], [Tide].[Tide].[In A Tuple], [Tide].[Tide].[Looked Up],
                  [Tide].[Tide].[Rated], [Tide].[Tide].[Ping], [Tide].[Tide].[Pong]}} ON 0, {{[Tally].[Tally].[Takings]}} ON 1
         FROM [Harbor Ledger] WHERE ([Watch].[Watch].[All Watches^Yr B], {SLICER})"
    );
    let working = at(&db, "Working Outlook", "Yr B", "Takings").to_string();
    assert_eq!(shown(&q), [working.as_str(), error, error, error, error, error, error]);
    // Computed from: nothing, whichever side the cell is on.
    let q = format!(
        "WITH MEMBER [Tide].[Tide].[Looked Up] AS [Harbor Ledger].([Tide].[Tide].[Looked Up], [Watch].[Watch].[All Watches^Yr A]), SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[Plus] AS [Tide].[Tide].[Looked Up] + 1, SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[Times] AS [Tide].[Tide].[Looked Up] * 2, SOLVE_ORDER=6
         MEMBER [Tide].[Tide].[Less] AS [Tide].[Tide].[Working Outlook] - [Tide].[Tide].[Looked Up], SOLVE_ORDER=6
         SELECT {{[Tide].[Tide].[Looked Up], [Tide].[Tide].[Plus], [Tide].[Tide].[Times], [Tide].[Tide].[Less]}} ON 0,
                {{[Tally].[Tally].[Takings]}} ON 1 FROM [Harbor Ledger] WHERE ([Watch].[Watch].[All Watches^Yr B], {SLICER})"
    );
    assert_eq!(shown(&q), [error, "", "", ""]);
}
