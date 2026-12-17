//! Adversarial tests of clusters: nodes stopped and started while clients
//! write through every node, leaders lost mid-write, cubes moved between
//! shards under writers, requests sent to whichever node, readers on
//! copies checking that no transaction is seen half. Every test bounds its
//! running time; acknowledged writes must all be there at the end.

use saltydb_server::schema_alias;

use saltydb_server::compat::SCHEMA_ALIAS;

use saltydb_server::testkit::http::{self, Answered};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
}

impl Cluster {
    fn new(nodes: usize, replicas: u32) -> Cluster {
        Cluster {
            replicas,
            rt: tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap(),
            peer_ports: (0..nodes).map(|_| free_port()).collect(),
            http_ports: (0..nodes).map(|_| free_port()).collect(),
        }
    }

    fn config(&self, me: usize, dir: &Path) -> Config {
        let ids = ["a", "b", "c", "d"];
        let mut cfg = Config::default();
        let mut db = DatabaseConfig::in_dir("SalTyDB", dir.join(ids[me]));
        db.storage.sync_mode = SyncMode::Never;
        cfg.databases = vec![db];
        cfg.cluster = Some(ClusterConfig {
            node_id: ids[me].into(),
            catalog_node: "a".into(),
            secret: saltydb_server::testkit::cluster_secret().into(),
            secret_file: None,
            shards: 0,
            replicas: self.replicas,
            snapshot_every_entries: 0,
            snapshot_after_log_mb: 0,
            log_entries_to_keep: 1000,
            listen: None,
            follower_reads: true,
            election_timeout_ms: 0,
            tls: None,
            allow_unencrypted: false,
            nodes: (0..self.peer_ports.len())
                .map(|i| ClusterNode {
                    id: ids[i].into(),
                    address: format!("127.0.0.1:{}", self.peer_ports[i]),
                    shards: vec![],
                    failure_domain: None,
                })
                .collect(),
        });
        cfg
    }

    fn start(&self, me: usize, dir: &Path) -> Node {
        let registry = Arc::new(Registry::open(&self.config(me, dir)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match registry.start_cluster() {
                Ok(()) => break,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("cannot start cluster node: {e}"),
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
        Node {
            registry,
            http: format!("http://127.0.0.1:{port}/api/v1"),
            server,
            agent: http::config().timeout_global(Some(Duration::from_secs(60))).build().new_agent(),
        }
    }

    /// Nodes 0..n started, a model of Region (R0..R9 under Total) and
    /// Measure (Sales, Units), and cubes K0..Kk, replicated everywhere.
    fn model(&self, dir: &Path, n: usize, cubes: usize) -> Vec<Node> {
        let nodes: Vec<Node> = (0..n).map(|i| self.start(i, dir)).collect();
        let regions: Vec<String> = (0..10).map(|i| format!("R{i}")).collect();
        let refs: Vec<&str> = regions.iter().map(String::as_str).collect();
        // (Just started, the catalog may have no leader for a moment: a
        // change is then refused, 503, and not taken. The first is tried
        // again until there is one.)
        let mut first = (0, Value::Null);
        wait_until("a leader of the catalog", || {
            first = nodes[0].call("POST", "/Dimensions", Some(dim("Region", &refs)));
            first.0 != 503
        });
        assert_eq!(first.0, 201, "{}", first.1);
        nodes[0].ok("POST", "/Dimensions", dim("Measure", &["Sales", "Units"]));
        for k in 0..cubes {
            nodes[0].ok("POST", "/Cubes", cube(&format!("K{k}")));
        }
        wait_until("catalog replication", || nodes.iter().all(|x| x.db().last_lsn() == nodes[0].db().last_lsn()));
        nodes
    }
}

impl Node {
    fn stop(self) {
        self.server.abort();
        self.registry.shutdown();
        std::thread::sleep(Duration::from_millis(700));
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
        assert!((200..300).contains(&s), "{method} {path} on {}: {s} {v}", self.http);
        v
    }

    fn db(&self) -> Arc<saltydb_core::Database> {
        self.registry.default_db().clone()
    }

    fn try_mdx(&self, q: &str) -> Option<Vec<Value>> {
        let (s, v) = self.call("POST", "/ExecuteMDX?$expand=Cells($select=Value)", Some(json!({ "MDX": q })));
        (s == 201).then(|| v["Cells"].as_array().unwrap().iter().map(|c| c["Value"].clone()).collect())
    }

    fn write(&self, cube: &str, region: &str, m: &str, v: f64) -> u16 {
        self.call("POST", &format!("/Cubes('{cube}')/{SCHEMA_ALIAS}.Update"), Some(update(region, m, v))).0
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

fn update(region: &str, m: &str, value: f64) -> Value {
    json!({ "Cells": [{ "Tuple@odata.bind": [
        format!("Dimensions('Region')/Hierarchies('Region')/Elements('{region}')"),
        format!("Dimensions('Measure')/Hierarchies('Measure')/Elements('{m}')")
    ] }], "Value": value })
}

fn cell_q(cube: &str, region: &str, m: &str) -> String {
    format!("SELECT {{[Region].[Region].[{region}]}} ON 0 FROM [{cube}] WHERE ([Measure].[Measure].[{m}])")
}

#[track_caller]
fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Every node reads `want` for a query (eventually).
#[track_caller]
fn all_read(nodes: &[&Node], q: &str, want: Value) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let seen: Vec<Option<Vec<Value>>> = nodes.iter().map(|n| n.try_mdx(q)).collect();
        if seen.iter().all(|v| {
            v.as_ref().is_some_and(|v| v[0] == want || (v[0].as_f64().is_some() && v[0].as_f64() == want.as_f64()))
        }) {
            return;
        }
        assert!(Instant::now() < deadline, "{q}: every node should read {want}; they read {seen:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// As `within`, saying on a hang what `progress` says.
#[track_caller]
fn within_saying<T: Send + 'static>(
    secs: u64,
    f: impl FnOnce() -> T + Send + 'static,
    progress: impl Fn() -> String,
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        let _ = tx.send(r);
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(Ok(v)) => v,
        Ok(Err(p)) => std::panic::resume_unwind(p),
        Err(_) => panic!("HANG: did not finish within {secs} s: {}", progress()),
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

/// Writers, one per (node, region), each setting its cell to a rising
/// count for `ms`: the last count each had acknowledged.
fn writers(
    nodes: &Arc<Vec<Node>>,
    cube: &'static str,
    ms: u64,
    during: impl FnOnce(&Arc<Vec<Node>>) + Send + 'static,
) -> Vec<u64> {
    let nodes = nodes.clone();
    within(120, "writers", move || {
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            let hs: Vec<_> = (0..nodes.len())
                .map(|i| {
                    let (nodes, stop) = (&nodes, &stop);
                    sc.spawn(move || {
                        let mut last = 0;
                        let mut n = 0;
                        let region = format!("R{i}");
                        let began = Instant::now();
                        // A writer told to stop before any write was made
                        // (elections and moves can take the whole time on a
                        // slow machine) goes on until one is, for a while.
                        while !stop.load(Ordering::Relaxed) || (last == 0 && began.elapsed() < Duration::from_secs(60))
                        {
                            n += 1;
                            match nodes[i].write(cube, &region, "Sales", n as f64) {
                                204 => last = n,
                                0 => panic!("the connection to node {i} broke"),
                                _ => std::thread::sleep(Duration::from_millis(5)),
                            }
                        }
                        last
                    })
                })
                .collect();
            let started = Instant::now();
            during(&nodes);
            let left = Duration::from_millis(ms).saturating_sub(started.elapsed());
            std::thread::sleep(left);
            stop.store(true, Ordering::Relaxed);
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        })
    })
}

fn stop_all(nodes: Arc<Vec<Node>>) {
    let nodes = Arc::try_unwrap(nodes).ok().expect("one owner");
    for n in nodes {
        n.stop();
    }
}

#[test]
fn writes_through_every_node_all_land_on_every_node() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes = Arc::new(cl.model(dir.path(), 3, 2));
    let last = writers(&nodes, "K0", 2000, |_| {});
    let refs: Vec<&Node> = nodes.iter().collect();
    for (i, n) in last.iter().enumerate() {
        assert!(*n > 0, "node {i} never wrote");
        all_read(&refs, &cell_q("K0", &format!("R{i}"), "Sales"), json!(*n));
    }
    all_read(&refs, &cell_q("K0", "Total", "Sales"), json!(last.iter().sum::<u64>()));
    drop(refs);
    stop_all(nodes);
}

#[test]
fn model_changes_through_one_node_while_another_writes() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes = Arc::new(cl.model(dir.path(), 3, 1));
    let last = writers(&nodes, "K0", 2000, |nodes| {
        for i in 0..15 {
            nodes[2].ok(
                "POST",
                "/Dimensions('Region')/Hierarchies('Region')/Elements",
                json!({ "Name": format!("X{i}"), "Type": "Numeric" }),
            );
            nodes[1].ok("POST", "/Dimensions", dim(&format!("Extra{i}"), &["e"]));
        }
    });
    let refs: Vec<&Node> = nodes.iter().collect();
    for (i, n) in last.iter().enumerate() {
        all_read(&refs, &cell_q("K0", &format!("R{i}"), "Sales"), json!(*n));
    }
    wait_until("the model everywhere", || nodes.iter().all(|n| n.db().model().dimension("Extra14").is_ok()));
    drop(refs);
    stop_all(nodes);
}

#[test]
fn a_node_restarted_while_others_write_catches_up() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let mut nodes = cl.model(dir.path(), 3, 2);
    let c = nodes.pop().unwrap();
    c.stop();
    let nodes = Arc::new(nodes);
    let last = writers(&nodes, "K1", 1500, |_| {});
    let c = cl.start(2, dir.path());
    let mut nodes = Arc::try_unwrap(nodes).ok().unwrap();
    nodes.push(c);
    let refs: Vec<&Node> = nodes.iter().collect();
    for (i, n) in last.iter().enumerate() {
        all_read(&refs, &cell_q("K1", &format!("R{i}"), "Sales"), json!(*n));
    }
    drop(refs);
    stop_all(Arc::new(nodes));
}

#[test]
fn the_leader_stopped_mid_write_loses_no_acknowledged_write() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes = cl.model(dir.path(), 3, 1);
    // Writers on b and c; a (leading the catalog and K0's shard) stops.
    let mut nodes = nodes;
    let a = nodes.remove(0);
    let rest = Arc::new(nodes);
    let a_slot = Arc::new(std::sync::Mutex::new(Some(a)));
    let a2 = a_slot.clone();
    let last = writers(&rest, "K0", 4000, move |_| {
        std::thread::sleep(Duration::from_millis(400));
        if let Some(a) = a2.lock().unwrap().take() {
            a.stop();
        }
    });
    let refs: Vec<&Node> = rest.iter().collect();
    for (i, n) in last.iter().enumerate() {
        assert!(*n > 0, "node {} never wrote", i + 1);
        all_read(&refs, &cell_q("K0", &format!("R{i}"), "Sales"), json!(*n));
    }
    let a = cl.start(0, dir.path());
    for (i, n) in last.iter().enumerate() {
        all_read(&[&a], &cell_q("K0", &format!("R{i}"), "Sales"), json!(*n));
    }
    drop(refs);
    a.stop();
    stop_all(rest);
}

/// The cube is moved from shard to shard for as long as the writers write:
/// what a writer was last told was written is what every node reads. (With
/// three moves at the start, the writers' last writes met no move: a write
/// that had waited for a move was taken for the shard the cube had left,
/// dropped and acknowledged, and one on its way when a move began was
/// applied after the move had copied the cube's cells.)
#[test]
fn a_cube_moved_between_shards_under_writers_keeps_every_write() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 2);
    let nodes = Arc::new(cl.model(dir.path(), 3, 1));
    let moved = Arc::new(AtomicU64::new(0));
    let made = moved.clone();
    let last = writers(&nodes, "K0", 3000, move |nodes| {
        let began = Instant::now();
        for k in 0.. {
            if began.elapsed() > Duration::from_millis(3000) {
                break;
            }
            let from = nodes[0].db().model().cube("K0").unwrap().shard();
            let to = (from + 1) % 3;
            let (s, b) = nodes[k % 3].call("POST", "/Cubes('K0')/saltydb.MoveToShard", Some(json!({ "Shard": to })));
            assert!(s == 204 || (400..500).contains(&s), "move {k}: {s} {b}");
            if s == 204 {
                made.fetch_add(1, Ordering::Relaxed);
            }
            wait_until("the move in every catalog", || {
                nodes.iter().all(|n| n.db().model().cube(&format!("{}K0", saltydb_core::MOVING_PREFIX)).is_err())
            });
        }
    });
    assert!(moved.load(Ordering::Relaxed) >= 3, "{} moves were made", moved.load(Ordering::Relaxed));
    let refs: Vec<&Node> = nodes.iter().collect();
    for (i, n) in last.iter().enumerate() {
        all_read(&refs, &cell_q("K0", &format!("R{i}"), "Sales"), json!(*n));
    }
    drop(refs);
    stop_all(nodes);
}

#[test]
fn two_moves_of_one_cube_at_once() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 2);
    let nodes = cl.model(dir.path(), 3, 1);
    nodes[0].ok("POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R1", "Sales", 11.0));
    let from = nodes[0].db().model().cube("K0").unwrap().shard();
    let nodes = Arc::new(nodes);
    let n2 = nodes.clone();
    let answers = within(90, "two moves", move || {
        std::thread::scope(|sc| {
            let h: Vec<_> = [1u32, 2]
                .into_iter()
                .map(|d| {
                    let n = &n2;
                    sc.spawn(move || {
                        n[d as usize].call(
                            "POST",
                            "/Cubes('K0')/saltydb.MoveToShard",
                            Some(json!({ "Shard": (from + d) % 3 })),
                        )
                    })
                })
                .collect();
            h.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
        })
    });
    for (s, b) in &answers {
        // (No leader for a moment, under load, is an answer too: what
        // follows checks that nothing is left half done.)
        assert!(*s == 204 || *s == 503 || (400..500).contains(s), "{s} {b}");
    }
    wait_until("no staging cube", || {
        nodes.iter().all(|n| n.db().model().cube(&format!("{}K0", saltydb_core::MOVING_PREFIX)).is_err())
    });
    let shards: Vec<u32> = nodes.iter().map(|n| n.db().model().cube("K0").unwrap().shard()).collect();
    wait_until("one shard in every catalog", || {
        let s: Vec<u32> = nodes.iter().map(|n| n.db().model().cube("K0").unwrap().shard()).collect();
        s.windows(2).all(|w| w[0] == w[1])
    });
    let _ = shards;
    let refs: Vec<&Node> = nodes.iter().collect();
    all_read(&refs, &cell_q("K0", "R1", "Sales"), json!(11));
    drop(refs);
    stop_all(nodes);
}

#[test]
fn moves_that_make_no_sense_are_refused() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(2, 2);
    let nodes = cl.model(dir.path(), 2, 1);
    for (path, body) in [
        ("/Cubes('K0')/saltydb.MoveToShard", json!({ "Shard": 999 })),
        ("/Cubes('K0')/saltydb.MoveToShard", json!({ "Shard": -1 })),
        ("/Cubes('K0')/saltydb.MoveToShard", json!({ "Shard": "x" })),
        ("/Cubes('K0')/saltydb.MoveToShard", json!({})),
        ("/Cubes('Nope')/saltydb.MoveToShard", json!({ "Shard": 0 })),
        ("/Cubes('}Cubes')/saltydb.MoveToShard", json!({ "Shard": 1 })),
        ("/saltydb.RemoveNode", json!({ "Node": "zz" })),
        ("/saltydb.AddNode", json!({ "Node": "", "Address": "" })),
    ] {
        let (s, b) = nodes[1].call("POST", path, Some(body));
        assert!(s != 0 && (s < 500 || b["error"].is_object()), "{path}: {s} {b}");
    }
    nodes[1].ok("POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R2", "Sales", 2.0));
    let refs: Vec<&Node> = nodes.iter().collect();
    all_read(&refs, &cell_q("K0", "Total", "Sales"), json!(2));
    drop(refs);
    for n in nodes {
        n.stop();
    }
}

#[test]
fn rebalancing_while_writers_write() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 2);
    let nodes = cl.model(dir.path(), 3, 4);
    for k in 0..4 {
        nodes[0].ok("POST", &format!("/Cubes('K{k}')/saltydb.MoveToShard"), json!({ "Shard": 0 }));
    }
    let nodes = Arc::new(nodes);
    let last = writers(&nodes, "K2", 3000, |nodes| {
        let (s, b) = nodes[1].call("POST", "/saltydb.Rebalance", Some(json!({ "Apply": true })));
        assert!(s < 300, "{s} {b}");
    });
    let refs: Vec<&Node> = nodes.iter().collect();
    for (i, n) in last.iter().enumerate() {
        all_read(&refs, &cell_q("K2", &format!("R{i}"), "Sales"), json!(*n));
    }
    drop(refs);
    stop_all(nodes);
}

#[test]
fn readers_on_copies_never_see_half_a_transfer() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes = cl.model(dir.path(), 3, 1);
    let mut vals = [100.0f64; 10];
    let updates: Vec<Value> = (0..10)
        .map(|i| json!({ "Tuple@odata.bind": [format!("Dimensions('Region')/Hierarchies('Region')/Elements('R{i}')"), "Dimensions('Measure')/Hierarchies('Measure')/Elements('Units')"], "Value": 100 }))
        .collect();
    nodes[0].ok("POST", concat!("/Cubes('K0')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    let nodes = Arc::new(nodes);
    let n2 = nodes.clone();
    let bad = within(120, "transfers", move || {
        let stop = AtomicBool::new(false);
        let bad = AtomicU64::new(0);
        let q = "SELECT {[Region].[Region].[Total], [Region].[Region].[R0], [Region].[Region].[R1], [Region].[Region].[R2], [Region].[Region].[R3], [Region].[Region].[R4], [Region].[Region].[R5], [Region].[Region].[R6], [Region].[Region].[R7], [Region].[Region].[R8], [Region].[Region].[R9]} ON 0 FROM [K0] WHERE ([Measure].[Measure].[Units])";
        std::thread::scope(|sc| {
            sc.spawn(|| {
                let mut k = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    let (i, j) = (k % 10, (k * 7 + 3) % 10);
                    k += 1;
                    if i == j {
                        continue;
                    }
                    vals[i] -= 3.0;
                    vals[j] += 3.0;
                    let body = json!({ "Updates": [
                        { "Tuple@odata.bind": [format!("Dimensions('Region')/Hierarchies('Region')/Elements('R{i}')"), "Dimensions('Measure')/Hierarchies('Measure')/Elements('Units')"], "Value": vals[i] },
                        { "Tuple@odata.bind": [format!("Dimensions('Region')/Hierarchies('Region')/Elements('R{j}')"), "Dimensions('Measure')/Hierarchies('Measure')/Elements('Units')"], "Value": vals[j] },
                    ] });
                    n2[k % 3].ok("POST", concat!("/Cubes('K0')/", schema_alias!(), ".UpdateCells"), body);
                }
            });
            for r in 0..3 {
                let (n2, stop, bad) = (&n2, &stop, &bad);
                sc.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        if let Some(v) = n2[r].try_mdx(q) {
                            let v: Vec<f64> = v.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect();
                            let sum: f64 = v[1..].iter().sum();
                            if (v[0] != 1000.0 || sum != 1000.0) && bad.fetch_add(1, Ordering::Relaxed) < 3 {
                                eprintln!("node {r}: total {} leaves {sum}", v[0]);
                            }
                        }
                    }
                });
            }
            std::thread::sleep(Duration::from_millis(2500));
            stop.store(true, Ordering::Relaxed);
        });
        bad.into_inner()
    });
    assert_eq!(bad, 0, "readers saw half a transfer");
    stop_all(nodes);
}

#[test]
fn processes_incrementing_from_every_node_with_a_node_restart() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes = cl.model(dir.path(), 3, 1);
    nodes[0].ok(
        "POST",
        "/Processes",
        json!({ "Name": "Bump", "PrologProcedure": "CellIncrementN(1, 'K0', 'R0', 'Units');" }),
    );
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    let mut nodes = nodes;
    let c = nodes.pop().unwrap();
    let nodes = Arc::new(nodes);
    let n2 = nodes.clone();
    let c_slot = Arc::new(std::sync::Mutex::new(Some(c)));
    let c2 = c_slot.clone();
    let ok = within(120, "bumps", move || {
        let ok = AtomicU64::new(0);
        std::thread::scope(|sc| {
            for n in n2.iter() {
                let ok = &ok;
                sc.spawn(move || {
                    for _ in 0..40 {
                        let (s, b) = n.call(
                            "POST",
                            concat!("/Processes('Bump')/", schema_alias!(), ".ExecuteWithReturn"),
                            Some(json!({})),
                        );
                        assert_ne!(s, 0, "{b}");
                        if b["ProcessExecuteStatusCode"] == "CompletedSuccessfully" {
                            ok.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
            sc.spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                if let Some(c) = c2.lock().unwrap().take() {
                    c.stop();
                }
            });
        });
        ok.into_inner()
    });
    let c = cl.start(2, dir.path());
    let refs: Vec<&Node> = nodes.iter().chain(std::iter::once(&c)).collect();
    all_read(&refs, &cell_q("K0", "R0", "Units"), json!(ok));
    drop(refs);
    c.stop();
    stop_all(nodes);
}

#[test]
fn the_same_dimension_made_through_every_node_at_once() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes = Arc::new(cl.model(dir.path(), 3, 0));
    for round in 0..5 {
        let n2 = nodes.clone();
        let statuses = within(60, "creates", move || {
            std::thread::scope(|sc| {
                let hs: Vec<_> = n2
                    .iter()
                    .enumerate()
                    .map(|(i, n)| {
                        sc.spawn(move || {
                            n.call("POST", "/Dimensions", Some(dim(&format!("Race{round}"), &[&format!("from{i}")]))).0
                        })
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
            })
        });
        assert_eq!(statuses.iter().filter(|s| **s == 201).count(), 1, "round {round}: {statuses:?}");
        wait_until("one dimension everywhere", || {
            let els: Vec<String> = nodes
                .iter()
                .map(|n| {
                    n.call(
                        "GET",
                        &format!("/Dimensions('Race{round}')/Hierarchies('Race{round}')/Elements?$select=Name"),
                        None,
                    )
                    .1
                    .to_string()
                })
                .collect();
            els.iter().all(|e| *e == els[0] && e.contains("from"))
        });
    }
    stop_all(nodes);
}

#[test]
fn a_cube_deleted_on_one_node_while_written_through_another() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes = Arc::new(cl.model(dir.path(), 3, 1));
    let n2 = nodes.clone();
    within(90, "delete under writes", move || {
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let s = n2[1].write("K0", "R1", "Sales", 1.0);
                    assert!(s == 204 || s == 404 || (400..500).contains(&s), "{s}");
                }
            });
            for _ in 0..5 {
                let (s, b) = n2[2].call("DELETE", "/Cubes('K0')", None);
                assert!(s == 204 || s == 404, "{s} {b}");
                n2[0].ok("POST", "/Cubes", cube("K0"));
                std::thread::sleep(Duration::from_millis(100));
            }
            stop.store(true, Ordering::Relaxed);
        });
    });
    nodes[0].ok("POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R3", "Sales", 3.0));
    let refs: Vec<&Node> = nodes.iter().collect();
    all_read(&refs, &cell_q("K0", "R3", "Sales"), json!(3));
    drop(refs);
    stop_all(nodes);
}

#[test]
fn a_whole_cluster_stopped_and_started_keeps_everything() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 2);
    let nodes = Arc::new(cl.model(dir.path(), 3, 3));
    let last = writers(&nodes, "K2", 1500, |_| {});
    stop_all(nodes);
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    let refs: Vec<&Node> = nodes.iter().collect();
    for (i, n) in last.iter().enumerate() {
        all_read(&refs, &cell_q("K2", &format!("R{i}"), "Sales"), json!(*n));
    }
    drop(refs);
    for n in nodes {
        n.stop();
    }
}

#[test]
fn a_rolling_restart_under_writers() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes = cl.model(dir.path(), 3, 1);
    let mut expected = std::collections::HashMap::new();
    let mut nodes: Vec<Option<Node>> = nodes.into_iter().map(Some).collect();
    for victim in [2usize, 1, 0] {
        nodes[victim].take().unwrap().stop();
        // The two others keep writing.
        for (i, n) in nodes.iter().enumerate() {
            if let Some(n) = n {
                for k in 0..10 {
                    let v = (victim * 100 + k) as f64;
                    let deadline = Instant::now() + Duration::from_secs(30);
                    loop {
                        let s = n.write("K0", &format!("R{i}"), "Units", v);
                        if s == 204 {
                            break;
                        }
                        assert!(s != 0 && Instant::now() < deadline, "write through node {i}: {s}");
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    expected.insert(i, v);
                }
            }
        }
        nodes[victim] = Some(cl.start(victim, dir.path()));
    }
    let nodes: Vec<Node> = nodes.into_iter().map(Option::unwrap).collect();
    let refs: Vec<&Node> = nodes.iter().collect();
    for (i, v) in &expected {
        all_read(&refs, &cell_q("K0", &format!("R{i}"), "Units"), json!(*v));
    }
    drop(refs);
    for n in nodes {
        n.stop();
    }
}

#[test]
fn malformed_requests_to_a_node_that_forwards_them() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(2, 2);
    let nodes = cl.model(dir.path(), 2, 1);
    let b = &nodes[1];
    for (m, p, body) in [
        ("POST", "/Dimensions", json!({ "Name": "" })),
        ("POST", "/Dimensions", json!(null)),
        ("POST", "/Cubes", json!({ "Name": "Bad", "Dimensions@odata.bind": ["Dimensions('Nope')"] })),
        (
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple": ["R1"] }], "Value": 1 }),
        ),
        (
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple": ["R1", "Sales"] }], "Value": { "x": 1 } }),
        ),
        ("POST", "/ExecuteMDX", json!({ "MDX": "SELECT {[Region].[Region].[R1" })),
        ("PATCH", "/Cubes('K0')", json!({ "Rules": "['Sales'] = N: ['Sales'] + 1;" })),
        ("POST", "/Processes", json!({ "Name": "Loop", "PrologProcedure": "ExecuteProcess('Loop');" })),
        ("POST", concat!("/Processes('Loop')/", schema_alias!(), ".ExecuteWithReturn"), json!({})),
    ] {
        let (s, v) = b.call(m, p, Some(body));
        assert!(s != 0 && (s < 500 || v["error"].is_object()), "{m} {p}: {s} {v}");
    }
    let q = cell_q("K0", "R1", "Sales");
    let (s, v) = b.call("POST", "/ExecuteMDX?$expand=Cells($select=Value)", Some(json!({ "MDX": q })));
    assert!(s != 0, "{v}");
    b.ok("PATCH", "/Cubes('K0')", json!({ "Rules": "" }));
    b.ok("POST", concat!("/Cubes('K0')/", schema_alias!(), ".Update"), update("R5", "Sales", 5.0));
    all_read(&[&nodes[0], b], &cell_q("K0", "Total", "Sales"), json!(5));
    for n in nodes {
        n.stop();
    }
}

#[test]
fn a_sandbox_written_through_one_node_and_published_through_another() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes = cl.model(dir.path(), 3, 1);
    nodes[1].ok("POST", "/Sandboxes", json!({ "Name": "SB", "IncludeInSandboxDimension": false }));
    let (s, v) = nodes[2].call(
        "POST",
        concat!("/Cubes('K0')/", schema_alias!(), ".Update?!sandbox=SB"),
        Some(update("R4", "Sales", 44.0)),
    );
    assert!(s == 204 || (400..500).contains(&s), "{s} {v}");
    let (p, v) = nodes[0].call("POST", concat!("/Sandboxes('SB')/", schema_alias!(), ".Publish"), Some(json!({})));
    assert!(p == 204 || (400..500).contains(&p), "{p} {v}");
    let refs: Vec<&Node> = nodes.iter().collect();
    if s == 204 && p == 204 {
        all_read(&refs, &cell_q("K0", "R4", "Sales"), json!(44));
    }
    drop(refs);
    for n in nodes {
        n.stop();
    }
}

#[test]
fn cluster_status_and_threads_answer_during_a_leader_change() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let mut nodes = cl.model(dir.path(), 3, 1);
    let a = nodes.remove(0);
    let rest = Arc::new(nodes);
    // Every group has reached the nodes that stay. (A group a node starts
    // is that node's alone until its first entry is with a majority: the
    // first second of a new cluster. Stopped then, the others have nothing
    // to elect a leader from until it is back, and no write was taken.)
    wait_until("every group is with the nodes that stay", || {
        rest.iter().all(|n| {
            let (s, status) = n.call("POST", "/saltydb.ClusterStatus", Some(json!({})));
            s == 200
                && status["Groups"]
                    .as_array()
                    .is_some_and(|g| g.iter().all(|g| !g["Leader"].is_null() && !g["LastLogIndex"].is_null()))
        })
    });
    let r2 = rest.clone();
    let h = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut broken = 0;
        while Instant::now() < deadline {
            for n in r2.iter() {
                for (m, p) in [("POST", "/saltydb.ClusterStatus"), ("GET", "/Threads"), ("GET", "/Cubes?$select=Name")]
                {
                    let (s, _) = n.call(m, p, if m == "POST" { Some(json!({})) } else { None });
                    if s == 0 {
                        broken += 1;
                    }
                }
            }
        }
        broken
    });
    std::thread::sleep(Duration::from_millis(300));
    a.stop();
    let broken = within(60, "status reader", move || h.join().unwrap());
    assert_eq!(broken, 0);
    // (Until the others have a leader again a write is answered 503, "not
    // sent": taken once they have.)
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (s, b) = rest[0].call(
            "POST",
            concat!("/Cubes('K0')/", schema_alias!(), ".Update"),
            Some(update("R0", "Sales", 1.0)),
        );
        if s < 300 && s != 0 {
            break;
        }
        if !(s == 503 && Instant::now() < deadline) {
            // (What each node left knows of the groups and their leaders.)
            let status: Vec<String> =
                rest.iter().map(|n| n.call("POST", "/saltydb.ClusterStatus", Some(json!({}))).1.to_string()).collect();
            panic!("{s} {b}\n{}", status.join("\n"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    stop_all(rest);
}

/// A cube moved from shard to shard for `ms`, through each node in turn;
/// the moves made.
fn moving(nodes: &[Node], cube: &str, ms: u64) -> u64 {
    let began = Instant::now();
    let mut made = 0;
    for k in 0.. {
        if began.elapsed() > Duration::from_millis(ms) {
            break;
        }
        let from = nodes[0].db().model().cube(cube).unwrap().shard();
        let to = (from + 1) % 3;
        let (s, _) = nodes[k % nodes.len()].call(
            "POST",
            &format!("/Cubes('{cube}')/saltydb.MoveToShard"),
            Some(json!({ "Shard": to })),
        );
        if s == 204 {
            made += 1;
        }
        let staging = format!("{}{cube}", saltydb_core::MOVING_PREFIX);
        let deadline = Instant::now() + Duration::from_secs(30);
        while nodes.iter().any(|n| n.db().model().cube(&staging).is_ok()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    made
}

/// Processes on every node add one to a cell while its cube is moved from
/// shard to shard: the cell holds one for every run that said it completed.
/// Not fewer (an increment lost with the cube's old shard) and not more (an
/// increment written again after a move that had written it). A run that
/// failed may or may not have added its one.
#[test]
fn increments_while_their_cube_moves_are_counted_once() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 2);
    let nodes = cl.model(dir.path(), 3, 1);
    nodes[0].ok(
        "POST",
        "/Processes",
        json!({ "Name": "Bump", "PrologProcedure": "CellIncrementN(1, 'K0', 'R0', 'Units');" }),
    );
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    let nodes = Arc::new(nodes);
    let n2 = nodes.clone();
    let (ok, unsure, moves) = within(180, "bumps under moves", move || {
        let (ok, unsure, stop) = (AtomicU64::new(0), AtomicU64::new(0), AtomicBool::new(false));
        let moves = std::thread::scope(|sc| {
            for n in n2.iter() {
                let (ok, unsure, stop) = (&ok, &unsure, &stop);
                sc.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let (s, b) = n.call(
                            "POST",
                            concat!("/Processes('Bump')/", schema_alias!(), ".ExecuteWithReturn"),
                            Some(json!({})),
                        );
                        assert_ne!(s, 0, "{b}");
                        if b["ProcessExecuteStatusCode"] == "CompletedSuccessfully" {
                            ok.fetch_add(1, Ordering::Relaxed);
                        } else {
                            unsure.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
            let moves = moving(&n2, "K0", 3000);
            stop.store(true, Ordering::Relaxed);
            moves
        });
        (ok.into_inner(), unsure.into_inner(), moves)
    });
    assert!(moves >= 3, "{moves} moves were made");
    assert!(ok > 0, "no run completed");
    let refs: Vec<&Node> = nodes.iter().collect();
    let q = cell_q("K0", "R0", "Units");
    let deadline = Instant::now() + Duration::from_secs(30);
    let has = loop {
        match refs[0].try_mdx(&q).and_then(|v| v.first().and_then(Value::as_f64)) {
            Some(v) if v as u64 >= ok => break v as u64,
            _ if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            other => panic!("{ok} runs completed ({unsure} failed, {moves} moves); the cell reads {other:?}"),
        }
    };
    assert!(has <= ok + unsure, "{ok} runs completed and {unsure} failed ({moves} moves); the cell holds {has}");
    all_read(&refs, &q, json!(has));
    drop(refs);
    stop_all(nodes);
}

/// A writer reads its cell back, through the node it wrote through, after
/// every write it was told was made, while the cube is moved from shard to
/// shard: it reads what it wrote, each time and not only at the end (a
/// write lost in the middle is covered by the next one).
#[test]
fn a_write_read_back_while_its_cube_moves_is_the_one_written() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 2);
    let nodes = Arc::new(cl.model(dir.path(), 3, 1));
    let n2 = nodes.clone();
    // (What a failure needs said: it came once under load, its message lost.)
    let progress = Arc::new([AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)]);
    let (p2, p3) = (progress.clone(), progress.clone());
    let (wrong, read, moves, last) = within_saying(
        180,
        move || {
            let progress = p2;
            let stop = AtomicBool::new(false);
            let wrong = std::sync::Mutex::new(Vec::new());
            let read = AtomicU64::new(0);
            let (moves, last) = std::thread::scope(|sc| {
                let writers: Vec<_> = (0..n2.len())
                    .map(|i| {
                        let (nodes, stop, wrong, read, progress) = (&n2, &stop, &wrong, &read, &progress);
                        sc.spawn(move || {
                            let (mut n, mut last) = (0u64, 0u64);
                            let region = format!("R{i}");
                            let q = cell_q("K0", &region, "Sales");
                            while !stop.load(Ordering::Relaxed) {
                                n += 1;
                                match nodes[i].write("K0", &region, "Sales", n as f64) {
                                    204 => {
                                        last = n;
                                        progress[0].fetch_add(1, Ordering::Relaxed);
                                    }
                                    0 => panic!("the connection to node {i} broke"),
                                    _ => {
                                        std::thread::sleep(Duration::from_millis(5));
                                        continue;
                                    }
                                }
                                // (A read that fails during a move says nothing.)
                                if let Some(v) = nodes[i].try_mdx(&q).and_then(|v| v.first().and_then(Value::as_f64)) {
                                    read.fetch_add(1, Ordering::Relaxed);
                                    progress[1].fetch_add(1, Ordering::Relaxed);
                                    if v as u64 != n {
                                        wrong.lock().unwrap().push((region.clone(), n, v));
                                    }
                                }
                            }
                            last
                        })
                    })
                    .collect();
                // (Moves go on until enough writes were read back: on a busy
                // machine three seconds of moves saw some thirty.)
                let began = Instant::now();
                let mut moves = moving(&n2, "K0", 3000);
                while (moves < 3 || progress[1].load(Ordering::Relaxed) <= 60)
                    && began.elapsed() < Duration::from_secs(90)
                {
                    moves += moving(&n2, "K0", 1000);
                }
                progress[2].store(moves + 1, Ordering::Relaxed);
                stop.store(true, Ordering::Relaxed);
                let last: Vec<u64> = writers.into_iter().map(|w| w.join().unwrap()).collect();
                (moves, last)
            });
            (wrong.into_inner().unwrap(), read.into_inner(), moves, last)
        },
        move || {
            let [written, read, moved] = &*p3;
            format!(
                "writers reading back: {} writes acknowledged, {} read back, {}",
                written.load(Ordering::Relaxed),
                read.load(Ordering::Relaxed),
                match moved.load(Ordering::Relaxed) {
                    0 => "the moves still under way".to_string(),
                    m => format!("{} moves made, the writers not stopping", m - 1),
                }
            )
        },
    );
    assert!(moves >= 3, "{moves} moves were made ({} writes acknowledged, {read} read back)", last.iter().sum::<u64>());
    assert!(read > 50, "{read} writes were read back ({moves} moves, last writes acknowledged {last:?})");
    assert!(
        wrong.is_empty(),
        "{} of {read} writes read back as another value ({moves} moves); the first (region, written, read): {:?}",
        wrong.len(),
        &wrong[..wrong.len().min(5)]
    );
    let refs: Vec<&Node> = nodes.iter().collect();
    for (i, n) in last.iter().enumerate() {
        all_read(&refs, &cell_q("K0", &format!("R{i}"), "Sales"), json!(*n));
    }
    drop(refs);
    stop_all(nodes);
}

/// A node stops while a cube is being moved from shard to shard under
/// writers (it led the catalog and the cube's shard at first): what the
/// writers on the other nodes were last told was written is what those
/// nodes read, and what the stopped node reads once it is back. A move may
/// fail meanwhile; none leaves the cube without its cells.
#[test]
fn a_node_stopped_while_a_cube_moves_under_writers() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let mut nodes = cl.model(dir.path(), 3, 1);
    let a = nodes.remove(0);
    let rest = Arc::new(nodes);
    let a_slot = Arc::new(std::sync::Mutex::new(Some(a)));
    let a2 = a_slot.clone();
    let last = writers(&rest, "K0", 5000, move |nodes| {
        std::thread::scope(|sc| {
            sc.spawn(|| {
                std::thread::sleep(Duration::from_millis(500));
                if let Some(a) = a2.lock().unwrap().take() {
                    a.stop();
                }
            });
            moving(nodes, "K0", 3500);
        });
    });
    let refs: Vec<&Node> = rest.iter().collect();
    for (i, n) in last.iter().enumerate() {
        assert!(*n > 0, "node {} never wrote", i + 1);
        all_read(&refs, &cell_q("K0", &format!("R{i}"), "Sales"), json!(*n));
    }
    let a = cl.start(0, dir.path());
    for (i, n) in last.iter().enumerate() {
        all_read(&[&a], &cell_q("K0", &format!("R{i}"), "Sales"), json!(*n));
    }
    drop(refs);
    a.stop();
    stop_all(rest);
}

/// The node that runs a cube's moves stops in the middle of them, under
/// writers on the other nodes: each move it began is made or is not, whole.
/// The other nodes agree on the cube's shard and read what the writers were
/// last told; another move, through one of them, clears what was left and
/// moves the cube with its cells; and the stopped node, back, reads the
/// same. (A move had two records to be made by, and one that stopped
/// between them left the cube on its new shard on some nodes only.)
#[test]
fn the_node_running_a_move_stopped_in_the_middle_of_it() {
    let _t = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let mut nodes = cl.model(dir.path(), 3, 1);
    let c = nodes.pop().unwrap();
    let c_http = c.http.clone();
    let rest = Arc::new(nodes);
    let c_slot = Arc::new(std::sync::Mutex::new(Some(c)));
    let c2 = c_slot.clone();
    // (A different moment of the moves each run.)
    let after = 150
        + u64::from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos()) % 400;
    let last = writers(&rest, "K0", 4000, move |nodes| {
        let stopped = AtomicBool::new(false);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                // Moves through c, one after another, until c is gone.
                let agent = http::config().timeout_global(Some(Duration::from_secs(20))).build().new_agent();
                while !stopped.load(Ordering::Relaxed) {
                    let from = nodes[0].db().model().cube("K0").unwrap().shard();
                    let _ = agent
                        .post(&format!("{c_http}/Cubes('K0')/saltydb.MoveToShard"))
                        .header("Content-Type", "application/json")
                        .send(&json!({ "Shard": (from + 1) % 3 }).to_string());
                }
            });
            std::thread::sleep(Duration::from_millis(after));
            if let Some(c) = c2.lock().unwrap().take() {
                c.stop();
            }
            stopped.store(true, Ordering::Relaxed);
        });
    });
    let refs: Vec<&Node> = rest.iter().collect();
    wait_until("one shard for the cube on the nodes that stayed", || {
        let s: Vec<u32> = refs.iter().map(|n| n.db().model().cube("K0").unwrap().shard()).collect();
        s.windows(2).all(|w| w[0] == w[1])
    });
    for (i, n) in last.iter().enumerate() {
        assert!(*n > 0, "node {i} never wrote");
        all_read(&refs, &cell_q("K0", &format!("R{i}"), "Sales"), json!(*n));
    }
    // Another move, through a node that stayed: made, with the cells.
    let from = refs[0].db().model().cube("K0").unwrap().shard();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (s, b) = refs[0].call("POST", "/Cubes('K0')/saltydb.MoveToShard", Some(json!({ "Shard": (from + 1) % 3 })));
        if s == 204 {
            break;
        }
        // (The cube may still be held for the move that stopped, for a lease.)
        assert!(Instant::now() < deadline, "the cube could not be moved again after {after} ms: {s} {b}");
        std::thread::sleep(Duration::from_millis(500));
    }
    wait_until("the move in every catalog", || {
        refs.iter().all(|n| {
            let m = n.db().model();
            m.cube("K0").unwrap().shard() == (from + 1) % 3
                && m.cube(&format!("{}K0", saltydb_core::MOVING_PREFIX)).is_err()
        })
    });
    for (i, n) in last.iter().enumerate() {
        all_read(&refs, &cell_q("K0", &format!("R{i}"), "Sales"), json!(*n));
    }
    let c = cl.start(2, dir.path());
    for (i, n) in last.iter().enumerate() {
        all_read(&[&c], &cell_q("K0", &format!("R{i}"), "Sales"), json!(*n));
    }
    drop(refs);
    c.stop();
    stop_all(rest);
}
