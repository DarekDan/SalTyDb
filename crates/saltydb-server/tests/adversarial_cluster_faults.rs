//! Adversarial tests of clusters, part A: data loss, faults and crashes.
//!
//! Nodes run in one process, as in `adversarial_cluster.rs`, but every
//! node's peer address is a small relay of this file's own, in front of
//! the port the node listens on. The relay reads the first frame of each
//! connection (the greeting, which names the connecting node) and so
//! knows the link a connection belongs to: links are cut (connections
//! closed and refused), cut in one direction only (the requests of one
//! node to another), or stalled (held open, nothing passing), while the
//! nodes themselves know nothing of it.
//!
//! A crash is a node cut off from every other, its data folder copied as
//! it is (what a killed process leaves: `SyncMode::Never` hands every
//! record to the operating system before a write is acknowledged), the
//! node stopped and its folder replaced by the copy.
//!
//! What clients were told is kept in a ledger: a write answered 2xx must
//! be there afterwards on every node, one answered `503 not sent: ...`
//! must not be, one answered `503` otherwise may or may not be (and the
//! nodes agree which), and nothing else is an answer to a well-formed
//! write while nodes fail.

use saltydb_server::schema_alias;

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
use saltydb_core::{CellValue, CellWrite};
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

// ---------------------------------------------------------------------------
// Acknowledged writes survive
// ---------------------------------------------------------------------------

/// The harness itself: writes land where the ledger expects them, a cut
/// link passes nothing and a mended one passes again.
#[test]
fn the_relay_cuts_and_mends_links() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 30);
    let mut ledger = Ledger::default();
    ledger.fill(&fleet, &[0, 1, 2], "K0", 0..6);
    ledger.check(&fleet, "K0");
    // c cut off: what is written meanwhile does not reach its own copy.
    fleet.isolate(2);
    ledger.fill_again(&fleet, &[0, 1], "K0", 6..10);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(fleet.n(2).own("K0", "R9", "Sales"), 0.0, "a write crossed a cut link");
    fleet.rejoin(2);
    ledger.check(&fleet, "K0");
}

/// A write is acknowledged and the node that led its shard is stopped at
/// once (twice over, whichever node leads): the others read it, and so
/// does the stopped node when it is back.
#[test]
fn a_leader_stopped_right_after_its_ack_loses_nothing() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 40);
    let shard = fleet.shard("K0");
    let mut ledger = Ledger::default();
    for round in 0..2 {
        let leader = fleet.leader(Some(shard));
        ledger.fill(&fleet, &[leader], "K0", round * 10..round * 10 + 5);
        fleet.stop(leader);
        // (Read through the others, which had the write before the ack or
        // the ack was a lie.)
        ledger.check(&fleet, "K0");
        ledger.fill_again(&fleet, &fleet.others(leader), "K0", round * 10 + 5..round * 10 + 8);
        fleet.start(leader);
        ledger.check(&fleet, "K0");
        fleet.settle();
    }
}

/// The leader dies as a killed process does right after it acknowledged
/// writes: the others have them, and the node, started from what the
/// process left, ends with the same cells as the others (those written
/// while it was down included).
#[test]
fn a_leader_killed_right_after_its_ack_loses_nothing() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 40);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    let mut ledger = Ledger::default();
    ledger.fill(&fleet, &[leader], "K0", 0..8);
    fleet.crash(leader);
    ledger.check(&fleet, "K0");
    ledger.fill_again(&fleet, &fleet.others(leader), "K0", 8..14);
    fleet.start(leader);
    ledger.check(&fleet, "K0");
}

/// Every node is killed at the same moment, right after writes were
/// acknowledged through each of them (no log synced: a killed process
/// loses nothing that was handed to the operating system): started again,
/// every node has every write.
#[test]
fn every_node_killed_at_once_keeps_what_was_acknowledged() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 60);
    let mut ledgers = [Ledger::default(), Ledger::default(), Ledger::default()];
    for (k, ledger) in ledgers.iter_mut().enumerate() {
        ledger.fill(&fleet, &[0, 1, 2], &format!("K{k}"), 0..20);
    }
    fleet.crash_all();
    for i in 0..3 {
        fleet.start(i);
    }
    for (k, ledger) in ledgers.iter().enumerate() {
        ledger.check(&fleet, &format!("K{k}"));
    }
    // And the cluster goes on from there.
    ledgers[0].fill_again(&fleet, &[2, 1, 0], "K0", 20..26);
    ledgers[0].check(&fleet, "K0");
}

/// The same with every write synced before it is acknowledged, a model
/// change and a counter among the writes: all of it is there after every
/// node was killed at once, the counter exactly.
#[test]
fn every_node_killed_at_once_with_synced_logs() {
    let mut fleet = Fleet::new(3, 3);
    fleet.sync = SyncMode::Always;
    fleet.model(3, 2, 30);
    let mut ledger = Ledger::default();
    ledger.fill(&fleet, &[0, 1, 2], "K1", 0..12);
    for i in 0..9 {
        assert_eq!(fleet.n(i % 3).run("Bump", json!([{ "Name": "pCube", "Value": "K1" }])), Told::Made);
    }
    fleet.n(1).ok("POST", "/Dimensions", dim("Depot", &["North", "South"]));
    fleet.crash_all();
    for i in [2, 0, 1] {
        fleet.start(i);
    }
    ledger.check(&fleet, "K1");
    fleet.all_own("K1", "R0", "Units", 9.0);
    for n in fleet.up() {
        wait_until("the dimension made before the crash", || n.call("GET", "/Dimensions('Depot')", None).0 == 200);
    }
}

/// A whole cluster stopped and started in each order of its nodes (the
/// node that bootstrapped the catalog first, in the middle and last),
/// with writes between the rounds: every round starts with everything
/// the rounds before wrote.
#[test]
fn a_cluster_stopped_and_started_in_every_order() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 2, 80);
    let mut ledger = Ledger::default();
    let orders = [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]];
    for (round, order) in orders.iter().enumerate() {
        ledger.fill_again(&fleet, order, "K1", round * 6..round * 6 + 6);
        fleet.stop_all();
        for i in order {
            fleet.start(*i);
        }
        ledger.check(&fleet, "K1");
    }
}

/// The nodes stop one after another while writes go on through those
/// left (the last write of each round is acknowledged by a bare
/// majority), and start in the opposite order: a node that missed the
/// last writes is started first and must not serve, or lead with, less
/// than was acknowledged.
#[test]
fn nodes_stopped_one_by_one_and_started_stalest_first() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 60);
    let mut ledger = Ledger::default();
    for (round, order) in [[0, 1, 2], [2, 0, 1], [1, 2, 0]].iter().enumerate() {
        let base = round * 12;
        ledger.fill_again(&fleet, order, "K0", base..base + 4);
        fleet.stop(order[0]);
        // Written with two nodes: the stopped one has none of these.
        ledger.fill_again(&fleet, &order[1..], "K0", base + 4..base + 8);
        fleet.stop(order[1]);
        fleet.stop(order[2]);
        // The stalest node first.
        for i in order {
            fleet.start(*i);
        }
        ledger.check(&fleet, "K0");
    }
}

/// A follower is stopped and started again and again while processes on
/// the other two nodes add one to a counter: the counter is exact (every
/// run on a living node completes), on every node's own copy.
#[test]
fn a_follower_flapping_under_increments_counts_each_once() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 10);
    let shard = fleet.shard("K0");
    let (cat, lead) = (fleet.leader(None), fleet.leader(Some(shard)));
    let follower = (0..3).find(|i| *i != cat && *i != lead).unwrap();
    let via = fleet.others(follower);
    let counted = bumps(&fleet, &via, "K0", "R3", 300, || {
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(250));
            fleet.stop(follower);
            fleet.start(follower);
        }
    });
    check_bumps(&fleet, "K0", "R3", counted);
}

/// A follower's data folder is lost while it is down (a disk replaced):
/// started empty under its old name, it is filled again by the leaders
/// and then holds what the others hold, so that the cluster survives the
/// loss of another node afterwards.
#[test]
fn a_follower_that_lost_its_folder_is_filled_again() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 2, 40);
    let mut ledger = Ledger::default();
    ledger.fill(&fleet, &[0, 1, 2], "K0", 0..10);
    // (A node that leads nothing, so that no group loses its leader.)
    let leaders: Vec<usize> = [None, Some(0), Some(1), Some(2)].iter().map(|g| fleet.leader(*g)).collect();
    let Some(lost) = (0..3).rev().find(|i| !leaders.contains(i)) else {
        // Every node leads something: the last node then.
        return a_lost_folder(&fleet, 2, ledger);
    };
    a_lost_folder(&fleet, lost, ledger);
}

fn a_lost_folder(fleet: &Fleet, lost: usize, mut ledger: Ledger) {
    fleet.stop(lost);
    ledger.fill_again(fleet, &fleet.others(lost), "K0", 10..16);
    fleet.wipe(lost);
    let back = fleet.start(lost);
    ledger.check(fleet, "K0");
    assert!(back.call("GET", "/Processes('Bump')", None).0 == 200, "the catalog was not filled again");
    // Another node stops: the refilled one is half of what is left.
    let other = fleet.others(lost)[0];
    fleet.stop(other);
    ledger.fill_again(fleet, &fleet.others(other), "K0", 16..20);
    ledger.check(fleet, "K0");
}

/// The node that bootstrapped the catalog and the first shard loses its
/// data folder while down. Started empty it finds itself named as the
/// node that sets the groups up; it must join what the others have, not
/// set up groups of its own over it.
#[test]
fn the_bootstrap_node_that_lost_its_folder_joins_what_the_others_have() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 2, 40);
    let mut ledger = Ledger::default();
    ledger.fill(&fleet, &[0, 1, 2], "K0", 0..10);
    fleet.stop(0);
    ledger.fill_again(&fleet, &[1, 2], "K0", 10..14);
    fleet.wipe(0);
    let a = fleet.start(0);
    ledger.check(&fleet, "K0");
    wait_until("the catalog on the node that lost it", || a.call("GET", "/Cubes('K1')", None).0 == 200);
    ledger.fill_again(&fleet, &[0, 1, 2], "K0", 14..20);
    ledger.check(&fleet, "K0");
    fleet.settle();
}

/// A node that was down for a stretch of acknowledged writes comes back
/// just as one of the two nodes that have them stops: with the third it
/// is a majority, and whichever of them leads, nothing acknowledged is
/// missing and the stale node serves none of its old values.
#[test]
fn a_node_that_was_behind_cannot_lead_the_writes_away() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 60);
    let mut ledger = Ledger::default();
    ledger.fill(&fleet, &[0, 1, 2], "K0", 0..5);
    fleet.stop(2);
    // R0 to R4 again (new values would need another ledger: leaves 5..).
    ledger.fill_again(&fleet, &[0, 1], "K0", 5..25);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    // The stale node starts with its links to the leader cut, so that it
    // hears of nothing it missed, and the leader stops.
    fleet.cut(2, leader);
    fleet.start(2);
    fleet.stop(leader);
    fleet.mend_all();
    ledger.check(&fleet, "K0");
    ledger.fill_again(&fleet, &fleet.others(leader), "K0", 25..30);
    fleet.start(leader);
    ledger.check(&fleet, "K0");
}

/// One node alone of three, the one that missed the last writes: it
/// cannot know what it missed, and answers neither writes nor reads with
/// a 2xx (its old values would be wrong ones); with a second node back,
/// everything acknowledged is read.
#[test]
fn a_stale_node_alone_serves_nothing() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 30);
    fleet.n(0).ok("POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R0", "Units", json!(1)));
    fleet.all_own("K0", "R0", "Units", 1.0);
    fleet.stop(2);
    fleet.n(0).ok_again("POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R0", "Units", json!(2)));
    fleet.stop(0);
    fleet.stop(1);
    let c = fleet.start(2);
    let began = Instant::now();
    std::thread::scope(|sc| {
        let c = &c;
        sc.spawn(move || {
            let (s, v) = c.call(
                "POST",
                "/ExecuteMDX?$expand=Cells($select=Value)",
                Some(json!({ "MDX": cell_q("K0", "R0", "Units") })),
            );
            assert_eq!(s, 503, "a node alone answered a read: {v}");
        });
        sc.spawn(move || {
            let (s, v) = c.write("K0", "R1", "Units", 5.0);
            assert_eq!(s, 503, "a node alone took a write: {v}");
        });
    });
    assert!(began.elapsed() < Duration::from_secs(25), "answers of a node alone took {:?}", began.elapsed());
    fleet.start(1);
    fleet.all_read("K0", "R0", "Units", json!(2));
    // The refused write: made or not, the nodes agree, and it was not
    // answered as made.
    let own: Vec<f64> = fleet.up().iter().map(|n| n.own("K0", "R1", "Units")).collect();
    assert!(own[0] == own[1], "the nodes differ on a write that was refused: {own:?}");
}

/// Each write is acknowledged by a different pair of nodes (one node
/// down at a time, in turn, the leader included): at the end every node
/// has all of them.
#[test]
fn writes_acknowledged_by_changing_pairs_of_nodes() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 60);
    let mut ledger = Ledger::default();
    for round in 0..4 {
        let down = round % 3;
        fleet.stop(down);
        ledger.fill_again(&fleet, &fleet.others(down), "K0", round * 6..round * 6 + 6);
        fleet.start(down);
        // (The node is back and knows its leaders before the next stops:
        // two nodes down at once is another test.)
        wait_until("the restarted node to catch up", || {
            fleet.n(down).own("K0", &format!("R{}", round * 6 + 5), "Sales") == (round * 6 + 6) as f64
        });
    }
    ledger.check(&fleet, "K0");
}

/// A text, a number and a model change are acknowledged through the
/// leader, which stops at once: the others have all three.
#[test]
fn a_text_and_a_model_change_survive_their_leader() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 10);
    let a = fleet.n(0);
    a.ok(
        "POST",
        "/Dimensions",
        json!({ "Name": "Field", "Hierarchies": [{ "Name": "Field", "Elements": [{ "Name": "Amount" }, { "Name": "Remark", "Type": "String" }] }] }),
    );
    a.ok(
        "POST",
        "/Cubes",
        json!({ "Name": "Notes", "Dimensions@odata.bind": ["Dimensions('Region')", "Dimensions('Field')"] }),
    );
    fleet.settle();
    let leader = fleet.leader(Some(fleet.shard("Notes")));
    let cat = fleet.leader(None);
    let cell = |f: &str| {
        json!([
            "Dimensions('Region')/Hierarchies('Region')/Elements('R1')".to_string(),
            format!("Dimensions('Field')/Hierarchies('Field')/Elements('{f}')")
        ])
    };
    let n = fleet.n(leader);
    n.ok(
        "POST",
        concat!("/Cubes('Notes')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple@odata.bind": cell("Remark") }], "Value": "late delivery" }),
    );
    n.ok(
        "POST",
        concat!("/Cubes('Notes')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple@odata.bind": cell("Amount") }], "Value": 12.5 }),
    );
    fleet.n(cat).ok("POST", "/Dimensions('Region')/Hierarchies('Region')/Elements", json!({ "Name": "Annex" }));
    drop(n);
    fleet.stop(leader);
    if cat != leader {
        fleet.stop(cat);
        fleet.start(leader);
    }
    let q =
        "SELECT {[Field].[Field].[Remark], [Field].[Field].[Amount]} ON 0 FROM [Notes] WHERE ([Region].[Region].[R1])";
    for n in fleet.up() {
        wait_until("the text, the number and the element", || {
            n.try_mdx(q) == Some(vec![json!("late delivery"), json!(12.5)])
                && n.call("GET", "/Dimensions('Region')/Hierarchies('Region')/Elements('Annex')", None).0 == 200
        });
    }
}

// ---------------------------------------------------------------------------
// Writes while leaders change
// ---------------------------------------------------------------------------

/// Clients write through the two followers, each write to a cell of its
/// own, while the leader of the cube's shard stops: every acknowledged
/// write is there, none answered "not sent" is, every answer is a 2xx or
/// a 503, and the old leader, back, holds the same cells.
#[test]
fn writes_through_followers_while_the_leader_stops() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 900);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    let ledger = storm(&fleet, &fleet.others(leader), "K0", 0, 1500, || {
        std::thread::sleep(Duration::from_millis(300));
        fleet.stop(leader);
    });
    assert!(ledger.made.len() > 20, "few writes were made: {}", ledger.made.len());
    ledger.check(&fleet, "K0");
    fleet.start(leader);
    ledger.check(&fleet, "K0");
}

/// Processes on the two followers add one to a counter while the node
/// that leads the counter's shard stops: the counter ends no lower than
/// the runs that said they completed and no higher than those plus the
/// runs that did not say (none counted twice), on every node's copy, the
/// old leader's included once it is back.
#[test]
fn increments_while_the_leader_stops_are_counted_once() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 10);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    let counted = bumps(&fleet, &fleet.others(leader), "K0", "R5", 1500, || {
        std::thread::sleep(Duration::from_millis(300));
        fleet.stop(leader);
    });
    check_bumps(&fleet, "K0", "R5", counted);
    fleet.start(leader);
    check_bumps(&fleet, "K0", "R5", counted);
}

/// The leader is killed in the middle of writes and its process started
/// again at once from what it left, while the writers go on: nothing
/// acknowledged is lost on any node, the restarted one included.
#[test]
fn the_leader_killed_and_restarted_under_writers() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 900);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    let ledger = storm(&fleet, &fleet.others(leader), "K0", 0, 1200, || {
        std::thread::sleep(Duration::from_millis(300));
        fleet.crash(leader);
        fleet.start(leader);
    });
    assert!(ledger.made.len() > 20, "few writes were made: {}", ledger.made.len());
    ledger.check(&fleet, "K0");
}

/// Three leader changes in a row (whichever node leads the shard is cut
/// off for a while, then let back) under writers on every node, the cut
/// off ones included: every acknowledged write is on every node, none
/// that was "not sent" is.
#[test]
fn leaders_cut_off_one_after_another_under_writers() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 1500);
    let shard = fleet.shard("K0");
    let ledger = storm(&fleet, &[0, 1, 2], "K0", 0, 1000, || {
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(300));
            let leader = fleet.leader(Some(shard));
            fleet.isolate(leader);
            // (Until the two others have a leader of their own.)
            wait_until("a leader among the others", || {
                fleet.others(leader).iter().any(|o| fleet.n(*o).leads(Some(shard)))
            });
            fleet.rejoin(leader);
        }
    });
    assert!(ledger.made.len() > 20, "few writes were made: {}", ledger.made.len());
    ledger.check(&fleet, "K0");
}

/// Requests that write five cells each (`<alias>.UpdateCells`) while the
/// leader stops: of every request all five cells are there or none, on
/// each node's own copy; all five of an acknowledged one.
#[test]
fn many_cell_writes_while_the_leader_stops_are_whole() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 1000);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    let via: Vec<Arc<Node>> = fleet.others(leader).iter().map(|i| fleet.n(*i)).collect();
    let stop = AtomicBool::new(false);
    let mut ledger = Ledger::default();
    let mut groups = 0;
    std::thread::scope(|sc| {
        let hs: Vec<_> = via
            .iter()
            .enumerate()
            .map(|(w, n)| {
                let stop = &stop;
                sc.spawn(move || {
                    let (mut ledger, mut g) = (Ledger::default(), w);
                    while !stop.load(Ordering::Relaxed) && g < 200 {
                        let updates: Vec<Value> = (g * 5..g * 5 + 5)
                            .map(|s| json!({ "Tuple@odata.bind": tuple(&format!("R{s}"), "Sales"), "Value": s + 1 }))
                            .collect();
                        let (s, b) = n.call(
                            "POST",
                            concat!("/Cubes('K0')/", schema_alias!(), ".UpdateCells"),
                            Some(json!({ "Updates": updates })),
                        );
                        for slot in g * 5..g * 5 + 5 {
                            ledger.note(slot, s, &b);
                        }
                        g += 2;
                        std::thread::sleep(Duration::from_millis(6));
                    }
                    (ledger, g)
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(300));
        fleet.stop(leader);
        std::thread::sleep(Duration::from_millis(1500));
        stop.store(true, Ordering::Relaxed);
        for h in hs {
            let (l, g) = h.join().unwrap();
            ledger.merge(l);
            groups = groups.max(g);
        }
    });
    drop(via);
    assert!(ledger.made.len() > 50, "few writes were made: {}", ledger.made.len());
    ledger.check(&fleet, "K0");
    fleet.start(leader);
    ledger.check(&fleet, "K0");
    for n in fleet.up() {
        for g in 0..groups.min(200) {
            let there: Vec<bool> = (g * 5..g * 5 + 5).map(|s| n.own("K0", &format!("R{s}"), "Sales") != 0.0).collect();
            assert!(
                there.iter().all(|t| *t == there[0]),
                "{}: a request's cells R{}.. are there in part: {there:?}",
                IDS[n.me],
                g * 5
            );
        }
    }
}

/// Dimensions are made through the followers while the leader of the
/// catalog stops: one answered 201 is on every node, whole; one answered
/// "not sent" is on none; of the others the nodes agree, and none is
/// there without its elements.
#[test]
fn model_changes_while_the_catalog_leader_stops() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 10);
    let leader = fleet.leader(None);
    let via: Vec<Arc<Node>> = fleet.others(leader).iter().map(|i| fleet.n(*i)).collect();
    let stop = AtomicBool::new(false);
    let mut answers: Vec<(String, u16, Value)> = Vec::new();
    std::thread::scope(|sc| {
        let hs: Vec<_> = via
            .iter()
            .enumerate()
            .map(|(w, n)| {
                let stop = &stop;
                sc.spawn(move || {
                    let mut answers = Vec::new();
                    let mut k = 0;
                    while !stop.load(Ordering::Relaxed) && k < 150 {
                        let name = format!("Depot{w}x{k}");
                        let (s, b) = n.call("POST", "/Dimensions", Some(dim(&name, &["Yard", "Dock", "Shed"])));
                        answers.push((name, s, b));
                        k += 1;
                        std::thread::sleep(Duration::from_millis(8));
                    }
                    answers
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(300));
        fleet.stop(leader);
        std::thread::sleep(Duration::from_millis(1500));
        stop.store(true, Ordering::Relaxed);
        for h in hs {
            answers.extend(h.join().unwrap());
        }
    });
    drop(via);
    fleet.start(leader);
    fleet.settle();
    assert!(answers.iter().filter(|a| a.1 == 201).count() > 10, "few dimensions were made");
    let up = fleet.up();
    for (name, s, b) in &answers {
        let t = told(*s, b);
        assert!(t != Told::Odd, "{name}: {s} {b}");
        // The elements each node has of it (None: no such dimension).
        let seen: Vec<Option<usize>> = up
            .iter()
            .map(|n| {
                let (s, v) =
                    n.call("GET", &format!("/Dimensions('{name}')/Hierarchies('{name}')/Elements?$select=Name"), None);
                (s == 200).then(|| v["value"].as_array().map_or(0, Vec::len))
            })
            .collect();
        assert!(seen.windows(2).all(|w| w[0] == w[1]), "{name} ({s}): the nodes differ: {seen:?}");
        match t {
            Told::Made => assert_eq!(seen[0], Some(4), "{name} was answered 201"),
            Told::NotSent => assert_eq!(seen[0], None, "{name} was answered \"not sent\""),
            _ => assert!(seen[0].is_none() || seen[0] == Some(4), "{name}: there in part: {seen:?}"),
        }
    }
}

/// A client writes rising values to one cell through one node and reads
/// the cell back through the same node all the while, as the leader of
/// the cell's shard (another node) stops: no read answers less than a
/// write acknowledged before the read was sent, and no read answers less
/// than a read before it.
#[test]
fn a_clients_reads_never_go_back_while_the_leader_stops() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 10);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    let node = fleet.n(fleet.others(leader)[0]);
    let (stop, acked) = (AtomicBool::new(false), AtomicU64::new(0));
    let (mut reads, mut wrong) = (0, Vec::new());
    std::thread::scope(|sc| {
        let (node, stop, acked) = (&node, &stop, &acked);
        sc.spawn(move || {
            let mut v = 0;
            while !stop.load(Ordering::Relaxed) {
                v += 1;
                if (200..300).contains(&node.write("K0", "R2", "Units", v as f64).0) {
                    acked.store(v, Ordering::SeqCst);
                }
            }
        });
        let reader = sc.spawn(move || {
            let (mut last, mut reads, mut wrong) = (0.0, 0, Vec::new());
            while !stop.load(Ordering::Relaxed) {
                let before = acked.load(Ordering::SeqCst) as f64;
                if let Some(v) = node.cell("K0", "R2", "Units") {
                    let v = v.as_f64().unwrap_or(0.0);
                    reads += 1;
                    if v < before || v < last {
                        wrong.push(format!("read {v} after {before} was acknowledged and {last} was read"));
                    }
                    last = last.max(v);
                }
            }
            (reads, wrong)
        });
        std::thread::sleep(Duration::from_millis(400));
        fleet.stop(leader);
        std::thread::sleep(Duration::from_millis(2000));
        stop.store(true, Ordering::Relaxed);
        (reads, wrong) = reader.join().unwrap();
    });
    assert!(reads > 20, "few reads were answered: {reads}");
    assert!(wrong.is_empty(), "{} of {reads} reads went back: {:?}", wrong.len(), &wrong[..wrong.len().min(5)]);
}

/// The node leading a counter's shard is cut off while processes on
/// every node add to the counter (those on the cut off node fail or do
/// not say), then let back: what it had taken and could not commit is
/// gone, and nothing is counted twice.
#[test]
fn increments_while_the_leader_is_cut_off_are_counted_once() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 10);
    let shard = fleet.shard("K0");
    let leader = fleet.leader(Some(shard));
    let counted = bumps(&fleet, &[0, 1, 2], "K0", "R7", 1200, || {
        std::thread::sleep(Duration::from_millis(300));
        fleet.isolate(leader);
        wait_until("a leader among the others", || fleet.others(leader).iter().any(|o| fleet.n(*o).leads(Some(shard))));
        std::thread::sleep(Duration::from_millis(500));
        fleet.rejoin(leader);
    });
    check_bumps(&fleet, "K0", "R7", counted);
}

// ---------------------------------------------------------------------------
// Partitions
// ---------------------------------------------------------------------------

/// A leader cut off from the two other nodes still takes itself for the
/// leader. A cell write and a model change sent to it are not answered
/// 2xx; the others meanwhile elect a leader and write the same cell.
/// When the links are back, the cut off node's own copy holds what the
/// majority wrote (what it took and could not commit is gone) and the
/// dimension it was asked to make is on no node.
#[test]
fn a_leader_cut_off_from_the_majority_commits_nothing() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 10);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    fleet.n(leader).ok("POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R1", "Sales", json!(5)));
    fleet.isolate(leader);
    let old = fleet.n(leader);
    let began = Instant::now();
    std::thread::scope(|sc| {
        let old = &old;
        sc.spawn(move || {
            let (s, b) = old.write("K0", "R1", "Sales", 111.0);
            assert_eq!(s, 503, "a write through a leader without a majority: {b}");
        });
        sc.spawn(move || {
            let (s, b) = old.call("POST", "/Dimensions", Some(dim("Kiln", &["Hot", "Cold"])));
            assert_eq!(s, 503, "a model change through a node without a majority: {b}");
        });
        let via = fleet.others(leader);
        fleet.n(via[0]).ok_again(
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update("R1", "Sales", json!(222)),
        );
        fleet.n(via[1]).ok_again(
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update("R2", "Sales", json!(3)),
        );
    });
    assert!(began.elapsed() < Duration::from_secs(30), "the answers took {:?}", began.elapsed());
    fleet.rejoin(leader);
    fleet.all_own("K0", "R1", "Sales", 222.0);
    fleet.all_own("K0", "R2", "Sales", 3.0);
    fleet.all_read("K0", "R1", "Sales", json!(222));
    fleet.settle();
    for n in fleet.up() {
        assert_eq!(
            n.call("GET", "/Dimensions('Kiln')", None).0,
            404,
            "{}: the dimension of the cut off node",
            IDS[n.me]
        );
    }
}

/// A leader cut off from the others answers no read with a value the
/// majority has since replaced (it serves reads only while a majority
/// has acknowledged it in the last 300 ms).
#[test]
fn a_leader_cut_off_answers_no_read_from_the_past() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 10);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    fleet.n(leader).ok("POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R1", "Units", json!(1)));
    fleet.all_own("K0", "R1", "Units", 1.0);
    fleet.isolate(leader);
    let via = fleet.others(leader);
    fleet.n(via[0]).ok_again(
        "POST",
        concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
        update("R1", "Units", json!(2)),
    );
    // (The write was acknowledged by a new leader, elected no sooner than
    // the old one's lease ran out.)
    let old = fleet.n(leader);
    let began = Instant::now();
    let (s, v) = old.call(
        "POST",
        "/ExecuteMDX?$expand=Cells($select=Value)",
        Some(json!({ "MDX": cell_q("K0", "R1", "Units") })),
    );
    assert!(s == 503, "the cut off leader answered a read: {s} {v}");
    assert!(began.elapsed() < Duration::from_secs(40), "the answers took {:?}", began.elapsed());
    fleet.rejoin(leader);
    fleet.all_read("K0", "R1", "Units", json!(2));
}

/// A follower cut off from the others: a second after it last heard of
/// its leader it answers no read from its own copy (the majority has
/// replaced the value meanwhile), and a write through it is answered
/// 503; one answered "not sent" is on no node once the links are back.
#[test]
fn a_follower_cut_off_answers_nothing_from_the_past() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 10);
    let shard = fleet.shard("K0");
    let (leader, cat) = (fleet.leader(Some(shard)), fleet.leader(None));
    let follower = (0..3).rev().find(|i| *i != leader && *i != cat).unwrap();
    fleet.n(leader).ok("POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R1", "Units", json!(1)));
    fleet.all_own("K0", "R1", "Units", 1.0);
    fleet.isolate(follower);
    fleet.n(leader).ok_again(
        "POST",
        concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
        update("R1", "Units", json!(2)),
    );
    std::thread::sleep(Duration::from_millis(1200));
    let lone = fleet.n(follower);
    let mut ledger = Ledger::default();
    std::thread::scope(|sc| {
        let lone = &lone;
        sc.spawn(move || {
            let (s, v) = lone.call(
                "POST",
                "/ExecuteMDX?$expand=Cells($select=Value)",
                Some(json!({ "MDX": cell_q("K0", "R1", "Units") })),
            );
            assert!(s == 503, "the cut off follower answered a read: {s} {v}");
        });
        assert_ne!(ledger.put(lone, "K0", 4), Told::Made, "a write through a node cut off from every other");
    });
    fleet.rejoin(follower);
    fleet.all_read("K0", "R1", "Units", json!(2));
    ledger.check(&fleet, "K0");
}

/// A leader is cut off with a write it took and cannot commit, and is
/// stopped and started again while still cut off (the write is in its
/// log on disk). The majority writes another value to the cell. With the
/// links back, the restarted node's own copy holds the majority's value.
#[test]
fn a_cut_off_leader_restarted_with_an_uncommitted_tail_drops_it() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 10);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    fleet.isolate(leader);
    let old = fleet.n(leader);
    std::thread::scope(|sc| {
        let old = &old;
        // (Answered when the node stops, or 15 s later: not with a 2xx.)
        sc.spawn(move || {
            let (s, b) = old.write("K0", "R1", "Sales", 111.0);
            assert!(!(200..300).contains(&s), "a write through a leader without a majority: {s} {b}");
        });
        std::thread::sleep(Duration::from_millis(500));
        fleet.stop(leader);
        fleet.start(leader);
        let via = fleet.others(leader);
        fleet.n(via[0]).ok_again(
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            update("R1", "Sales", json!(222)),
        );
    });
    drop(old);
    fleet.rejoin(leader);
    fleet.all_own("K0", "R1", "Sales", 222.0);
    fleet.all_read("K0", "R1", "Sales", json!(222));
}

/// The leader's requests no longer reach the two followers (theirs still
/// reach it): its heartbeats stop, the followers elect one of
/// themselves and the old leader hears of it. Writers on every node
/// throughout: the ledger holds.
#[test]
fn a_leader_whose_requests_reach_nobody() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 1200);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    let ledger = storm(&fleet, &[0, 1, 2], "K0", 0, 800, || {
        std::thread::sleep(Duration::from_millis(300));
        for o in fleet.others(leader) {
            fleet.cut_one_way(leader, o);
        }
        std::thread::sleep(Duration::from_millis(2500));
        fleet.mend_all();
    });
    assert!(ledger.made.len() > 20, "few writes were made: {}", ledger.made.len());
    ledger.check(&fleet, "K0");
}

/// The followers' requests no longer reach the leader (its own still
/// reach them, so it stays the leader): writes through the followers
/// cannot be forwarded and wait or fail as "not sent", writes through
/// the leader go on. With the links back the ledger holds.
#[test]
fn followers_whose_requests_do_not_reach_the_leader() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 1200);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    let ledger = storm(&fleet, &[0, 1, 2], "K0", 0, 800, || {
        std::thread::sleep(Duration::from_millis(300));
        for o in fleet.others(leader) {
            fleet.cut_one_way(o, leader);
        }
        std::thread::sleep(Duration::from_millis(1500));
        fleet.mend_all();
    });
    assert!(ledger.made.len() > 20, "few writes were made: {}", ledger.made.len());
    ledger.check(&fleet, "K0");
}

/// The link between the leader and one follower goes down and up every
/// 120 ms for three seconds under writers on every node.
#[test]
fn a_flapping_link_between_the_leader_and_a_follower() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 1500);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    let follower = fleet.others(leader)[0];
    let ledger = storm(&fleet, &[0, 1, 2], "K0", 0, 500, || {
        for _ in 0..12 {
            fleet.cut(leader, follower);
            std::thread::sleep(Duration::from_millis(120));
            fleet.mend(leader, follower);
            std::thread::sleep(Duration::from_millis(120));
        }
    });
    assert!(ledger.made.len() > 20, "few writes were made: {}", ledger.made.len());
    ledger.check(&fleet, "K0");
}

/// Each node in turn is cut off from the two others for 700 ms, twice
/// round, under writers on every node (three cubes, led by different
/// nodes): the ledgers hold.
#[test]
fn every_node_cut_off_in_turn_under_writers() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    let mut ledgers = Vec::new();
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let fleet = &fleet;
        let hs: Vec<_> = ["K0", "K1", "K2"]
            .into_iter()
            .map(|cube| {
                let stop = &stop;
                sc.spawn(move || {
                    storm(fleet, &[0, 1, 2], cube, 0, 0, || {
                        while !stop.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    })
                })
            })
            .collect();
        for round in 0..6 {
            std::thread::sleep(Duration::from_millis(300));
            fleet.isolate(round % 3);
            std::thread::sleep(Duration::from_millis(700));
            fleet.rejoin(round % 3);
        }
        std::thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        ledgers = hs.into_iter().map(|h| h.join().unwrap()).collect();
    });
    for (k, ledger) in ledgers.iter().enumerate() {
        ledger.check(&fleet, &format!("K{k}"));
    }
    assert!(ledgers.iter().map(|l| l.made.len()).sum::<usize>() > 30, "few writes were made");
}

/// The link between the two followers is cut; both still hear the
/// leader. Writers on every node: nothing is lost, and nothing is
/// answered with anything but a 2xx or a 503.
#[test]
fn two_followers_cut_off_from_each_other() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 1200);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    let others = fleet.others(leader);
    let ledger = storm(&fleet, &[0, 1, 2], "K0", 0, 500, || {
        std::thread::sleep(Duration::from_millis(200));
        fleet.cut(others[0], others[1]);
        std::thread::sleep(Duration::from_millis(2000));
        fleet.mend_all();
    });
    assert!(ledger.made.len() > 50, "few writes were made: {}", ledger.made.len());
    ledger.check(&fleet, "K0");
}

/// Every link is cut at once (three nodes, each alone) for a second and
/// a half under writers, then all are back: no node acknowledged a write
/// by itself (it would be on that node only), and the cluster takes
/// writes again.
#[test]
fn every_link_cut_at_once_and_mended() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 1200);
    let mut ledger = storm(&fleet, &[0, 1, 2], "K0", 0, 300, || {
        std::thread::sleep(Duration::from_millis(300));
        for x in 0..3 {
            for y in 0..3 {
                if x != y {
                    fleet.cut_one_way(x, y);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1500));
        fleet.mend_all();
    });
    ledger.check(&fleet, "K0");
    ledger.fill_again(&fleet, &[0, 1, 2], "K0", 1190..1200);
    ledger.check(&fleet, "K0");
}

/// The links of the leader go silent (connections stay open, nothing
/// passes, as with a frozen machine or a dropped route): writes through
/// the other nodes are answered, each within 20 s, and are taken again
/// once those nodes have a leader; when the links pass again, what was
/// held up in them arrives late and changes nothing.
#[test]
fn a_leader_whose_links_go_silent() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 1200);
    let shard = fleet.shard("K0");
    let leader = fleet.leader(Some(shard));
    let others = fleet.others(leader);
    let mut ledger = storm(&fleet, &others, "K0", 0, 0, || {
        std::thread::sleep(Duration::from_millis(300));
        for o in &others {
            fleet.stall(leader, *o, true);
        }
        wait_until("a leader among the others", || others.iter().any(|o| fleet.n(*o).leads(Some(shard))));
        std::thread::sleep(Duration::from_millis(1000));
    });
    assert!(ledger.slowest < Duration::from_secs(20), "a write waited {:?} for a silent node", ledger.slowest);
    let made = ledger.made.len();
    ledger.fill_again(&fleet, &others, "K0", 1190..1196);
    fleet.mend_all();
    ledger.check(&fleet, "K0");
    assert!(made > 10, "few writes were made: {made}");
}

// ---------------------------------------------------------------------------
// Snapshots
// ---------------------------------------------------------------------------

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

/// A follower was down for so many writes that the leader has purged the
/// log it would need: started while the writers go on, it is sent a
/// snapshot and the entries after it, and ends with every acknowledged
/// write in its own copy.
#[test]
fn a_follower_far_behind_catches_up_by_snapshot_under_writers() {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 1, 900);
    let mut ledger = Ledger::default();
    fleet.stop(2);
    ledger.fill_again(&fleet, &[0, 1], "K0", 0..30);
    fleet.purged_shard("K0");
    ledger.merge(storm(&fleet, &[0, 1], "K0", 30, 800, || {
        std::thread::sleep(Duration::from_millis(200));
        fleet.start(2);
    }));
    ledger.check(&fleet, "K0");
}

/// The links of a follower that is being sent snapshots go down and up
/// every few milliseconds for a second and a half (a snapshot cut off
/// half way, again and again), then stay up: it ends with what the
/// others hold, not with half a snapshot.
#[test]
fn a_snapshot_cut_off_half_way_is_sent_again() {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 2, 900);
    let mut ledger = Ledger::default();
    fleet.stop(2);
    // Many cells in one write, so that the snapshot is not a small one.
    let updates: Vec<Value> =
        (100..900).map(|s| json!({ "Tuple@odata.bind": tuple(&format!("R{s}"), "Sales"), "Value": s + 1 })).collect();
    fleet.n(0).ok_again(
        "POST",
        concat!("/Cubes('K0')/", schema_alias!(), ".UpdateCells"),
        json!({ "Updates": updates }),
    );
    ledger.made.extend(100..900);
    ledger.fill_again(&fleet, &[0, 1], "K0", 0..20);
    fleet.purged_shard("K0");
    fleet.purged(fleet.leader(None), "catalog");
    fleet.cut(2, 0);
    fleet.cut(2, 1);
    fleet.start(2);
    for i in 0..60 {
        let on = i % 2 == 0;
        for o in [0, 1] {
            if on {
                fleet.mend(2, o);
            } else {
                fleet.cut(2, o);
            }
        }
        std::thread::sleep(Duration::from_millis(if on { 35 } else { 15 }));
    }
    fleet.mend_all();
    ledger.check(&fleet, "K0");
}

/// A follower that is being sent snapshots is stopped a moment after it
/// started, four times over, each time a little later (in the middle of
/// receiving or installing one), then left to run: it ends with what the
/// others hold. (Failed about one run in eight while the purge of the
/// node's log was recorded before the install was done: a stop between
/// the two left the log purged past what the node held, and its group
/// stopped with "purge_upto <= committed" at every start.)
#[test]
fn a_follower_stopped_while_it_takes_a_snapshot() {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 2, 900);
    let mut ledger = Ledger::default();
    fleet.stop(2);
    let updates: Vec<Value> =
        (100..900).map(|s| json!({ "Tuple@odata.bind": tuple(&format!("R{s}"), "Sales"), "Value": s + 1 })).collect();
    fleet.n(0).ok_again(
        "POST",
        concat!("/Cubes('K0')/", schema_alias!(), ".UpdateCells"),
        json!({ "Updates": updates }),
    );
    ledger.made.extend(100..900);
    ledger.fill_again(&fleet, &[0, 1], "K0", 0..20);
    fleet.purged_shard("K0");
    fleet.purged(fleet.leader(None), "catalog");
    for round in 0..4 {
        let node = fleet.start(2);
        std::thread::sleep(Duration::from_millis(30 * round));
        drop(node);
        fleet.slots[2].lock().unwrap().take().unwrap().halt();
        std::thread::sleep(Duration::from_millis(300));
    }
    fleet.start(2);
    ledger.check(&fleet, "K0");
    ledger.fill_again(&fleet, &[2, 1, 0], "K0", 20..26);
    ledger.check(&fleet, "K0");
}

/// A follower that is being sent snapshots has the leaders of the shard
/// and of the catalog stopped under it, one after another and a little
/// later each round (in the middle of a transfer, or of its install), and
/// started again: each new leader's transfer gives up the one before it.
/// The follower ends with what the others hold, and no transfer's files
/// are left in its group folders.
#[test]
fn snapshot_transfers_given_up_for_new_leaders_leave_nothing_behind() {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 2, 900);
    let mut ledger = Ledger::default();
    let shard = fleet.shard("K0");
    fleet.stop(2);
    let updates: Vec<Value> =
        (100..900).map(|s| json!({ "Tuple@odata.bind": tuple(&format!("R{s}"), "Sales"), "Value": s + 1 })).collect();
    fleet.n(0).ok_again(
        "POST",
        concat!("/Cubes('K0')/", schema_alias!(), ".UpdateCells"),
        json!({ "Updates": updates }),
    );
    ledger.made.extend(100..900);
    ledger.fill_again(&fleet, &[0, 1], "K0", 0..20);
    fleet.purged_shard("K0");
    fleet.purged(fleet.leader(None), "catalog");
    fleet.start(2);
    for round in 0..4u64 {
        std::thread::sleep(Duration::from_millis(15 * round));
        let group = if round % 2 == 0 { Some(shard) } else { None };
        let leader = fleet.leader(group);
        if leader != 2 {
            fleet.stop(leader);
            fleet.start(leader);
        }
    }
    ledger.check(&fleet, "K0");
    ledger.fill_again(&fleet, &[2, 1, 0], "K0", 20..26);
    ledger.check(&fleet, "K0");
    let raft = fleet.folder(2).join("raft");
    wait_until("no snapshot transfer's files left", || {
        std::fs::read_dir(&raft).unwrap().flatten().all(|g| {
            std::fs::read_dir(g.path())
                .map(|files| {
                    files.flatten().all(|f| !f.file_name().to_string_lossy().starts_with("snapshot.receiving"))
                })
                .unwrap_or(true)
        })
    });
}

/// A node misses texts, numbers, a rule and a sandbox's cells in cubes
/// of several shards, and the logs behind them are purged. Brought back by
/// snapshots, with the node that led everything stopped right after, it
/// answers all of them: its own copy holds the number and the text, the
/// rule is in its catalog, and the sandbox reads over the base.
#[test]
fn a_snapshot_carries_texts_rules_and_sandbox_cells_of_several_shards() {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 3, 20);
    let a = fleet.n(0);
    // (The cubes are there before the node stops: a cube made while a
    // node is down is another test.)
    a.ok_again(
        "POST",
        "/Dimensions",
        json!({ "Name": "Field", "Hierarchies": [{ "Name": "Field", "Elements": [{ "Name": "Amount" }, { "Name": "Remark", "Type": "String" }] }] }),
    );
    a.ok_again(
        "POST",
        "/Cubes",
        json!({ "Name": "Notes", "Dimensions@odata.bind": ["Dimensions('Region')", "Dimensions('Field')"] }),
    );
    fleet.settle();
    fleet.stop(2);
    let field = |f: &str| {
        json!([
            "Dimensions('Region')/Hierarchies('Region')/Elements('R1')".to_string(),
            format!("Dimensions('Field')/Hierarchies('Field')/Elements('{f}')")
        ])
    };
    a.ok_again(
        "POST",
        concat!("/Cubes('Notes')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple@odata.bind": field("Remark") }], "Value": "held at the dock" }),
    );
    a.ok_again(
        "POST",
        concat!("/Cubes('Notes')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple@odata.bind": field("Amount") }], "Value": 12.5 }),
    );
    a.ok_again("PATCH", "/Cubes('K1')", json!({ "Rules": "['Units'] = N: ['Sales'] * 2;\n" }));
    a.ok_again("POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("R1", "Sales", json!(21)));
    a.ok_again("POST", concat!("/Cubes('K2')/", schema_alias!(), ".Update"), update("R2", "Sales", json!(3)));
    a.ok_again("POST", "/Sandboxes", json!({ "Name": "Plan" }));
    a.ok_again(
        "POST",
        concat!("/Cubes('K2')/", schema_alias!(), ".Update?!sandbox=Plan"),
        update("R2", "Sales", json!(7)),
    );
    // Entries enough for snapshots of the catalog and of every shard.
    for i in 0..8 {
        a.ok_again("POST", "/Dimensions", dim(&format!("Spare{i}"), &["x"]));
        for k in ["K0", "K1", "K2"] {
            a.ok_again(
                "POST",
                &format!("/Cubes('{k}')/{SCHEMA_ALIAS}.Update"),
                update(&format!("R{}", 10 + i), "Sales", json!(i + 1)),
            );
        }
        a.ok_again(
            "POST",
            concat!("/Cubes('Notes')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": field("Amount") }], "Value": 12.5 }),
        );
    }
    fleet.purged(fleet.leader(None), "catalog");
    for k in ["K0", "K1", "K2", "Notes"] {
        fleet.purged_shard(k);
    }
    drop(a);
    let c = fleet.start(2);
    wait_until("the node to hold what it missed", || {
        c.own("K1", "R1", "Sales") == 21.0
            && c.own("K2", "R2", "Sales") == 3.0
            && c.own("K0", "R17", "Sales") == 8.0
            && c.own("Notes", "R1", "Amount") == 12.5
    });
    let text = {
        let model = c.db().model();
        let notes = model.cube("Notes").unwrap();
        let coords = model.resolve(notes, &["R1".into(), "Remark".into()]).unwrap();
        notes.stored_now(&coords, true)
    };
    assert_eq!(text, CellValue::String("held at the dock".into()), "the text in the node's own copy");
    fleet.stop(0);
    let (s, v) = c.call("GET", "/Cubes('K1')?$select=Rules", None);
    assert!(s == 200 && v["Rules"].as_str().is_some_and(|r| r.contains("['Sales'] * 2")), "the rule: {s} {v}");
    wait_until("the rule's value through the node", || {
        c.cell("K1", "R1", "Units").is_some_and(|v| same(&v, &json!(42)))
    });
    let through = |sandbox: &str| {
        let path = format!("/ExecuteMDX?$expand=Cells($select=Value){sandbox}");
        let mut got = (0, Value::Null);
        wait_until("a query", || {
            got = c.call("POST", &path, Some(json!({ "MDX": cell_q("K2", "R2", "Sales") })));
            got.0 != 503
        });
        assert_eq!(got.0, 201, "{}", got.1);
        got.1["Cells"][0]["Value"].clone()
    };
    assert!(same(&through("&!sandbox=Plan"), &json!(7)), "the sandbox's cell: {}", through("&!sandbox=Plan"));
    assert!(same(&through(""), &json!(3)), "the base cell: {}", through(""));
}

/// Writes of a transaction that was prepared and not yet decided are in
/// the snapshot a lagging follower is sent: it holds the prepared
/// transaction as the leader does (a commit decided later finds them).
#[test]
fn prepared_writes_travel_in_a_shards_snapshot() {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 1, 30);
    fleet.stop(2);
    let a = fleet.n(0);
    let model = a.db().model();
    let coords = model.resolve(model.cube("K0").unwrap(), &["R1".into(), "Sales".into()]).unwrap();
    a.db().prepare_without_decision("K0", &[CellWrite { coords, value: 42.0.into() }]).unwrap();
    let mut ledger = Ledger::default();
    ledger.fill_again(&fleet, &[0, 1], "K0", 5..20);
    fleet.purged_shard("K0");
    assert_eq!(a.db().prepared_transactions(), 1, "the leader's prepared transaction");
    let c = fleet.start(2);
    ledger.check(&fleet, "K0");
    // (Undecided, it is aborted 30 s after it was prepared: seconds from now.)
    assert_eq!(
        (a.db().prepared_transactions(), c.db().prepared_transactions()),
        (1, 1),
        "the prepared transactions of the leader and of the node brought back by a snapshot"
    );
    assert_eq!(c.own("K0", "R1", "Sales"), 0.0, "prepared writes are not applied");
}

/// A cube is deleted and made again under the same name while a node is
/// down, and the logs are purged: the node, back by snapshots, holds the
/// new cube's cells only, none of the cube it knew. (Failed about one run
/// in three while a shard's snapshot could be installed before the
/// catalog's.)
#[test]
fn a_cube_made_again_behind_a_snapshot_keeps_none_of_its_old_cells() {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 2, 30);
    let a = fleet.n(0);
    a.ok("POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("R1", "Sales", json!(5)));
    a.ok("POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("R2", "Sales", json!(6)));
    fleet.all_own("K1", "R2", "Sales", 6.0);
    fleet.stop(2);
    a.ok_again("DELETE", "/Cubes('K1')", json!({}));
    a.ok_again("POST", "/Cubes", cube("K1"));
    a.ok_again("POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("R3", "Sales", json!(9)));
    for i in 0..8 {
        a.ok_again("POST", "/Dimensions", dim(&format!("Spare{i}"), &["x"]));
        a.ok_again("POST", concat!("/Cubes('K1')/", schema_alias!(), ".Update"), update("R4", "Sales", json!(i + 1)));
    }
    fleet.purged(fleet.leader(None), "catalog");
    fleet.purged_shard("K1");
    drop(a);
    fleet.start(2);
    fleet.all_own("K1", "R4", "Sales", 8.0);
    fleet.all_own("K1", "R3", "Sales", 9.0);
    fleet.all_own("K1", "R1", "Sales", 0.0);
    fleet.all_own("K1", "R2", "Sales", 0.0);
    fleet.all_read("K1", "Total", "Sales", json!(17));
}

/// A follower loses its folder after the leaders have purged their logs:
/// started empty it is filled from snapshots alone, and is then good for
/// a majority when another node stops. (Failed about every other run
/// while a shard's snapshot could be installed before the catalog's.)
#[test]
fn a_follower_that_lost_its_folder_is_filled_from_snapshots() {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 1, 60);
    let mut ledger = Ledger::default();
    ledger.fill_again(&fleet, &[0, 1, 2], "K0", 0..25);
    fleet.purged_shard("K0");
    fleet.purged(fleet.leader(None), "catalog");
    let shard = fleet.shard("K0");
    let (leader, cat) = (fleet.leader(Some(shard)), fleet.leader(None));
    let lost = (0..3).rev().find(|i| *i != leader && *i != cat).unwrap();
    fleet.stop(lost);
    fleet.wipe(lost);
    fleet.start(lost);
    ledger.check(&fleet, "K0");
    let other = fleet.others(lost)[0];
    fleet.stop(other);
    ledger.fill_again(&fleet, &fleet.others(other), "K0", 25..30);
    ledger.check(&fleet, "K0");
}

/// A counter is added to while a follower that was away is brought back
/// by a snapshot and the entries after it: its own copy ends where the
/// others' do, each run counted once (none of the entries after the
/// snapshot applied over a snapshot that already held it).
#[test]
fn increments_across_a_snapshot_are_counted_once() {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 1, 10);
    fleet.stop(2);
    let mut counted = bumps(&fleet, &[0, 1], "K0", "R4", 600, || {});
    fleet.purged_shard("K0");
    let more = bumps(&fleet, &[0, 1], "K0", "R4", 800, || {
        std::thread::sleep(Duration::from_millis(100));
        fleet.start(2);
    });
    counted = (counted.0 + more.0, counted.1 + more.1);
    assert_eq!(counted.1, 0, "runs failed on a cluster with a majority");
    check_bumps(&fleet, "K0", "R4", counted);
}

// ---------------------------------------------------------------------------
// Membership changes under load
// ---------------------------------------------------------------------------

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

/// A fourth node joins while clients write through the three others: no
/// acknowledged write is lost, every answer is a 2xx or a 503, and the
/// copies the new node took over hold what the others hold.
#[test]
fn a_node_added_under_writers() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    let mut answer = (0, Value::Null);
    let ledger = storm(&fleet, &[0, 1, 2], "K0", 0, 500, || {
        std::thread::sleep(Duration::from_millis(200));
        fleet.start(3);
        answer = fleet.add_node(1, 3);
    });
    assert_eq!(answer.0, 204, "{}", answer.1);
    fleet.members(4);
    let m = fleet.n(3).registry.cluster().unwrap().membership();
    assert!(m.shards.iter().all(|s| s.len() == 3), "three copies of every shard: {m:?}");
    assert!(!m.shards_of(m.id_of("d").unwrap()).is_empty(), "the new node holds no shard: {m:?}");
    assert!(ledger.made.len() > 20, "few writes were made: {}", ledger.made.len());
    ledger.check(&fleet, "K0");
}

/// A node leaves (`RemoveNode`) while clients write through the others:
/// its copies are taken over first, and nothing acknowledged is lost
/// once it has stopped.
#[test]
fn a_node_removed_under_writers() {
    let fleet = Fleet::new(4, 3);
    fleet.model(4, 3, 900);
    let mut answer = (0, Value::Null);
    let mut ledger = storm(&fleet, &[0, 1, 2], "K0", 0, 500, || {
        std::thread::sleep(Duration::from_millis(200));
        answer = fleet.n(1).call("POST", "/saltydb.RemoveNode", Some(json!({ "Id": "d" })));
    });
    assert_eq!(answer.0, 204, "{}", answer.1);
    fleet.stop(3);
    fleet.members(3);
    assert!(ledger.made.len() > 20, "few writes were made: {}", ledger.made.len());
    ledger.check(&fleet, "K0");
    ledger.fill_again(&fleet, &[0, 1, 2], "K0", 890..900);
    ledger.check(&fleet, "K0");
}

/// The node that leads the catalog and a cube's shard is removed while
/// clients write through the others, and stops when the removal is
/// answered: the three nodes left have every acknowledged write and go
/// on taking writes.
#[test]
fn the_leader_removed_under_writers() {
    let fleet = Fleet::new(4, 3);
    fleet.model(4, 3, 900);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    let via = fleet.others(leader);
    let mut answer = (0, Value::Null);
    let mut ledger = storm(&fleet, &via, "K0", 0, 0, || {
        std::thread::sleep(Duration::from_millis(200));
        answer = fleet.n(via[0]).call("POST", "/saltydb.RemoveNode", Some(json!({ "Id": IDS[leader] })));
        fleet.stop(leader);
        std::thread::sleep(Duration::from_millis(1000));
    });
    assert_eq!(answer.0, 204, "{}", answer.1);
    fleet.members(3);
    assert!(ledger.made.len() > 20, "few writes were made: {}", ledger.made.len());
    ledger.check(&fleet, "K0");
    ledger.fill_again(&fleet, &via, "K0", 890..900);
    ledger.check(&fleet, "K0");
}

/// A node is added while one of the three is down. The request is
/// answered (204, or an error that says to try again) within a minute;
/// asked again once the node is back it is done, and whatever happened
/// in between, every node ends with the writes acknowledged before,
/// during and after.
#[test]
fn a_node_added_while_another_is_down() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 60);
    let mut ledger = Ledger::default();
    ledger.fill(&fleet, &[0, 1, 2], "K0", 0..10);
    fleet.stop(2);
    fleet.start(3);
    let began = Instant::now();
    let (s, b) = fleet.add_node(0, 3);
    assert!(began.elapsed() < Duration::from_secs(60), "AddNode took {:?}", began.elapsed());
    assert!(s == 204 || s == 503, "AddNode with a node down: {s} {b}");
    ledger.fill_again(&fleet, &[0, 1], "K0", 10..20);
    fleet.start(2);
    if s != 204 {
        let (s, b) = fleet.add_node(1, 3);
        assert_eq!(s, 204, "AddNode with every node up: {b}");
    }
    fleet.members(4);
    ledger.fill_again(&fleet, &[0, 1, 2, 3], "K0", 20..30);
    ledger.check(&fleet, "K0");
}

/// A node cut off from the others while a node added takes one of its
/// replicas over hears nothing of the change of the shard's members (the
/// group goes on to the members without it before it had the joint ones).
/// Back in touch, it learns from the catalog that the shard is placed
/// elsewhere, and from the shard's members that the change is made: its
/// member of the group is shut down. (It was left running, calling
/// elections without end.)
#[test]
fn a_follower_that_never_heard_it_was_voted_out_shuts_its_member_down() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 4);
    fleet.isolate(2);
    fleet.start(3);
    let (s, b) = fleet.add_node(0, 3);
    assert_eq!(s, 204, "{b}");
    let m = fleet.n(0).registry.cluster().unwrap().membership();
    let c = m.id_of("c").unwrap();
    let given_up: Vec<u32> = (0..m.shards.len() as u32).filter(|s| !m.shards[*s as usize].contains(&c)).collect();
    assert!(!given_up.is_empty(), "c gave no replica up: {m:?}");
    let term = |shard: u32| -> Value {
        fleet
            .n(2)
            .status()
            .and_then(|st| {
                st["Groups"]
                    .as_array()
                    .and_then(|g| g.iter().find(|g| g["Shard"] == json!(shard)).map(|g| g["Term"].clone()))
            })
            .unwrap_or(Value::Null)
    };
    // Cut off, c's member knows nothing of it.
    for s in &given_up {
        assert_ne!(term(*s), json!(0), "c's member of shard {s} is not running");
    }
    // (The catalog led by a node c knows: c, which missed the change that
    // added d, takes no connection from d.)
    let d = fleet.n(3).registry.cluster().unwrap().clone();
    d.hold_catalog("SalTyDB", true).unwrap();
    wait_until("a or b to lead the catalog", || fleet.n(0).leads(None) || fleet.n(1).leads(None));
    fleet.rejoin(2);
    wait_until("c to learn of the node added", || fleet.n(2).registry.cluster().unwrap().membership().nodes.len() == 4);
    d.hold_catalog("SalTyDB", false).unwrap();
    wait_until("c's members of the shards it gave up to shut down", || given_up.iter().all(|s| term(*s) == json!(0)));
    // The others' terms of those shards stay where they are.
    let theirs = || -> Vec<Value> {
        given_up
            .iter()
            .flat_map(|s| {
                [0, 1, 3].map(|i| {
                    fleet.n(i).status().map_or(Value::Null, |st| {
                        st["Groups"].as_array().unwrap().iter().find(|g| g["Shard"] == json!(s)).unwrap()["Term"]
                            .clone()
                    })
                })
            })
            .collect()
    };
    let before = theirs();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(theirs(), before, "a term of the shards c gave up moved");
    assert!(given_up.iter().all(|s| term(*s) == json!(0)), "c's member started again");
}

/// A node joins, and the moment the request is answered the node that
/// led a cube's shard stops: the new node counts for the majority it was
/// made a voter of, and the three nodes left have every write.
#[test]
fn the_leader_stops_right_after_a_node_joined() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 60);
    let mut ledger = Ledger::default();
    ledger.fill(&fleet, &[0, 1, 2], "K0", 0..20);
    let leader = fleet.leader(Some(fleet.shard("K0")));
    fleet.start(3);
    let (s, b) = fleet.add_node(fleet.others(leader)[0], 3);
    assert_eq!(s, 204, "{b}");
    fleet.stop(leader);
    let via = fleet.others(leader);
    ledger.fill_again(&fleet, &via, "K0", 20..30);
    ledger.check(&fleet, "K0");
    fleet.start(leader);
    ledger.check(&fleet, "K0");
}

/// A cube is moved to another shard under writers while a node is down.
/// The node comes back and follows the catalog and the shards' logs
/// record by record: its own copy of the cube ends as the moved cube's
/// cells, with every write acknowledged before, during and after the move.
#[test]
fn a_cube_moved_while_a_node_is_down_is_whole_on_that_node() {
    moved_while_a_node_is_down(Fleet::new(3, 3));
}

/// The same with the logs purged behind the move: the node comes back
/// by an image of the catalog (it never sees the record of the move) and
/// by a snapshot of the shard the cube went to, and its own copy of the
/// cube must be the moved cube's cells, not those of the shard the cube
/// left, nor none. (Failed about one run in six while a shard's snapshot
/// could be installed before the catalog's.)
#[test]
fn a_cube_moved_while_a_node_is_down_is_whole_on_a_node_brought_back_by_snapshots() {
    moved_while_a_node_is_down(Fleet::snapshotting(3, 3));
}

fn moved_while_a_node_is_down(fleet: Fleet) {
    fleet.model(3, 1, 900);
    let mut ledger = Ledger::default();
    ledger.fill(&fleet, &[0, 1, 2], "K0", 0..10);
    fleet.stop(2);
    let from = fleet.shard("K0");
    let mut answer = (0, Value::Null);
    ledger.merge(storm(&fleet, &[0, 1], "K0", 10, 300, || {
        std::thread::sleep(Duration::from_millis(100));
        answer = fleet.n(1).call("POST", "/Cubes('K0')/saltydb.MoveToShard", Some(json!({ "Shard": (from + 1) % 3 })));
    }));
    assert_eq!(answer.0, 204, "{}", answer.1);
    assert_eq!(fleet.shard("K0"), (from + 1) % 3);
    if fleet.snapshot_every > 0 {
        for i in 0..8 {
            fleet.n(0).ok_again("POST", "/Dimensions", dim(&format!("Spare{i}"), &["x"]));
        }
        fleet.purged(fleet.leader(None), "catalog");
    }
    fleet.start(2);
    ledger.check(&fleet, "K0");
    ledger.fill_again(&fleet, &[2, 0, 1], "K0", 890..900);
    ledger.check(&fleet, "K0");
}

/// The cluster is rebalanced (cubes moved between shards) under writers
/// while a node is down; the node comes back afterwards: every node
/// agrees where each cube is and holds every acknowledged write.
#[test]
fn rebalancing_under_writers_while_a_node_is_down() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 3, 900);
    // One heavy cube and two empty ones: something to move.
    let updates: Vec<Value> =
        (400..900).map(|s| json!({ "Tuple@odata.bind": tuple(&format!("R{s}"), "Units"), "Value": s + 1 })).collect();
    fleet.n(0).ok("POST", concat!("/Cubes('K0')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    fleet.stop(2);
    let mut answer = (0, Value::Null);
    let ledger = storm(&fleet, &[0, 1], "K1", 0, 300, || {
        std::thread::sleep(Duration::from_millis(100));
        answer = fleet.n(1).call("POST", "/saltydb.Rebalance", Some(json!({ "Apply": true })));
    });
    assert!(answer.0 == 200 || answer.0 == 201 || answer.0 == 503, "Rebalance: {} {}", answer.0, answer.1);
    fleet.start(2);
    ledger.check(&fleet, "K1");
    fleet.all_own("K0", "R899", "Units", 900.0);
    for k in ["K0", "K1", "K2"] {
        wait_until("the nodes to agree on the cube's shard", || {
            let shards: Vec<u32> = fleet.up().iter().map(|n| n.db().model().cube(k).unwrap().shard()).collect();
            shards.windows(2).all(|w| w[0] == w[1])
        });
    }
}

// ---------------------------------------------------------------------------
// Transactions over several shards
// ---------------------------------------------------------------------------

impl Fleet {
    /// Two cubes of different shards (`K0` and `K1`) and the running node
    /// that leads the second one's shard.
    #[track_caller]
    fn two_shards(&self) -> usize {
        let (s0, s1) = (self.shard("K0"), self.shard("K1"));
        assert_ne!(s0, s1, "K0 and K1 are placed on one shard");
        self.leader(Some(s1))
    }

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

    /// Of every pair written by one transaction (`K0` and `K1`, leaf `k`,
    /// the value `k + 1`), both cells are there or neither, on each
    /// running node's own copy; both of a pair that was acknowledged.
    #[track_caller]
    fn pairs_whole(&self, told: &[(usize, Told)]) {
        self.no_prepared();
        let up = self.up();
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let mut wrong = Vec::new();
            for (k, t) in told {
                let r = format!("R{k}");
                let seen: Vec<(f64, f64)> =
                    up.iter().map(|n| (n.own("K0", &r, "Sales"), n.own("K1", &r, "Sales"))).collect();
                let want = (*k + 1) as f64;
                let whole = seen.iter().all(|s| *s == seen[0]) && (seen[0] == (want, want) || seen[0] == (0.0, 0.0));
                if !whole || (*t == Told::Made && seen[0] != (want, want)) {
                    wrong.push(format!("{r} ({t:?}): {seen:?}"));
                }
            }
            if wrong.is_empty() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "transactions applied in part, or acknowledged and missing: {:?}",
                &wrong[..wrong.len().min(6)]
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Runs of `Pair` (or atomic batches of two writes) through the nodes of
/// `via`, one leaf each, until `during` returns and `tail` ms after.
fn pairs(fleet: &Fleet, via: &[usize], batch: bool, tail: u64, during: impl FnOnce()) -> Vec<(usize, Told)> {
    let stop = AtomicBool::new(false);
    let leaves = fleet.leaves.load(Ordering::Relaxed);
    let nodes: Vec<Arc<Node>> = via.iter().map(|i| fleet.n(*i)).collect();
    std::thread::scope(|sc| {
        let hs: Vec<_> = nodes
            .iter()
            .enumerate()
            .map(|(w, n)| {
                let (stop, count) = (&stop, nodes.len());
                sc.spawn(move || {
                    let mut told = Vec::new();
                    let mut k = w;
                    while !stop.load(Ordering::Relaxed) && k < leaves {
                        let r = format!("R{k}");
                        let t = if batch {
                            let part = |id: &str, cube: &str| {
                                json!({ "id": id, "atomicityGroup": "g", "method": "POST", "url": format!("Cubes('{cube}')/{SCHEMA_ALIAS}.Update"),
                                    "headers": { "Content-Type": "application/json" }, "body": update(&r, "Sales", json!(k + 1)) })
                            };
                            let (s, b) = n.call("POST", "/$batch", Some(json!({ "requests": [part("1", "K0"), part("2", "K1")] })));
                            let statuses: Vec<u64> = b["responses"].as_array().map_or(vec![], |r| r.iter().map(|r| r["status"].as_u64().unwrap_or(0)).collect());
                            match (s, statuses.as_slice()) {
                                (200, [204, 204]) => Told::Made,
                                // (One part made and the other not would be half a transaction said out loud.)
                                (200, [x, y]) if (*x == 204) != (*y == 204) && *x != 424 && *y != 424 => {
                                    panic!("an atomic group answered {b}")
                                }
                                _ => Told::Unknown,
                            }
                        } else {
                            match n.run("Pair", json!([{ "Name": "pRegion", "Value": r }, { "Name": "pValue", "Value": k + 1 }])) {
                                Told::Made => Told::Made,
                                _ => Told::Unknown,
                            }
                        };
                        told.push((k, t));
                        k += count;
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    told
                })
            })
            .collect();
        during();
        std::thread::sleep(Duration::from_millis(tail));
        stop.store(true, Ordering::Relaxed);
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    })
}

/// Processes that write a cell in each of two cubes of different shards
/// run through two nodes while the node leading one of the shards stops:
/// of every run both cells are there or neither, on every node; both of
/// a run that said it completed. The same once the stopped node is back.
#[test]
fn runs_over_two_shards_while_a_shards_leader_stops_are_whole() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 2, 600);
    let victim = fleet.two_shards();
    let told = pairs(&fleet, &fleet.others(victim), false, 1500, || {
        std::thread::sleep(Duration::from_millis(300));
        fleet.stop(victim);
    });
    assert!(told.iter().filter(|t| t.1 == Told::Made).count() > 10, "few runs completed");
    fleet.pairs_whole(&told);
    fleet.start(victim);
    fleet.pairs_whole(&told);
}

/// The same with atomic batches (`atomicityGroup`) of two cell writes:
/// no group is answered or applied in part while a shard's leader stops.
#[test]
fn atomic_batches_over_two_shards_while_a_shards_leader_stops_are_whole() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 2, 600);
    let victim = fleet.two_shards();
    let told = pairs(&fleet, &fleet.others(victim), true, 1500, || {
        std::thread::sleep(Duration::from_millis(300));
        fleet.stop(victim);
    });
    assert!(told.iter().filter(|t| t.1 == Told::Made).count() > 10, "few batches were made");
    fleet.pairs_whole(&told);
    fleet.start(victim);
    fleet.pairs_whole(&told);
}

/// The node that runs the transactions is killed in the middle of them
/// (it coordinates the two shards' commits, and leads one of the
/// shards): what it had prepared and not finished is finished by the
/// shards' leaders as the catalog decided, or dropped, and no run is
/// left applied in one cube only. The same when the killed node is back.
#[test]
fn the_node_running_transactions_over_two_shards_is_killed() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 2, 600);
    let victim = fleet.two_shards();
    let node = fleet.n(victim);
    let stop = AtomicBool::new(false);
    let made = AtomicUsize::new(0);
    let mut told = Vec::new();
    std::thread::scope(|sc| {
        let (node, stop, made) = (&node, &stop, &made);
        let h = sc.spawn(move || {
            let mut told = Vec::new();
            for k in 0..600 {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let t = node.run(
                    "Pair",
                    json!([{ "Name": "pRegion", "Value": format!("R{k}") }, { "Name": "pValue", "Value": k + 1 }]),
                );
                if t == Told::Made {
                    made.fetch_add(1, Ordering::Relaxed);
                }
                told.push((k, t));
            }
            told
        });
        // Cut off once ten runs are answered, or after a while if they
        // never are (the count is checked below). (A fixed 400 ms let five
        // or fewer through on a loaded machine.)
        let deadline = Instant::now() + Duration::from_secs(20);
        while made.load(Ordering::Relaxed) < 10 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Cut off first: what the runs are told from here on is not known
        // to be true of the cluster (the node may answer from its own state).
        fleet.isolate(victim);
        stop.store(true, Ordering::Relaxed);
        told = h.join().unwrap();
        // The last run was in flight when the node was cut off.
        if let Some(last) = told.last_mut() {
            last.1 = Told::Unknown;
        }
        fleet.image(victim);
        fleet.rejoin(victim);
    });
    drop(node);
    assert!(told.iter().filter(|t| t.1 == Told::Made).count() > 5, "few runs completed");
    let told: Vec<(usize, Told)> =
        told.into_iter().map(|(k, t)| (k, if t == Told::Made { t } else { Told::Unknown })).collect();
    fleet.pairs_whole(&told);
    fleet.start(victim);
    fleet.pairs_whole(&told);
}

/// Runs that write two shards and then fail (`ProcessError`) or roll
/// back (`ProcessRollback`), through every node, while the leader of one
/// of the shards is cut off and let back: no cell of any of them is ever
/// written, on any node.
#[test]
fn failed_runs_over_two_shards_leave_nothing_while_a_leader_is_cut_off() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 2, 300);
    let victim = fleet.two_shards();
    let shard = fleet.shard("K1");
    let stop = AtomicBool::new(false);
    let nodes = fleet.up();
    let mut ran = 0;
    std::thread::scope(|sc| {
        let hs: Vec<_> = nodes
            .iter()
            .enumerate()
            .map(|(w, n)| {
                let stop = &stop;
                sc.spawn(move || {
                    let mut k = w;
                    while !stop.load(Ordering::Relaxed) && k < 300 {
                        let params = json!([{ "Name": "pRegion", "Value": format!("R{k}") }, { "Name": "pValue", "Value": k + 1 },
                            { "Name": "pFail", "Value": 1 + k % 2 }]);
                        let (s, b) = n.call("POST", concat!("/Processes('Pair')/", schema_alias!(), ".ExecuteWithReturn"), Some(json!({ "Parameters": params })));
                        assert!(
                            b["ProcessExecuteStatusCode"] != "CompletedSuccessfully",
                            "a run that fails said it completed: {s} {b}"
                        );
                        k += 3;
                    }
                    k / 3
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(300));
        fleet.isolate(victim);
        wait_until("a leader among the others", || fleet.others(victim).iter().any(|o| fleet.n(*o).leads(Some(shard))));
        fleet.rejoin(victim);
        std::thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        ran = hs.into_iter().map(|h| h.join().unwrap()).sum();
    });
    assert!(ran > 10, "few runs: {ran}");
    fleet.no_prepared();
    fleet.settle();
    for n in &nodes {
        for cube in ["K0", "K1"] {
            let written: Vec<usize> = (0..300).filter(|k| n.own(cube, &format!("R{k}"), "Sales") != 0.0).collect();
            assert!(written.is_empty(), "{}: cells of failed runs in {cube}: {written:?}", IDS[n.me]);
        }
    }
}

/// Atomic batches that make an element and write a cell (a model change
/// and a cell write: decided through the catalog, applied by a shard)
/// while the catalog's leader stops: on every node the element and the
/// cell are both there or both not; both, of a batch answered as made.
#[test]
fn a_model_change_and_a_cell_write_in_one_transaction_while_the_catalog_leader_stops() {
    let fleet = Fleet::new(3, 3);
    fleet.model(3, 1, 300);
    let leader = fleet.leader(None);
    let via: Vec<Arc<Node>> = fleet.others(leader).iter().map(|i| fleet.n(*i)).collect();
    let stop = AtomicBool::new(false);
    let mut told: Vec<(usize, Told)> = Vec::new();
    std::thread::scope(|sc| {
        let hs: Vec<_> = via
            .iter()
            .enumerate()
            .map(|(w, n)| {
                let stop = &stop;
                sc.spawn(move || {
                    let mut told = Vec::new();
                    let mut k = w;
                    while !stop.load(Ordering::Relaxed) && k < 300 {
                        let requests = json!([
                            { "id": "1", "atomicityGroup": "g", "method": "POST", "url": "Dimensions('Measure')/Hierarchies('Measure')/Elements",
                              "headers": { "Content-Type": "application/json" }, "body": { "Name": format!("Extra{k}") } },
                            { "id": "2", "atomicityGroup": "g", "method": "POST", "url": concat!("Cubes('K0')/", schema_alias!(), ".Update"),
                              "headers": { "Content-Type": "application/json" }, "body": update(&format!("R{k}"), "Sales", json!(k + 1)) },
                        ]);
                        let (s, b) = n.call("POST", "/$batch", Some(json!({ "requests": requests })));
                        let made = s == 200
                            && b["responses"].as_array().is_some_and(|r| r.len() == 2 && r[0]["status"] == 201 && r[1]["status"] == 204);
                        told.push((k, if made { Told::Made } else { Told::Unknown }));
                        k += 2;
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    told
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(300));
        fleet.stop(leader);
        std::thread::sleep(Duration::from_millis(1500));
        stop.store(true, Ordering::Relaxed);
        told = hs.into_iter().flat_map(|h| h.join().unwrap()).collect();
    });
    drop(via);
    assert!(told.iter().filter(|t| t.1 == Told::Made).count() > 5, "few batches were made: {told:?}");
    fleet.start(leader);
    fleet.no_prepared();
    fleet.settle();
    let up = fleet.up();
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let mut wrong = Vec::new();
        for (k, t) in &told {
            let seen: Vec<(bool, bool)> = up
                .iter()
                .map(|n| {
                    let model = n.db().model();
                    let element = model
                        .resolve(model.cube("K0").unwrap(), &["R0".into(), format!("Extra{k}").as_str().into()])
                        .is_ok();
                    (element, n.own("K0", &format!("R{k}"), "Sales") == (*k + 1) as f64)
                })
                .collect();
            let whole = seen.iter().all(|s| *s == seen[0]) && seen[0].0 == seen[0].1;
            if !whole || (*t == Told::Made && !seen[0].0) {
                wrong.push(format!("Extra{k}/R{k} ({t:?}): (element, cell) {seen:?}"));
            }
        }
        if wrong.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "transactions applied in part, or acknowledged and missing: {:?}",
            &wrong[..wrong.len().min(6)]
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A cube is made and written while a node is down, and the logs behind
/// both are purged, so the node is brought back by two snapshots: the
/// catalog's (which has the cube) and the shard's (which has its cells).
/// They come from two leaders, in either order; here the shard's comes
/// first (the link to the catalog's leader is down a little longer): its
/// install waits for the node's catalog to reach the one it was taken
/// with. The node must end with the cube's cells either way.
///
/// Before the cube is made, every shard's log is purged past what the node
/// holds by writes to cubes it knows. An entry of a shard's log can reach
/// the node after it is back although its leader had purged it since: the
/// leader read it for the node while the node was down and sent it late
/// (its thread was starved for seconds on a loaded machine). Had that
/// entry been the new cube's first write, the node would have applied it
/// first, waiting for its catalog, with the snapshot behind it. Now such
/// an entry is one the node applies with the catalog it has, and what
/// follows is the snapshot. A run where the snapshot still is not the
/// first to arrive is done again, and the test fails if no run took the
/// snapshot first.
#[test]
fn a_cube_made_while_a_node_was_down_arrives_whole_when_the_shards_snapshot_comes_first() {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 0, 30);
    // A cube on every shard, made and written while every node is up.
    let shards = fleet.n(0).db().shard_count();
    let mut known = std::collections::BTreeMap::new();
    {
        let a = fleet.n(fleet.leader(None));
        for k in 0..30 {
            if known.len() == shards as usize {
                break;
            }
            let name = format!("Known{k}");
            a.ok_again("POST", "/Cubes", cube(&name));
            a.ok_again("POST", &format!("/Cubes('{name}')/{SCHEMA_ALIAS}.Update"), update("R0", "Units", json!(1)));
            known.entry(fleet.shard(&name)).or_insert(name);
        }
    }
    assert_eq!(known.len(), shards as usize, "no cube on every shard: {known:?}");
    let mut next = 0;
    let mut paths = Vec::new();
    for run in 0..5 {
        fleet.settle();
        let cat = fleet.leader(None);
        // (A node that leads neither the catalog nor, below, the cube's shard.)
        let away = (0..3).rev().find(|i| *i != cat).unwrap();
        fleet.stop(away);
        let a = fleet.n(cat);
        // Every shard's log purged on every running node past what the node
        // holds, by writes it can apply with its catalog (the model has not
        // changed since it stopped): a write the leaders send it by log now
        // is one of these, and the new cube's cells come by snapshot.
        for (shard, base) in &known {
            let up = fleet.up();
            let held = up.iter().map(|n| n.db().applied_lsn(Some(*shard))).max().unwrap();
            for i in 0..12 {
                a.ok_again(
                    "POST",
                    &format!("/Cubes('{base}')/{SCHEMA_ALIAS}.Update"),
                    update(&format!("R{i}"), "Units", json!(run * 100 + i)),
                );
            }
            for n in &up {
                fleet.purged_past(n.me, &format!("shard-{shard}"), held);
            }
        }
        // A cube on a shard that another node than the catalog's leader leads.
        let mut made = None;
        for _ in 0..6 {
            let name = format!("Late{next}");
            next += 1;
            a.ok_again("POST", "/Cubes", cube(&name));
            let shard = fleet.shard(&name);
            // (Its group starts with its first write.)
            a.ok_again("POST", &format!("/Cubes('{name}')/{SCHEMA_ALIAS}.Update"), update("R0", "Units", json!(1)));
            let leader = fleet.leader(Some(shard));
            if leader != cat && leader != away {
                made = Some((name, shard, leader));
                break;
            }
        }
        let Some((name, shard, leader)) = made else {
            // (No shard is led by another running node than the catalog's
            // leader: not this run.)
            paths.push((false, None));
            fleet.start(away);
            continue;
        };
        // (The node stopped has no more of the shard's log than this.)
        let held = fleet.n(leader).db().applied_lsn(Some(shard));
        let mut ledger = Ledger::default();
        ledger.fill_again(&fleet, &[cat, leader], &name, 0..20);
        for i in 0..8 {
            a.ok_again("POST", "/Dimensions", dim(&format!("Spare{run}x{i}"), &["x"]));
        }
        fleet.purged(cat, "catalog");
        // (Past what the node holds: a purge from before it stopped left the
        // entries it needs, and the shard's log came first, not a snapshot.)
        fleet.purged_past(leader, &format!("shard-{shard}"), held);
        drop(a);
        // The node starts without its link to the catalog's leader: the
        // shard's snapshot is the first to arrive.
        fleet.cut(away, cat);
        let group = fleet.folder(away).join("raft").join(format!("shard-{shard}"));
        let back = fleet.start(away);
        // (Written as the install begins, before the database takes it; the
        // other once it is installed.) Only these show the shard's snapshot
        // taken first: entries of its log the node still had to apply are
        // no snapshot. Either counts only past what the node held: a
        // snapshot from before the cube's first write (one sent before the
        // last purge, or one the node builds itself every few entries
        // applied) does not carry its cells.
        let installing_past = |held: u64| {
            std::fs::read(group.join("snapshot.installing"))
                .ok()
                .and_then(|b| ciborium::from_reader::<Option<saltydb_server::raft::LogId>, _>(&b[..]).ok())
                .flatten()
                .is_some_and(|l| l.index > held)
        };
        let installed_past = |held: u64| {
            std::fs::read(group.join("snapshot.meta"))
                .ok()
                .and_then(|b| {
                    ciborium::from_reader::<(saltydb_server::raft::SnapshotMeta, String, String), _>(&b[..]).ok()
                })
                .and_then(|(meta, _, _)| meta.last_log_id)
                .is_some_and(|l| l.index > held)
        };
        // (Generous: on a loaded machine the leader's next try, the
        // snapshot's build and its sending take seconds.)
        let began = Instant::now();
        let first = loop {
            if installing_past(held) || installed_past(held) {
                break true;
            }
            if began.elapsed() > Duration::from_secs(30) {
                break false;
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        let groups = back.status().map(|s| s["Groups"].clone());
        paths.push((first, groups));
        assert!(back.db().model().cube(&name).is_err(), "the catalog came first: the test did not order the snapshots");
        fleet.mend_all();
        wait_until("the cube on the node", || back.db().model().cube(&name).is_ok());
        ledger.check(&fleet, &name);
        drop(back);
        if first {
            break;
        }
    }
    assert!(paths.iter().any(|p| p.0), "no run took the shard's snapshot first: {paths:?}");
}

/// A node is stopped while it installs the snapshot of a shard held in
/// run files (90,000 cells; the node was down while they were written,
/// and the log behind them is purged). It has written no checkpoint yet,
/// and is stopped once it has run files no checkpoint names: as the
/// install takes the snapshot's parts as run files (or as it builds a
/// snapshot of its own, where it caught up from the log). Started again it
/// must open its database and end with the shard's cells: the install is
/// done again or carried on, not left half made.
#[test]
fn a_node_stopped_while_it_installs_a_snapshot_of_runs_starts_again() {
    let fleet = Fleet::snapshotting(3, 3);
    fleet.model(3, 0, 300);
    let a = fleet.n(0);
    let slots: Vec<String> = (1..=300).map(|i| format!("S{i}")).collect();
    a.ok_again("POST", "/Dimensions", dim("Slot", &slots.iter().map(String::as_str).collect::<Vec<_>>()));
    a.ok_again(
        "POST",
        "/Cubes",
        json!({ "Name": "Grid", "Dimensions@odata.bind": ["Dimensions('Region')", "Dimensions('Slot')"] }),
    );
    a.ok_again(
        "POST",
        "/Processes",
        json!({ "Name": "FillGrid", "PrologProcedure":
        "i = 0;\nWHILE(i < 300);\n j = 1;\n WHILE(j <= 300);\n  CellPutN(i * 1000 + j, 'Grid', 'R' | NumberToString(i), 'S' | NumberToString(j));\n  j = j + 1;\n END;\n i = i + 1;\nEND;" }),
    );
    fleet.settle();
    fleet.stop(2);
    assert_eq!(a.run("FillGrid", json!([])), Told::Made);
    let cell = |r: &str, s: &str| {
        json!([
            format!("Dimensions('Region')/Hierarchies('Region')/Elements('{r}')"),
            format!("Dimensions('Slot')/Hierarchies('Slot')/Elements('{s}')")
        ])
    };
    for i in 0..12 {
        a.ok_again(
            "POST",
            concat!("/Cubes('Grid')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": cell("R7", "S9") }], "Value": 0.5 + f64::from(i) }),
        );
    }
    let shard = fleet.shard("Grid");
    fleet.purged(fleet.leader(Some(shard)), &format!("shard-{shard}"));
    drop(a);
    let own = |n: &Node| {
        let model = n.db().model();
        let grid = model.cube("Grid").unwrap();
        let coords = model.resolve(grid, &["R5".into(), "S5".into()]).unwrap();
        grid.stored_now(&coords, false)
    };
    // The node starts, and stops when it has begun to write run files
    // (the list of those no checkpoint names is written first, and removed
    // once a checkpoint names them).
    let mark = fleet.folder(2).join("runs.unnamed");
    fleet.start(2);
    let began = Instant::now();
    while !mark.exists() {
        assert!(began.elapsed() < Duration::from_secs(30), "the node wrote no run file");
        std::thread::yield_now();
    }
    fleet.slots[2].lock().unwrap().take().unwrap().halt();
    // (Whatever of the stopped node was still at work has ended.)
    std::thread::sleep(Duration::from_millis(3000));
    match Registry::open(&fleet.config(2)) {
        Ok(opened) => opened.shutdown(),
        Err(e) => panic!("the node does not open its database again: {e}"),
    }
    std::thread::sleep(Duration::from_millis(300));
    let back = fleet.start(2);
    wait_until("the shard's cells on the node", || own(&back) == CellValue::Number(5005.0));
    wait_until("the last write on the node", || {
        let model = back.db().model();
        let grid = model.cube("Grid").unwrap();
        let coords = model.resolve(grid, &["R7".into(), "S9".into()]).unwrap();
        grid.stored_now(&coords, false) == CellValue::Number(11.5)
    });
}
