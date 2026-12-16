//! Process runs as transactions, tried from the outside: what every way a
//! run ends keeps and what it undoes, for every kind of change a process
//! makes; processes called by processes; the Metadata pass before the Data
//! pass; what a run reads of its own changes and what others read
//! meanwhile; loads that are rolled back.
//!
//! What is expected is what docs/processes.md says ("Commit and rollback",
//! "Execution, statuses and error logs"). A test that fails for a defect of
//! the engine is marked `#[ignore = "finding: ..."]`.
//!
//! A run that is rolled back cannot say what it saw in a cell, so the
//! processes here write what they read to `seen.txt` with `ASCIIOutput`:
//! files are not part of the transaction (a file is flushed when its
//! procedure ends, however the run ends).

use saltydb_core::name_prefix;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use saltydb_core::config::SyncMode;
use saltydb_core::{CellValue, Database, DatabaseConfig, ElementId, ElementSpec, ElementType, Op};
use saltydb_ti::{self as ti, DataSource, ParamValue, Parameter, Process, SourceValue, Status, VarKind, Variable};

// ---------------------------------------------------------------------------
// The model and the helpers
// ---------------------------------------------------------------------------

/// A database in a directory of its own.
struct Db {
    dir: tempfile::TempDir,
    db: Arc<Database>,
}

impl std::ops::Deref for Db {
    type Target = Arc<Database>;
    fn deref(&self) -> &Arc<Database> {
        &self.db
    }
}

fn config(dir: &Path) -> DatabaseConfig {
    let mut c = DatabaseConfig::in_dir("T", dir);
    c.storage.sync_mode = SyncMode::Never;
    c
}

fn element(d: &str, n: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: d.into(), hierarchy: String::new(), name: n.into(), element_type: t }
}

fn edge(d: &str, parent: &str, child: &str) -> Op {
    Op::AddEdge {
        dimension: d.into(),
        hierarchy: String::new(),
        parent: parent.into(),
        child: child.into(),
        weight: 1.0,
    }
}

fn specs(at: &[&str]) -> Vec<ElementSpec> {
    at.iter().map(|e| ElementSpec::new(*e)).collect()
}

/// `Depot`: All Depots { North { n1, n2 }, South { s1, s2 } }, with the
/// attributes Manager (text; n1: Ana) and Area (number; n1: 12) and the
/// subset Pick (n1, s1). `Measure`: Units, Price, Value, Note (text).
/// Cubes `Stock` (n1 10, n2 20, s1 30 Units; n1 Note "seed"; the view
/// Board) and `Ledger` (s2 4 Units), both of Depot and Measure.
fn open() -> Db {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(config(dir.path())).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "Depot".into() }];
    for n in ["All Depots", "North", "South"] {
        ops.push(element("Depot", n, ElementType::Consolidated));
    }
    for n in ["n1", "n2", "s1", "s2"] {
        ops.push(element("Depot", n, ElementType::Numeric));
    }
    for (p, c) in [
        ("All Depots", "North"),
        ("All Depots", "South"),
        ("North", "n1"),
        ("North", "n2"),
        ("South", "s1"),
        ("South", "s2"),
    ] {
        ops.push(edge("Depot", p, c));
    }
    ops.push(Op::CreateDimension { name: "Measure".into() });
    for n in ["Units", "Price", "Value"] {
        ops.push(element("Measure", n, ElementType::Numeric));
    }
    ops.push(element("Measure", "Note", ElementType::String));
    for cube in ["Stock", "Ledger"] {
        ops.push(Op::CreateCube { name: cube.into(), dimensions: vec!["Depot".into(), "Measure".into()] });
    }
    db.execute(ops).unwrap();
    let db = Db { dir, db };
    let mut p = prolog(
        "AttrInsert('Depot', '', 'Manager', 'S'); AttrInsert('Depot', 'Manager', 'Area', 'N');\n\
         SubsetCreate('Depot', 'Pick'); SubsetElementInsert('Depot', 'Pick', 'n1', 1); SubsetElementInsert('Depot', 'Pick', 's1', 2);\n\
         ViewCreate('Stock', 'Board');",
    );
    p.epilog = "AttrPutS('Ana', 'Depot', 'n1', 'Manager'); AttrPutN(12, 'Depot', 'n1', 'Area');".into();
    ok(&db, &p);
    for (cube, depot, v) in [("Stock", "n1", 10.0), ("Stock", "n2", 20.0), ("Stock", "s1", 30.0), ("Ledger", "s2", 4.0)]
    {
        db.write_cell(cube, &specs(&[depot, "Units"]), v).unwrap();
    }
    db.write_cell("Stock", &specs(&["n1", "Note"]), "seed").unwrap();
    db
}

impl Db {
    /// Shuts the database down and opens it again from its directory.
    fn reopen(self) -> Db {
        self.db.shutdown().unwrap();
        let Db { dir, db } = self;
        drop(db);
        let db = Database::open(config(dir.path())).unwrap();
        Db { dir, db }
    }
}

fn env(dir: &Path) -> ti::Env {
    ti::Env {
        file_root: dir.to_path_buf(),
        user: "admin".into(),
        max_depth: 16,
        security_access: true,
        hash_password: None,
        verify_password: None,
        sandbox: None,
        hooks: None,
        allow_commands: false,
        commands_inherit_environment: true,
        files_anywhere: false,
        refuse: None,
    }
}

fn prolog(code: &str) -> Process {
    let mut p = Process::new("zRun");
    p.prolog = code.into();
    p
}

/// A process of four procedures.
fn four(prolog: &str, metadata: &str, data: &str, epilog: &str) -> Process {
    let mut p = Process::new("zRun");
    p.prolog = prolog.into();
    p.metadata = metadata.into();
    p.data = data.into();
    p.epilog = epilog.into();
    p
}

/// The four depots with a quantity each (s2: 40, where `Ledger` holds 4).
const FOUR: &str = "n1,1\nn2,2\ns1,3\ns2,40\n";

/// The four depots with 1, 2, 3 and 4.
const TEN: &str = "n1,1\nn2,2\ns1,3\ns2,4\n";

/// Gives a process a text file as its source: `vDepot` (text), `vQty` (number).
fn sourced(db: &Db, mut p: Process, records: &str) -> Process {
    let file = format!("{}.csv", p.name);
    std::fs::write(db.dir.path().join(&file), records).unwrap();
    p.data_source = DataSource {
        kind: "ASCII".into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text(file)),
            ("asciiDelimiterType".into(), SourceValue::Text("Character".into())),
        ],
    };
    let var = |name: &str, kind, position| Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 };
    p.variables = vec![var("vDepot", VarKind::String, 1), var("vQty", VarKind::Numeric, 2)];
    p
}

fn param(name: &str, value: ParamValue) -> Parameter {
    let kind = if matches!(value, ParamValue::Number(_)) { VarKind::Numeric } else { VarKind::String };
    Parameter { name: name.into(), prompt: String::new(), value, kind }
}

fn store(db: &Db, name: &str, code: &str) {
    let mut p = prolog(code);
    p.name = name.into();
    store_process(db, p);
}

fn store_process(db: &Db, p: Process) {
    db.execute(vec![Op::SetProcess { process: p }]).unwrap();
}

#[track_caller]
fn run(db: &Db, p: &Process) -> ti::Outcome {
    let _ = std::fs::remove_file(db.dir.path().join("seen.txt"));
    ti::execute_definition(&db.db, p, &[], &env(db.dir.path())).unwrap()
}

fn lines(o: &ti::Outcome) -> Vec<String> {
    o.log.as_ref().map(|l| l.lines.clone()).unwrap_or_default()
}

/// Runs a process that must end well.
#[track_caller]
fn ok(db: &Db, p: &Process) {
    let o = run(db, p);
    assert_eq!(o.status, Status::CompletedSuccessfully, "{:?} {:?}", lines(&o), o.child_logs);
}

/// A file a run wrote with `ASCIIOutput`: its fields without their quotes,
/// the lines joined with `|`.
#[track_caller]
fn file(db: &Db, name: &str) -> String {
    let text = std::fs::read_to_string(db.dir.path().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    text.lines().map(|l| l.replace('"', "")).collect::<Vec<_>>().join("|")
}

/// What the run wrote to `seen.txt`.
#[track_caller]
fn seen(db: &Db) -> String {
    file(db, "seen.txt")
}

#[track_caller]
fn num(db: &Database, cube: &str, at: &[&str]) -> f64 {
    match db.read_cell(cube, &specs(at)).unwrap() {
        CellValue::Number(n) => n,
        CellValue::String(s) => panic!("a string {s:?} at {at:?}"),
    }
}

#[track_caller]
fn text(db: &Database, cube: &str, at: &[&str]) -> String {
    match db.read_cell(cube, &specs(at)).unwrap() {
        CellValue::String(s) => s,
        CellValue::Number(n) => panic!("a number {n} at {at:?}"),
    }
}

fn has_element(db: &Database, dim: &str, name: &str) -> bool {
    let model = db.model();
    let d = model.dimension(dim).unwrap();
    d.find_in(d.default_hierarchy().unwrap(), name).is_some()
}

/// Everything a reader can see of the database, a line per fact:
/// dimensions with their hierarchies, elements in order, edges and subsets;
/// cubes with their rules and views and every cell that is not empty
/// (every combination of the elements, consolidations, rule cells and the
/// control cubes included: attributes, groups, security); users,
/// processes and what sandboxes hold.
fn state(db: &Database) -> BTreeSet<String> {
    let model = db.model();
    let mut out = BTreeSet::new();
    for d in model.dimensions() {
        for h in d.hierarchies() {
            let names: Vec<String> =
                h.members().map(|id| format!("{}:{}", d.element_name(id), d.element_type(id).as_str())).collect();
            out.insert(format!("dimension {} / {}: {}", d.name(), h.name(), names.join(" ")));
            for e in h.edges() {
                let (p, c) = (d.element_name(e.parent), d.element_name(e.child));
                out.insert(format!("edge {} / {}: {p} > {c} * {}", d.name(), h.name(), e.weight));
            }
            for s in h.subsets() {
                out.insert(format!(
                    "subset {} / {} / {}: {:?} {:?}",
                    d.name(),
                    h.name(),
                    s.name,
                    s.expression,
                    s.elements
                ));
            }
        }
    }
    for c in model.cubes() {
        let rules = model.cube_rules(c).map(|r| r.text.clone());
        out.insert(format!("cube {} of {:?}, rules {rules:?}", c.name(), c.dimensions()));
        for v in model.views(c) {
            out.insert(format!("view {} / {v:?}", c.name()));
        }
        let dims = model.cube_dimensions(c).unwrap();
        let members: Vec<Vec<ElementId>> =
            dims.iter().map(|d| d.default_hierarchy().map(|h| h.members().collect()).unwrap_or_default()).collect();
        let cells: usize = members.iter().map(Vec::len).product();
        if cells == 0 || cells > 200_000 {
            continue;
        }
        let mut at = vec![0usize; members.len()];
        'cells: loop {
            let coords: Vec<ElementId> = at.iter().zip(&members).map(|(i, m)| m[*i]).collect();
            let value = match db.read_cell_ids(&model, c, &coords) {
                Ok(CellValue::Number(0.0)) => None,
                Ok(CellValue::String(s)) if s.is_empty() => None,
                Ok(v) => Some(format!("{v:?}")),
                Err(e) => Some(format!("no value: {e}")),
            };
            if let Some(v) = value {
                let names: Vec<&str> = coords.iter().zip(&dims).map(|(id, d)| d.element_name(*id)).collect();
                out.insert(format!("cell {} {names:?} = {v}", c.name()));
            }
            let mut k = at.len();
            loop {
                if k == 0 {
                    break 'cells;
                }
                k -= 1;
                at[k] += 1;
                if at[k] < members[k].len() {
                    break;
                }
                at[k] = 0;
            }
        }
    }
    for u in model.users() {
        out.insert(format!("user {} enabled {}", u.name, u.enabled));
    }
    for p in model.processes() {
        out.insert(format!("process {}", p.name));
    }
    for s in model.sandboxes() {
        out.insert(format!("sandbox {} / {}", s.owner, s.name));
        for (cube, cells) in s.changes() {
            for cell in cells {
                out.insert(format!("sandbox {} / {} holds {cube} {cell:?}", s.owner, s.name));
            }
        }
    }
    out
}

/// The database reads as it did when `before` was taken.
#[track_caller]
fn unchanged(before: &BTreeSet<String>, db: &Database, what: &str) {
    let after = state(db);
    let gone: Vec<_> = before.difference(&after).collect();
    let new: Vec<_> = after.difference(before).collect();
    assert!(gone.is_empty() && new.is_empty(), "{what}: no longer there {gone:#?}, new {new:#?}");
}

/// How far the logs have got (the catalog's and every shard's).
fn logged(db: &Database) -> u64 {
    db.applied_lsn(None) + (0..db.shard_count()).map(|s| db.applied_lsn(Some(s))).sum::<u64>()
}

/// Waits for a condition, ten seconds at most.
#[track_caller]
fn eventually(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(10), "{what}: not within ten seconds");
        std::thread::sleep(Duration::from_millis(2));
    }
}

// ---------------------------------------------------------------------------
// How a run ends, and what is left of its changes
// ---------------------------------------------------------------------------

/// Numbers, text and increments written in the Prolog, in the records
/// before and in the same procedure, with `stop` called in each of the
/// four procedures in turn: nothing is left, and no log has grown.
fn stopped_in_each_procedure(stop: &str, status: Status, exit_code: i32) {
    for at in ["Prolog", "Metadata", "Data", "Epilog"] {
        let db = open();
        let (before, log) = (state(&db), logged(&db));
        let here = |procedure: &str| if procedure == at { stop } else { "" };
        let p = four(
            &format!(
                "CellPutN(77, 'Stock', 'n1', 'Units'); CellPutS('changed', 'Stock', 'n1', 'Note');\n\
                 CellIncrementN(5, 'Stock', 's1', 'Units');\n{}",
                here("Prolog")
            ),
            &format!("x = 1;\nIF(vDepot @= 's1');\n x = 2; {}\nENDIF;", here("Metadata")),
            &format!(
                "CellPutN(vQty, 'Ledger', vDepot, 'Units'); CellIncrementN(vQty, 'Stock', vDepot, 'Units');\n\
                 CellPutS(vDepot, 'Ledger', vDepot, 'Note');\nIF(vDepot @= 's1');\n x = 3; {}\nENDIF;",
                here("Data")
            ),
            &format!(
                "CellPutS('epilog', 'Ledger', 'n1', 'Note'); CellIncrementN(1, 'Ledger', 's2', 'Price');\n{}",
                here("Epilog")
            ),
        );
        let o = run(&db, &sourced(&db, p, FOUR));
        assert_eq!((o.status, o.exit_code), (status, exit_code), "{stop} in the {at}: {:?}", lines(&o));
        unchanged(&before, &db, &format!("{stop} in the {at}"));
        assert_eq!(logged(&db), log, "{stop} in the {at}: a run that is rolled back logs nothing");
    }
}

/// Hazard: `ProcessError` undoes less in one procedure than in another
/// (docs: "ProcessError (in any procedure, the Epilog included): rolled back").
#[test]
fn an_error_in_any_procedure_undoes_numbers_text_and_increments() {
    stopped_in_each_procedure("ProcessError;", Status::Aborted, 11);
}

/// Hazard: `ProcessRollback` leaves increments (which are added at the
/// commit) or text behind, depending on the procedure it is called in.
#[test]
fn a_rollback_in_any_procedure_undoes_numbers_text_and_increments() {
    stopped_in_each_procedure("ProcessRollback;", Status::RollbackCalled, 20);
}

/// Hazard: `ProcessQuit` in the middle of a source loses the records
/// before it, or runs the rest of the record or the Epilog (docs:
/// "ProcessQuit stops at once, without the Epilog", its changes committed).
#[test]
fn a_quit_in_the_data_pass_keeps_the_records_before_it() {
    let db = open();
    let p = four(
        "CellPutN(8, 'Ledger', 'n1', 'Value');",
        "",
        "CellPutN(vQty, 'Ledger', vDepot, 'Units');\nIF(vDepot @= 's1');\n ProcessQuit;\nENDIF;\nCellPutN(vQty, 'Ledger', vDepot, 'Price');",
        "CellPutS('epilog', 'Ledger', 'n1', 'Note');",
    );
    let o = run(&db, &sourced(&db, p, FOUR));
    assert_eq!((o.status, o.exit_code), (Status::QuitCalled, 9), "{:?}", lines(&o));
    let units = ["n1", "n2", "s1", "s2"].map(|d| num(&db, "Ledger", &[d, "Units"]));
    let price = ["n1", "n2", "s1", "s2"].map(|d| num(&db, "Ledger", &[d, "Price"]));
    // s2 keeps the 4 it had: its record is never read.
    assert_eq!((units, price), ([1.0, 2.0, 3.0, 4.0], [1.0, 2.0, 0.0, 0.0]));
    assert_eq!((num(&db, "Ledger", &["n1", "Value"]), text(&db, "Ledger", &["n1", "Note"])), (8.0, String::new()));
}

/// Hazard: dimension changes waiting for the end of the procedure are
/// dropped when the procedure ends with `ProcessQuit` (its changes are
/// committed: the element inserted before the quit is one of them), or the
/// statements after the quit still run.
#[test]
fn a_quit_in_the_prolog_keeps_the_elements_inserted_before_it() {
    let db = open();
    let o = run(
        &db,
        &prolog(
            "DimensionElementInsert('Depot', '', 'q1', 'N'); DimensionElementComponentAdd('Depot', 'North', 'q1', 1);\n\
             ProcessQuit;\nDimensionElementInsert('Depot', '', 'q2', 'N');",
        ),
    );
    assert_eq!(o.status, Status::QuitCalled, "{:?}", lines(&o));
    assert!(has_element(&db, "Depot", "q1") && !has_element(&db, "Depot", "q2"));
    // It is a child of North: a cell written to it counts there.
    db.write_cell("Stock", &specs(&["q1", "Units"]), 5.0).unwrap();
    assert_eq!(num(&db, "Stock", &["North", "Units"]), 35.0);
}

/// Hazard: `ProcessBreak` in the Metadata pass still runs the Data pass,
/// skips the Epilog, or loses the elements inserted so far (docs:
/// "ProcessBreak stops the data passes and runs the Epilog", committed).
#[test]
fn a_break_in_the_metadata_pass_skips_the_data_pass_and_keeps_its_elements() {
    let db = open();
    let p = four(
        "",
        "DimensionElementInsert('Depot', '', vDepot | 'x', 'N');\nIF(vDepot @= 'n2');\n ProcessBreak;\nENDIF;",
        "CellPutN(vQty, 'Ledger', vDepot, 'Units');",
        "CellPutN(9, 'Ledger', 'n1x', 'Price'); CellPutN(9, 'Ledger', 'n2x', 'Price');",
    );
    let o = run(&db, &sourced(&db, p, FOUR));
    assert_eq!((o.status, o.exit_code), (Status::CompletedSuccessfully, 8), "{:?}", lines(&o));
    assert!(has_element(&db, "Depot", "n1x") && has_element(&db, "Depot", "n2x") && !has_element(&db, "Depot", "s1x"));
    assert_eq!((num(&db, "Ledger", &["n1", "Units"]), num(&db, "Ledger", &["s2", "Units"])), (0.0, 4.0));
    assert_eq!((num(&db, "Ledger", &["n1x", "Price"]), num(&db, "Ledger", &["n2x", "Price"])), (9.0, 9.0));
}

/// Hazard: `ItemReject` in the Prolog ends the run, or undoes what the
/// Prolog wrote (docs: "in the Prolog and Epilog, it ends the procedure";
/// a run with messages is committed).
#[test]
fn a_reject_in_the_prolog_ends_the_prolog_alone() {
    let db = open();
    let p = four(
        "CellPutN(1, 'Ledger', 'n1', 'Units');\nItemReject('not this one');\nCellPutN(2, 'Ledger', 'n1', 'Price');",
        "",
        "CellIncrementN(vQty, 'Ledger', vDepot, 'Value');",
        "CellPutS('done', 'Ledger', 'n2', 'Note');",
    );
    let o = run(&db, &sourced(&db, p, FOUR));
    assert_eq!((o.status, o.exit_code), (Status::CompletedWithMessages, 5), "{:?}", lines(&o));
    assert_eq!((num(&db, "Ledger", &["n1", "Units"]), num(&db, "Ledger", &["n1", "Price"])), (1.0, 0.0));
    assert_eq!(
        (num(&db, "Ledger", &["All Depots", "Value"]), text(&db, "Ledger", &["n2", "Note"])),
        (46.0, "done".into())
    );
}

/// Hazard: `ItemSkip` and `ItemReject` undo what their record wrote before
/// them (nothing is undone per record: a run is one transaction), or run
/// the rest of the record.
#[test]
fn a_skip_and_a_reject_keep_what_the_record_wrote_before_them() {
    let db = open();
    let p = four(
        "",
        "",
        "CellPutN(vQty, 'Ledger', vDepot, 'Units');\nIF(vDepot @= 'n2');\n ItemSkip;\nENDIF;\n\
         IF(vDepot @= 's1');\n ItemReject('rejected');\nENDIF;\nCellPutN(vQty, 'Ledger', vDepot, 'Price');",
        "",
    );
    let o = run(&db, &sourced(&db, p, FOUR));
    assert_eq!(o.status, Status::CompletedWithMessages, "{:?}", lines(&o));
    let units = ["n1", "n2", "s1", "s2"].map(|d| num(&db, "Ledger", &[d, "Units"]));
    let price = ["n1", "n2", "s1", "s2"].map(|d| num(&db, "Ledger", &[d, "Price"]));
    assert_eq!((units, price), ([1.0, 2.0, 3.0, 40.0], [1.0, 0.0, 0.0, 40.0]));
}

/// Hazard: with `OnMinorErrorDoItemSkip` a minor error undoes the writes of
/// its record made before it, or the rest of the record still runs (docs:
/// "a minor error in Metadata or Data skips the rest of the record").
#[test]
fn a_minor_error_that_skips_the_record_keeps_the_writes_before_it() {
    let db = open();
    let p = four(
        "OnMinorErrorDoItemSkip = 1;",
        "",
        "CellPutN(vQty, 'Ledger', vDepot, 'Units');\nCellPutN(vQty, 'Ledger', vDepot | IF(vDepot @= 'n2', 'zz', ''), 'Value');\n\
         CellPutN(vQty, 'Ledger', vDepot, 'Price');",
        "",
    );
    let o = run(&db, &sourced(&db, p, FOUR));
    assert_eq!((o.status, o.exit_code), (Status::HasMinorErrors, 7), "{:?}", lines(&o));
    let of = |m: &str| ["n1", "n2", "s1", "s2"].map(|d| num(&db, "Ledger", &[d, m]));
    assert_eq!(
        (of("Units"), of("Value"), of("Price")),
        ([1.0, 2.0, 3.0, 40.0], [1.0, 0.0, 3.0, 40.0], [1.0, 0.0, 3.0, 40.0])
    );
}

/// Hazard: a serious error in the middle of a source (a cube that does
/// not exist, a wrong number of elements, an unknown variable in `Expand`)
/// leaves the records read before it, the Prolog's writes or the elements
/// inserted directly (docs: "A serious error: rolled back").
#[test]
fn a_serious_error_in_the_middle_of_a_source_undoes_every_record() {
    for fails in [
        "CellPutN(1, 'NoSuchCube', vDepot, 'Units');",
        "CellPutN(1, 'Ledger', vDepot);",
        "t = Expand('%vNoSuchVariable%');",
    ] {
        let db = open();
        let (before, log) = (state(&db), logged(&db));
        let p = four(
            "CellPutN(77, 'Stock', 'n1', 'Units'); t = '';",
            "",
            &format!(
                "CellPutN(vQty, 'Ledger', vDepot, 'Units'); CellIncrementN(vQty, 'Stock', vDepot, 'Units');\n\
                 DimensionElementInsertDirect('Depot', '', vDepot | 'x', 'N');\nIF(vDepot @= 's1');\n {fails}\nENDIF;"
            ),
            "CellPutS('epilog', 'Ledger', 'n1', 'Note');",
        );
        let o = run(&db, &sourced(&db, p, FOUR));
        assert_eq!((o.status, o.exit_code), (Status::Aborted, 11), "{fails}: {:?}", lines(&o));
        unchanged(&before, &db, fails);
        assert_eq!(logged(&db), log, "{fails}");
    }
}

/// Hazard: a run that fails where it creates what is there already (a
/// serious error) leaves the dimension, cube, subset and cells it made
/// before in the Prolog and the Epilog.
#[test]
fn creating_what_is_there_undoes_what_the_run_built_before() {
    let db = open();
    let before = state(&db);
    let mut p = prolog("DimensionCreate('Kiln'); DimensionElementInsert('Kiln', '', 'k1', 'N');");
    p.epilog = "CubeCreate('Firing', 'Kiln', 'Measure'); CellPutN(3, 'Firing', 'k1', 'Units'); SubsetCreate('Depot', 'Mine');\n\
                ASCIIOutput('seen.txt', NumberToString(CellGetN('Firing', 'k1', 'Units')));\n\
                CubeCreate('Stock', 'Depot', 'Measure');\nCellPutN(4, 'Firing', 'k1', 'Units');"
        .into();
    let o = run(&db, &p);
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    assert_eq!(seen(&db), "3", "the run had built its cube");
    unchanged(&before, &db, "a cube created twice");
}

/// Hazard: a run cancelled in the middle of its Data pass (after a
/// Metadata pass that inserted elements, with cells written, increments
/// waiting, a temporary subset and elements inserted directly) leaves
/// part of it. The run says it has reached its Data pass through a file
/// the Metadata pass writes (flushed when that pass ends), then loops at
/// the third record until it is cancelled.
#[test]
fn a_cancel_in_the_middle_of_a_source_undoes_everything() {
    use saltydb_core::cancel::{self, Token};
    let db = open();
    let (before, log) = (state(&db), logged(&db));
    let p = four(
        "CellPutN(77, 'Stock', 'n1', 'Units'); SubsetCreate('Depot', 'Scratch', 1); CellPutS('changed', 'Stock', 'n1', 'Note');",
        "DimensionElementInsert('Depot', '', vDepot | 'm', 'N');\nASCIIOutput('reached.txt', vDepot);",
        "CellIncrementN(vQty, 'Stock', vDepot, 'Units'); CellPutN(vQty, 'Ledger', vDepot | 'm', 'Units');\n\
         DimensionElementInsertDirect('Depot', '', vDepot | 'x', 'N');\n\
         IF(vDepot @= 's1');\n i = 0;\n WHILE(i < 1);\n  Sleep(1);\n END;\nENDIF;",
        "CellPutS('epilog', 'Ledger', 'n1', 'Note');",
    );
    let p = sourced(&db, p, FOUR);
    let token = Token::new();
    let (inner, stop, dir) = (db.db.clone(), token.clone(), db.dir.path().to_path_buf());
    let worker = std::thread::spawn(move || {
        cancel::install(Some(stop));
        ti::execute_definition(&inner, &p, &[], &env(&dir)).map(|o| o.status)
    });
    let reached = db.dir.path().join("reached.txt");
    eventually("the Data pass", || std::fs::read_to_string(&reached).is_ok_and(|t| t.contains("s2")));
    token.cancel();
    let ended = worker.join().unwrap();
    assert!(ended.is_err(), "a cancelled run fails: {ended:?}");
    unchanged(&before, &db, "a cancelled run");
    assert_eq!(logged(&db), log);
}

/// Hazard: a run whose request is cancelled before its first statement
/// still commits something (its temporary objects' removal, an empty record).
#[test]
fn a_run_cancelled_before_it_starts_changes_nothing() {
    use saltydb_core::cancel::{self, Token};
    let db = open();
    let (before, log) = (state(&db), logged(&db));
    let (inner, dir) = (db.db.clone(), db.dir.path().to_path_buf());
    let worker = std::thread::spawn(move || {
        let token = Token::new();
        token.cancel();
        cancel::install(Some(token));
        let p = prolog("CellPutN(77, 'Stock', 'n1', 'Units'); SubsetCreate('Depot', 'Scratch', 1);");
        ti::execute_definition(&inner, &p, &[], &env(&dir)).map(|o| o.status)
    });
    assert!(worker.join().unwrap().is_err());
    unchanged(&before, &db, "a run cancelled before it started");
    assert_eq!(logged(&db), log);
}

/// Hazard: elements, edges and a hierarchy made with the `Direct`
/// functions (which apply at once) outlive the run that made them when it
/// fails in its Epilog, or the cells written to them stay as orphans.
#[test]
fn direct_dimension_changes_and_a_new_hierarchy_are_undone() {
    let p = |end: &str| {
        four(
            "HierarchyCreate('Depot', 'ByKind'); HierarchyElementInsertDirect('Depot', 'ByKind', '', 'Large', 'C');",
            "",
            "DimensionElementInsertDirect('Depot', '', vDepot | 'x', 'N');\n\
             DimensionElementComponentAddDirect('Depot', 'North', vDepot | 'x', 2);\n\
             CellPutN(vQty, 'Stock', vDepot | 'x', 'Units');",
            &format!(
                "ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'North', 'Units')), NumberToString(DIMSIZ('Depot')),\n\
                 NumberToString(HierarchyExists('Depot', 'ByKind')));\n{end}"
            ),
        )
    };
    let db = open();
    let before = state(&db);
    let o = run(&db, &sourced(&db, p("ProcessError;"), TEN));
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    // North: 30 + 2 x (1 + 2 + 3 + 4); seven elements and four more.
    assert_eq!(seen(&db), "50,11,1");
    unchanged(&before, &db, "direct changes of a run that failed");
    // The same run committed, to know that the functions did something.
    ok(&db, &sourced(&db, p(""), TEN));
    assert_eq!(num(&db, "Stock", &["North", "Units"]), 50.0);
    assert!(db.model().dimension("Depot").unwrap().hierarchy("ByKind").is_some());
}

/// Hazard: an element deleted (with its cells) and an edge removed by a
/// run that is rolled back are not put back, or the element is back
/// without its cells, its attribute values or its place in a subset.
#[test]
fn deleted_elements_and_edges_come_back_with_their_cells() {
    let db = open();
    let before = state(&db);
    let o = run(
        &db,
        &prolog(
            "DimensionElementDeleteDirect('Depot', 'n1'); DimensionElementComponentDeleteDirect('Depot', 'South', 's1');\n\
             ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'All Depots', 'Units')), NumberToString(DIMIX('Depot', 'n1')),\n\
             NumberToString(ELPARN('Depot', 's1')));\nProcessRollback;",
        ),
    );
    assert_eq!(o.status, Status::RollbackCalled, "{:?}", lines(&o));
    // Of 10 + 20 + 30 only n2 is left beneath the total.
    assert_eq!(seen(&db), "20,0,0");
    unchanged(&before, &db, "deletions rolled back");
    assert_eq!(
        (num(&db, "Stock", &["All Depots", "Units"]), text(&db, "Stock", &["n1", "Note"])),
        (60.0, "seed".into())
    );
}

/// Hazard: cubes and a dimension destroyed by a run that fails afterwards
/// stay destroyed, or come back empty (their cells, rules, views, the
/// dimension's attributes and subsets are all part of what is undone).
#[test]
fn destroyed_cubes_and_their_dimension_come_back_with_everything() {
    let db = open();
    db.execute(vec![Op::SetRules { cube: "Stock".into(), rules: Some("['Value'] = N: ['Units'] * 3;".into()) }])
        .unwrap();
    let before = state(&db);
    assert!(before.contains("cell Stock [\"All Depots\", \"Value\"] = Number(180.0)"), "{before:#?}");
    let o = run(
        &db,
        &prolog(
            "CubeDestroy('Stock'); CubeDestroy('Ledger'); DimensionDestroy('Depot');\n\
             ASCIIOutput('seen.txt', NumberToString(CubeExists('Stock')), NumberToString(DimensionExists('Depot')));\nProcessError;",
        ),
    );
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    assert_eq!(seen(&db), "0,0");
    unchanged(&before, &db, "cubes and a dimension destroyed by a run that failed");
}

/// Hazard: `CubeClearData` and `ViewZeroOut` (which empty stored cells in
/// bulk, not cell by cell) are not undone with the run.
#[test]
fn a_cleared_cube_and_a_zeroed_view_come_back() {
    let db = open();
    let before = state(&db);
    let o = run(
        &db,
        &prolog(
            "CubeClearData('Stock'); ViewCreate('Ledger', 'Everything'); ViewZeroOut('Ledger', 'Everything');\n\
             ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'All Depots', 'Units')), CellGetS('Stock', 'n1', 'Note') | '.',\n\
             NumberToString(CellGetN('Ledger', 's2', 'Units')));\nProcessRollback;",
        ),
    );
    assert_eq!(o.status, Status::RollbackCalled, "{:?}", lines(&o));
    assert_eq!(seen(&db), "0,.,0");
    unchanged(&before, &db, "cleared cells of a run rolled back");
}

/// Hazard: rules a run appended stay in force after it failed (their
/// values would show in cells the run never wrote), or rules it destroyed
/// stay destroyed.
#[test]
fn rules_appended_and_rules_destroyed_are_undone() {
    let db = open();
    let before = state(&db);
    let o = run(
        &db,
        &prolog(
            "CubeRuleAppend('Stock', '[''Value''] = N: [''Units''] * 2;', 1);\n\
             ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'All Depots', 'Value')));\nProcessError;",
        ),
    );
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    assert_eq!(seen(&db), "120");
    unchanged(&before, &db, "rules appended by a run that failed");
    assert_eq!(num(&db, "Stock", &["All Depots", "Value"]), 0.0);

    db.execute(vec![Op::SetRules { cube: "Stock".into(), rules: Some("['Value'] = N: ['Units'] * 3;".into()) }])
        .unwrap();
    let before = state(&db);
    let o = run(
        &db,
        &prolog(
            "CubeRuleDestroy('Stock'); CellPutN(1, 'Stock', 'n1', 'Value');\n\
             ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'All Depots', 'Value')));\nProcessRollback;",
        ),
    );
    assert_eq!(o.status, Status::RollbackCalled, "{:?}", lines(&o));
    assert_eq!(seen(&db), "1");
    unchanged(&before, &db, "rules destroyed by a run rolled back");
    assert_eq!(num(&db, "Stock", &["All Depots", "Value"]), 180.0);
}

/// Hazard: an attribute a run inserted, the values it put and an attribute
/// it deleted (attributes live in a control cube and dimension of their
/// own) are not undone with the run's other changes.
#[test]
fn attributes_inserted_put_and_deleted_are_undone() {
    let db = open();
    let before = state(&db);
    let mut p = prolog(
        "AttrInsert('Depot', '', 'Colour', 'S'); AttrPutS('Bo', 'Depot', 'n1', 'Manager'); AttrPutN(99, 'Depot', 'n2', 'Area');",
    );
    p.epilog = "AttrPutS('red', 'Depot', 'n1', 'Colour');\n\
                ASCIIOutput('seen.txt', ATTRS('Depot', 'n1', 'Colour'), ATTRS('Depot', 'n1', 'Manager'), NumberToString(ATTRN('Depot', 'n2', 'Area')));\n\
                AttrDelete('Depot', 'Manager');\nProcessError;"
        .into();
    let o = run(&db, &p);
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    assert_eq!(seen(&db), "red,Bo,99");
    unchanged(&before, &db, "attributes of a run that failed");
    assert_eq!(text(&db, "}ElementAttributes_Depot", &["n1", "Manager"]), "Ana");
}

/// Hazard: a subset a run changed or destroyed and a view it destroyed
/// are not put back as they were when the run is rolled back, or the ones
/// it created stay.
#[test]
fn subsets_and_views_changed_and_destroyed_are_undone() {
    let db = open();
    let before = state(&db);
    let mut p = prolog(
        "SubsetElementInsert('Depot', 'Pick', 'n2', 1); SubsetElementDelete('Depot', 'Pick', 3); SubsetCreate('Depot', 'Extra');\n\
         SubsetElementInsert('Depot', 'Extra', 's2', 1); ViewDestroy('Stock', 'Board'); ViewCreate('Ledger', 'Fresh');\n\
         ASCIIOutput('seen.txt', NumberToString(SubsetGetSize('Depot', 'Pick')), SubsetGetElementName('Depot', 'Pick', 1),\n\
         NumberToString(ViewExists('Stock', 'Board')), NumberToString(ViewExists('Ledger', 'Fresh')));",
    );
    p.epilog = "SubsetDestroy('Depot', 'Pick');\nProcessRollback;".into();
    let o = run(&db, &p);
    assert_eq!(o.status, Status::RollbackCalled, "{:?}", lines(&o));
    assert_eq!(seen(&db), "2,n2,0,1");
    unchanged(&before, &db, "subsets and views of a run rolled back");
}

/// Hazard: a temporary subset or view of a name that is taken hides what
/// has it for the run; when the run ends (in any way) the hidden one is
/// lost, left changed, or the temporary one stays (docs: "One of a name
/// that is taken hides what has it, which is there as it was when the run
/// is over").
#[test]
fn temporary_objects_leave_what_they_hid_however_the_run_ends() {
    let db = open();
    let before = state(&db);
    for (end, status) in [
        ("", Status::CompletedSuccessfully),
        ("ProcessBreak;", Status::CompletedSuccessfully),
        ("ProcessQuit;", Status::QuitCalled),
        ("ProcessError;", Status::Aborted),
        ("ProcessRollback;", Status::RollbackCalled),
        ("CellPutN(1, 'NoSuchCube', 'x');", Status::Aborted),
    ] {
        let o = run(
            &db,
            &prolog(&format!(
                "SubsetCreate('Depot', 'Pick', 1); SubsetElementInsert('Depot', 'Pick', 's2', 1);\n\
                 ViewCreate('Stock', 'Board', 1); SubsetCreate('Depot', 'Scratch', 1); ViewCreate('Ledger', 'Scratch', 1);\n\
                 ASCIIOutput('seen.txt', NumberToString(SubsetGetSize('Depot', 'Pick')), SubsetGetElementName('Depot', 'Pick', 1));\n{end}"
            )),
        );
        assert_eq!(o.status, status, "{end}: {:?}", lines(&o));
        assert_eq!(seen(&db), "1,s2", "{end}: the temporary subset is the one the run sees");
        unchanged(&before, &db, &format!("temporary objects of a run ending with '{end}'"));
    }
}

/// Hazard: what a run wrote into a sandbox (cells, increments worked out
/// against the sandbox, text), a change of the active sandbox, or the
/// deletion of sandboxes stays when the run is rolled back, since a
/// sandbox's cells are not kept in the cube.
#[test]
fn sandbox_writes_and_deleted_sandboxes_are_undone() {
    let db = open();
    db.execute(vec![Op::CreateSandbox { owner: "admin".into(), name: "Plan".into() }]).unwrap();
    let mut inside = env(db.dir.path());
    inside.sandbox = Some(("admin".into(), "Plan".into()));
    let o = ti::execute_definition(
        &db.db,
        &prolog("CellPutN(500, 'Stock', 'n1', 'Units'); CellPutS('planned', 'Stock', 'n2', 'Note');"),
        &[],
        &inside,
    )
    .unwrap();
    assert_eq!(o.status, Status::CompletedSuccessfully, "{:?}", lines(&o));
    let before = state(&db);
    assert_eq!(before.iter().filter(|l| l.starts_with("sandbox admin / Plan holds")).count(), 2, "{before:#?}");
    for end in ["ProcessRollback;", "ProcessError;", "CellPutN(1, 'NoSuchCube', 'x');"] {
        let _ = std::fs::remove_file(db.dir.path().join("seen.txt"));
        let p = prolog(&format!(
            "CellPutN(1, 'Stock', 'n2', 'Units'); CellIncrementN(5, 'Stock', 'n1', 'Units'); CellPutS('again', 'Stock', 'n2', 'Note');\n\
             ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'North', 'Units')), CellGetS('Stock', 'n2', 'Note'));\n{end}"
        ));
        let o = ti::execute_definition(&db.db, &p, &[], &inside).unwrap();
        assert!(matches!(o.status, Status::Aborted | Status::RollbackCalled), "{end}: {:?}", o.status);
        // In the sandbox: 500 + 5 and 1.
        assert_eq!(seen(&db), "506,again", "{end}");
        unchanged(&before, &db, &format!("a run in a sandbox ending with '{end}'"));
    }
    let o = run(
        &db,
        &prolog(
            "ServerActiveSandboxSet('Plan'); SetUseActiveSandboxProperty(1); CellPutN(9, 'Stock', 's1', 'Units');\n\
             ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'All Depots', 'Units')));\nProcessError;",
        ),
    );
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    // 500 + 20 + 9.
    assert_eq!(seen(&db), "529");
    unchanged(&before, &db, "a run that made a sandbox its own and failed");
    let o = run(
        &db,
        &prolog(
            "ServerSandboxesDelete('client:=:admin');\nASCIIOutput('seen.txt', NumberToString(ServerSandboxExists('Plan')));\nProcessRollback;",
        ),
    );
    assert_eq!(o.status, Status::RollbackCalled, "{:?}", lines(&o));
    assert_eq!(seen(&db), "0");
    unchanged(&before, &db, "sandboxes deleted by a run rolled back");
}

/// Hazard: clients and groups a run added (they are made when the
/// procedure ends, as dimension changes are) or deleted are not undone
/// when the run fails in a later procedure.
#[test]
fn clients_and_groups_added_and_deleted_are_undone() {
    let db = open();
    let mut setup = prolog("AddGroup('Crew'); AddClient('Omar');");
    setup.epilog = "AssignClientToGroup('Omar', 'Crew');".into();
    ok(&db, &setup);
    let before = state(&db);
    assert!(before.contains("user Omar enabled true"), "{before:#?}");
    let mut p = prolog("AddGroup('Pickers'); AddClient('Rosa');");
    p.epilog = "AssignClientToGroup('Rosa', 'Pickers'); AssignClientToGroup('Omar', 'Pickers');\nProcessError;".into();
    let o = run(&db, &p);
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    unchanged(&before, &db, "clients and groups of a run that failed");

    let deletes = |end: &str| {
        let mut p = prolog("DeleteClient('Omar'); DeleteGroup('Crew');");
        p.epilog = end.into();
        p
    };
    let o = run(&db, &deletes("ProcessRollback;"));
    assert_eq!(o.status, Status::RollbackCalled, "{:?}", lines(&o));
    unchanged(&before, &db, "clients and groups deleted by a run rolled back");
    // The same run committed, to know that the functions did something.
    ok(&db, &deletes(""));
    assert!(db.model().user("Omar").is_none());
}

/// Hazard: the security cubes a run makes on the way (`}ElementSecurity_`
/// with the first `ElementSecurityPut`, the cell security cube) and the
/// rights it puts into them stay when the run fails: rights nobody
/// committed would then be in force.
#[test]
fn element_and_cell_security_put_by_a_failed_run_are_undone() {
    let db = open();
    ok(&db, &prolog("AddGroup('Crew');"));
    let before = state(&db);
    let mut p =
        prolog("ElementSecurityPut('READ', 'Depot', 'n1', 'Crew'); x = CellSecurityCubeCreate('Stock', '1:0');");
    p.epilog = "CellSecurityPut('NONE', 'Stock', 'n1', 'Crew');\n\
                ASCIIOutput('seen.txt', ElementSecurityGet('Depot', 'n1', 'Crew'), CellSecurityGet('Stock', 'n1', 'Crew'),\n\
                NumberToString(CubeExists('}ElementSecurity_Depot')), NumberToString(CubeExists('}CellSecurity_Stock')));\nProcessError;"
        .into();
    let o = run(&db, &p);
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    assert_eq!(seen(&db), "READ,NONE,1,1");
    unchanged(&before, &db, "security of a run that failed");
}

/// Hazard: files are taken for part of the transaction. They are not: what
/// a run wrote with `ASCIIOutput` and `TextOutput` in each procedure is in
/// the files (flushed when the procedure ends) although the run is rolled
/// back, while its cells are not there.
#[test]
fn files_written_stay_when_the_run_is_rolled_back() {
    for (end, status) in [("ProcessError;", Status::Aborted), ("ProcessRollback;", Status::RollbackCalled)] {
        let db = open();
        let before = state(&db);
        let p = four(
            "ASCIIOutput('prolog.txt', 'prolog', NumberToString(1)); TextOutput('text.txt', 'text');",
            "ASCIIOutput('metadata.txt', vDepot);",
            "CellPutN(vQty, 'Ledger', vDepot, 'Units'); ASCIIOutput('data.txt', vDepot, NumberToString(vQty));",
            &format!("ASCIIOutput('epilog.txt', 'epilog');\n{end}"),
        );
        let o = run(&db, &sourced(&db, p, FOUR));
        assert_eq!(o.status, status, "{:?}", lines(&o));
        unchanged(&before, &db, end);
        assert_eq!(std::fs::read_to_string(db.dir.path().join("prolog.txt")).unwrap(), "\"prolog\",\"1\"\r\n");
        assert_eq!(file(&db, "text.txt"), "text");
        assert_eq!(file(&db, "metadata.txt"), "n1|n2|s1|s2");
        assert_eq!(file(&db, "data.txt"), "n1,1|n2,2|s1,3|s2,40");
        assert_eq!(file(&db, "epilog.txt"), "epilog");
    }
}

/// Hazard: a file open when a serious error ends the run in the middle of
/// a source is left empty or cut short: the lines of the records before
/// the error, and of the failing record before its failing statement, are
/// in it.
#[test]
fn a_file_holds_the_records_before_a_serious_error() {
    let db = open();
    let before = state(&db);
    let p = four(
        "",
        "",
        "ASCIIOutput('data.txt', vDepot);\nCellPutN(vQty, 'Ledger', vDepot, 'Units');\n\
         IF(vDepot @= 's1');\n CellPutN(1, 'NoSuchCube', 'x');\nENDIF;",
        "",
    );
    let o = run(&db, &sourced(&db, p, FOUR));
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    assert_eq!(file(&db, "data.txt"), "n1|n2|s1");
    assert!(lines(&o).iter().any(|l| l.contains("Data Source line (3)")), "{:?}", lines(&o));
    unchanged(&before, &db, "a run that wrote a file and failed");
}

// ---------------------------------------------------------------------------
// Processes called by processes
// ---------------------------------------------------------------------------

/// The processes called in the next two tests: each writes 1 to a cell of
/// its own in `Ledger` and ends in its own way. (Name, code, the cell's
/// depot and measure, what `ExecuteProcess` returns.)
const KIDS: [(&str, &str, &str, &str, i32); 8] = [
    ("KidOk", "CellPutN(1, 'Ledger', 'n1', 'Units');", "n1", "Units", 0),
    ("KidMessage", "CellPutN(1, 'Ledger', 'n2', 'Units');\nItemReject('message');", "n2", "Units", 5),
    ("KidMinor", "CellPutN(1, 'Ledger', 's1', 'Units');\nCellPutN(1, 'Ledger', 'ghost', 'Units');", "s1", "Units", 7),
    ("KidBreak", "CellPutN(1, 'Ledger', 's2', 'Units');\nProcessBreak;", "s2", "Units", 8),
    ("KidQuit", "CellPutN(1, 'Ledger', 'n1', 'Price');\nProcessQuit;", "n1", "Price", 9),
    ("KidError", "CellPutN(1, 'Ledger', 'n2', 'Price');\nProcessError;", "n2", "Price", 11),
    ("KidSerious", "CellPutN(1, 'Ledger', 's1', 'Price');\nCellPutN(1, 'NoSuchCube', 'x');", "s1", "Price", 11),
    ("KidRollback", "CellPutN(1, 'Ledger', 's2', 'Price');\nProcessRollback;", "s2", "Price", 20),
];

/// The Prolog of a caller of every one of `KIDS`, the codes they returned
/// gathered in `s`.
fn calls_the_kids(db: &Db) -> String {
    let mut code = "s = '';\n".to_string();
    for (name, body, ..) in KIDS {
        store(db, name, body);
        code += &format!("r = ExecuteProcess('{name}');\ns = s | NumberToString(r) | ' ';\n");
    }
    code
}

/// What the callers of `KIDS` gather: the codes of the table.
fn kids_codes() -> String {
    KIDS.iter().map(|k| format!("{} ", k.4)).collect()
}

/// Hazard: a called process that fails or rolls back takes its own
/// changes with it (it cannot: the transaction is the caller's; docs:
/// "Its changes stay too"), or takes the caller's; or a wrong exit code
/// reaches the caller.
#[test]
fn a_called_process_leaves_its_changes_however_it_ends() {
    let db = open();
    let code = calls_the_kids(&db) + "CellPutS(s, 'Stock', 'n2', 'Note');";
    let o = run(&db, &prolog(&code));
    assert!(!matches!(o.status, Status::Aborted | Status::RollbackCalled), "{:?}", lines(&o));
    assert_eq!(kids_codes(), "0 5 7 8 9 11 11 20 ");
    assert_eq!(text(&db, "Stock", &["n2", "Note"]), kids_codes());
    for (name, _, depot, measure, _) in KIDS {
        assert_eq!(num(&db, "Ledger", &[depot, measure]), 1.0, "what {name} wrote");
    }
}

/// Hazard: when the caller rolls back, fails or meets a serious error
/// after its called processes are done, the changes of some of them (the
/// ones that ended with a quit, a break or a rollback of their own) are
/// treated as settled and stay.
#[test]
fn a_caller_that_fails_undoes_called_processes_of_every_ending() {
    let db = open();
    let code = calls_the_kids(&db);
    let before = state(&db);
    for (end, status) in [
        ("ProcessRollback;", Status::RollbackCalled),
        ("ProcessError;", Status::Aborted),
        ("CellPutN(1, 'NoSuchCube', 'x');", Status::Aborted),
        ("r = ExecuteProcess('NoSuchProcess');", Status::Aborted),
    ] {
        let o = run(&db, &prolog(&format!("{code}ASCIIOutput('seen.txt', s);\n{end}")));
        assert_eq!(o.status, status, "{end}: {:?}", lines(&o));
        assert_eq!(seen(&db), kids_codes(), "{end}");
        unchanged(&before, &db, &format!("a caller ending with '{end}'"));
    }
}

/// Hazard: `ProcessQuit` in a called process ends the caller too (or the
/// called process's Epilog still runs): it ends the called process alone,
/// the caller goes on with 9 and runs its own Epilog.
#[test]
fn a_called_process_that_quits_stops_itself_alone() {
    let db = open();
    let mut kid = prolog("CellPutN(1, 'Ledger', 'n1', 'Units');\nProcessQuit;\nCellPutN(1, 'Ledger', 'n1', 'Value');");
    kid.name = "Kid".into();
    kid.epilog = "CellPutN(1, 'Ledger', 'n1', 'Price');".into();
    store_process(&db, kid);
    let mut p = prolog("r = ExecuteProcess('Kid');\nCellPutN(r, 'Ledger', 'n2', 'Units');");
    p.epilog = "CellPutN(2, 'Ledger', 'n2', 'Price');".into();
    let o = run(&db, &p);
    assert!(!matches!(o.status, Status::Aborted | Status::RollbackCalled | Status::QuitCalled), "{:?}", o.status);
    let got = [["n1", "Units"], ["n1", "Value"], ["n1", "Price"], ["n2", "Units"], ["n2", "Price"]]
        .map(|at| num(&db, "Ledger", &at));
    assert_eq!(got, [1.0, 0.0, 0.0, 9.0, 2.0]);
}

/// Hazard: a called process that meets a serious error in the middle of
/// its own source has its records undone (docs: "Its changes stay too":
/// only the caller decides), or the caller is aborted with it.
#[test]
fn a_called_process_failing_in_its_source_leaves_the_records_before() {
    let db = open();
    let mut kid = four(
        "",
        "",
        "CellPutN(vQty, 'Ledger', vDepot, 'Units');\nIF(vDepot @= 's1');\n CellPutN(1, 'NoSuchCube', 'x');\nENDIF;",
        "CellPutN(1, 'Ledger', 'n1', 'Value');",
    );
    kid.name = "KidLoad".into();
    store_process(&db, sourced(&db, kid, FOUR));
    let o = run(&db, &prolog("r = ExecuteProcess('KidLoad');\nCellPutN(r, 'Ledger', 'n1', 'Price');"));
    assert!(!matches!(o.status, Status::Aborted | Status::RollbackCalled), "{:?}", lines(&o));
    let units = ["n1", "n2", "s1", "s2"].map(|d| num(&db, "Ledger", &[d, "Units"]));
    assert_eq!(
        (units, num(&db, "Ledger", &["n1", "Price"]), num(&db, "Ledger", &["n1", "Value"])),
        ([1.0, 2.0, 3.0, 4.0], 11.0, 0.0)
    );
    assert_eq!(o.child_logs.len(), 1, "{:?}", o.child_logs);
}

/// Hazard: with processes nested five deep, the levels that have returned
/// are committed apart from the top (which then fails), or a rollback
/// called at the bottom takes the levels above with it.
#[test]
fn five_levels_deep_all_stay_or_all_go_with_the_top() {
    let db = open();
    let cells = [["n1", "Units"], ["n2", "Units"], ["s1", "Units"], ["s2", "Units"], ["n1", "Price"]];
    for (i, [depot, measure]) in cells.iter().enumerate() {
        let level = i + 1;
        let next = match level {
            5 => "ProcessRollback;".to_string(),
            _ => format!("r = ExecuteProcess('Level{}');\nCellPutN(r, 'Ledger', '{depot}', 'Value');", level + 1),
        };
        store(&db, &format!("Level{level}"), &format!("CellPutN({level}0, 'Ledger', '{depot}', '{measure}');\n{next}"));
    }
    let before = state(&db);
    let o = run(&db, &prolog("r = ExecuteProcess('Level1');\nProcessError;"));
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    unchanged(&before, &db, "five levels beneath a run that failed");
    let o = run(&db, &prolog("r = ExecuteProcess('Level1');\nCellPutN(r, 'Stock', 's2', 'Value');"));
    assert!(!matches!(o.status, Status::Aborted | Status::RollbackCalled), "{:?}", lines(&o));
    assert_eq!(cells.map(|at| num(&db, "Ledger", &at)), [10.0, 20.0, 30.0, 40.0, 50.0]);
    // Level 4 got 20 from the rollback beneath it; the levels above got 7
    // (a call that failed is a minor error of the caller).
    let codes = ["s2", "s1", "n2", "n1"].map(|d| num(&db, "Ledger", &[d, "Value"]));
    assert_eq!((codes, num(&db, "Stock", &["s2", "Value"])), ([20.0, 7.0, 7.0, 7.0], 7.0));
    assert_eq!(o.child_logs.len(), 5, "{:?}", o.child_logs);
}

/// Hazard: a process that calls itself with a count (ten deep) has each
/// level's increment settled as the level returns: a rollback at the top
/// would leave some, a commit would add some twice.
#[test]
fn a_counted_recursion_commits_and_rolls_back_as_one() {
    let db = open();
    let mut count = prolog(
        "CellIncrementN(1, 'Ledger', 'n1', 'Units'); CellPutN(CellGetN('Ledger', 'n2', 'Units') + 1, 'Ledger', 'n2', 'Units');\n\
         IF(pN > 1);\n r = ExecuteProcess('Count', 'pN', pN - 1);\nENDIF;\nCellIncrementN(1, 'Ledger', 'n1', 'Price');",
    );
    count.name = "Count".into();
    count.parameters = vec![param("pN", ParamValue::Number(1.0))];
    store_process(&db, count);
    let before = state(&db);
    let o = run(
        &db,
        &prolog(
            "r = ExecuteProcess('Count', 'pN', 10);\n\
             ASCIIOutput('seen.txt', NumberToString(CellGetN('Ledger', 'North', 'Units')), NumberToString(CellGetN('Ledger', 'n1', 'Price')));\n\
             ProcessRollback;",
        ),
    );
    assert_eq!(o.status, Status::RollbackCalled, "{:?}", lines(&o));
    assert_eq!(seen(&db), "20,10");
    unchanged(&before, &db, "a recursion rolled back");
    ok(&db, &prolog("r = ExecuteProcess('Count', 'pN', 10);"));
    let got = [["n1", "Units"], ["n2", "Units"], ["n1", "Price"]].map(|at| num(&db, "Ledger", &at));
    assert_eq!(got, [10.0, 10.0, 10.0]);
}

/// Hazard: a called process destroys the cube its caller made and wrote in
/// the same run. The caller's next write is a serious error (the cube is
/// not there), and nothing of the run may be left: not the dimension, not
/// a cube come back from the caller's stale view of the model.
#[test]
fn a_called_process_destroys_the_cube_its_caller_made() {
    let db = open();
    store(&db, "Wreck", "CubeDestroy('Firing');");
    let before = state(&db);
    let caller = |last: &str| {
        let mut p = prolog("DimensionCreate('Kiln'); DimensionElementInsert('Kiln', '', 'k1', 'N');");
        p.epilog = format!(
            "CubeCreate('Firing', 'Kiln', 'Measure'); CellPutN(5, 'Firing', 'k1', 'Units');\nr = ExecuteProcess('Wreck');\n\
             ASCIIOutput('seen.txt', NumberToString(r), NumberToString(CubeExists('Firing')));\n{last}"
        );
        p
    };
    let o = run(&db, &caller("CellPutN(6, 'Firing', 'k1', 'Units');"));
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    assert_eq!(seen(&db), "0,0");
    unchanged(&before, &db, "a run whose cube was destroyed beneath it");
    // Without the write the run commits: the dimension is there, the cube is not.
    ok(&db, &caller(""));
    let model = db.model();
    assert!(model.dimension("Kiln").is_ok() && model.cube("Firing").is_err());
}

/// Hazard: a called process deletes the element its caller inserted and
/// wrote to. The caller's totals must lose the cell at once, and the cell
/// must not be stored for an element that is gone: put back by a later
/// run, the element would show it.
#[test]
fn a_called_process_deletes_the_element_its_caller_wrote() {
    let db = open();
    store(&db, "Drop", "DimensionElementDeleteDirect('Depot', 'q1');");
    let before = state(&db);
    let insert =
        "DimensionElementInsertDirect('Depot', '', 'q1', 'N'); DimensionElementComponentAddDirect('Depot', 'North', 'q1', 1);";
    let o = run(
        &db,
        &prolog(&format!(
            "{insert}\nCellPutN(100, 'Stock', 'q1', 'Units'); CellPutS('gone', 'Stock', 'q1', 'Note');\n\
             a = CellGetN('Stock', 'North', 'Units');\nr = ExecuteProcess('Drop');\n\
             ASCIIOutput('seen.txt', NumberToString(a), NumberToString(CellGetN('Stock', 'North', 'Units')), NumberToString(DIMIX('Depot', 'q1')));"
        )),
    );
    assert_eq!(o.status, Status::CompletedSuccessfully, "{:?}", lines(&o));
    assert_eq!(seen(&db), "130,30,0");
    unchanged(&before, &db, "an element inserted and deleted in one run");
    ok(&db, &prolog(insert));
    assert_eq!((num(&db, "Stock", &["q1", "Units"]), text(&db, "Stock", &["q1", "Note"])), (0.0, String::new()));
    assert_eq!(num(&db, "Stock", &["North", "Units"]), 30.0);
}

/// Hazard: a called process that does not compile aborts the caller, or
/// part of it runs. It is an exit code (11) like any failure of a called
/// process: the caller goes on and its changes are committed.
#[test]
fn a_called_process_that_does_not_compile_is_an_exit_code() {
    let db = open();
    store(&db, "Broken", "CellPutN(1, 'Ledger', 'n2', 'Units');\nx = ;");
    let o = run(
        &db,
        &prolog("CellPutN(1, 'Ledger', 'n1', 'Units');\nr = ExecuteProcess('Broken');\nCellPutN(r, 'Ledger', 'n1', 'Price');"),
    );
    assert!(!matches!(o.status, Status::Aborted | Status::RollbackCalled), "{:?}", lines(&o));
    let got = [["n1", "Units"], ["n1", "Price"], ["n2", "Units"]].map(|at| num(&db, "Ledger", &at));
    assert_eq!(got, [1.0, 11.0, 0.0]);
}

/// Hazard: a call with a parameter of the wrong type, or one the called
/// process does not have, aborts the caller (docs: serious errors) but
/// leaves what the processes it called before have done.
#[test]
fn a_wrong_parameter_aborts_the_caller_and_undoes_earlier_calls() {
    let db = open();
    store(&db, "KidOk", "CellPutN(1, 'Ledger', 'n1', 'Units'); DimensionElementInsertDirect('Depot', '', 'q1', 'N');");
    let mut typed = prolog("CellPutN(pN, 'Ledger', 'n2', 'Units');");
    typed.name = "Typed".into();
    typed.parameters = vec![param("pN", ParamValue::Number(1.0))];
    store_process(&db, typed);
    let before = state(&db);
    for call in ["ExecuteProcess('Typed', 'pN', 'text')", "ExecuteProcess('Typed', 'pOther', 1)"] {
        let o = run(
            &db,
            &prolog(&format!("r = ExecuteProcess('KidOk');\nCellPutN(5, 'Stock', 's2', 'Units');\nr = {call};")),
        );
        assert_eq!(o.status, Status::Aborted, "{call}: {:?}", lines(&o));
        unchanged(&before, &db, call);
    }
}

/// Hazard: a process called once per record from the Data pass inserts an
/// element with the functions that wait for the end of the procedure (its
/// own Prolog's end). The caller, still in the middle of its Data pass,
/// must be able to write the element's cell in the same record, and all
/// of it must go when the caller fails in its Epilog.
#[test]
fn elements_a_called_process_inserts_serve_the_callers_record() {
    let db = open();
    let mut grow = prolog(
        "DimensionElementInsert('Depot', '', pName, 'N'); DimensionElementComponentAdd('Depot', 'South', pName, 1);",
    );
    grow.name = "Grow".into();
    grow.parameters = vec![param("pName", ParamValue::Text(String::new()))];
    store_process(&db, grow);
    let before = state(&db);
    let p = |end: &str| {
        four(
            "",
            "",
            "r = ExecuteProcess('Grow', 'pName', vDepot | 'x');\nCellPutN(vQty, 'Stock', vDepot | 'x', 'Units');",
            &format!("ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'South', 'Units')));\n{end}"),
        )
    };
    let o = run(&db, &sourced(&db, p("ProcessError;"), TEN));
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    assert_eq!(seen(&db), "40");
    unchanged(&before, &db, "elements of a called process, the caller failed");
    ok(&db, &sourced(&db, p(""), TEN));
    assert_eq!((num(&db, "Stock", &["South", "Units"]), num(&db, "Stock", &["s2x", "Units"])), (40.0, 4.0));
}

/// Hazard: a temporary subset and view a called process made over ones of
/// the same names are ended when the called process returns in one case
/// and when the run ends in another, and what they hid is lost between
/// the two (docs: "Temporary objects are removed when the run ends").
#[test]
fn temporary_objects_of_a_called_process_go_with_the_run() {
    let db = open();
    store(
        &db,
        "Scratch",
        "SubsetCreate('Depot', 'Pick', 1); SubsetElementInsert('Depot', 'Pick', 's2', 1); ViewCreate('Stock', 'Board', 1);",
    );
    let before = state(&db);
    for (end, status) in [
        ("", Status::CompletedSuccessfully),
        ("ProcessRollback;", Status::RollbackCalled),
        ("ProcessError;", Status::Aborted),
    ] {
        let o = run(&db, &prolog(&format!("r = ExecuteProcess('Scratch');\n{end}")));
        assert_eq!(o.status, status, "{end}: {:?} {:?}", lines(&o), o.child_logs);
        unchanged(&before, &db, &format!("temporary objects of a called process, the run ending with '{end}'"));
    }
}

// ---------------------------------------------------------------------------
// The Metadata pass, then the Data pass
// ---------------------------------------------------------------------------

/// Hazard: elements inserted in the Metadata pass are not there for the
/// cells of the Data pass (or not beneath their parent), and when the run
/// fails in the Epilog the elements stay while their cells go, or the
/// other way round.
#[test]
fn elements_added_in_metadata_take_cells_in_data_and_go_together() {
    let p = |end: &str| {
        four(
            "",
            "DimensionElementInsert('Depot', '', vDepot | 'x', 'N');\nDimensionElementComponentAdd('Depot', 'North', vDepot | 'x', 1);",
            "CellPutN(vQty, 'Stock', vDepot | 'x', 'Units'); CellPutS(vDepot, 'Stock', vDepot | 'x', 'Note');",
            &format!(
                "ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'North', 'Units')), NumberToString(DIMSIZ('Depot')),\n\
                 CellGetS('Stock', 's2x', 'Note'));\n{end}"
            ),
        )
    };
    let db = open();
    let before = state(&db);
    let o = run(&db, &sourced(&db, p("ProcessError;"), TEN));
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    assert_eq!(seen(&db), "40,11,s2");
    unchanged(&before, &db, "elements of the Metadata pass and their cells, the run failed");
    ok(&db, &sourced(&db, p(""), TEN));
    assert_eq!((num(&db, "Stock", &["North", "Units"]), num(&db, "Stock", &["All Depots", "Units"])), (40.0, 70.0));
}

/// Hazard: an element waiting for the end of the procedure is seen by
/// cell functions early, or not seen by element functions (docs: "Until
/// then element functions (DIMIX, ...) see them, but cell functions do
/// not"); the failed write is a minor error and the Epilog's write lands.
#[test]
fn elements_waiting_are_seen_by_element_functions_and_not_by_cells() {
    let db = open();
    let mut p = prolog(
        "n = DIMSIZ('Depot');\nDimensionElementInsert('Depot', '', 'q1', 'N'); DimensionElementComponentAdd('Depot', 'North', 'q1', 1);\n\
         ASCIIOutput('seen.txt', NumberToString(n), NumberToString(DIMSIZ('Depot')), NumberToString(DIMIX('Depot', 'q1')),\n\
         NumberToString(ELPARN('Depot', 'q1')), ELPAR('Depot', 'q1', 1), NumberToString(ELCOMPN('Depot', 'North')));\n\
         CellPutN(5, 'Stock', 'q1', 'Units');",
    );
    p.epilog = "CellIncrementN(6, 'Stock', 'q1', 'Units');".into();
    let o = run(&db, &p);
    assert_eq!(o.status, Status::HasMinorErrors, "{:?}", lines(&o));
    assert_eq!(seen(&db), "7,8,8,1,North,3");
    assert_eq!(lines(&o).len(), 1, "{:?}", lines(&o));
    assert_eq!((num(&db, "Stock", &["q1", "Units"]), num(&db, "Stock", &["North", "Units"])), (6.0, 36.0));
}

/// Hazard: an element deleted in the Metadata pass still counts in the
/// totals the Data pass reads, or its cells are not back when the run is
/// rolled back in the Epilog.
#[test]
fn an_element_deleted_in_metadata_has_no_cell_in_data() {
    let p = |end: &str| {
        four(
            "",
            "IF(vDepot @= 'n1');\n DimensionElementDelete('Depot', 'n1');\nENDIF;",
            "IF(vDepot @= 'n2');\n ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'North', 'Units')), NumberToString(DIMIX('Depot', 'n1')),\n\
             NumberToString(DIMSIZ('Depot')));\nENDIF;",
            end,
        )
    };
    let db = open();
    let before = state(&db);
    let o = run(&db, &sourced(&db, p("ProcessRollback;"), FOUR));
    assert_eq!(o.status, Status::RollbackCalled, "{:?}", lines(&o));
    assert_eq!(seen(&db), "20,0,6");
    unchanged(&before, &db, "an element deleted in the Metadata pass, the run rolled back");
    ok(&db, &sourced(&db, p(""), FOUR));
    assert!(!has_element(&db, "Depot", "n1"));
    assert_eq!((num(&db, "Stock", &["North", "Units"]), num(&db, "Stock", &["All Depots", "Units"])), (20.0, 50.0));
}

/// Hazard: a serious error in the Metadata pass (a dimension that is not
/// there) ends the run while the insertions of the records before it are
/// waiting; they are applied as the procedure ends and must still be
/// rolled back with the run.
#[test]
fn a_serious_error_in_metadata_leaves_no_element_of_the_records_before() {
    let db = open();
    let (before, log) = (state(&db), logged(&db));
    let p = four(
        "CellPutN(77, 'Stock', 'n1', 'Units');",
        "DimensionElementInsert('Depot', '', vDepot | 'x', 'N');\nIF(vDepot @= 's1');\n DimensionElementInsert('NoSuchDimension', '', 'e', 'N');\nENDIF;",
        "CellPutN(vQty, 'Stock', vDepot | 'x', 'Units');",
        "CellPutS('epilog', 'Ledger', 'n1', 'Note');",
    );
    let o = run(&db, &sourced(&db, p, FOUR));
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    unchanged(&before, &db, "a run that failed in its Metadata pass");
    assert_eq!(logged(&db), log);
}

// ---------------------------------------------------------------------------
// What a run reads of its own changes, and what others read meanwhile
// ---------------------------------------------------------------------------

/// Hazard: a reader sees part of a run before it commits: a cell, a total
/// over it, an increment, text, a new element, an attribute value, a rule
/// (docs: "Readers see nothing of it before it commits"). The run writes
/// in its Prolog, says so through a file and waits in its Epilog for
/// another file; the test reads everything in between.
#[test]
fn readers_see_nothing_of_a_run_before_it_commits() {
    let db = open();
    let before = state(&db);
    let mut p = prolog(
        "CellPutN(111, 'Stock', 'n1', 'Units'); CellPutS('uncommitted', 'Stock', 'n1', 'Note'); CellIncrementN(5, 'Stock', 's1', 'Units');\n\
         DimensionElementInsertDirect('Depot', '', 'q1', 'N'); DimensionElementComponentAddDirect('Depot', 'South', 'q1', 1);\n\
         CellPutN(1000, 'Stock', 'q1', 'Units'); AttrPutS('Zed', 'Depot', 'n1', 'Manager');\n\
         CubeRuleAppend('Stock', '[''Value''] = N: 7;', 1); SubsetCreate('Depot', 'Mine'); CubeCreate('Third', 'Depot', 'Measure');\n\
         CellPutN(1, 'Third', 'n1', 'Units');\n\
         ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'All Depots', 'Units')), NumberToString(CellGetN('Stock', 'n2', 'Value')));\n\
         ASCIIOutput('written.txt', 'x');",
    );
    p.epilog = "i = 0;\nWHILE(FileExists('go.txt') = 0 & i < 5000);\n Sleep(2);\n i = i + 1;\nEND;".into();
    let (inner, dir) = (db.db.clone(), db.dir.path().to_path_buf());
    let _ = std::fs::remove_file(db.dir.path().join("seen.txt"));
    let worker =
        std::thread::spawn(move || ti::execute_definition(&inner, &p, &[], &env(&dir)).map(|o| (o.status, lines(&o))));
    let written = db.dir.path().join("written.txt");
    // (The file is flushed when the Prolog has ended.)
    eventually("the run's writes", || std::fs::read_to_string(&written).is_ok_and(|t| t.contains('x')));
    unchanged(&before, &db, "a run that has not committed");
    // The run saw its own: 111 + 20 + 35 + 1000, and the rule's 7.
    assert_eq!(seen(&db), "1166,7");
    std::fs::write(db.dir.path().join("go.txt"), "go").unwrap();
    let (status, log) = worker.join().unwrap().unwrap();
    assert_eq!(status, Status::CompletedSuccessfully, "{log:?}");
    assert_eq!((num(&db, "Stock", &["All Depots", "Units"]), num(&db, "Stock", &["n2", "Value"])), (1166.0, 7.0));
    assert_eq!(
        (text(&db, "Stock", &["n1", "Note"]), num(&db, "Third", &["North", "Units"])),
        ("uncommitted".into(), 1.0)
    );
    assert_eq!(text(&db, "}ElementAttributes_Depot", &["n1", "Manager"]), "Zed");
}

/// Hazard: rule values and totals a run reads are worked out from the
/// committed cells, not from its own writes (docs: "It sees its own
/// changes (cell writes, consolidations and rules over them included)"),
/// or what it worked out stays in a cache after the run is rolled back.
#[test]
fn a_run_reads_rule_values_and_totals_over_its_own_writes() {
    let db = open();
    db.execute(vec![Op::SetRules {
        cube: "Stock".into(),
        rules: Some("['Value'] = N: ['Units'] * ['Price'];".into()),
    }])
    .unwrap();
    // Read before, so that whatever is cached is cached.
    assert_eq!(num(&db, "Stock", &["All Depots", "Value"]), 0.0);
    let before = state(&db);
    let code = |end: &str| {
        format!(
            "CellPutN(3, 'Stock', 'n1', 'Price'); CellPutN(2, 'Stock', 'n2', 'Price'); CellPutN(7, 'Stock', 'n2', 'Units');\n\
             ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'n1', 'Value')), NumberToString(CellGetN('Stock', 'n2', 'Value')),\n\
             NumberToString(CellGetN('Stock', 'North', 'Value')), NumberToString(CellGetN('Stock', 'All Depots', 'Value')),\n\
             NumberToString(CellGetN('Stock', 'All Depots', 'Units')));\n{end}"
        )
    };
    let o = run(&db, &prolog(&code("ProcessRollback;")));
    assert_eq!(o.status, Status::RollbackCalled, "{:?}", lines(&o));
    // 10 x 3, 7 x 2, their sum twice, 10 + 7 + 30.
    assert_eq!(seen(&db), "30,14,44,44,47");
    unchanged(&before, &db, "rule values read in a run rolled back");
    ok(&db, &prolog(&code("")));
    assert_eq!(seen(&db), "30,14,44,44,47");
    let got = [["n1", "Value"], ["n2", "Value"], ["North", "Value"], ["All Depots", "Value"], ["All Depots", "Units"]]
        .map(|at| num(&db, "Stock", &at));
    assert_eq!(got, [30.0, 14.0, 44.0, 44.0, 47.0]);
}

/// Hazard: an increment (added at the commit) is not seen by the run's
/// later reads, or a put after an increment, an increment after a put, a
/// put of zero or a text read back and extended come out in another order
/// at the commit than the run saw them in.
#[test]
fn a_run_reads_its_own_text_increments_and_overwrites() {
    let db = open();
    let o = run(
        &db,
        &prolog(
            "CellPutS('one', 'Stock', 'n2', 'Note');\nCellPutS(CellGetS('Stock', 'n2', 'Note') | '+two', 'Stock', 'n2', 'Note');\n\
             CellPutN(5, 'Stock', 's2', 'Units'); CellIncrementN(2, 'Stock', 's2', 'Units'); CellIncrementN(3, 'Stock', 's2', 'Units');\n\
             a = CellGetN('Stock', 's2', 'Units');\nCellPutN(a * 2, 'Stock', 's2', 'Units'); CellIncrementN(1, 'Stock', 's2', 'Units');\n\
             CellIncrementN(5, 'Stock', 's1', 'Units');\nb = CellGetN('Stock', 's1', 'Units');\nCellPutN(0, 'Stock', 'n1', 'Units');\n\
             CellIncrementN(4, 'Stock', 'n1', 'Units'); CellPutS('', 'Stock', 'n1', 'Note');\n\
             ASCIIOutput('seen.txt', CellGetS('Stock', 'n2', 'Note'), NumberToString(a), NumberToString(CellGetN('Stock', 's2', 'Units')),\n\
             NumberToString(b), NumberToString(CellGetN('Stock', 'n1', 'Units')), NumberToString(CellGetN('Stock', 'All Depots', 'Units')),\n\
             CellGetS('Stock', 'n1', 'Note') | '.');",
        ),
    );
    assert_eq!(o.status, Status::CompletedSuccessfully, "{:?}", lines(&o));
    // s2: 5 + 2 + 3 = 10, doubled and one more; s1: 30 + 5; n1: 0 + 4; all: 4 + 20 + 35 + 21.
    assert_eq!(seen(&db), "one+two,10,21,35,4,80,.");
    let got = ["n1", "n2", "s1", "s2", "All Depots"].map(|d| num(&db, "Stock", &[d, "Units"]));
    assert_eq!(got, [4.0, 20.0, 35.0, 21.0, 80.0]);
    assert_eq!(
        (text(&db, "Stock", &["n2", "Note"]), text(&db, "Stock", &["n1", "Note"])),
        ("one+two".into(), String::new())
    );
}

/// Hazard: attribute values put by a run are not read back by it (they
/// are cells of a control cube, written through another path than the
/// cube's cells), or an attribute inserted in the run takes no value
/// until the run is over.
#[test]
fn a_run_reads_its_own_attribute_values() {
    let db = open();
    let o = run(
        &db,
        &prolog(
            "AttrPutS('Bo', 'Depot', 'n2', 'Manager'); AttrPutN(7, 'Depot', 'n2', 'Area'); AttrInsert('Depot', '', 'Colour', 'S');\n\
             AttrPutS('red', 'Depot', 's1', 'Colour'); AttrPutN(ATTRN('Depot', 'n1', 'Area') + 1, 'Depot', 'n1', 'Area');\n\
             ASCIIOutput('seen.txt', ATTRS('Depot', 'n2', 'Manager'), NumberToString(ATTRN('Depot', 'n2', 'Area')), ATTRS('Depot', 's1', 'Colour'),\n\
             ATTRS('Depot', 'n1', 'Manager'), NumberToString(ATTRN('Depot', 'n1', 'Area')));",
        ),
    );
    assert_eq!(o.status, Status::CompletedSuccessfully, "{:?}", lines(&o));
    assert_eq!(seen(&db), "Bo,7,red,Ana,13");
    let attributes = "}ElementAttributes_Depot";
    assert_eq!(
        (text(&db, attributes, &["n2", "Manager"]), text(&db, attributes, &["s1", "Colour"])),
        ("Bo".into(), "red".into())
    );
    assert_eq!((num(&db, attributes, &["n2", "Area"]), num(&db, attributes, &["n1", "Area"])), (7.0, 13.0));
}

/// Hazard: `DIMSIZ` and `DIMIX` lag behind elements inserted and deleted
/// directly while a source is read (a model looked up once per run), so a
/// process that numbers what it inserts numbers it wrongly.
#[test]
fn dimix_and_dimsiz_follow_direct_inserts_and_deletes() {
    let db = open();
    let p = four(
        "s = '';",
        "",
        "DimensionElementInsertDirect('Depot', '', vDepot | 'x', 'N');\n\
         s = s | NumberToString(DIMSIZ('Depot')) | ':' | NumberToString(DIMIX('Depot', vDepot | 'x')) | ' ';",
        "DimensionElementDeleteDirect('Depot', 'n1x');\n\
         s = s | NumberToString(DIMSIZ('Depot')) | ':' | NumberToString(DIMIX('Depot', 'n1x')) | ':' | NumberToString(DIMIX('Depot', 'n2x'));\n\
         ASCIIOutput('seen.txt', s);",
    );
    let o = run(&db, &sourced(&db, p, FOUR));
    assert_eq!(o.status, Status::CompletedSuccessfully, "{:?}", lines(&o));
    assert_eq!(seen(&db), "8:8 9:9 10:10 11:11 10:0:8");
    let model = db.model();
    assert_eq!(model.dimension("Depot").unwrap().default_hierarchy().unwrap().len(), 10);
}

// ---------------------------------------------------------------------------
// Loads that are rolled back
// ---------------------------------------------------------------------------

/// `Bin`: All Bins { Row 1 .. Row 10 { thirty bins each } }; the cube
/// `Count` of Bin and Measure with `Value` twice `Units` by a rule, and
/// every third bin holding its number as Units. Returns what is stored.
fn bins(db: &Db) -> f64 {
    let mut ops =
        vec![Op::CreateDimension { name: "Bin".into() }, element("Bin", "All Bins", ElementType::Consolidated)];
    for row in 1..=10 {
        ops.push(element("Bin", &format!("Row {row}"), ElementType::Consolidated));
        ops.push(edge("Bin", "All Bins", &format!("Row {row}")));
    }
    for bin in 0..300 {
        ops.push(element("Bin", &format!("b{bin}"), ElementType::Numeric));
        ops.push(edge("Bin", &format!("Row {}", bin / 30 + 1), &format!("b{bin}")));
    }
    ops.push(Op::CreateCube { name: "Count".into(), dimensions: vec!["Bin".into(), "Measure".into()] });
    ops.push(Op::SetRules { cube: "Count".into(), rules: Some("['Value'] = N: ['Units'] * 2;".into()) });
    db.execute(ops).unwrap();
    let mut stored = 0.0;
    for bin in (0..300).step_by(3) {
        db.write_cell("Count", &specs(&[&format!("b{bin}"), "Units"]), f64::from(bin)).unwrap();
        stored += f64::from(bin);
    }
    stored
}

/// Six thousand records over the three hundred bins: the file, and for
/// each bin what the records add to it and the last quantity they give it.
fn load_file() -> (String, Vec<(f64, f64)>) {
    let mut per_bin = vec![(0.0, 0.0); 300];
    let mut file = String::new();
    for i in 0..6000usize {
        let (bin, qty) = (i * 7 % 300, (i % 13 + 1) as f64);
        file += &format!("b{bin},{qty}\n");
        per_bin[bin].0 += qty;
        per_bin[bin].1 = qty;
    }
    (file, per_bin)
}

fn load(end: &str) -> Process {
    four(
        "EnableBulkLoadMode();",
        "",
        "CellIncrementN(vQty, 'Count', vDepot, 'Units'); CellPutN(vQty, 'Count', vDepot, 'Price');",
        &format!(
            "DisableBulkLoadMode();\nASCIIOutput('seen.txt', NumberToString(CellGetN('Count', 'All Bins', 'Units')),\n\
             NumberToString(CellGetN('Count', 'All Bins', 'Value')), NumberToString(CellGetN('Count', 'Row 4', 'Price')));\n{end}"
        ),
    )
}

/// Hazard: a load of thousands of records (increments and puts over a
/// cube with stored cells, totals of two levels and a rule) that fails in
/// its Epilog leaves the store, a total or a rule value other than it
/// was: every cell is compared, and the logs have not grown. The same
/// load committed then gives the sums worked out here.
#[test]
fn a_load_that_fails_in_its_epilog_leaves_every_total() {
    let db = open();
    let stored = bins(&db);
    let (records, per_bin) = load_file();
    let added: f64 = per_bin.iter().map(|b| b.0).sum();
    let row4: f64 = per_bin[90..120].iter().map(|b| b.1).sum();
    let saw = format!("{},{},{}", stored + added, 2.0 * (stored + added), row4);
    let (before, log) = (state(&db), logged(&db));
    for (end, status) in [("ProcessError;", Status::Aborted), ("ProcessRollback;", Status::RollbackCalled)] {
        let o = run(&db, &sourced(&db, load(end), &records));
        assert_eq!(o.status, status, "{:?}", lines(&o));
        assert_eq!(seen(&db), saw, "{end}");
        unchanged(&before, &db, &format!("a load ending with {end}"));
        assert_eq!(logged(&db), log, "{end}");
    }
    ok(&db, &sourced(&db, load(""), &records));
    assert_eq!(seen(&db), saw);
    assert_eq!(num(&db, "Count", &["All Bins", "Units"]), stored + added);
    assert_eq!(num(&db, "Count", &["All Bins", "Value"]), 2.0 * (stored + added));
    for row in 0..10 {
        let bins = row * 30..row * 30 + 30;
        let was: usize = bins.clone().filter(|b| b % 3 == 0).sum();
        let units: f64 = per_bin[bins.clone()].iter().map(|b| b.0).sum::<f64>() + was as f64;
        let price: f64 = per_bin[bins].iter().map(|b| b.1).sum();
        let name = format!("Row {}", row + 1);
        assert_eq!(
            (num(&db, "Count", &[&name, "Units"]), num(&db, "Count", &[&name, "Price"])),
            (units, price),
            "{name}"
        );
    }
}

/// Hazard: a load that was rolled back is in the log after all (or a
/// part of it: the elements it inserted, the increments), and comes back
/// when the database is opened again; or a load that committed does not
/// come back whole.
#[test]
fn a_load_rolled_back_is_not_there_after_a_restart() {
    let db = open();
    bins(&db);
    let (records, _) = load_file();
    let before = state(&db);
    let mut failing = load("ProcessRollback;");
    failing.prolog = "DimensionElementInsertDirect('Bin', '', 'b300', 'N'); CellPutN(1, 'Count', 'b300', 'Units');\n\
                      CellPutS('load', 'Stock', 'n2', 'Note');"
        .into();
    let o = run(&db, &sourced(&db, failing, &records));
    assert_eq!(o.status, Status::RollbackCalled, "{:?}", lines(&o));
    let db = db.reopen();
    unchanged(&before, &db, "a load rolled back, after a restart");
    ok(&db, &sourced(&db, load(""), &records));
    let after = state(&db);
    assert_ne!(before, after);
    let db = db.reopen();
    unchanged(&after, &db, "a load committed, after a restart");
}

/// Hazard: totals a run read between its writes (kept up to date inside
/// the transaction) stay in a cache when the run is rolled back, and the
/// next reader or the next run gets them: totals are read here before the
/// run, inside it after every write, after it, and after a small run that
/// commits.
#[test]
fn totals_read_inside_a_run_rolled_back_do_not_stay() {
    let db = open();
    let stored = bins(&db);
    // Row 1: 0 + 3 + ... + 27.
    assert_eq!(
        (num(&db, "Count", &["All Bins", "Units"]), num(&db, "Count", &["Row 1", "Value"])),
        (stored, 2.0 * 135.0)
    );
    let before = state(&db);
    let code = "i = 0; t = 0;\nWHILE(i < 300);\n CellPutN(1000, 'Count', 'b' | NumberToString(i), 'Units');\n\
                t = t + CellGetN('Count', 'All Bins', 'Units') + CellGetN('Count', 'Row 1', 'Value');\n i = i + 1;\nEND;\n\
                ASCIIOutput('seen.txt', NumberToString(CellGetN('Count', 'All Bins', 'Units')), NumberToString(CellGetN('Count', 'Row 1', 'Value')));";
    let o = run(&db, &prolog(&format!("{code}\nProcessRollback;")));
    assert_eq!(o.status, Status::RollbackCalled, "{:?}", lines(&o));
    assert_eq!(seen(&db), "300000,60000");
    unchanged(&before, &db, "totals read in a run rolled back");
    ok(
        &db,
        &prolog(
            "CellIncrementN(1, 'Count', 'b0', 'Units');\nASCIIOutput('seen.txt', NumberToString(CellGetN('Count', 'Row 1', 'Value')));",
        ),
    );
    assert_eq!(seen(&db), "272");
    assert_eq!(
        (num(&db, "Count", &["All Bins", "Units"]), num(&db, "Count", &["Row 1", "Value"])),
        (stored + 1.0, 272.0)
    );
}

/// Hazard: a cell written a thousand times in one run (and another
/// incremented a thousand times) is logged or kept once per write: the
/// rollback must leave the cells as they were, the commit the last value
/// and the sum.
#[test]
fn a_cell_written_a_thousand_times_in_one_run() {
    let db = open();
    let (before, log) = (state(&db), logged(&db));
    let code = "i = 1;\nWHILE(i <= 1000);\n CellPutN(i, 'Stock', 'n1', 'Units'); CellIncrementN(1, 'Stock', 'n2', 'Units');\n\
                CellPutS(NumberToString(i), 'Stock', 'n1', 'Note');\n i = i + 1;\nEND;\n\
                ASCIIOutput('seen.txt', NumberToString(CellGetN('Stock', 'All Depots', 'Units')), CellGetS('Stock', 'n1', 'Note'));";
    let o = run(&db, &prolog(&format!("{code}\nProcessError;")));
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    assert_eq!(seen(&db), "2050,1000");
    unchanged(&before, &db, "a thousand writes of a run that failed");
    assert_eq!(logged(&db), log);
    ok(&db, &prolog(code));
    let got = ["n1", "n2", "All Depots"].map(|d| num(&db, "Stock", &[d, "Units"]));
    assert_eq!((got, text(&db, "Stock", &["n1", "Note"])), ([1000.0, 1020.0, 2050.0], "1000".into()));
}

/// Hazard: a run's subset and view functions made the subset or view again
/// whole from the run's copy, so a change committed by another writer
/// while the run went on (an element put into the subset, another part of
/// the view) was dropped when the run committed. Each is a change of its
/// own now, made to the object as it is at the commit: both are kept. The
/// run reads its own changes, and a run that fails leaves the objects as
/// they were.
#[test]
fn subset_and_view_changes_of_a_run_keep_what_others_committed_meanwhile() {
    use saltydb_core::view::{SubsetRef, ViewAxis, ViewKind, ViewPatch};
    let db = open();
    let subset = |name: &str, elements: &[&str]| Op::CreateSubset {
        dimension: "Depot".into(),
        hierarchy: "Depot".into(),
        name: name.into(),
        expression: None,
        elements: elements.iter().map(|e| e.to_string()).collect(),
    };
    let add = |name: &str, e: &str| Op::AddSubsetElements {
        dimension: "Depot".into(),
        hierarchy: "Depot".into(),
        name: name.into(),
        elements: vec![e.into()],
        at: None,
    };
    db.execute(vec![subset("Keep", &["s2"]), subset("Listed", &["n1"])]).unwrap();
    let elements = |name: &str| {
        let m = db.model();
        m.dimension("Depot").unwrap().default_hierarchy().unwrap().subset(name).unwrap().elements.clone()
    };
    let board = || {
        let m = db.model();
        let ViewKind::Native(n) = &m.view(m.cube("Stock").unwrap(), "Board").unwrap().kind else { panic!("native") };
        n.clone()
    };
    let changes = "SubsetElementInsert('Depot', 'Pick', 'n2', 2); SubsetElementDelete('Depot', 'Pick', 1);\n\
                   SubsetIsAllSet('Depot', 'Keep', 0); SubsetMDXSet('Depot', 'Listed', '');\n\
                   ViewRowSuppressZeroesSet('Stock', 'Board', 1); ViewExtractSkipCalcsSet('Stock', 'Board', 0);\n\
                   ViewRowDimensionSet('Stock', 'Board', 'Depot', 1);\n\
                   ASCIIOutput('seen.txt', NumberToString(SubsetGetSize('Depot', 'Pick')), SubsetGetElementName('Depot', 'Pick', 1), SubsetGetElementName('Depot', 'Pick', 2));";
    let before = board();
    let o = run(&db, &prolog(&format!("{changes}\nProcessError;")));
    assert_eq!(o.status, Status::Aborted, "{:?}", lines(&o));
    assert_eq!(seen(&db), "2,n2,s1", "what the run read of its own changes");
    assert_eq!((elements("Pick"), board()), (vec!["n1".to_string(), "s1".to_string()], before), "a run that failed");

    let mut p = prolog(&format!("{changes}\nASCIIOutput('ready.txt', 'x');"));
    p.epilog = "i = 0;\nWHILE(FileExists('go.txt') = 0 & i < 2000);\n Sleep(5); i = i + 1;\nEND;".into();
    let (inner, dir) = (db.db.clone(), db.dir.path().to_path_buf());
    let worker = std::thread::spawn(move || ti::execute_definition(&inner, &p, &[], &env(&dir)).map(|o| o.status));
    eventually("the run's changes", || db.dir.path().join("ready.txt").exists());
    // (Committed while the run waits in its Epilog.)
    let measure = ViewAxis {
        dimension: "Measure".into(),
        hierarchy: "Measure".into(),
        subset: SubsetRef::Expression(concat!("{", name_prefix!(), "SUBSETALL([Measure].[Measure])}").into()),
    };
    let patch = ViewPatch {
        columns: Some(vec![measure.clone()]),
        suppress_empty_columns: Some(true),
        skip_zeroes: Some(false),
        ..ViewPatch::default()
    };
    db.execute(vec![
        add("Pick", "s2"),
        add("Keep", "n1"),
        add("Listed", "s2"),
        Op::PatchView { cube: "Stock".into(), name: "Board".into(), patch },
    ])
    .unwrap();
    std::fs::write(db.dir.path().join("go.txt"), "go").unwrap();
    assert_eq!(worker.join().unwrap().unwrap(), Status::CompletedSuccessfully);
    assert_eq!(seen(&db), "2,n2,s1");
    assert_eq!(elements("Pick"), ["n2", "s1", "s2"], "the run's insert and delete, and the element added meanwhile");
    assert_eq!(elements("Keep"), ["s2", "n1"], "SubsetIsAllSet(0) of a list");
    assert_eq!(elements("Listed"), ["n1", "s2"], "SubsetMDXSet('') of a list");
    let n = board();
    let depot = |n: &saltydb_core::view::NativeView| n.rows.iter().map(|a| a.dimension.clone()).collect::<Vec<_>>();
    assert_eq!(depot(&n), ["Depot"], "the run moved Depot to the rows");
    assert_eq!(n.columns, [measure], "Measure moved to the columns meanwhile");
    assert!(n.titles.is_empty());
    let x = n.extract;
    assert_eq!(
        (n.suppress_empty_rows, n.suppress_empty_columns, x.skip_calcs, x.skip_zeroes),
        (true, true, false, false),
        "the run's settings and those changed meanwhile"
    );
}

/// Runs `changes` in a process that waits in its Epilog until `meanwhile`
/// is committed by another writer, and gives how the run ended.
fn run_while(db: &Db, changes: &str, meanwhile: Vec<Op>) -> saltydb_core::Result<Status> {
    let _ = std::fs::remove_file(db.dir.path().join("ready.txt"));
    let _ = std::fs::remove_file(db.dir.path().join("go.txt"));
    let mut p = prolog(&format!("{changes}\nASCIIOutput('ready.txt', 'x');"));
    p.epilog = "i = 0;\nWHILE(FileExists('go.txt') = 0 & i < 2000);\n Sleep(5); i = i + 1;\nEND;".into();
    let (inner, dir) = (db.db.clone(), db.dir.path().to_path_buf());
    let worker = std::thread::spawn(move || ti::execute_definition(&inner, &p, &[], &env(&dir)).map(|o| o.status));
    eventually("the run's changes", || db.dir.path().join("ready.txt").exists());
    db.execute(meanwhile).unwrap();
    std::fs::write(db.dir.path().join("go.txt"), "go").unwrap();
    worker.join().unwrap()
}

/// Hazard: a run's view axis function gave the axis it put the dimension on
/// whole, from the run's copy (a dimension another writer put on that axis
/// meanwhile was taken off the view); `SubsetIsAllSet(.., 1)` listed the
/// elements of the run's copy of the hierarchy (one added meanwhile was
/// left out); `ViewCreate` replaced a view of its name made meanwhile. Now
/// the axis function names only the dimension it moves, the subset lists
/// the hierarchy as it is at the commit, and a view made meanwhile fails
/// the run's commit (and is left as it was made).
#[test]
fn view_axes_all_subsets_and_new_views_of_a_run_keep_what_others_committed_meanwhile() {
    use saltydb_core::view::{SubsetRef, ViewAxis, ViewKind, ViewPatch};
    let db = open();
    db.execute(vec![Op::CreateSubset {
        dimension: "Depot".into(),
        hierarchy: "Depot".into(),
        name: "Every".into(),
        expression: None,
        elements: vec!["n1".into()],
    }])
    .unwrap();
    let measure = ViewAxis {
        dimension: "Measure".into(),
        hierarchy: "Measure".into(),
        subset: SubsetRef::Expression(concat!("{", name_prefix!(), "SUBSETALL([Measure].[Measure])}").into()),
    };
    let rows = ViewPatch { rows: Some(vec![measure.clone()]), ..ViewPatch::default() };
    let status = run_while(
        &db,
        "ViewRowDimensionSet('Stock', 'Board', 'Depot', 1); SubsetIsAllSet('Depot', 'Every', 1);",
        vec![
            Op::PatchView { cube: "Stock".into(), name: "Board".into(), patch: rows },
            Op::AddElement {
                dimension: "Depot".into(),
                hierarchy: String::new(),
                name: "w1".into(),
                element_type: ElementType::Numeric,
            },
        ],
    );
    assert_eq!(status.unwrap(), Status::CompletedSuccessfully);
    let m = db.model();
    let ViewKind::Native(n) = &m.view(m.cube("Stock").unwrap(), "Board").unwrap().kind else { panic!("native") };
    let dims = |l: &[ViewAxis]| l.iter().map(|a| a.dimension.clone()).collect::<Vec<_>>();
    assert_eq!(dims(&n.rows), ["Depot", "Measure"], "the run's dimension and the one put on the rows meanwhile");
    assert!(n.titles.is_empty() && n.columns.is_empty());
    let every = m.dimension("Depot").unwrap().default_hierarchy().unwrap().subset("Every").unwrap().elements.clone();
    assert!(every.iter().any(|e| e == "w1"), "the element added meanwhile: {every:?}");
    assert_eq!(every.len(), m.dimension("Depot").unwrap().default_hierarchy().unwrap().len());

    let theirs = saltydb_core::view::View {
        name: "Later".into(),
        kind: ViewKind::Mdx { mdx: "SELECT {[Measure].[Units]} ON 0 FROM [Stock]".into() },
    };
    let made = Op::CreateView { cube: "Stock".into(), view: theirs.clone() };
    let ended = run_while(&db, "ViewCreate('Stock', 'Later');", vec![made]);
    assert!(!matches!(ended, Ok(Status::CompletedSuccessfully)), "a view of the name made meanwhile: {ended:?}");
    let m = db.model();
    assert_eq!(*m.view(m.cube("Stock").unwrap(), "Later").unwrap(), theirs, "the view made meanwhile");
}
