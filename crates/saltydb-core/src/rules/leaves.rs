//! Rule leaves that consolidations worked out, kept with their cube for
//! the consolidations after them, of any shape (stress R7): a query of the
//! months' totals of six measures works out the rule leaves under them and
//! sums them, and the slice keeps those totals; a query of the regions'
//! totals of the same measures goes through the same leaves, and found
//! none of them kept (each worked out again, at up to a microsecond and
//! more a leaf where a leaf reads totals of other cubes).
//!
//! Kept by what the cube's rule totals are kept by (`Cube::rule_cache_get`:
//! the structure the rules read and the dependency stamp, which changes
//! with every write to the cube or to a cube its rules lead to, a rule
//! change, a change of a dimension they read): a leaf kept for one stamp is
//! never given for another. Nothing is kept of a private version (a
//! transaction's or a sandbox's cells, or those of a cube its rules read),
//! nor where the rules read other nodes' cubes or the clock (`NOW`: what
//! it gives changes with nothing the stamp follows). Values are the same for
//! every user (rules read no user), so they are kept once.
//!
//! One copy of a leaf: the leaves a consolidation keeps here are not also
//! left with the cube's rule kernels for the next query (`KeptCells`, which
//! held every rule cell that read another one, these as well); the kernels
//! look them up here (`KeptView`). Left with the kernels: the cells they
//! read below the leaves asked for, the totals they summed, the cells of
//! chains (a balance carried forward: kept apart, and many more), and the
//! leaves of reads that keep none here (rules that read the clock, cheap
//! blocks, none kept: `RuleLeafCacheMb` 0).
//!
//! Only the leaves a statement works out from more than stored cells and
//! numbers (`CStmt::settled`: worked out again as fast as looked up), of
//! blocks that took `tuning::KEPT_LEAF_NANOS` a leaf or more, and only from
//! reads: nothing is worked out ahead.
//!
//! The leaves worked out together (a part of a block of a consolidation)
//! are kept as a run, their addresses packed into 128 bits and sorted in
//! the store's order beside their values (24 bytes a leaf, and 2 to 4
//! more for a filter of which are kept: see `Filter`): a block's
//! leaves come in that order, and are looked for by walking the runs.
//! Leaves of small consolidations, a few at a time, go into one table of
//! the cube's instead (a run of each would be walked by every block).
//!
//! All cubes' leaves together are held within `tuning::KEPT_LEAVES_BYTES`
//! (`Server.RuleLeafCacheMb`; it follows what the databases hold unless
//! set). Past it, runs (and those tables) go in the order the cubes' caches
//! go past `Server.CacheMemoryMb`: those that took least to work out for
//! each byte they hold, over how long ago they were read, first; and a run
//! worth no more than the least of those kept is not put in.

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};

use parking_lot::Mutex;

use super::*;

/// Leaves worked out together, sorted by their packed addresses.
struct Run {
    id: u32,
    keys: Vec<u128>,
    values: Vec<f64>,
    /// What working them out took, in nanoseconds.
    cost_ns: u64,
    /// The tick of the cache clock they were last read at.
    used: AtomicU64,
}

impl Run {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Run>() + crate::heap::vec(&self.keys) + crate::heap::vec(&self.values)
    }

    fn first(&self) -> u128 {
        self.keys[0]
    }

    fn last(&self) -> u128 {
        self.keys[self.keys.len() - 1]
    }
}

/// Leaves kept a few at a time (see the module's note).
#[derive(Default)]
struct Loose {
    values: FxHashMap<u128, f64>,
    cost_ns: u64,
    used: AtomicU64,
}

/// Which leaves a cube may hold, a bit for each (by a hash of the packed
/// address, eight bits a leaf): a rule kernel asks of every cell it reads
/// whether it is kept (see `KeptView`), and most are not (each asked under
/// the lock, a balance carried forward over two months took 26 ms where it
/// took 20). Bits stay set when leaves go; the bits are made again, twice
/// as many, when the leaves outgrow them.
struct Filter {
    bits: Box<[AtomicU64]>,
    shift: u32,
}

impl Default for Filter {
    fn default() -> Self {
        Filter::for_leaves(0)
    }
}

impl Filter {
    fn for_leaves(n: usize) -> Filter {
        let bits = n.saturating_mul(8).next_power_of_two().max(64);
        Filter { bits: (0..bits / 64).map(|_| AtomicU64::new(0)).collect(), shift: 64 - bits.trailing_zeros() }
    }

    /// The leaves it is made for.
    fn leaves(&self) -> usize {
        self.bits.len() * 8
    }

    fn slot(&self, p: u128) -> (usize, u64) {
        let h = ((p as u64) ^ ((p >> 64) as u64).rotate_left(29)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> self.shift;
        ((h >> 6) as usize, 1 << (h & 63))
    }

    fn add(&self, p: u128) {
        let (w, b) = self.slot(p);
        self.bits[w].fetch_or(b, Relaxed);
    }

    fn may_hold(&self, p: u128) -> bool {
        let (w, b) = self.slot(p);
        self.bits[w].load(Relaxed) & b != 0
    }
}

/// The leaves kept of one cube.
#[derive(Default)]
struct Kept {
    /// What they are valid for: the rules' structure and dependency stamp,
    /// and the versions read (to tell an older reader from a newer one).
    at: Option<(u64, u64, u64, Box<[u64]>)>,
    /// How addresses are packed (in the store's order).
    packing: Option<Packing>,
    /// By their first address.
    runs: Vec<Run>,
    loose: Loose,
    /// Which of them it may hold.
    filter: Arc<Filter>,
    /// What they hold, in bytes (counted in `Store::held`).
    bytes: usize,
    /// Taken out of the store: a run put in by a reader that found it
    /// before is not (its bytes would be counted for nothing).
    gone: bool,
}

impl Kept {
    fn len(&self) -> usize {
        self.runs.iter().map(|r| r.keys.len()).sum::<usize>() + self.loose.values.len()
    }

    /// Counts its bytes again, and the store's with them.
    fn recount(&mut self, held: &AtomicUsize) {
        let bytes = self.runs.iter().map(Run::bytes).sum::<usize>()
            + crate::heap::vec(&self.runs)
            + crate::heap::map(&self.loose.values)
            + self.filter.bits.len() * 8;
        held.fetch_add(bytes, Relaxed);
        held.fetch_sub(self.bytes, Relaxed);
        self.bytes = bytes;
    }

    /// Takes the leaves out of the store's count, for good.
    fn let_go(&mut self, held: &AtomicUsize) {
        held.fetch_sub(self.bytes, Relaxed);
        *self = Kept { gone: true, ..Kept::default() };
    }
}

/// Kept leaves of cubes, by cube (its `instance`).
#[derive(Default)]
struct Store {
    cubes: Mutex<FxHashMap<u64, Arc<RwLock<Kept>>>>,
    /// Bytes held by every cube's kept leaves together.
    held: AtomicUsize,
    /// Held while leaves are let go (one at a time; a second waits for none).
    evicting: Mutex<()>,
}

/// The process's kept leaves.
static STORE: std::sync::LazyLock<Store> = std::sync::LazyLock::new(Store::default);
static NEXT_RUN: AtomicU32 = AtomicU32::new(1);

/// Most leaves of a run: the leaves of a block are kept in runs of this
/// many at most, each with its share of what the block took, so that a
/// small budget keeps some of a large block, and lets it go a part at a
/// time.
const RUN_LEAVES: usize = 1 << 15;
/// Fewer leaves than this go into the cube's table of loose leaves.
const RUN_LEAST: usize = 1 << 10;
/// What a leaf of a run takes (its packed address and its value).
const LEAF_BYTES: usize = 24;

fn of(cube: u64) -> Option<Arc<RwLock<Kept>>> {
    STORE.cubes.lock().get(&cube).cloned()
}

/// The bytes the leaves kept for a cube hold.
pub(crate) fn kept_leaves_bytes(cube: u64) -> usize {
    of(cube).map_or(0, |k| k.read().bytes)
}

/// The leaves kept for a cube, how many.
pub fn kept_leaves(cube: &Cube) -> usize {
    of(cube.instance()).map_or(0, |k| k.read().len())
}

/// The bytes the leaves kept for every cube hold together.
pub fn kept_leaves_held() -> usize {
    STORE.held.load(Relaxed)
}

/// Lets go of the leaves kept for a cube.
pub(crate) fn drop_kept_leaves(cube: u64) {
    let gone = STORE.cubes.lock().remove(&cube);
    if let Some(k) = gone {
        k.write().let_go(&STORE.held);
    }
}

/// Lets go of the leaves kept for cubes that are no more.
pub(super) fn forget(cubes: &FxHashSet<usize>) {
    let gone: Vec<Arc<RwLock<Kept>>> = {
        let mut kept = STORE.cubes.lock();
        let ids: Vec<u64> = kept.keys().copied().filter(|c| cubes.contains(&(*c as usize))).collect();
        ids.iter().filter_map(|c| kept.remove(c)).collect()
    };
    for k in gone {
        k.write().let_go(&STORE.held);
    }
}

/// The leaves kept of a cube for one structure and stamp, as the rule
/// kernels of a read at a snapshot look them up (`Kernel::leaf`): the
/// leaves a consolidation keeps here are not also left with the cube's
/// kernel cells (`KeptCells`), and a kernel that reads one of them (a
/// cell of another cube's rules, or of a later block) finds it here.
pub(super) struct KeptView {
    kept: Arc<RwLock<Kept>>,
    structure: u64,
    stamp: u64,
    packing: Packing,
    filter: Arc<Filter>,
}

/// The leaves kept of a cube, when any are kept for the structure and
/// stamp (see `KeptView`).
pub(super) fn kept_view(cube: u64, structure: u64, stamp: u64) -> Option<KeptView> {
    if tuning::kept_leaves_bytes() == 0 {
        return None;
    }
    let kept = of(cube)?;
    let (packing, filter) = {
        let k = kept.read();
        if !k.at.as_ref().is_some_and(|at| at.0 == structure && at.1 == stamp) || k.len() == 0 {
            return None;
        }
        (k.packing.clone()?, k.filter.clone())
    };
    Some(KeptView { kept, structure, stamp, packing, filter })
}

impl KeptView {
    /// The leaf's value, where it is kept for the structure and stamp.
    pub(super) fn get(&self, k: &[ElementId]) -> Option<f64> {
        let (p, over) = self.packing.pack(k);
        if over || !self.filter.may_hold(p) {
            return None;
        }
        let kept = self.kept.read();
        if !kept.at.as_ref().is_some_and(|at| at.0 == self.structure && at.1 == self.stamp) {
            return None;
        }
        // (The runs begun at or before it; they may overlap.)
        let begun = kept.runs.partition_point(|r| r.first() <= p);
        for run in kept.runs[..begun].iter().rev().filter(|r| r.last() >= p) {
            if let Ok(i) = run.keys.binary_search(&p) {
                run.used.store(crate::cube::cache_tick(), Relaxed);
                return Some(run.values[i]);
            }
        }
        let v = kept.loose.values.get(&p).copied();
        if v.is_some() {
            kept.loose.used.store(crate::cube::cache_tick(), Relaxed);
        }
        v
    }
}

/// Where the leaves a consolidation works out are looked for, and kept.
pub(super) struct Keeping {
    cube: u64,
    structure: u64,
    stamp: u64,
}

impl Keeping {
    /// For a consolidation of `cube` read now (`None`: nothing is kept).
    pub(super) fn new(model: &Model, cube: &Cube, compiled: &Compiled) -> Option<Keeping> {
        // (Rules whose every statement is worked out from stored cells and
        // numbers alone keep nothing; nor rules that read the clock, here or
        // in a cube they lead to, or that may read any cube: a leaf of
        // `NOW` kept was given a while later as it was.)
        if tuning::kept_leaves_bytes() == 0
            || !compiled.statements.iter().any(|s| !s.settled)
            || reach(model, cube, compiled).is_none_or(|r| r.clock)
            || !reads_here(model, cube, Some(compiled))
        {
            return None;
        }
        let stamp = dependency_stamp(model, cube, compiled);
        cacheable(stamp).then(|| Keeping {
            cube: cube.instance(),
            structure: rules_structure(model, cube, compiled),
            stamp,
        })
    }

    /// Sets the slots of the leaves kept (those `wanted`), and gives which
    /// they were (empty: none).
    pub(super) fn fill(
        &self,
        keys: &KeySet,
        block: std::ops::Range<usize>,
        wanted: &(dyn Fn(&[ElementId]) -> bool + Sync),
        out: &mut [f64],
    ) -> Vec<bool> {
        let started = std::time::Instant::now();
        let Some(kept) = of(self.cube) else { return Vec::new() };
        let kept = kept.read();
        if !kept.at.as_ref().is_some_and(|at| at.0 == self.structure && at.1 == self.stamp) {
            return Vec::new();
        }
        let Some(packing) = kept.packing.as_ref() else { return Vec::new() };
        let now = crate::cube::cache_tick();
        let loose = !kept.loose.values.is_empty();
        // The runs are walked beside the block: those begun by the address
        // at hand, and not ended before it, each from where it was left.
        let (mut next, mut active): (usize, Vec<(usize, usize)>) = (0, Vec::new());
        let mut read = vec![false; kept.runs.len()];
        let (mut found, mut hits, mut prev, mut loose_read) = (vec![false; out.len()], 0u64, 0u128, false);
        for (i, slot) in out.iter_mut().enumerate() {
            let k = keys.key(block.start + i);
            let (p, over) = packing.pack(&k);
            if over {
                continue;
            }
            if p < prev {
                // (Out of the store's order: the walk starts again.)
                next = 0;
                active.clear();
            }
            prev = p;
            while next < kept.runs.len() && kept.runs[next].first() <= p {
                active.push((next, 0));
                next += 1;
            }
            active.retain(|(r, _)| kept.runs[*r].last() >= p);
            let mut v = None;
            for (r, at) in active.iter_mut() {
                let run = &kept.runs[*r];
                *at += run.keys[*at..].partition_point(|x| *x < p);
                if run.keys.get(*at) == Some(&p) {
                    v = Some(run.values[*at]);
                    read[*r] = true;
                    break;
                }
            }
            if v.is_none() && loose {
                v = kept.loose.values.get(&p).copied();
                loose_read |= v.is_some();
            }
            let Some(v) = v else { continue };
            if !wanted(&k) {
                continue;
            }
            *slot = v;
            found[i] = true;
            hits += 1;
        }
        for (run, _) in kept.runs.iter().zip(&read).filter(|(_, read)| **read) {
            run.used.store(now, Relaxed);
        }
        if loose_read {
            kept.loose.used.store(now, Relaxed);
        }
        let ns = started.elapsed().as_nanos() as u64;
        stats::bump(|s| {
            s.rule_leaves_reused += hits;
            s.ns_kept_leaves += ns;
        });
        if hits == 0 {
            found.clear();
        }
        found
    }

    /// Keeps the rule leaves of the block worked out (not `found`, and
    /// `wanted`) that `took` to work out, when the cells the rules read
    /// are still as they were when the consolidation began.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn keep(
        &self,
        model: &Model,
        cube: &Cube,
        compiled: &Compiled,
        keys: &KeySet,
        block: std::ops::Range<usize>,
        values: &[f64],
        found: &[bool],
        wanted: &(dyn Fn(&[ElementId]) -> bool + Sync),
        took: std::time::Duration,
    ) {
        // Leaves worked out as fast as one is kept and looked up again are
        // not kept (a total of two million balances at 220 ns each took a
        // tenth longer for keeping them).
        let misses = values.len() - found.iter().filter(|f| **f).count();
        let took = took.as_nanos() as u64;
        if took < (misses as u64).saturating_mul(tuning::kept_leaf_nanos()) {
            return;
        }
        let _timed = Timed(std::time::Instant::now());
        let Ok(dims) = model.cube_dims(cube) else { return };
        let bits: Vec<u8> = dims
            .iter()
            .map(|d| (usize::BITS - d.id_capacity().saturating_sub(1).leading_zeros()).clamp(1, 32) as u8)
            .collect();
        let Some(packing) = Packing::new(dims.len(), Some(&bits)) else { return };
        let mut new: Vec<(u128, f64)> = Vec::new();
        let mut kept_here = Unsettled::new(compiled);
        for (i, v) in values.iter().enumerate() {
            if found.get(i).copied().unwrap_or(false) || !v.is_finite() {
                continue;
            }
            let k = keys.key(block.start + i);
            if !kept_here.at(&k) || !wanted(&k) {
                continue;
            }
            if let (p, false) = packing.pack(&k) {
                new.push((p, *v));
            }
        }
        stats::bump(|s| s.rule_leaves_computed += new.len() as u64);
        let budget = tuning::kept_leaves_bytes();
        if new.is_empty() || RUN_LEAVES.min(new.len()).saturating_mul(LEAF_BYTES) > budget / 2 {
            return;
        }
        // (A write meanwhile: the values may be of either side of it.)
        if dependency_stamp(model, cube, compiled) != self.stamp {
            return;
        }
        let version = cube.read_version();
        let deps: Box<[u64]> = dependency_versions(model, cube, compiled).into();
        if crate::cube::is_private_version(version) || deps.iter().any(|v| crate::cube::is_private_version(*v)) {
            return;
        }
        let at = (self.structure, self.stamp, version, deps);
        let n = new.len() as u64;
        for part in new.chunks(RUN_LEAVES) {
            let cost = took.saturating_mul(part.len() as u64) / n;
            STORE.put(self.cube, &at, &packing, part.to_vec(), cost, budget);
        }
    }
}

/// Whether a leaf's first statement is one whose leaves are kept (see
/// `CStmt::settled`). The statement of a cell follows from its elements at
/// the places the statements' areas name alone, and the leaves of a block
/// come in the store's order, the last place first: the answer for the
/// leaf before is given again while those elements are the same (asked
/// of every leaf, a total of 900,000 leaves of a statement over stored
/// cells spent 11 ms of its 145 finding out that none was kept).
struct Unsettled<'a> {
    compiled: &'a Compiled,
    places: Vec<usize>,
    last: Option<(Vec<ElementId>, bool)>,
}

impl<'a> Unsettled<'a> {
    fn new(compiled: &'a Compiled) -> Self {
        let mut places: Vec<usize> = compiled.statements.iter().flat_map(|s| s.area.iter().map(|(p, _)| *p)).collect();
        places.sort_unstable();
        places.dedup();
        Unsettled { compiled, places, last: None }
    }

    fn at(&mut self, k: &[ElementId]) -> bool {
        if let Some((was, answer)) = &self.last {
            if self.places.iter().zip(was).all(|(p, e)| k[*p] == *e) {
                return *answer;
            }
        }
        let answer = statement_for(self.compiled, k, CellKind::Numeric).is_some_and(|s| !s.settled);
        self.last = Some((self.places.iter().map(|p| k[*p]).collect(), answer));
        answer
    }
}

/// Adds the time since it began to `ns_kept_leaves` when dropped.
struct Timed(std::time::Instant);

impl Drop for Timed {
    fn drop(&mut self) {
        let ns = self.0.elapsed().as_nanos() as u64;
        stats::bump(|s| s.ns_kept_leaves += ns);
    }
}

/// What leaves of `bytes` that took `cost` nanoseconds to work out, last
/// read at tick `used`, are worth keeping at tick `now`: what each byte
/// took, divided by how many ticks ago they were read (one more).
fn worth(now: u64, bytes: usize, cost: u64, used: u64) -> f64 {
    cost as f64 / bytes.max(1) as f64 / (now.saturating_sub(used) as f64 + 1.0)
}

/// What can be let go: a run (by its id) or a cube's loose leaves (0).
type Part = u32;
const LOOSE: Part = 0;

impl Store {
    /// Keeps leaves worked out together for a cube (packed by `packing`),
    /// for `at` (see `Kept::at`), and lets others go past the budget.
    fn put(
        &self,
        cube: u64,
        at: &(u64, u64, u64, Box<[u64]>),
        packing: &Packing,
        mut new: Vec<(u128, f64)>,
        cost_ns: u64,
        budget: usize,
    ) {
        if new.is_empty() {
            return;
        }
        let entry = self.cubes.lock().entry(cube).or_default().clone();
        let same = |kept: &Kept| kept.at.as_ref().is_some_and(|was| was.0 == at.0 && was.1 == at.1);
        {
            let mut kept = entry.write();
            if kept.gone {
                return;
            }
            if !same(&kept) {
                // A reader of older cells keeps nothing over newer ones.
                let older = kept.at.as_ref().is_some_and(|was| {
                    was.0 == at.0
                        && was.2 >= at.2
                        && was.3.len() == at.3.len()
                        && was.3.iter().zip(at.3.iter()).all(|(was, is)| was >= is)
                });
                if older {
                    return;
                }
                self.held.fetch_sub(kept.bytes, Relaxed);
                *kept = Kept { at: Some(at.clone()), packing: Some(packing.clone()), ..Kept::default() };
            }
        }
        // Past the budget, leaves worth no more than the least of those kept
        // are not put in: they would be the first to go, and putting them in
        // to let them go again (or others of the same worth) costs time and
        // saves none.
        let bytes = new.len() * LEAF_BYTES;
        let now = crate::cube::cache_tick();
        if self.held.load(Relaxed) + bytes > budget
            && self.least_worth(now).is_some_and(|least| worth(now, bytes, cost_ns, now) <= least)
        {
            return;
        }
        if !new.is_sorted_by(|a, b| a.0 < b.0) {
            new.sort_unstable_by_key(|(k, _)| *k);
            new.dedup_by_key(|(k, _)| *k);
        }
        {
            let mut kept = entry.write();
            if kept.gone || !same(&kept) {
                return;
            }
            for (p, _) in &new {
                kept.filter.add(*p);
            }
            if new.len() < RUN_LEAST {
                let loose = &mut kept.loose;
                loose.values.extend(new);
                loose.cost_ns = loose.cost_ns.saturating_add(cost_ns);
                loose.used.store(now, Relaxed);
            } else {
                let (keys, values): (Vec<u128>, Vec<f64>) = new.into_iter().unzip();
                let id = NEXT_RUN.fetch_add(1, Relaxed).max(LOOSE + 1);
                let run = Run { id, keys, values, cost_ns, used: AtomicU64::new(now) };
                let place = kept.runs.partition_point(|r| r.first() <= run.first());
                kept.runs.insert(place, run);
            }
            let len = kept.len();
            if len > kept.filter.leaves() {
                let filter = Filter::for_leaves(len * 2);
                kept.runs
                    .iter()
                    .flat_map(|r| r.keys.iter())
                    .chain(kept.loose.values.keys())
                    .for_each(|p| filter.add(*p));
                kept.filter = Arc::new(filter);
            }
            kept.recount(&self.held);
        }
        if self.held.load(Relaxed) > budget {
            self.evict(budget / 10 * 9);
        }
    }

    /// What each cube holds that can be let go: (cube, part, bytes, cost,
    /// tick last read).
    fn parts(&self) -> Vec<(u64, Part, usize, u64, u64)> {
        let cubes: Vec<(u64, Arc<RwLock<Kept>>)> = self.cubes.lock().iter().map(|(c, k)| (*c, k.clone())).collect();
        let mut out = Vec::new();
        for (cube, k) in cubes {
            let k = k.read();
            for r in &k.runs {
                out.push((cube, r.id, r.bytes(), r.cost_ns, r.used.load(Relaxed)));
            }
            if !k.loose.values.is_empty() {
                let l = &k.loose;
                out.push((cube, LOOSE, crate::heap::map(&l.values), l.cost_ns, l.used.load(Relaxed)));
            }
        }
        out
    }

    /// The order parts are let go in: by what each byte of them took to work
    /// out, divided by how many ticks of the cache clock ago they were last
    /// read (one more), least first; of two alike, the one put in first.
    fn eviction_order(now: u64, parts: &mut [(u64, Part, usize, u64, u64)]) {
        let of = |&(_, _, bytes, cost, used): &(u64, Part, usize, u64, u64)| worth(now, bytes, cost, used);
        parts.sort_by(|a, b| of(a).total_cmp(&of(b)).then(a.1.cmp(&b.1)));
    }

    /// The least worth of the parts kept (see `worth`).
    fn least_worth(&self, now: u64) -> Option<f64> {
        self.parts().iter().map(|&(_, _, bytes, cost, used)| worth(now, bytes, cost, used)).min_by(f64::total_cmp)
    }

    /// Lets parts go, least worth first, until the leaves of every cube hold
    /// `target` bytes or fewer.
    fn evict(&self, target: usize) {
        let Some(_one) = self.evicting.try_lock() else { return };
        let now = crate::cube::cache_tick();
        let mut parts = self.parts();
        Self::eviction_order(now, &mut parts);
        let mut over = self.held.load(Relaxed).saturating_sub(target);
        let mut going: FxHashMap<u64, FxHashSet<Part>> = FxHashMap::default();
        for (cube, part, bytes, _, _) in parts {
            if over == 0 {
                break;
            }
            going.entry(cube).or_default().insert(part);
            over = over.saturating_sub(bytes);
        }
        for (cube, parts) in going {
            let Some(entry) = self.cubes.lock().get(&cube).cloned() else { continue };
            let mut k = entry.write();
            k.runs.retain(|r| !parts.contains(&r.id));
            if parts.contains(&LOOSE) {
                k.loose = Loose::default();
            }
            if k.runs.is_empty() && k.loose.values.is_empty() {
                k.let_go(&self.held);
                drop(k);
                let mut kept = self.cubes.lock();
                if kept.get(&cube).is_some_and(|e| Arc::ptr_eq(e, &entry)) {
                    kept.remove(&cube);
                }
                continue;
            }
            k.recount(&self.held);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parts go by what each byte took to work out over how long ago it
    /// was read: the cheapest a byte first; of two alike, the one read
    /// longer ago; of two read together, the one put in first.
    #[test]
    fn parts_go_by_cost_a_byte_and_age() {
        let mut p = vec![
            (1, 1, 1000, 5_000_000, 10), // 5,000 ns a byte, read now
            (1, 2, 1000, 50_000, 10),    // 50 a byte
            (2, 3, 4000, 200_000, 10),   // 50 a byte, put in later
            (2, 4, 1000, 5_000_000, 1),  // 5,000 a byte, read ten ticks ago: 500
        ];
        Store::eviction_order(10, &mut p);
        assert_eq!(p.iter().map(|x| x.1).collect::<Vec<_>>(), vec![2, 3, 4, 1]);
    }

    fn packing() -> Packing {
        Packing::new(3, None).unwrap()
    }

    /// Leaves `from..from + n` of a cube of three dimensions, packed.
    fn leaves(from: u32, n: u32) -> Vec<(u128, f64)> {
        let p = packing();
        (from..from + n).map(|i| (p.pack(&[i, 7, 9]).0, f64::from(i))).collect()
    }

    fn at(stamp: u64, version: u64) -> (u64, u64, u64, Box<[u64]>) {
        (1, stamp, version, vec![version].into_boxed_slice())
    }

    /// The leaves of a store stay within its budget as runs are put in:
    /// past it, those that cost least a byte go, or are not put in (here,
    /// a cube's cheap leaves before another cube's dear ones, put in before
    /// them); leaves kept for one stamp are let go when leaves of a newer
    /// one are put in, and not when those of an older reader are; what the
    /// store counts is what its cubes hold.
    #[test]
    fn a_store_keeps_within_its_budget_letting_the_cheapest_go() {
        let store = Store::default();
        let budget = 1 << 20;
        let len = |c: u64| store.cubes.lock().get(&c).map_or(0, |k| k.read().len());
        let counted = || store.cubes.lock().values().map(|k| k.read().bytes).sum::<usize>();
        // Dear leaves of cube 1, then cheap ones of cube 2: more than fit.
        for round in 0..4u32 {
            store.put(1, &at(10, 5), &packing(), leaves(round * 4000, 4000), 50_000_000, budget);
        }
        for round in 0..10u32 {
            store.put(2, &at(20, 5), &packing(), leaves(round * 4000, 4000), 1_000, budget);
            assert!(store.held.load(Relaxed) <= budget, "{} held", store.held.load(Relaxed));
        }
        assert_eq!(len(1), 16_000, "the dear leaves stay");
        let cheap = len(2);
        assert!(cheap < 40_000 && cheap > 0, "the cheap ones not all kept: {cheap}");
        assert_eq!(counted(), store.held.load(Relaxed));
        // A dearer cube's leaves push cheap ones out.
        store.put(3, &at(30, 5), &packing(), leaves(0, 8_000), 900_000_000, budget);
        assert_eq!(len(3), 8_000);
        assert!(len(2) < cheap, "{} of {cheap}", len(2));
        assert_eq!(len(1), 16_000);
        assert!(store.held.load(Relaxed) <= budget);
        // A few leaves at a time go into one table, and are counted.
        for i in 0..50 {
            store.put(1, &at(10, 5), &packing(), leaves(100_000 + i * 10, 10), 50_000_000, budget);
        }
        assert_eq!(len(1), 16_500);
        assert_eq!(counted(), store.held.load(Relaxed));
        // Leaves of an older reader do not replace newer ones; a newer
        // reader's do.
        store.put(1, &at(11, 4), &packing(), leaves(0, 10), 50_000_000, budget);
        assert_eq!(len(1), 16_500);
        assert_eq!(store.cubes.lock()[&1].read().at.as_ref().unwrap().1, 10);
        store.put(1, &at(12, 6), &packing(), leaves(0, 10), 50_000_000, budget);
        assert_eq!(len(1), 10);
        assert_eq!(counted(), store.held.load(Relaxed));
    }

    /// Every leaf kept is among those the filter may hold, as leaves are
    /// put in and the filter is made again larger; few others are.
    #[test]
    fn the_filter_holds_every_leaf_kept() {
        let store = Store::default();
        for round in 0..20u32 {
            store.put(1, &at(10, 5), &packing(), leaves(round * 700, 700), 50_000_000, 1 << 30);
        }
        let kept = store.cubes.lock()[&1].clone();
        let kept = kept.read();
        assert_eq!(kept.len(), 14_000);
        assert!(leaves(0, 14_000).iter().all(|(p, _)| kept.filter.may_hold(*p)));
        let others = leaves(1_000_000, 10_000).iter().filter(|(p, _)| kept.filter.may_hold(*p)).count();
        assert!(others < 2_500, "{others} of 10,000 others");
    }
}
