//! Staging: an operation applied to a model, with the control objects
//! (security, properties, locks) kept in step and the writes validated.

use super::*;

pub(super) fn dim_mut<'a>(model: &'a mut Model, name: &str) -> Result<&'a mut Dimension> {
    if is_attribute_object(name) {
        return Err(Error::invalid("attribute control dimensions are maintained automatically"));
    }
    let arc = model.dimensions.get_mut(&NameKey::new(name)).ok_or_else(|| Error::not_found("Dimension", name))?;
    let d = Arc::make_mut(arc);
    d.touch();
    Ok(d)
}

/// A dimension changed in what no cell depends on (its subsets): its
/// version stays, so what was worked out over its elements (totals, rule
/// values, the places of its elements) still holds. (A process making a
/// subset for a view to read, or a client saving one, left every cube over
/// the dimension to be worked out again: a trial balance read by a process
/// took 24 s on every run against 16 ms for the same cells read by a query.)
fn dim_mut_keeping_version<'a>(model: &'a mut Model, name: &str) -> Result<&'a mut Dimension> {
    if is_attribute_object(name) {
        return Err(Error::invalid("attribute control dimensions are maintained automatically"));
    }
    let arc = model.dimensions.get_mut(&NameKey::new(name)).ok_or_else(|| Error::not_found("Dimension", name))?;
    Ok(Arc::make_mut(arc))
}

pub(super) fn hier_name(dim: &Dimension, h: &str) -> String {
    if h.is_empty() {
        dim.name().to_string()
    } else {
        h.to_string()
    }
}

pub(super) fn purge_dead(model: &Model, dimension: &str, dead: Vec<ElementId>, effects: &mut Vec<Effect>) {
    if dead.is_empty() {
        return;
    }
    for (cube, pos) in model.user_cubes_using(dimension) {
        effects.push(Effect::Purge { cube, pos, dead: dead.clone() });
    }
}

/// Removes an attribute control dimension and cube, with its rules and views.
fn forget_attribute_cube(model: &mut Model, key: &NameKey) {
    model.cubes.shift_remove(key);
    model.dimensions.shift_remove(key);
    if model.views.contains_key(key) {
        Arc::make_mut(&mut model.views).shift_remove(key);
    }
    if model.private_views.keys().any(|(_, c)| c == key) {
        Arc::make_mut(&mut model.private_views).retain(|(_, c), _| c != key);
    }
    if model.rules.shift_remove(key).is_some() {
        model.note_attribute_rules();
    }
}

/// Rebuilds (or removes) the attribute control dimension and cube of `dim`.
pub(super) fn sync_attribute_objects(model: &mut Model, dim: &str, cache_limit: usize, now: u64) -> Result<()> {
    let _ = cache_limit;
    let d = model.dimension(dim)?.clone();
    let ctrl = format!("{ATTRIBUTES_PREFIX}{}", d.name());
    let key = NameKey::new(&ctrl);
    if d.attributes().len() == 0 {
        forget_attribute_cube(model, &key);
        return Ok(());
    }
    let mut cd = Dimension::new(&ctrl)?;
    for a in d.attributes() {
        let t = if a.kind == AttributeKind::Numeric { ElementType::Numeric } else { ElementType::String };
        cd.add_element(&ctrl, &a.name, t)?;
    }
    model.dimensions.insert(key.clone(), Arc::new(cd));
    if !model.cubes.contains_key(&key) {
        model.cubes.insert(key, Arc::new(Cube::attribute_cube(d.name(), now)));
    }
    Ok(())
}

/// Stages a model change on a detached model copy (cell effects are
/// discarded): for previews such as a process's pending dimension changes.
pub fn stage_detached(model: &mut Model, op: &Op) -> Result<()> {
    let mut effects = Vec::new();
    stage(model, op, &mut effects, 1, now_ms())
}

pub(super) fn stage(model: &mut Model, op: &Op, effects: &mut Vec<Effect>, cache_limit: usize, now: u64) -> Result<()> {
    if model.has_locks() {
        check_dimension_lock(model, op)?;
    }
    // Each operation to the function of its family.
    match op {
        Op::CreateDimension { .. }
        | Op::CreateEmptyDimension { .. }
        | Op::DeleteDimension { .. }
        | Op::CreateHierarchy { .. }
        | Op::DeleteHierarchy { .. }
        | Op::AddElement { .. }
        | Op::DeleteElement { .. }
        | Op::DetachElement { .. }
        | Op::ReleaseElements { .. }
        | Op::SetHierarchyProperties { .. }
        | Op::SortDimension { .. }
        | Op::ReorderElements { .. }
        | Op::ReplaceHierarchy { .. }
        | Op::PlaceElements { .. }
        | Op::AddEdge { .. }
        | Op::DeleteEdge { .. }
        | Op::UpdateEdge { .. }
        | Op::CreateSubset { .. }
        | Op::DeleteSubset { .. }
        | Op::AddSubsetElements { .. }
        | Op::RemoveSubsetElements { .. }
        | Op::SetSubsetAll { .. }
        | Op::AddAttribute { .. }
        | Op::PlaceAttribute { .. }
        | Op::DeleteAttribute { .. }
        | Op::AddObjectAttribute { .. }
        | Op::DeleteObjectAttribute { .. }
        | Op::SetAttribute { .. } => stage_dimensions(model, op, effects, cache_limit, now),
        Op::CreateCube { .. } | Op::ClearCube { .. } | Op::DeleteCube { .. } => {
            stage_cubes(model, op, effects, cache_limit, now)
        }
        Op::CreateUser { .. }
        | Op::UpdateUser { .. }
        | Op::UserSignedIn { .. }
        | Op::CreateApiToken { .. }
        | Op::DeleteApiToken { .. }
        | Op::DeleteUser { .. }
        | Op::SetUserGroups { .. }
        | Op::CreateGroup { .. }
        | Op::DeleteGroup { .. } => stage_security(model, op, effects, cache_limit, now),
        Op::SetAnnotation { .. }
        | Op::DeleteAnnotation { .. }
        | Op::CreateSandbox { .. }
        | Op::DeleteSandbox { .. }
        | Op::SandboxWrite { .. }
        | Op::DiscardSandbox { .. }
        | Op::ShareSandbox { .. }
        | Op::CopySandbox { .. }
        | Op::CreatePrivateView { .. }
        | Op::DeletePrivateView { .. }
        | Op::PatchPrivateView { .. }
        | Op::CreatePrivateSubset { .. }
        | Op::DeletePrivateSubset { .. }
        | Op::AddPrivateSubsetElements { .. }
        | Op::RemovePrivateSubsetElements { .. } => stage_user_objects(model, op),
        Op::SetLock { .. }
        | Op::PrepareTx { .. }
        | Op::AbortTx { .. }
        | Op::CommitTx { .. }
        | Op::DecideTx { .. }
        | Op::AckTx { .. }
        | Op::ReserveData { .. }
        | Op::ReleaseData { .. }
        | Op::SetHolds { .. } => stage_locks(model, op, effects, cache_limit, now),
        Op::CreateView { .. }
        | Op::SetProcess { .. }
        | Op::PatchProcess { .. }
        | Op::DeleteProcess { .. }
        | Op::SetChore { .. }
        | Op::PatchChore { .. }
        | Op::DeleteChore { .. }
        | Op::DeleteView { .. }
        | Op::PatchView { .. }
        | Op::SetRules { .. }
        | Op::SetClusterMembership { .. }
        | Op::MoveCube { .. }
        | Op::SpilledCells { .. }
        | Op::OldValues { .. }
        | Op::AssignShard { .. }
        | Op::WriteCells { .. }
        | Op::IncrementCells { .. } => stage_objects(model, op, effects, cache_limit, now),
        // (Worked out on the model as it is here: see `publish_ops`.)
        Op::PublishSandbox { owner, name, at_revision } => {
            for op in publish_ops(model, owner, name, *at_revision)?.0 {
                stage(model, &op, effects, cache_limit, now)?;
            }
            Ok(())
        }
        // (Its addresses followed onto the model as it is here.)
        Op::Addressed { .. } => match super::transaction::followed_on(model, op) {
            Some(op) => stage(model, &op, effects, cache_limit, now),
            None => Ok(()),
        },
    }
}

/// The changes that replace hierarchy `h` of `d` as it is (see
/// [`Op::ReplaceHierarchy`]): its edges taken out, the elements not wanted
/// (or of another type) taken out, the others added, the order set, the
/// edges added.
fn hierarchy_replacement(
    d: &Dimension,
    h: &str,
    elements: Option<&[(String, ElementType)]>,
    edges: Option<&[crate::ops::HierarchyEdge]>,
) -> Result<Vec<Op>> {
    let hier = d.hierarchy_or_err(h)?;
    let (dim, hname) = (d.name().to_string(), hier.name().to_string());
    let existing: Vec<(String, ElementType)> =
        hier.members().map(|id| (d.element_name(id).to_string(), d.element_type(id))).collect();
    let edges = match (edges, elements) {
        (Some(e), _) => Some(e),
        (None, Some(_)) => Some(&[][..]),
        (None, None) => None,
    };
    let mut ops = Vec::new();
    if edges.is_some() {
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
    if let Some(list) = elements {
        let typed = |l: &[(String, ElementType)]| -> std::collections::HashMap<NameKey, ElementType> {
            l.iter().map(|(n, t)| (NameKey::new(n), *t)).collect()
        };
        let (wanted, had) = (typed(list), typed(&existing));
        for (name, t) in &existing {
            if wanted.get(&NameKey::new(name)) != Some(t) {
                ops.push(Op::DeleteElement { dimension: dim.clone(), hierarchy: hname.clone(), name: name.clone() });
            }
        }
        for (name, t) in list {
            if had.get(&NameKey::new(name)) != Some(t) {
                ops.push(Op::AddElement {
                    dimension: dim.clone(),
                    hierarchy: hname.clone(),
                    name: name.clone(),
                    element_type: *t,
                });
            }
        }
        let names = list.iter().map(|(n, _)| n.clone()).collect();
        ops.push(Op::ReorderElements { dimension: dim.clone(), hierarchy: hname.clone(), names });
    }
    for (parent, child, weight) in edges.into_iter().flatten() {
        ops.push(Op::AddEdge {
            dimension: dim.clone(),
            hierarchy: hname.clone(),
            parent: parent.clone(),
            child: child.clone(),
            weight: *weight,
        });
    }
    Ok(ops)
}

/// Stages an operation on dimensions, their hierarchies, elements, edges, subsets and attributes.
fn stage_dimensions(model: &mut Model, op: &Op, effects: &mut Vec<Effect>, cache_limit: usize, now: u64) -> Result<()> {
    match op {
        // (With its default hierarchy, or without one.)
        Op::CreateDimension { name } | Op::CreateEmptyDimension { name } => {
            let key = NameKey::new(name);
            if model.dimensions.contains_key(&key) {
                return Err(Error::exists("Dimension", name.clone()));
            }
            let made = match op {
                Op::CreateDimension { .. } => Dimension::new(name)?,
                _ => Dimension::new_empty(name)?,
            };
            model.dimensions.insert(key, Arc::new(made));
            track_control_element(model, crate::security::DIMENSIONS, name, true, effects, cache_limit, now)?;
        }
        Op::DeleteDimension { name } => {
            if is_attribute_object(name) {
                return Err(Error::invalid("attribute control dimensions are deleted with their dimension"));
            }
            if !model.user_cubes_using(name).is_empty() {
                return Err(Error::InUse(format!("Dimension '{name}' is used by a cube")));
            }
            let d = model
                .dimensions
                .shift_remove(&NameKey::new(name))
                .ok_or_else(|| Error::not_found("Dimension", name.clone()))?;
            let dkey = NameKey::new(d.name());
            if model.private_subsets.keys().any(|(_, dim, _)| *dim == dkey) {
                Arc::make_mut(&mut model.private_subsets).retain(|(_, dim, _), _| *dim != dkey);
            }
            if model.locks.keys().any(|(k, a, _)| *k > 0 && *a == dkey) {
                Arc::make_mut(&mut model.locks).retain(|(k, a, _), _| !(*k > 0 && *a == dkey));
            }
            let ctrl = NameKey::new(&format!("{ATTRIBUTES_PREFIX}{}", d.name()));
            forget_attribute_cube(model, &ctrl);
            track_control_element(model, crate::security::DIMENSIONS, name, false, effects, cache_limit, now)?;
        }
        Op::CreateHierarchy { dimension, name } => dim_mut(model, dimension)?.add_hierarchy(name)?,
        Op::DeleteHierarchy { dimension, name } => {
            let (dk, hk) = (NameKey::new(dimension), NameKey::new(name));
            if model.private_subsets.keys().any(|(_, d, h)| *d == dk && *h == hk) {
                Arc::make_mut(&mut model.private_subsets).retain(|(_, d, h), _| !(*d == dk && *h == hk));
            }
            let dead = dim_mut(model, dimension)?.remove_hierarchy(name)?;
            purge_dead(model, dimension, dead, effects);
        }
        Op::AddElement { dimension, hierarchy, name, element_type } => {
            let trim = model.trim_text;
            let d = dim_mut(model, dimension)?;
            let h = hier_name(d, hierarchy);
            let name = if trim { name.trim() } else { name };
            let replaced = d.release_retyped(&h, name, *element_type);
            let added = d.add_element(&h, name, *element_type).map(drop);
            purge_dead(model, dimension, replaced.into_iter().collect(), effects);
            added?;
        }
        Op::DetachElement { dimension, hierarchy, name } => {
            let d = dim_mut(model, dimension)?;
            let h = hier_name(d, hierarchy);
            d.detach_element(&h, name)?;
        }
        Op::ReleaseElements { dimension } => {
            let d = dim_mut(model, dimension)?;
            let dead = d.release();
            let names: Vec<NameKey> = dead.iter().map(|id| NameKey::new(d.element_name(*id))).collect();
            purge_dead(model, dimension, dead, effects);
            let dk = NameKey::new(dimension);
            if !model.locks.is_empty() && model.locks.keys().any(|(k, a, b)| *k == 2 && *a == dk && names.contains(b)) {
                Arc::make_mut(&mut model.locks).retain(|(k, a, b), _| !(*k == 2 && *a == dk && names.contains(b)));
            }
        }
        Op::DeleteElement { dimension, hierarchy, name } => {
            let d = dim_mut(model, dimension)?;
            let h = hier_name(d, hierarchy);
            if let Some(dead) = d.remove_element(&h, name)? {
                purge_dead(model, dimension, vec![dead], effects);
                let (dk, ek) = (NameKey::new(dimension), NameKey::new(name));
                if !model.locks.is_empty() && model.locks.contains_key(&(2, dk.clone(), ek.clone())) {
                    Arc::make_mut(&mut model.locks).retain(|(k, a, b), _| !(*k == 2 && *a == dk && *b == ek));
                }
            }
        }
        Op::SetHierarchyProperties { dimension, hierarchy, level_names, default_member } => {
            let d = dim_mut(model, dimension)?;
            let h = hier_name(d, hierarchy);
            d.set_hierarchy_properties(&h, level_names, Some(default_member))?;
        }
        Op::SortDimension { dimension, elements, elements_descending, components, components_descending } => {
            dim_mut(model, dimension)?.sort(elements, *elements_descending, components, *components_descending);
        }
        Op::ReplaceHierarchy { dimension, hierarchy, elements, edges } => {
            // (The edits are worked out before any is staged: a second
            // hold of the dimension kept across them copied it whole.)
            let d = model.dimension(dimension)?;
            let edits = hierarchy_replacement(d, &hier_name(d, hierarchy), elements.as_deref(), edges.as_deref())?;
            for op in edits {
                stage(model, &op, effects, cache_limit, now)?;
            }
        }
        Op::ReorderElements { dimension, hierarchy, names } => {
            let d = dim_mut(model, dimension)?;
            let h = hier_name(d, hierarchy);
            d.reorder_elements(&h, names)?;
        }
        Op::PlaceElements { dimension, hierarchy, places } => {
            let d = dim_mut(model, dimension)?;
            let h = hier_name(d, hierarchy);
            d.place_elements(&h, places)?;
        }
        Op::AddEdge { dimension, hierarchy, parent, child, weight } => {
            let d = dim_mut(model, dimension)?;
            let h = hier_name(d, hierarchy);
            if let Some(converted) = d.add_edge(&h, parent, child, *weight)? {
                // The former leaf is now consolidated: its stored numeric
                // cells can no longer be addressed.
                purge_dead(model, dimension, vec![converted], effects);
            }
        }
        Op::DeleteEdge { dimension, hierarchy, parent, child } => {
            let d = dim_mut(model, dimension)?;
            let h = hier_name(d, hierarchy);
            d.remove_edge(&h, parent, child)?;
        }
        Op::UpdateEdge { dimension, hierarchy, parent, child, weight } => {
            let d = dim_mut(model, dimension)?;
            let h = hier_name(d, hierarchy);
            d.set_edge_weight(&h, parent, child, *weight)?;
        }
        Op::CreateSubset { dimension, hierarchy, name, expression, elements } => {
            let d = dim_mut_keeping_version(model, dimension)?;
            let h = hier_name(d, hierarchy);
            let subset = crate::dimension::Subset {
                name: name.clone(),
                expression: expression.clone(),
                elements: elements.clone(),
            };
            d.add_subset(&h, subset)?;
        }
        Op::DeleteSubset { dimension, hierarchy, name } => {
            let d = dim_mut_keeping_version(model, dimension)?;
            let h = hier_name(d, hierarchy);
            d.remove_subset(&h, name)?;
        }
        Op::AddSubsetElements { dimension, hierarchy, name, elements, at } => {
            let d = dim_mut_keeping_version(model, dimension)?;
            let h = hier_name(d, hierarchy);
            d.add_subset_elements(&h, name, elements, *at)?;
        }
        Op::RemoveSubsetElements { dimension, hierarchy, name, elements, at } => {
            let d = dim_mut_keeping_version(model, dimension)?;
            let h = hier_name(d, hierarchy);
            d.remove_subset_elements(&h, name, elements.as_deref(), *at)?;
        }
        Op::SetSubsetAll { dimension, hierarchy, name } => {
            let d = dim_mut_keeping_version(model, dimension)?;
            let h = hier_name(d, hierarchy);
            d.set_subset_all(&h, name)?;
        }
        Op::PlaceAttribute { dimension, name, after } => {
            dim_mut(model, dimension)?.place_attribute(name, after)?;
            sync_attribute_objects(model, dimension, cache_limit, now)?;
        }
        Op::AddAttribute { dimension, name, kind } => {
            dim_mut(model, dimension)?.add_attribute(name, *kind)?;
            sync_attribute_objects(model, dimension, cache_limit, now)?;
        }
        Op::DeleteAttribute { dimension, name } => {
            dim_mut(model, dimension)?.remove_attribute(name)?;
            sync_attribute_objects(model, dimension, cache_limit, now)?;
        }
        Op::AddObjectAttribute { cubes, name, kind } => {
            use crate::security::*;
            ensure_security_objects(model, effects, cache_limit, now)?;
            let (objects, attrs) = if *cubes { (CUBES, CUBE_ATTRIBUTES) } else { (DIMENSIONS, DIMENSION_ATTRIBUTES) };
            if !model.dimensions.contains_key(&NameKey::new(attrs)) {
                stage(model, &Op::CreateDimension { name: attrs.into() }, effects, cache_limit, now)?;
            }
            let element_type = if *kind == AttributeKind::Numeric { ElementType::Numeric } else { ElementType::String };
            stage(
                model,
                &Op::AddElement { dimension: attrs.into(), hierarchy: String::new(), name: name.clone(), element_type },
                effects,
                cache_limit,
                now,
            )?;
            if !model.cubes.contains_key(&NameKey::new(attrs)) {
                stage(
                    model,
                    &Op::CreateCube { name: attrs.into(), dimensions: vec![objects.into(), attrs.into()] },
                    effects,
                    cache_limit,
                    now,
                )?;
            }
        }
        Op::DeleteObjectAttribute { cubes, name } => {
            use crate::security::*;
            let attrs = if *cubes { CUBE_ATTRIBUTES } else { DIMENSION_ATTRIBUTES };
            stage(
                model,
                &Op::DeleteElement { dimension: attrs.into(), hierarchy: String::new(), name: name.clone() },
                effects,
                cache_limit,
                now,
            )?;
            // The last attribute takes its cube and dimension with it.
            if model.dimension(attrs)?.default_hierarchy().is_none_or(|h| h.is_empty()) {
                stage(model, &Op::DeleteCube { name: attrs.into() }, effects, cache_limit, now)?;
                stage(model, &Op::DeleteDimension { name: attrs.into() }, effects, cache_limit, now)?;
            }
        }
        Op::SetAttribute { dimension, hierarchy, element, attribute, value } => {
            let d = dim_mut(model, dimension)?;
            let h = hier_name(d, hierarchy);
            let id = d.lookup(&h, element)?;
            let keep_zero = model.keep_attribute_zeros;
            let value = match value {
                Some(AttrValue::Text(t)) if model.trim_text => Some(AttrValue::Text(t.trim().to_string())),
                value => value.clone(),
            };
            let d = dim_mut(model, dimension)?;
            d.set_attribute(id, attribute, value, keep_zero)?;
        }
        _ => unreachable!("stage_dimensions is given only its own operations"),
    }
    Ok(())
}

/// Stages an operation on cubes made, cleared and deleted.
fn stage_cubes(model: &mut Model, op: &Op, effects: &mut Vec<Effect>, cache_limit: usize, now: u64) -> Result<()> {
    match op {
        Op::CreateCube { name, dimensions } => {
            validate_name("Cube", name)?;
            let key = NameKey::new(name);
            if model.cubes.contains_key(&key) {
                return Err(Error::exists("Cube", name.clone()));
            }
            if dimensions.len() < 2 {
                return Err(Error::invalid("a cube needs at least two dimensions"));
            }
            let mut seen = rustc_hash::FxHashSet::default();
            let mut names = Vec::with_capacity(dimensions.len());
            let mut caps = Vec::with_capacity(dimensions.len());
            for d in dimensions {
                let dim = model.dimension(d)?;
                if !seen.insert(NameKey::new(d)) {
                    return Err(Error::invalid(format!("dimension '{d}' used twice in cube '{name}'")));
                }
                names.push(dim.name().to_string());
                caps.push(dim.id_capacity());
            }
            model.cubes.insert(key, Arc::new(Cube::new(name, names, &caps, cache_limit, now)));
            track_control_element(model, crate::security::CUBES, name, true, effects, cache_limit, now)?;
        }
        Op::ClearCube { cube } => {
            let c = model.cube(cube)?.clone();
            if c.attribute_dimension().is_some() {
                return Err(Error::invalid("attribute cubes are cleared through their attributes"));
            }
            if model.has_locks() {
                let dims = model.cube_dims(&c)?;
                check_cell_locks(model, &c, &dims, &[])?;
            }
            effects.push(Effect::Clear { cube: c });
        }
        Op::DeleteCube { name } => {
            if is_attribute_object(name) {
                return Err(Error::invalid("attribute control cubes are deleted with their dimension"));
            }
            let key = NameKey::new(name);
            model.cubes.shift_remove(&key).ok_or_else(|| Error::not_found("Cube", name.clone()))?;
            model.rules.shift_remove(&key);
            if model.views.contains_key(&key) {
                Arc::make_mut(&mut model.views).shift_remove(&key);
            }
            if model.holds.keys().any(|(_, c)| *c == key) {
                Arc::make_mut(&mut model.holds).retain(|(_, c), _| *c != key);
            }
            if model.sandboxes.values().any(|s| s.has_cube(name)) {
                for s in Arc::make_mut(&mut model.sandboxes).values_mut().filter(|s| s.has_cube(name)) {
                    Arc::make_mut(s).forget_cube(name);
                }
            }
            if model.locks.keys().any(|(k, a, _)| *k == 0 && *a == key) {
                Arc::make_mut(&mut model.locks).retain(|(k, a, _), _| !(*k == 0 && *a == key));
            }
            if model.reservations.iter().any(|r| NameKey::new(&r.cube) == key) {
                Arc::make_mut(&mut model.reservations).retain(|r| NameKey::new(&r.cube) != key);
            }
            if model.private_views.keys().any(|(_, c)| *c == key) {
                Arc::make_mut(&mut model.private_views).retain(|(_, c), _| *c != key);
            }
            if model.annotations.any_in(name) {
                Arc::make_mut(&mut model.annotations).remove_cube(name);
            }
            track_control_element(model, crate::security::CUBES, name, false, effects, cache_limit, now)?;
            // Its drill rules go with it.
            let drill = crate::drill::rules_cube(name);
            if !name.starts_with(crate::drill::CUBE_PREFIX) && model.cubes.contains_key(&NameKey::new(&drill)) {
                stage(model, &Op::DeleteCube { name: drill }, effects, cache_limit, now)?;
            }
        }
        _ => unreachable!("stage_cubes is given only its own operations"),
    }
    Ok(())
}

/// Stages an operation on users, their tokens and groups.
fn stage_security(model: &mut Model, op: &Op, effects: &mut Vec<Effect>, cache_limit: usize, now: u64) -> Result<()> {
    match op {
        Op::CreateUser { name, friendly_name, password_hash, enabled } => {
            ensure_security_objects(model, effects, cache_limit, now)?;
            validate_name("User", name)?;
            if model.users.contains_key(&NameKey::new(name)) {
                return Err(Error::exists("User", name.clone()));
            }
            stage(
                model,
                &Op::AddElement {
                    dimension: crate::security::CLIENTS.into(),
                    hierarchy: String::new(),
                    name: name.clone(),
                    element_type: ElementType::Numeric,
                },
                effects,
                cache_limit,
                now,
            )?;
            Arc::make_mut(&mut model.users).insert(
                NameKey::new(name),
                crate::security::UserInfo {
                    name: name.clone(),
                    friendly_name: friendly_name.clone().unwrap_or_else(|| name.clone()),
                    enabled: *enabled,
                    password_hash: password_hash.clone(),
                    tokens: Vec::new(),
                    password_set_ms: password_hash.is_some().then_some(now),
                    earlier_passwords: Vec::new(),
                    last_active_ms: now,
                },
            );
            ensure_property_cubes(model, effects, cache_limit, now)?;
            if password_hash.is_some() {
                let ts = crate::reservation::timestamp(now / 1000);
                write_client_property(model, effects, name, "PasswordLastTimeUpdated", CellValue::String(ts))?;
            }
            if !*enabled {
                write_client_property(model, effects, name, "IsDisabled", CellValue::Number(1.0))?;
            }
        }
        Op::UpdateUser { name, friendly_name, password_hash, enabled, earlier_kept } => {
            let u = Arc::make_mut(&mut model.users)
                .get_mut(&NameKey::new(name))
                .ok_or_else(|| Error::not_found("User", name.clone()))?;
            if let Some(f) = friendly_name {
                u.friendly_name = f.clone();
            }
            if let Some(h) = password_hash {
                if let Some(before) = u.password_hash.replace(h.clone()) {
                    u.earlier_passwords.insert(0, before);
                }
                u.earlier_passwords.truncate(*earlier_kept as usize);
                u.password_set_ms = Some(now);
                u.last_active_ms = u.last_active_ms.max(now);
            }
            if let Some(e) = enabled {
                // (Enabled again: in use from now, not disabled again at its
                // next sign-in for the days it was not used.)
                if *e && !u.enabled {
                    u.last_active_ms = u.last_active_ms.max(now);
                }
                u.enabled = *e;
            }
            if password_hash.is_some() {
                let ts = crate::reservation::timestamp(now / 1000);
                write_client_property(model, effects, name, "PasswordLastTimeUpdated", CellValue::String(ts))?;
            }
            if let Some(e) = enabled {
                write_client_property(
                    model,
                    effects,
                    name,
                    "IsDisabled",
                    CellValue::Number(if *e { 0.0 } else { 1.0 }),
                )?;
            }
        }
        Op::UserSignedIn { name } => {
            let u = Arc::make_mut(&mut model.users)
                .get_mut(&NameKey::new(name))
                .ok_or_else(|| Error::not_found("User", name.clone()))?;
            u.last_active_ms = u.last_active_ms.max(now);
        }
        Op::CreateApiToken { user, token } => {
            let u = Arc::make_mut(&mut model.users)
                .get_mut(&NameKey::new(user))
                .ok_or_else(|| Error::not_found("User", user.clone()))?;
            if token.name.trim().is_empty() {
                return Err(Error::invalid("a token needs a name"));
            }
            if u.tokens.iter().any(|t| t.id == token.id) {
                return Err(Error::exists("Token", token.id.clone()));
            }
            u.tokens.push(token.clone());
        }
        Op::DeleteApiToken { user, id } => {
            let u = Arc::make_mut(&mut model.users)
                .get_mut(&NameKey::new(user))
                .ok_or_else(|| Error::not_found("User", user.clone()))?;
            let before = u.tokens.len();
            u.tokens.retain(|t| t.id != *id);
            if u.tokens.len() == before {
                return Err(Error::not_found("Token", id.clone()));
            }
        }
        Op::DeleteUser { name } => {
            let key = NameKey::new(name);
            let u = Arc::make_mut(&mut model.users)
                .shift_remove(&key)
                .ok_or_else(|| Error::not_found("User", name.clone()))?;
            if model.holds.keys().any(|(u, _)| *u == key) {
                Arc::make_mut(&mut model.holds).retain(|(u, _), _| *u != key);
            }
            if model.sandboxes.keys().any(|(u, _)| *u == key) {
                Arc::make_mut(&mut model.sandboxes).retain(|(u, _), _| *u != key);
            }
            if model.private_views.keys().any(|(u, _)| *u == key) {
                Arc::make_mut(&mut model.private_views).retain(|(u, _), _| *u != key);
            }
            if model.private_subsets.keys().any(|(u, _, _)| *u == key) {
                Arc::make_mut(&mut model.private_subsets).retain(|(u, _, _), _| *u != key);
            }
            if model.reservations.iter().any(|r| NameKey::new(&r.user) == key) {
                Arc::make_mut(&mut model.reservations).retain(|r| NameKey::new(&r.user) != key);
            }
            stage(
                model,
                &Op::DeleteElement {
                    dimension: crate::security::CLIENTS.into(),
                    hierarchy: String::new(),
                    name: u.name,
                },
                effects,
                cache_limit,
                now,
            )?;
        }
        Op::SetUserGroups { user, groups } => {
            use crate::security::*;
            let clients = model.dimension(CLIENTS)?.clone();
            let gdim = model.dimension(GROUPS)?.clone();
            let ch = clients.default_hierarchy().ok_or_else(|| Error::not_found("Hierarchy", CLIENTS))?;
            let gh = gdim.default_hierarchy().ok_or_else(|| Error::not_found("Hierarchy", GROUPS))?;
            let uid = clients.lookup_in(ch, user).map_err(|_| Error::not_found("User", user.clone()))?;
            let mut wanted = Vec::new();
            for g in groups {
                wanted.push(gdim.lookup_in(gh, g).map_err(|_| Error::not_found("Group", g.clone()))?);
            }
            // Only the cells that change: clear memberships that go, set the
            // ones that come (models can have thousands of groups).
            let mut current = Vec::new();
            model.cube(CLIENT_GROUPS)?.with_store(|store| {
                store.for_each_text(|k, v| {
                    if k[0] == uid && !v.is_empty() {
                        current.push(k[1]);
                    }
                });
            });
            let mut cells: Vec<CellWrite> = current
                .iter()
                .filter(|g| !wanted.contains(g))
                .map(|&g| CellWrite { coords: vec![uid, g], value: CellValue::String(String::new()) })
                .collect();
            cells.extend(wanted.iter().filter(|g| !current.contains(g)).map(|&g| CellWrite {
                coords: vec![uid, g],
                value: CellValue::String(gdim.element_name(g).to_string()),
            }));
            if cells.is_empty() {
                return Ok(());
            }
            let (cube, writes) = validate_writes(model, CLIENT_GROUPS, &cells, false)?;
            effects.push(Effect::Writes { cube, writes });
        }
        Op::CreateGroup { name } => {
            ensure_security_objects(model, effects, cache_limit, now)?;
            validate_name("Group", name)?;
            stage(
                model,
                &Op::AddElement {
                    dimension: crate::security::GROUPS.into(),
                    hierarchy: String::new(),
                    name: name.clone(),
                    element_type: ElementType::String,
                },
                effects,
                cache_limit,
                now,
            )
            .map_err(|e| match e {
                Error::AlreadyExists { .. } => Error::exists("Group", name.clone()),
                other => other,
            })?;
        }
        Op::DeleteGroup { name } => {
            if crate::security::DEFAULT_GROUPS.iter().any(|g| g.eq_ignore_ascii_case(name)) {
                return Err(Error::invalid(format!("the built-in group '{name}' cannot be deleted")));
            }
            stage(
                model,
                &Op::DeleteElement {
                    dimension: crate::security::GROUPS.into(),
                    hierarchy: String::new(),
                    name: name.clone(),
                },
                effects,
                cache_limit,
                now,
            )
            .map_err(|e| match e {
                Error::NotFound { .. } => Error::not_found("Group", name.clone()),
                other => other,
            })?;
        }
        _ => unreachable!("stage_security is given only its own operations"),
    }
    Ok(())
}

/// Checks a write into a sandbox against a model: the cube, and the cells
/// as they are kept.
pub(super) fn check_sandbox_write(
    model: &Model,
    owner: &str,
    name: &str,
    cube: &str,
    cells: &[CellWrite],
) -> Result<(Arc<Cube>, Writes)> {
    let c = model.cube(cube)?;
    if c.attribute_dimension().is_some() || c.name().starts_with('}') {
        return Err(Error::invalid("a sandbox holds changes to data cubes only"));
    }
    // What the base data would refuse, the sandbox refuses.
    let checked = validate_writes(model, cube, cells, false)?;
    if !model.sandboxes.contains_key(&(NameKey::new(owner), NameKey::new(name))) {
        return Err(Error::not_found("Sandbox", name.to_string()));
    }
    Ok(checked)
}

/// What publishing sandbox `name` of `owner` comes to on `model` (see
/// [`Op::PublishSandbox`]): a `WriteCells` per cube of its changes that
/// still have a place, without the cells a rule calculates, and the
/// `DiscardSandbox` that empties it; with, per cube that had cells left
/// out for a rule, a line that says so. Every cell is judged on `model`
/// as it is before any of the writes: a cell the publish writes does not
/// change whether a rule calculates another it publishes.
///
/// Only a rule's cells are left out: a locked cell, a cell that has become
/// a total, a value the cell cannot take still refuse the publish whole,
/// when the writes are staged (a lock before a rule, as for a write).
///
/// (A merge into another sandbox leaves the same cells out: its writes
/// into the other sandbox are these writes.)
pub fn publish_ops(model: &Model, owner: &str, name: &str, at_revision: Option<u64>) -> Result<(Vec<Op>, Vec<String>)> {
    #[cfg(test)]
    super::transaction::PUBLISHES_WORKED_OUT.with(|n| n.set(n.get() + 1));
    let s = model
        .sandboxes
        .get(&(NameKey::new(owner), NameKey::new(name)))
        .ok_or_else(|| Error::not_found("Sandbox", name.to_string()))?;
    if at_revision.is_some_and(|at| at != s.revision()) {
        return Err(Error::invalid(format!("sandbox '{name}' was changed while it was published")));
    }
    let mut ops = Vec::new();
    let mut left_out = Vec::new();
    for (cube, cells) in s.current_changes(model) {
        let (kept, ruled, first) = leave_out_ruled(model, &cube, cells)?;
        if let Some(first) = first {
            left_out.push(format!(
                "{ruled} cells of '{cube}' of sandbox '{name}' of '{owner}', published: a rule calculates them, the first {first}"
            ));
        }
        if !kept.is_empty() {
            ops.push(Op::WriteCells { cube, cells: kept });
        }
    }
    ops.push(Op::DiscardSandbox { owner: owner.to_string(), name: name.to_string(), at_revision });
    Ok((ops, left_out))
}

/// `cells` of `cube` without those a rule of the cube calculates on
/// `model` (leaf cells: a total is left to the write to refuse), how many
/// those are and where the first is. A lock on any of them refuses them
/// all first, as it refuses a write.
fn leave_out_ruled(
    model: &Model,
    cube: &str,
    cells: Vec<CellWrite>,
) -> Result<(Vec<CellWrite>, usize, Option<String>)> {
    let c = model.cube(cube)?.clone();
    let dims = model.cube_dims(&c)?;
    if model.has_locks() {
        check_cell_locks(model, &c, &dims, &cells)?;
    }
    let compiled = model.compiled_rules(&c);
    let Some(rules) = compiled.as_deref().and_then(|r| r.as_ref().ok()) else { return Ok((cells, 0, None)) };
    let (mut kept, mut ruled, mut first) = (Vec::with_capacity(cells.len()), 0, None);
    for cell in cells {
        let leaf = !matches!(Cube::classify(&dims, &cell.coords), CellKind::ConsolidatedNumeric);
        if leaf && crate::rules::applies(model, &c, rules, &dims, &cell.coords)? {
            ruled += 1;
            first.get_or_insert_with(|| {
                let names: Vec<&str> = dims.iter().zip(&cell.coords).map(|(d, &e)| d.element_name(e)).collect();
                format!("({})", names.join(", "))
            });
        } else {
            kept.push(cell);
        }
    }
    Ok((kept, ruled, first))
}

/// Whether staging an operation copies what was written into a sandbox
/// (writes into sandboxes go into them in place, outside model changes:
/// a model change staged with such a copy is staged again if a sandbox
/// was written meanwhile).
pub(super) fn copies_sandbox_contents(op: &Op) -> bool {
    matches!(
        op,
        Op::SandboxWrite { .. }
            | Op::DiscardSandbox { .. }
            | Op::PublishSandbox { .. }
            | Op::ShareSandbox { .. }
            | Op::CopySandbox { .. }
            | Op::DeleteCube { .. }
    )
}

/// Stages an operation on what users keep of their own: annotations, sandboxes, private views and subsets.
// (Nothing of these touches cells or the control objects.)
fn stage_user_objects(model: &mut Model, op: &Op) -> Result<()> {
    match op {
        Op::SetAnnotation { annotation } => {
            let c = model.cube(&annotation.cube)?.clone();
            let dims = model.cube_dimensions(&c)?;
            if annotation.coords.len() != dims.len() {
                return Err(Error::invalid("No element specified for at least one of the dimensions in the cube!"));
            }
            for (d, e) in dims.iter().zip(&annotation.coords) {
                if d.element(*e).is_none() {
                    return Err(Error::not_found("Element", format!("{} #{e}", d.name())));
                }
            }
            if annotation.id.is_empty() {
                return Err(Error::invalid("an annotation needs an id"));
            }
            let mut a = annotation.clone();
            a.cube = c.name().to_string();
            Arc::make_mut(&mut model.annotations).set(a);
        }
        Op::DeleteAnnotation { id } => {
            if model.annotations.get(id).is_none() {
                return Err(Error::not_found("Annotation", id.clone()));
            }
            Arc::make_mut(&mut model.annotations).remove(id);
        }
        Op::CreateSandbox { owner, name } => {
            validate_name("Sandbox", name)?;
            let key = (NameKey::new(owner), NameKey::new(name));
            if model.sandboxes.contains_key(&key) {
                return Err(Error::exists("Sandbox", name.clone()));
            }
            let owned = model.sandboxes.keys().filter(|(o, _)| *o == key.0).count();
            if owned >= crate::sandbox::MAX_SANDBOXES_PER_USER {
                return Err(Error::invalid(format!(
                    "a user may have at most {} sandboxes",
                    crate::sandbox::MAX_SANDBOXES_PER_USER
                )));
            }
            Arc::make_mut(&mut model.sandboxes).insert(key, Arc::new(crate::sandbox::Sandbox::new(owner, name)));
        }
        Op::DeleteSandbox { owner, name } => {
            Arc::make_mut(&mut model.sandboxes)
                .shift_remove(&(NameKey::new(owner), NameKey::new(name)))
                .ok_or_else(|| Error::not_found("Sandbox", name.clone()))?;
        }
        Op::SandboxWrite { owner, name, cube, cells } => {
            let (cube, writes) = check_sandbox_write(model, owner, name, cube, cells)?;
            let key = (NameKey::new(owner), NameKey::new(name));
            let target = &model.sandboxes[&key];
            let held = crate::sandbox::held_cells(model, owner);
            let adding = target.new_cells(cube.name(), &writes, crate::sandbox::room(model, held));
            crate::sandbox::check_share(model, owner, held, adding)?;
            // (Taken out while it is written: the model is read meanwhile.)
            let mut s = std::mem::take(Arc::make_mut(&mut model.sandboxes).get_mut(&key).expect("checked above"));
            Arc::make_mut(&mut s).write(model, &cube, &writes);
            Arc::make_mut(&mut model.sandboxes)[&key] = s;
        }
        Op::DiscardSandbox { owner, name, at_revision } => {
            let s = Arc::make_mut(&mut model.sandboxes)
                .get_mut(&(NameKey::new(owner), NameKey::new(name)))
                .ok_or_else(|| Error::not_found("Sandbox", name.clone()))?;
            if at_revision.is_some_and(|at| at != s.revision()) {
                return Err(Error::invalid(format!("sandbox '{name}' was changed while it was published")));
            }
            Arc::make_mut(s).discard();
        }
        Op::ShareSandbox { owner, name, users } => {
            for u in users {
                if !model.users.contains_key(&NameKey::new(u)) {
                    return Err(Error::not_found("User", u.clone()));
                }
            }
            let s = Arc::make_mut(&mut model.sandboxes)
                .get_mut(&(NameKey::new(owner), NameKey::new(name)))
                .ok_or_else(|| Error::not_found("Sandbox", name.clone()))?;
            Arc::make_mut(s).shared_with = users.clone();
        }
        Op::CopySandbox { owner, name, to_owner, to_name } => {
            validate_name("Sandbox", to_name)?;
            let source = model
                .sandboxes
                .get(&(NameKey::new(owner), NameKey::new(name)))
                .ok_or_else(|| Error::not_found("Sandbox", name.clone()))?
                .clone();
            let key = (NameKey::new(to_owner), NameKey::new(to_name));
            if model.sandboxes.contains_key(&key) {
                return Err(Error::exists("Sandbox", to_name.clone()));
            }
            let owned = model.sandboxes.keys().filter(|(o, _)| *o == key.0).count();
            if owned >= crate::sandbox::MAX_SANDBOXES_PER_USER {
                return Err(Error::invalid(format!(
                    "a user may have at most {} sandboxes",
                    crate::sandbox::MAX_SANDBOXES_PER_USER
                )));
            }
            let held = crate::sandbox::held_cells(model, to_owner);
            crate::sandbox::check_share(model, to_owner, held, source.changed_cells())?;
            Arc::make_mut(&mut model.sandboxes).insert(key, Arc::new(source.copy_for(to_owner, to_name)));
        }
        Op::CreatePrivateView { user, cube, view } => {
            let c = model.cube(cube)?.clone();
            validate_name("View", &view.name)?;
            if model.private_view(user, &c, &view.name).is_ok() {
                return Err(Error::exists("View", view.name.clone()));
            }
            if let crate::view::ViewKind::Native(n) = &view.kind {
                n.check(model, &c)?;
            }
            Arc::make_mut(&mut model.private_views)
                .entry((NameKey::new(user), NameKey::new(c.name())))
                .or_default()
                .insert(NameKey::new(&view.name), Arc::new(view.clone()));
        }
        Op::PatchPrivateView { user, cube, name, patch } => {
            let c = model.cube(cube)?.clone();
            let view = patched_view(model, &c, &*model.private_view(user, &c, name)?, patch)?;
            Arc::make_mut(&mut model.private_views)
                .entry((NameKey::new(user), NameKey::new(c.name())))
                .or_default()
                .insert(NameKey::new(&view.name), Arc::new(view));
        }
        Op::DeletePrivateView { user, cube, name } => {
            let c = model.cube(cube)?.clone();
            let key = (NameKey::new(user), NameKey::new(c.name()));
            let pv = Arc::make_mut(&mut model.private_views);
            let views = pv.get_mut(&key).ok_or_else(|| Error::not_found("View", name.clone()))?;
            views.shift_remove(&NameKey::new(name)).ok_or_else(|| Error::not_found("View", name.clone()))?;
            if views.is_empty() {
                pv.shift_remove(&key);
            }
        }
        Op::CreatePrivateSubset { user, dimension, hierarchy, name, expression, elements } => {
            validate_name("Subset", name)?;
            let d = model.dimension(dimension)?.clone();
            let h = d.hierarchy_or_err(&hier_name(&d, hierarchy))?;
            for e in elements {
                d.lookup_in(h, e)?;
            }
            let map = Arc::make_mut(&mut model.private_subsets)
                .entry((NameKey::new(user), NameKey::new(d.name()), NameKey::new(h.name())))
                .or_default();
            if map.contains_key(&NameKey::new(name)) {
                return Err(Error::exists("Subset", name.clone()));
            }
            map.insert(
                NameKey::new(name),
                crate::dimension::Subset {
                    name: name.clone(),
                    expression: expression.clone(),
                    elements: elements.clone(),
                },
            );
        }
        Op::DeletePrivateSubset { user, dimension, hierarchy, name } => {
            let d = model.dimension(dimension)?.clone();
            let h = d.hierarchy_or_err(&hier_name(&d, hierarchy))?;
            let key = (NameKey::new(user), NameKey::new(d.name()), NameKey::new(h.name()));
            let ps = Arc::make_mut(&mut model.private_subsets);
            let map = ps.get_mut(&key).ok_or_else(|| Error::not_found("Subset", name.clone()))?;
            map.shift_remove(&NameKey::new(name)).ok_or_else(|| Error::not_found("Subset", name.clone()))?;
            if map.is_empty() {
                ps.shift_remove(&key);
            }
        }
        Op::AddPrivateSubsetElements { user, dimension, hierarchy, name, elements } => {
            let d = model.dimension(dimension)?.clone();
            let h = d.hierarchy_or_err(&hier_name(&d, hierarchy))?;
            for e in elements {
                d.lookup_in(h, e)?;
            }
            let key = (NameKey::new(user), NameKey::new(d.name()), NameKey::new(h.name()));
            let sub = Arc::make_mut(&mut model.private_subsets)
                .get_mut(&key)
                .and_then(|m| m.get_mut(&NameKey::new(name)))
                .ok_or_else(|| Error::not_found("Subset", name.clone()))?;
            crate::dimension::add_to_static_subset(sub, elements, None)?;
        }
        Op::RemovePrivateSubsetElements { user, dimension, hierarchy, name, elements } => {
            let d = model.dimension(dimension)?.clone();
            let h = d.hierarchy_or_err(&hier_name(&d, hierarchy))?;
            let key = (NameKey::new(user), NameKey::new(d.name()), NameKey::new(h.name()));
            let sub = Arc::make_mut(&mut model.private_subsets)
                .get_mut(&key)
                .and_then(|m| m.get_mut(&NameKey::new(name)))
                .ok_or_else(|| Error::not_found("Subset", name.clone()))?;
            sub.elements = crate::dimension::kept_in_static_subset(&d, h, sub, elements.as_deref())?;
        }
        _ => unreachable!("stage_user_objects is given only its own operations"),
    }
    Ok(())
}

/// Stages an operation on locks, two-phase transactions, data reservations and consolidation holds.
fn stage_locks(model: &mut Model, op: &Op, effects: &mut Vec<Effect>, cache_limit: usize, now: u64) -> Result<()> {
    match op {
        Op::SetLock { target, owner } => {
            let target = match target {
                LockTarget::Cube(c) => LockTarget::Cube(model.cube(c)?.name().to_string()),
                LockTarget::Dimension(d) => LockTarget::Dimension(model.dimension(d)?.name().to_string()),
                LockTarget::Element { dimension, element } => {
                    let d = model.dimension(dimension)?;
                    let id = d
                        .default_hierarchy()
                        .and_then(|h| d.lookup_in(h, element).ok())
                        .ok_or_else(|| Error::not_found("Element", element.clone()))?;
                    LockTarget::Element { dimension: d.name().to_string(), element: d.element_name(id).to_string() }
                }
            };
            record_lock(model, &target, owner.as_deref(), effects, cache_limit, now)?;
            match owner {
                Some(o) => {
                    Arc::make_mut(&mut model.locks).insert(target.key(), (target, o.clone()));
                }
                None => {
                    if model.locks.contains_key(&target.key()) {
                        Arc::make_mut(&mut model.locks).shift_remove(&target.key());
                    }
                }
            }
        }
        Op::PrepareTx { txid, shard, writes } => {
            Arc::make_mut(&mut model.prepared).insert(
                (txid.clone(), *shard),
                checkpoint::PreparedTx { shard: *shard, writes: writes.clone(), since_ms: now },
            );
        }
        Op::AbortTx { txid, shard } => {
            let key = (txid.clone(), *shard);
            if model.prepared.contains_key(&key) {
                Arc::make_mut(&mut model.prepared).remove(&key);
            }
        }
        Op::CommitTx { txid, shard } => {
            let key = (txid.clone(), *shard);
            let Some(p) = model.prepared.get(&key).cloned() else { return Ok(()) };
            Arc::make_mut(&mut model.prepared).remove(&key);
            twophase::stage_commit(model, &p, effects)?;
        }
        Op::DecideTx { txid, commit, shards } => match model.decisions.get(txid) {
            Some(d) if d != commit => {
                return Err(Error::invalid(format!(
                    "transaction {txid} was already {}",
                    if *d { "committed" } else { "aborted" }
                )))
            }
            Some(_) => {}
            None if !*commit && twophase::decision_may_be_gone(model, txid) => {
                return Err(Error::invalid(format!(
                    "transaction {txid} is older than the decisions kept: whether it was committed is not known, and no abort is recorded for it"
                )))
            }
            None => twophase::decide(model, txid, *commit, shards),
        },
        Op::AckTx { acks } => twophase::acknowledged(model, acks),
        Op::ReserveData { cube, user, address, force, time } => {
            let address = reservation_address(model, cube, address)?;
            let c = model.cube(cube)?.name().to_string();
            let user =
                model.user(user).map(|u| u.name.clone()).ok_or_else(|| Error::not_found("User", user.clone()))?;
            let shared = model.reservation_mode(&c) == crate::reservation::Mode::RequiredShared;
            let dims = model.cube_dimensions(model.cube(&c)?)?;
            let theirs = |r: &crate::reservation::Reservation| {
                NameKey::new(&r.cube) == NameKey::new(&c)
                    && NameKey::new(&r.user) != NameKey::new(&user)
                    && r.overlaps(&dims, &address)
            };
            if !shared && model.reservations.iter().any(theirs) {
                if !*force {
                    return Err(Error::invalid("the slice is reserved by another user"));
                }
                Arc::make_mut(&mut model.reservations).retain(|r| !theirs(r));
            }
            let mine = |r: &crate::reservation::Reservation| {
                NameKey::new(&r.cube) == NameKey::new(&c)
                    && NameKey::new(&r.user) == NameKey::new(&user)
                    && r.same_address(&address)
            };
            if !model.reservations.iter().any(mine) {
                Arc::make_mut(&mut model.reservations)
                    .insert(0, crate::reservation::Reservation { cube: c, user, address, time: *time });
            }
        }
        Op::ReleaseData { cube, user, address, all } => {
            let address = reservation_address(model, cube, address)?;
            let ck = NameKey::new(model.cube(cube)?.name());
            let uk = NameKey::new(user);
            if *all {
                if model.reservations.iter().any(|r| {
                    NameKey::new(&r.cube) == ck
                        && (user.is_empty() || NameKey::new(&r.user) == uk)
                        && r.within(&address)
                }) {
                    Arc::make_mut(&mut model.reservations).retain(|r| {
                        !(NameKey::new(&r.cube) == ck
                            && (user.is_empty() || NameKey::new(&r.user) == uk)
                            && r.within(&address))
                    });
                }
            } else {
                let exact =
                    |r: &crate::reservation::Reservation| NameKey::new(&r.cube) == ck && r.same_address(&address);
                let at = model
                    .reservations
                    .iter()
                    .position(|r| exact(r) && NameKey::new(&r.user) == uk)
                    .or_else(|| model.reservations.iter().position(exact))
                    .ok_or_else(|| Error::not_found("Reservation", address.join("|")))?;
                Arc::make_mut(&mut model.reservations).remove(at);
            }
        }
        Op::SetHolds { user, cube, change } => {
            let c = model.cube(cube)?.clone();
            let dims = model.cube_dimensions(&c)?;
            let key = (NameKey::new(user), NameKey::new(cube));
            let mut holds = model.holds.get(&key).map(|h| (**h).clone()).unwrap_or_default();
            crate::spread::apply_holds(&dims, &mut holds, change)?;
            if holds.is_empty() {
                if model.holds.contains_key(&key) {
                    Arc::make_mut(&mut model.holds).shift_remove(&key);
                }
            } else {
                Arc::make_mut(&mut model.holds).insert(key, Arc::new(holds));
            }
        }
        _ => unreachable!("stage_locks is given only its own operations"),
    }
    Ok(())
}

/// `view` (of cube `c`) with the parts `patch` gives, checked on `model`.
fn patched_view(
    model: &Model,
    c: &crate::cube::Cube,
    view: &crate::view::View,
    patch: &crate::view::ViewPatch,
) -> Result<crate::view::View> {
    let mut view = view.clone();
    patch.apply(&mut view)?;
    if let crate::view::ViewKind::Native(n) = &mut view.kind {
        if patch.drop_missing {
            n.without_missing(model);
        }
        n.check(model, c)?;
    }
    Ok(view)
}

/// Stages an operation on views, processes, chores and rules; where cubes live; and cell writes.
fn stage_objects(model: &mut Model, op: &Op, effects: &mut Vec<Effect>, cache_limit: usize, now: u64) -> Result<()> {
    match op {
        Op::CreateView { cube, view } => {
            let c = model.cube(cube)?.clone();
            validate_name("View", &view.name)?;
            if model.view(&c, &view.name).is_ok() {
                return Err(Error::exists("View", view.name.clone()));
            }
            if let crate::view::ViewKind::Native(n) = &view.kind {
                n.check(model, &c)?;
            }
            Arc::make_mut(&mut model.views)
                .entry(NameKey::new(c.name()))
                .or_default()
                .insert(NameKey::new(&view.name), Arc::new(view.clone()));
        }
        Op::PatchView { cube, name, patch } => {
            let c = model.cube(cube)?.clone();
            let view = patched_view(model, &c, &*model.view(&c, name)?, patch)?;
            Arc::make_mut(&mut model.views)
                .entry(NameKey::new(c.name()))
                .or_default()
                .insert(NameKey::new(&view.name), Arc::new(view));
        }
        Op::SetProcess { process } => {
            validate_name("Process", &process.name)?;
            Arc::make_mut(&mut model.processes).insert(NameKey::new(&process.name), Arc::new(process.clone()));
            ensure_processes_dimension(model, effects, cache_limit, now)?;
            ensure_chores_dimension(model, effects, cache_limit, now)?;
            track_control_element(model, crate::security::PROCESSES, &process.name, true, effects, cache_limit, now)?;
        }
        Op::PatchProcess { name, patch } => {
            let mut p = (**model.process(name)?).clone();
            patch.apply(&mut p);
            Arc::make_mut(&mut model.processes).insert(NameKey::new(&p.name), Arc::new(p));
        }
        Op::DeleteProcess { name } => {
            Arc::make_mut(&mut model.processes)
                .shift_remove(&NameKey::new(name))
                .ok_or_else(|| Error::not_found("Process", name.clone()))?;
            track_control_element(model, crate::security::PROCESSES, name, false, effects, cache_limit, now)?;
        }
        Op::SetChore { chore } => {
            validate_name("Chore", &chore.name)?;
            for t in &chore.tasks {
                model.process(&t.process)?;
            }
            Arc::make_mut(&mut model.chores).insert(NameKey::new(&chore.name), Arc::new(chore.clone()));
            ensure_chores_dimension(model, effects, cache_limit, now)?;
            track_control_element(model, crate::security::CHORES, &chore.name, true, effects, cache_limit, now)?;
        }
        Op::PatchChore { name, patch } => {
            let mut c = (**model.chore(name)?).clone();
            for t in &patch.add_tasks {
                model.process(&t.process)?;
            }
            patch.apply(&mut c);
            Arc::make_mut(&mut model.chores).insert(NameKey::new(&c.name), Arc::new(c));
        }
        Op::DeleteChore { name } => {
            Arc::make_mut(&mut model.chores)
                .shift_remove(&NameKey::new(name))
                .ok_or_else(|| Error::not_found("Chore", name.clone()))?;
            track_control_element(model, crate::security::CHORES, name, false, effects, cache_limit, now)?;
        }
        Op::DeleteView { cube, name } => {
            let c = model.cube(cube)?.clone();
            let views = Arc::make_mut(&mut model.views)
                .get_mut(&NameKey::new(c.name()))
                .ok_or_else(|| Error::not_found("View", name.clone()))?;
            views.shift_remove(&NameKey::new(name)).ok_or_else(|| Error::not_found("View", name.clone()))?;
        }
        Op::SetRules { cube, rules } => {
            let c = model.cube(cube)?.clone();
            let key = NameKey::new(c.name());
            match rules.as_deref().filter(|r| !r.trim().is_empty()) {
                // Like the reference server, rules are stored even when they do not compile
                // (they are then inactive; the rule check action reports why).
                Some(text) => {
                    let rules = match model.rules.get(&key) {
                        Some(old) => old.revised(text),
                        None => crate::rules::CubeRules::new(text.to_string()),
                    };
                    model.rules.insert(key, rules);
                }
                None => {
                    model.rules.shift_remove(&key);
                }
            }
            if c.attribute_dimension().is_some() {
                model.note_attribute_rules();
            }
        }
        Op::SetClusterMembership { membership } => {
            model.cluster = Some(membership.clone());
        }
        Op::MoveCube { cube, staged, pages } => {
            let c = model.cube(cube)?.clone();
            let s = model.cube(staged)?.clone();
            if c.attribute_dimension().is_some() || c.dimensions() != s.dimensions() {
                return Err(Error::invalid(format!("cube '{cube}' cannot take the cells of '{staged}'")));
            }
            // The cube on its new shard, over the staging cube's cells: the
            // copy where this node holds the shard (it has applied the
            // shard's log as far as the copy goes: see
            // `Database::apply_catalog_entry`), none where it does not
            // (reads are routed away). Made already: nothing to do (the
            // record is asked for again where its answer was lost).
            if c.shard() != s.shard() {
                let mut moved = c.adopting(&s);
                moved.set_moved(Some(crate::cube::Moved {
                    staged: s.name().to_string(),
                    staged_created_ms: s.created_ms(),
                    shard: s.shard(),
                    pages: *pages,
                }));
                model.cubes.insert(NameKey::new(c.name()), Arc::new(moved));
            }
        }
        Op::SpilledCells { .. } => {
            return Err(Error::invalid("cells logged in a file of their own are applied from the log only"));
        }
        // (What cells held before a write: for reading the log only.)
        Op::OldValues { .. } => {}
        Op::AssignShard { cube, shard } => {
            let c = model.cube(cube)?.clone();
            if c.attribute_dimension().is_some() {
                return Err(Error::invalid("attribute control cubes have no shard"));
            }
            let (n, t) = c.stored_cells();
            if c.shard() != *shard && n + t > 0 {
                return Err(Error::invalid(format!(
                    "cube '{cube}' holds data; moving cubes between shards is not supported yet"
                )));
            }
            if c.shard() != *shard {
                // The cube is empty: replace it with a fresh one on the new
                // shard in this private model copy (never mutate the shared
                // cube before commit).
                let caps: Vec<usize> = c
                    .dimensions()
                    .iter()
                    .map(|d| model.dimension(d).map(|d| d.id_capacity()))
                    .collect::<Result<_>>()?;
                let mut fresh = Cube::new(c.name(), c.dimensions().to_vec(), &caps, cache_limit, c.created_ms());
                fresh.set_times(c.created_ms(), c.data_updated_ms());
                fresh.set_shard(*shard);
                model.cubes.insert(NameKey::new(c.name()), Arc::new(fresh));
            }
        }
        Op::WriteCells { cube, cells } | Op::IncrementCells { cube, cells } => {
            let c = model.cube(cube)?.clone();
            if let Some(dim) = c.attribute_dimension() {
                if op.adds() {
                    return Err(Error::invalid("attribute cells cannot be incremented"));
                }
                write_attribute_cells(model, dim, cells)?;
            } else {
                let (written, writes) = validate_writes(model, cube, cells, op.adds())?;
                effects.push(cell_effect(written, writes, op.adds()));
                if NameKey::new(cube) == NameKey::new(crate::security::CLIENT_PROPERTIES) {
                    sync_disabled_users(model, cells);
                }
            }
        }
        _ => unreachable!("stage_objects is given only its own operations"),
    }
    Ok(())
}

/// Creates the security control objects (}Clients, }Groups, }ClientGroups,
/// }Cubes, }Dimensions) if they do not exist yet.
pub(super) fn ensure_security_objects(
    model: &mut Model,
    effects: &mut Vec<Effect>,
    cache_limit: usize,
    now: u64,
) -> Result<()> {
    use crate::security::*;
    if model.dimensions.contains_key(&NameKey::new(CLIENTS)) {
        return Ok(());
    }
    let cubes: Vec<String> =
        model.cubes().filter(|c| !c.name().starts_with('}')).map(|c| c.name().to_string()).collect();
    let dims: Vec<String> =
        model.dimensions().filter(|d| !d.name().starts_with('}')).map(|d| d.name().to_string()).collect();
    let mut ops = vec![
        Op::CreateDimension { name: CLIENTS.into() },
        Op::CreateDimension { name: GROUPS.into() },
        Op::CreateDimension { name: CUBES.into() },
        Op::CreateDimension { name: DIMENSIONS.into() },
    ];
    let el = |d: &str, n: &str| Op::AddElement {
        dimension: d.into(),
        hierarchy: String::new(),
        name: n.into(),
        element_type: ElementType::Numeric,
    };
    // Group elements are strings, so security cubes (last dimension
    // }Groups) hold rights such as READ.
    ops.extend(DEFAULT_GROUPS.iter().map(|g| Op::AddElement {
        dimension: GROUPS.into(),
        hierarchy: String::new(),
        name: (*g).into(),
        element_type: ElementType::String,
    }));
    ops.extend(cubes.iter().map(|c| el(CUBES, c)));
    ops.extend(dims.iter().map(|d| el(DIMENSIONS, d)));
    for op in &ops {
        stage(model, op, effects, cache_limit, now)?;
    }
    ensure_processes_dimension(model, effects, cache_limit, now)?;
    ensure_property_cubes(model, effects, cache_limit, now)?;
    let caps: Vec<usize> =
        [CLIENTS, GROUPS].iter().map(|d| model.dimension(d).map(|d| d.id_capacity())).collect::<Result<_>>()?;
    model.cubes.insert(
        NameKey::new(CLIENT_GROUPS),
        Arc::new(Cube::new(CLIENT_GROUPS, vec![CLIENTS.into(), GROUPS.into()], &caps, cache_limit, now)),
    );
    Ok(())
}

/// Creates `}CubeProperties` and `}DimensionProperties` once security
/// objects (`}Cubes`, `}Dimensions`) exist, with the capability and
/// application security cubes.
pub(super) fn ensure_property_cubes(
    model: &mut Model,
    effects: &mut Vec<Effect>,
    cache_limit: usize,
    now: u64,
) -> Result<()> {
    use crate::security::*;
    if model.dimensions.contains_key(&NameKey::new(GROUPS)) && !model.cubes.contains_key(&NameKey::new(CAPABILITIES)) {
        for (dim, names) in [(FEATURES, FEATURE_NAMES), (PERMISSIONS, PERMISSION_NAMES)] {
            if !model.dimensions.contains_key(&NameKey::new(dim)) {
                stage(model, &Op::CreateDimension { name: dim.into() }, effects, cache_limit, now)?;
                for n in names {
                    let op = Op::AddElement {
                        dimension: dim.into(),
                        hierarchy: String::new(),
                        name: (*n).into(),
                        element_type: ElementType::String,
                    };
                    stage(model, &op, effects, cache_limit, now)?;
                }
            }
        }
        let dims = [FEATURES, PERMISSIONS, GROUPS];
        let caps: Vec<usize> =
            dims.iter().map(|d| model.dimension(d).map(|d| d.id_capacity())).collect::<Result<_>>()?;
        model.cubes.insert(
            NameKey::new(CAPABILITIES),
            Arc::new(Cube::new(CAPABILITIES, dims.iter().map(|d| d.to_string()).collect(), &caps, cache_limit, now)),
        );
    }
    if model.dimensions.contains_key(&NameKey::new(GROUPS))
        && !model.cubes.contains_key(&NameKey::new(APPLICATION_SECURITY))
    {
        if !model.dimensions.contains_key(&NameKey::new(APPLICATION_ENTRIES)) {
            stage(model, &Op::CreateDimension { name: APPLICATION_ENTRIES.into() }, effects, cache_limit, now)?;
            let op = Op::AddElement {
                dimension: APPLICATION_ENTRIES.into(),
                hierarchy: String::new(),
                name: "}applications".into(),
                element_type: ElementType::Consolidated,
            };
            stage(model, &op, effects, cache_limit, now)?;
        }
        let dims = [APPLICATION_ENTRIES, GROUPS];
        let caps: Vec<usize> =
            dims.iter().map(|d| model.dimension(d).map(|d| d.id_capacity())).collect::<Result<_>>()?;
        model.cubes.insert(
            NameKey::new(APPLICATION_SECURITY),
            Arc::new(Cube::new(
                APPLICATION_SECURITY,
                dims.iter().map(|d| d.to_string()).collect(),
                &caps,
                cache_limit,
                now,
            )),
        );
    }
    if model.dimensions.contains_key(&NameKey::new(CLIENTS))
        && !model.cubes.contains_key(&NameKey::new(CLIENT_PROPERTIES))
    {
        if !model.dimensions.contains_key(&NameKey::new(CLIENT_PROPERTIES)) {
            stage(model, &Op::CreateDimension { name: CLIENT_PROPERTIES.into() }, effects, cache_limit, now)?;
            for (n, numeric) in CLIENT_PROPERTY_NAMES {
                let op = Op::AddElement {
                    dimension: CLIENT_PROPERTIES.into(),
                    hierarchy: String::new(),
                    name: (*n).into(),
                    element_type: if *numeric { ElementType::Numeric } else { ElementType::String },
                };
                stage(model, &op, effects, cache_limit, now)?;
            }
        }
        let dims = [CLIENTS, CLIENT_PROPERTIES];
        let caps: Vec<usize> =
            dims.iter().map(|d| model.dimension(d).map(|d| d.id_capacity())).collect::<Result<_>>()?;
        model.cubes.insert(
            NameKey::new(CLIENT_PROPERTIES),
            Arc::new(Cube::new(
                CLIENT_PROPERTIES,
                dims.iter().map(|d| d.to_string()).collect(),
                &caps,
                cache_limit,
                now,
            )),
        );
    }
    if model.dimensions.contains_key(&NameKey::new(DIMENSIONS))
        && !model.cubes.contains_key(&NameKey::new(HIERARCHY_PROPERTIES))
    {
        let add = |dimension: &str, name: String, element_type| Op::AddElement {
            dimension: dimension.into(),
            hierarchy: String::new(),
            name,
            element_type,
        };
        if !model.dimensions.contains_key(&NameKey::new(HIERARCHIES)) {
            stage(model, &Op::CreateDimension { name: HIERARCHIES.into() }, effects, cache_limit, now)?;
            stage(model, &add(HIERARCHIES, "hierarchy0".into(), ElementType::Numeric), effects, cache_limit, now)?;
        }
        if !model.dimensions.contains_key(&NameKey::new(HIERARCHY_PROPERTIES)) {
            stage(model, &Op::CreateDimension { name: HIERARCHY_PROPERTIES.into() }, effects, cache_limit, now)?;
            stage(
                model,
                &add(HIERARCHY_PROPERTIES, "defaultMember".into(), ElementType::String),
                effects,
                cache_limit,
                now,
            )?;
            for i in 0..HIERARCHY_LEVELS {
                stage(
                    model,
                    &add(HIERARCHY_PROPERTIES, format!("level{i:03}"), ElementType::String),
                    effects,
                    cache_limit,
                    now,
                )?;
            }
            stage(
                model,
                &add(HIERARCHY_PROPERTIES, "LevelsToHierarchize".into(), ElementType::Numeric),
                effects,
                cache_limit,
                now,
            )?;
        }
        let dims = [DIMENSIONS, HIERARCHIES, HIERARCHY_PROPERTIES];
        let caps: Vec<usize> =
            dims.iter().map(|d| model.dimension(d).map(|d| d.id_capacity())).collect::<Result<_>>()?;
        model.cubes.insert(
            NameKey::new(HIERARCHY_PROPERTIES),
            Arc::new(Cube::new(
                HIERARCHY_PROPERTIES,
                dims.iter().map(|d| d.to_string()).collect(),
                &caps,
                cache_limit,
                now,
            )),
        );
    }
    for (cube, objects, names) in
        [(CUBE_PROPERTIES, CUBES, CUBE_PROPERTY_NAMES), (DIMENSION_PROPERTIES, DIMENSIONS, DIMENSION_PROPERTY_NAMES)]
    {
        if !model.dimensions.contains_key(&NameKey::new(objects)) || model.cubes.contains_key(&NameKey::new(cube)) {
            continue;
        }
        if !model.dimensions.contains_key(&NameKey::new(cube)) {
            stage(model, &Op::CreateDimension { name: cube.into() }, effects, cache_limit, now)?;
            for n in names {
                let op = Op::AddElement {
                    dimension: cube.into(),
                    hierarchy: String::new(),
                    name: (*n).into(),
                    element_type: ElementType::String,
                };
                stage(model, &op, effects, cache_limit, now)?;
            }
        }
        let caps: Vec<usize> =
            [objects, cube].iter().map(|d| model.dimension(d).map(|d| d.id_capacity())).collect::<Result<_>>()?;
        model.cubes.insert(
            NameKey::new(cube),
            Arc::new(Cube::new(cube, vec![objects.into(), cube.into()], &caps, cache_limit, now)),
        );
    }
    Ok(())
}

/// A reservation address with canonical element names (empty: any element).
pub(super) fn reservation_address(model: &Model, cube: &str, address: &[String]) -> Result<Vec<String>> {
    let c = model.cube(cube)?;
    let dims = model.cube_dimensions(c)?;
    if dims.len() != address.len() {
        return Err(Error::invalid("Wrong Number of Dimension Elements."));
    }
    dims.iter()
        .zip(address)
        .map(|(d, e)| {
            if e.is_empty() {
                return Ok(String::new());
            }
            let id = d
                .default_hierarchy()
                .and_then(|h| d.lookup_in(h, e).ok())
                .ok_or_else(|| Error::not_found("Element", e.clone()))?;
            Ok(d.element_name(id).to_string())
        })
        .collect()
}

/// Writes a user's `}ClientProperties` cell (when the cube exists).
pub(super) fn write_client_property(
    model: &mut Model,
    effects: &mut Vec<Effect>,
    user: &str,
    prop: &str,
    value: CellValue,
) -> Result<()> {
    use crate::security::{CLIENTS, CLIENT_PROPERTIES};
    if model.cube(CLIENT_PROPERTIES).is_err() {
        return Ok(());
    }
    let id = |d: &str, e: &str| -> Option<ElementId> {
        let d = model.dimension(d).ok()?;
        d.default_hierarchy().and_then(|h| d.lookup_in(h, e).ok())
    };
    let (Some(u), Some(p)) = (id(CLIENTS, user), id(CLIENT_PROPERTIES, prop)) else { return Ok(()) };
    let (cube, writes) = validate_writes(model, CLIENT_PROPERTIES, &[CellWrite { coords: vec![u, p], value }], false)?;
    effects.push(Effect::Writes { cube, writes });
    Ok(())
}

/// `IsDisabled` written in `}ClientProperties` disables or enables the user.
pub(super) fn sync_disabled_users(model: &mut Model, cells: &[CellWrite]) {
    use crate::security::{CLIENTS, CLIENT_PROPERTIES};
    let (Ok(clients), Ok(props)) = (model.dimension(CLIENTS), model.dimension(CLIENT_PROPERTIES)) else { return };
    let Some(disabled) = props.default_hierarchy().and_then(|h| props.lookup_in(h, "IsDisabled").ok()) else { return };
    let changes: Vec<(String, bool)> = cells
        .iter()
        .filter(|c| c.coords.len() == 2 && c.coords[1] == disabled && clients.element(c.coords[0]).is_some())
        .map(|c| (clients.element_name(c.coords[0]).to_string(), c.value.as_number().unwrap_or(0.0) == 0.0))
        .collect();
    if !changes.is_empty() {
        for (user, enabled) in changes {
            if model.users.get(&NameKey::new(&user)).is_some_and(|u| u.enabled != enabled) {
                if let Some(u) = Arc::make_mut(&mut model.users).get_mut(&NameKey::new(&user)) {
                    u.enabled = enabled;
                }
            }
        }
    }
}

/// Shows a cube's or dimension's lock holder in its property cube's `LOCK` cell.
pub(super) fn record_lock(
    model: &mut Model,
    target: &LockTarget,
    owner: Option<&str>,
    effects: &mut Vec<Effect>,
    cache_limit: usize,
    now: u64,
) -> Result<()> {
    use crate::security::*;
    let (cube, objects, name) = match target {
        LockTarget::Cube(c) => (CUBE_PROPERTIES, CUBES, c),
        LockTarget::Dimension(d) => (DIMENSION_PROPERTIES, DIMENSIONS, d),
        LockTarget::Element { .. } => return Ok(()),
    };
    ensure_property_cubes(model, effects, cache_limit, now)?;
    if model.cube(cube).is_err() {
        return Ok(());
    }
    let id = |d: &str, e: &str| -> Option<ElementId> {
        let d = model.dimension(d).ok()?;
        d.default_hierarchy().and_then(|h| d.lookup_in(h, e).ok())
    };
    let (Some(obj), Some(prop)) = (id(objects, name), id(cube, "LOCK")) else { return Ok(()) };
    let cells =
        [CellWrite { coords: vec![obj, prop], value: CellValue::String(owner.unwrap_or_default().to_string()) }];
    let (cube, writes) = validate_writes(model, cube, &cells, false)?;
    effects.push(Effect::Writes { cube, writes });
    Ok(())
}

/// Creates `}Processes` (listing the processes, for `}ProcessSecurity`)
/// once security objects exist.
pub(super) fn ensure_processes_dimension(
    model: &mut Model,
    effects: &mut Vec<Effect>,
    cache_limit: usize,
    now: u64,
) -> Result<()> {
    use crate::security::*;
    if !model.dimensions.contains_key(&NameKey::new(CLIENTS)) || model.dimensions.contains_key(&NameKey::new(PROCESSES))
    {
        return Ok(());
    }
    let names: Vec<String> = model.processes().map(|p| p.name.clone()).collect();
    stage(model, &Op::CreateDimension { name: PROCESSES.into() }, effects, cache_limit, now)?;
    for n in names {
        let op = Op::AddElement {
            dimension: PROCESSES.into(),
            hierarchy: String::new(),
            name: n,
            element_type: ElementType::Numeric,
        };
        stage(model, &op, effects, cache_limit, now)?;
    }
    Ok(())
}

/// Creates `}Chores` (listing the chores, for `}ChoreSecurity`) once
/// security objects exist.
pub(super) fn ensure_chores_dimension(
    model: &mut Model,
    effects: &mut Vec<Effect>,
    cache_limit: usize,
    now: u64,
) -> Result<()> {
    use crate::security::*;
    if !model.dimensions.contains_key(&NameKey::new(CLIENTS)) || model.dimensions.contains_key(&NameKey::new(CHORES)) {
        return Ok(());
    }
    let names: Vec<String> = model.chores().map(|c| c.name.clone()).collect();
    stage(model, &Op::CreateDimension { name: CHORES.into() }, effects, cache_limit, now)?;
    for n in names {
        let op = Op::AddElement {
            dimension: CHORES.into(),
            hierarchy: String::new(),
            name: n,
            element_type: ElementType::Numeric,
        };
        stage(model, &op, effects, cache_limit, now)?;
    }
    Ok(())
}

/// Keeps }Cubes / }Dimensions / }Processes / }Chores in step with the database's objects.
pub(super) fn track_control_element(
    model: &mut Model,
    dim: &str,
    name: &str,
    add: bool,
    effects: &mut Vec<Effect>,
    cache_limit: usize,
    now: u64,
) -> Result<()> {
    let skip_ctrl = name.starts_with('}') && !matches!(dim, crate::security::PROCESSES | crate::security::CHORES);
    if skip_ctrl || !model.dimensions.contains_key(&NameKey::new(dim)) {
        return Ok(());
    }
    let op = if add {
        Op::AddElement {
            dimension: dim.into(),
            hierarchy: String::new(),
            name: name.into(),
            element_type: ElementType::Numeric,
        }
    } else {
        Op::DeleteElement { dimension: dim.into(), hierarchy: String::new(), name: name.into() }
    };
    match stage(model, &op, effects, cache_limit, now) {
        Ok(()) | Err(Error::AlreadyExists { .. }) | Err(Error::NotFound { .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Applies writes to an attribute control cube as attribute updates.
pub(super) fn write_attribute_cells(model: &mut Model, dim: &str, cells: &[CellWrite]) -> Result<()> {
    let ctrl = model.dimension(&format!("{ATTRIBUTES_PREFIX}{dim}"))?.clone();
    let (keep_zero, trim) = (model.keep_attribute_zeros, model.trim_text);
    if !model.replaying && model.has_attribute_rules() {
        let cube = model.attribute_cube(model.dimension(dim)?)?;
        let dims = model.cube_dims(cube)?;
        for cell in cells.iter().filter(|c| c.coords.len() == 2 && dims[1].element(c.coords[1]).is_some()) {
            if model.rule_applies(cube, &cell.coords)? {
                let names: Vec<&str> = dims.iter().zip(&cell.coords).map(|(d, &c)| d.element_name(c)).collect();
                let at = format!("({}) in cube '{}'", names.join(", "), cube.name());
                // (Text whatever the attribute, as to the rules.)
                let leaf = dims[0].element_type(cell.coords[0]).is_leaf();
                return Err(if leaf { Error::StringCellUpdate(at) } else { Error::RuleApplies(at) });
            }
        }
    }
    let d = dim_mut(model, dim)?;
    for cell in cells {
        if cell.coords.len() != 2 {
            return Err(Error::WrongArity { expected: 2, got: cell.coords.len() });
        }
        let (id, attr_id) = (cell.coords[0], cell.coords[1]);
        if ctrl.element(attr_id).is_none() {
            return Err(Error::not_found("Element", format!("#{attr_id}")));
        }
        let attr = ctrl.element_name(attr_id).to_string();
        let value = match &cell.value {
            CellValue::Number(n) => AttrValue::Number(*n),
            CellValue::String(s) if trim => AttrValue::Text(s.trim().to_string()),
            CellValue::String(s) => AttrValue::Text(s.clone()),
        };
        d.set_attribute(id, &attr, Some(value), keep_zero)?;
    }
    Ok(())
}

/// Checks leaf writes against a model and coerces values to the cell type.
/// Structure changes to a locked dimension fail (the reference server code 67).
pub(super) fn check_dimension_lock(model: &Model, op: &Op) -> Result<()> {
    let dim = match op {
        Op::CreateHierarchy { dimension, .. }
        | Op::DeleteHierarchy { dimension, .. }
        | Op::AddElement { dimension, .. }
        | Op::DeleteElement { dimension, .. }
        | Op::DetachElement { dimension, .. }
        | Op::AddEdge { dimension, .. }
        | Op::DeleteEdge { dimension, .. }
        | Op::UpdateEdge { dimension, .. }
        | Op::AddAttribute { dimension, .. }
        | Op::PlaceAttribute { dimension, .. }
        | Op::DeleteAttribute { dimension, .. } => dimension,
        _ => return Ok(()),
    };
    if model.lock_owner(&LockTarget::Dimension(dim.clone())).is_some() {
        return Err(Error::AccessDenied {
            code: "67",
            message: format!("Dimension '{dim}' is locked: its structure cannot be changed."),
        });
    }
    Ok(())
}

/// Cell writes to a locked cube (code 146) or to cells of a locked element
/// (code 149) fail, for every user.
pub(super) fn check_cell_locks(model: &Model, cube: &Cube, dims: &[Arc<Dimension>], cells: &[CellWrite]) -> Result<()> {
    if model.lock_owner(&LockTarget::Cube(cube.name().to_string())).is_some() {
        return Err(Error::AccessDenied {
            code: "146",
            message: "The cube is locked: its cells cannot be written.".into(),
        });
    }
    let locked: Vec<(usize, ElementId)> = model
        .locks
        .values()
        .filter_map(|(t, _)| match t {
            LockTarget::Element { dimension, element } => {
                let i = dims.iter().position(|d| NameKey::new(d.name()) == NameKey::new(dimension))?;
                Some((i, dims[i].default_hierarchy().and_then(|h| dims[i].lookup_in(h, element).ok())?))
            }
            _ => None,
        })
        .collect();
    if locked.iter().any(|&(i, e)| cells.iter().any(|c| c.coords.get(i) == Some(&e))) {
        return Err(Error::AccessDenied {
            code: "149",
            message: "An element of the cell is locked: the cell cannot be written.".into(),
        });
    }
    Ok(())
}

/// Whether a cell is locked against writes (its cube or one of its elements).
pub fn cell_locked(model: &Model, cube: &Cube, dims: &[Arc<Dimension>], coords: &[ElementId]) -> bool {
    model.has_locks()
        && check_cell_locks(model, cube, dims, &[CellWrite { coords: coords.to_vec(), value: CellValue::Number(0.0) }])
            .is_err()
}

/// The effect of validated cell writes, or of increments by them.
pub(super) fn cell_effect(cube: Arc<Cube>, writes: Writes, add: bool) -> Effect {
    if add {
        Effect::Increments { cube, writes }
    } else {
        Effect::Writes { cube, writes }
    }
}

/// Where a transaction's single-cell writes to one cube go (see
/// `Transaction::write_one`): the cube as it was named, the transaction's
/// copy of it, and its dimensions, while nothing else is staged.
pub(super) struct LastWrite {
    pub(super) name: String,
    pub(super) key: NameKey,
    pub(super) copy: Arc<Cube>,
    pub(super) dims: Vec<Arc<Dimension>>,
    /// Increments (held as sums) or plain writes (held as the cells written).
    pub(super) adds: bool,
}

/// A generation no committed model has (for models seen through a
/// transaction or a sandbox).
pub(crate) fn scratch_generation() -> u64 {
    SCRATCH_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Validates cell writes (`add`: increments, which numeric leaf cells take).
pub(super) fn validate_writes(
    model: &Model,
    cube_name: &str,
    cells: &[CellWrite],
    add: bool,
) -> Result<(Arc<Cube>, Writes)> {
    validate_cells(model, cube_name, Cells::Lent(cells), add, false)
}

/// [`validate_writes`] of cells given up: each cell's coordinates become
/// those of the write as it is applied, where they were copied (a large
/// write was held twice, as the cells asked for and as the cells applied).
pub(super) fn validate_writes_given(
    model: &Model,
    cube_name: &str,
    cells: Vec<CellWrite>,
    add: bool,
) -> Result<(Arc<Cube>, Writes)> {
    validate_cells(model, cube_name, Cells::Given(cells), add, false)
}

/// A write of this many cells or more that is not a transaction's gives
/// its cells up to the write as it is applied (see [`gives_cells`]).
static GIVEN_CELLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1 << 16);

/// Sets `GIVEN_CELLS` (tests and measurements); gives what it was.
#[doc(hidden)]
pub fn set_given_cells(n: usize) -> usize {
    GIVEN_CELLS.swap(n, Ordering::Relaxed)
}

/// Whether a write of cells that is not a transaction's gives its cells up
/// to the write as it is applied, once its record is encoded: a large one
/// (its cells were held twice from then on, as the cells asked for and as
/// the cells applied: 380 MB at most for two million cells, 274 MB now).
/// Not with `Engine.LogOldValues`, which reads the cells asked for again
/// under the locks.
pub(super) fn gives_cells(ops: &[Op], log_old_values: bool) -> bool {
    let cells: usize = ops.iter().filter_map(Op::cell_writes).map(|(_, cells)| cells.len()).sum();
    cells >= GIVEN_CELLS.load(Ordering::Relaxed) && !log_old_values
}

/// The writes of `ops` validated, each with whether it adds, and the
/// record of `ops` encoded. `given` (see [`gives_cells`]): the record is
/// encoded first and `ops` is left empty (the record holds the cells asked
/// for: `EncodedOps::decode`).
#[allow(clippy::type_complexity)]
pub(super) fn validated_and_encoded(
    model: &Model,
    ops: &mut Vec<Op>,
    given: bool,
) -> Result<(Vec<((Arc<Cube>, Writes), bool)>, crate::wal::EncodedOps)> {
    let mut batches = Vec::with_capacity(ops.len());
    if given {
        let encoded = Wal::encode_ops(&ops[..])?;
        for op in std::mem::take(ops) {
            let add = op.adds();
            if let Op::WriteCells { cube, cells } | Op::IncrementCells { cube, cells } = op {
                batches.push((validate_writes_given(model, &cube, cells, add)?, add));
            }
        }
        return Ok((batches, encoded));
    }
    for op in &ops[..] {
        if let Some((cube, cells)) = op.cell_writes() {
            batches.push((validate_writes(model, cube, cells, op.adds())?, op.adds()));
        }
    }
    Ok((batches, Wal::encode_ops(&ops[..])?))
}

/// The cells of a write to validate: the caller's still, or its no more.
enum Cells<'a> {
    Lent(&'a [CellWrite]),
    Given(Vec<CellWrite>),
}

impl Cells<'_> {
    fn all(&self) -> &[CellWrite] {
        match self {
            Cells::Lent(cells) => cells,
            Cells::Given(cells) => cells,
        }
    }
}

/// `validate_writes`, for cells a node applies from its shard's log
/// (`accepted`): the shard's leader took the write against the catalog as
/// it was then, and whether a rule gives a cell its value or a lock holds
/// it is not asked again. A node applies its shards' logs and the
/// catalog's each at its own pace: asked again against the catalog as the
/// node has it by then, a write taken before rules were set over its cells
/// was refused by a node that had the rules already, and that node's copy
/// of the cube held none of the write's cells while the leader's held them
/// all (a cube loaded and given rules in two requests: a node that was
/// asked next answered from an empty copy, for good).
pub(super) fn validate_writes_as(
    model: &Model,
    cube_name: &str,
    cells: &[CellWrite],
    add: bool,
    accepted: bool,
) -> Result<(Arc<Cube>, Writes)> {
    validate_cells(model, cube_name, Cells::Lent(cells), add, accepted)
}

fn validate_cells(
    model: &Model,
    cube_name: &str,
    given: Cells<'_>,
    add: bool,
    accepted: bool,
) -> Result<(Arc<Cube>, Writes)> {
    let cells = given.all();
    let cube = model.cube(cube_name)?.clone();
    let dims = model.cube_dims(&cube)?;
    if model.has_locks() && !accepted {
        check_cell_locks(model, &cube, &dims, cells)?;
    }
    // (Found once for the cells: the cube's rules were looked up by name
    // and its dimensions listed again for every cell written, and its name
    // folded four times for every string.)
    let compiled = if model.replaying || accepted || cells.is_empty() {
        None
    } else {
        model.compiled_rules(&cube).or_else(|| model.compiled_attribute_rules(&cube))
    };
    let rules = compiled.as_deref().and_then(|c| c.as_ref().ok());
    // (Asked at the first string only: a write of one number folds no name.)
    let read_or_none = std::cell::OnceCell::new();
    let read_or_none = || {
        *read_or_none.get_or_init(|| {
            let name = NameKey::new(cube_name);
            name == NameKey::new(crate::security::PROCESS_SECURITY)
                || name == NameKey::new(crate::security::CHORE_SECURITY)
        })
    };
    let mut out = Vec::with_capacity(cells.len());
    let mut skipped = 0usize;
    // What a cell is written as; `None` for one that is left out.
    let mut checked = |cell: &CellWrite| -> Result<Option<CellValue>> {
        if cell.coords.len() != dims.len() {
            return Err(Error::WrongArity { expected: dims.len(), got: cell.coords.len() });
        }
        for (d, &c) in dims.iter().zip(&cell.coords) {
            if d.element(c).is_none() {
                // (By its name where the dimension had it: a client is told
                // which element is gone, not a place in the dimension.)
                let which = match (c as usize) < d.id_capacity() {
                    true => format!("{}:{}", d.name(), d.element_name(c)),
                    false => format!("{}:#{c}", d.name()),
                };
                return Err(Error::not_found("Element", which));
            }
        }
        let value = (|| {
            Ok(match Cube::classify(&dims, &cell.coords) {
                CellKind::Numeric => CellValue::Number(match &cell.value {
                    CellValue::Number(n) if n.is_finite() => *n,
                    CellValue::Number(_) => {
                        return Err(Error::TypeMismatch("numeric cell values must be finite".into()))
                    }
                    CellValue::String(s) if s.trim().is_empty() => 0.0,
                    CellValue::String(s) => s
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|n| n.is_finite())
                        .ok_or_else(|| Error::TypeMismatch(format!("cannot store {s:?} in a numeric cell")))?,
                }),
                CellKind::String if add => {
                    return Err(Error::TypeMismatch("string cells cannot be incremented".into()));
                }
                CellKind::String => {
                    let text = match &cell.value {
                        CellValue::String(s) if model.trim_text => s.trim().to_string(),
                        CellValue::String(s) => s.clone(),
                        CellValue::Number(n) => format_number(*n),
                    };
                    // Process security knows only READ and NONE (the reference server).
                    if read_or_none() && !matches!(text.trim().to_ascii_uppercase().as_str(), "" | "READ" | "NONE") {
                        return Err(Error::StringCellUpdate(text));
                    }
                    if text.len() > crate::value::MAX_STRING_CELL_BYTES {
                        return Err(Error::TypeMismatch(format!(
                            "a string cell holds at most {} bytes: {} were given",
                            crate::value::MAX_STRING_CELL_BYTES,
                            text.len()
                        )));
                    }
                    CellValue::String(text)
                }
                CellKind::ConsolidatedNumeric => {
                    let names: Vec<&str> = dims.iter().zip(&cell.coords).map(|(d, &c)| d.element_name(c)).collect();
                    return Err(Error::ConsolidatedWrite(format!("({}) in cube '{}'", names.join(", "), cube.name())));
                }
            })
        })();
        // A cell the leader took whose element has become a total or changed
        // between number and text since, on a node that has that change
        // already: the cell alone is left out, as the change left it out of
        // the copies that held it. (The whole entry was refused, and the
        // node's copy lacked its other cells.)
        let value = match value {
            Ok(value) => value,
            Err(e) if accepted => {
                // (Said once for the cells of a write: a load of a million
                // cells at such elements is not a million lines made under
                // one lock.)
                if skipped == 0 {
                    super::left_out(format!("cells of '{}', the first: {e}", cube.name()));
                }
                skipped += 1;
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        if rules.map_or(Ok(false), |c| crate::rules::applies(model, &cube, c, &dims, &cell.coords))? {
            let names: Vec<&str> = dims.iter().zip(&cell.coords).map(|(d, &c)| d.element_name(c)).collect();
            let at = format!("({}) in cube '{}'", names.join(", "), cube.name());
            return Err(if matches!(value, CellValue::String(_)) {
                Error::StringCellUpdate(at)
            } else {
                Error::RuleApplies(at)
            });
        }
        Ok(Some(value))
    };
    match given {
        Cells::Lent(cells) => {
            for cell in cells {
                if let Some(value) = checked(cell)? {
                    out.push((cell.coords.clone().into_boxed_slice(), value));
                }
            }
        }
        Cells::Given(cells) => {
            for cell in cells {
                if let Some(value) = checked(&cell)? {
                    out.push((cell.coords.into_boxed_slice(), value));
                }
            }
        }
    }
    Ok((cube, out))
}

/// The definitions of the attribute cubes that have rules or views.
pub(super) fn attribute_definitions(model: &Model) -> Vec<CubeSnapshot> {
    let of = |c: &&Arc<Cube>| c.attribute_dimension().is_some();
    let all = model.cubes().filter(of).map(|c| cube_definition(model, c));
    all.filter(|c| c.rules.is_some() || !c.views.is_empty()).collect()
}

/// A cube's definition for an image header (its cells follow in frames).
pub(super) fn cube_definition(model: &Model, cube: &Cube) -> CubeSnapshot {
    CubeSnapshot {
        name: cube.name().to_string(),
        dimensions: cube.dimensions().to_vec(),
        numeric_coords: Vec::new(),
        numeric_values: Vec::new(),
        text_coords: Vec::new(),
        text_values: Vec::new(),
        created_ms: cube.created_ms(),
        data_updated_ms: cube.data_updated_ms(),
        shard: cube.shard(),
        rules: model.cube_rules(cube).map(|r| r.text.clone()),
        views: model.views(cube).iter().map(|v| (**v).clone()).collect(),
        moved: cube.moved().cloned(),
    }
}
