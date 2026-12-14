//! A dimension's mutations, only ever applied to a transaction-private
//! clone: elements, edges, hierarchies and subsets added, changed and
//! removed.

use super::*;

impl Dimension {
    // ----- mutations (only ever applied to a transaction-private clone) -----

    pub fn add_hierarchy(&mut self, name: &str) -> Result<()> {
        validate_name("Hierarchy", name)?;
        let key = NameKey::new(name);
        if is_leaves_key(&key) {
            return Err(Error::invalid("'Leaves' is a reserved hierarchy name"));
        }
        if self.hierarchies.contains_key(&key) {
            return Err(Error::exists("Hierarchy", name));
        }
        if key == NameKey::new(&self.name) {
            // The default hierarchy always comes first.
            self.hierarchies.shift_insert(0, key, Hierarchy::new(name));
        } else {
            self.hierarchies.insert(key, Hierarchy::new(name));
        }
        self.sync_leaves_hierarchy();
        Ok(())
    }

    /// Removes an alternate hierarchy; returns element ids that died.
    pub fn remove_hierarchy(&mut self, name: &str) -> Result<Vec<ElementId>> {
        let key = NameKey::new(name);
        if key == NameKey::new(&self.name) {
            return Err(Error::invalid("the default hierarchy cannot be deleted"));
        }
        if is_leaves_key(&key) {
            return Err(Error::invalid("the Leaves hierarchy is maintained automatically and cannot be deleted"));
        }
        let h = self.hierarchies.shift_remove(&key).ok_or_else(|| Error::not_found("Hierarchy", name))?;
        let mut dead = Vec::new();
        for id in h.members.iter().copied() {
            if self.release_if_orphan(id) {
                dead.push(id);
            }
        }
        self.sync_leaves_hierarchy();
        Ok(dead)
    }

    pub fn add_element(&mut self, hierarchy: &str, name: &str, etype: ElementType) -> Result<ElementId> {
        self.forget();
        validate_name("Element", name)?;
        let key = NameKey::new(name);
        let hkey = NameKey::new(hierarchy);
        let h = self.hierarchy_or_err(hierarchy)?;
        if self.named_in(h, &key).is_some() {
            return Err(Error::exists("Element", name));
        }
        if !etype.is_leaf() && is_leaves_key(&hkey) {
            return Err(Error::LeavesConsolidation);
        }
        // (One name is a leaf of the dimension or consolidations of its
        // hierarchies, never both.)
        if self.hierarchies.len() > 1 {
            let taken = match etype.is_leaf() {
                true => self.consolidated_elsewhere(&hkey, &key),
                false => self.leaves.contains_key(&key),
            };
            if taken {
                return Err(Error::LeafConsolidation(name.to_string()));
            }
        }
        if let Some(&owner) = self.aliases.get(&key) {
            // (The alias of an element taken out goes with its element.)
            if !self.detached.values().any(|e| *e == owner) {
                return Err(Error::exists("Element", name));
            }
            self.aliases.remove(&key);
        }
        // One taken out and put back is the element it was.
        // (No keys made for a dimension that only grows: building one of
        // 200,000 elements took a fifth longer with them.)
        let detached = match self.detached.is_empty() {
            true => None,
            false => self.detached.remove(&(hkey.clone(), key.clone())),
        };
        if let Some(id) = detached {
            let entry = &self.pool[id as usize];
            if entry.alive && entry.etype == etype {
                self.hierarchies.get_mut(&hkey).expect("checked").insert_member(id, key, etype.is_leaf());
                self.put_in_leaves(id);
                return Ok(id);
            }
            // (As another type it is another element: the caller has
            // released the one that was.)
            debug_assert!(!entry.alive || self.leaves.get(&key) != Some(&id));
        }
        let id = if etype.is_leaf() {
            if let Some(&existing) = self.leaves.get(&key) {
                let et = self.pool[existing as usize].etype;
                if et != etype {
                    return Err(Error::LeafTypeConflict(format!(
                        "leaf '{name}' already exists in dimension '{}' as {}",
                        self.name,
                        et.as_str()
                    )));
                }
                existing
            } else {
                let id = self.alloc(name, &key, etype, None)?;
                self.leaves.insert(key.clone(), id);
                id
            }
        } else {
            self.alloc(name, &key, etype, Some(hkey.clone()))?
        };
        // (A leaf the dimension had: by the key it is held by.)
        let key = match etype.is_leaf() {
            true => self.leaves.get_key(key.as_str()).cloned().unwrap_or(key),
            false => key,
        };
        self.hierarchies.get_mut(&hkey).expect("checked").insert_member(id, key, etype.is_leaf());
        self.put_in_leaves(id);
        Ok(id)
    }

    /// Puts a leaf in `Leaves`, where the dimension has it.
    pub(super) fn put_in_leaves(&mut self, id: ElementId) {
        let ElementEntry { name, etype, .. } = &self.pool[id as usize];
        if !etype.is_leaf() || self.hierarchies.len() == 1 {
            return;
        }
        let name = name.clone();
        let key = self.leaf_key(&name);
        let Some(lh) = self.leaves_hierarchy_mut() else { return };
        if lh.contains(id) {
            return;
        }
        lh.insert_member(id, key, true);
        if !self.detached.is_empty() {
            self.detached.remove(&(NameKey::new(LEAVES_HIERARCHY), NameKey::new(&name)));
        }
    }

    /// (`key`: the name's key, whose text the element shares where the
    /// name is written as its key is.)
    pub(super) fn alloc(
        &mut self,
        name: &str,
        key: &NameKey,
        etype: ElementType,
        hierarchy: Option<NameKey>,
    ) -> Result<ElementId> {
        let id = ElementId::try_from(self.pool.len()).map_err(|_| Error::invalid("dimension element limit reached"))?;
        let hierarchy = hierarchy.as_ref().map(owner).transpose()?;
        self.pool.push(ElementEntry { name: key.text_of(name), etype, hierarchy, alive: true });
        Ok(id)
    }

    /// The key of a leaf's name: the one the dimension holds it by, shared.
    pub(super) fn leaf_key(&self, name: &Arc<str>) -> NameKey {
        crate::name::with_key(name, |k| self.leaves.get_key(k).cloned()).unwrap_or_else(|| NameKey::of(name))
    }

    /// Removes an element from a hierarchy (from `Leaves`: from every
    /// hierarchy). Returns `Some(id)` when the element no longer exists
    /// anywhere in the dimension (its cells must be purged from cubes).
    pub fn remove_element(&mut self, hierarchy: &str, name: &str) -> Result<Option<ElementId>> {
        self.forget();
        let id = self.lookup(hierarchy, name)?;
        let key = NameKey::new(hierarchy);
        self.take_out(&key, id, false);
        Ok(self.release_if_orphan(id).then_some(id))
    }

    /// Takes an element out of a hierarchy (out of `Leaves`: out of every
    /// hierarchy), kept until `release`.
    pub fn detach_element(&mut self, hierarchy: &str, name: &str) -> Result<()> {
        self.forget();
        let id = self.lookup(hierarchy, name)?;
        let key = NameKey::new(hierarchy);
        self.take_out(&key, id, true);
        Ok(())
    }

    /// Takes an element out of a hierarchy, or out of all of them.
    pub(super) fn take_out(&mut self, hierarchy: &NameKey, id: ElementId, keep: bool) {
        let name = self.pool[id as usize].name.clone();
        let everywhere = is_leaves_key(hierarchy);
        for (k, h) in &mut self.hierarchies {
            if (everywhere || k == hierarchy) && h.contains(id) {
                h.remove_member(id, &name);
                if keep {
                    self.detached.insert((k.clone(), NameKey::new(&name)), id);
                }
            }
        }
    }

    /// The element taken out under this name, deleted if it is put back as
    /// another type: its id, when it is no more.
    pub fn release_retyped(&mut self, hierarchy: &str, name: &str, etype: ElementType) -> Option<ElementId> {
        if self.detached.is_empty() {
            return None;
        }
        let key = (NameKey::new(hierarchy), NameKey::new(name));
        let id = *self.detached.get(&key)?;
        if self.pool[id as usize].etype == etype {
            return None;
        }
        self.detached.remove(&key);
        self.release_if_orphan(id).then_some(id)
    }

    /// Deletes the elements taken out and not put back; those no hierarchy
    /// holds any more.
    pub fn release(&mut self) -> Vec<ElementId> {
        self.forget();
        let mut ids: Vec<ElementId> = std::mem::take(&mut self.detached).into_values().collect();
        ids.sort_unstable();
        ids.dedup();
        ids.retain(|id| self.pool[*id as usize].alive && self.release_if_orphan(*id));
        ids
    }

    pub(super) fn leaves_hierarchy_mut(&mut self) -> Option<&mut Hierarchy> {
        self.hierarchies.iter_mut().find(|(k, _)| is_leaves_key(k)).map(|(_, h)| h)
    }

    /// Whether no hierarchy holds an element.
    pub(super) fn release_would_end(&self, id: ElementId) -> bool {
        !self.hierarchies.iter().any(|(_, h)| h.contains(id))
    }

    /// Marks an element dead when no hierarchy holds it.
    pub(super) fn release_if_orphan(&mut self, id: ElementId) -> bool {
        if !self.release_would_end(id) {
            return false;
        }
        let name = self.pool[id as usize].name.clone();
        if let Some(lh) = self.leaves_hierarchy_mut() {
            if lh.contains(id) {
                lh.remove_member(id, &name);
            }
        }
        let entry = self.pool.at_mut(id as usize);
        entry.alive = false;
        if entry.etype.is_leaf() {
            self.leaves.remove(&NameKey::new(&name));
        }
        for (key, values) in self.attr_values.iter_mut() {
            if let Some(AttrValue::Text(t)) = values.remove(&id) {
                if self.attributes.get(key).is_some_and(|d| d.kind == AttributeKind::Alias) {
                    self.aliases.remove(&NameKey::new(&t));
                }
            }
        }
        true
    }

    /// Maintains the automatic `Leaves` hierarchy. Like the reference server it is created
    /// with the first alternate hierarchy and then kept (even when the
    /// alternates are deleted again); it always lists every live leaf.
    pub(super) fn sync_leaves_hierarchy(&mut self) {
        let alternates = self.hierarchies.keys().filter(|k| !is_leaves_key(k)).count() > 1;
        let leaves_key = NameKey::new(LEAVES_HIERARCHY);
        // (Listed where it was made, as on the reference server.)
        if self.hierarchies.contains_key(&leaves_key) {
            return;
        }
        if !alternates {
            return;
        }
        let mut h = Hierarchy::new(LEAVES_HIERARCHY);
        for (id, e) in self.pool.iter().enumerate() {
            if e.alive && e.etype.is_leaf() {
                h.insert_member(id as ElementId, self.leaf_key(&e.name), true);
            }
        }
        self.hierarchies.insert(leaves_key, h);
    }

    /// Adds `child` under `parent`. Like the reference server, a numeric parent that belongs
    /// to this hierarchy only is converted to a consolidated element; its id
    /// is returned so its stored cells can be purged.
    pub fn add_edge(&mut self, hierarchy: &str, parent: &str, child: &str, weight: f64) -> Result<Option<ElementId>> {
        self.forget();
        if !weight.is_finite() {
            return Err(Error::invalid("edge weight must be finite"));
        }
        self.editable_hierarchy(hierarchy)?;
        let p = self.lookup(hierarchy, parent)?;
        let c = self.lookup(hierarchy, child)?;
        let hkey = NameKey::new(hierarchy);
        let (pname, cname) = (self.pool[p as usize].name.clone(), self.pool[c as usize].name.clone());
        if self.pool[c as usize].etype == ElementType::String {
            return Err(Error::TextComponent(cname.to_string()));
        }
        let mut converted = None;
        match self.pool[p as usize].etype {
            ElementType::Consolidated => {}
            ElementType::String => {
                return Err(Error::LeafTypeConflict(format!("string element '{pname}' cannot have children")))
            }
            ElementType::Numeric => {
                let shared = self.hierarchies.iter().any(|(k, h)| !is_leaves_key(k) && *k != hkey && h.contains(p));
                if shared {
                    return Err(Error::LeafConsolidation(pname.to_string()));
                }
                converted = Some((p, owner(&hkey)?));
            }
        }
        {
            let h = self.hierarchies.get_mut(&hkey).expect("checked");
            if h.is_ancestor(c, p) {
                return Err(Error::Cycle { parent: pname.to_string(), child: cname.to_string() });
            }
            // (Through the child's parents: a parent may have a million
            // children, a child has few parents.)
            if h.parents(c).contains(&p) {
                return Err(Error::DuplicateEdge { parent: pname.to_string(), child: cname.to_string() });
            }
            Arc::make_mut(h.children.or_default(p)).push((c, weight));
            h.parents.add(c, p);
        }
        if let Some((id, owner)) = converted {
            let entry = self.pool.at_mut(id as usize);
            entry.etype = ElementType::Consolidated;
            entry.hierarchy = Some(owner);
            // (No longer a leaf of the dimension: each hierarchy that has it
            // finds it by name itself.)
            let key = NameKey::new(&pname);
            for h in self.hierarchies.values_mut() {
                if h.contains(id) && !h.is_leaves() {
                    h.by_name.insert(key.clone(), id);
                }
            }
            self.leaves.remove(&NameKey::new(&pname));
            if let Some(lh) = self.leaves_hierarchy_mut() {
                lh.remove_member(id, &pname);
            }
        }
        Ok(converted.map(|(id, _)| id))
    }

    pub fn set_edge_weight(&mut self, hierarchy: &str, parent: &str, child: &str, weight: f64) -> Result<()> {
        self.forget();
        if !weight.is_finite() {
            return Err(Error::invalid("edge weight must be finite"));
        }
        self.editable_hierarchy(hierarchy)?;
        let p = self.lookup(hierarchy, parent)?;
        let c = self.lookup(hierarchy, child)?;
        let h = self.editable_hierarchy(hierarchy)?;
        let slot = h
            .children
            .get_mut(&p)
            .and_then(|kids| Arc::make_mut(kids).iter_mut().find(|(k, _)| *k == c))
            .ok_or_else(|| Error::not_found("Edge", format!("{parent},{child}")))?;
        slot.1 = weight;
        Ok(())
    }

    /// Sorts every hierarchy: the children of each consolidation by name
    /// (`components` = `ByName`), then the elements `ByName`, `ByLevel` (stable
    /// by level) or `ByHierarchy` (each root followed by its descendants,
    /// depth first). Names compare as element names do (case and spaces
    /// ignored).
    pub fn sort(&mut self, elements: &str, elements_descending: bool, components: &str, components_descending: bool) {
        self.forget();
        let names: Vec<NameKey> = self.pool.iter().map(|e| NameKey::new(&e.name)).collect();
        let hnames: Vec<NameKey> = self.hierarchies.keys().cloned().collect();
        for hk in hnames {
            let levels: FxHashMap<ElementId, u32> = {
                let h = &self.hierarchies[&hk];
                let levels = self.levels(h);
                h.members().map(|id| (id, levels.of(id))).collect()
            };
            let h = self.hierarchies.get_mut(&hk).expect("listed");
            if h.is_leaves() {
                continue;
            }
            if components.eq_ignore_ascii_case("ByName") {
                let with_children: Vec<ElementId> = h.children.iter().map(|(p, _)| *p).collect();
                for p in with_children {
                    let kids = Arc::make_mut(h.children.get_mut(&p).expect("listed"));
                    kids.sort_by(|a, b| {
                        let o = names[a.0 as usize].cmp(&names[b.0 as usize]);
                        if components_descending {
                            o.reverse()
                        } else {
                            o
                        }
                    });
                }
            }
            let mut members: Vec<ElementId> = h.members.iter().copied().collect();
            match elements.to_ascii_lowercase().as_str() {
                "byname" => members.sort_by(|a, b| {
                    let o = names[*a as usize].cmp(&names[*b as usize]);
                    if elements_descending {
                        o.reverse()
                    } else {
                        o
                    }
                }),
                "bylevel" => members.sort_by(|a, b| {
                    let o = levels.get(a).cmp(&levels.get(b));
                    if elements_descending {
                        o.reverse()
                    } else {
                        o
                    }
                }),
                "byhierarchy" => {
                    let mut out = Vec::with_capacity(members.len());
                    let mut seen = rustc_hash::FxHashSet::default();
                    let roots: Vec<ElementId> =
                        members.iter().copied().filter(|id| h.parents(*id).is_empty()).collect();
                    for r in roots {
                        let mut stack = vec![r];
                        while let Some(id) = stack.pop() {
                            if !seen.insert(id) {
                                continue;
                            }
                            out.push(id);
                            if let Some(kids) = h.children.get(&id) {
                                stack.extend(kids.iter().rev().map(|(k, _)| *k));
                            }
                        }
                    }
                    out.extend(members.iter().copied().filter(|id| !seen.contains(id)));
                    members = out;
                }
                _ => {}
            }
            h.members = members.into_iter().collect();
            h.places_cache = std::sync::OnceLock::new();
            h.leaf_cache.write().clear();
        }
    }

    /// Sets the level names (by depth) and default member of a hierarchy.
    pub fn set_hierarchy_properties(
        &mut self,
        hierarchy: &str,
        level_names: &[String],
        default_member: Option<&str>,
    ) -> Result<()> {
        let h = self.editable_hierarchy(hierarchy)?;
        h.level_names = level_names.to_vec();
        while h.level_names.last().is_some_and(String::is_empty) {
            h.level_names.pop();
        }
        h.default_member = default_member.filter(|d| !d.is_empty()).map(str::to_string);
        Ok(())
    }

    /// Puts the named elements first in the hierarchy, in the given order;
    /// the others follow in their current order.
    pub fn reorder_elements(&mut self, hierarchy: &str, names: &[String]) -> Result<()> {
        self.forget();
        let mut first: Vec<ElementId> = Vec::with_capacity(names.len());
        let mut named: FxHashSet<ElementId> = FxHashSet::default();
        for n in names {
            let id = self.lookup(hierarchy, n)?;
            if named.insert(id) {
                first.push(id);
            }
        }
        let h = self.editable_hierarchy(hierarchy)?;
        let rest: Vec<ElementId> = h.members.iter().copied().filter(|id| !named.contains(id)).collect();
        h.members = first.into_iter().chain(rest).collect();
        h.places_cache = std::sync::OnceLock::new();
        h.leaf_cache.write().clear();
        Ok(())
    }

    /// Puts each element of a pair before the other, one pair after the
    /// other; one that is not there changes nothing.
    pub fn place_elements(&mut self, hierarchy: &str, places: &[(String, String)]) -> Result<()> {
        self.forget();
        let mut pairs: Vec<(ElementId, ElementId)> = Vec::with_capacity(places.len());
        for (name, before) in places {
            if let (Ok(e), Ok(b)) = (self.lookup(hierarchy, name), self.lookup(hierarchy, before)) {
                if e != b {
                    pairs.push((e, b));
                }
            }
        }
        if pairs.is_empty() {
            return Ok(());
        }
        let h = self.hierarchies.get_mut(&NameKey::new(hierarchy)).expect("looked up in");
        // As a list of which follows which: a pair is four links.
        const END: ElementId = ElementId::MAX;
        let members: Vec<ElementId> = h.members.iter().copied().collect();
        let mut next: FxHashMap<ElementId, ElementId> = FxHashMap::default();
        let mut previous: FxHashMap<ElementId, ElementId> = FxHashMap::default();
        for (a, b) in
            std::iter::once(END).chain(members.iter().copied()).zip(members.iter().copied().chain(std::iter::once(END)))
        {
            next.insert(a, b);
            previous.insert(b, a);
        }
        for (e, b) in pairs {
            let (Some(&p), Some(&n)) = (previous.get(&e), next.get(&e)) else { continue };
            next.insert(p, n);
            previous.insert(n, p);
            let Some(&q) = previous.get(&b) else { continue };
            next.insert(q, e);
            previous.insert(e, q);
            next.insert(e, b);
            previous.insert(b, e);
        }
        let mut order = Vec::with_capacity(members.len());
        let mut at = END;
        while let Some(&e) = next.get(&at).filter(|e| **e != END) {
            order.push(e);
            at = e;
        }
        debug_assert_eq!(order.len(), members.len());
        h.members = order.into_iter().collect();
        h.places_cache = std::sync::OnceLock::new();
        h.leaf_cache.write().clear();
        Ok(())
    }

    pub fn remove_edge(&mut self, hierarchy: &str, parent: &str, child: &str) -> Result<()> {
        self.forget();
        self.editable_hierarchy(hierarchy)?;
        let p = self.lookup(hierarchy, parent)?;
        let c = self.lookup(hierarchy, child)?;
        let h = self.editable_hierarchy(hierarchy)?;
        let found = match h.children.get_mut(&p) {
            Some(kids) => {
                let kids = Arc::make_mut(kids);
                let before = kids.len();
                kids.retain(|(k, _)| *k != c);
                before != kids.len()
            }
            None => false,
        };
        if !found {
            return Err(Error::not_found("Edge", format!("{parent},{child}")));
        }
        if h.children.get(&p).is_some_and(|kids| kids.is_empty()) {
            h.children.remove(&p);
        }
        h.parents.remove(c, p);
        Ok(())
    }
}
