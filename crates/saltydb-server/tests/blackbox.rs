//! The reference server REST blackbox tests.
//!
//! Every `tests/blackbox/*.json` file is a scenario: a list of HTTP requests
//! run in order against a fresh SalTyDB server, each with an expected status
//! and (optionally) an exact expected body. Expected outputs are a contract
//! and must not change; a diff here is a compatibility break.
//!
//! ```json
//! { "description": "...",
//!   "databases": ["Plan", "Actuals"],          // optional, default ["SalTyDB"]
//!   "steps": [
//!     { "name": "create dimension",
//!       "method": "POST", "path": "/api/v1/Dimensions", "body": { ... },
//!       "expect": { "status": 201, "body": { ... } } } ] }
//! ```
//!
//! Steps may also carry request `headers`, `expect.headers` (checked by name,
//! values may use placeholders), `capture` (`{"loc": "header:Location"}`;
//! later paths and bodies may use `{{loc}}`) and `poll: true` (repeat while
//! the response is `202`, for `_async` results). Embedded HTTP messages
//! (`application/http`) are compared as `{"status", "headers", "body"}`.
//!
//! `expect.body` may be JSON (compared exactly) or a string (compared with
//! text responses). Set `SALTYDB_BLESS=1` to fill in missing expected bodies
//! from actual responses; existing expectations are never overwritten.
//! Review blessed output by hand before committing it. `SALTYDB_REBLESS=1`
//! regenerates every expected body; validate the result with the reference server probe.
//!
//! A scenario with `"oracle": "reference"` holds expectations captured from the reference server
//! (by the reference probe, kept outside this repository); it is never blessed from SalTyDB.
//! Its steps may carry `"knownGap": "<reason>"` for documented differences:
//! they are reported instead of failing, and fail once they start passing.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::Request;
use saltydb_core::config::{ExecutorMode, SyncMode};
use saltydb_server::config::DatabaseConfig;
use saltydb_server::config::{ClusterConfig, ClusterNode, Config};
use saltydb_server::{router, Registry};
use serde_json::Value;
use tower::ServiceExt;

mod common;
use common::{
    capture, check_headers, decode_body, encode_uri, matches, normalize_unique_names, placeholderize, resolve_location,
    substitute, substitute_json, templatize,
};

fn cases_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("blackbox")
}

/// The servers a scenario runs against: one node, or a two-node cluster
/// whose node `entry` receives every request.
struct Deployment {
    configs: Vec<Config>,
    registries: Vec<Arc<Registry>>,
    entry: usize,
}

impl Deployment {
    fn open(configs: Vec<Config>, entry: usize) -> Result<Deployment, String> {
        let mut d = Deployment { configs, registries: Vec::new(), entry };
        d.start()?;
        Ok(d)
    }

    fn start(&mut self) -> Result<(), String> {
        self.registries.clear();
        for c in &self.configs {
            let r = Arc::new(Registry::open(c).map_err(|e| e.to_string())?);
            // A restarted node may wait for its old peer port to be released.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while let Err(e) = r.start_cluster() {
                if std::time::Instant::now() > deadline {
                    return Err(e.to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            self.registries.push(r);
        }
        Ok(())
    }

    fn restart(&mut self) -> Result<(), String> {
        for r in self.registries.drain(..) {
            r.shutdown();
        }
        if self.configs.len() > 1 {
            std::thread::sleep(std::time::Duration::from_millis(700));
        }
        self.start()
    }

    fn registry(&self) -> Arc<Registry> {
        self.registries[self.entry].clone()
    }
}

impl Drop for Deployment {
    fn drop(&mut self) {
        for r in &self.registries {
            if let Some(c) = r.cluster() {
                c.stop();
            }
        }
    }
}

/// Whether a 64-bit ODBC data source name is defined (user or system).
fn odbc_dsn_exists(dsn: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    ["HKCU", "HKLM"].iter().any(|root| {
        std::process::Command::new("reg")
            .args(["query", &format!("{root}\\Software\\ODBC\\ODBC.INI\\{dsn}")])
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

/// The scenarios a run left out, and why: said at its end, so that a run
/// that passed is not taken for one that ran everything.
static SKIPPED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn report_skipped(ran: usize) {
    let skipped = std::mem::take(&mut *SKIPPED.lock().unwrap());
    if !skipped.is_empty() {
        eprintln!("blackbox: {} of {ran} scenario(s) NOT RUN:\n  {}", skipped.len(), skipped.join("\n  "));
    }
}

/// `SALTYDB_BLACKBOX=15_` runs only the scenarios whose file names start with it.
fn only_scenario(p: &Path) -> bool {
    match std::env::var("SALTYDB_BLACKBOX") {
        Ok(prefix) if !prefix.is_empty() => p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(&prefix)),
        _ => true,
    }
}

use saltydb_server::testkit::free_port;

async fn run_case(
    path: &Path,
    bless: bool,
    rebless: bool,
    cluster_entry: Option<usize>,
    timings: &mut Vec<Value>,
) -> Result<bool, String> {
    let scenario = path.file_name().unwrap().to_string_lossy().to_string();
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut case: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    // `"requires": "odbc:<DSN>"`: runs only where that ODBC data source name exists.
    if let Some(dsn) = case.get("requires").and_then(Value::as_str).and_then(|r| r.strip_prefix("odbc:")) {
        if !odbc_dsn_exists(dsn) {
            SKIPPED.lock().unwrap().push(format!("{scenario} (no ODBC data source \"{dsn}\")"));
            return Ok(false);
        }
    }
    // Scenarios whose expectations were captured from the reference server (see
    // tools/mdx-client) are never blessed from SalTyDB. Error bodies compare by
    // code, member unique names without caret paths (the reference server only writes paths
    // for multi-parent members), and a step may document a `knownGap`.
    let oracle_reference = case.get("oracle").and_then(Value::as_str) == Some("reference");
    let (bless, rebless) = if oracle_reference { (false, false) } else { (bless, rebless) };
    let mut gaps: Vec<String> = Vec::new();
    let case_security = case.get("security").is_some();
    let tmp = tempfile::tempdir().unwrap();
    let names: Vec<String> = case
        .get("databases")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_else(|| vec!["SalTyDB".to_string()]);
    let config = Config {
        databases: names
            .iter()
            .map(|n| {
                let mut c = DatabaseConfig::in_dir(n, tmp.path().join(n));
                c.storage.sync_mode = SyncMode::Never;
                // (The scenarios' answers are the reference server's: texts
                // compare without regard to case there.)
                c.engine.mdx_case_sensitive = false;
                // Exercise the multi-shard path: cubes spread over three shards,
                // each with its own worker threads.
                c.sharding.shards = 3;
                c.sharding.executors = ExecutorMode::Dedicated;
                c.sharding.threads_per_shard = 2;
                if let Some(sec) = case.get("security") {
                    c.security = serde_json::from_value(sec.clone()).expect("invalid scenario security config");
                    // (The scenarios were captured where any length is a
                    // password, as their short ones are.)
                    if sec.get("PasswordMinimumLength").is_none() {
                        c.security.password_minimum_length = 0;
                    }
                }
                c
            })
            .collect(),
        ..Default::default()
    };
    let configs = match cluster_entry {
        None => vec![config],
        Some(_) => {
            // Two nodes; "a" owns the catalog and shard 0, "b" shard 1.
            let ports = [free_port(), free_port()];
            ["a", "b"]
                .iter()
                .map(|id| {
                    let mut c = config.clone();
                    for db in c.databases.iter_mut() {
                        db.storage.data_directory = tmp.path().join(id).join(&db.name);
                    }
                    c.cluster = Some(ClusterConfig {
                        node_id: (*id).into(),
                        catalog_node: "a".into(),
                        secret: saltydb_server::testkit::cluster_secret().into(),
                        secret_file: None,
                        shards: 0,
                        replicas: 0,
                        snapshot_every_entries: 0,
                        snapshot_after_log_mb: 0,
                        log_entries_to_keep: 1000,
                        listen: None,
                        follower_reads: true,
                        election_timeout_ms: 0,
                        tls: None,
                        allow_unencrypted: false,
                        nodes: ["a", "b"]
                            .iter()
                            .zip(ports)
                            .map(|(n, p)| ClusterNode {
                                id: (*n).into(),
                                address: format!("127.0.0.1:{p}"),
                                shards: vec![],
                                failure_domain: None,
                            })
                            .collect(),
                    });
                    c
                })
                .collect()
        }
    };
    let (bless, rebless) = if cluster_entry.is_some() { (false, false) } else { (bless, rebless) };
    let mut deployment = Deployment::open(configs, cluster_entry.unwrap_or(0))?;
    let mut changed = false;
    let mut failures = Vec::new();
    let mut vars: std::collections::HashMap<String, String> = std::collections::HashMap::new();

    let steps = case.get_mut("steps").and_then(Value::as_array_mut).ok_or("missing steps")?;
    for (i, step) in steps.iter_mut().enumerate() {
        let label = format!("step {} ({})", i + 1, step.get("name").and_then(Value::as_str).unwrap_or("?"));
        // Special step: restart the server to verify durability.
        if step.get("restart").and_then(Value::as_bool) == Some(true) {
            deployment.restart()?;
            continue;
        }
        let method = step.get("method").and_then(Value::as_str).unwrap_or("GET").to_string();
        let uri = substitute(step.get("path").and_then(Value::as_str).ok_or(format!("{label}: missing path"))?, &vars);
        let poll = step.get("poll").and_then(Value::as_bool) == Some(true);
        let mut attempts = 0;
        let started = std::time::Instant::now();
        let (status, resp_headers, actual) = loop {
            let body = match step.get("body").map(|b| substitute_json(b, &vars)) {
                None => Body::empty(),
                Some(Value::String(s)) => Body::from(s),
                Some(v) => Body::from(serde_json::to_vec(&v).unwrap()),
            };
            let mut builder = Request::builder().method(method.as_str()).uri(encode_uri(&uri));
            // Secured scenarios run as the built-in admin unless a step says otherwise.
            let own_auth = step
                .get("headers")
                .and_then(Value::as_object)
                .is_some_and(|h| h.keys().any(|k| k.eq_ignore_ascii_case("Authorization")));
            if case_security && !own_auth {
                // (admin:blackbox, the scenarios' configured administrator.)
                builder = builder.header("Authorization", "Basic YWRtaW46YmxhY2tib3g=");
            }
            if let Some(h) = step.get("headers").and_then(Value::as_object) {
                for (k, v) in h {
                    builder = builder.header(k.as_str(), v.as_str().unwrap_or_default());
                }
            }
            if step.get("body").is_some() && !step.get("headers").is_some_and(|h| h.get("Content-Type").is_some()) {
                builder = builder.header("Content-Type", "application/json");
            }
            let resp =
                router(deployment.registry()).oneshot(builder.body(body).unwrap()).await.map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let headers: Vec<(String, String)> = resp
                .headers()
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
                .collect();
            let ctype = headers.iter().find(|(k, _)| k == "content-type").map(|(_, v)| v.clone()).unwrap_or_default();
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let actual = decode_body(&ctype, &bytes).map_err(|e| format!("{label}: {e}"))?;
            attempts += 1;
            if poll && status == 202 && attempts < 500 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                continue;
            }
            break (status, headers, actual);
        };
        let elapsed_us = started.elapsed().as_micros() as u64;
        let is_mdx = ["ExecuteMDX", "Cellsets", "MemberSets"].iter().any(|k| uri.contains(k));
        timings.push(serde_json::json!({ "scenario": scenario, "step": i + 1, "name": step.get("name"), "method": method, "path": uri, "micros": elapsed_us, "mdx": is_mdx }));
        if let Some(caps) = step.get("capture").and_then(Value::as_object) {
            for (var, source) in caps {
                let source = source.as_str().unwrap_or_default();
                match capture(source, &resp_headers, &actual) {
                    Some(v) => {
                        let v =
                            if source.eq_ignore_ascii_case("header:location") { resolve_location(&uri, &v) } else { v };
                        vars.insert(var.clone(), v);
                    }
                    None => failures.push(format!("{label}: cannot capture {source}")),
                }
            }
        }

        let known_gap = step.get("knownGap").and_then(Value::as_str).map(String::from);
        let failures_before = failures.len();
        let mut actual = actual;
        let full_error = (status >= 400).then(|| actual.to_string());
        if oracle_reference {
            normalize_unique_names(&mut actual);
            if status >= 400 {
                actual = serde_json::json!({ "error": { "code": actual["error"]["code"].clone() } });
            }
            common::drop_error_texts(&mut actual);
            if let Some(want) = step.get_mut("expect").and_then(|e| e.get_mut("body")) {
                common::drop_error_texts(want);
            }
        }
        // (What a query that answers otherwise than expected on a cluster is
        // sent again with, a moment later: see below.)
        let again_body = (cluster_entry.is_some() && method == "POST" && uri.contains("ExecuteMDX"))
            .then(|| step.get("body").map(|b| substitute_json(b, &vars)))
            .flatten();
        let expect = step.get_mut("expect").ok_or(format!("{label}: missing expect"))?;
        let want_status =
            expect.get("status").and_then(Value::as_u64).ok_or(format!("{label}: missing expect.status"))?;
        if want_status != status as u64 {
            failures.push(format!(
                "{label}: {method} {uri}: expected status {want_status}, got {status}\n  body: {}",
                full_error.as_deref().unwrap_or(&actual.to_string())
            ));
        } else {
            if let Some(want) = expect.get("headers") {
                if let Err(e) = check_headers(want, &resp_headers) {
                    failures.push(format!("{label}: {method} {uri}: {e}"));
                }
            }
            if rebless {
                expect.as_object_mut().unwrap().remove("body");
            }
            match expect.get("body") {
                Some(want) if !matches(&substitute_json(want, &vars), &actual) => {
                    let want = substitute_json(want, &vars);
                    let differences = common::differences(&want, &actual);
                    // On a cluster, the query once more half a second later:
                    // an answer that has become the expected one was read
                    // from a copy that was behind (a read from the past);
                    // one that has not is wrong where it is computed. (The
                    // CI met such a mismatch twice in eight runs and no run
                    // here did: this says which of the two it is.)
                    let mut later = String::new();
                    if let Some(body) = &again_body {
                        // (The nodes' views first, as they are at the mismatch.)
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        let mut builder = Request::builder()
                            .method("POST")
                            .uri(encode_uri(&uri))
                            .header("Content-Type", "application/json");
                        if case_security {
                            builder = builder.header("Authorization", "Basic YWRtaW46YmxhY2tib3g=");
                        }
                        let sent = router(deployment.registry())
                            .oneshot(builder.body(Body::from(serde_json::to_vec(body).unwrap())).unwrap())
                            .await;
                        later = match sent {
                            Ok(resp) => {
                                let status = resp.status().as_u16();
                                let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap_or_default();
                                match decode_body("application/json", &bytes) {
                                    Ok(mut again) => {
                                        if oracle_reference {
                                            normalize_unique_names(&mut again);
                                        }
                                        let now = common::differences(&want, &again)
                                            .into_iter()
                                            .filter(|d| !d.contains("$.ID"))
                                            .count();
                                        format!(
                                            "\n  asked again 0.5 s later: status {status}, {now} differences (0: the first answer was read from a copy that was behind)"
                                        )
                                    }
                                    Err(e) => format!("\n  asked again 0.5 s later: {e}"),
                                }
                            }
                            Err(e) => format!("\n  asked again 0.5 s later: {e}"),
                        };
                        // Each node's view of the query's cube: its shard,
                        // whether the node serves and leads its reads, and
                        // the cells it holds of it (a query worked out on
                        // a node that does not hold the cube finds none).
                        let text = body.get("MDX").and_then(Value::as_str).unwrap_or_default();
                        let cube = text
                            .rfind("FROM [")
                            .map(|at| &text[at + 6..])
                            .and_then(|rest| rest.split(']').next())
                            .unwrap_or_default();
                        // (And the cells this process left out as it applied
                        // shard entries, with why: of either node.)
                        for what in saltydb_core::Database::shard_writes_left_out() {
                            later += &format!("\n  left out: {what}");
                        }
                        for (node, registry) in deployment.registries.iter().enumerate() {
                            for db in registry.databases() {
                                let model = db.model();
                                let Ok(c) = model.cube(cube) else {
                                    later += &format!("\n  node {node}, {}: no cube '{cube}'", db.name());
                                    continue;
                                };
                                later += &format!(
                                    "\n  node {node}, {}: '{cube}' in shard {}, serves its reads {}, leads {}, holds {:?} cells (numbers, texts), catalog LSN {}",
                                    db.name(),
                                    c.shard(),
                                    db.serves_reads(c),
                                    db.leads(c),
                                    c.stored_cells(),
                                    db.last_lsn()
                                );
                            }
                        }
                    }
                    failures.push(format!(
                        "{label}: {method} {uri}: body mismatch\n  {}{later}\n  expected: {want}\n  actual:   {actual}",
                        differences.join("\n  ")
                    ))
                }
                Some(_) => {}
                None if bless && !actual.is_null() => {
                    let mut actual = actual;
                    placeholderize(&mut actual);
                    templatize(&mut actual, &vars);
                    expect.as_object_mut().unwrap().insert("body".into(), actual);
                    changed = true;
                }
                None => {}
            }
        }
        if let Some(gap) = known_gap {
            if failures.len() > failures_before {
                failures.truncate(failures_before);
                gaps.push(format!("{label}: {gap}"));
            } else {
                failures.push(format!("{label}: marked knownGap but now passes; remove the marker"));
            }
        }
    }
    if changed {
        let mut out = serde_json::to_string_pretty(&case).unwrap();
        out.push('\n');
        std::fs::write(path, out).unwrap();
    }
    if !gaps.is_empty() {
        eprintln!("{scenario}: {} known gap(s):\n  {}", gaps.len(), gaps.join("\n  "));
    }
    if failures.is_empty() {
        Ok(changed)
    } else {
        Err(failures.join("\n"))
    }
}

/// Scenarios run one at a time, whichever tests ask: each starts servers
/// of several shards (two nodes of them on a cluster) and times its steps,
/// and neither means much with thirty others running beside it.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The step timings of the scenarios run so far on one node (see
/// `report_timings`).
static TIMINGS: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());

/// Runs one scenario: on one node, or (`cluster`) against a two-node
/// cluster with every request going to the non-catalog node, so that model
/// changes are forwarded to the catalog node and half of the cubes live on
/// the other node (routed writes, MDX pushdown, remote cell reads). The
/// expected outputs are the same either way.
fn scenario(file: &str, cluster: bool) {
    let path = cases_dir().join(file);
    if !only_scenario(&path) {
        return;
    }
    let rebless = !cluster && std::env::var("SALTYDB_REBLESS").is_ok_and(|v| v == "1");
    let bless = !cluster && (rebless || std::env::var("SALTYDB_BLESS").is_ok_and(|v| v == "1"));
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(if cluster { 4 } else { 2 })
        .enable_all()
        .build()
        .expect("a runtime for the scenario");
    let mut timings = Vec::new();
    let outcome = runtime.block_on(run_case(&path, bless, rebless, cluster.then_some(1), &mut timings));
    if !cluster {
        let mut all = TIMINGS.lock().unwrap_or_else(|e| e.into_inner());
        all.extend(timings);
        report_timings(&all);
    }
    report_skipped(1);
    match outcome {
        Ok(true) => eprintln!("blessed {}", path.display()),
        Ok(false) => {}
        Err(e) => panic!("{file}{}:\n{e}", if cluster { " (on a cluster)" } else { "" }),
    }
}

/// A test per scenario file, on one node and on a cluster:
/// `cargo test --test blackbox s15_` runs both of scenario 15,
/// `... one_node::` the whole suite on one node.
macro_rules! scenarios {
    ($($name:ident => $file:literal,)*) => {
        const SCENARIOS: &[&str] = &[$($file),*];

        mod one_node {
            $(#[test]
            fn $name() {
                super::scenario($file, false);
            })*
        }

        mod on_a_cluster {
            $(#[test]
            fn $name() {
                super::scenario($file, true);
            })*
        }
    };
}

scenarios! {
    s01_dimensions => "01_dimensions.json",
    s02_cubes_cells => "02_cubes_cells.json",
    s03_multitenancy => "03_multitenancy.json",
    s04_odata_protocol => "04_odata_protocol.json",
    s05_batch_async => "05_batch_async.json",
    s06_mdx => "06_mdx.json",
    s07_mdx_crossdb => "07_mdx_crossdb.json",
    s08_mdx_client => "08_mdx_client.json",
    s09_rules => "09_rules.json",
    s10_spreading => "10_spreading.json",
    s11_views => "11_views.json",
    s12_security => "12_security.json",
    s13_spreading_grid => "13_spreading_grid.json",
    s14_private => "14_private.json",
    s15_processes => "15_processes.json",
    s16_chores => "16_chores.json",
    s17_process_security => "17_process_security.json",
    s18_cell_security => "18_cell_security.json",
    s19_security_overlay => "19_security_overlay.json",
    s20_locks => "20_locks.json",
    s21_reservations => "21_reservations.json",
    s22_odbc => "22_odbc.json",
    s23_hierarchy_patch => "23_hierarchy_patch.json",
    s24_dimension_sort => "24_dimension_sort.json",
    s25_hierarchy_properties => "25_hierarchy_properties.json",
    s26_client_properties => "26_client_properties.json",
    s27_planning_drivers => "27_planning_drivers.json",
    s28_planning_time => "28_planning_time.json",
    s29_planning_structure => "29_planning_structure.json",
    s30_planning_functions => "30_planning_functions.json",
    s31_planning_processes => "31_planning_processes.json",
    s32_planning_cashflow => "32_planning_cashflow.json",
    s33_planning_views => "33_planning_views.json",
    s34_client_rest => "34_client_rest.json",
    s35_sandbox_sharing => "35_sandbox_sharing.json",
    s36_tie_process_functions => "36_tie_process_functions.json",
    s37_tie_process_objects => "37_tie_process_objects.json",
    s38_tie_process_sources => "38_tie_process_sources.json",
    s39_tie_mdx_sets => "39_tie_mdx_sets.json",
    s40_tie_mdx_values => "40_tie_mdx_values.json",
    s41_tie_rules => "41_tie_rules.json",
    s42_tie_rest_dimensions => "42_tie_rest_dimensions.json",
    s43_tie_odata => "43_tie_odata.json",
    s44_tie_cells => "44_tie_cells.json",
    s45_tie_subsets_views => "45_tie_subsets_views.json",
    s46_tie_requests => "46_tie_requests.json",
    s47_tie_paths => "47_tie_paths.json",
    s48_tie_leaves => "48_tie_leaves.json",
    s49_tie_rule_hierarchies => "49_tie_rule_hierarchies.json",
}

/// Every scenario file has its tests: a file added to the folder without a
/// line above would be run by nothing.
#[test]
fn every_scenario_file_is_listed() {
    let mut files: Vec<String> = std::fs::read_dir(cases_dir())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".json"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no blackbox cases found");
    assert_eq!(files, SCENARIOS, "the scenarios! list in tests/blackbox.rs and the files of tests/blackbox differ");
}

/// Writes `target/blackbox-timings.json` and prints a summary. MDX requests
/// exercise most of the engine (consolidation, sparse storage, ...), so they
/// are reported separately.
fn report_timings(timings: &[Value]) {
    let micros = |t: &Value| t["micros"].as_u64().unwrap_or(0);
    let total: u64 = timings.iter().map(micros).sum();
    let mdx: Vec<&Value> = timings.iter().filter(|t| t["mdx"].as_bool() == Some(true)).collect();
    let mdx_total: u64 = mdx.iter().map(|t| micros(t)).sum();
    let mut slowest: Vec<&Value> = timings.iter().collect();
    slowest.sort_by_key(|t| std::cmp::Reverse(micros(t)));
    let summary = serde_json::json!({
        "build": if cfg!(debug_assertions) { "debug" } else { "release" },
        "steps": timings.len(),
        "total_micros": total,
        "mdx_steps": mdx.len(),
        "mdx_total_micros": mdx_total,
        "mdx_mean_micros": if mdx.is_empty() { 0 } else { mdx_total / mdx.len() as u64 },
        "slowest": slowest.iter().take(10).collect::<Vec<_>>(),
        "all": timings,
    });
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("target").join("blackbox-timings.json");
    let _ = std::fs::create_dir_all(out.parent().unwrap());
    let _ = std::fs::write(&out, serde_json::to_string_pretty(&summary).unwrap());
    eprintln!(
        "blackbox timing ({}): {} steps in {:.1} ms; {} MDX steps in {:.1} ms (mean {:.2} ms). Slowest: {}",
        summary["build"].as_str().unwrap_or(""),
        timings.len(),
        total as f64 / 1000.0,
        mdx.len(),
        mdx_total as f64 / 1000.0,
        summary["mdx_mean_micros"].as_u64().unwrap_or(0) as f64 / 1000.0,
        slowest
            .iter()
            .take(3)
            .map(|t| format!(
                "{} {} ({:.2} ms)",
                t["scenario"].as_str().unwrap_or(""),
                t["name"].as_str().unwrap_or(""),
                micros(t) as f64 / 1000.0
            ))
            .collect::<Vec<_>>()
            .join("; ")
    );
}
