//! Chore resources (`Chores`, their tasks and actions) and the scheduler
//! that runs active chores.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::{json, Map, Value};

use saltydb_core::{Database, Error, Op};
use saltydb_ti::{self as ti, Chore, ChorePatch, ChoreTask, ParamValue};

use crate::odata::{Key, QueryOptions, Segment};
use crate::process::ErrorLogs;
use crate::rest::{bad_request, parse_body, prepend_context_map, principal, select_props, Backend, Call, Reply, R};

pub fn handles(segs: &[Segment]) -> bool {
    segs.first().is_some_and(|s| s.name.eq_ignore_ascii_case("Chores"))
}

pub fn dispatch(db: &mut dyn Backend, call: &Call<'_>) -> R<Reply> {
    let Call { svc, method, segs, opts, body, prefix, .. } = *call;
    let model = db.model();
    let who = principal();
    let admin_only = |code: &'static str| -> R<()> {
        if principal().admin {
            Ok(())
        } else {
            Err(Reply::error(400, code, "Chores can only be changed by administrators."))
        }
    };
    match (method, &segs[0].key, segs.len()) {
        ("GET", None, 1) => {
            // Users outside ADMIN see the chores they may run.
            let mut items: Vec<Map<String, Value>> = model
                .chores()
                .filter(|c| who.chore_level(&model, &c.name) >= saltydb_core::security::Level::Read)
                .map(|c| render(&model, c, opts))
                .collect::<R<_>>()?;
            if let Some(f) = &opts.filter {
                let mut kept = Vec::new();
                for m in items {
                    if crate::filter::evaluate(f, &crate::process::JsonTarget(&m))
                        .map_err(|_| bad_request("The request is not valid."))?
                    {
                        kept.push(m);
                    }
                }
                items = kept;
            }
            let total = items.len();
            let items: Vec<Value> = items
                .into_iter()
                .skip(opts.skip.unwrap_or(0))
                .take(opts.top.unwrap_or(usize::MAX))
                .map(Value::Object)
                .collect();
            let mut out = Map::new();
            out.insert(
                "@odata.context".into(),
                format!("{prefix}$metadata#Chores{}", context("Chore", opts, 0)).into(),
            );
            if opts.count {
                out.insert("@odata.count".into(), total.into());
            }
            out.insert("value".into(), Value::Array(items));
            Ok(Reply::json(200, Value::Object(out)))
        }
        ("POST", None, 1) => {
            admin_only("63")?;
            let v = parse_body(body)?;
            let chore = parse(&model, &v, None)?;
            if model.chore(&chore.name).is_ok() {
                return Err(bad_request(format!("Chore '{}' already exists.", chore.name)).retried_if_behind());
            }
            db.execute(vec![Op::SetChore { chore: chore.clone() }])?;
            let mut out = render(&model, &chore, &QueryOptions::default())?;
            prepend_context_map(&mut out, format!("{prefix}$metadata#Chores/$entity"));
            Ok(Reply::json(201, Value::Object(out)))
        }
        (_, Some(Key::Single(name)), n) => {
            // A chore the user may not run does not exist for them.
            if who.chore_level(&model, name) < saltydb_core::security::Level::Read {
                return Err(Reply::from(Error::not_found("Chore", name.clone())));
            }
            let chore = model.chore(name).map_err(Reply::from)?.clone();
            let execute =
                n == 2 && method == "POST" && crate::compat::unqualify(&segs[1].name).as_deref() == Some("execute");
            if !matches!(method, "GET") && !execute {
                admin_only(if method == "PATCH" { "67" } else { "63" })?;
            }
            match (method, n) {
                ("GET", 1) => {
                    let mut out = render(&model, &chore, opts)?;
                    prepend_context_map(
                        &mut out,
                        format!("{prefix}$metadata#Chores{}/$entity", context("Chore", opts, 0)),
                    );
                    Ok(Reply::json(200, Value::Object(out)))
                }
                ("PATCH", 1) => {
                    let v = parse_body(body)?;
                    let updated = parse(&model, &v, Some(&chore))?;
                    let patch = patch_of(&v, &chore, &updated);
                    db.execute(vec![Op::PatchChore { name: chore.name.clone(), patch }])?;
                    let mut out = render(&model, &updated, &QueryOptions::default())?;
                    prepend_context_map(&mut out, format!("{prefix}$metadata#Chores/$entity"));
                    Ok(Reply::json(200, Value::Object(out)))
                }
                ("DELETE", 1) => {
                    db.execute(vec![Op::DeleteChore { name: chore.name.clone() }])?;
                    Ok(Reply::no_content())
                }
                ("GET", 2) if segs[1].name.eq_ignore_ascii_case("Tasks") => {
                    let entity = crate::rest::entity("Chores", &chore.name);
                    match &segs[1].key {
                        None => {
                            let value: Vec<Value> = chore
                                .tasks
                                .iter()
                                .enumerate()
                                .map(|(i, t)| render_task(&model, i, t, opts).map(Value::Object))
                                .collect::<R<_>>()?;
                            let ctx = format!("{prefix}$metadata#{entity}/Tasks{}", context("ChoreTask", opts, 0));
                            Ok(Reply::json(200, json!({ "@odata.context": ctx, "value": value })))
                        }
                        Some(Key::Single(step)) => {
                            let i: usize = step.parse().map_err(|_| bad_request("invalid task step"))?;
                            let t = chore
                                .tasks
                                .get(i)
                                .ok_or_else(|| Reply::from(Error::not_found("ChoreTask", step.clone())))?;
                            let mut out = render_task(&model, i, t, opts)?;
                            let ctx =
                                format!("{prefix}$metadata#{entity}/Tasks{}/$entity", context("ChoreTask", opts, 0));
                            prepend_context_map(&mut out, ctx);
                            Ok(Reply::json(200, Value::Object(out)))
                        }
                        _ => Err(bad_request("invalid task key")),
                    }
                }
                ("POST", 2) => {
                    let action = crate::compat::unqualify(&segs[1].name).unwrap_or_default();
                    match action.as_str() {
                        "execute" => {
                            let database = db
                                .database()
                                .cloned()
                                .ok_or_else(|| bad_request("Chores cannot run inside a change set."))?;
                            let failed = run(
                                &database,
                                &svc.error_logs,
                                &chore,
                                &principal().user,
                                principal().admin,
                                crate::process::refused_lately(&database, svc),
                            )?;
                            if failed {
                                Err(Reply::error(500, "278", "Chore execution finished with errors."))
                            } else {
                                Ok(Reply::no_content())
                            }
                        }
                        "activate" | "deactivate" => {
                            let patch = ChorePatch { active: Some(action == "activate"), ..Default::default() };
                            db.execute(vec![Op::PatchChore { name: chore.name.clone(), patch }])?;
                            Ok(Reply::no_content())
                        }
                        "setserverlocalstarttime" => {
                            let v = parse_body(body)?;
                            let date = v
                                .get("StartDate")
                                .and_then(Value::as_str)
                                .ok_or_else(|| bad_request("'StartDate' is required"))?;
                            let time = v.get("StartTime").and_then(Value::as_str).unwrap_or("00:00:00");
                            let start = parse_time(&format!("{date}T{time}Z"))
                                .ok_or_else(|| bad_request("invalid start date or time"))?;
                            let patch = ChorePatch { start_ms: Some(start), ..Default::default() };
                            db.execute(vec![Op::PatchChore { name: chore.name.clone(), patch }])?;
                            Ok(Reply::no_content())
                        }
                        _ => Err(Reply::error(
                            404,
                            "278",
                            format!("'{}' is not a property or action of Chore.", segs[1].name),
                        )),
                    }
                }
                _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
            }
        }
        _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
    }
}

/// Runs a chore as an administrator (startup chores).
pub(crate) fn run_as_admin(db: &Arc<Database>, logs: &ErrorLogs, chore: &Chore) -> R<bool> {
    run(db, logs, chore, "Admin", true, None)
}

/// Runs a chore and stores its tasks' error logs. Returns whether any task
/// failed.
fn run(
    db: &Arc<Database>,
    logs: &ErrorLogs,
    chore: &Chore,
    user: &str,
    security_access: bool,
    refuse: Option<fn(&Op) -> bool>,
) -> R<bool> {
    let mut env = crate::process::run_env(db, logs, user, security_access);
    env.refuse = refuse;
    let outcomes = ti::execute_chore(db, chore, &env).map_err(crate::process::ran)?;
    for t in &outcomes {
        if let Some(o) = &t.outcome {
            for log in o.child_logs.iter().chain(o.log.as_ref()) {
                logs.add(log);
            }
        }
    }
    Ok(outcomes.iter().any(|t| t.failed()))
}

/// Runs the active chores of a database when they are due, until the
/// database is dropped. On a cluster, only the catalog node schedules.
/// Runs the active chores of `db` when they are due, until the database is
/// gone or `stopping` is set (the server stops: its running work is waited
/// for, and none is started).
pub fn spawn_scheduler(
    db: Weak<Database>,
    logs: Arc<ErrorLogs>,
    threads: Arc<crate::threads::Threads>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
) {
    let _ = std::thread::Builder::new().name("saltydb-chores".into()).spawn(move || {
        let mut due: HashMap<String, i64> = HashMap::new();
        loop {
            std::thread::sleep(Duration::from_millis(500));
            if stopping.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            let Some(db) = db.upgrade() else { return };
            if db.config().sharding.role.as_ref().is_some_and(|r| !r.catalog) {
                continue;
            }
            let now = crate::rest::now_ms() as i64;
            let model = db.model();
            let active: Vec<Arc<Chore>> = model.chores().filter(|c| c.active).cloned().collect();
            due.retain(|name, _| active.iter().any(|c| c.name.eq_ignore_ascii_case(name)));
            for chore in active {
                let key = chore.name.to_lowercase();
                let next = *due.entry(key.clone()).or_insert_with(|| chore.next_run(now).unwrap_or(i64::MAX));
                if next > now {
                    continue;
                }
                // Listed (and cancellable) while it runs.
                let registration =
                    threads.register(db.name(), "Chore", "Admin", format!("Chore: {}", chore.name), None);
                // (Asked once listed: a stopping server waits for what is
                // listed when it stops, and what is listed after sees this.)
                if stopping.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let previous = saltydb_core::cancel::install(Some(registration.info.token.clone()));
                let result = run(&db, &logs, &chore, "Admin", true, None);
                saltydb_core::cancel::install(previous);
                drop(registration);
                if let Err(e) = result {
                    tracing::error!(chore = %chore.name, status = e.status, "scheduled chore failed");
                }
                // Missed runs are skipped.
                due.insert(key, chore.next_run(crate::rest::now_ms() as i64 + 1).unwrap_or(i64::MAX));
            }
        }
    });
}

// ---------------------------------------------------------------------------
// JSON <-> definitions
// ---------------------------------------------------------------------------

const CHORE_PROPS: &[&str] =
    &["Name", "StartTime", "DSTSensitive", "Active", "ExecutionMode", "Frequency", "Attributes"];
const TASK_PROPS: &[&str] = &["Step", "Parameters"];

/// The select/expand part of a context URL (`(Tasks(Process+(Name)))`).
fn context(t: &str, opts: &QueryOptions, depth: usize) -> String {
    let declared: &[&str] = match t {
        "Chore" => CHORE_PROPS,
        "ChoreTask" => TASK_PROPS,
        _ => &[],
    };
    let mut items: Vec<String> = Vec::new();
    if let Some(sel) = opts.select.as_ref().filter(|s| !s.iter().any(|x| x == "*")) {
        let mut sel = sel.clone();
        sel.sort_by_key(|s| declared.iter().position(|d| d.eq_ignore_ascii_case(s)).unwrap_or(usize::MAX));
        items.extend(sel);
    }
    for e in &opts.expand {
        let target = if e.property.eq_ignore_ascii_case("Tasks") { "ChoreTask" } else { "Process" };
        let inner = context(target, &e.options, depth + 1);
        let name = if target == "ChoreTask" { "Tasks" } else { "Process" };
        items.push(match (inner.is_empty(), depth) {
            (true, _) => name.to_string(),
            (false, 0) => format!("{name}{inner}"),
            (false, _) => format!("{name}+{inner}"),
        });
    }
    if items.is_empty() {
        String::new()
    } else {
        format!("({})", items.join(","))
    }
}

fn render(model: &saltydb_core::Model, c: &Chore, opts: &QueryOptions) -> R<Map<String, Value>> {
    let mut m = Map::new();
    m.insert("Name".into(), c.name.clone().into());
    m.insert("StartTime".into(), format_time(c.start_ms).into());
    m.insert("DSTSensitive".into(), c.dst_sensitive.into());
    m.insert("Active".into(), c.active.into());
    m.insert("ExecutionMode".into(), (if c.multiple_commit { "MultipleCommit" } else { "SingleCommit" }).into());
    m.insert("Frequency".into(), format_duration(c.frequency_secs).into());
    m.insert("Attributes".into(), json!({ "Caption": c.name }));
    let tag = crate::rest::entity_tag("Chores", &m);
    let mut out = Map::new();
    out.insert("@odata.etag".into(), tag.into());
    out.extend(m);
    let mut out = select_props(out, opts.select.as_deref(), Some(crate::rest::entity("Chores", &c.name)));
    for e in &opts.expand {
        if e.property.eq_ignore_ascii_case("Tasks") {
            let tasks = c
                .tasks
                .iter()
                .enumerate()
                .map(|(i, t)| render_task(model, i, t, &e.options).map(Value::Object))
                .collect::<R<Vec<_>>>()?;
            out.insert("Tasks".into(), Value::Array(tasks));
        } else {
            return Err(bad_request(format!("'{}' is not a navigation property of type 'Chore'", e.property)));
        }
    }
    Ok(out)
}

fn render_task(model: &saltydb_core::Model, step: usize, t: &ChoreTask, opts: &QueryOptions) -> R<Map<String, Value>> {
    let mut params = t.parameters.clone();
    params.sort_by_key(|(n, _)| n.to_lowercase());
    let mut m = Map::new();
    m.insert("Step".into(), step.into());
    m.insert(
        "Parameters".into(),
        Value::Array(
            params
                .iter()
                .map(|(n, v)| {
                    json!({ "Name": n, "Value": match v {
                        ParamValue::Number(x) => crate::rest::num(*x),
                        ParamValue::Text(s) => Value::String(s.clone()),
                    } })
                })
                .collect(),
        ),
    );
    let mut out = select_props(m, opts.select.as_deref(), None);
    for e in &opts.expand {
        if !e.property.eq_ignore_ascii_case("Process") {
            return Err(bad_request(format!("'{}' is not a navigation property of type 'ChoreTask'", e.property)));
        }
        let v = match model.process(&t.process) {
            Ok(p) => Value::Object(crate::process::render_selected(p, &e.options)),
            Err(_) => Value::Null,
        };
        out.insert("Process".into(), v);
    }
    Ok(out)
}

/// A chore from a request body; `base` is the chore being patched (its
/// tasks are kept and given ones appended, like the reference server).
fn parse(model: &saltydb_core::Model, v: &Value, base: Option<&Chore>) -> R<Chore> {
    let name = match (v.get("Name").and_then(Value::as_str), base) {
        (Some(n), _) => n.to_string(),
        (None, Some(b)) => b.name.clone(),
        (None, None) => return Err(bad_request("'Name' is required")),
    };
    let mut c = base.cloned().unwrap_or_else(|| Chore::new(&name, crate::rest::now_ms() as i64));
    if base.is_some_and(|b| !b.name.eq_ignore_ascii_case(&name)) {
        return Err(bad_request("A chore cannot be renamed."));
    }
    if let Some(t) = v.get("StartTime").and_then(Value::as_str) {
        // Given start times keep whole seconds.
        c.start_ms = parse_time(t).ok_or_else(|| bad_request(format!("invalid StartTime '{t}'")))? / 1000 * 1000;
    }
    if let Some(b) = v.get("DSTSensitive").and_then(Value::as_bool) {
        c.dst_sensitive = b;
    }
    if let Some(b) = v.get("Active").and_then(Value::as_bool) {
        c.active = b;
    }
    if let Some(m) = v.get("ExecutionMode").and_then(Value::as_str) {
        c.multiple_commit = match m.to_ascii_lowercase().as_str() {
            "multiplecommit" => true,
            "singlecommit" => false,
            _ => return Err(bad_request(format!("invalid ExecutionMode '{m}'"))),
        };
    }
    if let Some(f) = v.get("Frequency").and_then(Value::as_str) {
        c.frequency_secs = parse_duration(f).ok_or_else(|| bad_request(format!("invalid Frequency '{f}'")))?;
    }
    let tasks = match v.get("Tasks") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(list)) => list,
        Some(_) => return Err(bad_request("'Tasks' must be an array")),
    };
    for t in tasks {
        let bind = t
            .get("Process@odata.bind")
            .and_then(Value::as_str)
            .ok_or_else(|| bad_request("each task needs 'Process@odata.bind'"))?;
        let segs = crate::rest::bind_path(bind)?;
        let pname = match segs.as_slice() {
            [Segment { name, key: Some(Key::Single(p)) }] if name.eq_ignore_ascii_case("Processes") => p.clone(),
            _ => return Err(bad_request(format!("invalid process binding '{bind}'"))),
        };
        let process = model.process(&pname).map_err(Reply::from)?;
        let mut parameters = Vec::new();
        for p in t.get("Parameters").and_then(Value::as_array).into_iter().flatten() {
            let pn = p
                .get("Name")
                .and_then(Value::as_str)
                .ok_or_else(|| bad_request("task parameter 'Name' is required"))?;
            let Some(def) = process.parameters.iter().find(|d| d.name.eq_ignore_ascii_case(pn)) else {
                return Err(Reply::error(
                    400,
                    "248",
                    "Mismatch between task parameter count and process parameter count",
                ));
            };
            let value = match p.get("Value") {
                Some(Value::Number(n)) => ParamValue::Number(n.as_f64().unwrap_or(0.0)),
                Some(Value::String(s)) => ParamValue::Text(s.clone()),
                _ => def.value.clone(),
            };
            parameters.push((def.name.clone(), value));
        }
        c.tasks.push(ChoreTask { process: process.name.clone(), parameters });
    }
    Ok(c)
}

/// The settings of `updated` (`parse` of `v` over `base`) that `v` gives,
/// and the tasks it appends: the change sent, applied to the chore as the
/// catalog holds it when it lands. (The whole chore as this node had it put
/// back settings changed, and dropped tasks added, meanwhile through other
/// nodes.)
fn patch_of(v: &Value, base: &Chore, updated: &Chore) -> ChorePatch {
    // (Given as `parse` takes them: a value of another type is passed over.)
    let text = |k: &str| v.get(k).is_some_and(Value::is_string);
    let flag = |k: &str| v.get(k).is_some_and(Value::is_boolean);
    ChorePatch {
        start_ms: text("StartTime").then_some(updated.start_ms),
        dst_sensitive: flag("DSTSensitive").then_some(updated.dst_sensitive),
        active: flag("Active").then_some(updated.active),
        multiple_commit: text("ExecutionMode").then_some(updated.multiple_commit),
        frequency_secs: text("Frequency").then_some(updated.frequency_secs),
        add_tasks: updated.tasks[base.tasks.len()..].to_vec(),
    }
}

/// The longest a chore's frequency may be: a thousand years (anything
/// longer is a mistake, and must not overflow the schedule's arithmetic).
const MAX_FREQUENCY_SECS: u64 = 1000 * 366 * 86_400;

/// `P1DT02H03M04S`, `PT90M`, ... in seconds (`None`: not a duration, or
/// longer than `MAX_FREQUENCY_SECS`).
fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim().strip_prefix('P')?;
    let (date, time) = s.split_once('T').unwrap_or((s, ""));
    let mut total = 0u64;
    let mut num = String::new();
    for (part, units) in [(date, &[('D', 86_400u64)][..]), (time, &[('H', 3600), ('M', 60), ('S', 1)][..])] {
        for ch in part.chars() {
            if ch.is_ascii_digit() || ch == '.' {
                num.push(ch);
                continue;
            }
            let mult = units.iter().find(|(u, _)| *u == ch.to_ascii_uppercase())?.1;
            let part = num.parse::<f64>().ok()? * mult as f64;
            if !(0.0..=MAX_FREQUENCY_SECS as f64).contains(&part) {
                return None;
            }
            total = total.checked_add(part as u64).filter(|t| *t <= MAX_FREQUENCY_SECS)?;
            num.clear();
        }
        if !num.is_empty() {
            return None;
        }
    }
    Some(total)
}

use saltydb_core::time::iso_duration as format_duration;

/// An ISO 8601 date-time (`2026-01-01T08:00:00Z`, `...T03:00-05:00`,
/// fractions allowed) as ms since the Unix epoch.
pub(crate) fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, rest) = s.split_once('T')?;
    let mut d = date.split('-');
    let (y, m, day): (i64, i64, i64) = (d.next()?.parse().ok()?, d.next()?.parse().ok()?, d.next()?.parse().ok()?);
    // (Years of four digits: the arithmetic below stays in range.)
    if !(1..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    let (clock, offset_secs) = if let Some(c) = rest.strip_suffix('Z') {
        (c, 0)
    } else if let Some(i) = rest.rfind(['+', '-']) {
        let (c, off) = rest.split_at(i);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let mut o = off[1..].split(':');
        let (oh, om): (i64, i64) = (o.next()?.parse().ok()?, o.next().unwrap_or("0").parse().ok()?);
        (c, sign * (oh * 3600 + om * 60))
    } else {
        (rest, 0)
    };
    let mut t = clock.split(':');
    let hh: i64 = t.next()?.parse().ok()?;
    let mm: i64 = t.next()?.parse().ok()?;
    let ss: f64 = t.next().unwrap_or("0").parse().ok()?;
    if !(0..=24).contains(&hh) || !(0..60).contains(&mm) || !(0.0..61.0).contains(&ss) || offset_secs.abs() > 86_400 {
        return None;
    }
    let days = saltydb_core::time::days_from_civil(y, m as u32, day as u32);
    let secs = days * 86_400 + hh * 3600 + mm * 60 - offset_secs;
    Some(secs * 1000 + (ss * 1000.0).round() as i64)
}

/// UTC, seconds and milliseconds only when present (`2026-01-01T08:00Z`).
pub(crate) fn format_time(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let (y, mo, d) = saltydb_core::time::civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (rem / 3600, rem / 60 % 60, rem % 60);
    let mut out = format!("{y:04}-{mo:02}-{d:02}T{hh:02}:{mm:02}");
    if ss != 0 || millis != 0 {
        out.push_str(&format!(":{ss:02}"));
    }
    if millis != 0 {
        out.push_str(&format!(".{millis:03}"));
    }
    out.push('Z');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_durations() {
        assert_eq!(parse_duration("P1DT02H03M04S"), Some(93_784));
        assert_eq!(parse_duration("PT90M"), Some(5400));
        assert_eq!(format_duration(5400), "P0DT01H30M00S");
        let t = parse_time("2026-01-01T03:00-05:00").unwrap();
        assert_eq!(t, parse_time("2026-01-01T08:00:00Z").unwrap());
        assert_eq!(format_time(t), "2026-01-01T08:00Z");
        assert_eq!(format_time(parse_time("2026-03-04T05:06:07.5Z").unwrap()), "2026-03-04T05:06:07.500Z");
    }

    /// Out of range is not a duration or a time (it would overflow the
    /// schedule).
    #[test]
    fn durations_and_times_out_of_range() {
        assert_eq!(parse_duration("P365000D"), Some(365_000 * 86_400));
        for d in ["P99999999999999999999D", "P400000D", "PT1e30S", "P-1D", "P1D2"] {
            assert_eq!(parse_duration(d), None, "{d}");
        }
        for t in ["99999999999-01-01T00:00Z", "2026-13-01T00:00Z", "2026-01-01T25:00Z", "2026-01-01T00:00+999999:00"] {
            assert_eq!(parse_time(t), None, "{t}");
        }
    }
}
