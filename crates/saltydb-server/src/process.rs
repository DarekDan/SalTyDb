//! Process resources: `Processes`, their execution and compile actions,
//! unbound `ExecuteProcessWithReturn` / `CompileProcess`, and the process
//! error logs (`ErrorLogFiles`, `Processes('p')/ErrorLogs`).

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use saltydb_core::{Database, Error, Op};
use saltydb_ti::{self as ti, DataSource, ParamValue, Parameter, Process, SourceValue, VarKind, Variable};

use crate::filter::{self, Target};
use crate::odata::{Key, QueryOptions, Segment};
use crate::rest::{
    bad_request, parse_body, prepend_context_map, principal, select_props, Backend, Body, Call, Reply, Services, R,
};

/// One stored error log.
pub struct LogFile {
    pub filename: String,
    pub process: String,
    pub timestamp: String,
    pub content: String,
}

/// The error logs of one database, newest last.
pub struct ErrorLogs {
    files: Mutex<VecDeque<Arc<LogFile>>>,
    max: usize,
    counter: Arc<std::sync::atomic::AtomicU64>,
    /// Where runs started by `RunProcess` are listed while they run.
    threads: Option<Arc<crate::threads::Threads>>,
}

/// What a process run asks of the server: names for its error log, the
/// log directory, a shutdown.
#[derive(Debug)]
struct RunHooks {
    counter: Arc<std::sync::atomic::AtomicU64>,
    directory: String,
    threads: Option<Arc<crate::threads::Threads>>,
    database: String,
}

impl ti::Hooks for RunHooks {
    fn error_log_name(&self, process: &str) -> Option<String> {
        let n = self.counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(log_name(&time::now().compact, n, process))
    }
    fn error_log_directory(&self) -> String {
        self.directory.clone()
    }
    fn shutdown(&self) {
        tracing::warn!("ServerShutDown called by a process: the server stops");
        crate::STOP.notify_one();
    }
    fn background(
        &self,
        process: &str,
        user: &str,
    ) -> Option<(saltydb_core::cancel::Token, Box<dyn std::any::Any + Send>)> {
        let registration =
            self.threads.as_ref()?.register(&self.database, "Process", user, format!("RunProcess: {process}"), None);
        Some((registration.info.token.clone(), Box::new(registration)))
    }
}

fn log_name(compact: &str, n: u64, process: &str) -> String {
    format!("ProcessError_{compact}_{n:08}_{process}.log")
}

/// The settings a process run gets on this server.
pub(crate) fn run_env(db: &Database, logs: &ErrorLogs, user: &str, security_access: bool) -> ti::Env {
    let cfg = db.config();
    let file_root = cfg.processes.file_directory.clone().unwrap_or_else(|| cfg.storage.data_directory.clone());
    // (Error logs are kept in memory: the directory named is the one
    // relative file names resolve against.)
    let mut directory = std::path::absolute(&file_root).unwrap_or_else(|_| file_root.clone()).display().to_string();
    if !directory.ends_with(std::path::MAIN_SEPARATOR) {
        directory.push(std::path::MAIN_SEPARATOR);
    }
    ti::Env {
        file_root,
        user: user.to_string(),
        max_depth: cfg.processes.max_nesting,
        security_access,
        hash_password: Some(crate::auth::hash_password),
        verify_password: Some(crate::auth::verify_password),
        sandbox: None,
        hooks: Some(Arc::new(RunHooks {
            counter: logs.counter.clone(),
            directory,
            threads: logs.threads.clone(),
            database: db.name().to_string(),
        })),
        allow_commands: cfg.processes.allow_execute_command,
        commands_inherit_environment: cfg.processes.execute_command_inherits_environment,
        files_anywhere: cfg.processes.allow_files_outside_directory,
        refuse: None,
    }
}

impl ErrorLogs {
    pub fn new(max: usize) -> ErrorLogs {
        ErrorLogs { files: Mutex::new(VecDeque::new()), max: max.max(1), counter: Default::default(), threads: None }
    }

    /// Has the runs `RunProcess` starts listed in `threads`.
    pub fn listing_in(mut self, threads: Arc<crate::threads::Threads>) -> ErrorLogs {
        self.threads = Some(threads);
        self
    }

    /// Stores a run's log and returns its file name.
    pub(crate) fn add(&self, log: &ti::ErrorLog) -> String {
        let now = time::now();
        let filename = log.filename.clone().unwrap_or_else(|| {
            let n = self.counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            log_name(&now.compact, n, &log.process)
        });
        let mut content = String::from('\u{feff}');
        for line in &log.lines {
            content.push_str(line);
            content.push_str("\r\n");
        }
        let mut files = self.files.lock();
        files.push_back(Arc::new(LogFile {
            filename: filename.clone(),
            process: log.process.clone(),
            timestamp: now.iso,
            content,
        }));
        while files.len() > self.max {
            files.pop_front();
        }
        filename
    }

    fn get(&self, name: &str) -> Option<Arc<LogFile>> {
        self.files.lock().iter().find(|f| f.filename.eq_ignore_ascii_case(name)).cloned()
    }

    fn all(&self) -> Vec<Arc<LogFile>> {
        self.files.lock().iter().cloned().collect()
    }
}

/// Whether a path addresses process resources (handled here).
pub fn handles(segs: &[Segment]) -> bool {
    segs.first().is_some_and(|s| {
        ["processes", "errorlogfiles", "executeprocesswithreturn", "compileprocess"]
            .contains(&s.name.to_ascii_lowercase().as_str())
    })
}

pub fn dispatch(db: &mut dyn Backend, call: &Call<'_>) -> R<Reply> {
    let Call { svc, method, segs, opts, body, prefix, .. } = *call;
    let root = segs[0].name.to_ascii_lowercase();
    let model = db.model();
    match (root.as_str(), method, &segs[0].key, segs.len()) {
        ("processes", "GET", None, 1) => {
            // Users outside ADMIN see the processes they may run.
            let who = principal();
            let mut items: Vec<Map<String, Value>> = sorted(&model)
                .iter()
                .filter(|p| who.process_level(&model, &p.name) >= saltydb_core::security::Level::Read)
                .map(|p| render(p))
                .collect();
            items = query(items, opts)?;
            let mut out = Map::new();
            out.insert("@odata.context".into(), format!("{prefix}$metadata#Processes{}", select_context(opts)).into());
            if opts.count {
                out.insert("@odata.count".into(), items.len().into());
            }
            out.insert("value".into(), Value::Array(items.into_iter().map(Value::Object).collect()));
            Ok(Reply::json(200, Value::Object(out)))
        }
        ("processes", "POST", None, 1) => {
            require_admin_code("63")?;
            let v = parse_body(body)?;
            let p = parse(&v, None)?;
            crate::rest::refuse_signs(&p.name)?;
            if model.process(&p.name).is_ok() {
                return Err(bad_request(format!("Process '{}' already exists.", p.name)).retried_if_behind());
            }
            db.execute(vec![Op::SetProcess { process: p.clone() }])?;
            let mut out = render(&p);
            prepend_context_map(&mut out, format!("{prefix}$metadata#Processes/$entity"));
            Ok(Reply::json(201, Value::Object(out)).with_header("Location", crate::rest::entity("Processes", &p.name)))
        }
        ("processes", _, Some(Key::Single(name)), n) => {
            // A process the user may not run does not exist for them.
            if principal().process_level(&model, name) < saltydb_core::security::Level::Read {
                return Err(Reply::from(Error::not_found("Process", name.clone())));
            }
            let p = model.process(name).map_err(Reply::from)?.clone();
            let changing =
                matches!(method, "PATCH" | "DELETE") || (n == 2 && segs[1].name.eq_ignore_ascii_case("ErrorLogs"));
            if changing {
                require_admin_code(if method == "PATCH" { "67" } else { "63" })?;
            }
            match (method, n) {
                ("GET", 1) => {
                    let mut out =
                        select_props(render(&p), opts.select.as_deref(), opts.select.as_ref().map(|_| process_id(&p)));
                    let mut shown = select_context(opts);
                    // `$expand=ErrorLogs($select=Timestamp;$top=n)`
                    if let Some(e) = opts.expand.iter().find(|e| e.property.eq_ignore_ascii_case("ErrorLogs")) {
                        let logs: Vec<Value> = svc
                            .error_logs
                            .all()
                            .iter()
                            .filter(|f| f.process.eq_ignore_ascii_case(&p.name))
                            .skip(e.options.skip.unwrap_or(0))
                            .take(e.options.top.unwrap_or(usize::MAX))
                            .map(|f| json!({ "Timestamp": f.timestamp }))
                            .collect();
                        out.insert("ErrorLogs".into(), Value::Array(logs));
                        let nested = match select_context(&e.options) {
                            sel if shown.is_empty() => format!("(ErrorLogs{sel})"),
                            sel => format!("{},ErrorLogs{sel})", &shown[..shown.len() - 1]),
                        };
                        shown = nested;
                    }
                    prepend_context_map(&mut out, format!("{prefix}$metadata#Processes{shown}/$entity"));
                    Ok(Reply::json(200, Value::Object(out)))
                }
                ("PATCH", 1) => {
                    let v = parse_body(body)?;
                    let updated = parse(&v, Some(&p))?;
                    if !updated.name.eq_ignore_ascii_case(&p.name) {
                        return Err(bad_request("A process cannot be renamed."));
                    }
                    db.execute(vec![Op::PatchProcess { name: p.name.clone(), patch: patch_of(&v, &updated) }])?;
                    let mut out = render(&updated);
                    prepend_context_map(&mut out, format!("{prefix}$metadata#Processes/$entity"));
                    Ok(Reply::json(200, Value::Object(out)))
                }
                ("DELETE", 1) => {
                    if model.chores().any(|c| c.tasks.iter().any(|t| t.process.eq_ignore_ascii_case(&p.name))) {
                        return Err(Reply::error(400, "70", "ProcessIsBeingUsedByChore"));
                    }
                    db.execute(vec![Op::DeleteProcess { name: p.name.clone() }])?;
                    Ok(Reply::no_content())
                }
                ("GET", 2) if segs[1].name.eq_ignore_ascii_case("ErrorLogs") => {
                    let value: Vec<Value> = svc
                        .error_logs
                        .all()
                        .iter()
                        .filter(|f| f.process.eq_ignore_ascii_case(&p.name))
                        .map(|f| json!({ "Timestamp": f.timestamp }))
                        .collect();
                    let ctx = format!("{prefix}$metadata#{}/ErrorLogs", crate::rest::entity("Processes", &p.name));
                    Ok(Reply::json(200, json!({ "@odata.context": ctx, "value": value })))
                }
                ("POST", 2) => {
                    let action = crate::compat::unqualify(&segs[1].name).unwrap_or_default();
                    let v = parse_body(body)?;
                    match action.as_str() {
                        "execute" => {
                            let outcome = run(db, svc, &p, &v)?;
                            if let Some(log) = &outcome.log {
                                svc.error_logs.add(log);
                            }
                            execute_reply(&outcome)
                        }
                        "executewithreturn" => {
                            let outcome = run(db, svc, &p, &v)?;
                            Ok(result_reply(prefix, svc, &outcome, opts))
                        }
                        "compile" => Ok(compile_reply(prefix, &p)),
                        _ => Err(Reply::error(
                            404,
                            "278",
                            format!("'{}' is not a property or action of Process.", segs[1].name),
                        )),
                    }
                }
                _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
            }
        }
        ("executeprocesswithreturn", "POST", None, 1) => {
            require_admin()?;
            let v = parse_body(body)?;
            let def = v.get("Process").ok_or_else(|| bad_request("'Process' is required"))?;
            let p = parse_unbound(def)?;
            let outcome = run(db, svc, &p, &v)?;
            Ok(result_reply(prefix, svc, &outcome, opts))
        }
        ("compileprocess", "POST", None, 1) => {
            require_admin()?;
            let v = parse_body(body)?;
            let def = v.get("Process").ok_or_else(|| bad_request("'Process' is required"))?;
            Ok(compile_reply(prefix, &parse_unbound(def)?))
        }
        ("errorlogfiles", "GET", None, 1) => {
            require_admin()?;
            let mut items: Vec<Map<String, Value>> = svc
                .error_logs
                .all()
                .iter()
                .map(|f| {
                    let mut m = Map::new();
                    m.insert("Filename".into(), f.filename.clone().into());
                    m
                })
                .collect();
            items = query(items, opts)?;
            Ok(Reply::json(
                200,
                json!({ "@odata.context": format!("{prefix}$metadata#ErrorLogFiles"), "value": items }),
            ))
        }
        ("errorlogfiles", "GET", Some(Key::Single(name)), n) => {
            require_admin()?;
            let f =
                svc.error_logs.get(name).ok_or_else(|| Reply::from(Error::not_found("ErrorLogFile", name.clone())))?;
            match n {
                1 => Ok(Reply::json(
                    200,
                    json!({ "@odata.context": format!("{prefix}$metadata#ErrorLogFiles/$entity"), "Filename": f.filename }),
                )),
                2 if segs[1].name.eq_ignore_ascii_case("Content") => Ok(Reply::new(200, Body::Text(f.content.clone()))),
                _ => Err(Reply::error(404, "278", "No such resource.")),
            }
        }
        _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
    }
}

/// Administrator rights, with the reference server's error code.
fn require_admin_code(code: &'static str) -> R<()> {
    if principal().admin {
        Ok(())
    } else {
        Err(Reply::error(400, code, "Processes can only be changed by administrators."))
    }
}

fn require_admin() -> R<()> {
    if principal().admin {
        Ok(())
    } else {
        Err(Reply::from(Error::AccessDenied { code: "278", message: "Processes require administrator rights.".into() }))
    }
}

/// Processes by name (case-insensitive), as listed.
fn sorted(model: &saltydb_core::Model) -> Vec<Arc<Process>> {
    let mut v: Vec<Arc<Process>> = model.processes().cloned().collect();
    v.sort_by_key(|p| p.name.to_lowercase());
    v
}

/// Runs a process for a request: parameters from `Parameters` (name/value
/// pairs), error logs stored.
pub(crate) fn run(db: &mut dyn Backend, svc: &Services, p: &Process, body: &Value) -> R<ti::Outcome> {
    let database = db.database().cloned().ok_or_else(|| bad_request("Processes cannot run inside a change set."))?;
    let mut args = Vec::new();
    for pair in body.get("Parameters").and_then(Value::as_array).into_iter().flatten() {
        let name =
            pair.get("Name").and_then(Value::as_str).ok_or_else(|| bad_request("parameter 'Name' is required"))?;
        let value = match pair.get("Value") {
            Some(Value::Number(n)) => ParamValue::Number(n.as_f64().unwrap_or(0.0)),
            Some(Value::String(s)) => ParamValue::Text(s.clone()),
            Some(Value::Bool(b)) => ParamValue::Number(f64::from(u8::from(*b))),
            _ => continue,
        };
        // (One the process does not have is passed over, as on the reference server.)
        if !p.parameters.iter().any(|x| x.name.eq_ignore_ascii_case(name)) {
            continue;
        }
        args.push((name.to_string(), value));
    }
    let mut env = environment(&database, svc);
    env.security_access = principal().admin || p.has_security_access;
    env.refuse = refused_lately(&database, svc);
    // Run inside a sandbox (`!sandbox=`): its cell functions work there.
    env.sandbox = db.sandbox();
    let outcome = ti::execute_definition(&database, p, &args, &env).map_err(ran)?;
    for log in &outcome.child_logs {
        svc.error_logs.add(log);
    }
    Ok(outcome)
}

/// The answer to a run (of a process or a chore) that failed: never answered
/// again where the node's catalog was behind, though it may name what was not
/// found or was taken, since the run may have committed, written files or run
/// commands before it failed.
pub(crate) fn ran(e: Error) -> Reply {
    Reply::from(e).never_retried()
}

/// What a run for the request may not change: users, groups and rights,
/// when its session's user gave their credentials longer ago than
/// `Security.ReauthMinutes` (as the request itself may not).
pub(crate) fn refused_lately(db: &Database, svc: &Services) -> Option<fn(&Op) -> bool> {
    (!crate::rest::signed_in_lately_to(db, svc)).then_some(crate::rest::needs_fresh_sign_in as fn(&Op) -> bool)
}

fn environment(db: &Arc<Database>, svc: &Services) -> ti::Env {
    run_env(db, &svc.error_logs, &principal().user, principal().admin)
}

/// `Execute` answers nothing but whether the run ended as a run does: one
/// that was aborted (a process that does not compile too) or rolled back
/// is an error, with the lines of its log, as on the reference server. (It
/// was a success whatever came of it.)
fn execute_reply(outcome: &ti::Outcome) -> R<Reply> {
    let message = match outcome.status {
        ti::Status::Aborted => "ProcessAborted",
        ti::Status::RollbackCalled => "ProcessRollbackCalled",
        _ => return Ok(Reply::no_content()),
    };
    let lines: String = outcome.log.iter().flat_map(|l| &l.lines).flat_map(|l| [l.as_str(), "\r\n"]).collect();
    Err(Reply::json(
        400,
        json!({ "error": { "code": "278", "message": message, "details": { "ProcessError": lines } } }),
    ))
}

fn result_reply(prefix: &str, svc: &Services, outcome: &ti::Outcome, opts: &QueryOptions) -> Reply {
    let mut out = Map::new();
    out.insert(
        "@odata.context".into(),
        format!("{prefix}$metadata#{}", crate::compat::type_name("ProcessExecuteResult")).into(),
    );
    out.insert("ProcessExecuteStatusCode".into(), outcome.status.as_str().into());
    let expanded = opts.expand.iter().any(|e| e.property.eq_ignore_ascii_case("ErrorLogFile"));
    match &outcome.log {
        Some(log) => {
            let name = svc.error_logs.add(log);
            if expanded {
                out.insert("ErrorLogFile".into(), json!({ "Filename": name }));
            }
        }
        // Expanded without a log: null, as the reference server answers.
        None if expanded => {
            out.insert("ErrorLogFile".into(), Value::Null);
        }
        None => {}
    }
    Reply::new(201, Body::Json(Value::Object(out)))
}

fn compile_reply(prefix: &str, p: &Process) -> Reply {
    let value: Vec<Value> = match ti::check(p) {
        Some(e) => vec![json!({ "Procedure": e.procedure.as_str(), "LineNumber": e.line, "Message": e.message })],
        None => Vec::new(),
    };
    Reply::new(
        201,
        Body::Json(json!({
            "@odata.context": format!("{prefix}$metadata#Collection({})", crate::compat::type_name("ProcessSyntaxError")),
            "value": value,
        })),
    )
}

fn select_context(opts: &QueryOptions) -> String {
    // (In the order of the process's properties, as the reference server lists them.)
    const ORDER: &[&str] = &[
        "Name",
        "HasSecurityAccess",
        "PrologProcedure",
        "MetadataProcedure",
        "DataProcedure",
        "EpilogProcedure",
        "DataSource",
        "Parameters",
        "Variables",
        "UIData",
        "VariablesUIData",
        "Attributes",
    ];
    match &opts.select {
        Some(sel) if !sel.is_empty() && !sel.iter().any(|s| s == "*") => {
            let mut sel = sel.clone();
            sel.sort_by_key(|s| ORDER.iter().position(|o| o.eq_ignore_ascii_case(s)).unwrap_or(usize::MAX));
            format!("({})", sel.join(","))
        }
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// JSON <-> definitions
// ---------------------------------------------------------------------------

/// A process as `@odata.id` names it.
fn process_id(p: &Process) -> String {
    crate::rest::entity("Processes", &p.name)
}

/// The properties of a process, as rendered.
/// Whether the caller sees what a process does: its code and its data
/// source (names of files and servers, a user). Whoever may only run it
/// sees its name and parameters (security L10).
fn shows_code() -> bool {
    let who = principal();
    who.admin || who.can_change_model()
}

fn render(p: &Process) -> Map<String, Value> {
    let code = shows_code();
    let shown = |t: &String| Value::String(if code { t.clone() } else { String::new() });
    let mut m = Map::new();
    m.insert("Name".into(), p.name.clone().into());
    m.insert("HasSecurityAccess".into(), p.has_security_access.into());
    m.insert("PrologProcedure".into(), shown(&p.prolog));
    m.insert("MetadataProcedure".into(), shown(&p.metadata));
    m.insert("DataProcedure".into(), shown(&p.data));
    m.insert("EpilogProcedure".into(), shown(&p.epilog));
    m.insert(
        "DataSource".into(),
        if code || p.data_source.is_none() {
            render_source(&p.data_source)
        } else {
            json!({ "Type": p.data_source.kind.as_str() })
        },
    );
    m.insert(
        "Parameters".into(),
        Value::Array(
            p.parameters
                .iter()
                .map(|x| {
                    let value = match &x.value {
                        ParamValue::Number(n) => crate::rest::num(*n),
                        ParamValue::Text(t) => Value::String(t.clone()),
                    };
                    json!({ "Name": x.name, "Prompt": x.prompt, "Value": value, "Type": x.kind.as_str() })
                })
                .collect(),
        ),
    );
    m.insert(
        "Variables".into(),
        Value::Array(
            p.variables
                .iter()
                .map(|v| {
                    json!({ "Name": v.name, "Type": v.kind.as_str(), "Position": v.position, "StartByte": v.start_byte, "EndByte": v.end_byte })
                })
                .collect(),
        ),
    );
    m.insert("Attributes".into(), json!({ "Caption": p.name }));
    let tag = crate::rest::entity_tag("Processes", &m);
    let mut out = Map::new();
    out.insert("@odata.etag".into(), tag.into());
    out.extend(m);
    out
}

/// Data source properties: the type, then the others by name (file data
/// sources with their defaults).
/// What a data source password reads as (it is never shown); writing it back
/// keeps the stored password.
const PASSWORD_MASK: &str = "********";

/// Data-source passwords stored in clear (before the server had a secret
/// key, or by a client that wrote the model otherwise): sealed at start
/// where it has one, once, so that the next checkpoint holds none; pointed
/// out where it has none (security audit R4). On a cluster they are
/// sealed as each process is saved again.
pub fn seal_stored_passwords(registry: &crate::Registry, clustered: bool) {
    use saltydb_core::secrets;
    for db in registry.databases() {
        let model = db.model();
        let clear: Vec<Process> = model
            .processes()
            .filter(|p| p.data_source.text("password").is_some_and(|pw| !pw.is_empty() && !secrets::is_sealed(&pw)))
            .map(|p| (**p).clone())
            .collect();
        drop(model);
        if clear.is_empty() {
            continue;
        }
        let names: Vec<String> = clear.iter().map(|p| p.name.clone()).collect();
        if !secrets::installed() {
            tracing::warn!(database = db.name(), processes = ?names, "data-source passwords are stored in clear in the model, its log, checkpoints and backups: give the server a secret key (Server.SecretKeyFile) to have them sealed");
            continue;
        }
        if clustered {
            tracing::warn!(database = db.name(), processes = ?names, "data-source passwords are stored in clear: save these processes again to have them sealed");
            continue;
        }
        let ops: Vec<saltydb_core::Op> = clear
            .into_iter()
            .map(|mut p| {
                for (k, v) in p.data_source.properties.iter_mut() {
                    if let SourceValue::Text(pw) = v {
                        if k.eq_ignore_ascii_case("password") {
                            *pw = secrets::seal_if_possible(pw);
                        }
                    }
                }
                saltydb_core::Op::SetProcess { process: p }
            })
            .collect();
        match saltydb_core::Database::execute(db, ops) {
            Ok(_) => {
                tracing::info!(database = db.name(), processes = ?names, "data-source passwords stored in clear are sealed")
            }
            Err(e) => {
                tracing::warn!(database = db.name(), error = %e, "data-source passwords stored in clear could not be sealed")
            }
        }
    }
}

fn render_source(ds: &DataSource) -> Value {
    let mut m = Map::new();
    m.insert("Type".into(), (if ds.kind.is_empty() { "None" } else { ds.kind.as_str() }).into());
    if ds.is_none() {
        return Value::Object(m);
    }
    let mut props: Vec<(String, Value)> = ds
        .properties
        .iter()
        .map(|(k, v)| {
            let v = match v {
                SourceValue::Text(t) if k.eq_ignore_ascii_case("password") => {
                    Value::String(if t.is_empty() { String::new() } else { PASSWORD_MASK.into() })
                }
                SourceValue::Text(t) => Value::String(t.clone()),
                SourceValue::Number(n) => crate::rest::num(*n),
                SourceValue::Bool(b) => Value::Bool(*b),
            };
            (k.clone(), v)
        })
        .collect();
    props.sort_by(|a, b| a.0.cmp(&b.0));
    for (k, v) in props {
        m.insert(k, v);
    }
    Value::Object(m)
}

/// A definition from a request body; `base` is the process being patched.
fn parse(v: &Value, base: Option<&Process>) -> R<Process> {
    let name = match (v.get("Name").and_then(Value::as_str), base) {
        (Some(n), _) => n.to_string(),
        (None, Some(b)) => b.name.clone(),
        (None, None) => return Err(bad_request("'Name' is required")),
    };
    let mut p = base.cloned().unwrap_or_else(|| Process::new(&name));
    p.name = name;
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    if let Some(t) = text("PrologProcedure") {
        p.prolog = t;
    }
    if let Some(t) = text("MetadataProcedure") {
        p.metadata = t;
    }
    if let Some(t) = text("DataProcedure") {
        p.data = t;
    }
    if let Some(t) = text("EpilogProcedure") {
        p.epilog = t;
    }
    if let Some(b) = v.get("HasSecurityAccess").and_then(Value::as_bool) {
        p.has_security_access = b;
    }
    if let Some(ds) = v.get("DataSource") {
        let old_password = p.data_source.text("password");
        p.data_source = parse_source(ds)?;
        if let Some((_, SourceValue::Text(pw))) =
            p.data_source.properties.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case("password"))
        {
            if pw == PASSWORD_MASK {
                *pw = old_password.unwrap_or_default();
            }
            // Sealed as it is stored, where the server has a secret key: the
            // model, its log, checkpoints and backups then hold no password
            // (security audit R4).
            *pw = saltydb_core::secrets::seal_if_possible(pw);
        }
        // Like the reference server, an ODBC data source shows these properties.
        if p.data_source.kind.eq_ignore_ascii_case("ODBC") {
            for (k, d) in [
                ("dataSourceNameForClient", SourceValue::Text(String::new())),
                ("password", SourceValue::Text(String::new())),
                ("usesUnicode", SourceValue::Bool(true)),
            ] {
                if p.data_source.get(k).is_none() {
                    p.data_source.properties.push((k.to_string(), d));
                }
            }
        }
        // Like the reference server, a file data source given at creation
        // gets its default separators.
        if base.is_none() && p.data_source.kind.eq_ignore_ascii_case("ASCII") {
            for (k, d) in [
                ("asciiDecimalSeparator", "."),
                ("asciiQuoteCharacter", "\""),
                ("asciiThousandSeparator", ","),
                ("dataSourceNameForClient", ""),
            ] {
                if p.data_source.get(k).is_none() {
                    p.data_source.properties.push((k.to_string(), SourceValue::Text(d.to_string())));
                }
            }
        }
    }
    if let Some(list) = v.get("Parameters").and_then(Value::as_array) {
        p.parameters = list.iter().map(parse_parameter).collect::<R<_>>()?;
    }
    if let Some(list) = v.get("Variables").and_then(Value::as_array) {
        p.variables = list.iter().map(parse_variable).collect::<R<_>>()?;
    }
    Ok(p)
}

/// The parts of `updated` (`parse` of `v` over the process patched) that
/// `v` gives: the change sent, applied to the process as the catalog holds
/// it when it lands. (The whole process as this node had it put back parts
/// changed meanwhile through other nodes.)
fn patch_of(v: &Value, updated: &Process) -> ti::ProcessPatch {
    let text = |k: &str, t: &String| v.get(k).and_then(Value::as_str).map(|_| t.clone());
    ti::ProcessPatch {
        has_security_access: v.get("HasSecurityAccess").and_then(Value::as_bool).map(|_| updated.has_security_access),
        prolog: text("PrologProcedure", &updated.prolog),
        metadata: text("MetadataProcedure", &updated.metadata),
        data: text("DataProcedure", &updated.data),
        epilog: text("EpilogProcedure", &updated.epilog),
        data_source: v.get("DataSource").map(|_| updated.data_source.clone()),
        parameters: v.get("Parameters").and_then(Value::as_array).map(|_| updated.parameters.clone()),
        variables: v.get("Variables").and_then(Value::as_array).map(|_| updated.variables.clone()),
    }
}

/// An unbound process definition (`ExecuteProcessWithReturn`); its name may
/// be empty.
fn parse_unbound(v: &Value) -> R<Process> {
    let mut with_name = v.clone();
    if let Some(m) = with_name.as_object_mut() {
        if m.get("Name").and_then(Value::as_str).is_none_or(str::is_empty) {
            m.insert("Name".into(), "}UnboundProcess".into());
        }
    }
    parse(&with_name, None)
}

fn parse_source(v: &Value) -> R<DataSource> {
    let obj = v.as_object().ok_or_else(|| bad_request("'DataSource' must be an object"))?;
    let kind = obj.get("Type").and_then(Value::as_str).unwrap_or("None").to_string();
    let mut properties = Vec::new();
    for (k, v) in obj {
        if k == "Type" || k.starts_with('@') {
            continue;
        }
        let v = match v {
            Value::String(s) => SourceValue::Text(s.clone()),
            Value::Number(n) => SourceValue::Number(n.as_f64().unwrap_or(0.0)),
            Value::Bool(b) => SourceValue::Bool(*b),
            _ => continue,
        };
        properties.push((k.clone(), v));
    }
    let ds = DataSource { kind, properties };
    if ds.kind.eq_ignore_ascii_case("ASCII") && ds.get("asciiDelimiterType").is_none() {
        return Err(Reply::error(
            400,
            "248",
            "Delimiter type must be specified when changing the data source type to ASCII.",
        ));
    }
    Ok(if ds.is_none() { DataSource::none() } else { ds })
}

fn parse_parameter(v: &Value) -> R<Parameter> {
    let name = v.get("Name").and_then(Value::as_str).ok_or_else(|| bad_request("parameter 'Name' is required"))?;
    let value = match v.get("Value") {
        Some(Value::Number(n)) => ParamValue::Number(n.as_f64().unwrap_or(0.0)),
        Some(Value::String(s)) => ParamValue::Text(s.clone()),
        _ => ParamValue::Text(String::new()),
    };
    let kind = match v.get("Type").and_then(Value::as_str).and_then(VarKind::parse) {
        Some(k) => k,
        None => match value {
            ParamValue::Number(_) => VarKind::Numeric,
            ParamValue::Text(_) => VarKind::String,
        },
    };
    let value = match (kind, value) {
        (VarKind::Numeric, ParamValue::Text(t)) => ParamValue::Number(t.trim().parse().unwrap_or(0.0)),
        (VarKind::String, ParamValue::Number(n)) => ParamValue::Text(crate::rest::num(n).to_string()),
        (_, v) => v,
    };
    let prompt = v.get("Prompt").and_then(Value::as_str).unwrap_or("").to_string();
    Ok(Parameter { name: name.to_string(), prompt, value, kind })
}

fn parse_variable(v: &Value) -> R<Variable> {
    let name = v.get("Name").and_then(Value::as_str).ok_or_else(|| bad_request("variable 'Name' is required"))?;
    let kind = v.get("Type").and_then(Value::as_str).and_then(VarKind::parse).unwrap_or(VarKind::String);
    let int = |k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0) as i32;
    Ok(Variable {
        name: name.to_string(),
        kind,
        position: int("Position"),
        start_byte: int("StartByte"),
        end_byte: int("EndByte"),
    })
}

/// A process rendered with `$select` applied (for expansions).
pub(crate) fn render_selected(p: &Process, opts: &QueryOptions) -> Map<String, Value> {
    select_props(render(p), opts.select.as_deref(), opts.select.as_ref().map(|_| process_id(p)))
}

pub(crate) struct JsonTarget<'a>(pub(crate) &'a Map<String, Value>);

impl Target for JsonTarget<'_> {
    fn property(&self, path: &[String]) -> Option<Value> {
        let first = path.first()?;
        let mut cur = self.0.iter().find(|(k, _)| k.eq_ignore_ascii_case(first)).map(|(_, v)| v)?;
        for seg in &path[1..] {
            cur = cur.as_object()?.iter().find(|(k, _)| k.eq_ignore_ascii_case(seg)).map(|(_, v)| v)?;
        }
        Some(cur.clone())
    }

    fn navigate(&self, _name: &str) -> Option<Vec<Self>> {
        None
    }
}

/// `$filter`, `$orderby`, `$skip`, `$top` and `$select` over rendered
/// entities.
pub(crate) fn query_json(items: Vec<Map<String, Value>>, opts: &QueryOptions) -> R<Vec<Map<String, Value>>> {
    query(items, opts)
}

/// `$filter`, `$orderby`, `$skip`, `$top` and `$select` over rendered entities.
fn query(items: Vec<Map<String, Value>>, opts: &QueryOptions) -> R<Vec<Map<String, Value>>> {
    let mut out = Vec::new();
    for m in items {
        if let Some(f) = &opts.filter {
            if !filter::evaluate(f, &JsonTarget(&m)).map_err(|_| bad_request("The request is not valid."))? {
                continue;
            }
        }
        out.push(m);
    }
    if !opts.orderby.is_empty() {
        let invalid = |_| bad_request("The request is not valid.");
        let mut keyed = Vec::with_capacity(out.len());
        for m in out {
            let keys = opts
                .orderby
                .iter()
                .map(|(e, _)| filter::evaluate_value(e, &JsonTarget(&m)))
                .collect::<Result<Vec<_>, _>>()
                .map_err(invalid)?;
            keyed.push((keys, m));
        }
        keyed.sort_by(|(a, _), (b, _)| {
            for ((x, y), (_, desc)) in a.iter().zip(b).zip(&opts.orderby) {
                let o = filter::order(x, y);
                if o != std::cmp::Ordering::Equal {
                    return if *desc { o.reverse() } else { o };
                }
            }
            std::cmp::Ordering::Equal
        });
        out = keyed.into_iter().map(|(_, m)| m).collect();
    }
    let skip = opts.skip.unwrap_or(0);
    let top = opts.top.unwrap_or(usize::MAX);
    Ok(out
        .into_iter()
        .skip(skip)
        .take(top)
        .map(|m| match &opts.select {
            Some(sel) if !sel.iter().any(|s| s == "*") => m
                .into_iter()
                .filter(|(k, _)| k.starts_with('@') || sel.iter().any(|s| s.eq_ignore_ascii_case(k)))
                .collect(),
            _ => m,
        })
        .collect())
}

mod time {
    pub struct Now {
        /// `yyyymmddHHMMSS`
        pub compact: String,
        /// ISO 8601 UTC.
        pub iso: String,
    }

    pub fn now() -> Now {
        let now = saltydb_core::time::utc(saltydb_core::time::now_secs() as i64);
        Now { compact: now.compact(), iso: now.iso() }
    }
}
