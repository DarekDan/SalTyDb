//! Where rule cells can be non-zero, without feeders: the sets of
//! candidate keys per statement and region, how they are listed, kept,
//! narrowed by predicates and widened to the cells that read them.

use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

mod expand;
mod inter;
pub(crate) mod kept;
mod preds;
pub(crate) mod stored;
mod support;

pub(in crate::rules) use expand::*;
pub(in crate::rules) use inter::*;
pub(in crate::rules) use kept::*;
pub(in crate::rules) use preds::*;
pub(in crate::rules) use stored::*;
pub(in crate::rules) use support::*;

/// Leaf cells in `region` that may be non-zero: stored cells plus what the
/// leaf statements can produce. `None` when unbounded (a region dimension
/// is open and a statement needs to enumerate it). `dense` allows falling
/// back to enumerating a statement's area (only within a bounded region).
pub(super) fn nonzero_keys(
    model: &Model,
    cube: &Cube,
    compiled: Option<&Compiled>,
    dims: &[Arc<Dimension>],
    region: &Region,
    depth: u32,
    dense: bool,
) -> Result<Option<Arc<KeySet>>> {
    // Consolidations of one query (and of later queries until data changes)
    // ask for the same source sets over and over: memoize them.
    let stamp = match compiled {
        Some(c) => dependency_stamp(model, cube, c),
        None => cube.read_version(),
    };
    // (Nor are sets kept, or brought up to date, for rules whose values
    // change unseen (the clock, other nodes' cubes): a set kept under a
    // stamp that is never asked for again pushed out those of other cubes.)
    let keep = compiled.is_none() || cacheable(stamp);
    let t = std::time::Instant::now();
    let parts = region_parts(region);
    let key = NzKey {
        // The cube instance, not its name: databases may share cube names.
        cube: cube.instance() as usize,
        generation: match compiled {
            Some(c) => rules_structure(model, cube, c),
            None => crate::model::structure_stamp(dims),
        },
        stamp,
        region: region_fingerprint(&parts),
        dense,
    };
    stats::bump(|s| s.ns_fingerprint += t.elapsed().as_nanos() as u64);
    let t = std::time::Instant::now();
    // An empty region has no non-zero cells.
    if region.iter().any(|r| r.as_ref().is_some_and(|s| s.is_empty())) {
        return Ok(Some(Arc::new(KeySet::empty(dims.len()))));
    }
    let busy = (key.cube, key.region, dense);
    let delta = delta_mode();
    // The set as it was last computed, and the versions of the data read
    // now: with nothing else in progress, the set is brought up to date
    // from the cells changed since, or kept for the next time.
    let mut versions = None;
    if delta {
        if let Some(hit) = DELTA.with(|d| d.borrow().as_ref().and_then(|d| d.sets.get(&busy).cloned())) {
            return Ok(hit);
        }
    } else if keep {
        if let Some(out) = NZ_CACHE.read().get(&key) {
            stats::bump(|s| {
                s.nonzero_hits += 1;
                s.ns_cache += t.elapsed().as_nanos() as u64;
            });
            return Ok(out);
        }
        // A kept set of a region around this one lists its cells too.
        // (The wide sets of the cube and data are taken under the cache's
        // lock, and gone through after it: the cache is the process's, and
        // a region tested element by element against 64 wide sets kept
        // every other query's sets waiting meanwhile.)
        let wide = NZ_CACHE.read().wide_of(&key);
        let wide = NzCache::around(wide, &parts, region);
        if let Some((keys, around)) = wide {
            let tests: Vec<(usize, &FxHashSet<ElementId>)> = region
                .iter()
                .zip(&around)
                .zip(&parts)
                .enumerate()
                .filter_map(|(i, ((r, (_, part)), mine))| {
                    (part != mine).then(|| r.as_deref().map(|r| (i, r))).flatten()
                })
                .collect();
            let out = Some(Arc::new(keys.within(&tests)));
            stats::bump(|s| s.nonzero_within_hits += 1);
            NZ_CACHE.write().insert(key, out.clone());
            return Ok(out);
        }
        if IN_PROGRESS.with(|p| p.borrow().is_empty()) {
            versions = data_versions(model, cube, compiled);
            if let Some(now) = &versions {
                if let Some(out) = updated_set(model, cube, compiled, dims, region, &key, now)? {
                    NZ_CACHE.write().insert(key, Some(out.clone()));
                    return Ok(Some(out));
                }
            }
        }
    }
    // A rule reading its own cube can lead back to the same question. The
    // set is then a fixpoint: re-entry answers with the cells the previous
    // round added (initially none), the computation is repeated and its
    // results accumulated until a round adds nothing (every operation on
    // the way takes each cell from one source cell, so the cells the new
    // ones lead to are all that is new). Results that used an unfinished
    // approximation of an enclosing computation are not cached.
    if let Some(approx) = IN_PROGRESS.with(|p| {
        p.borrow_mut().iter_mut().rev().find(|f| f.key == busy).map(|f| {
            f.reentered = true;
            f.approx.clone()
        })
    }) {
        FRAMES_USED.with(|u| u.borrow_mut().push(busy));
        return Ok(approx);
    }
    let started = std::time::Instant::now();
    let _seeds = SeenSeedsGuard(busy);
    // What re-entry answers: the cells the last round added.
    let mut fresh: Option<Arc<KeySet>> = Some(Arc::new(KeySet::empty(dims.len())));
    // The rounds' results so far (shared with `fresh` when re-entry answers
    // with all of it, below).
    let mut accumulated: Option<Arc<KeySet>> = None;
    let owned = |a: Arc<KeySet>| Arc::try_unwrap(a).unwrap_or_else(|a| (*a).clone());
    let mut used_outer = false;
    let mut rounds = 0;
    let single: Vec<bool> = region.iter().map(|r| r.as_ref().is_some_and(|s| s.len() <= 1)).collect();
    let out = loop {
        rounds += 1;
        IN_PROGRESS.with(|p| {
            p.borrow_mut().push(Frame {
                key: busy,
                parts: parts.clone(),
                single: single.clone(),
                approx: fresh.clone(),
                reentered: false,
            })
        });
        let mark = FRAMES_USED.with(|u| u.borrow().len());
        let r = nonzero_keys_uncached(model, cube, compiled, dims, region, depth, dense);
        let frame = IN_PROGRESS.with(|p| {
            let frame = p.borrow_mut().pop().expect("frame pushed");
            if p.borrow().is_empty() {
                CHOICES.with(|c| c.borrow_mut().clear());
            }
            frame
        });
        // Approximations used below this frame: our own are resolved by the
        // loop, enclosing ones taint the result.
        let used: Vec<(usize, u64, bool)> = FRAMES_USED.with(|u| u.borrow_mut().split_off(mark));
        let outer: Vec<_> = used.into_iter().filter(|k| *k != busy).collect();
        if !outer.is_empty() {
            used_outer = true;
            FRAMES_USED.with(|u| u.borrow_mut().extend(outer));
        }
        let r = r?;
        if !frame.reentered {
            // Not a fixpoint (or one whose last round read nothing new).
            break match (r, accumulated) {
                (Some(r), Some(acc)) => Some(Arc::new(owned(acc).union(r))),
                (Some(r), None) => Some(Arc::new(r)),
                (None, _) => None,
            };
        }
        let Some(r) = r else { break None };
        // (The approximation re-entry answered with: no longer needed.)
        drop(fresh.take());
        let (next, added): (Arc<KeySet>, Option<Arc<KeySet>>) = match accumulated.take() {
            // The first round: re-entry answers with all of it (the same
            // set, not a copy).
            None => {
                let r = Arc::new(r);
                let added = (!r.is_empty()).then(|| r.clone());
                (r, added)
            }
            // A round that found most of the set: the set is its result with
            // what the earlier ones found and it did not taken in, and
            // re-entry answers with all of it, not with what is new. More
            // than the new cells, but cells of the fixpoint all the same,
            // which the next round finds again (each source lists only the
            // seeds it has not listed before). The new cells apart were a
            // third copy of a set of 6M cells beside the two.
            Some(acc) if !delta && r.boxes().is_empty() && acc.boxes().is_empty() && r.len() >= 2 * acc.len() => {
                let mut all = r;
                let missing = acc.difference(&all);
                all.absorb(&missing);
                let grew = all.len() > acc.len();
                drop(acc);
                let all = Arc::new(all);
                let added = grew.then(|| all.clone());
                (all, added)
            }
            Some(acc) => {
                let added = r.difference(&acc);
                let mut acc = owned(acc);
                if r.boxes().is_empty() {
                    // (What is new goes into the set where it is: merged
                    // with the round's whole result, a set of 6M cells was
                    // held three times over.)
                    drop(r);
                    acc.absorb(&added);
                } else {
                    acc = acc.union(r);
                }
                (Arc::new(acc), (!added.is_empty()).then(|| Arc::new(added)))
            }
        };
        accumulated = Some(next);
        let stable = added.is_none();
        if stable || rounds >= MAX_FIXPOINT_ROUNDS || started.elapsed() > FIXPOINT_BUDGET {
            // Not converged: give up bounding this set (and bringing a set
            // up to date).
            if !stable && delta {
                DELTA.with(|d| {
                    if let Some(d) = d.borrow_mut().as_mut() {
                        d.failed = true;
                    }
                });
            }
            break if stable { accumulated } else { None };
        }
        fresh = added;
    };
    if stats::tracing() && started.elapsed() > std::time::Duration::from_millis(200) {
        let sizes: Vec<String> = region
            .iter()
            .map(|r| match r {
                None => "*".into(),
                // (One element: which, to tell sets of one shape apart.)
                Some(s) if s.len() == 1 => format!("={}", s.iter().next().expect("one")),
                Some(s) => s.len().to_string(),
            })
            .collect();
        crate::diag!(
            "[rules] slow set {:?} ({rounds} rounds) on {} depth {depth} dense {dense}: {} keys, region [{}]{}",
            started.elapsed(),
            cube.name(),
            out.as_ref().map_or(-1, |k| k.len() as i64),
            sizes.join(","),
            if used_outer { " (not kept: it read a set still being computed)" } else { "" }
        );
    }
    stats::bump(|s| {
        s.nonzero_sets += 1;
        s.nonzero_keys += out.as_ref().map_or(0, |k| k.len() as u64);
    });
    if delta {
        if !used_outer {
            DELTA.with(|d| {
                if let Some(d) = d.borrow_mut().as_mut() {
                    d.sets.insert(busy, out.clone());
                }
            });
        }
        return Ok(out);
    }
    if !used_outer && keep {
        if let (Some(now), Some(keys)) = (&versions, &out) {
            let mut latest = NZ_LATEST.write();
            if latest.len() >= NZ_LATEST_ENTRIES {
                latest.clear();
            }
            latest.insert(
                (key.cube, key.generation, key.region, dense),
                Latest {
                    versions: now.iter().map(|(c, v)| (c.instance() as usize, *v)).collect(),
                    keys: Arc::downgrade(keys),
                    stale: 0,
                },
            );
        }
        let mut cache = NZ_CACHE.write();
        if let Some(keys) = out.as_ref().filter(|_| started.elapsed() >= tuning::wide_set()) {
            cache.keep_wide(&key, parts, region, keys);
        }
        cache.insert(key, out.clone());
    }
    Ok(out)
}

pub(super) fn nonzero_keys_uncached(
    model: &Model,
    cube: &Cube,
    compiled: Option<&Compiled>,
    dims: &[Arc<Dimension>],
    region: &Region,
    depth: u32,
    dense: bool,
) -> Result<Option<KeySet>> {
    let delta = delta_mode();
    if depth > 16 {
        // (Not bounded; when bringing a set up to date, nothing to add.)
        return Ok(delta.then(|| KeySet::empty(dims.len())));
    }
    // The cells of a cube led by another node are not here: which of them
    // are non-zero is unknown (the area that reads them is enumerated).
    if routed(|r| r.is_some_and(|r| !r.local(cube))) {
        return Ok(delta.then(|| KeySet::empty(dims.len())));
    }
    let stored = if delta { added_keys(cube, region) } else { stored_keys(cube, dims, region) };
    let Some(compiled) = compiled else { return Ok(Some(stored)) };
    let mut parts = vec![stored];
    let overlapping = compiled.overlapping(region);
    let dependency = DELTA.with(|d| d.borrow().as_ref().is_some_and(|d| d.dependency));
    for (n, s) in overlapping.iter().map(|i| (*i as usize, &compiled.statements[*i as usize])) {
        // When finding the cells changes reach, the statements for text
        // too: a number read from a text cell of a rule changes with what
        // that rule reads. (They were passed over, and a total over a
        // number worked out from a band of text stayed as it was when the
        // score under the band was written.)
        let text = dependency && s.qualifier == Qualifier::Str;
        if !matches!(s.qualifier, Qualifier::Any | Qualifier::Leaf) && !text {
            continue;
        }
        // Most statements of long rules lie outside the region: found out
        // before anything is built for them.
        let outside = s.area.iter().any(|(p, ids)| match &region[*p] {
            Some(r) => !ids.iter().any(|i| r.contains(i)),
            None => !ids.iter().any(|i| dims[*p].element_type(*i).is_leaf()),
        });
        if outside {
            continue;
        }
        // Region within the statement's area.
        let mut sub = region.clone();
        let mut empty = false;
        for (p, ids) in &s.area {
            let allowed: FxHashSet<ElementId> = match &region[*p] {
                Some(r) => ids.iter().copied().filter(|i| r.contains(i)).collect(),
                None => ids.iter().copied().filter(|i| dims[*p].element_type(*i).is_leaf()).collect(),
            };
            empty |= allowed.is_empty();
            sub[*p] = Some(Arc::new(allowed));
        }
        // (A statement for text gives the cells of text alone.)
        if let (true, Some(last), Some(asked)) = (text, dims.last(), sub.last_mut()) {
            let is_text = |e: &ElementId| last.element_type(*e) == ElementType::String;
            let texts: FxHashSet<ElementId> = match asked {
                Some(r) => r.iter().copied().filter(is_text).collect(),
                None => {
                    (0..last.id_capacity() as ElementId).filter(|e| last.element(*e).is_some() && is_text(e)).collect()
                }
            };
            empty |= texts.is_empty();
            *asked = Some(Arc::new(texts));
        }
        // Less what a statement before it takes whole: `['Budget'] = N:
        // STET;` before a bill leaves the bill no cell of the budget. (The
        // bills of 40,000 meters over two versions listed 1.9M cells of
        // the budget, 7.3 s, for a statement that is never asked for one.)
        for e in overlapping.iter().map(|i| *i as usize).filter(|i| *i < n).map(|i| &compiled.statements[i]) {
            let [(p, ids)] = e.area.as_slice() else { continue };
            // (Statements for numbers take no text cell.)
            if !e.takes_all || text {
                continue;
            }
            if let Some(r) = &sub[*p] {
                if ids.iter().any(|i| r.contains(i)) {
                    let left: FxHashSet<ElementId> =
                        r.iter().copied().filter(|i| ids.binary_search(i).is_err()).collect();
                    empty |= left.is_empty();
                    sub[*p] = Some(Arc::new(left));
                }
            }
        }
        if empty {
            continue;
        }
        let st_started = std::time::Instant::now();
        let support = if dependency { &s.reads } else { &s.support };
        // The statement's cells in this part of its area, as listed before
        // for a region that differed elsewhere (other measures beside it:
        // a payroll query reading six measures listed the 126,758 cells
        // of one again that a query of that measure alone had listed).
        let key = (!delta).then(|| NzKey {
            cube: cube.instance() as usize,
            generation: rules_structure(model, cube, compiled),
            stamp: dependency_stamp(model, cube, compiled),
            region: region_fingerprint(&region_parts(&sub))
                ^ (std::ptr::from_ref(s) as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93),
            dense: true,
        });
        let kept = key.as_ref().filter(|k| cacheable(k.stamp)).and_then(|k| STATEMENT_SETS.read().get(k));
        let r = match kept {
            Some(r) => {
                stats::bump(|st| st.statement_hits += 1);
                r.map(|k| (*k).clone())
            }
            None => {
                let mark = FRAMES_USED.with(|u| u.borrow().len());
                let r = support_keys(model, cube, compiled, dims, support, &sub, depth)?;
                // (Not when it read a set still being computed: an approximation.)
                let clean = FRAMES_USED.with(|u| u.borrow().len()) == mark;
                // (Nor a set that would take a quarter of what is kept by
                // itself: it is kept as a copy, and a copy of the 6M cells
                // of a running balance was 296 MB held beside the set.)
                let small = r.as_ref().map_or(0, KeySet::bytes) <= tuning::statement_sets_bytes() / 4;
                if let Some(k) = key.filter(|k| small && clean && cacheable(k.stamp)) {
                    STATEMENT_SETS.write().insert(
                        k,
                        r.as_ref().map(|k| Arc::new(k.clone())),
                        STATEMENT_SETS_KEPT,
                        tuning::statement_sets_bytes(),
                    );
                }
                r
            }
        };
        if stats::tracing() && st_started.elapsed() > std::time::Duration::from_millis(30) {
            crate::diag!(
                "[rules]   statement line {} of {} took {:?} ({})",
                s.line,
                cube.name(),
                st_started.elapsed(),
                r.as_ref().map_or("unbounded".to_string(), |k| format!("{} keys", k.len()))
            );
        }
        match r {
            Some(keys) => parts.push(keys),
            // What it reads cannot be told: nor can which of its cells
            // the changes reach.
            None if dependency => return Ok(None),
            // An unbounded statement is covered whatever the data: new
            // cells add nothing to it.
            None if delta => {}
            None if dense => {
                let cells = enumerate(&sub, s.line)?;
                stats::bump(|st| {
                    *st.dense_by_rule.entry((cube.name().to_string(), s.line)).or_default() += cells.len() as u64
                });
                parts.push(cells)
            }
            None => return Ok(None),
        }
    }
    Ok(Some(KeySet::union_all(dims.len(), parts)))
}

#[cfg(test)]
pub(super) mod expand_tests {
    use super::*;

    /// What is kept about a cube that was dropped (deleted from a running
    /// database) goes the next time the dropped cubes are seen to, and
    /// what is kept about the others stays.
    #[test]
    fn what_is_kept_about_a_dropped_cube_is_let_go() {
        let (gone, stays) = (usize::MAX - 71, usize::MAX - 72);
        let latest = || Latest { versions: Vec::new(), keys: std::sync::Weak::new(), stale: 0 };
        NZ_LATEST.write().insert((gone, 1, 1, true), latest());
        NZ_LATEST.write().insert((stays, 1, 1, true), latest());
        cube_dropped(gone as u64);
        forget_dropped();
        let held = |cube: usize| NZ_LATEST.read().contains_key(&(cube, 1, 1, true));
        assert!(!held(gone) && held(stays));
        NZ_LATEST.write().remove(&(stays, 1, 1, true));
    }

    /// What is kept about a database's cubes goes as the database is
    /// closed: the caches are the process's, and a closed database's sets
    /// stayed in them until others pushed them out (architecture B6).
    #[test]
    fn what_is_kept_about_a_closed_database_is_let_go() {
        use crate::{Database, DatabaseConfig, ElementType, Op};
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("Gone", dir.path());
        c.storage.sync_mode = crate::config::SyncMode::Never;
        let db = Database::open(c).unwrap();
        db.execute(vec![
            Op::CreateDimension { name: "Quay".into() },
            Op::AddElement {
                dimension: "Quay".into(),
                hierarchy: String::new(),
                name: "q1".into(),
                element_type: ElementType::Numeric,
            },
            Op::CreateDimension { name: "Reading".into() },
            Op::AddElement {
                dimension: "Reading".into(),
                hierarchy: String::new(),
                name: "depth".into(),
                element_type: ElementType::Numeric,
            },
            Op::CreateCube { name: "Soundings".into(), dimensions: vec!["Quay".into(), "Reading".into()] },
        ])
        .unwrap();
        let cube = db.model().cube("Soundings").unwrap().instance() as usize;
        let other = usize::MAX - 73;
        let latest = || Latest { versions: Vec::new(), keys: std::sync::Weak::new(), stale: 0 };
        NZ_LATEST.write().insert((cube, 1, 1, true), latest());
        NZ_LATEST.write().insert((other, 1, 1, true), latest());
        let held = |cube: usize| NZ_LATEST.read().contains_key(&(cube, 1, 1, true));
        assert!(held(cube) && held(other));
        drop(db);
        assert!(!held(cube) && held(other));
        NZ_LATEST.write().remove(&(other, 1, 1, true));
    }

    /// The statement sets go by use too, within their number and their
    /// bytes; what is kept about a cube goes when it is forgotten.
    #[test]
    fn kept_sets_go_by_use_and_with_their_cube() {
        let key = |cube: usize, region: u64| NzKey { cube, generation: 1, stamp: 1, region, dense: true };
        let set = || Some(Arc::new(KeySet::from_flat(2, (0..2000).collect())));
        let each = set().unwrap().bytes();
        let mut kept = KeptSets::default();
        for region in 0..8 {
            kept.insert(key(1, region), set(), 8, each * 100);
        }
        assert!(kept.get(&key(1, 0)).is_some());
        // A ninth: the number is the limit, a quarter of the sets go.
        kept.insert(key(2, 8), set(), 8, each * 100);
        assert_eq!((kept.len(), kept.bytes()), (6, each * 6));
        let left: Vec<u64> = (0..9).filter(|r| kept.get(&key(if *r == 8 { 2 } else { 1 }, *r)).is_some()).collect();
        assert_eq!(left, [0, 4, 5, 6, 7, 8]);
        // By bytes: room for four, so three stay beside the new one at most.
        kept.insert(key(2, 9), set(), 8, each * 4);
        assert!(kept.len() <= 4 && kept.bytes() == each * kept.len());
        assert!(kept.get(&key(2, 9)).is_some());
        kept.forget(&[2usize].into_iter().collect());
        assert!(kept.get(&key(2, 9)).is_none() && kept.bytes() == each * kept.len());
    }

    /// Kept sets asked for under the cache's shared lock, by many at once,
    /// beside sets being kept: each is given the set kept for its key, and
    /// the sets asked for all along stay while the ones nobody asks for go
    /// (asking moves no clock, it marks the set with the clock as it is).
    #[test]
    fn kept_sets_asked_for_by_many_beside_sets_kept() {
        let key = |cube: usize, region: u64| NzKey { cube, generation: 1, stamp: 1, region, dense: true };
        let set = |n: u32| Some(Arc::new(KeySet::from_flat(2, (n..n + 2000).collect())));
        let each = set(0).unwrap().bytes();
        let kept = parking_lot::RwLock::new(KeptSets::default());
        let asked: Vec<_> = (0..4u64).map(|r| (key(1, r), set(r as u32 * 10))).collect();
        for (k, s) in &asked {
            kept.write().insert(k.clone(), s.clone(), 16, each * 100);
        }
        let stop = std::sync::atomic::AtomicBool::new(false);
        let rounds: Vec<AtomicU64> = (0..4).map(|_| AtomicU64::new(0)).collect();
        // (1: a set asked for all along was let go; 2: another key's set.)
        let wrong = AtomicU64::new(0);
        std::thread::scope(|sc| {
            for mine in &rounds {
                let (kept, asked, stop, wrong) = (&kept, &asked, &stop, &wrong);
                sc.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        for (k, s) in asked {
                            match kept.read().get(k) {
                                Some(got) if Arc::ptr_eq(got.as_ref().unwrap(), s.as_ref().unwrap()) => {}
                                Some(_) => wrong.store(2, Ordering::Relaxed),
                                None => wrong.store(1, Ordering::Relaxed),
                            }
                        }
                        mine.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            // Sets nobody asks for, many times what is kept at once; each
            // asker asks for all of its sets between a few of them.
            for region in 100..600u64 {
                kept.write().insert(key(2, region), set(region as u32), 16, each * 100);
                if region % 4 == 0 {
                    let was: Vec<u64> = rounds.iter().map(|r| r.load(Ordering::Relaxed)).collect();
                    while rounds.iter().zip(&was).any(|(r, w)| r.load(Ordering::Relaxed) < w + 2) {
                        std::thread::yield_now();
                    }
                }
            }
            stop.store(true, Ordering::Relaxed);
        });
        assert_eq!(wrong.load(Ordering::Relaxed), 0);
        let kept = kept.into_inner();
        assert!(kept.len() <= 16 && kept.bytes() == each * kept.len());
        assert!(asked.iter().all(|(k, _)| kept.get(k).is_some()));
    }

    /// Past its budget the cache lets go of the sets asked for longest
    /// ago, and counts its bytes as they come and go.
    #[test]
    fn the_sets_asked_for_longest_ago_go_first() {
        let key = |region: u64| NzKey { cube: 1, generation: 1, stamp: 1, region, dense: false };
        let set = || Some(Arc::new(KeySet::from_flat(2, (0..2000).collect())));
        let each = set().unwrap().bytes();
        assert!(each > 0);
        let mut cache = NzCache::default();
        for region in 0..8 {
            cache.insert_within(key(region), set(), each * 8);
        }
        assert_eq!((cache.len(), cache.bytes()), (8, each * 8));
        // The first three are asked for again; a ninth set is one too many.
        for region in 0..3 {
            assert!(cache.get(&key(region)).is_some());
        }
        cache.insert_within(key(8), set(), each * 8);
        // (Down to three quarters of the budget: six sets.)
        assert_eq!((cache.len(), cache.bytes()), (6, each * 6));
        let kept: Vec<u64> = (0..9).filter(|r| cache.get(&key(*r)).is_some()).collect();
        assert_eq!(kept, [0, 1, 2, 6, 7, 8]);
        // A set kept again under its key is counted once.
        cache.insert_within(key(8), set(), each * 8);
        assert_eq!((cache.len(), cache.bytes()), (6, each * 6));
    }

    /// A set kept for the versions before is given up to be brought up to
    /// date in place where nothing but the cache holds it (it was copied at
    /// every update, both versions kept: memory audit 26), and kept where a
    /// reader holds it.
    #[test]
    fn a_set_no_reader_holds_is_given_up_to_its_update() {
        let key = |stamp: u64, region: u64| NzKey { cube: 1, generation: 1, stamp, region, dense: false };
        let slot = (1, 1, 5, false);
        let keys = Arc::new(KeySet::from_flat(2, (0..2000).collect()));
        let mut cache = NzCache::default();
        // Kept for two versions (no cell added between them), and another region.
        cache.insert_within(key(1, 5), Some(keys.clone()), usize::MAX);
        cache.insert_within(key(2, 5), Some(keys.clone()), usize::MAX);
        cache.insert_within(key(2, 6), Some(Arc::new(KeySet::from_flat(2, vec![1, 1]))), usize::MAX);
        // A reader holds it: kept.
        let reader = keys.clone();
        cache.give_up(slot, &keys);
        assert_eq!(cache.len(), 3);
        drop(reader);
        cache.give_up(slot, &keys);
        assert_eq!(cache.len(), 1);
        assert!(cache.get(&key(2, 6)).is_some() && cache.get(&key(1, 5)).is_none());
        assert_eq!(cache.bytes(), cache.get(&key(2, 6)).unwrap().unwrap().bytes());
        assert!(cache.stamps.get(&slot).is_none_or(|s| s.is_empty()));
        assert!(Arc::try_unwrap(keys).is_ok(), "the caller's alone");
    }

    fn set(n: u32) -> Option<Arc<FxHashSet<ElementId>>> {
        Some(Arc::new((0..n).collect()))
    }

    /// Cells widened over other positions: listed while they are few
    /// enough, refused (not bounded this way) past the limit instead of
    /// asking for the space of all of them at once.
    #[test]
    fn widening_a_set_stops_at_its_limit() {
        // Two cells of position 0, widened over positions 1 and 2.
        let src = KeySet::from_flat(3, vec![1, 0, 0, 2, 0, 0]);
        let small: Region = vec![set(3), set(10), set(20)];
        let out = expand(&src, &[1, 2], &small, false, None).expect("400 cells");
        assert_eq!(out.len(), 2 * 10 * 20);
        // 2 x 6,000 x 6,000 = 72M cells: past the limit.
        let large: Region = vec![set(3), set(6_000), set(6_000)];
        assert!(expand(&src, &[1, 2], &large, false, None).is_none());
        // Filling free positions goes the same way.
        assert!(fill(vec![1, 0, 0, 2, 0, 0], &[1, 2], &large, None).is_none());
        assert_eq!(fill(vec![1, 0, 0, 2, 0, 0], &[1, 2], &small, None).map(|k| k.len()), Some(400));
    }

    /// A set kept packed is widened to the cells a plain listing of its
    /// addresses gives: with one element at the replaced position (the
    /// packed keys changed in place) and with several and a position
    /// checked (written packed as they are made).
    #[test]
    fn widening_a_packed_set_lists_what_the_plain_listing_does() {
        let arity = 7usize;
        let mut flat = Vec::new();
        for n in 0..60_000u32 {
            for p in 0..arity as u32 {
                flat.push((n.wrapping_mul(2_654_435_761) >> (3 * p)) % (9 + 6 * p));
            }
        }
        let src = KeySet::from_flat(arity, flat);
        // (Packed: a third of what its ids take flat, or less.)
        assert!(src.len() >= 1 << 15 && src.bytes() <= src.len() * arity * 4 * 2 / 3, "{} {}", src.len(), src.bytes());
        let plain = |options: &[ElementId], even: bool| {
            let mut out = Vec::new();
            for k in src.iter().filter(|k| !even || k[0] % 2 == 0) {
                for e in options {
                    let mut k = k.to_vec();
                    k[1] = *e;
                    out.extend(k);
                }
            }
            KeySet::from_flat(arity, out)
        };
        let mut region: Region = (0..arity).map(|p| set(9 + 6 * p as u32)).collect();
        // One element, nothing checked.
        region[1] = Some(Arc::new([4].into_iter().collect()));
        let one = expand(&src, &[1], &region, false, None).expect("listed");
        assert_eq!(one, plain(&[4], false));
        // Three elements (one beyond what the source holds there), position
        // 0 checked.
        region[1] = Some(Arc::new([2, 11, 14].into_iter().collect()));
        region[0] = Some(Arc::new((0..9).filter(|e| e % 2 == 0).collect()));
        let three = expand(&src, &[1], &region, true, None).expect("listed");
        assert_eq!(three, plain(&[2, 11, 14], true));
    }

    /// Seeds widened as merged runs give the cells the plain listing does,
    /// in key order, with the positions it checks checked, over four
    /// positions (32 bits each) and over more (packed by their ids).
    #[test]
    fn widening_in_runs_lists_what_the_plain_listing_does() {
        for arity in [4usize, 7] {
            // Seeds: position 1 left at 0 (to be widened), the others by a
            // fixed scramble, several thousand of them.
            let mut flat = Vec::new();
            for n in 0..9_000u32 {
                let mut k = vec![0; arity];
                for (p, e) in k.iter_mut().enumerate() {
                    *e = if p == 1 { 0 } else { (n.wrapping_mul(2_654_435_761) >> (3 * p)) % (13 + 11 * p as u32) };
                }
                flat.extend(k);
            }
            let src = KeySet::from_flat(arity, flat);
            assert!(src.len() > 4096, "{}", src.len());
            let mut region: Region = (0..arity).map(|p| set(13 + 11 * p as u32)).collect();
            region[1] = Some(Arc::new([3, 9, 30].into_iter().collect()));
            // Position 0 is checked: every other element.
            region[0] = Some(Arc::new((0..13).filter(|e| e % 2 == 0).collect()));
            let options: Vec<(usize, Arc<Vec<ElementId>>)> = vec![(1, Arc::new(vec![3, 9, 30]))];
            let checked: Vec<(usize, Vec<u64>)> = vec![(0, vec![0b1_0101_0101_0101])];
            let runs = expand_in_runs(&src, &options, &checked, 3).expect("in runs");
            let mut plain = Vec::new();
            for k in src.iter().filter(|k| k[0] % 2 == 0) {
                for e in [3, 9, 30] {
                    let mut k = k.to_vec();
                    k[1] = e;
                    plain.extend(k);
                }
            }
            assert_eq!(runs.flat(), KeySet::from_flat(arity, plain).flat(), "arity {arity}");
            // And through \`expand\`, which takes the runs.
            assert_eq!(expand(&src, &[1], &region, true, None).expect("listed").flat(), runs.flat());
        }
    }
}
