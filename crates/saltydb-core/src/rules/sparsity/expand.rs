//! Candidate keys widened to the cells that read them, through the
//! references of the statements, to a fixed point.

use super::*;

/// An element, or the leaves beneath it when it is consolidated.
pub(in crate::rules) fn leaves_of(d: &Dimension, id: ElementId) -> FxHashSet<ElementId> {
    if d.element_type(id).is_leaf() {
        [id].into_iter().collect()
    } else {
        d.leaf_weights(id).iter().map(|(e, _)| e).collect()
    }
}

/// Replaces the substituted positions of source keys with every allowed
/// target element there. With 'check', keys outside the region are dropped
/// (otherwise the caller knows the other positions lie inside it). With a
/// filter, keys where its predicates do not hold are not listed.
pub(in crate::rules) fn expand(
    src: &KeySet,
    positions: &[usize],
    region: &Region,
    check: bool,
    filter: Option<&mut KeyFilter<'_>>,
) -> Option<KeySet> {
    // Nothing to expand leads nowhere, whatever the region leaves open. (A
    // depreciation rolled forward reads an approved amount that a version
    // does not have: the period left open by the roll-forward made the
    // empty source unbounded, and every line's every month was evaluated,
    // 400,000 cells that all came to zero.)
    if src.is_empty() {
        return Some(KeySet::empty(region.len()));
    }
    let t = std::time::Instant::now();
    let filtered = filter.is_some();
    let r = expand_inner(src, positions, region, check, filter);
    if stats::tracing() && t.elapsed() > std::time::Duration::from_millis(2) {
        let sizes: Vec<String> =
            region.iter().map(|r| r.as_ref().map_or("*".into(), |s| s.len().to_string())).collect();
        crate::diag!(
            "[expand] {:?} src {} pos {:?} check {} filtered {} out {} region [{}]",
            t.elapsed(),
            src.len(),
            positions,
            check,
            filtered,
            r.as_ref().map_or(-1, |k| k.len() as i64),
            sizes.join(",")
        );
    }
    stats::bump(|s| s.ns_expand += t.elapsed().as_nanos() as u64);
    r
}

/// How a filter's predicate applies to a listing (see `KeyFilter`).
pub(in crate::rules) enum PredUse {
    /// Reads no listed position: tested once per source key.
    Whole,
    /// Reads one listed position (index into the options) and the fixed
    /// positions: narrows that position's elements.
    Narrow { at: usize, fixed: Vec<usize> },
    /// Tested per listed key.
    Each,
}

pub(in crate::rules) fn expand_inner(
    src: &KeySet,
    positions: &[usize],
    region: &Region,
    check: bool,
    mut filter: Option<&mut KeyFilter<'_>>,
) -> Option<KeySet> {
    let arity = region.len();
    let mut options: Vec<(usize, Arc<Vec<ElementId>>)> = Vec::new();
    for p in positions {
        let mut v: Vec<ElementId> = region[*p].as_ref()?.iter().copied().collect();
        v.sort_unstable();
        options.push((*p, Arc::new(v)));
    }
    if options.iter().any(|(_, o)| o.is_empty()) {
        return Some(KeySet::empty(arity));
    }
    // Substituted positions take region elements; the others are checked.
    // (Membership as a bitset per checked position: one test per key.)
    let checked: Vec<(usize, Vec<u64>)> = if check {
        (0..arity)
            .filter(|p| !positions.contains(p))
            .filter_map(|p| region[p].as_deref().map(|s| (p, s)))
            .map(|(p, set)| {
                let top = set.iter().copied().max().map_or(0, |m| m as usize + 1);
                let mut bits = vec![0u64; top.div_ceil(64)];
                for &e in set {
                    bits[e as usize / 64] |= 1 << (e % 64);
                }
                (p, bits)
            })
            .collect()
    } else {
        Vec::new()
    };
    let combos = options.iter().fold(1usize, |a, (_, o)| a.saturating_mul(o.len()));
    let uses: Vec<PredUse> = filter.as_ref().and_then(|f| f.holds.as_ref()).map_or_else(Vec::new, |holds| {
        holds
            .preds
            .iter()
            .map(|(ps, _, _)| {
                let listed: Vec<usize> = ps.iter().copied().filter(|p| positions.contains(p)).collect();
                match listed.as_slice() {
                    [] => PredUse::Whole,
                    [l] if ps.len() <= 4 => PredUse::Narrow {
                        at: options.iter().position(|(p, _)| p == l).expect("listed"),
                        fixed: ps.iter().copied().filter(|p| p != l).collect(),
                    },
                    _ => PredUse::Each,
                }
            })
            .collect()
    });
    let narrowing = uses.iter().any(|u| matches!(u, PredUse::Narrow { .. }));
    // More keys than a set is listed with: not bounded this way (the caller
    // takes another part of an intersection, or the area's cells are
    // evaluated in blocks under a time budget). A rule reading another
    // cube's cells by a few of the reading cube's dimensions widens each
    // cell over every element of the others: 2,400 cells of a price list
    // became 10^11 cells of a sales cube, and the space for them was asked
    // for in one allocation (1 TB: the process aborted). Positions a
    // predicate narrows take few of their elements per key: what such a
    // listing makes is counted as it goes instead.
    if !narrowing && src.len().saturating_mul(combos) > EXPAND_LIMIT {
        return None;
    }
    let mut cap = filter.as_ref().map_or(usize::MAX, |f| f.cap);
    if narrowing {
        cap = cap.min(EXPAND_LIMIT);
    }
    // Every combination of every source key that passes the checks: under
    // a cap that is counted before it is made (and said: see
    // `KeyFilter::over`).
    if cap < usize::MAX
        && !narrowing
        && src.len().saturating_mul(combos) > cap
        && filter.as_ref().is_some_and(|f| f.holds.is_none())
    {
        let passing = if checked.is_empty() {
            src.len()
        } else {
            src.iter()
                .filter(|s| {
                    checked
                        .iter()
                        .all(|(p, bits)| bits.get(s[*p] as usize / 64).is_some_and(|w| w & (1 << (s[*p] % 64)) != 0))
                })
                .count()
        };
        // (As the listing below gives up: once more than the cap is made
        // with a source key still to come.)
        if passing > 0 && (passing - 1).saturating_mul(combos) > cap {
            if let Some(f) = filter.as_deref_mut() {
                f.over = Some((passing.saturating_mul(combos), true));
            }
            return None;
        }
    }
    if cap < usize::MAX && src.len() > cap {
        return None;
    }
    if filter.is_none() {
        if let Some(keys) = expand_in_runs(src, &options, &checked, combos) {
            return Some(keys);
        }
    }
    let each: Vec<usize> = (0..uses.len()).filter(|i| matches!(uses[*i], PredUse::Each)).collect();
    // A packed source whose packing holds the options too: the keys are
    // written packed as they are made. (Written flat, a million addresses
    // of six positions were unpacked, scanned for their largest ids and
    // packed again: 17 ms to 47.)
    let packing = src.packing_with(options.iter().flat_map(|(p, o)| o.iter().map(|e| (*p, *e))));
    // One element at each replaced position: when every replaced position was
    // constant across `src`, replacing those constants preserves strict store
    // sort order (no re-sort needed) and preserves aligned carried values 1-to-1!
    if combos == 1 && !src.is_empty() && src.boxes().is_empty() {
        let opt_positions: Vec<usize> = options.iter().map(|(p, _)| *p).collect();
        let const_replaced = match src.packed_constant_at(&opt_positions) {
            Some(c) => c,
            None => {
                let first_src = src.key(0);
                src.iter().all(|s| options.iter().all(|(p, _)| s[*p] == first_src[*p]))
            }
        };
        if const_replaced {
            let raw_carried = src.carried_arc().and_then(|(s, v)| s.is_empty().then_some(v));
            let unfiltered = checked.is_empty() && filter.as_ref().is_none_or(|f| f.holds.is_none());
            if unfiltered {
                if let Some(p) = &packing {
                    let kept = (0..arity).filter(|q| !options.iter().any(|(o, _)| o == q));
                    if let Some((keys, keep)) = src.projected(kept) {
                        let placed: u128 = options.iter().map(|(q, o)| p.place(*q, o[0])).sum();
                        let out: Vec<u128> = keys.iter().map(|k| (k & keep) | placed).collect();
                        let mut ks = KeySet::from_sorted_packed(p.clone(), out);
                        if let Some(vals) = raw_carried {
                            ks = ks.with_carried(Box::new([]), vals.clone());
                        }
                        return Some(ks);
                    }
                } else {
                    let replaced: Vec<(usize, ElementId)> = options.iter().map(|(p, o)| (*p, o[0])).collect();
                    if let Some((new_p, out)) = src.repack_replacing(&replaced) {
                        let mut ks = KeySet::from_sorted_packed(new_p, out);
                        if let Some(vals) = raw_carried {
                            ks = ks.with_carried(Box::new([]), vals.clone());
                        }
                        return Some(ks);
                    }
                    let mut out_flat = src.flat().into_owned();
                    for chunk in out_flat.chunks_exact_mut(arity.max(1)) {
                        for (p, o) in &options {
                            chunk[*p] = o[0];
                        }
                    }
                    let mut ks = KeySet::from_sorted_flat(arity, out_flat);
                    if let Some(vals) = raw_carried {
                        ks = ks.with_carried(Box::new([]), vals.clone());
                    }
                    return Some(ks);
                }
            } else {
                let mut out_packed: Vec<u128> = Vec::new();
                let mut out_flat: Vec<ElementId> = Vec::new();
                let mut out_vals: Option<Vec<f64>> = raw_carried.map(|_| Vec::with_capacity(src.len()));
                match &packing {
                    Some(_) => out_packed.reserve(src.len()),
                    None => out_flat.reserve(src.len() * arity),
                }
                let mut k = vec![0 as ElementId; arity];
                for (idx, s) in src.iter().enumerate() {
                    let s: &[ElementId] = &s;
                    if !checked.iter().all(|(p, bits)| {
                        bits.get(s[*p] as usize / 64).is_some_and(|w| w & (1 << (s[*p] % 64)) != 0)
                    }) {
                        continue;
                    }
                    k.copy_from_slice(s);
                    let mut ok = true;
                    if let Some(holds) = filter.as_deref_mut().and_then(|f| f.holds.as_mut()) {
                        for (i, u) in uses.iter().enumerate() {
                            if matches!(u, PredUse::Whole) && !holds.one(i, &k) {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        continue;
                    }
                    for (p, o) in &options {
                        k[*p] = o[0];
                    }
                    if let Some(holds) = filter.as_deref_mut().and_then(|f| f.holds.as_mut()) {
                        for (i, u) in uses.iter().enumerate() {
                            if !matches!(u, PredUse::Whole) && !holds.one(i, &k) {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        continue;
                    }
                    let cur_len = if packing.is_some() { out_packed.len() } else { out_flat.len() / arity.max(1) };
                    if cur_len.saturating_add(1) > cap {
                        return None;
                    }
                    match &packing {
                        Some(p) => out_packed.push(p.pack(&k).0),
                        None => out_flat.extend_from_slice(&k),
                    }
                    if let (Some(vals), Some(dst)) = (raw_carried, out_vals.as_mut()) {
                        dst.push(vals[idx]);
                    }
                }
                let mut ks = match packing {
                    Some(p) => KeySet::from_sorted_packed(p, out_packed),
                    None => KeySet::from_sorted_flat(arity, out_flat),
                };
                if let (Some(src_vals), Some(vals)) = (raw_carried, out_vals) {
                    if !vals.is_empty() {
                        let arc = if vals.len() == src_vals.len() { src_vals.clone() } else { Arc::from(vals) };
                        ks = ks.with_carried(Box::new([]), arc);
                    }
                }
                return Some(ks);
            }
        }
    }
    // One element at each replaced position, nothing checked and no
    // predicate: each packed key with those positions replaced, without
    // being unpacked (when the replaced positions were not constant in `src`).
    if let Some(p) = &packing {
        if combos == 1 && checked.is_empty() && filter.as_ref().is_none_or(|f| f.holds.is_none()) {
            let kept = (0..arity).filter(|q| !options.iter().any(|(o, _)| o == q));
            if let Some((keys, keep)) = src.projected(kept) {
                let placed: u128 = options.iter().map(|(q, o)| p.place(*q, o[0])).sum();
                let out: Vec<u128> = keys.iter().map(|k| (k & keep) | placed).collect();
                return Some(KeySet::from_packed(p.clone(), out));
            }
        }
    }
    let made = if narrowing { src.len() } else { src.len().saturating_mul(combos) };
    // A seeded roll-forward expansion where the higher-significance free
    // positions come last (e.g. `free = [Period, Measure]` with `Period < Measure`,
    // and every position above `Period` is either in `free` or constant in `src`):
    // emitting outer loops over `options` in reverse significance order and
    // inner loops over `src` produces keys ALREADY in strictly sorted store
    // order, completely eliminating the `O(N log N)` pack + sort + unpack pass!
    let stateless_narrow = uses.iter().all(|u| match u {
        PredUse::Whole => true,
        PredUse::Narrow { fixed, .. } => fixed.is_empty(),
        PredUse::Each => false,
    });
    if packing.is_none()
        && made >= 2048
        && !options.is_empty()
        && options.windows(2).all(|w| w[0].0 < w[1].0)
        && each.is_empty()
        && stateless_narrow
        && !src.is_empty()
        && src.boxes().is_empty()
    {
        let min_free = options[0].0;
        let first_src = src.key(0);
        let higher_fixed: Vec<usize> =
            (min_free + 1..arity).filter(|q| !options.iter().any(|(p, _)| p == q)).collect();
        let ordered_seeds = src.iter().all(|s| {
            higher_fixed.iter().all(|&q| s[q] == first_src[q])
                && options.iter().all(|(p, _)| s[*p] == first_src[*p])
        });
        if ordered_seeds {
            // Pre-filter single-position narrowed options once before iterating seeds!
            let mut filtered_opts: Vec<(usize, Vec<ElementId>)> =
                options.iter().map(|(p, o)| (*p, (**o).clone())).collect();
            if narrowing {
                if let Some(holds) = filter.as_deref_mut().and_then(|f| f.holds.as_mut()) {
                    let mut probe = first_src.to_vec();
                    for (i, u) in uses.iter().enumerate() {
                        if let PredUse::Narrow { at, .. } = u {
                            let p = filtered_opts[*at].0;
                            filtered_opts[*at].1.retain(|&e| {
                                probe[p] = e;
                                holds.one(i, &probe)
                            });
                        }
                    }
                }
            }
            if filtered_opts.iter().any(|(_, o)| o.is_empty()) {
                return Some(KeySet::empty(arity));
            }
            let filtered_combos = filtered_opts.iter().fold(1usize, |a, (_, o)| a.saturating_mul(o.len()));
            let mut valid_seeds: Vec<ElementId> = Vec::with_capacity(src.len() * arity);
            let mut tmp = vec![0 as ElementId; arity];
            for s in src.iter() {
                let s: &[ElementId] = &s;
                if !checked
                    .iter()
                    .all(|(p, bits)| bits.get(s[*p] as usize / 64).is_some_and(|w| w & (1 << (s[*p] % 64)) != 0))
                {
                    continue;
                }
                if let Some(holds) = filter.as_deref_mut().and_then(|f| f.holds.as_mut()) {
                    tmp.copy_from_slice(s);
                    if !(0..uses.len()).all(|i| !matches!(uses[i], PredUse::Whole) || holds.one(i, &tmp)) {
                        continue;
                    }
                }
                valid_seeds.extend_from_slice(s);
            }
            let n_seeds = valid_seeds.len() / arity.max(1);
            if n_seeds == 0 {
                return Some(KeySet::empty(arity));
            }
            if n_seeds.saturating_mul(filtered_combos) > cap {
                return None;
            }
            let total_keys = n_seeds * filtered_combos;
            let mut out_flat: Vec<ElementId> = Vec::with_capacity(total_keys * arity);
            let mut opt_idx = vec![0usize; filtered_opts.len()];
            loop {
                for seed in valid_seeds.chunks_exact(arity) {
                    let base = out_flat.len();
                    out_flat.extend_from_slice(seed);
                    for ((p, opts), &oi) in filtered_opts.iter().zip(&opt_idx) {
                        out_flat[base + *p] = opts[oi];
                    }
                }
                let mut d = 0;
                while d < filtered_opts.len() {
                    opt_idx[d] += 1;
                    if opt_idx[d] < filtered_opts[d].1.len() {
                        break;
                    }
                    opt_idx[d] = 0;
                    d += 1;
                }
                if d == filtered_opts.len() {
                    break;
                }
            }
            return Some(KeySet::from_sorted_flat(arity, out_flat));
        }
    }
    let mut packed: Vec<u128> = Vec::new();
    let mut flat: Vec<ElementId> = Vec::new();
    match &packing {
        Some(_) => packed.reserve(made),
        None => flat.reserve(made.saturating_mul(arity)),
    }
    // (Addresses made so far.)
    macro_rules! listed {
        () => {
            if packing.is_some() {
                packed.len()
            } else {
                flat.len() / arity.max(1)
            }
        };
    }
    let mut lists: Vec<Arc<Vec<ElementId>>> = options.iter().map(|(_, o)| o.clone()).collect();
    let mut k = vec![0 as ElementId; arity];
    let mut probe = vec![0 as ElementId; arity];
    let mut idx = vec![0usize; options.len()];
    'keys: for s in src.iter() {
        let s: &[ElementId] = &s;
        if !checked.iter().all(|(p, bits)| bits.get(s[*p] as usize / 64).is_some_and(|w| w & (1 << (s[*p] % 64)) != 0))
        {
            continue;
        }
        k.copy_from_slice(s);
        if listed!() > cap {
            return None;
        }
        if let Some(f) = filter.as_deref_mut().filter(|f| f.holds.is_some()) {
            let holds = f.holds.as_mut().expect("predicates");
            for (l, (_, o)) in lists.iter_mut().zip(&options) {
                if !Arc::ptr_eq(l, o) {
                    *l = o.clone();
                }
            }
            for (i, u) in uses.iter().enumerate() {
                match u {
                    PredUse::Whole => {
                        if !holds.one(i, &k) {
                            continue 'keys;
                        }
                    }
                    PredUse::Narrow { at, fixed } => {
                        // (The listed position too: one predicate may be
                        // narrowed over different positions by different
                        // listings.)
                        let p = options[*at].0;
                        let packed = fixed.iter().fold(0u128, |t, q| (t << 32) | u128::from(k[*q]));
                        let allowed = match f.narrowed.get(&(i, p, packed)) {
                            Some(a) => a.clone(),
                            None => {
                                probe.copy_from_slice(&k);
                                let a: Vec<ElementId> = match holds.equal_element(i, p, &probe) {
                                    // (An equality names its element: looked
                                    // up instead of tested at every one.)
                                    Some(found) => found
                                        .filter(|e| region[p].as_ref().is_some_and(|s| s.contains(e)))
                                        .into_iter()
                                        .collect(),
                                    None => options[*at]
                                        .1
                                        .iter()
                                        .copied()
                                        .filter(|&e| {
                                            probe[p] = e;
                                            holds.one(i, &probe)
                                        })
                                        .collect(),
                                };
                                let a = Arc::new(a);
                                f.narrowed.insert((i, p, packed), a.clone());
                                a
                            }
                        };
                        // (Several predicates on one position: what all allow.)
                        lists[*at] = if Arc::ptr_eq(&lists[*at], &options[*at].1) {
                            allowed
                        } else {
                            Arc::new(lists[*at].iter().copied().filter(|e| allowed.contains(e)).collect())
                        };
                        if lists[*at].is_empty() {
                            continue 'keys;
                        }
                    }
                    PredUse::Each => {}
                }
            }
        }
        // (What this key widens into, counted before it is written: past
        // the cap the listing stops here, not after filling memory up to it.
        // A price widened over every unit, item and partner, 5 billion
        // combinations a key, grew to 1.6 GB before it gave up.)
        if each.is_empty() {
            let n = lists.iter().fold(1usize, |a, l| a.saturating_mul(l.len()));
            if listed!().saturating_add(n) > cap {
                return None;
            }
        }
        idx.iter_mut().for_each(|i| *i = 0);
        loop {
            for ((p, _), (l, i)) in options.iter().zip(lists.iter().zip(&idx)) {
                k[*p] = l[*i];
            }
            if each.is_empty()
                || filter
                    .as_deref_mut()
                    .and_then(|f| f.holds.as_mut())
                    .is_some_and(|h| each.iter().all(|i| h.one(*i, &k)))
            {
                match &packing {
                    Some(p) => packed.push(p.pack(&k).0),
                    None => flat.extend_from_slice(&k),
                }
                // (One key's combinations count too: a price read by item
                // and month, narrowed by a predicate on the item, still
                // widened each key over every unit and partner of a sales
                // cube, and the listing grew to 116 GB.)
                if listed!() > cap {
                    return None;
                }
            }
            let mut d = 0;
            loop {
                if d == options.len() {
                    continue 'keys;
                }
                idx[d] += 1;
                if idx[d] < lists[d].len() {
                    break;
                }
                idx[d] = 0;
                d += 1;
            }
        }
    }
    Some(match packing {
        Some(p) => KeySet::from_packed(p, packed),
        None => KeySet::from_flat(arity, flat),
    })
}

/// Most combinations `expand_in_runs` makes a run apiece.
pub(in crate::rules) const EXPAND_RUNS: usize = 64;

/// Expands source keys whose substituted positions all hold one element
/// each (seeds: those positions zeroed) as one run per combination of the
/// options: a run is the source keys with those positions replaced, so in
/// key order, and the runs are merged packed. Sorting the listing whole
/// took 0.3 s of the 0.5 s a running balance's 6.2M cells were made in.
/// `None` when the keys are not of that shape or do not pack.
pub(in crate::rules) fn expand_in_runs(
    src: &KeySet,
    options: &[(usize, Arc<Vec<ElementId>>)],
    checked: &[(usize, Vec<u64>)],
    combos: usize,
) -> Option<KeySet> {
    if !(2..=EXPAND_RUNS).contains(&combos) || src.len() < 4096 || !src.boxes().is_empty() {
        return None;
    }
    let arity = src.iter().next()?.len();
    let first = src.key(0);
    let mut top = vec![0 as ElementId; arity];
    for k in src.iter() {
        let k: &[ElementId] = &k;
        for (t, e) in top.iter_mut().zip(k.iter()) {
            *t = (*t).max(*e);
        }
        if options.iter().any(|(p, _)| k[*p] != first[*p]) {
            return None;
        }
    }
    for (p, o) in options {
        top[*p] = top[*p].max(o.iter().copied().max()?);
    }
    let packing = keyset::Packing::fitting(&top)?;
    let constant: u128 = options.iter().map(|(p, _)| packing.place(*p, first[*p])).sum();
    // Each combination's elements, in their places.
    let mut placed: Vec<u128> = vec![0];
    for (p, o) in options {
        let packing = &packing;
        placed = placed.iter().flat_map(|base| o.iter().map(move |e| base | packing.place(*p, *e))).collect();
    }
    let mut runs: Vec<Vec<u128>> = (0..placed.len()).map(|_| Vec::with_capacity(src.len())).collect();
    for k in src.iter() {
        let k: &[ElementId] = &k;
        if !checked.iter().all(|(p, bits)| bits.get(k[*p] as usize / 64).is_some_and(|w| w & (1 << (k[*p] % 64)) != 0))
        {
            continue;
        }
        let (packed, over) = packing.pack(k);
        if over {
            return None;
        }
        let seed = packed - constant;
        for (run, at) in runs.iter_mut().zip(&placed) {
            run.push(seed | at);
        }
    }
    Some(KeySet::from_sorted_parts(&packing, runs))
}

/// Fills the free positions of partial keys (flat, one per cell) with every
/// allowed element (those a filter's predicates allow).
pub(in crate::rules) fn fill(
    mut partial: Vec<ElementId>,
    free: &[usize],
    region: &Region,
    filter: Option<&mut KeyFilter<'_>>,
) -> Option<KeySet> {
    let arity = region.len();
    for k in partial.chunks_exact_mut(arity.max(1)) {
        for p in free {
            k[*p] = 0;
        }
    }
    let seeded = KeySet::from_flat(arity, partial);
    expand(&seeded, free, region, true, filter)
}
