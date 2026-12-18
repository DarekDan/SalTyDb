//! Adversarial tests: requests, queries, rules and processes that try to
//! take a server down (panics, deadlocks, endless loops, unbounded memory)
//! or to corrupt what it keeps (lost writes, half-seen transactions, cells
//! lost over restarts and model changes). Every test bounds its own
//! running time: work runs on a thread joined with a deadline, so a hang
//! fails the test (naming what the server's threads were waiting for)
//! instead of blocking the suite.
//!
//! A test that finds a defect not fixed yet is ignored with the reason
//! `DEFECT: ...`.

use saltydb_server::schema_alias;

use saltydb_server::compat::SCHEMA_ALIAS;

use saltydb_server::testkit::http::{self, Answered};
use std::sync::Arc;
use std::time::{Duration, Instant};

use saltydb_server::config::Config;
use saltydb_server::config::DatabaseConfig;
use saltydb_server::Registry;
use serde_json::{json, Value};

mod async_jobs;
mod async_requests;
mod concurrency;
mod corruption;
mod inputs;
mod isolation;
mod mdx;
mod processes;
mod rules;

pub struct Server {
    pub base: String,
    pub registry: Arc<Registry>,
    pub dir: Option<tempfile::TempDir>,
    agent: ureq::Agent,
}

pub struct Answer {
    pub status: u16,
    pub body: Value,
    pub text: String,
}

impl Answer {
    pub fn code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or("")
    }
}

fn agent() -> ureq::Agent {
    http::config().timeout_global(Some(Duration::from_secs(60))).max_idle_connections_per_host(32).build().new_agent()
}

pub fn serve_with(tune: impl FnOnce(&mut DatabaseConfig)) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let served = saltydb_server::testkit::serve_database("db", dir.path(), |c| {
        // Gate helpers in async_jobs / async_requests coordinate via temporary
        // folders outside the database's DataDirectory.
        c.processes.allow_files_outside_directory = true;
        tune(c);
    });
    Server { base: served.api(), registry: served.registry, dir: Some(dir), agent: agent() }
}

pub fn serve() -> Server {
    serve_with(|_| {})
}

impl Server {
    /// Stops the server's database and opens its folder again in a new
    /// server (as a restart of the program would).
    pub fn restart(mut self) -> Server {
        self.restart_with(|_| {})
    }

    pub fn restart_with(&mut self, tune: impl FnOnce(&mut DatabaseConfig)) -> Server {
        self.registry.shutdown();
        let dir = self.dir.take().expect("a server that owns its folder");
        std::thread::sleep(Duration::from_millis(100));
        let mut c = DatabaseConfig::in_dir("db", dir.path().to_path_buf());
        c.storage.sync_mode = saltydb_core::config::SyncMode::Never;
        c.processes.allow_files_outside_directory = true;
        tune(&mut c);
        let served = saltydb_server::testkit::serve(&Config { databases: vec![c], ..Config::default() });
        Server { base: served.api(), registry: served.registry, dir: Some(dir), agent: agent() }
    }

    pub fn send_text(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> Answer {
        let url = if path.starts_with("http") { path.to_string() } else { format!("{}/{path}", self.base) };
        let mut all = Vec::with_capacity(headers.len() + 1);
        if body.is_some() && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
            all.push(("Content-Type", "application/json"));
        }
        all.extend_from_slice(headers);
        if http::encoded(&url).len() > http::LONGEST_URI {
            return match http::raw(method, &url, &all, body.map(str::as_bytes)) {
                Ok((status, text)) => Answer { status, body: serde_json::from_str(&text).unwrap_or(Value::Null), text },
                Err(e) => Answer { status: 0, body: Value::Null, text: e.to_string() },
            };
        }
        match http::request(&self.agent, method, &url, &all, body.map(str::as_bytes)) {
            Ok(r) => {
                let status = r.code();
                let text = r.into_string().unwrap_or_default();
                Answer { status, body: serde_json::from_str(&text).unwrap_or(Value::Null), text }
            }
            // The connection broke: a handler that panicked, or a server gone.
            Err(e) => Answer { status: 0, body: Value::Null, text: e.to_string() },
        }
    }

    pub fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &Value) -> Answer {
        let text = (!body.is_null()).then(|| body.to_string());
        self.send_text(method, path, headers, text.as_deref())
    }

    pub fn get(&self, path: &str) -> Answer {
        self.send("GET", path, &[], &Value::Null)
    }

    pub fn post(&self, path: &str, body: Value) -> Answer {
        self.send("POST", path, &[], &body)
    }

    pub fn patch(&self, path: &str, body: Value) -> Answer {
        self.send("PATCH", path, &[], &body)
    }

    pub fn delete(&self, path: &str) -> Answer {
        self.send("DELETE", path, &[], &Value::Null)
    }

    #[track_caller]
    pub fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let a = self.send(method, path, &[], &body);
        assert!((200..300).contains(&a.status), "{method} {path}: {} {}", a.status, a.text);
        a.body
    }

    /// What the server's threads are doing (for a hang's report).
    pub fn threads(&self) -> String {
        let a = self.get("Threads");
        a.text.chars().take(4000).collect()
    }
}

/// Runs `f` on a thread of its own and waits at most `secs` for it: a
/// hang fails the test (with the server's threads, when one is given),
/// a panic in `f` is the test's.
#[track_caller]
pub fn within<T: Send + 'static>(secs: u64, what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    within_on(secs, what, None, f)
}

#[track_caller]
pub fn within_on<T: Send + 'static>(
    secs: u64,
    what: &str,
    server: Option<&Server>,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::Builder::new()
        .name(format!("bounded: {what}"))
        .spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            let _ = tx.send(r);
        })
        .unwrap();
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(Ok(v)) => {
            let _ = handle.join();
            v
        }
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => {
            let threads = server.map(Server::threads).unwrap_or_default();
            panic!("HANG: {what} did not finish within {secs} s; threads: {threads}")
        }
    }
}

/// Runs `f` against a shared server within `secs` (see [`within`]).
#[track_caller]
pub fn timed<T: Send + 'static>(
    s: &Arc<Server>,
    secs: u64,
    what: &str,
    f: impl FnOnce(&Server) -> T + Send + 'static,
) -> T {
    let s2 = s.clone();
    within_on(secs, what, Some(s), move || f(&s2))
}

/// A request sent raw within 60 s.
pub fn raw(s: &Arc<Server>, method: &str, path: &str, body: Option<String>) -> Answer {
    let (m, p) = (method.to_string(), path.to_string());
    timed(s, 60, &format!("{method} {path}"), move |s| s.send_text(&m, &p, &[], body.as_deref()))
}

/// The server refuses a request as the client's error (4xx), without a
/// panic, and answers as before afterwards.
#[track_caller]
pub fn refused(s: &Arc<Server>, method: &str, path: &str, body: Option<String>) -> Answer {
    let a = raw(s, method, path, body);
    survived(s, &a, &format!("{method} {path}"));
    assert!((400..500).contains(&a.status), "{method} {path}: expected a 4xx refusal, got {} {}", a.status, a.text);
    a
}

/// The server neither panics nor stops answering, whatever it answers.
#[track_caller]
pub fn endured(s: &Arc<Server>, method: &str, path: &str, body: Option<String>) -> Answer {
    let a = raw(s, method, path, body);
    survived(s, &a, &format!("{method} {path}"));
    assert!(
        a.status < 500 || !a.code().is_empty() || a.body["error"].is_object(),
        "{method} {path}: an internal failure: {} {}",
        a.status,
        a.text
    );
    a
}

/// The server answers: its catalogue, its threads, and (when cube C is
/// there) a cell written and read back.
#[track_caller]
pub fn alive(s: &Server) {
    let a = s.get("Cubes?$select=Name");
    assert_eq!(a.status, 200, "the server no longer answers: {}", a.text);
    assert_eq!(s.get("Threads").status, 200, "the server no longer lists its threads");
    if names(&a.body).iter().any(|n| n == "Health") {
        let n = HEALTH.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let r = s.post(
            concat!("Cubes('Health')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple": ["h", "q"] }], "Value": n }),
        );
        assert_eq!(r.status, 204, "a cell no longer takes a write: {}", r.text);
        let v = values(s, "SELECT {[Hp].[Hp].[h]} ON 0 FROM [Health] WHERE ([Hq].[Hq].[q])");
        assert_eq!(v, vec![json!(n)], "a cell written is not read back");
    }
}

/// The server neither dropped the connection (a panic) nor stopped
/// answering after it.
#[track_caller]
pub fn survived(s: &Server, a: &Answer, what: &str) {
    assert_ne!(a.status, 0, "{what}: the connection broke (a panic?): {}", a.text);
    alive(s);
}

/// A hierarchy of `a`, `s:S` (text), `T:C` (total) and edges `T>a*weight`.
pub fn hierarchy(name: &str, elements: &str, edges: &str) -> Value {
    let els: Vec<Value> = elements
        .split_whitespace()
        .map(|e| match e.split_once(':') {
            Some((n, "S")) => json!({ "Name": n, "Type": "String" }),
            Some((n, _)) => json!({ "Name": n, "Type": "Consolidated" }),
            None => json!({ "Name": e, "Type": "Numeric" }),
        })
        .collect();
    let edges: Vec<Value> = edges
        .split_whitespace()
        .map(|e| {
            let (p, rest) = e.split_once('>').unwrap();
            let (c, w) = rest.split_once('*').unwrap_or((rest, "1"));
            json!({ "ParentName": p, "ComponentName": c, "Weight": w.parse::<f64>().unwrap() })
        })
        .collect();
    json!({ "Name": name, "Elements": els, "Edges": edges })
}

pub fn dimension(name: &str, elements: &str, edges: &str) -> Value {
    json!({ "Name": name, "Hierarchies": [hierarchy(name, elements, edges)] })
}

pub fn cube(name: &str, dims: &[&str]) -> Value {
    let binds: Vec<String> = dims.iter().map(|d| format!("Dimensions('{d}')")).collect();
    json!({ "Name": name, "Dimensions@odata.bind": binds })
}

/// One cell of cube C (dimensions A and M) and its value.
pub fn update(a: &str, m: &str, v: impl Into<Value>) -> Value {
    json!({ "Cells": [{ "Tuple": [a, m] }], "Value": v.into() })
}

static HEALTH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Cube C of A (Tot{a, b, c*-1}) and M (v, w, s text), and cube Health
/// (of its own dimensions) that [`alive`] writes and reads.
#[track_caller]
pub fn small(s: &Server) {
    for (path, body) in [
        ("Dimensions", dimension("A", "Tot:C a b c", "Tot>a Tot>b Tot>c*-1")),
        ("Dimensions", dimension("M", "v w s:S", "")),
        ("Cubes", cube("C", &["A", "M"])),
        ("Dimensions", dimension("Hp", "h", "")),
        ("Dimensions", dimension("Hq", "q", "")),
        ("Cubes", cube("Health", &["Hp", "Hq"])),
    ] {
        let r = s.post(path, body);
        assert_eq!(r.status, 201, "{}", r.text);
    }
}

/// A server with the small cube.
pub fn small_server() -> Server {
    let s = serve();
    small(&s);
    s
}

#[track_caller]
pub fn put(s: &Server, a: &str, m: &str, v: impl Into<Value>) {
    let r = s.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), update(a, m, v));
    assert_eq!(r.status, 204, "{}", r.text);
}

/// The values of a query.
#[track_caller]
pub fn values_in(s: &Server, headers: &[(&str, &str)], q: &str) -> Vec<Value> {
    let r = s.send("POST", "ExecuteMDX?$expand=Cells($select=Ordinal,Value)", headers, &json!({ "MDX": q }));
    assert_eq!(r.status, 201, "{q}: {}", r.text);
    r.body["Cells"].as_array().unwrap().iter().map(|c| c["Value"].clone()).collect()
}

#[track_caller]
pub fn values(s: &Server, q: &str) -> Vec<Value> {
    values_in(s, &[], q)
}

/// The value of one cell of cube C.
#[track_caller]
pub fn cell(s: &Server, a: &str, m: &str) -> Value {
    values(s, &format!("SELECT {{[A].[A].[{a}]}} ON 0 FROM [C] WHERE ([M].[M].[{m}])")).remove(0)
}

#[track_caller]
pub fn num(s: &Server, a: &str, m: &str) -> f64 {
    cell(s, a, m).as_f64().unwrap_or(0.0)
}

/// The names in a collection.
pub fn names(v: &Value) -> Vec<String> {
    v["value"]
        .as_array()
        .map(|a| a.iter().map(|x| x["Name"].as_str().unwrap_or("").to_string()).collect())
        .unwrap_or_default()
}

/// Creates (or replaces) a process of one prolog.
#[track_caller]
pub fn process(s: &Server, name: &str, prolog: &str) {
    let _ = s.delete(&format!("Processes('{name}')"));
    s.ok("POST", "Processes", json!({ "Name": name, "PrologProcedure": prolog }));
}

/// Runs a process: its answer.
pub fn run(s: &Server, name: &str) -> Answer {
    s.post(&format!("Processes('{name}')/{SCHEMA_ALIAS}.ExecuteWithReturn?$expand=ErrorLogFile"), json!({}))
}

/// The status of a process run ("CompletedSuccessfully", "Aborted", ...).
pub fn run_status(a: &Answer) -> String {
    a.body["ProcessExecuteStatusCode"].as_str().unwrap_or("").to_string()
}

/// A tuple of element bindings.
pub fn bind(pairs: &[(&str, &str)]) -> Value {
    Value::Array(
        pairs.iter().map(|(d, e)| json!(format!("Dimensions('{d}')/Hierarchies('{d}')/Elements('{e}')"))).collect(),
    )
}

/// A deterministic random number source (xorshift).
pub struct Rng(pub u64);

impl Rng {
    pub fn below(&mut self, n: usize) -> usize {
        self.0 = saltydb_core::xorshift(self.0);
        (self.0 % n as u64) as usize
    }
}

/// Repeats `f` until `ms` have passed (at least once): how a concurrency
/// test spends its time budget on as many interleavings as it can.
pub fn for_ms(ms: u64, mut f: impl FnMut(usize)) {
    let end = Instant::now() + Duration::from_millis(ms);
    let mut i = 0;
    loop {
        f(i);
        i += 1;
        if Instant::now() >= end {
            break;
        }
    }
}

/// A cancelled run: finds the thread whose function names `needle` and
/// cancels it, within `secs`.
pub fn cancel_thread(s: &Server, needle: &str, secs: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        let list = s.get("Threads").body;
        if let Some(t) = list["value"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["Function"].as_str().unwrap_or("").contains(needle))
        {
            let id = t["ID"].as_u64().unwrap();
            return s.post(&format!("Threads({id})/{SCHEMA_ALIAS}.CancelOperation"), json!({})).status == 204;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}
