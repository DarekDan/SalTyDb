//! Which parts of an intersection are listed, and in what order: ranked by
//! what each is estimated to make, tried under a cap first, the choice
//! remembered for the rest of a computation. Every decision is recorded as
//! a [`Step`], so a trace can say why an intersection listed what it did.

use super::*;

/// One decision taken while choosing the parts of an intersection. Parts
/// are named by their position among the intersection's parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::rules) enum Step {
    /// The parts chosen earlier in this computation are used again (bit
    /// `i` of the mask: part `i`).
    Remembered { mask: u64 },
    /// A pass over the ranked parts, listing each under this cap
    /// (`usize::MAX`: none).
    Pass { cap: usize },
    /// No part stayed under the cap and this one surely makes no more
    /// than any other: it is listed first.
    Promoted { part: usize, most: usize },
    /// The part was listed and made this many keys.
    Listed { part: usize, keys: usize },
    /// The part gave up under the cap; it would have made `cells` keys,
    /// at least that many when `at_least`, at most that many otherwise.
    GaveUp { part: usize, cells: usize, at_least: bool },
    /// The part gave up and nothing is known of what it would have made
    /// (or it cannot be bounded).
    Unbounded { part: usize },
    /// A part of this cube's own cells was applied to the keys listed so
    /// far without being listed itself.
    Projected { part: usize, before: usize, after: usize },
    /// The keys listed so far were each looked up in the part's stored
    /// sources, and those where none holds a value dropped.
    LookedUp { part: usize, before: usize, after: usize },
    /// A sample of what was listed lies mostly inside the part: listing it
    /// would narrow little.
    SampledInside { part: usize },
    /// What was listed holds dense boxes, which are not sampled or
    /// narrowed further.
    Boxed { part: usize },
    /// The part surely makes at least as many keys as there are to narrow.
    NotSmaller { part: usize, least: usize, have: usize },
    /// What was listed is small enough, or two parts were intersected.
    Enough { keys: usize, parts: u32 },
    /// The part is past the 64 a choice can name.
    Unnamed { at: usize },
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Step::Remembered { mask } => write!(f, "remembered parts {mask:#b}"),
            Step::Pass { cap: usize::MAX } => write!(f, "pass without a cap"),
            Step::Pass { cap } => write!(f, "pass capped at {cap}"),
            Step::Promoted { part, most } => write!(f, "part {part} first: surely smallest, at most {most}"),
            Step::Listed { part, keys } => write!(f, "part {part} listed {keys} keys"),
            Step::GaveUp { part, cells, at_least: true } => write!(f, "part {part} gave up: at least {cells}"),
            Step::GaveUp { part, cells, at_least: false } => write!(f, "part {part} gave up: at most {cells}"),
            Step::Unbounded { part } => write!(f, "part {part} unbounded"),
            Step::Projected { part, before, after } => write!(f, "part {part} projected: {before} -> {after} keys"),
            Step::LookedUp { part, before, after } => write!(f, "part {part} looked up: {before} -> {after} keys"),
            Step::SampledInside { part } => write!(f, "part {part} skipped: sample inside it"),
            Step::Boxed { part } => write!(f, "part {part} skipped: listed keys hold boxes"),
            Step::NotSmaller { part, least, have } => {
                write!(f, "part {part} skipped: at least {least} against {have}")
            }
            Step::Enough { keys, parts } => write!(f, "enough: {keys} keys from {parts} parts"),
            Step::Unnamed { at } => write!(f, "part {at} past those a choice names"),
        }
    }
}

/// What [`choose_parts`] listed: the keys (`None`: no part bounded), the
/// parts used (bit `i`: part `i`) and the decisions taken.
pub(in crate::rules) struct PartChoice {
    pub(in crate::rules) keys: Option<KeySet>,
    pub(in crate::rules) used: u64,
    pub(in crate::rules) why: Vec<Step>,
}

impl PartChoice {
    /// The decisions, one line.
    pub(in crate::rules) fn explain(&self) -> String {
        self.why.iter().map(|s| s.to_string()).collect::<Vec<_>>().join("; ")
    }
}

/// The parts of an intersection other than its dimension predicates, most
/// selective first.
pub(in crate::rules) fn rank_parts<'p>(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    others: Vec<&'p Support>,
    region: &Region,
) -> Vec<(u128, &'p Support)> {
    // Any one bounded part is a valid superset: materialize the most
    // selective one (fewest free cells) instead of every part.
    let mut ranked: Vec<(u128, &Support)> =
        others.into_iter().map(|p| (estimated_cells(model, cube, compiled, dims, p, region), p)).collect();
    // (Parts that open the region as far as each other go by what
    // each has to list: what a product takes of a material against
    // what is demanded of every product, read for one material,
    // open one cell each; the first lists three products, the
    // second, written first, sixty.)
    ranked.sort_by_cached_key(|(n, p)| (*n, listed_cells(model, dims, p, region)));
    ranked
}

/// Lists the ranked parts of the intersection `support` (whose parts are
/// `parts`) and intersects what they make, as few as will do. `preds` are
/// its dimension predicates, applied as keys are listed (the caller
/// filters the result by them too).
pub(in crate::rules) fn choose_parts(
    model: &Model,
    cube: &Cube,
    compiled: &Compiled,
    dims: &[Arc<Dimension>],
    support: &Support,
    parts: &[Support],
    mut ranked: Vec<(u128, &Support)>,
    preds: &[Support],
    region: &Region,
    depth: u32,
    mut filter: Option<&mut KeyFilter<'_>>,
) -> Result<PartChoice> {
    let mut why = Vec::new();
    // Within one computation (its fixpoint rounds included) the same
    // parts are chosen every time: the rounds' results are
    // accumulated, which needs one consistent choice.
    let choice = (std::ptr::from_ref(support) as usize, region_fingerprint(&region_parts(region)));
    let chosen: Option<u64> = CHOICES.with(|c| c.borrow().get(&choice).copied());
    let index = |p: &Support| parts.iter().position(|q| std::ptr::eq(q, p)).filter(|i| *i < 64);
    let at = |p: &Support| parts.iter().position(|q| std::ptr::eq(q, p)).unwrap_or(usize::MAX);
    if let Some(mask) = chosen {
        why.push(Step::Remembered { mask });
        ranked.retain(|(_, p)| index(p).is_some_and(|i| mask & (1 << i) != 0));
    }
    let mut acc: Option<KeySet> = None;
    let mut used = 0u64;
    // What the parts that gave up under the cap would have made
    // (see `KeyFilter::over`), by part.
    let mut known: FxHashMap<usize, (usize, bool)> = FxHashMap::default();
    // (An enclosing intersection trying its parts limits this one.)
    let outer_cap = filter.as_ref().map_or(usize::MAX, |f| f.cap);
    // The predicates narrow the keys as they are listed.
    let mut own =
        KeyFilter::new((!preds.is_empty()).then(|| PredsHold::new(model, cube, compiled, dims, preds)), outer_cap);
    // First each part is listed only while it stays small, so a part
    // that would list millions of cells is not listed while another
    // lists a few (estimates go by average density: an IT pool read
    // by year and period, spread over every entity and cost center,
    // gave 843,000 cells where the allocation drivers it is
    // multiplied by hold a few thousand); when none stays small,
    // they are listed in full.
    let passes: &[usize] =
        if chosen.is_none() && ranked.len() >= 2 { &[INTERSECT_CAP, usize::MAX] } else { &[usize::MAX] };
    for &cap in passes {
        let cap = cap.min(outer_cap);
        why.push(Step::Pass { cap });
        // No part stayed small: one that surely makes no more than
        // any other is listed first, whatever the estimates said.
        // (Units times a total of a lookup cube by item: the total,
        // estimated at 200 cells, made 4 million, one for every
        // combination of the item's cells; the units held 571,000.)
        if cap == usize::MAX && chosen.is_none() && !known.is_empty() {
            let bound = |p: &Support| index(p).and_then(|i| known.get(&i).copied());
            let best = ranked.iter().enumerate().filter_map(|(n, (_, p))| bound(p).map(|(most, _)| (most, n))).min();
            if let Some((most, best)) = best {
                let sure = ranked
                    .iter()
                    .enumerate()
                    .all(|(n, (_, p))| n == best || matches!(bound(p), Some((least, true)) if least >= most));
                if sure && best != 0 {
                    let first = ranked.remove(best);
                    why.push(Step::Promoted { part: at(first.1), most });
                    ranked.insert(0, first);
                }
            }
        }
        // (The first part tried is listed in full whatever the cap:
        // its listing is kept and serves the pass without one.)
        let mut tried = 0usize;
        for (_, p) in &ranked {
            let probe = cap < usize::MAX && tried > 0;
            // The most selective part is usually enough; when what
            // it gives is large, the next one is listed too and the
            // two intersected.
            if chosen.is_none() && acc.as_ref().is_some_and(|a| a.len() <= INTERSECT_ABOVE || used.count_ones() >= 2) {
                let keys = acc.as_ref().map_or(0, |a| a.len());
                why.push(Step::Enough { keys, parts: used.count_ones() });
                break;
            }
            let Some(i) = index(p) else {
                why.push(Step::Unnamed { at: at(p) });
                if acc.is_some() {
                    break;
                }
                continue;
            };
            if used & (1 << i) != 0 {
                continue;
            }
            // A second part is listed only unless a sample of what
            // the first gave lies mostly inside it too: parts over
            // the same cells (`['Units'] * ['Price']`) would list
            // them twice for nothing. Of many keys, a part that the
            // sample says leaves out an eighth or more is looked up key
            // by key instead (what parts take of every material in
            // every plant and month, 476,000 keys, against what is
            // demanded, a third of them: three times the cells were
            // consolidated).
            let mut look = None;
            if let Some(a) = acc.as_mut() {
                if !a.boxes().is_empty() {
                    why.push(Step::Boxed { part: i });
                    break;
                }
                look = PartLookup::new(model, cube, compiled, dims, p, region);
                if let Some((l, (inside, picks))) = look.as_mut().and_then(|l| l.sample(a).map(|s| (l, s))) {
                    if inside * 2 >= picks {
                        if a.len() > INTERSECT_ABOVE && inside * 8 < picks * 7 {
                            let before = a.len();
                            l.retain(a);
                            why.push(Step::LookedUp { part: i, before, after: a.len() });
                            used |= 1 << i;
                            tried += 1;
                            continue;
                        }
                        why.push(Step::SampledInside { part: i });
                        break;
                    }
                }
            }
            // A part made of this cube's own cells is applied to the
            // keys listed so far without being listed itself.
            if let Some(a) = acc.as_mut() {
                let before = a.len();
                if retain_projected(model, cube, compiled, dims, p, region, depth, a)? {
                    why.push(Step::Projected { part: i, before, after: a.len() });
                    used |= 1 << i;
                    tried += 1;
                    continue;
                }
            }
            // Listing a part that makes at least as many keys as
            // there are to narrow costs more than it can save.
            // (Of many keys, such a part is looked up key by key if it
            // can be.)
            if let (Some(a), Some(&(least, true))) = (acc.as_mut(), known.get(&i)) {
                if least >= a.len() {
                    if let Some(l) = look.as_mut().filter(|_| a.len() > INTERSECT_ABOVE) {
                        let before = a.len();
                        l.retain(a);
                        why.push(Step::LookedUp { part: i, before, after: a.len() });
                        used |= 1 << i;
                        tried += 1;
                        continue;
                    }
                    why.push(Step::NotSmaller { part: i, least, have: a.len() });
                    continue;
                }
            }
            let (keys, over) = if own.holds.is_none() && filter.is_some() {
                // The enclosing predicates narrow these keys too.
                let f = filter.as_deref_mut().expect("filter");
                let saved = (f.cap, f.probe);
                (f.cap, f.probe, f.over) = (cap, probe, None);
                let keys = support_keys_with(model, cube, compiled, dims, p, region, depth, Some(&mut *f));
                (f.cap, f.probe) = saved;
                (keys?, f.over.take())
            } else {
                (own.cap, own.probe, own.over) = (cap, probe, None);
                let keys = support_keys_with(model, cube, compiled, dims, p, region, depth, Some(&mut own))?;
                (keys, own.over.take())
            };
            match (&keys, over) {
                (None, Some(over)) => {
                    why.push(Step::GaveUp { part: i, cells: over.0, at_least: over.1 });
                    known.insert(i, over);
                }
                (None, None) => why.push(Step::Unbounded { part: i }),
                (Some(k), _) => why.push(Step::Listed { part: i, keys: k.len() }),
            }
            tried += 1;
            if let Some(keys) = keys {
                used |= 1 << i;
                acc = Some(match acc {
                    None => keys,
                    Some(a) => match a.intersection(&keys) {
                        Some(both) => both,
                        None => a,
                    },
                });
            }
        }
        if acc.is_some() {
            break;
        }
    }
    if chosen.is_none() && used != 0 && IN_PROGRESS.with(|f| !f.borrow().is_empty()) {
        CHOICES.with(|c| c.borrow_mut().insert(choice, used));
    }
    Ok(PartChoice { keys: acc, used, why })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Op};

    /// `['Value'] = N: ['Units'] * ['Price']` over 130 berths by 131 tides
    /// (17,030 cells of units, more than an intersection keeps without
    /// narrowing), with a price on every `every`-th of them. The steps
    /// `choose_parts` takes for the whole cube.
    fn steps(every: usize) -> Vec<Step> {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("Inter", dir.path());
        c.storage.sync_mode = crate::config::SyncMode::Never;
        let db = Database::open(c).unwrap();
        let add = |d: &str, n: String| Op::AddElement {
            dimension: d.into(),
            hierarchy: String::new(),
            name: n,
            element_type: ElementType::Numeric,
        };
        let mut ops = Vec::new();
        for (d, prefix, n) in [("Berth", "b", 130), ("Tide", "t", 131)] {
            ops.push(Op::CreateDimension { name: d.into() });
            ops.extend((0..n).map(|i| add(d, format!("{prefix}{i}"))));
        }
        ops.push(Op::CreateDimension { name: "Tally".into() });
        ops.extend(["Units", "Price", "Value"].map(|n| add("Tally", n.into())));
        ops.push(Op::CreateCube {
            name: "Wharf".into(),
            dimensions: vec!["Berth".into(), "Tide".into(), "Tally".into()],
        });
        ops.push(Op::SetRules {
            cube: "Wharf".into(),
            rules: Some("SKIPCHECK;\n['Value'] = N: ['Units'] * ['Price'];\n".into()),
        });
        db.execute(ops).unwrap();
        let mut cells = Vec::new();
        {
            let model = db.model();
            let cube = model.cube("Wharf").unwrap();
            for n in 0..130 * 131 {
                let (b, t) = (format!("b{}", n / 131), format!("t{}", n % 131));
                let mut at = |m: &str, v: f64| {
                    let names = [b.as_str(), t.as_str(), m].map(ElementSpec::new);
                    cells.push(CellWrite { coords: model.resolve(cube, &names).unwrap(), value: v.into() });
                };
                at("Units", 2.0);
                if n % every == 0 {
                    at("Price", 3.0);
                }
            }
        }
        db.execute(vec![Op::WriteCells { cube: "Wharf".into(), cells }]).unwrap();
        let model = db.model();
        let cube = model.cube("Wharf").unwrap();
        let dims = model.cube_dimensions(cube).unwrap();
        let compiled = model.cube_rules(cube).unwrap().compiled(&model, cube);
        let compiled = compiled.as_ref().as_ref().unwrap();
        let statement = &compiled.statements[0];
        let Support::Inter(parts) = &statement.support else { panic!("not an intersection") };
        let mut region: Region = vec![None; dims.len()];
        for (p, ids) in &statement.area {
            region[*p] = Some(Arc::new(ids.iter().copied().collect()));
        }
        let ranked = rank_parts(&model, cube, compiled, &dims, parts.iter().collect(), &region);
        let choice =
            choose_parts(&model, cube, compiled, &dims, &statement.support, parts, ranked, &[], &region, 0, None)
                .unwrap();
        assert_eq!(choice.keys.as_ref().map(|k| k.len()), Some((130 * 131usize).div_ceil(every)));
        // (A part skipped as lying inside is not one of those used.)
        assert_eq!(choice.used, if every == 1 { 0b01 } else { 0b11 });
        choice.why
    }

    /// What a product takes of a material (60 products, six materials
    /// each of 100), times what is demanded of the product in a plant and
    /// month (12 by 36) where `demanded` says: the steps `choose_parts`
    /// takes for the whole cube, the keys it gives, and the cells that can
    /// be non-zero, counted here. `shifted`: the demand of the month after
    /// is read, named by an attribute.
    fn demand_steps(demanded: fn(usize, usize, usize) -> bool, shifted: bool) -> (Vec<Step>, Option<usize>, usize) {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("Inter", dir.path());
        c.storage.sync_mode = crate::config::SyncMode::Never;
        let db = Database::open(c).unwrap();
        let add = |d: &str, n: String| Op::AddElement {
            dimension: d.into(),
            hierarchy: String::new(),
            name: n,
            element_type: ElementType::Numeric,
        };
        let (products, materials, plants, months) = (60usize, 100usize, 12usize, 36usize);
        let mut ops = Vec::new();
        for (d, prefix, n) in
            [("Product", "f", products), ("Material", "r", materials), ("Plant", "p", plants), ("Month", "m", months)]
        {
            ops.push(Op::CreateDimension { name: d.into() });
            ops.extend((0..n).map(|i| add(d, format!("{prefix}{i}"))));
        }
        ops.push(Op::AddAttribute {
            dimension: "Month".into(),
            name: "Next".into(),
            kind: crate::AttributeKind::String,
        });
        ops.extend((1..months).map(|m| Op::SetAttribute {
            dimension: "Month".into(),
            hierarchy: String::new(),
            element: format!("m{}", m - 1),
            attribute: "Next".into(),
            value: Some(crate::AttrValue::Text(format!("m{m}"))),
        }));
        // (The last month's next is the year, a total: where it is read is
        // not known from one cell, and those keys are kept.)
        if shifted {
            ops.push(Op::AddElement {
                dimension: "Month".into(),
                hierarchy: String::new(),
                name: "Year".into(),
                element_type: ElementType::Consolidated,
            });
            ops.extend((0..months).map(|m| Op::AddEdge {
                dimension: "Month".into(),
                hierarchy: String::new(),
                parent: "Year".into(),
                child: format!("m{m}"),
                weight: 1.0,
            }));
            ops.push(Op::SetAttribute {
                dimension: "Month".into(),
                hierarchy: String::new(),
                element: format!("m{}", months - 1),
                attribute: "Next".into(),
                value: Some(crate::AttrValue::Text("Year".into())),
            });
        }
        ops.push(Op::CreateCube {
            name: "Need".into(),
            dimensions: vec!["Product".into(), "Material".into(), "Plant".into(), "Month".into()],
        });
        ops.push(Op::CreateCube {
            name: "Demand".into(),
            dimensions: vec!["Product".into(), "Plant".into(), "Month".into()],
        });
        ops.push(Op::CreateCube { name: "Parts".into(), dimensions: vec!["Product".into(), "Material".into()] });
        ops.push(Op::SetRules {
            cube: "Need".into(),
            rules: Some(format!(
                "[] = N: DB('Demand', !Product, !Plant, {}) * DB('Parts', !Product, !Material);\n",
                if shifted { "ATTRS('Month', !Month, 'Next')" } else { "!Month" }
            )),
        });
        db.execute(ops).unwrap();
        let (mut d, mut p) = (Vec::new(), Vec::new());
        {
            let model = db.model();
            let (demand, parts) = (model.cube("Demand").unwrap(), model.cube("Parts").unwrap());
            for f in 0..products {
                for pl in 0..plants {
                    for m in (0..months).filter(|m| demanded(f, pl, *m)) {
                        let names = [format!("f{f}"), format!("p{pl}"), format!("m{m}")];
                        let names: Vec<ElementSpec> = names.iter().map(|n| ElementSpec::new(n.as_str())).collect();
                        d.push(CellWrite { coords: model.resolve(demand, &names).unwrap(), value: 2.0.into() });
                    }
                }
                for k in 0..6 {
                    let names = [format!("f{f}"), format!("r{}", (f * 17 + k * 67) % materials)];
                    let names: Vec<ElementSpec> = names.iter().map(|n| ElementSpec::new(n.as_str())).collect();
                    p.push(CellWrite { coords: model.resolve(parts, &names).unwrap(), value: 3.0.into() });
                }
            }
        }
        db.execute(vec![
            Op::WriteCells { cube: "Demand".into(), cells: d },
            Op::WriteCells { cube: "Parts".into(), cells: p },
        ])
        .unwrap();
        let model = db.model();
        let cube = model.cube("Need").unwrap();
        let dims = model.cube_dimensions(cube).unwrap();
        let compiled = model.cube_rules(cube).unwrap().compiled(&model, cube);
        let compiled = compiled.as_ref().as_ref().unwrap();
        let statement = &compiled.statements[0];
        let Support::Inter(parts) = &statement.support else { panic!("not an intersection") };
        let region: Region = vec![None; dims.len()];
        let ranked = rank_parts(&model, cube, compiled, &dims, parts.iter().collect(), &region);
        let choice =
            choose_parts(&model, cube, compiled, &dims, &statement.support, parts, ranked, &[], &region, 0, None)
                .unwrap();
        // (Counted: the materials of each product by what is demanded of it.)
        let need = (0..products)
            .map(|f| {
                let materials: std::collections::BTreeSet<usize> =
                    (0..6).map(|k| (f * 17 + k * 67) % materials).collect();
                let asked = (0..plants).flat_map(|pl| (0..months).map(move |m| (pl, m)));
                let read = |pl: usize, m: usize| {
                    // (The year read: not known key by key, every key kept.)
                    if shifted && m + 1 == months {
                        true
                    } else if shifted {
                        demanded(f, pl, m + 1)
                    } else {
                        demanded(f, pl, m)
                    }
                };
                materials.len() * asked.filter(|(pl, m)| read(*pl, *m)).count()
            })
            .sum();
        (choice.why, choice.keys.map(|k| k.len()), need)
    }

    /// What a product takes, listed for every plant and month (155,520
    /// keys), is narrowed by what is demanded, looked up key by key: where
    /// a third is demanded (listing the demand would make more keys than
    /// there are to narrow), and where three quarters are (a sample lies
    /// mostly inside the demand). Where all is demanded nothing is looked
    /// up. The keys are those counted. The same where the demand is read
    /// at the month after, named by an attribute.
    #[test]
    fn many_keys_are_narrowed_by_a_part_looked_up() {
        let third: fn(usize, usize, usize) -> bool = |f, pl, m| (pl + f) % 5 < 2 && (m + f + pl) % 5 != 0;
        let (why, keys, need) = demand_steps(third, false);
        assert_eq!(keys, Some(need));
        assert_eq!(need, 49_248);
        assert!(why.contains(&Step::LookedUp { part: 0, before: 155_520, after: need }), "{why:?}");
        let (why, keys, need) = demand_steps(|f, pl, m| (m + f + pl) % 4 != 0, false);
        assert_eq!(keys, Some(need));
        assert_eq!(need, 116_640);
        assert!(why.contains(&Step::LookedUp { part: 0, before: 155_520, after: need }), "{why:?}");
        let (why, keys, need) = demand_steps(third, true);
        assert_eq!(keys, Some(need));
        assert!(why.contains(&Step::LookedUp { part: 0, before: 155_520, after: need }), "{why:?}");
        let (why, keys, need) = demand_steps(|_, _, _| true, false);
        assert_eq!((keys, need), (Some(155_520), 155_520));
        assert!(why.contains(&Step::SampledInside { part: 0 }), "{why:?}");
    }

    /// The units are listed; a price on every cell lies inside them, so it
    /// is not listed too, and a price on a tenth of them is applied to the
    /// units listed without being listed itself.
    #[test]
    fn an_intersection_says_why_it_listed_what_it_did() {
        let pass = Step::Pass { cap: INTERSECT_CAP };
        let units = Step::Listed { part: 0, keys: 17_030 };
        assert_eq!(steps(1), [pass.clone(), units.clone(), Step::SampledInside { part: 1 }]);
        assert_eq!(steps(10), [pass, units, Step::Projected { part: 1, before: 17_030, after: 1_703 }]);
        let why = PartChoice { keys: None, used: 0, why: steps(10) }.explain();
        assert_eq!(why, "pass capped at 65536; part 0 listed 17030 keys; part 1 projected: 17030 -> 1703 keys");
    }
}
