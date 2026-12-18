//! The sets of candidate keys kept from one read to the next: by statement
//! and region, as last worked out per cube, and brought up to date from the
//! cells written since.

use super::*;

/// A non-zero set as last computed in full or brought up to date, with the
/// data versions it holds for: of the cube, and of every cube its rules
/// lead to (by address).
pub(in crate::rules) struct Latest {
    pub(in crate::rules) versions: Vec<(usize, u64)>,
    /// The set as `NZ_CACHE` holds it: let go with it when its budget
    /// pushes it out (held here, the sets the 256 MB budget had let go
    /// stayed, 1,024 of any size: memory audit 3).
    pub(in crate::rules) keys: std::sync::Weak<KeySet>,
    /// Cells that went to zero since the set was computed in full: it only
    /// grows until then (a superset stays sound, its extra cells evaluate
    /// to zero).
    pub(in crate::rules) stale: usize,
}

/// Sets kept to be brought up to date, by cube, structure, region and
/// `dense`.
pub(in crate::rules) static NZ_LATEST: std::sync::LazyLock<
    parking_lot::RwLock<FxHashMap<(usize, u64, u64, bool), Latest>>,
> = std::sync::LazyLock::new(Default::default);
pub(in crate::rules) const NZ_LATEST_ENTRIES: usize = 1024;
/// Most changed cells per cube a set is brought up to date from.
pub(in crate::rules) const DELTA_CELLS: usize = 1 << 16;
/// Cells gone to zero a set may carry before it is computed in full again
/// (or a quarter of its size, if more).
pub(in crate::rules) const STALE_CELLS: usize = 4096;

/// While a set is brought up to date: the cells that became non-zero since
/// it was computed, per cube (by address). The set computations then give
/// the additions those cells lead to instead of whole sets: every operation
/// on the way (unions, substitutions, mappings between cubes, fixpoints)
/// takes each cell from one source cell, so the additions of the new cells
/// are all there is to add.
pub(in crate::rules) struct Delta {
    pub(in crate::rules) added: FxHashMap<usize, Arc<KeySet>>,
    /// Additions worked out so far, by cube, region and `dense`.
    pub(in crate::rules) sets: FxHashMap<(usize, u64, bool), Option<Arc<KeySet>>>,
    /// A fixpoint did not converge: the set is computed in full instead.
    pub(in crate::rules) failed: bool,
    /// Follow every cell the statements read (where a change can change a
    /// value) instead of where they can be non-zero.
    pub(in crate::rules) dependency: bool,
}

thread_local! {
    pub(in crate::rules) static DELTA: std::cell::RefCell<Option<Delta>> = const { std::cell::RefCell::new(None) };
}

pub(in crate::rules) fn delta_mode() -> bool {
    DELTA.with(|d| d.borrow().is_some())
}

/// Ends delta mode when dropped (errors included).
pub(in crate::rules) struct DeltaGuard;

impl Drop for DeltaGuard {
    fn drop(&mut self) {
        DELTA.with(|d| *d.borrow_mut() = None);
    }
}

/// The cube and every cube its rules lead to, with the data versions this
/// thread reads. `None` when they cannot be followed (cube names are
/// computed, or cells are read from other nodes).
pub(in crate::rules) fn data_versions<'m>(
    model: &'m Model,
    cube: &'m Cube,
    compiled: Option<&Compiled>,
) -> Option<Vec<(&'m Cube, u64)>> {
    if !reads_here(model, cube, compiled) {
        return None;
    }
    let mut out = vec![(cube, cube.read_version())];
    if let Some(c) = compiled {
        for name in &reach(model, cube, c)?.cubes {
            if let Ok(other) = model.cube(name) {
                let other: &Cube = other;
                if !std::ptr::eq(other, cube) {
                    out.push((other, other.read_version()));
                }
            }
        }
    }
    Some(out)
}

/// The last set computed for the same cube, structure and region, with the
/// cells that became non-zero since added (through the rules, as far as
/// they lead). `None` when there is none, the change logs do not reach back
/// to it, or too much changed.
pub(in crate::rules) fn updated_set(
    model: &Model,
    cube: &Cube,
    compiled: Option<&Compiled>,
    dims: &[Arc<Dimension>],
    region: &Region,
    key: &NzKey,
    now: &[(&Cube, u64)],
) -> Result<Option<Arc<KeySet>>> {
    let slot = (key.cube, key.generation, key.region, key.dense);
    let Some((then, keys, mut stale)) =
        NZ_LATEST.read().get(&slot).and_then(|l| Some((l.versions.clone(), l.keys.upgrade()?, l.stale)))
    else {
        return Ok(None);
    };
    if then.len() != now.len() {
        return Ok(None);
    }
    // A condition that reads cells holds elsewhere after a cell has gone
    // from one value to another: nothing became non-zero for it to show.
    let conditions = compiled.is_some_and(|c| reach(model, cube, c).is_none_or(|r| r.cell_conditions));
    let mut added: FxHashMap<usize, Arc<KeySet>> = FxHashMap::default();
    for ((address, was), (c, is)) in then.iter().zip(now) {
        if *address != c.instance() as usize || is < was {
            return Ok(None);
        }
        if is == was {
            continue;
        }
        if conditions {
            return Ok(None);
        }
        let Some(changed) = c.changed_cells(*was, *is, DELTA_CELLS) else { return Ok(None) };
        let mut flat: Vec<ElementId> = Vec::new();
        let mut arity = 0;
        c.with_store(|store| {
            for (k, old) in &changed {
                arity = k.len();
                if *old == 0.0 {
                    flat.extend_from_slice(k);
                } else if store.get_number(k) == 0.0 {
                    stale += 1;
                }
            }
        });
        if !flat.is_empty() {
            added.insert(*address, Arc::new(KeySet::from_flat(arity, flat)));
        }
    }
    if stale > STALE_CELLS.max(keys.len() / 4) {
        return Ok(None);
    }
    let out = if added.is_empty() {
        // Non-zero keys stay valid across in-place non-zero value edits,
        // so drop any carried stored values from the earlier data version.
        if keys.carried().is_some() {
            NZ_CACHE.write().give_up(slot, &keys);
            let mut k = match Arc::try_unwrap(keys) {
                Ok(k) => k,
                Err(shared) => (*shared).clone(),
            };
            k.clear_carried();
            Arc::new(k)
        } else {
            keys
        }
    } else {
        DELTA.with(|d| {
            *d.borrow_mut() = Some(Delta { added, sets: FxHashMap::default(), failed: false, dependency: false })
        });
        let guard = DeltaGuard;
        let more = nonzero_keys(model, cube, compiled, dims, region, 0, key.dense)?;
        let failed = DELTA.with(|d| d.borrow().as_ref().is_none_or(|d| d.failed));
        drop(guard);
        match more {
            Some(more) if !failed => {
                if more.is_empty() {
                    if keys.carried().is_some() {
                        NZ_CACHE.write().give_up(slot, &keys);
                        let mut k = match Arc::try_unwrap(keys) {
                            Ok(k) => k,
                            Err(shared) => (*shared).clone(),
                        };
                        k.clear_carried();
                        Arc::new(k)
                    } else {
                        keys
                    }
                } else {
                    let mut more = Arc::try_unwrap(more).unwrap_or_else(|shared| (*shared).clone());
                    more.clear_carried();
                    // (Taken over where no reader holds it: the older set is
                    // then not copied to add a few cells to it. The cache
                    // kept it for the version before, so it was copied at
                    // every update and both versions held, memory audit 26:
                    // a query of that version that asks for it later works
                    // it out again.)
                    NZ_CACHE.write().give_up(slot, &keys);
                    let mut keys = match Arc::try_unwrap(keys) {
                        Ok(keys) => {
                            stats::bump(|s| s.nonzero_updates_in_place += 1);
                            keys
                        }
                        Err(shared) => (*shared).clone(),
                    };
                    keys.clear_carried();
                    Arc::new(keys.union(more))
                }
            }
            _ => return Ok(None),
        }
    };
    stats::bump(|s| s.nonzero_updates += 1);
    NZ_LATEST.write().insert(
        slot,
        Latest {
            versions: now.iter().map(|(c, v)| (c.instance() as usize, *v)).collect(),
            keys: Arc::downgrade(&out),
            stale,
        },
    );
    Ok(Some(out))
}

/// The cells of a cube inside a region that became non-zero (delta mode).
pub(in crate::rules) fn added_keys(cube: &Cube, region: &Region) -> KeySet {
    let address = cube.instance() as usize;
    let Some(added) = DELTA.with(|d| d.borrow().as_ref().and_then(|d| d.added.get(&address).cloned())) else {
        return KeySet::empty(region.len());
    };
    let mut keys = (*added).clone();
    keys.retain(|k| k.iter().zip(region).all(|(e, r)| r.as_ref().is_none_or(|s| s.contains(e))));
    keys
}

/// A non-zero set being computed (see `nonzero_keys`).
pub(in crate::rules) struct Frame {
    pub(in crate::rules) key: (usize, u64, bool),
    /// The region, per position (see `region_parts`).
    pub(in crate::rules) parts: Vec<u64>,
    /// Whether the region constrains each position to at most one element
    /// (e.g. a pinned measure).
    pub(in crate::rules) single: Vec<bool>,
    pub(in crate::rules) approx: Option<Arc<KeySet>>,
    pub(in crate::rules) reentered: bool,
}

/// Most rounds of a self-referencing non-zero set before it is treated as
/// unbounded.
pub(in crate::rules) const MAX_FIXPOINT_ROUNDS: usize = 1_000;
/// Time a self-referencing non-zero set may take to converge (long
/// roll-forwards add a period per round) before it is treated as unbounded.
pub(in crate::rules) const FIXPOINT_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// Memoized non-zero sets (see `nonzero_keys`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(in crate::rules) struct NzKey {
    pub(in crate::rules) cube: usize,
    pub(in crate::rules) generation: u64,
    pub(in crate::rules) stamp: u64,
    pub(in crate::rules) region: u64,
    pub(in crate::rules) dense: bool,
}

pub(in crate::rules) const NZ_CACHE_ENTRIES: usize = 4096;
/// Sets of at least this many cells are kept when the cache is full.
pub(in crate::rules) const NZ_CACHE_LARGE: usize = 1 << 14;

thread_local! {
    /// Non-zero sets being computed on this thread, innermost last.
    pub(in crate::rules) static IN_PROGRESS: std::cell::RefCell<Vec<Frame>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The parts of an intersection chosen to bound it (a mask of their
    /// indices), by node and region,
    /// while a computation is in progress.
    pub(in crate::rules) static CHOICES: std::cell::RefCell<FxHashMap<(usize, u64), u64>> = std::cell::RefCell::new(FxHashMap::default());
    /// Sets whose approximation was used since a frame started.
    pub(in crate::rules) static FRAMES_USED: std::cell::RefCell<Vec<(usize, u64, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// (A reader-writer lock: sets are looked up under the read lock.)
pub(in crate::rules) static NZ_CACHE: std::sync::LazyLock<parking_lot::RwLock<NzCache>> =
    std::sync::LazyLock::new(Default::default);

/// The cells each leaf statement gave in a part of its area, by cube,
/// rules, data, statement and the part (see `nonzero_keys_uncached`).
pub(in crate::rules) static STATEMENT_SETS: std::sync::LazyLock<parking_lot::RwLock<KeptSets>> =
    std::sync::LazyLock::new(Default::default);

/// The stamp of a set kept now, and the clock moved past it: a set asked
/// for after this takes the clock, newer than every set kept before.
fn stamp(clock: &mut u64) -> AtomicU64 {
    *clock += 1;
    let now = *clock;
    *clock += 1;
    AtomicU64::new(now)
}

/// Sets kept by key within a number of them and of bytes: past either, the
/// ones asked for longest ago go. (The statement sets were let go all at
/// once, and their bytes summed over all of them at every set kept.)
#[derive(Default)]
pub(in crate::rules) struct KeptSets {
    sets: FxHashMap<NzKey, (Option<Arc<KeySet>>, AtomicU64)>,
    /// Moved as sets are kept (see `stamp`); a set asked for takes it.
    clock: u64,
    bytes: usize,
}

impl KeptSets {
    /// A kept set, which counts as used now.
    /// (Under the cache's read lock: the clock is not moved, the set's
    /// stamp is set to it, and written only when it was older. Moved for
    /// every set asked for, the clock was one more write every reader of
    /// the process made to one place.)
    pub(in crate::rules) fn get(&self, key: &NzKey) -> Option<Option<Arc<KeySet>>> {
        let (set, used) = self.sets.get(key)?;
        if used.load(Ordering::Relaxed) != self.clock {
            used.store(self.clock, Ordering::Relaxed);
        }
        Some(set.clone())
    }

    pub(in crate::rules) fn bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(test)]
    pub(in crate::rules) fn len(&self) -> usize {
        self.sets.len()
    }

    fn remove(&mut self, key: &NzKey) {
        if let Some((Some(gone), _)) = self.sets.remove(key) {
            self.bytes -= gone.bytes();
        }
    }

    /// Keeps a set: with it there are `most` sets at most, of `budget`
    /// bytes together.
    pub(in crate::rules) fn insert(&mut self, key: NzKey, set: Option<Arc<KeySet>>, most: usize, budget: usize) {
        self.remove(&key);
        let more = set.as_ref().map_or(0, |k| k.bytes());
        if self.sets.len() >= most || self.bytes + more > budget {
            let mut by_use: Vec<(u64, NzKey)> =
                self.sets.iter().map(|(k, (_, used))| (used.load(Ordering::Relaxed), k.clone())).collect();
            by_use.sort_unstable_by_key(|(used, _)| *used);
            // (Room for a quarter more of either before the next sort.)
            for (_, k) in by_use {
                if self.sets.len() < most - most / 4 && self.bytes + more <= budget - budget / 4 {
                    break;
                }
                self.remove(&k);
            }
        }
        let used = stamp(&mut self.clock);
        self.bytes += more;
        self.sets.insert(key, (set, used));
    }

    pub(super) fn forget(&mut self, cubes: &FxHashSet<usize>) {
        self.sets.retain(|k, _| !cubes.contains(&k.cube));
        self.bytes = self.sets.values().filter_map(|(set, _)| set.as_ref()).map(|k| k.bytes()).sum();
    }
}

/// Cubes that are no more, whose kept sets are still to be let go of.
static DROPPED: parking_lot::Mutex<Vec<usize>> = parking_lot::Mutex::new(Vec::new());

/// Notes that a cube is no more (takes no lock but the list's own: it is
/// called as the cube is dropped, wherever that is).
pub(crate) fn cube_dropped(instance: u64) {
    DROPPED.lock().push(instance as usize);
}

/// Lets go of what is kept about the cubes dropped since last asked: by
/// the keeper of the cache budget on its rounds, and as a database closes.
/// (Not under a lock of the caches.)
pub(crate) fn forget_dropped() {
    let dropped = std::mem::take(&mut *DROPPED.lock());
    if !dropped.is_empty() {
        forget_cubes(&dropped.into_iter().collect());
    }
}

/// Lets go of everything kept about cubes that are no more (those of a
/// database that was closed): by the numbers of their instances.
pub(crate) fn forget_cubes(cubes: &FxHashSet<usize>) {
    if cubes.is_empty() {
        return;
    }
    {
        let mut cache = NZ_CACHE.write();
        cache.sets.retain(|k, _| !cubes.contains(&k.cube));
        cache.bytes = cache.sets.values().filter_map(|(set, _)| set.as_ref()).map(|k| k.bytes()).sum();
        cache.stamps.retain(|k, _| !cubes.contains(&k.0));
        cache.wide.retain(|w| !cubes.contains(&w.key.cube));
    }
    NZ_LATEST.write().retain(|k, _| !cubes.contains(&k.0));
    STATEMENT_SETS.write().forget(cubes);
    OPEN_SCANS.lock().retain(|k, _| !cubes.contains(&k.0));
    super::eval::CONSOLIDATED_KEPT.each_mut(|m| m.retain(|k, _| !cubes.contains(&k.cube)));
    crate::rules::leaves::forget(cubes);
}

/// Statement sets kept before they are let go.
pub(in crate::rules) const STATEMENT_SETS_KEPT: usize = 1024;

/// Versions of the data a set is kept for at once: queries on snapshots a
/// write apart share theirs, and a stream of writes does not leave a copy
/// of the set behind per write (a set of a large cube is tens of MB; kept
/// per version until the cache was cleared at its entry count, a cube read
/// after every write to a cube its rules read held gigabytes).
pub(in crate::rules) const NZ_VERSIONS_KEPT: usize = 2;

/// The memoized non-zero sets.
#[derive(Default)]
pub(in crate::rules) struct NzCache {
    /// Each set with when it was last asked for (`clock` then).
    sets: FxHashMap<NzKey, (Option<Arc<KeySet>>, AtomicU64)>,
    /// Moved as sets are kept (see `stamp`); a set asked for takes it.
    clock: u64,
    /// The bytes of the sets, kept as they come and go (summed over all of
    /// them at every insert before).
    bytes: usize,
    /// The versions (stamps) each set is kept for, oldest first, by cube,
    /// structure, region and `dense`.
    pub(in crate::rules) stamps: FxHashMap<(usize, u64, u64, bool), Vec<u64>>,
    /// The sets that took long to list, with their regions, newest last: a
    /// set of a region inside one of them is its cells there (the years of
    /// a total were each listed again from the sources, a quarter of a
    /// second apiece, where the total's set held all of them).
    pub(in crate::rules) wide: std::collections::VecDeque<WideSet>,
}

/// A set of `NzCache::sets` with its region (see `NzCache::wide`). It does
/// not keep the set: it goes when the cache lets go of it.
pub(in crate::rules) struct WideSet {
    pub(in crate::rules) key: NzKey,
    pub(in crate::rules) parts: Vec<u64>,
    pub(in crate::rules) region: Region,
    pub(in crate::rules) keys: std::sync::Weak<KeySet>,
}

/// Wide sets kept (each is tested position by position).
pub(in crate::rules) const NZ_WIDE_SETS: usize = 64;
/// Tests of a cell at a position a wide set is gone through with for any
/// region inside it (a fraction of a millisecond).
pub(in crate::rules) const NZ_WIDE_TESTS: usize = 1 << 16;
/// The share of a wide region from which a region inside it takes its
/// cells from the wide set whatever its size.
pub(in crate::rules) const NZ_WIDE_SHARE: f64 = 1.0 / 64.0;

impl NzCache {
    /// A kept set, which counts as used now.
    /// (Under the cache's read lock: the clock is not moved, the set's
    /// stamp is set to it, and written only when it was older. Moved for
    /// every set asked for, the clock was one more write every reader of
    /// the process made to one place.)
    pub(in crate::rules) fn get(&self, key: &NzKey) -> Option<Option<Arc<KeySet>>> {
        let (set, used) = self.sets.get(key)?;
        if used.load(Ordering::Relaxed) != self.clock {
            used.store(self.clock, Ordering::Relaxed);
        }
        Some(set.clone())
    }

    /// Bytes of the sets kept.
    pub(in crate::rules) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(in crate::rules) fn len(&self) -> usize {
        self.sets.len()
    }

    fn remove(&mut self, key: &NzKey) {
        if let Some((Some(gone), _)) = self.sets.remove(key) {
            self.bytes -= gone.bytes();
        }
    }

    /// Lets go of `keys`, kept for versions of the cube, structure, region
    /// and `dense` of `slot`, where nothing but the cache and the caller
    /// holds it (the caller is to take it over).
    pub(in crate::rules) fn give_up(&mut self, slot: (usize, u64, u64, bool), keys: &Arc<KeySet>) {
        let Some(stamps) = self.stamps.get(&slot) else { return };
        let held: Vec<NzKey> = stamps
            .iter()
            .map(|&stamp| NzKey { cube: slot.0, generation: slot.1, stamp, region: slot.2, dense: slot.3 })
            .filter(|k| self.sets.get(k).is_some_and(|(set, _)| set.as_ref().is_some_and(|s| Arc::ptr_eq(s, keys))))
            .collect();
        if held.is_empty() || Arc::strong_count(keys) != held.len() + 1 {
            return;
        }
        for k in &held {
            self.remove(k);
        }
        if let Some(stamps) = self.stamps.get_mut(&slot) {
            stamps.retain(|s| !held.iter().any(|k| k.stamp == *s));
        }
    }

    pub(in crate::rules) fn keep_wide(&mut self, key: &NzKey, parts: Vec<u64>, region: &Region, keys: &Arc<KeySet>) {
        self.wide.retain(|w| w.keys.strong_count() > 0);
        if self.wide.len() >= NZ_WIDE_SETS {
            self.wide.pop_front();
        }
        self.wide.push_back(WideSet { key: key.clone(), parts, region: region.clone(), keys: Arc::downgrade(keys) });
    }

    /// The smallest kept set of the same cube, rules and data whose region
    /// holds `region`, with that region's positions and their fingerprints.
    /// Not a large set for a small share of its region: a ledger reading
    /// sales per month and company asks for 1,500 regions of a few hundred
    /// cells inside one of 300,000, each listed in a fraction of the time
    /// it takes to go through the wide set (the query took twice as long).
    pub(in crate::rules) fn around(
        wide: Vec<(Arc<KeySet>, Region, Vec<u64>)>,
        parts: &[u64],
        region: &Region,
    ) -> Option<(Arc<KeySet>, Vec<(Option<Arc<FxHashSet<ElementId>>>, u64)>)> {
        let holds = |w: &(Arc<KeySet>, Region, Vec<u64>)| {
            let (_, w_region, w_parts) = w;
            w_region.iter().zip(w_parts).zip(region.iter().zip(parts)).all(|((wide, wp), (mine, mp))| {
                match (wide, mine) {
                    _ if wp == mp => true,
                    (None, _) => true,
                    (Some(_), None) => false,
                    (Some(wide), Some(mine)) => mine.len() <= wide.len() && mine.iter().all(|e| wide.contains(e)),
                }
            })
        };
        wide.into_iter()
            .filter(|w| holds(w))
            .filter(|(keys, w_region, w_parts)| {
                if tuning::wide_set().is_zero() {
                    return true;
                }
                let mut share = 1.0f64;
                let mut tests = 0;
                for ((wide, wp), (mine, mp)) in w_region.iter().zip(w_parts).zip(region.iter().zip(parts)) {
                    if wp != mp {
                        tests += 1;
                        share *= match (wide, mine) {
                            (Some(wide), Some(mine)) => mine.len() as f64 / wide.len().max(1) as f64,
                            // (An open position: how much of it is asked for is not known here.)
                            _ => 0.0,
                        };
                    }
                }
                share >= NZ_WIDE_SHARE || keys.len().saturating_mul(tests) <= NZ_WIDE_TESTS
            })
            .min_by_key(|(keys, ..)| keys.cells())
            .map(|(keys, w_region, w_parts)| (keys, w_region.into_iter().zip(w_parts).collect()))
    }

    /// The wide sets kept of a cube's rules and data (see `around`), with
    /// their regions: taken under the cache's lock, gone through after it.
    pub(in crate::rules) fn wide_of(&self, key: &NzKey) -> Vec<(Arc<KeySet>, Region, Vec<u64>)> {
        self.wide
            .iter()
            .filter(|w| {
                w.key.cube == key.cube
                    && w.key.generation == key.generation
                    && w.key.stamp == key.stamp
                    && w.key.dense == key.dense
            })
            .filter_map(|w| w.keys.upgrade().map(|keys| (keys, w.region.clone(), w.parts.clone())))
            .collect()
    }

    pub(in crate::rules) fn insert(&mut self, key: NzKey, set: Option<Arc<KeySet>>) {
        self.insert_within(key, set, tuning::nz_cache_bytes())
    }

    /// `insert`, with the bytes the sets may take together.
    pub(super) fn insert_within(&mut self, key: NzKey, set: Option<Arc<KeySet>>, budget: usize) {
        if self.sets.len() >= NZ_CACHE_ENTRIES {
            // Full: the small sets go (they are listed again in no time),
            // the large ones stay unless they alone fill half of it. (A
            // query over a ledger reading sales made 10,000 small sets and
            // had the three of a million cells it needs under each of its
            // measures listed again each time, 0.3 to 0.7 s apiece.)
            self.sets.retain(|_, (set, _)| set.as_ref().is_some_and(|keys| keys.len() >= NZ_CACHE_LARGE));
            if self.sets.len() >= NZ_CACHE_ENTRIES / 2 {
                self.sets.clear();
            }
            self.bytes = self.sets.values().filter_map(|(set, _)| set.as_ref()).map(|k| k.bytes()).sum();
            self.stamps.clear();
            for k in self.sets.keys() {
                self.stamps.entry((k.cube, k.generation, k.region, k.dense)).or_default().push(k.stamp);
            }
        }
        let stamps = self.stamps.entry((key.cube, key.generation, key.region, key.dense)).or_default();
        if !stamps.contains(&key.stamp) {
            stamps.push(key.stamp);
            if stamps.len() > NZ_VERSIONS_KEPT {
                let oldest = stamps.remove(0);
                self.remove(&NzKey { stamp: oldest, ..key.clone() });
            }
        }
        self.remove(&key);
        let used = stamp(&mut self.clock);
        self.bytes += set.as_ref().map_or(0, |k| k.bytes());
        self.sets.insert(key.clone(), (set, used));
        // Within a budget of memory: past it, others go until a quarter of
        // it is free, those asked for longest ago first (in the order of
        // the map before, which let go of the set a query was reading for
        // one nothing had asked for since). (A sales query over every
        // scenario left 632 MB of sets.)
        if self.bytes > budget {
            let mut others: Vec<(u64, NzKey)> = self
                .sets
                .iter()
                .filter(|(k, (set, _))| **k != key && set.is_some())
                .map(|(k, (_, used))| (used.load(Ordering::Relaxed), k.clone()))
                .collect();
            others.sort_unstable_by_key(|(used, _)| *used);
            for (_, k) in others {
                if self.bytes <= budget / 4 * 3 {
                    break;
                }
                self.remove(&k);
            }
        }
    }
}

/// Order-independent fingerprints of a region's positions.
pub(in crate::rules) fn region_parts(region: &Region) -> Vec<u64> {
    region
        .iter()
        .map(|r| match r {
            None => u64::MAX,
            Some(set) => set.iter().fold(set.len() as u64, |acc, &e| {
                acc.wrapping_add(
                    u64::from(e).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(17) ^ 0xA076_1D64_78BD_642F,
                )
            }),
        })
        .collect()
}

/// Fingerprint of a region from its positions'.
pub(in crate::rules) fn region_fingerprint(parts: &[u64]) -> u64 {
    let mut h: u64 = parts.len() as u64;
    for (i, part) in parts.iter().enumerate() {
        h = h.wrapping_mul(0x100_0000_01B3).wrapping_add(part ^ (i as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F));
    }
    h
}
