//! Logs as query sources: `TransactionLogEntries` (the cell changes still
//! in the write-ahead logs), `AuditLogEntries` (model changes, when
//! `Engine.AuditLog` is on),
//! `MessageLogEntries` (the server's event log) and `Loggers` (the event
//! log's levels, changeable while the server runs).

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Map, Value};

use saltydb_core::CellValue;

use crate::odata::{QueryOptions, Segment};
use crate::rest::{bad_request, principal, Backend, Call, Reply, R};

/// Where the server writes its event log, and how its levels change: set
/// by the server binary when it starts logging.
pub struct EventLog {
    pub directory: PathBuf,
    /// Applies a filter (`info,saltydb_server::process=debug`).
    pub set_filter: Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>,
    /// The level everything logs at unless a logger says otherwise.
    pub base: String,
}

static EVENT_LOG: OnceLock<EventLog> = OnceLock::new();
static LEVELS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Registers the event log (once).
pub fn install(log: EventLog) {
    let _ = EVENT_LOG.set(log);
}

/// The loggers that can be set, by the reference server's level names.
const LOGGERS: [&str; 8] = [
    "SalTyDB",
    "SalTyDB.Server",
    "SalTyDB.Process",
    "SalTyDB.Chore",
    "SalTyDB.Rules",
    "SalTyDB.Storage",
    "SalTyDB.Cluster",
    "SalTyDB.Security",
];

/// The engine's diagnostic switches, as loggers: `Debug` turns one on,
/// any other level off. What they tell goes to the event log under
/// `saltydb_core::diagnostics` (see `saltydb_core::diagnostics`).
const SWITCHES: [(&str, saltydb_core::diagnostics::Switch); 3] = [
    ("SalTyDB.RuleTrace", saltydb_core::diagnostics::Switch::RuleTrace),
    ("SalTyDB.RuleChain", saltydb_core::diagnostics::Switch::RuleChain),
    ("SalTyDB.CacheReport", saltydb_core::diagnostics::Switch::CacheReport),
];

fn switch_of(logger: &str) -> Option<(&'static str, saltydb_core::diagnostics::Switch)> {
    SWITCHES.iter().find(|(n, _)| n.eq_ignore_ascii_case(logger)).copied()
}

/// The event log's filter for the levels set so far (and the diagnostic
/// switches' lines, while one is on).
fn filter_of(levels: &[(String, String)], base: &str) -> String {
    let root =
        levels.iter().find(|(n, _)| n.eq_ignore_ascii_case("SalTyDB")).map_or(base.to_string(), |(_, l)| l.clone());
    let mut directives = vec![root];
    for (n, l) in levels {
        if let Some(t) = target_of(n).filter(|t| !t.is_empty()) {
            directives.push(format!("{t}={l}"));
        }
    }
    if SWITCHES.iter().any(|(_, s)| saltydb_core::diagnostics::on(*s)) {
        directives.push("saltydb_core::diagnostics=info".into());
    }
    directives.join(",")
}

fn target_of(logger: &str) -> Option<&'static str> {
    Some(match logger.to_ascii_lowercase().as_str() {
        "saltydb" => "",
        "saltydb.server" => "saltydb_server",
        "saltydb.process" => "saltydb_ti",
        "saltydb.chore" => "saltydb_server::chore",
        "saltydb.rules" => "saltydb_core::rules",
        "saltydb.storage" => "saltydb_core::wal",
        "saltydb.cluster" => "saltydb_server::cluster",
        "saltydb.security" => "saltydb_server::auth",
        _ => return None,
    })
}

fn level_name(tracing_level: &str) -> &'static str {
    match tracing_level.to_ascii_lowercase().as_str() {
        "off" => "Off",
        "error" => "Error",
        "warn" | "warning" => "Warning",
        "debug" => "Debug",
        "trace" => "Debug",
        _ => "Info",
    }
}

fn tracing_level(name: &str) -> Option<&'static str> {
    Some(match name.to_ascii_lowercase().as_str() {
        "off" => "off",
        "fatal" | "error" => "error",
        "warning" | "warn" => "warn",
        "info" => "info",
        "debug" => "debug",
        "trace" => "trace",
        _ => return None,
    })
}

/// Whether a path is a log resource (handled here).
pub fn handles(segs: &[Segment]) -> bool {
    segs.first().is_some_and(|s| {
        ["transactionlogentries", "auditlogentries", "messagelogentries", "loggers"]
            .contains(&s.name.to_ascii_lowercase().as_str())
    })
}

/// Whether the caller runs the whole server: an operator of its default
/// database, or of its only one. The event log and the loggers are the
/// server's, not a database's (security L3): an operator of another
/// database reads the log's lines about that database, and sets nothing.
fn runs_the_server(svc: &crate::rest::Services) -> bool {
    let cfg = &svc.config;
    let default = cfg.server.default_database.clone().or_else(|| cfg.databases.first().map(|d| d.name.clone()));
    cfg.databases.len() <= 1 || default.is_some_and(|d| d.eq_ignore_ascii_case(&svc.database))
}

pub fn dispatch(db: &mut dyn Backend, call: &Call<'_>) -> R<Reply> {
    let Call { svc, method, segs, opts, body, prefix, count_only, .. } = *call;
    let what = segs[0].name.to_ascii_lowercase();
    let p = principal();
    if !p.can_operate() {
        return Err(Reply::error(403, "63", "ObjectSecurityNoAdminRights"));
    }
    if what == "loggers" {
        if method != "GET" && !runs_the_server(svc) {
            return Err(Reply::error(
                403,
                "63",
                "The loggers are the server's: they are set by an operations administrator of its default database.",
            ));
        }
        return loggers(method, segs, body, prefix);
    }
    if method != "GET" || segs.len() != 1 {
        return Err(Reply::error(405, "278", format!("This resource does not take {method} requests.")));
    }
    if what == "transactionlogentries" {
        return transaction_entries(db, opts, prefix, count_only);
    }
    let mut gather = Gather::new(opts, usize::MAX, !count_only);
    match what.as_str() {
        "auditlogentries" => {
            let database = db.database().cloned().ok_or_else(|| bad_request("not available inside a change set"))?;
            database.audit_log_each(|e| {
                let mut m = Map::new();
                m.insert("ID".into(), e.id.into());
                m.insert("TimeStamp".into(), crate::rest::iso_seconds(e.time).into());
                m.insert("UserName".into(), e.user.into());
                m.insert("Description".into(), e.description.into());
                m.insert("ObjectType".into(), e.object_type.into());
                m.insert("ObjectName".into(), e.object_name.into());
                gather.offer(m)
            });
        }
        _ if runs_the_server(svc) => message_entries(|_| true, |m| gather.offer(m)),
        // (Lines that name this database: `database` among their fields.)
        _ => {
            message_entries(|v| entry_is_for_database(v, &svc.database), |m| gather.offer(m));
        }
    }
    gather.finish(&format!("{prefix}$metadata#{}", segs[0].name), |_| unreachable!("no bound"))
}

/// Log entries as they are read: `$filter` is applied to each, and only
/// what can be on the page asked for is kept. In log order (no
/// `$orderby`) the entries before `$skip` and after `$top` are counted,
/// not held, and reading stops once the page is full (unless a count is
/// asked for); in another order with a page asked for, once twice as many
/// as can be on it are held they are put in order and the rest let go (the
/// order keeps equal entries as the log has them, so what is let go is what
/// a sort of all of them would have left out). (Every entry of the audit
/// log, and the latest 100,000 of the event log, were made into maps and
/// held before any was filtered: peak memory audit 24, 26; the transaction
/// log's, memory audit 17.) In log order the entries on the page are
/// written out as text as they come, not held as maps to be made into a
/// tree and written out beside it (peak memory audit 25).
struct Gather<'a> {
    opts: &'a QueryOptions,
    in_order: bool,
    skip: usize,
    top: usize,
    /// Ordered with a page asked for: how many entries can be on it.
    keep: Option<usize>,
    pruned: QueryOptions,
    /// Entries `$filter` let through.
    matched: usize,
    items: Vec<Map<String, Value>>,
    /// In log order: the entries on the page, written out (`None` where
    /// the answer is a tree, as `$count` alone is counted from).
    written: Option<Written>,
    /// In log order: the entries on the page so far.
    shown: usize,
    /// `$select` alone.
    selected: QueryOptions,
    /// The most entries held at once.
    most: usize,
    invalid: bool,
    too_many: bool,
}

impl<'a> Gather<'a> {
    fn new(opts: &'a QueryOptions, most: usize, write: bool) -> Gather<'a> {
        let in_order = opts.orderby.is_empty();
        let skip = opts.skip.unwrap_or(0);
        let keep = if in_order { None } else { opts.top.map(|top| skip.saturating_add(top)) };
        Gather {
            opts,
            in_order,
            skip,
            top: opts.top.unwrap_or(usize::MAX),
            keep,
            pruned: QueryOptions { filter: None, skip: None, top: keep, select: None, ..opts.clone() },
            matched: 0,
            items: Vec::new(),
            written: (in_order && write).then(Written::default),
            shown: 0,
            selected: QueryOptions { filter: None, skip: None, top: None, orderby: Vec::new(), ..opts.clone() },
            most,
            invalid: false,
            too_many: false,
        }
    }

    /// Takes the next entry; false once no more need be read.
    fn offer(&mut self, m: Map<String, Value>) -> bool {
        if let Some(f) = &self.opts.filter {
            match crate::filter::evaluate(f, &crate::process::JsonTarget(&m)) {
                Ok(true) => {}
                Ok(false) => return true,
                Err(_) => {
                    self.invalid = true;
                    return false;
                }
            }
        }
        self.matched += 1;
        if self.in_order {
            if self.matched > self.skip && self.shown < self.top {
                self.shown += 1;
                match &mut self.written {
                    Some(written) => match crate::process::query_json(vec![m], &self.selected) {
                        Ok(mut m) => written.push(&m.pop().unwrap_or_default()),
                        Err(_) => {
                            self.invalid = true;
                            return false;
                        }
                    },
                    None => self.items.push(m),
                }
            }
            // (Read on only for the rest of the page, or to count.)
            if self.shown >= self.top && !self.opts.count {
                return false;
            }
        } else {
            self.items.push(m);
            if self.keep.is_some_and(|keep| self.items.len() >= keep.saturating_mul(2).saturating_add(PRUNE_SLACK)) {
                match crate::process::query_json(std::mem::take(&mut self.items), &self.pruned) {
                    Ok(kept) => self.items = kept,
                    Err(_) => {
                        self.invalid = true;
                        return false;
                    }
                }
            }
        }
        if (if self.in_order { self.shown } else { self.items.len() }) >= self.most {
            self.too_many = true;
            return false;
        }
        true
    }

    /// The answer: the page, under `context` (`too_many`: the refusal
    /// where more entries matched than may be held).
    fn finish(self, context: &str, too_many: impl FnOnce(usize) -> Reply) -> R<Reply> {
        if self.invalid {
            return Err(bad_request("The request is not valid."));
        }
        if self.too_many {
            return Err(too_many(self.most));
        }
        if let Some(written) = self.written {
            let mut head = Map::new();
            head.insert("@odata.context".into(), context.into());
            if self.opts.count {
                head.insert("@odata.count".into(), self.matched.into());
            }
            let mut start =
                serde_json::to_vec(&Value::Object(head)).map_err(|e| Reply::error(500, "500", e.to_string()))?;
            start.pop();
            start.extend_from_slice(b",\"value\":[");
            let chunks = std::sync::Arc::new(written.chunks);
            let write = move |w: &mut dyn std::io::Write| -> std::io::Result<()> {
                w.write_all(&start)?;
                for chunk in chunks.iter() {
                    w.write_all(chunk)?;
                }
                w.write_all(b"]}")
            };
            return Ok(Reply::new(200, crate::rest::Body::Stream(std::sync::Arc::new(write))));
        }
        let paged = if self.in_order {
            QueryOptions { filter: None, skip: None, top: None, ..self.opts.clone() }
        } else {
            QueryOptions { filter: None, ..self.opts.clone() }
        };
        let items = crate::process::query_json(self.items, &paged)?;
        let mut out = Map::new();
        out.insert("@odata.context".into(), context.into());
        if self.opts.count {
            out.insert("@odata.count".into(), self.matched.into());
        }
        out.insert("value".into(), Value::Array(items.into_iter().map(Value::Object).collect()));
        Ok(Reply::json(200, Value::Object(out)))
    }
}

/// Entries written out as text, comma separated, in pieces of about
/// `WRITTEN_PIECE` bytes (one list grown to hold them all held up to
/// twice their size).
#[derive(Default)]
struct Written {
    chunks: Vec<Vec<u8>>,
    any: bool,
}

/// About how many bytes each piece of `Written` holds.
const WRITTEN_PIECE: usize = 1 << 16;

impl Written {
    fn push(&mut self, m: &Map<String, Value>) {
        if self.chunks.last().is_none_or(|c| c.len() >= WRITTEN_PIECE - 1024) {
            self.chunks.push(Vec::with_capacity(WRITTEN_PIECE));
        }
        let chunk = self.chunks.last_mut().expect("a piece");
        if std::mem::replace(&mut self.any, true) {
            chunk.push(b',');
        }
        // (A map of text keys is always written.)
        let _ = serde_json::to_writer(&mut *chunk, m);
    }
}

/// Most entries a transaction log query gathers (narrow it with `$filter`).
const MAX_ENTRIES: usize = 1_000_000;

/// Entries an ordered page gathers beyond twice its size before the ones
/// that cannot be on it are let go.
const PRUNE_SLACK: usize = 1024;

/// The cell changes still in the write-ahead logs, with only what a log
/// record holds: `LSN` (and `Shard` for a shard's log), `TimeStamp`,
/// `Cube`, `Tuple`, `NewValue` (or `Increment` for an amount added), `User`,
/// and `OldValue` where the write logged it (`Engine.LogOldValues`).
/// No transaction log is kept beside them: what a checkpoint has covered is
/// gone. `$filter` is applied while the logs are read.
fn transaction_entries(db: &mut dyn Backend, opts: &QueryOptions, prefix: &str, count_only: bool) -> R<Reply> {
    let database = db.database().cloned().ok_or_else(|| bad_request("not available inside a change set"))?;
    let mut gather = Gather::new(opts, MAX_ENTRIES, !count_only);
    // The latest by time or by LSN, a page of them, nothing filtered or
    // counted: only the end of each log can be on the page.
    let by = match opts.orderby.as_slice() {
        [(crate::filter::Expr::Path(p), true)] => match p.as_slice() {
            [name] if name == "TimeStamp" => Some(true),
            [name] if name == "LSN" => Some(false),
            _ => None,
        },
        _ => None,
    };
    let latest = gather.keep.zip(by).filter(|_| opts.filter.is_none() && !opts.count);
    let mut visit = |c: saltydb_core::LoggedChange| {
        let mut m = Map::new();
        m.insert("LSN".into(), c.lsn.into());
        if let Some(shard) = c.shard {
            m.insert("Shard".into(), shard.into());
        }
        m.insert("TimeStamp".into(), crate::rest::iso_us(c.time_us).into());
        m.insert("Cube".into(), c.cube.into());
        m.insert("Tuple".into(), c.tuple.into());
        let value = match c.value {
            CellValue::Number(x) => crate::rest::num(x),
            CellValue::String(s) => json!(s),
        };
        m.insert(if c.increment { "Increment" } else { "NewValue" }.into(), value);
        // (Logged with `Engine.LogOldValues` only.)
        if let Some(old) = c.old_value {
            let old = match old {
                CellValue::Number(x) => crate::rest::num(x),
                CellValue::String(s) => json!(s),
            };
            m.insert("OldValue".into(), old);
        }
        // (Only when the log knows: changes no user made have none.)
        if let Some(user) = c.user {
            m.insert("User".into(), user.into());
        }
        gather.offer(m)
    };
    match latest {
        Some((most, by_time)) => database.logged_changes_latest(most, by_time, &mut visit),
        None => database.logged_changes(&mut visit),
    }
    .map_err(Reply::from)?;
    gather.finish(&format!("{prefix}$metadata#TransactionLogEntries"), |most| {
        bad_request(format!("more than {most} entries: narrow the query with $filter (on LSN or TimeStamp)"))
    })
}

/// The most entries of the event log one request is answered from: the
/// latest. (The log's files are never pruned by the server; every line of
/// all of them was read, each file whole, and made an entry for every
/// request: the memory of a server grew with its age.)
const MESSAGE_ENTRIES: usize = 100_000;

/// The server's event log, oldest first: of its latest `MESSAGE_ENTRIES`
/// lines, the entries whose message `wanted` takes, each given to `visit`
/// until it answers false. An entry's `ID` is its line in the whole log.
/// (The lines are counted first and only the latest are read into
/// entries: the latest 100,000 were made into maps and held, then
/// filtered.)
fn message_entries(wanted: impl FnMut(&Value) -> bool, visit: impl FnMut(Map<String, Value>) -> bool) {
    if let Some(log) = EVENT_LOG.get() {
        message_entries_in(&log.directory, MESSAGE_ENTRIES, wanted, visit);
    }
}

fn entry_is_for_database(entry: &Value, database: &str) -> bool {
    entry
        .get("fields")
        .and_then(|f| f.get("database"))
        .and_then(Value::as_str)
        .is_some_and(|db| db.eq_ignore_ascii_case(database))
}

/// `message_entries` of the event log in `directory`, of its latest `most`
/// lines. (A line that is not text is passed over, not the end of its
/// file: the lines after it are counted, so they keep their numbers.)
fn message_entries_in(
    directory: &std::path::Path,
    most: usize,
    mut wanted: impl FnMut(&Value) -> bool,
    mut visit: impl FnMut(Map<String, Value>) -> bool,
) {
    use std::io::{BufRead, Read};
    let files = event_log_files(directory).unwrap_or_default();
    let lines_of = |f: &PathBuf| -> usize {
        let Ok(mut file) = std::fs::File::open(f) else { return 0 };
        let (mut lines, mut last) = (0, b'\n');
        let mut buf = vec![0u8; 1 << 16];
        while let Ok(n) = file.read(&mut buf) {
            if n == 0 {
                break;
            }
            lines += buf[..n].iter().filter(|b| **b == b'\n').count();
            last = buf[n - 1];
        }
        lines + usize::from(last != b'\n')
    };
    let counts: Vec<usize> = files.iter().map(lines_of).collect();
    let first = counts.iter().sum::<usize>().saturating_sub(most);
    let (mut id, mut start) = (0usize, 0usize);
    for (f, count) in files.iter().zip(counts) {
        // (A file's lines are numbered from those counted before it, even
        // where one of those could not be read to its end.)
        id = id.max(start);
        start += count;
        let Ok(file) = std::fs::File::open(f) else { continue };
        for line in std::io::BufReader::new(file).split(b'\n') {
            let Ok(line) = line else { break };
            id += 1;
            if id <= first {
                continue;
            }
            let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
            if !wanted(&v) {
                continue;
            }
            let mut message = v["fields"]["message"].as_str().unwrap_or_default().to_string();
            if let Some(fields) = v["fields"].as_object() {
                for (k, x) in fields {
                    if k != "message" {
                        message.push_str(&format!(" {k}={}", x.as_str().map_or_else(|| x.to_string(), str::to_string)));
                    }
                }
            }
            let mut m = Map::new();
            m.insert("ID".into(), (id - 1).into());
            m.insert("ThreadID".into(), 0.into());
            m.insert("SessionID".into(), 0.into());
            m.insert("Level".into(), level_name(v["level"].as_str().unwrap_or("info")).into());
            m.insert("TimeStamp".into(), v["timestamp"].as_str().unwrap_or_default().into());
            m.insert("Logger".into(), v["target"].as_str().unwrap_or_default().into());
            m.insert("Message".into(), message.trim().into());
            if !visit(m) {
                return;
            }
        }
    }
}

fn logger_json(name: &str) -> Value {
    if let Some((name, switch)) = switch_of(name) {
        let level = if saltydb_core::diagnostics::on(switch) { "Debug" } else { "Off" };
        return json!({ "Name": name, "Level": level });
    }
    let levels = LEVELS.lock().unwrap_or_else(|e| e.into_inner());
    let base = EVENT_LOG.get().map_or("info", |l| l.base.as_str());
    let level = levels.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map_or(base, |(_, l)| l.as_str());
    json!({ "Name": name, "Level": level_name(level) })
}

fn loggers(method: &str, segs: &[Segment], body: &[u8], prefix: &str) -> R<Reply> {
    match (method, segs) {
        ("GET", [s]) if s.key.is_none() => {
            let value: Vec<Value> =
                LOGGERS.iter().chain(SWITCHES.iter().map(|(n, _)| n)).map(|n| logger_json(n)).collect();
            Ok(Reply::json(200, json!({ "@odata.context": format!("{prefix}$metadata#Loggers"), "value": value })))
        }
        ("GET", [s]) => {
            let name = s.key_text().unwrap_or_default();
            let name = LOGGERS
                .iter()
                .chain(SWITCHES.iter().map(|(n, _)| n))
                .find(|n| n.eq_ignore_ascii_case(name))
                .ok_or_else(|| Reply::error(404, "278", format!("Logger '{name}' does not exist.")))?;
            let mut v = logger_json(name);
            crate::rest::prepend_context(&mut v, format!("{prefix}$metadata#Loggers/$entity"));
            Ok(Reply::json(200, v))
        }
        ("PATCH", [s]) if switch_of(s.key_text().unwrap_or_default()).is_some() => {
            let (_, switch) = switch_of(s.key_text().unwrap_or_default()).expect("matched above");
            let v: Value = serde_json::from_slice(body).map_err(|e| bad_request(e.to_string()))?;
            let level = v
                .get("Level")
                .and_then(Value::as_str)
                .and_then(tracing_level)
                .ok_or_else(|| bad_request("'Level' must be Off, Fatal, Error, Warning, Info or Debug"))?;
            saltydb_core::diagnostics::set(switch, level == "debug" || level == "trace");
            // (Its lines reach the event log whatever its other levels.)
            if let Some(log) = EVENT_LOG.get() {
                let levels = LEVELS.lock().unwrap_or_else(|e| e.into_inner());
                (log.set_filter)(&filter_of(&levels, &log.base)).map_err(bad_request)?;
            }
            Ok(Reply::no_content())
        }
        ("PATCH", [s]) => {
            let name = s.key_text().unwrap_or_default();
            let name = *LOGGERS
                .iter()
                .find(|n| n.eq_ignore_ascii_case(name))
                .ok_or_else(|| Reply::error(404, "278", format!("Logger '{name}' does not exist.")))?;
            let v: Value = serde_json::from_slice(body).map_err(|e| bad_request(e.to_string()))?;
            let level = v
                .get("Level")
                .and_then(Value::as_str)
                .and_then(tracing_level)
                .ok_or_else(|| bad_request("'Level' must be Off, Fatal, Error, Warning, Info or Debug"))?;
            let log = EVENT_LOG.get().ok_or_else(|| bad_request("the event log is not running"))?;
            let filter = {
                let mut levels = LEVELS.lock().unwrap_or_else(|e| e.into_inner());
                levels.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
                levels.push((name.to_string(), level.to_string()));
                filter_of(&levels, &log.base)
            };
            (log.set_filter)(&filter).map_err(bad_request)?;
            Ok(Reply::no_content())
        }
        _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
    }
}

/// The event log's files in `directory`, oldest first (by name: one a day,
/// named after it), without the copies `forget_name_in` writes beside them
/// (one being written, or left by a server that stopped in it, repeated the
/// lines of its file and, the newest by time, stood for the newest file).
pub(crate) fn event_log_files(directory: &std::path::Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(directory)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("saltydb-events")))
        .filter(|p| !p.extension().is_some_and(|x| x == "rewritten"))
        .collect();
    files.sort();
    Ok(files)
}

/// What the event log's files are named before their date
/// (`saltydb-events.ndjson.2026-12-15`, one a day, UTC).
pub const EVENT_LOG_PREFIX: &str = "saltydb-events.ndjson";

/// Held while ForgetUser rewrites the event log's files: they are not
/// pruned meanwhile (see `PrunedEventLog`).
static REWRITING: Mutex<()> = Mutex::new(());

/// The day (counted from 1970-01-01) in the name of a file of the event
/// log, or of the copy ForgetUser writes beside one
/// (`<prefix>.2026-12-15.rewritten`); `None` for any other name.
fn day_of_event_log(name: &str) -> Option<i64> {
    let rest = name.strip_prefix(EVENT_LOG_PREFIX)?.strip_prefix('.')?;
    let date = rest.strip_suffix(".rewritten").unwrap_or(rest);
    let b = date.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let part = |r: std::ops::Range<usize>| -> Option<u32> {
        b[r.clone()].iter().all(u8::is_ascii_digit).then(|| date[r].parse().ok())?
    };
    let (y, m, d) = (i64::from(part(0..4)?), part(5..7)?, part(8..10)?);
    let day = saltydb_core::time::days_from_civil(y, m, d);
    (saltydb_core::time::civil_from_days(day) == (y, m, d)).then_some(day)
}

/// Removes the files of the event log in `directory` (and copies
/// ForgetUser left beside them) whose name's date is `keep_days` or more
/// days before `today`: today's file and the `keep_days - 1` before it are
/// kept. By the name, not the file's times: ForgetUser puts a rewritten
/// file in place of its own, with the times of a new file. Files of other
/// names are left. The files removed.
fn prune_event_log_in(directory: &std::path::Path, keep_days: u32, today: i64) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else { return Vec::new() };
    let mut removed = Vec::new();
    for path in entries.flatten().map(|e| e.path()) {
        let day = path.file_name().and_then(|n| n.to_str()).and_then(day_of_event_log);
        if day.is_some_and(|day| today - day >= i64::from(keep_days)) && std::fs::remove_file(&path).is_ok() {
            removed.push(path);
        }
    }
    removed
}

/// The event log's writer, which removes the files older than
/// `Logging.KeepDays` by the date in their names (`prune_event_log_in`):
/// when it is made, and at the first line written each day (as the
/// writer within begins the day's file). Never while ForgetUser rewrites
/// the files: then at the next line after it.
pub struct PrunedEventLog<W> {
    inner: W,
    directory: PathBuf,
    keep_days: u32,
    /// The day the files were last pruned.
    pruned: Option<i64>,
    /// Seconds since the Unix epoch (the tests: a day that comes).
    clock: fn() -> u64,
}

impl<W> PrunedEventLog<W> {
    /// `inner` writing into `directory`, its files kept `keep_days` (`0`:
    /// all are kept).
    pub fn new(inner: W, directory: PathBuf, keep_days: u32) -> PrunedEventLog<W> {
        Self::with_clock(inner, directory, keep_days, saltydb_core::time::now_secs)
    }

    fn with_clock(inner: W, directory: PathBuf, keep_days: u32, clock: fn() -> u64) -> PrunedEventLog<W> {
        let mut log = PrunedEventLog { inner, directory, keep_days, pruned: None, clock };
        log.prune();
        log
    }

    fn prune(&mut self) {
        let today = ((self.clock)() / 86_400) as i64;
        if self.keep_days == 0 || self.pruned == Some(today) {
            return;
        }
        let _held = match REWRITING.try_lock() {
            Ok(held) => held,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return,
        };
        prune_event_log_in(&self.directory, self.keep_days, today);
        self.pruned = Some(today);
    }
}

impl<W: std::io::Write> std::io::Write for PrunedEventLog<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.prune();
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Replaces a name by `stand_in` in the event log's files the server no
/// longer writes to (see `forget_name_in`): the lines changed, and the
/// file left. Nothing without an event log.
pub fn forget_name(name: &str, stand_in: &str) -> std::io::Result<(usize, Option<PathBuf>)> {
    match EVENT_LOG.get() {
        Some(log) => forget_name_in(&log.directory, name, stand_in),
        None => Ok((0, None)),
    }
}

/// Replaces a name by `stand_in` wherever it stands alone in the text of
/// the event log's files in `directory` (each line's text values, or the
/// line where it is no JSON), every file but the newest: the server writes
/// on into that one (it is put aside each day), and it is given back as
/// left. The lines changed.
fn forget_name_in(
    directory: &std::path::Path,
    name: &str,
    stand_in: &str,
) -> std::io::Result<(usize, Option<PathBuf>)> {
    // (Not pruned meanwhile.)
    let _held = REWRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut files = event_log_files(directory)?;
    let left = files.pop();
    Ok((forget_name_in_files(files, name, stand_in, |_| ())?, left))
}

/// `forget_name_in` for the files listed. A file may be removed while
/// these are rewritten (by hand, or by another server's writer in the same
/// folder; this server's waits, `PrunedEventLog`): a file gone since it was listed has nothing
/// left to replace and is passed over (it failed the request, a copy left
/// beside where it was), and one gone while it was read is not put back by
/// its rewritten copy. `before_replacing` is told each file about to be
/// replaced (the tests: a file removed just then).
fn forget_name_in_files(
    files: Vec<PathBuf>,
    name: &str,
    stand_in: &str,
    before_replacing: impl Fn(&std::path::Path),
) -> std::io::Result<usize> {
    use std::io::{BufRead, Write};
    fn scrub(v: &mut Value, name: &str, stand_in: &str) -> bool {
        match v {
            Value::String(s) => match replace_text(s, name, stand_in) {
                Some(r) => {
                    *s = r;
                    true
                }
                None => false,
            },
            Value::Array(items) => items.iter_mut().fold(false, |any, x| scrub(x, name, stand_in) | any),
            Value::Object(map) => map.values_mut().fold(false, |any, x| scrub(x, name, stand_in) | any),
            _ => false,
        }
    }
    let mut changed = 0;
    for file in files {
        let read = match std::fs::File::open(&file) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let made = file.with_extension(format!(
            "{}.rewritten",
            file.extension().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default()
        ));
        let mut out = std::io::BufWriter::with_capacity(1 << 16, std::fs::File::create(&made)?);
        let before = changed;
        for line in std::io::BufReader::new(read).split(b'\n') {
            let line = line?;
            let text = String::from_utf8_lossy(&line);
            let new = match serde_json::from_str::<Value>(&text) {
                Ok(mut v) => scrub(&mut v, name, stand_in).then(|| v.to_string()),
                Err(_) => replace_text(&text, name, stand_in),
            };
            match new {
                Some(new) => {
                    changed += 1;
                    out.write_all(new.as_bytes())?;
                }
                None => out.write_all(&line)?,
            }
            out.write_all(b"\n")?;
        }
        let out = out.into_inner().map_err(|e| e.into_error())?;
        if changed == before {
            drop(out);
            std::fs::remove_file(&made)?;
            continue;
        }
        out.sync_all()?;
        drop(out);
        before_replacing(&file);
        if !file.exists() {
            std::fs::remove_file(&made)?;
            changed = before;
            continue;
        }
        // (A file a scanner or a backup agent holds a moment is waited out.)
        saltydb_core::wal::rename_over(&made, &file)?;
    }
    Ok(changed)
}

/// `text` with `name` replaced where it stands alone (see
/// `audit::replace_name`), read as written or, where it is not found so,
/// with its percent escapes decoded: the access line's path is the one the
/// client sent (`Users(%27ann%27)`, `Users('Jo%20Doe')`).
fn replace_text(text: &str, name: &str, stand_in: &str) -> Option<String> {
    saltydb_core::audit::replace_name(text, name, stand_in).or_else(|| {
        let decoded = crate::odata::percent_decode(text, false).ok().filter(|d| d != text)?;
        saltydb_core::audit::replace_name(&decoded, name, stand_in)
    })
}

#[cfg(test)]
mod message_tests {
    use super::*;

    /// The tests that take `REWRITING`, one at a time (one that prunes
    /// waits for none of them).
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static SERIAL: Mutex<()> = Mutex::new(());
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn day(date: &str) -> i64 {
        day_of_event_log(&format!("{EVENT_LOG_PREFIX}.{date}")).unwrap()
    }

    /// Gives a file the times (written, and made where they can be set) of
    /// `secs` since the Unix epoch.
    fn set_times(path: &std::path::Path, secs: u64) {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        let times = std::fs::FileTimes::new().set_modified(t).set_accessed(t);
        #[cfg(windows)]
        let times = std::os::windows::fs::FileTimesExt::set_created(times, t);
        std::fs::OpenOptions::new().write(true).open(path).unwrap().set_times(times).unwrap();
    }

    /// Regression (robustness X15): the event log's files were pruned by
    /// the writer's count of files by the times they were made, and the
    /// files ForgetUser had rewritten (put in place of their own, made
    /// anew) outlived `Logging.KeepDays` by up to as long again while older
    /// ones went first. They are pruned by the dates in their names, whatever
    /// their times, a copy ForgetUser left with them; other files are left.
    #[test]
    fn the_event_log_is_pruned_by_the_dates_in_its_names() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let name = |date: &str| format!("{EVENT_LOG_PREFIX}.{date}");
        let write = |file: &str| std::fs::write(dir.path().join(file), "{\"fields\":{\"user\":\"ann\"}}\n").unwrap();
        // (Old by name, made now; new by name, made and written long ago.)
        for f in [
            name("2026-11-14"),
            name("2026-11-15"),
            name("2026-11-16"),
            name("2026-12-14"),
            name("2026-12-15"),
            name("2026-11-01.rewritten"),
            name("2026-02-30"),
            name("2026-11-01.bak"),
            name("2026-11-1"),
            format!("{EVENT_LOG_PREFIX}-2026-11-01"),
            "saltydb-events.2026-11-01.log".into(),
            "other.txt".into(),
        ] {
            write(&f);
        }
        // ForgetUser rewrites every file but today's: they are made anew.
        let (changed, _) = forget_name_in(dir.path(), "ann", "erased-1").unwrap();
        assert_eq!(changed, 9);
        set_times(&dir.path().join(name("2026-12-14")), 86_400);
        set_times(&dir.path().join(name("2026-11-16")), 86_400);
        let mut removed = prune_event_log_in(dir.path(), 30, day("2026-12-15"));
        removed.sort();
        let gone: Vec<PathBuf> =
            [name("2026-11-01.rewritten"), name("2026-11-14"), name("2026-11-15")].map(|f| dir.path().join(f)).into();
        assert_eq!(removed, gone);
        let mut left: Vec<String> =
            std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        let mut kept = vec![
            name("2026-11-16"),
            name("2026-12-14"),
            name("2026-12-15"),
            name("2026-02-30"),
            name("2026-11-01.bak"),
            name("2026-11-1"),
            format!("{EVENT_LOG_PREFIX}-2026-11-01"),
            "saltydb-events.2026-11-01.log".into(),
            "other.txt".into(),
        ];
        kept.sort();
        assert_eq!(left, kept);
    }

    static NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn now() -> u64 {
        NOW.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The event log's writer prunes when it is made and at the first line
    /// of each day, never while ForgetUser rewrites the files (then at the
    /// next line after it).
    #[test]
    fn the_event_log_is_pruned_as_it_starts_and_as_each_day_begins() {
        let _serial = serial();
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let file = |date: &str| dir.path().join(format!("{EVENT_LOG_PREFIX}.{date}"));
        let at = |date: &str| NOW.store(day(date) as u64 * 86_400 + 3600, std::sync::atomic::Ordering::SeqCst);
        for date in ["2026-12-01", "2026-12-02", "2026-12-03"] {
            std::fs::write(file(date), "").unwrap();
        }
        at("2026-12-03");
        let mut log = PrunedEventLog::with_clock(Vec::new(), dir.path().to_path_buf(), 2, now);
        assert!(!file("2026-12-01").exists(), "pruned as it starts");
        assert!(file("2026-12-02").exists());
        log.write_all(b"a\n").unwrap();
        assert!(file("2026-12-02").exists());
        at("2026-12-04");
        {
            let _rewriting = REWRITING.lock().unwrap();
            log.write_all(b"b\n").unwrap();
            assert!(file("2026-12-02").exists(), "not while the files are rewritten");
        }
        log.write_all(b"c\n").unwrap();
        assert!(!file("2026-12-02").exists(), "pruned as the day begins");
        assert!(file("2026-12-03").exists());
        assert_eq!(log.inner, b"a\nb\nc\n");
        // (A file of a day past that comes later the same day waits for the
        // next.)
        std::fs::write(file("2026-12-01"), "").unwrap();
        log.write_all(b"d\n").unwrap();
        assert!(file("2026-12-01").exists());
        // (`Logging.KeepDays` 0: all are kept.)
        let mut all = PrunedEventLog::with_clock(Vec::new(), dir.path().to_path_buf(), 0, now);
        all.write_all(b"e\n").unwrap();
        assert!(file("2026-12-01").exists());
    }

    /// A file of the event log another program holds for a moment is
    /// rewritten once it is let go, not refused.
    #[test]
    fn a_name_is_replaced_in_an_event_log_held_for_a_moment() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("saltydb-events.ndjson.2026-12-01");
        std::fs::write(&file, "{\"fields\":{\"user\":\"ann\"}}\n").unwrap();
        std::fs::write(dir.path().join("saltydb-events.ndjson.2026-12-02"), "").unwrap();
        // (Held a moment without leave to replace it, as a scanner or a
        // backup agent holds a file on Windows; elsewhere a held file is
        // replaced at once.)
        #[cfg(windows)]
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap()
        };
        #[cfg(not(windows))]
        let held = std::fs::File::open(&file).unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(held);
        });
        let (changed, _) = forget_name_in(dir.path(), "ann", "erased-1").unwrap();
        holder.join().unwrap();
        assert_eq!(changed, 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"fields\":{\"user\":\"erased-1\"}}\n");
    }

    /// A name is replaced in every file of the event log but the one being
    /// written, in a line's text values (a field, the message) or in a line
    /// that is no JSON; other lines and names are left as they were.
    #[test]
    fn a_name_is_replaced_in_the_event_logs_put_aside() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write(
            "saltydb-events.ndjson.2026-12-01",
            "{\"fields\":{\"message\":\"request\",\"user\":\"Ann\"}}\n{\"fields\":{\"message\":\"started\"}}\nnot json: ann left\n\
             {\"fields\":{\"path\":\"/api/v1/Users(%27ann%27)\"}}\n",
        );
        write("saltydb-events.ndjson.2026-12-02", "{\"fields\":{\"message\":\"Joanna, annex\"}}\n");
        write("saltydb-events.ndjson.2026-12-03", "{\"fields\":{\"user\":\"ann\"}}\n");
        write("other.txt", "ann\n");
        let (changed, left) = forget_name_in(dir.path(), "ANN", "erased-1").unwrap();
        assert_eq!(changed, 3);
        assert_eq!(left.unwrap().file_name().unwrap(), "saltydb-events.ndjson.2026-12-03");
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(
            read("saltydb-events.ndjson.2026-12-01"),
            "{\"fields\":{\"message\":\"request\",\"user\":\"erased-1\"}}\n{\"fields\":{\"message\":\"started\"}}\nnot json: erased-1 left\n\
             {\"fields\":{\"path\":\"/api/v1/Users('erased-1')\"}}\n"
        );
        assert_eq!(read("saltydb-events.ndjson.2026-12-02"), "{\"fields\":{\"message\":\"Joanna, annex\"}}\n");
        assert_eq!(read("saltydb-events.ndjson.2026-12-03"), "{\"fields\":{\"user\":\"ann\"}}\n");
        assert_eq!(read("other.txt"), "ann\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4, "no file left behind");
    }

    /// Regression (robustness X15): the event log's writer removes its
    /// oldest files as a day begins, which may be while ForgetUser rewrites
    /// them. A file removed after the files were listed failed the request
    /// (its audit log and annotations already rewritten) and left a copy
    /// beside where it was; one removed while it was read was put back by
    /// its rewritten copy. Both are passed over, their lines not counted,
    /// and the other files are rewritten.
    #[test]
    fn an_event_log_removed_while_names_are_replaced_is_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        let file = |day: u32| dir.path().join(format!("saltydb-events.ndjson.2026-12-0{day}"));
        for day in 1..=4 {
            std::fs::write(file(day), "{\"fields\":{\"user\":\"ann\"}}\n").unwrap();
        }
        let mut files = event_log_files(dir.path()).unwrap();
        assert_eq!(files.pop(), Some(file(4)));
        // (The first removed after it was listed, the second as its copy
        // is about to replace it.)
        std::fs::remove_file(file(1)).unwrap();
        let removed = |f: &std::path::Path| {
            if f == file(2) {
                std::fs::remove_file(f).unwrap();
            }
        };
        let changed = forget_name_in_files(files, "ann", "erased-1", removed).unwrap();
        assert_eq!(changed, 1);
        assert_eq!(std::fs::read_to_string(file(3)).unwrap(), "{\"fields\":{\"user\":\"erased-1\"}}\n");
        assert_eq!(event_log_files(dir.path()).unwrap(), [file(3), file(4)], "a removed file is not put back");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2, "no copy left behind");
    }

    /// An event log entry's `ID` is its line in the whole log, and only the
    /// latest lines are read: a line that is not text (or not an entry) is
    /// passed over and the lines after it, in its file and the next, keep
    /// their numbers.
    #[test]
    fn an_entry_is_numbered_by_its_line_in_the_whole_log() {
        let dir = tempfile::tempdir().unwrap();
        let line = |i: usize| {
            format!("{{\"level\":\"INFO\",\"fields\":{{\"message\":\"m{i}\"}},\"target\":\"t\"}}\n").into_bytes()
        };
        let mut first = Vec::new();
        first.extend(line(0));
        first.extend(b"\xff\xfe not text\n");
        first.extend(line(2));
        first.extend(b"not an entry\r\n");
        first.extend(line(4));
        std::fs::write(dir.path().join("saltydb-events.2026-12-01.log"), first).unwrap();
        let mut second = line(5);
        second.extend(line(6));
        // (The last line, still being written: no line end yet.)
        second.extend(&line(7)[..line(7).len() - 1]);
        std::fs::write(dir.path().join("saltydb-events.2026-12-02.log"), second).unwrap();
        let read = |most: usize| {
            let mut out = Vec::new();
            message_entries_in(
                dir.path(),
                most,
                |_| true,
                |m| {
                    out.push((m["ID"].as_u64().unwrap(), m["Message"].as_str().unwrap().to_string()));
                    true
                },
            );
            out
        };
        let all: Vec<(u64, String)> = [0, 2, 4, 5, 6, 7].iter().map(|i| (*i as u64, format!("m{i}"))).collect();
        assert_eq!(read(100), all);
        assert_eq!(read(4), all[2..]);
        assert_eq!(read(2), all[4..]);
    }

    /// Regression: the copy ForgetUser writes beside a day's file (being
    /// written, or left by a server that stopped in it) was read as a file
    /// of the log: its lines listed twice, the IDs after them moved, and,
    /// newer by time than today's file, taken for the newest by reports.
    #[test]
    fn a_rewritten_copy_is_no_file_of_the_event_log() {
        let dir = tempfile::tempdir().unwrap();
        let line = |m: &str| format!("{{\"level\":\"INFO\",\"fields\":{{\"message\":\"{m}\"}},\"target\":\"t\"}}\n");
        let first = dir.path().join("saltydb-events.ndjson.2026-12-01");
        let newest = dir.path().join("saltydb-events.ndjson.2026-12-02");
        std::fs::write(&first, line("a")).unwrap();
        std::fs::write(&newest, line("b")).unwrap();
        std::fs::write(dir.path().join("saltydb-events.ndjson.2026-12-01.rewritten"), line("a")).unwrap();
        let files = event_log_files(dir.path()).unwrap();
        assert_eq!(files, [first, newest]);
        let mut seen = Vec::new();
        message_entries_in(
            dir.path(),
            100,
            |_| true,
            |m| {
                seen.push((m["ID"].as_u64().unwrap(), m["Message"].as_str().unwrap().to_string()));
                true
            },
        );
        assert_eq!(seen, [(0, "a".to_string()), (1, "b".to_string())]);
    }

    /// Regression [Sec-S12]: filtering `MessageLogEntries` for a non-default
    /// database matches the structured JSON `fields.database` attribute (case-insensitively,
    /// including names with hyphens/spaces) and cannot be spoofed by `database=<target>`
    /// embedded inside another database's message or object name.
    #[test]
    fn message_log_database_filter_is_structured_and_unspoofable() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("saltydb-events.ndjson.2026-12-10");
        let lines = [
            // Genuine entry for tenant "Sales-DB"
            r#"{"level":"INFO","target":"saltydb_server","fields":{"message":"cube created","database":"Sales-DB","cube":"Rev"}}"#,
            // Spoof attempt from tenant "Other" putting `database=Sales-DB` inside message / cube name
            r#"{"level":"INFO","target":"saltydb_server","fields":{"message":"spoof database=Sales-DB","database":"Other","cube":"x database=Sales-DB"}}"#,
            // Server-wide line with no database field
            r#"{"level":"INFO","target":"saltydb_server","fields":{"message":"server started"}}"#,
        ];
        std::fs::write(&log, format!("{}\n", lines.join("\n"))).unwrap();

        let mut seen = Vec::new();
        message_entries_in(
            dir.path(),
            100,
            |v| entry_is_for_database(v, "sales-db"),
            |m| {
                seen.push(m["Message"].as_str().unwrap().to_string());
                true
            },
        );
        assert_eq!(seen.len(), 1, "expected only genuine Sales-DB log entry, got: {seen:?}");
        assert!(seen[0].contains("cube created"), "{seen:?}");
    }
}
