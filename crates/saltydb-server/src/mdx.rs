//! MDX REST actions: `ExecuteMDX`, `ExecuteMDXSetExpression` and
//! the update-cells action on `Cellsets('id')`.

use std::sync::Arc;

use saltydb_core::mdx;
use saltydb_core::{Error, NameKey, Op};
use serde_json::Value;

use crate::cellset::Cellset;
use crate::odata::QueryOptions;
use crate::rest::{
    bad_request, json_to_cell_value, prepend_context, render_entity, select_expand_context, Backend, Node, Reply,
    Services, R,
};

/// Executes an unbound root action.
pub fn root_action(
    db: &mut dyn Backend,
    svc: &Services,
    name: &str,
    body: &mut Value,
    opts: &QueryOptions,
) -> R<Reply> {
    // (The text is taken out of the body, to be shared with the names of the
    // query read from it: they are places in it. Left in the body it was
    // held twice.)
    let text: Arc<str> = match body.get_mut("MDX") {
        Some(Value::String(s)) if !s.is_empty() => std::mem::take(s).into(),
        _ => return Err(bad_request("The request needs a query in 'MDX'.")),
    };
    let text = &text;
    // (White space alone is a statement with nothing in it.)
    if text.trim().is_empty() {
        return Err(Reply::error(400, "501", "MDX syntax error: the statement is empty"));
    }
    root_action_inner(db, svc, name, text, opts)
}

/// The reference server reports MDX failures as `400` with error code `501`.
fn mdx_error(e: Error) -> Reply {
    match &e {
        Error::NotFound { kind: "Element", name } => {
            Reply::error(400, "501", format!("Member '{name}' does not exist.")).retried_if_behind()
        }
        Error::NotFound { kind: "Database", .. } => Reply::from(e),
        Error::NotFound { kind: "Subset", name } => Reply::error(
            400,
            "248",
            format!("Could not execute MDX expression. Error Code:rte114. Error:{name}: Cannot resolve subset"),
        )
        .retried_if_behind(),
        // Evaluation failures the reference server reports as "Could not execute MDX expression".
        Error::Invalid(m) if m.starts_with("MDX runtime error") => Reply::error(400, "248", m.clone()),
        Error::Invalid(m) => Reply::error(400, "501", m.clone()),
        Error::NotFound { .. } => Reply::error(400, "501", e.to_string()).retried_if_behind(),
        _ => Reply::from(e),
    }
}

/// The query of a view, its titles where the caller finds them.
pub(crate) fn view_text(db: &dyn Backend, svc: &Services, view: &saltydb_core::view::View, cube: &str) -> R<String> {
    let saltydb_core::view::ViewKind::Native(native) = &view.kind else { return Ok(view.mdx(cube)) };
    let model = db.model();
    let source = db.database().cloned();
    let p = crate::rest::principal();
    let filter = saltydb_core::security::ElementFilter::new(&model, &p);
    let source = source.as_deref().map(|d| d as &dyn mdx::CellSource);
    match native.settled(&model, svc.mdx, &filter, source).map_err(mdx_error)? {
        Some(v) => Ok(v.to_mdx(cube)),
        None => Err(Reply::error(400, "92", "Unable to construct view array. Failed to execute view.")),
    }
}

/// Executes an MDX query and answers with the new cellset; `prefix` makes
/// the context URL relative to the request path (views: `../../`).
pub(crate) fn execute_mdx_text(
    db: &mut dyn Backend,
    svc: &Services,
    text: &str,
    opts: &QueryOptions,
    prefix: &str,
) -> R<Reply> {
    let mut reply = root_action_inner(db, svc, "executemdx", &Arc::from(text), opts)?;
    if let crate::rest::Body::Json(Value::Object(m)) = &mut reply.body {
        if let Some(Value::String(c)) = m.get_mut("@odata.context") {
            *c = format!("{prefix}{c}");
        }
    }
    Ok(reply)
}

fn root_action_inner(
    db: &mut dyn Backend,
    svc: &Services,
    name: &str,
    text: &Arc<str>,
    opts: &QueryOptions,
) -> R<Reply> {
    match name {
        "executemdx" => {
            let query = mdx::parser::parse_query_of(text).map_err(mdx_error)?;
            // `FROM [database].[cube]`: runs as the caller's user in that database.
            if let Some(d) = query.cube.database.as_ref().filter(|d| NameKey::new(d) != NameKey::new(&svc.database)) {
                let target = (svc.resolve)(d).ok_or_else(|| Reply::from(Error::not_found("Database", d.clone())))?;
                let identity = crate::rest::identity_in(&*db, svc, &target)?;
                return crate::rest::with_principal(identity.principal(), || {
                    execute_query(db, svc, query, text, opts, &identity)
                });
            }
            execute_query(db, svc, query, text, opts, &svc.identity)
        }
        "executemdxsetexpression" => {
            let model = db.model();
            let source = db.database().cloned();
            let p = crate::rest::principal();
            let filter = saltydb_core::security::ElementFilter::new(&model, &p);
            let axis = mdx::execute_set_with(
                &model,
                text,
                svc.mdx,
                &filter,
                source.as_deref().map(|d| d as &dyn mdx::CellSource),
            )
            .map_err(mdx_error)?;
            let context = format!("$metadata#MemberSets{}/$entity", select_expand_context("MemberSet", opts, 0));
            let node = Node::Axis(None, Arc::new(axis), 1);
            // A long set is written tuple by tuple as it is sent: held
            // whole as JSON values it was most of the request (200,000
            // members: 0.38 s of 0.6).
            if let Node::Axis(_, axis, _) = &node {
                if axis.tuples.len() >= crate::rest::STREAM_TUPLES && !opts.expand.is_empty() {
                    // (What the request asks for is checked on the set's
                    // first tuple: a request that cannot be answered is
                    // refused before the response begins.)
                    let first = mdx::AxisResult { hierarchies: axis.hierarchies.clone(), tuples: axis.tuples.head(1) };
                    render_entity(&model, &Node::Axis(None, Arc::new(first), 1), opts)?;
                    let (model, opts) = (model.clone(), opts.clone());
                    let write = move |w: &mut dyn std::io::Write| {
                        crate::rest::write_entity(w, &model, &node, &opts, Some(&context))
                    };
                    return Ok(Reply::new(201, crate::rest::Body::Stream(Arc::new(write))));
                }
            }
            let mut v = render_entity(&model, &node, opts)?;
            prepend_context(&mut v, context);
            Ok(Reply::json(201, v))
        }
        _ => Err(bad_request(format!("unknown action '{name}'"))),
    }
}

/// The server's other databases as a query's caller may read them
/// (`[database].[cube].(tuple)`): the caller is the same user there, with
/// that database's groups and security.
struct OtherDatabases {
    /// The database the query runs in.
    own: String,
    mode: crate::config::SecurityMode,
    identity: crate::auth::Identity,
    resolve: Arc<dyn Fn(&str) -> Option<Arc<saltydb_core::Database>> + Send + Sync>,
}

/// A caller's view of another database's members.
struct ForeignFilter {
    model: Arc<saltydb_core::Model>,
    principal: parking_lot::Mutex<saltydb_core::security::Principal>,
}

impl mdx::MemberFilter for ForeignFilter {
    fn visible(&self, dimension: &str, _hierarchy: &str, element: saltydb_core::ElementId) -> bool {
        self.principal.lock().element_allows(&self.model, dimension, element, saltydb_core::security::Level::Read)
    }

    fn private_subset(&self, dimension: &str, hierarchy: &str, name: &str) -> Option<saltydb_core::dimension::Subset> {
        self.model.private_subset(&self.principal.lock().user, dimension, hierarchy, name).cloned()
    }
}

impl mdx::Databases for OtherDatabases {
    fn open(&self, database: &str, cube: &str) -> saltydb_core::Result<Option<mdx::ForeignCube>> {
        if NameKey::new(database) == NameKey::new(&self.own) {
            return Ok(None);
        }
        let denied = || Error::AccessDenied { code: "65", message: "ObjectSecurityNoReadRights".into() };
        let target = (self.resolve)(database).ok_or_else(|| Error::not_found("Database", database))?;
        let identity = crate::auth::identity_in(self.mode, &self.own, &self.identity, &target).ok_or_else(denied)?;
        let model = target.model();
        let name = model.cube(cube)?.name().to_string();
        let principal = identity.principal();
        if !principal.cube_level(&model, &name).can_read() {
            return Err(denied());
        }
        let cells = parking_lot::Mutex::new(identity.principal());
        Ok(Some(mdx::ForeignCube {
            filter: Box::new(ForeignFilter { model: model.clone(), principal: parking_lot::Mutex::new(principal) }),
            model,
            source: Some(target),
            readable: Some(Box::new(move |model, cube, coords| {
                cells.lock().cell_level(model, cube, coords).is_none_or(|level| level.can_read())
            })),
        }))
    }
}

/// Runs a parsed MDX query and answers with the new cellset.
fn execute_query(
    db: &mut dyn Backend,
    svc: &Services,
    query: mdx::ast::Query,
    text: &str,
    opts: &QueryOptions,
    identity: &crate::auth::Identity,
) -> R<Reply> {
    // `FROM [database].[cube]` queries another hosted database.
    let target: Option<Arc<saltydb_core::Database>> = match &query.cube.database {
        Some(d) if NameKey::new(d) != NameKey::new(&svc.database) => {
            Some((svc.resolve)(d).ok_or_else(|| Reply::from(Error::not_found("Database", d.clone())))?)
        }
        _ => db.database().cloned(),
    };
    let database = query.cube.database.as_ref().and_then(|d| {
        (NameKey::new(d) != NameKey::new(&svc.database))
            .then(|| target.as_ref().map(|t| t.name().to_string()))
            .flatten()
    });
    let model = match &target {
        Some(t) if database.is_some() => t.model(),
        _ => db.model(),
    };
    // Whether a rule gives each cell, and the cells' picklists, are worked
    // out with the cells only where this request shows them (and when
    // another one asks otherwise): most show values.
    let shown: Option<&[String]> =
        opts.expand.iter().find(|e| e.property.eq_ignore_ascii_case("Cells")).and_then(|e| e.options.select.as_deref());
    let own = crate::cellset::rest_cell_properties(query.cell_properties.as_deref());
    let cells_expanded = opts.expand.iter().any(|e| e.property.eq_ignore_ascii_case("Cells") || e.property == "*");
    let opts_mdx =
        saltydb_core::mdx::MdxOptions { cell_flags: cells_expanded && Cellset::selects_lazy(shown, &own), ..svc.mdx };
    let cube = model.cube(&query.cube.cube).map_err(mdx_error)?.clone();
    if !crate::rest::principal().cube_level(&model, cube.name()).can_read() {
        return Err(Reply::error(400, "65", "ObjectSecurityNoReadRights"));
    }
    let others = Arc::new(OtherDatabases {
        own: target.as_ref().map_or_else(|| svc.database.clone(), |t| t.name().to_string()),
        mode: target.as_ref().map_or(crate::config::SecurityMode::None, |t| crate::config::security(t).mode),
        identity: identity.clone(),
        resolve: svc.resolve.clone(),
    });
    // Where the query's reads are served is decided once for all of it.
    let pin = saltydb_core::ReadPin::default();
    let result = match (&target, &svc.cluster) {
        // MDX pushdown: the leader of the cube's shard materializes the cellset.
        (Some(t), Some(cluster)) if !pin.run(|| t.serves_reads(&cube)) => {
            let sandbox = db.sandbox().and_then(|(owner, name)| {
                let revision = t.model().sandbox(&owner, &name)?.revision();
                Some((owner, name, revision))
            });
            t.refuse_if_unfinished(cube.shard()).and_then(|()| {
                cluster.execute_mdx(
                    t.name(),
                    cube.shard(),
                    text,
                    opts_mdx,
                    &model,
                    identity,
                    sandbox,
                    db.session_subsets(),
                )
            })
        }
        // Materialize the cellset on the shard owning the cube, next to
        // its cells (NUMA-local reads and allocations).
        (Some(t), _) => match t.executor_for_cube(cube.name()) {
            Some(ex) => {
                // (The snapshot here: a worker of the shard must not wait for
                // a commit lock a writer holds while it waits for the worker.)
                let taken = mdx::take_snapshot(&model, &query)?;
                let (m, q, d, identity, others) =
                    (model.clone(), query.clone(), t.clone(), identity.clone(), others.clone());
                // (Cancelled with the request: the executor carries its
                // token, see `saltydb_core::context`.)
                ex.run(move || {
                    pin.run(|| {
                        let p = identity.principal();
                        let filter = saltydb_core::security::ElementFilter::new(&m, &p);
                        mdx::execute_taken(&m, &q, opts_mdx, &filter, Some(&*d), Some(&*others), Some(taken))
                    })
                })
            }
            None => pin.run(|| {
                let p = crate::rest::principal();
                let filter = saltydb_core::security::ElementFilter::new(&model, &p);
                mdx::execute_in(&model, &query, opts_mdx, &filter, Some(&**t), Some(&*others))
            }),
        },
        // Inside a transaction: this node's model, local cells.
        (None, _) => {
            let p = crate::rest::principal();
            let filter = saltydb_core::security::ElementFilter::new(&model, &p);
            mdx::execute_in(&model, &query, opts_mdx, &filter, None, Some(&*others))
        }
    }
    .map_err(mdx_error)?;
    let mut result = result;
    apply_cell_security(&model, &mut result);
    let cellset = svc.cellsets.insert(
        &svc.identity.user,
        database,
        result.cube,
        result.axes,
        result.cells,
        result.cell_properties.as_deref(),
        result.flags_pending,
    );
    let context = format!("$metadata#Cellsets{}/$entity", select_expand_context("Cellset", opts, 0));
    if let Some(reply) = crate::rest::stream_cellset(&model, &cellset, opts, context.clone(), 201)? {
        return Ok(reply);
    }
    let mut v = render_entity(&model, &Node::Cellset(cellset), opts)?;
    prepend_context(&mut v, context);
    Ok(Reply::json(201, v))
}

/// The updates of a cellset's cells: `{"Updates":[{"Ordinal":0,"Value":5}]}`
/// (`Updates`), the list alone (`Patch`), both read as they come (see
/// `read_list`), or one update.
pub enum CellsetUpdates<'b> {
    Updates(&'b [u8]),
    Patch(&'b [u8]),
    One(Value),
}

/// The update-cells action on `Cellsets('id')`: `{"Updates":[{"Ordinal":0,"Value":5}]}`.
/// All updates are applied to the cube in one transaction. Like the reference server, the
/// cellset itself stays a snapshot: values it already holds are not refreshed.
pub fn update_cellset(db: &mut dyn Backend, svc: &Services, cs: &Arc<Cellset>, body: &[u8]) -> R<Reply> {
    update_cellset_as(db, svc, cs, CellsetUpdates::Updates(body), false)
}

/// `PATCH` of a cellset's cells: as `update_cellset`, with the error codes
/// the reference server gives that request (90, 143, 148; the action's are
/// all 278).
pub fn patch_cellset(db: &mut dyn Backend, svc: &Services, cs: &Arc<Cellset>, updates: CellsetUpdates) -> R<Reply> {
    update_cellset_as(db, svc, cs, updates, true)
}

fn update_cellset_as(
    db: &mut dyn Backend,
    svc: &Services,
    cs: &Arc<Cellset>,
    updates: CellsetUpdates,
    coded: bool,
) -> R<Reply> {
    let code = |code: &'static str, message: &str| Reply::error(400, if coded { code } else { "278" }, message);
    let spread_error = |e: Error| match e {
        Error::TypeMismatch(m) if coded => Reply::error(400, "143", m.clone()),
        e => spread_error(e),
    };
    // (Refused once the body is known to hold a list of updates: a body
    // without one is told so first.)
    let target = (|| -> R<_> {
        let other = match &cs.database {
            None => None,
            Some(d) => Some((svc.resolve)(d).ok_or_else(|| Reply::from(Error::not_found("Database", d.clone())))?),
        };
        let target_model = match &other {
            None => db.model(),
            Some(o) => o.model(),
        };
        let target_cube = target_model.cube(&cs.cube)?.clone();
        Ok((other, target_model, target_cube))
    })();
    let user = svc.identity.user.clone();
    let mut writes = Vec::new();
    let mut hold_ops = Vec::new();
    let listed = {
        let set = target.as_ref().ok();
        let holds = set.and_then(|(_, m, c)| m.holds(&user, c.name()).cloned());
        let picklists = set.is_some_and(|(_, m, c)| saltydb_core::picklist::has_sources(m, c));
        // (A cell a rule gives takes no value: known for every cell first.)
        if let Some((_, m, _)) = set {
            cs.complete_flags(m);
        }
        let cells = cs.cells.read();
        let db = &*db;
        let spread_src: Option<Box<dyn saltydb_core::spread::SpreadSource + '_>> =
            set.map(|(other, target_model, _)| {
                let src: Box<dyn saltydb_core::spread::SpreadSource + '_> = match other {
                    None => crate::rest::spread_source(db, target_model),
                    Some(o) => Box::new(saltydb_core::DatabaseSource { db: o, model: target_model }),
                };
                src
            });
        let principal = crate::rest::principal();
        let picklist_filter = picklists.then(|| {
            let (_, target_model, _) = set.expect("picklists implies target");
            saltydb_core::security::ElementFilter::new(target_model, &principal)
        });
        let mut axis_consolidated: Option<(Vec<bool>, Vec<bool>)> = None;
        let mut cached_page: Option<(usize, saltydb_core::spread::Grid)> = None;
        let mut each = |event: crate::rest::ListEvent| -> R<()> {
            let (_, target_model, target_cube) = match &target {
                Ok(set) => set,
                Err(e) => return Err(e.clone()),
            };
            let src = spread_src.as_deref().expect("target is Ok");
            // (A list begins: a key given twice counts the last time.)
            let Some(u) = event else {
                writes.clear();
                hold_ops.clear();
                return Ok(());
            };
            let Some(ordinal) = u.get("Ordinal").and_then(Value::as_u64).map(|o| o as usize) else {
                return Err(bad_request("CellsetCell \"Ordinal\" property must be specified. Failed to update cell."));
            };
            let Some(view) = cells.view(ordinal) else {
                return Err(code("90", "The value is not valid for this cell."));
            };
            let Some(cell_coords) = cells.coords(ordinal) else {
                return Err(bad_request("A rule calculates this cell: it cannot be written."));
            };
            if u.get("Value").is_none() {
                return Err(bad_request(
                    "Missing properties within Updates parameter. The CellsetUpdate complex type requires at least Ordinal and Value properties.",
                ));
            }
            let value = json_to_cell_value(u.get("Value"))?;
            // Consolidated cells only accept spreading commands.
            if view.consolidated
                && !matches!(&value, saltydb_core::CellValue::String(s) if !s.trim().is_empty() && s.trim().parse::<f64>().is_err())
            {
                return Err(code(
                    "148",
                    "The cell is a consolidation: write to its leaves, or spread a value over them.",
                ));
            }
            let is_string_cell = matches!(view.value, crate::cellset::ValueView::String(_)) && !view.consolidated;
            let e = if saltydb_core::spread::needs_grid(is_string_cell, &value) {
                let (cols_c, rows_c) = axis_consolidated.get_or_insert_with(|| page_consolidated(cs));
                let cols = cols_c.len().max(1);
                let page_len = cols * rows_c.len().max(1);
                let page_start = ordinal / page_len * page_len;
                if cached_page.as_ref().is_none_or(|(s, _)| *s != page_start) {
                    let grid = build_grid_page(&cells, cols_c, rows_c, page_start, page_len);
                    cached_page = Some((page_start, grid));
                }
                let (_, grid) = cached_page.as_ref().expect("cached above");
                saltydb_core::spread::expand_grid(
                    target_model,
                    src,
                    target_cube,
                    grid,
                    ordinal - page_start,
                    value,
                    holds.as_deref(),
                )
                .map_err(spread_error)?
            } else if view.calculated {
                return Err(spread_error(Error::TypeMismatch("The values could not be spread over the cells.".into())));
            } else {
                saltydb_core::spread::expand(
                    target_model,
                    src,
                    target_cube,
                    cell_coords.to_vec(),
                    value,
                    holds.as_deref(),
                )
                .map_err(spread_error)?
            };
            if let [w] = e.writes.as_slice() {
                if let Some(filter) = &picklist_filter {
                    if *cell_coords == *w.coords
                        && saltydb_core::picklist::refuses(target_model, target_cube, &w.coords, &w.value, filter)
                    {
                        // (The reference server's text, as it is: no sentence.)
                        return Err(Reply::error(400, "278", "ValueNotInPickList"));
                    }
                }
            }
            writes.extend(e.writes);
            if let Some(change) = e.holds {
                hold_ops.push(Op::SetHolds { user: user.clone(), cube: target_cube.name().into(), change });
            }
            Ok(())
        };
        match updates {
            CellsetUpdates::Updates(body) => crate::rest::read_list(body, Some("Updates"), false, &mut each)?,
            CellsetUpdates::Patch(body) => crate::rest::read_list(body, None, true, &mut each)?,
            CellsetUpdates::One(u) => {
                each(None)?;
                each(Some(u))?;
                crate::rest::Listed::Whole
            }
        }
    };
    if matches!(listed, crate::rest::Listed::Other(_)) {
        return Err(bad_request(
            "No parameters specified. Please specify at least Slice and/or Cell as well as Value parameters.",
        ));
    }
    let (other, _, _) = target?;
    let mut batches = Vec::new();
    if !hold_ops.is_empty() {
        batches.push(hold_ops);
    }
    if !writes.is_empty() {
        batches.push(vec![Op::WriteCells { cube: cs.cube.clone(), cells: writes }]);
    }
    for ops in batches {
        match &other {
            None => db.execute(ops).map_err(spread_error)?,
            // Another database: checked against the caller's rights there.
            Some(o) => {
                let identity = crate::rest::identity_in(&*db, svc, o)?;
                crate::rest::check_ops(&o.model(), &identity.principal(), &ops)?;
                saltydb_core::Database::execute(o, ops).map_err(spread_error)?;
            }
        };
    }
    Ok(Reply::no_content())
}

/// The reference server reports spreading failures on cellsets as code 278 with a message.
fn spread_error(e: Error) -> Reply {
    match e {
        Error::TypeMismatch(m) | Error::NotUpdatable(m) | Error::ConsolidationHold(m) | Error::Invalid(m) => {
            bad_request(m)
        }
        Error::RuleApplies(_) => bad_request("A rule calculates this cell: it cannot be written."),
        Error::SpreadConsolidationRule => bad_request(Error::SpreadConsolidationRule.to_string()),
        other => Reply::from(other),
    }
}

/// Cell security for the caller: cells below `WRITE` are read-only, and
/// cells without `READ` show no value (consolidations are unaffected).
pub(crate) fn apply_cell_security(model: &saltydb_core::Model, result: &mut saltydb_core::mdx::CellsetResult) {
    // Locked cubes and elements take no writes from anyone.
    if model.has_locks() {
        if let Ok(cube) = model.cube(&result.cube) {
            if let Ok(dims) = model.cube_dimensions(cube) {
                for i in 0..result.cells.len() {
                    if result
                        .cells
                        .coords(i)
                        .is_some_and(|k| saltydb_core::database::cell_locked(model, cube, &dims, k))
                    {
                        result.cells.restrict(i);
                    }
                }
            }
        }
    }
    let p = crate::rest::principal();
    if p.admin {
        return;
    }
    let Ok(cube) = model.cube(&result.cube) else { return };
    // (Resolved once for the cellset; none at all: nothing to do.)
    let Some(security) = p.cell_security(model, cube) else { return };
    // (A security cube that gives the user's groups WRITE or more wherever
    // it gives them anything marks no cell.)
    if !security.restricts(saltydb_core::security::Level::Write) {
        return;
    }
    for i in 0..result.cells.len() {
        let Some(level) = result.cells.coords(i).and_then(|k| security.level(k)) else { continue };
        if !level.can_write() {
            result.cells.restrict(i);
        }
        if !level.can_read() {
            result.cells.hide(i);
        }
    }
}

/// Per-tuple consolidation flags for axes 0 and 1 of a cellset.
fn page_consolidated(cs: &Cellset) -> (Vec<bool>, Vec<bool>) {
    let consolidated = |axis: Option<&std::sync::Arc<saltydb_core::mdx::AxisResult>>| -> Vec<bool> {
        match axis {
            None => vec![false],
            Some(a) => {
                let member_cons: Vec<bool> = a
                    .tuples
                    .members()
                    .iter()
                    .map(|m| m.element.is_some_and(|e| !m.dimension.element_type(e).is_leaf()))
                    .collect();
                let (width, len, mut places) = a.tuples.places();
                (0..len)
                    .map(|_| {
                        let mut any = false;
                        for _ in 0..width {
                            if let Some((m, _, _)) = places.next() {
                                any |= member_cons[m as usize];
                            }
                        }
                        any
                    })
                    .collect()
            }
        }
    };
    (consolidated(cs.axes.first()), consolidated(cs.axes.get(1)))
}

/// The page (axes 0 and 1) starting at `start` of a cellset, as a spreading grid.
fn build_grid_page(
    cells: &crate::cellset::Cells,
    cols_c: &[bool],
    rows_c: &[bool],
    start: usize,
    page_len: usize,
) -> saltydb_core::spread::Grid {
    let cols = cols_c.len().max(1);
    let end = (start + page_len).min(cells.len());
    let grid_cells = (start..end)
        .map(|i| {
            let v = cells.view(i).expect("a cell of the page");
            let local = i - start;
            saltydb_core::spread::GridCell {
                coords: if v.calculated { None } else { cells.coords(i).map(|c| c.to_vec()) },
                consolidated: v.consolidated,
                string: matches!(v.value, crate::cellset::ValueView::String(_)) && !v.consolidated,
                col_consolidated: cols_c.get(local % cols).copied().unwrap_or(false),
                row_consolidated: rows_c.get(local / cols).copied().unwrap_or(false),
            }
        })
        .collect();
    saltydb_core::spread::Grid { cols, cells: grid_cells }
}
