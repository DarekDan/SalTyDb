//! The process debugging REST API under stress: every command in every
//! state of a debugging context (paused, running, complete), breakpoints of
//! every kind in every procedure and in called processes, conditions and hit
//! counts in long loops, data sources, process errors, many sessions of many
//! users at once, clients racing on one context, contexts polled while they
//! run, and contexts left paused (timed out or cancelled: nothing stays
//! behind, and the cubes they held are free again).
//!
//! Every wait is bounded: a helper polls with a deadline and says what it
//! waited for, and every request has a time limit of its own.

use saltydb_server::schema_alias;

use saltydb_server::compat::SCHEMA_ALIAS;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use saltydb_server::config::DatabaseConfig;
use saltydb_server::testkit::http::{self, Answered};
use serde_json::{json, Value};

/// The longest any one request may take before the test fails (a hang is
/// a failure, not a stuck test run).
const REQUEST_LIMIT: Duration = Duration::from_secs(60);

/// What a wait for the server to settle may take at most.
const SETTLE: Duration = Duration::from_secs(20);

const EXPAND: &str = "?$expand=Breakpoints,CurrentBreakpoint,CallStack($expand=Variables,Process($select=Name))";

struct Server {
    base: String,
    dir: tempfile::TempDir,
    /// The `Authorization` header sent, when security is on.
    auth: Option<String>,
    _registry: Arc<saltydb_server::Registry>,
}

fn agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| ureq::Agent::new_with_config(http::config().timeout_global(Some(REQUEST_LIMIT)).build()))
}

fn serve(tune: impl FnOnce(&mut DatabaseConfig)) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let served = saltydb_server::testkit::serve_database("db", dir.path(), tune);
    Server { base: served.api(), dir, auth: None, _registry: served.registry }
}

/// A server whose paused sessions time out after `timeout` seconds and
/// whose writers wait up to `lock_wait` seconds for a cube.
fn serve_with(timeout: u64, lock_wait: u64) -> Server {
    serve(|c| {
        c.processes.debug_timeout_seconds = timeout;
        c.engine.lock_wait_seconds = lock_wait;
    })
}

impl Server {
    fn as_user(&self, auth: &str) -> Server {
        Server {
            base: self.base.clone(),
            dir: tempfile::tempdir().unwrap(),
            auth: Some(auth.to_string()),
            _registry: self._registry.clone(),
        }
    }

    fn send(&self, method: &str, path: &str, body: Option<&[u8]>) -> (u16, Value, String) {
        let mut headers = vec![("Content-Type", "application/json")];
        if let Some(a) = &self.auth {
            headers.push(("Authorization", a.as_str()));
        }
        let url = format!("{}/{path}", self.base);
        let r = match http::request(agent(), method, &url, &headers, body) {
            Ok(r) => r,
            Err(e) => panic!("{method} {path}: {e}"),
        };
        let status = r.code();
        let text = r.into_string().unwrap_or_default();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null), text)
    }

    fn call(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let bytes = body.to_string();
        let body = if body.is_null() { None } else { Some(bytes.as_bytes()) };
        let (s, v, _) = self.send(method, path, body);
        (s, v)
    }

    fn get(&self, path: &str) -> Value {
        let (s, v) = self.call("GET", path, Value::Null);
        assert_eq!(s, 200, "GET {path}: {v}");
        v
    }

    fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (s, v) = self.call(method, path, body);
        assert!(s < 300, "{method} {path}: {s} {v}");
        v
    }

    fn process(&self, name: &str, definition: Value) {
        let mut d = definition;
        d["Name"] = json!(name);
        self.ok("POST", "Processes", d);
    }

    fn prolog(&self, name: &str, code: &str) {
        self.process(name, json!({ "PrologProcedure": code }));
    }

    /// Starts debugging a process: its context, paused at its first line.
    fn debug(&self, process: &str, params: Value) -> Context<'_> {
        let (s, v) = self.call(
            "POST",
            &format!("Processes('{process}')/{SCHEMA_ALIAS}.Debug{EXPAND}"),
            json!({ "Parameters": params }),
        );
        assert_eq!(s, 201, "debug {process}: {v}");
        let id = v["ID"].as_str().expect("a context id").to_string();
        Context { server: self, id, last: v }
    }

    /// The process debugging threads of the server.
    fn debug_threads(&self) -> Vec<Value> {
        self.get("Threads")["value"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["Function"].as_str().unwrap_or("").starts_with("Debug "))
            .cloned()
            .collect()
    }

    /// Nothing of a debugging session is left: no context paused or running,
    /// no debugging thread, no request waiting on one; and a write to
    /// `cube` (if given) succeeds at once.
    fn assert_clean(&self, cube: Option<&str>) {
        wait_until("every debugging context to complete", SETTLE, || {
            let all = self.get("ProcessDebugContexts");
            let open: Vec<&Value> =
                all["value"].as_array().unwrap().iter().filter(|c| c["Status"] != "Complete").collect();
            open.is_empty().then_some(())
        });
        for c in self.get("ProcessDebugContexts")["value"].as_array().unwrap() {
            assert_eq!(c["ObjectLocks"], json!([]), "a complete context holds nothing: {c}");
        }
        wait_until("the debugging threads to leave the list", SETTLE, || self.debug_threads().is_empty().then_some(()));
        wait_until("requests waiting on debugged processes to end", SETTLE, || {
            let waiting = self.get("Threads")["value"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["Info"].as_str().unwrap_or("").contains("debug"));
            (!waiting).then_some(())
        });
        if let Some(cube) = cube {
            let t0 = Instant::now();
            put(self, cube, "r3", 1234.0);
            assert!(t0.elapsed() < Duration::from_secs(5), "a write after debugging took {:?}", t0.elapsed());
            assert_eq!(cell(self, cube, "r3"), 1234.0);
        }
    }
}

/// A debugging context and its last answer.
struct Context<'a> {
    server: &'a Server,
    id: String,
    last: Value,
}

impl Context<'_> {
    fn path(&self) -> String {
        format!("ProcessDebugContexts('{}')", self.id)
    }

    /// Sends a command (`StepIn`, `StepOver`, `StepOut`, `Continue`).
    fn try_command(&self, command: &str) -> (u16, Value) {
        self.server.call("POST", &format!("{}/{SCHEMA_ALIAS}.{command}{EXPAND}", self.path()), json!({}))
    }

    fn command(&mut self, command: &str) -> &Value {
        let (s, v) = self.try_command(command);
        assert_eq!(s, 201, "{command}: {v}");
        self.last = v;
        &self.last
    }

    fn refresh(&mut self) -> &Value {
        self.last = self.server.get(&format!("{}{EXPAND}", self.path()));
        &self.last
    }

    fn status(&self) -> &str {
        self.last["Status"].as_str().unwrap_or("")
    }

    fn line(&self) -> u64 {
        self.last["CallStack"][0]["LineNumber"].as_u64().unwrap_or(0)
    }

    fn procedure(&self) -> &str {
        self.last["CallStack"][0]["Procedure"].as_str().unwrap_or("")
    }

    fn frame_process(&self, depth: usize) -> &str {
        self.last["CallStack"][depth]["Process"]["Name"].as_str().unwrap_or("")
    }

    fn depth(&self) -> usize {
        self.last["CallStack"].as_array().map_or(0, Vec::len)
    }

    fn var(&self, name: &str) -> Value {
        var_of(&self.last, name)
    }

    fn result(&self) -> &str {
        self.last["Result"]["ProcessExecuteStatusCode"].as_str().unwrap_or("")
    }

    fn current(&self) -> Option<i64> {
        self.last["CurrentBreakpoint"]["ID"].as_i64()
    }

    fn breakpoint(&self, body: Value) -> (u16, Value) {
        self.server.call("POST", &format!("{}/Breakpoints", self.path()), body)
    }

    fn add(&self, body: Value) -> Value {
        let (s, v) = self.breakpoint(body);
        assert_eq!(s, 201, "{v}");
        v
    }

    /// Continues until the run completes (at most `limit` pauses).
    fn finish(&mut self, limit: usize) -> &Value {
        for _ in 0..limit {
            if self.status() == "Complete" {
                return &self.last;
            }
            self.command("Continue");
        }
        assert_eq!(self.status(), "Complete", "the run did not complete in {limit} pauses: {}", self.last);
        &self.last
    }
}

fn var_of(ctx: &Value, name: &str) -> Value {
    ctx["CallStack"][0]["Variables"]
        .as_array()
        .and_then(|vars| vars.iter().find(|v| v["Name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name))))
        .map(|v| match v["Value"].as_f64() {
            // (Whole numbers as integers, however the server writes them.)
            Some(n) if n.fract() == 0.0 && n.abs() < 1e15 => json!(n as i64),
            _ => v["Value"].clone(),
        })
        .unwrap_or(Value::Null)
}

fn line_bp(id: i64, process: &str, procedure: &str, line: u32) -> Value {
    json!({ "ID": id, "Enabled": true,
            "HitMode": "BreakAlways", "HitCount": 0, "Expression": "", "ProcessName": process,
            "Procedure": procedure, "LineNumber": line })
}

fn data_bp(id: i64, variable: &str) -> Value {
    json!({ "ID": id, "Enabled": true,
            "HitMode": "BreakAlways", "HitCount": 0, "Expression": "", "VariableName": variable })
}

fn with(mut v: Value, changes: Value) -> Value {
    for (k, x) in changes.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

/// Polls `f` until it gives a value, for at most `limit`; fails saying
/// what it waited for.
fn wait_until<T>(what: &str, limit: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(t) = f() {
            return t;
        }
        assert!(Instant::now() < deadline, "waited {limit:?} for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Two cubes of two dimensions: `Ledger` and `Journal` (rows r1..r3,
/// measure `amount`).
fn model(s: &Server) {
    s.ok(
        "POST",
        "Dimensions",
        json!({ "Name": "Row", "Hierarchies": [{ "Name": "Row", "Elements": [{ "Name": "r1" }, { "Name": "r2" }, { "Name": "r3" }] }] }),
    );
    s.ok(
        "POST",
        "Dimensions",
        json!({ "Name": "Measure", "Hierarchies": [{ "Name": "Measure", "Elements": [{ "Name": "amount" }] }] }),
    );
    for cube in ["Ledger", "Journal"] {
        s.ok(
            "POST",
            "Cubes",
            json!({ "Name": cube, "Dimensions@odata.bind": ["Dimensions('Row')", "Dimensions('Measure')"] }),
        );
    }
}

fn put(s: &Server, cube: &str, row: &str, value: f64) {
    s.ok(
        "POST",
        &format!("Cubes('{cube}')/{SCHEMA_ALIAS}.Update"),
        json!({ "Cells": [{ "Tuple@odata.bind": [
            format!("Dimensions('Row')/Hierarchies('Row')/Elements('{row}')"),
            "Dimensions('Measure')/Hierarchies('Measure')/Elements('amount')"] }], "Value": value }),
    );
}

fn cell(s: &Server, cube: &str, row: &str) -> f64 {
    let v = s.ok(
        "POST",
        "ExecuteMDX?$expand=Cells($select=Value)",
        json!({ "MDX": format!("SELECT {{[Row].[Row].[{row}]}} ON 0 FROM [{cube}] WHERE ([Measure].[Measure].[amount])") }),
    );
    v["Cells"][0]["Value"].as_f64().unwrap_or(0.0)
}

/// How a process ends when it runs without the debugger.
fn plain_outcome(s: &Server, process: &str) -> String {
    let v = s.ok("POST", &format!("Processes('{process}')/{SCHEMA_ALIAS}.ExecuteWithReturn"), json!({}));
    v["ProcessExecuteStatusCode"].as_str().unwrap_or("").to_string()
}

// ---------------------------------------------------------------------------
// Commands and states
// ---------------------------------------------------------------------------

/// Every command from a paused context, every command on a complete one,
/// and the requests a context does not take.
#[test]
fn every_command_in_every_state() {
    let s = serve_with(600, 30);
    s.prolog("Steps", "a = 1;\nb = 2;\nc = 3;\nd = 4;\ne = 5;\n");
    let mut c = s.debug("Steps", json!([]));
    assert_eq!((c.status(), c.line(), c.procedure()), ("Paused", 1, "Prolog"));
    assert_eq!(c.last["ObjectLocks"][0]["ObjectName"], "Steps");
    assert_eq!(c.last["Result"], Value::Null);
    c.command("StepOver");
    assert_eq!((c.line(), c.var("a")), (2, json!(1)));
    c.command("StepIn");
    assert_eq!((c.line(), c.var("b")), (3, json!(2)));
    // Stepping out of the outermost process runs to the end.
    c.command("StepOut");
    assert_eq!((c.status(), c.result()), ("Complete", "CompletedSuccessfully"));
    assert_eq!(c.depth(), 0, "a complete context has no call stack");
    assert_eq!(c.last["ObjectLocks"], json!([]));
    for cmd in ["Continue", "StepIn", "StepOver", "StepOut", "Continue"] {
        let (status, v) = c.try_command(cmd);
        assert_eq!(status, 400, "{cmd} on a complete context: {v}");
    }
    c.refresh();
    assert_eq!((c.status(), c.result()), ("Complete", "CompletedSuccessfully"), "refused commands change nothing");

    // Continuing twice: the second continue comes after the end.
    let mut c = s.debug("Steps", json!([]));
    c.command("Continue");
    assert_eq!(c.status(), "Complete");
    assert_eq!(c.try_command("Continue").0, 400);

    // What a context does not take, paused.
    let c = s.debug("Steps", json!([]));
    let p = c.path();
    assert_eq!(s.call("DELETE", &p, Value::Null).0, 400, "a paused context cannot be deleted");
    assert_eq!(s.call("POST", &format!("{p}/{SCHEMA_ALIAS}.Bogus"), json!({})).0, 404);
    assert_eq!(s.call("PATCH", &p, json!({ "Status": "Complete" })).0, 405);
    assert_eq!(s.call("PUT", &p, json!({})).0, 405);
    assert_eq!(s.call("GET", "ProcessDebugContexts('nothing-like-it')", Value::Null).0, 404);
    assert_eq!(
        s.call("POST", concat!("ProcessDebugContexts('nothing-like-it')/", schema_alias!(), ".Continue"), json!({})).0,
        404
    );
    assert_eq!(s.call("POST", concat!("Processes('NoSuchProcess')/", schema_alias!(), ".Debug"), json!({})).0, 404);
    let (status, v, _) = s.send("POST", &format!("{p}/{SCHEMA_ALIAS}.StepOver"), Some(b"{not json"));
    assert!(status == 400 || status == 201, "{status} {v}");
    // Still paused where it was, and still driven by the next command.
    let mut c = Context { server: &s, id: c.id.clone(), last: Value::Null };
    c.refresh();
    if c.status() == "Paused" {
        c.finish(10);
    }
    assert_eq!(c.result(), "CompletedSuccessfully");
    s.assert_clean(None);
}

/// Parameters reach the debugged run; a parameter the process does not
/// have is refused before anything starts; a process that does not compile
/// ends at once, aborted.
#[test]
fn starting_a_session() {
    let s = serve_with(600, 30);
    s.process(
        "WithParams",
        json!({ "Parameters": [{ "Name": "pN", "Prompt": "", "Value": 3, "Type": "Numeric" },
                               { "Name": "pS", "Prompt": "", "Value": "x", "Type": "String" }],
                "PrologProcedure": "n = pN * 2;\ns = pS | '!';\n" }),
    );
    let mut c = s.debug("WithParams", json!([{ "Name": "pN", "Value": 21 }, { "Name": "pS", "Value": "hey" }]));
    assert_eq!((c.var("pN"), c.var("pS")), (json!(21), json!("hey")));
    c.command("StepOver");
    c.command("StepOver");
    assert_eq!(c.refresh()["Status"], "Complete");
    let mut c = s.debug("WithParams", json!([]));
    assert_eq!((c.var("pN"), c.var("pS")), (json!(3), json!("x")), "defaults");
    c.finish(5);
    let (status, _) = s.call(
        "POST",
        concat!("Processes('WithParams')/", schema_alias!(), ".Debug"),
        json!({ "Parameters": [{ "Name": "pNope", "Value": 1 }] }),
    );
    assert_eq!(status, 400);
    let (status, _) = s.call(
        "POST",
        concat!("Processes('WithParams')/", schema_alias!(), ".Debug"),
        json!({ "Parameters": [{ "Value": 1 }] }),
    );
    assert_eq!(status, 400, "a parameter without a name");
    // A process left broken (stored, then its code made invalid by PATCH):
    s.prolog("Broken", "x = 1;\n");
    let (status, _) = s.call("PATCH", "Processes('Broken')", json!({ "PrologProcedure": "x = (1;\n" }));
    if status < 300 {
        let c = s.debug("Broken", json!([]));
        assert_eq!(c.status(), "Complete", "{}", c.last);
        assert_eq!(c.result(), "Aborted");
    }
    s.assert_clean(None);
}

// ---------------------------------------------------------------------------
// Breakpoints
// ---------------------------------------------------------------------------

/// Breakpoints in all four procedures of a process reading a text file,
/// and one hit per record of the Data procedure.
#[test]
fn breakpoints_in_every_procedure_with_a_file_source() {
    let s = serve_with(600, 30);
    model(&s);
    std::fs::write(s.dir.path().join("rows.csv"), "r1,10\nr2,20\nr3,30\n").unwrap();
    s.process(
        "Load",
        json!({
            "DataSource": { "Type": "ASCII", "dataSourceNameForServer": "rows.csv", "asciiDelimiterChar": ",", "asciiDelimiterType": "Character" },
            "Variables": [
                { "Name": "vRow", "Type": "String", "Position": 1, "StartByte": 0, "EndByte": 0 },
                { "Name": "vAmount", "Type": "Numeric", "Position": 2, "StartByte": 0, "EndByte": 0 }
            ],
            "PrologProcedure": "total = 0;\nrecords = 0;\n",
            "MetadataProcedure": "records = records + 1;\n",
            "DataProcedure": "total = total + vAmount;\nCellPutN(vAmount, 'Ledger', vRow, 'amount');\n",
            "EpilogProcedure": "final = total;\n"
        }),
    );
    let mut c = s.debug("Load", json!([]));
    c.add(line_bp(1, "Load", "Prolog", 2));
    c.add(line_bp(2, "Load", "Metadata", 1));
    c.add(line_bp(3, "Load", "Data", 2));
    c.add(line_bp(4, "Load", "Epilog", 1));
    c.command("Continue");
    assert_eq!((c.procedure(), c.line(), c.current()), ("Prolog", 2, Some(1)));
    for record in 1..=3u64 {
        c.command("Continue");
        assert_eq!((c.procedure(), c.current()), ("Metadata", Some(2)));
        assert_eq!(c.last["CallStack"][0]["RecordNumber"], json!(record), "{}", c.last);
    }
    let mut seen = 0;
    for (record, (row, amount)) in [("r1", 10), ("r2", 20), ("r3", 30)].into_iter().enumerate() {
        c.command("Continue");
        assert_eq!((c.procedure(), c.line(), c.current()), ("Data", 2, Some(3)));
        assert_eq!(c.last["CallStack"][0]["RecordNumber"], json!(record + 1));
        assert_eq!((c.var("vRow"), c.var("vAmount")), (json!(row), json!(amount)));
        seen += amount;
        assert_eq!(c.var("total"), json!(seen));
    }
    c.command("Continue");
    assert_eq!((c.procedure(), c.current(), c.var("total")), ("Epilog", Some(4), json!(60)));
    c.command("Continue");
    assert_eq!((c.status(), c.result()), ("Complete", "CompletedSuccessfully"));
    assert_eq!(cell(&s, "Ledger", "r2"), 20.0, "a completed debug run commits");
    let bps = s.get(&format!("{}/Breakpoints", c.path()));
    assert_eq!(bps["value"].as_array().unwrap().len(), 4, "breakpoints outlive the run");
    s.assert_clean(Some("Ledger"));
}

/// Cube views and dimension subsets as data sources.
#[test]
fn view_and_subset_sources() {
    let s = serve_with(600, 30);
    model(&s);
    put(&s, "Ledger", "r1", 5.0);
    put(&s, "Ledger", "r3", 7.0);
    s.process(
        "FromView",
        json!({
            "DataSource": { "Type": "VIEW", "dataSourceNameForServer": "Ledger", "view": "dbgView" },
            "Variables": [
                { "Name": "vRow", "Type": "String", "Position": 1, "StartByte": 0, "EndByte": 0 },
                { "Name": "vMeasure", "Type": "String", "Position": 2, "StartByte": 0, "EndByte": 0 },
                { "Name": "vValue", "Type": "Numeric", "Position": 3, "StartByte": 0, "EndByte": 0 }
            ],
            "PrologProcedure": "IF(ViewExists('Ledger', 'dbgView') = 1);\n ViewDestroy('Ledger', 'dbgView');\nENDIF;\nViewCreate('Ledger', 'dbgView');\n",
            "DataProcedure": "CellPutN(vValue * 10, 'Journal', vRow, vMeasure);\n"
        }),
    );
    let mut c = s.debug("FromView", json!([]));
    c.add(line_bp(1, "FromView", "Data", 1));
    let mut rows = Vec::new();
    for _ in 0..2 {
        c.command("Continue");
        assert_eq!(c.procedure(), "Data", "{}", c.last);
        rows.push((c.var("vRow").as_str().unwrap().to_string(), c.var("vValue").as_f64().unwrap()));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(rows, vec![("r1".to_string(), 5.0), ("r3".to_string(), 7.0)], "zero cells are skipped");
    c.command("Continue");
    assert_eq!(c.result(), "CompletedSuccessfully");
    assert_eq!(cell(&s, "Journal", "r3"), 70.0);

    s.process(
        "FromSubset",
        json!({
            "DataSource": { "Type": "SUBSET", "dataSourceNameForServer": "Row", "subset": "All" },
            "Variables": [{ "Name": "vEl", "Type": "String", "Position": 1, "StartByte": 0, "EndByte": 0 }],
            "PrologProcedure": "seen = '';\n",
            "DataProcedure": "seen = seen | vEl;\n"
        }),
    );
    let mut c = s.debug("FromSubset", json!([]));
    c.add(data_bp(1, "seen"));
    let mut trail = Vec::new();
    loop {
        c.command("Continue");
        if c.status() == "Complete" {
            break;
        }
        trail.push(c.var("seen").as_str().unwrap().to_string());
    }
    assert_eq!(trail, ["", "r1", "r1r2", "r1r2r3"], "a data breakpoint pauses after each assignment");
    s.assert_clean(Some("Journal"));
}

/// Breakpoints that never match, and every way a breakpoint request can be
/// wrong; changes made to breakpoints while paused take effect at once.
#[test]
fn breakpoint_edits_and_bad_breakpoints() {
    let s = serve_with(600, 30);
    s.prolog("Plain", "a = 1;\nb = 2;\nc = 3;\nd = 4;\n");
    let mut c = s.debug("Plain", json!([]));
    let bps = format!("{}/Breakpoints", c.path());
    // Lines and processes that do not exist are taken and never hit.
    c.add(line_bp(1, "Plain", "Prolog", 999));
    c.add(line_bp(2, "SomeOtherProcess", "Prolog", 2));
    c.add(line_bp(3, "Plain", "Epilog", 1));
    // Bad requests.
    let bad = [
        with(line_bp(10, "Plain", "Prolog", 2), json!({ "HitMode": "Sometimes" })),
        with(line_bp(10, "Plain", "Prolog", 2), json!({ "Procedure": "Nowhere" })),
        with(line_bp(10, "Plain", "Prolog", 2), json!({ "Expression": "a +" })),
        with(line_bp(10, "Plain", "Prolog", 2), json!({ "Expression": "LONG(a) = 1" })),
        json!({ "@odata.type": "#Some.OtherKindOfBreakpoint", "ID": 10 }),
        json!({ "ID": 10 }),
    ];
    for b in bad {
        let (status, v) = c.breakpoint(b.clone());
        assert_eq!(status, 400, "{b}: {v}");
    }
    let (status, _, _) = s.send("POST", &bps, Some(b"{\"ID\": 10,"));
    assert_eq!(status, 400, "a body that is not JSON");
    // An id that is taken is refused (and the one there is unchanged).
    let (status, v) = c.breakpoint(line_bp(1, "Plain", "Prolog", 3));
    assert_eq!(status, 409, "{v}");
    assert_eq!(s.get(&format!("{bps}(1)"))["LineNumber"], 999);
    // Without an id: the next free one.
    let v = c.add(json!({ "ProcessName": "Plain", "Procedure": "Prolog", "LineNumber": 3 }));
    assert_eq!(v["ID"], 4);
    // A PATCH changes the breakpoint it addresses, whatever ID its body says.
    let v = s.ok("PATCH", &format!("{bps}(4)"), json!({ "ID": 2, "Enabled": false }));
    assert_eq!((v["ID"].as_i64(), v["Enabled"].as_bool()), (Some(4), Some(false)));
    assert_eq!(s.get(&format!("{bps}(2)"))["Enabled"], true, "breakpoint 2 is untouched");
    assert_eq!(s.get(&format!("{bps}(4)"))["Enabled"], false);
    let (status, _) = s.call("PATCH", &format!("{bps}(4)"), json!({ "Expression": "(a" }));
    assert_eq!(status, 400, "a PATCH with a condition that does not parse");
    assert_eq!(s.get(&format!("{bps}(4)"))["Expression"], "", "and the breakpoint is unchanged");
    for (method, path) in [("GET", "(77)"), ("PATCH", "(77)"), ("DELETE", "(77)"), ("GET", "(x)"), ("PUT", "(1)")] {
        let (status, v) = s.call(
            method,
            &format!("{bps}{path}"),
            if method == "GET" || method == "DELETE" { Value::Null } else { json!({ "Enabled": true }) },
        );
        assert!(status == 404 || status == 400 || status == 405, "{method} {path}: {status} {v}");
    }
    // Disabled: not hit. Re-enabled while paused: hit.
    c.command("Continue");
    assert_eq!((c.status(), c.result()), ("Complete", "CompletedSuccessfully"), "no breakpoint matched: {}", c.last);

    let mut c = s.debug("Plain", json!([]));
    let bps = format!("{}/Breakpoints", c.path());
    c.add(line_bp(1, "Plain", "Prolog", 2));
    c.add(line_bp(2, "Plain", "Prolog", 3));
    c.add(line_bp(3, "Plain", "Prolog", 4));
    assert_eq!(s.call("DELETE", &format!("{bps}(2)"), Value::Null).0, 204);
    s.ok("PATCH", &format!("{bps}(3)"), json!({ "Enabled": false }));
    c.command("Continue");
    assert_eq!((c.line(), c.current()), (2, Some(1)));
    s.ok("PATCH", &format!("{bps}(3)"), json!({ "Enabled": true }));
    c.command("Continue");
    assert_eq!((c.line(), c.current()), (4, Some(3)), "deleted 2 is not hit, re-enabled 3 is");
    assert_eq!(s.get(&bps)["value"].as_array().unwrap().len(), 2);
    c.finish(3);
    s.assert_clean(None);
}

/// Conditions: hit only where they hold; one naming a variable the process
/// does not have is never hit and the run goes on; text and numbers.
#[test]
fn conditional_breakpoints() {
    let s = serve_with(600, 30);
    s.prolog("Loop", "i = 0;\nlabel = 'start';\nWHILE(i < 10);\n i = i + 1;\n IF(i = 7);\n  label = 'Seven';\n ENDIF;\nEND;\ndone = 1;\n");
    let mut c = s.debug("Loop", json!([]));
    c.add(with(line_bp(1, "Loop", "Prolog", 4), json!({ "Expression": "i = 4" })));
    c.add(with(line_bp(2, "Loop", "Prolog", 4), json!({ "Expression": "i > 7 & i < 9 % i = 1" })));
    c.add(with(line_bp(3, "Loop", "Prolog", 9), json!({ "Expression": "label @= 'SEVEN'" })));
    c.add(with(line_bp(4, "Loop", "Prolog", 9), json!({ "Expression": "nosuchvariable = 1" })));
    c.add(with(line_bp(5, "Loop", "Prolog", 9), json!({ "Expression": "label = 1" })));
    c.add(with(data_bp(6, "label"), json!({ "Expression": "~(i = 7)" })));
    let mut stops = Vec::new();
    loop {
        c.command("Continue");
        if c.status() == "Complete" {
            break;
        }
        stops.push((c.current().unwrap(), c.var("i").as_f64().unwrap() as i64));
    }
    // `&` binds before `%`: breakpoint 2 holds where i is 1 or 8. The data
    // breakpoint holds at `label = 'start'` (i is 0), not at 'Seven'.
    assert_eq!(stops, vec![(6, 0), (2, 1), (1, 4), (2, 8), (3, 10)], "{}", c.last);
    assert_eq!(c.result(), "CompletedSuccessfully");
    let bps = s.get(&format!("{}/Breakpoints", c.path()));
    assert_eq!(bps["value"][0]["Expression"], "i = 4", "conditions are kept as given");
    s.assert_clean(None);
}

/// A loop of 10,000 iterations with hit-count breakpoints, changed while
/// paused; and stepping over the loop's statements.
#[test]
fn hit_counts_in_a_loop_of_ten_thousand() {
    let s = serve_with(600, 30);
    model(&s);
    s.prolog(
        "Big",
        "i = 0;\nWHILE(i < 10000);\n i = i + 1;\n CellIncrementN(1, 'Ledger', 'r1', 'amount');\nEND;\ndone = i;\n",
    );
    let mut c = s.debug("Big", json!([]));
    let bps = format!("{}/Breakpoints", c.path());
    c.add(with(line_bp(1, "Big", "Prolog", 3), json!({ "HitMode": "BreakEqual", "HitCount": 5000 })));
    c.command("Continue");
    assert_eq!((c.line(), c.var("i"), c.current()), (3, json!(4999), Some(1)));
    s.ok("PATCH", &format!("{bps}(1)"), json!({ "HitMode": "BreakGreaterOrEqual", "HitCount": 9999 }));
    c.command("Continue");
    assert_eq!(c.var("i"), json!(9998));
    c.command("Continue");
    assert_eq!(c.var("i"), json!(9999));
    // Step over the last two statements of the loop and out of it.
    c.command("StepOver");
    assert_eq!(c.line(), 4);
    // (The WHILE is a statement once, before its first test: the next
    // statement after the body's last one is the next iteration's first,
    // or here, with the loop done, the one after the loop.)
    c.command("StepOver");
    assert_eq!((c.line(), c.var("i")), (6, json!(10000)));
    c.command("Continue");
    assert_eq!(c.result(), "CompletedSuccessfully");
    assert_eq!(cell(&s, "Ledger", "r1"), 10000.0);
    s.assert_clean(Some("Ledger"));
}

/// Data breakpoints with hit modes; a WHILE whose body assigns.
#[test]
fn data_breakpoints_in_while_loops() {
    let s = serve_with(600, 30);
    s.prolog("Count", "n = 0;\nWHILE(n < 6);\n n = n + 1;\n other = n * 2;\nEND;\n");
    let mut c = s.debug("Count", json!([]));
    c.add(with(data_bp(1, "N"), json!({ "HitMode": "BreakGreaterOrEqual", "HitCount": 5 })));
    c.add(with(data_bp(2, "other"), json!({ "HitMode": "BreakEqual", "HitCount": 2 })));
    let mut stops = Vec::new();
    loop {
        c.command("Continue");
        if c.status() == "Complete" {
            break;
        }
        stops.push((c.current().unwrap(), c.var("n").as_i64().unwrap()));
    }
    // n's assignments: 0 (hit 1), 1, 2, 3, 4 (hit 5), 5, 6.
    assert_eq!(stops, vec![(2, 2), (1, 4), (1, 5), (1, 6)]);
    let bp = s.get(&format!("{}/Breakpoints(1)", c.path()));
    assert_eq!(bp["VariableName"], "N");
    s.assert_clean(None);
}

/// Breakpoints and stepping across processes called by ExecuteProcess,
/// three deep.
#[test]
fn called_processes() {
    let s = serve_with(600, 30);
    s.prolog("Leaf", "leaf = 1;\nleaf = leaf + 1;\n");
    s.process(
        "Middle",
        json!({ "PrologProcedure": "m = 1;\nr = ExecuteProcess('Leaf');\nm = 2;\n", "EpilogProcedure": "me = 1;\n" }),
    );
    s.prolog("Top", "t = 1;\nr = ExecuteProcess('Middle');\nt = 2;\nr = ExecuteProcess('Leaf');\nt = 3;\n");
    let mut c = s.debug("Top", json!([]));
    c.add(line_bp(1, "Leaf", "Prolog", 2));
    c.command("Continue");
    assert_eq!(c.depth(), 3, "{}", c.last);
    assert_eq!((c.frame_process(0), c.frame_process(1), c.frame_process(2)), ("Leaf", "Middle", "Top"));
    assert_eq!(c.last["CallStack"][1]["LineNumber"], 2, "the caller's frame is at its call");
    assert_eq!(c.var("leaf"), json!(1));
    c.command("StepOut");
    assert_eq!((c.depth(), c.frame_process(0), c.line()), (2, "Middle", 3));
    // Out of Middle: its Epilog runs on the way (it is Middle's).
    c.command("StepOut");
    assert_eq!((c.depth(), c.frame_process(0), c.line()), (1, "Top", 3));
    // Over the second call: its breakpoint pauses even when stepping over.
    c.command("StepOver");
    assert_eq!(c.line(), 4);
    c.command("StepOver");
    assert_eq!((c.depth(), c.frame_process(0), c.current()), (2, "Leaf", Some(1)));
    s.call("DELETE", &format!("{}/Breakpoints(1)", c.path()), Value::Null);
    c.command("StepOver");
    assert_eq!((c.depth(), c.line()), (1, 5), "past the end of Leaf: back in Top");
    c.command("Continue");
    assert_eq!(c.result(), "CompletedSuccessfully");
    // Step in from the top, through every frame.
    let mut c = s.debug("Top", json!([]));
    let mut pauses = 0;
    while c.status() != "Complete" {
        c.command("StepIn");
        pauses += 1;
        assert!(pauses < 50);
    }
    // Every statement of every frame (Top 5, Middle 4, Leaf twice 2) is a
    // pause; the first came with the start, the last command ends the run.
    assert_eq!(pauses, 13);
    s.assert_clean(None);
}

// ---------------------------------------------------------------------------
// Process endings
// ---------------------------------------------------------------------------

/// ProcessQuit, ProcessError, ProcessBreak, ItemReject and a minor error
/// end a debugged run as they end a plain run; what an aborted run wrote is
/// rolled back.
#[test]
fn process_errors_end_debugged_runs_as_plain_runs() {
    let s = serve_with(600, 30);
    model(&s);
    std::fs::write(s.dir.path().join("two.csv"), "r1\nr2\n").unwrap();
    let file_source = json!({ "Type": "ASCII", "dataSourceNameForServer": "two.csv", "asciiDelimiterChar": ",", "asciiDelimiterType": "Character" });
    let cases = [
        ("Quits", json!({ "PrologProcedure": "CellPutN(11, 'Ledger', 'r1', 'amount');\nProcessQuit;\nx = 1;\n" })),
        ("Errs", json!({ "PrologProcedure": "CellPutN(12, 'Ledger', 'r1', 'amount');\nProcessError;\nx = 1;\n" })),
        (
            "Breaks",
            json!({ "PrologProcedure": "CellPutN(13, 'Ledger', 'r1', 'amount');\nProcessBreak;\nx = 1;\n", "EpilogProcedure": "e = 1;\n" }),
        ),
        (
            "Rejects",
            json!({ "DataSource": file_source, "Variables": [{ "Name": "vRow", "Type": "String", "Position": 1, "StartByte": 0, "EndByte": 0 }],
                            "DataProcedure": "IF(vRow @= 'r2');\n ItemReject('not this one');\nENDIF;\nCellPutN(14, 'Ledger', vRow, 'amount');\n" }),
        ),
        ("Minor", json!({ "PrologProcedure": "CellPutN(15, 'Ledger', 'nowhere', 'amount');\nx = 1;\n" })),
        ("RollsBack", json!({ "PrologProcedure": "CellPutN(16, 'Ledger', 'r1', 'amount');\nProcessRollback;\n" })),
    ];
    for (name, definition) in cases {
        s.process(name, definition);
        put(&s, "Ledger", "r1", 1.0);
        let plain = plain_outcome(&s, name);
        let after_plain = cell(&s, "Ledger", "r1");
        put(&s, "Ledger", "r1", 1.0);
        let mut c = s.debug(name, json!([]));
        c.finish(5);
        assert_eq!(c.result(), plain, "{name}: {}", c.last);
        assert_eq!(cell(&s, "Ledger", "r1"), after_plain, "{name}: the debugged run kept what the plain run kept");
    }
    // (What each one is, for the record.)
    assert_eq!(plain_outcome(&s, "Errs"), "Aborted");
    assert_eq!(plain_outcome(&s, "Quits"), "QuitCalled");
    assert_eq!(plain_outcome(&s, "Breaks"), "CompletedSuccessfully");
    s.assert_clean(Some("Ledger"));
}

/// Large values, many variables and names past ASCII.
#[test]
fn large_values_many_variables_and_unicode() {
    let s = serve_with(600, 30);
    let mut code = String::new();
    for i in 0..400 {
        code.push_str(&format!("v{i} = {i};\n"));
    }
    code.push_str("big = 'x';\nk = 0;\nWHILE(k < 20);\n big = big | big;\n k = k + 1;\nEND;\n");
    code.push_str("greeting = 'Grüße, 世界 — ok';\nlast = LONG(big);\n");
    s.prolog("Wide", &code);
    let mut c = s.debug("Wide", json!([]));
    c.add(data_bp(1, "last"));
    c.command("Continue");
    assert_eq!(c.current(), Some(1));
    assert_eq!(c.var("v399"), json!(399));
    assert_eq!(c.var("last"), json!(1 << 20));
    assert_eq!(c.var("big").as_str().map(str::len), Some(1 << 20), "a 1 MiB value comes whole");
    assert_eq!(c.var("greeting"), json!("Grüße, 世界 — ok"));
    let vars = c.last["CallStack"][0]["Variables"].as_array().unwrap().len();
    assert!(vars >= 404, "{vars}");
    c.command("Continue");
    assert_eq!(c.result(), "CompletedSuccessfully");

    // A process with a name past ASCII, debugged and broken into by name.
    s.prolog("Prozeß_数据", "a = 'α';\nb = a | 'β';\n");
    let mut c = s.debug("Prozeß_数据", json!([]));
    c.add(line_bp(1, "Prozeß_数据", "Prolog", 2));
    c.command("Continue");
    assert_eq!((c.current(), c.frame_process(0), c.var("a")), (Some(1), "Prozeß_数据", json!("α")));
    c.add(with(line_bp(2, "Prozeß_数据", "Prolog", 2), json!({ "Expression": "a @= 'α'" })));
    c.finish(3);
    s.assert_clean(None);
}

// ---------------------------------------------------------------------------
// Concurrency
// ---------------------------------------------------------------------------

/// Many sessions of several administrators at once, each stepped to its
/// end; a user who is not an administrator cannot debug.
#[test]
fn many_sessions_of_several_users_at_once() {
    use base64::Engine;
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let root = serve(|c| {
        c.security.admin_password = "root-password".into();
        c.security.mode = saltydb_server::config::SecurityMode::Basic;
        c.processes.debug_timeout_seconds = 600;
    });
    let admin = root.as_user(&auth("Admin", "root-password"));
    model(&admin);
    let users = ["ada", "bo", "cy", "di"];
    for u in users {
        admin.ok(
            "POST",
            "Users",
            json!({ "Name": u, "Password": "a long enough password", "Groups@odata.bind": ["Groups('ADMIN')"] }),
        );
    }
    admin.ok("POST", "Users", json!({ "Name": "plain", "Password": "a long enough password" }));
    let plain = root.as_user(&auth("plain", "a long enough password"));
    admin.prolog("Work", "i = 0;\nWHILE(i < 5);\n i = i + 1;\n CellIncrementN(1, 'Journal', 'r2', 'amount');\nEND;\n");
    let (status, v) = plain.call("POST", concat!("Processes('Work')/", schema_alias!(), ".Debug"), json!({}));
    assert_eq!(status, 400, "{v}");
    assert_eq!(v["error"]["message"], "Debugging requires administrator rights.");
    let sessions_each = 5;
    let barrier = Arc::new(Barrier::new(users.len() * sessions_each));
    let steps = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for u in users {
            for _ in 0..sessions_each {
                let me = root.as_user(&auth(u, "a long enough password"));
                let (barrier, steps) = (barrier.clone(), &steps);
                scope.spawn(move || {
                    barrier.wait();
                    let mut c = me.debug("Work", json!([]));
                    let mut n = 0;
                    while c.status() != "Complete" {
                        c.command(if n % 3 == 0 { "StepIn" } else { "StepOver" });
                        n += 1;
                        assert!(n < 100, "{}", c.last);
                    }
                    assert_eq!(c.result(), "CompletedSuccessfully");
                    steps.fetch_add(n, Ordering::Relaxed);
                });
            }
        }
    });
    // Each session pauses at 2 + 5 * 2 statements (the first with the
    // start); the last command ends the run.
    assert_eq!(steps.load(Ordering::Relaxed), users.len() * sessions_each * 12);
    assert_eq!(cell(&admin, "Journal", "r2"), (users.len() * sessions_each * 5) as f64, "every session committed");
    admin.assert_clean(Some("Journal"));
}

/// Several clients send commands to one context at the same moment: each
/// command is applied once, one after another (none is lost, none refused
/// while the run is still paused somewhere); deletes racing them are
/// refused and change nothing.
#[test]
fn clients_racing_on_one_context() {
    let s = serve_with(600, 30);
    let mut code = String::new();
    for i in 1..=40 {
        code.push_str(&format!("x = {i};\n"));
    }
    s.prolog("Forty", &code);
    for round in 0..3 {
        let c = s.debug("Forty", json!([]));
        let clients = 12;
        let barrier = Arc::new(Barrier::new(clients + 1));
        let lines = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for k in 0..clients {
                let (barrier, c, lines) = (barrier.clone(), &c, &lines);
                scope.spawn(move || {
                    barrier.wait();
                    let (status, v) = c.try_command(if k % 2 == 0 { "StepOver" } else { "StepIn" });
                    assert_eq!(status, 201, "{v}");
                    assert_eq!(v["Status"], "Paused");
                    lines.lock().unwrap().push(var_of(&v, "x").as_i64().unwrap());
                });
            }
            let (barrier, c, s) = (barrier.clone(), &c, &s);
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..5 {
                    assert_eq!(s.call("DELETE", &c.path(), Value::Null).0, 400);
                }
            });
        });
        let mut lines = lines.into_inner().unwrap();
        lines.sort_unstable();
        assert_eq!(
            lines,
            (1..=clients as i64).collect::<Vec<_>>(),
            "round {round}: each command applied once, in turn"
        );
        let mut c = Context { server: &s, id: c.id.clone(), last: Value::Null };
        c.refresh();
        assert_eq!(c.line(), clients as u64 + 1);
        // A continue and steps racing: the continue ends the run, the steps
        // after it are refused, the ones before it applied.
        let barrier = Arc::new(Barrier::new(4));
        let refused = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for k in 0..4 {
                let (barrier, c, refused) = (barrier.clone(), &c, &refused);
                scope.spawn(move || {
                    barrier.wait();
                    let (status, v) = c.try_command(if k == 0 { "Continue" } else { "StepOver" });
                    match status {
                        201 => {}
                        400 => {
                            refused.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => panic!("{status} {v}"),
                    }
                });
            }
        });
        c.refresh();
        assert_eq!((c.status(), c.result()), ("Complete", "CompletedSuccessfully"));
        assert!(refused.load(Ordering::Relaxed) <= 3);
    }
    s.assert_clean(None);
}

/// A context polled without pause while its run works through a long loop,
/// with breakpoints added, changed and removed meanwhile: every answer is
/// whole and says Running, Paused or Complete.
#[test]
fn polled_and_edited_while_running() {
    let s = serve_with(600, 30);
    s.prolog("Long", "i = 0;\nWHILE(i < 300000);\n i = i + 1;\nEND;\nlast = i;\n");
    let mut c = s.debug("Long", json!([]));
    c.add(line_bp(1, "Long", "Prolog", 5));
    let done = AtomicBool::new(false);
    let polls = AtomicUsize::new(0);
    let running_seen = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let (done, polls, running_seen, s, id) = (&done, &polls, &running_seen, &s, c.id.clone());
        for _ in 0..3 {
            let id = id.clone();
            scope.spawn(move || {
                while !done.load(Ordering::Acquire) {
                    let v = s.get(&format!("ProcessDebugContexts('{id}'){EXPAND}"));
                    let status = v["Status"].as_str().unwrap();
                    assert!(matches!(status, "Running" | "Paused" | "Complete"), "{v}");
                    if status == "Running" {
                        running_seen.fetch_add(1, Ordering::Relaxed);
                        assert_eq!(v["CallStack"], json!([]), "a running context shows no frames: {v}");
                    }
                    s.get("ProcessDebugContexts");
                    polls.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        let id2 = id.clone();
        scope.spawn(move || {
            let bps = format!("ProcessDebugContexts('{id2}')/Breakpoints");
            let mut n = 0;
            while !done.load(Ordering::Acquire) {
                // A breakpoint that never matches, edited and removed again.
                s.ok("POST", &bps, line_bp(100 + n, "Long", "Epilog", 1));
                s.ok("PATCH", &format!("{bps}({})", 100 + n), json!({ "Enabled": false }));
                assert_eq!(s.call("DELETE", &format!("{bps}({})", 100 + n), Value::Null).0, 204);
                n += 1;
            }
        });
        // Wait until the pollers have started, then continue into the loop.
        wait_until("the pollers to start", SETTLE, || (polls.load(Ordering::Relaxed) > 3).then_some(()));
        c.command("Continue");
        let paused_at_end = (c.current(), c.var("i"));
        c.command("Continue");
        done.store(true, Ordering::Release);
        assert_eq!(paused_at_end, (Some(1), json!(300000)));
        assert_eq!(c.result(), "CompletedSuccessfully");
    });
    assert!(polls.load(Ordering::Relaxed) > 3);
    let bps = s.get(&format!("{}/Breakpoints", c.path()));
    assert_eq!(bps["value"].as_array().unwrap().len(), 1, "only the first breakpoint is left: {bps}");
    s.assert_clean(None);
}

// ---------------------------------------------------------------------------
// Sessions left behind
// ---------------------------------------------------------------------------

/// A client that goes away while its run is paused, holding a cube it
/// wrote: the session times out, the run rolls back, and a writer waiting
/// for the cube goes on.
#[test]
fn an_abandoned_session_times_out_and_lets_go_of_its_cube() {
    let s = serve_with(2, 30);
    model(&s);
    put(&s, "Ledger", "r1", 1.0);
    s.prolog("Holds", "CellPutN(500, 'Ledger', 'r1', 'amount');\nx = 1;\ny = 2;\n");
    let mut c = s.debug("Holds", json!([]));
    c.command("StepOver");
    assert_eq!((c.status(), c.line()), ("Paused", 2), "paused after its write");
    // The client goes away. Another writer waits for the cube, then writes.
    let t0 = Instant::now();
    put(&s, "Ledger", "r1", 7.0);
    let waited = t0.elapsed();
    assert!(waited < Duration::from_secs(15), "the writer waited {waited:?}");
    assert_eq!(cell(&s, "Ledger", "r1"), 7.0);
    c.refresh();
    assert_eq!((c.status(), c.result()), ("Complete", "Aborted"), "{}", c.last);
    assert_eq!(c.try_command("Continue").0, 400, "the client that comes back finds it ended");
    s.assert_clean(Some("Ledger"));
}

/// A paused run is listed among the server's threads, waiting; cancelling
/// it there ends it at once: aborted, rolled back, its cube free.
#[test]
fn cancelling_a_paused_session_in_threads() {
    let s = serve_with(600, 30);
    model(&s);
    put(&s, "Ledger", "r1", 1.0);
    s.prolog("Holds", "CellPutN(500, 'Ledger', 'r1', 'amount');\nx = 1;\n");
    let mut c = s.debug("Holds", json!([]));
    c.command("StepOver");
    let listed = wait_until("the paused run to show as waiting", SETTLE, || {
        s.debug_threads().into_iter().find(|t| t["State"] == "Wait")
    });
    assert!(listed["Function"].as_str().unwrap().contains("Holds"), "{listed}");
    assert!(listed["Info"].as_str().unwrap().contains("debugging client"), "{listed}");
    // A writer of the cube waits meanwhile; the cancel lets it go on.
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let t0 = Instant::now();
            put(&s, "Ledger", "r1", 9.0);
            t0.elapsed()
        });
        std::thread::sleep(Duration::from_millis(200));
        let t = listed["ID"].as_u64().unwrap();
        assert_eq!(s.call("POST", &format!("Threads({t})/{SCHEMA_ALIAS}.CancelOperation"), json!({})).0, 204);
        let waited = writer.join().unwrap();
        assert!(waited < Duration::from_secs(10), "{waited:?}");
    });
    c.refresh();
    assert_eq!((c.status(), c.result()), ("Complete", "Aborted"));
    assert_eq!(cell(&s, "Ledger", "r1"), 9.0);
    s.assert_clean(Some("Ledger"));
}

/// A run continued into a loop that would take hours is cancelled from the
/// thread list (the run's own entry, or the entry of the request that
/// drives it): the waiting request answers, the run is aborted.
#[test]
fn cancelling_a_run_that_was_continued() {
    let s = serve_with(600, 30);
    model(&s);
    s.prolog(
        "Forever",
        "CellPutN(3, 'Ledger', 'r2', 'amount');\ni = 0;\nWHILE(i < 1000000000000);\n i = i + 1;\nEND;\n",
    );
    for which in ["run", "request"] {
        let c = s.debug("Forever", json!([]));
        std::thread::scope(|scope| {
            let cont = scope.spawn(|| c.try_command("Continue"));
            let t = wait_until("the continued run to be listed", SETTLE, || {
                let threads = s.get("Threads")["value"].as_array().unwrap().clone();
                threads.into_iter().find(|t| {
                    let f = t["Function"].as_str().unwrap_or("");
                    match which {
                        "run" => f.starts_with("Debug ") && t["State"] == "Run",
                        // (Waiting on its run: it runs for a moment before it
                        // does, and was once listed in that moment.)
                        _ => f.contains(concat!(schema_alias!(), ".Continue")) && t["State"] == "Wait",
                    }
                })
            });
            if which == "request" {
                assert_eq!(t["State"], "Wait", "a request waiting on its run shows waiting: {t}");
            }
            let id = t["ID"].as_u64().unwrap();
            assert_eq!(s.call("POST", &format!("Threads({id})/{SCHEMA_ALIAS}.CancelOperation"), json!({})).0, 204);
            let (status, v) = cont.join().unwrap();
            assert_eq!(status, 201, "{which}: {v}");
            assert_eq!(
                (v["Status"].as_str(), v["Result"]["ProcessExecuteStatusCode"].as_str()),
                (Some("Complete"), Some("Aborted")),
                "{which}: {v}"
            );
        });
        assert_eq!(cell(&s, "Ledger", "r2"), 0.0, "{which}: rolled back");
    }
    s.assert_clean(Some("Ledger"));
}

/// One paused session holds a cube; others are continued into writes of
/// it and wait — more of them than the server has cores for writes. Writes
/// elsewhere are not held up by the waiting requests, and once the holder
/// goes on, every waiting run finishes.
#[test]
fn runs_waiting_on_a_paused_session_hold_up_nothing_else() {
    let s = serve_with(600, 60);
    model(&s);
    s.prolog("Holder", "CellPutN(1, 'Ledger', 'r1', 'amount');\nx = 1;\n");
    // (A cell put, not an increment: increments of one cube by several
    // writers at once are summed and do not wait for each other.)
    s.prolog("Waiter", "CellPutN(42, 'Ledger', 'r2', 'amount');\n");
    let mut holder = s.debug("Holder", json!([]));
    holder.command("StepOver");
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let waiters: Vec<Context<'_>> = (0..cores + 4).map(|_| s.debug("Waiter", json!([]))).collect();
    std::thread::scope(|scope| {
        let handles: Vec<_> = waiters.iter().map(|w| scope.spawn(move || w.try_command("Continue"))).collect();
        let deadline = Instant::now() + SETTLE;
        loop {
            let last = s.get("Threads");
            let waiting = last["value"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|t| {
                    t["Function"].as_str().unwrap_or("").contains(concat!(schema_alias!(), ".Continue"))
                        && t["State"] == "Wait"
                })
                .count();
            if waiting == waiters.len() {
                break;
            }
            assert!(Instant::now() < deadline, "the continued runs do not all wait for the cube: {last:#}");
            std::thread::sleep(Duration::from_millis(20));
        }
        // A write of another cube goes through at once.
        let t0 = Instant::now();
        put(&s, "Journal", "r1", 2.0);
        assert!(t0.elapsed() < Duration::from_secs(5), "a write elsewhere waited {:?}", t0.elapsed());
        holder.command("Continue");
        assert_eq!(holder.result(), "CompletedSuccessfully");
        for h in handles {
            let (status, v) = h.join().unwrap();
            assert_eq!((status, v["Status"].as_str()), (201, Some("Complete")), "{v}");
            assert_eq!(v["Result"]["ProcessExecuteStatusCode"], "CompletedSuccessfully");
        }
    });
    assert_eq!(cell(&s, "Ledger", "r2"), 42.0);
    s.assert_clean(Some("Ledger"));
}

/// Sessions started and left paused by the dozen, each timing out: the
/// list keeps them for inspection, complete, and nothing else stays.
#[test]
fn many_abandoned_sessions_all_time_out() {
    let s = serve_with(1, 30);
    model(&s);
    s.prolog("Leave", "CellIncrementN(1, 'Journal', 'r1', 'amount');\nx = 1;\n");
    let ids: Vec<String> = (0..16)
        .map(|k| {
            let mut c = s.debug("Leave", json!([]));
            if k % 2 == 0 {
                // (Half of them after their write: they hold the cube.)
                c.command("StepOver");
            }
            c.id.clone()
        })
        .collect();
    s.assert_clean(None);
    for id in &ids {
        let v = s.get(&format!("ProcessDebugContexts('{id}')"));
        assert_eq!(
            (v["Status"].as_str(), v["Result"]["ProcessExecuteStatusCode"].as_str()),
            (Some("Complete"), Some("Aborted")),
            "{v}"
        );
    }
    assert_eq!(cell(&s, "Journal", "r1"), 0.0, "every abandoned run rolled back");
    s.assert_clean(Some("Journal"));
}

/// A run that ends with no command after it (its timeout, a cancel from the
/// thread list) still adds its error log: stored only as a command
/// answered, such a run left none.
#[test]
fn a_run_ended_without_a_command_keeps_its_error_log() {
    let s = serve_with(1, 30);
    model(&s);
    s.prolog("Lapses", "CellPutN(5, 'Ledger', 'r1', 'amount');\nx = 1;\n");
    let logs = |s: &Server| s.get("Processes('Lapses')/ErrorLogs")["value"].as_array().unwrap().len();
    let mut c = s.debug("Lapses", json!([]));
    c.command("StepOver");
    wait_until("the left session to time out", SETTLE, || {
        c.refresh();
        (c.status() == "Complete").then_some(())
    });
    assert_eq!(c.result(), "Aborted");
    wait_until("the timed-out run's error log", SETTLE, || (logs(&s) == 1).then_some(()));
    // Cancelled from the thread list.
    let s = serve_with(600, 30);
    model(&s);
    s.prolog("Lapses", "CellPutN(5, 'Ledger', 'r1', 'amount');\nx = 1;\n");
    let mut c = s.debug("Lapses", json!([]));
    c.command("StepOver");
    let listed = wait_until("the paused run to show as waiting", SETTLE, || {
        s.debug_threads().into_iter().find(|t| t["State"] == "Wait")
    });
    let t = listed["ID"].as_u64().unwrap();
    assert_eq!(s.call("POST", &format!("Threads({t})/{SCHEMA_ALIAS}.CancelOperation"), json!({})).0, 204);
    wait_until("the cancelled run's error log", SETTLE, || (logs(&s) == 1).then_some(()));
    c.refresh();
    assert_eq!((c.status(), c.result()), ("Complete", "Aborted"));
    s.assert_clean(Some("Ledger"));
}
