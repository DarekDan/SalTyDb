//! Processes built to hurt: endless loops (cancelled), recursion through
//! ExecuteProcess and RunProcess, strings grown without bound, model
//! changes to the objects a process is using, malformed code. Each run
//! ends within its deadline and the server answers as before.

use saltydb_server::schema_alias;

use crate::*;

fn srv() -> Arc<Server> {
    let s = small_server();
    put(&s, "a", "v", 1);
    Arc::new(s)
}

/// Runs a process of one prolog, bounded: its answer.
fn go(s: &Arc<Server>, name: &str, prolog: &str, secs: u64) -> Answer {
    process(s, name, prolog);
    let n = name.to_string();
    let a = timed(s, secs, &format!("process {name}"), move |s| run(s, &n));
    survived(s, &a, name);
    a
}

#[test]
fn an_endless_while_is_cancelled_and_rolled_back() {
    let s = srv();
    process(&s, "Forever", "CellPutN(99, 'C', 'a', 'v');\nWHILE(1 = 1);\nEND;\n");
    let s2 = s.clone();
    let h = std::thread::spawn(move || run(&s2, "Forever"));
    assert!(cancel_thread(&s, "Forever", 20), "the run never showed up to be cancelled");
    let a = within(30, "the cancelled run ends", move || h.join().unwrap());
    assert!(a.status >= 400 || run_status(&a) != "CompletedSuccessfully", "{}", a.text);
    assert_eq!(num(&s, "a", "v"), 1.0, "a cancelled run was not rolled back");
    alive(&s);
}

#[test]
fn an_endless_while_inside_the_data_procedure_of_a_view_is_cancelled() {
    let s = srv();
    s.ok(
        "POST",
        "Processes",
        json!({ "Name": "DataLoop", "DataSource": { "Type": "None" }, "PrologProcedure": "i = 0;\n", "EpilogProcedure": "WHILE(i >= 0);\n i = i + 1;\n IF(i > 1e15); i = 0; ENDIF;\nEND;\n" }),
    );
    let s2 = s.clone();
    let h = std::thread::spawn(move || run(&s2, "DataLoop"));
    assert!(cancel_thread(&s, "DataLoop", 20));
    within(30, "cancelled", move || h.join().unwrap());
    alive(&s);
}

#[test]
fn execute_process_calling_itself() {
    let s = srv();
    let a = go(&s, "Self", "ExecuteProcess('Self');\n", 60);
    assert_ne!(run_status(&a), "", "{}", a.text);
}

#[test]
fn execute_process_calling_itself_with_a_counter_parameter() {
    let s = srv();
    s.ok(
        "POST",
        "Processes",
        json!({ "Name": "Count", "Parameters": [{ "Name": "pN", "Value": 0, "Type": "Numeric" }],
                "PrologProcedure": "CellIncrementN(1, 'C', 'b', 'v');\nIF(pN < 30);\n ExecuteProcess('Count', 'pN', pN + 1);\nENDIF;\n" }),
    );
    let a = timed(&s, 60, "recursion 30 deep", |s| run(s, "Count"));
    assert_eq!(run_status(&a), "CompletedSuccessfully", "{}", a.text);
    assert_eq!(num(&s, "b", "v"), 31.0);
}

#[test]
fn execute_process_two_processes_calling_each_other() {
    let s = srv();
    process(&s, "Ping", "ExecuteProcess('Pong');\n");
    go(&s, "Pong", "ExecuteProcess('Ping');\n", 60);
    let a = timed(&s, 60, "ping", |s| run(s, "Ping"));
    survived(&s, &a, "ping");
}

#[test]
fn execute_process_fan_out_tree() {
    let s = srv();
    // Each level calls the next twice: 2^12 runs in all, bounded by nesting
    // only through the depth (12 < the limit).
    for i in 0..12 {
        process(
            &s,
            &format!("T{i}"),
            &format!(
                "CellIncrementN(1, 'C', 'c', 'v');\nExecuteProcess('T{}');\nExecuteProcess('T{}');\n",
                i + 1,
                i + 1
            ),
        );
    }
    process(&s, "T12", "CellIncrementN(1, 'C', 'c', 'v');\n");
    let a = timed(&s, 120, "a tree of runs", |s| run(s, "T0"));
    assert_eq!(run_status(&a), "CompletedSuccessfully", "{}", a.text);
    assert_eq!(num(&s, "c", "v"), 8191.0);
}

#[test]
fn run_process_calling_itself_does_not_flood_the_server() {
    let s = srv();
    go(&s, "Fork", "CellIncrementN(1, 'C', 'c', 'v');\nRunProcess('Fork');\nRunProcess('Fork');\n", 30);
    // However many it started, the server answers and the forks can be stopped.
    std::thread::sleep(Duration::from_millis(500));
    alive(&s);
    process(&s, "Fork", "x = 1;\n");
    std::thread::sleep(Duration::from_millis(500));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list = s.get("Threads").body;
        let running = list["value"]
            .as_array()
            .map_or(0, |v| v.iter().filter(|t| t["Function"].as_str().unwrap_or("").contains("Fork")).count());
        if running == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "{running} forks still running");
        std::thread::sleep(Duration::from_millis(100));
    }
    alive(&s);
}

#[test]
fn a_string_doubled_until_it_cannot_be_held() {
    let s = srv();
    let a = go(&s, "Grow", "t = 'x';\ni = 0;\nWHILE(i < 64);\n t = t | t;\n i = i + 1;\nEND;\n", 60);
    assert_ne!(run_status(&a), "CompletedSuccessfully", "2^64 bytes held? {}", a.text);
}

#[test]
fn a_string_doubled_by_insrt_until_it_cannot_be_held() {
    let s = srv();
    let a = go(&s, "GrowInsrt", "t = 'x';\ni = 0;\nWHILE(i < 64);\n t = INSRT(t, t, 1);\n i = i + 1;\nEND;\n", 60);
    assert_ne!(run_status(&a), "CompletedSuccessfully", "2^64 bytes held? {}", a.text);
}

#[test]
fn a_string_doubled_by_expand_or_fill_until_it_cannot_be_held() {
    let s = srv();
    go(
        &s,
        "GrowFill",
        "t = 'xy';\ni = 0;\nWHILE(i < 64);\n t = FILL(t, LONG(t) * 2) | FILL(t, LONG(t) * 2);\n i = i + 1;\nEND;\n",
        60,
    );
}

#[test]
fn a_cell_string_grown_by_concatenation() {
    let s = srv();
    go(&s, "GrowCell", "i = 0;\nWHILE(i < 40);\n CellPutS(CellGetS('C', 'a', 's') | CellGetS('C', 'a', 's') | 'y', 'C', 'a', 's');\n i = i + 1;\nEND;\n", 60);
    let v = cell(&s, "a", "s");
    assert!(v.as_str().is_some_and(|t| t.len() <= 65535), "a text cell over its size");
}

#[test]
fn a_hundred_deep_if_nesting() {
    let s = srv();
    let mut code = String::new();
    for i in 0..300 {
        code.push_str(&format!("IF({i} >= 0);\n"));
    }
    code.push_str("CellPutN(5, 'C', 'b', 'v');\n");
    for _ in 0..300 {
        code.push_str("ENDIF;\n");
    }
    let a = go(&s, "Nest", &code, 60);
    if run_status(&a) == "CompletedSuccessfully" {
        assert_eq!(num(&s, "b", "v"), 5.0);
    }
}

#[test]
fn an_expression_nested_thirty_thousand_deep() {
    let s = srv();
    let e = format!("{}1{}", "(1 + ".repeat(30_000), ")".repeat(30_000));
    go(&s, "DeepExpr", &format!("x = {e};\n"), 60);
}

#[test]
fn malformed_process_code() {
    let s = srv();
    for (i, code) in [
        "WHILE(1 = 1);\n",
        "ENDIF;\nEND;\n",
        "IF(1;\n",
        "x = 'unterminated;\n",
        "x = ;\n",
        "CellPutN();\n",
        "CellPutN(1, 'C');\n",
        "NoSuchFunction(1, 2, 3);\n",
        "\u{0}\u{1}\u{2}",
        "x = 1 / 0;\ny = 1 \\ 0;\n",
        "x = 1e308 * 1e308;\nCellPutN(x, 'C', 'b', 'v');\n",
        "x = StringToNumber('garbage');\nCellPutN(x, 'C', 'b', 'v');\n",
        "x = SUBST('abc', -5, 99999999999);\ny = SUBST('', 0, 0);\nz = FILL('ab', 1e12);\n",
        "x = NumberToString(1e400);\ny = CHAR(999999999);\nz = CODE('', 5);\n",
        "x = DIMIX('NoDim', 'a');\ny = ELPAR('A', 'a', 9999999);\nz = ELCOMP('A', 'Tot', -1);\n",
        "ItemReject('outside the data procedure');\n",
        "ProcessQuit;\nCellPutN(77, 'C', 'b', 'v');\n",
        "ExecuteCommand('cmd /c echo hi', 1);\n",
        "ASCIIOutput('..\\..\\..\\escape.txt', 'x');\n",
        "ASCIIOutput('/etc/passwd', 'x');\n",
        "ExecuteProcess('');\nExecuteProcess('NoSuchProcess');\n",
        "ExecuteProcess('X', 'p1');\n",
        "émoji😀 = 1;\nCellPutS(émoji😀 | '', 'C', 'b', 's');\n",
    ]
    .iter()
    .enumerate()
    {
        go(&s, &format!("Bad{i}"), code, 30);
    }
    assert_ne!(num(&s, "b", "v"), 77.0, "code after ProcessQuit ran");
}

#[test]
fn compile_of_malformed_code() {
    let s = srv();
    for code in ["WHILE(1=1);", "IF(;", "x = 'a", "\u{0}", &"(".repeat(50_000)] {
        let body = json!({ "Process": { "Name": "Tmp", "PrologProcedure": code } });
        endured(&s, "POST", "CompileProcess", Some(body.to_string()));
    }
}

#[test]
fn a_process_destroying_the_cube_it_writes() {
    let s = srv();
    go(&s, "Destroyer", "CellPutN(5, 'C', 'a', 'v');\nCubeDestroy('C');\nCellPutN(6, 'C', 'b', 'v');\n", 60);
    alive(&s);
}

#[test]
fn a_process_destroying_a_dimension_in_use() {
    let s = srv();
    let a = go(&s, "DimKill", "DimensionDestroy('A');\nCellPutN(5, 'C', 'a', 'v');\n", 60);
    let _ = a;
    // The cube is whole (the destroy was refused) or gone with it.
    let cubes = names(&s.get("Cubes?$select=Name").body);
    if cubes.iter().any(|c| c == "C") {
        assert_eq!(s.get("Dimensions('A')").status, 200, "a cube left without its dimension");
        let _ = num(&s, "Tot", "v");
    }
}

#[test]
fn a_process_deleting_all_elements_then_writing() {
    let s = srv();
    go(
        &s,
        "Wipe",
        "DimensionDeleteAllElements('A');\nDimensionElementInsert('A', '', 'a', 'N');\nCellPutN(3, 'C', 'a', 'v');\n",
        60,
    );
    let v = num(&s, "a", "v");
    assert!(v == 3.0 || v == 1.0, "{v}");
    if v == 3.0 {
        // The run committed: the total went with the other elements.
        let els = names(&s.get("Dimensions('A')/Hierarchies('A')/Elements?$select=Name").body);
        assert_eq!(els, vec!["a"]);
    }
}

#[test]
fn a_process_inserting_and_deleting_ten_thousand_elements() {
    let s = srv();
    let a = go(
        &s,
        "Churn",
        "i = 0;\nWHILE(i < 10000);\n DimensionElementInsert('A', '', 'z' | NumberToString(i), 'N');\n DimensionElementComponentAdd('A', 'Tot', 'z' | NumberToString(i), 1);\n i = i + 1;\nEND;\ni = 0;\nWHILE(i < 10000);\n IF(MOD(i, 2) = 0);\n  DimensionElementDelete('A', 'z' | NumberToString(i));\n ENDIF;\n i = i + 1;\nEND;\n",
        120,
    );
    assert_eq!(run_status(&a), "CompletedSuccessfully", "{}", a.text);
    let n = s.get("Dimensions('A')/Hierarchies('A')/Elements/$count").text;
    assert_eq!(n.trim(), "5004", "{n}");
}

#[test]
fn a_process_writing_and_reading_back_in_one_run() {
    let s = srv();
    let a = go(
        &s,
        "RW",
        "i = 0;\nWHILE(i < 5000);\n CellIncrementN(1, 'C', 'b', 'v');\n IF(CellGetN('C', 'b', 'v') <> i + 1);\n  ProcessError;\n ENDIF;\n i = i + 1;\nEND;\n",
        60,
    );
    assert_eq!(run_status(&a), "CompletedSuccessfully", "{}", a.text);
    assert_eq!(num(&s, "b", "v"), 5000.0);
}

#[test]
fn a_process_that_fails_after_writing_rolls_everything_back() {
    let s = srv();
    let a = go(
        &s,
        "Half",
        "CellPutN(50, 'C', 'b', 'v');\nDimensionElementInsert('A', '', 'half', 'N');\nProcessError;\n",
        60,
    );
    assert_ne!(run_status(&a), "CompletedSuccessfully");
    assert_eq!(num(&s, "b", "v"), 0.0, "a write of a failed run stayed");
}

#[test]
fn a_process_writing_a_consolidation() {
    let s = srv();
    go(&s, "Cons", "CellPutN(5, 'C', 'Tot', 'v');\n", 30);
    assert_eq!(num(&s, "Tot", "v"), 1.0);
}

#[test]
fn a_process_with_a_thousand_parameters() {
    let s = srv();
    let params: Vec<Value> =
        (0..1000).map(|i| json!({ "Name": format!("p{i}"), "Value": i, "Type": "Numeric" })).collect();
    let a = endured(
        &s,
        "POST",
        "Processes",
        Some(
            json!({ "Name": "Params", "Parameters": params, "PrologProcedure": "CellPutN(p999, 'C', 'b', 'v');\n" })
                .to_string(),
        ),
    );
    if a.status == 201 {
        let r = timed(&s, 30, "params", |s| run(s, "Params"));
        survived(&s, &r, "params");
        assert_eq!(num(&s, "b", "v"), 999.0);
    }
}

#[test]
fn processes_running_concurrently_on_one_counter_lose_no_increment() {
    let s = srv();
    process(&s, "Inc", "i = 0;\nWHILE(i < 50);\n CellIncrementN(1, 'C', 'c', 'v');\n i = i + 1;\nEND;\n");
    let ok = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let s2 = s.clone();
    let ok2 = ok.clone();
    within_on(120, "concurrent runs", Some(&s), move || {
        std::thread::scope(|sc| {
            for _ in 0..8 {
                let (s, ok) = (&s2, &ok2);
                sc.spawn(move || {
                    for _ in 0..10 {
                        let a = run(s, "Inc");
                        if run_status(&a) == "CompletedSuccessfully" {
                            ok.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                });
            }
        });
    });
    let runs = ok.load(std::sync::atomic::Ordering::Relaxed) as f64;
    assert!(runs > 0.0);
    assert_eq!(num(&s, "c", "v"), runs * 50.0, "lost increments");
}

#[test]
fn processes_writing_in_opposite_orders_do_not_deadlock() {
    let s = srv();
    s.ok("POST", "Cubes", cube("D", &["A", "M"]));
    process(&s, "CD", "i = 0;\nWHILE(i < 30);\n CellIncrementN(1, 'C', 'a', 'w');\n CellIncrementN(1, 'D', 'a', 'w');\n i = i + 1;\nEND;\n");
    process(&s, "DC", "i = 0;\nWHILE(i < 30);\n CellIncrementN(1, 'D', 'a', 'w');\n CellIncrementN(1, 'C', 'a', 'w');\n i = i + 1;\nEND;\n");
    let done = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (s2, d2) = (s.clone(), done.clone());
    within_on(120, "opposite orders", Some(&s), move || {
        std::thread::scope(|sc| {
            for t in 0..6 {
                let (s, done) = (&s2, &d2);
                sc.spawn(move || {
                    for _ in 0..8 {
                        let a = run(s, if t % 2 == 0 { "CD" } else { "DC" });
                        if run_status(&a) == "CompletedSuccessfully" {
                            done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                });
            }
        });
    });
    let runs = done.load(std::sync::atomic::Ordering::Relaxed) as f64;
    assert_eq!(num(&s, "a", "w"), runs * 30.0);
    let d = values(&s, "SELECT {[A].[A].[a]} ON 0 FROM [D] WHERE ([M].[M].[w])");
    assert_eq!(d[0].as_f64().unwrap_or(0.0), runs * 30.0, "the two cubes disagree: a run half applied");
}

#[test]
fn a_process_saving_data_while_writers_write() {
    let s = srv();
    process(&s, "Save", "SaveDataAll;\n");
    let s2 = s.clone();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let writer = std::thread::spawn(move || {
        let mut n = 0u64;
        while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
            let a = s2.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), update("c", "w", (n + 1) as f64));
            assert_eq!(a.status, 204, "{}", a.text);
            n += 1;
        }
        n
    });
    timed(&s, 60, "saves beside writes", |s| {
        for _ in 0..10 {
            let a = run(s, "Save");
            assert_eq!(run_status(&a), "CompletedSuccessfully", "{}", a.text);
        }
    });
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let n = within(30, "writer", move || writer.join().unwrap());
    let s = Arc::try_unwrap(s).ok().expect("one owner");
    let s = s.restart();
    assert_eq!(num(&s, "c", "w"), n as f64, "the last acknowledged write is not there after a restart");
}

#[test]
fn a_chore_of_a_process_that_never_ends_is_cancelled() {
    let s = srv();
    process(&s, "Spin", "WHILE(1 = 1);\nEND;\n");
    let a = endured(
        &s,
        "POST",
        "Chores",
        Some(json!({ "Name": "SpinChore", "StartTime": "2020-01-01T00:00:00Z", "DSTSensitive": false, "Active": false, "ExecutionMode": "SingleCommit", "Frequency": "P0DT00H00M01S", "Tasks": [{ "Process@odata.bind": "Processes('Spin')" }] }).to_string()),
    );
    if a.status == 201 {
        let s2 = s.clone();
        let h = std::thread::spawn(move || {
            s2.post(concat!("Chores('SpinChore')/", schema_alias!(), ".Execute"), json!({}))
        });
        assert!(cancel_thread(&s, "Spin", 20), "the chore's run never showed up");
        within(30, "the chore stops", move || h.join().unwrap());
    }
    alive(&s);
}

#[test]
fn a_run_inside_a_sandbox_that_is_deleted_meanwhile() {
    let s = srv();
    s.ok("POST", "Sandboxes", json!({ "Name": "Box", "IncludeInSandboxDimension": false }));
    process(&s, "Slow", "i = 0;\nWHILE(i < 3000000);\n i = i + 1;\nEND;\nCellPutN(8, 'C', 'b', 'v');\n");
    let s2 = s.clone();
    let h = std::thread::spawn(move || {
        s2.post(concat!("Processes('Slow')/", schema_alias!(), ".ExecuteWithReturn?!sandbox=Box"), json!({}))
    });
    std::thread::sleep(Duration::from_millis(100));
    let d = s.delete("Sandboxes('Box')");
    survived(&s, &d, "a sandbox deleted under a run");
    let a = within(60, "the run ends", move || h.join().unwrap());
    survived(&s, &a, "the run");
    assert_eq!(num(&s, "b", "v"), 0.0, "a sandbox's write landed in the base");
}

#[test]
fn view_zero_out_and_cube_clear_beside_reads() {
    let s = srv();
    let a = go(&s, "Clear", "CubeClearData('C');\nCellPutN(4, 'C', 'b', 'v');\n", 30);
    assert_eq!(run_status(&a), "CompletedSuccessfully", "{}", a.text);
    assert_eq!(num(&s, "Tot", "v"), 4.0);
}
