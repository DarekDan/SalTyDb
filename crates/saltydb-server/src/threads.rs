//! The server's running work, as `Threads`: every request (and every
//! scheduled chore run) is listed while it runs and can be cancelled with
//! the cancel action on `Threads('id')`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use saltydb_core::cancel::Token;
use saltydb_core::Error;

use crate::odata::{Key, Segment};
use crate::rest::{bad_request, principal, select_props, Call, Reply, R};

/// One unit of running work.
pub struct ThreadInfo {
    pub id: u64,
    /// The database it works in: the server's work is one list, and each
    /// database's users see and cancel their database's (security L3).
    pub database: String,
    /// `User` (a request) or `Chore` (a scheduled run).
    pub kind: &'static str,
    /// The user it runs for.
    pub name: String,
    /// What it does (`POST /api/v1/...`).
    pub function: String,
    pub started: Instant,
    pub token: Token,
    /// The session (number) the request belongs to.
    pub session: Option<u64>,
}

#[derive(Default)]
pub struct Threads {
    next: AtomicU64,
    running: Mutex<IndexMap<u64, Arc<ThreadInfo>>>,
}

/// Removes its thread from the list when dropped.
pub struct Registration {
    threads: Arc<Threads>,
    pub info: Arc<ThreadInfo>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.threads.running.lock().shift_remove(&self.info.id);
    }
}

impl Threads {
    /// Lists new work; it is listed until the registration is dropped.
    pub fn register(
        self: &Arc<Self>,
        database: &str,
        kind: &'static str,
        name: &str,
        function: String,
        session: Option<u64>,
    ) -> Registration {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let info = Arc::new(ThreadInfo {
            id,
            database: database.to_string(),
            kind,
            name: name.to_string(),
            function,
            started: Instant::now(),
            token: Token::new(),
            session,
        });
        self.running.lock().insert(id, info.clone());
        Registration { threads: self.clone(), info }
    }

    pub(crate) fn list(&self) -> Vec<Arc<ThreadInfo>> {
        self.running.lock().values().cloned().collect()
    }

    fn get(&self, id: u64) -> Option<Arc<ThreadInfo>> {
        self.running.lock().get(&id).cloned()
    }
}

pub fn handles(segs: &[Segment]) -> bool {
    segs.first().is_some_and(|s| s.name.eq_ignore_ascii_case("Threads"))
}

pub fn dispatch(call: &Call<'_>) -> R<Reply> {
    let Call { svc, method, segs, opts, prefix, .. } = *call;
    let p = principal();
    // Administrators see and cancel everything; others their own work.
    // (Of this database: an operator of one is nobody in another, and a
    // user's name there is somebody else's.)
    let visible = |t: &ThreadInfo| {
        t.database.eq_ignore_ascii_case(&svc.database) && (p.can_operate() || t.name.eq_ignore_ascii_case(&p.user))
    };
    match (method, &segs[0].key, segs.len()) {
        ("GET", None, 1) => {
            let mut items = Vec::new();
            for t in svc.threads.list().iter().filter(|t| visible(t)) {
                let m = render(t);
                if let Some(f) = &opts.filter {
                    if !crate::filter::evaluate(f, &crate::process::JsonTarget(&m))
                        .map_err(|_| bad_request("The request is not valid."))?
                    {
                        continue;
                    }
                }
                items.push(select_props(m, opts.select.as_deref(), None));
            }
            let items: Vec<Value> = items
                .into_iter()
                .skip(opts.skip.unwrap_or(0))
                .take(opts.top.unwrap_or(usize::MAX))
                .map(Value::Object)
                .collect();
            let shown = match opts.select.as_ref().filter(|s| !s.is_empty() && !s.iter().any(|x| x == "*")) {
                Some(sel) => format!("({})", sel.join(",")),
                None => String::new(),
            };
            Ok(Reply::json(
                200,
                json!({ "@odata.context": format!("{prefix}$metadata#Threads{shown}"), "value": items }),
            ))
        }
        (_, Some(Key::Single(id)), n) => {
            let t = id
                .trim()
                .parse::<u64>()
                .ok()
                .and_then(|i| svc.threads.get(i))
                .filter(|t| visible(t))
                .ok_or_else(|| Reply::from(Error::not_found("Thread", id.clone())))?;
            match (method, n) {
                ("GET", 1) => {
                    let mut m = select_props(render(&t), opts.select.as_deref(), None);
                    crate::rest::prepend_context_map(&mut m, format!("{prefix}$metadata#Threads/$entity"));
                    Ok(Reply::json(200, Value::Object(m)))
                }
                ("POST", 2) if crate::compat::unqualify(&segs[1].name).as_deref() == Some("canceloperation") => {
                    t.token.cancel();
                    Ok(Reply::no_content())
                }
                _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
            }
        }
        _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
    }
}

pub(crate) fn render(t: &ThreadInfo) -> Map<String, Value> {
    let iso = saltydb_core::time::iso_duration;
    // What the work waits for outside itself (another node, a lock, a
    // majority), if anything: `State` is then `Wait`, `WaitTime` how
    // long it has waited and `Info` what for.
    let waiting = t.token.waiting();
    let mut m = Map::new();
    m.insert("ID".into(), t.id.into());
    m.insert("Type".into(), t.kind.into());
    m.insert("Name".into(), t.name.clone().into());
    m.insert("Context".into(), "".into());
    m.insert(
        "State".into(),
        (if t.token.is_cancelled() {
            "Cancelling"
        } else if waiting.is_some() {
            "Wait"
        } else {
            "Run"
        })
        .into(),
    );
    m.insert("Function".into(), t.function.clone().into());
    m.insert("ObjectType".into(), "".into());
    m.insert("ObjectName".into(), "".into());
    m.insert("RLocks".into(), 0.into());
    m.insert("IXLocks".into(), 0.into());
    m.insert("WLocks".into(), 0.into());
    m.insert("ElapsedTime".into(), iso(t.started.elapsed().as_secs()).into());
    m.insert("WaitTime".into(), iso(waiting.as_ref().map_or(0, |(_, d)| d.as_secs())).into());
    m.insert(
        "Info".into(),
        waiting.map(|(what, d)| format!("waiting {:.1}s for {what}", d.as_secs_f64())).unwrap_or_default().into(),
    );
    m
}

impl std::fmt::Debug for Threads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Threads({} running)", self.running.lock().len())
    }
}
