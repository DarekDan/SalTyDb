//! Runs query and rule files kept outside the repository through the
//! engine (`SALTYDB_LOCAL_MDX` / `SALTYDB_LOCAL_RULES`: folders searched for
//! `.mdx` / `.rux` files). Nothing from those files is kept here: the model
//! they need (cubes, dimensions, elements, attributes) is made up from what
//! the files themselves mention, filled with random numbers, and thrown
//! away.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use saltydb_core::compat;
use saltydb_core::config::SyncMode;
use saltydb_core::dimension::AttributeKind;
use saltydb_core::rules::parser::{parse as parse_rules, ElemRef, Qualifier, RExpr, Statement};
use saltydb_core::{CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, NameKey, Op};

fn files(root: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            files(&p, ext, out);
        } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case(ext)) {
            out.push(p);
        }
    }
    out.sort();
}

/// A query file as captured: some are JSON-escaped.
fn query_text(p: &Path) -> String {
    let text = String::from_utf8_lossy(&std::fs::read(p).unwrap()).into_owned();
    if text.contains("\\\"") {
        text.replace("\\\"", "\"").replace("\\n", "\n").replace("\\t", "\t")
    } else {
        text
    }
}

#[test]
#[ignore = "needs local files"]
fn local_queries_parse() {
    let Ok(root) = std::env::var("SALTYDB_LOCAL_MDX") else { return };
    let mut all = Vec::new();
    files(Path::new(&root), "mdx", &mut all);
    let mut failed = 0;
    for p in &all {
        let text = query_text(p);
        let t = Instant::now();
        match saltydb_core::mdx::parse_query(&text) {
            Ok(_) => println!("ok   {} ({} bytes, {:?})", p.display(), text.len(), t.elapsed()),
            Err(e) => {
                failed += 1;
                println!("FAIL {}: {e}", p.display());
            }
        }
    }
    println!("{failed} of {} queries did not parse", all.len());
}

// ---------------------------------------------------------------------------
// A model made up from rule files
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Dim {
    name: String,
    leaves: BTreeSet<String>,
    parents: BTreeSet<String>,
    strings: BTreeSet<String>,
    attributes: BTreeMap<String, AttributeKind>,
}

#[derive(Default)]
struct Sketch {
    /// Dimensions by folded name.
    dims: BTreeMap<String, Dim>,
    /// Per cube (folded name): its name, and per position the dimension
    /// references and element names seen there.
    cubes: BTreeMap<String, CubeSketch>,
}

#[derive(Default)]
struct CubeSketch {
    name: String,
    positions: Vec<(BTreeMap<String, usize>, BTreeSet<String>)>,
    /// Dimension references of the cube's own rules.
    own_dims: Vec<String>,
    dims: Vec<String>,
}

fn fold(name: &str) -> String {
    NameKey::new(name).as_str().to_string()
}

impl Sketch {
    fn dim(&mut self, name: &str) -> &mut Dim {
        // `Dim:Hierarchy` names the dimension before the colon.
        let name = name.split(':').next().unwrap_or(name).trim();
        let d = self.dims.entry(fold(name)).or_default();
        if d.name.is_empty() {
            d.name = name.to_string();
        }
        d
    }

    fn cube(&mut self, name: &str, arity: usize) -> &mut CubeSketch {
        let c = self.cubes.entry(fold(name)).or_default();
        if c.name.is_empty() {
            c.name = name.to_string();
        }
        if c.positions.len() < arity {
            c.positions.resize_with(arity, Default::default);
        }
        c
    }

    fn walk(&mut self, own: &str, e: &RExpr) {
        match e {
            RExpr::DimElem(d) => {
                let c = self.cube(own, 0);
                if !c.own_dims.iter().any(|x| fold(x) == fold(d)) {
                    c.own_dims.push(d.clone());
                }
            }
            RExpr::Neg(x) | RExpr::Not(x) => self.walk(own, x),
            RExpr::Bin(_, a, b) => {
                self.walk(own, a);
                self.walk(own, b);
            }
            RExpr::Call(name, args) => {
                for a in args {
                    self.walk(own, a);
                }
                let text = |i: usize| match args.get(i) {
                    Some(RExpr::Str(s)) => Some(s.clone()),
                    _ => None,
                };
                let consolidated = name.starts_with("CONSOLIDATED");
                let cube_at = match name.as_str() {
                    "DB" => Some(0),
                    "CONSOLIDATEDCOUNTUNIQUE" => Some(2),
                    _ if consolidated => Some(1),
                    _ => None,
                };
                if let Some(at) = cube_at {
                    let Some(cube) = text(at) else { return };
                    let rest = &args[at + 1..];
                    if let Some(dim) = cube.strip_prefix("}ElementAttributes_") {
                        if let Some(RExpr::Str(el)) = rest.first() {
                            self.dim(dim).leaves.insert(el.clone());
                        }
                        if let Some(RExpr::Str(attr)) = rest.get(1) {
                            self.dim(dim).attributes.entry(attr.clone()).or_insert(AttributeKind::String);
                        }
                        self.dim(dim);
                        return;
                    }
                    if cube.starts_with('}') {
                        return;
                    }
                    let c = self.cube(&cube, rest.len());
                    for (i, a) in rest.iter().enumerate() {
                        match a {
                            RExpr::DimElem(d) => *c.positions[i].0.entry(d.clone()).or_default() += 1,
                            RExpr::Str(s) => {
                                c.positions[i].1.insert(s.clone());
                            }
                            _ => {}
                        }
                    }
                    return;
                }
                let Some(dim) = text(0) else { return };
                match name.as_str() {
                    "ATTRS" | "ATTRN" => {
                        let kind = if name == "ATTRN" { AttributeKind::Numeric } else { AttributeKind::String };
                        if let Some(a) = text(2) {
                            self.dim(&dim).attributes.insert(a, kind);
                        }
                        if let Some(el) = text(1) {
                            self.dim(&dim).leaves.insert(el);
                        }
                        self.dim(&dim);
                    }
                    "ELISANC" | "ELISPAR" | "ELISCOMP" | "ELWEIGHT" => {
                        if let Some(p) = text(1) {
                            self.dim(&dim).parents.insert(p);
                        }
                        if let Some(c) = text(2) {
                            self.dim(&dim).leaves.insert(c);
                        }
                        self.dim(&dim);
                    }
                    "ELCOMP" | "ELCOMPN" => {
                        if let Some(p) = text(1) {
                            self.dim(&dim).parents.insert(p);
                        }
                        self.dim(&dim);
                    }
                    "ELPAR" | "ELPARN" | "ELLEV" | "DIMIX" | "DTYPE" => {
                        if let Some(el) = text(1) {
                            self.dim(&dim).leaves.insert(el);
                        }
                        self.dim(&dim);
                    }
                    "DIMNM" | "DIMSIZ" => {
                        self.dim(&dim);
                    }
                    _ => {}
                }
            }
            RExpr::Cell(refs) => {
                for r in refs {
                    if let Some(d) = &r.dim {
                        let c = self.cube(own, 0);
                        if !c.own_dims.iter().any(|x| fold(x) == fold(d)) {
                            c.own_dims.push(d.clone());
                        }
                    }
                }
            }
            RExpr::Num(_) | RExpr::Str(_) | RExpr::Stet | RExpr::Continue => {}
        }
    }
}

struct Rnd(u64);

impl Rnd {
    fn below(&mut self, n: usize) -> usize {
        self.0 = saltydb_core::xorshift(self.0);
        (self.0 % n.max(1) as u64) as usize
    }
}

const ROOT: &str = "All~";

/// Compiles the rule files against a made-up model, lists what does not
/// compile, then reads consolidated and leaf cells of every cube and lists
/// errors and the slow reads.
#[test]
#[ignore = "needs local files"]
fn local_rules_run() {
    let Ok(root) = std::env::var("SALTYDB_LOCAL_RULES") else { return };
    let mut all = Vec::new();
    files(Path::new(&root), "rux", &mut all);
    let mut sketch = Sketch::default();
    let mut rules: Vec<(String, String, Vec<Statement>)> = Vec::new();
    for p in &all {
        let name = p.file_stem().unwrap().to_string_lossy().into_owned();
        let text = String::from_utf8_lossy(&std::fs::read(p).unwrap()).into_owned();
        let statements = match parse_rules(&text) {
            Ok(s) => s,
            Err(e) => {
                println!("PARSE {name}: line {}: {}", e.line, e.message);
                continue;
            }
        };
        sketch.cube(&name, 0);
        for s in &statements {
            sketch.walk(&name, &s.expr);
            for r in &s.area {
                if let Some(d) = &r.dim {
                    let c = sketch.cube(&name, 0);
                    if !c.own_dims.iter().any(|x| fold(x) == fold(d)) {
                        c.own_dims.push(d.clone());
                    }
                }
            }
        }
        rules.push((name, text, statements));
    }
    // Each cube's dimensions: per position the dimension referenced most,
    // otherwise one the cube's own rules name, otherwise a made-up one.
    let keys: Vec<String> = sketch.cubes.keys().cloned().collect();
    for key in &keys {
        let c = sketch.cubes.get_mut(key).unwrap();
        let mut dims: Vec<Option<String>> =
            c.positions.iter().map(|(refs, _)| refs.iter().max_by_key(|(_, n)| **n).map(|(d, _)| d.clone())).collect();
        for i in 0..dims.len() {
            if let Some(d) = dims[i].clone() {
                if dims[..i].iter().flatten().any(|x| fold(x) == fold(&d)) {
                    dims[i] = None;
                }
            }
        }
        if dims.is_empty() {
            dims = c.own_dims.iter().cloned().map(Some).collect();
            dims.push(None);
        }
        let mut spare: Vec<String> =
            c.own_dims.iter().filter(|d| !dims.iter().flatten().any(|x| fold(x) == fold(d))).cloned().collect();
        spare.reverse();
        let name = c.name.to_string();
        c.dims = dims
            .into_iter()
            .enumerate()
            .map(|(i, d)| d.or_else(|| spare.pop()).unwrap_or_else(|| format!("{name} ~{i}")))
            .collect();
        if c.positions.len() < c.dims.len() {
            c.positions.resize_with(c.dims.len(), Default::default);
        }
        let placed: Vec<(String, BTreeSet<String>)> =
            c.dims.iter().cloned().zip(c.positions.iter().map(|(_, e)| e.clone())).collect();
        for (d, elements) in placed {
            sketch.dim(&d).leaves.extend(elements);
        }
    }
    // Elements of the rules' areas and cell references.
    for (name, _, statements) in &rules {
        let dims = sketch.cubes[&fold(name)].dims.clone();
        let place = |sketch: &mut Sketch, r: &ElemRef, q: Option<&Qualifier>| {
            for e in &r.elems {
                let known = dims.iter().find(|d| {
                    let d = &sketch.dims[&fold(d.split(':').next().unwrap_or(d).trim())];
                    d.leaves.contains(e) || d.parents.contains(e) || d.strings.contains(e)
                });
                let dim = match (&r.dim, known) {
                    (Some(d), _) => d.clone(),
                    (None, Some(d)) => d.clone(),
                    (None, None) => dims.last().cloned().unwrap_or_default(),
                };
                let last = dims.last().is_some_and(|l| fold(l) == fold(&dim));
                let d = sketch.dim(&dim);
                match q {
                    Some(Qualifier::Consolidated) if !last => {
                        d.leaves.remove(e);
                        d.parents.insert(e.clone());
                    }
                    Some(Qualifier::Str) if last => {
                        d.leaves.remove(e);
                        d.strings.insert(e.clone());
                    }
                    _ if d.parents.contains(e) || d.strings.contains(e) => {}
                    _ => {
                        d.leaves.insert(e.clone());
                    }
                }
            }
        };
        fn cells(e: &RExpr, out: &mut Vec<ElemRef>) {
            match e {
                RExpr::Cell(refs) => out.extend(refs.iter().cloned()),
                RExpr::Neg(x) | RExpr::Not(x) => cells(x, out),
                RExpr::Bin(_, a, b) => {
                    cells(a, out);
                    cells(b, out);
                }
                RExpr::Call(_, args) => args.iter().for_each(|a| cells(a, out)),
                _ => {}
            }
        }
        for s in statements {
            // (A statement over several elements of one position tells
            // nothing about their kind.)
            for r in &s.area {
                place(&mut sketch, r, (s.area.len() == 1 && r.elems.len() == 1).then_some(&s.qualifier));
            }
            let mut refs = Vec::new();
            cells(&s.expr, &mut refs);
            for r in &refs {
                place(&mut sketch, r, None);
            }
        }
    }
    let synthetic_leaves: usize = std::env::var("SALTYDB_LOCAL_LEAVES").ok().and_then(|v| v.parse().ok()).unwrap_or(4);
    // Build it.
    let dir = tempfile::tempdir().unwrap();
    let mut config = DatabaseConfig::in_dir("Local", dir.path());
    config.storage.sync_mode = SyncMode::Never;
    let db = Database::open(config).unwrap();
    let mut ops = Vec::new();
    let add = |d: &str, n: &str, t| Op::AddElement {
        dimension: d.into(),
        hierarchy: String::new(),
        name: n.into(),
        element_type: t,
    };
    let edge = |d: &str, p: &str, c: &str| Op::AddEdge {
        dimension: d.into(),
        hierarchy: String::new(),
        parent: p.into(),
        child: c.into(),
        weight: 1.0,
    };
    for d in sketch.dims.values_mut() {
        for p in d.parents.clone() {
            d.leaves.remove(&p);
        }
        for s in d.strings.clone() {
            d.leaves.remove(&s);
        }
        for i in 0..synthetic_leaves {
            d.leaves.insert(format!("leaf~{i}"));
        }
    }
    // (Names that differ by case or spaces only are one element.)
    for d in sketch.dims.values_mut() {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        seen.insert(fold(ROOT));
        d.parents.retain(|n| seen.insert(fold(n)));
        d.strings.retain(|n| seen.insert(fold(n)));
        d.leaves.retain(|n| seen.insert(fold(n)));
    }
    for d in sketch.dims.values() {
        ops.push(Op::CreateDimension { name: d.name.to_string() });
        ops.push(add(&d.name, ROOT, ElementType::Consolidated));
        for l in &d.leaves {
            ops.push(add(&d.name, l, ElementType::Numeric));
        }
        for s in &d.strings {
            ops.push(add(&d.name, s, ElementType::String));
        }
        let leaves: Vec<&String> = d.leaves.iter().collect();
        for (i, p) in d.parents.iter().enumerate() {
            ops.push(add(&d.name, p, ElementType::Consolidated));
            ops.push(edge(&d.name, ROOT, p));
            // A few leaves under each named consolidation.
            let mut under: BTreeSet<&String> = BTreeSet::new();
            for k in 0..3 {
                let l = leaves[(i * 3 + k) % leaves.len()];
                if under.insert(l) {
                    ops.push(edge(&d.name, p, l));
                }
            }
        }
        for l in &d.leaves {
            ops.push(edge(&d.name, ROOT, l));
        }
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for (a, kind) in d.attributes.iter().filter(|(a, _)| seen.insert(fold(a))) {
            ops.push(Op::AddAttribute { dimension: d.name.to_string(), name: a.clone(), kind: *kind });
        }
    }
    for c in sketch.cubes.values() {
        ops.push(Op::CreateCube {
            name: c.name.to_string(),
            dimensions: c
                .dims
                .iter()
                .map(|d| sketch.dims[&fold(d.split(':').next().unwrap_or(d).trim())].name.to_string())
                .collect(),
        });
    }
    let t = Instant::now();
    db.execute(ops).unwrap();
    println!(
        "model: {} cubes, {} dimensions, {} elements, built in {:?}",
        sketch.cubes.len(),
        sketch.dims.len(),
        sketch.dims.values().map(|d| d.leaves.len() + d.parents.len() + d.strings.len() + 1).sum::<usize>(),
        t.elapsed()
    );
    // Random numbers at leaves.
    let mut rnd = Rnd(0x9E37_79B9_7F4A_7C15);
    let cells_per_cube: usize =
        std::env::var("SALTYDB_LOCAL_CELLS").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000);
    for c in sketch.cubes.values() {
        let model = db.model();
        let cube = model.cube(&c.name).unwrap();
        let leaves: Vec<Vec<String>> = c
            .dims
            .iter()
            .map(|d| sketch.dims[&fold(d.split(':').next().unwrap_or(d).trim())].leaves.iter().cloned().collect())
            .collect();
        let mut writes = Vec::with_capacity(cells_per_cube);
        for _ in 0..cells_per_cube {
            let address: Vec<ElementSpec> = leaves.iter().map(|l| ElementSpec::new(&l[rnd.below(l.len())])).collect();
            if let Ok(coords) = model.resolve(cube, &address) {
                writes.push(CellWrite { coords, value: ((rnd.below(1000) + 1) as f64).into() });
            }
        }
        drop(model);
        let written = writes.len();
        db.execute(vec![Op::WriteCells { cube: c.name.to_string(), cells: writes }]).unwrap();
        if written < cells_per_cube {
            println!("  ({}: only {written} cells written)", c.name);
        }
    }
    // The rules: what does not compile is listed and left out, statement by
    // statement.
    let mut total_errors = 0;
    for (name, text, statements) in &rules {
        let mut lines: Vec<String> = text.lines().map(String::from).collect();
        let mut errors: Vec<(usize, String)> = Vec::new();
        let t = Instant::now();
        loop {
            let current = lines.join("\n");
            let model = db.model();
            let found = saltydb_core::rules::check(&current, &model, model.cube(name).unwrap());
            let Some(e) = found.first() else { break };
            errors.push((e.line, e.message.clone()));
            // Blank the statement the error is in.
            let at = statements.iter().rposition(|s| s.line <= e.line).unwrap_or(0);
            let from = statements[at].line.saturating_sub(1);
            let to = statements.get(at + 1).map_or(lines.len(), |s| s.line - 1).min(lines.len());
            if lines[from..to].iter().all(|l| l.is_empty()) || errors.len() > 400 {
                println!("  (gave up on {name} at line {})", e.line);
                lines.clear();
                break;
            }
            for l in &mut lines[from..to] {
                l.clear();
            }
        }
        println!("{name}: {} statements, {} did not compile ({:?})", statements.len(), errors.len(), t.elapsed());
        let mut kinds: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for (line, message) in &errors {
            // (Messages grouped by their text without the quoted names.)
            let mut shape = String::new();
            let mut quoted = false;
            for ch in message.chars() {
                if ch == '\'' || ch == '"' {
                    quoted = !quoted;
                    shape.push('\'');
                } else if !quoted {
                    shape.push(ch);
                }
            }
            let entry = kinds.entry(shape).or_insert((0, *line));
            entry.0 += 1;
        }
        for (shape, (count, line)) in kinds {
            println!("    {count} x {shape} (first at line {line})");
        }
        total_errors += errors.len();
        db.execute(vec![Op::SetRules { cube: name.clone(), rules: Some(lines.join("\n")) }]).unwrap();
    }
    // Reads: every element of the last dimension at the root of the others,
    // then random cells.
    let slow = Duration::from_millis(200);
    // The stores as a server has them once the load is over (sorted runs):
    // `SALTYDB_LOCAL_UNSETTLED=1` reads them as the load left them.
    if std::env::var_os("SALTYDB_LOCAL_UNSETTLED").is_none() {
        for c in db.model().cubes() {
            c.compact_now();
        }
    }
    for c in sketch.cubes.values() {
        let last = &sketch.dims[&fold(c.dims.last().unwrap().split(':').next().unwrap().trim())];
        let mut measures: Vec<String> = last.leaves.iter().chain(&last.parents).cloned().collect();
        measures.truncate(60);
        let (mut worst, mut worst_at, mut failed, mut sum) = (Duration::ZERO, String::new(), 0usize, Duration::ZERO);
        let mut first_error = None;
        let t_all = Instant::now();
        for m in &measures {
            let mut address: Vec<ElementSpec> = c.dims.iter().map(|_| ElementSpec::new(ROOT)).collect();
            *address.last_mut().unwrap() = ElementSpec::new(m);
            let t = Instant::now();
            let r = db.read_cell(&c.name, &address);
            let took = t.elapsed();
            sum += took;
            if took > worst {
                worst = took;
                worst_at = m.clone();
            }
            if let Err(e) = r {
                failed += 1;
                first_error.get_or_insert(e.to_string());
            }
            if t_all.elapsed() > Duration::from_secs(120) {
                println!("  (stopped reading {} after two minutes)", c.name);
                break;
            }
        }
        let all: Vec<Vec<String>> = c
            .dims
            .iter()
            .map(|d| {
                let d = &sketch.dims[&fold(d.split(':').next().unwrap_or(d).trim())];
                d.leaves.iter().chain(&d.parents).cloned().chain(std::iter::once(ROOT.to_string())).collect()
            })
            .collect();
        let t = Instant::now();
        let mut random = 0;
        let _ = saltydb_core::rules::stats::take();
        while random < 2000 && t.elapsed() < Duration::from_secs(30) {
            let address: Vec<ElementSpec> = all.iter().map(|l| ElementSpec::new(&l[rnd.below(l.len())])).collect();
            if let Err(e) = db.read_cell(&c.name, &address) {
                failed += 1;
                first_error.get_or_insert(e.to_string());
            }
            random += 1;
        }
        // Where the time of slow cubes goes (`SALTYDB_LOCAL_STATS=1`).
        if std::env::var_os("SALTYDB_LOCAL_STATS").is_some() && t.elapsed() > Duration::from_millis(100) {
            let st = saltydb_core::rules::stats::take();
            println!(
                "  stats: rule cells {}, consolidations {} (hits {}), sets {} (keys {}, hits {}), slices {}, closed forms {}, dense {}, leaves visited {}, stored scanned {} in {} scans over {} region ids, ns stored {} fingerprint {} expand {} cache {} pred {}",
                st.reads, st.consolidations, st.consolidation_hits, st.nonzero_sets, st.nonzero_keys, st.nonzero_hits, st.slices_computed,
                st.closed_forms, st.dense_cells, st.consolidated_cells, st.stored_scanned, st.stored_scans, st.stored_region_ids, st.ns_stored, st.ns_fingerprint, st.ns_expand, st.ns_cache, st.ns_pred
            );
        }
        println!(
            "{}: {} dims; {} root reads in {:?} (slowest {:?}{}), {} random reads in {:?}, {} failed{}",
            c.name,
            c.dims.len(),
            measures.len(),
            sum,
            worst,
            if worst > slow { format!(" at '{worst_at}'") } else { String::new() },
            random,
            t.elapsed(),
            failed,
            first_error.map(|e| format!(": {e}")).unwrap_or_default()
        );
    }
    println!("{total_errors} statements did not compile");
}

// ---------------------------------------------------------------------------
// A model made up from query files
// ---------------------------------------------------------------------------

use saltydb_core::mdx::ast::{Expr, IdPart, Query, WithItem};

#[derive(Default)]
struct QDim {
    name: String,
    /// Hierarchies by folded name: their name and members (parent chains).
    hierarchies: BTreeMap<String, QHier>,
    attributes: BTreeMap<String, AttributeKind>,
}

#[derive(Default)]
struct QHier {
    name: String,
    /// Members in first-seen order, with their parent (if a path named it)
    /// and whether something asks for their children.
    members: Vec<(String, Option<String>, bool)>,
    index: std::collections::HashMap<String, usize>,
    subsets: BTreeSet<String>,
}

impl QHier {
    fn member(&mut self, name: &str, parent: Option<&str>, has_children: bool) {
        match self.index.get(&fold(name)) {
            Some(&i) => {
                let m = &mut self.members[i];
                if m.1.is_none() {
                    m.1 = parent.map(String::from);
                }
                m.2 |= has_children;
            }
            None => {
                self.index.insert(fold(name), self.members.len());
                self.members.push((name.to_string(), parent.map(String::from), has_children));
            }
        }
    }
}

#[derive(Default)]
struct QSketch {
    dims: BTreeMap<String, QDim>,
    /// Other cubes read with `[cube].(...)`: their dimensions.
    cubes: BTreeMap<String, (String, BTreeSet<String>)>,
    /// Calculated members and named sets (not elements).
    calculated: BTreeSet<(String, String)>,
    sets: BTreeSet<String>,
    /// Dimensions the query's own cube needs.
    own: Vec<String>,
}

fn is_level(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.strip_prefix("level").is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
}

impl QSketch {
    fn dim(&mut self, name: &str) -> &mut QDim {
        let d = self.dims.entry(fold(name)).or_default();
        if d.name.is_empty() {
            d.name = name.to_string();
        }
        d
    }

    fn hier(&mut self, dim: &str, hier: &str) -> &mut QHier {
        let d = self.dim(dim);
        let h = d.hierarchies.entry(fold(hier)).or_default();
        if h.name.is_empty() {
            h.name = hier.to_string();
        }
        h
    }

    fn uses(&mut self, cube: Option<&str>, dim: &str) {
        match cube {
            None => {
                if !self.own.iter().any(|d| fold(d) == fold(dim)) {
                    self.own.push(dim.to_string());
                }
            }
            Some(c) => {
                let entry = self.cubes.entry(fold(c)).or_insert_with(|| (c.to_string(), BTreeSet::new()));
                entry.1.insert(dim.to_string());
            }
        }
    }

    /// A dotted name: a hierarchy, a level, an attribute or a member.
    fn id(&mut self, parts: &[IdPart], cube: Option<&str>, as_hierarchy: bool, has_children: bool) {
        let [dim, rest @ ..] = parts else { return };
        if rest.is_empty() {
            return;
        }
        if dim.name.starts_with('}') {
            // `[}ElementAttributes_D].[Attr]`: an attribute of D.
            if let Some(d) = dim.name.strip_prefix("}ElementAttributes_") {
                let d = d.to_string();
                if let Some(a) = rest.last() {
                    self.dim(&d).attributes.entry(a.name.to_string()).or_insert(AttributeKind::String);
                }
            }
            return;
        }
        self.uses(cube, &dim.name);
        let (hier, member) = match rest {
            [h] if as_hierarchy => (h.name.to_string(), None),
            [x] => {
                if self
                    .dims
                    .get(&fold(&dim.name))
                    .is_some_and(|d| d.hierarchies.contains_key(&fold(&x.name)) && fold(&x.name) != fold(&dim.name))
                {
                    (x.name.to_string(), None)
                } else {
                    (dim.name.to_string(), Some(x.name.to_string()))
                }
            }
            [h, m, ..] => (h.name.to_string(), Some(m.name.to_string())),
            [] => return,
        };
        self.hier(&dim.name, &hier);
        let Some(member) = member else { return };
        if as_hierarchy || is_level(&member) || self.calculated.contains(&(fold(&dim.name), fold(&member))) {
            return;
        }
        // A caret path names the member's ancestors.
        let chain: Vec<&str> = member.split('^').collect();
        let h = self.hier(&dim.name, &hier);
        for (i, name) in chain.iter().enumerate() {
            let last = i + 1 == chain.len();
            h.member(name, i.checked_sub(1).map(|p| chain[p]), !last || has_children);
        }
    }

    fn root_id(e: &Expr) -> Option<&[IdPart]> {
        match e {
            Expr::Id(parts) => Some(parts),
            Expr::Method { target, .. } => Self::root_id(target),
            _ => None,
        }
    }

    fn walk(&mut self, e: &Expr, cube: Option<&str>) {
        match e {
            Expr::Number(_) | Expr::Str(_) | Expr::Null => {}
            Expr::Id(parts) => {
                if parts.len() == 1 {
                    return;
                }
                self.id(parts, cube, false, false);
            }
            Expr::Tuple(items) | Expr::Set(items) => items.iter().for_each(|i| self.walk(i, cube)),
            Expr::Call { name, args } => {
                let lower = name.to_ascii_lowercase();
                for (i, a) in args.iter().enumerate() {
                    match (lower.as_str(), i, a) {
                        (compat::SUBSET_ALL | compat::SUBSET_TO_SET, 0, Expr::Id(parts)) => {
                            let parts: Vec<IdPart> =
                                if parts.len() == 1 { vec![parts[0].clone(), parts[0].clone()] } else { parts.clone() };
                            self.id(&parts, cube, true, false);
                            if let (true, Some(Expr::Str(subset))) = (lower == compat::SUBSET_TO_SET, args.get(1)) {
                                let (d, h) = (parts[0].name.to_string(), parts[1].name.to_string());
                                self.hier(&d, &h).subsets.insert(subset.clone());
                            }
                        }
                        (
                            "descendants" | compat::DRILLDOWN_MEMBER | "drilldownmember" | "drilldownlevel",
                            0,
                            Expr::Id(parts),
                        ) if parts.len() > 1 => self.id(parts, cube, false, true),
                        _ => self.walk(a, cube),
                    }
                }
            }
            Expr::Method { target, name, args } => {
                let lower = name.to_ascii_lowercase();
                match &**target {
                    Expr::Id(parts) if parts.len() > 1 => {
                        let hierarchy = matches!(
                            lower.as_str(),
                            "currentmember" | "members" | "allmembers" | "defaultmember" | "levels"
                        );
                        let children = matches!(lower.as_str(), "children" | "firstchild" | "lastchild");
                        self.id(parts, cube, hierarchy && parts.len() == 2, children);
                    }
                    other => self.walk(other, cube),
                }
                if lower == "properties" {
                    if let (Some(parts), Some(Expr::Str(attr))) =
                        (Self::root_id(target), args.as_ref().and_then(|a| a.first()))
                    {
                        let intrinsic = attr.trim().to_ascii_uppercase().starts_with("MEMBER_")
                            || attr.eq_ignore_ascii_case("caption");
                        if parts.len() > 1 && !intrinsic && !parts[0].name.starts_with('}') {
                            let typed = args.as_ref().is_some_and(|a| a.len() > 1);
                            let kind = if typed { AttributeKind::Numeric } else { AttributeKind::String };
                            let d = parts[0].name.to_string();
                            self.dim(&d).attributes.insert(attr.trim().to_string(), kind);
                        }
                    }
                }
                for a in args.iter().flatten() {
                    self.walk(a, cube);
                }
            }
            Expr::Unary { expr, .. } => self.walk(expr, cube),
            Expr::Binary { left, right, .. } => {
                self.walk(left, cube);
                self.walk(right, cube);
            }
            Expr::Range(a, b) => {
                self.walk(a, cube);
                self.walk(b, cube);
            }
            Expr::Case { operand, whens, otherwise } => {
                for x in operand.iter().chain(otherwise.iter()) {
                    self.walk(x, cube);
                }
                for (w, t) in whens {
                    self.walk(w, cube);
                    self.walk(t, cube);
                }
            }
            Expr::Is { expr, what } => {
                self.walk(expr, cube);
                self.walk(what, cube);
            }
            Expr::CubeTuple { cube: other, items, .. } => {
                let other = &other.cube;
                if let Some(d) = other.strip_prefix("}ElementAttributes_") {
                    let d = d.to_string();
                    self.dim(&d);
                    for i in items {
                        if let Expr::Id(parts) = i {
                            self.id(parts, None, false, false);
                        } else {
                            self.walk(i, cube);
                        }
                    }
                    return;
                }
                self.cubes.entry(fold(other)).or_insert_with(|| (other.clone(), BTreeSet::new()));
                for i in items {
                    self.walk(i, Some(other));
                }
            }
        }
    }
}

/// Runs each query file against a model made up from the query itself and
/// lists errors and timings.
#[test]
#[ignore = "needs local files"]
fn local_queries_run() {
    use saltydb_core::mdx::{self, AllowAll, MdxOptions};
    let Ok(root) = std::env::var("SALTYDB_LOCAL_MDX") else { return };
    let leaves_per: usize = std::env::var("SALTYDB_LOCAL_LEAVES").ok().and_then(|v| v.parse().ok()).unwrap_or(6);
    let cells: usize = std::env::var("SALTYDB_LOCAL_CELLS").ok().and_then(|v| v.parse().ok()).unwrap_or(50_000);
    let mut all = Vec::new();
    files(Path::new(&root), "mdx", &mut all);
    let (mut failed, mut ran) = (0, 0);
    for (n, p) in all.iter().enumerate() {
        let label = format!("query {n} ({})", p.file_name().unwrap().to_string_lossy());
        let text = query_text(p);
        let query: Query = match mdx::parse_query(&text) {
            Ok(q) => q,
            Err(e) => {
                println!("PARSE {label}: {e}");
                failed += 1;
                continue;
            }
        };
        let mut sk = QSketch::default();
        for w in &query.with {
            match w {
                WithItem::Member { path, .. } if path.len() >= 2 => {
                    sk.calculated.insert((fold(&path[0].name), fold(&path[path.len() - 1].name)));
                }
                WithItem::Set { name, .. } => {
                    sk.sets.insert(fold(name));
                }
                _ => {}
            }
        }
        // Two passes: the first learns the hierarchies, the second places
        // two-part names.
        for _ in 0..2 {
            for w in &query.with {
                match w {
                    WithItem::Member { path, expr, .. } => {
                        if path.len() >= 2 {
                            let hier =
                                if path.len() >= 3 { path[1].name.to_string() } else { path[0].name.to_string() };
                            sk.uses(None, &path[0].name);
                            sk.hier(&path[0].name, &hier);
                        }
                        sk.walk(expr, None);
                    }
                    WithItem::Set { expr, .. } => sk.walk(expr, None),
                }
            }
            for a in &query.axes {
                sk.walk(&a.set, None);
            }
            if let Some(s) = &query.slicer {
                sk.walk(s, None);
            }
        }
        for props in query.axes.iter().filter_map(|a| a.properties.as_ref()).chain(query.slicer_properties.as_ref()) {
            for path in props {
                if path.len() >= 2 {
                    let d = path[0].name.to_string();
                    sk.dim(&d).attributes.entry(path[path.len() - 1].name.to_string()).or_insert(AttributeKind::String);
                }
            }
        }
        // Build it.
        let dir = tempfile::tempdir().unwrap();
        let mut config = DatabaseConfig::in_dir("Local", dir.path());
        config.storage.sync_mode = SyncMode::Never;
        let db = Database::open(config).unwrap();
        let mut ops = Vec::new();
        // Per dimension: its leaves, those the query names first, and how
        // many of those there are.
        let mut leaves_of: BTreeMap<String, (Vec<String>, usize)> = BTreeMap::new();
        for d in sk.dims.values_mut() {
            let dname = d.name.to_string();
            d.hierarchies.entry(fold(&dname)).or_insert_with(|| QHier { name: dname.clone(), ..Default::default() });
            ops.push(Op::CreateDimension { name: dname.clone() });
            let mut leaves: (Vec<String>, usize) = (Vec::new(), 0);
            let mut hiers: Vec<&QHier> = d.hierarchies.values().collect();
            // The hierarchy named like the dimension first.
            hiers.sort_by_key(|h| fold(&h.name) != fold(&dname));
            for h in hiers {
                let hname = if fold(&h.name) == fold(&dname) { String::new() } else { h.name.to_string() };
                if !hname.is_empty() {
                    ops.push(Op::CreateHierarchy { dimension: dname.clone(), name: hname.clone() });
                }
                let add = |n: &str, t| Op::AddElement {
                    dimension: dname.clone(),
                    hierarchy: hname.clone(),
                    name: n.into(),
                    element_type: t,
                };
                let edge = |p: &str, c: &str| Op::AddEdge {
                    dimension: dname.clone(),
                    hierarchy: hname.clone(),
                    parent: p.into(),
                    child: c.into(),
                    weight: 1.0,
                };
                ops.push(add(ROOT, ElementType::Consolidated));
                let parents: BTreeSet<String> = h
                    .members
                    .iter()
                    .filter(|(_, _, kids)| *kids)
                    .map(|(n, _, _)| fold(n))
                    .chain(h.members.iter().filter_map(|(_, p, _)| p.as_deref().map(fold)))
                    .collect();
                let mut local: Vec<String> = Vec::new();
                for (name, _, _) in &h.members {
                    if parents.contains(&fold(name)) {
                        ops.push(add(name, ElementType::Consolidated));
                    } else {
                        ops.push(add(name, ElementType::Numeric));
                        local.push(name.clone());
                    }
                }
                let named = local.len();
                for i in 0..leaves_per {
                    let l = format!("leaf~{i}");
                    ops.push(add(&l, ElementType::Numeric));
                    local.push(l);
                }
                let named_parents: BTreeSet<String> =
                    h.members.iter().filter_map(|(_, p, _)| p.as_deref().map(fold)).collect();
                let mut k = 0;
                for (name, parent, _) in &h.members {
                    ops.push(edge(parent.as_deref().unwrap_or(ROOT), name));
                    if parents.contains(&fold(name)) && !named_parents.contains(&fold(name)) {
                        // Children for a member something drills into.
                        for _ in 0..3 {
                            let child = format!("{name}~{k}");
                            k += 1;
                            ops.push(add(&child, ElementType::Numeric));
                            ops.push(edge(name, &child));
                            local.push(child);
                        }
                    }
                }
                for i in 0..leaves_per {
                    ops.push(edge(ROOT, &format!("leaf~{i}")));
                }
                for s in &h.subsets {
                    let elements: Vec<String> =
                        h.members.iter().map(|(n, _, _)| n.clone()).chain(local.iter().cloned()).take(8).collect();
                    ops.push(Op::CreateSubset {
                        dimension: dname.clone(),
                        hierarchy: hname.clone(),
                        name: s.clone(),
                        expression: None,
                        elements,
                    });
                }
                if hname.is_empty() {
                    leaves = (local, named);
                }
            }
            let mut seen: BTreeSet<String> = BTreeSet::new();
            for (a, kind) in d.attributes.iter().filter(|(a, _)| seen.insert(fold(a))) {
                ops.push(Op::AddAttribute { dimension: dname.clone(), name: a.clone(), kind: *kind });
            }
            leaves_of.insert(fold(&dname), leaves);
        }
        let name_of = |d: &str| sk.dims[&fold(d)].name.to_string();
        let mut cubes: Vec<(String, Vec<String>)> =
            vec![(query.cube.cube.clone(), sk.own.iter().map(|d| name_of(d)).collect())];
        for (name, dims) in sk.cubes.values() {
            if !name.starts_with('}') && fold(name) != fold(&query.cube.cube) {
                cubes.push((name.clone(), dims.iter().map(|d| name_of(d)).collect()));
            }
        }
        for (name, dims) in &cubes {
            if dims.is_empty() {
                continue;
            }
            ops.push(Op::CreateCube { name: name.clone(), dimensions: dims.clone() });
        }
        if let Err(e) = db.execute(ops) {
            println!("MODEL {label}: {e}");
            failed += 1;
            continue;
        }
        let mut rnd = Rnd(0x2545_F491_4F6C_DD1D ^ n as u64);
        for (name, dims) in &cubes {
            if dims.is_empty() {
                continue;
            }
            let model = db.model();
            let cube = model.cube(name).unwrap();
            let mut writes = Vec::with_capacity(cells);
            for _ in 0..cells {
                let address: Vec<ElementSpec> = dims
                    .iter()
                    .map(|d| {
                        // (Mostly among the first leaves, so that the
                        // members a query names have values.)
                        let (l, named) = &leaves_of[&fold(d)];
                        let among = if *named == 0 || rnd.below(8) == 0 { l.len() } else { *named };
                        ElementSpec::new(&l[rnd.below(among)])
                    })
                    .collect();
                if let Ok(coords) = model.resolve(cube, &address) {
                    writes.push(CellWrite { coords, value: ((rnd.below(1000) + 1) as f64).into() });
                }
            }
            drop(model);
            db.execute(vec![Op::WriteCells { cube: name.clone(), cells: writes }]).unwrap();
        }
        let model = db.model();
        let t = Instant::now();
        match mdx::execute(&model, &query, MdxOptions { strict_names: false, ..Default::default() }, &AllowAll) {
            Ok(r) => {
                ran += 1;
                let filled = r.cells.iter().filter(|c| !c.is_null).count();
                println!(
                    "ok   {label}: {} dims, axes {:?}, {} cells ({} with values) in {:?}",
                    sk.own.len(),
                    r.axes.iter().map(|a| a.tuples.len()).collect::<Vec<_>>(),
                    r.cells.len(),
                    filled,
                    t.elapsed()
                );
            }
            Err(e) => {
                failed += 1;
                println!("FAIL {label}: {e} (after {:?})", t.elapsed());
            }
        }
    }
    println!("{ran} queries ran, {failed} failed");
}
