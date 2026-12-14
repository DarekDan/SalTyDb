//! The process functions that are here only (docs/processes.md,
//! "Extensions") used together with each other and with the rest of the
//! language, the ways that could hang a server or leave data half done:
//! locks held across processes started side by side, commits in the middle
//! of runs that hold locks, temporary objects, sandboxes and data sources,
//! slice copies under other writers and across a restart.

use std::sync::Arc;
use std::time::{Duration, Instant};

use saltydb_core::config::SyncMode;
use saltydb_core::{CellValue, Database, DatabaseConfig, ElementSpec, ElementType, Op};
use saltydb_ti::{self as ti, DataSource, ParamValue, Process, SourceValue, Status, VarKind, Variable};

/// How long a writer waits for a lock in these tests. Long: a test that
/// ends well before it shows that nothing waited a lock out.
const LOCK_WAIT: u64 = 40;
/// A test that takes this long waited for a lock that was never coming.
const NO_WAIT: Duration = Duration::from_secs(15);

/// Processes started beside a run are bounded for the whole server (one
/// thread each): the test that fills the bound runs alone, the tests that
/// start such processes beside each other (one of them was refused, now and
/// then, while that test held every place).
static ROOM: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn room_shared() -> std::sync::RwLockReadGuard<'static, ()> {
    ROOM.read().unwrap_or_else(|e| e.into_inner())
}

fn room_alone() -> std::sync::RwLockWriteGuard<'static, ()> {
    ROOM.write().unwrap_or_else(|e| e.into_inner())
}

fn config(dir: &std::path::Path, lock_wait: u64) -> DatabaseConfig {
    let mut c = DatabaseConfig::in_dir("H", dir);
    c.storage.sync_mode = SyncMode::Never;
    c.engine.lock_wait_seconds = lock_wait;
    c
}

fn add(d: &str, n: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: d.into(), hierarchy: String::new(), name: n.into(), element_type: t }
}

/// A cube `Plan` over stations, years, versions and measures (a number
/// and a text), and `Spare` over the same dimensions.
fn open(dir: &std::path::Path, lock_wait: u64) -> Arc<Database> {
    let db = Database::open(config(dir, lock_wait)).unwrap();
    let mut ops = Vec::new();
    for (d, elements) in [
        ("Station", vec!["North", "South", "East"]),
        ("Year", vec!["Y1", "Y2", "Y3"]),
        ("Version", vec!["Actual", "Budget"]),
    ] {
        ops.push(Op::CreateDimension { name: d.into() });
        for e in elements {
            ops.push(add(d, e, ElementType::Numeric));
        }
    }
    ops.push(add("Station", "All Stations", ElementType::Consolidated));
    for s in ["North", "South", "East"] {
        ops.push(Op::AddEdge {
            dimension: "Station".into(),
            hierarchy: String::new(),
            parent: "All Stations".into(),
            child: s.into(),
            weight: 1.0,
        });
    }
    ops.push(Op::CreateDimension { name: "Measure".into() });
    ops.push(add("Measure", "Load", ElementType::Numeric));
    ops.push(add("Measure", "Note", ElementType::String));
    for cube in ["Plan", "Spare"] {
        ops.push(Op::CreateCube {
            name: cube.into(),
            dimensions: vec!["Station".into(), "Year".into(), "Version".into(), "Measure".into()],
        });
    }
    db.execute(ops).unwrap();
    db
}

fn db(dir: &std::path::Path) -> Arc<Database> {
    open(dir, LOCK_WAIT)
}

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
        allow_commands: false,
        commands_inherit_environment: true,
        files_anywhere: false,
        refuse: None,
    }
}

fn prolog(name: &str, code: &str) -> Process {
    let mut p = Process::new(name);
    p.prolog = code.into();
    p
}

fn run(db: &Database, dir: &std::path::Path, p: &Process) -> ti::Outcome {
    ti::execute_definition(db, p, &[], &env(dir)).unwrap()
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

fn cell_of(db: &Database, cube: &str, at: [&str; 4]) -> CellValue {
    db.read_cell(cube, &at.map(ElementSpec::new)).unwrap()
}

fn number(db: &Database, at: [&str; 4]) -> f64 {
    match cell_of(db, "Plan", at) {
        CellValue::Number(x) => x,
        CellValue::String(s) => panic!("text {s:?} at {at:?}"),
    }
}

fn note(db: &Database) -> String {
    match cell_of(db, "Plan", ["North", "Y1", "Actual", "Note"]) {
        CellValue::String(s) => s,
        CellValue::Number(x) => panic!("number {x}"),
    }
}

/// Writes the text `r` where `note` reads it.
const PUT_NOTE: &str = "CellPutS(r, 'Plan', 'North', 'Y1', 'Actual', 'Note');";

/// Waits until `done` holds (processes started beside a run end by
/// themselves).
fn eventually(what: &str, done: impl Fn() -> bool) {
    let until = Instant::now() + NO_WAIT;
    while !done() {
        assert!(Instant::now() < until, "{what}: not within {NO_WAIT:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

const NORTH: [&str; 4] = ["North", "Y1", "Budget", "Load"];
const SOUTH: [&str; 4] = ["South", "Y1", "Budget", "Load"];
const EAST: [&str; 4] = ["East", "Y1", "Budget", "Load"];

// ----- locks and processes started side by side -----

/// A run that holds a name with `Synchronized` and waits for a process
/// that asks for the same name would never end: the wait is refused at
/// once (not after the lock wait), the run is rolled back, and the process
/// it started then takes the name and ends.
#[test]
fn waiting_for_a_process_that_wants_the_name_the_run_holds_aborts() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    store(&db, "child", "Synchronized('turn');\nCellPutN(2, 'Plan', 'South', 'Y1', 'Budget', 'Load');", &[]);
    let code = "Synchronized('turn');
CellPutN(1, 'Spare', 'North', 'Y1', 'Budget', 'Load');
tokens = ArrayCreateN();
ArrayPushN(tokens, AsyncExecuteProcess('child'));
done = JoinAsyncExecuteProcess(tokens);
CellPutN(3, 'Spare', 'East', 'Y1', 'Budget', 'Load');";
    let started = Instant::now();
    let out = run(&db, dir.path(), &prolog("parent", code));
    assert!(started.elapsed() < NO_WAIT, "the wait was not refused at once: {:?}", started.elapsed());
    assert_eq!(out.status, Status::Aborted, "{}", lines(&out));
    assert!(lines(&out).contains("would never end"), "{}", lines(&out));
    // (Rolled back, all of it.)
    assert_eq!(cell_of(&db, "Spare", NORTH), CellValue::Number(0.0));
    assert_eq!(cell_of(&db, "Spare", EAST), CellValue::Number(0.0));
    eventually("the process started takes the name", || number(&db, SOUTH) == 2.0);
}

/// The same with a time to wait at most, and with the name still held
/// after a `ProcessCommit` (a name is held to the end of the run).
#[test]
fn a_name_held_across_a_commit_still_refuses_the_wait() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    store(&db, "child", "Synchronized('turn');\nCellPutN(2, 'Plan', 'South', 'Y1', 'Budget', 'Load');", &[]);
    let code = "Synchronized('turn');
CellPutN(1, 'Spare', 'North', 'Y1', 'Budget', 'Load');
ProcessCommit;
tokens = ArrayCreateN();
ArrayPushN(tokens, AsyncExecuteProcess('child'));
done = JoinAsyncExecuteProcess(tokens, 30);";
    let started = Instant::now();
    let out = run(&db, dir.path(), &prolog("parent", code));
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_eq!(out.status, Status::Aborted, "{}", lines(&out));
    // (What was committed before stays.)
    assert_eq!(cell_of(&db, "Spare", NORTH), CellValue::Number(1.0));
    eventually("the process started takes the name", || number(&db, SOUTH) == 2.0);
}

/// A run that has written a cube and waits for a process that writes the
/// same cube: refused at once as well. After a `ProcessCommit` the cube is
/// free, and the same run goes through.
#[test]
fn waiting_for_a_process_that_writes_the_cube_the_run_wrote() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    store(&db, "child", "CellPutN(2, 'Plan', 'South', 'Y1', 'Budget', 'Load');", &[]);
    let code = |commit: &str| {
        format!(
            "CellPutN(1, 'Plan', 'North', 'Y1', 'Budget', 'Load');
{commit}
tokens = ArrayCreateN();
ArrayPushN(tokens, AsyncExecuteProcess('child'));
done = JoinAsyncExecuteProcess(tokens);
CellPutN(done * 10 + AsyncExecuteProcessResult(ArrayGetN(tokens, 1)), 'Plan', 'East', 'Y1', 'Budget', 'Load');"
        )
    };
    let started = Instant::now();
    let out = run(&db, dir.path(), &prolog("parent", &code("")));
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_eq!(out.status, Status::Aborted, "{}", lines(&out));
    assert_eq!(number(&db, NORTH), 0.0);
    eventually("the process started writes", || number(&db, SOUTH) == 2.0);

    let out = run(&db, dir.path(), &prolog("parent", &code("ProcessCommit;")));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    assert_eq!((number(&db, NORTH), number(&db, SOUTH), number(&db, EAST)), (1.0, 2.0, 10.0));
}

/// A run that wrote one cube waits for processes writing another: nothing
/// is in anybody's way.
#[test]
fn processes_writing_other_cubes_are_waited_for_with_writes_pending() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    store(
        &db,
        "child",
        "CellPutN(pLoad, 'Spare', pStation, 'Y1', 'Budget', 'Load');",
        &[("pStation", ParamValue::Text(String::new())), ("pLoad", ParamValue::Number(0.0))],
    );
    let code = "CellPutN(1, 'Plan', 'North', 'Y1', 'Budget', 'Load');
tokens = ArrayCreateN();
ArrayPushN(tokens, AsyncExecuteProcess('child', 'pStation', 'North', 'pLoad', 5));
ArrayPushN(tokens, AsyncExecuteProcess('child', 'pStation', 'South', 'pLoad', 6));
IF(JoinAsyncExecuteProcess(tokens) <> 1); ProcessError; ENDIF;
CellPutN(CellGetN('Spare', 'All Stations', 'Y1', 'Budget', 'Load'), 'Plan', 'East', 'Y1', 'Budget', 'Load');";
    let out = run(&db, dir.path(), &prolog("parent", code));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    assert_eq!(number(&db, EAST), 11.0);
}

/// Processes started side by side that take the same name take turns: a
/// read, a pause and a write under the name lose no update.
#[test]
fn processes_side_by_side_take_turns_under_a_name() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    store(
        &db,
        "count",
        "Synchronized('counter');
v = CellGetN('Plan', 'North', 'Y1', 'Budget', 'Load');
Sleep(40);
CellPutN(v + 1, 'Plan', 'North', 'Y1', 'Budget', 'Load');",
        &[],
    );
    let code = "tokens = ArrayCreateN();
i = 1;
WHILE(i <= 6);
  ArrayPushN(tokens, AsyncExecuteProcess('count'));
  i = i + 1;
END;
done = JoinAsyncExecuteProcess(tokens);
r = NumberToString(done);
i = 1;
WHILE(i <= 6);
  r = r | NumberToString(AsyncExecuteProcessResult(ArrayGetN(tokens, i)));
  i = i + 1;
END;
CellPutS(r, 'Spare', 'North', 'Y1', 'Actual', 'Note');";
    let out = run(&db, dir.path(), &prolog("parent", code));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    assert_eq!(cell_of(&db, "Spare", ["North", "Y1", "Actual", "Note"]), CellValue::String("1000000".into()));
    assert_eq!(number(&db, NORTH), 6.0);
}

/// Two processes that take two names in opposite order: one of them gives
/// up at once (a deadlock among them is found as among any transactions),
/// both end, and the run waiting for them is not held up.
#[test]
fn processes_that_deadlock_each_other_both_end() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let child = "Synchronized(pFirst);
Sleep(300);
Synchronized(pSecond);
CellIncrementN(1, 'Plan', 'North', 'Y1', 'Budget', 'Load');";
    store(
        &db,
        "two",
        child,
        &[("pFirst", ParamValue::Text(String::new())), ("pSecond", ParamValue::Text(String::new()))],
    );
    let code = format!(
        "tokens = ArrayCreateN();
ArrayPushN(tokens, AsyncExecuteProcess('two', 'pFirst', 'one', 'pSecond', 'other'));
ArrayPushN(tokens, AsyncExecuteProcess('two', 'pFirst', 'other', 'pSecond', 'one'));
done = JoinAsyncExecuteProcess(tokens);
r = NumberToString(done) | ',' | NumberToString(AsyncExecuteProcessResult(ArrayGetN(tokens, 1)) + AsyncExecuteProcessResult(ArrayGetN(tokens, 2)));
{PUT_NOTE}"
    );
    let started = Instant::now();
    let out = run(&db, dir.path(), &prolog("parent", &code));
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    // (One ended well, the other with the minor error of the lock it gave up on.)
    assert_eq!(note(&db), "1,7");
    assert_eq!(number(&db, NORTH), 2.0);
}

/// A process that starts itself, each waiting for the next: the number
/// running at once is bounded, the one past the bound gets a minor error,
/// and every one of them ends.
#[test]
fn a_process_starting_itself_without_end_is_bounded() {
    let _room = room_alone();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    store(
        &db,
        "again",
        "CellIncrementN(1, 'Plan', 'North', 'Y1', 'Budget', 'Load');
tokens = ArrayCreateN();
ArrayPushN(tokens, AsyncExecuteProcess('again'));
done = JoinAsyncExecuteProcess(tokens);",
        &[],
    );
    let started = Instant::now();
    let out = run(&db, dir.path(), &prolog("parent", "ExecuteProcess('again');"));
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_ne!(out.status, Status::Aborted, "{}", lines(&out));
    let most = (std::thread::available_parallelism().map_or(1, |n| n.get()) * 4).max(16) as f64;
    eventually("every one of them ends", || {
        let n = number(&db, NORTH);
        n >= 2.0 && n <= most + 2.0
    });
    // A later run finds room again.
    store(&db, "one", "CellPutN(1, 'Plan', 'East', 'Y1', 'Budget', 'Load');", &[]);
    let code = "tokens = ArrayCreateN();
ArrayPushN(tokens, AsyncExecuteProcess('one'));
IF(JoinAsyncExecuteProcess(tokens, 10) <> 1); ProcessError; ENDIF;";
    eventually("room for another", || run(&db, dir.path(), &prolog("p", code)).status == Status::CompletedSuccessfully);
}

/// Tokens and arrays are a run's own: a process started beside the run is
/// another run, where the same numbers name nothing.
#[test]
fn tokens_and_arrays_mean_nothing_in_a_process_started_beside_the_run() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    store(&db, "push", "ArrayPushN(pList, 4);", &[("pList", ParamValue::Number(0.0))]);
    store(&db, "wait", "x = AsyncExecuteProcessResult(pToken);", &[("pToken", ParamValue::Number(0.0))]);
    store(&db, "join", "x = JoinAsyncExecuteProcess(pList);", &[("pList", ParamValue::Number(0.0))]);
    let code = format!(
        "list = ArrayCreateN();
tokens = ArrayCreateN();
t = AsyncExecuteProcess('push', 'pList', list);
ArrayPushN(tokens, t);
ArrayPushN(tokens, AsyncExecuteProcess('wait', 'pToken', t));
ArrayPushN(tokens, AsyncExecuteProcess('join', 'pList', tokens));
done = JoinAsyncExecuteProcess(tokens);
r = NumberToString(ArraySize(list));
i = 1;
WHILE(i <= 3);
  r = r | ',' | NumberToString(AsyncExecuteProcessResult(ArrayGetN(tokens, i)));
  i = i + 1;
END;
{PUT_NOTE}"
    );
    let out = run(&db, dir.path(), &prolog("parent", &code));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    assert_eq!(note(&db), "0,7,7,7");
}

/// What a process started beside a run ends with, for each way a process
/// ends; one that does not compile ends as an aborted one.
#[test]
fn every_way_a_process_ends_is_read_from_its_token() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    for (name, code) in [
        ("well", "x = 1;"),
        ("message", "ItemReject('no');"),
        ("minor", "x = CellGetN('Plan', 'Nowhere', 'Y1', 'Budget', 'Load');"),
        ("break", "ProcessBreak;"),
        ("quit", "ProcessQuit;"),
        ("error", "ProcessError;"),
        ("rollback", "ProcessRollback;"),
        ("broken", "x = ;"),
    ] {
        store(&db, name, code, &[]);
    }
    let code = format!(
        "tokens = ArrayCreateN();
names = ArraySplit('well,message,minor,break,quit,error,rollback,broken', ',');
i = 1;
WHILE(i <= ArraySize(names));
  ArrayPushN(tokens, AsyncExecuteProcess(ArrayGetS(names, i)));
  i = i + 1;
END;
done = JoinAsyncExecuteProcess(tokens, 60);
codes = ArrayCreateN();
i = 1;
WHILE(i <= ArraySize(tokens));
  ArrayPushN(codes, AsyncExecuteProcessResult(ArrayGetN(tokens, i)));
  i = i + 1;
END;
r = NumberToString(done) | ':' | ArrayJoin(codes, ',');
{PUT_NOTE}"
    );
    let out = run(&db, dir.path(), &prolog("parent", &code));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    assert_eq!(note(&db), "1:0,5,7,8,9,11,20,11");
}

/// Waiting for nothing, twice for the same, or for what is no array of
/// tokens.
#[test]
fn waits_for_nothing_and_for_what_is_no_token() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    store(&db, "one", "x = 1;", &[]);
    let code = format!(
        "none = ArrayCreateN();
r = NumberToString(JoinAsyncExecuteProcess(none)) | NumberToString(JoinAsyncExecuteProcess(none, 0));
tokens = ArrayCreateN();
t = AsyncExecuteProcess('one');
ArrayPushN(tokens, t);
ArrayPushN(tokens, t);
r = r | NumberToString(JoinAsyncExecuteProcess(tokens)) | NumberToString(JoinAsyncExecuteProcess(tokens, 0));
{PUT_NOTE}
texts = ArraySplit('1', ',');
bad = ArrayCreateN();
ArrayPushN(bad, 0);
x = 5;
x = JoinAsyncExecuteProcess(texts);
x = JoinAsyncExecuteProcess(bad);
x = JoinAsyncExecuteProcess(99);
ArraySetN(bad, 1, 1.5);
x = JoinAsyncExecuteProcess(bad);
ArraySetN(bad, 1, 0 - 1);
x = JoinAsyncExecuteProcess(bad);
x = AsyncExecuteProcessResult(2);
CellPutN(x, 'Plan', 'East', 'Y1', 'Budget', 'Load');"
    );
    let out = run(&db, dir.path(), &prolog("parent", &code));
    assert_eq!(out.status, Status::HasMinorErrors, "{}", lines(&out));
    assert_eq!(note(&db), "1111");
    assert_eq!(number(&db, EAST), 5.0);
    assert_eq!(out.log.unwrap().lines.len(), 6);
}

/// A run that ends, or rolls back, without waiting: what it started goes
/// on and commits by itself.
#[test]
fn processes_not_waited_for_go_on_when_the_run_rolls_back() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    store(&db, "slow", "Sleep(200);\nCellPutN(8, 'Plan', 'South', 'Y1', 'Budget', 'Load');", &[]);
    let code = "t = AsyncExecuteProcess('slow');
CellPutN(1, 'Spare', 'North', 'Y1', 'Budget', 'Load');
ProcessRollback;";
    assert_eq!(run(&db, dir.path(), &prolog("parent", code)).status, Status::RollbackCalled);
    assert_eq!(number(&db, SOUTH), 0.0);
    eventually("the process started commits", || number(&db, SOUTH) == 8.0);
    assert_eq!(cell_of(&db, "Spare", NORTH), CellValue::Number(0.0));
}

/// A process started beside the run that is waited for while it commits in
/// its own middle and copies a slice: the wait follows it through its
/// transactions.
#[test]
fn a_process_that_commits_as_it_goes_is_waited_for() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    store(
        &db,
        "roll",
        "CellPutN(3, 'Plan', 'North', 'Y1', 'Actual', 'Load');
ProcessCommit;
Sleep(100);
n = CubeSliceCopy('Plan', 'Plan', '', 'Year', 'Y1', 'Y2');
ProcessCommit;
CellPutN(n, 'Plan', 'East', 'Y3', 'Actual', 'Load');",
        &[],
    );
    let code = "tokens = ArrayCreateN();
ArrayPushN(tokens, AsyncExecuteProcess('roll'));
IF(JoinAsyncExecuteProcess(tokens) <> 1); ProcessError; ENDIF;
IF(AsyncExecuteProcessResult(ArrayGetN(tokens, 1)) <> 0); ProcessError; ENDIF;";
    let out = run(&db, dir.path(), &prolog("parent", code));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    assert_eq!(number(&db, ["North", "Y2", "Actual", "Load"]), 3.0);
    assert_eq!(number(&db, ["East", "Y3", "Actual", "Load"]), 1.0);
}

// ----- a commit in the middle of a run -----

/// Two runs take turns under a name; the first commits in its middle. The
/// name stays its own until it ends: the second starts only then.
#[test]
fn a_name_is_held_through_a_commit_in_the_middle() {
    for lock in ["turn", "Plan"] {
        let dir = tempfile::tempdir().unwrap();
        let db = db(dir.path());
        let first = format!(
            "Synchronized('{lock}');
CellPutN(1, 'Plan', 'North', 'Y1', 'Budget', 'Load');
ProcessCommit;
Sleep(500);
IF(CellGetN('Plan', 'North', 'Y1', 'Budget', 'Load') <> 1); ProcessError; ENDIF;
ProcessCommit;
Sleep(200);
CellPutN(2, 'Plan', 'North', 'Y1', 'Budget', 'Load');"
        );
        let second = format!(
            "Synchronized('{lock}');
v = CellGetN('Plan', 'North', 'Y1', 'Budget', 'Load');
CellPutN(v * 10, 'Plan', 'North', 'Y1', 'Budget', 'Load');"
        );
        std::thread::scope(|s| {
            let a = s.spawn(|| run(&db, dir.path(), &prolog("first", &first)));
            // (The first has the lock and has committed once.)
            eventually("the first run's commit", || number(&db, NORTH) == 1.0);
            let b = s.spawn(|| run(&db, dir.path(), &prolog("second", &second)));
            let (a, b) = (a.join().unwrap(), b.join().unwrap());
            assert_eq!(a.status, Status::CompletedSuccessfully, "{lock}: {}", lines(&a));
            assert_eq!(b.status, Status::CompletedSuccessfully, "{lock}: {}", lines(&b));
        });
        assert_eq!(number(&db, NORTH), 20.0, "under '{lock}'");
    }
}

/// A cube that was only written is free after the commit: another writer
/// of it does not wait for the run to end.
#[test]
fn a_cube_written_is_free_after_a_commit_in_the_middle() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let first = "CellPutN(1, 'Plan', 'North', 'Y1', 'Budget', 'Load');
ProcessCommit;
Sleep(1500);";
    std::thread::scope(|s| {
        let a = s.spawn(|| run(&db, dir.path(), &prolog("first", first)));
        eventually("the first run's commit", || number(&db, NORTH) == 1.0);
        let started = Instant::now();
        let b = run(&db, dir.path(), &prolog("second", "CellPutN(2, 'Plan', 'South', 'Y1', 'Budget', 'Load');"));
        assert_eq!(b.status, Status::CompletedSuccessfully, "{}", lines(&b));
        assert!(started.elapsed() < Duration::from_millis(1000), "waited for the first run: {:?}", started.elapsed());
        assert_eq!(a.join().unwrap().status, Status::CompletedSuccessfully);
    });
    assert_eq!(number(&db, SOUTH), 2.0);
}

/// A called process commits the transaction it shares with its caller:
/// what both wrote before stays when the caller aborts after.
#[test]
fn a_called_process_commits_for_its_caller() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    store(&db, "inner", "CellPutN(2, 'Plan', 'South', 'Y1', 'Budget', 'Load');\nProcessCommit;", &[]);
    let code = "CellPutN(1, 'Plan', 'North', 'Y1', 'Budget', 'Load');
ExecuteProcess('inner');
CellPutN(3, 'Plan', 'East', 'Y1', 'Budget', 'Load');
ProcessError;";
    assert_eq!(run(&db, dir.path(), &prolog("outer", code)).status, Status::Aborted);
    assert_eq!((number(&db, NORTH), number(&db, SOUTH), number(&db, EAST)), (1.0, 2.0, 0.0));
}

/// Temporary subsets and views of a run that committed in its middle are
/// gone when it ends, however it ends, and what a temporary subset hid is
/// back as it was.
#[test]
fn temporary_objects_do_not_outlive_a_run_that_committed() {
    for ending in ["", "ProcessError;", "ProcessRollback;", "ProcessQuit;"] {
        let dir = tempfile::tempdir().unwrap();
        let db = db(dir.path());
        db.execute(vec![Op::CreateSubset {
            dimension: "Station".into(),
            hierarchy: String::new(),
            name: "Kept".into(),
            expression: None,
            elements: vec!["North".into()],
        }])
        .unwrap();
        let code = format!(
            "SubsetCreate('Station', 'Passing', 1);
SubsetElementInsert('Station', 'Passing', 'South', 1);
SubsetCreate('Station', 'Kept', 1);
SubsetElementInsert('Station', 'Kept', 'East', 1);
ViewCreate('Plan', 'Passing View', 1);
ProcessCommit;
CellPutN(SubsetGetSize('Station', 'Passing'), 'Plan', 'North', 'Y1', 'Budget', 'Load');
ProcessCommit;
SubsetCreate('Station', 'Later', 1);
{ending}"
        );
        let out = run(&db, dir.path(), &prolog("p", &code));
        assert_ne!(out.status, Status::HasMinorErrors, "{ending}: {}", lines(&out));
        let model = db.model();
        let stations = model.dimension("Station").unwrap();
        let h = stations.default_hierarchy().unwrap();
        assert!(h.subset("Passing").is_none(), "after {ending:?}");
        assert!(h.subset("Later").is_none(), "after {ending:?}");
        assert_eq!(h.subset("Kept").map(|s| s.elements.clone()), Some(vec!["North".to_string()]), "after {ending:?}");
        assert!(model.view(model.cube("Plan").unwrap(), "Passing View").is_err(), "after {ending:?}");
        assert_eq!(number(&db, NORTH), 1.0, "after {ending:?}: {}", lines(&out));
    }
}

/// Elements inserted in the Prolog (applied when it ends) and a commit
/// before that: the elements are there after the run, with the cells the
/// Epilog writes to them.
#[test]
fn a_commit_with_dimension_changes_pending() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let mut p = prolog(
        "p",
        "DimensionElementInsert('Station', '', 'West', 'N');
DimensionElementComponentAdd('Station', 'All Stations', 'West', 1);
CellPutN(1, 'Plan', 'North', 'Y1', 'Budget', 'Load');
ProcessCommit;",
    );
    p.epilog = "CellPutN(4, 'Plan', 'West', 'Y1', 'Budget', 'Load');\nProcessCommit;\nProcessError;".into();
    assert_eq!(run(&db, dir.path(), &p).status, Status::Aborted);
    assert_eq!(number(&db, ["West", "Y1", "Budget", "Load"]), 4.0);
    assert_eq!(number(&db, ["All Stations", "Y1", "Budget", "Load"]), 5.0);
}

/// A commit for every record of a data source, with increments, a cube
/// cleared and plain writes between the commits: the cells are what a run
/// without commits leaves.
#[test]
fn a_commit_for_every_record_leaves_the_same_cells() {
    let results: Vec<Vec<f64>> = ["", "ProcessCommit;"]
        .iter()
        .map(|commit| {
            let dir = tempfile::tempdir().unwrap();
            let db = db(dir.path());
            std::fs::write(dir.path().join("loads.csv"), "North,5\nSouth,7\nNorth,2\nEast,1\nSouth,3\n").unwrap();
            let mut p = prolog(
                "load",
                &format!("CellPutN(100, 'Spare', 'North', 'Y1', 'Budget', 'Load');\n{commit}\nCubeClearData('Spare');\nn = 0;"),
            );
            p.data_source = DataSource {
                kind: "ASCII".into(),
                properties: vec![
                    ("dataSourceNameForServer".into(), SourceValue::Text("loads.csv".into())),
                    ("asciiDelimiterType".into(), SourceValue::Text("Character".into())),
                    ("asciiDelimiterChar".into(), SourceValue::Text(",".into())),
                ],
            };
            let var = |name: &str, kind, position| Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 };
            p.variables = vec![var("vStation", VarKind::String, 1), var("vLoad", VarKind::Numeric, 2)];
            p.data = format!(
                "n = n + 1;
CellIncrementN(vLoad, 'Plan', vStation, 'Y1', 'Budget', 'Load');
CellPutN(n, 'Plan', vStation, 'Y2', 'Budget', 'Load');
CellPutN(CellGetN('Plan', 'All Stations', 'Y1', 'Budget', 'Load'), 'Spare', vStation, 'Y1', 'Budget', 'Load');
{commit}"
            );
            p.epilog = format!("{commit}\nCellIncrementN(n, 'Plan', 'East', 'Y3', 'Budget', 'Load');");
            let out = run(&db, dir.path(), &p);
            assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
            let mut cells = Vec::new();
            for cube in ["Plan", "Spare"] {
                for station in ["North", "South", "East", "All Stations"] {
                    for year in ["Y1", "Y2", "Y3"] {
                        match cell_of(&db, cube, [station, year, "Budget", "Load"]) {
                            CellValue::Number(x) => cells.push(x),
                            CellValue::String(_) => unreachable!(),
                        }
                    }
                }
            }
            cells
        })
        .collect();
    assert_eq!(results[0], results[1]);
    // (Plan: the loads added up in Y1, the count of the records in Y3.)
    assert_eq!((results[0][9], results[0][8]), (18.0, 5.0));
}

/// A run working in a sandbox commits what it wrote there; an abort after
/// leaves that in the sandbox, and the base data as it was.
#[test]
fn a_commit_in_a_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    db.execute(vec![Op::CreateSandbox { owner: "admin".into(), name: "Draft".into() }]).unwrap();
    let mut e = env(dir.path());
    e.sandbox = Some(("admin".into(), "Draft".into()));
    let code = "CellPutN(6, 'Plan', 'North', 'Y1', 'Budget', 'Load');
ProcessCommit;
CellPutN(9, 'Plan', 'South', 'Y1', 'Budget', 'Load');
x = CubeSliceCopy('Plan', 'Plan', '', 'Year', 'Y1', 'Y2');
ProcessError;";
    let out = ti::execute_definition(&db, &prolog("p", code), &[], &e).unwrap();
    assert_eq!(out.status, Status::Aborted);
    // (The copy is refused in a sandbox: a minor error, logged before the abort.)
    assert!(lines(&out).contains("sandbox"), "{}", lines(&out));
    let model = db.model();
    assert_eq!(model.sandbox("admin", "Draft").unwrap().changed_cells(), 1);
    assert_eq!(number(&db, NORTH), 0.0);
    assert_eq!(number(&db, ["North", "Y2", "Budget", "Load"]), 0.0);
}

/// Many small commits in one run.
#[test]
fn a_thousand_commits_in_a_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let code = "i = 1;
WHILE(i <= 1000);
  CellIncrementN(1, 'Plan', 'North', 'Y1', 'Budget', 'Load');
  CellPutN(i, 'Plan', 'South', 'Y1', 'Budget', 'Load');
  ProcessCommit;
  ProcessCommit;
  i = i + 1;
END;";
    assert_eq!(run(&db, dir.path(), &prolog("p", code)).status, Status::CompletedSuccessfully);
    assert_eq!((number(&db, NORTH), number(&db, SOUTH)), (1000.0, 1000.0));
}

// ----- slice copies -----

fn fill(db: &Database, dir: &std::path::Path) {
    let code = "CellPutN(10, 'Plan', 'North', 'Y1', 'Actual', 'Load');
CellPutN(20, 'Plan', 'South', 'Y1', 'Actual', 'Load');
CellPutS('checked', 'Plan', 'South', 'Y1', 'Actual', 'Note');
CellPutN(30, 'Plan', 'North', 'Y2', 'Actual', 'Load');";
    assert_eq!(run(db, dir, &prolog("fill", code)).status, Status::CompletedSuccessfully);
}

/// The cube copied to is held by another transaction for longer than the
/// lock wait: the copy is a minor error, nothing is written, the run goes
/// on; once the cube is free the same copy goes through.
#[test]
fn a_slice_copy_onto_a_cube_another_transaction_holds() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), 1);
    fill(&db, dir.path());
    let code = "n = 0 - 1;
n = CubeSliceCopy('Plan', 'Spare', '', 'Year', 'Y1', 'Y2');
CellPutN(n, 'Plan', 'East', 'Y3', 'Actual', 'Load');";
    {
        let mut holder = db.begin();
        holder.lock_cube("Spare").unwrap();
        let out = run(&db, dir.path(), &prolog("p", code));
        assert_eq!(out.status, Status::HasMinorErrors, "{}", lines(&out));
        assert!(lines(&out).contains("0 cells were copied"), "{}", lines(&out));
        assert_eq!(number(&db, ["East", "Y3", "Actual", "Load"]), -1.0);
    }
    assert_eq!(cell_of(&db, "Spare", ["North", "Y2", "Actual", "Load"]), CellValue::Number(0.0));
    let out = run(&db, dir.path(), &prolog("p", code));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    assert_eq!(cell_of(&db, "Spare", ["North", "Y2", "Actual", "Load"]), CellValue::Number(10.0));
    assert_eq!(cell_of(&db, "Spare", ["South", "Y2", "Actual", "Note"]), CellValue::String("checked".into()));
    assert_eq!(number(&db, ["East", "Y3", "Actual", "Load"]), 3.0);
}

/// A run that holds the cube by name copies within it (the lots it commits
/// do not let the cube go, nor wait for it), and what was copied stays
/// when the run rolls back after.
#[test]
fn a_slice_copy_by_a_run_that_holds_the_cube() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    fill(&db, dir.path());
    let code = "Synchronized('Plan');
Synchronized('rollforward');
CellPutN(5, 'Plan', 'East', 'Y1', 'Actual', 'Load');
n = CubeSliceCopy('Plan', 'Plan', 'Clear', 'Year', 'Y1', 'Y2');
CellPutN(77, 'Plan', 'East', 'Y3', 'Actual', 'Load');
ProcessRollback;";
    let started = Instant::now();
    assert_eq!(run(&db, dir.path(), &prolog("p", code)).status, Status::RollbackCalled);
    assert!(started.elapsed() < NO_WAIT, "{:?}", started.elapsed());
    assert_eq!(number(&db, ["North", "Y2", "Actual", "Load"]), 10.0);
    assert_eq!(number(&db, ["East", "Y2", "Actual", "Load"]), 5.0);
    assert_eq!(number(&db, ["East", "Y3", "Actual", "Load"]), 0.0);
    // (Free again: the next writer does not wait.)
    let started = Instant::now();
    assert_eq!(
        run(
            &db,
            dir.path(),
            &prolog("q", "Synchronized('rollforward');\nCellPutN(1, 'Plan', 'East', 'Y3', 'Actual', 'Load');")
        )
        .status,
        Status::CompletedSuccessfully
    );
    assert!(started.elapsed() < NO_WAIT);
}

/// An element copied onto itself: scaled in place, and not emptied by
/// `Clear`.
#[test]
fn a_slice_copied_onto_itself() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    fill(&db, dir.path());
    let code = "n = CubeSliceCopy('Plan', 'Plan', 'Clear Factor=2', 'Year', 'Y1', 'Y1');";
    assert_eq!(run(&db, dir.path(), &prolog("p", code)).status, Status::CompletedSuccessfully);
    assert_eq!(number(&db, ["North", "Y1", "Actual", "Load"]), 20.0);
    assert_eq!(number(&db, ["South", "Y1", "Actual", "Load"]), 40.0);
    assert_eq!(cell_of(&db, "Plan", ["South", "Y1", "Actual", "Note"]), CellValue::String("checked".into()));
    assert_eq!(number(&db, ["North", "Y2", "Actual", "Load"]), 30.0);
}

/// Cubes that do not have the same dimensions, or are not there, abort the
/// run before anything is written; too few arguments do too.
#[test]
fn a_slice_copy_between_cubes_that_do_not_match_aborts() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    fill(&db, dir.path());
    db.execute(vec![Op::CreateCube { name: "Short".into(), dimensions: vec!["Station".into(), "Measure".into()] }])
        .unwrap();
    for code in [
        "n = CubeSliceCopy('Plan', 'Short', '', 'Station', 'North', 'South');",
        "n = CubeSliceCopy('Plan', 'Nowhere', '', 'Year', 'Y1', 'Y2');",
        "n = CubeSliceCopy('Nowhere', 'Plan', '', 'Year', 'Y1', 'Y2');",
        "n = CubeSliceCopy('Plan', 'Plan', '');",
        "n = CubeSliceCopy('Plan', 'Plan', '', 'Year', 'Y1');",
    ] {
        let out = run(&db, dir.path(), &prolog("p", code));
        assert_eq!(out.status, Status::Aborted, "{code}: {}", lines(&out));
    }
    assert_eq!(number(&db, ["North", "Y2", "Actual", "Load"]), 30.0);
}

/// Slices copied by processes side by side, each onto a year of its own,
/// while the run that started them waits: every slice lands whole.
#[test]
fn slices_copied_side_by_side() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    fill(&db, dir.path());
    store(
        &db,
        "copy",
        "n = CubeSliceCopy('Plan', pTarget, 'Clear', 'Year', 'Y1', pYear, 'Version', 'Actual', 'Budget');
IF(n <> 3); ProcessError; ENDIF;",
        &[("pTarget", ParamValue::Text(String::new())), ("pYear", ParamValue::Text(String::new()))],
    );
    let code = "tokens = ArrayCreateN();
ArrayPushN(tokens, AsyncExecuteProcess('copy', 'pTarget', 'Plan', 'pYear', 'Y2'));
ArrayPushN(tokens, AsyncExecuteProcess('copy', 'pTarget', 'Plan', 'pYear', 'Y3'));
ArrayPushN(tokens, AsyncExecuteProcess('copy', 'pTarget', 'Spare', 'pYear', 'Y2'));
ArrayPushN(tokens, AsyncExecuteProcess('copy', 'pTarget', 'Spare', 'pYear', 'Y3'));
IF(JoinAsyncExecuteProcess(tokens, 60) <> 1); ProcessError; ENDIF;
i = 1;
WHILE(i <= 4);
  IF(AsyncExecuteProcessResult(ArrayGetN(tokens, i)) <> 0); ProcessError; ENDIF;
  i = i + 1;
END;";
    let out = run(&db, dir.path(), &prolog("parent", code));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    for cube in ["Plan", "Spare"] {
        for year in ["Y2", "Y3"] {
            assert_eq!(cell_of(&db, cube, ["All Stations", year, "Budget", "Load"]), CellValue::Number(30.0));
            assert_eq!(cell_of(&db, cube, ["South", year, "Budget", "Note"]), CellValue::String("checked".into()));
        }
    }
}

/// A slice of several lots copied while another writer commits to the same
/// cube all the time, then the database closed and opened again: every
/// cell of the slice is there once, the other writer's cells are whole,
/// and the log replays to the same.
#[test]
fn a_large_slice_copy_under_another_writer_and_across_a_restart() {
    const ITEMS: usize = 1300;
    const DAYS: usize = 100;
    let dir = tempfile::tempdir().unwrap();
    let total = |db: &Database, year: &str| match db
        .read_cell("Stock", &[ElementSpec::new("All Items"), ElementSpec::new("All Days"), ElementSpec::new(year)])
        .unwrap()
    {
        CellValue::Number(x) => x,
        CellValue::String(_) => unreachable!(),
    };
    let expected: f64 = (0..ITEMS * DAYS).map(|i| (i % 97 + 1) as f64).sum();
    {
        let db = Database::open(config(dir.path(), LOCK_WAIT)).unwrap();
        let mut ops = Vec::new();
        for (d, prefix, count, all) in [("Item", "i", ITEMS, "All Items"), ("Day", "d", DAYS, "All Days")] {
            ops.push(Op::CreateDimension { name: d.into() });
            ops.push(add(d, all, ElementType::Consolidated));
            for i in 0..count {
                ops.push(add(d, &format!("{prefix}{i}"), ElementType::Numeric));
                ops.push(Op::AddEdge {
                    dimension: d.into(),
                    hierarchy: String::new(),
                    parent: all.into(),
                    child: format!("{prefix}{i}"),
                    weight: 1.0,
                });
            }
        }
        ops.push(Op::CreateDimension { name: "Period".into() });
        for y in ["P1", "P2", "P3"] {
            ops.push(add("Period", y, ElementType::Numeric));
        }
        ops.push(Op::CreateCube {
            name: "Stock".into(),
            dimensions: vec!["Item".into(), "Day".into(), "Period".into()],
        });
        db.execute(ops).unwrap();
        let model = db.model();
        let cube = model.cube("Stock").unwrap();
        let at = |i: usize, d: usize, p: &str| {
            model.resolve(cube, &[format!("i{i}").as_str().into(), format!("d{d}").as_str().into(), p.into()]).unwrap()
        };
        let cells: Vec<saltydb_core::CellWrite> = (0..ITEMS * DAYS)
            .map(|n| saltydb_core::CellWrite {
                coords: at(n / DAYS, n % DAYS, "P1"),
                value: CellValue::Number((n % 97 + 1) as f64),
            })
            .collect();
        db.execute(vec![Op::WriteCells { cube: "Stock".into(), cells }]).unwrap();
        // Something in the way at the target, for `Clear` to take.
        db.execute(vec![Op::WriteCells {
            cube: "Stock".into(),
            cells: vec![saltydb_core::CellWrite { coords: at(3, 3, "P2"), value: CellValue::Number(1e9) }],
        }])
        .unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let written = std::thread::scope(|s| {
            let other = s.spawn(|| {
                // Another writer of the cube, a commit a cell, for as long as the copy runs.
                let mut n = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Acquire) && n < DAYS * 50 {
                    let cell =
                        saltydb_core::CellWrite { coords: at(n / DAYS, n % DAYS, "P3"), value: CellValue::Number(2.0) };
                    db.execute(vec![Op::WriteCells { cube: "Stock".into(), cells: vec![cell] }]).unwrap();
                    n += 1;
                }
                n
            });
            let code = "n = CubeSliceCopy('Stock', 'Stock', 'Clear', 'Period', 'P1', 'P2');
IF(n <> 130000); ProcessError; ENDIF;";
            let out = run(&db, dir.path(), &prolog("copy", code));
            stop.store(true, std::sync::atomic::Ordering::Release);
            assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
            other.join().unwrap()
        });
        assert!(written > 0);
        assert_eq!(total(&db, "P1"), expected);
        assert_eq!(total(&db, "P2"), expected);
        assert_eq!(total(&db, "P3"), written as f64 * 2.0);
        drop(model);
        db.shutdown().unwrap();
        // (Opened again from the log alone: no checkpoint was written.)
        drop(db);
        let db = Database::open(config(dir.path(), LOCK_WAIT)).unwrap();
        assert_eq!(total(&db, "P1"), expected);
        assert_eq!(total(&db, "P2"), expected);
        assert_eq!(total(&db, "P3"), written as f64 * 2.0);
        db.checkpoint().unwrap();
        db.shutdown().unwrap();
    }
    let db = Database::open(config(dir.path(), LOCK_WAIT)).unwrap();
    assert_eq!(total(&db, "P2"), expected);
}

// ----- arrays -----

/// Sizes and places that are none, and the bounds of an array.
#[test]
fn array_sizes_and_places_that_are_none() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let code = format!(
        "x = 0;
a = ArrayCreateN(0 - 1);
a = ArrayCreateN(1.5);
a = ArrayCreateN(50000001);
a = ArrayCreateS(3);
ArraySetS(a, 4, 'past the end');
ArraySetS(a, 0, 'before the start');
ArraySetS(a, 1.5, 'between');
ArraySetN(a, 1, 1);
x = ArrayFindN(a, 1);
x = ArraySum(a);
ArraySort(77);
ArrayClear(0);
ArrayDestroy(a);
ArrayDestroy(a);
b = ArrayCreateN();
r = NumberToString(b) | ':' | NumberToString(ArraySize(ArraySplit('', ','))) | ':'
  | NumberToString(ArraySize(ArraySplit('a,,b', ','))) | ':' | ArrayJoin(b, ',') | ':' | NumberToString(x);
s = ArraySplit('x', '');
{PUT_NOTE}"
    );
    let out = run(&db, dir.path(), &prolog("p", &code));
    assert_eq!(out.status, Status::HasMinorErrors);
    // (A handle is not given twice: the array made after one was let go is the second.)
    assert_eq!(note(&db), "2:0:3::0");
    assert_eq!(out.log.unwrap().lines.len(), 13);
}

/// An array filled record by record and read in the Epilog, and one of a
/// hundred thousand values sorted and searched.
#[test]
fn arrays_across_procedures_and_of_many_values() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    std::fs::write(dir.path().join("loads.csv"), "North,5\nSouth,7\nNorth,2\n").unwrap();
    let mut p = prolog("p", "names = ArrayCreateS();\nloads = ArrayCreateN();");
    p.data_source = DataSource {
        kind: "ASCII".into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text("loads.csv".into())),
            ("asciiDelimiterType".into(), SourceValue::Text("Character".into())),
            ("asciiDelimiterChar".into(), SourceValue::Text(",".into())),
        ],
    };
    let var = |name: &str, kind, position| Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 };
    p.variables = vec![var("vStation", VarKind::String, 1), var("vLoad", VarKind::Numeric, 2)];
    p.data =
        "IF(ArrayFindS(names, vStation) = 0); ArrayPushS(names, vStation); ENDIF;\nArrayPushN(loads, vLoad);".into();
    p.epilog = format!(
        "many = ArrayCreateN();
i = 100000;
WHILE(i >= 1);
  ArrayPushN(many, i);
  i = i - 1;
END;
ArraySort(many);
r = ArrayJoin(names, '+') | ':' | NumberToString(ArraySum(loads)) | ':' | NumberToString(ArrayGetN(many, 1))
  | ':' | NumberToString(ArrayFindN(many, 99999)) | ':' | NumberToString(ArraySum(many));
{PUT_NOTE}"
    );
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    assert_eq!(note(&db), "North+South:14:1:99999:5000050000");
}

/// An element the run made is copied to once it is in the model: one made
/// with a `Direct` function is, one waiting for the end of the Prolog is
/// not yet (a minor error, and nothing is copied).
#[test]
fn a_slice_copy_onto_an_element_the_run_made() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    fill(&db, dir.path());
    let pending = "DimensionElementInsert('Year', '', 'Y4', 'N');
n = 0 - 1;
n = CubeSliceCopy('Plan', 'Plan', '', 'Year', 'Y1', 'Y4');
CellPutN(n, 'Plan', 'East', 'Y3', 'Actual', 'Load');";
    let out = run(&db, dir.path(), &prolog("p", pending));
    assert_eq!(out.status, Status::HasMinorErrors, "{}", lines(&out));
    assert_eq!(number(&db, ["East", "Y3", "Actual", "Load"]), -1.0);
    assert_eq!(number(&db, ["North", "Y4", "Actual", "Load"]), 0.0);
    let direct = "DimensionElementInsertDirect('Year', '', 'Y5', 'N');
n = CubeSliceCopy('Plan', 'Plan', '', 'Year', 'Y1', 'Y5');
CellPutN(n, 'Plan', 'East', 'Y3', 'Actual', 'Load');";
    let out = run(&db, dir.path(), &prolog("p", direct));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    assert_eq!(number(&db, ["East", "Y3", "Actual", "Load"]), 3.0);
    assert_eq!(number(&db, ["North", "Y5", "Actual", "Load"]), 10.0);
}

/// What a rule gives in the source is not copied: only what is stored
/// there (the documented limit of the copy).
#[test]
fn a_slice_copy_takes_what_is_stored_not_what_a_rule_gives() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    fill(&db, dir.path());
    db.execute(vec![Op::SetRules {
        cube: "Plan".into(),
        rules: Some("['East', 'Y1', 'Actual', 'Load'] = N: 500;\n".into()),
    }])
    .unwrap();
    assert_eq!(number(&db, ["East", "Y1", "Actual", "Load"]), 500.0);
    let code = "n = CubeSliceCopy('Plan', 'Plan', 'Clear', 'Year', 'Y1', 'Y3');
CellPutN(n, 'Spare', 'East', 'Y3', 'Actual', 'Load');";
    let out = run(&db, dir.path(), &prolog("p", code));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{}", lines(&out));
    assert_eq!(cell_of(&db, "Spare", ["East", "Y3", "Actual", "Load"]), CellValue::Number(3.0));
    assert_eq!(number(&db, ["East", "Y3", "Actual", "Load"]), 0.0);
    assert_eq!(number(&db, ["All Stations", "Y3", "Actual", "Load"]), 30.0);
}

/// The same functions where the cubes lie in different shards, each with
/// a log of its own: writes to both and commits in the middle, processes
/// side by side writing both, a slice copied from one to the other, and
/// the whole read back after a restart.
#[test]
fn commits_copies_and_processes_side_by_side_across_shards() {
    let _room = room_shared();
    let dir = tempfile::tempdir().unwrap();
    let sharded = || {
        let mut c = config(dir.path(), LOCK_WAIT);
        c.sharding.shards = 2;
        c.sharding.executors = saltydb_core::config::ExecutorMode::Dedicated;
        c.sharding.threads_per_shard = 2;
        c
    };
    let check = |db: &Database| {
        assert_eq!(number(db, NORTH), 1.0);
        assert_eq!(cell_of(db, "Spare", NORTH), CellValue::Number(2.0));
        assert_eq!(number(db, SOUTH), 7.0);
        assert_eq!(cell_of(db, "Spare", SOUTH), CellValue::Number(7.0));
        assert_eq!(cell_of(db, "Spare", ["North", "Y2", "Budget", "Load"]), CellValue::Number(1.0));
        assert_eq!(cell_of(db, "Spare", ["South", "Y2", "Budget", "Load"]), CellValue::Number(7.0));
        assert_eq!(number(db, EAST), 0.0);
    };
    {
        let db = Database::open(sharded()).unwrap();
        let mut ops = vec![
            Op::CreateDimension { name: "Station".into() },
            Op::CreateDimension { name: "Year".into() },
            Op::CreateDimension { name: "Version".into() },
            Op::CreateDimension { name: "Measure".into() },
        ];
        for (d, elements) in [
            ("Station", vec!["North", "South", "East"]),
            ("Year", vec!["Y1", "Y2", "Y3"]),
            ("Version", vec!["Actual", "Budget"]),
            ("Measure", vec!["Load"]),
        ] {
            for e in elements {
                ops.push(add(d, e, ElementType::Numeric));
            }
        }
        ops.push(add("Measure", "Note", ElementType::String));
        for cube in ["Plan", "Spare"] {
            ops.push(Op::CreateCube {
                name: cube.into(),
                dimensions: vec!["Station".into(), "Year".into(), "Version".into(), "Measure".into()],
            });
        }
        db.execute(ops).unwrap();
        let model = db.model();
        assert_ne!(model.cube("Plan").unwrap().shard(), model.cube("Spare").unwrap().shard());
        drop(model);
        store(
            &db,
            "both",
            "CellPutN(7, 'Plan', 'South', 'Y1', 'Budget', 'Load');\nCellPutN(7, 'Spare', 'South', 'Y1', 'Budget', 'Load');",
            &[],
        );
        let code = "CellPutN(1, 'Plan', 'North', 'Y1', 'Budget', 'Load');
CellPutN(2, 'Spare', 'North', 'Y1', 'Budget', 'Load');
ProcessCommit;
tokens = ArrayCreateN();
ArrayPushN(tokens, AsyncExecuteProcess('both'));
IF(JoinAsyncExecuteProcess(tokens, 60) <> 1); ProcessError; ENDIF;
n = CubeSliceCopy('Plan', 'Spare', '', 'Year', 'Y1', 'Y2');
IF(n <> 2); ProcessError; ENDIF;
CellPutN(9, 'Plan', 'East', 'Y1', 'Budget', 'Load');
CellPutN(9, 'Spare', 'East', 'Y1', 'Budget', 'Load');
ProcessRollback;";
        let out = run(&db, dir.path(), &prolog("p", code));
        assert_eq!(out.status, Status::RollbackCalled, "{}", lines(&out));
        check(&db);
        db.shutdown().unwrap();
    }
    let db = Database::open(sharded()).unwrap();
    check(&db);
}
