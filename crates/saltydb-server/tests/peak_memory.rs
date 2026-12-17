//! The most the server holds while it answers a request, over what it held
//! before: replies that are not held whole, or not twice. A test binary of
//! its own: it counts every allocation of the process, one test at a time.

use saltydb_server::compat::SCHEMA_ALIAS;

use saltydb_server::testkit::{self, http};
use serde_json::{json, Value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size >= layout.size() {
            let live = LIVE.fetch_add(new_size - layout.size(), Ordering::Relaxed) + new_size - layout.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
        } else {
            LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
        }
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// One measurement at a time: the counts are the process's.
static ONE: Mutex<()> = Mutex::new(());

/// Elements of the test's dimension.
const ELEMENTS: usize = 5000;

/// The service root of a server of one database with a dimension `D` of
/// `ELEMENTS` leaves (each with a text attribute) and a cube `C` over it
/// and a dimension `M` of two leaves.
fn served() -> &'static str {
    &server().0
}

/// The service root and the server.
fn server() -> &'static (String, testkit::Served) {
    static SERVED: OnceLock<(String, testkit::Served)> = OnceLock::new();
    SERVED.get_or_init(|| {
        let dir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
        let served = testkit::serve_database("Peak", dir.path(), |_| {});
        let api = served.api();
        let elements: Vec<Value> = (0..ELEMENTS).map(|i| json!({ "Name": format!("Element number {i}") })).collect();
        let body = json!({ "Name": "D", "Hierarchies": [{ "Name": "D", "Elements": elements }] });
        assert_eq!(send("POST", &api, "Dimensions", Some(body)).0, 201);
        let body =
            json!({ "Name": "M", "Hierarchies": [{ "Name": "M", "Elements": [{ "Name": "m1" }, { "Name": "m2" }] }] });
        assert_eq!(send("POST", &api, "Dimensions", Some(body)).0, 201);
        let cube = json!({ "Name": "C", "Dimensions@odata.bind": ["Dimensions('D')", "Dimensions('M')"] });
        assert_eq!(send("POST", &api, "Cubes", Some(cube)).0, 201);
        let elements: Vec<Value> = (0..100).map(|i| json!({ "Name": format!("n{i}") })).collect();
        let body = json!({ "Name": "N", "Hierarchies": [{ "Name": "N", "Elements": elements }] });
        assert_eq!(send("POST", &api, "Dimensions", Some(body)).0, 201);
        let cube =
            json!({ "Name": "C3", "Dimensions@odata.bind": ["Dimensions('D')", "Dimensions('M')", "Dimensions('N')"] });
        assert_eq!(send("POST", &api, "Cubes", Some(cube)).0, 201);
        (api, served)
    })
}

/// The answer to a request, as a value.
fn json_of(method: &str, api: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let headers = [("Content-Type", "application/json")];
    let body = body.map(|b| b.to_string());
    let r = http::send(method, &format!("{api}/{path}"), &headers, body.as_ref().map(|b| b.as_bytes())).unwrap();
    let status = r.status().as_u16();
    (status, serde_json::from_reader(r.into_body().into_reader()).unwrap_or(Value::Null))
}

/// The status of a request and how many bytes its body took, read a piece
/// at a time (the test holds none of it).
fn send(method: &str, api: &str, path: &str, body: Option<Value>) -> (u16, usize) {
    let headers = [("Content-Type", "application/json"), ("Accept-Encoding", "identity")];
    let body = body.map(|b| b.to_string());
    let r = http::send(method, &format!("{api}/{path}"), &headers, body.as_ref().map(|b| b.as_bytes())).unwrap();
    let status = r.status().as_u16();
    let mut reader = r.into_body().into_reader();
    let mut buf = [0u8; 1 << 14];
    let mut n = 0;
    loop {
        match reader.read(&mut buf).unwrap() {
            0 => break,
            k => n += k,
        }
    }
    (status, n)
}

/// What `f` gives, and the most the process held while it ran over what it
/// held when it started.
/// (What a request let go of after its answer was read, such as a streamed
/// body's writer, is let go of first: it would count against the next.)
fn peak_of<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let mut before = LIVE.load(Ordering::Relaxed);
    // (At most two seconds: something of the process's own that never
    // settles only adds to a run, and `least_peak` keeps the least.)
    let mut still = 0;
    for _ in 0..100 {
        if still == 5 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        let now = LIVE.load(Ordering::Relaxed);
        still = if now == before { still + 1 } else { 0 };
        before = now;
    }
    PEAK.store(before, Ordering::Relaxed);
    let r = f();
    (r, PEAK.load(Ordering::Relaxed).saturating_sub(before))
}

/// The least of three runs (what else the process does at the time only
/// adds to a run).
fn least_peak<R>(mut f: impl FnMut() -> R) -> (R, usize) {
    let mut least = usize::MAX;
    let mut last = None;
    for _ in 0..3 {
        let (r, peak) = peak_of(&mut f);
        least = least.min(peak);
        last = Some(r);
    }
    (last.unwrap(), least)
}

const MB: f64 = (1 << 20) as f64;

/// A collection is written as it is sent, however short: a list of 1,500
/// elements was made into a tree of values eight times its text, then
/// written out beside it.
#[test]
fn a_short_collection_is_written_as_it_is_sent() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    let path = "Dimensions('D')/Hierarchies('D')/Elements?$top=1500&$select=Name,Type,Level,Attributes";
    let ((status, bytes), peak) = least_peak(|| send("GET", api, path, None));
    assert_eq!(status, 200);
    let (_, v) = json_of("GET", api, path, None);
    let value = v["value"].as_array().unwrap();
    assert_eq!(value.len(), 1500);
    assert_eq!((&value[1]["Name"], &value[1]["Level"]), (&json!("Element number 1"), &json!(0)), "{}", value[1]);
    assert!(value[1].get("Index").is_none(), "{}", value[1]);
    // (Not where an expansion may fail half way: a tree, as before.)
    let filtered = "Dimensions('D')/Hierarchies('D')/Elements?$top=1500&$expand=Parents($filter=Name ne 'x')";
    let (_, tree) = least_peak(|| send("GET", api, filtered, None));
    println!(
        "1,500 elements: {:.2} MB sent, peak {:.2} MB (as a tree: {:.2} MB)",
        bytes as f64 / MB,
        peak as f64 / MB,
        tree as f64 / MB
    );
    assert!(peak < 2 * bytes && peak < tree / 2, "{peak} bytes held to send {bytes} (as a tree: {tree})");
}

/// A `$batch` of reads holds each response once: they were copied out of
/// their replies while the replies were held (all of a stretch of reads
/// run side by side at once), and put whole into one tree that was then
/// written out as text beside it.
#[test]
fn a_batch_holds_each_response_once() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    // (An expansion with a filter of its own is answered as a tree of
    // values, never written as it is sent.)
    let path = "Dimensions('D')/Hierarchies('D')/Elements?$top=1500&$expand=Parents($filter=Name ne 'x')";
    let ((status, bytes), single) = least_peak(|| send("GET", api, path, None));
    assert_eq!(status, 200);
    let parts = 20;
    let requests: Vec<Value> =
        (0..parts).map(|i| json!({ "id": i.to_string(), "method": "GET", "url": path })).collect();
    let batch = json!({ "requests": requests });
    let ((status, batch_bytes), peak) = least_peak(|| send("POST", api, "$batch", Some(batch.clone())));
    assert_eq!(status, 200);
    assert!(batch_bytes > parts * bytes, "{batch_bytes} {bytes}");
    let (_, v) = json_of("POST", api, "$batch", Some(batch.clone()));
    let responses = v["responses"].as_array().unwrap();
    assert_eq!(responses.len(), parts);
    assert_eq!((&responses[7]["id"], &responses[7]["status"]), (&json!("7"), &json!(200)));
    assert_eq!(responses[7]["body"]["value"].as_array().unwrap().len(), 1500);
    println!(
        "one response: {:.2} MB, peak {:.2} MB; a batch of {parts}: {:.2} MB, peak {:.2} MB",
        bytes as f64 / MB,
        single as f64 / MB,
        batch_bytes as f64 / MB,
        peak as f64 / MB
    );
    assert!(peak < parts * single * 5 / 4, "a batch of {parts} held {peak} bytes, one response {single}");
}

/// The cells of a box of a cellset (`GetPartition`) are written as they
/// are worked out: a list of the ordinals of all of them was made first
/// and held while they were sent (eight bytes a cell).
#[test]
fn a_partition_of_a_cellset_holds_no_list_of_its_cells() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    let mdx = json!({ "MDX": "SELECT {[D].[D].Members} * {[M].[M].Members} ON 0, {[N].[N].Members} ON 1 FROM [C3]" });
    let (status, v) = json_of("POST", api, "ExecuteMDX", Some(mdx));
    assert_eq!(status, 201, "{v}");
    let id = v["ID"].as_str().unwrap().to_string();
    let cells = ELEMENTS * 2 * 100;
    let alias = saltydb_server::compat::SCHEMA_ALIAS;
    let path = format!("Cellsets('{id}')/{alias}.GetPartition(Begin=0,End={})?$select=Ordinal", cells - 1);
    let ((status, bytes), peak) = least_peak(|| send("GET", api, &path, None));
    assert_eq!(status, 200);
    assert!(bytes > cells * 10, "{bytes}");
    // The last cell, and one in a box between two corners.
    let path = format!("Cellsets('{id}')/{alias}.GetPartition(Begin={},End={})?$select=Ordinal", cells - 1, cells - 2);
    let (_, v) = json_of("GET", api, &path, None);
    assert_eq!(v["value"], json!([{ "Ordinal": cells - 2 }, { "Ordinal": cells - 1 }]), "{v}");
    let path =
        format!("Cellsets('{id}')/{alias}.GetPartition(Begin={},End={})?$select=Ordinal", 10_001, 2 * 10_000 + 10_003);
    let (_, v) = json_of("GET", api, &path, None);
    let ordinals: Vec<u64> = v["value"].as_array().unwrap().iter().map(|c| c["Ordinal"].as_u64().unwrap()).collect();
    assert_eq!(ordinals, [10_001, 10_002, 10_003, 20_001, 20_002, 20_003, 30_001, 30_002, 30_003], "{v}");
    println!("a partition of {cells} cells: {:.2} MB sent, peak {:.2} MB", bytes as f64 / MB, peak as f64 / MB);
    assert!(peak < cells * 8 / 2, "{peak} bytes held for {cells} cells");
}

/// A cellset's long axes are written as the response is sent: they were
/// written into its head first, held until its last cell was sent.
#[test]
fn a_cellsets_long_axes_are_written_as_they_are_sent() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    let mdx = json!({ "MDX": "SELECT {[D].[D].Members} * {[M].[M].Members} ON 0 FROM [C]" });
    let (status, v) = json_of("POST", api, "ExecuteMDX", Some(mdx));
    assert_eq!(status, 201, "{v}");
    let id = v["ID"].as_str().unwrap().to_string();
    let cells = "Cells($select=Ordinal)";
    let path = format!("Cellsets('{id}')?$expand=Axes($expand=Tuples($expand=Members)),{cells}");
    let ((status, bytes), peak) = least_peak(|| send("GET", api, &path, None));
    assert_eq!(status, 200);
    let (_, plain) = least_peak(|| send("GET", api, &format!("Cellsets('{id}')?$expand={cells}"), None));
    let (_, v) = json_of("GET", api, &path, None);
    let tuples = v["Axes"][0]["Tuples"].as_array().unwrap();
    assert_eq!((tuples.len(), v["Cells"].as_array().unwrap().len()), (ELEMENTS * 2, ELEMENTS * 2));
    assert_eq!(tuples[3]["Members"][1]["Name"], "m2", "{}", tuples[3]);
    assert_eq!(tuples[3]["Members"][0]["Name"], "Element number 1", "{}", tuples[3]);
    println!(
        "a cellset with its axes: {:.2} MB sent, peak {:.2} MB; without: peak {:.2} MB",
        bytes as f64 / MB,
        peak as f64 / MB,
        plain as f64 / MB
    );
    assert!(peak < plain + bytes / 4, "{peak} bytes held to send {bytes} (the cells alone: {plain})");
}

/// The audit log's entries are filtered and paged as they are read: every
/// entry was made into a map and held first.
#[test]
fn audit_log_entries_are_filtered_as_they_are_read() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    let db = server().1.registry.databases().next().unwrap().clone();
    let entries = 30_000;
    let before = json_of("GET", api, "AuditLogEntries?$count=true&$top=0", None).1["@odata.count"].as_u64().unwrap();
    for i in 0..entries {
        db.audit_event("admin", "Cube", &format!("Cube {i}"), format!("A change of cube number {i}"));
    }
    let (status, v) = json_of("GET", api, "AuditLogEntries?$count=true&$top=2&$skip=1", None);
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["@odata.count"], before + entries, "{v}");
    assert_eq!(v["value"].as_array().unwrap().len(), 2, "{v}");
    // The count is of the entries the filter lets through.
    let path =
        "AuditLogEntries?$filter=ObjectName eq 'Cube 7' or ObjectName eq 'Cube 9'&$count=true&$orderby=ObjectName desc";
    let (_, v) = json_of("GET", api, path, None);
    assert_eq!(v["@odata.count"], 2, "{v}");
    assert_eq!(
        (v["value"][0]["ObjectName"].as_str(), v["value"][1]["Description"].as_str()),
        (Some("Cube 9"), Some("A change of cube number 7")),
        "{v}"
    );
    let ((status, bytes), peak) =
        least_peak(|| send("GET", api, "AuditLogEntries?$top=5&$filter=UserName eq 'admin'", None));
    assert_eq!(status, 200);
    let ((_, _), ordered) = least_peak(|| send("GET", api, "AuditLogEntries?$top=5&$orderby=ID desc", None));
    println!(
        "audit log of {entries} entries: page of {bytes} bytes, peak {:.2} MB; latest five, peak {:.2} MB",
        peak as f64 / MB,
        ordered as f64 / MB
    );
    assert!(peak < 1 << 20 && ordered < 4 << 20, "{peak} {ordered}");
}

/// The event log's entries are filtered and paged as they are read: its
/// latest 100,000 lines were made into maps and held first.
#[test]
fn message_log_entries_are_filtered_as_they_are_read() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    let dir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
    let lines = 100_010;
    let mut text = String::new();
    for i in 0..lines {
        text.push_str(&format!(
            "{{\"timestamp\":\"2026-12-01T00:00:00Z\",\"level\":\"INFO\",\"fields\":{{\"message\":\"line {i}\",\"database\":\"Peak\"}},\"target\":\"saltydb_server\"}}\n"
        ));
    }
    std::fs::write(dir.path().join("saltydb-events.log"), text).unwrap();
    saltydb_server::logs::install(saltydb_server::logs::EventLog {
        directory: dir.path().to_path_buf(),
        set_filter: Box::new(|_| Ok(())),
        base: "info".into(),
    });
    // The latest 100,000: an entry's ID is its line in the log.
    let (status, v) = json_of("GET", api, "MessageLogEntries?$top=1&$count=true", None);
    assert_eq!(status, 200, "{v}");
    assert_eq!((v["@odata.count"].as_u64(), v["value"][0]["ID"].as_u64()), (Some(100_000), Some(10)), "{v}");
    assert_eq!(v["value"][0]["Message"], "line 10 database=Peak", "{v}");
    let (_, v) = json_of("GET", api, "MessageLogEntries?$filter=ID ge 100008&$count=true", None);
    assert_eq!(v["@odata.count"], 2, "{v}");
    assert_eq!(v["value"][1]["Message"], "line 100009 database=Peak", "{v}");
    let ((status, _), peak) = least_peak(|| send("GET", api, "MessageLogEntries?$top=5&$skip=50000", None));
    assert_eq!(status, 200);
    let (_, filtered) =
        least_peak(|| send("GET", api, "MessageLogEntries?$filter=Level eq 'Info'&$top=5&$orderby=ID desc", None));
    println!(
        "event log of {lines} lines: a page, peak {:.2} MB; the latest five, peak {:.2} MB",
        peak as f64 / MB,
        filtered as f64 / MB
    );
    assert!(peak < 1 << 20 && filtered < 4 << 20, "{peak} {filtered}");
}

/// What the process holds once nothing changes it for a while.
fn settled() -> usize {
    let mut before = LIVE.load(Ordering::Relaxed);
    let mut still = 0;
    for _ in 0..100 {
        if still == 5 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        let now = LIVE.load(Ordering::Relaxed);
        still = if now == before { still + 1 } else { 0 };
        before = now;
    }
    before
}

/// A request answered later keeps its result as the bytes it sends, and
/// sends them from where they are: a JSON result was kept as its tree,
/// several times its text (counted against the results' memory bound by
/// its text), and each fetch wrote it out, then copied that into the
/// message it is sent in.
#[test]
fn an_asynchronous_result_is_kept_as_its_bytes() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    // (An expansion with a filter of its own is answered as a tree of
    // values, never written as it is sent.)
    let path = "Dimensions('D')/Hierarchies('D')/Elements?$top=1500&$expand=Parents($filter=Name ne 'x')";
    let (_, direct) = json_of("GET", api, path, None);
    let before = settled();
    let headers = [("Prefer", "respond-async"), ("Accept-Encoding", "identity")];
    let r = http::send("GET", &format!("{api}/{path}"), &headers, None).unwrap();
    assert_eq!(r.status().as_u16(), 202);
    let location = r.headers().get("Location").unwrap().to_str().unwrap().to_string();
    let id = location.split("_async('").nth(1).unwrap().trim_end_matches("')").to_string();
    let at = format!("_async('{id}')");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let bytes = loop {
        let (status, n) = send("GET", api, &at, None);
        if status != 202 {
            assert_eq!(status, 200);
            break n;
        }
        assert!(std::time::Instant::now() < deadline, "the result never came");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let kept = settled().saturating_sub(before);
    let ((status, again), fetch) = least_peak(|| send("GET", api, &at, None));
    assert_eq!((status, again), (200, bytes));
    // The message holds the answer given at once.
    let r = http::send("GET", &format!("{api}/{at}"), &[("Accept-Encoding", "identity")], None).unwrap();
    let mut message = Vec::new();
    r.into_body().into_reader().read_to_end(&mut message).unwrap();
    let start = message.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = String::from_utf8_lossy(&message[..start]).to_string();
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(head.contains(&format!("Content-Length: {}\r\n", message.len() - start)), "{head}");
    assert_eq!(serde_json::from_slice::<Value>(&message[start..]).unwrap(), direct);
    // The answer itself, and without metadata, its entity tags taken out.
    let answer = |url: &str, accept: &str| {
        let r = http::send("GET", &format!("{api}/{url}"), &[("Accept", accept)], None).unwrap();
        let etag = r.headers().get("ETag").map(|v| v.to_str().unwrap().to_string());
        let mut body = Vec::new();
        r.into_body().into_reader().read_to_end(&mut body).unwrap();
        (etag, String::from_utf8(body).unwrap())
    };
    let (etag, json) = answer(&at, "application/json");
    assert_eq!(serde_json::from_str::<Value>(&json).unwrap(), direct);
    let none = "application/json;odata.metadata=none";
    let (plain_etag, plain) = answer(&at, none);
    assert_eq!((plain_etag, &plain), (None, &answer(path, none).1));
    assert!(etag.is_some() && json.contains("@odata.etag") && !plain.contains("@odata.etag"), "{etag:?} {plain}");
    assert_eq!(send("DELETE", api, &at, None).0, 204);
    println!(
        "a result of {:.2} MB: {:.2} MB kept, a fetch's peak {:.2} MB",
        bytes as f64 / MB,
        kept as f64 / MB,
        fetch as f64 / MB
    );
    assert!(kept < bytes * 5 / 4, "{kept} bytes kept for a result of {bytes}");
    assert!(fetch < bytes / 2, "{fetch} bytes held to send a kept result of {bytes}");
}

/// The compact form of a value as the compact format gives it: an entity
/// is the array of its values without annotations, its attributes the
/// caption alone.
fn compact(v: Value) -> Value {
    match v {
        Value::Object(m) => Value::Array(
            m.into_iter()
                .filter(|(k, _)| !k.contains('@'))
                .map(|(k, v)| match (k.as_str(), v) {
                    ("Attributes", Value::Object(mut a)) => json!([a.remove("Caption").unwrap_or(Value::Null)]),
                    (_, v) => compact(v),
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.into_iter().map(compact).collect()),
        other => other,
    }
}

/// A long collection in the compact format is written entity by entity as
/// it is sent: it was written whole into memory, read back as a tree, and
/// that made compact.
#[test]
fn a_long_compact_collection_is_written_as_it_is_sent() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    let alias = saltydb_server::compat::SCHEMA_ALIAS;
    let elements = "Dimensions('D')/Hierarchies('D')/Elements";
    for query in ["", "?$skip=3&$top=4000&$select=Name,Level,Attributes", "?$count=true&$select=Name,Index"] {
        let path = format!("{elements}{}", if query.is_empty() { "?" } else { query });
        let ((status, bytes), peak) =
            least_peak(|| send("GET", api, &format!("{path}&$format=application/json;{alias}.compact=v0"), None));
        assert_eq!(status, 200);
        let (_, v) = json_of("GET", api, &format!("{path}&$format=application/json;{alias}.compact=v0"), None);
        let (_, plain) = json_of("GET", api, &format!("{path}&$format=application/json;odata.metadata=none"), None);
        let expected = json!({ "@odata.context": plain["@odata.context"], "value": compact(plain["value"].clone()) });
        assert_eq!(v, expected, "{query}");
        println!("{query:?}: {:.2} MB sent, peak {:.2} MB", bytes as f64 / MB, peak as f64 / MB);
        // (Beside the list of the hierarchy's elements the request is answered from.)
        assert!(peak < bytes + ELEMENTS * 200, "{query:?}: {peak} bytes held to send {bytes}");
    }
}

/// A page of a filtered or ordered collection keeps no more than the page
/// (and, ordered, a bounded set of candidates): every entity of the
/// collection was listed first, and with an order every match was held
/// with its keys. The page is what a sort of them all gives, ties in the
/// collection's order.
#[test]
fn a_page_of_a_filtered_or_ordered_collection_holds_the_page() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    let elements = "Dimensions('D')/Hierarchies('D')/Elements";
    let names = |v: &Value| -> Vec<String> {
        v["value"].as_array().unwrap().iter().map(|e| e["Name"].as_str().unwrap().to_string()).collect()
    };
    let (_, all) = json_of("GET", api, &format!("{elements}?$select=Name,Level"), None);
    let all = names(&all);
    assert_eq!(all.len(), ELEMENTS);
    let mut sorted = all.clone();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.to_lowercase()));
    // Ordered by name, a page from the middle; by level (all alike), the
    // collection's order.
    let ordered = format!("{elements}?$select=Name&$orderby=Name desc&$skip=100&$top=10");
    let (_, v) = json_of("GET", api, &ordered, None);
    assert_eq!((names(&v), &v["@odata.count"]), (sorted[100..110].to_vec(), &json!(ELEMENTS)), "{v}");
    let ties = format!("{elements}?$select=Name&$orderby=Level&$skip=30&$top=5");
    let (_, v) = json_of("GET", api, &ties, None);
    assert_eq!(names(&v), all[30..35].to_vec(), "{v}");
    let filtered = format!("{elements}?$select=Name&$filter=Level eq 0&$skip=2&$top=5");
    let (_, v) = json_of("GET", api, &filtered, None);
    assert_eq!(names(&v), all[2..7].to_vec(), "{v}");
    let counted = format!("{elements}?$select=Name&$filter=startswith(Name,'Element number 4')&$count=true&$top=3");
    let (_, v) = json_of("GET", api, &counted, None);
    assert_eq!((names(&v).len(), &v["@odata.count"]), (3, &json!(1111)), "{v}");
    let (status, n) =
        json_of("GET", api, &format!("{elements}/$count?$filter=startswith(Name,'Element number 4')"), None);
    assert_eq!((status, n), (200, json!(1111)));
    // A cell filter keeps the numbers of the cells on the page.
    let mdx = json!({ "MDX": "SELECT {[D].[D].Members} * {[M].[M].Members} ON 0 FROM [C]" });
    let (status, v) = json_of("POST", api, "ExecuteMDX", Some(mdx));
    assert_eq!(status, 201, "{v}");
    let cells =
        format!("Cellsets('{}')/Cells?$select=Ordinal&$filter=Ordinal ge 7000&$top=3", v["ID"].as_str().unwrap());
    let (_, v) = json_of("GET", api, &cells, None);
    assert_eq!(v["value"], json!([{ "Ordinal": 7000 }, { "Ordinal": 7001 }, { "Ordinal": 7002 }]), "{v}");
    // (The cells unfiltered, for what the response itself holds.)
    let unfiltered = cells.replace("&$filter=Ordinal ge 7000", "");
    let mut peaks = Vec::new();
    for path in [&ordered, &ties, &filtered, &counted, &cells, &unfiltered] {
        let ((status, _), peak) = least_peak(|| send("GET", api, path, None));
        assert_eq!(status, 200, "{path}");
        println!("{path}: peak {:.2} MB", peak as f64 / MB);
        peaks.push(peak);
    }
    // (An ordered page holds its candidates, at most twice the page and
    // 1,024 more: a node and the keys of every element held 1.7 MB.
    // Filtered, 0.7 MB; the cells' filter, a node of every cell, 0.3 MB.)
    assert!(peaks[0] < 600_000 && peaks[1] < 600_000, "{peaks:?}");
    assert!(peaks[2] < 300_000 && peaks[3] < 300_000, "{peaks:?}");
    assert!(peaks[4] < peaks[5] + 100_000, "{peaks:?}");
}

/// The text of an answer.
fn text_of(api: &str, path: &str) -> (u16, String) {
    let r = http::send("GET", &format!("{api}/{path}"), &[("Accept-Encoding", "identity")], None).unwrap();
    let status = r.status().as_u16();
    let mut body = String::new();
    r.into_body().into_reader().read_to_string(&mut body).unwrap();
    (status, body)
}

/// The transaction log's entries in log order are written out as text as
/// they are read: they were held as maps, then made into a tree written
/// out as text beside it. The text is what the entries put in order by
/// their LSN (a tree, as before) give.
#[test]
fn transaction_log_entries_in_log_order_are_written_as_they_are_read() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    let db = server().1.registry.databases().next().unwrap().clone();
    let model = db.model();
    let cube = model.cube("C").unwrap();
    let spec = saltydb_core::model::ElementSpec::new;
    for round in 0..2 {
        let cells = (0..ELEMENTS)
            .flat_map(|i| ["m1", "m2"].map(|m| (i, m)))
            .map(|(i, m)| saltydb_core::CellWrite {
                coords: model.resolve(cube, &[spec(format!("Element number {i}")), spec(m.to_string())]).unwrap(),
                value: saltydb_core::CellValue::Number((i * 2 + round) as f64),
            })
            .collect();
        db.execute(vec![saltydb_core::Op::WriteCells { cube: "C".into(), cells }]).unwrap();
    }
    let entries = ELEMENTS * 4;
    let filter = "$filter=Cube eq 'C'";
    for query in [
        filter.to_string(),
        format!("{filter}&$select=Tuple,NewValue&$count=true&$skip=7&$top=9000"),
        format!("{filter}&$count=true&$top=0"),
    ] {
        let (status, text) = text_of(api, &format!("TransactionLogEntries?{query}"));
        assert_eq!(status, 200, "{text}");
        let (_, ordered) = text_of(api, &format!("TransactionLogEntries?{query}&$orderby=LSN"));
        assert_eq!(text, ordered, "{query}");
    }
    let (_, v) = json_of("GET", api, &format!("TransactionLogEntries?{filter}&$count=true&$top=2&$skip=1"), None);
    assert_eq!((&v["@odata.count"], v["value"].as_array().unwrap().len()), (&json!(entries), 2), "{v}");
    assert_eq!(
        (&v["value"][0]["Tuple"], &v["value"][0]["NewValue"]),
        (&json!(["Element number 0", "m2"]), &json!(0)),
        "{v}"
    );
    let (status, n) = text_of(api, &format!("TransactionLogEntries/$count?{filter}"));
    assert_eq!((status, n), (200, entries.to_string()));
    let ((status, bytes), peak) = least_peak(|| send("GET", api, &format!("TransactionLogEntries?{filter}"), None));
    assert_eq!(status, 200);
    let (_, ordered) = least_peak(|| send("GET", api, &format!("TransactionLogEntries?{filter}&$orderby=LSN"), None));
    println!(
        "{entries} log entries: {:.2} MB sent, peak {:.2} MB (put in order, as maps: {:.2} MB)",
        bytes as f64 / MB,
        peak as f64 / MB,
        ordered as f64 / MB
    );
    assert!(peak < 2 * bytes && peak < ordered / 3, "{peak} bytes held to send {bytes} (as maps: {ordered})");
}

/// A query's result sent from one node to another is written onto the
/// connection column by column and read back into columns: neither end
/// holds a structure a cell or the whole message as bytes (peak memory
/// #7, #29). It was a copy of about 120 bytes a cell on each end, and the
/// whole frame on each end beside it.
#[test]
fn a_result_sent_to_another_node_is_held_as_its_columns() {
    use saltydb_core::mdx::{CellResult, Cells, CellsetResult};
    use saltydb_core::CellValue;
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = saltydb_core::DatabaseConfig::in_dir("Wire", dir.path().join("data"));
    cfg.storage.sync_mode = saltydb_core::config::SyncMode::Never;
    let db = saltydb_core::Database::open(cfg).unwrap();
    let model = db.model();
    const N: u32 = 1_000_000;
    let result = || CellsetResult {
        database: None,
        cube: "C".into(),
        axes: Vec::new(),
        cells: (0..N)
            .map(|i| CellResult {
                value: CellValue::Number(f64::from(i) * 1.5),
                is_null: false,
                coords: Some(vec![i % 5000, i / 5000, 7].into()),
                consolidated: false,
                calculated: false,
                rule_derived: false,
                picklist: None,
                format_string: "#,##0.00".into(),
                hidden: false,
                restricted: false,
                annotated: false,
            })
            .collect::<Cells>(),
        cell_properties: None,
        flags_pending: false,
    };
    let columns = result().cells.bytes();
    let (back, peak) = least_peak(|| {
        let r = result();
        let before = LIVE.load(Ordering::Relaxed);
        let back = saltydb_server::cluster::send_cellset(r, &model).unwrap();
        (back, before)
    });
    let (back, _) = back;
    assert_eq!(back.cells.len(), N as usize);
    assert_eq!(back.cells.coords(4321), Some(&[4321, 0, 7][..]));
    assert_eq!(back.cells.value(N as usize - 1), Some(CellValue::Number(f64::from(N - 1) * 1.5)));
    // (The peak counts the result made to be sent too: the columns once
    // on each end, and what a column's growth holds for a moment.)
    let sent = peak.saturating_sub(columns);
    println!(
        "a result of {N} cells: columns {:.1} MB, peak over them while sent {:.1} MB",
        columns as f64 / MB,
        sent as f64 / MB
    );
    assert!(sent < 3 * columns, "{sent} bytes held to send {columns} bytes of columns");
}

/// A command too large for one consensus entry is cut into pieces as they
/// are proposed: what is held besides the command is a few pieces, not
/// its whole encoding (peak memory #23). A write of cells gains little:
/// its cells are written out as one block (`ops::cell_frame`), built for
/// a moment each time the command is, and that block is most of the peak.
#[test]
fn a_large_commands_pieces_are_held_a_few_at_a_time() {
    use saltydb_core::{CellValue, CellWrite, ElementType, Op};
    use saltydb_server::raft::{Cmd, PART_BYTES};
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    struct Count;
    impl std::io::Write for Count {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let command = |ops: Vec<Op>| Cmd { timestamp_us: 1, ops, shard: None, batch: Vec::new(), part: None, user: None };
    // (Peaks over what was held before: the command made counts, and what
    // writing it out takes by itself.)
    let measure = |what: &str, make: &dyn Fn() -> Cmd| -> (usize, usize) {
        let mut encoded = Vec::new();
        ciborium::into_writer(&make(), &mut encoded).unwrap();
        let encoded = encoded.len();
        let ((of, bytes), peak) = least_peak(|| {
            let pieces = make().into_pieces(PART_BYTES).expect("larger than a piece");
            let of = pieces.of();
            let bytes: usize = pieces.map(|p| p.part.unwrap().bytes.0.len()).sum();
            (of, bytes)
        });
        assert_eq!(bytes, encoded);
        let (_, written) = least_peak(|| ciborium::into_writer(&make(), &mut Count).unwrap());
        // As the pieces were held before: written out straight into all of
        // them at once, beside the command.
        struct Cut(Vec<Vec<u8>>);
        impl std::io::Write for Cut {
            fn write(&mut self, mut buf: &[u8]) -> std::io::Result<usize> {
                let n = buf.len();
                while !buf.is_empty() {
                    if self.0.last().is_none_or(|p| p.len() == PART_BYTES) {
                        self.0.push(Vec::with_capacity(PART_BYTES));
                    }
                    let piece = self.0.last_mut().unwrap();
                    let take = buf.len().min(PART_BYTES - piece.len());
                    piece.extend_from_slice(&buf[..take]);
                    buf = &buf[take..];
                }
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (_, whole) = least_peak(|| {
            let cmd = make();
            let mut cut = Cut(Vec::new());
            ciborium::into_writer(&cmd, &mut cut).unwrap();
            cut.0.len()
        });
        println!(
            "{what}: {:.1} MB in {of} pieces; peak {:.1} MB (written out alone {:.1} MB; all pieces held {:.1} MB)",
            encoded as f64 / MB,
            peak as f64 / MB,
            written as f64 / MB,
            whole as f64 / MB
        );
        assert!(peak < written + 4 * PART_BYTES + (1 << 20), "{what}: {peak} bytes held ({written} to write it out)");
        (peak, whole)
    };
    let elements = || {
        command(
            (0..300_000)
                .map(|i| Op::AddElement {
                    dimension: "Wide".into(),
                    hierarchy: String::new(),
                    name: format!("element number {i}"),
                    element_type: ElementType::Numeric,
                })
                .collect(),
        )
    };
    let (peak, whole) = measure("a model change", &elements);
    assert!(peak + (4 << 20) < whole, "{peak} bytes against {whole} with every piece held");
    let cells: Vec<CellWrite> = (0..1_000_000u32)
        .map(|i| CellWrite { coords: vec![i, i % 7, 3], value: CellValue::Number(f64::from(i)) })
        .collect();
    measure("a write of cells", &|| command(vec![Op::WriteCells { cube: "C".into(), cells: cells.clone() }]));
}

/// A write of cells is read update by update as its body comes: the whole
/// body was a tree of values first (15 to 20 times its text), held until
/// every cell was resolved.
#[test]
fn cell_updates_are_read_as_they_come() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    // (A cube of its own: the others' log entries are counted elsewhere.)
    let cube = json!({ "Name": "U", "Dimensions@odata.bind": ["Dimensions('D')", "Dimensions('M')"] });
    assert_eq!(send("POST", api, "Cubes", Some(cube)).0, 201);
    let updates: Vec<Value> = (0..ELEMENTS)
        .flat_map(|i| {
            ["m1", "m2"].map(|m| json!({ "Tuple": [format!("Element number {i}"), m], "Value": (i % 97) as f64 + 0.5 }))
        })
        .collect();
    let body = json!({ "Updates": updates }).to_string();
    let (_, tree) = least_peak(|| serde_json::from_slice::<Value>(body.as_bytes()).unwrap());
    let headers = [("Content-Type", "application/json")];
    let url = format!("{api}/Cubes('U')/{SCHEMA_ALIAS}.UpdateCells");
    let (status, peak) =
        least_peak(|| http::send("POST", &url, &headers, Some(body.as_bytes())).unwrap().status().as_u16());
    assert_eq!(status, 204);
    let (_, v) = json_of(
        "POST",
        api,
        "ExecuteMDX?$expand=Cells($select=Value)",
        Some(json!({ "MDX": "SELECT {[M].[M].[m2]} ON 0, {[D].[D].[Element number 98]} ON 1 FROM [U]" })),
    );
    assert_eq!(v["Cells"][0]["Value"], json!(1.5), "{v}");
    println!(
        "10,000 cell updates ({:.2} MB): peak {:.2} MB (the body as a tree: {:.2} MB)",
        body.len() as f64 / MB,
        peak as f64 / MB,
        tree as f64 / MB
    );
    assert!(peak < tree / 2, "{peak} bytes held to write cells whose body is a tree of {tree}");
}

/// A request's body that comes in several pieces is put together in a block
/// of the length the request states: grown as the pieces came, the block
/// was up to twice the body, and was held so while the request was answered.
#[test]
fn a_request_body_is_held_in_a_block_of_its_length() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    // (Not valid JSON: refused as soon as it is read, so what is held at
    // most is the body as it was received.)
    let body = vec![b'x'; 9 << 20];
    let headers = [("Content-Type", "application/json")];
    let url = format!("{api}/Cubes('C')/{SCHEMA_ALIAS}.UpdateCells");
    let started = std::time::Instant::now();
    let (status, peak) = least_peak(|| http::send("POST", &url, &headers, Some(&body)).unwrap().status().as_u16());
    assert_eq!(status, 400);
    println!(
        "a body of {:.2} MB: peak {:.2} MB, three requests in {:?}",
        body.len() as f64 / MB,
        peak as f64 / MB,
        started.elapsed()
    );
    assert!(peak < body.len() + body.len() / 8, "{peak} bytes held to receive a body of {}", body.len());
}

/// The cells of a box of a cellset with what they expand (`GetPartition`
/// with `$expand`) are rendered as they are sent: every cell of the box
/// was rendered into one tree before the first byte.
#[test]
fn a_partition_with_expansions_is_written_as_it_is_sent() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let api = served();
    let mdx = json!({ "MDX": "SELECT {[D].[D].Members} ON 0, {[M].[M].Members} ON 1 FROM [C]" });
    let (status, v) = json_of("POST", api, "ExecuteMDX", Some(mdx));
    assert_eq!(status, 201, "{v}");
    let id = v["ID"].as_str().unwrap().to_string();
    let cells = ELEMENTS * 2;
    let alias = saltydb_server::compat::SCHEMA_ALIAS;
    let expand = "$select=Ordinal,Value&$expand=Members($select=Name)";
    let path = format!("Cellsets('{id}')/{alias}.GetPartition(Begin=0,End={})?{expand}", cells - 1);
    let started = std::time::Instant::now();
    let ((status, bytes), peak) = least_peak(|| send("GET", api, &path, None));
    let took = started.elapsed();
    assert_eq!(status, 200);
    // The same cells as the cellset's own listing of them gives.
    let (_, v) = json_of("GET", api, &path, None);
    let (_, all) = json_of("GET", api, &format!("Cellsets('{id}')/Cells?{expand}"), None);
    assert_eq!(v["value"].as_array().unwrap().len(), cells);
    assert_eq!(v["value"], all["value"]);
    let names: Vec<&str> =
        v["value"][ELEMENTS + 7]["Members"].as_array().unwrap().iter().map(|m| m["Name"].as_str().unwrap()).collect();
    assert_eq!(names, ["m2", "Element number 7"]);
    // A box between two corners, in the order of the ordinals.
    let path = format!("Cellsets('{id}')/{alias}.GetPartition(Begin={},End={})?{expand}", ELEMENTS + 3, 2);
    let (_, v) = json_of("GET", api, &path, None);
    let ordinals: Vec<u64> = v["value"].as_array().unwrap().iter().map(|c| c["Ordinal"].as_u64().unwrap()).collect();
    assert_eq!(ordinals, [2, 3, ELEMENTS as u64 + 2, ELEMENTS as u64 + 3], "{v}");
    // What cannot be expanded is refused before anything is sent.
    let path = format!("Cellsets('{id}')/{alias}.GetPartition(Begin=0,End=9)?$expand=Nothing");
    assert_eq!(send("GET", api, &path, None).0, 400);
    println!(
        "a partition of {cells} cells with their members: {:.2} MB sent, peak {:.2} MB, three requests in {took:?}",
        bytes as f64 / MB,
        peak as f64 / MB
    );
    assert!(peak < bytes, "{peak} bytes held to send {bytes}");
}

/// A load of cells in a binary body holds its cells once while they are
/// written: the list made of the body is given up to the write as it is
/// applied (it was held beside it until the write was done).
#[test]
fn a_load_of_cells_holds_them_once() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    // (A server of its own: its large records are not for the other tests'
    // reads of the log.)
    let dir = tempfile::tempdir().unwrap();
    let served = testkit::serve_database("Load", dir.path(), |_| {});
    let api = &served.api();
    for (name, names) in [
        ("D", (0..ELEMENTS).map(|i| format!("Element number {i}")).collect::<Vec<_>>()),
        ("M", vec!["m1".to_string(), "m2".to_string()]),
        ("N", (0..100).map(|i| format!("n{i}")).collect()),
    ] {
        let elements: Vec<Value> = names.iter().map(|n| json!({ "Name": n })).collect();
        let body = json!({ "Name": name, "Hierarchies": [{ "Name": name, "Elements": elements }] });
        assert_eq!(send("POST", api, "Dimensions", Some(body)).0, 201);
    }
    let cube =
        json!({ "Name": "L", "Dimensions@odata.bind": ["Dimensions('D')", "Dimensions('M')", "Dimensions('N')"] });
    assert_eq!(send("POST", api, "Cubes", Some(cube)).0, 201);
    let cells = 400_000usize;
    let mut body = b"SDLC\x01".to_vec();
    body.extend(3u32.to_le_bytes());
    let names: [Vec<String>; 3] = [
        (0..ELEMENTS).map(|i| format!("Element number {i}")).collect(),
        vec!["m1".into(), "m2".into()],
        (0..100).map(|i| format!("n{i}")).collect(),
    ];
    for list in &names {
        body.extend((list.len() as u32).to_le_bytes());
        for name in list {
            body.extend((name.len() as u32).to_le_bytes());
            body.extend(name.as_bytes());
        }
    }
    body.extend((cells as u32).to_le_bytes());
    for i in 0..cells {
        for index in [i % ELEMENTS, i / ELEMENTS % 2, i / (ELEMENTS * 2)] {
            body.extend((index as u32).to_le_bytes());
        }
        body.push(0);
        body.extend((i as f64 + 0.5).to_le_bytes());
    }
    let headers = [("Content-Type", "application/octet-stream")];
    let url = format!("{api}/Cubes('L')/saltydb.LoadCells");
    let mut load = || {
        let started = std::time::Instant::now();
        let status = http::send("POST", &url, &headers, Some(&body)).unwrap().status().as_u16();
        (status, started.elapsed())
    };
    // The cells kept beside the write, as before, then given up.
    let given = saltydb_core::database::set_given_cells(usize::MAX);
    let ((status, kept_time), kept) = least_peak(&mut load);
    saltydb_core::database::set_given_cells(given);
    assert_eq!(status, 204);
    let ((status, time), peak) = least_peak(&mut load);
    assert_eq!(status, 204);
    let (_, v) = json_of(
        "POST",
        api,
        "ExecuteMDX?$expand=Cells($select=Value)",
        Some(
            json!({ "MDX": "SELECT {[M].[M].[m2]} ON 0, {[D].[D].[Element number 98]} ON 1 FROM [L] WHERE ([N].[N].[n39])" }),
        ),
    );
    assert_eq!(v["Cells"][0]["Value"], json!((39 * 2 * ELEMENTS + ELEMENTS + 98) as f64 + 0.5), "{v}");
    println!(
        "a load of {cells} cells ({:.2} MB): peak {:.2} MB in {time:?} (the list kept beside the write: {:.2} MB in {kept_time:?})",
        body.len() as f64 / MB,
        peak as f64 / MB,
        kept as f64 / MB
    );
    let list = cells * (std::mem::size_of::<saltydb_core::CellWrite>() + 12);
    assert!(peak + list / 2 < kept, "{peak} bytes held to load {cells} cells, {kept} with the list kept");
}
