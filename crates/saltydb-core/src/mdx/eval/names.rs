//! Names: members' and hierarchies' unique names, and the members, subsets,
//! hierarchies and sets that names in a query stand for.

use super::*;

impl<'a> Evaluator<'a> {
    // ----- names -----

    pub(super) fn member_name(&self, m: Mem) -> String {
        match m.id {
            MId::Element(e) => self.hiers[m.h as usize].dim.element_name(e).to_string(),
            MId::Calc(c) => self.calcs[c as usize].name.clone(),
        }
    }

    /// `[Dim].[Hier].[...]` for an element's first occurrence (see
    /// [`Self::member_path`]).
    pub fn unique_name_of(dim: &Dimension, h: &Hierarchy, e: ElementId) -> String {
        let (mut out, mut path) = (String::new(), Vec::new());
        Self::push_unique_name_of(&mut out, &mut path, dim, h, e, None);
        out
    }

    /// Appends the unique name of an occurrence of an element (`via`: the
    /// parent it was reached through, `None` for its first occurrence) to
    /// `out` (`path` is working space).
    pub(super) fn push_unique_name_of(
        out: &mut String,
        path: &mut Vec<ElementId>,
        dim: &Dimension,
        h: &Hierarchy,
        e: ElementId,
        via: Option<ElementId>,
    ) {
        Self::member_path(path, h, e, via);
        out.reserve(16 + dim.name().len() + h.name().len() + 16 * path.len());
        out.push('[');
        push_esc(out, dim.name());
        out.push_str("].[");
        push_esc(out, h.name());
        out.push_str("].[");
        for (i, id) in path.iter().rev().enumerate() {
            if i > 0 {
                out.push('^');
            }
            push_esc(out, dim.element_name(*id));
        }
        out.push(']');
    }

    /// The elements that name an occurrence of an element, as the reference
    /// server names it: the element alone when it occurs once in the
    /// hierarchy, otherwise it and its ancestors up to the first that tells
    /// this occurrence from the element's other ones (`P-10009` under its
    /// family and under new launches: `Family A^P-10009`, `New
    /// Launches^P-10009`). Element first, then up. (The whole path from the
    /// root was written before.)
    pub(super) fn member_path(path: &mut Vec<ElementId>, h: &Hierarchy, e: ElementId, via: Option<ElementId>) {
        path.clear();
        path.push(e);
        let tables = h.member_tables();
        if tables.is_single() || (h.parents(e).len() <= 1 && via.is_none() && Self::occurs_once(h, e)) {
            return;
        }
        // This occurrence's ancestors: the parent it was reached through,
        // then first parents up.
        let mut own = vec![e];
        let mut cur = via.or_else(|| tables.parent(e));
        while let Some(p) = cur {
            own.push(p);
            if own.len() > 10_000 {
                break;
            }
            cur = tables.parent(p);
        }
        // Every occurrence's ancestors (a few; capped).
        let mut all: Vec<Vec<ElementId>> = Vec::new();
        let mut stack: Vec<Vec<ElementId>> = vec![vec![e]];
        while let Some(p) = stack.pop() {
            let top = *p.last().expect("a path");
            let parents = h.parents(top);
            if parents.is_empty() || p.len() > 10_000 {
                all.push(p);
            } else {
                for q in parents {
                    let mut next = p.clone();
                    next.push(*q);
                    stack.push(next);
                }
            }
            if all.len() + stack.len() > 4096 {
                break;
            }
        }
        if all.len() <= 1 {
            return;
        }
        // The fewest ancestors that no other occurrence shares.
        let mut k = 0;
        while k + 1 < own.len() && all.iter().any(|q| *q != own && q.len() > k && q[..=k] == own[..=k]) {
            k += 1;
        }
        path.clear();
        path.extend_from_slice(&own[..=k]);
    }

    /// Whether an element and all its ancestors have one parent each (it
    /// occurs once).
    pub(super) fn occurs_once(h: &Hierarchy, e: ElementId) -> bool {
        let mut cur = e;
        for _ in 0..10_000 {
            match h.parents(cur) {
                [] => return true,
                [p] => cur = *p,
                _ => return false,
            }
        }
        true
    }

    pub(super) fn unique_name(&self, m: Mem) -> String {
        let hi = &self.hiers[m.h as usize];
        match m.id {
            MId::Element(e) => {
                let (mut out, mut path) = (String::new(), Vec::new());
                Self::push_unique_name_of(
                    &mut out,
                    &mut path,
                    &hi.dim,
                    self.h(m.h),
                    e,
                    (m.via != NO_VIA).then_some(m.via),
                );
                out
            }
            MId::Calc(c) => {
                format!("[{}].[{}].[{}]", esc(hi.dim.name()), esc(&hi.hier), esc(&self.calcs[c as usize].name))
            }
        }
    }

    /// A subset of a hierarchy: the user's private one first, then the public one.
    pub(super) fn find_subset(&self, h: u16, name: &str) -> Option<crate::dimension::Subset> {
        let hi = &self.hiers[h as usize];
        self.filter.private_subset(hi.dim.name(), &hi.hier, name).or_else(|| self.h(h).subset(name).cloned())
    }

    /// The members of a subset (dynamic subsets are evaluated).
    pub(super) fn subset_set(
        &mut self,
        h: u16,
        subset: &crate::dimension::Subset,
        limit: Option<usize>,
    ) -> Result<Vec<Tuple>> {
        let s: Vec<Tuple> = match &subset.expression {
            Some(src) => {
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    self.depth -= 1;
                    return Err(err(format!("subset '{}' is recursive", subset.name)));
                }
                let e = crate::mdx::parser::parse_expression(src);
                let r = e.and_then(|e| {
                    let base = self.default_context()?;
                    self.eval_set(&e, &base, None)
                });
                self.depth -= 1;
                r?
            }
            None => subset.elements.iter().filter_map(|e| self.find_member(h, e)).map(|m| vec![m]).collect(),
        };
        Ok(self.secure(s, limit))
    }

    pub(super) fn find_member(&self, h: u16, name: &str) -> Option<Mem> {
        // An element whose own name has a caret in it: the name as it is,
        // before it is read as a path. (`[x^y]` answered with the element
        // `y` under `x`, or with none.)
        if name.contains('^') {
            if let Ok(e) = self.hiers[h as usize].dim.lookup_in(self.h(h), name) {
                return Some(Mem::el(h, e));
            }
        }
        let leaf = name.rsplit('^').next().unwrap_or(name);
        let key = NameKey::new(leaf);
        if let Some(i) = self.calcs.iter().position(|c| c.h == h && NameKey::new(&c.name) == key) {
            return Some(Mem::calc(h, i as u32));
        }
        let hi = &self.hiers[h as usize];
        let e = hi.dim.lookup_in(self.h(h), leaf).ok()?;
        // A caret path selects the member under a specific parent.
        let via = name
            .rsplit('^')
            .nth(1)
            .and_then(|p| hi.dim.lookup_in(self.h(h), p).ok())
            .filter(|p| {
                let parents = self.h(h).parents(e);
                parents.len() > 1 && parents.contains(p) && self.h(h).member_tables().parent(e) != Some(*p)
            })
            .unwrap_or(NO_VIA);
        Some(Mem { h, id: MId::Element(e), via })
    }

    /// Depth-first walk of a hierarchy (the reference server `.Members`): roots in index order,
    /// children in edge order; multi-parent elements appear under each parent.
    pub(super) fn dfs_members(&self, h: u16) -> Vec<Mem> {
        let hier = self.h(h);
        let mut out = Vec::with_capacity(hier.len());
        let mut stack: Vec<Mem> = hier.roots().map(|e| Mem::el(h, e)).collect();
        stack.reverse();
        while let Some(m) = stack.pop() {
            out.push(m);
            let mut kids = self.children(m);
            kids.reverse();
            stack.extend(kids);
        }
        out
    }

    /// Resolves `[Dim].[Hier]` (or `[Dim]`) at the start of a path.
    /// Returns the hierarchy and how many parts were consumed.
    pub(super) fn resolve_hierarchy(&mut self, parts: &[IdPart], member_follows: bool) -> Result<Option<(u16, usize)>> {
        // What the same names were found to be before, in this query: an
        // expression evaluated at every cell or tuple names its hierarchies
        // each time (a dimension and a hierarchy looked up by name, the
        // hierarchy's name copied, the query's hierarchies searched).
        let second = parts.get(1).map(|p| &*p.name);
        let known = self.named_hiers.iter().find(|n| {
            n.member_follows == member_follows && *n.first == *parts[0].name && n.second.as_deref() == second
        });
        if let Some(known) = known {
            return Ok(Some(known.found));
        }
        let found = self.find_hierarchy(parts, member_follows)?;
        if let Some(found) = found {
            if self.named_hiers.len() < NAMED_HIERS {
                self.named_hiers.push(NamedHier {
                    first: parts[0].name.to_string(),
                    second: second.map(str::to_string),
                    member_follows,
                    found,
                });
            }
        }
        Ok(found)
    }

    pub(super) fn find_hierarchy(&mut self, parts: &[IdPart], member_follows: bool) -> Result<Option<(u16, usize)>> {
        let Ok(dim) = self.model.dimension(&parts[0].name) else { return Ok(None) };
        let dim = dim.clone();
        if let Some(p1) = parts.get(1) {
            if let Some(h) = dim.hierarchy(&p1.name) {
                let hn = h.name().to_string();
                return Ok(Some((self.hier_index(&dim, &hn), 2)));
            }
        }
        // Control dimensions (`}ElementAttributes_X`, ...) have a single
        // hierarchy, so `[}Dim].[Member]` is unambiguous (common the reference server idiom).
        if member_follows && parts.len() > 1 && self.opts.strict_names && !dim.name().starts_with('}') {
            return Err(err(format!(
                "'{}' must be fully qualified as [{}].[<hierarchy>].[{}]",
                parts.iter().map(|p| format!("[{}]", p.name)).collect::<Vec<_>>().join("."),
                parts[0].name,
                parts.last().unwrap().name
            )));
        }
        let hn = dim
            .default_hierarchy()
            .or_else(|| dim.hierarchies().next())
            .map(|h| h.name().to_string())
            .ok_or_else(|| err(format!("dimension '{}' has no hierarchy", dim.name())))?;
        Ok(Some((self.hier_index(&dim, &hn), 1)))
    }

    /// The query's set of this name, worked out the first time it is asked
    /// for: once, where the query's slicer puts it (a set the slicer
    /// itself needs: before that), with the members the user may not see
    /// left out.
    pub(super) fn query_set(&mut self, key: &NameKey) -> Result<Option<Arc<Vec<Tuple>>>> {
        if let Some(set) = self.sets.get(key) {
            return Ok(Some(set.clone()));
        }
        let Some(expr) = self.set_exprs.get(key).cloned() else { return Ok(None) };
        if self.making_sets.contains(key) {
            let through: Vec<&str> = self.making_sets.iter().map(|k| k.as_str()).collect();
            return Err(err(format!(
                "the set '{}' is defined by itself (through {})",
                key.as_str(),
                through.join(", ")
            )));
        }
        let ctx = match &self.set_context {
            Some(ctx) => ctx.clone(),
            None => self.default_context()?,
        };
        self.making_sets.push(key.clone());
        let made = crate::with_stack(|| self.eval_set(&expr, &ctx, None));
        self.making_sets.pop();
        let set = Arc::new(made?);
        NAMED_SETS_MADE.with(|n| n.set(n.get() + 1));
        self.sets.insert(key.clone(), set.clone());
        Ok(Some(set))
    }

    /// The set an expression names when it is one of the query's sets and
    /// nothing else (`[S]`, `{[S]}`), as it is held: for what only reads
    /// a set. A calculated member that counts a set, sums over it or takes
    /// an item of it is evaluated at every cell, and copied the set each
    /// time (0.3 ms a cell for a set of 20,000 tuples).
    pub(super) fn shared_set(&mut self, e: &Expr, ctx: &[Mem]) -> Result<Option<Arc<Vec<Tuple>>>> {
        let parts = match e {
            Expr::Id(parts) => parts,
            Expr::Set(items) => match items.as_slice() {
                [Expr::Id(parts)] => parts,
                // (A set written out and kept: see `inline_set`.)
                _ => return self.inline_set(e, ctx, false),
            },
            _ => return self.inline_set(e, ctx, false),
        };
        if parts.len() != 1 {
            return self.inline_set(e, ctx, false);
        }
        let key = NameKey::new(&parts[0].name);
        if !self.sets.contains_key(&key) && !self.set_exprs.contains_key(&key) {
            return self.inline_set(e, ctx, false);
        }
        // (What the name would be taken for before a set of the query.)
        if self.members_by_id.contains_key(parts.as_slice()) || self.attribute_shorthand(parts, ctx, false)?.is_some() {
            return Ok(None);
        }
        self.query_set(&key)
    }

    /// A set argument for a function that only reads it: taken where it is
    /// held when it is one of the query's sets or a kept one (no copy of
    /// it, a vector per tuple, at every cell a calculated member is
    /// evaluated for), evaluated otherwise.
    pub(super) fn set_to_read(&mut self, e: &Expr, ctx: &[Mem]) -> Result<SetRead> {
        Ok(match self.shared_set(e, ctx)? {
            Some(set) => SetRead::Shared(set),
            None => SetRead::Own(self.eval_set(e, ctx, None)?),
        })
    }

    pub(super) fn resolve_id(&mut self, parts: &[IdPart], limit: Option<usize>) -> Result<V> {
        if parts.len() == 1 {
            let key = NameKey::new(&parts[0].name);
            if let Some(set) = self.query_set(&key)? {
                // (As much of it as is asked for: `HEAD` of a long set
                // copies its head.)
                let n = limit.map_or(set.len(), |l| l.min(set.len()));
                return Ok(V::Set(set[..n].to_vec()));
            }
        }
        match self.resolve_hierarchy(parts, true)? {
            Some((h, used)) if used == parts.len() => Ok(V::Hier(h)),
            Some((h, used)) => {
                let name = &parts.last().unwrap().name;
                // Level names: }HierarchyProperties names, or level000, level001, ...
                if let Some(n) = self.h(h).level_by_name(name) {
                    if self.find_member(h, name).is_none() {
                        return Ok(V::Level(h, n));
                    }
                }
                let _ = used;
                if self.find_member(h, name).is_none() {
                    // [Dim].[Hier].[Subset] stands for the subset's members.
                    if let Some(sub) = self.find_subset(h, name) {
                        return Ok(V::Set(self.subset_set(h, &sub, limit)?));
                    }
                }
                // (An element hidden from the user is no member where it is
                // named: left out of a set, as a set made by a function
                // leaves it out, and no cell in a tuple.)
                let found = self.find_member(h, name);
                if let Some(m) = found {
                    if self.secured && self.hidden(m) {
                        self.hidden_ids.insert(parts.to_vec());
                        return Ok(V::Member(None));
                    }
                }
                match found {
                    Some(m) => Ok(V::Member(Some(m))),
                    None if self.lenient_members => Ok(V::Member(None)),
                    // (Answered as a hidden element's name is: see
                    // `MdxOptions::conceal_unknown_members`.)
                    None if self.opts.conceal_unknown_members
                        && self.secured
                        && self.filter.restricts_dimension(self.hiers[h as usize].dim.name()) =>
                    {
                        self.hidden_ids.insert(parts.to_vec());
                        Ok(V::Member(None))
                    }
                    None => Err(Error::not_found("Element", name.to_string())),
                }
            }
            None => Err(no_object(&parts[0].name)),
        }
    }
}
