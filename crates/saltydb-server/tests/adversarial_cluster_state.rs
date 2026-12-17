//! Adversarial tests of what a cluster's nodes keep and answer: reads from
//! copies before and after writes, rule changes, dimension changes and cube
//! moves (never a stale answer once the change is there); every node
//! answering the same, cell by cell, once writers are done; damaged files
//! of a stopped node (refused or repaired from the others, never served);
//! consensus messages that come late, twice or from an old term; garbage on
//! the peer port; and the logged changes of every node in one order.
//! Every test bounds its running time.

use saltydb_core::name_prefix;
use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use saltydb_server::compat::SCHEMA_ALIAS;

use saltydb_server::testkit::http::{self, Answered};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use saltydb_core::config::SyncMode;
use saltydb_server::config::DatabaseConfig;
use saltydb_server::config::{ClusterConfig, ClusterNode, Config};
use saltydb_server::{router, Registry};
use serde_json::{json, Value};

/// Clusters take turns, two at a time at most: more side by side on one
/// machine starve each other's consensus timers into elections.
static TURNS: (std::sync::Mutex<usize>, std::sync::Condvar) = (std::sync::Mutex::new(0), std::sync::Condvar::new());

struct Turn;

fn turn() -> Turn {
    let (m, c) = &TURNS;
    let mut n = m.lock().unwrap_or_else(|e| e.into_inner());
    while *n >= 2 {
        n = c.wait(n).unwrap_or_else(|e| e.into_inner());
    }
    *n += 1;
    Turn
}

impl Drop for Turn {
    fn drop(&mut self) {
        let (m, c) = &TURNS;
        *m.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        c.notify_all();
    }
}

use saltydb_server::testkit::free_port;

/// The clusters' secret: this process's own.
fn secret() -> &'static str {
    saltydb_server::testkit::cluster_secret()
}
const IDS: [&str; 4] = ["a", "b", "c", "d"];
const DB: &str = "SalTyDB";

struct Node {
    registry: Arc<Registry>,
    http: String,
    server: tokio::task::JoinHandle<()>,
    agent: ureq::Agent,
}

struct Cluster {
    rt: tokio::runtime::Runtime,
    peer_ports: Vec<u16>,
    http_ports: Vec<u16>,
    replicas: u32,
    /// Entries after which a group builds a snapshot (0: by size, never
    /// in a test).
    snapshot_every: u64,
}

impl Cluster {
    fn new(nodes: usize, replicas: u32) -> Cluster {
        Cluster {
            replicas,
            snapshot_every: 0,
            rt: tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap(),
            peer_ports: (0..nodes).map(|_| free_port()).collect(),
            http_ports: (0..nodes).map(|_| free_port()).collect(),
        }
    }

    fn config(&self, me: usize, dir: &Path) -> Config {
        let mut cfg = Config::default();
        let mut db = DatabaseConfig::in_dir(DB, dir.join(IDS[me]));
        db.storage.sync_mode = SyncMode::Never;
        cfg.databases = vec![db];
        cfg.cluster = Some(ClusterConfig {
            node_id: IDS[me].into(),
            catalog_node: "a".into(),
            secret: secret().into(),
            secret_file: None,
            shards: 0,
            replicas: self.replicas,
            snapshot_every_entries: self.snapshot_every,
            snapshot_after_log_mb: 0,
            log_entries_to_keep: if self.snapshot_every > 0 { 0 } else { 1000 },
            listen: None,
            follower_reads: true,
            election_timeout_ms: 0,
            tls: None,
            allow_unencrypted: false,
            nodes: (0..self.peer_ports.len())
                .map(|i| ClusterNode {
                    id: IDS[i].into(),
                    address: format!("127.0.0.1:{}", self.peer_ports[i]),
                    shards: vec![],
                    failure_domain: None,
                })
                .collect(),
        });
        cfg
    }

    /// Starts a node, or says why it did not start (`PANIC: ...` when the
    /// start panicked, which no damaged file may bring about).
    fn try_start(&self, me: usize, dir: &Path) -> Result<Node, String> {
        let cfg = self.config(me, dir);
        let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Registry::open(&cfg)));
        let registry = match opened {
            Ok(Ok(r)) => Arc::new(r),
            Ok(Err(e)) => return Err(e.to_string()),
            Err(p) => return Err(format!("PANIC: {}", panic_text(&p))),
        };
        // (The peer port of a node just stopped may not be free yet: the
        // start is tried again for a while.)
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let r = registry.clone();
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || r.start_cluster())) {
                Ok(Ok(())) => break,
                Ok(Err(e)) if Instant::now() < deadline && e.to_string().contains("cannot bind") => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(Err(e)) => {
                    registry.shutdown();
                    return Err(e.to_string());
                }
                Err(p) => {
                    registry.shutdown();
                    return Err(format!("PANIC: {}", panic_text(&p)));
                }
            }
        }
        let port = self.http_ports[me];
        let deadline = Instant::now() + Duration::from_secs(10);
        let listener = loop {
            match std::net::TcpListener::bind(("127.0.0.1", port)) {
                Ok(l) => break l,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("cannot bind the HTTP port {port}: {e}"),
            }
        };
        listener.set_nonblocking(true).unwrap();
        let reg = registry.clone();
        let server = self.rt.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, router(reg)).await.unwrap();
        });
        Ok(Node {
            registry,
            http: format!("http://127.0.0.1:{port}/api/v1"),
            server,
            agent: http::config().timeout_global(Some(Duration::from_secs(60))).build().new_agent(),
        })
    }

    #[track_caller]
    fn start(&self, me: usize, dir: &Path) -> Node {
        match self.try_start(me, dir) {
            Ok(n) => n,
            Err(e) => panic!("cannot start node {}: {e}", IDS[me]),
        }
    }

    /// Nodes 0..n started, a model of Region (R0..R5 under Total) and
    /// Measure (Sales, Units, and Note, a text), and cubes K0..Kk.
    fn model(&self, dir: &Path, n: usize, cubes: usize) -> Vec<Node> {
        let nodes: Vec<Node> = (0..n).map(|i| self.start(i, dir)).collect();
        let regions: Vec<String> = (0..6).map(|i| format!("R{i}")).collect();
        let refs: Vec<&str> = regions.iter().map(String::as_str).collect();
        // (Just started, the catalog may have no leader for a moment: a
        // change is then refused, 503, and not taken.)
        let mut first = (0, Value::Null);
        wait_until("a leader of the catalog", || {
            first = nodes[0].call("POST", "/Dimensions", Some(dim("Region", &refs)));
            first.0 != 503
        });
        assert_eq!(first.0, 201, "{}", first.1);
        nodes[0].ok(
            "POST",
            "/Dimensions",
            json!({ "Name": "Measure", "Hierarchies": [{ "Name": "Measure", "Elements": [
                { "Name": "Sales" }, { "Name": "Units" }, { "Name": "Note", "Type": "String" }] }] }),
        );
        for k in 0..cubes {
            nodes[0].ok("POST", "/Cubes", cube(&format!("K{k}")));
        }
        caught_up(&nodes.iter().collect::<Vec<_>>());
        nodes
    }
}

fn panic_text(p: &Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default()
}

/// Stops nodes (together: one wait for their threads and ports).
fn stop(nodes: Vec<Node>) {
    for n in &nodes {
        n.server.abort();
    }
    for n in &nodes {
        n.registry.shutdown();
    }
    std::thread::sleep(Duration::from_millis(700));
}

impl Node {
    /// A request: (0, error) when the connection broke.
    fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let url = format!("{}{}", self.http, path);
        let r = match body {
            Some(b) => http::request(
                &self.agent,
                method,
                &url,
                &[("Content-Type", "application/json")],
                Some(b.to_string().as_bytes()),
            ),
            None => http::request(&self.agent, method, &url, &[], None),
        };
        match r {
            Ok(r) => {
                let status = r.code();
                let text = r.into_string().unwrap_or_default();
                (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
            }
            Err(e) => (0, json!({ "error": e.to_string() })),
        }
    }

    #[track_caller]
    fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (s, v) = self.call(method, path, Some(body));
        assert!((200..300).contains(&s), "{method} {path} on {}: {s} {v}", self.http);
        v
    }

    #[track_caller]
    fn delete(&self, path: &str) {
        let (s, v) = self.call("DELETE", path, None);
        assert!((200..300).contains(&s), "DELETE {path} on {}: {s} {v}", self.http);
    }

    fn db(&self) -> Arc<saltydb_core::Database> {
        self.registry.default_db().clone()
    }

    /// The values of a query's cells, if it was answered.
    fn try_mdx(&self, q: &str) -> Option<Vec<Value>> {
        let (s, v) = self.call("POST", "/ExecuteMDX?$expand=Cells($select=Value)", Some(json!({ "MDX": q })));
        (s == 201).then(|| v["Cells"].as_array().unwrap().iter().map(|c| c["Value"].clone()).collect())
    }

    #[track_caller]
    fn mdx(&self, q: &str) -> Vec<Value> {
        let v = self.ok("POST", "/ExecuteMDX?$expand=Cells($select=Value)", json!({ "MDX": q }));
        v["Cells"].as_array().unwrap().iter().map(|c| c["Value"].clone()).collect()
    }

    /// The names of a set's members, if it was answered.
    fn try_set(&self, q: &str) -> Option<Vec<String>> {
        let (s, v) = self.call(
            "POST",
            "/ExecuteMDXSetExpression?$expand=Tuples($expand=Members($select=Name))",
            Some(json!({ "MDX": q })),
        );
        (s == 201).then(|| {
            v["Tuples"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["Members"][0]["Name"].as_str().unwrap().to_string())
                .collect()
        })
    }

    fn write(&self, cube: &str, region: &str, m: &str, v: impl Into<Value>) -> u16 {
        self.call("POST", &format!("/Cubes('{cube}')/{SCHEMA_ALIAS}.Update"), Some(update(region, m, v.into()))).0
    }

    #[track_caller]
    fn put(&self, cube: &str, region: &str, m: &str, v: impl Into<Value>) {
        self.ok("POST", &format!("/Cubes('{cube}')/{SCHEMA_ALIAS}.Update"), update(region, m, v.into()));
    }

    fn status(&self) -> Value {
        self.call("POST", "/saltydb.ClusterStatus", Some(json!({}))).1
    }

    /// Whether this node leads a group ("catalog", "shard 0", ...).
    fn leads(&self, group: &str) -> bool {
        self.status()["Groups"]
            .as_array()
            .is_some_and(|g| g.iter().any(|g| g["Group"] == group && g["LedHere"] == true))
    }
}

fn dim(name: &str, leaves: &[&str]) -> Value {
    let mut elements: Vec<Value> = leaves.iter().map(|l| json!({ "Name": l })).collect();
    elements.push(json!({ "Name": "Total", "Type": "Consolidated" }));
    let edges: Vec<Value> = leaves.iter().map(|l| json!({ "ParentName": "Total", "ComponentName": l })).collect();
    json!({ "Name": name, "Hierarchies": [{ "Name": name, "Elements": elements, "Edges": edges }] })
}

fn cube(name: &str) -> Value {
    json!({ "Name": name, "Dimensions@odata.bind": ["Dimensions('Region')", "Dimensions('Measure')"] })
}

fn update(region: &str, m: &str, value: Value) -> Value {
    json!({ "Cells": [{ "Tuple@odata.bind": [
        format!("Dimensions('Region')/Hierarchies('Region')/Elements('{region}')"),
        format!("Dimensions('Measure')/Hierarchies('Measure')/Elements('{m}')")
    ] }], "Value": value })
}

fn cell_q(cube: &str, region: &str, m: &str) -> String {
    format!("SELECT {{[Region].[Region].[{region}]}} ON 0 FROM [{cube}] WHERE ([Measure].[Measure].[{m}])")
}

/// Every cell of a cube: all regions (the total among them) by all
/// measures.
fn grid_q(cube: &str) -> String {
    format!("SELECT {{[Region].[Region].Members}} ON 0, {{[Measure].[Measure].Members}} ON 1 FROM [{cube}]")
}

#[track_caller]
fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The catalog has got as far on every node.
#[track_caller]
fn caught_up(nodes: &[&Node]) {
    wait_until("the catalog on every node", || nodes.iter().all(|x| x.db().last_lsn() == nodes[0].db().last_lsn()));
}

/// (An empty number cell and a zero are one answer.)
fn same(a: &Value, b: &Value) -> bool {
    let zero = |v: &Value| v.is_null() || v.as_f64() == Some(0.0);
    a == b || (a.as_f64().is_some() && a.as_f64() == b.as_f64()) || (zero(a) && zero(b))
}

fn same_all(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
}

/// The answer to a query after a change made through `through`: that node
/// answers `want` at once (it sees what it wrote), every other node within
/// a moment, and no node answers anything else afterwards (asked five
/// times more each: a copy or a cache behind the change would show).
#[track_caller]
fn fresh(nodes: &[&Node], through: usize, q: &str, want: &[Value]) {
    let got = nodes[through].mdx(q);
    assert!(same_all(&got, want), "{q}: the node the change went through reads {got:?}, not {want:?}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let seen: Vec<Option<Vec<Value>>> = nodes.iter().map(|n| n.try_mdx(q)).collect();
        if seen.iter().all(|v| v.as_ref().is_some_and(|v| same_all(v, want))) {
            break;
        }
        assert!(Instant::now() < deadline, "{q}: every node should read {want:?}; they read {seen:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
    for round in 0..5 {
        for (i, n) in nodes.iter().enumerate() {
            let got = n.mdx(q);
            assert!(same_all(&got, want), "{q}: node {i} read {want:?} and then {got:?} (round {round})");
        }
    }
}

/// As `fresh`, for the names of a set's members.
#[track_caller]
fn fresh_set(nodes: &[&Node], through: usize, q: &str, want: &[&str]) {
    let is =
        |got: &Option<Vec<String>>| got.as_ref().is_some_and(|v| v.iter().map(String::as_str).eq(want.iter().copied()));
    let got = nodes[through].try_set(q);
    assert!(is(&got), "{q}: the node the change went through answers {got:?}, not {want:?}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let seen: Vec<Option<Vec<String>>> = nodes.iter().map(|n| n.try_set(q)).collect();
        if seen.iter().all(is) {
            break;
        }
        assert!(Instant::now() < deadline, "{q}: every node should answer {want:?}; they answer {seen:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
    for (i, n) in nodes.iter().enumerate() {
        for _ in 0..3 {
            let got = n.try_set(q);
            assert!(is(&got), "{q}: node {i} answered {want:?} and then {got:?}");
        }
    }
}

/// Every node answers a query alike (within a moment): the answer.
#[track_caller]
fn agreed(nodes: &[&Node], q: &str) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let seen: Vec<Option<Vec<Value>>> = nodes.iter().map(|n| n.try_mdx(q)).collect();
        if let Some(Some(first)) = seen.first() {
            if seen.iter().all(|v| v.as_ref().is_some_and(|v| same_all(v, first))) {
                return first.clone();
            }
        }
        assert!(Instant::now() < deadline, "{q}: the nodes do not agree: {seen:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Runs `f` on a thread joined with a deadline (a hang fails the test).
#[track_caller]
fn within<T: Send + 'static>(secs: u64, what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        let _ = tx.send(r);
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(Ok(v)) => v,
        Ok(Err(p)) => std::panic::resume_unwind(p),
        Err(_) => panic!("HANG: {what} did not finish within {secs} s"),
    }
}

/// The cell changes of a cube still in a node's logs, in the order the
/// node keeps them.
fn changes(n: &Node, cube: &str) -> Vec<String> {
    let mut seen = Vec::new();
    n.db()
        .logged_changes(|ch| {
            if ch.cube == cube {
                seen.push(format!(
                    "{:?}@{} {:?}={:?}{}",
                    ch.shard,
                    ch.lsn,
                    ch.tuple,
                    ch.value,
                    if ch.increment { " added" } else { "" }
                ));
            }
            true
        })
        .unwrap();
    seen
}

// --- files of a stopped node -------------------------------------------

fn files(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files(&p, ext));
        } else if p.extension().is_some_and(|x| x == ext) {
            out.push(p);
        }
    }
    out.sort();
    out
}

/// The folder of a node's consensus group ("catalog", "shard-0", ...).
fn group_dir(dir: &Path, node: &str, group: &str) -> PathBuf {
    dir.join(node).join("raft").join(group)
}

/// The frames of a consensus log: (offset, whole length) of each.
fn frames(log: &Path) -> Vec<(usize, usize)> {
    let bytes = std::fs::read(log).unwrap();
    let (mut at, mut out) = (0, Vec::new());
    while at + 8 <= bytes.len() {
        let n = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        if at + 8 + n > bytes.len() {
            break;
        }
        out.push((at, 8 + n));
        at += 8 + n;
    }
    out
}

fn cut(path: &Path, len: u64) {
    std::fs::OpenOptions::new().write(true).open(path).unwrap().set_len(len).unwrap();
}

// --- a raw connection to a node's peer port ----------------------------

/// A connection to a peer port, speaking the nodes' framing (a length of
/// four bytes, little-endian, then CBOR) by hand.
struct Raw(TcpStream);

fn hmac(secret: &str, role: &[u8], node: &str, first: &[u8], second: &[u8]) -> Vec<u8> {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes());
    let mut ctx = ring::hmac::Context::with_key(&key);
    for part in [role, node.as_bytes(), first, second] {
        ctx.update(&(part.len() as u64).to_le_bytes());
        ctx.update(part);
    }
    ctx.sign().as_ref().to_vec()
}

const REACHED: &[u8] = b"saltydb peer: the node reached";
const CONNECTING: &[u8] = b"saltydb peer: the node connecting";

fn bytes_of(v: &Value) -> Vec<u8> {
    v.as_array().map(|a| a.iter().map(|b| b.as_u64().unwrap_or(0) as u8).collect()).unwrap_or_default()
}

impl Raw {
    fn connect(port: u16) -> Raw {
        let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
        s.set_nodelay(true).unwrap();
        Raw(s)
    }

    fn frame(msg: &Value) -> Vec<u8> {
        let mut buf = vec![0u8; 4];
        ciborium::into_writer(msg, &mut buf).unwrap();
        let len = (buf.len() - 4) as u32;
        buf[..4].copy_from_slice(&len.to_le_bytes());
        buf
    }

    fn send(&mut self, msg: &Value) -> bool {
        self.0.write_all(&Raw::frame(msg)).is_ok()
    }

    /// The next message; `Ok(None)` when the node closed the connection,
    /// `Err` when nothing came for ten seconds or what came was no message.
    fn recv(&mut self) -> Result<Option<Value>, String> {
        let mut len = [0u8; 4];
        match self.0.read_exact(&mut len) {
            Ok(()) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                return Err("nothing came".into())
            }
            Err(_) => return Ok(None),
        }
        let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
        if self.0.read_exact(&mut buf).is_err() {
            return Ok(None);
        }
        ciborium::from_reader::<Value, _>(&buf[..]).map(Some).map_err(|e| e.to_string())
    }

    /// How long the node takes to close the connection (`None`: it had not
    /// after `secs`). What it sends first is read and dropped.
    fn closed_within(&mut self, secs: u64) -> Option<Duration> {
        let began = Instant::now();
        let deadline = began + Duration::from_secs(secs);
        let mut buf = [0u8; 4096];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            self.0.set_read_timeout(Some(left)).unwrap();
            match self.0.read(&mut buf) {
                Ok(0) => return Some(began.elapsed()),
                Ok(_) => {}
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    return None
                }
                Err(_) => return Some(began.elapsed()),
            }
        }
    }

    /// A connection that has shown the secret, as node `node` would.
    fn admitted(port: u16, node: &str) -> Raw {
        let mut raw = Raw::connect(port);
        let ours: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(37).wrapping_add(port as u8)).collect();
        assert!(raw.send(&json!({ "Greet": { "node": node, "nonce": ours } })));
        let prove = raw.recv().unwrap().expect("the node answers a greeting");
        let theirs = bytes_of(&prove["Prove"]["nonce"]);
        assert_eq!(
            bytes_of(&prove["Prove"]["mac"]),
            hmac(secret(), REACHED, node, &ours, &theirs),
            "the node proves the secret first: {prove}"
        );
        let mac = hmac(secret(), CONNECTING, node, &theirs, &ours);
        assert!(raw.send(&json!({ "Proof": { "mac": mac } })));
        assert_eq!(raw.recv().unwrap(), Some(json!("Ok")));
        raw
    }

    /// A request and its answer.
    fn ask(&mut self, msg: &Value) -> Value {
        assert!(self.send(msg));
        self.recv().unwrap().expect("an answer")
    }
}

/// The cluster still works: a write through each node is read back
/// through every node.
#[track_caller]
fn works(nodes: &[&Node], cube: &str, base: f64) {
    for (i, n) in nodes.iter().enumerate() {
        let v = base + i as f64;
        let mut s = 0;
        wait_until("a write to be taken", || {
            s = n.write(cube, "R5", "Units", v);
            s == 204
        });
        fresh(nodes, i, &cell_q(cube, "R5", "Units"), &[json!(v)]);
    }
}

/// As `fresh`, for anything read from a node.
#[track_caller]
fn fresh_by<T: PartialEq + std::fmt::Debug>(
    nodes: &[&Node],
    through: usize,
    what: &str,
    want: &T,
    read: impl Fn(&Node) -> T,
) {
    let got = read(nodes[through]);
    assert!(&got == want, "{what}: the node the change went through answers {got:?}, not {want:?}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let seen: Vec<T> = nodes.iter().map(|n| read(n)).collect();
        if seen.iter().all(|v| v == want) {
            break;
        }
        assert!(Instant::now() < deadline, "{what}: every node should answer {want:?}; they answer {seen:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
    for (i, n) in nodes.iter().enumerate() {
        for _ in 0..3 {
            let got = read(n);
            assert!(&got == want, "{what}: node {i} answered {want:?} and then {got:?}");
        }
    }
}

/// The names a collection lists (`None`: it was not answered).
fn names(n: &Node, path: &str) -> Option<Vec<String>> {
    let (s, v) = n.call("GET", path, None);
    (s == 200).then(|| {
        v["value"].as_array().unwrap().iter().map(|e| e["Name"].as_str().unwrap_or_default().to_string()).collect()
    })
}

fn strs(names: &[&str]) -> Option<Vec<String>> {
    Some(names.iter().map(|s| s.to_string()).collect())
}

const ELEMENTS: &str = "/Dimensions('Region')/Hierarchies('Region')/Elements";
const EDGES: &str = "/Dimensions('Region')/Hierarchies('Region')/Edges";

/// A cluster of three nodes in a folder of its own.
struct Three {
    nodes: Vec<Node>,
    cl: Cluster,
    dir: tempfile::TempDir,
    _turn: Turn,
}

/// Three nodes, `replicas` copies of every shard, cubes K0.. (K0 on shard
/// 0, K1 on shard 1, K2 on shard 2), snapshots every so many entries.
fn three_with(cubes: usize, replicas: u32, snapshot_every: u64) -> Three {
    let turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let mut cl = Cluster::new(3, replicas);
    cl.snapshot_every = snapshot_every;
    let nodes = cl.model(dir.path(), 3, cubes);
    Three { nodes, cl, dir, _turn: turn }
}

fn three(cubes: usize) -> Three {
    three_with(cubes, 3, 0)
}

impl Three {
    fn refs(&self) -> Vec<&Node> {
        self.nodes.iter().collect()
    }

    fn end(self) {
        stop(self.nodes);
    }

    /// Stops the node at place `i` (the others move up).
    fn stop(&mut self, i: usize) {
        stop(vec![self.nodes.remove(i)]);
    }
}

/// A write through a node, tried until it is taken (a node that has just
/// lost its leader, or has not got a change of the model yet, refuses).
#[track_caller]
fn put_soon(n: &Node, cube: &str, region: &str, m: &str, v: impl Into<Value>) {
    let v = v.into();
    let mut s;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        s = n.write(cube, region, m, v.clone());
        if s == 204 {
            return;
        }
        assert!(Instant::now() < deadline, "the write of {cube} {region} {m} was not taken: {s}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

// ---------------------------------------------------------------------------
// Answers kept on a node, and changes made through another
// ---------------------------------------------------------------------------

/// Hazard: a total worked out (and kept) on a node before a leaf under it
/// is written through another node. Every node reads the total, a leaf is
/// written through each node in turn, and every node reads the new total
/// and leaf, never the old ones again.
#[test]
fn a_total_read_on_every_node_before_and_after_each_write() {
    let t = three(1);
    let n = t.refs();
    let mut leaves = [0.0f64; 6];
    for round in 0..9 {
        let (through, r) = (round % 3, (round * 5) % 6);
        agreed(&n, &cell_q("K0", "Total", "Sales"));
        agreed(&n, &grid_q("K0"));
        leaves[r] = 10.0 + round as f64;
        n[through].put("K0", &format!("R{r}"), "Sales", leaves[r]);
        fresh(&n, through, &cell_q("K0", "Total", "Sales"), &[json!(leaves.iter().sum::<f64>())]);
        fresh(&n, through, &cell_q("K0", &format!("R{r}"), "Sales"), &[json!(leaves[r])]);
    }
    drop(n);
    t.end();
}

/// Hazard: a rule's value kept on a node while the cell the rule reads is
/// written through another node. The rule cell and its total are read on
/// every node before and after each write of the source.
#[test]
fn a_rule_cell_read_on_every_node_before_and_after_its_source_is_written() {
    let t = three(1);
    let n = t.refs();
    n[1].ok("PATCH", "/Cubes('K0')", json!({ "Rules": "['Units'] = N: ['Sales'] * 2;" }));
    n[1].put("K0", "R0", "Sales", 1);
    fresh(&n, 1, &cell_q("K0", "R0", "Units"), &[json!(2)]);
    let mut leaves = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0f64];
    for round in 0..9 {
        let (through, r) = (round % 3, (round * 5) % 6);
        agreed(&n, &cell_q("K0", "Total", "Units"));
        agreed(&n, &grid_q("K0"));
        leaves[r] = 10.0 + round as f64;
        n[through].put("K0", &format!("R{r}"), "Sales", leaves[r]);
        fresh(&n, through, &cell_q("K0", &format!("R{r}"), "Units"), &[json!(2.0 * leaves[r])]);
        fresh(&n, through, &cell_q("K0", "Total", "Units"), &[json!(2.0 * leaves.iter().sum::<f64>())]);
    }
    drop(n);
    t.end();
}

/// Hazard: rule values kept on a node under rules that are replaced (or
/// removed) through another node: the values of the old rules must not be
/// answered once the new ones are there.
#[test]
fn rules_changed_through_one_node_are_the_rules_of_every_node() {
    let t = three(1);
    let n = t.refs();
    n[0].put("K0", "R0", "Sales", 5);
    n[0].put("K0", "R1", "Units", 100);
    let (leaf, other, total) =
        (cell_q("K0", "R0", "Units"), cell_q("K0", "R1", "Units"), cell_q("K0", "Total", "Units"));
    let set = |through: usize, rules: &str| {
        for q in [&leaf, &other, &total] {
            agreed(&n, q);
        }
        n[through].ok("PATCH", "/Cubes('K0')", json!({ "Rules": rules }));
    };
    set(0, "['Units'] = N: ['Sales'] * 2;");
    fresh(&n, 0, &leaf, &[json!(10)]);
    fresh(&n, 0, &total, &[json!(10)]);
    set(2, "['Units'] = N: ['Sales'] * 3;");
    fresh(&n, 2, &leaf, &[json!(15)]);
    fresh(&n, 2, &total, &[json!(15)]);
    // (A rule for totals as well: the total is the rule's, not the sum.)
    set(1, "['Units'] = ['Sales'] + 1;");
    fresh(&n, 1, &leaf, &[json!(6)]);
    fresh(&n, 1, &other, &[json!(1)]);
    fresh(&n, 1, &total, &[json!(6)]);
    // No rules: what is stored shows again.
    set(2, "");
    fresh(&n, 2, &other, &[json!(100)]);
    fresh(&n, 2, &total, &[json!(100)]);
    drop(n);
    t.end();
}

/// Hazard: a total kept on a node while an element is taken out of it,
/// put back with another weight, and put back negative, each through
/// another node.
#[test]
fn a_total_on_every_node_after_its_edges_change() {
    let t = three(1);
    let n = t.refs();
    for (r, v) in [("R0", 1), ("R1", 2), ("R2", 4)] {
        n[0].put("K0", r, "Sales", v);
    }
    let total = cell_q("K0", "Total", "Sales");
    fresh(&n, 0, &total, &[json!(7)]);
    let edge = format!("{EDGES}(ParentName='Total',ComponentName='R1')");
    n[2].delete(&edge);
    fresh(&n, 2, &total, &[json!(5)]);
    n[1].ok("POST", EDGES, json!({ "ParentName": "Total", "ComponentName": "R1", "Weight": 3 }));
    fresh(&n, 1, &total, &[json!(11)]);
    n[0].delete(&edge);
    fresh(&n, 0, &total, &[json!(5)]);
    n[2].ok("POST", EDGES, json!({ "ParentName": "Total", "ComponentName": "R1", "Weight": -1 }));
    fresh(&n, 2, &total, &[json!(3)]);
    // The leaf itself was never touched.
    fresh(&n, 2, &cell_q("K0", "R1", "Sales"), &[json!(2)]);
    drop(n);
    t.end();
}

/// Hazard: the cells of an element deleted through one node coming back on
/// another node (from its copy or from what it kept) when an element of
/// the same name is added again.
#[test]
fn an_element_deleted_and_added_again_is_empty_on_every_node() {
    let t = three(2);
    let n = t.refs();
    for k in ["K0", "K1"] {
        for (r, v) in [("R0", 1), ("R1", 2), ("R2", 4)] {
            n[0].put(k, r, "Sales", v);
        }
        n[0].put(k, "R1", "Note", "kept?");
        fresh(&n, 0, &cell_q(k, "Total", "Sales"), &[json!(7)]);
    }
    n[1].delete(&format!("{ELEMENTS}('R1')"));
    for k in ["K0", "K1"] {
        fresh(&n, 1, &cell_q(k, "Total", "Sales"), &[json!(5)]);
    }
    n[2].ok("POST", ELEMENTS, json!({ "Name": "R1", "Type": "Numeric" }));
    n[2].ok("POST", EDGES, json!({ "ParentName": "Total", "ComponentName": "R1", "Weight": 1 }));
    for k in ["K0", "K1"] {
        fresh(&n, 2, &cell_q(k, "R1", "Sales"), &[Value::Null]);
        fresh(&n, 2, &cell_q(k, "R1", "Note"), &[json!("")]);
        fresh(&n, 2, &cell_q(k, "Total", "Sales"), &[json!(5)]);
    }
    n[2].put("K1", "R1", "Sales", 9);
    fresh(&n, 2, &cell_q("K1", "Total", "Sales"), &[json!(14)]);
    fresh(&n, 2, &cell_q("K0", "Total", "Sales"), &[json!(5)]);
    drop(n);
    t.end();
}

/// Hazard: the cells of a cube deleted through one node answered by
/// another node for a cube of the same name made afterwards.
#[test]
fn a_cube_deleted_and_made_again_is_empty_on_every_node() {
    let t = three(1);
    let n = t.refs();
    n[0].put("K0", "R0", "Sales", 5);
    n[0].put("K0", "R1", "Note", "old");
    n[0].ok("PATCH", "/Cubes('K0')", json!({ "Rules": "['Units'] = N: ['Sales'] * 2;" }));
    fresh(&n, 0, &cell_q("K0", "Total", "Units"), &[json!(10)]);
    let before = agreed(&n, &grid_q("K0"));
    n[1].delete("/Cubes('K0')");
    let mut made = 0;
    wait_until("the cube to be made again", || {
        made = n[2].call("POST", "/Cubes", Some(cube("K0"))).0;
        made == 201
    });
    let empty: Vec<Value> = before.iter().map(|v| if v.is_string() { json!("") } else { Value::Null }).collect();
    fresh(&n, 2, &grid_q("K0"), &empty);
    put_soon(n[0], "K0", "R2", "Sales", 3);
    fresh(&n, 0, &cell_q("K0", "Total", "Sales"), &[json!(3)]);
    fresh(&n, 0, &cell_q("K0", "Total", "Units"), &[Value::Null]);
    drop(n);
    t.end();
}

/// Hazard: a node answering a cube's cells from the shard the cube left
/// (its copy there, or answers kept from it) after the cube moved, and
/// writes made after the move not showing on a node.
#[test]
fn a_cube_moved_to_another_shard_reads_the_same_on_every_node() {
    let t = three(1);
    let n = t.refs();
    n[0].ok("PATCH", "/Cubes('K0')", json!({ "Rules": "['Units'] = N: ['Sales'] * 2;" }));
    for (r, v) in [("R0", 1), ("R1", 2), ("R2", 4)] {
        put_soon(n[1], "K0", r, "Sales", v);
    }
    put_soon(n[2], "K0", "R3", "Note", "moved with it");
    fresh(&n, 2, &cell_q("K0", "Total", "Units"), &[json!(14)]);
    for round in 0..3 {
        let before = agreed(&n, &grid_q("K0"));
        let from = n[0].db().model().cube("K0").unwrap().shard();
        let mover = (round + 1) % 3;
        n[mover].ok("POST", "/Cubes('K0')/saltydb.MoveToShard", json!({ "Shard": (from + 1) % 3 }));
        fresh(&n, mover, &grid_q("K0"), &before);
        let writer = (round + 2) % 3;
        put_soon(n[writer], "K0", "R4", "Sales", 100 + round as u64);
        let total = 7.0 + 100.0 + round as f64;
        fresh(&n, writer, &cell_q("K0", "Total", "Sales"), &[json!(total)]);
        fresh(&n, writer, &cell_q("K0", "Total", "Units"), &[json!(2.0 * total)]);
    }
    drop(n);
    t.end();
}

/// Hazard: the members of a set (the children of a total, and those of
/// them a filter by value keeps) answered from what a node knew before
/// elements were added, written and deleted through other nodes.
#[test]
fn the_members_of_sets_on_every_node_after_elements_and_values_change() {
    let t = three(1);
    let n = t.refs();
    let children = "{[Region].[Region].[Total].Children}";
    let over = "{FILTER({[Region].[Region].[Total].Children}, [K0].([Measure].[Measure].[Sales]) > 10)}";
    fresh_set(&n, 0, children, &["R0", "R1", "R2", "R3", "R4", "R5"]);
    // (A write first: the shard has its leader, and reads are answered.)
    put_soon(n[0], "K0", "R1", "Sales", 1);
    fresh_set(&n, 0, over, &[]);
    n[0].put("K0", "R0", "Sales", 20);
    fresh_set(&n, 0, over, &["R0"]);
    n[1].ok("POST", ELEMENTS, json!({ "Name": "X0", "Type": "Numeric" }));
    n[1].ok("POST", EDGES, json!({ "ParentName": "Total", "ComponentName": "X0", "Weight": 1 }));
    fresh_set(&n, 1, children, &["R0", "R1", "R2", "R3", "R4", "R5", "X0"]);
    put_soon(n[2], "K0", "X0", "Sales", 30);
    fresh_set(&n, 2, over, &["R0", "X0"]);
    n[1].put("K0", "R0", "Sales", 5);
    fresh_set(&n, 1, over, &["X0"]);
    n[0].delete(&format!("{ELEMENTS}('X0')"));
    fresh_set(&n, 0, children, &["R0", "R1", "R2", "R3", "R4", "R5"]);
    fresh_set(&n, 0, over, &[]);
    drop(n);
    t.end();
}

/// Hazard: a subset's elements kept on a node while the subset's
/// expression, the dimension under it, and the subset itself change
/// through other nodes.
#[test]
fn a_subset_on_every_node_after_it_and_its_dimension_change() {
    let t = three(1);
    let n = t.refs();
    let subsets = "/Dimensions('Region')/Hierarchies('Region')/Subsets";
    n[0].ok("POST", subsets, json!({ "Name": "Open", "Expression": "{[Region].[Region].[Total].Children}" }));
    let listed = |n: &Node| names(n, &format!("{subsets}('Open')/Elements?$select=Name"));
    let used = |n: &Node| n.try_set(concat!("{", name_prefix!(), "SUBSETTOSET([Region].[Region], 'Open')}"));
    let all = ["R0", "R1", "R2", "R3", "R4", "R5"];
    fresh_by(&n, 0, "the subset's elements", &strs(&all), listed);
    fresh_by(&n, 0, "the subset in a query", &strs(&all), used);
    // The dimension under it changes through another node.
    n[1].delete(&format!("{ELEMENTS}('R4')"));
    let fewer = ["R0", "R1", "R2", "R3", "R5"];
    fresh_by(&n, 1, "the subset's elements without R4", &strs(&fewer), listed);
    fresh_by(&n, 1, "the subset in a query without R4", &strs(&fewer), used);
    // Its expression changes through a third.
    n[2].ok(
        "PATCH",
        &format!("{subsets}('Open')"),
        json!({ "Expression": "{[Region].[Region].[R2], [Region].[Region].[R0]}" }),
    );
    fresh_by(&n, 2, "the subset's elements, new expression", &strs(&["R2", "R0"]), listed);
    fresh_by(&n, 2, "the subset in a query, new expression", &strs(&["R2", "R0"]), used);
    // It is deleted: no node lists it any more.
    n[0].delete(&format!("{subsets}('Open')"));
    fresh_by(&n, 0, "the deleted subset's elements", &None, listed);
    fresh_by(&n, 0, "the deleted subset in a query", &None, used);
    drop(n);
    t.end();
}

fn attribute(element: &str, name: &str, value: Value) -> Value {
    json!({ "Cells": [{ "Tuple@odata.bind": [
        format!("Dimensions('Region')/Hierarchies('Region')/Elements('{element}')"),
        format!("Dimensions('}}ElementAttributes_Region')/Hierarchies('}}ElementAttributes_Region')/Elements('{name}')")
    ] }], "Value": value })
}

const ATTRIBUTES: &str = "/Dimensions('Region')/Hierarchies('Region')/ElementAttributes";
const ATTRIBUTE_CUBE: &str = concat!("/Cubes('%7DElementAttributes_Region')/", schema_alias!(), ".Update");

/// An attribute's value written through a node, tried until it is taken
/// (the node may not have the attribute yet).
#[track_caller]
fn attribute_soon(n: &Node, element: &str, name: &str, value: Value) {
    let mut last;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        last = n.call("POST", ATTRIBUTE_CUBE, Some(attribute(element, name, value.clone())));
        if last.0 == 204 {
            return;
        }
        assert!(Instant::now() < deadline, "the attribute {name} of {element} was not written: {last:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Hazard: an alias a node resolved before it was changed, or given to
/// another element, through another node: the old alias must stop naming
/// the element on every node, and the new one name it.
#[test]
fn an_alias_on_every_node_after_it_changes() {
    let t = three(1);
    let n = t.refs();
    n[0].ok("POST", ATTRIBUTES, json!({ "Name": "Label", "Type": "Alias" }));
    n[0].ok("POST", ATTRIBUTES, json!({ "Name": "Zone", "Type": "String" }));
    n[0].put("K0", "R0", "Sales", 5);
    n[0].put("K0", "R1", "Sales", 7);
    let by = |alias: &str| cell_q("K0", alias, "Sales");
    let zone = "SELECT {[Region].[Region].[R0]} ON 0 FROM [}ElementAttributes_Region] WHERE ([}ElementAttributes_Region].[}ElementAttributes_Region].[Zone])";
    attribute_soon(n[1], "R0", "Label", json!("North"));
    attribute_soon(n[1], "R0", "Zone", json!("cold"));
    fresh(&n, 1, &by("North"), &[json!(5)]);
    fresh(&n, 1, zone, &[json!("cold")]);
    // Renamed through another node: the old alias names nothing.
    attribute_soon(n[2], "R0", "Label", json!("Upper"));
    attribute_soon(n[2], "R0", "Zone", json!("mild"));
    fresh(&n, 2, &by("Upper"), &[json!(5)]);
    fresh(&n, 2, zone, &[json!("mild")]);
    fresh_by(&n, 2, "the old alias", &None, |x| x.try_mdx(&by("North")));
    // The old alias given to another element through a third node.
    attribute_soon(n[0], "R1", "Label", json!("North"));
    fresh(&n, 0, &by("North"), &[json!(7)]);
    fresh(&n, 0, &by("Upper"), &[json!(5)]);
    drop(n);
    t.end();
}

/// Hazard: text cells answered from a copy behind the write: written,
/// overwritten and emptied through each node in turn.
#[test]
fn text_cells_on_every_node_after_each_write() {
    let t = three(2);
    let n = t.refs();
    for round in 0..9 {
        let (through, k) = (round % 3, if round % 2 == 0 { "K0" } else { "K1" });
        let q = cell_q(k, "R2", "Note");
        agreed(&n, &q);
        let text = if round % 4 == 3 { String::new() } else { format!("note {round} \u{e9}\u{4e16}") };
        n[through].put(k, "R2", "Note", text.clone());
        fresh(&n, through, &q, &[json!(text)]);
        agreed(&n, &grid_q(k));
    }
    drop(n);
    t.end();
}

/// Hazard: a rule in one cube reading a cube that lives on another node
/// only (one copy of every shard): the rule's value kept where it was
/// worked out, or the other cube's cells kept where they were fetched,
/// while the source is written through any node.
#[test]
fn a_rule_over_a_cube_of_another_node_after_its_source_is_written() {
    let t = three_with(2, 1, 0);
    let n = t.refs();
    let model = n[0].db().model();
    assert_ne!(model.cube("K0").unwrap().shard(), model.cube("K1").unwrap().shard());
    n[2].ok("PATCH", "/Cubes('K1')", json!({ "Rules": "['Units'] = N: DB('K0', !Region, 'Sales') * 2;" }));
    n[2].put("K0", "R0", "Sales", 1);
    fresh(&n, 2, &cell_q("K1", "R0", "Units"), &[json!(2)]);
    let mut leaves = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0f64];
    for round in 0..9 {
        let (through, r) = (round % 3, (round * 5) % 6);
        agreed(&n, &cell_q("K1", "Total", "Units"));
        agreed(&n, &grid_q("K1"));
        leaves[r] = 10.0 + round as f64;
        n[through].put("K0", &format!("R{r}"), "Sales", leaves[r]);
        fresh(&n, through, &cell_q("K1", &format!("R{r}"), "Units"), &[json!(2.0 * leaves[r])]);
        fresh(&n, through, &cell_q("K1", "Total", "Units"), &[json!(2.0 * leaves.iter().sum::<f64>())]);
    }
    drop(n);
    t.end();
}

/// Hazard: a copy that has answered reads (totals, rule cells: whatever it
/// keeps of them) becomes the leader of its shard when the leader stops,
/// and answers from what it kept as a copy; the old leader, back as a
/// copy, answers from what it kept as the leader.
#[test]
fn a_copy_that_answered_reads_takes_over_as_leader() {
    let mut t = three(1);
    let (total, rule) = (cell_q("K0", "Total", "Sales"), cell_q("K0", "Total", "Units"));
    {
        let n = t.refs();
        n[0].ok("PATCH", "/Cubes('K0')", json!({ "Rules": "['Units'] = N: ['Sales'] * 2;" }));
        put_soon(n[1], "K0", "R0", "Sales", 3);
        put_soon(n[2], "K0", "R1", "Sales", 4);
        fresh(&n, 2, &total, &[json!(7)]);
        fresh(&n, 2, &rule, &[json!(14)]);
        agreed(&n, &grid_q("K0"));
    }
    let mut leader = None;
    wait_until("a leader of the cube's shard", || {
        leader = (0..3).find(|i| t.nodes[*i].leads("shard 0"));
        leader.is_some()
    });
    let leader = leader.unwrap();
    t.stop(leader);
    {
        let n = t.refs();
        put_soon(n[0], "K0", "R0", "Sales", 30);
        fresh(&n, 0, &total, &[json!(34)]);
        fresh(&n, 0, &rule, &[json!(68)]);
        put_soon(n[1], "K0", "R1", "Sales", 40);
        fresh(&n, 1, &total, &[json!(70)]);
        fresh(&n, 1, &rule, &[json!(140)]);
    }
    let back = t.cl.start(leader, t.dir.path());
    t.nodes.push(back);
    let n = t.refs();
    assert_eq!(agreed(&n, &total), vec![json!(70)]);
    put_soon(n[2], "K0", "R2", "Sales", 1);
    fresh(&n, 2, &total, &[json!(71)]);
    fresh(&n, 2, &rule, &[json!(142)]);
    drop(n);
    t.end();
}

/// Hazard: a rule that reads an attribute, its values kept on a node while
/// the attribute is changed through another node (a change in another
/// cube, a control cube, than the one the rule is in).
#[test]
fn a_rule_reading_an_attribute_after_the_attribute_changes() {
    let t = three(1);
    let n = t.refs();
    n[0].ok("POST", ATTRIBUTES, json!({ "Name": "Factor", "Type": "Numeric" }));
    n[0].ok(
        "PATCH",
        "/Cubes('K0')",
        json!({ "Rules": "['Units'] = N: ['Sales'] * ATTRN('Region', !Region, 'Factor');" }),
    );
    n[0].put("K0", "R0", "Sales", 5);
    n[0].put("K0", "R1", "Sales", 7);
    let (r0, r1, total) = (cell_q("K0", "R0", "Units"), cell_q("K0", "R1", "Units"), cell_q("K0", "Total", "Units"));
    let mut factors = [0.0f64; 2];
    for round in 0..6 {
        let (through, e) = ((round + 1) % 3, round % 2);
        for q in [&r0, &r1, &total] {
            agreed(&n, q);
        }
        factors[e] = 2.0 + round as f64;
        attribute_soon(n[through], &format!("R{e}"), "Factor", json!(factors[e]));
        fresh(&n, through, &r0, &[json!(5.0 * factors[0])]);
        fresh(&n, through, &r1, &[json!(7.0 * factors[1])]);
        fresh(&n, through, &total, &[json!(5.0 * factors[0] + 7.0 * factors[1])]);
    }
    drop(n);
    t.end();
}

/// Hazard: two totals kept on a node while an element moves from one to
/// the other through other nodes (the edge taken away through one, added
/// through another): never both totals holding it, never neither, once
/// the changes are there.
#[test]
fn an_element_moved_between_totals_on_every_node() {
    let t = three(1);
    let n = t.refs();
    for total in ["East", "West"] {
        n[0].ok("POST", ELEMENTS, json!({ "Name": total, "Type": "Consolidated" }));
    }
    for (p, c) in [("East", "R0"), ("East", "R1"), ("West", "R2")] {
        n[0].ok("POST", EDGES, json!({ "ParentName": p, "ComponentName": c, "Weight": 1 }));
    }
    for (r, v) in [("R0", 1), ("R1", 2), ("R2", 4)] {
        n[0].put("K0", r, "Sales", v);
    }
    let (east, west) = (cell_q("K0", "East", "Sales"), cell_q("K0", "West", "Sales"));
    fresh(&n, 0, &east, &[json!(3)]);
    fresh(&n, 0, &west, &[json!(4)]);
    let mut at = "East";
    for round in 0..4 {
        let to = if at == "East" { "West" } else { "East" };
        let (taker, through) = ((round + 1) % 3, (round + 2) % 3);
        let mut s = 0;
        wait_until("the edge to be taken away", || {
            s = n[taker].call("DELETE", &format!("{EDGES}(ParentName='{at}',ComponentName='R1')"), None).0;
            s == 204
        });
        wait_until("the edge to be added", || {
            s = n[through].call("POST", EDGES, Some(json!({ "ParentName": to, "ComponentName": "R1", "Weight": 1 }))).0;
            s == 201
        });
        at = to;
        let (e, w) = if at == "East" { (3, 4) } else { (1, 6) };
        // (The edge was taken away through another node: the node the
        // edge was added through has both changes, in their order.)
        fresh(&n, through, &east, &[json!(e)]);
        fresh(&n, through, &west, &[json!(w)]);
        fresh(&n, through, &cell_q("K0", "Total", "Sales"), &[json!(7)]);
    }
    drop(n);
    t.end();
}

/// Hazard: a stored view's answer kept on a node while the cells under it
/// are written, and the view's own query replaced, through other nodes.
#[test]
fn a_stored_view_on_every_node_after_writes_and_after_it_changes() {
    let t = three(1);
    let n = t.refs();
    let view = |q: &str| json!({ "@odata.type": concat!(type_namespace!(), ".MDXView"), "Name": "Board", "MDX": q });
    n[0].ok("POST", "/Cubes('K0')/Views", view(&cell_q("K0", "Total", "Sales")));
    let run = |x: &Node| -> Option<f64> {
        let path = concat!("/Cubes('K0')/Views('Board')/", schema_alias!(), ".Execute?$expand=Cells($select=Value)");
        let (s, v) = x.call("POST", path, Some(json!({})));
        if s != 201 {
            return None;
        }
        Some(v["Cells"][0]["Value"].as_f64().unwrap_or(0.0))
    };
    n[0].put("K0", "R0", "Sales", 5);
    fresh_by(&n, 0, "the view", &Some(5.0), run);
    n[1].put("K0", "R1", "Sales", 7);
    fresh_by(&n, 1, "the view", &Some(12.0), run);
    n[2].put("K0", "R0", "Units", 100);
    fresh_by(&n, 2, "the view", &Some(12.0), run);
    // The view's query replaced through another node.
    n[2].ok("PATCH", "/Cubes('K0')/Views('Board')", json!({ "MDX": cell_q("K0", "Total", "Units") }));
    fresh_by(&n, 2, "the view, another query", &Some(100.0), run);
    n[0].put("K0", "R3", "Units", 1);
    fresh_by(&n, 0, "the view, another query", &Some(101.0), run);
    drop(n);
    t.end();
}

/// Hazard: a node that was away takes an image of the catalog and of a
/// shard in place of the entries it missed (their logs were purged): what
/// it then answers (leaves, totals, rule cells, texts, an alias, a subset,
/// the elements of a dimension that lost one and got one) must be what the
/// others answer, also after it is restarted on what it installed.
#[test]
fn a_node_that_took_a_snapshot_answers_as_the_others_do() {
    let mut t = three_with(1, 3, 5);
    let subsets = "/Dimensions('Region')/Hierarchies('Region')/Subsets";
    {
        let n = t.refs();
        for (r, v) in [("R0", 1), ("R1", 2), ("R2", 4)] {
            n[0].put("K0", r, "Sales", v);
        }
        n[0].ok("POST", ATTRIBUTES, json!({ "Name": "Label", "Type": "Alias" }));
        n[0].ok("POST", subsets, json!({ "Name": "Open", "Expression": "{[Region].[Region].[Total].Children}" }));
        assert_eq!(agreed(&n, &cell_q("K0", "Total", "Sales")), vec![json!(7)]);
        caught_up(&n);
    }
    t.stop(2);
    {
        let n = t.refs();
        put_soon(n[0], "K0", "R0", "Sales", 10);
        put_soon(n[1], "K0", "R2", "Note", "late");
        n[1].delete(&format!("{ELEMENTS}('R1')"));
        n[0].ok("POST", ELEMENTS, json!({ "Name": "X0", "Type": "Numeric" }));
        n[0].ok("POST", EDGES, json!({ "ParentName": "Total", "ComponentName": "X0", "Weight": 1 }));
        put_soon(n[1], "K0", "X0", "Sales", 8);
        n[0].ok("PATCH", "/Cubes('K0')", json!({ "Rules": "['Units'] = N: ['Sales'] * 2;" }));
        attribute_soon(n[1], "R0", "Label", json!("North"));
        n[0].ok(
            "PATCH",
            &format!("{subsets}('Open')"),
            json!({ "Expression": "{[Region].[Region].[R2], [Region].[Region].[X0]}" }),
        );
        // Entries enough for snapshots of both groups; their logs behind
        // them are purged.
        for i in 0..12 {
            n[i % 2].ok("POST", "/Dimensions", dim(&format!("Filler{i}"), &["x"]));
        }
        for i in 0..16 {
            put_soon(n[i % 2], "K0", "R5", "Sales", i as u64 + 1);
        }
        let purged = |g: &str| group_dir(t.dir.path(), "a", g).join("purged").exists();
        wait_until("the logs to be purged", || purged("catalog") && purged("shard-0"));
    }
    let check = |n: &[&Node]| {
        assert_eq!(agreed(n, &cell_q("K0", "Total", "Sales")), vec![json!(38)]);
        assert_eq!(agreed(n, &cell_q("K0", "Total", "Units")), vec![json!(76)]);
        assert_eq!(agreed(n, &cell_q("K0", "North", "Sales")), vec![json!(10)]);
        assert_eq!(agreed(n, &cell_q("K0", "R2", "Note")), vec![json!("late")]);
        agreed(n, &grid_q("K0"));
        let children = strs(&["R0", "R2", "R3", "R4", "R5", "X0"]);
        wait_until("the dimension on every node", || {
            n.iter().all(|x| x.try_set("{[Region].[Region].[Total].Children}") == children)
        });
        let open = strs(&["R2", "X0"]);
        wait_until("the subset on every node", || {
            n.iter().all(|x| names(x, &format!("{subsets}('Open')/Elements?$select=Name")) == open)
        });
        for x in n {
            assert_eq!(
                x.try_mdx(&cell_q("K0", "R1", "Sales")),
                None,
                "the deleted element still answers on {}",
                x.http
            );
        }
    };
    let c = t.cl.start(2, t.dir.path());
    t.nodes.push(c);
    check(&t.refs());
    // Restarted on what it installed.
    t.stop(2);
    let c = t.cl.start(2, t.dir.path());
    t.nodes.push(c);
    check(&t.refs());
    put_soon(&t.nodes[2], "K0", "R3", "Sales", 2);
    fresh(&t.refs(), 2, &cell_q("K0", "Total", "Sales"), &[json!(40)]);
    t.end();
}

// ---------------------------------------------------------------------------
// Every node the same, once writers are done
// ---------------------------------------------------------------------------

/// A sequence of numbers that is the same every run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % sides
    }
}

/// Hazard: nodes that differ once the writers are done: a write applied on
/// one copy and not another, a total or rule cell worked out from other
/// leaves. Writers through every node write numbers and texts all over
/// three cubes (one with rules); then every cell of every cube (leaves,
/// totals, rule cells, texts) is the same on every node, every node stores
/// as many cells, and the same again after the whole cluster is restarted
/// in another order.
#[test]
fn after_writers_through_every_node_the_nodes_agree_cell_by_cell() {
    let t = three(3);
    let n = t.refs();
    n[0].ok("PATCH", "/Cubes('K1')", json!({ "Rules": "['Units'] = N: ['Sales'] * 2;" }));
    caught_up(&n);
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                let mut dice = Dice(i as u64 + 1);
                let mut taken = 0;
                for _ in 0..80 {
                    let k = format!("K{}", dice.roll(3));
                    let r = format!("R{}", dice.roll(6));
                    let s = match dice.roll(4) {
                        0 => node.write(&k, &r, "Note", format!("n{}", dice.roll(1000))),
                        1 if k != "K1" => node.write(&k, &r, "Units", dice.roll(1000)),
                        2 => node.write(&k, &r, "Sales", 0),
                        _ => node.write(&k, &r, "Sales", dice.roll(1000) as f64 / 8.0),
                    };
                    assert_ne!(s, 0, "the connection to node {i} broke");
                    taken += usize::from(s == 204);
                }
                assert!(taken > 40, "node {i} had {taken} writes taken");
            });
        }
    });
    let cubes = ["K0", "K1", "K2"];
    let grids: Vec<Vec<Value>> = cubes.iter().map(|k| agreed(&n, &grid_q(k))).collect();
    assert!(grids.iter().all(|g| g.iter().any(|v| v.as_f64().is_some_and(|v| v != 0.0))));
    let stored = |x: &Node, k: &str| x.db().model().cube(k).unwrap().stored_cells();
    for k in cubes {
        wait_until("as many cells stored on every node", || n.iter().all(|x| stored(x, k) == stored(n[0], k)));
    }
    drop(n);
    let Three { nodes, cl, dir, _turn } = t;
    stop(nodes);
    let nodes: Vec<Node> = [2, 0, 1].iter().map(|i| cl.start(*i, dir.path())).collect();
    let n: Vec<&Node> = nodes.iter().collect();
    for (k, before) in cubes.iter().zip(&grids) {
        let after = agreed(&n, &grid_q(k));
        assert!(same_all(&after, before), "{k} after the restart: {after:?}, before it: {before:?}");
    }
    drop(n);
    stop(nodes);
}

fn logged(region: &str, v: f64) -> String {
    format!("[\"{region}\", \"Sales\"]=Number({v:?})")
}

/// The changes of a cube as `TransactionLogEntries` lists them on a node,
/// by position: (position, tuple, value).
fn listed_changes(n: &Node, cube: &str) -> Vec<(u64, String, String)> {
    let path = format!("/TransactionLogEntries?$filter=Cube%20eq%20'{cube}'&$orderby=LSN");
    let (s, v) = n.call("GET", &path, None);
    assert_eq!(s, 200, "{v}");
    v["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["LSN"].as_u64().unwrap(), e["Tuple"].to_string(), e["NewValue"].to_string()))
        .collect()
}

/// Hazard: the nodes' logs holding the committed changes in different
/// orders, or one of them twice, and a cell ending with a value that is
/// not the last one logged for it. Writers through every node write the
/// same few cells at once; every node then lists the same changes at the
/// same positions (in its logs and through `TransactionLogEntries`), one
/// for each write that was taken, and every node reads for each cell the
/// last value logged for it.
#[test]
fn the_logged_changes_are_the_same_on_every_node_and_the_last_is_what_is_read() {
    let t = three(1);
    let n = t.refs();
    let taken = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            let taken = &taken;
            sc.spawn(move || {
                for j in 0..40 {
                    let s = node.write("K0", &format!("R{}", j % 3), "Sales", (i * 1000 + j) as f64);
                    assert_ne!(s, 0, "the connection to node {i} broke");
                    taken.fetch_add(usize::from(s == 204), std::sync::atomic::Ordering::Relaxed);
                }
            });
        }
    });
    let taken = taken.into_inner();
    assert!(taken >= 100, "writes taken: {taken}");
    wait_until("every change in every node's log", || n.iter().all(|x| changes(x, "K0").len() >= taken));
    let first = changes(n[0], "K0");
    assert_eq!(first.len(), taken, "a change for each write taken, no more: {first:?}");
    for x in &n[1..] {
        assert_eq!(changes(x, "K0"), first, "the log of {} and that of the first node", x.http);
    }
    let listed = listed_changes(n[0], "K0");
    assert_eq!(listed.len(), taken);
    assert!(listed.windows(2).all(|w| w[0].0 <= w[1].0), "positions do not fall: {listed:?}");
    for x in &n[1..] {
        assert_eq!(listed_changes(x, "K0"), listed, "the changes {} lists and those the first node lists", x.http);
    }
    // The last change of each cell is what the cell holds, everywhere.
    for r in ["R0", "R1", "R2"] {
        let tuple = json!([r, "Sales"]).to_string();
        let last = listed.iter().rev().find(|c| c.1 == tuple).unwrap();
        let read = agreed(&n, &cell_q("K0", r, "Sales"));
        assert_eq!(read[0].to_string(), last.2, "{r}: read {read:?}, last logged {last:?}");
        fresh(&n, 0, &cell_q("K0", r, "Sales"), &read);
    }
    drop(n);
    t.end();
}

/// Hazard: a leader that stops with entries the others never got, or that
/// were never committed, and comes back under a new leader: its log must
/// end up the others' log (what it had beyond them cut away, nothing of
/// theirs left out or twice), with every write that was acknowledged in
/// it. Writers go on through the other nodes while the leader of their
/// cube's shard is stopped and started.
#[test]
fn the_logged_changes_are_the_same_after_a_leader_stopped_and_came_back() {
    let mut t = three(1);
    let mut leader = None;
    wait_until("a leader of the cube's shard", || {
        leader = (0..3).find(|i| t.nodes[*i].leads("shard 0"));
        leader.is_some()
    });
    let leader = leader.unwrap();
    put_soon(&t.nodes[leader], "K0", "R5", "Sales", 1);
    let gone = t.nodes.remove(leader);
    let (cl, dir) = (&t.cl, t.dir.path());
    let rest: Vec<&Node> = t.nodes.iter().collect();
    let (acked, back) = std::thread::scope(|sc| {
        let writers: Vec<_> = rest
            .iter()
            .enumerate()
            .map(|(i, node)| {
                sc.spawn(move || {
                    let mut acked = Vec::new();
                    let deadline = Instant::now() + Duration::from_secs(40);
                    for j in 0..60 {
                        let (r, v) = (format!("R{}", j % 3), (i * 1000 + j) as f64);
                        // (Refused while the shard has no leader: again.)
                        loop {
                            match node.write("K0", &r, "Sales", v) {
                                204 => break acked.push((r, v)),
                                0 => panic!("the connection to a node that stayed broke"),
                                _ if Instant::now() > deadline => panic!("write {j} was never taken"),
                                _ => std::thread::sleep(Duration::from_millis(5)),
                            }
                        }
                    }
                    acked
                })
            })
            .collect();
        // The leader goes once the writers have begun, and is back while
        // they still write or just after.
        wait_until("the writers to begin", || changes(rest[0], "K0").len() > 5);
        stop(vec![gone]);
        let back = cl.start(leader, dir);
        let acked: Vec<(String, f64)> = writers.into_iter().flat_map(|w| w.join().unwrap()).collect();
        (acked, back)
    });
    assert_eq!(acked.len(), 120);
    let all: Vec<&Node> = rest.iter().copied().chain([&back]).collect();
    let mut seen: Vec<Vec<String>> = Vec::new();
    wait_until("one log on every node", || {
        seen = all.iter().map(|x| changes(x, "K0")).collect();
        seen.iter().all(|s| *s == seen[0]) && seen[0].len() > 120
    });
    for (r, v) in &acked {
        let want = logged(r, *v);
        assert!(seen[0].iter().any(|c| c.ends_with(&want)), "an acknowledged write is in no log: {want}");
    }
    let listed = listed_changes(all[0], "K0");
    assert!(listed.windows(2).all(|w| w[0].0 <= w[1].0), "positions do not fall: {listed:?}");
    for x in &all[1..] {
        assert_eq!(listed_changes(x, "K0"), listed, "the changes {} lists", x.http);
    }
    for r in ["R0", "R1", "R2"] {
        let tuple = json!([r, "Sales"]).to_string();
        let last = listed.iter().rev().find(|c| c.1 == tuple).unwrap();
        let read = agreed(&all, &cell_q("K0", r, "Sales"));
        assert_eq!(read[0].to_string(), last.2, "{r}: read {read:?}, last logged {last:?}");
    }
    drop(all);
    drop(rest);
    t.nodes.push(back);
    t.end();
}

/// Hazard: catalogs that differ once the changes are done: elements in
/// another order on one node (their places are what cells are kept by),
/// an edge, a subset, an attribute, a cube or its rules missing on one.
/// Model changes of every kind go through all three nodes at once; then
/// every node lists the same model, in the same order.
#[test]
fn the_model_is_the_same_on_every_node_after_changes_through_all_of_them() {
    let t = three(3);
    let n = t.refs();
    const EACH: usize = 8;
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                // (A change may be refused for a moment while another is
                // made: tried until it is taken.)
                let soon = |method: &str, path: &str, body: Value| {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    loop {
                        let (s, v) = node.call(method, path, Some(body.clone()));
                        if (200..300).contains(&s) {
                            return;
                        }
                        assert!(Instant::now() < deadline, "{method} {path} through node {i}: {s} {v}");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                };
                for j in 0..EACH {
                    let e = format!("N{i}x{j}");
                    soon("POST", ELEMENTS, json!({ "Name": e, "Type": "Numeric" }));
                    soon("POST", EDGES, json!({ "ParentName": "Total", "ComponentName": e, "Weight": j + 1 }));
                    soon("POST", ATTRIBUTES, json!({ "Name": format!("A{i}x{j}"), "Type": "String" }));
                    soon(
                        "POST",
                        "/Dimensions('Region')/Hierarchies('Region')/Subsets",
                        json!({ "Name": format!("S{i}x{j}"), "Expression": format!("{{[Region].[Region].[{e}]}}") }),
                    );
                    soon("POST", "/Dimensions", dim(&format!("D{i}x{j}"), &["p", "q"]));
                    soon("POST", "/Cubes", cube(&format!("C{i}x{j}")));
                    soon(
                        "PATCH",
                        &format!("/Cubes('K{i}')"),
                        json!({ "Rules": format!("['Units'] = N: ['Sales'] * {j};") }),
                    );
                }
            });
        }
    });
    let lists = [
        format!("{ELEMENTS}?$select=Name,Type"),
        format!("{EDGES}?$select=ParentName,ComponentName,Weight"),
        format!("{ATTRIBUTES}?$select=Name,Type"),
        "/Dimensions('Region')/Hierarchies('Region')/Subsets?$select=Name,Expression".to_string(),
        "/Dimensions?$select=Name".to_string(),
        "/Cubes?$select=Name,Rules".to_string(),
    ];
    let want = [7 + 3 * EACH, 6 + 3 * EACH, 3 * EACH, 3 * EACH, 0, 4 + 3 * EACH];
    for (path, want) in lists.iter().zip(want) {
        let list = |x: &Node| x.call("GET", path, None).1["value"].clone();
        let mut seen = Vec::new();
        wait_until("one model on every node", || {
            seen = n.iter().map(|x| list(x)).collect();
            seen.iter().all(|s| s.is_array() && *s == seen[0])
        });
        let len = seen[0].as_array().unwrap().len();
        assert!(len == want || (want == 0 && len >= 2 + 3 * EACH), "{path}: {len} listed, {want} made: {}", seen[0]);
    }
    // The places of the elements are the same: a cell written by name
    // through one node is that cell on every node.
    for i in 0..3 {
        put_soon(n[i], "K0", &format!("N{i}x3"), "Sales", 10 + i as u64);
        fresh(&n, i, &cell_q("K0", &format!("N{i}x3"), "Sales"), &[json!(10 + i)]);
    }
    fresh(&n, 2, &cell_q("K0", "Total", "Sales"), &[json!(4 * (10 + 11 + 12))]);
    drop(n);
    t.end();
}

// ---------------------------------------------------------------------------
// Changes in their order
// ---------------------------------------------------------------------------

/// Hazard: a cell write reaching the leader of its shard before the
/// catalog change it needs (the element it names) has reached that node:
/// the two travel through different groups. An element is made through a
/// node and its cell written through the same node at once, by every node
/// in turn; each write must be taken, and be there on every node.
#[test]
fn an_element_made_and_written_at_once_through_each_node() {
    let t = three(2);
    let n = t.refs();
    let mut totals = [0u64; 2];
    for i in 0..24 {
        let (via, k) = (n[i % 3], i % 2);
        let e = format!("E{i}");
        via.ok("POST", ELEMENTS, json!({ "Name": e, "Type": "Numeric" }));
        via.ok("POST", EDGES, json!({ "ParentName": "Total", "ComponentName": e, "Weight": 1 }));
        let s = via.write(&format!("K{k}"), &e, "Sales", i as u64 + 1);
        assert_eq!(s, 204, "the write of the element {e} made a moment before through the same node");
        totals[k] += i as u64 + 1;
        let got = via.mdx(&cell_q(&format!("K{k}"), "Total", "Sales"));
        assert!(same_all(&got, &[json!(totals[k])]), "the total after {e}: {got:?}, not {}", totals[k]);
    }
    for i in 0..24 {
        fresh(&n, i % 3, &cell_q(&format!("K{}", i % 2), &format!("E{i}"), "Sales"), &[json!(i + 1)]);
    }
    for k in 0..2 {
        fresh(&n, 0, &cell_q(&format!("K{k}"), "Total", "Sales"), &[json!(totals[k])]);
    }
    drop(n);
    t.end();
}

/// Hazard: as above for a whole cube: made through a node that may lead
/// neither the catalog nor the shard the cube lands on, and written
/// through it at once.
#[test]
fn a_cube_made_and_written_at_once_through_each_node() {
    let t = three(0);
    let n = t.refs();
    for i in 0..12 {
        let (via, k) = (n[i % 3], format!("New{i}"));
        via.ok("POST", "/Cubes", cube(&k));
        let s = via.write(&k, "R1", "Sales", i as u64 + 1);
        assert_eq!(s, 204, "the write of the cube {k} made a moment before through the same node");
        let s = via.write(&k, "R2", "Note", format!("of {k}"));
        assert_eq!(s, 204, "the second write of the cube {k}");
        let got = via.mdx(&cell_q(&k, "Total", "Sales"));
        assert!(same_all(&got, &[json!(i + 1)]), "{k}: {got:?}");
    }
    for i in 0..12 {
        let k = format!("New{i}");
        fresh(&n, i % 3, &cell_q(&k, "Total", "Sales"), &[json!(i + 1)]);
        fresh(&n, i % 3, &cell_q(&k, "R2", "Note"), &[json!(format!("of {k}"))]);
    }
    drop(n);
    t.end();
}

/// Hazard: a node that was away catching up from the logs of two groups
/// that reach it apart: cell writes made before an element (or a cube)
/// was deleted applied after it was made again, so that old cells show in
/// the new element or cube. The node is then restarted on its own files,
/// which it puts in order again by itself, and so is the whole cluster.
#[test]
fn a_node_away_while_an_element_and_a_cube_were_deleted_and_made_again() {
    let mut t = three(2);
    {
        let n = t.refs();
        for k in ["K0", "K1"] {
            n[0].put(k, "R1", "Sales", 5);
            n[0].put(k, "R1", "Note", "first");
            n[0].put(k, "R0", "Sales", 1);
        }
        assert_eq!(agreed(&n, &cell_q("K1", "Total", "Sales")), vec![json!(6)]);
        caught_up(&n);
    }
    t.stop(2);
    {
        let n = t.refs();
        put_soon(n[0], "K0", "R1", "Sales", 6);
        n[1].delete(&format!("{ELEMENTS}('R1')"));
        n[0].ok("POST", ELEMENTS, json!({ "Name": "R1", "Type": "Numeric" }));
        n[0].ok("POST", EDGES, json!({ "ParentName": "Total", "ComponentName": "R1", "Weight": 1 }));
        put_soon(n[1], "K0", "R1", "Sales", 7);
        put_soon(n[0], "K1", "R2", "Sales", 50);
        n[0].delete("/Cubes('K1')");
        n[1].ok("POST", "/Cubes", cube("K1"));
        put_soon(n[0], "K1", "R0", "Sales", 3);
    }
    let check = |n: &[&Node], when: &str| {
        assert_eq!(agreed(n, &cell_q("K0", "R1", "Sales")), vec![json!(7)], "{when}");
        assert_eq!(agreed(n, &cell_q("K0", "R1", "Note")), vec![json!("")], "{when}");
        assert_eq!(agreed(n, &cell_q("K0", "Total", "Sales")), vec![json!(8)], "{when}");
        assert_eq!(agreed(n, &cell_q("K1", "Total", "Sales")), vec![json!(3)], "{when}");
        assert_eq!(agreed(n, &cell_q("K1", "R1", "Note")), vec![json!("")], "{when}");
        for x in n {
            let got = x.mdx(&cell_q("K1", "R2", "Sales"));
            assert_eq!(got, vec![Value::Null], "{when}: a cell of the deleted cube on {}", x.http);
        }
    };
    let c = t.cl.start(2, t.dir.path());
    t.nodes.push(c);
    check(&t.refs(), "caught up");
    t.stop(2);
    let c = t.cl.start(2, t.dir.path());
    t.nodes.push(c);
    check(&t.refs(), "restarted");
    let Three { nodes, cl, dir, _turn } = t;
    stop(nodes);
    let nodes: Vec<Node> = [2, 1, 0].iter().map(|i| cl.start(*i, dir.path())).collect();
    check(&nodes.iter().collect::<Vec<_>>(), "all restarted");
    stop(nodes);
}

/// Hazard: an entry applied twice on a node: amounts added to a cell
/// (unlike values set) show it. A node is stopped between increments and
/// started again (its groups apply again what its database had not kept),
/// then the whole cluster is restarted: the cell is the number of
/// increments on every node.
#[test]
fn increments_are_counted_once_over_restarts() {
    let mut t = three(1);
    let bump = |x: &Node, times: usize| {
        for _ in 0..times {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let (s, v) = x.call(
                    "POST",
                    concat!("/Processes('Bump')/", schema_alias!(), ".ExecuteWithReturn"),
                    Some(json!({})),
                );
                if s == 201 && v["ProcessExecuteStatusCode"] == "CompletedSuccessfully" {
                    break;
                }
                // (A run that failed added nothing: it is one transaction.)
                assert!(Instant::now() < deadline, "the process did not run: {s} {v}");
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };
    let q = cell_q("K0", "R0", "Sales");
    {
        let n = t.refs();
        n[0].ok(
            "POST",
            "/Processes",
            json!({ "Name": "Bump", "PrologProcedure": "CellIncrementN(1, 'K0', 'R0', 'Sales');" }),
        );
        caught_up(&n);
        bump(n[0], 10);
        bump(n[2], 5);
        assert_eq!(agreed(&n, &q), vec![json!(15)]);
    }
    t.stop(2);
    bump(&t.nodes[1], 10);
    let c = t.cl.start(2, t.dir.path());
    t.nodes.push(c);
    bump(&t.nodes[2], 5);
    assert_eq!(agreed(&t.refs(), &q), vec![json!(30)]);
    // The leader of the shard stopped and started as well.
    let leader = (0..3).find(|i| t.nodes[*i].leads("shard 0")).unwrap_or(0);
    let id = IDS.iter().position(|id| t.nodes[leader].status()["Node"] == *id).unwrap();
    t.stop(leader);
    bump(&t.nodes[0], 5);
    let back = t.cl.start(id, t.dir.path());
    t.nodes.push(back);
    assert_eq!(agreed(&t.refs(), &q), vec![json!(35)]);
    let Three { nodes, cl, dir, _turn } = t;
    stop(nodes);
    let nodes: Vec<Node> = [1, 2, 0].iter().map(|i| cl.start(*i, dir.path())).collect();
    let n: Vec<&Node> = nodes.iter().collect();
    assert_eq!(agreed(&n, &q), vec![json!(35)], "after the whole cluster restarted");
    bump(n[1], 1);
    fresh(&n, 1, &q, &[json!(36)]);
    drop(n);
    stop(nodes);
}

// ---------------------------------------------------------------------------
// Damaged files of a stopped node
// ---------------------------------------------------------------------------

/// What a node is to do with a damaged file when it is started.
#[derive(PartialEq, Clone, Copy)]
enum Expect {
    /// Start, and get from the others what it lost (a write cut short at
    /// the end of a log is cut away: docs/storage-and-recovery.md,
    /// "Recovery").
    Repairs,
    /// Not start, saying why (damage in the middle of a log, a checkpoint
    /// or a vote that cannot be read: the same section).
    Refuses,
    /// Either of the two; never a panic, never other data.
    Either,
}

/// Runs the process `Bump` (one added to K0's R5) so many times.
#[track_caller]
fn bump(x: &Node, times: usize) {
    for _ in 0..times {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (s, v) =
                x.call("POST", concat!("/Processes('Bump')/", schema_alias!(), ".ExecuteWithReturn"), Some(json!({})));
            if s == 201 && v["ProcessExecuteStatusCode"] == "CompletedSuccessfully" {
                break;
            }
            assert!(Instant::now() < deadline, "the process did not run: {s} {v}");
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

/// Three nodes with cells in K0 (shard 0) and K1 (shard 1), some of them
/// amounts added (applied twice, they would show). Node `victim` is
/// stopped (after `before_stop`), `damage` is done to its data folder,
/// the others take more writes, and the node is started again:
///
/// * it never panics;
/// * if it does not start, the others go on as before, and the node joins
///   again once its data folder is removed (what the refusal and
///   docs/storage-and-recovery.md tell the operator to do);
/// * once it runs, every node answers every cell of both cubes alike and
///   as written, and writes through the node are taken and seen everywhere.
fn damaged(
    victim: usize,
    snapshot_every: u64,
    expect: Expect,
    before_stop: impl FnOnce(&Node),
    damage: impl FnOnce(&Path),
) {
    let mut t = three_with(2, 3, snapshot_every);
    let (k0, k1) = (cell_q("K0", "Total", "Sales"), cell_q("K1", "Total", "Sales"));
    {
        let n = t.refs();
        n[0].ok(
            "POST",
            "/Processes",
            json!({ "Name": "Bump", "PrologProcedure": "CellIncrementN(1, 'K0', 'R5', 'Sales');" }),
        );
        caught_up(&n);
        for i in 0..4 {
            put_soon(n[i % 3], "K0", &format!("R{i}"), "Sales", i as u64 + 1);
        }
        put_soon(n[1], "K0", "R2", "Note", "kept");
        put_soon(n[2], "K1", "R0", "Sales", 10);
        for i in 1..=12 {
            put_soon(n[i % 3], "K0", "R4", "Sales", i as u64);
        }
        bump(n[1], 5);
        assert_eq!(agreed(&n, &k0), vec![json!(27)]);
        assert_eq!(agreed(&n, &k1), vec![json!(10)]);
        caught_up(&n);
        let applied = |x: &Node| (x.db().applied_lsn(Some(0)), x.db().applied_lsn(Some(1)));
        wait_until("every shard applied on every node", || n.iter().all(|x| applied(x) == applied(n[0])));
        before_stop(n[victim]);
    }
    t.stop(victim);
    let folder = t.dir.path().join(IDS[victim]);
    damage(&folder);
    {
        let n = t.refs();
        put_soon(n[0], "K0", "R0", "Sales", 100);
        bump(n[1], 2);
        put_soon(n[1], "K1", "R1", "Sales", 20);
        fresh(&n, 1, &k1, &[json!(30)]);
        assert_eq!(agreed(&n, &k0), vec![json!(128)]);
    }
    let node = match t.cl.try_start(victim, t.dir.path()) {
        Ok(node) => {
            assert!(expect != Expect::Refuses, "the node started on its damaged folder");
            println!("the node started on its damaged folder");
            node
        }
        Err(why) => {
            assert!(!why.starts_with("PANIC"), "the start panicked: {why}");
            assert!(expect != Expect::Repairs, "the node did not start: {why}");
            assert!(why.len() > 10, "a refusal that says why: {why:?}");
            println!("the node did not start: {why}");
            // The others are not held up by the node that is down.
            let n = t.refs();
            assert_eq!(agreed(&n, &k0), vec![json!(128)]);
            put_soon(n[0], "K1", "R2", "Sales", 0);
            // Its folder removed, the node joins again.
            std::fs::remove_dir_all(&folder).unwrap();
            t.cl.start(victim, t.dir.path())
        }
    };
    t.nodes.push(node);
    let n = t.refs();
    assert_eq!(agreed(&n, &k0), vec![json!(128)], "K0 once the node is back");
    assert_eq!(agreed(&n, &k1), vec![json!(30)], "K1 once the node is back");
    assert_eq!(agreed(&n, &cell_q("K0", "R2", "Note")), vec![json!("kept")]);
    for k in ["K0", "K1"] {
        agreed(&n, &grid_q(k));
    }
    // Writes through the node that was damaged.
    put_soon(n[2], "K0", "R1", "Sales", 200);
    fresh(&n, 2, &k0, &[json!(326)]);
    bump(n[2], 1);
    fresh(&n, 2, &cell_q("K0", "R5", "Sales"), &[json!(8)]);
    let stored = |x: &Node, k: &str| x.db().model().cube(k).unwrap().stored_cells();
    for k in ["K0", "K1"] {
        wait_until("as many cells stored on every node", || n.iter().all(|x| stored(x, k) == stored(n[0], k)));
    }
    drop(n);
    t.end();
}

fn raft_log(folder: &Path, group: &str) -> PathBuf {
    folder.join("raft").join(group).join("raft.log")
}

fn flip(path: &Path, at: usize) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[at] ^= 0x55;
    std::fs::write(path, bytes).unwrap();
}

/// Hazard: a write to a shard's consensus log cut short (the last entry
/// half written): the node cuts it away and gets the entry again.
#[test]
fn a_shard_consensus_log_cut_in_its_last_entry_is_repaired() {
    damaged(
        2,
        0,
        Expect::Repairs,
        |_| {},
        |folder| {
            let log = raft_log(folder, "shard-0");
            let (at, len) = *frames(&log).last().unwrap();
            cut(&log, (at + len / 2) as u64);
        },
    );
}

/// Hazard: a consensus log whose last entry reads as zeros (a file grown
/// by the system and not yet written when the node stopped: a length and a
/// checksum of zero pass for an empty entry). The zeros are a write cut
/// short: the node cuts them away and gets the entry again, as for a last
/// entry half written.
#[test]
fn a_shard_consensus_log_ending_in_zeros_is_repaired() {
    damaged(
        2,
        0,
        Expect::Repairs,
        |_| {},
        |folder| {
            let log = raft_log(folder, "shard-0");
            let mut bytes = std::fs::read(&log).unwrap();
            let (at, len) = *frames(&log).last().unwrap();
            bytes[at..at + len].fill(0);
            bytes.extend_from_slice(&[0; 64]);
            std::fs::write(&log, bytes).unwrap();
        },
    );
}

/// Hazard: as above for the catalog's consensus log, on the node that led
/// the catalog.
#[test]
fn the_catalog_consensus_log_of_its_leader_cut_in_its_last_entry_is_repaired() {
    damaged(
        0,
        0,
        Expect::Repairs,
        |_| {},
        |folder| {
            let log = raft_log(folder, "catalog");
            let (at, len) = *frames(&log).last().unwrap();
            assert!(len > 12);
            cut(&log, (at + len - 3) as u64);
        },
    );
}

/// Hazard: bytes that are no entry after the end of every consensus log
/// (a file grown before its bytes were written): cut away, not read.
#[test]
fn garbage_after_the_end_of_every_consensus_log_is_cut_away() {
    damaged(
        1,
        0,
        Expect::Repairs,
        |_| {},
        |folder| {
            for group in ["catalog", "shard-0", "shard-1", "shard-2"] {
                let log = raft_log(folder, group);
                let mut bytes = std::fs::read(&log).unwrap();
                bytes.extend_from_slice(&[0xAB; 37]);
                bytes.extend_from_slice(&[0, 0, 0, 0, 0xff, 0xff, 0xff, 0x7f]);
                std::fs::write(&log, bytes).unwrap();
            }
        },
    );
}

/// Hazard: a byte changed in the middle of a shard's consensus log, whole
/// entries after it: cut there, entries the node acknowledged would be
/// dropped; read on, a damaged entry would be applied or sent. The node
/// refuses to start, and joins again without its folder.
#[test]
fn a_byte_changed_in_the_middle_of_a_shard_consensus_log_is_refused() {
    damaged(
        2,
        0,
        Expect::Refuses,
        |_| {},
        |folder| {
            let log = raft_log(folder, "shard-0");
            let all = frames(&log);
            assert!(all.len() > 8, "{all:?}");
            let (at, len) = all[all.len() / 2];
            flip(&log, at + 8 + (len - 8) / 2);
        },
    );
}

/// Hazard: as above for the catalog's consensus log.
#[test]
fn a_byte_changed_in_the_middle_of_the_catalog_consensus_log_is_refused() {
    damaged(
        1,
        0,
        Expect::Refuses,
        |_| {},
        |folder| {
            let log = raft_log(folder, "catalog");
            let all = frames(&log);
            assert!(all.len() > 4, "{all:?}");
            let (at, len) = all[2];
            flip(&log, at + 8 + (len - 8) / 2);
        },
    );
}

/// Hazard: the last entry of a consensus log there twice (a write done
/// again after a crash): the entry must not be applied twice (the log
/// holds amounts added), nor the log take the copy for a later entry.
#[test]
fn a_consensus_log_with_its_last_entry_twice() {
    damaged(
        2,
        0,
        Expect::Either,
        |_| {},
        |folder| {
            let log = raft_log(folder, "shard-0");
            let mut bytes = std::fs::read(&log).unwrap();
            let (at, len) = *frames(&log).last().unwrap();
            let copy = bytes[at..at + len].to_vec();
            bytes.extend_from_slice(&copy);
            std::fs::write(&log, bytes).unwrap();
        },
    );
}

/// Hazard: a block of zeros in the middle of a consensus log (a block the
/// disk never wrote): a length of zero and a checksum of zero pass for an
/// empty entry.
#[test]
fn a_consensus_log_with_an_entry_of_zeros_in_its_middle() {
    damaged(
        2,
        0,
        Expect::Either,
        |_| {},
        |folder| {
            let log = raft_log(folder, "shard-0");
            let mut bytes = std::fs::read(&log).unwrap();
            let all = frames(&log);
            let (at, len) = all[all.len() / 2];
            bytes[at..at + len].fill(0);
            std::fs::write(&log, bytes).unwrap();
        },
    );
}

/// Hazard: an entry missing from the middle of a consensus log, the ones
/// around it whole (their checksums match): the log has a gap no checksum
/// shows, and what it holds after the gap must not be taken for (or sent
/// as) the entries at other places.
#[test]
fn a_consensus_log_with_an_entry_missing_from_its_middle() {
    damaged(
        2,
        0,
        Expect::Either,
        |_| {},
        |folder| {
            let log = raft_log(folder, "shard-0");
            let mut bytes = std::fs::read(&log).unwrap();
            let all = frames(&log);
            let (at, len) = all[all.len() / 2];
            bytes.drain(at..at + len);
            std::fs::write(&log, bytes).unwrap();
        },
    );
}

/// Hazard: a vote that cannot be read taken for no vote: the node would
/// vote again in a term it has voted in. It must not start on it.
#[test]
fn a_vote_that_cannot_be_read_stops_the_node() {
    damaged(
        2,
        0,
        Expect::Refuses,
        |_| {},
        |folder| {
            let vote = folder.join("raft").join("catalog").join("vote");
            assert!(vote.exists());
            std::fs::write(&vote, [0xff, 0x00, 0xff, 0x13, 0x37]).unwrap();
        },
    );
}

/// Hazard: a shard's consensus log gone while the database's own files
/// hold what it applied: started with an empty log, the node is sent the
/// shard's entries from the first, and must not apply again those it has
/// applied (amounts would be added twice).
#[test]
fn a_shard_consensus_log_that_is_gone() {
    damaged(
        2,
        0,
        Expect::Either,
        |_| {},
        |folder| {
            std::fs::remove_file(raft_log(folder, "shard-0")).unwrap();
        },
    );
}

/// Hazard: the last record of the database's own log of a shard cut short
/// while the consensus log holds its entry: the record is cut away and the
/// entry applied again, once.
#[test]
fn a_database_log_cut_in_its_last_record_is_applied_again_from_the_consensus_log() {
    damaged(
        2,
        0,
        Expect::Repairs,
        |_| {},
        |folder| {
            let logs = files(&folder.join("shards").join("0"), "sdtl");
            let log = logs.last().unwrap();
            let len = std::fs::metadata(log).unwrap().len();
            assert!(len > 100, "{len}");
            cut(log, len - 5);
        },
    );
}

/// Hazard: a byte changed in the middle of the database's own log of a
/// shard: whole records follow, so the open stops (cut there, or read on,
/// the node's copy would differ from what it acknowledged).
#[test]
fn a_byte_changed_in_the_middle_of_a_database_log_is_refused() {
    damaged(
        2,
        0,
        Expect::Refuses,
        |_| {},
        |folder| {
            let logs = files(&folder.join("shards").join("0"), "sdtl");
            let log = logs.last().unwrap();
            let len = std::fs::metadata(log).unwrap().len() as usize;
            assert!(len > 400, "{len}");
            flip(log, len / 2);
        },
    );
}

/// Hazard: a checkpoint that cannot be read: the logs before it are gone,
/// so opened without it the node would have an empty catalog and serve
/// that. The open stops; the node joins again without its folder.
#[test]
fn a_damaged_checkpoint_stops_the_node() {
    damaged(
        2,
        0,
        Expect::Refuses,
        |victim| {
            victim.db().checkpoint().unwrap();
        },
        |folder| {
            let checkpoints = files(folder, "sdcp");
            let newest = checkpoints.last().expect("a checkpoint");
            let len = std::fs::metadata(newest).unwrap().len() as usize;
            flip(newest, len / 2);
        },
    );
}

/// Hazard: a clean loss no checksum shows: the leader's consensus log of a
/// shard loses its last entry whole (a file system that kept an older
/// length). The others have the entry; the node must end with it again
/// and never have the others drop it.
#[test]
fn the_last_entry_lost_whole_from_the_consensus_log_of_the_leader() {
    damaged(
        0,
        0,
        Expect::Either,
        |_| {},
        |folder| {
            let log = raft_log(folder, "shard-0");
            let (at, _) = *frames(&log).last().unwrap();
            cut(&log, at as u64);
        },
    );
}

/// Hazard: the snapshot a group keeps (it stands for the entries purged
/// from the log) is damaged: its description cannot be read. The node
/// must not start from nothing in its place and serve that.
#[test]
fn a_snapshot_whose_description_cannot_be_read() {
    damaged(
        2,
        5,
        Expect::Either,
        |_| {},
        |folder| {
            let mut done = 0;
            for group in ["catalog", "shard-0"] {
                let meta = folder.join("raft").join(group).join("snapshot.meta");
                if meta.exists() {
                    std::fs::write(&meta, [0xff, 0x00, 0xff, 0x13, 0x37]).unwrap();
                    done += 1;
                }
            }
            assert!(done > 0, "no group had a snapshot");
        },
    );
}

/// Hazard: as above, the image itself damaged (and the record of what was
/// purged with it): what the node kept of the purged entries is its
/// database's own files, which must do.
#[test]
fn a_snapshot_image_that_is_damaged() {
    damaged(
        2,
        5,
        Expect::Either,
        |_| {},
        |folder| {
            let mut done = 0;
            for group in ["catalog", "shard-0"] {
                for image in files(&folder.join("raft").join(group), "data") {
                    let len = std::fs::metadata(&image).unwrap().len() as usize;
                    flip(&image, len / 2);
                    flip(&image, len / 3);
                    done += 1;
                }
            }
            assert!(done > 0, "no group had a snapshot image");
        },
    );
}

/// Hazard: the whole cluster is stopped, and one node's consensus log of
/// a shard has lost its last entry, a write that was acknowledged. That
/// node is started first, then one more (a majority, one of them without
/// the entry), then the last: the write is there on every node, whoever
/// leads.
#[test]
fn an_acknowledged_write_survives_one_node_losing_its_last_entry() {
    let t = three(1);
    let n = t.refs();
    for i in 0..4 {
        put_soon(n[i % 3], "K0", &format!("R{i}"), "Sales", i as u64 + 1);
    }
    put_soon(n[1], "K0", "R4", "Sales", 77);
    assert_eq!(agreed(&n, &cell_q("K0", "Total", "Sales")), vec![json!(87)]);
    let last = |x: &Node| {
        let s = x.status();
        let g = s["Groups"].as_array().unwrap().iter().find(|g| g["Group"] == "shard 0").unwrap().clone();
        (g["LastLogIndex"].as_u64(), g["AppliedIndex"].as_u64())
    };
    wait_until("the entry on every node", || n.iter().all(|x| last(x) == last(n[0]) && last(x).0 == last(x).1));
    drop(n);
    let Three { nodes, cl, dir, _turn } = t;
    stop(nodes);
    let log = raft_log(&dir.path().join("c"), "shard-0");
    let (at, _) = *frames(&log).last().unwrap();
    cut(&log, at as u64);
    let mut nodes = vec![cl.start(2, dir.path()), cl.start(0, dir.path())];
    {
        let n: Vec<&Node> = nodes.iter().collect();
        assert_eq!(agreed(&n, &cell_q("K0", "R4", "Sales")), vec![json!(77)], "with two nodes back");
        assert_eq!(agreed(&n, &cell_q("K0", "Total", "Sales")), vec![json!(87)]);
        put_soon(n[0], "K0", "R5", "Sales", 3);
        fresh(&n, 0, &cell_q("K0", "Total", "Sales"), &[json!(90)]);
    }
    nodes.push(cl.start(1, dir.path()));
    let n: Vec<&Node> = nodes.iter().collect();
    assert_eq!(agreed(&n, &cell_q("K0", "R4", "Sales")), vec![json!(77)], "with every node back");
    assert_eq!(agreed(&n, &cell_q("K0", "Total", "Sales")), vec![json!(90)]);
    agreed(&n, &grid_q("K0"));
    drop(n);
    stop(nodes);
}

// ---------------------------------------------------------------------------
// The peer port
// ---------------------------------------------------------------------------

/// The place among `IDS` of the node leading a group, as the nodes say.
#[track_caller]
fn leader_of(nodes: &[&Node], group: &str) -> usize {
    let mut found = None;
    wait_until("a leader of the group", || {
        found = nodes.iter().position(|x| x.leads(group));
        found.is_some()
    });
    let id = nodes[found.unwrap()].status()["Node"].as_str().unwrap().to_string();
    IDS.iter().position(|x| *x == id).unwrap()
}

/// What the nodes say of their groups: term, last entry and leader of
/// each, node by node.
fn groups(nodes: &[&Node]) -> Vec<Vec<(u64, u64, String)>> {
    nodes
        .iter()
        .map(|x| {
            x.status()["Groups"]
                .as_array()
                .unwrap()
                .iter()
                .map(|g| {
                    (g["Term"].as_u64().unwrap(), g["LastLogIndex"].as_u64().unwrap_or(0), g["Leader"].to_string())
                })
                .collect()
        })
        .collect()
}

/// Hazard: bytes that are no message of the nodes (noise, another
/// protocol's opening, lengths of gigabytes, messages out of place)
/// reaching a peer port: a thread stuck on them, memory taken for the
/// length they claim, or a node that stops. Each is closed at once, and
/// the cluster goes on.
#[test]
fn garbage_on_the_peer_port_is_closed_and_the_nodes_go_on() {
    let t = three(1);
    let n = t.refs();
    let mut payloads: Vec<(&str, Vec<u8>)> = vec![
        ("noise", vec![0xff; 64]),
        ("a web request", b"GET / HTTP/1.1\r\nHost: node\r\n\r\n".to_vec()),
        ("the opening of an encrypted session", vec![0x16, 0x03, 0x01, 0x02, 0x00, 0x01, 0x00, 0x01, 0xfc, 0x03, 0x03]),
        ("a length of 4 GB", vec![0xff, 0xff, 0xff, 0xff]),
        ("a length just over a greeting's", ((64u32 << 10) + 1).to_le_bytes().to_vec()),
        ("an empty frame", vec![0, 0, 0, 0]),
        ("a frame that is no message", vec![5, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff]),
    ];
    let out_of_place = [
        json!("Ok"),
        json!("Clock"),
        json!({ "NoSuch": 1 }),
        json!([1, 2, 3]),
        json!({ "Proof": { "mac": [1, 2, 3] } }),
        json!({ "CatalogPosition": { "db": DB } }),
        json!({ "Greet": { "node": "a" } }),
        json!({ "Greet": { "node": 5, "nonce": "x" } }),
    ];
    for m in &out_of_place {
        payloads.push(("a message out of place", Raw::frame(m)));
    }
    for port in &t.cl.peer_ports {
        for (what, bytes) in &payloads {
            let mut raw = Raw::connect(*port);
            raw.0.write_all(bytes).unwrap();
            let closed = raw.closed_within(3);
            assert!(closed.is_some(), "{what} ({bytes:?}) was not closed within 3 s");
        }
    }
    works(&n, "K0", 1.0);
    // And a node still takes a peer that knows the secret.
    let mut raw = Raw::admitted(t.cl.peer_ports[1], "a");
    assert!(raw.ask(&json!("Clock"))["ClockAt"].as_u64().is_some());
    drop(n);
    t.end();
}

/// Hazard: a connection that never finishes its greeting (half a frame,
/// nothing at all, a byte now and then) holding a thread of the node for
/// ever. Each is dropped at the deadline of the handshake (5 s:
/// docs/configuration.md, `Secret`), however its bytes come, and the
/// cluster works meanwhile.
#[test]
fn a_greeting_that_never_ends_is_dropped_at_the_deadline() {
    let t = three(1);
    let n = t.refs();
    let port = t.cl.peer_ports[0];
    let began = Instant::now();
    let mut half = Raw::connect(port);
    half.0.write_all(&[200, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]).unwrap();
    let mut silent = Raw::connect(port);
    let mut slow = Raw::connect(port);
    let dripping = slow.0.try_clone().unwrap();
    let drip = std::thread::spawn(move || {
        let mut s = dripping;
        let greeting = Raw::frame(&json!({ "Greet": { "node": "b", "nonce": vec![7u8; 32] } }));
        for b in greeting.iter().cycle().take(40) {
            if s.write_all(&[*b]).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    });
    works(&n, "K0", 1.0);
    for (what, raw) in [("half a frame", &mut half), ("silent", &mut silent), ("a byte now and then", &mut slow)] {
        let closed = raw.closed_within(9);
        assert!(closed.is_some(), "the connection ({what}) was still open {:?} after it was made", began.elapsed());
    }
    assert!(began.elapsed() >= Duration::from_secs(3), "dropped before the deadline: {:?}", began.elapsed());
    assert!(began.elapsed() < Duration::from_secs(9), "{:?}", began.elapsed());
    drip.join().unwrap();
    works(&n, "K0", 10.0);
    drop(n);
    t.end();
}

/// Hazard: a peer admitted without knowing the secret: by a proof that is
/// wrong, one made with another secret, the node's own proof sent back to
/// it, a proof recorded from an earlier connection and played again, a
/// proof made for another node's name, a name that is no member's, a
/// nonce of the wrong size, or a request sent in place of the proof.
/// None is admitted (no request of theirs is answered), and the node's
/// answers never repeat a nonce.
#[test]
fn a_peer_that_cannot_prove_the_secret_is_not_admitted() {
    let t = three(1);
    let n = t.refs();
    let port = t.cl.peer_ports[0];
    let nonce: Vec<u8> = (0..32u8).collect();
    // What the node answers to a greeting, then to what is sent in place
    // of a right proof: never `Ok`, and no request is answered after it.
    let refused = |what: &str, node: &str, nonce: &[u8], second: &dyn Fn(&Value) -> Option<Value>| -> Option<Value> {
        let mut raw = Raw::connect(port);
        assert!(raw.send(&json!({ "Greet": { "node": node, "nonce": nonce } })));
        let prove = raw.recv().unwrap_or(None);
        if let Some(p) = &prove {
            if let Some(next) = second(p) {
                let _ = raw.send(&next);
                let answer = raw.recv().unwrap_or(None);
                assert_ne!(answer, Some(json!("Ok")), "{what}: admitted");
                assert!(answer.as_ref().is_none_or(|a| a.get("ClockAt").is_none()), "{what}: answered {answer:?}");
            }
        }
        let _ = raw.send(&json!("Clock"));
        let after = raw.recv().unwrap_or(None);
        assert!(after.as_ref().is_none_or(|a| a.get("ClockAt").is_none()), "{what}: a request was answered: {after:?}");
        assert!(raw.closed_within(3).is_some(), "{what}: the connection stayed open");
        prove
    };
    let proof = |mac: Vec<u8>| Some(json!({ "Proof": { "mac": mac } }));
    let p = refused("a proof of zeros", "b", &nonce, &|_| proof(vec![0; 32])).expect("a member is answered");
    assert_eq!(bytes_of(&p["Prove"]["nonce"]).len(), 32, "{p}");
    refused("a proof made with another secret", "b", &nonce, &|p| {
        proof(hmac("another-secret-altogether", CONNECTING, "b", &bytes_of(&p["Prove"]["nonce"]), &nonce))
    });
    refused("the node's own proof sent back", "b", &nonce, &|p| proof(bytes_of(&p["Prove"]["mac"])));
    refused("the proof of the node reached, made by the peer", "b", &nonce, &|p| {
        proof(hmac(secret(), REACHED, "b", &nonce, &bytes_of(&p["Prove"]["nonce"])))
    });
    refused("a proof with the nonces the other way round", "b", &nonce, &|p| {
        proof(hmac(secret(), CONNECTING, "b", &nonce, &bytes_of(&p["Prove"]["nonce"])))
    });
    refused("a proof made for another node's name", "b", &nonce, &|p| {
        proof(hmac(secret(), CONNECTING, "c", &bytes_of(&p["Prove"]["nonce"]), &nonce))
    });
    refused("a request in place of the proof", "b", &nonce, &|_| Some(json!("Clock")));
    refused("an empty proof", "b", &nonce, &|_| proof(vec![]));
    // A proof recorded from a connection that was admitted, played again
    // on a new one with the same greeting: the node's nonce is another.
    let recorded = std::cell::RefCell::new((Vec::new(), Vec::new()));
    {
        let mut raw = Raw::connect(port);
        assert!(raw.send(&json!({ "Greet": { "node": "b", "nonce": nonce } })));
        let prove = raw.recv().unwrap().unwrap();
        let theirs = bytes_of(&prove["Prove"]["nonce"]);
        let mac = hmac(secret(), CONNECTING, "b", &theirs, &nonce);
        assert!(raw.send(&json!({ "Proof": { "mac": mac } })));
        assert_eq!(raw.recv().unwrap(), Some(json!("Ok")), "the right proof is taken");
        *recorded.borrow_mut() = (theirs, mac);
    }
    refused("a recorded proof played again", "b", &nonce, &|p| {
        assert_ne!(bytes_of(&p["Prove"]["nonce"]), recorded.borrow().0, "the node used a nonce twice");
        proof(recorded.borrow().1.clone())
    });
    // Greetings that get no proof from the node at all.
    for (what, node, nonce) in [
        ("a name that is no member's", "z", nonce.clone()),
        ("an empty name", "", nonce.clone()),
        ("a nonce of 31 bytes", "b", nonce[..31].to_vec()),
        ("a nonce of 33 bytes", "b", [&nonce[..], &[1]].concat()),
        ("no nonce", "b", vec![]),
    ] {
        let answer = refused(what, node, &nonce, &|_| None);
        assert!(answer.as_ref().is_none_or(|a| a.get("Prove").is_none()), "{what}: the node proved itself: {answer:?}");
    }
    works(&n, "K0", 1.0);
    drop(n);
    t.end();
}

/// Hazard: more connections that have not shown the secret than a node
/// takes at once (64: docs/configuration.md, `Secret`), each holding a
/// thread: those beyond are closed as they come, the rest at the
/// deadline; the cluster keeps working, and a peer that knows the secret
/// is taken again afterwards.
#[test]
fn more_unproven_connections_than_a_node_takes_at_once() {
    let t = three(1);
    let n = t.refs();
    let port = t.cl.peer_ports[0];
    let began = Instant::now();
    let mut idle: Vec<Raw> = (0..150).map(|_| Raw::connect(port)).collect();
    // Which of them the node has closed a moment later.
    let closed = |idle: &mut Vec<Raw>| -> usize {
        let mut gone = 0;
        for raw in idle.iter_mut() {
            raw.0.set_nonblocking(true).unwrap();
            let mut b = [0u8; 16];
            match raw.0.read(&mut b) {
                Ok(0) => gone += 1,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => gone += 1,
            }
        }
        gone
    };
    let mut gone = 0;
    wait_until("the connections beyond the limit to be closed", || {
        gone = closed(&mut idle);
        gone >= 150 - 64 - 8
    });
    assert!(began.elapsed() < Duration::from_secs(4), "closed only as the deadline came: {:?}", began.elapsed());
    assert!(gone <= 150 - 32, "{gone} of 150 were closed at once: fewer than the limit were kept");
    // The cluster works while the rest are held.
    put_soon(n[1], "K0", "R0", "Sales", 5);
    fresh(&n, 1, &cell_q("K0", "R0", "Sales"), &[json!(5)]);
    // All are closed by the deadline, and the node takes peers again.
    wait_until("every unproven connection to be closed", || closed(&mut idle) == 150);
    assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
    drop(idle);
    let mut raw = Raw::admitted(port, "c");
    assert!(raw.ask(&json!("Clock"))["ClockAt"].as_u64().is_some());
    works(&n, "K0", 10.0);
    drop(n);
    t.end();
}

/// Hazard: a connection that has shown the secret and then sends what is
/// no request: a frame that is no message, a length over the largest
/// frame, a message of no known kind, half a frame and then nothing. Each
/// is closed (the last when the peer closes) and the node goes on. A
/// frame that comes in two parts with a pause between, and several
/// requests in one packet, are answered whole and in order.
#[test]
fn frames_that_are_no_requests_after_the_handshake() {
    let t = three(1);
    let n = t.refs();
    let port = t.cl.peer_ports[0];
    for (what, bytes) in [
        ("a frame that is no message", vec![5, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff]),
        ("a length over the largest frame", ((1u32 << 30) + 1).to_le_bytes().to_vec()),
        ("a length of 4 GB", vec![0xff; 4]),
        ("a message of no known kind", Raw::frame(&json!({ "NoSuch": { "db": DB } }))),
        ("a request with a field of the wrong kind", Raw::frame(&json!({ "CatalogPosition": { "db": 5 } }))),
        ("an empty frame", vec![0, 0, 0, 0]),
    ] {
        let mut raw = Raw::admitted(port, "b");
        assert!(raw.ask(&json!("Clock"))["ClockAt"].as_u64().is_some());
        raw.0.write_all(&bytes).unwrap();
        assert!(raw.closed_within(3).is_some(), "{what}: the connection stayed open");
    }
    // Half a request, and the peer goes away.
    {
        let mut raw = Raw::admitted(port, "b");
        let frame = Raw::frame(&json!({ "CatalogPosition": { "db": DB } }));
        raw.0.write_all(&frame[..frame.len() / 2]).unwrap();
    }
    // A request in two parts, the second late.
    let mut raw = Raw::admitted(port, "b");
    let frame = Raw::frame(&json!({ "CatalogPosition": { "db": DB } }));
    raw.0.write_all(&frame[..3]).unwrap();
    std::thread::sleep(Duration::from_millis(700));
    raw.0.write_all(&frame[3..]).unwrap();
    let at = raw.recv().unwrap().expect("an answer to the request that came in two parts");
    assert_eq!(at["CatalogAt"].as_u64(), Some(n[0].db().last_lsn()), "{at}");
    // Five requests in one packet: five answers, in order.
    let mut packet = Vec::new();
    for _ in 0..2 {
        packet.extend(Raw::frame(&json!("Clock")));
        packet.extend(Raw::frame(&json!({ "CatalogPosition": { "db": DB } })));
    }
    packet.extend(Raw::frame(&json!("Clock")));
    raw.0.write_all(&packet).unwrap();
    let answers: Vec<Value> = (0..5).map(|_| raw.recv().unwrap().expect("an answer")).collect();
    for (i, a) in answers.iter().enumerate() {
        let kind = if i % 2 == 0 { "ClockAt" } else { "CatalogAt" };
        assert!(a.get(kind).is_some(), "answer {i} is {a}, not {kind}");
    }
    assert!(answers[0]["ClockAt"].as_u64() <= answers[4]["ClockAt"].as_u64());
    works(&n, "K0", 1.0);
    drop(n);
    t.end();
}

fn old_vote() -> Value {
    json!({ "vote": { "leader_id": { "term": 0, "node_id": 2 }, "committed": false }, "last_log_id": null })
}

/// Hazard: requests of a peer that name what is not there (a database, a
/// group, a cube, a shard, a holder of nothing) or are answers, not
/// requests: each must be answered (an error, or that it is not so), the
/// thread serving the connection must not die of it, and the connection
/// answers the next request.
#[test]
fn requests_of_a_peer_that_name_what_is_not_there_are_answered() {
    let t = three(1);
    let n = t.refs();
    put_soon(n[0], "K0", "R0", "Sales", 5);
    let leader = leader_of(&n, "shard 0");
    let other = IDS[(leader + 1) % 3];
    let mut raw = Raw::admitted(t.cl.peer_ports[leader], other);
    let old_append = json!({ "vote": { "leader_id": { "term": 0, "node_id": 2 }, "committed": true },
        "prev_log_id": null, "entries": [], "leader_commit": null });
    let errors = [
        json!({ "CatalogPosition": { "db": "Nowhere" } }),
        json!({ "Vote": { "db": "Nowhere", "group": null, "req": old_vote() } }),
        json!({ "Vote": { "db": DB, "group": 99, "req": old_vote() } }),
        json!({ "Append": { "db": DB, "group": 77, "req": old_append } }),
        json!({ "CubeCount": { "db": DB, "cube": "Nowhere" } }),
        json!({ "CubeCells": { "db": DB, "cube": "Nowhere", "start": 0, "limit": 10 } }),
        json!({ "LockCube": { "db": DB, "cube": "Nowhere", "holder": 7, "wait_ms": 0, "lease_ms": 1000, "catalog": 0 } }),
        json!({ "ReadCells": { "db": DB, "cube": "Nowhere", "coords": { "width": 0, "ids": [] }, "sandbox": null, "catalog": 0 } }),
        json!({ "ReadCells": { "db": DB, "cube": "K0", "coords": { "width": 2, "ids": [999999, 0] }, "sandbox": null, "catalog": 0 } }),
        json!({ "ReadCells": { "db": DB, "cube": "K0", "coords": { "width": 1, "ids": [0] }, "sandbox": null, "catalog": 0 } }),
        json!({ "ReadCells": { "db": DB, "cube": "K0", "coords": { "width": 4, "ids": [0, 0, 0, 0] }, "sandbox": null, "catalog": 0 } }),
        json!({ "ReadCells": { "db": DB, "cube": "K0", "coords": { "width": 2, "ids": [4294967295u32, 4294967295u32] }, "sandbox": null, "catalog": 0 } }),
        json!({ "LeafCells": { "db": DB, "cube": "Nowhere", "under": [], "catalog": 0 } }),
        json!({ "ExecuteMdx": { "db": DB, "mdx": "SELECT FROM WHERE", "strict_names": false, "identity": null, "sandbox": null, "session_subsets": [], "catalog": 0 } }),
        json!({ "ExecuteMdx": { "db": DB, "mdx": cell_q("Nowhere", "R0", "Sales"), "strict_names": false, "identity": null, "sandbox": null, "session_subsets": [], "catalog": 0 } }),
        json!({ "ExecuteMdx": { "db": "Nowhere", "mdx": cell_q("K0", "R0", "Sales"), "strict_names": false, "identity": null, "sandbox": null, "session_subsets": [], "catalog": 0 } }),
        json!({ "Execute": { "db": "Nowhere", "group": null, "ops": [], "holder": 0, "owns": [], "user": null, "catalog": 0 } }),
        json!("Ok"),
        json!({ "ClockAt": 5 }),
        json!({ "Count": 1 }),
        json!({ "Applied": true }),
        json!({ "CatalogAt": 3 }),
        json!({ "NotLeader": { "leader": null } }),
        json!({ "CellsAt": { "cells": [], "positions": [] } }),
    ];
    for ask in &errors {
        let answer = raw.ask(ask);
        assert!(answer.get("Error").is_some(), "{ask} was answered {answer}");
        assert!(raw.ask(&json!("Clock"))["ClockAt"].as_u64().is_some(), "after {ask}");
    }
    // Answered some way that is not an error: none says yes to nothing.
    let others = [
        (json!({ "ShardApplied": { "db": DB, "shard": 99, "index": 1 } }), json!({ "Applied": true })),
        (json!({ "AppliedHere": { "db": DB, "shard": 99, "index": u64::MAX } }), json!({ "Applied": true })),
        (json!({ "AppliedHere": { "db": "Nowhere", "shard": 0, "index": 1 } }), json!({ "Applied": true })),
        (json!({ "AppliedHere": { "db": DB, "shard": 0, "index": u64::MAX } }), json!({ "Applied": true })),
        (
            json!({ "RenewCube": { "db": DB, "cube": "K0", "shard": 0, "holder": 7, "lease_ms": 1000 } }),
            json!({ "Applied": true }),
        ),
        (
            json!({ "RenewCube": { "db": DB, "cube": "K0", "shard": 99, "holder": 7, "lease_ms": 1000 } }),
            json!({ "Applied": true }),
        ),
        (json!({ "UnlockCube": { "db": DB, "cube": "Nowhere", "holder": 7 } }), Value::Null),
        (json!({ "UnlockCube": { "db": DB, "cube": "K0", "holder": 7 } }), Value::Null),
        (json!({ "ChangeGroup": { "db": DB, "group": 99, "members": [] } }), json!("Ok")),
    ];
    for (ask, never) in &others {
        let answer = raw.ask(ask);
        assert_ne!(&answer, never, "{ask}");
        assert!(raw.ask(&json!("Clock"))["ClockAt"].as_u64().is_some(), "after {ask}");
    }
    // A right request is still answered rightly, and the cube is free.
    let count = raw.ask(&json!({ "CubeCount": { "db": DB, "cube": "K0" } }));
    assert_eq!(count, json!({ "Count": 1 }));
    works(&n, "K0", 1.0);
    drop(n);
    t.end();
}

/// Hazard: a page of a cube's cells asked for with numbers no page has (a
/// start past every cell, a limit of every cell there could be): memory
/// taken for the limit, or the thread serving the peer dying of it. Each
/// is answered, and pages asked for afterwards are right (a cube is moved
/// by such pages).
#[test]
fn pages_of_cells_asked_for_with_absurd_numbers() {
    let t = three(1);
    let n = t.refs();
    for i in 0..5 {
        put_soon(n[0], "K0", &format!("R{i}"), "Sales", i as u64 + 1);
    }
    let leader = leader_of(&n, "shard 0");
    let other = IDS[(leader + 1) % 3];
    let page = |start: u64, limit: u64| -> Result<Option<Value>, String> {
        let mut raw = Raw::admitted(t.cl.peer_ports[leader], other);
        assert!(raw.send(&json!({ "CubeCells": { "db": DB, "cube": "K0", "start": start, "limit": limit } })));
        raw.recv()
    };
    let cells = |v: &Result<Option<Value>, String>| {
        v.as_ref().ok().and_then(|v| v.as_ref()).and_then(|v| v["CellPage"].as_array().map(Vec::len))
    };
    assert_eq!(cells(&page(0, 100)), Some(5));
    for (start, limit) in [(u64::MAX, 10), (1 << 40, 1), (0, u64::MAX), (u64::MAX, u64::MAX), (3, u64::MAX)] {
        let answer = page(start, limit);
        let answered = matches!(&answer, Ok(Some(a)) if a.get("CellPage").is_some() || a.get("Error").is_some());
        assert!(answered, "a page from {start} of {limit} cells was answered {answer:?}");
    }
    assert_eq!(cells(&page(0, 100)), Some(5), "a page asked for afterwards");
    assert_eq!(cells(&page(0, 2)), Some(2));
    // The cube can still be moved (by pages) and written.
    let from = n[0].db().model().cube("K0").unwrap().shard();
    n[0].ok("POST", "/Cubes('K0')/saltydb.MoveToShard", json!({ "Shard": (from + 1) % 3 }));
    fresh(&n, 0, &cell_q("K0", "Total", "Sales"), &[json!(15)]);
    drop(n);
    t.end();
}

/// Hazard: a cube owned for a peer for a time no clock can hold (a wait
/// and a lease of 2^64 ms): the thread serving the peer dies adding the
/// time up, or the cube stays owned for good and takes no write again.
/// The request is answered, the cube can be given back, and is written.
#[test]
fn a_cube_owned_for_a_time_no_clock_can_hold() {
    let t = three(1);
    let n = t.refs();
    put_soon(n[0], "K0", "R0", "Sales", 5);
    let leader = leader_of(&n, "shard 0");
    let other = IDS[(leader + 1) % 3];
    let mut raw = Raw::admitted(t.cl.peer_ports[leader], other);
    assert!(raw.send(
        &json!({ "LockCube": { "db": DB, "cube": "K0", "holder": 7, "wait_ms": u64::MAX, "lease_ms": u64::MAX, "catalog": 0 } })
    ));
    let answer = raw.recv();
    let answered = matches!(&answer, Ok(Some(a)) if a.get("Locked").is_some() || a.get("Error").is_some());
    assert!(answered, "the request to own the cube was answered {answer:?}");
    let mut raw = Raw::admitted(t.cl.peer_ports[leader], other);
    let back = raw.ask(&json!({ "UnlockCube": { "db": DB, "cube": "K0", "holder": 7 } }));
    assert!(back == json!("Ok") || back.get("Error").is_some(), "{back}");
    put_soon(n[1], "K0", "R1", "Sales", 6);
    fresh(&n, 1, &cell_q("K0", "Total", "Sales"), &[json!(11)]);
    drop(n);
    t.end();
}

// ---------------------------------------------------------------------------
// Consensus messages that come late
// ---------------------------------------------------------------------------

/// Hazard: messages of a leader or candidate of an old term reaching the
/// nodes after a newer term began (delayed on the way, or sent by a node
/// that was cut off): a vote asked for, a heartbeat, entries for places
/// the log has filled since, sent to every node for the catalog and a
/// shard, twice each. None is granted or taken; no term, log or leader
/// changes, and every cell is what it was.
#[test]
fn consensus_messages_of_an_old_term_change_nothing() {
    let t = three(1);
    let n = t.refs();
    for i in 0..4 {
        put_soon(n[i % 3], "K0", &format!("R{i}"), "Sales", i as u64 + 1);
    }
    let before = agreed(&n, &grid_q("K0"));
    let mut was = Vec::new();
    wait_until("the groups at rest", || {
        was = groups(&n);
        was.iter().all(|g| *g == was[0]) && groups(&n) == was
    });
    let old = |index: u64| json!({ "leader_id": { "term": 0, "node_id": 2 }, "index": index });
    for (i, port) in t.cl.peer_ports.iter().enumerate() {
        let mut raw = Raw::admitted(*port, IDS[(i + 1) % 3]);
        for group in [Value::Null, json!(0)] {
            for _ in 0..2 {
                for last in [Value::Null, old(1_000_000)] {
                    let req = json!({ "vote": { "leader_id": { "term": 0, "node_id": 2 }, "committed": false }, "last_log_id": last });
                    let answer = raw.ask(&json!({ "Vote": { "db": DB, "group": group, "req": req } }));
                    assert_eq!(answer["VoteOk"]["vote_granted"], json!(false), "{answer}");
                    assert!(answer["VoteOk"]["vote"]["leader_id"]["term"].as_u64() >= Some(1), "{answer}");
                }
                let entries = json!([
                    { "log_id": old(1), "payload": "Blank" },
                    { "log_id": old(2), "payload": "Blank" },
                    { "log_id": old(3), "payload": "Blank" }
                ]);
                for (prev, entries, commit) in [
                    (Value::Null, json!([]), Value::Null),
                    (Value::Null, entries.clone(), old(3)),
                    (old(1), json!([]), old(1_000_000)),
                ] {
                    let req = json!({ "vote": { "leader_id": { "term": 0, "node_id": 2 }, "committed": true },
                        "prev_log_id": prev, "entries": entries, "leader_commit": commit });
                    let answer = raw.ask(&json!({ "Append": { "db": DB, "group": group, "req": req } }));
                    assert!(
                        answer["AppendOk"].get("HigherVote").is_some(),
                        "an old leader's entries were answered {answer}"
                    );
                }
            }
        }
    }
    assert_eq!(groups(&n), was, "terms, logs and leaders after the old messages");
    for x in &n {
        let got = x.mdx(&grid_q("K0"));
        assert!(same_all(&got, &before), "{got:?} after the old messages, {before:?} before");
    }
    works(&n, "K0", 1.0);
    drop(n);
    t.end();
}

/// Hazard: a heartbeat of a leader of an old term, which the consensus
/// refuses, counted all the same as word from the shard's leader. A copy
/// out of touch with its leader for over a second serves no reads (it
/// cannot know what has been committed since); the refused heartbeat of
/// a deposed leader, with the old position it had committed, must not put
/// the copy back in touch.
#[test]
fn a_refused_heartbeat_of_an_old_term_is_no_word_from_the_leader() {
    let mut t = three(1);
    {
        let n = t.refs();
        put_soon(n[0], "K0", "R0", "Sales", 5);
        assert_eq!(agreed(&n, &cell_q("K0", "R0", "Sales")), vec![json!(5)]);
    }
    // One copy stays, without the leader and without a majority.
    let leader = leader_of(&t.refs(), "shard 0");
    let stay = (leader + 1) % 3;
    let mut stopped = Vec::new();
    for i in (0..3).rev() {
        if i != stay {
            stopped.push(t.nodes.remove(i));
        }
    }
    stop(stopped);
    let node = &t.nodes[0];
    let serves = || {
        let model = node.db().model();
        node.db().serves_reads(model.cube("K0").unwrap())
    };
    wait_until("the copy to be out of touch with its leader", || !serves());
    let mut raw = Raw::admitted(t.cl.peer_ports[stay], IDS[leader]);
    let old = json!({ "leader_id": { "term": 0, "node_id": leader + 1 }, "index": 0 });
    let req = json!({ "vote": { "leader_id": { "term": 0, "node_id": leader + 1 }, "committed": true },
        "prev_log_id": null, "entries": [], "leader_commit": old });
    let answer = raw.ask(&json!({ "Append": { "db": DB, "group": 0, "req": req } }));
    assert!(answer["AppendOk"].get("HigherVote").is_some(), "the heartbeat of term 0 was answered {answer}");
    assert!(!serves(), "a copy out of touch with its leader serves reads after a heartbeat the consensus refused");
    t.end();
}

/// Hazard: a member that lost its log asks for votes in a far higher term
/// (its vote file kept, its log gone): the nodes must not grant it (their
/// logs are longer), and though the term they have seen rises and their
/// leaders stand for election again, nothing committed is lost and the
/// cluster takes writes again within a moment.
#[test]
fn a_vote_asked_for_in_a_far_higher_term_by_a_member_without_a_log() {
    let t = three(1);
    let n = t.refs();
    for i in 0..4 {
        put_soon(n[i % 3], "K0", &format!("R{i}"), "Sales", i as u64 + 1);
    }
    let before = agreed(&n, &grid_q("K0"));
    for (i, port) in t.cl.peer_ports.iter().enumerate() {
        // (As the node after this one would ask.)
        let asking = (i + 1) % 3;
        let mut raw = Raw::admitted(*port, IDS[asking]);
        for group in [Value::Null, json!(0)] {
            let req = json!({ "vote": { "leader_id": { "term": 1_000_000, "node_id": asking + 1 }, "committed": false },
                "last_log_id": null });
            let answer = raw.ask(&json!({ "Vote": { "db": DB, "group": group, "req": req } }));
            assert_eq!(answer["VoteOk"]["vote_granted"], json!(false), "a vote for a node without a log: {answer}");
        }
    }
    // Leaders again, and everything as it was.
    works(&n, "K0", 1.0);
    let after = agreed(&n, &grid_q("K0"));
    let cell = |g: &[Value], i: usize| g[i].clone();
    for i in 0..4 {
        assert!(same(&cell(&after, i), &cell(&before, i)), "cell {i}: {after:?} after, {before:?} before");
    }
    assert_eq!(agreed(&n, &cell_q("K0", "Total", "Sales")), vec![json!(1 + 2 + 3 + 4)]);
    drop(n);
    t.end();
}

// ---------------------------------------------------------------------------
// Clocks
// ---------------------------------------------------------------------------

/// Hazard: the comparison of the nodes' clocks waiting for ever on a node
/// that is down, or keeping an offset for it as if measured. With every
/// node up, each is measured within the two seconds that count as in
/// step (they share a clock here); with one down, the comparison ends in
/// time and the others are still measured.
#[test]
fn clocks_are_compared_with_a_node_down() {
    let mut t = three(1);
    let offsets = |x: &Node| -> Vec<(String, Option<i64>)> {
        x.status()["Nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| (n["Id"].as_str().unwrap().to_string(), n["ClockOffsetMs"].as_i64()))
            .collect()
    };
    let measure = |x: &Node| {
        let registry = x.registry.clone();
        within(20, "the comparison of the clocks", move || registry.cluster().unwrap().measure_clocks());
    };
    measure(&t.nodes[0]);
    let all = offsets(&t.nodes[0]);
    assert_eq!(all.len(), 3);
    for (id, offset) in &all {
        assert!(offset.is_some_and(|o| o.abs() < 2_000), "the clock of {id} measured from a: {offset:?}");
    }
    t.stop(2);
    let began = Instant::now();
    measure(&t.nodes[0]);
    assert!(began.elapsed() < Duration::from_secs(8), "{:?}", began.elapsed());
    for (id, offset) in offsets(&t.nodes[0]) {
        if id != "c" {
            assert!(offset.is_some_and(|o| o.abs() < 2_000), "the clock of {id} with c down: {offset:?}");
        }
    }
    // The node asked its time by hand answers the time, near this one's.
    let mut raw = Raw::admitted(t.cl.peer_ports[1], "a");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    let theirs = raw.ask(&json!("Clock"))["ClockAt"].as_i64().unwrap();
    assert!((theirs - now).abs() < 2_000, "{theirs} against {now}");
    t.end();
}

/// Hazard: the leaves under a place asked for by a peer with elements the
/// dimensions do not have (a node with another catalog, a frame damaged
/// on the way): the thread serving the connection must not die of it.
/// Each is answered (an error, or no leaves), as cells asked for with
/// such elements are, and the connection answers the next request.
#[test]
fn leaves_asked_for_under_elements_that_do_not_exist_are_answered() {
    let t = three(1);
    let n = t.refs();
    put_soon(n[0], "K0", "R0", "Sales", 5);
    let leader = leader_of(&n, "shard 0");
    let other = IDS[(leader + 1) % 3];
    for under in [json!([999999, 0]), json!([0, 999999]), json!([4294967295u32, 4294967295u32])] {
        let mut raw = Raw::admitted(t.cl.peer_ports[leader], other);
        let ask = json!({ "LeafCells": { "db": DB, "cube": "K0", "under": under, "catalog": 0 } });
        assert!(raw.send(&ask));
        let answer = raw.recv();
        let answered = matches!(&answer, Ok(Some(a)) if a.get("LeavesAt").is_some() || a.get("Error").is_some());
        assert!(answered, "{ask} was answered {answer:?}");
        assert!(raw.ask(&json!("Clock"))["ClockAt"].as_u64().is_some(), "after {ask}");
    }
    works(&n, "K0", 1.0);
    drop(n);
    t.end();
}

/// Hazard: as above, with too few or too many elements for the cube's
/// dimensions.
#[test]
fn leaves_asked_for_under_a_place_of_the_wrong_size_are_answered() {
    let t = three(1);
    let n = t.refs();
    put_soon(n[0], "K0", "R0", "Sales", 5);
    let leader = leader_of(&n, "shard 0");
    let other = IDS[(leader + 1) % 3];
    for under in [json!([0]), json!([]), json!([0, 0, 0, 0])] {
        let mut raw = Raw::admitted(t.cl.peer_ports[leader], other);
        let ask = json!({ "LeafCells": { "db": DB, "cube": "K0", "under": under, "catalog": 0 } });
        assert!(raw.send(&ask));
        let answer = raw.recv();
        let answered = matches!(&answer, Ok(Some(a)) if a.get("LeavesAt").is_some() || a.get("Error").is_some());
        assert!(answered, "{ask} was answered {answer:?}");
        assert!(raw.ask(&json!("Clock"))["ClockAt"].as_u64().is_some(), "after {ask}");
    }
    works(&n, "K0", 1.0);
    drop(n);
    t.end();
}

/// One node by itself with a cube and some cells, stopped; `damage` done
/// to its folder; then what its start says.
fn start_after(damage: impl FnOnce(&Path)) -> Result<(), String> {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(1, 1);
    let nodes = cl.model(dir.path(), 1, 1);
    for i in 0..6 {
        put_soon(&nodes[0], "K0", &format!("R{i}"), "Sales", i as u64 + 1);
    }
    stop(nodes);
    damage(&dir.path().join("a"));
    let started = cl.try_start(0, dir.path());
    let said = started.as_ref().map(|_| ()).map_err(String::clone);
    if let Ok(node) = started {
        stop(vec![node]);
    }
    said
}

/// Hazard: a node that does not start on a damaged file and does not say
/// which file: the operator is told to remove or restore a folder and
/// cannot tell which group's, or whether a disk is failing. A vote that
/// cannot be read stops the start; the refusal names the file, as the
/// refusals of a damaged log or checkpoint do.
#[test]
fn the_refusal_of_a_vote_that_cannot_be_read_names_the_file() {
    let said = start_after(|folder| {
        std::fs::write(folder.join("raft").join("shard-0").join("vote"), [0xff, 0x00, 0xff, 0x13, 0x37]).unwrap();
    });
    let why = said.expect_err("the node started on a vote it cannot read");
    assert!(!why.starts_with("PANIC"), "{why}");
    assert!(why.contains("vote"), "the refusal does not name the file: {why}");
}

/// Hazard: as above for an entry of zeros in the middle of a consensus
/// log (a length and a checksum of zero pass for an empty entry): the
/// refusal names the log, as that of a byte changed in its middle does.
#[test]
fn the_refusal_of_a_consensus_log_with_an_entry_of_zeros_names_the_file() {
    let said = start_after(|folder| {
        let log = raft_log(folder, "shard-0");
        let mut bytes = std::fs::read(&log).unwrap();
        let all = frames(&log);
        assert!(all.len() > 4, "{all:?}");
        let (at, len) = all[all.len() / 2];
        bytes[at..at + len].fill(0);
        std::fs::write(&log, bytes).unwrap();
    });
    let why = said.expect_err("the node started on a log with an entry of zeros");
    assert!(!why.starts_with("PANIC"), "{why}");
    assert!(why.contains("raft.log"), "the refusal does not name the file: {why}");
}
