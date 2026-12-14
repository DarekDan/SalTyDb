//! Values taken as sets, members, tuples, numbers, text and truth, and the
//! aggregate of a set's cells.

use super::*;

impl<'a> Evaluator<'a> {
    // ----- coercions -----

    pub(super) fn to_set(&self, v: V) -> Result<Vec<Tuple>> {
        Ok(match v {
            V::Set(s) => s,
            V::Tuple(t) => vec![t],
            V::Member(Some(m)) => vec![vec![m]],
            V::Member(None) => {
                self.missing_member.set(true);
                vec![]
            }
            V::Empty => vec![],
            V::Hier(h) => self.dfs_members(h).into_iter().map(|m| vec![m]).collect(),
            other => return Err(err(format!("expected a set, got {other:?}"))),
        })
    }

    pub(super) fn to_member(&self, v: V) -> Result<Option<Mem>> {
        match v {
            V::Member(m) => Ok(m),
            V::Tuple(t) if t.len() == 1 => Ok(Some(t[0])),
            V::Set(s) if s.len() == 1 && s[0].len() == 1 => Ok(Some(s[0][0])),
            V::Set(s) if s.is_empty() => Ok(None),
            other => Err(err(format!("expected a member, got {other:?}"))),
        }
    }

    pub(super) fn to_tuple(&self, v: V) -> Result<Tuple> {
        match v {
            V::Member(Some(m)) => Ok(vec![m]),
            V::Tuple(t) => Ok(t),
            V::Set(s) if s.len() == 1 => Ok(s.into_iter().next().unwrap()),
            other => Err(err(format!("expected a tuple, got {other:?}"))),
        }
    }

    pub(super) fn apply_tuple(&mut self, ctx: &[Mem], t: &[Mem]) -> Vec<Mem> {
        let mut c = ctx.to_vec();
        for m in t {
            let hi = &self.hiers[m.h as usize];
            if let Some(p) = hi.pos {
                // (Beside a member of another hierarchy of its dimension,
                // not in its place: see `Meet`.)
                c[p] = if self.must_meet(c[p], *m) { self.meet(c[p], *m) } else { self.placed(*m) };
            } else if let Some(s) = hi.slot {
                while c.len() <= s {
                    let h = self.extra_slots[c.len() - self.dims.len()];
                    let first = self.first_root(h).unwrap_or(Mem::el(h, 0));
                    c.push(first);
                }
                c[s] = *m;
            }
        }
        c
    }

    /// Scalar value of an evaluated expression in a context.
    pub(super) fn scalar(&mut self, v: V, ctx: &[Mem]) -> Result<V> {
        match v {
            V::Member(Some(m)) => {
                let c = self.apply_tuple(ctx, &[m]);
                self.cell(&c)
            }
            V::Member(None) => Ok(V::Empty),
            V::Tuple(t) => {
                let c = self.apply_tuple(ctx, &t);
                self.cell(&c)
            }
            V::Set(s) if s.len() == 1 => {
                let c = self.apply_tuple(ctx, &s[0]);
                self.cell(&c)
            }
            v @ (V::Empty | V::Num(_) | V::Str(_) | V::Bool(_)) => Ok(v),
            // Who asks.
            V::Flag(f) if f == "USERNAME" => Ok(V::Str(self.filter.user().to_string())),
            V::Flag(f) => match self.bare_member(&f) {
                Some(m) => self.scalar(V::Member(Some(m)), ctx),
                None => Err(no_object(&f)),
            },
            other => Err(err(format!("expected a value, got {other:?}"))),
        }
    }

    /// A member named by its name alone, where names need not be qualified
    /// and one dimension of the cube has it.
    pub(super) fn bare_member(&mut self, name: &str) -> Option<Mem> {
        if self.opts.strict_names {
            return None;
        }
        let mut found = None;
        for dim in self.dims.clone() {
            let hier = dim.default_hierarchy()?.name().to_string();
            let h = self.hier_index(&dim, &hier);
            if let Some(m) = self.find_member(h, name) {
                if found.replace(m).is_some() {
                    return None;
                }
            }
        }
        found
    }

    pub(super) fn eval_scalar(&mut self, e: &Expr, ctx: &[Mem]) -> Result<V> {
        if let Expr::Id(parts) = e {
            // (A member found before is no attribute.)
            if let Some(m) = self.members_by_id.get(parts.as_slice()) {
                return self.scalar(V::Member(Some(*m)), ctx);
            }
            if let Some(v) = self.attribute_shorthand(parts, ctx, true)? {
                return Ok(v);
            }
        }
        // A tuple read for its value with a member that does not exist (the
        // previous member of a level's first): read as if that member were
        // left out, as the reference server does (its cell at the current
        // member there), not as no cell.
        if let Expr::Tuple(items) = e {
            let mut t = Vec::new();
            let mut missing = false;
            for i in items {
                match self.eval(i, ctx, None)? {
                    V::Member(None) => missing = true,
                    // (Nothing at all, or an empty set: no cell, as before.)
                    V::Empty => return Ok(V::Empty),
                    V::Set(s) if s.is_empty() => return Ok(V::Empty),
                    v => t.extend(self.to_tuple(v)?),
                }
            }
            if missing {
                let c = self.apply_tuple(ctx, &t);
                return self.cell(&c);
            }
            return self.scalar(V::Tuple(t), ctx);
        }
        let v = self.eval(e, ctx, None)?;
        self.scalar(v, ctx)
    }

    pub(super) fn num(v: &V) -> f64 {
        match v {
            V::Num(n) => *n,
            V::Bool(b) => f64::from(u8::from(*b)),
            V::Str(s) => s.trim().parse().unwrap_or(0.0),
            _ => 0.0,
        }
    }

    pub(super) fn text(v: &V) -> String {
        match v {
            V::Str(s) => s.clone(),
            V::Num(n) => crate::dimension::format_number(*n),
            V::Bool(b) => {
                if *b {
                    "True".into()
                } else {
                    "False".into()
                }
            }
            _ => String::new(),
        }
    }

    pub(super) fn truthy(v: &V) -> bool {
        match v {
            V::Bool(b) => *b,
            V::Num(n) => *n != 0.0,
            V::Str(s) => !s.is_empty(),
            _ => false,
        }
    }

    pub(super) fn is_empty(v: &V) -> bool {
        matches!(v, V::Empty) || matches!(v, V::Str(s) if s.is_empty())
    }

    /// Whether a cell keeps its tuple under NON EMPTY: it holds a value (a
    /// number that is not zero, a string that is not empty), stored or
    /// calculated. A string a rule gives counts like a number a rule
    /// gives: there are no feeders to tell the one from the other. (It did
    /// not, while `NonEmpty`, `Filter` and a process's view extract counted
    /// it; the reference server counts it where it is fed, and everywhere
    /// in a cube without feeders.)
    /// (A cell the user may not read counts by the value it holds, as on
    /// the reference server: its row stays, its cells shown empty.)
    pub(super) fn counts_as_non_empty(&mut self, coords: &[Mem]) -> Result<bool> {
        Ok(!Self::is_empty(&self.cell_unmasked(coords)?))
    }

    /// `Aggregate(set)` as one cell: the cell at a total of the set's
    /// members, worked out the way a consolidated cell is (the cube's rules
    /// apply to it; see `rules::read_total`), not the sum of the members'
    /// cells. A ratio rule gives the ratio of the totals, where the sum
    /// adds the members' ratios up. The other members of the cell that are
    /// such aggregates themselves stand as totals in the same cell (two
    /// rollups crossing are one cell). `None`: the set is summed, tuple by
    /// tuple. That is so for a set with calculated members, for tuples
    /// that are not every combination of their members (the reference
    /// server reads the first as the calculated member alone and the
    /// second as empty), beside a calculated member that is no aggregate,
    /// for a hierarchy outside the cube, and where cells may be hidden
    /// from the user (each cell is then read as the user may read it).
    pub(super) fn aggregate_cell(&mut self, set: &[Tuple], ctx: &[Mem]) -> Result<Option<V>> {
        let Some(cube) = self.cube else { return Ok(None) };
        let n = self.dims.len();
        if self.masks || self.collecting.is_some() || self.elsewhere.is_some() || ctx.len() < n {
            return Ok(None);
        }
        let mut at: Vec<Option<Vec<ElementId>>> = vec![None; n];
        if !self.totals_of(set, &mut at) {
            return Ok(None);
        }
        for p in 0..n {
            let MId::Calc(c) = ctx[p].id else { continue };
            if at[p].is_some() {
                continue;
            }
            // (Members of several hierarchies: the leaves under them all.)
            if let Some(meet) = self.calcs[c as usize].meet.clone() {
                match &meet.set {
                    Some(set) if !set.is_empty() && self.totals_of(set, &mut at) && at[p].is_some() => continue,
                    _ => return Ok(None),
                }
            }
            let expr = self.calcs[c as usize].expr.clone();
            let Expr::Call { name, args } = &*expr else { return Ok(None) };
            if !name.eq_ignore_ascii_case("aggregate") || args.len() != 1 {
                return Ok(None);
            }
            let other = self.eval_set(&args[0], ctx, None)?;
            if !self.totals_of(&other, &mut at) || at[p].is_none() {
                return Ok(None);
            }
        }
        let mut ids = Vec::with_capacity(n);
        let mut totals: Vec<Option<Arc<[ElementId]>>> = Vec::with_capacity(n);
        for (m, members) in ctx[..n].iter().zip(at) {
            match (members, m.id) {
                // One member: the member itself.
                (Some(members), _) if members.len() == 1 => {
                    ids.push(members[0]);
                    totals.push(None);
                }
                (Some(members), _) => {
                    ids.push(members[0]);
                    totals.push(Some(members.into()));
                }
                (None, MId::Element(e)) => {
                    ids.push(e);
                    totals.push(None);
                }
                (None, MId::Calc(_)) => return Ok(None),
            }
        }
        let value = match self.source {
            Some(s) => s.read_total(self.model, cube, &ids, &totals)?,
            None => Some(crate::rules::read_total(self.model, cube, &ids, &totals)?),
        };
        Ok(value.map(|v| match v {
            CellValue::Number(0.0) => V::Empty,
            CellValue::Number(n) => V::Num(n),
            CellValue::String(s) => V::Str(s),
        }))
    }

    /// The members of a set per cube position, for `aggregate_cell`: the
    /// set's tuples must be elements of the same cube hierarchies, of
    /// positions not taken in `at`, and every combination of their members
    /// (each counted once).
    pub(super) fn totals_of(&self, set: &[Tuple], at: &mut [Option<Vec<ElementId>>]) -> bool {
        let Some(first) = set.first() else { return false };
        let mut positions = Vec::with_capacity(first.len());
        for m in first {
            match self.hiers[m.h as usize].pos {
                Some(p) if p < at.len() && at[p].is_none() && !positions.contains(&p) => positions.push(p),
                _ => return false,
            }
        }
        let mut members: Vec<Vec<ElementId>> = vec![Vec::new(); positions.len()];
        let mut seen: Vec<rustc_hash::FxHashSet<ElementId>> = vec![Default::default(); positions.len()];
        let mut tuples: rustc_hash::FxHashSet<Vec<ElementId>> = Default::default();
        for t in set {
            if t.len() != first.len() {
                return false;
            }
            let mut key = Vec::with_capacity(t.len());
            for (i, m) in t.iter().enumerate() {
                let MId::Element(e) = m.id else { return false };
                if m.h != first[i].h {
                    return false;
                }
                if seen[i].insert(e) {
                    members[i].push(e);
                }
                key.push(e);
            }
            tuples.insert(key);
        }
        let all = members.iter().try_fold(1usize, |n, m| n.checked_mul(m.len()));
        if all != Some(tuples.len()) {
            return false;
        }
        for (p, m) in positions.into_iter().zip(members) {
            at[p] = Some(m);
        }
        true
    }
}
