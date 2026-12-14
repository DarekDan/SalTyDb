//! Consolidated values of a cube: a cell's leaves summed by lookups, by
//! scans of a region, or by walking every leaf combination of a slice.

use super::*;

/// A leaf cell's term in a consolidation with these leaf weights per
/// dimension: its value times its weight at every position, multiplied in
/// turn as a slice's sums and `enumerate` do it, so the term taken away for
/// a cell that changed is the term that was added for it (`None`: not one
/// of its leaves).
pub(super) fn leaf_term(weights: &[LeafWeights], key: &[ElementId], value: f64) -> Option<f64> {
    let mut x = value;
    for (ws, e) in weights.iter().zip(key) {
        x *= ws.weight_of(*e)?;
    }
    Some(x)
}

/// The weight of a leaf cell in a consolidation with these leaf weights per
/// dimension (`None`: it is not one of its leaves).
pub(crate) fn leaf_weight(weights: &[LeafWeights], key: &[ElementId]) -> Option<f64> {
    let mut w = 1.0;
    for (ws, e) in weights.iter().zip(key) {
        w *= ws.weight_of(*e)?;
    }
    Some(w)
}

/// Whether a consolidation is computed by looking its leaf combinations up
/// one by one (few of them) rather than by a scan.
pub(super) fn enumerates(dims: &[Arc<Dimension>], coords: &[ElementId]) -> bool {
    let mut combos: u128 = 1;
    for (d, &c) in dims.iter().zip(coords) {
        let n = d.leaf_weights(c).len() as u128;
        if n == 0 {
            return true;
        }
        combos = combos.saturating_mul(n);
    }
    combos <= ENUMERATE_LIMIT
}

/// How a consolidation is summed.
pub(super) enum Summing {
    /// It has no leaves.
    Nothing,
    /// Its leaf combinations (so many) are looked up one by one.
    Lookups(Vec<LeafWeights>, u128),
    /// The stretch of the store its leaves span (so many cells) is scanned.
    Scan(crate::slice::Slice, Vec<Option<Vec<ElementId>>>, usize),
}

/// Looking every leaf combination of a consolidation up, or scanning the
/// stretch of the store its leaves span: whichever is less work.
pub(super) fn summing(store: &StoreView<'_>, dims: &[Arc<Dimension>], coords: &[ElementId]) -> Summing {
    let weights: Vec<LeafWeights> = dims.iter().zip(coords).map(|(d, &c)| d.leaf_weights(c)).collect();
    if weights.iter().any(|w| w.is_empty()) {
        return Summing::Nothing;
    }
    let combos = weights.iter().fold(1u128, |acc, w| acc.saturating_mul(w.len() as u128));
    if combos <= ENUMERATE_LIMIT {
        return Summing::Lookups(weights, combos);
    }
    let slice = crate::slice::Slice::new(dims, &[coords]);
    let region = slice_region(dims, &slice);
    let spanned = spanned(store, &region);
    if combos.saturating_mul(LOOKUP_PER_SCANNED_CELL) <= spanned as u128 {
        Summing::Lookups(weights, combos)
    } else {
        Summing::Scan(slice, region, spanned)
    }
}

/// The stored cells a scan of a region visits.
pub(crate) fn spanned(store: &StoreView<'_>, region: &[Option<Vec<ElementId>>]) -> usize {
    store.plain().map_or(store.numeric_len(), |s| s.scan_tasks(1, region).iter().map(|t| t.cells()).sum())
}

/// Sums the weighted leaf cells under a (partly) consolidated address.
pub(super) fn consolidate(store: &StoreView<'_>, dims: &[Arc<Dimension>], coords: &[ElementId]) -> Sum {
    match summing(store, dims, coords) {
        Summing::Nothing => Sum::default(),
        Summing::Lookups(weights, _) => enumerate(store, &weights),
        Summing::Scan(slice, region, _) => scan_region(store, &slice, &region, 1)[0],
    }
}

/// Consolidations whose leaves are few next to the store. Each is summed
/// as it would be alone (its leaves looked up, or its stretch scanned),
/// but those that share leaves share the work: the leaf combinations of
/// the totals that look theirs up are looked up once and added to every
/// total above them, and the totals that scan are summed by one scan of
/// the stretch they span together. Every total is given its own leaves in
/// the order its own lookups or its own scan give them, so it is the same
/// sum to the bit.
pub(super) fn consolidate_each(store: &StoreView<'_>, dims: &[Arc<Dimension>], targets: &[&[ElementId]]) -> Vec<Sum> {
    enum How {
        Nothing,
        Lookups(Vec<LeafWeights>),
        Scan,
    }
    let mut out = vec![Sum::default(); targets.len()];
    let (mut looked, mut lookups) = (Vec::new(), 0u128);
    let (mut scanned, mut spans) = (Vec::new(), 0usize);
    // (A scan's slice is not kept: its tables are as long as its
    // dimensions, for every total.)
    let mut how: Vec<How> = targets
        .iter()
        .enumerate()
        .map(|(t, coords)| match summing(store, dims, coords) {
            Summing::Nothing => How::Nothing,
            Summing::Lookups(weights, combos) => {
                looked.push(t);
                lookups = lookups.saturating_add(combos);
                How::Lookups(weights)
            }
            Summing::Scan(_, _, cells) => {
                scanned.push(t);
                spans = spans.saturating_add(cells);
                How::Scan
            }
        })
        .collect();
    let of = |which: &[usize]| -> Vec<&[ElementId]> { which.iter().map(|&t| targets[t]).collect() };
    if looked.len() > 1 {
        let slice = crate::slice::Slice::new(dims, &of(&looked));
        // The leaf combinations are looked up, or read by one scan of the
        // stretch they span and then walked in the order of the lookups:
        // whichever is less work.
        let cells = slice.region_cells();
        let region = slice_region(dims, &slice);
        let scan = (cells <= HELD_CELLS)
            .then(|| spanned(store, &region) as u128)
            .filter(|&s| s < cells.saturating_mul(LOOKUP_PER_SCANNED_CELL));
        if scan.map_or(cells, |s| s / LOOKUP_PER_SCANNED_CELL) < lookups {
            for (&t, sum) in looked.iter().zip(enumerate_slice(store, &slice, scan.map(|_| &region[..]))) {
                out[t] = sum;
                how[t] = How::Nothing;
            }
        }
    }
    // (Only a store scanned in its own order whatever the region: a view
    // over changes scans a region without bounds another way.)
    if scanned.len() > 1 && store.plain().is_some() {
        let slice = crate::slice::Slice::new(dims, &of(&scanned));
        let region = slice_region(dims, &slice);
        if spanned(store, &region) <= spans {
            for (&t, sum) in scanned.iter().zip(scan_region(store, &slice, &region, scanned.len())) {
                out[t] = sum;
                how[t] = How::Nothing;
            }
        }
    }
    for (t, how) in how.into_iter().enumerate() {
        match how {
            How::Nothing => {}
            How::Lookups(weights) => out[t] = enumerate(store, &weights),
            How::Scan => out[t] = consolidate(store, dims, targets[t]),
        }
    }
    out
}

/// A point lookup (Bloom filter, block search) costs about this many steps
/// of a scan over the stored cells (which also runs on several threads).
pub(super) const LOOKUP_PER_SCANNED_CELL: u128 = 8;

/// Consolidations of many cells: one pass over the stored cells, or one by
/// one when enumerating their leaves is cheaper.
pub(super) fn consolidate_many(store: &StoreView<'_>, dims: &[Arc<Dimension>], targets: &[&[ElementId]]) -> Vec<Sum> {
    if targets.len() < 2 {
        return targets.iter().map(|t| consolidate(store, dims, t)).collect();
    }
    let slice = crate::slice::Slice::new(dims, targets);
    if slice.combinations.saturating_mul(LOOKUP_PER_SCANNED_CELL) <= store.numeric_len() as u128 {
        return consolidate_each(store, dims, targets);
    }
    scan_slice(store, dims, &slice, targets.len())
}

/// The region the leaves of a slice span: per position the sorted leaf
/// ids, or `None` where they are most of the dimension (which does not
/// narrow a scan).
pub(super) fn slice_region(dims: &[Arc<Dimension>], slice: &crate::slice::Slice) -> Vec<Option<Vec<ElementId>>> {
    slice.region_sorted().into_iter().zip(dims).map(|(r, d)| r.filter(|ids| ids.len() * 2 < d.id_capacity())).collect()
}

/// Consolidations summed in one pass over the stored cells inside the
/// region their leaves span.
pub(super) fn scan_slice(
    store: &StoreView<'_>,
    dims: &[Arc<Dimension>],
    slice: &crate::slice::Slice,
    targets: usize,
) -> Vec<Sum> {
    scan_region(store, slice, &slice_region(dims, slice), targets)
}

pub(super) fn scan_region(
    store: &StoreView<'_>,
    slice: &crate::slice::Slice,
    region: &[Option<Vec<ElementId>>],
    targets: usize,
) -> Vec<Sum> {
    if let Some(base) = store.plain() {
        // The cores other scans leave free (a lone scan takes them all,
        // concurrent scans share the machine), at least MIN_SCAN_THREADS;
        // no more threads than the cells to visit keep busy.
        let cores = crate::numa::cores();
        let busy = SCANNING.load(Ordering::Relaxed);
        let threads = cores.saturating_sub(busy).clamp(MIN_SCAN_THREADS.min(cores), cores);
        let tasks = base.scan_tasks(threads * 4, region);
        let spanned: usize = tasks.iter().map(|t| t.cells()).sum();
        let threads = threads.min(spanned / CELLS_PER_SCAN_THREAD);
        if threads > 1 && tasks.len() > 2 {
            SCANNING.fetch_add(threads, Ordering::Relaxed);
            struct Done(usize);
            impl Drop for Done {
                fn drop(&mut self) {
                    SCANNING.fetch_sub(self.0, Ordering::Relaxed);
                }
            }
            let _done = Done(threads);
            let next = std::sync::atomic::AtomicUsize::new(0);
            // Many cells: one table of them the threads add to together,
            // not one each (see `SharedSums`).
            if threads.saturating_mul(targets).saturating_mul(std::mem::size_of::<Sum>()) > SCAN_SUMS_EACH_BYTES {
                let shared = slice.shared_sums();
                crate::par::scope(|s| {
                    let workers: Vec<_> = (0..threads)
                        .map(|_| {
                            crate::par::spawn(s, || {
                                let mut sums = shared.local();
                                loop {
                                    let i = next.fetch_add(1, Ordering::Relaxed);
                                    let Some(&task) = tasks.get(i) else { break };
                                    base.scan_task(task, region, &mut |k, v| sums.add(k, v));
                                }
                                sums.finish();
                            })
                        })
                        .collect();
                    for w in workers {
                        w.join().expect("scan thread");
                    }
                });
                return shared.finish_sums();
            }
            // (Each thread's sums with the digits they kept: as rounded
            // values, parts that cancel between threads left a residue.)
            let parts: Vec<Vec<Sum>> = crate::par::scope(|s| {
                let workers: Vec<_> = (0..threads)
                    .map(|_| {
                        crate::par::spawn(s, || {
                            let mut sums = slice.sums();
                            loop {
                                let i = next.fetch_add(1, Ordering::Relaxed);
                                let Some(&task) = tasks.get(i) else { break };
                                base.scan_task(task, region, &mut |k, v| sums.add(k, v));
                            }
                            sums.finish_sums()
                        })
                    })
                    .collect();
                workers.into_iter().map(|w| w.join().expect("scan thread")).collect()
            });
            let mut total = vec![Sum::default(); targets];
            for p in parts {
                for (t, x) in total.iter_mut().zip(p) {
                    t.merge(x);
                }
            }
            return total;
        }
        let mut sums = slice.sums();
        for task in tasks {
            base.scan_task(task, region, &mut |k, v| sums.add(k, v));
        }
        return sums.finish_sums();
    }
    let mut sums = slice.sums();
    store.for_each_number_in(region, |k, v| sums.add(k, v));
    sums.finish_sums()
}

/// The sums of a scan's cells, over all its threads, past which the
/// threads add to one table of them instead of one each.
pub(super) const SCAN_SUMS_EACH_BYTES: usize = 64 << 20;

/// Stores at least this large are scanned without the cells' lock.
pub(super) const DETACH_CELLS: usize = 1 << 20;
/// Changed cells times cells of a slice up to which a slice is brought up
/// to date change by change (beyond: through the slice's leaf mapping).
pub(super) const DIRECT_UPDATE_WORK: usize = 1 << 22;
/// Grids of at least this many leaf cells are read by a region scan.
pub(super) const GRID_SCAN_CELLS: usize = 1 << 14;
/// A scan takes a thread for every so many stored cells it visits.
pub(super) const CELLS_PER_SCAN_THREAD: usize = 1 << 16;
/// Threads a scan uses at least, however many other scans run.
pub(super) const MIN_SCAN_THREADS: usize = 2;
/// Scan threads running now, over every cube.
pub(super) static SCANNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Threads a parallel piece of work (a scan, a rule kernel pass) may take
/// now: the cores other such work leaves free, at least MIN_SCAN_THREADS,
/// at most the cores; one (the work is done on its caller's thread) once
/// such work has twice the cores busy. (At least two however busy the
/// machine was, N large queries at once ran 2N scan threads beside their
/// own N: architecture A9.) The threads count as busy until the guard drops.
pub(crate) fn take_threads() -> BusyThreads {
    let cores = crate::numa::cores();
    let busy = SCANNING.load(Ordering::Relaxed);
    let threads =
        if busy >= cores * 2 { 1 } else { cores.saturating_sub(busy).clamp(MIN_SCAN_THREADS.min(cores), cores) };
    SCANNING.fetch_add(threads, Ordering::Relaxed);
    BusyThreads(threads)
}

pub(crate) struct BusyThreads(pub usize);

impl Drop for BusyThreads {
    fn drop(&mut self) {
        SCANNING.fetch_sub(self.0, Ordering::Relaxed);
    }
}

/// Leaf combinations up to which their values are held in a table (8 bytes
/// each) to be read by a scan and added in the order of lookups.
pub(super) const HELD_CELLS: u128 = 1 << 20;

/// Odometer over every leaf combination of a slice's region, each cell
/// found added to the totals above it: a total is given its leaves in the
/// order `enumerate` gives them (ascending ids, the last position turning
/// fastest). With `scan`, the cells are not looked up one by one: a scan
/// of that region puts them in a table the odometer then walks.
pub(super) fn enumerate_slice(
    store: &StoreView<'_>,
    slice: &crate::slice::Slice,
    scan: Option<&[Option<Vec<ElementId>>]>,
) -> Vec<Sum> {
    let ids: Vec<Vec<ElementId>> = slice.region_sorted().into_iter().flatten().collect();
    let mut sums = slice.sums();
    if ids.iter().any(|v| v.is_empty()) {
        return sums.finish_sums();
    }
    let n = ids.len();
    let mut idx = vec![0usize; n];
    let mut key: Vec<ElementId> = ids.iter().map(|v| v[0]).collect();
    let held: Option<Vec<f64>> = scan.map(|region| {
        let mut strides = vec![1usize; n];
        for p in (0..n.saturating_sub(1)).rev() {
            strides[p] = strides[p + 1] * ids[p + 1].len();
        }
        let ordinals: Vec<Vec<u32>> = ids
            .iter()
            .map(|v| {
                let mut table = vec![u32::MAX; v.last().map_or(0, |&m| m as usize + 1)];
                for (i, &id) in v.iter().enumerate() {
                    table[id as usize] = i as u32;
                }
                table
            })
            .collect();
        let mut cells = vec![0.0; ids.iter().map(Vec::len).product()];
        store.for_each_number_in(region, |k, v| {
            let mut at = 0usize;
            for p in 0..n {
                match ordinals[p].get(k[p] as usize) {
                    Some(&o) if o != u32::MAX => at += o as usize * strides[p],
                    _ => return,
                }
            }
            cells[at] = v;
        });
        cells
    });
    let lens: Vec<usize> = ids.iter().map(Vec::len).collect();
    let id_at = |d: usize, i: usize| ids[d][i];
    let mut ahead = Ahead::new(&lens, &key, id_at);
    let mut at = 0usize;
    loop {
        let v = match &held {
            Some(cells) => cells[at],
            None => {
                ahead.next(store, &lens, id_at);
                store.get_number(&key)
            }
        };
        at += 1;
        if v != 0.0 {
            sums.add(&key, v);
        }
        let mut d = n;
        loop {
            if d == 0 {
                return sums.finish_sums();
            }
            d -= 1;
            idx[d] += 1;
            if idx[d] < ids[d].len() {
                key[d] = ids[d][idx[d]];
                break;
            }
            idx[d] = 0;
            key[d] = ids[d][0];
        }
    }
}

/// Lookups an enumeration of leaf combinations asks the store's key filter
/// to bring into the cache ahead of it (see `Ahead`).
pub(super) const LOOKUPS_AHEAD: usize = 16;

/// A second odometer over the leaf combinations an enumeration looks up,
/// `LOOKUPS_AHEAD` of them in front: each combination it passes has its
/// block of the key filter, the first thing a lookup reads (a cache miss a
/// combination on a large store), asked for while the lookups behind it
/// run.
pub(super) struct Ahead {
    idx: Vec<usize>,
    key: Vec<ElementId>,
    done: bool,
}

impl Ahead {
    fn new(lens: &[usize], first: &[ElementId], at: impl Fn(usize, usize) -> ElementId) -> Ahead {
        let mut a = Ahead { idx: vec![0; lens.len()], key: first.to_vec(), done: false };
        for _ in 0..LOOKUPS_AHEAD {
            a.step(lens, &at);
        }
        a
    }

    /// Asks for the combination in front, and moves on.
    #[inline]
    fn next(&mut self, store: &StoreView<'_>, lens: &[usize], at: impl Fn(usize, usize) -> ElementId) {
        if !self.done {
            store.prefetch_number(&self.key);
            self.step(lens, at);
        }
    }

    fn step(&mut self, lens: &[usize], at: impl Fn(usize, usize) -> ElementId) {
        let mut d = lens.len();
        loop {
            if d == 0 {
                self.done = true;
                return;
            }
            d -= 1;
            self.idx[d] += 1;
            if self.idx[d] < lens[d] {
                self.key[d] = at(d, self.idx[d]);
                return;
            }
            self.idx[d] = 0;
            self.key[d] = at(d, 0);
        }
    }
}

/// Odometer over every leaf combination, probing the hash map for each.
pub(super) fn enumerate(store: &StoreView<'_>, weights: &[LeafWeights]) -> Sum {
    let n = weights.len();
    let mut idx = vec![0usize; n];
    let mut key: Vec<ElementId> = weights.iter().map(|w| w.get(0).0).collect();
    let mut sum = Sum::default();
    let lens: Vec<usize> = weights.iter().map(LeafWeights::len).collect();
    let at = |d: usize, i: usize| weights[d].get(i).0;
    let mut ahead = Ahead::new(&lens, &key, at);
    loop {
        ahead.next(store, &lens, at);
        let v = store.get_number(&key);
        if v != 0.0 {
            // (Weight by weight, as `leaf_term`.)
            let mut term = v;
            for (&i, ws) in idx.iter().zip(weights) {
                term *= ws.get(i).1;
            }
            sum.add(term);
        }
        // advance
        let mut d = n;
        loop {
            if d == 0 {
                return sum;
            }
            d -= 1;
            idx[d] += 1;
            if idx[d] < weights[d].len() {
                key[d] = weights[d].get(idx[d]).0;
                break;
            }
            idx[d] = 0;
            key[d] = weights[d].get(0).0;
        }
    }
}

/// The orders of `n` positions `Cube::order_advice` weighs (each from
/// least significant to most): every one for up to five, else the order as
/// it is with each position moved to the most significant end and to the
/// least.
pub(super) fn candidate_orders(n: usize) -> Vec<Vec<usize>> {
    fn all(rest: &mut Vec<usize>, at: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if rest.is_empty() {
            out.push(at.clone());
        }
        for i in 0..rest.len() {
            let p = rest.remove(i);
            at.push(p);
            all(rest, at, out);
            at.pop();
            rest.insert(i, p);
        }
    }
    let mut out = Vec::new();
    if n <= 5 {
        all(&mut (0..n).collect(), &mut Vec::new(), &mut out);
        return out;
    }
    let now: Vec<usize> = (0..n).collect();
    out.push(now.clone());
    for p in 0..n {
        let rest: Vec<usize> = now.iter().copied().filter(|q| *q != p).collect();
        let mut top = rest.clone();
        top.push(p);
        let mut bottom = vec![p];
        bottom.extend(&rest);
        for o in [top, bottom] {
            if !out.contains(&o) {
                out.push(o);
            }
        }
    }
    out
}

#[cfg(test)]
mod ahead_tests {
    use super::*;

    /// The odometer in front passes the combinations the enumeration looks
    /// up, in its order, `LOOKUPS_AHEAD` in front, and stops at the last.
    #[test]
    fn lookups_are_asked_for_in_the_order_they_come_ahead_of_them() {
        let ids: Vec<Vec<ElementId>> = vec![vec![3, 9], vec![1, 4, 7], vec![2, 5, 8, 11]];
        let lens: Vec<usize> = ids.iter().map(Vec::len).collect();
        let at = |d: usize, i: usize| ids[d][i];
        let mut all = Vec::new();
        for a in &ids[0] {
            for b in &ids[1] {
                for c in &ids[2] {
                    all.push(vec![*a, *b, *c]);
                }
            }
        }
        let first: Vec<ElementId> = ids.iter().map(|v| v[0]).collect();
        let mut ahead = Ahead::new(&lens, &first, at);
        let mut passed = Vec::new();
        while !ahead.done {
            passed.push(ahead.key.clone());
            ahead.step(&lens, at);
        }
        assert_eq!(passed, all[LOOKUPS_AHEAD..].to_vec());
        // Fewer combinations than that: nothing in front.
        let few = [2usize, 3];
        let ahead = Ahead::new(&few, &[0, 0], |_, i| i as ElementId);
        assert!(ahead.done);
    }
}
