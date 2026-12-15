//! The server's description of itself and of its configuration.
//!
//! - `Configuration` and `Server`: which server this is and how it is
//!   reached: its name, version, port, whether it speaks TLS, how users sign
//!   in. Anyone signed in reads them (clients show which server they talk to).
//! - `StaticConfiguration`: the configuration file as the server read it at
//!   start, shaped as the file is (`docs/configuration.md`): `Server`,
//!   `Logging`, `Reporting`, `Cluster`, and this database's entry of
//!   `Databases` as `Database` (another database's settings are not shown
//!   here). Secrets are left out: a password, a cluster or client secret, a
//!   webhook's address and headers read `(set)` when they are set.
//! - `ActiveConfiguration`: the same, with the values in effect now. `PATCH`
//!   with the same shape changes the settings that can change while the
//!   server runs (`Server.BatchParallelReads`), until it stops; any other
//!   setting is named in the refusal, to be changed in the file.
//!
//! The two configuration resources are for operations administrators: they
//! show paths, addresses and limits.

use serde_json::{json, Map, Value};

use crate::config::SecurityMode;

use crate::odata::Segment;
use crate::rest::{bad_request, principal, Backend, Body, Call, Reply, Services, R};

const RESOURCES: [&str; 4] = ["Configuration", "Server", "ActiveConfiguration", "StaticConfiguration"];

/// What a set secret reads.
const SET: &str = "(set)";

pub fn handles(segs: &[Segment]) -> bool {
    segs.first().is_some_and(|s| s.key.is_none() && RESOURCES.iter().any(|r| r.eq_ignore_ascii_case(&s.name)))
}

fn security_mode(mode: SecurityMode) -> &'static str {
    match mode {
        SecurityMode::None => "None",
        SecurityMode::Basic => "Basic",
        SecurityMode::OAuth => "OAuth",
        SecurityMode::Mixed => "Mixed",
    }
}

/// Who the server is (`Configuration`, `Server`).
fn identity(db: &dyn Backend, svc: &Services) -> Value {
    let mode = db.database().map_or(SecurityMode::Basic, |d| crate::config::security(d).mode);
    json!({
        "ServerName": svc.database,
        "ProductVersion": env!("CARGO_PKG_VERSION"),
        "HTTPPortNumber": svc.http_port,
        "UsingSSL": svc.secure,
        "SecurityMode": security_mode(mode),
        "Clustered": svc.cluster.is_some(),
    })
}

/// The configuration as the file says it (`active`: with the values in
/// effect now), for this database, without its secrets.
fn configuration(db: &dyn Backend, svc: &Services, active: bool) -> R<Value> {
    if !principal().can_operate() {
        return Err(Reply::error(403, "278", "Only an operations administrator reads the server's configuration."));
    }
    let file = &svc.config;
    let mut server = serde_json::to_value(&file.server).unwrap_or(Value::Null);
    if active {
        server["BatchParallelReads"] = json!(svc.batch_readers.load(std::sync::atomic::Ordering::Relaxed));
    }
    let database = match db.database() {
        Some(d) => serde_json::to_value(crate::config::DatabaseConfig::of_engine(d.config())).unwrap_or(Value::Null),
        None => file
            .databases
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(&svc.database))
            .and_then(|d| serde_json::to_value(d).ok())
            .unwrap_or(Value::Null),
    };
    let mut v = json!({
        "Server": server,
        "Logging": serde_json::to_value(&file.logging).unwrap_or(Value::Null),
        "Reporting": serde_json::to_value(&file.reporting).unwrap_or(Value::Null),
        "Cluster": serde_json::to_value(&file.cluster).unwrap_or(Value::Null),
        "Database": database,
    });
    // A webhook's address and headers may carry its credentials.
    if let Some(hook) = v["Reporting"].get_mut("Webhook").and_then(Value::as_object_mut) {
        if hook.get("Url").and_then(Value::as_str).is_some_and(|u| !u.is_empty()) {
            hook.insert("Url".into(), SET.into());
        }
        if let Some(headers) = hook.get_mut("Headers").and_then(Value::as_object_mut) {
            headers.values_mut().for_each(|h| *h = SET.into());
        }
    }
    hide_secrets(&mut v);
    Ok(v)
}

/// Passwords, their hashes and secrets (by their names: `Password`, `AdminPassword`, `AdminPasswordHash`,
/// `Secret`, `ClientSecret`, ...) that are set read `(set)`.
fn hide_secrets(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, v) in m.iter_mut() {
                let lower = k.to_ascii_lowercase();
                if (lower.ends_with("password") || lower.ends_with("secret") || lower.ends_with("passwordhash"))
                    && v.as_str().is_some_and(|s| !s.is_empty())
                {
                    *v = SET.into();
                } else {
                    hide_secrets(v);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(hide_secrets),
        _ => {}
    }
}

/// `PATCH ActiveConfiguration`: `{"Server": {"BatchParallelReads": n}}`.
/// Every other setting is changed in the configuration file.
fn change(db: &dyn Backend, svc: &Services, body: &[u8]) -> R<()> {
    if !principal().can_operate() {
        return Err(Reply::error(403, "278", "Only an operations administrator changes the server's configuration."));
    }
    if !crate::rest::signed_in_lately(db, svc) {
        return Err(crate::rest::sign_in_again("A change to the configuration").into());
    }
    let v: Value = serde_json::from_slice(body).map_err(|e| bad_request(format!("Invalid JSON: {e}")))?;
    let Some(top) = v.as_object() else { return Err(bad_request("the configuration is a JSON object")) };
    let in_file = |path: &str| {
        bad_request(format!("'{path}' cannot be changed while the server runs: change it in the configuration file"))
    };
    let mut readers = None;
    for (section, settings) in top {
        let Some(settings) = settings.as_object().filter(|_| section == "Server") else {
            return Err(in_file(section));
        };
        for (k, v) in settings {
            match (k.as_str(), v.as_u64()) {
                ("BatchParallelReads", Some(n)) if (1..=crate::batch::MAX_READERS as u64).contains(&n) => {
                    readers = Some(n as usize)
                }
                ("BatchParallelReads", _) => {
                    return Err(bad_request(format!(
                        "Server.BatchParallelReads is a number from 1 (one request after another) to {}",
                        crate::batch::MAX_READERS
                    )))
                }
                _ => return Err(in_file(&format!("Server.{k}"))),
            }
        }
    }
    if let Some(n) = readers {
        let before = svc.batch_readers.swap(n, std::sync::atomic::Ordering::Relaxed);
        // (In the audit log, as changes of the model are: regulatory R15.)
        if let Some(d) = db.database() {
            d.audit_event(
                &svc.identity.user,
                "Configuration",
                "Server.BatchParallelReads",
                format!("Changed from {before} to {n}"),
            );
        }
        tracing::info!(threads = n, user = %svc.identity.user, "batch reads: number of threads changed");
    }
    Ok(())
}

/// The value at a path below a resource (`Server/BatchParallelReads`),
/// names compared without case.
fn at<'v>(mut v: &'v Value, path: &[Segment]) -> Option<(String, &'v Value)> {
    let mut name = String::new();
    for s in path {
        let (k, next) = v.as_object()?.iter().find(|(k, _)| k.eq_ignore_ascii_case(&s.name))?;
        if !name.is_empty() {
            name.push('/');
        }
        name.push_str(k);
        v = next;
    }
    Some((name, v))
}

pub fn dispatch(db: &dyn Backend, call: &Call<'_>) -> R<Reply> {
    let Call { svc, method, segs, opts, body, prefix, .. } = *call;
    let resource = RESOURCES.iter().find(|r| r.eq_ignore_ascii_case(&segs[0].name)).copied().unwrap_or("Configuration");
    if method == "PATCH" && resource == "ActiveConfiguration" && segs.len() == 1 {
        change(db, svc, body)?;
    } else if method != "GET" {
        return Err(Reply::error(
            405,
            "278",
            format!("This resource does not take {method} requests: the server is configured through its configuration file."),
        ));
    }
    let all = match resource {
        "Configuration" | "Server" => identity(db, svc),
        "ActiveConfiguration" => configuration(db, svc, true)?,
        _ => configuration(db, svc, false)?,
    };
    // `.../$value`: a value's text.
    let (path, raw) = match segs.last() {
        Some(s) if segs.len() > 1 && s.name == "$value" => (&segs[1..segs.len() - 1], true),
        _ => (&segs[1..], false),
    };
    if path.is_empty() {
        if raw {
            return Err(bad_request("$value is the value of a property"));
        }
        let Value::Object(all) = all else { return Ok(Reply::json(200, all)) };
        let select = opts.select.as_ref().filter(|s| !s.iter().any(|x| x == "*"));
        let shown = match select {
            Some(sel) => {
                if let Some(bad) = sel.iter().find(|s| !all.keys().any(|k| k.eq_ignore_ascii_case(s))) {
                    return Err(bad_request(format!("\"{bad}\" is not a property of {resource}.")));
                }
                format!("({})", sel.join(","))
            }
            None => String::new(),
        };
        let mut out = Map::new();
        out.insert("@odata.context".into(), format!("{prefix}$metadata#{resource}{shown}").into());
        for (k, v) in all {
            if select.is_none_or(|sel| sel.iter().any(|s| s.eq_ignore_ascii_case(&k))) {
                out.insert(k, v);
            }
        }
        return Ok(Reply::json(200, Value::Object(out)));
    }
    let Some((name, value)) = at(&all, path) else {
        let asked: Vec<&str> = path.iter().map(|s| s.name.as_str()).collect();
        return Err(Reply::error(404, "278", format!("'{}' is not a setting of {resource}.", asked.join("/"))));
    };
    if raw {
        return Ok(Reply::new(
            200,
            Body::Text(match value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            }),
        ));
    }
    Ok(Reply::json(200, json!({ "@odata.context": format!("{prefix}$metadata#{resource}/{name}"), "value": value })))
}
