//! The functions the process language has here only: arrays, processes
//! started beside a run and waited for, a commit in the middle of a run and
//! the copy of a slice of a cube (docs/processes.md, "Extensions").

use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::{CellValue, Database, DatabaseConfig, ElementSpec, ElementType, Op};
use saltydb_ti::{self as ti, ParamValue, Process, Status, VarKind};

/// A cube `Plan` over stations, years, versions and measures (a number
/// and a text).
fn db(dir: &std::path::Path) -> Arc<Database> {
    let mut c = DatabaseConfig::in_dir("X", dir);
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let add = |d: &str, n: &str, t| Op::AddElement {
        dimension: d.into(),
        hierarchy: String::new(),
        name: n.into(),
        element_type: t,
    };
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
    ops.push(Op::CreateCube {
        name: "Plan".into(),
        dimensions: vec!["Station".into(), "Year".into(), "Version".into(), "Measure".into()],
    });
    db.execute(ops).unwrap();
    db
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

fn cell(db: &Database, at: [&str; 4]) -> CellValue {
    db.read_cell("Plan", &at.map(ElementSpec::new)).unwrap()
}

fn number(db: &Database, at: [&str; 4]) -> f64 {
    match cell(db, at) {
        CellValue::Number(x) => x,
        CellValue::String(s) => panic!("text {s:?} at {at:?}"),
    }
}

fn parameter(name: &str, value: ParamValue) -> ti::Parameter {
    let kind = match value {
        ParamValue::Number(_) => VarKind::Numeric,
        _ => VarKind::String,
    };
    ti::Parameter { name: name.into(), prompt: String::new(), value, kind }
}

/// What a process found is written to the `Note` of North, Y1, Actual.
const NOTE: [&str; 4] = ["North", "Y1", "Actual", "Note"];

fn note(db: &Database) -> String {
    match cell(db, NOTE) {
        CellValue::String(s) => s,
        CellValue::Number(x) => panic!("number {x}"),
    }
}

const PUT_NOTE: &str = "CellPutS(r, 'Plan', 'North', 'Y1', 'Actual', 'Note');";

#[test]
fn arrays_of_numbers_and_of_text() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let code = format!(
        "a = ArrayCreateN();
ArrayPushN(a, 3); ArrayPushN(a, 1.5); ArrayPushN(a, 2);
ArraySetN(a, 2, 10);
ArraySort(a);
t = ArraySplit('pear;Apple;fig', ';');
ArraySort(t);
ArrayPushS(t, 'quince');
z = ArrayCreateS(2);
ArraySetS(z, 2, 'set');
r = NumberToString(ArraySize(a)) | ':' | ArrayJoin(a, ',') | ':' | NumberToString(ArraySum(a))
  | ':' | NumberToString(ArrayFindN(a, 10)) | ':' | NumberToString(ArrayFindN(a, 4))
  | ':' | ArrayJoin(t, ',') | ':' | NumberToString(ArrayFindS(t, 'FIG')) | ':' | ArrayGetS(t, 1)
  | ':' | NumberToString(ArrayGetN(a, 1)) | ':' | ArrayJoin(z, '-');
ArraySort(a, 1);
r = r | ':' | ArrayJoin(a, ',');
ArrayClear(a);
r = r | ':' | NumberToString(ArraySize(a));
{PUT_NOTE}"
    );
    assert_eq!(run(&db, dir.path(), &prolog("p", &code)).status, Status::CompletedSuccessfully);
    assert_eq!(note(&db), "3:2,3,10:15:3:0:Apple,fig,pear,quince:2:Apple:2:-set:10,3,2:0");
}

/// A value of the other kind, a place that is not there and an array that
/// is not there are minor errors: the statement is skipped.
#[test]
fn array_mistakes_are_minor_errors() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let code = format!(
        "a = ArrayCreateN(2);
r = 'kept';
x = 7;
ArrayPushS(a, 'text');
x = ArrayGetN(a, 3);
x = ArrayGetN(a, 0);
x = ArrayGetN(99, 1);
r = ArrayGetS(a, 1);
ArrayDestroy(a);
x = ArraySize(a);
r = r | NumberToString(x);
{PUT_NOTE}"
    );
    let out = run(&db, dir.path(), &prolog("p", &code));
    assert_eq!(out.status, Status::HasMinorErrors);
    assert_eq!(note(&db), "kept7");
    assert_eq!(out.log.unwrap().lines.len(), 6);
}

/// An array is the run's: a process called with `ExecuteProcess` reads and
/// fills the one whose handle it is given.
#[test]
fn an_array_is_passed_to_a_called_process_by_its_handle() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let mut child = prolog("fill", "ArrayPushN(pList, ArraySize(pList) + 1);");
    child.parameters.push(parameter("pList", ParamValue::Number(0.0)));
    db.execute(vec![Op::SetProcess { process: child }]).unwrap();
    let code = format!(
        "a = ArrayCreateN();
ExecuteProcess('fill', 'pList', a);
ExecuteProcess('fill', 'pList', a);
r = ArrayJoin(a, '+');
{PUT_NOTE}"
    );
    assert_eq!(run(&db, dir.path(), &prolog("p", &code)).status, Status::CompletedSuccessfully);
    assert_eq!(note(&db), "1+2");
}

fn loader(db: &Database) {
    let mut child = prolog(
        "load",
        "IF(pWait > 0); Sleep(pWait); ENDIF;
IF(pLoad < 0); ProcessError; ENDIF;
CellPutN(pLoad, 'Plan', pStation, 'Y1', 'Budget', 'Load');",
    );
    child.parameters.push(parameter("pStation", ParamValue::Text(String::new())));
    child.parameters.push(parameter("pLoad", ParamValue::Number(0.0)));
    child.parameters.push(parameter("pWait", ParamValue::Number(0.0)));
    db.execute(vec![Op::SetProcess { process: child }]).unwrap();
}

/// Processes started beside the run commit by themselves; the run waits
/// for all of them and reads what each ended with.
#[test]
fn processes_started_beside_a_run_are_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    loader(&db);
    let code = format!(
        "tokens = ArrayCreateN();
ArrayPushN(tokens, AsyncExecuteProcess('load', 'pStation', 'North', 'pLoad', 10, 'pWait', 150));
ArrayPushN(tokens, AsyncExecuteProcess('load', 'pStation', 'South', 'pLoad', 20));
ArrayPushN(tokens, AsyncExecuteProcess('load', 'pStation', 'East', 'pLoad', -1));
done = JoinAsyncExecuteProcess(tokens);
r = NumberToString(done);
i = 1;
WHILE(i <= ArraySize(tokens));
  r = r | ',' | NumberToString(AsyncExecuteProcessResult(ArrayGetN(tokens, i)));
  i = i + 1;
END;
r = r | ',' | NumberToString(CellGetN('Plan', 'All Stations', 'Y1', 'Budget', 'Load'));
{PUT_NOTE}"
    );
    assert_eq!(run(&db, dir.path(), &prolog("p", &code)).status, Status::CompletedSuccessfully);
    // (The third aborted: 11, and nothing of it is there.)
    assert_eq!(note(&db), "1,0,0,11,30");
    assert_eq!(number(&db, ["North", "Y1", "Budget", "Load"]), 10.0);
    assert_eq!(number(&db, ["East", "Y1", "Budget", "Load"]), 0.0);
}

/// With a time to wait at most, the run goes on when it is over: 0, and
/// the process still running reads -1; waited for again, it ends.
#[test]
fn a_wait_for_processes_ends_after_its_seconds() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    loader(&db);
    let code = format!(
        "tokens = ArrayCreateN();
t = AsyncExecuteProcess('load', 'pStation', 'North', 'pLoad', 5, 'pWait', 1200);
ArrayPushN(tokens, t);
first = JoinAsyncExecuteProcess(tokens, 0.05);
r = NumberToString(first) | ',' | NumberToString(AsyncExecuteProcessResult(t));
second = JoinAsyncExecuteProcess(tokens, 30);
r = r | ',' | NumberToString(second) | ',' | NumberToString(AsyncExecuteProcessResult(t));
{PUT_NOTE}"
    );
    assert_eq!(run(&db, dir.path(), &prolog("p", &code)).status, Status::CompletedSuccessfully);
    assert_eq!(note(&db), "0,-1,1,0");
    assert_eq!(number(&db, ["North", "Y1", "Budget", "Load"]), 5.0);
}

/// A process that is not there, or a parameter it does not have, aborts
/// the run as with `ExecuteProcess`; a token that was never given is a
/// minor error.
#[test]
fn starting_what_is_not_there_aborts() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    loader(&db);
    for code in ["t = AsyncExecuteProcess('nope');", "t = AsyncExecuteProcess('load', 'pOther', 1);"] {
        assert_eq!(run(&db, dir.path(), &prolog("p", code)).status, Status::Aborted);
    }
    let out = run(&db, dir.path(), &prolog("p", "x = AsyncExecuteProcessResult(4);"));
    assert_eq!(out.status, Status::HasMinorErrors);
}

/// What a run wrote before `ProcessCommit` stays when it aborts after;
/// what it wrote after is rolled back.
#[test]
fn a_commit_in_the_middle_of_a_run_stays() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let code = "CellPutN(4, 'Plan', 'North', 'Y1', 'Actual', 'Load');
ProcessCommit;
IF(CellGetN('Plan', 'North', 'Y1', 'Actual', 'Load') <> 4); ProcessQuit; ENDIF;
CellPutN(9, 'Plan', 'South', 'Y1', 'Actual', 'Load');
CellPutN(5, 'Plan', 'North', 'Y1', 'Actual', 'Load');
ProcessError;";
    assert_eq!(run(&db, dir.path(), &prolog("p", code)).status, Status::Aborted);
    assert_eq!(number(&db, ["North", "Y1", "Actual", "Load"]), 4.0);
    assert_eq!(number(&db, ["South", "Y1", "Actual", "Load"]), 0.0);
}

fn fill(db: &Database) {
    let code = "CellPutN(10, 'Plan', 'North', 'Y1', 'Actual', 'Load');
CellPutN(20, 'Plan', 'South', 'Y1', 'Actual', 'Load');
CellPutS('checked', 'Plan', 'South', 'Y1', 'Actual', 'Note');
CellPutN(30, 'Plan', 'North', 'Y2', 'Actual', 'Load');
CellPutN(7, 'Plan', 'East', 'Y2', 'Budget', 'Load');
CellPutN(1, 'Plan', 'North', 'Y1', 'Budget', 'Load');";
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(run(db, dir.path(), &prolog("fill", code)).status, Status::CompletedSuccessfully);
}

/// The cells of one year and version go to another year and version:
/// numbers and text, and nothing else of the cube changes. What the run
/// wrote before is there to be copied.
#[test]
fn a_slice_is_copied_onto_other_elements() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    fill(&db);
    let code = "CellPutN(11, 'Plan', 'East', 'Y1', 'Actual', 'Load');
n = CubeSliceCopy('Plan', 'Plan', '', 'Year', 'Y1', 'Y2', 'Version', 'Actual', 'Budget');
CellPutS(NumberToString(n), 'Plan', 'North', 'Y1', 'Actual', 'Note');";
    assert_eq!(run(&db, dir.path(), &prolog("p", code)).status, Status::CompletedSuccessfully);
    assert_eq!(note(&db), "4");
    assert_eq!(number(&db, ["North", "Y2", "Budget", "Load"]), 10.0);
    assert_eq!(number(&db, ["South", "Y2", "Budget", "Load"]), 20.0);
    // (A cell the slice does not have stays as it was, without `Clear`.)
    assert_eq!(number(&db, ["East", "Y2", "Budget", "Load"]), 11.0);
    assert_eq!(cell(&db, ["South", "Y2", "Budget", "Note"]), CellValue::String("checked".into()));
    assert_eq!(number(&db, ["North", "Y1", "Budget", "Load"]), 1.0);
    assert_eq!(number(&db, ["North", "Y2", "Actual", "Load"]), 30.0);
    assert_eq!(number(&db, ["All Stations", "Y1", "Actual", "Load"]), 41.0);
}

/// `Clear` empties the cells copied to first; `Factor` scales the numbers;
/// `Add` adds them to what is there.
#[test]
fn a_slice_copy_clears_scales_and_adds() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    fill(&db);
    let code =
        "n = CubeSliceCopy('Plan', 'Plan', 'Clear, Factor=1.5', 'Year', 'Y1', 'Y2', 'Version', 'Actual', 'Budget');";
    assert_eq!(run(&db, dir.path(), &prolog("p", code)).status, Status::CompletedSuccessfully);
    assert_eq!(number(&db, ["North", "Y2", "Budget", "Load"]), 15.0);
    assert_eq!(number(&db, ["South", "Y2", "Budget", "Load"]), 30.0);
    assert_eq!(number(&db, ["East", "Y2", "Budget", "Load"]), 0.0);
    let code = "n = CubeSliceCopy('Plan', 'Plan', 'add', 'Year', 'Y1', 'Y2', 'Version', 'Actual', 'Budget');";
    assert_eq!(run(&db, dir.path(), &prolog("p", code)).status, Status::CompletedSuccessfully);
    assert_eq!(number(&db, ["North", "Y2", "Budget", "Load"]), 25.0);
    assert_eq!(cell(&db, ["South", "Y2", "Budget", "Note"]), CellValue::String("checked".into()));
}

/// Years rolled forward together: each is read as it was before the copy
/// (Y2 takes Y1's cells and Y3 those Y2 had).
#[test]
fn a_slice_copied_onto_its_own_source_is_read_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    fill(&db);
    let code = "n = CubeSliceCopy('Plan', 'Plan', 'Clear', 'Year', 'Y1', 'Y2', 'Year', 'Y2', 'Y3');";
    assert_eq!(run(&db, dir.path(), &prolog("p", code)).status, Status::CompletedSuccessfully);
    assert_eq!(number(&db, ["North", "Y2", "Actual", "Load"]), 10.0);
    assert_eq!(number(&db, ["North", "Y3", "Actual", "Load"]), 30.0);
    assert_eq!(number(&db, ["East", "Y3", "Budget", "Load"]), 7.0);
    assert_eq!(number(&db, ["East", "Y2", "Budget", "Load"]), 0.0);
    assert_eq!(number(&db, ["North", "Y2", "Budget", "Load"]), 1.0);
}

/// A cell a rule gives takes nothing; elements that are not leaves of one
/// type, a dimension the cube does not have and an unknown option are
/// minor errors and nothing is copied.
#[test]
fn a_slice_copy_leaves_rule_cells_and_refuses_what_is_no_slice() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    fill(&db);
    db.execute(vec![Op::SetRules {
        cube: "Plan".into(),
        rules: Some("['South', 'Y2', 'Budget', 'Load'] = N: 99;\n".into()),
    }])
    .unwrap();
    let code = "n = CubeSliceCopy('Plan', 'Plan', '', 'Year', 'Y1', 'Y2', 'Version', 'Actual', 'Budget');
CellPutS(NumberToString(n), 'Plan', 'North', 'Y1', 'Actual', 'Note');";
    assert_eq!(run(&db, dir.path(), &prolog("p", code)).status, Status::CompletedSuccessfully);
    assert_eq!(note(&db), "2");
    assert_eq!(number(&db, ["South", "Y2", "Budget", "Load"]), 99.0);
    assert_eq!(number(&db, ["North", "Y2", "Budget", "Load"]), 10.0);
    for code in [
        "n = CubeSliceCopy('Plan', 'Plan', '', 'Station', 'All Stations', 'North');",
        "n = CubeSliceCopy('Plan', 'Plan', '', 'Measure', 'Load', 'Note');",
        "n = CubeSliceCopy('Plan', 'Plan', '', 'Depot', 'Y1', 'Y2');",
        "n = CubeSliceCopy('Plan', 'Plan', 'Faster', 'Year', 'Y1', 'Y2');",
        "n = CubeSliceCopy('Plan', 'Plan', '', 'Year', 'Y1', 'Y3', 'Year', 'Y2', 'Y3');",
    ] {
        assert_eq!(run(&db, dir.path(), &prolog("p", code)).status, Status::HasMinorErrors, "{code}");
    }
    assert_eq!(number(&db, ["North", "Y3", "Actual", "Load"]), 0.0);
}
