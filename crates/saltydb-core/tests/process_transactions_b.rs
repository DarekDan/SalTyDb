//! Process runs as transactions, part B: `ProcessCommit` in every position
//! and what each way of ending leaves after it, temporary objects, locks
//! among runs, plain transactions and model changes, runs that write
//! several shards, checkpoints under a run, and what is on disk afterwards
//! (a restart from the log, from a checkpoint, and a copy of the folder
//! taken while a run had writes pending).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use saltydb_core::config::{ExecutorMode, SyncMode};
use saltydb_core::{CellValue, CellWrite, Database, DatabaseConfig, ElementId, ElementSpec, ElementType, Op};
use saltydb_ti::{self as ti, DataSource, ParamValue, Process, SourceValue, Status, VarKind, Variable};

/// How long a writer waits for a lock where nothing should wait at all: a
/// test that ends well before it shows that nothing waited a lock out.
const LOCK_WAIT: u64 = 40;
/// A test that takes this long waited for a lock that was never coming.
const NO_WAIT: Duration = Duration::from_secs(15);

// ----- the model -----

fn config(dir: &Path, lock_wait: u64) -> DatabaseConfig {
    let mut c = DatabaseConfig::in_dir("B", dir);
    c.storage.sync_mode = SyncMode::Never;
    c.engine.lock_wait_seconds = lock_wait;
    c
}

/// The same with the cubes spread over shards, each with a log of its own.
fn sharded(dir: &Path, shards: u32, lock_wait: u64) -> DatabaseConfig {
    let mut c = config(dir, lock_wait);
    c.sharding.shards = shards;
    c.sharding.executors = ExecutorMode::Dedicated;
    c.sharding.threads_per_shard = 2;
    c
}

fn add(d: &str, n: &str, t: ElementType) -> Op {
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

/// Cubes `Stock`, `Ledger`, `Spare` and `Signal` over depots (three and
/// their total), periods and measures (a number and a text).
fn build(db: &Database) {
    let mut ops = Vec::new();
    for (d, elements) in [("Depot", ["North", "South", "East"]), ("Period", ["P1", "P2", "P3"])] {
        ops.push(Op::CreateDimension { name: d.into() });
        for e in elements {
            ops.push(add(d, e, ElementType::Numeric));
        }
    }
    ops.push(add("Depot", "All Depots", ElementType::Consolidated));
    for s in ["North", "South", "East"] {
        ops.push(edge("Depot", "All Depots", s));
    }
    ops.push(Op::CreateDimension { name: "Measure".into() });
    ops.push(add("Measure", "Units", ElementType::Numeric));
    ops.push(add("Measure", "Note", ElementType::String));
    for cube in ["Stock", "Ledger", "Signal", "Spare"] {
        ops.push(Op::CreateCube {
            name: cube.into(),
            dimensions: vec!["Depot".into(), "Period".into(), "Measure".into()],
        });
    }
    db.execute(ops).unwrap();
}

fn open_with(c: DatabaseConfig) -> Arc<Database> {
    let db = Database::open(c).unwrap();
    build(&db);
    db
}

fn open(dir: &Path) -> Arc<Database> {
    open_with(config(dir, LOCK_WAIT))
}

/// A cube of leaves `<prefix>1..<prefix>n` under a total in each dimension.
fn grid(db: &Database, cube: &str, dims: &[(&str, &str, usize, &str)]) {
    let mut ops = Vec::new();
    for (d, prefix, count, all) in dims {
        ops.push(Op::CreateDimension { name: (*d).into() });
        ops.push(add(d, all, ElementType::Consolidated));
        for i in 1..=*count {
            ops.push(add(d, &format!("{prefix}{i}"), ElementType::Numeric));
            ops.push(edge(d, all, &format!("{prefix}{i}")));
        }
    }
    ops.push(Op::CreateCube { name: cube.into(), dimensions: dims.iter().map(|d| d.0.to_string()).collect() });
    db.execute(ops).unwrap();
}

/// Closes the database and opens it again from what is on disk.
fn reopen_with(db: Arc<Database>, c: DatabaseConfig) -> Arc<Database> {
    db.shutdown().unwrap();
    drop(db);
    Database::open(c).unwrap()
}

fn reopen(db: Arc<Database>, dir: &Path) -> Arc<Database> {
    reopen_with(db, config(dir, LOCK_WAIT))
}

/// A copy of the database's folder as it is now: what a server killed at
/// this moment would find when it starts again.
fn folder_copy(dir: &Path) -> tempfile::TempDir {
    let copy = tempfile::tempdir().unwrap();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(from) = todo.pop() {
        for entry in std::fs::read_dir(&from).unwrap() {
            let entry = entry.unwrap();
            let to = copy.path().join(entry.path().strip_prefix(dir).unwrap());
            if entry.file_type().unwrap().is_dir() {
                std::fs::create_dir_all(&to).unwrap();
                todo.push(entry.path());
            } else {
                std::fs::copy(entry.path(), &to).unwrap();
            }
        }
    }
    copy
}

// ----- running processes -----

fn env(dir: &Path) -> ti::Env {
    ti::Env {
        file_root: dir.to_path_buf(),
        user: "admin".into(),
        max_depth: 16,
        security_access: true,
        hash_password: None,
        sandbox: None,
        hooks: None,
        allow_commands: false,
        commands_inherit_environment: true,
        files_anywhere: false,
    }
}

fn prolog(name: &str, code: &str) -> Process {
    let mut p = Process::new(name);
    p.prolog = code.into();
    p
}

fn run(db: &Database, dir: &Path, p: &Process) -> ti::Outcome {
    ti::execute_definition(db, p, &[], &env(dir)).unwrap()
}

/// Runs a Prolog and gives how the run ended and what it logged.
fn go_run(db: &Database, dir: &Path, code: &str) -> (Status, String) {
    let out = run(db, dir, &prolog("p", code));
    let log = lines(&out);
    (out.status, log)
}

fn lines(out: &ti::Outcome) -> String {
    out.log.as_ref().map(|l| l.lines.join("\n")).unwrap_or_default()
}

fn store(db: &Database, name: &str, code: &str, parameters: &[(&str, ParamValue)]) {
    let mut p = prolog(name, code);
    for (name, value) in parameters {
        let kind = match value {
            ParamValue::Number(_) => VarKind::Numeric,
            _ => VarKind::String,
        };
        p.parameters.push(ti::Parameter { name: (*name).into(), prompt: String::new(), value: value.clone(), kind });
    }
    db.execute(vec![Op::SetProcess { process: p }]).unwrap();
}

fn var(name: &str, kind: VarKind, position: i32) -> Variable {
    Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 }
}

/// Records `depot,units` of a text file as `vDepot` and `vUnits`.
fn from_file(p: &mut Process, file: &str, header_lines: f64) {
    p.data_source = DataSource {
        kind: "ASCII".into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text(file.into())),
            ("asciiDelimiterType".into(), SourceValue::Text("Character".into())),
            ("asciiDelimiterChar".into(), SourceValue::Text(",".into())),
            ("asciiHeaderRecords".into(), SourceValue::Number(header_lines)),
        ],
    };
    p.variables = vec![var("vDepot", VarKind::String, 1), var("vUnits", VarKind::Numeric, 2)];
}

/// The cells of a view of one of the cubes as `vDepot`, `vPeriod`,
/// `vMeasure` and `vValue`.
fn from_view(p: &mut Process, cube: &str, view: &str) {
    p.data_source = DataSource {
        kind: "TM1CubeView".into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text(cube.into())),
            ("view".into(), SourceValue::Text(view.into())),
        ],
    };
    p.variables = vec![
        var("vDepot", VarKind::String, 1),
        var("vPeriod", VarKind::String, 2),
        var("vMeasure", VarKind::String, 3),
        var("vValue", VarKind::Numeric, 4),
    ];
}

// ----- reading what is there -----

fn specs(at: &[&str]) -> Vec<ElementSpec> {
    at.iter().map(|e| ElementSpec::new(*e)).collect()
}

fn ids(db: &Database, cube: &str, at: &[&str]) -> Vec<ElementId> {
    let m = db.model();
    m.resolve(m.cube(cube).unwrap(), &specs(at)).unwrap()
}

fn cell(db: &Database, cube: &str, at: &[&str]) -> CellValue {
    db.read_cell(cube, &specs(at)).unwrap()
}

fn num(db: &Database, cube: &str, at: &[&str]) -> f64 {
    match cell(db, cube, at) {
        CellValue::Number(x) => x,
        CellValue::String(s) => panic!("text {s:?} at {at:?}"),
    }
}

fn text(db: &Database, cube: &str, at: &[&str]) -> String {
    match cell(db, cube, at) {
        CellValue::String(s) => s,
        CellValue::Number(x) => panic!("number {x} at {at:?}"),
    }
}

fn put(db: &Database, cube: &str, at: &[&str], v: impl Into<CellValue>) {
    db.write_cell(cube, &specs(at), v).unwrap();
}

fn stored(db: &Database, cube: &str) -> (usize, usize) {
    db.model().cube(cube).unwrap().stored_cells()
}

fn has_element(db: &Database, dimension: &str, name: &str) -> bool {
    let model = db.model();
    let Ok(d) = model.dimension(dimension) else { return false };
    d.default_hierarchy().is_some_and(|h| d.find_in(h, name).is_some())
}

fn has_cube(db: &Database, name: &str) -> bool {
    db.model().cube(name).is_ok()
}

fn subset(db: &Database, dimension: &str, name: &str) -> Option<Vec<String>> {
    let model = db.model();
    let d = model.dimension(dimension).unwrap();
    d.default_hierarchy().unwrap().subset(name).map(|s| s.elements.clone())
}

fn has_view(db: &Database, cube: &str, name: &str) -> bool {
    let model = db.model();
    model.view(model.cube(cube).unwrap(), name).is_ok()
}

/// Where the logs stand: the catalog's and every shard's.
fn positions(db: &Database) -> Vec<u64> {
    let mut at = vec![db.last_lsn()];
    at.extend((0..db.shard_count()).map(|s| db.applied_lsn(Some(s))));
    at
}

/// Everything a run could have changed, as lines: the elements, edges and
/// subsets of every dimension, the cubes with their rules and views, and
/// every cell that is not empty, totals included (`Signal`, which the
/// tests talk to runs through, left out; of a cube too large to walk, the
/// number of cells stored).
fn snapshot(db: &Database) -> Vec<String> {
    let model = db.model();
    let mut out = Vec::new();
    let mut dims: Vec<_> = model.dimensions().filter(|d| !d.name().starts_with('}')).cloned().collect();
    dims.sort_by(|a, b| a.name().cmp(b.name()));
    for d in &dims {
        for h in d.hierarchies() {
            for id in h.members() {
                let kind = d.element_type(id).as_str();
                out.push(format!("element {}:{}:{} {kind}", d.name(), h.name(), d.element_name(id)));
            }
            for e in h.edges() {
                let (parent, child) = (d.element_name(e.parent), d.element_name(e.child));
                out.push(format!("edge {}:{}:{parent}>{child} {}", d.name(), h.name(), e.weight));
            }
            let mut subsets: Vec<String> = h
                .subsets()
                .map(|s| format!("subset {}:{}:{} {:?} {:?}", d.name(), h.name(), s.name, s.expression, s.elements))
                .collect();
            subsets.sort();
            out.extend(subsets);
        }
    }
    let mut cubes: Vec<_> =
        model.cubes().filter(|c| !c.name().starts_with('}') && c.name() != "Signal").cloned().collect();
    cubes.sort_by(|a, b| a.name().cmp(b.name()));
    for c in &cubes {
        let rules = model.cube_rules(c).map(|r| r.text.clone());
        out.push(format!("cube {} {:?} rules {rules:?}", c.name(), c.dimensions()));
        let mut views: Vec<String> = model.views(c).iter().map(|v| format!("view {}:{}", c.name(), v.name)).collect();
        views.sort();
        out.extend(views);
        let dims = model.cube_dims(c).unwrap();
        let members: Vec<Vec<ElementId>> =
            dims.iter().map(|d| d.default_hierarchy().unwrap().members().collect()).collect();
        let combinations: usize = members.iter().map(Vec::len).product();
        if combinations == 0 {
            continue;
        }
        if combinations > 5000 {
            out.push(format!("cells {} stored {:?}", c.name(), c.stored_cells()));
            continue;
        }
        let mut at = vec![0usize; members.len()];
        'cells: loop {
            let coords: Vec<ElementId> = at.iter().zip(&members).map(|(i, m)| m[*i]).collect();
            let v = db.read_cell_ids(&model, c, &coords).unwrap();
            if v != CellValue::Number(0.0) && v != CellValue::String(String::new()) {
                let names: Vec<&str> = coords.iter().zip(dims.iter()).map(|(id, d)| d.element_name(*id)).collect();
                out.push(format!("cell {} {names:?} = {v:?}", c.name()));
            }
            let mut k = 0;
            loop {
                if k == at.len() {
                    break 'cells;
                }
                at[k] += 1;
                if at[k] < members[k].len() {
                    break;
                }
                at[k] = 0;
                k += 1;
            }
        }
    }
    out
}

fn eventually(what: &str, done: impl Fn() -> bool) {
    let until = Instant::now() + NO_WAIT;
    while !done() {
        assert!(Instant::now() < until, "{what}: not within {NO_WAIT:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ----- telling a run with writes pending where the test is, and back -----

/// `mark` writes 1 to a cell of `Signal` in a transaction of its own
/// (a run starts it with `RunProcess`): how a run that has writes pending
/// tells the test where it is. Nothing of the run itself is committed by it.
fn signals(db: &Database) {
    store(db, "mark", "CellPutN(1, 'Signal', pAt, 'P1', 'Units');", &[("pAt", ParamValue::Text("North".into()))]);
}

fn mark_at(depot: &str) -> String {
    format!("RunProcess('mark', 'pAt', '{depot}');")
}

/// Holds a run for as long as the condition holds (15 seconds at most:
/// then the run aborts).
fn wait_while(condition: &str) -> String {
    format!(
        "zz = 0;
WHILE({condition} & zz < 3000);
  Sleep(5);
  zz = zz + 1;
END;
IF(zz >= 3000);
  ProcessError;
ENDIF;"
    )
}

/// The run says it is here (`marked` sees it) ...
const MARK: &str = "RunProcess('mark', 'pAt', 'North');";

/// ... and waits here until the test says `go`.
fn wait_go() -> String {
    wait_while("CellGetN('Signal', 'South', 'P1', 'Units') = 0")
}

fn marked(db: &Database) {
    eventually("the run's mark", || num(db, "Signal", &N1) == 1.0);
}

fn go(db: &Database) {
    put(db, "Signal", &S1, 1.0);
}

const N1: [&str; 3] = ["North", "P1", "Units"];
const S1: [&str; 3] = ["South", "P1", "Units"];
const E1: [&str; 3] = ["East", "P1", "Units"];
const TOTAL: [&str; 3] = ["All Depots", "P1", "Units"];
const NOTE: [&str; 3] = ["North", "P1", "Note"];

// ----- ProcessCommit in every position -----

/// A commit with nothing to commit (first thing in a run, twice in a row,
/// after reads only) writes no log record and takes nothing with it: the
/// write that follows is still rolled back, and the logs stand where they
/// stood.
#[test]
fn a_commit_with_nothing_to_commit_writes_no_record() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let before = (positions(&db), snapshot(&db));
    let (status, log) = go_run(
        &db,
        dir.path(),
        "ProcessCommit;
ProcessCommit;
x = CellGetN('Stock', 'All Depots', 'P1', 'Units');
ProcessCommit;
CellPutN(1, 'Stock', 'North', 'P1', 'Units');
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!((positions(&db), snapshot(&db)), before);
    assert_eq!(stored(&db, "Stock"), (0, 0));
}

/// Elements the Metadata procedure inserts apply when that pass ends: a
/// commit inside the pass (the changes still pending) does not make them
/// last, and a rollback in the Data pass takes them with it; a commit at
/// the start of the Data pass keeps them, with the cells of the records
/// committed.
#[test]
fn a_rollback_in_the_data_pass_and_the_elements_of_the_metadata_pass() {
    for (commit, kept) in [("", false), ("ProcessCommit;", true)] {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        std::fs::write(dir.path().join("depots.csv"), "West,4\nShore,6\n").unwrap();
        let mut p = prolog("p", "CellPutN(1, 'Stock', 'North', 'P1', 'Units');\nProcessCommit;");
        from_file(&mut p, "depots.csv", 0.0);
        p.metadata = "DimensionElementInsert('Depot', '', vDepot, 'N');
DimensionElementComponentAdd('Depot', 'All Depots', vDepot, 1);
ProcessCommit;"
            .into();
        p.data = format!(
            "{commit}
CellPutN(vUnits, 'Stock', vDepot, 'P1', 'Units');
IF(vDepot @= 'Shore');
  ProcessRollback;
ENDIF;"
        );
        p.epilog = "CellPutN(99, 'Stock', 'East', 'P1', 'Units');".into();
        let out = run(&db, dir.path(), &p);
        assert_eq!(out.status, Status::RollbackCalled, "{}", lines(&out));
        assert_eq!(num(&db, "Stock", &N1), 1.0);
        assert_eq!((has_element(&db, "Depot", "West"), has_element(&db, "Depot", "Shore")), (kept, kept), "{commit:?}");
        assert_eq!(num(&db, "Stock", &TOTAL), if kept { 5.0 } else { 1.0 }, "{commit:?}");
        assert_eq!(num(&db, "Stock", &E1), 0.0, "the Epilog ran after a rollback");
        let live = snapshot(&db);
        assert_eq!(snapshot(&reopen(db, dir.path())), live, "{commit:?}");
    }
}

/// A commit every second record and an error at the fourth: the first two
/// records stay whole (increments, plain writes), the third and the fourth
/// leave nothing, the fifth is never read and the Epilog does not run.
#[test]
fn an_error_at_a_record_keeps_the_records_committed_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    std::fs::write(dir.path().join("loads.csv"), "North,5\nSouth,7\nEast,1\nNorth,2\nSouth,3\n").unwrap();
    let mut p = prolog("p", "n = 0;");
    from_file(&mut p, "loads.csv", 0.0);
    p.data = "n = n + 1;
CellIncrementN(vUnits, 'Stock', vDepot, 'P1', 'Units');
CellPutN(n, 'Ledger', vDepot, 'P2', 'Units');
IF(n = 4);
  ProcessError;
ENDIF;
IF(MOD(n, 2) = 0);
  ProcessCommit;
ENDIF;"
        .into();
    p.epilog = "CellPutN(99, 'Ledger', 'East', 'P3', 'Units');".into();
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::Aborted, "{}", lines(&out));
    assert_eq!([N1, S1, E1].map(|at| num(&db, "Stock", &at)), [5.0, 7.0, 0.0]);
    assert_eq!(["North", "South", "East"].map(|d| num(&db, "Ledger", &[d, "P2", "Units"])), [1.0, 2.0, 0.0]);
    assert_eq!(num(&db, "Ledger", &["East", "P3", "Units"]), 0.0);
    let live = snapshot(&db);
    assert_eq!(snapshot(&reopen(db, dir.path())), live);
}

/// Called processes that end with a serious error and with
/// `ProcessRollback` leave their writes in the caller's transaction: a
/// commit by the caller after them makes those writes last, whatever the
/// caller does then.
#[test]
fn a_commit_after_called_processes_failed_keeps_what_they_wrote() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    store(
        &db,
        "fails",
        "CellPutN(2, 'Stock', 'South', 'P1', 'Units');
CellPutN(1, 'No Such Cube', 'x');
CellPutN(3, 'Stock', 'East', 'P1', 'Units');",
        &[],
    );
    store(&db, "rolls", "CellPutN(4, 'Ledger', 'South', 'P1', 'Units');\nProcessRollback;", &[]);
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
a = ExecuteProcess('fails');
b = ExecuteProcess('rolls');
CellPutN(a * 100 + b, 'Ledger', 'North', 'P1', 'Units');
ProcessCommit;
CellPutN(9, 'Ledger', 'East', 'P1', 'Units');
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!([N1, S1, E1].map(|at| num(&db, "Stock", &at)), [1.0, 2.0, 0.0]);
    assert_eq!([N1, S1, E1].map(|at| num(&db, "Ledger", &at)), [1120.0, 4.0, 0.0]);
}

/// A called process that commits and then calls `ProcessRollback` rolls
/// nothing back (the transaction is its caller's): what it wrote after its
/// commit is committed with the caller's writes when the caller ends well.
#[test]
fn a_called_process_that_commits_and_rolls_back_undoes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    store(
        &db,
        "inner",
        "CellPutN(2, 'Stock', 'South', 'P1', 'Units');
ProcessCommit;
CellPutN(3, 'Stock', 'East', 'P1', 'Units');
ProcessRollback;",
        &[],
    );
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
r = ExecuteProcess('inner');
CellPutN(r, 'Ledger', 'North', 'P1', 'Units');",
    );
    assert_ne!(status, Status::Aborted, "{log}");
    assert_ne!(status, Status::RollbackCalled, "{log}");
    assert_eq!([N1, S1, E1].map(|at| num(&db, "Stock", &at)), [1.0, 2.0, 3.0]);
    assert_eq!(num(&db, "Ledger", &N1), 20.0);
}

/// The same called process under a caller that aborts: what the called
/// process committed stays (the caller's write before the call with it),
/// what it wrote after its commit goes with the caller's rollback.
#[test]
fn a_caller_that_aborts_after_a_called_process_committed() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    store(
        &db,
        "inner",
        "CellPutN(2, 'Stock', 'South', 'P1', 'Units');
ProcessCommit;
CellPutN(3, 'Stock', 'East', 'P1', 'Units');
ProcessRollback;",
        &[],
    );
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
r = ExecuteProcess('inner');
CellPutN(r, 'Ledger', 'North', 'P1', 'Units');
ProcessError;",
    );
    assert_eq!(status, Status::Aborted, "{log}");
    assert_eq!([N1, S1, E1].map(|at| num(&db, "Stock", &at)), [1.0, 2.0, 0.0]);
    assert_eq!(num(&db, "Ledger", &N1), 0.0);
}

/// Every way a run ends after a commit: the ways that roll back leave
/// exactly what was committed (a number, a text, an increment), the others
/// what the run wrote last, and a restart from the log finds the same.
#[test]
fn every_ending_after_a_commit_leaves_what_it_should() {
    let endings = [
        ("ProcessRollback;", Status::RollbackCalled, false),
        ("ProcessError;", Status::Aborted, false),
        ("CellPutN(1, 'No Such Cube', 'x');", Status::Aborted, false),
        ("x = ExecuteProcess('No Such Process');", Status::Aborted, false),
        ("CellPutN(1, 'Stock', 'North', 'P1');", Status::Aborted, false),
        ("ProcessQuit;", Status::QuitCalled, true),
        ("ProcessBreak;", Status::CompletedSuccessfully, true),
        ("", Status::CompletedSuccessfully, true),
    ];
    for (ending, expected, kept) in endings {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let code = format!(
            "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
CellPutS('first', 'Stock', 'North', 'P1', 'Note');
CellIncrementN(5, 'Stock', 'South', 'P1', 'Units');
ProcessCommit;
CellPutN(2, 'Stock', 'North', 'P1', 'Units');
CellPutS('second', 'Stock', 'North', 'P1', 'Note');
CellIncrementN(7, 'Stock', 'South', 'P1', 'Units');
CellPutN(3, 'Ledger', 'East', 'P1', 'Units');
{ending}"
        );
        let (status, log) = go_run(&db, dir.path(), &code);
        assert_eq!(status, expected, "{ending:?}: {log}");
        let check = |db: &Database| {
            let found =
                (num(db, "Stock", &N1), text(db, "Stock", &NOTE), num(db, "Stock", &S1), num(db, "Ledger", &E1));
            let expected = match kept {
                true => (2.0, "second".to_string(), 12.0, 3.0),
                false => (1.0, "first".to_string(), 5.0, 0.0),
            };
            assert_eq!(found, expected, "after {ending:?}");
        };
        check(&db);
        check(&reopen(db, dir.path()));
    }
}

/// Commits at three depths of called processes, an error at the deepest
/// and a rollback by the run at the top: every write made before the last
/// commit (wherever it was made) stays, every one after it goes.
#[test]
fn commits_at_every_depth_of_called_processes() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    store(
        &db,
        "deep",
        "p = 'P' | NumberToString(pLevel);
CellPutN(pLevel, 'Stock', 'North', p, 'Units');
ProcessCommit;
CellPutN(pLevel * 10, 'Stock', 'South', p, 'Units');
IF(pLevel < 3);
  r = ExecuteProcess('deep', 'pLevel', pLevel + 1);
ENDIF;
CellPutN(pLevel * 100, 'Stock', 'East', p, 'Units');
IF(pLevel = 3);
  ProcessError;
ENDIF;",
        &[("pLevel", ParamValue::Number(1.0))],
    );
    let (status, log) = go_run(&db, dir.path(), "r = ExecuteProcess('deep', 'pLevel', 1);\nProcessRollback;");
    assert_eq!(status, Status::RollbackCalled, "{log}");
    let row = |depot: &str| ["P1", "P2", "P3"].map(|p| num(&db, "Stock", &[depot, p, "Units"]));
    assert_eq!(row("North"), [1.0, 2.0, 3.0]);
    assert_eq!(row("South"), [10.0, 20.0, 0.0]);
    assert_eq!(row("East"), [0.0, 0.0, 0.0]);
}

// ----- dimension changes around a commit -----

/// An element inserted in the Prolog is pending until the Prolog ends: a
/// commit before that commits the cells, not the element, and a rollback
/// then leaves no element.
#[test]
fn a_rollback_drops_dimension_changes_still_pending_after_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let (status, log) = go_run(
        &db,
        dir.path(),
        "DimensionElementInsert('Depot', '', 'West', 'N');
IF(DIMIX('Depot', 'West') = 0);
  ProcessError;
ENDIF;
CellPutN(1, 'Stock', 'North', 'P1', 'Units');
ProcessCommit;
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!(num(&db, "Stock", &N1), 1.0);
    assert!(!has_element(&db, "Depot", "West"));
    assert!(!has_element(&reopen(db, dir.path()), "Depot", "West"));
}

/// An element made, filled and committed, then deleted (its cells with
/// it) in the part of the run that is rolled back: the element is back
/// with its number, its text and its place under the total, also after a
/// restart from the log.
#[test]
fn a_delete_rolled_back_after_a_commit_brings_back_the_element_and_its_cells() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let (status, log) = go_run(
        &db,
        dir.path(),
        "DimensionElementInsertDirect('Depot', '', 'West', 'N');
DimensionElementComponentAddDirect('Depot', 'All Depots', 'West', 1);
CellPutN(4, 'Stock', 'West', 'P1', 'Units');
CellPutS('kept', 'Stock', 'West', 'P1', 'Note');
ProcessCommit;
DimensionElementDeleteDirect('Depot', 'West');
IF(DIMIX('Depot', 'West') <> 0);
  ProcessError;
ENDIF;
IF(CellGetN('Stock', 'All Depots', 'P1', 'Units') <> 0);
  ProcessError;
ENDIF;
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    let check = |db: &Database| {
        assert!(has_element(db, "Depot", "West"));
        assert_eq!(num(db, "Stock", &["West", "P1", "Units"]), 4.0);
        assert_eq!(text(db, "Stock", &["West", "P1", "Note"]), "kept");
        assert_eq!(num(db, "Stock", &TOTAL), 4.0);
    };
    check(&db);
    let live = snapshot(&db);
    let db = reopen(db, dir.path());
    check(&db);
    assert_eq!(snapshot(&db), live);
}

/// An element deleted and the deletion committed, then put back and filled
/// in the part that is rolled back: the element stays deleted, the total
/// is without it, and an element of its name added later starts empty
/// (also after a restart: the cells of the old one do not come back).
#[test]
fn an_element_deleted_and_committed_stays_deleted_when_the_run_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    put(&db, "Stock", &N1, 1.0);
    put(&db, "Stock", &E1, 3.0);
    put(&db, "Stock", &["East", "P1", "Note"], "east");
    let (status, log) = go_run(
        &db,
        dir.path(),
        "DimensionElementDeleteDirect('Depot', 'East');
ProcessCommit;
DimensionElementInsertDirect('Depot', '', 'East', 'N');
DimensionElementComponentAddDirect('Depot', 'All Depots', 'East', 1);
CellPutN(8, 'Stock', 'East', 'P1', 'Units');
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert!(!has_element(&db, "Depot", "East"));
    assert_eq!(num(&db, "Stock", &TOTAL), 1.0);
    let db = reopen(db, dir.path());
    assert!(!has_element(&db, "Depot", "East"));
    db.execute(vec![add("Depot", "East", ElementType::Numeric), edge("Depot", "All Depots", "East")]).unwrap();
    assert_eq!(num(&db, "Stock", &E1), 0.0);
    assert_eq!(text(&db, "Stock", &["East", "P1", "Note"]), "");
    assert_eq!(num(&db, "Stock", &TOTAL), 1.0);
    let db = reopen(db, dir.path());
    assert_eq!((num(&db, "Stock", &E1), num(&db, "Stock", &TOTAL)), (0.0, 1.0));
}

/// Attributes: one made, set and committed, then set again and another one
/// made in the part that is rolled back. The first keeps its committed
/// value, the second is not there.
#[test]
fn attributes_set_before_and_after_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let (status, log) = go_run(
        &db,
        dir.path(),
        "AttrInsert('Depot', '', 'Keeper', 'S');
AttrPutS('Ann', 'Depot', 'North', 'Keeper');
ProcessCommit;
AttrPutS('Bob', 'Depot', 'North', 'Keeper');
AttrInsert('Depot', '', 'Size', 'N');
AttrPutN(3, 'Depot', 'North', 'Size');
IF(ATTRS('Depot', 'North', 'Keeper') @<> 'Bob');
  ProcessError;
ENDIF;
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    let check = |db: &Database| {
        let (status, log) =
            go_run(db, dir.path(), "CellPutS(ATTRS('Depot', 'North', 'Keeper'), 'Ledger', 'North', 'P1', 'Note');");
        assert_eq!(status, Status::CompletedSuccessfully, "{log}");
        assert_eq!(text(db, "Ledger", &NOTE), "Ann");
        assert!(has_element(db, "}ElementAttributes_Depot", "Keeper"));
        assert!(!has_element(db, "}ElementAttributes_Depot", "Size"));
    };
    check(&db);
    check(&reopen(db, dir.path()));
}

/// Subsets that are no temporary ones: one made and committed keeps what
/// it held at the commit when later changes are rolled back, one made
/// after the commit is not there; one destroyed and the destruction
/// committed stays away when the run that made it again aborts.
#[test]
fn subsets_changed_before_and_after_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let (status, log) = go_run(
        &db,
        dir.path(),
        "SubsetCreate('Depot', 'Keep');
SubsetElementInsert('Depot', 'Keep', 'North', 1);
ProcessCommit;
SubsetElementInsert('Depot', 'Keep', 'South', 2);
SubsetCreate('Depot', 'Gone');
SubsetElementInsert('Depot', 'Gone', 'East', 1);
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!(subset(&db, "Depot", "Keep"), Some(vec!["North".to_string()]));
    assert_eq!(subset(&db, "Depot", "Gone"), None);
    let db = reopen(db, dir.path());
    assert_eq!(subset(&db, "Depot", "Keep"), Some(vec!["North".to_string()]));
    let (status, log) = go_run(
        &db,
        dir.path(),
        "SubsetDestroy('Depot', 'Keep');
ProcessCommit;
SubsetCreate('Depot', 'Keep');
SubsetElementInsert('Depot', 'Keep', 'East', 1);
ProcessError;",
    );
    assert_eq!(status, Status::Aborted, "{log}");
    assert_eq!(subset(&db, "Depot", "Keep"), None);
    assert_eq!(subset(&reopen(db, dir.path()), "Depot", "Keep"), None);
}

/// A cube made, filled and committed, then destroyed with another cube
/// that held data, all in the part that is rolled back: both cubes are
/// there with the cells they had at the commit.
#[test]
fn cubes_destroyed_after_a_commit_are_back_with_their_cells() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    put(&db, "Ledger", &N1, 7.0);
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CubeCreate('Racks', 'Depot', 'Period');
CellPutN(1, 'Racks', 'North', 'P1');
ProcessCommit;
CellPutN(2, 'Racks', 'South', 'P1');
CubeDestroy('Racks');
CubeDestroy('Ledger');
IF(CubeExists('Racks') + CubeExists('Ledger') <> 0);
  ProcessError;
ENDIF;
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    let check = |db: &Database| {
        assert_eq!(num(db, "Racks", &["North", "P1"]), 1.0);
        assert_eq!(num(db, "Racks", &["All Depots", "P1"]), 1.0);
        assert_eq!(num(db, "Ledger", &N1), 7.0);
    };
    check(&db);
    let live = snapshot(&db);
    let db = reopen(db, dir.path());
    check(&db);
    assert_eq!(snapshot(&db), live);
}

/// A cube made and filled by a run that rolls back, then made again by
/// another run with its dimensions the other way round: the second cube is
/// the only one there ever was, live and after a restart from the log.
#[test]
fn a_cube_made_in_a_run_rolled_back_and_made_again_otherwise() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let before = snapshot(&db);
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CubeCreate('Racks', 'Depot', 'Period');\nCellPutN(1, 'Racks', 'North', 'P1');\nProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!(snapshot(&db), before);
    let (status, log) =
        go_run(&db, dir.path(), "CubeCreate('Racks', 'Period', 'Depot');\nCellPutN(2, 'Racks', 'P1', 'South');");
    assert_eq!(status, Status::CompletedSuccessfully, "{log}");
    let live = snapshot(&db);
    let db = reopen(db, dir.path());
    assert_eq!(snapshot(&db), live);
    assert_eq!(num(&db, "Racks", &["P1", "All Depots"]), 2.0);
}

// ----- temporary views and subsets -----

/// Once a run has committed, its temporary subset and view are in the
/// database for others to see until it ends; a view that is no temporary
/// one, made before the commit, stays for good; one made after it goes
/// with the rollback. After the run (and after a restart from the log,
/// which holds the temporary objects' commit) no temporary object is left.
#[test]
fn temporary_objects_between_a_commit_and_the_end_of_a_run_that_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    signals(&db);
    let code = format!(
        "SubsetCreate('Depot', 'Passing', 1);
SubsetElementInsert('Depot', 'Passing', 'South', 1);
ViewCreate('Stock', 'Passing View', 1);
ViewCreate('Stock', 'Lasting', 0);
ProcessCommit;
ViewCreate('Stock', 'Late', 0);
SubsetCreate('Depot', 'Late Passing', 1);
{MARK}
{}
ProcessRollback;",
        wait_go()
    );
    std::thread::scope(|s| {
        let a = s.spawn(|| run(&db, dir.path(), &prolog("p", &code)));
        marked(&db);
        assert_eq!(subset(&db, "Depot", "Passing"), Some(vec!["South".to_string()]));
        assert!(has_view(&db, "Stock", "Passing View") && has_view(&db, "Stock", "Lasting"));
        assert!(!has_view(&db, "Stock", "Late"));
        assert_eq!(subset(&db, "Depot", "Late Passing"), None);
        go(&db);
        let out = a.join().unwrap();
        assert_eq!(out.status, Status::RollbackCalled, "{}", lines(&out));
    });
    let check = |db: &Database| {
        assert_eq!(subset(db, "Depot", "Passing"), None);
        assert_eq!(subset(db, "Depot", "Late Passing"), None);
        assert!(!has_view(db, "Stock", "Passing View"));
        assert!(!has_view(db, "Stock", "Late"));
        assert!(has_view(db, "Stock", "Lasting"));
    };
    check(&db);
    check(&reopen(db, dir.path()));
}

/// A temporary view made in the Prolog and committed there is the run's
/// data source; the Data pass commits at every record and the Epilog rolls
/// back. Every record was read, its writes stay, and the view is gone.
#[test]
fn a_temporary_view_committed_in_the_prolog_is_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    put(&db, "Stock", &N1, 2.0);
    put(&db, "Stock", &S1, 3.0);
    let mut p = prolog("p", "ViewCreate('Stock', 'zSource', 1);\nProcessCommit;");
    from_view(&mut p, "Stock", "zSource");
    p.data = "CellPutN(vValue * 10, 'Ledger', vDepot, vPeriod, vMeasure);\nProcessCommit;".into();
    p.epilog = "CellPutN(1, 'Ledger', 'East', 'P1', 'Units');\nProcessRollback;".into();
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::RollbackCalled, "{}", lines(&out));
    assert_eq!([N1, S1, E1].map(|at| num(&db, "Ledger", &at)), [20.0, 30.0, 0.0]);
    assert!(!has_view(&db, "Stock", "zSource"));
    assert!(!has_view(&reopen(db, dir.path()), "Stock", "zSource"));
}

// ----- slice copies and a rollback -----

/// A slice copy that is refused after it has committed the run's writes
/// (an element to copy to that is not there): what the run wrote before
/// the call stays although the run rolls back, nothing is copied, and what
/// the run wrote after the call is rolled back.
#[test]
fn a_slice_copy_refused_keeps_the_writes_it_committed_first() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    put(&db, "Ledger", &S1, 6.0);
    let (status, log) = go_run(
        &db,
        dir.path(),
        "n = 0;
CellPutN(1, 'Stock', 'North', 'P1', 'Units');
n = CubeSliceCopy('Ledger', 'Stock', '', 'Period', 'P1', 'P9');
CellPutN(2 + n, 'Stock', 'South', 'P1', 'Units');
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert!(log.contains("P9"), "{log}");
    assert_eq!([N1, S1, E1].map(|at| num(&db, "Stock", &at)), [1.0, 0.0, 0.0]);
    assert_eq!(stored(&db, "Stock"), (1, 0));
}

/// A slice of 220,000 cells is copied in lots of 100,000, each committed.
/// A transaction takes the cube as soon as the first lot is seen and keeps
/// it past the run's lock wait, so the copy fails at a later lot; the run
/// then writes a cell and rolls back. The lots copied stay whole (a
/// multiple of 100,000 cells, the number the error names), the write
/// before the copy stays, the one after it does not, the source is whole,
/// and a restart from the log finds the same. (Should the transaction not
/// get the cube in time, the copy is whole: the cells are then all there.)
#[test]
fn a_slice_copy_that_fails_at_a_later_lot_and_a_rollback_after_it() {
    const ITEMS: usize = 2200;
    const DAYS: usize = 100;
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(config(dir.path(), 1));
    grid(&db, "Heap", &[("Item", "i", ITEMS, "All Items"), ("Day", "d", DAYS, "All Days"), ("Phase", "f", 2, "Both")]);
    {
        let model = db.model();
        let id = |d: &str, name: String| model.dimension(d).unwrap().cell_element(&name).unwrap();
        let items: Vec<ElementId> = (1..=ITEMS).map(|i| id("Item", format!("i{i}"))).collect();
        let days: Vec<ElementId> = (1..=DAYS).map(|i| id("Day", format!("d{i}"))).collect();
        let f1 = id("Phase", "f1".into());
        let cells: Vec<CellWrite> = (0..ITEMS * DAYS)
            .map(|n| CellWrite {
                coords: vec![items[n / DAYS], days[n % DAYS], f1],
                value: CellValue::Number((n % 7 + 1) as f64),
            })
            .collect();
        db.execute(vec![Op::WriteCells { cube: "Heap".into(), cells }]).unwrap();
    }
    let all = ITEMS * DAYS;
    let whole: f64 = (0..all).map(|n| (n % 7 + 1) as f64).sum();
    let ended = AtomicBool::new(false);
    let (status, log) = std::thread::scope(|s| {
        let holder = s.spawn(|| {
            // (The first lot is committed: more cells than the source has.)
            let until = Instant::now() + NO_WAIT;
            while stored(&db, "Heap").0 <= all && Instant::now() < until {
                std::hint::spin_loop();
            }
            let mut tx = db.begin();
            let held = tx.lock_cube("Heap").is_ok();
            while held && !ended.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let found = go_run(
            &db,
            dir.path(),
            "n = 0;
CellPutN(1, 'Stock', 'North', 'P1', 'Units');
n = CubeSliceCopy('Heap', 'Heap', '', 'Phase', 'f1', 'f2');
CellPutN(2, 'Stock', 'South', 'P1', 'Units');
ProcessRollback;",
        );
        ended.store(true, Ordering::Release);
        holder.join().unwrap();
        found
    });
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &S1)), (1.0, 0.0));
    let copied = stored(&db, "Heap").0 - all;
    match log.contains("cells were copied before") {
        true => {
            assert!(copied == 100_000 || copied == 200_000, "{copied} cells copied: {log}");
            assert!(log.contains(&format!("({copied} cells were copied before")), "{copied} cells copied: {log}");
        }
        false => assert_eq!(copied, all, "{log}"),
    }
    assert_eq!(num(&db, "Heap", &["All Items", "All Days", "f1"]), whole);
    let partial = num(&db, "Heap", &["All Items", "All Days", "f2"]);
    assert!(partial > 0.0 && partial <= whole, "{partial}");
    let db = reopen_with(db, config(dir.path(), 1));
    assert_eq!(stored(&db, "Heap").0 - all, copied);
    assert_eq!(num(&db, "Heap", &["All Items", "All Days", "f1"]), whole);
    assert_eq!(num(&db, "Heap", &["All Items", "All Days", "f2"]), partial);
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &S1)), (1.0, 0.0));
}

// ----- processes started beside a run -----

/// A process started with `RunProcess` that writes the cell its caller
/// has written waits for the caller to end and writes after it, whether
/// the caller commits or rolls back: its value is the last one.
#[test]
fn a_process_started_beside_writes_after_the_caller_that_holds_its_cube() {
    for ending in ["", "ProcessRollback;", "ProcessError;"] {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        store(&db, "late", "CellPutN(7, 'Stock', 'North', 'P1', 'Units');", &[]);
        let code = format!(
            "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
IF(RunProcess('late') <> 0);
  ProcessQuit;
ENDIF;
Sleep(50);
CellPutN(2, 'Stock', 'South', 'P1', 'Units');
{ending}"
        );
        let (status, log) = go_run(&db, dir.path(), &code);
        assert_ne!(status, Status::QuitCalled, "{log}");
        eventually("the process started writes", || num(&db, "Stock", &N1) == 7.0);
        assert_eq!(num(&db, "Stock", &S1), if ending.is_empty() { 2.0 } else { 0.0 }, "{ending:?}");
        assert_eq!(num(&db, "Stock", &N1), 7.0, "{ending:?}");
    }
}

/// A process started beside a run reads nothing of what its caller has
/// written and not committed, and everything once the caller has committed
/// (the caller rolls back after: what the processes wrote stays).
#[test]
fn a_process_started_beside_reads_only_what_its_caller_committed() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    store(
        &db,
        "peek",
        "CellPutN(CellGetN('Stock', 'North', 'P1', 'Units') + 100, 'Ledger', pAt, 'P1', 'Units');",
        &[("pAt", ParamValue::Text("North".into()))],
    );
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellPutN(5, 'Stock', 'North', 'P1', 'Units');
first = ArrayCreateN();
ArrayPushN(first, AsyncExecuteProcess('peek', 'pAt', 'North'));
IF(JoinAsyncExecuteProcess(first, 30) <> 1);
  ProcessError;
ENDIF;
ProcessCommit;
second = ArrayCreateN();
ArrayPushN(second, AsyncExecuteProcess('peek', 'pAt', 'South'));
IF(JoinAsyncExecuteProcess(second, 30) <> 1);
  ProcessError;
ENDIF;
CellPutN(6, 'Stock', 'North', 'P1', 'Units');
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!((num(&db, "Ledger", &N1), num(&db, "Ledger", &S1)), (100.0, 105.0));
    assert_eq!(num(&db, "Stock", &N1), 5.0);
}

// ----- Synchronized -----

/// However a run ends (after a commit in its middle), the name and the
/// cube it took with `Synchronized` are free: the next run takes them
/// without a wait.
#[test]
fn every_ending_lets_go_of_a_name_and_of_a_cube_taken_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let endings = ["ProcessRollback;", "ProcessError;", "CellPutN(1, 'No Such Cube', 'x');", "ProcessQuit;", ""];
    let started = Instant::now();
    for lock in ["gate", "Stock"] {
        for ending in endings {
            let code = format!(
                "Synchronized('{lock}');
CellPutN(1, 'Ledger', 'North', 'P1', 'Units');
ProcessCommit;
CellPutN(2, 'Stock', 'South', 'P1', 'Units');
{ending}"
            );
            let (status, log) = go_run(&db, dir.path(), &code);
            assert_ne!(status, Status::HasMinorErrors, "'{lock}' was not free before {ending:?}: {log}");
        }
    }
    put(&db, "Stock", &N1, 3.0);
    assert!(started.elapsed() < NO_WAIT, "something waited for a lock: {:?}", started.elapsed());
}

/// A name and a cube the run holds are its own when it asks again (in
/// other letter case, after a commit) and when a process it calls asks:
/// nothing waits for itself.
#[test]
fn a_lock_asked_for_again_by_the_run_or_a_process_it_calls() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    store(
        &db,
        "again",
        "Synchronized('gate');\nSynchronized('Stock');\nCellIncrementN(1, 'Stock', 'South', 'P1', 'Units');",
        &[],
    );
    let started = Instant::now();
    let (status, log) = go_run(
        &db,
        dir.path(),
        "Synchronized('gate');
Synchronized('GATE');
Synchronized('Stock');
Synchronized('stock');
CellPutN(1, 'Stock', 'North', 'P1', 'Units');
r = ExecuteProcess('again');
ProcessCommit;
Synchronized('gate');
Synchronized('Stock');
r = r + ExecuteProcess('again');
CellPutN(r, 'Stock', 'East', 'P1', 'Units');",
    );
    assert_eq!(status, Status::CompletedSuccessfully, "{log}");
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_eq!([N1, S1, E1].map(|at| num(&db, "Stock", &at)), [1.0, 2.0, 0.0]);
}

/// A name taken by a called process is held by the run until the caller
/// ends, through the caller's commit: another run that asks for it
/// meanwhile waits the lock wait out (a minor error; it goes on without
/// the name), and gets it at once when the first run has ended.
#[test]
fn a_name_taken_by_a_called_process_is_held_until_the_caller_ends() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(config(dir.path(), 1));
    signals(&db);
    store(&db, "take", "Synchronized('gate');", &[]);
    let code = format!(
        "r = ExecuteProcess('take');
CellPutN(1, 'Ledger', 'North', 'P1', 'Units');
ProcessCommit;
{MARK}
{}",
        wait_go()
    );
    let other = "Synchronized('gate');\nCellIncrementN(5, 'Stock', 'North', 'P1', 'Units');";
    std::thread::scope(|s| {
        let a = s.spawn(|| run(&db, dir.path(), &prolog("first", &code)));
        marked(&db);
        let started = Instant::now();
        let (status, log) = go_run(&db, dir.path(), other);
        assert_eq!(status, Status::HasMinorErrors, "{log}");
        assert!(log.contains("gate"), "{log}");
        assert!(started.elapsed() >= Duration::from_millis(900), "it did not wait: {:?}", started.elapsed());
        go(&db);
        let out = a.join().unwrap();
        assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    });
    let (status, log) = go_run(&db, dir.path(), other);
    assert_eq!(status, Status::CompletedSuccessfully, "{log}");
    assert_eq!(num(&db, "Stock", &N1), 10.0);
}

/// A cube taken by name stays the run's through its commit, with nothing
/// pending: a plain writer of the cube waits until the run has ended (by a
/// rollback here) and then writes.
#[test]
fn a_cube_taken_by_name_keeps_plain_writers_out_through_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    signals(&db);
    let code = format!(
        "Synchronized('Stock');
CellPutN(1, 'Stock', 'North', 'P1', 'Units');
ProcessCommit;
{MARK}
{}
CellPutN(2, 'Stock', 'North', 'P1', 'Units');
ProcessRollback;",
        wait_go()
    );
    std::thread::scope(|s| {
        let a = s.spawn(|| run(&db, dir.path(), &prolog("p", &code)));
        marked(&db);
        assert_eq!(num(&db, "Stock", &N1), 1.0);
        let writer = s.spawn(|| put(&db, "Stock", &S1, 5.0));
        std::thread::sleep(Duration::from_millis(150));
        assert!(!writer.is_finished(), "the writer did not wait for the cube");
        go(&db);
        let out = a.join().unwrap();
        assert_eq!(out.status, Status::RollbackCalled, "{}", lines(&out));
        writer.join().unwrap();
    });
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &S1)), (1.0, 5.0));
}

// ----- runs beside other writers -----

/// A write that waits the lock wait out for a cube a transaction holds is
/// a minor error: the statement is skipped, the run's other writes are
/// committed, the holder is not disturbed, and the cube is free at once
/// when the holder commits (the run left no claim behind).
#[test]
fn a_write_that_waits_the_lock_out_is_skipped_and_the_rest_commits() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(config(dir.path(), 1));
    let mut tx = db.begin();
    tx.write_one("Stock", ids(&db, "Stock", &N1), CellValue::Number(9.0), false).unwrap();
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellPutN(1, 'Ledger', 'North', 'P1', 'Units');
CellPutN(2, 'Stock', 'North', 'P1', 'Units');
CellPutS('late', 'Stock', 'North', 'P1', 'Note');
CellPutN(3, 'Ledger', 'South', 'P1', 'Units');",
    );
    assert_eq!(status, Status::HasMinorErrors, "{log}");
    assert_eq!(log.lines().count(), 2, "{log}");
    assert!(log.contains("Stock"), "{log}");
    assert_eq!((num(&db, "Ledger", &N1), num(&db, "Ledger", &S1)), (1.0, 3.0));
    assert_eq!(num(&db, "Stock", &N1), 0.0);
    tx.commit().unwrap();
    assert_eq!((num(&db, "Stock", &N1), text(&db, "Stock", &NOTE)), (9.0, String::new()));
    let started = Instant::now();
    let (status, log) = go_run(&db, dir.path(), "CellPutN(4, 'Stock', 'North', 'P1', 'Units');");
    assert_eq!(status, Status::CompletedSuccessfully, "{log}");
    assert!(started.elapsed() < Duration::from_millis(900), "{:?}", started.elapsed());
    assert_eq!(num(&db, "Stock", &N1), 4.0);
}

/// A run that writes a cube a transaction holds waits for it, then reads
/// what the transaction committed and writes after it: the run's value
/// stands where both wrote, and what the run worked out from a cell of the
/// transaction is worked out from the committed value.
#[test]
fn a_run_waits_for_a_transaction_that_holds_its_cube_and_writes_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut tx = db.begin();
    tx.write_one("Stock", ids(&db, "Stock", &N1), CellValue::Number(1.0), false).unwrap();
    tx.write_one("Stock", ids(&db, "Stock", &S1), CellValue::Number(1.0), false).unwrap();
    std::thread::scope(|s| {
        let a = s.spawn(|| {
            go_run(
                &db,
                dir.path(),
                "CellPutN(2, 'Stock', 'North', 'P1', 'Units');
CellPutN(CellGetN('Stock', 'South', 'P1', 'Units') + 10, 'Stock', 'East', 'P1', 'Units');",
            )
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(!a.is_finished(), "the run did not wait for the cube");
        tx.commit().unwrap();
        let (status, log) = a.join().unwrap();
        assert_eq!(status, Status::CompletedSuccessfully, "{log}");
    });
    assert_eq!([N1, S1, E1].map(|at| num(&db, "Stock", &at)), [2.0, 1.0, 11.0]);
}

/// A plain writer that waits for a run's cube writes when the run rolls
/// back: its value stands, nothing of the run does.
#[test]
fn a_writer_waiting_for_a_run_writes_when_the_run_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    signals(&db);
    let code = format!(
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
CellPutN(1, 'Stock', 'South', 'P1', 'Units');
{MARK}
{}
ProcessRollback;",
        wait_go()
    );
    std::thread::scope(|s| {
        let a = s.spawn(|| run(&db, dir.path(), &prolog("p", &code)));
        marked(&db);
        let writer = s.spawn(|| put(&db, "Stock", &N1, 2.0));
        std::thread::sleep(Duration::from_millis(150));
        assert!(!writer.is_finished(), "the writer did not wait for the cube");
        go(&db);
        assert_eq!(a.join().unwrap().status, Status::RollbackCalled);
        writer.join().unwrap();
    });
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &S1)), (2.0, 0.0));
    assert_eq!(stored(&db, "Stock"), (1, 0));
}

/// Two runs that each hold a cube they wrote and then write the other's:
/// one of them gets a minor error at once (not after the lock wait) and
/// goes on, the other gets the cube when the first has ended. Each run's
/// first write is committed; of the two second writes exactly one is.
#[test]
fn two_runs_that_write_two_cubes_in_opposite_order() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    signals(&db);
    let code = |own: &str, other: &str, depot: &str, seen: &str| {
        format!(
            "CellPutN(1, '{own}', '{depot}', 'P1', 'Units');
{}
{}
CellPutN(2, '{other}', '{depot}', 'P2', 'Units');",
            mark_at(depot),
            wait_while(&format!("CellGetN('Signal', '{seen}', 'P1', 'Units') = 0"))
        )
    };
    let (first, second) = (code("Stock", "Ledger", "North", "East"), code("Ledger", "Stock", "East", "North"));
    let started = Instant::now();
    let (a, b) = std::thread::scope(|s| {
        let a = s.spawn(|| go_run(&db, dir.path(), &first));
        let b = s.spawn(|| go_run(&db, dir.path(), &second));
        (a.join().unwrap(), b.join().unwrap())
    });
    assert!(started.elapsed() < NO_WAIT, "the runs waited the lock out: {:?}", started.elapsed());
    let gave_up = [&a, &b].iter().filter(|r| r.0 == Status::HasMinorErrors).count();
    let went_through = [&a, &b].iter().filter(|r| r.0 == Status::CompletedSuccessfully).count();
    assert_eq!((gave_up, went_through), (1, 1), "{a:?} {b:?}");
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Ledger", &E1)), (1.0, 1.0));
    let second_writes = [num(&db, "Ledger", &["North", "P2", "Units"]), num(&db, "Stock", &["East", "P2", "Units"])];
    let expected = if a.0 == Status::CompletedSuccessfully { [2.0, 0.0] } else { [0.0, 2.0] };
    assert_eq!(second_writes, expected, "{a:?} {b:?}");
}

/// Three runs in a ring, each holding a cube and writing the next one's:
/// the ring is found at once, at least one run gives up its second write
/// and no more than two do, every run ends and commits its first write,
/// and a second write is there exactly for each run that did not give up.
#[test]
fn three_runs_that_wait_for_each_other_in_a_ring() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    signals(&db);
    let ring = [("Stock", "Ledger", "North"), ("Ledger", "Spare", "South"), ("Spare", "Stock", "East")];
    let codes: Vec<String> = ring
        .iter()
        .map(|(own, next, depot)| {
            format!(
                "CellPutN(1, '{own}', '{depot}', 'P1', 'Units');
{}
{}
CellPutN(2, '{next}', '{depot}', 'P2', 'Units');",
                mark_at(depot),
                wait_while("CellGetN('Signal', 'All Depots', 'P1', 'Units') < 3")
            )
        })
        .collect();
    let started = Instant::now();
    let ends: Vec<(Status, String)> = std::thread::scope(|s| {
        let runs: Vec<_> = codes.iter().map(|code| s.spawn(|| go_run(&db, dir.path(), code))).collect();
        runs.into_iter().map(|r| r.join().unwrap()).collect()
    });
    assert!(started.elapsed() < NO_WAIT, "the runs waited the lock out: {:?}", started.elapsed());
    let gave_up = ends.iter().filter(|e| e.0 == Status::HasMinorErrors).count();
    assert!((1..=2).contains(&gave_up), "{ends:?}");
    for ((own, next, depot), (status, log)) in ring.iter().zip(&ends) {
        assert_eq!(num(&db, own, &[depot, "P1", "Units"]), 1.0, "{own}: {log}");
        let second = num(&db, next, &[depot, "P2", "Units"]);
        match status {
            Status::CompletedSuccessfully => assert_eq!(second, 2.0, "{own}"),
            Status::HasMinorErrors => assert_eq!(second, 0.0, "{own}: {log}"),
            other => panic!("{own} ended {other:?}: {log}"),
        }
    }
}

/// A run in one shard's cube and a transaction in another's, each then
/// writing the other's cube: one of the two is refused at once. Whichever
/// it is, the other one's writes are whole in both shards, the refused
/// one's are as far as it chose to go, and a restart finds the same.
#[test]
fn a_run_and_a_transaction_that_deadlock_across_shards() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(sharded(dir.path(), 2, LOCK_WAIT));
    assert_ne!(db.model().cube("Stock").unwrap().shard(), db.model().cube("Ledger").unwrap().shard());
    signals(&db);
    let code = format!(
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
{MARK}
CellPutN(1, 'Ledger', 'South', 'P1', 'Units');"
    );
    let mut tx = db.begin();
    tx.write_one("Ledger", ids(&db, "Ledger", &N1), CellValue::Number(9.0), false).unwrap();
    let started = Instant::now();
    let run_gave_up = std::thread::scope(|s| {
        let a = s.spawn(|| go_run(&db, dir.path(), &code));
        marked(&db);
        let asked = tx.write_one("Stock", ids(&db, "Stock", &S1), CellValue::Number(9.0), false);
        let refused = asked.is_err();
        match asked {
            Ok(()) => drop(tx.commit().unwrap()),
            Err(_) => drop(tx),
        }
        let (status, log) = a.join().unwrap();
        match refused {
            true => assert_eq!(status, Status::CompletedSuccessfully, "{log}"),
            false => assert_eq!(status, Status::HasMinorErrors, "{log}"),
        }
        !refused
    });
    assert!(started.elapsed() < NO_WAIT, "a lock was waited out: {:?}", started.elapsed());
    let check = |db: &Database| {
        let found = [num(db, "Stock", &N1), num(db, "Ledger", &S1), num(db, "Ledger", &N1), num(db, "Stock", &S1)];
        assert_eq!(found, if run_gave_up { [1.0, 0.0, 9.0, 9.0] } else { [1.0, 1.0, 0.0, 0.0] });
    };
    check(&db);
    check(&reopen_with(db, sharded(dir.path(), 2, LOCK_WAIT)));
}

/// Six runs beside each other increment two cells, commit every five
/// steps, and half of them end with a large increment that is rolled
/// back: every committed increment is there once, none of the others.
#[test]
fn increments_of_runs_that_commit_and_roll_back_beside_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let code = |ending: &str| {
        format!(
            "i = 1;
WHILE(i <= 20);
  CellIncrementN(1, 'Stock', 'North', 'P1', 'Units');
  CellIncrementN(i, 'Stock', 'South', 'P1', 'Units');
  IF(MOD(i, 5) = 0);
    ProcessCommit;
  ENDIF;
  i = i + 1;
END;
CellIncrementN(1000, 'Stock', 'North', 'P1', 'Units');
{ending}"
        )
    };
    let (kept, rolled) = (code(""), code("ProcessRollback;"));
    std::thread::scope(|s| {
        let runs: Vec<_> = (0..6)
            .map(|k| {
                let code = if k % 2 == 0 { &kept } else { &rolled };
                s.spawn(|| go_run(&db, dir.path(), code))
            })
            .collect();
        for (k, r) in runs.into_iter().enumerate() {
            let (status, log) = r.join().unwrap();
            let expected = if k % 2 == 0 { Status::CompletedSuccessfully } else { Status::RollbackCalled };
            assert_eq!(status, expected, "{log}");
        }
    });
    let check = |db: &Database| assert_eq!((num(db, "Stock", &N1), num(db, "Stock", &S1)), (3120.0, 1260.0));
    check(&db);
    check(&reopen(db, dir.path()));
}

/// `CellIncrementN` takes no lock: a run of increments does not wait for a
/// transaction that holds the cube with a write pending. The increments
/// are committed at once; the transaction's write of the same cell, which
/// commits later, stands over them.
#[test]
fn an_increment_does_not_wait_for_the_owner_of_the_cube() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(config(dir.path(), 3));
    let mut tx = db.begin();
    tx.write_one("Stock", ids(&db, "Stock", &N1), CellValue::Number(100.0), false).unwrap();
    let started = Instant::now();
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellIncrementN(5, 'Stock', 'North', 'P1', 'Units');\nCellIncrementN(6, 'Stock', 'South', 'P1', 'Units');",
    );
    assert_eq!(status, Status::CompletedSuccessfully, "{log}");
    assert!(started.elapsed() < Duration::from_millis(2500), "it waited: {:?}", started.elapsed());
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &S1)), (5.0, 6.0));
    tx.commit().unwrap();
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &S1)), (100.0, 6.0));
    let db = reopen_with(db, config(dir.path(), 3));
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &S1)), (100.0, 6.0));
}

/// An increment a run holds pending is added to the cell as it is when
/// the run commits: a plain write of the cell that commits meanwhile (it
/// does not wait for the run) is not lost, and neither is the increment.
#[test]
fn a_pending_increment_is_added_to_what_was_written_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(config(dir.path(), 3));
    signals(&db);
    let code = format!(
        "CellIncrementN(5, 'Stock', 'North', 'P1', 'Units');
IF(CellGetN('Stock', 'North', 'P1', 'Units') <> 5);
  ProcessError;
ENDIF;
{MARK}
{}",
        wait_go()
    );
    std::thread::scope(|s| {
        let a = s.spawn(|| run(&db, dir.path(), &prolog("p", &code)));
        marked(&db);
        let written = db.write_cell("Stock", &specs(&N1), 100.0);
        go(&db);
        let out = a.join().unwrap();
        assert!(written.is_ok(), "the write waited for the run: {written:?}");
        assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    });
    assert_eq!(num(&db, "Stock", &N1), 105.0);
    assert_eq!(num(&reopen_with(db, config(dir.path(), 3)), "Stock", &N1), 105.0);
}

/// An element is deleted, and another one added under the total, while a
/// run holds writes to cells of both the deleted element and others. The
/// model change does not wait for the run; the run commits its other
/// cells; the deleted element's cells are no cells (an element of that
/// name added later starts empty), and a restart from the log agrees.
#[test]
#[ignore = "finding: a run that wrote a cell of an element deleted meanwhile fails whole at its commit (NotFound Element \"#2\")"]
fn an_element_deleted_under_a_run_that_wrote_its_cells() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(config(dir.path(), 3));
    signals(&db);
    let code = format!(
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
CellPutN(3, 'Stock', 'East', 'P1', 'Units');
CellPutS('east', 'Stock', 'East', 'P1', 'Note');
{MARK}
{}
CellPutN(2, 'Stock', 'South', 'P1', 'Units');",
        wait_go()
    );
    std::thread::scope(|s| {
        let a = s.spawn(|| ti::execute_definition(&db, &prolog("p", &code), &[], &env(dir.path())));
        marked(&db);
        let changed = db.execute(vec![
            Op::DeleteElement { dimension: "Depot".into(), hierarchy: String::new(), name: "East".into() },
            add("Depot", "West", ElementType::Numeric),
            edge("Depot", "All Depots", "West"),
        ]);
        go(&db);
        let ended = a.join().unwrap();
        assert!(changed.is_ok(), "the model change waited for the run: {changed:?}");
        let out = ended.expect("the run commits what it wrote to the elements that are left");
        assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    });
    assert_eq!([N1, S1, TOTAL].map(|at| num(&db, "Stock", &at)), [1.0, 2.0, 3.0]);
    assert!(!has_element(&db, "Depot", "East"));
    let live = snapshot(&db);
    let db = reopen_with(db, config(dir.path(), 3));
    assert_eq!(snapshot(&db), live);
    db.execute(vec![add("Depot", "East", ElementType::Numeric), edge("Depot", "All Depots", "East")]).unwrap();
    assert_eq!((num(&db, "Stock", &E1), text(&db, "Stock", &["East", "P1", "Note"])), (0.0, String::new()));
    assert_eq!(num(&db, "Stock", &TOTAL), 3.0);
}

/// A cube is deleted and made again while a run holds writes to it (and
/// to another cube) and writes it again after. However the run ends, what
/// the database then holds is what a restart from the log finds, the
/// other cube's write is there if and only if the run committed, and the
/// new cube holds either both of the run's cells or neither.
#[test]
fn a_cube_deleted_and_made_again_under_a_run_that_wrote_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(config(dir.path(), 3));
    signals(&db);
    let code = format!(
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
CellPutN(1, 'Ledger', 'North', 'P1', 'Units');
{MARK}
{}
CellPutN(2, 'Stock', 'South', 'P1', 'Units');",
        wait_go()
    );
    let ended = std::thread::scope(|s| {
        let a = s.spawn(|| ti::execute_definition(&db, &prolog("p", &code), &[], &env(dir.path())));
        marked(&db);
        let dropped = db.execute(vec![Op::DeleteCube { name: "Stock".into() }]);
        let made = db.execute(vec![Op::CreateCube {
            name: "Stock".into(),
            dimensions: vec!["Depot".into(), "Period".into(), "Measure".into()],
        }]);
        go(&db);
        let ended = a.join().unwrap();
        assert!(dropped.is_ok() && made.is_ok(), "the model change waited for the run: {dropped:?} {made:?}");
        ended
    });
    let committed = matches!(&ended, Ok(out) if !matches!(out.status, Status::Aborted | Status::RollbackCalled));
    assert_eq!(num(&db, "Ledger", &N1), if committed { 1.0 } else { 0.0 }, "{:?}", ended.map(|o| lines(&o)));
    let cells = (num(&db, "Stock", &N1), num(&db, "Stock", &S1));
    assert!(cells == (0.0, 0.0) || cells == (1.0, 2.0), "half of the run's cells: {cells:?}");
    let live = snapshot(&db);
    assert_eq!(snapshot(&reopen_with(db, config(dir.path(), 3))), live);
}

/// Model changes of others are committed while a run holds increments,
/// plain writes, an emptied cell, a text and a cleared cube pending (an
/// element added to a dimension of its cubes, rules set on its cube and on
/// another, a subset saved), and an increment of a cell the run has
/// incremented is committed meanwhile: the run's commit, staged again on
/// the changed model, leaves every cell as it would have been, in one
/// shard and in two, and a restart from the logs agrees.
#[test]
fn model_changes_under_a_run_leave_its_writes_as_they_would_have_been() {
    let changes: [(&str, Vec<Op>); 6] = [
        ("nothing", vec![]),
        ("an element", vec![add("Depot", "West", ElementType::Numeric), edge("Depot", "All Depots", "West")]),
        ("a period", vec![add("Period", "P4", ElementType::Numeric)]),
        ("rules elsewhere", vec![Op::SetRules { cube: "Spare".into(), rules: Some("['P3', 'Units'] = N: 1;".into()) }]),
        (
            "rules here",
            vec![Op::SetRules { cube: "Stock".into(), rules: Some("['P3', 'Units'] = N: ['P1', 'Units'];".into()) }],
        ),
        (
            "a subset",
            vec![Op::CreateSubset {
                dimension: "Depot".into(),
                hierarchy: String::new(),
                name: "Some".into(),
                expression: None,
                elements: vec!["North".into()],
            }],
        ),
    ];
    for shards in [1, 2] {
        for (what, ops) in &changes {
            let dir = tempfile::tempdir().unwrap();
            let db = open_with(sharded(dir.path(), shards, 3));
            signals(&db);
            put(&db, "Stock", &N1, 10.0);
            put(&db, "Stock", &S1, 20.0);
            put(&db, "Stock", &NOTE, "old");
            put(&db, "Ledger", &N1, 1.0);
            let code = format!(
                "CellIncrementN(1, 'Stock', 'North', 'P1', 'Units');
CellPutN(5, 'Stock', 'East', 'P1', 'Units');
CubeClearData('Ledger');
CellIncrementN(2, 'Ledger', 'South', 'P1', 'Units');
CellPutS('new', 'Stock', 'North', 'P1', 'Note');
CellPutN(0, 'Stock', 'South', 'P1', 'Units');
{MARK}
{}
CellIncrementN(3, 'Stock', 'North', 'P1', 'Units');
CellPutN(7, 'Ledger', 'East', 'P1', 'Units');",
                wait_go()
            );
            std::thread::scope(|s| {
                let a = s.spawn(|| ti::execute_definition(&db, &prolog("p", &code), &[], &env(dir.path())));
                marked(&db);
                let changed = if ops.is_empty() { Ok(0) } else { db.execute(ops.clone()) };
                let added = ti::execute_definition(
                    &db,
                    &prolog("beside", "CellIncrementN(100, 'Stock', 'North', 'P1', 'Units');"),
                    &[],
                    &env(dir.path()),
                );
                go(&db);
                let ended = a.join().unwrap();
                assert!(changed.is_ok(), "{what}: {changed:?}");
                assert_eq!(added.map(|o| o.status).ok(), Some(Status::CompletedSuccessfully), "{what}");
                let out = ended.unwrap_or_else(|e| panic!("{what}, {shards} shard(s): the run failed: {e}"));
                assert_eq!(out.status, Status::CompletedSuccessfully, "{what}: {}", lines(&out));
            });
            let check = |db: &Database, when: &str| {
                let found = (
                    [N1, S1, E1].map(|at| num(db, "Stock", &at)),
                    text(db, "Stock", &NOTE),
                    [N1, S1, E1].map(|at| num(db, "Ledger", &at)),
                );
                let expected = ([114.0, 0.0, 5.0], "new".to_string(), [0.0, 2.0, 7.0]);
                assert_eq!(found, expected, "{what}, {shards} shard(s), {when}");
            };
            check(&db, "live");
            let live = snapshot(&db);
            let db = reopen_with(db, sharded(dir.path(), shards, 3));
            check(&db, "restarted");
            assert_eq!(snapshot(&db), live, "{what}, {shards} shard(s)");
        }
    }
}

/// Two runs each add an element of their own to the same dimension and
/// fill it; the second starts and commits while the first has its element
/// and cells pending. Both elements are there after, each with the cells
/// its own run wrote and no others (the first run's cells are not at the
/// second run's element), live and after a restart from the log.
#[test]
#[ignore = "finding: cells a run wrote to an element it added land at the element another run added to the dimension meanwhile"]
fn two_runs_that_each_add_an_element_and_fill_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(config(dir.path(), 3));
    signals(&db);
    let code = format!(
        "DimensionElementInsertDirect('Depot', '', 'West', 'N');
DimensionElementComponentAddDirect('Depot', 'All Depots', 'West', 1);
CellPutN(1, 'Stock', 'West', 'P1', 'Units');
CellPutS('west', 'Stock', 'West', 'P1', 'Note');
CellIncrementN(10, 'Spare', 'West', 'P1', 'Units');
{MARK}
{}
CellPutN(3, 'Stock', 'West', 'P2', 'Units');",
        wait_go()
    );
    let beside = "DimensionElementInsertDirect('Depot', '', 'Shore', 'N');
DimensionElementComponentAddDirect('Depot', 'All Depots', 'Shore', 1);
CellPutN(2, 'Ledger', 'Shore', 'P1', 'Units');";
    std::thread::scope(|s| {
        let a = s.spawn(|| ti::execute_definition(&db, &prolog("p", &code), &[], &env(dir.path())));
        marked(&db);
        let other = ti::execute_definition(&db, &prolog("beside", beside), &[], &env(dir.path()));
        go(&db);
        let ended = a.join().unwrap();
        assert_eq!(other.map(|o| o.status).ok(), Some(Status::CompletedSuccessfully));
        let out = ended.expect("the first run commits");
        assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    });
    let check = |db: &Database| {
        assert!(has_element(db, "Depot", "West") && has_element(db, "Depot", "Shore"));
        let at = |cube: &str, depot: &str, period: &str| num(db, cube, &[depot, period, "Units"]);
        assert_eq!([at("Stock", "West", "P1"), at("Stock", "West", "P2"), at("Spare", "West", "P1")], [1.0, 3.0, 10.0]);
        assert_eq!([at("Stock", "Shore", "P1"), at("Stock", "Shore", "P2"), at("Spare", "Shore", "P1")], [0.0; 3]);
        assert_eq!((at("Ledger", "Shore", "P1"), at("Ledger", "West", "P1")), (2.0, 0.0));
        assert_eq!(text(db, "Stock", &["West", "P1", "Note"]), "west");
        assert_eq!(text(db, "Stock", &["Shore", "P1", "Note"]), "");
        assert_eq!((at("Stock", "All Depots", "P1"), at("Ledger", "All Depots", "P1")), (1.0, 2.0));
    };
    check(&db);
    let live = snapshot(&db);
    let db = reopen_with(db, config(dir.path(), 3));
    check(&db);
    assert_eq!(snapshot(&db), live);
}

/// Two runs add the same element (each found it missing) and fill it in
/// different cubes; the second commits while the first has everything
/// pending. The element is there once, with the cells of both runs, and
/// neither run fails.
#[test]
#[ignore = "finding: a run that added an element another run added and committed meanwhile fails whole at its commit (AlreadyExists)"]
fn two_runs_that_add_the_same_element_and_fill_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(config(dir.path(), 3));
    signals(&db);
    let insert = "IF(DIMIX('Depot', 'West') = 0);
  DimensionElementInsertDirect('Depot', '', 'West', 'N');
  DimensionElementComponentAddDirect('Depot', 'All Depots', 'West', 1);
ENDIF;";
    let code = format!(
        "{insert}
CellPutN(1, 'Stock', 'West', 'P1', 'Units');
{MARK}
{}
CellPutN(3, 'Stock', 'West', 'P2', 'Units');",
        wait_go()
    );
    let beside = format!("{insert}\nCellPutN(2, 'Ledger', 'West', 'P1', 'Units');");
    std::thread::scope(|s| {
        let a = s.spawn(|| ti::execute_definition(&db, &prolog("p", &code), &[], &env(dir.path())));
        marked(&db);
        let other = ti::execute_definition(&db, &prolog("beside", &beside), &[], &env(dir.path()));
        go(&db);
        let ended = a.join().unwrap();
        assert_eq!(other.map(|o| o.status).ok(), Some(Status::CompletedSuccessfully));
        let out = ended.expect("the first run commits");
        assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    });
    let check = |db: &Database| {
        let at = |cube: &str, period: &str| num(db, cube, &["West", period, "Units"]);
        assert_eq!([at("Stock", "P1"), at("Stock", "P2"), at("Ledger", "P1")], [1.0, 3.0, 2.0]);
        assert_eq!((num(db, "Stock", &TOTAL), num(db, "Ledger", &TOTAL)), (1.0, 2.0));
    };
    check(&db);
    let live = snapshot(&db);
    let db = reopen_with(db, config(dir.path(), 3));
    check(&db);
    assert_eq!(snapshot(&db), live);
}

/// Folder copies are taken, one after another, while a run commits two
/// cubes and a text hundreds of times (each commit one record): every
/// copy opens at one of the run's commits, with the cells of both cubes
/// from the same commit.
#[test]
fn copies_of_the_folder_taken_while_a_run_commits_hold_whole_commits() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(sharded(dir.path(), 1, LOCK_WAIT));
    let code = "i = 1;
WHILE(i <= 400);
  CellPutN(i, 'Stock', 'North', 'P1', 'Units');
  CellPutN(i * 2, 'Ledger', 'South', 'P1', 'Units');
  CellIncrementN(3, 'Spare', 'East', 'P1', 'Units');
  CellPutS(NumberToString(i), 'Stock', 'North', 'P1', 'Note');
  ProcessCommit;
  i = i + 1;
END;";
    std::thread::scope(|s| {
        let a = s.spawn(|| go_run(&db, dir.path(), code));
        let mut copies = Vec::new();
        while !a.is_finished() && copies.len() < 12 {
            copies.push(folder_copy(dir.path()));
        }
        let (status, log) = a.join().unwrap();
        assert_eq!(status, Status::CompletedSuccessfully, "{log}");
        for copy in copies {
            let other = Database::open(sharded(copy.path(), 1, LOCK_WAIT)).unwrap();
            let i = num(&other, "Stock", &N1);
            let found = (num(&other, "Ledger", &S1), num(&other, "Spare", &E1), text(&other, "Stock", &NOTE));
            let note = if i == 0.0 { String::new() } else { format!("{i}") };
            assert_eq!(found, (i * 2.0, i * 3.0, note), "a copy at commit {i}");
            other.shutdown().unwrap();
        }
    });
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Ledger", &S1), num(&db, "Spare", &E1)), (400.0, 800.0, 1200.0));
}

// ----- several shards -----

/// A run that writes cubes of two shards (numbers, a text, an increment)
/// and changes a dimension, then rolls back, aborts or fails: nothing of
/// it is in either shard or in the catalog, no log has a record of it,
/// and a restart finds what was there before.
#[test]
fn a_rollback_of_writes_in_two_shards_leaves_neither() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open_with(sharded(dir.path(), 2, LOCK_WAIT));
    assert_ne!(db.model().cube("Stock").unwrap().shard(), db.model().cube("Ledger").unwrap().shard());
    put(&db, "Stock", &S1, 5.0);
    put(&db, "Ledger", &S1, 6.0);
    let before = (positions(&db), snapshot(&db));
    for (ending, expected) in [
        ("ProcessRollback;", Status::RollbackCalled),
        ("ProcessError;", Status::Aborted),
        ("CellPutN(1, 'No Such Cube', 'x');", Status::Aborted),
    ] {
        let code = format!(
            "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
CellPutS('n', 'Stock', 'North', 'P1', 'Note');
CellPutN(2, 'Ledger', 'North', 'P1', 'Units');
CellIncrementN(3, 'Ledger', 'South', 'P1', 'Units');
CellPutN(0, 'Stock', 'South', 'P1', 'Units');
DimensionElementInsertDirect('Depot', '', 'West', 'N');
CellPutN(4, 'Stock', 'West', 'P1', 'Units');
CellPutN(4, 'Ledger', 'West', 'P1', 'Units');
{ending}"
        );
        let (status, log) = go_run(&db, dir.path(), &code);
        assert_eq!(status, expected, "{log}");
        assert_eq!((positions(&db), snapshot(&db)), before, "after {ending:?}");
        db = reopen_with(db, sharded(dir.path(), 2, LOCK_WAIT));
        assert_eq!(snapshot(&db), before.1, "restarted after {ending:?}");
    }
}

/// A run builds a dimension and a cube over it, fills that cube and cubes
/// of the other shards, commits, writes them all again and then ends well
/// or aborts: live, after a restart from the logs and after a checkpoint
/// and another restart, every shard holds the same part of the run.
#[test]
fn a_run_that_builds_a_cube_and_writes_three_shards() {
    for (ending, expected) in [("", Status::CompletedSuccessfully), ("ProcessError;", Status::Aborted)] {
        let dir = tempfile::tempdir().unwrap();
        let db = open_with(sharded(dir.path(), 3, LOCK_WAIT));
        let code = format!(
            "DimensionCreate('Bay');
DimensionElementInsertDirect('Bay', '', 'B1', 'N');
DimensionElementInsertDirect('Bay', '', 'B2', 'N');
CubeCreate('Racks', 'Bay', 'Period');
CellPutN(1, 'Racks', 'B1', 'P1');
CellPutN(2, 'Stock', 'North', 'P1', 'Units');
CellPutN(3, 'Ledger', 'North', 'P1', 'Units');
CellIncrementN(4, 'Spare', 'North', 'P1', 'Units');
ProcessCommit;
CellPutN(5, 'Racks', 'B2', 'P2');
CellPutN(6, 'Stock', 'South', 'P1', 'Units');
CellPutS('late', 'Ledger', 'South', 'P1', 'Note');
CellIncrementN(7, 'Spare', 'North', 'P1', 'Units');
{ending}"
        );
        let (status, log) = go_run(&db, dir.path(), &code);
        assert_eq!(status, expected, "{log}");
        let all = ending.is_empty();
        let check = |db: &Database| {
            let found = (
                [num(db, "Racks", &["B1", "P1"]), num(db, "Racks", &["B2", "P2"])],
                [num(db, "Stock", &N1), num(db, "Stock", &S1), num(db, "Ledger", &N1), num(db, "Spare", &N1)],
                text(db, "Ledger", &["South", "P1", "Note"]),
            );
            let expected = match all {
                true => ([1.0, 5.0], [2.0, 6.0, 3.0, 11.0], "late".to_string()),
                false => ([1.0, 0.0], [2.0, 0.0, 3.0, 4.0], String::new()),
            };
            assert_eq!(found, expected, "after {ending:?}");
        };
        check(&db);
        let live = snapshot(&db);
        let db = reopen_with(db, sharded(dir.path(), 3, LOCK_WAIT));
        check(&db);
        assert_eq!(snapshot(&db), live, "from the logs, after {ending:?}");
        db.checkpoint().unwrap();
        let db = reopen_with(db, sharded(dir.path(), 3, LOCK_WAIT));
        assert_eq!(snapshot(&db), live, "from the checkpoint, after {ending:?}");
    }
}

/// A dimension and a cube built and filled, with cells of two other
/// shards' cubes, by a run that rolls back without a commit: no cube, no
/// dimension, no cell and no log record, live and after a restart.
#[test]
fn a_cube_built_and_filled_by_a_run_that_rolls_back_is_nowhere() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(sharded(dir.path(), 3, LOCK_WAIT));
    put(&db, "Stock", &N1, 1.0);
    let before = (positions(&db), snapshot(&db));
    let (status, log) = go_run(
        &db,
        dir.path(),
        "DimensionCreate('Bay');
DimensionElementInsertDirect('Bay', '', 'B1', 'N');
CubeCreate('Racks', 'Bay', 'Period');
CellPutN(1, 'Racks', 'B1', 'P1');
CellPutN(2, 'Stock', 'North', 'P1', 'Units');
CellPutN(3, 'Ledger', 'North', 'P1', 'Units');
IF(CellGetN('Racks', 'B1', 'P1') + CellGetN('Stock', 'All Depots', 'P1', 'Units') <> 3);
  ProcessError;
ENDIF;
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!((positions(&db), snapshot(&db)), before);
    assert!(!has_cube(&db, "Racks") && db.model().dimension("Bay").is_err());
    let db = reopen_with(db, sharded(dir.path(), 3, LOCK_WAIT));
    assert_eq!(snapshot(&db), before.1);
    assert!(!has_cube(&db, "Racks") && db.model().dimension("Bay").is_err());
}

/// A run writes a cube of one shard and waits the lock out for a cube of
/// another shard that a transaction holds: the first shard's write is
/// committed alone, the transaction's write is what the other shard gets,
/// and a restart finds both.
#[test]
fn a_lock_waited_out_in_one_shard_leaves_the_other_shards_write() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(sharded(dir.path(), 2, 1));
    assert_ne!(db.model().cube("Stock").unwrap().shard(), db.model().cube("Ledger").unwrap().shard());
    let mut tx = db.begin();
    tx.write_one("Ledger", ids(&db, "Ledger", &N1), CellValue::Number(9.0), false).unwrap();
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');\nCellPutN(2, 'Ledger', 'North', 'P1', 'Units');",
    );
    assert_eq!(status, Status::HasMinorErrors, "{log}");
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Ledger", &N1)), (1.0, 0.0));
    tx.commit().unwrap();
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Ledger", &N1)), (1.0, 9.0));
    let db = reopen_with(db, sharded(dir.path(), 2, 1));
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Ledger", &N1)), (1.0, 9.0));
}

// ----- checkpoints and copies of the folder under a run -----

/// A checkpoint is written while a run has cell writes, an increment and
/// a dimension change pending; the run then ends as `ending` says. What
/// the database holds after is what a restart finds (the checkpoint and
/// the log after it).
fn a_checkpoint_under_a_run(ending: &str, expected: Status) -> (Vec<String>, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    signals(&db);
    put(&db, "Stock", &S1, 5.0);
    put(&db, "Ledger", &N1, 1.0);
    let before = snapshot(&db);
    let code = format!(
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
CellPutN(0, 'Stock', 'South', 'P1', 'Units');
CellPutS('t', 'Stock', 'North', 'P1', 'Note');
CellIncrementN(2, 'Ledger', 'North', 'P1', 'Units');
DimensionElementInsertDirect('Depot', '', 'West', 'N');
CellPutN(4, 'Spare', 'West', 'P1', 'Units');
{MARK}
{}
{ending}",
        wait_go()
    );
    std::thread::scope(|s| {
        let a = s.spawn(|| run(&db, dir.path(), &prolog("p", &code)));
        marked(&db);
        let written = db.checkpoint();
        go(&db);
        let out = a.join().unwrap();
        written.unwrap();
        assert_eq!(out.status, expected, "{}", lines(&out));
    });
    let live = snapshot(&db);
    assert_eq!(snapshot(&reopen(db, dir.path())), live, "after a restart");
    (before, live)
}

/// A checkpoint written under a run that then rolls back holds nothing of
/// the run: the database is as before, live and after a restart.
#[test]
fn a_checkpoint_under_a_run_that_rolls_back() {
    let (before, after) = a_checkpoint_under_a_run("ProcessRollback;", Status::RollbackCalled);
    assert_eq!(after, before);
}

/// A checkpoint written under a run that then commits: everything the run
/// wrote before the checkpoint is found after a restart (from the log
/// behind the checkpoint).
#[test]
fn a_checkpoint_under_a_run_that_commits() {
    let (before, after) = a_checkpoint_under_a_run("", Status::CompletedSuccessfully);
    assert_ne!(after, before);
    for line in [
        "cell Stock [\"North\", \"P1\", \"Units\"] = Number(1.0)",
        "cell Ledger [\"North\", \"P1\", \"Units\"] = Number(3.0)",
        "cell Spare [\"West\", \"P1\", \"Units\"] = Number(4.0)",
        "cell Stock [\"North\", \"P1\", \"Note\"] = String(\"t\")",
    ] {
        assert!(after.iter().any(|l| l == line), "{line} is not in {after:#?}");
    }
    assert!(!after.iter().any(|l| l.starts_with("cell Stock [\"South\"")), "{after:#?}");
}

/// A checkpoint between a run's commit and its abort, with writes pending
/// when it is written: a copy of the folder taken right after the
/// checkpoint, and the database restarted after the run, both hold the
/// committed part and nothing else.
#[test]
fn a_checkpoint_between_a_commit_and_an_abort() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    signals(&db);
    let code = format!(
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
ProcessCommit;
CellPutN(2, 'Stock', 'South', 'P1', 'Units');
CellPutN(8, 'Stock', 'North', 'P1', 'Units');
{MARK}
{}
CellPutN(3, 'Stock', 'East', 'P1', 'Units');
ProcessError;",
        wait_go()
    );
    let check = |db: &Database| assert_eq!([N1, S1, E1].map(|at| num(db, "Stock", &at)), [1.0, 0.0, 0.0]);
    std::thread::scope(|s| {
        let a = s.spawn(|| run(&db, dir.path(), &prolog("p", &code)));
        marked(&db);
        let written = db.checkpoint();
        let copy = folder_copy(dir.path());
        go(&db);
        let out = a.join().unwrap();
        written.unwrap();
        assert_eq!(out.status, Status::Aborted, "{}", lines(&out));
        let other = Database::open(config(copy.path(), LOCK_WAIT)).unwrap();
        check(&other);
        other.shutdown().unwrap();
    });
    check(&db);
    check(&reopen(db, dir.path()));
}

/// The folder is copied while a run has everything pending (cells in two
/// cubes, an element, a cube of its own): the copy opens as the database
/// was before the run, as a server killed at that moment would. The run
/// then commits, and a restart of the database itself finds all of it.
#[test]
fn a_copy_of_the_folder_taken_under_a_run_holds_nothing_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    signals(&db);
    put(&db, "Stock", &S1, 5.0);
    let before = snapshot(&db);
    let code = format!(
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
CellPutS('t', 'Stock', 'North', 'P1', 'Note');
CellIncrementN(2, 'Ledger', 'North', 'P1', 'Units');
DimensionElementInsertDirect('Depot', '', 'West', 'N');
CubeCreate('Racks', 'Depot', 'Period');
CellPutN(3, 'Racks', 'West', 'P1');
{MARK}
{}",
        wait_go()
    );
    std::thread::scope(|s| {
        let a = s.spawn(|| run(&db, dir.path(), &prolog("p", &code)));
        marked(&db);
        let copy = folder_copy(dir.path());
        go(&db);
        let out = a.join().unwrap();
        assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
        let other = Database::open(config(copy.path(), LOCK_WAIT)).unwrap();
        assert_eq!(snapshot(&other), before);
        other.shutdown().unwrap();
    });
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Ledger", &N1), num(&db, "Racks", &["West", "P1"])), (1.0, 2.0, 3.0));
    let live = snapshot(&db);
    assert_eq!(snapshot(&reopen(db, dir.path())), live);
}

/// The folder is copied after a run's commit, with more writes pending
/// over the committed cells: the copy opens with exactly what readers of
/// the database saw at that moment.
#[test]
fn a_copy_of_the_folder_taken_after_a_commit_holds_what_was_committed() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    signals(&db);
    let code = format!(
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
CellIncrementN(2, 'Ledger', 'North', 'P1', 'Units');
DimensionElementInsertDirect('Depot', '', 'West', 'N');
CellPutN(4, 'Stock', 'West', 'P1', 'Units');
ProcessCommit;
CellPutN(10, 'Stock', 'North', 'P1', 'Units');
CellIncrementN(20, 'Ledger', 'North', 'P1', 'Units');
DimensionElementDeleteDirect('Depot', 'West');
CubeClearData('Stock');
{MARK}
{}",
        wait_go()
    );
    std::thread::scope(|s| {
        let a = s.spawn(|| run(&db, dir.path(), &prolog("p", &code)));
        marked(&db);
        let seen = snapshot(&db);
        let copy = folder_copy(dir.path());
        go(&db);
        let out = a.join().unwrap();
        assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
        let other = Database::open(config(copy.path(), LOCK_WAIT)).unwrap();
        assert_eq!(snapshot(&other), seen);
        assert_eq!((num(&other, "Stock", &N1), num(&other, "Ledger", &N1)), (1.0, 2.0));
        assert_eq!(num(&other, "Stock", &["West", "P1", "Units"]), 4.0);
        other.shutdown().unwrap();
    });
    assert_eq!((num(&db, "Stock", &TOTAL), num(&db, "Ledger", &N1)), (0.0, 22.0));
    assert!(!has_element(&db, "Depot", "West"));
}

/// A database let go of with a transaction open (cells, an element, a
/// cube) that is neither committed nor rolled back, and without a clean
/// close, as when the server dies: it opens again without any of it.
#[test]
fn a_database_let_go_with_a_transaction_open_opens_without_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    put(&db, "Stock", &N1, 1.0);
    let before = snapshot(&db);
    let mut tx = db.begin();
    tx.write_one("Stock", ids(&db, "Stock", &N1), CellValue::Number(2.0), false).unwrap();
    tx.write_one("Ledger", ids(&db, "Ledger", &S1), CellValue::Number(3.0), true).unwrap();
    tx.execute(vec![
        add("Depot", "West", ElementType::Numeric),
        Op::CreateCube { name: "Racks".into(), dimensions: vec!["Depot".into(), "Period".into()] },
    ])
    .unwrap();
    std::mem::forget(tx);
    drop(db);
    let db = Database::open(config(dir.path(), LOCK_WAIT)).unwrap();
    assert_eq!(snapshot(&db), before);
    put(&db, "Stock", &N1, 4.0);
    assert_eq!(num(&reopen(db, dir.path()), "Stock", &N1), 4.0);
}

// ----- large transactions -----

/// A run writes 120,000 cells, reads their total back and rolls back: no
/// cell is stored, no log has a record, the total is 0 again and the cube
/// takes the next write.
#[test]
fn a_load_of_120000_cells_rolled_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    grid(&db, "Yard", &[("Bin", "b", 400, "All Bins"), ("Slot", "s", 300, "All Slots")]);
    put(&db, "Yard", &["b7", "s7"], 7.0);
    let before = positions(&db);
    let (status, log) = go_run(
        &db,
        dir.path(),
        "i = 1;
WHILE(i <= 400);
  bin = 'b' | NumberToString(i);
  j = 1;
  WHILE(j <= 300);
    CellPutN(i * 1000 + j, 'Yard', bin, 's' | NumberToString(j));
    j = j + 1;
  END;
  i = i + 1;
END;
IF(CellGetN('Yard', 'All Bins', 'All Slots') <> 24078060000);
  ProcessError;
ENDIF;
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!(positions(&db), before);
    assert_eq!(stored(&db, "Yard"), (1, 0));
    assert_eq!(num(&db, "Yard", &["All Bins", "All Slots"]), 7.0);
    put(&db, "Yard", &["b1", "s1"], 2.0);
    let db = reopen(db, dir.path());
    assert_eq!((stored(&db, "Yard"), num(&db, "Yard", &["All Bins", "All Slots"])), ((2, 0), 9.0));
}

/// A run writes 105,000 cells and commits, then overwrites half of them,
/// empties the other half, increments some and clears nothing else, and
/// aborts: every cell holds what was committed, live and after a restart
/// from the log.
#[test]
fn a_large_load_committed_then_overwritten_and_rolled_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    grid(&db, "Yard", &[("Bin", "b", 350, "All Bins"), ("Slot", "s", 300, "All Slots")]);
    let (status, log) = go_run(
        &db,
        dir.path(),
        "pass = 1;
WHILE(pass <= 2);
  i = 1;
  WHILE(i <= 350);
    bin = 'b' | NumberToString(i);
    j = 1;
    WHILE(j <= 300);
      IF(pass = 1);
        CellPutN(j, 'Yard', bin, 's' | NumberToString(j));
      ELSEIF(i <= 175);
        CellPutN(-1, 'Yard', bin, 's' | NumberToString(j));
      ELSEIF(j <= 150);
        CellPutN(0, 'Yard', bin, 's' | NumberToString(j));
      ELSE;
        CellIncrementN(1000, 'Yard', bin, 's' | NumberToString(j));
      ENDIF;
      j = j + 1;
    END;
    i = i + 1;
  END;
  IF(pass = 1);
    ProcessCommit;
  ENDIF;
  pass = pass + 1;
END;
ProcessError;",
    );
    assert_eq!(status, Status::Aborted, "{log}");
    // (350 bins, each holding 1 + 2 + ... + 300.)
    let whole = 350.0 * 45150.0;
    let check = |db: &Database| {
        assert_eq!(stored(db, "Yard"), (105_000, 0));
        assert_eq!(num(db, "Yard", &["All Bins", "All Slots"]), whole);
        assert_eq!(num(db, "Yard", &["b1", "s300"]), 300.0);
        assert_eq!(num(db, "Yard", &["b350", "s1"]), 1.0);
        assert_eq!(num(db, "Yard", &["b350", "All Slots"]), 45150.0);
    };
    check(&db);
    check(&reopen(db, dir.path()));
}

// ----- what is written -----

/// A rollback puts back what the run overwrote, emptied, zeroed out
/// through a view and cleared: numbers, texts and whole cubes are as
/// before, with as many cells stored.
#[test]
fn a_rollback_puts_back_what_was_overwritten_emptied_and_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    put(&db, "Stock", &N1, 5.0);
    put(&db, "Stock", &S1, 6.0);
    put(&db, "Stock", &NOTE, "old");
    put(&db, "Stock", &["South", "P1", "Note"], "south");
    put(&db, "Ledger", &N1, 7.0);
    put(&db, "Ledger", &NOTE, "ledger");
    let before = (snapshot(&db), stored(&db, "Stock"), stored(&db, "Ledger"), positions(&db));
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellPutN(50, 'Stock', 'North', 'P1', 'Units');
CellPutN(0, 'Stock', 'South', 'P1', 'Units');
CellPutS('new', 'Stock', 'North', 'P1', 'Note');
CellPutS('', 'Stock', 'South', 'P1', 'Note');
CubeClearData('Ledger');
IF(CellGetN('Ledger', 'North', 'P1', 'Units') <> 0);
  ProcessError;
ENDIF;
ViewCreate('Stock', 'zAll', 1);
ViewZeroOut('Stock', 'zAll');
IF(CellGetN('Stock', 'All Depots', 'P1', 'Units') <> 0);
  ProcessError;
ENDIF;
CellIncrementN(3, 'Stock', 'East', 'P1', 'Units');
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!((snapshot(&db), stored(&db, "Stock"), stored(&db, "Ledger"), positions(&db)), before);
    let db = reopen(db, dir.path());
    assert_eq!(snapshot(&db), before.0);
}

/// Writes of 0 and of an empty text, to cells that hold something and to
/// cells that hold nothing, an increment by 0 and increments that add up
/// to 0: every cell reads empty, none is stored, and a restart from the
/// log agrees.
#[test]
fn zeros_and_empty_texts_written_leave_no_cell() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    put(&db, "Stock", &N1, 5.0);
    put(&db, "Stock", &NOTE, "old");
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellPutN(0, 'Stock', 'North', 'P1', 'Units');
CellPutN(0, 'Stock', 'South', 'P1', 'Units');
CellPutS('', 'Stock', 'North', 'P1', 'Note');
CellPutS('', 'Stock', 'South', 'P1', 'Note');
CellIncrementN(0, 'Stock', 'East', 'P1', 'Units');
CellPutN(4, 'Stock', 'North', 'P2', 'Units');
CellPutN(0, 'Stock', 'North', 'P2', 'Units');
CellIncrementN(4, 'Ledger', 'North', 'P2', 'Units');
CellIncrementN(-4, 'Ledger', 'North', 'P2', 'Units');",
    );
    assert_eq!(status, Status::CompletedSuccessfully, "{log}");
    let check = |db: &Database| {
        let cells: Vec<String> = snapshot(db).into_iter().filter(|l| l.starts_with("cell ")).collect();
        assert_eq!(cells, Vec::<String>::new());
        assert_eq!((stored(db, "Stock"), stored(db, "Ledger")), ((0, 0), (0, 0)));
    };
    check(&db);
    check(&reopen(db, dir.path()));
}

/// The value a cell holds written to it again: a rollback leaves the
/// value (not what was there before the first write, nor nothing), and a
/// run that writes it many times, another value in between, leaves one
/// cell of that value.
#[test]
fn the_same_value_written_again() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    put(&db, "Stock", &N1, 5.0);
    put(&db, "Stock", &NOTE, "same");
    let before = snapshot(&db);
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellPutN(5, 'Stock', 'North', 'P1', 'Units');
CellPutS('same', 'Stock', 'North', 'P1', 'Note');
CellIncrementN(0, 'Stock', 'North', 'P1', 'Units');
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!(snapshot(&db), before);
    let (status, log) = go_run(
        &db,
        dir.path(),
        "i = 1;
WHILE(i <= 500);
  CellPutN(5, 'Stock', 'North', 'P1', 'Units');
  CellPutS('same', 'Stock', 'North', 'P1', 'Note');
  i = i + 1;
END;
CellPutN(6, 'Stock', 'North', 'P1', 'Units');
ProcessCommit;
CellPutN(5, 'Stock', 'North', 'P1', 'Units');",
    );
    assert_eq!(status, Status::CompletedSuccessfully, "{log}");
    assert_eq!((snapshot(&db), stored(&db, "Stock")), (before.clone(), (1, 1)));
    assert_eq!(snapshot(&reopen(db, dir.path())), before);
}

/// Text written to a cell of numbers and a number to a cell of text are
/// minor errors that change nothing: the cells keep what they held, the
/// run's other writes are committed, and after a commit the same mistakes
/// do not disturb the rollback of what follows.
#[test]
fn text_over_numbers_and_numbers_over_text_change_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    put(&db, "Stock", &N1, 5.0);
    put(&db, "Stock", &NOTE, "old");
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellPutS('five', 'Stock', 'North', 'P1', 'Units');
CellPutN(1, 'Stock', 'North', 'P1', 'Note');
CellIncrementN(1, 'Stock', 'North', 'P1', 'Note');
CellPutN(6, 'Stock', 'South', 'P1', 'Units');
ProcessCommit;
CellPutS('', 'Stock', 'North', 'P1', 'Units');
CellPutN(0, 'Stock', 'North', 'P1', 'Note');
CellPutN(7, 'Stock', 'East', 'P1', 'Units');
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!(log.lines().count(), 6, "{log}");
    assert_eq!([N1, S1, E1].map(|at| num(&db, "Stock", &at)), [5.0, 6.0, 0.0]);
    assert_eq!(text(&db, "Stock", &NOTE), "old");
    assert_eq!(stored(&db, "Stock"), (2, 1));
}

/// Numbers written and added to a total are refused (minor errors) and
/// the run's writes of leaves are committed; a text at a total is a cell
/// like any other: written, kept through a later rollback and found after
/// a restart.
#[test]
fn writes_to_totals() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellPutN(1, 'Stock', 'North', 'P1', 'Units');
CellPutN(9, 'Stock', 'All Depots', 'P1', 'Units');
CellIncrementN(9, 'Stock', 'All Depots', 'P1', 'Units');
CellPutS('of all', 'Stock', 'All Depots', 'P1', 'Note');
CellPutN(2, 'Stock', 'South', 'P1', 'Units');",
    );
    assert_eq!(status, Status::HasMinorErrors, "{log}");
    assert_eq!(log.matches("consolidated").count(), 2, "{log}");
    assert_eq!([N1, S1, TOTAL].map(|at| num(&db, "Stock", &at)), [1.0, 2.0, 3.0]);
    assert_eq!(text(&db, "Stock", &["All Depots", "P1", "Note"]), "of all");
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CellPutS('changed', 'Stock', 'All Depots', 'P1', 'Note');\nCellPutN(5, 'Stock', 'East', 'P1', 'Units');\nProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    let db = reopen(db, dir.path());
    assert_eq!(text(&db, "Stock", &["All Depots", "P1", "Note"]), "of all");
    assert_eq!(num(&db, "Stock", &TOTAL), 3.0);
}

/// A cell a rule gives takes no write and no increment (minor errors);
/// it follows what the run writes to the cells the rule reads, while the
/// run goes and not after its rollback; a run that commits leaves it
/// following the committed cells.
#[test]
fn a_cell_a_rule_gives_follows_the_runs_writes_and_its_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    db.execute(vec![Op::SetRules {
        cube: "Stock".into(),
        rules: Some("['P3', 'Units'] = N: ['P1', 'Units'] * 2;".into()),
    }])
    .unwrap();
    let p3 = ["North", "P3", "Units"];
    let code = |ending: &str| {
        format!(
            "CellPutN(4, 'Stock', 'North', 'P1', 'Units');
IF(CellGetN('Stock', 'North', 'P3', 'Units') <> 8);
  ProcessError;
ENDIF;
CellPutN(1, 'Stock', 'North', 'P3', 'Units');
CellIncrementN(1, 'Stock', 'North', 'P3', 'Units');
IF(CellGetN('Stock', 'All Depots', 'P3', 'Units') <> 8);
  ProcessError;
ENDIF;
{ending}"
        )
    };
    let (status, log) = go_run(&db, dir.path(), &code("ProcessRollback;"));
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!(log.matches("Rule applies").count(), 2, "{log}");
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &p3)), (0.0, 0.0));
    let (status, log) = go_run(&db, dir.path(), &code(""));
    assert_eq!(status, Status::HasMinorErrors, "{log}");
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &p3)), (4.0, 8.0));
    assert_eq!(stored(&db, "Stock"), (1, 0));
    let db = reopen(db, dir.path());
    assert_eq!(num(&db, "Stock", &["All Depots", "P3", "Units"]), 8.0);
}

/// Rules a run appends go with its rollback (a stored value the rule hid
/// is read again); rules a run destroys after they were committed are
/// back when it rolls back, live and after a restart.
#[test]
fn rules_a_run_adds_or_destroys_follow_its_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let p3 = ["North", "P3", "Units"];
    put(&db, "Stock", &p3, 7.0);
    let append = "CubeRuleAppend('Stock', '[''P3'', ''Units''] = N: 100;', 0);
IF(CellGetN('Stock', 'North', 'P3', 'Units') <> 100);
  ProcessError;
ENDIF;";
    let (status, log) = go_run(&db, dir.path(), &format!("{append}\nProcessRollback;"));
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!(num(&db, "Stock", &p3), 7.0);
    assert!(db.model().cube_rules(db.model().cube("Stock").unwrap()).is_none());
    let (status, log) = go_run(&db, dir.path(), append);
    assert_eq!(status, Status::CompletedSuccessfully, "{log}");
    let (status, log) = go_run(
        &db,
        dir.path(),
        "CubeRuleDestroy('Stock');
IF(CellGetN('Stock', 'North', 'P3', 'Units') <> 7);
  ProcessError;
ENDIF;
CellPutN(8, 'Stock', 'North', 'P3', 'Units');
ProcessRollback;",
    );
    assert_eq!(status, Status::RollbackCalled, "{log}");
    assert_eq!(num(&db, "Stock", &p3), 100.0);
    let db = reopen(db, dir.path());
    assert_eq!(num(&db, "Stock", &p3), 100.0);
    db.execute(vec![Op::SetRules { cube: "Stock".into(), rules: None }]).unwrap();
    assert_eq!(num(&db, "Stock", &p3), 7.0);
}

/// Writes, increments and clears of one cell in one run land in the order
/// written, across a commit: the run reads the right value at every step,
/// and a restart from the log (which replays the run's records) ends with
/// the same cells.
#[test]
fn puts_increments_and_clears_of_one_cell_land_in_the_order_written() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    put(&db, "Stock", &N1, 10.0);
    let step = |what: &str, expected: f64| {
        format!("{what}\nIF(CellGetN('Stock', 'North', 'P1', 'Units') <> {expected});\n  ProcessError;\nENDIF;\n")
    };
    let code = [
        step("CellIncrementN(1, 'Stock', 'North', 'P1', 'Units');", 11.0),
        step("CellPutN(5, 'Stock', 'North', 'P1', 'Units');", 5.0),
        step("CellIncrementN(2, 'Stock', 'North', 'P1', 'Units');", 7.0),
        step("CellPutN(0, 'Stock', 'North', 'P1', 'Units');", 0.0),
        step("CellIncrementN(3, 'Stock', 'North', 'P1', 'Units');", 3.0),
        step("ProcessCommit;", 3.0),
        step("CellIncrementN(4, 'Stock', 'North', 'P1', 'Units');", 7.0),
        step("CellIncrementN(2, 'Stock', 'South', 'P1', 'Units');", 7.0),
        step("CubeClearData('Stock');", 0.0),
        step("CellIncrementN(1, 'Stock', 'North', 'P1', 'Units');", 1.0),
        step("CellIncrementN(2, 'Stock', 'South', 'P1', 'Units');", 1.0),
    ]
    .concat();
    let (status, log) = go_run(&db, dir.path(), &code);
    assert_eq!(status, Status::CompletedSuccessfully, "{log}");
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &S1)), (1.0, 2.0));
    let db = reopen(db, dir.path());
    assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &S1)), (1.0, 2.0));
}

/// Increments made before a cube is cleared in the same run are cleared
/// with it, whether the run only incremented before or also wrote: only
/// what was added after the clear is in the cube, live and after a
/// restart from the log.
#[test]
fn increments_before_a_clear_are_cleared_with_the_cube() {
    for first in ["", "CellPutN(50, 'Stock', 'East', 'P1', 'Units');"] {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        put(&db, "Stock", &N1, 10.0);
        let code = format!(
            "{first}
CellIncrementN(4, 'Stock', 'North', 'P1', 'Units');
CellIncrementN(6, 'Stock', 'South', 'P1', 'Units');
CubeClearData('Stock');
CellIncrementN(1, 'Stock', 'North', 'P1', 'Units');
IF(CellGetN('Stock', 'All Depots', 'P1', 'Units') <> 1);
  ProcessError;
ENDIF;"
        );
        let (status, log) = go_run(&db, dir.path(), &code);
        assert_eq!(status, Status::CompletedSuccessfully, "{first:?}: {log}");
        assert_eq!([N1, S1, E1].map(|at| num(&db, "Stock", &at)), [1.0, 0.0, 0.0], "{first:?}");
        let db = reopen(db, dir.path());
        assert_eq!([N1, S1, E1].map(|at| num(&db, "Stock", &at)), [1.0, 0.0, 0.0], "restarted, {first:?}");
    }
}

/// Increments committed by runs (some in the middle of a run) are added
/// once when the log is replayed, however often the database is opened,
/// and go on from a checkpoint the same.
#[test]
fn increments_replayed_from_the_log_are_added_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path());
    let code = "CellIncrementN(1.5, 'Stock', 'North', 'P1', 'Units');
CellIncrementN(1, 'Stock', 'South', 'P1', 'Units');
ProcessCommit;
CellIncrementN(2, 'Stock', 'North', 'P1', 'Units');";
    for _ in 0..3 {
        assert_eq!(go_run(&db, dir.path(), code).0, Status::CompletedSuccessfully);
    }
    for _ in 0..3 {
        db = reopen(db, dir.path());
        assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &S1)), (10.5, 3.0));
    }
    db.checkpoint().unwrap();
    assert_eq!(go_run(&db, dir.path(), code).0, Status::CompletedSuccessfully);
    for _ in 0..2 {
        db = reopen(db, dir.path());
        assert_eq!((num(&db, "Stock", &N1), num(&db, "Stock", &S1)), (14.0, 4.0));
    }
}

// ----- data sources -----

/// A source without records (an empty file, a file of a header line only,
/// a view of an empty cube): the Prolog and the Epilog run, the Data pass
/// and its commit do not, and the Epilog's rollback takes the Prolog's
/// write.
#[test]
fn a_source_without_records() {
    for (source, ending, expected) in [
        ("empty", "ProcessRollback;", Status::RollbackCalled),
        ("header", "ProcessRollback;", Status::RollbackCalled),
        ("view", "ProcessRollback;", Status::RollbackCalled),
        ("empty", "", Status::CompletedSuccessfully),
        ("view", "", Status::CompletedSuccessfully),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        std::fs::write(dir.path().join("empty.csv"), "").unwrap();
        std::fs::write(dir.path().join("header.csv"), "Depot,Units\n").unwrap();
        let mut p = prolog("p", "CellPutN(1, 'Stock', 'North', 'P1', 'Units');\nViewCreate('Spare', 'zNone', 1);");
        match source {
            "view" => from_view(&mut p, "Spare", "zNone"),
            "header" => from_file(&mut p, "header.csv", 1.0),
            _ => from_file(&mut p, "empty.csv", 0.0),
        }
        p.metadata = "DimensionElementInsert('Depot', '', 'West', 'N');".into();
        p.data = "CellPutN(9, 'Stock', 'South', 'P1', 'Units');\nProcessCommit;".into();
        p.epilog = format!(
            "IF(CellGetN('Stock', 'North', 'P1', 'Units') <> 1);
  ProcessError;
ENDIF;
CellPutN(2, 'Stock', 'East', 'P1', 'Units');
{ending}"
        );
        let out = run(&db, dir.path(), &p);
        assert_eq!(out.status, expected, "{source}: {}", lines(&out));
        let kept = ending.is_empty();
        let expected = if kept { [1.0, 0.0, 2.0] } else { [0.0, 0.0, 0.0] };
        assert_eq!([N1, S1, E1].map(|at| num(&db, "Stock", &at)), expected, "{source} {ending:?}");
        assert!(!has_element(&db, "Depot", "West"), "{source}");
    }
}

/// A view over the cube the run writes, with a commit at every record:
/// the records are the cells as they were when the source was opened. The
/// cells the run adds to the view's area, and the source cells it
/// overwrites, are not read again, and the run ends after two records.
#[test]
fn a_view_source_is_read_as_it_was_through_a_commit_at_every_record() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    put(&db, "Stock", &N1, 1.0);
    put(&db, "Stock", &S1, 2.0);
    let mut p = prolog("p", "ViewCreate('Stock', 'zSource', 1);\nn = 0;");
    from_view(&mut p, "Stock", "zSource");
    p.data = "n = n + 1;
IF(n > 50);
  ProcessQuit;
ENDIF;
CellPutN(vValue + 10, 'Stock', vDepot, 'P2', 'Units');
CellPutN(5, 'Stock', 'East', vPeriod, 'Units');
CellPutN(vValue + 100, 'Stock', vDepot, vPeriod, 'Units');
ProcessCommit;"
        .into();
    p.epilog = "CellPutN(n, 'Ledger', 'North', 'P1', 'Units');".into();
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    assert_eq!(num(&db, "Ledger", &N1), 2.0, "records read");
    assert_eq!([N1, S1, E1].map(|at| num(&db, "Stock", &at)), [101.0, 102.0, 5.0]);
    assert_eq!(["North", "South", "East"].map(|d| num(&db, "Stock", &[d, "P2", "Units"])), [11.0, 12.0, 0.0]);
}

/// A view over a cube the Prolog has written and not committed: the
/// source shows the run's own cells (the one it wrote, not the one it
/// emptied), and a rollback in the Epilog leaves nothing of the copy.
#[test]
fn a_view_source_shows_what_the_prolog_wrote() {
    for (ending, expected) in [("", Status::CompletedSuccessfully), ("ProcessRollback;", Status::RollbackCalled)] {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        put(&db, "Stock", &N1, 1.0);
        let mut p = prolog(
            "p",
            "CellPutN(2, 'Stock', 'South', 'P1', 'Units');
CellPutN(0, 'Stock', 'North', 'P1', 'Units');
ViewCreate('Stock', 'zSource', 1);
n = 0;",
        );
        from_view(&mut p, "Stock", "zSource");
        p.data = "n = n + 1;\nCellPutN(vValue * 10, 'Ledger', vDepot, vPeriod, vMeasure);".into();
        p.epilog = format!("CellPutN(n, 'Ledger', 'East', 'P3', 'Units');\n{ending}");
        let out = run(&db, dir.path(), &p);
        assert_eq!(out.status, expected, "{}", lines(&out));
        let found = [num(&db, "Ledger", &N1), num(&db, "Ledger", &S1), num(&db, "Ledger", &["East", "P3", "Units"])];
        assert_eq!(found, if ending.is_empty() { [0.0, 20.0, 1.0] } else { [0.0, 0.0, 0.0] }, "{ending:?}");
        assert_eq!(num(&db, "Stock", &N1), if ending.is_empty() { 0.0 } else { 1.0 });
    }
}

/// The elements of a dimension (all of them, a subset that lists them, a
/// subset that is an expression) as the source of a run that inserts an
/// element at every record, and into the subset too: the records are the
/// elements there were when the source was opened, so the run ends.
#[test]
fn a_subset_source_does_not_grow_with_the_elements_its_records_insert() {
    for (subset_name, records) in [("", 4.0), ("Listed", 3.0), ("Every", 4.0)] {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let make = |name: &str, expression: Option<&str>, elements: &[&str]| Op::CreateSubset {
            dimension: "Depot".into(),
            hierarchy: String::new(),
            name: name.into(),
            expression: expression.map(str::to_string),
            elements: elements.iter().map(|e| e.to_string()).collect(),
        };
        db.execute(vec![
            make("Listed", None, &["North", "South", "East"]),
            make("Every", Some("{TM1SUBSETALL([Depot])}"), &[]),
        ])
        .unwrap();
        let mut p = prolog("p", "n = 0;");
        p.data_source = DataSource {
            kind: "TM1DimensionSubset".into(),
            properties: vec![
                ("dataSourceNameForServer".into(), SourceValue::Text("Depot".into())),
                ("subset".into(), SourceValue::Text(subset_name.into())),
            ],
        };
        p.variables = vec![var("vName", VarKind::String, 1)];
        p.data = "n = n + 1;
IF(n > 50);
  ProcessQuit;
ENDIF;
DimensionElementInsertDirect('Depot', '', vName | ' Annex', 'N');
SubsetElementInsert('Depot', 'Listed', vName | ' Annex', 1);
ProcessCommit;"
            .into();
        p.epilog = "CellPutN(n, 'Ledger', 'North', 'P1', 'Units');".into();
        let out = run(&db, dir.path(), &p);
        assert_eq!(out.status, Status::CompletedSuccessfully, "{subset_name:?}: {}", lines(&out));
        assert_eq!(num(&db, "Ledger", &N1), records, "records read from {subset_name:?}");
        assert!(has_element(&db, "Depot", "North Annex"));
    }
}
