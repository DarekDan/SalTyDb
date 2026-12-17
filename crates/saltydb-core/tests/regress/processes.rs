//! Processes inside the engine: rights, files, called processes, chores,
//! limits, what a failing run undoes, and building a whole model.

use saltydb_core::name_prefix;

use saltydb_core::Op;
use saltydb_ti::{
    execute_chore, execute_definition, Chore, ChoreTask, DataSource, ParamValue, Parameter, SourceValue, Status,
    VarKind, Variable,
};

use crate::*;

fn store(db: &Database, p: Process) {
    db.execute(vec![Op::SetProcess { process: p }]).unwrap();
}

fn named(name: &str, code: &str) -> Process {
    let mut p = prolog(code);
    p.name = name.into();
    p
}

fn param(name: &str, value: ParamValue) -> Parameter {
    let kind = if matches!(value, ParamValue::Number(_)) { VarKind::Numeric } else { VarKind::String };
    Parameter { name: name.into(), prompt: String::new(), value, kind }
}

fn text_source(file: &str) -> DataSource {
    DataSource {
        kind: "ASCII".into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text(file.into())),
            ("asciiDelimiterType".into(), SourceValue::Text("Character".into())),
        ],
    }
}

fn var(name: &str, kind: VarKind, position: i32) -> Variable {
    Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 }
}

fn lines(o: &ti::Outcome) -> Vec<String> {
    o.log.as_ref().map(|l| l.lines.clone()).unwrap_or_default()
}

/// A whole model built in one run: dimension, totals, attributes, cube,
/// rules, cells, subset and view, read back by the run that built it.
#[test]
fn a_model_built_in_one_run() {
    let db = open();
    let mut p = prolog(
        "DimensionCreate('P'); DimensionElementInsert('P','','T','C');\n\
         i = 1; WHILE(i <= 5); n = 'p' | NumberToString(i); DimensionElementInsert('P','',n,'N');\n\
         DimensionElementComponentAdd('P','T',n,i); i = i + 1; END;\n\
         DimensionCreate('Q'); DimensionElementInsert('Q','','v','N'); DimensionElementInsert('Q','','w','N');",
    );
    p.epilog = "CubeCreate('K','P','Q'); i = 1;\n\
         WHILE(i <= 5); CellPutN(10, 'K', 'p' | NumberToString(i), 'v'); i = i + 1; END;\n\
         CubeRuleAppend('K', '[''w''] = N: [''v''] + 1;', 1);\n\
         IF(CellGetN('K','T','v') <> 150 % CellGetN('K','T','w') <> 165); ProcessError; ENDIF;"
        .into();
    let o = run(&db, &p);
    assert_eq!(o.status, Status::CompletedSuccessfully, "{:?}", lines(&o));
    // 10 x (1 + 2 + 3 + 4 + 5); 11 x 15
    assert_eq!((num(&db, "K", &["T", "v"]), num(&db, "K", &["T", "w"])), (150.0, 165.0));
}

/// A run that fails at its very end leaves no object it made.
#[test]
fn a_failing_run_leaves_no_object() {
    let db = small();
    let mut p = prolog("DimensionCreate('New'); DimensionElementInsert('New','','x','N');");
    p.epilog = "CubeCreate('NewC','New','M'); SubsetCreate('A','S'); ViewCreate('C','V'); CellPutN(1,'C','a','v'); ProcessError;".into();
    assert_eq!(run(&db, &p).status, Status::Aborted);
    let m = db.model();
    assert!(m.dimension("New").is_err() && m.cube("NewC").is_err());
    assert!(m.dimension("A").unwrap().hierarchy("A").unwrap().subset("S").is_none());
    assert!(m.view(m.cube("C").unwrap(), "V").is_err());
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
}

/// Security functions need the right to them: without it the run ends in
/// error and nobody is added.
#[test]
fn security_functions_need_their_right() {
    let db = small();
    let e = ti::Env { security_access: false, ..env(db.dir.path()) };
    for code in ["AddClient('eve');", "AddGroup('Gang');"] {
        let o = execute_definition(&db.db, &prolog(code), &[], &e).unwrap();
        assert_ne!(o.status, Status::CompletedSuccessfully, "{code}");
    }
    assert!(db.model().user("eve").is_none());
    // A process that has the right itself may.
    let mut p = prolog("AddClient('eve');");
    p.has_security_access = true;
    let o = execute_definition(&db.db, &p, &[], &env(db.dir.path())).unwrap();
    assert_eq!(o.status, Status::CompletedSuccessfully, "{:?}", lines(&o));
    assert!(db.model().user("eve").is_some());
}

/// A process that calls itself stops at the depth allowed, without taking
/// the server's stack.
#[test]
fn a_process_that_calls_itself_stops() {
    let db = small();
    store(&db, named("Self", "CellIncrementN(1, 'C', 'a', 'v'); r = ExecuteProcess('Self');"));
    run(&db, &named("Start", "r = ExecuteProcess('Self');"));
    let times = num(&db, "C", &["a", "v"]);
    assert!((2.0..=16.0).contains(&times), "{times}");
}

/// Two processes that call each other stop too.
#[test]
fn processes_that_call_each_other_stop() {
    let db = small();
    store(&db, named("Ping", "CellIncrementN(1, 'C', 'a', 'v'); r = ExecuteProcess('Pong');"));
    store(&db, named("Pong", "CellIncrementN(1, 'C', 'b', 'v'); r = ExecuteProcess('Ping');"));
    run(&db, &named("Start", "r = ExecuteProcess('Ping');"));
    let (ping, pong) = (num(&db, "C", &["a", "v"]), num(&db, "C", &["b", "v"]));
    assert!(ping >= 1.0 && (ping - pong).abs() <= 1.0 && ping + pong <= 16.0, "{ping} and {pong}");
}

/// A called process changes a dimension; the caller sees it once it is back.
#[test]
fn a_caller_sees_what_the_called_process_built() {
    let db = small();
    store(&db, named("Grow", "DimensionElementInsert('A','','d','N'); DimensionElementComponentAdd('A','Tot','d',5);"));
    run_ok(
        &db,
        "r = ExecuteProcess('Grow'); CellPutN(2, 'C', 'd', 'v');\nIF(r <> ProcessExitNormal() % CellGetN('C','Tot','v') <> 10); ProcessError; ENDIF;",
    );
    assert_eq!(num(&db, "C", &["Tot", "v"]), 10.0);
}

/// Globals are shared down and up through two levels of calls.
#[test]
fn globals_pass_through_two_levels() {
    let db = small();
    store(&db, named("Leaf", "NumericGlobalVariable('zN'); zN = zN * 10;"));
    store(&db, named("Mid", "NumericGlobalVariable('zN'); zN = zN + 1; r = ExecuteProcess('Leaf');"));
    run_ok(&db, "NumericGlobalVariable('zN'); zN = 4; r = ExecuteProcess('Mid'); CellPutN(zN, 'C', 'a', 'v');");
    // (4 + 1) x 10
    assert_eq!(num(&db, "C", &["a", "v"]), 50.0);
}

/// Local variables of one name are each process's own.
#[test]
fn locals_are_each_processs_own() {
    let db = small();
    store(&db, named("Other", "x = 99; s = 'other';"));
    run_ok(
        &db,
        "x = 1; s = 'mine'; r = ExecuteProcess('Other'); CellPutN(x, 'C', 'a', 'v'); CellPutS(s, 'C', 'a', 's');",
    );
    assert_eq!((num(&db, "C", &["a", "v"]), text(&db, "C", &["a", "s"])), (1.0, "mine".into()));
}

/// The caller rolls back what a called process wrote before it; what an
/// earlier run committed stays.
#[test]
fn a_rollback_undoes_the_called_processes_writes() {
    let db = small();
    put(&db, "C", &["b", "v"], 7.0);
    store(&db, named("W", "CellPutN(1, 'C', 'a', 'v'); CellPutN(0, 'C', 'b', 'v');"));
    let o = run(&db, &prolog("r = ExecuteProcess('W'); ProcessRollback;"));
    assert_eq!(o.status, Status::RollbackCalled);
    assert_eq!((num(&db, "C", &["a", "v"]), num(&db, "C", &["b", "v"])), (0.0, 7.0));
}

/// The errors of a called process are in its own log, named after it.
#[test]
fn a_called_processs_errors_are_in_its_own_log() {
    let db = small();
    store(&db, named("Bad", "x = 1;\nCellPutN(1, 'C', 'ghost', 'v');"));
    let o = run(&db, &prolog("y = 2;\nr = ExecuteProcess('Bad');"));
    assert_eq!(o.child_logs.len(), 1);
    assert_eq!(o.child_logs[0].process, "Bad");
    assert!(o.child_logs[0].lines[0].starts_with("Error: Prolog procedure line (2):"), "{:?}", o.child_logs[0].lines);
}

/// A process is compiled before it runs: an error in its Epilog means that
/// nothing of its Prolog happens.
#[test]
fn nothing_runs_when_one_procedure_does_not_compile() {
    let db = small();
    let mut p = prolog("CellPutN(1, 'C', 'a', 'v');");
    p.epilog = "x = ;".into();
    assert_eq!(run(&db, &p).status, Status::Aborted);
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
    let e = ti::check(&p).unwrap();
    assert_eq!((e.procedure.as_str(), e.line), ("Epilog", 1));
}

/// A variable of the data source may not be assigned the other type.
#[test]
fn source_variables_keep_their_type() {
    let mut p = prolog("");
    p.variables = vec![var("vN", VarKind::Numeric, 1)];
    p.data = "vN = 'text';".into();
    assert_eq!(ti::check(&p).unwrap().procedure.as_str(), "Data");
}

/// A text source with a byte order mark, Unix and Windows line ends, no
/// line end at the end of the file, and letters beyond ASCII.
#[test]
fn a_text_file_of_mixed_line_ends_and_a_byte_order_mark() {
    let db = small();
    std::fs::write(db.dir.path().join("in.csv"), "\u{feff}a,1\nb,2\r\nc,3").unwrap();
    let mut p = prolog("d = '';");
    p.data_source = text_source("in.csv");
    p.variables = vec![var("vA", VarKind::String, 1), var("vN", VarKind::Numeric, 2)];
    p.data = "CellPutN(vN, 'C', vA, 'v');".into();
    let o = run(&db, &p);
    assert_eq!(o.status, Status::CompletedSuccessfully, "{:?}", lines(&o));
    assert_eq!(["a", "b", "c"].map(|e| num(&db, "C", &[e, "v"])), [1.0, 2.0, 3.0]);
}

/// Letters beyond ASCII are read from a file and written to one as they are.
#[test]
fn files_keep_letters_beyond_ascii() {
    let db = small();
    std::fs::write(db.dir.path().join("u.csv"), "a,Žluťoučký kůň 漢字\n").unwrap();
    let mut p = prolog("");
    p.data_source = text_source("u.csv");
    p.variables = vec![var("vA", VarKind::String, 1), var("vT", VarKind::String, 2)];
    p.data = "CellPutS(vT, 'C', vA, 's'); ASCIIOutput('out.txt', vT);".into();
    assert_eq!(run(&db, &p).status, Status::CompletedSuccessfully);
    assert_eq!(text(&db, "C", &["a", "s"]), "Žluťoučký kůň 漢字");
    assert!(std::fs::read_to_string(db.dir.path().join("out.txt")).unwrap().contains("Žluťoučký kůň 漢字"));
}

/// A source file that is not there: what the Prolog wrote is undone.
#[test]
fn a_file_that_is_not_there_aborts_before_any_record() {
    let db = small();
    let mut p = prolog("CellPutN(1, 'C', 'a', 'v');");
    p.data_source = text_source("none.csv");
    p.variables = vec![var("vA", VarKind::String, 1)];
    p.data = "x = 1;".into();
    let o = run(&db, &p);
    assert_eq!(o.status, Status::Aborted);
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0, "what the Prolog wrote is undone");
}

/// The log holds as many minor errors as `MinorErrorLogMax` says, and the
/// run goes on past it: 1,200 bad records, 1,200 counted, the good one at
/// the end written.
#[test]
fn a_run_goes_on_past_the_most_errors_logged() {
    let db = small();
    let mut file = "nope,1\n".repeat(1200);
    file.push_str("a,5\n");
    std::fs::write(db.dir.path().join("bad.csv"), file).unwrap();
    let mut p = prolog("MinorErrorLogMax = 10;");
    p.data_source = text_source("bad.csv");
    p.variables = vec![var("vA", VarKind::String, 1), var("vN", VarKind::Numeric, 2)];
    p.data = "CellPutN(vN, 'C', vA, 'v');".into();
    let o = run(&db, &p);
    assert_eq!(o.status, Status::HasMinorErrors);
    assert!(lines(&o).len() <= 11, "{}", lines(&o).len());
    assert_eq!(num(&db, "C", &["a", "v"]), 5.0);
}

/// A loop without end is stopped by a cancel, and its writes are undone.
#[test]
fn an_endless_loop_is_cancelled() {
    use saltydb_core::cancel::{self, Token};
    let db = small();
    let token = Token::new();
    let (inner, stop) = (db.db.clone(), token.clone());
    let dir = db.dir.path().to_path_buf();
    let worker = std::thread::spawn(move || {
        cancel::install(Some(stop));
        let p = prolog("CellPutN(1, 'C', 'a', 'v'); x = 1; WHILE(x = 1); y = 2; END;");
        execute_definition(&inner, &p, &[], &env(&dir)).map(|o| o.status)
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    token.cancel();
    assert!(worker.join().unwrap().is_err());
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
}

/// Parameters given by name in any case, defaults for the others, unknown
/// ones refused.
#[test]
fn parameters_by_name() {
    let db = small();
    let mut p = prolog("CellPutN(pN, 'C', pE, 'v');");
    p.parameters = vec![param("pN", ParamValue::Number(3.0)), param("pE", ParamValue::Text("b".into()))];
    let e = env(db.dir.path());
    execute_definition(&db.db, &p, &[("PN".into(), ParamValue::Number(8.0))], &e).unwrap();
    assert_eq!(num(&db, "C", &["b", "v"]), 8.0);
    execute_definition(&db.db, &p, &[("pE".into(), ParamValue::Text("c".into()))], &e).unwrap();
    assert_eq!(num(&db, "C", &["c", "v"]), 3.0);
}

/// A process reads a cube through its rules and writes what they give into
/// another cube, cell by cell of a view.
#[test]
fn a_view_of_rules_copied_into_another_cube() {
    let db = small();
    cube(&db, "D", &["A", "M"]);
    rules(&db, "C", "['w'] = N: ['v'] * 3;");
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "C", &["c", "v"], 2.0);
    let mut p = prolog("ViewCreate('C', 'zV', 1);");
    p.data_source = DataSource {
        kind: concat!(name_prefix!(), "CubeView").into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text("C".into())),
            ("view".into(), SourceValue::Text("zV".into())),
        ],
    };
    p.variables = vec![var("vA", VarKind::String, 1), var("vM", VarKind::String, 2), var("vV", VarKind::Numeric, 3)];
    p.data = "CellPutN(vV, 'D', vA, vM);".into();
    let o = run(&db, &p);
    assert_eq!(o.status, Status::CompletedSuccessfully, "{:?}", lines(&o));
    // v: 1 - 2; w: 3 - 6
    assert_eq!((num(&db, "D", &["Tot", "v"]), num(&db, "D", &["Tot", "w"])), (-1.0, -3.0));
}

/// Copying a cube onto itself shifted by one element reads what was there
/// before the run's writes.
#[test]
fn a_view_is_read_as_it_was_when_the_source_opened() {
    let db = small();
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "C", &["b", "v"], 2.0);
    let mut p = prolog("ViewCreate('C', 'zV', 1);");
    p.data_source = DataSource {
        kind: concat!(name_prefix!(), "CubeView").into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text("C".into())),
            ("view".into(), SourceValue::Text("zV".into())),
        ],
    };
    p.variables = vec![var("vA", VarKind::String, 1), var("vM", VarKind::String, 2), var("vV", VarKind::Numeric, 3)];
    p.data = "CellPutN(vV, 'C', DIMNM('A', DIMIX('A', vA) + 1), 'v');".into();
    assert_eq!(run(&db, &p).status, Status::CompletedSuccessfully);
    assert_eq!(["a", "b", "c"].map(|e| num(&db, "C", &[e, "v"])), [1.0, 1.0, 2.0]);
}

/// An element put back after every element of its dimension was deleted in
/// one procedure keeps its cells (how dimensions are rebuilt).
#[test]
fn a_dimension_rebuilt_in_a_run_keeps_its_cells() {
    let db = small();
    put(&db, "C", &["a", "v"], 4.0);
    put(&db, "C", &["b", "v"], 6.0);
    run_ok(
        &db,
        "DimensionDeleteAllElements('A'); DimensionElementInsert('A','','Tot','C'); DimensionElementInsert('A','','b','N'); DimensionElementComponentAdd('A','Tot','b',1);",
    );
    assert_eq!(num(&db, "C", &["Tot", "v"]), 6.0);
}

/// The same for one element deleted and inserted again.
#[test]
fn an_element_deleted_and_inserted_in_one_procedure_keeps_its_cells() {
    let db = small();
    put(&db, "C", &["a", "v"], 4.0);
    run_ok(&db, "DimensionElementDelete('A','a'); DimensionElementInsert('A','','a','N'); DimensionElementComponentAdd('A','Tot','a',1);");
    assert_eq!(num(&db, "C", &["Tot", "v"]), 4.0);
}

/// What a rebuilt dimension keeps of the elements put back: numbers, text
/// at totals, attribute values (numbers and attributes checked on the
/// reference server); those not put back are gone with theirs, in every
/// cube, when they are made again later; one put back as another type
/// starts empty.
#[test]
fn a_rebuilt_dimension_keeps_what_belongs_to_its_elements() {
    let db = small();
    cube(&db, "Other", &["M", "A"]);
    for (e, v) in [("a", 4.0), ("b", 6.0), ("c", 9.0)] {
        put(&db, "C", &[e, "v"], v);
        put(&db, "Other", &["w", e], v * 10.0);
    }
    put_s(&db, "C", &["Tot", "s"], "at the top");
    put_s(&db, "C", &["b", "s"], "below");
    run_ok(&db, "AttrInsert('A','','Note','S');");
    run_ok(&db, "AttrPutS('kept','A','b','Note'); AttrPutS('gone','A','c','Note');");
    run_ok(
        &db,
        "DimensionDeleteAllElements('A'); DimensionElementInsert('A','','b','N'); DimensionElementInsert('A','','Tot','C'); \
         DimensionElementInsert('A','','a','N'); DimensionElementInsert('A','','d','N'); \
         DimensionElementComponentAdd('A','Tot','a',1); DimensionElementComponentAdd('A','Tot','b',1);",
    );
    // a 4 + b 6; Other: 40 + 60.
    assert_eq!((num(&db, "C", &["Tot", "v"]), num(&db, "Other", &["w", "Tot"])), (10.0, 100.0));
    assert_eq!((text(&db, "C", &["Tot", "s"]), text(&db, "C", &["b", "s"])), ("at the top".into(), "below".into()));
    let order: Vec<String> = {
        let m = db.model();
        let d = m.dimension("A").unwrap();
        d.default_hierarchy().unwrap().members().map(|e| d.element_name(e).to_string()).collect()
    };
    assert_eq!(order, ["b", "Tot", "a", "d"]);
    let note = |e: &str| {
        let m = db.model();
        let d = m.dimension("A").unwrap();
        d.find_in(d.default_hierarchy().unwrap(), e).and_then(|id| d.attribute_value("Note", id).cloned()).is_some()
    };
    assert!(note("b"));
    // c was not put back: it is a new element when it is made again.
    run_ok(&db, "DimensionElementInsert('A','','c','N');");
    assert_eq!((num(&db, "C", &["c", "v"]), num(&db, "Other", &["w", "c"])), (0.0, 0.0));
    assert!(!note("c"));
    // Put back as a total: a new element.
    run_ok(
        &db,
        "DimensionElementDelete('A','a'); DimensionElementInsert('A','','a','C'); \
         DimensionElementInsert('A','','a1','N'); DimensionElementComponentAdd('A','a','a1',1);",
    );
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
    // And as text.
    run_ok(&db, "DimensionElementDelete('A','b'); DimensionElementInsert('A','','b','S');");
    assert_eq!((text(&db, "C", &["b", "s"]), num(&db, "Other", &["w", "Tot"])), (String::new(), 0.0));
}

/// `PublishView` and `PublishSubset`, as they end on the reference server.
#[test]
fn private_views_and_subsets_are_published() {
    use saltydb_core::view::{View, ViewKind};
    let db = small();
    let private = |name: &str| {
        let mdx = "SELECT {[A].[A].[a]} ON 0 FROM [C]".to_string();
        let view = View { name: name.into(), kind: ViewKind::Mdx { mdx } };
        db.execute(vec![Op::CreatePrivateView { user: "admin".into(), cube: "C".into(), view }]).unwrap();
    };
    let subset = || {
        db.execute(vec![Op::CreatePrivateSubset {
            user: "admin".into(),
            dimension: "A".into(),
            hierarchy: "A".into(),
            name: "ps".into(),
            expression: None,
            elements: vec!["a".into()],
        }])
        .unwrap();
    };
    let aborts = |code: &str, says: &str| {
        let o = run(&db, &prolog(code));
        let lines = o.log.map(|l| l.lines).unwrap_or_default();
        assert_eq!(o.status, ti::Status::Aborted, "{code}: {lines:?}");
        assert!(lines.iter().any(|l| l.contains(says)), "{code}: {lines:?}");
    };
    private("pv");
    run_ok(&db, "PublishView('C', 'pv', 1, 1);");
    // The private one is no more.
    aborts("PublishView('C', 'pv', 1, 1);", "View \"pv\" in cube \"C\" not found");
    aborts("PublishView('C', 'pv', 0, 0);", "View \"pv\" already exists");
    private("pv2");
    run_ok(&db, "PublishView('C', 'pv2', 0, 0);");
    aborts("PublishView('C', 'pv2', 0, 0);", "View \"pv2\" already exists");
    subset();
    run_ok(&db, "PublishSubset('A', 'ps', 0);");
    aborts("PublishSubset('A', 'ps', 0);", "Subset \"ps\" not found in dimension \"A\"");
    subset();
    run_ok(&db, "PublishSubset('A', 'ps', 1);");
    let m = db.model();
    assert!(m.dimension("A").unwrap().hierarchy("A").unwrap().subset("ps").is_some());
    assert!(m.view(m.cube("C").unwrap(), "pv2").is_ok());
}

/// A process that is rolled back after it rebuilt a dimension leaves it as
/// it was.
#[test]
fn a_rebuild_rolled_back_leaves_the_dimension() {
    let db = small();
    put(&db, "C", &["c", "v"], 9.0);
    let mut p = prolog("DimensionDeleteAllElements('A'); DimensionElementInsert('A','','a','N');");
    p.epilog = "ProcessRollback;".into();
    run(&db, &p);
    // c counts -1.
    assert_eq!(num(&db, "C", &["Tot", "v"]), -9.0);
}

/// A chore's tasks run in order, each committed by itself; one that fails
/// does not stop the next; a process that is gone is reported.
#[test]
fn a_chore_runs_every_task() {
    let db = small();
    store(&db, named("One", "CellPutN(1, 'C', 'a', 'v');"));
    store(&db, named("Fails", "CellPutN(2, 'C', 'b', 'v'); ProcessRollback;"));
    store(&db, named("Last", "CellPutN(CellGetN('C','a','v') + pN, 'C', 'c', 'v');"));
    {
        let mut p = named("Last", "CellPutN(CellGetN('C','a','v') + pN, 'C', 'c', 'v');");
        p.parameters = vec![param("pN", ParamValue::Number(0.0))];
        store(&db, p);
    }
    let task = |p: &str, parameters: Vec<(String, ParamValue)>| ChoreTask { process: p.into(), parameters };
    let mut chore = Chore::new("zChore", 0);
    chore.tasks = vec![
        task("One", vec![]),
        task("Fails", vec![]),
        task("Gone", vec![]),
        task("Last", vec![("pn".into(), ParamValue::Number(5.0)), ("pUnknown".into(), ParamValue::Number(1.0))]),
    ];
    let out = execute_chore(&db.db, &chore, &env(db.dir.path())).unwrap();
    assert_eq!(out.iter().map(saltydb_ti::TaskOutcome::failed).collect::<Vec<_>>(), [false, true, true, false]);
    assert!(out[2].outcome.is_none());
    assert_eq!(["a", "b", "c"].map(|e| num(&db, "C", &[e, "v"])), [1.0, 0.0, 6.0]);
}

/// A chore of a process that does not exist is refused.
#[test]
fn a_chore_names_processes_that_exist() {
    let db = small();
    let mut chore = Chore::new("zChore", 0);
    chore.tasks = vec![ChoreTask { process: "Nope".into(), parameters: vec![] }];
    refused(db.execute(vec![Op::SetChore { chore }]));
}

/// Two runs increment one cell at the same time: nothing is lost.
#[test]
fn increments_of_runs_beside_each_other() {
    let db = small();
    let runs: Vec<_> = (0..4)
        .map(|_| {
            let (inner, dir) = (db.db.clone(), db.dir.path().to_path_buf());
            std::thread::spawn(move || {
                let p = prolog("i = 0; WHILE(i < 25); CellIncrementN(1, 'C', 'a', 'v'); i = i + 1; END;");
                execute_definition(&inner, &p, &[], &env(&dir)).unwrap().status
            })
        })
        .collect();
    for r in runs {
        assert_eq!(r.join().unwrap(), Status::CompletedSuccessfully);
    }
    assert_eq!(num(&db, "C", &["a", "v"]), 100.0);
}

/// Text put together in a loop stays what it is at its longest: 2,000
/// characters, and a cell refuses what is longer than it holds.
#[test]
fn long_text_in_a_loop_and_into_a_cell() {
    let db = small();
    run_ok(&db, "s = ''; i = 0; WHILE(i < 2000); s = s | 'x'; i = i + 1; END; CellPutS(s, 'C', 'a', 's');");
    assert_eq!(text(&db, "C", &["a", "s"]).len(), 2000);
    let o = run(&db, &prolog("CellPutS(FILL('y', 70000), 'C', 'b', 's'); CellPutN(1, 'C', 'b', 'v');"));
    assert_eq!(o.status, Status::HasMinorErrors);
    assert_eq!((text(&db, "C", &["b", "s"]), num(&db, "C", &["b", "v"])), (String::new(), 1.0));
}

/// `WildcardFileSearch` walks the files in order and ends with nothing.
#[test]
fn files_are_walked_in_order() {
    let db = small();
    for f in ["z_b.txt", "z_a.txt", "z_c.csv"] {
        std::fs::write(db.dir.path().join(f), "x").unwrap();
    }
    run_ok(
        &db,
        "f = WildcardFileSearch('z_*.txt', ''); o = '';\nWHILE(f @<> ''); o = o | f | ';'; f = WildcardFileSearch('z_*.txt', f); END;\nCellPutS(o, 'C', 'a', 's');",
    );
    assert_eq!(text(&db, "C", &["a", "s"]), "z_a.txt;z_b.txt;");
}

/// A process name is found whatever its case; one that is replaced runs as
/// the new one.
#[test]
fn a_replaced_process_runs_as_the_new_one() {
    let db = small();
    store(&db, named("Job", "CellPutN(1, 'C', 'a', 'v');"));
    store(&db, named("JOB", "CellPutN(2, 'C', 'a', 'v');"));
    assert_eq!(db.model().processes().count(), 1);
    ti::execute(&db.db, "job", &[], &env(db.dir.path())).unwrap();
    assert_eq!(num(&db, "C", &["a", "v"]), 2.0);
    assert!(ti::execute(&db.db, "none", &[], &env(db.dir.path())).is_err());
}

fn order(db: &Database, dim: &str) -> String {
    let m = db.model();
    let d = m.dimension(dim).unwrap();
    let h = d.default_hierarchy().unwrap();
    h.members().map(|e| d.element_name(e).to_string()).collect::<Vec<_>>().join(" ")
}

/// An element goes before the one it is inserted at, wherever that went
/// itself; one that is not there puts it last. Each order is the reference
/// server's.
#[test]
fn elements_inserted_before_others() {
    let db = open();
    dim(&db, "A", "Tot:C a b", "Tot>a Tot>b");
    for (code, expect) in [
        ("DimensionElementInsert('A', 'b', 'x1', 'N');", "Tot a x1 b"),
        ("DimensionElementInsert('A', 'a', 'x2', 'N');", "Tot x2 a x1 b"),
        ("DimensionElementInsert('A', '', 'x3', 'N');", "Tot x2 a x1 b x3"),
        ("DimensionElementInsert('A', 'nope', 'x4', 'N');", "Tot x2 a x1 b x3 x4"),
        ("DimensionElementInsert('A', 'Tot', 'x5', 'N');", "x5 Tot x2 a x1 b x3 x4"),
        // One that is there already stays where it is.
        ("DimensionElementInsert('A', 'b', 'a', 'N');", "x5 Tot x2 a x1 b x3 x4"),
        (
            "DimensionElementInsert('A','a','y1','N');DimensionElementInsert('A','a','y2','N');
             DimensionElementInsert('A','y1','y3','C');DimensionElementInsert('A','y3','y4','S');",
            "x5 Tot x2 y4 y3 y1 y2 a x1 b x3 x4",
        ),
        ("DimensionElementInsertDirect('A', 'a', 'z1', 'N');", "x5 Tot x2 y4 y3 y1 y2 z1 a x1 b x3 x4"),
        ("HierarchyElementInsert('A', 'A', 'b', 'z2', 'N');", "x5 Tot x2 y4 y3 y1 y2 z1 a x1 z2 b x3 x4"),
        // A child that is not there is made, before its parent.
        ("DimensionElementComponentAdd('A', 'Tot', 'new', 1);", "x5 new Tot x2 y4 y3 y1 y2 z1 a x1 z2 b x3 x4"),
    ] {
        run_ok(&db, code);
        assert_eq!(order(&db, "A"), expect, "{code}");
    }
    let db = db.reopen();
    assert_eq!(order(&db, "A"), "x5 new Tot x2 y4 y3 y1 y2 z1 a x1 z2 b x3 x4");
    let m = db.model();
    let d = m.dimension("A").unwrap();
    let h = d.default_hierarchy().unwrap();
    let names = |e: &str| -> Vec<String> {
        h.children(d.find_in(h, e).unwrap()).iter().map(|(c, _)| d.element_name(*c).to_string()).collect()
    };
    assert_eq!(names("Tot"), ["a", "b", "new"]);
}

/// Many elements, each before the one put in before it.
#[test]
fn many_elements_inserted_before_others() {
    let db = open();
    dim(&db, "A", "e0", "");
    run_ok(
        &db,
        "i = 1;
         WHILE(i <= 3000);
           DimensionElementInsert('A', 'e' | NumberToString(i - 1), 'e' | NumberToString(i), 'N');
           i = i + 1;
         END;",
    );
    let expect: Vec<String> = (0..=3000).rev().map(|i| format!("e{i}")).collect();
    assert_eq!(order(&db, "A"), expect.join(" "));
}

/// An attribute goes after the one it is inserted at, first where none is
/// named; one that is not there stops the process.
#[test]
fn attributes_inserted_after_others() {
    let db = open();
    dim(&db, "A", "a", "");
    for (after, name, expect) in
        [("", "A1", "A1"), ("", "A2", "A2 A1"), ("A1", "A0", "A2 A1 A0"), ("A2", "A3", "A2 A3 A1 A0")]
    {
        run_ok(&db, &format!("AttrInsert('A', '{after}', '{name}', 'S');"));
        assert_eq!(order(&db, "}ElementAttributes_A"), expect);
    }
    run_ok(&db, "AttrPutS('x', 'A', 'a', 'A3');");
    let out = run(&db, &prolog("AttrInsert('A', 'nope', 'A4', 'S');"));
    assert_eq!(out.status, ti::Status::Aborted);
    let db = db.reopen();
    assert_eq!(order(&db, "}ElementAttributes_A"), "A2 A3 A1 A0");
    run_ok(&db, "IF(ATTRS('A', 'a', 'A3') @<> 'x'); ProcessError; ENDIF;");
}

/// A place in a subset: 0 is its end; before the first and past the end
/// there is none.
#[test]
fn places_in_a_subset() {
    let db = open();
    dim(&db, "A", "Tot:C a b", "Tot>a Tot>b");
    run_ok(
        &db,
        "SubsetCreate('A', 'S'); SubsetElementInsert('A', 'S', 'a', 1); SubsetElementInsert('A', 'S', 'b', 2);",
    );
    let place = |place: i32| run(&db, &prolog(&format!("SubsetElementInsert('A', 'S', 'Tot', {place});"))).status;
    let held = || {
        let m = db.model();
        m.dimension("A").unwrap().default_hierarchy().unwrap().subset("S").unwrap().elements.join(" ")
    };
    for (at, status, expect) in [
        (0, ti::Status::CompletedSuccessfully, "a b Tot"),
        (-1, ti::Status::Aborted, "a b Tot"),
        (99, ti::Status::Aborted, "a b Tot"),
        (1, ti::Status::CompletedSuccessfully, "Tot a b Tot"),
        (3, ti::Status::CompletedSuccessfully, "Tot a Tot b Tot"),
    ] {
        assert_eq!((place(at), held().as_str()), (status, expect), "{at}");
    }
    assert_eq!(run(&db, &prolog("SubsetCreatebyMDX('M', '{not a set');")).status, ti::Status::Aborted);
}

/// An undefined number in a process: no number, equal to none, and the
/// answer of what is worked out from it.
#[test]
fn an_undefined_number_in_a_process() {
    let db = small();
    let shown = |code: &str| {
        put(&db, "C", &["a", "v"], 1.0);
        let status = run(&db, &prolog(&format!("{code} CellPutN(IF(ISUND(x) = 1, 99, x), 'C', 'a', 'v');"))).status;
        assert_eq!(status, ti::Status::CompletedSuccessfully, "{code}");
        num(&db, "C", &["a", "v"])
    };
    for code in
        ["x = UNDEF;", "x = UNDEF() + 1;", "x = UNDEF * 0;", "x = ABS(UNDEF);", "x = MAX(UNDEF, 1);", "x = 0 / 0;"]
    {
        assert_eq!(shown(code), 99.0, "{code}");
    }
    for (code, expect) in [
        ("x = IF(UNDEF = 0, 1, 2);", 2.0),
        ("x = IF(UNDEF <> 0, 1, 2);", 1.0),
        ("x = MAX(3, UNDEF);", 3.0),
        ("x = MIN(3, UNDEF);", 3.0),
    ] {
        assert_eq!(shown(code), expect, "{code}");
    }
    for code in ["CellPutN(UNDEF, 'C', 'a', 'v');", "x = NumberToString(UNDEF);"] {
        assert_eq!(run(&db, &prolog(code)).status, ti::Status::HasMinorErrors, "{code}");
    }
}

/// Numbers and times as text.
#[test]
fn numbers_and_times_as_text() {
    let db = open();
    dim(&db, "A", "a", "");
    dim(&db, "M", "s:S", "");
    cube(&db, "C", &["A", "M"]);
    let shown = |e: &str| {
        run_ok(&db, &format!("CellPutS({e}, 'C', 'a', 's');"));
        text(&db, "C", &["a", "s"])
    };
    for (n, expect) in [
        ("1/3", "0.333333333"),
        ("-2/3", "-0.666666667"),
        ("100/3", "33.333333333"),
        ("1000000/7", "142857.142857143"),
        ("0.00000000049", "0.000000001"),
        ("0.00000000045", "0"),
        ("0.9999999996", "1"),
        ("1.0000000005", "1.000000001"),
        ("0.1234567895", "0.12345679"),
        ("1234567890123456", "1234567890123450"),
        ("0.1+0.2", "0.3"),
        ("0-5", "-5"),
    ] {
        assert_eq!(shown(&format!("NumberToString({n})")), expect, "{n}");
    }
    for (serial, expect) in [
        ("22345.6789", "2021-03-06 16:17:36"),
        ("22345.999999", "2021-03-06 23:59:59"),
        ("22345.5", "2021-03-06 12:00:00"),
        ("22345.00001158", "2021-03-06 00:00:01"),
    ] {
        assert_eq!(shown(&format!("TIMST({serial}, '\\Y-\\m-\\d \\h:\\i:\\s')")), expect, "{serial}");
    }
    assert_eq!(shown("TIMST(22345, '\\D \\M')"), "6 MAR");
}

/// `ProcessReturnCode`, declared a numeric global variable, is what the
/// last process called ended with (the reference server's answers): after
/// each call what the call returned, declared before the calls or after
/// them, in a later procedure and in a process called next; what a called
/// process assigns to it is replaced by what that process ended with. A
/// local variable of the name is the process's own, and a text global of
/// the name reads as no text. Undeclared, the name is no variable.
#[test]
fn the_return_code_of_the_last_process_called() {
    let db = small();
    for (name, code) in [
        ("RcOk", "x = 1;"),
        ("RcMinor", "ItemReject('minor');"),
        ("RcErr", "ProcessError;"),
        ("RcQuit", "ProcessQuit;"),
        ("RcBreak", "ProcessBreak;"),
        ("RcNest", "NumericGlobalVariable('ProcessReturnCode'); r = ExecuteProcess('RcErr');"),
        ("RcSaw5", "NumericGlobalVariable('ProcessReturnCode'); IF(ProcessReturnCode = 5); ProcessQuit; ENDIF;"),
        ("RcSets", "NumericGlobalVariable('ProcessReturnCode'); ProcessReturnCode = 42;"),
    ] {
        store(&db, named(name, code));
    }
    let said = |code: &str| {
        run(&db, &prolog(code));
        text(&db, "C", &["a", "s"])
    };
    let n = |v: &str| format!("NumberToString({v})");
    // After each call: what it returned, and the global.
    let mut code = "NumericGlobalVariable('ProcessReturnCode'); s = NumberToString(ProcessReturnCode);".to_string();
    for child in ["RcOk", "RcMinor", "RcErr", "RcQuit", "RcBreak", "RcNest"] {
        code +=
            &format!(" r = ExecuteProcess('{child}'); s = s | ' ' | {} | '/' | {};", n("r"), n("ProcessReturnCode"));
    }
    assert_eq!(said(&(code + " CellPutS(s, 'C', 'a', 's');")), "0 0/0 5/5 11/11 9/9 8/8 7/7");
    // Assigned, it is a variable; the next call replaces what it holds.
    assert_eq!(
        said(&format!(
            "NumericGlobalVariable('ProcessReturnCode'); ProcessReturnCode = 99; s = {}; r = ExecuteProcess('RcOk'); \
             CellPutS(s | ' ' | {}, 'C', 'a', 's');",
            n("ProcessReturnCode"),
            n("ProcessReturnCode")
        )),
        "99 0"
    );
    // Declared after the call.
    assert_eq!(
        said(&format!(
            "r = ExecuteProcess('RcMinor'); NumericGlobalVariable('ProcessReturnCode'); CellPutS({}, 'C', 'a', 's');",
            n("ProcessReturnCode")
        )),
        "5"
    );
    // The process called next reads it (it quits where it reads 5: 9).
    assert_eq!(
        said(&format!(
            "NumericGlobalVariable('ProcessReturnCode'); r = ExecuteProcess('RcMinor'); r = ExecuteProcess('RcSaw5'); \
             CellPutS({}, 'C', 'a', 's');",
            n("r")
        )),
        "9"
    );
    // What a called process assigns is replaced by what it ended with.
    assert_eq!(
        said(&format!(
            "NumericGlobalVariable('ProcessReturnCode'); r = ExecuteProcess('RcSets'); CellPutS({} | ' ' | {}, 'C', 'a', 's');",
            n("r"),
            n("ProcessReturnCode")
        )),
        "0 0"
    );
    // A local variable of the name, and a text global of it.
    assert_eq!(
        said(&format!(
            "ProcessReturnCode = 3; r = ExecuteProcess('RcMinor'); CellPutS({}, 'C', 'a', 's');",
            n("ProcessReturnCode")
        )),
        "3"
    );
    assert_eq!(
        said(
            "StringGlobalVariable('ProcessReturnCode'); r = ExecuteProcess('RcMinor'); \
             CellPutS('[' | ProcessReturnCode | ']', 'C', 'a', 's');"
        ),
        "[]"
    );
    // In a later procedure of the process.
    let mut p = prolog("NumericGlobalVariable('ProcessReturnCode'); r = ExecuteProcess('RcMinor');");
    p.epilog = "CellPutS(NumberToString(ProcessReturnCode), 'C', 'a', 's');".into();
    run(&db, &p);
    assert_eq!(text(&db, "C", &["a", "s"]), "5");
    // Undeclared: no such variable.
    let mut p = prolog("IF(ProcessReturnCode = 0); ENDIF;");
    p.name = "undeclared".into();
    assert!(saltydb_ti::check(&p).is_some_and(|e| e.message.contains("is undefined")));
}
