//! OData JSON batch (`POST $batch`, OData 4.01 JSON format).
//!
//! Matches the reference server where the reference server has an opinion: JSON only (multipart is rejected
//! exactly like the reference server does), `id`/`method`/`url` are required, requests run in
//! order and processing continues after a failed request. As a documented
//! superset of the reference server (which rejects them), SalTyDB also supports the OData 4.01
//! features `dependsOn` (a request whose dependency failed gets `424`),
//! `$<id>` references to the `Location` of an earlier request, and
//! `atomicityGroup`: adjacent requests of a group run in one transaction and
//! either all succeed or none is applied.
//!
//! Requests that only read run in parallel: a stretch of consecutive reads
//! (`GET`s, MDX and view executions) with no dependencies between them is
//! spread over worker threads, and their responses keep the order of the
//! requests. A request that writes waits for the reads before it and runs
//! alone, so every request still sees the writes of those before it.
//!
//! How many threads the reads run on is the server's setting
//! (`Server.BatchParallelReads`, changed while running through
//! `ActiveConfiguration`); 1 runs every request after the one before it.
//! `Prefer: saltydb.batch=serial` or `=parallel` decides for one batch.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use saltydb_core::Database;
use serde_json::{json, Map, Value};

use crate::odata::percent_decode;
use crate::rest::{dispatch, Body, Reply, Request};

const METHODS: [&str; 5] = ["DELETE", "GET", "PATCH", "POST", "PUT"];

struct Sub<'a> {
    id: String,
    method: String,
    url: String,
    /// What the request reads: the bytes it has in what was received.
    body: Cow<'a, [u8]>,
    depends_on: Vec<String>,
    group: Option<String>,
    conditions: crate::rest::Conditions,
}

/// The requests of a batch read through a tree of the whole payload, their
/// bodies written out again: the way that says what is wrong with a batch.
fn owned_requests(body: &[u8], max_requests: usize) -> Result<Vec<Sub<'static>>, Reply> {
    let payload: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return Err(Reply::error(400, "248", format!("Invalid JSON: {e}"))),
    };
    let Some(requests) = payload.get("requests").and_then(Value::as_array) else {
        return Err(bad("A $batch request needs a 'requests' list."));
    };
    if requests.len() > max_requests {
        return Err(bad(format!("$batch request contains more than {max_requests} requests")));
    }
    let mut subs = Vec::with_capacity(requests.len());
    for r in requests {
        let (Some(id), Some(method), Some(url)) = (
            r.get("id").and_then(Value::as_str),
            r.get("method").and_then(Value::as_str),
            r.get("url").and_then(Value::as_str),
        ) else {
            return Err(bad("Each request of a $batch needs an id, a method and a url."));
        };
        let method = method.to_ascii_uppercase();
        if !METHODS.contains(&method.as_str()) {
            return Err(bad("The method of a request in a $batch is DELETE, GET, PATCH, POST or PUT."));
        }
        let body = match r.get("body") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::String(s)) => s.clone().into_bytes(),
            Some(v) => serde_json::to_vec(v).unwrap_or_default(),
        };
        let body = Cow::Owned(body);
        let Some((depends_on, group, conditions)) =
            written_beside(r.get("dependsOn"), r.get("atomicityGroup"), r.get("headers"))
        else {
            return Err(bad("'dependsOn' is a list of request ids."));
        };
        subs.push(Sub { id: id.to_string(), method, url: url.to_string(), body, depends_on, group, conditions });
    }
    Ok(subs)
}

/// What a request of a batch says beside its method, address and body: the
/// requests it depends on, its atomicity group and its conditions. `None`
/// where what it depends on is no list.
fn written_beside(
    depends_on: Option<&Value>,
    group: Option<&Value>,
    headers: Option<&Value>,
) -> Option<(Vec<String>, Option<String>, crate::rest::Conditions)> {
    let depends_on = match depends_on {
        None => Vec::new(),
        Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
        Some(_) => return None,
    };
    let header = |name: &str| {
        let headers = headers?.as_object()?;
        headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).and_then(|(_, v)| v.as_str()).map(String::from)
    };
    let conditions = crate::rest::Conditions {
        if_match: header("If-Match"),
        if_none_match: header("If-None-Match"),
        plain: false,
        unacceptable: false,
    };
    Some((depends_on, group.and_then(Value::as_str).map(String::from), conditions))
}

/// A request of a batch as it is written, its body the bytes it stands in.
#[derive(serde::Deserialize)]
struct Written<'a> {
    #[serde(borrow)]
    id: Cow<'a, str>,
    #[serde(borrow)]
    method: Cow<'a, str>,
    #[serde(borrow)]
    url: Cow<'a, str>,
    #[serde(borrow, default)]
    body: Option<&'a serde_json::value::RawValue>,
    #[serde(default, rename = "dependsOn", deserialize_with = "present")]
    depends_on: Option<Value>,
    #[serde(default, rename = "atomicityGroup")]
    group: Option<Value>,
    #[serde(default)]
    headers: Option<Value>,
}

#[derive(serde::Deserialize)]
struct WrittenBatch<'a> {
    #[serde(borrow)]
    requests: Vec<Written<'a>>,
}

/// (A `null` is something written: told apart from nothing.)
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    <Value as serde::Deserialize>::deserialize(d).map(Some)
}

/// The requests of a well-formed batch, each body the bytes it has in what
/// was received. (The payload was read into a tree, held until the batch
/// ended, and each body written out of it again for its request to read:
/// a batch of cell updates held fifteen to twenty times its bytes so.)
/// `None` for anything else: a payload that is no JSON, a request that
/// lacks a part or has one twice, a body its request could not read. Those
/// are read the way they were, which refuses them with the same words
/// before any request is run.
fn borrowed_requests(body: &[u8], max_requests: usize) -> Option<Vec<Sub<'_>>> {
    let batch: WrittenBatch<'_> = serde_json::from_slice(body).ok()?;
    if batch.requests.len() > max_requests {
        return None;
    }
    let mut subs = Vec::with_capacity(batch.requests.len());
    for r in batch.requests {
        let method = r.method.to_ascii_uppercase();
        if !METHODS.contains(&method.as_str()) {
            return None;
        }
        let body: Cow<'_, [u8]> = match r.body {
            None => Cow::Borrowed(&[][..]),
            Some(raw) if raw.get().starts_with('"') => {
                Cow::Owned(serde_json::from_str::<String>(raw.get()).ok()?.into_bytes())
            }
            Some(raw) => {
                // (Read once here and let go of, so that a body its request
                // could not read refuses the batch before anything is run,
                // as it did: a number past what one holds, a nesting too
                // deep.)
                if raw.get() == "null" {
                    Cow::Borrowed(&[][..])
                } else {
                    serde_json::from_str::<Value>(raw.get()).ok()?;
                    Cow::Borrowed(raw.get().as_bytes())
                }
            }
        };
        let (depends_on, group, conditions) =
            written_beside(r.depends_on.as_ref(), r.group.as_ref(), r.headers.as_ref())?;
        subs.push(Sub { id: r.id.into_owned(), method, url: r.url.into_owned(), body, depends_on, group, conditions });
    }
    Some(subs)
}

fn bad(msg: impl Into<String>) -> Reply {
    Reply::error(400, "278", msg)
}

/// What the streamed parts of one `$batch` may still hold, in bytes
/// (security M7: each part is held whole until the batch is answered).
pub(crate) struct Budget(std::sync::atomic::AtomicUsize);

/// Bytes written against a batch's budget.
struct Budgeted<'a> {
    bytes: Vec<u8>,
    budget: &'a Budget,
}

impl std::io::Write for Budgeted<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use std::sync::atomic::Ordering;
        let mut left = self.budget.0.load(Ordering::Relaxed);
        loop {
            let Some(rest) = left.checked_sub(buf.len()) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::OutOfMemory,
                    "the batch's responses are too large",
                ));
            };
            match self.budget.0.compare_exchange_weak(left, rest, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(now) => left = now,
            }
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Executes a `$batch` request. `service_roots` are the absolute path
/// prefixes (e.g. `/api/v1/`, `/Plan/api/v1/`) that address this database.
pub fn execute(
    db: &Arc<Database>,
    svc: &crate::rest::Services,
    content_type: Option<&str>,
    body: &[u8],
    service_roots: &[String],
    max_requests: usize,
) -> Reply {
    let is_json = content_type.is_some_and(|c| c.trim_start().to_ascii_lowercase().starts_with("application/json"));
    if !is_json {
        return bad("A $batch request is sent as JSON (application/json).");
    }
    // The requests with their bodies as they stand in what was received;
    // whatever is not plainly well formed is read the way that says what is
    // wrong with it.
    let subs: Vec<Sub<'_>> = match borrowed_requests(body, max_requests) {
        Some(subs) => subs,
        None => match owned_requests(body, max_requests) {
            Ok(subs) => subs,
            Err(refused) => return refused,
        },
    };
    // Requests of one atomicity group must be adjacent (OData 4.01).
    let mut closed = std::collections::HashSet::new();
    for w in subs.windows(2) {
        if let Some(g) = &w[0].group {
            if w[1].group.as_ref() != Some(g) {
                closed.insert(g.clone());
            }
        }
        if let Some(g) = &w[1].group {
            if closed.contains(g) {
                return bad(format!("requests of atomicity group '{g}' must be adjacent"));
            }
        }
    }
    // Dependencies must point backwards.
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for s in &subs {
        for d in &s.depends_on {
            if !seen.contains(d.as_str()) && s.group.as_deref() != Some(d) {
                return bad(format!(
                    "request '{}' depends on '{d}', which is not an earlier request or atomicity group",
                    s.id
                ));
            }
        }
        seen.insert(&s.id);
        if let Some(g) = &s.group {
            seen.insert(g);
        }
    }

    let setting = svc.batch_readers.load(std::sync::atomic::Ordering::Relaxed).clamp(1, MAX_READERS);
    let readers = match svc.batch_parallel {
        Some(false) => 1,
        // Asked for on a server set to serial: the default number.
        Some(true) if setting == 1 => DEFAULT_READERS,
        _ => setting,
    };
    let mut outcomes: HashMap<String, (u16, Option<String>)> = HashMap::new();
    let mut responses: Vec<(Value, Option<Streamed>)> = Vec::with_capacity(subs.len());
    let mut i = 0;
    let budget = Budget(std::sync::atomic::AtomicUsize::new(match svc.config.server.max_batch_response_mb {
        0 => usize::MAX,
        mb => mb << 20,
    }));
    while i < subs.len() {
        match subs[i].group.clone() {
            None => {
                // A stretch of independent reads runs in parallel.
                let end = i + subs[i..].iter().take_while(|s| s.group.is_none() && independent_read(s)).count();
                if end > i + 1 && readers > 1 {
                    let replies = run_reads(db, svc, &subs[i..end], service_roots, &outcomes, readers, &budget);
                    for (sub, reply) in subs[i..end].iter().zip(&replies) {
                        record(&mut outcomes, &sub.id, reply);
                        responses.push(response_json(sub, reply));
                    }
                    i = end;
                    continue;
                }
                let sub = &subs[i];
                let reply = match failed_dependency(sub, &outcomes) {
                    Some(r) => r,
                    None => run(&mut db.clone(), svc, sub, service_roots, &outcomes, &budget),
                };
                record(&mut outcomes, &sub.id, &reply);
                responses.push(response_json(sub, &reply));
                i += 1;
            }
            Some(g) => {
                let end = subs[i..].iter().position(|s| s.group.as_ref() != Some(&g)).map_or(subs.len(), |p| i + p);
                let group = &subs[i..end];
                let replies = run_group(db, svc, group, service_roots, &outcomes, &budget);
                let group_status = replies.iter().map(|r| r.status).max().unwrap_or(200);
                for (sub, reply) in group.iter().zip(&replies) {
                    record(&mut outcomes, &sub.id, reply);
                    responses.push(response_json(sub, reply));
                }
                outcomes.insert(g, (if group_status >= 400 { group_status } else { 200 }, None));
                i = end;
            }
        }
    }
    // Small bodies: one value, as ever.
    if responses.iter().all(|(_, streamed)| streamed.is_none()) {
        let responses: Vec<Value> = responses.into_iter().map(|(head, _)| head).collect();
        return Reply::json(200, json!({ "responses": responses }));
    }
    // Large (streamed) bodies were produced as bytes by the requests that
    // read them: they are written into the answer as they are, not parsed
    // into values and written out again.
    Reply::new(
        200,
        Body::Stream(Arc::new(move |w| {
            w.write_all(b"{\"responses\":[")?;
            for (i, (head, streamed)) in responses.iter().enumerate() {
                if i > 0 {
                    w.write_all(b",")?;
                }
                let mut head = serde_json::to_vec(head).map_err(std::io::Error::other)?;
                match streamed {
                    None => w.write_all(&head)?,
                    Some(body) => {
                        // `{...}` becomes `{...,"body":<bytes>}`.
                        head.pop();
                        w.write_all(&head)?;
                        w.write_all(b",\"body\":")?;
                        body(w)?;
                        w.write_all(b"}")?;
                    }
                }
            }
            w.write_all(b"]}")
        })),
    )
}

/// A body kept as the bytes it was produced as.
type Streamed = Arc<dyn Fn(&mut dyn std::io::Write) -> std::io::Result<()> + Send + Sync>;

/// Whether a request only reads and stands on its own: no dependencies, no
/// reference to an earlier request, and a `GET` or the execution of a
/// query (which stores a cellset but changes no data).
fn independent_read(sub: &Sub) -> bool {
    if !sub.depends_on.is_empty() {
        return false;
    }
    let path = sub.url.split('?').next().unwrap_or_default();
    if path.starts_with('$') && !path.to_ascii_lowercase().starts_with("$metadata") {
        return false;
    }
    let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
    match sub.method.as_str() {
        "GET" => !last.starts_with("_async"),
        "POST" => {
            matches!(last.as_str(), "executemdx" | "executemdxsetexpression")
                || crate::compat::unqualify(&last).is_some_and(|f| matches!(f.as_str(), "execute" | "sublist()"))
        }
        _ => false,
    }
}

/// Worker threads one batch reads with unless set otherwise, and the most
/// that can be set.
pub const DEFAULT_READERS: usize = 8;
pub const MAX_READERS: usize = 64;

/// Runs independent reads on worker threads; the replies are in the order
/// of the requests. The workers carry the batch's cancellation token.
fn run_reads(
    db: &Arc<Database>,
    svc: &crate::rest::Services,
    reads: &[Sub],
    roots: &[String],
    outcomes: &HashMap<String, (u16, Option<String>)>,
    readers: usize,
    budget: &Budget,
) -> Vec<Reply> {
    let workers = saltydb_core::numa::cores().min(readers).min(reads.len());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<parking_lot::Mutex<Option<Reply>>> = reads.iter().map(|_| parking_lot::Mutex::new(None)).collect();
    // (The readers are parts of the batch's work: `par::spawn_thread` carries
    // its token and the rest, see `saltydb_core::context`.)
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let (next, slots) = (&next, &slots);
            saltydb_core::par::spawn_thread(scope, move || loop {
                let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(sub) = reads.get(at) else { break };
                let reply = run(&mut db.clone(), svc, sub, roots, outcomes, budget);
                *slots[at].lock() = Some(reply);
            });
        }
    });
    slots
        .into_iter()
        .map(|s| s.into_inner().unwrap_or_else(|| Reply::error(500, "500", "the request did not run")))
        .collect()
}

fn record(outcomes: &mut HashMap<String, (u16, Option<String>)>, id: &str, reply: &Reply) {
    let location = reply.headers.iter().find(|(k, _)| *k == "Location").map(|(_, v)| v.clone());
    outcomes.insert(id.to_string(), (reply.status, location));
}

fn failed_dependency(sub: &Sub, outcomes: &HashMap<String, (u16, Option<String>)>) -> Option<Reply> {
    sub.depends_on
        .iter()
        .find(|d| outcomes.get(*d).is_some_and(|(s, _)| *s >= 400))
        .map(|d| Reply::error(424, "424", format!("Not run: request '{d}', which this one depends on, failed.")))
}

/// Runs an atomicity group in one transaction: all or nothing.
fn run_group(
    db: &Arc<Database>,
    svc: &crate::rest::Services,
    group: &[Sub],
    roots: &[String],
    outcomes: &HashMap<String, (u16, Option<String>)>,
    budget: &Budget,
) -> Vec<Reply> {
    if let Some(dep) = group.iter().find_map(|s| failed_dependency(s, outcomes)) {
        let msg = match &dep.body {
            Body::Json(v) => {
                v["error"]["message"].as_str().unwrap_or("A request this one depends on failed.").to_string()
            }
            _ => "A request this one depends on failed.".into(),
        };
        return group.iter().map(|_| Reply::error(424, "424", msg.clone())).collect();
    }
    let mut txn = db.begin();
    let mut replies: Vec<Reply> = Vec::with_capacity(group.len());
    let mut local = outcomes.clone();
    for sub in group {
        let reply = run(&mut txn, svc, sub, roots, &local, budget);
        record(&mut local, &sub.id, &reply);
        let failed = reply.status >= 400;
        replies.push(reply);
        if failed {
            break;
        }
    }
    let failed_at = replies.iter().position(|r| r.status >= 400);
    match failed_at {
        Some(at) => {
            drop(txn); // rollback
            let group_name = group[0].group.clone().unwrap_or_default();
            let failed_id = group[at].id.clone();
            let error = replies.swap_remove(at);
            group
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    if i == at {
                        Reply { headers: error.headers.clone(), ..Reply::new(error.status, clone_body(&error.body)) }
                    } else {
                        Reply::error(
                            424,
                            "424",
                            format!("Not run: request '{failed_id}' of atomicity group '{group_name}' failed."),
                        )
                    }
                })
                .collect()
        }
        None => match txn.commit() {
            Ok(_) => replies,
            Err(e) => {
                let r = Reply::from(e);
                group.iter().map(|_| Reply::new(r.status, clone_body(&r.body))).collect()
            }
        },
    }
}

fn clone_body(b: &Body) -> Body {
    match b {
        Body::Json(v) => Body::Json(v.clone()),
        Body::Text(t) => Body::Text(t.clone()),
        Body::Xml(x) => Body::Xml(x.clone()),
        Body::Bytes(b) => Body::Bytes(b.clone()),
        Body::Empty => Body::Empty,
        Body::Stream(f) => Body::Stream(f.clone()),
    }
}

/// Resolves a sub-request URL to (resource path, query) relative to the
/// service root.
fn resolve_url(
    url: &str,
    roots: &[String],
    outcomes: &HashMap<String, (u16, Option<String>)>,
) -> Result<(String, Option<String>), Reply> {
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q.to_string())),
        None => (url.to_string(), None),
    };
    let mut path = path;
    // `$<id>` refers to the Location of an earlier request.
    if let Some(rest) = path.strip_prefix('$') {
        let (id, tail) = rest.split_once('/').map_or((rest, ""), |(a, b)| (a, b));
        if id != "metadata" && id != "batch" {
            let Some((_, Some(loc))) = outcomes.get(id) else {
                return Err(bad(format!("'${id}' does not reference an earlier request with a Location")));
            };
            let loc = loc.trim_start_matches("../");
            path = if tail.is_empty() { loc.to_string() } else { format!("{loc}/{tail}") };
        }
    }
    // Like the reference server, full URLs are not resolved.
    if let Some((scheme, _)) = path.split_once("://") {
        return Err(Reply::error(404, "278", format!("'{scheme}' is not a resource of this service.")));
    }
    if path.starts_with('/') {
        let lower = path.to_ascii_lowercase();
        match roots.iter().find(|r| lower.starts_with(&r.to_ascii_lowercase())) {
            Some(r) => path = path[r.len()..].to_string(),
            None => {
                let first = path.trim_start_matches('/').split(['/', ':']).next().unwrap_or_default().to_string();
                return Err(Reply::error(404, "278", format!("'{first}' is not a resource of this service.")));
            }
        }
    }
    let decoded = percent_decode(&path, false).map_err(|e| bad(e.to_string()))?;
    Ok((decoded, query))
}

/// Most requests a batch in a batch may hold.
const MAX_NESTED_REQUESTS: usize = 1000;

fn run(
    backend: &mut dyn crate::rest::Backend,
    svc: &crate::rest::Services,
    sub: &Sub,
    roots: &[String],
    outcomes: &HashMap<String, (u16, Option<String>)>,
    budget: &Budget,
) -> Reply {
    let (path, query) = match resolve_url(&sub.url, roots, outcomes) {
        Ok(v) => v,
        Err(r) => return r,
    };
    // A batch in a batch is run, as on the reference server (one level down
    // at most: deeper is refused).
    if path.trim_matches('/').eq_ignore_ascii_case("$batch") {
        thread_local! {
            static NESTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        let Some(db) = backend.database().cloned() else { return bad("$batch requests cannot be nested here") };
        if NESTED.with(|n| n.replace(true)) {
            return bad("$batch requests are nested one level at most");
        }
        let reply = execute(&db, svc, Some("application/json"), &sub.body, roots, MAX_NESTED_REQUESTS);
        NESTED.with(|n| n.set(false));
        // (Its requests are run; its own answer is its status alone, as there.)
        let mut answer = Reply::no_content();
        answer.status = reply.status;
        return answer;
    }
    let mut reply = dispatch(
        backend,
        svc,
        &Request {
            method: &sub.method,
            path: &path,
            query: query.as_deref(),
            body: &sub.body,
            upload: None,
            conditions: sub.conditions.clone(),
        },
    );
    // A streamed body is produced here, by the thread that read it (reads
    // run in parallel), and kept as bytes.
    if let Body::Stream(produce) = &reply.body {
        let mut bytes = Budgeted { bytes: Vec::new(), budget };
        let produced = produce(&mut bytes);
        let bytes = bytes.bytes;
        if produced.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::OutOfMemory) {
            return Reply::error(
                500,
                "88",
                "the responses of this $batch would hold more than Server.MaxBatchResponseMb: ask for less in each, or send fewer at once",
            );
        }
        reply.body = match produced {
            Ok(()) => {
                let bytes = Arc::new(bytes);
                Body::Stream(Arc::new(move |w| w.write_all(&bytes)))
            }
            // A body that could not be produced (the request was
            // cancelled, a node is gone, memory ran out) is that failure,
            // not an answer of nothing with the status of a success.
            Err(e) => return Reply::error(500, "278", format!("the response could not be produced: {e}")),
        };
    }
    reply
}

/// `{"id", "status", "headers"?, "body"?}` as the reference server returns it;
/// a streamed body is returned beside it, to be written as it is.
fn response_json(sub: &Sub, reply: &Reply) -> (Value, Option<Streamed>) {
    let mut m = Map::new();
    m.insert("id".into(), sub.id.clone().into());
    if let Some(g) = &sub.group {
        m.insert("atomicityGroup".into(), g.clone().into());
    }
    m.insert("status".into(), reply.status.into());
    let mut headers = Map::new();
    // The reference server states the content type for errors and non-JSON results only.
    match (&reply.body, reply.content_type()) {
        // (A batch in a batch answers with its status alone.)
        (Body::Empty, _) if sub.url.trim_matches('/').eq_ignore_ascii_case("$batch") => {}
        (Body::Empty, _) => {
            headers.insert("content-type".into(), "text/plain".into());
        }
        (Body::Json(_), Some(ct)) if reply.status >= 400 => {
            headers.insert("content-type".into(), ct.into());
        }
        (Body::Text(_) | Body::Xml(_), Some(ct)) => {
            headers.insert("content-type".into(), ct.into());
        }
        _ => {}
    }
    for (k, v) in &reply.headers {
        headers.insert(k.to_ascii_lowercase(), v.clone().into());
    }
    if !headers.is_empty() {
        m.insert("headers".into(), Value::Object(headers));
    }
    let mut streamed = None;
    match &reply.body {
        Body::Json(v) => {
            m.insert("body".into(), v.clone());
        }
        Body::Text(t) | Body::Xml(t) => {
            m.insert("body".into(), t.clone().into());
        }
        Body::Bytes(b) => {
            m.insert("body".into(), String::from_utf8_lossy(b).to_string().into());
        }
        Body::Stream(produce) => streamed = Some(produce.clone()),
        Body::Empty => {}
    }
    (Value::Object(m), streamed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn the_parts_of_a_batch_share_one_budget() {
        let budget = Budget(std::sync::atomic::AtomicUsize::new(10));
        let mut a = Budgeted { bytes: Vec::new(), budget: &budget };
        let mut b = Budgeted { bytes: Vec::new(), budget: &budget };
        a.write_all(b"123456").unwrap();
        b.write_all(b"1234").unwrap();
        let e = b.write_all(b"5").unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::OutOfMemory);
        assert_eq!((a.bytes.len(), b.bytes.len()), (6, 4));
    }
}

#[cfg(test)]
mod intake_tests {
    use super::*;

    /// A well-formed batch is read with each body the bytes it has in what
    /// was received (a string's its text), and comes to the requests the
    /// tree of the whole payload gives.
    #[test]
    fn bodies_of_a_batch_are_the_bytes_received() {
        let text = r#"{"requests": [
            {"id": "1", "method": "post", "url": "Cubes('c')/tm1.Update", "body": { "Cells" : [ {"Tuple@odata.bind": ["a"]} ], "Value": 1.50 },
             "headers": {"if-match": "*", "IF-NONE-MATCH": "x"}, "atomicityGroup": "g", "extra": [1, 2]},
            {"id": "2", "method": "GET", "url": "Cubes", "dependsOn": ["g", 7, "1"], "atomicityGroup": 5, "headers": [1]},
            {"id": "3", "method": "Put", "url": "Contents('a')", "body": "line \"one\"\né"},
            {"id": "4", "method": "DELETE", "url": "Cubes('c')", "body": null},
            {"id": "5", "method": "PATCH", "url": "Cubes('c')", "body": [1, 2e3, "x"]}
        ], "other": true}"#;
        let got = borrowed_requests(text.as_bytes(), 10).expect("well formed");
        let old = owned_requests(text.as_bytes(), 10).ok().expect("well formed");
        assert_eq!(got.len(), 5);
        for (a, b) in got.iter().zip(&old) {
            assert_eq!(
                (&a.id, &a.method, &a.url, &a.depends_on, &a.group),
                (&b.id, &b.method, &b.url, &b.depends_on, &b.group)
            );
            assert_eq!(
                (&a.conditions.if_match, &a.conditions.if_none_match),
                (&b.conditions.if_match, &b.conditions.if_none_match)
            );
            // What the request reads comes to the same.
            match serde_json::from_slice::<Value>(&b.body) {
                Ok(v) if a.id != "3" => assert_eq!(serde_json::from_slice::<Value>(&a.body).unwrap(), v),
                _ => assert_eq!(a.body, b.body),
            }
        }
        assert_eq!(got[0].method, "POST");
        assert_eq!(got[0].conditions.if_match.as_deref(), Some("*"));
        assert_eq!(got[1].depends_on, ["g", "1"]);
        assert_eq!(got[2].body.as_ref(), "line \"one\"\n\u{e9}".as_bytes());
        assert!(got[3].body.is_empty() && got[1].body.is_empty());
        // As written, where written: not a copy.
        assert_eq!(got[0].body.as_ref(), br#"{ "Cells" : [ {"Tuple@odata.bind": ["a"]} ], "Value": 1.50 }"#);
        let within = |b: &[u8]| text.as_bytes().as_ptr_range().contains(&b.as_ptr());
        assert!(within(&got[0].body) && within(&got[4].body));
        assert!(matches!(got[0].body, Cow::Borrowed(_)) && matches!(old[0].body, Cow::Owned(_)));
    }

    /// Anything else is left to the way that says what is wrong with it,
    /// before a request is run: a batch that is refused, and one whose
    /// body a request could not read.
    #[test]
    fn a_batch_not_plainly_well_formed_is_read_through_its_tree() {
        let deep = format!(
            r#"{{"requests": [{{"id": "1", "method": "POST", "url": "u", "body": {}1{}}}]}}"#,
            "[".repeat(200),
            "]".repeat(200)
        );
        let refused = [
            "not json",
            r#"{"requests": [{"id": "1", "method": "GET", "url": "u"}"#,
            r#"[1]"#,
            r#"{"other": 1}"#,
            r#"{"requests": {"id": "1"}}"#,
            r#"{"requests": [{"method": "GET", "url": "u"}]}"#,
            r#"{"requests": [{"id": 1, "method": "GET", "url": "u"}]}"#,
            r#"{"requests": [{"id": "1", "method": "TRACE", "url": "u"}]}"#,
            r#"{"requests": [{"id": "1", "method": "GET", "url": "u", "dependsOn": null}]}"#,
            r#"{"requests": [{"id": "1", "method": "GET", "url": "u", "dependsOn": "1"}]}"#,
            r#"{"requests": [{"id": "1", "method": "GET", "url": "u"}, {"id": "2", "method": "GET", "url": "u"}, {"id": "3", "method": "GET", "url": "u"}]}"#,
            r#"{"requests": [{"id": "1", "method": "POST", "url": "u", "body": {"Value": 1e999}}]}"#,
            deep.as_str(),
        ];
        for text in refused {
            assert!(borrowed_requests(text.as_bytes(), 2).is_none(), "{text}");
            assert!(owned_requests(text.as_bytes(), 2).is_err(), "{text}");
        }
        // Read through its tree and run: a part written twice (the last counts).
        let twice = r#"{"requests": [{"id": "1", "method": "GET", "url": "a", "url": "b"}], "requests": [{"id": "2", "method": "GET", "url": "c", "id": "3"}]}"#;
        assert!(borrowed_requests(twice.as_bytes(), 2).is_none());
        let old = owned_requests(twice.as_bytes(), 2).ok().unwrap();
        assert_eq!((old.len(), old[0].id.as_str(), old[0].url.as_str()), (1, "3", "c"));
    }
}

#[cfg(test)]
mod intake_random_tests {
    use super::*;

    /// Whatever a batch's text is: where its bodies are taken as the bytes
    /// received, the tree of the whole payload gives the same requests, and
    /// reads the same from each body. (Texts made from a batch by random
    /// changes: parts dropped, doubled, moved, characters put in.)
    #[test]
    fn bodies_taken_as_received_are_what_the_tree_gives() {
        let seed_text = r#"{"requests":[{"id":"1","method":"post","url":"Cubes('c')/tm1.Update","body":{"Cells":[{"Tuple@odata.bind":["a"]}],"Value":1.50,"n":null},"headers":{"If-Match":"*"},"atomicityGroup":"g","dependsOn":[]},{"id":"2","method":"GET","url":"Cubes","dependsOn":["g","1"],"body":"te\"xté"},{"id":"3","method":"PATCH","url":"u","body":[1,-2e3,true,{"a":{"b":[]}}]},{"id":"4","method":"DELETE","url":"u","body":null}]}"#;
        let pieces = [
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"",
            "\"id\"",
            "\"body\"",
            "\"method\"",
            "\"url\"",
            "\"requests\"",
            "\"dependsOn\"",
            "\"atomicityGroup\"",
            "\"headers\"",
            "null",
            "true",
            "1",
            "1e999",
            "-0",
            "0.5",
            "\"GET\"",
            "\"x\"",
            " ",
            "\n",
            "\\",
            "\\u00e9",
            "\u{e9}",
            "[[[[",
            "{\"a\":1}",
            "\"If-None-Match\"",
        ];
        let mut seed = 0x5EED_BA7C_4000_0001u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n.max(1) as u64) as usize
        };
        let (mut taken, mut refused_both, mut tree_only) = (0, 0, 0);
        for round in 0..30_000 {
            let mut text = seed_text.to_string();
            for _ in 0..(round % 4) {
                let at =
                    |text: &str, i: usize| (0..=i.min(text.len())).rev().find(|i| text.is_char_boundary(*i)).unwrap();
                let (a, b) = (next(text.len() + 1), next(text.len() + 1));
                let (a, b) = (at(&text, a.min(b)), at(&text, a.max(b)));
                match next(4) {
                    0 => text.insert_str(a, pieces[next(pieces.len())]),
                    1 if b - a < 40 => text.replace_range(a..b, ""),
                    2 if b - a < 60 => {
                        let part = text[a..b].to_string();
                        text.insert_str(a, &part);
                    }
                    _ => text.replace_range(a..at(&text, a + 1), pieces[next(pieces.len())]),
                }
            }
            let old = owned_requests(text.as_bytes(), 6);
            match (borrowed_requests(text.as_bytes(), 6), old) {
                (Some(new), Ok(old)) => {
                    taken += 1;
                    assert_eq!(new.len(), old.len(), "{text}");
                    for (a, b) in new.iter().zip(&old) {
                        assert_eq!(
                            (
                                &a.id,
                                &a.method,
                                &a.url,
                                &a.depends_on,
                                &a.group,
                                &a.conditions.if_match,
                                &a.conditions.if_none_match
                            ),
                            (
                                &b.id,
                                &b.method,
                                &b.url,
                                &b.depends_on,
                                &b.group,
                                &b.conditions.if_match,
                                &b.conditions.if_none_match
                            ),
                            "{text}"
                        );
                        match (serde_json::from_slice::<Value>(&a.body), serde_json::from_slice::<Value>(&b.body)) {
                            (Ok(x), Ok(y)) => assert_eq!(x, y, "{text}"),
                            _ => assert_eq!(a.body, b.body, "{text}"),
                        }
                    }
                }
                (Some(_), Err(_)) => panic!("taken as received what the tree refuses: {text}"),
                (None, Ok(_)) => tree_only += 1,
                (None, Err(_)) => refused_both += 1,
            }
        }
        // (Each way was gone often: the test looks at what it says it does.)
        assert!(taken > 3_000 && refused_both > 3_000 && tree_only > 0, "{taken} {refused_both} {tree_only}");
    }
}
