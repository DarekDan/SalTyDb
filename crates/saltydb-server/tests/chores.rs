//! Long-running process features over REST: the chore scheduler (an active
//! chore runs at its start time and then every `Frequency`; a deactivated one
//! stops) and process debugging sessions.

use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use saltydb_server::compat::SCHEMA_ALIAS;

use saltydb_server::testkit::http::{self, Answered};
use std::sync::Arc;
use std::time::{Duration, Instant};

use saltydb_core::config::SyncMode;
use saltydb_server::config::Config;
use saltydb_server::config::DatabaseConfig;
use saltydb_server::{router, Registry};
use serde_json::{json, Value};

fn start(dir: &std::path::Path) -> (String, Arc<Registry>) {
    let served = saltydb_server::testkit::serve_database("db", dir, |_| {});
    (served.api(), served.registry)
}

fn call(base: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
    let r = http::send(
        method,
        &format!("{base}/{path}"),
        &[("Content-Type", "application/json")],
        Some(body.to_string().as_bytes()),
    );
    let r = match r {
        Ok(r) => r,
        Err(e) => panic!("{e}"),
    };
    let status = r.code();
    let text = r.into_string().unwrap_or_default();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn count(base: &str) -> f64 {
    let (_, v) = call(
        base,
        "POST",
        "ExecuteMDX?$expand=Cells($select=Value)",
        json!({ "MDX": "SELECT {[T].[T].[n]} ON 0 FROM [C] WHERE ([M].[M].[v])" }),
    );
    v["Cells"][0]["Value"].as_f64().unwrap_or(0.0)
}

#[test]
fn active_chores_run_on_schedule() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let ok = |r: (u16, Value)| assert!(r.0 < 300, "{r:?}");
    ok(call(
        &base,
        "POST",
        "Dimensions",
        json!({ "Name": "T", "Hierarchies": [{ "Name": "T", "Elements": [{ "Name": "n" }] }] }),
    ));
    ok(call(
        &base,
        "POST",
        "Dimensions",
        json!({ "Name": "M", "Hierarchies": [{ "Name": "M", "Elements": [{ "Name": "v" }] }] }),
    ));
    ok(call(
        &base,
        "POST",
        "Cubes",
        json!({ "Name": "C", "Dimensions@odata.bind": ["Dimensions('T')", "Dimensions('M')"] }),
    ));
    ok(call(
        &base,
        "POST",
        "Processes",
        json!({ "Name": "Tick", "PrologProcedure": "CellIncrementN(1, 'C', 'n', 'v');" }),
    ));
    // Starts in the past: the first run is the next multiple of the frequency.
    ok(call(
        &base,
        "POST",
        "Chores",
        json!({ "Name": "Every", "StartTime": "2026-01-01T00:00:00Z", "Frequency": "PT1S", "Active": true,
                "Tasks": [{ "Step": 0, "Process@odata.bind": "Processes('Tick')", "Parameters": [] }] }),
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    while count(&base) < 2.0 {
        assert!(Instant::now() < deadline, "the chore did not run twice");
        std::thread::sleep(Duration::from_millis(200));
    }
    ok(call(&base, "POST", concat!("Chores('Every')/", schema_alias!(), ".Deactivate"), json!({})));
    std::thread::sleep(Duration::from_millis(800));
    let stopped = count(&base);
    std::thread::sleep(Duration::from_millis(2000));
    assert_eq!(count(&base), stopped, "a deactivated chore stops");
}

/// The debugging REST API: start paused, step, breakpoints, call stack.
#[test]
fn process_debugging_over_rest() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let ok = |r: (u16, Value)| -> Value {
        assert!(r.0 < 300, "{r:?}");
        r.1
    };
    ok(call(&base, "POST", "Processes", json!({ "Name": "Child", "PrologProcedure": "c = 1;\r\nc = c + 1;\r\n" })));
    ok(call(
        &base,
        "POST",
        "Processes",
        json!({ "Name": "Main", "Parameters": [{ "Name": "pN", "Prompt": "", "Value": 3, "Type": "Numeric" }],
                "PrologProcedure": "x = pN;\r\ns = 'a';\r\nr = ExecuteProcess('Child');\r\nx = x + 1;\r\n",
                "EpilogProcedure": "y = x * 2;\r\n" }),
    ));
    let exp = "?$expand=Breakpoints,CurrentBreakpoint,CallStack($expand=Variables,Process($select=Name))";
    let ctx = ok(call(
        &base,
        "POST",
        &format!("Processes('Main')/{SCHEMA_ALIAS}.Debug{exp}"),
        json!({ "Parameters": [{ "Name": "pN", "Value": 5 }] }),
    ));
    assert_eq!(
        ctx["@odata.context"],
        "../$metadata#ProcessDebugContexts(CurrentBreakpoint,CallStack(Process+(Name),Variables),Breakpoints)/$entity"
    );
    assert_eq!((ctx["Status"].as_str(), ctx["CallStack"][0]["LineNumber"].as_u64()), (Some("Paused"), Some(1)));
    let id = ctx["ID"].as_str().unwrap().to_string();
    let p = format!("ProcessDebugContexts('{id}')");
    let ctx = ok(call(&base, "POST", &format!("{p}/{SCHEMA_ALIAS}.StepOver{exp}"), json!({})));
    let vars = ctx["CallStack"][0]["Variables"].as_array().unwrap();
    assert!(vars.iter().any(|v| v["Name"] == "X" && v["Value"] == 5), "{vars:?}");
    let bp = ok(call(
        &base,
        "POST",
        &format!("{p}/Breakpoints"),
        json!({ "@odata.type": concat!("#", type_namespace!(), ".ProcessDebugContextLineBreakpoint"), "ID": 1, "Enabled": true, "HitMode": "BreakAlways",
                "HitCount": 0, "Expression": "", "ProcessName": "Child", "Procedure": "Prolog", "LineNumber": 2 }),
    ));
    assert_eq!(bp["@odata.type"], concat!("#", type_namespace!(), ".ProcessDebugContextLineBreakpoint"));
    ok(call(
        &base,
        "POST",
        &format!("{p}/Breakpoints"),
        json!({ "@odata.type": concat!("#", type_namespace!(), ".ProcessDebugContextDataBreakpoint"), "ID": 2, "Enabled": true, "HitMode": "BreakAlways",
                "HitCount": 0, "Expression": "", "VariableName": "y" }),
    ));
    let ctx = ok(call(&base, "POST", &format!("{p}/{SCHEMA_ALIAS}.Continue{exp}"), json!({})));
    assert_eq!(ctx["CurrentBreakpoint"]["ID"], 1);
    assert_eq!(ctx["CallStack"].as_array().unwrap().len(), 2, "child frame on top of the caller's");
    assert_eq!(ctx["CallStack"][0]["Process"]["Name"], "Child");
    let ctx = ok(call(&base, "POST", &format!("{p}/{SCHEMA_ALIAS}.Continue{exp}"), json!({})));
    assert_eq!(
        (ctx["CurrentBreakpoint"]["ID"].as_u64(), ctx["CallStack"][0]["Procedure"].as_str()),
        (Some(2), Some("Epilog"))
    );
    let ctx = ok(call(&base, "POST", &format!("{p}/{SCHEMA_ALIAS}.Continue{exp}"), json!({})));
    assert_eq!(ctx["Status"], "Complete");
    assert_eq!(ctx["Result"]["ProcessExecuteStatusCode"], "CompletedSuccessfully");
    let (status, _) = call(&base, "POST", &format!("{p}/{SCHEMA_ALIAS}.Continue"), json!({}));
    assert_eq!(status, 400, "a completed run cannot continue");
    let list = ok(call(&base, "GET", &format!("{p}/Breakpoints"), json!({})));
    assert_eq!(list["value"].as_array().unwrap().len(), 2);
    let (status, _) = call(&base, "DELETE", &format!("{p}/Breakpoints(1)"), json!({}));
    assert_eq!(status, 204);
    let (status, _) = call(&base, "DELETE", &p, json!({}));
    assert_eq!(status, 400, "like the reference server, contexts cannot be deleted");
}

/// `Threads` lists running requests; cancelling one stops a running process,
/// which rolls back and fails with code 174.
#[test]
fn cancel_a_running_process() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let ok = |r: (u16, Value)| assert!(r.0 < 300, "{r:?}");
    ok(call(
        &base,
        "POST",
        "Dimensions",
        json!({ "Name": "T", "Hierarchies": [{ "Name": "T", "Elements": [{ "Name": "n" }] }] }),
    ));
    ok(call(
        &base,
        "POST",
        "Dimensions",
        json!({ "Name": "M", "Hierarchies": [{ "Name": "M", "Elements": [{ "Name": "v" }] }] }),
    ));
    ok(call(
        &base,
        "POST",
        "Cubes",
        json!({ "Name": "C", "Dimensions@odata.bind": ["Dimensions('T')", "Dimensions('M')"] }),
    ));
    ok(call(
        &base,
        "POST",
        "Processes",
        json!({ "Name": "Spin", "PrologProcedure": "CellPutN(7, 'C', 'n', 'v');\r\ni = 0;\r\nWHILE(i < 1000000000);\r\n i = i + 1;\r\nEND;\r\n" }),
    ));
    let b = base.clone();
    let running = std::thread::spawn(move || {
        call(&b, "POST", concat!("Processes('Spin')/", schema_alias!(), ".ExecuteWithReturn"), json!({}))
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let id = loop {
        let (_, list) = call(&base, "GET", "Threads", json!({}));
        let found = list["value"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["Function"].as_str().unwrap_or("").contains("Spin"))
            .cloned();
        if let Some(t) = found {
            assert_eq!((t["Type"].as_str(), t["State"].as_str()), (Some("User"), Some("Run")));
            break t["ID"].as_u64().unwrap();
        }
        assert!(Instant::now() < deadline, "the process never showed up in Threads");
        std::thread::sleep(Duration::from_millis(50));
    };
    let (status, _) = call(&base, "POST", &format!("Threads({id})/{SCHEMA_ALIAS}.CancelOperation"), json!({}));
    assert_eq!(status, 204);
    let (status, body) = running.join().unwrap();
    assert_eq!((status, body["error"]["code"].as_str()), (500, Some("174")));
    assert_eq!(count(&base), 0.0, "a cancelled process rolls back");
    let (_, list) = call(&base, "GET", "Threads", json!({}));
    assert!(
        !list["value"].as_array().unwrap().iter().any(|t| t["ID"].as_u64() == Some(id)),
        "finished work leaves the list"
    );
    let (status, _) = call(&base, "POST", concat!("Threads(999999)/", schema_alias!(), ".CancelOperation"), json!({}));
    assert_eq!(status, 404);
}

/// A process started by `RunProcess` runs after its starter has answered: it
/// is listed in `Threads` by itself and cancelled there.
#[test]
fn cancel_a_process_started_by_another() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let ok = |r: (u16, Value)| assert!(r.0 < 300, "{r:?}");
    ok(call(
        &base,
        "POST",
        "Processes",
        json!({ "Name": "Spin", "PrologProcedure": "i = 0;
WHILE(i < 1000000000);
 i = i + 1;
END;
" }),
    ));
    ok(call(
        &base,
        "POST",
        "Processes",
        json!({ "Name": "Starter", "PrologProcedure": "RunProcess('Spin');
" }),
    ));
    ok(call(&base, "POST", concat!("Processes('Starter')/", schema_alias!(), ".ExecuteWithReturn"), json!({})));
    let listed = |base: &str| {
        let (_, list) = call(base, "GET", "Threads", json!({}));
        list["value"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["Function"].as_str().unwrap_or("") == "RunProcess: Spin")
            .map(|t| t["ID"].as_u64().unwrap())
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let id = loop {
        if let Some(id) = listed(&base) {
            break id;
        }
        assert!(Instant::now() < deadline, "the started process never showed up in Threads");
        std::thread::sleep(Duration::from_millis(20));
    };
    let (status, _) = call(&base, "POST", &format!("Threads({id})/{SCHEMA_ALIAS}.CancelOperation"), json!({}));
    assert_eq!(status, 204);
    let deadline = Instant::now() + Duration::from_secs(10);
    while listed(&base).is_some() {
        assert!(Instant::now() < deadline, "the cancelled process went on");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `Sessions` lists sessions by number (never the cookie), with their users
/// and running threads; closing one ends it.
#[test]
fn sessions_by_number() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    let mut db = DatabaseConfig::in_dir("db", dir.path().to_path_buf());
    db.storage.sync_mode = SyncMode::Never;
    db.security.mode = saltydb_server::config::SecurityMode::Basic;
    db.security.admin_password = "admin-pw".into();
    config.databases = vec![db];
    let registry = Arc::new(Registry::open(&config).unwrap());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let app = router(registry.clone());
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async move {
            axum::serve(tokio::net::TcpListener::from_std(listener).unwrap(), app).await.unwrap();
        });
    });
    let base = format!("http://127.0.0.1:{port}/api/v1");
    // Log in: the cookie identifies the session from then on.
    let r = http::get(&format!("{base}/ActiveSession"))
        .header("Authorization", "Basic QWRtaW46YWRtaW4tcHc=")
        .call()
        .unwrap();
    let cookie = r.header("set-cookie").unwrap().split(';').next().unwrap().to_string();
    let (name, token) = cookie.split_once('=').unwrap();
    assert_eq!(name, "SalTyDBSessionToken");
    assert_eq!(token.split('.').count(), 3, "the session token is a JWT");
    let active: Value = serde_json::from_str(&r.into_string().unwrap()).unwrap();
    let number = active["ID"].as_u64().unwrap();
    assert!(number > 0 && active["Active"] == true, "{active}");
    let get = |path: &str| -> (u16, Value) {
        match http::send("GET", &format!("{base}/{path}"), &[("Cookie", &cookie)], None) {
            Ok(r) => (r.code(), serde_json::from_str(&r.into_string().unwrap_or_default()).unwrap_or(Value::Null)),
            Err(e) => panic!("{e}"),
        }
    };
    let (_, list) = get("Sessions?$expand=User($select=Name),Threads($select=Function)");
    assert_eq!(list["@odata.context"], "$metadata#Sessions(User(Name),Threads(Function))");
    let mine = list["value"].as_array().unwrap().iter().find(|s| s["ID"].as_u64() == Some(number)).unwrap().clone();
    assert!(mine["User"]["Name"].as_str().unwrap().eq_ignore_ascii_case("admin"));
    // This very request is the session's running thread.
    assert!(mine["Threads"][0]["Function"].as_str().unwrap().starts_with("GET /api/v1/Sessions"), "{mine}");
    assert!(!list.to_string().contains(cookie.split('=').nth(1).unwrap()), "cookies are never listed");
    let r = http::post(&format!("{base}/Sessions({number})/{SCHEMA_ALIAS}.Close"))
        .header("Cookie", &cookie)
        .send("{}")
        .unwrap();
    assert_eq!(r.status(), 204);
    assert_eq!(get("ActiveSession").0, 401, "a closed session's cookie no longer works");
}
