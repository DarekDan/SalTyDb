//! Process debugging resources: the debug action on `Processes('p')` and
//! `ProcessDebugContexts` (stepping, breakpoints, call stack, variables).

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use saltydb_core::{Database, Error};
use saltydb_ti::debug::{self, Breakpoint, BreakpointKind, Command, DebugSession, DebugState, DebugStatus, HitMode};
use saltydb_ti::{ParamValue, Procedure, Process};

use crate::odata::{Key, QueryOptions, Segment};
use crate::rest::{bad_request, parse_body, prepend_context, principal, Backend, Call, Reply, Services, R};

/// Debugging sessions of one database (completed ones are kept for
/// inspection until newer sessions push them out).
pub struct DebugSessions {
    sessions: Mutex<VecDeque<Arc<DebugSession>>>,
    counter: std::sync::atomic::AtomicU64,
}

const MAX_SESSIONS: usize = 100;

impl Default for DebugSessions {
    fn default() -> Self {
        DebugSessions { sessions: Mutex::new(VecDeque::new()), counter: Default::default() }
    }
}

impl DebugSessions {
    fn add(&self, s: Arc<DebugSession>) {
        let mut all = self.sessions.lock();
        all.push_back(s);
        while all.len() > MAX_SESSIONS {
            match all.iter().position(|x| x.snapshot().status == DebugStatus::Complete) {
                Some(i) => {
                    all.remove(i);
                }
                None => break,
            }
        }
    }

    fn get(&self, id: &str) -> Option<Arc<DebugSession>> {
        self.sessions.lock().iter().find(|s| s.id == id).cloned()
    }

    fn next_id(&self) -> String {
        let n = self.counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0);
        format!("D{t:x}{n:04x}")
    }
}

pub fn handles(segs: &[Segment]) -> bool {
    segs.first().is_some_and(|s| s.name.eq_ignore_ascii_case("ProcessDebugContexts"))
        || (segs.len() == 2
            && segs[0].name.eq_ignore_ascii_case("Processes")
            && crate::compat::unqualify(&segs[1].name).as_deref() == Some("debug"))
}

pub fn dispatch(db: &mut dyn Backend, call: &Call<'_>) -> R<Reply> {
    let Call { svc, method, segs, opts, body, prefix, .. } = *call;
    if !principal().admin {
        return Err(Reply::from(Error::AccessDenied {
            code: "278",
            message: "Debugging requires administrator rights.".into(),
        }));
    }
    if segs[0].name.eq_ignore_ascii_case("Processes") {
        let Some(Key::Single(name)) = &segs[0].key else { return Err(bad_request("a process is required")) };
        let model = db.model();
        let process = (**model.process(name).map_err(Reply::from)?).clone();
        let database =
            db.database().cloned().ok_or_else(|| bad_request("Processes cannot run inside a change set."))?;
        let v = parse_body(body)?;
        let session = start(&database, svc, process, &v)?;
        return Ok(Reply::json(201, context_json(&session, &session.snapshot(), opts, prefix)));
    }
    let sessions = &svc.debug_sessions;
    match (method, &segs[0].key, segs.len()) {
        ("GET", None, 1) => {
            let all: Vec<Value> = sessions
                .sessions
                .lock()
                .iter()
                .map(|s| {
                    let mut v = context_json(s, &s.snapshot(), opts, prefix);
                    if let Some(m) = v.as_object_mut() {
                        m.remove("@odata.context");
                    }
                    v
                })
                .collect();
            Ok(Reply::json(
                200,
                json!({ "@odata.context": format!("{prefix}$metadata#ProcessDebugContexts"), "value": all }),
            ))
        }
        (_, Some(Key::Single(id)), n) => {
            let s = sessions.get(id).ok_or_else(|| Reply::from(Error::not_found("ProcessDebugContext", id.clone())))?;
            match (method, n) {
                ("GET", 1) => Ok(Reply::json(200, context_json(&s, &s.snapshot(), opts, prefix))),
                ("DELETE", 1) => Err(bad_request("DELETE not supported on this resource!")),
                ("POST", 2) if segs[1].name.contains('.') => {
                    let cmd = match crate::compat::unqualify(&segs[1].name).as_deref() {
                        Some("continue") => Command::Continue,
                        Some("stepin") => Command::StepIn,
                        Some("stepover") => Command::StepOver,
                        Some("stepout") => Command::StepOut,
                        _ => {
                            return Err(Reply::error(
                                404,
                                "278",
                                format!("'{}' is not a property or action of ProcessDebugContext.", segs[1].name),
                            ))
                        }
                    };
                    let state = s.resume(cmd).ok_or_else(|| bad_request("The process is not paused."))?;
                    Ok(Reply::json(201, context_json(&s, &state, opts, prefix)))
                }
                (_, 2) if segs[1].name.eq_ignore_ascii_case("Breakpoints") => {
                    breakpoints(&s, method, &segs[1].key, body, prefix)
                }
                _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
            }
        }
        _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
    }
}

fn start(db: &Arc<Database>, svc: &Services, process: Process, body: &Value) -> R<Arc<DebugSession>> {
    let mut args = Vec::new();
    for pair in body.get("Parameters").and_then(Value::as_array).into_iter().flatten() {
        let name =
            pair.get("Name").and_then(Value::as_str).ok_or_else(|| bad_request("parameter 'Name' is required"))?;
        if !process.parameters.iter().any(|p| p.name.eq_ignore_ascii_case(name)) {
            return Err(bad_request(format!("'{name}' is not a parameter of process '{}'", process.name)));
        }
        let value = match pair.get("Value") {
            Some(Value::Number(n)) => ParamValue::Number(n.as_f64().unwrap_or(0.0)),
            Some(Value::String(t)) => ParamValue::Text(t.clone()),
            _ => continue,
        };
        args.push((name.to_string(), value));
    }
    let cfg = db.config();
    let mut env = crate::process::run_env(
        db,
        &svc.error_logs,
        &principal().user,
        principal().admin || process.has_security_access,
    );
    env.refuse = crate::process::refused_lately(db, svc);
    let timeout = Duration::from_secs(cfg.processes.debug_timeout_seconds.max(1));
    // The run is listed among the server's running work (`Threads`) for as
    // long as it lives, paused or running, as the reference server lists a
    // debugging session; cancelling it there aborts the run and rolls it
    // back, which is how a session a client left paused is ended before its
    // timeout (contexts cannot be deleted). Before, the run worked under
    // the starting request's token, which nothing could cancel once that
    // request had answered.
    let session_number = svc.session.as_deref().and_then(|s| svc.sessions.as_ref()?.number(s));
    let listed = svc.threads.register(
        &svc.database,
        "User",
        &principal().user,
        format!("Debug /api/v1/Processes('{}')", process.name),
        session_number,
    );
    let token = listed.info.token.clone();
    // The run's error logs are stored as it ends, however it ends: stored
    // as a command answered, a run ended by its timeout or a cancel left
    // none.
    let error_logs = svc.error_logs.clone();
    let on_end = Box::new(move |o: &saltydb_ti::Outcome| {
        for log in o.child_logs.iter().chain(o.log.as_ref()) {
            error_logs.add(log);
        }
        drop(listed);
    });
    let session =
        debug::start_with(db.clone(), process, args, env, svc.debug_sessions.next_id(), timeout, token, on_end);
    svc.debug_sessions.add(session.clone());
    Ok(session)
}

fn breakpoints(s: &Arc<DebugSession>, method: &str, key: &Option<Key>, body: &[u8], prefix: &str) -> R<Reply> {
    let base = format!("{prefix}$metadata#ProcessDebugContexts('{}')/Breakpoints", s.id);
    let find = |id: &str| -> R<Breakpoint> {
        let id: i32 = id.parse().map_err(|_| bad_request("invalid breakpoint id"))?;
        s.snapshot()
            .breakpoints
            .into_iter()
            .find(|b| b.id == id)
            .ok_or_else(|| Reply::from(Error::not_found("ProcessDebugContextBreakpoint", id.to_string())))
    };
    match (method, key) {
        ("GET", None) => {
            let value: Vec<Value> = s.snapshot().breakpoints.iter().map(breakpoint_json).collect();
            Ok(Reply::json(200, json!({ "@odata.context": base, "value": value })))
        }
        ("POST", None) => {
            let v = parse_body(body)?;
            let b = parse_breakpoint(&v, None)?;
            // A breakpoint given an id keeps it, and an id taken is refused
            // as the reference server refuses it: a client goes on to
            // address the breakpoint by the id it gave (renumbered, its
            // next PATCH or DELETE reached another breakpoint or none).
            let b = if v.get("ID").is_some_and(|x| !x.is_null()) {
                s.add_breakpoint_as_given(b).ok_or_else(|| {
                    Reply::error(
                        409,
                        "278",
                        format!("A breakpoint with ID \"{}\" already exists. Failed to create breakpoint.", id_of(&v)),
                    )
                })?
            } else {
                s.add_breakpoint(b)
            };
            let mut v = breakpoint_json(&b);
            prepend_context(&mut v, format!("{base}/{}/$entity", type_cast(&b)));
            Ok(Reply::json(201, v))
        }
        ("GET", Some(Key::Single(id))) => {
            let b = find(id)?;
            let mut v = breakpoint_json(&b);
            prepend_context(&mut v, format!("{base}/{}/$entity", type_cast(&b)));
            Ok(Reply::json(200, v))
        }
        ("PATCH", Some(Key::Single(id))) => {
            let old = find(id)?;
            let mut b = parse_breakpoint(&parse_body(body)?, Some(&old))?;
            // The breakpoint addressed is the one changed, whatever `ID` the
            // body gives (as on the reference server): taken from the body,
            // a PATCH of one breakpoint changed another, or none while
            // answering as if it had.
            b.id = old.id;
            if !s.update_breakpoint(b.clone()) {
                // (Deleted by another client in between.)
                return Err(Reply::from(Error::not_found("ProcessDebugContextBreakpoint", old.id.to_string())));
            }
            let mut v = breakpoint_json(&b);
            prepend_context(&mut v, format!("{base}/{}/$entity", type_cast(&b)));
            Ok(Reply::json(200, v))
        }
        ("DELETE", Some(Key::Single(id))) => {
            let old = find(id)?;
            s.remove_breakpoint(old.id);
            Ok(Reply::no_content())
        }
        _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
    }
}

/// The `ID` a breakpoint's body gives, as it gives it.
fn id_of(v: &Value) -> String {
    match v.get("ID") {
        Some(Value::String(s)) => s.clone(),
        Some(x) => x.to_string(),
        None => String::new(),
    }
}

fn type_cast(b: &Breakpoint) -> String {
    crate::compat::type_name(match b.kind {
        BreakpointKind::Line { .. } => "ProcessDebugContextLineBreakpoint",
        BreakpointKind::Data { .. } => "ProcessDebugContextDataBreakpoint",
    })
}

fn breakpoint_json(b: &Breakpoint) -> Value {
    let mut m = Map::new();
    m.insert("@odata.type".into(), format!("#{}", type_cast(b)).into());
    m.insert("ID".into(), b.id.into());
    m.insert("Enabled".into(), b.enabled.into());
    m.insert("HitMode".into(), b.hit_mode.as_str().into());
    m.insert("HitCount".into(), b.hit_count.into());
    m.insert("Expression".into(), b.expression.clone().into());
    match &b.kind {
        BreakpointKind::Line { process, procedure, line } => {
            m.insert("ProcessName".into(), process.clone().into());
            m.insert("Procedure".into(), procedure.as_str().into());
            m.insert("LineNumber".into(), (*line).into());
        }
        BreakpointKind::Data { variable } => {
            m.insert("VariableName".into(), variable.clone().into());
        }
    }
    Value::Object(m)
}

fn parse_breakpoint(v: &Value, old: Option<&Breakpoint>) -> R<Breakpoint> {
    let ty = v.get("@odata.type").and_then(Value::as_str).unwrap_or("");
    let kind = if ty.ends_with("LineBreakpoint") || (ty.is_empty() && v.get("LineNumber").is_some()) {
        let procedure = match v.get("Procedure").and_then(Value::as_str) {
            Some(p) => Procedure::ALL
                .into_iter()
                .find(|x| x.as_str().eq_ignore_ascii_case(p))
                .ok_or_else(|| bad_request(format!("invalid Procedure '{p}'")))?,
            None => Procedure::Prolog,
        };
        BreakpointKind::Line {
            process: v.get("ProcessName").and_then(Value::as_str).unwrap_or_default().to_string(),
            procedure,
            line: v.get("LineNumber").and_then(Value::as_u64).unwrap_or(0) as u32,
        }
    } else if ty.ends_with("DataBreakpoint") || (ty.is_empty() && v.get("VariableName").is_some()) {
        BreakpointKind::Data { variable: v.get("VariableName").and_then(Value::as_str).unwrap_or_default().to_string() }
    } else if let Some(o) = old {
        o.kind.clone()
    } else {
        return Err(bad_request("Only line and data breakpoints are supported."));
    };
    let base = old.cloned();
    let expression = v
        .get("Expression")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(base.as_ref().map(|b| b.expression.clone()))
        .unwrap_or_default();
    // A condition that does not parse is refused when it is set (as on the
    // reference server); one that cannot be worked out where it is reached
    // (a variable the process does not have) only keeps the breakpoint
    // from being hit. (Before, conditions were kept and never looked at:
    // a conditional breakpoint paused on every hit.)
    if let Err(e) = debug::Condition::parse(&expression) {
        return Err(bad_request(format!("Unable to add breakpoint. Invalid expression: {e}")));
    }
    Ok(Breakpoint {
        id: v.get("ID").and_then(Value::as_i64).map(|x| x as i32).or(base.as_ref().map(|b| b.id)).unwrap_or(0),
        enabled: v.get("Enabled").and_then(Value::as_bool).or(base.as_ref().map(|b| b.enabled)).unwrap_or(true),
        hit_mode: match v.get("HitMode").and_then(Value::as_str) {
            Some(m) => HitMode::parse(m).ok_or_else(|| bad_request(format!("invalid HitMode '{m}'")))?,
            None => base.as_ref().map_or(HitMode::BreakAlways, |b| b.hit_mode),
        },
        hit_count: v.get("HitCount").and_then(Value::as_i64).or(base.as_ref().map(|b| b.hit_count)).unwrap_or(0),
        expression,
        kind,
        hits: 0,
    })
}

/// Navigation properties of a context, in metadata order.
const CONTEXT_NAVS: &[&str] = &["CurrentBreakpoint", "CallStack", "Breakpoints"];
const FRAME_NAVS: &[&str] = &["Process", "Variables"];

fn expansions<'a>(opts: &'a QueryOptions, order: &[&str]) -> Vec<(&'static str, &'a QueryOptions)> {
    let mut out: Vec<(&'static str, &QueryOptions)> = Vec::new();
    for name in order {
        if let Some(e) = opts.expand.iter().find(|e| e.property.eq_ignore_ascii_case(name)) {
            let canonical: &'static str = match *name {
                "CurrentBreakpoint" => "CurrentBreakpoint",
                "CallStack" => "CallStack",
                "Breakpoints" => "Breakpoints",
                "Process" => "Process",
                _ => "Variables",
            };
            out.push((canonical, &e.options));
        }
    }
    out
}

fn context_url(opts: &QueryOptions, depth: usize) -> String {
    let order = if depth == 0 { CONTEXT_NAVS } else { FRAME_NAVS };
    let items: Vec<String> = expansions(opts, order)
        .into_iter()
        .map(|(name, nested)| {
            let inner = if name == "CallStack" {
                context_url(nested, depth + 1)
            } else {
                match nested.select.as_ref().filter(|s| !s.is_empty()) {
                    Some(sel) => format!("({})", sel.join(",")),
                    None => String::new(),
                }
            };
            match (inner.is_empty(), depth) {
                (true, _) => name.to_string(),
                (false, 0) => format!("{name}{inner}"),
                (false, _) => format!("{name}+{inner}"),
            }
        })
        .collect();
    if items.is_empty() {
        String::new()
    } else {
        format!("({})", items.join(","))
    }
}

fn context_json(s: &DebugSession, st: &DebugState, opts: &QueryOptions, prefix: &str) -> Value {
    let model_locks: Vec<Value> = if st.status == DebugStatus::Complete {
        Vec::new()
    } else {
        let mut names: Vec<&str> = st.stack.iter().map(|f| f.process.as_str()).collect();
        if names.is_empty() {
            names.push(&s.process);
        }
        names.dedup();
        names
            .iter()
            .map(|n| json!({ "ObjectName": n, "ObjectType": "Process", "LockMode": "Read", "Scope": "Shared" }))
            .collect()
    };
    let mut m = Map::new();
    m.insert(
        "@odata.context".into(),
        format!("{prefix}$metadata#ProcessDebugContexts{}/$entity", context_url(opts, 0)).into(),
    );
    m.insert("ID".into(), s.id.clone().into());
    m.insert("Status".into(), st.status.as_str().into());
    m.insert("LastActivityDuration".into(), st.last_activity.elapsed().as_secs().into());
    m.insert("ObjectLocks".into(), Value::Array(model_locks));
    m.insert(
        "Result".into(),
        st.outcome.as_ref().map_or(Value::Null, |o| json!({ "ProcessExecuteStatusCode": o.status.as_str() })),
    );
    for (nav, nested) in expansions(opts, CONTEXT_NAVS) {
        let v = match nav {
            "CurrentBreakpoint" => st
                .current
                .and_then(|id| st.breakpoints.iter().find(|b| b.id == id))
                .map_or(Value::Null, breakpoint_json),
            "Breakpoints" => Value::Array(st.breakpoints.iter().map(breakpoint_json).collect()),
            _ => Value::Array(
                st.stack
                    .iter()
                    .enumerate()
                    .map(|(i, f)| {
                        let mut fm = Map::new();
                        fm.insert("ID".into(), (i + 1).to_string().into());
                        fm.insert("Procedure".into(), f.procedure.as_str().into());
                        fm.insert("LineNumber".into(), f.line.into());
                        fm.insert("RecordNumber".into(), f.record.into());
                        for (fnav, fopts) in expansions(nested, FRAME_NAVS) {
                            let v = if fnav == "Process" {
                                let mut p = json!({ "Name": f.process });
                                if let Some(sel) = &fopts.select {
                                    if !sel.iter().any(|x| x.eq_ignore_ascii_case("Name")) {
                                        p = json!({});
                                    }
                                }
                                p
                            } else {
                                Value::Array(
                                    f.variables
                                        .iter()
                                        .map(|(n, v)| {
                                            json!({ "Name": n, "Value": match v {
                                                ParamValue::Number(x) => crate::rest::num(*x),
                                                ParamValue::Text(t) => Value::String(t.clone()),
                                            } })
                                        })
                                        .collect(),
                                )
                            };
                            fm.insert(fnav.into(), v);
                        }
                        Value::Object(fm)
                    })
                    .collect(),
            ),
        };
        m.insert(nav.into(), v);
    }
    Value::Object(m)
}
