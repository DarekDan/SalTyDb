//! HTTP layer: multi-database routing, `$batch` and asynchronous requests.
//!
//! * `/{Database}/api/v1/...` addresses a named database.
//! * `/api/v1/...` addresses the default database (the reference server client compatibility).
//! * `Prefer: respond-async` runs any request in the background: the reply is
//!   `202 Accepted` with `Location: _async('<id>')`. `GET _async('<id>')`
//!   answers `202` while the request runs and then `200` with the original
//!   response embedded as `application/http`, exactly like the reference server.
//!   `DELETE _async('<id>')` discards a result (later reads get `410 Gone`).

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::Config;
use axum::body::Body as AxumBody;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Request, Response, StatusCode};
use axum::Router;
use indexmap::IndexMap;
use parking_lot::Mutex;
use saltydb_core::{Database, NameKey};

use crate::odata::{parse_segment, percent_decode, Key};
use crate::rest::{self, Reply};

/// A hosted database plus its asynchronous request results.
pub struct Hosted {
    pub db: Arc<Database>,
    sessions: Arc<crate::auth::Sessions>,
    jwks: crate::auth::Jwks,
    jobs: AsyncJobs,
    cellsets: Arc<crate::cellset::CellsetStore>,
    error_logs: Arc<crate::process::ErrorLogs>,
    debug_sessions: Arc<crate::debug::DebugSessions>,
    session_subsets: Arc<crate::session_subsets::SessionSubsets>,
    /// Absolute path prefixes that address this database (for `$batch`).
    service_roots: Vec<String>,
}

/// Keeps what the caches of every cube of the server's databases hold
/// together within `budget` bytes (`Server.CacheMemoryMb`): every two
/// seconds the cache clock moves on and, past the budget, cubes give their
/// caches up in `eviction_order` until nine tenths of it are left (memory
/// audit 1, 2, 8: each cache was bounded per cube by entries, none across
/// cubes). Runs while the databases do.
/// The memory the rule engine keeps its sets of non-zero cells and of
/// single statements in, for databases holding `stored` cells between
/// them: room for an address of each (16 bytes, 8 for the statements'), at
/// least 64 MB and 32 MB. A fixed 256 MB and 128 MB held a small model to
/// twice the reference server's memory (a loan book of 527 MB against
/// 256 MB, 120 MB of it these sets) and a large one to sets listed again
/// and again.
pub(crate) fn rule_set_budgets(stored: usize) -> (usize, usize) {
    (stored.saturating_mul(16).max(64 << 20), stored.saturating_mul(8).max(32 << 20))
}

/// The memory the rule leaves consolidations worked out are kept in, for
/// databases holding `stored` cells between them, under a cache budget of
/// `cache_memory` bytes (`Server.CacheMemoryMb`; 0: none): 32 bytes for each
/// stored cell (a kept leaf takes 24), at least 64 MB, and at most a
/// quarter of the cache budget where there is one.
pub(crate) fn rule_leaf_budget(stored: usize, cache_memory: usize) -> usize {
    let budget = stored.saturating_mul(32).max(64 << 20);
    match cache_memory {
        0 => budget,
        all => budget.min(all / 4),
    }
}

/// The rule leaves' budget in bytes: `Server.RuleLeafCacheMb` where it is
/// set (0: nothing is kept), else `rule_leaf_budget`.
pub(crate) fn rule_leaf_bytes(setting_mb: Option<usize>, stored: usize, cache_memory: usize) -> usize {
    setting_mb.map_or_else(|| rule_leaf_budget(stored, cache_memory), |mb| mb.saturating_mul(1 << 20))
}

/// How often the budgets that follow the databases are worked out again.
const BUDGETS_EVERY: Duration = Duration::from_secs(10);

/// Sets the rule engine's budgets: those given in MB as they are, the
/// others from what the databases hold (`rule_set_budgets`), now and every
/// `BUDGETS_EVERY` after (a load makes a model larger; counting the cells
/// of every cube is a length read each).
fn follow_databases(registry: &Registry, server: &crate::config::ServerConfig) {
    use saltydb_core::rules::tuning::{KEPT_LEAVES_BYTES, NZ_CACHE_BYTES, STATEMENT_SETS_BYTES};
    use std::sync::atomic::Ordering::Relaxed;
    let (sets_mb, statements_mb) = (server.rule_set_cache_mb, server.statement_set_cache_mb);
    let (leaves_mb, cache_memory) = (server.rule_leaf_cache_mb, server.cache_memory_mb << 20);
    let fixed = |mb: Option<usize>| mb.map(|mb| mb.max(1) << 20);
    let apply = move |stored: usize| {
        let (sets, statements) = rule_set_budgets(stored);
        NZ_CACHE_BYTES.store(fixed(sets_mb).unwrap_or(sets), Relaxed);
        STATEMENT_SETS_BYTES.store(fixed(statements_mb).unwrap_or(statements), Relaxed);
        KEPT_LEAVES_BYTES.store(rule_leaf_bytes(leaves_mb, stored, cache_memory), Relaxed);
    };
    let databases: Vec<std::sync::Weak<Database>> = registry.databases().map(Arc::downgrade).collect();
    let stored = move || -> Option<usize> {
        let live: Vec<Arc<Database>> = databases.iter().filter_map(std::sync::Weak::upgrade).collect();
        (!live.is_empty()).then(|| {
            live.iter()
                .flat_map(|db| db.model().cubes().cloned().collect::<Vec<_>>())
                .map(|c| {
                    let (numbers, texts) = c.stored_cells();
                    numbers + texts
                })
                .sum()
        })
    };
    apply(stored().unwrap_or(0));
    if sets_mb.is_some() && statements_mb.is_some() && leaves_mb.is_some() {
        return;
    }
    let started = std::thread::Builder::new().name("saltydb-rule-budgets".into()).spawn(move || loop {
        std::thread::sleep(BUDGETS_EVERY);
        match stored() {
            Some(n) => apply(n),
            None => return,
        }
    });
    if let Err(e) = started {
        tracing::warn!(error = %e, "no thread to follow the databases with the rule engine's budgets");
    }
}

/// The order cubes give their caches up in: by what each byte of them took
/// to work out (`Cube::kept_cost`), divided by how many ticks of the cache
/// clock ago they were last used (one more), least first. Of two cubes
/// last used together, the one whose caches cost less a byte goes first
/// (totals that took seconds stay over slices of stored cells that took
/// milliseconds); one used longest ago goes first among those that cost
/// alike. (Cubes went by when they were used alone: a large, cheap cache
/// used a moment later pushed out totals that took a minute.) Each entry is
/// (tick last used, bytes held, cost); gives indexes into `cubes`, of
/// those that hold something.
fn eviction_order(now: u64, cubes: &[(u64, usize, Duration)]) -> Vec<usize> {
    let worth = |&(used, bytes, cost): &(u64, usize, Duration)| {
        let age = now.saturating_sub(used) as f64 + 1.0;
        cost.as_nanos() as f64 / bytes.max(1) as f64 / age
    };
    let mut order: Vec<usize> = (0..cubes.len()).filter(|&i| cubes[i].1 > 0).collect();
    order.sort_by(|&a, &b| worth(&cubes[a]).total_cmp(&worth(&cubes[b])).then(cubes[a].0.cmp(&cubes[b].0)));
    order
}

fn keep_caches_within(registry: &Registry, budget: usize) {
    saltydb_core::cube::set_cache_budget(budget);
    if budget == 0 {
        return;
    }
    let databases: Vec<std::sync::Weak<Database>> = registry.databases().map(Arc::downgrade).collect();
    let started = std::thread::Builder::new().name("saltydb-caches".into()).spawn(move || loop {
        std::thread::sleep(Duration::from_secs(2));
        let now = saltydb_core::cube::tick_caches();
        let live: Vec<Arc<Database>> = databases.iter().filter_map(std::sync::Weak::upgrade).collect();
        if live.is_empty() {
            return;
        }
        let cubes: Vec<Arc<saltydb_core::Cube>> =
            live.iter().flat_map(|db| db.model().cubes().cloned().collect::<Vec<_>>()).collect();
        let held: Vec<(u64, usize, Duration)> =
            cubes.iter().map(|c| (c.kept_used(), c.kept_bytes(), c.kept_cost())).collect();
        let mut total: usize = held.iter().map(|(_, b, _)| b).sum();
        if total <= budget {
            continue;
        }
        let target = budget / 10 * 9;
        let mut dropped = 0;
        for i in eviction_order(now, &held) {
            if total <= target {
                break;
            }
            cubes[i].drop_kept();
            total = total.saturating_sub(held[i].1);
            dropped += 1;
        }
        tracing::debug!(cubes = dropped, held_mb = total >> 20, "caches past Server.CacheMemoryMb let go");
    });
    if let Err(e) = started {
        tracing::warn!(error = %e, "no thread to keep the caches within Server.CacheMemoryMb");
    }
}

pub struct Registry {
    databases: IndexMap<NameKey, Arc<Hosted>>,
    /// Cluster membership (multi-node deployments).
    cluster: Option<Arc<crate::cluster::Cluster>>,
    default: NameKey,
    max_request_bytes: usize,
    max_upload_bytes: usize,
    /// A body that stops arriving for this long ends its request.
    body_idle: Option<Duration>,
    /// The server speaks HTTPS: its cookies are for HTTPS only.
    secure_cookies: bool,
    /// Origins other than the server's own whose pages may change things.
    allowed_origins: Vec<String>,
    /// `Server.TrustedProxies`.
    trusted_proxies: Vec<Network>,
    /// `Server.CompressResponses`.
    compress_responses: bool,
    /// Brotli's quality (`Server.BrotliQuality`).
    brotli_quality: u32,
    /// The port the server is configured to listen on.
    http_port: u16,
    max_batch_requests: usize,
    /// Most threads the reads of a batch run on, as it is now.
    batch_readers: Arc<std::sync::atomic::AtomicUsize>,
    /// The configuration file as read at start (`StaticConfiguration`).
    config: Arc<Config>,
    /// Running requests and chores (`Threads`).
    threads: Arc<crate::threads::Threads>,
    /// Set when the server stops: no chore is started after it.
    stopping: Arc<std::sync::atomic::AtomicBool>,
    /// Reads first under load.
    pub(crate) admission: Arc<crate::admission::Admission>,
    /// The request threads requests that change data may hold at once:
    /// three quarters of them. A write holds its thread while it waits (for
    /// its turn, a lock, the disk, a majority); with every thread held so,
    /// reads and logins waited behind the waiting writes (architecture A9).
    /// A write beyond these waits here, with no thread.
    pub(crate) write_threads: Arc<tokio::sync::Semaphore>,
    /// Requests each user runs at once (`Server.MaxRequestsPerUser`).
    users: Arc<UserLines>,
    /// What each user's request bodies hold together
    /// (`Server.UserRequestBodiesMemoryMb`).
    bodies: Arc<bodies::BodyBudget>,
}

impl Registry {
    /// Opens (and recovers) every configured database.
    pub fn open(config: &Config) -> saltydb_core::Result<Registry> {
        config.validate()?;
        let default_name = config.server.default_database.clone().unwrap_or_else(|| config.databases[0].name.clone());
        let default = NameKey::new(&default_name);
        let mut databases = IndexMap::new();
        let cluster = config.cluster.clone().map(crate::cluster::Cluster::new);
        let threads = Arc::new(crate::threads::Threads::default());
        let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
        for dbc in &config.databases {
            let mut dbc = dbc.clone();
            if let Some(c) = &cluster {
                // Every database is spread over the cluster's shards.
                let cc = c.config();
                dbc.sharding.shards = cc.shard_count();
                dbc.sharding.role = Some(saltydb_core::ClusterRole {
                    node: cc.raft_id(&cc.node_id).unwrap_or(1),
                    local_shards: cc.local_shards(),
                    catalog: cc.is_catalog(),
                    follower_reads: cc.follower_reads,
                });
            }
            // (Unsecured, every request is the administrator's: no
            // user's share to keep, as for the bodies of requests.)
            let mut engine = dbc.engine();
            if dbc.security.mode != crate::config::SecurityMode::None {
                engine.max_sandbox_cells_per_user = config.server.max_sandbox_cells_per_user;
            }
            let db = Database::open(engine)?;
            // (A start is in the audit log, as a change of the configuration
            // is: the settings are read at a start. Regulatory R15.)
            db.audit_event("", "Server", &dbc.name, format!("Started (version {})", env!("CARGO_PKG_VERSION")));
            if let Some(c) = &cluster {
                db.set_remote(c.clone());
            }
            let mut roots = vec![format!("/{}/api/v1/", dbc.name)];
            if NameKey::new(&dbc.name) == default {
                roots.push("/api/v1/".to_string());
            }
            let jobs = AsyncJobs::new(
                Duration::from_secs(config.server.async_result_retention_seconds),
                config.server.max_async_jobs,
                config.server.async_result_memory_mb << 20,
            );
            let cellsets = Arc::new(crate::cellset::CellsetStore::new(
                Duration::from_secs(config.server.cellset_retention_seconds),
                config.server.max_cellsets,
                config.server.cellset_memory_mb << 20,
            ));
            let sessions = Arc::new(
                crate::auth::Sessions::new(dbc.security.session_timeout_minutes)
                    .with_lifetime(dbc.security.session_max_hours),
            );
            let error_logs =
                Arc::new(crate::process::ErrorLogs::new(dbc.processes.max_error_logs).listing_in(threads.clone()));
            crate::chore::spawn_scheduler(Arc::downgrade(&db), error_logs.clone(), threads.clone(), stopping.clone());
            databases.insert(
                NameKey::new(&dbc.name),
                Arc::new(Hosted {
                    db,
                    sessions,
                    jwks: crate::auth::Jwks::default(),
                    jobs,
                    cellsets,
                    error_logs,
                    debug_sessions: Default::default(),
                    session_subsets: Default::default(),
                    service_roots: roots,
                }),
            );
        }
        Ok(Registry {
            databases,
            cluster,
            default,
            max_request_bytes: config.server.max_request_bytes,
            max_upload_bytes: config.server.max_upload_bytes,
            body_idle: Some(config.server.request_body_idle_seconds).filter(|s| *s > 0).map(Duration::from_secs),
            secure_cookies: config.server.tls.is_some(),
            allowed_origins: config
                .server
                .allowed_origins
                .iter()
                .map(|o| o.trim().trim_end_matches('/').to_ascii_lowercase())
                .collect(),
            trusted_proxies: config.server.trusted_proxies.iter().filter_map(|p| Network::parse(p)).collect(),
            compress_responses: config.server.compress_responses,
            brotli_quality: config.server.brotli_quality.min(11),
            http_port: config.server.port,
            max_batch_requests: config.server.max_batch_requests,
            batch_readers: Arc::new(std::sync::atomic::AtomicUsize::new(
                config.server.batch_parallel_reads.clamp(1, crate::batch::MAX_READERS),
            )),
            config: Arc::new(config.clone()),
            threads,
            stopping,
            admission: Arc::new(crate::admission::Admission::new(config.server.read_priority)),
            write_threads: Arc::new(tokio::sync::Semaphore::new(write_threads(config.server.request_threads))),
            users: Arc::new(UserLines::new(config.server.max_requests_per_user)),
            bodies: Arc::new(bodies::BodyBudget::new(
                config.server.user_request_bodies_memory_mb,
                config.server.max_request_bytes,
            )),
        })
        .inspect(|registry| {
            follow_databases(registry, &config.server);
            saltydb_core::mdx::query_memory()
                .set_limits(config.server.query_memory_mb << 20, config.server.queries_memory_mb << 20);
            saltydb_core::mdx::query_memory().set_user_limit(config.server.user_queries_memory_mb << 20);
            keep_caches_within(registry, config.server.cache_memory_mb << 20)
        })
    }

    pub fn get(&self, name: &str) -> Option<&Arc<Database>> {
        self.databases.get(&NameKey::new(name)).map(|h| &h.db)
    }

    /// Moves back when every session's user last gave their credentials, by
    /// `by` (a test of `Security.ReauthMinutes` that does not wait).
    #[cfg(feature = "test-support")]
    pub fn age_sign_ins(&self, by: Duration) {
        for hosted in self.databases.values() {
            hosted.sessions.age_proofs(by);
        }
    }

    pub fn default_db(&self) -> &Arc<Database> {
        &self.databases[&self.default].db
    }

    pub fn databases(&self) -> impl Iterator<Item = &Arc<Database>> {
        self.databases.values().map(|h| &h.db)
    }

    /// What a fault report says of the server (see `reports::Context`):
    /// its databases and, when asked for, the requests and chores running
    /// (who, what, for how long).
    pub fn report_context(&self, requests: bool) -> serde_json::Value {
        let databases: Vec<serde_json::Value> = self
            .databases()
            .map(|db| serde_json::json!({ "Name": db.name(), "LastTransaction": db.last_lsn() }))
            .collect();
        let running: Vec<serde_json::Value> = if requests {
            self.threads
                .list()
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "Id": t.id,
                        "Kind": t.kind,
                        "User": t.name,
                        "Function": t.function,
                        "Seconds": t.started.elapsed().as_secs(),
                        // (Names the work in a deadlock's cycle.)
                        "Work": t.token.id(),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        serde_json::json!({ "Databases": databases, "Running": running })
    }

    /// Runs each database's `Processes.StartupChores`, one after another,
    /// as an administrator (before the server takes requests).
    pub fn run_startup_chores(&self) {
        for h in self.databases.values() {
            for name in &h.db.config().processes.startup_chores {
                let chore = match h.db.model().chore(name) {
                    Ok(c) => c.clone(),
                    Err(_) => {
                        tracing::warn!(database = h.db.name(), chore = %name, "startup chore not found");
                        continue;
                    }
                };
                tracing::info!(database = h.db.name(), chore = %name, "running startup chore");
                match crate::chore::run_as_admin(&h.db, &h.error_logs, &chore) {
                    Ok(false) => {}
                    Ok(true) => {
                        tracing::warn!(database = h.db.name(), chore = %name, "startup chore had a failed task")
                    }
                    Err(e) => {
                        tracing::error!(database = h.db.name(), chore = %name, status = e.status, "startup chore failed")
                    }
                }
            }
        }
    }

    /// Starts the cluster peer protocol (no-op without a `Cluster` section).
    pub fn start_cluster(self: &Arc<Self>) -> saltydb_core::Result<()> {
        match &self.cluster {
            Some(c) => crate::cluster::start(self, c),
            None => Ok(()),
        }
    }

    pub fn cluster(&self) -> Option<&Arc<crate::cluster::Cluster>> {
        self.cluster.as_ref()
    }

    /// What the bodies of every user's requests hold together
    /// (`Server.UserRequestBodiesMemoryMb`), in bytes: see `testkit`.
    #[cfg(feature = "test-support")]
    pub(crate) fn request_bodies_held(&self) -> usize {
        self.bodies.held_total()
    }

    /// Cancels everything listed as running (requests, processes, chores):
    /// a stopping server has waited for them long enough.
    pub fn cancel_running(&self) {
        for work in self.threads.list() {
            work.token.cancel();
        }
    }

    /// Stops the server's databases: no chore starts any more, the work
    /// still running (chores, processes `RunProcess` started, requests
    /// answered later) is waited for, and then the databases are shut
    /// down. (Work that went on committed after the final sync of the log:
    /// with a sync mode other than `Always` that was lost, and a chore that
    /// started then ran against a database being closed. Robustness D2.)
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.join_running(Duration::from_secs(self.config.server.shutdown_seconds));
        if let Some(c) = &self.cluster {
            c.stop();
        }
        for h in self.databases.values() {
            if let Err(e) = h.db.shutdown() {
                tracing::error!(database = h.db.name(), error = %e, "shutdown failed");
            }
        }
    }

    /// Waits for the work running to end: for `wait` (zero: for as long as
    /// it takes), then it is cancelled and given a moment more.
    fn join_running(&self, wait: Duration) {
        let busy = || !self.threads.list().is_empty() || self.databases.values().any(|h| h.jobs.working());
        let ended_within = |within: Option<Duration>| {
            let end = within.map(|w| Instant::now() + w);
            while busy() {
                if end.is_some_and(|e| Instant::now() >= e) {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            true
        };
        if ended_within((!wait.is_zero()).then_some(wait)) {
            return;
        }
        tracing::warn!(
            seconds = wait.as_secs(),
            "work is still running after the time a stopping server waits: it is cancelled"
        );
        self.cancel_running();
        if !ended_within(Some(Duration::from_secs(5))) {
            tracing::warn!("work did not end when cancelled: the databases are shut down without it");
        }
    }

    fn hosted(&self, name: &str) -> Option<&Arc<Hosted>> {
        self.databases.get(&NameKey::new(name))
    }
}

pub fn router(registry: Arc<Registry>) -> Router {
    Router::new().fallback(handle).with_state(registry)
}

/// Splits `/Plan/api/v1/Cubes` into (database, resource path).
fn route<'a>(registry: &'a Registry, path: &'a str) -> Option<(&'a Arc<Hosted>, &'a str)> {
    let trimmed = path.trim_start_matches('/');
    if let Some(rest) = strip_api(trimmed) {
        return Some((&registry.databases[&registry.default], rest));
    }
    let (db, rest) = trimmed.split_once('/')?;
    let rest = strip_api(rest)?;
    Some((registry.hosted(db)?, rest))
}

fn strip_api(p: &str) -> Option<&str> {
    let lower = p.get(..6)?.to_ascii_lowercase();
    if lower != "api/v1" {
        return None;
    }
    let rest = &p[6..];
    if rest.is_empty() || rest.starts_with('/') {
        Some(rest)
    } else {
        None
    }
}

/// How an `_async` result is wanted: `None` as the embedded HTTP message
/// (the default), `Some(plain)` when `Accept` asks for `application/json`:
/// then the finished request's own response is the answer, and `plain`
/// (`odata.metadata=none`) leaves the entity tags out of it.
fn json_accepted(headers: &HeaderMap) -> Option<bool> {
    let mut wanted = None;
    for value in headers.get_all(header::ACCEPT).iter().filter_map(|v| v.to_str().ok()) {
        for range in value.split(',') {
            let mut parts = range.split(';').map(|p| p.trim().to_ascii_lowercase());
            if parts.next().as_deref() != Some("application/json") {
                continue;
            }
            let plain = parts.any(|p| p.replace(' ', "") == "odata.metadata=none");
            wanted = Some(wanted.unwrap_or(false) || plain);
        }
    }
    wanted
}

/// A header's values as one list.
fn joined(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    let values: Vec<&str> = headers.get_all(name).iter().filter_map(|v| v.to_str().ok()).collect();
    (!values.is_empty()).then(|| values.join(", "))
}

/// `Prefer: saltydb.batch=serial` (the requests of this batch one after
/// another) or `saltydb.batch=parallel`.
fn prefers_batch(headers: &HeaderMap) -> Option<bool> {
    preferences(headers).find_map(|p| match p.to_ascii_lowercase().replace(' ', "").as_str() {
        "saltydb.batch=serial" => Some(false),
        "saltydb.batch=parallel" => Some(true),
        _ => None,
    })
}

fn prefers_async(headers: &HeaderMap) -> bool {
    preferences(headers).any(|p| p.eq_ignore_ascii_case("respond-async"))
}

/// The preferences a request states (`Prefer`), one by one.
fn preferences(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers.get_all("prefer").iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).map(str::trim)
}

/// Everything needed to execute a request, detached from the HTTP layer so
/// it can run synchronously or as an async job.
struct Work {
    hosted: Arc<Hosted>,
    registry: Arc<Registry>,
    method: String,
    resource: String,
    query: Option<String>,
    content_type: Option<String>,
    body: axum::body::Bytes,
    /// A document's content, received into a file (see `contents::upload_file`).
    upload: Option<Upload>,
    /// The body's share of what its user's bodies may hold together, kept
    /// for as long as the request is (see `bodies`).
    _held: bodies::BodyHold,
    max_batch: usize,
    batch_parallel: Option<bool>,
    identity: crate::auth::Identity,
    session: Option<String>,
    conditions: rest::Conditions,
}

impl Work {
    fn services(&self) -> rest::Services {
        let registry = self.registry.clone();
        rest::Services {
            database: self.hosted.db.name().to_string(),
            cellsets: self.hosted.cellsets.clone(),
            resolve: Arc::new(move |name: &str| registry.get(name).cloned()),
            mdx: saltydb_core::mdx::MdxOptions {
                strict_names: self.hosted.db.config().engine.mdx_strict_names,
                conceal_unknown_members: crate::config::security(&self.hosted.db).hide_unknown_members,
                max_cells: self.registry.config.server.max_cellset_cells,
                ..Default::default()
            },
            cluster: self.registry.cluster.clone(),
            identity: self.identity.clone(),
            sessions: Some(self.hosted.sessions.clone()),
            session: self.session.clone(),
            error_logs: self.hosted.error_logs.clone(),
            debug_sessions: self.hosted.debug_sessions.clone(),
            session_subsets: self.hosted.session_subsets.clone(),
            threads: self.registry.threads.clone(),
            http_port: self.registry.http_port,
            secure: self.registry.secure_cookies,
            batch_readers: self.registry.batch_readers.clone(),
            config: self.registry.config.clone(),
            batch_parallel: self.batch_parallel,
        }
    }

    fn run(self) -> Reply {
        // Listed in `Threads` while it runs; cancellation reaches the work
        // through this thread's token.
        let session = self.session.as_deref().and_then(|s| self.hosted.sessions.number(s));
        let function = format!("{} /api/v1/{}", self.method, self.resource.trim_start_matches('/'));
        let registration =
            self.registry.threads.register(self.hosted.db.name(), "User", &self.identity.user, function, session);
        let previous = saltydb_core::cancel::install(Some(registration.info.token.clone()));
        // (One user's requests beyond their share wait here, before they
        // take a core or memory.)
        let users = self.registry.users.clone();
        let secured = crate::config::security(&self.hosted.db).mode != crate::config::SecurityMode::None;
        let _turn = secured.then(|| users.enter(self.hosted.db.name(), &self.identity.user));
        // (What one user's queries hold together is bounded too: the
        // token, which every thread of the request takes, says whose.)
        if secured {
            registration.info.token.set_owner(&format!("{}/{}", self.hosted.db.name(), self.identity.user));
        }
        let admission = self.registry.admission.clone();
        let _permit = admission.enter_as(crate::admission::kind(&self.method, &self.resource, self.body.len()));
        let (threads, user) = (self.registry.threads.clone(), self.identity.user.clone());
        let database = self.hosted.db.name().to_string();
        let mut reply = self.run_registered();
        saltydb_core::cancel::install(previous);
        // A streamed body is written after this, on a thread of its own:
        // listed in `Threads` while it is, and ended by a cancellation
        // (architecture A4).
        if let crate::rest::Body::Stream(f) = &reply.body {
            let f = f.clone();
            let writing = format!("{} (response)", registration.info.function);
            reply.body = crate::rest::Body::Stream(Arc::new(move |w| {
                let registration = threads.register(&database, "User", &user, writing.clone(), session);
                let token = registration.info.token.clone();
                let previous = saltydb_core::cancel::install(Some(token.clone()));
                let result = f(&mut Cancellable { inner: w, token });
                saltydb_core::cancel::install(previous);
                result
            }));
        }
        reply
    }

    fn run_registered(self) -> Reply {
        // A database with a damaged run file answers nothing: its cells
        // are not what was stored (robustness X8).
        if let Some(reason) = self.hosted.db.damage() {
            return Reply::error(
                500,
                "500",
                format!("The database '{}' is not served: {reason}", self.hosted.db.name()),
            );
        }
        let svc = self.services();
        if self.resource.trim_matches('/').eq_ignore_ascii_case("$batch") {
            if self.method != "POST" {
                return Reply::error(405, "278", format!("{} not allowed on $batch.", self.method));
            }
            return crate::batch::execute(
                &self.hosted.db,
                &svc,
                self.content_type.as_deref(),
                &self.body,
                &self.hosted.service_roots,
                self.max_batch,
            );
        }
        let mut db = self.hosted.db.clone();
        rest::dispatch(
            &mut db,
            &svc,
            &rest::Request {
                method: &self.method,
                path: &self.resource,
                query: self.query.as_deref(),
                body: &self.body,
                upload: self.upload.as_ref().map(|u| u.0.as_path()),
                conditions: self.conditions.clone(),
            },
        )
    }
}

/// Whether a request that changes something comes from a page of another
/// site: it names an `Origin` that is neither the address it was sent to
/// (`Host`) nor one the configuration allows. Programs send no `Origin`;
/// browsers send one with every request that is not a plain read.
fn cross_site(method: &str, headers: &HeaderMap, allowed: &[String]) -> bool {
    if matches!(method, "GET" | "HEAD" | "OPTIONS") {
        return false;
    }
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else { return false };
    let origin = origin.trim().trim_end_matches('/').to_ascii_lowercase();
    if allowed.contains(&origin) {
        return false;
    }
    // (`null`, a page without an origin of its own, is no site of ours.)
    let Some((_, authority)) = origin.split_once("://") else { return true };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default().trim().to_ascii_lowercase();
    // (A default port is left out by one and written by the other.)
    let bare = |a: &str| a.trim_end_matches(":80").trim_end_matches(":443").to_string();
    host.is_empty() || bare(authority) != bare(&host)
}

/// Answers a request. Over HTTPS every answer says to come back over HTTPS
/// only, for a year (`Strict-Transport-Security`: a browser that was sent
/// to the server in the clear once is not sent there in the clear again).
async fn handle(state: State<Arc<Registry>>, req: Request<AxumBody>) -> Response<AxumBody> {
    let secure = state.0.secure_cookies;
    let mut response = handle_request(state, req).await;
    if secure {
        response.headers_mut().insert(header::STRICT_TRANSPORT_SECURITY, HeaderValue::from_static("max-age=31536000"));
    }
    response
}

async fn handle_request(State(registry): State<Arc<Registry>>, req: Request<AxumBody>) -> Response<AxumBody> {
    let started = Instant::now();
    let method = req.method().as_str().to_string();
    let raw_path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let headers = req.headers().clone();
    let peer = req.extensions().get::<axum::extract::ConnectInfo<crate::tls::Peer>>().map(|c| c.0 .0.ip());
    let peer = peer.map(|p| client_address(p, &headers, &registry.trusted_proxies));
    let mut access = Access { started, user: String::new(), client: peer };
    let coding = if registry.compress_responses { response_coding(&headers, registry.brotli_quality) } else { None };
    // The sandbox header names the sandbox as `!sandbox=<name>` does.
    let query = match headers.get(crate::compat::SANDBOX_HEADER).and_then(|v| v.to_str().ok()) {
        Some(name) if !query.as_deref().is_some_and(|q| q.split('&').any(|p| p.starts_with("!sandbox="))) => {
            const UNRESERVED: &percent_encoding::AsciiSet =
                &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.');
            let encoded = percent_encoding::utf8_percent_encode(name, UNRESERVED).to_string();
            Some(match query {
                Some(q) if !q.is_empty() => format!("{q}&!sandbox={encoded}"),
                _ => format!("!sandbox={encoded}"),
            })
        }
        _ => query,
    };
    // (What the request says its body is long: see `receive`.)
    let body_length = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok());
    // A page of another site may not change anything here in its visitor's
    // name (a browser sends the visitor's session, or reaches a server
    // without security at all, with whatever a page asks it to send).
    let body = req.into_body();
    if cross_site(&method, &headers, &registry.allowed_origins) {
        let refused = Reply::error(403, "278", "A request from a page of another site (its Origin) is refused.");
        return log_response(discarding(body, response_of(refused)).await, &method, &raw_path, &access);
    }
    let response = match percent_decode(&raw_path, false) {
        Err(e) => discarding(body, response_of(Reply::error(400, "278", e.to_string()))).await,
        Ok(path) => match route(&registry, &path) {
            None => {
                let missing = Reply::error(404, "278", format!("No database or resource at '{raw_path}'."));
                discarding(body, response_of(missing)).await
            }
            Some((hosted, resource)) => {
                // Who asks, before anything of the request is taken in (a
                // caller without credentials does not get its body held:
                // it is thrown away as it is read, see `discarding`).
                let (identity, new_session) = match authenticate(hosted, &headers, peer).await {
                    crate::auth::Outcome::Allowed { identity, new_session } => (identity, new_session),
                    crate::auth::Outcome::Denied(reply) => {
                        return log_response(discarding(body, response_of(reply)).await, &method, &raw_path, &access)
                    }
                };
                // A document's content goes to a file as it arrives (not
                // held in memory, not bound by `MaxRequestBytes`).
                // (The body counts against what its user's bodies may hold
                // together as it arrives, and until its request has ended.)
                access.user.clone_from(&identity.user);
                let secured = crate::config::security(&hosted.db).mode != crate::config::SecurityMode::None;
                let mut held = registry.bodies.hold(hosted.db.name(), &identity.user, secured);
                let (body, upload) = match crate::contents::prepare_upload(&hosted.db, &identity, &method, resource) {
                    Some(Err(reply)) => {
                        if reply.denied {
                            crate::auth::audit_refusal(&hosted.db, &identity.user, method.as_str(), resource);
                        }
                        return log_response(discarding(body, response_of(reply)).await, &method, &raw_path, &access);
                    }
                    Some(Ok(file)) => {
                        let limit = registry.max_upload_bytes;
                        if limit > 0 && body_length.is_some_and(|len| len > limit) {
                            return log_response(
                                closing(response_of(Reply::error(413, "278", "Request body too large."))),
                                &method,
                                &raw_path,
                                &access,
                            );
                        }
                        let upload = Upload(file);
                        if let Err(e) = receive_into(body, &upload.0, limit, registry.body_idle).await {
                            if e.kind() == std::io::ErrorKind::TimedOut {
                                return log_response(closing(response_of(stalled())), &method, &raw_path, &access);
                            }
                            if e.kind() == std::io::ErrorKind::FileTooLarge {
                                return log_response(
                                    closing(response_of(Reply::error(413, "278", "Request body too large."))),
                                    &method,
                                    &raw_path,
                                    &access,
                                );
                            }
                            return log_response(
                                closing(response_of(Reply::error(
                                    500,
                                    "500",
                                    format!("the upload could not be received: {e}"),
                                ))),
                                &method,
                                &raw_path,
                                &access,
                            );
                        }
                        (axum::body::Bytes::new(), Some(upload))
                    }
                    None => match receive(body, body_length, registry.max_request_bytes, registry.body_idle, &mut held)
                        .await
                    {
                        Ok(b) => (b, None),
                        Err(Receive::OverBudget) => {
                            // (The rest of the body is not read: see `closing`.)
                            return log_response(
                                closing(response_of(Reply::error(
                                    503,
                                    "278",
                                    "The bodies of this user's requests that wait or run hold as much memory as they may together (Server.UserRequestBodiesMemoryMb): send it again when some have ended.",
                                ))),
                                &method,
                                &raw_path,
                                &access,
                            );
                        }
                        Err(Receive::Stalled) => {
                            return log_response(closing(response_of(stalled())), &method, &raw_path, &access)
                        }
                        Err(Receive::TooLarge) => {
                            // (The rest of the body is not read: see `closing`.)
                            return log_response(
                                closing(response_of(Reply::error(413, "278", "Request body too large."))),
                                &method,
                                &raw_path,
                                &access,
                            );
                        }
                    },
                };
                let session = new_session.clone().or_else(|| crate::auth::session_id(&headers));
                let mut response = if let Some(id) = async_id(resource) {
                    let asker = Asker { user: &identity.user, principal: principal_of(&hosted.db, &identity.user) };
                    hosted.jobs.respond(&method, &id, &raw_path, json_accepted(&headers), &asker, coding)
                } else {
                    // (The slashes of the address as sent, after `api/v1`:
                    // a client resolves the `Location` of a job by those,
                    // and a quoted key or an escaped `%2F` may hold one.)
                    let before = path[..path.len() - resource.len()].matches('/').count();
                    let depth = raw_path.matches('/').count().saturating_sub(before + 1);
                    let work = Work {
                        hosted: hosted.clone(),
                        registry: registry.clone(),
                        method: method.clone(),
                        resource: resource.to_string(),
                        query,
                        content_type: headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(String::from),
                        body,
                        upload,
                        _held: held,
                        max_batch: registry.max_batch_requests,
                        batch_parallel: prefers_batch(&headers),
                        identity,
                        session,
                        conditions: rest::Conditions {
                            if_match: joined(&headers, header::IF_MATCH),
                            if_none_match: joined(&headers, header::IF_NONE_MATCH),
                            plain: json_accepted(&headers) == Some(true),
                            unacceptable: rest::Conditions::unacceptable(
                                headers.get_all(header::ACCEPT).iter().filter_map(|v| v.to_str().ok()),
                            ),
                        },
                    };
                    if prefers_async(&headers) {
                        hosted.jobs.start(work, depth)
                    } else {
                        // Engine calls may block (fsync, large scans): keep
                        // them off the async reactor threads.
                        let held = match crate::admission::is_read(&work.method, &work.resource) {
                            true => None,
                            // (Closed never: the registry keeps it.)
                            false => registry.write_threads.clone().acquire_owned().await.ok(),
                        };
                        let reply = tokio::task::spawn_blocking(move || {
                            let reply = work.run();
                            drop(held);
                            reply
                        })
                        .await
                        .unwrap_or_else(|e| {
                            Reply::error(
                                500,
                                "500",
                                format!("Request failed: {}", saltydb_core::error::sentence_end(&e.to_string())),
                            )
                        });
                        response_with(reply, coding)
                    }
                };
                if let Some(id) = new_session {
                    if let Ok(v) = HeaderValue::from_str(&format!(
                        "{}={id}; Path=/; HttpOnly; SameSite=Strict{}",
                        crate::auth::SESSION_COOKIE,
                        if registry.secure_cookies { "; Secure" } else { "" }
                    )) {
                        response.headers_mut().append(header::SET_COOKIE, v);
                    }
                }
                response
            }
        },
    };
    log_response(response, &method, &raw_path, &access)
}

/// A request body received into a file, removed when the request is done
/// unless it was put in place.
struct Upload(std::path::PathBuf);

impl Drop for Upload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Writes a request body to `path` as it arrives, up to `limit` bytes (`0`: no limit).
async fn receive_into(
    body: AxumBody,
    path: &std::path::Path,
    limit: usize,
    idle: Option<Duration>,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(path).await?;
    let mut body = body;
    let mut written = 0usize;
    while let Some(frame) = next_frame(&mut body, idle).await? {
        if let Ok(data) = frame.map_err(std::io::Error::other)?.into_data() {
            written = written.saturating_add(data.len());
            if limit > 0 && written > limit {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::FileTooLarge,
                    "upload exceeds Server.MaxUploadBytes",
                ));
            }
            file.write_all(&data).await?;
        }
    }
    file.flush().await
}

type BodyFrame = Result<http_body::Frame<axum::body::Bytes>, axum::Error>;

/// The next piece of a request's body; `TimedOut` when none arrived for
/// `idle` (a sender that opened a request and went quiet would otherwise
/// hold its connection, and what it had sent, for good).
async fn next_frame(body: &mut AxumBody, idle: Option<Duration>) -> std::io::Result<Option<BodyFrame>> {
    use http_body_util::BodyExt;
    match idle {
        None => Ok(body.frame().await),
        Some(idle) => tokio::time::timeout(idle, body.frame())
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "the request's body stopped arriving")),
    }
}

/// Why a request's body was not taken.
enum Receive {
    TooLarge,
    Stalled,
    /// Its user's bodies would hold more than they may together.
    OverBudget,
}

/// A request's body, whole, of `limit` bytes at most, counted against
/// what its user's bodies may hold together as it arrives (`held`).
/// `length` is how long the request says it is: a body that comes in
/// several pieces is put together in a block of that size, made once
/// (see `room_for`).
async fn receive(
    body: AxumBody,
    length: Option<usize>,
    limit: usize,
    idle: Option<Duration>,
    held: &mut bodies::BodyHold,
) -> Result<axum::body::Bytes, Receive> {
    let mut body = body;
    let mut first: Option<axum::body::Bytes> = None;
    let mut all: Vec<u8> = Vec::new();
    loop {
        let frame = match next_frame(&mut body, idle).await {
            Err(_) => return Err(Receive::Stalled),
            Ok(None) => break,
            // (A connection that broke: as before, the body is not one.)
            Ok(Some(Err(_))) => return Err(Receive::TooLarge),
            Ok(Some(Ok(f))) => f,
        };
        let Ok(data) = frame.into_data() else { continue };
        let total = all.len() + first.as_ref().map_or(0, |f| f.len()) + data.len();
        if total > limit {
            return Err(Receive::TooLarge);
        }
        // (Most bodies arrive in one piece, which is kept as it came.)
        if first.is_none() && all.is_empty() {
            if !held.grow_to(total) {
                return Err(Receive::OverBudget);
            }
            first = Some(data);
            continue;
        }
        if total > all.capacity() {
            // The room made counts against the user's share before it is
            // made (not only the bytes come): failing that, room for what
            // has come, no more.
            let room = room_for(total, all.capacity(), length, limit);
            let room = if held.grow_to(room) {
                room
            } else if held.grow_to(total) {
                total
            } else {
                return Err(Receive::OverBudget);
            };
            all.reserve_exact(room - all.len());
        }
        if let Some(f) = first.take() {
            all.extend_from_slice(&f);
        }
        all.extend_from_slice(&data);
    }
    Ok(first.unwrap_or_else(|| all.into()))
}

/// The room a body put together from pieces is given when `needed` bytes
/// of it have come and the block holds `had`: the length the request
/// states (`length`, no more than `limit`), made once, or, without one
/// (or past it), twice as much as before. (Grown by doubling, the block was
/// up to twice the body, and was held so until the request was answered.)
/// The room made counts against its user's share before it is made (see
/// `receive`): a request that states a long body and sends little holds
/// its user's share as if it had sent it all.
fn room_for(needed: usize, had: usize, length: Option<usize>, limit: usize) -> usize {
    match length {
        Some(stated) if stated >= needed => stated.min(limit).max(needed),
        _ => needed.max(had.saturating_mul(2)).min(limit).max(needed),
    }
}

fn stalled() -> Reply {
    Reply::error(408, "278", "The request's body stopped arriving.")
}

/// The body of a request refused before it was read is read and thrown
/// away (not kept) up to this many bytes, for at most `DISCARD_TIME`.
const DISCARD_BYTES: usize = 1 << 20;
const DISCARD_TIME: Duration = Duration::from_secs(2);

/// A refusal of a request whose body was not read: the body read and
/// thrown away first, so the connection can take the next request, or,
/// past `DISCARD_BYTES` or `DISCARD_TIME`, the refusal says it closes.
/// (Sent before the body had come, a refusal kept the connection open in
/// the client's eyes while the server dropped it: the client's next request
/// on it was aborted.)
async fn discarding(body: AxumBody, response: Response<AxumBody>) -> Response<AxumBody> {
    use http_body_util::BodyExt;
    let mut body = body;
    let whole = tokio::time::timeout(DISCARD_TIME, async {
        let mut seen = 0usize;
        while let Some(frame) = body.frame().await {
            let Ok(frame) = frame else { return false };
            if let Ok(data) = frame.into_data() {
                seen += data.len();
                if seen > DISCARD_BYTES {
                    return false;
                }
            }
        }
        true
    })
    .await
    .unwrap_or(false);
    if whole {
        response
    } else {
        closing(response)
    }
}

/// (The rest of the request was not read: the connection cannot take another.)
fn closing(mut response: Response<AxumBody>) -> Response<AxumBody> {
    response.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
}

/// Authenticates a request. Credentials are checked on the blocking pool:
/// a password is verified with a deliberately slow hash, and a token may
/// have keys fetched from the identity provider or a user created, none of
/// which may hold a reactor thread (every connection of that thread waited
/// with it). A request with a session cookie alone is looked up in place.
async fn authenticate(
    hosted: &Arc<Hosted>,
    headers: &HeaderMap,
    peer: Option<std::net::IpAddr>,
) -> crate::auth::Outcome {
    let open = crate::config::security(&hosted.db).mode == crate::config::SecurityMode::None;
    if open || !headers.contains_key(header::AUTHORIZATION) {
        return crate::auth::authenticate(&hosted.db, &hosted.sessions, &hosted.jwks, headers, peer);
    }
    // A turn first, waited for here: a credential check waits on its
    // thread for a turn at the hash, and threads of the blocking pool are
    // what queries run on too.
    static TURNS: std::sync::LazyLock<Turns> =
        std::sync::LazyLock::new(|| Turns::new(saltydb_core::numa::cores().max(2) * 2, 4096));
    let Some(_turn) = TURNS.enter().await else {
        let mut busy = Reply::error(503, "503", "Too many sign-ins are waiting to be checked.");
        busy.headers.push(("Retry-After", "1".into()));
        return crate::auth::Outcome::Denied(busy);
    };
    let (hosted, headers) = (hosted.clone(), headers.clone());
    tokio::task::spawn_blocking(move || {
        crate::auth::authenticate(&hosted.db, &hosted.sessions, &hosted.jwks, &headers, peer)
    })
    .await
    .unwrap_or_else(|e| {
        crate::auth::Outcome::Denied(Reply::error(
            500,
            "500",
            format!("Request failed: {}", saltydb_core::error::sentence_end(&e.to_string())),
        ))
    })
}

/// Turns at work done on the blocking pool, waited for without a thread:
/// `most` at once, up to `waiting` more in line, and none for the rest.
/// (Every request with credentials took a thread of the pool and waited
/// on it for its turn at the password hash: logins sent by the thousand
/// held the pool's threads, and the queries that run on them waited.)
struct Turns {
    free: tokio::sync::Semaphore,
    waiting: std::sync::atomic::AtomicUsize,
    most_waiting: usize,
}

impl Turns {
    fn new(most: usize, most_waiting: usize) -> Turns {
        Turns { free: tokio::sync::Semaphore::new(most), waiting: Default::default(), most_waiting }
    }

    /// A turn, when one is free; `None` when too many wait already.
    async fn enter(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        use std::sync::atomic::Ordering::Relaxed;
        if let Ok(turn) = self.free.try_acquire() {
            return Some(turn);
        }
        if self.waiting.fetch_add(1, Relaxed) >= self.most_waiting {
            self.waiting.fetch_sub(1, Relaxed);
            return None;
        }
        // (Counted down also where the request is dropped while it waits.)
        struct Waiting<'a>(&'a std::sync::atomic::AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Relaxed);
            }
        }
        let _waiting = Waiting(&self.waiting);
        self.free.acquire().await.ok()
    }
}

/// What the access line tells of a request beside its method and path:
/// when it began, who sent it (empty before it is known, or when it is
/// nobody's) and from where.
struct Access {
    started: Instant,
    user: String,
    client: Option<std::net::IpAddr>,
}

fn log_response(response: Response<AxumBody>, method: &str, path: &str, access: &Access) -> Response<AxumBody> {
    let client = access.client.map(|c| c.to_string()).unwrap_or_default();
    tracing::info!(target: "saltydb::http", method, path, user = access.user.as_str(), client = client.as_str(), status = response.status().as_u16(), elapsed_us = access.started.elapsed().as_micros() as u64, "request");
    response
}

/// An address, or a network of addresses (`address/bits`), of
/// `Server.TrustedProxies`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Network {
    address: std::net::IpAddr,
    bits: u8,
}

impl Network {
    pub fn parse(text: &str) -> Option<Network> {
        let text = text.trim();
        let (address, bits) = match text.split_once('/') {
            Some((a, b)) => (a.parse::<std::net::IpAddr>().ok()?, Some(b.parse::<u8>().ok()?)),
            None => (text.parse::<std::net::IpAddr>().ok()?, None),
        };
        let most = if address.is_ipv4() { 32 } else { 128 };
        let bits = bits.unwrap_or(most);
        (bits <= most).then_some(Network { address, bits })
    }

    fn holds(&self, ip: std::net::IpAddr) -> bool {
        // (An IPv4 address as an IPv6 one, `::ffff:a.b.c.d`, is that address.)
        let ip = match ip {
            std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, std::net::IpAddr::V4),
            v4 => v4,
        };
        let prefix = |a: u128, b: u128, width: u32| {
            let shift = width - u32::from(self.bits);
            shift >= width || a >> shift == b >> shift
        };
        match (self.address, ip) {
            (std::net::IpAddr::V4(n), std::net::IpAddr::V4(a)) => {
                prefix(u128::from(u32::from(n)), u128::from(u32::from(a)), 32)
            }
            (std::net::IpAddr::V6(n), std::net::IpAddr::V6(a)) => prefix(u128::from(n), u128::from(a), 128),
            _ => false,
        }
    }
}

/// The client a request is from: the connection's address, or, where that
/// is a trusted proxy's, the last address of `X-Forwarded-For` that is not
/// a trusted proxy's (each proxy appends the address it was reached from:
/// the addresses before the last untrusted one are the client's word). An
/// entry that is no address ends the walk at the hop before it.
fn client_address(peer: std::net::IpAddr, headers: &HeaderMap, trusted: &[Network]) -> std::net::IpAddr {
    let is_trusted = |ip: std::net::IpAddr| trusted.iter().any(|n| n.holds(ip));
    if !is_trusted(peer) {
        return peer;
    }
    let hops: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .collect();
    let mut client = peer;
    for hop in hops.iter().rev() {
        let Ok(ip) = hop.parse::<std::net::IpAddr>() else { break };
        client = ip;
        if !is_trusted(ip) {
            break;
        }
    }
    client
}

/// `_async('<id>')` → `<id>`.
fn async_id(resource: &str) -> Option<String> {
    let seg = parse_segment(resource.trim_matches('/')).ok()?;
    match (seg.name.as_str(), seg.key) {
        ("_async", Some(Key::Single(id))) => Some(id),
        _ => None,
    }
}

/// A response body fed by a channel (chunks produced on a blocking thread).
struct ChannelBody(tokio::sync::mpsc::Receiver<std::io::Result<axum::body::Bytes>>);

impl http_body::Body for ChannelBody {
    type Data = axum::body::Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        self.0.poll_recv(cx).map(|r| r.map(|c| c.map(http_body::Frame::data)))
    }
}

/// Writes into a channel in chunks.
struct ChannelWriter {
    tx: tokio::sync::mpsc::Sender<std::io::Result<axum::body::Bytes>>,
    buf: Vec<u8>,
}

impl std::io::Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= 1 << 16 {
            self.flush()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            // (The next chunk starts with room for all of it.)
            let chunk = axum::body::Bytes::from(std::mem::replace(&mut self.buf, Vec::with_capacity(1 << 16)));
            self.tx.blocking_send(Ok(chunk)).map_err(|_| std::io::Error::other("client went away"))?;
        }
        Ok(())
    }
}

/// A finished request's own response as the answer to fetching its
/// result: a success is `200 OK` whatever the request's own status was.
fn fetched(mut resp: Response<AxumBody>) -> Response<AxumBody> {
    if resp.status().is_success() && resp.status() != StatusCode::NO_CONTENT {
        *resp.status_mut() = StatusCode::OK;
    }
    resp
}

/// A response without a body, as the asynchronous-request resources give.
fn empty_response(status: StatusCode) -> Response<AxumBody> {
    let mut resp = Response::new(AxumBody::empty());
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    h.insert("OData-Version", HeaderValue::from_static("4.0"));
    resp
}

fn response_of(reply: Reply) -> Response<AxumBody> {
    response_with(reply, None)
}

/// How a response is compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Coding {
    Gzip,
    /// At this quality (0 to 11).
    Brotli(u32),
}

impl Coding {
    fn name(self) -> &'static str {
        match self {
            Coding::Gzip => "gzip",
            Coding::Brotli(_) => "br",
        }
    }
}

/// Brotli's window (2^22 bytes, its default).
const BROTLI_WINDOW: u32 = 22;

/// The coding the client takes (`Accept-Encoding`): brotli where it is
/// weighted at least as high as gzip, else gzip; `*` stands for both; a
/// weight of zero refuses one. `None`: neither.
fn response_coding(headers: &axum::http::HeaderMap, brotli_quality: u32) -> Option<Coding> {
    let (mut br, mut gzip, mut any) = (None::<f32>, None::<f32>, None::<f32>);
    for item in
        headers.get_all(header::ACCEPT_ENCODING).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(','))
    {
        let mut parts = item.split(';').map(str::trim);
        let coding = parts.next().unwrap_or("");
        let weight = parts
            .find_map(|p| p.strip_prefix("q=").or_else(|| p.strip_prefix("Q=")))
            .map_or(1.0, |q| q.trim().parse::<f32>().unwrap_or(0.0));
        let slot = if coding.eq_ignore_ascii_case("br") {
            &mut br
        } else if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
            &mut gzip
        } else if coding == "*" {
            &mut any
        } else {
            continue;
        };
        *slot = Some(slot.map_or(weight, |w| w.max(weight)));
    }
    let (br, gzip) = (br.or(any).unwrap_or(0.0), gzip.or(any).unwrap_or(0.0));
    match (br > 0.0, gzip > 0.0) {
        (true, _) if br >= gzip => Some(Coding::Brotli(brotli_quality)),
        (_, true) => Some(Coding::Gzip),
        _ => None,
    }
}

/// A response's writer that takes no more once its work is cancelled.
struct Cancellable<'a> {
    inner: &'a mut dyn std::io::Write,
    token: saltydb_core::cancel::Token,
}

impl std::io::Write for Cancellable<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.token.is_cancelled() {
            return Err(std::io::Error::other("the request was cancelled"));
        }
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// The request threads writes may hold at once, of `threads` configured
/// (see `Registry::write_threads`).
fn write_threads(threads: usize) -> usize {
    threads.max(16) / 4 * 3
}

/// Bodies smaller than this are sent as they are.
const COMPRESS_FROM_BYTES: usize = 1024;

/// The response for a reply; `coding`: its body compressed so, when it has
/// enough of one (a streamed body is compressed as it is produced, on the
/// thread that produces it, and from `BESIDE_FROM_BYTES` on a thread
/// beside it). The reply is taken: a body held in memory and sent as it is
/// is moved into the response, not copied (text and bytes; a JSON tree is
/// let go once written).
fn response_with(reply: Reply, coding: Option<Coding>) -> Response<AxumBody> {
    let Reply { status, body, headers, .. } = reply;
    response_from(status, std::borrow::Cow::Owned(body), &headers, coding)
}

/// `response_with` for a kept result (an asynchronous one, answered at
/// each request for it): its bytes are sent from where they are (shared,
/// not copied), compressed as its reply's body would have been.
fn response_of_kept(kept: &Kept, coding: Option<Coding>) -> Response<AxumBody> {
    if kept.streamed {
        let bytes = kept.bytes.clone();
        let body = crate::rest::Body::Stream(Arc::new(move |w| w.write_all(&bytes)));
        return response_from(kept.status, std::borrow::Cow::Owned(body), &kept.headers, coding);
    }
    let status = StatusCode::from_u16(kept.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let packed =
        coding.filter(|_| kept.bytes.len() >= COMPRESS_FROM_BYTES).and_then(|c| Some((c, pack(&kept.bytes, c)?)));
    match packed {
        Some((c, packed)) => headed(AxumBody::from(packed), status, kept.content_type, Some(c), &kept.headers),
        None => headed(AxumBody::from(kept.bytes.clone()), status, kept.content_type, None, &kept.headers),
    }
}

fn response_from(
    status: u16,
    body: std::borrow::Cow<'_, crate::rest::Body>,
    headers: &[(&'static str, String)],
    coding: Option<Coding>,
) -> Response<AxumBody> {
    let ctype = body.content_type(status);
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut compressed = None;
    let body = match &*body {
        crate::rest::Body::Stream(f) => {
            let f = f.clone();
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            compressed = coding;
            let write = move || {
                let w = ChannelWriter { tx: tx.clone(), buf: Vec::with_capacity(1 << 16) };
                let result = match coding {
                    Some(Coding::Gzip) => {
                        let mut z = Beside::new(Gzip(flate2::write::GzEncoder::new(w, flate2::Compression::fast())));
                        buffered(&mut z, |b| f(b)).and_then(|()| z.end())
                    }
                    Some(Coding::Brotli(quality)) => {
                        let mut z =
                            Beside::new(Brotli(brotli::CompressorWriter::new(w, 1 << 16, quality, BROTLI_WINDOW)));
                        buffered(&mut z, |b| f(b)).and_then(|()| z.end())
                    }
                    None => {
                        let mut w = w;
                        f(&mut w).and_then(|()| std::io::Write::flush(&mut w))
                    }
                };
                if let Err(e) = result {
                    let _ = tx.blocking_send(Err(e));
                }
            };
            // On a request thread, as the request ran on one: a thread made
            // for every streamed response was one more per request, and
            // nothing bounded them (architecture A9). Outside the server's
            // runtime (a test) on a thread of its own. (No thread to write
            // it on: the body ends at once, told in the event log, rather
            // than the server ending on a panic.)
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => drop(runtime.spawn_blocking(write)),
                Err(_) => {
                    if let Err(e) = std::thread::Builder::new().name("saltydb-stream".into()).spawn(write) {
                        tracing::error!(error = %e, "no thread to write a response on: it ends empty");
                    }
                }
            }
            AxumBody::new(ChannelBody(rx))
        }
        // A body held in memory: JSON is written straight into the
        // compressor (not first as text, then compressed: the text and the
        // compressed copy were held together), text and bytes compressed
        // from where they are.
        held => {
            let packed = match (held, coding) {
                (crate::rest::Body::Json(v), Some(c)) => {
                    match pack_with(c, |w| serde_json::to_writer(w, v).map_err(std::io::Error::other)) {
                        Some((plain, packed)) if plain >= COMPRESS_FROM_BYTES => Some((c, packed)),
                        _ => None,
                    }
                }
                (crate::rest::Body::Text(t) | crate::rest::Body::Xml(t), Some(c)) if t.len() >= COMPRESS_FROM_BYTES => {
                    pack(t.as_bytes(), c).map(|packed| (c, packed))
                }
                (crate::rest::Body::Bytes(b), Some(c)) if b.len() >= COMPRESS_FROM_BYTES => {
                    pack(b, c).map(|packed| (c, packed))
                }
                _ => None,
            };
            match packed {
                Some((c, packed)) => {
                    compressed = Some(c);
                    AxumBody::from(packed)
                }
                None => AxumBody::from(match body {
                    std::borrow::Cow::Owned(body) => body.into_bytes(),
                    std::borrow::Cow::Borrowed(body) => body.to_bytes(),
                }),
            }
        }
    };
    headed(body, status, ctype, compressed, headers)
}

/// A response of `body` with the headers every reply is sent with.
fn headed(
    body: AxumBody,
    status: StatusCode,
    ctype: Option<&'static str>,
    compressed: Option<Coding>,
    headers: &[(&'static str, String)],
) -> Response<AxumBody> {
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    if let Some(c) = compressed {
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static(c.name()));
        h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    h.insert("OData-Version", HeaderValue::from_static("4.0"));
    if let Some(ct) = ctype {
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    }
    for (k, v) in headers {
        if let Ok(v) = HeaderValue::from_str(v) {
            h.insert(*k, v);
        }
    }
    resp
}

/// A body held in memory, compressed (`None`: it could not be).
fn pack(bytes: &[u8], coding: Coding) -> Option<Vec<u8>> {
    pack_with(coding, |w| w.write_all(bytes)).map(|(_, packed)| packed)
}

/// What `write` writes, through a buffer: a JSON writer writes a few bytes
/// at a time, and brotli fed so wrote more than it was given. (Not flushed
/// into the compressor: a flush ends a brotli block.)
fn buffered(
    to: &mut dyn std::io::Write,
    write: impl FnOnce(&mut dyn std::io::Write) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut b = std::io::BufWriter::with_capacity(1 << 16, to);
    write(&mut b)?;
    b.into_inner().map(|_| ()).map_err(|e| e.into_error())
}

/// A compressor of a streamed body, and how it ends.
trait Packer: std::io::Write + Send + 'static {
    /// The last of it written and passed on.
    fn end(self: Box<Self>) -> std::io::Result<()>;
}

struct Gzip(flate2::write::GzEncoder<ChannelWriter>);

impl std::io::Write for Gzip {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Packer for Gzip {
    fn end(self: Box<Self>) -> std::io::Result<()> {
        self.0.finish().and_then(|mut w| std::io::Write::flush(&mut w))
    }
}

struct Brotli(brotli::CompressorWriter<ChannelWriter>);

impl std::io::Write for Brotli {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    // (Not passed on: a flush ends a brotli block.)
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Packer for Brotli {
    fn end(mut self: Box<Self>) -> std::io::Result<()> {
        std::io::Write::flush(&mut self.0)?;
        std::io::Write::flush(&mut self.0.into_inner())
    }
}

/// A streamed body is compressed on the thread that writes it up to this
/// many bytes; from there on a thread beside it, so writing the body and
/// compressing it take the time of the slower of the two, not of both.
const BESIDE_FROM_BYTES: usize = 1 << 20;

/// Compressing threads running now. No more than half the processors: past
/// that a body is compressed where it is written.
static BESIDE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A streamed body's compressor: on the writing thread at first, then on
/// one of its own (see `BESIDE_FROM_BYTES`), fed through a short queue of
/// the writer's blocks.
enum Beside {
    Here(Box<dyn Packer>, usize),
    There(std::sync::mpsc::SyncSender<Vec<u8>>, std::thread::JoinHandle<std::io::Result<()>>),
    Ended,
}

impl Beside {
    fn new(packer: impl Packer) -> Beside {
        Beside::Here(Box::new(packer), 0)
    }

    /// Moves the compressor to a thread of its own, if one may be had.
    fn part(&mut self) {
        use std::sync::atomic::Ordering;
        let limit = (std::thread::available_parallelism().map_or(4, |n| n.get()) / 2).max(1);
        if BESIDE.fetch_add(1, Ordering::AcqRel) >= limit {
            BESIDE.fetch_sub(1, Ordering::AcqRel);
            // (Asked again a block later would be asked for every block.)
            if let Beside::Here(_, n) = self {
                *n = usize::MAX / 2;
            }
            return;
        }
        let Beside::Here(packer, _) = std::mem::replace(self, Beside::Ended) else { return };
        // (Kept where a thread that could not be started gives it back.)
        let held = Arc::new(parking_lot::Mutex::new(Some(packer)));
        let theirs = held.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
        let started = std::thread::Builder::new().name("saltydb-compress".into()).spawn(move || {
            let result = (|| {
                let mut packer = theirs.lock().take().ok_or_else(|| std::io::Error::other("no compressor"))?;
                for block in rx {
                    packer.write_all(&block)?;
                }
                packer.end()
            })();
            BESIDE.fetch_sub(1, Ordering::AcqRel);
            result
        });
        *self = match started {
            Ok(thread) => Beside::There(tx, thread),
            Err(_) => {
                BESIDE.fetch_sub(1, Ordering::AcqRel);
                match held.lock().take() {
                    Some(packer) => Beside::Here(packer, usize::MAX / 2),
                    None => Beside::Ended,
                }
            }
        };
    }

    /// The body is whole: the last of it compressed and passed on.
    fn end(self) -> std::io::Result<()> {
        match self {
            Beside::Here(packer, _) => packer.end(),
            Beside::There(tx, thread) => {
                drop(tx);
                thread.join().unwrap_or_else(|_| Err(std::io::Error::other("the compressing thread ended")))
            }
            Beside::Ended => Err(std::io::Error::other("the compressor is gone")),
        }
    }
}

impl std::io::Write for Beside {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Beside::Here(packer, n) = self {
            packer.write_all(buf)?;
            *n = n.saturating_add(buf.len());
            if *n >= BESIDE_FROM_BYTES && *n < usize::MAX / 2 {
                self.part();
            }
            return Ok(buf.len());
        }
        match std::mem::replace(self, Beside::Ended) {
            Beside::There(tx, thread) => {
                if tx.send(buf.to_vec()).is_ok() {
                    *self = Beside::There(tx, thread);
                    return Ok(buf.len());
                }
                // The thread ended: with what it failed on (the client
                // went away, as a rule).
                drop(tx);
                Err(match thread.join() {
                    Ok(Err(e)) => e,
                    _ => std::io::Error::other("the compressing thread ended"),
                })
            }
            _ => Err(std::io::Error::other("the compressor is gone")),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What `write` writes, compressed as it is written, and how many bytes it
/// wrote before compression (`None`: it could not be).
fn pack_with(
    coding: Coding,
    write: impl FnOnce(&mut dyn std::io::Write) -> std::io::Result<()>,
) -> Option<(usize, Vec<u8>)> {
    use std::io::Write;
    /// Counts what goes through it.
    struct Counted<W> {
        inner: W,
        n: usize,
    }
    impl<W: Write> Write for Counted<W> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let n = self.inner.write(buf)?;
            self.n += n;
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }
    match coding {
        Coding::Gzip => {
            let mut z = Counted { inner: flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()), n: 0 };
            buffered(&mut z, write).ok()?;
            Some((z.n, z.inner.finish().ok()?))
        }
        Coding::Brotli(quality) => {
            let mut z =
                Counted { inner: brotli::CompressorWriter::new(Vec::new(), 1 << 16, quality, BROTLI_WINDOW), n: 0 };
            buffered(&mut z, write).ok()?;
            z.flush().ok()?;
            Some((z.n, z.inner.into_inner()))
        }
    }
}

/// The head of the raw HTTP message the reference server embeds in an
/// `_async` result (its body, the kept bytes, follows it).
fn http_head(kept: &Kept) -> Vec<u8> {
    let status = StatusCode::from_u16(kept.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut out = format!("HTTP/1.1 {} {}\r\n", status.as_u16(), status.canonical_reason().unwrap_or(""));
    // (A reply that names its own type, as JSON without metadata does, is
    // sent with that type alone, as the answer given at once is.)
    let own = kept.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("Content-Type")).map(|(_, v)| v.as_str());
    match own.or(kept.content_type) {
        Some(ct) => {
            let ct: String = ct.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
            out.push_str(&format!("Content-Length: {}\r\nContent-Type: {ct}\r\n", kept.bytes.len()));
            for (k, v) in kept.headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("Content-Type")) {
                // (A header is one line: no value starts another.)
                let v: String = v.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
                out.push_str(&format!("{k}: {v}\r\n"));
            }
        }
        None => out.push_str("Content-Type: text/plain\r\nContent-Length: 0\r\n"),
    }
    out.push_str("OData-Version: 4.0\r\n\r\n");
    out.into_bytes()
}

/// A body sent as the chunks it is made of (the head of an `_async`
/// result's message, then its kept bytes where they are), with its length
/// known (`Content-Length`).
struct Chunks(std::collections::VecDeque<axum::body::Bytes>);

impl http_body::Body for Chunks {
    type Data = axum::body::Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        std::task::Poll::Ready(self.0.pop_front().map(|c| Ok(http_body::Frame::data(c))))
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_empty()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact(self.0.iter().map(|c| c.len() as u64).sum())
    }
}

// ---------------------------------------------------------------------------
// Asynchronous requests
// ---------------------------------------------------------------------------

/// A finished asynchronous result as it is kept: its body written out
/// once (a JSON tree was kept, counted by its text though it holds several
/// times that, and written out again at each fetch, then copied into the
/// message: peak memory audit 17), shared with the responses that send it.
struct Kept {
    status: u16,
    headers: Vec<(&'static str, String)>,
    /// The `Content-Type` its reply's body is sent with.
    content_type: Option<&'static str>,
    /// Its reply's body was JSON held whole (`odata.metadata=none` takes
    /// its entity tags out when it is fetched).
    json: bool,
    /// Its reply's body was streamed (it is sent so again, compressed
    /// whatever its length).
    streamed: bool,
    bytes: axum::body::Bytes,
}

/// A finished reply as it is kept (a streamed one is written out here,
/// once; one that cannot be is kept as the error that says so).
fn keep(reply: Reply) -> Kept {
    use crate::rest::Body;
    let content_type = reply.content_type();
    let Reply { status, body, headers, .. } = reply;
    let (json, streamed) = (matches!(body, Body::Json(_)), matches!(body, Body::Stream(_)));
    let mut bytes = match body {
        Body::Stream(produce) => {
            let mut bytes = Vec::new();
            if let Err(e) = produce(&mut bytes) {
                return keep(Reply::error(
                    500,
                    "278",
                    format!(
                        "The response could not be produced: {}",
                        saltydb_core::error::sentence_end(&e.to_string())
                    ),
                ));
            }
            bytes
        }
        body => body.into_bytes(),
    };
    // (Kept for as long as the result is: not with the room it grew into.)
    bytes.shrink_to_fit();
    Kept { status, headers, content_type, json, streamed, bytes: bytes.into() }
}

/// Lets the oldest finished results (by when they were finished) go until
/// those kept hold no more than `memory` bytes (security M7): read
/// afterwards, they answer `410` as a deleted one does.
fn release_oldest(jobs: &mut HashMap<String, Job>, memory: usize) {
    let mut total: usize = jobs.values().filter(|j| matches!(j.state, JobState::Done(_))).map(|j| j.bytes).sum();
    if total <= memory {
        return;
    }
    let mut done: Vec<(Instant, String)> = jobs
        .iter()
        .filter(|(_, j)| matches!(j.state, JobState::Done(_)))
        .map(|(id, j)| (j.finished, id.clone()))
        .collect();
    done.sort();
    for (_, id) in done {
        if total <= memory {
            break;
        }
        if let Some(j) = jobs.get_mut(&id) {
            total -= j.bytes;
            j.bytes = 0;
            j.state = JobState::Deleted;
        }
    }
}

/// How many requests each user runs at once in each database; the ones
/// beyond `most` wait, giving up when cancelled (security M7: one user's
/// requests could otherwise take every thread and as much memory as
/// their results need).
pub(crate) struct UserLines {
    most: usize,
    running: Mutex<HashMap<(String, String), usize>>,
    ended: parking_lot::Condvar,
}

/// A user's place, given back when dropped.
pub(crate) struct Turn<'a> {
    lines: &'a UserLines,
    key: Option<(String, String)>,
}

impl UserLines {
    fn new(most: usize) -> UserLines {
        UserLines { most, running: Mutex::new(HashMap::new()), ended: parking_lot::Condvar::new() }
    }

    pub(crate) fn enter(&self, database: &str, user: &str) -> Turn<'_> {
        if self.most == 0 {
            return Turn { lines: self, key: None };
        }
        let key = (database.to_ascii_lowercase(), user.to_ascii_lowercase());
        let mut running = self.running.lock();
        loop {
            let n = running.get(&key).copied().unwrap_or(0);
            // (A cancelled request goes on, to end at its first check.)
            if n < self.most || saltydb_core::cancel::check().is_err() {
                running.insert(key.clone(), n + 1);
                return Turn { lines: self, key: Some(key) };
            }
            self.ended.wait_for(&mut running, Duration::from_millis(200));
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else { return };
        let mut running = self.lines.running.lock();
        if let Some(n) = running.get_mut(&key) {
            *n -= 1;
            if *n == 0 {
                running.remove(&key);
            }
        }
        drop(running);
        self.lines.ended.notify_all();
    }
}

enum JobState {
    Running,
    Done(Arc<Kept>),
    Deleted,
}

struct Job {
    state: JobState,
    /// Whether its work still runs (a job deleted while it runs holds its
    /// place until its work has ended).
    working: bool,
    /// When its work ended (when it was started, while it runs): its
    /// result is kept for the retention from then.
    finished: Instant,
    /// What its finished result holds, in bytes (0 while it runs).
    bytes: usize,
    /// Who started it: its result is theirs alone.
    user: String,
    /// Which user of that name (see `principal_of`): one made later under
    /// the name of a deleted one is somebody else.
    principal: Option<saltydb_core::dimension::ElementId>,
}

/// Who asks for a job's result.
struct Asker<'a> {
    user: &'a str,
    principal: Option<saltydb_core::dimension::ElementId>,
}

/// The user of that name as the database has them now: their element
/// among the users, whose id is never given to another (`None`: the
/// database has no users, or none of that name).
fn principal_of(db: &saltydb_core::Database, user: &str) -> Option<saltydb_core::dimension::ElementId> {
    let model = db.model();
    let clients = model.dimension(saltydb_core::security::CLIENTS).ok()?;
    clients.lookup_in(clients.default_hierarchy()?, user).ok()
}

struct AsyncJobs {
    jobs: Arc<Mutex<HashMap<String, Job>>>,
    retention: Duration,
    max: usize,
    /// Most bytes the finished results hold together (0: no limit).
    memory: usize,
    counter: AtomicU64,
    seed: std::collections::hash_map::RandomState,
}

impl AsyncJobs {
    /// Whether a request answered later is still being worked on.
    fn working(&self) -> bool {
        self.jobs.lock().values().any(|j| j.working)
    }

    fn new(retention: Duration, max: usize, memory: usize) -> Self {
        AsyncJobs {
            jobs: Arc::new(Mutex::new(HashMap::new())),
            retention,
            max,
            memory,
            counter: AtomicU64::new(0),
            seed: std::collections::hash_map::RandomState::new(),
        }
    }

    fn new_id(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        let nanos =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let mut out = String::with_capacity(32);
        for salt in [0x5a17_u64, 0x7db1] {
            let mut h = self.seed.build_hasher();
            h.write_u64(salt);
            h.write_u64(n);
            h.write_u128(nanos);
            out.push_str(&format!("{:016x}", h.finish()));
        }
        out
    }

    /// Starts `work` as a job; `depth`: the slashes of the address it was
    /// sent to after the first one past `api/v1`.
    fn start(&self, work: Work, depth: usize) -> Response<AxumBody> {
        // Like the reference server, the Location is relative to the request URL.
        let prefix = "../".repeat(depth);
        let id = {
            let mut jobs = self.jobs.lock();
            let retention = self.retention;
            // (Kept for the retention from when the work ended: a request
            // that ran longer than that has a result all the same.)
            jobs.retain(|_, j| j.working || j.finished.elapsed() < retention);
            // (One deleted or let go holds no place once its work has
            // ended: what is kept of it tells a client asking for it, for
            // as many as fit.)
            let gone_now = |j: &Job| matches!(j.state, JobState::Deleted) && !j.working;
            let mut gone = jobs.values().filter(|j| gone_now(j)).count();
            if gone > self.max {
                jobs.retain(|_, j| !gone_now(j));
                gone = 0;
            }
            if jobs.len() - gone >= self.max {
                return response_of(Reply::error(503, "278", "Too many asynchronous requests."));
            }
            let id = self.new_id();
            let user = work.identity.user.clone();
            let principal = principal_of(&work.hosted.db, &user);
            let job =
                Job { state: JobState::Running, working: true, finished: Instant::now(), bytes: 0, user, principal };
            jobs.insert(id.clone(), job);
            id
        };
        let jobs = self.jobs.clone();
        let job_id = id.clone();
        let memory = self.memory;
        tokio::task::spawn_blocking(move || {
            // (A streamed body is kept as what it wrote: what it would
            // write is otherwise unknown, and it may hold the whole
            // cellset it writes from.)
            let kept = keep(work.run());
            let bytes = kept.bytes.len();
            let mut jobs = jobs.lock();
            if let Some(job) = jobs.get_mut(&job_id) {
                job.working = false;
                job.finished = Instant::now();
                if matches!(job.state, JobState::Running) {
                    job.state = JobState::Done(Arc::new(kept));
                    job.bytes = bytes;
                }
            }
            if memory > 0 {
                release_oldest(&mut jobs, memory);
            }
        });
        let mut resp = empty_response(StatusCode::ACCEPTED);
        let h = resp.headers_mut();
        h.insert(header::LOCATION, HeaderValue::from_str(&format!("{prefix}_async('{id}')")).expect("ascii id"));
        h.insert("Preference-Applied", HeaderValue::from_static("respond-async"));
        resp
    }

    /// Answers a request for a job (`coding`: how its result may be
    /// compressed for the client).
    fn respond(
        &self,
        method: &str,
        id: &str,
        raw_path: &str,
        json: Option<bool>,
        asker: &Asker<'_>,
        coding: Option<Coding>,
    ) -> Response<AxumBody> {
        let mut jobs = self.jobs.lock();
        let not_found = || response_of(Reply::error(404, "278", format!("Resource '{raw_path}' not found")));
        // (Another user's result is not there for this one.)
        let Some(job) = jobs.get_mut(id).filter(|job| job.user.eq_ignore_ascii_case(asker.user)) else {
            return not_found();
        };
        // A result past its retention is gone, whether or not another job
        // was started since (only those swept the old ones out).
        if !job.working && job.finished.elapsed() >= self.retention {
            jobs.remove(id);
            return not_found();
        }
        // The user who started it was deleted (the one of that name now,
        // if any, is another): what it gives is nobody's any more.
        if job.principal.is_some() && job.principal != asker.principal {
            job.state = JobState::Deleted;
            job.bytes = 0;
            return not_found();
        }
        let reply = match (method, &job.state) {
            ("GET", JobState::Running) => {
                let mut resp = empty_response(StatusCode::ACCEPTED);
                resp.headers_mut()
                    .insert(header::LOCATION, HeaderValue::from_str(&format!("_async('{id}')")).expect("ascii id"));
                return resp;
            }
            ("GET", JobState::Done(reply)) => reply.clone(),
            ("GET", JobState::Deleted) => {
                return response_of(Reply::error(410, "278", "The asynchronous result is no longer available."))
            }
            ("DELETE", JobState::Deleted) => return not_found(),
            ("DELETE", _) => {
                // (Only its result is discarded: a job still at work goes
                // on to its end, as its request would, and holds its
                // place until then.)
                job.state = JobState::Deleted;
                job.bytes = 0;
                return empty_response(StatusCode::NO_CONTENT);
            }
            (m, _) => return response_of(Reply::error(405, "278", format!("{m} not allowed on _async resources."))),
        };
        // (Written and compressed with the table let go.)
        drop(jobs);
        match json {
            // The finished request's own response.
            Some(plain) => match plain && reply.json {
                true => {
                    let mut v = serde_json::from_slice(&reply.bytes).unwrap_or(serde_json::Value::Null);
                    rest::strip_etags(&mut v);
                    let mut plain = Reply::json(reply.status, v);
                    plain.headers =
                        reply.headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("ETag")).cloned().collect();
                    fetched(response_with(plain, coding))
                }
                false => fetched(response_of_kept(&reply, coding)),
            },
            None => {
                // (Written from the head and the kept bytes where they
                // are: the message was the body copied twice.)
                let head = http_head(&reply);
                let packed = coding.filter(|_| head.len() + reply.bytes.len() >= COMPRESS_FROM_BYTES).and_then(|c| {
                    let (_, packed) = pack_with(c, |w| w.write_all(&head).and_then(|()| w.write_all(&reply.bytes)))?;
                    Some((c, packed))
                });
                let (body, packed) = match packed {
                    Some((c, p)) => (AxumBody::from(p), Some(c)),
                    None => (AxumBody::new(Chunks([head.into(), reply.bytes.clone()].into())), None),
                };
                let mut resp = Response::new(body);
                let h = resp.headers_mut();
                if let Some(c) = packed {
                    h.insert(header::CONTENT_ENCODING, HeaderValue::from_static(c.name()));
                    h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
                }
                h.insert("Content-Transfer-Encoding", HeaderValue::from_static("binary"));
                h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/http"));
                h.insert("OData-Version", HeaderValue::from_static("4.0"));
                resp
            }
        }
    }
}

mod bodies;

#[cfg(test)]
mod budget_tests;

#[cfg(test)]
mod compression_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod access_tests;

#[cfg(test)]
mod shutdown_tests;
