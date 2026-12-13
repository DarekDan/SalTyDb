//! A cube's rules compiled: statements with their areas and expressions,
//! what is known of where each can be non-zero, and what is said about a
//! rule text (errors, warnings, a description of its statements).

use super::*;

/// Rules of one cube: the source text and its compiled form (per model
/// generation).
#[derive(Debug)]
pub struct CubeRules {
    pub text: String,
    pub(super) compiled: RwLock<Option<(u64, Arc<std::result::Result<Compiled, RuleError>>)>>,
    /// Unique per rules text instance (cache validity).
    pub(super) id: u64,
    /// What the areas of its text statements name (see `gives_attribute`).
    named: std::sync::OnceLock<Vec<Vec<String>>>,
    /// Of an attribute cube's rules: the database's model, and the aliases
    /// they gave with what they were worked out from (see `alias`).
    published: RwLock<std::sync::Weak<Model>>,
    aliases: RwLock<Option<(u64, Arc<FxHashMap<NameKey, ElementId>>)>>,
}

impl CubeRules {
    pub fn new(text: String) -> Arc<CubeRules> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self::with_id(text, NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    /// The rules a cube with these rules is given in their place. The same
    /// text keeps them as they are, compiled; a text that calculates the
    /// same (comments, spacing or feeders edited: see
    /// `parser::same_calculation`) keeps their identity, so the totals and
    /// everything else worked out from them and kept by it stay valid. Each
    /// new identity made every cache of the cube's rules, and of the rules
    /// of cubes that read it, start again: totals read after such an edit
    /// took 0.65 to 0.85 s, as the first time. (The text is the new one,
    /// compiled again when it is asked for: what is read from it, such as
    /// the rules a client is given, is what was written.)
    pub fn revised(self: &Arc<CubeRules>, text: &str) -> Arc<CubeRules> {
        if self.text == text {
            self.clone()
        } else if parser::same_calculation(&self.text, text) {
            Self::with_id(text.to_string(), self.id)
        } else {
            Self::new(text.to_string())
        }
    }

    fn with_id(text: String, id: u64) -> Arc<CubeRules> {
        Arc::new(CubeRules {
            text,
            compiled: RwLock::new(None),
            id,
            named: Default::default(),
            published: Default::default(),
            aliases: Default::default(),
        })
    }

    pub(crate) fn publish(&self, model: &Arc<Model>) {
        *self.published.write() = Arc::downgrade(model);
    }

    /// The element an attribute cube's rules give an alias of this name, in
    /// the database's model. (All of them are worked out when one is asked
    /// for, and again once what they read has changed.)
    pub(crate) fn alias(&self, name: &str) -> Option<ElementId> {
        thread_local! {
            static ASKED: Cell<bool> = const { Cell::new(false) };
        }
        struct Asked;
        impl Drop for Asked {
            fn drop(&mut self) {
                ASKED.with(|a| a.set(false));
            }
        }
        // (What gives the aliases goes by the names and the aliases written.)
        if ASKED.with(|a| a.replace(true)) {
            return None;
        }
        let _asked = Asked;
        let model = self.published.read().upgrade()?;
        let (key, _) = model.attribute_rules.iter().find(|(_, r)| r.id == self.id)?;
        let d = model.dimensions.get(key)?;
        let of: Vec<&str> = d
            .attributes()
            .filter(|a| a.kind == AttributeKind::Alias && self.gives_attribute(d, &a.name))
            .map(|a| a.name.as_str())
            .collect();
        if of.is_empty() {
            return None;
        }
        let cube = model.attribute_cube(d).ok()?;
        let compiled = model.compiled_attribute_rules(cube)?;
        let compiled = compiled.as_ref().as_ref().ok()?;
        let read = dependency_stamp(&model, cube, compiled);
        let stamp = mix_version(rules_structure(&model, cube, compiled), read);
        let name = NameKey::new(name);
        if let Some((at, aliases)) = self.aliases.read().as_ref() {
            if *at == stamp {
                return aliases.get(&name).copied();
            }
        }
        let mut aliases: FxHashMap<NameKey, ElementId> = FxHashMap::default();
        for h in d.hierarchies() {
            for e in h.members() {
                for a in &of {
                    if let Some(AttrValue::Text(t)) = model.attribute(d, a, e).ok()?.as_deref() {
                        aliases.entry(NameKey::new(t)).or_insert(e);
                    }
                }
            }
        }
        let found = aliases.get(&name).copied();
        if cacheable(read) {
            *self.aliases.write() = Some((stamp, Arc::new(aliases)));
        }
        found
    }

    /// Whether a text statement of an attribute cube's rules may give an
    /// attribute: one whose area names it, or none of the dimension's.
    /// (From the text alone: rules are compiled by what reads attributes.)
    pub(crate) fn gives_attribute(&self, d: &Dimension, attribute: &str) -> bool {
        let named = self.named.get_or_init(|| {
            parser::parse(&self.text)
                .unwrap_or_default()
                .into_iter()
                .filter(|s| s.qualifier == Qualifier::Str)
                .map(|s| s.area.into_iter().flat_map(|r| r.elems).collect())
                .collect()
        });
        let wanted = NameKey::new(attribute);
        named.iter().any(|names| {
            names.iter().any(|n| NameKey::new(n) == wanted) || !names.iter().any(|n| d.attribute(n).is_some())
        })
    }

    /// Compiled rules for a model snapshot (compile errors make the rules
    /// inactive, as in the reference server).
    pub fn compiled(&self, model: &Model, cube: &Cube) -> Arc<std::result::Result<Compiled, RuleError>> {
        // Compiled rules depend on the rule text (fixed per CubeRules) and the
        // structure of the dimensions they resolve: reuse them while that
        // structure is unchanged.
        let key = |c: &std::result::Result<Compiled, RuleError>| match c {
            Ok(c) => rules_structure(model, cube, c),
            Err(_) => model.generation ^ GENERATION_DOMAIN,
        };
        if let Some((k, c)) = self.compiled.read().as_ref() {
            if *k == key(c) {
                return c.clone();
            }
        }
        let c = Arc::new(compile(&self.text, model, cube));
        if stats::tracing() {
            if let Ok(compiled) = c.as_ref() {
                for s in describe(cube, compiled) {
                    crate::diag!(
                        "[rules] {} line {}: {:?}{}{}",
                        cube.name(),
                        s.line,
                        s.sparsity,
                        if s.kernel { ", kernel" } else { "" },
                        if s.reads_own_cube { ", reads its own cube" } else { "" }
                    );
                }
            }
        }
        *self.compiled.write() = Some((key(&c), c.clone()));
        c
    }

    /// The compiled rules at hand, whatever structure they were compiled
    /// for (what they read by name is the same): for following rules from
    /// cube to cube without validating each one.
    pub(super) fn any_compiled(&self, model: &Model, cube: &Cube) -> Arc<std::result::Result<Compiled, RuleError>> {
        if let Some((_, c)) = self.compiled.read().as_ref() {
            return c.clone();
        }
        let c = Arc::new(compile(&self.text, model, cube));
        // Not validated: `compiled` computes the key when it is asked.
        *self.compiled.write() = Some((UNVALIDATED, c.clone()));
        c
    }
}

/// The key of compiled rules whose structure has not been worked out.
pub(super) const UNVALIDATED: u64 = 0x5EED_0000_0000_0001;

// ---------------------------------------------------------------------------
// Compilation
// ---------------------------------------------------------------------------

impl Compiled {
    pub(super) fn walked(&self) -> (u64, u64, u64) {
        let at = |i: usize| self.walked[i].load(std::sync::atomic::Ordering::Relaxed);
        (at(0), at(1), at(2))
    }

    pub(super) fn waited(&self) -> u64 {
        self.waited.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(super) fn note_waited(&self, leaves: u64) {
        self.waited.fetch_add(leaves, std::sync::atomic::Ordering::Relaxed);
    }

    /// Notes leaves walked under a small total. (What was seen long ago
    /// counts for less: past a million leaves the counts are halved.)
    pub(super) fn note_walked(&self, leaves: u64, empty: u64, ns: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        if self.walked[0].fetch_add(leaves, Relaxed) > 1 << 20 {
            for n in &self.walked {
                n.store(n.load(Relaxed) / 2, Relaxed);
            }
        }
        self.walked[1].fetch_add(empty, Relaxed);
        self.walked[2].fetch_add(ns, Relaxed);
    }
}

impl Compiled {
    /// Whether the rules have no statement: no cell is given a value by
    /// them (a text of feeders alone, or of comments).
    pub(crate) fn calculates_nothing(&self) -> bool {
        self.statements.is_empty()
    }
}

#[derive(Debug)]
pub struct Compiled {
    pub(super) statements: Vec<CStmt>,
    /// Whether the sparsity of a statement hangs on a condition that reads
    /// cells (see `at_zero`).
    pub(super) cell_conditions: bool,
    /// Which statements can hold a cell, by its element at one position
    /// (rules with many statements).
    pub(super) index: Option<StatementIndex>,
    /// Whether any statement can apply to leaf numeric cells.
    pub(super) leaf_rules: bool,
    /// Cubes read through `DB` with a literal name (`None`: a cube name is
    /// computed, so any cube may be read).
    pub(super) deps: Option<Vec<String>>,
    /// Dimensions named literally in element and attribute functions
    /// (`None`: a dimension name is computed).
    pub(super) dims_read: Option<Vec<String>>,
    /// The leaves that were walked under small totals of the cube: how
    /// many, how many of them empty, and the time they took (ns). Of the
    /// rules, for as long as they are these: what the kernels of one read
    /// find is known to those of the next (see `Kernel::walk_pays`).
    walked: [std::sync::atomic::AtomicU64; 3],
    /// Such leaves that waited for a total of another cube asked for.
    waited: std::sync::atomic::AtomicU64,
    /// See `incremental_positions` (worked out on first use).
    pub(super) incremental: std::sync::OnceLock<Option<Vec<usize>>>,
    /// `UNDEFVALS`: a zero a rule gives is a value, not an empty cell.
    pub undefvals: bool,
    /// The elements the statements name at each position (worked out on
    /// first use; of the statements alone, so read without a lock).
    pub(super) named_at: std::sync::OnceLock<Vec<FxHashSet<ElementId>>>,
    /// What `covering` found, by the cell with its leaves that no statement
    /// names put together (see `covering`), striped by that cell. (One
    /// mutex, held over the masking and the lookup, was taken by every
    /// reader of the cube: 2 to 3 million answers a second from 2 threads
    /// to 12 alike; striped, 14 to 20 million from 8 or 12.)
    pub(super) covered: crate::striped::Striped<CoveredMemo>,
    /// The longest row of operators in the rules (see
    /// `Compiled::stack_room`).
    pub(super) tallest: usize,
}

impl Compiled {
    /// The stack an evaluation of these rules keeps free before it starts,
    /// and the piece it is given when there is less. The expressions are
    /// walked a call per level in many places (the kernels' index of an
    /// expression, the checks of what it reads, the evaluators), not all
    /// of them asking for room as they go: a row of operators at the limit,
    /// read for a total through the kernels on a thread of a request's
    /// stack (or less), ran off it, which ends the server. So the room
    /// follows the rules' longest row, as their compilation's does.
    pub(super) fn stack_room(&self) -> (usize, usize) {
        if self.tallest <= ROW_ON_THE_STACK {
            return (crate::PART_ROOM, crate::PART_PIECE);
        }
        let room = (self.tallest * EVAL_STACK_PER_OPERATOR).max(crate::PART_ROOM);
        (room, room * 2)
    }
}

/// The stack an evaluation keeps for each operator of the rules' longest
/// row (see `Compiled::stack_room`): an unoptimized build's frames are
/// several times an optimized one's.
pub(super) const EVAL_STACK_PER_OPERATOR: usize = if cfg!(debug_assertions) { 16 * 1024 } else { 4 * 1024 };

/// One stripe of `Compiled::covered`: the answers by masked cell for one
/// structure of the cube's dimensions.
#[derive(Default, Debug)]
pub(super) struct CoveredMemo {
    pub(super) structure: u64,
    pub(super) answers: FxHashMap<Box<[ElementId]>, CoveredAt>,
}

/// `Covered` with the statement by its place.
#[derive(Clone, Copy, Debug)]
pub(super) enum CoveredAt {
    Stored,
    Statement(u32),
    Partly(usize),
}

/// Answers `covering` keeps before it starts afresh (each stripe its
/// share).
pub(super) const COVERED_MEMO: usize = 1 << 16;
/// Stands for every leaf no statement names, in a masked cell.
pub(super) const UNNAMED_LEAF: ElementId = ElementId::MAX;

impl Compiled {
    /// The elements at a dimension position that the statements name, or
    /// `None` when a statement does not restrict that position (it may give
    /// any element's cells). Cells at other elements are never calculated.
    pub fn area_elements(&self, pos: usize) -> Option<Vec<ElementId>> {
        let mut out = Vec::new();
        for s in &self.statements {
            out.extend(s.area.iter().find(|(p, _)| *p == pos)?.1.iter().copied());
        }
        out.sort_unstable();
        out.dedup();
        Some(out)
    }

    /// Cubes the rules read (`None`: any cube may be read).
    pub(crate) fn dependencies(&self) -> Option<&[String]> {
        self.deps.as_deref()
    }

    /// The statements whose area holds the cell, in the order they are
    /// written.
    pub(super) fn matching<'a>(&'a self, coords: &'a [ElementId]) -> impl Iterator<Item = &'a CStmt> + 'a {
        // Indexed: the statements naming the cell's element at the indexed
        // position, merged with those that leave the position open.
        let (mut named, mut open): (&[u32], &[u32]) = match &self.index {
            Some(ix) => (ix.by_element.get(&coords[ix.pos]).map_or(&[][..], Vec::as_slice), &ix.open),
            None => (&[], &[]),
        };
        let indexed = self.index.is_some();
        let mut next = 0usize;
        std::iter::from_fn(move || loop {
            let i = if indexed {
                match (named.first(), open.first()) {
                    (None, None) => return None,
                    (Some(x), Some(y)) if x < y => {
                        named = &named[1..];
                        *x as usize
                    }
                    (Some(x), None) => {
                        named = &named[1..];
                        *x as usize
                    }
                    (_, Some(y)) => {
                        open = &open[1..];
                        *y as usize
                    }
                }
            } else {
                if next >= self.statements.len() {
                    return None;
                }
                next += 1;
                next - 1
            };
            let s = &self.statements[i];
            if area_matches(s, coords) {
                return Some(s);
            }
        })
    }
}

impl Compiled {
    /// The statements whose area can overlap a region, in the order they
    /// are written: with an index and a region that names its elements at
    /// the indexed position, those naming one of them and those leaving
    /// the position open; every statement otherwise.
    pub(super) fn overlapping(&self, region: &Region) -> Vec<u32> {
        if let Some(ix) = &self.index {
            if let Some(ids) = region[ix.pos].as_ref().filter(|ids| ids.len() <= ix.by_element.len()) {
                let mut out: Vec<u32> = ix.open.clone();
                for id in ids.iter() {
                    if let Some(list) = ix.by_element.get(id) {
                        out.extend_from_slice(list);
                    }
                }
                out.sort_unstable();
                out.dedup();
                return out;
            }
        }
        (0..self.statements.len() as u32).collect()
    }
}

/// See [`Compiled::matching`].
#[derive(Debug)]
pub(super) struct StatementIndex {
    /// The dimension position the statements are indexed by.
    pub(super) pos: usize,
    /// Per element at that position: the statements whose area names it.
    pub(super) by_element: FxHashMap<ElementId, Vec<u32>>,
    /// The statements whose area leaves the position open.
    pub(super) open: Vec<u32>,
}

/// Rules with fewer statements are walked as they are.
pub(super) const INDEXED_STATEMENTS: usize = 16;

/// An index of the statements by the position most of them name elements
/// of, when that narrows the statements a cell has to be tested against.
pub(super) fn index_statements(statements: &[CStmt]) -> Option<StatementIndex> {
    if statements.len() < INDEXED_STATEMENTS || !tuning::STATEMENT_INDEX.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let mut naming: FxHashMap<usize, usize> = FxHashMap::default();
    for s in statements {
        for (p, _) in &s.area {
            *naming.entry(*p).or_default() += 1;
        }
    }
    let (pos, count) = naming.into_iter().max_by_key(|(p, n)| (*n, std::cmp::Reverse(*p)))?;
    if count * 2 < statements.len() {
        return None;
    }
    let mut by_element: FxHashMap<ElementId, Vec<u32>> = FxHashMap::default();
    let mut open = Vec::new();
    for (i, s) in statements.iter().enumerate() {
        match s.area.iter().find(|(p, _)| *p == pos) {
            Some((_, ids)) => {
                for id in ids {
                    let list = by_element.entry(*id).or_default();
                    if list.last() != Some(&(i as u32)) {
                        list.push(i as u32);
                    }
                }
            }
            None => open.push(i as u32),
        }
    }
    Some(StatementIndex { pos, by_element, open })
}

#[derive(Debug)]
pub(super) struct CStmt {
    /// Per constrained dimension position: allowed element ids.
    pub(super) area: Vec<(usize, Vec<ElementId>)>,
    pub(super) qualifier: Qualifier,
    pub(super) expr: CExpr,
    pub(super) support: Support,
    /// Every cell the expression reads (whatever the conditions): where a
    /// change can change its value.
    pub(super) reads: Support,
    /// The expression as a sum of terms linear in cell references, when it
    /// is one (consolidations of it need no leaves).
    pub(super) linear: Option<Vec<Term>>,
    /// `IF(c, a, b)` with `b` linear and `c` able to hold only on cells
    /// that can be listed (see `piecewise_plan`).
    pub(super) piecewise: Option<Box<Piecewise>>,
    /// Whether the expression holds a `STET` or a `CONTINUE`: only then can
    /// the statement leave a cell of its area to the statements after it
    /// or to the stored value.
    pub(super) passes: bool,
    /// Whether every leaf of its area is its own: a statement for leaves,
    /// naming one position, that hands no cell on (no `CONTINUE`; `STET`
    /// leaves the cell as stored, which is no later statement's either).
    /// The statements after it then have none of those cells (see
    /// `nonzero_keys_uncached`).
    pub(super) takes_all: bool,
    /// Whether a kernel works a leaf of the statement out from stored
    /// cells, values per element and numbers alone (see `settled`): such a
    /// leaf is never remembered, and is not looked for among those that are.
    pub(super) settled: bool,
    /// Whether it reads its own cube by name (`DB('Ledger', ..)` in the
    /// rules of Ledger): a cell of another month, as a balance carried
    /// forward reads the one before; or leads round from one such to
    /// another (see `mark_chains`). The kernels keep such cells apart (see
    /// `Kernel::chain`).
    pub(super) chained: bool,
    pub(super) line: usize,
}

/// Whether a kernel evaluating the expression at a leaf reads no cell a
/// rule may give, none of another cube and nothing through the general
/// evaluation, and cannot go on to another statement. (Asked once the
/// plain references are marked.)
fn settled(e: &CExpr) -> bool {
    match e {
        CExpr::Num(_) | CExpr::Stet | CExpr::PerElement(..) => true,
        CExpr::Cell(_, how) => how.plain,
        CExpr::Neg(x) | CExpr::Not(x) => settled(x),
        CExpr::Bin(Op::Concat | Op::SEq | Op::SNe | Op::SLt | Op::SGt | Op::SLe | Op::SGe, ..) => false,
        CExpr::Bin(_, a, b) => settled(a) && settled(b),
        CExpr::Call(f, args) => {
            let known = (f.kind == FuncKind::If && args.len() == 3)
                || f.numeric.is_some_and(|(_, takes)| args.len() <= takes as usize);
            known && args.iter().all(settled)
        }
        _ => false,
    }
}

/// A statement `IF(c, a, b)`: where `c` can hold, and `b` (linear).
#[derive(Debug)]
pub(super) struct Piecewise {
    pub(super) holds: Support,
    pub(super) base: Vec<Term>,
    pub(super) base_expr: CExpr,
}

impl Piecewise {
    pub(super) fn of(e: &CExpr, dims: &[Arc<Dimension>]) -> Option<Box<Piecewise>> {
        let CExpr::Call(f, args) = e else { return None };
        if f != "IF" || args.len() != 3 || may_pass(e) {
            return None;
        }
        let holds = condition(&args[0]);
        if matches!(holds, Support::All) {
            return None;
        }
        // (Where `b` is 0 the statement is non-zero only where `c` holds:
        // its cells are listed and summed together, cheaper than one by one.)
        // Nor where `b` is bounded by cells of this cube (`['Price']`): then
        // the statement's cells are listed with the others and evaluated
        // together, where this form would evaluate those of `c` one by one
        // (a condition on units over a million cells: 4.3 s against 0.17).
        fn by_own_cells(s: &Support) -> bool {
            match s {
                Support::Empty | Support::Stored => true,
                Support::Gen(gens) => gens.iter().all(|g| match g {
                    Gen::Same(_) => true,
                    Gen::Bounded(inner) => by_own_cells(inner),
                    Gen::Other { .. } => false,
                }),
                Support::Inter(parts) => parts.iter().any(by_own_cells),
                _ => false,
            }
        }
        if by_own_cells(&support(&args[2])) {
            return None;
        }
        let base = linear(&args[2], dims)?;
        Some(Box::new(Piecewise { holds, base, base_expr: args[2].clone() }))
    }
}

/// Whether an expression holds a `STET` or a `CONTINUE` anywhere.
pub(super) fn may_pass(e: &CExpr) -> bool {
    match e {
        CExpr::Stet | CExpr::Continue => true,
        CExpr::Num(_) | CExpr::Str(_) | CExpr::Cell(..) | CExpr::DimElem(_) | CExpr::ConsolidateChildren(_) => false,
        CExpr::Neg(a) | CExpr::Not(a) | CExpr::PerElement(_, _, a) => may_pass(a),
        CExpr::Bin(_, a, b) => may_pass(a) || may_pass(b),
        CExpr::Db(cube, args) => may_pass(cube) || args.iter().any(may_pass),
        CExpr::Call(_, args) | CExpr::Consolidated(_, args) => args.iter().any(may_pass),
    }
}

/// A term of a linear statement: `coef * factor * cell`.
#[derive(Debug, Clone)]
pub(super) struct Term {
    pub(super) coef: f64,
    /// An expression over dimension elements only, and the positions it
    /// reads.
    pub(super) factor: Option<(CExpr, Vec<usize>)>,
    /// A reference to leaves of the same cube (substituted positions).
    pub(super) cell: Option<Vec<(usize, ElementId)>>,
    /// A `DB` reference to another cube: its name, and for each of its
    /// positions this cube's position passed through or an element name.
    pub(super) db: Option<Arc<(String, Vec<LinearArg>)>>,
}

/// An argument of a `DB` reference in a linear statement.
#[derive(Debug, Clone)]
pub(super) enum LinearArg {
    Pos(usize),
    Name(String),
}

/// What a `Consolidated...` function works out over the leaf cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConsKind {
    Avg,
    Count,
    Min,
    Max,
    /// The distinct elements of one dimension (named before the cube).
    CountUnique,
}

/// How a cell reference is read.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CellRef {
    /// No leaf statement can apply to the referenced leaf cells (they are
    /// read from the store).
    pub(super) plain: bool,
    /// A `DB`: an element of another hierarchy than the cell's total takes
    /// its place. (A `[...]` keeps the total: see `Dimension::meets`.)
    pub(super) whole: bool,
}

#[derive(Debug, Clone)]
pub(super) enum CExpr {
    Num(f64),
    Str(String),
    /// `[...]`: the substituted positions.
    Cell(Vec<(usize, ElementId)>, CellRef),
    DimElem(usize),
    Neg(Box<CExpr>),
    Not(Box<CExpr>),
    Bin(Op, Box<CExpr>, Box<CExpr>),
    Db(Box<CExpr>, Vec<CExpr>),
    /// A function of `FUNCTIONS`, found when the rules were compiled.
    Call(Func, Vec<CExpr>),
    /// `ConsolidateChildren('dim', ...)`: dimension positions.
    ConsolidateChildren(Vec<usize>),
    /// `ConsolidatedAvg(flag, cube, elements...)` and its kin: a figure over
    /// the leaf cells under a cell.
    Consolidated(ConsKind, Vec<CExpr>),
    /// An expression with functions that reads the elements of one position
    /// only (attributes, indexes, structure): its id and that position. Its
    /// value is worked out once per element during an evaluation.
    PerElement(u64, usize, Box<CExpr>),
    Stet,
    Continue,
}

/// Where a leaf statement can be non-zero.
#[derive(Debug, Clone)]
pub(super) enum Support {
    Empty,
    /// Unknown: any leaf of the area.
    All,
    /// The stored value of the cell itself (`STET`).
    Stored,
    Gen(Vec<Gen>),
    /// Non-zero only where every part is (`IF(a & b, v, ...)`).
    Inter(Vec<Support>),
    /// A condition over dimension elements: true where the expression,
    /// evaluated with these positions' elements, is non-zero. It reads no
    /// cell data, but for one made by `at_zero`, which reads cells of other
    /// cubes named by those elements (see `reads_cells`).
    Pred {
        positions: Vec<usize>,
        expr: Arc<CExpr>,
        /// Whether it reads cells (one made by `at_zero`).
        cells: bool,
    },
}

#[derive(Debug, Clone)]
pub(super) enum Gen {
    /// Non-zero wherever the same cube is non-zero with these coordinates
    /// substituted.
    Same(Vec<(usize, ElementId)>),
    /// Non-zero wherever another cube is non-zero (DB with element names or
    /// `!dim` arguments).
    Other { cube: String, args: Vec<DbArg> },
    /// Non-zero where a nested support is (keeps intersections inside unions).
    Bounded(Box<Support>),
}

#[derive(Debug, Clone)]
pub(super) enum DbArg {
    Lit(String),
    /// `!dim`: position in the rule's cube.
    Dim(usize),
    /// An expression that reads the elements of one position only (a
    /// shifted period, an attribute): each element there leads to one
    /// source element.
    Map {
        pos: usize,
        expr: Arc<CExpr>,
    },
    /// Any other expression: the source position is not constrained.
    Any,
}

/// A rule function, found by its name once, when the rules are compiled:
/// an evaluation goes by what kind it is, not through the names again.
#[derive(Clone, Copy)]
pub(super) struct Func {
    name: &'static str,
    pub(super) kind: FuncKind,
    /// A function of numbers alone (see `scalar::numeric`) and how many it
    /// takes: what a kernel calls, with no name looked up per cell.
    pub(super) numeric: Option<(crate::scalar::NumFn, u8)>,
}

/// How a rule function is worked out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FuncKind {
    If,
    /// `ATTRS` / `ATTRN`: whether a number is asked for.
    Attribute {
        number: bool,
    },
    /// A cell of an attribute cube that rules can give: `DB` without the
    /// cube's name, the dimension's in its place.
    AttributeCell,
    TabDim,
    DNext,
    DnLev,
    /// A function of a dimension's elements, shared with processes.
    Element(crate::dimension::ElementFn),
    IsLeaf,
    /// A function of its arguments alone (`scalar`), shared with processes.
    Scalar,
    /// One the compiler turns into something else, or the evaluation does
    /// not know: an error there, as before.
    Other,
}

impl Func {
    pub(super) const IF: Func = Func { name: "IF", kind: FuncKind::If, numeric: None };

    /// The function of a name (in upper case, as the parser gives it).
    pub(super) fn named(name: &str) -> Option<Func> {
        let name = *FUNCTIONS.iter().find(|f| **f == name)?;
        let kind = match name {
            "IF" => FuncKind::If,
            "ATTRS" => FuncKind::Attribute { number: false },
            "ATTRN" => FuncKind::Attribute { number: true },
            "TABDIM" => FuncKind::TabDim,
            "DNEXT" => FuncKind::DNext,
            "DNLEV" => FuncKind::DnLev,
            "ISLEAF" => FuncKind::IsLeaf,
            // (In the order the evaluation tried them.)
            name => match crate::dimension::ElementFn::named(name) {
                Some(f) => FuncKind::Element(f),
                None if crate::scalar::signature(name).is_some() => FuncKind::Scalar,
                None => FuncKind::Other,
            },
        };
        let numeric = crate::scalar::numeric(name)
            .and_then(|f| crate::scalar::signature(name).map(|(takes, _)| (f, takes.len() as u8)));
        Some(Func { name, kind, numeric })
    }

    pub(super) fn as_str(&self) -> &'static str {
        self.name
    }

    /// The function where rules can give the attribute it reads: not fixed
    /// for an element (the rules read cells), so under a name that nothing
    /// that knows `ATTRS` and `ATTRN` by theirs takes it for them.
    pub(super) fn ruled(self) -> Func {
        match self.kind {
            FuncKind::Attribute { number } => {
                Func { name: if number { "ATTRN of rules" } else { "ATTRS of rules" }, kind: self.kind, numeric: None }
            }
            _ => Func { name: "DB of rules", kind: FuncKind::AttributeCell, numeric: None },
        }
    }

    /// Whether it reads an attribute rules can give.
    pub(super) fn is_ruled(self) -> bool {
        self.name.ends_with(" of rules")
    }

    /// Whether what it gives is fixed for the elements it is given.
    pub(super) fn of_elements(self) -> bool {
        self.kind != FuncKind::IsLeaf && !self.is_ruled()
    }
}

impl std::fmt::Debug for Func {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

impl std::fmt::Display for Func {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

impl PartialEq<str> for Func {
    fn eq(&self, other: &str) -> bool {
        self.name == other
    }
}

impl PartialEq<&str> for Func {
    fn eq(&self, other: &&str) -> bool {
        self.name == *other
    }
}

pub(super) const FUNCTIONS: &[&str] = &[
    "IF",
    "ABS",
    "ROUND",
    "ROUNDP",
    "INT",
    "MOD",
    "SQRT",
    "LN",
    "EXP",
    "LOG",
    "MIN",
    "MAX",
    "SIGN",
    "STR",
    "NUMBR",
    "SUBST",
    "SCAN",
    "LONG",
    "TRIM",
    "UPPER",
    "LOWER",
    "CAPIT",
    "CHAR",
    "CODE",
    "FILL",
    "DELET",
    "INSRT",
    "ATTRS",
    "ATTRN",
    "ELLEV",
    "ELPAR",
    "ELPARN",
    "ELCOMP",
    "ELCOMPN",
    "ELISANC",
    "ELISPAR",
    "ELISCOMP",
    "ELWEIGHT",
    "DIMIX",
    "DIMNM",
    "DIMSIZ",
    "DTYPE",
    "ISLEAF",
    "DB",
    "ISUND",
    "UNDEF",
    "CONSOLIDATECHILDREN",
    "CONSOLIDATEDAVG",
    "CONSOLIDATEDCOUNT",
    "CONSOLIDATEDMIN",
    "CONSOLIDATEDMAX",
    "CONSOLIDATEDCOUNTUNIQUE",
    "DAYNO",
    "DATE",
    "DATES",
    "DAY",
    "MONTH",
    "YEAR",
    "TIMST",
    "SIN",
    "COS",
    "TAN",
    "ASIN",
    "ACOS",
    "ATAN",
    "FV",
    "PV",
    "PAYMT",
    "CODEW",
    "CHARW",
    "TIMVL",
    "NOW",
    "TODAY",
    "TIME",
    "TABDIM",
    "DNEXT",
    "DNLEV",
];

pub(super) struct Compiler<'a> {
    pub(super) model: &'a Model,
    /// The cube the rules belong to.
    pub(super) cube: &'a str,
    pub(super) dims: Vec<Arc<Dimension>>,
    pub(super) deps: Option<Vec<String>>,
}

/// An element as a cell's address names it (an area, `DB`): of the default
/// hierarchy, `Hierarchy:Element`, a leaf of another hierarchy, or the one
/// consolidation of the others with that name.
pub(super) fn lookup(dim: &Dimension, name: &str) -> Option<ElementId> {
    lookup_leaf(dim, name).or_else(|| dim.only_consolidation(name))
}

/// As [`lookup`], without the consolidations of other hierarchies.
pub(super) fn lookup_leaf(dim: &Dimension, name: &str) -> Option<ElementId> {
    lookup_own(dim, name).or_else(|| dim.other_leaf(name))
}

/// An element of the default hierarchy, or `Hierarchy:Element`.
pub(super) fn lookup_own(dim: &Dimension, name: &str) -> Option<ElementId> {
    let h = dim.default_hierarchy().or_else(|| dim.hierarchies().next())?;
    if let Ok(id) = dim.lookup_in(h, name) {
        return Some(id);
    }
    // The reference server `Hierarchy:Element` names address alternate
    // hierarchies; `:Element` (an empty hierarchy name, e.g. from an empty
    // attribute) is the default hierarchy's.
    let (hier, elem) = name.split_once(':')?;
    let in_h = if hier.trim().is_empty() { h } else { dim.hierarchy(hier.trim())? };
    dim.lookup_in(in_h, elem.trim()).ok()
}

impl Compiler<'_> {
    pub(super) fn dim_pos(&self, name: &str, line: usize) -> std::result::Result<usize, RuleError> {
        self.dims
            .iter()
            .position(|d| NameKey::new(d.name()) == NameKey::new(name))
            .ok_or_else(|| RuleError { line, message: format!("Dimension not found \"{name}\"") })
    }

    /// Resolves an element reference to (position, ids).
    pub(super) fn elem_ref(&self, r: &ElemRef, line: usize) -> std::result::Result<(usize, Vec<ElementId>), RuleError> {
        let pos = match &r.dim {
            Some(d) => self.dim_pos(d, line)?,
            None => {
                let first = &r.elems[0];
                let found = |by: fn(&Dimension, &str) -> Option<ElementId>| -> Vec<usize> {
                    (0..self.dims.len()).filter(|p| by(&self.dims[*p], first).is_some()).collect()
                };
                let mut hits = found(lookup_own);
                if hits.is_empty() {
                    hits = found(lookup);
                }
                match hits.as_slice() {
                    [p] => *p,
                    [] => return Err(RuleError { line, message: format!("Element not found \"{first}\"") }),
                    _ => {
                        return Err(RuleError {
                            line,
                            message: format!("Element \"{first}\" is ambiguous; qualify it with its dimension"),
                        })
                    }
                }
            }
        };
        let dim = &self.dims[pos];
        let found = |e: &str| match &r.hierarchy {
            Some(h) => dim.lookup_in(dim.hierarchy(h.trim())?, e).ok(),
            None => lookup(dim, e),
        };
        let mut ids = Vec::with_capacity(r.elems.len());
        for e in &r.elems {
            ids.push(found(e).ok_or_else(|| RuleError { line, message: format!("Element not found \"{e}\"") })?);
        }
        Ok((pos, ids))
    }

    /// Whether rules can give the attribute a function reads (the cube of
    /// those rules is one these depend on).
    fn ruled_attribute(&mut self, func: Func, args: &[CExpr]) -> bool {
        if !matches!(func.kind, FuncKind::Attribute { .. }) || !self.model.has_attribute_rules() {
            return false;
        }
        // (A dimension that is computed: any.)
        let Some(CExpr::Str(dim)) = args.first() else {
            self.deps = None;
            return true;
        };
        let dim = dim.split(':').next().unwrap_or(dim).trim();
        let Ok(d) = self.model.dimension(dim) else { return false };
        let attribute = match args.get(2) {
            Some(CExpr::Str(a)) => Some(a.as_str()),
            _ => None,
        };
        let ruled = self.model.rules_of_attribute(d, attribute).is_some();
        if let (true, Some(deps)) = (ruled, self.deps.as_mut()) {
            deps.push(format!("{}{}", crate::cube::ATTRIBUTES_PREFIX, d.name()));
        }
        ruled
    }

    /// A cell of an attribute cube, where rules can give it.
    fn ruled_cell(&self, cube: &CExpr, args: &[CExpr]) -> Option<CExpr> {
        let CExpr::Str(name) = cube else { return None };
        let [element, attribute] = args else { return None };
        let d = self.model.cube(name).ok()?.attribute_dimension()?;
        let named = match attribute {
            CExpr::Str(a) => Some(a.as_str()),
            _ => None,
        };
        self.model.rules_of_attribute(self.model.dimension(d).ok()?, named)?;
        let args = vec![CExpr::Str(d.to_string()), element.clone(), attribute.clone()];
        Some(CExpr::Call(Func::named("DB")?.ruled(), args))
    }

    /// The substitutions of a `DB` on the rules' own cube whose arguments
    /// are element names or the same position's `!dim`.
    pub(super) fn own_reference(&self, args: &[CExpr]) -> Option<Vec<(usize, ElementId)>> {
        let mut subst = Vec::new();
        for (i, a) in args.iter().enumerate() {
            match a {
                CExpr::DimElem(p) if *p == i => {}
                CExpr::Str(name) => subst.push((i, lookup(&self.dims[i], name)?)),
                _ => return None,
            }
        }
        Some(subst)
    }

    pub(super) fn expr(&mut self, e: &RExpr, line: usize) -> std::result::Result<CExpr, RuleError> {
        Ok(match e {
            RExpr::Num(n) => CExpr::Num(*n),
            RExpr::Str(s) => CExpr::Str(s.clone()),
            RExpr::Cell(refs) => {
                let mut subst = Vec::new();
                for r in refs {
                    let (p, ids) = self.elem_ref(r, line)?;
                    // (A dimension named twice: its last element is read,
                    // as on the reference server, which takes such a
                    // reference where it refuses such an area.)
                    subst.push((p, ids[0]));
                }
                CExpr::Cell(subst, CellRef::default())
            }
            RExpr::DimElem(d) => CExpr::DimElem(self.dim_pos(d, line)?),
            RExpr::Neg(x) => CExpr::Neg(Box::new(self.expr(x, line)?)),
            RExpr::Not(x) => CExpr::Not(Box::new(self.expr(x, line)?)),
            RExpr::Bin(op, a, b) => {
                let (a, b) = (self.expr(a, line)?, self.expr(b, line)?);
                check_operands(*op, &a, &b).map_err(|message| RuleError { line, message })?;
                CExpr::Bin(*op, Box::new(a), Box::new(b))
            }
            RExpr::Stet => CExpr::Stet,
            RExpr::Continue => CExpr::Continue,
            RExpr::Call(name, args) if per_hierarchy(name).is_some() => {
                let (of, takes) = per_hierarchy(name).expect("checked");
                if args.len() != takes {
                    let message = format!("{name} takes {takes} arguments, {} given", args.len());
                    return Err(RuleError { line, message });
                }
                // (No hierarchy named: the default one.)
                let (dim, hierarchy) = (&args[0], &args[1]);
                let of_it = match hierarchy {
                    RExpr::Str(h) if h.trim().is_empty() => dim.clone(),
                    h => {
                        let colon =
                            Box::new(RExpr::Bin(Op::Concat, Box::new(dim.clone()), Box::new(RExpr::Str(":".into()))));
                        RExpr::Bin(Op::Concat, colon, Box::new(h.clone()))
                    }
                };
                let mut rest = vec![of_it];
                rest.extend(args[2..].iter().cloned());
                if name == "ELEMENTFIRST" {
                    rest.push(RExpr::Str(String::new()));
                }
                return self.expr(&RExpr::Call(of.into(), rest), line);
            }
            RExpr::Call(name, args) => {
                let Some(func) = Func::named(name) else {
                    return Err(RuleError { line, message: format!("Unknown function \"{name}\"") });
                };
                if name == "CONSOLIDATECHILDREN" {
                    let mut ps = Vec::with_capacity(args.len());
                    for a in args {
                        let RExpr::Str(d) = a else {
                            return Err(RuleError {
                                line,
                                message: "ConsolidateChildren takes dimension names".into(),
                            });
                        };
                        ps.push(self.dim_pos(d, line)?);
                    }
                    return Ok(CExpr::ConsolidateChildren(ps));
                }
                let args = args.iter().map(|a| self.expr(a, line)).collect::<std::result::Result<Vec<_>, _>>()?;
                let kind = match name.as_str() {
                    "CONSOLIDATEDAVG" => Some(ConsKind::Avg),
                    "CONSOLIDATEDCOUNT" => Some(ConsKind::Count),
                    "CONSOLIDATEDMIN" => Some(ConsKind::Min),
                    "CONSOLIDATEDMAX" => Some(ConsKind::Max),
                    "CONSOLIDATEDCOUNTUNIQUE" => Some(ConsKind::CountUnique),
                    _ => None,
                };
                if let Some(kind) = kind {
                    // (flag, [dimension,] cube, elements...)
                    let at = if kind == ConsKind::CountUnique { 2 } else { 1 };
                    match args.get(at) {
                        Some(CExpr::Str(c)) => {
                            // (A cube not there yet too: made, it changes what
                            // the rules compile to.)
                            if let Some(d) = self.deps.as_mut() {
                                d.push(self.model.cube(c).map_or_else(|_| c.clone(), |t| t.name().to_string()));
                            }
                        }
                        Some(_) => self.deps = None,
                        None => return Err(RuleError { line, message: format!("{name} needs a cube name") }),
                    }
                    return Ok(CExpr::Consolidated(kind, args));
                }
                if name == "DB" {
                    let Some((cube, mut rest)) = args.split_first() else {
                        return Err(RuleError { line, message: "DB needs a cube name".into() });
                    };
                    match cube {
                        CExpr::Str(c) => {
                            // Like the reference server, a reference to a cube that does not exist
                            // compiles and reads as empty. It is a cube the rules read all the
                            // same: made, the rules are compiled again and read it. (It was
                            // left out of what they read, and rules compiled while it was
                            // missing read 0 from it after it was made.)
                            let Ok(target) = self.model.cube(c) else {
                                if let Some(d) = self.deps.as_mut() {
                                    d.push(c.clone());
                                }
                                return Ok(CExpr::Num(0.0));
                            };
                            // As on the reference server: too few elements compile and read
                            // as empty, those past the cube's last dimension are passed over.
                            // (Read all the same: its dimensions changed, the rules compile
                            // again.)
                            if rest.len() < target.dimensions().len() {
                                if let Some(d) = self.deps.as_mut() {
                                    d.push(target.name().to_string());
                                }
                                return Ok(CExpr::Num(0.0));
                            }
                            rest = &rest[..target.dimensions().len()];
                            // The rules' own cube with every other position
                            // kept: the same as a `[...]` reference.
                            if NameKey::new(target.name()) == NameKey::new(self.cube) {
                                if let Some(subst) = self.own_reference(rest) {
                                    return Ok(CExpr::Cell(subst, CellRef { plain: false, whole: true }));
                                }
                            }
                            if let Some(d) = self.deps.as_mut() {
                                d.push(target.name().to_string());
                            }
                        }
                        _ => self.deps = None,
                    }
                    match self.ruled_cell(cube, rest) {
                        Some(e) => e,
                        None => CExpr::Db(Box::new(cube.clone()), rest.to_vec()),
                    }
                } else if name == "ISUND" && matches!(args.as_slice(), [CExpr::Call(f, _)] if *f == "UNDEF") {
                    // (`UNDEF` itself is 0 in a rule: see scalar.rs.)
                    CExpr::Num(1.0)
                } else {
                    check_arguments(name, &args).map_err(|message| RuleError { line, message })?;
                    CExpr::Call(if self.ruled_attribute(func, &args) { func.ruled() } else { func }, args)
                }
            }
        })
    }
}

/// The element functions that take a hierarchy of its own: the function
/// asked of `Dimension:Hierarchy`, and how many arguments they take.
fn per_hierarchy(name: &str) -> Option<(&'static str, usize)> {
    Some(match name {
        "ELEMENTLEVEL" => ("ELLEV", 3),
        "ELEMENTCOMPONENT" => ("ELCOMP", 4),
        "ELEMENTCOMPONENTCOUNT" => ("ELCOMPN", 3),
        "ELEMENTPARENT" => ("ELPAR", 4),
        "ELEMENTPARENTCOUNT" => ("ELPARN", 3),
        "ELEMENTINDEX" => ("DIMIX", 3),
        "ELEMENTNAME" => ("DIMNM", 3),
        "ELEMENTNEXT" => ("DNEXT", 3),
        "ELEMENTFIRST" => ("DNEXT", 2),
        "ELEMENTTYPE" => ("DTYPE", 3),
        "ELEMENTCOUNT" => ("DIMSIZ", 2),
        "ELEMENTISANCESTOR" => ("ELISANC", 4),
        "ELEMENTISPARENT" => ("ELISPAR", 4),
        "ELEMENTISCOMPONENT" => ("ELISCOMP", 4),
        "ELEMENTWEIGHT" => ("ELWEIGHT", 4),
        "ELEMENTATTRN" => ("ATTRN", 4),
        "ELEMENTATTRS" => ("ATTRS", 4),
        "LEVELCOUNT" => ("DNLEV", 2),
        _ => return None,
    })
}

/// How many arguments a function takes, as on the reference server (`None`:
/// not checked).
fn arguments(name: &str) -> Option<(usize, usize)> {
    Some(match name {
        "TODAY" => (0, 1),
        "DATE" => (1, 2),
        "TIMST" | "TIMVL" | "DIMIX" | "DNEXT" => (2, 3),
        "ELLEV" | "ELPARN" | "ELCOMPN" | "DIMNM" | "TABDIM" | "DTYPE" => (2, 2),
        "ELPAR" | "ELCOMP" | "ELISANC" | "ELISCOMP" | "ELISPAR" | "ELWEIGHT" | "ATTRS" | "ATTRN" | "IF" => (3, 3),
        "DIMSIZ" | "DNLEV" => (1, 1),
        name => {
            let takes = crate::scalar::signature(name)?.0.len();
            (takes, takes)
        }
    })
}

/// What an expression is for certain: text or a number (a cell may be
/// either, and a 0 stands for a cell of a cube that is not there).
fn certainly(e: &CExpr) -> Option<crate::scalar::Returns> {
    use crate::scalar::Returns::{Num, Str};
    match e {
        CExpr::Num(n) if *n != 0.0 => Some(Num),
        CExpr::Str(_) | CExpr::DimElem(_) | CExpr::Bin(Op::Concat, ..) => Some(Str),
        CExpr::Bin(..) | CExpr::Neg(_) | CExpr::Not(_) => Some(Num),
        CExpr::Call(f, args) if *f == "IF" && args.len() == 3 => {
            certainly(&args[1]).filter(|t| certainly(&args[2]) == Some(*t))
        }
        CExpr::Call(f, _) => match f.as_str() {
            "ATTRS" => Some(Str),
            "ATTRN" => Some(Num),
            name => crate::scalar::signature(name).map(|(_, gives)| gives),
        },
        _ => None,
    }
}

/// A function given too few or too many arguments, or text for a number,
/// does not compile (it was worked out with what there was: `IF(1, 2)` was
/// 2, `SUBST('abc', 1)` empty).
fn check_arguments(name: &str, args: &[CExpr]) -> std::result::Result<(), String> {
    use crate::scalar::Returns;
    if let Some((least, most)) = arguments(name) {
        if args.len() < least || args.len() > most {
            let takes = if least == most { least.to_string() } else { format!("{least} to {most}") };
            return Err(format!("{name} takes {takes} arguments, {} given", args.len()));
        }
    }
    if let Some((takes, _)) = crate::scalar::signature(name) {
        for (i, (arg, t)) in args.iter().zip(takes).enumerate() {
            if certainly(arg).is_some_and(|is| is != *t) {
                let wanted = if *t == Returns::Num { "a number" } else { "text" };
                return Err(format!("argument {} of {name} must be {wanted}", i + 1));
            }
        }
    }
    Ok(())
}

/// An operator given text where it takes a number (`'a' + 1`, `!m = 'x'`),
/// or a number where it takes text (`'a' | 1`, `1 @= 'x'`), does not
/// compile, as on the reference server (it was worked out with the text as
/// 0, or the number as its text).
fn check_operands(op: Op, a: &CExpr, b: &CExpr) -> std::result::Result<(), String> {
    use crate::scalar::Returns::{Num, Str};
    let (symbol, takes) = match op {
        Op::Concat => ("|", Str),
        Op::SEq => ("@=", Str),
        Op::SNe => ("@<>", Str),
        Op::SLt => ("@<", Str),
        Op::SGt => ("@>", Str),
        Op::SLe => ("@<=", Str),
        Op::SGe => ("@>=", Str),
        Op::Or => ("%", Num),
        Op::And => ("&", Num),
        Op::Eq => ("=", Num),
        Op::Ne => ("<>", Num),
        Op::Lt => ("<", Num),
        Op::Gt => (">", Num),
        Op::Le => ("<=", Num),
        Op::Ge => (">=", Num),
        Op::Add => ("+", Num),
        Op::Sub => ("-", Num),
        Op::Mul => ("*", Num),
        Op::Div => ("/", Num),
        Op::SafeDiv => ("\\", Num),
        Op::Pow => ("^", Num),
    };
    for (side, e) in [("left", a), ("right", b)] {
        if certainly(e).is_some_and(|is| is != takes) {
            let wanted = if takes == Num { "a number" } else { "text" };
            return Err(format!("the {side} side of {symbol} must be {wanted}"));
        }
    }
    Ok(())
}

/// Sparsity of an expression (see the module docs).
pub(super) fn support(e: &CExpr) -> Support {
    support_in(e, None)
}

/// `support` for a statement of the cube `own` (see `at_zero`).
pub(super) fn support_in(e: &CExpr, own: Option<&NameKey>) -> Support {
    use Support::*;
    match e {
        CExpr::Num(n) if *n == 0.0 => Empty,
        // (Empty text: an empty string cell, as 0 is an empty number.)
        CExpr::Str(t) if t.is_empty() => Empty,
        CExpr::Num(_) | CExpr::Str(_) | CExpr::DimElem(_) => All,
        // Non-zero where it evaluates so, per element.
        CExpr::PerElement(..) => dim_predicate(e).unwrap_or(All),
        // A value read from dimensions only: non-zero where it evaluates so.
        e if dim_predicate(e).is_some() => dim_predicate(e).expect("checked"),
        // Comparisons and logic used as values are 1 or 0.
        CExpr::Bin(Op::Eq | Op::Ne | Op::Lt | Op::Gt | Op::Le | Op::Ge | Op::And | Op::Or, ..) => condition_in(e, own),
        CExpr::Not(x) => cond_not_in(x, own),
        CExpr::Cell(subst, _) => Gen(vec![self::Gen::Same(subst.clone())]),
        CExpr::Neg(x) => support_in(x, own),
        CExpr::Stet => Stored,
        // Cells that continue take a later statement's value or the stored
        // one; both are accounted for on their own.
        CExpr::Continue => Empty,
        CExpr::ConsolidateChildren(_) | CExpr::Consolidated(..) => All,
        CExpr::Bin(Op::Mul, a, b) => {
            let (sa, sb) = (support_in(a, own), support_in(b, own));
            // A product is non-zero only where both factors are.
            inter(sa, sb)
        }
        // `/`: a non-zero numerator over zero is an error cell (non-zero);
        // 0 over anything is 0 here. `\`: zero where the divisor is.
        CExpr::Bin(Op::Div, a, _) => support_in(a, own),
        CExpr::Bin(Op::SafeDiv, a, b) => inter(support_in(a, own), support_in(b, own)),
        // a ^ k with a positive constant k is zero where a is.
        CExpr::Bin(Op::Pow, a, k) if matches!(**k, CExpr::Num(n) if n > 0.0) => support_in(a, own),
        CExpr::Bin(Op::Add | Op::Sub, a, b) => union(support_in(a, own), support_in(b, own)),
        CExpr::Bin(..) => at_zero(e, own).unwrap_or(All),
        CExpr::Call(f, args) => match f.as_str() {
            "IF" if args.len() == 3 => union(
                inter(condition_in(&args[0], own), support_in(&args[1], own)),
                inter(cond_not_in(&args[0], own), support_in(&args[2], own)),
            ),
            "ABS" | "ROUND" | "ROUNDP" | "INT" | "SIGN" | "SQRT" if !args.is_empty() => support_in(&args[0], own),
            // MOD(a, 0) is an error cell where a is non-zero, 0 where a is.
            "MOD" if args.len() == 2 => support_in(&args[0], own),
            "MIN" | "MAX" if args.len() == 2 => match union(support_in(&args[0], own), support_in(&args[1], own)) {
                All => at_zero(e, own).unwrap_or(All),
                // Where another cube is non-zero says little of the larger
                // of 0 and hours less a threshold, which is there for every
                // shift and month: both hold, and the one with less to list
                // is listed.
                Gen(gens) if gens.iter().any(|g| matches!(g, self::Gen::Other { .. })) => match at_zero(e, own) {
                    Some(zero) => inter(Gen(gens), zero),
                    None => Gen(gens),
                },
                known => known,
            },
            _ => at_zero(e, own).unwrap_or(All),
        },
        CExpr::Db(cube, args) => {
            let CExpr::Str(c) = &**cube else { return All };
            // (The values of an attribute cube are its dimension's: it has
            // no stored cells to be non-zero where they are.)
            if is_attribute_cube(c) {
                return All;
            }
            let mut out = Vec::with_capacity(args.len());
            for a in args {
                match a {
                    CExpr::Str(s) => out.push(DbArg::Lit(s.clone())),
                    CExpr::DimElem(p) => out.push(DbArg::Dim(*p)),
                    other => {
                        let mut positions = Vec::new();
                        let single = attribute_only(other, &mut positions) && {
                            positions.sort_unstable();
                            positions.dedup();
                            positions.len() == 1
                        };
                        out.push(if single {
                            DbArg::Map { pos: positions[0], expr: Arc::new(other.clone()) }
                        } else {
                            DbArg::Any
                        });
                    }
                }
            }
            Gen(vec![self::Gen::Other { cube: c.clone(), args: out }])
        }
    }
}

/// The sparsity of an expression that cannot be told from its parts, from
/// what it gives where the cells of its cube it reads are all zero: it is
/// non-zero where one of them is, and where the rest of it is, which reads
/// the elements of a few positions and cells of other cubes by them
/// (`MAX(0, ['Hours'] - DB('Rates', !Shift, !Period, 'Threshold'))`: where
/// there are hours, and for the shifts and months whose threshold is below
/// zero, which is asked once for each of them). `None` where the rest reads
/// more than that, or is a number other than zero. (Such a statement was
/// non-zero anywhere, and a total over it was every leaf under it worked
/// out, or refused.) Told for a statement of the cube `own` alone.
fn at_zero(e: &CExpr, own: Option<&NameKey>) -> Option<Support> {
    let own = own?;
    fn zeroed(e: &CExpr, cells: &mut Support) -> Option<CExpr> {
        Some(match e {
            CExpr::Cell(subst, _) => {
                let more = Support::Gen(vec![Gen::Same(subst.clone())]);
                *cells = union(std::mem::replace(cells, Support::Empty), more);
                CExpr::Num(0.0)
            }
            CExpr::Neg(x) => CExpr::Neg(Box::new(zeroed(x, cells)?)),
            CExpr::Not(x) => CExpr::Not(Box::new(zeroed(x, cells)?)),
            CExpr::Bin(op, a, b) => CExpr::Bin(*op, Box::new(zeroed(a, cells)?), Box::new(zeroed(b, cells)?)),
            CExpr::Call(f, args) if f.of_elements() => {
                CExpr::Call(*f, args.iter().map(|a| zeroed(a, cells)).collect::<Option<Vec<_>>>()?)
            }
            CExpr::Num(_) | CExpr::Str(_) | CExpr::DimElem(_) | CExpr::PerElement(..) | CExpr::Db(..) => e.clone(),
            _ => return None,
        })
    }
    // Whether what is left reads elements and cells of other cubes named
    // by them alone; `reads`: whether any cell.
    fn of_slices(e: &CExpr, own: &NameKey, positions: &mut Vec<usize>, reads: &mut bool) -> bool {
        match e {
            CExpr::Num(_) | CExpr::Str(_) => true,
            CExpr::DimElem(p) | CExpr::PerElement(_, p, _) => {
                positions.push(*p);
                true
            }
            CExpr::Neg(x) | CExpr::Not(x) => of_slices(x, own, positions, reads),
            CExpr::Bin(_, a, b) => of_slices(a, own, positions, reads) && of_slices(b, own, positions, reads),
            CExpr::Call(f, args) => f.of_elements() && args.iter().all(|a| of_slices(a, own, positions, reads)),
            CExpr::Db(cube, args) => {
                let CExpr::Str(name) = &**cube else { return false };
                *reads = true;
                // (A cell of this cube read by name is one of the cells
                // whose sparsity is being told.)
                NameKey::new(name) != *own
                    && args.iter().all(|a| match a {
                        CExpr::Str(_) => true,
                        CExpr::DimElem(p) => {
                            positions.push(*p);
                            true
                        }
                        other => attribute_only(other, positions),
                    })
            }
            _ => false,
        }
    }
    // A number put together from numbers.
    fn number(e: &CExpr) -> Option<f64> {
        Some(match e {
            CExpr::Num(n) => *n,
            CExpr::Neg(x) => -number(x)?,
            CExpr::Bin(Op::Add, a, b) => number(a)? + number(b)?,
            CExpr::Bin(Op::Sub, a, b) => number(a)? - number(b)?,
            CExpr::Bin(Op::Mul, a, b) => number(a)? * number(b)?,
            CExpr::Call(f, args) if *f == "MAX" && args.len() == 2 => number(&args[0])?.max(number(&args[1])?),
            CExpr::Call(f, args) if *f == "MIN" && args.len() == 2 => number(&args[0])?.min(number(&args[1])?),
            _ => return None,
        })
    }
    let mut cells = Support::Empty;
    let rest = zeroed(e, &mut cells)?;
    if matches!(cells, Support::Empty) {
        return None;
    }
    let (mut positions, mut reads) = (Vec::new(), false);
    if !of_slices(&rest, own, &mut positions, &mut reads) {
        return None;
    }
    positions.sort_unstable();
    positions.dedup();
    if positions.is_empty() && !reads {
        // (A number other than zero: non-zero anywhere, as it was.)
        return (number(&rest)? == 0.0).then_some(cells);
    }
    Some(union(cells, Support::Pred { positions, expr: Arc::new(rest), cells: reads }))
}

/// Whether an expression can give `CONTINUE`.
fn continues(e: &CExpr) -> bool {
    match e {
        CExpr::Continue => true,
        CExpr::Neg(x) | CExpr::Not(x) | CExpr::PerElement(_, _, x) => continues(x),
        CExpr::Bin(_, a, b) => continues(a) || continues(b),
        CExpr::Db(c, args) => continues(c) || args.iter().any(continues),
        CExpr::Call(_, args) | CExpr::Consolidated(_, args) => args.iter().any(continues),
        CExpr::Num(_)
        | CExpr::Str(_)
        | CExpr::Cell(..)
        | CExpr::DimElem(_)
        | CExpr::ConsolidateChildren(_)
        | CExpr::Stet => false,
    }
}

/// Whether an expression reads the cube `own` through `DB` by its name.
fn reads_by_name(e: &CExpr, own: &NameKey) -> bool {
    match e {
        CExpr::Db(cube, args) => {
            matches!(&**cube, CExpr::Str(n) if NameKey::new(n) == *own) || args.iter().any(|a| reads_by_name(a, own))
        }
        CExpr::Neg(x) | CExpr::Not(x) | CExpr::PerElement(_, _, x) => reads_by_name(x, own),
        CExpr::Bin(_, a, b) => reads_by_name(a, own) || reads_by_name(b, own),
        CExpr::Call(_, args) | CExpr::Consolidated(_, args) => args.iter().any(|a| reads_by_name(a, own)),
        CExpr::Num(_)
        | CExpr::Str(_)
        | CExpr::Cell(..)
        | CExpr::DimElem(_)
        | CExpr::ConsolidateChildren(_)
        | CExpr::Stet
        | CExpr::Continue => false,
    }
}

/// An element of a cell of its own cube a statement reads, by position.
#[derive(Clone, Copy)]
enum Read {
    /// One named.
    Named(ElementId),
    /// The cell's own.
    Own,
    /// One worked out (the month before): any.
    Any,
}

/// The cells of its own cube an expression may read from a rule (not those
/// read from the store alone), as the elements they are read at.
fn own_reads(e: &CExpr, own: &NameKey, dims: &[Arc<Dimension>], out: &mut Vec<Vec<Read>>) {
    match e {
        CExpr::Cell(subst, how) if !how.plain => {
            let mut at = vec![Read::Own; dims.len()];
            for (p, id) in subst {
                at[*p] = Read::Named(*id);
            }
            out.push(at);
        }
        CExpr::Db(cube, args) => {
            if matches!(&**cube, CExpr::Str(n) if NameKey::new(n) == *own) && args.len() == dims.len() {
                let at = args.iter().enumerate().map(|(i, a)| match a {
                    CExpr::Str(n) => lookup(&dims[i], n).map_or(Read::Any, Read::Named),
                    CExpr::DimElem(p) if *p == i => Read::Own,
                    _ => Read::Any,
                });
                out.push(at.collect());
            }
            own_reads(cube, own, dims, out);
            for a in args {
                own_reads(a, own, dims, out);
            }
        }
        CExpr::Neg(x) | CExpr::Not(x) | CExpr::PerElement(_, _, x) => own_reads(x, own, dims, out),
        CExpr::Bin(_, a, b) => {
            own_reads(a, own, dims, out);
            own_reads(b, own, dims, out);
        }
        CExpr::Call(_, args) | CExpr::Consolidated(_, args) => {
            for a in args {
                own_reads(a, own, dims, out);
            }
        }
        CExpr::Num(_)
        | CExpr::Str(_)
        | CExpr::Cell(..)
        | CExpr::DimElem(_)
        | CExpr::ConsolidateChildren(_)
        | CExpr::Stet
        | CExpr::Continue => {}
    }
}

/// Marks as chained, besides the leaf statements that read their own cube
/// by name, those on the way round from one of them back to one: a closing
/// balance that adds a month's movements to `['Opening']` is read by the
/// next month's opening by name, and is a link of the chain as much as the
/// opening is. (It was remembered with the other rule cells, given up with
/// them, and worked out again by every total read after the first: the
/// closing balances of 40,000 meters took a round of fetched totals for
/// each month they went back, 38 of them, the bills of every month worked
/// out again in each.) A statement is taken to lead to another where a cell
/// it reads can lie in the other's area.
fn mark_chains(out: &mut [CStmt], dims: &[Arc<Dimension>], own: &NameKey) {
    let leaf = |s: &CStmt| matches!(s.qualifier, Qualifier::Any | Qualifier::Leaf);
    if !out.iter().any(|s| s.chained && leaf(s)) {
        return;
    }
    let reads: Vec<Vec<Vec<Read>>> = out
        .iter()
        .map(|s| {
            let mut r = Vec::new();
            if leaf(s) {
                own_reads(&s.expr, own, dims, &mut r);
            }
            r
        })
        .collect();
    let leads = |from: usize, to: usize| {
        let (s, t) = (&out[from], &out[to]);
        leaf(t)
            && reads[from].iter().any(|at| {
                t.area.iter().all(|(p, ids)| match at[*p] {
                    Read::Named(id) => ids.binary_search(&id).is_ok(),
                    Read::Own => s
                        .area
                        .iter()
                        .find(|(q, _)| q == p)
                        .is_none_or(|(_, mine)| mine.iter().any(|e| ids.binary_search(e).is_ok())),
                    Read::Any => true,
                })
            })
    };
    let n = out.len();
    let edges: Vec<Vec<usize>> = (0..n).map(|i| (0..n).filter(|&j| leads(i, j)).collect()).collect();
    let mut back: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, to) in edges.iter().enumerate() {
        for &j in to {
            back[j].push(i);
        }
    }
    // Reached from a statement reading by name, and reaching one.
    let reach = |next: &[Vec<usize>]| {
        let mut seen: Vec<bool> = out.iter().map(|s| s.chained && leaf(s)).collect();
        let mut stack: Vec<usize> = (0..n).filter(|&i| seen[i]).collect();
        while let Some(i) = stack.pop() {
            for &j in &next[i] {
                if !seen[j] {
                    seen[j] = true;
                    stack.push(j);
                }
            }
        }
        seen
    };
    let (from, to) = (reach(&edges), reach(&back));
    for (i, s) in out.iter_mut().enumerate() {
        s.chained |= from[i] && to[i];
    }
}

/// Whether a support holds a condition that reads cells (see `at_zero`):
/// what it leaves changes with them, as no other condition does.
pub(super) fn reads_cells(s: &Support) -> bool {
    match s {
        Support::Pred { cells, .. } => *cells,
        Support::Gen(gens) => gens.iter().any(|g| matches!(g, Gen::Bounded(inner) if reads_cells(inner))),
        Support::Inter(parts) => parts.iter().any(reads_cells),
        Support::Empty | Support::All | Support::Stored => false,
    }
}

/// Where a statement for text can give text that is not empty. Not where
/// its expression is non-zero: a number, zero too, is text (`0`), and the
/// name of an element is no number. (Text made of names and attributes, of
/// numeric cells or of other text was judged as a number, and zero
/// suppression from the cells left its rows out.)
pub(super) fn text_support(e: &CExpr, model: &Model) -> Support {
    let is_text = |d: &Dimension, e: ElementId| d.element_type(e) == ElementType::String;
    match e {
        CExpr::Str(t) if t.is_empty() => Support::Empty,
        CExpr::Continue => Support::Empty,
        CExpr::Stet => Support::Stored,
        CExpr::Call(f, args) if *f == "IF" && args.len() == 3 => union(
            inter(condition(&args[0]), text_support(&args[1], model)),
            inter(cond_not(&args[0]), text_support(&args[2], model)),
        ),
        CExpr::Bin(Op::Concat, a, b) => union(text_support(a, model), text_support(b, model)),
        // Text of another cube, named as such.
        CExpr::Db(cube, args) => {
            let CExpr::Str(name) = &**cube else { return Support::All };
            let Some(other) = model.cube(name).ok().and_then(|c| model.cube_dimensions(c).ok()) else {
                return Support::All;
            };
            let named = match (args.last(), other.last()) {
                (Some(CExpr::Str(n)), Some(d)) => lookup(d, n).is_some_and(|e| is_text(d, e)),
                _ => false,
            };
            if named && args.len() == other.len() {
                support(e)
            } else {
                Support::All
            }
        }
        // Text from elements and attributes alone: where it is any length.
        e => match Func::named("LONG") {
            Some(long) => dim_predicate(&CExpr::Call(long, vec![e.clone()])).unwrap_or(Support::All),
            None => Support::All,
        },
    }
}

/// Every cell an expression reads, as a support: `All` when that cannot
/// be told (a computed cube name, `CONSOLIDATECHILDREN`).
pub(super) fn references(e: &CExpr) -> Support {
    match e {
        CExpr::Cell(subst, _) => Support::Gen(vec![Gen::Same(subst.clone())]),
        // The cells of the other cube, and those its name and arguments
        // read: a flag of the own cube choosing which element to look up.
        // (Cells read inside an argument were left out, and a total kept
        // over the statement stayed as it was when the flag changed.)
        CExpr::Db(cube, args) => {
            let looked_up = match support(e) {
                g @ Support::Gen(_) => g,
                _ => Support::All,
            };
            args.iter().fold(union(looked_up, references(cube)), |acc, a| union(acc, references(a)))
        }
        CExpr::ConsolidateChildren(_) | CExpr::Consolidated(..) => Support::All,
        CExpr::Neg(x) | CExpr::Not(x) => references(x),
        CExpr::Bin(_, a, b) => union(references(a), references(b)),
        CExpr::Call(f, _) if f.is_ruled() => Support::All,
        CExpr::Call(_, args) => args.iter().fold(Support::Empty, |acc, a| union(acc, references(a))),
        CExpr::Num(_) | CExpr::Str(_) | CExpr::DimElem(_) | CExpr::PerElement(..) | CExpr::Stet | CExpr::Continue => {
            Support::Empty
        }
    }
}

/// A dimension predicate for an expression that reads dimension elements
/// only (attributes, structure, literals) and at least one position.
pub(super) fn dim_predicate(e: &CExpr) -> Option<Support> {
    if matches!(e, CExpr::Num(_) | CExpr::Str(_) | CExpr::DimElem(_)) {
        return None;
    }
    let mut positions = Vec::new();
    if !dim_only(e, &mut positions) || positions.is_empty() {
        return None;
    }
    positions.sort_unstable();
    positions.dedup();
    Some(Support::Pred { positions, expr: Arc::new(e.clone()), cells: false })
}

/// A comparison with a numeric constant, as (expression, operator, constant)
/// with the expression on the left.
pub(super) fn against_constant(e: &CExpr) -> Option<(&CExpr, Op, f64)> {
    let CExpr::Bin(op, a, b) = e else { return None };
    let flip = |op: Op| match op {
        Op::Lt => Op::Gt,
        Op::Gt => Op::Lt,
        Op::Le => Op::Ge,
        Op::Ge => Op::Le,
        other => other,
    };
    if !matches!(op, Op::Eq | Op::Ne | Op::Lt | Op::Gt | Op::Le | Op::Ge) {
        return None;
    }
    match (&**a, &**b) {
        (x, CExpr::Num(k)) => Some((x, *op, *k)),
        (CExpr::Num(k), x) => Some((x, flip(*op), *k)),
        _ => None,
    }
}

/// `/` as the reference server computes it: a non-zero numerator over zero
/// is infinite (an error cell); zero over zero is zero here (the reference
/// gives an error, but only in cells its feeders reach, which a zero
/// numerator does not).
/// `l * r` of the rules: 0 when either factor is, an error cell (an
/// infinity or NaN) times 0 included. A product is non-zero only where
/// both factors are, which is the cells sparsity finds for it (`inter`);
/// the reference server gives an error cell there, but only where its
/// feeders reach, which a factor of 0 does not. (So a bill's rate,
/// looked up through a key put together from text cells, is not looked
/// up for the meters with no energy to price: 1.9 million lookups a year
/// of balances carried forward asked for.)
pub(super) fn times(l: f64, r: f64) -> f64 {
    if l == 0.0 || r == 0.0 {
        0.0
    } else {
        l * r
    }
}

pub(super) fn divide(l: f64, r: f64) -> f64 {
    if r == 0.0 && l == 0.0 {
        0.0
    } else {
        l / r
    }
}

/// Whether `v op k` holds.
pub(super) fn compare(v: f64, op: Op, k: f64) -> bool {
    match op {
        Op::Eq => v == k,
        Op::Ne => v != k,
        Op::Lt => v < k,
        Op::Gt => v > k,
        Op::Le => v <= k,
        Op::Ge => v >= k,
        _ => true,
    }
}

/// The negated comparison operator.
pub(super) fn negate(op: Op) -> Op {
    match op {
        Op::Eq => Op::Ne,
        Op::Ne => Op::Eq,
        Op::Lt => Op::Ge,
        Op::Ge => Op::Lt,
        Op::Gt => Op::Le,
        Op::Le => Op::Gt,
        other => other,
    }
}

/// Where a condition can be true (a superset), as a support.
pub(super) fn condition(e: &CExpr) -> Support {
    condition_in(e, None)
}

fn condition_in(e: &CExpr, own: Option<&NameKey>) -> Support {
    if !matches!(e, CExpr::Bin(Op::And | Op::Or, ..) | CExpr::Not(_)) {
        if let Some(p) = dim_predicate(e) {
            return p;
        }
    }
    if let Some((x, op, k)) = against_constant(e) {
        // A test that fails at 0 can only hold where x is non-zero.
        return if compare(0.0, op, k) { Support::All } else { support_in(x, own) };
    }
    match e {
        CExpr::Bin(Op::And, a, b) => inter(condition_in(a, own), condition_in(b, own)),
        CExpr::Bin(Op::Or, a, b) => union(condition_in(a, own), condition_in(b, own)),
        CExpr::Not(x) => cond_not_in(x, own),
        // Other comparisons and string tests: anywhere.
        CExpr::Bin(
            Op::SEq
            | Op::SNe
            | Op::SLt
            | Op::SGt
            | Op::SLe
            | Op::SGe
            | Op::Eq
            | Op::Ne
            | Op::Lt
            | Op::Gt
            | Op::Le
            | Op::Ge,
            ..,
        ) => Support::All,
        // A value used as a condition is true where it is non-zero.
        other => support_in(other, own),
    }
}

/// Where a condition can be false (a superset), as a support.
pub(super) fn cond_not(e: &CExpr) -> Support {
    cond_not_in(e, None)
}

fn cond_not_in(e: &CExpr, own: Option<&NameKey>) -> Support {
    if !matches!(e, CExpr::Bin(Op::And | Op::Or, ..) | CExpr::Not(_)) && dim_predicate(e).is_some() {
        return dim_predicate(&CExpr::Not(Box::new(e.clone()))).unwrap_or(Support::All);
    }
    if let Some((x, op, k)) = against_constant(e) {
        return if compare(0.0, negate(op), k) { Support::All } else { support_in(x, own) };
    }
    match e {
        CExpr::Bin(Op::And, a, b) => union(cond_not_in(a, own), cond_not_in(b, own)),
        CExpr::Bin(Op::Or, a, b) => inter(cond_not_in(a, own), cond_not_in(b, own)),
        CExpr::Not(x) => condition_in(x, own),
        // A value is false where it is zero: anywhere.
        _ => Support::All,
    }
}

/// Whether an expression depends on dimension elements only (attributes,
/// structure, literals), collecting the positions it reads.
pub(super) fn dim_only(e: &CExpr, positions: &mut Vec<usize>) -> bool {
    match e {
        CExpr::Num(_) | CExpr::Str(_) => true,
        CExpr::DimElem(p) => {
            positions.push(*p);
            true
        }
        CExpr::Neg(x) | CExpr::Not(x) => dim_only(x, positions),
        CExpr::Bin(_, a, b) => dim_only(a, positions) && dim_only(b, positions),
        CExpr::PerElement(_, p, _) => {
            positions.push(*p);
            true
        }
        // ISLEAF looks at the whole cell.
        CExpr::Call(f, _) if !f.of_elements() => false,
        CExpr::Call(_, args) => args.iter().all(|a| dim_only(a, positions)),
        CExpr::Cell(..)
        | CExpr::Db(..)
        | CExpr::Stet
        | CExpr::Continue
        | CExpr::ConsolidateChildren(_)
        | CExpr::Consolidated(..) => false,
    }
}

/// Whether a cube's name is that of an attribute cube.
fn is_attribute_cube(name: &str) -> bool {
    let prefix = crate::cube::ATTRIBUTES_PREFIX;
    name.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

/// `dim_only`, reading attributes through their cube too
/// (`DB('}ElementAttributes_Period', !Period, 'Last')` is `ATTRS('Period',
/// !Period, 'Last')` written another way): an element of one position mapped
/// to a name, as fixed as the attributes are.
pub(super) fn attribute_only(e: &CExpr, positions: &mut Vec<usize>) -> bool {
    match e {
        CExpr::Db(cube, args) => {
            matches!(&**cube, CExpr::Str(n) if is_attribute_cube(n))
                && args.iter().all(|a| attribute_only(a, positions))
        }
        CExpr::Neg(x) | CExpr::Not(x) => attribute_only(x, positions),
        CExpr::Bin(_, a, b) => attribute_only(a, positions) && attribute_only(b, positions),
        CExpr::Call(f, _) if !f.of_elements() => false,
        CExpr::Call(_, args) => args.iter().all(|a| attribute_only(a, positions)),
        _ => dim_only(e, positions),
    }
}

/// Whether an expression depends only on the cell's elements at some
/// positions, reading cells too: `dim_only`, and `DB` of a named cube at
/// elements so chosen. Its value is fixed for those elements while the
/// data is (within one evaluation).
pub(super) fn lookup_only(e: &CExpr, positions: &mut Vec<usize>) -> bool {
    match e {
        CExpr::Db(cube, args) => matches!(**cube, CExpr::Str(_)) && args.iter().all(|a| lookup_only(a, positions)),
        CExpr::Neg(x) | CExpr::Not(x) => lookup_only(x, positions),
        CExpr::Bin(_, a, b) => lookup_only(a, positions) && lookup_only(b, positions),
        CExpr::Call(f, _) if !f.of_elements() => false,
        CExpr::Call(_, args) => args.iter().all(|a| lookup_only(a, positions)),
        _ => dim_only(e, positions),
    }
}

/// Largest number of element combinations a dimension predicate is
/// evaluated over.
pub(super) const PRED_LIMIT: u128 = 1_000_000;

pub(super) fn inter(a: Support, b: Support) -> Support {
    use Support::*;
    match (a, b) {
        (All, x) | (x, All) => x,
        (Empty, _) | (_, Empty) => Empty,
        (Inter(mut x), Inter(y)) => {
            x.extend(y);
            Inter(x)
        }
        (Inter(mut x), y) | (y, Inter(mut x)) => {
            x.push(y);
            Inter(x)
        }
        (x, y) => Inter(vec![x, y]),
    }
}

pub(super) fn union(a: Support, b: Support) -> Support {
    use Support::*;
    match (a, b) {
        (All, _) | (_, All) => All,
        (Empty, x) | (x, Empty) => x,
        (Gen(mut x), Gen(y)) => {
            x.extend(y);
            Gen(x)
        }
        (Stored, Gen(mut y)) | (Gen(mut y), Stored) => {
            y.push(self::Gen::Same(Vec::new()));
            Gen(y)
        }
        (Stored, Stored) => Stored,
        // Anything else (intersections, predicates) is kept as an alternative.
        (x, y) => {
            let gens = |s: Support| match s {
                Gen(g) => g,
                Stored => vec![self::Gen::Same(Vec::new())],
                other => vec![self::Gen::Bounded(Box::new(other))],
            };
            let mut out = gens(x);
            out.extend(gens(y));
            Gen(out)
        }
    }
}

/// Compiles rule text against a model.
pub fn compile(text: &str, model: &Model, cube: &Cube) -> std::result::Result<Compiled, RuleError> {
    let (statements, tallest) = parser::parse_measured(text)?;
    // An expression is read into its compiled form, and looked over for
    // what it depends on, a call per level: one with a long row of
    // operators on a stack of its own, big enough for the row (the usual
    // rules, a few operators deep, on the thread's).
    let compiled = if tallest > ROW_ON_THE_STACK {
        crate::on_new_stack(tallest * STACK_PER_OPERATOR, || compile_statements(text, statements, model, cube))
    } else {
        compile_statements(text, statements, model, cube)
    };
    compiled.map(|c| Compiled { tallest, ..c })
}

/// The longest row of operators compiled on the thread's own stack.
pub(super) const ROW_ON_THE_STACK: usize = 64;

/// The stack a row's compilation is given for each of its operators (a debug
/// build takes half of it, an optimized one a tenth).
pub(super) const STACK_PER_OPERATOR: usize = 32 * 1024;

pub(super) fn compile_statements(
    text: &str,
    statements: Vec<parser::Statement>,
    model: &Model,
    cube: &Cube,
) -> std::result::Result<Compiled, RuleError> {
    let dims = model.cube_dimensions(cube).map_err(|e| RuleError { line: 1, message: e.to_string() })?;
    let dims_read = dimensions_named(text);
    let mut c = Compiler { model, cube: cube.name(), dims, deps: Some(Vec::new()) };
    let own = NameKey::new(cube.name());
    let mut out = Vec::with_capacity(statements.len());
    for s in &statements {
        let mut area: Vec<(usize, Vec<ElementId>)> = Vec::new();
        for r in &s.area {
            let (p, ids) = c.elem_ref(r, s.line)?;
            // (As on the reference server, which rejects the rule file.)
            if area.iter().any(|(q, _)| *q == p) {
                return Err(RuleError {
                    line: s.line,
                    message: format!("Dimension \"{}\" is referenced more than once", c.dims[p].name()),
                });
            }
            area.push((p, ids));
        }
        for (_, ids) in area.iter_mut() {
            ids.sort_unstable();
            ids.dedup();
        }
        let expr = per_element(c.expr(&s.expr, s.line)?);
        let support = match s.qualifier {
            Qualifier::Str => text_support(&expr, model),
            _ => support_in(&expr, Some(&own)),
        };
        let reads = references(&expr);
        let linear = linear(&expr, &c.dims);
        let piecewise = if linear.is_none() { Piecewise::of(&expr, &c.dims) } else { None };
        let passes = may_pass(&expr);
        // `[area] = STET;` with nothing before it keeps the text of its
        // area too, as on the reference server: the statement once more,
        // for text. (Its text cells went on to the next statement for
        // text, and a closed tariff had a key and a status made for it.)
        let keeps_text = (s.qualifier == Qualifier::Any && matches!(expr, CExpr::Stet)).then(|| CStmt {
            area: area.clone(),
            qualifier: Qualifier::Str,
            expr: CExpr::Stet,
            support: Support::Stored,
            reads: Support::Empty,
            linear: None,
            piecewise: None,
            passes,
            settled: false,
            chained: false,
            takes_all: false,
            line: s.line,
        });
        let chained = reads_by_name(&expr, &own);
        let takes_all = area.len() == 1 && matches!(s.qualifier, Qualifier::Any | Qualifier::Leaf) && !continues(&expr);
        out.push(CStmt {
            area,
            qualifier: s.qualifier.clone(),
            expr,
            support,
            reads,
            linear,
            piecewise,
            passes,
            settled: false,
            chained,
            takes_all,
            line: s.line,
        });
        out.extend(keeps_text);
    }
    // References to leaves that no numeric leaf statement can calculate.
    let areas: Vec<Vec<(usize, Vec<ElementId>)>> = out
        .iter()
        .filter(|s| matches!(s.qualifier, Qualifier::Any | Qualifier::Leaf))
        .map(|s| s.area.clone())
        .collect();
    let dims = c.dims.clone();
    // (An attribute cube has no store of its own to read cells from.)
    for s in out.iter_mut().filter(|_| cube.attribute_dimension().is_none()) {
        mark_plain_cells(&mut s.expr, &areas, &dims);
        s.settled = settled(&s.expr);
    }
    mark_chains(&mut out, &dims, &own);
    let leaf_rules = out.iter().any(|s| matches!(s.qualifier, Qualifier::Any | Qualifier::Leaf));
    let index = index_statements(&out);
    let cell_conditions = out.iter().any(|s| reads_cells(&s.support));
    Ok(Compiled {
        cell_conditions,
        statements: out,
        index,
        leaf_rules,
        deps: c.deps,
        dims_read,
        walked: Default::default(),
        waited: Default::default(),
        incremental: Default::default(),
        named_at: Default::default(),
        covered: Default::default(),
        undefvals: parser::declares_undefvals(text),
        tallest: 0,
    })
}

/// Wraps the largest sub-expressions that call functions and read the
/// elements of one position only (see `CExpr::PerElement`).
pub(super) fn per_element(e: CExpr) -> CExpr {
    // (Calls and text comparisons: what the kernels need a table for, as in
    // `IF(!Version @= 'Actual', STET, ...)`.)
    fn calls(e: &CExpr) -> bool {
        match e {
            // (An attribute read through its cube is one written as a cell.)
            CExpr::Call(..) | CExpr::Db(..) => true,
            CExpr::Bin(Op::Concat | Op::SEq | Op::SNe | Op::SLt | Op::SGt | Op::SLe | Op::SGe, ..) => true,
            CExpr::Neg(x) | CExpr::Not(x) => calls(x),
            CExpr::Bin(_, a, b) => calls(a) || calls(b),
            _ => false,
        }
    }
    let mut positions = Vec::new();
    if calls(&e) && attribute_only(&e, &mut positions) {
        positions.sort_unstable();
        positions.dedup();
        if let [p] = positions[..] {
            let id = NEXT_ELEMENT_EXPR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return CExpr::PerElement(id, p, Box::new(e));
        }
    }
    let each = |args: Vec<CExpr>| args.into_iter().map(per_element).collect();
    match e {
        CExpr::Neg(x) => CExpr::Neg(Box::new(per_element(*x))),
        CExpr::Not(x) => CExpr::Not(Box::new(per_element(*x))),
        CExpr::Bin(op, a, b) => CExpr::Bin(op, Box::new(per_element(*a)), Box::new(per_element(*b))),
        CExpr::Db(c, args) => CExpr::Db(Box::new(per_element(*c)), each(args)),
        CExpr::Call(f, args) => CExpr::Call(f, each(args)),
        other => other,
    }
}

/// Most terms of a linear statement.
pub(super) const LINEAR_TERMS: usize = 16;

/// An expression as a sum of terms, each a constant times an optional
/// dimension-only factor times at most one leaf reference of the same cube.
/// `None` when it is not of that form.
pub(super) fn linear(e: &CExpr, dims: &[Arc<Dimension>]) -> Option<Vec<Term>> {
    fn times(terms: Vec<Term>, coef: f64, factor: Option<&(CExpr, Vec<usize>)>) -> Vec<Term> {
        terms
            .into_iter()
            .map(|t| Term {
                coef: t.coef * coef,
                factor: match (t.factor, factor) {
                    (Some((a, mut pa)), Some((b, pb))) => {
                        pa.extend(pb);
                        Some((CExpr::Bin(Op::Mul, Box::new(a), Box::new(b.clone())), pa))
                    }
                    (a, b) => a.or_else(|| b.cloned()),
                },
                cell: t.cell,
                db: t.db,
            })
            .collect()
    }
    let dim_factor = |e: &CExpr| -> Option<(CExpr, Vec<usize>)> {
        let mut positions = Vec::new();
        dim_only(e, &mut positions).then(|| (e.clone(), positions))
    };
    let out = match e {
        CExpr::Num(n) => vec![Term { coef: *n, factor: None, cell: None, db: None }],
        // A cell of another cube addressed by this cube's elements (each
        // position at most once) and fixed elements.
        CExpr::Db(c, args) => {
            // (Attributes are not stored as cells of their cube.)
            let CExpr::Str(name) = &**c else { return None };
            if is_attribute_cube(name) {
                return None;
            }
            let mut seen = Vec::new();
            let mut out = Vec::with_capacity(args.len());
            for a in args {
                match a {
                    CExpr::DimElem(p) if !seen.contains(p) => {
                        seen.push(*p);
                        out.push(LinearArg::Pos(*p));
                    }
                    CExpr::Str(e) => out.push(LinearArg::Name(e.clone())),
                    _ => return None,
                }
            }
            vec![Term { coef: 1.0, factor: None, cell: None, db: Some(Arc::new((name.clone(), out))) }]
        }
        CExpr::Cell(subst, _) => {
            if subst.is_empty() || subst.iter().any(|(p, id)| !leaf_number(dims, *p, *id)) {
                return None;
            }
            vec![Term { coef: 1.0, factor: None, cell: Some(subst.clone()), db: None }]
        }
        CExpr::Neg(x) => times(linear(x, dims)?, -1.0, None),
        CExpr::Bin(Op::Add, a, b) => {
            let mut out = linear(a, dims)?;
            out.extend(linear(b, dims)?);
            out
        }
        CExpr::Bin(Op::Sub, a, b) => {
            let mut out = linear(a, dims)?;
            out.extend(times(linear(b, dims)?, -1.0, None));
            out
        }
        CExpr::Bin(Op::Mul, a, b) => {
            let (x, y) = (linear(a, dims)?, linear(b, dims)?);
            let (scalars, others) = if x.iter().all(|t| t.cell.is_none() && t.db.is_none()) {
                (x, y)
            } else if y.iter().all(|t| t.cell.is_none() && t.db.is_none()) {
                (y, x)
            } else {
                return None;
            };
            let mut out = Vec::new();
            for k in &scalars {
                out.extend(times(others.clone(), k.coef, k.factor.as_ref()));
                if out.len() > LINEAR_TERMS {
                    return None;
                }
            }
            out
        }
        CExpr::Bin(op @ (Op::Div | Op::SafeDiv), a, b) => {
            let x = linear(a, dims)?;
            match &**b {
                // Over a literal zero: an error cell wherever the numerator is
                // non-zero (not linear).
                CExpr::Num(k) if *k == 0.0 => return None,
                CExpr::Num(k) => times(x, 1.0 / k, None),
                d => {
                    let (d, pd) = dim_factor(d)?;
                    x.into_iter()
                        .map(|t| {
                            let (f, mut pf) = t.factor.unwrap_or((CExpr::Num(1.0), Vec::new()));
                            pf.extend(&pd);
                            Term { factor: Some((CExpr::Bin(*op, Box::new(f), Box::new(d.clone())), pf)), ..t }
                        })
                        .collect()
                }
            }
        }
        CExpr::Call(f, args) if f == "IF" && args.len() == 3 => {
            let (c, pc) = dim_factor(&args[0])?;
            let pick = |yes: f64, no: f64| {
                (CExpr::Call(Func::IF, vec![c.clone(), CExpr::Num(yes), CExpr::Num(no)]), pc.clone())
            };
            let mut out = times(linear(&args[1], dims)?, 1.0, Some(&pick(1.0, 0.0)));
            out.extend(times(linear(&args[2], dims)?, 1.0, Some(&pick(0.0, 1.0))));
            out
        }
        other => vec![Term { coef: 1.0, factor: Some(dim_factor(other)?), cell: None, db: None }],
    };
    let mut out = out;
    for t in out.iter_mut() {
        if let Some((_, positions)) = t.factor.as_mut() {
            positions.sort_unstable();
            positions.dedup();
        }
    }
    (out.len() <= LINEAR_TERMS).then_some(out)
}

/// Whether an element leaves a cell of numbers a leaf: not a total, nor (in
/// the last dimension) an element of text.
pub(super) fn leaf_number(dims: &[Arc<Dimension>], p: usize, id: ElementId) -> bool {
    match dims[p].element_type(id) {
        ElementType::Numeric => true,
        ElementType::String => p + 1 != dims.len(),
        ElementType::Consolidated => false,
    }
}

/// Marks cell references whose substituted elements are leaves outside
/// every leaf statement's area: at a leaf they are plain stored cells.
pub(super) fn mark_plain_cells(e: &mut CExpr, areas: &[Vec<(usize, Vec<ElementId>)>], dims: &[Arc<Dimension>]) {
    match e {
        CExpr::Cell(subst, how) => {
            how.plain = !subst.is_empty()
                && subst.iter().all(|(p, id)| leaf_number(dims, *p, *id))
                && areas
                    .iter()
                    .all(|area| area.iter().any(|(p, ids)| subst.iter().any(|(q, id)| q == p && !ids.contains(id))));
        }
        CExpr::Neg(x) | CExpr::Not(x) => mark_plain_cells(x, areas, dims),
        CExpr::Bin(_, a, b) => {
            mark_plain_cells(a, areas, dims);
            mark_plain_cells(b, areas, dims);
        }
        CExpr::Db(c, args) => {
            mark_plain_cells(c, areas, dims);
            for a in args {
                mark_plain_cells(a, areas, dims);
            }
        }
        CExpr::Call(_, args) => {
            for a in args {
                mark_plain_cells(a, areas, dims);
            }
        }
        _ => {}
    }
}

/// Errors of a rule text (`tm1.CheckRules`); empty when it compiles.
pub fn check(text: &str, model: &Model, cube: &Cube) -> Vec<RuleError> {
    match compile(text, model, cube) {
        Ok(_) => Vec::new(),
        Err(e) => vec![e],
    }
}

/// An area whose cells a cube's rules calculate whatever the cell.
pub struct CalculatedArea {
    /// Its cells of text (otherwise its leaf cells of numbers).
    pub strings: bool,
    /// Positions and elements of the default hierarchies or leaves.
    pub area: Vec<(usize, Vec<ElementId>)>,
}

/// The areas of statements that give every cell of theirs a value: that
/// neither `STET` nor `CONTINUE`, and that no statement before them leaves a
/// cell of theirs stored.
pub fn calculated_areas(text: &str, model: &Model, cube: &Cube) -> Vec<CalculatedArea> {
    let Ok(c) = compile(text, model, cube) else { return Vec::new() };
    let Ok(dims) = model.cube_dimensions(cube) else { return Vec::new() };
    fn stets(e: &CExpr) -> bool {
        match e {
            CExpr::Stet => true,
            CExpr::Continue | CExpr::Num(_) | CExpr::Str(_) => false,
            CExpr::Cell(..) | CExpr::DimElem(_) | CExpr::ConsolidateChildren(_) => false,
            CExpr::Neg(a) | CExpr::Not(a) | CExpr::PerElement(_, _, a) => stets(a),
            CExpr::Bin(_, a, b) => stets(a) || stets(b),
            CExpr::Db(cube, args) => stets(cube) || args.iter().any(stets),
            CExpr::Call(_, args) | CExpr::Consolidated(_, args) => args.iter().any(stets),
        }
    }
    let overlap = |a: &CStmt, b: &CStmt| {
        a.area.iter().all(|(p, x)| {
            b.area.iter().filter(|(q, _)| q == p).all(|(_, y)| x.iter().any(|id| y.binary_search(id).is_ok()))
        })
    };
    let mut out = Vec::new();
    for (strings, kind) in [(false, CellKind::Numeric), (true, CellKind::String)] {
        for (i, s) in c.statements.iter().enumerate() {
            if s.passes || !qualifier_applies(&s.qualifier, kind) {
                continue;
            }
            // (A statement for another kind of cell is passed over: it
            // leaves no cell of this kind stored.)
            let left = |t: &CStmt| qualifier_applies(&t.qualifier, kind) && stets(&t.expr);
            if c.statements[..i].iter().any(|t| left(t) && overlap(t, s)) {
                continue;
            }
            let of_kind = |p: usize, id: ElementId| match strings {
                true => lookup(&dims[p], dims[p].element_name(id)) == Some(id),
                false => leaf_number(&dims, p, id),
            };
            let area: Vec<(usize, Vec<ElementId>)> = s
                .area
                .iter()
                .map(|(p, ids)| (*p, ids.iter().copied().filter(|id| of_kind(*p, *id)).collect()))
                .collect();
            if area.iter().all(|(_, ids)| !ids.is_empty()) {
                out.push(CalculatedArea { strings, area });
            }
        }
    }
    out
}

/// Statements that compile but are likely programmed wrong (for a port's
/// report): a leaf statement that reads a dimension only through a fixed
/// total of it (`DB(.., 'All Currency', ..)` with no `!Currency`) gives the
/// same value at every leaf of that dimension in its area, so totals over
/// the dimension count it once per leaf. The reference server shows it once
/// where feeders reach only one of those leaves; here the statement is
/// taken as written. Likewise a leaf statement that is not zero where the
/// cells it reads are empty (`1 - ['x']`) adds that value for every leaf
/// of a total. Empty when the rules do not compile.
pub fn warnings(text: &str, model: &Model, cube: &Cube) -> Vec<RuleError> {
    let Ok(compiled) = compile(text, model, cube) else { return Vec::new() };
    let Ok(dims) = model.cube_dimensions(cube) else { return Vec::new() };
    let own = NameKey::new(cube.name());
    // Per position: whether the value can change along it, and a total of
    // it the expression reads at a fixed element.
    fn visit(
        e: &CExpr,
        own: &NameKey,
        dims: &[Arc<Dimension>],
        depends: &mut [bool],
        totals: &mut [Option<ElementId>],
    ) {
        let total = |p: usize, id: ElementId, totals: &mut [Option<ElementId>]| {
            if dims[p].element_type(id) == ElementType::Consolidated {
                totals[p].get_or_insert(id);
            }
        };
        match e {
            CExpr::DimElem(p) | CExpr::PerElement(_, p, _) => depends[*p] = true,
            CExpr::Cell(subst, _) => {
                for (p, d) in depends.iter_mut().enumerate() {
                    match subst.iter().find(|(q, _)| *q == p) {
                        Some((_, id)) => total(p, *id, totals),
                        None => *d = true,
                    }
                }
            }
            CExpr::Db(c, args) => {
                let same = matches!(&**c, CExpr::Str(n) if NameKey::new(n) == *own) && args.len() == dims.len();
                for (i, a) in args.iter().enumerate() {
                    match a {
                        CExpr::Str(name) if same => match lookup(&dims[i], name) {
                            Some(id) => total(i, id, totals),
                            None => depends[i] = true,
                        },
                        _ => visit(a, own, dims, depends, totals),
                    }
                }
                visit(c, own, dims, depends, totals);
            }
            CExpr::Neg(x) | CExpr::Not(x) => visit(x, own, dims, depends, totals),
            CExpr::Bin(_, a, b) => {
                visit(a, own, dims, depends, totals);
                visit(b, own, dims, depends, totals);
            }
            CExpr::Call(_, args) | CExpr::Consolidated(_, args) => {
                args.iter().for_each(|a| visit(a, own, dims, depends, totals))
            }
            CExpr::ConsolidateChildren(ps) => ps.iter().for_each(|p| depends[*p] = true),
            CExpr::Num(_) | CExpr::Str(_) | CExpr::Stet | CExpr::Continue => {}
        }
    }
    // The value where every cell the expression reads is empty, when it
    // does not depend on the elements of the cell.
    fn at_empty(e: &CExpr) -> Option<f64> {
        Some(match e {
            CExpr::Num(n) => *n,
            CExpr::Cell(..) | CExpr::Db(..) => 0.0,
            CExpr::Neg(x) => -at_empty(x)?,
            CExpr::Not(x) => f64::from(u8::from(at_empty(x)? == 0.0)),
            CExpr::Call(f, args) if f == "IF" && args.len() == 3 => {
                if at_empty(&args[0])? != 0.0 {
                    at_empty(&args[1])?
                } else {
                    at_empty(&args[2])?
                }
            }
            CExpr::Bin(op, a, b) => {
                let (l, r) = (at_empty(a)?, at_empty(b)?);
                let b = |x: bool| f64::from(u8::from(x));
                match op {
                    Op::Add => l + r,
                    Op::Sub => l - r,
                    Op::Mul => l * r,
                    Op::SafeDiv => {
                        if r == 0.0 {
                            0.0
                        } else {
                            l / r
                        }
                    }
                    Op::Div if r != 0.0 => l / r,
                    Op::Eq => b(l == r),
                    Op::Ne => b(l != r),
                    Op::Lt => b(l < r),
                    Op::Gt => b(l > r),
                    Op::Le => b(l <= r),
                    Op::Ge => b(l >= r),
                    Op::And => b(l != 0.0 && r != 0.0),
                    Op::Or => b(l != 0.0 || r != 0.0),
                    _ => return None,
                }
            }
            _ => return None,
        })
    }
    let mut out = Vec::new();
    for s in compiled.statements.iter().filter(|s| matches!(s.qualifier, Qualifier::Leaf | Qualifier::Any)) {
        if let Some(v) = at_empty(&s.expr).filter(|v| *v != 0.0 && v.is_finite()) {
            out.push(RuleError {
                line: s.line,
                message: format!(
                    "gives {v} where every cell it reads is empty, so totals over its area add {v} for each of their leaves                      (the reference server counts only the leaves its feeders reach). Give 0 when the cells it reads are empty, or calculate the total with a C: statement"
                ),
            });
        }
        let mut depends = vec![false; dims.len()];
        let mut totals = vec![None; dims.len()];
        visit(&s.expr, &own, &dims, &mut depends, &mut totals);
        for (p, id) in totals.iter().enumerate().filter_map(|(p, t)| t.map(|id| (p, id))) {
            if depends[p] {
                continue;
            }
            // A statement for one leaf of the dimension gives it once.
            let leaves: usize = match s.area.iter().find(|(q, _)| *q == p) {
                Some((_, ids)) => ids.iter().map(|i| dims[p].leaf_weights(*i).len()).sum(),
                None => dims[p].default_hierarchy().map_or(0, |h| {
                    (0..h.len())
                        .filter_map(|i| h.member_at(i))
                        .filter(|e| dims[p].element_type(*e).is_leaf())
                        .collect::<FxHashSet<_>>()
                        .len()
                }),
            };
            if leaves <= 1 {
                continue;
            }
            let (dim, total) = (dims[p].name(), dims[p].element_name(id));
            out.push(RuleError {
                line: s.line,
                message: format!(
                    "reads '{total}' of {dim} without !{dim}: the same value at each of {leaves} leaves of {dim}, so totals over {dim} count it {leaves} times \
                     (the reference server counts only the leaves its feeders reach). Calculate the total with a C: statement, or read !{dim}"
                ),
            });
        }
    }
    out
}

/// How consolidations over a leaf statement's cells are answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sparsity {
    /// From the consolidations of the cells it reads: no leaf is visited.
    ClosedForm,
    /// Always zero.
    Empty,
    /// Where the cell itself is stored (`STET`).
    Stored,
    /// Where the cells it reads are non-zero.
    Sources,
    /// Where a condition over dimension elements holds.
    Elements,
    /// Unknown: every leaf of its area (within the time budget).
    Dense,
}

/// A leaf statement as the engine treats it (diagnostics).
#[derive(Debug, Clone, PartialEq)]
pub struct StatementInfo {
    /// 1-based line of the statement in the rule text.
    pub line: usize,
    pub sparsity: Sparsity,
    /// Whether its leaves are evaluated by kernels (in parallel, against
    /// one view of the cells) when they have to be visited.
    pub kernel: bool,
    /// Whether it reads its own cube through `DB` (values of such
    /// statements are computed again after writes; their candidate cells
    /// are still brought up to date).
    pub reads_own_cube: bool,
}

/// The leaf statements of compiled rules, as the engine treats them: how
/// their consolidations are answered and how their leaves are evaluated.
pub fn describe(cube: &Cube, compiled: &Compiled) -> Vec<StatementInfo> {
    fn sparsity(s: &Support) -> Sparsity {
        match s {
            Support::Empty => Sparsity::Empty,
            Support::All => Sparsity::Dense,
            Support::Stored => Sparsity::Stored,
            Support::Gen(_) => Sparsity::Sources,
            Support::Pred { .. } => Sparsity::Elements,
            // The most selective part bounds the statement.
            Support::Inter(parts) => {
                let of: Vec<Sparsity> = parts.iter().map(sparsity).collect();
                [Sparsity::Empty, Sparsity::Stored, Sparsity::Sources, Sparsity::Elements]
                    .into_iter()
                    .find(|k| of.contains(k))
                    .unwrap_or(Sparsity::Dense)
            }
        }
    }
    // What `Kernel::expr` evaluates (the own-cube `DB` references by their
    // shape; the elements they name are only known per cell).
    fn kernel(e: &CExpr, cube: &Cube, own: &mut bool) -> bool {
        match e {
            CExpr::Num(_) | CExpr::Cell(..) | CExpr::PerElement(..) | CExpr::ConsolidateChildren(_) => true,
            CExpr::Neg(x) | CExpr::Not(x) => kernel(x, cube, own),
            CExpr::Bin(op, a, b) => {
                !matches!(op, Op::Concat | Op::SEq | Op::SNe | Op::SLt | Op::SGt | Op::SLe | Op::SGe)
                    && kernel(a, cube, own)
                    && kernel(b, cube, own)
            }
            CExpr::Call(f, args) if f == "IF" && args.len() == 3 => args.iter().all(|a| kernel(a, cube, own)),
            CExpr::Call(f, args) => {
                crate::scalar::signature(f.as_str()).is_some_and(|(takes, gives)| {
                    gives == crate::scalar::Returns::Num
                        && args.len() <= takes.len().min(2)
                        && takes.iter().all(|t| *t == crate::scalar::Returns::Num)
                }) && args.iter().all(|a| kernel(a, cube, own))
            }
            CExpr::Db(c, args) => {
                let CExpr::Str(n) = &**c else { return false };
                *own |= NameKey::new(n) == NameKey::new(cube.name());
                fn arg(a: &CExpr, cube: &Cube, own: &mut bool) -> bool {
                    match a {
                        CExpr::DimElem(_) | CExpr::Str(_) | CExpr::PerElement(..) => true,
                        CExpr::Call(f, xs) if f == "IF" && xs.len() == 3 => {
                            kernel(&xs[0], cube, own) && arg(&xs[1], cube, own) && arg(&xs[2], cube, own)
                        }
                        _ => false,
                    }
                }
                args.iter().all(|a| arg(a, cube, own))
            }
            _ => false,
        }
    }
    compiled
        .statements
        .iter()
        .filter(|s| matches!(s.qualifier, Qualifier::Any | Qualifier::Leaf))
        .map(|s| {
            let mut reads_own_cube = false;
            // (`STET` as the statement's result, see `Kernel::statement`.)
            fn statement(e: &CExpr, cube: &Cube, own: &mut bool) -> bool {
                match e {
                    CExpr::Stet | CExpr::Continue => true,
                    CExpr::Call(f, args) if f == "IF" && args.len() == 3 => {
                        kernel(&args[0], cube, own) && statement(&args[1], cube, own) && statement(&args[2], cube, own)
                    }
                    _ => kernel(e, cube, own),
                }
            }
            let kernel = statement(&s.expr, cube, &mut reads_own_cube);
            StatementInfo {
                line: s.line,
                sparsity: if s.linear.is_some() { Sparsity::ClosedForm } else { sparsity(&s.support) },
                kernel,
                reads_own_cube,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------
