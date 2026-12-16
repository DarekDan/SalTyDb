//! Adversarial tests of clusters: the model (dimensions, elements,
//! hierarchies, attributes, cubes, rules, subsets, views, users) changed
//! while cubes of other shards are written and read, and while nodes fail.
//!
//! The harness is the one of `adversarial_cluster_faults.rs` (nodes in
//! one process behind a relay of this file's own that cuts, cuts one way
//! or stalls the links between them; a crash is a node cut off, its folder
//! copied as it is, the node stopped and the copy put in place), with two
//! comparisons of its own: `model_print` (everything of a node's catalog
//! that every node must hold alike: elements by id, members in order,
//! edges, subsets, attributes and their values, cubes with their shard,
//! rules and views, users, and the cells of the control cubes) and
//! `cells_print` (every cell a node's own copy of a cube stores, by element
//! names). `Fleet::agree` waits until every running node prints the same
//! model and every copy of each cube the same cells, and every node answers
//! a query of the whole cube alike.
//!
//! Part A: model changes racing writes and reads of cubes on other shards.
//! Part B: model changes under faults (nodes killed, links cut or stalled,
//! damaged logs, nodes far behind brought back by snapshots, restarts in
//! every order).

#![allow(dead_code, clippy::type_complexity)]

use saltydb_core::name_prefix;
use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use saltydb_core::compat::NAME_PREFIX;
use saltydb_server::compat::SCHEMA_ALIAS;

use saltydb_server::testkit::free_port;
use saltydb_server::testkit::http::{self, Answered};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use saltydb_core::config::SyncMode;
use saltydb_core::CellValue;
use saltydb_server::config::DatabaseConfig;
use saltydb_server::config::{ClusterConfig, ClusterNode, Config};
use saltydb_server::{router, Registry};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Turns
// ---------------------------------------------------------------------------

/// Clusters take turns, three at a time at most: more side by side on one
/// machine starve each other's consensus timers into elections.
static TURNS: (Mutex<usize>, std::sync::Condvar) = (Mutex::new(0), std::sync::Condvar::new());

struct Turn;

fn turn() -> Turn {
    let (m, c) = &TURNS;
    let mut n = m.lock().unwrap_or_else(|e| e.into_inner());
    while *n >= 3 {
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

// ---------------------------------------------------------------------------
// The relay between the nodes
// ---------------------------------------------------------------------------

const IDS: [&str; 5] = ["a", "b", "c", "d", "e"];
const MAX: usize = IDS.len();

/// The links between the nodes: `cut[from][to]` closes and refuses the
/// connections `from` opened to `to` (its requests and their answers),
/// `stall[from][to]` holds them open with nothing passing.
#[derive(Default)]
struct Net {
    cut: [[AtomicBool; MAX]; MAX],
    stall: [[AtomicBool; MAX]; MAX],
    /// The nodes running: a connection to one that is not is refused at
    /// once, as by the port of a stopped process. (Passed on to the closed
    /// port it took the relay's whole wait for the connection on Windows,
    /// where a refused connection on loopback takes two seconds: each
    /// request to a node just stopped hung for a second, a node's restarts
    /// a second apart kept its group's requests failing in step with them.)
    up: [AtomicBool; MAX],
    /// Connections open through the relay that begin or end at a node.
    live: [AtomicUsize; MAX],
    stop: AtomicBool,
}

struct Live(Arc<Net>, usize, usize);

impl Drop for Live {
    fn drop(&mut self) {
        self.0.live[self.1].fetch_sub(1, Ordering::SeqCst);
        self.0.live[self.2].fetch_sub(1, Ordering::SeqCst);
    }
}

impl Net {
    /// The relay in front of node `to`: listens on `port`, passes to `target`.
    fn relay(self: &Arc<Net>, to: usize, port: u16, target: u16) {
        let listener = TcpListener::bind(("127.0.0.1", port)).expect("relay port");
        listener.set_nonblocking(true).unwrap();
        let net = self.clone();
        std::thread::spawn(move || {
            while !net.stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((s, _)) => {
                        let net = net.clone();
                        std::thread::spawn(move || net.connection(s, to, target));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(2)),
                }
            }
        });
    }

    fn connection(self: Arc<Net>, mut client: TcpStream, to: usize, target: u16) {
        let _ = client.set_nonblocking(false);
        let _ = client.set_nodelay(true);
        let _ = client.set_read_timeout(Some(Duration::from_secs(3)));
        // The greeting: a length and a CBOR map that names the node.
        let mut len = [0u8; 4];
        if client.read_exact(&mut len).is_err() {
            return;
        }
        let n = u32::from_le_bytes(len) as usize;
        if n > 64 << 10 {
            return;
        }
        let mut hello = vec![0u8; n];
        if client.read_exact(&mut hello).is_err() {
            return;
        }
        // (The text "node" and a text of one byte after it.)
        let key = b"\x64node\x61";
        let Some(at) = hello.windows(key.len()).position(|w| w == key) else { return };
        let Some(from) = hello.get(at + key.len()).and_then(|c| IDS.iter().position(|i| i.as_bytes()[0] == *c)) else {
            return;
        };
        if self.cut[from][to].load(Ordering::SeqCst) {
            return;
        }
        self.live[from].fetch_add(1, Ordering::SeqCst);
        self.live[to].fetch_add(1, Ordering::SeqCst);
        let live = Arc::new(Live(self.clone(), from, to));
        while self.stall[from][to].load(Ordering::SeqCst) {
            if self.stop.load(Ordering::Relaxed) || self.cut[from][to].load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !self.up[to].load(Ordering::SeqCst) {
            return;
        }
        let Ok(mut server) = TcpStream::connect_timeout(&([127, 0, 0, 1], target).into(), Duration::from_secs(1))
        else {
            return;
        };
        let _ = server.set_nodelay(true);
        if server.write_all(&len).is_err() || server.write_all(&hello).is_err() {
            return;
        }
        for (mut src, mut dst) in [(client.try_clone().unwrap(), server.try_clone().unwrap()), (server, client)] {
            let (net, live) = (self.clone(), live.clone());
            std::thread::spawn(move || {
                let _live = live;
                let _ = src.set_read_timeout(Some(Duration::from_millis(20)));
                let mut buf = vec![0u8; 64 << 10];
                loop {
                    if net.stop.load(Ordering::Relaxed) || net.cut[from][to].load(Ordering::SeqCst) {
                        break;
                    }
                    if net.stall[from][to].load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    match src.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            // (Read while the link was stalled, in a read begun
                            // before: held until it is let go, as what comes after.)
                            while net.stall[from][to].load(Ordering::SeqCst)
                                && !net.stop.load(Ordering::Relaxed)
                                && !net.cut[from][to].load(Ordering::SeqCst)
                            {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            // (Read before the link was cut, written after: dropped.)
                            if net.cut[from][to].load(Ordering::SeqCst) || dst.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::Interrupted
                            ) => {}
                        Err(_) => break,
                    }
                }
                let _ = src.shutdown(Shutdown::Both);
                let _ = dst.shutdown(Shutdown::Both);
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Nodes
// ---------------------------------------------------------------------------

struct Node {
    me: usize,
    net: Arc<Net>,
    registry: Arc<Registry>,
    http: String,
    server: tokio::task::JoinHandle<()>,
    agent: ureq::Agent,
}

/// What a client was told about a write.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Told {
    /// 2xx: it was made.
    Made,
    /// `503 not sent: ...`: it was not.
    NotSent,
    /// `503` otherwise: not known.
    Unknown,
    /// Anything else (kept in the ledger's `odd`).
    Odd,
}

fn told(s: u16, body: &Value) -> Told {
    match s {
        200..=299 => Told::Made,
        503 if body["error"]["message"].as_str().is_some_and(|m| m.starts_with("Not sent:")) => Told::NotSent,
        503 => Told::Unknown,
        _ => Told::Odd,
    }
}

impl Node {
    fn halt(&self) {
        self.server.abort();
        self.registry.shutdown();
        // (Once stopped: a node stopping still takes its peers' connections
        // while it waits for its work to end.)
        self.net.up[self.me].store(false, Ordering::SeqCst);
    }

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
        assert!((200..300).contains(&s), "{method} {path} on {}: {s} {v}", IDS[self.me]);
        v
    }

    /// A request tried again for as long as it is answered `503` (a group
    /// between leaders), for 40 s at most: its 2xx answer.
    #[track_caller]
    fn ok_again(&self, method: &str, path: &str, body: Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let (s, v) = self.call(method, path, Some(body.clone()));
            if (200..300).contains(&s) {
                return v;
            }
            assert!(s == 503 && Instant::now() < deadline, "{method} {path} on {}: {s} {v}", IDS[self.me]);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn db(&self) -> Arc<saltydb_core::Database> {
        self.registry.default_db().clone()
    }

    fn try_mdx(&self, q: &str) -> Option<Vec<Value>> {
        let (s, v) = self.call("POST", "/ExecuteMDX?$expand=Cells($select=Value)", Some(json!({ "MDX": q })));
        (s == 201).then(|| v["Cells"].as_array().unwrap().iter().map(|c| c["Value"].clone()).collect())
    }

    /// One cell, as a query through this node answers it.
    fn cell(&self, cube: &str, region: &str, m: &str) -> Option<Value> {
        self.try_mdx(&cell_q(cube, region, m)).map(|v| v[0].clone())
    }

    /// The `Sales` of every leaf of Region, in the order of the leaves.
    fn leaves(&self, cube: &str) -> Option<Vec<Value>> {
        self.try_mdx(&format!(
            "SELECT {{{NAME_PREFIX}FILTERBYLEVEL({NAME_PREFIX}SUBSETALL([Region].[Region]), 0)}} ON 0 FROM [{cube}] WHERE ([Measure].[Measure].[Sales])"
        ))
    }

    /// What this node's own copy of a cube stores in a cell (no query, no
    /// other node asked): 0 where it stores nothing.
    fn own(&self, cube: &str, region: &str, m: &str) -> f64 {
        let model = self.db().model();
        let Ok(c) = model.cube(cube) else { return f64::NAN };
        let coords = model.resolve(c, &[region.into(), m.into()]).unwrap();
        match c.stored_now(&coords, false) {
            CellValue::Number(n) => n,
            other => panic!("a number: {other:?}"),
        }
    }

    fn write(&self, cube: &str, region: &str, m: &str, v: f64) -> (u16, Value) {
        self.call("POST", &format!("/Cubes('{cube}')/{SCHEMA_ALIAS}.Update"), Some(update(region, m, json!(v))))
    }

    /// The node's view of the cluster.
    fn status(&self) -> Option<Value> {
        let (s, v) = self.call("POST", "/saltydb.ClusterStatus", Some(json!({})));
        (s == 200).then_some(v)
    }

    /// Whether this node says it leads a group (`None`: the catalog).
    fn leads(&self, group: Option<u32>) -> bool {
        self.status().is_some_and(|s| {
            s["Groups"]
                .as_array()
                .is_some_and(|g| g.iter().any(|g| g["Shard"] == json!(group) && g["LedHere"] == json!(true)))
        })
    }

    /// One run of a process: whether it said it completed.
    fn run(&self, process: &str, params: Value) -> Told {
        let (s, b) = self.call(
            "POST",
            &format!("/Processes('{process}')/{SCHEMA_ALIAS}.ExecuteWithReturn"),
            Some(json!({ "Parameters": params })),
        );
        match (s, b["ProcessExecuteStatusCode"].as_str()) {
            (201, Some("CompletedSuccessfully")) => Told::Made,
            (0, _) => Told::Odd,
            _ => Told::Unknown,
        }
    }
}

// ---------------------------------------------------------------------------
// A cluster
// ---------------------------------------------------------------------------

struct Fleet {
    rt: tokio::runtime::Runtime,
    net: Arc<Net>,
    dir: tempfile::TempDir,
    /// Where each node listens (behind its relay), the relay's port (the
    /// node's address for the others) and its HTTP port.
    listen: Vec<u16>,
    peer: Vec<u16>,
    http_ports: Vec<u16>,
    /// The nodes the first configuration names.
    configured: usize,
    replicas: u32,
    snapshot_every: u64,
    sync: SyncMode,
    /// The leaves of Region (`model`).
    leaves: AtomicUsize,
    slots: Vec<Mutex<Option<Arc<Node>>>>,
    began: Instant,
    _turn: Turn,
}

impl Drop for Fleet {
    fn drop(&mut self) {
        self.stop_all();
        self.net.stop.store(true, Ordering::Relaxed);
        eprintln!("{:>6} ms  {}", self.began.elapsed().as_millis(), std::thread::current().name().unwrap_or("?"));
    }
}

impl Fleet {
    /// A cluster of `configured` nodes (none started), with ports for
    /// `MAX` so that more can join.
    fn new(configured: usize, replicas: u32) -> Fleet {
        let turn = turn();
        let net = Arc::new(Net::default());
        let listen: Vec<u16> = (0..MAX).map(|_| free_port()).collect();
        let peer: Vec<u16> = (0..MAX).map(|_| free_port()).collect();
        for i in 0..MAX {
            net.relay(i, peer[i], listen[i]);
        }
        Fleet {
            rt: tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap(),
            net,
            dir: tempfile::tempdir().unwrap(),
            listen,
            peer,
            http_ports: (0..MAX).map(|_| free_port()).collect(),
            configured,
            replicas,
            snapshot_every: 0,
            sync: SyncMode::Never,
            leaves: AtomicUsize::new(0),
            slots: (0..MAX).map(|_| Mutex::new(None)).collect(),
            began: Instant::now(),
            _turn: turn,
        }
    }

    fn folder(&self, me: usize) -> PathBuf {
        self.dir.path().join(IDS[me])
    }

    fn config(&self, me: usize) -> Config {
        let mut cfg = Config::default();
        let mut db = DatabaseConfig::in_dir("SalTyDB", self.folder(me));
        db.storage.sync_mode = self.sync;
        cfg.databases = vec![db];
        cfg.cluster = Some(ClusterConfig {
            node_id: IDS[me].into(),
            catalog_node: "a".into(),
            secret: saltydb_server::testkit::cluster_secret().into(),
            secret_file: None,
            shards: 0,
            replicas: self.replicas,
            snapshot_every_entries: self.snapshot_every,
            snapshot_after_log_mb: 0,
            log_entries_to_keep: if self.snapshot_every > 0 { 0 } else { 1000 },
            listen: Some(format!("127.0.0.1:{}", self.listen[me])),
            follower_reads: true,
            election_timeout_ms: 0,
            tls: None,
            allow_unencrypted: false,
            // A node past the configured ones knows them and itself.
            nodes: (0..self.configured.max(me + 1))
                .map(|i| ClusterNode {
                    id: IDS[i].into(),
                    address: format!("127.0.0.1:{}", self.peer[i]),
                    shards: vec![],
                    failure_domain: None,
                })
                .collect(),
        });
        cfg
    }

    fn start(&self, me: usize) -> Arc<Node> {
        assert!(self.slots[me].lock().unwrap().is_none(), "node {} is running", IDS[me]);
        let registry = Arc::new(Registry::open(&self.config(me)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match registry.start_cluster() {
                Ok(()) => break,
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => panic!("cannot start cluster node: {e}"),
            }
        }
        self.net.up[me].store(true, Ordering::SeqCst);
        let port = self.http_ports[me];
        let deadline = Instant::now() + Duration::from_secs(10);
        let listener = loop {
            match TcpListener::bind(("127.0.0.1", port)) {
                Ok(l) => break l,
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => panic!("cannot bind the HTTP port {port}: {e}"),
            }
        };
        listener.set_nonblocking(true).unwrap();
        let reg = registry.clone();
        let server = self.rt.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, router(reg)).await.unwrap();
        });
        let node = Arc::new(Node {
            me,
            net: self.net.clone(),
            registry,
            http: format!("http://127.0.0.1:{port}/api/v1"),
            server,
            agent: http::config().timeout_global(Some(Duration::from_secs(60))).build().new_agent(),
        });
        *self.slots[me].lock().unwrap() = Some(node.clone());
        node
    }

    /// A running node.
    #[track_caller]
    fn n(&self, me: usize) -> Arc<Node> {
        self.slots[me].lock().unwrap().clone().unwrap_or_else(|| panic!("node {} is not running", IDS[me]))
    }

    fn up(&self) -> Vec<Arc<Node>> {
        self.slots.iter().filter_map(|s| s.lock().unwrap().clone()).collect()
    }

    /// Stops a node as a server is stopped (its logs closed in order).
    fn stop(&self, me: usize) {
        let node = self.slots[me].lock().unwrap().take().unwrap_or_else(|| panic!("node {} is not running", IDS[me]));
        node.halt();
        std::thread::sleep(Duration::from_millis(700));
    }

    fn stop_all(&self) {
        let nodes: Vec<Arc<Node>> = self.slots.iter().filter_map(|s| s.lock().unwrap().take()).collect();
        if nodes.is_empty() {
            return;
        }
        std::thread::scope(|sc| {
            for n in &nodes {
                sc.spawn(|| n.halt());
            }
        });
        std::thread::sleep(Duration::from_millis(700));
    }

    // -- links ------------------------------------------------------------

    /// The requests of `from` no longer reach `to`.
    fn cut_one_way(&self, from: usize, to: usize) {
        self.net.cut[from][to].store(true, Ordering::SeqCst);
    }

    fn cut(&self, x: usize, y: usize) {
        self.cut_one_way(x, y);
        self.cut_one_way(y, x);
    }

    fn mend(&self, x: usize, y: usize) {
        self.net.cut[x][y].store(false, Ordering::SeqCst);
        self.net.cut[y][x].store(false, Ordering::SeqCst);
    }

    /// A node cut off from every other; returns once no connection of its
    /// own is open any more (nothing of it reaches anyone from here on).
    fn isolate(&self, me: usize) {
        for o in (0..MAX).filter(|o| *o != me) {
            self.cut(me, o);
        }
        wait_until("the node's connections to close", || self.net.live[me].load(Ordering::SeqCst) == 0);
    }

    fn rejoin(&self, me: usize) {
        for o in (0..MAX).filter(|o| *o != me) {
            self.mend(me, o);
        }
    }

    fn stall(&self, x: usize, y: usize, on: bool) {
        self.net.stall[x][y].store(on, Ordering::SeqCst);
        self.net.stall[y][x].store(on, Ordering::SeqCst);
    }

    fn mend_all(&self) {
        for x in 0..MAX {
            for y in 0..MAX {
                self.net.cut[x][y].store(false, Ordering::SeqCst);
                self.net.stall[x][y].store(false, Ordering::SeqCst);
            }
        }
    }

    // -- crashes ----------------------------------------------------------

    /// The node dies as a killed process does: cut off from the others,
    /// its folder copied as it is, then stopped and the folder replaced by
    /// the copy. The node is down and its links are whole afterwards.
    fn crash(&self, me: usize) {
        self.isolate(me);
        self.image(me);
        self.rejoin(me);
    }

    /// The second half of a crash: a node already cut off is copied,
    /// stopped and left with the copy.
    fn image(&self, me: usize) {
        // (What reached the node before it was cut off is applied by now:
        // the copy is of a folder at rest, as a killed process leaves it.)
        std::thread::sleep(Duration::from_millis(150));
        let image = self.dir.path().join(format!("{}.image", IDS[me]));
        let mut tries = 0;
        loop {
            let _ = std::fs::remove_dir_all(&image);
            match copy_dir(&self.folder(me), &image) {
                Ok(()) => break,
                Err(_) if tries < 20 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("cannot copy the folder of {}: {e}", IDS[me]),
            }
        }
        self.stop(me);
        self.wipe(me);
        std::fs::rename(&image, self.folder(me)).unwrap();
    }

    /// Every running node dies at the same moment (see `crash`).
    fn crash_all(&self) {
        let up: Vec<usize> = self.up().iter().map(|n| n.me).collect();
        for x in 0..MAX {
            for y in 0..MAX {
                if x != y {
                    self.net.cut[x][y].store(true, Ordering::SeqCst);
                }
            }
        }
        wait_until("every connection to close", || self.net.live.iter().all(|l| l.load(Ordering::SeqCst) == 0));
        for me in up {
            self.image(me);
        }
        self.mend_all();
    }

    /// The data folder of a stopped node, removed.
    fn wipe(&self, me: usize) {
        assert!(self.slots[me].lock().unwrap().is_none(), "node {} is running", IDS[me]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Err(e) = std::fs::remove_dir_all(self.folder(me)) {
            if e.kind() == std::io::ErrorKind::NotFound {
                break;
            }
            assert!(Instant::now() < deadline, "cannot remove the folder of {}: {e}", IDS[me]);
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // -- the model --------------------------------------------------------

    /// Nodes 0..n started; Region (`leaves` leaves R0.. under Total),
    /// Measure (Sales, Units); cubes K0..; the processes `Bump` and
    /// `Pair`; every group with a leader that every node knows and its
    /// first entries on every node.
    fn model(&self, n: usize, cubes: usize, leaves: usize) {
        for i in 0..n {
            self.start(i);
        }
        self.leaves.store(leaves, Ordering::Relaxed);
        let a = self.n(0);
        let regions: Vec<String> = (0..leaves).map(|i| format!("R{i}")).collect();
        let refs: Vec<&str> = regions.iter().map(String::as_str).collect();
        a.ok_again("POST", "/Dimensions", dim("Region", &refs));
        a.ok_again("POST", "/Dimensions", dim("Measure", &["Sales", "Units"]));
        for k in 0..cubes {
            a.ok_again("POST", "/Cubes", cube(&format!("K{k}")));
        }
        a.ok_again(
            "POST",
            "/Processes",
            json!({ "Name": "Bump",
                "Parameters": [{ "Name": "pCube", "Value": "K0", "Type": "String" }, { "Name": "pRegion", "Value": "R0", "Type": "String" }],
                "PrologProcedure": "CellIncrementN(1, pCube, pRegion, 'Units');" }),
        );
        a.ok_again(
            "POST",
            "/Processes",
            json!({ "Name": "Pair",
                "Parameters": [{ "Name": "pRegion", "Value": "R0", "Type": "String" }, { "Name": "pValue", "Value": 1, "Type": "Numeric" },
                    { "Name": "pFail", "Value": 0, "Type": "Numeric" }],
                "PrologProcedure": "CellPutN(pValue, 'K0', pRegion, 'Sales');\nCellPutN(pValue, 'K1', pRegion, 'Sales');\nIF(pFail = 1);\n ProcessError;\nENDIF;\nIF(pFail = 2);\n ProcessRollback;\nENDIF;" }),
        );
        self.settle();
    }

    /// Waits until the running nodes agree on a leader of every group, and
    /// each has the catalog as far as the others.
    #[track_caller]
    fn settle(&self) {
        let up = self.up();
        wait_until("every group to have a leader every running node knows", || {
            // Per node and group: the leader it names, once it has entries
            // of the group (`false` for a group it holds no copy of).
            let seen: Vec<Option<Vec<Value>>> = up
                .iter()
                .map(|n| {
                    n.status().and_then(|s| {
                        s["Groups"].as_array().map(|g| {
                            g.iter()
                                .map(|g| {
                                    let member =
                                        g["Members"].as_array().is_some_and(|m| m.iter().any(|m| m == IDS[n.me]));
                                    match member {
                                        false => json!(false),
                                        true if g["LastLogIndex"].is_null() => Value::Null,
                                        true => g["Leader"].clone(),
                                    }
                                })
                                .collect()
                        })
                    })
                })
                .collect();
            let Some(seen) = seen.into_iter().collect::<Option<Vec<Vec<Value>>>>() else { return false };
            let groups = seen[0].len();
            seen.iter().all(|g| g.len() == groups && g.iter().all(|l| l.is_string() || *l == json!(false)))
                && (0..groups).all(|g| {
                    let named: Vec<&Value> = seen.iter().map(|s| &s[g]).filter(|l| l.is_string()).collect();
                    !named.is_empty() && named.windows(2).all(|w| w[0] == w[1])
                })
                && up.windows(2).all(|w| w[0].db().last_lsn() == w[1].db().last_lsn())
        });
    }

    /// The running node that leads a group (`None`: the catalog).
    #[track_caller]
    fn leader(&self, group: Option<u32>) -> usize {
        let mut found = None;
        wait_until("a leader", || {
            let led: Vec<usize> = self.up().iter().filter(|n| n.leads(group)).map(|n| n.me).collect();
            found = (led.len() == 1).then(|| led[0]);
            found.is_some()
        });
        found.unwrap()
    }

    fn shard(&self, cube: &str) -> u32 {
        self.up()[0].db().model().cube(cube).unwrap().shard()
    }

    /// The running nodes that are not `me`.
    fn others(&self, me: usize) -> Vec<usize> {
        self.up().iter().map(|n| n.me).filter(|i| *i != me).collect()
    }

    /// Every running node reads `want` for a cell (eventually).
    #[track_caller]
    fn all_read(&self, cube: &str, region: &str, m: &str, want: Value) {
        let up = self.up();
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let seen: Vec<Option<Value>> = up.iter().map(|n| n.cell(cube, region, m)).collect();
            if seen.iter().all(|v| v.as_ref().is_some_and(|v| same(v, &want))) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{cube} {region} {m}: every node should read {want}; they read {seen:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Every running node's own copy of a cell is `want` (eventually).
    #[track_caller]
    fn all_own(&self, cube: &str, region: &str, m: &str, want: f64) {
        let up = self.up();
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let seen: Vec<f64> = up.iter().map(|n| n.own(cube, region, m)).collect();
            if seen.iter().all(|v| *v == want) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{cube} {region} {m}: every node's own copy should hold {want}; they hold {seen:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn same(a: &Value, b: &Value) -> bool {
    a == b || (a.as_f64().is_some() && a.as_f64() == b.as_f64())
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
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

fn tuple(region: &str, m: &str) -> Value {
    json!([
        format!("Dimensions('Region')/Hierarchies('Region')/Elements('{region}')"),
        format!("Dimensions('Measure')/Hierarchies('Measure')/Elements('{m}')")
    ])
}

fn update(region: &str, m: &str, value: Value) -> Value {
    json!({ "Cells": [{ "Tuple@odata.bind": tuple(region, m) }], "Value": value })
}

fn cell_q(cube: &str, region: &str, m: &str) -> String {
    format!("SELECT {{[Region].[Region].[{region}]}} ON 0 FROM [{cube}] WHERE ([Measure].[Measure].[{m}])")
}

#[track_caller]
fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

// ---------------------------------------------------------------------------
// The ledger
// ---------------------------------------------------------------------------

/// What clients were told of writes, each to a leaf of its own (leaf `i`
/// of Region, `Sales`, the value `i + 1`).
#[derive(Default, Debug)]
struct Ledger {
    made: Vec<usize>,
    not_sent: Vec<usize>,
    unknown: Vec<usize>,
    odd: Vec<String>,
    /// The longest a write of `put` took to be answered.
    slowest: Duration,
}

impl Ledger {
    fn note(&mut self, slot: usize, s: u16, body: &Value) -> Told {
        let t = told(s, body);
        match t {
            Told::Made => self.made.push(slot),
            Told::NotSent => self.not_sent.push(slot),
            Told::Unknown => self.unknown.push(slot),
            Told::Odd => self.odd.push(format!("R{slot}: {s} {body}")),
        }
        t
    }

    /// One write of a leaf's own value through a node.
    fn put(&mut self, n: &Node, cube: &str, slot: usize) -> Told {
        let began = Instant::now();
        let (s, b) = n.write(cube, &format!("R{slot}"), "Sales", (slot + 1) as f64);
        self.slowest = self.slowest.max(began.elapsed());
        self.note(slot, s, &b)
    }

    /// Writes of the leaves `slots`, each through the next of `via`, every
    /// one of which must be acknowledged (the cluster is well).
    #[track_caller]
    fn fill(&mut self, fleet: &Fleet, via: &[usize], cube: &str, slots: std::ops::Range<usize>) {
        for s in slots {
            let n = fleet.n(via[s % via.len()]);
            let (st, b) = n.write(cube, &format!("R{s}"), "Sales", (s + 1) as f64);
            assert!((200..300).contains(&st), "R{s} through {}: {st} {b}", IDS[n.me]);
            self.made.push(s);
        }
    }

    /// As `fill`, on a cluster that may be between leaders: each write is
    /// sent again while it is answered `503` (to a leaf of its own, the
    /// same value: sent twice it is the same write).
    #[track_caller]
    fn fill_again(&mut self, fleet: &Fleet, via: &[usize], cube: &str, slots: std::ops::Range<usize>) {
        for s in slots {
            let n = fleet.n(via[s % via.len()]);
            n.ok_again(
                "POST",
                &format!("/Cubes('{cube}')/{SCHEMA_ALIAS}.Update"),
                update(&format!("R{s}"), "Sales", json!(s + 1)),
            );
            self.made.push(s);
        }
    }

    fn merge(&mut self, other: Ledger) {
        self.made.extend(other.made);
        self.not_sent.extend(other.not_sent);
        self.unknown.extend(other.unknown);
        self.odd.extend(other.odd);
        self.slowest = self.slowest.max(other.slowest);
    }

    /// What is wrong with what a node reads, if anything.
    fn wrong(&self, read: &[Value]) -> Option<String> {
        for s in &self.made {
            if !same(&read[*s], &json!(s + 1)) {
                return Some(format!("R{s} was acknowledged and reads {}", read[*s]));
            }
        }
        for s in &self.not_sent {
            if !read[*s].is_null() {
                return Some(format!("R{s} was answered \"not sent\" and reads {}", read[*s]));
            }
        }
        for s in &self.unknown {
            if !read[*s].is_null() && !same(&read[*s], &json!(s + 1)) {
                return Some(format!("R{s} reads {}", read[*s]));
            }
        }
        None
    }

    /// Every running node reads every acknowledged write and none that was
    /// not sent, they all read the same, and each node's own copy of the
    /// cube holds the same cells; no answer was an odd one.
    #[track_caller]
    fn check(&self, fleet: &Fleet, cube: &str) {
        assert!(
            self.odd.is_empty(),
            "{} answers that are neither 2xx nor 503: {:?}",
            self.odd.len(),
            &self.odd[..self.odd.len().min(5)]
        );
        let up = fleet.up();
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let reads: Vec<Option<Vec<Value>>> = up.iter().map(|n| n.leaves(cube)).collect();
            let wrong: Vec<String> = reads
                .iter()
                .zip(&up)
                .filter_map(|(r, n)| match r {
                    None => Some(format!("{}: no answer", IDS[n.me])),
                    Some(r) => self.wrong(r).map(|w| format!("{}: {w}", IDS[n.me])),
                })
                .collect();
            let agree = reads.windows(2).all(|w| w[0] == w[1]);
            if wrong.is_empty() && agree {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{cube}: {} acknowledged, {} not sent, {} unknown; wrong: {wrong:?}; the nodes agree: {agree}",
                self.made.len(),
                self.not_sent.len(),
                self.unknown.len()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        // Each node's own copy (a query may have been answered by a leader).
        let holders: Vec<&Arc<Node>> = up.iter().filter(|n| holds(n, cube)).collect();
        let slots: Vec<usize> = self.made.iter().chain(&self.not_sent).chain(&self.unknown).copied().collect();
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let copies: Vec<Vec<f64>> = holders
                .iter()
                .map(|n| slots.iter().map(|s| n.own(cube, &format!("R{s}"), "Sales")).collect())
                .collect();
            let made_there = copies.iter().all(|c| (0..self.made.len()).all(|i| c[i] == (self.made[i] + 1) as f64));
            if made_there && copies.windows(2).all(|w| w[0] == w[1]) {
                break;
            }
            if Instant::now() >= deadline {
                let differing: Vec<String> = (0..slots.len())
                    .filter(|i| {
                        copies.iter().any(|c| c[*i] != copies[0][*i])
                            || (*i < self.made.len() && copies.iter().any(|c| c[*i] == 0.0))
                    })
                    .take(8)
                    .map(|i| format!("R{}: {:?}", slots[i], copies.iter().map(|c| c[i]).collect::<Vec<_>>()))
                    .collect();
                panic!(
                    "{cube}: the nodes' own copies ({:?}) differ or lack acknowledged writes: {differing:?}",
                    holders.iter().map(|n| IDS[n.me]).collect::<Vec<_>>()
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Whether a node holds a copy of a cube's shard.
fn holds(n: &Node, cube: &str) -> bool {
    let Some(cluster) = n.registry.cluster() else { return true };
    let m = cluster.membership();
    let Ok(shard) = n.db().model().cube(cube).map(|c| c.shard()) else { return false };
    m.id_of(IDS[n.me]).is_some_and(|id| m.shards_of(id).contains(&shard))
}

/// Writers, one through each node of `via`, each writing leaves of its
/// own (one write each, a few ms apart) from `from` on while `during`
/// runs and for `tail` ms after: what they were told.
fn storm(fleet: &Fleet, via: &[usize], cube: &str, from: usize, tail: u64, during: impl FnOnce()) -> Ledger {
    let leaves = fleet.leaves.load(Ordering::Relaxed);
    let stop = AtomicBool::new(false);
    let writers: Vec<Arc<Node>> = via.iter().map(|i| fleet.n(*i)).collect();
    std::thread::scope(|sc| {
        let hs: Vec<_> = writers
            .iter()
            .enumerate()
            .map(|(w, n)| {
                let (stop, count) = (&stop, writers.len());
                sc.spawn(move || {
                    let mut ledger = Ledger::default();
                    let mut slot = from + w;
                    while !stop.load(Ordering::Relaxed) && slot < leaves {
                        ledger.put(n, cube, slot);
                        slot += count;
                        std::thread::sleep(Duration::from_millis(6));
                    }
                    ledger
                })
            })
            .collect();
        during();
        std::thread::sleep(Duration::from_millis(tail));
        stop.store(true, Ordering::Relaxed);
        let mut all = Ledger::default();
        for h in hs {
            all.merge(h.join().unwrap());
        }
        all
    })
}

/// Runs of `Bump` on a cell's `Units` through each node of `via` while
/// `during` runs and `tail` ms after: (runs that said they completed,
/// runs that did not say).
fn bumps(fleet: &Fleet, via: &[usize], cube: &str, region: &str, tail: u64, during: impl FnOnce()) -> (u64, u64) {
    let stop = AtomicBool::new(false);
    let (made, unknown) = (AtomicU64::new(0), AtomicU64::new(0));
    let runners: Vec<Arc<Node>> = via.iter().map(|i| fleet.n(*i)).collect();
    std::thread::scope(|sc| {
        for n in &runners {
            let (stop, made, unknown) = (&stop, &made, &unknown);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let params = json!([{ "Name": "pCube", "Value": cube }, { "Name": "pRegion", "Value": region }]);
                    match n.run("Bump", params) {
                        Told::Made => made.fetch_add(1, Ordering::Relaxed),
                        Told::Odd => panic!("the connection to node {} broke", IDS[n.me]),
                        _ => unknown.fetch_add(1, Ordering::Relaxed),
                    };
                    std::thread::sleep(Duration::from_millis(4));
                }
            });
        }
        during();
        std::thread::sleep(Duration::from_millis(tail));
        stop.store(true, Ordering::Relaxed);
    });
    (made.into_inner(), unknown.into_inner())
}

/// Every running node's own copy of a counter ends between the runs that
/// said they completed and those plus the ones that did not say, and the
/// copies agree.
#[track_caller]
fn check_bumps(fleet: &Fleet, cube: &str, region: &str, (made, unknown): (u64, u64)) {
    let up: Vec<Arc<Node>> = fleet.up().into_iter().filter(|n| holds(n, cube)).collect();
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let seen: Vec<f64> = up.iter().map(|n| n.own(cube, region, "Units")).collect();
        let fine = seen.iter().all(|v| *v == seen[0]) && seen[0] >= made as f64 && seen[0] <= (made + unknown) as f64;
        if fine {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{made} runs said they completed and {unknown} did not say; the nodes' copies hold {seen:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(made > 0, "no run completed");
    // And what a query answers is what the copies hold.
    let v = up[0].own(cube, region, "Units");
    fleet.all_read(cube, region, "Units", json!(v));
}

impl Fleet {
    /// A cluster whose groups build a snapshot every five entries and keep
    /// no entries behind it: a node that was away is sent snapshots.
    fn snapshotting(configured: usize, replicas: u32) -> Fleet {
        let mut fleet = Fleet::new(configured, replicas);
        fleet.snapshot_every = 5;
        fleet
    }

    /// Waits until a node has purged the log of a group behind a snapshot
    /// (`catalog`, `shard-0`, ...).
    #[track_caller]
    fn purged(&self, me: usize, group: &str) {
        let mark = self.folder(me).join("raft").join(group).join("purged");
        wait_until("a purged log", || mark.exists());
    }

    /// Waits until a node has purged the log of a group past entry `index`.
    #[track_caller]
    fn purged_past(&self, me: usize, group: &str, index: u64) {
        let mark = self.folder(me).join("raft").join(group).join("purged");
        wait_until("a log purged past an entry", || {
            std::fs::read(&mark)
                .ok()
                .and_then(|b| ciborium::from_reader::<saltydb_server::raft::LogId, _>(&b[..]).ok())
                .is_some_and(|l| l.index > index)
        });
    }

    /// Waits until the leader of a cube's shard has purged that shard's
    /// log behind a snapshot.
    #[track_caller]
    fn purged_shard(&self, cube: &str) {
        let shard = self.shard(cube);
        self.purged(self.leader(Some(shard)), &format!("shard-{shard}"));
    }
}

impl Fleet {
    /// Asks a node to add node `me` (running) to the cluster.
    fn add_node(&self, through: usize, me: usize) -> (u16, Value) {
        self.n(through).call(
            "POST",
            "/saltydb.AddNode",
            Some(json!({ "Id": IDS[me], "Address": format!("127.0.0.1:{}", self.peer[me]) })),
        )
    }

    /// Waits until every running node names the same `count` nodes.
    #[track_caller]
    fn members(&self, count: usize) {
        wait_until("every node to know the cluster's nodes", || {
            let seen: Vec<_> = self.up().iter().map(|n| n.registry.cluster().unwrap().membership()).collect();
            seen.iter().all(|m| m.nodes.len() == count) && seen.windows(2).all(|w| w[0] == w[1])
        });
    }
}

impl Fleet {
    /// Waits until no running node holds a prepared transaction (one left
    /// by a coordinator that stopped is decided within 30 s).
    #[track_caller]
    fn no_prepared(&self) {
        let deadline = Instant::now() + Duration::from_secs(50);
        loop {
            let left: Vec<usize> = self.up().iter().map(|n| n.db().prepared_transactions()).collect();
            if left.iter().all(|l| *l == 0) {
                return;
            }
            assert!(Instant::now() < deadline, "prepared transactions are left: {left:?}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

// ---------------------------------------------------------------------------
// The model and the cells of every node, compared
// ---------------------------------------------------------------------------

use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Every cell a node's own copy of a cube stores (no query, no other node
/// asked), by element names; empty cells left out. `None`: the node has no
/// such cube.
fn cells_print(n: &Node, cube: &str) -> Option<BTreeMap<String, String>> {
    let m = n.db().model();
    let c = m.cube(cube).ok()?.clone();
    let dims = m.cube_dimensions(&c).ok()?;
    let mut out = BTreeMap::new();
    let mut start = 0;
    loop {
        let page = c.stored_cells_page(start, 4093).ok()?;
        if page.is_empty() {
            break;
        }
        start += page.len();
        for w in page {
            let key: Vec<String> = w
                .coords
                .iter()
                .zip(&dims)
                .map(|(id, d)| match d.element(*id) {
                    Some(e) if e.alive => e.name.to_string(),
                    _ => format!("#dead{id}"),
                })
                .collect();
            let v = match &w.value {
                CellValue::Number(x) if *x == 0.0 => continue,
                CellValue::String(s) if s.is_empty() => continue,
                other => format!("{other:?}"),
            };
            out.insert(key.join("/"), v);
        }
    }
    Some(out)
}

/// Everything of a node's catalog that every node must hold alike.
/// (Staging cubes of moves are left out: a move's own business.)
fn model_print(n: &Node) -> String {
    let m = n.db().model();
    let mut out = String::new();
    let mut dims: Vec<_> = m.dimensions().collect();
    dims.sort_by(|a, b| a.name().cmp(b.name()));
    for d in dims {
        let _ = writeln!(out, "D {}", d.name());
        let cap = d.id_capacity() as u32;
        for id in 0..cap {
            if let Some(e) = d.element(id) {
                if e.alive {
                    let _ = writeln!(out, "  e{id} {} {:?}", e.name, e.etype);
                }
            }
        }
        for h in d.hierarchies() {
            let members: Vec<&str> = h.members().map(|id| d.element_name(id)).collect();
            let _ = writeln!(out, "  H {} {:?}", h.name(), members);
            let mut edges: Vec<String> = h
                .edges()
                .map(|e| format!("{}>{}*{}", d.element_name(e.parent), d.element_name(e.child), e.weight))
                .collect();
            edges.sort();
            let _ = writeln!(out, "    edges {edges:?}");
            let mut subsets: Vec<String> =
                h.subsets().map(|s| format!("{} {:?} {:?}", s.name, s.expression, s.elements)).collect();
            subsets.sort();
            let _ = writeln!(out, "    subsets {subsets:?}");
        }
        for a in d.attributes() {
            let vals: Vec<String> = (0..cap)
                .filter(|id| d.element(*id).is_some_and(|e| e.alive))
                .filter_map(|id| d.attribute_value(&a.name, id).map(|v| format!("{}={v:?}", d.element_name(id))))
                .collect();
            let _ = writeln!(out, "  A {} {:?} {vals:?}", a.name, a.kind);
        }
    }
    let mut cubes: Vec<_> = m.cubes().filter(|c| !c.name().starts_with("Moving_~")).cloned().collect();
    cubes.sort_by(|a, b| a.name().cmp(b.name()));
    for c in cubes {
        let rules = m.cube_rules(&c).map(|r| r.text.clone()).unwrap_or_default();
        let mut views: Vec<String> = m.views(&c).iter().map(|v| format!("{} {:?}", v.name, v.kind)).collect();
        views.sort();
        let _ =
            writeln!(out, "C {} {:?} shard {} rules {rules:?} views {views:?}", c.name(), c.dimensions(), c.shard());
        if c.name().starts_with('}') && c.attribute_dimension().is_none() {
            let _ = writeln!(out, "  cells {:?}", cells_print(n, c.name()));
        }
    }
    let mut users: Vec<String> = m.users().map(|u| format!("{} {}", u.name, u.enabled)).collect();
    users.sort();
    let _ = writeln!(out, "U {users:?}");
    out
}

/// The first line two prints differ in, for a message.
fn first_difference(a: &str, b: &str) -> String {
    let (mut la, mut lb) = (a.lines(), b.lines());
    loop {
        match (la.next(), lb.next()) {
            (None, None) => return "none".into(),
            (x, y) if x != y => return format!("{x:?} / {y:?}"),
            _ => {}
        }
    }
}

/// Where two texts first differ, with some of what follows in each.
fn char_difference(a: &str, b: &str) -> String {
    let at = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
    let from = at.saturating_sub(60);
    let part = |s: &str| s.chars().skip(from).take(240).collect::<String>();
    format!("at char {at} of {} / {}: {:?} / {:?}", a.len(), b.len(), part(a), part(b))
}

/// Every cell of a cube as a query through `n` answers it: the members of
/// its first dimension by those of the others.
fn grid_q(n: &Node, cube: &str) -> Option<String> {
    let m = n.db().model();
    let dims = m.cube(cube).ok()?.dimensions().to_vec();
    let all = |d: &str| format!("{{[{d}].[{d}].Members}}");
    let rows = dims[1..].iter().map(|d| all(d)).collect::<Vec<_>>().join(" * ");
    Some(format!("SELECT {} ON 0, {} ON 1 FROM [{cube}]", all(&dims[0]), rows))
}

fn grid(n: &Node, cube: &str) -> Option<Vec<Value>> {
    n.try_mdx(&grid_q(n, cube)?)
}

/// Waits (40 s at most) until `read` answers alike on every node of
/// `nodes`; panics with what differs.
#[track_caller]
fn alike<T: PartialEq + std::fmt::Debug>(what: &str, nodes: &[Arc<Node>], read: impl Fn(&Node) -> T) -> T {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let mut seen: Vec<T> = nodes.iter().map(|n| read(n)).collect();
        if seen.windows(2).all(|w| w[0] == w[1]) {
            return seen.remove(0);
        }
        if Instant::now() >= deadline {
            let names: Vec<&str> = nodes.iter().map(|n| IDS[n.me]).collect();
            let text: Vec<String> = seen.iter().map(|s| format!("{s:?}")).collect();
            let at = (1..text.len()).find(|i| text[*i] != text[0]).unwrap_or(0);
            let diff = char_difference(&text[0], &text[at]);
            panic!("{what}: the nodes {names:?} differ; {} and {}: {diff}", names[0], names[at]);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl Fleet {
    /// Every running node prints the same model; every node holding a copy
    /// of each cube stores the same cells; every node answers a query of
    /// each whole cube alike. The model print, for further checks.
    #[track_caller]
    fn agree(&self, cubes: &[&str]) -> String {
        let up = self.up();
        let deadline = Instant::now() + Duration::from_secs(40);
        let model = loop {
            let seen: Vec<String> = up.iter().map(|n| model_print(n)).collect();
            if seen.windows(2).all(|w| w[0] == w[1]) {
                break seen[0].clone();
            }
            if Instant::now() >= deadline {
                let at = (1..seen.len()).find(|i| seen[*i] != seen[0]).unwrap();
                panic!(
                    "the model differs between {} and {}: {}",
                    IDS[up[0].me],
                    IDS[up[at].me],
                    first_difference(&seen[0], &seen[at])
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        for cube in cubes {
            let holders: Vec<Arc<Node>> = up.iter().filter(|n| holds(n, cube)).cloned().collect();
            if !holders.is_empty() {
                alike(&format!("the stored cells of {cube}"), &holders, |n| cells_print(n, cube));
            }
            let answers = alike(&format!("a query of all of {cube}"), &up, |n| grid(n, cube));
            assert!(
                answers.is_some() || !model.contains(&format!("C {cube} ")),
                "{cube}: no node answers a query of it"
            );
        }
        model
    }

    /// A process made through node 0 (tried again while the catalog is
    /// between leaders).
    fn process(&self, name: &str, params: &[(&str, Value)], prolog: &str) {
        let params: Vec<Value> = params
            .iter()
            .map(|(n, v)| json!({ "Name": n, "Value": v, "Type": if v.is_string() { "String" } else { "Numeric" } }))
            .collect();
        self.up()[0].ok_again(
            "POST",
            "/Processes",
            json!({ "Name": name, "Parameters": params, "PrologProcedure": prolog }),
        );
    }

    /// Whether each running node holds a cube (eventually, with every node
    /// agreeing): `want`.
    #[track_caller]
    fn cube_there(&self, cube: &str, want: bool) {
        for n in self.up() {
            wait_until("the cube on every node", || n.db().model().cube(cube).is_ok() == want);
        }
    }

    /// The shard leaders and the catalog's leader: (catalog, shard of `cube`).
    fn leaders_of(&self, cube: &str) -> (usize, usize) {
        (self.leader(None), self.leader(Some(self.shard(cube))))
    }
}

impl Node {
    /// One run of a process with parameters by name: what it said, and its
    /// answer.
    fn run_with(&self, process: &str, params: &[(&str, Value)]) -> (Told, Value) {
        let params: Vec<Value> = params.iter().map(|(n, v)| json!({ "Name": n, "Value": v })).collect();
        let (s, b) = self.call(
            "POST",
            &format!("/Processes('{process}')/{SCHEMA_ALIAS}.ExecuteWithReturn"),
            Some(json!({ "Parameters": params })),
        );
        let t = match (s, b["ProcessExecuteStatusCode"].as_str()) {
            (201, Some("CompletedSuccessfully")) => Told::Made,
            (0, _) => Told::Odd,
            _ => Told::Unknown,
        };
        (t, b)
    }

    /// A run tried again until it says it completed (40 s at most).
    #[track_caller]
    fn run_ok(&self, process: &str, params: &[(&str, Value)]) {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let (t, b) = self.run_with(process, params);
            if t == Told::Made {
                return;
            }
            assert!(Instant::now() < deadline, "{process} through {}: {b}", IDS[self.me]);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// How many members a set has, as a query through this node answers.
    fn try_set_count(&self, set: &str) -> Option<usize> {
        let (s, v) = self.call("POST", "/ExecuteMDXSetExpression?$expand=Tuples", Some(json!({ "MDX": set })));
        (s == 201).then(|| v["Tuples"].as_array().map_or(0, Vec::len))
    }

    /// Whether this node's catalog has an element in a dimension.
    fn has_element(&self, dim: &str, name: &str) -> bool {
        self.db().model().dimension(dim).is_ok_and(|d| d.lookup(dim, name).is_ok())
    }

    /// What this node's own copy of a cube stores in a cell, by names
    /// (`None`: the cube or an element is not there).
    fn own_at(&self, cube: &str, names: &[&str]) -> Option<CellValue> {
        let model = self.db().model();
        let c = model.cube(cube).ok()?;
        let specs: Vec<saltydb_core::ElementSpec> = names.iter().map(|s| (*s).into()).collect();
        let coords = model.resolve(c, &specs).ok()?;
        let text = Cube::is_text(&model.cube_dimensions(c).ok()?, &coords);
        Some(c.stored_now(&coords, text))
    }

    /// An attribute's value of an element on this node (`None`: none).
    fn attr(&self, dim: &str, element: &str, attribute: &str) -> Option<String> {
        let m = self.db().model();
        let d = m.dimension(dim).ok()?;
        let id = d.lookup(dim, element).ok()?;
        d.attribute_value(attribute, id).map(|v| format!("{v:?}"))
    }
}

const ELEMENTS: &str = "/Dimensions('Region')/Hierarchies('Region')/Elements";
const EDGES: &str = "/Dimensions('Region')/Hierarchies('Region')/Edges";
const ATTRIBUTES: &str = "/Dimensions('Region')/Hierarchies('Region')/ElementAttributes";
const ATTRIBUTE_CUBE: &str = concat!("/Cubes('%7DElementAttributes_Region')/", schema_alias!(), ".Update");
const SUBSETS: &str = "/Dimensions('Region')/Hierarchies('Region')/Subsets";
const M_ELEMENTS: &str = "/Dimensions('Measure')/Hierarchies('Measure')/Elements";

fn attribute(element: &str, name: &str, value: Value) -> Value {
    json!({ "Cells": [{ "Tuple@odata.bind": [
        format!("Dimensions('Region')/Hierarchies('Region')/Elements('{element}')"),
        format!("Dimensions('}}ElementAttributes_Region')/Hierarchies('}}ElementAttributes_Region')/Elements('{name}')")
    ] }], "Value": value })
}

fn elem(name: &str) -> Value {
    json!({ "Name": name, "Type": "Numeric" })
}

fn edge(parent: &str, child: &str, weight: f64) -> Value {
    json!({ "ParentName": parent, "ComponentName": child, "Weight": weight })
}

fn edge_path(parent: &str, child: &str) -> String {
    format!("{EDGES}(ParentName='{parent}',ComponentName='{child}')")
}

/// A number as JSON compares (`same`).
fn num(v: f64) -> Value {
    json!(v)
}

/// Model changes made one after another while writers write a cube
/// (`storm`): `change(round, node)` through the running nodes in turn,
/// `rounds` times, a few ms apart. Afterwards every acknowledged write is
/// on every node and the nodes agree on the model and on `cubes`.
#[track_caller]
fn changes_under_writers(
    fleet: &Fleet,
    written: &str,
    rounds: usize,
    cubes: &[&str],
    change: impl Fn(usize, &Node) + Sync,
) -> String {
    let via: Vec<usize> = fleet.up().iter().map(|n| n.me).collect();
    let ledger = storm(fleet, &via, written, 0, 200, || {
        for r in 0..rounds {
            let n = fleet.n(via[r % via.len()]);
            change(r, &n);
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    assert!(ledger.made.len() > 20, "few writes were made: {}", ledger.made.len());
    ledger.check(fleet, written);
    fleet.agree(cubes)
}

/// A request tried again for as long as it is answered `503` or `404` (a
/// node whose catalog has not yet come as far as another's): its 2xx
/// answer.
#[track_caller]
fn soon(n: &Node, method: &str, path: &str, body: Value) -> Value {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let (s, v) = n.call(method, path, Some(body.clone()));
        if (200..300).contains(&s) {
            return v;
        }
        assert!(
            (s == 503 || s == 404 || s == 409) && Instant::now() < deadline,
            "{method} {path} on {}: {s} {v}",
            IDS[n.me]
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// As `soon`, for a DELETE without a body.
#[track_caller]
fn soon_delete(n: &Node, path: &str) {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let (s, v) = n.call("DELETE", path, None);
        if (200..300).contains(&s) {
            return;
        }
        assert!((s == 503 || s == 409) && Instant::now() < deadline, "DELETE {path} on {}: {s} {v}", IDS[n.me]);
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A cell read through a node, tried while the node cannot answer yet.
#[track_caller]
fn read_soon(n: &Node, q: &str) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        if let Some(v) = n.try_mdx(q) {
            return v;
        }
        assert!(Instant::now() < deadline, "{q} through {}: no answer", IDS[n.me]);
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Every running node answers `want` to a query (within 40 s), and then
/// five times more (a cache behind the change would show).
#[track_caller]
fn all_answer(fleet: &Fleet, q: &str, want: &[Value]) {
    let up = fleet.up();
    let ok = |v: &Option<Vec<Value>>| {
        v.as_ref().is_some_and(|v| v.len() == want.len() && v.iter().zip(want).all(|(a, b)| same_or_empty(a, b)))
    };
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let seen: Vec<Option<Vec<Value>>> = up.iter().map(|n| n.try_mdx(q)).collect();
        if seen.iter().all(ok) {
            break;
        }
        assert!(Instant::now() < deadline, "{q}: every node should answer {want:?}; they answer {seen:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    for _ in 0..5 {
        for n in &up {
            let got = n.try_mdx(q);
            assert!(ok(&got), "{q}: node {} answered {want:?} and then {got:?}", IDS[n.me]);
        }
    }
}

/// (An empty number cell and a zero are one answer, as are an empty text
/// and an empty string.)
fn same_or_empty(a: &Value, b: &Value) -> bool {
    let zero = |v: &Value| v.is_null() || v.as_f64() == Some(0.0);
    same(a, b) || (zero(a) && zero(b))
}

fn q(cube: &str, region: &str, m: &str) -> String {
    cell_q(cube, region, m)
}

use saltydb_core::{AttrValue, Cube};

// ===========================================================================
// Part A: model changes racing writes and reads of cubes on other shards
// ===========================================================================

// --- model changes while a cube of another shard is written ---------------

/// Hazard: leaves added to the dimension of a cube that is being written on
/// another shard (the element ids its cells are kept by grow under the
/// writers): no acknowledged write is lost or moved to another element, the
/// new leaves are empty and counted in the total on every node.
#[test]
fn leaves_added_to_the_dimension_of_a_cube_written_on_another_shard() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    changes_under_writers(&fleet, "K1", 24, &["K0", "K1"], |r, n| {
        soon(n, "POST", ELEMENTS, elem(&format!("X{r}")));
        soon(n, "POST", EDGES, edge("Total", &format!("X{r}"), 1.0));
        // The new leaf written at once in a cube of a third shard.
        soon(
            n,
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update(&format!("X{r}"), "Units", json!(r + 1)),
        );
    });
    all_answer(&fleet, &q("K0", "Total", "Units"), &[num((1..=24).sum::<usize>() as f64)]);
    for r in 0..24 {
        assert!(fleet.n(0).own_at("K1", &[&format!("X{r}"), "Sales"]) == Some(CellValue::Number(0.0)));
    }
}

/// Hazard: leaves of a dimension deleted while a cube that has cells on
/// them is written on another shard: their cells are purged from every
/// copy of both cubes, the writes to the other leaves stay.
#[test]
fn leaves_with_cells_deleted_while_a_cube_of_another_shard_is_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    let a = fleet.n(0);
    for r in 0..12 {
        soon(&a, "POST", ELEMENTS, elem(&format!("Y{r}")));
        soon(&a, "POST", EDGES, edge("Total", &format!("Y{r}"), 1.0));
        for k in ["K0", "K1", "K2"] {
            soon(
                &a,
                "POST",
                &format!("/Cubes('{k}')/{SCHEMA_ALIAS}.Update"),
                update(&format!("Y{r}"), "Units", json!(100)),
            );
        }
    }
    drop(a);
    changes_under_writers(&fleet, "K1", 12, &["K0", "K1", "K2"], |r, n| {
        soon_delete(n, &format!("{ELEMENTS}('Y{r}')"));
    });
    for k in ["K0", "K1", "K2"] {
        all_answer(&fleet, &q(k, "Total", "Units"), &[Value::Null]);
        for n in fleet.up() {
            let left: Vec<String> = cells_print(&n, k).unwrap().into_keys().filter(|c| c.contains('Y')).collect();
            assert!(left.is_empty(), "{}: cells of deleted leaves in {k}: {left:?}", IDS[n.me]);
        }
    }
}

/// Hazard: the totals of a dimension rewired (leaves moved between
/// consolidations, weights changed) while a cube of another shard is
/// written: every node's totals are the sums over the edges as they end.
#[test]
fn totals_rewired_while_a_cube_of_another_shard_is_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    let a = fleet.n(0);
    for g in ["G0", "G1", "G2"] {
        soon(&a, "POST", ELEMENTS, json!({ "Name": g, "Type": "Consolidated" }));
    }
    for r in 0..6 {
        soon(&a, "POST", EDGES, edge("G0", &format!("R{r}"), 1.0));
        soon(
            &a,
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update(&format!("R{r}"), "Units", json!(1 << r)),
        );
    }
    drop(a);
    // Round r moves leaf r % 6 from the group it is in to the next, with
    // weight r + 1.
    let mut at = [0usize; 6];
    let mut weight = [1.0f64; 6];
    for r in 0..16 {
        let leaf = r % 6;
        at[leaf] = (at[leaf] + 1) % 3;
        weight[leaf] = (r + 1) as f64;
    }
    changes_under_writers(&fleet, "K1", 16, &["K0", "K1"], |r, n| {
        let leaf = r % 6;
        let from = (r / 6) % 3;
        let to = (from + 1) % 3;
        soon_delete(n, &edge_path(&format!("G{from}"), &format!("R{leaf}")));
        soon(n, "POST", EDGES, edge(&format!("G{to}"), &format!("R{leaf}"), (r + 1) as f64));
    });
    for g in 0..3 {
        let want: f64 = (0..6).filter(|l| at[*l] == g).map(|l| weight[l] * f64::from(1u32 << l)).sum();
        all_answer(&fleet, &q("K0", &format!("G{g}"), "Units"), &[num(want)]);
    }
}

/// Hazard: attribute values written (through the control cube, a catalog
/// write) while a cube of another shard is written: every node ends with
/// the last value of each element.
#[test]
fn attribute_values_written_while_a_cube_of_another_shard_is_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Zone", "Type": "String" }));
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Factor", "Type": "Numeric" }));
    fleet.settle();
    changes_under_writers(&fleet, "K1", 30, &["K1"], |r, n| {
        soon(n, "POST", ATTRIBUTE_CUBE, attribute(&format!("R{}", r % 10), "Zone", json!(format!("z{r}"))));
        soon(n, "POST", ATTRIBUTE_CUBE, attribute(&format!("R{}", r % 10), "Factor", json!(r)));
    });
    for n in fleet.up() {
        for e in 0..10 {
            let last = 20 + e;
            assert_eq!(
                n.attr("Region", &format!("R{e}"), "Zone"),
                Some(format!("{:?}", AttrValue::Text(format!("z{last}"))))
            );
        }
    }
}

/// Hazard: an alias made and its values handed from element to element
/// while a cube of another shard is written: a query by an alias names the
/// element that has it last, on every node.
#[test]
fn aliases_handed_between_elements_while_a_cube_of_another_shard_is_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    let a = fleet.n(0);
    soon(&a, "POST", ATTRIBUTES, json!({ "Name": "Label", "Type": "Alias" }));
    for r in 0..8 {
        soon(
            &a,
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update(&format!("R{r}"), "Units", json!(r + 1)),
        );
    }
    drop(a);
    // Round r gives "Tag{r % 4}" to R{r % 8}, taking it from where it was.
    let mut owner: BTreeMap<usize, usize> = BTreeMap::new();
    for r in 0..16 {
        owner.insert(r % 4, r % 8);
    }
    changes_under_writers(&fleet, "K1", 16, &["K0"], |r, n| {
        // (The alias leaves the element that had it first: an alias names
        // one element.)
        let before = (r + 8 - 4) % 8;
        if r >= 4 {
            soon(n, "POST", ATTRIBUTE_CUBE, attribute(&format!("R{before}"), "Label", json!("")));
        }
        soon(n, "POST", ATTRIBUTE_CUBE, attribute(&format!("R{}", r % 8), "Label", json!(format!("Tag{}", r % 4))));
    });
    for (tag, el) in owner {
        all_answer(&fleet, &q("K0", &format!("Tag{tag}"), "Units"), &[num((el + 1) as f64)]);
    }
}

/// Hazard: the rules of the cube being written replaced again and again
/// under the writers (rule values kept over stored values that change):
/// every node's rule cells follow the last rules over the stored cells.
#[test]
fn rules_of_the_written_cube_replaced_under_its_writers() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    changes_under_writers(&fleet, "K1", 12, &["K1"], |r, n| {
        soon(n, "PATCH", "/Cubes('K1')", json!({ "Rules": format!("['Units'] = N: ['Sales'] * {};\n", r + 2) }));
    });
    for s in [0usize, 7, 13] {
        let sales = fleet.n(0).own("K1", &format!("R{s}"), "Sales");
        all_answer(&fleet, &q("K1", &format!("R{s}"), "Units"), &[num(sales * 13.0)]);
    }
}

/// Hazard: a rule of one shard's cube that reads (DB) the cube written on
/// another shard, replaced under the writers: every node answers the last
/// rule over the other cube's cells as they end.
#[test]
fn a_rule_reading_the_written_cube_from_another_shard_replaced_under_writers() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    changes_under_writers(&fleet, "K1", 9, &["K1", "K2"], |r, n| {
        soon(
            n,
            "PATCH",
            "/Cubes('K2')",
            json!({ "Rules": format!("['Units'] = N: DB('K1', !Region, 'Sales') + {r};\n") }),
        );
    });
    for s in [1usize, 9, 30] {
        let sales = fleet.n(1).own("K1", &format!("R{s}"), "Sales");
        all_answer(&fleet, &q("K2", &format!("R{s}"), "Units"), &[num(sales + 8.0)]);
    }
}

/// Hazard: subsets of the written cube's dimension made, changed and
/// deleted under the writers: every node ends with the same subsets and
/// their members.
#[test]
fn subsets_made_changed_and_deleted_while_a_cube_of_another_shard_is_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    let model = changes_under_writers(&fleet, "K1", 18, &["K1"], |r, n| {
        let name = format!("Pick{}", r % 6);
        match r / 6 {
            0 => {
                soon(n, "POST", SUBSETS, json!({ "Name": name, "Expression": format!("{{[Region].[Region].[R{r}]}}") }))
            }
            1 => soon(
                n,
                "PATCH",
                &format!("{SUBSETS}('{name}')"),
                json!({ "Expression": "{[Region].[Region].[Total].Children}" }),
            ),
            _ if r % 2 == 0 => {
                soon_delete(n, &format!("{SUBSETS}('{name}')"));
                Value::Null
            }
            _ => Value::Null,
        };
    });
    for i in 0..6 {
        assert_eq!(model.contains(&format!("Pick{i} ")), i % 2 == 1, "Pick{i}: {model}");
    }
    let sum = fleet.n(0).try_set_count(concat!("{", name_prefix!(), "SUBSETTOSET([Region].[Region], 'Pick1')}"));
    assert_eq!(sum, Some(900), "the members of a subset changed to the children of Total");
}

/// Hazard: views of the written cube made, replaced and deleted under the
/// writers: every node ends with the same views, and a view run through
/// each node answers the cube's cells as they end.
#[test]
fn views_of_the_written_cube_made_and_replaced_under_its_writers() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    changes_under_writers(&fleet, "K1", 12, &["K1"], |r, n| {
        let name = format!("Board{}", r % 4);
        let view = json!({ "@odata.type": concat!(type_namespace!(), ".MDXView"), "Name": name, "MDX": q("K1", &format!("R{r}"), "Sales") });
        match r / 4 {
            0 => {
                soon(n, "POST", "/Cubes('K1')/Views", view);
            }
            1 => {
                soon(n, "PATCH", &format!("/Cubes('K1')/Views('{name}')"), json!({ "MDX": q("K1", "Total", "Sales") }));
            }
            _ if r % 2 == 0 => soon_delete(n, &format!("/Cubes('K1')/Views('{name}')")),
            _ => {}
        }
    });
    let total = read_soon(&fleet.n(0), &q("K1", "Total", "Sales"));
    for n in fleet.up() {
        for v in ["Board1", "Board3"] {
            let (s, b) = n.call(
                "POST",
                &format!("/Cubes('K1')/Views('{v}')/{SCHEMA_ALIAS}.Execute?$expand=Cells($select=Value)"),
                Some(json!({})),
            );
            assert_eq!(s, 201, "{v} through {}: {b}", IDS[n.me]);
            assert!(same(&b["Cells"][0]["Value"], &total[0]), "{v} through {}: {b}, not {:?}", IDS[n.me], total);
        }
        let (s, _) =
            n.call("POST", concat!("/Cubes('K1')/Views('Board0')/", schema_alias!(), ".Execute"), Some(json!({})));
        assert_eq!(s, 404, "a deleted view runs through {}", IDS[n.me]);
    }
}

/// Hazard: dimensions and cubes over them made and deleted (cubes placed
/// on shards, the written one's among them) while a cube is written: the
/// nodes agree on what is left, and a cube made last holds its cell.
#[test]
fn cubes_made_and_deleted_beside_a_cube_being_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    let model = changes_under_writers(&fleet, "K1", 12, &["K1"], |r, n| {
        let (d, c) = (format!("Bay{r}"), format!("Crate{r}"));
        soon(n, "POST", "/Dimensions", dim(&d, &["p", "q"]));
        soon(
            n,
            "POST",
            "/Cubes",
            json!({ "Name": c, "Dimensions@odata.bind": ["Dimensions('Region')", format!("Dimensions('{d}')")] }),
        );
        let cell = json!({ "Cells": [{ "Tuple@odata.bind": [
            "Dimensions('Region')/Hierarchies('Region')/Elements('R3')".to_string(),
            format!("Dimensions('{d}')/Hierarchies('{d}')/Elements('q')") ] }], "Value": r + 1 });
        soon(n, "POST", &format!("/Cubes('{c}')/{SCHEMA_ALIAS}.Update"), cell);
        if r % 3 == 0 {
            soon_delete(n, &format!("/Cubes('{c}')"));
            soon_delete(n, &format!("/Dimensions('{d}')"));
        }
    });
    for r in 0..12 {
        assert_eq!(model.contains(&format!("C Crate{r} ")), r % 3 != 0, "Crate{r}");
    }
    for n in fleet.up() {
        for r in [1usize, 5, 11] {
            let c = format!("Crate{r}");
            if holds(&n, &c) {
                assert_eq!(n.own_at(&c, &["R3", "q"]), Some(CellValue::Number((r + 1) as f64)), "{c} on {}", IDS[n.me]);
            }
        }
    }
}

/// Hazard: elements added to the other dimension of the written cube
/// (measures) and written at once through the node that made them, as the
/// writers go on: each new measure holds its cell on every copy.
#[test]
fn measures_added_to_the_written_cube_and_written_at_once() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    changes_under_writers(&fleet, "K1", 15, &["K1"], |r, n| {
        let m = format!("M{r}");
        soon(n, "POST", M_ELEMENTS, elem(&m));
        let (s, b) = n.write("K1", "R0", &m, (r + 1) as f64);
        assert!((200..300).contains(&s), "the write of {m} through the node that made it: {s} {b}");
    });
    for r in 0..15 {
        all_answer(&fleet, &q("K1", "R0", &format!("M{r}")), &[num((r + 1) as f64)]);
    }
}

/// Hazard: a hierarchy added to the written cube's dimension, given
/// consolidations over leaves being written: a query of the new
/// hierarchy's totals answers the sums of its leaves on every node.
#[test]
fn a_hierarchy_added_to_a_dimension_under_writers() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    let a = fleet.n(0);
    for r in 0..4 {
        soon(
            &a,
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update(&format!("R{r}"), "Units", json!(r + 1)),
        );
    }
    drop(a);
    changes_under_writers(&fleet, "K1", 1, &["K0", "K1"], |_, n| {
        soon(
            n,
            "POST",
            "/Dimensions('Region')/Hierarchies",
            json!({ "Name": "Zones", "Elements": [{ "Name": "R0" }, { "Name": "R1" }, { "Name": "R2" }, { "Name": "R3" },
                { "Name": "Odd", "Type": "Consolidated" }, { "Name": "Even", "Type": "Consolidated" }],
                "Edges": [{ "ParentName": "Even", "ComponentName": "R0" }, { "ParentName": "Odd", "ComponentName": "R1" },
                    { "ParentName": "Even", "ComponentName": "R2" }, { "ParentName": "Odd", "ComponentName": "R3" }] }),
        );
    });
    let zq = |z: &str| format!("SELECT {{[Region].[Zones].[{z}]}} ON 0 FROM [K0] WHERE ([Measure].[Measure].[Units])");
    all_answer(&fleet, &zq("Odd"), &[num(6.0)]);
    all_answer(&fleet, &zq("Even"), &[num(4.0)]);
}

/// Hazard: the written cube moved to another shard while leaves are added
/// to its dimension and written through other nodes: no write is lost, the
/// nodes agree where the cube is and what it holds.
#[test]
fn the_written_cube_moved_while_its_dimension_grows() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    let from = fleet.shard("K1");
    changes_under_writers(&fleet, "K1", 10, &["K1"], |r, n| {
        let x = format!("X{r}");
        soon(n, "POST", ELEMENTS, elem(&x));
        soon(n, "POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update(&x, "Units", json!(r + 1)));
        if r == 4 {
            soon(n, "POST", "/Cubes('K1')/saltydb.MoveToShard", json!({ "Shard": (from + 1) % 3 }));
        }
    });
    assert_eq!(fleet.shard("K1"), (from + 1) % 3);
    for r in 0..10 {
        fleet.all_own("K1", &format!("X{r}"), "Units", (r + 1) as f64);
    }
}

/// Hazard: users and groups made and memberships changed (control cubes
/// of the catalog) by runs on every node while a cube is written: the
/// nodes agree on users, groups and memberships.
#[test]
fn users_and_groups_changed_while_a_cube_is_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    fleet.process(
        "People",
        &[("pI", json!(0))],
        "u = 'clerk' | NumberToString(pI);\ng = 'crew' | NumberToString(Mod(pI, 3));\nIF(DimIx('}Groups', g) = 0);\n AddGroup(g);\nENDIF;\nAddClient(u);",
    );
    fleet.process(
        "Join",
        &[("pI", json!(0))],
        "AssignClientToGroup('clerk' | NumberToString(pI), 'crew' | NumberToString(Mod(pI, 3)));",
    );
    fleet.settle();
    let model = changes_under_writers(&fleet, "K1", 12, &[], |r, n| {
        n.run_ok("People", &[("pI", json!(r))]);
        n.run_ok("Join", &[("pI", json!(r))]);
    });
    for r in 0..12 {
        assert!(model.contains(&format!("\"clerk{r} true\"")), "clerk{r}: users {}", model.lines().last().unwrap());
    }
    assert!(model.contains("crew2"), "the groups: {model}");
}

/// Hazard: element security written by runs (a control cube of the
/// catalog) while a cube is written: the nodes agree on every right.
#[test]
fn element_security_written_while_a_cube_is_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    fleet.process("Crew", &[], "AddGroup('Pickers');\nAddGroup('Packers');");
    fleet.n(0).run_ok("Crew", &[]);
    fleet.process(
        "Rights",
        &[("pE", json!("R0")), ("pR", json!("READ"))],
        "ElementSecurityPut(pR, 'Region', pE, 'Pickers');\nElementSecurityPut('WRITE', 'Region', pE, 'Packers');",
    );
    fleet.settle();
    let model = changes_under_writers(&fleet, "K1", 15, &[], |r, n| {
        let right = ["READ", "NONE", "WRITE"][r % 3];
        n.run_ok("Rights", &[("pE", json!(format!("R{}", r % 5))), ("pR", json!(right))]);
    });
    assert!(model.contains("}ElementSecurity_Region"), "the element security cube: {model}");
}

// --- runs that change the model and write cells of several shards ---------

/// Runs of `name` through every running node at once, `each` per node with
/// `pI` = node * 1000 + i: what each run said.
fn runs_everywhere(fleet: &Fleet, name: &str, each: usize, extra: &[(&str, Value)]) -> Vec<(usize, Told, Value)> {
    let nodes = fleet.up();
    std::thread::scope(|sc| {
        let hs: Vec<_> = nodes
            .iter()
            .map(|n| {
                sc.spawn(move || {
                    let mut out = Vec::new();
                    for i in 0..each {
                        let id = n.me * 1000 + i + 1;
                        let mut params = vec![("pI", json!(id))];
                        params.extend(extra.iter().cloned());
                        let (t, b) = n.run_with(name, &params);
                        out.push((id, t, b));
                    }
                    out
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    })
}

const INSERT_AND_WRITE: &str = "e = 'P' | NumberToString(pI);\n\
DimensionElementInsertDirect('Region', '', e, 'N');\n\
DimensionElementComponentAddDirect('Region', 'Total', e, 1);\n\
CellPutN(pI, 'K0', e, 'Sales');\n\
CellPutN(pI + 1, 'K1', e, 'Sales');\n\
CellPutN(pI + 2, 'K2', e, 'Sales');\n\
AttrPutS('c' | NumberToString(pI), 'Region', e, 'Code');\n\
AttrPutN(pI, 'Region', e, 'Num');";

/// Each run's element, its three cells and its two attribute values on
/// every node (both only for a run that completed; nothing in part of
/// any run).
#[track_caller]
fn insert_and_write_whole(fleet: &Fleet, told: &[(usize, Told, Value)]) {
    fleet.no_prepared();
    for n in fleet.up() {
        wait_until("the runs on every node", || {
            told.iter().all(|(id, t, _)| {
                let e = format!("P{id}");
                let there = n.has_element("Region", &e);
                let cells = ["K0", "K1", "K2"]
                    .iter()
                    .enumerate()
                    .filter(|(_, k)| holds(&n, k))
                    .all(|(i, k)| n.own_at(k, &[&e, "Sales"]) == Some(CellValue::Number((id + i) as f64)));
                let attrs = n.attr("Region", &e, "Code") == Some(format!("{:?}", AttrValue::Text(format!("c{id}"))))
                    && n.attr("Region", &e, "Num").is_some();
                match t {
                    Told::Made => there && cells && attrs,
                    _ => !there || (cells && attrs),
                }
            })
        });
    }
}

/// Hazard: runs on every node at once, each adding an element (ids given
/// by the catalog as the runs commit, in whatever order), writing it in
/// cubes of three shards (two-phase commit) and writing its attributes
/// (catalog writes by element name): every element has its own cells and
/// values on every node, none another run's.
#[test]
fn runs_on_every_node_adding_an_element_and_writing_it_in_three_shards() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 20);
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Code", "Type": "String" }));
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Num", "Type": "Numeric" }));
    fleet.process("Insert", &[("pI", json!(0))], INSERT_AND_WRITE);
    fleet.settle();
    let told = runs_everywhere(&fleet, "Insert", 8, &[]);
    let odd: Vec<&(usize, Told, Value)> = told.iter().filter(|t| t.1 != Told::Made).collect();
    assert!(odd.is_empty(), "runs on a healthy cluster failed: {odd:?}");
    insert_and_write_whole(&fleet, &told);
    fleet.agree(&["K0", "K1", "K2"]);
    let sum: usize = told.iter().map(|t| t.0).sum();
    all_answer(&fleet, &q("K0", "Total", "Sales"), &[num(sum as f64)]);
}

/// Hazard: runs that change the model and write two shards, then fail
/// (`ProcessError`) or roll back, on every node at once, beside runs
/// that complete: nothing of a failed run is on any node (no element, no
/// cell, no attribute value), all of a completed one is.
#[test]
fn failed_runs_with_model_changes_leave_nothing_on_any_node() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 20);
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Code", "Type": "String" }));
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Num", "Type": "Numeric" }));
    fleet.process(
        "Maybe",
        &[("pI", json!(0))],
        &format!("{INSERT_AND_WRITE}\nIF(Mod(pI, 3) = 1);\n ProcessError;\nENDIF;\nIF(Mod(pI, 3) = 2);\n ProcessRollback;\nENDIF;"),
    );
    fleet.settle();
    let told = runs_everywhere(&fleet, "Maybe", 9, &[]);
    fleet.no_prepared();
    fleet.agree(&["K0", "K1", "K2"]);
    for n in fleet.up() {
        for (id, t, b) in &told {
            let e = format!("P{id}");
            if id % 3 == 0 {
                assert_eq!(*t, Told::Made, "{b}");
                assert!(n.has_element("Region", &e), "{e} of a completed run on {}", IDS[n.me]);
            } else {
                assert_ne!(*t, Told::Made, "a run that fails said it completed: {b}");
                assert!(!n.has_element("Region", &e), "{e} of a failed run on {}", IDS[n.me]);
            }
        }
        for k in ["K0", "K1", "K2"] {
            let stray: Vec<String> = cells_print(&n, k).unwrap().into_iter().map(|(c, v)| format!("{c}={v}")).collect();
            assert_eq!(stray.len(), told.len() / 3, "{k} on {}: {stray:?}", IDS[n.me]);
        }
    }
}

/// Hazard: runs that delete an element and add it again (the same name, a
/// new id on the catalog) while other nodes write the element by REST: the
/// nodes end with the same cells, and no cell of the element as it was
/// before a delete shows on the element added again after it.
#[test]
fn runs_deleting_and_adding_again_an_element_others_write() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 20);
    soon(&fleet.n(0), "POST", ELEMENTS, elem("Flux"));
    fleet.process(
        "Renew",
        &[("pI", json!(0))],
        "DimensionElementDeleteDirect('Region', 'Flux');\nDimensionElementInsertDirect('Region', '', 'Flux', 'N');\nCellPutN(pI, 'K1', 'Flux', 'Units');",
    );
    fleet.settle();
    let stop = AtomicBool::new(false);
    let (a, b, c) = (fleet.n(0), fleet.n(1), fleet.n(2));
    std::thread::scope(|sc| {
        for (w, n) in [&b, &c].into_iter().enumerate() {
            let stop = &stop;
            sc.spawn(move || {
                let mut v = 0.0;
                while !stop.load(Ordering::Relaxed) {
                    v += 1.0;
                    let _ = n.write(["K0", "K1"][w], "Flux", "Sales", v);
                }
            });
        }
        for i in 0..12 {
            a.run_ok("Renew", &[("pI", json!(1000 + i))]);
        }
        stop.store(true, Ordering::Relaxed);
    });
    fleet.agree(&["K0", "K1"]);
    // The last run's cell is there (it was the last change of the element
    // in K1's Units: no writer writes Units).
    fleet.all_own("K1", "Flux", "Units", 1011.0);
}

/// Hazard: a run with no model changes of its own writes an element that
/// another node deletes and adds again as a text element meanwhile (the
/// run resolves its cells on its own node's model): no number is stored on
/// the text element on any node, and the nodes agree.
#[test]
fn runs_writing_numbers_to_an_element_retyped_as_text_meanwhile() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 20);
    soon(&fleet.n(0), "POST", M_ELEMENTS, elem("Flip"));
    fleet.process(
        "Fill",
        &[("pI", json!(0))],
        "i = 0;\nWHILE(i < 20);\n CellPutN(pI + i, 'K1', 'R' | NumberToString(i), 'Flip');\n i = i + 1;\nEND;",
    );
    fleet.settle();
    let stop = AtomicBool::new(false);
    let (a, b) = (fleet.n(0), fleet.n(1));
    let mut text = false;
    std::thread::scope(|sc| {
        let stop = &stop;
        let h = sc.spawn(move || {
            let mut runs = 0;
            while !stop.load(Ordering::Relaxed) {
                let _ = b.run_with("Fill", &[("pI", json!(runs * 100))]);
                runs += 1;
            }
            runs
        });
        for i in 0..9 {
            text = i % 2 == 0;
            soon_delete(&a, &format!("{M_ELEMENTS}('Flip')"));
            soon(&a, "POST", M_ELEMENTS, json!({ "Name": "Flip", "Type": if text { "String" } else { "Numeric" } }));
            std::thread::sleep(Duration::from_millis(30));
        }
        stop.store(true, Ordering::Relaxed);
        assert!(h.join().unwrap() > 3, "few runs");
    });
    fleet.no_prepared();
    fleet.agree(&["K1"]);
    for n in fleet.up() {
        let cells = cells_print(&n, "K1").unwrap();
        let wrong: Vec<&String> = cells
            .iter()
            .filter(|(c, v)| c.ends_with("/Flip") && text && v.starts_with("Number"))
            .map(|(c, _)| c)
            .collect();
        assert!(wrong.is_empty(), "numbers stored on a text element on {}: {wrong:?}", IDS[n.me]);
    }
}

/// Hazard: runs that make a cube (placed on a shard as the catalog
/// commits) and write it in one transaction, on every node at once: every
/// cube is on every node with its cell, on whichever shard it landed.
#[test]
fn runs_on_every_node_making_a_cube_and_writing_it() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 0, 20);
    fleet.process(
        "Box",
        &[("pI", json!(0))],
        "c = 'Box' | NumberToString(pI);\nCubeCreate(c, 'Region', 'Measure');\nCellPutN(pI + 1, c, 'R1', 'Sales');\nCellPutN(pI + 2, c, 'R2', 'Units');",
    );
    fleet.settle();
    let told = runs_everywhere(&fleet, "Box", 4, &[]);
    assert!(told.iter().all(|t| t.1 == Told::Made), "runs failed: {told:?}");
    fleet.no_prepared();
    let cubes: Vec<String> = told.iter().map(|t| format!("Box{}", t.0)).collect();
    let refs: Vec<&str> = cubes.iter().map(String::as_str).collect();
    fleet.agree(&refs);
    for (id, _, _) in &told {
        fleet.all_own(&format!("Box{id}"), "R1", "Sales", (id + 1) as f64);
        fleet.all_own(&format!("Box{id}"), "R2", "Units", (id + 2) as f64);
    }
}

/// Hazard: runs that destroy a cube and make it again under the same name
/// while other nodes write the cube: the nodes agree on its cells (none
/// of a cube before a destroy on the cube made after it).
#[test]
fn runs_destroying_and_making_again_a_cube_others_write() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 40);
    fleet.process(
        "Remake",
        &[("pI", json!(0))],
        "CubeDestroy('Bin');\nCubeCreate('Bin', 'Region', 'Measure');\nCellPutN(pI, 'Bin', 'R0', 'Units');",
    );
    soon(&fleet.n(0), "POST", "/Cubes", cube("Bin"));
    fleet.settle();
    let stop = AtomicBool::new(false);
    let (a, b, c) = (fleet.n(0), fleet.n(1), fleet.n(2));
    std::thread::scope(|sc| {
        for (w, n) in [&b, &c].into_iter().enumerate() {
            let stop = &stop;
            sc.spawn(move || {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    let _ = n.write("Bin", &format!("R{}", 1 + (i % 30)), "Sales", (w * 1000 + i) as f64);
                    i += 1;
                }
            });
        }
        for i in 0..8 {
            a.run_ok("Remake", &[("pI", json!(i + 1))]);
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Relaxed);
    });
    fleet.no_prepared();
    fleet.agree(&["Bin"]);
    fleet.all_own("Bin", "R0", "Units", 8.0);
}

/// Hazard: runs clearing a whole cube (`CubeClearData`) through one node
/// while a cube of another shard is written through all: the other cube
/// keeps every write, the cleared one ends alike on every copy.
#[test]
fn runs_clearing_a_cube_while_a_cube_of_another_shard_is_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    fleet.process("Wipe", &[("pI", json!(0))], "CubeClearData('K0');\nCellPutN(pI, 'K0', 'R0', 'Units');");
    fleet.settle();
    changes_under_writers(&fleet, "K1", 6, &["K0"], |r, n| {
        soon(n, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R5", "Sales", json!(r)));
        n.run_ok("Wipe", &[("pI", json!(r + 1))]);
    });
    fleet.all_own("K0", "R0", "Units", 6.0);
    fleet.all_own("K0", "R5", "Sales", 0.0);
}

/// Hazard: a run that calls another (`ExecuteProcess`, one transaction)
/// where the called one adds the element and the caller writes it in two
/// shards and sets its attribute, on every node at once.
#[test]
fn called_processes_adding_elements_their_callers_write() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 20);
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Code", "Type": "String" }));
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Num", "Type": "Numeric" }));
    fleet.process("Add", &[("pE", json!(""))], "DimensionElementInsertDirect('Region', '', pE, 'N');\nDimensionElementComponentAddDirect('Region', 'Total', pE, 1);");
    fleet.process(
        "Caller",
        &[("pI", json!(0))],
        "e = 'P' | NumberToString(pI);\nExecuteProcess('Add', 'pE', e);\nCellPutN(pI, 'K0', e, 'Sales');\nCellPutN(pI + 1, 'K1', e, 'Sales');\nCellPutN(pI + 2, 'K2', e, 'Sales');\nAttrPutS('c' | NumberToString(pI), 'Region', e, 'Code');\nAttrPutN(pI, 'Region', e, 'Num');",
    );
    fleet.settle();
    let told = runs_everywhere(&fleet, "Caller", 5, &[]);
    assert!(told.iter().all(|t| t.1 == Told::Made), "runs failed: {told:?}");
    insert_and_write_whole(&fleet, &told);
    fleet.agree(&["K0", "K1", "K2"]);
}

/// Hazard: atomic batches (`$batch` with one atomicity group) on every
/// node at once, each adding an element, writing its attribute and its
/// cells in two shards: all of a batch answered as made, nothing in part.
#[test]
fn batches_on_every_node_adding_an_element_and_writing_two_shards() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 20);
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Code", "Type": "String" }));
    fleet.settle();
    let nodes = fleet.up();
    let told: Vec<(usize, bool)> = std::thread::scope(|sc| {
        let hs: Vec<_> = nodes
            .iter()
            .map(|n| {
                sc.spawn(move || {
                    let mut out = Vec::new();
                    for i in 0..10 {
                        let id = n.me * 100 + i;
                        let e = format!("B{id}");
                        let part = |no: &str, url: &str, body: Value| {
                            json!({ "id": no, "atomicityGroup": "g", "method": "POST", "url": url,
                                "headers": { "Content-Type": "application/json" }, "body": body })
                        };
                        let requests = json!([
                            part("1", "Dimensions('Region')/Hierarchies('Region')/Elements", elem(&e)),
                            part(
                                "2",
                                concat!("Cubes('%7DElementAttributes_Region')/", schema_alias!(), ".Update"),
                                attribute(&e, "Code", json!(format!("c{id}")))
                            ),
                            part(
                                "3",
                                concat!("Cubes('K0')/", schema_alias!(), ".Update"),
                                update(&e, "Sales", json!(id + 1))
                            ),
                            part(
                                "4",
                                concat!("Cubes('K1')/", schema_alias!(), ".Update"),
                                update(&e, "Sales", json!(id + 2))
                            ),
                        ]);
                        let (s, b) = n.call("POST", "/$batch", Some(json!({ "requests": requests })));
                        let ok = s == 200
                            && b["responses"].as_array().is_some_and(|r| {
                                r.len() == 4 && r.iter().all(|r| r["status"].as_u64().is_some_and(|s| s < 300))
                            });
                        out.push((id, ok));
                    }
                    out
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    assert!(told.iter().all(|t| t.1), "batches failed on a healthy cluster: {told:?}");
    fleet.no_prepared();
    fleet.agree(&["K0", "K1"]);
    for n in fleet.up() {
        for (id, _) in &told {
            let e = format!("B{id}");
            assert_eq!(
                n.own_at("K0", &[&e, "Sales"]),
                Some(CellValue::Number((id + 1) as f64)),
                "{e} on {}",
                IDS[n.me]
            );
            assert_eq!(
                n.own_at("K1", &[&e, "Sales"]),
                Some(CellValue::Number((id + 2) as f64)),
                "{e} on {}",
                IDS[n.me]
            );
            assert_eq!(
                n.attr("Region", &e, "Code"),
                Some(format!("{:?}", AttrValue::Text(format!("c{id}")))),
                "{e} on {}",
                IDS[n.me]
            );
        }
    }
}

/// Hazard: a run that adds an element, writes it, sets its attribute,
/// then deletes it and adds it again and writes only the second one (the
/// catalog must stage the run's changes in their order): on every node
/// the element holds the second cell only and no attribute value.
#[test]
fn a_run_writing_an_element_it_deletes_and_adds_again() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 20);
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Code", "Type": "String" }));
    fleet.process(
        "Twice",
        &[("pI", json!(0))],
        "e = 'T' | NumberToString(pI);\nDimensionElementInsertDirect('Region', '', e, 'N');\nCellPutN(1, 'K0', e, 'Sales');\nCellPutN(1, 'K1', e, 'Sales');\nAttrPutS('first', 'Region', e, 'Code');\nDimensionElementDeleteDirect('Region', e);\nDimensionElementInsertDirect('Region', '', e, 'N');\nCellPutN(2, 'K1', e, 'Units');",
    );
    fleet.settle();
    let told = runs_everywhere(&fleet, "Twice", 4, &[]);
    assert!(told.iter().all(|t| t.1 == Told::Made), "runs failed: {told:?}");
    fleet.no_prepared();
    fleet.agree(&["K0", "K1"]);
    for n in fleet.up() {
        for (id, _, _) in &told {
            let e = format!("T{id}");
            assert_eq!(n.own_at("K0", &[&e, "Sales"]), Some(CellValue::Number(0.0)), "{e} K0 on {}", IDS[n.me]);
            assert_eq!(n.own_at("K1", &[&e, "Sales"]), Some(CellValue::Number(0.0)), "{e} K1 Sales on {}", IDS[n.me]);
            assert_eq!(n.own_at("K1", &[&e, "Units"]), Some(CellValue::Number(2.0)), "{e} K1 Units on {}", IDS[n.me]);
            assert_eq!(n.attr("Region", &e, "Code"), None, "{e}'s attribute on {}", IDS[n.me]);
        }
    }
}

/// Hazard: a run builds a subset and a view over it on a cube of another
/// shard (catalog changes) and writes the cells the view shows: the view
/// run through every node answers those cells.
#[test]
fn a_run_making_a_subset_and_a_view_over_it_on_another_shard() {
    let fleet = Fleet::new(3, 1);
    fleet.model(3, 3, 20);
    fleet.process(
        "Report",
        &[],
        "SubsetCreate('Region', 'Few');\nSubsetElementInsert('Region', 'Few', 'R2', 1);\nSubsetElementInsert('Region', 'Few', 'R4', 2);\n\
ViewCreate('K2', 'Look');\nViewSubsetAssign('K2', 'Look', 'Region', 'Few');\nViewColumnDimensionSet('K2', 'Look', 'Region', 1);\nViewRowDimensionSet('K2', 'Look', 'Measure', 1);\n\
CellPutN(20, 'K2', 'R2', 'Sales');\nCellPutN(40, 'K2', 'R4', 'Sales');",
    );
    fleet.settle();
    fleet.n(1).run_ok("Report", &[]);
    fleet.no_prepared();
    for n in fleet.up() {
        let mut got = (0, Value::Null);
        wait_until("the view through every node", || {
            got = n.call(
                "POST",
                concat!("/Cubes('K2')/Views('Look')/", schema_alias!(), ".Execute?$expand=Cells($select=Value)"),
                Some(json!({})),
            );
            got.0 == 201
        });
        let cells: Vec<Value> = got.1["Cells"].as_array().unwrap().iter().map(|c| c["Value"].clone()).collect();
        assert!(
            cells.iter().any(|v| same(v, &json!(20))) && cells.iter().any(|v| same(v, &json!(40))),
            "the view through {}: {cells:?}",
            IDS[n.me]
        );
    }
    fleet.agree(&["K2"]);
}

// --- reads through nodes that do not hold the shard (one copy of each) ---

/// One copy of every shard: each cube's cells are on one node only, and
/// the other nodes ask it.
fn single_copies(cubes: usize, leaves: usize) -> Fleet {
    let fleet = Fleet::new(3, 1);
    fleet.model(3, cubes, leaves);
    fleet
}

/// The running nodes that do not hold a cube's shard.
fn strangers(fleet: &Fleet, cube: &str) -> Vec<Arc<Node>> {
    fleet.up().into_iter().filter(|n| !holds(n, cube)).collect()
}

/// Hazard: a consolidation's weight changed through a node that does not
/// hold the cube, and the total read at once through every node (the
/// holder works it out on its own model, which must have the change).
#[test]
fn a_weight_changed_through_a_node_without_the_cube_then_the_total_read_everywhere() {
    let fleet = single_copies(1, 6);
    let away = strangers(&fleet, "K0");
    for (r, v) in [("R0", 1), ("R1", 2), ("R2", 4)] {
        soon(&away[0], "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update(r, "Sales", json!(v)));
    }
    all_answer(&fleet, &q("K0", "Total", "Sales"), &[num(7.0)]);
    for (round, w) in [3.0, -1.0, 0.5, 10.0].into_iter().enumerate() {
        let via = &away[round % away.len()];
        soon_delete(via, &edge_path("Total", "R1"));
        soon(via, "POST", EDGES, edge("Total", "R1", w));
        let got = read_soon(via, &q("K0", "Total", "Sales"));
        assert!(same(&got[0], &num(5.0 + 2.0 * w)), "the total through the node that changed the weight: {got:?}");
        all_answer(&fleet, &q("K0", "Total", "Sales"), &[num(5.0 + 2.0 * w)]);
    }
}

/// Hazard: rules replaced through a node without the cube and read at once
/// through it (the read is pushed to the holder, which must have the new
/// rules before it answers).
#[test]
fn rules_replaced_through_a_node_without_the_cube_read_at_once_through_it() {
    let fleet = single_copies(1, 6);
    let away = strangers(&fleet, "K0");
    soon(&away[0], "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R0", "Sales", json!(5)));
    for k in 1..=8 {
        let via = &away[k % away.len()];
        soon(via, "PATCH", "/Cubes('K0')", json!({ "Rules": format!("['Units'] = N: ['Sales'] * {k};\n") }));
        let got = read_soon(via, &q("K0", "R0", "Units"));
        assert!(same(&got[0], &num(5.0 * k as f64)), "rules {k} through the node that set them: {got:?}");
        let got = read_soon(via, &q("K0", "Total", "Units"));
        assert!(same(&got[0], &num(5.0 * k as f64)), "the total under rules {k}: {got:?}");
    }
    all_answer(&fleet, &q("K0", "R0", "Units"), &[num(40.0)]);
}

/// Hazard: a rule with nested branches over the hierarchy (`ELISANC`)
/// over a cube held by one node, while leaves move between the totals the
/// rule asks about through the other nodes: every node answers the rule as
/// the hierarchy now stands (no value kept from the hierarchy before).
#[test]
fn a_rule_branching_on_ancestors_follows_leaves_moved_between_totals() {
    let fleet = single_copies(1, 6);
    let a = fleet.n(0);
    for t in ["East", "West"] {
        soon(&a, "POST", ELEMENTS, json!({ "Name": t, "Type": "Consolidated" }));
    }
    soon(&a, "POST", EDGES, edge("East", "R0", 1.0));
    soon(&a, "POST", EDGES, edge("West", "R1", 1.0));
    soon(
        &a,
        "PATCH",
        "/Cubes('K0')",
        json!({ "Rules": "['Units'] = N: IF(ELISANC('Region', 'East', !Region) = 1, ['Sales'] * 2,\n  IF(ELISANC('Region', 'West', !Region) = 1, IF(['Sales'] > 5, ['Sales'] * 3, -1), 0));\n" }),
    );
    soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R0", "Sales", json!(4)));
    soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R1", "Sales", json!(10)));
    drop(a);
    all_answer(&fleet, &q("K0", "R0", "Units"), &[num(8.0)]);
    all_answer(&fleet, &q("K0", "R1", "Units"), &[num(30.0)]);
    let mut r0_in = "East";
    for round in 0..4 {
        let n = fleet.n(round % 3);
        let to = if r0_in == "East" { "West" } else { "East" };
        soon_delete(&n, &edge_path(r0_in, "R0"));
        soon(&n, "POST", EDGES, edge(to, "R0", 1.0));
        r0_in = to;
        let want = if r0_in == "East" { 8.0 } else { -1.0 };
        let got = read_soon(&n, &q("K0", "R0", "Units"));
        assert!(same(&got[0], &num(want)), "R0 under {r0_in} through the node that moved it: {got:?}");
        all_answer(&fleet, &q("K0", "R0", "Units"), &[num(want)]);
    }
}

/// Hazard: a rule over a cube held by one node that reads a text
/// attribute and, by it, a cube held by another node (`DB`): the attribute
/// changed through the third node moves the value on every node at once.
#[test]
fn a_rule_choosing_by_an_attribute_between_cubes_of_two_nodes() {
    let fleet = single_copies(2, 6);
    assert_ne!(fleet.shard("K0"), fleet.shard("K1"));
    let a = fleet.n(0);
    soon(&a, "POST", ATTRIBUTES, json!({ "Name": "Zone", "Type": "String" }));
    soon(
        &a,
        "PATCH",
        "/Cubes('K1')",
        json!({ "Rules": "['Units'] = N: IF(ATTRS('Region', !Region, 'Zone') @= 'cold', DB('K0', !Region, 'Sales'),\n IF(ATTRS('Region', !Region, 'Zone') @= 'warm', ['Sales'] + 0.5, IF(LONG(ATTRS('Region', !Region, 'Zone')) = 0, 1, -5)));\n" }),
    );
    soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R2", "Sales", json!(70)));
    soon(&a, "POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("R2", "Sales", json!(3)));
    drop(a);
    let zone = |n: &Node, z: &str| {
        soon(n, "POST", ATTRIBUTE_CUBE, attribute("R2", "Zone", json!(z)));
    };
    for (round, (z, want)) in
        [("cold", 70.0), ("warm", 3.5), ("", 1.0), ("cold", 70.0), ("warm", 3.5)].into_iter().enumerate()
    {
        let n = fleet.n(round % 3);
        zone(&n, z);
        let got = read_soon(&n, &q("K1", "R2", "Units"));
        assert!(same(&got[0], &num(want)), "zone {z:?} through the node that set it: {got:?}");
        all_answer(&fleet, &q("K1", "R2", "Units"), &[num(want)]);
    }
}

/// Hazard: a subset changed through one node and a query naming it sent
/// at once through that node to the node holding the cube (the query is
/// pushed there and must see the subset as changed).
#[test]
fn a_subset_changed_then_named_at_once_in_a_query_pushed_to_another_node() {
    let fleet = single_copies(1, 6);
    let away = strangers(&fleet, "K0");
    for r in 0..6 {
        soon(
            &away[0],
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update(&format!("R{r}"), "Sales", json!(1 << r)),
        );
    }
    soon(&away[0], "POST", SUBSETS, json!({ "Name": "Few", "Expression": "{[Region].[Region].[R0]}" }));
    let sq = concat!(
        "SELECT {",
        name_prefix!(),
        "SUBSETTOSET([Region].[Region], 'Few')} ON 0 FROM [K0] WHERE ([Measure].[Measure].[Sales])"
    );
    for (round, (expr, want)) in [
        ("{[Region].[Region].[R1], [Region].[Region].[R5]}", vec![2.0, 32.0]),
        ("{[Region].[Region].[R3]}", vec![8.0]),
        ("{[Region].[Region].[R2], [Region].[Region].[R4], [Region].[Region].[R0]}", vec![4.0, 16.0, 1.0]),
    ]
    .into_iter()
    .enumerate()
    {
        let via = &away[round % away.len()];
        soon(via, "PATCH", &format!("{SUBSETS}('Few')"), json!({ "Expression": expr }));
        let got = read_soon(via, sq);
        let want: Vec<Value> = want.into_iter().map(num).collect();
        assert!(
            got.len() == want.len() && got.iter().zip(&want).all(|(a, b)| same(a, b)),
            "{expr} through the node that set it: {got:?}"
        );
        all_answer(&fleet, sq, &want);
    }
}

/// Hazard: an alias set through a node and a write by the alias sent at
/// once through that node to the node holding the cube: the write lands on
/// the element that has the alias now, and is read so on every node.
#[test]
fn a_write_by_an_alias_just_set_goes_to_the_holder_of_the_cube() {
    let fleet = single_copies(1, 6);
    let away = strangers(&fleet, "K0");
    soon(&away[0], "POST", ATTRIBUTES, json!({ "Name": "Label", "Type": "Alias" }));
    for round in 0..6 {
        let via = &away[round % away.len()];
        let el = format!("R{round}");
        if round > 0 {
            soon(via, "POST", ATTRIBUTE_CUBE, attribute(&format!("R{}", round - 1), "Label", json!("")));
        }
        soon(via, "POST", ATTRIBUTE_CUBE, attribute(&el, "Label", json!("Front")));
        let (s, b) = via.write("K0", "Front", "Sales", (round + 1) as f64);
        assert!((200..300).contains(&s), "the write by the alias: {s} {b}");
        all_answer(&fleet, &q("K0", &el, "Sales"), &[num((round + 1) as f64)]);
    }
    for r in 0..6 {
        all_answer(&fleet, &q("K0", &format!("R{r}"), "Sales"), &[num((r + 1) as f64)]);
    }
}

/// Hazard: an element with a value deleted and added again as a
/// consolidation over two leaves, through a node without the cube: every
/// node answers the consolidation's sum, never the old stored value.
#[test]
fn a_leaf_with_a_value_made_a_consolidation_through_a_node_without_the_cube() {
    let fleet = single_copies(1, 6);
    let away = strangers(&fleet, "K0");
    soon(&away[0], "POST", ELEMENTS, elem("Mix"));
    soon(&away[0], "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("Mix", "Sales", json!(999)));
    soon(&away[0], "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R0", "Sales", json!(1)));
    soon(&away[0], "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R1", "Sales", json!(2)));
    all_answer(&fleet, &q("K0", "Mix", "Sales"), &[num(999.0)]);
    let via = &away[away.len() - 1];
    soon_delete(via, &format!("{ELEMENTS}('Mix')"));
    soon(via, "POST", ELEMENTS, json!({ "Name": "Mix", "Type": "Consolidated" }));
    soon(via, "POST", EDGES, edge("Mix", "R0", 1.0));
    soon(via, "POST", EDGES, edge("Mix", "R1", 1.0));
    let got = read_soon(via, &q("K0", "Mix", "Sales"));
    assert!(same(&got[0], &num(3.0)), "the consolidation through the node that made it: {got:?}");
    all_answer(&fleet, &q("K0", "Mix", "Sales"), &[num(3.0)]);
    fleet.agree(&["K0"]);
}

/// Hazard: a text measure added and written through a node without the
/// cube (the write is resolved on that node and applied by the holder):
/// the text is there on every node; deleted, it is gone; added again as a
/// number, it is empty.
#[test]
fn a_text_measure_added_written_deleted_and_added_again_as_a_number() {
    let fleet = single_copies(1, 6);
    let away = strangers(&fleet, "K0");
    let via = &away[0];
    soon(via, "POST", M_ELEMENTS, json!({ "Name": "Memo", "Type": "String" }));
    soon(
        via,
        "POST",
        concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
        update("R3", "Memo", json!("ship by noon")),
    );
    all_answer(&fleet, &q("K0", "R3", "Memo"), &[json!("ship by noon")]);
    soon_delete(via, &format!("{M_ELEMENTS}('Memo')"));
    soon(via, "POST", M_ELEMENTS, elem("Memo"));
    all_answer(&fleet, &q("K0", "R3", "Memo"), &[Value::Null]);
    soon(via, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R3", "Memo", json!(12)));
    all_answer(&fleet, &q("K0", "R3", "Memo"), &[num(12.0)]);
    fleet.agree(&["K0"]);
}

/// Hazard: an element deleted through one node while it is read through
/// the others (the holder of the cube and the rest): once the delete is
/// answered, no node answers a query naming it with a value, and its
/// total drops on every node.
#[test]
fn an_element_deleted_while_read_through_every_node() {
    let fleet = single_copies(1, 6);
    let a = fleet.n(0);
    soon(&a, "POST", ELEMENTS, elem("Gone"));
    soon(&a, "POST", EDGES, edge("Total", "Gone", 1.0));
    soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("Gone", "Sales", json!(50)));
    soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R0", "Sales", json!(1)));
    all_answer(&fleet, &q("K0", "Total", "Sales"), &[num(51.0)]);
    let stop = AtomicBool::new(false);
    let deleted = AtomicBool::new(false);
    let nodes = fleet.up();
    let wrong: Vec<String> = std::thread::scope(|sc| {
        let hs: Vec<_> = nodes
            .iter()
            .map(|n| {
                let (stop, deleted) = (&stop, &deleted);
                sc.spawn(move || {
                    let mut wrong = Vec::new();
                    while !stop.load(Ordering::Relaxed) {
                        let after = deleted.load(Ordering::SeqCst);
                        if let Some(v) = n.try_mdx(&q("K0", "Gone", "Sales")) {
                            if after && !v[0].is_null() && v[0] != json!(0) {
                                wrong.push(format!("{} read Gone = {:?} after its delete", IDS[n.me], v));
                            }
                        }
                        if let Some(v) = n.try_mdx(&q("K0", "Total", "Sales")) {
                            if after && !same(&v[0], &num(1.0)) {
                                wrong.push(format!("{} read Total = {:?} after the delete", IDS[n.me], v));
                            }
                        }
                    }
                    wrong
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(200));
        soon_delete(&fleet.n(2), &format!("{ELEMENTS}('Gone')"));
        // (Every node has the delete: from here on none may answer the old.)
        fleet.cube_there("K0", true);
        for n in fleet.up() {
            wait_until("the delete on every node", || !n.has_element("Region", "Gone"));
        }
        deleted.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    assert!(wrong.is_empty(), "{:?}", &wrong[..wrong.len().min(5)]);
}

/// Hazard: a numeric attribute deleted and made again under the same name
/// while a rule over a cube on another node reads it: the rule reads the
/// new (empty) attribute on every node, then its new values.
#[test]
fn an_attribute_a_rule_reads_deleted_and_made_again() {
    let fleet = single_copies(1, 6);
    let a = fleet.n(0);
    soon(&a, "POST", ATTRIBUTES, json!({ "Name": "Rate", "Type": "Numeric" }));
    soon(
        &a,
        "PATCH",
        "/Cubes('K0')",
        json!({ "Rules": "['Units'] = N: ['Sales'] * ATTRN('Region', !Region, 'Rate');\n" }),
    );
    soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R1", "Sales", json!(10)));
    soon(&a, "POST", ATTRIBUTE_CUBE, attribute("R1", "Rate", json!(3)));
    drop(a);
    all_answer(&fleet, &q("K0", "R1", "Units"), &[num(30.0)]);
    let b = fleet.n(1);
    soon_delete(&b, &format!("{ATTRIBUTES}('Rate')"));
    soon(&b, "POST", ATTRIBUTES, json!({ "Name": "Rate", "Type": "Numeric" }));
    all_answer(&fleet, &q("K0", "R1", "Units"), &[Value::Null]);
    let c = fleet.n(2);
    soon(&c, "POST", ATTRIBUTE_CUBE, attribute("R1", "Rate", json!(7)));
    all_answer(&fleet, &q("K0", "R1", "Units"), &[num(70.0)]);
}

/// Hazard: a rule over one node's cube reading (DB) a cube that is moved
/// to another node's shard and back: the rule's values on every node follow
/// the moved cube's cells, and writes after each move.
#[test]
fn a_rule_over_a_cube_moved_between_nodes() {
    let fleet = single_copies(2, 6);
    let a = fleet.n(0);
    soon(&a, "PATCH", "/Cubes('K1')", json!({ "Rules": "['Units'] = N: DB('K0', !Region, 'Sales') * 10;\n" }));
    soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R4", "Sales", json!(2)));
    drop(a);
    all_answer(&fleet, &q("K1", "R4", "Units"), &[num(20.0)]);
    let home = fleet.shard("K0");
    for round in 0..3u32 {
        let n = fleet.n(round as usize % 3);
        let to = (home + round + 1) % 3;
        soon(&n, "POST", "/Cubes('K0')/saltydb.MoveToShard", json!({ "Shard": to }));
        all_answer(&fleet, &q("K1", "R4", "Units"), &[num(20.0 + 10.0 * round as f64 * 10.0)]);
        soon(
            &n,
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update("R4", "Sales", json!(2 + 10 * (round + 1))),
        );
        all_answer(&fleet, &q("K1", "R4", "Units"), &[num(10.0 * (2.0 + 10.0 * (round + 1) as f64))]);
    }
    fleet.agree(&["K0", "K1"]);
}

/// Hazard: a hierarchy added through one node and queried at once through
/// it on a cube held by another node (the pushed query names a hierarchy
/// the holder must have by then).
#[test]
fn a_hierarchy_added_and_queried_at_once_on_a_cube_of_another_node() {
    let fleet = single_copies(1, 6);
    let away = strangers(&fleet, "K0");
    for r in 0..4 {
        soon(
            &away[0],
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update(&format!("R{r}"), "Sales", json!(r + 1)),
        );
    }
    for (i, via) in away.iter().enumerate() {
        let h = format!("Cut{i}");
        soon(
            via,
            "POST",
            "/Dimensions('Region')/Hierarchies",
            json!({ "Name": h, "Elements": [{ "Name": "R1" }, { "Name": "R3" }, { "Name": "Pair", "Type": "Consolidated" }],
                "Edges": [{ "ParentName": "Pair", "ComponentName": "R1" }, { "ParentName": "Pair", "ComponentName": "R3" }] }),
        );
        let hq = format!("SELECT {{[Region].[{h}].[Pair]}} ON 0 FROM [K0] WHERE ([Measure].[Measure].[Sales])");
        let got = read_soon(via, &hq);
        assert!(same(&got[0], &num(6.0)), "{h} through the node that made it: {got:?}");
        all_answer(&fleet, &hq, &[num(6.0)]);
    }
}

// --- order of the logs over restarts ---------------------------------------

/// A mix of model changes and cell writes through every node: elements
/// added, deleted and added again with cells in three shards, a cube
/// deleted and made again, rules, an attribute and a subset.
fn mixed_history(fleet: &Fleet) {
    let n: Vec<Arc<Node>> = fleet.up();
    let at = |i: usize| &n[i % n.len()];
    soon(at(0), "POST", ATTRIBUTES, json!({ "Name": "Code", "Type": "String" }));
    for i in 0..6 {
        let e = format!("H{i}");
        soon(at(i), "POST", ELEMENTS, elem(&e));
        soon(at(i), "POST", EDGES, edge("Total", &e, 1.0));
        for k in ["K0", "K1", "K2"] {
            soon(at(i + 1), "POST", &format!("/Cubes('{k}')/{SCHEMA_ALIAS}.Update"), update(&e, "Sales", json!(i + 1)));
        }
        soon(at(i + 2), "POST", ATTRIBUTE_CUBE, attribute(&e, "Code", json!(format!("h{i}"))));
    }
    for i in [1, 3] {
        let e = format!("H{i}");
        soon_delete(at(i), &format!("{ELEMENTS}('{e}')"));
        soon(at(i + 1), "POST", ELEMENTS, elem(&e));
        soon(
            at(i + 2),
            "POST",
            concat!("/Cubes('K1')/", schema_alias!(), ".Update"),
            update(&e, "Units", json!(100 + i)),
        );
    }
    soon(
        at(0),
        "PATCH",
        "/Cubes('K2')",
        json!({ "Rules": "['Units'] = N: ['Sales'] + DB('K0', !Region, 'Sales');\n" }),
    );
    soon(at(1), "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R0", "Sales", json!(9)));
    soon_delete(at(2), "/Cubes('K1')");
    soon(at(0), "POST", "/Cubes", cube("K1"));
    soon(at(1), "POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("H0", "Sales", json!(77)));
    soon(
        at(2),
        "POST",
        SUBSETS,
        json!({ "Name": "Hs", "Expression": "{[Region].[Region].[H0], [Region].[Region].[H5]}" }),
    );
}

/// Hazard: replays after restarts in a different order than the entries
/// were made in (the catalog's and the shards' logs replayed apart): the
/// whole cluster stopped and started in reverse order prints the same
/// model and cells as before, and again after a restart in another order.
#[test]
fn a_mixed_history_is_the_same_after_restarts_in_every_order() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 12);
    mixed_history(&fleet);
    let before = fleet.agree(&["K0", "K1", "K2"]);
    let cells: Vec<_> = ["K0", "K1", "K2"].iter().map(|k| cells_print(&fleet.n(0), k)).collect();
    for order in [[2, 1, 0], [1, 0, 2], [0, 2, 1]] {
        fleet.stop_all();
        for i in order {
            fleet.start(i);
        }
        fleet.settle();
        let after = fleet.agree(&["K0", "K1", "K2"]);
        assert!(after == before, "the model after a restart {order:?}: {}", first_difference(&before, &after));
        let now: Vec<_> = ["K0", "K1", "K2"].iter().map(|k| cells_print(&fleet.n(order[0]), k)).collect();
        assert_eq!(now, cells, "the cells after a restart {order:?}");
    }
}

/// Hazard: one node restarted again and again while the mixed history is
/// made through the others: it ends with their model and cells.
#[test]
fn a_node_restarted_again_and_again_while_the_model_changes() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 12);
    std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            for _ in 0..3 {
                std::thread::sleep(Duration::from_millis(300));
                fleet.stop(2);
                std::thread::sleep(Duration::from_millis(200));
                fleet.start(2);
            }
        });
        // (Through the two nodes that stay.)
        let n = [fleet.n(0), fleet.n(1)];
        for i in 0..16 {
            let e = format!("Q{i}");
            soon(&n[i % 2], "POST", ELEMENTS, elem(&e));
            soon(
                &n[(i + 1) % 2],
                "POST",
                concat!("/Cubes('K2')/", schema_alias!(), ".Update"),
                update(&e, "Sales", json!(i + 1)),
            );
            if i % 4 == 3 {
                soon_delete(&n[i % 2], &format!("{ELEMENTS}('Q{}')", i - 2));
            }
        }
        h.join().unwrap();
    });
    fleet.settle();
    fleet.agree(&["K0", "K1", "K2"]);
    fleet.all_own("K2", "Q15", "Sales", 16.0);
}

// ===========================================================================
// Part B: model changes under faults
// ===========================================================================

/// What each of a series of (element, cell) changes was told: element
/// `{prefix}{i}` added to Region, then its cell written in `cube` (Sales,
/// i + 1) through the same node.
#[derive(Default, Debug)]
struct Made {
    /// (index, element answered made, cell answered made, element answer).
    told: Vec<(usize, Told, Told, String)>,
}

impl Made {
    /// One element and its cell through a node.
    fn one(&mut self, n: &Node, prefix: &str, cube: &str, i: usize) {
        let e = format!("{prefix}{i}");
        let (s, b) = n.call("POST", ELEMENTS, Some(elem(&e)));
        let te = told(s, &b);
        let tc = if te == Told::Made {
            let (s, b) = n.write(cube, &e, "Sales", (i + 1) as f64);
            told(s, &b)
        } else {
            Told::NotSent
        };
        self.told.push((i, te, tc, format!("{s} {b}")));
    }

    /// Every running node has each element answered made and its cell
    /// answered made, none answered "not sent", and the nodes agree on the
    /// rest; no answer was an odd one.
    #[track_caller]
    fn check(&self, fleet: &Fleet, prefix: &str, cube: &str) {
        let odd: Vec<&(usize, Told, Told, String)> =
            self.told.iter().filter(|t| t.1 == Told::Odd || t.2 == Told::Odd).collect();
        assert!(odd.is_empty(), "answers that are neither 2xx nor 503: {:?}", &odd[..odd.len().min(5)]);
        fleet.settle();
        fleet.no_prepared();
        fleet.agree(&[cube]);
        let n = fleet.up()[0].clone();
        for (i, te, tc, b) in &self.told {
            let e = format!("{prefix}{i}");
            let there = n.has_element("Region", &e);
            match te {
                Told::Made => assert!(there, "{e} was answered made and is not there"),
                Told::NotSent => assert!(!there, "{e} was answered \"not sent\" and is there: {b}"),
                _ => {}
            }
            if *tc == Told::Made {
                let v = n.cell(cube, &e, "Sales");
                assert!(
                    v.as_ref().is_some_and(|v| same(v, &json!(i + 1))),
                    "{e}'s cell was answered made and reads {v:?}"
                );
            }
        }
    }
}

/// Elements and their cells through `via` (each node in turn) while
/// `during` runs and `tail` ms after: what each was told.
fn elements_while(fleet: &Fleet, via: &[usize], prefix: &str, cube: &str, tail: u64, during: impl FnOnce()) -> Made {
    let stop = AtomicBool::new(false);
    let nodes: Vec<Arc<Node>> = via.iter().map(|i| fleet.n(*i)).collect();
    std::thread::scope(|sc| {
        let hs: Vec<_> = nodes
            .iter()
            .enumerate()
            .map(|(w, n)| {
                let (stop, count) = (&stop, nodes.len());
                sc.spawn(move || {
                    let mut made = Made::default();
                    let mut i = w;
                    while !stop.load(Ordering::Relaxed) && i < 400 {
                        made.one(n, prefix, cube, i);
                        i += count;
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    made
                })
            })
            .collect();
        during();
        std::thread::sleep(Duration::from_millis(tail));
        stop.store(true, Ordering::Relaxed);
        let mut all = Made::default();
        for h in hs {
            all.told.extend(h.join().unwrap().told);
        }
        all
    })
}

// --- nodes killed in the middle of model changes ---------------------------

/// Hazard: the catalog's leader killed while elements are added and their
/// cells written (in a cube of a shard it may or may not lead) through
/// the other nodes: every element answered made is on every node with
/// its cell, none answered "not sent" is; the same once it is back.
#[test]
fn the_catalog_leader_killed_while_elements_are_added_and_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 10);
    let cat = fleet.leader(None);
    let made = elements_while(&fleet, &fleet.others(cat), "X", "K1", 1500, || {
        std::thread::sleep(Duration::from_millis(300));
        fleet.crash(cat);
    });
    assert!(made.told.iter().filter(|t| t.2 == Told::Made).count() > 5, "few made: {made:?}");
    made.check(&fleet, "X", "K1");
    fleet.start(cat);
    made.check(&fleet, "X", "K1");
}

/// Hazard: the leader of the shard the new elements are written in killed
/// while they are added and written: the same as above.
#[test]
fn the_shard_leader_killed_while_elements_are_added_and_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 10);
    // (The shard's leader, whether or not it leads the catalog too.)
    let (_, victim) = fleet.leaders_of("K1");
    let made = elements_while(&fleet, &fleet.others(victim), "X", "K1", 1500, || {
        std::thread::sleep(Duration::from_millis(300));
        fleet.crash(victim);
    });
    assert!(made.told.iter().filter(|t| t.2 == Told::Made).count() > 5, "few made: {made:?}");
    made.check(&fleet, "X", "K1");
    fleet.start(victim);
    made.check(&fleet, "X", "K1");
}

/// Runs of `Insert` (`INSERT_AND_WRITE`) through `via` while `during`
/// runs and `tail` ms after.
fn inserts_while(fleet: &Fleet, via: &[usize], tail: u64, during: impl FnOnce()) -> Vec<(usize, Told, Value)> {
    let stop = AtomicBool::new(false);
    let nodes: Vec<Arc<Node>> = via.iter().map(|i| fleet.n(*i)).collect();
    std::thread::scope(|sc| {
        let hs: Vec<_> = nodes
            .iter()
            .map(|n| {
                let stop = &stop;
                sc.spawn(move || {
                    let mut out = Vec::new();
                    let mut i = 1;
                    while !stop.load(Ordering::Relaxed) && i < 500 {
                        let id = n.me * 1000 + i;
                        let (t, b) = n.run_with("Insert", &[("pI", json!(id))]);
                        out.push((id, t, b));
                        i += 1;
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    out
                })
            })
            .collect();
        during();
        std::thread::sleep(Duration::from_millis(tail));
        stop.store(true, Ordering::Relaxed);
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    })
}

/// A cluster ready for `Insert` runs: attributes Code and Num, the process.
fn insert_fleet(fleet: &Fleet) {
    fleet.model(3, 3, 10);
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Code", "Type": "String" }));
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Num", "Type": "Numeric" }));
    fleet.process("Insert", &[("pI", json!(0))], INSERT_AND_WRITE);
    fleet.settle();
}

/// Hazard: the catalog's leader (the commit point of runs that change the
/// model and write three shards) killed under such runs on the other
/// nodes: of every run all or nothing is on every node, all of one that
/// said it completed; the same once the leader is back.
#[test]
fn the_catalog_leader_killed_under_runs_that_change_the_model_and_write_three_shards() {
    let fleet = Fleet::new(3, 3);
    insert_fleet(&fleet);
    let cat = fleet.leader(None);
    let told = inserts_while(&fleet, &fleet.others(cat), 4000, || {
        std::thread::sleep(Duration::from_millis(800));
        fleet.crash(cat);
    });
    assert!(told.iter().filter(|t| t.1 == Told::Made).count() > 3, "few runs completed: {told:?}");
    insert_and_write_whole(&fleet, &told);
    fleet.start(cat);
    insert_and_write_whole(&fleet, &told);
    fleet.agree(&["K0", "K1", "K2"]);
}

/// Hazard: the leader of one of the three shards killed under the runs:
/// as above.
#[test]
fn a_shard_leader_killed_under_runs_that_change_the_model_and_write_three_shards() {
    let fleet = Fleet::new(3, 3);
    insert_fleet(&fleet);
    let cat = fleet.leader(None);
    let victim = (0..3).map(|s| fleet.leader(Some(s))).find(|l| *l != cat).unwrap_or(cat);
    let told = inserts_while(&fleet, &fleet.others(victim), 1500, || {
        std::thread::sleep(Duration::from_millis(300));
        fleet.crash(victim);
    });
    assert!(told.iter().filter(|t| t.1 == Told::Made).count() > 3, "few runs completed: {told:?}");
    insert_and_write_whole(&fleet, &told);
    fleet.start(victim);
    insert_and_write_whole(&fleet, &told);
    fleet.agree(&["K0", "K1", "K2"]);
}

/// Hazard: the node running the runs (coordinating their two-phase
/// commits) killed in the middle of one: the shards' leaders finish or
/// drop what it prepared as the catalog decided; no run is in part on any
/// node, the killed one included once it is back.
#[test]
fn the_node_running_model_changing_runs_killed_in_the_middle() {
    let fleet = Fleet::new(3, 3);
    insert_fleet(&fleet);
    let victim = 2;
    let node = fleet.n(victim);
    let stop = AtomicBool::new(false);
    let made = AtomicUsize::new(0);
    let mut told = Vec::new();
    std::thread::scope(|sc| {
        let (node, stop, made) = (&node, &stop, &made);
        let h = sc.spawn(move || {
            let mut out = Vec::new();
            for i in 1..400 {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let id = 2000 + i;
                let (t, b) = node.run_with("Insert", &[("pI", json!(id))]);
                if t == Told::Made {
                    made.fetch_add(1, Ordering::Relaxed);
                }
                out.push((id, t, b));
            }
            out
        });
        // Cut off once five runs are answered, or after a while if they
        // never are (the count is checked below). (A fixed 500 ms let two
        // or fewer through on a loaded machine; the run in flight when the
        // node is cut off then waits out the consensus and the route, 15
        // to 30 s, before it is refused.)
        let deadline = Instant::now() + Duration::from_secs(20);
        while made.load(Ordering::Relaxed) < 5 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        fleet.isolate(victim);
        stop.store(true, Ordering::Relaxed);
        told = h.join().unwrap();
        if let Some(last) = told.last_mut() {
            last.1 = Told::Unknown;
        }
        fleet.image(victim);
        fleet.rejoin(victim);
    });
    drop(node);
    let told: Vec<(usize, Told, Value)> =
        told.into_iter().map(|(i, t, b)| (i, if t == Told::Made { t } else { Told::Unknown }, b)).collect();
    assert!(told.iter().filter(|t| t.1 == Told::Made).count() > 2, "few runs completed");
    insert_and_write_whole(&fleet, &told);
    fleet.start(victim);
    insert_and_write_whole(&fleet, &told);
    fleet.agree(&["K0", "K1", "K2"]);
}

/// Hazard: atomic batches that add an element and write it in two shards,
/// through the followers, while the leader of one shard is cut off and let
/// back: of every batch the element and both cells are there, or none.
#[test]
fn element_and_cell_batches_while_a_shards_leader_is_cut_off() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 10);
    let shard = fleet.shard("K1");
    let victim = fleet.leader(Some(shard));
    let nodes: Vec<Arc<Node>> = fleet.others(victim).iter().map(|i| fleet.n(*i)).collect();
    let stop = AtomicBool::new(false);
    let told: Vec<(String, bool)> = std::thread::scope(|sc| {
        let hs: Vec<_> = nodes
            .iter()
            .map(|n| {
                let stop = &stop;
                sc.spawn(move || {
                    let mut out = Vec::new();
                    let mut i = 0;
                    while !stop.load(Ordering::Relaxed) && i < 300 {
                        let e = format!("B{}x{i}", n.me);
                        let part = |no: &str, url: &str, body: Value| {
                            json!({ "id": no, "atomicityGroup": "g", "method": "POST", "url": url,
                                "headers": { "Content-Type": "application/json" }, "body": body })
                        };
                        let requests = json!([
                            part("1", "Dimensions('Region')/Hierarchies('Region')/Elements", elem(&e)),
                            part(
                                "2",
                                concat!("Cubes('K0')/", schema_alias!(), ".Update"),
                                update(&e, "Sales", json!(1))
                            ),
                            part(
                                "3",
                                concat!("Cubes('K1')/", schema_alias!(), ".Update"),
                                update(&e, "Sales", json!(2))
                            ),
                        ]);
                        let (s, b) = n.call("POST", "/$batch", Some(json!({ "requests": requests })));
                        let ok = s == 200
                            && b["responses"].as_array().is_some_and(|r| {
                                r.len() == 3 && r.iter().all(|r| r["status"].as_u64().is_some_and(|s| s < 300))
                            });
                        out.push((e, ok));
                        i += 1;
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    out
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(300));
        fleet.isolate(victim);
        wait_until("a leader among the others", || fleet.others(victim).iter().any(|o| fleet.n(*o).leads(Some(shard))));
        std::thread::sleep(Duration::from_millis(300));
        fleet.rejoin(victim);
        std::thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    drop(nodes);
    assert!(told.iter().filter(|t| t.1).count() > 5, "few batches made");
    fleet.no_prepared();
    fleet.settle();
    fleet.agree(&["K0", "K1"]);
    let n = fleet.n(victim);
    for (e, ok) in &told {
        let there = n.has_element("Region", e);
        let cells = (n.own_at("K0", &[e, "Sales"]), n.own_at("K1", &[e, "Sales"]));
        let whole = if there {
            cells == (Some(CellValue::Number(1.0)), Some(CellValue::Number(2.0)))
        } else {
            cells == (None, None)
        };
        assert!(whole && (!ok || there), "{e} (answered made: {ok}): there {there}, cells {cells:?}");
    }
}

// --- links cut or stalled between the catalog's leader and a shard's -------

/// Elements made through the catalog's leader and written at once through
/// the leader of K1's shard (a cube of a shard it leads), while the link
/// between the two is changed by `fault` (and mended after): the ledger
/// of both.
fn across_a_faulty_link(fault: impl FnOnce(&Fleet, usize, usize)) {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 10);
    let (cat, mut lead) = fleet.leaders_of("K1");
    if cat == lead {
        // The shard's leader moved off the catalog's: its links cut for a
        // moment so another node is elected for the shard.
        let shard = fleet.shard("K1");
        fleet.isolate(lead);
        wait_until("another leader of the shard", || fleet.others(lead).iter().any(|o| fleet.n(*o).leads(Some(shard))));
        fleet.rejoin(lead);
        fleet.settle();
        lead = fleet.leader(Some(shard));
    }
    let made = std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            let (a, b) = (fleet.n(cat), fleet.n(lead));
            let mut made = Made::default();
            for i in 0..60 {
                let e = format!("L{i}");
                let (s, body) = a.call("POST", ELEMENTS, Some(elem(&e)));
                let te = told(s, &body);
                let (tc, cell) = if te == Told::Made {
                    // (Through the shard's leader, which may not have the
                    // element yet: it is to wait for its catalog, or refuse.)
                    let (s, body) = b.write("K1", &e, "Sales", (i + 1) as f64);
                    (told(s, &body), format!("{s} {body}"))
                } else {
                    (Told::NotSent, String::new())
                };
                made.told.push((i, te, tc, format!("cell: {cell}; element: {s} {body}")));
                std::thread::sleep(Duration::from_millis(15));
            }
            made
        });
        std::thread::sleep(Duration::from_millis(200));
        fault(&fleet, cat, lead);
        let made = h.join().unwrap();
        fleet.mend_all();
        made
    });
    // (A write the shard's leader refused for an element its catalog did
    // not have yet is an answer, not a loss: a 404 is counted as not made.)
    let made = Made {
        told: made
            .told
            .into_iter()
            .map(|(i, te, tc, b)| {
                (i, te, if tc == Told::Odd && b.starts_with("cell: 404") { Told::NotSent } else { tc }, b)
            })
            .collect(),
    };
    made.check(&fleet, "L", "K1");
}

/// Hazard: the requests of the catalog's leader no longer reach the shard
/// leader (one way) while elements are made and written across them.
#[test]
fn elements_made_while_the_catalog_leader_cannot_reach_a_shard_leader() {
    across_a_faulty_link(|fleet, cat, lead| {
        fleet.cut_one_way(cat, lead);
        std::thread::sleep(Duration::from_millis(1200));
    });
}

/// Hazard: the requests of the shard leader no longer reach the catalog's
/// leader (one way).
#[test]
fn elements_made_while_a_shard_leader_cannot_reach_the_catalog_leader() {
    across_a_faulty_link(|fleet, cat, lead| {
        fleet.cut_one_way(lead, cat);
        std::thread::sleep(Duration::from_millis(1200));
    });
}

/// Hazard: the link between the two stalled (held open, nothing passing)
/// for a while, then let go.
#[test]
fn elements_made_while_the_link_between_catalog_and_shard_leaders_stalls() {
    across_a_faulty_link(|fleet, cat, lead| {
        fleet.stall(cat, lead, true);
        std::thread::sleep(Duration::from_millis(1000));
        fleet.stall(cat, lead, false);
    });
}

/// Hazard: the link between the two flapping (cut and mended every few
/// tens of ms).
#[test]
fn elements_made_while_the_link_between_catalog_and_shard_leaders_flaps() {
    across_a_faulty_link(|fleet, cat, lead| {
        for i in 0..30 {
            if i % 2 == 0 {
                fleet.cut(cat, lead);
            } else {
                fleet.mend(cat, lead);
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    });
}

/// Hazard: rules replaced through the catalog's leader while its link to
/// the shard leader of the ruled cube is stalled: once it is let go, every
/// node answers the last rules (no node keeps answering by older ones).
#[test]
fn rules_replaced_while_the_link_to_the_shard_leader_stalls() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 10);
    let (cat, lead) = fleet.leaders_of("K1");
    soon(&fleet.n(cat), "POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("R2", "Sales", json!(5)));
    if cat != lead {
        fleet.stall(cat, lead, true);
    }
    let a = fleet.n(cat);
    for k in 1..=6 {
        let (s, b) =
            a.call("PATCH", "/Cubes('K1')", Some(json!({ "Rules": format!("['Units'] = N: ['Sales'] * {k};\n") })));
        assert!(s == 204 || s == 200 || s == 503, "rules {k}: {s} {b}");
        std::thread::sleep(Duration::from_millis(100));
    }
    fleet.mend_all();
    // (The last one is taken for sure.)
    soon(&a, "PATCH", "/Cubes('K1')", json!({ "Rules": "['Units'] = N: ['Sales'] * 7;\n" }));
    all_answer(&fleet, &q("K1", "R2", "Units"), &[num(35.0)]);
    fleet.agree(&["K1"]);
}

/// Hazard: a cube made through the shard's leader while that node is cut
/// off from the catalog's leader one way, and written at once: refused or
/// made, never half there (a cube without its cells, cells without a cube).
#[test]
fn a_cube_made_through_a_node_cut_off_from_the_catalog_leader() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 10);
    let cat = fleet.leader(None);
    let other = fleet.others(cat)[0];
    fleet.cut_one_way(other, cat);
    let n = fleet.n(other);
    let mut told = Vec::new();
    for i in 0..6 {
        let c = format!("Late{i}");
        let (s, b) = n.call("POST", "/Cubes", Some(cube(&c)));
        let made = (200..300).contains(&s);
        let w = if made { n.write(&c, "R1", "Sales", (i + 1) as f64).0 } else { 0 };
        told.push((c, s, b, w));
    }
    fleet.mend_all();
    fleet.settle();
    for (c, s, b, w) in &told {
        assert!((200..300).contains(s) || *s == 503, "{c}: {s} {b}");
        if (200..300).contains(s) {
            fleet.cube_there(c, true);
            if (200..300).contains(w) {
                fleet.all_read(c, "R1", "Sales", json!(c[4..].parse::<usize>().unwrap() + 1));
            }
        }
    }
    let cubes: Vec<&str> =
        told.iter().map(|t| t.0.as_str()).filter(|c| fleet.n(0).db().model().cube(c).is_ok()).collect();
    fleet.agree(&cubes);
}

// --- cube moves under faults -----------------------------------------------

/// Hazard: the catalog's leader cut off while a cube is moved (the move's
/// record goes through the catalog) and the cube's rules change: the move
/// is done or not, the nodes agree where the cube is and on its cells and
/// rules.
#[test]
fn a_cube_moved_while_the_catalog_leader_is_cut_off() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 300);
    let updates: Vec<Value> =
        (0..300).map(|s| json!({ "Tuple@odata.bind": tuple(&format!("R{s}"), "Sales"), "Value": s + 1 })).collect();
    soon(&fleet.n(0), "POST", concat!("/Cubes('K0')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    let cat = fleet.leader(None);
    let mover = fleet.others(cat)[0];
    let from = fleet.shard("K0");
    let answer = std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            fleet.n(mover).call("POST", "/Cubes('K0')/saltydb.MoveToShard", Some(json!({ "Shard": (from + 1) % 3 })))
        });
        std::thread::sleep(Duration::from_millis(50));
        fleet.isolate(cat);
        std::thread::sleep(Duration::from_millis(1500));
        fleet.rejoin(cat);
        h.join().unwrap()
    });
    assert!(answer.0 == 204 || answer.0 == 503 || answer.0 == 409, "the move: {} {}", answer.0, answer.1);
    soon(&fleet.n(mover), "PATCH", "/Cubes('K0')", json!({ "Rules": "['Units'] = N: ['Sales'] * 2;\n" }));
    fleet.settle();
    fleet.agree(&["K0"]);
    fleet.all_own("K0", "R299", "Sales", 300.0);
    all_answer(&fleet, &q("K0", "R10", "Units"), &[num(22.0)]);
}

/// Hazard: the leader of the shard a cube is moved to killed during the
/// move: the cube is whole on one shard or the other on every node.
#[test]
fn the_target_shards_leader_killed_while_a_cube_moves() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 300);
    let updates: Vec<Value> =
        (0..300).map(|s| json!({ "Tuple@odata.bind": tuple(&format!("R{s}"), "Sales"), "Value": s + 1 })).collect();
    soon(&fleet.n(0), "POST", concat!("/Cubes('K0')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    let from = fleet.shard("K0");
    let to = (from + 1) % 3;
    let victim = fleet.leader(Some(to));
    let mover = fleet.others(victim)[0];
    let answer = std::thread::scope(|sc| {
        let h =
            sc.spawn(|| fleet.n(mover).call("POST", "/Cubes('K0')/saltydb.MoveToShard", Some(json!({ "Shard": to }))));
        std::thread::sleep(Duration::from_millis(30));
        fleet.crash(victim);
        h.join().unwrap()
    });
    assert!(answer.0 == 204 || answer.0 == 503 || answer.0 == 409, "the move: {} {}", answer.0, answer.1);
    fleet.start(victim);
    fleet.settle();
    fleet.agree(&["K0"]);
    fleet.all_own("K0", "R299", "Sales", 300.0);
    fleet.all_own("K0", "R0", "Sales", 1.0);
}

/// Hazard: the node running a move killed in the middle of it, then the
/// moved cube's rules, elements and cells changed: every node agrees on
/// the cube, which keeps every cell, and a second move of it succeeds.
#[test]
fn the_mover_killed_then_the_cubes_model_changed() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 300);
    let updates: Vec<Value> =
        (0..300).map(|s| json!({ "Tuple@odata.bind": tuple(&format!("R{s}"), "Units"), "Value": s + 1 })).collect();
    soon(&fleet.n(0), "POST", concat!("/Cubes('K2')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    let from = fleet.shard("K2");
    let cat = fleet.leader(None);
    let mover = fleet.others(cat)[1];
    std::thread::scope(|sc| {
        sc.spawn(|| {
            fleet.n(mover).call("POST", "/Cubes('K2')/saltydb.MoveToShard", Some(json!({ "Shard": (from + 1) % 3 })))
        });
        std::thread::sleep(Duration::from_millis(40));
        fleet.crash(mover);
    });
    let a = fleet.n(cat);
    soon(&a, "PATCH", "/Cubes('K2')", json!({ "Rules": "['Sales'] = N: ['Units'] + 1;\n" }));
    soon(&a, "POST", ELEMENTS, elem("After"));
    soon(&a, "POST", concat!("/Cubes('K2')/", schema_alias!(), ".Update"), update("After", "Units", json!(5)));
    fleet.start(mover);
    fleet.settle();
    let to = (fleet.shard("K2") + 1) % 3;
    soon(&fleet.n(mover), "POST", "/Cubes('K2')/saltydb.MoveToShard", json!({ "Shard": to }));
    fleet.agree(&["K2"]);
    fleet.all_own("K2", "R299", "Units", 300.0);
    fleet.all_own("K2", "After", "Units", 5.0);
    all_answer(&fleet, &q("K2", "After", "Sales"), &[num(6.0)]);
}

/// Hazard: a cube moved, then deleted and made again under its name and
/// written, while a node is down; the node comes back from the logs: it
/// holds the new cube's cells only (none of the moved one's, none of a
/// staging cube's).
#[test]
fn a_cube_moved_then_made_again_while_a_node_is_down() {
    moved_then_made_again(Fleet::new(3, 3));
}

/// Hazard: the same with the logs purged: the node comes back by
/// snapshots of the catalog and of the shards.
#[test]
fn a_cube_moved_then_made_again_while_a_node_is_down_brought_back_by_snapshots() {
    moved_then_made_again(Fleet::snapshotting(3, 3));
}

fn moved_then_made_again(fleet: Fleet) {
    fleet.model(3, 3, 40);
    for s in 0..20 {
        soon(
            &fleet.n(0),
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update(&format!("R{s}"), "Sales", json!(s + 1)),
        );
    }
    fleet.settle();
    fleet.stop(2);
    let a = fleet.n(0);
    let from = fleet.shard("K0");
    soon(&a, "POST", "/Cubes('K0')/saltydb.MoveToShard", json!({ "Shard": (from + 1) % 3 }));
    soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R30", "Sales", json!(31)));
    soon_delete(&a, "/Cubes('K0')");
    soon(&a, "POST", "/Cubes", cube("K0"));
    soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R35", "Units", json!(36)));
    if fleet.snapshot_every > 0 {
        for i in 0..8 {
            soon(&a, "POST", "/Dimensions", dim(&format!("Spare{i}"), &["x"]));
            for k in ["K0", "K1", "K2"] {
                soon(&a, "POST", &format!("/Cubes('{k}')/{SCHEMA_ALIAS}.Update"), update("R39", "Units", json!(i + 1)));
            }
        }
        fleet.purged(fleet.leader(None), "catalog");
        for k in ["K0", "K1", "K2"] {
            fleet.purged_shard(k);
        }
    }
    drop(a);
    fleet.start(2);
    fleet.settle();
    fleet.agree(&["K0", "K1", "K2"]);
    fleet.all_own("K0", "R35", "Units", 36.0);
    for s in [0usize, 19, 30] {
        fleet.all_own("K0", &format!("R{s}"), "Sales", 0.0);
    }
    for n in fleet.up() {
        let staging: Vec<String> =
            n.db().model().cubes().map(|c| c.name().to_string()).filter(|c| c.starts_with("Moving_~")).collect();
        assert!(staging.is_empty(), "staging cubes left on {}: {staging:?}", IDS[n.me]);
    }
}

// --- a node far behind, brought back by snapshots --------------------------

/// A cluster that snapshots every five entries, with node 2 stopped while
/// `history` is made through node 0 (and then enough entries for every
/// group's snapshot, and the logs purged); node 2 started again: it must
/// agree with the others, then again after a restart on what it installed.
fn far_behind(cubes: usize, leaves: usize, setup: impl FnOnce(&Fleet), history: impl FnOnce(&Fleet, &Node)) -> Fleet {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, cubes, leaves);
    setup(&fleet);
    fleet.settle();
    fleet.stop(2);
    let a = fleet.n(0);
    history(&fleet, &a);
    for i in 0..8 {
        soon(&a, "POST", "/Dimensions", dim(&format!("Pad{i}"), &["x"]));
        for k in 0..cubes {
            soon(
                &a,
                "POST",
                &format!("/Cubes('K{k}')/{SCHEMA_ALIAS}.Update"),
                update(&format!("R{}", leaves - 1), "Sales", json!(i + 1)),
            );
        }
    }
    fleet.purged(fleet.leader(None), "catalog");
    for k in 0..cubes {
        fleet.purged_shard(&format!("K{k}"));
    }
    drop(a);
    fleet.start(2);
    fleet.settle();
    let names: Vec<String> = (0..cubes).map(|k| format!("K{k}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    fleet.agree(&refs);
    fleet.stop(2);
    fleet.start(2);
    fleet.settle();
    fleet.agree(&refs);
    fleet
}

/// Hazard: elements deleted and added again under the same name (new ids,
/// some as text) with cells in three shards while a node was away: the
/// node, back by snapshots, holds the cells of the elements as they are,
/// none of those deleted.
#[test]
fn a_node_far_behind_after_elements_deleted_and_added_again() {
    let fleet = far_behind(
        3,
        20,
        |f| {
            for k in ["K0", "K1", "K2"] {
                for r in 0..6 {
                    soon(
                        &f.n(0),
                        "POST",
                        &format!("/Cubes('{k}')/{SCHEMA_ALIAS}.Update"),
                        update(&format!("R{r}"), "Sales", json!(r + 1)),
                    );
                }
            }
        },
        |_, a| {
            for r in 0..6 {
                let e = format!("R{r}");
                soon_delete(a, &format!("{ELEMENTS}('{e}')"));
                if r % 2 == 0 {
                    soon(a, "POST", ELEMENTS, elem(&e));
                    soon(a, "POST", EDGES, edge("Total", &e, 1.0));
                    soon(
                        a,
                        "POST",
                        concat!("/Cubes('K1')/", schema_alias!(), ".Update"),
                        update(&e, "Units", json!(50 + r)),
                    );
                }
            }
        },
    );
    for n in fleet.up() {
        for r in 0..6 {
            let e = format!("R{r}");
            assert_eq!(n.has_element("Region", &e), r % 2 == 0, "{e} on {}", IDS[n.me]);
            if r % 2 == 0 {
                for k in ["K0", "K1", "K2"] {
                    assert_eq!(n.own_at(k, &[&e, "Sales"]), Some(CellValue::Number(0.0)), "{k} {e} on {}", IDS[n.me]);
                }
            }
        }
    }
    fleet.all_own("K1", "R4", "Units", 54.0);
    // (Only the padding written to R19 is left under Total.)
    all_answer(&fleet, &q("K1", "Total", "Sales"), &[num(8.0)]);
}

/// Hazard: a dimension deleted with its cube and made again with other
/// elements in another order (the same names at other ids), a cube made
/// again over it and written, while a node was away.
#[test]
fn a_node_far_behind_after_a_dimension_made_again_in_another_order() {
    let fleet = far_behind(
        1,
        20,
        |f| {
            let a = f.n(0);
            soon(&a, "POST", "/Dimensions", dim("Bay", &["d0", "d1", "d2", "d3"]));
            soon(
                &a,
                "POST",
                "/Cubes",
                json!({ "Name": "Bays", "Dimensions@odata.bind": ["Dimensions('Region')", "Dimensions('Bay')"] }),
            );
            for b in ["d0", "d1", "d2", "d3"] {
                let cell = json!({ "Cells": [{ "Tuple@odata.bind": ["Dimensions('Region')/Hierarchies('Region')/Elements('R0')",
                    format!("Dimensions('Bay')/Hierarchies('Bay')/Elements('{b}')")] }], "Value": 1 });
                soon(&a, "POST", concat!("/Cubes('Bays')/", schema_alias!(), ".Update"), cell);
            }
        },
        |_, a| {
            soon_delete(a, "/Cubes('Bays')");
            soon_delete(a, "/Dimensions('Bay')");
            soon(a, "POST", "/Dimensions", dim("Bay", &["d3", "dX", "d1"]));
            soon(
                a,
                "POST",
                "/Cubes",
                json!({ "Name": "Bays", "Dimensions@odata.bind": ["Dimensions('Region')", "Dimensions('Bay')"] }),
            );
            let cell = json!({ "Cells": [{ "Tuple@odata.bind": ["Dimensions('Region')/Hierarchies('Region')/Elements('R0')",
                "Dimensions('Bay')/Hierarchies('Bay')/Elements('d1')"] }], "Value": 7 });
            soon(a, "POST", concat!("/Cubes('Bays')/", schema_alias!(), ".Update"), cell);
            for i in 0..6 {
                soon(
                    a,
                    "POST",
                    concat!("/Cubes('Bays')/", schema_alias!(), ".Update"),
                    json!({ "Cells": [{ "Tuple@odata.bind": ["Dimensions('Region')/Hierarchies('Region')/Elements('R1')",
                    "Dimensions('Bay')/Hierarchies('Bay')/Elements('dX')"] }], "Value": i + 1 }),
                );
            }
        },
    );
    fleet.agree(&["Bays"]);
    for n in fleet.up() {
        if holds(&n, "Bays") {
            let cells = cells_print(&n, "Bays").unwrap();
            assert_eq!(cells.len(), 2, "{}: {cells:?}", IDS[n.me]);
            assert_eq!(n.own_at("Bays", &["R0", "d1"]), Some(CellValue::Number(7.0)));
            assert_eq!(n.own_at("Bays", &["R0", "d3"]), Some(CellValue::Number(0.0)));
        }
    }
}

/// Hazard: rules replaced many times (and removed, and given again)
/// while a node was away, over a cube whose cells changed too.
#[test]
fn a_node_far_behind_after_many_rule_changes() {
    let fleet = far_behind(
        2,
        20,
        |_| {},
        |_, a| {
            for k in 1..=7 {
                soon(
                    a,
                    "PATCH",
                    "/Cubes('K1')",
                    json!({ "Rules": format!("['Units'] = N: DB('K0', !Region, 'Sales') * {k};\n") }),
                );
                soon(a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R3", "Sales", json!(k)));
            }
            soon(a, "PATCH", "/Cubes('K1')", json!({ "Rules": "" }));
            soon(a, "PATCH", "/Cubes('K1')", json!({ "Rules": "['Units'] = N: DB('K0', !Region, 'Sales') + 100;\n" }));
        },
    );
    all_answer(&fleet, &q("K1", "R3", "Units"), &[num(107.0)]);
}

/// Hazard: attributes and an alias changed, deleted and made again while
/// a node was away: the node answers by the alias as the others do.
#[test]
fn a_node_far_behind_after_attributes_and_aliases_changed() {
    let fleet = far_behind(
        1,
        20,
        |f| {
            let a = f.n(0);
            soon(&a, "POST", ATTRIBUTES, json!({ "Name": "Label", "Type": "Alias" }));
            soon(&a, "POST", ATTRIBUTES, json!({ "Name": "Zone", "Type": "String" }));
            soon(&a, "POST", ATTRIBUTE_CUBE, attribute("R0", "Label", json!("Alpha")));
            soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R0", "Sales", json!(1)));
            soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R1", "Sales", json!(2)));
        },
        |_, a| {
            soon(a, "POST", ATTRIBUTE_CUBE, attribute("R0", "Label", json!("")));
            soon(a, "POST", ATTRIBUTE_CUBE, attribute("R1", "Label", json!("Alpha")));
            soon_delete(a, &format!("{ATTRIBUTES}('Zone')"));
            soon(a, "POST", ATTRIBUTES, json!({ "Name": "Zone", "Type": "Numeric" }));
            soon(a, "POST", ATTRIBUTE_CUBE, attribute("R1", "Zone", json!(3)));
        },
    );
    all_answer(&fleet, &q("K0", "Alpha", "Sales"), &[num(2.0)]);
    for n in fleet.up() {
        assert_eq!(n.attr("Region", "R1", "Zone"), Some(format!("{:?}", AttrValue::Number(3.0))), "{}", IDS[n.me]);
    }
}

/// Hazard: subsets and views deleted and made again with other contents
/// while a node was away.
#[test]
fn a_node_far_behind_after_subsets_and_views_made_again() {
    let fleet = far_behind(
        1,
        20,
        |f| {
            let a = f.n(0);
            soon(&a, "POST", SUBSETS, json!({ "Name": "Few", "Expression": "{[Region].[Region].[R0]}" }));
            soon(
                &a,
                "POST",
                "/Cubes('K0')/Views",
                json!({ "@odata.type": concat!(type_namespace!(), ".MDXView"), "Name": "Look", "MDX": q("K0", "R0", "Sales") }),
            );
        },
        |_, a| {
            soon_delete(a, &format!("{SUBSETS}('Few')"));
            soon(
                a,
                "POST",
                SUBSETS,
                json!({ "Name": "Few", "Expression": "{[Region].[Region].[R2], [Region].[Region].[R3]}" }),
            );
            soon_delete(a, "/Cubes('K0')/Views('Look')");
            soon(
                a,
                "POST",
                "/Cubes('K0')/Views",
                json!({ "@odata.type": concat!(type_namespace!(), ".MDXView"), "Name": "Look", "MDX": q("K0", "R3", "Sales") }),
            );
            soon(a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R3", "Sales", json!(33)));
        },
    );
    for n in fleet.up() {
        let (s, b) = n.call(
            "POST",
            concat!("/Cubes('K0')/Views('Look')/", schema_alias!(), ".Execute?$expand=Cells($select=Value)"),
            Some(json!({})),
        );
        assert!(s == 201 && same(&b["Cells"][0]["Value"], &json!(33)), "the view through {}: {s} {b}", IDS[n.me]);
    }
}

/// Hazard: users and groups made, given memberships and deleted while a
/// node was away.
#[test]
fn a_node_far_behind_after_users_and_groups_changed() {
    let fleet = far_behind(
        1,
        20,
        |f| {
            f.process("People", &[], "AddGroup('Pickers');\nAddClient('ann');\nAddClient('bo');");
            f.n(0).run_ok("People", &[]);
        },
        |f, a| {
            f.process(
                "Shuffle",
                &[],
                "AssignClientToGroup('ann', 'Pickers');\nAddGroup('Packers');\nAssignClientToGroup('bo', 'Packers');",
            );
            a.run_ok("Shuffle", &[]);
            f.process("Drop", &[], "DeleteClient('ann');\nAddClient('cy');");
            a.run_ok("Drop", &[]);
        },
    );
    let model = fleet.agree(&[]);
    assert!(
        model.contains("\"bo true\"") && model.contains("\"cy true\"") && !model.contains("\"ann "),
        "{}",
        model.lines().last().unwrap()
    );
}

/// Hazard: a cube moved away to another shard and back, written in
/// between, while a node was away.
#[test]
fn a_node_far_behind_after_a_cube_moved_away_and_back() {
    let fleet = far_behind(
        2,
        20,
        |f| {
            for r in 0..10 {
                soon(
                    &f.n(0),
                    "POST",
                    concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
                    update(&format!("R{r}"), "Sales", json!(r + 1)),
                );
            }
        },
        |f, a| {
            let home = f.shard("K0");
            soon(a, "POST", "/Cubes('K0')/saltydb.MoveToShard", json!({ "Shard": (home + 1) % 3 }));
            soon(a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R11", "Sales", json!(12)));
            soon(a, "POST", "/Cubes('K0')/saltydb.MoveToShard", json!({ "Shard": home }));
            soon(a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R12", "Sales", json!(13)));
            soon(a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R0", "Sales", json!(100)));
        },
    );
    fleet.all_own("K0", "R0", "Sales", 100.0);
    fleet.all_own("K0", "R9", "Sales", 10.0);
    fleet.all_own("K0", "R11", "Sales", 12.0);
    fleet.all_own("K0", "R12", "Sales", 13.0);
}

/// Hazard: a node far behind while runs changed the model and wrote three
/// shards (prepared and committed writes in the shards' logs, model
/// changes in the catalog's).
#[test]
fn a_node_far_behind_after_runs_that_change_the_model() {
    let fleet = far_behind(
        3,
        20,
        |f| {
            soon(&f.n(0), "POST", ATTRIBUTES, json!({ "Name": "Code", "Type": "String" }));
            soon(&f.n(0), "POST", ATTRIBUTES, json!({ "Name": "Num", "Type": "Numeric" }));
            f.process("Insert", &[("pI", json!(0))], INSERT_AND_WRITE);
        },
        |_, a| {
            for i in 1..=6 {
                a.run_ok("Insert", &[("pI", json!(i))]);
            }
        },
    );
    let told: Vec<(usize, Told, Value)> = (1..=6).map(|i| (i, Told::Made, Value::Null)).collect();
    insert_and_write_whole(&fleet, &told);
}

/// Hazard: a node far behind without snapshots (the logs kept): it follows
/// the catalog and the shards entry by entry over the mixed history, and
/// agrees with the others, also after a restart.
#[test]
fn a_node_behind_follows_a_mixed_history_entry_by_entry() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 12);
    fleet.stop(2);
    mixed_history(&fleet);
    fleet.start(2);
    fleet.settle();
    let before = fleet.agree(&["K0", "K1", "K2"]);
    fleet.stop(2);
    fleet.start(2);
    fleet.settle();
    assert_eq!(fleet.agree(&["K0", "K1", "K2"]), before);
}

/// Hazard: a node stopped while it installs the catalog's snapshot after
/// elements were deleted (the image without them): started again it
/// agrees with the others.
#[test]
fn a_node_stopped_while_it_installs_a_catalog_snapshot_after_deletes() {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 1, 300);
    let a = fleet.n(0);
    for r in 0..100 {
        soon(
            &a,
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update(&format!("R{r}"), "Sales", json!(r + 1)),
        );
    }
    fleet.settle();
    fleet.stop(2);
    for r in (0..100).step_by(3) {
        soon_delete(&a, &format!("{ELEMENTS}('R{r}')"));
    }
    for i in 0..8 {
        soon(&a, "POST", "/Dimensions", dim(&format!("Pad{i}"), &["x"]));
        soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R299", "Units", json!(i)));
    }
    fleet.purged(fleet.leader(None), "catalog");
    fleet.purged_shard("K0");
    drop(a);
    for round in 0..4 {
        let node = fleet.start(2);
        std::thread::sleep(Duration::from_millis(20 * round));
        drop(node);
        fleet.slots[2].lock().unwrap().take().unwrap().halt();
        std::thread::sleep(Duration::from_millis(300));
    }
    fleet.start(2);
    fleet.settle();
    fleet.agree(&["K0"]);
    fleet.all_own("K0", "R1", "Sales", 2.0);
    for n in fleet.up() {
        assert!(!n.has_element("Region", "R3"), "a deleted element on {}", IDS[n.me]);
    }
}

/// The two snapshots a node away is sent come from two leaders; one comes
/// first when the node's link to the other leader is cut. After an
/// element was deleted and added again with cells (`history`), the node
/// must agree with the others either way.
fn snapshots_in_an_order(catalog_first: bool) {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 3, 30);
    // A node that leads neither the catalog nor K1's shard is the one away.
    let shard = fleet.shard("K1");
    let (cat, lead) = fleet.leaders_of("K1");
    let Some(away) = (0..3).rev().find(|i| *i != cat && *i != lead) else {
        // (One node leads both: the order cannot be made by cutting links.)
        return;
    };
    let a = fleet.n(cat);
    soon(&a, "POST", ELEMENTS, elem("Swap"));
    soon(&a, "POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("Swap", "Sales", json!(5)));
    fleet.settle();
    fleet.stop(away);
    soon_delete(&a, &format!("{ELEMENTS}('Swap')"));
    soon(&a, "POST", ELEMENTS, json!({ "Name": "Swap", "Type": "String" }));
    soon(&a, "POST", M_ELEMENTS, elem("Extra"));
    soon(&a, "POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("R0", "Extra", json!(8)));
    for i in 0..8 {
        soon(&a, "POST", "/Dimensions", dim(&format!("Pad{i}"), &["x"]));
        soon(&a, "POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("R29", "Units", json!(i)));
    }
    fleet.purged(cat, "catalog");
    fleet.purged(lead, &format!("shard-{shard}"));
    drop(a);
    if catalog_first {
        fleet.cut(away, lead);
    } else {
        fleet.cut(away, cat);
    }
    fleet.start(away);
    std::thread::sleep(Duration::from_millis(1500));
    fleet.mend_all();
    fleet.settle();
    fleet.agree(&["K1"]);
    fleet.all_own("K1", "R0", "Extra", 8.0);
    for n in fleet.up() {
        let cells = cells_print(&n, "K1").unwrap();
        let swap: Vec<_> = cells.iter().filter(|(c, _)| c.starts_with("Swap/")).collect();
        assert!(swap.is_empty(), "cells of the deleted element on {}: {swap:?}", IDS[n.me]);
    }
}

/// Hazard: the catalog's snapshot first (the link to the shard's leader
/// cut a while), after an element with a cell was deleted and added again
/// as a text element and a measure added and written.
#[test]
fn the_catalog_snapshot_first_after_an_element_retyped() {
    snapshots_in_an_order(true);
}

/// Hazard: the shard's snapshot first (the link to the catalog's leader
/// cut a while) after the same: its install waits for the catalog.
#[test]
fn the_shard_snapshot_first_after_an_element_retyped() {
    snapshots_in_an_order(false);
}

// --- damaged logs around model changes -------------------------------------

/// A cluster with the mixed history and node 2 stopped; `damage` done to
/// its folder; more model changes made; node 2 started. It must start and
/// agree with the others (a damaged tail is cut away and got again), or
/// refuse to start without a panic, the others going on (`may_refuse`).
fn damaged_after_model_changes(may_refuse: bool, damage: impl FnOnce(&Path)) {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 12);
    mixed_history(&fleet);
    // The last entries of the catalog are model changes.
    soon(&fleet.n(0), "POST", ELEMENTS, elem("Tail0"));
    soon(&fleet.n(0), "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("Tail0", "Sales", json!(4)));
    soon(&fleet.n(1), "POST", ELEMENTS, elem("Tail1"));
    fleet.settle();
    fleet.stop(2);
    damage(&fleet.folder(2));
    soon(&fleet.n(0), "POST", ELEMENTS, elem("Tail2"));
    soon(&fleet.n(1), "POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("Tail2", "Sales", json!(6)));
    let cfg = fleet.config(2);
    let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Registry::open(&cfg)));
    match opened {
        Err(_) => panic!("the start panicked on a damaged folder"),
        Ok(Err(e)) => {
            assert!(may_refuse, "the node did not start: {e}");
            fleet.wipe(2);
        }
        Ok(Ok(r)) => r.shutdown(),
    }
    std::thread::sleep(Duration::from_millis(300));
    fleet.start(2);
    fleet.settle();
    fleet.agree(&["K0", "K1", "K2"]);
    fleet.all_own("K1", "Tail2", "Sales", 6.0);
    fleet.all_own("K0", "Tail0", "Sales", 4.0);
}

fn raft_log(folder: &Path, group: &str) -> PathBuf {
    folder.join("raft").join(group).join("raft.log")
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

fn cut_file(path: &Path, len: u64) {
    std::fs::OpenOptions::new().write(true).open(path).unwrap().set_len(len).unwrap();
}

/// The database's own logs (`.sdtl`) of the catalog in a node's folder.
fn catalog_logs(folder: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(folder)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "sdtl"))
        .collect();
    out.sort();
    out
}

/// Hazard: the catalog's consensus log of a follower cut in its last
/// entry (a model change half written).
#[test]
fn a_follower_catalog_log_cut_in_a_model_change() {
    damaged_after_model_changes(false, |folder| {
        let log = raft_log(folder, "catalog");
        let (at, len) = *frames(&log).last().unwrap();
        cut_file(&log, (at + len / 2) as u64);
    });
}

/// Hazard: the catalog's consensus log of a follower losing its last two
/// entries whole (model changes whose cells a shard's log holds).
#[test]
fn a_follower_catalog_log_losing_its_last_model_changes_whole() {
    damaged_after_model_changes(true, |folder| {
        let log = raft_log(folder, "catalog");
        let f = frames(&log);
        let (at, _) = f[f.len() - 2];
        cut_file(&log, at as u64);
    });
}

/// Hazard: the database's own catalog log of a follower cut in its last
/// record (a model change): applied again from the consensus log, once.
#[test]
fn a_follower_database_catalog_log_cut_in_a_model_change() {
    damaged_after_model_changes(false, |folder| {
        let logs = catalog_logs(folder);
        let log = logs.last().expect("a catalog log");
        let len = std::fs::metadata(log).unwrap().len();
        cut_file(log, len - 3);
    });
}

/// Hazard: a shard's consensus log of a follower cut in its last entry (a
/// cell of an element made a moment before).
#[test]
fn a_follower_shard_log_cut_in_a_cell_of_a_new_element() {
    damaged_after_model_changes(false, |folder| {
        let log = raft_log(folder, "shard-0");
        let (at, len) = *frames(&log).last().unwrap();
        cut_file(&log, (at + len / 2) as u64);
    });
}

/// Hazard: garbage after the end of the catalog's and every shard's
/// consensus log of a follower.
#[test]
fn garbage_after_every_consensus_log_of_a_follower_after_model_changes() {
    damaged_after_model_changes(false, |folder| {
        for g in ["catalog", "shard-0", "shard-1", "shard-2"] {
            let log = raft_log(folder, g);
            if log.exists() {
                let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
                f.write_all(&[0x17; 23]).unwrap();
            }
        }
    });
}

/// Hazard: the catalog's consensus log cut in its last entry and the
/// database's own catalog log cut too: both repaired from the others.
#[test]
fn both_catalog_logs_of_a_follower_cut_after_model_changes() {
    damaged_after_model_changes(false, |folder| {
        let log = raft_log(folder, "catalog");
        let (at, len) = *frames(&log).last().unwrap();
        cut_file(&log, (at + len / 2) as u64);
        let logs = catalog_logs(folder);
        let log = logs.last().unwrap();
        let len = std::fs::metadata(log).unwrap().len();
        cut_file(log, len - 3);
    });
}

// --- leader changes during model changes -----------------------------------

/// Hazard: the catalog's leader cut off again and again while elements are
/// made and written through every node (the cut off one included).
#[test]
fn catalog_leaders_cut_off_one_after_another_under_element_changes() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 10);
    let made = elements_while(&fleet, &[0, 1, 2], "X", "K1", 800, || {
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(300));
            let cat = fleet.leader(None);
            fleet.isolate(cat);
            wait_until("a catalog leader among the others", || {
                fleet.others(cat).iter().any(|o| fleet.n(*o).leads(None))
            });
            fleet.rejoin(cat);
        }
    });
    assert!(made.told.iter().filter(|t| t.1 == Told::Made).count() > 5, "few made");
    made.check(&fleet, "X", "K1");
}

/// Hazard: the leader of K1's shard cut off again and again under the
/// same.
#[test]
fn shard_leaders_cut_off_one_after_another_under_element_changes() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 10);
    let shard = fleet.shard("K1");
    let made = elements_while(&fleet, &[0, 1, 2], "X", "K1", 800, || {
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(300));
            let lead = fleet.leader(Some(shard));
            fleet.isolate(lead);
            wait_until("a shard leader among the others", || {
                fleet.others(lead).iter().any(|o| fleet.n(*o).leads(Some(shard)))
            });
            fleet.rejoin(lead);
        }
    });
    assert!(made.told.iter().filter(|t| t.1 == Told::Made).count() > 5, "few made");
    made.check(&fleet, "X", "K1");
}

/// Hazard: rules changed through the followers while the catalog's leader
/// stops: once a leader is there, every node answers the last rules that
/// were acknowledged.
#[test]
fn rules_changed_while_the_catalog_leader_stops() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 10);
    soon(&fleet.n(0), "POST", concat!("/Cubes('K2')/", schema_alias!(), ".Update"), update("R1", "Sales", json!(2)));
    let cat = fleet.leader(None);
    let via = fleet.others(cat);
    let mut last_made = 0;
    std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            let mut last = 0;
            for k in 1..=40 {
                let n = fleet.n(via[k % 2]);
                let (s, _) = n.call(
                    "PATCH",
                    "/Cubes('K2')",
                    Some(json!({ "Rules": format!("['Units'] = N: ['Sales'] * {k};\n") })),
                );
                if (200..300).contains(&s) {
                    last = k;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            last
        });
        std::thread::sleep(Duration::from_millis(300));
        fleet.stop(cat);
        last_made = h.join().unwrap();
    });
    assert!(last_made > 0, "no rules were taken");
    fleet.start(cat);
    fleet.settle();
    // (Rules answered 503 may be there: the last one answered made, or a
    // later one.)
    let got = read_soon(&fleet.n(0), &q("K2", "R1", "Units"));
    let k = got[0].as_f64().unwrap() / 2.0;
    assert!(k >= last_made as f64 && k.fract() == 0.0, "rules {k} after {last_made} was acknowledged");
    all_answer(&fleet, &q("K2", "R1", "Units"), &got);
    fleet.agree(&["K2"]);
}

/// Hazard: attribute values written through the followers while the
/// catalog's leader is killed: a value answered made is on every node; the
/// nodes agree on the rest.
#[test]
fn attribute_writes_while_the_catalog_leader_is_killed() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 300);
    soon(&fleet.n(0), "POST", ATTRIBUTES, json!({ "Name": "Code", "Type": "String" }));
    fleet.settle();
    let cat = fleet.leader(None);
    let via = fleet.others(cat);
    let told = std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            let mut out = Vec::new();
            for i in 0..200 {
                let n = fleet.n(via[i % 2]);
                let (s, b) =
                    n.call("POST", ATTRIBUTE_CUBE, Some(attribute(&format!("R{i}"), "Code", json!(format!("v{i}")))));
                out.push((i, told(s, &b), b));
                std::thread::sleep(Duration::from_millis(5));
            }
            out
        });
        std::thread::sleep(Duration::from_millis(300));
        fleet.crash(cat);
        h.join().unwrap()
    });
    fleet.start(cat);
    fleet.settle();
    fleet.agree(&[]);
    let n = fleet.n(cat);
    for (i, t, b) in &told {
        let v = n.attr("Region", &format!("R{i}"), "Code");
        match t {
            Told::Made => assert_eq!(v, Some(format!("{:?}", AttrValue::Text(format!("v{i}")))), "R{i}"),
            Told::NotSent => assert_eq!(v, None, "R{i}: {b}"),
            Told::Odd => panic!("R{i}: {b}"),
            Told::Unknown => {}
        }
    }
}

/// Hazard: subsets and views made through the followers while the
/// catalog's leader is killed: one answered made is on every node.
#[test]
fn subsets_and_views_made_while_the_catalog_leader_is_killed() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 30);
    let cat = fleet.leader(None);
    let via = fleet.others(cat);
    let told = std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            let mut out = Vec::new();
            for i in 0..60 {
                let n = fleet.n(via[i % 2]);
                let (s, b) = if i % 2 == 0 {
                    n.call("POST", SUBSETS, Some(json!({ "Name": format!("S{i}"), "Expression": format!("{{[Region].[Region].[R{}]}}", i % 30) })))
                } else {
                    n.call("POST", "/Cubes('K1')/Views", Some(json!({ "@odata.type": concat!(type_namespace!(), ".MDXView"), "Name": format!("V{i}"), "MDX": q("K1", "Total", "Sales") })))
                };
                out.push((i, told(s, &b), b));
                std::thread::sleep(Duration::from_millis(10));
            }
            out
        });
        std::thread::sleep(Duration::from_millis(250));
        fleet.crash(cat);
        h.join().unwrap()
    });
    fleet.start(cat);
    fleet.settle();
    let model = fleet.agree(&[]);
    for (i, t, b) in &told {
        let name = if i % 2 == 0 { format!("\"S{i} ") } else { format!("\"V{i} ") };
        match t {
            Told::Made => assert!(model.contains(&name), "{name} was answered made"),
            Told::NotSent => assert!(!model.contains(&name), "{name} was answered \"not sent\": {b}"),
            Told::Odd => panic!("{name}: {b}"),
            Told::Unknown => {}
        }
    }
}

/// Hazard: elements with cells deleted through the followers while the
/// leader of the cells' shard is killed: the cells of a deleted element are
/// purged from every copy, the restarted leader's included.
#[test]
fn elements_deleted_while_the_shard_leader_is_killed() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 120);
    let updates: Vec<Value> =
        (0..120).map(|s| json!({ "Tuple@odata.bind": tuple(&format!("R{s}"), "Sales"), "Value": s + 1 })).collect();
    soon(&fleet.n(0), "POST", concat!("/Cubes('K1')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    let lead = fleet.leader(Some(fleet.shard("K1")));
    let via = fleet.others(lead);
    std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            for i in (0..120).step_by(2) {
                let n = fleet.n(via[i % 2]);
                let _ = n.call("DELETE", &format!("{ELEMENTS}('R{i}')"), None);
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        std::thread::sleep(Duration::from_millis(150));
        fleet.crash(lead);
        h.join().unwrap();
    });
    fleet.start(lead);
    fleet.settle();
    fleet.agree(&["K1"]);
    for n in fleet.up() {
        let stray: Vec<String> = cells_print(&n, "K1").unwrap().into_keys().filter(|c| c.starts_with('#')).collect();
        assert!(stray.is_empty(), "cells of deleted elements on {}: {stray:?}", IDS[n.me]);
        let count = cells_print(&n, "K1").unwrap().len();
        let kept = (0..120).filter(|i| n.has_element("Region", &format!("R{i}"))).count();
        assert_eq!(count, kept, "{}: cells and elements left", IDS[n.me]);
    }
}

/// Hazard: groups and users made by runs through the followers while the
/// catalog's leader stops: a run that completed is on every node.
#[test]
fn users_made_while_the_catalog_leader_stops() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 10);
    fleet.process("Hire", &[("pI", json!(0))], "AddClient('hand' | NumberToString(pI));");
    fleet.settle();
    let cat = fleet.leader(None);
    let via = fleet.others(cat);
    let told = std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            let mut out = Vec::new();
            for i in 0..40 {
                let (t, b) = fleet.n(via[i % 2]).run_with("Hire", &[("pI", json!(i))]);
                out.push((i, t, b));
                std::thread::sleep(Duration::from_millis(10));
            }
            out
        });
        std::thread::sleep(Duration::from_millis(250));
        fleet.stop(cat);
        h.join().unwrap()
    });
    fleet.start(cat);
    fleet.settle();
    let model = fleet.agree(&[]);
    for (i, t, b) in &told {
        if *t == Told::Made {
            assert!(model.contains(&format!("\"hand{i} true\"")), "hand{i} was made: {b}");
        }
    }
}

// --- the whole cluster ------------------------------------------------------

/// Hazard: every node killed at once right after the mixed history (what
/// a killed process leaves of each), then started in the order c, b, a:
/// the same model and cells as acknowledged.
#[test]
fn every_node_killed_at_once_after_the_mixed_history() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 12);
    mixed_history(&fleet);
    let before = fleet.agree(&["K0", "K1", "K2"]);
    fleet.crash_all();
    for i in [2, 1, 0] {
        fleet.start(i);
    }
    fleet.settle();
    let after = fleet.agree(&["K0", "K1", "K2"]);
    assert!(after == before, "the model after every node was killed: {}", first_difference(&before, &after));
}

/// Hazard: every node killed at once in the middle of runs that change
/// the model and write three shards: of every run all or nothing on every
/// node, all of one that said it completed.
#[test]
fn every_node_killed_at_once_under_runs_that_change_the_model() {
    let fleet = Fleet::new(3, 3);
    insert_fleet(&fleet);
    let told = inserts_while(&fleet, &[0, 1, 2], 0, || {
        std::thread::sleep(Duration::from_millis(1500));
        fleet.crash_all();
    });
    for i in [1, 2, 0] {
        fleet.start(i);
    }
    fleet.settle();
    let told: Vec<(usize, Told, Value)> =
        told.into_iter().map(|(i, t, b)| (i, if t == Told::Made { t } else { Told::Unknown }, b)).collect();
    assert!(told.iter().filter(|t| t.1 == Told::Made).count() > 2, "few runs completed: {told:?}");
    insert_and_write_whole(&fleet, &told);
    fleet.agree(&["K0", "K1", "K2"]);
}

/// Hazard: a follower killed right after a cube was deleted, made again
/// and written (its catalog and shard logs at different places): started
/// again, it replays them in their order and agrees.
#[test]
fn a_follower_killed_right_after_a_cube_was_made_again() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 12);
    let cat = fleet.leader(None);
    let victim = fleet.others(cat)[0];
    let a = fleet.n(cat);
    soon(&a, "POST", concat!("/Cubes('K2')/", schema_alias!(), ".Update"), update("R1", "Sales", json!(5)));
    for round in 0..3 {
        soon_delete(&a, "/Cubes('K2')");
        soon(&a, "POST", "/Cubes", cube("K2"));
        soon(
            &a,
            "POST",
            concat!("/Cubes('K2')/", schema_alias!(), ".Update"),
            update(&format!("R{}", 2 + round), "Sales", json!(round + 10)),
        );
    }
    fleet.crash(victim);
    drop(a);
    fleet.start(victim);
    fleet.settle();
    fleet.agree(&["K2"]);
    fleet.all_own("K2", "R4", "Sales", 12.0);
    fleet.all_own("K2", "R1", "Sales", 0.0);
    fleet.all_own("K2", "R2", "Sales", 0.0);
}

/// Hazard: a follower cut off while a cube is deleted and its neighbours
/// on the same shard written, then let back: it has no cube and every
/// neighbour's cell.
#[test]
fn a_follower_cut_off_while_a_cube_is_deleted_beside_written_ones() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 12);
    let cat = fleet.leader(None);
    let victim = fleet.others(cat)[1];
    let a = fleet.n(cat);
    soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R1", "Sales", json!(1)));
    fleet.settle();
    fleet.isolate(victim);
    soon_delete(&a, "/Cubes('K0')");
    for k in ["K1", "K2"] {
        soon(&a, "POST", &format!("/Cubes('{k}')/{SCHEMA_ALIAS}.Update"), update("R1", "Sales", json!(2)));
    }
    fleet.rejoin(victim);
    drop(a);
    fleet.settle();
    fleet.cube_there("K0", false);
    fleet.agree(&["K1", "K2"]);
    fleet.all_own("K2", "R1", "Sales", 2.0);
}

/// Hazard: the cluster stopped and started in each order after elements
/// were deleted and added again with cells in three shards (three rounds,
/// each with more changes).
#[test]
fn the_cluster_restarted_in_each_order_between_element_changes() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 12);
    let mut want = Vec::new();
    for (round, order) in [[0, 1, 2], [2, 0, 1], [1, 2, 0]].into_iter().enumerate() {
        let a = fleet.n(order[0]);
        let e = "Cycle";
        if round > 0 {
            soon_delete(&a, &format!("{ELEMENTS}('{e}')"));
        }
        soon(&a, "POST", ELEMENTS, elem(e));
        for k in ["K0", "K1", "K2"] {
            soon(&a, "POST", &format!("/Cubes('{k}')/{SCHEMA_ALIAS}.Update"), update(e, "Units", json!(round + 1)));
        }
        drop(a);
        let model = fleet.agree(&["K0", "K1", "K2"]);
        want.push(model.clone());
        fleet.stop_all();
        for i in order {
            fleet.start(i);
        }
        fleet.settle();
        let after = fleet.agree(&["K0", "K1", "K2"]);
        assert!(after == model, "round {round}: {}", first_difference(&model, &after));
        for k in ["K0", "K1", "K2"] {
            fleet.all_own(k, e, "Units", (round + 1) as f64);
        }
    }
}

// --- membership changes during model changes -------------------------------

/// Hazard: a fourth node joins after many model changes (elements deleted
/// and added again, cubes made again, rules): the copies it takes over and
/// its catalog are the others'.
#[test]
fn a_node_joining_after_many_model_changes_holds_the_same() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 12);
    mixed_history(&fleet);
    fleet.start(3);
    let (s, b) = fleet.add_node(0, 3);
    assert_eq!(s, 204, "{b}");
    fleet.members(4);
    fleet.settle();
    fleet.agree(&["K0", "K1", "K2"]);
}

/// Hazard: a fourth node joins while elements are made and written through
/// the others.
#[test]
fn a_node_joining_while_elements_are_made_and_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 10);
    let mut answer = (0, Value::Null);
    let made = elements_while(&fleet, &[0, 1, 2], "J", "K1", 600, || {
        std::thread::sleep(Duration::from_millis(200));
        fleet.start(3);
        answer = fleet.add_node(1, 3);
    });
    assert_eq!(answer.0, 204, "{}", answer.1);
    fleet.members(4);
    made.check(&fleet, "J", "K1");
}

/// Hazard: a node removed while elements are made and written through the
/// others; once it has stopped the rest agree.
#[test]
fn a_node_removed_while_elements_are_made_and_written() {
    let fleet = Fleet::new(4, 3);
    fleet.model(4, 3, 10);
    let mut answer = (0, Value::Null);
    let made = elements_while(&fleet, &[0, 1, 2], "J", "K1", 600, || {
        std::thread::sleep(Duration::from_millis(200));
        answer = fleet.n(1).call("POST", "/saltydb.RemoveNode", Some(json!({ "Id": "d" })));
    });
    assert_eq!(answer.0, 204, "{}", answer.1);
    fleet.stop(3);
    fleet.members(3);
    made.check(&fleet, "J", "K1");
}

/// Hazard: the cluster rebalanced (cubes moved) while elements are made
/// and written through every node.
#[test]
fn rebalancing_while_elements_are_made_and_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 300);
    let updates: Vec<Value> =
        (0..300).map(|s| json!({ "Tuple@odata.bind": tuple(&format!("R{s}"), "Units"), "Value": s + 1 })).collect();
    soon(&fleet.n(0), "POST", concat!("/Cubes('K0')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    let mut answer = (0, Value::Null);
    let made = elements_while(&fleet, &[0, 1, 2], "J", "K1", 600, || {
        std::thread::sleep(Duration::from_millis(100));
        answer = fleet.n(2).call("POST", "/saltydb.Rebalance", Some(json!({ "Apply": true })));
    });
    assert!((200..300).contains(&answer.0) || answer.0 == 503, "Rebalance: {} {}", answer.0, answer.1);
    made.check(&fleet, "J", "K1");
    fleet.agree(&["K0", "K2"]);
    fleet.all_own("K0", "R299", "Units", 300.0);
}

/// Hazard: a node restarted again and again while runs that change the
/// model and write three shards go on through the others.
#[test]
fn a_node_restarted_again_and_again_under_runs_that_change_the_model() {
    let fleet = Fleet::new(3, 3);
    insert_fleet(&fleet);
    let told = inserts_while(&fleet, &[0, 1], 300, || {
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(250));
            fleet.stop(2);
            fleet.start(2);
        }
    });
    assert!(
        told.iter().filter(|t| t.1 == Told::Made).count() > 5,
        "few runs completed: {:?}",
        told.iter().map(|t| (t.0, t.1, t.2.to_string().chars().take(160).collect::<String>())).collect::<Vec<_>>()
    );
    insert_and_write_whole(&fleet, &told);
    fleet.agree(&["K0", "K1", "K2"]);
}

// ===========================================================================
// More of both parts
// ===========================================================================

/// Hazard: a cube deleted through one node while the other nodes write it
/// (writes that reach its shard after the catalog dropped it): no node
/// keeps the cube or any of its cells, and a cube made again under the name
/// starts empty everywhere.
#[test]
fn a_cube_deleted_while_written_through_the_other_nodes() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 300);
    let stop = AtomicBool::new(false);
    let (a, b, c) = (fleet.n(0), fleet.n(1), fleet.n(2));
    std::thread::scope(|sc| {
        for (w, n) in [&b, &c].into_iter().enumerate() {
            let stop = &stop;
            sc.spawn(move || {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) && i < 300 {
                    let _ = n.write("K2", &format!("R{i}"), "Sales", (w + 1) as f64);
                    i += 1;
                }
            });
        }
        std::thread::sleep(Duration::from_millis(150));
        soon_delete(&a, "/Cubes('K2')");
        std::thread::sleep(Duration::from_millis(200));
        stop.store(true, Ordering::Relaxed);
    });
    fleet.cube_there("K2", false);
    soon(&a, "POST", "/Cubes", cube("K2"));
    fleet.cube_there("K2", true);
    fleet.agree(&["K2"]);
    for n in fleet.up() {
        if holds(&n, "K2") {
            assert_eq!(cells_print(&n, "K2").unwrap().len(), 0, "cells of the deleted cube on {}", IDS[n.me]);
        }
    }
}

/// Hazard: a text rule built from an attribute and a number of a cube held
/// by another node (`ATTRS`, `STR`, `SUBST`, `UPPER`), the
/// attribute changed through a third node: every node answers the text as
/// the attribute now is.
#[test]
fn a_text_rule_over_an_attribute_changed_through_another_node() {
    let fleet = single_copies(1, 6);
    let a = fleet.n(0);
    soon(&a, "POST", M_ELEMENTS, json!({ "Name": "Memo", "Type": "String" }));
    soon(&a, "POST", ATTRIBUTES, json!({ "Name": "Zone", "Type": "String" }));
    soon(
        &a,
        "PATCH",
        "/Cubes('K0')",
        json!({ "Rules": "['Memo'] = S: UPPER(SUBST(ATTRS('Region', !Region, 'Zone'), 1, 3)) | '/' | STR(['Sales'] * 2, 1, 0);\n" }),
    );
    soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R2", "Sales", json!(4)));
    drop(a);
    for (round, zone) in ["northern", "southern", "ea", "western"].into_iter().enumerate() {
        let n = fleet.n((round + 1) % 3);
        soon(&n, "POST", ATTRIBUTE_CUBE, attribute("R2", "Zone", json!(zone)));
        let want = format!("{}/8", zone[..zone.len().min(3)].to_uppercase());
        let got = read_soon(&n, &q("K0", "R2", "Memo"));
        assert_eq!(got, vec![json!(want)], "the text through the node that set {zone}");
        all_answer(&fleet, &q("K0", "R2", "Memo"), &[json!(want)]);
    }
}

/// Hazard: a rule that reads its leaf's parent total (`ELPAR`) on a cube
/// held by one node, while the leaf is moved to another parent through the
/// other nodes: every node answers the new parent's total.
#[test]
fn a_rule_reading_the_parent_total_follows_the_leaf_to_another_parent() {
    let fleet = single_copies(1, 6);
    let a = fleet.n(0);
    for t in ["North", "South"] {
        soon(&a, "POST", ELEMENTS, json!({ "Name": t, "Type": "Consolidated" }));
    }
    soon(&a, "POST", EDGES, edge("North", "R0", 1.0));
    soon(&a, "POST", EDGES, edge("North", "R1", 1.0));
    soon(&a, "POST", EDGES, edge("South", "R2", 1.0));
    for (r, v) in [("R0", 1), ("R1", 2), ("R2", 40)] {
        soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update(r, "Sales", json!(v)));
    }
    // R0's parents are Total and North: the second one is asked for.
    soon(
        &a,
        "PATCH",
        "/Cubes('K0')",
        json!({ "Rules": "['Units'] = N: IF(ELPARN('Region', !Region) > 1, DB('K0', ELPAR('Region', !Region, 2), 'Sales'), 0);\n" }),
    );
    drop(a);
    all_answer(&fleet, &q("K0", "R0", "Units"), &[num(3.0)]);
    let n = fleet.n(1);
    soon_delete(&n, &edge_path("North", "R0"));
    soon(&n, "POST", EDGES, edge("South", "R0", 1.0));
    let got = read_soon(&n, &q("K0", "R0", "Units"));
    assert!(same(&got[0], &num(41.0)), "R0 under South through the node that moved it: {got:?}");
    all_answer(&fleet, &q("K0", "R0", "Units"), &[num(41.0)]);
    let n = fleet.n(2);
    soon_delete(&n, &edge_path("South", "R0"));
    all_answer(&fleet, &q("K0", "R0", "Units"), &[Value::Null]);
}

/// Hazard: a run empties a dimension (`DimensionDeleteAllElements`) used by
/// a cube on one shard and fills it again in another order, while a cube
/// of another shard is written: the emptied cube's cells are gone on every
/// copy (none moved onto the new elements), the other cube keeps its writes.
#[test]
fn a_dimension_emptied_and_filled_again_by_a_run_while_another_cube_is_written() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    let a = fleet.n(0);
    soon(&a, "POST", "/Dimensions", dim("Bay", &["d0", "d1", "d2"]));
    soon(
        &a,
        "POST",
        "/Cubes",
        json!({ "Name": "Bays", "Dimensions@odata.bind": ["Dimensions('Region')", "Dimensions('Bay')"] }),
    );
    for b in ["d0", "d1", "d2"] {
        let cell = json!({ "Cells": [{ "Tuple@odata.bind": ["Dimensions('Region')/Hierarchies('Region')/Elements('R0')",
            format!("Dimensions('Bay')/Hierarchies('Bay')/Elements('{b}')")] }], "Value": 9 });
        soon(&a, "POST", concat!("/Cubes('Bays')/", schema_alias!(), ".Update"), cell);
    }
    drop(a);
    fleet.process(
        "Refill",
        &[],
        "DimensionDeleteAllElements('Bay');\nDimensionElementInsertDirect('Bay', '', 'd2', 'N');\nDimensionElementInsertDirect('Bay', '', 'd0', 'N');\nCellPutN(5, 'Bays', 'R1', 'd0');",
    );
    fleet.settle();
    changes_under_writers(&fleet, "K1", 1, &["Bays"], |_, n| n.run_ok("Refill", &[]));
    for n in fleet.up() {
        if holds(&n, "Bays") {
            let cells = cells_print(&n, "Bays").unwrap();
            assert_eq!(
                cells.into_iter().collect::<Vec<_>>(),
                vec![("R1/d0".to_string(), "Number(5.0)".to_string())],
                "{}",
                IDS[n.me]
            );
        }
    }
}

/// Hazard: a cube that a rule of another node's cube reads (`DB`) deleted
/// and made again: the rule reads the new cube (empty, then its writes) on
/// every node, nothing of the old one.
#[test]
fn a_rule_over_a_cube_that_is_deleted_and_made_again() {
    let fleet = single_copies(2, 6);
    let a = fleet.n(0);
    soon(&a, "PATCH", "/Cubes('K1')", json!({ "Rules": "['Units'] = N: DB('K0', !Region, 'Sales') + 1;\n" }));
    soon(&a, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R3", "Sales", json!(10)));
    drop(a);
    all_answer(&fleet, &q("K1", "R3", "Units"), &[num(11.0)]);
    let b = fleet.n(1);
    soon_delete(&b, "/Cubes('K0')");
    soon(&b, "POST", "/Cubes", cube("K0"));
    all_answer(&fleet, &q("K1", "R3", "Units"), &[num(1.0)]);
    let c = fleet.n(2);
    soon(&c, "POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R3", "Sales", json!(4)));
    all_answer(&fleet, &q("K1", "R3", "Units"), &[num(5.0)]);
    fleet.agree(&["K0", "K1"]);
}

/// Hazard: a cube deleted and made again again and again through the
/// followers while the catalog's leader is killed, with writes after each
/// make: the nodes agree on the cube's cells, and none of an instance
/// before the last delete answered made is there.
#[test]
fn a_cube_made_again_and_again_while_the_catalog_leader_is_killed() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 40);
    let cat = fleet.leader(None);
    let via = fleet.others(cat);
    let last = std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            let mut last_whole = None;
            for round in 0..20 {
                let n = fleet.n(via[round % 2]);
                let deleted = (200..300).contains(&n.call("DELETE", "/Cubes('K2')", None).0);
                let made = (200..300).contains(&n.call("POST", "/Cubes", Some(cube("K2"))).0);
                let written = (200..300).contains(&n.write("K2", &format!("R{round}"), "Sales", (round + 1) as f64).0);
                if deleted && made && written {
                    last_whole = Some(round);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            last_whole
        });
        std::thread::sleep(Duration::from_millis(250));
        fleet.crash(cat);
        h.join().unwrap()
    });
    fleet.start(cat);
    fleet.settle();
    // (The cube may be missing if the last round's delete went through
    // and its make did not.)
    if fleet.n(0).db().model().cube("K2").is_err() {
        soon(&fleet.n(0), "POST", "/Cubes", cube("K2"));
    }
    fleet.agree(&["K2"]);
    if let Some(last) = last {
        for n in fleet.up() {
            if holds(&n, "K2") {
                let old: Vec<String> = cells_print(&n, "K2")
                    .unwrap()
                    .into_keys()
                    .filter(|c| {
                        c.strip_prefix('R')
                            .and_then(|r| r.split('/').next()?.parse::<usize>().ok())
                            .is_some_and(|r| r < last)
                    })
                    .collect();
                assert!(old.is_empty(), "cells of the cube before round {last} on {}: {old:?}", IDS[n.me]);
            }
        }
    }
}

/// Hazard: a sandbox's cells (catalog state) over a cube that is deleted
/// and made again (shard state): no node shows the old sandbox cells over
/// the new cube.
#[test]
fn a_sandbox_over_a_cube_that_is_deleted_and_made_again() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 10);
    let a = fleet.n(0);
    soon(&a, "POST", "/Sandboxes", json!({ "Name": "Plan" }));
    soon(&a, "POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("R2", "Sales", json!(3)));
    soon(
        &a,
        "POST",
        concat!("/Cubes('K1')/", schema_alias!(), ".Update?!sandbox=Plan"),
        update("R2", "Sales", json!(7)),
    );
    let through = |n: &Node, sandbox: &str| -> Option<Value> {
        let (s, v) = n.call(
            "POST",
            &format!("/ExecuteMDX?$expand=Cells($select=Value){sandbox}"),
            Some(json!({ "MDX": q("K1", "R2", "Sales") })),
        );
        (s == 201).then(|| v["Cells"][0]["Value"].clone())
    };
    for n in fleet.up() {
        wait_until("the sandbox cell", || through(&n, "&!sandbox=Plan").is_some_and(|v| same(&v, &json!(7))));
    }
    let b = fleet.n(1);
    soon_delete(&b, "/Cubes('K1')");
    soon(&b, "POST", "/Cubes", cube("K1"));
    for n in fleet.up() {
        wait_until("the new cube through the sandbox", || {
            through(&n, "&!sandbox=Plan").is_some_and(|v| same_or_empty(&v, &Value::Null))
                && through(&n, "").is_some_and(|v| same_or_empty(&v, &Value::Null))
        });
        for _ in 0..3 {
            let v = through(&n, "&!sandbox=Plan");
            assert!(
                v.as_ref().is_some_and(|v| same_or_empty(v, &Value::Null)),
                "the old sandbox cell on {}: {v:?}",
                IDS[n.me]
            );
        }
    }
    fleet.agree(&["K1"]);
}

/// Hazard: a hierarchy queried through every node while it is destroyed
/// through another and made again with other members: no node answers a
/// total of the hierarchy as it was once the destroy is everywhere.
#[test]
fn a_hierarchy_destroyed_and_made_again_with_other_members() {
    let fleet = single_copies(1, 6);
    let a = fleet.n(0);
    for r in 0..4 {
        soon(
            &a,
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update(&format!("R{r}"), "Sales", json!(1 << r)),
        );
    }
    let make = |n: &Node, kids: &[&str]| {
        let mut elements: Vec<Value> = kids.iter().map(|k| json!({ "Name": k })).collect();
        elements.push(json!({ "Name": "Group", "Type": "Consolidated" }));
        let edges: Vec<Value> = kids.iter().map(|k| json!({ "ParentName": "Group", "ComponentName": k })).collect();
        soon(
            n,
            "POST",
            "/Dimensions('Region')/Hierarchies",
            json!({ "Name": "Alt", "Elements": elements, "Edges": edges }),
        );
    };
    make(&a, &["R0", "R1"]);
    let hq = "SELECT {[Region].[Alt].[Group]} ON 0 FROM [K0] WHERE ([Measure].[Measure].[Sales])";
    all_answer(&fleet, hq, &[num(3.0)]);
    let b = fleet.n(1);
    soon_delete(&b, "/Dimensions('Region')/Hierarchies('Alt')");
    make(&b, &["R2", "R3"]);
    let got = read_soon(&b, hq);
    assert!(same(&got[0], &num(12.0)), "the new hierarchy through the node that made it: {got:?}");
    all_answer(&fleet, hq, &[num(12.0)]);
    fleet.agree(&["K0"]);
}

/// Regression: a request naming what a node's catalog does not hold yet
/// (an element made a moment before through the leader of the catalog), or
/// naming as new what it still holds (a view, a process deleted so), while
/// the leader's replication to that node is held back. The node answered
/// 400 "Could not find element" to an edge, 409 to the view and 400 to the
/// process at once: only a 404 was answered again once its catalog had come
/// as far as the leader's. Now each is taken once the replication is let go
/// (a moment after the request came).
#[test]
fn a_request_through_a_node_held_behind_is_answered_once_its_catalog_caught_up() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 4);
    let cat = fleet.leader(None);
    let lag = fleet.others(cat)[0];
    let (a, l) = (fleet.n(cat), fleet.n(lag));
    let view = |r: usize| json!({ "@odata.type": concat!(type_namespace!(), ".MDXView"), "Name": "Look", "MDX": q("K0", &format!("R{r}"), "Sales") });
    let process = |k: usize| json!({ "Name": "Spare", "PrologProcedure": format!("x = {k};") });
    soon(&a, "POST", "/Cubes('K0')/Views", view(0));
    soon(&a, "POST", "/Processes", process(0));
    fleet.settle();
    // The change through the leader with its replication to `lag` held,
    // then the request through `lag`, the replication let go 150 ms after
    // the request was sent (well inside the wait for the catalog).
    let behind = |change: &dyn Fn(), held: &dyn Fn(&Node) -> bool, method: &str, path: &str, body: Value| {
        fleet.net.stall[cat][lag].store(true, Ordering::SeqCst);
        change();
        assert!(held(&l), "{} holds the change already", IDS[lag]);
        let (s, v) = std::thread::scope(|sc| {
            sc.spawn(|| {
                std::thread::sleep(Duration::from_millis(150));
                fleet.net.stall[cat][lag].store(false, Ordering::SeqCst);
            });
            l.call(method, path, Some(body))
        });
        assert!((200..300).contains(&s), "{method} {path} through {} held behind: {s} {v}", IDS[lag]);
        fleet.settle();
    };
    behind(
        &|| {
            a.ok("POST", ELEMENTS, elem("Fresh"));
        },
        &|n| n.db().model().dimension("Region").unwrap().lookup("Region", "Fresh").is_err(),
        "POST",
        EDGES,
        edge("Total", "Fresh", 1.0),
    );
    behind(
        &|| {
            let (s, v) = a.call("DELETE", "/Cubes('K0')/Views('Look')", None);
            assert_eq!(s, 204, "{v}");
        },
        &|n| n.call("GET", "/Cubes('K0')/Views('Look')", None).0 == 200,
        "POST",
        "/Cubes('K0')/Views",
        view(1),
    );
    behind(
        &|| {
            let (s, v) = a.call("DELETE", "/Processes('Spare')", None);
            assert_eq!(s, 204, "{v}");
        },
        &|n| n.db().model().process("Spare").is_ok(),
        "POST",
        "/Processes",
        process(1),
    );
    fleet.agree(&["K0"]);
}
