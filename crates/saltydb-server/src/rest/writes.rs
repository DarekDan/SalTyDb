//! Writes: the operations of a POST, PATCH or DELETE.

use super::*;

fn element_type(v: &Value) -> R<ElementType> {
    match v.get("Type") {
        None | Some(Value::Null) => Ok(ElementType::Numeric),
        Some(Value::String(s)) => {
            ElementType::parse(s).ok_or_else(|| bad_request(format!("unknown element type '{s}'")))
        }
        Some(Value::Number(n)) => ElementType::parse(&n.to_string()).ok_or_else(|| bad_request("unknown element type")),
        _ => Err(bad_request("element Type must be a string")),
    }
}

fn attribute_kind(v: &Value) -> R<AttributeKind> {
    let s = str_field(v, "Type")?;
    AttributeKind::parse(s).ok_or_else(|| bad_request(format!("unknown attribute type '{s}'")))
}

fn weight(v: &Value) -> R<f64> {
    match v.get("Weight") {
        None | Some(Value::Null) => Ok(1.0),
        Some(w) => w.as_f64().ok_or_else(|| bad_request("Weight must be a number")),
    }
}

fn reject_inline_attributes(v: &Value, what: &str) -> R<()> {
    if v.get("Attributes").is_some() {
        return Err(bad_request(format!(
            "Attribute values cannot be changed in {what}: write them to the element attributes cube."
        )));
    }
    Ok(())
}

/// Ops for a hierarchy body `{Name, Elements, Edges}`.
fn hierarchy_ops(dim: &str, body: &Value, create: bool, ops: &mut Vec<Op>) -> R<String> {
    let name = body.get("Name").and_then(Value::as_str).unwrap_or(dim).to_string();
    if body.get("ElementAttributes").is_some() {
        return Err(bad_request(
            "A hierarchy definition cannot set ElementAttributes: attributes belong to the dimension.",
        ));
    }
    if create {
        ops.push(Op::CreateHierarchy { dimension: dim.into(), name: name.clone() });
    }
    member_ops(dim, &name, body, ops)?;
    Ok(name)
}

/// The elements and edges of a hierarchy's definition, added.
pub(super) fn member_ops(dim: &str, name: &str, body: &Value, ops: &mut Vec<Op>) -> R<()> {
    let name = name.to_string();
    if let Some(elements) = body.get("Elements").and_then(Value::as_array) {
        for e in elements {
            reject_inline_attributes(e, "Element POST")?;
            ops.push(Op::AddElement {
                dimension: dim.into(),
                hierarchy: name.clone(),
                name: str_field(e, "Name")?.into(),
                element_type: element_type(e)?,
            });
        }
    }
    if let Some(edges) = body.get("Edges").and_then(Value::as_array) {
        for e in edges {
            ops.push(Op::AddEdge {
                dimension: dim.into(),
                hierarchy: name.clone(),
                parent: str_field(e, "ParentName")?.into(),
                child: str_field(e, "ComponentName")?.into(),
                weight: weight(e)?,
            });
        }
    }
    Ok(())
}

/// Executes a POST to a collection; returns the created entity's key.
pub(super) fn create(db: &mut dyn Backend, parent: Option<&Node>, coll: &str, body: &Value) -> R<String> {
    let mut ops = Vec::new();
    let created = match (parent, coll) {
        (None, "Dimensions") => {
            let Some(name) = body.get("Name").and_then(Value::as_str) else {
                return Err(bad_request("A dimension needs a Name."));
            };
            // Like the reference server, a dimension posted without its same-named hierarchy has no
            // hierarchy at all until one is created.
            let hierarchies = body.get("Hierarchies").and_then(Value::as_array);
            let has_default = hierarchies.is_some_and(|hs| {
                hs.iter()
                    .any(|h| NameKey::new(h.get("Name").and_then(Value::as_str).unwrap_or(name)) == NameKey::new(name))
            });
            if has_default {
                ops.push(Op::CreateDimension { name: name.to_string() });
            } else {
                ops.push(Op::CreateEmptyDimension { name: name.to_string() });
            }
            if let Some(hs) = hierarchies {
                for h in hs {
                    let hname = h.get("Name").and_then(Value::as_str).unwrap_or(name);
                    let is_default = NameKey::new(hname) == NameKey::new(name);
                    hierarchy_ops(name, h, !is_default, &mut ops)?;
                }
            }
            name.to_string()
        }
        (None, "Cubes") => {
            let name = str_field(body, "Name")?.to_string();
            let binds = body
                .get("Dimensions@odata.bind")
                .and_then(Value::as_array)
                .ok_or_else(|| bad_request("'Dimensions@odata.bind' is required"))?;
            let mut dims = Vec::with_capacity(binds.len());
            for b in binds {
                let s = b.as_str().ok_or_else(|| bad_request("dimension bindings must be strings"))?;
                let segs = bind_path(s)?;
                match segs.as_slice() {
                    [Segment { name, key: Some(Key::Single(d)) }] if name.eq_ignore_ascii_case("Dimensions") => {
                        dims.push(d.clone())
                    }
                    _ => return Err(bad_request(format!("invalid dimension binding '{s}'"))),
                }
            }
            // (The reference server's codes: 14 for fewer than two dimensions, 11 for one
            // named twice.)
            if dims.len() < 2 {
                return Err(Reply::error(400, "14", "a cube needs at least two dimensions"));
            }
            if dims.iter().enumerate().any(|(i, d)| dims[..i].iter().any(|e| NameKey::new(e) == NameKey::new(d))) {
                return Err(Reply::error(400, "11", format!("a dimension is named twice in cube '{name}'")));
            }
            ops.push(Op::CreateCube { name: name.clone(), dimensions: dims });
            name
        }
        (Some(Node::Dimension(d)), "Hierarchies") => hierarchy_ops(d.name(), body, true, &mut ops)?,
        (Some(Node::Hierarchy(d, h)), "Elements") => {
            reject_inline_attributes(body, "Element POST")?;
            let name = str_field(body, "Name")?.to_string();
            if name.is_empty() {
                return Err(Reply::error(400, "248", "An element needs a name."));
            }
            ops.push(Op::AddElement {
                dimension: d.name().into(),
                hierarchy: h.clone(),
                name: name.clone(),
                element_type: element_type(body)?,
            });
            name
        }
        (Some(Node::Hierarchy(d, h)), "Edges") => {
            let (p, c) = (str_field(body, "ParentName")?, str_field(body, "ComponentName")?);
            if let Some(n) = [p, c].into_iter().find(|n| d.lookup(h, n).is_err()) {
                return Err(
                    bad_request(format!("Could not find element \"{n}\". Edge creation failed.")).retried_if_behind()
                );
            }
            ops.push(Op::AddEdge {
                dimension: d.name().into(),
                hierarchy: h.clone(),
                parent: p.into(),
                child: c.into(),
                weight: weight(body)?,
            });
            format!("{p}\u{0}{c}")
        }
        (None, "Users") => {
            let name = str_field(body, "Name")?.to_string();
            // (The bindings are read before the user is made: a request
            // that cannot be read changes nothing.)
            let groups = group_binds(body)?;
            ops.push(Op::CreateUser {
                name: name.clone(),
                friendly_name: body.get("FriendlyName").and_then(Value::as_str).map(String::from),
                password_hash: body
                    .get("Password")
                    .and_then(Value::as_str)
                    .map(|pw| checked_password(db, pw))
                    .transpose()?,
                enabled: body.get("Enabled").and_then(Value::as_bool).unwrap_or(true),
            });
            db.execute(std::mem::take(&mut ops))?;
            if let Some(groups) = groups {
                ops.push(Op::SetUserGroups { user: name.clone(), groups });
            }
            name
        }
        (None, "Groups") => {
            let name = str_field(body, "Name")?.to_string();
            ops.push(Op::CreateGroup { name: name.clone() });
            name
        }
        (Some(Node::Cube(c, _)), "Views") => {
            // (A name that is taken is told before what is wrong with the view.)
            let name = str_field(body, "Name")?.to_string();
            if db
                .model()
                .views(c)
                .iter()
                .any(|v| saltydb_core::NameKey::new(&v.name) == saltydb_core::NameKey::new(&name))
            {
                return Err(Reply::error(409, "278", format!("View '{name}' already exists.")).retried_if_behind());
            }
            let view = parse_view(&db.model(), c, body)?;
            ops.push(Op::CreateView { cube: c.name().into(), view });
            name
        }
        (Some(Node::Cube(c, _)), "PrivateViews") => {
            let view = parse_view(&db.model(), c, body)?;
            let name = view.name.clone();
            let user = principal().user.clone();
            if db.model().private_view(&user, c, &name).is_ok() {
                return Err(Reply::error(409, "278", format!("View '{name}' already exists.")).retried_if_behind());
            }
            ops.push(Op::CreatePrivateView { user, cube: c.name().into(), view });
            name
        }
        (Some(Node::Hierarchy(d, h)), coll @ ("Subsets" | "PrivateSubsets")) => {
            let name = str_field(body, "Name")?.to_string();
            refuse_signs(&name)?;
            let expression = match body.get("Expression") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.trim().is_empty() => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return Err(bad_request("'Expression' must be a string")),
            };
            let mut elements = Vec::new();
            if let Some(binds) = body.get("Elements@odata.bind").and_then(Value::as_array) {
                if expression.is_some() && !binds.is_empty() {
                    return Err(bad_request(
                        "Encountered both a list of Elements and an Expression in Subset definition. Subset creation failed.",
                    ));
                }
                for b in binds {
                    let s = b.as_str().ok_or_else(|| bad_request("element bindings must be strings"))?;
                    let segs = bind_path(s)?;
                    match segs.last() {
                        Some(Segment { name, key: Some(Key::Single(e)) }) if name.eq_ignore_ascii_case("Elements") => {
                            elements.push(e.clone())
                        }
                        _ => return Err(bad_request(format!("invalid element binding '{s}'"))),
                    }
                }
            }
            if coll == "PrivateSubsets" {
                ops.push(Op::CreatePrivateSubset {
                    user: principal().user.clone(),
                    dimension: d.name().into(),
                    hierarchy: hier(d, h).name().into(),
                    name: name.clone(),
                    expression,
                    elements,
                });
            } else {
                ops.push(Op::CreateSubset {
                    dimension: d.name().into(),
                    hierarchy: h.clone(),
                    name: name.clone(),
                    expression,
                    elements,
                });
            }
            name
        }
        (Some(Node::Hierarchy(d, _)), "ElementAttributes") => {
            let name = str_field(body, "Name")?.to_string();
            ops.push(Op::AddAttribute { dimension: d.name().into(), name: name.clone(), kind: attribute_kind(body)? });
            name
        }
        _ => return Err(Reply::error(405, "278", format!("POST not allowed on '{coll}'."))),
    };
    db.execute(ops).map_err(|e| match e {
        // (An edge to what is not an element of a dimension posted is a bad
        // request, as on the reference server, not a missing resource.)
        Error::NotFound { kind: "Element", .. } if parent.is_none() && coll == "Dimensions" => {
            bad_request(e.to_string()).retried_if_behind()
        }
        e => Reply::from(e),
    })?;
    Ok(created)
}

/// A value with its context, reduced to the selected properties.
pub(super) fn selected_value(context: String, all: Value, opts: &QueryOptions) -> Value {
    let mut out = Map::new();
    out.insert("@odata.context".into(), context.into());
    let select = opts.select.as_ref().filter(|s| !s.iter().any(|x| x == "*"));
    for (k, v) in all.as_object().into_iter().flatten() {
        if select.is_none_or(|s| s.iter().any(|x| x.eq_ignore_ascii_case(k))) {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

/// The operations that copy a hierarchy's elements and edges into another.
pub(super) fn copy_hierarchy_ops(
    d: &Dimension,
    h: &saltydb_core::Hierarchy,
    dimension: &str,
    target: &str,
    ops: &mut Vec<Op>,
) {
    for id in h.members() {
        ops.push(Op::AddElement {
            dimension: dimension.into(),
            hierarchy: target.into(),
            name: d.element_name(id).into(),
            element_type: d.element_type(id),
        });
    }
    for e in h.edges() {
        ops.push(Op::AddEdge {
            dimension: dimension.into(),
            hierarchy: target.into(),
            parent: d.element_name(e.parent).into(),
            child: d.element_name(e.child).into(),
            weight: e.weight,
        });
    }
}

/// A binding's path as written, or percent-decoded when it is written so
/// (`Dimensions('Sales%20Measure')`: the reference server decodes it; a
/// `%` that does not decode is taken as it stands).
pub(super) fn bind_text(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains('%') {
        if let Ok(d) = crate::odata::percent_decode(s, false) {
            return std::borrow::Cow::Owned(d);
        }
    }
    std::borrow::Cow::Borrowed(s)
}

/// The path of a binding (`Dimensions('Sales%20Measure')` or written
/// plainly), decoded as the reference server decodes it, then parsed.
/// Every `...@odata.bind` is read through this: cube creation read its
/// dimensions undecoded and took `Sales%20Measure` for the name.
pub(crate) fn bind_path(s: &str) -> R<Vec<Segment>> {
    parse_path(&bind_text(s)).map_err(|e| bad_request(e.to_string()))
}

/// The element named by a binding (`.../Elements('e')`).
pub(super) fn bound_element(b: &Value) -> R<String> {
    let s = b.as_str().ok_or_else(|| bad_request("element bindings must be strings"))?;
    let decoded = bind_text(s);
    let s: &str = &decoded;
    let segs = parse_path(s).map_err(|e| bad_request(e.to_string()))?;
    match segs.last() {
        Some(Segment { name, key: Some(Key::Single(e)) }) if name.eq_ignore_ascii_case("Elements") => Ok(e.clone()),
        _ => Err(bad_request(format!("invalid element binding '{s}'"))),
    }
}

/// `"Groups@odata.bind": ["Groups('G1')", ...]` -> group names.
fn group_binds(body: &Value) -> R<Option<Vec<String>>> {
    let Some(binds) = body.get("Groups@odata.bind").and_then(Value::as_array) else { return Ok(None) };
    let mut out = Vec::new();
    for b in binds {
        let s = b.as_str().ok_or_else(|| bad_request("group bindings must be strings"))?;
        let segs = bind_path(s)?;
        match segs.last() {
            Some(Segment { name, key: Some(Key::Single(g)) }) if name.eq_ignore_ascii_case("Groups") => {
                out.push(g.clone())
            }
            _ => return Err(bad_request(format!("invalid group binding '{s}'"))),
        }
    }
    Ok(Some(out))
}

/// `tm1.NativeView` / `ibm.tm1.api.v1.MDXView` path segments (type casts).
pub(super) fn view_type_cast(seg: &str) -> Option<&'static str> {
    match crate::compat::unqualify(seg)?.as_str() {
        "nativeview" => Some("NativeView"),
        "mdxview" => Some("MDXView"),
        _ => None,
    }
}

pub(super) fn axis_name(s: &str) -> Option<&'static str> {
    ["Columns", "Rows", "Titles"].into_iter().find(|a| a.eq_ignore_ascii_case(s))
}

/// One `$expand` path into a native view's axes, e.g. `Columns/Subset`.
pub(super) struct AxisExpand {
    pub(super) axis: &'static str,
    /// `Subset` or (titles) `Selected`.
    pub(super) nav: &'static str,
    pub(super) options: QueryOptions,
    /// Written with the `tm1.NativeView/` type cast.
    pub(super) typed: bool,
}

/// Splits a view's `$expand` into axis paths and the remaining items.
pub(super) fn view_axis_expands(opts: &QueryOptions) -> R<(Vec<AxisExpand>, QueryOptions)> {
    let mut axes = Vec::new();
    let mut rest = Vec::new();
    for item in &opts.expand {
        let mut path = item.property.as_str();
        let mut typed = false;
        if let Some((head, tail)) = path.split_once('/') {
            if view_type_cast(head) == Some("NativeView") {
                path = tail;
                typed = true;
            }
        }
        let mut parts = path.split('/');
        let first = parts.next().unwrap_or_default();
        let Some(axis) = axis_name(first) else {
            rest.push(item.clone());
            continue;
        };
        let nav = match parts.next() {
            None => return Err(bad_request(
                "Syntax error for $expand query option: Expecting '/' after property of complex type in expand path.",
            )),
            Some(n) if n.eq_ignore_ascii_case("Subset") => "Subset",
            Some(n) if n.eq_ignore_ascii_case("Selected") && axis == "Titles" => "Selected",
            Some(n) => return Err(bad_request(format!("'{n}' is not a navigation property of '{axis}'"))),
        };
        // `.../Subset/$ref`: the subset's id alone.
        let mut options = item.options.clone();
        match parts.next() {
            None => {}
            Some("$ref") if parts.next().is_none() => options.select = Some(vec!["$ref".into()]),
            Some(_) => return Err(bad_request(format!("invalid expand path '{}'", item.property))),
        }
        axes.push(AxisExpand { axis, nav, options, typed });
    }
    Ok((axes, QueryOptions { expand: rest, ..opts.clone() }))
}

/// Whether an expansion asks for the entity's id alone (`/$ref`).
pub(super) fn is_reference(opts: &QueryOptions) -> bool {
    opts.select.as_ref().is_some_and(|s| s.len() == 1 && s[0] == "$ref")
}

/// Options without type-cast axis expansions (for MDX views in a list).
pub(super) fn without_typed_axes(opts: &QueryOptions) -> QueryOptions {
    let mut o = opts.clone();
    o.expand.retain(|item| {
        !item.property.split_once('/').is_some_and(|(head, _)| view_type_cast(head) == Some("NativeView"))
    });
    o
}

/// The subset of one native view axis entry.
fn axis_subset_node(
    model: &Model,
    cube: &Cube,
    view: &saltydb_core::view::View,
    entry: &saltydb_core::view::ViewAxis,
) -> R<Node> {
    use saltydb_core::dimension::Subset;
    use saltydb_core::view::SubsetRef;
    let d = model.dimension(&entry.dimension)?.clone();
    let h = d
        .hierarchy(&entry.hierarchy)
        .map(|h| h.name().to_string())
        .ok_or_else(|| Reply::from(Error::not_found("Hierarchy", entry.hierarchy.clone())))?;
    let unnamed = |expression: Option<String>, elements: Vec<String>| {
        let owner = SubsetOwner::View(cube.name().to_string(), view.name.clone());
        Node::Subset(d.clone(), h.clone(), Arc::new(Subset { name: String::new(), expression, elements }), owner)
    };
    Ok(match &entry.subset {
        SubsetRef::Named(name) => match hier(&d, &h).subset(name) {
            Some(s) => Node::Subset(d.clone(), h.clone(), Arc::new(s.clone()), SubsetOwner::Public),
            None => unnamed(None, Vec::new()),
        },
        SubsetRef::Elements(e) => unnamed(None, e.clone()),
        SubsetRef::Expression(x) => unnamed(Some(x.clone()), Vec::new()),
    })
}

/// A native view axis rendered as `ViewAxisSelection` / `ViewTitle` values.
pub(super) fn axis_entries(
    model: &Model,
    cube: &Cube,
    view: &saltydb_core::view::View,
    n: &saltydb_core::view::NativeView,
    axis: &str,
    navs: &[&AxisExpand],
) -> R<Vec<Value>> {
    let entries: Vec<(&saltydb_core::view::ViewAxis, Option<&String>)> = match axis {
        "Columns" => n.columns.iter().map(|a| (a, None)).collect(),
        "Rows" => n.rows.iter().map(|a| (a, None)).collect(),
        _ => n.titles.iter().map(|t| (&t.axis, t.selected.as_ref())).collect(),
    };
    let mut out = Vec::with_capacity(entries.len());
    for (entry, selected) in entries {
        let subset = axis_subset_node(model, cube, view, entry)?;
        let mut m = Map::new();
        for nav in ["Subset", "Selected"] {
            for a in navs.iter().filter(|a| a.nav == nav) {
                let v = if is_reference(&a.options) && nav == "Subset" {
                    json!({ "@odata.id": subset.odata_id().map(|(_, id)| id).unwrap_or_default() })
                } else if nav == "Subset" {
                    render_entity(model, &subset, &a.options)?
                } else {
                    let Node::Subset(d, h, ..) = &subset else { unreachable!() };
                    // (The one selected while the subset has it, else the
                    // first: where the view is run.)
                    let selected = selected.and_then(|name| d.lookup_in(hier(d, h), name).ok());
                    let listed = match entry.is_all() && selected.is_some() {
                        true => None,
                        false => subset.nav(model, "Elements"),
                    };
                    let there: Vec<_> = match listed {
                        Some(Nav::Many(items)) => items
                            .into_iter()
                            .filter_map(|e| match e {
                                Node::Element(_, _, id) => Some(id),
                                _ => None,
                            })
                            .collect(),
                        _ => Vec::new(),
                    };
                    let id =
                        selected.filter(|s| entry.is_all() || there.contains(s)).or_else(|| there.first().copied());
                    match id {
                        Some(id) => render_entity(model, &Node::Element(d.clone(), h.as_str().into(), id), &a.options)?,
                        None => Value::Null,
                    }
                };
                m.insert(nav.into(), v);
            }
        }
        out.push(Value::Object(m));
    }
    Ok(out)
}

/// Parses a reference server view definition (MDXView or NativeView).
fn parse_view(model: &Model, cube: &Cube, body: &Value) -> R<saltydb_core::view::View> {
    use saltydb_core::view::{NativeView, Placed, View, ViewKind};
    let name = str_field(body, "Name")?.to_string();
    let ty = body.get("@odata.type").and_then(Value::as_str).unwrap_or("");
    if ty.ends_with("MDXView") || (ty.is_empty() && body.get("MDX").is_some()) {
        let mdx = str_field(body, "MDX")?.to_string();
        check_view_query(cube, &mdx, "92", "Failed to initialize View by Expression.")?;
        return Ok(View { name, kind: ViewKind::Mdx { mdx } });
    }
    if !ty.ends_with("NativeView") && !ty.is_empty() {
        return Err(bad_request(format!("unknown view type '{ty}'")));
    }
    let parts = parse_native_parts(model, cube, body)?;
    let native = NativeView {
        columns: parts.columns.unwrap_or_default(),
        rows: parts.rows.unwrap_or_default(),
        titles: parts.titles.unwrap_or_default(),
        suppress_empty_columns: body.get("SuppressEmptyColumns").and_then(Value::as_bool).unwrap_or(false),
        suppress_empty_rows: body.get("SuppressEmptyRows").and_then(Value::as_bool).unwrap_or(false),
        format_string: body.get("FormatString").and_then(Value::as_str).unwrap_or("").to_string(),
        extract: Default::default(),
    };
    let refused = |code| {
        Err(Reply::error(
            400,
            code,
            "Every dimension of the cube must be on an axis of the view: rows, columns or titles.",
        ))
    };
    // (What is not there is told first, as on the reference server.)
    native.check(model, cube)?;
    match native.placed(cube) {
        Placed::Once => Ok(View { name, kind: ViewKind::Native(native) }),
        Placed::NotAll => refused("278"),
        Placed::Twice => refused("190"),
    }
}

/// The axes a native view's definition gives (`None`: not given).
struct NativeParts {
    columns: Option<Vec<saltydb_core::view::ViewAxis>>,
    rows: Option<Vec<saltydb_core::view::ViewAxis>>,
    titles: Option<Vec<saltydb_core::view::ViewTitle>>,
}

fn parse_native_parts(model: &Model, cube: &Cube, body: &Value) -> R<NativeParts> {
    use saltydb_core::view::{SubsetRef, ViewAxis, ViewTitle};
    let _ = (model, cube);
    let last_key = |path: &str, what: &str| -> R<(String, String, Option<String>)> {
        let segs = bind_path(path)?;
        let mut d = None;
        let mut h = None;
        let mut last = None;
        for s in &segs {
            if let Some(Key::Single(k)) = &s.key {
                match s.name.to_ascii_lowercase().as_str() {
                    "dimensions" => d = Some(k.clone()),
                    "hierarchies" => h = Some(k.clone()),
                    _ => last = Some(k.clone()),
                }
            }
        }
        match (d, h) {
            (Some(d), Some(h)) => Ok((d, h, last)),
            _ => Err(bad_request(format!("invalid {what} binding '{path}'"))),
        }
    };
    let axis = |entry: &Value| -> R<ViewAxis> {
        if let Some(path) = entry.get("Subset@odata.bind").and_then(Value::as_str) {
            let (d, h, s) = last_key(path, "subset")?;
            return Ok(ViewAxis {
                dimension: d,
                hierarchy: h,
                subset: SubsetRef::Named(s.ok_or_else(|| bad_request("subset name missing"))?),
            });
        }
        let sub = entry.get("Subset").ok_or_else(|| bad_request("each view axis needs a Subset"))?;
        let hpath = sub
            .get("Hierarchy@odata.bind")
            .and_then(Value::as_str)
            .ok_or_else(|| bad_request("'Hierarchy@odata.bind' is required"))?;
        let (d, h, _) = last_key(hpath, "hierarchy")?;
        let subset = if let Some(expr) = sub.get("Expression").and_then(Value::as_str).filter(|e| !e.trim().is_empty())
        {
            SubsetRef::Expression(expr.to_string())
        } else {
            let mut es = Vec::new();
            for e in sub.get("Elements@odata.bind").and_then(Value::as_array).into_iter().flatten() {
                let (_, _, name) = last_key(e.as_str().unwrap_or_default(), "element")?;
                es.push(name.ok_or_else(|| bad_request("element name missing"))?);
            }
            SubsetRef::Elements(es)
        };
        Ok(ViewAxis { dimension: d, hierarchy: h, subset })
    };
    let list = |k: &str| -> R<Option<Vec<ViewAxis>>> {
        body.get(k).and_then(Value::as_array).map(|a| a.iter().map(&axis).collect()).transpose()
    };
    let titles = match body.get("Titles").and_then(Value::as_array) {
        None => None,
        Some(given) => {
            let mut titles = Vec::new();
            for t in given {
                let selected = match t.get("Selected@odata.bind").and_then(Value::as_str) {
                    Some(p) => last_key(p, "element")?.2,
                    None => None,
                };
                titles.push(ViewTitle { axis: axis(t)?, selected });
            }
            Some(titles)
        }
    };
    Ok(NativeParts { columns: list("Columns")?, rows: list("Rows")?, titles })
}

/// Refuses a view's query that cannot be read or is of another cube. (What
/// it names may be missing: it is looked up when the view is run.)
fn check_view_query(cube: &Cube, mdx: &str, code: &str, what: &str) -> R<()> {
    let query = saltydb_core::mdx::parse_query(mdx).map_err(|e| Reply::error(400, code, format!("{what} {e}")))?;
    // (`FROM [database].[cube]` is a cube of another database.)
    if query.cube.database.is_none()
        && saltydb_core::NameKey::new(cube.name()) != saltydb_core::NameKey::new(&query.cube.cube)
    {
        return Err(Reply::error(400, code, format!("{what} Cube incorrectly referenced.")));
    }
    Ok(())
}

pub(super) fn delete_op(node: &Node) -> R<Op> {
    Ok(match node {
        Node::Dimension(d) => Op::DeleteDimension { name: d.name().into() },
        Node::Hierarchy(d, h) => Op::DeleteHierarchy { dimension: d.name().into(), name: h.clone() },
        Node::Element(d, h, id) => {
            Op::DeleteElement { dimension: d.name().into(), hierarchy: h.to_string(), name: d.element_name(*id).into() }
        }
        Node::Edge(d, h, e) => Op::DeleteEdge {
            dimension: d.name().into(),
            hierarchy: h.clone(),
            parent: d.element_name(e.parent).into(),
            child: d.element_name(e.child).into(),
        },
        Node::ElementAttribute(d, _, a) => Op::DeleteAttribute { dimension: d.name().into(), name: a.clone() },
        Node::Subset(d, h, s, SubsetOwner::Private) => Op::DeletePrivateSubset {
            user: principal().user.clone(),
            dimension: d.name().into(),
            hierarchy: hier(d, h).name().into(),
            name: s.name.clone(),
        },
        Node::Subset(d, h, s, SubsetOwner::Public) => {
            Op::DeleteSubset { dimension: d.name().into(), hierarchy: h.clone(), name: s.name.clone() }
        }
        Node::View(c, v, true) => {
            Op::DeletePrivateView { user: principal().user.clone(), cube: c.name().into(), name: v.name.clone() }
        }
        Node::View(c, v, false) => Op::DeleteView { cube: c.name().into(), name: v.name.clone() },
        Node::User(u, _) => Op::DeleteUser { name: u.name.clone() },
        Node::Group(g) => Op::DeleteGroup { name: g.clone() },
        Node::Cube(c, _) => Op::DeleteCube { name: c.name().into() },
        _ => return Err(Reply::error(405, "278", "This resource does not take DELETE requests.")),
    })
}

/// `PATCH Hierarchies('h')`, as on the reference server: `Elements` replaces
/// the element set (types included) and `Edges` the edges; when only
/// `Elements` is given, the hierarchy keeps no edges.
fn hierarchy_patch(d: &Dimension, h: &str, body: &Value) -> R<Vec<Op>> {
    let obj = body.as_object().ok_or_else(|| bad_request("expected a JSON object"))?;
    for (k, v) in obj {
        match k.as_str() {
            "Elements" | "Edges" | "@odata.etag" | "@odata.context" => {}
            "Name" if v.as_str().is_some_and(|n| NameKey::new(n) == NameKey::new(h)) => {}
            other => return Err(bad_request(format!("Hierarchy PATCH does not support '{other}'"))),
        }
    }
    let hier = d.hierarchy(h).ok_or_else(|| Reply::from(Error::not_found("Hierarchy", h.to_string())))?;
    let hname = hier.name().to_string();
    let dim = d.name().to_string();
    let existing: Vec<(String, ElementType)> =
        hier.members().map(|id| (d.element_name(id).to_string(), d.element_type(id))).collect();
    let elements = match obj.get("Elements") {
        None => None,
        Some(list) => {
            let list = list.as_array().ok_or_else(|| bad_request("'Elements' must be an array"))?;
            let mut out: Vec<(String, ElementType)> = Vec::with_capacity(list.len());
            for e in list {
                let name =
                    e.get("Name").and_then(Value::as_str).ok_or_else(|| bad_request("an element needs a 'Name'"))?;
                let t = element_type(e)?;
                out.push((name.to_string(), t));
            }
            Some(out)
        }
    };
    let edges = match obj.get("Edges") {
        None if elements.is_some() => Some(Vec::new()),
        None => None,
        Some(list) => {
            let list = list.as_array().ok_or_else(|| bad_request("'Edges' must be an array"))?;
            let mut out = Vec::with_capacity(list.len());
            for e in list {
                let p = e.get("ParentName").and_then(Value::as_str).unwrap_or_default().to_string();
                let c = e.get("ComponentName").and_then(Value::as_str).unwrap_or_default().to_string();
                let w = match e.get("Weight") {
                    Some(v) => v.as_f64().ok_or_else(|| bad_request("'Weight' must be a number"))?,
                    None => 1.0,
                };
                out.push((p, c, w));
            }
            Some(out)
        }
    };
    // (A set: an edge per element of a large hierarchy, each looked up.)
    let names: std::collections::HashSet<NameKey> =
        elements.as_ref().unwrap_or(&existing).iter().map(|(e, _)| NameKey::new(e)).collect();
    let known = |n: &str| names.contains(&NameKey::new(n));
    let mut ops = Vec::new();
    if let Some(edges) = &edges {
        for (p, c, _) in edges {
            for n in [p, c] {
                if !known(n) {
                    return Err(bad_request(format!("Could not find element \"{n}\". Edge creation failed."))
                        .retried_if_behind());
                }
            }
        }
        for id in hier.members() {
            for (child, _) in hier.children(id) {
                ops.push(Op::DeleteEdge {
                    dimension: dim.clone(),
                    hierarchy: hname.clone(),
                    parent: d.element_name(id).to_string(),
                    child: d.element_name(*child).to_string(),
                });
            }
        }
    }
    if let Some(list) = &elements {
        let typed = |l: &[(String, ElementType)]| -> std::collections::HashMap<NameKey, ElementType> {
            l.iter().map(|(n, t)| (NameKey::new(n), *t)).collect()
        };
        let (wanted, had) = (typed(list), typed(&existing));
        for (name, t) in &existing {
            let keep = wanted.get(&NameKey::new(name)) == Some(t);
            if !keep {
                ops.push(Op::DeleteElement { dimension: dim.clone(), hierarchy: hname.clone(), name: name.clone() });
            }
        }
        for (name, t) in list {
            let kept = had.get(&NameKey::new(name)) == Some(t);
            if !kept {
                ops.push(Op::AddElement {
                    dimension: dim.clone(),
                    hierarchy: hname.clone(),
                    name: name.clone(),
                    element_type: *t,
                });
            }
        }
    }
    if let Some(list) = &elements {
        let names: Vec<String> = list.iter().map(|(n, _)| n.clone()).collect();
        ops.push(Op::ReorderElements { dimension: dim.clone(), hierarchy: hname.clone(), names });
    }
    for (parent, child, weight) in edges.into_iter().flatten() {
        ops.push(Op::AddEdge { dimension: dim.clone(), hierarchy: hname.clone(), parent, child, weight });
    }
    Ok(ops)
}

pub(super) fn patch_ops(model: &Model, node: &Node, body: &Value) -> R<Vec<Op>> {
    match node {
        Node::Element(..) => {
            if body.get("Attributes").is_some() {
                return Err(bad_request("Attribute values cannot be changed in an element PATCH: write them to the element attributes cube."));
            }
            Err(bad_request("Element PATCH is not supported for the given properties."))
        }
        Node::User(u, _) => {
            let mut ops = vec![Op::UpdateUser {
                name: u.name.clone(),
                friendly_name: body.get("FriendlyName").and_then(Value::as_str).map(String::from),
                password_hash: body.get("Password").and_then(Value::as_str).map(crate::auth::hash_password),
                enabled: body.get("Enabled").and_then(Value::as_bool),
            }];
            if let Some(groups) = group_binds(body)? {
                ops.push(Op::SetUserGroups { user: u.name.clone(), groups });
            }
            Ok(ops)
        }
        Node::Cube(c, _) => {
            let obj = body.as_object().ok_or_else(|| bad_request("expected a JSON object"))?;
            let mut ops = Vec::new();
            for (k, v) in obj {
                match k.as_str() {
                    "Rules" => ops.push(Op::SetRules {
                        cube: c.name().into(),
                        rules: match v {
                            Value::Null => None,
                            Value::String(s) => Some(s.clone()),
                            _ => return Err(bad_request("'Rules' must be a string")),
                        },
                    }),
                    "DrillthroughRules" => {
                        let text = match v {
                            Value::Null => None,
                            Value::String(s) => Some(s.clone()),
                            _ => return Err(bad_request("'DrillthroughRules' must be a string")),
                        };
                        ops.extend(saltydb_core::drill::set_rules_ops(model, c.name(), text)?);
                    }
                    "Name" if v.as_str() == Some(c.name()) => {}
                    "@odata.etag" | "@odata.context" => {}
                    other => return Err(bad_request(format!("Cube PATCH does not support '{other}'"))),
                }
            }
            Ok(ops)
        }
        Node::Hierarchy(d, h) => hierarchy_patch(d, h, body),
        // As on the reference server, bound elements are added to the
        // subset's elements; an expression replaces the definition.
        Node::Subset(d, h, sub, owner @ (SubsetOwner::Public | SubsetOwner::Private)) => {
            let mut expression = sub.expression.clone();
            let mut elements = sub.elements.clone();
            // Elements bound to a static subset, its expression untouched:
            // appended to the subset as the catalog holds it when the change
            // lands. (The whole list made here, from this node's copy, put
            // back what others added meanwhile.)
            let appends = sub.expression.is_none() && body.get("Expression").is_none();
            let mut added = Vec::new();
            for (k, v) in body.as_object().into_iter().flatten() {
                match k.as_str() {
                    "Expression" => match v {
                        Value::Null => expression = None,
                        Value::String(t) if t.trim().is_empty() => expression = None,
                        Value::String(t) => {
                            expression = Some(t.clone());
                            elements.clear();
                        }
                        _ => return Err(bad_request("'Expression' must be a string")),
                    },
                    "Elements@odata.bind" => {
                        // (What a dynamic subset holds now stays, in a
                        // static one.)
                        if let Some(set) =
                            expression.take().filter(|_| !body.get("Expression").is_some_and(Value::is_string))
                        {
                            let opts = saltydb_core::mdx::MdxOptions::default();
                            let axis = saltydb_core::mdx::execute_set(model, &set, opts, &saltydb_core::mdx::AllowAll)?;
                            elements =
                                axis.tuples.iter().filter_map(|t| t.first().map(|m| m.name.to_string())).collect();
                        }
                        for b in v.as_array().into_iter().flatten() {
                            added.push(bound_element(b)?);
                        }
                        elements.extend(added.iter().cloned());
                    }
                    "Name" if v.as_str().is_some_and(|n| n.eq_ignore_ascii_case(&sub.name)) => {}
                    "@odata.etag" | "@odata.context" | "Alias" | "Hierarchy@odata.bind" => {}
                    other => return Err(bad_request(format!("Subset PATCH does not support '{other}'"))),
                }
            }
            let (dimension, hierarchy, name) = (d.name().to_string(), hier(d, h).name().to_string(), sub.name.clone());
            // (With nothing bound, too: the same checks, and nothing made
            // again from this node's copy.)
            if appends {
                return Ok(match owner {
                    SubsetOwner::Private => vec![Op::AddPrivateSubsetElements {
                        user: principal().user.clone(),
                        dimension,
                        hierarchy,
                        name,
                        elements: added,
                    }],
                    _ => vec![Op::AddSubsetElements { dimension, hierarchy, name, elements: added }],
                });
            }
            Ok(match owner {
                SubsetOwner::Private => {
                    let user = principal().user.clone();
                    vec![
                        Op::DeletePrivateSubset {
                            user: user.clone(),
                            dimension: dimension.clone(),
                            hierarchy: hierarchy.clone(),
                            name: name.clone(),
                        },
                        Op::CreatePrivateSubset { user, dimension, hierarchy, name, expression, elements },
                    ]
                }
                _ => vec![
                    Op::DeleteSubset { dimension: dimension.clone(), hierarchy: hierarchy.clone(), name: name.clone() },
                    Op::CreateSubset { dimension, hierarchy, name, expression, elements },
                ],
            })
        }
        Node::Edge(d, h, e) => Ok(vec![Op::UpdateEdge {
            dimension: d.name().into(),
            hierarchy: h.clone(),
            parent: d.element_name(e.parent).into(),
            child: d.element_name(e.child).into(),
            weight: weight(body)?,
        }]),
        Node::View(c, v, private) => {
            let mut view = (**v).clone();
            if let saltydb_core::view::ViewKind::Native(n) = &mut view.kind {
                // What is given replaces what the view had; the rest is kept
                // (and what a native view does not have is passed over).
                let parsed = parse_native_parts(model, c, body)?;
                // (A dimension put on an axis given leaves the axes not given.)
                let moved: Vec<saltydb_core::NameKey> = [&parsed.columns, &parsed.rows]
                    .into_iter()
                    .flatten()
                    .flatten()
                    .chain(parsed.titles.iter().flatten().map(|t| &t.axis))
                    .map(|a| saltydb_core::NameKey::new(&a.dimension))
                    .collect();
                let stays =
                    |a: &saltydb_core::view::ViewAxis| !moved.contains(&saltydb_core::NameKey::new(&a.dimension));
                n.columns.retain(stays);
                n.rows.retain(stays);
                n.titles.retain(|t| stays(&t.axis));
                if let Some(columns) = parsed.columns {
                    n.columns = columns;
                }
                if let Some(rows) = parsed.rows {
                    n.rows = rows;
                }
                if let Some(titles) = parsed.titles {
                    n.titles = titles;
                }
                if let Some(b) = body.get("SuppressEmptyColumns").and_then(Value::as_bool) {
                    n.suppress_empty_columns = b;
                }
                if let Some(b) = body.get("SuppressEmptyRows").and_then(Value::as_bool) {
                    n.suppress_empty_rows = b;
                }
                if let Some(f) = body.get("FormatString").and_then(Value::as_str) {
                    n.format_string = f.to_string();
                }
                if n.columns.is_empty() && n.rows.is_empty() && n.titles.is_empty()
                    || ["Columns", "Rows"]
                        .iter()
                        .any(|k| body.get(k).and_then(Value::as_array).is_some_and(Vec::is_empty))
                {
                    return Err(Reply::error(
                        400,
                        "94",
                        format!("Failed to register object '{}' with parent object '{}'", v.name, c.name()),
                    ));
                }
                n.check(model, c)?;
                return Ok(vec![if *private {
                    Op::CreatePrivateView { user: principal().user.clone(), cube: c.name().into(), view }
                } else {
                    Op::CreateView { cube: c.name().into(), view }
                }]);
            }
            for (k, val) in body.as_object().into_iter().flatten() {
                match k.as_str() {
                    "MDX" => {
                        let text = val.as_str().ok_or_else(|| bad_request("'MDX' must be a string"))?;
                        check_view_query(c, text, "248", "Error setting MDX View expression.")?;
                        view.kind = saltydb_core::view::ViewKind::Mdx { mdx: text.to_string() };
                    }
                    "@odata.type" | "Name" if val.as_str().is_some() => {}
                    other => return Err(bad_request(format!("View PATCH does not support '{other}'"))),
                }
            }
            Ok(vec![if *private {
                Op::CreatePrivateView { user: principal().user.clone(), cube: c.name().into(), view }
            } else {
                Op::CreateView { cube: c.name().into(), view }
            }])
        }
        _ => Err(Reply::error(405, "278", "This resource does not take PATCH requests.")),
    }
}

/// A subset's or a process's name with a quote or a slash is refused, as on
/// the reference server (code 54).
pub(crate) fn refuse_signs(name: &str) -> R<()> {
    if name.contains(['\'', '/', '\\']) {
        return Err(Reply::error(400, "54", "The name is not valid."));
    }
    Ok(())
}
