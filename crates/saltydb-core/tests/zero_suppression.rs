//! Zero suppression, one model through every mechanism: `NON EMPTY` on an
//! axis (cell by cell, read as a grid, and with the candidates found from
//! the cells), the `NonEmpty` and `NonEmptyCrossJoin` functions, `Filter`
//! on values, a native view's suppression, and a view as a process's data
//! source. What counts as empty is decided by the value: an empty or zero
//! number, an empty string. The reference server's answers for this model
//! are recorded in the compatibility notes under docs/ ("Zero suppression").

use saltydb_core::name_prefix;

use saltydb_core::compat::NAME_PREFIX;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::{CellValue, Database, DatabaseConfig, ElementSpec, ElementType, Op};

fn add(dim: &str, name: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: dim.into(), hierarchy: String::new(), name: name.into(), element_type: t }
}

fn edge(dim: &str, p: &str, c: &str) -> Op {
    Op::AddEdge { dimension: dim.into(), hierarchy: String::new(), parent: p.into(), child: c.into(), weight: 1.0 }
}

/// The rules of the cubes `Ruled`: a constant at a leaf, a product that is
/// zero, two strings, a number read from another cell, a constant at a
/// total and a zero at a total.
const RULES: &str = "['n6','g1'] = N: 7;\n['n7','g2'] = N: ['n1','g1'] * 0;\n['n8','gnote'] = S: 'x';\n\
['n9','gnote'] = S: 'y';\n['n10','g1'] = N: ['n1','g1'] * 2;\n['NTwo','g3'] = C: 9;\n['NLone','g2'] = C: 0;\n";

/// Nook: n1..n12 under NAll, NTwo{n1, n2}, NLone{n5}, NSolo{n3}; Lap: l1,
/// l2; Gauge: g1, g2, g3 under GSum, gnote (a string). Cubes `Bare` and
/// `Ruled` (Nook, Lap, Gauge) hold the same cells:
/// n1 g1 5; n2 g1 4 and then 0; n3 g1 3, g2 -3 (cancelling in GSum);
/// n4 gnote 'hello'; n11 gnote 'z' and then ''; n12 g3 0; a string at a
/// total, (NLone, gnote) 'cnote'; and in l2 only n1 g2 1.
fn racks() -> (tempfile::TempDir, Arc<Database>) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Z", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = vec![
        Op::CreateDimension { name: "Nook".into() },
        Op::CreateDimension { name: "Lap".into() },
        Op::CreateDimension { name: "Gauge".into() },
    ];
    for i in 1..=12 {
        ops.push(add("Nook", &format!("n{i}"), ElementType::Numeric));
    }
    for t in ["NAll", "NTwo", "NLone", "NSolo"] {
        ops.push(add("Nook", t, ElementType::Consolidated));
    }
    for i in 1..=12 {
        ops.push(edge("Nook", "NAll", &format!("n{i}")));
    }
    ops.extend([edge("Nook", "NTwo", "n1"), edge("Nook", "NTwo", "n2")]);
    ops.extend([edge("Nook", "NLone", "n5"), edge("Nook", "NSolo", "n3")]);
    ops.extend([add("Lap", "l1", ElementType::Numeric), add("Lap", "l2", ElementType::Numeric)]);
    for g in ["g1", "g2", "g3"] {
        ops.push(add("Gauge", g, ElementType::Numeric));
    }
    ops.push(add("Gauge", "GSum", ElementType::Consolidated));
    ops.push(add("Gauge", "gnote", ElementType::String));
    for g in ["g1", "g2", "g3"] {
        ops.push(edge("Gauge", "GSum", g));
    }
    for cube in ["Bare", "Ruled"] {
        ops.push(Op::CreateCube { name: cube.into(), dimensions: vec!["Nook".into(), "Lap".into(), "Gauge".into()] });
    }
    db.execute(ops).unwrap();
    for cube in ["Bare", "Ruled"] {
        let put = |s: &str, p: &str, g: &str, v: CellValue| {
            db.write_cell(cube, &[ElementSpec::new(s), ElementSpec::new(p), ElementSpec::new(g)], v).unwrap();
        };
        let (n, t) = (CellValue::Number, |s: &str| CellValue::String(s.into()));
        put("n1", "l1", "g1", n(5.0));
        put("n2", "l1", "g1", n(4.0));
        put("n3", "l1", "g1", n(3.0));
        put("n3", "l1", "g2", n(-3.0));
        put("n4", "l1", "gnote", t("hello"));
        put("n1", "l2", "g2", n(1.0));
        put("n11", "l1", "gnote", t("z"));
        put("NLone", "l1", "gnote", t("cnote"));
        put("n12", "l1", "g3", n(0.0));
        put("n2", "l1", "g1", n(0.0));
        put("n11", "l1", "gnote", t(""));
    }
    db.execute(vec![Op::SetRules { cube: "Ruled".into(), rules: Some(RULES.into()) }]).unwrap();
    (dir, db)
}

const S: &str = concat!("{", name_prefix!(), "SUBSETALL([Nook].[Nook])}");
const G: &str = concat!("{", name_prefix!(), "SUBSETALL([Gauge].[Gauge])}");

/// The ways a query's zero suppression is worked out; all must agree.
fn ways() -> [(&'static str, MdxOptions, u64); 4] {
    let d = MdxOptions::default();
    [
        ("grid", d, u64::MAX),
        ("cell by cell", MdxOptions { cell_by_cell: true, ..d }, u64::MAX),
        ("dense", MdxOptions { dense_non_empty: true, ..d }, u64::MAX),
        ("from the cells", d, 0),
    ]
}

/// The tuples of an axis, by every way.
fn axis_in(model: &Arc<saltydb_core::Model>, q: &str, axis: usize) -> Vec<String> {
    // (The size from which the candidates come from the cells is one
    // setting for the process.)
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let parsed = mdx::parse_query(q).unwrap();
    let mut seen: Option<Vec<String>> = None;
    for (way, opts, sparse_from) in ways() {
        mdx::eval::SPARSE_NON_EMPTY_CELLS.store(sparse_from, Ordering::Relaxed);
        let r = mdx::execute(model, &parsed, opts, &AllowAll).unwrap();
        let names: Vec<String> = r.axes[axis]
            .tuples
            .iter()
            .map(|t| t.iter().map(|m| m.name.to_string()).collect::<Vec<_>>().join("|"))
            .collect();
        match &seen {
            None => seen = Some(names),
            Some(first) => assert_eq!(&names, first, "{way}: {q}"),
        }
    }
    seen.unwrap()
}

fn rows(db: &Database, q: &str) -> Vec<String> {
    axis_in(&db.model(), q, 1)
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// Stored cells: a zero written explicitly and a string emptied are empty;
/// amounts that cancel in a total leave the total empty but not their row;
/// a string stored at a total keeps its row. As on the reference server.
#[test]
fn stored_cells_decide_by_their_value() {
    let (_d, db) = racks();
    let q = |cols: &str, lap: &str| {
        format!("SELECT {cols} ON 0, NON EMPTY {S} ON 1 FROM [Bare] WHERE ([Lap].[Lap].[{lap}])")
    };
    assert_eq!(rows(&db, &q(G, "l1")), strs(&["n1", "n3", "n4", "NAll", "NTwo", "NLone", "NSolo"]));
    assert_eq!(rows(&db, &q("{[Gauge].[Gauge].[g1]}", "l1")), strs(&["n1", "n3", "NAll", "NTwo", "NSolo"]));
    // (n3: 3 - 3.)
    assert_eq!(rows(&db, &q("{[Gauge].[Gauge].[GSum]}", "l1")), strs(&["n1", "NAll", "NTwo"]));
    assert_eq!(rows(&db, &q("{[Gauge].[Gauge].[g3]}", "l1")), strs(&[]));
    assert_eq!(rows(&db, &q("{[Gauge].[Gauge].[gnote]}", "l1")), strs(&["n4", "NLone"]));
    assert_eq!(rows(&db, &q(G, "l2")), strs(&["n1", "NAll", "NTwo"]));
    // Both axes: each keeps what has a value against the whole of the other.
    let both = format!("SELECT NON EMPTY {G} ON 0, NON EMPTY {S} ON 1 FROM [Bare] WHERE ([Lap].[Lap].[l1])");
    assert_eq!(axis_in(&db.model(), &both, 0), strs(&["g1", "g2", "GSum", "gnote"]));
    assert_eq!(axis_in(&db.model(), &both, 1), strs(&["n1", "n3", "n4", "NAll", "NTwo", "NLone", "NSolo"]));
    // A crossjoin on the rows, no slicer.
    let cross = format!("SELECT {G} ON 0, NON EMPTY {S} * {{[Lap].[Lap].[l1], [Lap].[Lap].[l2]}} ON 1 FROM [Bare]");
    assert_eq!(
        rows(&db, &cross),
        strs(&["n1|l1", "n1|l2", "n3|l1", "n4|l1", "NAll|l1", "NAll|l2", "NTwo|l1", "NTwo|l2", "NLone|l1", "NSolo|l1"])
    );
}

/// Cells rules give count by their value, numbers and strings alike, at
/// leaves and at totals: there are no feeders to say otherwise. (The
/// reference server answers the same for a cube without `SKIPCHECK`; with
/// it, it keeps only what is fed.)
#[test]
fn rule_cells_decide_by_their_value() {
    let (_d, db) = racks();
    let q = |cols: &str, lap: &str| {
        format!("SELECT {cols} ON 0, NON EMPTY {S} ON 1 FROM [Ruled] WHERE ([Lap].[Lap].[{lap}])")
    };
    let all = ["n1", "n3", "n4", "n6", "n8", "n9", "n10", "NAll", "NTwo", "NLone", "NSolo"];
    assert_eq!(rows(&db, &q(G, "l1")), strs(&all));
    // (n7's rule gives zero: empty.)
    assert_eq!(rows(&db, &q("{[Gauge].[Gauge].[g2]}", "l1")), strs(&["n3", "NAll", "NSolo"]));
    assert_eq!(
        rows(&db, &q("{[Gauge].[Gauge].[g1]}", "l1")),
        strs(&["n1", "n3", "n6", "n10", "NAll", "NTwo", "NSolo"])
    );
    // A total a rule sets, and one a rule sets to zero.
    assert_eq!(rows(&db, &q("{[Gauge].[Gauge].[g3]}", "l1")), strs(&["NTwo"]));
    // Strings a rule gives.
    assert_eq!(rows(&db, &q("{[Gauge].[Gauge].[gnote]}", "l1")), strs(&["n4", "n8", "n9", "NLone"]));
    assert_eq!(rows(&db, &q(G, "l2")), strs(&["n1", "n6", "n8", "n9", "NAll", "NTwo"]));
}

/// `NON EMPTY` on an axis, `NonEmpty`, `NonEmptyCrossJoin`, `Filter` on
/// `IsEmpty`, `Count(..., EXCLUDEEMPTY)` and a native view's suppression
/// give the same rows for the same cells.
#[test]
fn the_mechanisms_agree() {
    use saltydb_core::view::{NativeView, SubsetRef, ViewAxis, ViewTitle};
    let (_d, db) = racks();
    let gauges = ["g1", "g2", "g3", "GSum", "gnote"];
    for cube in ["Bare", "Ruled"] {
        for lap in ["l1", "l2"] {
            let slicer = format!("([Lap].[Lap].[{lap}])");
            let mut columns: Vec<Vec<&str>> = gauges.iter().map(|g| vec![*g]).collect();
            columns.push(gauges.to_vec());
            for cols in columns {
                let set = format!(
                    "{{{}}}",
                    cols.iter().map(|g| format!("[Gauge].[Gauge].[{g}]")).collect::<Vec<_>>().join(", ")
                );
                let at = format!("{cube} {lap} {cols:?}");
                let axis = rows(&db, &format!("SELECT {set} ON 0, NON EMPTY {S} ON 1 FROM [{cube}] WHERE {slicer}"));
                let function =
                    rows(&db, &format!("SELECT {set} ON 0, NONEMPTY({S}, {set}) ON 1 FROM [{cube}] WHERE {slicer}"));
                assert_eq!(function, axis, "NonEmpty: {at}");
                // (Its tuples hold the gauge too: the rows they name.)
                let mut crossed: Vec<String> = Vec::new();
                for t in axis_in(
                    &db.model(),
                    &format!("SELECT NONEMPTYCROSSJOIN({S}, {set}) ON 0 FROM [{cube}] WHERE {slicer}"),
                    0,
                ) {
                    let row = t.split('|').next().unwrap().to_string();
                    if !crossed.contains(&row) {
                        crossed.push(row);
                    }
                }
                assert_eq!(crossed, axis, "NonEmptyCrossJoin: {at}");
                let view = NativeView {
                    columns: vec![ViewAxis {
                        dimension: "Gauge".into(),
                        hierarchy: "Gauge".into(),
                        subset: SubsetRef::Elements(cols.iter().map(|g| g.to_string()).collect()),
                    }],
                    rows: vec![ViewAxis {
                        dimension: "Nook".into(),
                        hierarchy: "Nook".into(),
                        subset: SubsetRef::Expression(concat!(name_prefix!(), "SUBSETALL([Nook].[Nook])").into()),
                    }],
                    titles: vec![ViewTitle {
                        axis: ViewAxis {
                            dimension: "Lap".into(),
                            hierarchy: "Lap".into(),
                            subset: SubsetRef::Elements(vec![lap.into()]),
                        },
                        selected: Some(lap.into()),
                    }],
                    suppress_empty_columns: false,
                    suppress_empty_rows: true,
                    format_string: String::new(),
                    extract: Default::default(),
                };
                assert_eq!(rows(&db, &view.to_mdx(cube)), axis, "native view: {at}");
                if let [g] = cols[..] {
                    let filtered = rows(
                        &db,
                        &format!(
                            "SELECT {set} ON 0, FILTER({S}, NOT ISEMPTY([Gauge].[Gauge].[{g}])) ON 1 FROM [{cube}] WHERE {slicer}"
                        ),
                    );
                    assert_eq!(filtered, axis, "Filter: {at}");
                    let counted = format!(
                        "WITH MEMBER [Lap].[Lap].[Counted] AS COUNT({S} * {{[Lap].[Lap].[{lap}]}}, EXCLUDEEMPTY) \
                         SELECT {set} ON 0 FROM [{cube}] WHERE ([Lap].[Lap].[Counted])"
                    );
                    let r = mdx::execute(
                        &db.model(),
                        &mdx::parse_query(&counted).unwrap(),
                        MdxOptions::default(),
                        &AllowAll,
                    )
                    .unwrap();
                    let n = match (&r.cells.at(0).value, r.cells.at(0).is_null) {
                        (CellValue::Number(n), false) => *n as usize,
                        _ => 0,
                    };
                    assert_eq!(n, axis.len(), "Count EXCLUDEEMPTY: {at}");
                }
            }
        }
    }
}

// ----- views as process data sources -----

use saltydb_ti::{self as ti, DataSource, Process, SourceValue, Status, VarKind, Variable};

fn env(dir: &std::path::Path) -> ti::Env {
    ti::Env {
        file_root: dir.to_path_buf(),
        user: "admin".into(),
        max_depth: 16,
        security_access: true,
        hash_password: None,
        verify_password: None,
        sandbox: None,
        hooks: None,
        allow_commands: true,
        commands_inherit_environment: true,
        files_anywhere: true,
        refuse: None,
    }
}

fn run_prolog(db: &Database, dir: &std::path::Path, code: &str) -> ti::Outcome {
    let mut p = Process::new("setup");
    p.prolog = code.into();
    ti::execute_definition(db, &p, &[], &env(dir)).unwrap()
}

/// The records a process reads from a view of `cube`, as
/// `nook.lap.gauge=value`; `prolog` runs first (it may make the view).
fn extract(db: &Database, dir: &std::path::Path, cube: &str, view: &str, prolog: &str) -> Vec<String> {
    static FILES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let file = format!("extract{}.csv", FILES.fetch_add(1, Ordering::Relaxed));
    let mut p = Process::new("read");
    p.prolog = prolog.into();
    p.data_source = DataSource {
        kind: concat!(name_prefix!(), "CubeView").into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text(cube.into())),
            ("view".into(), SourceValue::Text(view.into())),
        ],
    };
    let var = |name: &str, position| Variable {
        name: name.into(),
        kind: VarKind::String,
        position,
        start_byte: 0,
        end_byte: 0,
    };
    p.variables = vec![var("vN", 1), var("vL", 2), var("vG", 3), var("vValue", 4)];
    p.data = format!("AsciiOutput('{file}', vN | '.' | vL | '.' | vG | '=' | vValue);");
    let out = ti::execute_definition(db, &p, &[], &env(dir)).unwrap();
    assert_eq!(out.status, Status::CompletedSuccessfully, "{out:?}");
    let text = std::fs::read_to_string(dir.join(&file)).unwrap_or_default();
    text.lines().map(|l| l.replace('"', "")).collect()
}

fn made(cube: &str, zeroes: u8, calcs: u8, rules: u8) -> String {
    format!(
        "ViewDestroy('{cube}', 'x'); ViewCreate('{cube}', 'x'); ViewExtractSkipZeroesSet('{cube}', 'x', {zeroes}); \
         ViewExtractSkipCalcsSet('{cube}', 'x', {calcs}); ViewExtractSkipRuleValuesSet('{cube}', 'x', {rules});"
    )
}

/// A view as a data source gives what its settings say, in the view's
/// order. Checked against the reference server record by record; where it
/// answers by its feeders or by how it walks, the cells decide here (see
/// the compatibility notes under docs/).
#[test]
fn a_view_extract_follows_its_settings() {
    let (d, db) = racks();
    let dir = d.path();
    let stored = ["n1.l1.g1=5", "n1.l2.g2=1", "n3.l1.g1=3", "n3.l1.g2=-3", "n4.l1.gnote=hello", "NLone.l1.gnote=cnote"];
    // A view as it is created: no empty cells, no consolidated cells; a
    // string stored at a total is given.
    assert_eq!(extract(&db, dir, "Bare", "x", "ViewDestroy('Bare', 'x'); ViewCreate('Bare', 'x');"), stored);
    assert_eq!(extract(&db, dir, "Bare", "x", &made("Bare", 1, 1, 1)), stored);
    // ... unless the view says to leave those out.
    let without = format!("{} ViewExtractSkipConsolidatedStringsSet('Bare', 'x', 1);", made("Bare", 1, 1, 0));
    assert_eq!(extract(&db, dir, "Bare", "x", &without), stored[..5]);
    // Consolidated cells too.
    let with_totals = [
        "n1.l1.g1=5",
        "n1.l1.GSum=5",
        "n1.l2.g2=1",
        "n1.l2.GSum=1",
        "n3.l1.g1=3",
        "n3.l1.g2=-3",
        "n4.l1.gnote=hello",
        "NAll.l1.g1=8",
        "NAll.l1.g2=-3",
        "NAll.l1.GSum=5",
        "NAll.l2.g2=1",
        "NAll.l2.GSum=1",
        "NTwo.l1.g1=5",
        "NTwo.l1.GSum=5",
        "NTwo.l2.g2=1",
        "NTwo.l2.GSum=1",
        "NLone.l1.gnote=cnote",
        "NSolo.l1.g1=3",
        "NSolo.l1.g2=-3",
    ];
    assert_eq!(extract(&db, dir, "Bare", "x", &made("Bare", 1, 0, 0)), with_totals);
    let without = format!("{} ViewExtractSkipConsolidatedStringsSet('Bare', 'x', 1);", made("Bare", 1, 0, 0));
    assert_eq!(extract(&db, dir, "Bare", "x", &without).len(), with_totals.len() - 1);
    // Empty cells too: every leaf cell, and of the consolidated
    // coordinates only the string stored at one.
    let leaves = extract(&db, dir, "Bare", "x", &made("Bare", 0, 1, 0));
    assert_eq!(leaves.len(), 12 * 2 * 4 + 1, "{leaves:?}");
    assert_eq!(leaves.iter().filter(|r| r.starts_with('N')).collect::<Vec<_>>(), ["NLone.l1.gnote=cnote"]);
    assert_eq!(&leaves[..5], ["n1.l1.g1=5", "n1.l1.g2=0", "n1.l1.g3=0", "n1.l1.gnote=", "n1.l2.g1=0"]);
    assert_eq!(extract(&db, dir, "Bare", "x", &made("Bare", 0, 0, 0)).len(), 16 * 2 * 5);

    // With rules: what they give is given by its value, numbers and strings.
    let ruled = [
        "n1.l1.g1=5",
        "n1.l2.g2=1",
        "n3.l1.g1=3",
        "n3.l1.g2=-3",
        "n4.l1.gnote=hello",
        "n6.l1.g1=7",
        "n6.l2.g1=7",
        "n8.l1.gnote=x",
        "n8.l2.gnote=x",
        "n9.l1.gnote=y",
        "n9.l2.gnote=y",
        "n10.l1.g1=10",
        "NLone.l1.gnote=cnote",
    ];
    assert_eq!(extract(&db, dir, "Ruled", "x", "ViewDestroy('Ruled', 'x'); ViewCreate('Ruled', 'x');"), ruled);
    assert_eq!(extract(&db, dir, "Ruled", "x", &made("Ruled", 1, 1, 0)), ruled);
    // ... or left out.
    assert_eq!(extract(&db, dir, "Ruled", "x", &made("Ruled", 1, 1, 1)), stored);
    // Without rule values a total is the sum of what is stored beneath it
    // (NAll g1: 5 + 3, not the 25 with the rules' 7 and 10), and a total a
    // rule gives is left out (NTwo g3).
    assert_eq!(extract(&db, dir, "Ruled", "x", &made("Ruled", 1, 0, 1)), with_totals);
    let all = extract(&db, dir, "Ruled", "x", &made("Ruled", 1, 0, 0));
    for cell in ["NAll.l1.g1=25", "NAll.l1.GSum=22", "NTwo.l1.g3=9", "n6.l1.GSum=7", "n8.l1.gnote=x"] {
        assert!(all.iter().any(|r| r == cell), "{cell} in {all:?}");
    }
    assert_eq!(all.len(), 32, "{all:?}");
    let every = extract(&db, dir, "Ruled", "x", &made("Ruled", 0, 0, 0));
    assert_eq!(every.len(), 16 * 2 * 5);
    // A view over some members only, a total among them: its leaves' cells.
    let some = "IF(SubsetExists('Nook', 'two') = 0); SubsetCreate('Nook', 'two'); SubsetElementInsert('Nook', 'two', 'NTwo', 1); \
                SubsetElementInsert('Nook', 'two', 'n1', 2); ENDIF; ViewDestroy('Ruled', 'x'); ViewCreate('Ruled', 'x'); \
                ViewSubsetAssign('Ruled', 'x', 'Nook', 'two');";
    assert_eq!(extract(&db, dir, "Ruled", "x", some), ["n1.l1.g1=5", "n1.l2.g2=1"]);
}

/// What a view gives is the view's setting: a view one process prepares
/// is read with it by another. (It was the run's: the reader got the
/// defaults.) A view that is not there is destroyed without an error.
#[test]
fn extract_settings_stay_with_the_view() {
    let (d, db) = racks();
    let dir = d.path();
    let out = run_prolog(&db, dir, &made("Ruled", 0, 0, 0));
    assert_eq!(out.status, Status::CompletedSuccessfully, "destroying a view that is not there: {out:?}");
    assert_eq!(extract(&db, dir, "Ruled", "x", "").len(), 16 * 2 * 5);
    run_prolog(&db, dir, &made("Ruled", 1, 1, 1));
    assert_eq!(extract(&db, dir, "Ruled", "x", "").len(), 6);
    // A view made over REST, or one whose settings nobody set: the defaults.
    run_prolog(&db, dir, "ViewDestroy('Ruled', 'x'); ViewCreate('Ruled', 'x');");
    assert_eq!(extract(&db, dir, "Ruled", "x", "").len(), 13);
    // Setting them on a view that is not there is an error.
    let out = run_prolog(&db, dir, "ViewExtractSkipZeroesSet('Ruled', 'nope', 0);");
    assert_eq!(out.status, Status::Aborted);
}

/// `ViewZeroOut` empties the stored cells of the view's leaves, strings
/// too, the one stored at a total included; what a rule gives stays, and
/// a view of a total alone empties nothing beneath it. As on the
/// reference server.
#[test]
fn zero_out_empties_what_is_stored() {
    let (d, db) = racks();
    let dir = d.path();
    let filled = |cube: &str| -> Vec<String> {
        extract(&db, dir, cube, "seen", &format!("ViewDestroy('{cube}', 'seen'); ViewCreate('{cube}', 'seen');"))
    };
    let zero = |cube: &str, subsets: &str| {
        let out = run_prolog(
            &db,
            dir,
            &format!("ViewDestroy('{cube}', 'z'); ViewCreate('{cube}', 'z'); {subsets} ViewZeroOut('{cube}', 'z');"),
        );
        assert_eq!(out.status, Status::CompletedSuccessfully, "{out:?}");
    };
    let before = filled("Bare");
    run_prolog(
        &db,
        dir,
        "SubsetCreate('Nook', 'total'); SubsetElementInsert('Nook', 'total', 'NTwo', 1); \
         SubsetCreate('Nook', 'texts'); SubsetElementInsert('Nook', 'texts', 'n4', 1); SubsetElementInsert('Nook', 'texts', 'NLone', 2); \
         SubsetCreate('Lap', 'second'); SubsetElementInsert('Lap', 'second', 'l2', 1);",
    );
    zero("Bare", "ViewSubsetAssign('Bare', 'z', 'Nook', 'total');");
    assert_eq!(filled("Bare"), before, "a total's leaves are not in the view");
    zero("Bare", "ViewSubsetAssign('Bare', 'z', 'Nook', 'texts');");
    assert_eq!(filled("Bare"), ["n1.l1.g1=5", "n1.l2.g2=1", "n3.l1.g1=3", "n3.l1.g2=-3"]);
    zero("Bare", "ViewSubsetAssign('Bare', 'z', 'Lap', 'second');");
    assert_eq!(filled("Bare"), ["n1.l1.g1=5", "n3.l1.g1=3", "n3.l1.g2=-3"]);
    zero("Ruled", "");
    assert_eq!(
        filled("Ruled"),
        ["n6.l1.g1=7", "n6.l2.g1=7", "n8.l1.gnote=x", "n8.l2.gnote=x", "n9.l1.gnote=y", "n9.l2.gnote=y"]
    );
}

/// A view of every element of a cube with rules is extracted from the
/// cells that can hold a value: the stored ones and what the rules give
/// from them. Its combinations are not walked (258 million here; they
/// were, one cell at a time, and such a view was refused).
#[test]
fn a_rule_cubes_view_is_extracted_from_its_cells() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("W", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for d in ["Yxa", "Yxb", "Yxc"] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, "Yxall", ElementType::Consolidated));
        for i in 0..400 {
            ops.push(add(d, &format!("{d}{i}"), ElementType::Numeric));
            ops.push(edge(d, "Yxall", &format!("{d}{i}")));
        }
    }
    ops.push(Op::CreateDimension { name: "Yxm".into() });
    for m in ["base", "twofold", "sum"] {
        ops.push(add("Yxm", m, ElementType::Numeric));
    }
    ops.push(add("Yxm", "flag", ElementType::String));
    ops.push(Op::CreateCube {
        name: "Wide".into(),
        dimensions: vec!["Yxa".into(), "Yxb".into(), "Yxc".into(), "Yxm".into()],
    });
    db.execute(ops).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Wide".into(),
        rules: Some(
            "['twofold'] = N: ['base'] * 2;\n['sum'] = N: ['base'] + ['twofold'];\n['flag'] = S: IF(['base'] > 5, 'high', '');\n"
                .into(),
        ),
    }])
    .unwrap();
    let mut seed = 11u64;
    let mut rnd = |n: u64| {
        seed = saltydb_core::xorshift(seed);
        seed % n
    };
    let mut want: std::collections::BTreeMap<(u64, u64, u64), f64> = Default::default();
    for _ in 0..2000 {
        want.insert((rnd(400), rnd(400), rnd(400)), (rnd(9) + 1) as f64);
    }
    for ((a, b, c), v) in &want {
        let at = [format!("Yxa{a}"), format!("Yxb{b}"), format!("Yxc{c}"), "base".to_string()];
        let at: Vec<ElementSpec> = at.iter().map(ElementSpec::new).collect();
        db.write_cell("Wide", &at, *v).unwrap();
    }
    let mut p = Process::new("read");
    p.prolog = "ViewCreate('Wide', 'all'); n = 0; total = 0; high = 0;".into();
    p.data_source = DataSource {
        kind: concat!(name_prefix!(), "CubeView").into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text("Wide".into())),
            ("view".into(), SourceValue::Text("all".into())),
        ],
    };
    let var = |name: &str, kind, position| Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 };
    p.variables = vec![
        var("vA", VarKind::String, 1),
        var("vB", VarKind::String, 2),
        var("vC", VarKind::String, 3),
        var("vM", VarKind::String, 4),
        var("vValue", VarKind::String, 5),
    ];
    p.data = "n = n + 1; IF(Value_Is_String = 0); total = total + NValue; ELSE; high = high + 1; ENDIF;".into();
    p.epilog = "AsciiOutput('wide.csv', NumberToString(n), NumberToString(total), NumberToString(high));".into();
    let started = std::time::Instant::now();
    let out = ti::execute_definition(&db, &p, &[], &env(dir.path())).unwrap();
    assert_eq!(out.status, Status::CompletedSuccessfully, "{out:?}");
    let line = std::fs::read_to_string(dir.path().join("wide.csv")).unwrap().replace('"', "");
    let got: Vec<f64> = line.trim().split(',').map(|x| x.parse().unwrap()).collect();
    let high = want.values().filter(|v| **v > 5.0).count();
    // base, twofold and sum for every stored cell; the flag where base > 5.
    assert_eq!(got[0] as usize, want.len() * 3 + high);
    assert_eq!(got[1], want.values().map(|v| v * 6.0).sum::<f64>());
    assert_eq!(got[2] as usize, high);
    eprintln!("extract of {} cells from a view of 64M leaf combinations x 4: {:?}", got[0], started.elapsed());
}

/// A user who may not read the cells of some rows (cell security).
struct Hides(Vec<saltydb_core::ElementId>);

impl mdx::MemberFilter for Hides {
    fn visible(&self, _dimension: &str, _hierarchy: &str, _element: saltydb_core::ElementId) -> bool {
        true
    }
    fn hides_cells(&self, _cube: &saltydb_core::Cube) -> bool {
        true
    }
    fn cell_hidden(&self, _cube: &saltydb_core::Cube, coords: &[saltydb_core::ElementId]) -> bool {
        self.0.contains(&coords[0])
    }
}

/// A cell the user may not read is empty to the expressions of a query:
/// a filter on its value, a `TopCount` by it and a calculated member over
/// it do not tell what it holds. Zero suppression keeps its row (the
/// cells are shown empty by the server). Both as on the reference server.
#[test]
fn cells_a_user_may_not_read_are_empty_to_expressions() {
    let (_d, db) = racks();
    let model = db.model();
    let nook = model.dimension("Nook").unwrap();
    let h = nook.default_hierarchy().unwrap();
    let user = Hides(vec![nook.lookup_in(h, "n1").unwrap(), nook.lookup_in(h, "NSolo").unwrap()]);
    let run = |q: &str, opts: MdxOptions| mdx::execute(&model, &mdx::parse_query(q).unwrap(), opts, &user).unwrap();
    let rows_of =
        |r: &mdx::CellsetResult| -> Vec<String> { r.axes[1].tuples.iter().map(|t| t[0].name.to_string()).collect() };
    let on_rows = |set: &str| format!("SELECT {G} ON 0, {set} ON 1 FROM [Bare] WHERE ([Lap].[Lap].[l1])");
    for opts in [MdxOptions::default(), MdxOptions { cell_by_cell: true, ..MdxOptions::default() }] {
        // n1 holds 5 and NSolo 3 at g1: neither passes, both read as empty.
        let r = run(&on_rows(&format!("FILTER({S}, [Gauge].[Gauge].[g1] > 2)")), opts);
        assert_eq!(rows_of(&r), ["n3", "NAll", "NTwo"]);
        let r = run(&on_rows(&format!("FILTER({S}, [Gauge].[Gauge].[g1] = 0)")), opts);
        assert_eq!(
            rows_of(&r),
            ["n1", "n2", "n4", "n5", "n6", "n7", "n8", "n9", "n10", "n11", "n12", "NLone", "NSolo"]
        );
        let r = run(&on_rows(&format!("TOPCOUNT({S}, 3, [Gauge].[Gauge].[g1])")), opts);
        assert_eq!(rows_of(&r), ["NAll", "NTwo", "n3"]);
        // A calculated member over a hidden cell, shown at a row the user reads.
        let r = run(
            "WITH MEMBER [Gauge].[Gauge].[Twofold] AS ([Nook].[Nook].[n1], [Gauge].[Gauge].[g1]) * 2 \
             MEMBER [Gauge].[Gauge].[Peeked] AS ([Nook].[Nook].[n3], [Gauge].[Gauge].[g1]) * 2 \
             SELECT {[Gauge].[Gauge].[Twofold], [Gauge].[Gauge].[Peeked]} ON 0, {[Nook].[Nook].[n3]} ON 1 \
             FROM [Bare] WHERE ([Lap].[Lap].[l1])",
            opts,
        );
        assert!(r.cells.at(0).is_null, "{:?}", r.cells.at(0).value);
        assert_eq!(r.cells.at(1).value, CellValue::Number(6.0));
        // Zero suppression keeps the rows of hidden cells, on an axis and
        // as a function.
        let kept = ["n1", "n3", "n4", "NAll", "NTwo", "NLone", "NSolo"];
        let r = run(&on_rows(&format!("NON EMPTY {S}")), opts);
        assert_eq!(rows_of(&r), kept);
        let r = run(&on_rows(&format!("NONEMPTY({S}, {G})")), opts);
        assert_eq!(rows_of(&r), kept);
    }
}

/// An axis whose set comes out without tuples keeps its hierarchies: they
/// do not go to the slicer (as on the reference server, which puts them
/// there only for `{}`).
#[test]
fn an_axis_left_empty_keeps_its_hierarchies() {
    let (_d, db) = racks();
    let run =
        |q: &str| mdx::execute(&db.model(), &mdx::parse_query(q).unwrap(), MdxOptions::default(), &AllowAll).unwrap();
    let slicer = |r: &mdx::CellsetResult| -> Vec<String> {
        r.axes.last().unwrap().tuples.at(0).iter().map(|m| m.name.to_string()).collect()
    };
    let on_rows = |set: &str| format!("SELECT {G} ON 0, {set} ON 1 FROM [Bare] WHERE ([Lap].[Lap].[l1])");
    for set in [
        format!("FILTER({S}, [Gauge].[Gauge].[g1] > 1000)"),
        "NONEMPTY({[Nook].[Nook].[n2], [Nook].[Nook].[n5]}, {[Gauge].[Gauge].[g3]})".to_string(),
        format!("HEAD(FILTER({S}, [Gauge].[Gauge].[g1] > 1000), 2)"),
        "NON EMPTY {[Nook].[Nook].[n2], [Nook].[Nook].[n5]}".to_string(),
    ] {
        let r = run(&on_rows(&set));
        assert!(r.axes[1].tuples.is_empty() && r.cells.is_empty(), "{set}");
        assert_eq!(slicer(&r), ["l1"], "{set}");
        assert_eq!(r.axes[1].hierarchies.len(), 1, "{set}");
    }
    // A crossjoin with one factor left empty.
    let r = run(&format!(
        "SELECT {G} ON 0, FILTER({S}, [Gauge].[Gauge].[g1] > 1000) * {{[Lap].[Lap].[l1], [Lap].[Lap].[l2]}} ON 1 FROM [Bare]"
    ));
    assert!(r.axes[1].tuples.is_empty());
    assert_eq!(r.axes.len(), 2, "no slicer: every dimension is on an axis");
    // Nothing to tell from: the dimension is on the slicer.
    let r = run(&on_rows("{}"));
    assert_eq!(slicer(&r).len(), 2);
}

/// `NonEmpty` and `NonEmptyCrossJoin` over leaf members of a cube without
/// rules take their tuples from the stored cells without reading each as a
/// cell: the same tuples as every other way gives, a zero written and a
/// string emptied left out, a string kept.
#[test]
fn non_empty_sets_of_leaves_come_from_the_stored_cells() {
    let (_d, db) = racks();
    let model = db.model();
    let leaves = |h: &str| format!("{{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([{h}].[{h}])}}, 0)}}");
    let (nooks, gauges) = (leaves("Nook"), leaves("Gauge"));
    for lap in ["l1", "l2"] {
        let q = |set: &str| format!("SELECT {{{set}}} ON 0 FROM [Bare] WHERE ([Lap].[Lap].[{lap}])");
        let joined = axis_in(&model, &q(&format!("NONEMPTY(CROSSJOIN({nooks}, {gauges}))")), 0);
        assert_eq!(axis_in(&model, &q(&format!("NONEMPTYCROSSJOIN({nooks}, {gauges})")), 0), joined, "{lap}");
        if lap == "l1" {
            assert_eq!(joined, strs(&["n1|g1", "n3|g1", "n3|g2", "n4|gnote"]));
        } else {
            assert_eq!(joined, strs(&["n1|g2"]));
        }
        let first = axis_in(&model, &q(&format!("HEAD(NONEMPTY(CROSSJOIN({nooks}, {gauges})), 2)")), 0);
        assert_eq!(first[..], joined[..joined.len().min(2)], "{lap}");
    }
    // One set, the other from the slicer; and totals among the members (the
    // cells are then read, as before).
    let q = format!("SELECT {{NONEMPTY({nooks})}} ON 0 FROM [Bare] WHERE ([Lap].[Lap].[l1], [Gauge].[Gauge].[g1])");
    assert_eq!(axis_in(&model, &q, 0), strs(&["n1", "n3"]));
    let q = format!("SELECT {{NONEMPTY({S})}} ON 0 FROM [Bare] WHERE ([Lap].[Lap].[l1], [Gauge].[Gauge].[GSum])");
    assert_eq!(axis_in(&model, &q, 0), strs(&["n1", "NAll", "NTwo"]));
}

/// A filter of a set of the query inside a member is worked out once per
/// context outside the set's hierarchy, not once per cell: the same values
/// as cell by cell, different where the rest of the context differs.
#[test]
fn a_filter_of_a_query_set_is_the_same_down_its_own_hierarchy() {
    let (_d, db) = racks();
    let model = db.model();
    let q = mdx::parse_query(
        concat!("WITH SET [Some] AS {", name_prefix!(), "SUBSETALL([Nook].[Nook])} \
         MEMBER [Gauge].[Gauge].[Big] AS COUNT(FILTER([Some], [Gauge].[Gauge].[g1] > 3)) \
         MEMBER [Gauge].[Gauge].[Own] AS COUNT(FILTER([Some], [Gauge].[Gauge].[g1] >= ([Gauge].[Gauge].[g1], [Nook].[Nook].[n3]))) \
         MEMBER [Gauge].[Gauge].[Mid] AS MEDIAN([Some], [Gauge].[Gauge].[g1]) \n         MEMBER [Gauge].[Gauge].[Dev] AS STDEV([Some], [Gauge].[Gauge].[g1]) \n         SELECT {[Lap].[Lap].[l1], [Lap].[Lap].[l2]} * {[Gauge].[Gauge].[Big], [Gauge].[Gauge].[Own], [Gauge].[Gauge].[Mid], [Gauge].[Gauge].[Dev]} ON 0, {[Some]} ON 1 FROM [Bare]"),
    )
    .unwrap();
    let values = |opts: MdxOptions| -> Vec<Option<f64>> {
        mdx::execute(&model, &q, opts, &AllowAll).unwrap().cells.iter().map(|c| c.value.as_number()).collect()
    };
    let kept = values(MdxOptions::default());
    assert_eq!(kept, values(MdxOptions { cell_by_cell: true, ..MdxOptions::default() }));
    // (l1: n1 = 5 and the totals over it; l2 holds nothing at g1.)
    assert!(kept[0].is_some_and(|n| n >= 2.0), "{kept:?}");
    assert_ne!(kept[0], kept[4]);
    assert!(kept[3].is_some_and(|n| n > 0.0), "{kept:?}");
    for row in kept.chunks(8) {
        assert_eq!(row, &kept[..8]);
    }
}

/// An item of an ordered set of the query, taken at every cell of a
/// member, takes as much of the kept order as it needs: the same member as
/// cell by cell, at any place and past the end.
#[test]
fn an_item_of_a_kept_order_is_the_item_of_the_whole_order() {
    let (_d, db) = racks();
    let model = db.model();
    let member = |name: &str, place: usize| {
        format!(
            "MEMBER [Gauge].[Gauge].[{name}] AS ORDER([Some], [Gauge].[Gauge].[g1], BDESC).ITEM({place}).ITEM(0).Name"
        )
    };
    let q = mdx::parse_query(&format!(
        "WITH SET [Some] AS {{{NAME_PREFIX}SUBSETALL([Nook].[Nook])}} {} {} {} {} \
         MEMBER [Gauge].[Gauge].[Top] AS TOPCOUNT([Some], 3, [Gauge].[Gauge].[g1]).ITEM(2).ITEM(0).Name \
         SELECT {{[Gauge].[Gauge].[First], [Gauge].[Gauge].[Second], [Gauge].[Gauge].[Fifth], [Gauge].[Gauge].[Far], [Gauge].[Gauge].[Top]}} ON 0, \
         {{[Some]}} ON 1 FROM [Bare] WHERE ([Lap].[Lap].[l1])",
        member("First", 0),
        member("Second", 1),
        member("Fifth", 4),
        member("Far", 500)
    ))
    .unwrap();
    let values = |opts: MdxOptions| -> Vec<String> {
        mdx::execute(&model, &q, opts, &AllowAll).unwrap().cells.iter().map(|c| format!("{:?}", c.value)).collect()
    };
    let kept = values(MdxOptions::default());
    assert_eq!(kept, values(MdxOptions { cell_by_cell: true, ..MdxOptions::default() }));
    assert_ne!(kept[0], kept[1]);
    assert_ne!(kept[1], kept[2]);
    for row in kept.chunks(5) {
        assert_eq!(row, &kept[..5]);
    }
}

/// An item of a set function's result at a place written out stops the
/// function where the item is reached: the same member as the item of the
/// whole result (asked for at a place worked out, which stops nothing),
/// over members and over tuples of two hierarchies, sets of the query and
/// sets made at the cell, cell by cell too.
#[test]
fn an_item_of_a_set_function_is_the_item_of_its_whole_result() {
    let (_d, db) = racks();
    let model = db.model();
    let me = "[Nook].[Nook].CurrentMember";
    let sets = [
        "FILTER([Some], [Gauge].[Gauge].[g1] > 2)".to_string(),
        "FILTER([Pairs], [Gauge].[Gauge].[g1] > 0 OR [Gauge].[Gauge].[g2] > 0)".to_string(),
        format!("FILTER(EXCEPT([Some], {{{me}}}), [Gauge].[Gauge].[g1] > 2)"),
        format!("EXCEPT([Some], {{{me}}})"),
        format!("EXCEPT([Pairs], {{({me}, [Lap].[Lap].[l1])}})"),
        "INTERSECT([Pairs], TAIL([Pairs], 20))".to_string(),
        format!("EXCEPT({{[Some], [Some]}}, {{{me}}})"),
        format!("INTERSECT({{{me}, [Some], [Some]}}, [Some])"),
        "CROSSJOIN([Some], {[Lap].[Lap].[l2], [Lap].[Lap].[l1]})".to_string(),
        format!("{{{{{me}, [Some]}} * {{[Lap].[Lap].[l2], [Lap].[Lap].[l1]}}}}"),
        format!("GENERATE([Some], {{{me}}})"),
        format!("GENERATE([Pairs], {{{me}}})"),
        format!("GENERATE([Pairs], {{({me}, [Lap].[Lap].CurrentMember)}})"),
        format!("GENERATE([Some], {{{me}, [Nook].[Nook].[n1]}}, ALL)"),
        "UNION([Some], [Some])".to_string(),
        format!("DISTINCT({{{me}, [Some], [Some]}})"),
        format!("{{{{{me}}} + [Some]}}"),
        format!("{{{{[Some]}} - {{{me}}}}}"),
        format!("{{[Some] - {{{me}}}}}"),
        format!("FILTER(FILTER([Some], [Gauge].[Gauge].[g1] > 2), NOT ({me} IS [Nook].[Nook].[n1]))"),
        format!("HIERARCHIZE({{{me}, [Some]}})"),
        format!("HIERARCHIZE({{[Pairs], ({me}, [Lap].[Lap].[l2])}})"),
        format!("DESCENDANTS({me}.Parent)"),
        format!("{NAME_PREFIX}FILTERBYLEVEL(DESCENDANTS({me}.Parent), 0)"),
        format!("TAIL(EXCEPT([Some], {{{me}}}), 3)"),
        format!("UNION({{{me}}}, [Some], ALL)"),
        format!("UNORDER(EXCEPT([Some], {{{me}}}))"),
        "DRILLDOWNMEMBER({[Nook].[Nook].[NAll], [Nook].[Nook].[NTwo]}, {[Nook].[Nook].[NTwo]})".to_string(),
        concat!(name_prefix!(), "DRILLDOWNMEMBER({[Nook].[Nook].[NTwo], [Nook].[Nook].[NAll]}, ALL, RECURSIVE)")
            .to_string(),
    ];
    let places = [0, 1, 3, 17, 500];
    let mut members = String::new();
    let mut columns = Vec::new();
    for (i, set) in sets.iter().enumerate() {
        for place in places {
            for (kind, at) in [("a", place.to_string()), ("b", format!("{place} + 0"))] {
                members += &format!(" MEMBER [Gauge].[Gauge].[{kind}{i}x{place}] AS {set}.ITEM({at}).ITEM(0).Name");
                columns.push(format!("[Gauge].[Gauge].[{kind}{i}x{place}]"));
            }
        }
    }
    let q = mdx::parse_query(&format!(
        "WITH SET [Some] AS {{{NAME_PREFIX}SUBSETALL([Nook].[Nook])}} \
         SET [Pairs] AS {{[Some] * {{[Lap].[Lap].[l1], [Lap].[Lap].[l2]}}}}{members} \
         SELECT {{{}}} ON 0, {{[Some]}} ON 1 FROM [Bare]",
        columns.join(", ")
    ))
    .unwrap();
    let values = |opts: MdxOptions| -> Vec<String> {
        mdx::execute(&model, &q, opts, &AllowAll).unwrap().cells.iter().map(|c| format!("{:?}", c.value)).collect()
    };
    let stopped = values(MdxOptions::default());
    assert_eq!(stopped, values(MdxOptions { cell_by_cell: true, ..MdxOptions::default() }));
    let width = columns.len();
    for (r, row) in stopped.chunks(width).enumerate() {
        for (i, pair) in row.chunks(2).enumerate() {
            assert_eq!(pair[0], pair[1], "row {r}, {}", columns[i * 2]);
        }
    }
    // (Members were found, and not the same one everywhere.)
    let first = |row: usize, set: usize| &stopped[row * width + set * places.len() * 2];
    assert!(first(0, 0).contains("n1"), "{}", first(0, 0));
    assert_ne!(first(0, 3), first(1, 3));
    // (The second of the pairs: the first row lost its own first pair.)
    assert_ne!(stopped[4 * places.len() * 2 + 2], stopped[width + 4 * places.len() * 2 + 2]);
    assert_ne!(stopped[0], stopped[2]);
}

/// The count of a set compared with a number written out makes the set as
/// far as the comparison needs: the same answer as the whole count gives
/// (compared with a number worked out, which stops nothing), for every
/// comparison, either way round, and cell by cell.
#[test]
fn a_count_compared_with_a_number_is_the_whole_count_compared() {
    let (_d, db) = racks();
    let model = db.model();
    let me = "[Nook].[Nook].CurrentMember";
    let counts = [
        "COUNT(FILTER([Some], [Gauge].[Gauge].[g1] > 2))".to_string(),
        format!("COUNT(EXCEPT({{{me}.Children}}, {{[Nook].[Nook].[n1]}}))"),
        format!("{{{me}.Children}}.Count"),
        format!("FILTER({{{me}.Children}}, [Gauge].[Gauge].[g1] > 3).Count"),
        format!("COUNT(GENERATE({{{me}.Children}}, {{{me}, [Nook].[Nook].[n1]}}, ALL))"),
        format!("COUNT(CROSSJOIN({{{me}.Children}}, {{[Lap].[Lap].[l1], [Lap].[Lap].[l2]}}))"),
    ];
    let mut members = String::new();
    let mut columns = Vec::new();
    let mut add = |name: String, value: String| {
        members += &format!(" MEMBER [Gauge].[Gauge].[{name}] AS IIF({value}, 1, 0)");
        columns.push(format!("[Gauge].[Gauge].[{name}]"));
    };
    for (i, count) in counts.iter().enumerate() {
        for (o, op) in ["=", "<>", "<", "<=", ">", ">="].iter().enumerate() {
            for n in [0, 1, 2, 3, 12, 24] {
                add(format!("a{i}o{o}n{n}"), format!("{count} {op} {n}"));
                add(format!("b{i}o{o}n{n}"), format!("{count} {op} {n} + 0"));
                add(format!("c{i}o{o}n{n}"), format!("{n} {op} {count}"));
                add(format!("d{i}o{o}n{n}"), format!("{n} + 0 {op} {count}"));
            }
        }
    }
    let q = mdx::parse_query(&format!(
        "WITH SET [Some] AS {{{NAME_PREFIX}SUBSETALL([Nook].[Nook])}}{members}          SELECT {{{}}} ON 0, {{[Some]}} ON 1 FROM [Bare]",
        columns.join(", ")
    ))
    .unwrap();
    let values = |opts: MdxOptions| -> Vec<String> {
        mdx::execute(&model, &q, opts, &AllowAll).unwrap().cells.iter().map(|c| format!("{:?}", c.value)).collect()
    };
    let stopped = values(MdxOptions::default());
    assert_eq!(stopped, values(MdxOptions { cell_by_cell: true, ..MdxOptions::default() }));
    for (r, row) in stopped.chunks(columns.len()).enumerate() {
        for (i, pair) in row.chunks(2).enumerate() {
            assert_eq!(pair[0], pair[1], "row {r}, {}", columns[i * 2]);
        }
    }
    // (Both answers are given somewhere.)
    assert!(stopped.iter().any(|v| v.contains('1')) && stopped.iter().any(|v| v.contains('0')));
}

/// A function that drops tuples (a filter, a difference, doubles taken
/// out, a level kept) asks the set under it for its first tuples, and for
/// four times as many when those were not enough: the same members as
/// from the whole set, where what passes lies far down a long set, and
/// where nothing does.
#[test]
fn a_set_asked_for_piece_by_piece_gives_what_the_whole_gives() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("P", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "Rung".into() }, Op::CreateDimension { name: "Dial".into() }];
    ops.push(add("Rung", "RAll", ElementType::Consolidated));
    for i in 0..1500 {
        ops.push(add("Rung", &format!("r{i}"), ElementType::Numeric));
        ops.push(edge("Rung", "RAll", &format!("r{i}")));
    }
    ops.extend([add("Dial", "d1", ElementType::Numeric), add("Dial", "d2", ElementType::Numeric)]);
    ops.push(Op::CreateCube { name: "Far".into(), dimensions: vec!["Rung".into(), "Dial".into()] });
    db.execute(ops).unwrap();
    // (Values far down the set: past the first 64, 256 and 1,024.)
    for (i, v) in [(70, 1.0), (300, 2.0), (301, 3.0), (1100, 4.0), (1499, 5.0)] {
        db.write_cell("Far", &[ElementSpec::new(format!("r{i}")), ElementSpec::new("d1")], CellValue::Number(v))
            .unwrap();
    }
    let model = db.model();
    let me = "[Rung].[Rung].CurrentMember";
    let over = |n: u32| format!("([Dial].[Dial].[d1]) > {n}");
    let sets = [
        format!("FILTER(EXCEPT([Leaves], {{{me}}}), {})", over(0)),
        format!("FILTER(EXCEPT([Leaves], {{{me}}}), {})", over(3)),
        format!("FILTER(EXCEPT([Leaves], {{{me}}}), {})", over(9)),
        format!("FILTER(FILTER([Leaves], {}), {})", over(0), over(2)),
        format!("FILTER({{{me}, [Leaves]}}, {})", over(3)),
        format!("EXCEPT({{{me}, [Leaves]}}, HEAD([Leaves], 1200))"),
        format!("INTERSECT({{{me}, [Leaves]}}, TAIL([Leaves], 100))"),
        format!("DISTINCT({{HEAD([Leaves], 400), HEAD([Leaves], 400), {me}, [Leaves]}})"),
        format!("UNION({{HEAD([Leaves], 400)}}, {{HEAD([Leaves], 400), {me}}}, [Leaves])"),
        format!("{{{{HEAD([Leaves], 400), {me}}} - HEAD([Leaves], 390)}}"),
        format!("{NAME_PREFIX}FILTERBYLEVEL({{[Rung].[Rung].[RAll], {me}, [Rung].[Rung].[RAll], [Leaves]}}, 0)"),
        format!("{NAME_PREFIX}FILTERBYLEVEL(DESCENDANTS({me}.Parent), 0)"),
        format!("FILTER(DESCENDANTS({me}.Parent), {})", over(1)),
    ];
    let places = [0, 1, 2, 5, 70, 1600];
    let mut members = String::new();
    let mut columns = Vec::new();
    for (i, set) in sets.iter().enumerate() {
        for place in places {
            members += &format!(" MEMBER [Dial].[Dial].[a{i}x{place}] AS {set}.ITEM({place}).ITEM(0).Name");
            columns.push(format!("[Dial].[Dial].[a{i}x{place}]"));
        }
        members += &format!(" MEMBER [Dial].[Dial].[c{i}] AS IIF(COUNT({set}) > 2, 'more', 'fewer')");
        columns.push(format!("[Dial].[Dial].[c{i}]"));
    }
    let q = mdx::parse_query(&format!(
        "WITH SET [Leaves] AS {{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([Rung].[Rung])}}, 0)}}{members} \
         SELECT {{{}}} ON 0, {{[Rung].[Rung].[r0], [Rung].[Rung].[r70], [Rung].[Rung].[r300], [Rung].[Rung].[r1499]}} ON 1 FROM [Far]",
        columns.join(", ")
    ))
    .unwrap();
    let values = |opts: MdxOptions| -> Vec<String> {
        mdx::execute(&model, &q, opts, &AllowAll).unwrap().cells.iter().map(|c| format!("{:?}", c.value)).collect()
    };
    let pulled = values(MdxOptions::default());
    let whole = values(MdxOptions { cell_by_cell: true, ..MdxOptions::default() });
    for (i, (p, w)) in pulled.iter().zip(&whole).enumerate() {
        assert_eq!(p, w, "row {}, {}", i / columns.len(), columns[i % columns.len()]);
    }
    // (What passes far down was found: the first over 0 for the row at r0
    // is r70, for the row at r70 it is r300; the first over 3 is r1100.)
    let width = places.len() + 1;
    assert!(pulled[0].contains("r70"), "{}", pulled[0]);
    assert!(pulled[columns.len()].contains("r300"), "{}", pulled[columns.len()]);
    assert!(pulled[width].contains("r1100"), "{}", pulled[width]);
    assert!(pulled[width - 1].contains("more") && pulled[2 * width - 1].contains("fewer"));
}
