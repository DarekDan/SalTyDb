//! Which cubes a cube's rules read, and the stamps by which what is kept
//! about a cube is known to be current.

use super::*;

/// Marks keys that fall back to the model generation (never equal to a
/// structure stamp in practice).
pub(super) const GENERATION_DOMAIN: u64 = 0xA5A5_0000_0000_0000;

/// What the rules of a cube lead to: every cube read through `DB`,
/// directly or through those cubes' rules, and every dimension their
/// functions name (`None`: a dimension name is computed).
pub(super) struct Reach {
    pub(super) cubes: Vec<String>,
    /// Whether the rules of the cube or of one of these hold a condition
    /// that reads cells (see `Compiled::cell_conditions`).
    pub(super) cell_conditions: bool,
    /// Whether the rules of the cube or of one of these read the clock
    /// (see `Compiled::clock`).
    pub(super) clock: bool,
    pub(super) dims: Option<Vec<String>>,
}

/// A model, cube and rules: what `REACH` and `STRUCTURES` are kept by.
pub(super) type RulesKey = (u64, usize, u64);

thread_local! {
    /// What rules lead to, per model generation (`None`: a cube name is
    /// computed, so any cube may be read).
    pub(super) static REACH: std::cell::RefCell<FxHashMap<RulesKey, Option<Arc<Reach>>>> = std::cell::RefCell::new(FxHashMap::default());
    /// `rules_structure` per model generation.
    pub(super) static STRUCTURES: std::cell::RefCell<FxHashMap<RulesKey, u64>> = std::cell::RefCell::new(FxHashMap::default());
    /// Whether rules of the model may read the clock, for rules that may
    /// read any cube (see `any_clock`), per model generation.
    static ANY_CLOCK: std::cell::RefCell<FxHashMap<RulesKey, bool>> = std::cell::RefCell::new(FxHashMap::default());
}

/// Entries kept in `REACH` and `STRUCTURES` (older generations pile up).
pub(super) const REACH_ENTRIES: usize = 4096;

pub(super) fn rules_key(model: &Model, cube: &Cube) -> RulesKey {
    (model.generation, cube.instance() as usize, model.cube_rules(cube).map_or(0, |r| r.id))
}

/// The cubes and dimensions the values of a cube's rules depend on, through
/// the rules of every cube they read (`None`: any cube).
/// The leaf cells of a region that rules can make non-zero (stored cells
/// included), flat, for a cube whose rules only calculate numeric leaves;
/// `None` when the rules also calculate consolidations or strings, or the
/// cells cannot be listed (an unbounded statement).
pub(crate) fn nonzero_leaves(
    model: &Model,
    cube: &Cube,
    region: &[FxHashSet<ElementId>],
    members: &[FxHashSet<ElementId>],
) -> Result<Option<ListedCells>> {
    let Some(compiled) = model.compiled_rules(cube) else { return Ok(None) };
    let Ok(c) = compiled.as_ref().as_ref() else { return Ok(None) };
    let dims = model.cube_dimensions(cube)?;
    // Only statements that can give a cell asked about matter: those whose
    // area meets, at every position it names, the members asked for or the
    // leaves under them (an area naming a consolidation is taken to meet:
    // it may lie above them). Rules for other measures (a text flag, the
    // prices of totals) do not stop the cells of this one being listed:
    // they did, and 8.4M customer-product tuples of a sales measure were
    // each consolidated, 10 s and 3.5 GB.
    let meets = |s: &CStmt| {
        s.area.iter().all(|(p, ids)| {
            ids.iter().any(|i| {
                region.get(*p).is_none_or(|r| r.contains(i))
                    || members.get(*p).is_some_and(|m| m.contains(i))
                    || dims[*p].element_type(*i) == ElementType::Consolidated
            })
        })
    };
    // Text rules whose cells can be listed add them (a flag that is empty
    // where there are no units: the units' cells); others stop the listing.
    // Statements for totals built from cells of this cube alone (a margin
    // over net sales) are non-zero at a total only where a cell they read
    // is: their candidates are those cells' (read where no statement for
    // totals gives them), put at the statement's elements.
    let mut texts = Vec::new();
    let mut totals: Vec<(&CStmt, Vec<Vec<(usize, ElementId)>>)> = Vec::new();
    for s in c.statements.iter().filter(|s| meets(s)) {
        match s.qualifier {
            Qualifier::Leaf => {}
            Qualifier::Str if !matches!(s.support, Support::All) => texts.push(s),
            Qualifier::Str => return Ok(None),
            _ => {
                let mut refs = Vec::new();
                if !cells_only(&s.expr, &mut refs) || refs.is_empty() {
                    return Ok(None);
                }
                totals.push((s, refs));
            }
        }
    }
    // (A cell read must itself be a plain sum at totals.)
    for (_, refs) in &totals {
        for r in refs {
            let gives_totals = c.statements.iter().any(|s| {
                !matches!(s.qualifier, Qualifier::Leaf | Qualifier::Str)
                    && r.iter()
                        .all(|(p, id)| s.area.iter().find(|(q, _)| q == p).is_none_or(|(_, ids)| ids.contains(id)))
            });
            if gives_totals {
                return Ok(None);
            }
        }
    }
    let region: Region = region.iter().map(|s| Some(Arc::new(s.clone()))).collect();
    let Some(keys) = nonzero_keys(model, cube, Some(c), &dims, &region, 0, false)? else { return Ok(None) };
    if !keys.boxes().is_empty() {
        return Ok(None);
    }
    if texts.is_empty() && totals.is_empty() {
        // (The set as it is: walked where it is held, not copied flat
        // first, 4 bytes a position a cell.)
        return Ok(Some(ListedCells { leaves: Vec::new(), set: Some(keys), own: Vec::new() }));
    }
    let arity = dims.len();
    let mut more = Vec::new();
    // Text is of its own cell, at a total too: the cells of the members
    // asked for that the statements can give text at, beside the leaves
    // under them (text that depends on numbers is at a total where it may
    // be at a leaf).
    let wider: Region = region
        .iter()
        .zip(members)
        .map(|(r, m)| r.as_ref().map(|r| Arc::new(r.iter().chain(m).copied().collect::<FxHashSet<_>>())))
        .collect();
    let mut own: Vec<ElementId> = Vec::new();
    for s in texts {
        match support_keys(model, cube, c, &dims, &s.support, &region, 0)? {
            Some(k) if k.boxes().is_empty() => more.push(k),
            _ => return Ok(None),
        }
        match support_keys(model, cube, c, &dims, &s.support, &wider, 0)? {
            Some(k) if k.boxes().is_empty() => own.extend_from_slice(&k.flat()),
            _ => return Ok(None),
        }
    }
    let mut placed: Vec<ElementId> = Vec::new();
    for (s, refs) in &totals {
        for r in refs {
            let mut at = region.clone();
            for (p, id) in r {
                at[*p] = Some(Arc::new(leaves_of(&dims[*p], *id)));
            }
            let Some(k) = nonzero_keys(model, cube, Some(c), &dims, &at, 0, false)? else { return Ok(None) };
            if !k.boxes().is_empty() {
                return Ok(None);
            }
            // The statement's elements at the positions the reference names.
            let targets: Vec<(usize, Vec<ElementId>)> = r
                .iter()
                .map(|(p, _)| {
                    let within =
                        region[*p].as_ref().map_or_else(Vec::new, |set| set.iter().copied().collect::<Vec<_>>());
                    let ids = match s.area.iter().find(|(q, _)| q == p) {
                        Some((_, ids)) => within.into_iter().filter(|e| ids.contains(e)).collect(),
                        None => within,
                    };
                    (*p, ids)
                })
                .collect();
            for key in k.iter() {
                let mut combos: Vec<Vec<ElementId>> = vec![key.to_vec()];
                for (p, ids) in &targets {
                    combos = combos
                        .into_iter()
                        .flat_map(|base| {
                            ids.iter().map(move |e| {
                                let mut x = base.clone();
                                x[*p] = *e;
                                x
                            })
                        })
                        .collect();
                }
                for x in combos {
                    placed.extend_from_slice(&x);
                }
                if placed.len() > EXPAND_LIMIT * arity {
                    return Ok(None);
                }
            }
        }
    }
    let listed = keys.flat();
    let more: Vec<_> = more.iter().map(KeySet::flat).collect();
    let mut seen: FxHashSet<&[ElementId]> = listed.chunks_exact(arity.max(1)).collect();
    let mut out: Vec<ElementId> = listed.to_vec();
    for key in more.iter().flat_map(|k| k.chunks_exact(arity.max(1))).chain(placed.chunks_exact(arity.max(1))) {
        if seen.insert(key) {
            out.extend_from_slice(key);
        }
    }
    Ok(Some(ListedCells { leaves: out, set: None, own }))
}

/// What `nonzero_leaves` lists.
pub(crate) struct ListedCells {
    /// Cells that count for every member they are under, flat.
    pub(crate) leaves: Vec<ElementId>,
    /// Or, where the listing is one key set, the set (`leaves` is empty).
    pub(crate) set: Option<Arc<KeySet>>,
    /// Cells of text, which count for their own members.
    pub(crate) own: Vec<ElementId>,
}

/// The leaf cells of a region that can hold a value through the cube's
/// rules or as stored numbers, given to `each` in blocks (flat, a cell
/// may come twice): the stored numbers and what the statements for leaves
/// can give, numbers and strings. Stored strings are not listed. For a
/// process's view extract: unlike `nonzero_leaves`, statements for totals
/// do not matter, and a statement whose cells cannot be told from the
/// data (a constant) has its area in the region listed whole while that
/// stays small. `false`, with nothing given, when the cells cannot be
/// listed.
pub fn nonempty_leaves(
    model: &Model,
    cube: &Cube,
    region: &[FxHashSet<ElementId>],
    each: &mut dyn FnMut(&[ElementId]) -> Result<()>,
) -> Result<bool> {
    /// Cells of dense areas listed at most.
    const DENSE_CELLS: u128 = 20_000_000;
    let Some(compiled) = model.compiled_rules(cube) else { return Ok(false) };
    let Ok(c) = compiled.as_ref().as_ref() else { return Ok(false) };
    let dims = model.cube_dimensions(cube)?;
    let region: Region = region.iter().map(|s| Some(Arc::new(s.clone()))).collect();
    let Some(keys) = nonzero_keys(model, cube, Some(c), &dims, &region, 0, true)? else { return Ok(false) };
    if keys.boxes().iter().fold(0u128, |a, b| a.saturating_add(b.cells())) > DENSE_CELLS {
        return Ok(false);
    }
    // Strings rules give: where the cells their statements read hold values.
    let mut texts = Vec::new();
    for s in c.statements.iter().filter(|s| matches!(s.qualifier, Qualifier::Str)) {
        let mut sub = region.clone();
        let mut outside = false;
        for (p, ids) in &s.area {
            let allowed: FxHashSet<ElementId> = match &region[*p] {
                Some(r) => ids.iter().copied().filter(|i| r.contains(i)).collect(),
                None => ids.iter().copied().collect(),
            };
            outside |= allowed.is_empty();
            sub[*p] = Some(Arc::new(allowed));
        }
        if outside {
            continue;
        }
        match support_keys(model, cube, c, &dims, &s.support, &sub, 0)? {
            Some(k) => texts.push(k),
            None => {
                let k = enumerate(&sub, s.line)?;
                if k.boxes().iter().fold(0u128, |a, b| a.saturating_add(b.cells())) > DENSE_CELLS {
                    return Ok(false);
                }
                texts.push(k);
            }
        }
    }
    for k in std::iter::once(&*keys).chain(&texts) {
        if !k.flat().is_empty() {
            each(&k.flat())?;
        }
        for (i, b) in k.boxes().iter().enumerate() {
            b.for_each_block(&k.boxes()[..i], 1 << 16, |cells| each(&cells.flat()))?;
        }
    }
    Ok(true)
}

/// Whether an expression is non-zero only where a cell of the same cube it
/// reads is (sums, differences and negations of such, products and
/// quotients with them on one side), collecting those references.
pub(super) fn cells_only(e: &CExpr, refs: &mut Vec<Vec<(usize, ElementId)>>) -> bool {
    match e {
        CExpr::Cell(subst, _) if !subst.is_empty() => {
            refs.push(subst.clone());
            true
        }
        CExpr::Num(n) => *n == 0.0,
        CExpr::Neg(x) => cells_only(x, refs),
        CExpr::Bin(Op::Add | Op::Sub, a, b) => cells_only(a, refs) && cells_only(b, refs),
        CExpr::Bin(Op::Mul, a, b) => {
            let mut positions = Vec::new();
            if dim_only(a, &mut positions) || matches!(**a, CExpr::Num(_)) {
                cells_only(b, refs)
            } else if dim_only(b, &mut positions) || matches!(**b, CExpr::Num(_)) {
                cells_only(a, refs)
            } else {
                cells_only(a, refs) && cells_only(b, refs)
            }
        }
        // (A quotient is non-zero where its numerator is; an error over 0.)
        CExpr::Bin(Op::Div | Op::SafeDiv, a, _) => cells_only(a, refs),
        _ => false,
    }
}

/// What the rule engine keeps between queries, roughly (diagnostics).
pub fn cache_report(model: &Model) -> String {
    let (nz, nz_n) = {
        let cache = NZ_CACHE.read();
        (cache.bytes(), cache.len())
    };
    let st: usize = STATEMENT_SETS.read().bytes();
    let mut out = format!(
        "nonzero sets {nz_n}: {} MB; statement sets: {} MB; consolidated figures: {}",
        nz >> 20,
        st >> 20,
        CONSOLIDATED_KEPT.sum(|m| m.len())
    );
    for cube in model.cubes() {
        let kept = cube.with_kernel_cells(|slot| {
            slot.as_ref()
                .and_then(|c| c.downcast_ref::<Arc<KeptCells>>())
                .map_or(0, |k| k.len.load(std::sync::atomic::Ordering::Relaxed))
        });
        let (leaves, values, _) = cube.slice_cache().lock().held();
        let totals = cube.rule_cache_len();
        let rule_leaves = super::kept_leaves(cube);
        if kept + leaves + values + totals + rule_leaves > 0 {
            out.push_str(&format!(
                "; {}: kernel cells {kept}, slice leaves {leaves}, slice totals {values}, rule totals {totals}, rule leaves {rule_leaves}",
                cube.name()
            ));
        }
    }
    out
}

/// The cubes a cube's rules read directly (`DB()`), when their names are
/// literal; `None` for a cube without compiling rules or with computed
/// cube names.
pub fn direct_dependencies(model: &Model, cube: &Cube) -> Option<Vec<String>> {
    let compiled = model.compiled_rules(cube)?;
    compiled.as_ref().as_ref().ok()?.deps.clone()
}

pub(super) fn reach(model: &Model, cube: &Cube, compiled: &Compiled) -> Option<Arc<Reach>> {
    let key = rules_key(model, cube);
    if let Some(hit) = REACH.with(|m| m.borrow().get(&key).cloned()) {
        return hit;
    }
    let found = (|| {
        let mut cubes: Vec<String> = Vec::new();
        let mut cell_conditions = compiled.cell_conditions;
        let mut clock = compiled.clock;
        let mut dims: Option<Vec<String>> = compiled.dims_read.clone();
        let mut todo: Vec<String> = compiled.deps.clone()?;
        let mut seen: FxHashSet<NameKey> = FxHashSet::default();
        seen.insert(NameKey::new(cube.name()));
        // Attributes read are cells of their cube where rules give them.
        let attributes = |of: &Option<Vec<String>>, todo: &mut Vec<String>| -> Option<()> {
            if !model.has_attribute_rules() {
                return Some(());
            }
            let ruled = |d: &&Arc<Dimension>| model.rules_of_attribute(d, None).is_some();
            let dims = of.as_ref()?.iter().filter_map(|d| model.dimension(d).ok()).filter(ruled);
            todo.extend(dims.map(|d| format!("{}{}", crate::cube::ATTRIBUTES_PREFIX, d.name())));
            Some(())
        };
        attributes(&compiled.dims_read, &mut todo)?;
        while let Some(name) = todo.pop() {
            if !seen.insert(NameKey::new(&name)) {
                continue;
            }
            // Rules that do not compile are inactive: the cube reads as stored.
            let rules = model.cube(&name).ok().and_then(|c| model.cube_rules(c).map(|r| r.any_compiled(model, c)));
            if let Some(Ok(other)) = rules.as_deref() {
                todo.extend(other.deps.clone()?);
                cell_conditions |= other.cell_conditions;
                clock |= other.clock;
                attributes(&other.dims_read, &mut todo)?;
                dims = match (dims, &other.dims_read) {
                    (Some(mut d), Some(more)) => {
                        d.extend(more.iter().cloned());
                        Some(d)
                    }
                    _ => None,
                };
            }
            cubes.push(name);
        }
        Some(Arc::new(Reach { cubes, cell_conditions, clock, dims }))
    })();
    REACH.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() >= REACH_ENTRIES {
            m.clear();
        }
        m.insert(key, found.clone());
    });
    found
}

/// Changes whenever the structure rules results depend on changes: the
/// dimensions of the cube and of the cubes its rules lead to, the
/// dimensions those rules name, and the rules of those cubes. Falls back to
/// the model generation when rules compute cube or dimension names.
pub(super) fn rules_structure(model: &Model, cube: &Cube, compiled: &Compiled) -> u64 {
    let key = rules_key(model, cube);
    if let Some(hit) = STRUCTURES.with(|m| m.borrow().get(&key).copied()) {
        return hit;
    }
    let structure = (|| {
        let reach = reach(model, cube, compiled)?;
        let dims_read = reach.dims.as_ref()?;
        let mut parts: Vec<u64> = Vec::new();
        let cube_part = |c: &Cube, parts: &mut Vec<u64>| -> bool {
            let Ok(dims) = model.cube_dims(c) else { return false };
            parts.push(crate::model::structure_stamp(&dims));
            parts.push(model.cube_rules(c).map_or(0, |r| r.id));
            true
        };
        if !cube_part(cube, &mut parts) {
            return None;
        }
        for d in &reach.cubes {
            match model.cube(d) {
                Ok(c) => {
                    cube_part(c, &mut parts);
                }
                Err(_) => parts.push(u64::MAX),
            }
        }
        for d in dims_read {
            parts.push(model.dimension(d).map_or(u64::MAX, |d| d.version()));
        }
        Some(parts.iter().fold(0x7a11_57c0_u64, |acc, x| acc.wrapping_mul(1_000_003).wrapping_add(*x)))
    })()
    .unwrap_or(model.generation ^ GENERATION_DOMAIN);
    STRUCTURES.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() >= REACH_ENTRIES {
            m.clear();
        }
        m.insert(key, structure);
    });
    structure
}

/// The data versions this thread reads of the cubes a cube's rules lead to
/// (a snapshot's, possibly older): every cube of the model when the rules
/// compute cube names.
pub(super) fn dependency_versions(model: &Model, cube: &Cube, compiled: &Compiled) -> Vec<u64> {
    match reach(model, cube, compiled) {
        Some(reach) => reach.cubes.iter().map(|d| model.cube(d).map_or(MISSING_CUBE, |c| c.read_version())).collect(),
        None => model.cubes().map(|c| c.read_version()).collect(),
    }
}

/// The version of a cube the rules read that is not there: never one a cube
/// has, and below those of private versions (a transaction's, a sandbox's),
/// which what is kept to be brought up to date is never kept by. (It was
/// `u64::MAX`, among those: rules naming a missing cube kept no total of
/// their cube, and every one was worked out again after a write.)
const MISSING_CUBE: u64 = crate::cube::PRIVATE_VERSIONS_FROM - 1;

/// Whether rules that may read any cube (a cube name worked out) may read
/// the clock: whether any rules of the model may, by their text: a
/// function of the clock called anywhere in it, in a comment or a quoted
/// name too. (By the text, not compiled: rules of every cube were compiled
/// for it otherwise.)
fn any_clock(model: &Model, cube: &Cube) -> bool {
    let key = rules_key(model, cube);
    if let Some(hit) = ANY_CLOCK.with(|m| m.borrow().get(&key).copied()) {
        return hit;
    }
    let found = model.rules.values().any(|r| names_the_clock(&r.text));
    ANY_CLOCK.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() >= REACH_ENTRIES {
            m.clear();
        }
        m.insert(key, found);
    });
    found
}

/// Whether a text calls `NOW`, `TODAY` or `TIME` (in any case, a word
/// of its own followed by `(`) anywhere.
fn names_the_clock(text: &str) -> bool {
    let b = text.as_bytes();
    let part = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    for word in [&b"NOW"[..], b"TODAY", b"TIME"] {
        let mut at = 0;
        while at + word.len() <= b.len() {
            let found = b[at..at + word.len()].eq_ignore_ascii_case(word)
                && (at == 0 || !part(b[at - 1]))
                && b[at + word.len()..].iter().find(|c| !c.is_ascii_whitespace()) == Some(&b'(');
            if found {
                return true;
            }
            at += 1;
        }
    }
    false
}

/// Changes whenever data the rules can read changes.
pub(super) fn dependency_stamp(model: &Model, cube: &Cube, compiled: &Compiled) -> u64 {
    // Data of cubes led elsewhere can change unseen: do not cache.
    if routed(|r| r.is_some_and(|r| reaches_remote(r, model, cube, compiled))) {
        return UNCACHEABLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    // Nor what the clock gives, which changes with nothing written: every
    // cache of what the rules work out (totals, slices, leaves, the kernels'
    // cells, sets of cells, figures, totals brought up to date) is kept by
    // this stamp and keeps nothing by one of these. (A total of `NOW` came
    // back as it was 50 ms later, until the next write.)
    // (What the rules reach found once for both.)
    let reach = reach(model, cube, compiled);
    if reach.as_ref().map_or_else(|| any_clock(model, cube), |r| r.clock) {
        return UNCACHEABLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    // The versions mixed, each through every bit, and kept below the stamps
    // of data that changes unseen. (They were multiplied up, a factor of a
    // million per cube read: from three cubes on the product ran over and
    // three stamps in four fell among those, so nothing was kept by them.)
    // (And which cubes they are: a cube dropped and made again under the
    // same name, written as often, has the same version, and what was
    // worked out from the first was given for the second.)
    // Each cube is found once and nothing is allocated: this is asked with
    // every cell a rule reads from a cube with rules. (The versions and the
    // cubes' numbers were each listed into a vector, a lookup by name a
    // cube for either.)
    let start = mix_version(0x5174_d0b5, cube.read_version());
    let mixed = match reach {
        Some(reach) => {
            let found = |d: &String| model.cube(d).ok();
            let versions =
                reach.cubes.iter().map(|d| found(d).map_or((MISSING_CUBE, 0), |c| (c.read_version(), c.instance())));
            let mut read: smallvec::SmallVec<[(u64, u64); 16]> = versions.collect();
            let mixed = read.iter().fold(start, |m, (v, _)| mix_version(m, *v));
            read.drain(..).fold(mixed, |m, (_, i)| mix_version(m, i))
        }
        None => {
            let mixed = model.cubes().fold(start, |m, c| mix_version(m, c.read_version()));
            model.cubes().fold(mixed, |m, c| mix_version(m, c.instance()))
        }
    };
    mixed & ((1 << 62) - 1)
}

/// A stamp with one more version taken in: every bit of the version moves
/// every bit of the stamp, in an order-dependent way (the finishing steps
/// of a well-known 64-bit mixer, applied to the version and to the pair).
pub(super) fn mix_version(stamp: u64, version: u64) -> u64 {
    fn avalanche(mut x: u64) -> u64 {
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^ (x >> 31)
    }
    avalanche(stamp.rotate_left(17) ^ avalanche(version.wrapping_add(0x9E37_79B9_7F4A_7C15)))
}

/// Changes whenever whether a rule of `cube` calculates a cell may change
/// with the model's generation unchanged ([`applies`] asked of the same
/// cell): a write to the cube or to a cube its rules lead to (through
/// `DB`, attributes rules give, other cubes' rules), and what the rules
/// read of dimensions. A model change (rules, dimensions, attributes,
/// locks) changes the generation, which the caller compares too. `None`
/// where it cannot be known so: rules that read the clock or compute the
/// name of a cube they read, or read the cubes of other nodes. Rules that
/// do not compile, and a cube without rules: a constant (no rule
/// calculates its cells).
pub(crate) fn applies_stamp(model: &Model, cube: &Cube) -> Option<u64> {
    let compiled = model.compiled_rules(cube);
    let Some(rules) = compiled.as_deref().and_then(|r| r.as_ref().ok()) else { return Some(0) };
    if reach(model, cube, rules)?.clock {
        return None;
    }
    let stamp = dependency_stamp(model, cube, rules);
    cacheable(stamp).then(|| mix_version(rules_structure(model, cube, rules), stamp))
}

#[cfg(test)]
mod tests {
    use super::names_the_clock;

    /// A function of the clock is called in a text, in any case and with
    /// space before its `(`; a name that only begins or ends like one, or
    /// one not called, is not.
    #[test]
    fn calls_of_the_clock_are_found_by_the_text() {
        for text in ["['x'] = N: NOW();", "['x'] = S: today (1);", "['x'] = S: Time\n();", "time()"] {
            assert!(names_the_clock(text), "{text}");
        }
        for text in [
            "['x'] = N: DB('Time', !Time, 'now');",
            "['x'] = N: TIMST(1, 'h');",
            "['x'] = N: XNOW();",
            "['TIME'] = N: 1;",
            "",
        ] {
            assert!(!names_the_clock(text), "{text}");
        }
    }
}
