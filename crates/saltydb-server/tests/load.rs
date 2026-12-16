//! Load test: concurrent writers, consolidating readers (with rules),
//! process runs incrementing a shared counter, and model churn, against one
//! server or a two-node cluster. At the end, totals must equal what the
//! writers wrote, the counter must equal the successful runs (no lost
//! increments), and every reader snapshot must have been consistent
//! (rule-derived Sales = Units x Price per product).
//!
//! `load_smoke` runs briefly with every test run. The full test is ignored:
//! `SALTYDB_LOAD_SECONDS` (default 30), `SALTYDB_LOAD_WRITERS` (8),
//! `SALTYDB_LOAD_READERS` (8), `SALTYDB_LOAD_PROCESSES` (4), `SALTYDB_LOAD_PRELOAD`
//! (random cells written first, 20000), `SALTYDB_LOAD_CHURN` (model changes, 1),
//! `SALTYDB_LOAD_CLUSTER=1` (a cluster of `SALTYDB_LOAD_NODES` nodes, default 2, every
//! node holding a replica) and `SALTYDB_LOAD_SPREAD=1` (clients spread over the nodes
//! instead of all on one) configure it:
//! `cargo test --release -p saltydb-server --test load -- --ignored --nocapture`.
//! A report goes to `target/load/report.json`.
//!
//! `SALTYDB_LOAD_URL` (e.g. `http://localhost:8000/api/v1`) runs the same
//! workload against another server instead, such as the reference server
//! for benchmarks; `SALTYDB_LOAD_AUTH` is its `Authorization` header (each
//! client thread keeps one session). `SALTYDB_LOAD_RESET=1` deletes the
//! test's objects there first.

use saltydb_core::name_prefix;
use saltydb_server::schema_alias;

/// The server binary's allocator.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use saltydb_server::testkit::http::{self, Answered};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use saltydb_core::config::SyncMode;
use saltydb_server::config::DatabaseConfig;
use saltydb_server::config::{ClusterConfig, ClusterNode, Config};
use saltydb_server::{router, Registry};
use serde_json::{json, Value};

const REGIONS: usize = 60;
const PRODUCTS: usize = 80;
const MONTHS: usize = 12;

fn price(p: usize) -> f64 {
    (p % 7 + 1) as f64
}

struct Server {
    bases: Vec<String>,
    _registries: Vec<Arc<Registry>>,
    _rt: Option<tokio::runtime::Runtime>,
}

/// Another server to load (`SALTYDB_LOAD_URL`).
fn external() -> Option<Server> {
    let base = std::env::var("SALTYDB_LOAD_URL").ok()?.trim_end_matches('/').to_string();
    if std::env::var("SALTYDB_LOAD_RESET").is_ok_and(|v| v == "1") {
        for path in [
            "Processes('Bump')",
            "Cubes('Sales')",
            "Cubes('Prices')",
            "Cubes('Counter')",
            "Dimensions('Region')",
            "Dimensions('Product')",
            "Dimensions('Month')",
            "Dimensions('Measure')",
            "Dimensions('PriceM')",
            "Dimensions('Key')",
            "Dimensions('Scratch')",
        ] {
            let _ = call(&base, "DELETE", path, &Value::Null);
        }
    }
    Some(Server { bases: vec![base], _registries: Vec::new(), _rt: None })
}

use saltydb_server::testkit::free_port;

/// One node, or `nodes` cluster nodes, each holding a replica (the first
/// base is the catalog node's).
fn start(dir: &std::path::Path, nodes: usize) -> Server {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(8).enable_all().build().unwrap();
    let cluster = nodes > 1;
    let peer: Vec<u16> = (0..nodes).map(|_| free_port()).collect();
    let http: Vec<u16> = (0..nodes).map(|_| free_port()).collect();
    let ids: Vec<String> = (0..nodes).map(|i| ((b'a' + i as u8) as char).to_string()).collect();
    let mut registries = Vec::new();
    for me in 0..nodes {
        let mut cfg = Config::default();
        let mut db = DatabaseConfig::in_dir("SalTyDB", dir.join(&ids[me]));
        db.storage.sync_mode = SyncMode::Never;
        cfg.databases = vec![db];
        if cluster {
            cfg.cluster = Some(ClusterConfig {
                node_id: ids[me].clone(),
                catalog_node: "a".into(),
                secret: saltydb_server::testkit::cluster_secret().into(),
                secret_file: None,
                shards: 0,
                replicas: std::env::var("SALTYDB_LOAD_REPLICAS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(nodes as u32),
                snapshot_every_entries: 0,
                snapshot_after_log_mb: 0,
                log_entries_to_keep: 1000,
                listen: None,
                follower_reads: std::env::var("SALTYDB_LOAD_FOLLOWER_READS").ok().is_none_or(|v| v != "0"),
                election_timeout_ms: 0,
                tls: None,
                allow_unencrypted: false,
                nodes: (0..nodes)
                    .map(|i| ClusterNode {
                        id: ids[i].clone(),
                        address: format!("127.0.0.1:{}", peer[i]),
                        shards: vec![],
                        failure_domain: None,
                    })
                    .collect(),
            });
        }
        let registry = Arc::new(Registry::open(&cfg).unwrap());
        if cluster {
            let deadline = Instant::now() + Duration::from_secs(10);
            while let Err(e) = registry.start_cluster() {
                assert!(Instant::now() < deadline, "cannot start cluster node: {e}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let port = http[me];
        let reg = registry.clone();
        rt.spawn(async move {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
            axum::serve(listener, router(reg)).await.unwrap();
        });
        registries.push(registry);
    }
    let bases: Vec<String> = http.iter().map(|p| format!("http://127.0.0.1:{p}/api/v1")).collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    for base in &bases {
        while http::get(&format!("{base}/Cubes")).call().is_err() {
            assert!(Instant::now() < deadline, "server did not start");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    Server { bases, _registries: registries, _rt: Some(rt) }
}

/// One agent for all requests: pooled connections (a fresh connection per
/// request exhausts ephemeral ports at high rates).
fn agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| http::config().max_idle_connections_per_host(64).build().new_agent())
}

thread_local! {
    /// This thread's session cookie on an external server.
    static SESSION: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn call(base: &str, method: &str, path: &str, body: &Value) -> (u16, Value) {
    let session = SESSION.with(|s| s.borrow().clone());
    let auth = std::env::var("SALTYDB_LOAD_AUTH").ok();
    let mut headers = vec![("Content-Type", "application/json")];
    match (&session, &auth) {
        (Some(cookie), _) => headers.push(("Cookie", cookie)),
        (None, Some(auth)) => headers.push(("Authorization", auth)),
        (None, None) => {}
    }
    let text = (!body.is_null()).then(|| body.to_string());
    let r = http::request(agent(), method, &format!("{base}/{path}"), &headers, text.as_deref().map(str::as_bytes));
    if let Some(cookie) = r.as_ref().ok().and_then(|r| r.header("set-cookie")) {
        let pair = cookie.split(';').next().unwrap_or_default().to_string();
        SESSION.with(|s| *s.borrow_mut() = Some(pair));
    }
    match r {
        Ok(r) => (r.code(), serde_json::from_str(&r.into_string().unwrap_or_default()).unwrap_or(Value::Null)),
        Err(e) => (0, json!({ "error": e.to_string() })),
    }
}

fn ok(base: &str, method: &str, path: &str, body: Value) -> Value {
    let (s, v) = call(base, method, path, &body);
    assert!(s < 300, "{method} {path}: {s} {v}");
    v
}

fn dim(base: &str, name: &str, total: &str, groups: &[(String, Vec<String>)]) {
    let mut elements = vec![json!({ "Name": total, "Type": "Consolidated" })];
    let mut edges = Vec::new();
    for (g, leaves) in groups {
        elements.push(json!({ "Name": g, "Type": "Consolidated" }));
        edges.push(json!({ "ParentName": total, "ComponentName": g }));
        for l in leaves {
            elements.push(json!({ "Name": l }));
            edges.push(json!({ "ParentName": g, "ComponentName": l }));
        }
    }
    ok(
        base,
        "POST",
        "Dimensions",
        json!({ "Name": name, "Hierarchies": [{ "Name": name, "Elements": elements, "Edges": edges }] }),
    );
}

fn el(d: &str, e: &str) -> String {
    format!("Dimensions('{d}')/Hierarchies('{d}')/Elements('{e}')")
}

fn region(i: usize) -> String {
    format!("r{i:03}")
}
fn product(i: usize) -> String {
    format!("p{i:03}")
}
fn month(i: usize) -> String {
    format!("m{:02}", i + 1)
}

fn setup(base: &str) {
    let groups = |n: usize, per: usize, prefix: &str, name: fn(usize) -> String| -> Vec<(String, Vec<String>)> {
        (0..n / per).map(|g| (format!("{prefix}{g}"), (g * per..(g + 1) * per).map(name).collect())).collect()
    };
    dim(base, "Region", "All Regions", &groups(REGIONS, 10, "RG", region));
    dim(base, "Product", "All Products", &groups(PRODUCTS, 10, "PG", product));
    dim(base, "Month", "Year", &groups(MONTHS, 3, "Q", month));
    ok(
        base,
        "POST",
        "Dimensions",
        json!({ "Name": "Measure", "Hierarchies": [{ "Name": "Measure", "Elements": [{ "Name": "Units" }, { "Name": "Sales" }] }] }),
    );
    ok(
        base,
        "POST",
        "Dimensions",
        json!({ "Name": "PriceM", "Hierarchies": [{ "Name": "PriceM", "Elements": [{ "Name": "Price" }] }] }),
    );
    ok(
        base,
        "POST",
        "Cubes",
        json!({ "Name": "Prices", "Dimensions@odata.bind": ["Dimensions('Product')", "Dimensions('PriceM')"] }),
    );
    let updates: Vec<Value> = (0..PRODUCTS)
        .map(|p| json!({ "Tuple@odata.bind": [el("Product", &product(p)), el("PriceM", "Price")], "Value": price(p) }))
        .collect();
    ok(base, "POST", concat!("Cubes('Prices')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    ok(
        base,
        "POST",
        "Cubes",
        json!({ "Name": "Sales", "Dimensions@odata.bind": ["Dimensions('Region')", "Dimensions('Product')", "Dimensions('Month')", "Dimensions('Measure')"] }),
    );
    ok(
        base,
        "PATCH",
        "Cubes('Sales')",
        json!({ "Rules": "['Sales'] = N: ['Units'] * DB('Prices', !Product, 'Price');\n" }),
    );
    ok(
        base,
        "POST",
        "Dimensions",
        json!({ "Name": "Key", "Hierarchies": [{ "Name": "Key", "Elements": [{ "Name": "k1" }] }] }),
    );
    ok(
        base,
        "POST",
        "Cubes",
        json!({ "Name": "Counter", "Dimensions@odata.bind": ["Dimensions('Key')", "Dimensions('PriceM')"] }),
    );
    ok(
        base,
        "POST",
        "Processes",
        json!({ "Name": "Bump", "PrologProcedure": "CellIncrementN(1, 'Counter', 'k1', 'Price');\r\n" }),
    );
    ok(
        base,
        "POST",
        "Dimensions",
        json!({ "Name": "Scratch", "Hierarchies": [{ "Name": "Scratch", "Elements": [{ "Name": "s0" }] }] }),
    );
}

#[derive(Default)]
struct Stats {
    latencies: HashMap<&'static str, Vec<Duration>>,
    errors: HashMap<&'static str, Vec<String>>,
}

impl Stats {
    fn record(&mut self, op: &'static str, d: Duration, status: u16, body: &Value) {
        self.latencies.entry(op).or_default().push(d);
        if !(200..300).contains(&status) {
            self.errors.entry(op).or_default().push(format!("{status} {body}"));
        }
    }
}

struct Settings {
    seconds: u64,
    writers: usize,
    readers: usize,
    processes: usize,
    /// Cluster nodes (1: a single server).
    nodes: usize,
    /// Whether client threads are spread over the nodes (otherwise all use
    /// the last one, the non-catalog node in a cluster).
    spread: bool,
    /// Random Units cells written before the clock starts.
    preload: usize,
    /// Model changes (elements added and removed) alongside.
    churn: bool,
}

fn run(settings: Settings) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let server = external().unwrap_or_else(|| start(dir.path(), settings.nodes));
    let cluster = settings.nodes > 1;
    let target = if server._rt.is_none() {
        server.bases[0].clone()
    } else if cluster {
        format!("saltydb cluster of {} nodes{}", settings.nodes, if settings.spread { ", clients spread" } else { "" })
    } else {
        "saltydb".into()
    };
    let base = server.bases.last().expect("a server").clone();
    // The node a client thread talks to.
    let mut clients = 0usize;
    let mut node = || {
        clients += 1;
        if settings.spread {
            server.bases[clients % server.bases.len()].clone()
        } else {
            base.clone()
        }
    };
    setup(&base);
    let mut preloaded: HashMap<(usize, usize, usize), f64> = HashMap::new();
    let mut seed = 12345u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    for chunk in 0..settings.preload.div_ceil(500) {
        let _ = chunk;
        let mut batch = Vec::new();
        for _ in 0..500 {
            let key = (rnd(REGIONS), rnd(PRODUCTS), rnd(MONTHS));
            let v = (rnd(100) + 1) as f64;
            batch.push(json!({ "Tuple@odata.bind": [el("Region", &region(key.0)), el("Product", &product(key.1)), el("Month", &month(key.2)), el("Measure", "Units")], "Value": v }));
            preloaded.insert(key, v);
        }
        ok(&base, "POST", concat!("Cubes('Sales')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": batch }));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stats = Arc::new(Mutex::new(Stats::default()));
    let violations = Arc::new(AtomicU64::new(0));
    let bumps = Arc::new(AtomicU64::new(0));
    let mut handles = Vec::new();
    let mut writer_handles = Vec::new();

    for w in 0..settings.writers {
        let (base, stop, stats) = (node(), stop.clone(), stats.clone());
        let writers = settings.writers;
        writer_handles.push(std::thread::spawn(move || {
            // Each writer owns the regions r with r % writers == w.
            let mine: Vec<usize> = (0..REGIONS).filter(|r| r % writers == w).collect();
            let mut written: HashMap<(usize, usize, usize), f64> = HashMap::new();
            let mut seed = 0x9E37_79B9u64 ^ (w as u64 * 7919);
            let mut next = |n: usize| {
                seed = saltydb_core::xorshift(seed);
                (seed % n as u64) as usize
            };
            while !stop.load(Ordering::Relaxed) {
                let mut batch = Vec::new();
                let mut cells = Vec::new();
                for _ in 0..20 {
                    let key = (mine[next(mine.len())], next(PRODUCTS), next(MONTHS));
                    let v = (next(100) + 1) as f64;
                    batch.push(json!({ "Tuple@odata.bind": [el("Region", &region(key.0)), el("Product", &product(key.1)), el("Month", &month(key.2)), el("Measure", "Units")], "Value": v }));
                    cells.push((key, v));
                }
                let started = Instant::now();
                let (s, body) = call(&base, "POST", concat!("Cubes('Sales')/", schema_alias!(), ".UpdateCells"), &json!({ "Updates": batch }));
                stats.lock().unwrap().record("write 20 cells", started.elapsed(), s, &body);
                if (200..300).contains(&s) {
                    written.extend(cells);
                }
            }
            written
        }));
    }
    for _ in 0..settings.readers {
        let (base, stop, stats, violations) = (node(), stop.clone(), stats.clone(), violations.clone());
        handles.push(std::thread::spawn(move || {
            let mdx = concat!(
                "SELECT {[Measure].[Measure].[Units], [Measure].[Measure].[Sales]} ON 0, \
                       {",
                name_prefix!(),
                "FILTERBYLEVEL({",
                name_prefix!(),
                "SUBSETALL([Product].[Product])}, 0)} ON 1 FROM [Sales] \
                       WHERE ([Region].[Region].[All Regions], [Month].[Month].[Year])"
            );
            while !stop.load(Ordering::Relaxed) {
                let started = Instant::now();
                let (s, body) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", &json!({ "MDX": mdx }));
                stats.lock().unwrap().record("consolidating query", started.elapsed(), s, &body);
                if let Some(cells) = body["Cells"].as_array() {
                    for (p, pair) in cells.chunks(2).enumerate() {
                        let units = pair[0]["Value"].as_f64().unwrap_or(0.0);
                        let sales = pair[1]["Value"].as_f64().unwrap_or(0.0);
                        if (sales - units * price(p)).abs() > 1e-6 && violations.fetch_add(1, Ordering::Relaxed) < 3 {
                            eprintln!(
                                "inconsistent snapshot from {base}: product {p} units {units} sales {sales} (price {})",
                                price(p)
                            );
                        }
                    }
                }
            }
        }));
    }
    for _ in 0..settings.processes {
        let (base, stop, stats, bumps) = (node(), stop.clone(), stats.clone(), bumps.clone());
        handles.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let started = Instant::now();
                let (s, body) = call(
                    &base,
                    "POST",
                    concat!("Processes('Bump')/", schema_alias!(), ".ExecuteWithReturn"),
                    &json!({}),
                );
                stats.lock().unwrap().record("process run", started.elapsed(), s, &body);
                if s == 201 && body["ProcessExecuteStatusCode"] == "CompletedSuccessfully" {
                    bumps.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }
    if settings.churn {
        let (base, stop, stats) = (node(), stop.clone(), stats.clone());
        handles.push(std::thread::spawn(move || {
            let mut i = 0u64;
            while !stop.load(Ordering::Relaxed) {
                i += 1;
                let started = Instant::now();
                let (s, body) = call(
                    &base,
                    "POST",
                    "Dimensions('Scratch')/Hierarchies('Scratch')/Elements",
                    &json!({ "Name": format!("e{i}"), "Type": "Numeric" }),
                );
                stats.lock().unwrap().record("model change", started.elapsed(), s, &body);
                if i > 3 {
                    let started = Instant::now();
                    let (s, body) = call(
                        &base,
                        "DELETE",
                        &format!("Dimensions('Scratch')/Hierarchies('Scratch')/Elements('e{}')", i - 3),
                        &json!({}),
                    );
                    stats.lock().unwrap().record("model change", started.elapsed(), s, &body);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }));
    }

    let started = Instant::now();
    std::thread::sleep(Duration::from_secs(settings.seconds));
    stop.store(true, Ordering::Relaxed);
    let elapsed = started.elapsed();
    let mut expected: HashMap<(usize, usize, usize), f64> = preloaded;
    for h in writer_handles {
        expected.extend(h.join().unwrap());
    }
    for h in handles {
        h.join().unwrap();
    }

    // Final state.
    let total_units: f64 = expected.values().sum();
    let total_sales: f64 = expected.iter().map(|((_, p, _), v)| v * price(*p)).sum();
    let v = ok(
        &base,
        "POST",
        "ExecuteMDX?$expand=Cells($select=Value)",
        json!({ "MDX": "SELECT {[Measure].[Measure].[Units], [Measure].[Measure].[Sales]} ON 0 FROM [Sales] \
                        WHERE ([Region].[Region].[All Regions], [Product].[Product].[All Products], [Month].[Month].[Year])" }),
    );
    let units = v["Cells"][0]["Value"].as_f64().unwrap_or(0.0);
    let sales = v["Cells"][1]["Value"].as_f64().unwrap_or(0.0);
    let v = ok(
        &base,
        "POST",
        "ExecuteMDX?$expand=Cells($select=Value)",
        json!({ "MDX": "SELECT {[Key].[Key].[k1]} ON 0 FROM [Counter] WHERE ([PriceM].[PriceM].[Price])" }),
    );
    let counter = v["Cells"][0]["Value"].as_f64().unwrap_or(0.0);

    let stats = stats.lock().unwrap();
    let mut ops = serde_json::Map::new();
    let secs = elapsed.as_secs_f64();
    for (op, lat) in &stats.latencies {
        let mut l = lat.clone();
        l.sort();
        let pct = |q: f64| {
            l.get(((l.len() as f64 * q) as usize).min(l.len().saturating_sub(1)))
                .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
        };
        ops.insert(
            op.to_string(),
            json!({ "count": l.len(), "per_second": (l.len() as f64 / secs * 10.0).round() / 10.0,
                    "p50_ms": pct(0.5), "p99_ms": pct(0.99), "max_ms": pct(1.0),
                    "errors": stats.errors.get(op).map_or(0, Vec::len) }),
        );
    }
    let first_errors: Vec<String> = stats.errors.values().flatten().take(5).cloned().collect();
    let report = json!({
        "target": target, "nodes": settings.nodes, "spread": settings.spread, "seconds": secs, "writers": settings.writers, "readers": settings.readers,
        "processes": settings.processes, "operations": ops,
        "checks": { "units": [units, total_units], "sales": [sales, total_sales], "counter": [counter, bumps.load(Ordering::Relaxed)],
                    "inconsistent_snapshots": violations.load(Ordering::Relaxed) },
        "first_errors": first_errors,
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    if server._rt.is_none() {
        // Another server: report its results, judge only SalTyDB.
        return report;
    }
    assert!(first_errors.is_empty(), "errors under load: {first_errors:?}");
    assert_eq!(violations.load(Ordering::Relaxed), 0, "a reader saw an inconsistent snapshot");
    assert!((units - total_units).abs() < 1e-6, "units {units} != written {total_units}");
    assert!((sales - total_sales).abs() < 1e-6, "sales {sales} != expected {total_sales}");
    assert_eq!(counter, bumps.load(Ordering::Relaxed) as f64, "lost process increments");
    report
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

#[test]
fn load_smoke() {
    run(Settings {
        seconds: 2,
        writers: 3,
        readers: 2,
        processes: 2,
        nodes: 1,
        spread: false,
        preload: 5000,
        churn: true,
    });
}

#[test]
#[ignore = "long-running load test; see the module documentation"]
fn load() {
    let report = run(Settings {
        seconds: env("SALTYDB_LOAD_SECONDS", 30),
        writers: env("SALTYDB_LOAD_WRITERS", 8) as usize,
        readers: env("SALTYDB_LOAD_READERS", 8) as usize,
        processes: env("SALTYDB_LOAD_PROCESSES", 4) as usize,
        nodes: if std::env::var("SALTYDB_LOAD_CLUSTER").is_ok_and(|v| v == "1") {
            env("SALTYDB_LOAD_NODES", 2) as usize
        } else {
            1
        },
        spread: std::env::var("SALTYDB_LOAD_SPREAD").is_ok_and(|v| v == "1"),
        preload: env("SALTYDB_LOAD_PRELOAD", 20_000) as usize,
        churn: env("SALTYDB_LOAD_CHURN", 1) == 1,
    });
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/load");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("report.json"), serde_json::to_string_pretty(&report).unwrap()).unwrap();
}
