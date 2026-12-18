//! Candidate keys from what a cube stores: scans of a region, of a shape
//! left open in some positions, and the areas a statement fills whole.

use super::*;

/// Stored non-zero numeric cells of a cube inside a region: the store's
/// region scan (runs searched by key range, no index to keep up to date).
/// Stores at least this large find their non-zero keys on several threads.
pub(in crate::rules) const PARALLEL_KEYS_CELLS: usize = 1 << 17;
/// Threads a key scan uses at most.
pub(in crate::rules) const KEYS_THREADS: usize = 8;

/// Region scans of one shape answered one by one before the shape is
/// scanned once with its varying pinned positions open (see `open_keys`).
pub(in crate::rules) const OPEN_AFTER: u32 = 8;
/// Most stored cells such a scan may visit.
pub(in crate::rules) const OPEN_MAX_CELLS: usize = 1 << 23;
/// Most keys the open scans kept hold together.
pub(in crate::rules) const OPEN_KEYS_KEPT: usize = 1 << 22;
/// Most shapes followed at once.
pub(in crate::rules) const OPEN_SHAPES: usize = 4096;

/// A region shape followed for an open scan, at one data version of the
/// cube.
pub(in crate::rules) struct OpenScan {
    pub(in crate::rules) version: u64,
    pub(in crate::rules) requests: u32,
    /// The ids the first request pinned the open-able positions to, and
    /// whether a later one pinned another.
    pub(in crate::rules) first: Vec<ElementId>,
    pub(in crate::rules) varied: Vec<bool>,
    /// Scanned, being scanned, or refused.
    pub(in crate::rules) tried: bool,
    pub(in crate::rules) groups: Option<Arc<OpenGroups>>,
}

/// The non-zero keys of a shape: the positions left pinned (to these ids)
/// and, by the ids of the open ones (packed, 32 bits each), their keys.
pub(in crate::rules) struct OpenGroups {
    pub(in crate::rules) fixed: Vec<(usize, ElementId)>,
    pub(in crate::rules) open: Vec<usize>,
    pub(in crate::rules) groups: FxHashMap<u128, KeySet>,
    pub(in crate::rules) keys: usize,
}

/// Open scans by cube (address) and shape.
pub(in crate::rules) static OPEN_SCANS: std::sync::LazyLock<parking_lot::Mutex<FxHashMap<(usize, u64), OpenScan>>> =
    std::sync::LazyLock::new(Default::default);

pub(in crate::rules) fn stored_keys(cube: &Cube, dims: &[Arc<Dimension>], region: &Region) -> KeySet {
    open_keys(cube, dims, region).unwrap_or_else(|| stored_keys_scan(cube, region))
}

/// The ids of a region per position, sorted.
pub(in crate::rules) fn sorted_region(region: &Region) -> Vec<Option<Vec<ElementId>>> {
    region
        .iter()
        .map(|r| {
            r.as_ref().map(|set| {
                let mut v: Vec<ElementId> = set.iter().copied().collect();
                v.sort_unstable();
                v
            })
        })
        .collect()
}

/// A region pinning positions to one id below the positions its scan is
/// narrowed by (the cells' sort order) visits every cell of the stretch
/// above them: a consolidation per year, period and entity of a cube whose
/// keys put its measure and products first scans the measure's cells each
/// time. When scans of the same shape keep coming, the shape is scanned
/// once with the pinned positions that varied open, and its keys are kept
/// grouped by their ids; the scans that follow are lookups. `None` when
/// the region is scanned as it is.
pub(in crate::rules) fn open_keys(cube: &Cube, dims: &[Arc<Dimension>], region: &Region) -> Option<KeySet> {
    let pinned = |p: usize| region[p].as_ref().and_then(|s| (s.len() == 1).then(|| *s.iter().next().expect("one id")));
    let order = cube.with_store(|s| s.plain().and_then(|p| p.significance()))?;
    // The positions narrowing the scan come first; pinned positions after
    // the first that does not pin may be opened.
    let lead = order.iter().position(|&p| pinned(p).is_none())?;
    let candidates: Vec<usize> = order[lead..].iter().copied().filter(|&p| pinned(p).is_some()).collect();
    if candidates.is_empty() {
        return None;
    }
    let ids: Vec<ElementId> = candidates.iter().map(|&p| pinned(p).expect("pinned")).collect();
    let mut shape_region = region.clone();
    for &p in &candidates {
        shape_region[p] = None;
    }
    let shape = region_fingerprint(&region_parts(&shape_region))
        ^ candidates
            .iter()
            .fold(0u64, |h, &p| h.wrapping_mul(31).wrapping_add(p as u64 + 1))
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    // (The structure too: element ids belong to the dimensions as they are.)
    // (By the cube's own number, not its address: see `Cube::instance`.)
    let slot = (cube.instance() as usize, shape ^ crate::model::structure_stamp(dims).rotate_left(29));
    let version = cube.read_version();
    let tuple_of = |ids: &mut dyn Iterator<Item = ElementId>| ids.fold(0u128, |t, e| (t << 32) | u128::from(e));
    let lookup = |g: &OpenGroups| -> Option<KeySet> {
        if g.fixed.iter().any(|&(p, e)| pinned(p) != Some(e)) {
            return None;
        }
        let tuple = tuple_of(&mut g.open.iter().map(|&p| pinned(p).expect("pinned")));
        Some(g.groups.get(&tuple).cloned().unwrap_or_else(|| KeySet::empty(region.len())))
    };
    let open: Vec<usize> = {
        let mut scans = OPEN_SCANS.lock();
        if scans.len() >= OPEN_SHAPES && !scans.contains_key(&slot) {
            scans.clear();
        }
        let fresh = || OpenScan {
            version,
            requests: 0,
            first: ids.clone(),
            varied: vec![false; ids.len()],
            tried: false,
            groups: None,
        };
        let entry = scans.entry(slot).or_insert_with(fresh);
        if entry.version != version {
            *entry = fresh();
        }
        if let Some(g) = entry.groups.clone() {
            if let Some(out) = lookup(&g) {
                drop(scans);
                stats::bump(|s| s.open_hits += 1);
                return Some(out);
            }
            // A position left pinned varies after all: scanned again with
            // it open on the next request.
            for (v, &p) in entry.varied.iter_mut().zip(&candidates) {
                *v |= g.fixed.iter().any(|&(q, e)| q == p && pinned(p) != Some(e));
            }
            entry.groups = None;
            entry.tried = false;
            entry.requests = OPEN_AFTER - 1;
            return None;
        }
        for ((v, first), id) in entry.varied.iter_mut().zip(&entry.first).zip(&ids) {
            *v |= first != id;
        }
        entry.requests += 1;
        if entry.tried || entry.requests < OPEN_AFTER || !entry.varied.contains(&true) {
            return None;
        }
        entry.tried = true;
        candidates.iter().zip(&entry.varied).filter(|(_, v)| **v).map(|(p, _)| *p).collect()
    };
    if open.len() > 4 {
        return None;
    }
    let mut scan_region = region.clone();
    for &p in &open {
        scan_region[p] = None;
    }
    let fixed: Vec<(usize, ElementId)> =
        candidates.iter().filter(|p| !open.contains(p)).map(|&p| (p, pinned(p).expect("pinned"))).collect();
    // Only a bounded stretch of the store is scanned open.
    let sorted = sorted_region(&scan_region);
    let cells = cube.with_store(|s| s.plain().map(|p| p.region_span_cells(&sorted)))?;
    if cells > OPEN_MAX_CELLS {
        return None;
    }
    let all = stored_keys_scan(cube, &scan_region);
    if cube.read_version() != version || all.len() > OPEN_KEYS_KEPT {
        return None;
    }
    let arity = region.len();
    let all_vals = all.carried().and_then(|(s, v)| s.is_empty().then_some(v));
    let mut flat: FxHashMap<u128, (Vec<ElementId>, Vec<f64>)> = FxHashMap::default();
    for (idx, k) in all.iter().enumerate() {
        let entry = flat.entry(tuple_of(&mut open.iter().map(|&p| k[p]))).or_default();
        entry.0.extend_from_slice(&k);
        if let Some(vals) = all_vals {
            entry.1.push(vals[idx]);
        }
    }
    let groups = Arc::new(OpenGroups {
        fixed,
        open,
        groups: flat
            .into_iter()
            .map(|(t, (f, v))| {
                let ks = if v.is_empty() {
                    KeySet::from_sorted_flat(arity, f)
                } else {
                    KeySet::from_sorted_flat(arity, f).with_carried(Box::new([]), Arc::from(v))
                };
                (t, ks)
            })
            .collect(),
        keys: all.len(),
    });
    stats::bump(|s| s.open_scans += 1);
    let mut scans = OPEN_SCANS.lock();
    let kept: usize = scans.values().filter_map(|s| s.groups.as_ref()).map(|g| g.keys).sum();
    if kept + groups.keys > OPEN_KEYS_KEPT {
        scans.retain(|_, s| s.groups.is_none());
    }
    if let Some(entry) = scans.get_mut(&slot).filter(|e| e.version == version) {
        entry.groups = Some(groups.clone());
    }
    drop(scans);
    lookup(&groups)
}

/// Whether no leaf or plain rule statement adds cells to a region (its
/// non-zero cells are the stored ones).
pub(in crate::rules) fn rule_free(compiled: &Compiled, dims: &[Arc<Dimension>], region: &Region) -> bool {
    compiled.overlapping(region).into_iter().map(|i| &compiled.statements[i as usize]).all(|s| {
        !matches!(s.qualifier, Qualifier::Any | Qualifier::Leaf)
            || s.area.iter().any(|(p, ids)| match &region[*p] {
                Some(r) => !ids.iter().any(|i| r.contains(i)),
                None => !ids.iter().any(|i| dims[*p].element_type(*i).is_leaf()),
            })
    })
}

/// Whether a leaf or plain rule statement may give a leaf beneath a cell.
pub fn gives_leaves(model: &Model, cube: &Cube, dims: &[Arc<Dimension>], coords: &[ElementId]) -> bool {
    let Some(compiled) = model.compiled_rules(cube) else { return false };
    let Ok(compiled) = compiled.as_ref() else { return false };
    let region: Region = dims
        .iter()
        .zip(coords)
        .map(|(d, &c)| Some(Arc::new(d.leaf_weights(c).iter().map(|(e, _)| e).collect())))
        .collect();
    !rule_free(compiled, dims, &region)
}

/// Whether a region holds more than `cap` stored non-zero cells: counted a
/// stretch of the store at a time, stopping once past `cap` (so a large
/// region costs about `cap` cells, not its size). No when the store cannot
/// be scanned this way.
pub(in crate::rules) fn stored_exceed(cube: &Cube, region: &Region, cap: usize) -> bool {
    let sorted = sorted_region(region);
    cube.with_store(|store| {
        let Some(base) = store.plain() else { return false };
        if base.numeric_len() <= cap {
            return false;
        }
        let tasks = base.scan_tasks(64, &sorted);
        let (mut found, mut scanned) = (0usize, 0u64);
        let mut over = false;
        for task in tasks {
            base.scan_task(task, &sorted, &mut |_, v| {
                scanned += 1;
                found += usize::from(v != 0.0);
            });
            if found > cap {
                over = true;
                break;
            }
        }
        stats::bump(|s| s.stored_scanned += scanned);
        over
    })
}

pub(in crate::rules) fn stored_keys_scan(cube: &Cube, region: &Region) -> KeySet {
    let t = std::time::Instant::now();
    let mut sorted = sorted_region(region);
    let arity = region.len();
    // A position asking for most of its ids does not narrow the scan (it
    // would be searched id by id under every value above it): the scan
    // leaves it open and the cells are tested against a bitset here.
    let wide: Vec<Option<Vec<u64>>> = sorted
        .iter_mut()
        .map(|r| {
            let ids = r.as_ref()?;
            let top = *ids.last()? as usize + 1;
            if ids.len() < 256 || ids.len() * 2 < top {
                return None;
            }
            let mut bits = vec![0u64; top.div_ceil(64)];
            for &e in ids {
                bits[e as usize / 64] |= 1 << (e % 64);
            }
            *r = None;
            Some(bits)
        })
        .collect();
    let filtered = wide.iter().any(Option::is_some);
    let inside = |k: &[ElementId]| {
        !filtered
            || k.iter().zip(&wide).all(|(e, w)| {
                w.as_ref().is_none_or(|bits| bits.get(*e as usize / 64).is_some_and(|x| x & (1 << (*e % 64)) != 0))
            })
    };
    let mut scanned = 0u64;
    let out = cube.with_store(|store| {
        // Large stores: the region scan in parallel parts, each part's keys
        // packed and sorted on its thread, then merged (see KeySet::from_sorted_parts).
        let packed_scan = store
            .plain()
            .filter(|s| s.numeric_len() >= PARALLEL_KEYS_CELLS)
            .and_then(|s| keyset::Packing::new(arity, s.key_bits()).map(|p| (s, p)));
        if let Some((base, packing)) = packed_scan {
            let cores = crate::numa::cores().min(KEYS_THREADS);
            let tasks = base.scan_tasks(cores * 4, &sorted);
            // (Threads only pay off for a large stretch of the store.)
            let cells: usize = tasks.iter().map(crate::store::ScanTask::cells).sum();
            if cores > 1 && tasks.len() > 2 && cells >= PARALLEL_KEYS_CELLS {
                let next = std::sync::atomic::AtomicUsize::new(0);
                let visited = std::sync::atomic::AtomicU64::new(0);
                // (An id that does not fit the bits its position has: the
                // keys cannot be packed after all, see below.)
                let unfit = std::sync::atomic::AtomicBool::new(false);
                // Per task: the tasks of one run come in key order, so
                // their keys put end to end are usually sorted as they are.
                let mut parts: Vec<(usize, Vec<u128>, Vec<f64>)> = crate::par::scope(|sc| {
                    let workers: Vec<_> = (0..cores)
                        .map(|_| {
                            crate::par::spawn(sc, || {
                                let mut done: Vec<(usize, Vec<u128>, Vec<f64>)> = Vec::new();
                                let mut n = 0u64;
                                loop {
                                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    let Some(&task) = tasks.get(i) else { break };
                                    let mut keys: Vec<u128> = Vec::new();
                                    let mut vals: Vec<f64> = Vec::new();
                                    let mut over = false;
                                    base.scan_task(task, &sorted, &mut |k, v| {
                                        n += 1;
                                        if v != 0.0 && inside(k) {
                                            let (key, o) = packing.pack(k);
                                            over |= o;
                                            keys.push(key);
                                            vals.push(v);
                                        }
                                    });
                                    if over {
                                        unfit.store(true, std::sync::atomic::Ordering::Relaxed);
                                    }
                                    if !keys.is_sorted() {
                                        let mut pairs: Vec<(u128, f64)> =
                                            keys.iter().copied().zip(vals.iter().copied()).collect();
                                        pairs.sort_unstable_by_key(|p| p.0);
                                        keys.clear();
                                        vals.clear();
                                        for (k, v) in pairs {
                                            keys.push(k);
                                            vals.push(v);
                                        }
                                    }
                                    done.push((i, keys, vals));
                                }
                                visited.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                                done
                            })
                        })
                        .collect();
                    workers.into_iter().flat_map(|w| w.join().expect("scan thread")).collect()
                });
                parts.sort_unstable_by_key(|(i, _, _)| *i);
                // One part per run (its tasks end to end), one for the rest.
                let mut by_run: Vec<(Option<usize>, Vec<u128>, Vec<f64>)> = Vec::new();
                for (i, p_keys, p_vals) in parts {
                    if p_keys.is_empty() {
                        continue;
                    }
                    let run = match tasks[i] {
                        crate::store::ScanTask::Run { run, .. } => Some(run),
                        _ => None,
                    };
                    match by_run.last_mut() {
                        Some((r, all_k, all_v)) if *r == run && all_k.last() < p_keys.first() => {
                            all_k.extend_from_slice(&p_keys);
                            all_v.extend_from_slice(&p_vals);
                        }
                        _ => by_run.push((run, p_keys, p_vals)),
                    }
                }
                if !unfit.load(std::sync::atomic::Ordering::Relaxed) {
                    let parts: Vec<(Vec<u128>, Vec<f64>)> = by_run.into_iter().map(|(_, k, v)| (k, v)).collect();
                    scanned = visited.load(std::sync::atomic::Ordering::Relaxed);
                    return KeySet::from_sorted_parts_with_values(&packing, parts);
                }
            }
        }
        let mut flat: Vec<ElementId> = Vec::new();
        let mut values: Vec<f64> = Vec::new();
        store.for_each_number_in(&sorted, |k, v| {
            scanned += 1;
            if v != 0.0 && inside(k) {
                flat.extend_from_slice(k);
                values.push(v);
            }
        });
        KeySet::from_flat_with_values(arity, flat, values)
    });
    stats::bump(|s| {
        s.stored_scanned += scanned;
        s.stored_scans += 1;
        s.stored_region_ids += region.iter().flatten().map(|r| r.len() as u64).sum::<u64>();
        s.ns_stored += t.elapsed().as_nanos() as u64;
    });
    out
}

pub(in crate::rules) fn enumerate(region: &Region, line: usize) -> Result<KeySet> {
    let sets: Vec<Vec<ElementId>> = region
        .iter()
        .map(|r| {
            let mut v: Vec<ElementId> = r.as_ref().map(|s| s.iter().copied().collect()).unwrap_or_default();
            v.sort_unstable();
            v
        })
        .collect();
    let total = sets.iter().fold(1u128, |a, s| a.saturating_mul(s.len() as u128));
    if region.iter().any(Option::is_none) {
        return Err(Error::invalid(format!(
            "the rule on line {line} cannot be consolidated: its sparsity is unknown and its area is not bounded"
        )));
    }
    if total > DENSE_LISTED {
        return Ok(KeySet::dense(sets, line));
    }
    stats::bump(|s| s.dense_cells += total as u64);
    let arity = sets.len();
    if sets.iter().any(Vec::is_empty) {
        return Ok(KeySet::empty(arity));
    }
    // The first position turns fastest: the store's order.
    let mut flat = Vec::with_capacity(total as usize * arity);
    let mut idx = vec![0usize; arity];
    'cells: loop {
        flat.extend(idx.iter().zip(&sets).map(|(i, s)| s[*i]));
        for d in 0..arity {
            idx[d] += 1;
            if idx[d] < sets[d].len() {
                continue 'cells;
            }
            idx[d] = 0;
        }
        return Ok(KeySet::from_flat(arity, flat));
    }
}
