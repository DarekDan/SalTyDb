//! Slices: many consolidated cells of one cube computed together.
//!
//! A query asks for a grid of cells (its axes crossed in its context). Each
//! consolidated cell of the grid is a weighted sum of leaves; computed one by
//! one, every cell probes or scans the store again. A slice maps, per
//! dimension, every leaf to the requested elements it rolls up to, then
//! visits each contributing leaf once and adds it into every requested cell
//! it belongs to.

use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::dimension::{Dimension, ElementId};

/// Requested cells (each a consolidated address) and, per dimension, which
/// requested elements each leaf rolls up to. Lookups are by element id into
/// dense tables: a scan adds every cell it visits through them.
pub(crate) struct Slice {
    /// Per position, by leaf id: where the leaf's entries start in
    /// `entries` and how many there are (none: not a leaf of the slice).
    index: Vec<Vec<(u32, u32)>>,
    /// Per position: (index of a requested element, weight), grouped by leaf.
    entries: Vec<Vec<(u32, f64)>>,
    /// Whether every weight is 1 (every requested element counts each of
    /// its leaves once, as nearly always): a leaf's value is then added as
    /// it is, with no multiplying position by position.
    unit: bool,
    /// Per position, the leaf ids, sorted.
    ids: Vec<Vec<ElementId>>,
    /// Requested cells by their per-position element indexes, as a dense
    /// grid in mixed radix (`NONE`: no such cell) when it is small enough.
    grid: Option<Vec<u32>>,
    strides: Vec<usize>,
    /// Requested cells by their per-position element indexes.
    targets: FxHashMap<Box<[u32]>, usize>,
    /// Targets that repeat an earlier one: (target, the earlier target).
    repeats: Vec<(usize, usize)>,
    count: usize,
    /// Leaf combinations the targets cover, summed over targets (the cost of
    /// computing them one by one by enumeration).
    pub combinations: u128,
}

const NONE: u32 = u32::MAX;
/// The largest grid of requested element combinations kept as a table.
const GRID_LIMIT: usize = 1 << 22;

impl Slice {
    pub(crate) fn new(dims: &[Arc<Dimension>], targets: &[&[ElementId]]) -> Slice {
        let n = dims.len();
        let mut elements: Vec<FxHashMap<ElementId, u32>> = vec![FxHashMap::default(); n];
        let mut by_key: FxHashMap<Box<[u32]>, usize> = FxHashMap::default();
        let mut repeats = Vec::new();
        let mut combinations: u128 = 0;
        for (t, coords) in targets.iter().enumerate() {
            let key: Box<[u32]> = coords
                .iter()
                .enumerate()
                .map(|(p, &e)| {
                    let next = elements[p].len() as u32;
                    *elements[p].entry(e).or_insert(next)
                })
                .collect();
            match by_key.get(&key) {
                Some(&first) => repeats.push((t, first)),
                None => {
                    by_key.insert(key, t);
                }
            }
            let c =
                coords.iter().zip(dims).fold(1u128, |acc, (&e, d)| acc.saturating_mul(d.leaf_weights(e).len() as u128));
            combinations = combinations.saturating_add(c);
        }
        let counts: Vec<u32> = elements.iter().map(|m| m.len() as u32).collect();
        let mut index = Vec::with_capacity(n);
        let mut entries = Vec::with_capacity(n);
        let mut ids = Vec::with_capacity(n);
        let mut unit = true;
        for p in 0..n {
            let mut by_leaf: FxHashMap<ElementId, Vec<(u32, f64)>> = FxHashMap::default();
            for (&e, &i) in &elements[p] {
                // (Listed once: the mark comes with the leaves.)
                let leaves = dims[p].leaf_weights(e);
                unit &= leaves.unit();
                for (leaf, w) in leaves.iter() {
                    by_leaf.entry(leaf).or_default().push((i, w));
                }
            }
            let mut sorted: Vec<ElementId> = by_leaf.keys().copied().collect();
            sorted.sort_unstable();
            let mut table = vec![(0u32, 0u32); sorted.last().map_or(0, |&m| m as usize + 1)];
            let mut flat: Vec<(u32, f64)> = Vec::new();
            for &leaf in &sorted {
                let l = &by_leaf[&leaf];
                table[leaf as usize] = (flat.len() as u32, l.len() as u32);
                flat.extend_from_slice(l);
            }
            index.push(table);
            entries.push(flat);
            ids.push(sorted);
        }
        let mut strides = vec![1usize; n];
        for p in (0..n.saturating_sub(1)).rev() {
            strides[p] = strides[p + 1].saturating_mul(counts[p + 1] as usize);
        }
        let cells = counts.first().map_or(1, |&c| strides[0].saturating_mul(c as usize));
        let grid = (cells <= GRID_LIMIT).then(|| {
            let mut g = vec![NONE; cells];
            for (key, &t) in &by_key {
                g[key.iter().zip(&strides).map(|(&i, &s)| i as usize * s).sum::<usize>()] = t as u32;
            }
            g
        });
        Slice { index, entries, unit, ids, grid, strides, targets: by_key, repeats, count: targets.len(), combinations }
    }

    /// Per position, the leaves under any requested element (the region a
    /// slice reads).
    pub(crate) fn region(&self) -> Vec<rustc_hash::FxHashSet<ElementId>> {
        self.ids.iter().map(|v| v.iter().copied().collect()).collect()
    }

    /// The leaf combinations of the region (every position's leaves
    /// crossed).
    pub(crate) fn region_cells(&self) -> u128 {
        self.ids.iter().fold(1u128, |acc, v| acc.saturating_mul(v.len() as u128))
    }

    /// The region as sorted ids per position (for region scans).
    pub(crate) fn region_sorted(&self) -> Vec<Option<Vec<ElementId>>> {
        self.ids.iter().map(|v| Some(v.clone())).collect()
    }

    /// The entries of a leaf at a position (empty: not a leaf of the slice).
    #[inline]
    fn entries_of(&self, p: usize, leaf: ElementId) -> &[(u32, f64)] {
        match self.index[p].get(leaf as usize) {
            Some(&(start, len)) => &self.entries[p][start as usize..start as usize + len as usize],
            None => &[],
        }
    }

    /// An accumulator for the slice's cells.
    pub(crate) fn sums(&self) -> Sums<'_> {
        let n = self.ids.len();
        Sums {
            slice: self,
            values: vec![crate::value::Sum::default(); self.count],
            moved: Vec::new(),
            key: vec![0; n],
            lists: Vec::with_capacity(n),
            idx: vec![0; n],
        }
    }

    /// One accumulator for the slice's cells that the threads of a scan add
    /// to together (see [`SharedSums`]).
    pub(crate) fn shared_sums(&self) -> SharedSums<'_> {
        let stripe = self.count.div_ceil(SHARED_STRIPES).max(1);
        let parts = (0..self.count.div_ceil(stripe))
            .map(|s| {
                let len = stripe.min(self.count - s * stripe);
                parking_lot::Mutex::new(vec![crate::value::Sum::default(); len])
            })
            .collect();
        SharedSums { slice: self, stripe, parts }
    }

    /// An accumulator that moves the cells' kept sums forward (see
    /// [`Sums::change`]).
    pub(crate) fn moving(&self, kept: &[crate::value::Sum]) -> Sums<'_> {
        debug_assert_eq!(kept.len(), self.count);
        Sums { values: kept.to_vec(), moved: vec![0.0; self.count], ..self.sums() }
    }
}

pub(crate) struct Sums<'a> {
    slice: &'a Slice,
    /// Compensated (see `value::Sum`).
    values: Vec<crate::value::Sum>,
    /// Per cell, how much was added and taken away in all (only where kept
    /// sums are moved forward).
    moved: Vec<f64>,
    key: Vec<u32>,
    lists: Vec<&'a [(u32, f64)]>,
    idx: Vec<usize>,
}

/// Calls `f` with every requested cell a leaf rolls up to and the leaf's
/// value times its weights there (multiplied in turn, position by position:
/// a term taken away later is the term that was added).
#[inline(always)]
fn each_target<'a>(
    slice: &'a Slice,
    key: &mut [u32],
    lists: &mut Vec<&'a [(u32, f64)]>,
    idx: &mut [usize],
    leaf: &[ElementId],
    value: f64,
    mut f: impl FnMut(usize, f64),
) {
    let n = slice.ids.len();
    // (A value times 1 is the value: left out, the term is the same.)
    let unit = slice.unit;
    lists.clear();
    let mut single = true;
    for (p, &e) in leaf.iter().enumerate() {
        let l = slice.entries_of(p, e);
        if l.is_empty() {
            return;
        }
        single &= l.len() == 1;
        lists.push(l);
    }
    if single {
        // One requested element per position: one cell, if requested.
        let mut w = value;
        let mut code = 0usize;
        for p in 0..n {
            let (i, wt) = lists[p][0];
            if !unit {
                w *= wt;
            }
            code += i as usize * slice.strides[p];
            key[p] = i;
        }
        let t = match &slice.grid {
            Some(g) => g[code],
            None => slice.targets.get(&key[..]).map_or(NONE, |&t| t as u32),
        };
        if t != NONE {
            f(t as usize, w);
        }
        return;
    }
    // Every combination of the requested elements the leaf rolls up to.
    idx.iter_mut().for_each(|i| *i = 0);
    loop {
        let mut w = value;
        let mut code = 0usize;
        for p in 0..n {
            let (i, wt) = lists[p][idx[p]];
            key[p] = i;
            if !unit {
                w *= wt;
            }
            code += i as usize * slice.strides[p];
        }
        let t = match &slice.grid {
            Some(g) => g[code],
            None => slice.targets.get(&key[..]).map_or(NONE, |&t| t as u32),
        };
        if t != NONE {
            f(t as usize, w);
        }
        let mut p = n;
        loop {
            if p == 0 {
                return;
            }
            p -= 1;
            idx[p] += 1;
            if idx[p] < lists[p].len() {
                break;
            }
            idx[p] = 0;
        }
    }
}

impl<'a> Sums<'a> {
    /// Whether a leaf lies in the slice's region.
    #[inline]
    pub(crate) fn covers(&self, leaf: &[ElementId]) -> bool {
        leaf.iter().enumerate().all(|(p, &e)| !self.slice.entries_of(p, e).is_empty())
    }

    /// Adds a leaf's value into every requested cell it rolls up to.
    #[inline]
    pub(crate) fn add(&mut self, leaf: &[ElementId], value: f64) {
        let Sums { slice, values, key, lists, idx, .. } = self;
        each_target(slice, key, lists, idx, leaf, value, |t, w| values[t].add(w));
    }

    /// A leaf whose value changed, in sums made by [`Slice::moving`]: its
    /// term as it is now is added and its term as it was is taken away,
    /// each as a whole. (Their difference added instead rounds once more,
    /// and what a large amount leaves behind when it goes is then not the
    /// sum of the cells that stayed.)
    pub(crate) fn change(&mut self, leaf: &[ElementId], new: f64, old: f64) {
        let Sums { slice, values, moved, key, lists, idx } = self;
        for term in [new, -old] {
            if term != 0.0 {
                each_target(slice, key, lists, idx, leaf, term, |t, w| {
                    values[t].add(w);
                    moved[t] += w.abs();
                });
            }
        }
    }

    /// The cells' sums with the digits they kept (to be added to others'
    /// or to be moved forward later).
    pub(crate) fn finish_sums(mut self) -> Vec<crate::value::Sum> {
        for &(t, first) in &self.slice.repeats {
            self.values[t] = self.values[first];
        }
        self.values
    }

    /// The sums moved forward (see [`Slice::moving`]); `None` when one of
    /// them is left too small next to what moved to be told from rounding
    /// (see `Sum::settled`): the cells are then to be summed again.
    pub(crate) fn finish_moved(self) -> Option<Vec<crate::value::Sum>> {
        if self.values.iter().zip(&self.moved).any(|(v, m)| v.settled(*m).is_none()) {
            return None;
        }
        Some(self.finish_sums().into_iter().map(crate::value::Sum::normalized).collect())
    }
}

/// Parts the cells of [`SharedSums`] are split into, each behind a lock of
/// its own.
const SHARED_STRIPES: usize = 256;
/// Terms a thread holds for one part before adding them there together.
const SHARED_BATCH: usize = 1024;

/// The sums of a slice's cells as one table the threads of a scan add to,
/// in parts behind locks of their own, each thread handing over its terms
/// a part at a time ([`LocalSums`]). In place of a table of every cell for
/// each thread: 8.2 million band totals a fetch of a year of balances asked
/// for were 131 MB a thread, 1.6 GB on twelve. (A compensated sum adds
/// another's terms as exactly in any order: the totals are those of one
/// pass.)
pub(crate) struct SharedSums<'a> {
    slice: &'a Slice,
    /// Cells a part holds (the last one fewer).
    stripe: usize,
    parts: Vec<parking_lot::Mutex<Vec<crate::value::Sum>>>,
}

impl<'a> SharedSums<'a> {
    /// A thread's way into the sums.
    pub(crate) fn local(&'a self) -> LocalSums<'a> {
        let n = self.slice.ids.len();
        LocalSums {
            shared: self,
            held: vec![Vec::new(); self.parts.len()],
            key: vec![0; n],
            lists: Vec::with_capacity(n),
            idx: vec![0; n],
        }
    }

    /// The cells' sums with the digits they kept, once every thread's
    /// [`LocalSums::finish`] is done.
    pub(crate) fn finish_sums(self) -> Vec<crate::value::Sum> {
        let mut values = Vec::with_capacity(self.slice.count);
        // (A part let go as soon as it is copied: the table is not held
        // twice over.)
        for p in self.parts {
            values.extend(p.into_inner());
        }
        for &(t, first) in &self.slice.repeats {
            values[t] = values[first];
        }
        values
    }
}

/// One thread's terms for [`SharedSums`], held by part until a batch is
/// full.
pub(crate) struct LocalSums<'a> {
    shared: &'a SharedSums<'a>,
    /// Per part: (cell, term).
    held: Vec<Vec<(u32, f64)>>,
    key: Vec<u32>,
    lists: Vec<&'a [(u32, f64)]>,
    idx: Vec<usize>,
}

impl LocalSums<'_> {
    /// Adds a leaf's value into every requested cell it rolls up to.
    #[inline]
    pub(crate) fn add(&mut self, leaf: &[ElementId], value: f64) {
        let LocalSums { shared, held, key, lists, idx } = self;
        let stripe = shared.stripe;
        each_target(shared.slice, key, lists, idx, leaf, value, |t, w| {
            let s = t / stripe;
            let h = &mut held[s];
            if h.capacity() == 0 {
                h.reserve_exact(SHARED_BATCH);
            }
            h.push(((t - s * stripe) as u32, w));
            if h.len() == SHARED_BATCH {
                hand_over(&shared.parts[s], h);
            }
        });
    }

    /// Hands over the terms still held.
    pub(crate) fn finish(mut self) {
        for (s, h) in self.held.iter_mut().enumerate() {
            if !h.is_empty() {
                hand_over(&self.shared.parts[s], h);
            }
        }
    }
}

fn hand_over(part: &parking_lot::Mutex<Vec<crate::value::Sum>>, held: &mut Vec<(u32, f64)>) {
    let mut part = part.lock();
    for &(i, w) in held.iter() {
        part[i as usize].add(w);
    }
    held.clear();
}

/// Recent numeric cell changes of a cube: by cell, its writes (version of
/// the write, value before it), oldest first, and the cells in the order
/// they were last written. A cached slice is brought to a newer version
/// with the changes in between, while the log still covers them.
///
/// (They were one list of every write, cell and all: a cell written over
/// and over took 70 bytes each time, 131,072 writes were all the list held,
/// and the cells changed since a version were found by going through every
/// write since. Beside writers of thousands of cells a second the list
/// covered a sixth of a second, a total read less often than that was
/// summed from its leaves again, and every reader went through the
/// writes of the last moments under the lock the writers list them under:
/// stress finding C2.)
pub(crate) struct RecentChanges {
    /// The cells' places in `cells`, by their packed keys where they fit
    /// (they were a shared boxed key each, held in the index and in the
    /// cell: memory audit 20).
    index: crate::keymap::KeyMap<u32>,
    cells: Vec<Written>,
    /// Places in `cells` free to use again.
    free: Vec<u32>,
    /// The cells in the order last written: the one longest ago, the latest.
    first: u32,
    last: u32,
    /// Writes listed, of all the cells.
    writes: usize,
    /// Changes after this version are all present.
    covered_from: u64,
    /// The version of the last write that changed a string cell (they are
    /// not listed: a sum of numbers does not depend on them, but a rule
    /// may read one).
    text_at: u64,
    /// When the changes since a version were last asked for. A cube no
    /// kept total or slice has asked about for `UNASKED` keeps none (one
    /// written cell by cell and never read so kept 131,072 of them, some
    /// 10 MB, for good: memory audit 20); the next asker finds its version
    /// not covered and works its value out whole, as after a gap.
    asked: std::time::Instant,
    /// Nothing has asked for `UNASKED` (looked at once a write, by its
    /// version): changes are not kept.
    idle: bool,
    /// The write `idle` was last worked out for.
    looked_at: u64,
    /// Writes listed for a transaction's copy since anything asked.
    unasked: usize,
}

/// A cell written, in `RecentChanges`.
struct Written {
    /// `None`: the place is free.
    key: Option<crate::keymap::MapKey>,
    writes: Vec<(u64, f64)>,
    /// The cells last written before and after it.
    before: u32,
    after: u32,
}

const NO_CELL: u32 = u32::MAX;

/// How long a cube's changes are kept with nothing asking for them.
const UNASKED: std::time::Duration = std::time::Duration::from_secs(600);

impl Default for RecentChanges {
    fn default() -> Self {
        RecentChanges {
            index: Default::default(),
            cells: Vec::new(),
            free: Vec::new(),
            first: NO_CELL,
            last: NO_CELL,
            writes: 0,
            covered_from: 0,
            text_at: 0,
            asked: std::time::Instant::now(),
            idle: false,
            looked_at: 0,
            unasked: 0,
        }
    }
}

/// About the bytes the changes kept per cube take at most (what the list
/// of 131,072 writes took): a write 16, a cell written its key and its
/// places in the index and the order.
pub(crate) const CHANGE_LOG_BYTES: usize = 10 << 20;
const WRITE_BYTES: usize = 16;
const CELL_BYTES: usize = 128;
/// Cells written once each that the changes of a cube hold at most.
pub(crate) const CHANGE_LOG_CELLS: usize = CHANGE_LOG_BYTES / (CELL_BYTES + WRITE_BYTES);

impl RecentChanges {
    fn bytes(&self) -> usize {
        self.writes * WRITE_BYTES + self.index.len() * CELL_BYTES
    }

    fn clear(&mut self) {
        *self = RecentChanges {
            covered_from: self.covered_from,
            text_at: self.text_at,
            asked: self.asked,
            idle: self.idle,
            looked_at: self.looked_at,
            unasked: self.unasked,
            ..RecentChanges::default()
        };
    }

    fn unlink(&mut self, i: u32) {
        let (before, after) = (self.cells[i as usize].before, self.cells[i as usize].after);
        match before {
            NO_CELL => self.first = after,
            b => self.cells[b as usize].after = after,
        }
        match after {
            NO_CELL => self.last = before,
            a => self.cells[a as usize].before = before,
        }
    }

    fn link_last(&mut self, i: u32) {
        self.cells[i as usize].before = self.last;
        self.cells[i as usize].after = NO_CELL;
        match self.last {
            NO_CELL => self.first = i,
            l => self.cells[l as usize].after = i,
        }
        self.last = i;
    }

    fn list(&mut self, version: u64, coords: &[ElementId], old: f64) {
        let i = match self.index.get(coords) {
            Some(&i) => {
                if self.last != i {
                    self.unlink(i);
                    self.link_last(i);
                }
                i
            }
            None => {
                let key = self.index.key_of(coords);
                let i = self.free.pop().unwrap_or(self.cells.len() as u32);
                self.index.insert_key(&key, i);
                let cell = Written { key: Some(key), writes: Vec::new(), before: NO_CELL, after: NO_CELL };
                let i = match (i as usize) < self.cells.len() {
                    true => {
                        self.cells[i as usize] = cell;
                        i
                    }
                    false => {
                        self.cells.push(cell);
                        i
                    }
                };
                self.link_last(i);
                i
            }
        };
        self.cells[i as usize].writes.push((version, old));
        self.writes += 1;
    }

    /// Lets the oldest writes go, down to about `keep` of them: every
    /// write up to a version, which nothing before is covered from then.
    fn let_go(&mut self, keep: usize) {
        if self.writes <= keep {
            return;
        }
        let mut versions: Vec<u64> = self.cells.iter().flat_map(|c| c.writes.iter().map(|w| w.0)).collect();
        let gone = self.writes - keep;
        let cut = *versions.select_nth_unstable(gone - 1).1;
        self.covered_from = self.covered_from.max(cut);
        for i in 0..self.cells.len() {
            let cell = &mut self.cells[i];
            let n = cell.writes.partition_point(|w| w.0 <= cut);
            self.writes -= n;
            if n < cell.writes.len() {
                cell.writes.drain(..n);
            } else if let Some(key) = cell.key.take() {
                cell.writes = Vec::new();
                self.index.remove_key(&key);
                self.unlink(i as u32);
                self.free.push(i as u32);
            }
        }
    }

    pub(crate) fn record(&mut self, version: u64, coords: &[ElementId], old: f64) {
        if version != self.looked_at {
            self.looked_at = version;
            if !self.idle && self.asked.elapsed() > UNASKED {
                self.idle = true;
                self.clear();
            }
        }
        if self.idle {
            self.covered_from = self.covered_from.max(version);
            return;
        }
        if self.bytes() >= CHANGE_LOG_BYTES {
            self.let_go(self.writes / 4 * 3);
        }
        self.list(version, coords, old);
    }

    /// One number written to a transaction's copy at a version of its own,
    /// listed while totals are read between the writes (a process that
    /// writes a cell and reads a total, over and over, had the total summed
    /// from its leaves every time: 80 µs each over 130,000 leaves). No more
    /// are kept than one total takes, and none once nothing asks: a load
    /// that read a total once does not go on listing its cells (`false`:
    /// this one was not listed, and the next ones need not be).
    pub(crate) fn record_private(&mut self, version: u64, coords: &[ElementId], old: f64) -> bool {
        self.unasked += 1;
        if self.unasked > crate::cube::LATEST_CHANGES {
            self.unasked = 0;
            self.clear();
            self.covered_from = version;
            return false;
        }
        if self.writes >= crate::cube::LATEST_CHANGES {
            self.let_go(crate::cube::LATEST_CHANGES / 4 * 3);
        }
        self.list(version, coords, old);
        true
    }

    /// A string cell was written at `version`.
    pub(crate) fn text_changed(&mut self, version: u64) {
        self.text_at = version;
    }

    /// Whether a string cell was written after version `from`.
    pub(crate) fn text_changed_since(&self, from: u64) -> bool {
        self.text_at > from
    }

    /// Nothing before `version` can be reconstructed (cells replaced
    /// wholesale).
    pub(crate) fn reset(&mut self, version: u64) {
        self.clear();
        self.covered_from = version;
    }

    /// The cells changed after version `from` up to `to`, with their values
    /// at `from`; `None` when the log no longer covers them or there are
    /// more than `limit`.
    pub(crate) fn changed(&mut self, from: u64, to: u64, limit: usize) -> Option<FxHashMap<Box<[ElementId]>, f64>> {
        self.asked = std::time::Instant::now();
        self.idle = false;
        self.unasked = 0;
        if from < self.covered_from {
            return None;
        }
        // From the cell last written back to the first one not written
        // since: each cell's first write after `from` holds what it was.
        let mut out: FxHashMap<Box<[ElementId]>, f64> = FxHashMap::default();
        let mut i = self.last;
        while i != NO_CELL {
            let cell = &self.cells[i as usize];
            if cell.writes.last().is_none_or(|w| w.0 <= from) {
                break;
            }
            let (version, old) = cell.writes[cell.writes.partition_point(|w| w.0 <= from)];
            if version <= to {
                if out.len() >= limit {
                    return None;
                }
                if let Some(key) = &cell.key {
                    out.insert(self.index.coords(key), old);
                }
            }
            i = cell.before;
        }
        Some(out)
    }

    /// What each of `cells` held at version `at`, for those written after
    /// it: what the first write after it replaced. (The others hold it
    /// still.)
    pub(crate) fn replaced_after(
        &self,
        at: u64,
        cells: &FxHashMap<Box<[ElementId]>, f64>,
    ) -> FxHashMap<Box<[ElementId]>, f64> {
        let mut out: FxHashMap<Box<[ElementId]>, f64> = FxHashMap::default();
        for k in cells.keys() {
            let Some(&i) = self.index.get(&**k) else { continue };
            let writes = &self.cells[i as usize].writes;
            if let Some(&(_, old)) = writes.get(writes.partition_point(|w| w.0 <= at)) {
                out.insert(k.clone(), old);
            }
        }
        out
    }
}

/// A computed slice: its cells' values at one version of the cube (and of
/// the cubes its rules read), and for rules the non-zero leaf values.
pub(crate) struct SliceEntry {
    pub deps: Vec<u64>,
    pub version: u64,
    /// The cells' sums, with the digits they keep beyond their values:
    /// brought up to date, they stay the sums of the cells that are there.
    pub sums: Vec<crate::value::Sum>,
    pub leaves: Option<SliceLeaves>,
    /// Times brought up to date by differences since computed in full.
    pub updates: u32,
    /// The cells' tables (rule slices: the entry is brought up to date
    /// through them, and making them for 40,000 cells takes 7 ms).
    pub slice: Option<Arc<Slice>>,
}

impl SliceEntry {
    /// The cells' values.
    pub(crate) fn values(&self) -> Vec<f64> {
        self.sums.iter().map(|s| s.value()).collect()
    }
}

/// The non-zero leaf values of a rule slice, by the leaf's coordinates
/// packed into one number where the slice's region allows it. (They were a
/// boxed key each: an allocation per leaf and about 70 bytes of it, for up
/// to a million leaves a slice and eight slices a cube.)
pub(crate) struct SliceLeaves {
    packing: Option<crate::rules::Packing>,
    packed: FxHashMap<u128, f64>,
    /// Leaves that do not fit the packing (none, for leaves of the region
    /// the packing was made for), and every leaf when there is none.
    boxed: FxHashMap<Box<[ElementId]>, f64>,
}

impl SliceLeaves {
    /// For about `leaves` leaves of a region whose largest element id per
    /// position is `top`.
    pub(crate) fn new(top: &[ElementId], leaves: usize) -> SliceLeaves {
        let packing = crate::rules::Packing::fitting(top);
        let (mut packed, mut boxed) = (FxHashMap::default(), FxHashMap::default());
        match packing {
            Some(_) => packed.reserve(leaves),
            None => boxed.reserve(leaves),
        }
        SliceLeaves { packing, packed, boxed }
    }

    #[inline]
    fn packed_key(&self, leaf: &[ElementId]) -> Option<u128> {
        match self.packing.as_ref()?.pack(leaf) {
            (k, false) => Some(k),
            _ => None,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.packed.len() + self.boxed.len()
    }

    /// Bytes held, for leaves of `arity` elements.
    pub(crate) fn bytes(&self, arity: usize) -> usize {
        crate::heap::map(&self.packed)
            + crate::heap::map(&self.boxed)
            + crate::heap::boxed::<ElementId>(self.boxed.len(), arity)
    }

    /// The leaf's value (0 for one not held).
    #[inline]
    pub(crate) fn get(&self, leaf: &[ElementId]) -> f64 {
        match self.packed_key(leaf) {
            Some(k) => self.packed.get(&k),
            None => self.boxed.get(leaf),
        }
        .copied()
        .unwrap_or(0.0)
    }

    /// Gives the leaf a value (0: it is held no more).
    #[inline]
    pub(crate) fn set(&mut self, leaf: &[ElementId], value: f64) {
        match (self.packed_key(leaf), value == 0.0) {
            (Some(k), false) => {
                self.packed.insert(k, value);
            }
            (Some(k), true) => {
                self.packed.remove(&k);
            }
            (None, false) => {
                self.boxed.insert(leaf.into(), value);
            }
            (None, true) => {
                self.boxed.remove(leaf);
            }
        }
    }
}

/// Updating a slice re-reads at most about as many cells as it holds
/// (beyond that, recomputing it is cheaper: measured under load, a full
/// computation costs well over one read per cell).
pub(crate) fn update_budget(slice_cells: usize) -> usize {
    slice_cells.max(1024)
}

/// Slices kept per cube at most. (They were eight: with more users than
/// that reading totals of their own regions, a write left most of them
/// with no slice to bring up to date, and each read summed its leaves
/// again, 50 ms and more where bringing it up to date takes well under
/// one: stress finding C2.)
const SLICES: usize = 128;
/// Cells and leaf values the kept slices of a cube hold together at most
/// (what eight slices of the most leaves a slice keeps held): beyond it
/// the slices longest unused are let go.
const SLICE_VALUES: usize = if cfg!(test) { 1 << 12 } else { 8 * SLICE_LEAVES };

/// The budget of every cube's caches together, in bytes (`Server.CacheMemoryMb`;
/// 0: none set): a slice that alone would take more than an eighth of it
/// is worked out and not kept (memory audit 1: kept, it pushed every other
/// cache of its cube out at the next check of the budget, and itself
/// after, to be worked out again at its next asking).
static CACHE_BUDGET: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Sets the budget of every cube's caches together (see `CACHE_BUDGET`).
pub fn set_cache_budget(bytes: usize) {
    CACHE_BUDGET.store(bytes, std::sync::atomic::Ordering::Relaxed);
}

/// About the bytes a kept slice of `cells` cells of `arity` elements
/// holds at least: its cells, their sums, and its tables.
fn slice_bytes(cells: usize, arity: usize) -> usize {
    cells.saturating_mul(arity * std::mem::size_of::<ElementId>() + 16 + 48)
}
/// Rule slices with more non-zero leaves than this keep no leaf values
/// (they are recomputed instead of updated).
pub(crate) const SLICE_LEAVES: usize = 1 << 20;

thread_local! {
    /// While set, slices of new cells are worked out and not kept (see
    /// [`keeping_none`]).
    static KEEP_NONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with the slices it works out for new cells kept by nothing,
/// and no grids of them noted as read from the cube's own sums (kept ones
/// are still used): for reads whose values are kept by whoever
/// asks, as the totals the kernels of a rule fetch together. (Kept, each
/// group of a year of balances' band totals, 8.3 million cells, held its
/// cells, tables and sums, 0.7 GB, while the next was worked out, and the
/// last one after the query.)
pub(crate) fn keeping_none<R>(f: impl FnOnce() -> R) -> R {
    let before = KEEP_NONE.with(|k| k.replace(true));
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            KEEP_NONE.with(|k| k.set(self.0));
        }
    }
    let _restore = Restore(before);
    f()
}

/// One cached slice, locked while it is computed or brought up to date (so
/// concurrent queries of the same cells wait for one computation instead of
/// repeating it).
pub(crate) type Slot = std::sync::Arc<parking_lot::Mutex<Option<SliceEntry>>>;

/// A kept slice's cells, end to end in one shared allocation (memory audit
/// 1: they were a boxed key each, a pointer and an allocation per cell
/// beside its ids, and copied whole for every slice found to contain the
/// cells asked for).
#[derive(Clone)]
pub(crate) struct Targets {
    flat: Arc<[ElementId]>,
    arity: usize,
    len: usize,
}

impl Targets {
    fn of(targets: &[&[ElementId]]) -> Targets {
        let arity = targets.first().map_or(0, |t| t.len());
        let flat: Arc<[ElementId]> = targets.iter().flat_map(|t| t.iter().copied()).collect();
        Targets { flat, arity, len: targets.len() }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// The cells, in order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &[ElementId]> {
        self.flat.chunks_exact(self.arity.max(1)).take(self.len)
    }

    fn same(&self, targets: &[&[ElementId]]) -> bool {
        self.len == targets.len() && self.iter().zip(targets).all(|(a, b)| a == *b)
    }

    fn bytes(&self) -> usize {
        16 + self.flat.len() * std::mem::size_of::<ElementId>()
    }
}

#[derive(Default)]
pub(crate) struct SliceCache {
    slots: Vec<(Targets, u64, Slot)>,
    /// Grids of totals none of whose leaves a rule gives: the structure
    /// they were found so under, their number, their cells end to end,
    /// and the state of the data they were last asked for at.
    stored: Vec<(u64, usize, Vec<ElementId>, u64)>,
}

/// Grids remembered as read from the cube's own sums (see
/// [`SliceCache::all_stored`]).
const STORED_GRIDS: usize = 4;

impl Slice {
    /// Bytes held, for cells of `arity` elements.
    pub(crate) fn bytes(&self, arity: usize) -> usize {
        use crate::heap::{boxed, map, vec};
        vec(&self.index)
            + self.index.iter().map(vec).sum::<usize>()
            + vec(&self.entries)
            + self.entries.iter().map(vec).sum::<usize>()
            + vec(&self.ids)
            + self.ids.iter().map(vec).sum::<usize>()
            + self.grid.as_ref().map_or(0, vec)
            + vec(&self.strides)
            + map(&self.targets)
            + boxed::<u32>(self.targets.len(), arity)
            + vec(&self.repeats)
    }
}

impl SliceCache {
    /// Bytes held, for cells of `arity` elements. A slot whose cells are
    /// being worked out now is counted without them (its lock is not
    /// waited for: see `held`).
    pub(crate) fn bytes(&self, arity: usize) -> usize {
        use crate::heap::vec;
        let mut bytes = vec(&self.slots) + vec(&self.stored);
        for (targets, _, slot) in &self.slots {
            bytes += targets.bytes();
            if let Some(e) = slot.try_lock().as_ref().and_then(|g| g.as_ref()) {
                bytes += vec(&e.deps) + vec(&e.sums);
                bytes += e.leaves.as_ref().map_or(0, |l| l.bytes(arity));
                // (Shared with what holds it besides, if anything: counted
                // here, where the budget can let it go.)
                bytes += e.slice.as_ref().map_or(0, |s| std::mem::size_of::<Slice>() + s.bytes(arity));
            }
        }
        bytes + self.stored.iter().map(|(_, _, cells, _)| vec(cells)).sum::<usize>()
    }

    /// Leaf values and totals the kept slices hold, and about the bytes
    /// of the leaf values.
    pub(crate) fn held(&self) -> (usize, usize, usize) {
        let (mut leaves, mut values, mut bytes) = (0, 0, 0);
        for (_, _, slot) in &self.slots {
            // (Not waited for: a slot's lock is held while its cells are
            // worked out, which may need the cache this is asked under. A
            // slot busy now is left out of the count.)
            if let Some(e) = slot.try_lock().as_ref().and_then(|g| g.as_ref()) {
                leaves += e.leaves.as_ref().map_or(0, |l| l.len());
                bytes += e.leaves.as_ref().map_or(0, |l| l.bytes(0));
                values += e.sums.len();
            }
        }
        (leaves, values, bytes)
    }

    /// Whether these cells, as one grid, were found to be totals none of
    /// whose leaves a rule gives (under the rules and dimensions
    /// `structure` stands for).
    pub(crate) fn all_stored(&self, targets: &[&[ElementId]], structure: u64) -> bool {
        self.stored_at(targets, structure).is_some()
    }

    fn stored_at(&self, targets: &[&[ElementId]], structure: u64) -> Option<usize> {
        self.stored.iter().position(|(s, n, flat, _)| {
            *s == structure && *n == targets.len() && {
                let arity = flat.len() / targets.len().max(1);
                flat.chunks_exact(arity.max(1)).zip(targets).all(|(a, b)| a == *b)
            }
        })
    }

    /// As [`Self::all_stored`], and whether the grid was asked for at this
    /// state of the data (`stamp`) before: `None` when it is not such a grid.
    pub(crate) fn stored_again(&mut self, targets: &[&[ElementId]], structure: u64, stamp: u64) -> Option<bool> {
        let i = self.stored_at(targets, structure)?;
        Some(std::mem::replace(&mut self.stored[i].3, stamp) == stamp)
    }

    /// Remembers that these cells are such totals.
    pub(crate) fn note_all_stored(&mut self, targets: &[&[ElementId]], structure: u64) {
        // (Not while none are kept: see `keeping_none`.)
        if KEEP_NONE.with(std::cell::Cell::get) || self.all_stored(targets, structure) {
            return;
        }
        if self.stored.len() >= STORED_GRIDS {
            self.stored.remove(0);
        }
        self.stored.push((structure, targets.len(), targets.iter().flat_map(|t| t.iter().copied()).collect(), 0));
    }

    /// A kept slice whose cells include all of these (same structure), with
    /// its cells and, per requested cell, its index among them. Not created.
    pub(crate) fn containing(
        &mut self,
        targets: &[&[ElementId]],
        structure: u64,
    ) -> Option<(Slot, Targets, Vec<usize>)> {
        // Per candidate: its cells by address, each requested cell looked
        // up once (not searched for among all the slice's cells).
        let first = targets.first()?;
        let (found, mapping) = self.slots.iter().enumerate().find_map(|(i, (t, s, _))| {
            if *s != structure || t.len() < targets.len() || !t.iter().any(|a| a == *first) {
                return None;
            }
            let at: rustc_hash::FxHashMap<&[ElementId], usize> = t.iter().enumerate().map(|(j, a)| (a, j)).collect();
            let mapping: Option<Vec<usize>> = targets.iter().map(|x| at.get(x).copied()).collect();
            Some((i, mapping?))
        })?;
        let slot = self.slots.remove(found);
        let (cells, _, out) = slot.clone();
        self.slots.push(slot);
        Some((out, cells, mapping))
    }

    /// The slot kept for exactly these cells, if any.
    pub(crate) fn exact(&mut self, targets: &[&[ElementId]], structure: u64) -> Option<Slot> {
        let i = self.slots.iter().position(|(t, s, _)| *s == structure && t.same(targets))?;
        let slot = self.slots.remove(i);
        let out = slot.2.clone();
        self.slots.push(slot);
        Some(out)
    }

    /// The slot for these cells (created empty when new).
    pub(crate) fn slot(&mut self, targets: &[&[ElementId]], structure: u64) -> Slot {
        let found = self.slots.iter().position(|(t, s, _)| *s == structure && t.same(targets));
        if let Some(i) = found {
            // Most recently used last.
            let slot = self.slots.remove(i);
            let out = slot.2.clone();
            self.slots.push(slot);
            return out;
        }
        let slot: Slot = Default::default();
        let budget = CACHE_BUDGET.load(std::sync::atomic::Ordering::Relaxed);
        let arity = targets.first().map_or(0, |t| t.len());
        if KEEP_NONE.with(std::cell::Cell::get) || (budget > 0 && slice_bytes(targets.len(), arity) > budget / 8) {
            // (Worked out in a slot of its own, kept by nothing.)
            return slot;
        }
        self.slots.push((Targets::of(targets), structure, slot.clone()));
        // The slices longest unused go while there are too many, or they
        // hold too much together (a slot being worked out now is counted
        // by its cells alone: its lock is not waited for, see `held`).
        let holds = |(cells, _, slot): &(Targets, u64, Slot)| {
            let leaves =
                slot.try_lock().as_ref().and_then(|g| g.as_ref()).and_then(|e| e.leaves.as_ref().map(|l| l.len()));
            cells.len() + leaves.unwrap_or(0)
        };
        let mut held: usize = self.slots.iter().map(holds).sum();
        while self.slots.len() > 1 && (self.slots.len() > SLICES || held > SLICE_VALUES) {
            held -= holds(&self.slots[0]);
            self.slots.remove(0);
        }
        slot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Leaves `l0..l{leaves}` under totals of ten each, all of them under
    /// `All`.
    fn grouped(name: &str, leaves: usize) -> Arc<Dimension> {
        use crate::dimension::ElementType;
        let mut d = Dimension::new(name).unwrap();
        d.add_element(name, "All", ElementType::Consolidated).unwrap();
        for g in 0..leaves.div_ceil(10) {
            d.add_element(name, &format!("T{g}"), ElementType::Consolidated).unwrap();
            d.add_edge(name, "All", &format!("T{g}"), 1.0).unwrap();
        }
        for l in 0..leaves {
            d.add_element(name, &format!("l{l}"), ElementType::Numeric).unwrap();
            d.add_edge(name, &format!("T{}", l / 10), &format!("l{l}"), 1.0).unwrap();
        }
        Arc::new(d)
    }

    /// The threads of a scan adding to one table of sums give the sums one
    /// accumulator of its own gives: every cell, those asked for twice
    /// included, terms that cancel exactly (1e16 and -1e16 around small
    /// ones) and parts handed over in batches and at the end.
    #[test]
    fn shared_sums_are_the_sums_of_one_pass() {
        let dims = [grouped("A", 400), grouped("B", 30)];
        let id = |p: usize, n: &str| dims[p].lookup(["A", "B"][p], n).unwrap();
        let mut cells: Vec<Vec<ElementId>> = Vec::new();
        for a in 0..40 {
            for b in 0..3 {
                cells.push(vec![id(0, &format!("T{a}")), id(1, &format!("T{b}"))]);
            }
        }
        // (More cells than parts: several to a part.)
        for a in 0..40 {
            for b in 0..30 {
                cells.push(vec![id(0, &format!("T{a}")), id(1, &format!("l{b}"))]);
            }
        }
        cells.push(vec![id(0, "All"), id(1, "All")]);
        cells.push(vec![id(0, "T3"), id(1, "All")]);
        cells.push(vec![id(0, "All"), id(1, "All")]);
        let targets: Vec<&[ElementId]> = cells.iter().map(|c| &c[..]).collect();
        let slice = Slice::new(&dims, &targets);
        let leaves: Vec<([ElementId; 2], f64)> = (0..400)
            .flat_map(|a| (0..30).map(move |b| (a, b)))
            .map(|(a, b)| {
                let v = match (a + b) % 7 {
                    0 => 1e16,
                    1 => -1e16,
                    k => (a * 31 + b) as f64 * 0.25 - k as f64,
                };
                ([id(0, &format!("l{a}")), id(1, &format!("l{b}"))], v)
            })
            .collect();
        let mut one = slice.sums();
        for (k, v) in &leaves {
            one.add(k, *v);
        }
        let want: Vec<f64> = one.finish_sums().iter().map(|s| s.value()).collect();
        let shared = slice.shared_sums();
        std::thread::scope(|s| {
            for t in 0..4 {
                let (shared, leaves) = (&shared, &leaves);
                s.spawn(move || {
                    let mut mine = shared.local();
                    for (k, v) in leaves.iter().skip(t).step_by(4) {
                        mine.add(k, *v);
                    }
                    mine.finish();
                });
            }
        });
        let got: Vec<f64> = shared.finish_sums().iter().map(|s| s.value()).collect();
        assert_eq!(got.len(), targets.len());
        assert_eq!(got, want);
        assert_eq!(got[got.len() - 1], got[got.len() - 3], "a cell asked for twice");
        // (The top cell takes every term: more than a batch on a thread.)
        assert!(leaves.len() / 4 > SHARED_BATCH);
        assert!(targets.len() > 2 * SHARED_STRIPES);
    }

    /// Slices of new cells worked out while none are kept are not kept;
    /// kept ones are still found, and slices are kept again after.
    #[test]
    fn slices_worked_out_while_none_are_kept_are_not_kept() {
        let cells = |i: u32| vec![vec![i, 1], vec![i, 2]];
        let mut cache = SliceCache::default();
        let (a, b) = (cells(0), cells(1));
        let (a, b): (Vec<&[ElementId]>, Vec<&[ElementId]>) =
            (a.iter().map(|c| &c[..]).collect(), b.iter().map(|c| &c[..]).collect());
        cache.slot(&a, 1);
        keeping_none(|| {
            cache.slot(&b, 1);
            assert!(cache.exact(&a, 1).is_some(), "kept ones are still found");
        });
        assert!(cache.exact(&b, 1).is_none());
        cache.slot(&b, 1);
        assert!(cache.exact(&b, 1).is_some(), "kept again after");
    }

    /// A slice that alone would take more than an eighth of the caches'
    /// budget is not kept; one within it is.
    #[test]
    fn slices_too_large_for_the_budget_are_not_kept() {
        let cells: Vec<Vec<ElementId>> = (0..1000u32).map(|i| vec![i, 1, 2]).collect();
        let targets: Vec<&[ElementId]> = cells.iter().map(|c| &c[..]).collect();
        let mut cache = SliceCache::default();
        set_cache_budget(8 * slice_bytes(999, 3));
        cache.slot(&targets, 1);
        assert!(cache.exact(&targets, 1).is_none());
        set_cache_budget(8 * slice_bytes(1000, 3));
        cache.slot(&targets, 1);
        assert!(cache.exact(&targets, 1).is_some());
        set_cache_budget(0);
    }

    /// As many slices are kept as there are readers of regions of their
    /// own (they were eight a cube: the ninth reader's slice pushed the
    /// first one's out, and after every write each summed its leaves
    /// again), up to what they hold together: then the ones longest unused
    /// go, and the one just asked for stays.
    #[test]
    fn slices_are_kept_by_what_they_hold() {
        let cells = |i: u32| vec![vec![i, 1], vec![i, 2]];
        let mut cache = SliceCache::default();
        for i in 0..SLICES as u32 {
            let c = cells(i);
            cache.slot(&[&c[0][..], &c[1][..]], 1);
        }
        let first = cells(0);
        assert!(cache.exact(&[&first[0][..], &first[1][..]], 1).is_some(), "a slice per reader is kept");
        // One more: the one longest unused goes (the second: the first was
        // just asked for).
        let more = cells(SLICES as u32);
        cache.slot(&[&more[0][..], &more[1][..]], 1);
        let second = cells(1);
        assert!(cache.exact(&[&second[0][..], &second[1][..]], 1).is_none());
        assert!(cache.exact(&[&first[0][..], &first[1][..]], 1).is_some());
        // Slices that hold much: only as many as fit together stay.
        let mut cache = SliceCache::default();
        let per = SLICE_VALUES / 4;
        for i in 0..8u32 {
            let c = cells(i);
            let slot = cache.slot(&[&c[0][..], &c[1][..]], 1);
            let mut leaves = SliceLeaves::new(&[u32::MAX, 3], per);
            for l in 0..per as u32 {
                leaves.set(&[l, 1], 1.0);
            }
            *slot.lock() = Some(SliceEntry {
                deps: Vec::new(),
                version: 1,
                sums: Vec::new(),
                leaves: Some(leaves),
                updates: 0,
                slice: None,
            });
        }
        let kept = (0..8u32).filter(|&i| {
            let c = cells(i);
            cache.exact(&[&c[0][..], &c[1][..]], 1).is_some()
        });
        // (Counted as each new one is asked for, before it holds anything.)
        assert_eq!(
            kept.collect::<Vec<_>>(),
            vec![4, 5, 6, 7],
            "the last ones, within what a cube's slices hold together"
        );
    }

    /// Cells written over and over stay covered: the changes since a
    /// version are the cells written since, however often (two cells
    /// written 400,000 times were covered for their last 131,072 writes).
    /// Cells written once each are let go of oldest first, within what the
    /// changes of a cube may take.
    #[test]
    fn changes_are_kept_by_cell() {
        let mut log = RecentChanges::default();
        let (a, b): (&[ElementId], &[ElementId]) = (&[1, 1], &[1, 2]);
        for v in 1..=400_000u64 {
            log.record(v, if v % 2 == 1 { a } else { b }, (v - 1) as f64);
        }
        let changed = log.changed(0, 400_000, 10).expect("covered from the first write");
        assert_eq!((changed.get(a), changed.get(b)), (Some(&0.0), Some(&1.0)));
        let changed = log.changed(300_001, 400_000, 10).unwrap();
        assert_eq!((changed.get(a), changed.get(b)), (Some(&300_002.0), Some(&300_001.0)));
        // Up to a version: a cell first written after it is not among them.
        assert_eq!(log.changed(0, 1, 10).map(|c| c.len()), Some(1));
        assert!(log.changed(0, 400_000, 1).is_none(), "more cells than asked for");
        // Many cells, once each.
        let mut log = RecentChanges::default();
        for v in 1..=300_000u64 {
            log.record(v, &[v as ElementId, 7], 1.0);
            assert!(log.bytes() <= CHANGE_LOG_BYTES + CELL_BYTES + WRITE_BYTES);
        }
        assert!(log.changed(0, 300_000, usize::MAX).is_none(), "the first ones were let go");
        let recent = log.changed(299_000, 300_000, usize::MAX).unwrap();
        assert_eq!(recent.len(), 1_000);
        let covered = log.covered_from;
        assert_eq!(log.changed(covered, 300_000, usize::MAX).map(|c| c.len() as u64), Some(300_000 - covered));
        assert_eq!(log.index.len(), log.writes);
    }

    /// A changed cell is listed by its packed key, with no allocation of its
    /// own (a shared boxed key was held in the index and the cell: memory
    /// audit 20); a key too wide for the packing is kept boxed; both are
    /// given back as their coordinates, and let go with their cells.
    #[test]
    fn changed_cells_are_listed_by_their_packed_keys() {
        use crate::keymap::MapKey;
        let mut log = RecentChanges::default();
        // Six positions: 21 bits each; 1 << 21 does not fit.
        let narrow: [ElementId; 6] = [1, 2, 3, 4, 5, 6];
        let wide: [ElementId; 6] = [1, 2, 3, 4, 5, 1 << 21];
        log.record(1, &narrow, 10.0);
        log.record(2, &wide, 20.0);
        log.record(3, &narrow, 11.0);
        assert_eq!(std::mem::size_of::<MapKey>(), 24);
        assert!(matches!(log.cells[0].key, Some(MapKey::Packed(_))));
        assert!(matches!(log.cells[1].key, Some(MapKey::Boxed(_))));
        assert_eq!(log.index.len(), 2);
        let changed = log.changed(0, 3, 10).unwrap();
        assert_eq!(changed.get(&narrow[..]), Some(&10.0));
        assert_eq!(changed.get(&wide[..]), Some(&20.0));
        let at = log.replaced_after(2, &changed);
        assert_eq!((at.get(&narrow[..]), at.get(&wide[..])), (Some(&11.0), None));
        // Let go: both keys leave the index, their places are used again.
        log.let_go(0);
        assert_eq!((log.index.len(), log.free.len()), (0, 2));
        log.record(4, &wide, 21.0);
        assert_eq!(log.index.len(), 1);
        assert_eq!(log.changed(3, 4, 10).unwrap().get(&wide[..]), Some(&21.0));
    }

    /// Writes at random, some let go at random, asked about at random:
    /// what the changes answer is what a plain list of every write answers,
    /// wherever they say they still cover the versions asked about.
    #[test]
    fn changes_answer_as_a_list_of_every_write_does() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move |n: u64| {
            seed = crate::xorshift(seed);
            seed % n
        };
        for round in 0..200 {
            let mut log = RecentChanges::default();
            let mut all: Vec<(u64, [ElementId; 2], f64)> = Vec::new();
            let mut held: FxHashMap<[ElementId; 2], f64> = FxHashMap::default();
            let cells = 1 + next(12) as ElementId;
            let mut version = 0u64;
            for step in 0..300 {
                match next(10) {
                    0 => {
                        let keep = next(log.writes as u64 + 2) as usize;
                        log.let_go(keep);
                        assert!(log.writes <= keep, "{round}/{step}");
                    }
                    1 | 2 => {
                        let from = next(version + 2);
                        let to = from + next(version + 2 - from.min(version + 1));
                        let limit = if next(4) == 0 { next(4) as usize } else { usize::MAX };
                        // Each cell's first write after `from`, where that is up to `to`.
                        let mut want: FxHashMap<Box<[ElementId]>, f64> = FxHashMap::default();
                        let mut seen: rustc_hash::FxHashSet<[ElementId; 2]> = Default::default();
                        for (v, k, old) in all.iter().filter(|w| w.0 > from) {
                            if seen.insert(*k) && *v <= to {
                                want.insert(k[..].into(), *old);
                            }
                        }
                        match log.changed(from, to, limit) {
                            None => assert!(from < log.covered_from || want.len() > limit, "{round}/{step}"),
                            Some(got) => {
                                assert!(from >= log.covered_from, "{round}/{step}");
                                assert_eq!(got, want, "{round}/{step}: from {from} to {to}");
                                // What they held at `to`: what the next write replaced.
                                let later = log.replaced_after(to, &got);
                                for k in got.keys() {
                                    let next_write = all.iter().find(|w| w.0 > to && w.1[..] == **k).map(|w| w.2);
                                    assert_eq!(later.get(k).copied(), next_write, "{round}/{step}");
                                }
                            }
                        }
                    }
                    _ => {
                        // A write of one to three cells at one version.
                        version += 1;
                        for _ in 0..1 + next(3) {
                            let k = [next(cells as u64) as ElementId, next(2) as ElementId];
                            let old = held.insert(k, version as f64 + step as f64 / 1000.0).unwrap_or(0.0);
                            log.list(version, &k, old);
                            all.push((version, k, old));
                        }
                    }
                }
                assert_eq!(log.writes, log.cells.iter().map(|c| c.writes.len()).sum::<usize>(), "{round}/{step}");
                assert_eq!(log.index.len(), log.cells.iter().filter(|c| c.key.is_some()).count(), "{round}/{step}");
                // The order: every cell once, by its last write.
                let (mut i, mut n, mut last) = (log.first, 0, 0u64);
                while i != NO_CELL {
                    let c = &log.cells[i as usize];
                    let at = c.writes.last().expect("a cell listed has a write").0;
                    assert!(at >= last, "{round}/{step}");
                    last = at;
                    n += 1;
                    i = c.after;
                }
                assert_eq!(n, log.index.len(), "{round}/{step}");
            }
        }
    }

    /// What a cell held at a version, for a cell written again after it:
    /// what the next write replaced. One not written since holds it still
    /// and is not listed.
    #[test]
    fn what_a_cell_held_at_a_version_is_what_the_next_write_replaced() {
        let mut log = RecentChanges::default();
        let (a, b): (&[ElementId], &[ElementId]) = (&[1, 1], &[1, 2]);
        log.record(1, a, 0.0);
        log.record(1, b, 0.0);
        log.record(2, a, 5.0);
        log.record(3, a, 7.0);
        let changed = log.changed(0, 1, 10).unwrap();
        assert_eq!(changed.len(), 2);
        let later = log.replaced_after(1, &changed);
        assert_eq!(later.get(a), Some(&5.0), "at version 1, before the write of version 2");
        assert_eq!(later.get(b), None, "not written since");
        assert_eq!(log.replaced_after(2, &changed).get(a), Some(&7.0));
        assert!(log.replaced_after(3, &changed).is_empty());
    }

    /// Leaf values are kept and let go of by their coordinates, whether
    /// the coordinates pack into one number or not (seven positions of
    /// large ids do not), and an id beyond what the packing was made for
    /// is kept all the same.
    #[test]
    fn leaf_values_are_kept_packed_or_not() {
        for top in [vec![9, 500, 70_000, 3, 3], vec![u32::MAX; 7]] {
            let mut leaves = SliceLeaves::new(&top, 4);
            let (a, b): (Vec<ElementId>, Vec<ElementId>) = (top.iter().map(|t| t / 2).collect(), top.clone());
            let mut beyond = top.clone();
            beyond[0] = beyond[0].wrapping_add(1_000_000);
            leaves.set(&a, 1.5);
            leaves.set(&b, -2.0);
            leaves.set(&beyond, 4.0);
            assert_eq!((leaves.get(&a), leaves.get(&b), leaves.get(&beyond), leaves.len()), (1.5, -2.0, 4.0, 3));
            leaves.set(&a, 3.0);
            leaves.set(&b, 0.0);
            leaves.set(&beyond, 0.0);
            assert_eq!((leaves.get(&a), leaves.get(&b), leaves.get(&beyond), leaves.len()), (3.0, 0.0, 0.0, 1));
            assert!(leaves.bytes(2) > 0);
        }
    }

    /// What the slices hold is counted without waiting for a slot that is
    /// being worked out: its worker may be waiting for the cache the count
    /// is taken under (a server hung so, every request behind them).
    #[test]
    fn a_busy_slot_is_not_waited_for() {
        let mut cache = SliceCache::default();
        let target: &[ElementId] = &[1, 2];
        let slot = cache.slot(&[target, target], 7);
        let busy = slot.lock();
        assert_eq!(cache.held(), (0, 0, 0));
        drop(busy);
    }

    /// A cube nothing has asked about for a while keeps no changes; the
    /// next asker finds its version not covered, and changes are kept from
    /// then on (memory audit 20).
    #[test]
    fn changes_nobody_asks_for_are_not_kept() {
        let mut log = RecentChanges::default();
        log.record(1, &[1, 2], 5.0);
        assert_eq!(log.changed(0, 1, 10).map(|c| c.len()), Some(1));
        log.asked = std::time::Instant::now().checked_sub(UNASKED * 2).unwrap();
        log.record(2, &[1, 2], 6.0);
        log.record(3, &[3, 4], 7.0);
        assert!(log.writes == 0 && log.cells.capacity() == 0 && log.index.capacity() == 0);
        assert!(log.changed(1, 3, 10).is_none(), "not covered");
        log.record(4, &[1, 2], 8.0);
        assert_eq!(log.changed(3, 4, 10).map(|c| c.len()), Some(1));
    }
}
