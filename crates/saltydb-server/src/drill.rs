//! Drill-through: a cell's drill scripts
//! (`Cellsets('id')/Cells(n)/DrillthroughScripts`), their execution
//! (the execute action on `.../DrillthroughScripts('name')`: a cube drill answers with
//! the cellset of the view its process returns, a relational drill with the
//! rows of its data source), and the unbound `ExecuteCubeDrillthrough` /
//! `ExecuteRelationalDrillthrough`. The rules themselves are a cube's
//! `DrillthroughRules` (see `saltydb_core::drill`).

use serde_json::{json, Map, Value};

use saltydb_core::{drill, CellValue};
use saltydb_ti::{self as ti, DrillReturn};

use crate::odata::{QueryOptions, Segment};
use crate::rest::{bad_request, principal, Backend, Call, Reply, Services, R};

fn is(s: &Segment, name: &str) -> bool {
    crate::compat::unqualify(&s.name).as_deref().unwrap_or(&s.name.to_ascii_lowercase()) == name
}

/// Whether a path is a drill resource (handled here).
pub fn handles(segs: &[Segment]) -> bool {
    match segs {
        [cs, cell, scripts, ..] => {
            cs.name.eq_ignore_ascii_case("Cellsets")
                && cell.name.eq_ignore_ascii_case("Cells")
                && scripts.name.eq_ignore_ascii_case("DrillthroughScripts")
        }
        [one] => is(one, "executecubedrillthrough") || is(one, "executerelationaldrillthrough"),
        _ => false,
    }
}

/// Whether the current principal may read a cell of `cube` at `coords`.
pub(crate) fn cell_readable(
    model: &saltydb_core::Model,
    p: &saltydb_core::security::Principal,
    cube: &saltydb_core::Cube,
    coords: &[saltydb_core::ElementId],
) -> bool {
    if p.admin {
        return true;
    }
    if !p.cube_level(model, cube.name()).can_read() {
        return false;
    }
    let Ok(dims) = model.cube_dimensions(cube) else { return false };
    if dims.len() != coords.len() {
        return false;
    }
    for (d, &e) in dims.iter().zip(coords) {
        if !p.element_allows(model, d.name(), e, saltydb_core::security::Level::Read) {
            return false;
        }
    }
    p.cell_level(model, cube, coords).is_none_or(|l| l.can_read())
}

/// The drill scripts on `cube` at `coords` that the current principal may see
/// and execute (`READ` on the cell, its elements, and each `}Drill_<name>`
/// process when `}ProcessSecurity` governs processes).
pub(crate) fn allowed_scripts(
    model: &saltydb_core::Model,
    cube: &saltydb_core::Cube,
    coords: &[saltydb_core::ElementId],
    hidden: bool,
) -> Vec<drill::Script> {
    let p = principal();
    if hidden || !cell_readable(model, &p, cube, coords) {
        return Vec::new();
    }
    drill::scripts(model, cube, coords)
        .into_iter()
        .filter(|s| {
            p.admin
                || model.cube(saltydb_core::security::PROCESS_SECURITY).is_err()
                || p.process_level(model, &format!("{}{}", drill::PROCESS_PREFIX, s.name))
                    >= saltydb_core::security::Level::Read
        })
        .collect()
}

pub fn dispatch(db: &mut dyn Backend, call: &Call<'_>) -> R<Reply> {
    let Call { svc, method, segs, opts, body, prefix, .. } = *call;
    let model = db.model();
    if segs.len() == 1 {
        if method != "POST" {
            return Err(Reply::error(405, "278", format!("This resource does not take {method} requests.")));
        }
        let body: Value = serde_json::from_slice(body).map_err(|e| bad_request(e.to_string()))?;
        let bind = body
            .get("DrillthroughProcess@odata.bind")
            .and_then(Value::as_str)
            .ok_or_else(|| bad_request("'DrillthroughProcess@odata.bind' is required"))?;
        let name = bind
            .strip_prefix("Processes('")
            .and_then(|r| r.strip_suffix("')"))
            .map(|n| n.replace("''", "'"))
            .ok_or_else(|| bad_request(format!("'{bind}' is not a process")))?;
        let is_drill = name.len() > drill::PROCESS_PREFIX.len()
            && name[..drill::PROCESS_PREFIX.len()].eq_ignore_ascii_case(drill::PROCESS_PREFIX);
        if !is_drill {
            return Err(bad_request(format!("'{name}' is not a drill-through process")));
        }
        if principal().process_level(&model, &name) < saltydb_core::security::Level::Read {
            return Err(Reply::from(saltydb_core::Error::not_found("Process", name)));
        }
        let process = model.process(&name).map_err(Reply::from)?.clone();
        let params = json!({ "Parameters": body.get("Parameters").cloned().unwrap_or(json!([])) });
        let outcome = crate::process::run(db, svc, &process, &params)?;
        return reply(db, svc, outcome, opts, prefix, is(&segs[0], "executerelationaldrillthrough"));
    }
    let cs = segs[0]
        .key_text()
        .and_then(|id| svc.cellsets.get(id, &svc.identity.user))
        .ok_or_else(|| Reply::error(404, "278", "Cellset not found"))?;
    let i: usize =
        segs[1].key_text().and_then(|k| k.parse().ok()).ok_or_else(|| Reply::error(404, "278", "Cell not found"))?;
    let cell = cs.cells.read().get(i).ok_or_else(|| Reply::error(404, "278", "Cell not found"))?;
    let scripts = match (&cs.database, model.cube(&cs.cube), &cell.coords) {
        (None, Ok(cube), Some(coords)) => allowed_scripts(&model, cube, coords, cell.hidden),
        _ => Vec::new(),
    };
    let ctx = format!("{prefix}$metadata#Cellsets('{}')/Cells({i})/DrillthroughScripts", cs.id);
    match (method, &segs[2..]) {
        ("GET", [s]) if s.key.is_none() => {
            let value: Vec<Value> = scripts
                .iter()
                .map(|s| {
                    let ty = script_type(s.relational);
                    json!({ "@odata.type": ty, "Name": s.name })
                })
                .collect();
            Ok(Reply::json(200, json!({ "@odata.context": ctx, "value": value })))
        }
        ("GET", [s]) => {
            let name = s.key_text().unwrap_or_default();
            let found = scripts
                .iter()
                .find(|x| x.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| Reply::error(404, "278", format!("Drillthrough '{name}' does not exist.")))?;
            let ty = script_type(found.relational);
            Ok(Reply::json(
                200,
                json!({ "@odata.context": format!("{ctx}/$entity"), "@odata.type": ty, "Name": found.name }),
            ))
        }
        ("POST", [s, action]) if is(action, "execute") || is(action, "executewithrowset") => {
            let name = s.key_text().unwrap_or_default();
            let found = scripts
                .iter()
                .find(|x| x.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| Reply::error(404, "278", format!("Drillthrough '{name}' does not exist.")))?;
            let process =
                model.process(&format!("{}{}", drill::PROCESS_PREFIX, found.name)).map_err(Reply::from)?.clone();
            let cube = model.cube(&cs.cube).map_err(Reply::from)?;
            let coords = cell.coords.as_ref().ok_or_else(|| bad_request("the cell has no drill-through"))?;
            let args = drill::arguments(&model, &process, cube, coords)
                .map_err(|e| Reply::error(400, "248", e.to_string()))?;
            let params: Vec<Value> = args
                .into_iter()
                .map(|(n, v)| match v {
                    ti::ParamValue::Text(t) => json!({ "Name": n, "Value": t }),
                    ti::ParamValue::Number(x) => json!({ "Name": n, "Value": x }),
                })
                .collect();
            let outcome = crate::process::run(db, svc, &process, &json!({ "Parameters": params }))?;
            reply(db, svc, outcome, opts, "../../../", found.relational)
        }
        _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
    }
}

/// The answer to a drill process's run: its view's cellset, or its rows.
fn reply(
    db: &mut dyn Backend,
    svc: &Services,
    outcome: ti::Outcome,
    opts: &QueryOptions,
    prefix: &str,
    relational: bool,
) -> R<Reply> {
    if let Some(log) = &outcome.log {
        let name = svc.error_logs.add(log);
        if matches!(outcome.status, ti::Status::Aborted) {
            let text = log.lines.join("\r\n");
            let _ = name;
            return Err(Reply::error(400, "248", text));
        }
    }
    match outcome.drill {
        Some(DrillReturn::View { cube, view }) if !relational => {
            let model = db.model();
            let c = model.cube(&cube).map_err(Reply::from)?;
            let v = model.view(c, &view).map_err(Reply::from)?;
            let level = principal().cube_level(&model, &cube);
            if !level.can_read() {
                return Err(Reply::from(saltydb_core::Error::not_found("Cube", cube)));
            }
            let text = crate::mdx::view_text(db, svc, &v, c.name())?;
            crate::mdx::execute_mdx_text(db, svc, &text, opts, prefix)
        }
        Some(DrillReturn::Rows { columns, rows }) if relational => {
            let value: Vec<Value> = rows
                .into_iter()
                .map(|r| {
                    let mut m = Map::new();
                    for (c, v) in columns.iter().zip(r) {
                        m.insert(
                            c.clone(),
                            match v {
                                CellValue::Number(x) => json!(x),
                                CellValue::String(s) => json!(s),
                            },
                        );
                    }
                    Value::Object(m)
                })
                .collect();
            Ok(Reply::json(
                200,
                json!({ "@odata.context": format!("{prefix}$metadata#Collection({})", crate::compat::type_name("DrillthroughRow")), "value": value }),
            ))
        }
        _ => Err(Reply::error(
            400,
            "248",
            if relational {
                "The drill process did not call ReturnSQLTableHandle."
            } else {
                "The drill process did not call ReturnViewHandle."
            },
        )),
    }
}

fn script_type(relational: bool) -> String {
    format!("#{}", crate::compat::type_name(if relational { "RelationalDrillthrough" } else { "CubeDrillthrough" }))
}
