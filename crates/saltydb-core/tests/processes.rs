//! Process execution against a database: statuses, commit and rollback,
//! nesting, data sources and functions. The reference server's behavior for
//! these cases is captured in tests/blackbox/15_processes.json (server crate).

use saltydb_core::name_prefix;

use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::{CellValue, Database, DatabaseConfig, ElementSpec, ElementType, Op};
use saltydb_ti::{self as ti, DataSource, ParamValue, Process, SourceValue, Status, VarKind, Variable};

fn db(dir: &std::path::Path) -> Arc<Database> {
    let mut c = DatabaseConfig::in_dir("P", dir);
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let add = |d: &str, n: &str, t| Op::AddElement {
        dimension: d.into(),
        hierarchy: String::new(),
        name: n.into(),
        element_type: t,
    };
    db.execute(vec![
        Op::CreateDimension { name: "A".into() },
        add("A", "Tot", ElementType::Consolidated),
        add("A", "a1", ElementType::Numeric),
        add("A", "a2", ElementType::Numeric),
        Op::AddEdge {
            dimension: "A".into(),
            hierarchy: String::new(),
            parent: "Tot".into(),
            child: "a1".into(),
            weight: 1.0,
        },
        Op::AddEdge {
            dimension: "A".into(),
            hierarchy: String::new(),
            parent: "Tot".into(),
            child: "a2".into(),
            weight: 1.0,
        },
        Op::CreateDimension { name: "M".into() },
        add("M", "v", ElementType::Numeric),
        add("M", "s", ElementType::String),
        Op::CreateCube { name: "C".into(), dimensions: vec!["A".into(), "M".into()] },
    ])
    .unwrap();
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
        allow_commands: true,
        commands_inherit_environment: true,
        files_anywhere: true,
        refuse: None,
    }
}

fn prolog(name: &str, code: &str) -> Process {
    let mut p = Process::new(name);
    p.prolog = code.into();
    p
}

fn cell(db: &Database, a: &str, m: &str) -> CellValue {
    db.read_cell("C", &[ElementSpec::new(a), ElementSpec::new(m)]).unwrap()
}

fn run(db: &Database, dir: &std::path::Path, p: &Process) -> ti::Outcome {
    ti::execute_definition(db, p, &[], &env(dir)).unwrap()
}

#[test]
fn statuses_and_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let cases = [
        ("CellPutN(11, 'C', 'a1', 'v');\nProcessError;", Status::Aborted, 0.0),
        ("CellPutN(12, 'C', 'a1', 'v');\nProcessQuit;", Status::QuitCalled, 12.0),
        ("CellPutN(13, 'C', 'a1', 'v');\nCellPutN(1, 'C', 'nope', 'v');", Status::HasMinorErrors, 13.0),
        ("CellPutN(14, 'C', 'a1', 'v');\nProcessRollback;", Status::RollbackCalled, 13.0),
        ("CellPutN(15, 'C', 'a1', 'v');\nItemReject('r');", Status::CompletedWithMessages, 15.0),
    ];
    for (code, status, value) in cases {
        let out = run(&db, dir.path(), &prolog("p", code));
        assert_eq!(out.status, status, "{code}");
        assert_eq!(cell(&db, "a1", "v"), CellValue::Number(value), "{code}");
    }
    let out = run(&db, dir.path(), &prolog("p", "CellPutN(1, 'C', 'nope', 'v');"));
    assert_eq!(
        out.log.unwrap().lines,
        ["Error: Prolog procedure line (1): Invalid key: Dimension Name: \"A\", Element Name (Key): \"nope\""]
    );
}

#[test]
fn reads_its_own_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let p = prolog(
        "p",
        "CellPutN(5, 'C', 'a1', 'v'); CellPutN(7, 'C', 'a2', 'v');\nIF(CellGetN('C', 'Tot', 'v') <> 12); ProcessError; ENDIF;\nCellIncrementN(1, 'C', 'a1', 'v');",
    );
    assert_eq!(run(&db, dir.path(), &p).status, Status::CompletedSuccessfully);
    assert_eq!(cell(&db, "Tot", "v"), CellValue::Number(13.0));
}

#[test]
fn nested_processes_share_the_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let mut child = prolog("child", "CellPutN(pX, 'C', 'a2', 'v');\nIF(pX = 2); ProcessError; ENDIF;");
    child.parameters.push(ti::Parameter {
        name: "pX".into(),
        prompt: String::new(),
        value: ParamValue::Number(0.0),
        kind: VarKind::Numeric,
    });
    db.execute(vec![Op::SetProcess { process: child }]).unwrap();
    // A failing child returns its exit code; its writes stay.
    let p = prolog("parent", "r = ExecuteProcess('child', 'pX', 2);\nCellPutS(NumberToString(r), 'C', 'a1', 's');");
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::HasMinorErrors);
    assert_eq!(cell(&db, "a1", "s"), CellValue::String("11".into()));
    assert_eq!(cell(&db, "a2", "v"), CellValue::Number(2.0));
    assert_eq!(out.child_logs.len(), 1);
    // An aborting parent rolls back its children's writes.
    let p = prolog("parent", "r = ExecuteProcess('child', 'pX', 3);\nProcessError;");
    assert_eq!(run(&db, dir.path(), &p).status, Status::Aborted);
    assert_eq!(cell(&db, "a2", "v"), CellValue::Number(2.0));
    // A missing process aborts the caller.
    let p = prolog("parent", "CellPutN(9, 'C', 'a2', 'v');\nr = ExecuteProcess('nope');");
    assert_eq!(run(&db, dir.path(), &p).status, Status::Aborted);
    assert_eq!(cell(&db, "a2", "v"), CellValue::Number(2.0));
}

#[test]
fn deferred_dimension_changes() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let mut p =
        prolog("p", "DimensionElementInsert('A', '', 'n1', 'N');\nCellPutN(3, 'C', 'n1', 'v');\nx = DIMIX('A', 'n1');");
    p.epilog = "CellPutN(4, 'C', 'n1', 'v');".into();
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::HasMinorErrors);
    assert_eq!(cell(&db, "n1", "v"), CellValue::Number(4.0));
}

#[test]
fn text_file_source() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    std::fs::write(dir.path().join("in.csv"), "h\r\na1,5\r\n\"a2\",\"2.5\"\r\nnope,1\r\na1,bad\r\n").unwrap();
    let mut p = prolog("p", "n = 0;");
    p.data_source = DataSource {
        kind: "ASCII".into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text("in.csv".into())),
            ("asciiHeaderRecords".into(), SourceValue::Number(1.0)),
        ],
    };
    let var = |name: &str, kind, position| Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 };
    p.variables = vec![var("vA", VarKind::String, 1), var("vN", VarKind::Numeric, 2)];
    p.data = "n = n + 1;\nCellIncrementN(vN, 'C', vA, 'v');".into();
    p.epilog = "CellPutS(NumberToString(n), 'C', 'a1', 's');".into();
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::HasMinorErrors);
    assert_eq!(cell(&db, "a1", "s"), CellValue::String("3".into()));
    assert_eq!(cell(&db, "Tot", "v"), CellValue::Number(7.5));
    let log = out.log.unwrap().lines;
    assert_eq!(log[0], "\"nope\",\"1\",Data Source line (4) Error: Data procedure line (2): Invalid key: Dimension Name: \"A\", Element Name (Key): \"nope\"");
    assert_eq!(log[1], "\"a1\",\"bad\",Data Source line (5) Error: Data procedure line (0): Cannot convert field number 2, value bad to a real number.");
}

#[test]
fn subsets_and_views() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let p = prolog(
        "p",
        "SubsetCreate('A', 'zS');\nSubsetElementInsert('A', 'zS', 'a2', 1);\nSubsetElementInsert('A', 'zS', 'a1', 1);\nCellPutS(NumberToString(SubsetGetSize('A', 'zS')) | SubsetGetElementName('A', 'zS', 1), 'C', 'a1', 's');",
    );
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
    assert_eq!(cell(&db, "a1", "s"), CellValue::String("2a1".into()));
}

#[test]
fn cell_function_errors() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let p = prolog(
        "p",
        "CellPutN(5, 'C', 'a1', 'v'); CellPutS('hi', 'C', 'a1', 's');\nCellIncrementN(2.5, 'C', 'a1', 'v');\nx = CellIsUpdateable('C', 'Tot', 'v');\ny = CellGetN('C', 'zz', 'v');\nCellPutN(1, 'C', 'Tot', 'v'); CellPutN(1, 'C', 'a1', 's'); CellPutN(1, 'C', 'nope', 'v');",
    );
    let out = ti::execute_definition(&db, &p, &[], &env(dir.path()));
    let out = out.unwrap();
    assert_eq!(out.status, Status::HasMinorErrors);
    assert_eq!(
        out.log.unwrap().lines,
        [
            "Error: Prolog procedure line (4): Invalid key: Dimension Name: \"A\", Element Name (Key): \"zz\"",
            "Error: Prolog procedure line (5): Cell type is consolidated",
            "Error: Prolog procedure line (5): Cell type is string",
            "Error: Prolog procedure line (5): Invalid key: Dimension Name: \"A\", Element Name (Key): \"nope\"",
        ]
    );
}

#[test]
fn debugging_steps_breakpoints_and_timeouts() {
    use saltydb_ti::debug::{self, Breakpoint, BreakpointKind, Command, DebugStatus, HitMode};
    use saltydb_ti::Procedure;
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    db.execute(vec![Op::SetProcess { process: prolog("child", "c = 1;\nc = c + 1;") }]).unwrap();
    let mut main =
        prolog("main", "x = 5;\ns = 'a';\nr = ExecuteProcess('child');\nx = x + 1;\nCellPutN(x, 'C', 'a1', 'v');");
    main.epilog = "y = x * 2;\nz = y;".into();
    let start = |p: &Process, timeout: u64| {
        debug::start(
            db.clone(),
            p.clone(),
            Vec::new(),
            env(dir.path()),
            "d".into(),
            std::time::Duration::from_millis(timeout),
        )
    };
    let s = start(&main, 10_000);
    let st = s.snapshot();
    assert_eq!(st.status, DebugStatus::Paused);
    assert_eq!((st.stack[0].procedure, st.stack[0].line), (Procedure::Prolog, 1));
    let st = s.resume(Command::StepOver).unwrap();
    assert_eq!(st.stack[0].line, 2);
    let x = st.stack[0].variables.iter().find(|(n, _)| n == "X").unwrap();
    assert_eq!(x.1, ParamValue::Number(5.0));
    // Step into the called process, then out again.
    s.resume(Command::StepOver).unwrap();
    let st = s.resume(Command::StepIn).unwrap();
    assert_eq!((st.stack.len(), st.stack[0].process.as_str(), st.stack[1].process.as_str()), (2, "child", "main"));
    let st = s.resume(Command::StepOut).unwrap();
    assert_eq!((st.stack.len(), st.stack[0].line), (1, 4));
    let bp = |kind| Breakpoint {
        id: 0,
        enabled: true,
        hit_mode: HitMode::BreakAlways,
        hit_count: 0,
        expression: String::new(),
        kind,
        hits: 0,
    };
    let data = s.add_breakpoint(bp(BreakpointKind::Data { variable: "y".into() }));
    s.add_breakpoint(bp(BreakpointKind::Line { process: "main".into(), procedure: Procedure::Epilog, line: 2 }));
    let st = s.resume(Command::Continue).unwrap();
    assert_eq!((st.current, st.stack[0].procedure), (Some(data.id), Procedure::Epilog));
    let st = s.resume(Command::Continue).unwrap();
    assert_eq!((st.current, st.stack[0].line), (Some(data.id + 1), 2));
    let st = s.resume(Command::Continue).unwrap();
    assert_eq!(st.status, DebugStatus::Complete);
    assert_eq!(st.outcome.unwrap().status, Status::CompletedSuccessfully);
    assert_eq!(cell(&db, "a1", "v"), CellValue::Number(6.0));
    assert!(s.resume(Command::Continue).is_none(), "a completed run cannot resume");

    // An idle session aborts and rolls back.
    let s = start(&prolog("idle", "CellPutN(99, 'C', 'a1', 'v');\nx = 1;"), 300);
    s.resume(Command::StepOver).unwrap();
    let st = s.wait_after(s.snapshot().generation);
    assert_eq!(st.outcome.unwrap().status, Status::Aborted);
    assert_eq!(cell(&db, "a1", "v"), CellValue::Number(6.0));
}

/// Batched changes stay in their procedure: cell changes in Metadata and
/// batched dimension changes in Data are errors (the reference server
/// ignores them); the Direct functions work in Data.
#[test]
fn procedure_batching_rules() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    std::fs::write(dir.path().join("in.csv"), "a1\r\n").unwrap();
    let mut p = prolog("p", "");
    p.data_source = DataSource {
        kind: "ASCII".into(),
        properties: vec![("dataSourceNameForServer".into(), SourceValue::Text("in.csv".into()))],
    };
    p.variables = vec![Variable { name: "vA".into(), kind: VarKind::String, position: 1, start_byte: 0, end_byte: 0 }];
    p.metadata = "CellPutN(7, 'C', vA, 'v');\nDimensionElementInsert('A', '', 'm1', 'N');".into();
    p.data = "DimensionElementInsert('A', '', 'd1', 'N');\nDimensionElementInsertDirect('A', '', 'd2', 'N');\nCellPutN(2, 'C', vA, 'v');".into();
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::HasMinorErrors);
    let log = out.log.unwrap().lines;
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(
        log[0].contains("MetaData procedure line (1)") && log[0].contains("Cell changes are not allowed in Metadata"),
        "{}",
        log[0]
    );
    assert!(
        log[1].contains("Data procedure line (1)") && log[1].contains("use the Direct function in Data"),
        "{}",
        log[1]
    );
    assert_eq!(cell(&db, "a1", "v"), CellValue::Number(2.0));
    let model = db.model();
    let d = model.dimension("A").unwrap();
    let a = d.hierarchy("A").unwrap();
    assert!(d.find_in(a, "m1").is_some() && d.find_in(a, "d2").is_some() && d.find_in(a, "d1").is_none());
}

/// ODBC: a missing data source aborts the run.
#[test]
fn odbc_sources() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let out = run(&db, dir.path(), &prolog("p", "ODBCOpen('zNoSuchDsn', '', '');"));
    assert_eq!(out.status, Status::Aborted);
    assert!(out.log.unwrap().lines[0].contains("Unable to open data source: \"zNoSuchDsn\""));
}

/// ODBC against a real data source: `SALTYDB_ODBC_CONN` is an ODBC connection
/// string (`{dir}` stands for a scratch directory), e.g.
/// `Driver=SQLite3;Database={dir}/t.db` with unixODBC and the SQLite driver; a
/// table is written with ODBCOutput and read back as a data source. (It
/// passed without running when the variable was not set: now it is ignored
/// and says so when run without one.)
#[test]
#[ignore = "needs an ODBC data source: SALTYDB_ODBC_CONN"]
fn odbc_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let conn = std::env::var("SALTYDB_ODBC_CONN").expect("SALTYDB_ODBC_CONN: an ODBC connection string");
    let conn = conn.replace("{dir}", &dir.path().to_string_lossy()).replace('\'', "''");
    let setup = format!(
        "ODBCOpen('{conn}', '', '');\n\
         ODBCOutput('{conn}', 'CREATE TABLE zt (a CHAR(10), b DOUBLE)');\n\
         ODBCOutput('{conn}', 'INSERT INTO zt VALUES (''a1'', 5)');\n\
         ODBCOutput('{conn}', 'INSERT INTO zt ', 'VALUES (''a2'', 2.5)');\n\
         ODBCOutput('{conn}', 'INSERT INTO zt VALUES (''a2'', NULL)');\n\
         ODBCClose('{conn}');"
    );
    let out = run(&db, dir.path(), &prolog("setup", &setup));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log.map(|l| l.lines));
    let mut p = prolog("read", "n = 0;");
    p.data_source = DataSource {
        kind: "ODBC".into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text(conn.replace("''", "'"))),
            ("query".into(), SourceValue::Text("SELECT a, b, b FROM zt ORDER BY a".into())),
        ],
    };
    let var = |name: &str, kind, position| Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 };
    p.variables = vec![var("vA", VarKind::String, 1), var("vN", VarKind::Numeric, 2), var("vS", VarKind::String, 3)];
    p.data = "n = n + 1;\nCellIncrementN(vN, 'C', TRIM(vA), 'v');\nIF (vN = 2.5); CellPutS(vS, 'C', 'a2', 's'); ENDIF;"
        .into();
    p.epilog = "CellPutS(NumberToString(n), 'C', 'a1', 's');".into();
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log.map(|l| l.lines));
    assert_eq!(cell(&db, "a1", "s"), CellValue::String("3".into()));
    assert_eq!(cell(&db, "Tot", "v"), CellValue::Number(7.5));
    assert_eq!(cell(&db, "a2", "s"), CellValue::String("2.5".into()), "numbers read into string variables");
    let out = run(
        &db,
        dir.path(),
        &prolog("drop", &format!("ODBCOpen('{conn}', '', '');\nODBCOutput('{conn}', 'DROP TABLE zt');")),
    );
    assert_eq!(out.status, Status::CompletedSuccessfully);
}

/// A process run inside a sandbox reads the data as the sandbox shows it
/// and leaves its cell writes there; `ServerActiveSandboxSet` changes the
/// sandbox (or goes back to the base data) during the run.
#[test]
fn runs_inside_a_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    db.execute(vec![
        Op::CreateSandbox { owner: "admin".into(), name: "Plan".into() },
        Op::CreateSandbox { owner: "admin".into(), name: "Other".into() },
        Op::WriteCells {
            cube: "C".into(),
            cells: vec![saltydb_core::CellWrite {
                coords: {
                    let model = db.model();
                    model.resolve(model.cube("C").unwrap(), &[ElementSpec::new("a1"), ElementSpec::new("v")]).unwrap()
                },
                value: CellValue::Number(5.0),
            }],
        },
    ])
    .unwrap();
    let seen = |sandbox: &str, a: &str| -> f64 {
        let model = db.model();
        let view = model.sandbox("admin", sandbox).unwrap().view(&model);
        let cube = view.cube("C").unwrap();
        let coords = view.resolve(cube, &[ElementSpec::new(a), ElementSpec::new("v")]).unwrap();
        view.read_cell(cube, &coords).unwrap().as_number().unwrap()
    };
    let mut env = env(dir.path());
    env.sandbox = Some(("admin".into(), "Plan".into()));
    let p = prolog(
        "p",
        "CellPutN(7, 'C', 'a2', 'v');\n\
         CellIncrementN(1, 'C', 'a1', 'v');\n\
         CellIncrementN(1, 'C', 'a1', 'v');\n\
         CellPutN(CellGetN('C', 'Tot', 'v') * 10, 'C', 'a2', 'v');\n\
         CellPutS(ServerActiveSandboxGet(), 'C', 'a1', 's');\n\
         ServerActiveSandboxSet('Other');\n\
         CellPutN(CellGetN('C', 'a1', 'v') + 100, 'C', 'a1', 'v');\n\
         ServerActiveSandboxSet('');\n\
         CellPutN(CellGetN('C', 'a1', 'v') + 1000, 'C', 'a2', 'v');",
    );
    let out = ti::execute_definition(&db, &p, &[], &env).unwrap();
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
    // In the sandbox: a1 = 5 + 1 + 1, a2 = (7 + 7) * 10.
    assert_eq!((seen("Plan", "a1"), seen("Plan", "a2"), seen("Plan", "Tot")), (7.0, 140.0, 147.0));
    // The other sandbox saw the base data's 5; the base data got 1005 at a2
    // (read from the base, written to the base) and nothing else.
    assert_eq!(seen("Other", "a1"), 105.0);
    assert_eq!((cell(&db, "a1", "v"), cell(&db, "a2", "v")), (CellValue::Number(5.0), CellValue::Number(1005.0)));
    assert_eq!(cell(&db, "a1", "s"), CellValue::String(String::new()));
    {
        let model = db.model();
        let view = model.sandbox("admin", "Plan").unwrap().view(&model);
        let cube = view.cube("C").unwrap();
        let coords = view.resolve(cube, &[ElementSpec::new("a1"), ElementSpec::new("s")]).unwrap();
        assert_eq!(view.read_cell(cube, &coords).unwrap(), CellValue::String("Plan".into()));
    }
    // An aborted run leaves the sandbox as it was; a view is cleared inside it.
    let out =
        ti::execute_definition(&db, &prolog("p", "CellPutN(1, 'C', 'a1', 'v');\nProcessError;"), &[], &env).unwrap();
    assert_eq!(out.status, Status::Aborted);
    assert_eq!(seen("Plan", "a1"), 7.0);
    let out = ti::execute_definition(&db, &prolog("p", "CubeClearData('C');"), &[], &env).unwrap();
    assert_eq!(out.status, Status::HasMinorErrors);
    assert_eq!(cell(&db, "a1", "v"), CellValue::Number(5.0));
    let out = ti::execute_definition(&db, &prolog("p", "ServerActiveSandboxSet('Nope');"), &[], &env).unwrap();
    assert_eq!(out.status, Status::Aborted);
}

/// A view as a data source gives the cells its extract settings ask for,
/// in the view's order (the cube's dimensions, the last turning fastest):
/// with nothing skipped, with zeroes and consolidations skipped (the stored
/// cells, taken in one pass), and with rule values skipped as well, where
/// a value stored under a rule is not given.
#[test]
fn view_sources_follow_the_extract_settings() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let add = |d: &str, n: &str, t| Op::AddElement {
        dimension: d.into(),
        hierarchy: String::new(),
        name: n.into(),
        element_type: t,
    };
    db.execute(vec![add("A", "a3", ElementType::Numeric), add("M", "w", ElementType::Numeric)]).unwrap();
    db.execute(vec![Op::AddEdge {
        dimension: "A".into(),
        hierarchy: String::new(),
        parent: "Tot".into(),
        child: "a3".into(),
        weight: 1.0,
    }])
    .unwrap();
    let put =
        |a: &str, m: &str, v: CellValue| db.write_cell("C", &[ElementSpec::new(a), ElementSpec::new(m)], v).unwrap();
    // Written out of order; w of a2 is stored before a rule covers it.
    put("a3", "v", CellValue::Number(3.0));
    put("a1", "s", CellValue::String("note".into()));
    put("a2", "w", CellValue::Number(9.0));
    put("a1", "v", CellValue::Number(1.0));
    put("a3", "w", CellValue::Number(7.0));
    let extract = |skip: (u8, u8, u8)| -> Vec<String> {
        let file = format!("out{}{}{}.csv", skip.0, skip.1, skip.2);
        let mut p = prolog(
            "x",
            &format!(
                "ViewDestroy('C', 'all'); ViewCreate('C', 'all'); ViewExtractSkipZeroesSet('C', 'all', {}); ViewExtractSkipCalcsSet('C', 'all', {}); ViewExtractSkipRuleValuesSet('C', 'all', {});",
                skip.0, skip.1, skip.2
            ),
        );
        p.data_source = DataSource {
            kind: concat!(name_prefix!(), "CubeView").into(),
            properties: vec![
                ("dataSourceNameForServer".into(), SourceValue::Text("C".into())),
                ("view".into(), SourceValue::Text("all".into())),
            ],
        };
        let var = |name: &str, position| Variable {
            name: name.into(),
            kind: VarKind::String,
            position,
            start_byte: 0,
            end_byte: 0,
        };
        p.variables = vec![var("vA", 1), var("vM", 2), var("vValue", 3)];
        p.data = format!("AsciiOutput('{file}', vA, vM, vValue);");
        let out = run(&db, dir.path(), &p);
        assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out);
        let text = std::fs::read_to_string(dir.path().join(&file)).unwrap_or_default();
        text.lines().map(|l| l.replace('"', "")).collect()
    };
    // No rules: the stored cells, in order.
    let stored = vec!["a1,v,1", "a1,s,note", "a2,w,9", "a3,v,3", "a3,w,7"];
    assert_eq!(extract((1, 1, 0)), stored);
    assert_eq!(extract((1, 1, 1)), stored);
    // Zeroes kept: every leaf and consolidated cell of the view.
    let all = extract((0, 0, 0));
    assert_eq!(all.len(), 4 * 3, "{all:?}");
    assert_eq!(&all[..3], ["Tot,v,4", "Tot,s,", "Tot,w,16"]);
    // A rule over w of a2 and of a1: its values are given, or left out.
    db.execute(vec![Op::SetRules { cube: "C".into(), rules: Some("['w', {'a1', 'a2'}] = N: ['v'] * 10;\n".into()) }])
        .unwrap();
    assert_eq!(extract((1, 1, 1)), vec!["a1,v,1", "a1,s,note", "a3,v,3", "a3,w,7"]);
    assert_eq!(extract((1, 1, 0)), vec!["a1,v,1", "a1,s,note", "a1,w,10", "a3,v,3", "a3,w,7"]);
}

/// Functions migrated processes use: the exit codes written as calls, a
/// proportional spread from a consolidation, a hierarchy's sort order (no
/// effect here), and a view source's value in `NValue`, `SValue` and
/// `Value_Is_String` (a numeric value variable takes no text: such a
/// record is logged and passed over).
#[test]
fn migrated_process_functions() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let out = run(
        &db,
        dir.path(),
        &prolog(
            "spread",
            "CellPutN(1, 'C', 'a1', 'v'); CellPutN(3, 'C', 'a2', 'v');
             CellPutProportionalSpread(100, 'C', 'Tot', 'v');
             HierarchySortOrder('A', 'A', 'ByInput', 'Ascending', 'ByName', 'Ascending');
             CellPutS('note', 'C', 'a1', 's');
             IF(ProcessExitNormal() <> 0 % ProcessExitMinorError() = 0);
               ProcessError;
             ENDIF;",
        ),
    );
    assert_eq!(out.status, Status::CompletedSuccessfully, "{out:?}");
    assert_eq!(cell(&db, "a1", "v"), CellValue::Number(25.0));
    assert_eq!(cell(&db, "a2", "v"), CellValue::Number(75.0));
    let mut p = prolog("copy", "ViewCreate('C', 'leaves'); ViewExtractSkipZeroesSet('C', 'leaves', 1); ViewExtractSkipCalcsSet('C', 'leaves', 1);");
    p.data_source = DataSource {
        kind: concat!(name_prefix!(), "CubeView").into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text("C".into())),
            ("view".into(), SourceValue::Text("leaves".into())),
        ],
    };
    let var = |name: &str, kind, position| Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 };
    p.variables = vec![var("vA", VarKind::String, 1), var("vM", VarKind::String, 2), var("Value", VarKind::Numeric, 3)];
    p.data = "AsciiOutput('values.csv', vA, vM, NumberToString(Value_Is_String), NumberToString(NValue), SValue, NumberToString(Value));".into();
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::HasMinorErrors, "{out:?}");
    let text = std::fs::read_to_string(dir.path().join("values.csv")).unwrap();
    let lines: Vec<String> = text.lines().map(|l| l.replace('"', "")).collect();
    assert_eq!(lines, ["a1,v,0,25,25,25", "a2,v,0,75,75,75"]);
}

/// Subset, view, attribute and process functions added for ported models,
/// each checked inside a process (an unmet check ends it in error).
#[test]
fn subset_view_attribute_and_process_helpers() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let ok = |code: &str| {
        let out = run(&db, dir.path(), &prolog("p", code));
        assert_eq!(out.status, Status::CompletedSuccessfully, "{code}: {:?}", out.log.map(|l| l.lines));
    };
    ok("SubsetCreate('A', 'S1'); SubsetElementInsert('A', 'S1', 'a2', 1); SubsetElementInsert('A', 'S1', 'Tot', 2);
        IF(SubsetElementExists('A', 'S1', 'Tot') <> 1 % SubsetElementExists('A', 'S1', 'a1') <> 0); ProcessError; ENDIF;
        IF(SubsetElementGetIndex('A', 'S1', 'Tot', 1) <> 2 % SubsetElementGetIndex('A', 'S1', 'a2', 2) <> 0); ProcessError; ENDIF;
        IF(HierarchySubsetElementExists('A', 'A', 'S1', 'a2') <> 1); ProcessError; ENDIF;
        HierarchySubsetElementDelete('A', 'A', 'S1', 1);
        IF(SubsetGetSize('A', 'S1') <> 1); ProcessError; ENDIF;
        SubsetAliasSet('A', 'S1', 'x'); SubsetIsAllSet('A', 'S1', 1);
        IF(SubsetGetSize('A', 'S1') <> 3 % SubsetMDXGet('A', 'S1') @<> ''); ProcessError; ENDIF;
        HierarchySubsetDeleteAllElements('A', 'A', 'S1');
        IF(SubsetGetSize('A', 'S1') <> 0); ProcessError; ENDIF;");
    ok("ViewCreateByMDX('C', 'V1', 'SELECT {[M].[M].[v]} ON 0, {[A].[A].[a1]} ON 1 FROM [C]');
        IF(ViewExists('C', 'V1') <> 1); ProcessError; ENDIF;
        ViewMDXSet('C', 'V1', 'SELECT {[M].[M].[v]} ON 0, {[A].[A].[a2]} ON 1 FROM [C]');
        ViewCreate('C', 'V2'); ViewRowSuppressZeroesSet('C', 'V2', 1); ViewColumnSuppressZeroesSet('C', 'V2', 0);");
    ok("ElementAttrInsert('A', 'A', '', 'Label', 'S'); ElementAttrPutS('First', 'A', 'A', 'a1', 'Label');
        IF(ATTRS('A', 'a1', 'Label') @<> 'First'); ProcessError; ENDIF;
        ElementAttrDelete('A', 'A', 'Label');
        IF(HierarchyElementPrincipalName('A', 'A', 'a2') @<> 'a2'); ProcessError; ENDIF;
        IF(ProcessExists('nope') <> 0); ProcessError; ENDIF;
        EnableBulkLoadMode; BatchUpdateStart; LockOn; LockOff; BatchUpdateFinish(0);
        StringSessionVariable('sv'); sv = 'x';
        IF(ABS(PAYMT(1000, 0.05, 10) - 129.5045749654566) > 1E-9 % TIMVL(21550.75, 'H') <> 18 % CODEW('Abc', 2) <> 98); ProcessError; ENDIF;");
}

/// `SubsetElementDelete` of an element a list names more than once takes
/// out only the listing at its place, in the run and once it commits (a
/// change that took the element out wherever it is listed left fewer).
#[test]
fn subset_element_delete_takes_out_one_listing_of_an_element_listed_twice() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let out = run(
        &db,
        dir.path(),
        &prolog(
            "p",
            "SubsetCreate('A', 'D'); SubsetElementInsert('A', 'D', 'a1', 0); SubsetElementInsert('A', 'D', 'a2', 0);
             SubsetElementInsert('A', 'D', 'a1', 0); SubsetElementInsert('A', 'D', 'a1', 2);
             SubsetElementDelete('A', 'D', 4);
             IF(SubsetGetSize('A', 'D') <> 3); ProcessError; ENDIF;
             SubsetElementDelete('A', 'D', 1);
             IF(SubsetGetSize('A', 'D') <> 2); ProcessError; ENDIF;
             IF(SubsetGetElementName('A', 'D', 1) @<> 'a1' % SubsetGetElementName('A', 'D', 2) @<> 'a2'); ProcessError; ENDIF;",
        ),
    );
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log.map(|l| l.lines));
    let m = db.model();
    assert_eq!(m.dimension("A").unwrap().default_hierarchy().unwrap().subset("D").unwrap().elements, ["a1", "a2"]);
}

/// `DisableBulkLoadMode` belongs in the Epilog: elsewhere it aborts the
/// process, as on the reference server.
#[test]
fn bulk_load_mode_is_switched_off_in_the_epilog() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    assert_eq!(run(&db, dir.path(), &prolog("p", "EnableBulkLoadMode; DisableBulkLoadMode;")).status, Status::Aborted);
    let mut p = prolog("p", "EnableBulkLoadMode;");
    p.epilog = "DisableBulkLoadMode;".into();
    assert_eq!(run(&db, dir.path(), &p).status, Status::CompletedSuccessfully);
}

/// `RunProcess` starts the process by itself and returns at once; it runs
/// in its own transaction.
#[test]
fn run_process_runs_by_itself() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    db.execute(vec![Op::SetProcess { process: prolog("child", "CellPutN(42, 'C', 'a2', 'v');") }]).unwrap();
    let out = run(&db, dir.path(), &prolog("p", "IF(RunProcess('child') <> 0); ProcessError; ENDIF;"));
    assert_eq!(out.status, Status::CompletedSuccessfully);
    let start = std::time::Instant::now();
    while cell(&db, "a2", "v") != CellValue::Number(42.0) {
        assert!(start.elapsed() < std::time::Duration::from_secs(10), "the child never ran");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Cube and dimension attributes live in `}CubeAttributes` /
/// `}DimensionAttributes`, which come with the first attribute and go with
/// the last, as on the reference server.
#[test]
fn cube_and_dimension_attributes() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let out = run(
        &db,
        dir.path(),
        &prolog(
            "p",
            "CubeAttrInsert('', 'Owner', 'S'); CubeAttrInsert('', 'Size', 'N');
             CubeAttrPutS('Bob', 'C', 'Owner'); CubeAttrPutN(3, 'C', 'Size');
             IF(CubeAttrS('C', 'Owner') @<> 'Bob' % CubeAttrN('C', 'Size') <> 3); ProcessError; ENDIF;
             DimensionAttrInsert('', 'Kind', 'S'); DimensionAttrPutS('acct', 'A', 'Kind');
             IF(DimensionAttrS('A', 'Kind') @<> 'acct' % DimensionAttrS('M', 'Kind') @<> ''); ProcessError; ENDIF;
             DimensionAttrDelete('Kind'); CubeAttrDelete('Size');",
        ),
    );
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
    let model = db.model();
    assert!(model.dimension("}DimensionAttributes").is_err() && model.cube("}DimensionAttributes").is_err());
    let attrs = model.dimension("}CubeAttributes").unwrap();
    assert_eq!(attrs.default_hierarchy().unwrap().len(), 1);
    assert!(model.cube("}CubeAttributes").is_ok());
}

/// Top elements are consolidations added at once; the sandbox functions
/// list the user's sandboxes; cell functions use the active sandbox only
/// while `UseActiveSandboxProperty` is on (the reference server's default
/// is off).
#[test]
fn top_elements_sandboxes_and_rule_append() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    db.execute(vec![
        Op::CreateSandbox { owner: "admin".into(), name: "sbA".into() },
        Op::CreateSandbox { owner: "admin".into(), name: "sbB".into() },
    ])
    .unwrap();
    let ok = |code: &str| {
        let out = run(&db, dir.path(), &prolog("p", code));
        assert_eq!(out.status, Status::CompletedSuccessfully, "{code}: {:?}", out.log.map(|l| l.lines));
    };
    ok("DimensionTopElementInsert('A', '', 'Top1');
        IF(DIMSIZ('A') <> 4 % DTYPE('A', 'Top1') @<> 'C' % ELCOMPN('A', 'Top1') <> 0); ProcessError; ENDIF;
        HierarchyTopElementInsert('A', 'A', '', 'Top2');
        IF(DIMIX('A', 'Top2') <> 5 % HierarchyContainsAllLeaves('A', 'A') <> 1 % HierarchyContainsAllLeaves('A', 'Nope') <> 0); ProcessError; ENDIF;
        IF(CubeTimeLastUpdated('C') < 40000 % CubeTimeLastUpdated('nope') <> 0); ProcessError; ENDIF;
        DimensionUpdateDirect('A');");
    ok("IF(ServerSandboxListCountGet <> 2 % ServerSandboxExists('SBB') <> 1 % ServerSandboxGet(2) @<> 'sbB' % ServerSandboxGet(3) @<> ''); ProcessError; ENDIF;
        IF(GetUseActiveSandboxProperty <> 0); ProcessError; ENDIF;
        ServerActiveSandboxSet('sbB'); CellPutN(5, 'C', 'a1', 'v');");
    ok("ServerActiveSandboxSet('sbB'); SetUseActiveSandboxProperty(1); CellPutN(9, 'C', 'a2', 'v');
        IF(CellGetN('C', 'Tot', 'v') <> 14); ProcessError; ENDIF;
        SetUseActiveSandboxProperty(0);
        IF(CellGetN('C', 'Tot', 'v') <> 5); ProcessError; ENDIF;");
    assert_eq!((cell(&db, "a1", "v"), cell(&db, "a2", "v")), (CellValue::Number(5.0), CellValue::Number(0.0)));
    ok("ServerSandboxesDelete('client:=:admin, sandbox:=:sbA');");
    assert!(db.model().sandbox("admin", "sbA").is_none() && db.model().sandbox("admin", "sbB").is_some());
    assert_eq!(run(&db, dir.path(), &prolog("p", "ServerSandboxesDelete('');")).status, Status::Aborted);
    ok("CubeRuleAppend('C', '[''v''] = N: 7;', 0); CubeRuleAppend('C', '# end', 1);");
    let model = db.model();
    assert_eq!(model.cube_rules(model.cube("C").unwrap()).unwrap().text, "['v'] = N: 7;\n# end");
}

/// `NewDateFormatter` makes formatters by index; `FormatDate` and
/// `ParseDate` take one as their third argument.
#[test]
fn date_formatters() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let p = prolog(
        "p",
        "f = NewDateFormatter('en_US', 'UTC', 'serial', 'medium', 'date');
         g = NewDateFormatter('en_US', 'UTC', 'unix', 'short', 'datetime');
         IF(f <> 0 % g <> 1); ProcessError; ENDIF;
         IF(FormatDate(21550.75, '', f) @<> 'Jan 1, 2019' % FormatDate(21550.75, 'yyyy-MM-dd HH:mm', f) @<> '2019-01-01 18:00'); ProcessError; ENDIF;
         IF(FormatDate(86400.5, '', g) @<> '1/1/70, 12:01 AM'); ProcessError; ENDIF;
         IF(ParseDate('Jan 1, 2019', '', f) <> 21550 % ParseDate('2019-01-01', 'yyyy-MM-dd', f) <> 21550); ProcessError; ENDIF;",
    );
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
}

/// `ExecuteCommand` runs a command line through the shell (and can be
/// switched off).
#[test]
fn execute_command_runs_a_program() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let marker = dir.path().join("made.txt");
    let code = format!("ExecuteCommand('echo hi> \"{}\"', 1);", marker.display());
    let out = run(&db, dir.path(), &prolog("p", &code));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
    assert!(marker.exists());
    let mut env = env(dir.path());
    env.allow_commands = false;
    let out = ti::execute_definition(&db, &prolog("p", &code), &[], &env).unwrap();
    assert_eq!(out.status, Status::HasMinorErrors);
    // Both are in the audit log, for the user and the process: the program
    // and the length of the line, not the line (it may hold a password).
    let noted: Vec<(String, String, String)> = db
        .audit_log(|e| e.description.starts_with("ExecuteCommand"))
        .into_iter()
        .map(|e| (e.user, e.object_name, e.description))
        .collect();
    let length = code.chars().count() - "ExecuteCommand('', 1);".len();
    assert_eq!(
        noted,
        [
            (
                "admin".to_string(),
                "p".to_string(),
                format!("ExecuteCommand run: echo (a command line of {length} characters)")
            ),
            (
                "admin".to_string(),
                "p".to_string(),
                format!("ExecuteCommand refused (switched off): echo (a command line of {length} characters)")
            ),
        ]
    );
    assert!(noted.iter().all(|(_, _, d)| !d.contains("made.txt")));
}

/// A program `ExecuteCommand` starts has the server's whole environment, as
/// on the reference server; with `commands_inherit_environment` off it has
/// only the variables a shell needs to find programs (`PATH` among them):
/// one the server was started with is not handed on.
#[test]
fn execute_command_hands_on_the_environment_only_where_it_may() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    // A variable of this process's own that no shell sets by itself.
    let kept: Vec<String> = ti::COMMAND_ENVIRONMENT.iter().map(|n| n.to_ascii_uppercase()).collect();
    let shells = ["PROMPT", "PWD", "OLDPWD", "SHLVL", "_"];
    let server = std::env::vars()
        .map(|(n, _)| n)
        .find(|n| {
            let up = n.to_ascii_uppercase();
            !kept.contains(&up) && !shells.contains(&up.as_str()) && !n.starts_with('=') && !up.starts_with("SALTYDB_")
        })
        .expect("a variable of the test's own");
    let names = |inherit: bool| -> Vec<String> {
        let dump = dir.path().join(format!("env-{inherit}.txt"));
        let lister = if cfg!(windows) { "set" } else { "env" };
        let code = format!("ExecuteCommand('{lister} > \"{}\"', 1);", dump.display());
        let mut env = env(dir.path());
        env.commands_inherit_environment = inherit;
        let out = ti::execute_definition(&db, &prolog("p", &code), &[], &env).unwrap();
        assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
        std::fs::read_to_string(&dump)
            .unwrap()
            .lines()
            .filter_map(|l| l.split_once('=').map(|(n, _)| n.to_ascii_uppercase()))
            .collect()
    };
    let all = names(true);
    assert!(all.contains(&server.to_ascii_uppercase()), "{server} not handed on: {all:?}");
    let few = names(false);
    assert!(!few.contains(&server.to_ascii_uppercase()), "{server} handed on: {few:?}");
    assert!(few.contains(&"PATH".to_string()), "{few:?}");
    assert!(few.len() < all.len(), "{} of {}", few.len(), all.len());
}

/// `OnMinorErrorDoItemSkip` skips the rest of a record after a minor
/// error; `MinorErrorLogMax` caps the lines logged (the run goes on); a
/// `DatasourceType` set in the Prolog decides the data source, as on the
/// reference server.
#[test]
fn minor_error_controls_and_datasource_type() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    std::fs::write(dir.path().join("src.csv"), "a1,1\nbad,2\na2,3\nbad,4\nbad,5\na1,6\n").unwrap();
    let var = |name: &str, position| Variable {
        name: name.into(),
        kind: VarKind::String,
        position,
        start_byte: 0,
        end_byte: 0,
    };
    let source = |p: &mut Process| {
        p.data_source = DataSource {
            kind: "ASCII".into(),
            properties: vec![("dataSourceNameForServer".into(), SourceValue::Text("src.csv".into()))],
        };
        p.variables = vec![var("vE", 1), var("vN", 2)];
    };
    // Counted per record that reached the end of the Data procedure.
    let mut p = prolog("p", "OnMinorErrorDoItemSkip = 1; n = 0;");
    source(&mut p);
    p.data = "CellPutN(StringToNumber(vN), 'C', vE, 'v'); n = n + 1;".into();
    p.epilog = "CellPutS(NumberToString(n), 'C', 'a1', 's');".into();
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::HasMinorErrors);
    assert_eq!(cell(&db, "a1", "s"), CellValue::String("3".into()));
    assert_eq!(out.log.unwrap().lines.len(), 3);
    // Without the skip every record counts; with a cap of one line the
    // limit is logged once.
    let mut p = prolog("p", "MinorErrorLogMax = 1; n = 0;");
    source(&mut p);
    p.data = "CellPutN(StringToNumber(vN), 'C', vE, 'v'); n = n + 1;".into();
    p.epilog = "CellPutS(NumberToString(n), 'C', 'a1', 's');".into();
    let out = run(&db, dir.path(), &p);
    assert_eq!(out.status, Status::HasMinorErrors);
    assert_eq!(cell(&db, "a1", "s"), CellValue::String("6".into()));
    let lines = out.log.unwrap().lines;
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(
        lines[1], "Error: Data procedure line (1): ............. Log file error limit has been reached.",
        "{lines:?}"
    );
    // The Prolog caps silently.
    let out = run(&db, dir.path(), &prolog("p", "MinorErrorLogMax = 2; CellPutN(1, 'C', 'x1', 'v'); CellPutN(1, 'C', 'x2', 'v'); CellPutN(1, 'C', 'x3', 'v');"));
    assert_eq!((out.status, out.log.unwrap().lines.len()), (Status::HasMinorErrors, 2));
    // NULL in the Prolog: no Data; a type with a file name: that file.
    let mut p = prolog("p", "DatasourceType = 'NULL'; n = 0;");
    source(&mut p);
    p.data = "n = n + 1;".into();
    p.epilog = "CellPutS(NumberToString(n), 'C', 'a2', 's');".into();
    assert_eq!(run(&db, dir.path(), &p).status, Status::CompletedSuccessfully);
    assert_eq!(cell(&db, "a2", "s"), CellValue::String("0".into()));
    let mut p = prolog("p", "DatasourceType = 'CHARACTERDELIMITED'; DatasourceNameForServer = 'src.csv'; DatasourceASCIIDelimiter = ','; n = 0;");
    p.variables = vec![var("vE", 1), var("vN", 2)];
    p.data = "n = n + 1;".into();
    p.epilog = "CellPutS(NumberToString(n), 'C', 'a2', 's');".into();
    assert_eq!(run(&db, dir.path(), &p).status, Status::CompletedSuccessfully);
    assert_eq!(cell(&db, "a2", "s"), CellValue::String("6".into()));
}

/// `CubeSetLogChanges` and `CubeGetLogChanges` keep the cube's
/// `}CubeProperties` LOGGING (no transaction log is kept: the property is
/// for processes that read it back).
#[test]
fn cube_log_changes_property() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    db.execute(vec![Op::CreateGroup { name: "Readers".into() }]).unwrap();
    let out = run(&db, dir.path(), &prolog("p", "IF(CubeGetLogChanges('C') <> 1); ProcessError; ENDIF; CubeSetLogChanges('C', 0); IF(CubeGetLogChanges('C') <> 0); ProcessError; ENDIF;"));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
}

/// Attribute values per language are not kept (a deliberate deviation):
/// one written for a language is a minor error and leaves the attribute's
/// own value alone, and the functions that ask for a language give that
/// value.
#[test]
fn attributes_have_no_languages() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let out = run(
        &db,
        dir.path(),
        &prolog(
            "p",
            "AttrInsert('A', '', 'Label', 'S'); AttrPutS('Total EN', 'A', 'Tot', 'Label'); AttrPutS('Total FR', 'A', 'Tot', 'Label', 'fr');
             ElementAttrPutS('Gesamt', 'A', 'A', 'Tot', 'Label', 'de-AT');
             IF(AttrS('A', 'Tot', 'Label') @<> 'Total EN' % AttrSL('A', 'Tot', 'Label', 'fr') @<> 'Total EN' % ElementAttrSL('A', 'A', 'Tot', 'Label', 'de-AT') @<> 'Total EN'); ProcessError; ENDIF;",
        ),
    );
    assert_eq!(out.status, Status::HasMinorErrors, "{:?}", out.log);
    let model = db.model();
    assert!(model.cube("}LocalizedElementAttributes_A").is_err());
    assert!(model.dimension("}Cultures").is_err());
}

/// The cell changes still in the write-ahead logs: written values, and
/// amounts added as increments.
#[test]
fn logged_changes_come_from_the_write_ahead_log() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let out = run(
        &db,
        dir.path(),
        &prolog("p", "CellPutN(5, 'C', 'a1', 'v'); CellIncrementN(2, 'C', 'a2', 'v'); CellPutS('x', 'C', 'a1', 's');"),
    );
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
    let mut seen = Vec::new();
    db.logged_changes(|c| {
        if c.cube == "C" {
            seen.push((c.tuple.join("|"), c.value, c.increment));
        }
        true
    })
    .unwrap();
    assert!(seen.contains(&("a1|v".into(), CellValue::Number(5.0), false)), "{seen:?}");
    assert!(seen.contains(&("a2|v".into(), CellValue::Number(2.0), true)), "{seen:?}");
    assert!(seen.contains(&("a1|s".into(), CellValue::String("x".into()), false)), "{seen:?}");
}

/// A consolidated element holds attributes like any other: CellPutN and
/// CellPutS into its attribute cube store them, as on the reference server.
#[test]
fn attributes_of_consolidations_are_written_through_the_attribute_cube() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let out = run(
        &db,
        dir.path(),
        &prolog(
            "p",
            "AttrInsert('A', '', 'Weight', 'N'); AttrInsert('A', '', 'Label', 'S');
             CellPutN(3, '}ElementAttributes_A', 'Tot', 'Weight'); CellPutS('All', '}ElementAttributes_A', 'Tot', 'Label');
             IF(ATTRN('A', 'Tot', 'Weight') <> 3 % ATTRS('A', 'Tot', 'Label') @<> 'All'); ProcessError; ENDIF;",
        ),
    );
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
}

/// Element functions take `Dim:Hierarchy` names and `Hierarchy:Element` /
/// `:Element` elements; `Dim:` names no dimension. An attribute of a
/// dimension that does not exist aborts the process (ATTRS still reads
/// empty first); a missing attribute or element is a minor error.
#[test]
fn hierarchy_names_in_element_functions() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let edge = |p: &str, c: &str| Op::AddEdge {
        dimension: "A".into(),
        hierarchy: "Sideways".into(),
        parent: p.into(),
        child: c.into(),
        weight: 1.0,
    };
    db.execute(vec![
        Op::CreateHierarchy { dimension: "A".into(), name: "Sideways".into() },
        Op::AddElement {
            dimension: "A".into(),
            hierarchy: "Sideways".into(),
            name: "Apex".into(),
            element_type: ElementType::Consolidated,
        },
        Op::AddElement {
            dimension: "A".into(),
            hierarchy: "Sideways".into(),
            name: "a1".into(),
            element_type: ElementType::Numeric,
        },
        edge("Apex", "a1"),
        Op::AddAttribute { dimension: "A".into(), name: "Hue".into(), kind: saltydb_core::AttributeKind::String },
        Op::SetAttribute {
            dimension: "A".into(),
            hierarchy: String::new(),
            element: "a1".into(),
            attribute: "Hue".into(),
            value: Some(saltydb_core::AttrValue::Text("first".into())),
        },
    ])
    .unwrap();
    let checks = "IF(ELISANC('A:Sideways', 'Apex', 'a1') <> 1); ProcessError; ENDIF;
         IF(ELPAR('A:Sideways', 'a1', 1) @<> 'Apex'); ProcessError; ENDIF;
         IF(DIMIX('A:Sideways', 'a1') = 0 % ELLEV('A:Sideways', 'Apex') <> 1); ProcessError; ENDIF;
         IF(ATTRS('A:Sideways', 'a1', 'Hue') @<> 'first' % ATTRS('A', ':a1', 'Hue') @<> 'first'); ProcessError; ENDIF;
         IF(ELISANC('A:', 'Tot', 'a1') <> 0 % DIMIX('A:', 'a1') <> 0 % ELISANC('A:Nope', 'Tot', 'a1') <> 0); ProcessError; ENDIF;
         CellPutN(4, 'C', ':a2', 'v');";
    let out = run(&db, dir.path(), &prolog("p", checks));
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
    assert_eq!(cell(&db, "a2", "v"), CellValue::Number(4.0));
    let lines = |code: &str| {
        let out = run(&db, dir.path(), &prolog("p", code));
        (out.status, out.log.map(|l| l.lines).unwrap_or_default())
    };
    assert_eq!(
        lines("s = ATTRS('A', 'a1', 'Nope');"),
        (Status::HasMinorErrors, vec!["Error: Prolog procedure line (1): Attribute \"Nope\" not found".to_string()])
    );
    assert_eq!(
        lines("s = ATTRS('A:', 'a1', 'Hue'); CellPutN(9, 'C', 'a1', 'v');"),
        (Status::Aborted, vec!["Error: Prolog procedure line (1): Dimension \"A:\" not found".to_string()])
    );
    assert_eq!(cell(&db, "a1", "v"), CellValue::Number(0.0), "the abort came before the next statement");
    assert_eq!(
        lines("n = ATTRN('Nope', 'a1', 'Hue');"),
        (Status::Aborted, vec!["Error: Prolog procedure line (1): Dimension \"Nope\" not found".to_string()])
    );
    assert_eq!(
        lines("s = ElementAttrS('A', 'Sideways', 'a2', 'Hue');"),
        (
            Status::HasMinorErrors,
            vec!["Error: Prolog procedure line (1): Element \"a2\" not found in dimension \"A:Sideways\"".to_string()]
        )
    );
}

/// CubeClearData empties the cube: the values stored beneath cells a rule
/// calculates go too (they show once the rules are gone), the process reads
/// the cube empty from there on, what it wrote before goes and what it
/// writes after stays; and a reopened database holds the same.
#[test]
fn cube_clear_data_beside_rules() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("db");
    let open = || {
        let mut c = DatabaseConfig::in_dir("P", &data);
        c.storage.sync_mode = SyncMode::Never;
        Database::open(c).unwrap()
    };
    {
        let db = db(&data);
        let out = run(
            &db,
            dir.path(),
            &prolog("p", "CellPutN(5, 'C', 'a1', 'v'); CellPutN(7, 'C', 'a2', 'v'); CellPutS('note', 'C', 'a2', 's');"),
        );
        assert_eq!(out.status, Status::CompletedSuccessfully);
        db.execute(vec![Op::SetRules { cube: "C".into(), rules: Some("['a1', 'v'] = N: 1;".into()) }]).unwrap();
        let code = "CellPutN(8, 'C', 'a2', 'v');
             CubeClearData('C');
             IF(CellGetN('C', 'a2', 'v') <> 0 % CellGetS('C', 'a2', 's') @<> '' % CellGetN('C', 'Tot', 'v') <> 1); ProcessError; ENDIF;
             CellPutS('kept', 'C', 'a1', 's');
             IF(CellGetS('C', 'a1', 's') @<> 'kept'); ProcessError; ENDIF;";
        let out = run(&db, dir.path(), &prolog("p", code));
        assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
        assert_eq!(cell(&db, "a2", "v"), CellValue::Number(0.0));
        assert_eq!(cell(&db, "a2", "s"), CellValue::String(String::new()));
        assert_eq!(cell(&db, "a1", "v"), CellValue::Number(1.0));
        assert_eq!(cell(&db, "a1", "s"), CellValue::String("kept".into()));
        db.execute(vec![Op::SetRules { cube: "C".into(), rules: None }]).unwrap();
        assert_eq!(cell(&db, "a1", "v"), CellValue::Number(0.0), "the value beneath the rule went with the rest");
        // A write after the clear, in a transaction of its own.
        let out = run(&db, dir.path(), &prolog("p", "CellPutN(3, 'C', 'a2', 'v');"));
        assert_eq!(out.status, Status::CompletedSuccessfully);
    }
    let db = open();
    assert_eq!(cell(&db, "a1", "v"), CellValue::Number(0.0));
    assert_eq!(cell(&db, "a2", "v"), CellValue::Number(3.0));
    assert_eq!(cell(&db, "a2", "s"), CellValue::String(String::new()));
    assert_eq!(cell(&db, "a1", "s"), CellValue::String("kept".into()));
    // A process that aborts leaves the cube as it was.
    let out = run(&db, dir.path(), &prolog("p", "CubeClearData('C'); ProcessError;"));
    assert_eq!(out.status, Status::Aborted);
    assert_eq!(cell(&db, "a2", "v"), CellValue::Number(3.0));
}

/// A clear is logged ahead of what its process writes afterwards, and
/// after what was written before it, whichever log held those cells: a
/// reopened database is as the running one was.
#[test]
fn cube_clear_data_is_replayed_in_its_place() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("db");
    let reopen = || {
        let mut c = DatabaseConfig::in_dir("P", &data);
        c.storage.sync_mode = SyncMode::Never;
        Database::open(c).unwrap()
    };
    let write = |db: &Database, a: &str, v: f64| {
        let model = db.model();
        let coords = model.resolve(model.cube("C").unwrap(), &[a.into(), "v".into()]).unwrap();
        db.execute(vec![Op::WriteCells {
            cube: "C".into(),
            cells: vec![saltydb_core::CellWrite { coords, value: v.into() }],
        }])
        .unwrap();
    };
    {
        let db = db(&data);
        write(&db, "a1", 5.0);
        write(&db, "a2", 7.0);
        // A clear alone.
        let out = run(&db, dir.path(), &prolog("p", "CubeClearData('C');"));
        assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
        assert_eq!(cell(&db, "Tot", "v"), CellValue::Number(0.0));
    }
    {
        let db = reopen();
        assert_eq!(cell(&db, "Tot", "v"), CellValue::Number(0.0));
        write(&db, "a1", 2.0);
        // Written, cleared and written again by one process.
        let out = run(&db, dir.path(), &prolog("p", "CellPutN(9, 'C', 'a1', 'v'); CubeClearData('C'); CellPutN(4, 'C', 'a2', 'v'); CellIncrementN(1, 'C', 'a2', 'v');"));
        assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
        assert_eq!((cell(&db, "a1", "v"), cell(&db, "a2", "v")), (CellValue::Number(0.0), CellValue::Number(5.0)));
    }
    let db = reopen();
    assert_eq!((cell(&db, "a1", "v"), cell(&db, "a2", "v")), (CellValue::Number(0.0), CellValue::Number(5.0)));
}

/// A process nested past a depth does not compile, rather than being
/// followed until the stack runs out (which would end the server).
#[test]
fn deeply_nested_processes_do_not_compile() {
    let check = |code: String| {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || saltydb_ti::check(&prolog("deep", &code)).map(|e| e.message))
            .unwrap()
            .join()
            .unwrap()
    };
    assert_eq!(check(format!("x = {}1{};", "(".repeat(30), ")".repeat(30))), None);
    let message = check(format!("x = {}1{};", "(".repeat(100_000), ")".repeat(100_000))).expect("refused");
    assert!(message.contains("nested too deeply"), "{message}");
    // (Powers group to the left: a row of them, as of any operator.)
    let message = check(format!("x = 2{};", "^2".repeat(100_000))).expect("refused");
    assert!(message.contains("too many operators in a row"), "{message}");
    // Signs and operators in a row: the same.
    let message = check(format!("x = {}1;", "-".repeat(200_000))).expect("refused");
    assert!(message.contains("nested too deeply"), "{message}");
    assert_eq!(check(format!("x = 1{};", "+1".repeat(1999))), None);
    assert_eq!(check(format!("s = 'a'{};", "|'a'".repeat(1999))), None);
    for code in [
        format!("x = 1{};", "+1".repeat(200_000)),
        format!("s = 'a'{};", "|'a'".repeat(200_000)),
        format!("IF(1=1{}); ENDIF;", " & 1=1".repeat(200_000)),
        format!("x = (1{}){};", "+1".repeat(1200), "+1".repeat(1200)),
    ] {
        let message = check(code).expect("refused");
        assert!(message.contains("too many operators"), "{message}");
    }
}

/// Kept to their file directory, processes neither write, read, delete nor
/// list outside it: by an absolute path, by `..`, or through a link.
#[test]
fn file_functions_kept_to_the_file_directory() {
    let outer = tempfile::tempdir().unwrap();
    let data = outer.path().join("data");
    let files = outer.path().join("files");
    std::fs::create_dir_all(files.join("sub")).unwrap();
    std::fs::write(outer.path().join("secret.txt"), "kept").unwrap();
    let db = db(&data);
    let mut env = env(&files);
    env.files_anywhere = false;
    let quoted = |p: &std::path::Path| p.display().to_string().replace('\'', "''");
    let secret = quoted(&outer.path().join("secret.txt"));
    let run = |code: &str| ti::execute_definition(&db, &prolog("p", code), &[], &env).unwrap();

    // Inside: as ever, `..` that stays inside included.
    let out = run("ASCIIOutput('sub/../in.txt', 'x');\nASCIIOutput('sub/deep.txt', 'y');");
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
    assert!(files.join("in.txt").exists() && files.join("sub").join("deep.txt").exists());
    let inside = quoted(&files.join("in.txt"));
    let out = run(&format!("IF(FileExists('{inside}') = 0); ProcessError; ENDIF;"));
    assert_eq!(out.status, Status::CompletedSuccessfully, "an absolute path inside the directory");

    // Outside: an error each, and nothing touched.
    for code in [
        "ASCIIOutput('../escaped.txt', 'x');".to_string(),
        "ASCIIOutput('sub/../../escaped.txt', 'x');".to_string(),
        format!("ASCIIOutput('{secret}', 'overwritten');"),
        format!("ASCIIDelete('{secret}');"),
        "ASCIIDelete('../secret.txt');".to_string(),
        format!("x = FileExists('{secret}');"),
        "s = WildcardFileSearch('../*.txt', '');".to_string(),
        "RuleLoadFromFile('C', '../secret.txt');".to_string(),
    ] {
        let out = run(&code);
        let failed = match code.starts_with("RuleLoad") {
            true => Status::Aborted,
            false => Status::HasMinorErrors,
        };
        assert_eq!(out.status, failed, "{code}: {:?}", out.log);
    }
    assert!(!outer.path().join("escaped.txt").exists());
    assert_eq!(std::fs::read_to_string(outer.path().join("secret.txt")).unwrap(), "kept");

    // A data source outside is not opened.
    let mut p = prolog("src", "");
    p.data = "n = 1;".into();
    p.data_source.kind = "ASCII".into();
    p.data_source.properties = vec![("dataSourceNameForServer".into(), ti::SourceValue::Text("../secret.txt".into()))];
    let failed = match ti::execute_definition(&db, &p, &[], &env) {
        Ok(out) => out.status != Status::CompletedSuccessfully,
        Err(_) => true,
    };
    assert!(failed, "a data source outside the directory");

    // A link in the directory that points out of it leads nowhere.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outer.path(), files.join("out")).unwrap();
        let out = run("ASCIIOutput('out/escaped.txt', 'x');");
        assert_eq!(out.status, Status::HasMinorErrors);
        assert!(!outer.path().join("escaped.txt").exists());
    }

    // A name that led inside when it was looked at and leads outside when
    // the file is opened (a link put in its place between the two): the
    // open file is outside, and is neither read nor emptied.
    let named = env.resolve("later/secret.txt").unwrap();
    let linked = {
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(outer.path(), files.join("later"));
        // (Without the right to make links, a test machine makes none.)
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_dir(outer.path(), files.join("later"));
        made.is_ok()
    };
    if linked {
        assert!(env.open_read(&named).is_err() && env.open_write(&named).is_err());
        assert_eq!(std::fs::read_to_string(outer.path().join("secret.txt")).unwrap(), "kept");
    }
    // (By the open file itself, whatever it was named.)
    let outside = std::fs::File::open(outer.path().join("secret.txt")).unwrap();
    assert!(env.opened_inside(&outside, &files.join("in.txt")).is_err());
    let inside = std::fs::File::open(files.join("in.txt")).unwrap();
    env.opened_inside(&inside, &files.join("in.txt")).unwrap();
    assert!(env.open_read(&files.join("in.txt")).is_ok());
    // A file opened to write is emptied, inside.
    std::fs::write(files.join("old.txt"), "old").unwrap();
    drop(env.open_write(&files.join("old.txt")).unwrap());
    assert_eq!(std::fs::read_to_string(files.join("old.txt")).unwrap(), "");

    // Not kept to it: as the reference server.
    env.files_anywhere = true;
    env.opened_inside(&outside, &files.join("in.txt")).unwrap();
    let out = ti::execute_definition(&db, &prolog("p", "ASCIIOutput('../escaped.txt', 'x');"), &[], &env).unwrap();
    assert_eq!(out.status, Status::CompletedSuccessfully);
    assert!(outer.path().join("escaped.txt").exists());
}

/// With `Engine.LogOldValues` every logged change carries what its cell
/// held before (security audit R2): single writes, a process's writes (a
/// cell written twice in one run, an increment, a text), and writes in a
/// transaction that also changes the model. Without it, none.
#[test]
fn logged_changes_carry_the_old_values_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("P", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    c.engine.log_old_values = true;
    drop(db(dir.path()));
    let db = Database::open(c).unwrap();
    db.write_cell("C", &["a1".into(), "v".into()], 10.0).unwrap();
    db.write_cell("C", &["a1".into(), "v".into()], 11.0).unwrap();
    let out = run(
        &db,
        dir.path(),
        &prolog(
            "p",
            "CellPutN(20, 'C', 'a1', 'v'); CellPutN(21, 'C', 'a1', 'v'); CellIncrementN(5, 'C', 'a2', 'v');
             CellPutS('x', 'C', 'a1', 's'); CellPutS('y', 'C', 'a1', 's');",
        ),
    );
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
    // With a model change in the same run.
    let out = run(
        &db,
        dir.path(),
        &prolog("q", "DimensionElementInsertDirect('A', '', 'a3', 'N'); CellPutN(30, 'C', 'a1', 'v');"),
    );
    assert_eq!(out.status, Status::CompletedSuccessfully, "{:?}", out.log);
    let mut seen = Vec::new();
    db.logged_changes(|c| {
        if c.cube == "C" {
            seen.push((c.tuple.join("|"), c.old_value, c.value));
        }
        true
    })
    .unwrap();
    let n = |x: f64| CellValue::Number(x);
    let s = |x: &str| CellValue::String(x.into());
    let want = [
        ("a1|v".to_string(), Some(n(0.0)), n(10.0)),
        ("a1|v".into(), Some(n(10.0)), n(11.0)),
        // (A run's numbers are logged as it leaves them: 20 then 21 is one change.)
        ("a1|v".into(), Some(n(11.0)), n(21.0)),
        ("a2|v".into(), Some(n(0.0)), n(5.0)),
        ("a1|s".into(), Some(s("")), s("x")),
        ("a1|s".into(), Some(s("x")), s("y")),
        ("a1|v".into(), Some(n(21.0)), n(30.0)),
    ];
    for w in &want {
        assert!(seen.contains(w), "{w:?} not in {seen:#?}");
    }
    assert_eq!(seen.len(), want.len(), "{seen:#?}");
    // Without the setting: no old values.
    let other = tempfile::tempdir().unwrap();
    let plain = self::db(other.path());
    plain.write_cell("C", &["a1".into(), "v".into()], 1.0).unwrap();
    plain
        .logged_changes(|c| {
            assert_eq!(c.old_value, None);
            true
        })
        .unwrap();
}
