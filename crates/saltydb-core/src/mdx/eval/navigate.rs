//! Moving between members: children, parents, siblings, levels,
//! descendants, and a member's place among them.

use super::*;

impl<'a> Evaluator<'a> {
    /// The `n` children of `m` with the highest (lowest) values of `expr`
    /// (default: the current cell), in value order.
    pub(super) fn ranked_children(
        &mut self,
        m: Mem,
        n: usize,
        expr: Option<&Expr>,
        top: bool,
        ctx: &[Mem],
    ) -> Result<Vec<Tuple>> {
        let mut keyed = Vec::new();
        for c in self.children(m) {
            let t = vec![c];
            let cc = self.apply_tuple(ctx, &t);
            let v = match expr {
                Some(Expr::Null) | None => self.cell(&cc)?,
                Some(e) => self.eval_scalar(e, &cc)?,
            };
            keyed.push((Self::num(&v), t));
        }
        if top {
            keyed.sort_by(|a, b| b.0.total_cmp(&a.0));
        } else {
            keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
        }
        keyed.truncate(n);
        Ok(keyed.into_iter().map(|(_, t)| t).collect())
    }

    /// Children of a member. A child records the parent it was reached
    /// through only when that matters, i.e. for an element with several
    /// parents reached through a parent other than its first one: like the reference server,
    /// `[D].[H].[X]` and the first-parent `X` are the same member.
    pub(super) fn children(&self, m: Mem) -> Vec<Mem> {
        match m.id {
            MId::Element(e) => {
                let hier = self.h(m.h);
                let tables = hier.member_tables();
                hier.children(e)
                    .iter()
                    .map(|(c, _)| {
                        let parents = hier.parents(*c);
                        let via = if parents.len() > 1 && tables.parent(*c) != Some(e) { e } else { NO_VIA };
                        Mem { h: m.h, id: MId::Element(*c), via }
                    })
                    .collect()
            }
            MId::Calc(_) => vec![],
        }
    }

    /// First root of a hierarchy: The reference server's default member.
    pub(super) fn first_root(&self, h: u16) -> Option<Mem> {
        // The }HierarchyProperties default member, when it names an element.
        let hier = self.h(h);
        // (For a user some elements are hidden from: the first of each
        // that the user sees. A cell at a hidden default member would show
        // what its element's security keeps back.)
        let shown = |e: &ElementId| !self.secured || self.visible(Mem::el(h, *e));
        if let Some(e) =
            hier.default_member_name().and_then(|n| self.hiers[h as usize].dim.find_in(hier, n)).filter(shown)
        {
            return Some(Mem::el(h, e));
        }
        self.h(h).roots().find(shown).or_else(|| self.h(h).members().find(shown)).map(|e| Mem::el(h, e))
    }

    /// Whether a member is an element hidden from the user. Sets are
    /// filtered as they are made (`secure`); a member that is named, or
    /// reached from another (`.Parent`, `.Lag`, `StrToMember`), is asked
    /// about here: the cells at it are not the user's to read.
    pub(super) fn hidden(&mut self, m: Mem) -> bool {
        let MId::Element(e) = m.id else { return false };
        if let Some(h) = self.hidden_seen.get(&(m.h, e)) {
            return *h;
        }
        let hidden = !self.visible(m);
        self.hidden_seen.insert((m.h, e), hidden);
        hidden
    }

    /// A value an expression gave, for a user some elements are hidden
    /// from: a hidden member is no member (its cells are empty).
    pub(super) fn shown_value(&mut self, v: V) -> V {
        match v {
            V::Member(Some(m)) if self.hidden(m) => V::Member(None),
            V::Tuple(t) if t.iter().any(|m| self.hidden(*m)) => V::Member(None),
            v => v,
        }
    }

    /// Current member of a hierarchy in a context.
    pub(super) fn current_member(&self, h: u16, ctx: &[Mem]) -> Option<Mem> {
        let hi = &self.hiers[h as usize];
        match (hi.pos, hi.slot) {
            // (Of members of several hierarchies in the cell: the one of
            // this hierarchy.)
            (Some(p), _) => ctx.get(p).map(|m| match m.id {
                MId::Calc(c) => match &self.calcs[c as usize].meet {
                    Some(meet) => meet.parts.iter().find(|x| x.h == h).or(meet.parts.last()).copied().unwrap_or(*m),
                    None => *m,
                },
                MId::Element(_) => *m,
            }),
            (None, Some(s)) if s < ctx.len() => Some(ctx[s]),
            _ => self.first_root(h),
        }
    }

    pub(super) fn parent(&self, m: Mem) -> Option<Mem> {
        match m.id {
            MId::Element(_) if m.via != NO_VIA => Some(Mem::el(m.h, m.via)),
            MId::Element(e) => self.h(m.h).member_tables().parent(e).map(|p| Mem::el(m.h, p)),
            MId::Calc(c) => self.calcs[c as usize].parent,
        }
    }

    pub(super) fn siblings(&self, m: Mem) -> Vec<Mem> {
        let mut out: Vec<Mem> = match self.parent(m) {
            Some(p) => self.children(p),
            None => self.h(m.h).roots().map(|e| Mem::el(m.h, e)).collect(),
        };
        // (One the query made under a parent is among its children.)
        if let MId::Calc(c) = m.id {
            if let Some(p) = self.calcs[c as usize].parent {
                out.extend(
                    (0..self.calcs.len() as u32)
                        .filter(|i| self.calcs[*i as usize].h == m.h && self.calcs[*i as usize].parent == Some(p))
                        .map(|i| Mem::calc(m.h, i)),
                );
            }
        }
        out
    }

    pub(super) fn level_members(&self, h: u16, depth: u32) -> Vec<Mem> {
        self.level(h, depth).members.clone()
    }

    /// The members of a level in the hierarchy's order, and each element's
    /// place among them: worked out the first time the query asks. (The
    /// previous member, a lag, a range and the last periods each walked
    /// the whole hierarchy to list the level and searched the list: at
    /// every cell of a column, rows times the level.)
    pub(super) fn level(&self, h: u16, depth: u32) -> Arc<Level> {
        if let Some(level) = self.levels.borrow().get(&(h, depth)) {
            return level.clone();
        }
        // In the hierarchy's depth-first order: a level whose members sit
        // under parents of different depths (an elimination entity beside
        // the countries of its region) took them in the order the elements
        // were made, so the previous member of one was another region's.
        // Every occurrence at that depth, as the depth-first walk meets them
        // (an element under two parents at that depth is there twice).
        let mut place: HashMap<(MId, ElementId), usize> = HashMap::default();
        let mut members: Vec<Mem> = Vec::new();
        for m in self.dfs_members(h) {
            if self.mdepth(m) == depth && !place.contains_key(&(m.id, m.via)) {
                place.insert((m.id, m.via), members.len());
                members.push(m);
            }
        }
        let level = Arc::new(Level { members, place });
        self.levels.borrow_mut().insert((h, depth), level.clone());
        level
    }

    /// Where a member stands among the members of its level.
    pub(super) fn place_in_level(&self, level: &Level, m: Mem) -> Option<usize> {
        level.place.get(&(m.id, m.via)).or_else(|| level.place.get(&(m.id, NO_VIA))).copied()
    }

    pub(super) fn is_ancestor(&self, a: Mem, b: Mem) -> bool {
        match (a.id, b.id) {
            // (A leaf is nothing's ancestor: asked of every member of an
            // axis and its neighbour, mostly leaves.)
            (MId::Element(x), MId::Element(y)) if a.h == b.h && x != y => {
                if self.hiers[a.h as usize].dim.element_type(x).is_leaf() {
                    return false;
                }
                let h = self.h(a.h);
                h.member_tables().is_above(x, y).unwrap_or_else(|| h.is_ancestor(x, y))
            }
            _ => false,
        }
    }

    /// Depth-first (hierarchical) position of every member, for Hierarchize.
    pub(super) fn hier_order(&self, h: u16) -> HashMap<ElementId, usize> {
        let hier = self.h(h);
        let mut order = HashMap::default();
        let mut stack: Vec<ElementId> = hier.roots().collect::<Vec<_>>();
        stack.reverse();
        while let Some(e) = stack.pop() {
            if order.contains_key(&e) {
                continue;
            }
            order.insert(e, order.len());
            for (c, _) in hier.children(e).iter().rev() {
                stack.push(*c);
            }
        }
        order
    }

    /// (`upto`: no more members than this are wanted.)
    pub(super) fn descendants(&self, m: Mem, flag: &str, target_depth: Option<u32>, upto: usize) -> Vec<Mem> {
        let base = self.mdepth(m);
        let mut out = Vec::new();
        let mut stack = vec![m];
        while let Some(x) = stack.pop() {
            if out.len() >= upto {
                break;
            }
            let d = self.mdepth(x);
            let kids = self.children(x);
            let is_leaf = kids.is_empty();
            let include = match (flag, target_depth) {
                // Leaves down to that depth (a consolidation at that depth is not one).
                ("LEAVES", Some(t)) => is_leaf && d <= t,
                ("LEAVES", None) => is_leaf,
                (f, Some(t)) => match f {
                    "SELF" => d == t,
                    "AFTER" => d > t,
                    "BEFORE" => d < t,
                    "BEFORE_AND_AFTER" => d != t,
                    "SELF_AND_AFTER" => d >= t,
                    "SELF_AND_BEFORE" => d <= t,
                    _ => true, // SELF_BEFORE_AFTER
                },
                (_, None) => true,
            };
            if include && d >= base {
                out.push(x);
            }
            for k in kids.into_iter().rev() {
                stack.push(k);
            }
        }
        out
    }

    /// Drills one tuple (DrilldownMember): with RECURSIVE, drilled children
    /// that are themselves drill targets are drilled too.
    /// (`upto`: no more tuples than this are wanted.)
    pub(super) fn drill(
        &self,
        t: Tuple,
        targets: &[Tuple],
        all: bool,
        recursive: bool,
        upto: usize,
        out: &mut Vec<Tuple>,
    ) {
        let drilled = t.len() == 1 && (all || targets.iter().any(|x| x.len() == 1 && x[0] == t[0]));
        let m = t.first().copied();
        out.push(t);
        if let (true, Some(m)) = (drilled, m) {
            for c in self.children(m) {
                if out.len() >= upto {
                    break;
                }
                if recursive {
                    self.drill(vec![c], targets, all, recursive, upto, out);
                } else {
                    out.push(vec![c]);
                }
            }
        }
    }

    /// ParallelPeriod: the member at the same relative position under the
    /// ancestor (at `target` depth) `n` periods back.
    pub(super) fn parallel_period(&self, m: Mem, target: u32, n: i64) -> Option<Mem> {
        let depth = self.mdepth(m);
        let mut anc = m;
        while self.mdepth(anc) > target {
            anc = self.parent(anc)?;
        }
        let level = self.level(m.h, target);
        let i = (self.place_in_level(&level, anc)? as i64).checked_sub(n)?;
        let other = *level.members.get(usize::try_from(i).ok()?)?;
        let pos = self.descendants(anc, "SELF", Some(depth), usize::MAX).iter().position(|x| x.same_element(&m))?;
        self.descendants(other, "SELF", Some(depth), usize::MAX).get(pos).copied()
    }

    /// Hierarchical `Order` (`ASC` / `DESC`): members stay under their
    /// ancestors, in the set or not, which are ordered among themselves by
    /// their own values; equal ones are in the hierarchy's order. Of tuples
    /// of several hierarchies the last one is ordered, within the others in
    /// their hierarchies' order.
    /// Given the tuples and the value of each: the places of the tuples in
    /// the order (the tuples themselves are not moved or copied).
    pub(super) fn order_hierarchically(
        &mut self,
        tuples: &[Tuple],
        values: Vec<V>,
        key: &Expr,
        ctx: &[Mem],
        desc: bool,
    ) -> Result<Vec<u32>> {
        use std::cmp::Ordering;
        // A member the query made has no place in the hierarchy: the set
        // stays as it is.
        if tuples.iter().any(|t| t.iter().any(|m| matches!(m.id, MId::Calc(_)))) {
            return Ok((0..tuples.len() as u32).collect());
        }
        // Each step of a path to a member, once: its value and its place.
        struct Step {
            value: V,
            place: usize,
        }
        let mut steps: Vec<Step> = Vec::new();
        let mut of: HashMap<(Tuple, MId), usize> = HashMap::default();
        let mut paths: Vec<Vec<usize>> = Vec::with_capacity(tuples.len());
        let mut asked: Vec<(usize, Tuple)> = Vec::new();
        for (value, t) in values.iter().zip(tuples) {
            let Some((last, prefix)) = t.split_last() else {
                paths.push(Vec::new());
                continue;
            };
            let prefix: Tuple = prefix.to_vec();
            let mut path = Vec::new();
            let mut at = Some(*last);
            while let Some(m) = at {
                let own = path.is_empty();
                let next = steps.len();
                let i = *of.entry((prefix.clone(), m.id)).or_insert(next);
                if i == next {
                    steps.push(Step { value: V::Empty, place: self.natural_place(m) });
                    if !own {
                        let mut tuple = prefix.clone();
                        tuple.push(Mem { via: NO_VIA, ..m });
                        asked.push((i, tuple));
                    }
                }
                if own {
                    steps[i].value = value.clone();
                    // (Its value is known: not asked for as an ancestor's.)
                    asked.retain(|(j, _)| *j != i);
                }
                path.push(i);
                at = self.parent(m);
            }
            path.reverse();
            paths.push(path);
        }
        if member_condition(key).is_none() && !asked.is_empty() {
            let tuples: Vec<Tuple> = asked.iter().map(|(_, t)| t.clone()).collect();
            let expr = key.clone();
            self.prefetch_for(&tuples, ctx, |me, c| me.eval_scalar(&expr, c).map(|_| ()))?;
        }
        for (i, tuple) in asked {
            let c = self.apply_tuple(ctx, &tuple);
            steps[i].value = self.eval_scalar(key, &c)?;
        }
        let prefixes: Vec<Vec<Vec<usize>>> = tuples
            .iter()
            .map(|t| t.iter().take(t.len().saturating_sub(1)).map(|m| self.natural_path(*m)).collect())
            .collect();
        let mut places: Vec<u32> = (0..tuples.len() as u32).collect();
        places.sort_by(|a, b| {
            let (a, b) = (*a as usize, *b as usize);
            prefixes[a].cmp(&prefixes[b]).then_with(|| {
                let (x, y) = (&paths[a], &paths[b]);
                for (i, j) in x.iter().zip(y) {
                    if i == j {
                        continue;
                    }
                    let (s, t) = (&steps[*i], &steps[*j]);
                    let o = compare(&s.value, &t.value, false).unwrap_or(Ordering::Equal).then(s.place.cmp(&t.place));
                    return if desc { o.reverse() } else { o };
                }
                // (An ancestor before what is under it.)
                x.len().cmp(&y.len())
            })
        });
        Ok(places)
    }

    /// Where an element stands in its hierarchy.
    fn natural_place(&self, m: Mem) -> usize {
        match m.id {
            MId::Element(e) => self.h(m.h).index_of(e).unwrap_or(usize::MAX),
            MId::Calc(c) => usize::MAX - c as usize,
        }
    }

    /// The places of a member's ancestors, from the root, and its own.
    fn natural_path(&self, m: Mem) -> Vec<usize> {
        let mut out = Vec::new();
        let mut at = Some(m);
        while let Some(m) = at {
            out.push(self.natural_place(m));
            at = self.parent(m);
        }
        out.reverse();
        out
    }

    /// Generation counted from the leaves: 0 for a leaf, else one more than
    /// its highest child.
    pub(super) fn generation(&self, m: Mem) -> u32 {
        self.children(m).into_iter().map(|c| self.generation(c) + 1).max().unwrap_or(0)
    }

    pub(super) fn member_level_value(&self, m: Mem) -> u32 {
        // The reference server element level (0 = leaf).
        match m.id {
            MId::Element(e) => {
                let hi = &self.hiers[m.h as usize];
                hi.dim.element_level(self.h(m.h), e)
            }
            MId::Calc(_) => 0,
        }
    }
}
