//! Actions: cell updates, spreading, process and cube actions.

use super::*;

/// Resolves a cell address given as the reference server `Tuple@odata.bind` element paths
/// (any order) or a `Tuple` array of element names in cube order.
pub(crate) fn resolve_tuple(model: &Model, cube: &Cube, cell: &Value) -> R<Vec<ElementId>> {
    // (The model's list for the cube, shared: one was built per update.)
    let dims = model.cube_dims(cube)?;
    let mut coords: Vec<Option<ElementId>> = vec![None; dims.len()];
    if let Some(binds) = cell.get("Tuple@odata.bind").and_then(Value::as_array) {
        if binds.len() != dims.len() {
            return Err(Error::WrongArity { expected: dims.len(), got: binds.len() }.into());
        }
        for (i, b) in binds.iter().enumerate() {
            let s = b.as_str().ok_or_else(|| bad_request("tuple bindings must be strings"))?;
            let decoded = bind_text(s);
            let s: &str = &decoded;
            // The usual form, in the cube's dimension order, without
            // parsing the path: Dimensions('d')/Hierarchies('h')/Elements('e').
            if let Some((d, h, e)) = plain_binding(s) {
                if coords[i].is_none() && d.eq_ignore_ascii_case(dims[i].name()) {
                    coords[i] = Some(dims[i].lookup(h, e)?);
                    continue;
                }
            }
            let segs = parse_path(s).map_err(|e| bad_request(e.to_string()))?;
            let (dname, hname, ename) = match segs.as_slice() {
                [Segment { name: dn, key: Some(Key::Single(d)) }, Segment { name: hn, key: Some(Key::Single(h)) }, Segment { name: en, key: Some(Key::Single(e)) }]
                    if dn.eq_ignore_ascii_case("Dimensions")
                        && hn.eq_ignore_ascii_case("Hierarchies")
                        && en.eq_ignore_ascii_case("Elements") =>
                {
                    (d, h, e)
                }
                // (A binding without the hierarchy names no element: 404, as on the
                // reference server.)
                [Segment { name: dn, .. }, Segment { name: en, key: Some(Key::Single(e)) }]
                    if dn.eq_ignore_ascii_case("Dimensions") && en.eq_ignore_ascii_case("Elements") =>
                {
                    return Err(Error::not_found("Element", e.clone()).into())
                }
                _ => return Err(bad_request(format!("invalid tuple binding '{s}'"))),
            };
            let pos = dims
                .iter()
                .position(|d| NameKey::new(d.name()) == NameKey::new(dname))
                .ok_or_else(|| Reply::error(400, "500", format!("'{dname}' is no dimension of the cube.")))?;
            if coords[pos].is_some() {
                return Err(Reply::error(400, "143", "The values could not be spread over the cells."));
            }
            coords[pos] = Some(dims[pos].lookup(hname, ename)?);
        }
    } else if let Some(names) = cell.get("Tuple").and_then(Value::as_array) {
        if names.len() != dims.len() {
            return Err(Error::WrongArity { expected: dims.len(), got: names.len() }.into());
        }
        for (i, n) in names.iter().enumerate() {
            let n = n.as_str().ok_or_else(|| bad_request("tuple elements must be strings"))?;
            coords[i] = Some(dims[i].cell_element_or_path(n)?);
        }
    } else {
        return Err(Reply::error(400, "500", "Each cell needs 'Tuple@odata.bind' or 'Tuple'."));
    }
    Ok(coords.into_iter().map(|c| c.expect("all positions filled")).collect())
}

/// The three names of a tuple binding in its usual form (no doubled quotes
/// or spaces to interpret; anything else goes through the path parser).
fn plain_binding(s: &str) -> Option<(&str, &str, &str)> {
    let rest = s.strip_prefix("Dimensions('")?;
    let (d, rest) = rest.split_once("')/Hierarchies('")?;
    let (h, rest) = rest.split_once("')/Elements('")?;
    let e = rest.strip_suffix("')")?;
    let plain = |x: &str| !x.contains("'") && !x.contains('%');
    (plain(d) && plain(h) && plain(e)).then_some((d, h, e))
}

/// A password's hash, when it is long enough (`Security.PasswordMinimumLength`).
pub(crate) fn checked_password(
    db: &dyn Backend,
    user: Option<&saltydb_core::security::UserInfo>,
    password: &str,
) -> R<String> {
    password_allowed(db, user, password)?;
    Ok(crate::auth::hash_password(password))
}

/// Whether a password is long enough (`Security.PasswordMinimumLength`),
/// where those are refused not one everyone tries first
/// (`Security.PasswordDenyCommon`), and none of the user's last ones
/// (`Security.PasswordHistory`).
pub(crate) fn password_allowed(
    db: &dyn Backend,
    user: Option<&saltydb_core::security::UserInfo>,
    password: &str,
) -> R<()> {
    let min = db.database().map_or(0, |d| d.config().security.password_minimum_length);
    if password.chars().count() < min {
        return Err(Reply::error(400, "278", format!("The password must have at least {min} characters.")));
    }
    let deny = db.database().is_some_and(|d| d.config().security.password_deny_common);
    if deny && saltydb_core::security::common_password(password) {
        return Err(Reply::error(
            400,
            "278",
            "The password is one of those tried first by anyone guessing: choose another.",
        ));
    }
    // (Last: each earlier password takes as long to check as a sign-in.)
    let history = db.database().map_or(0, |d| d.config().security.password_history);
    if history > 0 && user.is_some_and(|u| u.had_password(password, history as usize - 1, crate::auth::verify_password))
    {
        return Err(Reply::error(400, "278", format!("The password is one of the last {history}: choose another.")));
    }
    Ok(())
}

/// Spreading needs the capabilities for it: a spread code needs
/// `Allow Spreading`, a number typed into a consolidation `Consolidation
/// TypeIn Spreading`.
fn spread_capabilities(model: &Model, cube: &Cube, coords: &[ElementId], value: &CellValue) -> R<()> {
    let p = principal();
    if p.admin {
        return Ok(());
    }
    let dims = model.cube_dims(cube)?;
    let kind = Cube::classify(&dims, coords);
    let need = match (kind, value) {
        (saltydb_core::cube::CellKind::ConsolidatedNumeric, _) => Some("Consolidation TypeIn Spreading"),
        (saltydb_core::cube::CellKind::Numeric, CellValue::String(_)) => Some("Allow Spreading"),
        _ => None,
    };
    match need {
        Some(f) if !p.capability(model, f) => Err(Reply::error(403, "63", format!("CapabilityDenied: {f}"))),
        _ => Ok(()),
    }
}

/// A value written to a cell itself must be in the cell's picklist, if it
/// has one (as on the reference server: what a process writes, or what a
/// spread leaves in other cells, is not asked).
fn check_picklist(
    model: &Model,
    cube: &Arc<Cube>,
    target: Option<Vec<ElementId>>,
    writes: &[saltydb_core::CellWrite],
) -> R<()> {
    match (target, writes) {
        (Some(at), [w])
            if w.coords == at
                && saltydb_core::picklist::refuses(
                    model,
                    cube,
                    &at,
                    &w.value,
                    &saltydb_core::security::ElementFilter::new(model, &crate::rest::principal()),
                ) =>
        {
            Err(match w.value {
                CellValue::String(_) => Reply::error(400, "285", "The value is not one of the cell's picklist values."),
                CellValue::Number(_) => Reply::error(400, "243", "The value is not one of the cell's picklist values."),
            })
        }
        _ => Ok(()),
    }
}

/// Cell reads for data spreading (the shard leader's data in a cluster).
pub(crate) fn spread_source<'a>(
    db: &'a dyn Backend,
    model: &'a Model,
) -> Box<dyn saltydb_core::spread::SpreadSource + 'a> {
    match db.database() {
        Some(d) => Box::new(saltydb_core::DatabaseSource { db: d, model }),
        None => Box::new(saltydb_core::spread::LocalSource(model)),
    }
}

pub(crate) fn json_to_cell_value(v: Option<&Value>) -> R<CellValue> {
    match v {
        Some(Value::Number(n)) => Ok(CellValue::Number(n.as_f64().unwrap_or(0.0))),
        Some(Value::String(s)) => Ok(CellValue::String(s.clone())),
        Some(Value::Null) | None => Ok(CellValue::String(String::new())),
        Some(_) => Err(bad_request(
            "Unexpected type for \"Value\" parameter. Expecting either a String, Numeric or null value.",
        )),
    }
}

pub(super) fn action(
    db: &mut dyn Backend,
    svc: &Services,
    model: &Model,
    parent: &Node,
    name: &str,
    body: &Value,
    opts: &QueryOptions,
) -> R<Reply> {
    if let Node::Session = parent {
        if crate::compat::unqualify(name).as_deref() == Some("close") {
            if let (Some(s), Some(id)) = (&svc.sessions, &svc.session) {
                s.close(id);
                if let Some(db) = db.database() {
                    db.audit_event(&svc.identity.user, "User", &svc.identity.user, "Signed out".into());
                }
            }
            return Ok(Reply::no_content());
        }
        return Err(unresolved(name, "Session"));
    }
    if let Node::View(c, v, _) = parent {
        if crate::compat::unqualify(name).as_deref() == Some("execute") {
            let text = crate::mdx::view_text(db, svc, v, c.name())?;
            return crate::mdx::execute_mdx_text(db, svc, &text, opts, "../../");
        }
        return Err(unresolved(name, "View"));
    }
    // (A cellset's `UpdateCells` is read as its body comes: see `dispatch_resource`.)
    if let Node::Cellset(_) = parent {
        return Err(unresolved(name, "Cellset"));
    }
    // The lock and unlock actions on cubes, dimensions and elements.
    let verb = crate::compat::unqualify(name).unwrap_or_default();
    if verb == "lock" || verb == "unlock" {
        use saltydb_core::ops::LockTarget;
        let target = match parent {
            Node::Cube(c, _) => LockTarget::Cube(c.name().to_string()),
            Node::Dimension(d) => LockTarget::Dimension(d.name().to_string()),
            Node::Element(d, _, e) => {
                LockTarget::Element { dimension: d.name().to_string(), element: d.element_name(*e).to_string() }
            }
            _ => return Err(unresolved(name, parent.type_name())),
        };
        let owner = if verb == "lock" {
            Some(principal().user.clone())
        } else {
            if model.lock_owner(&target).is_none() {
                return Err(Reply::error(400, "248", "The object is not locked."));
            }
            None
        };
        db.execute(vec![Op::SetLock { target, owner }])?;
        return Ok(Reply::no_content());
    }
    // `{"Element@odata.bind": "...", "Weight": w}`: the element becomes a
    // component of this one (or its weight changes).
    if let (Node::Element(d, h, e), "setcomponent") = (parent, verb.as_str()) {
        let child = bound_element(
            body.get("Element@odata.bind").ok_or_else(|| bad_request("'Element@odata.bind' is required"))?,
        )?;
        let weight = body.get("Weight").and_then(Value::as_f64).unwrap_or(1.0);
        let hh = hier(d, h);
        let child_id = d.lookup_in(hh, &child)?;
        let (dimension, hierarchy) = (d.name().to_string(), hh.name().to_string());
        let parent_name = d.element_name(*e).to_string();
        let op = match hh.children(*e).iter().any(|(c, _)| *c == child_id) {
            true => Op::UpdateEdge { dimension, hierarchy, parent: parent_name, child, weight },
            false => Op::AddEdge { dimension, hierarchy, parent: parent_name, child, weight },
        };
        db.execute(vec![op])?;
        return Ok(Reply::no_content());
    }
    // `{"Subset": {"Name"?, "Expression" | "Elements@odata.bind"}}`: a subset
    // of the request's session.
    if let (Node::Hierarchy(d, h), "createsessionsubset") = (parent, verb.as_str()) {
        let spec = body.get("Subset").filter(|s| s.is_object()).ok_or_else(|| bad_request("'Subset' is required"))?;
        let hh = hier(d, h);
        let expression = match spec.get("Expression") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(bad_request("'Expression' must be a string")),
        };
        let mut elements = Vec::new();
        for b in spec.get("Elements@odata.bind").and_then(Value::as_array).into_iter().flatten() {
            let e = bound_element(b)?;
            d.lookup_in(hh, &e)?;
            elements.push(e);
        }
        let name = match spec.get("Name").and_then(Value::as_str).filter(|n| !n.trim().is_empty()) {
            Some(n) => n.to_string(),
            None => svc.session_subsets.new_name(),
        };
        // Sessions that have ended leave their subsets behind: gone now.
        if let Some(sessions) = &svc.sessions {
            svc.session_subsets.retain(|k| k.starts_with("user:") || sessions.number(k).is_some());
        }
        let subset = saltydb_core::dimension::Subset { name: name.clone(), expression, elements };
        if !svc.session_subsets.insert(&svc.session_key(), d.name(), hh.name(), subset.clone()) {
            return Err(Error::exists("Subset", name).into());
        }
        let node = Node::Subset(d.clone(), h.clone(), Arc::new(subset), SubsetOwner::Session);
        let mut v = render_entity(model, &node, opts)?;
        prepend_context(
            &mut v,
            format!("../../$metadata#{}{}/$entity", node.context_path(), select_expand_context("Subset", opts, 0)),
        );
        return Ok(Reply::json(201, v));
    }
    // `{"Element@odata.bind": "..."}`: the element (of any hierarchy of the
    // dimension) is in this hierarchy too.
    if let (Node::Hierarchy(d, h), "setelement") = (parent, verb.as_str()) {
        let binding = body.get("Element@odata.bind").ok_or_else(|| bad_request("'Element@odata.bind' is required"))?;
        let element = bound_element(binding)?;
        let hh = hier(d, h);
        if d.lookup_in(hh, &element).is_err() {
            let segs = bind_path(binding.as_str().unwrap_or_default())?;
            let source = segs
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case("Hierarchies"))
                .and_then(|s| match &s.key {
                    Some(Key::Single(k)) => d.hierarchy(k),
                    _ => None,
                })
                .unwrap_or(hh);
            let id = d.lookup_in(source, &element)?;
            db.execute(vec![Op::AddElement {
                dimension: d.name().into(),
                hierarchy: hh.name().into(),
                name: element,
                element_type: d.element_type(id),
            }])?;
        }
        return Ok(Reply::no_content());
    }
    // `{"Name": "copy", "Overwrite": bool}`: a copy of a hierarchy (in its
    // dimension) or of a dimension.
    if verb == "saveas" && matches!(parent, Node::Hierarchy(..) | Node::Dimension(_)) {
        let target = str_field(body, "Name")?.to_string();
        let overwrite = body.get("Overwrite").and_then(Value::as_bool).unwrap_or(false);
        let mut ops = Vec::new();
        return match parent {
            Node::Hierarchy(d, h) => {
                let source = hier(d, h);
                if d.hierarchy(&target).is_some() {
                    if !overwrite || source.name().eq_ignore_ascii_case(&target) {
                        return Err(Error::exists("Hierarchy", target).into());
                    }
                    ops.push(Op::DeleteHierarchy { dimension: d.name().into(), name: target.clone() });
                }
                ops.push(Op::CreateHierarchy { dimension: d.name().into(), name: target.clone() });
                copy_hierarchy_ops(d, source, d.name(), &target, &mut ops);
                db.execute(ops)?;
                let model = db.model();
                let node = Node::Hierarchy(model.dimension(d.name())?.clone(), target);
                let mut v = render_entity(&model, &node, &QueryOptions::default())?;
                prepend_context(&mut v, format!("../../$metadata#{}/$entity", node.context_path()));
                Ok(with_etag(Reply::json(201, v), &node))
            }
            Node::Dimension(d) => {
                if model.dimension(&target).is_ok() {
                    if !overwrite || d.name().eq_ignore_ascii_case(&target) {
                        return Err(Error::exists("Dimension", target).into());
                    }
                    ops.push(Op::DeleteDimension { name: target.clone() });
                }
                ops.push(Op::CreateDimension { name: target.clone() });
                let mut seen = std::collections::HashSet::new();
                let mut values = Vec::new();
                for h in d.hierarchies().filter(|h| !h.is_leaves()) {
                    // The hierarchy named after the dimension is the copy's own.
                    let copy =
                        if h.name().eq_ignore_ascii_case(d.name()) { target.clone() } else { h.name().to_string() };
                    if !copy.eq_ignore_ascii_case(&target) {
                        ops.push(Op::CreateHierarchy { dimension: target.clone(), name: copy.clone() });
                    }
                    copy_hierarchy_ops(d, h, &target, &copy, &mut ops);
                    for id in h.members().filter(|id| seen.insert(*id)) {
                        for (def, value) in d.element_attributes(id) {
                            if let Some(value) = value {
                                values.push(Op::SetAttribute {
                                    dimension: target.clone(),
                                    hierarchy: copy.clone(),
                                    element: d.element_name(id).into(),
                                    attribute: def.name.clone(),
                                    value: Some(value.clone()),
                                });
                            }
                        }
                    }
                }
                for a in d.attributes() {
                    ops.push(Op::AddAttribute { dimension: target.clone(), name: a.name.clone(), kind: a.kind });
                }
                ops.extend(values);
                db.execute(ops)?;
                let model = db.model();
                let node = Node::Dimension(model.dimension(&target)?.clone());
                let mut v = render_entity(&model, &node, &QueryOptions::default())?;
                prepend_context(&mut v, format!("../$metadata#{}/$entity", node.context_path()));
                Ok(with_etag(Reply::json(201, v), &node))
            }
            _ => unreachable!(),
        };
    }
    let Node::Cube(cube, _) = parent else {
        return Err(unresolved(name, parent.type_name()));
    };
    cube_action(db, svc, model, cube, name, body, opts)
}

/// An action bound to a cube: `UpdateCells`, `Update`, the rule traces and
/// checks, a move to another shard.
fn cube_action(
    db: &mut dyn Backend,
    svc: &Services,
    model: &Model,
    cube: &Arc<Cube>,
    name: &str,
    body: &Value,
    opts: &QueryOptions,
) -> R<Reply> {
    // Compatible actions by unqualified name; vendor actions keep their `saltydb.` prefix.
    match crate::compat::unqualify(name).unwrap_or_else(|| name.to_ascii_lowercase()).as_str() {
        // How a cell gets its value: stored, consolidated, or calculated by
        // a rule statement (then with the statement's text).
        "tracecellcalculation" => {
            let coords = resolve_tuple(model, cube, body)?;
            let dims = model.cube_dimensions(cube)?;
            let value = match db.read_cell(model, cube, &coords)? {
                CellValue::Number(n) => num(n),
                CellValue::String(s) => Value::String(s),
            };
            let mut statements = Vec::new();
            if let Some(r) = model.cube_rules(cube) {
                if let Ok(compiled) = &*r.compiled(model, cube) {
                    if let Some(line) = saltydb_core::rules::calculating_line(model, cube, compiled, &dims, &coords)? {
                        let mut text = String::new();
                        for l in r.text.lines().skip(line.saturating_sub(1)) {
                            text.push_str(l.trim());
                            if l.contains(';') {
                                break;
                            }
                            text.push(' ');
                        }
                        statements.push(Value::String(text));
                    }
                }
            }
            let consolidated = coords.iter().zip(&dims).any(|(e, d)| !d.element_type(*e).is_leaf());
            let kind = match (statements.is_empty(), consolidated) {
                (false, _) => "Rule",
                (true, true) => "Consolidation",
                (true, false) => "Simple",
            };
            let all =
                json!({ "Type": kind, "Status": "Data", "Value": value, "Statements": statements, "Components": [] });
            Ok(Reply::json(
                201,
                selected_value(format!("../$metadata#{}", crate::compat::type_name("CalculationComponent")), all, opts),
            ))
        }
        // Consolidations need no hints to find their cells: nothing feeds
        // a cell, and no cell is left unfed.
        "tracefeeders" => {
            resolve_tuple(model, cube, body)?;
            let all = json!({ "FedCells": [], "Statements": [] });
            Ok(Reply::json(
                201,
                selected_value(format!("../$metadata#{}", crate::compat::type_name("FeederTrace")), all, opts),
            ))
        }
        "checkfeeders" => {
            resolve_tuple(model, cube, body)?;
            let ctx = format!("../$metadata#Collection({})", crate::compat::type_name("FedCellDescriptor"));
            Ok(Reply::json(201, json!({ "@odata.context": ctx, "value": [] })))
        }
        // Vendor extension until MDX lands: read cells by tuple. Values follow
        // The reference server cellset semantics (empty numeric cells are null).
        // Compiles the cube's rules and reports errors (the reference server RuleSyntaxError).
        "checkrules" => {
            // (Those given, else the cube's own.)
            let given = body.get("Rules").and_then(Value::as_str);
            let errors = match given.or(model.cube_rules(cube).map(|r| r.text.as_str())) {
                Some(text) => saltydb_core::rules::check(text, model, cube),
                None => Vec::new(),
            };
            let value: Vec<Value> =
                errors.iter().map(|e| json!({ "LineNumber": e.line, "Message": e.message })).collect();
            Ok(Reply::json(
                201,
                json!({ "@odata.context": format!("../$metadata#Collection({})", crate::compat::type_name("RuleSyntaxError")), "value": value }),
            ))
        }
        // Statements that compile but are likely programmed wrong (see
        // `rules::warnings`), in the shape of the rule errors.
        "saltydb.rulewarnings" => {
            let warnings = match model.cube_rules(cube) {
                Some(r) => saltydb_core::rules::warnings(&r.text, model, cube),
                None => Vec::new(),
            };
            let value: Vec<Value> =
                warnings.iter().map(|e| json!({ "LineNumber": e.line, "Message": e.message })).collect();
            Ok(Reply::json(200, json!({ "value": value })))
        }
        // `{"Rules": text}`: the areas whose cells
        // these rules calculate whatever the cell (nothing is stored there:
        // a port does not read it).
        "saltydb.calculatedareas" => {
            let text = body.get("Rules").and_then(Value::as_str).or(model.cube_rules(cube).map(|r| r.text.as_str()));
            let dims = model.cube_dimensions(cube)?;
            let areas = text.map(|t| saltydb_core::rules::calculated_areas(t, model, cube));
            let value: Vec<Value> = areas
                .unwrap_or_default()
                .iter()
                .map(|a| {
                    let area: Vec<Value> = a
                        .area
                        .iter()
                        .map(|(p, ids)| {
                            let names: Vec<&str> = ids.iter().map(|id| dims[*p].element_name(*id)).collect();
                            json!({ "Dimension": dims[*p].name(), "Elements": names })
                        })
                        .collect();
                    json!({ "Strings": a.strings, "Area": area })
                })
                .collect();
            Ok(Reply::json(200, json!({ "value": value })))
        }
        // The bytes a cell would take with the cube's dimensions in other
        // orders (see `Cube::order_advice`): advice, nothing changes.
        "saltydb.storageadvice" => {
            let dims = cube.dimensions();
            let Some(advice) = cube.order_advice() else {
                return Ok(Reply::json(200, json!({ "value": [] })));
            };
            let round = |x: f64| (x * 100.0).round() / 100.0;
            let value: Vec<Value> = advice
                .iter()
                .map(|e| {
                    json!({
                        "Dimensions": e.order.iter().map(|&p| dims[p].as_str()).collect::<Vec<_>>(),
                        "Current": e.order.iter().enumerate().all(|(i, &p)| i == p),
                        "BytesPerCell": round(e.bytes()),
                        "KeyBytesPerCell": round(e.keys),
                        "ValueBytesPerCell": round(e.values),
                    })
                })
                .collect();
            let f = cube.footprint();
            let cells = cube.stored_cells().0.max(1) as f64;
            Ok(Reply::json(200, json!({ "BytesPerCell": round(f.total() as f64 / cells), "value": value })))
        }
        // `{"Shard": n}`: moves the cube to shard `n` (its cells are copied
        // while it stays readable; writers wait).
        "saltydb.movetoshard" => {
            if !principal().can_change_model() {
                return Err(denied("63", "ObjectSecurityNoAdminRights").into());
            }
            let shard =
                body.get("Shard").and_then(Value::as_u64).ok_or_else(|| bad_request("'Shard' is required"))? as u32;
            let database = db.database().ok_or_else(|| bad_request("a cube cannot move inside a transaction"))?.clone();
            if let Some(cluster) = &svc.cluster {
                cluster.catch_up_catalog(&database);
            }
            database.move_cube(cube.name(), shard)?;
            Ok(Reply::no_content())
        }
        _ => Err(unresolved(name, "Cube")),
    }
}

/// Whether a cube's action writes cells from a JSON body of cells
/// (`UpdateCells`, `Update`): read by [`update_cells`] as it comes.
pub(super) fn updates_cells(name: &str) -> bool {
    matches!(
        crate::compat::unqualify(name).unwrap_or_else(|| name.to_ascii_lowercase()).as_str(),
        "updatecells" | "update"
    )
}

/// The cells an `UpdateCells` or `Update` body writes, worked out update
/// by update as the body is read (see `read_list`): each update a tree of
/// its own, not the whole body (15 to 20 times its bytes), the writes
/// gathered and made in one transaction once all of it is read.
struct CellUpdates<'a> {
    db: &'a dyn Backend,
    model: &'a Model,
    cube: &'a Arc<Cube>,
    user: String,
    holds: Option<Arc<saltydb_core::spread::Holds>>,
    picklists: bool,
    writes: Vec<saltydb_core::CellWrite>,
    hold_ops: Vec<Op>,
    /// (`Update`: a spread code that reaches several cells.)
    spread: bool,
}

impl<'a> CellUpdates<'a> {
    fn new(db: &'a dyn Backend, model: &'a Model, cube: &'a Arc<Cube>) -> CellUpdates<'a> {
        let user = principal().user.clone();
        let holds = model.holds(&user, cube.name()).cloned();
        let picklists = saltydb_core::picklist::has_sources(model, cube);
        CellUpdates { db, model, cube, user, holds, picklists, writes: Vec::new(), hold_ops: Vec::new(), spread: false }
    }

    /// A list begins again (a key given twice: the last counts).
    fn restart(&mut self) {
        self.writes.clear();
        self.hold_ops.clear();
        self.spread = false;
    }

    /// One update of `UpdateCells`: `{"Tuple@odata.bind":[...], "Value": v}`;
    /// `"Tuple": [names in cube order]` in place of the bindings (a SalTyDB
    /// extension, a fraction of the bytes for bulk loads).
    fn update(&mut self, u: &Value) -> R<()> {
        let (model, cube) = (self.model, self.cube);
        if let Some(obj) = u.as_object() {
            if obj.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "Tuple@odata.bind" | "Tuple" | "Value" | "ReferenceCube@odata.bind" | "ReferenceCell@odata.bind"
                )
            }) {
                return Err(bad_request("An update of the cells has a property it does not take."));
            }
        }
        let reference = match u.get("ReferenceCell@odata.bind") {
            None => None,
            Some(cell) => {
                let rc = match u.get("ReferenceCube@odata.bind").and_then(Value::as_str) {
                    None => cube.clone(),
                    Some(b) => {
                        let segs = bind_path(b)?;
                        match segs.as_slice() {
                            [Segment { name, key: Some(Key::Single(c)) }] if name.eq_ignore_ascii_case("Cubes") => {
                                model.cube(c)?.clone()
                            }
                            _ => return Err(bad_request(format!("invalid cube binding '{b}'"))),
                        }
                    }
                };
                if !principal().cube_level(model, rc.name()).can_read() {
                    return Err(Error::not_found("Cube", rc.name()).into());
                }
                let coords = resolve_tuple(model, &rc, &json!({ "Tuple@odata.bind": cell }))?;
                Some((rc, coords))
            }
        };
        let reference = reference.as_ref().map(|(c, k)| saltydb_core::spread::Reference { cube: c, coords: k.clone() });
        let (at, value) = (resolve_tuple(model, cube, u)?, json_to_cell_value(u.get("Value"))?);
        if u.get("Value").is_none() {
            return Err(bad_request(
                "Missing properties within Updates parameter. The CubeUpdate complex type requires at least Tuple and Value properties.",
            ));
        }
        spread_capabilities(model, cube, &at, &value)?;
        let target = self.picklists.then(|| at.clone());
        let e = saltydb_core::spread::expand_with(
            model,
            &*spread_source(self.db, model),
            cube,
            at,
            value,
            self.holds.as_deref(),
            reference.as_ref(),
        )?;
        check_picklist(model, cube, target, &e.writes)?;
        self.writes.extend(e.writes);
        if let Some(change) = e.holds {
            self.hold_ops.push(Op::SetHolds { user: self.user.clone(), cube: cube.name().into(), change });
        }
        Ok(())
    }

    /// One entry of `Update`: `{"Cells":[{"Tuple@odata.bind":[...]}, ...], "Value": v}`.
    /// The reference server resolves every listed tuple (any invalid one
    /// fails the whole request) but writes the value to the first cell only.
    fn entry(&mut self, entry: &Value) -> R<()> {
        let (model, cube) = (self.model, self.cube);
        let value = json_to_cell_value(entry.get("Value"))?;
        let cells = entry.get("Cells").and_then(Value::as_array).ok_or_else(|| bad_request("'Cells' is required"))?;
        let mut coords = cells.iter().map(|c| resolve_tuple(model, cube, c)).collect::<R<Vec<_>>>()?;
        if coords.is_empty() {
            return Err(Reply::error(400, "500", "'Cells' must contain at least one cell"));
        }
        let first = coords.swap_remove(0);
        spread_capabilities(model, cube, &first, &value)?;
        let code = matches!(value, CellValue::String(_));
        let target = self.picklists.then(|| first.clone());
        let e = saltydb_core::spread::expand(
            model,
            &*spread_source(self.db, model),
            cube,
            first,
            value,
            self.holds.as_deref(),
        )?;
        check_picklist(model, cube, target, &e.writes)?;
        self.spread |= code && e.writes.len() > 1;
        self.writes.extend(e.writes);
        if let Some(change) = e.holds {
            self.hold_ops.push(Op::SetHolds { user: self.user.clone(), cube: cube.name().into(), change });
        }
        Ok(())
    }
}

/// The update-cells action on `Cubes('c')` (`{"Updates": [...]}`) and the update action
/// (an entry, or a list of them: each one's value written to its first
/// cell, all of them or, one of them invalid, none; an empty list writes
/// nothing), the body read as it comes (see [`CellUpdates`]).
pub(super) fn update_cells(db: &mut dyn Backend, model: &Model, cube: &Arc<Cube>, name: &str, body: &[u8]) -> R<Reply> {
    let cells = crate::compat::unqualify(name).unwrap_or_else(|| name.to_ascii_lowercase()) == "updatecells";
    let mut u = CellUpdates::new(&*db, model, cube);
    if cells {
        let listed = read_list(body, Some("Updates"), false, |event| match event {
            None => {
                u.restart();
                Ok(())
            }
            Some(update) => u.update(&update),
        })?;
        if !matches!(listed, Listed::Under) {
            return Err(bad_request(
                "No parameters specified. Please specify at least Slice and/or Cell as well as Value parameters.",
            ));
        }
    } else {
        let listed = read_list(body, None, true, |event| match event {
            None => {
                u.restart();
                Ok(())
            }
            Some(entry) => u.entry(&entry),
        })?;
        if let Listed::Other(entry) = listed {
            u.entry(&entry)?;
        }
    }
    let CellUpdates { writes, hold_ops, spread, .. } = u;
    if !hold_ops.is_empty() {
        db.execute(hold_ops)?;
    }
    if !writes.is_empty() {
        // A spread code that reaches a rule cell (`Update`): the reference
        // server reports the cell as not updatable (a direct write reports
        // the rule).
        db.execute(vec![Op::WriteCells { cube: cube.name().into(), cells: writes }]).map_err(|err| match err {
            saltydb_core::Error::RuleApplies(at) if spread => Reply::from(saltydb_core::Error::NotUpdatable(at)),
            other => attribute_write_error(cube, other),
        })?;
    }
    Ok(Reply::no_content())
}

/// `Cubes('c')/saltydb.LoadCells`: cells in a binary body, for loads of
/// many cells (a model ported from another server). JSON gave each cell its
/// element names and was parsed and looked up name by name: about 140,000
/// cells a second, where the engine takes millions.
///
/// ```text
/// body  := "SDLC" version:u8(1) arity:u32 names{arity} count:u32 cell{count}
/// names := n:u32 (len:u32 UTF-8){n}         (the elements of one position the cells use)
/// cell  := index:u32{arity} kind:u8 value   (indexes into each position's names)
/// value := f64 (kind 0) | len:u32 UTF-8 (kind 1)
/// ```
///
/// All little-endian. The cells are written as given, in one transaction (no
/// spreading: a number at a consolidated cell is refused, as every write
/// refuses it); a name is an element of the default hierarchy, a leaf of another, or
/// `Hierarchy:Element`, and one that is no element refuses the whole body.
pub(super) fn load_cells(db: &mut dyn Backend, model: &Model, cube: &Cube, body: &[u8]) -> R<Reply> {
    struct Cursor<'a>(&'a [u8], usize);
    impl Cursor<'_> {
        fn take(&mut self, n: usize) -> R<&[u8]> {
            let s = self
                .0
                .get(self.1..self.1.checked_add(n).ok_or_else(|| bad_request("the cells are cut short"))?)
                .ok_or_else(|| bad_request("the cells are cut short"))?;
            self.1 += n;
            Ok(s)
        }
        fn u8(&mut self) -> R<u8> {
            Ok(self.take(1)?[0])
        }
        fn u32(&mut self) -> R<u32> {
            Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("four bytes")))
        }
        fn text(&mut self) -> R<&str> {
            let n = self.u32()? as usize;
            std::str::from_utf8(self.take(n)?).map_err(|_| bad_request("a name or string is not UTF-8"))
        }
    }
    let mut c = Cursor(body, 0);
    if c.take(4)? != b"SDLC" || c.u8()? != 1 {
        return Err(bad_request("not a body of cells (SDLC, version 1)"));
    }
    let dims = model.cube_dimensions(cube)?;
    let arity = c.u32()? as usize;
    if arity != dims.len() {
        return Err(Error::WrongArity { expected: dims.len(), got: arity }.into());
    }
    // Each position's names, looked up once.
    let mut ids: Vec<Vec<ElementId>> = Vec::with_capacity(arity);
    for d in &dims {
        let n = c.u32()? as usize;
        let mut list = Vec::with_capacity(n.min(1 << 20));
        for _ in 0..n {
            list.push(d.cell_element_or_path(c.text()?)?);
        }
        ids.push(list);
    }
    let count = c.u32()? as usize;
    let mut cells = Vec::with_capacity(count.min(1 << 22));
    for _ in 0..count {
        let mut coords = Vec::with_capacity(arity);
        for list in &ids {
            let i = c.u32()? as usize;
            coords.push(*list.get(i).ok_or_else(|| bad_request("an index past the names given"))?);
        }
        let value = match c.u8()? {
            0 => {
                let n = f64::from_le_bytes(c.take(8)?.try_into().expect("eight bytes"));
                // (No JSON number is one, and no stored cell should be.)
                if !n.is_finite() {
                    return Err(bad_request("a cell's number is not a finite one"));
                }
                CellValue::Number(n)
            }
            1 => CellValue::String(c.text()?.to_string()),
            k => return Err(bad_request(format!("a cell of unknown kind {k}"))),
        };
        cells.push(saltydb_core::CellWrite { coords, value });
    }
    if c.1 != body.len() {
        return Err(bad_request("bytes after the cells"));
    }
    if !cells.is_empty() {
        db.execute(vec![Op::WriteCells { cube: cube.name().into(), cells }])?;
    }
    Ok(Reply::no_content())
}

/// A write to an attribute cube that would give an alias another element
/// has (its name or its alias) is the reference server's string cell error.
fn attribute_write_error(cube: &Cube, e: saltydb_core::Error) -> Reply {
    match e {
        saltydb_core::Error::AlreadyExists { .. } if cube.attribute_dimension().is_some() => {
            Reply::error(400, "285", "Another element already has this name or alias.")
        }
        e => Reply::from(e),
    }
}
