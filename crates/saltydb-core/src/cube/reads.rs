//! A cube's cells read: one or many, consolidated by sums over leaves (on
//! threads, or from a grid of a slice's leaves), the latest rule values, and
//! the cells changed between two versions.

use super::*;

impl Cube {
    ///
    /// The element of the last dimension says whether a cell holds text,
    /// as on the reference server: a text element of another dimension is
    /// a leaf like any.
    pub fn classify(dims: &[Arc<Dimension>], coords: &[ElementId]) -> CellKind {
        // (One look at each element: this is asked several times a cell.)
        let (mut last, mut consolidated) = (ElementType::Numeric, false);
        for (d, &c) in dims.iter().zip(coords) {
            last = d.element_type(c);
            consolidated |= last == ElementType::Consolidated;
        }
        if last == ElementType::String {
            CellKind::String
        } else if consolidated {
            CellKind::ConsolidatedNumeric
        } else {
            CellKind::Numeric
        }
    }

    /// Whether a cell holds text.
    pub fn is_text(dims: &[Arc<Dimension>], coords: &[ElementId]) -> bool {
        dims.last().zip(coords.last()).is_some_and(|(d, &c)| d.element_type(c) == ElementType::String)
    }

    /// Reads one cell. `dims` must be the cube's dimensions from the same
    /// model snapshot that produced `coords`; `model_generation` identifies
    /// that snapshot for cache validation.
    /// What the cube stores at `coords` now, as a number or (`text`) a
    /// text: 0 or the empty text where nothing is stored. Under the cube's
    /// commit lock, what a write about to be applied replaces.
    pub fn stored_now(&self, coords: &[ElementId], text: bool) -> CellValue {
        #[cfg(test)]
        STORED_NOW_READS.with(|n| n.set(n.get() + 1));
        match text {
            true => CellValue::String(self.with_view(None, |v| v.get_text(coords).to_string())),
            false => CellValue::Number(self.with_view(None, |v| v.get_number(coords))),
        }
    }

    /// [`Self::stored_now`] of the cells of an overlay, numbers then texts
    /// (as `Overlay::numbers` and `Overlay::texts` give them), the cells'
    /// lock taken once for each `STORED_NOW_PART` of them.
    pub(crate) fn stored_now_of(&self, cells: &crate::store::Overlay) -> (Vec<f64>, Vec<String>) {
        #[cfg(test)]
        STORED_NOW_READS.with(|n| n.set(n.get() + cells.len() as u64));
        let mut numbers = Vec::with_capacity(cells.len());
        let mut keys = cells.numbers().map(|(k, _)| k).peekable();
        while keys.peek().is_some() {
            self.with_view(None, |v| numbers.extend(keys.by_ref().take(STORED_NOW_PART).map(|k| v.get_number(k))));
        }
        let mut texts = Vec::new();
        let mut keys = cells.texts().map(|(k, _)| k).peekable();
        while keys.peek().is_some() {
            self.with_view(None, |v| {
                texts.extend(keys.by_ref().take(STORED_NOW_PART).map(|k| v.get_text(k).to_string()))
            });
        }
        (numbers, texts)
    }

    pub fn read(&self, dims: &[Arc<Dimension>], coords: &[ElementId], model_generation: u64) -> CellValue {
        let at = self.snapshot_version();
        match Self::classify(dims, coords) {
            CellKind::Numeric => CellValue::Number(self.with_view(at, |v| v.get_number(coords))),
            CellKind::String => CellValue::String(self.with_view(at, |v| v.get_text(coords).to_string())),
            CellKind::ConsolidatedNumeric => {
                CellValue::Number(self.read_consolidated(dims, coords, model_generation, at))
            }
        }
    }

    pub(super) fn read_consolidated(
        &self,
        dims: &[Arc<Dimension>],
        coords: &[ElementId],
        model_generation: u64,
        at: Option<u64>,
    ) -> f64 {
        // A value kept for the version is taken without the cells' lock: a
        // version is published once its cells are in, and a value is kept
        // for it only by a reader that saw them. (Every reader of a cube
        // took the cells' lock for a total kept.)
        let seen = (model_generation, at.unwrap_or_else(|| self.data_version()));
        if let Some(Some(x)) = self.cache.read(coords, |c| c.get(seen, coords)) {
            self.used();
            return x;
        }
        let _charging = self.charging();
        // The version is read with the cells' lock held, so the value
        // computed matches it.
        let (state, value) = self.with_view(at, |v| {
            let state = (model_generation, at.unwrap_or_else(|| self.data_version()));
            if state != seen {
                if let Some(Some(x)) = self.cache.read(coords, |c| c.get(state, coords)) {
                    self.used();
                    return (state, Err(x));
                }
            }
            // The sum of an earlier version, with the terms of the cells
            // changed since as they are now added to it and their terms as
            // they were taken away.
            let known = self.latest.read(coords, |l| l.get(coords).copied()).flatten();
            if let Some((structure, version, mut sum, updates)) = known {
                if structure == state.0 && version < state.1 && updates < LATEST_UPDATES {
                    if self.base.is_some() {
                        self.lists_writes.store(true, Ordering::Relaxed);
                    }
                    if let Some(changed) = self.changes.lock().changed(version, state.1, LATEST_CHANGES) {
                        let weights: Vec<LeafWeights> =
                            dims.iter().zip(coords).map(|(d, &c)| d.leaf_weights(c)).collect();
                        let mut moved = 0.0;
                        for (k, old) in &changed {
                            let new = v.get_number(k);
                            if new != *old {
                                if let (Some(is), Some(was)) =
                                    (leaf_term(&weights, k, new), leaf_term(&weights, k, *old))
                                {
                                    sum.add(is);
                                    sum.add(-was);
                                    moved += is.abs() + was.abs();
                                }
                            }
                        }
                        // (Left too small to be told from rounding: summed
                        // from the leaves below.)
                        if sum.settled(moved).is_some() {
                            crate::rules::stats::bump(|s| s.values_updated += 1);
                            return (state, Ok((sum, updates + 1)));
                        }
                    }
                }
            }
            // A scan of a large store runs without the cells' lock (writers
            // and other readers carry on); lookups are quick enough under it.
            if v.numeric_len() >= DETACH_CELLS && !enumerates(dims, coords) {
                return (state, Ok((Sum::default(), u32::MAX)));
            }
            (state, Ok((consolidate(v, dims, coords), 0)))
        });
        let value = match value {
            Ok((_, u32::MAX)) => {
                let detached = self.with_view(at, |v| v.detach());
                Ok((consolidate(&detached.view(), dims, coords), 0))
            }
            other => other,
        };
        match value {
            Err(cached) => cached,
            Ok((sum, updates)) => {
                let value = sum.value();
                let limit = crate::striped::share(self.cache_limit);
                self.cache.write(coords, |c| c.put(state, coords, value, limit));
                self.used();
                self.latest.write(coords, |latest| {
                    if latest.len() >= crate::striped::share(LATEST_ENTRIES) {
                        latest.clear();
                    }
                    // Kept unless a newer version got there first.
                    if latest.get(coords).is_none_or(|(s, v, ..)| *s != state.0 || *v < state.1) {
                        latest.insert(coords, (state.0, state.1, sum.normalized(), updates));
                    }
                });
                value
            }
        }
    }

    /// The last value kept for a consolidation of this cube with rules.
    pub(crate) fn rule_latest_get(&self, coords: &[ElementId]) -> Option<RuleLatest> {
        self.rule_latest.read(coords, |l| l.map.get(coords).cloned()).flatten()
    }

    /// Keeps a consolidation of this cube with rules, unless a newer
    /// version of it is kept already.
    pub(crate) fn rule_latest_put(&self, coords: &[ElementId], mut value: RuleLatest) {
        // (Not what a transaction or a sandbox sees: it cannot be brought
        // up to date, and would stand in the way of what everyone else does.)
        if is_private_version(value.version) || value.deps.iter().any(|v| is_private_version(*v)) {
            return;
        }
        let share = crate::striped::share(LATEST_ENTRIES);
        self.rule_latest.write(coords, |kept| {
            // (The entries of a cube at one state have the same versions of
            // the cubes its rules read: held once a stripe, not a list each.)
            match &kept.deps {
                Some(d) if **d == *value.deps => value.deps = d.clone(),
                _ => kept.deps = Some(value.deps.clone()),
            }
            let latest = &mut kept.map;
            if latest.len() >= share {
                latest.clear();
            }
            // Newer: of a later version of this cube, or of the same with later
            // versions of the cubes its rules read (writes to those alone leave
            // this cube's version as it is; a value not moved forward for them
            // was brought up to date again from its first version at every read,
            // through every write since).
            let newer = |l: &RuleLatest| {
                l.version < value.version
                    || (l.version == value.version
                        && l.deps.len() == value.deps.len()
                        && l.deps != value.deps
                        && l.deps.iter().zip(value.deps.iter()).all(|(was, is)| was <= is))
            };
            if latest.get(coords).is_none_or(|l| l.structure != value.structure || newer(l)) {
                latest.insert(coords, value);
            }
        });
    }

    /// Reads many cells at once. Consolidations not cached are computed as
    /// one slice: a single pass over the stored cells when that is cheaper
    /// than computing them one by one.
    /// The numeric leaf cells among `coords` read by one region scan, in
    /// the order of `coords` (zero for the other kinds of cell); `None`
    /// when the cells are not a grid worth scanning (consolidated cells
    /// among them, or a region holding far more cells than the grid).
    /// The numeric leaves of a large block of cells (0 for the others),
    /// read on several threads, each looking for a cell near the one
    /// before. `None` when there is one core to spare or less: a sparse
    /// grid of 100,000 leaves took 18 ms on one.
    pub(super) fn leaves_on_threads(
        &self,
        at: Option<u64>,
        dims: &[Arc<Dimension>],
        coords: &[&[ElementId]],
    ) -> Option<Vec<f64>> {
        let busy = take_threads();
        let threads = busy.0.min(coords.len() / 8192);
        if threads < 2 {
            return None;
        }
        let detached = self.with_view(at, |v| v.detach());
        let mut out = vec![0.0; coords.len()];
        let per = coords.len().div_ceil(threads);
        crate::par::scope(|s| {
            for (slots, cells) in out.chunks_mut(per).zip(coords.chunks(per)) {
                let detached = &detached;
                crate::par::spawn(s, move || {
                    let view = detached.view();
                    let mut near = crate::store::ReadCursor::default();
                    for (slot, c) in slots.iter_mut().zip(cells) {
                        if c.len() == dims.len() && Self::classify(dims, c) == CellKind::Numeric {
                            *slot = view.get_number_near(&mut near, c);
                        }
                    }
                });
            }
        });
        Some(out)
    }

    pub(super) fn leaf_grid(
        &self,
        v: &StoreView<'_>,
        dims: &[Arc<Dimension>],
        coords: &[&[ElementId]],
    ) -> Option<Vec<CellValue>> {
        let store = v.plain()?;
        let n = dims.len();
        // Distinct ids per position (each checked once); every coordinate
        // must be a numeric leaf.
        let mut per_pos: Vec<Vec<ElementId>> = vec![Vec::new(); n];
        let mut seen: Vec<Vec<bool>> = dims.iter().map(|d| vec![false; d.id_capacity()]).collect();
        for c in coords {
            if c.len() != n {
                return None;
            }
            for (p, &e) in c.iter().enumerate() {
                let slot = seen[p].get_mut(e as usize)?;
                if !*slot {
                    if dims[p].element_type(e) != ElementType::Numeric {
                        return None;
                    }
                    *slot = true;
                    per_pos[p].push(e);
                }
            }
        }
        for ids in per_pos.iter_mut() {
            ids.sort_unstable();
        }
        let combos = per_pos.iter().try_fold(1usize, |acc, ids| acc.checked_mul(ids.len()))?;
        // The grid should fill most of its box (sparse grids are cheaper by lookup).
        if combos > coords.len() * 2 {
            return None;
        }
        let region: Vec<Option<Vec<ElementId>>> =
            per_pos.iter().zip(dims).map(|(ids, d)| (ids.len() * 2 < d.id_capacity()).then(|| ids.clone())).collect();
        let tasks = {
            let busy = crate::cube::take_threads();
            let tasks = store.scan_tasks(busy.0 * 4, &region);
            let spanned: usize = tasks.iter().map(|t| t.cells()).sum();
            if spanned > coords.len() * 4 {
                return None;
            }
            (tasks, busy)
        };
        let (tasks, busy) = tasks;
        // Index of every id at every position, and the grid in mixed radix.
        let index: Vec<Vec<u32>> = per_pos
            .iter()
            .zip(dims)
            .map(|(ids, d)| {
                let mut t = vec![u32::MAX; d.id_capacity()];
                for (i, &e) in ids.iter().enumerate() {
                    if let Some(slot) = t.get_mut(e as usize) {
                        *slot = i as u32;
                    }
                }
                t
            })
            .collect();
        let mut strides = vec![1usize; n];
        for p in (0..n.saturating_sub(1)).rev() {
            strides[p] = strides[p + 1] * per_pos[p + 1].len();
        }
        let slot = |k: &[ElementId]| -> Option<usize> {
            let mut at = 0usize;
            for p in 0..n {
                let i = *index[p].get(k[p] as usize)?;
                if i == u32::MAX {
                    return None;
                }
                at += i as usize * strides[p];
            }
            Some(at)
        };
        let grid: Vec<std::sync::atomic::AtomicU64> =
            (0..combos).map(|_| std::sync::atomic::AtomicU64::new(0)).collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        crate::par::scope(|s| {
            for _ in 0..busy.0.max(1) {
                crate::par::spawn(s, || loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&task) = tasks.get(i) else { break };
                    store.scan_task(task, &region, &mut |k, x| {
                        if let Some(at) = slot(k) {
                            grid[at].store(x.to_bits(), Ordering::Relaxed);
                        }
                    });
                });
            }
        });
        drop(busy);
        // (As the cells they are read as: one pass over a million of them.)
        Some(
            coords
                .iter()
                .map(|c| CellValue::Number(slot(c).map_or(0.0, |at| f64::from_bits(grid[at].load(Ordering::Relaxed)))))
                .collect(),
        )
    }

    pub fn read_many(&self, dims: &[Arc<Dimension>], coords: &[&[ElementId]], model_generation: u64) -> Vec<CellValue> {
        let _charging = self.charging();
        let at = self.snapshot_version();
        // A large grid of leaf cells: one scan of the region they span
        // instead of a lookup per cell, when the region is about as dense
        // as the grid.
        let grid = if coords.len() >= GRID_SCAN_CELLS {
            self.with_view(at, |v| self.leaf_grid(v, dims, coords))
        } else {
            None
        };
        if let Some(g) = grid {
            // Numeric leaves all of them: the values as read.
            return g;
        }
        // (Made after the grid has had its turn: a million cells of
        // nothing were written first and thrown away.)
        let mut out = vec![CellValue::Number(0.0); coords.len()];
        // A large block that is no dense grid: its numeric leaves on the
        // cores other scans leave free.
        let grid: Option<Vec<f64>> =
            if coords.len() >= GRID_SCAN_CELLS { self.leaves_on_threads(at, dims, coords) } else { None };
        let (state, todo, values) = self.with_view(at, |v| {
            let state = (model_generation, at.unwrap_or_else(|| self.data_version()));
            let mut todo = Vec::new();
            {
                // (Every stripe read once for the grid, shared with other
                // readers: the cache was one mutex, held by one grid at a
                // time for its whole loop.)
                let cache = self.cache.reader();
                // Leaves are looked for near the one before (a grid asks
                // for its cells in an order close to the store's: a search
                // from the start for each was most of a sparse grid's read).
                let mut near = crate::store::ReadCursor::default();
                for (i, c) in coords.iter().enumerate() {
                    out[i] = match Self::classify(dims, c) {
                        CellKind::Numeric => CellValue::Number(match &grid {
                            Some(g) => g[i],
                            None => v.get_number_near(&mut near, c),
                        }),
                        CellKind::String => CellValue::String(v.get_text(c).to_string()),
                        CellKind::ConsolidatedNumeric => match cache.get(c, |m| m.get(state, c)) {
                            Some(x) => CellValue::Number(x),
                            None => {
                                todo.push(i);
                                continue;
                            }
                        },
                    };
                }
            }
            if todo.len() == 1 {
                // On its own below (kept to be brought up to date).
                return (state, todo, Ok(Vec::new()));
            }
            if !todo.is_empty() && v.numeric_len() >= DETACH_CELLS {
                // Computed below without the cells' lock.
                return (state, todo, Err(v.detach()));
            }
            let targets: Vec<&[ElementId]> = todo.iter().map(|&i| coords[i]).collect();
            let values = self.slice_values(v, dims, &targets, state);
            (state, todo, Ok(values))
        });
        if let [i] = todo[..] {
            out[i] = CellValue::Number(self.read_consolidated(dims, coords[i], model_generation, at));
            return out;
        }
        let values = match values {
            Ok(v) => v,
            Err(detached) => {
                let targets: Vec<&[ElementId]> = todo.iter().map(|&i| coords[i]).collect();
                self.slice_values(&detached.view(), dims, &targets, state)
            }
        };
        let limit = crate::striped::share(self.cache_limit);
        for (&i, &value) in todo.iter().zip(&values) {
            out[i] = CellValue::Number(value);
        }
        self.cache.write_many(todo.iter().map(|&i| coords[i]).zip(values), |c, k, v| c.put(state, k, v, limit));
        out
    }

    /// Consolidations of many cells at version `state.1`: from a cached
    /// slice of the same cells, brought up to date with the cells changed
    /// since, or computed (and cached).
    pub(super) fn slice_values(
        &self,
        v: &StoreView<'_>,
        dims: &[Arc<Dimension>],
        targets: &[&[ElementId]],
        state: (u64, u64),
    ) -> Vec<f64> {
        let values = |sums: &[Sum]| -> Vec<f64> { sums.iter().map(|s| s.value()).collect() };
        if targets.len() < 2 || self.base.is_some() {
            return values(&consolidate_many(v, dims, targets));
        }
        let (structure, version) = state;
        let slot = self.slices.lock().slot(targets, structure);
        self.used();
        {
            // Reused or brought up to date under the slot's lock (cheap).
            let mut guard = slot.lock();
            if let Some(e) = guard.as_mut() {
                if e.version == version {
                    crate::rules::stats::bump(|s| s.slices_reused += 1);
                    return e.values();
                }
                let budget = crate::slice::update_budget(v.numeric_len());
                if e.version < version {
                    if let Some(changed) = self.changes.lock().changed(e.version, version, budget) {
                        // (Each changed cell's term as it is now is added
                        // and its term as it was taken away, as wholes: see
                        // `Sums::change`.)
                        let moved = if changed.len().saturating_mul(targets.len()) <= DIRECT_UPDATE_WORK {
                            // Few changes: each changed leaf's weight in the
                            // targets' elements (worked out once per
                            // element), without mapping every leaf of the
                            // slice.
                            let mut sums = e.sums.clone();
                            let mut moved = vec![0.0; targets.len()];
                            let mut memo: Vec<Vec<(u32, f64)>> =
                                dims.iter().map(|d| vec![(0, 0.0); d.id_capacity()]).collect();
                            let mut stamp = 0u32;
                            for (k, old) in &changed {
                                let new = v.get_number(k);
                                if new == *old {
                                    continue;
                                }
                                stamp += 1;
                                for (t, target) in targets.iter().enumerate() {
                                    let (mut is, mut was) = (new, *old);
                                    for p in 0..dims.len() {
                                        let el = target[p];
                                        let Some(slot) = memo[p].get_mut(el as usize) else {
                                            (is, was) = (0.0, 0.0);
                                            break;
                                        };
                                        if slot.0 != stamp {
                                            let weight = if el == k[p] {
                                                1.0
                                            } else {
                                                let lw = dims[p].leaf_weights(el);
                                                lw.weight_of(k[p]).unwrap_or(0.0)
                                            };
                                            *slot = (stamp, weight);
                                        }
                                        is *= slot.1;
                                        was *= slot.1;
                                        if slot.1 == 0.0 {
                                            break;
                                        }
                                    }
                                    if is != 0.0 {
                                        sums[t].add(is);
                                    }
                                    if was != 0.0 {
                                        sums[t].add(-was);
                                    }
                                    moved[t] += is.abs() + was.abs();
                                }
                            }
                            sums.iter()
                                .zip(&moved)
                                .all(|(s, m)| s.settled(*m).is_some())
                                .then(|| sums.iter().map(|s| s.normalized()).collect::<Vec<Sum>>())
                        } else {
                            let slice = crate::slice::Slice::new(dims, targets);
                            let mut sums = slice.moving(&e.sums);
                            for (k, old) in &changed {
                                let new = v.get_number(k);
                                if new != *old {
                                    sums.change(k, new, *old);
                                }
                            }
                            sums.finish_moved()
                        };
                        // (A cell left too small to be told from rounding:
                        // the slice is summed again below.)
                        if let Some(sums) = moved {
                            e.sums = sums;
                            e.version = version;
                            crate::rules::stats::bump(|s| s.slices_updated += 1);
                            return e.values();
                        }
                    }
                }
            }
        }
        // Computed without the slot's lock (others are not held up), then
        // kept unless a newer version got there first.
        crate::rules::stats::bump(|s| s.slices_computed += 1);
        let sums = consolidate_many(v, dims, targets);
        let values = values(&sums);
        let mut guard = slot.lock();
        if guard.as_ref().is_none_or(|e| e.version < version) {
            *guard = Some(crate::slice::SliceEntry {
                deps: Vec::new(),
                version,
                sums: sums.iter().map(|s| s.normalized()).collect(),
                leaves: None,
                updates: 0,
                slice: None,
            });
        }
        values
    }

    /// Cached slices (rules keep theirs here too).
    pub(crate) fn slice_cache(&self) -> &Mutex<crate::slice::SliceCache> {
        &self.slices
    }

    /// Cells changed between two versions, with their values at `from`,
    /// for what rules make of them: `None` also when a string cell was
    /// written since `from` (a rule may read it, and what it held is not
    /// kept; a total of a rule that tests a remark stayed as it was after
    /// the remark was written).
    pub(crate) fn changed_cells(&self, from: u64, to: u64, limit: usize) -> Option<FxHashMap<Box<[ElementId]>, f64>> {
        // (A transaction's copy lists its writes for its plain totals only:
        // what rules make of them is worked out whole there.)
        if self.base.is_some() {
            return None;
        }
        let mut changes = self.changes.lock();
        if changes.text_changed_since(from) {
            return None;
        }
        changes.changed(from, to, limit)
    }

    /// The numeric cells changed after version `from` up to `to`, with
    /// their values at `to` (where [`Self::changed_cells`] gives them at
    /// `from`): for a reader of an earlier version than something kept is
    /// of. A query that began before a write found the totals others had
    /// brought up to date since kept for a later version than its own,
    /// and summed each from its leaves, 15 ms for a total of 23,000 where
    /// working back from the one kept takes a fraction of one (stress
    /// finding C2). `None` as there.
    pub(crate) fn changed_cells_ahead(
        &self,
        from: u64,
        to: u64,
        limit: usize,
    ) -> Option<FxHashMap<Box<[ElementId]>, f64>> {
        if self.base.is_some() {
            return None;
        }
        // The cells, then the changes, as a write takes them: none lands
        // between what the changes list and what the cells hold.
        let cells = self.store.read();
        let mut changes = self.changes.lock();
        if changes.text_changed_since(from) {
            return None;
        }
        let mut changed = changes.changed(from, to, limit)?;
        let later = changes.replaced_after(to, &changed);
        for (k, v) in changed.iter_mut() {
            *v = later.get(k).copied().unwrap_or_else(|| cells.store.get_number(k));
        }
        Some(changed)
    }
}
