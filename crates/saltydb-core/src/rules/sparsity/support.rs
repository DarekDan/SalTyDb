//! Candidate keys from what a statement reads: its sources listed, mapped
//! to the cells that read them and intersected, the part with least to
//! list first.

use super::*;

/// Keys of a part an intersection listed that are looked up in the next
/// part (see [`PartLookup::sample`]).
pub(in crate::rules) const INTERSECT_SAMPLE: usize = 64;

/// Where a source's coordinates come from: an element, or a position of the
/// reading cube's key (by name in the source's dimension).
enum Coord<'e> {
    Id(ElementId),
    Of(usize),
    /// An argument computed from one position (an attribute).
    Map(usize, &'e CExpr),
}

/// A position's element as a source's dimension has it, kept by element
/// here: not worked out yet, none there, or not known (see
/// [`PartLookup::address`]).
const UNSEEN: ElementId = ElementId::MAX;
const MISSING: ElementId = ElementId::MAX - 1;
const UNKNOWN: ElementId = ElementId::MAX - 2;

/// One source of a part: its cube, dimensions and coordinates, whether it
/// holds text, and its elements by element here, per coordinate taken by
/// name (filled as they come up).
struct Source<'a> {
    cube: &'a Cube,
    dims: Vec<Arc<Dimension>>,
    coords: Vec<Coord<'a>>,
    texts: bool,
    names: Vec<Vec<ElementId>>,
}

/// Whether a part of an intersection can be non-zero at a key, found by
/// looking the key's source cells up: made only where every source of the
/// part reads stored leaf cells no rule adds to, of this cube or of
/// another addressed by element names and `!dim` (a rate by the reading
/// cube's product: `['Units'] * DB('Rates', !Product, 'Price')`).
pub(in crate::rules) struct PartLookup<'a> {
    model: &'a Model,
    cube: &'a Cube,
    compiled: &'a Compiled,
    dims: &'a [Arc<Dimension>],
    sources: Vec<Source<'a>>,
    at: Vec<ElementId>,
    eval_at: Vec<ElementId>,
}

impl<'a> PartLookup<'a> {
    pub(in crate::rules) fn new(
        model: &'a Model,
        cube: &'a Cube,
        compiled: &'a Compiled,
        dims: &'a [Arc<Dimension>],
        part: &'a Support,
        region: &Region,
    ) -> Option<PartLookup<'a>> {
        let Support::Gen(gens) = part else { return None };
        let mut sources: Vec<(&'a Cube, Vec<Arc<Dimension>>, Vec<Coord<'a>>)> = Vec::with_capacity(gens.len());
        for g in gens {
            match g {
                Gen::Same(subst) => {
                    if !subst.iter().all(|(p, id)| dims[*p].element_type(*id).is_leaf()) {
                        return None;
                    }
                    let mut src = region.clone();
                    for (p, id) in subst {
                        src[*p] = Some(Arc::new(std::iter::once(*id).collect()));
                    }
                    if !rule_free(compiled, dims, &src) {
                        return None;
                    }
                    let coords = (0..dims.len())
                        .map(|p| subst.iter().find(|(q, _)| *q == p).map_or(Coord::Of(p), |(_, id)| Coord::Id(*id)))
                        .collect();
                    sources.push((cube, dims.to_vec(), coords));
                }
                Gen::Other { cube: name, args } => {
                    let other = model.cube(name).ok()?;
                    if routed(|r| r.is_some_and(|r| !r.local(other))) {
                        return None;
                    }
                    let odims = model.cube_dimensions(other).ok()?;
                    let mut coords = Vec::with_capacity(args.len());
                    let mut src: Region = Vec::with_capacity(args.len());
                    for (a, od) in args.iter().zip(&odims) {
                        match a {
                            DbArg::Lit(n) => {
                                let id = lookup(od, n).filter(|id| od.element_type(*id).is_leaf())?;
                                src.push(Some(Arc::new(std::iter::once(id).collect())));
                                coords.push(Coord::Id(id));
                            }
                            DbArg::Dim(p) => {
                                src.push(None);
                                coords.push(Coord::Of(*p));
                            }
                            DbArg::Map { pos, expr } => {
                                src.push(None);
                                coords.push(Coord::Map(*pos, expr));
                            }
                            DbArg::Any => return None,
                        }
                    }
                    if let Some(rules) = model.cube_rules(other) {
                        let oc = rules.compiled(model, other);
                        let Ok(oc) = oc.as_ref() else { return None };
                        if !rule_free(oc, &odims, &src) {
                            return None;
                        }
                    }
                    sources.push((other, odims, coords));
                }
                Gen::Bounded(_) => return None,
            }
        }
        let sources = sources
            .into_iter()
            .map(|(c, odims, coords): (&'a Cube, Vec<Arc<Dimension>>, Vec<Coord<'a>>)| {
                let names = coords
                    .iter()
                    .map(|co| match co {
                        Coord::Of(p) | Coord::Map(p, _) if !std::ptr::eq(c, cube) => {
                            vec![UNSEEN; dims[*p].id_capacity()]
                        }
                        _ => Vec::new(),
                    })
                    .collect();
                Source { cube: c, texts: c.holds_text(), dims: odims, coords, names }
            })
            .collect();
        Some(PartLookup { model, cube, compiled, dims, sources, at: Vec::new(), eval_at: vec![0; dims.len()] })
    }

    /// Puts in `at` the cell of source `s` key `k` reads: `Some(false)`
    /// where there is none (an element not in its dimension), `None` where
    /// it is not known (a name of a consolidation there, whose leaves would
    /// have to be summed; a computed argument that fails).
    fn address(&mut self, s: usize, k: &[ElementId]) -> Option<bool> {
        let PartLookup { model, cube, compiled, dims, sources, at, eval_at } = self;
        let Source { cube: c, dims: odims, coords, names, .. } = &mut sources[s];
        at.clear();
        for (q, co) in coords.iter().enumerate() {
            let p = match co {
                Coord::Id(id) => {
                    at.push(*id);
                    continue;
                }
                Coord::Of(p) if std::ptr::eq(*c, *cube) => {
                    at.push(k[*p]);
                    continue;
                }
                Coord::Of(p) | Coord::Map(p, _) => *p,
            };
            let slot = names[q].get_mut(k[p] as usize)?;
            if *slot == UNSEEN {
                let name;
                let name = match co {
                    Coord::Map(_, expr) => {
                        eval_at.copy_from_slice(k);
                        let ctx = Ctx { model, cube, compiled, dims, coords: eval_at, leaf: false, totals: None };
                        match eval(&ctx, expr) {
                            Ok(v) => {
                                name = v.text();
                                Some(name.as_str())
                            }
                            Err(_) => None,
                        }
                    }
                    _ => Some(dims[p].element_name(k[p])),
                };
                *slot = match name.map(|n| lookup(&odims[q], n)) {
                    Some(Some(id)) if odims[q].element_type(id).is_leaf() => id,
                    Some(None) => MISSING,
                    _ => UNKNOWN,
                };
            }
            match *slot {
                MISSING => return Some(false),
                UNKNOWN => return None,
                id => at.push(id),
            }
        }
        Some(true)
    }

    /// Whether source `s` holds a value (a number not zero, or a text not
    /// empty) at the cell in `at`.
    fn holds(&self, store: &crate::store::StoreView<'_>, s: usize) -> bool {
        store.get_number(&self.at) != 0.0 || (self.sources[s].texts && !store.get_text(&self.at).is_empty())
    }

    /// Whether a source of the part holds a value at the cell key `k`
    /// reads: `None` where that is not known (see [`Self::address`]).
    pub(in crate::rules) fn inside(&mut self, k: &[ElementId]) -> Option<bool> {
        let mut unknown = false;
        for s in 0..self.sources.len() {
            match self.address(s, k) {
                Some(true) => {
                    if self.sources[s].cube.with_store(|store| self.holds(store, s)) {
                        return Some(true);
                    }
                }
                Some(false) => {}
                None => unknown = true,
            }
        }
        (!unknown).then_some(false)
    }

    /// Keeps the keys of `listed` a source of the part holds a value at,
    /// or where that is not known: each source's cells are read under one
    /// look at its store.
    pub(in crate::rules) fn retain(&mut self, listed: &mut KeySet) {
        // By key: 0 not found yet, 1 held, 2 not known.
        let mut found = vec![0u8; listed.len()];
        for s in 0..self.sources.len() {
            let (c, texts) = (self.sources[s].cube, self.sources[s].texts);
            if self.sources[s].coords.iter().any(|co| matches!(co, Coord::Map(..))) {
                // (A computed argument may read cells: worked out before
                // the store is looked at.)
                // (Flat: the keys' places, and their cells one after another.)
                let (mut places, mut cells): (Vec<usize>, Vec<ElementId>) = (Vec::new(), Vec::new());
                for (i, f) in found.iter_mut().enumerate().filter(|(_, f)| **f != 1) {
                    match self.address(s, &listed.key(i)) {
                        Some(true) => {
                            places.push(i);
                            cells.extend_from_slice(&self.at);
                        }
                        Some(false) => {}
                        None => *f = 2,
                    }
                }
                let arity = self.sources[s].dims.len();
                c.with_store(|store| {
                    for (i, at) in places.into_iter().zip(cells.chunks_exact(arity)) {
                        if store.get_number(at) != 0.0 || (texts && !store.get_text(at).is_empty()) {
                            found[i] = 1;
                        }
                    }
                });
                continue;
            }
            c.with_store(|store| {
                for (i, f) in found.iter_mut().enumerate() {
                    if *f == 1 {
                        continue;
                    }
                    match self.address(s, &listed.key(i)) {
                        Some(true) if self.holds(store, s) => *f = 1,
                        Some(_) => {}
                        None => *f = 2,
                    }
                }
            });
        }
        let mut i = 0;
        listed.retain(|_| {
            i += 1;
            found[i - 1] != 0
        });
    }

    /// How many of an even sample of `listed` lie inside the part, of how
    /// many sampled: `None` when one of them is not known.
    pub(in crate::rules) fn sample(&mut self, listed: &KeySet) -> Option<(usize, usize)> {
        let n = listed.len();
        if n == 0 {
            return None;
        }
        let picks = INTERSECT_SAMPLE.min(n);
        let mut inside = 0;
        for i in 0..picks {
            let k = listed.key(i * n / picks);
            inside += usize::from(self.inside(&k)?);
        }
        Some((inside, picks))
    }
}

/// Keeps the keys of `listed` that a part made of this cube's own cells
/// (`Gen::Same`, a consolidated element standing for its leaves) can make
/// non-zero, without listing the part: each source set is hashed with its
/// substituted positions left out, and a listed key is kept when the same
/// key, those positions left out, is there. (Listing the part spreads each
/// source cell over every element of those positions: an allocation's
/// 48,000 totals by product and period were 1.5M keys over the entities,
/// built to be intersected.) A hash collision keeps a key it need not:
/// candidates may be too many, never too few. `false` (nothing done) for
/// other parts or an unbounded source.
pub(in crate::rules) fn retain_projected(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    part: &Support,
    region: &Region,
    depth: u32,
    listed: &mut KeySet,
) -> Result<bool> {
    let Support::Gen(gens) = part else { return Ok(false) };
    if gens.is_empty() || !gens.iter().all(|g| matches!(g, Gen::Same(_))) {
        return Ok(false);
    }
    let masked = |k: &[ElementId], skip: &[usize]| -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = rustc_hash::FxHasher::default();
        for (p, e) in k.iter().enumerate() {
            if !skip.contains(&p) {
                e.hash(&mut h);
            }
        }
        h.finish()
    };
    let mut sets: Vec<(Vec<usize>, FxHashSet<u64>)> = Vec::with_capacity(gens.len());
    for g in gens {
        let Gen::Same(subst) = g else { unreachable!() };
        let mut src_region = region.clone();
        for (p, id) in subst {
            src_region[*p] = Some(Arc::new(leaves_of(&dims[*p], *id)));
        }
        let Some(src) = nonzero_keys(model, cube, Some(compiled), dims, &src_region, depth + 1, false)? else {
            return Ok(false);
        };
        if !src.boxes().is_empty() {
            return Ok(false);
        }
        let skip: Vec<usize> = subst.iter().map(|(p, _)| *p).collect();
        let hashes: FxHashSet<u64> = src.iter().map(|k| masked(&k, &skip)).collect();
        sets.push((skip, hashes));
    }
    listed.retain(|k| sets.iter().any(|(skip, hashes)| hashes.contains(&masked(k, skip))));
    Ok(true)
}

pub(in crate::rules) fn support_keys(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    support: &Support,
    region: &Region,
    depth: u32,
) -> Result<Option<KeySet>> {
    support_keys_with(model, cube, compiled, dims, support, region, depth, None)
}

/// Text rules followed from cube to cube (a text looked up from a text
/// looked up).
const TEXT_DEPTH: u32 = 3;

/// The cells of a region of a cube that can hold text: what it stores, and
/// what its rules for text can give. Nothing where the region has no text
/// cells. `None` when they cannot be listed and every cell of the region
/// is one of text (where only some may be, those that cannot be listed are
/// left out: a number looked up must not be taken as unbounded for a text
/// beside it).
fn source_texts(
    model: &Model,
    cube: &Cube,
    compiled: Option<&Compiled>,
    dims: &[Arc<Dimension>],
    region: &Region,
    depth: u32,
) -> Result<Option<Vec<KeySet>>> {
    let rules: Vec<&CStmt> = compiled
        .map(|c| c.statements.iter().filter(|s| matches!(s.qualifier, Qualifier::Str)).collect())
        .unwrap_or_default();
    let stored = cube.holds_text();
    if !stored && rules.is_empty() {
        return Ok(Some(Vec::new()));
    }
    // (The element of the last dimension says whether a cell is text.)
    let (Some(last), Some(asked)) = (dims.last(), region.last()) else { return Ok(Some(Vec::new())) };
    let is_text = |e: ElementId| last.element_type(e) == ElementType::String;
    let (possible, certain) = match asked {
        Some(ids) => {
            let texts = ids.iter().filter(|e| is_text(**e)).count();
            (texts > 0, texts > 0 && texts == ids.len())
        }
        None => ((0..last.id_capacity() as ElementId).any(|e| last.element(e).is_some() && is_text(e)), false),
    };
    if !possible {
        return Ok(Some(Vec::new()));
    }
    let mut out = Vec::new();
    if stored {
        let mut texts: Vec<ElementId> = Vec::new();
        cube.with_store(|s| {
            s.for_each_text(|k, v| {
                let inside = k.len() == dims.len()
                    && k.iter().zip(region).all(|(e, r)| r.as_ref().is_none_or(|r| r.contains(e)));
                if inside && !v.is_empty() {
                    texts.extend_from_slice(k);
                }
            })
        });
        if !texts.is_empty() {
            out.push(KeySet::from_flat(dims.len(), texts));
        }
    }
    let Some(compiled) = compiled else { return Ok(Some(out)) };
    // When finding the cells changes reach, what the rules read: where
    // they give text now says nothing of where it changed.
    let dependency = DELTA.with(|d| d.borrow().as_ref().is_some_and(|d| d.dependency));
    for s in rules {
        let mut sub = region.clone();
        for (p, ids) in &s.area {
            let allowed: FxHashSet<ElementId> = match &region[*p] {
                Some(r) => ids.iter().copied().filter(|i| r.contains(i)).collect(),
                None => ids.iter().copied().collect(),
            };
            sub[*p] = Some(Arc::new(allowed));
        }
        if sub.iter().any(|r| r.as_ref().is_some_and(|r| r.is_empty())) {
            continue;
        }
        let keys = match depth < TEXT_DEPTH {
            true => {
                let support = if dependency { &s.reads } else { &s.support };
                support_keys(model, cube, compiled, dims, support, &sub, depth + 1)?
            }
            false => None,
        };
        match keys {
            Some(keys) => out.push(keys),
            None if certain || dependency => return Ok(None),
            None => {}
        }
    }
    Ok(Some(out))
}

/// `support_keys`, listing only keys where a filter's predicates hold
/// (those of an enclosing intersection).
pub(in crate::rules) fn support_keys_with(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    support: &Support,
    region: &Region,
    depth: u32,
    mut filter: Option<&mut KeyFilter<'_>>,
) -> Result<Option<KeySet>> {
    Ok(match support {
        Support::Empty => Some(KeySet::empty(dims.len())),
        Support::All => None,
        Support::Stored if delta_mode() => Some(added_keys(cube, region)),
        Support::Stored => Some(stored_keys(cube, dims, region)),
        // Dimension predicates do not depend on cells (a set of rules with
        // one that does is not brought up to date: see `updated_set`).
        Support::Pred { .. } if delta_mode() => Some(KeySet::empty(dims.len())),
        Support::Pred { .. } => pred_keys(model, cube, compiled, dims, std::slice::from_ref(support), region)?,
        Support::Inter(parts) => {
            // Intersect the parts that can be bounded; unbounded parts do not
            // narrow. Dimension predicates filter what the others produce, or
            // generate the cells themselves when nothing else is bounded.
            let (preds, others): (Vec<&Support>, Vec<&Support>) =
                parts.iter().partition(|p| matches!(p, Support::Pred { .. }));
            let ranked = rank_parts(model, cube, compiled, dims, others, region);
            let preds: Vec<Support> = preds.into_iter().cloned().collect();
            if delta_mode() {
                // Whichever part bounded the set before: the additions of
                // every bounded part cover its additions.
                let mut all = Vec::new();
                for (_, p) in ranked {
                    all.extend(support_keys(model, cube, compiled, dims, p, region, depth)?);
                }
                let mut keys = KeySet::union_all(dims.len(), all);
                if !preds.is_empty() {
                    let mut holds = PredsHold::new(model, cube, compiled, dims, &preds);
                    keys.retain(|k| holds.at(k));
                }
                return Ok(Some(keys));
            }
            // Predicates over a few elements of the region are asked first:
            // where none holds nothing is listed, and elements they rule
            // out are left out of what is.
            let narrowed = match narrow_by_preds(model, cube, compiled, dims, &preds, region) {
                Narrowed::Empty => return Ok(Some(KeySet::empty(dims.len()))),
                Narrowed::To(r) => Some(r),
                Narrowed::Same => None,
            };
            let region: &Region = narrowed.as_ref().unwrap_or(region);
            let started = stats::tracing().then(std::time::Instant::now);
            let choice =
                choose_parts(model, cube, compiled, dims, support, parts, ranked, &preds, region, depth, filter)?;
            if let Some(started) = started.filter(|t| t.elapsed() > std::time::Duration::from_millis(2)) {
                crate::diag!(
                    "[inter] {:?} on {} depth {depth}, parts used {:#b}: {}",
                    started.elapsed(),
                    cube.name(),
                    choice.used,
                    choice.explain()
                );
            }
            match choice.keys {
                Some(mut keys) if !preds.is_empty() => {
                    let mut holds = PredsHold::new(model, cube, compiled, dims, &preds);
                    keys.retain(|k| holds.at(k));
                    Some(keys)
                }
                Some(keys) => Some(keys),
                None if !preds.is_empty() => pred_keys(model, cube, compiled, dims, &preds, region)?,
                None => None,
            }
        }
        Support::Gen(gens) => {
            let delta = delta_mode();
            let mut parts = Vec::with_capacity(gens.len());
            let mut seen_same: Vec<&[(usize, ElementId)]> = Vec::new();
            for g in gens {
                if let Gen::Same(s) = g {
                    if seen_same.contains(&s.as_slice()) {
                        continue;
                    }
                    seen_same.push(s.as_slice());
                }
                match gen_keys(model, cube, compiled, dims, g, region, depth, filter.as_deref_mut())? {
                    Some(keys) => parts.push(keys),
                    // A source that is not bounded adds nothing new.
                    None if delta => {}
                    None => {
                        // (Of several sources: what one would have made
                        // is the least all of them make, not the most.)
                        if let Some(f) = filter.as_deref_mut().filter(|_| gens.len() > 1) {
                            f.over = f.over.filter(|(_, least)| *least);
                        }
                        return Ok(None);
                    }
                }
            }
            Some(KeySet::union_all(dims.len(), parts))
        }
    })
}

/// The cells one source of a statement can make non-zero (`None`: not
/// bounded).
pub(in crate::rules) fn gen_keys(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    g: &Gen,
    region: &Region,
    depth: u32,
    mut filter: Option<&mut KeyFilter<'_>>,
) -> Result<Option<KeySet>> {
    Ok(Some({
        {
            {
                match g {
                    Gen::Same(subst) => {
                        let mut src_region = region.clone();
                        for (p, id) in subst {
                            src_region[*p] = Some(Arc::new(leaves_of(&dims[*p], *id)));
                        }
                        // Listed under a cap (an intersection trying its
                        // parts): stored cells no rule adds to are counted
                        // first, up to the cap, instead of listed in full
                        // to be dropped (`['Units'] * ['Price']`: the second
                        // part, as large as the first, was listed for nothing).
                        let plain_src = !subst.is_empty()
                            && subst.iter().all(|(p, id)| leaf_number(dims, *p, *id))
                            && rule_free(compiled, dims, &src_region);
                        let cap = filter.as_ref().filter(|f| f.probe).map_or(usize::MAX, |f| f.cap);
                        if cap < usize::MAX && plain_src && stored_exceed(cube, &src_region, cap) {
                            // At most what the stretch of the store holds,
                            // for every element of the positions replaced.
                            let each = subst
                                .iter()
                                .try_fold(1usize, |a, (p, _)| region[*p].as_ref().map(|s| a.saturating_mul(s.len())));
                            if let (Some(f), Some(each)) = (filter.as_deref_mut(), each) {
                                let sorted = sorted_region(&src_region);
                                let held = cube.with_store(|s| {
                                    s.plain().map(|b| b.scan_tasks(1, &sorted).iter().map(|t| t.cells()).sum::<usize>())
                                });
                                f.over = held.map(|n| (n.saturating_mul(each), false));
                            }
                            return Ok(None);
                        }
                        let Some(src) = nonzero_keys(model, cube, Some(compiled), dims, &src_region, depth + 1, false)?
                        else {
                            return Ok(None);
                        };
                        let mut positions: Vec<usize> = subst.iter().map(|(p, _)| *p).collect();
                        positions.sort_unstable();
                        positions.dedup();
                        // Source cells lie in the region everywhere else.
                        let Some(mut mapped) = expand(&src, &positions, region, false, filter) else {
                            return Ok(None);
                        };
                        if plain_src && positions.len() == subst.len() {
                            mapped.set_carried_subst(subst.clone().into_boxed_slice());
                        }
                        mapped
                    }
                    Gen::Other { cube: name, args } => {
                        let Ok(other) = model.cube(name) else { return Ok(None) };
                        let Ok(odims) = model.cube_dimensions(other) else { return Ok(None) };
                        let mut src_region: Region = args
                            .iter()
                            .zip(&odims)
                            .map(|(a, od)| match a {
                                DbArg::Lit(n) => match lookup(od, n) {
                                    // A consolidated element is non-zero where its leaves are.
                                    Some(id) => Some(Arc::new(leaves_of(od, id))),
                                    None => Some(Arc::new(FxHashSet::default())),
                                },
                                DbArg::Dim(p) => region[*p].as_ref().map(|s| {
                                    Arc::new(s.iter().filter_map(|e| lookup(od, dims[*p].element_name(*e))).collect())
                                }),
                                DbArg::Map { .. } | DbArg::Any => None,
                            })
                            .collect();
                        // Computed arguments are followed element by element,
                        // unless that leads back to a set being computed with
                        // only those positions shifted (a balance read from the
                        // previous period): the position is then left open, and
                        // the set is the fixpoint over all its elements. Deep
                        // chains of sources are left open too.
                        let computed: Vec<usize> =
                            (0..args.len()).filter(|i| matches!(args[*i], DbArg::Map { .. })).collect();
                        let self_chained = std::ptr::eq(&**other, cube)
                            && compiled.overlapping(&src_region).into_iter().any(|idx| {
                                let st = &compiled.statements[idx as usize];
                                st.chained
                                    && matches!(st.qualifier, Qualifier::Any | Qualifier::Leaf)
                                    && st.area.iter().all(|(p, ids)| match &src_region[*p] {
                                        Some(r) => ids.iter().any(|id| r.contains(id)),
                                        None => ids.iter().any(|id| dims[*p].element_type(*id).is_leaf()),
                                    })
                            });
                        let exact = !computed.is_empty() && depth < MAP_DEPTH && {
                            let parts = region_parts(&src_region);
                            let address = other.instance() as usize;
                            !IN_PROGRESS.with(|p| {
                                p.borrow().iter().any(|f| {
                                    f.key.0 == address
                                        && f.parts.len() == parts.len()
                                        && (0..parts.len()).all(|i| {
                                            computed.contains(&i)
                                                || f.parts[i] == parts[i]
                                                || (self_chained && matches!(args[i], DbArg::Lit(_)) && f.single[i])
                                        })
                                })
                            })
                        };
                        let mut maps: Vec<Option<ElementMap>> = (0..args.len()).map(|_| None).collect();
                        if exact {
                            for &i in &computed {
                                let DbArg::Map { pos, expr } = &args[i] else { continue };
                                let map = element_map(
                                    model,
                                    cube,
                                    compiled,
                                    dims,
                                    *pos,
                                    expr,
                                    region[*pos].as_deref(),
                                    &odims[i],
                                );
                                if let Some(m) = &map {
                                    src_region[i] = Some(Arc::new(m.keys().copied().collect()));
                                }
                                maps[i] = map;
                            }
                        }
                        let ocompiled = model.cube_rules(other).map(|r| r.compiled(model, other));
                        let ocomp = ocompiled.as_ref().and_then(|c| c.as_ref().as_ref().ok());
                        let Some(src) = nonzero_keys(model, other, ocomp, &odims, &src_region, depth + 1, false)?
                        else {
                            return Ok(None);
                        };
                        // The text of the source cube counts as its numbers
                        // do: a text looked up from another cube is a value
                        // where that cube has one. (Its numbers alone were
                        // listed, and a row whose one value was such a text
                        // was left out by zero suppression from the cells.)
                        let Some(texts) = source_texts(model, other, ocomp, &odims, &src_region, depth)? else {
                            return Ok(None);
                        };
                        let src = match texts {
                            texts if texts.is_empty() => src,
                            texts => Arc::new(KeySet::union_all(
                                odims.len(),
                                std::iter::once((*src).clone()).chain(texts).collect(),
                            )),
                        };
                        // Map source keys back to this cube's coordinates:
                        // (source position, position here) per argument that
                        // ties them.
                        let mut back: Vec<(usize, usize)> = Vec::new();
                        for (i, a) in args.iter().enumerate() {
                            match a {
                                DbArg::Dim(p) => back.push((i, *p)),
                                DbArg::Map { pos, .. } if maps[i].is_some() => back.push((i, *pos)),
                                _ => {}
                            }
                        }
                        let mapped_positions: Vec<usize> = back.iter().map(|(_, p)| *p).collect();
                        // Elements are matched by name once per source element.
                        let mut names: Vec<FxHashMap<ElementId, Option<ElementId>>> =
                            vec![FxHashMap::default(); back.len()];
                        let mut partial: Vec<ElementId> = Vec::new();
                        const OPEN: ElementId = ElementId::MAX;
                        let mut found: Vec<Vec<ElementId>> = vec![Vec::new(); back.len()];
                        let mut targets: Vec<Vec<ElementId>> = Vec::new();
                        // The common shape (every argument passes a position
                        // through by name, each position once): elements
                        // matched through a table per argument, nothing
                        // allocated per key. A source element several
                        // elements here lead to (one period of a thousand,
                        // in a balance rolled forward) has its keys made
                        // for each of them; it used to send every key of
                        // the set the slow way (115 ms for 2M).
                        let simple = back.iter().enumerate().all(|(n, (_, p))| back[..n].iter().all(|(_, q)| q != p));
                        // Keys made out of turn (see MANY below).
                        let mut extra: Vec<ElementId> = Vec::new();
                        if simple {
                            const UNSEEN: ElementId = ElementId::MAX;
                            const MISSING: ElementId = ElementId::MAX - 1;
                            const MANY: ElementId = ElementId::MAX - 2;
                            // By source element: the element here (computed
                            // arguments from their map, the others by name
                            // as they come up).
                            let mut tables: Vec<Vec<ElementId>> = back
                                .iter()
                                .map(|(i, _)| match &maps[*i] {
                                    Some(m) => {
                                        let mut t = vec![MISSING; odims[*i].id_capacity()];
                                        for (from, to) in m {
                                            if let (Some(slot), Some(first)) = (t.get_mut(*from as usize), to.first()) {
                                                *slot = if to.len() == 1 { *first } else { MANY };
                                            }
                                        }
                                        t
                                    }
                                    None => vec![UNSEEN; odims[*i].id_capacity()],
                                })
                                .collect();
                            // Positions no argument ties: with one element
                            // allowed each, the keys are final as mapped
                            // (membership of the tied positions is checked
                            // here); otherwise they are filled in below.
                            let free: Vec<usize> = (0..dims.len()).filter(|p| !mapped_positions.contains(p)).collect();
                            let single: Option<Vec<ElementId>> = free
                                .iter()
                                .map(|p| {
                                    region[*p].as_ref().filter(|s| s.len() == 1).and_then(|s| s.iter().next().copied())
                                })
                                .collect();
                            let mut t = vec![OPEN; dims.len()];
                            if let Some(values) = &single {
                                for (p, v) in free.iter().zip(values) {
                                    t[*p] = *v;
                                }
                            }
                            let member: Vec<Option<Vec<u64>>> = back
                                .iter()
                                .map(|(_, p)| {
                                    region[*p].as_deref().filter(|_| single.is_some()).map(|set| {
                                        let top = set.iter().copied().max().map_or(0, |m| m as usize + 1);
                                        let mut bits = vec![0u64; top.div_ceil(64)];
                                        for &e in set {
                                            bits[e as usize / 64] |= 1 << (e % 64);
                                        }
                                        bits
                                    })
                                })
                                .collect();
                            partial.reserve(src.len() * dims.len());
                            let allowed = |n: usize, to: ElementId| {
                                member[n].as_ref().is_none_or(|bits| {
                                    bits.get(to as usize / 64).is_some_and(|w| w & (1 << (to % 64)) != 0)
                                })
                            };
                            let mut several: Vec<(usize, &[ElementId])> = Vec::new();
                            let mut turn: Vec<usize> = Vec::new();
                            // Keys made already (by the elements of the tied
                            // positions, packed): a source with more positions
                            // than its arguments tie makes the same key many
                            // times (1M sales cells by product and customer
                            // are 11,000 ledger cells by period and entity,
                            // and were listed and sorted a million strong).
                            // (Only then: a source tied at every position
                            // but those pinned to one element makes each
                            // key once, and a set of a chain's 960,000 keys
                            // per cube doubled its time.)
                            let repeats = (0..odims.len()).any(|i| {
                                !back.iter().any(|(j, _)| *j == i) && src_region[i].as_ref().is_none_or(|s| s.len() > 1)
                            });
                            // (The tied positions packed into 128 bits: 32
                            // bits each up to four, else the bits of each
                            // dimension's ids. Only up to four were noted, and
                            // a balance read across nine dimensions mapped
                            // 6M source keys, sorting what it had made every
                            // so often to drop the repeats: 0.5 s a time.)
                            let shifts: Option<Vec<u32>> = if back.len() <= 4 {
                                Some((0..back.len() as u32).map(|n| 32 * (back.len() as u32 - 1 - n)).collect())
                            } else {
                                let bits: Vec<u32> = back
                                    .iter()
                                    .map(|(_, p)| {
                                        (usize::BITS - dims[*p].id_capacity().saturating_sub(1).leading_zeros()).max(1)
                                    })
                                    .collect();
                                (bits.iter().sum::<u32>() <= 128).then(|| {
                                    let mut at = 0;
                                    bits.iter()
                                        .map(|b| {
                                            let s = at;
                                            at += b;
                                            s
                                        })
                                        .collect()
                                })
                            };
                            let mut made: Option<FxHashSet<u128>> =
                                (repeats && shifts.is_some() && src.len() > 1024).then(FxHashSet::default);
                            let shifts = shifts.unwrap_or_default();
                            // Keys whose free positions are still to be
                            // filled in differ in the tied positions only:
                            // every so often those made so far are reduced
                            // to one of each. (A balance's 5.9M source cells
                            // of 26 periods are 237,000 items: the keys were
                            // all held, 284 MB, to be reduced at the end.)
                            let mut reduce_at = SEED_KEYS * dims.len();
                            // A packed source: a key that is, at the
                            // positions tied, one seen already makes what
                            // that one made, and is passed over before it is
                            // unpacked. (The 6.2M cells of a balance over 26
                            // periods are 237,000 items: 85 ns a key to map
                            // them all, 0.5 s a pass.)
                            let projected = src.projected(back.iter().map(|(i, _)| *i));
                            let mut seen_tied: FxHashSet<u128> = FxHashSet::default();
                            let mut last_tied: Option<u128> = None;
                            'src: for at in 0..src.len() {
                                if let Some((keys, mask)) = projected {
                                    let tied = keys[at] & mask;
                                    if last_tied == Some(tied) || !seen_tied.insert(tied) {
                                        continue 'src;
                                    }
                                    last_tied = Some(tied);
                                }
                                let k = src.key(at);
                                let k: &[ElementId] = &k;
                                if single.is_none() && partial.len() >= reduce_at {
                                    for k in partial.chunks_exact_mut(dims.len().max(1)) {
                                        for p in &free {
                                            k[*p] = 0;
                                        }
                                    }
                                    partial = KeySet::from_flat(dims.len(), std::mem::take(&mut partial)).into_flat();
                                    reduce_at = (partial.len() * 2).max(SEED_KEYS * dims.len());
                                }
                                several.clear();
                                for (n, (i, p)) in back.iter().enumerate() {
                                    let e = k[*i];
                                    let Some(slot) = tables[n].get_mut(e as usize) else { continue 'src };
                                    if *slot == UNSEEN {
                                        *slot = lookup(&dims[*p], odims[*i].element_name(e)).unwrap_or(MISSING);
                                    }
                                    let to = *slot;
                                    if to == MISSING {
                                        continue 'src;
                                    }
                                    if to == MANY {
                                        match maps[*i].as_ref().and_then(|m| m.get(&e)) {
                                            Some(all) => several.push((n, all.as_slice())),
                                            None => continue 'src,
                                        }
                                        continue;
                                    }
                                    if !allowed(n, to) {
                                        continue 'src;
                                    }
                                    t[*p] = to;
                                }
                                if several.is_empty() {
                                    if let Some(made) = made.as_mut() {
                                        if !made.insert(
                                            back.iter()
                                                .zip(&shifts)
                                                .fold(0u128, |a, ((_, p), s)| a | (u128::from(t[*p]) << s)),
                                        ) {
                                            continue;
                                        }
                                    }
                                    partial.extend_from_slice(&t);
                                    continue;
                                }
                                // Every combination of the elements that
                                // lead to this key (they come out of turn:
                                // kept apart where the keys are final).
                                let out = if single.is_some() { &mut extra } else { &mut partial };
                                turn.clear();
                                turn.resize(several.len(), 0);
                                'combinations: loop {
                                    let mut fits = true;
                                    for ((n, all), at) in several.iter().zip(&turn) {
                                        fits &= allowed(*n, all[*at]);
                                        t[back[*n].1] = all[*at];
                                    }
                                    if fits {
                                        out.extend_from_slice(&t);
                                    }
                                    for (at, (_, all)) in turn.iter_mut().zip(&several) {
                                        *at += 1;
                                        if *at < all.len() {
                                            continue 'combinations;
                                        }
                                        *at = 0;
                                    }
                                    break;
                                }
                            }
                            if single.is_some() {
                                let keys = KeySet::from_flat(dims.len(), partial);
                                return Ok(Some(if extra.is_empty() {
                                    keys
                                } else {
                                    keys.union(KeySet::from_flat(dims.len(), extra))
                                }));
                            }
                        }
                        for k in src.iter().filter(|_| !simple) {
                            let k: &[ElementId] = &k;
                            // The elements here that lead to this source key,
                            // per argument.
                            for (n, (i, p)) in back.iter().enumerate() {
                                found[n].clear();
                                match &maps[*i] {
                                    Some(m) => found[n].extend(m.get(&k[*i]).into_iter().flatten()),
                                    None => found[n].extend(
                                        *names[n]
                                            .entry(k[*i])
                                            .or_insert_with(|| lookup(&dims[*p], odims[*i].element_name(k[*i]))),
                                    ),
                                }
                            }
                            // Every combination that agrees where two
                            // arguments tie the same position.
                            targets.clear();
                            targets.push(vec![OPEN; dims.len()]);
                            for (n, (_, p)) in back.iter().enumerate() {
                                if targets.len() == 1 && targets[0][*p] == OPEN && found[n].len() == 1 {
                                    targets[0][*p] = found[n][0];
                                    continue;
                                }
                                let mut next = Vec::new();
                                for t in targets.drain(..) {
                                    if t[*p] != OPEN {
                                        if found[n].contains(&t[*p]) {
                                            next.push(t);
                                        }
                                    } else {
                                        for e in &found[n] {
                                            let mut u = t.clone();
                                            u[*p] = *e;
                                            next.push(u);
                                        }
                                    }
                                }
                                targets = next;
                                if targets.is_empty() {
                                    break;
                                }
                            }
                            for t in &targets {
                                partial.extend_from_slice(t);
                            }
                        }
                        let free: Vec<usize> = (0..dims.len()).filter(|p| !mapped_positions.contains(p)).collect();
                        // A free position the region leaves open (the period a
                        // balance is rolled forward over, past the levels it is
                        // followed exactly) is every leaf of its dimension, where
                        // listing them stays within what a set is widened to:
                        // open is not unbounded. (Left unlisted, a balance over
                        // 40 items of 20,000 had all 480,000 cells evaluated.)
                        let open: Vec<usize> = free.iter().copied().filter(|p| region[*p].is_none()).collect();
                        if open.is_empty() {
                            let Some(mapped) = fill(partial, &free, region, filter) else { return Ok(None) };
                            mapped
                        } else {
                            // (Counted once the free positions are dropped: the
                            // keys of 25 periods of an item are one key here.)
                            for k in partial.chunks_exact_mut(dims.len().max(1)) {
                                for p in &free {
                                    k[*p] = 0;
                                }
                            }
                            let seeded = KeySet::from_flat(dims.len(), partial);
                            let mut widened = region.clone();
                            let mut cells = seeded.len().max(1);
                            for p in open {
                                let leaves: FxHashSet<ElementId> = dims[p]
                                    .hierarchies()
                                    .flat_map(|h| h.members())
                                    .filter(|e| leaf_number(dims, p, *e))
                                    .collect();
                                cells = cells.saturating_mul(leaves.len());
                                if cells > EXPAND_LIMIT {
                                    return Ok(None);
                                }
                                widened[p] = Some(Arc::new(leaves));
                            }
                            // Worth listing only where it leaves most of the
                            // area out: where nearly every item holds a balance
                            // (a few accounts over 2,000 periods) the area's
                            // cells are evaluated as they are, as before.
                            let area = widened.iter().fold(1u128, |n, r| {
                                n.saturating_mul(r.as_ref().map_or(u128::MAX, |s| s.len() as u128))
                            });
                            if (cells as u128).saturating_mul(OPEN_LISTED_SHARE) > area {
                                return Ok(None);
                            }
                            // In a later round of a fixpoint only the seeds this
                            // source has not listed in an earlier round: what
                            // the others give is in the set already, as the
                            // rounds' results are accumulated. (The last round
                            // of a running balance made all of its 6.2M cells
                            // again to find nothing new: 1.6 s of 3.1.) Not
                            // under an intersection or predicates (a filter),
                            // whose other parts may have grown since.
                            let seeded = match filter.is_none().then(|| seen_seeds_key(g, region)).flatten() {
                                Some(key) => SEEN_SEEDS.with(|m| {
                                    let mut m = m.borrow_mut();
                                    match m.get_mut(&key) {
                                        Some(seen) => {
                                            let new = seeded.difference(seen);
                                            seen.absorb(&new);
                                            new
                                        }
                                        None => {
                                            m.insert(key, seeded.clone());
                                            seeded
                                        }
                                    }
                                }),
                                None => seeded,
                            };
                            let Some(mapped) = expand(&seeded, &free, &widened, true, filter) else { return Ok(None) };
                            mapped
                        }
                    }
                    Gen::Bounded(inner) => {
                        match support_keys_with(model, cube, compiled, dims, inner, region, depth, filter)? {
                            Some(keys) => keys,
                            None => return Ok(None),
                        }
                    }
                }
            }
        }
    }))
}

/// The seeds each source of a statement has listed with a position open, in
/// the rounds of a fixpoint so far: by the fixpoint (the innermost frame),
/// the source and its region (see `gen_keys`).
pub(in crate::rules) type SeenSeedsKey = ((usize, u64, bool), usize, u64);

thread_local! {
    pub(in crate::rules) static SEEN_SEEDS: std::cell::RefCell<FxHashMap<SeenSeedsKey, KeySet>> =
        std::cell::RefCell::new(FxHashMap::default());
}

/// Where a source's seeds are noted (`None`: not inside a fixpoint, or
/// bringing a set up to date).
pub(in crate::rules) fn seen_seeds_key(g: &Gen, region: &Region) -> Option<SeenSeedsKey> {
    if delta_mode() {
        return None;
    }
    let frame = IN_PROGRESS.with(|p| p.borrow().last().map(|f| f.key))?;
    Some((frame, std::ptr::from_ref(g) as usize, region_fingerprint(&region_parts(region))))
}

/// Forgets the seeds noted for a fixpoint when it ends, however it ends.
pub(in crate::rules) struct SeenSeedsGuard(pub(super) (usize, u64, bool));

impl Drop for SeenSeedsGuard {
    fn drop(&mut self) {
        let frame = self.0;
        SEEN_SEEDS.with(|m| m.borrow_mut().retain(|k, _| k.0 != frame));
    }
}

/// Keys with free positions still to fill made before they are reduced to
/// one of each (see `gen_keys`).
pub(in crate::rules) const SEED_KEYS: usize = 1 << 19;

/// An open position is listed (see `gen_keys`) where the cells listed are at
/// most one in this many of the area's.
pub(in crate::rules) const OPEN_LISTED_SHARE: u128 = 4;

/// Levels of sources through which computed `DB` arguments are followed
/// element by element.
pub(in crate::rules) const MAP_DEPTH: u32 = 4;

/// Source elements of a computed `DB` argument, each with the elements of
/// the position it reads that lead to it.
pub(in crate::rules) type ElementMap = FxHashMap<ElementId, Vec<ElementId>>;

/// Evaluates a `DB` argument that reads one position for every element
/// allowed there (every leaf when the region is open). An element whose
/// name the source dimension lacks leads nowhere; a consolidated source
/// element stands for its leaves. `None` when there are too many elements
/// or the argument cannot be evaluated.
pub(in crate::rules) fn element_map(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    pos: usize,
    expr: &CExpr,
    allowed: Option<&FxHashSet<ElementId>>,
    source: &Dimension,
) -> Option<ElementMap> {
    let mut domain: Vec<ElementId> = match allowed {
        Some(set) => set.iter().copied().collect(),
        None => dims[pos].hierarchies().flat_map(|h| h.members()).filter(|e| leaf_number(dims, pos, *e)).collect(),
    };
    domain.sort_unstable();
    domain.dedup();
    if domain.len() as u128 > PRED_LIMIT {
        return None;
    }
    stats::bump(|s| s.pred_evals += domain.len() as u64);
    let mut at = vec![0; dims.len()];
    let mut map = ElementMap::default();
    for e in domain {
        at[pos] = e;
        let ctx = Ctx { model, cube, compiled, dims, coords: &at, leaf: false, totals: None };
        let name = eval(&ctx, expr).ok()?.text();
        if let Some(id) = lookup(source, &name) {
            for leaf in leaves_of(source, id) {
                map.entry(leaf).or_default().push(e);
            }
        }
    }
    Some(map)
}

/// Estimated number of cells a support part produces in a region: the size
/// of its source set when that set is kept (see `NZ_LATEST`), otherwise
/// the cells it leaves open times the density of the cube it reads.
pub(in crate::rules) fn estimated_cells(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    support: &Support,
    region: &Region,
) -> u128 {
    let density = |c: &Cube, d: &[Arc<Dimension>]| -> f64 {
        let capacity = d.iter().fold(1f64, |a, d| a * d.id_capacity().max(1) as f64);
        (c.numeric_len() as f64 / capacity).max(1e-12)
    };
    let scaled = |free: u128, density: f64| -> u128 {
        if free == u128::MAX {
            u128::MAX
        } else {
            (free as f64 * density).ceil() as u128
        }
    };
    match support {
        Support::Gen(gens) if gens.len() == 1 => match &gens[0] {
            Gen::Same(subst) => {
                let mut src_region = region.clone();
                for (p, id) in subst {
                    src_region[*p] = Some(Arc::new(leaves_of(&dims[*p], *id)));
                }
                let slot = (
                    cube.instance() as usize,
                    rules_structure(model, cube, compiled),
                    region_fingerprint(&region_parts(&src_region)),
                    false,
                );
                match NZ_LATEST.read().get(&slot).and_then(|l| l.keys.upgrade()).map(|k| k.len()) {
                    Some(n) => n as u128,
                    None => scaled(free_cells(dims, support, region), density(cube, dims)),
                }
            }
            Gen::Other { cube: name, .. } => {
                match model.cube(name).ok().and_then(|c| model.cube_dims(c).ok().map(|d| (c, d))) {
                    Some((other, odims)) => scaled(free_cells(dims, support, region), density(other, &odims)),
                    None => free_cells(dims, support, region),
                }
            }
            Gen::Bounded(inner) => estimated_cells(model, cube, compiled, dims, inner, region),
        },
        Support::Inter(parts) => {
            parts.iter().map(|p| estimated_cells(model, cube, compiled, dims, p, region)).min().unwrap_or(u128::MAX)
        }
        _ => free_cells(dims, support, region),
    }
}

/// About how many of another cube's cells a part has to list for a region:
/// the cube's cells spread evenly over the elements the region leaves it
/// (`u128::MAX` where that is not known, or the part is not one cube's
/// cells). Tells apart the parts `estimated_cells` cannot.
pub(in crate::rules) fn listed_cells(
    model: &Model,
    dims: &[Arc<Dimension>],
    support: &Support,
    region: &Region,
) -> u128 {
    let Support::Gen(gens) = support else { return u128::MAX };
    let [Gen::Other { cube: name, args }] = gens.as_slice() else { return u128::MAX };
    let Some((other, odims)) = model.cube(name).ok().and_then(|c| model.cube_dims(c).ok().map(|d| (c, d))) else {
        return u128::MAX;
    };
    // Of each of its dimensions, the share the region leaves.
    let mut share = other.numeric_len() as f64;
    for (a, od) in args.iter().zip(odims.iter()) {
        let all = od.id_capacity().max(1) as f64;
        share *= match a {
            DbArg::Lit(_) => 1.0 / all,
            DbArg::Dim(p) | DbArg::Map { pos: p, .. } => {
                region[*p].as_ref().map_or(1.0, |s| (s.len() as f64 / dims[*p].id_capacity().max(1) as f64).min(1.0))
            }
            DbArg::Any => 1.0,
        };
    }
    share.ceil() as u128
}

/// Rough size of what a support part leaves open: the product of the region
/// sizes of the positions it does not pin down (`u128::MAX` when unknown).
pub(in crate::rules) fn free_cells(dims: &[Arc<Dimension>], support: &Support, region: &Region) -> u128 {
    let size = |p: usize| region[p].as_ref().map_or(u128::MAX, |s| s.len() as u128);
    let product = |positions: &mut dyn Iterator<Item = usize>| positions.fold(1u128, |a, p| a.saturating_mul(size(p)));
    match support {
        Support::Empty | Support::Stored => 1,
        Support::All => u128::MAX,
        Support::Pred { .. } => u128::MAX,
        Support::Inter(parts) => parts.iter().map(|p| free_cells(dims, p, region)).min().unwrap_or(u128::MAX),
        Support::Gen(gens) => gens
            .iter()
            .map(|g| match g {
                Gen::Same(subst) => product(&mut subst.iter().map(|(p, _)| *p)),
                Gen::Other { args, .. } => {
                    let mapped: Vec<usize> = args
                        .iter()
                        .filter_map(|a| match a {
                            DbArg::Dim(p) | DbArg::Map { pos: p, .. } => Some(*p),
                            _ => None,
                        })
                        .collect();
                    product(&mut (0..dims.len()).filter(|p| !mapped.contains(p)))
                }
                Gen::Bounded(inner) => free_cells(dims, inner, region),
            })
            .fold(0u128, u128::saturating_add),
    }
}
