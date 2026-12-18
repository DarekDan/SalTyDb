//! Many users at once over HTTP: the engine's concurrency measurements
//! (`saltydb-core/tests/concurrency_perf.rs`, whose model and users these
//! share) through the server: sign-in sessions, cellsets, cell updates,
//! process runs and sandboxes as each user, on threads doubling up to the
//! machine's own. Each client thread keeps one connection and a session
//! per user it plays; the clients run on the same machine as the server,
//! so the figures are the server's and its clients' together.
//!
//! Ignored (performance measurement):
//! `cargo test --release -p saltydb-server --test concurrency_perf -- --ignored --nocapture --test-threads=1`.
//! Sizes as for the engine's (`SALTYDB_CONC_SCALE`, `SALTYDB_CONC_USERS`,
//! `SALTYDB_CONC_SECONDS`, `SALTYDB_CONC_CONTROL_DBS`).

use saltydb_server::compat::SCHEMA_ALIAS;

/// The server binary's allocator.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::sync::Arc;
use std::time::Instant;

use saltydb_core::config::SyncMode;
use saltydb_core::{CellValue, CellWrite, Database, Op};
use saltydb_server::config::Config;
use saltydb_server::config::{DatabaseConfig, SecurityMode};
use saltydb_server::testkit::http;
use serde_json::{json, Value};

#[path = "../../saltydb-core/tests/concurrency/model.rs"]
mod model;
use model::*;

const PASSWORD: &str = "concurrent-pw";

/// A server of `count` databases of the model (`Conc0`, `Conc1`, ...),
/// with security; the databases' API roots.
fn start(dir: &std::path::Path, count: usize, s: &Sizes) -> Vec<String> {
    let names: Vec<String> = (0..count).map(|i| format!("Conc{i}")).collect();
    let databases = names
        .iter()
        .map(|n| {
            let mut d = DatabaseConfig::in_dir(n, dir.join(n));
            d.storage.sync_mode = SyncMode::Never;
            d.security.mode = SecurityMode::Basic;
            d.security.admin_password = PASSWORD.into();
            d
        })
        .collect();
    let config = Config { databases, ..Config::default() };
    let served = saltydb_server::testkit::serve(&config);
    let hash = saltydb_server::auth::hash_password(PASSWORD);
    let dbs: Vec<Arc<Database>> = names.iter().map(|n| served.registry.get(n).unwrap().clone()).collect();
    std::thread::scope(|sc| {
        for db in &dbs {
            let hash = &hash;
            sc.spawn(move || {
                fill(db, s, Some(hash));
                extras(db, s);
            });
        }
    });
    let origin = served.origin();
    // (The server lives as long as the test process.)
    std::mem::forget(served);
    names.iter().map(|n| format!("{origin}/{n}/api/v1")).collect()
}

/// What the server's clients use beyond the engine's model: each planner's
/// process (planners may run their own) and a sandbox per user.
fn extras(db: &Database, s: &Sizes) {
    let people = users(s);
    let mut ops = Vec::new();
    for u in &people {
        let mut p = saltydb_ti::Process::new(&format!("Plan{}", u.name));
        p.prolog = process_prolog(s, u);
        ops.push(Op::SetProcess { process: p });
        ops.push(Op::CreateSandbox { owner: u.name.clone(), name: "Plan".into() });
    }
    db.execute(ops).unwrap();
    db.execute(vec![Op::CreateCube {
        name: "}ProcessSecurity".into(),
        dimensions: vec!["}Processes".into(), "}Groups".into()],
    }])
    .unwrap();
    let model = db.model();
    let sec = model.cube("}ProcessSecurity").unwrap();
    let cells = people
        .iter()
        .map(|u| CellWrite {
            coords: model.resolve(sec, &[format!("Plan{}", u.name).as_str().into(), "Planners".into()]).unwrap(),
            value: CellValue::String("READ".into()),
        })
        .collect();
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "}ProcessSecurity".into(), cells }]).unwrap();
}

/// A client: one connection, a session per user it plays.
struct Client {
    agent: ureq::Agent,
    base: String,
}

impl Client {
    fn new(base: &str) -> Client {
        Client { agent: http::agent(), base: base.to_string() }
    }

    /// Signs `user` in; its session's cookie.
    fn sign_in(&self, user: &str) -> String {
        use base64::Engine;
        let auth = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{PASSWORD}")));
        let r = http::request(
            &self.agent,
            "GET",
            &format!("{}/ActiveSession", self.base),
            &[("Authorization", &auth)],
            None,
        )
        .unwrap();
        assert_eq!(r.status().as_u16(), 200, "{user} signs in");
        let cookie = r
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.starts_with(saltydb_server::auth::SESSION_COOKIE))
            .and_then(|v| v.split(';').next())
            .expect("a session cookie")
            .to_string();
        let _ = r.into_body().read_to_vec();
        cookie
    }

    /// A request in a session: the status and the answer.
    fn call(&self, cookie: &str, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let text = body.map(|b| b.to_string());
        let r = http::request(
            &self.agent,
            method,
            &format!("{}/{path}", self.base),
            &[("Cookie", cookie), ("Content-Type", "application/json")],
            text.as_deref().map(str::as_bytes),
        )
        .unwrap();
        let status = r.status().as_u16();
        let bytes = r.into_body().read_to_vec().unwrap_or_default();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// A query: the cells it gave.
    fn query(&self, cookie: &str, mdx: &str, sandbox: bool) -> usize {
        let path = if sandbox {
            "ExecuteMDX?$expand=Cells($select=Value)&!sandbox=Plan"
        } else {
            "ExecuteMDX?$expand=Cells($select=Value)"
        };
        let (s, v) = self.call(cookie, "POST", path, Some(&json!({ "MDX": mdx })));
        assert_eq!(s, 201, "{mdx}: {v}");
        v["Cells"].as_array().map_or(0, Vec::len)
    }

    /// Cells written, all with one value (`!sandbox=Plan` when `sandbox`).
    fn update(&self, cookie: &str, cube: &str, dims: &[&str], cells: &[&[String]], value: f64, sandbox: bool) {
        let tuples: Vec<Value> = cells
            .iter()
            .map(|at| {
                let tuple: Vec<String> = dims
                    .iter()
                    .zip(at.iter())
                    .map(|(d, e)| format!("Dimensions('{d}')/Hierarchies('{d}')/Elements('{e}')"))
                    .collect();
                json!({ "Tuple@odata.bind": tuple })
            })
            .collect();
        let path = format!("Cubes('{cube}')/{SCHEMA_ALIAS}.Update{}", if sandbox { "?!sandbox=Plan" } else { "" });
        let (s, v) = self.call(cookie, "POST", &path, Some(&json!({ "Cells": tuples, "Value": value })));
        assert_eq!(s, 204, "{path}: {v}");
    }
}

const SALES: [&str; 5] = ["Region", "Product", "Version", "Month", "SalesM"];

/// The role of thread `i` (as the engine's measurement).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Role {
    Reader,
    Writer,
    Sandbox,
    Process,
}

fn role(i: usize) -> Role {
    match i % 8 {
        3 => Role::Writer,
        6 => Role::Sandbox,
        7 => Role::Process,
        _ => Role::Reader,
    }
}

/// One client thread until `until`: `mixed` gives it its role, else it
/// reads.
fn client_thread(
    site: &Site,
    s: &Sizes,
    people: &[User],
    i: usize,
    threads: usize,
    until: Instant,
    mixed: bool,
) -> Tally {
    let client = Client::new(&site.base);
    let mine = played(i, threads, people.len());
    let sessions: Vec<&String> = mine.iter().map(|u| &site.sessions[*u]).collect();
    let texts: Vec<Vec<(&'static str, String)>> = mine.iter().map(|u| query_texts(&people[*u])).collect();
    let mut tally = Tally::default();
    let mut k = 0usize;
    let who = if mixed { role(i) } else { Role::Reader };
    // A planner (viewers may not write: the first planner from the
    // thread's first user on), and an administrator for the cells every writer writes.
    let pu = (i..i + people.len())
        .map(|u| u % people.len())
        .find(|u| people[*u].groups.iter().any(|g| g == "Planners"))
        .expect("a planner");
    let planner_session = site.sessions[pu].as_str();
    let planner_texts = query_texts(&people[pu]);
    match who {
        Role::Reader => {
            while Instant::now() < until {
                let at = k % mine.len();
                let (_, mdx) = &texts[at][(k / mine.len()) % texts[at].len()];
                let t = Instant::now();
                tally.cells += client.query(sessions[at], mdx, false) as u64;
                tally.latencies.push(t.elapsed().as_micros().min(u32::MAX as u128) as u32);
                tally.reads += 1;
                k += 1;
            }
        }
        Role::Writer => {
            let me = &people[pu];
            let admin = &site.admin;
            let w = slices(s, me);
            while Instant::now() < until {
                let value = (k % 97 + 1) as f64;
                match k % 5 {
                    0 | 1 => client.update(planner_session, "Sales", &SALES, &[&w.own[k % w.own.len()]], value, false),
                    2 => {
                        let cells: Vec<&[String]> = w.batch.iter().map(|a| &a[..]).collect();
                        client.update(planner_session, "Sales", &SALES, &cells, value, false);
                        tally.cells += cells.len() as u64 - 1;
                    }
                    3 => client.update(admin, "Sales", &SALES, &[&w.hot], value, false),
                    _ => {
                        client.update(admin, "Pool", &["Version", "Month", "PoolM"], &[&w.pool], 1000.0 + value, false)
                    }
                }
                tally.cells += 1;
                tally.writes += 1;
                k += 1;
            }
        }
        Role::Sandbox => {
            let me = &people[pu];
            let w = slices(s, me);
            let mdx = &planner_texts[0].1;
            while Instant::now() < until {
                client.update(
                    planner_session,
                    "Sales",
                    &SALES,
                    &[&w.own[k % w.own.len()]],
                    (k % 89) as f64 + 1.0,
                    true,
                );
                tally.writes += 1;
                let t = Instant::now();
                tally.cells += client.query(planner_session, mdx, true) as u64;
                tally.latencies.push(t.elapsed().as_micros().min(u32::MAX as u128) as u32);
                tally.reads += 1;
                k += 1;
            }
        }
        Role::Process => {
            let me = &people[pu];
            let path = format!("Processes('Plan{}')/{SCHEMA_ALIAS}.ExecuteWithReturn", me.name);
            while Instant::now() < until {
                let (st, v) = client.call(planner_session, "POST", &path, Some(&json!({})));
                assert_eq!((st, &v["ProcessExecuteStatusCode"]), (201, &json!("CompletedSuccessfully")), "{v}");
                tally.writes += 1;
            }
        }
    }
    tally
}

/// Each user's queries once, as that user (what is kept after it is what
/// the measured readers find).
fn settle(base: &str, people: &[User]) -> Site {
    let client = Client::new(base);
    let mut sessions = Vec::new();
    for u in people {
        let cookie = client.sign_in(&u.name);
        for (_, mdx) in query_texts(u) {
            client.query(&cookie, &mdx, false);
        }
        sessions.push(cookie);
    }
    let admin = sessions[people.iter().position(|u| u.admin).expect("an administrator")].clone();
    Site { base: base.to_string(), sessions, admin }
}

/// `settle` for every database, side by side.
fn settle_all(bases: &[String], people: &[User]) -> Vec<Site> {
    std::thread::scope(|sc| {
        let handles: Vec<_> = bases.iter().map(|b| sc.spawn(move || settle(b, people))).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

/// A database of the server and a session of each user in it (signed in
/// before anything is measured: a sign-in checks a password hash).
struct Site {
    base: String,
    sessions: Vec<String>,
    admin: String,
}

/// Secured readers over HTTP: every user's queries as that user, on one
/// database and on a database per thread (the same server), on client
/// threads doubling up to the machine's.
#[test]
#[ignore = "performance measurement"]
fn http_secured_readers() {
    let s = sizes();
    let dir = tempfile::tempdir().unwrap();
    let counts = thread_counts();
    let most = *counts.last().unwrap();
    let control = most.min(env_or("SALTYDB_CONC_CONTROL_DBS", 64usize)).max(1);
    let people = users(&s);
    let bases = start(dir.path(), control + 1, &s);
    let sites = settle_all(&bases, &people);
    let (shared, separate) = sites.split_first().unwrap();
    for (what, roots) in [
        ("http secured readers, one database", std::slice::from_ref(shared)),
        ("http secured readers, a database per thread", separate),
    ] {
        let mut one = 0.0;
        for &threads in &counts {
            let (mut tally, took) = measure(
                threads,
                s.seconds,
                |t| t.reads,
                |i, until| client_thread(&roots[i % roots.len()], &s, &people, i, threads, until, false),
            );
            let rate = tally.reads as f64 / took;
            if threads == 1 {
                one = rate;
            }
            println!(
                "{what}, {threads} threads: {rate:.0} reads/s ({:.1}x one); latency {}",
                rate / one,
                percentiles(&mut tally.latencies)
            );
        }
    }
}

/// Readers beside writers over HTTP: the engine's mixed workload (of
/// every eight client threads one writes cells, one plans in a sandbox,
/// one runs a process, the others read) on one database and on a database
/// per thread; the readers' request times while the others write.
#[test]
#[ignore = "performance measurement"]
fn http_readers_beside_writers() {
    let s = sizes();
    let dir = tempfile::tempdir().unwrap();
    let counts = thread_counts();
    let most = *counts.last().unwrap();
    let control = most.min(env_or("SALTYDB_CONC_CONTROL_DBS", 64usize)).max(1);
    let people = users(&s);
    let bases = start(dir.path(), control + 1, &s);
    let sites = settle_all(&bases, &people);
    let (shared, separate) = sites.split_first().unwrap();
    for (what, roots) in
        [("http mixed, one database", std::slice::from_ref(shared)), ("http mixed, a database per thread", separate)]
    {
        let mut one = 0.0;
        for &threads in &counts {
            let (mut tally, took) = measure(
                threads,
                s.seconds,
                |t| t.reads,
                |i, until| client_thread(&roots[i % roots.len()], &s, &people, i, threads, until, true),
            );
            let reads = tally.reads as f64 / took;
            if threads == 1 {
                one = reads;
            }
            let readers = (0..threads).filter(|i| role(*i) == Role::Reader).count();
            println!(
                "{what}, {threads} threads ({readers} readers): {reads:.0} reads/s ({:.1}x one), {:.0} writes/s; reader latency {}",
                reads / one,
                tally.writes as f64 / took,
                percentiles(&mut tally.latencies)
            );
        }
    }
}
