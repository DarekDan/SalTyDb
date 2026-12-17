//! Multi-node clusters (sharding stages S2/S3): real peer connections,
//! consensus groups and HTTP servers in one process.

use saltydb_server::schema_alias;

use saltydb_server::compat::SCHEMA_ALIAS;

use saltydb_server::testkit::http::{self, Answered};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use saltydb_core::config::SyncMode;
use saltydb_core::{CellWrite, Op};
use saltydb_server::config::DatabaseConfig;
use saltydb_server::config::{ClusterConfig, ClusterNode, Config};
use saltydb_server::{router, Registry};
use serde_json::{json, Value};

/// The tests that load their clusters take turns: side by side on one
/// machine they starve each other's consensus timers into elections.
static HEAVY: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    HEAVY.lock().unwrap_or_else(|e| e.into_inner())
}

use saltydb_server::testkit::free_port;

struct Node {
    registry: Arc<Registry>,
    http: String,
    server: tokio::task::JoinHandle<()>,
}

struct Cluster {
    rt: tokio::runtime::Runtime,
    peer_ports: Vec<u16>,
    http_ports: Vec<u16>,
    /// Nodes the configuration files name (the rest join later).
    configured: usize,
    replicas: u32,
    /// Consensus snapshot interval (0 = default).
    snapshot_every: u64,
    /// Log growth after which a snapshot is due, in MB (0 = default).
    snapshot_after_mb: u64,
    /// How the nodes sync their logs.
    sync: SyncMode,
    /// The folder of the nodes' certificates (`<id>/node.pem` ...), when
    /// the nodes speak TLS to each other.
    tls: Option<std::path::PathBuf>,
    /// `Engine.LogOldValues` on every node.
    old_values: bool,
}

impl Cluster {
    fn new(nodes: usize, replicas: u32) -> Cluster {
        Cluster {
            replicas,
            configured: nodes,
            snapshot_every: 0,
            snapshot_after_mb: 0,
            sync: SyncMode::Never,
            tls: None,
            old_values: false,
            rt: tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap(),
            peer_ports: (0..nodes).map(|_| free_port()).collect(),
            http_ports: (0..nodes).map(|_| free_port()).collect(),
        }
    }

    fn config(&self, me: usize, dir: &Path) -> Config {
        let ids = ["a", "b", "c", "d"];
        let mut cfg = Config::default();
        let mut db = DatabaseConfig::in_dir("SalTyDB", dir.join(ids[me]));
        db.storage.sync_mode = self.sync;
        db.engine.log_old_values = self.old_values;
        cfg.databases = vec![db];
        cfg.cluster = Some(ClusterConfig {
            node_id: ids[me].into(),
            catalog_node: "a".into(),
            secret: saltydb_server::testkit::cluster_secret().into(),
            secret_file: None,
            shards: 0,
            replicas: self.replicas,
            snapshot_every_entries: self.snapshot_every,
            snapshot_after_log_mb: self.snapshot_after_mb,
            log_entries_to_keep: if self.snapshot_every > 0 { 0 } else { 1000 },
            listen: None,
            follower_reads: true,
            election_timeout_ms: 0,
            allow_unencrypted: false,
            tls: self.tls.as_ref().map(|d| {
                let file = |name: &str| d.join(ids[me]).join(name).to_string_lossy().into_owned();
                saltydb_server::config::ClusterTlsConfig {
                    certificate_file: file("node.pem"),
                    key_file: file("node.key"),
                    ca_file: file("ca.pem"),
                }
            }),
            // A node past the configured ones knows them and itself.
            nodes: (0..self.configured.max(me + 1))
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
        // The previous incarnation's peer listener may still be releasing the port.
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
        // Bound before the node is given back: a request sent at once
        // found nothing listening on a slow machine (the server bound its
        // port in a task of its own). A restarted node's previous socket
        // may still hold the port for a moment.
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
        Node { registry, http: format!("http://127.0.0.1:{port}/api/v1"), server }
    }
}

impl Node {
    fn stop(self) {
        self.server.abort();
        self.registry.shutdown();
        // Let connection threads notice the stop flag.
        std::thread::sleep(Duration::from_millis(700));
    }

    fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let url = format!("{}{}", self.http, path);
        let r = match body {
            Some(b) => {
                http::send(method, &url, &[("Content-Type", "application/json")], Some(b.to_string().as_bytes()))
            }
            None => http::send(method, &url, &[], None),
        };
        let resp = match r {
            Ok(r) => r,
            Err(e) => panic!("{method} {path}: {e}"),
        };
        let status = resp.code();
        let text = resp.into_string().unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// `ok` for a request that may be sent twice (cells set to values,
    /// not added to): sent again while the answer is that the change went
    /// to a shard's leader and was not confirmed, as when that leader gave
    /// way to another meanwhile (a write of the setup of a test, on a slow
    /// runner, a moment after the nodes started).
    fn ok_again(&self, method: &str, path: &str, body: Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (s, v) = self.call(method, path, Some(body.clone()));
            let unconfirmed = s == 503 && v["error"]["message"].as_str().is_some_and(|m| m.contains("not confirmed"));
            if !unconfirmed || Instant::now() >= deadline {
                return self.checked(method, path, s, v);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (s, v) = self.call(method, path, Some(body));
        self.checked(method, path, s, v)
    }

    fn checked(&self, method: &str, path: &str, s: u16, v: Value) -> Value {
        // (With the node asked, its catalog position and the cubes it knows:
        // what a failure that comes and goes needs to be understood.)
        assert!(
            s < 300,
            "{method} {path} on {}: {s} {v} (catalog LSN {}, cubes {:?})",
            self.http,
            self.db().last_lsn(),
            self.db().model().cubes().map(|c| c.name().to_string()).filter(|n| !n.starts_with('}')).collect::<Vec<_>>()
        );
        v
    }

    fn db(&self) -> Arc<saltydb_core::Database> {
        self.registry.default_db().clone()
    }

    /// Cell values of an MDX query, row-major.
    fn mdx(&self, q: &str) -> Vec<Value> {
        let v = self.ok("POST", "/ExecuteMDX?$expand=Cells($select=Value)", json!({ "MDX": q }));
        v["Cells"].as_array().unwrap().iter().map(|c| c["Value"].clone()).collect()
    }

    fn set_names(&self, q: &str) -> Vec<String> {
        let v = self.ok(
            "POST",
            "/ExecuteMDXSetExpression?$expand=Tuples($expand=Members($select=Name))",
            json!({ "MDX": q }),
        );
        v["Tuples"].as_array().unwrap().iter().map(|t| t["Members"][0]["Name"].as_str().unwrap().to_string()).collect()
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

fn update(region: &str, value: f64) -> Value {
    json!({ "Cells": [{ "Tuple@odata.bind": [
        format!("Dimensions('Region')/Hierarchies('Region')/Elements('{region}')"),
        "Dimensions('Measure')/Hierarchies('Measure')/Elements('Sales')"
    ] }], "Value": value })
}

/// As `wait_until`, saying what was seen last when it does not come.
fn wait_for(what: &str, mut f: impl FnMut() -> Result<(), String>) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while let Err(seen) = f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}: {seen}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    // Generous: elections, snapshots and catch-up compete with other tests.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The half of `two_test_processes_share_no_port_and_no_secret` run in
/// the other process: nothing unless it is that process.
#[test]
fn ports_of_another_test_process() {
    if std::env::var_os("SALTYDB_TEST_PORTS_CHILD").is_none() {
        return;
    }
    let ports: Vec<String> = (0..5).map(|_| free_port().to_string()).collect();
    println!("PORTS {}", ports.join(" "));
    println!("SECRET {}", saltydb_server::testkit::cluster_secret());
}

/// Hazard: two copies of one test program running at once (two working
/// copies, one machine) given the same port for nodes not yet bound, or
/// the same cluster secret: their clusters joined each other. Another
/// process told to start at the very block of ports this one took gets
/// none of it, and has a secret of its own.
#[test]
fn two_test_processes_share_no_port_and_no_secret() {
    let ours = free_port();
    let block = (ours - 10_000) / 100;
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["ports_of_another_test_process", "--exact", "--nocapture", "--test-threads=1"])
        .env("SALTYDB_TEST_PORTS_CHILD", "1")
        .env("SALTYDB_TEST_PORT_BLOCK", block.to_string())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "the other process: {text} {}", String::from_utf8_lossy(&out.stderr));
    let line = |tag: &str| {
        text.lines()
            .find_map(|l| l.split_once(tag).map(|(_, r)| r))
            .unwrap_or_else(|| panic!("no {tag}in {text}"))
            .to_string()
    };
    let theirs: Vec<u16> = line("PORTS ").split(' ').map(|p| p.parse().unwrap()).collect();
    assert_eq!(theirs.len(), 5);
    for p in &theirs {
        assert_ne!((p - 10_000) / 100, block, "port {p} is of the block this process holds (ours: {ours})");
    }
    assert_ne!(line("SECRET "), saltydb_server::testkit::cluster_secret(), "the two processes share a secret");
}

#[test]
fn two_nodes_route_writes_reads_and_mdx() {
    let dir = tempfile::tempdir().unwrap();
    // One copy of each shard: cells live on exactly one node.
    let cl = Cluster::new(2, 1);
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());

    // Model changes through the non-catalog node are forwarded to the
    // catalog and visible on both nodes right away.
    b.ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    b.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    b.ok("POST", "/Cubes", cube("C0"));
    b.ok("POST", "/Cubes", cube("C1"));
    let names = |n: &Node| -> Vec<String> {
        let (_, v) = n.call("GET", "/Cubes?$select=Name", None);
        v["value"].as_array().unwrap().iter().map(|c| c["Name"].as_str().unwrap().to_string()).collect()
    };
    assert_eq!(names(&b), vec!["C0", "C1"]);
    wait_until("replication to b", || names(&b) == names(&a));
    let shard = |n: &Node, c: &str| n.db().model().cube(c).unwrap().shard();
    assert_eq!((shard(&a, "C0"), shard(&a, "C1")), (0, 1), "cubes spread over the shards of both nodes");
    assert_eq!((shard(&b, "C0"), shard(&b, "C1")), (0, 1));

    // Writes go to the node owning the cube, from either node.
    a.ok("POST", concat!("/Cubes('C1')/", schema_alias!(), ".Update"), update("North", 7.0));
    b.ok("POST", concat!("/Cubes('C0')/", schema_alias!(), ".Update"), update("North", 3.0));
    a.ok("POST", concat!("/Cubes('C0')/", schema_alias!(), ".Update"), update("South", 4.0));

    // Cell data lives only on the owner.
    let stored = |n: &Node, c: &str| {
        let (x, y) = n.db().model().cube(c).unwrap().stored_cells();
        x + y
    };
    assert_eq!((stored(&a, "C0"), stored(&a, "C1")), (2, 0));
    assert_eq!((stored(&b, "C0"), stored(&b, "C1")), (0, 1));

    // MDX runs on the owner (pushdown) and gives the same answer everywhere.
    let q0 = "SELECT {[Region].[Region].[North],[Region].[Region].[South],[Region].[Region].[Total]} ON 0 FROM [C0] WHERE ([Measure].[Measure].[Sales])";
    assert_eq!(a.mdx(q0), vec![json!(3), json!(4), json!(7)]);
    assert_eq!(b.mdx(q0), vec![json!(3), json!(4), json!(7)]);

    // Cross-cube references read the other node's cells.
    let q1 = "WITH MEMBER [Measure].[Measure].[Both] AS [Measure].[Measure].[Sales] + [C0].([Measure].[Measure].[Sales]) SELECT {[Measure].[Measure].[Both]} ON 0, {[Region].[Region].[North]} ON 1 FROM [C1]";
    assert_eq!(a.mdx(q1), vec![json!(10)]);
    assert_eq!(b.mdx(q1), vec![json!(10)]);
    let filtered = "{FILTER({[Region].[Region].Members}, [C1].([Measure].[Measure].[Sales]) > 0)}";
    assert_eq!(a.set_names(filtered), vec!["Total", "North"]);

    // Cells of single tuples route as well.
    assert_eq!(
        a.mdx("SELECT {([Region].[Region].[North], [Measure].[Measure].[Sales]), ([Region].[Region].[Total], [Measure].[Measure].[Sales])} ON 0 FROM [C1]"),
        vec![json!(7), json!(7)]
    );

    // A transaction writing cubes on two nodes commits atomically (two-phase commit).
    let model = a.db().model();
    let ids = |c: &str| model.resolve(model.cube(c).unwrap(), &["South".into(), "Sales".into()]).unwrap();
    let both = vec![
        Op::WriteCells { cube: "C0".into(), cells: vec![CellWrite { coords: ids("C0"), value: 1.0.into() }] },
        Op::WriteCells { cube: "C1".into(), cells: vec![CellWrite { coords: ids("C1"), value: 1.0.into() }] },
    ];
    a.db().execute(both).unwrap();
    let south = "SELECT {[Region].[Region].[South]} ON 0 FROM [C1] WHERE ([Measure].[Measure].[Sales])";
    assert_eq!(b.mdx(south), vec![json!(1)]);
    assert_eq!(a.mdx(&south.replace("[C1]", "[C0]")), vec![json!(1)]);

    // A process run that adds an element and writes cubes on both nodes:
    // model change and cells commit together.
    a.ok("POST", "/Processes", json!({ "Name": "Spread", "PrologProcedure":
        "DimensionElementInsert('Region', '', 'West', 'N');\r\nDimensionElementComponentAdd('Region', 'Total', 'West', 1);\r\n",
        "EpilogProcedure": "CellPutN(5, 'C0', 'West', 'Sales');\r\nCellPutN(6, 'C1', 'West', 'Sales');\r\nCellPutN(9, 'C1', 'North', 'Sales');\r\n" }));
    let v = b.ok("POST", concat!("/Processes('Spread')/", schema_alias!(), ".ExecuteWithReturn"), json!({}));
    assert_eq!(v["ProcessExecuteStatusCode"], "CompletedSuccessfully", "{v}");
    let west = "SELECT {[Region].[Region].[West],[Region].[Region].[North]} ON 0 FROM [C1] WHERE ([Measure].[Measure].[Sales])";
    assert_eq!(a.mdx(west), vec![json!(6), json!(9)], "visible as soon as the run returns");
    assert_eq!(b.mdx(&west.replace("[C1]", "[C0]")), vec![json!(5), json!(3)]);

    // A run that creates a cube and writes it together with existing cubes.
    a.ok("POST", "/Processes", json!({ "Name": "MakeCube", "PrologProcedure":
        "CubeCreate('C2', 'Region', 'Measure');\r\n",
        "EpilogProcedure": "CellPutN(11, 'C2', 'North', 'Sales');\r\nCellPutN(12, 'C0', 'South', 'Sales');\r\nCellPutN(13, 'C1', 'South', 'Sales');\r\n" }));
    let v = b.ok("POST", concat!("/Processes('MakeCube')/", schema_alias!(), ".ExecuteWithReturn"), json!({}));
    assert_eq!(v["ProcessExecuteStatusCode"], "CompletedSuccessfully", "{v}");
    let c2 = "SELECT {[Region].[Region].[North]} ON 0 FROM [C2] WHERE ([Measure].[Measure].[Sales])";
    assert_eq!(a.mdx(c2), vec![json!(11)]);
    assert_eq!(b.mdx(c2), vec![json!(11)]);
    assert_eq!(a.mdx(&south.replace("[C1]", "[C0]")), vec![json!(12)]);
    assert_eq!(a.mdx(south), vec![json!(13)]);

    // A failing model change aborts the cell writes of both shards.
    let model = a.db().model();
    let ids = |c: &str| model.resolve(model.cube(c).unwrap(), &["North".into(), "Sales".into()]).unwrap();
    let failing = vec![
        Op::AddElement {
            dimension: "NoSuchDim".into(),
            hierarchy: String::new(),
            name: "x".into(),
            element_type: saltydb_core::ElementType::Numeric,
        },
        Op::WriteCells { cube: "C0".into(), cells: vec![CellWrite { coords: ids("C0"), value: 100.0.into() }] },
        Op::WriteCells { cube: "C1".into(), cells: vec![CellWrite { coords: ids("C1"), value: 100.0.into() }] },
    ];
    assert!(a.db().execute(failing).is_err());
    let north = "SELECT {[Region].[Region].[North]} ON 0 FROM [C0] WHERE ([Measure].[Measure].[Sales])";
    assert_eq!(a.mdx(north), vec![json!(3)]);
    assert_eq!(a.mdx(&north.replace("[C0]", "[C1]")), vec![json!(9)]);
    wait_until("no prepared transactions left", || {
        a.db().prepared_transactions() == 0 && b.db().prepared_transactions() == 0
    });
    // Every decision is acknowledged by the shards that held it prepared
    // (kept until then, however many others are made).
    wait_until("the shards acknowledged every decision", || {
        a.db().decisions_awaiting() == 0 && b.db().decisions_awaiting() == 0
    });

    // Errors from the remote node keep their REST mapping.
    let (s, v) = b.call("POST", "/Cubes", Some(cube("C0")));
    assert_eq!(s, 400, "{v}");

    a.stop();
    b.stop();
}

/// Nodes with certificates speak TLS to each other, each named by its own:
/// writes, reads and replication go on as without, a connection that is not
/// TLS gets no answer, and a node whose certificate names another node does
/// not start (security M3).
#[test]
fn nodes_speak_tls_to_each_other() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let certs = dir.path().join("certs");
    for id in ["a", "b", "c"] {
        saltydb_server::peer_wire::issue_node_certificate(id, &certs.join("authority"), &certs.join(id)).unwrap();
    }
    let mut cl = Cluster::new(3, 3);
    cl.tls = Some(certs.clone());
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    let c = cl.start(2, dir.path());
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    a.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    a.ok("POST", "/Cubes", cube("C0"));
    b.ok("POST", concat!("/Cubes('C0')/", schema_alias!(), ".Update"), update("North", 5.0));
    c.ok("POST", concat!("/Cubes('C0')/", schema_alias!(), ".Update"), update("South", 2.0));
    let q = "SELECT {[Region].[Region].[Total]} ON 0 FROM [C0] WHERE ([Measure].[Measure].[Sales])";
    for n in [&a, &b, &c] {
        wait_until("the writes everywhere", || n.mdx(q) == vec![json!(7)]);
    }
    // Plain bytes on the peer port: no answer of the protocol.
    let mut plain = std::net::TcpStream::connect(("127.0.0.1", cl.peer_ports[0])).unwrap();
    plain.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    plain.write_all(&[5, 0, 0, 0, b'h', b'e', b'l', b'l', b'o']).unwrap();
    let mut answer = Vec::new();
    let _ = plain.read_to_end(&mut answer);
    assert!(!answer.windows(2).any(|w| w == b"Ok") && !answer.windows(5).any(|w| w == b"Prove"), "{answer:?}");
    // A node with another node's certificate does not start.
    let wrong = dir.path().join("wrong");
    for (id, from) in [("a", "b")] {
        std::fs::create_dir_all(wrong.join(id)).unwrap();
        for file in ["node.pem", "node.key", "ca.pem"] {
            std::fs::copy(certs.join(from).join(file), wrong.join(id).join(file)).unwrap();
        }
    }
    a.stop();
    cl.tls = Some(wrong);
    let registry = Registry::open(&cl.config(0, dir.path())).unwrap();
    let refused = Arc::new(registry).start_cluster().unwrap_err();
    assert!(refused.to_string().contains("does not name this node"), "{refused}");
    b.stop();
    c.stop();
}

/// With `Engine.LogOldValues`, every node logs what a cell held before
/// each write, the same on each (security audit R2): each applies the write
/// to the same cells.
#[test]
fn every_node_logs_the_old_values() {
    let dir = tempfile::tempdir().unwrap();
    let mut cl = Cluster::new(3, 3);
    cl.old_values = true;
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    let c = cl.start(2, dir.path());
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    a.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    a.ok("POST", "/Cubes", cube("C1"));
    b.ok("POST", concat!("/Cubes('C1')/", schema_alias!(), ".Update"), update("North", 5.0));
    a.ok("POST", concat!("/Cubes('C1')/", schema_alias!(), ".Update"), update("North", 8.0));
    let olds = |n: &Node| {
        let mut seen = Vec::new();
        n.db()
            .logged_changes(|ch| {
                if ch.cube == "C1" {
                    seen.push((ch.old_value, ch.value));
                }
                true
            })
            .unwrap();
        seen
    };
    use saltydb_core::CellValue;
    let want = vec![
        (Some(CellValue::Number(0.0)), CellValue::Number(5.0)),
        (Some(CellValue::Number(5.0)), CellValue::Number(8.0)),
    ];
    for n in [&a, &b, &c] {
        wait_until("both writes logged", || olds(n).len() == 2);
        assert_eq!(olds(n), want);
    }
    a.stop();
    b.stop();
    c.stop();
}

#[test]
fn peer_catches_up_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    let c = cl.start(2, dir.path());
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    a.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    for name in ["C0", "C1", "C2"] {
        a.ok("POST", "/Cubes", cube(name));
    }
    b.ok("POST", concat!("/Cubes('C1')/", schema_alias!(), ".Update"), update("North", 5.0));
    wait_until("replication", || c.db().last_lsn() == a.db().last_lsn());
    c.stop();

    // While c is down the catalog and every shard (2 of 3 voters each) keep
    // accepting writes.
    a.ok("POST", "/Dimensions", dim("Version", &["Actual"]));
    a.db().checkpoint().unwrap();
    a.ok("POST", "/Dimensions", dim("Year", &["FY24"]));
    for name in ["C0", "C1", "C2"] {
        a.ok("POST", &format!("/Cubes('{name}')/{SCHEMA_ALIAS}.Update"), update("South", 2.0));
    }

    let c = cl.start(2, dir.path());
    // (Its log as far as a's, and what it holds applied: under load the
    // second can trail the first.)
    // (A failure says how far each side had got: it came and went under load.)
    let shards = |n: &Node| n.db().shard_info().iter().map(|i| (i.id, i.last_lsn)).collect::<Vec<_>>();
    wait_for("catch-up", || match c.db().last_lsn() == a.db().last_lsn() && c.db().model().dimension("Year").is_ok() {
        true => Ok(()),
        false => Err(format!(
            "catalog LSN {} on c, {} on a; c has Year: {}; shards (id, LSN) on c {:?}, on a {:?}",
            c.db().last_lsn(),
            a.db().last_lsn(),
            c.db().model().dimension("Year").is_ok(),
            shards(&c),
            shards(&a)
        )),
    });
    // The writes it received name who made them, as where they were made
    // (security R2). (A shard's come after the catalog's: waited for too.)
    let users = || {
        let mut users = Vec::new();
        c.db()
            .logged_changes(|ch| {
                users.push(ch.user);
                true
            })
            .unwrap();
        users
    };
    wait_for("the shards' writes", || match users().is_empty() {
        false => Ok(()),
        true => Err(format!("no change logged on c; shards (id, LSN) on c {:?}, on a {:?}", shards(&c), shards(&a))),
    });
    let users = users();
    assert!(users.iter().all(Option::is_some), "{users:?}");
    let q = |cube: &str| {
        format!("SELECT {{[Region].[Region].[Total]}} ON 0 FROM [{cube}] WHERE ([Measure].[Measure].[Sales])")
    };
    assert_eq!(c.mdx(&q("C1")), vec![json!(7)]);
    assert_eq!(c.mdx(&q("C0")), vec![json!(2)]);
    // c's replicas caught up too.
    let shard_of_c: Vec<u32> =
        (0..3).filter(|s| c.db().shard_info().iter().any(|i| i.id == *s && i.last_lsn > 0)).collect();
    assert!(!shard_of_c.is_empty());
    a.stop();
    b.stop();
    c.stop();
}

#[test]
fn replicas_serve_reads_after_the_writes_they_saw() {
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    nodes[0].ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    nodes[0].ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    nodes[0].ok("POST", "/Cubes", cube("C0"));
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    // The bootstrap node leads the shard: the other two are replicas. A
    // write through a replica, then a read through it right away, sees the
    // write (the replica waits for its copy to apply what it forwarded).
    let q = "SELECT {[Region].[Region].[Total]} ON 0 FROM [C0] WHERE ([Measure].[Measure].[Sales])";
    for i in 1..=20 {
        let via = &nodes[1 + i % 2];
        via.ok("POST", concat!("/Cubes('C0')/", schema_alias!(), ".Update"), update("North", i as f64));
        assert_eq!(via.mdx(q), vec![json!(i)], "write {i} read back through the node it went through");
    }
    let replica_reads: u64 = nodes[1..].iter().map(|n| n.db().reads_served_by_replicas()).sum();
    assert!(replica_reads >= 15, "reads answered by replicas: {replica_reads}");
    // A node that saw no write still serves its replica's state.
    assert_eq!(nodes[0].mdx(q), vec![json!(20)]);
    for n in nodes {
        n.stop();
    }
}

/// What a node read from a shard's leader it has seen: its own copy answers
/// the next read only once it has applied as much (a cell read from the
/// leader, then a total from the copy, must not go back in time).
#[test]
fn a_copy_is_not_read_behind_what_the_leader_answered() {
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    nodes[0].ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    nodes[0].ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    for c in ["C0", "C1"] {
        nodes[0].ok("POST", "/Cubes", cube(c));
    }
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    let model = nodes[0].db().model();
    let shard = |c: &str| model.cube(c).unwrap().shard();
    assert_ne!(shard("C0"), shard("C1"));
    let write = |c: &str, v: f64| Op::WriteCells {
        cube: c.into(),
        cells: vec![CellWrite {
            coords: model.resolve(model.cube(c).unwrap(), &["North".into(), "Sales".into()]).unwrap(),
            value: v.into(),
        }],
    };
    let (mut asked, mut value) = (0, 1.0);
    for reader in &nodes {
        for c in ["C0", "C1"] {
            let Some(led_by) = nodes.iter().find(|n| n.db().leads(n.db().model().cube(c).unwrap())) else { continue };
            if std::ptr::eq(led_by, reader) {
                continue;
            }
            for by_query in [true, false] {
                // (Again when the copy answered: under load the two seconds
                // can be over before the read.)
                for _ in 0..5 {
                    // For two seconds after a commit of two shards, the reads
                    // of the node it went through go to their leaders.
                    reader.db().execute(vec![write("C0", value), write("C1", value)]).unwrap();
                    value += 1.0;
                    led_by.db().execute(vec![write(c, value)]).unwrap();
                    let served = reader.db().reads_served_by_replicas();
                    let got = if by_query {
                        let of = "SELECT {[Region].[Region].[North]} ON 0 FROM";
                        let q = format!("{of} [{c}] WHERE ([Measure].[Measure].[Sales])");
                        reader.mdx(&q)[0].as_f64()
                    } else {
                        let (db, m) = (reader.db(), reader.db().model());
                        let cube = m.cube(c).unwrap();
                        let at = m.resolve(cube, &["North".into(), "Sales".into()]).unwrap();
                        db.read_cells(&m, cube, saltydb_core::places::Places::one(&at)).unwrap()[0].as_number()
                    };
                    if reader.db().reads_served_by_replicas() != served {
                        // (Slow: the two seconds are over, and the reader's copy
                        // answered. It has the reader's own write; the leader's
                        // write it was not told of may be a heartbeat away.)
                        assert!(
                            got == Some(value - 1.0) || got == Some(value),
                            "{got:?} of {value} (query: {by_query})"
                        );
                        continue;
                    }
                    assert_eq!(got, Some(value), "read through the leader (query: {by_query})");
                    asked += 1;
                    let (seen, applied) = (reader.db().seen_lsn(shard(c)), led_by.db().applied_lsn(Some(shard(c))));
                    assert!(seen >= applied, "seen {seen}, the leader answered at {applied} (query: {by_query})");
                    break;
                }
            }
        }
    }
    assert!(asked >= 4, "reads the leaders answered: {asked}");
    for n in nodes {
        n.stop();
    }
}

/// A cell read from the node that has its cube is worked out there with the
/// cells of the cubes it does not have.
#[test]
fn single_cells_of_rules_read_from_other_nodes() {
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(2, 1);
    let (a, b) = (cl.start(0, dir.path()), cl.start(1, dir.path()));
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    a.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    a.ok("POST", "/Cubes", cube("C0"));
    a.ok("POST", "/Cubes", cube("C1"));
    a.ok("PATCH", "/Cubes('C1')", json!({ "Rules": "['South'] = N: DB('C0', 'North', !Measure) * 2;" }));
    a.ok("POST", concat!("/Cubes('C0')/", schema_alias!(), ".Update"), update("North", 21.0));
    wait_until("catalog replication", || a.db().last_lsn() == b.db().last_lsn());
    for n in [&b, &a] {
        for (element, want) in [("South", 42.0), ("Total", 42.0)] {
            let (db, m) = (n.db(), n.db().model());
            let cube = m.cube("C1").unwrap();
            let at = m.resolve(cube, &[element.into(), "Sales".into()]).unwrap();
            let got = saltydb_core::mdx::CellSource::read_cells(&*db, &m, cube, saltydb_core::places::Places::one(&at))
                .unwrap();
            assert_eq!(got, vec![want.into()], "{element}, asked of {}", n.http);
        }
    }
    a.stop();
    b.stop();
}

#[test]
fn increments_from_every_node_all_land() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    nodes[0].ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    nodes[0].ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    nodes[0].ok("POST", "/Cubes", cube("C0"));
    nodes[0].ok(
        "POST",
        "/Processes",
        json!({ "Name": "Bump", "PrologProcedure": "CellIncrementN(1, 'C0', 'North', 'Sales');" }),
    );
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    // Processes incrementing one cell run on every node at once: the
    // increments are added where the writes land, so none is lost to a
    // stale read on a replica.
    let per_node = 30;
    std::thread::scope(|s| {
        for n in &nodes {
            s.spawn(move || {
                for _ in 0..per_node {
                    let (status, body) = n.call(
                        "POST",
                        concat!("/Processes('Bump')/", schema_alias!(), ".ExecuteWithReturn"),
                        Some(json!({})),
                    );
                    assert_eq!(status, 201, "{body}");
                }
            });
        }
    });
    let q = "SELECT {[Region].[Region].[North]} ON 0 FROM [C0] WHERE ([Measure].[Measure].[Sales])";
    wait_until("replication", || nodes.iter().all(|n| n.mdx(q) == vec![json!(3 * per_node)]));
    for n in nodes {
        n.stop();
    }
}

/// Processes that read a cell and write it back run on every node at once,
/// each owning the cube (`Synchronized`) at the leader of its shard first:
/// the read-modify-writes are serialized across the cluster, so no update
/// is lost, and a lock held by one node holds plain writers on the others.
#[test]
fn read_modify_writes_from_every_node_are_serialized() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    nodes[0].ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    nodes[0].ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    nodes[0].ok("POST", "/Cubes", cube("C0"));
    nodes[0].ok(
        "POST",
        "/Processes",
        json!({ "Name": "Add", "PrologProcedure":
        "Synchronized('C0'); v = CellGetN('C0', 'North', 'Sales'); CellPutN(v + 1, 'C0', 'North', 'Sales');" }),
    );
    // A lock that is not a cube's serializes the processes of one node.
    nodes[0].ok("POST", "/Processes", json!({ "Name": "AddSouth", "PrologProcedure":
        "Synchronized('south-total'); v = CellGetN('C0', 'South', 'Sales'); CellPutN(v + 1, 'C0', 'South', 'Sales');" }));
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    let per_node = 30;
    std::thread::scope(|s| {
        for n in &nodes {
            s.spawn(move || {
                for _ in 0..per_node {
                    let (status, body) = n.call(
                        "POST",
                        concat!("/Processes('Add')/", schema_alias!(), ".ExecuteWithReturn"),
                        Some(json!({})),
                    );
                    assert_eq!(status, 201, "{body}");
                    assert_eq!(body["ProcessExecuteStatusCode"], json!("CompletedSuccessfully"), "{body}");
                }
            });
        }
        for _ in 0..3 {
            let n = &nodes[1];
            s.spawn(move || {
                for _ in 0..per_node {
                    let (status, body) = n.call(
                        "POST",
                        concat!("/Processes('AddSouth')/", schema_alias!(), ".ExecuteWithReturn"),
                        Some(json!({})),
                    );
                    assert_eq!(status, 201, "{body}");
                    assert_eq!(body["ProcessExecuteStatusCode"], json!("CompletedSuccessfully"), "{body}");
                }
            });
        }
    });
    let q = "SELECT {[Region].[Region].[North], [Region].[Region].[South]} ON 0 FROM [C0] WHERE ([Measure].[Measure].[Sales])";
    let want = vec![json!(3 * per_node), json!(3 * per_node)];
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let seen: Vec<Vec<Value>> = nodes.iter().map(|n| n.mdx(q)).collect();
        if seen.iter().all(|v| *v == want) {
            break;
        }
        assert!(Instant::now() < deadline, "every node should read {want:?}; they read {seen:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
    for n in nodes {
        n.stop();
    }
}

/// Rebalancing spreads stored cells evenly over the shards, keeps cubes
/// bound by rules together, moves as little as that allows, and the data
/// is intact afterwards.
#[test]
fn rebalancing_spreads_cubes_over_shards() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 2);
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    let regions: Vec<String> = (0..120).map(|i| format!("R{i}")).collect();
    let region_refs: Vec<&str> = regions.iter().map(String::as_str).collect();
    nodes[0].ok("POST", "/Dimensions", dim("Region", &region_refs));
    nodes[0].ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    // Six cubes with 20..120 cells; Big6 is read by Rule6's rules.
    let sizes = [("K1", 20usize), ("K2", 40), ("K3", 60), ("K4", 80), ("K5", 100), ("Big6", 120)];
    for (c, n) in sizes {
        nodes[0].ok("POST", "/Cubes", cube(c));
        let updates: Vec<Value> = regions[..n]
            .iter()
            .map(|r| json!({ "Tuple@odata.bind": [format!("Dimensions('Region')/Hierarchies('Region')/Elements('{r}')"), "Dimensions('Measure')/Hierarchies('Measure')/Elements('Sales')"], "Value": 1 }))
            .collect();
        nodes[0].ok_again("POST", &format!("/Cubes('{c}')/{SCHEMA_ALIAS}.UpdateCells"), json!({ "Updates": updates }));
    }
    nodes[0].ok("POST", "/Cubes", cube("Rule6"));
    nodes[0].ok("PATCH", "/Cubes('Rule6')", json!({ "Rules": "['Sales'] = N: DB('Big6', !Region, !Measure) * 3;\n" }));
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    // Pile everything onto shard 0 first.
    for (c, _) in sizes {
        nodes[0].ok("POST", &format!("/Cubes('{c}')/saltydb.MoveToShard"), json!({ "Shard": 0 }));
    }
    nodes[0].ok("POST", "/Cubes('Rule6')/saltydb.MoveToShard", json!({ "Shard": 0 }));
    let plan = nodes[1].ok("POST", "/saltydb.Rebalance", json!({}));
    let moves = plan["value"].as_array().unwrap();
    assert!(!moves.is_empty(), "{plan}");
    let applied = nodes[1].ok("POST", "/saltydb.Rebalance", json!({ "Apply": true }));
    assert_eq!(applied["value"], plan["value"]);
    wait_until("moves in every catalog", || {
        nodes.iter().all(|n| {
            let m = n.db().model();
            moves
                .iter()
                .all(|mv| m.cube(mv["Cube"].as_str().unwrap()).unwrap().shard() == mv["To"].as_u64().unwrap() as u32)
        })
    });
    let m = nodes[0].db().model();
    let mut load = [0u64; 3];
    for (c, n) in sizes {
        load[m.cube(c).unwrap().shard() as usize] += n as u64;
    }
    let (min, max) = (*load.iter().min().unwrap(), *load.iter().max().unwrap());
    assert!(max - min <= 60, "unbalanced: {load:?}");
    assert_eq!(m.cube("Rule6").unwrap().shard(), m.cube("Big6").unwrap().shard(), "rule-bound cubes stay together");
    // A second plan has nothing left to do, and the data is intact.
    let again = nodes[2].ok("POST", "/saltydb.Rebalance", json!({}));
    assert_eq!(again["value"].as_array().map(Vec::len), Some(0), "{again}");
    for (c, n) in sizes {
        let q = format!("SELECT {{[Region].[Region].[Total]}} ON 0 FROM [{c}] WHERE ([Measure].[Measure].[Sales])");
        let answers = || nodes.iter().map(|nd| nd.mdx(&q)).collect::<Vec<_>>();
        wait_for("totals after rebalancing", || {
            let got = answers();
            match got.iter().all(|v| *v == vec![json!(n)]) {
                true => Ok(()),
                false => Err(format!("{c} (shard {}): {got:?}, not {n}", m.cube(c).unwrap().shard())),
            }
        });
    }
    let q = "SELECT {[Region].[Region].[Total]} ON 0 FROM [Rule6] WHERE ([Measure].[Measure].[Sales])";
    assert_eq!(nodes[2].mdx(q), vec![json!(360)]);
    for n in nodes {
        n.stop();
    }
}

/// A node joins a running cluster and another leaves it: the joiner takes
/// shards over, serves reads and writes, keeps the data after a restart;
/// the cluster keeps writing without the node that left.
#[test]
fn nodes_join_and_leave() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let mut cl = Cluster::new(3, 2);
    // A fourth node exists (ports) but no configuration names it yet.
    cl.peer_ports.push(free_port());
    cl.http_ports.push(free_port());
    let mut nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    nodes[0].ok("POST", "/Dimensions", dim("Region", &["North", "South", "East"]));
    nodes[0].ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    for c in ["C0", "C1", "C2"] {
        nodes[0].ok("POST", "/Cubes", cube(c));
        nodes[0].ok("POST", &format!("/Cubes('{c}')/{SCHEMA_ALIAS}.Update"), update("North", 10.0));
    }
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    let q =
        |c: &str| format!("SELECT {{[Region].[Region].[Total]}} ON 0 FROM [{c}] WHERE ([Measure].[Measure].[Sales])");

    // The new node starts (knowing the others), then is added from node b.
    nodes.push(cl.start(3, dir.path()));
    // (Not at an address of another machine: the cluster has no TLS and did
    // not ask to speak without it.)
    let (status, body) =
        nodes[1].call("POST", "/saltydb.AddNode", Some(json!({ "Id": "d", "Address": "10.0.0.9:7101" })));
    assert_eq!(status, 400, "{body}");
    assert!(
        body.to_string().contains("Cluster.Tls") && body.to_string().contains("Cluster.AllowUnencrypted"),
        "{body}"
    );
    assert_eq!(nodes[1].registry.cluster().expect("cluster").membership().nodes.len(), 3);
    let (status, body) = nodes[1].call(
        "POST",
        "/saltydb.AddNode",
        Some(json!({ "Id": "d", "Address": format!("127.0.0.1:{}", cl.peer_ports[3]) })),
    );
    assert_eq!(status, 204, "{body}");
    // (The new membership reaches the new node a moment after node b answers.)
    wait_until("the new node knows it joined", || {
        nodes[3].registry.cluster().expect("cluster").membership().nodes.len() == 4
    });
    let joined = nodes[3].registry.cluster().expect("cluster").membership();
    let d = joined.id_of("d").unwrap();
    assert!(!joined.shards_of(d).is_empty(), "the new node takes shards over: {joined:?}");
    for shards in &joined.shards {
        assert_eq!(shards.len(), 2, "replica count kept: {joined:?}");
    }
    // It reads and writes like any node.
    wait_until("joiner catches up", || nodes[3].mdx(&q("C1")) == vec![json!(10)]);
    for c in ["C0", "C1", "C2"] {
        nodes[3].ok("POST", &format!("/Cubes('{c}')/{SCHEMA_ALIAS}.Update"), update("South", 5.0));
    }
    wait_until("writes through the joiner", || {
        nodes.iter().all(|n| ["C0", "C1", "C2"].iter().all(|c| n.mdx(&q(c)) == vec![json!(15)]))
    });

    // Node a leaves: its shards get other replicas first.
    let (status, body) = nodes[3].call("POST", "/saltydb.RemoveNode", Some(json!({ "Id": "a" })));
    assert_eq!(status, 204, "{body}");
    let left = nodes[3].registry.cluster().expect("cluster").membership();
    assert_eq!(left.nodes.len(), 3);
    assert!(left.id_of("a").is_none());
    for shards in &left.shards {
        assert_eq!(shards.len(), 2, "replica count kept: {left:?}");
    }
    nodes.remove(0).stop();
    for c in ["C0", "C1", "C2"] {
        nodes[0].ok("POST", &format!("/Cubes('{c}')/{SCHEMA_ALIAS}.Update"), update("East", 1.0));
    }
    wait_until("writes without the node that left", || {
        nodes.iter().all(|n| ["C0", "C1", "C2"].iter().all(|c| n.mdx(&q(c)) == vec![json!(16)]))
    });

    // The joiner restarts with its data and its place in the cluster.
    let joiner = nodes.pop().unwrap();
    joiner.stop();
    nodes.push(cl.start(3, dir.path()));
    wait_until("joiner back", || ["C0", "C1", "C2"].iter().all(|c| nodes[2].mdx(&q(c)) == vec![json!(16)]));
    assert_eq!(nodes[2].registry.cluster().expect("cluster").membership(), left);
    for n in nodes {
        n.stop();
    }
}

/// A node removed from the cluster (`RemoveNode`) shuts its member of the
/// catalog's group down once the group has committed its members without
/// it, and no message for the group starts it again; the others go on.
/// (It was left running: its process is meant to stop, but until then it
/// called elections, its term rising.)
#[test]
fn a_removed_node_shuts_its_member_of_the_catalog_down() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 2);
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    nodes[0].ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    let catalog_term = |n: &Node| n.ok("POST", "/saltydb.ClusterStatus", json!({}))["Groups"][0]["Term"].clone();
    assert_ne!(catalog_term(&nodes[2]), json!(0));
    let (s, body) = nodes[0].call("POST", "/saltydb.RemoveNode", Some(json!({ "Id": "c" })));
    assert_eq!(s, 204, "{body}");
    wait_until("c's member of the catalog shut down", || catalog_term(&nodes[2]) == json!(0));
    nodes[1].ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    wait_until("the others go on", || nodes[0].db().model().dimension("Measure").is_ok());
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(catalog_term(&nodes[2]), json!(0), "c's member of the catalog started again");
    for n in nodes {
        n.stop();
    }
}

/// A node that leads a shard and gives its replica up to a node added
/// (`AddNode`) reads and writes the shard through its new leader at once,
/// its member of the shard's group is shut down (the group's term stays
/// where it is), and it takes the replica up again when the shard is placed
/// back on it. (Before, the member left behind named its own node the
/// leader, and every read and write of the shard through that node waited
/// for it until it answered 503 "no leader".)
#[test]
fn a_leader_that_gives_its_replica_up_reads_and_writes_through_the_new_leader() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let mut cl = Cluster::new(3, 3);
    cl.peer_ports.push(free_port());
    cl.http_ports.push(free_port());
    let mut nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    nodes[0].ok("POST", "/Dimensions", dim("Region", &["North", "South", "East"]));
    nodes[0].ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    for c in ["C0", "C1", "C2", "C3", "C4", "C5"] {
        nodes[0].ok("POST", "/Cubes", cube(c));
    }
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    let status = |n: &Node| n.ok("POST", "/saltydb.ClusterStatus", json!({}));
    let shard_of = |n: &Node, s: u32| -> Value {
        status(n)["Groups"].as_array().unwrap().iter().find(|g| g["Shard"] == json!(s)).cloned().unwrap_or(Value::Null)
    };
    // Every shard is placed on a, b and c; the node added takes c's replica
    // of shard 0 and b's of shard 1 (see `Cluster::add_node`). b is made the
    // leader of shard 1 (the leader gives its replica up) and a the leader
    // of shard 0 (c's member is a follower voted out). (Whoever led them
    // before: b started shard 1's group, but lost it to an election now and
    // then, and the test waited for b to lead it until it gave up.) Shard 1
    // is handed to c first, so the hand-over to b is always made.
    let lead = |nodes: &[Node], leader: usize, shard: u32| {
        let others: Vec<usize> = (0..3).filter(|i| *i != leader).collect();
        let hold = |held: bool| {
            for i in &others {
                nodes[*i].registry.cluster().unwrap().hold_group("SalTyDB", shard, held).unwrap();
            }
        };
        hold(true);
        wait_until("the chosen node leads the shard", || shard_of(&nodes[leader], shard)["LedHere"] == json!(true));
        hold(false);
        let name = json!(["a", "b", "c"][leader]);
        wait_until("the others follow the chosen leader", || {
            others.iter().all(|i| {
                let g = shard_of(&nodes[*i], shard);
                g["Leader"] == name && g["Term"] == shard_of(&nodes[leader], shard)["Term"]
            })
        });
    };
    lead(&nodes, 2, 1);
    lead(&nodes, 1, 1);
    lead(&nodes, 0, 0);
    let on_shard = |s: u32| {
        ["C0", "C1", "C2", "C3", "C4", "C5"]
            .into_iter()
            .find(|c| nodes[1].db().model().cube(c).unwrap().shard() == s)
            .expect("a cube on the shard")
    };
    let (on_shard_0, on_shard_1) = (on_shard(0), on_shard(1));
    let q0 =
        format!("SELECT {{[Region].[Region].[Total]}} ON 0 FROM [{on_shard_0}] WHERE ([Measure].[Measure].[Sales])");
    let path0 = format!("/Cubes('{on_shard_0}')/{SCHEMA_ALIAS}.Update");
    let q =
        format!("SELECT {{[Region].[Region].[Total]}} ON 0 FROM [{on_shard_1}] WHERE ([Measure].[Measure].[Sales])");
    let path = format!("/Cubes('{on_shard_1}')/{SCHEMA_ALIAS}.Update");
    nodes[1].ok_again("POST", &path, update("North", 1.0));
    nodes[2].ok_again("POST", &path0, update("North", 1.0));
    // (Still so as the replicas move: else the test has no leader give its
    // replica up, and its step-down wait below passes at once.)
    assert_eq!(shard_of(&nodes[1], 1)["LedHere"], json!(true), "b leads shard 1 still");
    assert_eq!(shard_of(&nodes[0], 0)["LedHere"], json!(true), "a leads shard 0 still");

    // b's member of shard 1 is kept running after it gives the shard up,
    // until let go below: the moments before it is shut down.
    nodes[1].registry.cluster().unwrap().hold_retirement(true);
    nodes.push(cl.start(3, dir.path()));
    let (s, body) = nodes[0].call(
        "POST",
        "/saltydb.AddNode",
        Some(json!({ "Id": "d", "Address": format!("127.0.0.1:{}", cl.peer_ports[3]) })),
    );
    assert_eq!(s, 204, "{body}");
    let joined = nodes[0].registry.cluster().unwrap().membership();
    let (b, c, d) = (joined.id_of("b").unwrap(), joined.id_of("c").unwrap(), joined.id_of("d").unwrap());
    assert!(!joined.shards[1].contains(&b) && joined.shards[1].contains(&d), "b gave shard 1 up: {joined:?}");
    assert!(!joined.shards[0].contains(&c) && joined.shards[0].contains(&d), "c gave shard 0 up: {joined:?}");
    assert_eq!(shard_of(&nodes[0], 0)["LedHere"], json!(true), "a leads shard 0 still");

    // b's member, stepped down and left out, names no leader of its own
    // node (it named b, and requests through b were sent to it).
    wait_until("b steps down", || shard_of(&nodes[1], 1)["LedHere"] == json!(false));
    let left_behind = shard_of(&nodes[1], 1);
    assert_ne!(left_behind["Term"], json!(0), "b's member is kept running: {left_behind}");
    assert_ne!(left_behind["Leader"], json!("b"), "{left_behind}");

    // Through b, at once: a write of the shard and a read of it (its
    // member still running, then shut down).
    let started = Instant::now();
    // (Sent again only where the answer is that it was not confirmed: the
    // node's member may be shutting down as the write comes.)
    nodes[1].ok_again("POST", &path, update("South", 2.0));
    wait_until("the write read back through b", || nodes[1].mdx(&q) == vec![json!(3)]);
    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
    nodes[1].registry.cluster().unwrap().hold_retirement(false);

    // b's member of the group is shut down; the group's term stays still.
    wait_until("b's member of shard 1 shut down", || shard_of(&nodes[1], 1)["Term"] == json!(0));
    let terms =
        |nodes: &[Node]| -> Vec<Value> { [0, 2, 3].iter().map(|i| shard_of(&nodes[*i], 1)["Term"].clone()).collect() };
    // (Once the members have elected the leader that follows b's.)
    wait_until("a leader of shard 1 the members agree on", || {
        let gs: Vec<Value> = [0, 2, 3].iter().map(|i| shard_of(&nodes[*i], 1)).collect();
        gs.iter().filter(|g| g["LedHere"] == json!(true)).count() == 1
            && gs.windows(2).all(|w| w[0]["Term"] == w[1]["Term"] && w[0]["Leader"] == w[1]["Leader"])
    });
    let before = terms(&nodes);
    for i in 0..10 {
        nodes[1].ok_again("POST", &path, update("East", f64::from(i)));
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(terms(&nodes), before, "the term of shard 1 moved");
    assert_eq!(shard_of(&nodes[1], 1)["Term"], json!(0), "b's member of shard 1 started again");

    // c, a follower of shard 0 voted out: it reads and writes the shard
    // through a, its member is shut down, and shard 0's term stays still.
    nodes[2].ok_again("POST", &path0, update("South", 2.0));
    wait_until("the write read back through c", || nodes[2].mdx(&q0) == vec![json!(3)]);
    wait_until("c's member of shard 0 shut down", || shard_of(&nodes[2], 0)["Term"] == json!(0));
    let terms0 =
        |nodes: &[Node]| -> Vec<Value> { [0, 1, 3].iter().map(|i| shard_of(&nodes[*i], 0)["Term"].clone()).collect() };
    let before0 = terms0(&nodes);
    for i in 0..4 {
        nodes[2].ok_again("POST", &path0, update("East", f64::from(i)));
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(terms0(&nodes), before0, "the term of shard 0 moved");
    assert_eq!(shard_of(&nodes[0], 0)["LedHere"], json!(true), "a leads shard 0 still");
    assert_eq!(shard_of(&nodes[2], 0)["Term"], json!(0), "c's member of shard 0 started again");

    // d leaves: shard 1 is placed back on b, which takes it up again.
    let (s, body) = nodes[0].call("POST", "/saltydb.RemoveNode", Some(json!({ "Id": "d" })));
    assert_eq!(s, 204, "{body}");
    let left = nodes[0].registry.cluster().unwrap().membership();
    assert!(left.shards[1].contains(&b), "shard 1 placed back on b: {left:?}");
    nodes.pop().unwrap().stop();
    nodes[0].ok_again("POST", &path, update("East", 20.0));
    wait_until("b's member of shard 1 caught up", || {
        let g = shard_of(&nodes[1], 1);
        g["Term"].as_u64().is_some_and(|t| t > 0) && g["AppliedIndex"] == shard_of(&nodes[0], 1)["AppliedIndex"]
    });
    assert_eq!(nodes[1].db().model().cube(on_shard_1).unwrap().stored_cells().0, 3);
    for n in &nodes {
        assert_eq!(n.mdx(&q), vec![json!(23)]);
    }

    // d joins again (afresh): b gives shard 1 up a second time, and its
    // member, started again from its log, is shut down again. (It was
    // found left out of the group as it started, from its log: asked only
    // then, it was left running after the second change.)
    std::fs::remove_dir_all(dir.path().join("d")).unwrap();
    nodes.push(cl.start(3, dir.path()));
    let (s, body) = nodes[0].call(
        "POST",
        "/saltydb.AddNode",
        Some(json!({ "Id": "d", "Address": format!("127.0.0.1:{}", cl.peer_ports[3]) })),
    );
    assert_eq!(s, 204, "{body}");
    let again = nodes[0].registry.cluster().unwrap().membership();
    assert!(!again.shards[1].contains(&b), "b gave shard 1 up again: {again:?}");
    wait_until("b's member of shard 1 shut down again", || shard_of(&nodes[1], 1)["Term"] == json!(0));
    nodes[1].ok_again("POST", &path, update("East", 30.0));
    for n in &nodes {
        wait_until("the write read back", || n.mdx(&q) == vec![json!(33)]);
    }
    for n in nodes {
        n.stop();
    }
}

/// Rules reading a cube led by another node (`DB()`) fetch the cells a
/// batch needs in a few round trips, not one per cell.
#[test]
fn rules_prefetch_cells_of_other_nodes() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    // One replica per shard: the two cubes are led by different nodes.
    let cl = Cluster::new(3, 1);
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    let regions: Vec<String> = (0..200).map(|i| format!("R{i}")).collect();
    let region_refs: Vec<&str> = regions.iter().map(String::as_str).collect();
    nodes[0].ok("POST", "/Dimensions", dim("Region", &region_refs));
    nodes[0].ok("POST", "/Dimensions", dim("Measure", &["Sales", "Units"]));
    nodes[0].ok("POST", "/Cubes", cube("Source"));
    nodes[0].ok("POST", "/Cubes", cube("Derived"));
    nodes[0].ok(
        "PATCH",
        "/Cubes('Derived')",
        json!({ "Rules": "['Sales'] = N: DB('Source', !Region, 'Sales') * 2;
" }),
    );
    let updates: Vec<Value> = regions
        .iter()
        .enumerate()
        .map(|(i, r)| json!({ "Tuple@odata.bind": [format!("Dimensions('Region')/Hierarchies('Region')/Elements('{r}')"), "Dimensions('Measure')/Hierarchies('Measure')/Elements('Sales')"], "Value": i + 1 }))
        .collect();
    nodes[0].ok("POST", concat!("/Cubes('Source')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    let q = "SELECT {[Region].[Region].Members} ON 0 FROM [Derived] WHERE ([Measure].[Measure].[Sales])";
    let want: Vec<Value> = std::iter::once(json!(200 * 201)).chain((0..200).map(|i| json!((i + 1) * 2))).collect();
    let mut remote = 0;
    for n in &nodes {
        let before: u64 = nodes.iter().map(|n| n.db().remote_read_requests()).sum();
        assert_eq!(n.mdx(q), want);
        let trips: u64 = nodes.iter().map(|n| n.db().remote_read_requests()).sum::<u64>() - before;
        assert!(trips <= 4, "{trips} round trips for a grid of 201 cells");
        remote += trips;
    }
    assert!(remote > 0, "the source cube should be read from another node");
    // The reads across nodes are counted for the pair of cubes (what
    // rebalancing weighs their edge with), in the direction they went.
    let seen: u64 = nodes.iter().map(|n| n.db().observed_cross_reads("Derived", "Source")).sum();
    assert!(seen >= 200, "{seen} cells read across nodes");
    assert_eq!(nodes.iter().map(|n| n.db().observed_cross_reads("Source", "Derived")).sum::<u64>(), 0);
    for n in nodes {
        n.stop();
    }
}

/// Totals of a cube whose rules read a cube led by another node: weighted
/// and nested totals, a rule reading a total of the other cube at every
/// leaf, a `C:` statement over them; every node gives the same answers,
/// cell by cell and as a grid, and they follow writes to the other cube
/// (what a node keeps of the totals is kept by the other cube's versions).
#[test]
fn totals_over_cubes_led_by_other_nodes() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    // One replica per shard: the two cubes are led by different nodes.
    let cl = Cluster::new(3, 1);
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    let acres: Vec<String> = (0..40).map(|i| format!("a{i}")).collect();
    let mut elements: Vec<Value> = acres.iter().map(|p| json!({ "Name": p })).collect();
    let mut edges: Vec<Value> = acres.iter().map(|p| json!({ "ParentName": "Total", "ComponentName": p })).collect();
    for total in ["Total", "Upland", "Netted"] {
        elements.push(json!({ "Name": total, "Type": "Consolidated" }));
    }
    for p in &acres[..10] {
        edges.push(json!({ "ParentName": "Upland", "ComponentName": p }));
    }
    edges.push(json!({ "ParentName": "Netted", "ComponentName": "Upland" }));
    edges.push(json!({ "ParentName": "Netted", "ComponentName": "a10", "Weight": -1 }));
    nodes[0].ok(
        "POST",
        "/Dimensions",
        json!({ "Name": "Acre", "Hierarchies": [{ "Name": "Acre", "Elements": elements, "Edges": edges }] }),
    );
    nodes[0].ok(
        "POST",
        "/Dimensions",
        json!({ "Name": "Fig", "Hierarchies": [{ "Name": "Fig",
            "Elements": [{ "Name": "Sales" }, { "Name": "Units" }, { "Name": "Share" }, { "Name": "Both", "Type": "Consolidated" }],
            "Edges": [{ "ParentName": "Both", "ComponentName": "Sales" }, { "ParentName": "Both", "ComponentName": "Units" }] }] }),
    );
    for c in ["Feedstock", "Tally"] {
        nodes[0].ok(
            "POST",
            "/Cubes",
            json!({ "Name": c, "Dimensions@odata.bind": ["Dimensions('Acre')", "Dimensions('Fig')"] }),
        );
    }
    nodes[0].ok(
        "PATCH",
        "/Cubes('Tally')",
        json!({ "Rules": "['Sales'] = N: DB('Feedstock', !Acre, 'Sales') * 2;\n['Units'] = N: DB('Feedstock', 'Total', 'Units');\n['Share'] = C: ['Sales'] \\ ['Units'];\n" }),
    );
    let cell = |acre: &str, fig: &str, v: f64| json!({ "Tuple@odata.bind": [format!("Dimensions('Acre')/Hierarchies('Acre')/Elements('{acre}')"), format!("Dimensions('Fig')/Hierarchies('Fig')/Elements('{fig}')")], "Value": v });
    let mut updates: Vec<Value> = Vec::new();
    for (i, p) in acres.iter().enumerate() {
        updates.push(cell(p, "Sales", (i + 1) as f64));
        updates.push(cell(p, "Units", 2.0));
    }
    nodes[0].ok(
        "POST",
        concat!("/Cubes('Feedstock')/", schema_alias!(), ".UpdateCells"),
        json!({ "Updates": updates }),
    );
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    // On different shards, whichever each was made on.
    let source = nodes[0].db().model().cube("Feedstock").unwrap().shard();
    if nodes[0].db().model().cube("Tally").unwrap().shard() == source {
        let other = (source + 1) % nodes[0].db().shard_count();
        nodes[0].ok("POST", "/Cubes('Tally')/saltydb.MoveToShard", json!({ "Shard": other }));
        wait_until("the move in every catalog", || {
            nodes.iter().all(|n| n.db().model().cube("Tally").is_ok_and(|c| c.shard() == other))
        });
    }
    let rows = ["Total", "Upland", "Netted", "a0", "a10"];
    let figs = ["Sales", "Units", "Both", "Share"];
    let grid = format!(
        "SELECT {{{}}} ON 0, {{{}}} ON 1 FROM [Tally]",
        figs.map(|f| format!("[Fig].[Fig].[{f}]")).join(","),
        rows.map(|r| format!("[Acre].[Acre].[{r}]")).join(",")
    );
    // (sales of a0, units of every acre together) -> the grid, row by row.
    let expected = |p0: f64, units: f64| -> Vec<Value> {
        let sales = |from: usize, to: usize| {
            2.0 * ((from + 1..=to).sum::<usize>() as f64 + if from == 0 { p0 - 1.0 } else { 0.0 })
        };
        let lines = [
            (sales(0, 40), 40.0 * units),
            (sales(0, 10), 10.0 * units),
            (sales(0, 10) - 22.0, 9.0 * units),
            (2.0 * p0, units),
            (22.0, units),
        ];
        let mut out = Vec::new();
        for (i, (s, u)) in lines.into_iter().enumerate() {
            // (Share: what the `C:` statement gives a total, nothing at a leaf.)
            let share = if i < 3 { json!(s / u) } else { Value::Null };
            out.extend([json!(s), json!(u), json!(s + u), share]);
        }
        out
    };
    let close = |got: &[Value], want: &[Value]| {
        got.len() == want.len()
            && got.iter().zip(want).all(|(g, w)| match (g.as_f64(), w.as_f64()) {
                (Some(g), Some(w)) => (g - w).abs() <= 1e-9 * w.abs().max(1.0),
                (g, w) => g.unwrap_or(0.0) == 0.0 && w.unwrap_or(0.0) == 0.0,
            })
    };
    let singly = |n: &Node| -> Vec<Value> {
        let mut out = Vec::new();
        for r in rows {
            for f in figs {
                out.extend(
                    n.mdx(&format!("SELECT {{[Fig].[Fig].[{f}]}} ON 0 FROM [Tally] WHERE ([Acre].[Acre].[{r}])")),
                );
            }
        }
        out
    };
    let want = expected(1.0, 80.0);
    for n in &nodes {
        // (Twice: the second read is answered from what the first kept.)
        for _ in 0..2 {
            let got = n.mdx(&grid);
            assert!(close(&got, &want), "grid on {}: {got:?} for {want:?}", n.http);
            let got = singly(n);
            assert!(close(&got, &want), "cell by cell on {}: {got:?} for {want:?}", n.http);
        }
    }
    // Written on another node than the first: a0 sells 101, a5 has 12 units.
    nodes[1].ok(
        "POST",
        concat!("/Cubes('Feedstock')/", schema_alias!(), ".UpdateCells"),
        json!({ "Updates": [cell("a0", "Sales", 101.0), cell("a5", "Units", 12.0)] }),
    );
    let want = expected(101.0, 90.0);
    for n in &nodes {
        wait_until("totals after a write to the cube read", || close(&n.mdx(&grid), &want));
        let got = singly(n);
        assert!(close(&got, &want), "cell by cell on {} after the write: {got:?} for {want:?}", n.http);
    }
    for n in nodes {
        n.stop();
    }
}

/// A cube moves to another shard while it is read: its cells, strings and
/// rules come along, writes afterwards land on the new shard, writers that
/// arrived during the move are not lost, and the staging cube is gone.
#[test]
fn cubes_move_between_shards() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 2);
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    let regions: Vec<String> = (0..300).map(|i| format!("R{i}")).collect();
    let region_refs: Vec<&str> = regions.iter().map(String::as_str).collect();
    nodes[0].ok("POST", "/Dimensions", dim("Region", &region_refs));
    nodes[0].ok(
        "POST",
        "/Dimensions",
        json!({ "Name": "Measure", "Hierarchies": [{ "Name": "Measure", "Elements": [
        { "Name": "Sales" }, { "Name": "Double" }, { "Name": "Note", "Type": "String" }] }] }),
    );
    nodes[0].ok("POST", "/Cubes", cube("Mover"));
    nodes[0].ok("PATCH", "/Cubes('Mover')", json!({ "Rules": "['Double'] = N: ['Sales'] * 2;\n" }));
    let tuple = |r: &str, m: &str| {
        json!([
            format!("Dimensions('Region')/Hierarchies('Region')/Elements('{r}')"),
            format!("Dimensions('Measure')/Hierarchies('Measure')/Elements('{m}')")
        ])
    };
    let mut updates: Vec<Value> = regions
        .iter()
        .enumerate()
        .map(|(i, r)| json!({ "Tuple@odata.bind": tuple(r, "Sales"), "Value": i + 1 }))
        .collect();
    updates.push(json!({ "Tuple@odata.bind": tuple("R7", "Note"), "Value": "seven" }));
    nodes[0].ok("POST", concat!("/Cubes('Mover')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    let from = nodes[0].db().model().cube("Mover").unwrap().shard();
    let to = (from + 1) % 3;
    let q = "SELECT {[Region].[Region].[Total], [Region].[Region].[R7]} ON 0, {[Measure].[Measure].[Sales], [Measure].[Measure].[Double], [Measure].[Measure].[Note]} ON 1 FROM [Mover]";
    let total = 300 * 301 / 2;
    let want = vec![json!(total), json!(8), json!(total * 2), json!(16), json!(""), json!("seven")];
    for n in &nodes {
        assert_eq!(n.mdx(q), want);
    }
    // Moved from another node than the one leading it, while every node
    // keeps reading it and one writer tries to write (it waits, then its
    // write lands on the new shard).
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        for n in &nodes {
            let (stop, want) = (&stop, &want);
            s.spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    assert_eq!(n.mdx(q), *want);
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        }
        let writer = s.spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            nodes[2].ok(
                "POST",
                concat!("/Cubes('Mover')/", schema_alias!(), ".UpdateCells"),
                json!({ "Updates": [{ "Tuple@odata.bind": tuple("R299", "Note"), "Value": "moved" }] }),
            );
        });
        let (status, body) = nodes[1].call("POST", "/Cubes('Mover')/saltydb.MoveToShard", Some(json!({ "Shard": to })));
        assert_eq!(status, 204, "{body}");
        writer.join().unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    wait_until("the move in every catalog", || {
        nodes.iter().all(|n| n.db().model().cube("Mover").unwrap().shard() == to)
    });
    let q2 = "SELECT {[Region].[Region].[Total], [Region].[Region].[R299]} ON 0, {[Measure].[Measure].[Double], [Measure].[Measure].[Note]} ON 1 FROM [Mover]";
    wait_until("reads after the move", || {
        nodes.iter().all(|n| n.mdx(q2) == vec![json!(total * 2), json!(600), json!(""), json!("moved")])
    });
    // Writes go to the new shard and are read everywhere.
    nodes[0].ok(
        "POST",
        concat!("/Cubes('Mover')/", schema_alias!(), ".UpdateCells"),
        json!({ "Updates": [{ "Tuple@odata.bind": tuple("R1", "Sales"), "Value": 1000 }] }),
    );
    let q3 = "SELECT {[Region].[Region].[Total]} ON 0 FROM [Mover] WHERE ([Measure].[Measure].[Double])";
    wait_until("replication after the move", || nodes.iter().all(|n| n.mdx(q3) == vec![json!((total - 2 + 1000) * 2)]));
    // The staging cube is gone, the cube is on its new shard everywhere,
    // and a restart keeps all of it.
    wait_until("staging cube removed", || {
        nodes.iter().all(|n| n.db().model().cube(&format!("{}Mover", saltydb_core::MOVING_PREFIX)).is_err())
    });
    for n in nodes {
        n.stop();
    }
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    wait_until("reads after restart", || nodes.iter().all(|n| n.mdx(q3) == vec![json!((total - 2 + 1000) * 2)]));
    for n in nodes {
        n.stop();
    }
}

#[test]
fn leader_failover_keeps_the_cluster_writable() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    nodes[0].ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    nodes[0].ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    nodes[0].ok("POST", "/Cubes", cube("C0"));
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    nodes[1].ok("POST", concat!("/Cubes('C0')/", schema_alias!(), ".Update"), update("North", 4.0));
    wait_until("replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    // Every node keeps every shard (3 replicas).
    let shard = nodes[0].db().model().cube("C0").unwrap().shard();
    let stored = |n: &Node| n.db().model().cube("C0").unwrap().stored_cells().0;
    wait_until("shard replication", || nodes.iter().all(|n| stored(n) == 1));

    // Stop the node leading both the catalog and C0's shard (the bootstrap
    // node leads both initially).
    let mut nodes = nodes;
    let leader = nodes.remove(0);
    leader.stop();
    let started = Instant::now();
    nodes[0].ok("POST", concat!("/Cubes('C0')/", schema_alias!(), ".Update"), update("South", 6.0));
    nodes[1].ok("POST", "/Dimensions", dim("Version", &["Actual"]));
    eprintln!("failover write after {} ms", started.elapsed().as_millis());
    let q = "SELECT {[Region].[Region].[Total]} ON 0 FROM [C0] WHERE ([Measure].[Measure].[Sales])";
    assert_eq!(nodes[0].mdx(q), vec![json!(10)]);
    assert_eq!(nodes[1].mdx(q), vec![json!(10)]);
    assert!(nodes[0].db().model().dimension("Version").is_ok());

    // The old leader rejoins as a follower and catches up.
    let a = cl.start(0, dir.path());
    wait_until("rejoin", || a.db().last_lsn() == nodes[0].db().last_lsn() && stored(&a) == 2);
    assert_eq!(a.mdx(q), vec![json!(10)]);
    let _ = shard;
    a.stop();
    for n in nodes {
        n.stop();
    }
}

/// With every write synced (the consensus log completes appends from its
/// flusher, and the entries a group applies are synced into the database's
/// log a batch at a time): writers on every node at once all succeed, every
/// node ends with the same cells, snapshots are built behind them, and a
/// node stopped and started again has them all.
#[test]
fn concurrent_writes_with_every_write_synced() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let mut cl = Cluster::new(3, 3);
    cl.sync = SyncMode::Always;
    cl.snapshot_every = 40;
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    let c = cl.start(2, dir.path());
    let regions = ["North", "South", "East", "West"];
    a.ok("POST", "/Dimensions", dim("Region", &regions));
    a.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    for i in 0..3 {
        a.ok("POST", "/Cubes", cube(&format!("C{i}")));
    }
    // (Every node knows every cube before writers ask any of them: equal
    // log positions at one moment did not mean that on a slow runner.)
    wait_until("replication", || {
        [&a, &b, &c].iter().all(|n| (0..3).all(|i| n.db().model().cube(&format!("C{i}")).is_ok()))
            && c.db().last_lsn() == a.db().last_lsn()
            && b.db().last_lsn() == a.db().last_lsn()
    });
    // Six writers, two per node; each owns one region of one cube and
    // writes rising values to it, with model changes in between.
    let rounds = 40;
    std::thread::scope(|s| {
        for (w, node) in [&a, &b, &c, &a, &b, &c].into_iter().enumerate() {
            s.spawn(move || {
                let (cube, region) = (format!("C{}", w % 3), regions[w / 3 * 2 + w % 2]);
                for i in 1..=rounds {
                    node.ok(
                        "POST",
                        &format!("/Cubes('{cube}')/{SCHEMA_ALIAS}.Update"),
                        update(region, (w * 1000 + i) as f64),
                    );
                    if i % 10 == 0 {
                        node.ok("POST", "/Dimensions", dim(&format!("D{w}x{i}"), &["x"]));
                    }
                }
            });
        }
    });
    let stored = |n: &Node, cube: &str| n.db().model().cube(cube).unwrap().stored_cells().0;
    wait_until("replication", || {
        [&b, &c]
            .iter()
            .all(|n| n.db().last_lsn() == a.db().last_lsn() && (0..3).all(|i| stored(n, &format!("C{i}")) == 2))
    });
    let read = |n: &Node, cube: &str| {
        n.mdx(&format!("SELECT {{[Region].[Region].Members}} ON 0 FROM [{cube}] WHERE ([Measure].[Measure].[Sales])"))
    };
    // (The replicas show what the owners hold: equal log positions at one
    // moment did not mean the last cells were applied on a busy machine.)
    wait_until("the replicas' cells", || {
        (0..3).all(|i| {
            let cube = format!("C{i}");
            let want = read(&a, &cube);
            read(&b, &cube) == want && read(&c, &cube) == want
        })
    });
    for i in 0..3 {
        let cube = format!("C{i}");
        let want = read(&a, &cube);
        // (Two writers per cube: their last values and the total.)
        assert_eq!(want.iter().filter(|v| v.as_f64().is_some_and(|x| x > 0.0)).count(), 3, "{want:?}");
        assert_eq!(read(&b, &cube), want);
        assert_eq!(read(&c, &cube), want);
    }
    assert!(a.db().model().dimension("D5x40").is_ok() && c.db().model().dimension("D0x10").is_ok());
    // A node stopped and started again has everything, and takes writes.
    let before: Vec<Vec<Value>> = (0..3).map(|i| read(&a, &format!("C{i}"))).collect();
    b.stop();
    let b = cl.start(1, dir.path());
    // (Its cells too: the catalog's position and the count of cells say
    // nothing of the last value written to a cell, which the node may
    // still be taking from the shard's log.)
    wait_until("recovery", || {
        b.db().last_lsn() == a.db().last_lsn()
            && before.iter().enumerate().all(|(i, cells)| read(&b, &format!("C{i}")) == *cells)
    });
    b.ok("POST", concat!("/Cubes('C1')/", schema_alias!(), ".Update"), update("North", 7.0));
    // (The members come with the total first.)
    wait_until("the write on every node", || [&a, &b, &c].iter().all(|n| read(n, "C1")[1] == json!(7)));
    // Increments from twelve threads through every node, to a cell nothing
    // was written to (South of C0, third after the total): each lands once
    // (the writes waiting for a group share an entry of its log, so they
    // take fewer entries than there are writes).
    a.ok(
        "POST",
        "/Processes",
        json!({ "Name": "Bump", "PrologProcedure": "CellIncrementN(1, 'C0', 'South', 'Sales');" }),
    );
    wait_until("the process on every node", || [&b, &c].iter().all(|n| n.db().model().process("Bump").is_ok()));
    let entries = |n: &Node| -> u64 {
        let status = n.ok("POST", "/saltydb.ClusterStatus", json!({}));
        status["Groups"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|g| !g["Shard"].is_null())
            .map(|g| g["LastLogIndex"].as_u64().unwrap_or(0))
            .sum()
    };
    let before = entries(&a);
    let (threads, each) = (12usize, 20usize);
    std::thread::scope(|s| {
        for t in 0..threads {
            let node = [&a, &b, &c][t % 3];
            s.spawn(move || {
                for _ in 0..each {
                    node.ok("POST", concat!("/Processes('Bump')/", schema_alias!(), ".ExecuteWithReturn"), json!({}));
                }
            });
        }
    });
    let want = json!((threads * each) as u64);
    wait_until("every increment on every node", || [&a, &b, &c].iter().all(|n| read(n, "C0")[2] == want));
    let taken = entries(&a) - before;
    assert!(taken > 0 && taken < (threads * each) as u64, "{taken} entries for {} increments", threads * each);
    for n in [a, b, c] {
        n.stop();
    }
}

/// Without a number of entries configured, a group builds a snapshot once
/// its log has grown by `SnapshotAfterLogMb`, on every node, and not for a
/// handful of small entries.
#[test]
fn snapshots_follow_the_size_of_the_log() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let mut cl = Cluster::new(3, 3);
    cl.snapshot_after_mb = 1;
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    let c = cl.start(2, dir.path());
    let snapshot = |n: &str| dir.path().join(n).join("raft").join("catalog").join("snapshot.meta").exists();
    for i in 0..12 {
        a.ok("POST", "/Dimensions", dim(&format!("Small{i}"), &["x"]));
    }
    wait_until("replication", || c.db().last_lsn() == a.db().last_lsn() && b.db().last_lsn() == a.db().last_lsn());
    std::thread::sleep(Duration::from_millis(2500));
    assert!(!snapshot("a") && !snapshot("b") && !snapshot("c"), "a snapshot after a few small entries");
    // More than a megabyte of entries.
    let names: Vec<String> = (0..4000).map(|i| format!("element number {i:06}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    for i in 0..12 {
        a.ok("POST", "/Dimensions", dim(&format!("Large{i}"), &names));
    }
    wait_until("snapshots", || snapshot("a") && snapshot("b") && snapshot("c"));
    a.ok("POST", "/Dimensions", dim("After", &["x"]));
    wait_until("replication", || c.db().last_lsn() == a.db().last_lsn());
    assert!(c.db().model().dimension("After").is_ok());
    for n in [a, b, c] {
        n.stop();
    }
}

#[test]
fn lagging_replica_catches_up_from_a_snapshot() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let mut cl = Cluster::new(3, 3);
    cl.snapshot_every = 5;
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    let c = cl.start(2, dir.path());
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South", "East", "West"]));
    a.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    a.ok("POST", "/Cubes", cube("C0"));
    wait_until("replication", || c.db().last_lsn() == a.db().last_lsn());
    c.stop();

    // Enough entries for several snapshots; the log behind them is purged.
    for i in 0..12 {
        a.ok("POST", "/Dimensions", dim(&format!("D{i}"), &["x"]));
    }
    let regions = ["North", "South", "East", "West"];
    for i in 0..16 {
        let r = regions[i % 4];
        b.ok("POST", concat!("/Cubes('C0')/", schema_alias!(), ".Update"), update(r, (i + 1) as f64));
    }
    a.ok("POST", "/Dimensions", dim("Region2", &["x"]));
    a.ok(
        "POST",
        "/Cubes",
        json!({ "Name": "C1", "Dimensions@odata.bind": ["Dimensions('Region2')", "Dimensions('Measure')"] }),
    );
    let purged = |n: usize, g: &str| dir.path().join(["a", "b", "c"][n]).join("raft").join(g).join("purged").exists();
    wait_until("catalog log purge", || purged(0, "catalog"));

    let c = cl.start(2, dir.path());
    // (What the snapshot holds, not only the same log position: on a busy
    // machine the position was reached before the model was installed.)
    wait_until("snapshot catch-up", || {
        c.db().last_lsn() == a.db().last_lsn()
            && c.db().model().dimension("D11").is_ok()
            && c.db().model().cube("C1").is_ok()
    });
    let q = "SELECT {[Region].[Region].[North],[Region].[Region].[West],[Region].[Region].[Total]} ON 0 FROM [C0] WHERE ([Measure].[Measure].[Sales])";
    let want = a.mdx(q);
    assert_eq!(want, vec![json!(13), json!(16), json!(58)]);
    let stored = |n: &Node| n.db().model().cube("C0").unwrap().stored_cells().0;
    wait_until("shard snapshot", || stored(&c) == 4);
    // (Kept as the snapshot is put in place: after its model is visible,
    // so a moment after what c reads shows it.)
    wait_until("catalog snapshot kept", || {
        dir.path().join("c").join("raft").join("catalog").join("snapshot.meta").exists()
    });

    // The installed state survives a restart of c (and of a, whose own log
    // was purged behind its snapshots).
    c.stop();
    a.stop();
    let a = cl.start(0, dir.path());
    let c = cl.start(2, dir.path());
    wait_until("recovery", || c.db().last_lsn() == b.db().last_lsn() && a.db().last_lsn() == b.db().last_lsn());
    assert_eq!(stored(&c), 4);
    assert!(c.db().model().dimension("D11").is_ok());
    b.ok("POST", concat!("/Cubes('C0')/", schema_alias!(), ".Update"), update("North", 100.0));
    // (Written through b: c answers from its own copy what it has seen
    // committed, and has this write a moment after b has. Read at once it
    // answered 13 on a busy machine.)
    wait_until("the write to reach c", || c.mdx(q)[0] == json!(100));
    a.stop();
    b.stop();
    c.stop();
}

/// A cube owned by a transaction on one node stays owned when the leader
/// of its shard, which granted the ownership, stops and another node takes
/// over: the new leader takes the ownership up before it takes a write, and
/// a plain writer through it waits until the transaction ends. (Ownership
/// lived in the old leader's memory: the new leader took writes of the cube
/// until the owner's next renewal, up to a fifth of a lease later.)
#[test]
fn a_cube_owned_at_a_leader_that_stops_stays_owned_at_the_next() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let mut nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    nodes[0].ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    nodes[0].ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    nodes[0].ok("POST", "/Cubes", cube("C0"));
    wait_until("catalog replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    let shard = nodes[0].db().model().cube("C0").unwrap().shard();
    let status = |n: &Node| n.ok("POST", "/saltydb.ClusterStatus", json!({}));
    let led_here = |n: &Node| {
        status(n)["Groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["Shard"] == json!(shard) && g["LedHere"] == json!(true))
    };
    let hold = |n: &Node, held: bool| n.registry.cluster().unwrap().hold_group("SalTyDB", shard, held).unwrap();
    // a leads the shard.
    hold(&nodes[1], true);
    hold(&nodes[2], true);
    wait_until("a to lead the shard", || led_here(&nodes[0]));
    hold(&nodes[1], false);
    hold(&nodes[2], false);
    nodes[0].ok_again("POST", concat!("/Cubes('C0')/", schema_alias!(), ".Update"), update("North", 1.0));

    // A transaction on c owns the cube at a.
    let c = nodes.pop().unwrap();
    let db = c.db();
    let mut tx = db.begin();
    tx.lock_cube("C0").unwrap();
    // a stops; b takes the shard over (c's member is held meanwhile).
    hold(&c, true);
    let a = nodes.remove(0);
    let b = nodes.pop().unwrap();
    a.stop();
    wait_until("b to lead the shard", || led_here(&b));
    hold(&c, false);
    let written = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        let writer = s.spawn(|| {
            let (status, body) =
                b.call("POST", concat!("/Cubes('C0')/", schema_alias!(), ".Update"), Some(update("North", 7.0)));
            written.store(true, std::sync::atomic::Ordering::Release);
            (status, body)
        });
        // Longer than a renewal's pause (a fifth of the lease, 3 s) and the
        // time the new leader waits for a node that does not answer (a).
        std::thread::sleep(Duration::from_secs(5));
        assert!(
            !written.load(std::sync::atomic::Ordering::Acquire),
            "a plain write went through the new leader while the cube was owned"
        );
        tx.commit().unwrap();
        let (status, body) = writer.join().unwrap();
        assert_eq!(status, 204, "{body}");
    });
    let q = "SELECT {[Region].[Region].[North]} ON 0 FROM [C0] WHERE ([Measure].[Measure].[Sales])";
    wait_until("the write read", || b.mdx(q) == vec![json!(7)]);
    b.stop();
    c.stop();
}

/// A replica that missed a cube's move, and is given an image of the
/// catalog in place of the records it missed (the leader's log has let go
/// of them), has the cube on its new shard with the cells the move brought
/// and what was written and cleared after it: not the cells of the cube's
/// old shard as it had them (architecture L-T8, on a running cluster).
#[test]
fn a_replica_given_a_catalog_image_after_a_missed_move_has_the_moved_cells() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let mut cl = Cluster::new(3, 3);
    cl.snapshot_every = 5;
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    let c = cl.start(2, dir.path());
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South", "East", "West"]));
    a.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    a.ok("POST", "/Cubes", cube("Mover"));
    for (r, v) in [("North", 1.0), ("South", 2.0), ("East", 3.0)] {
        a.ok_again("POST", concat!("/Cubes('Mover')/", schema_alias!(), ".Update"), update(r, v));
    }
    let local = |n: &Node| -> Result<Vec<f64>, String> {
        let model = n.db().model();
        let cube = model.cube("Mover").map_err(|e| e.to_string())?;
        let (region, measure) = (model.dimension("Region").unwrap(), model.dimension("Measure").unwrap());
        let sales = measure.cell_element("Sales").unwrap();
        let ids: Vec<[u32; 2]> =
            ["North", "South", "East", "West"].iter().map(|r| [region.cell_element(r).unwrap(), sales]).collect();
        let refs: Vec<&[u32]> = ids.iter().map(|k| &k[..]).collect();
        let read = model.read_many_plain(cube, &refs).map_err(|e| e.to_string())?;
        Ok(read.iter().map(|v| v.as_number().unwrap_or(0.0)).collect())
    };
    wait_for("the cells on c", || match local(&c)? {
        v if v == [1.0, 2.0, 3.0, 0.0] => Ok(()),
        v => Err(format!("{v:?}")),
    });
    let from = a.db().model().cube("Mover").unwrap().shard();
    let to = (from + 1) % 3;
    let purged = |n: usize| {
        let file = dir.path().join(["a", "b", "c"][n]).join("raft").join("catalog").join("purged");
        std::fs::metadata(file).and_then(|m| m.modified()).ok()
    };
    let purged_before = (purged(0), purged(1));
    c.stop();

    // The move, and writes after it (one cell cleared), while c is away.
    let (status, body) = a.call("POST", "/Cubes('Mover')/saltydb.MoveToShard", Some(json!({ "Shard": to })));
    assert_eq!(status, 204, "{body}");
    wait_until("the move on b", || b.db().model().cube("Mover").unwrap().shard() == to);
    b.ok_again("POST", concat!("/Cubes('Mover')/", schema_alias!(), ".Update"), update("West", 4.0));
    b.ok_again("POST", concat!("/Cubes('Mover')/", schema_alias!(), ".Update"), update("South", 0.0));
    b.ok_again("POST", concat!("/Cubes('Mover')/", schema_alias!(), ".Update"), update("North", 10.0));
    // Enough catalog entries for several snapshots: the log of the move is
    // let go of, and c can only be given an image.
    for i in 0..12 {
        a.ok("POST", "/Dimensions", dim(&format!("D{i}"), &["x"]));
    }
    // (Purged by both since c left: whichever leads has let go of what c
    // missed.)
    wait_until("catalog log purge on a and b", || {
        purged(0).is_some_and(|t| Some(t) != purged_before.0) && purged(1).is_some_and(|t| Some(t) != purged_before.1)
    });

    let c = cl.start(2, dir.path());
    wait_for("c to catch up through an image", || {
        let shard = c.db().model().cube("Mover").map(|k| k.shard()).map_err(|e| e.to_string())?;
        let cells = local(&c)?;
        if shard != to || cells != [10.0, 0.0, 3.0, 4.0] || c.db().model().dimension("D11").is_err() {
            return Err(format!(
                "shard {shard} (moved to {to}), cells {cells:?}, catalog LSN {} of {}",
                c.db().last_lsn(),
                a.db().last_lsn()
            ));
        }
        Ok(())
    });
    // And after a restart of c, as it keeps them.
    c.stop();
    let c = cl.start(2, dir.path());
    wait_for("c after a restart", || match local(&c)? {
        v if v == [10.0, 0.0, 3.0, 4.0] => Ok(()),
        v => Err(format!("{v:?}")),
    });
    assert_eq!(c.db().model().cube("Mover").unwrap().shard(), to);
    a.stop();
    b.stop();
    c.stop();
}

/// A shard whose cells are held in sorted runs: its snapshots are a
/// manifest and other names of the run files, and a replica too far behind
/// receives them as one stream and maps them as its own runs.
#[test]
fn lagging_replica_receives_the_runs_of_a_shard() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let mut cl = Cluster::new(3, 3);
    cl.snapshot_every = 5;
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    let c = cl.start(2, dir.path());
    let regions: Vec<String> = (1..=300).map(|i| format!("R{i}")).collect();
    let measures: Vec<String> = (1..=300).map(|i| format!("M{i}")).collect();
    a.ok("POST", "/Dimensions", dim("Region", &regions.iter().map(String::as_str).collect::<Vec<_>>()));
    a.ok("POST", "/Dimensions", dim("Measure", &measures.iter().map(String::as_str).collect::<Vec<_>>()));
    a.ok("POST", "/Cubes", cube("Grid300"));
    a.ok("POST", "/Processes", json!({ "Name": "FillGrid", "PrologProcedure":
        "i = 1;\nWHILE(i <= 300);\n j = 1;\n WHILE(j <= 300);\n  CellPutN(i * 1000 + j, 'Grid300', 'R' | NumberToString(i), 'M' | NumberToString(j));\n  j = j + 1;\n END;\n i = i + 1;\nEND;" }));
    wait_until("replication", || c.db().last_lsn() == a.db().last_lsn());
    c.stop();

    // 90,000 cells in one transaction (a sorted run on the nodes that
    // apply it), then entries enough for snapshots behind it.
    let v = b.ok("POST", concat!("/Processes('FillGrid')/", schema_alias!(), ".ExecuteWithReturn"), json!({}));
    assert_eq!(v["ProcessExecuteStatusCode"], "CompletedSuccessfully", "{v}");
    let tuple = |r: &str, m: &str| {
        json!([
            format!("Dimensions('Region')/Hierarchies('Region')/Elements('{r}')"),
            format!("Dimensions('Measure')/Hierarchies('Measure')/Elements('{m}')")
        ])
    };
    for i in 0..12 {
        b.ok(
            "POST",
            concat!("/Cubes('Grid300')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": tuple("R7", "M9") }], "Value": 0.5 + f64::from(i) }),
        );
    }
    let stored = |n: &Node| n.db().model().cube("Grid300").unwrap().stored_cells().0;
    assert_eq!(stored(&a), 90_000);
    assert!(
        !a.db().model().cube("Grid300").unwrap().storage().1.is_empty(),
        "the cells should be held in a sorted run"
    );
    let shard = format!("shard-{}", a.db().model().cube("Grid300").unwrap().shard());
    let group = |n: &str| dir.path().join(n).join("raft").join(&shard);
    wait_until("shard log purge", || group("a").join("purged").exists() && group("b").join("purged").exists());
    // The snapshot on disk: a manifest far smaller than the cells, and the
    // run files under names of its own.
    let parts = |n: &str| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(group(n))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|f| f.to_string_lossy().starts_with("parts-")))
            .flat_map(|p| std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>())
            .collect()
    };
    wait_until("snapshot parts", || !parts("a").is_empty());
    let manifest: u64 = std::fs::read_dir(group("a"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".data"))
        .filter_map(|e| e.metadata().ok().map(|m| m.len()))
        .sum();
    // (A part listed may be replaced by a newer snapshot's before it is read.)
    let in_parts: u64 = parts("a").iter().filter_map(|p| std::fs::metadata(p).ok().map(|m| m.len())).sum();
    assert!(manifest > 0 && manifest * 4 < in_parts, "manifest {manifest} bytes, parts {in_parts}");

    let c = cl.start(2, dir.path());
    wait_until("shard snapshot", || {
        stored(&c) == 90_000
            && c.db().applied_lsn(a.db().model().cube("Grid300").map(|w| w.shard()).ok())
                == a.db().applied_lsn(a.db().model().cube("Grid300").map(|w| w.shard()).ok())
    });
    assert!(c.db().model().cube("Grid300").unwrap().mapped_runs() > 0, "the runs received are mapped from run files");
    assert!(!parts("c").is_empty(), "the node keeps the snapshot it received as its own");
    let q = "SELECT {[Region].[Region].[R7],[Region].[Region].[R300],[Region].[Region].[Total]} ON 0 FROM [Grid300] WHERE ([Measure].[Measure].[M9])";
    let want = a.mdx(q);
    assert_eq!(want[0], json!(11.5));
    assert_eq!(want[1], json!(300_009));
    assert_eq!(c.mdx(q), want);
    let all = "SELECT {[Region].[Region].[Total]} ON 0 FROM [Grid300] WHERE ([Measure].[Measure].[Total])";
    assert_eq!(c.mdx(all), a.mdx(all));

    // The installed runs survive a restart, and writes go on.
    c.stop();
    let c = cl.start(2, dir.path());
    wait_until("recovery", || stored(&c) == 90_000);
    b.ok(
        "POST",
        concat!("/Cubes('Grid300')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple@odata.bind": tuple("R300", "M9") }], "Value": 1 }),
    );
    wait_until("a write after", || c.mdx(q)[1] == json!(1));
    // (Each node answers once it has applied the write: a may still be on its way.)
    wait_until("the write everywhere", || a.mdx(q)[1] == json!(1));
    assert_eq!(c.mdx(all), a.mdx(all));
    a.stop();
    b.stop();
    c.stop();
}

/// A model change and a transaction too large for one entry of the
/// consensus log (an entry is replicated within a heartbeat or not at all)
/// go as several entries and are applied as one on every node.
#[test]
fn large_commands_commit_as_several_entries() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, 3);
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    let regions: Vec<String> = (1..=20_000).map(|i| format!("R{i}")).collect();
    // (A small change first: the nodes have settled on their leaders.)
    nodes[0].ok("POST", "/Dimensions", dim("Measure", &["M1", "M2", "M3", "M4", "M5"]));
    wait_until("replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    nodes[0].ok("POST", "/Dimensions", dim("Region", &regions.iter().map(String::as_str).collect::<Vec<_>>()));
    nodes[0].ok("POST", "/Cubes", cube("Rows20k"));
    nodes[0].ok("POST", "/Processes", json!({ "Name": "FillGrid", "PrologProcedure":
        "i = 1;\nWHILE(i <= 20000);\n j = 1;\n WHILE(j <= 5);\n  CellPutN(i * 10 + j, 'Rows20k', 'R' | NumberToString(i), 'M' | NumberToString(j));\n  j = j + 1;\n END;\n i = i + 1;\nEND;" }));
    wait_until("replication", || nodes.iter().all(|n| n.db().last_lsn() == nodes[0].db().last_lsn()));
    for n in &nodes {
        assert!(n.db().model().dimension("Region").unwrap().id_capacity() > 20_000);
    }
    let v = nodes[1].ok("POST", concat!("/Processes('FillGrid')/", schema_alias!(), ".ExecuteWithReturn"), json!({}));
    assert_eq!(v["ProcessExecuteStatusCode"], "CompletedSuccessfully", "{v}");
    let stored = |n: &Node| n.db().model().cube("Rows20k").unwrap().stored_cells().0;
    wait_until("the cells on every node", || nodes.iter().all(|n| stored(n) == 100_000));
    let q = "SELECT {[Region].[Region].[R1],[Region].[Region].[R20000],[Region].[Region].[Total]} ON 0 FROM [Rows20k] WHERE ([Measure].[Measure].[M5])";
    let want = nodes[0].mdx(q);
    assert_eq!(want[0], json!(15));
    assert_eq!(want[1], json!(200_005));
    // (10 * the sum of 1..20000, and 5 for each.)
    assert_eq!(want[2], json!(2_000_200_000i64));
    for n in &nodes[1..] {
        assert_eq!(n.mdx(q), want);
    }
    // Both went in pieces: every node kept them until the command was applied.
    let shard = format!("shard-{}", nodes[0].db().model().cube("Rows20k").unwrap().shard());
    for n in ["a", "b", "c"] {
        for group in ["catalog", shard.as_str()] {
            let staged = dir.path().join(n).join("raft").join(group).join("staged");
            let done = std::fs::read_dir(&staged)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("done-"))
                .count();
            let open = std::fs::read_dir(&staged)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("open-"))
                .count();
            assert!(done >= 1 && open == 0, "{n}/{group}: {done} commands applied from pieces, {open} unfinished");
        }
    }
    // A node that restarts has the same cells (its records keep the entries' positions).
    let mut nodes = nodes;
    nodes.remove(2).stop();
    let c = cl.start(2, dir.path());
    wait_until("recovery", || stored(&c) == 100_000 && c.db().last_lsn() == nodes[0].db().last_lsn());
    assert_eq!(c.mdx(q), want);
    c.stop();
    for n in nodes {
        n.stop();
    }
}

/// A coordinator that stops after preparing: the shard's leader records an
/// abort once the transaction is old enough, and drops the writes.
#[test]
fn prepared_transactions_without_a_decision_are_aborted() {
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(2, 1);
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    a.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    a.ok("POST", "/Cubes", cube("C0"));
    a.ok("POST", "/Cubes", cube("C1"));
    wait_until("replication to b", || b.db().model().cube("C1").is_ok());
    let model = a.db().model();
    let coords = model.resolve(model.cube("C1").unwrap(), &["North".into(), "Sales".into()]).unwrap();
    let txid = a.db().prepare_without_decision("C1", &[CellWrite { coords, value: 42.0.into() }]).unwrap();
    // C1 lives on b (shard 1); the prepared writes survive a restart of b.
    assert_eq!(b.db().prepared_transactions(), 1);
    b.stop();
    let b = cl.start(1, dir.path());
    wait_until("b restarted with its prepared transaction", || b.db().prepared_transactions() == 1);
    let deadline = Instant::now() + Duration::from_secs(90);
    while b.db().prepared_transactions() > 0 {
        assert!(Instant::now() < deadline, "the prepared transaction was not resolved");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(a.db().transaction_decision(&txid), Some(false));
    let q = "SELECT {[Region].[Region].[North]} ON 0 FROM [C1] WHERE ([Measure].[Measure].[Sales])";
    assert_eq!(a.mdx(q), vec![Value::Null], "aborted writes are not applied");
    a.stop();
    b.stop();
}

/// Single cells are read through a sandbox from any node: where the cube's
/// cells are not, the node that has them answers through its copy of the
/// sandbox (once it has the sandbox's latest changes).
#[test]
fn sandbox_cells_are_read_from_every_node() {
    let _one = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    // One copy of each shard: a cube's cells live on exactly one node.
    let cl = Cluster::new(2, 1);
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    a.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    a.ok("POST", "/Cubes", cube("C0"));
    a.ok("POST", "/Cubes", cube("C1"));
    wait_until("the cubes on b", || b.call("GET", "/Cubes('C1')", None).0 == 200);
    for c in ["C0", "C1"] {
        a.ok("POST", &format!("/Cubes('{c}')/{SCHEMA_ALIAS}.Update"), update("North", 3.0));
        a.ok("POST", &format!("/Cubes('{c}')/{SCHEMA_ALIAS}.Update"), update("South", 4.0));
    }
    a.ok("POST", "/Sandboxes", json!({ "Name": "Plan" }));
    let read = |n: &Node, c: &str, sandbox: bool| -> Vec<Value> {
        let path = format!("/ExecuteMDX?$expand=Cells($select=Value){}", if sandbox { "&!sandbox=Plan" } else { "" });
        let mdx = format!("SELECT {{[Region].[Region].[North], [Region].[Region].[Total]}} ON 0 FROM [{c}] WHERE ([Measure].[Measure].[Sales])");
        let (s, v) = n.call("POST", &path, Some(json!({ "MDX": mdx })));
        assert_eq!(s, 201, "{path}: {v}");
        v["Cells"].as_array().unwrap().iter().map(|c| c["Value"].clone()).collect()
    };
    // Changes written into the sandbox through either node, read back at
    // once from both: each cube's cells are on one of them only.
    for (round, (writer, value)) in [(&a, 10), (&b, 20), (&a, 30)].into_iter().enumerate() {
        for c in ["C0", "C1"] {
            writer.ok(
                "POST",
                &format!("/Cubes('{c}')/{SCHEMA_ALIAS}.Update?!sandbox=Plan"),
                update("North", f64::from(value)),
            );
            for (name, n) in [("a", &a), ("b", &b)] {
                assert_eq!(
                    read(n, c, true),
                    [json!(value), json!(value + 4)],
                    "round {round}: {c} through the sandbox on {name}"
                );
                assert_eq!(read(n, c, false), [json!(3), json!(7)], "round {round}: {c} base data on {name}");
            }
        }
    }
    a.stop();
    b.stop();
}

/// `saltydb.ClusterStatus`: every node names the nodes and, for the
/// catalog and each shard, the members and the leader; of each group
/// exactly one node says it leads it.
#[test]
fn cluster_status_names_the_leaders() {
    let _one = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(2, 2);
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    a.ok("POST", "/Dimensions", dim("Region", &["North"]));
    let status = |n: &Node| n.ok("POST", "/saltydb.ClusterStatus", json!({}));
    wait_until("every group to have a leader both nodes know", || {
        let (sa, sb) = (status(&a), status(&b));
        let leaders =
            |s: &Value| s["Groups"].as_array().unwrap().iter().map(|g| g["Leader"].clone()).collect::<Vec<_>>();
        leaders(&sa).iter().all(|l| l.is_string()) && leaders(&sa) == leaders(&sb)
    });
    let (sa, sb) = (status(&a), status(&b));
    assert_eq!((&sa["Node"], &sb["Node"]), (&json!("a"), &json!("b")));
    for s in [&sa, &sb] {
        let ids: Vec<&str> = s["Nodes"].as_array().unwrap().iter().map(|n| n["Id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["a", "b"], "{s}");
        assert!(s["Nodes"][0]["Address"].as_str().unwrap().starts_with("127.0.0.1:"), "{s}");
        assert!(s["@odata.context"].as_str().unwrap().ends_with("saltydb.ClusterStatus"), "{s}");
    }
    let groups = sa["Groups"].as_array().unwrap();
    assert_eq!(groups[0]["Group"], json!("catalog"));
    assert!(groups.len() >= 2, "the catalog and at least one shard: {sa}");
    for (i, g) in groups.iter().enumerate() {
        let other = &sb["Groups"][i];
        // (In the order they took the group up: the node that started it first.)
        let mut members: Vec<&str> = g["Members"].as_array().unwrap().iter().map(|m| m.as_str().unwrap()).collect();
        members.sort_unstable();
        assert_eq!(members, ["a", "b"], "{g}");
        let led: Vec<bool> = [g, other].iter().map(|x| x["LedHere"].as_bool().unwrap()).collect();
        assert_eq!(led.iter().filter(|x| **x).count(), 1, "one leader of {}: {g} / {other}", g["Group"]);
        assert_eq!(g["Leader"], json!(if led[0] { "a" } else { "b" }), "{g}");
    }
    // The other node's clock, as last measured (the same machine's: in step).
    for (n, other) in [(&a, 1), (&b, 0)] {
        n.registry.cluster().unwrap().measure_clocks();
        let s = status(n);
        let offset = s["Nodes"][other]["ClockOffsetMs"].as_i64().unwrap_or_else(|| panic!("no offset: {s}"));
        assert!(offset.abs() < 1_000, "{s}");
        assert_eq!(s["Nodes"][1 - other]["ClockOffsetMs"], json!(0), "{s}");
    }
    a.stop();
    b.stop();
}

/// A transaction over the cubes of several shards: what it takes with two
/// and with three shards (the shards prepare, then commit, at the same
/// time: its length should not grow with their number).
#[test]
#[ignore = "performance measurement"]
fn two_phase_commit_times() {
    let _one = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    // (Every commit on disk before it is acknowledged, as in service.)
    let mut cl = Cluster::new(3, 1);
    cl.sync = SyncMode::Always;
    let nodes: Vec<Node> = (0..3).map(|i| cl.start(i, dir.path())).collect();
    let a = &nodes[0];
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    a.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    for c in ["C0", "C1", "C2"] {
        a.ok("POST", "/Cubes", cube(c));
    }
    wait_until("the cubes everywhere", || nodes.iter().all(|n| n.call("GET", "/Cubes('C2')", None).0 == 200));
    let model = a.db().model();
    let shards: Vec<u32> = ["C0", "C1", "C2"].iter().map(|c| model.cube(c).unwrap().shard()).collect();
    let ids = |c: &str| model.resolve(model.cube(c).unwrap(), &["South".into(), "Sales".into()]).unwrap();
    let write = |cubes: &[&str], x: f64| -> Vec<Op> {
        cubes
            .iter()
            .map(|c| Op::WriteCells { cube: (*c).into(), cells: vec![CellWrite { coords: ids(c), value: x.into() }] })
            .collect()
    };
    for cubes in [&["C0"][..], &["C0", "C1"][..], &["C0", "C1", "C2"][..]] {
        for i in 0..5 {
            a.db().execute(write(cubes, i as f64)).unwrap();
        }
        let n = 40;
        let t = std::time::Instant::now();
        for i in 0..n {
            a.db().execute(write(cubes, 100.0 + i as f64)).unwrap();
        }
        println!("a transaction over {} cube(s), shards {shards:?}: {:?} each", cubes.len(), t.elapsed() / n);
    }
    for n in nodes {
        n.stop();
    }
}

/// Many users writing a cube at once: their writes share entries of the
/// shard's log, and the log still says whose each change is.
#[test]
fn writes_of_several_users_share_an_entry_and_keep_their_users() {
    let _one = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(2, 2);
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    a.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    a.ok("POST", "/Cubes", cube("C0"));
    wait_until("the cube on b", || b.call("GET", "/Cubes('C0')", None).0 == 200);
    let model = a.db().model();
    let at = model.resolve(model.cube("C0").unwrap(), &["North".into(), "Sales".into()]).unwrap();
    drop(model);
    const WRITERS: usize = 12;
    const EACH: usize = 25;
    std::thread::scope(|s| {
        for w in 0..WRITERS {
            let (db, at) = (a.db(), at.clone());
            s.spawn(move || {
                saltydb_core::audit::act_as(&format!("planner{w}"), || {
                    for i in 0..EACH {
                        // (A value that says who wrote it.)
                        let value = (w * 1000 + i) as f64;
                        let cells = vec![CellWrite { coords: at.clone(), value: value.into() }];
                        db.execute(vec![Op::WriteCells { cube: "C0".into(), cells }]).unwrap();
                    }
                });
            });
        }
    });
    // Every change is in the log under its writer's name, on the leader
    // and on the follower.
    for (name, node) in [("a", &a), ("b", &b)] {
        wait_until("the follower to have applied", || {
            let mut n = 0;
            node.db()
                .logged_changes(|_| {
                    n += 1;
                    true
                })
                .unwrap();
            n >= WRITERS * EACH
        });
        let mut entries: std::collections::BTreeMap<u64, std::collections::BTreeSet<String>> = Default::default();
        let mut seen = 0;
        node.db()
            .logged_changes(|c| {
                let saltydb_core::CellValue::Number(x) = c.value else { panic!("{c:?}") };
                let writer = format!("planner{}", x as usize / 1000);
                assert_eq!(c.user.as_deref(), Some(writer.as_str()), "on {name}: {c:?}");
                entries.entry(c.lsn).or_default().insert(writer);
                seen += 1;
                true
            })
            .unwrap();
        assert_eq!(seen, WRITERS * EACH, "on {name}");
        let shared = entries.values().filter(|users| users.len() > 1).count();
        assert!(shared > 0, "on {name}: no entry held the writes of two users, of {} entries", entries.len());
    }
    a.stop();
    b.stop();
}

/// Writers of one cube, every commit on disk before it is acknowledged:
/// commits a second when all write under one name, and when each has a
/// name of its own (the same: an entry of the shard's log takes whoever's
/// writes are waiting).
#[test]
#[ignore = "performance measurement"]
fn many_users_write_one_cube() {
    let _one = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let mut cl = Cluster::new(2, 2);
    cl.sync = SyncMode::Always;
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    a.ok("POST", "/Dimensions", dim("Measure", &["Sales"]));
    a.ok("POST", "/Cubes", cube("C0"));
    wait_until("the cube on b", || b.call("GET", "/Cubes('C0')", None).0 == 200);
    let model = a.db().model();
    let at = model.resolve(model.cube("C0").unwrap(), &["North".into(), "Sales".into()]).unwrap();
    drop(model);
    for (what, own_names) in [("one name", false), ("a name each", true), ("one name", false), ("a name each", true)] {
        let (writers, each) = (32usize, 20usize);
        let t = std::time::Instant::now();
        std::thread::scope(|s| {
            for w in 0..writers {
                let (db, at) = (a.db(), at.clone());
                s.spawn(move || {
                    let name = if own_names { format!("planner{w}") } else { "planner".to_string() };
                    saltydb_core::audit::act_as(&name, || {
                        for i in 0..each {
                            let cells = vec![CellWrite { coords: at.clone(), value: ((w * 1000 + i) as f64).into() }];
                            db.execute(vec![Op::WriteCells { cube: "C0".into(), cells }]).unwrap();
                        }
                    });
                });
            }
        });
        let per_second = (writers * each) as f64 / t.elapsed().as_secs_f64();
        println!("{writers} writers under {what}: {per_second:.0} commits a second");
    }
    a.stop();
    b.stop();
}

/// A cube made, loaded in one request, given rules and queried at once,
/// all through the node that does not lead its shard, many cubes in a row:
/// every query finds the cells the load wrote (the node's own copy answers
/// only once it holds them). What a scenario of the contract suite does on
/// a cluster, where a query met none of a cube's stored cells.
#[test]
fn a_cube_loaded_through_a_replica_is_read_whole_at_once() {
    let _turn = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(2, 0);
    let nodes: Vec<Node> = (0..2).map(|i| cl.start(i, dir.path())).collect();
    let via = &nodes[1];
    let regions = ["North", "South", "East", "West", "Mid"];
    via.ok("POST", "/Dimensions", dim("Region", &regions));
    via.ok("POST", "/Dimensions", dim("Measure", &["Sales", "Twice"]));
    let mut replica_reads = 0;
    for round in 0..40u32 {
        let name = format!("L{round}");
        via.ok("POST", "/Cubes", cube(&name));
        let updates: Vec<Value> = regions
            .iter()
            .enumerate()
            .map(|(i, r)| {
                json!({ "Tuple@odata.bind": [
                    format!("Dimensions('Region')/Hierarchies('Region')/Elements('{r}')"),
                    "Dimensions('Measure')/Hierarchies('Measure')/Elements('Sales')"
                ], "Value": f64::from(round) * 10.0 + i as f64 + 0.5 })
            })
            .collect();
        via.ok("POST", &format!("/Cubes('{name}')/{SCHEMA_ALIAS}.UpdateCells"), json!({ "Updates": updates }));
        via.ok("PATCH", &format!("/Cubes('{name}')"), json!({ "Rules": "SKIPCHECK;\n['Twice'] = N: ['Sales'] * 2;" }));
        via.ok("POST", &format!("/Cubes('{name}')/{SCHEMA_ALIAS}.CheckRules"), json!({}));
        let total: f64 = (0..regions.len()).map(|i| f64::from(round) * 10.0 + i as f64 + 0.5).sum();
        for again in 0..3 {
            let cells = via.mdx(&format!(
                "SELECT {{[Measure].[Measure].[Sales], [Measure].[Measure].[Twice]}} ON 0, {{[Region].[Region].Members}} ON 1 FROM [{name}]"
            ));
            let got: Vec<f64> = cells.iter().map(|v| v.as_f64().unwrap_or(f64::NAN)).collect();
            let model = nodes[1].db().model();
            let held = model
                .cube(&name)
                .map(|c| (c.shard(), nodes[1].db().serves_reads(c), nodes[1].db().leads(c), c.stored_cells()));
            assert_eq!(
                // (The total's row first, then the regions'.)
                (got[0], got[1], got[2], got[3]),
                (total, total * 2.0, round as f64 * 10.0 + 0.5, (round as f64 * 10.0 + 0.5) * 2.0),
                "cube {name}, query {again}: {got:?}; the node asked holds {held:?}"
            );
        }
        replica_reads = nodes[1].db().reads_served_by_replicas();
    }
    // (The node asked answers from its own copy where it does not lead.)
    eprintln!("reads answered by the node's copy: {replica_reads}");
    for n in nodes {
        n.stop();
    }
}

/// A run on a cluster that adds an element and writes its attribute,
/// committed after another node added an element to the same dimension:
/// the value is the run's element's on every node, and the other element
/// has none. (The catalog gave the run's element the next id on its own
/// model, and the write, an id of the run's model, landed on the other
/// node's element.)
#[test]
fn a_runs_attribute_of_its_new_element_stays_with_it_on_a_cluster() {
    use saltydb_core::{AttrValue, CellValue, ElementType};
    let _one = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(2, 1);
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    a.ok(
        "POST",
        "/Dimensions('Region')/Hierarchies('Region')/ElementAttributes",
        json!({ "Name": "Code", "Type": "String" }),
    );
    wait_until("the attribute on b", || b.db().model().dimension("}ElementAttributes_Region").is_ok());
    let add = |name: &str| Op::AddElement {
        dimension: "Region".into(),
        hierarchy: String::new(),
        name: name.into(),
        element_type: ElementType::Numeric,
    };
    let db = b.db();
    let mut tx = db.begin();
    tx.execute(vec![add("East")]).unwrap();
    let model = tx.model();
    let cube = model.cube("}ElementAttributes_Region").unwrap();
    let coords = model.resolve(cube, &["East".into(), "Code".into()]).unwrap();
    tx.execute(vec![Op::WriteCells {
        cube: "}ElementAttributes_Region".into(),
        cells: vec![CellWrite { coords: coords.clone(), value: CellValue::String("E".into()) }],
    }])
    .unwrap();
    a.db().execute(vec![add("West")]).unwrap();
    let west = a.db().model().dimension("Region").unwrap().lookup("Region", "West").unwrap();
    assert_eq!(west, coords[0], "the other node's element took the run's id");
    tx.commit().unwrap();
    for (name, n) in [("a", &a), ("b", &b)] {
        wait_for(&format!("the attribute on {name}"), || {
            let model = n.db().model();
            let d = model.dimension("Region").map_err(|e| e.to_string())?;
            let code = |e: &str| d.lookup("Region", e).ok().and_then(|id| d.attribute_value("Code", id).cloned());
            match (code("East"), code("West")) {
                (Some(AttrValue::Text(t)), None) if t == "E" => Ok(()),
                seen => Err(format!("{seen:?}")),
            }
        });
    }
    a.stop();
    b.stop();
}

/// A run on a cluster that writes attributes of elements it added ends as
/// the same run on one node does, on every node: the value of an element
/// it deleted and added again is gone, and a write into a dimension it
/// made and deleted again is dropped (the catalog stages the run's
/// operations in their order, following each write's elements by name
/// where it stands among them).
#[test]
fn a_runs_later_attribute_writes_count_its_own_later_changes_on_a_cluster() {
    use saltydb_core::{AttrValue, AttributeKind, CellValue, ElementType};
    let _one = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(2, 1);
    let a = cl.start(0, dir.path());
    let b = cl.start(1, dir.path());
    a.ok("POST", "/Dimensions", dim("Region", &["North", "South"]));
    a.ok(
        "POST",
        "/Dimensions('Region')/Hierarchies('Region')/ElementAttributes",
        json!({ "Name": "Code", "Type": "String" }),
    );
    wait_until("the attribute on b", || b.db().model().dimension("}ElementAttributes_Region").is_ok());
    let add = |dimension: &str, name: &str| Op::AddElement {
        dimension: dimension.into(),
        hierarchy: String::new(),
        name: name.into(),
        element_type: ElementType::Numeric,
    };
    let code = |tx: &saltydb_core::Transaction<'_>, dimension: &str, element: &str, value: &str| {
        let cube = format!("}}ElementAttributes_{dimension}");
        let model = tx.model();
        let coords = model.resolve(model.cube(&cube).unwrap(), &[element.into(), "Code".into()]).unwrap();
        Op::WriteCells { cube, cells: vec![CellWrite { coords, value: CellValue::String(value.into()) }] }
    };
    let db = b.db();
    let mut tx = db.begin();
    tx.execute(vec![add("Region", "East")]).unwrap();
    let w = code(&tx, "Region", "East", "E");
    tx.execute(vec![w]).unwrap();
    tx.execute(vec![
        Op::DeleteElement { dimension: "Region".into(), hierarchy: String::new(), name: "East".into() },
        add("Region", "East"),
        add("Region", "West"),
    ])
    .unwrap();
    let w = code(&tx, "Region", "West", "W");
    tx.execute(vec![w]).unwrap();
    tx.commit().unwrap();

    let mut tx = db.begin();
    tx.execute(vec![
        Op::CreateDimension { name: "Scratch".into() },
        add("Scratch", "x"),
        Op::AddAttribute { dimension: "Scratch".into(), name: "Code".into(), kind: AttributeKind::String },
    ])
    .unwrap();
    let w = code(&tx, "Scratch", "x", "X");
    tx.execute(vec![w]).unwrap();
    tx.execute(vec![Op::DeleteDimension { name: "Scratch".into() }, add("Region", "Mid")]).unwrap();
    tx.commit().unwrap();
    for (name, n) in [("a", &a), ("b", &b)] {
        wait_for(&format!("the runs on {name}"), || {
            let model = n.db().model();
            let d = model.dimension("Region").map_err(|e| e.to_string())?;
            let code = |e: &str| d.lookup("Region", e).ok().map(|id| d.attribute_value("Code", id).cloned());
            let scratch = model.dimension("Scratch").is_ok();
            match (code("East"), code("West"), code("Mid"), scratch) {
                (Some(None), Some(Some(AttrValue::Text(w))), Some(None), false) if w == "W" => Ok(()),
                seen => Err(format!("{seen:?}")),
            }
        });
    }
    a.stop();
    b.stop();
}
