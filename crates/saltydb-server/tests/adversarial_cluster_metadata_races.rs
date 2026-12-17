//! Adversarial cluster tests of model changes racing data on the shards:
//! elements, edges, hierarchies, attributes, dimensions, cubes, rules,
//! subsets, views, processes and security changed through one node while
//! the cubes of other shards (and of the same one) are written, added to,
//! run by processes and read through every node at once. Afterwards every
//! node is compared with the others: its model element by element (names,
//! ids, types, edges, subsets, attributes, rules, placement) and its own
//! copy of every cube cell by cell. No fault is injected here; every test
//! bounds its running time.

use saltydb_core::name_prefix;
use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use saltydb_server::compat::SCHEMA_ALIAS;

use saltydb_server::testkit::http::{self, Answered};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use saltydb_core::config::SyncMode;
use saltydb_core::CellValue;
use saltydb_server::config::DatabaseConfig;
use saltydb_server::config::{ClusterConfig, ClusterNode, Config};
use saltydb_server::{router, Registry};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// A cluster (as in adversarial_cluster_state.rs)
// ---------------------------------------------------------------------------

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
const IDS: [&str; 3] = ["a", "b", "c"];
const DB: &str = "SalTyDB";
const ADMIN_PASSWORD: &str = "admin-pw-of-length";

struct Node {
    registry: Arc<Registry>,
    http: String,
    server: tokio::task::JoinHandle<()>,
    agent: ureq::Agent,
    /// `Authorization` sent with every request (a cluster with security).
    auth: Option<String>,
}

struct Cluster {
    rt: tokio::runtime::Runtime,
    peer_ports: Vec<u16>,
    http_ports: Vec<u16>,
    secure: bool,
}

impl Cluster {
    fn new(nodes: usize, secure: bool) -> Cluster {
        Cluster {
            secure,
            rt: tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap(),
            peer_ports: (0..nodes).map(|_| free_port()).collect(),
            http_ports: (0..nodes).map(|_| free_port()).collect(),
        }
    }

    fn config(&self, me: usize, dir: &Path) -> Config {
        let mut cfg = Config::default();
        let mut db = DatabaseConfig::in_dir(DB, dir.join(IDS[me]));
        db.storage.sync_mode = SyncMode::Never;
        if self.secure {
            db.security.mode = saltydb_server::config::SecurityMode::Basic;
            db.security.admin_password = ADMIN_PASSWORD.into();
        }
        cfg.databases = vec![db];
        cfg.cluster = Some(ClusterConfig {
            node_id: IDS[me].into(),
            catalog_node: "a".into(),
            secret: secret().into(),
            secret_file: None,
            shards: 0,
            replicas: 3,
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
                    id: IDS[i].into(),
                    address: format!("127.0.0.1:{}", self.peer_ports[i]),
                    shards: vec![],
                    failure_domain: None,
                })
                .collect(),
        });
        cfg
    }

    fn start(&self, me: usize, dir: &Path) -> Node {
        let cfg = self.config(me, dir);
        let registry = Arc::new(Registry::open(&cfg).unwrap());
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            match registry.start_cluster() {
                Ok(()) => break,
                Err(e) if Instant::now() < deadline && e.to_string().contains("cannot bind") => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("cannot start node {}: {e}", IDS[me]),
            }
        }
        let port = self.http_ports[me];
        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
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
            auth: self.secure.then(|| basic("Admin", ADMIN_PASSWORD)),
        }
    }

    /// Nodes started, a model of Region (R0..R5 under Total) and Measure
    /// (Sales, Units, and Note, a text), and cubes K0..Kk (K0 on shard 0,
    /// K1 on shard 1, K2 on shard 2).
    fn model(&self, dir: &Path, n: usize, cubes: usize) -> Vec<Node> {
        let nodes: Vec<Node> = (0..n).map(|i| self.start(i, dir)).collect();
        let regions: Vec<String> = (0..6).map(|i| format!("R{i}")).collect();
        let refs: Vec<&str> = regions.iter().map(String::as_str).collect();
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

fn basic(user: &str, pw: &str) -> String {
    use base64::Engine;
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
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
    /// A request as `auth` (or the node's own credentials): (0, error)
    /// when the connection broke.
    fn call_as(&self, auth: Option<&str>, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let url = format!("{}{}", self.http, path);
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if let Some(a) = auth.or(self.auth.as_deref()) {
            headers.push(("Authorization", a));
        }
        let r = match body {
            Some(b) => {
                headers.push(("Content-Type", "application/json"));
                http::request(&self.agent, method, &url, &headers, Some(b.to_string().as_bytes()))
            }
            None => http::request(&self.agent, method, &url, &headers, None),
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

    fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        self.call_as(None, method, path, body)
    }

    #[track_caller]
    fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (s, v) = self.call(method, path, Some(body));
        assert!((200..300).contains(&s), "{method} {path} on {}: {s} {v}", self.http);
        v
    }

    /// A change tried again while it is answered 503 (a group between
    /// leaders) or 404 (this node has not got a change it names yet), for
    /// 30 s at most: its status and answer once it is anything else.
    fn soon(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (s, v) = self.call(method, path, body.clone());
            if !(s == 503 || s == 404) || Instant::now() > deadline {
                return (s, v);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[track_caller]
    fn ok_soon(&self, method: &str, path: &str, body: Value) -> Value {
        let (s, v) = self.soon(method, path, Some(body));
        assert!((200..300).contains(&s), "{method} {path} on {}: {s} {v}", self.http);
        v
    }

    #[track_caller]
    fn delete(&self, path: &str) {
        let (s, v) = self.soon("DELETE", path, None);
        assert!((200..300).contains(&s), "DELETE {path} on {}: {s} {v}", self.http);
    }

    fn db(&self) -> Arc<saltydb_core::Database> {
        self.registry.default_db().clone()
    }

    fn try_mdx(&self, q: &str) -> Option<Vec<Value>> {
        let (s, v) = self.call("POST", "/ExecuteMDX?$expand=Cells($select=Value)", Some(json!({ "MDX": q })));
        (s == 201).then(|| v["Cells"].as_array().unwrap().iter().map(|c| c["Value"].clone()).collect())
    }

    /// A query's status and cell values.
    fn mdx_any(&self, q: &str) -> (u16, Vec<Value>) {
        let (s, v) = self.call("POST", "/ExecuteMDX?$expand=Cells($select=Value)", Some(json!({ "MDX": q })));
        let cells = if s == 201 {
            v["Cells"].as_array().unwrap().iter().map(|c| c["Value"].clone()).collect()
        } else {
            vec![v]
        };
        (s, cells)
    }

    #[track_caller]
    fn mdx(&self, q: &str) -> Vec<Value> {
        let v = self.ok("POST", "/ExecuteMDX?$expand=Cells($select=Value)", json!({ "MDX": q }));
        v["Cells"].as_array().unwrap().iter().map(|c| c["Value"].clone()).collect()
    }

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

    fn write(&self, cube: &str, region: &str, m: &str, v: impl Into<Value>) -> (u16, Value) {
        self.call("POST", &format!("/Cubes('{cube}')/{SCHEMA_ALIAS}.Update"), Some(update(region, m, v.into())))
    }

    #[track_caller]
    fn put(&self, cube: &str, region: &str, m: &str, v: impl Into<Value>) {
        let v = v.into();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (s, b) = self.write(cube, region, m, v.clone());
            if s == 204 {
                return;
            }
            assert!(Instant::now() < deadline, "the write of {cube} {region} {m} was not taken: {s} {b}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// One run of a process: (status, whether it said it completed).
    fn run(&self, process: &str, params: Value) -> (u16, bool, Value) {
        let (s, b) = self.call(
            "POST",
            &format!("/Processes('{process}')/{SCHEMA_ALIAS}.ExecuteWithReturn"),
            Some(json!({ "Parameters": params })),
        );
        let done = s == 201 && b["ProcessExecuteStatusCode"] == "CompletedSuccessfully";
        (s, done, b)
    }

    /// What this node's own copy of a cube stores in a cell (no query, no
    /// other node asked).
    fn own(&self, cube: &str, region: &str, m: &str) -> Option<CellValue> {
        let model = self.db().model();
        let c = model.cube(cube).ok()?;
        let coords = model.resolve(c, &[region.into(), m.into()]).ok()?;
        let text = model.dimension("Measure").ok()?.element_type(coords[1]) == saltydb_core::ElementType::String;
        Some(c.stored_now(&coords, text))
    }

    fn own_f(&self, cube: &str, region: &str, m: &str) -> f64 {
        match self.own(cube, region, m) {
            Some(CellValue::Number(n)) => n,
            Some(other) => panic!("a number in {cube} {region} {m}: {other:?}"),
            None => f64::NAN,
        }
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

fn cube_over(name: &str, d: &str) -> Value {
    json!({ "Name": name, "Dimensions@odata.bind": [format!("Dimensions('{d}')"), "Dimensions('Measure')"] })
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

/// Several cells of one measure in one cellset, in the order given.
fn cells_q(cube: &str, regions: &[&str], m: &str) -> String {
    let set: Vec<String> = regions.iter().map(|r| format!("[Region].[Region].[{r}]")).collect();
    format!("SELECT {{{}}} ON 0 FROM [{cube}] WHERE ([Measure].[Measure].[{m}])", set.join(", "))
}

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

#[track_caller]
fn caught_up(nodes: &[&Node]) {
    wait_until("the catalog on every node", || nodes.iter().all(|x| x.db().last_lsn() == nodes[0].db().last_lsn()));
}

fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

fn same(a: &Value, b: &Value) -> bool {
    let zero = |v: &Value| v.is_null() || v.as_f64() == Some(0.0);
    a == b || (a.as_f64().is_some() && a.as_f64() == b.as_f64()) || (zero(a) && zero(b))
}

fn same_all(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
}

/// The node a change went through answers `want` at once; every node
/// within a moment, and no node anything else afterwards.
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
    for round in 0..3 {
        for (i, n) in nodes.iter().enumerate() {
            let got = n.mdx(q);
            assert!(same_all(&got, want), "{q}: node {i} read {want:?} and then {got:?} (round {round})");
        }
    }
}

/// As `fresh`, for anything read from a node.
#[track_caller]
fn fresh_by<T: PartialEq + std::fmt::Debug>(nodes: &[&Node], what: &str, want: &T, read: impl Fn(&Node) -> T) {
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
const SUBSETS: &str = "/Dimensions('Region')/Hierarchies('Region')/Subsets";
const ATTRIBUTES: &str = "/Dimensions('Region')/Hierarchies('Region')/ElementAttributes";
const ATTRIBUTE_CUBE: &str = concat!("/Cubes('%7DElementAttributes_Region')/", schema_alias!(), ".Update");

fn attribute(element: &str, name: &str, value: Value) -> Value {
    json!({ "Cells": [{ "Tuple@odata.bind": [
        format!("Dimensions('Region')/Hierarchies('Region')/Elements('{element}')"),
        format!("Dimensions('}}ElementAttributes_Region')/Hierarchies('}}ElementAttributes_Region')/Elements('{name}')")
    ] }], "Value": value })
}

#[track_caller]
fn attribute_soon(n: &Node, element: &str, name: &str, value: Value) {
    n.ok_soon("POST", ATTRIBUTE_CUBE, attribute(element, name, value));
}

/// A cluster of three nodes in a folder of its own.
struct Three {
    nodes: Vec<Node>,
    _cl: Cluster,
    _dir: tempfile::TempDir,
    _turn: Turn,
}

fn three_secure(cubes: usize, secure: bool) -> Three {
    let turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let cl = Cluster::new(3, secure);
    let nodes = cl.model(dir.path(), 3, cubes);
    Three { nodes, _cl: cl, _dir: dir, _turn: turn }
}

fn three(cubes: usize) -> Three {
    three_secure(cubes, false)
}

impl Three {
    fn refs(&self) -> Vec<&Node> {
        self.nodes.iter().collect()
    }

    fn end(self) {
        stop(self.nodes);
    }
}

// ---------------------------------------------------------------------------
// Comparing the nodes
// ---------------------------------------------------------------------------

/// A node's model as text, element by element: every dimension's
/// hierarchies (members with their ids and types in order, edges, subsets),
/// attributes and their values, every cube's placement and rules, every
/// view, process, user. Sorted where the order is no part of the model.
fn model_print(n: &Node) -> String {
    let m = n.db().model();
    let mut dims: Vec<String> = Vec::new();
    for d in m.dimensions() {
        let mut out = String::new();
        let _ = writeln!(out, "D {}", d.name());
        for h in d.hierarchies() {
            let _ = writeln!(out, " H {}", h.name());
            for id in h.members() {
                let _ = writeln!(out, "  {id:?} {} {:?}", d.element_name(id), d.element_type(id));
            }
            let mut edges: Vec<String> = h
                .edges()
                .map(|e| format!("  {} > {} * {}", d.element_name(e.parent), d.element_name(e.child), e.weight))
                .collect();
            edges.sort();
            out.extend(edges.into_iter().map(|e| e + "\n"));
            let mut subsets: Vec<String> =
                h.subsets().map(|s| format!("  S {} {:?} {:?}", s.name, s.expression, s.elements)).collect();
            subsets.sort();
            out.extend(subsets.into_iter().map(|e| e + "\n"));
        }
        let mut attrs: Vec<String> = Vec::new();
        for a in d.attributes() {
            let mut line = format!(" A {} {:?}", a.name, a.kind);
            if let Some(h) = d.default_hierarchy() {
                for id in h.members() {
                    if let Some(v) = d.attribute_value(&a.name, id) {
                        let _ = write!(line, " {}={v:?}", d.element_name(id));
                    }
                }
            }
            attrs.push(line);
        }
        attrs.sort();
        out.extend(attrs.into_iter().map(|e| e + "\n"));
        dims.push(out);
    }
    dims.sort();
    let mut cubes: Vec<String> = m
        .cubes()
        .map(|c| {
            let mut views: Vec<String> = m.views(c).iter().map(|v| format!("{v:?}")).collect();
            views.sort();
            format!(
                "C {} shard {} created {} rules {:?} views {views:?}\n",
                c.name(),
                c.shard(),
                c.created_ms(),
                m.cube_rules(c).map(|r| r.text.clone())
            )
        })
        .collect();
    cubes.sort();
    let mut procs: Vec<String> =
        m.processes().map(|p| format!("P {} {:?} {:?} {:?}\n", p.name, p.prolog, p.data, p.epilog)).collect();
    procs.sort();
    let mut users: Vec<String> = m.users().map(|u| format!("U {} {}\n", u.name, u.enabled)).collect();
    users.sort();
    dims.concat() + &cubes.concat() + &procs.concat() + &users.concat()
}

/// What a node's own copy of a cube stores, cell by cell, by element names
/// (every leaf of each dimension's default hierarchy): `None` when the node
/// has no such cube.
fn own_cells(n: &Node, cube: &str) -> Option<BTreeMap<String, String>> {
    let m = n.db().model();
    let c = m.cube(cube).ok()?;
    let dims = m.cube_dims(c).ok()?;
    let axes: Vec<Vec<(saltydb_core::ElementId, String, bool)>> = dims
        .iter()
        .map(|d| {
            let h = d.default_hierarchy().unwrap();
            h.members()
                .filter(|id| d.element_type(*id) != saltydb_core::ElementType::Consolidated)
                .map(|id| (id, d.element_name(id).to_string(), d.element_type(id) == saltydb_core::ElementType::String))
                .collect()
        })
        .collect();
    let mut out = BTreeMap::new();
    if axes.iter().any(|a| a.is_empty()) || axes.iter().map(|a| a.len()).product::<usize>() > 200_000 {
        return Some(out);
    }
    let mut at = vec![0usize; axes.len()];
    loop {
        let coords: Vec<_> = at.iter().zip(&axes).map(|(i, a)| a[*i].0).collect();
        let text = at.last().zip(axes.last()).is_some_and(|(i, a)| a[*i].2);
        match c.stored_now(&coords, text) {
            CellValue::Number(v) if v != 0.0 => {
                let key: Vec<&str> = at.iter().zip(&axes).map(|(i, a)| a[*i].1.as_str()).collect();
                out.insert(key.join("/"), format!("{v:?}"));
            }
            CellValue::String(s) if !s.is_empty() => {
                let key: Vec<&str> = at.iter().zip(&axes).map(|(i, a)| a[*i].1.as_str()).collect();
                out.insert(key.join("/"), format!("{s:?}"));
            }
            _ => {}
        }
        let mut k = at.len();
        loop {
            if k == 0 {
                return Some(out);
            }
            k -= 1;
            at[k] += 1;
            if at[k] < axes[k].len() {
                break;
            }
            at[k] = 0;
        }
    }
}

/// Waits until every node has the same model and, of every cube of it, the
/// same cells in its own copy and as many stored cells (30 s at most):
/// the model's text. (No move is to be left half done.)
#[track_caller]
fn converged(nodes: &[&Node]) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let prints: Vec<String> = nodes.iter().map(|x| model_print(x)).collect();
        let mut diff = None;
        if let Some(i) = prints.iter().position(|p| *p != prints[0]) {
            diff = Some(first_difference(&prints[0], &prints[i], i));
        } else {
            let names: Vec<String> = nodes[0].db().model().cubes().map(|c| c.name().to_string()).collect();
            for k in &names {
                if k.starts_with(saltydb_core::MOVING_PREFIX) {
                    diff = Some(format!("a move of {k} is not done"));
                    break;
                }
                let cells: Vec<Option<BTreeMap<String, String>>> = nodes.iter().map(|x| own_cells(x, k)).collect();
                if let Some(i) = cells.iter().position(|c| *c != cells[0]) {
                    diff = Some(format!("cube {k}: node 0 holds {:?}, node {i} holds {:?}", cells[0], cells[i]));
                    break;
                }
                let stored: Vec<Option<(usize, usize)>> =
                    nodes.iter().map(|x| x.db().model().cube(k).ok().map(|c| c.stored_cells())).collect();
                if stored.iter().any(|s| *s != stored[0]) {
                    diff = Some(format!("cube {k}: stored cells {stored:?}"));
                    break;
                }
            }
        }
        match diff {
            None => return prints[0].clone(),
            Some(d) => assert!(Instant::now() < deadline, "the nodes differ: {d}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn first_difference(a: &str, b: &str, i: usize) -> String {
    let (la, lb): (Vec<&str>, Vec<&str>) = (a.lines().collect(), b.lines().collect());
    let at = la.iter().zip(&lb).position(|(x, y)| x != y).unwrap_or(la.len().min(lb.len()));
    format!(
        "the models of node 0 and node {i} differ at line {at}: {:?} / {:?}",
        la.get(at.saturating_sub(1)..(at + 2).min(la.len())),
        lb.get(at.saturating_sub(1)..(at + 2).min(lb.len()))
    )
}

// ---------------------------------------------------------------------------
// Traffic: writers and readers through every node
// ---------------------------------------------------------------------------

/// What the writers of a cell were told: the last value acknowledged, and
/// the values sent after it whose fate is not known (503, a broken
/// connection).
#[derive(Default, Debug, Clone)]
struct Book {
    acked: Option<f64>,
    unknown: Vec<f64>,
    made: usize,
}

#[derive(Default)]
struct Traffic {
    stop: AtomicBool,
    /// Answers no request may get here (a 500, a broken connection, or a
    /// 4xx where `lenient` is off).
    odd: Mutex<Vec<String>>,
    book: Mutex<BTreeMap<(String, String), Book>>,
    reads: AtomicUsize,
}

/// What the traffic may be told besides success and 503.
#[derive(Clone, Copy, PartialEq)]
enum Lenient {
    /// Nothing else: the model changes touch nothing the traffic names.
    No,
    /// A 4xx too (the change takes away what the traffic names).
    Refusals,
}

impl Traffic {
    fn odd(&self, what: String) {
        let mut odd = self.odd.lock().unwrap();
        if odd.len() < 20 {
            odd.push(what);
        }
    }

    fn judge(&self, lenient: Lenient, what: &str, s: u16, b: &Value) {
        let fine = match s {
            200..=299 | 503 => true,
            400..=499 => lenient == Lenient::Refusals,
            _ => false,
        };
        if !fine {
            self.odd(format!("{what}: {s} {}", b.to_string().chars().take(300).collect::<String>()));
        }
    }
}

/// Writers through every node (writer `i` owns the Sales of `R{i}` and
/// `R{i+3}` in every cube of `cubes`, setting them to rising numbers) and a
/// reader through every node (whole grids of the cubes), while `during`
/// runs and `tail` ms after. Every writer has at least one write taken.
fn traffic<R>(
    nodes: &[&Node],
    cubes: &[&str],
    lenient: Lenient,
    tail: u64,
    during: impl FnOnce() -> R,
) -> (R, Traffic) {
    let t = Traffic::default();
    let r = std::thread::scope(|sc| {
        for (i, node) in nodes.iter().enumerate() {
            let t = &t;
            sc.spawn(move || {
                let began = Instant::now();
                let mut j = 0u64;
                loop {
                    let stopping = t.stop.load(Ordering::Relaxed);
                    let all_made = {
                        let book = t.book.lock().unwrap();
                        cubes.iter().all(|k| book.get(&(k.to_string(), format!("R{i}"))).is_some_and(|b| b.made > 0))
                    };
                    if stopping && (all_made || began.elapsed() > Duration::from_secs(40)) {
                        break;
                    }
                    j += 1;
                    let k = cubes[(j as usize) % cubes.len()];
                    let r = if stopping || j.is_multiple_of(2) { format!("R{i}") } else { format!("R{}", i + 3) };
                    let v = (i as u64 * 1_000_000 + j) as f64;
                    let (s, b) = node.write(k, &r, "Sales", v);
                    t.judge(lenient, &format!("a write of {k} {r} through node {i}"), s, &b);
                    let mut book = t.book.lock().unwrap();
                    let e = book.entry((k.to_string(), r)).or_default();
                    if s == 204 {
                        e.acked = Some(v);
                        e.unknown.clear();
                        e.made += 1;
                    } else if s == 503 || s == 0 {
                        e.unknown.push(v);
                    }
                    drop(book);
                    if s != 204 {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            });
            sc.spawn(move || {
                let mut j = 0;
                while !t.stop.load(Ordering::Relaxed) {
                    j += 1;
                    let k = cubes[j % cubes.len()];
                    let (s, b) = node.call(
                        "POST",
                        "/ExecuteMDX?$expand=Cells($select=Value)",
                        Some(json!({ "MDX": grid_q(k) })),
                    );
                    t.judge(lenient, &format!("a read of {k} through node {i}"), s, &b);
                    t.reads.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        let _halt = Halt(&t.stop);
        let r = during();
        std::thread::sleep(Duration::from_millis(tail));
        t.stop.store(true, Ordering::Relaxed);
        r
    });
    (r, t)
}

impl Traffic {
    /// No answer that should not be, and of every cell written, what every
    /// node's own copy holds is the last value acknowledged (or one sent
    /// after it whose fate was not known). Call once the nodes converged.
    #[track_caller]
    fn check(&self, nodes: &[&Node]) {
        let odd = self.odd.lock().unwrap();
        assert!(odd.is_empty(), "answers no request may get: {odd:#?}");
        assert!(self.reads.load(Ordering::Relaxed) > 0, "no read was made");
        for ((k, r), b) in self.book.lock().unwrap().iter() {
            for (i, n) in nodes.iter().enumerate() {
                let has = n.own_f(k, r, "Sales");
                let fine = b.acked == Some(has) || b.unknown.contains(&has) || (b.acked.is_none() && has == 0.0);
                assert!(fine, "{k} {r} on node {i} holds {has}; the writers were told {b:?}");
            }
        }
    }
}

/// Sets a stop flag when dropped: a panic in the thread that runs the
/// changes stops the loops beside it, and the test fails instead of hanging.
struct Halt<'a>(&'a AtomicBool);

impl Drop for Halt<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Whether `s` is a 2xx.
fn ok2(s: u16) -> bool {
    (200..300).contains(&s)
}

/// Runs a process on every node `times` times each, all at once: of each
/// node the runs said completed, and those whose fate is not known.
fn runs_everywhere(
    nodes: &[&Node],
    process: &str,
    times: usize,
    params: impl Fn(usize, usize) -> Value + Sync,
) -> Vec<(usize, usize, bool)> {
    std::thread::scope(|sc| {
        let hs: Vec<_> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let params = &params;
                sc.spawn(move || {
                    (0..times)
                        .map(|j| {
                            let (s, done, b) = n.run(process, params(i, j));
                            assert!(s != 0 && s != 500, "a run of {process} through node {i}: {s} {b}");
                            (i, j, done)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    })
}

// ===========================================================================
// Elements
// ===========================================================================

/// Hazard: elements added through one node while every shard is written
/// and read through every node: a write of a shard validated against a
/// catalog that moved under it, a node whose element ids differ from the
/// others', a shard applying an entry before the catalog entry it needs.
/// Then the new elements are written in every cube, and every node holds
/// the same model and cells.
#[test]
fn elements_added_through_one_node_while_every_shard_is_written() {
    let t = three(3);
    let n = t.refs();
    let (_, tr) = traffic(&n, &["K0", "K1", "K2"], Lenient::No, 300, || {
        for i in 0..15 {
            n[i % 3].ok_soon("POST", ELEMENTS, json!({ "Name": format!("N{i}"), "Type": "Numeric" }));
            n[i % 3].ok_soon("POST", EDGES, json!({ "ParentName": "Total", "ComponentName": format!("N{i}") }));
        }
    });
    converged(&n);
    tr.check(&n);
    for i in 0..15 {
        n[i % 3].put(&format!("K{}", i % 3), &format!("N{i}"), "Units", i as f64 + 1.0);
    }
    converged(&n);
    for k in 0..3 {
        let want: f64 = (0..15).filter(|i| i % 3 == k).map(|i| i as f64 + 1.0).sum();
        fresh(&n, 0, &cell_q(&format!("K{k}"), "Total", "Units"), &[json!(want)]);
    }
    drop(n);
    t.end();
}

/// Hazard: each node makes elements of its own and writes them at once in
/// a cube of another shard, all three nodes at the same time: a write that
/// reaches its shard's leader before the leader's catalog has the element
/// must wait for it (read your own model change through another group),
/// never be refused or land on another element.
#[test]
fn elements_made_and_written_at_once_in_three_shards_through_three_nodes() {
    let t = three(3);
    let n = t.refs();
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                for j in 0..10 {
                    let e = format!("M{i}x{j}");
                    node.ok_soon("POST", ELEMENTS, json!({ "Name": e, "Type": "Numeric" }));
                    let k = format!("K{}", (i + j) % 3);
                    let (s, b) = node.write(&k, &e, "Sales", (i * 100 + j + 1) as f64);
                    assert_eq!(s, 204, "the write of {e} in {k} made a moment before through node {i}: {b}");
                    let got = node.mdx(&cell_q(&k, &e, "Sales"));
                    assert!(
                        same_all(&got, &[json!(i * 100 + j + 1)]),
                        "{e} in {k} read back through node {i}: {got:?}"
                    );
                }
            });
        }
    });
    converged(&n);
    for i in 0..3 {
        for j in 0..10 {
            let (e, k) = (format!("M{i}x{j}"), format!("K{}", (i + j) % 3));
            for x in &n {
                assert_eq!(x.own_f(&k, &e, "Sales"), (i * 100 + j + 1) as f64, "{e} in {k} on {}", x.http);
            }
        }
    }
    drop(n);
    t.end();
}

/// Hazard: an element deleted and made again over and over through one
/// node while it and other cells are written in three shards through the
/// others: once it is deleted for the last time and made again with no
/// writer left, no node may show any of its old cells (a purge missed on
/// one copy, or a write validated before the delete applied after it), and
/// the cells of the other elements are the last ones written.
#[test]
fn an_element_deleted_and_made_again_under_writers_comes_back_empty() {
    let t = three(3);
    let n = t.refs();
    n[0].ok("POST", ELEMENTS, json!({ "Name": "X", "Type": "Numeric" }));
    caught_up(&n);
    let stop = AtomicBool::new(false);
    let (_, tr) = traffic(&n, &["K0", "K1", "K2"], Lenient::No, 200, || {
        std::thread::scope(|sc| {
            let _halt = Halt(&stop);
            for (i, node) in n.iter().enumerate().skip(1) {
                let stop = &stop;
                sc.spawn(move || {
                    let mut j = 0;
                    while !stop.load(Ordering::Relaxed) {
                        j += 1;
                        let (s, b) = node.write(
                            &format!("K{}", j % 3),
                            "X",
                            if j % 4 == 0 { "Note" } else { "Units" },
                            if j % 4 == 0 { json!("x") } else { json!(j) },
                        );
                        assert!(s != 0 && s != 500, "a write of X through node {i}: {s} {b}");
                    }
                });
            }
            for _ in 0..6 {
                n[0].delete(&format!("{ELEMENTS}('X')"));
                std::thread::sleep(Duration::from_millis(60));
                n[0].ok_soon("POST", ELEMENTS, json!({ "Name": "X", "Type": "Numeric" }));
                std::thread::sleep(Duration::from_millis(60));
            }
            n[0].delete(&format!("{ELEMENTS}('X')"));
            stop.store(true, Ordering::Relaxed);
        });
    });
    converged(&n);
    tr.check(&n);
    n[2].ok_soon("POST", ELEMENTS, json!({ "Name": "X", "Type": "Numeric" }));
    converged(&n);
    for k in ["K0", "K1", "K2"] {
        for x in &n {
            let cells = own_cells(x, k).unwrap();
            let left: Vec<_> = cells.keys().filter(|c| c.starts_with("X/")).collect();
            assert!(left.is_empty(), "{k} on {} holds cells of the deleted X: {left:?}", x.http);
        }
        fresh(&n, 2, &cells_q(k, &["X"], "Units"), &[Value::Null]);
    }
    drop(n);
    t.end();
}

/// Hazard: a leaf made a consolidation (an edge put under it) through one
/// node while it is written in three shards through the others: once it is
/// a total, no copy may keep a stored number under it, its value is the sum
/// of its children on every node, and a copy that applied a write after the
/// change (one that was validated before it) differs from the others.
#[test]
fn a_leaf_made_a_total_while_written_through_other_nodes() {
    let t = three(3);
    let n = t.refs();
    n[0].ok("POST", ELEMENTS, json!({ "Name": "Kid", "Type": "Numeric" }));
    caught_up(&n);
    for k in ["K0", "K1", "K2"] {
        n[0].put(k, "Kid", "Sales", 7);
    }
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate().skip(1) {
            let stop = &stop;
            sc.spawn(move || {
                let mut j = 0;
                while !stop.load(Ordering::Relaxed) {
                    j += 1;
                    let (s, b) = node.write(&format!("K{}", j % 3), "R4", "Sales", j as f64);
                    assert!(s != 0 && s != 500, "a write of R4 through node {i}: {s} {b}");
                }
            });
        }
        std::thread::sleep(Duration::from_millis(300));
        n[0].ok_soon("POST", EDGES, json!({ "ParentName": "R4", "ComponentName": "Kid", "Weight": 1 }));
        std::thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::Relaxed);
    });
    converged(&n);
    for k in ["K0", "K1", "K2"] {
        for x in &n {
            let cells = own_cells(x, k).unwrap();
            assert!(
                !cells.keys().any(|c| c.starts_with("R4/")),
                "{k} on {} keeps cells of the total R4: {cells:?}",
                x.http
            );
        }
        fresh(&n, 0, &cell_q(k, "R4", "Sales"), &[json!(7)]);
    }
    drop(n);
    t.end();
}

/// Hazard: a numeric measure (the last dimension: what decides whether a
/// cell holds text) made a text element and back, by a patch of its
/// hierarchy through one node, while numbers are written to it in three
/// shards through the others: no copy may keep a number under a text
/// element, or keep what the others dropped.
#[test]
fn a_measure_made_text_and_back_while_numbers_are_written_to_it() {
    let t = three(3);
    let n = t.refs();
    let types = |units: &str| json!({ "Elements": [{ "Name": "Sales" }, { "Name": "Units", "Type": units }, { "Name": "Note", "Type": "String" }] });
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate().skip(1) {
            let stop = &stop;
            sc.spawn(move || {
                let mut j = 0;
                while !stop.load(Ordering::Relaxed) {
                    j += 1;
                    let (s, b) = node.write(&format!("K{}", j % 3), &format!("R{}", j % 6), "Units", j as f64);
                    assert!(s != 0 && s != 500, "a write of Units through node {i}: {s} {b}");
                }
            });
        }
        for round in 0..4 {
            std::thread::sleep(Duration::from_millis(120));
            let to = if round % 2 == 0 { "String" } else { "Numeric" };
            n[0].ok_soon("PATCH", "/Dimensions('Measure')/Hierarchies('Measure')", types(to));
        }
        stop.store(true, Ordering::Relaxed);
    });
    converged(&n);
    let m = n[0].db().model();
    let d = m.dimension("Measure").unwrap();
    assert_eq!(d.element_type(d.lookup("Measure", "Units").unwrap()), saltydb_core::ElementType::Numeric);
    drop(m);
    n[1].put("K1", "R0", "Units", 3);
    fresh(&n, 1, &cell_q("K1", "R0", "Units"), &[json!(3)]);
    converged(&n);
    drop(n);
    t.end();
}

/// Hazard: a hierarchy replaced whole (some elements dropped, the rest in
/// another order) through one node while the elements it keeps are written
/// in three shards through every node: the cells of a kept element must
/// stay with it on every copy (cells are kept by element ids; a copy that
/// renumbered them differently answers another element's value).
#[test]
fn a_hierarchy_replaced_whole_while_the_elements_it_keeps_are_written() {
    let t = three(3);
    let n = t.refs();
    for i in 0..6 {
        n[0].ok("POST", ELEMENTS, json!({ "Name": format!("Gone{i}"), "Type": "Numeric" }));
    }
    caught_up(&n);
    for k in ["K0", "K1", "K2"] {
        n[0].put(k, "Gone3", "Sales", 99);
    }
    let (_, tr) = traffic(&n, &["K0", "K1", "K2"], Lenient::No, 300, || {
        std::thread::sleep(Duration::from_millis(200));
        let kept = ["R5", "R4", "R3", "R2", "R1", "R0"];
        let mut elements: Vec<Value> = kept.iter().map(|e| json!({ "Name": e })).collect();
        elements.push(json!({ "Name": "Top", "Type": "Consolidated" }));
        let edges: Vec<Value> = kept.iter().map(|e| json!({ "ParentName": "Top", "ComponentName": e })).collect();
        n[1].ok_soon(
            "PATCH",
            "/Dimensions('Region')/Hierarchies('Region')",
            json!({ "Elements": elements, "Edges": edges }),
        );
    });
    converged(&n);
    tr.check(&n);
    for k in ["K0", "K1", "K2"] {
        let want: f64 = (0..6).map(|r| n[0].own_f(k, &format!("R{r}"), "Sales")).sum();
        fresh(&n, 2, &cell_q(k, "Top", "Sales"), &[json!(want)]);
        for x in &n {
            assert!(!own_cells(x, k).unwrap().keys().any(|c| c.starts_with("Gone")), "{k} on {}", x.http);
        }
    }
    drop(n);
    t.end();
}

/// Hazard: processes that write one element in two cubes of two shards in
/// one run (two-phase commit) while another node deletes the element and
/// makes it again: a run must land in both cubes or in neither, on every
/// copy (a shard that prepared its half against the element deleted
/// meanwhile, the other against the one made again).
#[test]
fn an_element_deleted_and_made_again_while_runs_write_it_in_two_shards() {
    let t = three(2);
    let n = t.refs();
    n[0].ok("POST", ELEMENTS, json!({ "Name": "E", "Type": "Numeric" }));
    n[0].ok(
        "POST",
        "/Processes",
        json!({ "Name": "Both", "Parameters": [{ "Name": "pV", "Value": 0 }],
            "PrologProcedure": "CellPutN(pV, 'K0', 'E', 'Sales');\r\nCellPutN(pV, 'K1', 'E', 'Sales');\r\n" }),
    );
    caught_up(&n);
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate().skip(1) {
            let stop = &stop;
            sc.spawn(move || {
                let mut j = 0;
                while !stop.load(Ordering::Relaxed) {
                    j += 1;
                    let (s, _, b) = node.run("Both", json!([{ "Name": "pV", "Value": i * 1000 + j }]));
                    assert!(s != 0 && s != 500, "a run through node {i}: {s} {b}");
                }
            });
        }
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(80));
            n[0].delete(&format!("{ELEMENTS}('E')"));
            std::thread::sleep(Duration::from_millis(80));
            n[0].ok_soon("POST", ELEMENTS, json!({ "Name": "E", "Type": "Numeric" }));
        }
        std::thread::sleep(Duration::from_millis(150));
        stop.store(true, Ordering::Relaxed);
    });
    wait_until("no prepared transaction", || n.iter().all(|x| x.db().prepared_transactions() == 0));
    converged(&n);
    for x in &n {
        let (a, b) = (x.own_f("K0", "E", "Sales"), x.own_f("K1", "E", "Sales"));
        assert_eq!(a, b, "half a run on {}: K0 holds {a}, K1 holds {b}", x.http);
    }
    drop(n);
    t.end();
}

/// Hazard: a process writes a leaf of one cube and another element of a
/// cube of another shard in each run while a third node makes the leaf a
/// consolidation: the run's cell of the leaf turned total is left out and
/// the rest commits (a run staged on the old model), and every copy holds
/// the same; no copy keeps a number under the total.
#[test]
fn a_leaf_made_a_total_while_runs_write_it_and_another_shard() {
    let t = three(2);
    let n = t.refs();
    for e in ["Leafy", "Kid", "Steady"] {
        n[0].ok("POST", ELEMENTS, json!({ "Name": e, "Type": "Numeric" }));
    }
    n[0].ok(
        "POST",
        "/Processes",
        json!({ "Name": "Pair", "Parameters": [{ "Name": "pV", "Value": 0 }],
            "PrologProcedure": "CellPutN(pV, 'K0', 'Leafy', 'Sales');\r\nCellPutN(pV, 'K1', 'Steady', 'Sales');\r\n" }),
    );
    caught_up(&n);
    let (done, unknown) = (Mutex::new(Vec::new()), Mutex::new(Vec::new()));
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        let (done, unknown) = (&done, &unknown);
        let node = n[1];
        let stop = &stop;
        sc.spawn(move || {
            let mut j = 0;
            while !stop.load(Ordering::Relaxed) {
                j += 1;
                let (s, ok, b) = node.run("Pair", json!([{ "Name": "pV", "Value": j }]));
                assert!(s != 0 && s != 500, "a run: {s} {b}");
                if ok {
                    done.lock().unwrap().push(j as f64)
                } else {
                    unknown.lock().unwrap().push(j as f64)
                }
            }
        });
        std::thread::sleep(Duration::from_millis(300));
        n[2].ok_soon("POST", EDGES, json!({ "ParentName": "Leafy", "ComponentName": "Kid" }));
        std::thread::sleep(Duration::from_millis(400));
        stop.store(true, Ordering::Relaxed);
    });
    wait_until("no prepared transaction", || n.iter().all(|x| x.db().prepared_transactions() == 0));
    converged(&n);
    let (done, unknown) = (done.into_inner().unwrap(), unknown.into_inner().unwrap());
    let last = done.last().copied().unwrap_or(0.0);
    for x in &n {
        let steady = x.own_f("K1", "Steady", "Sales");
        assert!(
            steady == last || unknown.iter().any(|u| *u == steady && *u > last),
            "Steady on {} holds {steady}, the last run completed wrote {last}",
            x.http
        );
        assert!(
            !own_cells(x, "K0").unwrap().keys().any(|c| c.starts_with("Leafy/")),
            "a number under the total Leafy on {}",
            x.http
        );
    }
    drop(n);
    t.end();
}

/// Hazard: read your own model change through another node: an element
/// made through one node is written at once through a second and read at
/// once through a third, round after round, while every shard is written.
/// The second node must take the write (its catalog catches up first), and
/// every node read it within a moment.
#[test]
fn an_element_made_through_one_node_is_written_through_another_at_once() {
    let t = three(3);
    let n = t.refs();
    let (_, tr) = traffic(&n, &["K0", "K1", "K2"], Lenient::No, 100, || {
        for i in 0..12 {
            let (maker, writer, reader) = (i % 3, (i + 1) % 3, (i + 2) % 3);
            let e = format!("Q{i}");
            n[maker].ok_soon("POST", ELEMENTS, json!({ "Name": e, "Type": "Numeric" }));
            let k = format!("K{}", i % 3);
            let (s, b) = n[writer].write(&k, &e, "Units", i as f64 + 1.0);
            assert_eq!(s, 204, "{e} written through node {writer} right after node {maker} made it: {b}");
            let (s, cells) = n[reader].mdx_any(&cell_q(&k, &e, "Units"));
            assert_eq!(s, 201, "{e} read through node {reader} right after it was made and written: {cells:?}");
        }
    });
    converged(&n);
    tr.check(&n);
    for i in 0..12 {
        fresh(&n, i % 3, &cell_q(&format!("K{}", i % 3), &format!("Q{i}"), "Units"), &[json!(i + 1)]);
    }
    drop(n);
    t.end();
}

/// Hazard: a total read together with its children in one cellset while
/// elements (written before they are put under it) join it through other
/// nodes: the cellset must be of one model, its total the sum of the
/// children it lists, never a total of one model beside children of
/// another (a consolidation kept from before).
#[test]
fn a_total_read_with_its_children_while_elements_join_it() {
    let t = three(1);
    let n = t.refs();
    for r in 0..6 {
        n[0].put("K0", &format!("R{r}"), "Sales", (r + 1) as f64);
    }
    let q = "SELECT {[Region].[Region].[Total], [Region].[Region].[Total].Children} ON 0 FROM [K0] WHERE ([Measure].[Measure].[Sales])";
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for node in &n {
            let (stop, bad) = (&stop, &bad);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if let Some(v) = node.try_mdx(q) {
                        let sum: f64 = v[1..].iter().map(num).sum();
                        if num(&v[0]) != sum {
                            bad.lock().unwrap().push(v);
                        }
                    }
                }
            });
        }
        for i in 0..8 {
            let e = format!("J{i}");
            n[i % 3].ok_soon("POST", ELEMENTS, json!({ "Name": e, "Type": "Numeric" }));
            n[i % 3].put("K0", &e, "Sales", 100.0 * (i + 1) as f64);
            n[i % 3].ok_soon("POST", EDGES, json!({ "ParentName": "Total", "ComponentName": e }));
        }
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(
        bad.is_empty(),
        "cellsets whose total is not the sum of the children they list: {:?}",
        &bad[..bad.len().min(4)]
    );
    converged(&n);
    drop(n);
    t.end();
}

// ===========================================================================
// Edges and hierarchies
// ===========================================================================

/// Hazard: an edge's weight changed again and again through one node while
/// the total and its leaves are read in one cellset through every node:
/// every answer must be the leaves weighed by one of the weights given,
/// never a total of another weight beside them.
#[test]
fn edge_weights_changed_while_the_total_is_read_with_its_leaves() {
    let t = three(1);
    let n = t.refs();
    for r in 0..6 {
        n[0].put("K0", &format!("R{r}"), "Sales", 10f64.powi(r));
    }
    let q = cells_q("K0", &["Total", "R0", "R1", "R2", "R3", "R4", "R5"], "Sales");
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for node in &n {
            let (stop, bad, q) = (&stop, &bad, &q);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if let Some(v) = node.try_mdx(q) {
                        let rest: f64 = v[1..].iter().map(num).sum::<f64>() - num(&v[2]);
                        let fine = [1.0, 2.0, 3.0, -1.0].iter().any(|w| num(&v[0]) == rest + w * num(&v[2]));
                        if !fine {
                            bad.lock().unwrap().push(v);
                        }
                    }
                }
            });
        }
        for (i, w) in [2.0, 3.0, -1.0, 1.0, 2.0, 3.0, 1.0].iter().enumerate() {
            n[i % 3].ok_soon(
                "PATCH",
                &format!("{EDGES}(ParentName='Total',ComponentName='R1')"),
                json!({ "Weight": w }),
            );
            std::thread::sleep(Duration::from_millis(40));
        }
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "totals of no weight given: {:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    fresh(&n, 0, &cell_q("K0", "Total", "Sales"), &[json!(111111.0)]);
    drop(n);
    t.end();
}

/// Hazard: leaves moved between two totals (East, West: the only children
/// of Top) through two nodes at once while every node reads Top, East and
/// West in one cellset: Top is East plus West in every answer (an answer
/// of one model), and every node ends with the same edges.
#[test]
fn leaves_moved_between_two_totals_through_two_nodes_at_once() {
    let t = three(1);
    let n = t.refs();
    for e in ["Top", "East", "West"] {
        n[0].ok("POST", ELEMENTS, json!({ "Name": e, "Type": "Consolidated" }));
    }
    n[0].ok("POST", EDGES, json!({ "ParentName": "Top", "ComponentName": "East" }));
    n[0].ok("POST", EDGES, json!({ "ParentName": "Top", "ComponentName": "West" }));
    for r in 0..6 {
        n[0].ok(
            "POST",
            EDGES,
            json!({ "ParentName": if r < 3 { "East" } else { "West" }, "ComponentName": format!("R{r}") }),
        );
        n[0].put("K0", &format!("R{r}"), "Sales", 10f64.powi(r));
    }
    let q = cells_q("K0", &["Top", "East", "West"], "Sales");
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for node in &n {
            let (stop, bad, q) = (&stop, &bad, &q);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if let Some(v) = node.try_mdx(q) {
                        if num(&v[0]) != num(&v[1]) + num(&v[2]) {
                            bad.lock().unwrap().push(v);
                        }
                    }
                }
            });
        }
        std::thread::scope(|inner| {
            for (mover, leaf) in [(1usize, "R0"), (2, "R5")] {
                let node = n[mover];
                inner.spawn(move || {
                    let mut at = if leaf == "R0" { "East" } else { "West" };
                    for _ in 0..6 {
                        let to = if at == "East" { "West" } else { "East" };
                        node.delete(&format!("{EDGES}(ParentName='{at}',ComponentName='{leaf}')"));
                        node.ok_soon("POST", EDGES, json!({ "ParentName": to, "ComponentName": leaf }));
                        at = to;
                    }
                });
            }
        });
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "Top is not East plus West: {:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    fresh(&n, 0, &cells_q("K0", &["Top", "East", "West"], "Sales"), &[json!(111111.0), json!(111.0), json!(111000.0)]);
    drop(n);
    t.end();
}

/// Hazard: two edges that would make a cycle together (P over Q, Q over P)
/// asked for through two nodes at the same moment, round after round: at
/// most one is taken each round, and no node ends with a cycle or with an
/// edge the others lack.
#[test]
fn edges_making_a_cycle_asked_through_two_nodes_at_once() {
    let t = three(1);
    let n = t.refs();
    for round in 0..8 {
        let (p, q) = (format!("P{round}"), format!("Q{round}"));
        n[0].ok_soon("POST", ELEMENTS, json!({ "Name": p, "Type": "Consolidated" }));
        n[0].ok_soon("POST", ELEMENTS, json!({ "Name": q, "Type": "Consolidated" }));
        caught_up(&n);
        let made: Vec<u16> = std::thread::scope(|sc| {
            let a = sc.spawn(|| n[1].soon("POST", EDGES, Some(json!({ "ParentName": p, "ComponentName": q }))).0);
            let b = sc.spawn(|| n[2].soon("POST", EDGES, Some(json!({ "ParentName": q, "ComponentName": p }))).0);
            vec![a.join().unwrap(), b.join().unwrap()]
        });
        assert!(
            made.iter().filter(|s| ok2(**s)).count() <= 1,
            "round {round}: both edges of a cycle were taken: {made:?}"
        );
        assert!(made.iter().all(|s| ok2(*s) || (400..500).contains(s)), "round {round}: {made:?}");
    }
    let print = converged(&n);
    for round in 0..8 {
        let (pq, qp) = (format!("P{round} > Q{round}"), format!("Q{round} > P{round}"));
        assert!(!(print.contains(&pq) && print.contains(&qp)), "a cycle of round {round} in the model");
    }
    drop(n);
    t.end();
}

/// Hazard: children put under one total through every node at once (a
/// change made from what a node knew of the total: one made through
/// another node in between would be lost): every child taken is there, on
/// every node, and the total adds them all up.
#[test]
fn children_put_under_one_total_through_every_node_at_once_are_all_kept() {
    let t = three(1);
    let n = t.refs();
    n[0].ok("POST", ELEMENTS, json!({ "Name": "Pool", "Type": "Consolidated" }));
    caught_up(&n);
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                for j in 0..8 {
                    let e = format!("C{i}x{j}");
                    node.ok_soon("POST", ELEMENTS, json!({ "Name": e, "Type": "Numeric" }));
                    if j % 2 == 0 {
                        node.ok_soon("POST", EDGES, json!({ "ParentName": "Pool", "ComponentName": e }));
                    } else {
                        node.ok_soon(
                            "POST",
                            &format!("{ELEMENTS}('Pool')/{SCHEMA_ALIAS}.SetComponent"),
                            json!({ "Element@odata.bind": format!("Dimensions('Region')/Hierarchies('Region')/Elements('{e}')"), "Weight": 1 }),
                        );
                    }
                    node.put("K0", &e, "Sales", 1.0);
                }
            });
        }
    });
    converged(&n);
    let mut kids = n[0].try_set("{[Region].[Region].[Pool].Children}").unwrap();
    kids.sort();
    assert_eq!(kids.len(), 24, "children of Pool: {kids:?}");
    fresh(&n, 0, &cell_q("K0", "Pool", "Sales"), &[json!(24)]);
    drop(n);
    t.end();
}

/// Hazard: an alternate hierarchy made, queried and deleted, and made again
/// with other children, through one node while every node queries through
/// it and writes the leaves under it: never a 500 or a broken connection,
/// and every answer one of a definition that existed (its total the sum of
/// its children as that definition has them).
#[test]
fn an_alternate_hierarchy_made_and_deleted_while_queried_through_it() {
    let t = three(1);
    let n = t.refs();
    for r in 0..6 {
        n[0].put("K0", &format!("R{r}"), "Sales", 10f64.powi(r));
    }
    let alt = |kids: &[&str]| {
        let mut elements: Vec<Value> = kids.iter().map(|k| json!({ "Name": k })).collect();
        elements.push(json!({ "Name": "AltTop", "Type": "Consolidated" }));
        let edges: Vec<Value> = kids.iter().map(|k| json!({ "ParentName": "AltTop", "ComponentName": k })).collect();
        json!({ "Name": "Alt", "Elements": elements, "Edges": edges })
    };
    let q = "SELECT {[Region].[Alt].[AltTop]} ON 0 FROM [K0] WHERE ([Measure].[Measure].[Sales])";
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate() {
            let (stop, bad) = (&stop, &bad);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let (s, v) = node.mdx_any(q);
                    let fine = match s {
                        201 => [111.0, 111000.0].contains(&num(&v[0])),
                        400..=499 | 503 => true,
                        _ => false,
                    };
                    if !fine {
                        bad.lock().unwrap().push(format!("node {i}: {s} {v:?}"));
                    }
                }
            });
        }
        for round in 0..6 {
            let kids: &[&str] = if round % 2 == 0 { &["R0", "R1", "R2"] } else { &["R3", "R4", "R5"] };
            n[round % 3].ok_soon("POST", "/Dimensions('Region')/Hierarchies", alt(kids));
            std::thread::sleep(Duration::from_millis(80));
            n[(round + 1) % 3].delete("/Dimensions('Region')/Hierarchies('Alt')");
        }
        n[0].ok_soon("POST", "/Dimensions('Region')/Hierarchies", alt(&["R3", "R4", "R5"]));
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "answers through the alternate hierarchy: {:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    fresh(&n, 0, q, &[json!(111000.0)]);
    drop(n);
    t.end();
}

/// Hazard: a hierarchy replaced whole through one node while another node
/// adds an element to it: one change is after the other on every node
/// (the element there or not, alike everywhere), and the cells of kept
/// elements stay with them.
#[test]
fn a_hierarchy_replaced_whole_while_another_node_adds_an_element() {
    let t = three(2);
    let n = t.refs();
    for r in 0..6 {
        n[0].put("K1", &format!("R{r}"), "Sales", (r + 1) as f64);
    }
    for round in 0..6 {
        let e = format!("Late{round}");
        let kept: Vec<String> = (0..6).map(|r| format!("R{}", (r + round) % 6)).collect();
        let mut elements: Vec<Value> = kept.iter().map(|e| json!({ "Name": e })).collect();
        elements.push(json!({ "Name": "Total", "Type": "Consolidated" }));
        let edges: Vec<Value> = kept.iter().map(|e| json!({ "ParentName": "Total", "ComponentName": e })).collect();
        let body = json!({ "Elements": elements, "Edges": edges });
        let (a, b) = std::thread::scope(|sc| {
            let a = sc.spawn(|| n[1].soon("PATCH", "/Dimensions('Region')/Hierarchies('Region')", Some(body.clone())));
            let b = sc.spawn(|| n[2].soon("POST", ELEMENTS, Some(json!({ "Name": e, "Type": "Numeric" }))));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert!(ok2(a.0), "round {round}: the patch: {a:?}");
        assert!(ok2(b.0) || (400..500).contains(&b.0), "round {round}: the element: {b:?}");
        converged(&n);
    }
    fresh(&n, 0, &cell_q("K1", "Total", "Sales"), &[json!(21)]);
    drop(n);
    t.end();
}

/// Hazard: a hierarchy's edges replaced (`PATCH` with `Edges`) through two
/// nodes at once, each with other edges: one replacement comes after the
/// other, so the hierarchy ends with exactly the edges one of them gave,
/// alike on every node. (The edges to take out were worked out from the
/// asked node's copy: one that did not have the other replacement's edges
/// yet left them, and the hierarchy ended with both sets.)
#[test]
fn a_hierarchys_edges_replaced_through_two_nodes_at_once_end_as_one_of_them() {
    let t = three(1);
    let n = t.refs();
    const HIERARCHY: &str = "/Dimensions('Region')/Hierarchies('Region')";
    n[0].ok("POST", ELEMENTS, json!({ "Name": "Top", "Type": "Consolidated" }));
    let set = |rs: std::ops::Range<usize>| -> Vec<Value> {
        rs.map(|r| json!({ "ParentName": "Top", "ComponentName": format!("R{r}") })).collect()
    };
    let names = |rs: std::ops::Range<usize>| -> Vec<String> { rs.map(|r| format!("Top/R{r}")).collect() };
    let edges = |x: &Node| {
        let (s, v) = x.call("GET", EDGES, None);
        assert_eq!(s, 200, "{v}");
        let mut got: Vec<String> = v["value"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| format!("{}/{}", e["ParentName"].as_str().unwrap(), e["ComponentName"].as_str().unwrap()))
            .collect();
        got.sort();
        got
    };
    for round in 0..12 {
        n[0].ok_soon("PATCH", HIERARCHY, json!({ "Edges": [] }));
        caught_up(&n);
        std::thread::scope(|sc| {
            let (one, two) = (n[1], n[2]);
            let first = json!({ "Edges": set(0..3) });
            let second = json!({ "Edges": set(3..6) });
            sc.spawn(move || one.ok_soon("PATCH", HIERARCHY, first));
            sc.spawn(move || two.ok_soon("PATCH", HIERARCHY, second));
        });
        caught_up(&n);
        let got = edges(n[0]);
        assert!(got == names(0..3) || got == names(3..6), "round {round}: the edges: {got:?}");
        for x in &n[1..] {
            assert_eq!(edges(x), got, "round {round}: the edges on {}", x.http);
        }
    }
    drop(n);
    t.end();
}

// ===========================================================================
// Attributes
// ===========================================================================

/// Hazard: attribute values written through every node at once (a text
/// and a number per element, each node its own elements) while every shard
/// is written: every node ends with the last value written of each, the
/// attribute writes going through the catalog in their order.
#[test]
fn attribute_values_written_through_every_node_while_cells_are_written() {
    let t = three(3);
    let n = t.refs();
    n[0].ok("POST", ATTRIBUTES, json!({ "Name": "Tag", "Type": "String" }));
    n[0].ok("POST", ATTRIBUTES, json!({ "Name": "Size", "Type": "Numeric" }));
    caught_up(&n);
    let (_, tr) = traffic(&n, &["K0", "K1", "K2"], Lenient::No, 200, || {
        std::thread::scope(|sc| {
            for (i, node) in n.iter().enumerate() {
                sc.spawn(move || {
                    for j in 0..10 {
                        for e in [format!("R{i}"), format!("R{}", i + 3)] {
                            attribute_soon(node, &e, "Tag", json!(format!("t{j}")));
                            attribute_soon(node, &e, "Size", json!(j));
                        }
                    }
                });
            }
        });
    });
    let print = converged(&n);
    tr.check(&n);
    for r in 0..6 {
        assert!(print.contains(&format!("R{r}=Text(\"t9\")")), "the last Tag of R{r}: {print}");
        assert!(print.contains(&format!("R{r}=Number(9.0)")), "the last Size of R{r}: {print}");
    }
    drop(n);
    t.end();
}

/// Hazard: an alias moved between two elements through one node again and
/// again while every node reads a cell by the alias: an answer is the cell
/// of one of the two elements (or a refusal while no element has it),
/// never another element's, never a 500.
#[test]
fn an_alias_moved_between_elements_while_read_by_it_on_every_node() {
    let t = three(1);
    let n = t.refs();
    n[0].ok("POST", ATTRIBUTES, json!({ "Name": "Nick", "Type": "Alias" }));
    for r in 0..6 {
        n[0].put("K0", &format!("R{r}"), "Sales", (r + 1) as f64);
    }
    let q = cell_q("K0", "Hot", "Sales");
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate() {
            let (stop, bad, q) = (&stop, &bad, &q);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let (s, v) = node.mdx_any(q);
                    let fine = match s {
                        201 => [1.0, 2.0].contains(&num(&v[0])),
                        400..=499 | 503 => true,
                        _ => false,
                    };
                    if !fine {
                        bad.lock().unwrap().push(format!("node {i}: {s} {v:?}"));
                    }
                }
            });
        }
        for round in 0..8 {
            let (from, to) = if round % 2 == 0 { ("R1", "R0") } else { ("R0", "R1") };
            attribute_soon(n[round % 3], from, "Nick", json!(""));
            attribute_soon(n[round % 3], to, "Nick", json!("Hot"));
        }
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "answers by the alias: {:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    fresh(&n, 0, &q, &[json!(2)]);
    drop(n);
    t.end();
}

/// Hazard: attributes made through every node at once, each given a value
/// at once through the node that made it: no attribute lost (a change of
/// the attribute list made from a node's own stale list), and every value
/// on every node.
#[test]
fn attributes_made_through_every_node_at_once_are_all_kept() {
    let t = three(1);
    let n = t.refs();
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                for j in 0..8 {
                    let a = format!("A{i}x{j}");
                    node.ok_soon(
                        "POST",
                        ATTRIBUTES,
                        json!({ "Name": a, "Type": if j % 2 == 0 { "String" } else { "Numeric" } }),
                    );
                    let (s, b) = node.call(
                        "POST",
                        ATTRIBUTE_CUBE,
                        Some(attribute(
                            &format!("R{}", j % 6),
                            &a,
                            if j % 2 == 0 { json!(format!("v{i}{j}")) } else { json!(i * 10 + j) },
                        )),
                    );
                    assert_eq!(s, 204, "the value of {a} written through node {i} right after it made it: {b}");
                }
            });
        }
    });
    let print = converged(&n);
    for i in 0..3 {
        for j in 0..8 {
            let a = format!(" A A{i}x{j} ");
            let line = print.lines().find(|l| l.starts_with(&a)).unwrap_or_else(|| panic!("{a} is missing: {print}"));
            let want = if j % 2 == 0 {
                format!("R{}=Text(\"v{i}{j}\")", j % 6)
            } else {
                format!("R{}=Number({:?})", j % 6, (i * 10 + j) as f64)
            };
            assert!(line.contains(&want), "{line}: not {want}");
        }
    }
    drop(n);
    t.end();
}

/// Hazard: an attribute a rule reads deleted and made again (with other
/// values) through one node while every node reads the rule's cells: no
/// 500, and once the last values are in, every node's rule cells follow
/// them (a rule value kept from the attribute's earlier life).
#[test]
fn an_attribute_a_rule_reads_deleted_and_made_again_while_read() {
    let t = three(2);
    let n = t.refs();
    n[0].ok("POST", ATTRIBUTES, json!({ "Name": "Factor", "Type": "Numeric" }));
    n[0].ok(
        "PATCH",
        "/Cubes('K1')",
        json!({ "Rules": "['Units'] = N: ['Sales'] * ATTRN('Region', !Region, 'Factor');" }),
    );
    for r in 0..6 {
        n[0].put("K1", &format!("R{r}"), "Sales", (r + 1) as f64);
        attribute_soon(n[0], &format!("R{r}"), "Factor", json!(2));
    }
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate() {
            let (stop, bad) = (&stop, &bad);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let (s, v) = node.mdx_any(&grid_q("K1"));
                    if !(s == 201 || s == 503) {
                        bad.lock().unwrap().push(format!("node {i}: {s} {v:?}"));
                    }
                }
            });
        }
        for round in 0..4 {
            n[round % 3].delete(&format!("{ATTRIBUTES}('Factor')"));
            n[round % 3].ok_soon("POST", ATTRIBUTES, json!({ "Name": "Factor", "Type": "Numeric" }));
            for r in 0..6 {
                attribute_soon(n[(round + 2) % 3], &format!("R{r}"), "Factor", json!(round + 3));
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "{:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    fresh(&n, 0, &cell_q("K1", "Total", "Units"), &[json!(21 * 6)]);
    fresh(&n, 1, &cell_q("K1", "R5", "Units"), &[json!(36)]);
    drop(n);
    t.end();
}

/// Hazard: a rule branching on text attributes in nested IFs (one
/// attribute choosing which other to look at) while the attributes change
/// through other nodes: every cellset is of one set of values (the three
/// branches give apart numbers), and once the changes are in every node
/// answers the last branch.
#[test]
fn a_rule_branching_on_text_attributes_while_they_change() {
    let t = three(2);
    let n = t.refs();
    for a in ["Kind", "Mode"] {
        n[0].ok("POST", ATTRIBUTES, json!({ "Name": a, "Type": "String" }));
    }
    n[0].ok(
        "PATCH",
        "/Cubes('K1')",
        json!({ "Rules": "['Units'] = N: IF(ATTRS('Region', !Region, 'Kind') @= 'hot', IF(ATTRS('Region', !Region, 'Mode') @= 'fast', ['Sales'] * 100, ['Sales'] * 10), IF(SUBST(ATTRS('Region', !Region, 'Mode'), 1, 1) @= 'f', ['Sales'] * 1000, ['Sales']));" }),
    );
    for r in 0..6 {
        n[0].put("K1", &format!("R{r}"), "Sales", 1);
    }
    let q = cells_q("K1", &["R0", "R1", "R2", "R3", "R4", "R5"], "Units");
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for node in &n {
            let (stop, bad, q) = (&stop, &bad, &q);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if let Some(v) = node.try_mdx(q) {
                        // (The attributes of every element change together:
                        // one cellset, one branch for all.)
                        if !v.iter().all(|x| same(x, &v[0])) || ![1.0, 10.0, 100.0, 1000.0].contains(&num(&v[0])) {
                            bad.lock().unwrap().push(v);
                        }
                    }
                }
            });
        }
        let plan = [("hot", "fast"), ("hot", "slow"), ("cold", "fine"), ("cold", "slow"), ("hot", "fast")];
        for (round, (kind, mode)) in plan.iter().enumerate() {
            let cells: Vec<Value> = (0..6)
                .flat_map(|r| {
                    [
                        json!({ "Tuple": [format!("R{r}"), "Kind"], "Value": kind }),
                        json!({ "Tuple": [format!("R{r}"), "Mode"], "Value": mode }),
                    ]
                })
                .collect();
            n[round % 3].ok_soon(
                "POST",
                concat!("/Cubes('%7DElementAttributes_Region')/", schema_alias!(), ".UpdateCells"),
                json!({ "Updates": cells }),
            );
        }
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "cellsets of mixed branches: {:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    fresh(&n, 0, &q, &[json!(100), json!(100), json!(100), json!(100), json!(100), json!(100)]);
    drop(n);
    t.end();
}

/// Hazard: a process sets an attribute of an element and writes its cell
/// in one run while another node deletes the element and makes another:
/// the attribute (sent to the catalog by the element's name) never lands on
/// another element, and every node holds the same values.
#[test]
fn an_attribute_set_by_runs_while_its_element_is_deleted_and_another_made() {
    let t = three(1);
    let n = t.refs();
    n[0].ok("POST", ATTRIBUTES, json!({ "Name": "Owner", "Type": "String" }));
    n[0].ok("POST", ELEMENTS, json!({ "Name": "Victim", "Type": "Numeric" }));
    n[0].ok(
        "POST",
        "/Processes",
        json!({ "Name": "Stamp", "Parameters": [{ "Name": "pV", "Value": 0 }],
            "PrologProcedure": "AttrPutS('mine', 'Region', 'Victim', 'Owner');\r\nCellPutN(pV, 'K0', 'Victim', 'Sales');\r\n" }),
    );
    caught_up(&n);
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        let stop = &stop;
        for (i, node) in n.iter().enumerate().skip(1) {
            sc.spawn(move || {
                let mut j = 0;
                while !stop.load(Ordering::Relaxed) {
                    j += 1;
                    let (s, _, b) = node.run("Stamp", json!([{ "Name": "pV", "Value": j }]));
                    assert!(s != 0 && s != 500, "a run through node {i}: {s} {b}");
                }
            });
        }
        for round in 0..6 {
            std::thread::sleep(Duration::from_millis(60));
            n[0].delete(&format!("{ELEMENTS}('Victim')"));
            n[0].ok_soon("POST", ELEMENTS, json!({ "Name": format!("Other{round}"), "Type": "Numeric" }));
            n[0].ok_soon("POST", ELEMENTS, json!({ "Name": "Victim", "Type": "Numeric" }));
        }
        stop.store(true, Ordering::Relaxed);
    });
    let print = converged(&n);
    let owner = print.lines().find(|l| l.starts_with(" A Owner")).unwrap_or_default().to_string();
    assert!(!owner.contains("Other"), "the attribute of Victim landed on another element: {owner}");
    drop(n);
    t.end();
}

// ===========================================================================
// Dimensions
// ===========================================================================

/// Hazard: a dimension no cube uses deleted and made again (with other
/// elements) through every node in turn while every shard is written and
/// read: then a cube over it is empty on every node, and holds what is
/// written to it.
#[test]
fn a_dimension_deleted_and_made_again_while_every_shard_is_written() {
    let t = three(3);
    let n = t.refs();
    n[0].ok("POST", "/Dimensions", dim("Spare", &["s0", "s1"]));
    caught_up(&n);
    let (_, tr) = traffic(&n, &["K0", "K1", "K2"], Lenient::No, 200, || {
        for round in 0..6 {
            n[round % 3].delete("/Dimensions('Spare')");
            let leaves: Vec<String> = (0..3).map(|i| format!("s{}", round * 3 + i)).collect();
            let refs: Vec<&str> = leaves.iter().map(String::as_str).collect();
            n[round % 3].ok_soon("POST", "/Dimensions", dim("Spare", &refs));
        }
    });
    converged(&n);
    tr.check(&n);
    n[1].ok_soon("POST", "/Cubes", cube_over("SpareCube", "Spare"));
    let (s, b) = n[2].soon(
        "POST",
        concat!("/Cubes('SpareCube')/", schema_alias!(), ".Update"),
        Some(json!({ "Cells": [{ "Tuple@odata.bind": ["Dimensions('Spare')/Hierarchies('Spare')/Elements('s16')", "Dimensions('Measure')/Hierarchies('Measure')/Elements('Sales')"] }], "Value": 4 })),
    );
    assert_eq!(s, 204, "{b}");
    converged(&n);
    for x in &n {
        assert_eq!(own_cells(x, "SpareCube").unwrap().len(), 1, "{}", x.http);
    }
    drop(n);
    t.end();
}

/// Hazard: a cube made over a dimension through one node while another
/// node deletes the dimension, round after round: one of the two is first
/// everywhere; never a cube over a dimension that is gone (on any node).
#[test]
fn a_cube_made_over_a_dimension_while_it_is_deleted() {
    let t = three(1);
    let n = t.refs();
    for round in 0..8 {
        let (d, c) = (format!("Dz{round}"), format!("Cz{round}"));
        n[0].ok_soon("POST", "/Dimensions", dim(&d, &["z"]));
        caught_up(&n);
        let (made, gone) = std::thread::scope(|sc| {
            let a = sc.spawn(|| n[1].call("POST", "/Cubes", Some(cube_over(&c, &d))));
            let b = sc.spawn(|| n[2].call("DELETE", &format!("/Dimensions('{d}')"), None));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert!(made.0 != 500 && gone.0 != 500 && made.0 != 0 && gone.0 != 0, "round {round}: {made:?} {gone:?}");
        assert!(
            !(ok2(made.0) && ok2(gone.0)),
            "round {round}: the cube was made and its dimension deleted: {made:?} {gone:?}"
        );
        converged(&n);
        for x in &n {
            let m = x.db().model();
            if m.cube(&c).is_ok() {
                assert!(m.dimension(&d).is_ok(), "round {round}: {c} over the deleted {d} on {}", x.http);
            }
        }
    }
    drop(n);
    t.end();
}

/// Hazard: a dimension and the only cube over it deleted through two nodes
/// at once, round after round: the dimension may go only once the cube has;
/// every node ends alike, and a cube made again over a dimension made again
/// is empty.
#[test]
fn a_dimension_and_its_only_cube_deleted_through_two_nodes_at_once() {
    let t = three(1);
    let n = t.refs();
    for round in 0..6 {
        let (d, c) = (format!("Dy{round}"), format!("Cy{round}"));
        n[0].ok_soon("POST", "/Dimensions", dim(&d, &["y"]));
        n[0].ok_soon("POST", "/Cubes", cube_over(&c, &d));
        n[0].ok_soon(
            "POST",
            &format!("/Cubes('{c}')/{SCHEMA_ALIAS}.Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": [format!("Dimensions('{d}')/Hierarchies('{d}')/Elements('y')"), "Dimensions('Measure')/Hierarchies('Measure')/Elements('Sales')"] }], "Value": 5 }),
        );
        caught_up(&n);
        let (gone_c, gone_d) = std::thread::scope(|sc| {
            let a = sc.spawn(|| n[1].call("DELETE", &format!("/Cubes('{c}')"), None));
            let b = sc.spawn(|| n[2].call("DELETE", &format!("/Dimensions('{d}')"), None));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert!(ok2(gone_c.0), "round {round}: the cube: {gone_c:?}");
        assert!(ok2(gone_d.0) || gone_d.0 == 400, "round {round}: the dimension: {gone_d:?}");
        converged(&n);
        if !ok2(gone_d.0) {
            n[2].delete(&format!("/Dimensions('{d}')"));
        }
        n[1].ok_soon("POST", "/Dimensions", dim(&d, &["y"]));
        n[2].ok_soon("POST", "/Cubes", cube_over(&c, &d));
        converged(&n);
        for x in &n {
            assert!(
                own_cells(x, &c).unwrap().is_empty(),
                "round {round}: {c} made again holds old cells on {}",
                x.http
            );
        }
    }
    drop(n);
    t.end();
}

/// Hazard: a dimension made again with its elements in the reverse order
/// (new ids for old names) and its cube made again, through other nodes,
/// while every shard is written: the new cube's cells are found by name on
/// every node, the ids every node gives a name are the same.
#[test]
fn a_dimension_made_again_in_another_order_keeps_cells_by_name() {
    let t = three(3);
    let n = t.refs();
    let leaves = ["a0", "a1", "a2", "a3"];
    n[0].ok("POST", "/Dimensions", dim("Aisle", &leaves));
    n[0].ok("POST", "/Cubes", cube_over("Shelf", "Aisle"));
    let put = |x: &Node, e: &str, v: f64| {
        x.ok_soon(
            "POST",
            concat!("/Cubes('Shelf')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": [format!("Dimensions('Aisle')/Hierarchies('Aisle')/Elements('{e}')"), "Dimensions('Measure')/Hierarchies('Measure')/Elements('Sales')"] }], "Value": v }),
        );
    };
    put(n[0], "a0", 1.0);
    let (_, tr) = traffic(&n, &["K0", "K1", "K2"], Lenient::No, 200, || {
        for round in 0..3 {
            n[round % 3].delete("/Cubes('Shelf')");
            n[round % 3].delete("/Dimensions('Aisle')");
            let order: Vec<&str> =
                if round % 2 == 0 { leaves.iter().rev().copied().collect() } else { leaves.to_vec() };
            n[round % 3].ok_soon("POST", "/Dimensions", dim("Aisle", &order));
            n[round % 3].ok_soon("POST", "/Cubes", cube_over("Shelf", "Aisle"));
            put(n[(round + 1) % 3], "a1", 10.0 + round as f64);
        }
    });
    converged(&n);
    tr.check(&n);
    for x in &n {
        let cells = own_cells(x, "Shelf").unwrap();
        assert_eq!(
            cells.into_iter().collect::<Vec<_>>(),
            vec![("a1/Sales".to_string(), "12.0".to_string())],
            "{}",
            x.http
        );
    }
    drop(n);
    t.end();
}

/// Hazard: dimensions of the same few names made and deleted through every
/// node at once in a storm: every node ends with the same dimensions, each
/// whole (its elements, its attribute dimension and cube with it or not).
#[test]
fn dimensions_of_the_same_names_made_and_deleted_through_every_node_at_once() {
    let t = three(1);
    let n = t.refs();
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                for j in 0..12 {
                    let d = format!("Storm{}", j % 3);
                    let (s, b) = if (i + j) % 2 == 0 {
                        node.call("POST", "/Dimensions", Some(dim(&d, &[&format!("e{i}")])))
                    } else {
                        node.call("DELETE", &format!("/Dimensions('{d}')"), None)
                    };
                    assert!(s != 0 && s < 500 || s == 503, "{d} through node {i}: {s} {b}");
                    if j % 4 == 0 {
                        let (s, b) = node.call(
                            "POST",
                            &format!("/Dimensions('{d}')/Hierarchies('{d}')/ElementAttributes"),
                            Some(json!({ "Name": "Colour", "Type": "String" })),
                        );
                        assert!(s != 0 && s < 500 || s == 503, "an attribute of {d} through node {i}: {s} {b}");
                    }
                }
            });
        }
    });
    converged(&n);
    let m = n[0].db().model();
    for j in 0..3 {
        let d = format!("Storm{j}");
        if let Ok(dd) = m.dimension(&d) {
            if dd.attributes().len() > 0 {
                assert!(
                    m.cube(&format!("}}ElementAttributes_{d}")).is_ok(),
                    "{d} has attributes and no attribute cube"
                );
            }
        } else {
            assert!(
                m.cube(&format!("}}ElementAttributes_{d}")).is_err(),
                "the attribute cube of the deleted {d} is left"
            );
        }
    }
    drop(m);
    drop(n);
    t.end();
}

// ===========================================================================
// Cubes
// ===========================================================================

/// Hazard: cubes made, written and deleted through every node at once
/// while the cubes of every shard are written and read: every node ends
/// with the same cubes on the same shards, the same cells in each.
#[test]
fn cubes_made_and_deleted_through_every_node_while_others_are_written() {
    let t = three(3);
    let n = t.refs();
    let (_, tr) = traffic(&n, &["K0", "K1", "K2"], Lenient::No, 200, || {
        std::thread::scope(|sc| {
            for (i, node) in n.iter().enumerate() {
                sc.spawn(move || {
                    for j in 0..6 {
                        let c = format!("Tmp{i}x{j}");
                        node.ok_soon("POST", "/Cubes", cube(&c));
                        node.put(&c, "R1", "Sales", (j + 1) as f64);
                        if j % 2 == 0 {
                            node.delete(&format!("/Cubes('{c}')"));
                        }
                    }
                });
            }
        });
    });
    converged(&n);
    tr.check(&n);
    for i in 0..3 {
        for j in 0..6 {
            let c = format!("Tmp{i}x{j}");
            for x in &n {
                match j % 2 {
                    0 => assert!(x.db().model().cube(&c).is_err(), "{c} on {}", x.http),
                    _ => assert_eq!(x.own_f(&c, "R1", "Sales"), (j + 1) as f64, "{c} on {}", x.http),
                }
            }
        }
    }
    drop(n);
    t.end();
}

/// Hazard: a cube deleted and made again through one node while every
/// node reads it: once a reader has seen the cube made again (empty, or
/// with the new incarnation's value), that node never answers the old
/// incarnation's cells again (old cells kept on a copy or in a cache).
#[test]
fn a_cube_made_again_never_shows_its_old_cells_once_seen_new() {
    let t = three(2);
    let n = t.refs();
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    let gen = AtomicUsize::new(0);
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate() {
            let (stop, bad, gen) = (&stop, &bad, &gen);
            sc.spawn(move || {
                let mut seen = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    let (s, v) = node.mdx_any(&cell_q("K0", "R2", "Sales"));
                    if s == 201 {
                        // Incarnation g holds 1000 + g; an empty cell is
                        // the start of the latest one.
                        let x = num(&v[0]);
                        let g = if x == 0.0 { gen.load(Ordering::SeqCst) } else { (x - 1000.0) as usize };
                        if x != 0.0 && g < seen {
                            bad.lock().unwrap().push(format!("node {i} read incarnation {g} after {seen}"));
                        }
                        if x != 0.0 {
                            seen = seen.max(g);
                        }
                    } else if !(s == 404 || s == 400 || s == 503) {
                        bad.lock().unwrap().push(format!("node {i}: {s} {v:?}"));
                    }
                }
            });
        }
        for g in 1..=8 {
            n[g % 3].delete("/Cubes('K0')");
            n[g % 3].ok_soon("POST", "/Cubes", cube("K0"));
            gen.store(g, Ordering::SeqCst);
            n[(g + 2) % 3].put("K0", "R2", "Sales", 1000.0 + g as f64);
            std::thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "{:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    fresh(&n, 0, &cell_q("K0", "R2", "Sales"), &[json!(1008)]);
    drop(n);
    t.end();
}

/// Waits until no cube of the model is being moved on any node.
#[track_caller]
fn moves_done(nodes: &[&Node]) {
    wait_until("the moves to be done", || {
        nodes.iter().all(|x| !x.db().model().cubes().any(|c| c.name().starts_with(saltydb_core::MOVING_PREFIX)))
    });
}

/// A move of a cube to the next shard through a node (refusals while
/// another move is under way are fine): its status.
fn move_next(x: &Node, cube: &str) -> u16 {
    let Ok(from) = x.db().model().cube(cube).map(|c| c.shard()) else { return 404 };
    x.call("POST", &format!("/Cubes('{cube}')/saltydb.MoveToShard"), Some(json!({ "Shard": (from + 1) % 3 }))).0
}

/// Hazard: a cube moved between shards through one node while its
/// dimension gains elements through another and a third writes them and
/// the old ones: every write taken is on the cube's new shard on every
/// node (a write validated against the old model, or copied before the
/// element existed, lost with the move).
#[test]
fn a_cube_moved_while_elements_are_added_and_written() {
    let t = three(1);
    let n = t.refs();
    let written = Mutex::new(Vec::new());
    let (_, tr) = traffic(&n, &["K0"], Lenient::No, 200, || {
        std::thread::scope(|sc| {
            let (written, n) = (&written, &n);
            sc.spawn(move || {
                for _ in 0..3 {
                    let s = move_next(n[0], "K0");
                    assert!(s == 204 || s == 409 || s == 503, "a move: {s}");
                    moves_done(n);
                }
            });
            sc.spawn(move || {
                for i in 0..10 {
                    let e = format!("Mv{i}");
                    n[1].ok_soon("POST", ELEMENTS, json!({ "Name": e, "Type": "Numeric" }));
                    n[2].put("K0", &e, "Units", i as f64 + 1.0);
                    written.lock().unwrap().push(e);
                }
            });
        });
    });
    moves_done(&n);
    converged(&n);
    tr.check(&n);
    for (i, e) in written.into_inner().unwrap().iter().enumerate() {
        for x in &n {
            assert_eq!(x.own_f("K0", e, "Units"), i as f64 + 1.0, "{e} on {}", x.http);
        }
    }
    drop(n);
    t.end();
}

/// Hazard: a cube moved between shards while its rules are changed through
/// other nodes: the rules every node ends with are the last ones set, the
/// rule cells follow them on every node (a move that copied the cube with
/// the rules it had when it began).
#[test]
fn a_cube_moved_while_its_rules_change() {
    let t = three(2);
    let n = t.refs();
    for r in 0..6 {
        n[0].put("K1", &format!("R{r}"), "Sales", 1);
    }
    std::thread::scope(|sc| {
        sc.spawn(|| {
            for _ in 0..3 {
                let s = move_next(n[0], "K1");
                assert!(s == 204 || s == 409 || s == 503, "a move: {s}");
                moves_done(&n);
            }
        });
        for m in 2..10 {
            n[1 + m % 2].ok_soon(
                "PATCH",
                "/Cubes('K1')",
                json!({ "Rules": format!("['Units'] = N: ['Sales'] * {m};") }),
            );
            std::thread::sleep(Duration::from_millis(30));
        }
    });
    moves_done(&n);
    let print = converged(&n);
    assert!(print.contains("['Sales'] * 9;"), "the last rules: {print}");
    fresh(&n, 0, &cell_q("K1", "Total", "Units"), &[json!(54)]);
    drop(n);
    t.end();
}

/// Hazard: a cube moved and deleted through two nodes at once, then made
/// again: no node keeps the cells of the deleted cube (on the shard it left
/// or the one it went to), no move is left half done, and the cube made
/// again is empty.
#[test]
fn a_cube_moved_and_deleted_at_once() {
    let t = three(3);
    let n = t.refs();
    for round in 0..4 {
        for r in 0..6 {
            n[0].put("K2", &format!("R{r}"), "Sales", 5);
        }
        let (moved, gone) = std::thread::scope(|sc| {
            let a = sc.spawn(|| move_next(n[1], "K2"));
            let b = sc.spawn(|| n[2].call("DELETE", "/Cubes('K2')", None).0);
            (a.join().unwrap(), b.join().unwrap())
        });
        assert!(moved != 0 && moved != 500 && gone != 0 && gone != 500, "round {round}: {moved} {gone}");
        moves_done(&n);
        if n[0].db().model().cube("K2").is_ok() {
            n[0].delete("/Cubes('K2')");
        }
        n[0].ok_soon("POST", "/Cubes", cube("K2"));
        converged(&n);
        for x in &n {
            assert!(
                own_cells(x, "K2").unwrap().is_empty(),
                "round {round}: K2 made again holds old cells on {}",
                x.http
            );
        }
    }
    drop(n);
    t.end();
}

/// Hazard: two cubes moved between shards at once, one's rule reading the
/// other (`DB`), while every node reads the rule's cells and the source is
/// written: answers never come from a copy left behind, and every node
/// ends with the rule cells of the last values.
#[test]
fn two_cubes_moved_at_once_while_a_rule_reads_one_from_the_other() {
    let t = three(2);
    let n = t.refs();
    n[0].ok("PATCH", "/Cubes('K1')", json!({ "Rules": "['Units'] = N: DB('K0', !Region, 'Sales') * 2;" }));
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate() {
            let (stop, bad) = (&stop, &bad);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let (s, v) = node.mdx_any(&grid_q("K1"));
                    if !(s == 201 || s == 503) {
                        bad.lock().unwrap().push(format!("node {i}: {s} {v:?}"));
                    }
                }
            });
        }
        std::thread::scope(|inner| {
            for (mover, k) in [(1usize, "K0"), (2, "K1")] {
                let node = n[mover];
                let nn = &n;
                inner.spawn(move || {
                    for _ in 0..3 {
                        let s = move_next(node, k);
                        assert!(s == 204 || s == 409 || s == 503, "a move of {k}: {s}");
                        moves_done(nn);
                    }
                });
            }
            for v in 1..=10 {
                n[0].put("K0", &format!("R{}", v % 6), "Sales", v as f64);
            }
        });
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "{:?}", &bad[..bad.len().min(4)]);
    moves_done(&n);
    converged(&n);
    let total: f64 = (0..6).map(|r| n[0].own_f("K0", &format!("R{r}"), "Sales")).sum();
    fresh(&n, 1, &cell_q("K1", "Total", "Units"), &[json!(2.0 * total)]);
    drop(n);
    t.end();
}

/// Hazard: processes on every node each make a cube and write it in the
/// same run (a catalog change and shard writes in one transaction), all at
/// once: every cube a run said it made is there with its cells on every
/// node, and no cube is there without them.
#[test]
fn cubes_made_and_written_by_runs_on_every_node_at_once() {
    let t = three(1);
    let n = t.refs();
    n[0].ok(
        "POST",
        "/Processes",
        json!({ "Name": "Make", "Parameters": [{ "Name": "pCube", "Value": "" }, { "Name": "pV", "Value": 0 }],
            "PrologProcedure": "CubeCreate(pCube, 'Region', 'Measure');\r\n",
            "EpilogProcedure": "CellPutN(pV, pCube, 'R3', 'Sales');\r\nCellPutN(pV, 'K0', 'R3', 'Units');\r\n" }),
    );
    caught_up(&n);
    let runs = runs_everywhere(
        &n,
        "Make",
        6,
        |i, j| json!([{ "Name": "pCube", "Value": format!("Made{i}x{j}") }, { "Name": "pV", "Value": i * 10 + j + 1 }]),
    );
    wait_until("no prepared transaction", || n.iter().all(|x| x.db().prepared_transactions() == 0));
    converged(&n);
    for (i, j, done) in runs {
        let c = format!("Made{i}x{j}");
        for x in &n {
            let there = x.db().model().cube(&c).is_ok();
            assert!(!done || there, "{c}: the run completed and the cube is not on {}", x.http);
            if there {
                assert_eq!(x.own_f(&c, "R3", "Sales"), (i * 10 + j + 1) as f64, "{c} without its cell on {}", x.http);
            }
        }
    }
    drop(n);
    t.end();
}

// ===========================================================================
// Rules
// ===========================================================================

/// Hazard: rules of one cube set through every node at once while every
/// node reads its rule cells: each cellset is of one rules text (all its
/// cells one multiple of their source), and every node ends with the rules
/// the catalog took last and their values.
#[test]
fn rules_set_through_every_node_at_once_never_mix_in_one_cellset() {
    let t = three(2);
    let n = t.refs();
    for r in 0..6 {
        n[0].put("K1", &format!("R{r}"), "Sales", 1);
    }
    let q = cells_q("K1", &["R0", "R1", "R2", "R3", "R4", "R5", "Total"], "Units");
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for node in &n {
            let (stop, bad, q) = (&stop, &bad, &q);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if let Some(v) = node.try_mdx(q) {
                        let m = num(&v[0]);
                        if !v[..6].iter().all(|x| num(x) == m) || num(&v[6]) != 6.0 * m {
                            bad.lock().unwrap().push(v);
                        }
                    }
                }
            });
        }
        std::thread::scope(|inner| {
            for (i, node) in n.iter().enumerate() {
                inner.spawn(move || {
                    for j in 0..6 {
                        node.ok_soon(
                            "PATCH",
                            "/Cubes('K1')",
                            json!({ "Rules": format!("['Units'] = N: ['Sales'] * {};", 10 * (i + 1) + j) }),
                        );
                    }
                });
            }
        });
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "cellsets of mixed rules: {:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    let text = n[0].db().model().cube_rules(n[0].db().model().cube("K1").unwrap()).unwrap().text.clone();
    let m: f64 = text.trim_end_matches(';').rsplit(' ').next().unwrap().parse().unwrap();
    fresh(&n, 0, &cell_q("K1", "Total", "Units"), &[json!(6.0 * m)]);
    drop(n);
    t.end();
}

/// Hazard: a rule reading a cube of another shard (`DB`) while that cube is
/// deleted and made again through other nodes: reads never fail with a 500,
/// and once the source is made again and written, every node's rule cells
/// follow the new source (not the old one's cells fetched before).
#[test]
fn a_rule_reading_another_shard_while_its_source_is_deleted_and_made_again() {
    let t = three(2);
    let n = t.refs();
    n[0].ok("PATCH", "/Cubes('K1')", json!({ "Rules": "['Units'] = N: DB('K0', !Region, 'Sales') * 2;" }));
    for r in 0..6 {
        n[0].put("K0", &format!("R{r}"), "Sales", 50);
    }
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate() {
            let (stop, bad) = (&stop, &bad);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let (s, v) = node.mdx_any(&cell_q("K1", "Total", "Units"));
                    if !(s == 201 || s == 503 || (400..500).contains(&s)) {
                        bad.lock().unwrap().push(format!("node {i}: {s} {v:?}"));
                    }
                }
            });
        }
        for round in 0..5 {
            n[round % 3].delete("/Cubes('K0')");
            n[round % 3].ok_soon("POST", "/Cubes", cube("K0"));
            n[(round + 2) % 3].put("K0", "R0", "Sales", round as f64 + 1.0);
        }
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "{:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    fresh(&n, 0, &cell_q("K1", "Total", "Units"), &[json!(10)]);
    drop(n);
    t.end();
}

/// Hazard: a rule over element functions (ELISANC: whether the cell's
/// element is under East) while leaves move between East and West through
/// other nodes: each cellset of a leaf's rule cell and East's membership
/// test agrees; at the end every node answers by the last edges (a rule
/// value kept on a node while the dimension changed, the data not).
#[test]
fn a_rule_over_element_functions_while_its_element_moves_between_totals() {
    let t = three(2);
    let n = t.refs();
    for e in ["East", "West"] {
        n[0].ok("POST", ELEMENTS, json!({ "Name": e, "Type": "Consolidated" }));
    }
    n[0].ok("POST", EDGES, json!({ "ParentName": "East", "ComponentName": "R1" }));
    n[0].ok(
        "PATCH",
        "/Cubes('K1')",
        json!({ "Rules": "['Units'] = N: IF(ELISANC('Region', 'East', !Region) = 1, ['Sales'] * 10, IF(ELISANC('Region', 'West', !Region) = 1, ['Sales'] * 100, ['Sales']));" }),
    );
    n[0].put("K1", "R1", "Sales", 1);
    let q = "SELECT {[Region].[Region].[R1], [Region].[Region].[East], [Region].[Region].[West]} ON 0, {[Measure].[Measure].[Units], [Measure].[Measure].[Sales]} ON 1 FROM [K1]";
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for node in &n {
            let (stop, bad) = (&stop, &bad);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if let Some(v) = node.try_mdx(q) {
                        // Units of R1, East, West; then Sales of the same.
                        let (u, east, west) = (num(&v[0]), num(&v[4]), num(&v[5]));
                        let fine = match (east, west) {
                            (1.0, 0.0) => u == 10.0,
                            (0.0, 1.0) => u == 100.0,
                            (0.0, 0.0) => u == 1.0,
                            _ => false,
                        };
                        if !fine {
                            bad.lock().unwrap().push(v);
                        }
                    }
                }
            });
        }
        let mut at = "East";
        for round in 0..6 {
            let to = if at == "East" { "West" } else { "East" };
            n[round % 3].delete(&format!("{EDGES}(ParentName='{at}',ComponentName='R1')"));
            n[(round + 1) % 3].ok_soon("POST", EDGES, json!({ "ParentName": to, "ComponentName": "R1" }));
            at = to;
        }
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "rule cells of another membership: {:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    fresh(&n, 0, &cell_q("K1", "R1", "Units"), &[json!(10)]);
    drop(n);
    t.end();
}

/// Hazard: a rule that is an element's position (DIMIX) while elements
/// before it are deleted and added through other nodes: the data never
/// changes, only the dimension; every node must answer each new position
/// (a rule value kept by data versions alone would not).
#[test]
fn a_rule_of_element_positions_while_elements_before_them_are_deleted() {
    let t = three(2);
    let n = t.refs();
    n[0].ok("PATCH", "/Cubes('K1')", json!({ "Rules": "['Units'] = N: DIMIX('Region', !Region);" }));
    caught_up(&n);
    let q = cell_q("K1", "R5", "Units");
    let mut want = agreed(&n, &q);
    assert_eq!(want, vec![json!(6)]);
    for round in 0..5 {
        let through = round % 3;
        // Every node has read the position (and kept whatever it keeps).
        agreed(&n, &q);
        if round % 2 == 0 {
            n[through].delete(&format!("{ELEMENTS}('R{}')", round / 2));
            want = vec![json!(num(&want[0]) - 1.0)];
        } else {
            n[through].ok_soon("POST", ELEMENTS, json!({ "Name": format!("Back{round}"), "Type": "Numeric" }));
        }
        fresh(&n, through, &q, &want);
    }
    converged(&n);
    drop(n);
    t.end();
}

/// Hazard: a consolidation rule counting children (ELCOMPN) while children
/// are put under the total through every node at once: every node ends
/// with the count of all children taken.
#[test]
fn a_rule_counting_children_while_they_are_added_through_every_node() {
    let t = three(2);
    let n = t.refs();
    n[0].ok("PATCH", "/Cubes('K1')", json!({ "Rules": "['Units'] = C: ELCOMPN('Region', !Region);" }));
    caught_up(&n);
    let q = cell_q("K1", "Total", "Units");
    assert_eq!(agreed(&n, &q), vec![json!(6)]);
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            let q = &q;
            sc.spawn(move || {
                for j in 0..5 {
                    let e = format!("Ch{i}x{j}");
                    node.ok_soon("POST", ELEMENTS, json!({ "Name": e, "Type": "Numeric" }));
                    node.ok_soon("POST", EDGES, json!({ "ParentName": "Total", "ComponentName": e }));
                    let got = node.mdx(q);
                    assert!(num(&got[0]) >= (7 + j) as f64, "the count through node {i} after its child {e}: {got:?}");
                }
            });
        }
    });
    converged(&n);
    fresh(&n, 0, &q, &[json!(21)]);
    drop(n);
    t.end();
}

/// Hazard: a text rule naming the parent of an element (ELPAR) while the
/// element moves between two totals through other nodes and its text
/// neighbours are written: every node ends with the text of the last
/// parent.
#[test]
fn a_text_rule_of_the_parent_while_the_element_moves() {
    let t = three(2);
    let n = t.refs();
    for e in ["East", "West"] {
        n[0].ok("POST", ELEMENTS, json!({ "Name": e, "Type": "Consolidated" }));
    }
    n[0].ok("POST", EDGES, json!({ "ParentName": "East", "ComponentName": "R4" }));
    n[0].delete(&format!("{EDGES}(ParentName='Total',ComponentName='R4')"));
    n[0].ok("PATCH", "/Cubes('K1')", json!({ "Rules": "['R4', 'Note'] = S: 'under ' | ELPAR('Region', !Region, 1);" }));
    let q = cell_q("K1", "R4", "Note");
    let mut at = "East";
    for round in 0..6 {
        let to = if at == "East" { "West" } else { "East" };
        agreed(&n, &q);
        n[round % 3].delete(&format!("{EDGES}(ParentName='{at}',ComponentName='R4')"));
        n[round % 3].ok_soon("POST", EDGES, json!({ "ParentName": to, "ComponentName": "R4" }));
        n[(round + 1) % 3].put("K1", "R3", "Note", format!("n{round}"));
        fresh(&n, round % 3, &q, &[json!(format!("under {to}"))]);
        at = to;
    }
    converged(&n);
    drop(n);
    t.end();
}

/// Hazard: the rules of a cube removed and set again through one node while
/// other nodes write the cell they calculate: a write is taken (no rule) or
/// refused (a rule cell) by every copy alike; every node ends with the same
/// cells and, with no rules, with the last write taken.
#[test]
fn rules_removed_and_set_while_their_cells_are_written() {
    let t = three(2);
    let n = t.refs();
    n[0].put("K1", "R2", "Sales", 3);
    let last = Mutex::new(None::<f64>);
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        let (last, stop) = (&last, &stop);
        let node = n[1];
        sc.spawn(move || {
            let mut j = 0;
            while !stop.load(Ordering::Relaxed) {
                j += 1;
                let (s, b) = node.write("K1", "R2", "Units", j as f64);
                assert!(s != 0 && s != 500, "{s} {b}");
                if s == 204 {
                    *last.lock().unwrap() = Some(j as f64);
                }
            }
        });
        for round in 0..6 {
            let rules = if round % 2 == 0 { "['Units'] = N: ['Sales'] * 7;" } else { "" };
            n[2 * (round % 2)].ok_soon("PATCH", "/Cubes('K1')", json!({ "Rules": rules }));
            std::thread::sleep(Duration::from_millis(70));
        }
        stop.store(true, Ordering::Relaxed);
    });
    converged(&n);
    let last = last.into_inner().unwrap();
    assert!(last.is_some(), "no write was taken while there were no rules");
    fresh(&n, 0, &cell_q("K1", "R2", "Units"), &[json!(last.unwrap())]);
    drop(n);
    t.end();
}

/// Hazard: a rule reading a fixed element of another shard's cube (`DB`
/// with a name) while that element is deleted and made again through other
/// nodes: no 500, and once it is written again every node's rule cells
/// follow it (a fetched source cell kept by the id of an element that is
/// gone).
#[test]
fn a_rule_naming_an_element_that_is_deleted_and_made_again() {
    let t = three(2);
    let n = t.refs();
    n[0].ok("PATCH", "/Cubes('K1')", json!({ "Rules": "['Units'] = N: DB('K0', 'R5', 'Sales');" }));
    n[0].put("K0", "R5", "Sales", 9);
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate() {
            let (stop, bad) = (&stop, &bad);
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let (s, v) = node.mdx_any(&cell_q("K1", "R0", "Units"));
                    if !(s == 201 || s == 503) {
                        bad.lock().unwrap().push(format!("node {i}: {s} {v:?}"));
                    }
                }
            });
        }
        for round in 0..5 {
            n[round % 3].delete(&format!("{ELEMENTS}('R5')"));
            n[round % 3].ok_soon("POST", ELEMENTS, json!({ "Name": "R5", "Type": "Numeric" }));
            n[(round + 2) % 3].put("K0", "R5", "Sales", 20.0 + round as f64);
        }
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "{:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    fresh(&n, 0, &cell_q("K1", "R0", "Units"), &[json!(24)]);
    drop(n);
    t.end();
}

// ===========================================================================
// Subsets, views, processes
// ===========================================================================

/// Hazard: elements added to one static subset through every node at once
/// (each change adds to the list the catalog holds: one made from a node's
/// own stale list would drop the others' additions): every element added
/// is in the subset on every node.
#[test]
fn elements_added_to_a_static_subset_through_every_node_at_once_are_all_kept() {
    let t = three(1);
    let n = t.refs();
    for i in 0..18 {
        n[0].ok("POST", ELEMENTS, json!({ "Name": format!("S{i}"), "Type": "Numeric" }));
    }
    n[0].ok(
        "POST",
        SUBSETS,
        json!({ "Name": "Pick", "Elements@odata.bind": ["Dimensions('Region')/Hierarchies('Region')/Elements('R0')"] }),
    );
    caught_up(&n);
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                for j in 0..6 {
                    let e = format!("S{}", i * 6 + j);
                    node.ok_soon(
                        "PATCH",
                        &format!("{SUBSETS}('Pick')"),
                        json!({ "Elements@odata.bind": [format!("Dimensions('Region')/Hierarchies('Region')/Elements('{e}')")] }),
                    );
                }
            });
        }
    });
    converged(&n);
    let mut got = names(n[0], &format!("{SUBSETS}('Pick')/Elements?$select=Name")).unwrap();
    got.sort();
    let mut want: Vec<String> = (0..18).map(|i| format!("S{i}")).chain(["R0".to_string()]).collect();
    want.sort();
    assert_eq!(got, want, "the subset's elements");
    drop(n);
    t.end();
}

/// Hazard: a PATCH of a static subset that adds nothing (only its name, or
/// no bound element) sent through other nodes while elements are added
/// through one (a change that made the subset again from a node's own stale
/// list dropped the additions): every element added is in the subset.
#[test]
fn a_static_subset_patched_with_nothing_to_add_keeps_elements_added_at_once_through_another_node() {
    let t = three(1);
    let n = t.refs();
    for i in 0..12 {
        n[0].ok("POST", ELEMENTS, json!({ "Name": format!("S{i}"), "Type": "Numeric" }));
    }
    n[0].ok(
        "POST",
        SUBSETS,
        json!({ "Name": "Pick", "Elements@odata.bind": ["Dimensions('Region')/Hierarchies('Region')/Elements('R0')"] }),
    );
    caught_up(&n);
    std::thread::scope(|sc| {
        let adder = n[0];
        sc.spawn(move || {
            for i in 0..12 {
                adder.ok_soon(
                    "PATCH",
                    &format!("{SUBSETS}('Pick')"),
                    json!({ "Elements@odata.bind": [format!("Dimensions('Region')/Hierarchies('Region')/Elements('S{i}')")] }),
                );
            }
        });
        for (k, node) in n[1..].iter().enumerate() {
            sc.spawn(move || {
                for j in 0..12 {
                    let body =
                        if (j + k) % 2 == 0 { json!({ "Name": "Pick" }) } else { json!({ "Elements@odata.bind": [] }) };
                    node.ok_soon("PATCH", &format!("{SUBSETS}('Pick')"), body);
                }
            });
        }
    });
    converged(&n);
    let mut got = names(n[0], &format!("{SUBSETS}('Pick')/Elements?$select=Name")).unwrap();
    got.sort();
    let mut want: Vec<String> = (0..12).map(|i| format!("S{i}")).chain(["R0".to_string()]).collect();
    want.sort();
    assert_eq!(got, want, "the subset's elements");
    drop(n);
    t.end();
}

/// Hazard: elements added to one private subset through every node at once
/// (as for a public one: each change adds to the list the catalog holds):
/// every element added is in the subset on every node.
#[test]
fn elements_added_to_a_private_subset_through_every_node_at_once_are_all_kept() {
    const PRIVATE: &str = "/Dimensions('Region')/Hierarchies('Region')/PrivateSubsets";
    let t = three(1);
    let n = t.refs();
    for i in 0..18 {
        n[0].ok("POST", ELEMENTS, json!({ "Name": format!("S{i}"), "Type": "Numeric" }));
    }
    n[0].ok(
        "POST",
        PRIVATE,
        json!({ "Name": "Mine", "Elements@odata.bind": ["Dimensions('Region')/Hierarchies('Region')/Elements('R0')"] }),
    );
    caught_up(&n);
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                for j in 0..6 {
                    let e = format!("S{}", i * 6 + j);
                    node.ok_soon(
                        "PATCH",
                        &format!("{PRIVATE}('Mine')"),
                        json!({ "Elements@odata.bind": [format!("Dimensions('Region')/Hierarchies('Region')/Elements('{e}')")] }),
                    );
                }
            });
        }
    });
    caught_up(&n);
    let mut want: Vec<String> = (0..18).map(|i| format!("S{i}")).chain(["R0".to_string()]).collect();
    want.sort();
    for x in &n {
        let mut got = names(x, &format!("{PRIVATE}('Mine')/Elements?$select=Name")).unwrap();
        got.sort();
        assert_eq!(got, want, "the private subset's elements on {}", x.http);
    }
    drop(n);
    t.end();
}

/// Elements taken out of one static subset and added to it through every
/// node at once (each change takes out of, or adds to, the list the catalog
/// holds: one made from a node's own stale list dropped the others'
/// additions and put back their removals): the subset ends with exactly the
/// elements added, on every node. `base` is the subsets' path.
fn removals_and_additions_through_every_node_at_once(base: &str, name: &str) {
    let t = three(1);
    let n = t.refs();
    for i in 0..18 {
        n[0].ok("POST", ELEMENTS, json!({ "Name": format!("S{i}"), "Type": "Numeric" }));
    }
    let bind = |i: usize| format!("Dimensions('Region')/Hierarchies('Region')/Elements('S{i}')");
    n[0].ok("POST", base, json!({ "Name": name, "Elements@odata.bind": (0..9).map(bind).collect::<Vec<_>>() }));
    caught_up(&n);
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                for j in 0..3 {
                    let (out, added) = (i * 3 + j, 9 + i * 3 + j);
                    node.delete(&format!("{base}('{name}')/Elements('S{out}')"));
                    node.ok_soon(
                        "PATCH",
                        &format!("{base}('{name}')"),
                        json!({ "Elements@odata.bind": [bind(added)] }),
                    );
                }
            });
        }
    });
    caught_up(&n);
    let mut want: Vec<String> = (9..18).map(|i| format!("S{i}")).collect();
    want.sort();
    for x in &n {
        let mut got = names(x, &format!("{base}('{name}')/Elements?$select=Name")).unwrap();
        got.sort();
        assert_eq!(got, want, "the subset's elements on {}", x.http);
    }
    drop(n);
    t.end();
}

/// Hazard: elements taken out of a static subset and added to it through
/// every node at once: every removal and every addition is kept.
#[test]
fn elements_taken_out_of_and_added_to_a_static_subset_through_every_node_at_once_are_all_kept() {
    removals_and_additions_through_every_node_at_once(SUBSETS, "Pick");
}

/// Hazard: as above, for a private subset (one user, through every node).
#[test]
fn elements_taken_out_of_and_added_to_a_private_subset_through_every_node_at_once_are_all_kept() {
    removals_and_additions_through_every_node_at_once(
        "/Dimensions('Region')/Hierarchies('Region')/PrivateSubsets",
        "Mine",
    );
}

/// Hazard: different parts of one native view changed through every node at
/// once (each change puts its parts into the view the catalog holds: the
/// whole view made from a node's own stale copy put back the others' older
/// parts): every node ends with the last value of every part.
#[test]
fn parts_of_a_view_changed_through_every_node_at_once_are_all_kept() {
    let t = three(1);
    let n = t.refs();
    let axis = |d: &str| json!({ "Subset": { "Hierarchy@odata.bind": format!("Dimensions('{d}')/Hierarchies('{d}')"), "Expression": format!("{{[{d}].[{d}].Members}}") } });
    n[0].ok(
        "POST",
        "/Cubes('K0')/Views",
        json!({ "Name": "Pane", "Columns": [axis("Measure")], "Rows": [axis("Region")] }),
    );
    caught_up(&n);
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                for j in 0..6 {
                    let body = match i {
                        0 => json!({ "SuppressEmptyRows": j % 2 == 1 }),
                        1 => json!({ "SuppressEmptyColumns": j % 2 == 1 }),
                        _ => json!({ "FormatString": format!("0.{}", "0".repeat(j)) }),
                    };
                    node.ok_soon("PATCH", "/Cubes('K0')/Views('Pane')", body);
                }
            });
        }
    });
    caught_up(&n);
    for x in &n {
        let (s, v) = x.call("GET", "/Cubes('K0')/Views('Pane')", None);
        assert_eq!(s, 200, "{v}");
        assert_eq!(
            (&v["SuppressEmptyRows"], &v["SuppressEmptyColumns"], &v["FormatString"]),
            (&json!(true), &json!(true), &json!("0.00000")),
            "the view on {}: {v}",
            x.http
        );
    }
    drop(n);
    t.end();
}

/// Hazard: as above, for a private view (one user, through every node: the
/// private view was made again whole from the node's own copy).
#[test]
fn parts_of_a_private_view_changed_through_every_node_at_once_are_all_kept() {
    const PRIVATE: &str = "/Cubes('K0')/PrivateViews";
    let t = three(1);
    let n = t.refs();
    let axis = |d: &str| json!({ "Subset": { "Hierarchy@odata.bind": format!("Dimensions('{d}')/Hierarchies('{d}')"), "Expression": format!("{{[{d}].[{d}].Members}}") } });
    n[0].ok("POST", PRIVATE, json!({ "Name": "Mine", "Columns": [axis("Measure")], "Rows": [axis("Region")] }));
    caught_up(&n);
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                for j in 0..6 {
                    let body = match i {
                        0 => json!({ "SuppressEmptyRows": j % 2 == 1 }),
                        1 => json!({ "SuppressEmptyColumns": j % 2 == 1 }),
                        _ => json!({ "FormatString": format!("0.{}", "0".repeat(j)) }),
                    };
                    node.ok_soon("PATCH", &format!("{PRIVATE}('Mine')"), body);
                }
            });
        }
    });
    caught_up(&n);
    for x in &n {
        let (s, v) = x.call("GET", &format!("{PRIVATE}('Mine')"), None);
        assert_eq!(s, 200, "{v}");
        assert_eq!(
            (&v["SuppressEmptyRows"], &v["SuppressEmptyColumns"], &v["FormatString"]),
            (&json!(true), &json!(true), &json!("0.00000")),
            "the private view on {}: {v}",
            x.http
        );
    }
    drop(n);
    t.end();
}

/// Hazard: processes on every node at once take elements out of one static
/// subset and put others in (`SubsetElementDelete`, `SubsetElementInsert`)
/// and set different parts of one native view (row and column suppression,
/// a data source setting): each run's change goes to the object as the
/// catalog holds it when the run commits (a run that made the subset or
/// the view again whole from its node's copy dropped what other runs
/// changed meanwhile). Every run completes and every change is kept, on
/// every node.
#[test]
fn subset_and_view_changes_of_runs_on_every_node_at_once_are_all_kept() {
    let t = three(1);
    let n = t.refs();
    for i in 0..18 {
        n[0].ok("POST", ELEMENTS, json!({ "Name": format!("S{i}"), "Type": "Numeric" }));
    }
    let bind = |i: usize| format!("Dimensions('Region')/Hierarchies('Region')/Elements('S{i}')");
    n[0].ok("POST", SUBSETS, json!({ "Name": "Pick", "Elements@odata.bind": (0..9).map(bind).collect::<Vec<_>>() }));
    let axis = |d: &str| json!({ "Subset": { "Hierarchy@odata.bind": format!("Dimensions('{d}')/Hierarchies('{d}')"), "Expression": format!("{{[{d}].[{d}].Members}}") } });
    n[0].ok(
        "POST",
        "/Cubes('K0')/Views",
        json!({ "Name": "Pane", "Columns": [axis("Measure")], "Rows": [axis("Region")] }),
    );
    n[0].ok(
        "POST",
        "/Processes",
        json!({ "Name": "Out", "Parameters": [{ "Name": "pE", "Value": "" }],
            "PrologProcedure": "SubsetElementDelete('Region', 'Pick', SubsetElementGetIndex('Region', 'Pick', pE, 1));\r\n" }),
    );
    n[0].ok(
        "POST",
        "/Processes",
        json!({ "Name": "In", "Parameters": [{ "Name": "pE", "Value": "" }],
            "PrologProcedure": "SubsetElementInsert('Region', 'Pick', pE, 0);\r\n" }),
    );
    n[0].ok(
        "POST",
        "/Processes",
        json!({ "Name": "Part", "Parameters": [{ "Name": "pK", "Value": 0 }, { "Name": "pV", "Value": 0 }],
            "PrologProcedure": "IF(pK = 0);\r\n ViewRowSuppressZeroesSet('K0', 'Pane', pV);\r\nENDIF;\r\n\
                IF(pK = 1);\r\n ViewColumnSuppressZeroesSet('K0', 'Pane', pV);\r\nENDIF;\r\n\
                IF(pK = 2);\r\n ViewExtractSkipCalcsSet('K0', 'Pane', pV);\r\nENDIF;\r\n" }),
    );
    caught_up(&n);
    // (A run is asked again only while the node has no leader to send it to.)
    let done = |node: &Node, process: &str, params: Value| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (s, done, b) = node.run(process, params.clone());
            if s != 503 || Instant::now() > deadline {
                assert!(done, "a run of {process} through {}: {s} {b}", node.http);
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                for j in 0..16 {
                    if j < 3 {
                        let (out, added) = (i * 3 + j, 9 + i * 3 + j);
                        done(node, "Out", json!([{ "Name": "pE", "Value": format!("S{out}") }]));
                        done(node, "In", json!([{ "Name": "pE", "Value": format!("S{added}") }]));
                    }
                    // (Rows and columns end suppressed, the setting off.)
                    let v = if i == 2 { (j + 1) % 2 } else { j % 2 };
                    done(node, "Part", json!([{ "Name": "pK", "Value": i }, { "Name": "pV", "Value": v }]));
                }
            });
        }
    });
    caught_up(&n);
    let mut want: Vec<String> = (9..18).map(|i| format!("S{i}")).collect();
    want.sort();
    for x in &n {
        let mut got = names(x, &format!("{SUBSETS}('Pick')/Elements?$select=Name")).unwrap();
        got.sort();
        assert_eq!(got, want, "the subset's elements on {}", x.http);
        let (s, v) = x.call("GET", "/Cubes('K0')/Views('Pane')", None);
        assert_eq!(s, 200, "{v}");
        assert_eq!(
            (&v["SuppressEmptyRows"], &v["SuppressEmptyColumns"]),
            (&json!(true), &json!(true)),
            "the view on {}: {v}",
            x.http
        );
        let m = x.db().model();
        let pane = m.view(m.cube("K0").unwrap(), "Pane").unwrap();
        let saltydb_core::view::ViewKind::Native(nv) = &pane.kind else { panic!("a native view") };
        assert!(!nv.extract.skip_calcs, "the view's data source setting on {}", x.http);
    }
    drop(n);
    t.end();
}

/// Hazard: a subset deleted and made again (another expression) through
/// one node while every node uses it in queries: once a node has answered
/// the new definition it never answers an older one again.
#[test]
fn a_subset_made_again_is_never_answered_as_before_once_seen_new() {
    let t = three(1);
    let n = t.refs();
    let def = |g: usize| format!("{{[Region].[Region].[R{}]}}", g % 6);
    n[0].ok("POST", SUBSETS, json!({ "Name": "Gen", "Expression": def(0) }));
    caught_up(&n);
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate() {
            let (stop, bad) = (&stop, &bad);
            sc.spawn(move || {
                let mut seen = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    if let Some(v) =
                        node.try_set(concat!("{", name_prefix!(), "SUBSETTOSET([Region].[Region], 'Gen')}"))
                    {
                        let g: usize = v.first().map_or(seen, |e| e[1..].parse().unwrap());
                        if g < seen {
                            bad.lock().unwrap().push(format!("node {i} answered R{g} after R{seen}"));
                        }
                        seen = seen.max(g);
                    }
                }
            });
        }
        for g in 1..6 {
            n[g % 3].delete(&format!("{SUBSETS}('Gen')"));
            n[g % 3].ok_soon("POST", SUBSETS, json!({ "Name": "Gen", "Expression": def(g) }));
            std::thread::sleep(Duration::from_millis(40));
        }
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "{:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    fresh_by(&n, "the subset", &strs(&["R5"]), |x| {
        x.try_set(concat!("{", name_prefix!(), "SUBSETTOSET([Region].[Region], 'Gen')}"))
    });
    drop(n);
    t.end();
}

/// Hazard: a view deleted and made again (another query) through one node
/// while every node runs it: once a node has answered the new query it
/// never answers an older one again; every node ends with the last.
#[test]
fn a_view_made_again_while_run_on_every_node() {
    let t = three(1);
    let n = t.refs();
    for r in 0..6 {
        n[0].put("K0", &format!("R{r}"), "Sales", r as f64);
    }
    let view = |g: usize| json!({ "@odata.type": concat!(type_namespace!(), ".MDXView"), "Name": "Board", "MDX": cell_q("K0", &format!("R{g}"), "Sales") });
    n[0].ok("POST", "/Cubes('K0')/Views", view(0));
    caught_up(&n);
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate() {
            let (stop, bad) = (&stop, &bad);
            sc.spawn(move || {
                let mut seen = 0.0f64;
                while !stop.load(Ordering::Relaxed) {
                    let (s, v) = node.call(
                        "POST",
                        concat!(
                            "/Cubes('K0')/Views('Board')/",
                            schema_alias!(),
                            ".Execute?$expand=Cells($select=Value)"
                        ),
                        Some(json!({})),
                    );
                    match s {
                        201 => {
                            let g = num(&v["Cells"][0]["Value"]);
                            if g < seen {
                                bad.lock()
                                    .unwrap()
                                    .push(format!("node {i} ran the view of R{g} after that of R{seen}"));
                            }
                            seen = seen.max(g);
                        }
                        404 | 503 => {}
                        _ => bad.lock().unwrap().push(format!("node {i}: {s} {v}")),
                    }
                }
            });
        }
        for g in 1..6 {
            n[g % 3].delete("/Cubes('K0')/Views('Board')");
            n[g % 3].ok_soon("POST", "/Cubes('K0')/Views", view(g));
            std::thread::sleep(Duration::from_millis(40));
        }
        stop.store(true, Ordering::Relaxed);
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "{:?}", &bad[..bad.len().min(4)]);
    converged(&n);
    drop(n);
    t.end();
}

/// Hazard: two parts of one process changed through two nodes at once
/// (prolog through one, epilog through another; a change keeps the parts
/// it does not name): neither change is lost on any node.
#[test]
fn two_parts_of_a_process_changed_through_two_nodes_at_once_are_both_kept() {
    let t = three(1);
    let n = t.refs();
    n[0].ok("POST", "/Processes", json!({ "Name": "Two", "PrologProcedure": "x = 0;", "EpilogProcedure": "y = 0;" }));
    caught_up(&n);
    for round in 1..=6 {
        std::thread::scope(|sc| {
            sc.spawn(|| {
                n[1].ok_soon("PATCH", "/Processes('Two')", json!({ "PrologProcedure": format!("x = {round};") }))
            });
            sc.spawn(|| {
                n[2].ok_soon("PATCH", "/Processes('Two')", json!({ "EpilogProcedure": format!("y = {round};") }))
            });
        });
        let print = converged(&n);
        let line = print.lines().find(|l| l.starts_with("P Two ")).unwrap().to_string();
        assert!(
            line.contains(&format!("x = {round};")) && line.contains(&format!("y = {round};")),
            "round {round}: a change of the process was lost: {line}"
        );
    }
    drop(n);
    t.end();
}

/// Hazard: a chore's frequency changed through one node while a task is
/// added and it is activated or deactivated through two others, at once (a
/// change keeps the settings it does not name and the tasks it does not
/// add): no change is lost on any node.
#[test]
fn three_changes_of_a_chore_through_three_nodes_at_once_are_all_kept() {
    let t = three(1);
    let n = t.refs();
    n[0].ok("POST", "/Processes", json!({ "Name": "Job", "PrologProcedure": "x = 0;" }));
    n[0].ok(
        "POST",
        "/Chores",
        json!({ "Name": "Daily", "StartTime": "2026-01-01T08:00:00Z", "Frequency": "P1DT00H00M00S", "Active": false,
            "ExecutionMode": "SingleCommit", "Tasks": [{ "Process@odata.bind": "Processes('Job')" }] }),
    );
    caught_up(&n);
    for round in 1..=6usize {
        std::thread::scope(|sc| {
            sc.spawn(|| {
                n[0].ok_soon("PATCH", "/Chores('Daily')", json!({ "Frequency": format!("P0DT0{round}H00M00S") }))
            });
            sc.spawn(|| {
                n[1].ok_soon(
                    "PATCH",
                    "/Chores('Daily')",
                    json!({ "Tasks": [{ "Process@odata.bind": "Processes('Job')" }] }),
                )
            });
            sc.spawn(|| {
                let action = if round % 2 == 1 {
                    concat!(schema_alias!(), ".Activate")
                } else {
                    concat!(schema_alias!(), ".Deactivate")
                };
                n[2].ok_soon("POST", &format!("/Chores('Daily')/{action}"), json!({}))
            });
        });
        caught_up(&n);
        for x in &n {
            let m = x.db().model();
            let c = m.chore("Daily").unwrap();
            assert_eq!(c.frequency_secs, round as u64 * 3600, "round {round}: the frequency on {}", x.http);
            assert_eq!(c.tasks.len(), round + 1, "round {round}: the tasks on {}", x.http);
            assert_eq!(c.active, round % 2 == 1, "round {round}: whether active on {}", x.http);
        }
    }
    drop(n);
    t.end();
}

/// Hazard: a process changed through one node while it runs on the others
/// (each body writes its own version number into cubes of two shards): a
/// run is one body or the other, whole, so the two cells always hold the
/// same version on every node.
#[test]
fn a_process_changed_while_it_runs_on_other_nodes() {
    let t = three(2);
    let n = t.refs();
    let body = |v: usize| format!("CellPutN({v}, 'K0', 'R0', 'Sales');\r\nCellPutN({v}, 'K1', 'R0', 'Sales');\r\n");
    n[0].ok("POST", "/Processes", json!({ "Name": "Ver", "PrologProcedure": body(1) }));
    caught_up(&n);
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        let stop = &stop;
        for (i, node) in n.iter().enumerate().skip(1) {
            sc.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let (s, _, b) = node.run("Ver", json!([]));
                    assert!(s != 0 && s != 500, "a run through node {i}: {s} {b}");
                }
            });
        }
        for v in 2..10 {
            n[0].ok_soon("PATCH", "/Processes('Ver')", json!({ "PrologProcedure": body(v) }));
            std::thread::sleep(Duration::from_millis(40));
        }
        stop.store(true, Ordering::Relaxed);
    });
    wait_until("no prepared transaction", || n.iter().all(|x| x.db().prepared_transactions() == 0));
    converged(&n);
    for x in &n {
        assert_eq!(x.own_f("K0", "R0", "Sales"), x.own_f("K1", "R0", "Sales"), "two bodies in one run on {}", x.http);
    }
    drop(n);
    t.end();
}

// ===========================================================================
// Increments, batches
// ===========================================================================

/// Hazard: increments (processes adding one) in cubes of three shards from
/// every node while measures are added and deleted through another node
/// (the cube's last dimension, the one that says what a cell is): every
/// increment that completed is counted once, on every node.
#[test]
fn increments_in_three_shards_while_measures_are_added_and_deleted() {
    let t = three(3);
    let n = t.refs();
    n[0].ok(
        "POST",
        "/Processes",
        json!({ "Name": "Bump", "Parameters": [{ "Name": "pCube", "Value": "K0" }],
            "PrologProcedure": "CellIncrementN(1, pCube, 'R2', 'Units');" }),
    );
    caught_up(&n);
    let made = Mutex::new([0usize; 3]);
    let unknown = Mutex::new([0usize; 3]);
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate() {
            let (made, unknown, stop) = (&made, &unknown, &stop);
            sc.spawn(move || {
                let mut j = 0;
                while !stop.load(Ordering::Relaxed) {
                    j += 1;
                    let k = (i + j) % 3;
                    let (s, done, b) = node.run("Bump", json!([{ "Name": "pCube", "Value": format!("K{k}") }]));
                    assert!(s != 0 && s != 500, "{s} {b}");
                    if done {
                        made.lock().unwrap()[k] += 1
                    } else {
                        unknown.lock().unwrap()[k] += 1
                    }
                }
            });
        }
        for round in 0..6 {
            let e = format!("Extra{round}");
            n[round % 3].ok_soon(
                "POST",
                "/Dimensions('Measure')/Hierarchies('Measure')/Elements",
                json!({ "Name": e }),
            );
            if round % 2 == 1 {
                n[(round + 1) % 3]
                    .delete(&format!("/Dimensions('Measure')/Hierarchies('Measure')/Elements('Extra{}')", round - 1));
            }
        }
        std::thread::sleep(Duration::from_millis(200));
        stop.store(true, Ordering::Relaxed);
    });
    converged(&n);
    let (made, unknown) = (made.into_inner().unwrap(), unknown.into_inner().unwrap());
    for k in 0..3 {
        let has = n[0].own_f(&format!("K{k}"), "R2", "Units") as usize;
        assert!(
            has >= made[k] && has <= made[k] + unknown[k],
            "K{k}: {} completed, {} unknown, the cell holds {has}",
            made[k],
            unknown[k]
        );
    }
    drop(n);
    t.end();
}

/// Hazard: atomic batches writing a cell in each of two cubes of two shards
/// (two-phase commit) while the dimension of both gains and loses elements
/// through a third node: of every batch both cells or neither are on every
/// node; both, of a batch answered as made.
#[test]
fn atomic_batches_over_two_shards_while_their_dimension_changes() {
    let t = three(2);
    let n = t.refs();
    for k in 0..40 {
        n[0].ok("POST", ELEMENTS, json!({ "Name": format!("B{k}"), "Type": "Numeric" }));
    }
    caught_up(&n);
    let told = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        for (w, node) in n.iter().enumerate().take(2) {
            let told = &told;
            sc.spawn(move || {
                let mut k = w;
                while k < 40 {
                    let part = |id: &str, cube: &str| {
                        json!({ "id": id, "atomicityGroup": "g", "method": "POST", "url": format!("Cubes('{cube}')/{SCHEMA_ALIAS}.Update"),
                            "headers": { "Content-Type": "application/json" }, "body": update(&format!("B{k}"), "Sales", json!(k + 1)) })
                    };
                    let (s, b) = node.call("POST", "/$batch", Some(json!({ "requests": [part("1", "K0"), part("2", "K1")] })));
                    assert!(s != 0 && s != 500, "{s} {b}");
                    let statuses: Vec<u64> = b["responses"].as_array().map_or(vec![], |r| r.iter().map(|r| r["status"].as_u64().unwrap_or(0)).collect());
                    told.lock().unwrap().push((k, s == 200 && statuses == [204, 204]));
                    k += 2;
                }
            });
        }
        for round in 0..8 {
            n[2].ok_soon("POST", ELEMENTS, json!({ "Name": format!("Churn{round}"), "Type": "Numeric" }));
            if round > 0 {
                n[2].delete(&format!("{ELEMENTS}('Churn{}')", round - 1));
            }
        }
    });
    wait_until("no prepared transaction", || n.iter().all(|x| x.db().prepared_transactions() == 0));
    converged(&n);
    for (k, made) in told.into_inner().unwrap() {
        let e = format!("B{k}");
        for x in &n {
            let pair = (x.own_f("K0", &e, "Sales"), x.own_f("K1", &e, "Sales"));
            let want = (k + 1) as f64;
            assert!(
                pair == (want, want) || (!made && pair == (0.0, 0.0)),
                "{e} (made: {made}) on {}: {pair:?}",
                x.http
            );
        }
    }
    drop(n);
    t.end();
}

// ===========================================================================
// Security
// ===========================================================================

/// Hazard: the configured administrator's first login (which makes the
/// user) through every node at the same moment: one administrator, alike
/// on every node, and every login let in.
#[test]
fn the_administrators_first_login_through_every_node_at_once() {
    let t = three_secure(1, true);
    let n = t.refs();
    let statuses: Vec<u16> = std::thread::scope(|sc| {
        let hs: Vec<_> = n.iter().map(|x| sc.spawn(move || x.soon("GET", "/ActiveUser", None).0)).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(statuses.iter().all(|s| *s == 200), "first logins: {statuses:?}");
    let print = converged(&n);
    assert_eq!(print.lines().filter(|l| l.starts_with("U Admin ")).count(), 1, "{print}");
    drop(n);
    t.end();
}

/// Hazard: a user's right to read a cube taken away through one node (a
/// write of the security cube, which lives on a shard) while the user
/// reads the cube through every node: once refused on a node, never let in
/// there again; every node refuses within a moment; and given back, every
/// node lets the user in again.
#[test]
fn a_cube_right_taken_away_through_one_node_is_refused_on_every_node() {
    let t = three_secure(2, true);
    let n = t.refs();
    for x in &n {
        assert_eq!(x.soon("GET", "/ActiveUser", None).0, 200);
    }
    n[0].ok_soon("POST", "/Groups", json!({ "Name": "Readers" }));
    n[0].ok_soon(
        "POST",
        "/Users",
        json!({ "Name": "ann", "Password": "ann-pw-long-enough", "Groups@odata.bind": ["Groups('Readers')"] }),
    );
    n[0].ok_soon(
        "POST",
        "/Cubes",
        json!({ "Name": "}CubeSecurity", "Dimensions@odata.bind": ["Dimensions('}Cubes')", "Dimensions('}Groups')"] }),
    );
    let right = |x: &Node, r: &str| {
        x.ok_soon(
            "POST",
            concat!("/Cubes('%7DCubeSecurity')/", schema_alias!(), ".UpdateCells"),
            json!({ "Updates": [{ "Tuple": ["K1", "Readers"], "Value": r }] }),
        );
    };
    right(n[0], "READ");
    n[0].put("K1", "R0", "Sales", 4);
    let ann = basic("ann", "ann-pw-long-enough");
    let reads = |x: &Node| {
        x.call_as(
            Some(&ann),
            "POST",
            "/ExecuteMDX?$expand=Cells($select=Value)",
            Some(json!({ "MDX": cell_q("K1", "R0", "Sales") })),
        )
        .0
    };
    fresh_by(&n, "ann reads K1", &201, reads);
    let revoked = AtomicBool::new(false);
    let stop = AtomicBool::new(false);
    let bad = Mutex::new(Vec::new());
    let mut through = 0;
    std::thread::scope(|sc| {
        let _halt = Halt(&stop);
        for (i, node) in n.iter().enumerate() {
            let (revoked, stop, bad, reads, ann) = (&revoked, &stop, &bad, &reads, &ann);
            sc.spawn(move || {
                let mut refused = false;
                while !stop.load(Ordering::Relaxed) {
                    let s = reads(node);
                    // (Read after the answer came: false, the change had not
                    // been sent yet.)
                    let after = revoked.load(Ordering::SeqCst);
                    if s == 201 && refused {
                        bad.lock().unwrap().push(format!("node {i} let ann in again after refusing her"));
                    }
                    if s != 201 && s != 503 {
                        refused |= after;
                        if !after {
                            let b = node.call_as(
                                Some(ann),
                                "POST",
                                "/ExecuteMDX",
                                Some(json!({ "MDX": cell_q("K1", "R0", "Sales") })),
                            );
                            bad.lock()
                                .unwrap()
                                .push(format!("node {i} refused ann before the right was taken: {s} (again: {b:?})"));
                        }
                    }
                }
            });
        }
        std::thread::sleep(Duration::from_millis(200));
        // (Set before the change is sent: a refusal seen before it is wrong.)
        revoked.store(true, Ordering::SeqCst);
        right(n[1], "NONE");
        through = reads(n[1]);
        std::thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
    });
    assert_ne!(through, 201, "the node the right was taken away through lets ann in right after");
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "{bad:?}");
    fresh_by(&n, "ann is refused", &true, |x| reads(x) != 201);
    right(n[2], "READ");
    fresh_by(&n, "ann reads K1 again", &201, reads);
    converged(&n);
    drop(n);
    t.end();
}

/// Hazard: users made, put in groups and taken out of them through every
/// node at once: every node ends with the same users and memberships (the
/// last change of each), and every user can sign in through every node.
#[test]
fn users_and_groups_changed_through_every_node_at_once_agree_everywhere() {
    let t = three_secure(1, true);
    let n = t.refs();
    for x in &n {
        assert_eq!(x.soon("GET", "/ActiveUser", None).0, 200);
    }
    for g in ["Gx", "Gy"] {
        n[0].ok_soon("POST", "/Groups", json!({ "Name": g }));
    }
    caught_up(&n);
    std::thread::scope(|sc| {
        for (i, node) in n.iter().enumerate() {
            sc.spawn(move || {
                for j in 0..3 {
                    let u = format!("u{i}x{j}");
                    node.ok_soon(
                        "POST",
                        "/Users",
                        json!({ "Name": u, "Password": "user-pw-long-enough", "Groups@odata.bind": ["Groups('Gx')"] }),
                    );
                    node.ok_soon("PATCH", &format!("/Users('{u}')"), json!({ "Groups@odata.bind": ["Groups('Gy')"] }));
                }
            });
        }
    });
    converged(&n);
    for i in 0..3 {
        for j in 0..3 {
            let u = format!("u{i}x{j}");
            let auth = basic(&u, "user-pw-long-enough");
            for x in &n {
                let (s, v) = x.call_as(Some(&auth), "GET", "/ActiveUser?$expand=Groups($select=Name)", None);
                assert_eq!(s, 200, "{u} signs in through {}: {v}", x.http);
                let groups: Vec<&str> =
                    v["Groups"].as_array().unwrap().iter().map(|g| g["Name"].as_str().unwrap()).collect();
                assert_eq!(groups, vec!["Gy"], "{u}'s groups on {}", x.http);
            }
        }
    }
    drop(n);
    t.end();
}

// ===========================================================================
// A change through another node right after one
// ===========================================================================

/// Hazard: a model change naming an element made a moment before through
/// another node (an edge under the total), while every shard is written: the
/// second node's catalog may not have the element yet. docs/design/
/// sharding.md, "Request flow": a request that names what a node does not
/// know is answered again once its catalog has come as far as the leader's.
/// So the edge is taken every round (as a cell write of the new element is,
/// in `an_element_made_through_one_node_is_written_through_another_at_once`).
#[test]
fn an_edge_naming_an_element_just_made_through_another_node_is_taken() {
    let t = three(3);
    let n = t.refs();
    let refused = Mutex::new(Vec::new());
    let (_, tr) = traffic(&n, &["K0", "K1", "K2"], Lenient::No, 100, || {
        std::thread::scope(|sc| {
            for w in 0..3 {
                let (n, refused) = (&n, &refused);
                sc.spawn(move || {
                    for i in 0..15 {
                        let e = format!("F{w}x{i}");
                        n[w].ok_soon("POST", ELEMENTS, json!({ "Name": e, "Type": "Numeric" }));
                        let other = n[(w + 1 + i % 2) % 3];
                        let (s, b) =
                            other.soon("POST", EDGES, Some(json!({ "ParentName": "Total", "ComponentName": e })));
                        if !ok2(s) {
                            refused.lock().unwrap().push(format!("{e}: {s} {b}"));
                            other.ok_soon("POST", EDGES, json!({ "ParentName": "Total", "ComponentName": e }));
                        }
                    }
                });
            }
        });
    });
    converged(&n);
    tr.check(&n);
    let refused = refused.into_inner().unwrap();
    assert!(refused.is_empty(), "edges refused right after their element was made through another node: {refused:?}");
    drop(n);
    t.end();
}

/// Hazard: a name freed through one node (a view, a subset, a dimension
/// deleted, the deletion acknowledged) taken at once through another node
/// whose catalog may still hold the old object: the change goes through
/// the catalog's log after the deletion, so it is to be taken, not refused
/// as a duplicate by the stale model of the node it came through.
#[test]
fn a_name_freed_through_one_node_is_taken_at_once_through_another() {
    let t = three(1);
    let n = t.refs();
    let view = |w: usize, g: usize| json!({ "@odata.type": concat!(type_namespace!(), ".MDXView"), "Name": format!("Pane{w}"), "MDX": cell_q("K0", &format!("R{}", g % 6), "Sales") });
    let subset = |w: usize, g: usize| json!({ "Name": format!("Pick{w}"), "Expression": format!("{{[Region].[Region].[R{}]}}", g % 6) });
    for w in 0..3 {
        n[0].ok("POST", "/Cubes('K0')/Views", view(w, 0));
        n[0].ok("POST", SUBSETS, subset(w, 0));
        n[0].ok("POST", "/Dimensions", dim(&format!("Loose{w}"), &["l"]));
    }
    caught_up(&n);
    let refused = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        for w in 0..3 {
            let (n, refused, view, subset) = (&n, &refused, &view, &subset);
            sc.spawn(move || {
                for g in 1..=12 {
                    let (a, b) = (n[(w + g) % 3], n[(w + g + 1) % 3]);
                    for (del, path, body) in [
                        (format!("/Cubes('K0')/Views('Pane{w}')"), "/Cubes('K0')/Views", view(w, g)),
                        (format!("{SUBSETS}('Pick{w}')"), SUBSETS, subset(w, g)),
                        (format!("/Dimensions('Loose{w}')"), "/Dimensions", dim(&format!("Loose{w}"), &["l"])),
                    ] {
                        a.delete(&del);
                        let (s, v) = b.soon("POST", path, Some(body.clone()));
                        if !ok2(s) {
                            refused.lock().unwrap().push(format!("round {g} {path}: {s} {v}"));
                            b.ok_soon("POST", path, body);
                        }
                    }
                }
            });
        }
    });
    converged(&n);
    let refused = refused.into_inner().unwrap();
    assert!(
        refused.is_empty(),
        "made right after the name was freed through another node: {:?}",
        &refused[..refused.len().min(6)]
    );
    drop(n);
    t.end();
}
