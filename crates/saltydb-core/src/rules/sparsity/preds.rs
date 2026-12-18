//! Conditions on dimension elements: where they hold, and what they leave
//! of a region before anything is listed.

use super::*;

/// Whether dimension predicates hold at the cells of a set, one after
/// another. A predicate reads the elements at its positions and nothing
/// else, so one over a single position is worked out once per element and
/// looked up from then on, and one over several once per combination.
/// (Evaluated at every cell, the `IF(DIMIX(...) = 1, ...)` of a balance
/// rolled forward took 170 ms for 2M cells, at each of the two sets a first
/// read makes of them.)
pub(in crate::rules) struct PredsHold<'a> {
    pub(in crate::rules) model: &'a Model,
    pub(in crate::rules) cube: &'a Cube,
    pub(in crate::rules) compiled: &'a Compiled,
    pub(in crate::rules) dims: &'a [Arc<Dimension>],
    pub(in crate::rules) preds: Vec<(&'a [usize], &'a CExpr, PredSeen)>,
    /// What the predicates' parts gave (see `PredParts`).
    pub(in crate::rules) parts: PredParts,
}

pub(in crate::rules) enum PredSeen {
    /// By element of the one position: 0 not asked yet, 1 holds, 2 does not.
    One(Vec<u8>),
    /// By the elements of up to four positions, packed 32 bits each.
    Packed(FxHashMap<u128, bool>),
    Several(FxHashMap<Box<[ElementId]>, bool>),
}

impl<'a> PredsHold<'a> {
    pub(in crate::rules) fn new(
        model: &'a Model,
        cube: &'a Cube,
        compiled: &'a Compiled,
        dims: &'a [Arc<Dimension>],
        preds: &'a [Support],
    ) -> Self {
        let preds = preds
            .iter()
            .filter_map(|p| match p {
                // (Left out, it holds anywhere.)
                Support::Pred { cells, .. } if unseen(*cells) => None,
                Support::Pred { positions, expr, .. } => {
                    let seen = match positions.as_slice() {
                        [q] => PredSeen::One(vec![0; dims[*q].id_capacity()]),
                        ps if ps.len() <= 4 => PredSeen::Packed(FxHashMap::default()),
                        _ => PredSeen::Several(FxHashMap::default()),
                    };
                    Some((positions.as_slice(), &**expr, seen))
                }
                _ => None,
            })
            .collect();
        PredsHold { model, cube, compiled, dims, preds, parts: PredParts::default() }
    }

    pub(in crate::rules) fn at(&mut self, key: &[ElementId]) -> bool {
        (0..self.preds.len()).all(|i| self.one(i, key))
    }

    /// For a predicate `x @= !Dim` (either way round) whose `x` does not read
    /// position `listed` (that of `!Dim`): the one element there it holds
    /// at, given the other positions of `key` (`Some(None)`: none). `None`
    /// for other predicates.
    pub(in crate::rules) fn equal_element(
        &self,
        i: usize,
        listed: usize,
        key: &[ElementId],
    ) -> Option<Option<ElementId>> {
        let CExpr::Bin(Op::SEq, a, b) = self.preds[i].1 else { return None };
        let other = match (&**a, &**b) {
            (CExpr::DimElem(p), x) | (x, CExpr::DimElem(p)) if *p == listed => x,
            _ => return None,
        };
        let mut reads = Vec::new();
        if !dim_only(other, &mut reads) || reads.contains(&listed) {
            return None;
        }
        let ctx = Ctx {
            model: self.model,
            cube: self.cube,
            compiled: self.compiled,
            dims: self.dims,
            coords: key,
            leaf: false,
            totals: None,
        };
        let name = eval(&ctx, other).ok()?.text();
        Some(lookup(&self.dims[listed], &name))
    }

    /// Whether predicate `i` holds at a key (only its positions are read).
    pub(in crate::rules) fn one(&mut self, i: usize, key: &[ElementId]) -> bool {
        let (model, cube, compiled, dims) = (self.model, self.cube, self.compiled, self.dims);
        let parts = &mut self.parts;
        let (positions, expr, seen) = &mut self.preds[i];
        let whole = positions.len();
        // An evaluation error does not rule the cell out.
        let mut eval_at = |expr: &CExpr| {
            parts.value(&Ctx { model, cube, compiled, dims, coords: key, leaf: false, totals: None }, expr, whole)
                != Some(0.0)
        };
        match seen {
            PredSeen::One(by) => match by.get_mut(key[positions[0]] as usize) {
                Some(slot) => {
                    if *slot == 0 {
                        *slot = if eval_at(expr) { 1 } else { 2 };
                    }
                    *slot == 1
                }
                None => eval_at(expr),
            },
            PredSeen::Packed(by) => {
                let at = positions.iter().fold(0u128, |t, q| (t << 32) | u128::from(key[*q]));
                *by.entry(at).or_insert_with(|| eval_at(expr))
            }
            PredSeen::Several(by) => {
                let at: Box<[ElementId]> = positions.iter().map(|q| key[*q]).collect();
                *by.entry(at).or_insert_with(|| eval_at(expr))
            }
        }
    }
}

/// Whether a condition reads cells where cells may be another node's: it
/// is then not asked (it holds anywhere), as the cells of such a cube are
/// not listed.
pub(in crate::rules) fn unseen(reads_cells: bool) -> bool {
    reads_cells && routed(|r| r.is_some())
}

/// Combinations of elements a predicate is asked for before anything is
/// listed (see `narrow_by_preds`).
pub(in crate::rules) const NARROW_COMBOS: u128 = 256;

/// What dimension predicates leave of a region.
pub(in crate::rules) enum Narrowed {
    Same,
    /// No cell of the region passes.
    Empty,
    To(Region),
}

/// The region without the elements dimension predicates rule out, for the
/// predicates whose positions hold few elements in it. (A forecast taking
/// the actuals of its closed months, `IF(the year is the forecast's & the
/// month is closed, DB(.., 'Actual', ..), STET)`, listed a year's 300,000
/// actual cells to find, for each year that is not the forecast's, that
/// the condition holds in none of its 12 months: 0.2 s per year and
/// measure.)
pub(in crate::rules) fn narrow_by_preds(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    preds: &[Support],
    region: &Region,
) -> Narrowed {
    let mut out: Option<Region> = None;
    for p in preds {
        let Support::Pred { positions, expr, cells } = p else { continue };
        if unseen(*cells) {
            continue;
        }
        let cur = out.as_ref().unwrap_or(region);
        let sets: Option<Vec<Vec<ElementId>>> =
            positions.iter().map(|q| cur[*q].as_ref().map(|s| s.iter().copied().collect())).collect();
        let Some(sets) = sets else { continue };
        let combos = sets.iter().fold(1u128, |a, s| a.saturating_mul(s.len() as u128));
        if combos == 0 || combos > NARROW_COMBOS {
            continue;
        }
        stats::bump(|s| s.pred_evals += combos as u64);
        let mut kept: Vec<FxHashSet<ElementId>> = vec![FxHashSet::default(); positions.len()];
        let mut passed = false;
        let mut coords: Vec<ElementId> = vec![0; dims.len()];
        let mut idx = vec![0usize; positions.len()];
        'combos: loop {
            for (n, q) in positions.iter().enumerate() {
                coords[*q] = sets[n][idx[n]];
            }
            // (An evaluation error does not rule the cells out.)
            if !eval(&Ctx { model, cube, compiled, dims, coords: &coords, leaf: false, totals: None }, expr)
                .is_ok_and(|v| v.num() == 0.0)
            {
                passed = true;
                for (n, q) in positions.iter().enumerate() {
                    kept[n].insert(coords[*q]);
                }
            }
            for d in 0..idx.len() {
                idx[d] += 1;
                if idx[d] < sets[d].len() {
                    continue 'combos;
                }
                idx[d] = 0;
            }
            break;
        }
        if !passed {
            return Narrowed::Empty;
        }
        if kept.iter().zip(&sets).any(|(k, s)| k.len() < s.len()) {
            let mut r = cur.clone();
            for (q, k) in positions.iter().zip(kept) {
                r[*q] = Some(Arc::new(k));
            }
            out = Some(r);
        }
    }
    out.map_or(Narrowed::Same, Narrowed::To)
}

/// Dimension predicates applied while keys are listed (see `expand`): a
/// predicate reading one listed position and positions the source keys
/// fix (`ATTRS('Cost Center', !Cost Center, 'Entity') @= !Entity` with the
/// cost center from the source) narrows that position's elements per
/// source, once per combination of the fixed elements; a predicate reading
/// only fixed positions passes or drops a source key whole; the others are
/// tested per listed key. (Listed first and filtered after, a payroll
/// rule's 46,000 cells became 5.9M, one per entity, at every read.)
pub(in crate::rules) struct KeyFilter<'a> {
    pub(in crate::rules) holds: Option<PredsHold<'a>>,
    /// Elements of a listed position allowed by a predicate, by predicate,
    /// listed position and the elements of its fixed positions (packed).
    pub(in crate::rules) narrowed: FxHashMap<(usize, usize, u128), Arc<Vec<ElementId>>>,
    /// Most keys a listing may make before it gives up (unbounded): an
    /// intersection tries its parts this way first, so a part that would
    /// list millions is not listed while another lists a few.
    pub(in crate::rules) cap: usize,
    /// Under the cap, sources of stored cells are counted before they are
    /// listed (parts tried after the first: see `stored_exceed`).
    pub(in crate::rules) probe: bool,
    /// What a listing that gave up under the cap would have made, where
    /// that was known without making it: the number of keys, and whether
    /// it is at least that (`true`) or at most that (`false`). An
    /// intersection none of whose parts stays under the cap lists the one
    /// surely smallest first, and does not list a part surely larger than
    /// what it has.
    pub(in crate::rules) over: Option<(usize, bool)>,
}

impl<'a> KeyFilter<'a> {
    pub(in crate::rules) fn new(holds: Option<PredsHold<'a>>, cap: usize) -> Self {
        KeyFilter { holds, narrowed: FxHashMap::default(), cap, probe: false, over: None }
    }
}

/// Cells of a region where dimension predicates hold: single-position
/// predicates restrict their dimension, the others are evaluated over the
/// combinations of their positions; the remaining positions range over the
/// region. `None` when that is too large to list.
pub(in crate::rules) fn pred_keys(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    preds: &[Support],
    region: &Region,
) -> Result<Option<KeySet>> {
    let t = std::time::Instant::now();
    let r = pred_keys_inner(model, cube, compiled, dims, preds, region);
    stats::bump(|s| s.ns_pred += t.elapsed().as_nanos() as u64);
    r
}

/// What the parts of a dimension predicate gave, by node and the elements
/// of the positions each reads: a predicate over several positions is
/// asked for every combination of their elements, its parts over fewer of
/// them once per combination of theirs. (Whether an employee is active in
/// a month, a hire date against the month's last day, put the month's date
/// together from text for each of 150,000 employee months: 84 dates.)
#[derive(Default)]
pub(in crate::rules) struct PredParts {
    /// The positions a node reads (`None`: none, or more than four).
    pub(in crate::rules) positions: FxHashMap<usize, Option<Box<[usize]>>>,
    pub(in crate::rules) values: FxHashMap<(usize, u128), f64>,
}

impl PredParts {
    /// The predicate's value as a number, as `eval` gives it (logic and
    /// comparisons of numbers taken apart here, the rest evaluated there);
    /// `None` on an evaluation error.
    pub(in crate::rules) fn value(&mut self, ctx: &Ctx<'_>, e: &CExpr, whole: usize) -> Option<f64> {
        if matches!(e, CExpr::Bin(..) | CExpr::Call(..)) {
            return crate::with_stack(|| self.value_node(ctx, e, whole));
        }
        self.value_node(ctx, e, whole)
    }

    pub(in crate::rules) fn value_node(&mut self, ctx: &Ctx<'_>, e: &CExpr, whole: usize) -> Option<f64> {
        let truth = |b: bool| f64::from(u8::from(b));
        Some(match e {
            CExpr::Num(n) => *n,
            CExpr::Call(f, args) if f == "IF" && args.len() == 3 => {
                let branch = if self.value(ctx, &args[0], whole)? != 0.0 { &args[1] } else { &args[2] };
                self.value(ctx, branch, whole)?
            }
            CExpr::Not(x) => truth(self.value(ctx, x, whole)? == 0.0),
            CExpr::Bin(Op::And, a, b) => truth(self.value(ctx, a, whole)? != 0.0 && self.value(ctx, b, whole)? != 0.0),
            CExpr::Bin(Op::Or, a, b) => truth(self.value(ctx, a, whole)? != 0.0 || self.value(ctx, b, whole)? != 0.0),
            CExpr::Bin(op @ (Op::Eq | Op::Ne | Op::Lt | Op::Gt | Op::Le | Op::Ge), a, b) => {
                let (l, r) = (self.value(ctx, a, whole)?, self.value(ctx, b, whole)?);
                truth(match op {
                    Op::Eq => l == r,
                    Op::Ne => l != r,
                    Op::Lt => l < r,
                    Op::Gt => l > r,
                    Op::Le => l <= r,
                    _ => l >= r,
                })
            }
            _ => {
                let node = std::ptr::from_ref(e) as usize;
                let positions = self.positions.entry(node).or_insert_with(|| {
                    let mut positions = Vec::new();
                    let known = dim_only(e, &mut positions);
                    positions.sort_unstable();
                    positions.dedup();
                    // (A part over every position of the predicate is asked
                    // once per combination anyway.)
                    (known && !positions.is_empty() && positions.len() <= 4 && positions.len() < whole)
                        .then(|| positions.into_boxed_slice())
                });
                let Some(at) = positions
                    .as_ref()
                    .map(|ps| (node, ps.iter().fold(0u128, |t, p| (t << 32) | u128::from(ctx.coords[*p]))))
                else {
                    return eval(ctx, e).ok().map(|v| v.num());
                };
                if let Some(v) = self.values.get(&at) {
                    return Some(*v);
                }
                let v = eval(ctx, e).ok()?.num();
                if self.values.len() < ELEMENT_VALUES {
                    self.values.insert(at, v);
                }
                v
            }
        })
    }
}

pub(in crate::rules) fn pred_keys_inner(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    preds: &[Support],
    region: &Region,
) -> Result<Option<KeySet>> {
    let arity = dims.len();
    let sets: Vec<Option<Vec<ElementId>>> =
        region.iter().map(|r| r.as_ref().map(|s| s.iter().copied().collect())).collect();
    // Partial assignments over the positions constrained so far, one after
    // the other in one buffer, `arity` ids each. (A vector per assignment,
    // copied per position it was extended by, took half the time of a
    // payroll condition asked for 151,200 employee months.)
    let mut bound: Vec<usize> = Vec::new();
    let mut partials: Vec<ElementId> = vec![0; arity];
    // Every combination of the elements of `positions` over one assignment,
    // in turn, written into `at`.
    fn combinations(
        at: &mut [ElementId],
        positions: &[usize],
        sets: &[Option<Vec<ElementId>>],
        mut f: impl FnMut(&[ElementId]),
    ) {
        if positions.iter().any(|q| sets[*q].as_ref().is_none_or(Vec::is_empty)) {
            return;
        }
        let mut idx = vec![0usize; positions.len()];
        for (q, _) in positions.iter().zip(&idx) {
            at[*q] = sets[*q].as_ref().expect("checked")[0];
        }
        'combos: loop {
            f(at);
            for (n, q) in positions.iter().enumerate() {
                let opts = sets[*q].as_ref().expect("checked");
                idx[n] += 1;
                if idx[n] < opts.len() {
                    at[*q] = opts[idx[n]];
                    continue 'combos;
                }
                idx[n] = 0;
                at[*q] = opts[0];
            }
            break;
        }
    }
    for p in preds {
        let Support::Pred { positions, expr, cells } = p else { continue };
        if positions.iter().any(|q| sets[*q].is_none()) || unseen(*cells) {
            return Ok(None);
        }
        let new: Vec<usize> = positions.iter().copied().filter(|q| !bound.contains(q)).collect();
        let count = partials.len() / arity.max(1);
        let combos =
            new.iter().fold(count as u128, |a, q| a.saturating_mul(sets[*q].as_ref().map_or(0, Vec::len) as u128));
        if combos > PRED_LIMIT {
            return Ok(None);
        }
        stats::bump(|s| s.pred_evals += combos as u64);
        let mut next: Vec<ElementId> = Vec::new();
        let mut parts = PredParts::default();
        let mut at = vec![0; arity];
        for base in partials.chunks_exact(arity.max(1)) {
            at.copy_from_slice(base);
            combinations(&mut at, &new, &sets, |cand| {
                let ctx = Ctx { model, cube, compiled, dims, coords: cand, leaf: false, totals: None };
                // (An evaluation error does not rule the cell out.)
                if parts.value(&ctx, expr, positions.len()) != Some(0.0) {
                    next.extend_from_slice(cand);
                }
            });
        }
        bound.extend(new);
        partials = next;
        if partials.is_empty() {
            return Ok(Some(KeySet::empty(arity)));
        }
    }
    // Remaining positions range over the region.
    let free: Vec<usize> = (0..arity).filter(|q| !bound.contains(q)).collect();
    let count = partials.len() / arity.max(1);
    let total = free
        .iter()
        .fold(count as u128, |a, q| a.saturating_mul(sets[*q].as_ref().map_or(u128::MAX, |s| s.len() as u128)));
    if total > DENSE_LIMIT {
        return Ok(None);
    }
    for q in &free {
        if sets[*q].is_none() {
            return Ok(None);
        }
    }
    // One position bound at most (a predicate over one dimension): every
    // combination of what is left of each position, listed in key order
    // (the first position fastest), nothing allocated per cell. (A vector
    // per cell and a sort took 141 ms for 2M cells.)
    if bound.len() <= 1 {
        let mut lists: Vec<Vec<ElementId>> = sets.iter().map(|s| s.clone().unwrap_or_default()).collect();
        for q in &bound {
            lists[*q] = partials.chunks_exact(arity.max(1)).map(|c| c[*q]).collect();
        }
        for l in &mut lists {
            l.sort_unstable();
            l.dedup();
        }
        let cells = lists.iter().map(Vec::len).product::<usize>();
        let mut flat: Vec<ElementId> = Vec::with_capacity(cells * arity);
        if cells > 0 && arity > 0 {
            let mut at = vec![0usize; arity];
            let mut cur: Vec<ElementId> = lists.iter().map(|l| l[0]).collect();
            let n0 = lists[0].len();
            if arity == 3 {
                let (l0, l1, l2) = (&lists[0], &lists[1], &lists[2]);
                for &e2 in l2 {
                    for &e1 in l1 {
                        for &e0 in l0 {
                            flat.extend_from_slice(&[e0, e1, e2]);
                        }
                    }
                }
            } else {
                loop {
                    for &e0 in &lists[0] {
                        cur[0] = e0;
                        flat.extend_from_slice(&cur);
                    }
                    let mut d = 1;
                    while d < arity {
                        at[d] += 1;
                        if at[d] < lists[d].len() {
                            cur[d] = lists[d][at[d]];
                            break;
                        }
                        at[d] = 0;
                        cur[d] = lists[d][0];
                        d += 1;
                    }
                    if d == arity {
                        break;
                    }
                    let _ = n0;
                }
            }
        }
        let out = KeySet::from_sorted_flat(arity, flat);
        stats::bump(|s| s.dense_cells += out.len() as u64);
        return Ok(Some(out));
    }
    let mut flat: Vec<ElementId> = Vec::with_capacity(total as usize * arity);
    let mut at = vec![0; arity];
    for base in partials.chunks_exact(arity.max(1)) {
        at.copy_from_slice(base);
        combinations(&mut at, &free, &sets, |cand| flat.extend_from_slice(cand));
    }
    let out = KeySet::from_flat(arity, flat);
    stats::bump(|s| s.dense_cells += out.len() as u64);
    Ok(Some(out))
}
