//! Security and cluster actions: application tokens, the access review, a
//! user forgotten, and the cluster's own actions.

use super::*;

/// A user's application tokens, without their secrets: the user's own, or
/// anyone's for security administrators.
pub(super) fn api_tokens(u: &saltydb_core::security::UserInfo, call: &Call<'_>) -> R<Reply> {
    let prefix = call.prefix;
    let p = principal();
    if !u.name.eq_ignore_ascii_case(&p.user) && !p.can_manage_security() {
        return Err(denied("63", "ObjectSecurityNoAdminRights").into());
    }
    let value: Vec<Value> = u.tokens.iter().map(|t| api_token_json(&u.name, t)).collect();
    Ok(Reply::json(
        200,
        json!({ "@odata.context": format!("{prefix}$metadata#Collection(saltydb.ApiToken)"), "value": value }),
    ))
}

/// A new application token for a user; its secret is shown this once.
pub(super) fn create_api_token(
    db: &mut dyn Backend,
    u: &saltydb_core::security::UserInfo,
    call: &Call<'_>,
) -> R<Reply> {
    let Call { prefix, body, .. } = *call;
    let body = parse_body(body)?;
    let token_name =
        body.get("Name").and_then(Value::as_str).ok_or_else(|| bad_request("'Name' is required"))?.trim().to_string();
    let days = match body.get("ExpiresInDays") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64().filter(|d| *d > 0.0).ok_or_else(|| bad_request("'ExpiresInDays' must be a positive number"))?,
        ),
    };
    let (secret, record) = crate::auth::new_api_token(&token_name, days);
    db.execute(vec![Op::CreateApiToken { user: u.name.clone(), token: record.clone() }])?;
    let mut v = api_token_json(&u.name, &record);
    v["Token"] = json!(secret);
    prepend_context(&mut v, format!("{prefix}$metadata#saltydb.ApiToken"));
    Ok(Reply::json(201, v))
}

/// A user's application token revoked.
pub(super) fn revoke_api_token(
    db: &mut dyn Backend,
    u: &saltydb_core::security::UserInfo,
    call: &Call<'_>,
) -> R<Reply> {
    let body = call.body;
    let body = parse_body(body)?;
    let id = body.get("ID").and_then(Value::as_str).ok_or_else(|| bad_request("'ID' is required"))?;
    db.execute(vec![Op::DeleteApiToken { user: u.name.clone(), id: id.to_string() }])?;
    Ok(Reply::no_content())
}

/// Who may do what, for a periodic review of access (regulatory R18):
/// every user with its groups and administrator roles and the rights they
/// give on each cube, dimension, process and chore (those without a right
/// are left out), and where rights are set finer than that (per element,
/// per cell). For administrators and security administrators.
pub(super) fn access_review(model: &Model) -> R<Reply> {
    use saltydb_core::security::{self, Level, Principal};
    let p = principal();
    if !(p.admin || p.can_manage_security()) {
        return Err(denied("63", "ObjectSecurityNoAdminRights").into());
    }
    let level = |l: Level| match l {
        Level::None => None,
        Level::Read => Some("READ"),
        Level::Write => Some("WRITE"),
        Level::Reserve => Some("RESERVE"),
        Level::Lock => Some("LOCK"),
        Level::Admin => Some("ADMIN"),
    };
    let rights = |names: Vec<&str>, of: &dyn Fn(&str) -> Level| -> Value {
        let held: Map<String, Value> =
            names.into_iter().filter_map(|n| level(of(n)).map(|l| (n.to_string(), l.into()))).collect();
        Value::Object(held)
    };
    let model_objects = |n: &&str| !n.starts_with('}');
    let users: Vec<Value> = model
        .users()
        .map(|u| {
            let who = Principal::for_user(model, &u.name).unwrap_or_else(|| Principal::new(u.name.clone(), Vec::new(), false));
            let roles: Vec<&str> =
                security::DEFAULT_GROUPS.iter().copied().filter(|g| who.groups.iter().any(|x| x.eq_ignore_ascii_case(g))).collect();
            json!({
                "Name": u.name,
                "Enabled": u.enabled,
                "Groups": who.groups,
                "Roles": roles,
                "ApplicationTokens": u.tokens.len(),
                "LastActive": iso_ms(u.last_active_ms),
                "PasswordSet": u.password_set_ms.map(iso_ms),
                "Cubes": rights(model.cubes().map(|c| c.name()).filter(model_objects).collect(), &|n| who.cube_level(model, n)),
                "Dimensions": rights(model.dimensions().map(|d| d.name()).filter(model_objects).collect(), &|n| who.dimension_level(model, n)),
                "Processes": rights(model.processes().map(|x| x.name.as_str()).collect(), &|n| who.process_level(model, n)),
                "Chores": rights(model.chores().map(|x| x.name.as_str()).collect(), &|n| who.chore_level(model, n)),
            })
        })
        .collect();
    let finer = |prefix: &str| -> Vec<String> {
        model.cubes().filter_map(|c| c.name().strip_prefix(prefix).map(str::to_string)).collect()
    };
    Ok(Reply::json(
        200,
        json!({
            "@odata.context": "$metadata#saltydb.AccessReview",
            "Users": users,
            "ElementSecurity": finer(security::ELEMENT_SECURITY_PREFIX),
            "CellSecurity": finer(security::CELL_SECURITY_PREFIX),
        }),
    ))
}

/// `saltydb.ForgetUser` (`{"Name": "..."}`): a deleted user's name replaced
/// by a stand-in made for the occasion (`erased-` and ten random hex
/// digits, kept nowhere with the name) in the audit log, whose chain is made
/// again, in the event log's files the server no longer writes to, and as
/// the author of annotations. The write-ahead log segments that still name
/// the user go with the next checkpoint (`saltydb.PurgeDeleted` takes one
/// at once).
pub(super) fn forget_user(db: &mut dyn Backend, svc: &Services, body: &Value) -> R<Reply> {
    use saltydb_core::NameKey;
    let name = body
        .get("Name")
        .and_then(Value::as_str)
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| bad_request("'Name' is required"))?;
    // (Each node keeps logs of its own.)
    if svc.cluster.is_some() {
        return Err(bad_request("not on a cluster: a name is forgotten on a single server"));
    }
    let database = db.database().ok_or_else(|| bad_request("not inside a transaction"))?.clone();
    if database.model().user(name).is_some() {
        return Err(bad_request(format!("'{name}' is a user: delete the user first")));
    }
    let stand_in = {
        use ring::rand::SecureRandom;
        let mut bytes = [0u8; 5];
        ring::rand::SystemRandom::new().fill(&mut bytes).map_err(|_| bad_request("no random numbers"))?;
        format!("erased-{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
    };
    let key = NameKey::new(name);
    let is = |n: &str| NameKey::new(n) == key;
    let mut annotations = 0;
    for a in database.model().annotations().iter() {
        if !(is(&a.creator) || a.updated_by.as_deref().is_some_and(is)) {
            continue;
        }
        let mut a = (**a).clone();
        if is(&a.creator) {
            a.creator.clone_from(&stand_in);
        }
        if a.updated_by.as_deref().is_some_and(is) {
            a.updated_by = Some(stand_in.clone());
        }
        // (One whose cell is gone stays as it is, and is not counted.)
        if Database::execute(&database, vec![Op::SetAnnotation { annotation: a }]).is_ok() {
            annotations += 1;
        }
    }
    let (entries, from) = database.rewrite_audit_log(|e| {
        let mut hit = false;
        if is(&e.user) {
            e.user.clone_from(&stand_in);
            hit = true;
        }
        // The object name only where it names a user (a user's entries, a
        // refused request's path): a cube, dimension or process of the same
        // name keeps its own.
        let names_user = matches!(e.object_type.as_str(), "User" | "Request");
        let texts = if names_user { vec![&mut e.object_name, &mut e.description] } else { vec![&mut e.description] };
        for text in texts {
            if let Some(new) = saltydb_core::audit::replace_name(text, name, &stand_in) {
                *text = new;
                hit = true;
            }
        }
        hit
    })?;
    let (lines, left) = crate::logs::forget_name(name, &stand_in)
        .map_err(|e| Reply::error(500, "500", format!("the event log: {e}")))?;
    let chain = from.map_or(String::new(), |id| format!(" (its chain made again from entry {id})"));
    database.audit_event(
        &principal().user,
        "User",
        &stand_in,
        format!(
            "A deleted user's name replaced by {stand_in}: {entries} audit log entries{chain}, {lines} event log lines, {annotations} annotations"
        ),
    );
    Ok(Reply::json(
        200,
        json!({
            "@odata.context": "$metadata#saltydb.ForgetUser",
            "StandIn": stand_in,
            "AuditLogEntries": entries,
            "ChainFrom": from,
            "EventLogLines": lines,
            "EventLogLeft": left.map(|p| p.display().to_string()),
            "Annotations": annotations,
        }),
    ))
}

/// The cluster: its status for operations administrators; its membership
/// and where cubes lie for full administrators only.
pub(super) fn cluster_action(db: &mut dyn Backend, name: &str, call: &Call<'_>) -> R<Reply> {
    let Call { svc, body, .. } = *call;
    if name == "saltydb.accessreview" {
        return access_review(&db.model());
    }
    // Membership and where cubes lie (`{"Id": "d", "Address":
    // "host:port"}` / `{"Id": "d"}`) for full administrators only.
    let p = principal();
    let allowed = if name == "saltydb.clusterstatus" { p.can_operate() } else { p.admin };
    if !allowed {
        return Err(denied("63", "ObjectSecurityNoAdminRights").into());
    }
    // (The cluster's status is read, not changed.)
    if name != "saltydb.clusterstatus" && !signed_in_lately(&*db, svc) {
        return Err(sign_in_again("This action").into());
    }
    let body = parse_body(body)?;
    if name == "saltydb.forgetuser" {
        return forget_user(db, svc, &body);
    }
    if name == "saltydb.backup" || name == "saltydb.purgedeleted" {
        // (A cluster node is brought back by joining again; its consensus
        // logs hold what a checkpoint here does not reach.)
        if svc.cluster.is_some() {
            return Err(bad_request("not on a cluster: a backup and a purge are taken on a single server"));
        }
        let database = db.database().ok_or_else(|| bad_request("not inside a transaction"))?.clone();
        if name == "saltydb.backup" {
            let r = database.backup()?;
            return Ok(Reply::json(
                200,
                json!({
                    "@odata.context": "$metadata#saltydb.Backup",
                    "Path": r.path.display().to_string(),
                    "Position": r.lsn,
                    "Files": r.files,
                    "Bytes": r.bytes,
                    "ElapsedMs": r.elapsed_ms,
                }),
            ));
        }
        let r = database.purge_deleted()?;
        let left: Vec<String> = r.left.iter().map(|p| p.display().to_string()).collect();
        return Ok(Reply::json(
            200,
            json!({
                "@odata.context": "$metadata#saltydb.Purge",
                "Position": r.lsn,
                "Cubes": r.cubes,
                "Removed": r.removed,
                "Left": left,
                "ElapsedMs": r.elapsed_ms,
            }),
        ));
    }
    if name == "saltydb.rebalance" {
        // `{"Apply": true}` moves cubes; without it, the plan alone.
        let database = db.database().ok_or_else(|| bad_request("not inside a transaction"))?.clone();
        let apply = body.get("Apply").and_then(Value::as_bool).unwrap_or(false);
        // (Planned from where the cubes are, not from where they were.)
        if let Some(cluster) = &svc.cluster {
            cluster.catch_up_catalog(&database);
        }
        let moves = database.rebalance(apply)?;
        let value: Vec<Value> =
            moves.iter().map(|m| json!({ "Cube": m.cube, "From": m.from, "To": m.to, "Cells": m.cells })).collect();
        return Ok(Reply::json(
            200,
            json!({ "@odata.context": "$metadata#Collection(saltydb.CubeMove)", "Applied": apply, "value": value }),
        ));
    }
    let cluster = svc.cluster.as_ref().ok_or_else(|| bad_request("this server is not part of a cluster"))?;
    if name == "saltydb.clusterstatus" {
        // The nodes, and who leads the catalog and each shard, as
        // the node asked knows it.
        let mut v = cluster.status(&svc.database);
        prepend_context(&mut v, "$metadata#saltydb.ClusterStatus".to_string());
        return Ok(Reply::json(200, v));
    }
    let id = body.get("Id").and_then(Value::as_str).ok_or_else(|| bad_request("'Id' is required"))?;
    match name {
        "saltydb.addnode" => {
            let address =
                body.get("Address").and_then(Value::as_str).ok_or_else(|| bad_request("'Address' is required"))?;
            cluster.add_node(id, address)?;
        }
        _ => cluster.remove_node(id)?,
    }
    Ok(Reply::no_content())
}
