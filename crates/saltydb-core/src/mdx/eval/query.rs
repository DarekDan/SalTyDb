//! Running a query: its named sets and members, its axes, NON EMPTY,
//! and what is read ahead for the cells it will ask for.

use super::*;

impl<'a> Evaluator<'a> {
    pub(super) fn register_with(&mut self, with: &[WithItem]) -> Result<()> {
        for item in with {
            match item {
                WithItem::Set { name, expr } => {
                    self.set_exprs.insert(NameKey::new(name), expr.clone());
                }
                WithItem::Member { path, expr, solve_order, format_string } => {
                    let (h, used) = self
                        .resolve_hierarchy(path, false)?
                        .ok_or_else(|| err(format!("calculated member '{}' needs a dimension", path[0].name)))?;
                    if self.opts.strict_names && used < 2 && path.len() > 1 {
                        return Err(err(format!(
                            "calculated member '{}' must be fully qualified as [{}].[<hierarchy>].[...]",
                            path.last().unwrap().name,
                            path[0].name
                        )));
                    }
                    if used >= path.len() {
                        return Err(err("calculated member needs a name"));
                    }
                    // (A name that is taken, by another calculated member or by
                    // an element, is an error, as on the reference server.)
                    let name = &path.last().unwrap().name;
                    let key = NameKey::new(name);
                    if self.calcs.iter().any(|c| c.h == h && NameKey::new(&c.name) == key) {
                        return Err(err(format!("calculated member '{name}' is defined twice")));
                    }
                    if path.len() - used == 1 && self.hiers[h as usize].dim.lookup_in(self.h(h), name).is_ok() {
                        return Err(err(format!("calculated member '{name}' has the name of a member")));
                    }
                    // (One named under a member is its child.)
                    let parent = match path.len() - used {
                        0 | 1 => None,
                        _ => self.find_member(h, &path[path.len() - 2].name),
                    };
                    self.calcs.push(Calc {
                        meet: None,
                        parent,
                        h,
                        name: path.last().unwrap().name.to_string(),
                        expr: Arc::new(expr.clone()),
                        solve_order: *solve_order,
                        format: format_string.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Evaluates a standalone set expression (ExecuteMDXSetExpression).
    pub fn evaluate_set(
        model: &'a Model,
        src: &str,
        opts: MdxOptions,
        filter: &'a dyn MemberFilter,
        source: Option<&'a dyn CellSource>,
    ) -> Result<AxisResult> {
        let expr = crate::mdx::parser::parse_expression(src)?;
        // Set expressions are not bound to a cube.
        let mut ev = Evaluator {
            rules_kind: None,
            model,
            cube: None,
            dims: Vec::new(),
            opts,
            filter,
            masks: false,
            hiers: Vec::new(),
            calcs: Vec::new(),
            set_exprs: HashMap::default(),
            sets: HashMap::default(),
            inline_sets: HashMap::default(),
            levels: Default::default(),
            cache: Default::default(),
            depth: 0,
            sparse_exact: false,
            extra_slots: Vec::new(),
            named_hiers: Vec::new(),
            lenient_members: true,
            source,
            foreign: HashMap::default(),
            named_cubes: Vec::new(),
            secured: filter.restricts_elements(),
            hidden_seen: HashMap::default(),
            hidden_ids: Default::default(),
            prefetched: Default::default(),
            collecting: None,
            elsewhere: None,
            evaluating: Vec::new(),
            making_sets: Vec::new(),
            meets: HashMap::default(),
            defaults: Vec::new(),
            axis_h: Vec::new(),
            members_by_id: HashMap::default(),
            databases: None,
            set_context: None,
            kept_aggregates: HashMap::default(),
            rank_tables: HashMap::default(),
            kept_sets: HashMap::default(),
            kept_tuples: 0,
            covers: HashMap::default(),
            holding: Default::default(),
            uniform: HashMap::default(),
            noted: Default::default(),
            limited: Default::default(),
            hier_orders: HashMap::default(),
            distinct: HashMap::default(),
            missing_member: std::cell::Cell::new(false),
        };
        let set = ev.eval_set(&expr, &[], None)?;
        ev.check_places(&[], std::slice::from_ref(&set))?;
        Ok(ev.axis_result(&set))
    }

    /// Executes a parsed query against this evaluator's cube.
    pub fn execute(&mut self, q: &Query) -> Result<CellsetResult> {
        // What rules work out for one cell serves the query's other cells.
        let _evaluation = crate::rules::evaluation();
        self.register_hierarchies(q);
        self.register_with(&q.with)?;
        let base = self.default_context()?;
        // Slicer.
        let slicer: Tuple = match &q.slicer {
            Some(e) => {
                let v = self.eval(e, &base, None)?;
                match v {
                    V::Set(s) if s.len() == 1 => s.into_iter().next().unwrap(),
                    V::Set(s) if s.is_empty() => vec![],
                    V::Set(_) => return Err(err("a WHERE set must contain exactly one tuple")),
                    other => self.to_tuple(other)?,
                }
            }
            None => vec![],
        };
        let ctx = self.apply_tuple(&base, &slicer);
        self.set_context = Some(ctx.clone());
        // Axes.
        // Each axis's hierarchies, known before NON EMPTY may empty it (its
        // dimensions then still stay off the slicer, as in the reference
        // server; the zero suppression of a large grid empties it inside).
        let (mut axes, empty_sets, axis_hiers) = self.eval_axes(q, &ctx)?;
        self.check_places(&slicer, &axes)?;
        self.hold_result(&axes)?;
        let non_empty: Vec<bool> = q.axes.iter().map(|a| a.non_empty).collect();
        // An axis whose set came out empty (the children of a leaf) is one
        // tuple of no members, as on the reference server: the grid's
        // cells are read at the context there. Its own NON EMPTY never
        // removes it; when NON EMPTY empties another axis, it goes too.
        let any_empty = empty_sets.iter().any(|e| *e);
        for (k, e) in empty_sets.iter().enumerate() {
            if *e {
                axes[k] = vec![Vec::new()];
            }
        }
        let fast = if self.opts.cell_by_cell || any_empty {
            None
        } else {
            match self.element_grid(&ctx, &mut axes, &non_empty)? {
                Some(cells) => Some(cells),
                None => self.calc_grid(&ctx, &mut axes, &non_empty)?,
            }
        };
        // A grid with calculated members the block path does not take: its
        // tuples of elements are still read as a block, and only the cells
        // of a calculated member are worked out one by one (reading the
        // block's cells, which are most of what their formulas ask for).
        let element_part = match fast {
            None if !self.opts.cell_by_cell && !any_empty && !non_empty.iter().any(|x| *x) => {
                self.element_part(&ctx, &axes)?
            }
            _ => None,
        };
        if fast.is_none() && element_part.is_none() {
            self.prefetch(&ctx, &axes)?;
        }
        // The cells calculated members read beyond the grid's own (a
        // measure off the axes, totals over a set): noted in one pass over
        // the grid's calculated cells and read in blocks, as for FILTER.
        // (Read one at a time, a share of the sum over 20 customer groups
        // computed each of its 400 totals on its own, a scan of the cube
        // apiece: 21.8 s for 40,000 cells.) With NON EMPTY too: telling an
        // empty tuple works out every cell of it, and the kept tuples are
        // all worked out afterwards, so nothing is read that would not be
        // (a budget-versus-actual member over 3,200 rows took 20 s read one
        // cell at a time).
        if fast.is_none() && !self.opts.cell_by_cell {
            let calc_in_ctx = ctx.iter().any(|m| matches!(m.id, MId::Calc(_)));
            let has_calc = |t: &Tuple| t.iter().any(|m| matches!(m.id, MId::Calc(_)));
            let total = axes.iter().try_fold(1usize, |acc, a| acc.checked_mul(a.len()));
            if total.is_some_and(|t| t <= PREFETCH_MAX) && (calc_in_ctx || axes.iter().any(|a| a.iter().any(has_calc)))
            {
                // (The axes applied as the cells are: the first last.)
                // (Those with a calculated member alone are kept, each put
                // together when its turn comes.)
                let mut combos = Combinations::new(axes.iter().map(Vec::as_slice).collect())?;
                let (mut grid, mut parts): (Vec<Tuple>, Vec<&Tuple>) = (Vec::new(), Vec::new());
                while combos.next_into(&mut parts) {
                    if calc_in_ctx || parts.iter().any(|t| has_calc(t)) {
                        grid.push(parts.iter().rev().flat_map(|t| t.iter().copied()).collect());
                    }
                }
                self.prefetch_calculated(&grid, &ctx)?;
            }
        }
        // NON EMPTY: keep tuples with at least one non-empty cell against
        // the other axes.
        for (k, a) in q.axes.iter().enumerate() {
            if !a.non_empty || fast.is_some() || empty_sets[k] {
                continue;
            }
            // (The other axes as they stand, their combinations walked
            // for each tuple up to its first cell that counts: they were
            // copied, and every combination of the copies listed.)
            let others: Vec<&[Tuple]> =
                axes.iter().enumerate().filter(|(i, _)| *i != k).map(|(_, s)| s.as_slice()).collect();
            // (Which tuples stay: they stay where they are and the others
            // go, no copy of each kept one beside the axis.)
            let mut keep: Vec<bool> = Vec::with_capacity(axes[k].len());
            let mut combo: Vec<&Tuple> = Vec::new();
            for (n, t) in axes[k].iter().enumerate() {
                crate::cancel::check_every(n, 256)?;
                let mut any = false;
                let mut combos = Combinations::new(others.clone())?;
                while combos.next_into(&mut combo) {
                    let mut c = self.apply_tuple(&ctx, t);
                    for part in &combo {
                        c = self.apply_tuple(&c, part);
                    }
                    if self.counts_as_non_empty(&c)? {
                        any = true;
                        break;
                    }
                }
                keep.push(any);
            }
            let mut at = 0;
            axes[k].retain(|_| {
                at += 1;
                keep[at - 1]
            });
        }
        if any_empty && axes.iter().enumerate().any(|(k, a)| !empty_sets[k] && a.is_empty()) {
            for (k, e) in empty_sets.iter().enumerate() {
                if *e {
                    axes[k].clear();
                }
            }
        }
        // Cells: axis 0 varies fastest.
        let total = axes
            .iter()
            .try_fold(1usize, |acc, a| acc.checked_mul(a.len()))
            .filter(|t| *t <= self.opts.max_cells.min(MAX_SET_TUPLES))
            .ok_or_else(|| {
                Error::MemoryLimit(format!("a cellset of more than {} cells", self.opts.max_cells.min(MAX_SET_TUPLES)))
            })?;
        let cells = match fast {
            Some(cells) => cells,
            None => {
                let mut cells = Cells::with_capacity(total);
                let mut idx = vec![0usize; axes.len()];
                for n in 0..total {
                    crate::cancel::check_every(n, 1024)?;
                    // A cell of elements only: taken from the block.
                    let ready = element_part.as_ref().and_then(|part| {
                        let mut at = 0;
                        for (k, i) in idx.iter().enumerate().rev() {
                            at = at * part.sizes[k] + part.places[k][*i]?;
                        }
                        (at < part.cells.len()).then_some((part, at))
                    });
                    if let Some((part, at)) = ready {
                        cells.push_from(&part.cells, at);
                    } else {
                        let mut c = ctx.clone();
                        for (k, a) in axes.iter().enumerate().rev() {
                            c = self.apply_tuple(&c, &a[idx[k]]);
                        }
                        cells.push(self.cell_result(&c)?);
                    }
                    for (k, a) in axes.iter().enumerate() {
                        idx[k] += 1;
                        if idx[k] < a.len() {
                            break;
                        }
                        idx[k] = 0;
                    }
                }
                cells.shrink();
                cells
            }
        };
        let mut cells = cells;
        // (The cube's annotated cells are looked up once, not its name for
        // every cell.)
        if let Some(annotated) = self.cube.and_then(|c| self.model.annotations().annotated_in(c.name())) {
            for i in 0..cells.len() {
                let has = cells.coords(i).is_some_and(&annotated);
                cells.set_annotated(i, has);
            }
        }
        let mut results: Vec<AxisResult> = axes.iter().map(|s| self.axis_result(s)).collect();
        for (r, first) in results.iter_mut().zip(&axis_hiers) {
            if let (true, Some(t)) = (r.tuples.is_empty(), first) {
                r.hierarchies = self.axis_result(std::slice::from_ref(t)).hierarchies;
            }
        }
        for (r, a) in results.iter_mut().zip(&q.axes) {
            self.restrict_attributes(r, a.properties.as_deref());
        }
        // Slicer axis: every cube dimension not on an axis.
        let used: std::collections::HashSet<usize> =
            axis_hiers.iter().flat_map(|t| t.iter().flatten()).filter_map(|m| self.hiers[m.h as usize].pos).collect();
        // WHERE members first (in their order; one of another hierarchy of
        // a dimension on an axis too, as on the reference server), then
        // default members.
        let mut slicer_members: Tuple =
            slicer.iter().filter(|m| self.hiers[m.h as usize].pos.is_some()).copied().collect();
        let given: Vec<usize> = slicer_members.iter().filter_map(|m| self.hiers[m.h as usize].pos).collect();
        slicer_members.extend((0..self.dims.len()).filter(|p| !used.contains(p) && !given.contains(p)).map(|p| ctx[p]));
        if !slicer_members.is_empty() {
            let mut r = self.axis_result(&[slicer_members]);
            self.restrict_attributes(&mut r, q.slicer_properties.as_deref());
            results.push(r);
        }
        element_formats(self.model, &results, q.axes.len(), &mut cells)?;
        Ok(CellsetResult {
            database: None,
            cube: self.cube.map(|c| c.name().to_string()).unwrap_or_default(),
            axes: results,
            cells,
            cell_properties: q.cell_properties.clone(),
            flags_pending: !self.opts.cell_flags
                && self.cube.is_some_and(|c| self.model.calculates(c) || crate::picklist::has_sources(self.model, c)),
        })
    }

    /// Takes what the axes and the cells they span hold (a grid larger than
    /// a cellset may be is not made: refused, or suppressed first).
    fn hold_result(&mut self, axes: &[Vec<Tuple>]) -> Result<()> {
        let mut bytes = 0usize;
        for a in axes {
            let width = a.first().map_or(0, Vec::len);
            // (The tuples, and the places of their members in the result.)
            bytes = bytes.saturating_add(memory::tuples(a.len(), width)).saturating_add(a.len() * width * 12);
        }
        let cells = axes.iter().try_fold(1usize, |acc, a| acc.checked_mul(a.len()));
        if let Some(cells) = cells.filter(|n| *n <= self.opts.max_cells.min(MAX_SET_TUPLES)) {
            bytes = bytes.saturating_add(memory::cells(cells, self.dims.len()));
        }
        self.holding.take(bytes)
    }

    /// Applies `DIMENSION PROPERTIES`: members then report only the listed
    /// attributes of their dimension (the reference server).
    pub(super) fn restrict_attributes(&self, r: &mut AxisResult, props: Option<&[Vec<IdPart>]>) {
        let Some(props) = props else { return };
        for m in r.tuples.members_mut() {
            let dk = NameKey::new(m.dimension.name());
            let attrs: Vec<String> = props
                .iter()
                .filter(|p| p.len() >= 2 && NameKey::new(&p[0].name) == dk)
                .filter_map(|p| m.dimension.attribute(&p[p.len() - 1].name).map(|a| a.name.clone()))
                .collect();
            m.attributes_only = Some(Arc::new(attrs));
        }
    }

    /// The axes' sets. A crossjoin on an axis is taken factor by factor, so
    /// that a zero-suppressed grid far larger than the cube's cells is not
    /// built in full (see `sparse_non_empty`); otherwise the factors are
    /// multiplied out.
    /// (Also which axes' sets came out empty, and each axis's first tuple,
    /// before any NON EMPTY.)
    pub(super) fn eval_axes(
        &mut self,
        q: &Query,
        ctx: &[Mem],
    ) -> Result<(Vec<Vec<Tuple>>, Vec<bool>, Vec<Option<Tuple>>)> {
        let mut factored: Vec<Vec<Vec<Tuple>>> = Vec::with_capacity(q.axes.len());
        // A set that comes out empty because it met a member that is not
        // there (`{Leaf.Children}`, `{Root.Parent}`) is, on the reference
        // server, a set of that missing member: the axis is one tuple of no
        // members. One that is empty otherwise (`{}`, a filter nothing
        // passes, `Descendants` of a leaf) is no tuples.
        let mut met_missing = Vec::with_capacity(q.axes.len());
        for a in &q.axes {
            let mut f = Vec::new();
            self.missing_member.set(false);
            let lenient = self.lenient_members;
            self.lenient_members = lenient || a.ignore_bad_tuples;
            let r = self.factors(&a.set, ctx, &mut f);
            self.lenient_members = lenient;
            r?;
            met_missing.push(self.missing_member.replace(false) && !a.ignore_bad_tuples);
            factored.push(f);
        }
        let empty_sets: Vec<bool> = factored
            .iter()
            .zip(&met_missing)
            .map(|(f, m)| *m && (f.is_empty() || f.iter().any(Vec::is_empty)))
            .collect();
        let mut firsts: Vec<Option<Tuple>> = factored
            .iter()
            .map(|f| f.iter().map(|s| s.first().cloned()).collect::<Option<Vec<Tuple>>>().map(|t| t.concat()))
            .collect();
        // An axis whose set came out without tuples (a filter nothing
        // passes, `NonEmpty` of empty cells) still has its hierarchies, as
        // on the reference server: they are those of the set it was made
        // from, and stay off the slicer. (They went to the slicer.)
        for (a, first) in firsts.iter_mut().enumerate() {
            if first.is_none() && !empty_sets[a] {
                let lenient = self.lenient_members;
                self.lenient_members = lenient || q.axes[a].ignore_bad_tuples;
                *first = self.sample_tuple(&q.axes[a].set, ctx).unwrap_or(None);
                self.lenient_members = lenient;
                self.missing_member.set(false);
            }
        }
        let non_empty: Vec<bool> = q.axes.iter().map(|a| a.non_empty).collect();
        // (An axis of one factor is the factor: a copy of it was made
        // beside it, a vector a tuple, for a set of the query's or the
        // result of a function a second time whole.)
        let multiplied = |f: Vec<Vec<Tuple>>| -> Result<Vec<Tuple>> {
            let mut it = f.into_iter();
            let mut acc = it.next().unwrap_or_default();
            for s in it {
                acc = crossjoin(&acc, &s, None)?;
            }
            Ok(acc)
        };
        if non_empty.iter().any(|x| *x)
            && !self.opts.cell_by_cell
            && !self.opts.dense_non_empty
            && !empty_sets.iter().any(|e| *e)
        {
            // Calculated members on an axis: the candidates are found from
            // the cells their expressions read, and that axis is kept whole.
            if let Some((elements, calculated_axis)) = self.element_factors(ctx, &factored)? {
                if let Some(mut axes) = self.sparse_non_empty(ctx, &elements, &non_empty)? {
                    if let Some(a) = calculated_axis {
                        axes[a] = multiplied(std::mem::take(&mut factored[a]))?;
                    }
                    return Ok((axes, empty_sets, firsts));
                }
            }
        }
        Ok((factored.into_iter().map(multiplied).collect::<Result<_>>()?, empty_sets, firsts))
    }

    /// A tuple of the hierarchies of a set expression that came out empty:
    /// taken from the sets it is made from (the first argument of the
    /// function that left nothing, each factor of a crossjoin), evaluated
    /// up to one tuple. `None` where nothing tells (`{}`).
    pub(super) fn sample_tuple(&mut self, e: &Expr, ctx: &[Mem]) -> Result<Option<Tuple>> {
        let crossed = |me: &mut Self, parts: &[&Expr]| -> Result<Option<Tuple>> {
            let mut out = Vec::new();
            for p in parts {
                match me.sample_tuple(p, ctx)? {
                    Some(t) => out.extend(t),
                    None => return Ok(None),
                }
            }
            Ok(Some(out))
        };
        if let Some(t) = self.eval_set(e, ctx, Some(1))?.into_iter().next() {
            return Ok(Some(t));
        }
        match e {
            Expr::Set(items) if !items.is_empty() => self.sample_tuple(&items[0], ctx),
            Expr::Call { name, args }
                if !args.is_empty()
                    && (name.eq_ignore_ascii_case("crossjoin") || name.eq_ignore_ascii_case("nonemptycrossjoin")) =>
            {
                crossed(self, &args.iter().collect::<Vec<_>>())
            }
            Expr::Binary { op: BinOp::Mul, left, right } => crossed(self, &[left, right]),
            Expr::Call { name, args } if args.len() >= 2 && name.eq_ignore_ascii_case("generate") => {
                self.sample_tuple(&args[1], ctx)
            }
            Expr::Call { args, .. } if !args.is_empty() => self.sample_tuple(&args[0], ctx),
            _ => Ok(None),
        }
    }

    /// The factors of the axes with every calculated member replaced by the
    /// members its expression reads, for finding the tuples that can be
    /// non-empty (`sparse_non_empty`), and the axis that had calculated
    /// members. A calculated cell can only have a value where one of the
    /// cells it reads has one, when its expression is a program over cells
    /// (`block_program`) that is empty over empty cells and reads members
    /// of its own hierarchy only. `None` otherwise.
    pub(super) fn element_factors(
        &mut self,
        ctx: &[Mem],
        factored: &[Vec<Vec<Tuple>>],
    ) -> Result<Option<(Vec<Vec<Vec<Tuple>>>, Option<usize>)>> {
        // (Members of two hierarchies of one dimension meeting: cell by cell.)
        if !self.note_axes(ctx, factored.iter().flatten().filter_map(|s| s.first())) {
            return Ok(None);
        }
        let calculated = |t: &Tuple| t.iter().any(|m| matches!(m.id, MId::Calc(_)));
        if !factored.iter().flatten().flatten().any(calculated) {
            return Ok(Some((factored.to_vec(), None)));
        }
        let mut out = factored.to_vec();
        let mut axis = None;
        // Per calculated member: the elements it reads at its position.
        let mut reads: HashMap<u32, Vec<ElementId>> = HashMap::default();
        for (a, sets) in factored.iter().enumerate() {
            for (f, set) in sets.iter().enumerate() {
                if !set.iter().any(calculated) {
                    continue;
                }
                if axis.is_some_and(|x| x != a) {
                    return Ok(None);
                }
                axis = Some(a);
                let mut replaced: Vec<Tuple> = Vec::with_capacity(set.len());
                for t in set {
                    let mut at = t.iter().enumerate().filter(|(_, m)| matches!(m.id, MId::Calc(_)));
                    let (j, c) = match (at.next(), at.next()) {
                        (None, _) => {
                            replaced.push(t.clone());
                            continue;
                        }
                        (Some((j, Mem { id: MId::Calc(c), .. })), None) => (j, *c),
                        _ => return Ok(None),
                    };
                    let Some(p) = self.hiers[t[j].h as usize].pos else { return Ok(None) };
                    if let std::collections::hash_map::Entry::Vacant(e) = reads.entry(c) {
                        let expr = self.calcs[c as usize].expr.clone();
                        let mut leaves = Vec::new();
                        let Some(program) = self.block_program(&expr, ctx, p, &[], &mut leaves, 0)? else {
                            return Ok(None);
                        };
                        // A value without any cell having one (a constant,
                        // a condition's other branch): every tuple counts.
                        if !Self::is_empty(&run_block(&BlockExpr::Calc(Box::new(program)), &|_| V::Empty)) {
                            return Ok(None);
                        }
                        let mut elements = Vec::with_capacity(leaves.len());
                        for leaf in &leaves {
                            match leaf.as_slice() {
                                [(q, e)] if *q == p => elements.push(*e),
                                _ => return Ok(None),
                            }
                        }
                        e.insert(elements);
                    }
                    for e in &reads[&c] {
                        let mut r = t.clone();
                        r[j] = Mem::el(t[j].h, *e);
                        replaced.push(r);
                    }
                }
                out[a][f] = replaced;
            }
        }
        Ok(Some((out, axis)))
    }

    /// The factors of a set expression: the arguments of a top-level
    /// crossjoin (function or `*`), each evaluated on its own; any other
    /// expression is one factor.
    pub(super) fn factors(&mut self, e: &Expr, ctx: &[Mem], out: &mut Vec<Vec<Tuple>>) -> Result<()> {
        match e {
            Expr::Set(items) if items.len() == 1 => self.factors(&items[0], ctx, out),
            Expr::Call { name, args } if name.eq_ignore_ascii_case("crossjoin") && !args.is_empty() => {
                args.iter().try_for_each(|a| self.factors(a, ctx, out))
            }
            Expr::Binary { op: BinOp::Mul, left, right } => {
                self.factors(left, ctx, out)?;
                self.factors(right, ctx, out)
            }
            _ => {
                out.push(self.eval_set(e, ctx, None)?);
                Ok(())
            }
        }
    }

    /// For a grid with NON EMPTY axes that is much larger than what the cube
    /// can hold: the axes with the tuples that cannot be non-empty already
    /// left out, found from the cells that can be non-zero (stored cells,
    /// and what leaf rules can calculate) instead of reading every cell of
    /// the grid. A superset of the non-empty tuples in axis order: the
    /// exact test follows on the reduced grid. `None` when the grid is
    /// small, or members other than the cube's elements are involved, or
    /// the candidates cannot be listed (rules on consolidations or strings).
    pub(super) fn sparse_non_empty(
        &mut self,
        ctx: &[Mem],
        factored: &[Vec<Vec<Tuple>>],
        non_empty: &[bool],
    ) -> Result<Option<Vec<Vec<Tuple>>>> {
        use rustc_hash::{FxHashMap, FxHashSet};
        self.sparse_exact = false;
        let Some(cube) = self.cube else { return Ok(None) };
        let n = self.dims.len();
        if ctx.len() < n || !self.note_axes(ctx, factored.iter().flatten().filter_map(|s| s.first())) {
            return Ok(None);
        }
        let sizes: Vec<u128> =
            factored.iter().map(|f| f.iter().fold(1u128, |a, s| a.saturating_mul(s.len() as u128))).collect();
        let total = sizes.iter().fold(1u128, |a, s| a.saturating_mul(*s));
        let calculated = self.model.compiled_rules(cube).is_some();
        let mut from = SPARSE_NON_EMPTY_CELLS.load(std::sync::atomic::Ordering::Relaxed);
        if calculated {
            from = from.min(SPARSE_NON_EMPTY_RULE_CELLS.load(std::sync::atomic::Ordering::Relaxed));
        }
        if total <= u128::from(from) {
            return Ok(None);
        }
        if sizes.iter().zip(non_empty).any(|(s, ne)| *ne && *s > u128::from(u64::MAX)) {
            return Ok(None);
        }
        // Which factor sets each position of the cube (the context the rest).
        let mut owner: Vec<Option<(usize, usize, usize)>> = vec![None; n];
        for (a, fs) in factored.iter().enumerate() {
            for (f, set) in fs.iter().enumerate() {
                let Some(first) = set.first() else { return Ok(None) };
                for (j, m) in first.iter().enumerate() {
                    let Some(p) = self.hiers[m.h as usize].pos else { return Ok(None) };
                    if owner[p].is_some() {
                        return Ok(None);
                    }
                    owner[p] = Some((a, f, j));
                }
                for t in set {
                    if t.len() != first.len() {
                        return Ok(None);
                    }
                    for (m, m0) in t.iter().zip(first) {
                        if !matches!(m.id, MId::Element(_))
                            || self.hiers[m.h as usize].pos != self.hiers[m0.h as usize].pos
                        {
                            return Ok(None);
                        }
                    }
                }
            }
        }
        let element = |m: &Mem| match m.id {
            MId::Element(e) => Some(e),
            MId::Calc(_) => None,
        };
        // Per position: the leaves under its members, each with the members
        // it rolls up to.
        let mut cover: Vec<FxHashMap<ElementId, Vec<ElementId>>> = vec![FxHashMap::default(); n];
        let mut leaves_only = true;
        for p in 0..n {
            let mut members: Vec<ElementId> = match owner[p] {
                Some((a, f, j)) => factored[a][f].iter().filter_map(|t| element(&t[j])).collect(),
                None => match element(&ctx[p]) {
                    Some(e) => vec![e],
                    None => return Ok(None),
                },
            };
            members.sort_unstable();
            members.dedup();
            for e in members {
                leaves_only &= self.dims[p].element_type(e) != ElementType::Consolidated;
                for (leaf, _) in self.dims[p].leaf_weights(e).iter() {
                    cover[p].entry(leaf).or_default().push(e);
                }
            }
        }
        // The cells that can be non-empty.
        let mut flat: Vec<ElementId> = Vec::new();
        let mut texts: Vec<ElementId> = Vec::new();
        // (A rule cube's cells as one key set: walked where it is held.)
        let mut listed_set: Option<Arc<crate::rules::KeySet>> = None;
        // Without rules: the region of the store to scan, each cell taken
        // to its tuples as it is met (every non-zero key of the region was
        // listed first, 4 bytes a position each, and walked afterwards).
        let mut scan: Option<Vec<Option<Vec<ElementId>>>> = None;
        if self.model.calculates(cube) {
            let region: Vec<FxHashSet<ElementId>> = cover.iter().map(|c| c.keys().copied().collect()).collect();
            let members: Vec<FxHashSet<ElementId>> =
                cover.iter().map(|c| c.values().flatten().copied().collect()).collect();
            match crate::rules::nonzero_leaves(self.model, cube, &region, &members)? {
                Some(listed) => (flat, texts, listed_set) = (listed.leaves, listed.own, listed.set),
                None => return Ok(None),
            }
        } else {
            // (A position asking for most of its dimension is left open in
            // the scan; the lookups below drop what is outside.)
            let sorted: Vec<Option<Vec<ElementId>>> = cover
                .iter()
                .zip(&self.dims)
                .map(|(c, d)| {
                    (c.len() * 2 < d.id_capacity()).then(|| {
                        let mut v: Vec<ElementId> = c.keys().copied().collect();
                        v.sort_unstable();
                        v
                    })
                })
                .collect();
            scan = Some(sorted);
        }
        // Stored strings do not roll up: one keeps the tuples of its own
        // members only, and those it keeps wherever it is stored, at a
        // total too. (Taken through the leaves like a number, a string
        // stored at a total kept no tuple: its row was dropped.)
        let texts_from = flat.len() / n.max(1);
        flat.append(&mut texts);
        // (A cube that stores no text is not walked for it, and of one that
        // does, only the strings at the members asked for are taken: every
        // string cell of the cube was listed for every such query.)
        let stored_text = cube.holds_text();
        let own: Vec<FxHashMap<ElementId, Vec<ElementId>>> = if stored_text || flat.len() / n.max(1) > texts_from {
            cover
                .iter()
                .map(|c| {
                    let mut members: FxHashMap<ElementId, Vec<ElementId>> = FxHashMap::default();
                    for e in c.values().flatten() {
                        members.entry(*e).or_insert_with(|| vec![*e]);
                    }
                    members
                })
                .collect()
        } else {
            Vec::new()
        };
        // Per factor: its tuples by their members.
        struct Factor {
            positions: Vec<usize>,
            single: FxHashMap<ElementId, Vec<u32>>,
            many: FxHashMap<Vec<ElementId>, Vec<u32>>,
            stride: u64,
        }
        let mut facs: Vec<Vec<Factor>> = Vec::with_capacity(factored.len());
        for fs in factored {
            let mut out = Vec::with_capacity(fs.len());
            let mut stride = fs.iter().fold(1u64, |a, s| a.saturating_mul(s.len() as u64));
            for set in fs {
                stride /= (set.len() as u64).max(1);
                let positions: Vec<usize> = set[0].iter().filter_map(|m| self.hiers[m.h as usize].pos).collect();
                let (mut single, mut many) = (FxHashMap::default(), FxHashMap::default());
                for (i, t) in set.iter().enumerate() {
                    let ids: Vec<ElementId> = t.iter().filter_map(element).collect();
                    if positions.len() == 1 {
                        single.entry(ids[0]).or_insert_with(Vec::new).push(i as u32);
                    } else {
                        many.entry(ids).or_insert_with(Vec::new).push(i as u32);
                    }
                }
                out.push(Factor { positions, single, many, stride });
            }
            facs.push(out);
        }
        // For a factor of one position: the tuples a leaf of the position
        // belongs to, by the leaf's id (the members covering the leaf, then
        // each member's tuples, were two searches a factor for every cell:
        // micro-optimizations audit 9). Where the leaves asked for are too
        // few of the dimension for a table as long as it, the searches stay.
        struct ByLeaf {
            index: Vec<(u32, u32)>,
            tuples: Vec<u32>,
        }
        let by_leaf = |covers: &[FxHashMap<ElementId, Vec<ElementId>>], fac: &Factor| -> Option<ByLeaf> {
            let [p] = fac.positions[..] else { return None };
            let cover = covers.get(p)?;
            let top = cover.keys().copied().max()? as usize;
            if top >= 65_536 && top / 16 > cover.len() {
                return None;
            }
            let mut index = vec![(0u32, 0u32); top + 1];
            let mut tuples: Vec<u32> = Vec::new();
            for (leaf, members) in cover {
                let start = tuples.len();
                for e in members {
                    if let Some(ix) = fac.single.get(e) {
                        tuples.extend_from_slice(ix);
                    }
                }
                index[*leaf as usize] = (u32::try_from(start).ok()?, u32::try_from(tuples.len() - start).ok()?);
            }
            Some(ByLeaf { index, tuples })
        };
        let tables = |covers: &[FxHashMap<ElementId, Vec<ElementId>>]| -> Vec<Vec<Option<ByLeaf>>> {
            facs.iter().map(|fs| fs.iter().map(|fac| by_leaf(covers, fac)).collect()).collect()
        };
        let (of_cover, of_own) = (tables(&cover), tables(&own));
        // The tuples of an axis found non-empty, by their place in its
        // crossjoin: a bit each where the crossjoin is small enough for
        // that (16 MB of bits at most), else a set of the places. (A set
        // always before: an insertion per cell and axis, and a sort of
        // the places at the end that the bits give for nothing.) The bits
        // are one array for every thread of the scan, set as each finds;
        // a set is a thread's own, put together at the end.
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        const FOUND_BITS: u128 = 1 << 27;
        let bits: Vec<Option<Vec<AtomicU64>>> = non_empty
            .iter()
            .zip(&sizes)
            .map(|(ne, size)| {
                (*ne && *size <= FOUND_BITS)
                    .then(|| (0..(*size as usize).div_ceil(64)).map(|_| AtomicU64::new(0)).collect())
            })
            .collect();
        /// What one thread keeps while it takes cells to their tuples.
        struct Worker {
            /// Per axis kept by a set: the places found.
            sets: Vec<Option<FxHashSet<u64>>>,
            hits: Vec<Vec<Vec<u32>>>,
            // (Kept through the loop: they were made anew per cell, the ids
            // per combination.)
            idx: Vec<usize>,
            ids: Vec<ElementId>,
            seen: usize,
            failed: Option<Error>,
        }
        let worker = || Worker {
            sets: non_empty.iter().zip(&bits).map(|(ne, b)| (*ne && b.is_none()).then(FxHashSet::default)).collect(),
            hits: facs.iter().map(|fs| vec![Vec::new(); fs.len()]).collect(),
            idx: Vec::new(),
            ids: Vec::new(),
            seen: 0,
            failed: None,
        };
        let visit = |w: &mut Worker, key: &[ElementId], text: bool| -> Result<()> {
            w.seen += 1;
            crate::cancel::check_every(w.seen, 65536)?;
            let (cover, by_leaf) = if text { (&own, &of_own) } else { (&cover, &of_cover) };
            let Worker { sets, hits, idx, ids, .. } = w;
            for (a, fs) in facs.iter().enumerate() {
                for (f, fac) in fs.iter().enumerate() {
                    let out = &mut hits[a][f];
                    out.clear();
                    if let Some(table) = by_leaf.get(a).and_then(|t| t[f].as_ref()) {
                        let (start, len) = table.index.get(key[fac.positions[0]] as usize).copied().unwrap_or((0, 0));
                        out.extend_from_slice(&table.tuples[start as usize..(start + len) as usize]);
                    } else if let [p] = fac.positions[..] {
                        let Some(members) = cover[p].get(&key[p]) else { return Ok(()) };
                        for e in members {
                            if let Some(ix) = fac.single.get(e) {
                                out.extend_from_slice(ix);
                            }
                        }
                    } else {
                        // Every combination of the members covering the
                        // leaf at the factor's positions.
                        let mut lists: smallvec::SmallVec<[&[ElementId]; 4]> = smallvec::SmallVec::new();
                        for &p in &fac.positions {
                            let Some(members) = cover[p].get(&key[p]) else { return Ok(()) };
                            lists.push(members);
                        }
                        idx.clear();
                        idx.resize(lists.len(), 0);
                        'combos: loop {
                            ids.clear();
                            ids.extend(lists.iter().zip(idx.iter()).map(|(l, i)| l[*i]));
                            if let Some(ix) = fac.many.get(&*ids) {
                                out.extend_from_slice(ix);
                            }
                            for d in 0..idx.len() {
                                idx[d] += 1;
                                if idx[d] < lists[d].len() {
                                    continue 'combos;
                                }
                                idx[d] = 0;
                            }
                            break;
                        }
                    }
                    if out.is_empty() {
                        return Ok(());
                    }
                }
            }
            // Positions no factor sets must be under the context's members.
            if (0..n).any(|p| owner[p].is_none() && !cover[p].contains_key(&key[p])) {
                return Ok(());
            }
            for (a, fs) in facs.iter().enumerate() {
                if !non_empty[a] {
                    continue;
                }
                idx.clear();
                idx.resize(fs.len(), 0);
                'tuples: loop {
                    let code: u64 = fs
                        .iter()
                        .zip(&hits[a])
                        .zip(idx.iter())
                        .map(|((fac, h), i)| u64::from(h[*i]) * fac.stride)
                        .sum();
                    match (&bits[a], &mut sets[a]) {
                        (Some(words), _) => {
                            words[(code / 64) as usize].fetch_or(1u64 << (code % 64), Relaxed);
                        }
                        (None, Some(set)) => {
                            set.insert(code);
                        }
                        (None, None) => {}
                    }
                    for d in 0..idx.len() {
                        idx[d] += 1;
                        if idx[d] < hits[a][d].len() {
                            continue 'tuples;
                        }
                        idx[d] = 0;
                    }
                    break;
                }
                if sets[a].as_ref().is_some_and(|set| set.len() > MAX_SET_TUPLES) {
                    return Err(Error::MemoryLimit(format!("a set of more than {MAX_SET_TUPLES} tuples")));
                }
            }
            Ok(())
        };
        let mut main = worker();
        for (i, key) in flat.chunks_exact(n.max(1)).enumerate() {
            visit(&mut main, key, i >= texts_from)?;
        }
        // The stored cells of a cube without rules, on the cores other
        // scans leave free. (On one thread, the scan was most of a query
        // whose sums then used them all.)
        let mut others: Vec<Worker> = Vec::new();
        // A rule cube's cells in a key set: parts of it on the free cores,
        // as the stored cells of a cube without rules.
        if let Some(set) = &listed_set {
            let keys = set.len();
            let threads = crate::numa::cores().clamp(1, 16).min(keys / (1 << 16)).max(1);
            if threads == 1 {
                for i in 0..keys {
                    visit(&mut main, &set.key(i), false)?;
                }
            } else {
                let part = keys.div_ceil(threads);
                others = crate::par::scope(|s| {
                    let parts: Vec<_> = (0..threads)
                        .map(|t| {
                            let (visit, worker) = (&visit, &worker);
                            crate::par::spawn(s, move || {
                                let mut w = worker();
                                for i in t * part..keys.min((t + 1) * part) {
                                    if let Err(e) = visit(&mut w, &set.key(i), false) {
                                        w.failed = Some(e);
                                        break;
                                    }
                                }
                                w
                            })
                        })
                        .collect();
                    parts.into_iter().map(|p| p.join().expect("listing thread")).collect()
                });
            }
        }
        if let Some(region) = &scan {
            others = cube.scan_numbers(region, worker, |w, k, v| {
                if v != 0.0 && w.failed.is_none() {
                    w.failed = visit(w, k, false).err();
                }
            });
        }
        if let Some(e) = others.iter_mut().find_map(|w| w.failed.take()) {
            return Err(e);
        }
        let mut failed: Option<Error> = None;
        if stored_text {
            cube.with_store(|s| {
                s.for_each_text(|k, v| {
                    if failed.is_none()
                        && !v.is_empty()
                        && k.len() == n
                        && k.iter().zip(&own).all(|(e, o)| o.contains_key(e))
                    {
                        failed = visit(&mut main, k, true).err();
                    }
                })
            });
        }
        if let Some(e) = failed {
            return Err(e);
        }
        // Per axis: the places found, ascending.
        let mut cand: Vec<Option<Vec<u64>>> = Vec::with_capacity(non_empty.len());
        for (a, words) in bits.iter().enumerate() {
            let codes = match (words, main.sets[a].take()) {
                (Some(words), _) => {
                    let count: usize = words.iter().map(|w| w.load(Relaxed).count_ones() as usize).sum();
                    if count > MAX_SET_TUPLES {
                        return Err(Error::MemoryLimit(format!("a set of more than {MAX_SET_TUPLES} tuples")));
                    }
                    let mut codes = Vec::with_capacity(count);
                    for (w, word) in words.iter().enumerate() {
                        let mut word = word.load(Relaxed);
                        while word != 0 {
                            codes.push(w as u64 * 64 + u64::from(word.trailing_zeros()));
                            word &= word - 1;
                        }
                    }
                    Some(codes)
                }
                (None, Some(mut set)) => {
                    for other in &mut others {
                        if let Some(more) = other.sets[a].take() {
                            set.extend(more);
                        }
                    }
                    if set.len() > MAX_SET_TUPLES {
                        return Err(Error::MemoryLimit(format!("a set of more than {MAX_SET_TUPLES} tuples")));
                    }
                    let mut codes: Vec<u64> = set.into_iter().collect();
                    codes.sort_unstable();
                    Some(codes)
                }
                (None, None) => None,
            };
            cand.push(codes);
        }
        self.sparse_exact = scan.is_some() && leaves_only;
        // The axes: candidates in crossjoin order, the others multiplied out.
        let mut axes = Vec::with_capacity(factored.len());
        for ((fs, set), facs) in factored.iter().zip(cand).zip(&facs) {
            match set {
                Some(codes) => {
                    let mut tuples = Vec::with_capacity(codes.len());
                    for code in codes {
                        let mut t: Tuple = Vec::with_capacity(fs.iter().map(|s| s[0].len()).sum());
                        for (s, fac) in fs.iter().zip(facs) {
                            t.extend_from_slice(&s[((code / fac.stride) % s.len() as u64) as usize]);
                        }
                        tuples.push(t);
                    }
                    axes.push(tuples);
                }
                None => {
                    let mut it = fs.iter();
                    let mut acc = it.next().cloned().unwrap_or_default();
                    for s in it {
                        acc = crossjoin(&acc, s, None)?;
                    }
                    axes.push(acc);
                }
            }
        }
        Ok(Some(axes))
    }

    /// The tuples of a crossjoin of `factors` whose cell (in `ctx`) is not
    /// empty, or with `filter`, whose cell at some tuple of `filter` is not
    /// (`NonEmpty`, `NonEmptyCrossJoin`), in crossjoin order, at most
    /// `limit`. A crossjoin far larger than the cube's cells is narrowed
    /// to the tuples that can be non-empty, found from the cells as for
    /// `NON EMPTY` on an axis (`sparse_non_empty`; `filter` is one more
    /// factor that is not kept); the exact test follows, its cells read in
    /// blocks. (Tuple by tuple, a cell read each, 4M tuples of customers by
    /// products took 4 s where the axis takes 0.4.)
    pub(super) fn non_empty_tuples(
        &mut self,
        mut factors: Vec<Vec<Tuple>>,
        mut filter: Option<Vec<Tuple>>,
        ctx: &[Mem],
        limit: Option<usize>,
    ) -> Result<Vec<Tuple>> {
        let fast = !self.opts.cell_by_cell && !self.opts.dense_non_empty;
        let mut narrowed = None;
        if fast && !factors.is_empty() {
            // (The sets handed over for the look and taken back: they were
            // copied for it.)
            let mut factored = vec![std::mem::take(&mut factors)];
            let mut non_empty = vec![true];
            if let Some(f) = filter.take() {
                factored.push(vec![f]);
                non_empty.push(false);
            }
            // (Only where the filter's tuples are elements of positions the
            // set does not set: `sparse_non_empty` refuses the rest.)
            if let Some(mut axes) = self.sparse_non_empty(ctx, &factored, &non_empty)? {
                narrowed = Some(axes.swap_remove(0));
            }
            if factored.len() == 2 {
                filter = factored.pop().and_then(|mut f| f.pop());
            }
            factors = factored.pop().unwrap_or_default();
        }
        let set = match narrowed {
            // Stored leaf cells that hold a value, one a tuple: there is
            // nothing left to test. (Each of 885,000 tuples was read as a
            // cell here, and again for the grid: 0.8 s where the same set
            // on a NON EMPTY axis takes 0.25.)
            Some(mut s) if self.sparse_exact && filter.is_none() && self.elsewhere.is_none() => {
                if let Some(l) = limit {
                    s.truncate(l);
                }
                return Ok(s);
            }
            Some(s) => s,
            None => {
                // The product of the sets, a block of it at a time: its
                // cells read ahead, its tuples tested, those that hold
                // something kept. (The whole product was made first, up to
                // twenty million tuples for a result that may be a few; with
                // a limit too, which now ends the walk.)
                let mut out = Vec::new();
                if factors.is_empty() {
                    return Ok(out);
                }
                let mut combos = Combinations::new(factors.iter().map(Vec::as_slice).collect())?;
                let mut parts: Vec<&Tuple> = Vec::new();
                loop {
                    crate::cancel::check()?;
                    let mut block: Vec<Tuple> = Vec::new();
                    while block.len() < NON_EMPTY_BLOCK && combos.next_into(&mut parts) {
                        block.push(parts.iter().flat_map(|t| t.iter().copied()).collect());
                    }
                    if block.is_empty() {
                        return Ok(out);
                    }
                    self.non_empty_of(block, filter.as_deref(), ctx, limit, fast, &mut out)?;
                    if limit.is_some_and(|l| out.len() >= l) {
                        return Ok(out);
                    }
                }
            }
        };
        let mut out = Vec::new();
        self.non_empty_of(set, filter.as_deref(), ctx, limit, fast, &mut out)?;
        Ok(out)
    }

    /// The tuples of `set` that hold something (see `non_empty_tuples`),
    /// added to `out` up to `limit` of them in all.
    fn non_empty_of(
        &mut self,
        set: Vec<Tuple>,
        filter: Option<&[Tuple]>,
        ctx: &[Mem],
        limit: Option<usize>,
        fast: bool,
        out: &mut Vec<Tuple>,
    ) -> Result<()> {
        // The cells read ahead in blocks (not when a limit may stop early:
        // they are then read as the loop gets to them).
        if fast && limit.is_none() {
            let filter_ref = filter;
            self.prefetch_for(&set, ctx, |me, c| {
                match filter_ref {
                    None => {
                        me.cell(c)?;
                    }
                    Some(fs) => {
                        for f in fs {
                            let c2 = me.apply_tuple(c, f);
                            me.cell(&c2)?;
                        }
                    }
                }
                Ok(())
            })?;
        }
        for t in set {
            if limit.is_some_and(|l| out.len() >= l) {
                break;
            }
            let c = self.apply_tuple(ctx, &t);
            let nonempty = match filter {
                None => !Self::is_empty(&self.cell_unmasked(&c)?),
                Some(fs) => {
                    let mut any = false;
                    for f in fs {
                        let c2 = self.apply_tuple(&c, f);
                        if !Self::is_empty(&self.cell_unmasked(&c2)?) {
                            any = true;
                            break;
                        }
                    }
                    any
                }
            };
            if nonempty {
                out.push(t);
            }
        }
        Ok(())
    }

    /// Reads ahead what the calculated cells of a grid read (see `execute`),
    /// when it is worth it: a sample of them is evaluated first, and only
    /// when what they read includes totals or other cubes' cells (each a
    /// computation or a scan of its own when read alone) are all of them
    /// noted and read in blocks. Formulas over leaf cells, or over cells
    /// they do not read, would only be evaluated twice: a median over a set
    /// of 20,000 at 100 cells took 0.57 s where it takes 0.32.
    pub(super) fn prefetch_calculated(&mut self, grid: &[Tuple], ctx: &[Mem]) -> Result<()> {
        if grid.len() < PREFETCH_MIN || self.collecting.is_some() {
            return Ok(());
        }
        let step = (grid.len() / PREFETCH_SAMPLE).max(1);
        self.collecting = Some(Wanted::default());
        self.noted.clear();
        for t in grid.iter().step_by(step).take(PREFETCH_SAMPLE) {
            let c = self.apply_tuple(ctx, t);
            let _ = self.cell(&c);
        }
        let wanted = self.collecting.take().unwrap_or_default();
        self.noted.clear();
        let costly = !wanted.named.is_empty()
            || wanted.own.iter().any(|ids| {
                ids.iter()
                    .zip(&self.dims)
                    .any(|(e, d)| (*e as usize) < d.id_capacity() && d.element_type(*e) == ElementType::Consolidated)
            });
        if costly {
            self.prefetch_for(grid, ctx, |me, c| me.cell(c).map(|_| ()))?;
        }
        Ok(())
    }

    /// The key a value over `set` (the same everywhere) is kept under at
    /// `ctx`: the set, the expression, the function, and the context with
    /// the set's hierarchies replaced as its tuples replace them. `None`
    /// when the set is empty or its tuples are not of the same hierarchies.
    pub(super) fn kept_key(
        &mut self,
        set: &Arc<Vec<Tuple>>,
        expr: Option<&Expr>,
        tag: u8,
        ctx: &[Mem],
    ) -> Option<KeptKey> {
        // (Not when every cell goes through the interpreter as written.)
        if self.opts.cell_by_cell {
            return None;
        }
        let first = set.first()?;
        let uniform = match self.uniform.get(&(Arc::as_ptr(set) as usize)) {
            Some((_, u)) => *u,
            None => {
                let u = !set.iter().any(|x| x.len() != first.len() || x.iter().zip(first).any(|(a, b)| a.h != b.h));
                self.uniform.insert(Arc::as_ptr(set) as usize, (set.clone(), u));
                u
            }
        };
        if !uniform {
            return None;
        }
        let at = self.apply_tuple(ctx, first);
        Some((Arc::as_ptr(set) as usize, expr.map_or(0, |e| std::ptr::from_ref(e) as usize), tag, at))
    }

    /// A set function's result over a set that is the same everywhere (see
    /// `kept_sets`): the result kept from an earlier call at the same key,
    /// or the set to compute it from and the key to keep it under, or
    /// neither (the set is evaluated as usual). In a noting pass a key
    /// already noted gives an empty result.
    pub(super) fn kept_set(
        &mut self,
        e: &Expr,
        expr: Option<&Expr>,
        tag: u8,
        ctx: &[Mem],
        limit: Option<usize>,
    ) -> Result<Kept> {
        let Some(shared) = self.shared_set(e, ctx)? else { return Ok(Kept::Not) };
        let Some(key) = self.kept_key(&shared, expr, tag, ctx) else {
            return Ok(Kept::Compute(None, shared));
        };
        if self.collecting.is_some() {
            if !self.noted.insert(key) {
                return Ok(Kept::Done(Vec::new()));
            }
            return Ok(Kept::Compute(None, shared));
        }
        if let Some((_, out)) = self.kept_sets.get(&key) {
            // As much of it as is asked for (its first item, at every
            // cell of a member: the whole of 20,000 tuples was copied each
            // time, 0.18 ms a cell). All of it where elements are hidden
            // from the user: they go before the limit counts.
            let n = if self.secured { out.len() } else { limit.map_or(out.len(), |l| l.min(out.len())) };
            return Ok(Kept::Done(out[..n].iter().map(|&i| shared[i as usize].clone()).collect()));
        }
        Ok(Kept::Compute(Some((key, shared.clone())), shared))
    }

    /// Whether no tuple of a set of the query's is in it twice: found once
    /// for the set, by its address.
    pub(super) fn distinct(&mut self, set: &Arc<Vec<Tuple>>) -> bool {
        let at = Arc::as_ptr(set) as usize;
        if let Some((_, d)) = self.distinct.get(&at) {
            return *d;
        }
        let d = super::functions::all_different(set) || {
            // (By element, as `Except` and `Intersect` compare: see `ByElement`.)
            let mut seen: std::collections::HashSet<super::ByElement<'_>> =
                std::collections::HashSet::with_capacity(set.len());
            set.iter().all(|t| seen.insert(super::ByElement(t)))
        };
        self.distinct.insert(at, (set.clone(), d));
        d
    }

    /// Keeps a result `kept_set` asked for: the places in the set of the
    /// result's tuples, in their order.
    pub(super) fn keep_set(&mut self, key: Option<(KeptKey, Arc<Vec<Tuple>>)>, out: &[u32]) {
        if let (Some((key, set)), None) = (key, &self.collecting) {
            if self.kept_tuples + out.len() > super::KEPT_TUPLES {
                return;
            }
            self.kept_tuples += out.len();
            self.kept_sets.insert(key, (set, Arc::from(out)));
        }
    }

    /// `Rank` of `t` in a set that is the same everywhere, by a value or by
    /// place, from a table made once per context outside the set's
    /// hierarchies: the place of the tuple's first occurrence (0 when it is
    /// not in the set), or one more than the tuples whose value is larger
    /// (ties share a rank). `None` when no table can be kept.
    pub(super) fn ranked(
        &mut self,
        set: Arc<Vec<Tuple>>,
        by: Option<&Expr>,
        ctx: &[Mem],
        t: &Tuple,
    ) -> Result<Option<f64>> {
        let Some(key) = self.kept_key(&set, by, 0, ctx) else { return Ok(None) };
        if self.collecting.is_some() && self.noted.contains(&key) {
            return Ok(Some(0.0));
        }
        let table = match self.rank_tables.get(&key) {
            Some((_, table)) => table.clone(),
            None => {
                let mut places: HashMap<Tuple, (usize, f64)> =
                    HashMap::with_capacity_and_hasher(set.len(), Default::default());
                let mut values = Vec::new();
                for (i, x) in set.iter().enumerate() {
                    let v = match by {
                        Some(e) => {
                            let c = self.apply_tuple(ctx, x);
                            Self::num(&self.eval_scalar(e, &c)?)
                        }
                        None => 0.0,
                    };
                    places.entry(x.clone()).or_insert((i, v));
                    if by.is_some() && !v.is_nan() {
                        values.push(v);
                    }
                }
                values.sort_by(|a, b| b.partial_cmp(a).expect("no NaN"));
                let table = Arc::new(RankTable { places, values });
                if self.collecting.is_some() {
                    // (Values read as empty while cells are noted: not kept.)
                    self.noted.insert(key);
                } else {
                    self.rank_tables.insert(key, (set.clone(), table.clone()));
                }
                table
            }
        };
        Ok(Some(match table.places.get(t) {
            None => 0.0,
            Some((i, own)) => match by {
                None => (i + 1) as f64,
                Some(_) => (table.values.partition_point(|v| v > own) + 1) as f64,
            },
        }))
    }

    /// Reads, as one slice, the cells that evaluating `f` for every tuple of
    /// a set will need (FILTER, ORDER, TOPCOUNT over cell values): `f` runs
    /// once with cells not yet read reading as empty while their addresses
    /// are noted, the cells are read in blocks into `prefetched`, and the
    /// caller then evaluates for real. Nothing is cached meanwhile.
    pub(super) fn prefetch_for(
        &mut self,
        set: &[Tuple],
        ctx: &[Mem],
        mut f: impl FnMut(&mut Self, &[Mem]) -> Result<()>,
    ) -> Result<()> {
        let Some(cube) = self.cube else { return Ok(()) };
        if set.len() < PREFETCH_MIN || self.collecting.is_some() {
            return Ok(());
        }
        self.collecting = Some(Wanted::default());
        self.noted.clear();
        for t in set {
            let c = self.apply_tuple(ctx, t);
            let _ = f(self, &c);
        }
        self.noted.clear();
        let Wanted { mut own, named: mut wanted } = self.collecting.take().unwrap_or_default();
        own.sort_unstable();
        own.dedup();
        wanted.sort_unstable();
        wanted.dedup();
        if own.len() + wanted.len() < PREFETCH_MIN {
            return Ok(());
        }
        // The query's own cells, read as its expressions read them: they go
        // to `prefetched`, by their coordinates alone.
        for chunk in own.chunks(PREFETCH_BATCH) {
            let values = match self.source {
                Some(source) => source.read_cells(self.model, cube, crate::places::Places::of(chunk)?)?,
                None => {
                    let refs: Vec<&[ElementId]> = chunk.iter().map(Vec::as_slice).collect();
                    self.model.read_many(cube, &refs)?
                }
            };
            self.prefetched.extend(chunk.iter().cloned().zip(values));
        }
        // Cells named with their cube, `[cube].(tuple)`: per cube, to the
        // cache those reads look in.
        let mut at = 0;
        while at < wanted.len() {
            let name = wanted[at].0.clone();
            let end = at + wanted[at..].iter().take_while(|(c, _)| *c == name).count();
            let target = self.model.cube(&name)?.clone();
            for chunk in wanted[at..end].chunks(PREFETCH_BATCH) {
                let refs: Vec<&[ElementId]> = chunk.iter().map(|(_, ids)| ids.as_slice()).collect();
                let values = match self.source {
                    Some(source) => source.read_cells(self.model, &target, crate::places::Places::of(&refs)?)?,
                    None => self.model.read_many(&target, &refs)?,
                };
                for ((_, ids), v) in chunk.iter().zip(values) {
                    let as_v = match v {
                        CellValue::Number(0.0) => V::Empty,
                        CellValue::Number(n) => V::Num(n),
                        CellValue::String(s) => V::Str(s),
                    };
                    self.foreign.insert((name.clone(), ids.clone()), as_v);
                }
            }
            at = end;
        }
        Ok(())
    }
}
