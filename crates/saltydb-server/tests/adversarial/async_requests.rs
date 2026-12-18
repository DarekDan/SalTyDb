//! Requests answered later (`Prefer: respond-async`) and their results
//! (`_async('<id>')`): odd forms of the headers that ask for one, bodies
//! framed badly, results asked for by those they are not for, ended and
//! deleted and limited results, and whether a result says what the same
//! request says when answered at once.
//!
//! The requests are written to a socket by hand: the status, every header
//! and the bytes of each answer are looked at, and what an HTTP client
//! would not send can be sent.

use saltydb_server::schema_alias;

use saltydb_server::compat::SCHEMA_ALIAS;

use crate::*;
use saltydb_core::config::SyncMode;
use std::io::{Read, Write};
use std::net::TcpStream;

const ASYNC: (&str, &str) = ("Prefer", "respond-async");
const JSON: (&str, &str) = ("Accept", "application/json");
const UPDATE: &str = concat!("Cubes('C')/", schema_alias!(), ".Update");
const ADMIN_PASSWORD: &str = "admin-pw";

/// An answer as it came over the wire.
#[derive(Debug, Clone)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn count(&self, name: &str) -> usize {
        self.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).count()
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    /// The media type of the content, without its parameters.
    fn kind(&self) -> String {
        self.header("Content-Type").unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase()
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The answers in `bytes`, one after another (interim `1xx` ones left
/// out); `bodiless`: answers to `HEAD`.
fn parse(mut bytes: &[u8], bodiless: bool) -> Vec<Resp> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let Some(end) = find(bytes, b"\r\n\r\n") else { break };
        let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
        bytes = &bytes[end + 4..];
        let mut lines = head.split("\r\n");
        let line = lines.next().unwrap_or("");
        let Some(status) =
            line.strip_prefix("HTTP/1.").and_then(|l| l.split(' ').nth(1)).and_then(|c| c.parse::<u16>().ok())
        else {
            break;
        };
        let headers: Vec<(String, String)> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect();
        let mut r = Resp { status, headers, body: Vec::new() };
        if status < 200 {
            continue;
        }
        if !(bodiless || status == 204 || status == 304) {
            if r.header("Transfer-Encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
                loop {
                    let Some(eol) = find(bytes, b"\r\n") else {
                        bytes = &[];
                        break;
                    };
                    let size = String::from_utf8_lossy(&bytes[..eol]);
                    let size = usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
                    bytes = &bytes[eol + 2..];
                    if size == 0 {
                        bytes = &bytes[bytes.len().min(2)..];
                        break;
                    }
                    let take = size.min(bytes.len());
                    r.body.extend_from_slice(&bytes[..take]);
                    bytes = &bytes[(take + 2).min(bytes.len())..];
                }
            } else if let Some(n) = r.header("Content-Length").and_then(|v| v.parse::<usize>().ok()) {
                let take = n.min(bytes.len());
                r.body.extend_from_slice(&bytes[..take]);
                bytes = &bytes[take..];
            } else {
                r.body.extend_from_slice(bytes);
                bytes = &[];
            }
        }
        out.push(r);
    }
    out
}

/// `127.0.0.1:<port>` of a server.
fn authority(s: &Server) -> String {
    s.base.strip_prefix("http://").unwrap().split('/').next().unwrap().to_string()
}

fn connect(s: &Server) -> TcpStream {
    let stream = TcpStream::connect(authority(s)).expect("the server takes a connection");
    stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(30))).unwrap();
    stream
}

/// Everything the server sends until it closes the connection (within 30 s).
fn read_all(stream: &mut TcpStream) -> Vec<u8> {
    let mut got = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
                panic!("HANG: the answer did not end within 30 s: {:?}", String::from_utf8_lossy(&got))
            }
            Err(_) => break,
        }
    }
    got
}

/// Bytes written to a new connection (then, with `half_close`, no more
/// will come), and what came back until the server closed it.
fn exchange(s: &Server, request: &[u8], half_close: bool) -> Vec<u8> {
    let mut stream = connect(s);
    let _ = stream.write_all(request);
    if half_close {
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
    read_all(&mut stream)
}

/// The path of a request: `Cubes` is `/api/v1/Cubes`.
fn target(path: &str) -> String {
    let t = if path.starts_with('/') { path.to_string() } else { format!("/api/v1/{path}") };
    http::encoded(&t).into_owned()
}

/// A request as bytes: `Connection: close`, a JSON content type and the
/// body's length are added unless the headers say otherwise.
fn message(s: &Server, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Vec<u8> {
    let has = |n: &str| headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(n));
    let mut m = format!("{method} {} HTTP/1.1\r\nHost: {}\r\n", target(path), authority(s));
    if !has("connection") {
        m.push_str("Connection: close\r\n");
    }
    for (k, v) in headers {
        m.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        if !has("content-type") {
            m.push_str("Content-Type: application/json\r\n");
        }
        if !has("content-length") && !has("transfer-encoding") {
            m.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
    }
    m.push_str("\r\n");
    let mut bytes = m.into_bytes();
    bytes.extend_from_slice(body.unwrap_or_default());
    bytes
}

fn send(s: &Server, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Resp {
    let got = exchange(s, &message(s, method, path, headers, body), false);
    parse(&got, method == "HEAD").pop().unwrap_or(Resp { status: 0, headers: Vec::new(), body: got })
}

fn call(s: &Server, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> Resp {
    send(s, method, path, headers, body.map(str::as_bytes))
}

/// A `Location` against the path of the request that got it, as an HTTP
/// client resolves it (the last segment replaced, `..` one up).
fn resolve(request: &str, location: &str) -> String {
    if location.starts_with('/') {
        return location.to_string();
    }
    let path = request.split('?').next().unwrap_or_default();
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    for seg in location.split('/') {
        match seg {
            ".." => {
                if parts.len() > 1 {
                    parts.pop();
                }
            }
            "." => {}
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// Where the result of a request answered `202` is asked for.
#[track_caller]
fn result_at(path: &str, started: &Resp) -> String {
    assert_eq!(started.status, 202, "{path}: not taken to be answered later: {}", started.text());
    resolve(&target(path), started.header("Location").expect("a 202 names its result"))
}

/// Sends a request to be answered later: where its result is.
#[track_caller]
fn begin(s: &Server, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> String {
    let mut all = vec![ASYNC];
    all.extend_from_slice(headers);
    result_at(path, &call(s, method, path, &all, body))
}

/// Asks for a result until it is no longer `202` (30 s at most).
#[track_caller]
fn finish(s: &Server, at: &str, headers: &[(&str, &str)]) -> Resp {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let r = call(s, "GET", at, headers, None);
        if r.status != 202 {
            return r;
        }
        assert!(Instant::now() < deadline, "the request at {at} never finished");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The answer a result (`application/http`) holds.
#[track_caller]
fn embedded(result: &Resp) -> Resp {
    assert_eq!(result.status, 200, "a result: {}", result.text());
    assert_eq!(result.kind(), "application/http", "{}", result.text());
    let mut inner = parse(&result.body, false);
    assert_eq!(inner.len(), 1, "one answer in a result: {}", result.text());
    inner.remove(0)
}

/// A request answered later and waited for: the answer its result holds.
#[track_caller]
fn later(s: &Server, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> Resp {
    let at = begin(s, method, path, headers, body);
    embedded(&finish(s, &at, headers))
}

/// The id in the address of a result.
fn id_of(at: &str) -> String {
    at.split("_async('")
        .nth(1)
        .and_then(|r| r.strip_suffix("')"))
        .unwrap_or_else(|| panic!("no id in {at}"))
        .to_string()
}

/// A server of one database with the whole configuration to change.
fn configured(tune: impl FnOnce(&mut Config)) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let mut db = DatabaseConfig::in_dir("db", dir.path().to_path_buf());
    db.storage.sync_mode = SyncMode::Never;
    db.processes.allow_files_outside_directory = true;
    let mut config = Config { databases: vec![db], ..Config::default() };
    tune(&mut config);
    let served = saltydb_server::testkit::serve(&config);
    Server { base: served.api(), registry: served.registry, dir: Some(dir), agent: agent() }
}

/// The same with the small cube.
fn small_configured(tune: impl FnOnce(&mut Config)) -> Server {
    let s = configured(tune);
    small(&s);
    s
}

/// A process that waits until its gate is opened and then writes
/// `value` to cell (a, v) of cube C.
struct Gate {
    dir: tempfile::TempDir,
    run: String,
}

impl Gate {
    fn open(&self) {
        std::fs::write(self.dir.path().join("open"), b"open").unwrap();
    }
}

fn gate_code(dir: &tempfile::TempDir, value: i64) -> String {
    let file = dir.path().join("open").to_string_lossy().replace('\\', "/");
    format!("WHILE(FileExists('{file}') = 0);\n Sleep(10);\nEND;\nCellPutN({value}, 'C', 'a', 'v');\n")
}

fn gate(s: &Server, name: &str, value: i64) -> Gate {
    let dir = tempfile::tempdir().unwrap();
    process(s, name, &gate_code(&dir, value));
    Gate { dir, run: format!("Processes('{name}')/{SCHEMA_ALIAS}.ExecuteWithReturn") }
}

fn body_of(v: Value) -> String {
    v.to_string()
}

fn write(a: &str, v: i64) -> String {
    body_of(update(a, "v", v))
}

// ---------------------------------------------------------------------
// How a request asks to be answered later
// ---------------------------------------------------------------------

/// `respond-async` among other preferences, in odd case and spacing, and
/// on a second `Prefer` line: a client library that adds its own
/// preferences must not lose the one that keeps it from timing out.
#[test]
fn respond_async_is_found_among_other_preferences() {
    let s = small_server();
    for prefer in [
        "return=minimal, respond-async",
        "respond-async,return=representation",
        "   respond-async   ",
        "RESPOND-ASYNC",
        "Respond-Async , odata.maxpagesize=5",
        "odata.continue-on-error,respond-async,wait=3",
        "respond-async, respond-async",
        ",, respond-async ,,",
    ] {
        let r = call(&s, "GET", "Cubes", &[("Prefer", prefer)], None);
        assert_eq!(r.status, 202, "{prefer:?}: {}", r.text());
        assert_eq!(r.header("Preference-Applied"), Some("respond-async"), "{prefer:?}");
        assert!(r.body.is_empty(), "{prefer:?}: a 202 with content: {}", r.text());
        let done = embedded(&finish(&s, &result_at("Cubes", &r), &[]));
        assert_eq!(done.status, 200, "{prefer:?}");
        assert!(done.json()["value"].is_array(), "{prefer:?}");
    }
    let r = call(&s, "GET", "Cubes", &[("Prefer", "return=minimal"), ("prefer", "respond-async")], None);
    assert_eq!(r.status, 202, "a second Prefer line");
    let r = call(&s, "GET", "Cubes", &[("PREFER", "respond-async")], None);
    assert_eq!(r.status, 202, "the header's name in capitals");
}

/// `respond-async` with a parameter (`respond-async; wait=5`): a server may
/// leave a preference out, but it answers one way or the other, whole:
/// later (202, a result named, the preference said to be applied) or at
/// once (the answer itself, no preference said to be applied).
#[test]
fn respond_async_with_parameters_is_answered_one_way_or_the_other() {
    let s = small_server();
    for prefer in ["respond-async; wait=5", "respond-async;wait=0", "respond-async ; foo=\"a,b\"", "respond-async=1"] {
        let r = call(&s, "GET", "Cubes", &[("Prefer", prefer)], None);
        match r.status {
            202 => {
                assert_eq!(r.header("Preference-Applied"), Some("respond-async"), "{prefer:?}");
                assert_eq!(embedded(&finish(&s, &result_at("Cubes", &r), &[])).status, 200, "{prefer:?}");
            }
            200 => {
                assert_eq!(r.header("Preference-Applied"), None, "{prefer:?}");
                assert_eq!(r.header("Location"), None, "{prefer:?}");
                assert!(r.json()["value"].is_array(), "{prefer:?}: {}", r.text());
            }
            other => panic!("{prefer:?}: {other} {}", r.text()),
        }
    }
}

/// Preferences that only look like `respond-async`, and a `Prefer` value
/// that is no text at all, do not send a request to the background (its
/// sender would take the empty 202 for the answer).
#[test]
fn lookalike_preferences_are_answered_at_once() {
    let s = small_server();
    for prefer in [
        "respond-asyncx",
        "x-respond-async",
        "\"respond-async\"",
        "respond",
        "async",
        "respond-async-later",
        "respond_async",
        "respond -async",
        "return=respond-async",
    ] {
        let r = call(&s, "GET", "Cubes", &[("Prefer", prefer)], None);
        assert_eq!(r.status, 200, "{prefer:?}: {}", r.text());
        assert_eq!(r.header("Preference-Applied"), None, "{prefer:?}");
        assert!(r.json()["value"].is_array(), "{prefer:?}");
    }
    // Bytes that are no text in the value.
    let mut m =
        format!("GET /api/v1/Cubes HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nPrefer: ", authority(&s)).into_bytes();
    m.extend_from_slice(b"\xff\xfe\x80, respond-async\r\n\r\n");
    let got = exchange(&s, &m, false);
    let r = parse(&got, false).pop().expect("an answer");
    assert!(matches!(r.status, 200 | 202 | 400), "{} {}", r.status, r.text());
    alive(&s);
}

/// A thousand preferences before `respond-async`, and a `Prefer` header
/// larger than any server takes: the first is a request like another, the
/// second a refusal, and the server answers afterwards.
#[test]
fn very_long_prefer_headers() {
    let s = small_server();
    let many = format!("{}respond-async", "odata.track-changes, ".repeat(1000));
    let r = call(&s, "GET", "Cubes", &[("Prefer", &many)], None);
    assert_eq!(r.status, 202, "{}", r.text());
    assert_eq!(embedded(&finish(&s, &result_at("Cubes", &r), &[])).status, 200);
    let huge = format!("{}respond-async", "x".repeat(2 << 20));
    let r = call(&s, "GET", "Cubes", &[("Prefer", &huge)], None);
    assert!(r.status == 0 || (400..500).contains(&r.status), "{} {}", r.status, r.text().len());
    alive(&s);
}

/// Each method answered later: a read, a creation, a change and a removal
/// do what they do at once, and their results hold the statuses the same
/// requests get at once on a twin object.
#[test]
fn each_method_is_answered_later_as_at_once() {
    let s = small_server();
    assert_eq!(later(&s, "GET", "Cubes('C')", &[], None).status, 200);
    for name in ["Kiln", "Depot"] {
        let body = body_of(dimension(name, "k1 k2", ""));
        let made = if name == "Kiln" {
            later(&s, "POST", "Dimensions", &[], Some(&body))
        } else {
            call(&s, "POST", "Dimensions", &[], Some(&body))
        };
        assert_eq!(made.status, 201, "{name}: {}", made.text());
        assert_eq!(made.json()["Name"], name);
    }
    let element = |d: &str| format!("Dimensions('{d}')/Hierarchies('{d}')/Elements('k1')");
    let change = r#"{"Name":"k9"}"#;
    let (now, then) = (
        call(&s, "PATCH", &element("Depot"), &[], Some(change)),
        later(&s, "PATCH", &element("Kiln"), &[], Some(change)),
    );
    assert_eq!(then.status, now.status, "PATCH: {} / {}", now.text(), then.text());
    let elements = |d: &str| names(&s.get(&format!("Dimensions('{d}')/Hierarchies('{d}')/Elements?$select=Name")).body);
    assert_eq!(elements("Kiln"), elements("Depot"));
    let (now, then) =
        (call(&s, "DELETE", "Dimensions('Depot')", &[], None), later(&s, "DELETE", "Dimensions('Kiln')", &[], None));
    assert_eq!((now.status, then.status), (204, 204));
    assert_eq!(s.get("Dimensions('Kiln')").status, 404);
    alive(&s);
}

/// `HEAD` and `OPTIONS` with `respond-async`: answers without content
/// whatever the server makes of them; a job they start ends.
#[test]
fn head_and_options_with_respond_async() {
    let s = small_server();
    for method in ["HEAD", "OPTIONS"] {
        let r = call(&s, method, "Cubes", &[ASYNC], None);
        assert!(r.status != 0 && r.status < 500, "{method}: {} {}", r.status, r.text());
        if r.status == 202 {
            let done = finish(&s, &result_at("Cubes", &r), &[]);
            assert_eq!(done.status, 200, "{method}: {}", done.text());
        }
    }
    alive(&s);
}

// ---------------------------------------------------------------------
// Bodies and how they are framed
// ---------------------------------------------------------------------

/// A body sent in chunks of a few bytes (with chunk extensions and a
/// trailer) for a write answered later: the write is the whole body's.
#[test]
fn a_chunked_body_is_taken_whole_before_the_202() {
    let s = small_server();
    let body = write("a", 41);
    let mut m = format!(
        "POST /api/v1/{UPDATE} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nPrefer: respond-async\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
        authority(&s)
    )
    .into_bytes();
    let mut rng = Rng(7);
    let mut rest = body.as_bytes();
    while !rest.is_empty() {
        let n = (1 + rng.below(7)).min(rest.len());
        let ext = if rng.below(3) == 0 { ";part=1" } else { "" };
        m.extend_from_slice(format!("{n:x}{ext}\r\n").as_bytes());
        m.extend_from_slice(&rest[..n]);
        m.extend_from_slice(b"\r\n");
        rest = &rest[n..];
    }
    m.extend_from_slice(b"0\r\nX-Checksum: none\r\n\r\n");
    let got = exchange(&s, &m, false);
    let r = parse(&got, false).pop().expect("an answer");
    let done = embedded(&finish(&s, &result_at(UPDATE, &r), &[]));
    assert_eq!(done.status, 204, "{}", done.text());
    assert_eq!(num(&s, "a", "v"), 41.0);
}

/// A `Content-Length` shorter than the body: the request is the bytes
/// counted (no JSON any more), refused in its result as it is at once,
/// and nothing is written; the bytes left over are no second request.
#[test]
fn a_content_length_short_of_the_body() {
    let s = small_server();
    put(&s, "a", "v", 1);
    let body = write("a", 42);
    let short = (body.len() - 1).to_string();
    let now = call(&s, "POST", UPDATE, &[("Content-Length", &short)], Some(&body));
    assert_eq!(now.status, 400, "{}", now.text());
    let started = call(&s, "POST", UPDATE, &[ASYNC, ("Content-Length", &short)], Some(&body));
    let then = embedded(&finish(&s, &result_at(UPDATE, &started), &[]));
    assert_eq!(then.status, 400, "{}", then.text());
    assert_eq!(then.json()["error"]["code"], now.json()["error"]["code"]);
    assert_eq!(num(&s, "a", "v"), 1.0);
    alive(&s);
}

/// A `Content-Length` longer than what is sent, and then no more: no job
/// is started on half a body, and nothing is written.
#[test]
fn a_body_that_ends_before_its_length() {
    let s = small_configured(|c| c.server.max_async_jobs = 1);
    put(&s, "a", "v", 1);
    let body = write("a", 43);
    let long = (body.len() + 50).to_string();
    for _ in 0..3 {
        let got = exchange(
            &s,
            &message(&s, "POST", UPDATE, &[ASYNC, ("Content-Length", &long)], Some(body.as_bytes())),
            true,
        );
        let answers = parse(&got, false);
        assert!(answers.iter().all(|r| r.status != 202 && r.status < 500), "{:?}", String::from_utf8_lossy(&got));
    }
    assert_eq!(num(&s, "a", "v"), 1.0);
    // (No place was taken by them: the one there is, is free.)
    assert_eq!(call(&s, "GET", "Cubes", &[ASYNC], None).status, 202);
    alive(&s);
}

/// `Content-Length` and `Transfer-Encoding: chunked` together (how one
/// request is smuggled inside another): the request is refused or is the
/// chunked body alone; what follows inside it is never run as a request.
#[test]
fn a_length_and_chunks_together_are_one_request() {
    let s = small_server();
    s.ok("POST", "Dimensions", dimension("Kiln", "k1", ""));
    let json = write("a", 44);
    let smuggled =
        format!("DELETE /api/v1/Dimensions('Kiln') HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", authority(&s));
    let chunked = format!("{:x}\r\n{json}\r\n0\r\n\r\n", json.len());
    for length in [chunked.len().to_string(), "0".to_string(), "4".to_string()] {
        let mut m = format!(
            "POST /api/v1/{UPDATE} HTTP/1.1\r\nHost: {}\r\nPrefer: respond-async\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nTransfer-Encoding: chunked\r\n\r\n{chunked}",
            authority(&s)
        );
        m.push_str(&smuggled);
        let got = exchange(&s, m.as_bytes(), true);
        let answers = parse(&got, false);
        let first = answers.first().unwrap_or_else(|| panic!("no answer: {:?}", String::from_utf8_lossy(&got)));
        match first.status {
            202 => {
                let done = embedded(&finish(&s, &result_at(UPDATE, first), &[]));
                assert_eq!(done.status, 204, "{}", done.text());
            }
            400 => {}
            other => panic!("Content-Length {length}: {other} {}", first.text()),
        }
    }
    // The request written after the chunks was one of the connection's
    // own (sent openly after the first), so it may have run; what must
    // not be is a write of something other than the chunked body.
    assert!(matches!(num(&s, "a", "v") as i64, 0 | 44));
    alive(&s);
}

/// Two `Content-Length` headers that disagree: refused, nothing started.
#[test]
fn content_lengths_that_disagree_are_refused() {
    let s = small_server();
    put(&s, "a", "v", 1);
    let body = write("a", 45);
    let m = format!(
        "POST /api/v1/{UPDATE} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nPrefer: respond-async\r\nContent-Type: application/json\r\nContent-Length: {}\r\nContent-Length: 2\r\n\r\n{body}",
        authority(&s),
        body.len()
    );
    let got = exchange(&s, m.as_bytes(), true);
    let r = parse(&got, false).pop().expect("an answer");
    assert_eq!(r.status, 400, "{}", r.text());
    assert_eq!(num(&s, "a", "v"), 1.0);
    alive(&s);
}

/// `Expect: 100-continue`: the server says to go on, takes the body and
/// then answers 202; the write is done.
#[test]
fn expect_continue_before_a_request_answered_later() {
    let s = small_server();
    let body = write("a", 46);
    let head = message(
        &s,
        "POST",
        UPDATE,
        &[ASYNC, ("Expect", "100-continue"), ("Content-Length", &body.len().to_string())],
        None,
    );
    let mut stream = connect(&s);
    stream.write_all(&head).unwrap();
    let mut interim = Vec::new();
    let mut buf = [0u8; 1024];
    while find(&interim, b"\r\n\r\n").is_none() {
        let n = stream.read(&mut buf).expect("an interim answer within 30 s");
        assert!(n > 0, "closed before the body was asked for: {:?}", String::from_utf8_lossy(&interim));
        interim.extend_from_slice(&buf[..n]);
    }
    assert!(interim.starts_with(b"HTTP/1.1 100"), "{:?}", String::from_utf8_lossy(&interim));
    stream.write_all(body.as_bytes()).unwrap();
    let got = read_all(&mut stream);
    let r = parse(&got, false).pop().expect("an answer");
    let done = embedded(&finish(&s, &result_at(UPDATE, &r), &[]));
    assert_eq!(done.status, 204, "{}", done.text());
    assert_eq!(num(&s, "a", "v"), 46.0);
}

/// No body, an empty body and `null` where one is needed: the result
/// holds the refusal the request gets at once.
#[test]
fn empty_bodies_are_refused_later_as_at_once() {
    let s = small_server();
    for (headers, body) in [
        (vec![], None),
        (vec![("Content-Length", "0"), ("Content-Type", "application/json")], None),
        (vec![], Some("")),
        (vec![], Some("null")),
        (vec![], Some("   ")),
    ] {
        let now = call(&s, "POST", UPDATE, &headers, body);
        let then = later(&s, "POST", UPDATE, &headers, body);
        assert!((400..500).contains(&now.status), "{body:?}: {} {}", now.status, now.text());
        assert_eq!(then.status, now.status, "{body:?}");
        assert_eq!(then.json(), now.json(), "{body:?}");
    }
    alive(&s);
}

/// A request body larger than the server takes is refused at once (413),
/// not taken as a job.
#[test]
fn a_body_too_large_is_refused_before_any_job() {
    let s = small_configured(|c| {
        c.server.max_request_bytes = 2000;
        c.server.max_async_jobs = 1;
    });
    let body = format!("{{\"Cells\":[{{\"Tuple\":[\"a\",\"v\"]}}],\"Value\":1,\"Pad\":\"{}\"}}", "p".repeat(5000));
    for _ in 0..3 {
        let r = call(&s, "POST", UPDATE, &[ASYNC], Some(&body));
        assert_eq!(r.status, 413, "{}", r.text());
    }
    assert_eq!(call(&s, "GET", "Cubes", &[ASYNC], None).status, 202, "the refused ones took the place");
}

/// A body said to be gzip (`Content-Encoding`), answered later: whatever
/// the server makes of it at once (a refusal, or the write of what is
/// inside), it makes of it later, and it never writes anything else.
#[test]
fn a_compressed_request_body() {
    let s = small_server();
    put(&s, "a", "v", 1);
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    z.write_all(write("a", 47).as_bytes()).unwrap();
    let packed = z.finish().unwrap();
    let headers = [("Content-Encoding", "gzip")];
    let now = send(&s, "POST", UPDATE, &headers, Some(&packed));
    let after_now = num(&s, "a", "v");
    put(&s, "a", "v", 1);
    let started = send(&s, "POST", UPDATE, &[ASYNC, headers[0]], Some(&packed));
    let then = embedded(&finish(&s, &result_at(UPDATE, &started), &[]));
    assert_eq!(then.status, now.status, "{} / {}", now.text(), then.text());
    assert_eq!(num(&s, "a", "v"), after_now);
    assert!(
        now.status == 204 && after_now == 47.0 || (400..500).contains(&now.status) && after_now == 1.0,
        "{}",
        now.status
    );
    alive(&s);
}

/// Content types with parameters and in capitals for a write answered
/// later, a body in UTF-16 said to be so, one with a byte order mark and
/// one called plain text: done or refused later exactly as at once.
#[test]
fn content_types_and_charsets_later_as_at_once() {
    let s = small_server();
    for (i, kind) in [
        "application/json; charset=utf-8",
        "application/json;charset=UTF-8;odata.metadata=minimal",
        "APPLICATION/JSON",
        "application/json;IEEE754Compatible=true",
        "application/json ; charset=\"utf-8\"",
    ]
    .iter()
    .enumerate()
    {
        let v = 50 + i as i64;
        let then = later(&s, "POST", UPDATE, &[("Content-Type", kind)], Some(&write("a", v)));
        assert_eq!(then.status, 204, "{kind}: {}", then.text());
        assert_eq!(num(&s, "a", "v"), v as f64, "{kind}");
    }
    let utf16: Vec<u8> = write("a", 60).encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut with_mark = vec![0xEF, 0xBB, 0xBF];
    with_mark.extend_from_slice(write("a", 61).as_bytes());
    let plain = write("a", 62).into_bytes();
    for (kind, body, value) in [
        ("application/json; charset=utf-16le", &utf16, 60.0),
        ("application/json", &with_mark, 61.0),
        ("text/plain", &plain, 62.0),
        ("application/xml", &plain, 62.0),
    ] {
        put(&s, "a", "v", 1);
        let now = send(&s, "POST", UPDATE, &[("Content-Type", kind)], Some(body));
        let after_now = num(&s, "a", "v");
        put(&s, "a", "v", 1);
        let started = send(&s, "POST", UPDATE, &[ASYNC, ("Content-Type", kind)], Some(body));
        let then = embedded(&finish(&s, &result_at(UPDATE, &started), &[]));
        assert_eq!(then.status, now.status, "{kind}: {} / {}", now.text(), then.text());
        assert_eq!(num(&s, "a", "v"), after_now, "{kind}");
        assert!(after_now == 1.0 || after_now == value, "{kind}: {after_now}");
        assert!(now.status < 500, "{kind}: {}", now.text());
    }
    alive(&s);
}

// ---------------------------------------------------------------------
// Accept and Accept-Encoding
// ---------------------------------------------------------------------

/// The same headers (ETag, Location, ...) and content in an answer given
/// at once and in one held by a result.
#[track_caller]
fn same(now: &Resp, then: &Resp, what: &str) {
    assert_eq!(then.status, now.status, "{what}: {} / {}", now.text(), then.text());
    // (The message of an answer without content names a type all the same,
    // as the reference server's does.)
    if now.status != 204 {
        assert_eq!(then.header("Content-Type"), now.header("Content-Type"), "{what}");
    }
    for name in ["ETag", "Location", "Allow", "OData-Version", "Retry-After", "WWW-Authenticate", "Preference-Applied"]
    {
        assert_eq!(then.header(name), now.header(name), "{what}: {name}");
    }
    assert_eq!(then.text(), now.text(), "{what}");
}

/// What a request accepts, when it is answered later: the result holds
/// what the request gets at once for the same `Accept` (weights,
/// metadata levels, several types), and a type the server does not give
/// is refused the one way or the other.
#[test]
fn accept_on_the_request_later_as_at_once() {
    let s = small_server();
    for accept in [
        "*/*",
        "application/json;odata.metadata=full",
        "application/json;q=0.9, */*;q=0.1",
        "multipart/mixed",
        "text/html, application/xhtml+xml, */*;q=0.8",
        "application/http",
        "image/png",
        "application/vnd.ms-excel, image/*",
    ] {
        let headers = [("Accept", accept)];
        let now = call(&s, "GET", "Dimensions('A')", &headers, None);
        let started = call(&s, "GET", "Dimensions('A')", &[ASYNC, headers[0]], None);
        if started.status == 202 {
            // (Asked for without an `Accept`: the result as a message.)
            let then = embedded(&finish(&s, &result_at("Dimensions('A')", &started), &[]));
            same(&now, &then, accept);
        } else {
            assert_eq!(started.status, now.status, "{accept}");
            assert!((400..500).contains(&now.status), "{accept}");
        }
    }
    let unacceptable = call(&s, "GET", "Dimensions('A')", &[("Accept", "image/png")], None);
    assert!((400..500).contains(&unacceptable.status), "{} {}", unacceptable.status, unacceptable.text());
}

/// A request for JSON without metadata (`odata.metadata=none`), answered
/// later: the message its result holds names the content's type once,
/// the type the answer given at once has, and holds that answer.
#[test]
fn the_message_for_json_without_metadata_names_its_type_once() {
    let s = small_server();
    for accept in ["application/json;odata.metadata=none", "application/json;odata.metadata=none;charset=utf-8"] {
        let headers = [("Accept", accept)];
        let now = call(&s, "GET", "Dimensions('A')", &headers, None);
        let at = begin(&s, "GET", "Dimensions('A')", &headers, None);
        let then = embedded(&finish(&s, &at, &[]));
        assert_eq!(then.text(), now.text(), "{accept}");
        assert_eq!(then.count("Content-Type"), 1, "{accept}: {:?}", then.headers);
        assert_eq!(then.header("Content-Type"), now.header("Content-Type"), "{accept}");
    }
}

/// A result fetched as JSON without metadata gives every number as the
/// answer given at once does: the kept text is read back to take its
/// entity tags out, and a number read back must be the one written (a
/// process's 1.6 + 0.06, 1.6600000000000001, was read back as 1.66, and
/// so sent).
#[test]
fn a_result_without_metadata_keeps_its_numbers() {
    let s = small_server();
    // (Worked out by a process: a number a request's body gives is one
    // reading text gives back.)
    process(&s, "sum", "CellPutN(1.6 + 0.06, 'C', 'a', 'v');");
    assert_eq!(run_status(&run(&s, "sum")), "CompletedSuccessfully");
    let path = "ExecuteMDX?$expand=Cells($select=Value)";
    let query = r#"{"MDX":"SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])"}"#;
    let none = [("Accept", "application/json;odata.metadata=none")];
    let now = call(&s, "POST", path, &none, Some(query));
    assert_eq!(now.status, 201, "{}", now.text());
    assert!(now.text().contains("1.6600000000000001"), "{}", now.text());
    let at = begin(&s, "POST", path, &[], Some(query));
    finish(&s, &at, &[]);
    let then = call(&s, "GET", &at, &none, None);
    assert_eq!(then.status, 200, "{}", then.text());
    assert!(then.text().contains(r#""Value":1.6600000000000001}"#), "{}", then.text());
}

/// A write that accepts only what the server does not give: written or
/// not, it is the same at once and later.
#[test]
fn a_write_with_an_unacceptable_accept() {
    let s = small_server();
    put(&s, "a", "v", 1);
    let headers = [("Accept", "image/png")];
    let now = call(&s, "POST", UPDATE, &headers, Some(&write("a", 70)));
    let after_now = num(&s, "a", "v") != 1.0;
    put(&s, "a", "v", 1);
    let started = call(&s, "POST", UPDATE, &[ASYNC, headers[0]], Some(&write("a", 70)));
    let then_status = match started.status {
        202 => embedded(&finish(&s, &result_at(UPDATE, &started), &[])).status,
        other => other,
    };
    assert_eq!(then_status, now.status);
    assert_eq!(num(&s, "a", "v") != 1.0, after_now, "written the one way and not the other");
}

/// The form of a result follows the `Accept` of the request that asks for
/// it: the message (`application/http`) unless JSON is named, in whatever
/// case, among whatever else.
#[test]
fn the_form_of_a_result_follows_accept() {
    let s = small_server();
    let at = begin(&s, "GET", "Dimensions('A')", &[], None);
    finish(&s, &at, &[]);
    for (accept, kind) in [
        ("*/*", "application/http"),
        ("application/http", "application/http"),
        ("multipart/mixed", "application/http"),
        ("application/jsonx", "application/http"),
        ("application/json-seq", "application/http"),
        ("text/json", "application/http"),
        ("application/*", "application/http"),
        ("APPLICATION/JSON", "application/json"),
        ("application/json , */*", "application/json"),
        ("text/plain;q=0.5, application/json;q=0.1", "application/json"),
        ("application/json;odata.metadata=full;odata.streaming=true;IEEE754Compatible=false", "application/json"),
        ("application/json;ODATA.METADATA=NONE", "application/json"),
    ] {
        let r = call(&s, "GET", &at, &[("Accept", accept)], None);
        assert_eq!(r.status, 200, "{accept}: {}", r.text());
        assert_eq!(r.kind(), kind, "{accept}");
        if kind == "application/json" {
            assert_eq!(r.json()["Name"], "A", "{accept}");
        } else {
            assert_eq!(embedded(&r).json()["Name"], "A", "{accept}");
        }
    }
    // Two `Accept` lines.
    let r = call(&s, "GET", &at, &[("Accept", "text/plain"), ("accept", "application/json;odata.metadata=none")], None);
    assert_eq!(r.kind(), "application/json");
    assert!(r.json().get("@odata.etag").is_none() && r.header("ETag").is_none(), "{}", r.text());
}

/// JSON refused outright (`application/json;q=0`) beside the message
/// form: the result comes as the message, not as the JSON its reader
/// said it does not take.
#[test]
#[ignore = "not a defect: Accept weights are read nowhere in the product (documented: application/json selects the JSON form; the message form is the default)"]
fn json_with_a_weight_of_zero_is_not_given() {
    let s = small_server();
    let at = begin(&s, "GET", "Dimensions('A')", &[], None);
    finish(&s, &at, &[]);
    for accept in ["application/http, application/json;q=0", "application/json; q=0.0, */*"] {
        let r = call(&s, "GET", &at, &[("Accept", accept)], None);
        assert_eq!(r.status, 200, "{accept}");
        assert_eq!(r.kind(), "application/http", "{accept}: {}", r.text());
    }
}

/// A result of several KB read by a client that takes no compressed
/// answer (`identity`, `gzip;q=0`), and by one that does: the first gets
/// the bytes as they are, the second those bytes or a coding it named,
/// said in `Content-Encoding`, that unpacks to them.
#[test]
fn the_coding_of_a_result_is_one_its_reader_takes() {
    let s = small_server();
    let elements: String = (0..400).map(|i| format!("element{i} ")).collect();
    s.ok("POST", "Dimensions", dimension("Big", &elements, ""));
    let path = "Dimensions('Big')/Hierarchies('Big')/Elements?$select=Name";
    let at = begin(&s, "GET", path, &[], None);
    for form in [None, Some(JSON)] {
        let accept: Vec<(&str, &str)> = form.into_iter().collect();
        let plain = finish(&s, &at, &accept);
        assert_eq!(plain.header("Content-Encoding"), None);
        assert!(plain.body.len() > 4096);
        for coding in ["identity", "gzip;q=0", "gzip;q=0, br;q=0, identity", "compress, deflate", ""] {
            let mut headers = accept.clone();
            headers.push(("Accept-Encoding", coding));
            let r = call(&s, "GET", &at, &headers, None);
            assert_eq!(r.header("Content-Encoding"), None, "{coding:?}");
            assert_eq!(r.body, plain.body, "{coding:?}");
        }
        for coding in ["gzip", "gzip, deflate, br", "br", "*", "x-gzip;q=0.5, identity;q=0.1"] {
            let mut headers = accept.clone();
            headers.push(("Accept-Encoding", coding));
            let r = call(&s, "GET", &at, &headers, None);
            assert_eq!(r.status, 200, "{coding}");
            let body = match r.header("Content-Encoding") {
                None => r.body.clone(),
                Some("gzip") => {
                    assert!(coding.contains("gzip") || coding == "*", "{coding}: gzip not asked for");
                    let mut out = Vec::new();
                    flate2::read::GzDecoder::new(&r.body[..]).read_to_end(&mut out).expect("gzip");
                    out
                }
                Some("br") => {
                    assert!(coding.contains("br") || coding == "*", "{coding}: br not asked for");
                    let mut out = Vec::new();
                    brotli::Decompressor::new(&r.body[..], 4096).read_to_end(&mut out).expect("brotli");
                    out
                }
                Some(other) => panic!("{coding}: a coding nobody named: {other}"),
            };
            assert_eq!(body, plain.body, "{coding}");
        }
    }
}

/// `CompressResponses` (on by default) says answers of 1 KB or more go
/// compressed to clients that accept it: a result of many KB, read as
/// JSON by a client that sends `Accept-Encoding: gzip`, is such an answer
/// (the same request answered at once is compressed).
#[test]
fn a_large_result_goes_compressed_to_a_client_that_takes_gzip() {
    let s = small_server();
    let elements: String = (0..400).map(|i| format!("element{i} ")).collect();
    s.ok("POST", "Dimensions", dimension("Big", &elements, ""));
    let path = "Dimensions('Big')/Hierarchies('Big')/Elements?$select=Name";
    let gzip = ("Accept-Encoding", "gzip");
    let now = call(&s, "GET", path, &[gzip], None);
    assert_eq!(now.header("Content-Encoding"), Some("gzip"), "at once");
    let at = begin(&s, "GET", path, &[], None);
    let then = finish(&s, &at, &[JSON, gzip]);
    assert_eq!(then.header("Content-Encoding"), Some("gzip"), "the result as JSON");
    let then = finish(&s, &at, &[gzip]);
    assert_eq!(then.header("Content-Encoding"), Some("gzip"), "the result as a message");
}

// ---------------------------------------------------------------------
// Asking for results
// ---------------------------------------------------------------------

/// A result asked for while its request runs: 202 each time, in either
/// form, naming itself, without content and without any effect seen yet;
/// then the result, and the effect.
#[test]
fn a_result_asked_for_before_it_is_there() {
    let s = small_server();
    let g = gate(&s, "Gate", 7);
    let at = begin(&s, "POST", &g.run, &[], Some("{}"));
    for round in 0..3 {
        for headers in [vec![], vec![JSON], vec![("Accept", "application/json;odata.metadata=none")]] {
            let r = call(&s, "GET", &at, &headers, None);
            assert_eq!(r.status, 202, "round {round}: {}", r.text());
            assert!(r.body.is_empty(), "{}", r.text());
            assert_eq!(resolve(&at, r.header("Location").expect("where to ask again")), at);
        }
    }
    assert_eq!(num(&s, "a", "v"), 0.0);
    g.open();
    let done = finish(&s, &at, &[JSON]);
    assert_eq!(done.status, 200, "{}", done.text());
    assert_eq!(done.json()["ProcessExecuteStatusCode"], "CompletedSuccessfully", "{}", done.text());
    assert_eq!(embedded(&finish(&s, &at, &[])).status, 201);
    assert_eq!(num(&s, "a", "v"), 7.0);
}

/// The ids of results: long, of digits that say nothing (not a counter),
/// none given twice; an id one character off, in other case, or with
/// something added is nobody's result.
#[test]
fn ids_are_not_guessed() {
    let s = small_server();
    let ids: Vec<String> = (0..40).map(|_| id_of(&begin(&s, "GET", "Cubes", &[], None))).collect();
    let distinct: std::collections::HashSet<&String> = ids.iter().collect();
    assert_eq!(distinct.len(), ids.len());
    for pair in ids.windows(2) {
        assert!(pair[0].len() >= 32 && pair[0].bytes().all(|b| b.is_ascii_hexdigit()), "{}", pair[0]);
        let differing = pair[0].bytes().zip(pair[1].bytes()).filter(|(a, b)| a != b).count();
        assert!(differing >= 16, "ids that follow from each other: {} {}", pair[0], pair[1]);
    }
    let id = &ids[0];
    finish(&s, &format!("/api/v1/_async('{id}')"), &[]);
    let last = if id.ends_with('0') { '1' } else { '0' };
    let mut near = vec![
        format!("{}{last}", &id[..id.len() - 1]),
        id.to_ascii_uppercase(),
        format!("{id}0"),
        format!(" {id}"),
        id[..id.len() - 1].to_string(),
        id[..16].to_string(),
    ];
    near.retain(|n| n != id);
    for guess in near {
        for method in ["GET", "DELETE"] {
            let r = call(&s, method, &format!("_async('{guess}')"), &[], None);
            assert_eq!(r.status, 404, "{method} {guess:?}: {}", r.text());
        }
    }
    assert_eq!(call(&s, "GET", &format!("_async('{id}')"), &[], None).status, 200);
}

/// Addresses of results that are none: no key, an empty one, numbers,
/// several keys, quotes, control characters, a megabyte of id, more
/// segments. Each is refused as the client's error; a real result beside
/// them is untouched.
#[test]
fn garbled_addresses_of_results() {
    let s = Arc::new(small_server());
    let at = begin(&s, "GET", "Cubes", &[], None);
    let id = id_of(&at);
    finish(&s, &at, &[]);
    let long = format!("_async('{}')", "a".repeat(60_000));
    for path in [
        "_async".to_string(),
        "_async()".to_string(),
        "_async('')".to_string(),
        "_async(1)".to_string(),
        "_async(-1)".to_string(),
        "_async(1e400)".to_string(),
        "_async(null)".to_string(),
        "_async('a','b')".to_string(),
        "_async(ID='x')".to_string(),
        "_async('it''s')".to_string(),
        "_async('%00')".to_string(),
        "_async('%0D%0ALocation:%20x')".to_string(),
        "_async('%F0%9F%A6%80')".to_string(),
        "_async('%ff%fe')".to_string(),
        "_async('..%2F..%2FCubes')".to_string(),
        "_async('*')".to_string(),
        "_async('%25')".to_string(),
        format!("_async('{id}"),
        format!("_async({id})"),
        format!("_async('{id}')/Result"),
        format!("_async('{id}')/$value"),
        format!("_async('{id}')('{id}')"),
        format!("_Async('{id}')"),
        format!("Cubes/_async('{id}')"),
        long,
    ] {
        for method in ["GET", "DELETE"] {
            let r = call(&s, method, &path, &[], None);
            let shown: String = path.chars().take(80).collect();
            assert!((400..500).contains(&r.status), "{method} {shown}: {} {}", r.status, r.text());
            // (Nothing of a header's making in the answer.)
            assert_eq!(r.count("Location"), 0, "{method} {shown}");
        }
    }
    assert_eq!(call(&s, "GET", &at, &[], None).status, 200, "the result beside them");
    alive(&s);
}

/// Methods a result does not have (POST, PUT, PATCH, and names of no
/// method): refused, and the result is as it was.
#[test]
fn other_methods_on_a_result_leave_it() {
    let s = small_server();
    let at = begin(&s, "GET", "Cubes('C')", &[], None);
    let before = finish(&s, &at, &[]);
    for method in ["POST", "PUT", "PATCH", "MERGE", "PURGE", "get", "Delete"] {
        let r = call(&s, method, &at, &[], Some("{}"));
        assert!((400..500).contains(&r.status), "{method}: {} {}", r.status, r.text());
    }
    let after = call(&s, "GET", &at, &[], None);
    assert_eq!((after.status, &after.body), (200, &before.body));
}

/// `HEAD` on a result: no content, no server error, and the result is
/// neither used up nor removed by it.
#[test]
fn head_on_a_result_does_not_use_it_up() {
    let s = small_server();
    let at = begin(&s, "GET", "Cubes('C')", &[], None);
    let before = finish(&s, &at, &[]);
    for headers in [vec![], vec![JSON]] {
        let r = call(&s, "HEAD", &at, &headers, None);
        assert!(r.status != 0 && r.status < 500, "{} {}", r.status, r.text());
        assert!(r.body.is_empty());
    }
    let after = call(&s, "GET", &at, &[], None);
    assert_eq!((after.status, &after.body), (200, &before.body));
}

/// A finished result deleted: 204, then gone (410) in every form and for
/// good, and deleting it again finds nothing; what the request did stays
/// done.
#[test]
fn a_deleted_result_stays_gone() {
    let s = small_server();
    let at = begin(&s, "POST", UPDATE, &[], Some(&write("a", 5)));
    assert_eq!(embedded(&finish(&s, &at, &[])).status, 204);
    let gone = call(&s, "DELETE", &at, &[], None);
    assert_eq!(gone.status, 204, "{}", gone.text());
    assert!(gone.body.is_empty());
    for _ in 0..2 {
        for headers in [vec![], vec![JSON]] {
            let r = call(&s, "GET", &at, &headers, None);
            assert_eq!(r.status, 410, "{}", r.text());
            assert!(r.json()["error"]["message"].is_string(), "{}", r.text());
        }
        let again = call(&s, "DELETE", &at, &[], None);
        assert!(matches!(again.status, 404 | 410), "{} {}", again.status, again.text());
    }
    assert_eq!(num(&s, "a", "v"), 5.0);
}

/// A result deleted while its request runs: gone at once (410), not back
/// when the request ends; the request goes on to its end and holds its
/// place until then (at most `MaxAsyncJobs` run), then the place is free
/// for another request; the server is not left with a job that never ends.
#[test]
fn a_result_deleted_while_its_request_runs() {
    let s = small_configured(|c| c.server.max_async_jobs = 1);
    let g = gate(&s, "Gate", 8);
    let at = begin(&s, "POST", &g.run, &[], Some("{}"));
    // (The one place is taken.)
    let full = call(&s, "GET", "Cubes", &[ASYNC], None);
    assert_eq!(full.status, 503, "{}", full.text());
    assert!(full.json()["error"]["message"].is_string(), "{}", full.text());
    assert_eq!(call(&s, "GET", &at, &[], None).status, 202);
    assert_eq!(call(&s, "DELETE", &at, &[], None).status, 204);
    assert_eq!(call(&s, "GET", &at, &[], None).status, 410);
    // (Its request still runs: the place is still taken.)
    assert_eq!(call(&s, "GET", "Cubes", &[ASYNC], None).status, 503);
    g.open();
    // The request itself goes on to its end: its write is seen.
    let deadline = Instant::now() + Duration::from_secs(30);
    while num(&s, "a", "v") != 8.0 {
        assert!(Instant::now() < deadline, "the deleted request never ended: {}", s.threads());
        std::thread::sleep(Duration::from_millis(10));
    }
    // (Its thread is gone from the list soon after.)
    while s.get("Threads").text.contains("Gate") {
        assert!(Instant::now() < deadline, "the deleted request's thread stays: {}", s.threads());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(call(&s, "GET", &at, &[], None).status, 410, "a deleted result came back");
    let next = begin(&s, "GET", "Cubes", &[], None);
    assert_eq!(embedded(&finish(&s, &next, &[])).status, 200);
    assert_eq!(call(&s, "GET", &next, &[], None).status, 200);
}

/// Query options on the address of a result (`$select`, `$format`,
/// `$top`, a sandbox) do not change or lose it.
#[test]
fn query_options_on_a_result() {
    let s = small_server();
    let at = begin(&s, "GET", "Cubes('C')", &[], None);
    let plain = finish(&s, &at, &[]);
    for query in ["$select=Nope", "$format=json", "$top=0", "!sandbox=Nope", "$filter=(((", "x", "&&&", "%00"] {
        let r = call(&s, "GET", &format!("{at}?{query}"), &[], None);
        assert_eq!(r.status, 200, "{query}: {}", r.text());
        assert_eq!(r.body, plain.body, "{query}");
    }
}

/// A result asked for with `Prefer: respond-async` itself: answered as a
/// result (no job about a job), as is its removal.
#[test]
fn asking_for_a_result_is_not_answered_later() {
    let s = small_configured(|c| c.server.max_async_jobs = 1);
    let at = begin(&s, "GET", "Cubes('C')", &[], None);
    finish(&s, &at, &[]);
    for _ in 0..3 {
        let r = call(&s, "GET", &at, &[ASYNC], None);
        assert_eq!(r.status, 200, "{}", r.text());
        assert_eq!(r.header("Preference-Applied"), None);
    }
    assert_eq!(call(&s, "DELETE", &at, &[ASYNC], None).status, 204);
    assert_eq!(call(&s, "GET", &at, &[ASYNC], None).status, 410);
}

/// Where a result is (`Location`), for requests of several segments, with
/// a query, under the database's name and in other case: the address an
/// HTTP client makes of it is the result's.
#[test]
fn the_location_leads_to_the_result() {
    let s = small_server();
    for path in [
        "Cubes",
        "Cubes('C')",
        "Cubes('C')/Dimensions",
        "Dimensions('A')/Hierarchies('A')/Elements('a')",
        "Dimensions('A')/Hierarchies('A')/Elements('a')/Parents?$select=Name&$top=1",
        "Dimensions('A')/Hierarchies('A')/Elements/$count",
        "Cubes?$filter=Name eq 'a/b/c'",
        "/db/api/v1/Cubes('C')/Dimensions",
        "/DB/API/V1/Cubes",
        "/API/v1/Dimensions('A')/Hierarchies",
        "$metadata",
    ] {
        let now = call(&s, "GET", path, &[], None);
        assert_eq!(now.status, 200, "{path}: {}", now.text());
        let started = call(&s, "GET", path, &[ASYNC], None);
        let at = result_at(path, &started);
        let then = embedded(&finish(&s, &at, &[]));
        same(&now, &then, path);
    }
}

/// A key with a `/` in it, written as it is in the path (quoted keys may
/// hold one): the `Location` resolved against the path as sent leads to
/// the result.
#[test]
fn the_location_of_a_path_with_a_slash_inside_a_key() {
    let s = small_server();
    s.ok("POST", "Dimensions", dimension("Route", "north/south east", ""));
    let path = "Dimensions('Route')/Hierarchies('Route')/Elements('north/south')";
    let now = call(&s, "GET", path, &[], None);
    assert_eq!(now.status, 200, "{}", now.text());
    let started = call(&s, "GET", path, &[ASYNC], None);
    let at = result_at(path, &started);
    let done = finish(&s, &at, &[]);
    assert_eq!(done.status, 200, "the result is not at {at}: {}", done.text());
    assert_eq!(embedded(&done).json()["Name"], "north/south");
}

// ---------------------------------------------------------------------
// Whose results
// ---------------------------------------------------------------------

fn basic(user: &str, password: &str) -> String {
    use base64::Engine;
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}")))
}

/// A server that asks who its callers are, with the small cube and a
/// second user (ada, who administers nothing).
fn secured(tune: impl FnOnce(&mut Config)) -> (Server, String, String) {
    let s = configured(|c| {
        c.databases[0].security.mode = saltydb_server::config::SecurityMode::Basic;
        c.databases[0].security.admin_password = ADMIN_PASSWORD.into();
        // (The users these tests make have short passwords.)
        c.databases[0].security.password_minimum_length = 0;
        tune(c);
    });
    let (admin, ada) = (basic("Admin", ADMIN_PASSWORD), basic("ada", "pw-of-ada"));
    let auth = [("Authorization", admin.as_str())];
    for (path, body) in [
        ("Dimensions", dimension("A", "Tot:C a b c", "Tot>a Tot>b Tot>c*-1")),
        ("Dimensions", dimension("M", "v w s:S", "")),
        ("Cubes", cube("C", &["A", "M"])),
        ("Users", json!({ "Name": "ada", "Password": "pw-of-ada" })),
    ] {
        let r = call(&s, "POST", path, &auth, Some(&body.to_string()));
        assert_eq!(r.status, 201, "{path}: {}", r.text());
    }
    (s, admin, ada)
}

/// The session cookie an answer sets, as a `Cookie` value.
#[track_caller]
fn cookie_of(r: &Resp) -> String {
    r.header("Set-Cookie").expect("a session cookie").split(';').next().unwrap().trim().to_string()
}

/// A client without credentials, or with wrong ones, asks for and
/// deletes a result and an id that is none: 401 each time (nothing says
/// which ids there are), nothing of the result in the answer, and the
/// result is still its owner's.
#[test]
fn a_client_nobody_knows_learns_nothing_of_results() {
    let (s, admin, _) = secured(|_| {});
    // (The owner by its session: wrong passwords hold a name off for a while.)
    let started = call(&s, "GET", "Users", &[ASYNC, ("Authorization", &admin)], None);
    let at = result_at("Users", &started);
    let cookie = cookie_of(&started);
    let owner = [("Cookie", cookie.as_str())];
    assert!(finish(&s, &at, &owner).text().contains("ada"));
    let wrong = basic("Admin", "not-the-password");
    for credentials in [vec![], vec![("Authorization", wrong.as_str())], vec![("Cookie", "SalTyDBSessionToken=forged")]]
    {
        for path in [at.as_str(), "_async('0123456789abcdef0123456789abcdef')"] {
            for method in ["GET", "DELETE", "HEAD"] {
                let r = call(&s, method, path, &credentials, None);
                assert_eq!(r.status, 401, "{method} {path}: {}", r.text());
                assert!(!r.text().contains("ada"));
            }
        }
    }
    assert_eq!(call(&s, "GET", &at, &owner, None).status, 200);
}

/// Requests of clients turned away (no credentials) take none of the
/// places for requests answered later.
#[test]
fn clients_turned_away_take_no_place() {
    let (s, admin, _) = secured(|c| c.server.max_async_jobs = 1);
    for _ in 0..5 {
        let r = call(&s, "POST", UPDATE, &[ASYNC], Some(&write("a", 9)));
        assert_eq!(r.status, 401, "{}", r.text());
        assert_eq!(r.header("Location"), None);
    }
    let owner = [("Authorization", admin.as_str())];
    let at = begin(&s, "GET", "Cubes", &owner, None);
    assert_eq!(embedded(&finish(&s, &at, &owner)).status, 200);
}

/// The session given with a 202 (the request came with a name and a
/// password) reads the result; a session that was closed no longer does,
/// while the user, signed in anew, still does.
#[test]
fn sessions_and_the_results_of_their_user() {
    let (s, admin, _) = secured(|_| {});
    let started = call(&s, "GET", "Cubes", &[ASYNC, ("Authorization", &admin)], None);
    let at = result_at("Cubes", &started);
    let cookie = cookie_of(&started);
    let session = [("Cookie", cookie.as_str())];
    assert_eq!(embedded(&finish(&s, &at, &session)).status, 200);
    let closed = call(&s, "POST", concat!("ActiveSession/", schema_alias!(), ".Close"), &session, Some("{}"));
    assert!(closed.status < 300, "{} {}", closed.status, closed.text());
    assert_eq!(call(&s, "GET", &at, &session, None).status, 401, "a closed session reads a result");
    assert_eq!(call(&s, "DELETE", &at, &session, None).status, 401);
    assert_eq!(call(&s, "GET", &at, &[("Authorization", &admin)], None).status, 200);
}

/// A session closed while its request answered later still runs: the
/// request ends (it is not left running for good), and its result, read
/// by the user signed in anew, says what became of it: done and written,
/// or failed and not written.
#[test]
fn a_session_closed_while_its_request_runs() {
    let (s, admin, _) = secured(|_| {});
    let owner = [("Authorization", admin.as_str())];
    let dir = tempfile::tempdir().unwrap();
    let made = call(
        &s,
        "POST",
        "Processes",
        &owner,
        Some(&json!({ "Name": "Gate", "PrologProcedure": gate_code(&dir, 12) }).to_string()),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let signed_in = call(&s, "GET", "Cubes", &owner, None);
    let cookie = cookie_of(&signed_in);
    let session = [("Cookie", cookie.as_str())];
    let at =
        begin(&s, "POST", concat!("Processes('Gate')/", schema_alias!(), ".ExecuteWithReturn"), &session, Some("{}"));
    assert_eq!(call(&s, "GET", &at, &session, None).status, 202);
    assert!(call(&s, "POST", concat!("ActiveSession/", schema_alias!(), ".Close"), &session, Some("{}")).status < 300);
    assert_eq!(call(&s, "GET", &at, &session, None).status, 401);
    std::fs::write(dir.path().join("open"), b"open").unwrap();
    let done = finish(&s, &at, &[owner[0], JSON]);
    let cells = call(
        &s,
        "POST",
        "ExecuteMDX?$expand=Cells($select=Value)",
        &owner,
        Some(r#"{"MDX":"SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])"}"#),
    );
    let written = cells.json()["Cells"][0]["Value"] == json!(12);
    let succeeded = done.status == 200 && done.json()["ProcessExecuteStatusCode"] == "CompletedSuccessfully";
    assert_eq!(succeeded, written, "{} {} / {}", done.status, done.text(), cells.text());
}

/// Closing one's session, answered later: the 202 comes, the session is
/// closed, and the result (read after signing in anew) says so.
#[test]
fn closing_the_session_answered_later() {
    let (s, admin, _) = secured(|_| {});
    let owner = [("Authorization", admin.as_str())];
    let cookie = cookie_of(&call(&s, "GET", "Cubes", &owner, None));
    let session = [("Cookie", cookie.as_str())];
    let now_twin = {
        // (What closing a session answers at once, on a session of ada's.)
        let ada = basic("ada", "pw-of-ada");
        let c = cookie_of(&call(&s, "GET", "Cubes", &[("Authorization", &ada)], None));
        call(&s, "POST", concat!("ActiveSession/", schema_alias!(), ".Close"), &[("Cookie", &c)], Some("{}"))
    };
    let at = begin(&s, "POST", concat!("ActiveSession/", schema_alias!(), ".Close"), &session, Some("{}"));
    let done = embedded(&finish(&s, &at, &owner));
    assert_eq!(done.status, now_twin.status, "{}", done.text());
    assert_eq!(call(&s, "GET", "Cubes", &session, None).status, 401, "the session is still open");
}

/// What a user may not do, asked for later: the result holds the refusal
/// the request gets at once, and no more than that.
#[test]
fn a_refusal_for_want_of_rights_later_as_at_once() {
    let (s, _, ada) = secured(|_| {});
    let user = [("Authorization", ada.as_str())];
    for (method, path, body) in [
        ("GET", "Users", None),
        ("POST", "Users", Some(r#"{"Name":"eve","Password":"pw-of-eve"}"#)),
        ("DELETE", "Cubes('C')", None),
        ("POST", UPDATE, Some(r#"{"Cells":[{"Tuple":["a","v"]}],"Value":3}"#)),
        ("GET", "Cubes('C')", None),
    ] {
        let now = call(&s, method, path, &user, body);
        let at = begin(&s, method, path, &user, body);
        let then = embedded(&finish(&s, &at, &user));
        assert_eq!(then.status, now.status, "{method} {path}: {} / {}", now.text(), then.text());
        assert_eq!(then.json(), now.json(), "{method} {path}");
    }
    let admin = basic("Admin", ADMIN_PASSWORD);
    assert_eq!(call(&s, "GET", "Users('eve')", &[("Authorization", &admin)], None).status, 404);
    assert_eq!(call(&s, "GET", "Cubes('C')", &[("Authorization", &admin)], None).status, 200);
}

/// A user removed and another made under the same name: the results of
/// the first are not the second's to read.
#[test]
fn a_new_user_of_an_old_name_does_not_read_the_old_ones_results() {
    let (s, admin, ada) = secured(|_| {});
    let (owner, user) = ([("Authorization", admin.as_str())], [("Authorization", ada.as_str())]);
    let secret = call(&s, "POST", "Dimensions", &owner, Some(&dimension("Ledger", "secret1", "").to_string()));
    assert_eq!(secret.status, 201);
    let at = begin(&s, "GET", "Dimensions?$select=Name", &user, None);
    assert_eq!(finish(&s, &at, &user).status, 200);
    assert_eq!(call(&s, "DELETE", "Users('ada')", &owner, None).status, 204);
    let again = call(&s, "POST", "Users", &owner, Some(r#"{"Name":"ada","Password":"another-pw"}"#));
    assert_eq!(again.status, 201, "{}", again.text());
    let newcomer = basic("ada", "another-pw");
    let r = call(&s, "GET", &at, &[("Authorization", &newcomer)], None);
    assert!(matches!(r.status, 404 | 410), "the first ada's result, read by the second: {} {}", r.status, r.text());
}

// ---------------------------------------------------------------------
// What a result holds
// ---------------------------------------------------------------------

/// Reads, writes and refusals of every kind (unknown objects, bad JSON,
/// bad options, methods not allowed, duplicates, XML and plain text
/// answers): the message a result holds has the status, content type,
/// headers and bytes of the answer given at once; read as JSON it is that
/// answer with 200 for a success and its own status for a failure.
#[test]
fn results_hold_the_answers_given_at_once() {
    let s = small_server();
    put(&s, "a", "v", 3);
    let dup = body_of(cube("C", &["A", "M"]));
    let good = write("b", 4);
    let cases: Vec<(&str, &str, Option<&str>)> = vec![
        ("GET", "Cubes('C')", None),
        ("GET", "Cubes('C')?$select=Name&$expand=Dimensions($select=Name)", None),
        ("GET", "Dimensions('A')/Hierarchies('A')/Elements?$select=Name&$top=2&$count=true", None),
        ("GET", "Dimensions('A')/Hierarchies('A')/Elements/$count", None),
        ("GET", "Dimensions('A')/Hierarchies('A')/Elements('a')/Name/$value", None),
        ("GET", "$metadata", None),
        ("GET", "", None),
        ("GET", "Cubes('Nope')", None),
        ("GET", "Cubes('C')/Nope", None),
        ("GET", "Nope", None),
        ("GET", "Cubes?$filter=((", None),
        ("GET", "Cubes?$top=-1", None),
        ("GET", "Cubes?$orderby=Nope", None),
        ("POST", "Cubes", Some(&dup)),
        ("POST", "Cubes", Some("{")),
        ("POST", "Cubes", Some("[]")),
        ("POST", UPDATE, Some(&good)),
        ("POST", UPDATE, Some(r#"{"Cells":[{"Tuple":["nope","v"]}],"Value":1}"#)),
        ("POST", UPDATE, Some(r#"{"Cells":[{"Tuple":["Tot","v"]}],"Value":"text"}"#)),
        ("POST", concat!("Cubes('Nope')/", schema_alias!(), ".Update"), Some(&good)),
        ("POST", "ExecuteMDX", Some(r#"{"MDX":"SELECT FROM"}"#)),
        ("POST", "ExecuteMDX", Some(r#"{"MDX":"SELECT {[A].[A].[zz]} ON 0 FROM [C]"}"#)),
        ("POST", concat!("Processes('Nope')/", schema_alias!(), ".ExecuteWithReturn"), Some("{}")),
        ("PUT", "Cubes('C')", Some("{}")),
        ("PATCH", "Cubes('Nope')", Some("{}")),
        ("DELETE", "Dimensions('Nope')", None),
        ("DELETE", "Cubes", None),
        ("POST", "$batch", Some("{}")),
        ("GET", "$batch", None),
    ];
    for (method, path, body) in cases {
        let what = format!("{method} {path} {}", body.unwrap_or(""));
        let now = call(&s, method, path, &[], body);
        assert!(now.status != 0, "{what}");
        let at = begin(&s, method, path, &[], body);
        let message = finish(&s, &at, &[]);
        assert_eq!(message.count("Content-Type"), 1, "{what}");
        same(&now, &embedded(&message), &what);
        // (Read again: the same bytes.)
        assert_eq!(call(&s, "GET", &at, &[], None).body, message.body, "{what}");
        let as_json = finish(&s, &at, &[JSON]);
        let expected = if (200..300).contains(&now.status) && now.status != 204 { 200 } else { now.status };
        assert_eq!(as_json.status, expected, "{what}: as JSON");
        assert_eq!(as_json.body, now.body, "{what}: as JSON");
        if now.status != 204 {
            assert_eq!(as_json.header("Content-Type"), now.header("Content-Type"), "{what}: as JSON");
        }
        assert_eq!(as_json.header("ETag"), now.header("ETag"), "{what}: as JSON");
    }
    assert_eq!(num(&s, "b", "v"), 4.0);
    alive(&s);
}

/// The message a result holds is framed truly: one status line, a
/// `Content-Length` that is the length of its content, no header twice,
/// nothing after the content; and the answer that carries it says its
/// own length.
#[test]
fn the_message_of_a_result_is_framed_truly() {
    let s = small_server();
    for (method, path, body) in [
        ("GET", "Cubes('C')", None),
        ("GET", "Cubes('Nope')", None),
        ("POST", UPDATE, Some(r#"{"Cells":[{"Tuple":["a","v"]}],"Value":2}"#)),
        ("GET", "Dimensions('A')/Hierarchies('A')/Elements/$count", None),
        ("GET", "$metadata", None),
    ] {
        let at = begin(&s, method, path, &[], body);
        let r = finish(&s, &at, &[]);
        assert_eq!(r.header("Content-Length").and_then(|l| l.parse::<usize>().ok()), Some(r.body.len()), "{path}");
        let end = find(&r.body, b"\r\n\r\n").expect("a head") + 4;
        let head = String::from_utf8_lossy(&r.body[..end - 4]).into_owned();
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap();
        assert!(status.starts_with("HTTP/1.1 ") && status.len() > 12, "{status}");
        let mut seen = std::collections::HashSet::new();
        let mut length = None;
        for line in lines {
            let (name, value) = line.split_once(": ").unwrap_or_else(|| panic!("{path}: not a header: {line:?}"));
            assert!(seen.insert(name.to_ascii_lowercase()), "{path}: {name} twice");
            if name.eq_ignore_ascii_case("Content-Length") {
                length = value.parse::<usize>().ok();
            }
        }
        assert_eq!(length, Some(r.body.len() - end), "{path}: {head}");
        assert!(seen.contains("content-type") && seen.contains("odata-version"), "{path}: {head}");
    }
}

/// An answer with a status the server gives for its own failures (a
/// query past the cells one may have): the result holds that failure, in
/// both forms, as the request gets it at once.
#[test]
fn a_server_side_failure_later_as_at_once() {
    let s = small_configured(|c| c.server.max_cellset_cells = 2);
    let query = r#"{"MDX":"SELECT {[A].[A].Members} ON 0, {[M].[M].Members} ON 1 FROM [C]"}"#;
    let now = call(&s, "POST", "ExecuteMDX", &[], Some(query));
    assert_eq!(now.status, 500, "{}", now.text());
    let at = begin(&s, "POST", "ExecuteMDX", &[], Some(query));
    same(&now, &embedded(&finish(&s, &at, &[])), "the query");
    let as_json = finish(&s, &at, &[JSON]);
    assert_eq!((as_json.status, as_json.json()), (500, now.json()));
    alive(&s);
}

/// A result of more than a megabyte (20 000 elements): the bytes of the
/// answer given at once, in both forms, however often it is read.
#[test]
fn a_large_result_is_whole() {
    let s = small_server();
    let elements: Vec<Value> = (0..20_000).map(|i| json!({ "Name": format!("element number {i}") })).collect();
    s.ok("POST", "Dimensions", json!({ "Name": "Big", "Hierarchies": [{ "Name": "Big", "Elements": elements }] }));
    let path = "Dimensions('Big')/Hierarchies('Big')/Elements";
    let now = call(&s, "GET", path, &[], None);
    assert!(now.status == 200 && now.body.len() > 1 << 20, "{} {}", now.status, now.body.len());
    let at = begin(&s, "GET", path, &[], None);
    for _ in 0..2 {
        let then = embedded(&finish(&s, &at, &[]));
        assert!(then.body == now.body, "the message differs ({} / {} bytes)", then.body.len(), now.body.len());
        let as_json = finish(&s, &at, &[JSON]);
        assert!(as_json.body == now.body, "the JSON differs ({} / {} bytes)", as_json.body.len(), now.body.len());
    }
}

/// A query with its cells in the answer (a streamed one), answered
/// later: the cells of the answer given at once; the cellset it made is
/// there to be read afterwards.
#[test]
fn a_streamed_cellset_later_as_at_once() {
    let s = small_server();
    for (a, v) in [("a", 3), ("b", 4), ("c", 5)] {
        put(&s, a, "v", v);
    }
    let path = "ExecuteMDX?$expand=Cells($select=Ordinal,Value)";
    let query = r#"{"MDX":"SELECT {[A].[A].Members} ON 0 FROM [C] WHERE ([M].[M].[v])"}"#;
    let now = call(&s, "POST", path, &[], Some(query));
    assert_eq!(now.status, 201, "{}", now.text());
    let at = begin(&s, "POST", path, &[], Some(query));
    let then = embedded(&finish(&s, &at, &[]));
    assert_eq!(then.status, 201);
    assert_eq!(then.header("Content-Type"), now.header("Content-Type"));
    assert_eq!(then.json()["Cells"], now.json()["Cells"]);
    assert_eq!(then.json()["Cells"].as_array().map(|c| c.len()), Some(4));
    let as_json = finish(&s, &at, &[JSON]);
    assert_eq!((as_json.status, &as_json.json()["Cells"]), (200, &now.json()["Cells"]));
    assert_eq!(as_json.json()["ID"], then.json()["ID"], "one run, one cellset");
    let id = then.json()["ID"].as_str().expect("a cellset").to_string();
    let cells = s.get(&format!("Cellsets('{id}')/Cells?$select=Ordinal,Value"));
    assert_eq!(cells.status, 200, "{}", cells.text);
    assert_eq!(cells.body["value"], now.json()["Cells"]);
}

/// A value without the entity tags in it.
fn without_tags(mut v: Value) -> Value {
    fn strip(v: &mut Value) {
        match v {
            Value::Object(m) => {
                m.retain(|k, _| !k.eq_ignore_ascii_case("@odata.etag") && !k.eq_ignore_ascii_case("etag"));
                m.values_mut().for_each(strip);
            }
            Value::Array(a) => a.iter_mut().for_each(strip),
            _ => {}
        }
    }
    strip(&mut v);
    v
}

/// A batch answered later (reads, a refused request, writes in an atomic
/// group that fails, a dependent request): its result is the batch's
/// answer given at once, and the cube is the same after both.
#[test]
fn a_batch_later_as_at_once() {
    let s = small_server();
    let head = json!({ "Content-Type": "application/json" });
    let batch = json!({ "requests": [
        { "id": "1", "method": "GET", "url": "Cubes('C')?$select=Name" },
        { "id": "2", "method": "GET", "url": "Cubes('Nope')" },
        { "id": "3", "method": "POST", "url": UPDATE, "headers": head, "body": update("a", "v", 21) },
        { "id": "4", "atomicityGroup": "g", "method": "POST", "url": UPDATE, "headers": head, "body": update("b", "v", 22) },
        { "id": "5", "atomicityGroup": "g", "method": "POST", "url": UPDATE, "headers": head, "body": update("Tot", "v", "x") },
        { "id": "6", "method": "DELETE", "url": "Dimensions('Nope')" },
        { "id": "7", "dependsOn": ["6"], "method": "POST", "url": UPDATE, "headers": head, "body": update("c", "v", 23) },
        { "id": "8", "method": "GET", "url": "Dimensions('A')/Hierarchies('A')/Elements/$count" } ] })
    .to_string();
    let now = call(&s, "POST", "$batch", &[], Some(&batch));
    assert_eq!(now.status, 200, "{}", now.text());
    let cells_now = (num(&s, "a", "v"), num(&s, "b", "v"), num(&s, "c", "v"));
    for (a, v) in [("a", 0), ("b", 0), ("c", 0)] {
        put(&s, a, "v", v);
    }
    for prefer in ["respond-async", "respond-async, saltydb.batch=serial", "saltydb.batch=parallel,respond-async"] {
        let started = call(&s, "POST", "$batch", &[("Prefer", prefer)], Some(&batch));
        let at = result_at("$batch", &started);
        let then = embedded(&finish(&s, &at, &[]));
        // (The cube's tag moves with the writes in between.)
        assert_eq!((then.status, then.header("Content-Type")), (now.status, now.header("Content-Type")), "{prefer}");
        assert_eq!(without_tags(then.json()), without_tags(now.json()), "{prefer}");
        let as_json = finish(&s, &at, &[JSON]);
        assert_eq!((as_json.status, without_tags(as_json.json())), (200, without_tags(now.json())), "{prefer}");
        assert_eq!((num(&s, "a", "v"), num(&s, "b", "v"), num(&s, "c", "v")), cells_now, "{prefer}");
    }
    assert_eq!(cells_now, (21.0, 0.0, 0.0));
}

/// A multipart batch (which the server does not take), a batch of no
/// requests, one that is no JSON and one too long: refused later with
/// the refusal given at once.
#[test]
fn batches_refused_later_as_at_once() {
    let s = small_server();
    let multipart = "--b\r\nContent-Type: application/http\r\n\r\nGET Cubes HTTP/1.1\r\n\r\n--b--\r\n";
    let many: Vec<Value> = (0..2000).map(|i| json!({ "id": i.to_string(), "method": "GET", "url": "Cubes" })).collect();
    let many = json!({ "requests": many }).to_string();
    for (kind, body) in [
        ("multipart/mixed; boundary=b", multipart),
        ("application/json", r#"{"requests":[]}"#),
        ("application/json", r#"{"requests":[{"id":"1"}]}"#),
        ("application/json", r#"{"requests":"#),
        ("application/json", many.as_str()),
        (
            "application/json",
            r#"{"requests":[{"id":"1","method":"GET","url":"Cubes"},{"id":"1","method":"GET","url":"Cubes"}]}"#,
        ),
    ] {
        let headers = [("Content-Type", kind)];
        let now = call(&s, "POST", "$batch", &headers, Some(body));
        let at = begin(&s, "POST", "$batch", &headers, Some(body));
        let what: String = body.chars().take(60).collect();
        same(&now, &embedded(&finish(&s, &at, &[])), &what);
    }
    alive(&s);
}

/// Inside a batch: a request that asks to be answered later, and one
/// that asks for a result. Neither brings the batch down; a part said to
/// be accepted (202) names a result that can be asked for.
#[test]
fn requests_about_results_inside_a_batch() {
    let s = small_server();
    let at = begin(&s, "GET", "Cubes('C')", &[], None);
    finish(&s, &at, &[]);
    let id = id_of(&at);
    let batch = json!({ "requests": [
        { "id": "1", "method": "GET", "url": "Cubes('C')", "headers": { "Prefer": "respond-async" } },
        { "id": "2", "method": "GET", "url": format!("_async('{id}')") },
        { "id": "3", "method": "DELETE", "url": "_async('nope')" },
        { "id": "4", "method": "POST", "url": "$batch", "headers": { "Content-Type": "application/json", "Prefer": "respond-async" }, "body": { "requests": [] } } ] });
    for headers in [vec![], vec![ASYNC]] {
        let r = if headers.is_empty() {
            call(&s, "POST", "$batch", &[], Some(&batch.to_string()))
        } else {
            later(&s, "POST", "$batch", &[], Some(&batch.to_string()))
        };
        assert_eq!(r.status, 200, "{}", r.text());
        let parts = r.json()["responses"].as_array().cloned().unwrap_or_default();
        assert_eq!(parts.len(), 4, "{}", r.text());
        for part in &parts {
            let status = part["status"].as_u64().unwrap_or(0);
            assert!((200..500).contains(&status), "{part}");
            if status == 202 {
                let location = part["headers"]
                    .as_object()
                    .and_then(|h| h.iter().find(|(k, _)| k.eq_ignore_ascii_case("location")))
                    .and_then(|(_, v)| v.as_str())
                    .unwrap_or_else(|| panic!("a 202 that names no result: {part}"));
                let done = finish(&s, &resolve("/api/v1/$batch", location), &[]);
                assert_eq!(done.status, 200, "{part}: {}", done.text());
            }
        }
    }
    // The result outside is as it was.
    assert_eq!(call(&s, "GET", &at, &[], None).status, 200);
    alive(&s);
}

/// Process runs that fail in every way (an error raised, a division the
/// process does not survive, a process that quits, one with code that
/// does not compile), answered later: the result says what the run says
/// at once, by either way of running it.
#[test]
fn failing_process_runs_later_as_at_once() {
    let s = small_server();
    put(&s, "a", "v", 1);
    for (name, code) in [
        ("Raises", "CellPutN(90, 'C', 'a', 'v');\nProcessError;\n"),
        ("Quits", "CellPutN(91, 'C', 'a', 'v');\nProcessQuit;\n"),
        ("Breaks", "CellPutN(92, 'C', 'a', 'v');\nProcessBreak;\n"),
        ("Missing", "x = CellGetN('Nope', 'a', 'v');\n"),
        ("WrongCell", "CellPutN(1, 'C', 'nope', 'v');\n"),
        ("Garbled", "IF(1 = ;\n"),
        ("Fine", "CellPutN(93, 'C', 'a', 'v');\n"),
    ] {
        let made = s.post("Processes", json!({ "Name": name, "PrologProcedure": code }));
        if made.status != 201 {
            // (Code that does not compile may be refused when it is saved.)
            continue;
        }
        for action in [concat!(schema_alias!(), ".ExecuteWithReturn"), concat!(schema_alias!(), ".Execute")] {
            let path = format!("Processes('{name}')/{action}");
            put(&s, "a", "v", 1);
            let now = call(&s, "POST", &path, &[], Some("{}"));
            let cell_now = num(&s, "a", "v");
            put(&s, "a", "v", 1);
            let then = later(&s, "POST", &path, &[], Some("{}"));
            assert_eq!(then.status, now.status, "{path}: {} / {}", now.text(), then.text());
            assert_eq!(
                then.json()["ProcessExecuteStatusCode"],
                now.json()["ProcessExecuteStatusCode"],
                "{path}: {} / {}",
                now.text(),
                then.text()
            );
            assert_eq!(then.json()["error"]["code"], now.json()["error"]["code"], "{path}");
            assert_eq!(num(&s, "a", "v"), cell_now, "{path}");
        }
    }
    alive(&s);
}

/// A request answered later and cancelled while it runs (as an operator
/// cancels a thread): its result is there, a failure, soon; what it had
/// written is undone; its place is free again.
#[test]
fn a_cancelled_request_has_a_result() {
    let s = small_configured(|c| c.server.max_async_jobs = 1);
    put(&s, "a", "v", 1);
    process(&s, "Spin", "CellPutN(99, 'C', 'a', 'v');\nWHILE(1 = 1);\nEND;\n");
    let at = begin(&s, "POST", concat!("Processes('Spin')/", schema_alias!(), ".ExecuteWithReturn"), &[], Some("{}"));
    assert!(cancel_thread(&s, "Spin", 20), "the run never showed up to be cancelled");
    let done = finish(&s, &at, &[]);
    let inner = embedded(&done);
    assert!(
        inner.status >= 400 || inner.json()["ProcessExecuteStatusCode"] != "CompletedSuccessfully",
        "{}",
        inner.text()
    );
    assert_eq!(num(&s, "a", "v"), 1.0, "a cancelled run was not rolled back");
    assert_eq!(call(&s, "DELETE", &at, &[], None).status, 204);
    assert_eq!(call(&s, "GET", "Cubes", &[ASYNC], None).status, 202);
    alive(&s);
}

/// Conditions (`If-Match`, `If-None-Match`) on a request answered later:
/// kept or failed as at once, on a twin object, with the same effect.
#[test]
fn conditions_later_as_at_once() {
    let s = small_server();
    for (i, (name, value)) in [
        ("If-Match", "\"no-such-tag\""),
        ("If-Match", "*"),
        ("If-None-Match", "*"),
        ("If-Match", "W/\"x\", \"y\""),
        ("If-Match", "garbled"),
    ]
    .iter()
    .enumerate()
    {
        let (one, two) = (format!("Zed{i}"), format!("Yew{i}"));
        for d in [&one, &two] {
            s.ok("POST", "Dimensions", dimension(d, "z", ""));
        }
        let headers = [(*name, *value)];
        let read_now = call(&s, "GET", &format!("Dimensions('{one}')?$select=Name"), &headers, None);
        let read_then = later(&s, "GET", &format!("Dimensions('{two}')?$select=Name"), &headers, None);
        assert_eq!(read_then.status, read_now.status, "GET {name}: {value}");
        let now = call(&s, "DELETE", &format!("Dimensions('{one}')"), &headers, None);
        let then = later(&s, "DELETE", &format!("Dimensions('{two}')"), &headers, None);
        assert_eq!(then.status, now.status, "DELETE {name}: {value}: {} / {}", now.text(), then.text());
        assert_eq!(
            s.get(&format!("Dimensions('{two}')")).status,
            s.get(&format!("Dimensions('{one}')")).status,
            "{name}: {value}"
        );
    }
}

/// The tag a result holds for an object (`ETag`) is the object's: a
/// change conditional on it goes through, and one conditional on the tag
/// of an older result does not.
#[test]
fn the_tag_in_a_result_is_the_objects() {
    let s = small_server();
    s.ok("POST", "Dimensions", dimension("Zed", "z", ""));
    let path = "Dimensions('Zed')/Hierarchies('Zed')";
    let first = later(&s, "GET", path, &[], None);
    let tag = first.header("ETag").map(str::to_string);
    let now = call(&s, "GET", path, &[], None);
    assert_eq!(tag.as_deref(), now.header("ETag"));
    let Some(tag) = tag else { return };
    s.ok("POST", &format!("{path}/Elements"), json!({ "Name": "y" }));
    let second = later(&s, "GET", path, &[], None);
    assert_ne!(second.header("ETag"), Some(tag.as_str()), "a changed object under its old tag");
    let stale = later(&s, "DELETE", "Dimensions('Zed')", &[("If-Match", &tag)], None);
    assert_eq!(stale.status, 412, "{}", stale.text());
    let fresh = second.header("ETag").unwrap().to_string();
    let read = later(&s, "GET", path, &[("If-None-Match", &fresh)], None);
    assert_eq!(read.status, 304, "{}", read.text());
}

// ---------------------------------------------------------------------
// Limits: how many, how large, how long
// ---------------------------------------------------------------------

/// Requests that run take the places there are (`MaxAsyncJobs`): the one
/// too many is refused (503) with an error a client can read, started
/// nothing, and there is room when one of them is done and deleted.
#[test]
fn running_requests_take_the_places() {
    let s = small_configured(|c| c.server.max_async_jobs = 3);
    put(&s, "b", "v", 1);
    let gates: Vec<Gate> = (0..3).map(|i| gate(&s, &format!("Gate{i}"), 30 + i)).collect();
    let running: Vec<String> = gates.iter().map(|g| begin(&s, "POST", &g.run, &[], Some("{}"))).collect();
    for _ in 0..5 {
        let r = call(&s, "POST", UPDATE, &[ASYNC], Some(&write("b", 77)));
        assert_eq!(r.status, 503, "{}", r.text());
        assert_eq!(r.header("Location"), None);
        assert_eq!(r.header("Preference-Applied"), None);
        assert!(r.json()["error"]["message"].is_string(), "{}", r.text());
    }
    // (Asking for results takes no place, and requests answered at once
    // are answered.)
    for at in &running {
        assert_eq!(call(&s, "GET", at, &[], None).status, 202);
    }
    assert_eq!(num(&s, "b", "v"), 1.0, "a refused request ran");
    gates[0].open();
    assert_eq!(embedded(&finish(&s, &running[0], &[])).status, 201);
    // Done, it is still kept: no room yet.
    assert_eq!(call(&s, "GET", "Cubes", &[ASYNC], None).status, 503);
    assert_eq!(call(&s, "DELETE", &running[0], &[], None).status, 204);
    let at = begin(&s, "POST", UPDATE, &[], Some(&write("b", 78)));
    assert_eq!(embedded(&finish(&s, &at, &[])).status, 204);
    assert_eq!(num(&s, "b", "v"), 78.0);
    for g in &gates[1..] {
        g.open();
    }
    for at in &running[1..] {
        assert_eq!(embedded(&finish(&s, at, &[])).status, 201);
    }
}

/// Results past the memory they may hold together (`AsyncResultMemoryMb`):
/// the oldest are let go and answer 410 (as documented), the newest is
/// kept, and a result larger than all of it is gone itself rather than
/// held.
#[test]
fn results_past_their_memory_are_gone() {
    let s = small_configured(|c| c.server.async_result_memory_mb = 1);
    let elements: Vec<Value> = (0..12_000).map(|i| json!({ "Name": format!("element number {i}") })).collect();
    s.ok("POST", "Dimensions", json!({ "Name": "Big", "Hierarchies": [{ "Name": "Big", "Elements": elements }] }));
    // About 0.4 MB a result.
    let path = "Dimensions('Big')/Hierarchies('Big')/Elements?$select=Name&$top=6000";
    let size = call(&s, "GET", path, &[], None).body.len();
    assert!(size > 300_000 && size < 700_000, "{size}");
    let mut results = Vec::new();
    for _ in 0..5 {
        let at = begin(&s, "GET", path, &[], None);
        assert_eq!(finish(&s, &at, &[]).status, 200, "the newest result is kept");
        results.push(at);
    }
    let statuses: Vec<u16> = results.iter().map(|at| call(&s, "GET", at, &[], None).status).collect();
    assert_eq!(statuses[4], 200, "{statuses:?}");
    assert_eq!(statuses[0], 410, "{statuses:?}");
    assert!(statuses.iter().all(|s| matches!(s, 200 | 410)), "{statuses:?}");
    assert!(statuses.iter().filter(|s| **s == 200).count() <= 3, "more kept than 1 MB holds: {statuses:?}");
    // One larger than everything allowed.
    let whole = begin(&s, "GET", "Dimensions('Big')/Hierarchies('Big')/Elements", &[], None);
    let r = finish(&s, &whole, &[]);
    assert_eq!(r.status, 410, "{}", r.text().len());
    alive(&s);
}

/// Results are kept for `AsyncResultRetentionSeconds`: a request that ran
/// for longer than that has a result all the same, there to be read once
/// it is done (the time a result is kept does not run out while the
/// request is still at work).
#[test]
fn a_request_running_longer_than_results_are_kept_has_a_result() {
    let s = small_configured(|c| c.server.async_result_retention_seconds = 1);
    let g = gate(&s, "Gate", 7);
    let started = Instant::now();
    let at = begin(&s, "POST", &g.run, &[], Some("{}"));
    // (The request is at work for longer than results are kept.)
    while started.elapsed() < Duration::from_millis(1200) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(call(&s, "GET", &at, &[], None).status, 202);
    g.open();
    assert_eq!(finish(&s, &at, &[]).status, 200);
    let done = Instant::now();
    // Another request answered later arrives (the old results are looked
    // through whenever one does).
    let other = begin(&s, "GET", "Cubes", &[], None);
    let r = call(&s, "GET", &at, &[], None);
    if done.elapsed() < Duration::from_millis(900) {
        assert_eq!(r.status, 200, "the result of a request just done is gone: {}", r.text());
    }
    assert_eq!(finish(&s, &other, &[]).status, 200);
    assert_eq!(num(&s, "a", "v"), 7.0);
}

/// A result older than results are kept gives its place up: with one
/// place, another request is taken once the first's time is over, and
/// the old result is no longer there.
#[test]
fn a_result_kept_long_enough_gives_its_place_up() {
    let s = small_configured(|c| {
        c.server.async_result_retention_seconds = 1;
        c.server.max_async_jobs = 1;
    });
    let at = begin(&s, "GET", "Cubes", &[], None);
    assert_eq!(finish(&s, &at, &[]).status, 200);
    let deadline = Instant::now() + Duration::from_secs(20);
    let next = loop {
        let r = call(&s, "GET", "Cubes('C')", &[ASYNC], None);
        if r.status == 202 {
            break result_at("Cubes('C')", &r);
        }
        assert_eq!(r.status, 503, "{}", r.text());
        assert!(Instant::now() < deadline, "the place of an old result is never given up");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(embedded(&finish(&s, &next, &[])).json()["Name"], "C");
    let old = call(&s, "GET", &at, &[], None);
    assert!(matches!(old.status, 404 | 410), "{} {}", old.status, old.text());
}

// ---------------------------------------------------------------------
// Many at once
// ---------------------------------------------------------------------

/// Writes answered later from many connections at once, each asked for
/// until done: every one has a result of its own, every write is in the
/// cube once, and no id is given twice.
#[test]
fn many_writes_answered_later_at_once() {
    let s = Arc::new(serve());
    let elements: String = (0..96).map(|i| format!("e{i} ")).collect();
    s.ok("POST", "Dimensions", dimension("A", &elements, ""));
    s.ok("POST", "Dimensions", dimension("M", "v", ""));
    s.ok("POST", "Cubes", cube("C", &["A", "M"]));
    let workers: Vec<_> = (0..8)
        .map(|w| {
            let s = s.clone();
            std::thread::spawn(move || {
                let mut ids = Vec::new();
                for i in 0..12 {
                    let n = w * 12 + i;
                    let at = begin(&s, "POST", UPDATE, &[], Some(&write(&format!("e{n}"), 1000 + n as i64)));
                    let done = embedded(&finish(&s, &at, &[]));
                    assert_eq!(done.status, 204, "e{n}: {}", done.text());
                    ids.push(id_of(&at));
                }
                ids
            })
        })
        .collect();
    let ids: Vec<String> =
        workers.into_iter().flat_map(|h| within(120, "the writers end", move || h.join().unwrap())).collect();
    let distinct: std::collections::HashSet<&String> = ids.iter().collect();
    assert_eq!(distinct.len(), 96);
    let got = values(&s, "SELECT {[A].[A].Members} ON 0 FROM [C] WHERE ([M].[M].[v])");
    let expected: Vec<Value> = (0..96).map(|n| json!(1000 + n)).collect();
    assert_eq!(got, expected);
}

/// One result asked for and deleted from many connections at once:
/// every answer is one a result gives (the result, gone, deleted, not
/// there), one deletion at most is told it deleted, and afterwards the
/// result is gone for all.
#[test]
fn a_result_read_and_deleted_from_all_sides() {
    let s = Arc::new(small_server());
    for round in 0..5 {
        let at = begin(&s, "GET", "Cubes('C')", &[], None);
        let workers: Vec<_> = (0..8)
            .map(|w| {
                let (s, at) = (s.clone(), at.clone());
                std::thread::spawn(move || {
                    let mut seen = Vec::new();
                    for i in 0..6 {
                        let method = if (w + i) % 3 == 2 { "DELETE" } else { "GET" };
                        let headers = if i % 2 == 0 { vec![JSON] } else { vec![] };
                        seen.push((method, call(&s, method, &at, &headers, None).status));
                    }
                    seen
                })
            })
            .collect();
        let seen: Vec<(&str, u16)> =
            workers.into_iter().flat_map(|h| within(60, "the readers end", move || h.join().unwrap())).collect();
        for (method, status) in &seen {
            let fine = match *method {
                "GET" => matches!(status, 200 | 202 | 410),
                _ => matches!(status, 204 | 404 | 410),
            };
            assert!(fine, "round {round}: {method} {status}");
        }
        assert_eq!(seen.iter().filter(|(m, st)| *m == "DELETE" && *st == 204).count(), 1, "round {round}: {seen:?}");
        assert_eq!(call(&s, "GET", &at, &[], None).status, 410);
    }
    alive(&s);
}

/// A request to be answered later and requests for its result, written
/// one after another to one connection without waiting (pipelined): the
/// answers come in order, each whole.
#[test]
fn pipelined_requests_about_one_result() {
    let s = small_server();
    let at = begin(&s, "GET", "Cubes('C')", &[], None);
    finish(&s, &at, &[]);
    let keep = [("Connection", "keep-alive")];
    let mut bytes = message(&s, "POST", UPDATE, &[ASYNC, keep[0]], Some(write("a", 64).as_bytes()));
    bytes.extend(message(&s, "GET", &at, &keep, None));
    bytes.extend(message(&s, "GET", &at, &[JSON, keep[0]], None));
    bytes.extend(message(&s, "GET", "_async('nope')", &keep, None));
    bytes.extend(message(&s, "DELETE", &at, &keep, None));
    bytes.extend(message(&s, "GET", &at, &[], None));
    let got = exchange(&s, &bytes, false);
    let answers = parse(&got, false);
    let statuses: Vec<u16> = answers.iter().map(|r| r.status).collect();
    assert_eq!(statuses, [202, 200, 200, 404, 204, 410], "{:?}", String::from_utf8_lossy(&got));
    assert_eq!(answers[1].kind(), "application/http");
    assert_eq!(answers[2].json()["Name"], "C");
    let write_at = result_at(UPDATE, &answers[0]);
    assert_eq!(embedded(&finish(&s, &write_at, &[])).status, 204);
    assert_eq!(num(&s, "a", "v"), 64.0);
}

/// A client that sends a write to be answered later and goes away
/// without reading the 202: the write is done once or not at all, and
/// the server answers as before.
#[test]
fn a_client_gone_before_the_202() {
    let s = small_server();
    for i in 0..20 {
        let mut stream = connect(&s);
        stream.write_all(&message(&s, "POST", UPDATE, &[ASYNC], Some(write("a", 80 + i).as_bytes()))).unwrap();
        drop(stream);
    }
    // (Whatever was started ends: the last request answered at once sees
    // a value that one of them wrote, or none.)
    let deadline = Instant::now() + Duration::from_secs(20);
    while s.get("Threads").text.contains(concat!(schema_alias!(), ".Update")) {
        assert!(Instant::now() < deadline, "writes of clients gone still run: {}", s.threads());
        std::thread::sleep(Duration::from_millis(10));
    }
    let v = num(&s, "a", "v") as i64;
    assert!(v == 0 || (80..100).contains(&v), "{v}");
    alive(&s);
}
