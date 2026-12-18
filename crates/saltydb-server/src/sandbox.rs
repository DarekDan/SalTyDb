//! Sandboxes over REST: `Sandboxes`, `Sandboxes('name')` and their actions.
//!
//! A request works inside a sandbox when it names one (`!sandbox=<name>` in
//! its query, or the sandbox header): it reads the data as the sandbox
//! shows it and its cell writes stay in the sandbox (see `rest::dispatch`).
//! The requests here manage the sandboxes themselves:
//!
//! - `POST Sandboxes {"Name"}`, `GET`, `DELETE`
//! - `Publish`: the changes are written to the base data, in one
//!   transaction, and the sandbox is emptied. A cell a rule calculates as
//!   the publish commits is left out and emptied with the rest (the reply
//!   is still `204`; the server's log says what was left out); anything
//!   else the base refuses (a lock, a total, a value the cell cannot take,
//!   the caller's rights) refuses the publish whole
//! - `DiscardChanges`: the sandbox is emptied
//! - `Merge {"Target@odata.bind": "Sandboxes('other')"}`: the changes are
//!   written into another sandbox (this one keeps them), but for the cells
//!   a rule calculates, as a publish leaves them out
//! - `saltydb.Share {"Users": [...]}`: the users who read and write the
//!   sandbox with its owner
//! - `saltydb.CopyTo {"User": "u", "Name": "n"?}`: a copy for another user
//!
//! A user sees their own sandboxes and those shared with them.

use serde_json::{Map, Value};

use saltydb_core::sandbox::Sandbox;
use saltydb_core::{Error, Op};

use crate::odata::{Key, QueryOptions, Segment};
use crate::rest::{bad_request, principal, Backend, Call, Reply, R};

pub fn handles(segs: &[Segment]) -> bool {
    segs.first().is_some_and(|s| s.name.eq_ignore_ascii_case("Sandboxes"))
}

/// The properties shown unless a request selects others.
const SHOWN: [&str; 5] = ["Name", "IsLoaded", "IsActive", "IsQueued", "IncludeInSandboxDimension"];

fn render(s: &Sandbox, opts: &QueryOptions) -> Map<String, Value> {
    let mut all = Map::new();
    all.insert("Name".into(), s.name.clone().into());
    all.insert("IsLoaded".into(), true.into());
    all.insert("IsActive".into(), false.into());
    all.insert("IsQueued".into(), false.into());
    all.insert("IncludeInSandboxDimension".into(), false.into());
    // On request (`$select`): whose it is, who shares it, how much it changes.
    all.insert("Owner".into(), s.owner.clone().into());
    all.insert("SharedWith".into(), s.shared_with.clone().into());
    match opts.select.as_ref().filter(|sel| !sel.iter().any(|x| x == "*")) {
        Some(sel) => {
            // (Counted when asked for: it reads every cell of the sandbox.)
            if sel.iter().any(|x| x.eq_ignore_ascii_case("ChangedCells")) {
                all.insert("ChangedCells".into(), s.changed_cells().into());
            }
            all.into_iter().filter(|(k, _)| sel.iter().any(|x| x.eq_ignore_ascii_case(k))).collect()
        }
        None => all.into_iter().filter(|(k, _)| SHOWN.contains(&k.as_str())).collect(),
    }
}

fn selected(opts: &QueryOptions) -> String {
    match opts.select.as_ref().filter(|s| !s.is_empty() && !s.iter().any(|x| x == "*")) {
        Some(sel) => format!("({})", sel.join(",")),
        None => String::new(),
    }
}

fn json_body(body: &[u8]) -> R<Value> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(body).map_err(|e| bad_request(format!("invalid JSON: {e}")))
}

pub fn dispatch(db: &mut dyn Backend, call: &Call<'_>) -> R<Reply> {
    let Call { method, segs, opts, body, prefix, .. } = *call;
    let user = principal().user.clone();
    let model = db.model();
    let key = match (&segs[0].key, segs.len()) {
        (None, 1) => None,
        (Some(Key::Single(name)), 1 | 2) => Some(name.clone()),
        _ => return Err(bad_request("unexpected path below Sandboxes")),
    };
    let Some(name) = key else {
        return match method {
            "GET" => {
                let mut items: Vec<Map<String, Value>> = Vec::new();
                for s in model.sandboxes().filter(|s| s.open_to(&user)) {
                    if let Some(f) = &opts.filter {
                        let full = render(s, &QueryOptions { select: Some(all_names()), ..Default::default() });
                        if !crate::filter::evaluate(f, &crate::process::JsonTarget(&full))
                            .map_err(|_| bad_request("The request is not valid."))?
                        {
                            continue;
                        }
                    }
                    items.push(render(s, opts));
                }
                // Ordered by name when an order is asked for.
                if let Some((_, descending)) = opts.orderby.first() {
                    let name_of = |m: &Map<String, Value>| {
                        m.get("Name").and_then(Value::as_str).unwrap_or_default().to_lowercase()
                    };
                    items.sort_by_key(name_of);
                    if *descending {
                        items.reverse();
                    }
                }
                let total = items.len();
                let items: Vec<Value> = items
                    .into_iter()
                    .skip(opts.skip.unwrap_or(0))
                    .take(opts.top.unwrap_or(usize::MAX))
                    .map(Value::Object)
                    .collect();
                let mut out = Map::new();
                out.insert("@odata.context".into(), format!("{prefix}$metadata#Sandboxes{}", selected(opts)).into());
                if opts.count || !opts.orderby.is_empty() {
                    out.insert("@odata.count".into(), total.into());
                }
                out.insert("value".into(), Value::Array(items));
                Ok(Reply::json(200, Value::Object(out)))
            }
            "POST" => {
                let v = json_body(body)?;
                let name =
                    v.get("Name").and_then(Value::as_str).ok_or_else(|| bad_request("'Name' is required"))?.to_string();
                db.execute(vec![Op::CreateSandbox { owner: user.clone(), name: name.clone() }])?;
                let model = db.model();
                let s = model
                    .sandbox(&user, &name)
                    .ok_or_else(|| Reply::from(Error::not_found("Sandbox", name.clone())))?;
                let mut out = Map::new();
                out.insert("@odata.context".into(), format!("{prefix}$metadata#Sandboxes/$entity").into());
                out.extend(render(s, &QueryOptions::default()));
                Ok(Reply::json(201, Value::Object(out))
                    .with_header("Location", format!("{prefix}{}", crate::rest::entity("Sandboxes", &name))))
            }
            m => Err(Reply::error(405, "278", format!("This resource does not take {m} requests."))),
        };
    };
    let s = model.sandbox(&user, &name).ok_or_else(|| Reply::from(Error::not_found("Sandbox", name.clone())))?.clone();
    let mine = s.owner.eq_ignore_ascii_case(&user);
    let (owner, name) = (s.owner.clone(), s.name.clone());
    match (method, segs.get(1)) {
        ("GET", None) => {
            let mut out = Map::new();
            out.insert(
                "@odata.context".into(),
                format!("{prefix}$metadata#Sandboxes{}/$entity", selected(opts)).into(),
            );
            out.extend(render(&s, opts));
            Ok(Reply::json(200, Value::Object(out)))
        }
        ("DELETE", None) => {
            // Only its owner deletes a sandbox.
            if !mine {
                return Err(Error::not_found("Sandbox", name).into());
            }
            db.execute(vec![Op::DeleteSandbox { owner, name }])?;
            Ok(Reply::no_content())
        }
        ("POST", Some(action)) => {
            let v = json_body(body)?;
            let verb = crate::compat::unqualify(&action.name).unwrap_or_else(|| action.name.to_ascii_lowercase());
            match verb.as_str() {
                // One transaction: every change reaches the base data, or none,
                // but for the cells a rule calculates as it commits, which are
                // left out and discarded with the rest (see `Op::PublishSandbox`).
                // The sandbox as it is at the revision read here is what is
                // published and discarded (what the user's rights are looked
                // at in): written to meanwhile (another tab, a process), it is
                // published again, with what was written.
                "publish" => {
                    let mut at = s.revision();
                    for attempt in 0.. {
                        let op = Op::PublishSandbox { owner: owner.clone(), name: name.clone(), at_revision: Some(at) };
                        let Err(e) = db.execute(vec![op]) else { break };
                        match db.model().sandbox(&owner, &name) {
                            Some(changed) if changed.revision() != at && attempt < 16 => at = changed.revision(),
                            _ => return Err(e.into()),
                        }
                    }
                }
                "discardchanges" => db.execute(vec![Op::DiscardSandbox { owner, name, at_revision: None }])?,
                "merge" => {
                    let bind = v
                        .get("Target@odata.bind")
                        .and_then(Value::as_str)
                        .ok_or_else(|| bad_request("'Target@odata.bind' is required"))?;
                    let target = match crate::rest::bind_path(bind)?.as_slice() {
                        [Segment { name, key: Some(Key::Single(k)) }] if name.eq_ignore_ascii_case("Sandboxes") => {
                            k.clone()
                        }
                        _ => return Err(bad_request(format!("invalid sandbox binding '{bind}'"))),
                    };
                    let t = model
                        .sandbox(&user, &target)
                        .ok_or_else(|| Reply::from(Error::not_found("Sandbox", target.clone())))?;
                    // The writes a publish would make, into the other sandbox:
                    // cells a rule calculates are left out, as reads through
                    // the sandbox show them. (Decided on the model read here:
                    // a cell a rule came to calculate meanwhile refuses the
                    // write, which is made again on the model as it is then.)
                    let (target, mut model) = ((t.owner.clone(), t.name.clone()), model.clone());
                    for attempt in 0.. {
                        let (resolved, left_out) = saltydb_core::database::publish_ops(&model, &owner, &name, None)?;
                        let ops: Vec<Op> = resolved
                            .into_iter()
                            .filter_map(|op| match op {
                                Op::WriteCells { cube, cells } => Some(Op::SandboxWrite {
                                    owner: target.0.clone(),
                                    name: target.1.clone(),
                                    cube,
                                    cells,
                                }),
                                _ => None,
                            })
                            .collect();
                        let done = match ops.is_empty() {
                            true => Ok(()),
                            false => db.execute(ops),
                        };
                        match done {
                            Ok(_) => {
                                saltydb_core::database::report_left_out(left_out);
                                break;
                            }
                            Err(Error::RuleApplies(_) | Error::StringCellUpdate(_)) if attempt < 16 => {
                                model = db.model()
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }
                }
                "saltydb.share" if mine => {
                    let users = v
                        .get("Users")
                        .and_then(Value::as_array)
                        .ok_or_else(|| bad_request("'Users' is required"))?
                        .iter()
                        .map(|u| u.as_str().map(String::from).ok_or_else(|| bad_request("'Users' must be user names")))
                        .collect::<R<Vec<String>>>()?;
                    db.execute(vec![Op::ShareSandbox { owner, name, users }])?;
                }
                "saltydb.copyto" => {
                    let to_owner = v
                        .get("User")
                        .and_then(Value::as_str)
                        .ok_or_else(|| bad_request("'User' is required"))?
                        .to_string();
                    let to_name = v.get("Name").and_then(Value::as_str).unwrap_or(&name).to_string();
                    if model.user(&to_owner).is_none() && !to_owner.eq_ignore_ascii_case(&user) {
                        return Err(Error::not_found("User", to_owner).into());
                    }
                    db.execute(vec![Op::CopySandbox { owner, name, to_owner, to_name }])?;
                }
                _ => {
                    return Err(Reply::error(
                        404,
                        "278",
                        format!("'{}' is not a property or action of Sandbox.", action.name),
                    ))
                }
            }
            Ok(Reply::no_content())
        }
        (m, _) => Err(Reply::error(405, "278", format!("This resource does not take {m} requests."))),
    }
}

/// `ops` with each publish as what its rights are looked at in (see
/// `rest::check_ops`): the discard of the sandbox, and writes of all its
/// changes (those a rule calculates, which it leaves out, included), as
/// they are. (Published at a revision, they are the changes the publish
/// writes, or it fails.) `None` without a publish.
pub(crate) fn checked_as(model: &saltydb_core::Model, ops: &[Op]) -> Option<Vec<Op>> {
    if !ops.iter().any(|o| matches!(o, Op::PublishSandbox { .. })) {
        return None;
    }
    let mut out = Vec::with_capacity(ops.len() + 1);
    for op in ops {
        let Op::PublishSandbox { owner, name, at_revision } = op else {
            out.push(op.clone());
            continue;
        };
        out.push(Op::DiscardSandbox { owner: owner.clone(), name: name.clone(), at_revision: *at_revision });
        let changes = model.sandbox(owner, name).map(|s| s.current_changes(model)).unwrap_or_default();
        out.extend(changes.into_iter().map(|(cube, cells)| Op::WriteCells { cube, cells }));
    }
    Some(out)
}

fn all_names() -> Vec<String> {
    ["Name", "IsLoaded", "IsActive", "IsQueued", "IncludeInSandboxDimension", "Owner", "SharedWith", "ChangedCells"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}
