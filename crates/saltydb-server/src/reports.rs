//! Fault reports: what the server writes down when something goes wrong
//! that nobody was watching, and how that reaches someone.
//!
//! What is reported:
//! - **A panic.** The message, where it was, the stack, the thread. (A
//!   release build ends there: the report is on disk before it does.)
//! - **A run that ended without being stopped**: a crash no code of the
//!   server's saw (a fault in native code, the stack running out, memory
//!   running out, the process killed, the machine going down). A marker
//!   file is there while the server runs; the next start finds it and
//!   reports the run, with the last lines of its event log.
//! - **An error the server logged**: every event logged at the error
//!   level, once an hour per message.
//! - **A stall**: no request being taken for `StallSeconds`.
//! - **A deadlock**: transactions waiting for each other's locks; the
//!   engine finds the cycle (`saltydb_core::deadlock`) and the one that
//!   closed it gives up.
//!
//! Every report carries the version, the machine, how long the server had
//! been running, the last events logged and the requests running at the
//! time: no request body and no cell value.
//!
//! A report is a JSON file, written before anything else is tried. With
//! `Email` or `Webhook` configured it is written to `outbox` and moved out
//! once sent; a sending that fails is tried again, later and later, and
//! at the next start (which is when the report of a panic is sent).

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, RwLock};
use serde_json::{json, Map, Value};

use crate::config::{Config, ReportingConfig};

/// Events remembered for the next report.
const RECENT_EVENTS: usize = 200;
/// The longest an event's line is kept at.
const EVENT_CHARS: usize = 2000;
/// A message is reported again after this long.
const SAME_AGAIN: Duration = Duration::from_secs(3600);
/// How long a report waits for the list of running requests (the list's
/// lock may be held by what is being reported).
const CONTEXT_WAIT: Duration = Duration::from_secs(2);
/// The longest wait between two tries of a sending that fails.
const LONGEST_WAIT: Duration = Duration::from_secs(3600);
const MARKER: &str = "running.json";

/// What the server adds to a report about itself: its databases and, when
/// asked for (the argument), the requests running.
pub type Context = Box<dyn Fn(bool) -> Value + Send + Sync>;

pub struct Reporter {
    cfg: ReportingConfig,
    dir: PathBuf,
    started: Instant,
    counter: AtomicU64,
    recent: Mutex<VecDeque<String>>,
    /// When each message was last reported, by its hash.
    seen: Mutex<HashMap<u64, Instant>>,
    /// When the reports of the last hour that count against
    /// `MaxPerHour` were written.
    window: Mutex<VecDeque<Instant>>,
    /// Errors and stalls not reported since the last report.
    suppressed: AtomicU64,
    context: RwLock<Option<Arc<Context>>>,
    /// Set and signalled when a report is waiting to be sent.
    wake: (Mutex<bool>, Condvar),
    /// One sending at a time.
    sending: Mutex<()>,
    /// Sendings that failed, by file: how often, and when to try again.
    failed: Mutex<HashMap<String, (u32, Instant)>>,
    /// Milliseconds after `started` at which requests were last being
    /// taken (0: not yet).
    beat: AtomicU64,
    stalled: AtomicBool,
}

static REPORTER: OnceLock<Arc<Reporter>> = OnceLock::new();

use saltydb_core::time::now_secs as now;

/// `2026-11-19T11:09:05Z`.
fn stamp(secs: u64) -> String {
    saltydb_core::time::utc(secs as i64).iso()
}

/// The machine's name, as far as the environment tells it.
pub fn host_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|n| n.trim().to_string())
        .unwrap_or_default()
}

fn cut(s: &str, chars: usize) -> String {
    match s.char_indices().nth(chars) {
        Some((at, _)) => format!("{}...", &s[..at]),
        None => s.to_string(),
    }
}

impl Reporter {
    pub fn new(cfg: &Config) -> std::io::Result<Arc<Reporter>> {
        let dir = cfg.reporting.directory.clone().unwrap_or_else(|| cfg.logging.directory.join("reports"));
        std::fs::create_dir_all(dir.join("outbox"))?;
        Ok(Arc::new(Reporter {
            cfg: cfg.reporting.clone(),
            dir,
            started: Instant::now(),
            counter: AtomicU64::new(0),
            recent: Mutex::new(VecDeque::new()),
            seen: Mutex::new(HashMap::new()),
            window: Mutex::new(VecDeque::new()),
            suppressed: AtomicU64::new(0),
            context: RwLock::new(None),
            wake: (Mutex::new(false), Condvar::new()),
            sending: Mutex::new(()),
            failed: Mutex::new(HashMap::new()),
            beat: AtomicU64::new(0),
            stalled: AtomicBool::new(false),
        }))
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }

    fn delivers(&self) -> bool {
        self.cfg.email.is_some() || self.cfg.webhook.is_some()
    }

    /// The report of something that happened now. `waited`: what the
    /// server says of itself is asked for on another thread and given up
    /// on after a moment (for a panic, which may hold what that reads).
    pub fn build(&self, kind: &str, summary: &str, detail: Value, waited: bool) -> Value {
        let time = now();
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        let mut r = Map::new();
        r.insert("Id".into(), json!(format!("R{time:x}{:04x}{n:02x}", std::process::id() & 0xffff)));
        r.insert("Kind".into(), json!(kind));
        r.insert("Time".into(), json!(stamp(time)));
        r.insert("Summary".into(), json!(cut(summary, 500)));
        r.insert("Deployment".into(), json!(self.cfg.deployment));
        r.insert("Host".into(), json!(host_name()));
        r.insert("Version".into(), json!(env!("CARGO_PKG_VERSION")));
        r.insert("System".into(), json!(format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)));
        r.insert("Processors".into(), json!(std::thread::available_parallelism().map_or(0, usize::from)));
        r.insert("ProcessId".into(), json!(std::process::id()));
        r.insert("UptimeSeconds".into(), json!(self.started.elapsed().as_secs()));
        r.insert("Detail".into(), detail);
        let suppressed = self.suppressed.swap(0, Ordering::Relaxed);
        if suppressed > 0 {
            r.insert("NotReportedSinceLast".into(), json!(suppressed));
        }
        if let Some(Value::Object(own)) = self.own_context(waited) {
            r.extend(own);
        }
        // (A panic may come from inside the log: its lock is not waited for.)
        let recent: Vec<String> = match self.recent.try_lock_for(Duration::from_millis(200)) {
            Some(recent) => recent.iter().cloned().collect(),
            None => Vec::new(),
        };
        r.insert("RecentEvents".into(), json!(recent));
        let mut report = Value::Object(r);
        if self.cfg.pseudonymize {
            let salt = format!("{}\n{}", self.cfg.deployment, host_name());
            pseudonymize(&mut report, &salt);
        }
        report
    }

    fn own_context(&self, waited: bool) -> Option<Value> {
        let context = self.context.try_read_for(Duration::from_millis(200))?.clone()?;
        let requests = self.cfg.include_requests;
        if !waited {
            return Some(context(requests));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("report-context".into())
            .spawn(move || {
                let _ = tx.send(context(requests));
            })
            .ok()?;
        rx.recv_timeout(CONTEXT_WAIT).ok()
    }

    /// Writes a report to disk (where it waits to be sent, if reports are
    /// sent) and returns its file.
    pub fn write(&self, report: &Value) -> std::io::Result<PathBuf> {
        self.write_to(report, self.delivers())
    }

    /// Writes a report to the outbox, or beside it (where nothing sends it).
    fn write_to(&self, report: &Value, outbox: bool) -> std::io::Result<PathBuf> {
        let text = |k: &str| report[k].as_str().unwrap_or("");
        let time: String = text("Time").chars().filter(char::is_ascii_alphanumeric).collect();
        let name = format!("{time}-{}-{}.json", text("Kind"), text("Id"));
        let dir = if outbox { self.dir.join("outbox") } else { self.dir.clone() };
        let path = dir.join(&name);
        // (Whole or not at all: a report half written is none.)
        let tmp = dir.join(format!("{name}.tmp"));
        write_private(&tmp, &serde_json::to_vec_pretty(report).unwrap_or_default())?;
        std::fs::rename(&tmp, &path)?;
        *self.wake.0.lock() = true;
        self.wake.1.notify_all();
        Ok(path)
    }

    fn report(&self, kind: &str, summary: &str, detail: Value, waited: bool) -> Option<PathBuf> {
        let report = self.build(kind, summary, detail, waited);
        match self.write(&report) {
            Ok(path) => Some(path),
            Err(e) => {
                eprintln!("saltydb: cannot write a fault report to {}: {e}", self.dir.display());
                None
            }
        }
    }

    /// Whether one more report of an error or a stall may be written this
    /// hour; one that may not is counted for the next report.
    fn admit(&self) -> bool {
        let mut window = self.window.lock();
        let now = Instant::now();
        while window.front().is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(3600)) {
            window.pop_front();
        }
        if window.len() >= self.cfg.max_per_hour as usize {
            self.suppressed.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        window.push_back(now);
        true
    }

    /// Whether a logger's lines are kept for the next report. (A report
    /// leaves the machine: the lines that name what users asked for, and
    /// the text processes write, only where chosen.)
    fn keeps(&self, target: &str) -> bool {
        match target {
            "saltydb::http" => self.cfg.include_requests,
            "saltydb_ti::output" => self.cfg.include_process_output,
            _ => true,
        }
    }

    fn remember(&self, line: String) {
        let mut recent = self.recent.lock();
        if recent.len() >= RECENT_EVENTS {
            recent.pop_front();
        }
        recent.push_back(line);
    }

    /// An error the server logged.
    pub fn fault(&self, target: &str, message: &str, fields: &str) -> Option<PathBuf> {
        if !self.cfg.errors {
            return None;
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (target, message).hash(&mut h);
        {
            let mut seen = self.seen.lock();
            let now = Instant::now();
            seen.retain(|_, t| now.duration_since(*t) < SAME_AGAIN);
            if seen.contains_key(&h.finish()) {
                self.suppressed.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            if !self.admit() {
                return None;
            }
            seen.insert(h.finish(), now);
        }
        let detail = json!({ "Target": target, "Message": message, "Fields": fields.trim() });
        self.report("Error", message, detail, false)
    }

    /// A deadlock the engine found: the transactions of the cycle, what
    /// each waited for and for how long, the stack of the one that gave up.
    /// Written on a thread of its own: the hook is called where the engine
    /// found it, which may hold a lock others wait for.
    fn deadlock(self: &Arc<Self>, d: &saltydb_core::deadlock::Deadlock) {
        let cycle: Vec<Value> = d
            .cycle
            .iter()
            .map(|w| {
                json!({
                    "Transaction": w.transaction,
                    "WaitsFor": w.lock,
                    "HeldBy": w.owner,
                    "WaitedMs": w.waited.as_millis() as u64,
                    "Thread": w.thread,
                    // Matches the `Work` of a running request listed in the report.
                    "Work": w.work,
                })
            })
            .collect();
        let summary = format!(
            "Deadlock in {}: {}",
            d.database,
            d.cycle
                .iter()
                .map(|w| format!("{} waits for {} held by {}", w.transaction, w.lock, w.owner))
                .collect::<Vec<_>>()
                .join("; ")
        );
        let detail = json!({ "Database": d.database, "Cycle": cycle, "Stack": d.stack });
        let me = self.clone();
        let _ = std::thread::Builder::new().name("report-deadlock".into()).spawn(move || {
            if me.admit() {
                me.report("Deadlock", &summary, detail, true);
            }
        });
    }

    /// A panic, from the panic hook.
    fn panic(&self, info: &std::panic::PanicHookInfo<'_>) {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic without a message".into());
        let location = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())).unwrap_or_default();
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        let stack = std::backtrace::Backtrace::force_capture().to_string();
        let stack: Vec<&str> = stack.lines().map(str::trim_end).collect();
        let detail = json!({ "Message": message, "Location": location, "Thread": thread, "Stack": stack });
        let summary = format!("{message} ({location})");
        if self.report("Panic", &summary, detail, true).is_some() {
            // The run's end is explained: the next start need not report it.
            let _ = std::fs::remove_file(self.dir.join(MARKER));
        }
    }

    /// Reports the last run if it ended without being stopped, and marks
    /// this one as running.
    fn mark_running(&self, log_directory: &Path) {
        let marker = self.dir.join(MARKER);
        if let Ok(text) = std::fs::read_to_string(&marker) {
            let previous: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let summary = format!(
                "The run started {} (version {}, process {}) ended without being stopped",
                previous["Started"].as_str().unwrap_or("at an unknown time"),
                previous["Version"].as_str().unwrap_or("unknown"),
                previous["ProcessId"],
            );
            let detail =
                json!({ "PreviousRun": previous, "LastEvents": log_tail(log_directory, 60, |t| self.keeps(t)) });
            self.report("UncleanShutdown", &summary, detail, false);
        }
        let run =
            json!({ "Started": stamp(now()), "Version": env!("CARGO_PKG_VERSION"), "ProcessId": std::process::id() });
        if let Err(e) = std::fs::write(&marker, run.to_string()) {
            eprintln!("saltydb: cannot write {}: {e}", marker.display());
        }
    }

    // ----- sending -----

    /// The reports waiting to be sent, oldest first.
    fn waiting(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(self.dir.join("outbox"))
            .map(|d| d.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect())
            .unwrap_or_default();
        files.sort();
        files
    }

    /// Sends what waits. `all`: also what failed a moment ago. Returns
    /// each report's file name and how its sending went.
    pub fn deliver(&self, all: bool) -> Vec<(String, Result<(), String>)> {
        let _one = self.sending.lock();
        *self.wake.0.lock() = false;
        let mut out = Vec::new();
        if !self.delivers() {
            return out;
        }
        for path in self.waiting() {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if !all && self.failed.lock().get(&name).is_some_and(|(_, again)| Instant::now() < *again) {
                continue;
            }
            let result = self.send(&path);
            match &result {
                Ok(()) => {
                    self.failed.lock().remove(&name);
                    let _ = std::fs::rename(&path, self.dir.join(&name));
                }
                Err(e) => {
                    let mut failed = self.failed.lock();
                    let tries = failed.get(&name).map_or(0, |(n, _)| *n) + 1;
                    let wait = Duration::from_secs(60 << tries.min(6)).min(LONGEST_WAIT);
                    failed.insert(name.clone(), (tries, Instant::now() + wait));
                    // (A warning: an error would be a report of its own.)
                    tracing::warn!(report = %name, tries, error = %e, "a fault report could not be sent");
                }
            }
            out.push((name, result));
        }
        out
    }

    /// Sends one report every way configured that has not taken it yet
    /// (the file notes which have, so that one way failing does not send
    /// the other twice).
    fn send(&self, path: &Path) -> Result<(), String> {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let mut report: Value = serde_json::from_str(&text).map_err(|e| format!("not a report: {e}"))?;
        let mut delivered: Vec<String> = report["Delivered"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let subject = subject(&report);
        let body = readable(&report);
        let mut errors = Vec::new();
        let mut note =
            |way: &str, result: Result<(), String>, delivered: &mut Vec<String>, report: &mut Value| match result {
                Ok(()) => {
                    delivered.push(way.to_string());
                    report["Delivered"] = json!(delivered);
                    let _ = std::fs::write(path, serde_json::to_vec_pretty(report).unwrap_or_default());
                }
                Err(e) => errors.push(format!("{way}: {e}")),
            };
        if let Some(email) = self.cfg.email.as_ref().filter(|_| !delivered.iter().any(|d| d == "Email")) {
            let id = report["Id"].as_str().unwrap_or("report").to_string();
            let mail = crate::mail::Mail { subject: &subject, body: &body, time: now(), id: &id };
            note("Email", crate::mail::send(email, &mail), &mut delivered, &mut report);
        }
        if let Some(hook) = self.cfg.webhook.as_ref().filter(|_| !delivered.iter().any(|d| d == "Webhook")) {
            let payload = json!({ "text": format!("{subject}\n{}", cut(&body, 3000)), "report": report });
            note("Webhook", post(hook, &payload), &mut delivered, &mut report);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// Deletes reports older than `KeepDays`, sent or not.
    fn prune(&self) {
        let keep = Duration::from_secs(u64::from(self.cfg.keep_days.max(1)) * 86_400);
        for dir in [self.dir.clone(), self.dir.join("outbox")] {
            let Ok(entries) = std::fs::read_dir(dir) else { continue };
            for e in entries.flatten() {
                let path = e.path();
                let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
                if path.extension().is_some_and(|x| x == "json" || x == "tmp")
                    && path.file_name().is_some_and(|n| n != MARKER)
                    && old.is_some_and(|age| age > keep)
                {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }

    /// The sending thread: at once when a report is written, every minute
    /// for what failed, and the pruning once an hour.
    fn run_sender(self: Arc<Self>) {
        let mut pruned = Instant::now() - Duration::from_secs(3600);
        loop {
            if pruned.elapsed() >= Duration::from_secs(3600) {
                self.prune();
                pruned = Instant::now();
            }
            self.deliver(false);
            let mut wake = self.wake.0.lock();
            if !*wake {
                self.wake.1.wait_for(&mut wake, Duration::from_secs(60));
            }
        }
    }

    /// The watching thread: reports when requests have not been taken for
    /// `StallSeconds` (see `beat`), once per stall.
    fn run_watch(self: Arc<Self>) {
        const EVERY: Duration = Duration::from_secs(5);
        let limit = Duration::from_secs(self.cfg.stall_seconds);
        loop {
            let slept = Instant::now();
            std::thread::sleep(EVERY);
            // (The machine slept, or this thread got no time either: that
            // is no stall of the server's.)
            if slept.elapsed() > EVERY * 3 {
                self.beat.store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
                continue;
            }
            let beat = self.beat.load(Ordering::Relaxed);
            if beat == 0 {
                continue;
            }
            let quiet = self.started.elapsed().saturating_sub(Duration::from_millis(beat));
            if quiet < limit {
                if self.stalled.swap(false, Ordering::Relaxed) {
                    tracing::info!("requests are taken again");
                }
                continue;
            }
            if !self.stalled.swap(true, Ordering::Relaxed) && self.admit() {
                let summary = format!("No request has been taken for {} s", quiet.as_secs());
                tracing::warn!("{summary}");
                self.report("Stall", &summary, json!({ "QuietSeconds": quiet.as_secs() }), true);
            }
        }
    }
}

/// The last lines of the newest event log file, of the loggers `keeps`
/// takes (as the recent events a report carries are chosen). Only the
/// file's last 256 KB are read (the whole day's file was: memory audit 24).
fn log_tail(directory: &Path, lines: usize, keeps: impl Fn(&str) -> bool) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    // (The newest by name: by time, a day's file ForgetUser wrote again
    // after the last event stood for the newest.)
    let newest = crate::logs::event_log_files(directory).ok().and_then(|mut files| files.pop());
    let Some(path) = newest else { return Vec::new() };
    let Ok(mut file) = std::fs::File::open(&path) else { return Vec::new() };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let from = len.saturating_sub(256 * 1024);
    let mut tail = Vec::new();
    if file.seek(SeekFrom::Start(from)).is_err() || file.read_to_end(&mut tail).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&tail);
    // (A line cut by where the reading began is not one.)
    let mut all: Vec<&str> = text.lines().skip(usize::from(from > 0)).collect();
    all.retain(|l| {
        serde_json::from_str::<Value>(l).ok().and_then(|v| v["target"].as_str().map(&keeps)).unwrap_or(true)
    });
    all[all.len().saturating_sub(lines)..].iter().map(|l| cut(l, EVENT_CHARS)).collect()
}

fn subject(report: &Value) -> String {
    let text = |k: &str| report[k].as_str().unwrap_or("");
    let place = if text("Deployment").is_empty() { text("Host") } else { text("Deployment") };
    cut(&format!("[SalTyDB] {} on {}: {}", text("Kind"), place, text("Summary")), 200)
}

/// A report as text to read: what happened first, the whole report after.
fn readable(report: &Value) -> String {
    let text = |k: &str| report[k].as_str().unwrap_or("");
    let mut out = format!(
        "{}\n\nKind:       {}\nTime:       {}\nDeployment: {}\nHost:       {}\nVersion:    {}\nSystem:     {}\nUptime:     {} s\nReport:     {}\n",
        text("Summary"),
        text("Kind"),
        text("Time"),
        text("Deployment"),
        text("Host"),
        text("Version"),
        text("System"),
        report["UptimeSeconds"],
        text("Id"),
    );
    let mut list = |title: &str, v: &Value| {
        if let Some(items) = v.as_array().filter(|a| !a.is_empty()) {
            out.push_str(&format!("\n{title}:\n"));
            for i in items {
                match i.as_str() {
                    Some(s) => out.push_str(&format!("  {s}\n")),
                    None => out.push_str(&format!("  {i}\n")),
                }
            }
        }
    };
    list("Stack", &report["Detail"]["Stack"]);
    list("Running at the time", &report["Running"]);
    list("Last events of the run that ended", &report["Detail"]["LastEvents"]);
    list("Recent events", &report["RecentEvents"]);
    out.push_str("\n----- the report -----\n");
    out.push_str(&serde_json::to_string_pretty(report).unwrap_or_default());
    out.push('\n');
    out
}

/// The stand-in a user is named by in a report: the same for the same
/// user of one installation, and not to be turned back into the name
/// without the names to try.
fn pseudonym(salt: &str, user: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, format!("{salt}\n{}", user.to_lowercase()).as_bytes());
    let hex: String = digest.as_ref().iter().take(5).map(|b| format!("{b:02x}")).collect();
    format!("user-{hex}")
}

/// The fields of an event's line that name a user.
const USER_FIELDS: [&str; 3] = [" user=", " administrator=", " client="];

/// Replaces the users' names in a report by their stand-ins: every
/// `User` of what the server says of itself, and the fields of logged
/// lines that name one. (The text of a message is left as it is: a
/// message that spells a name out still does.)
fn pseudonymize(v: &mut Value, salt: &str) {
    match v {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                match value {
                    Value::String(name) if key == "User" && !name.is_empty() => *name = pseudonym(salt, name),
                    Value::String(line) => *line = pseudonymize_line(line, salt),
                    other => pseudonymize(other, salt),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(line) => *line = pseudonymize_line(line, salt),
                    other => pseudonymize(other, salt),
                }
            }
        }
        _ => {}
    }
}

fn pseudonymize_line(line: &str, salt: &str) -> String {
    // (A line that begins with a field, as a fault's fields do.)
    let mut out = format!(" {line}");
    for field in USER_FIELDS {
        let mut from = 0;
        while let Some(at) = out[from..].find(field) {
            let start = from + at + field.len();
            let rest = &out[start..];
            let (name, len) = match rest.strip_prefix('"') {
                Some(quoted) => match quoted.find('"') {
                    Some(end) => (&quoted[..end], end + 2),
                    None => (quoted, rest.len()),
                },
                None => {
                    let end = rest.find(' ').unwrap_or(rest.len());
                    (&rest[..end], end)
                }
            };
            let stand_in = pseudonym(salt, name);
            out.replace_range(start..start + len, &stand_in);
            from = start + stand_in.len();
        }
    }
    out[1..].to_string()
}

fn post(hook: &crate::config::WebhookConfig, payload: &Value) -> Result<(), String> {
    let agent = crate::outbound_tls::agent(Duration::from_secs(20));
    let mut request = agent.post(&hook.url).header("Content-Type", "application/json");
    for (k, v) in &hook.headers {
        request = request.header(k, v);
    }
    match request.send(&payload.to_string()) {
        Ok(_) => Ok(()),
        // (Not the address: it may be the secret.)
        Err(ureq::Error::StatusCode(code)) => Err(format!("the address answered {code}")),
        Err(e) => Err(error_kind(&e)),
    }
}

/// What went wrong with a call out, without the address it went to (an
/// error's text may name it, and the address may be the secret).
fn error_kind(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Io(io) => format!("{:?}", io.kind()),
        ureq::Error::Timeout(_) => "timed out".into(),
        ureq::Error::HostNotFound => "host not found".into(),
        ureq::Error::ConnectionFailed => "connection failed".into(),
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => "TLS failed".into(),
        ureq::Error::BadUri(_) => "invalid address".into(),
        _ => "the call failed".into(),
    }
}

// ----- the running server -----

/// Removes the running marker when the server stops as asked, and sends
/// what waits (a start that failed is reported before the process ends).
pub struct Guard(Arc<Reporter>);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0.dir.join(MARKER));
        self.0.deliver(true);
    }
}

/// Starts reporting for this process: the last run's end if it was not
/// stopped, panics from now on, the errors logged (through [`layer`]),
/// and the sending of what waits. `None`: reporting is off, or its
/// directory cannot be written.
pub fn install(cfg: &Config) -> Option<Guard> {
    if !cfg.reporting.enabled {
        return None;
    }
    let reporter = match Reporter::new(cfg) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "fault reports are off: their directory cannot be made");
            return None;
        }
    };
    if REPORTER.set(reporter.clone()).is_err() {
        return None;
    }
    reporter.mark_running(&cfg.logging.directory);
    let previous = std::panic::take_hook();
    let hooked = reporter.clone();
    std::panic::set_hook(Box::new(move |info| {
        // (A panic while a panic is reported is not reported.)
        static REPORTING: AtomicBool = AtomicBool::new(false);
        if !REPORTING.swap(true, Ordering::SeqCst) {
            hooked.panic(info);
            REPORTING.store(false, Ordering::SeqCst);
        }
        previous(info);
    }));
    let found = reporter.clone();
    saltydb_core::deadlock::set_hook(Box::new(move |d| found.deadlock(d)));
    if reporter.delivers() {
        let sender = reporter.clone();
        let _ = std::thread::Builder::new().name("report-sender".into()).spawn(move || sender.run_sender());
    } else {
        reporter.prune();
    }
    if reporter.cfg.stall_seconds > 0 {
        let watch = reporter.clone();
        let _ = std::thread::Builder::new().name("report-watch".into()).spawn(move || watch.run_watch());
    }
    tracing::info!(
        directory = %reporter.dir.display(),
        email = reporter.cfg.email.is_some(),
        webhook = reporter.cfg.webhook.is_some(),
        "fault reports on"
    );
    Some(Guard(reporter))
}

/// What the server says of itself in every report (see [`Context`]).
pub fn set_context(context: Context) {
    if let Some(r) = REPORTER.get() {
        *r.context.write() = Some(Arc::new(context));
    }
}

/// Requests are being taken: called every second from the thread pool
/// that takes them (see `Reporter::run_watch`).
pub fn beat() {
    if let Some(r) = REPORTER.get() {
        r.beat.store((r.started.elapsed().as_millis() as u64).max(1), Ordering::Relaxed);
    }
}

/// Writes a test report and sends it now: for `saltydb --test-report`.
/// Says where the report is and how each sending went.
pub fn test(cfg: &Config) -> Result<String, String> {
    let reporter = Reporter::new(cfg).map_err(|e| format!("cannot make the reports directory: {e}"))?;
    let report = reporter.build(
        "Test",
        "A test report: fault reports reach you",
        json!({ "Message": "Sent with saltydb --test-report." }),
        false,
    );
    // (Not through the outbox: a running server's sender would take it too.)
    let path = reporter.write_to(&report, false).map_err(|e| format!("cannot write the report: {e}"))?;
    if !reporter.delivers() {
        return Ok(format!(
            "written to {} (neither Reporting.Email nor Reporting.Webhook is set: reports stay on this machine)",
            path.display()
        ));
    }
    match reporter.send(&path) {
        Ok(()) => Ok(format!("sent; kept as {}", path.display())),
        Err(e) => Err(format!("not sent ({e}); it is {}", path.display())),
    }
}

/// Writes a report's file: its owner's alone where the system has file
/// modes (it names users and what they asked for).
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?.write_all(bytes)
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
    }
}

/// The log layer that remembers the last events for the next report and
/// reports the errors among them.
pub struct Layer;

pub fn layer() -> Layer {
    Layer
}

#[derive(Default)]
struct Fields {
    message: String,
    rest: String,
}

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.rest.push_str(&format!(" {}={value:?}", field.name()));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.rest.push_str(&format!(" {}={value}", field.name()));
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Layer {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        let Some(r) = REPORTER.get() else { return };
        let meta = event.metadata();
        let mut fields = Fields::default();
        event.record(&mut fields);
        if r.keeps(meta.target()) {
            r.remember(cut(
                &format!("{} {:5} {}: {}{}", stamp(now()), meta.level(), meta.target(), fields.message, fields.rest),
                EVENT_CHARS,
            ));
        }
        // (Not what reporting itself logs: a report about a report.)
        let own =
            meta.target().starts_with("saltydb_server::reports") || meta.target().starts_with("saltydb_server::mail");
        if *meta.level() == tracing::Level::ERROR && !own {
            r.fault(meta.target(), &fields.message, &fields.rest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn config(dir: &Path) -> Config {
        let mut cfg = Config::default();
        cfg.logging.directory = dir.join("logs");
        cfg
    }

    #[test]
    fn what_processes_write_and_who_asked_for_what_are_kept_by_choice() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        let r = Reporter::new(&cfg).unwrap();
        assert!(r.keeps("saltydb::http") && r.keeps("saltydb_server::chore"));
        assert!(!r.keeps("saltydb_ti::output"));
        cfg.reporting.include_requests = false;
        cfg.reporting.include_process_output = true;
        cfg.reporting.directory = Some(dir.path().join("other"));
        let r = Reporter::new(&cfg).unwrap();
        assert!(!r.keeps("saltydb::http") && r.keeps("saltydb_ti::output"));
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != MARKER)
            .collect();
        names.sort();
        names
    }

    /// Where reports are to name no user: a stand-in for each, the same
    /// in every report of the installation, in what the server says is
    /// running and in the fields of logged lines; nothing else changes.
    #[test]
    fn users_are_named_by_stand_ins_where_asked() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        cfg.reporting.deployment = "North Plant".into();
        cfg.reporting.pseudonymize = true;
        let r = Reporter::new(&cfg).unwrap();
        *r.context.write() = Some(Arc::new(Box::new(
            |_| json!({ "Databases": ["Plan"], "Running": [{ "User": "Ana", "Function": "POST /api/v1/ExecuteMDX" }, { "User": "", "Function": "chore" }] }),
        )));
        r.remember("2026-11-19T11:09:05Z INFO  saltydb::http: request user=ana path=/api/v1/Cubes".into());
        r.remember(
            "2026-11-19T11:09:06Z INFO  saltydb: acting as another user administrator=\"Bo Li\" user=ana".into(),
        );
        let path = r.fault("saltydb_core::wal", "the log cannot be written", " error=disk full user=ana").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let report: Value = serde_json::from_str(&text).unwrap();
        let ana = report["Running"][0]["User"].as_str().unwrap().to_string();
        assert!(ana.starts_with("user-") && ana.len() == 15, "{ana}");
        assert_eq!(report["Running"][1]["User"], "", "nobody stays nobody");
        assert_eq!(report["Running"][0]["Function"], "POST /api/v1/ExecuteMDX");
        assert_eq!(
            report["RecentEvents"][0],
            format!("2026-11-19T11:09:05Z INFO  saltydb::http: request user={ana} path=/api/v1/Cubes")
        );
        let second = report["RecentEvents"][1].as_str().unwrap();
        assert!(second.ends_with(&format!("user={ana}")) && !second.contains("Bo Li"), "{second}");
        assert_eq!(report["Detail"]["Fields"], format!("error=disk full user={ana}"));
        assert!(!text.contains("ana ") && !text.contains("\"Ana\"") && !text.contains("=ana"), "{text}");
        assert_eq!(report["Deployment"], "North Plant");
        // The same user, the same stand-in, whatever the case; another
        // user, or another installation, another.
        assert_eq!(pseudonym("a\nb", "ANA"), pseudonym("a\nb", "ana"));
        assert_ne!(pseudonym("a\nb", "ana"), pseudonym("a\nb", "anna"));
        assert_ne!(pseudonym("a\nb", "ana"), pseudonym("a\nc", "ana"));
    }

    #[test]
    fn a_report_says_what_where_and_what_else_was_going_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        cfg.reporting.deployment = "North Plant".into();
        let r = Reporter::new(&cfg).unwrap();
        *r.context.write() = Some(Arc::new(Box::new(
            |requests| json!({ "Databases": ["Plan"], "Running": if requests { json!([{ "User": "ana", "Function": "POST /api/v1/ExecuteMDX" }]) } else { json!([]) } }),
        )));
        r.remember("2026-11-19T11:09:05Z INFO  saltydb: database online".into());
        let path = r.fault("saltydb_core::wal", "the log cannot be written", " error=disk full").unwrap();
        // Without sending configured, a report is written where it stays.
        assert_eq!(path.parent().unwrap(), r.directory());
        let report: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(report["Kind"], "Error");
        assert_eq!(report["Deployment"], "North Plant");
        assert_eq!(report["Version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(report["Detail"]["Fields"], "error=disk full");
        assert_eq!(report["Databases"][0], "Plan");
        assert_eq!(report["Running"][0]["User"], "ana");
        assert_eq!(report["RecentEvents"][0], "2026-11-19T11:09:05Z INFO  saltydb: database online");
        let text = readable(&report);
        assert!(text.starts_with("the log cannot be written\n"));
        assert!(text.contains("Running at the time:") && text.contains("Recent events:"));
        assert_eq!(subject(&report), "[SalTyDB] Error on North Plant: the log cannot be written");
    }

    #[test]
    fn the_same_error_is_reported_once_an_hour_and_few_an_hour_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        cfg.reporting.max_per_hour = 3;
        let r = Reporter::new(&cfg).unwrap();
        assert!(r.fault("t", "one", "").is_some());
        assert!(r.fault("t", "one", " attempt=2").is_none());
        assert!(r.fault("t", "two", "").is_some());
        assert!(r.fault("t", "three", "").is_some());
        assert!(r.fault("t", "four", "").is_none());
        assert_eq!(files(r.directory()).len(), 3);
        // What was not reported is counted in the next report.
        let next = r.build("Stall", "s", json!({}), false);
        // (The repeat of "one" was counted in the report of "two".)
        assert_eq!(next["NotReportedSinceLast"], 1);
        assert!(r.build("Stall", "s", json!({}), false).get("NotReportedSinceLast").is_none());
        // Errors can be left unreported.
        let mut quiet = config(dir.path());
        quiet.reporting.errors = false;
        assert!(Reporter::new(&quiet).unwrap().fault("t", "five", "").is_none());
    }

    /// Regression: a report's recent events were read from the event log
    /// file changed last, which a day's file ForgetUser wrote again (or the
    /// copy it writes beside one) could be, not the newest day's.
    #[test]
    fn recent_events_are_read_from_the_newest_days_file() {
        let dir = tempfile::tempdir().unwrap();
        let older = dir.path().join("saltydb-events.ndjson.2026-12-01");
        std::fs::write(dir.path().join("saltydb-events.ndjson.2026-12-02"), "today\n").unwrap();
        std::fs::write(&older, "yesterday\n").unwrap();
        std::fs::write(dir.path().join("saltydb-events.ndjson.2026-12-02.rewritten"), "copy\n").unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        std::fs::File::options().write(true).open(&older).unwrap().set_modified(later).unwrap();
        assert_eq!(log_tail(dir.path(), 10, |_| true), ["today"]);
    }

    #[test]
    fn a_run_that_was_not_stopped_is_reported_by_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        std::fs::create_dir_all(&cfg.logging.directory).unwrap();
        std::fs::write(
            cfg.logging.directory.join("saltydb-events.ndjson.2026-11-19"),
            "first\nsecond\n{\"target\":\"saltydb_ti::output\",\"fields\":{\"message\":\"model data\"}}\nlast words\n",
        )
        .unwrap();
        let first = Reporter::new(&cfg).unwrap();
        first.mark_running(&cfg.logging.directory);
        assert!(files(first.directory()).is_empty());
        // The process is gone without a word: the marker is still there.
        let second = Reporter::new(&cfg).unwrap();
        second.mark_running(&cfg.logging.directory);
        let reports = files(second.directory());
        assert_eq!(reports.len(), 1);
        assert!(reports[0].contains("-UncleanShutdown-"));
        let report: Value =
            serde_json::from_str(&std::fs::read_to_string(second.directory().join(&reports[0])).unwrap()).unwrap();
        assert_eq!(report["Detail"]["PreviousRun"]["ProcessId"], std::process::id());
        assert_eq!(report["Detail"]["LastEvents"][2], "last words");
        // (What processes write is left out, as from the recent events.)
        assert!(!report["Detail"]["LastEvents"].to_string().contains("model data"));
        // A run that is stopped leaves no marker and no report.
        drop(Guard(second.clone()));
        let third = Reporter::new(&cfg).unwrap();
        third.mark_running(&cfg.logging.directory);
        assert_eq!(files(third.directory()).len(), 1);
    }

    /// An address that takes one POST and answers with `status`.
    fn hook(status: u16) -> (String, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut heard = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).unwrap();
                heard.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&heard);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() >= length || n == 0 {
                        break;
                    }
                }
            }
            let _ = stream
                .write_all(format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes());
            String::from_utf8_lossy(&heard).into_owned()
        });
        (url, handle)
    }

    #[test]
    fn a_report_waits_in_the_outbox_until_it_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        let (url, refused) = hook(503);
        cfg.reporting.webhook = Some(crate::config::WebhookConfig {
            url: url.clone(),
            headers: [("Authorization".to_string(), "Bearer t0ken".to_string())].into(),
            headers_file: None,
            allow_unencrypted: false,
        });
        let r = Reporter::new(&cfg).unwrap();
        let path = r.fault("t", "the disk is full", "").unwrap();
        assert_eq!(path.parent().unwrap(), r.directory().join("outbox"));
        let sent = r.deliver(false);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1.as_ref().unwrap_err(), "Webhook: the address answered 503");
        refused.join().unwrap();
        // Still waiting, and not tried again at once.
        assert!(path.exists());
        assert!(r.deliver(false).is_empty());
        // The next try (the address is taken again by a server that accepts).
        let port: u16 = url.rsplit(':').next().unwrap().trim_end_matches("/hook").parse().unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        let taken = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut heard = Vec::new();
            let mut buf = [0u8; 4096];
            while !String::from_utf8_lossy(&heard).contains("\"report\"") {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                heard.extend_from_slice(&buf[..n]);
            }
            // (The rest of the body, if any, before answering.)
            stream.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                heard.extend_from_slice(&buf[..n]);
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            String::from_utf8_lossy(&heard).into_owned()
        });
        let sent = r.deliver(true);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].1.is_ok(), "{:?}", sent[0].1);
        let heard = taken.join().unwrap();
        assert!(heard.contains("Bearer t0ken") && heard.contains("the disk is full"), "{heard}");
        // Sent: out of the outbox, kept beside it, marked.
        assert!(!path.exists());
        let kept = r.directory().join(path.file_name().unwrap());
        let report: Value = serde_json::from_str(&std::fs::read_to_string(kept).unwrap()).unwrap();
        assert_eq!(report["Delivered"][0], "Webhook");
    }

    #[test]
    fn a_panic_is_on_disk_when_the_hook_returns() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let r = Reporter::new(&cfg).unwrap();
        r.mark_running(&cfg.logging.directory);
        // (The hook is the process's: put back at once. A panic of another
        // test in between would be written here too, and fail this one.)
        let previous = std::panic::take_hook();
        let hooked = r.clone();
        std::panic::set_hook(Box::new(move |info| hooked.panic(info)));
        let caught = std::panic::catch_unwind(|| {
            panic!("the ledger has a first row");
        });
        std::panic::set_hook(previous);
        assert!(caught.is_err());
        let reports = files(r.directory());
        assert_eq!(reports.len(), 1, "{reports:?}");
        let report: Value =
            serde_json::from_str(&std::fs::read_to_string(r.directory().join(&reports[0])).unwrap()).unwrap();
        assert_eq!(report["Kind"], "Panic");
        assert_eq!(report["Detail"]["Message"], "the ledger has a first row");
        assert!(report["Detail"]["Location"].as_str().unwrap().contains("reports.rs:"));
        assert!(report["Detail"]["Stack"].as_array().unwrap().len() > 3);
        if std::env::var_os("SALTYDB_SHOW_STACK").is_some() {
            println!("{}", readable(&report));
        }
        // The run's end is explained: the next start does not report it again.
        let next = Reporter::new(&cfg).unwrap();
        next.mark_running(&cfg.logging.directory);
        assert_eq!(files(next.directory()).len(), 1);
    }

    #[test]
    fn old_reports_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let r = Reporter::new(&config(dir.path())).unwrap();
        let path = r.fault("t", "kept for now", "").unwrap();
        r.prune();
        assert!(path.exists());
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(40 * 86_400);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(long_ago).unwrap();
        r.prune();
        assert!(!path.exists());
    }

    #[test]
    fn times() {
        assert_eq!(stamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(stamp(1_795_086_545), "2026-11-19T11:09:05Z");
        assert_eq!(stamp(951_782_400), "2000-02-29T00:00:00Z");
    }
}
