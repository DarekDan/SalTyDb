//! Consolidated cells of cubes with rules: reading many cells at once,
//! closed forms and plans for totals, slices kept and brought up to date,
//! and the sums over leaves.

use super::*;

/// Reads many cells at once. Consolidations no rule statement calculates
/// are computed as one slice: the non-zero leaves of their combined region
/// are found once, each is evaluated once and added into every requested
/// cell it rolls up to.
pub fn read_many(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    coords: &[&[ElementId]],
) -> Result<Vec<CellValue>> {
    if coords.len() >= PREFETCH_MIN_CELLS {
        let fetched = routed(|r| match r {
            Some(r) if reaches_remote(r, model, cube, compiled) => {
                Some(prefetch_remote(r, model, || read_many_inner(model, cube, compiled, dims, coords)))
            }
            _ => None,
        });
        if let Some(read) = fetched {
            return read;
        }
    }
    read_many_inner(model, cube, compiled, dims, coords)
}

pub(super) fn read_many_inner(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    coords: &[&[ElementId]],
) -> Result<Vec<CellValue>> {
    // (What the cube's caches cost: see `Cube::kept_cost`.)
    let _charging = cube.charging();
    // One evaluation: cells read along the way are shared by all of them.
    let _evaluation = DepthGuard::enter()?;
    let mut out = vec![CellValue::Number(0.0); coords.len()];
    let mut todo = Vec::new();
    // Numeric leaves of a large block go to the kernels (stored ones are
    // read near the one before, rule cells evaluated without the general
    // machinery of a single read): a grid of 100,000 leaves of a cube with
    // rules took twice what it takes in a cube without, cell by cell.
    let by_kernel = coords.len() >= tuning::kernel_min_cells();
    // Totals a statement gives go to the kernels in smaller blocks too: the
    // totals their formulas read are then summed together, not one by one
    // (96 cash-cycle metrics by version, each reading a dozen ledger totals
    // over a year: 236 ms one by one, 80 through the kernels).
    let given_by_kernel = by_kernel
        || coords.len() >= KERNEL_MIN_GIVEN
            && compiled.leaf_rules
            && coords
                .iter()
                .filter(|c| {
                    Cube::classify(dims, c) == CellKind::ConsolidatedNumeric
                        && statement_for(compiled, c, CellKind::ConsolidatedNumeric).is_some()
                })
                .take(KERNEL_MIN_GIVEN)
                .count()
                >= KERNEL_MIN_GIVEN;
    // Cells of text a statement gives: read after the numbers their
    // statements read, which are read together first.
    let mut texts: Vec<usize> = Vec::new();
    let mut leaves: Vec<usize> = Vec::new();
    // (Whether each of them is a numeric leaf: asked once, here, not again
    // in every round below.)
    let mut numeric: Vec<bool> = Vec::new();
    for (i, c) in coords.iter().enumerate() {
        let kind = Cube::classify(dims, c);
        let summed =
            kind == CellKind::ConsolidatedNumeric && compiled.leaf_rules && statement_for(compiled, c, kind).is_none();
        if summed {
            todo.push(i);
        } else if (by_kernel && kind == CellKind::Numeric)
            || (given_by_kernel && kind == CellKind::ConsolidatedNumeric && compiled.leaf_rules)
        {
            // (Totals a statement gives too: evaluated by a kernel, the
            // totals their formulas read are summed once for all of them,
            // and those too large to walk read together. One at a time,
            // each through a single read and a consolidation of its own,
            // a ledger's 140,000 such totals took 26 s.)
            leaves.push(i);
            numeric.push(kind == CellKind::Numeric);
        } else if kind == CellKind::String && cube.attribute_dimension().is_none() {
            texts.push(i);
        } else {
            out[i] = read(model, cube, compiled, dims, c)?.0;
        }
    }
    if texts.len() >= KERNEL_MIN_GIVEN {
        read_for_texts(model, cube, compiled, dims, coords, &texts);
    }
    for (n, &i) in texts.iter().enumerate() {
        crate::cancel::check_every(n, 4096)?;
        out[i] = read(model, cube, compiled, dims, coords[i])?.0;
    }
    if !leaves.is_empty() {
        crate::cancel::check()?;
        let detached = cube.detached_view();
        let sources = kernel_sources(model, cube, compiled);
        let tables = KernelSet::new(model, cube, compiled, dims, &detached, &sources, None);
        // A NaN payload no computation produces: still to be read.
        let mut values = vec![f64::from_bits(VALUE_UNSET); leaves.len()];
        // (A total whose statements fall through is summed with the grid's
        // other sums, from the cells that can be non-zero, not walked leaf
        // by leaf here.)
        kernel_rounds(&tables, &mut values, &|kernel, n| {
            let c = coords[leaves[n]];
            if numeric[n] {
                kernel.leaf(c, 0)
            } else {
                match kernel.kernels[0].given(kernel, c, 0) {
                    Some(Some(v)) => Some(v),
                    Some(None) => Some(f64::from_bits(VALUE_SUM)),
                    None => None,
                }
            }
        });
        for (n, v) in values.iter().enumerate() {
            let i = leaves[n];
            if v.to_bits() == VALUE_SUM {
                todo.push(i);
                continue;
            }
            out[i] = if v.to_bits() == VALUE_UNSET || v.to_bits() == VALUE_NONE {
                crate::cancel::check_every(n, 4096)?;
                read(model, cube, compiled, dims, coords[i])?.0
            } else {
                CellValue::Number(*v)
            };
        }
    }
    if !todo.is_empty() {
        let targets: Vec<&[ElementId]> = todo.iter().map(|&i| coords[i]).collect();
        for (&i, v) in todo.iter().zip(consolidate_many(model, cube, compiled, dims, &targets)?) {
            out[i] = CellValue::Number(v);
        }
    }
    Ok(out)
}

/// Most numbers read ahead for the cells of text of one block.
const TEXT_READS_MOST: usize = 1 << 20;

/// Reads the numbers of their own cube that the statements of a block's
/// cells of text read (`['Revenue']` in `IF(['Revenue'] = 0, 'IDLE', ...)`,
/// at each cell's own place) together, as a block of numbers is read, and
/// keeps them for the evaluation: each cell of text then finds them. (Read
/// by each cell on its own, the health of 1,501 substations, a text over
/// four figures that are totals of two other rule cubes, took 31 s where
/// the four figures take 2.9 s; a branch not taken may have its number read
/// for nothing.) What cannot be read ahead is left to the cells.
fn read_for_texts(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    coords: &[&[ElementId]],
    texts: &[usize],
) {
    let mut wanted: FxHashSet<Box<[ElementId]>> = FxHashSet::default();
    for &i in texts {
        let c = coords[i];
        let Some(s) = statement_for(compiled, c, CellKind::String) else { continue };
        let Support::Gen(gens) = &s.reads else { continue };
        for g in gens {
            let Gen::Same(subst) = g else { continue };
            if subst.is_empty() {
                continue;
            }
            let mut k = c.to_vec();
            for (p, id) in subst {
                k[*p] = *id;
            }
            if matches!(Cube::classify(dims, &k), CellKind::Numeric | CellKind::ConsolidatedNumeric) {
                wanted.insert(k.into());
            }
        }
        if wanted.len() > TEXT_READS_MOST {
            return;
        }
    }
    if wanted.len() < KERNEL_MIN_GIVEN {
        return;
    }
    let refs: Vec<&[ElementId]> = wanted.iter().map(|k| &**k).collect();
    let Ok(values) = read_many_inner(model, cube, compiled, dims, &refs) else { return };
    for (k, v) in refs.iter().zip(values) {
        if let CellValue::Number(v) = v {
            remember(cube, k, v);
        }
    }
}

/// Sums of the leaves under consolidated cells, rules included: from the
/// cache, in closed form where the rules allow it, otherwise by visiting
/// the leaves that may be non-zero (several cells as one slice).
pub(super) fn consolidate_many(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    targets: &[&[ElementId]],
) -> Result<Vec<f64>> {
    let (room, piece) = compiled.stack_room();
    crate::with_stack_of(room, piece, || consolidate_many_inner(model, cube, compiled, dims, targets))
}

pub(super) fn consolidate_many_inner(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    targets: &[&[ElementId]],
) -> Result<Vec<f64>> {
    // Consolidations leading back to themselves through closed forms run
    // out of depth: error cells, as circular references are.
    let Ok(_g) = DepthGuard::enter() else { return Ok(vec![f64::NAN; targets.len()]) };
    let stamp = dependency_stamp(model, cube, compiled);
    let structure = rules_structure(model, cube, compiled);
    let mut out = vec![0.0; targets.len()];
    let mut plans: Vec<(usize, Plan)> = Vec::new();
    let mut rest: Vec<usize> = Vec::new();
    // Totals over a few leaves of one dimension, summed from those leaves'
    // totals (see `split_total`).
    let mut splits: Vec<(usize, Vec<(Vec<ElementId>, f64)>)> = Vec::new();
    // Totals none of whose leaves a rule gives are the cube's own: read
    // together, from the sums the cube keeps up to date as it is written.
    // (Each went through the cache of rule totals and a plan of one
    // stored term: a grid of 40,000 such totals took 22 ms after a write,
    // 6 in a cube without rules.)
    let mut stored_only: Vec<usize> = Vec::new();
    // A grid read again after a write: when all of it was summed as one
    // slice the last time (none of its cells answered another way, which
    // the rules and dimensions decide, not the data), the slice is brought
    // up to date at once. Asking of each cell what covers it and whether
    // it has a closed form took 8.7 ms of the 25 a grid of 40,000 totals
    // needed after one cell was written.
    if targets.len() >= SLICE_FIRST && cacheable(stamp) && cube.rule_cache_get(structure, stamp, targets[0]).is_none() {
        // Likewise a grid of totals none of whose leaves a rule gives:
        // read from the cube's own sums as it is in a cube without rules
        // (13 ms for 40,000 of them after a write, 6.4 there).
        let (stored, slot) = {
            let mut cache = cube.slice_cache().lock();
            let stored = cache.stored_again(targets, structure, stamp);
            (stored, if stored.is_some() { None } else { cache.exact(targets, structure) })
        };
        if let Some(again) = stored {
            stats::bump(|s| {
                s.consolidations += targets.len() as u64;
                s.closed_forms += targets.len() as u64;
            });
            let values = cube.read_many(dims, targets, crate::model::structure_stamp(dims));
            let values: Vec<f64> = values.iter().map(|v| if let CellValue::Number(x) = v { *x } else { 0.0 }).collect();
            // (Asked for a second time with nothing written between: each
            // cell is remembered, and answered by itself from then on.)
            if again {
                cube.rule_cache_put_many(structure, stamp, targets.iter().zip(&values).map(|(t, v)| (&**t, *v)));
            }
            return Ok(values);
        }
        if let Some(slot) = slot {
            let mut guard = slot.lock();
            if let Some(e) = guard.as_mut() {
                if let Some(slice) = e.slice.clone() {
                    let (version, deps) = (cube.read_version(), dependency_versions(model, cube, compiled));
                    if let Some(values) =
                        reuse_slice(model, cube, compiled, dims, &slice, targets, e, version, &deps, structure, stamp)?
                    {
                        return Ok(values);
                    }
                }
            }
        }
    }
    let remembered = cube.rule_cache_get_many(structure, stamp, targets);
    let hits = remembered.iter().flatten().count() as u64;
    if hits > 0 {
        stats::bump(|s| s.consolidation_hits += hits);
    }
    for (i, t) in targets.iter().enumerate() {
        if let Some(v) = remembered[i] {
            out[i] = v;
        } else if matches!(covering(compiled, dims, t), Covered::Stored) {
            stored_only.push(i);
        } else if dims.iter().zip(*t).any(|(d, &c)| d.leaf_weights(c).is_empty()) {
            // No leaves: zero.
        } else if let Some(plan) = closed_plan(model, cube, compiled, dims, t) {
            plans.push((i, plan));
        } else if let Some(parts) = split_total(compiled, dims, t) {
            splits.push((i, parts));
        } else {
            rest.push(i);
        }
    }
    // A split pays where its parts are wanted anyway: cells of this request,
    // totals already kept, or parts other totals split into share. A total
    // alone (a version variance at the top) is summed from its leaves as one
    // cell, as cheaply as from its parts and without keeping them (a sales
    // cube's top cell 5% slower split).
    if !splits.is_empty() {
        let asked: FxHashSet<&[ElementId]> = rest.iter().map(|&i| targets[i]).collect();
        let mut uses: FxHashMap<&[ElementId], usize> = FxHashMap::default();
        for (_, ps) in &splits {
            for (c, _) in ps {
                *uses.entry(c.as_slice()).or_insert(0) += 1;
            }
        }
        // (No parts: every leaf weighs 0, the total is 0.)
        let pays = |ps: &[(Vec<ElementId>, f64)]| {
            ps.is_empty()
                || ps.iter().any(|(c, _)| {
                    asked.contains(c.as_slice())
                        || uses[c.as_slice()] > 1
                        || cube.rule_cache_get(structure, stamp, c).is_some()
                })
        };
        let paying: Vec<bool> = splits.iter().map(|(_, ps)| pays(ps)).collect();
        drop(uses);
        let mut flags = paying.into_iter();
        let (keep, alone): (Vec<_>, Vec<_>) =
            std::mem::take(&mut splits).into_iter().partition(|_| flags.next().unwrap_or(false));
        splits = keep;
        rest.extend(alone.into_iter().map(|(i, _)| i));
    }
    if !splits.is_empty() {
        // Every part once, all of them as one slice, with the cells of the
        // request that are parts.
        let mut parts: Vec<&[ElementId]> = Vec::new();
        let mut seen: FxHashMap<&[ElementId], usize> = FxHashMap::default();
        for (_, ps) in &splits {
            for (c, _) in ps {
                seen.entry(c.as_slice()).or_insert_with(|| {
                    parts.push(c.as_slice());
                    parts.len() - 1
                });
            }
        }
        let values = {
            SPLITTING.with(|s| s.set(true));
            let values = consolidate_many(model, cube, compiled, dims, &parts);
            SPLITTING.with(|s| s.set(false));
            values?
        };
        for (i, ps) in &splits {
            let mut sum = crate::value::Sum::default();
            for (c, w) in ps {
                sum.add(w * values[seen[c.as_slice()]]);
            }
            out[*i] = sum.value();
        }
        // (Kept a batch per lock, not a lock per total; so below.)
        cube.rule_cache_put_many(structure, stamp, splits.iter().map(|(i, _)| (targets[*i], out[*i])));
        // (Cells asked for that are parts: summed with them.)
        rest.retain(|&i| match seen.get(targets[i]) {
            Some(&n) => {
                out[i] = values[n];
                false
            }
            None => true,
        });
    }
    if stored_only.len() == targets.len() && targets.len() >= SLICE_FIRST {
        cube.slice_cache().lock().note_all_stored(targets, structure);
    }
    if !stored_only.is_empty() {
        // (Counted as the closed forms they are: one stored term each.)
        stats::bump(|s| {
            s.consolidations += stored_only.len() as u64;
            s.closed_forms += stored_only.len() as u64;
        });
        let cells: Vec<&[ElementId]> = stored_only.iter().map(|&i| targets[i]).collect();
        let values = cube.read_many(dims, &cells, crate::model::structure_stamp(dims));
        for (&i, v) in stored_only.iter().zip(&values) {
            if let CellValue::Number(x) = v {
                out[i] = *x;
            }
        }
        // (Found without asking which rules cover them while nothing is
        // written.)
        cube.rule_cache_put_many(
            structure,
            stamp,
            stored_only.iter().zip(&values).filter_map(|(&i, v)| match v {
                CellValue::Number(x) => Some((targets[i], *x)),
                _ => None,
            }),
        );
    }
    if !plans.is_empty() {
        stats::bump(|s| {
            s.consolidations += plans.len() as u64;
            s.closed_forms += plans.len() as u64;
        });
        // What the plans read: stored sums together, sums with rules
        // together (each cell once).
        let mut stored: Vec<&[ElementId]> = Vec::new();
        let mut natural: Vec<&[ElementId]> = Vec::new();
        let mut seen: FxHashMap<&[ElementId], usize> = FxHashMap::default();
        // The other cells of the cube the plans read (leaves a rule gives),
        // each once and as one block: read one at a time, each went through
        // the general evaluation, and each total its statement reads was a
        // consolidation of its own (a reconciliation's variance by plant read
        // 32,000 such leaves, 2.6 s; as a block 0.1 s).
        let mut single: Vec<&[ElementId]> = Vec::new();
        let mut seen_single: FxHashMap<&[ElementId], usize> = FxHashMap::default();
        for (_, plan) in &plans {
            for (_, source, c) in &plan.terms {
                match source {
                    Source::Stored => stored.push(c.as_slice()),
                    Source::Natural if Cube::classify(dims, c) == CellKind::ConsolidatedNumeric => {
                        seen.entry(c.as_slice()).or_insert_with(|| {
                            natural.push(c.as_slice());
                            natural.len() - 1
                        });
                    }
                    Source::Natural => {
                        seen_single.entry(c.as_slice()).or_insert_with(|| {
                            single.push(c.as_slice());
                            single.len() - 1
                        });
                    }
                    Source::Foreign(_) => {}
                }
            }
        }
        let number = |v: &CellValue| if let CellValue::Number(n) = v { *n } else { 0.0 };
        let stored = cube.read_many(dims, &stored, crate::model::structure_stamp(dims));
        let natural =
            if natural.is_empty() { Vec::new() } else { consolidate_many(model, cube, compiled, dims, &natural)? };
        // (Out of depth, as a rule leading back to itself is: error cells,
        // as the totals here are.)
        let single = match DepthGuard::enter() {
            _ if single.is_empty() => Vec::new(),
            Ok(room) => {
                drop(room);
                read_many_inner(model, cube, compiled, dims, &single)?
            }
            Err(_) => vec![CellValue::Number(f64::NAN); single.len()],
        };
        // Other cubes' sums, a cube at a time.
        let mut foreign: FxHashMap<(usize, &[ElementId]), f64> = FxHashMap::default();
        let mut wanted: Vec<(&Arc<Cube>, Vec<&[ElementId]>)> = Vec::new();
        for (_, plan) in &plans {
            for (_, source, c) in &plan.terms {
                if let Source::Foreign(k) = source {
                    let other = &plan.cubes[*k];
                    match wanted.iter_mut().find(|(o, _)| Arc::ptr_eq(o, other)) {
                        Some((_, cells)) => cells.push(c.as_slice()),
                        None => wanted.push((other, vec![c.as_slice()])),
                    }
                }
            }
        }
        for (other, mut cells) in wanted {
            cells.sort_unstable();
            cells.dedup();
            let key = other.instance() as usize;
            for (c, v) in cells.iter().zip(leaf_sums(model, other, &cells)?) {
                foreign.insert((key, c), v);
            }
        }
        let mut next_stored = 0;
        for (i, plan) in &plans {
            let mut v = plan.constant;
            for (coef, source, c) in &plan.terms {
                let x = match source {
                    Source::Stored => {
                        next_stored += 1;
                        number(&stored[next_stored - 1])
                    }
                    Source::Natural => match seen.get(c.as_slice()) {
                        Some(&n) => natural[n],
                        None => match seen_single.get(c.as_slice()) {
                            Some(&n) => number(&single[n]),
                            None => number(&read(model, cube, compiled, dims, c)?.0),
                        },
                    },
                    Source::Foreign(k) => {
                        foreign.get(&(plan.cubes[*k].instance() as usize, c.as_slice())).copied().unwrap_or(0.0)
                    }
                };
                v += coef * x;
            }
            out[*i] = v;
        }
        cube.rule_cache_put_many(structure, stamp, plans.iter().map(|(i, _)| (targets[*i], out[*i])));
    }
    // The sums that visit leaves: when another request is working the same
    // ones out (a report opened by several users after a write), this one
    // waits for it and takes them from the cache instead of doing the same
    // work beside it.
    let _flight = if rest.is_empty() {
        None
    } else {
        let mut h = rustc_hash::FxHasher::default();
        for &i in &rest {
            std::hash::Hash::hash(targets[i], &mut h);
        }
        let key = (cube.instance() as usize, structure, stamp, std::hash::Hasher::finish(&h));
        let (flight, waited) = Flight::join(key);
        if waited {
            let cells: Vec<&[ElementId]> = rest.iter().map(|&i| targets[i]).collect();
            let mut kept = cube.rule_cache_get_many(structure, stamp, &cells).into_iter();
            rest.retain(|&i| match kept.next().flatten() {
                Some(v) => {
                    stats::bump(|s| s.consolidation_hits += 1);
                    out[i] = v;
                    false
                }
                None => true,
            });
        }
        flight
    };
    match rest.len() {
        0 => {}
        1 => {
            let t = targets[rest[0]];
            out[rest[0]] = match updated_consolidation(model, cube, compiled, dims, t, structure, stamp)? {
                Some(v) => v,
                None => consolidate_leaves(model, cube, compiled, dims, t, structure, stamp)?,
            }
        }
        _ => {
            let cells: Vec<&[ElementId]> = rest.iter().map(|&i| targets[i]).collect();
            for (&i, v) in rest.iter().zip(consolidate_slice(model, cube, compiled, dims, &cells, structure, stamp)?) {
                out[i] = v;
            }
        }
    }
    Ok(out)
}

thread_local! {
    /// Set while the parts of split totals are worked out: they are not
    /// split again (a part per combination of several small dimensions).
    pub(super) static SPLITTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Totals split over at most this many leaves of one dimension.
pub(super) const SPLIT_LEAVES: usize = 16;

/// A total over a consolidation of few leaves in one dimension (a variance
/// of two scenarios, a blend, a currency group) as the weighted sum of the
/// totals at those leaves, when no statement gives those totals: they hold
/// exactly the leaves of the total between them, and are the cells a grid
/// beside it asks for or other such totals share. Each consolidation was
/// summed from its own leaves: eleven scenarios, six of them rollups of the
/// other five, visited 3.6 million leaf cells of a sales cube where the five
/// hold 1 million. The dimension whose element has the fewest leaves is
/// taken; none when the cell is not consolidated in another dimension (the
/// parts would be leaves, whose own rules give them).
pub(super) fn split_total(
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    t: &[ElementId],
) -> Option<Vec<(Vec<ElementId>, f64)>> {
    if SPLITTING.with(std::cell::Cell::get) {
        return None;
    }
    let mut best: Option<(usize, crate::dimension::LeafWeights)> = None;
    let mut consolidated = 0;
    for (d, (dim, &e)) in dims.iter().zip(t).enumerate() {
        if dim.element(e).is_some_and(|x| x.etype.is_leaf()) {
            continue;
        }
        consolidated += 1;
        let leaves = dim.leaf_weights(e);
        if leaves.len() <= SPLIT_LEAVES && best.as_ref().is_none_or(|(_, b)| leaves.len() < b.len()) {
            best = Some((d, leaves));
        }
    }
    let (d, leaves) = best?;
    if consolidated < 2 {
        return None;
    }
    let mut parts = Vec::with_capacity(leaves.len());
    for (l, w) in leaves.iter() {
        // A leaf whose weights cancel (1 by one path, -1 by another) adds
        // nothing unless it holds an error cell, which makes the total
        // one: left to the sum over the leaves, which has it so. (Left
        // out here, the total was a number split and an error cell not.)
        if w == 0.0 {
            return None;
        }
        let mut c = t.to_vec();
        c[d] = l;
        if statement_for(compiled, &c, CellKind::ConsolidatedNumeric).is_some() {
            return None;
        }
        parts.push((c, w));
    }
    Some(parts)
}

/// The sums of the leaves under cells of a cube, rules included (a leaf:
/// its value; a consolidated cell: its leaves, whatever statement gives the
/// cell itself).
pub(super) fn leaf_sums(model: &Model, cube: &Cube, cells: &[&[ElementId]]) -> Result<Vec<f64>> {
    let dims = model.cube_dims(cube)?;
    let compiled = model.cube_rules(cube).map(|r| r.compiled(model, cube));
    let number = |v: &CellValue| if let CellValue::Number(n) = v { *n } else { 0.0 };
    match compiled.as_deref() {
        Some(Ok(c)) => {
            let mut out = vec![0.0; cells.len()];
            let (mut totals, mut at) = (Vec::new(), Vec::new());
            for (i, k) in cells.iter().enumerate() {
                if Cube::classify(&dims, k) != CellKind::ConsolidatedNumeric {
                    out[i] = number(&read(model, cube, c, &dims, k)?.0);
                } else if c.leaf_rules {
                    totals.push(*k);
                    at.push(i);
                } else {
                    out[i] = number(&cube.read(&dims, k, crate::model::structure_stamp(&dims)));
                }
            }
            if !totals.is_empty() {
                for (i, v) in at.into_iter().zip(consolidate_many(model, cube, c, &dims, &totals)?) {
                    out[i] = v;
                }
            }
            Ok(out)
        }
        _ => Ok(cube.read_many(&dims, cells, crate::model::structure_stamp(&dims)).iter().map(number).collect()),
    }
}

/// Grids of this many cells or more are looked for among the slices kept
/// before their cells are looked at one by one.
pub(super) const SLICE_FIRST: usize = 256;

/// Consolidations being worked out, by cube, structure, data stamp and
/// cells: a request for the same ones waits for the first (see
/// `consolidate_many_inner`).
pub(super) static FLIGHTS: std::sync::LazyLock<
    parking_lot::Mutex<FxHashMap<(usize, u64, u64, u64), Arc<(parking_lot::Mutex<bool>, parking_lot::Condvar)>>>,
> = std::sync::LazyLock::new(Default::default);

thread_local! {
    /// Whether this thread is working a registered computation out. What
    /// it computes within that neither registers nor waits, so a thread
    /// that waits holds nothing another could wait for.
    pub(super) static FLYING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A registered computation; dropping it lets the waiting requests go on.
pub(super) struct Flight(pub(super) (usize, u64, u64, u64));

impl Flight {
    /// Registers the computation, or waits for the one registered. Gives
    /// the registration (none after waiting, and none within another) and
    /// whether it waited.
    pub(super) fn join(key: (usize, u64, u64, u64)) -> (Option<Flight>, bool) {
        if FLYING.with(|f| f.get()) {
            return (None, false);
        }
        let running = {
            let mut flights = FLIGHTS.lock();
            match flights.get(&key) {
                Some(f) => Some(f.clone()),
                None => {
                    flights.insert(key, Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new())));
                    None
                }
            }
        };
        let Some(running) = running else {
            FLYING.with(|f| f.set(true));
            return (Some(Flight(key)), false);
        };
        let mut done = running.0.lock();
        while !*done && !crate::cancel::cancelled() {
            running.1.wait_for(&mut done, std::time::Duration::from_millis(50));
        }
        (None, true)
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        FLYING.with(|f| f.set(false));
        if let Some(flight) = FLIGHTS.lock().remove(&self.0) {
            *flight.0.lock() = true;
            flight.1.notify_all();
        }
    }
}

/// What a closed form reads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Source {
    /// The sum of a cell's leaves, rules included (the value of a leaf).
    Natural,
    /// The sum of a cell's stored leaves (no statement applies to them).
    Stored,
    /// The sum of the leaves of a cell of another cube (`Plan::cubes`).
    Foreign(usize),
}

/// A consolidation as a constant plus weighted values of other cells.
#[derive(Debug, Default)]
pub(super) struct Plan {
    pub(super) constant: f64,
    pub(super) terms: Vec<(f64, Source, Vec<ElementId>)>,
    /// The other cubes `Source::Foreign` terms read.
    pub(super) cubes: Vec<Arc<Cube>>,
}

/// Most cells a closed form splits a consolidation into (where statements
/// cover only some of its leaves).
pub(super) const SPLIT_LIMIT: usize = 64;
/// Most element combinations a closed form evaluates a dimension-only
/// factor over: with a cell reference (each one reads a cell), and without.
pub(super) const FACTOR_CELLS: usize = 256;
pub(super) const FACTOR_EVALS: usize = 65_536;

/// Which statement calculates the leaves of a cell.
pub(super) enum Covered<'a> {
    /// None: they are stored cells.
    Stored,
    /// One statement, for all of them.
    Statement(&'a CStmt),
    /// A statement covers some of the leaves at this position only.
    Partly(usize),
}

/// Which statement calculates the leaves of a cell. A leaf element that no
/// statement names at its position is answered as every other such leaf
/// is, so answers are kept by the cell with those leaves put together: a
/// reconciliation's totals by plant and month asked 231,000 times, 0.5 µs a
/// time (113 ms of a query of 0.33 s), for a few hundred cells so masked.
pub(super) fn covering<'a>(compiled: &'a Compiled, dims: &[Arc<Dimension>], coords: &[ElementId]) -> Covered<'a> {
    let structure = crate::model::structure_stamp(dims);
    let named = compiled.named_at.get_or_init(|| {
        let mut named = vec![FxHashSet::default(); dims.len()];
        for s in &compiled.statements {
            for (p, ids) in &s.area {
                if let Some(n) = named.get_mut(*p) {
                    n.extend(ids.iter().copied());
                }
            }
        }
        named
    });
    // (Masked outside any lock, and looked up where it is made: a block
    // was allocated for the key of every cell asked about, whether or not
    // its answer was known.)
    let masked: smallvec::SmallVec<[ElementId; 16]> = coords
        .iter()
        .zip(dims)
        .zip(named.iter())
        .map(|((&c, d), n)| if d.element_type(c).is_leaf() && !n.contains(&c) { UNNAMED_LEAF } else { c })
        .collect();
    let as_covered = |at: CoveredAt| match at {
        CoveredAt::Stored => Covered::Stored,
        CoveredAt::Statement(i) => Covered::Statement(&compiled.statements[i as usize]),
        CoveredAt::Partly(p) => Covered::Partly(p),
    };
    // A stripe keeps the answers of one structure: those of another are
    // never given (a total a statement covered whole is covered partly once
    // a leaf it does not name is added under it, the masked cell the same).
    let kept = compiled
        .covered
        .read(&masked, |memo| if memo.structure == structure { memo.answers.get(&masked[..]).copied() } else { None })
        .flatten();
    if let Some(at) = kept {
        return as_covered(at);
    }
    let at = covering_cell(compiled, dims, coords);
    compiled.covered.write(&masked, |memo| {
        if memo.structure != structure || memo.answers.len() >= crate::striped::share(COVERED_MEMO) {
            memo.structure = structure;
            memo.answers.clear();
        }
        memo.answers.insert(masked.as_slice().into(), at);
    });
    as_covered(at)
}

pub(super) fn covering_cell(compiled: &Compiled, dims: &[Arc<Dimension>], coords: &[ElementId]) -> CoveredAt {
    // Every statement counts: the first whose area holds a leaf decides,
    // and one for other cell kinds leaves the leaf stored.
    // The leaves under the cell, per position, looked up once.
    let mut under: Vec<Option<crate::dimension::LeafWeights>> = vec![None; coords.len()];
    // With an index: only the statements naming a leaf of the cell at the
    // indexed position (or leaving it open) can hold one of its leaves.
    let candidates: Option<Vec<u32>> = compiled.index.as_ref().and_then(|ix| {
        let c = coords[ix.pos];
        let mut out: Vec<u32> = ix.open.clone();
        if dims[ix.pos].element_type(c).is_leaf() {
            out.extend_from_slice(ix.by_element.get(&c).map_or(&[][..], Vec::as_slice));
        } else {
            let leaves = dims[ix.pos].leaf_weights(c);
            // More leaves than named elements: every statement may match.
            if leaves.len() > ix.by_element.len() {
                return None;
            }
            for (e, _) in leaves.iter() {
                if let Some(list) = ix.by_element.get(&e) {
                    out.extend_from_slice(list);
                }
            }
            under[ix.pos] = Some(leaves);
        }
        out.sort_unstable();
        out.dedup();
        Some(out)
    });
    let all = 0..compiled.statements.len() as u32;
    let order: &mut dyn Iterator<Item = u32> = match &candidates {
        Some(c) => &mut c.iter().copied(),
        None => &mut all.into_iter(),
    };
    'statements: for (i, s) in order.map(|i| (i, &compiled.statements[i as usize])) {
        // A statement for another kind of cell (a string statement, a `C:`
        // one) decides nothing about numeric leaves: the next is tried, as
        // for a leaf read by itself. (A string statement ahead of a numeric
        // one left the leaves in its area to their stored values here, so
        // the total left out what the numeric statement gives them.)
        let leaf = matches!(s.qualifier, Qualifier::Any | Qualifier::Leaf);
        if !leaf {
            continue;
        }
        let mut partly = None;
        for (p, ids) in &s.area {
            let c = coords[*p];
            if dims[*p].element_type(c).is_leaf() {
                if ids.binary_search(&c).is_err() {
                    continue 'statements;
                }
                continue;
            }
            let leaves = under[*p].get_or_insert_with(|| dims[*p].leaf_weights(c));
            let inside = leaves.iter().filter(|(e, _)| ids.binary_search(e).is_ok()).count();
            if inside == 0 {
                continue 'statements;
            }
            if inside < leaves.len() && partly.is_none() {
                partly = Some(*p);
            }
        }
        return match partly {
            Some(p) => CoveredAt::Partly(p),
            None => CoveredAt::Statement(i),
        };
    }
    CoveredAt::Stored
}

/// The closed form of a consolidation, when one saves visiting leaves:
/// cells no statement applies to are stored sums, and a linear statement's
/// sum is the same combination of the sums of the cells it reads. `None`
/// when the leaves have to be visited.
pub(super) fn closed_plan(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    coords: &[ElementId],
) -> Option<Plan> {
    let mut plan = Plan::default();
    let mut work: Vec<(f64, Vec<ElementId>)> = vec![(1.0, coords.to_vec())];
    let (mut cells, mut closed) = (0usize, 0usize);
    while let Some((w, c)) = work.pop() {
        match covering(compiled, dims, &c) {
            Covered::Partly(p) => {
                let leaves = dims[p].leaf_weights(c[p]);
                if work.len() + cells + leaves.len() > SPLIT_LIMIT {
                    return None;
                }
                for (e, x) in leaves.iter() {
                    let mut part = c.clone();
                    part[p] = e;
                    work.push((w * x, part));
                }
            }
            Covered::Stored => {
                cells += 1;
                closed += 1;
                plan.terms.push((w, Source::Stored, c));
            }
            Covered::Statement(s) => {
                cells += 1;
                let done = s
                    .linear
                    .as_ref()
                    .is_some_and(|terms| linear_plan(model, cube, compiled, dims, &c, w, terms, &mut plan))
                    || s.piecewise
                        .as_deref()
                        .is_some_and(|pw| piecewise_plan(model, cube, compiled, dims, &c, w, pw, &mut plan));
                if done {
                    closed += 1;
                } else {
                    // By its leaves.
                    plan.terms.push((w, Source::Natural, c));
                }
            }
        }
    }
    (closed > 0).then_some(plan)
}

/// Adds the sum of a linear statement over the leaves of `coords` (times
/// `w`) to a plan. `false` (nothing added) when a dimension-only factor
/// ranges over too many elements or cannot be evaluated.
pub(super) fn linear_plan(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    coords: &[ElementId],
    w: f64,
    terms: &[Term],
    plan: &mut Plan,
) -> bool {
    let leaves: Vec<crate::dimension::LeafWeights> = dims.iter().zip(coords).map(|(d, &c)| d.leaf_weights(c)).collect();
    let sums: Vec<f64> = leaves.iter().map(|l| l.iter().map(|(_, x)| x).sum()).collect();
    let mut constant = 0.0;
    let mut added: Vec<(f64, Source, Vec<ElementId>)> = Vec::new();
    let mut cubes: Vec<Arc<Cube>> = plan.cubes.clone();
    for t in terms {
        // A cell of another cube: its arguments resolved, the positions
        // passed to it, and where it is in `cubes`. (Where elements pass,
        // its dimension must be this cube's, so a total passed sums the
        // same leaves with the same weights there.)
        let foreign = match t.db.as_deref() {
            None => None,
            Some((name, args)) => {
                if !reads_here(model, cube, Some(compiled)) {
                    return false;
                }
                let Ok(other) = model.cube(name) else { return false };
                let Ok(odims) = model.cube_dims(other) else { return false };
                if odims.len() != args.len() || std::ptr::eq(&**other, cube) {
                    return false;
                }
                let mut fixed: Vec<Option<ElementId>> = Vec::with_capacity(args.len());
                let mut passed = Vec::new();
                for (i, (od, a)) in odims.iter().zip(args).enumerate() {
                    // (Of a total: no text.)
                    let number = |id| od.element_type(id) != ElementType::String || i + 1 != odims.len();
                    match a {
                        LinearArg::Pos(p) => {
                            if !Arc::ptr_eq(od, &dims[*p]) {
                                return false;
                            }
                            passed.push(*p);
                            fixed.push(None);
                        }
                        LinearArg::Name(e) => match lookup(od, e) {
                            Some(id) if number(id) => fixed.push(Some(id)),
                            _ => return false,
                        },
                    }
                }
                // A consolidated element named: each leaf then reads a total
                // of the other cube, and the sum of those is the sum of
                // that cube's leaves only where none of its statements
                // gives such a total (one that does gives its own value,
                // which was left out for the leaves' sum).
                let total_named = odims
                    .iter()
                    .zip(&fixed)
                    .any(|(od, f)| f.is_some_and(|id| od.element_type(id) == ElementType::Consolidated));
                if total_named {
                    if let Some(rules) = model.compiled_rules(other) {
                        let Ok(rules) = rules.as_ref() else { return false };
                        let may_give = rules.statements.iter().any(|s| {
                            qualifier_applies(&s.qualifier, CellKind::ConsolidatedNumeric)
                                && s.area
                                    .iter()
                                    .all(|(p, ids)| fixed[*p].is_none_or(|id| ids.binary_search(&id).is_ok()))
                        });
                        if may_give {
                            return false;
                        }
                    }
                }
                let at = match cubes.iter().position(|c| Arc::ptr_eq(c, other)) {
                    Some(i) => i,
                    None => {
                        cubes.push(other.clone());
                        cubes.len() - 1
                    }
                };
                Some((args, fixed, passed, at))
            }
        };
        let foreign_key = |coords: &[ElementId]| -> Vec<ElementId> {
            let Some((args, fixed, _, _)) = foreign.as_ref() else { return Vec::new() };
            args.iter()
                .zip(fixed)
                .map(|(a, f)| match (a, f) {
                    (LinearArg::Pos(p), _) => coords[*p],
                    (_, Some(id)) => *id,
                    (_, None) => 0,
                })
                .collect()
        };
        if let Some((_, _, passed, at)) = &foreign {
            if t.factor.is_none() {
                let x: f64 =
                    w * t.coef * (0..dims.len()).filter(|p| !passed.contains(p)).map(|p| sums[p]).product::<f64>();
                added.push((x, Source::Foreign(*at), foreign_key(coords)));
                continue;
            }
        }
        let cell: &[(usize, ElementId)] = t.cell.as_deref().unwrap_or(&[]);
        let substituted = |p: usize| cell.iter().any(|(q, _)| *q == p);
        let Some((factor, positions)) = &t.factor else {
            // The substituted positions sum out; the rest is the cell read.
            if t.cell.is_some() {
                let mut k = coords.to_vec();
                let mut x = w * t.coef;
                for (p, id) in cell {
                    x *= sums[*p];
                    k[*p] = *id;
                }
                added.push((x, Source::Natural, k));
            } else {
                constant += w * t.coef * sums.iter().product::<f64>();
            }
            continue;
        };
        // The factor's value per combination of the elements it reads.
        let combos = positions.iter().fold(1usize, |a, p| a.saturating_mul(leaves[*p].len()));
        if combos > if t.cell.is_some() || foreign.is_some() { FACTOR_CELLS } else { FACTOR_EVALS } {
            // A product of factors over separate positions (a partner's
            // discount times a rate by item: 6,000 x 5,000 combinations)
            // sums as the product of each factor's sum.
            if t.cell.is_none() && foreign.is_none() {
                if let Some(v) = separable_sum(model, cube, compiled, dims, coords, &leaves, factor) {
                    let outside: f64 = (0..dims.len()).filter(|p| !positions.contains(p)).map(|p| sums[p]).product();
                    constant += w * t.coef * v * outside;
                    continue;
                }
            }
            return false;
        }
        let outside: f64 =
            (0..dims.len()).filter(|p| !positions.contains(p) && !substituted(*p)).map(|p| sums[p]).product();
        let summed: f64 = cell.iter().filter(|(p, _)| !positions.contains(p)).map(|(p, _)| sums[*p]).product();
        let mut at = coords.to_vec();
        let mut idx = vec![0usize; positions.len()];
        // (The factor's parts over fewer positions are worked out once each.)
        let mut parts = PredParts::default();
        'combos: loop {
            let mut wd = 1.0;
            for (p, i) in positions.iter().zip(&idx) {
                let (e, x) = leaves[*p].get(*i);
                at[*p] = e;
                wd *= x;
            }
            let ctx = Ctx { model, cube, compiled, dims, coords: &at, leaf: false, totals: None };
            let Some(f) = parts.value(&ctx, factor, positions.len()) else { return false };
            if !f.is_finite() {
                return false;
            }
            if f != 0.0 {
                if let Some((_, _, passed, i)) = &foreign {
                    let rest: f64 = (0..dims.len())
                        .filter(|p| !passed.contains(p) && !positions.contains(p))
                        .map(|p| sums[p])
                        .product();
                    added.push((w * t.coef * wd * f * rest, Source::Foreign(*i), foreign_key(&at)));
                } else if t.cell.is_some() {
                    let mut k = at.clone();
                    for (p, id) in cell {
                        k[*p] = *id;
                    }
                    added.push((w * t.coef * wd * f * summed, Source::Natural, k));
                } else {
                    constant += w * t.coef * wd * f * outside;
                }
            }
            for d in 0..positions.len() {
                idx[d] += 1;
                if idx[d] < leaves[positions[d]].len() {
                    continue 'combos;
                }
                idx[d] = 0;
            }
            break;
        }
    }
    plan.constant += constant;
    plan.terms.extend(added);
    plan.cubes = cubes;
    true
}

/// Most cells where the condition of a piecewise statement can hold that
/// its closed form visits.
pub(super) const PIECEWISE_CELLS: u128 = 1 << 20;

/// Adds the sum of a statement `IF(c, a, b)` over the leaves of `coords`
/// (times `w`) to a plan: the closed form of `b` over all of them, plus,
/// at each leaf where `c` can hold, the statement's value less `b` there
/// (0 where `c` does not hold after all). A discount rate taken from an
/// override where one is entered and from the partner otherwise covers
/// every cell of a sales cube (64 billion): its total was refused.
pub(super) fn piecewise_plan(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    coords: &[ElementId],
    w: f64,
    pw: &Piecewise,
    plan: &mut Plan,
) -> bool {
    let mut part = Plan { cubes: plan.cubes.clone(), ..Plan::default() };
    if !linear_plan(model, cube, compiled, dims, coords, w, &pw.base, &mut part) {
        return false;
    }
    let leaves: Vec<FxHashMap<ElementId, f64>> =
        dims.iter().zip(coords).map(|(d, &c)| d.leaf_weights(c).iter().collect()).collect();
    let region: Region =
        leaves.iter().map(|m| Some(Arc::new(m.keys().copied().collect::<FxHashSet<ElementId>>()))).collect();
    let Ok(Some(keys)) = support_keys(model, cube, compiled, dims, &pw.holds, &region, 0) else { return false };
    if keys.cells() > PIECEWISE_CELLS {
        return false;
    }
    let mut correction = crate::value::Sum::default();
    let mut visit = |k: &[ElementId]| -> Result<()> {
        let wk: f64 = k.iter().zip(&leaves).map(|(e, m)| m.get(e).copied().unwrap_or(0.0)).product();
        if wk == 0.0 {
            return Ok(());
        }
        let v = match read(model, cube, compiled, dims, k)?.0 {
            CellValue::Number(n) => n,
            CellValue::String(_) => 0.0,
        };
        let ctx = Ctx { model, cube, compiled, dims, coords: k, leaf: true, totals: None };
        let b = eval(&ctx, &pw.base_expr)?.num();
        correction.add(w * wk * (v - b));
        Ok(())
    };
    for k in keys.iter() {
        if visit(&k).is_err() {
            return false;
        }
    }
    let boxes = keys.boxes();
    for (i, b) in boxes.iter().enumerate() {
        if b.for_each_block(&boxes[..i], 4096, |block| block.iter().try_for_each(|k| visit(&k))).is_err() {
            return false;
        }
    }
    plan.constant += part.constant + correction.value();
    plan.terms.extend(part.terms);
    plan.cubes = part.cubes;
    true
}

/// The sum, over the combinations of the leaves of `coords` at the positions
/// it reads, of a dimension-only product whose factors fall into groups over
/// separate positions, each group evaluated over its own combinations only.
/// `None` when a group still has too many.
pub(super) fn separable_sum(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    coords: &[ElementId],
    leaves: &[crate::dimension::LeafWeights],
    factor: &CExpr,
) -> Option<f64> {
    fn flatten<'e>(e: &'e CExpr, out: &mut Vec<&'e CExpr>) {
        match e {
            CExpr::Bin(Op::Mul, a, b) => {
                flatten(a, out);
                flatten(b, out);
            }
            other => out.push(other),
        }
    }
    let mut parts = Vec::new();
    flatten(factor, &mut parts);
    // Groups: factors joined while they share a position.
    let mut groups: Vec<(Vec<usize>, Vec<&CExpr>)> = Vec::new();
    for p in parts {
        let mut positions = Vec::new();
        if !dim_only(p, &mut positions) {
            return None;
        }
        positions.sort_unstable();
        positions.dedup();
        let mut merged = (positions, vec![p]);
        let mut i = 0;
        while i < groups.len() {
            if groups[i].0.iter().any(|q| merged.0.contains(q)) {
                let (ps, es) = groups.swap_remove(i);
                merged.0.extend(ps);
                merged.0.sort_unstable();
                merged.0.dedup();
                merged.1.extend(es);
            } else {
                i += 1;
            }
        }
        groups.push(merged);
    }
    if groups.len() < 2 {
        return None;
    }
    let mut total = 1.0;
    let mut at = coords.to_vec();
    for (positions, es) in &groups {
        let combos = positions.iter().fold(1usize, |a, p| a.saturating_mul(leaves[*p].len()));
        if combos > FACTOR_EVALS {
            return None;
        }
        let mut sum = crate::value::Sum::default();
        let mut idx = vec![0usize; positions.len()];
        'combos: loop {
            let mut wd = 1.0;
            for (p, i) in positions.iter().zip(&idx) {
                let (e, x) = leaves[*p].get(*i);
                at[*p] = e;
                wd *= x;
            }
            let ctx = Ctx { model, cube, compiled, dims, coords: &at, leaf: false, totals: None };
            let mut v = wd;
            for e in es {
                let x = eval(&ctx, e).ok()?.num();
                if !x.is_finite() {
                    return None;
                }
                v *= x;
            }
            sum.add(v);
            for d in 0..positions.len() {
                idx[d] += 1;
                if idx[d] < leaves[positions[d]].len() {
                    continue 'combos;
                }
                idx[d] = 0;
            }
            break;
        }
        total *= sum.value();
    }
    Some(total)
}

/// A kept slice's values as they are now: as is when nothing changed, else
/// brought up to date from its kept leaf values or through the dependency
/// sets. `None` when it has to be computed again.
pub(super) fn reuse_slice(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    slice: &crate::slice::Slice,
    targets: &[&[ElementId]],
    e: &mut crate::slice::SliceEntry,
    version: u64,
    deps: &[u64],
    structure: u64,
    stamp: u64,
) -> Result<Option<Vec<f64>>> {
    if e.deps == deps && e.version == version {
        stats::bump(|s| s.slices_reused += 1);
        return Ok(Some(e.values()));
    }
    if e.deps == deps && e.version < version {
        if let Some(sums) = update_slice(model, cube, compiled, dims, slice, e, version)? {
            e.sums = sums;
            let values = e.values();
            cube.rule_cache_put_many(structure, stamp, values.iter().zip(targets).map(|(v, t)| (&**t, *v)));
            e.version = version;
            stats::bump(|s| s.slices_updated += 1);
            return Ok(Some(values));
        }
    }
    // Otherwise through the dependency sets (no leaf values kept).
    if e.updates < crate::cube::LATEST_UPDATES && e.sums.iter().all(|v| v.value().is_finite()) {
        let region: Region = slice.region().into_iter().map(|s| Some(Arc::new(s))).collect();
        if let Some((version, deps, differences)) =
            leaf_differences(model, cube, compiled, dims, &region, e.version, &e.deps)?
        {
            let mut sums = slice.moving(&e.sums);
            for (leaf, new, old) in &differences {
                if sums.covers(leaf) {
                    sums.change(leaf, *new, *old);
                }
            }
            // (A cell left too small to be told from rounding: the slice
            // is summed again.)
            if let Some(sums) = sums.finish_moved() {
                // For a reader of an earlier version than the slice is kept
                // at, the slice stays as it is: others bring it forward
                // from there.
                if version < e.version || deps.iter().zip(&e.deps).any(|(is, kept)| is < kept) {
                    let values: Vec<f64> = sums.iter().map(|s| s.value()).collect();
                    cube.rule_cache_put_many(structure, stamp, values.iter().zip(targets).map(|(v, t)| (&**t, *v)));
                    stats::bump(|s| s.slices_updated += 1);
                    return Ok(Some(values));
                }
                e.sums = sums;
                let values = e.values();
                cube.rule_cache_put_many(structure, stamp, values.iter().zip(targets).map(|(v, t)| (&**t, *v)));
                e.version = version;
                e.deps = deps;
                e.updates += 1;
                // The kept leaf values are behind now: later updates go this way too.
                e.leaves = None;
                stats::bump(|s| s.slices_updated += 1);
                return Ok(Some(values));
            }
        }
    }
    Ok(None)
}

/// Sums of several consolidated cells as one slice: the non-zero leaves of
/// their combined region are found once, each is evaluated once and added
/// into every requested cell it rolls up to.
pub(super) fn consolidate_slice(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    targets: &[&[ElementId]],
    structure: u64,
    stamp: u64,
) -> Result<Vec<f64>> {
    let version = cube.read_version();
    let deps = dependency_versions(model, cube, compiled);
    // A cached slice of the same cells, or of cells that include them: as
    // is, or brought up to date (not when the rules read other nodes'
    // cubes: their changes do not show in the versions).
    let (exact, wider) = if cacheable(stamp) {
        let mut cache = cube.slice_cache().lock();
        let exact = cache.exact(targets, structure);
        let wider = if exact.is_none() { cache.containing(targets, structure) } else { None };
        (exact, wider)
    } else {
        (None, None)
    };
    if let Some((slot, cells, mapping)) = wider {
        let mut guard = slot.lock();
        if let Some(e) = guard.as_mut() {
            let all: Vec<&[ElementId]> = cells.iter().collect();
            let wide = crate::slice::Slice::new(dims, &all);
            if let Some(values) =
                reuse_slice(model, cube, compiled, dims, &wide, &all, e, version, &deps, structure, stamp)?
            {
                stats::bump(|s| s.slices_contained += 1);
                return Ok(mapping.iter().map(|i| values[*i]).collect());
            }
        }
    }
    let slot = cacheable(stamp).then(|| exact.unwrap_or_else(|| cube.slice_cache().lock().slot(targets, structure)));
    // The cells' tables: those kept with the slice, or made now.
    let kept = slot.as_ref().and_then(|s| s.lock().as_ref().and_then(|e| e.slice.clone()));
    let slice = kept.unwrap_or_else(|| Arc::new(crate::slice::Slice::new(dims, targets)));
    let mut guard = slot.as_ref().map(|s| s.lock());
    if let Some(e) = guard.as_mut().and_then(|g| g.as_mut()) {
        if let Some(values) =
            reuse_slice(model, cube, compiled, dims, &slice, targets, e, version, &deps, structure, stamp)?
        {
            return Ok(values);
        }
    }
    // Computed without the slot's lock (others are not held up).
    drop(guard);
    let region: Region = slice.region().into_iter().map(|s| Some(Arc::new(s))).collect();
    let t_keys = std::time::Instant::now();
    let Some(keys) = nonzero_keys(model, cube, Some(compiled), dims, &region, 0, true)? else {
        // Unbounded: one by one, as a single cell would be.
        return targets.iter().map(|t| consolidate_leaves(model, cube, compiled, dims, t, structure, stamp)).collect();
    };
    stats::bump(|s| {
        s.consolidations += targets.len() as u64;
        s.consolidated_cells += keys.len() as u64;
    });
    stats::bump(|s| s.slices_computed += 1);
    let t_keys = t_keys.elapsed();
    let started = std::time::Instant::now();
    let mut t_leaves = std::time::Duration::ZERO;
    let mut leaves: Option<crate::slice::SliceLeaves> = (keys.len() <= crate::slice::SLICE_LEAVES
        && keys.boxes().is_empty()
        && incremental_positions(cube, compiled).is_some())
    .then(|| {
        let top: Vec<ElementId> =
            region.iter().map(|r| r.as_ref().and_then(|s| s.iter().copied().max()).unwrap_or(0)).collect();
        crate::slice::SliceLeaves::new(&top, keys.len())
    });
    let mut sums = slice.sums();
    // (Its stamp before any cell is read: a write after it, before the
    // cells are, changes the stamp the leaves are kept by, and they are
    // not. Taken after the cells, the leaves of the cells before the
    // write were kept for the cells after it.)
    let keep = Keeping::new(model, cube, compiled);
    let detached = (keys.cells() >= tuning::kernel_min_cells() as u128).then(|| cube.detached_view());
    tuning::pause_after_detaching();
    let sources = detached.as_ref().map(|_| kernel_sources(model, cube, compiled)).unwrap_or_default();
    let tables =
        detached.as_ref().map(|d| KernelSet::new(model, cube, compiled, dims, d, &sources, None).giving(keys.len()));
    if let (Some(t), Some(cp)) = (tables.as_ref(), compiled.chain_pos()) {
        if cp > 0 && keys.cells() > KERNEL_BLOCK as u128 {
            t.tables[0].share_run_chain.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    // (The leaves asked for are kept here: not left with the kernel cells too.)
    if let (Some(t), Some(_)) = (tables.as_ref(), keep.as_ref()) {
        t.tables[0].leaves_kept.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let mut values = Vec::new();
    let chain_pos = compiled.chain_pos();
    let mut start = 0;
    while start < keys.len() {
        let mut end = keys.len().min(start + KERNEL_BLOCK);
        if chain_pos == Some(0) && end < keys.len() {
            let h = keys.series_hash(end - 1, 0);
            while end < keys.len() && end - start < KERNEL_BLOCK * 2 && keys.series_hash(end, 0) == h {
                end += 1;
            }
        }
        let block = start..end;
        start = end;
        let t = std::time::Instant::now();
        leaf_values(
            model,
            cube,
            compiled,
            dims,
            tables.as_ref(),
            &keys,
            block.clone(),
            &|k| sums.covers(k),
            keep.as_ref(),
            &mut values,
        )?;
        t_leaves += t.elapsed();
        for (i, v) in values.iter().enumerate() {
            if *v != 0.0 {
                let k = keys.key(block.start + i);
                sums.add(&k, *v);
                if let Some(l) = leaves.as_mut() {
                    l.set(&k, *v);
                }
            }
        }
    }
    // Areas of unknown sparsity: every leaf, block by block.
    for_each_dense_block(cube, keys.boxes(), started, |block| {
        leaf_values(
            model,
            cube,
            compiled,
            dims,
            tables.as_ref(),
            block,
            0..block.len(),
            &|k| sums.covers(k),
            keep.as_ref(),
            &mut values,
        )?;
        for (i, v) in values.iter().enumerate() {
            if *v != 0.0 {
                sums.add(&block.key(i), *v);
            }
        }
        Ok(())
    })?;
    let sums = sums.finish_sums();
    let values: Vec<f64> = sums.iter().map(|s| s.value()).collect();
    if stats::tracing() && (t_keys + started.elapsed()).as_millis() >= 20 {
        crate::diag!(
            "[slice] {} {} cells: keys {:?} leaves {:?} all {:?} n {} kernel {}",
            cube.name(),
            targets.len(),
            t_keys,
            t_leaves,
            started.elapsed(),
            keys.len(),
            tables.is_some()
        );
    }
    cube.rule_cache_put_many(structure, stamp, targets.iter().zip(&values).map(|(t, v)| (&**t, *v)));
    // Kept unless a newer version got there first. (Not what a transaction
    // or a sandbox sees of the cubes the rules read: it cannot be brought
    // up to date, and would take the place of the slice everyone else's
    // reads keep up to date.)
    let private = crate::cube::is_private_version(version) || deps.iter().any(|v| crate::cube::is_private_version(*v));
    if let Some(slot) = slot.as_ref().filter(|_| !private) {
        let mut guard = slot.lock();
        if guard.as_ref().is_none_or(|e| e.version < version || e.deps != deps) {
            *guard = Some(crate::slice::SliceEntry {
                deps,
                version,
                sums: sums.iter().map(|s| s.normalized()).collect(),
                leaves,
                updates: 0,
                slice: Some(slice.clone()),
            });
        }
    }
    Ok(values)
}

/// For rules whose leaf values depend only on cells of their own cube that
/// differ from the leaf at fixed positions (`['Units']`-style references)
/// and on other cubes: those positions. A changed stored cell can then only
/// change the leaves that agree with it everywhere else. `None` for rules
/// that read their own cube otherwise.
pub(super) fn incremental_positions(cube: &Cube, compiled: &Compiled) -> Option<Vec<usize>> {
    compiled.incremental.get_or_init(|| incremental_positions_of(cube, compiled)).clone()
}

pub(super) fn incremental_positions_of(cube: &Cube, compiled: &Compiled) -> Option<Vec<usize>> {
    let deps = compiled.deps.as_ref()?;
    if deps.iter().any(|d| NameKey::new(d) == NameKey::new(cube.name())) {
        return None;
    }
    fn walk(e: &CExpr, out: &mut Vec<usize>) -> bool {
        match e {
            CExpr::Num(_) | CExpr::Str(_) | CExpr::DimElem(_) | CExpr::Stet | CExpr::Continue => true,
            CExpr::PerElement(..) => true,
            CExpr::Cell(subst, _) => {
                out.extend(subst.iter().map(|(p, _)| *p));
                true
            }
            CExpr::Neg(x) | CExpr::Not(x) => walk(x, out),
            CExpr::Bin(_, a, b) => walk(a, out) && walk(b, out),
            CExpr::Db(c, args) => walk(c, out) && args.iter().all(|a| walk(a, out)),
            CExpr::Call(f, _) if f.is_ruled() => false,
            CExpr::Call(_, args) => args.iter().all(|a| walk(a, out)),
            CExpr::ConsolidateChildren(_) | CExpr::Consolidated(..) => false,
        }
    }
    let mut out = Vec::new();
    for s in &compiled.statements {
        out.extend(s.area.iter().map(|(p, _)| *p));
        if !walk(&s.expr, &mut out) {
            return None;
        }
    }
    out.sort_unstable();
    out.dedup();
    Some(out)
}

/// Combinations of fixed positions an update may re-evaluate per changed
/// cell; more and the slice is recomputed.
pub(super) const UPDATE_FANOUT: u128 = 64;

/// Brings a cached rule slice to `version`: re-evaluates the leaves the
/// changed cells can feed, adds their values as they are and takes away
/// their values as they were. `None` when it cannot (rules, recent changes
/// or size do not allow it, or a cell is left too small to be told from
/// rounding).
pub(super) fn update_slice(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    slice: &crate::slice::Slice,
    entry: &mut crate::slice::SliceEntry,
    version: u64,
) -> Result<Option<Vec<crate::value::Sum>>> {
    let (Some(positions), Some(leaves)) = (incremental_positions(cube, compiled), entry.leaves.as_mut()) else {
        return Ok(None);
    };
    let region = slice.region();
    let options: Vec<Vec<ElementId>> = positions.iter().map(|&p| region[p].iter().copied().collect()).collect();
    let fanout = options.iter().fold(1u128, |acc, o| acc.saturating_mul(o.len() as u128));
    if fanout > UPDATE_FANOUT {
        return Ok(None);
    }
    // Each changed cell re-evaluates up to `fanout` leaves.
    let budget = crate::slice::update_budget(leaves.len()) / fanout.max(1) as usize;
    let Some(changed) = cube.changed_cells(entry.version, version, budget.max(1)) else { return Ok(None) };
    let mut candidates: FxHashSet<Box<[ElementId]>> = FxHashSet::default();
    for k in changed.keys() {
        let mut idx = vec![0usize; options.len()];
        loop {
            let mut leaf: Box<[ElementId]> = k.clone();
            let mut empty = false;
            for (j, &p) in positions.iter().enumerate() {
                match options[j].get(idx[j]) {
                    Some(&e) => leaf[p] = e,
                    None => empty = true,
                }
            }
            if !empty {
                candidates.insert(leaf);
            }
            let mut j = options.len();
            loop {
                if j == 0 {
                    break;
                }
                j -= 1;
                idx[j] += 1;
                if idx[j] < options[j].len() {
                    break;
                }
                idx[j] = 0;
            }
            if j == 0 && idx.iter().all(|i| *i == 0) {
                break;
            }
        }
    }
    let mut sums = slice.moving(&entry.sums);
    // (The kept leaf values follow only once the slice does: an update
    // given up half way leaves them as the slice's values have them.)
    let mut changed: Vec<(Box<[ElementId]>, f64)> = Vec::new();
    for leaf in candidates {
        if !sums.covers(&leaf) || Cube::classify(dims, &leaf) != CellKind::Numeric {
            continue;
        }
        let new = match read(model, cube, compiled, dims, &leaf)?.0 {
            CellValue::Number(n) => n,
            CellValue::String(_) => 0.0,
        };
        let old = leaves.get(&leaf);
        if !new.is_finite() || !old.is_finite() {
            return Ok(None);
        }
        if new != old {
            sums.change(&leaf, new, old);
            changed.push((leaf, new));
        }
    }
    let Some(sums) = sums.finish_moved() else { return Ok(None) };
    for (leaf, new) in changed {
        leaves.set(&leaf, new);
    }
    Ok(Some(sums))
}

/// Allowed elements per dimension (`None`: any leaf).
pub(super) type Region = Vec<Option<Arc<FxHashSet<ElementId>>>>;

/// Sum of the leaves under a consolidated cell, rules included.
pub(super) fn consolidate(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    coords: &[ElementId],
) -> Result<f64> {
    Ok(consolidate_many(model, cube, compiled, dims, &[coords])?[0])
}

/// The sum of the leaf cells that may be non-zero among those given per
/// position, each by its weights. `coords` names the cell for the trace.
pub(super) fn weighted_leaves(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    weights: &[FxHashMap<ElementId, f64>],
    unit: bool,
    coords: &[ElementId],
) -> Result<crate::value::Sum> {
    debug_assert!(!unit || weights.iter().all(|w| w.values().all(|x| *x == 1.0)));
    let region: Region = weights.iter().map(|w| Some(Arc::new(w.keys().copied().collect::<FxHashSet<_>>()))).collect();
    let t_keys = std::time::Instant::now();
    let keys = nonzero_keys(model, cube, Some(compiled), dims, &region, 0, true)?
        .unwrap_or_else(|| Arc::new(KeySet::empty(dims.len())));
    let t_keys = t_keys.elapsed();
    let mut sum = crate::value::Sum::default();
    let started = std::time::Instant::now();
    stats::bump(|s| s.consolidated_cells += keys.len() as u64);
    // (Its stamp before any cell is read: see `consolidate_slice`.)
    let keep = Keeping::new(model, cube, compiled);
    let detached = (keys.cells() >= tuning::kernel_min_cells() as u128).then(|| cube.detached_view());
    let sources = detached.as_ref().map(|_| kernel_sources(model, cube, compiled)).unwrap_or_default();
    let tables =
        detached.as_ref().map(|d| KernelSet::new(model, cube, compiled, dims, d, &sources, None).giving(keys.len()));
    if let (Some(t), Some(cp)) = (tables.as_ref(), compiled.chain_pos()) {
        if cp > 0 && keys.cells() > KERNEL_BLOCK as u128 {
            t.tables[0].share_run_chain.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    // (The leaves asked for are kept here: not left with the kernel cells too.)
    if let (Some(t), Some(_)) = (tables.as_ref(), keep.as_ref()) {
        t.tables[0].leaves_kept.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let t_setup = started.elapsed();
    // Weights by element id (a lookup per position per leaf). None where
    // every leaf counts once (`unit`): the leaves found lie in the region,
    // and each is added as it is. (The tables are as long as the largest
    // id of each position, made and filled for every total summed this
    // way, and were asked once per position for every leaf.)
    let dense_weights: Vec<Vec<f64>> = weights
        .iter()
        .filter(|_| !unit)
        .map(|w| {
            let mut t = vec![0.0; w.keys().copied().max().map_or(0, |m| m as usize + 1)];
            for (e, x) in w {
                t[*e as usize] = *x;
            }
            t
        })
        .collect();
    let weight = |k: &[ElementId]| -> f64 {
        if unit {
            debug_assert!(k.iter().zip(weights).all(|(e, w)| w.contains_key(e)), "a leaf outside its region");
            return 1.0;
        }
        k.iter().zip(&dense_weights).map(|(e, ws)| ws.get(*e as usize).copied().unwrap_or(0.0)).product()
    };
    // The keys come in the store's order, so the cells read come in order too.
    let mut values = Vec::new();
    let chain_pos = compiled.chain_pos();
    let mut start = 0;
    while start < keys.len() {
        let mut end = keys.len().min(start + KERNEL_BLOCK);
        if chain_pos == Some(0) && end < keys.len() {
            let h = keys.series_hash(end - 1, 0);
            while end < keys.len() && end - start < KERNEL_BLOCK * 2 && keys.series_hash(end, 0) == h {
                end += 1;
            }
        }
        let block = start..end;
        start = end;
        leaf_values(
            model,
            cube,
            compiled,
            dims,
            tables.as_ref(),
            &keys,
            block.clone(),
            &|_| true,
            keep.as_ref(),
            &mut values,
        )?;
        if unit {
            // The values as they come, in their order: no leaf's key is
            // taken apart to find a weight of 1. (A total of a million
            // leaves in six dimensions: 120 ms to 104. Summed as four sums
            // side by side they were no faster here, and the last digit
            // of such a sum is not always the one this order gives.)
            debug_assert!((block.start..block.start + values.len()).all(|i| weight(&keys.key(i)) == 1.0));
            values.iter().for_each(|v| sum.add(*v));
            continue;
        }
        for (i, v) in values.iter().enumerate() {
            if *v != 0.0 {
                let k = keys.key(block.start + i);
                sum.add(v * weight(&k));
            }
        }
    }
    // Areas of unknown sparsity: every leaf, block by block.
    for_each_dense_block(cube, keys.boxes(), started, |block| {
        let keep = keep.as_ref();
        leaf_values(model, cube, compiled, dims, tables.as_ref(), block, 0..block.len(), &|_| true, keep, &mut values)?;
        if unit {
            debug_assert!((0..values.len()).all(|i| weight(&block.key(i)) == 1.0));
            values.iter().for_each(|v| sum.add(*v));
            return Ok(());
        }
        for (i, v) in values.iter().enumerate() {
            if *v != 0.0 {
                sum.add(v * weight(&block.key(i)));
            }
        }
        Ok(())
    })?;
    if stats::tracing() && (t_keys + started.elapsed()).as_millis() >= 20 {
        crate::diag!(
            "[cons] {} {:?} keys {:?} setup {:?} eval {:?} n {} kernel {}",
            cube.name(),
            coords,
            t_keys,
            t_setup,
            started.elapsed(),
            keys.len(),
            tables.is_some()
        );
    }
    Ok(sum)
}

/// Sum of the leaves under a consolidated cell by visiting the leaves that
/// may be non-zero.
pub(super) fn consolidate_leaves(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    coords: &[ElementId],
    structure: u64,
    stamp: u64,
) -> Result<f64> {
    stats::bump(|s| s.consolidations += 1);
    let listed: Vec<crate::dimension::LeafWeights> = dims.iter().zip(coords).map(|(d, &c)| d.leaf_weights(c)).collect();
    let weights: Vec<FxHashMap<ElementId, f64>> = listed.iter().map(|l| l.iter().collect()).collect();
    if weights.iter().any(|w| w.is_empty()) {
        return Ok(0.0);
    }
    let unit = listed.iter().all(|l| l.unit());
    let sum = weighted_leaves(model, cube, compiled, dims, &weights, unit, coords)?;
    let kept = sum.normalized();
    let sum = sum.value();
    cube.rule_cache_put(structure, stamp, coords, sum);
    // Kept to be brought up to date after writes, when the rules allow it
    // and nothing was written meanwhile.
    if dependency_stamp(model, cube, compiled) == stamp {
        cube.rule_latest_put(
            coords,
            crate::cube::RuleLatest {
                structure,
                version: cube.read_version(),
                deps: dependency_versions(model, cube, compiled).into(),
                sum: kept,
                updates: 0,
            },
        );
    }
    Ok(sum)
}

/// Most leaves a consolidation is brought up to date through.
pub(super) const LATEST_LEAVES: u128 = 1 << 16;

/// The cells of a cube changed between two versions (as a set, with their
/// values as they were), from its change log.
pub(super) fn changes_between(
    cube: &Cube,
    from: u64,
    to: u64,
    arity: usize,
) -> Option<(KeySet, Arc<crate::store::Overlay>)> {
    // (From a later version: the cells as they are then, for a reader of
    // an earlier version than what is kept.)
    let changed = if from <= to {
        cube.changed_cells(from, to, crate::cube::LATEST_CHANGES)?
    } else {
        cube.changed_cells_ahead(to, from, crate::cube::LATEST_CHANGES)?
    };
    let mut flat = Vec::with_capacity(changed.len() * arity);
    let mut before = crate::store::Overlay::default();
    for (k, old) in changed {
        flat.extend_from_slice(&k);
        before.insert(k, CellValue::Number(old));
    }
    Some((KeySet::from_flat(arity, flat), Arc::new(before)))
}

/// The leaves of a region whose values may have changed since a version (of
/// the cube) and versions (of the cubes its rules lead to), each with its
/// difference (now minus then): the cells changed since are followed
/// through what the statements read, in every cube they lead to, and the
/// leaves reached are evaluated by kernels as they are and as they were
/// (each leaf with its value now and then).
/// Gives the versions read now. `None` when the changes cannot be
/// followed (logs, limits, a kernel that cannot evaluate a leaf, an error
/// cell on either side) or something was written meanwhile.
pub(super) fn leaf_differences(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    region: &Region,
    then_version: u64,
    then_deps: &[u64],
) -> Result<Option<(u64, Vec<u64>, Vec<(Box<[ElementId]>, f64, f64)>)>> {
    if !reads_here(model, cube, Some(compiled)) {
        return Ok(None);
    }
    let Some(reach) = reach(model, cube, compiled) else { return Ok(None) };
    let deps = dependency_versions(model, cube, compiled);
    // (Then may be later than now, for the cube or a cube its rules read:
    // this thread reads an earlier version than what is kept is of.)
    if then_deps.len() != deps.len() {
        return Ok(None);
    }
    let (version, now) = cube.detached_view_at();
    if now.has_overlay() {
        return Ok(None);
    }
    let mut sources = kernel_sources(model, cube, compiled);
    if dependency_versions(model, cube, compiled) != deps {
        // Written meanwhile: the sources' cells and versions would not match.
        return Ok(None);
    }
    // The cells changed since, per cube, and their values then.
    let mut added: FxHashMap<usize, Arc<KeySet>> = FxHashMap::default();
    let mut before: Arc<crate::store::Overlay> = Arc::default();
    if then_version != version {
        let Some((set, was)) = changes_between(cube, then_version, version, dims.len()) else { return Ok(None) };
        added.insert(cube.instance() as usize, Arc::new(set));
        before = was;
    }
    // Each source's versions then (its own and those of the cubes its
    // rules read, from those this cube's rules lead to): the totals of a
    // source read as they were are taken from what it keeps by them.
    let then_of =
        |name: &str| reach.cubes.iter().position(|n| NameKey::new(n) == NameKey::new(name)).map(|i| then_deps[i]);
    for src in sources.iter_mut() {
        let Some(compiled) = src.compiled.as_deref().and_then(|c| c.as_ref().ok()) else { continue };
        let Some(own) = then_of(src.cube.name()) else { continue };
        let read = super::deps::reach(model, &src.cube, compiled)
            .and_then(|r| r.cubes.iter().map(|n| then_of(n)).collect::<Option<Vec<u64>>>());
        src.then = read.map(|d| (own, d));
    }
    for (name, (was, is)) in reach.cubes.iter().zip(then_deps.iter().zip(&deps)) {
        if was == is {
            continue;
        }
        let Some(src) = sources.iter_mut().find(|s| NameKey::new(s.cube.name()) == NameKey::new(name)) else {
            return Ok(None);
        };
        let Some((set, cells)) = changes_between(&src.cube, *was, *is, src.dims.len()) else { return Ok(None) };
        let set = Arc::new(set);
        added.insert(src.cube.instance() as usize, set.clone());
        src.changed = Some(set);
        src.before = Some(cells);
    }
    let mut differences = Vec::new();
    if !added.is_empty() {
        // The leaves of the region whose values may have changed.
        DELTA.with(|d| {
            *d.borrow_mut() = Some(Delta { added, sets: FxHashMap::default(), failed: false, dependency: true })
        });
        let guard = DeltaGuard;
        let leaves = nonzero_keys(model, cube, Some(compiled), dims, region, 0, true);
        let failed = DELTA.with(|d| d.borrow().as_ref().is_none_or(|d| d.failed));
        drop(guard);
        let Some(leaves) = leaves? else { return Ok(None) };
        if failed || !leaves.boxes().is_empty() || leaves.cells() > LATEST_LEAVES {
            return Ok(None);
        }
        let tables = KernelSet::new(model, cube, compiled, dims, &now, &sources, None);
        let tables_before = KernelSet::new(model, cube, compiled, dims, &now, &sources, Some(&before));
        // As they were first: a large total read as it is is brought up to
        // date in what the cube keeps, and the value kept for the version
        // before, which the leaf as it was reads, is gone. Totals nothing
        // was written under are left for after (see
        // `Kernel::unchanged_total`).
        let was = Kernels::deferring(&tables_before, true);
        let mut old = Vec::with_capacity(leaves.len());
        let mut waiting = false;
        for leaf in leaves.iter() {
            was.deferred.set(false);
            old.push(match was.leaf(&leaf, 0) {
                Some(v) => v,
                None if was.deferred.get() => {
                    waiting = true;
                    f64::from_bits(VALUE_UNSET)
                }
                None => return Ok(None),
            });
        }
        // As they are: the totals of other cubes the leaves read are read
        // together, as for a slice summed afresh.
        let mut new = Vec::new();
        leaf_values(model, cube, compiled, dims, Some(&tables), &leaves, 0..leaves.len(), &|_| true, None, &mut new)?;
        if waiting {
            let now = Kernels { slice_totals: true, ..Kernels::new(&tables) };
            let was = Kernels { now: Some(&now), ..Kernels::new(&tables_before) }.with_totals_of(&was);
            for (leaf, old) in leaves.iter().zip(old.iter_mut()) {
                if old.to_bits() == VALUE_UNSET {
                    let Some(v) = was.leaf(&leaf, 0) else { return Ok(None) };
                    *old = v;
                }
            }
        }
        for ((leaf, new), old) in leaves.iter().zip(new).zip(old) {
            if !new.is_finite() || !old.is_finite() {
                return Ok(None);
            }
            if new != old {
                differences.push(((*leaf).into(), new, old));
            }
        }
    }
    Ok(Some((version, deps, differences)))
}

/// The last value computed for a consolidation, brought up to date through
/// `leaf_differences`. `None` when there is no such value or the changes
/// cannot be followed.
pub(super) fn updated_consolidation(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    coords: &[ElementId],
    structure: u64,
    stamp: u64,
) -> Result<Option<f64>> {
    use crate::cube::{leaf_weight, RuleLatest, LATEST_UPDATES};
    let Some(known) = cube.rule_latest_get(coords) else { return Ok(None) };
    if known.structure != structure || known.updates >= LATEST_UPDATES {
        return Ok(None);
    }
    let weights: Vec<crate::dimension::LeafWeights> =
        dims.iter().zip(coords).map(|(d, &c)| d.leaf_weights(c)).collect();
    let region: Region =
        weights.iter().map(|w| Some(Arc::new(w.iter().map(|(e, _)| e).collect::<FxHashSet<_>>()))).collect();
    let Some((version, deps, differences)) =
        leaf_differences(model, cube, compiled, dims, &region, known.version, &known.deps)?
    else {
        return Ok(None);
    };
    if !known.sum.value().is_finite() {
        return Ok(None);
    }
    // Each changed leaf's term as it is now is added and its term as it
    // was taken away (value times weight, as `consolidate_leaves` adds
    // them), not their difference: see `Sums::change`.
    let mut sum = known.sum;
    let mut moved = 0.0;
    for (leaf, new, old) in &differences {
        let w = leaf_weight(&weights, leaf).unwrap_or(0.0);
        let (is, was) = (new * w, old * w);
        sum.add(is);
        sum.add(-was);
        moved += is.abs() + was.abs();
    }
    // (Left too small to be told from rounding: summed from the leaves.)
    let Some(value) = sum.settled(moved) else { return Ok(None) };
    stats::bump(|s| s.values_updated += 1);
    cube.rule_cache_put(structure, stamp, coords, value);
    let sum = sum.normalized();
    cube.rule_latest_put(coords, RuleLatest { structure, version, deps: deps.into(), sum, updates: known.updates + 1 });
    Ok(Some(value))
}

/// Walks the leaves of areas whose sparsity is unknown, a block at a time,
/// for as long as the consolidation's time budget lasts.
pub(super) fn for_each_dense_block(
    cube: &Cube,
    boxes: &[Arc<keyset::DenseBox>],
    started: std::time::Instant,
    mut f: impl FnMut(&KeySet) -> Result<()>,
) -> Result<()> {
    let budget = tuning::dense_budget();
    for (i, b) in boxes.iter().enumerate() {
        let mut cells = 0u64;
        b.for_each_block(&boxes[..i], KERNEL_BLOCK, |block| {
            if started.elapsed() > budget {
                return Err(Error::invalid(format!(
                    "the rule on line {} cannot be consolidated: its sparsity is unknown, its area holds {} leaf cells, and evaluating them takes more than {} s",
                    b.line,
                    b.cells(),
                    budget.as_secs()
                )));
            }
            cells += block.len() as u64;
            f(block)
        })?;
        stats::bump(|s| {
            s.dense_cells += cells;
            *s.dense_by_rule.entry((cube.name().to_string(), b.line)).or_default() += cells;
        });
    }
    Ok(())
}

/// Fills the slots still unset with what `cell` gives for their places,
/// evaluated by kernels, large blocks on several threads, in rounds: the
/// totals of other cubes the cells read that are too large to walk are
/// asked for in one round, read together (see `KernelSet::fetch`), and
/// the cells that waited for them evaluated in the next. A round that asks
/// for nothing ends them, and the last reads what is still missing one by
/// one. A cell a kernel cannot work out is left as `VALUE_NONE` (not tried
/// again), one still waiting as `VALUE_UNSET`.
///
/// Totals the cells read are summed together between rounds from the cells
/// that can be non-zero (`slice_totals`): walked combination by
/// combination, a balance carried forward month by month over the net
/// income of every cost center, 55,000 combinations each, took 20 s for
/// 258 totals of a ledger; a margin over 16,695 item-partner rows read 33
/// million rule cells, 39 s.
pub(super) enum KernelSplit<'f> {
    /// Equal contiguous chunks of `slots`.
    Contiguous,
    /// Contiguous chunks whose split points are aligned via `align(end, len)`
    /// (for `chain_pos == Some(0)`, where each series is already contiguous).
    Aligned(&'f (dyn Fn(usize, usize) -> usize + Sync)),
    /// Hash-bucketed by `hash(i)` (for `chain_pos == Some(p > 0)`, keeping
    /// all periods of each series on the same thread in topological order).
    Hashed(&'f (dyn Fn(usize) -> usize + Sync)),
}

pub(super) fn kernel_rounds_split<'a>(
    tables: &'a KernelSet<'a>,
    slots: &mut [f64],
    split: KernelSplit<'_>,
    cell: &(dyn Fn(&Kernels<'a>, usize) -> Option<f64> + Sync),
) {
    let mut last_read = 0;
    for round in 0..KERNEL_FETCH_MOST {
        let defer = defers(round, last_read);
        stats::bump(|s| s.kernel_rounds += 1);
        let part = |from: usize, slots: &mut [f64]| {
            let kernel = Kernels { slice_totals: true, ..Kernels::deferring(tables, defer) };
            for (n, slot) in slots.iter_mut().enumerate() {
                if slot.to_bits() != VALUE_UNSET {
                    continue;
                }
                kernel.deferred.set(false);
                *slot = match cell(&kernel, from + n) {
                    Some(v) => v,
                    None if kernel.deferred.get() => f64::from_bits(VALUE_UNSET),
                    None => f64::from_bits(VALUE_NONE),
                };
            }
        };
        {
            // The cores other scans and kernels leave free (see
            // cube::take_threads), given back while the totals are read.
            let busy = (slots.len() >= tuning::kernel_parallel_cells()).then(crate::cube::take_threads);
            let threads = busy.as_ref().map_or(1, |b| b.0.min(slots.len() / 4096).max(1));
            if threads > 1 {
                match split {
                    KernelSplit::Hashed(partition) => {
                        let mut buckets: Vec<Vec<usize>> =
                            (0..threads).map(|_| Vec::with_capacity(slots.len() / threads + 64)).collect();
                        for (i, slot) in slots.iter().enumerate() {
                            if slot.to_bits() == VALUE_UNSET {
                                buckets[partition(i) % threads].push(i);
                            }
                        }
                        let results: Vec<Vec<(usize, f64)>> = crate::par::scope(|s| {
                            let workers: Vec<_> = buckets
                                .into_iter()
                                .map(|indices| {
                                    crate::par::spawn(s, move || {
                                        let kernel =
                                            Kernels { slice_totals: true, ..Kernels::deferring(tables, defer) };
                                        let mut out = Vec::with_capacity(indices.len());
                                        for i in indices {
                                            kernel.deferred.set(false);
                                            let v = match cell(&kernel, i) {
                                                Some(v) => v,
                                                None if kernel.deferred.get() => f64::from_bits(VALUE_UNSET),
                                                None => f64::from_bits(VALUE_NONE),
                                            };
                                            out.push((i, v));
                                        }
                                        out
                                    })
                                })
                                .collect();
                            workers.into_iter().map(|w| w.join().expect("kernel thread")).collect()
                        });
                        for part_out in results {
                            for (i, v) in part_out {
                                slots[i] = v;
                            }
                        }
                    }
                    KernelSplit::Aligned(align) => {
                        let total = slots.len();
                        let per = total.div_ceil(threads);
                        let mut ranges = Vec::with_capacity(threads);
                        let mut cur = 0;
                        while cur < total {
                            let next = if ranges.len() + 1 == threads {
                                total
                            } else {
                                align((cur + per).min(total), total).max(cur + 1).min(total)
                            };
                            ranges.push((cur, next - cur));
                            cur = next;
                        }
                        crate::par::scope(|s| {
                            let mut rem = &mut *slots;
                            for (from, len) in ranges {
                                let (chunk, rest) = rem.split_at_mut(len);
                                rem = rest;
                                let part = &part;
                                crate::par::spawn(s, move || part(from, chunk));
                            }
                        });
                    }
                    KernelSplit::Contiguous => {
                        let per = slots.len().div_ceil(threads);
                        crate::par::scope(|s| {
                            for (n, slots) in slots.chunks_mut(per).enumerate() {
                                let part = &part;
                                crate::par::spawn(s, move || part(n * per, slots));
                            }
                        });
                    }
                }
            } else {
                part(0, slots);
            }
        }
        if !defer {
            break;
        }
        last_read = tables.fetch();
        if last_read == 0 {
            break;
        }
    }
}

pub(super) fn kernel_rounds<'a>(
    tables: &'a KernelSet<'a>,
    slots: &mut [f64],
    cell: &(dyn Fn(&Kernels<'a>, usize) -> Option<f64> + Sync),
) {
    kernel_rounds_split(tables, slots, KernelSplit::Contiguous, cell);
}

/// The values of a block of rule leaves (`0` for those not `wanted`). With
/// a detached view, kernels evaluate what they can, large blocks on several
/// threads; the other leaves are read the usual way.
pub(super) fn leaf_values(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    tables: Option<&KernelSet<'_>>,
    keys: &KeySet,
    block: std::ops::Range<usize>,
    wanted: &(dyn Fn(&[ElementId]) -> bool + Sync),
    keep: Option<&Keeping>,
    out: &mut Vec<f64>,
) -> Result<()> {
    crate::cancel::check()?;
    out.clear();
    // A NaN payload no computation produces: still to be read.
    out.resize(block.len(), f64::from_bits(VALUE_UNSET));
    // Leaves earlier consolidations worked out (of any shape) as they are.
    let found = keep.map(|k| k.fill(keys, block.clone(), wanted, out)).unwrap_or_default();
    let started = std::time::Instant::now();
    if let Some(tables) = tables.filter(|_| !found.iter().all(|f| *f) || found.is_empty()) {
        let carried = keys.carried();
        let eval_cell = |kernel: &Kernels<'_>, i: usize| -> Option<f64> {
            let idx = block.start + i;
            let k = keys.key(idx);
            if !wanted(&k) {
                return Some(0.0);
            }
            match carried {
                Some((subst, vals)) => kernel.leaf_with_carried(&k, subst, vals[idx]),
                None => kernel.leaf(&k, 0),
            }
        };
        match compiled.chain_pos() {
            Some(cp) if cp > 0 => {
                let part_fn = |i: usize| keys.series_hash(block.start + i, cp) as usize;
                kernel_rounds_split(tables, out, KernelSplit::Hashed(&part_fn), &eval_cell);
            }
            Some(0) => {
                let align_fn = |mut end: usize, total: usize| {
                    if end > 0 && end < total {
                        let h = keys.series_hash(block.start + end - 1, 0);
                        while end < total && keys.series_hash(block.start + end, 0) == h {
                            end += 1;
                        }
                    }
                    end
                };
                kernel_rounds_split(tables, out, KernelSplit::Aligned(&align_fn), &eval_cell);
            }
            _ => {
                kernel_rounds(tables, out, &eval_cell);
            }
        }
        for slot in out.iter_mut() {
            if slot.to_bits() == VALUE_NONE {
                *slot = f64::from_bits(VALUE_UNSET);
            }
        }
    }
    for (i, slot) in out.iter_mut().enumerate() {
        if slot.to_bits() == VALUE_UNSET {
            crate::cancel::check_every(i, 4096)?;
            let k = keys.key(block.start + i);
            *slot = match wanted(&k).then(|| read(model, cube, compiled, dims, &k)).transpose()? {
                Some((CellValue::Number(v), _)) => v,
                _ => 0.0,
            };
        }
    }
    if let Some(k) = keep {
        k.keep(model, cube, compiled, keys, block, out, &found, wanted, started.elapsed());
    }
    Ok(())
}

#[cfg(test)]
mod covering_tests {
    use super::*;
    use crate::{Database, DatabaseConfig, ElementSpec, ElementType};

    fn add(d: &str, n: &str, t: ElementType) -> crate::Op {
        crate::Op::AddElement { dimension: d.into(), hierarchy: String::new(), name: n.into(), element_type: t }
    }

    fn edge(d: &str, parent: &str, child: &str) -> crate::Op {
        crate::Op::AddEdge {
            dimension: d.into(),
            hierarchy: String::new(),
            parent: parent.into(),
            child: child.into(),
            weight: 1.0,
        }
    }

    fn open(name: &str, dir: &std::path::Path) -> Arc<Database> {
        let mut c = DatabaseConfig::in_dir(name, dir);
        c.storage.sync_mode = crate::config::SyncMode::Never;
        Database::open(c).unwrap()
    }

    /// What `covering` answered, comparable: the statement by its place.
    fn tag(compiled: &Compiled, c: Covered<'_>) -> (u8, usize) {
        match c {
            Covered::Stored => (0, 0),
            Covered::Statement(s) => (1, compiled.statements.iter().position(|t| std::ptr::eq(t, s)).unwrap()),
            Covered::Partly(p) => (2, p),
        }
    }

    /// A shipment cube whose rules name one carrier and some measures:
    /// carriers under depots under one total, so that most totals are
    /// answered for the cell with its unnamed carriers put together.
    fn shipments(dir: &std::path::Path, carriers: usize) -> Arc<Database> {
        let db = open("Freight", dir);
        let mut ops = vec![
            crate::Op::CreateDimension { name: "Carrier".into() },
            crate::Op::CreateDimension { name: "Week".into() },
            crate::Op::CreateDimension { name: "Measure".into() },
            add("Carrier", "Every", ElementType::Consolidated),
        ];
        for g in 0..carriers / 20 {
            ops.push(add("Carrier", &format!("d{g}"), ElementType::Consolidated));
            ops.push(edge("Carrier", "Every", &format!("d{g}")));
        }
        for i in 0..carriers {
            ops.push(add("Carrier", &format!("c{i}"), ElementType::Numeric));
            ops.push(edge("Carrier", &format!("d{}", i / 20), &format!("c{i}")));
        }
        ops.push(add("Week", "Year", ElementType::Consolidated));
        for w in 1..=12 {
            ops.push(add("Week", &format!("w{w}"), ElementType::Numeric));
            ops.push(edge("Week", "Year", &format!("w{w}")));
        }
        for m in ["crates", "rate", "charge"] {
            ops.push(add("Measure", m, ElementType::Numeric));
        }
        ops.push(crate::Op::CreateCube {
            name: "Haul".into(),
            dimensions: vec!["Carrier".into(), "Week".into(), "Measure".into()],
        });
        ops.push(crate::Op::SetRules {
            cube: "Haul".into(),
            rules: Some("['c5', 'rate'] = N: 3;\n['charge'] = N: ['crates'] * ['rate'];".into()),
        });
        db.execute(ops).unwrap();
        db
    }

    /// Every cell of the shipment cube, leaves and totals.
    fn every_cell(model: &Model, cube: &Cube, carriers: usize) -> Vec<Vec<ElementId>> {
        let mut names: Vec<String> = vec!["Every".into()];
        names.extend((0..carriers / 20).map(|g| format!("d{g}")));
        names.extend((0..carriers).map(|i| format!("c{i}")));
        let mut weeks: Vec<String> = vec!["Year".into()];
        weeks.extend((1..=12).map(|w| format!("w{w}")));
        let mut out = Vec::new();
        for c in &names {
            for w in &weeks {
                for m in ["crates", "rate", "charge"] {
                    let at = [ElementSpec::new(c.as_str()), ElementSpec::new(w.as_str()), ElementSpec::new(m)];
                    out.push(model.resolve(cube, &at).unwrap());
                }
            }
        }
        out
    }

    /// An answer kept for one structure of the dimensions is not given for
    /// another: a total whose leaves a statement covered whole covers them
    /// only partly once a leaf the statement does not name is added under
    /// it, though the cell, masked, is the same.
    #[test]
    fn an_answer_is_not_kept_past_a_change_of_structure() {
        let dir = tempfile::tempdir().unwrap();
        let db = open("Moorings", dir.path());
        db.execute(vec![
            crate::Op::CreateDimension { name: "Berth".into() },
            crate::Op::CreateDimension { name: "Gauge".into() },
            add("Berth", "Harbour", ElementType::Consolidated),
            add("Berth", "b1", ElementType::Numeric),
            edge("Berth", "Harbour", "b1"),
            add("Gauge", "draft", ElementType::Numeric),
            add("Gauge", "tide", ElementType::Numeric),
            crate::Op::CreateCube { name: "Tides".into(), dimensions: vec!["Berth".into(), "Gauge".into()] },
            crate::Op::SetRules { cube: "Tides".into(), rules: Some("['b1', 'draft'] = N: 4;".into()) },
        ])
        .unwrap();
        let before = db.model();
        let cube = before.cube("Tides").unwrap();
        let held = before.cube_rules(cube).unwrap().compiled(&before, cube);
        let compiled = held.as_ref().as_ref().unwrap();
        let total = before.resolve(cube, &["Harbour".into(), "draft".into()]).unwrap();
        let dims = before.cube_dims(cube).unwrap();
        assert_eq!(tag(compiled, covering(compiled, &dims, &total)), (1, 0));
        // (Asked again: kept.)
        assert_eq!(tag(compiled, covering(compiled, &dims, &total)), (1, 0));
        db.execute(vec![add("Berth", "b2", ElementType::Numeric), edge("Berth", "Harbour", "b2")]).unwrap();
        let after = db.model();
        let dims = after.cube_dims(after.cube("Tides").unwrap()).unwrap();
        assert_eq!(tag(compiled, covering(compiled, &dims, &total)), (2, 0), "b2 is stored, b1 is not");
        assert!(matches!(covering_cell(compiled, &dims, &total), CoveredAt::Partly(0)));
        // And back to the first structure's dimensions: their answer.
        let dims = before.cube_dims(cube).unwrap();
        assert_eq!(tag(compiled, covering(compiled, &dims, &total)), (1, 0));
    }

    /// Readers on many threads asking for the same cells of one cube get
    /// what each cell works out to by itself.
    #[test]
    fn readers_at_once_get_the_answers_worked_out_alone() {
        let dir = tempfile::tempdir().unwrap();
        let carriers = 200;
        let db = shipments(dir.path(), carriers);
        let model = db.model();
        let cube = model.cube("Haul").unwrap();
        let held = model.cube_rules(cube).unwrap().compiled(&model, cube);
        let compiled = held.as_ref().as_ref().unwrap();
        let cells = every_cell(&model, cube, carriers);
        let dims: Vec<Arc<Dimension>> = model.cube_dims(cube).unwrap().to_vec();
        let want: Vec<(u8, usize)> = cells
            .iter()
            .map(|c| match covering_cell(compiled, &dims, c) {
                CoveredAt::Stored => (0, 0),
                CoveredAt::Statement(i) => (1, i as usize),
                CoveredAt::Partly(p) => (2, p),
            })
            .collect();
        assert!(want.contains(&(0, 0)) && want.contains(&(1, 1)) && want.contains(&(2, 0)), "every kind of answer");
        std::thread::scope(|s| {
            for t in 0..8 {
                let (cells, want, dims) = (&cells, &want, &dims);
                s.spawn(move || {
                    for round in 0..3 {
                        for k in 0..cells.len() {
                            let i = (k * 7 + t * 131 + round) % cells.len();
                            assert_eq!(tag(compiled, covering(compiled, dims, &cells[i])), want[i], "{:?}", cells[i]);
                        }
                    }
                });
            }
        });
    }

    /// `covering` from many threads at once over the cells of one cube.
    #[test]
    #[ignore = "performance measurement"]
    fn covering_from_many_threads() {
        let dir = tempfile::tempdir().unwrap();
        let carriers = 2_000;
        let db = shipments(dir.path(), carriers);
        let model = db.model();
        let cube = model.cube("Haul").unwrap();
        let held = model.cube_rules(cube).unwrap().compiled(&model, cube);
        let compiled = held.as_ref().as_ref().unwrap();
        let cells = every_cell(&model, cube, carriers);
        let dims: Vec<Arc<Dimension>> = model.cube_dims(cube).unwrap().to_vec();
        for c in &cells {
            covering(compiled, &dims, c);
        }
        let per_thread = 400_000usize;
        // (The best of five runs: other work on the machine only slows one.)
        for threads in [1usize, 2, 4, 8, 12] {
            let took = (0..5)
                .map(|_| {
                    let started = std::time::Instant::now();
                    std::thread::scope(|s| {
                        for t in 0..threads {
                            let (cells, dims) = (&cells, &dims);
                            s.spawn(move || {
                                let mut stored = 0usize;
                                for k in 0..per_thread {
                                    let i = (k.wrapping_mul(2_654_435_761) + t * 977) % cells.len();
                                    stored += matches!(covering(compiled, dims, &cells[i]), Covered::Stored) as usize;
                                }
                                std::hint::black_box(stored);
                            });
                        }
                    });
                    started.elapsed()
                })
                .min()
                .unwrap();
            let calls = (threads * per_thread) as f64;
            println!(
                "{threads:>2} threads: {:>7.1} ns a call per thread, {:>6.1} M calls/s in all",
                took.as_nanos() as f64 / per_thread as f64,
                calls / took.as_secs_f64() / 1e6
            );
        }
    }
}
