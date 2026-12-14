//! `Sessions` and `ActiveSession`: the database's sessions with their users
//! and running threads. Sessions are identified by a public number; the
//! session cookie itself is never shown.

use serde_json::{json, Map, Value};

use saltydb_core::Error;

use crate::auth::SessionInfo;
use crate::odata::{Key, QueryOptions, Segment};
use crate::rest::{bad_request, prepend_context_map, principal, select_props, Call, Reply, Services, R};

pub fn handles(segs: &[Segment], method: &str) -> bool {
    match segs.first() {
        Some(s) if s.name.eq_ignore_ascii_case("Sessions") => true,
        // The close action on `ActiveSession` stays with the generic resources.
        Some(s) if s.name.eq_ignore_ascii_case("ActiveSession") => segs.len() == 1 && method == "GET",
        _ => false,
    }
}

pub fn dispatch(call: &Call<'_>) -> R<Reply> {
    let Call { svc, method, segs, opts, prefix, .. } = *call;
    let Some(sessions) = &svc.sessions else {
        return Err(bad_request("sessions are not available"));
    };
    let p = principal();
    if segs[0].name.eq_ignore_ascii_case("ActiveSession") {
        let number = svc.session.as_deref().and_then(|s| sessions.number(s)).unwrap_or(0);
        let info = SessionInfo { number, user: p.user.clone() };
        let mut m = render(svc, &info, opts)?;
        prepend_context_map(&mut m, format!("{prefix}$metadata#Sessions{}/$entity", context(opts)));
        return Ok(Reply::json(200, Value::Object(m)));
    }
    let visible = |s: &SessionInfo| p.can_operate() || s.user.eq_ignore_ascii_case(&p.user);
    match (method, &segs[0].key, segs.len()) {
        ("GET", None, 1) => {
            let items: Vec<Value> = sessions
                .list()
                .iter()
                .filter(|s| visible(s))
                .map(|s| render(svc, s, opts).map(Value::Object))
                .collect::<R<_>>()?;
            Ok(Reply::json(
                200,
                json!({ "@odata.context": format!("{prefix}$metadata#Sessions{}", context(opts)), "value": items }),
            ))
        }
        (_, Some(Key::Single(id)), n) => {
            let s = id
                .trim()
                .parse::<u64>()
                .ok()
                .and_then(|n| sessions.list().into_iter().find(|s| s.number == n))
                .filter(|s| visible(s))
                .ok_or_else(|| Reply::from(Error::not_found("Session", id.clone())))?;
            match (method, n) {
                ("GET", 1) => {
                    let mut m = render(svc, &s, opts)?;
                    prepend_context_map(&mut m, format!("{prefix}$metadata#Sessions{}/$entity", context(opts)));
                    Ok(Reply::json(200, Value::Object(m)))
                }
                ("POST", 2) if crate::compat::unqualify(&segs[1].name).as_deref() == Some("close") => {
                    sessions.close_number(s.number);
                    if let Some(db) = (svc.resolve)(&svc.database) {
                        db.audit_event(&svc.identity.user, "User", &s.user, format!("Session {} closed", s.number));
                    }
                    Ok(Reply::no_content())
                }
                _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
            }
        }
        _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
    }
}

/// `(User(Name),Threads)`-style context of the expansions.
fn context(opts: &QueryOptions) -> String {
    let mut items: Vec<String> = opts.select.iter().flatten().filter(|s| *s != "*").cloned().collect();
    items.extend(["User", "Threads"].iter().filter_map(|nav| {
        let e = opts.expand.iter().find(|e| e.property.eq_ignore_ascii_case(nav))?;
        Some(match e.options.select.as_ref().filter(|s| !s.is_empty()) {
            Some(sel) => format!("{nav}({})", sel.join(",")),
            None => nav.to_string(),
        })
    }));
    if items.is_empty() {
        String::new()
    } else {
        format!("({})", items.join(","))
    }
}

fn render(svc: &Services, s: &SessionInfo, opts: &QueryOptions) -> R<Map<String, Value>> {
    let mut m = Map::new();
    m.insert("ID".into(), s.number.into());
    m.insert("Context".into(), "".into());
    m.insert("Active".into(), true.into());
    let mut m = select_props(m, opts.select.as_deref(), None);
    for e in &opts.expand {
        if e.property.eq_ignore_ascii_case("User") {
            m.insert(
                "User".into(),
                Value::Object(select_props(
                    json!({ "Name": s.user }).as_object().cloned().unwrap_or_default(),
                    e.options.select.as_deref(),
                    None,
                )),
            );
        } else if e.property.eq_ignore_ascii_case("Threads") {
            let threads: Vec<Value> = svc
                .threads
                .list()
                .iter()
                .filter(|t| {
                    t.session == Some(s.number) && s.number != 0 && t.database.eq_ignore_ascii_case(&svc.database)
                })
                .map(|t| Value::Object(select_props(crate::threads::render(t), e.options.select.as_deref(), None)))
                .collect();
            m.insert("Threads".into(), Value::Array(threads));
        } else {
            return Err(bad_request(format!("'{}' is not a navigation property of type 'Session'", e.property)));
        }
    }
    Ok(m)
}
