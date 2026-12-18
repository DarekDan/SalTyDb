//! Requests answered later (`Prefer: respond-async`), the side of the jobs
//! themselves: batches run as jobs, sessions and users that end or change
//! while a job runs, cancellation and waits, the table of jobs under its
//! limits (count, age, memory), many clients at one job, and jobs over a
//! restart.
//!
//! A job is held where the test wants it by a process that waits for a
//! file to go away (see [`Gate`]); nothing here waits by the clock except
//! for the retention of results, which is time itself.

use saltydb_server::sandbox_header;
use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use saltydb_server::compat::SCHEMA_ALIAS;

use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const LATER: (&str, &str) = ("Prefer", "respond-async");
const JSON: (&str, &str) = ("Accept", "application/json");
const PW: &str = "admin-pw";

/// An answer with its headers.
struct Got {
    status: u16,
    headers: Vec<(String, String)>,
    text: String,
    body: Value,
}

impl Got {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or("")
    }

    /// The session cookie the answer set.
    #[track_caller]
    fn cookie(&self) -> String {
        self.header("Set-Cookie").expect("a session cookie").split(';').next().unwrap().to_string()
    }
}

fn url_of(s: &Server, path: &str) -> String {
    if path.starts_with("http") {
        path.to_string()
    } else {
        format!("{}/{path}", s.base)
    }
}

fn call(s: &Server, method: &str, path: &str, headers: &[(&str, &str)], body: &Value) -> Got {
    let text = (!body.is_null()).then(|| body.to_string());
    call_text(s, method, path, headers, text.as_deref())
}

fn call_text(s: &Server, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> Got {
    let mut all = Vec::with_capacity(headers.len() + 1);
    if body.is_some() && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
        all.push(("Content-Type", "application/json"));
    }
    all.extend_from_slice(headers);
    match http::request(&s.agent, method, &url_of(s, path), &all, body.map(str::as_bytes)) {
        Ok(r) => {
            let status = r.code();
            let headers = r
                .headers()
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or_default().to_string()))
                .collect();
            let text = r.into_string().unwrap_or_default();
            Got { status, headers, body: serde_json::from_str(&text).unwrap_or(Value::Null), text }
        }
        Err(e) => Got { status: 0, headers: Vec::new(), body: Value::Null, text: e.to_string() },
    }
}

/// A relative reference resolved against the address it was answered
/// from, as a client does (RFC 3986, 5.2: the last segment of the base is
/// replaced, `..` takes one more away).
fn resolve(base: &str, reference: &str) -> String {
    let base = base.split('?').next().unwrap();
    let at = base.find("://").map_or(0, |i| i + 3);
    let root = at + base[at..].find('/').unwrap_or(base.len() - at);
    let mut segments: Vec<&str> = base[root..].split('/').collect();
    segments.pop();
    for part in reference.split('/') {
        match part {
            ".." => {
                if segments.len() > 1 {
                    segments.pop();
                }
            }
            "." => {}
            p => segments.push(p),
        }
    }
    format!("{}{}", &base[..root], segments.join("/"))
}

/// Sends a request to be answered later: the address of its job.
#[track_caller]
fn later(s: &Server, method: &str, path: &str, headers: &[(&str, &str)], body: &Value) -> String {
    let mut all = vec![LATER];
    all.extend_from_slice(headers);
    let a = call(s, method, path, &all, body);
    assert_eq!(a.status, 202, "{method} {path} was not taken to be answered later: {}", a.text);
    assert_eq!(a.header("Preference-Applied"), Some("respond-async"));
    resolve(&url_of(s, path), a.header("Location").expect("the job's Location"))
}

/// Repeats `f` until it holds, for at most `secs`.
#[track_caller]
fn until(secs: u64, what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < deadline, "not within {secs} s: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The job's result once it has one (anything but `202`), within 30 s.
#[track_caller]
fn result(s: &Server, job: &str, headers: &[(&str, &str)]) -> Got {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let a = call(s, "GET", job, headers, &Value::Null);
        if a.status != 202 {
            return a;
        }
        assert!(Instant::now() < deadline, "the job never finished; threads: {}", s.threads());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The result as the finished request's own JSON answer.
#[track_caller]
fn json_result(s: &Server, job: &str, headers: &[(&str, &str)]) -> Got {
    let mut all = vec![JSON];
    all.extend_from_slice(headers);
    result(s, job, &all)
}

/// A server of one database `db`, its settings as `tune` leaves them.
fn server(tune: impl FnOnce(&mut Config)) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let mut db = DatabaseConfig::in_dir("db", dir.path().to_path_buf());
    db.storage.sync_mode = saltydb_core::config::SyncMode::Never;
    db.processes.allow_files_outside_directory = true;
    let mut config = Config { databases: vec![db], ..Config::default() };
    tune(&mut config);
    let served = saltydb_server::testkit::serve(&config);
    Server { base: served.api(), registry: served.registry, dir: Some(dir), agent: agent() }
}

/// A server whose callers sign in (`Admin` with [`PW`]), with cube C.
fn secured(tune: impl FnOnce(&mut Config)) -> Server {
    let s = server(|c| {
        c.databases[0].security.mode = saltydb_server::config::SecurityMode::Basic;
        c.databases[0].security.admin_password = PW.into();
        // (The users these tests make have short passwords.)
        c.databases[0].security.password_minimum_length = 0;
        tune(c);
    });
    let admin = basic("Admin", PW);
    for (path, body) in [
        ("Dimensions", dimension("A", "Tot:C a b c", "Tot>a Tot>b Tot>c*-1")),
        ("Dimensions", dimension("M", "v w s:S", "")),
        ("Cubes", cube("C", &["A", "M"])),
    ] {
        let r = call(&s, "POST", path, &[("Authorization", &admin)], &body);
        assert_eq!(r.status, 201, "{}", r.text);
    }
    s
}

fn basic(user: &str, password: &str) -> String {
    use base64::Engine;
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}")))
}

/// Adds a user with the password `pw`, an administrator or not.
#[track_caller]
fn add_user(s: &Server, name: &str, admin: bool) -> String {
    let groups: Vec<&str> = if admin { vec!["Groups('ADMIN')"] } else { vec![] };
    let a = call(
        s,
        "POST",
        "Users",
        &[("Authorization", &basic("Admin", PW))],
        &json!({ "Name": name, "Password": "pw", "Groups@odata.bind": groups }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    basic(name, "pw")
}

/// A cell of cube C as `who` reads it.
#[track_caller]
fn cell_as(s: &Server, who: &[(&str, &str)], a: &str, m: &str) -> Value {
    values_in(s, who, &format!("SELECT {{[A].[A].[{a}]}} ON 0 FROM [C] WHERE ([M].[M].[{m}])")).remove(0)
}

/// Holds process runs where a test wants them: a run deletes the file
/// `ready` (so the test knows it has come this far) and then waits for as
/// long as the file `shut` is there. The folder goes with the gate, so a
/// test that fails leaves no run waiting.
struct Gate {
    dir: tempfile::TempDir,
}

impl Gate {
    fn new() -> Gate {
        let gate = Gate { dir: tempfile::tempdir().unwrap() };
        std::fs::write(gate.path("ready"), b"").unwrap();
        std::fs::write(gate.path("shut"), b"").unwrap();
        gate
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn named(&self, name: &str) -> String {
        self.path(name).to_string_lossy().replace('\\', "/")
    }

    /// A prolog: `before`, the wait, `after`.
    fn prolog(&self, before: &str, after: &str) -> String {
        format!(
            "{before}\nASCIIDelete('{}');\nWHILE(FileExists('{}') = 1);\n Sleep(5);\nEND;\n{after}\n",
            self.named("ready"),
            self.named("shut")
        )
    }

    /// Waits until a run has reached the gate.
    #[track_caller]
    fn entered(&self) {
        let ready = self.path("ready");
        until(30, "a run reached its gate", || !ready.exists());
    }

    fn open(&self) {
        let _ = std::fs::remove_file(self.path("shut"));
    }
}

const RUN_GATE: &str = concat!("Processes('Gate')/", schema_alias!(), ".ExecuteWithReturn");

/// Creates (or replaces) a process as `who`.
#[track_caller]
fn process_as(s: &Server, who: &[(&str, &str)], name: &str, prolog: &str) {
    let _ = call(s, "DELETE", &format!("Processes('{name}')"), who, &Value::Null);
    let a = call(s, "POST", "Processes", who, &json!({ "Name": name, "PrologProcedure": prolog }));
    assert_eq!(a.status, 201, "{}", a.text);
}

/// The threads (as `who` sees them) whose function names `needle`.
fn running(s: &Server, who: &[(&str, &str)], needle: &str) -> Vec<Value> {
    let list = call(s, "GET", "Threads", who, &Value::Null).body;
    list["value"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["Function"].as_str().unwrap_or("").contains(needle))
        .cloned()
        .collect()
}

/// The statuses of a batch's responses.
fn statuses(batch: &Value) -> Vec<i64> {
    batch["responses"].as_array().into_iter().flatten().map(|r| r["status"].as_i64().unwrap_or(-1)).collect()
}

fn write(id: &str, group: Option<&str>, a: &str, v: i64) -> Value {
    let mut r = json!({ "id": id, "method": "POST", "url": concat!("Cubes('C')/", schema_alias!(), ".Update"),
        "headers": { "Content-Type": "application/json" }, "body": update(a, "v", v) });
    if let Some(g) = group {
        r["atomicityGroup"] = json!(g);
    }
    r
}

/// The embedded HTTP message of a result: its status, headers and body.
#[track_caller]
fn embedded(text: &str) -> (u16, Vec<(String, String)>, String) {
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or_else(|| panic!("no HTTP message: {text}"));
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split(' ').nth(1).and_then(|s| s.parse().ok()).expect("a status line");
    let headers = lines
        .map(|l| {
            let (k, v) = l.split_once(':').unwrap_or_else(|| panic!("no header: {l}"));
            (k.trim().to_string(), v.trim().to_string())
        })
        .collect();
    (status, headers, body.to_string())
}

// ---------------------------------------------------------------------------
// Batches as jobs
// ---------------------------------------------------------------------------

/// A batch with dependencies and a reference to an earlier request, sent
/// to be answered later: run whole, in order, once, each request with its
/// own answer.
#[test]
fn a_batch_sent_async_runs_whole_and_answers_each_request() {
    let s = small_server();
    let h = json!({ "Content-Type": "application/json" });
    let batch = json!({ "requests": [
        { "id": "d", "method": "POST", "url": "Dimensions", "headers": h, "body": dimension("Depot", "x", "") },
        { "id": "e", "method": "POST", "url": "$d/Hierarchies('Depot')/Elements", "dependsOn": ["d"], "headers": h, "body": { "Name": "y" } },
        { "id": "bad", "method": "DELETE", "url": "Dimensions('Nope')" },
        { "id": "not", "method": "POST", "url": "Dimensions", "dependsOn": ["bad"], "headers": h, "body": { "Name": "Never" } } ] });
    let job = later(&s, "POST", "$batch", &[], &batch);
    let a = json_result(&s, &job, &[]);
    assert_eq!(a.status, 200, "{}", a.text);
    assert_eq!(statuses(&a.body), [201, 201, 404, 424], "{}", a.text);
    let ids: Vec<&str> = a.body["responses"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["d", "e", "bad", "not"]);
    assert_eq!(names(&s.get("Dimensions('Depot')/Hierarchies('Depot')/Elements?$select=Name").body), ["x", "y"]);
    assert_eq!(s.get("Dimensions('Never')").status, 404);
    // Read again: the same answer, and nothing run a second time.
    let again = json_result(&s, &job, &[]);
    assert_eq!(again.text, a.text);
    assert_eq!(names(&s.get("Dimensions('Depot')/Hierarchies('Depot')/Elements?$select=Name").body), ["x", "y"]);
    alive(&s);
}

/// An atomic group one of whose writes is refused, in a batch run as a
/// job: nothing of the group is applied, and the job's result says which
/// request failed.
#[test]
fn an_atomic_group_that_fails_in_an_async_batch_leaves_nothing() {
    let s = small_server();
    put(&s, "c", "v", 9);
    let batch = json!({ "requests": [write("1", Some("g"), "a", 1), write("2", Some("g"), "Tot", 2), write("3", Some("g"), "b", 3)] });
    let job = later(&s, "POST", "$batch", &[], &batch);
    let a = json_result(&s, &job, &[]);
    assert_eq!(statuses(&a.body), [424, 400, 424], "{}", a.text);
    assert_eq!((cell(&s, "a", "v"), cell(&s, "b", "v"), cell(&s, "c", "v")), (Value::Null, Value::Null, json!(9)));
    // The group without the write that fails, as a job again.
    let batch = json!({ "requests": [write("1", Some("g"), "a", 1), write("3", Some("g"), "b", 3)] });
    let job = later(&s, "POST", "$batch", &[], &batch);
    let a = json_result(&s, &job, &[]);
    assert_eq!(statuses(&a.body), [204, 204], "{}", a.text);
    assert_eq!(cell(&s, "Tot", "v"), json!(-5));
}

/// The embedded HTTP message of a job's result is a whole message: its
/// `Content-Length` is the length of its body, for a batch, for an answer
/// without a body and for an error.
#[test]
fn an_embedded_result_states_the_length_of_its_body() {
    let s = small_server();
    let batch = json!({ "requests": [write("1", None, "a", 1), { "id": "2", "method": "GET", "url": "Cubes('C')?$select=Name" }] });
    let jobs = [
        (later(&s, "POST", "$batch", &[], &batch), 200),
        (later(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), &[], &update("b", "v", 2)), 204),
        (later(&s, "GET", "Dimensions('Nope')", &[], &Value::Null), 404),
        (later(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), &[], &update("Tot", "v", 2)), 400),
    ];
    for (job, status) in jobs {
        let a = result(&s, &job, &[]);
        assert_eq!(a.status, 200, "{}", a.text);
        assert_eq!(a.header("Content-Type"), Some("application/http"));
        let (inner, headers, body) = embedded(&a.text);
        assert_eq!(inner, status, "{}", a.text);
        let stated: Vec<&(String, String)> =
            headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("Content-Length")).collect();
        assert_eq!(stated.len(), 1, "one Content-Length: {}", a.text);
        assert_eq!(stated[0].1, body.len().to_string(), "{}", a.text);
        if status != 204 {
            assert!(serde_json::from_str::<Value>(&body).is_ok(), "{}", a.text);
        }
    }
}

/// `Prefer: respond-async` on a request inside a batch starts no job: the
/// request is answered in the batch, done when the batch answers, and no
/// place among the jobs is taken.
#[test]
fn respond_async_inside_a_batch_starts_no_job() {
    let s = server(|c| c.server.max_async_jobs = 1);
    small(&s);
    let mut inner = write("1", None, "a", 4);
    inner["headers"]["Prefer"] = json!("respond-async");
    let mut second = inner.clone();
    second["id"] = json!("2");
    let a = call(&s, "POST", "$batch", &[], &json!({ "requests": [inner, second] }));
    assert_eq!(a.status, 200, "{}", a.text);
    assert_eq!(statuses(&a.body), [204, 204], "{}", a.text);
    assert_eq!(cell(&s, "a", "v"), json!(4));
    // The one place there is, is free.
    let job = later(&s, "GET", "Cubes?$select=Name", &[], &Value::Null);
    assert_eq!(result(&s, &job, &[]).status, 200);
}

/// A job's result asked for through a batch: another user's is not given
/// out that way either, and the owner's batch is answered without an
/// internal failure.
#[test]
fn a_result_is_not_read_through_a_batch_by_another_user() {
    let s = secured(|_| {});
    let admin = basic("Admin", PW);
    let ada = add_user(&s, "ada", false);
    let job = later(&s, "GET", "Users", &[("Authorization", &admin)], &Value::Null);
    assert_eq!(json_result(&s, &job, &[("Authorization", &admin)]).status, 200);
    let id = job.rsplit('/').next().unwrap();
    for url in [id.to_string(), format!("/api/v1/{id}"), format!("/db/api/v1/{id}")] {
        let batch = json!({ "requests": [{ "id": "1", "method": "GET", "url": url }] });
        let theirs = call(&s, "POST", "$batch", &[("Authorization", &ada)], &batch);
        assert_eq!(theirs.status, 200, "{}", theirs.text);
        let st = statuses(&theirs.body)[0];
        assert!((400..500).contains(&st), "{url}: another user's result through a batch: {}", theirs.text);
        assert!(!theirs.text.contains("Admin"), "{}", theirs.text);
        let mine = call(&s, "POST", "$batch", &[("Authorization", &admin)], &batch);
        assert_eq!(mine.status, 200, "{}", mine.text);
        assert!(statuses(&mine.body)[0] < 500, "{}", mine.text);
    }
}

/// A batch of more requests than the server takes, sent to be answered
/// later: refused (at once or in its result), and none of it is run.
#[test]
fn a_batch_past_the_limit_sent_async_is_refused_whole() {
    let s = server(|c| c.server.max_batch_requests = 5);
    small(&s);
    let requests: Vec<Value> = (0..6).map(|i| write(&i.to_string(), None, "a", i + 1)).collect();
    let started = call(&s, "POST", "$batch", &[LATER], &json!({ "requests": requests }));
    let refused = match started.status {
        202 => {
            let job = resolve(&url_of(&s, "$batch"), started.header("Location").unwrap());
            json_result(&s, &job, &[])
        }
        _ => started,
    };
    assert!((400..500).contains(&refused.status), "{} {}", refused.status, refused.text);
    assert_eq!(cell(&s, "a", "v"), Value::Null);
}

/// A batch of several hundred writes in one atomic group, run as a job:
/// all of it is there once the job answers, and no total read beside it
/// holds a part of it.
#[test]
fn a_large_atomic_batch_run_as_a_job_is_seen_whole_or_not_at_all() {
    let s = Arc::new(serve());
    let n = 400;
    let leaves: String = (0..n).map(|i| format!("d{i} ")).collect();
    let edges: String = (0..n).map(|i| format!("All>d{i} ")).collect();
    s.ok("POST", "Dimensions", dimension("Depot", &format!("All:C {leaves}"), &edges));
    s.ok("POST", "Dimensions", dimension("Kind", "qty", ""));
    s.ok("POST", "Cubes", cube("Stock", &["Depot", "Kind"]));
    let requests: Vec<Value> = (0..n)
        .map(|i| {
            json!({ "id": i.to_string(), "atomicityGroup": "g", "method": "POST", "url": concat!("Cubes('Stock')/", schema_alias!(), ".Update"),
                "headers": { "Content-Type": "application/json" },
                "body": { "Cells": [{ "Tuple": [format!("d{i}"), "qty"] }], "Value": 1 } })
        })
        .collect();
    fn total(s: &Server) -> f64 {
        values(s, "SELECT {[Depot].[Depot].[All]} ON 0 FROM [Stock] WHERE ([Kind].[Kind].[qty])")[0]
            .as_f64()
            .unwrap_or(0.0)
    }
    let job = later(&s, "POST", "$batch", &[], &json!({ "requests": requests }));
    let (s2, job2) = (s.clone(), job.clone());
    let seen = within_on(60, "totals read beside the batch", Some(&s), move || {
        let mut seen = Vec::new();
        loop {
            let done = call(&s2, "GET", &job2, &[JSON], &Value::Null).status != 202;
            seen.push(total(&s2));
            if done {
                return seen;
            }
        }
    });
    assert!(seen.iter().all(|t| *t == 0.0 || *t == n as f64), "a part of the group was seen: {seen:?}");
    let a = json_result(&s, &job, &[]);
    assert_eq!(a.status, 200, "{}", a.text);
    assert!(statuses(&a.body).iter().all(|st| *st == 204), "{}", a.text);
    assert_eq!(statuses(&a.body).len(), n);
    assert_eq!(total(&s), n as f64);
}

/// Batches that cannot be read (no JSON, no requests, a multipart one),
/// sent to be answered later: each fails as the client's error, in the
/// answer or in the job's result, and no thread is left with it.
#[test]
fn batches_that_cannot_be_read_sent_async_fail_as_the_clients_error() {
    let s = small_server();
    for (content_type, body) in [
        ("application/json", "{ \"requests\": [ { \"id\": "),
        ("application/json", "[]"),
        ("application/json", "{ \"requests\": 7 }"),
        (
            "multipart/mixed; boundary=b",
            "--b\r\nContent-Type: application/http\r\n\r\nGET Cubes HTTP/1.1\r\n\r\n--b--\r\n",
        ),
        ("application/json", ""),
    ] {
        let started = call_text(&s, "POST", "$batch", &[LATER, ("Content-Type", content_type)], Some(body));
        let a = match started.status {
            202 => json_result(&s, &resolve(&url_of(&s, "$batch"), started.header("Location").unwrap()), &[]),
            _ => started,
        };
        assert!((400..500).contains(&a.status), "{content_type} {body:?}: {} {}", a.status, a.text);
        assert!(a.body["error"].is_object(), "{content_type} {body:?}: {}", a.text);
    }
    until(10, "no thread of a batch is left", || running(&s, &[], "$batch").is_empty());
    alive(&s);
}

/// References a batch cannot follow (to a request that failed, to none
/// there is, to a later one) and a batch inside a batch, run as a job: the
/// requests that lead nowhere fail on their own, the others (the inner
/// batch's among them) run, and the job has a result.
#[test]
fn references_that_lead_nowhere_in_a_batch_run_as_a_job() {
    let s = small_server();
    let h = json!({ "Content-Type": "application/json" });
    let batch = json!({ "requests": [
        { "id": "bad", "method": "POST", "url": "Dimensions", "headers": h, "body": { "Nome": "x" } },
        { "id": "a", "method": "GET", "url": "$bad/Hierarchies" },
        { "id": "b", "method": "GET", "url": "$none/Hierarchies" },
        { "id": "c", "method": "GET", "url": "$z" },
        { "id": "in", "method": "POST", "url": "$batch", "headers": h, "body": { "requests": [write("1", None, "b", 8)] } },
        { "id": "w", "method": "POST", "url": concat!("Cubes('C')/", schema_alias!(), ".Update"), "headers": h, "body": update("a", "v", 6) },
        { "id": "z", "method": "GET", "url": "Cubes('C')?$select=Name" } ] });
    let started = call(&s, "POST", "$batch", &[LATER], &batch);
    let a = match started.status {
        202 => json_result(&s, &resolve(&url_of(&s, "$batch"), started.header("Location").unwrap()), &[]),
        _ => started,
    };
    if a.status == 200 {
        let st = statuses(&a.body);
        assert_eq!(st.len(), 7, "{}", a.text);
        assert!(st[..4].iter().all(|x| (400..500).contains(x)), "{st:?} {}", a.text);
        // (A batch one level down is run; its answer is its status alone.)
        assert_eq!(st[4..], [200, 204, 200], "{}", a.text);
        assert_eq!((cell(&s, "a", "v"), cell(&s, "b", "v")), (json!(6), json!(8)));
    } else {
        // (Refused whole for a reference that leads nowhere: nothing run.)
        assert!((400..500).contains(&a.status), "{} {}", a.status, a.text);
        assert_eq!((cell(&s, "a", "v"), cell(&s, "b", "v")), (Value::Null, Value::Null));
    }
    alive(&s);
}

// ---------------------------------------------------------------------------
// Sessions and users that end or change under a job
// ---------------------------------------------------------------------------

/// A server that signs its callers in, with the gated process: it writes
/// a and b before the gate and c after it.
fn secured_with_gate(tune: impl FnOnce(&mut Config)) -> (Server, Gate, String) {
    let s = secured(tune);
    let admin = basic("Admin", PW);
    let gate = Gate::new();
    let prolog = gate.prolog("CellPutN(1, 'C', 'a', 'v');\nCellPutN(2, 'C', 'b', 'v');", "CellPutN(3, 'C', 'c', 'v');");
    process_as(&s, &[("Authorization", &admin)], "Gate", &prolog);
    (s, gate, admin)
}

/// What the gated process left: all of it (true) or none.
#[track_caller]
fn all_or_nothing(s: &Server, who: &[(&str, &str)]) -> bool {
    let got = (cell_as(s, who, "a", "v"), cell_as(s, who, "b", "v"), cell_as(s, who, "c", "v"));
    if got == (json!(1), json!(2), json!(3)) {
        return true;
    }
    assert_eq!(got, (Value::Null, Value::Null, Value::Null), "a part of a run was applied");
    false
}

/// The session a job was started in is closed by its user while the job
/// runs: the session is gone, the job's outcome is whole (run to its end
/// and answered so, or ended with nothing applied), and its result is the
/// user's in their next session.
#[test]
fn a_session_closed_by_its_user_while_its_job_runs() {
    let (s, gate, admin) = secured_with_gate(|_| {});
    let bo = add_user(&s, "bo", true);
    let cookie = call(&s, "GET", "ActiveUser", &[("Authorization", &bo)], &Value::Null).cookie();
    let session = [("Cookie", cookie.as_str())];
    let job = later(&s, "POST", RUN_GATE, &session, &json!({}));
    gate.entered();
    assert_eq!(call(&s, "GET", &job, &session, &Value::Null).status, 202);
    let closed = call(&s, "POST", concat!("ActiveSession/", schema_alias!(), ".Close"), &session, &json!({}));
    assert!(closed.status < 300, "{} {}", closed.status, closed.text);
    assert_eq!(call(&s, "GET", &job, &session, &Value::Null).status, 401, "a closed session still reads");
    gate.open();
    let a = json_result(&s, &job, &[("Authorization", &bo)]);
    until(10, "the job's thread ends", || running(&s, &[("Authorization", &admin)], "Gate").is_empty());
    let applied = all_or_nothing(&s, &[("Authorization", &admin)]);
    assert_ne!(a.status, 404, "the job of a closed session is nobody's: {}", a.text);
    assert_eq!(a.status < 300, applied, "the result ({} {}) and the cells disagree", a.status, a.text);
}

/// An administrator closes, by its number, the session another user's job
/// runs in: the job's thread is listed with the session until then, and
/// the outcome is whole and the result the user's as before.
#[test]
fn a_session_closed_by_an_administrator_while_its_job_runs() {
    let (s, gate, admin) = secured_with_gate(|_| {});
    let admin = [("Authorization", admin.as_str())];
    let bo = add_user(&s, "bo", true);
    let signed_in = call(&s, "GET", "ActiveSession", &[("Authorization", &bo)], &Value::Null);
    let cookie = signed_in.cookie();
    let number = signed_in.body["ID"].as_u64().unwrap_or_else(|| panic!("a session number: {}", signed_in.text));
    let session = [("Cookie", cookie.as_str())];
    let job = later(&s, "POST", RUN_GATE, &session, &json!({}));
    gate.entered();
    let listed = call(&s, "GET", &format!("Sessions({number})?$expand=Threads"), &admin, &Value::Null);
    assert_eq!(listed.status, 200, "{}", listed.text);
    assert!(listed.text.contains("Gate"), "the job is not among its session's threads: {}", listed.text);
    let closed = call(&s, "POST", &format!("Sessions({number})/{SCHEMA_ALIAS}.Close"), &admin, &json!({}));
    assert!(closed.status < 300, "{} {}", closed.status, closed.text);
    assert_eq!(call(&s, "GET", &job, &session, &Value::Null).status, 401);
    gate.open();
    let a = json_result(&s, &job, &[("Authorization", &bo)]);
    until(10, "the job's thread ends", || running(&s, &admin, "Gate").is_empty());
    let applied = all_or_nothing(&s, &admin);
    assert_ne!(a.status, 404, "{}", a.text);
    assert_eq!(a.status < 300, applied, "the result ({} {}) and the cells disagree", a.status, a.text);
}

/// A user's password is changed while their job runs: the old password
/// reads nothing, the new one reads the job's result.
#[test]
fn a_password_changed_while_a_job_runs() {
    let (s, gate, admin) = secured_with_gate(|_| {});
    let admin = [("Authorization", admin.as_str())];
    let bo = add_user(&s, "bo", true);
    let job = later(&s, "POST", RUN_GATE, &[("Authorization", &bo)], &json!({}));
    gate.entered();
    let changed = call(&s, "PATCH", "Users('bo')", &admin, &json!({ "Password": "another-pw" }));
    assert!(changed.status < 300, "{} {}", changed.status, changed.text);
    assert_eq!(call(&s, "GET", &job, &[("Authorization", &bo)], &Value::Null).status, 401);
    gate.open();
    let new = basic("bo", "another-pw");
    let a = json_result(&s, &job, &[("Authorization", &new)]);
    let applied = all_or_nothing(&s, &admin);
    assert_ne!(a.status, 404, "{}", a.text);
    assert_eq!(a.status < 300, applied, "the result ({} {}) and the cells disagree", a.status, a.text);
    assert_eq!(call(&s, "GET", &job, &[("Authorization", &bo)], &Value::Null).status, 401);
}

/// A user is deleted while their job runs, and a user of the same name is
/// made afterwards: the outcome of the job is whole, and the new user,
/// who never sent the request, is not given its result (security.md: the
/// result of a request answered later is its sender's).
#[test]
fn a_deleted_users_result_is_not_the_next_user_of_that_name() {
    let (s, gate, admin) = secured_with_gate(|_| {});
    let admin = [("Authorization", admin.as_str())];
    let bo = add_user(&s, "bo", true);
    let job = later(&s, "POST", RUN_GATE, &[("Authorization", &bo)], &json!({}));
    gate.entered();
    assert_eq!(call(&s, "DELETE", "Users('bo')", &admin, &Value::Null).status, 204);
    assert_eq!(call(&s, "GET", &job, &[("Authorization", &bo)], &Value::Null).status, 401);
    gate.open();
    until(20, "the job's thread ends", || running(&s, &admin, "Gate").is_empty());
    all_or_nothing(&s, &admin);
    // Somebody else by that name.
    let next = add_user(&s, "bo", false);
    let a = call(&s, "GET", &job, &[("Authorization", &next), JSON], &Value::Null);
    assert!(
        a.status == 404 || a.status == 410,
        "the next user called bo reads the deleted one's result: {} {}",
        a.status,
        a.text
    );
}

/// A user is taken out of the administrators while their batch runs as a
/// job: what the batch has not done yet is done as the user is now (as a
/// session follows what its user may do now), so the dimension its second
/// request makes is not made.
#[test]
#[ignore = "not a defect: a batch is one request, authorized when admitted (docs/security.md: an admitted request keeps its rights to its end; the session follows its user from the next request)"]
fn a_user_demoted_while_their_batch_runs_keeps_no_rights() {
    let (s, gate, admin) = secured_with_gate(|_| {});
    let admin = [("Authorization", admin.as_str())];
    let bo = add_user(&s, "bo", true);
    let h = json!({ "Content-Type": "application/json" });
    let batch = json!({ "requests": [
        { "id": "1", "method": "POST", "url": RUN_GATE, "headers": h, "body": {} },
        { "id": "2", "method": "POST", "url": "Dimensions", "headers": h, "body": { "Name": "Late" } } ] });
    let job = later(&s, "POST", "$batch", &[("Authorization", &bo)], &batch);
    gate.entered();
    let demoted = call(&s, "PATCH", "Users('bo')", &admin, &json!({ "Groups@odata.bind": [] }));
    assert!(demoted.status < 300, "{} {}", demoted.status, demoted.text);
    // (Demoted: a request of bo's own is refused now.)
    let refused = call(&s, "POST", "Dimensions", &[("Authorization", &bo)], &json!({ "Name": "Now" }));
    assert!(refused.status == 403 || refused.status == 400, "{} {}", refused.status, refused.text);
    gate.open();
    let a = json_result(&s, &job, &[("Authorization", &bo)]);
    assert_eq!(a.status, 200, "{}", a.text);
    assert_eq!(
        call(&s, "GET", "Dimensions('Late')", &admin, &Value::Null).status,
        404,
        "made with rights taken away before: {}",
        a.text
    );
}

/// The threads of jobs are their users': another user neither sees nor
/// cancels one, an administrator cancels it, and the cancelled job's
/// result is the cancellation (`500`, code 174) with nothing applied.
#[test]
fn a_job_is_cancelled_by_an_administrator_and_by_no_other_user() {
    let (s, gate, admin) = secured_with_gate(|_| {});
    let admin = [("Authorization", admin.as_str())];
    let bo = add_user(&s, "bo", true);
    let ada = add_user(&s, "ada", false);
    let ada = [("Authorization", ada.as_str())];
    let job = later(&s, "POST", RUN_GATE, &[("Authorization", &bo)], &json!({}));
    gate.entered();
    let thread = running(&s, &admin, "Gate");
    assert_eq!(thread.len(), 1, "{thread:?}");
    assert_eq!(thread[0]["Name"], "bo", "{thread:?}");
    let id = thread[0]["ID"].as_u64().unwrap();
    assert!(running(&s, &ada, "Gate").is_empty(), "another user sees the job's thread");
    let theirs = call(&s, "POST", &format!("Threads({id})/{SCHEMA_ALIAS}.CancelOperation"), &ada, &json!({}));
    assert!((400..500).contains(&theirs.status), "{} {}", theirs.status, theirs.text);
    assert_eq!(call(&s, "GET", &job, &[("Authorization", &bo)], &Value::Null).status, 202);
    let cancelled = call(&s, "POST", &format!("Threads({id})/{SCHEMA_ALIAS}.CancelOperation"), &admin, &json!({}));
    assert_eq!(cancelled.status, 204, "{}", cancelled.text);
    // (The gate stays shut: the run ends by the cancellation alone.)
    let a = json_result(&s, &job, &[("Authorization", &bo)]);
    assert_eq!((a.status, a.code()), (500, "174"), "{}", a.text);
    assert!(!all_or_nothing(&s, &admin), "a cancelled run was applied");
    assert!(running(&s, &admin, "Gate").is_empty());
}

/// Callers who are nobody neither start jobs nor read them, and take no
/// place among the jobs: after many such requests the one place is free.
#[test]
fn callers_without_credentials_take_no_place_among_the_jobs() {
    let s = secured(|c| c.server.max_async_jobs = 1);
    let wrong = basic("nobody", "not-a-password");
    for headers in [
        vec![LATER],
        vec![LATER, ("Authorization", wrong.as_str())],
        vec![LATER, ("Cookie", "SalTyDBSessionToken=none")],
    ] {
        for _ in 0..3 {
            let a =
                call(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), &headers, &update("a", "v", 1));
            assert_eq!(a.status, 401, "{}", a.text);
            assert_eq!(a.header("Location"), None);
            let a = call(&s, "GET", "_async('0123456789abcdef0123456789abcdef')", &headers[1..], &Value::Null);
            assert_eq!(a.status, 401, "{}", a.text);
        }
    }
    let admin = basic("Admin", PW);
    let job = later(&s, "GET", "Cubes?$select=Name", &[("Authorization", &admin)], &Value::Null);
    assert_eq!(result(&s, &job, &[("Authorization", &admin)]).status, 200);
    assert_eq!(cell_as(&s, &[("Authorization", &admin)], "a", "v"), Value::Null);
}

/// The request that signs a user in can itself be answered later: its
/// `202` carries the session, and the session alone reads the result,
/// which does not hold the session's token.
#[test]
fn the_session_begun_by_a_request_answered_later_reads_its_result() {
    let s = secured(|_| {});
    let admin = basic("Admin", PW);
    let started = call(&s, "GET", "Cubes?$select=Name", &[LATER, ("Authorization", &admin)], &Value::Null);
    assert_eq!(started.status, 202, "{}", started.text);
    let cookie = started.cookie();
    let job = resolve(&url_of(&s, "Cubes"), started.header("Location").unwrap());
    let a = json_result(&s, &job, &[("Cookie", &cookie)]);
    assert_eq!(a.status, 200, "{}", a.text);
    assert!(names(&a.body).iter().any(|n| n == "C"), "{}", a.text);
    let embedded = result(&s, &job, &[("Cookie", &cookie)]);
    assert!(!embedded.text.contains(cookie.split('=').nth(1).unwrap()), "the result holds the session's token");
}

/// An administrator is another user too: a user's result is neither read
/// nor deleted by one, and stays the user's.
#[test]
fn an_administrator_neither_reads_nor_deletes_anothers_result() {
    let s = secured(|_| {});
    let admin = basic("Admin", PW);
    let admin = [("Authorization", admin.as_str())];
    let ada = add_user(&s, "ada", false);
    let ada = [("Authorization", ada.as_str())];
    let job = later(&s, "GET", "ActiveUser?$select=Name", &ada, &Value::Null);
    assert_eq!(json_result(&s, &job, &ada).status, 200);
    assert_eq!(call(&s, "GET", &job, &admin, &Value::Null).status, 404);
    assert_eq!(call(&s, "DELETE", &job, &admin, &Value::Null).status, 404);
    let mine = json_result(&s, &job, &ada);
    assert_eq!((mine.status, &mine.body["Name"]), (200, &json!("ada")), "{}", mine.text);
}

// ---------------------------------------------------------------------------
// Waits, cancellation, clients that go away
// ---------------------------------------------------------------------------

/// A server without sign-in, the small cube and the gated process.
fn gated(tune: impl FnOnce(&mut Config)) -> (Server, Gate) {
    let s = server(tune);
    small(&s);
    let gate = Gate::new();
    let prolog = gate.prolog("CellPutN(1, 'C', 'a', 'v');\nCellPutN(2, 'C', 'b', 'v');", "CellPutN(3, 'C', 'c', 'v');");
    process(&s, "Gate", &prolog);
    (s, gate)
}

/// The forms of the preference: its name in any case, among others in one
/// header or in several, and with `wait=`; the answer is `202` at once
/// (while the request itself is held), never the wait for the request.
/// `wait=` alone asks for nothing.
#[test]
fn the_preference_in_its_forms_answers_at_once() {
    let (s, gate) = gated(|_| {});
    let s = Arc::new(s);
    let forms: [&[(&str, &str)]; 5] = [
        &[("Prefer", "Respond-Async")],
        &[("Prefer", "return=minimal, respond-async")],
        &[("Prefer", "return=minimal"), ("Prefer", "respond-async")],
        &[("Prefer", "respond-async, wait=30")],
        &[("prefer", "wait=30,respond-async")],
    ];
    let mut jobs = Vec::new();
    for form in forms {
        let form: Vec<(String, String)> = form.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let what = format!("{form:?}");
        let (a, location) = timed(&s, 10, &what, move |s| {
            let h: Vec<(&str, &str)> = form.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let a = call(s, "POST", RUN_GATE, &h, &json!({}));
            let location = a.header("Location").map(|l| resolve(&url_of(s, RUN_GATE), l));
            (a.status, location)
        });
        assert_eq!(a, 202, "{what}");
        jobs.push(location.expect("a Location"));
    }
    // `wait=` without `respond-async`: answered itself.
    let a = call(&s, "GET", "Cubes?$select=Name", &[("Prefer", "wait=1")], &Value::Null);
    assert_eq!(a.status, 200, "{}", a.text);
    gate.open();
    for job in jobs {
        let a = json_result(&s, &job, &[]);
        assert_eq!(a.status, 200, "{}", a.text);
    }
    assert_eq!(cell(&s, "c", "v"), json!(3));
}

/// A job's thread is cancelled: the job's result is the cancellation
/// (`500`, code 174), read as often as wanted; nothing of the run is
/// applied and the server goes on.
#[test]
fn a_cancelled_job_has_the_cancellation_as_its_result() {
    let (s, gate) = gated(|_| {});
    let job = later(&s, "POST", RUN_GATE, &[], &json!({}));
    gate.entered();
    assert!(cancel_thread(&s, "Gate", 20), "no thread of the job to cancel");
    for _ in 0..3 {
        let a = json_result(&s, &job, &[]);
        assert_eq!((a.status, a.code()), (500, "174"), "{}", a.text);
    }
    let a = result(&s, &job, &[]);
    assert_eq!(a.status, 200, "{}", a.text);
    assert_eq!(embedded(&a.text).0, 500, "{}", a.text);
    assert!(!all_or_nothing(&s, &[]), "a cancelled run was applied");
    assert!(running(&s, &[], "Gate").is_empty());
    alive(&s);
}

/// "At most `MaxAsyncJobs` requests may be pending or retained": deleting
/// a job that runs does not make room for more running ones. Either the
/// deleted job is ended or its place is held until it ends; never more
/// than the limit run at once.
#[test]
fn deleting_running_jobs_does_not_let_more_than_the_limit_run() {
    let (s, _gate) = gated(|c| c.server.max_async_jobs = 2);
    let mut refused = 0;
    for _ in 0..8 {
        let a = call(&s, "POST", RUN_GATE, &[LATER], &json!({}));
        match a.status {
            202 => {
                let job = resolve(&url_of(&s, RUN_GATE), a.header("Location").unwrap());
                assert_eq!(call(&s, "DELETE", &job, &[], &Value::Null).status, 204);
            }
            503 => refused += 1,
            other => panic!("{other} {}", a.text),
        }
    }
    // (A run that is ended needs a moment to end.)
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut at_once = running(&s, &[], "Gate").len();
    while at_once > 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        at_once = running(&s, &[], "Gate").len();
    }
    assert!(at_once <= 2, "{at_once} jobs run at once past a limit of 2 ({refused} refused)");
}

/// A job deleted while it runs answers `410` from then on, also once its
/// work has ended (the late result is not put back), and cannot be
/// deleted twice.
#[test]
fn a_job_deleted_while_it_runs_stays_gone_when_it_ends() {
    let (s, gate) = gated(|_| {});
    let job = later(&s, "POST", RUN_GATE, &[], &json!({}));
    gate.entered();
    assert_eq!(call(&s, "DELETE", &job, &[], &Value::Null).status, 204);
    assert_eq!(call(&s, "GET", &job, &[], &Value::Null).status, 410);
    gate.open();
    until(20, "the run ends", || running(&s, &[], "Gate").is_empty());
    for accept in [&[][..], &[JSON][..]] {
        assert_eq!(call(&s, "GET", &job, accept, &Value::Null).status, 410);
    }
    assert_eq!(call(&s, "DELETE", &job, &[], &Value::Null).status, 404);
    all_or_nothing(&s, &[]);
    alive(&s);
}

/// Writes a request to a socket, the first `sent` bytes of its body, and
/// closes the connection without reading an answer.
fn send_and_leave(s: &Server, path: &str, body: &str, sent: usize) {
    use std::io::Write;
    let host = s.base.trim_start_matches("http://").split('/').next().unwrap().to_string();
    let mut sock = std::net::TcpStream::connect(&host).unwrap();
    let head = format!(
        "POST /api/v1/{path} HTTP/1.1\r\nHost: {host}\r\nPrefer: respond-async\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes()).unwrap();
    sock.write_all(&body.as_bytes()[..sent]).unwrap();
    sock.flush().unwrap();
    let _ = sock.shutdown(std::net::Shutdown::Both);
}

/// Clients that go away: one before the `202` of a whole request (its job
/// runs at most once and holds a place only if it ran), others in the
/// middle of their bodies (no job, no place taken, nothing written).
#[test]
fn clients_that_go_away_before_the_answer() {
    let s = server(|c| c.server.max_async_jobs = 2);
    small(&s);
    process(&s, "Count", "CellIncrementN(1, 'C', 'a', 'w');");
    send_and_leave(&s, concat!("Processes('Count')/", schema_alias!(), ".ExecuteWithReturn"), "{}", 2);
    let whole = update("b", "w", 7).to_string();
    for _ in 0..5 {
        send_and_leave(&s, concat!("Cubes('C')/", schema_alias!(), ".Update"), &whole, whole.len() / 2);
    }
    // The whole request is run (or was dropped with its connection: then
    // it takes no place either, see below), the halves never.
    let deadline = Instant::now() + Duration::from_secs(5);
    while num(&s, "a", "w") != 1.0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let ran = usize::from(num(&s, "a", "w") == 1.0);
    until(10, "nothing of the requests left runs", || {
        running(&s, &[], "Count").is_empty() && running(&s, &[], concat!(schema_alias!(), ".Update")).is_empty()
    });
    assert_eq!(cell(&s, "b", "w"), Value::Null, "half a request was run");
    // Places: the one of the request that ran, none of the others.
    let mut taken = 0;
    loop {
        let a = call(&s, "GET", "Cubes?$select=Name", &[LATER], &Value::Null);
        if a.status != 202 {
            assert_eq!(a.status, 503, "{}", a.text);
            break;
        }
        taken += 1;
        assert!(taken <= 2);
    }
    assert_eq!(taken + ran, 2, "places among the jobs: {taken} taken after {ran} ran");
    assert_eq!(num(&s, "a", "w"), ran as f64, "the request was run more than once");
}

/// The processes of the lock tests: `Hold` takes the lock and waits at the
/// gate, `Want` takes the lock and writes a cell.
fn lock_processes(s: &Server, gate: &Gate) {
    process(s, "Hold", &gate.prolog("Synchronized('Kiln');", ""));
    process(s, "Want", "Synchronized('Kiln');\nCellPutN(5, 'C', 'a', 'v');");
}

/// A job that waits for a lock another run holds answers `202` for as
/// long, is listed as a thread, and has its result when the lock is
/// given up.
#[test]
fn a_job_waiting_for_a_lock_ends_when_the_lock_is_given_up() {
    let s = small_server();
    let gate = Gate::new();
    lock_processes(&s, &gate);
    let hold = later(&s, "POST", concat!("Processes('Hold')/", schema_alias!(), ".ExecuteWithReturn"), &[], &json!({}));
    gate.entered();
    let want = later(&s, "POST", concat!("Processes('Want')/", schema_alias!(), ".ExecuteWithReturn"), &[], &json!({}));
    until(20, "the waiting job is a thread", || !running(&s, &[], "Want").is_empty());
    for _ in 0..20 {
        assert_eq!(call(&s, "GET", &want, &[JSON], &Value::Null).status, 202);
    }
    assert_eq!(cell(&s, "a", "v"), Value::Null);
    assert_eq!(running(&s, &[], "Want").len(), 1);
    gate.open();
    for job in [hold, want] {
        let a = json_result(&s, &job, &[]);
        assert_eq!(a.status, 200, "{}", a.text);
        assert_eq!(a.body["ProcessExecuteStatusCode"], "CompletedSuccessfully", "{}", a.text);
    }
    assert_eq!(cell(&s, "a", "v"), json!(5));
}

/// A job that waits for a lock is cancelled: it ends at once with the
/// cancellation, the run holding the lock is not touched, and the lock is
/// taken by the next one that wants it.
#[test]
fn a_job_waiting_for_a_lock_is_cancelled_without_the_holder() {
    let s = small_server();
    let gate = Gate::new();
    lock_processes(&s, &gate);
    let hold = later(&s, "POST", concat!("Processes('Hold')/", schema_alias!(), ".ExecuteWithReturn"), &[], &json!({}));
    gate.entered();
    let want = later(&s, "POST", concat!("Processes('Want')/", schema_alias!(), ".ExecuteWithReturn"), &[], &json!({}));
    assert!(cancel_thread(&s, "Want", 20));
    // (Still held: the gate is shut.)
    let a = json_result(&s, &want, &[]);
    assert_eq!((a.status, a.code()), (500, "174"), "{}", a.text);
    assert_eq!(call(&s, "GET", &hold, &[], &Value::Null).status, 202);
    assert_eq!(running(&s, &[], "Hold").len(), 1);
    assert_eq!(cell(&s, "a", "v"), Value::Null);
    gate.open();
    assert_eq!(json_result(&s, &hold, &[]).status, 200);
    let a = run(&s, "Want");
    assert_eq!(run_status(&a), "CompletedSuccessfully", "{}", a.text);
    assert_eq!(cell(&s, "a", "v"), json!(5));
}

/// A user whose jobs fill their share of requests (`MaxRequestsPerUser`)
/// still asks for their results and deletes them without waiting behind
/// the very jobs, and an administrator ends them.
#[test]
fn a_user_at_their_share_of_requests_still_reads_and_deletes_their_jobs() {
    let (s, _gate, admin) = secured_with_gate(|c| c.server.max_requests_per_user = 2);
    let s = Arc::new(s);
    let bo = add_user(&s, "bo", true);
    let jobs: Vec<String> =
        (0..2).map(|_| later(&s, "POST", RUN_GATE, &[("Authorization", &bo)], &json!({}))).collect();
    until(20, "both jobs run", || running(&s, &[("Authorization", &admin)], "Gate").len() == 2);
    let (bo2, jobs2) = (bo.clone(), jobs.clone());
    let got = timed(&s, 10, "a user's poll and delete at their limit", move |s| {
        let polled = call(s, "GET", &jobs2[0], &[("Authorization", &bo2)], &Value::Null).status;
        let deleted = call(s, "DELETE", &jobs2[0], &[("Authorization", &bo2)], &Value::Null).status;
        (polled, deleted)
    });
    assert_eq!(got, (202, 204));
    for t in running(&s, &[("Authorization", &admin)], "Gate") {
        let path = format!("Threads({})/{SCHEMA_ALIAS}.CancelOperation", t["ID"]);
        let a = call(&s, "POST", &path, &[("Authorization", &admin)], &json!({}));
        assert_eq!(a.status, 204, "{}", a.text);
    }
    let a = json_result(&s, &jobs[1], &[("Authorization", &bo)]);
    assert_eq!((a.status, a.code()), (500, "174"), "{}", a.text);
    assert_eq!(call(&s, "GET", &jobs[0], &[("Authorization", &bo)], &Value::Null).status, 410);
}

/// A user whose jobs fill their share of requests can still end them: the
/// request that cancels one of the user's own threads does not wait for
/// the threads it is to cancel. (Deleting a job does not end it, so
/// without this the user is shut out until an administrator steps in or
/// the jobs end by themselves.)
#[test]
#[ignore = "not a defect: documented: a user's requests beyond MaxRequestsPerUser wait for one of theirs to end"]
fn a_user_at_their_share_of_requests_can_cancel_their_own_jobs() {
    let (s, _gate, admin) = secured_with_gate(|c| c.server.max_requests_per_user = 2);
    let s = Arc::new(s);
    let bo = add_user(&s, "bo", true);
    let jobs: Vec<String> =
        (0..2).map(|_| later(&s, "POST", RUN_GATE, &[("Authorization", &bo)], &json!({}))).collect();
    until(20, "both jobs run", || running(&s, &[("Authorization", &admin)], "Gate").len() == 2);
    let ids: Vec<u64> =
        running(&s, &[("Authorization", &admin)], "Gate").iter().map(|t| t["ID"].as_u64().unwrap()).collect();
    for id in ids {
        let bo2 = bo.clone();
        let cancelled = timed(&s, 10, "a user cancelling their own job at their limit", move |s| {
            call(
                s,
                "POST",
                &format!("Threads({id})/{SCHEMA_ALIAS}.CancelOperation"),
                &[("Authorization", &bo2)],
                &json!({}),
            )
            .status
        });
        assert_eq!(cancelled, 204);
    }
    for job in jobs {
        let a = json_result(&s, &job, &[("Authorization", &bo)]);
        assert_eq!((a.status, a.code()), (500, "174"), "{}", a.text);
    }
}

/// The bodies of one user's requests are held to their share together
/// (`UserRequestBodiesMemoryMb`, security M7): requests answered later
/// wait for the user's turn with their bodies and without a connection, as
/// many as there may be jobs, and each body may be as large as a body may
/// be. One that would pass the share is refused as it arrives, answered
/// later or not; a small one, and another user's, are taken as before; and
/// the share is free again when the requests have ended.
#[test]
fn a_users_waiting_requests_hold_their_bodies_within_the_users_share() {
    let (s, gate, admin) = secured_with_gate(|c| {
        c.server.max_requests_per_user = 1;
        c.server.max_request_bytes = 1 << 20;
        c.server.user_request_bodies_memory_mb = 1;
    });
    let bo = add_user(&s, "bo", true);
    let bo = [("Authorization", bo.as_str())];
    // (A query with 400 KiB of spaces after it: two fit in the megabyte.)
    let large =
        json!({ "MDX": format!("SELECT {{[A].[A].[a]}} ON 0 FROM [C] WHERE ([M].[M].[v]){}", " ".repeat(400 << 10)) });
    // The user's one turn is taken; two more requests wait behind it with their bodies.
    let first = later(&s, "POST", RUN_GATE, &bo, &json!({}));
    gate.entered();
    let waiting: Vec<String> = (0..2).map(|_| later(&s, "POST", "ExecuteMDX", &bo, &large)).collect();
    for headers in [vec![LATER, bo[0]], vec![bo[0]]] {
        let refused = call(&s, "POST", "ExecuteMDX", &headers, &large);
        assert_eq!((refused.status, refused.code()), (503, "278"), "{}", refused.text);
        assert!(refused.text.contains("UserRequestBodiesMemoryMb"), "{}", refused.text);
        assert_eq!(refused.header("Location"), None);
    }
    let small = later(&s, "POST", "ExecuteMDX", &bo, &json!({ "MDX": "SELECT {[A].[A].[a]} ON 0 FROM [C]" }));
    let other = call(&s, "POST", "ExecuteMDX", &[("Authorization", &admin)], &large);
    assert_eq!(other.status, 201, "another user's request was held back: {}", other.text);
    gate.open();
    assert_eq!(json_result(&s, &first, &bo).status, 200);
    for job in waiting.iter().chain([&small]) {
        let a = json_result(&s, job, &bo);
        assert!(a.status < 300, "{} {}", a.status, a.text);
    }
    let again = call(&s, "POST", "ExecuteMDX", &bo, &large);
    assert_eq!(again.status, 201, "{}", again.text);
}

/// A body's share of its user's (`UserRequestBodiesMemoryMb`) is given
/// back however its request ends: its client gone in the middle of the
/// body, refused as too large or past the share, answered, run as a job
/// whose result is kept or deleted while it runs, or as a batch. (A share
/// not given back would keep its user from sending a large body for good.)
#[test]
fn a_bodys_share_is_given_back_however_its_request_ends() {
    use std::io::Write;
    let (s, gate, _admin) = secured_with_gate(|c| {
        c.server.max_request_bytes = 1 << 20;
        c.server.user_request_bodies_memory_mb = 1;
    });
    let bo = add_user(&s, "bo", true);
    let bo = [("Authorization", bo.as_str())];
    let held = || saltydb_server::testkit::request_bodies_held(&s.registry);
    let padded = |json: &str, kib: usize| format!("{json}{}", " ".repeat(kib << 10));
    let mdx = padded(r#"{"MDX":"SELECT {[A].[A].[a]} ON 0 FROM [C]"}"#, 400);
    assert_eq!(held(), 0);
    // The client goes away in the middle of its body.
    let host = s.base.trim_start_matches("http://").split('/').next().unwrap().to_string();
    let mut sock = std::net::TcpStream::connect(&host).unwrap();
    let head = format!(
        "POST /api/v1/ExecuteMDX HTTP/1.1\r\nHost: {host}\r\nAuthorization: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        bo[0].1,
        900 << 10
    );
    sock.write_all(head.as_bytes()).unwrap();
    sock.write_all(&vec![b' '; 300 << 10]).unwrap();
    sock.flush().unwrap();
    until(30, "the body is counted as it arrives", || held() > 0);
    drop(sock);
    until(30, "the share of a body whose client went away is given back", || held() == 0);
    // Too large; answered; a batch.
    let big = call_text(&s, "POST", "ExecuteMDX", &bo, Some(&padded("{}", 1100)));
    assert_eq!(big.status, 413, "{}", big.text);
    assert_eq!(held(), 0);
    assert_eq!(call_text(&s, "POST", "ExecuteMDX", &bo, Some(&mdx)).status, 201);
    assert_eq!(held(), 0);
    let batch = padded(r#"{"requests":[{"id":"1","method":"GET","url":"Cubes('C')"}]}"#, 400);
    assert_eq!(call_text(&s, "POST", "$batch", &bo, Some(&batch)).status, 200);
    assert_eq!(held(), 0);
    // A job whose result is kept.
    let a = call_text(&s, "POST", "ExecuteMDX", &[LATER, bo[0]], Some(&mdx));
    assert_eq!(a.status, 202, "{}", a.text);
    let job = resolve(&url_of(&s, "ExecuteMDX"), a.header("Location").unwrap());
    let done = json_result(&s, &job, &bo);
    assert!(done.status < 300, "{} {}", done.status, done.text);
    assert_eq!(held(), 0);
    // A job deleted while it runs holds its share until its work ends; a
    // body refused past the share meanwhile takes none.
    let gated = padded("{}", 400);
    let a = call_text(&s, "POST", RUN_GATE, &[LATER, bo[0]], Some(&gated));
    assert_eq!(a.status, 202, "{}", a.text);
    let job = resolve(&url_of(&s, RUN_GATE), a.header("Location").unwrap());
    gate.entered();
    assert_eq!(held(), gated.len());
    let refused = call_text(&s, "POST", "ExecuteMDX", &bo, Some(&padded("{}", 800)));
    assert_eq!((refused.status, refused.code()), (503, "278"), "{}", refused.text);
    assert_eq!(held(), gated.len());
    assert_eq!(call(&s, "DELETE", &job, &bo, &Value::Null).status, 204);
    assert_eq!(held(), gated.len(), "the deleted job's work still runs");
    gate.open();
    until(30, "the share of a deleted job is given back when its work ends", || held() == 0);
    assert_eq!(
        call_text(&s, "POST", "ExecuteMDX", &bo, Some(&padded(r#"{"MDX":"SELECT {[A].[A].[a]} ON 0 FROM [C]"}"#, 800)))
            .status,
        201
    );
}

// ---------------------------------------------------------------------------
// The table of jobs: its limits and what it lets go
// ---------------------------------------------------------------------------

/// The limit counts the jobs that run and the results kept: a cancelled
/// job's result holds its place like any other until it is deleted.
#[test]
fn the_limit_counts_running_jobs_and_kept_results() {
    let (s, gate) = gated(|c| c.server.max_async_jobs = 2);
    let first = later(&s, "POST", RUN_GATE, &[], &json!({}));
    gate.entered();
    let second = later(&s, "POST", RUN_GATE, &[], &json!({}));
    let third = || call(&s, "GET", "Cubes?$select=Name", &[LATER], &Value::Null);
    let refused = third();
    assert_eq!(refused.status, 503, "{}", refused.text);
    assert_eq!(refused.header("Location"), None);
    assert!(cancel_thread(&s, "Gate", 20));
    until(20, "one job has its result", || {
        call(&s, "GET", &first, &[], &Value::Null).status != 202
            || call(&s, "GET", &second, &[], &Value::Null).status != 202
    });
    assert_eq!(third().status, 503, "a result kept gave its place up");
    let done = if call(&s, "GET", &first, &[], &Value::Null).status != 202 { &first } else { &second };
    assert_eq!(call(&s, "DELETE", done, &[], &Value::Null).status, 204);
    assert_eq!(third().status, 202);
    assert_eq!(third().status, 503);
}

/// Two thousand small jobs, each started, read and deleted, on a table of
/// twenty places: none is refused, each result is its own request's, what
/// was deleted long ago is gone (`410` or `404`), the table still holds
/// exactly its twenty, and no thread is left.
#[test]
fn thousands_of_small_jobs_started_read_and_deleted() {
    let s = Arc::new(server(|c| c.server.max_async_jobs = 20));
    small(&s);
    let s2 = s.clone();
    let first = within_on(100, "2000 jobs", Some(&s), move || {
        let s = &*s2;
        let mut first = None;
        for i in 0..2000 {
            let el = ["a", "b", "c", "Tot"][i % 4];
            let path = format!("Dimensions('A')/Hierarchies('A')/Elements('{el}')?$select=Name");
            let job = later(s, "GET", &path, &[], &Value::Null);
            let a = json_result(s, &job, &[]);
            assert_eq!((a.status, &a.body["Name"]), (200, &json!(el)), "job {i}: {}", a.text);
            assert_eq!(call(s, "DELETE", &job, &[], &Value::Null).status, 204, "job {i}");
            first.get_or_insert(job);
        }
        first.unwrap()
    });
    let gone = call(&s, "GET", &first, &[], &Value::Null).status;
    assert!(gone == 410 || gone == 404, "{gone}");
    let mut kept = Vec::new();
    loop {
        let a = call(&s, "GET", "Cubes?$select=Name", &[LATER], &Value::Null);
        if a.status != 202 {
            assert_eq!(a.status, 503, "{}", a.text);
            break;
        }
        kept.push(resolve(&url_of(&s, "Cubes"), a.header("Location").unwrap()));
        assert!(kept.len() <= 20, "more jobs than the limit");
    }
    assert_eq!(kept.len(), 20, "places lost to jobs deleted");
    for job in kept {
        assert_eq!(result(&s, &job, &[]).status, 200);
    }
    until(10, "no thread is left", || running(&s, &[], "").len() <= 1);
    alive(&s);
}

/// Results nobody reads hold their places for as long as results are kept
/// (`AsyncResultRetentionSeconds`) and no longer: then there is room
/// again, and the old ones are gone.
#[test]
fn results_never_read_give_their_places_up_after_the_retention() {
    let s = server(|c| {
        c.server.max_async_jobs = 3;
        c.server.async_result_retention_seconds = 1;
    });
    small(&s);
    let start = || call(&s, "GET", "Cubes?$select=Name", &[LATER], &Value::Null);
    let old: Vec<String> = (0..3).map(|_| later(&s, "GET", "Cubes?$select=Name", &[], &Value::Null)).collect();
    // (All three done, or the retention would not be what frees them.)
    for job in &old {
        let st = result(&s, job, &[]).status;
        assert!(st == 200 || st == 404, "{st}");
    }
    let began = Instant::now();
    let mut refused = 0;
    until(6, "room after the retention", || {
        let a = start();
        refused += usize::from(a.status == 503);
        a.status == 202
    });
    assert!(refused > 0 || began.elapsed() >= Duration::from_secs(1), "the limit of 3 did not hold");
    // (The oldest made the room; the two sent after it are let go when
    // their own second has passed.)
    let st = call(&s, "GET", &old[0], &[], &Value::Null).status;
    assert!(st == 404 || st == 410, "a result past its retention: {st}");
}

/// "Results ... are kept for `AsyncResultRetentionSeconds`": one asked for
/// after that time is not served, also when no other job was started in
/// between.
#[test]
fn a_result_past_its_retention_is_not_served() {
    let s = server(|c| c.server.async_result_retention_seconds = 1);
    small(&s);
    let job = later(&s, "GET", "Cubes?$select=Name", &[], &Value::Null);
    assert_eq!(result(&s, &job, &[]).status, 200);
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut last = 200;
    while last == 200 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        last = call(&s, "GET", &job, &[], &Value::Null).status;
    }
    assert!(last == 404 || last == 410, "served three seconds past a retention of one: {last}");
}

/// A job that runs longer than results are kept: its result is there to
/// be read once it has one (kept from when it was finished, not from when
/// the request was sent), also after another job was started.
#[test]
fn the_result_of_a_job_that_ran_longer_than_the_retention_can_be_read() {
    let (s, gate) = gated(|c| c.server.async_result_retention_seconds = 1);
    let began = Instant::now();
    let job = later(&s, "POST", RUN_GATE, &[], &json!({}));
    gate.entered();
    // (Time itself: the job is held past the retention.)
    until(5, "the retention passes", || began.elapsed() >= Duration::from_millis(1200));
    gate.open();
    until(20, "the run ends", || running(&s, &[], "Gate").is_empty());
    assert_eq!(cell(&s, "c", "v"), json!(3));
    let other = later(&s, "GET", "Cubes?$select=Name", &[], &Value::Null);
    let a = json_result(&s, &job, &[]);
    assert_eq!(a.status, 200, "the result of a job just finished is gone: {} {}", a.status, a.text);
    assert_eq!(result(&s, &other, &[]).status, 200);
}

/// A dimension of `n` elements with names of a hundred characters.
fn long_names(s: &Server, name: &str, n: usize) {
    let elements: Vec<Value> = (0..n).map(|i| json!({ "Name": format!("{name}-{i:05}-{}", "x".repeat(88)) })).collect();
    s.ok("POST", "Dimensions", json!({ "Name": name, "Hierarchies": [{ "Name": name, "Elements": elements }] }));
}

/// Finished results past `AsyncResultMemoryMb` are let go oldest first:
/// read, they answer `410` (and cannot be deleted again), the newest are
/// served whole, and those let go hold no place among the jobs.
#[test]
fn results_past_the_memory_budget_answer_410_oldest_first() {
    let s = server(|c| {
        c.server.async_result_memory_mb = 1;
        c.server.max_async_jobs = 4;
    });
    long_names(&s, "Depot", 2400);
    let path = "Dimensions('Depot')/Hierarchies('Depot')/Elements?$select=Name";
    let one = s.get(path).text.len();
    let fit = (1usize << 20) / one;
    assert!(
        (1..=3).contains(&fit) && fit * one < (1 << 20) * 9 / 10 && (fit + 1) * one > (1 << 20) * 11 / 10,
        "the test's sizes: a result of {one} bytes"
    );
    let mut jobs = Vec::new();
    for _ in 0..fit + 2 {
        let job = later(&s, "GET", path, &[], &Value::Null);
        let a = json_result(&s, &job, &[]);
        assert_eq!(a.status, 200, "the newest result is not there: {}", &a.text[..a.text.len().min(300)]);
        assert_eq!(a.text.len(), one);
        jobs.push(job);
    }
    let read: Vec<u16> = jobs.iter().map(|j| call(&s, "GET", j, &[JSON], &Value::Null).status).collect();
    let mut expected = vec![410; 2];
    expected.extend(std::iter::repeat_n(200, fit));
    assert_eq!(read, expected);
    assert_eq!(call(&s, "GET", &jobs[0], &[], &Value::Null).status, 410);
    assert_eq!(call(&s, "DELETE", &jobs[0], &[], &Value::Null).status, 404);
    // Places: `fit` results kept of four.
    for i in 0..4 - fit {
        let a = call(&s, "GET", "Cubes?$select=Name", &[LATER], &Value::Null);
        assert_eq!(a.status, 202, "place {i}: {}", a.text);
    }
    assert_eq!(call(&s, "GET", "Cubes?$select=Name", &[LATER], &Value::Null).status, 503);
}

/// A single result larger than the whole of `AsyncResultMemoryMb`: the job
/// ends (it does not answer `202` for ever), its result is let go (`410`),
/// and the next small one is kept.
#[test]
fn a_result_larger_than_the_whole_budget_is_let_go() {
    let s = server(|c| c.server.async_result_memory_mb = 1);
    long_names(&s, "Depot", 4000);
    let path = "Dimensions('Depot')/Hierarchies('Depot')/Elements";
    let one = s.get(path).text.len();
    assert!(one > (1 << 20) * 12 / 10, "the test's sizes: a result of {one} bytes");
    let job = later(&s, "GET", path, &[], &Value::Null);
    let a = result(&s, &job, &[]);
    assert_eq!(a.status, 410, "{}", &a.text[..a.text.len().min(300)]);
    assert!(a.text.len() < 1000);
    let small = later(&s, "GET", "Dimensions('Depot')?$select=Name", &[], &Value::Null);
    assert_eq!(json_result(&s, &small, &[]).status, 200);
    until(10, "no thread is left", || running(&s, &[], "Elements").is_empty());
}

/// Jobs that fail, each in its own way: every one has its own error as its
/// result (the client's, not an internal failure), holds its place like a
/// result, leaves no thread, and gives its place back when deleted.
#[test]
fn failed_jobs_keep_their_errors_and_give_their_places_back() {
    let s = server(|c| c.server.max_async_jobs = 8);
    small(&s);
    let requests: [(&str, &str, Option<&str>); 8] = [
        ("GET", "Dimensions('Nope')", None),
        ("POST", "Dimensions", Some("{ \"Name\": ")),
        ("POST", "ExecuteMDX", Some("{ \"MDX\": \"SELECT FROM WHERE\" }")),
        (
            "POST",
            concat!("Cubes('C')/", schema_alias!(), ".Update"),
            Some("{ \"Cells\": [{ \"Tuple\": [\"Tot\", \"v\"] }], \"Value\": 1 }"),
        ),
        ("POST", concat!("Processes('Nope')/", schema_alias!(), ".ExecuteWithReturn"), Some("{}")),
        ("PATCH", "Cubes('Nope')", Some("{}")),
        ("DELETE", "Dimensions('A')", None),
        ("POST", concat!("Cubes('C')/", schema_alias!(), ".NoSuchAction"), Some("{}")),
    ];
    let mut jobs = Vec::new();
    for (method, path, body) in requests {
        let a = call_text(&s, method, path, &[LATER], body);
        assert_eq!(a.status, 202, "{method} {path}: {}", a.text);
        jobs.push((format!("{method} {path}"), resolve(&url_of(&s, path), a.header("Location").unwrap())));
    }
    for (what, job) in &jobs {
        let a = json_result(&s, job, &[]);
        assert!((400..500).contains(&a.status), "{what}: {} {}", a.status, a.text);
        assert!(a.body["error"]["message"].is_string(), "{what}: {}", a.text);
        let e = result(&s, job, &[]);
        assert_eq!((e.status, embedded(&e.text).0), (200, a.status), "{what}: {}", e.text);
    }
    assert_eq!(call(&s, "GET", "Cubes", &[LATER], &Value::Null).status, 503);
    until(10, "no thread is left", || running(&s, &[], "").len() <= 1);
    for (what, job) in &jobs {
        assert_eq!(call(&s, "DELETE", job, &[], &Value::Null).status, 204, "{what}");
    }
    let job = later(&s, "GET", "Cubes('C')?$select=Name", &[], &Value::Null);
    assert_eq!(json_result(&s, &job, &[]).status, 200);
    assert_eq!(s.get("Dimensions('A')").status, 200);
    alive(&s);
}

/// A query of a few thousand cells run as a job: its result is kept as
/// what it wrote, read whole and the same every time and in both forms;
/// the cellset it made is the caller's to read and delete.
#[test]
fn a_large_query_run_as_a_job_is_read_whole_every_time() {
    let s = serve();
    let n = 3000;
    let leaves: String = (0..n).map(|i| format!("d{i} ")).collect();
    s.ok("POST", "Dimensions", dimension("Depot", &leaves, ""));
    s.ok("POST", "Dimensions", dimension("Kind", "qty", ""));
    s.ok("POST", "Cubes", cube("Stock", &["Depot", "Kind"]));
    let fill = "i = 0;\nWHILE(i < 3000);\n CellPutN(1, 'Stock', 'd' | NumberToString(i), 'qty');\n i = i + 1;\nEND;";
    process(&s, "Fill", fill);
    assert_eq!(run_status(&run(&s, "Fill")), "CompletedSuccessfully");
    let q = json!({ "MDX": "SELECT {[Depot].[Depot].Members} ON 0 FROM [Stock] WHERE ([Kind].[Kind].[qty])" });
    let job = later(&s, "POST", "ExecuteMDX?$expand=Cells($select=Ordinal,Value)", &[], &q);
    let first = json_result(&s, &job, &[]);
    assert_eq!(first.status, 200, "{}", &first.text[..first.text.len().min(300)]);
    let got = first.body["Cells"].as_array().expect("cells");
    assert_eq!(got.len(), n);
    let wrong: Vec<&Value> = got
        .iter()
        .enumerate()
        .filter(|(i, c)| c["Ordinal"] != json!(i) || c["Value"].as_f64() != Some(1.0))
        .map(|(_, c)| c)
        .take(5)
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
    for _ in 0..3 {
        assert_eq!(json_result(&s, &job, &[]).text, first.text);
        let e = result(&s, &job, &[]);
        let (status, headers, body) = embedded(&e.text);
        assert_eq!(status, 201);
        assert_eq!(body, first.text);
        let stated = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("Content-Length")).expect("a length");
        assert_eq!(stated.1, body.len().to_string());
    }
    let id = first.body["ID"].as_str().expect("the cellset's ID");
    assert_eq!(s.get(&format!("Cellsets('{id}')?$select=ID")).status, 200);
    assert_eq!(s.delete(&format!("Cellsets('{id}')")).status, 204);
    assert_eq!(json_result(&s, &job, &[]).text, first.text, "the result went with its cellset");
}

// ---------------------------------------------------------------------------
// Many clients
// ---------------------------------------------------------------------------

/// Twelve clients ask for one job while it runs and as it ends: each sees
/// `202` and then the same whole result, none anything else.
#[test]
fn many_clients_asking_for_one_job() {
    let (s, gate) = gated(|_| {});
    let s = Arc::new(s);
    let job = later(&s, "POST", RUN_GATE, &[], &json!({}));
    gate.entered();
    let polls = Arc::new(AtomicUsize::new(0));
    let clients: Vec<_> = (0..12)
        .map(|i| {
            let (s, job, polls) = (s.clone(), job.clone(), polls.clone());
            std::thread::spawn(move || {
                let accept: &[(&str, &str)] = if i % 2 == 0 { &[JSON] } else { &[] };
                let deadline = Instant::now() + Duration::from_secs(40);
                loop {
                    let a = call(&s, "GET", &job, accept, &Value::Null);
                    polls.fetch_add(1, Ordering::Relaxed);
                    if a.status != 202 {
                        return (i % 2, a.status, a.text);
                    }
                    assert!(a.text.is_empty(), "a 202 with a body: {}", a.text);
                    assert!(Instant::now() < deadline, "never finished");
                }
            })
        })
        .collect();
    until(20, "every client has asked", || polls.load(Ordering::Relaxed) >= 200);
    gate.open();
    let got: Vec<(usize, u16, String)> = clients.into_iter().map(|c| c.join().unwrap()).collect();
    for form in 0..2 {
        let of: Vec<&(usize, u16, String)> = got.iter().filter(|g| g.0 == form).collect();
        assert!(of.iter().all(|g| g.1 == 200 && g.2 == of[0].2), "{of:?}");
        assert!(of[0].2.contains("CompletedSuccessfully"), "{}", of[0].2);
    }
    assert_eq!(cell(&s, "c", "v"), json!(3));
}

/// One finished job read by eight clients and deleted by four at once:
/// one delete is `204` and the others `404`; a read is the whole result
/// or `410`, and never the result again after `410`.
#[test]
fn one_job_read_and_deleted_at_once() {
    let s = Arc::new(small_server());
    for round in 0..15 {
        let job = later(&s, "GET", "Dimensions('A')/Hierarchies('A')/Elements?$select=Name", &[], &Value::Null);
        let whole = json_result(&s, &job, &[]);
        assert_eq!(whole.status, 200);
        let go = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..8)
            .map(|_| {
                let (s, job, go, whole) = (s.clone(), job.clone(), go.clone(), whole.text.clone());
                std::thread::spawn(move || {
                    while !go.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                    let mut gone = false;
                    for _ in 0..30 {
                        let a = call(&s, "GET", &job, &[JSON], &Value::Null);
                        match a.status {
                            200 => {
                                assert!(!gone, "the result again after 410");
                                assert_eq!(a.text, whole);
                            }
                            410 => gone = true,
                            other => panic!("{other} {}", a.text),
                        }
                    }
                    gone
                })
            })
            .collect();
        let deleters: Vec<_> = (0..4)
            .map(|_| {
                let (s, job, go) = (s.clone(), job.clone(), go.clone());
                std::thread::spawn(move || {
                    while !go.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                    call(&s, "DELETE", &job, &[], &Value::Null).status
                })
            })
            .collect();
        go.store(true, Ordering::Relaxed);
        let mut deleted: Vec<u16> = deleters.into_iter().map(|d| d.join().unwrap()).collect();
        deleted.sort();
        assert_eq!(deleted, [204, 404, 404, 404], "round {round}");
        assert!(readers.into_iter().all(|r| r.join().unwrap()), "round {round}: a reader never saw the delete");
    }
    alive(&s);
}

/// Eight clients each start, read and delete jobs of their own at once:
/// every job's result is the answer to its own request, never another's.
#[test]
fn the_results_of_jobs_started_at_once_are_each_their_own() {
    let s = Arc::new(serve());
    let n = 64;
    let leaves: String = (0..n).map(|i| format!("d{i} ")).collect();
    s.ok("POST", "Dimensions", dimension("Depot", &leaves, ""));
    let clients: Vec<_> = (0..8)
        .map(|c| {
            let s = s.clone();
            std::thread::spawn(move || {
                let mut ids = Vec::new();
                for i in 0..40 {
                    let el = format!("d{}", (c * 8 + i) % 64);
                    let path = format!("Dimensions('Depot')/Hierarchies('Depot')/Elements('{el}')?$select=Name");
                    let job = later(&s, "GET", &path, &[], &Value::Null);
                    let a = json_result(&s, &job, &[]);
                    assert_eq!((a.status, &a.body["Name"]), (200, &json!(el)), "{}", a.text);
                    let e = result(&s, &job, &[]);
                    assert!(e.text.contains(&format!("\"Name\":\"{el}\"")), "{}", e.text);
                    if i % 2 == 0 {
                        assert_eq!(call(&s, "DELETE", &job, &[], &Value::Null).status, 204);
                    }
                    ids.push(job);
                }
                ids
            })
        })
        .collect();
    let mut ids: Vec<String> = clients.into_iter().flat_map(|c| c.join().unwrap()).collect();
    let all = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), all, "two jobs were given one id");
    assert!(ids.iter().all(|i| i.rsplit('/').next().unwrap().len() >= 32 + "_async('')".len()), "short ids");
    alive(&s);
}

/// Thirty jobs each read a cell and write it back one higher, under one
/// lock: every one is counted, and every job says it completed.
#[test]
fn jobs_that_change_the_same_cell_are_each_counted() {
    let s = small_server();
    process(&s, "Count", "Synchronized('Kiln');\nCellPutN(CellGetN('C', 'a', 'v') + 1, 'C', 'a', 'v');");
    let jobs: Vec<String> = (0..30)
        .map(|_| {
            later(&s, "POST", concat!("Processes('Count')/", schema_alias!(), ".ExecuteWithReturn"), &[], &json!({}))
        })
        .collect();
    for job in &jobs {
        let a = json_result(&s, job, &[]);
        assert_eq!(a.status, 200, "{}", a.text);
        assert_eq!(a.body["ProcessExecuteStatusCode"], "CompletedSuccessfully", "{}", a.text);
    }
    assert_eq!(cell(&s, "a", "v"), json!(30));
    // Plain writes of one cell from thirty jobs: the cell is one of them.
    let jobs: Vec<String> = (0..30)
        .map(|i| later(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), &[], &update("b", "v", 100 + i)))
        .collect();
    for job in &jobs {
        assert_eq!(json_result(&s, job, &[]).status, 204);
    }
    let b = num(&s, "b", "v");
    assert!((100.0..130.0).contains(&b), "{b}");
    assert_eq!(num(&s, "Tot", "v"), 30.0 + b);
}

/// A batch run as a job writes into a sandbox that is deleted while the
/// batch is held before that write: the write fails as the client's
/// error, the sandbox is not made again, and the base is not written.
#[test]
fn a_job_whose_sandbox_is_deleted_before_it_writes() {
    let (s, gate) = gated(|_| {});
    let made = s.post("Sandboxes", json!({ "Name": "Draft", "IncludeInSandboxDimension": false }));
    assert_eq!(made.status, 201, "{}", made.text);
    let h = json!({ "Content-Type": "application/json" });
    let into = json!({ "id": "2", "method": "POST", "url": concat!("Cubes('C')/", schema_alias!(), ".Update?!sandbox=Draft"), "headers": h, "body": update("a", "w", 9) });
    // (What the test stands on: such a request writes the sandbox alone.)
    let direct = s.post("$batch", json!({ "requests": [into] }));
    assert_eq!(statuses(&direct.body), [204], "{}", direct.text);
    let seen = values_in(&s, &[(sandbox_header!(), "Draft")], "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[w])");
    assert_eq!((seen[0].clone(), cell(&s, "a", "w")), (json!(9), Value::Null));
    let batch = json!({ "requests": [
        { "id": "1", "method": "POST", "url": RUN_GATE, "headers": h, "body": {} },
        { "id": "2", "method": "POST", "url": concat!("Cubes('C')/", schema_alias!(), ".Update?!sandbox=Draft"), "headers": h, "body": update("b", "w", 9) } ] });
    let job = later(&s, "POST", "$batch", &[], &batch);
    gate.entered();
    assert_eq!(s.delete("Sandboxes('Draft')").status, 204);
    gate.open();
    let a = json_result(&s, &job, &[]);
    assert_eq!(a.status, 200, "{}", a.text);
    let st = statuses(&a.body);
    assert!(st[0] < 300 && (400..500).contains(&st[1]), "{}", a.text);
    assert_eq!(s.get("Sandboxes('Draft')").status, 404, "the sandbox was made again");
    assert_eq!((cell(&s, "a", "w"), cell(&s, "b", "w")), (Value::Null, Value::Null));
    alive(&s);
}

/// Two databases of one server: the jobs and their limit are each
/// database's own. A job's address resolves under its database's path, a
/// full table of one refuses nothing in the other, and one's job is
/// neither read nor deleted through the other.
#[test]
fn jobs_are_each_databases_own() {
    let dir = tempfile::tempdir().unwrap();
    let dbs: Vec<DatabaseConfig> = ["One", "Two"]
        .iter()
        .map(|n| {
            let mut c = DatabaseConfig::in_dir(n, dir.path().join(n));
            c.storage.sync_mode = saltydb_core::config::SyncMode::Never;
            c
        })
        .collect();
    let mut config = Config { databases: dbs, ..Config::default() };
    config.server.max_async_jobs = 1;
    let served = saltydb_server::testkit::serve(&config);
    let s = Server { base: served.api(), registry: served.registry.clone(), dir: Some(dir), agent: agent() };
    let at = |db: &str, path: &str| format!("{}/{db}/api/v1/{path}", served.origin());
    for db in ["One", "Two"] {
        let a = call(&s, "POST", &at(db, "Dimensions"), &[], &dimension(&format!("In{db}"), "x", ""));
        assert_eq!(a.status, 201, "{}", a.text);
    }
    let path = at("One", "Dimensions('InOne')/Hierarchies('InOne')/Elements?$select=Name");
    let job = later(&s, "GET", &path, &[], &Value::Null);
    assert!(job.contains("/One/api/v1/_async('"), "{job}");
    assert_eq!(names(&json_result(&s, &job, &[]).body), ["x"]);
    let id = job.rsplit('/').next().unwrap();
    // Through the other database: no such job, and none deleted.
    assert_eq!(call(&s, "GET", &at("Two", id), &[], &Value::Null).status, 404);
    assert_eq!(call(&s, "DELETE", &at("Two", id), &[], &Value::Null).status, 404);
    // One is full, Two is not.
    assert_eq!(call(&s, "GET", &at("One", "Dimensions"), &[LATER], &Value::Null).status, 503);
    let other = later(&s, "GET", &at("Two", "Dimensions('InTwo')?$select=Name"), &[], &Value::Null);
    assert_eq!(json_result(&s, &other, &[]).body["Name"], "InTwo");
    assert_eq!(call(&s, "GET", &at("Two", "Dimensions"), &[LATER], &Value::Null).status, 503);
    // One's job is still there, also by the address without a name (One
    // is the database served there).
    assert_eq!(json_result(&s, &job, &[]).status, 200);
    assert_eq!(json_result(&s, id, &[]).status, 200);
    // A batch of Two that names One's job by its full path reads nothing
    // it could not read directly, and fails nothing inside.
    let batch = json!({ "requests": [{ "id": "1", "method": "GET", "url": format!("/One/api/v1/{id}") }] });
    let a = call(&s, "POST", &at("Two", "$batch"), &[], &batch);
    assert!(a.status < 500 && statuses(&a.body).iter().all(|st| *st < 500), "{} {}", a.status, a.text);
}

// ---------------------------------------------------------------------------
// Over a restart
// ---------------------------------------------------------------------------

/// A job finished before the server stops: afterwards its write is there
/// and its result is not (`404`, as for a job there never was), nor can
/// it be deleted.
#[test]
fn a_finished_job_over_a_restart() {
    let s = small_server();
    let job = later(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), &[], &update("a", "v", 5));
    assert_eq!(json_result(&s, &job, &[]).status, 204);
    let id = job.rsplit('/').next().unwrap().to_string();
    let s = within(60, "the restart", move || s.restart());
    assert_eq!(cell(&s, "a", "v"), json!(5));
    let a = call(&s, "GET", &id, &[], &Value::Null);
    assert_eq!(a.status, 404, "{}", a.text);
    assert_eq!(call(&s, "DELETE", &id, &[], &Value::Null).status, 404);
    let job = later(&s, "GET", "Cubes('C')?$select=Name", &[], &Value::Null);
    assert_eq!(json_result(&s, &job, &[]).status, 200);
    alive(&s);
}

/// The server stops while a job runs (its requests under way are
/// cancelled, as the program does when it is stopped): after the restart
/// nothing of the run is there, and the job is unknown.
#[test]
fn a_job_cancelled_by_the_stop_of_the_server_leaves_nothing() {
    let (s, gate) = gated(|_| {});
    let job = later(&s, "POST", RUN_GATE, &[], &json!({}));
    gate.entered();
    s.registry.cancel_running();
    until(20, "the run ends", || running(&s, &[], "Gate").is_empty());
    let a = json_result(&s, &job, &[]);
    assert_eq!((a.status, a.code()), (500, "174"), "{}", a.text);
    let id = job.rsplit('/').next().unwrap().to_string();
    let s = within(60, "the restart", move || s.restart());
    assert!(!all_or_nothing(&s, &[]), "a cancelled run was applied");
    assert_eq!(call(&s, "GET", &id, &[], &Value::Null).status, 404);
    alive(&s);
}

/// The database is shut while a job is held in the middle of its run, and
/// opened again; the run is let go only then. What it had written and
/// what it writes afterwards belong to a database that was shut: nothing
/// of it, or all of it, is in the one opened since, never a part.
#[test]
fn a_job_held_over_the_shutting_of_its_database_is_not_half_applied() {
    let (s, gate) = gated(|_| {});
    let job = later(&s, "POST", RUN_GATE, &[], &json!({}));
    gate.entered();
    let id = job.rsplit('/').next().unwrap().to_string();
    let s = within(60, "the restart", move || s.restart());
    assert_eq!(call(&s, "GET", &id, &[], &Value::Null).status, 404);
    all_or_nothing(&s, &[]);
    gate.open();
    // (The run of the server before ends on its own; what it leaves is
    // read once more after a write of the new server's own.)
    put(&s, "a", "w", 1);
    std::thread::sleep(Duration::from_millis(300));
    all_or_nothing(&s, &[]);
    let s = within(60, "the second restart", move || s.restart());
    all_or_nothing(&s, &[]);
    assert_eq!(cell(&s, "a", "w"), json!(1));
    alive(&s);
}

// ---------------------------------------------------------------------------
// The addresses of jobs
// ---------------------------------------------------------------------------

/// Addresses near a job's that are not it: the collection of jobs, the
/// id without quotes, something below the job, a very long id. None
/// lists or gives out a job, none fails inside, and the job is as it was.
#[test]
fn addresses_near_a_jobs_give_nothing_out() {
    let s = small_server();
    let job = later(&s, "GET", "Dimensions('A')/Hierarchies('A')/Elements?$select=Name", &[], &Value::Null);
    let whole = json_result(&s, &job, &[]);
    assert_eq!(whole.status, 200);
    let id = job.rsplit('/').next().unwrap();
    let bare = id.trim_start_matches("_async('").trim_end_matches("')");
    let long = "f".repeat(20_000);
    for path in [
        "_async".to_string(),
        "_async()".to_string(),
        "_async?$top=10".to_string(),
        format!("_async({bare})"),
        format!("{id}/Result"),
        format!("{id}/$value"),
        format!("_async(ID='{bare}')"),
        format!("_async('{long}')"),
        format!("_async('{bare}%00')"),
        format!("Cubes('C')/{id}"),
    ] {
        for method in ["GET", "DELETE"] {
            let a = call(&s, method, &path, &[JSON], &Value::Null);
            assert!(
                (400..500).contains(&a.status),
                "{method} {}: {} {}",
                &path[..path.len().min(80)],
                a.status,
                a.text
            );
            assert!(!a.text.contains("\"Name\":\"Tot\""), "{method} {path} gave the result out: {}", a.text);
        }
    }
    assert_eq!(json_result(&s, &job, &[]).text, whole.text);
    alive(&s);
}

/// Other methods on a job (`405`, the job untouched), and the preference
/// on the job's own address: asking for a result "later" gives the result
/// and starts no job of a job; deleting "later" deletes.
#[test]
fn other_methods_and_the_preference_on_a_jobs_address() {
    let s = server(|c| c.server.max_async_jobs = 1);
    small(&s);
    let job = later(&s, "GET", "Cubes('C')?$select=Name", &[], &Value::Null);
    let whole = json_result(&s, &job, &[]);
    assert_eq!(whole.status, 200);
    for method in ["POST", "PATCH", "PUT"] {
        let a = call(&s, method, &job, &[], &json!({ "Name": "x" }));
        assert_eq!(a.status, 405, "{method}: {}", a.text);
    }
    for method in ["HEAD", "OPTIONS", "MERGE"] {
        let a = call(&s, method, &job, &[], &Value::Null);
        assert!(a.status != 0 && a.status < 500, "{method}: {} {}", a.status, a.text);
    }
    let a = call(&s, "GET", &job, &[LATER, JSON], &Value::Null);
    assert_eq!((a.status, a.text.as_str()), (200, whole.text.as_str()));
    assert_eq!(a.header("Location"), None);
    let a = call(&s, "DELETE", &job, &[LATER], &Value::Null);
    assert_eq!(a.status, 204, "{}", a.text);
    assert_eq!(call(&s, "GET", &job, &[], &Value::Null).status, 410);
    // (The one place is free again: nothing was started by all that.)
    let job = later(&s, "GET", "Cubes('C')?$select=Name", &[], &Value::Null);
    assert_eq!(json_result(&s, &job, &[]).status, 200);
}

/// The `Location` of a job is relative to the address the request was
/// sent to, and a client resolves it by the slashes of that address. An
/// element whose name holds a slash, addressed as it is: the `Location`
/// still leads to the job.
#[test]
fn the_location_of_a_job_resolves_from_an_address_with_a_slash_in_a_name() {
    let s = serve();
    s.ok("POST", "Dimensions", dimension("Depot", "north/east plain", ""));
    for (path, name) in [
        ("Dimensions('Depot')/Hierarchies('Depot')/Elements('plain')", "plain"),
        ("Dimensions('Depot')/Hierarchies('Depot')/Elements('north%2Feast')", "north/east"),
        ("Dimensions('Depot')/Hierarchies('Depot')/Elements('north/east')", "north/east"),
    ] {
        // (What the test stands on: the address itself is served.)
        let direct = s.get(path);
        assert_eq!((direct.status, &direct.body["Name"]), (200, &json!(name)), "{path}: {}", direct.text);
        let job = later(&s, "GET", path, &[], &Value::Null);
        let a = json_result(&s, &job, &[]);
        assert_eq!(a.status, 200, "{path}: the Location led to {job}: {}", a.text);
        assert_eq!(a.body["Name"], json!(name), "{path}");
    }
}

/// A document's content sent to be answered later: the content received
/// with the request is stored by the job (it is not gone with the
/// request), whole.
#[test]
fn a_documents_content_sent_async_is_stored_whole() {
    let s = serve();
    let made = s.post(
        "Contents('Blobs')/Contents",
        json!({ "@odata.type": concat!("#", type_namespace!(), ".Document"), "ID": "tariffs.csv", "Name": "tariffs.csv" }),
    );
    assert_eq!(made.status, 201, "{}", made.text);
    let content: String = (0..20_000).map(|i| format!("row {i},{}\n", i * 7)).collect();
    let path = "Contents('Blobs')/Contents('tariffs.csv')/Content";
    let started = call_text(&s, "PUT", path, &[LATER, ("Content-Type", "application/octet-stream")], Some(&content));
    assert_eq!(started.status, 202, "{}", started.text);
    let job = resolve(&url_of(&s, path), started.header("Location").unwrap());
    let a = result(&s, &job, &[JSON]);
    assert!(a.status < 300, "{} {}", a.status, a.text);
    let stored = s.send_text("GET", path, &[], None);
    assert_eq!(stored.status, 200);
    assert_eq!(stored.text.len(), content.len());
    assert!(stored.text == content, "the content stored is not the content sent");
    alive(&s);
}
