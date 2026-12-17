//! Cell annotations over REST: `Annotations`, a cube's `Annotations`, and
//! `ApplicationContextFacets` (the `}Cubes` facet, whose values are the
//! cubes that have annotations).
//!
//! An annotation names its cube through the `}Cubes` facet of its
//! application context and its cell through its dimensional context, one
//! member per dimension of the cube. Properties beyond the declared ones
//! are kept as the client sent them (the entity is open).

use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use saltydb_core::annotation::Annotation;
use saltydb_core::{Model, NameKey, Op};

use crate::odata::{Key, QueryOptions, Segment};
use crate::rest::{
    bad_request, plain_member, prepend_context, principal, render_entity, Backend, Body, Call, Node, Reply, R,
};

const FACET: &str = "}Cubes";
const DECLARED: [&str; 6] = ["ID", "Text", "Creator", "Created", "LastUpdatedBy", "LastUpdated"];
const NAVIGATION: [&str; 3] = ["ApplicationContext", "DimensionalContext", "Attachments"];

pub fn handles(segs: &[Segment]) -> bool {
    let is = |i: usize, name: &str| segs.get(i).is_some_and(|s| s.name.eq_ignore_ascii_case(name));
    is(0, "Annotations")
        || is(0, "ApplicationContextFacets")
        || (is(0, "Cubes") && segs[0].key.is_some() && is(1, "Annotations"))
}

fn invalid_id() -> Reply {
    Reply::error(400, "248", "Invalid annotation id!")
}

fn failed(message: impl Into<String>) -> Reply {
    Reply::error(400, "248", message)
}

fn not_allowed(method: &str, what: &str) -> Reply {
    Reply::error(405, "278", format!("{method} not allowed on {what}."))
}

fn time(ms: u64) -> String {
    crate::chore::format_time((ms / 1000 * 1000) as i64)
}

/// An id no annotation has yet.
fn new_id(model: &Model) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let seed = std::collections::hash_map::RandomState::new();
    loop {
        let mut id = String::with_capacity(20);
        for salt in 0..2u64 {
            let mut h = seed.build_hasher();
            h.write_u64(salt);
            h.write_u64(crate::rest::now_ms());
            let mut x = h.finish();
            for _ in 0..10 {
                id.push(char::from(ALPHABET[(x % ALPHABET.len() as u64) as usize]));
                x /= ALPHABET.len() as u64;
            }
        }
        if model.annotations().get(&id).is_none() {
            return id;
        }
    }
}

/// The annotations the caller may see: those of readable cubes whose cell
/// still exists and whose elements and cell security allow reading, by id.
fn visible(model: &Model, cube: Option<&str>) -> Vec<Arc<Annotation>> {
    let p = principal();
    let only = cube.map(NameKey::new);
    let mut out: Vec<Arc<Annotation>> = model
        .annotations()
        .iter()
        .filter(|a| only.as_ref().is_none_or(|c| NameKey::new(&a.cube) == *c))
        .filter(|a| can_read_annotation(model, &p, a))
        .cloned()
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

fn can_read_annotation(model: &Model, p: &saltydb_core::security::Principal, a: &Annotation) -> bool {
    let Ok(cube) = model.cube(&a.cube) else { return false };
    let Ok(dims) = model.cube_dimensions(cube) else { return false };
    dims.len() == a.coords.len()
        && dims.iter().zip(&a.coords).all(|(d, e)| d.element(*e).is_some())
        && crate::drill::cell_readable(model, p, cube, &a.coords)
}

fn find(model: &Model, id: &str) -> R<Arc<Annotation>> {
    let p = principal();
    model.annotations().get(id).filter(|a| can_read_annotation(model, &p, a)).cloned().ok_or_else(invalid_id)
}

/// The members of an annotation's cell, in cube dimension order.
fn members(model: &Model, a: &Annotation, opts: &QueryOptions) -> R<Vec<Value>> {
    let cube = model.cube(&a.cube)?;
    let dims = model.cube_dimensions(cube)?;
    let mut out = Vec::with_capacity(dims.len());
    for (d, e) in dims.iter().zip(&a.coords) {
        let h = d
            .default_hierarchy()
            .or_else(|| d.hierarchies().next())
            .map(|h| h.name().to_string())
            .ok_or_else(|| bad_request(format!("dimension '{}' has no hierarchy", d.name())))?;
        out.push(render_entity(model, &Node::Member(Box::new(plain_member(d, &h, *e)), None), opts)?);
    }
    Ok(out)
}

fn expand<'a>(opts: &'a QueryOptions, name: &str) -> Option<&'a QueryOptions> {
    opts.expand.iter().find(|e| e.property.eq_ignore_ascii_case(name)).map(|e| &e.options)
}

fn render(model: &Model, a: &Annotation, opts: &QueryOptions) -> R<Map<String, Value>> {
    for e in &opts.expand {
        if !NAVIGATION.iter().any(|n| n.eq_ignore_ascii_case(&e.property)) {
            return Err(bad_request(format!("'{}' is not a navigation property of 'Annotation'", e.property)));
        }
    }
    let mut m = Map::new();
    m.insert("ID".into(), a.id.clone().into());
    m.insert("Text".into(), a.text.clone().into());
    m.insert("Creator".into(), a.creator.clone().into());
    m.insert("Created".into(), time(a.created_ms).into());
    m.insert("LastUpdatedBy".into(), a.updated_by.clone().map_or(Value::Null, Value::from));
    m.insert("LastUpdated".into(), a.updated_ms.map_or(Value::Null, |t| time(t).into()));
    let selected = |name: &str| match opts.select.as_ref().filter(|s| !s.iter().any(|x| x == "*")) {
        Some(sel) => sel.iter().any(|s| s.eq_ignore_ascii_case(name)),
        None => true,
    };
    let mut out = Map::new();
    if !selected("ID") {
        out.insert("@odata.id".into(), crate::rest::entity("Annotations", &a.id).into());
    }
    out.extend(m.into_iter().filter(|(k, _)| selected(k)));
    if expand(opts, "ApplicationContext").is_some() {
        out.insert("ApplicationContext".into(), json!([]));
    }
    if let Some(inner) = expand(opts, "DimensionalContext") {
        out.insert("DimensionalContext".into(), Value::Array(members(model, a, inner)?));
    }
    if expand(opts, "Attachments").is_some() {
        out.insert("Attachments".into(), json!([]));
    }
    // The properties the client added, by name.
    let mut extra: Vec<&(String, String)> = a.extra.iter().filter(|(k, _)| selected(k)).collect();
    extra.sort_by(|x, y| x.0.cmp(&y.0));
    for (k, v) in extra {
        out.insert(k.clone(), serde_json::from_str(v).unwrap_or(Value::Null));
    }
    Ok(out)
}

/// The select and expand part of a context URL.
fn context(opts: &QueryOptions) -> String {
    let mut items: Vec<String> = Vec::new();
    if let Some(sel) = opts.select.as_ref().filter(|s| !s.iter().any(|x| x == "*")) {
        let mut sel = sel.clone();
        sel.sort_by_key(|s| DECLARED.iter().position(|d| d.eq_ignore_ascii_case(s)).unwrap_or(usize::MAX));
        items.extend(sel);
    }
    let mut expands: Vec<String> = opts
        .expand
        .iter()
        .filter_map(|e| {
            let name = NAVIGATION.iter().find(|n| n.eq_ignore_ascii_case(&e.property))?;
            Some(match e.options.select.as_ref().filter(|s| !s.iter().any(|x| x == "*")) {
                Some(sel) => format!("{name}({})", sel.join(",")),
                None => (*name).to_string(),
            })
        })
        .collect();
    expands.sort();
    items.extend(expands);
    if items.is_empty() {
        String::new()
    } else {
        format!("({})", items.join(","))
    }
}

fn collection(
    model: &Model,
    items: Vec<Arc<Annotation>>,
    opts: &QueryOptions,
    context_url: String,
    count_only: bool,
) -> R<Reply> {
    let mut rendered: Vec<Map<String, Value>> = Vec::with_capacity(items.len());
    let all = QueryOptions { select: None, expand: Vec::new(), ..opts.clone() };
    for a in &items {
        // A filter sees every property, whatever is selected.
        if let Some(f) = &opts.filter {
            let full = render(model, a, &all)?;
            if !crate::filter::evaluate(f, &crate::process::JsonTarget(&full))
                .map_err(|_| bad_request("The request is not valid."))?
            {
                continue;
            }
        }
        rendered.push(render(model, a, opts)?);
    }
    let total = rendered.len();
    if count_only {
        return Ok(Reply::new(200, Body::Text(total.to_string())));
    }
    let values: Vec<Value> = rendered
        .into_iter()
        .skip(opts.skip.unwrap_or(0))
        .take(opts.top.unwrap_or(usize::MAX))
        .map(Value::Object)
        .collect();
    let mut out = Map::new();
    out.insert("@odata.context".into(), context_url.into());
    if opts.count {
        out.insert("@odata.count".into(), total.into());
    }
    out.insert("value".into(), Value::Array(values));
    Ok(Reply::json(200, Value::Object(out)))
}

fn entity(model: &Model, a: &Annotation, opts: &QueryOptions, prefix: &str, status: u16) -> R<Reply> {
    let mut v = Value::Object(render(model, a, opts)?);
    prepend_context(&mut v, format!("{prefix}$metadata#Annotations{}/$entity", context(opts)));
    Ok(Reply::json(status, v))
}

fn parse_body(body: &[u8]) -> R<Map<String, Value>> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(bad_request("Invalid JSON payload")),
    }
}

/// The properties a client added: everything that is not declared, not a
/// navigation property and not a control annotation.
fn extra_properties(body: &Map<String, Value>) -> Vec<(String, String)> {
    body.iter()
        .filter(|(k, _)| !k.contains('@'))
        .filter(|(k, _)| !DECLARED.iter().chain(&NAVIGATION).any(|d| d.eq_ignore_ascii_case(k)))
        .map(|(k, v)| (k.clone(), v.to_string()))
        .collect()
}

/// The cube an annotation's application context names.
fn cube_of(body: &Map<String, Value>) -> Option<String> {
    body.get("ApplicationContext")?.as_array()?.iter().find_map(|entry| {
        let facet = entry.get("Facet@odata.bind")?.as_str()?;
        let segs = crate::rest::bind_path(facet.trim_start_matches('/')).ok()?;
        match segs.as_slice() {
            [Segment { name, key: Some(Key::Single(f)) }]
                if name.eq_ignore_ascii_case("ApplicationContextFacets") && NameKey::new(f) == NameKey::new(FACET) =>
            {
                entry.get("Value")?.as_str().map(String::from)
            }
            _ => None,
        }
    })
}

fn create(db: &mut dyn Backend, body: &[u8]) -> R<Annotation> {
    let body = parse_body(body)?;
    let model = db.model();
    let p = principal();
    let one_per_dimension =
        "Dimensional context for element annotation can only contain one element for one dimension!";
    let cube_name = cube_of(&body).ok_or_else(|| failed(one_per_dimension))?;
    let cube = match model.cube(&cube_name) {
        Ok(c) if p.cube_level(&model, c.name()).can_read() => c.clone(),
        _ => return Err(failed(format!("User does not have access to cube {cube_name}!"))),
    };
    let dims = model.cube_dimensions(&cube)?;
    let binds = body.get("DimensionalContext@odata.bind").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut coords: Vec<Option<saltydb_core::ElementId>> = vec![None; dims.len()];
    for b in &binds {
        let path = b.as_str().ok_or_else(|| bad_request("member bindings must be strings"))?;
        let segs = crate::rest::bind_path(path.trim_start_matches('/'))?;
        let (dim, hier, member) = match segs.as_slice() {
            [Segment { name: d, key: Some(Key::Single(dim)) }, Segment { name: h, key: Some(Key::Single(hier)) }, Segment { name: m, key: Some(Key::Single(member)) }]
                if d.eq_ignore_ascii_case("Dimensions")
                    && h.eq_ignore_ascii_case("Hierarchies")
                    && (m.eq_ignore_ascii_case("Members") || m.eq_ignore_ascii_case("Elements")) =>
            {
                (dim, hier, member)
            }
            _ => return Err(bad_request(format!("invalid member binding '{path}'"))),
        };
        let missing = || Reply::error(404, "278", format!("Member '{member}' does not exist."));
        let at = dims
            .iter()
            .position(|d| NameKey::new(d.name()) == NameKey::new(dim))
            .ok_or_else(|| failed(one_per_dimension))?;
        let d = &dims[at];
        let h = d.hierarchy(hier).ok_or_else(missing)?;
        let e = d.lookup_in(h, member).map_err(|_| missing())?;
        if !p.element_allows(&model, d.name(), e, saltydb_core::security::Level::Read) {
            return Err(missing());
        }
        if coords[at].replace(e).is_some() {
            return Err(failed(one_per_dimension));
        }
    }
    let coords: Vec<saltydb_core::ElementId> = coords
        .into_iter()
        .collect::<Option<_>>()
        .ok_or_else(|| failed("No element specified for at least one of the dimensions in the cube!"))?;
    if !p.admin && p.cell_level(&model, &cube, &coords).is_some_and(|l| !l.can_read()) {
        return Err(Reply::from(saltydb_core::Error::AccessDenied {
            code: "149",
            message: "No access to the cell.".into(),
        }));
    }
    let annotation = Annotation {
        id: new_id(&model),
        cube: cube.name().to_string(),
        coords,
        text: body.get("Text").and_then(Value::as_str).unwrap_or_default().to_string(),
        creator: p.user.clone(),
        created_ms: crate::rest::now_ms(),
        updated_by: None,
        updated_ms: None,
        extra: extra_properties(&body),
    };
    db.execute(vec![Op::SetAnnotation { annotation: annotation.clone() }])?;
    Ok(annotation)
}

fn update(db: &mut dyn Backend, id: &str, body: &[u8]) -> R<Annotation> {
    let body = parse_body(body)?;
    let model = db.model();
    let mut a = (*find(&model, id)?).clone();
    if let Some(text) = body.get("Text") {
        a.text = text.as_str().ok_or_else(|| bad_request("Text must be a string"))?.to_string();
    }
    for (k, v) in extra_properties(&body) {
        match a.extra.iter_mut().find(|(name, _)| *name == k) {
            Some(entry) => entry.1 = v,
            None => a.extra.push((k, v)),
        }
    }
    a.updated_by = Some(principal().user.clone());
    a.updated_ms = Some(crate::rest::now_ms());
    db.execute(vec![Op::SetAnnotation { annotation: a.clone() }])?;
    Ok(a)
}

fn facet_values(model: &Model) -> Vec<Value> {
    let mut cubes: Vec<String> = Vec::new();
    for a in visible(model, None) {
        if !cubes.iter().any(|c| NameKey::new(c) == NameKey::new(&a.cube)) {
            cubes.push(a.cube.clone());
        }
    }
    cubes.sort_by_key(|c| c.to_lowercase());
    cubes.into_iter().map(|c| json!({ "Value": c })).collect()
}

pub fn dispatch(db: &mut dyn Backend, call: &Call<'_>) -> R<Reply> {
    let Call { method, segs, opts, body, prefix, count_only, .. } = *call;
    let model = db.model();
    let key = |i: usize| match segs.get(i).and_then(|s| s.key.as_ref()) {
        Some(Key::Single(k)) => Some(k.as_str()),
        _ => None,
    };
    let name = |i: usize| segs.get(i).map(|s| s.name.to_ascii_lowercase());
    match (name(0).as_deref(), segs.len()) {
        // A cube's annotations.
        (Some("cubes"), 2) => {
            let cube = key(0).ok_or_else(|| bad_request("expected a cube name"))?;
            let cube = match model.cube(cube) {
                Ok(c) if principal().cube_level(&model, c.name()).can_read() => c.clone(),
                _ => return Err(saltydb_core::Error::not_found("Cube", cube.to_string()).into()),
            };
            match (method, segs[1].key.is_some()) {
                ("GET", false) => {
                    let items = visible(&model, Some(cube.name()));
                    collection(
                        &model,
                        items,
                        opts,
                        format!("{prefix}$metadata#Annotations{}", context(opts)),
                        count_only,
                    )
                }
                _ => Err(not_allowed(method, "a cube's annotations")),
            }
        }
        (Some("annotations"), 1) => match (method, key(0)) {
            ("GET", None) => collection(
                &model,
                visible(&model, None),
                opts,
                format!("{prefix}$metadata#Annotations{}", context(opts)),
                count_only,
            ),
            ("POST", None) => {
                let a = create(db, body)?;
                let model = db.model();
                let reply = entity(&model, &a, &QueryOptions::default(), prefix, 201)?;
                Ok(reply.with_header("Location", format!("{prefix}{}", crate::rest::entity("Annotations", &a.id))))
            }
            ("GET", Some(id)) => entity(&model, &*find(&model, id)?, opts, prefix, 200),
            ("PATCH", Some(id)) => {
                let a = update(db, id, body)?;
                entity(&db.model(), &a, &QueryOptions::default(), prefix, 200)
            }
            ("DELETE", Some(id)) => {
                let a = find(&model, id)?;
                db.execute(vec![Op::DeleteAnnotation { id: a.id.clone() }])?;
                Ok(Reply::no_content())
            }
            _ => Err(not_allowed(method, "Annotations")),
        },
        (Some("annotations"), 2) if method == "GET" => {
            let id = key(0).ok_or_else(invalid_id)?;
            let a = find(&model, id)?;
            let (values, nav) = match name(1).as_deref() {
                Some("dimensionalcontext") => (members(&model, &a, opts)?, "DimensionalContext"),
                Some("applicationcontext") => (Vec::new(), "ApplicationContext"),
                Some("attachments") => (Vec::new(), "Attachments"),
                _ => return Err(saltydb_core::Error::not_found("Property", segs[1].name.clone()).into()),
            };
            if count_only {
                return Ok(Reply::new(200, Body::Text(values.len().to_string())));
            }
            let select = match opts.select.as_ref().filter(|s| !s.iter().any(|x| x == "*")) {
                Some(sel) => format!("({})", sel.join(",")),
                None => String::new(),
            };
            Ok(Reply::json(
                200,
                json!({
                    "@odata.context": format!("{prefix}$metadata#{}/{nav}{select}", crate::rest::entity("Annotations", &a.id)),
                    "value": values,
                }),
            ))
        }
        (Some("applicationcontextfacets"), n) if method == "GET" => {
            let facet = match key(0) {
                None => None,
                Some(f) if NameKey::new(f) == NameKey::new(FACET) => Some(FACET),
                Some(f) => return Err(saltydb_core::Error::not_found("ApplicationContextFacet", f.to_string()).into()),
            };
            match (facet, n, name(1).as_deref()) {
                (None, 1, _) => Ok(Reply::json(
                    200,
                    json!({ "@odata.context": format!("{prefix}$metadata#ApplicationContextFacets"), "value": [{ "Name": FACET }] }),
                )),
                (Some(_), 1, _) => {
                    let mut v = json!({ "@odata.context": format!("{prefix}$metadata#ApplicationContextFacets/$entity"), "Name": FACET });
                    if expand(opts, "Values").is_some() {
                        v["@odata.context"] =
                            format!("{prefix}$metadata#ApplicationContextFacets(Values)/$entity").into();
                        v["Values"] = Value::Array(facet_values(&model));
                    }
                    Ok(Reply::json(200, v))
                }
                (Some(_), 2, Some("values")) => {
                    let values = facet_values(&model);
                    if count_only {
                        return Ok(Reply::new(200, Body::Text(values.len().to_string())));
                    }
                    Ok(Reply::json(
                        200,
                        json!({ "@odata.context": format!("{prefix}$metadata#ApplicationContextFacets('%7DCubes')/Values"), "value": values }),
                    ))
                }
                _ => Err(saltydb_core::Error::not_found(
                    "Resource",
                    segs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join("/"),
                )
                .into()),
            }
        }
        _ => Err(not_allowed(method, "this resource")),
    }
}
