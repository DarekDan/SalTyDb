//! Rendering entities and collections: `$select`, `$expand`, `$filter`, streamed lists.

use super::*;

/// Navigation properties of an entity type, in metadata order (from the
/// service's schema: what `$metadata` declares is what is expanded).
pub(super) fn nav_props_for(t: &str) -> &'static [&'static str] {
    crate::schema::navigation_names(t)
}

/// Entity type reached through a navigation property.
fn nav_target_type(t: &str, prop: &str) -> &'static str {
    crate::schema::navigation_node(t, prop)
}

pub(super) fn expand_items(node: &Node, opts: &QueryOptions) -> R<Vec<(&'static str, QueryOptions)>> {
    expand_items_for(node.type_name(), opts)
}

/// Expand items with `*` resolved to every navigation property, in
/// metadata order.
fn expand_items_for(t: &str, opts: &QueryOptions) -> R<Vec<(&'static str, QueryOptions)>> {
    let props = nav_props_for(t);
    let mut out: Vec<(&'static str, QueryOptions)> = Vec::new();
    for item in &opts.expand {
        if item.property == "*" {
            for p in props {
                out.push((p, item.options.clone()));
            }
            continue;
        }
        // (`Components/$count`: the number of them alone.)
        let (property, count_only) = match item.property.strip_suffix("/$count") {
            Some(p) => (p, true),
            None => (item.property.as_str(), false),
        };
        let canonical = props
            .iter()
            .find(|p| p.eq_ignore_ascii_case(property))
            .ok_or_else(|| bad_request(format!("'{}' is not a navigation property of type '{t}'", item.property)))?;
        let mut options = item.options.clone();
        options.count_only = count_only;
        out.push((canonical, options));
    }
    out.sort_by_key(|(p, _)| props.iter().position(|o| o == p));
    // A property expanded twice: the options add up.
    let mut merged: Vec<(&'static str, QueryOptions)> = Vec::new();
    for (p, o) in out {
        match merged.last_mut() {
            Some((q, prev)) if *q == p => {
                if let (Some(a), Some(b)) = (&mut prev.select, o.select) {
                    a.extend(b);
                }
                prev.expand.extend(o.expand);
                prev.filter = prev.filter.take().or(o.filter);
                prev.top = prev.top.or(o.top);
                prev.skip = prev.skip.or(o.skip);
                prev.count |= o.count;
            }
            _ => merged.push((p, o)),
        }
    }
    Ok(merged)
}

/// Whether the expansions asked for of a `t` can be written without one of
/// them failing half way: they name what there is, and none filters or
/// orders what it expands (a filter or an order is worked out item by item
/// and may refuse the request). A response written as it is sent has to be
/// known good before its first byte: one that is not is made whole first,
/// and refused whole.
pub(super) fn expansions_settled(t: &str, opts: &QueryOptions) -> bool {
    let Ok(items) = expand_items_for(t, opts) else { return false };
    items.iter().all(|(prop, nested)| {
        nested.filter.is_none() && nested.orderby.is_empty() && expansions_settled(nav_target_type(t, prop), nested)
    })
}

/// Whether a contained collection carries `@odata.count`: on `$count=true`,
/// and (like the reference server) whenever `$orderby` is used.
pub(super) fn wants_count(opts: &QueryOptions) -> bool {
    opts.count || !opts.orderby.is_empty()
}

/// Top-level entity sets only get `@odata.count` on `$count=true`.
pub(super) fn wants_root_count(opts: &QueryOptions) -> bool {
    opts.count
}

pub(crate) fn render_entity(model: &Model, node: &Node, opts: &QueryOptions) -> R<Value> {
    if let Node::View(c, v, _) = node {
        let (axes, rest) = view_axis_expands(opts)?;
        if !axes.is_empty() {
            let saltydb_core::view::ViewKind::Native(n) = &v.kind else {
                return Err(bad_request("Expand path refers to properties of type 'NativeView'."));
            };
            let mut out = render_entity(model, node, &rest)?;
            if let Value::Object(m) = &mut out {
                for axis in ["Columns", "Rows", "Titles"] {
                    let navs: Vec<&AxisExpand> = axes.iter().filter(|a| a.axis == axis).collect();
                    if !navs.is_empty() {
                        m.insert(axis.into(), Value::Array(axis_entries(model, c, v, n, axis, &navs)?));
                    }
                }
            }
            return Ok(out);
        }
    }
    if let Node::Cell(cs, _) = node {
        // (What the query left out of its cells, where it is shown.)
        if crate::cellset::Cellset::selects_lazy(opts.select.as_deref(), &cs.cell_properties) {
            cs.complete_flags(model);
        }
    }
    // (A cell without a selection shows the cellset's own properties.)
    let own: Option<Vec<String>> = match (node, &opts.select) {
        (Node::Cell(cs, _), None) => Some(cs.cell_properties.iter().map(|p| (*p).to_string()).collect()),
        _ => None,
    };
    let mut full = node.props_for(own.as_deref().or(opts.select.as_deref()));
    object_attributes(model, node, &mut full);
    model_props(model, node, &mut full);
    let mut out = Map::new();
    // (Without metadata no tag is shown: none is worked out, and the
    // properties it would be of are not all there, see `props_for`.)
    if !plain_metadata() {
        if let Some(tag) = node.etag(&full) {
            out.insert("@odata.etag".into(), tag.into());
        }
    }
    match &opts.select {
        Some(select) if !select.iter().any(|s| s == "*") => {
            // Like the reference server, an entity whose key is not selected is identified
            // by `@odata.id`.
            // (The id is built only when it is shown: for every member of
            // every tuple of an axis it is most of the work otherwise.)
            if !node.key_selected(select) && !plain_metadata() {
                if let Some((_, id)) = node.odata_id() {
                    out.insert("@odata.id".into(), id.into());
                }
            }
            for (k, v) in &full {
                if k.starts_with('@') || select.iter().any(|s| s.eq_ignore_ascii_case(k)) {
                    out.insert(k.clone(), v.clone());
                } else if let Value::Object(inner) = v {
                    // `$select=Attributes/Region`: the named parts of a
                    // complex property (null where there is none).
                    let prefix = format!("{}/", k.to_ascii_lowercase());
                    let paths: Vec<&str> = select
                        .iter()
                        .filter(|s| s.len() > prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(&prefix))
                        .map(|s| &s[prefix.len()..])
                        .collect();
                    if !paths.is_empty() {
                        // (An attribute the member's dimension does not have is
                        // left out, as on the reference server; one it has but
                        // the member has no value of is null.)
                        let dimension = match node {
                            Node::Member(m, _) => Some(&m.dimension),
                            Node::Element(d, ..) => Some(d),
                            _ => None,
                        };
                        let has = |p: &str| {
                            k != "Attributes"
                                || dimension
                                    .is_none_or(|d| d.attribute(p).is_some() || p.eq_ignore_ascii_case("Caption"))
                        };
                        let picked: Map<String, Value> = paths
                            .iter()
                            .filter_map(|p| match inner.iter().find(|(n, _)| n.eq_ignore_ascii_case(p)) {
                                Some((n, v)) => Some((n.clone(), v.clone())),
                                None if has(p) => Some(((*p).to_string(), Value::Null)),
                                None => None,
                            })
                            .collect();
                        out.insert(k.clone(), Value::Object(picked));
                    }
                }
            }
            // A subset's alias is shown when asked for.
            if matches!(node, Node::Subset(..)) && select.iter().any(|s| s.eq_ignore_ascii_case("Alias")) {
                out.insert("Alias".into(), "".into());
            }
        }
        // Cells show only Ordinal, Value and FormattedValue by default, or
        // what the query's CELL PROPERTIES named.
        None if matches!(node, Node::Cell(..)) => {
            let Node::Cell(cs, _) = node else { unreachable!() };
            if !cs.cell_properties.contains(&"Ordinal") {
                if let Some((_, id)) = node.odata_id().filter(|_| !plain_metadata()) {
                    out.insert("@odata.id".into(), id.into());
                }
            }
            for k in &cs.cell_properties {
                if let Some(v) = full.get(*k) {
                    out.insert((*k).into(), v.clone());
                }
            }
        }
        _ => out.extend(full),
    }
    for (prop, nested) in expand_items(node, opts)? {
        if let (Node::Tuple(axis, i, _), "Members") = (node, prop) {
            if let Some(members) = tuple_members(axis.tuples.at(*i), &nested) {
                out.insert(prop.to_string(), members);
                continue;
            }
        }
        if nested.count_only {
            if let Some(Nav::Many(items)) = node.nav(model, prop) {
                out.insert(format!("{prop}@odata.count"), pick_list(model, items, &nested, Some(0), true)?.1.into());
            }
            continue;
        }
        let v = match node.nav(model, prop) {
            Some(Nav::One(n)) => render_entity(model, &n, &nested)?,
            Some(Nav::Many(items)) => {
                let (values, total) = render_items(model, items, &nested)?;
                if wants_count(&nested) {
                    out.insert(format!("{prop}@odata.count"), total.into());
                }
                Value::Array(values)
            }
            Some(Nav::Null(_)) | None => Value::Null,
        };
        out.insert(prop.to_string(), v);
    }
    Ok(Value::Object(out))
}

/// The `Attributes` of a member of an axis: those its query's `DIMENSION
/// PROPERTIES` named, or all (a calculated member has none).
pub(super) fn member_attributes(mem: &saltydb_core::mdx::AxisMember) -> Value {
    match (mem.element, &mem.attributes_only) {
        (Some(e), None) => element_attributes(&mem.dimension, e),
        (Some(e), Some(only)) => {
            let mut out = Map::with_capacity(only.len());
            // (A listed attribute the element has no value for is there
            // as null.)
            for a in only.iter() {
                out.insert(a.clone(), element_attribute_value(&mem.dimension, e, a));
            }
            Value::Object(out)
        }
        (None, _) => Value::Object(Map::new()),
    }
}

/// The members of a tuple for `$expand=Members($select=...)`, built
/// straight from the axis: what `render_entity` gives for each member,
/// without a node, a full property map and a pass over it per member (an
/// axis of 200,000 tuples took over a second that way). `None` for the
/// requests this does not cover (a filter, an order, paging, a count,
/// expansions of the members, `*` or parts of a property selected, or the
/// key left out, which shows an id).
fn tuple_members(tuple: saltydb_core::mdx::TupleRef<'_>, opts: &QueryOptions) -> Option<Value> {
    let wanted = member_props(opts)?;
    let members = tuple
        .iter()
        .map(|mem| {
            let mut m = Map::new();
            let mut put = |on: bool, name: &str, v: &dyn Fn() -> Value| {
                if on {
                    m.insert(name.into(), v());
                }
            };
            put(wanted[0], "Name", &|| (&*mem.name).into());
            put(wanted[1], "UniqueName", &|| (&*mem.unique_name).into());
            put(wanted[2], "Type", &|| if mem.element.is_some() { "Regular" } else { "Formula" }.into());
            put(wanted[3], "Ordinal", &|| mem.ordinal.into());
            put(wanted[4], "IsPlaceholder", &|| false.into());
            put(wanted[5], "Weight", &|| num(mem.weight));
            put(wanted[6], "Attributes", &|| member_attributes(&mem));
            put(wanted[7], "DisplayInfo", &|| mem.display_info.into());
            put(wanted[8], "DisplayInfoAbove", &|| mem.display_info_above.into());
            Value::Object(m)
        })
        .collect();
    Some(Value::Array(members))
}

/// Writes the non-display JSON fields of a single `AxisMember` (without outer braces).
fn write_member_prefix(
    w: &mut Vec<u8>,
    mem: &saltydb_core::mdx::AxisMember,
    wanted: &[bool; 9],
) -> std::io::Result<bool> {
    let mut first = true;
    let mut name = |w: &mut Vec<u8>, name: &str| -> std::io::Result<()> {
        w.extend_from_slice(if std::mem::take(&mut first) { b"\"" } else { b",\"" });
        w.extend_from_slice(name.as_bytes());
        w.extend_from_slice(b"\":");
        Ok(())
    };
    if wanted[0] {
        name(w, "Name")?;
        serde_json::to_writer(&mut *w, &*mem.name)?;
    }
    if wanted[1] {
        name(w, "UniqueName")?;
        serde_json::to_writer(&mut *w, &*mem.unique_name)?;
    }
    if wanted[2] {
        name(w, "Type")?;
        w.extend_from_slice(if mem.element.is_some() { b"\"Regular\"" } else { b"\"Formula\"" });
    }
    if wanted[3] {
        name(w, "Ordinal")?;
        w.extend_from_slice(itoa::Buffer::new().format(mem.ordinal).as_bytes());
    }
    if wanted[4] {
        name(w, "IsPlaceholder")?;
        w.extend_from_slice(b"false");
    }
    if wanted[5] {
        name(w, "Weight")?;
        serde_json::to_writer(&mut *w, &num(mem.weight))?;
    }
    if wanted[6] {
        name(w, "Attributes")?;
        match (mem.element, &mem.attributes_only) {
            (Some(e), None) => write_element_attributes(&mut *w, &mem.dimension, e)?,
            _ => serde_json::to_writer(&mut *w, &member_attributes(mem))?,
        }
    }
    Ok(!first)
}

/// Max direct-mapped member prefix slots (power of two; keeps peak streaming
/// memory < 64 KB on huge axes while giving O(1) lookup with zero hashing).
const MEMBER_CACHE_SLOTS: usize = 256;

/// The members of a tuple written as `tuple_members` gives them, caching
/// the serialized JSON prefix of unique `AxisMember`s that repeat across
/// crossjoined tuples in a bounded direct-mapped slot table.
fn write_tuple_members_cached(
    w: &mut Vec<u8>,
    axis: &saltydb_core::mdx::AxisResult,
    at: usize,
    wanted: &[bool; 9],
    cache: &mut Vec<(usize, bool, Box<[u8]>)>,
) -> std::io::Result<()> {
    let tuple = axis.tuples.at(at);
    let cache_worth_it = axis.tuples.len() > axis.tuples.members().len();
    if cache_worth_it && cache.is_empty() {
        cache.resize_with(MEMBER_CACHE_SLOTS, || (usize::MAX, false, Box::new([])));
    }
    w.push(b'[');
    for (n, (m_idx, mem)) in tuple.iter_indexed().enumerate() {
        if n > 0 {
            w.push(b',');
        }
        w.push(b'{');
        let has_prefix = if cache_worth_it {
            let slot = &mut cache[m_idx & (MEMBER_CACHE_SLOTS - 1)];
            if slot.0 == m_idx {
                w.extend_from_slice(&slot.2);
                slot.1
            } else {
                let mut prefix = Vec::with_capacity(128);
                let non_empty = write_member_prefix(&mut prefix, mem.member, wanted)?;
                w.extend_from_slice(&prefix);
                *slot = (m_idx, non_empty, prefix.into_boxed_slice());
                non_empty
            }
        } else {
            write_member_prefix(w, mem.member, wanted)?
        };
        let mut has_fields = has_prefix;
        if wanted[7] {
            w.extend_from_slice(if has_fields { b",\"DisplayInfo\":" } else { b"\"DisplayInfo\":" });
            w.extend_from_slice(itoa::Buffer::new().format(mem.display_info).as_bytes());
            has_fields = true;
        }
        if wanted[8] {
            w.extend_from_slice(if has_fields { b",\"DisplayInfoAbove\":" } else { b"\"DisplayInfoAbove\":" });
            w.extend_from_slice(itoa::Buffer::new().format(mem.display_info_above).as_bytes());
        }
        w.push(b'}');
    }
    w.push(b']');
    Ok(())
}

/// The properties of a member a `$select` names, in the order they are
/// listed, where a tuple's members can be built straight from the axis
/// (see `tuple_members`).
fn member_props(opts: &QueryOptions) -> Option<[bool; 9]> {
    if opts.filter.is_some()
        || !opts.orderby.is_empty()
        || opts.count
        || opts.skip.is_some()
        || opts.top.is_some()
        || !opts.expand.is_empty()
    {
        return None;
    }
    // Nothing selected: all of them.
    let Some(select) = opts.select.as_ref() else { return Some([true; 9]) };
    if select.iter().any(|s| s == "*" || s.contains('/')) {
        return None;
    }
    let has = |name: &str| select.iter().any(|s| s.eq_ignore_ascii_case(name));
    if !has("Name") && !plain_metadata() {
        return None;
    }
    // In the order the properties of a member are listed.
    let wanted = [
        has("Name"),
        has("UniqueName"),
        has("Type"),
        has("Ordinal"),
        has("IsPlaceholder"),
        has("Weight"),
        has("Attributes"),
        has("DisplayInfo"),
        has("DisplayInfoAbove"),
    ];
    Some(wanted)
}

/// Applies `$filter`, then `$skip`/`$top`. Returns rendered items and the
/// filtered count.
fn render_items(model: &Model, items: Vec<Node>, opts: &QueryOptions) -> R<(Vec<Value>, usize)> {
    // (The count shown is of every match: wanted, the filter goes through them all.)
    let (items, total) = pick_list(model, items, opts, page_end(opts), wants_count(opts))?;
    Ok((render_filtered(model, &items, opts)?, total))
}

/// Renders already filtered and ordered items, honoring `$skip` / `$top`.
pub(super) fn render_filtered(model: &Model, items: &[Node], opts: &QueryOptions) -> R<Vec<Value>> {
    let skip = opts.skip.unwrap_or(0);
    let top = opts.top.unwrap_or(usize::MAX);
    // Like the reference server, a view collection only selects properties of the base View
    // type (MDX, Columns, ... need a type cast).
    let view_opts;
    let opts = match &opts.select {
        Some(sel) if items.first().is_some_and(|n| matches!(n, Node::View(..))) => {
            view_opts = QueryOptions {
                select: Some(
                    sel.iter().filter(|p| p.eq_ignore_ascii_case("Name") || p.as_str() == "*").cloned().collect(),
                ),
                ..opts.clone()
            };
            &view_opts
        }
        _ => opts,
    };
    // Type-cast expansions (native view casts: `.../Columns/Subset`) skip MDX views.
    let mdx_opts = without_typed_axes(opts);
    let values = items
        .iter()
        .skip(skip)
        .take(top)
        .map(|n| match n {
            Node::View(_, v, _) if matches!(v.kind, saltydb_core::view::ViewKind::Mdx { .. }) => {
                render_entity(model, n, &mdx_opts)
            }
            _ => render_entity(model, n, opts),
        })
        .collect::<R<_>>()?;
    Ok(values)
}

/// Collections returning more entities than this are streamed.
pub(super) const STREAM_ITEMS: usize = 50_000;

/// Sets of this many tuples or more are written as they are sent.
pub(crate) const STREAM_TUPLES: usize = 2_000;

/// Collections of this many elements or edges or more that are written
/// directly (`ElementWriter`, `edge_props`) are streamed.
pub(super) const DIRECT_ELEMENTS: usize = 2_000;

/// A large collection's response, written entity by entity as it is sent.
pub(super) fn stream_items(model: &Arc<Model>, items: Vec<Node>, opts: &QueryOptions, head: Value) -> R<Reply> {
    if compact_format() {
        return stream_compact_items(model, items, opts, head);
    }
    let head = serde_json::to_vec(&head).map_err(|e| Reply::error(500, "500", e.to_string()))?;
    let (model, opts) = (model.clone(), opts.clone());
    let write = move |w: &mut dyn std::io::Write| -> std::io::Result<()> {
        w.write_all(&head[..head.len() - 1])?;
        w.write_all(b",\"value\":[")?;
        write_items(w, &model, &items, &opts)?;
        w.write_all(b"]}")
    };
    Ok(Reply::new(200, Body::Stream(Arc::new(write))))
}

/// A large collection's response in the compact format (`{"@odata.context",
/// "value"}`, see `compact_body`), written entity by entity as it is
/// sent: each is made into its compact form alone. (The collection was
/// written whole into memory, read back as a tree and that made compact:
/// peak memory audit 15.)
fn stream_compact_items(model: &Arc<Model>, items: Vec<Node>, opts: &QueryOptions, head: Value) -> R<Reply> {
    let context = head.get("@odata.context").cloned();
    let head = serde_json::to_vec(&json!({ "@odata.context": context }))
        .map_err(|e| Reply::error(500, "500", e.to_string()))?;
    let head = if context.is_some() { head } else { b"{}".to_vec() };
    COMPACT_WRITTEN.with(|c| c.set(true));
    let (model, opts) = (model.clone(), opts.clone());
    let write = move |w: &mut dyn std::io::Write| -> std::io::Result<()> {
        w.write_all(&head[..head.len() - 1])?;
        w.write_all(if head.len() > 2 { b",\"value\":[" } else { b"\"value\":[" })?;
        let shown = items.iter().skip(opts.skip.unwrap_or(0)).take(opts.top.unwrap_or(usize::MAX));
        for (i, n) in shown.enumerate() {
            if i > 0 {
                w.write_all(b",")?;
            }
            let mut v = render_entity(&model, n, &opts).map_err(|r| std::io::Error::other(r.status.to_string()))?;
            strip_etags(&mut v);
            serde_json::to_writer(&mut *w, &compact_value(v))?;
        }
        w.write_all(b"]}")
    };
    Ok(Reply::new(200, Body::Stream(Arc::new(write))))
}

/// Writes filtered items (honoring `$skip` / `$top`), comma separated.
pub(super) fn write_items(
    w: &mut dyn std::io::Write,
    model: &Model,
    items: &[Node],
    opts: &QueryOptions,
) -> std::io::Result<()> {
    let shown = items.iter().skip(opts.skip.unwrap_or(0)).take(opts.top.unwrap_or(usize::MAX));
    let mut elements = ElementWriter::of(items, opts);
    // Tuples asked for with their members alone, where those are built
    // straight from the axis: their ordinal (where selected) and members.
    let ordinal = opts.select.as_ref().is_none_or(|s| s.iter().any(|x| x == "*" || x.eq_ignore_ascii_case("Ordinal")));
    let tuples = match (items.first(), opts.expand.as_slice()) {
        (Some(Node::Tuple(..)), [item]) if item.property.eq_ignore_ascii_case("Members") => {
            member_props(&item.options).map(|wanted| (ordinal, Some(wanted)))
        }
        (Some(Node::Tuple(..)), []) => Some((ordinal, None)),
        _ => None,
    };
    let edges = match items.first() {
        Some(Node::Edge(..)) => edge_props(opts),
        _ => None,
    };
    let mut member_cache: Vec<(usize, bool, Box<[u8]>)> = Vec::new();
    let mut cached_axis: usize = 0;
    let mut tuple_buf: Vec<u8> = if tuples.is_some() { Vec::with_capacity(1 << 15) } else { Vec::new() };
    for (i, n) in shown.enumerate() {
        if let (Some((ordinal, wanted)), Node::Tuple(axis, at, _)) = (&tuples, n) {
            if i > 0 {
                tuple_buf.push(b',');
            }
            let axis_ptr = Arc::as_ptr(axis) as usize;
            if cached_axis != axis_ptr {
                cached_axis = axis_ptr;
                member_cache.clear();
            }
            match (ordinal, wanted) {
                (true, Some(_)) => {
                    tuple_buf.extend_from_slice(b"{\"Ordinal\":");
                    tuple_buf.extend_from_slice(itoa::Buffer::new().format(*at).as_bytes());
                    tuple_buf.extend_from_slice(b",\"Members\":");
                }
                (false, Some(_)) => tuple_buf.extend_from_slice(b"{\"Members\":"),
                (true, None) => {
                    tuple_buf.extend_from_slice(b"{\"Ordinal\":");
                    tuple_buf.extend_from_slice(itoa::Buffer::new().format(*at).as_bytes());
                }
                (false, None) => tuple_buf.push(b'{'),
            }
            if let Some(wanted) = wanted {
                write_tuple_members_cached(&mut tuple_buf, axis, *at, wanted, &mut member_cache)?;
            }
            tuple_buf.push(b'}');
            if tuple_buf.len() >= 1 << 14 {
                w.write_all(&tuple_buf)?;
                tuple_buf.clear();
            }
            continue;
        }
        if !tuple_buf.is_empty() {
            w.write_all(&tuple_buf)?;
            tuple_buf.clear();
        }
        if i > 0 {
            w.write_all(b",")?;
        }
        if let (Some(wanted), Node::Edge(d, _, e)) = (&edges, n) {
            let mut first = true;
            let mut name = |w: &mut dyn std::io::Write, name: &str| -> std::io::Result<()> {
                w.write_all(if std::mem::take(&mut first) { b"{\"" } else { b",\"" })?;
                w.write_all(name.as_bytes())?;
                w.write_all(b"\":")
            };
            // (Its id where its key is not all selected, as `render_entity` shows it.)
            if !(wanted[0] && wanted[1])
                && opts.select.as_ref().is_some_and(|s| !s.iter().any(|x| x == "*"))
                && !plain_metadata()
            {
                if let Some((_, id)) = n.odata_id() {
                    name(w, "@odata.id")?;
                    serde_json::to_writer(&mut *w, &id)?;
                }
            }
            if wanted[0] {
                name(w, "ParentName")?;
                serde_json::to_writer(&mut *w, d.element_name(e.parent))?;
            }
            if wanted[1] {
                name(w, "ComponentName")?;
                serde_json::to_writer(&mut *w, d.element_name(e.child))?;
            }
            if wanted[2] {
                name(w, "Weight")?;
                serde_json::to_writer(&mut *w, &num(e.weight))?;
            }
            w.write_all(if first { b"{}" } else { b"}" })?;
            continue;
        }
        if let Some(e) = elements.as_mut() {
            if e.write(w, model, n)? {
                continue;
            }
        }
        write_entity(w, model, n, opts, None)?;
    }
    if !tuple_buf.is_empty() {
        w.write_all(&tuple_buf)?;
    }
    Ok(())
}

/// The properties of an edge a request shows (parent, component, weight),
/// where edges are written straight to the response: no expansions, and
/// whole properties selected or none (all of them).
pub(super) fn edge_props(opts: &QueryOptions) -> Option<[bool; 3]> {
    if !opts.expand.is_empty() {
        return None;
    }
    let Some(select) = &opts.select else { return Some([true; 3]) };
    if select.iter().any(|s| s.contains('/')) {
        return None;
    }
    let all = select.iter().any(|s| s == "*");
    Some(
        ["ParentName", "ComponentName", "Weight"]
            .map(|name| all || select.iter().any(|s| s.eq_ignore_ascii_case(name))),
    )
}

/// The elements of one hierarchy written straight to a response: what
/// `render_entity` gives for each, without a node's property map, its
/// keys, the path of its collection and a second map of what was selected
/// (3.3 µs an element that way, most of a listing of a large dimension).
/// The properties are written once as the compact JSON the entity tag is
/// taken over, and the selected ones are copied from there.
pub(super) struct ElementWriter<'a> {
    d: &'a Arc<Dimension>,
    hierarchy: &'a str,
    h: &'a saltydb_core::Hierarchy,
    /// The hierarchy's levels, taken once for the whole list when asked for.
    levels: Option<saltydb_core::dimension::Levels<'a>>,
    /// `[Dimension].[Hierarchy].[`
    unique: String,
    /// In the order the properties of an element are listed.
    wanted: [bool; 6],
    /// The dimension has no attributes: an element's are its caption, its name.
    plain: bool,
    /// The collection's path and a zero byte, then the properties.
    buf: Vec<u8>,
    seed: usize,
    text: String,
    /// The response shows entity tags (it does not without metadata: the
    /// properties not asked for are then not worked out either).
    tagged: bool,
    /// The expansions asked for, written after each element's properties.
    expand: Vec<(&'static str, QueryOptions)>,
}

const ELEMENT_PROPS: [&str; 6] = ["Name", "UniqueName", "Type", "Level", "Index", "Attributes"];

impl<'a> ElementWriter<'a> {
    /// For a list that starts with an element, asked for with whole
    /// properties selected (or none: all of them), the key among them (an
    /// id is shown otherwise). Expansions are written after an element's
    /// properties as `write_entity` writes them. (An element shown with an
    /// expansion was made as a node with a map of its properties, a second
    /// of those selected and a copy of the options each: 20,000 elements
    /// with their parents took 143 ms, 19 ms without.)
    pub(super) fn of(items: &'a [Node], opts: &QueryOptions) -> Option<ElementWriter<'a>> {
        let Some(Node::Element(d, hierarchy, _)) = items.first() else { return None };
        let expand = if opts.expand.is_empty() { Vec::new() } else { expand_items(&items[0], opts).ok()? };
        let mut wanted = [true; 6];
        if let Some(select) = &opts.select {
            if select.iter().any(|s| s == "*" || s.contains('/')) {
                return None;
            }
            wanted = ELEMENT_PROPS.map(|name| select.iter().any(|s| s.eq_ignore_ascii_case(name)));
            if !wanted[0] && !plain_metadata() {
                return None;
            }
        }
        let h = hier(d, hierarchy);
        let mut buf = items[0].collection_path().into_bytes();
        buf.push(0);
        Some(ElementWriter {
            d,
            hierarchy,
            h,
            // (A few elements: their subtrees alone are walked.)
            levels: (wanted[3] && items.len() > 64).then(|| d.levels(h)),
            unique: format!("[{}].[{}].[", d.name(), h.name()),
            wanted,
            plain: d.attributes().len() == 0,
            seed: buf.len(),
            buf,
            text: String::new(),
            tagged: !plain_metadata(),
            expand,
        })
    }

    /// Writes `node` if it is an element of the hierarchy (`false`: it is
    /// not, and nothing was written).
    pub(super) fn write(&mut self, w: &mut dyn std::io::Write, model: &Model, node: &Node) -> std::io::Result<bool> {
        let Node::Element(d, hierarchy, id) = node else { return Ok(false) };
        if !Arc::ptr_eq(d, self.d) || **hierarchy != *self.hierarchy {
            return Ok(false);
        }
        let (d, id): (&Dimension, ElementId) = (d, *id);
        let name = d.element_name(id);
        let buf = &mut self.buf;
        buf.truncate(self.seed);
        let mut at = [(0usize, 0usize); 6];
        for (i, prop) in ELEMENT_PROPS.iter().enumerate() {
            if !self.tagged && !self.wanted[i] {
                continue;
            }
            buf.push(if i == 0 { b'{' } else { b',' });
            buf.push(b'"');
            buf.extend_from_slice(prop.as_bytes());
            buf.extend_from_slice(b"\":");
            let from = buf.len();
            match i {
                0 => serde_json::to_writer(&mut *buf, name)?,
                1 => {
                    self.text.clear();
                    self.text.push_str(&self.unique);
                    self.text.push_str(name);
                    self.text.push(']');
                    serde_json::to_writer(&mut *buf, &self.text)?;
                }
                2 => serde_json::to_writer(&mut *buf, d.element_type(id).as_str())?,
                3 => {
                    let level = match &self.levels {
                        Some(l) => l.of(id),
                        None => d.element_level(self.h, id),
                    };
                    std::io::Write::write_fmt(buf, format_args!("{level}"))?
                }
                4 => std::io::Write::write_fmt(buf, format_args!("{}", self.h.index_of(id).unwrap_or(0) + 1))?,
                _ if self.plain => {
                    buf.extend_from_slice(b"{\"Caption\":");
                    serde_json::to_writer(&mut *buf, name)?;
                    buf.push(b'}');
                }
                _ => write_element_attributes(&mut *buf, d, id)?,
            }
            at[i] = (from, buf.len());
        }
        buf.push(b'}');
        let mut first = true;
        if self.tagged {
            w.write_all(b"{\"@odata.etag\":\"W/\\\"")?;
            w.write_all(&tag_hex(buf))?;
            w.write_all(b"\\\"\"")?;
            first = false;
        } else {
            w.write_all(b"{")?;
        }
        for (i, prop) in ELEMENT_PROPS.iter().enumerate() {
            if self.wanted[i] {
                w.write_all(if std::mem::take(&mut first) { b"\"" } else { b",\"" })?;
                w.write_all(prop.as_bytes())?;
                w.write_all(b"\":")?;
                w.write_all(&buf[at[i].0..at[i].1])?;
            }
        }
        if !self.expand.is_empty() {
            write_expansions(w, model, node, &self.expand, first)?;
        }
        w.write_all(b"}")?;
        Ok(true)
    }
}

/// Writes an entity with its expansions, writing expanded collections an
/// entity at a time (at any depth), so no large expansion is held whole.
/// The output is what `render_entity` gives.
pub(crate) fn write_entity(
    w: &mut dyn std::io::Write,
    model: &Model,
    node: &Node,
    opts: &QueryOptions,
    context: Option<&str>,
) -> std::io::Result<()> {
    let fail = |_| std::io::Error::other("entity");
    // Views (type-cast expansions) and cellsets are rendered whole.
    let whole = opts.expand.is_empty() || matches!(node, Node::View(..) | Node::Cellset(..));
    let items = if whole { Vec::new() } else { expand_items(node, opts).map_err(fail)? };
    if items.is_empty() {
        let mut v = render_entity(model, node, opts).map_err(fail)?;
        if let Some(c) = context {
            prepend_context(&mut v, c.to_string());
        }
        return serde_json::to_writer(w, &v).map_err(Into::into);
    }
    let rest = QueryOptions { expand: Vec::new(), ..opts.clone() };
    let mut head = render_entity(model, node, &rest).map_err(fail)?;
    if let Some(c) = context {
        prepend_context(&mut head, c.to_string());
    }
    let head = serde_json::to_vec(&head)?;
    w.write_all(&head[..head.len() - 1])?;
    write_expansions(w, model, node, &items, head.len() <= 2)?;
    w.write_all(b"}")
}

/// The expansions of an entity, after its properties (`first`: it showed
/// none).
fn write_expansions(
    w: &mut dyn std::io::Write,
    model: &Model,
    node: &Node,
    items: &[(&'static str, QueryOptions)],
    mut first: bool,
) -> std::io::Result<()> {
    let fail = |_| std::io::Error::other("entity");
    for (prop, nested) in items {
        let (prop, nested) = (*prop, nested);
        if !first {
            w.write_all(b",")?;
        }
        first = false;
        let key = serde_json::to_string(prop)?;
        // The members of a tuple, straight from the axis where that covers
        // the request (as `render_entity` does): a long axis written as it
        // is sent made a node and its properties for every member.
        if let (Node::Tuple(axis, i, _), "Members") = (node, prop) {
            if let Some(members) = tuple_members(axis.tuples.at(*i), nested) {
                write!(w, "{key}:")?;
                serde_json::to_writer(&mut *w, &members)?;
                continue;
            }
        }
        match node.nav(model, prop) {
            Some(Nav::One(n)) => {
                write!(w, "{key}:")?;
                write_entity(w, model, &n, nested, None)?;
            }
            Some(Nav::Many(list)) if matches!(list.first(), Some(Node::View(..))) => {
                let (values, total) = render_items(model, list, nested).map_err(fail)?;
                if wants_count(nested) {
                    write!(w, "{}:{total},", serde_json::to_string(&format!("{prop}@odata.count"))?)?;
                }
                write!(w, "{key}:")?;
                serde_json::to_writer(&mut *w, &values)?;
            }
            Some(Nav::Many(list)) => {
                let (list, total) =
                    pick_list(model, list, nested, page_end(nested), wants_count(nested)).map_err(fail)?;
                if wants_count(nested) {
                    write!(w, "{}:{total},", serde_json::to_string(&format!("{prop}@odata.count"))?)?;
                }
                write!(w, "{key}:[")?;
                write_items(w, model, &list, nested)?;
                w.write_all(b"]")?;
            }
            Some(Nav::Null(_)) | None => write!(w, "{key}:null")?,
        }
    }
    Ok(())
}

/// Whether `shown` entities of a list are enough to write as they are
/// sent: `STREAM_ITEMS` of anything, or `DIRECT_ELEMENTS` of the elements
/// and edges the direct writers cover (for those it is the cheaper way to
/// make them: made as a tree of values first, a hierarchy read with its
/// 3,900 elements took 8 µs an element). Asked of a list requested by
/// itself and of one inside an expansion alike. (Each asked it in its own
/// words, and the two had come apart.)
pub(super) fn many_enough(list: &[Node], shown: usize, opts: &QueryOptions) -> bool {
    shown >= STREAM_ITEMS
        || (shown >= DIRECT_ELEMENTS
            && (ElementWriter::of(list, opts).is_some()
                || (matches!(list.first(), Some(Node::Edge(..))) && edge_props(opts).is_some())))
}

/// Whether an entity's expansions (at any depth) hold a collection of
/// `STREAM_ITEMS` or more; `budget` caps the entities looked at.
pub(super) fn big_expansion(model: &Model, node: &Node, opts: &QueryOptions, budget: &mut usize) -> bool {
    if opts.expand.is_empty() || matches!(node, Node::View(..) | Node::Cellset(..)) {
        return false;
    }
    let Ok(items) = expand_items(node, opts) else { return false };
    for (prop, nested) in items {
        if let Some(Nav::Many(list)) = node.nav(model, prop) {
            if many_enough(&list, list.len(), &nested) {
                return true;
            }
            for n in &list {
                if *budget == 0 {
                    return false;
                }
                *budget -= 1;
                if big_expansion(model, n, &nested, budget) {
                    return true;
                }
            }
        }
    }
    false
}

/// Whether a collection is written as it is sent whatever its length: one
/// without expansions (a short list was made into a tree of values, then
/// written out as text beside it, a list of 1,500 elements eight times its
/// text: peak memory audit 14). Not views, nor the compact format, which
/// are made from a tree. (Expansions are left to `written_as_sent`: the
/// writer of a long list does not give an expansion's count alone, as
/// `$expand=Components/$count` asks.)
pub(super) fn list_written_as_sent(items: &[Node], opts: &QueryOptions) -> bool {
    let Some(first) = items.first() else { return false };
    !matches!(first, Node::View(..)) && opts.expand.is_empty() && !compact_format()
}

/// Whether a response is written as it is sent: a collection listing
/// `items` (`shown` of them after `$skip` and `$top`), or a single entity
/// (`items` that one, `shown` 1). Never for views (their type-cast
/// expansions are rendered whole), never where one of the expansions,
/// not the large one alone, could fail half way (see
/// `expansions_settled`: a hierarchy asked for with its edges and with
/// elements expanding what they do not have was answered 200 and broken
/// off); otherwise where the list is long enough by itself (`many_enough`)
/// or one of its entities expands a large collection (`big_expansion`,
/// looking at no more than `STREAM_PROBE` entities). (A collection and a
/// single entity each asked it in their own words, the same conditions in
/// another order.)
pub(super) fn written_as_sent(model: &Model, items: &[Node], shown: usize, opts: &QueryOptions) -> bool {
    let Some(first) = items.first() else { return false };
    if matches!(first, Node::View(..)) {
        return false;
    }
    if !opts.expand.is_empty() && !expansions_settled(first.type_name(), opts) {
        return false;
    }
    if many_enough(items, shown, opts) {
        return true;
    }
    let mut budget = STREAM_PROBE;
    !opts.expand.is_empty() && items.iter().any(|n| big_expansion(model, n, opts, &mut budget))
}

/// A single entity whose `$expand` yields a large collection (e.g. a
/// hierarchy with its elements): the entity is written first, then each
/// large expansion entity by entity (after the entity's other properties).
pub(super) fn stream_entity(model: &Arc<Model>, node: &Node, opts: &QueryOptions, context: String) -> R<Option<Reply>> {
    // Views' type-cast expansions (native view casts: `.../Columns/Subset`) are rendered whole.
    if matches!(node, Node::View(..)) {
        return Ok(None);
    }
    // Errors in the request show before anything is sent.
    expand_items(node, opts)?;
    if !written_as_sent(model, std::slice::from_ref(node), 1, opts) {
        return Ok(None);
    }
    let (model, node, opts) = (model.clone(), node.clone(), opts.clone());
    let write = move |w: &mut dyn std::io::Write| -> std::io::Result<()> {
        write_entity(w, &model, &node, &opts, Some(&context))
    };
    Ok(Some(Reply::new(200, Body::Stream(Arc::new(write)))))
}

/// Entities looked at when deciding whether expansions are large.
pub(super) const STREAM_PROBE: usize = 10_000;

/// Applies `$filter`, then `$orderby` (a stable sort, so ties keep the
/// natural order).
/// How many of the filtered and ordered items a page shows from the
/// start (`$skip` + `$top`), for a caller that needs no count of them all:
/// `filter_items` may stop there.
pub(super) fn page_end(opts: &QueryOptions) -> Option<usize> {
    opts.top.map(|top| opts.skip.unwrap_or(0).saturating_add(top))
}

/// Matches an ordered page holds beyond twice its size before the ones
/// that cannot be on it are let go.
const PRUNE_SLACK: usize = 1024;

/// `pick_items` of a list: without a filter or an order it is cut to the
/// page where it is (not moved into another list of the page, which held
/// a long list twice).
pub(super) fn pick_list(
    model: &Model,
    mut items: Vec<Node>,
    opts: &QueryOptions,
    limit: Option<usize>,
    count_all: bool,
) -> R<(Vec<Node>, usize)> {
    if opts.filter.is_none() && opts.orderby.is_empty() {
        let total = items.len();
        items.truncate(limit.unwrap_or(usize::MAX));
        let total = if count_all { total } else { items.len() };
        return Ok((items, total));
    }
    pick_items(model, items, opts, limit, count_all)
}

/// Applies `$filter` and `$orderby` to `items` as they come: the matches
/// kept, and how many there are. With `limit` (see `page_end`) only the
/// first that many are kept: without an order the first that many matches
/// (the rest are looked at only to be counted, with `count_all`); with
/// one, those that sort first, ties in the order they came (once twice as
/// many as can be kept are held, they are set apart and the rest let go).
/// The count is of every match where `count_all` or no `limit` stopped the
/// filter, else of those kept. (Every entity of the collection was listed
/// first, and with an order every match was held with its keys however few
/// were asked for: peak memory audit 20.)
pub(super) fn pick_items(
    model: &Model,
    items: impl IntoIterator<Item = Node>,
    opts: &QueryOptions,
    limit: Option<usize>,
    count_all: bool,
) -> R<(Vec<Node>, usize)> {
    let invalid = |_| bad_request("The request is not valid.");
    let mut items = items.into_iter().peekable();
    // (Cells filtered or ordered by a property the query left out.)
    let cellset = match items.peek() {
        Some(Node::Cell(cs, _)) if opts.filter.is_some() || !opts.orderby.is_empty() => {
            let cs = cs.clone();
            cs.complete_flags(model);
            Some(cs)
        }
        _ => None,
    };
    let held_cells = cellset.as_ref().map(|cs| cs.cells.read());
    let cells_ref = held_cells.as_deref();
    let keep = limit.unwrap_or(usize::MAX);
    let matches = |node: Node| -> R<Option<Node>> {
        match &opts.filter {
            None => Ok(Some(node)),
            Some(f) => {
                let target = FilterNode::with_cells(model, node, cells_ref);
                Ok(filter::evaluate(f, &target).map_err(invalid)?.then_some(target.node))
            }
        }
    };
    let mut matched = 0;
    if opts.orderby.is_empty() {
        let mut out = Vec::new();
        for node in items {
            // (Without an order the first matches are the page: the rest
            // need not be looked at unless they are counted.)
            if !count_all && out.len() >= keep {
                break;
            }
            let Some(node) = matches(node)? else { continue };
            matched += 1;
            if out.len() < keep {
                out.push(node);
            }
        }
        return Ok((out, matched));
    }
    type Keyed = (Vec<filter::Val>, usize, Node);
    let cmp = |(a, i, _): &Keyed, (b, j, _): &Keyed| {
        for ((x, y), (_, desc)) in a.iter().zip(b).zip(&opts.orderby) {
            let o = filter::order(x, y);
            if o != std::cmp::Ordering::Equal {
                return if *desc { o.reverse() } else { o };
            }
        }
        i.cmp(j)
    };
    let prune = |keyed: &mut Vec<Keyed>| {
        if keyed.len() > keep {
            if keep == 0 {
                keyed.clear();
            } else {
                keyed.select_nth_unstable_by(keep - 1, cmp);
                keyed.truncate(keep);
            }
        }
    };
    let prune_at = keep.saturating_mul(2).saturating_add(PRUNE_SLACK);
    let mut keyed: Vec<Keyed> = Vec::new();
    for (at, node) in items.enumerate() {
        let Some(node) = matches(node)? else { continue };
        matched += 1;
        let target = FilterNode::with_cells(model, node, cells_ref);
        let keys = opts
            .orderby
            .iter()
            .map(|(e, _)| filter::evaluate_value(e, &target))
            .collect::<Result<Vec<_>, _>>()
            .map_err(invalid)?;
        keyed.push((keys, at, target.node));
        if keyed.len() >= prune_at {
            prune(&mut keyed);
        }
    }
    prune(&mut keyed);
    keyed.sort_unstable_by(cmp);
    Ok((keyed.into_iter().map(|(_, _, n)| n).collect(), matched))
}

/// The select/expand part of a context URL, e.g.
/// `(Name,Hierarchies(Name,Elements+(Name)))`.
pub(crate) fn select_expand_context(t: &str, opts: &QueryOptions, depth: usize) -> String {
    // Native view axes: `Columns/Subset(...)`; collections keep the type cast.
    let mut axis_items = Vec::new();
    let split;
    let opts = match t {
        "View" | "NativeView" => match view_axis_expands(opts) {
            Ok((axes, rest)) => {
                for a in axes {
                    let target = if a.nav == "Subset" { "Subset" } else { "Element" };
                    let inner = match is_reference(&a.options) {
                        true => String::new(),
                        false => select_expand_context(target, &a.options, depth + 1),
                    };
                    let cast = if a.typed && t == "View" {
                        format!("{}/", crate::compat::type_name("NativeView"))
                    } else {
                        String::new()
                    };
                    axis_items.push(format!("{cast}{}/{}{inner}", a.axis, a.nav));
                }
                split = rest;
                &split
            }
            Err(_) => opts,
        },
        _ => opts,
    };
    let mut items: Vec<String> = opts.select.clone().unwrap_or_default().into_iter().filter(|s| s != "*").collect();
    // The reference server lists selected properties in metadata order.
    let declared = declared_props(t);
    if !declared.is_empty() {
        items.sort_by_key(|s| declared.iter().position(|d| d.eq_ignore_ascii_case(s)).unwrap_or(usize::MAX));
    }
    // Every property selected: `*` in the context, as on the reference
    // server (`Elements(*)`).
    if opts.select.as_ref().is_some_and(|s| s.iter().any(|x| x == "*")) {
        items.insert(0, "*".into());
    }
    let mut navs = Vec::new();
    if let Ok(expands) = expand_items_for(t, opts) {
        for (prop, nested) in expands {
            let inner = select_expand_context(nav_target_type(t, prop), &nested, depth + 1);
            if inner.is_empty() {
                navs.push(prop.to_string());
            } else if depth >= 1 {
                navs.push(format!("{prop}+{inner}"));
            } else {
                navs.push(format!("{prop}{inner}"));
            }
        }
    }
    // A member's display properties are declared after its navigation
    // properties.
    let at = match t {
        "Member" => items.iter().position(|i| i.to_ascii_lowercase().starts_with("displayinfo")).unwrap_or(items.len()),
        _ => items.len(),
    };
    items.splice(at..at, navs);
    items.extend(axis_items);
    if items.is_empty() {
        String::new()
    } else {
        format!("({})", items.join(","))
    }
}

/// Structural properties in metadata order, where the reference server's order differs from
/// what clients typically request.
fn declared_props(t: &str) -> &'static [&'static str] {
    match t {
        "Element" => &["Name", "UniqueName", "Type", "Level", "Index", "Attributes"],
        "Member" => &[
            "Name",
            "UniqueName",
            "Type",
            "Ordinal",
            "IsPlaceholder",
            "Weight",
            "Attributes",
            "DisplayInfo",
            "DisplayInfoAbove",
        ],
        "Subset" => &["Name", "UniqueName", "Expression", "Attributes", "Alias"],
        "Level" => &["Number", "Name", "UniqueName", "Cardinality", "Type", "Attributes"],
        "User" => &["Name", "FriendlyName", "Password", "Type", "IsActive", "Enabled"],
        "Cell" => &[
            "Ordinal",
            "Status",
            "Value",
            "FormatString",
            "FormattedValue",
            "Updateable",
            "RuleDerived",
            "Annotated",
            "Consolidated",
        ],
        _ => &[],
    }
}

/// Entity type of a collection resource.
pub(super) fn collection_type(parent: &Option<Node>, name: &str) -> &'static str {
    match parent {
        None if name.ends_with("Cubes") => "Cube",
        None => "Dimension",
        Some(p) => nav_target_type(p.type_name(), name),
    }
}

/// `../` once per path segment after the first, so `$metadata` resolves
/// against the service root (the reference server emits relative context URLs).
pub(super) fn context_prefix(segments: usize) -> String {
    "../".repeat(segments.saturating_sub(1))
}
