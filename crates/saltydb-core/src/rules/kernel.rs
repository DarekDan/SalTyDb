//! The kernels: rule expressions evaluated over blocks of leaves from
//! tables made once per block, with the cells they keep.

use super::*;

/// Rounds a block of leaves is evaluated in (see `leaf_values`): all but
/// the last ask for the large totals they read instead of reading them. A
/// cell stops at the first total it has to ask for, so a chain of totals
/// read through totals (a cash cycle over day metrics over quarter-end
/// months over ledger totals) needs a round per link; a round that asks for
/// nothing ends the loop. (Three rounds left 6,900 totals of such a grid to
/// be read one by one in the last: 1.26 s, now 0.19.)
pub(super) const KERNEL_FETCH_ROUNDS: usize = 8;
/// Rounds go on past that for as long as each reads at least so many
/// totals together, up to `KERNEL_FETCH_MOST`: a chain longer than the
/// rounds (stock carried through 36 months, each month reading a total of
/// what was needed) left the links past the eighth to be read one by one,
/// 115,000 totals at 27 µs each where a round reads 4,800 in a few
/// milliseconds.
pub(super) const KERNEL_FETCH_WORTH: usize = 64;
pub(super) const KERNEL_FETCH_MOST: usize = 128;

/// Whether the leaves of a round ask for the large totals they read (to be
/// read together after it) or read them themselves: they ask in the first
/// rounds, and after those for as long as the round before read many.
pub(super) fn defers(round: usize, last_read: usize) -> bool {
    round + 1 < KERNEL_FETCH_ROUNDS || (last_read >= KERNEL_FETCH_WORTH && round + 1 < KERNEL_FETCH_MOST)
}
/// Totals given by a statement that send a block to the kernels however
/// small it is (see `read_many_inner`).
pub(super) const KERNEL_MIN_GIVEN: usize = 16;
/// Large totals a kernel reads by itself before it asks for the rest
/// together (a pool read by every leaf is one total, not worth a round).
pub(super) const KERNEL_FETCH_AFTER: u32 = 4;

/// Entries that fill a hash table of `buckets` buckets: one more doubles it
/// (a table is filled to seven eighths). A table capped at a power of two
/// took twice the bytes for its last eighth: per thread of a year of
/// balances, the rule cells and totals a kernel remembers were 86 MB where
/// they are 43 MB now.
pub(super) const fn filling(buckets: usize) -> usize {
    buckets / 8 * 7
}

/// Values of sub-expressions over dimension elements a kernel keeps.
pub(super) const KERNEL_FOREIGN_VALUES: usize = filling(1 << 18);

/// Leaves evaluated at a time.
pub(super) const KERNEL_BLOCK: usize = 1 << 18;

/// Rule cells a kernel follows through other rule cells before it gives up
/// (a rule that leads back to itself). Its stack grows on the heap.
pub(super) const KERNEL_DEPTH: u32 = 16_384;
/// Rule cells a kernel remembers per generation (see `MEMO_CELLS`).
pub(super) const KERNEL_MEMO_CELLS: usize = filling(1 << 20);
/// Totals of a cube with rules of this many leaf combinations or more are
/// taken from what the cube keeps when it can (see `Kernel::kept_total`).
pub(super) const KEPT_TOTAL_CELLS: u128 = 4096;
/// Largest dimension a kernel keeps per-element tables for.
pub(super) const KERNEL_TABLE_ELEMENTS: usize = 1 << 22;

/// A per-element value not worked out yet, and one that is not a number
/// (NaN payloads no computation produces).
pub(super) const VALUE_UNSET: u64 = 0x7FF8_0000_0000_0001;
pub(super) const VALUE_NONE: u64 = 0x7FF8_0000_0000_0002;
/// A total whose statements fall through: the sum of its leaves.
pub(super) const VALUE_SUM: u64 = 0x7FF8_0000_0000_0003;
/// A per-element target not worked out yet, and one that names no element.
pub(super) const TARGET_UNSET: u32 = u32::MAX - 1;
pub(super) const TARGET_NONE: u32 = u32::MAX;

/// A per-element expression and its values by element, filled on first use.
pub(super) struct ValueTable<'a> {
    pub(super) pos: usize,
    pub(super) expr: &'a CExpr,
    pub(super) slots: std::sync::OnceLock<Vec<std::sync::atomic::AtomicU64>>,
}

/// One argument of a `DB` reference a kernel can follow.
pub(super) enum DbArgPlan<'a> {
    /// `!dim` of a position of the reading cube over the same dimension.
    Keep(usize),
    /// A leaf named literally.
    Fixed(ElementId),
    /// A per-element expression: the element it names, by element.
    Table(u64, std::sync::OnceLock<Vec<std::sync::atomic::AtomicU32>>),
    /// `IF(condition, a, b)`: the condition evaluated per cell picks one
    /// (`DB('Price List', !Year, IF(closed, 'Actual', !Version), ...)`).
    Choose(&'a CExpr, Box<DbArgPlan<'a>>, Box<DbArgPlan<'a>>),
    /// `DIMNM` of the argument's own dimension at a place worked out per
    /// cell, from cells too (`DB('Curves', .., DIMNM('Age', ['Months on
    /// Book']), ..)`: the curve read at the age a cell holds): the element
    /// at that place, without its name being made and looked up. (No plan
    /// was made for such an argument: every cell whose statement had one
    /// was left to the general evaluation, 2.8 of the 4.3 s of a first read
    /// of three million such cells.)
    Place(&'a CExpr),
    /// A name the general evaluation works out from text cells and
    /// dimension elements (`DB('Rates', SUBST(DB(.., 'Rate Key'), 1,
    /// SCAN('|', DB(.., 'Rate Key')) - 1), ..)`: the tariff taken from a
    /// key), looked up as the general evaluation looks it up; the cell is
    /// read by the kernel. The name is worked out once per `shape` (the
    /// same text for every sub-expression written the same) and the
    /// elements of the `positions` it reads (`None`: more than four; once
    /// per cell then), where the cell's elements at `leaves` are leaves (see
    /// `named_positions`). `cells`: it reads text cells. (Without a plan
    /// the whole reference went to the general evaluation, the tariff's
    /// rule cells with it, for every cell, and two such references to a
    /// bill each worked the key out again: the bills and fixed charges of
    /// 12,000 meter-months took 1.65 s on one thread, 0.08 to 0.14 s now.)
    Named { expr: &'a CExpr, shape: u32, positions: Option<Box<[usize]>>, leaves: Box<[usize]>, cells: bool },
}

/// Whether the value of a `DB` argument is fixed for the cell's elements
/// at some positions (`lookup_only`), cells of the reading cube included:
/// a reference `[..]` reads the cell at the elements it does not name. That
/// holds where the cell's elements at those it names (`leaves`) are leaves:
/// at a total of one hierarchy, an element of another is the leaves under
/// both, which depends on the total.
fn named_positions(e: &CExpr, dims: usize, positions: &mut Vec<usize>, leaves: &mut Vec<usize>) -> bool {
    match e {
        CExpr::Cell(subst, _) => {
            positions.extend((0..dims).filter(|p| subst.iter().all(|(q, _)| q != p)));
            leaves.extend(subst.iter().map(|(p, _)| *p));
            true
        }
        CExpr::Db(cube, args) => {
            matches!(**cube, CExpr::Str(_)) && args.iter().all(|a| named_positions(a, dims, positions, leaves))
        }
        CExpr::Neg(x) | CExpr::Not(x) => named_positions(x, dims, positions, leaves),
        CExpr::Bin(_, a, b) => {
            named_positions(a, dims, positions, leaves) && named_positions(b, dims, positions, leaves)
        }
        CExpr::Call(f, _) if !f.of_elements() => false,
        CExpr::Call(_, args) => args.iter().all(|a| named_positions(a, dims, positions, leaves)),
        _ => dim_only(e, positions),
    }
}

impl DbPlan<'_> {
    /// Whether a reference with an argument naming no element reads 0, as
    /// the general evaluation answers (the empty text where the last
    /// argument names an element of text, which it looks up even after the
    /// unknown one): `false` where that cannot be told without it.
    fn unknown_reads_zero(&self, at: usize, dims: &[Arc<Dimension>], coords: &[ElementId]) -> bool {
        let last = self.args.len() - 1;
        at == last
            || match &self.args[last] {
                DbArgPlan::Fixed(_) => true,
                DbArgPlan::Keep(p) => dims[last].element_type(coords[*p]) != ElementType::String,
                _ => false,
            }
    }
}

/// A `DB` reference a kernel can follow: the cube (an index into the
/// kernel set) and its arguments.
pub(super) struct DbPlan<'a> {
    pub(super) target: usize,
    pub(super) args: Vec<DbArgPlan<'a>>,
}

/// A cube the rules lead to, with its cells held for the kernels.
pub(super) struct KernelSource {
    pub(super) cube: Arc<Cube>,
    pub(super) compiled: Option<Arc<std::result::Result<Compiled, RuleError>>>,
    pub(super) dims: Vec<Arc<Dimension>>,
    pub(super) detached: crate::store::DetachedView,
    /// Cells as they were (see `KernelSet::new`).
    pub(super) before: Option<Arc<crate::store::Overlay>>,
    /// The cells `before` holds (those written since then).
    pub(super) changed: Option<Arc<KeySet>>,
    /// The versions of the cube and of the cubes its rules read, as they
    /// were (set for every source of an evaluation as the cells were,
    /// changed or not: see `Kernel::kept_total`).
    pub(super) then: Option<(u64, Vec<u64>)>,
}

/// Most other cubes kernels follow `DB` references into.
pub(super) const KERNEL_SOURCES: usize = 16;

/// The cubes a cube's rules lead to (local, with rules that compile or
/// none), with their cells as this thread reads them.
pub(super) fn kernel_sources(model: &Model, cube: &Cube, compiled: &Compiled) -> Vec<KernelSource> {
    if !reads_here(model, cube, Some(compiled)) {
        return Vec::new();
    }
    let Some(reach) = reach(model, cube, compiled) else { return Vec::new() };
    if reach.cubes.len() > KERNEL_SOURCES {
        return Vec::new();
    }
    let mut out = Vec::new();
    for name in &reach.cubes {
        let Ok(other) = model.cube(name) else { continue };
        if std::ptr::eq(&**other, cube) || other.attribute_dimension().is_some() {
            continue;
        }
        let Ok(dims) = model.cube_dims(other) else { continue };
        let compiled = model.compiled_rules(other);
        out.push(KernelSource {
            cube: other.clone(),
            compiled,
            dims: dims.to_vec(),
            detached: other.detached_view(),
            before: None,
            changed: None,
            then: None,
        });
    }
    out
}

/// What the kernels of one consolidation share for one cube: its cells,
/// what its rules' dimension functions give per element (worked out once,
/// by whichever thread needs it first), and the `DB` references they can
/// follow.
pub(super) struct KernelTables<'a> {
    pub(super) model: &'a Model,
    pub(super) cube: &'a Cube,
    /// None: the cube has no (compiling) rules.
    pub(super) compiled: Option<&'a Compiled>,
    pub(super) dims: &'a [Arc<Dimension>],
    pub(super) detached: &'a crate::store::DetachedView,
    /// Cells as they were, written over the view (to evaluate leaves as of
    /// an earlier version).
    pub(super) before: Option<&'a Arc<crate::store::Overlay>>,
    /// Whether the kernels evaluate leaves as they were (this cube's cells
    /// may be unchanged, and the cells of cubes its rules read not).
    pub(super) as_was: bool,
    /// Then, the versions of the cube and of the cubes its rules read,
    /// when known (a cube the rules lead to: see `Kernel::kept_total`).
    pub(super) then: Option<(u64, &'a [u64])>,
    /// The cells of this cube written since then (a cube the rules lead
    /// to, read as it was), and whether the cubes its own rules read are
    /// as they were then: see `Kernel::unchanged_total`.
    pub(super) changed: Option<&'a KeySet>,
    pub(super) reads_as_then: std::sync::OnceLock<bool>,
    /// The elements of the cells in `changed`, by position.
    pub(super) changed_ids: std::sync::OnceLock<Vec<FxHashSet<ElementId>>>,
    pub(super) values: FxHashMap<u64, ValueTable<'a>>,
    /// `DB` references a kernel can follow, by node address.
    pub(super) db: FxHashMap<usize, DbPlan<'a>>,
    /// Sub-expressions a kernel leaves to the general evaluation, by node
    /// address: text and functions over dimension elements (`false`), or
    /// over text cells too (`true`). See [`KernelTables::foreign`].
    pub(super) foreign: FxHashMap<usize, bool>,
    /// The shapes of the names `DB` arguments work out (see
    /// [`DbArgPlan::Named`]): a number for each way of writing one.
    pub(super) shapes: FxHashMap<String, u32>,
    /// Every cube is read here (no router to other nodes): cells may be
    /// left to the general evaluation, which the kernels' threads run
    /// without the router.
    pub(super) local: bool,
    /// Totals of this cube too large for a kernel to walk that leaves
    /// asked for, and those read for them since (see `KernelSet::fetch`).
    pub(super) wanted: parking_lot::Mutex<FxHashSet<Box<[ElementId]>>>,
    pub(super) fetched: parking_lot::RwLock<Fetched>,
    /// The cube's addresses in 64 bits, where its ids fit them (see
    /// [`Fetched`]).
    pub(super) packing64: Option<keyset::Packing>,
    /// Totals of this cube's stored cells the kernels walked (a cube
    /// without rules, as a lookup cube is): a kernel is made for every part
    /// of a block, and each summed the totals its leaves read again. (Not
    /// those of a cube with rules: which kernel works a total out would
    /// then show in the work counted.)
    /// Whether each was summed here (to be kept with the cube when the
    /// kernels are done) or found kept with it.
    pub(super) summed: parking_lot::RwLock<FxHashMap<Box<[ElementId]>, (f64, bool)>>,
    /// What those totals are kept with the cube under (see
    /// `Cube::stored_sum`): its structure and the version of the snapshot
    /// read, where the cube has no rules that calculate, its cells are read
    /// as they are, here, with nothing written over them. They outlast the
    /// evaluation: a grid read again sums none of them.
    pub(super) stored_at: Option<(u64, u64)>,
    /// What the kernels' cells are kept with the cube under (see
    /// `KeptCells`), worked out here, on the thread that reads at the
    /// snapshot: the kernels of large blocks run on threads of their own,
    /// which have none, and kept nothing.
    pub(super) kept: Option<(u64, u64, u64)>,
    /// Whether the kernels add the cells they worked out to those kept
    /// with the cube when they are done (see `KernelSet::giving`).
    pub(super) give: std::sync::atomic::AtomicBool,
    /// How the address of a cell of more than six positions packs into
    /// 128 bits, where the ids of the cube's dimensions fit (see
    /// `memo_key`).
    pub(super) packing: Option<keyset::Packing>,
    /// Shared chained-cell cache across blocks of a single consolidation run
    /// (so blocks past `KERNEL_BLOCK` reuse earlier periods' chained cells
    /// even when `give` is false).
    pub(super) run_chain: Shards,
    pub(super) run_chain_len: std::sync::atomic::AtomicUsize,
    /// When `true`, blocks of this consolidation share independent series
    /// across blocks (e.g. `Period` is not dimension 0), so kernels spill
    /// their `chain` into `run_chain` on drop even when `give` is false.
    pub(super) share_run_chain: std::sync::atomic::AtomicBool,
}

/// The tables of a cube and of every cube its rules lead to (index 0: the
/// cube itself).
pub(super) struct KernelSet<'a> {
    pub(super) tables: Vec<KernelTables<'a>>,
}

impl<'a> KernelSet<'a> {
    pub(super) fn new(
        model: &'a Model,
        cube: &'a Cube,
        compiled: &'a Compiled,
        dims: &'a [Arc<Dimension>],
        detached: &'a crate::store::DetachedView,
        sources: &'a [KernelSource],
        before: Option<&'a Arc<crate::store::Overlay>>,
    ) -> Self {
        // With `before` (the cube's cells as they were), the sources' cells
        // as they were too.
        let mut tables = vec![KernelTables::new(model, cube, Some(compiled), dims, detached, before)];
        for s in sources {
            let compiled = s.compiled.as_deref().and_then(|c| c.as_ref().ok());
            let was = before.and(s.before.as_ref());
            let mut t = KernelTables::new(model, &s.cube, compiled, &s.dims, &s.detached, was);
            // As the cells were, a source whose own cells did not change is
            // read as it was too: the cubes its rules read may have (a
            // price written: the sales' revenue). Neither the cells kept
            // with it nor its totals as they are now stand for it; they did
            // (a margin read through an allocation after a price was
            // written was brought up to date with the sales as they are).
            if before.is_some() {
                t.as_was = true;
                t.kept = None;
                t.stored_at = None;
            }
            t.then = before.and(s.then.as_ref()).map(|(v, d)| (*v, &d[..]));
            t.changed = was.and(s.changed.as_deref());
            tables.push(t);
        }
        let names: Vec<(NameKey, usize)> =
            tables.iter().enumerate().map(|(i, t)| (NameKey::new(t.cube.name()), i)).collect();
        let all_dims: Vec<&'a [Arc<Dimension>]> = tables.iter().map(|t| t.dims).collect();
        for t in tables.iter_mut() {
            if let Some(c) = t.compiled {
                for st in &c.statements {
                    t.index(&st.expr, &names, &all_dims);
                }
            }
        }
        KernelSet { tables }
    }

    /// Kernels evaluating this many leaves or more read the cells kept
    /// with the cube but do not add theirs: what one slice works out is kept
    /// as the slice, and pouring each thread's remembered cells into the
    /// shared maps (a running balance's 2.85M leaves on 11 threads: 121
    /// kernels, up to a million cells each) took 0.43 s of 2.0.
    pub(super) fn giving(self, leaves: usize) -> Self {
        if leaves >= KEEP_GIVEN_BELOW {
            for t in &self.tables {
                t.give.store(false, std::sync::atomic::Ordering::Relaxed);
            }
        }
        self
    }

    /// Reads the totals the kernels asked for, those of a cube together:
    /// one pass over the leaves under all of them. (A ledger taking each
    /// month's sales of each company from a sales cube read 1,500 totals
    /// one at a time, each listing and evaluating its own few hundred
    /// leaves: 3.2 s where one pass over all of them takes a fraction.)
    /// How many were read.
    pub(super) fn fetch(&self) -> usize {
        let mut any = 0;
        for t in &self.tables {
            let mut wanted: Vec<Box<[ElementId]>> = std::mem::take(&mut *t.wanted.lock()).into_iter().collect();
            if wanted.is_empty() {
                continue;
            }
            wanted.sort_unstable_by(|a, b| keyset::key_cmp(a, b));
            let cells: Vec<&[ElementId]> = wanted.iter().map(|c| &**c).collect();
            // Those that fill a box of the cube are read together, the
            // rest in boxes of their own: read as one, a month's totals of
            // every material and a handful of later months' made a box of
            // all those months, three to thirteen times the cells.
            for group in fetch_groups(cells) {
                // (An error is left to the read of the one cell it is in.)
                // (The values are kept here: the slices that work out many
                // are not kept besides. Those of a few are, to be brought
                // up to date after a write instead of summed again.)
                let read = || t.model.read_many(t.cube, &group);
                let read = if keeps_slices(group.len()) { read() } else { crate::slice::keeping_none(read) };
                let Ok(values) = read else { continue };
                let mut fetched = t.fetched.write();
                for (c, v) in group.iter().zip(values) {
                    if let CellValue::Number(v) = v {
                        fetched.insert(t.packing64.as_ref(), c, v);
                        any += 1;
                    }
                }
            }
        }
        any
    }
}

/// Cells split so that each group about fills the box its elements span:
/// while a group's box is more than half again its cells, it is split by the
/// position with the fewest elements among them.
pub(super) fn boxes<'c>(cells: Vec<&'c [ElementId]>, depth: usize) -> Vec<Vec<&'c [ElementId]>> {
    let Some(first) = cells.first() else { return Vec::new() };
    let mut seen: Vec<FxHashSet<ElementId>> = vec![FxHashSet::default(); first.len()];
    for c in &cells {
        for (s, e) in seen.iter_mut().zip(c.iter()) {
            s.insert(*e);
        }
    }
    let spanned = seen.iter().fold(1u128, |a, s| a.saturating_mul(s.len() as u128));
    let by = seen.iter().enumerate().filter(|(_, s)| s.len() > 1).min_by_key(|(_, s)| s.len()).map(|(p, _)| p);
    let (Some(by), true) = (by, 2 * spanned > 3 * cells.len() as u128 && depth < 4 && cells.len() >= BOX_CELLS) else {
        return vec![cells];
    };
    let mut parts: FxHashMap<ElementId, Vec<&'c [ElementId]>> = FxHashMap::default();
    for c in cells {
        parts.entry(c[by]).or_default().push(c);
    }
    let mut parts: Vec<(ElementId, Vec<&'c [ElementId]>)> = parts.into_iter().collect();
    parts.sort_unstable_by_key(|(e, _)| *e);
    // (Small ones are not worth a read each: put together again.)
    let (mut out, mut rest) = (Vec::new(), Vec::new());
    for (_, part) in parts {
        if part.len() >= BOX_CELLS {
            out.extend(boxes(part, depth + 1));
        } else {
            rest.extend(part);
        }
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

/// Totals the kernels fetch in one read at most. A read holds a few tables
/// of its cells while it lasts, 16 to 24 bytes a cell each: the band totals
/// of a year of balances, 8.3 million in one read, held 2.3 GB of them at
/// once; in parts of a million, a year of balances peaked at 1.75 GB, in
/// parts of 262,144 at 1.66 GB in the same time (fewer gain nothing more).
/// In order, those after one another span a part of the box as narrow as
/// they are few: the leaves under them are not read again.
pub(super) const FETCH_CELLS: usize = 1 << 18;

/// Totals the kernels fetched (see `KernelSet::fetch`): by their address
/// in 64 bits where the cube's ids fit them, a box of ids otherwise. (Boxed,
/// the 13 million band totals of a year of balances took about 700 MB, a
/// table of 24 bytes an entry and an allocation per address; 285 MB
/// packed.)
#[derive(Default)]
pub(super) struct Fetched {
    packed: FxHashMap<u64, f64>,
    boxed: FxHashMap<Box<[ElementId]>, f64>,
}

impl Fetched {
    fn key(packing: Option<&keyset::Packing>, coords: &[ElementId]) -> Option<u64> {
        let (k, over) = packing?.pack(coords);
        (!over).then_some(k as u64)
    }

    pub(super) fn insert(&mut self, packing: Option<&keyset::Packing>, coords: &[ElementId], v: f64) {
        match Self::key(packing, coords) {
            Some(k) => self.packed.insert(k, v),
            None => self.boxed.insert(coords.into(), v),
        };
    }

    pub(super) fn get(&self, packing: Option<&keyset::Packing>, coords: &[ElementId]) -> Option<f64> {
        match Self::key(packing, coords) {
            Some(k) => self.packed.get(&k),
            None => self.boxed.get(coords),
        }
        .copied()
    }
}

/// The reads of cells the kernels asked for: in the boxes they about fill
/// (see `boxes`), each in order and in parts of at most `FETCH_CELLS`.
pub(super) fn fetch_groups(cells: Vec<&[ElementId]>) -> Vec<Vec<&[ElementId]>> {
    let mut out = Vec::new();
    for group in boxes(cells, 0) {
        if group.len() <= FETCH_CELLS {
            out.push(group);
        } else {
            out.extend(group.chunks(FETCH_CELLS).map(<[_]>::to_vec));
        }
    }
    out
}

/// Reads of more cells than this that the kernels fetch keep no slices
/// with the cube (see `keeping_none`).
pub(super) const FETCH_KEPT_CELLS: usize = 1 << 16;

/// Whether the slices of a read of `cells` the kernels fetch are kept.
pub(super) const fn keeps_slices(cells: usize) -> bool {
    cells <= FETCH_KEPT_CELLS
}

/// Fewer cells than this are not split off into a box of their own.
const BOX_CELLS: usize = 64;

/// The totals of stored cells the kernels summed are kept with the cube
/// when they are done, in one batch (see `KernelTables::stored_at`).
impl Drop for KernelTables<'_> {
    fn drop(&mut self) {
        let Some(at) = self.stored_at else { return };
        let summed = self.summed.get_mut();
        if summed.values().any(|(_, new)| *new) {
            self.cube.keep_stored_sums(at, summed.iter().filter(|(_, (_, new))| *new).map(|(k, (v, _))| (&**k, *v)));
        }
    }
}

impl<'a> KernelTables<'a> {
    pub(super) fn new(
        model: &'a Model,
        cube: &'a Cube,
        compiled: Option<&'a Compiled>,
        dims: &'a [Arc<Dimension>],
        detached: &'a crate::store::DetachedView,
        before: Option<&'a Arc<crate::store::Overlay>>,
    ) -> Self {
        KernelTables {
            model,
            cube,
            compiled,
            dims,
            detached,
            before,
            as_was: before.is_some(),
            then: None,
            changed: None,
            reads_as_then: std::sync::OnceLock::new(),
            changed_ids: std::sync::OnceLock::new(),
            values: FxHashMap::default(),
            db: FxHashMap::default(),
            foreign: FxHashMap::default(),
            shapes: FxHashMap::default(),
            local: reads_here(model, cube, compiled),
            wanted: Default::default(),
            fetched: Default::default(),
            summed: Default::default(),
            stored_at: None,
            kept: None,
            give: std::sync::atomic::AtomicBool::new(true),
            packing64: {
                let bits: Vec<u8> = dims
                    .iter()
                    .map(|d| (usize::BITS - d.id_capacity().saturating_sub(1).leading_zeros()).clamp(1, 32) as u8)
                    .collect();
                keyset::Packing::within(&bits, 64)
            },
            packing: (dims.len() > 6)
                .then(|| {
                    let bits: Vec<u8> = dims
                        .iter()
                        .map(|d| (usize::BITS - d.id_capacity().saturating_sub(1).leading_zeros()).clamp(1, 32) as u8)
                        .collect();
                    keyset::Packing::new(dims.len(), Some(&bits))
                })
                .flatten(),
            run_chain: Shards::new(),
            run_chain_len: Default::default(),
            share_run_chain: std::sync::atomic::AtomicBool::new(false),
        }
        .with_kept()
    }

    pub(super) fn with_kept(mut self) -> Self {
        // (Cells as they are, of a snapshot, with nothing written over
        // them, and every cube here.)
        self.kept = (|| {
            let compiled = self.compiled?;
            let snapshot = self.cube.snapshot_version()?;
            if self.as_was || !self.local || self.detached.has_overlay() {
                return None;
            }
            let stamp = dependency_stamp(self.model, self.cube, compiled);
            cacheable(stamp).then(|| (snapshot, stamp, rules_structure(self.model, self.cube, compiled)))
        })();
        // (A cube whose rules calculate nothing, or do not compile, is read
        // as its stored cells, and so are the totals kept for it.)
        self.stored_at = (|| {
            if self.compiled.is_some() {
                return None;
            }
            let snapshot = self.cube.snapshot_version()?;
            if self.as_was || !self.local || self.detached.has_overlay() {
                return None;
            }
            Some((crate::model::structure_stamp(self.dims), snapshot))
        })();
        self
    }

    /// Whether the general evaluation can stand in for a kernel on a
    /// sub-expression: it reads dimension elements (text, functions, dates
    /// put together from elements) and at most text cells, never a number a
    /// kernel would follow. `Some(true)` when it reads text cells.
    pub(super) fn foreign(&self, e: &CExpr) -> Option<bool> {
        match e {
            CExpr::Num(_) | CExpr::Str(_) | CExpr::DimElem(_) | CExpr::PerElement(..) => Some(false),
            CExpr::Neg(x) | CExpr::Not(x) => self.foreign(x),
            CExpr::Bin(_, a, b) => Some(self.foreign(a)? | self.foreign(b)?),
            // (ISLEAF looks at the whole cell, an attribute rules give at
            // cells of any cube.)
            CExpr::Call(f, _) if !f.of_elements() => None,
            CExpr::Call(_, args) => args.iter().try_fold(false, |cells, a| Some(cells | self.foreign(a)?)),
            CExpr::Cell(subst, _) => self.to_text(subst).then_some(true),
            CExpr::Db(c, args) => {
                let CExpr::Str(n) = &**c else { return None };
                let cube = self.model.cube(n).ok()?;
                let dims = self.model.cube_dims(cube).ok()?;
                if dims.len() != args.len() {
                    return None;
                }
                // (Numbers too: a period number read through the attributes
                // of an attribute, `NUMBR(DB('}ElementAttributes_Period',
                // DB(..), 'Number'))`, sent every cell of a total to the
                // general evaluation.)
                for a in args {
                    self.foreign(a)?;
                }
                Some(true)
            }
            _ => None,
        }
    }

    /// Whether a reference to a cell is to one of text.
    fn to_text(&self, subst: &[(usize, ElementId)]) -> bool {
        subst.iter().any(|(p, id)| *p + 1 == self.dims.len() && self.dims[*p].element_type(*id) == ElementType::String)
    }

    pub(super) fn index(&mut self, e: &'a CExpr, names: &[(NameKey, usize)], all_dims: &[&'a [Arc<Dimension>]]) {
        // What the kernels do not evaluate themselves (see `Kernel::expr`).
        let asked = match e {
            CExpr::Bin(Op::Concat | Op::SEq | Op::SNe | Op::SLt | Op::SGt | Op::SLe | Op::SGe, ..) | CExpr::Db(..) => {
                true
            }
            CExpr::Cell(subst, _) => self.to_text(subst),
            CExpr::Call(f, args) => {
                f != "IF"
                    && !crate::scalar::signature(f.as_str()).is_some_and(|(takes, gives)| {
                        gives == crate::scalar::Returns::Num
                            && args.len() <= takes.len().min(2)
                            && takes.iter().all(|t| *t == crate::scalar::Returns::Num)
                    })
            }
            _ => false,
        };
        if asked {
            if let Some(cells) = self.foreign(e) {
                self.foreign.insert(std::ptr::from_ref(e) as usize, cells);
            }
        }
        match e {
            CExpr::PerElement(id, pos, inner) => {
                self.values.entry(*id).or_insert_with(|| ValueTable {
                    pos: *pos,
                    expr: inner,
                    slots: Default::default(),
                });
            }
            CExpr::Db(c, args) => {
                let target = match &**c {
                    CExpr::Str(n) => names.iter().find(|(k, _)| *k == NameKey::new(n)).map(|(_, i)| *i),
                    _ => None,
                };
                if let Some(target) = target {
                    let tdims = all_dims[target];
                    if args.len() == tdims.len() {
                        let dims = self.dims;
                        fn arg<'a>(
                            t: &KernelTables<'a>,
                            shapes: &mut FxHashMap<String, u32>,
                            a: &'a CExpr,
                            dims: &[Arc<Dimension>],
                            tdim: &Arc<Dimension>,
                            last: bool,
                        ) -> Option<DbArgPlan<'a>> {
                            match a {
                                CExpr::DimElem(p) if Arc::ptr_eq(&dims[*p], tdim) => Some(DbArgPlan::Keep(*p)),
                                // A leaf or a consolidation (summed from its
                                // leaves). (One naming no element is left to
                                // the general evaluation, as before.)
                                CExpr::Str(n) => lookup(tdim, n)
                                    .filter(|id| !last || tdim.element_type(*id) != ElementType::String)
                                    .map(DbArgPlan::Fixed),
                                CExpr::PerElement(id, ..) => Some(DbArgPlan::Table(*id, Default::default())),
                                CExpr::Call(f, xs) if f == "IF" && xs.len() == 3 => Some(DbArgPlan::Choose(
                                    &xs[0],
                                    Box::new(arg(t, shapes, &xs[1], dims, tdim, last)?),
                                    Box::new(arg(t, shapes, &xs[2], dims, tdim, last)?),
                                )),
                                // (Of the dimension the argument is for, by
                                // its default hierarchy: the element named
                                // is the element at the place.)
                                CExpr::Call(f, xs)
                                    if f == "DIMNM"
                                        && matches!(xs.as_slice(), [CExpr::Str(d), _] if NameKey::new(d) == NameKey::new(tdim.name())) =>
                                {
                                    Some(DbArgPlan::Place(&xs[1]))
                                }
                                _ => {
                                    let cells = t.foreign(a)?;
                                    // (Written the same, the same text: the
                                    // derived form spells out every node.)
                                    let next = shapes.len() as u32;
                                    let shape = *shapes.entry(format!("{a:?}")).or_insert(next);
                                    // (Counted once each: a key taken apart
                                    // reads its three positions twice.)
                                    let (mut positions, mut leaves) = (Vec::new(), Vec::new());
                                    let only = named_positions(a, t.dims.len(), &mut positions, &mut leaves);
                                    positions.sort_unstable();
                                    positions.dedup();
                                    leaves.sort_unstable();
                                    leaves.dedup();
                                    let positions =
                                        (only && positions.len() <= 4).then(|| positions.into_boxed_slice());
                                    Some(DbArgPlan::Named { expr: a, shape, positions, leaves: leaves.into(), cells })
                                }
                            }
                        }
                        let mut shapes = std::mem::take(&mut self.shapes);
                        let plan: Option<Vec<DbArgPlan<'a>>> = args
                            .iter()
                            .enumerate()
                            .map(|(i, a)| arg(self, &mut shapes, a, dims, &tdims[i], i + 1 == tdims.len()))
                            .collect();
                        self.shapes = shapes;
                        if let Some(args) = plan {
                            self.db.insert(std::ptr::from_ref(e) as usize, DbPlan { target, args });
                        }
                    }
                }
                self.index(c, names, all_dims);
                for a in args {
                    self.index(a, names, all_dims);
                }
            }
            CExpr::Neg(x) | CExpr::Not(x) => self.index(x, names, all_dims),
            CExpr::Bin(_, a, b) => {
                self.index(a, names, all_dims);
                self.index(b, names, all_dims);
            }
            CExpr::Call(_, args) => {
                for a in args {
                    self.index(a, names, all_dims);
                }
            }
            _ => {}
        }
    }

    /// The address a rule cell is remembered under. Beyond six positions
    /// it is packed where it fits: an address apiece on the heap was 100
    /// bytes a cell and more, and the kernels of a running balance over
    /// twelve dimensions held 1.2 GB of them between them.
    #[inline]
    pub(super) fn memo_key(&self, coords: &[ElementId]) -> MemoKey {
        if coords.len() > 6 {
            if let Some(p) = &self.packing {
                let (k, over) = p.pack(coords);
                if !over {
                    return MemoKey::Packed(k as u64, (k >> 64) as u64);
                }
            }
        }
        MemoKey::of(coords)
    }

    /// The address a rule cell or total is kept under in the kernels' tables.
    #[inline]
    pub(super) fn cell_key(&self, coords: &[ElementId]) -> CellKey {
        if let Some(p) = &self.packing64 {
            let (k, over) = p.pack(coords);
            if !over {
                return CellKey::Packed(k as u64);
            }
        }
        CellKey::Wide(self.memo_key(coords))
    }

    pub(super) fn eval(&self, expr: &CExpr, coords: &[ElementId]) -> Option<RV> {
        let compiled = self.compiled?;
        let ctx =
            Ctx { model: self.model, cube: self.cube, compiled, dims: self.dims, coords, leaf: false, totals: None };
        eval(&ctx, expr).ok()
    }

    /// The numeric value of a per-element expression at a cell (`None`: it
    /// is not a number there, or has no table).
    pub(super) fn value(&self, id: u64, coords: &[ElementId]) -> Option<f64> {
        use std::sync::atomic::{AtomicU64, Ordering};
        let t = self.values.get(&id)?;
        let size = self.dims[t.pos].id_capacity();
        if size > KERNEL_TABLE_ELEMENTS {
            return None;
        }
        let slots = t.slots.get_or_init(|| (0..size).map(|_| AtomicU64::new(VALUE_UNSET)).collect());
        let slot = slots.get(coords[t.pos] as usize)?;
        let mut bits = slot.load(Ordering::Relaxed);
        if bits == VALUE_UNSET {
            bits = match self.eval(t.expr, coords) {
                Some(RV::Num(n)) if n.is_nan() => f64::NAN.to_bits(),
                Some(RV::Num(n)) => n.to_bits(),
                _ => VALUE_NONE,
            };
            slot.store(bits, Ordering::Relaxed);
        }
        (bits != VALUE_NONE).then(|| f64::from_bits(bits))
    }

    /// The element of `dim` a per-element `DB` argument names at a cell:
    /// `Some(None)` when it names none, `None` without a table.
    pub(super) fn target(
        &self,
        dim: &Dimension,
        id: u64,
        slots: &std::sync::OnceLock<Vec<std::sync::atomic::AtomicU32>>,
        coords: &[ElementId],
    ) -> Option<Option<ElementId>> {
        use std::sync::atomic::{AtomicU32, Ordering};
        let t = self.values.get(&id)?;
        let size = self.dims[t.pos].id_capacity();
        if size > KERNEL_TABLE_ELEMENTS {
            return None;
        }
        let slots = slots.get_or_init(|| (0..size).map(|_| AtomicU32::new(TARGET_UNSET)).collect());
        let slot = slots.get(coords[t.pos] as usize)?;
        let mut found = slot.load(Ordering::Relaxed);
        if found == TARGET_UNSET {
            found = lookup(dim, &self.eval(t.expr, coords)?.text()).unwrap_or(TARGET_NONE);
            slot.store(found, Ordering::Relaxed);
        }
        Some((found != TARGET_NONE).then_some(found))
    }
}

/// A cell address on the stack (up to 32 dimensions).
pub(super) struct KeyBuf {
    pub(super) stack: [ElementId; 32],
    pub(super) heap: Vec<ElementId>,
    pub(super) len: usize,
}

/// A remembered rule cell's address: inline up to six positions, packed
/// into 128 bits where the cube's ids fit (see `KernelTables::memo_key`).
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum MemoKey {
    Small([ElementId; 6], u8),
    Packed(u64, u64),
    Large(Box<[ElementId]>),
}

impl MemoKey {
    #[inline]
    pub(super) fn of(coords: &[ElementId]) -> MemoKey {
        if coords.len() <= 6 {
            let mut k = [0; 6];
            k[..coords.len()].copy_from_slice(coords);
            MemoKey::Small(k, coords.len() as u8)
        } else {
            MemoKey::Large(coords.into())
        }
    }
}

/// A rule cell's or a total's address as a kernel's tables keep it: packed
/// into 64 bits where the cube's ids fit (a slot of 17 bytes, where an
/// address of six elements in the key itself took 41: the kernels of a year
/// of balances held 527 MB of rule cells and 369 MB of totals so), else a
/// `MemoKey` (see `KernelTables::cell_key`).
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum CellKey {
    Packed(u64),
    Wide(MemoKey),
}

/// Values by `CellKey`, the packed ones in a table of their own.
#[derive(Clone, Default)]
pub(super) struct CellMap<V> {
    pub(super) packed: FxHashMap<u64, V>,
    pub(super) wide: FxHashMap<MemoKey, V>,
}

impl<V: Copy> CellMap<V> {
    pub(super) fn get(&self, k: &CellKey) -> Option<V> {
        match k {
            CellKey::Packed(p) => self.packed.get(p),
            CellKey::Wide(w) => self.wide.get(w),
        }
        .copied()
    }

    pub(super) fn contains(&self, k: &CellKey) -> bool {
        match k {
            CellKey::Packed(p) => self.packed.contains_key(p),
            CellKey::Wide(w) => self.wide.contains_key(w),
        }
    }

    pub(super) fn insert(&mut self, k: CellKey, v: V) {
        match k {
            CellKey::Packed(p) => self.packed.insert(p, v),
            CellKey::Wide(w) => self.wide.insert(w, v),
        };
    }

    pub(super) fn len(&self) -> usize {
        self.packed.len() + self.wide.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.packed.is_empty() && self.wide.is_empty()
    }

    pub(super) fn clear(&mut self) {
        self.packed.clear();
        self.wide.clear();
    }

    pub(super) fn into_entries(self) -> impl Iterator<Item = (CellKey, V)> {
        let packed = self.packed.into_iter().map(|(k, v)| (CellKey::Packed(k), v));
        packed.chain(self.wide.into_iter().map(|(k, v)| (CellKey::Wide(k), v)))
    }

    /// The bytes its tables hold, for addresses of `arity` elements (an
    /// address of more than six that does not pack is on the heap).
    pub(super) fn bytes(&self, arity: usize) -> usize {
        use crate::heap::{boxed, map};
        let large = match arity > 6 {
            true => self.wide.keys().filter(|key| matches!(key, MemoKey::Large(_))).count(),
            false => 0,
        };
        map(&self.packed) + map(&self.wide) + boxed::<ElementId>(large, arity)
    }
}

impl KeyBuf {
    /// A key of `len` positions to fill in.
    pub(super) fn zeroed(len: usize) -> KeyBuf {
        let mut b = KeyBuf { stack: [0; 32], heap: Vec::new(), len };
        if len > b.stack.len() {
            b.heap = vec![0; len];
        }
        b
    }

    pub(super) fn new(coords: &[ElementId]) -> KeyBuf {
        let mut b = KeyBuf { stack: [0; 32], heap: Vec::new(), len: coords.len() };
        if coords.len() <= b.stack.len() {
            b.stack[..coords.len()].copy_from_slice(coords);
        } else {
            b.heap = coords.to_vec();
        }
        b
    }

    pub(super) fn key(&mut self) -> &mut [ElementId] {
        if self.heap.is_empty() {
            &mut self.stack[..self.len]
        } else {
            &mut self.heap
        }
    }
}

/// One thread's kernels: one per cube of a kernel set (index 0: the cube
/// being consolidated).
pub(super) struct Kernels<'a> {
    pub(super) kernels: Vec<Kernel<'a>>,
    /// Large totals are asked for (`KernelTables::wanted`) instead of read
    /// once a kernel has read a few, and the leaf answers `None` with
    /// `deferred` set.
    pub(super) defer: bool,
    pub(super) deferred: Cell<bool>,
    /// Totals of more than `SLICE_TOTAL_CELLS` leaves are read with the
    /// others asked for (a grid's totals that statements give), not walked.
    pub(super) slice_totals: bool,
    /// Kernels of the same cubes as they are, for kernels of the cubes as
    /// they were: a total nothing was written under is taken from them
    /// (see `Kernel::unchanged_total`).
    pub(super) now: Option<&'a Kernels<'a>>,
}

impl<'a> Kernels<'a> {
    pub(super) fn new(set: &'a KernelSet<'a>) -> Self {
        Kernels::deferring(set, false)
    }

    pub(super) fn deferring(set: &'a KernelSet<'a>, defer: bool) -> Self {
        Kernels {
            kernels: set.tables.iter().map(Kernel::new).collect(),
            defer,
            deferred: Cell::new(false),
            slice_totals: false,
            now: None,
        }
    }

    /// Takes over the totals other kernels of the same tables summed (not
    /// the rule cells they remembered: one given up for a total asked for
    /// later is worked out again).
    pub(super) fn with_totals_of(self, other: &Kernels<'a>) -> Self {
        for (to, from) in self.kernels.iter().zip(&other.kernels) {
            to.sums.replace(from.sums.borrow().clone());
        }
        self
    }

    /// The value of a numeric leaf cell of the cube being consolidated.
    pub(super) fn leaf(&self, coords: &[ElementId], depth: u32) -> Option<f64> {
        self.kernels[0].leaf(self, coords, depth)
    }

    /// The value of a numeric leaf cell of the cube being consolidated, with
    /// a plain stored source value carried alongside it from the sparsity scan.
    pub(super) fn leaf_with_carried(
        &self,
        coords: &[ElementId],
        subst: &[(usize, ElementId)],
        val: f64,
    ) -> Option<f64> {
        let k0 = &self.kernels[0];
        if k0.tables.as_was || k0.tables.detached.has_overlay() {
            return k0.leaf(self, coords, 0);
        }
        let _guard = Reset(&k0.carried_top, k0.carried_top.replace(Some((subst as *const [(usize, ElementId)], val))));
        k0.leaf(self, coords, 0)
    }
}

/// Evaluates rule leaves of one cube against one view of its cells, on one
/// thread: arithmetic, conditions and numeric functions over cell
/// references read straight from the view (no lock, classification or
/// model lookups per referenced cell), dimension functions from per-element
/// tables, and `DB` references to the same cube and to the cubes the rules
/// lead to (each with a kernel of its own). Rule cells that read other rule
/// cells are remembered, so a balance rolled forward is worked out once per
/// period. Anything else (strings, CONTINUE/STET, cubes out of reach)
/// answers `None`, and the caller reads the cell the usual way.
pub(super) struct Kernel<'a> {
    pub(super) tables: &'a KernelTables<'a>,
    pub(super) compiled: Option<&'a Compiled>,
    pub(super) dims: &'a [Arc<Dimension>],
    pub(super) view: crate::store::StoreView<'a>,
    /// Rule cells remembered (current and previous generation).
    pub(super) memo: std::cell::RefCell<[CellMap<f64>; 2]>,
    pub(super) memo_len: Cell<usize>,
    /// The cells of chained statements (those that read their own cube by
    /// name, and the others of their chain: see `CStmt::chained`),
    /// remembered apart: a balance carried forward is its opening (the
    /// month before's closing) and what the month adds, and the next total
    /// asked for needs every month's opening again where it needs none of
    /// what went into a month's bill. Among the other cells they went when
    /// those were started afresh, a million at a time, and a kernel that
    /// had worked out more than a cube keeps left nothing: the closing
    /// balance of 40,000 meters at each of twelve months walked the chain
    /// back four years twelve times, 80 s each.
    pub(super) chain: std::cell::RefCell<CellMap<f64>>,
    /// Rule cells evaluated (a clock: a cell that read others is remembered).
    pub(super) reads: Cell<u64>,
    /// A rule led back to itself: nothing more is evaluated here.
    pub(super) gave_up: Cell<bool>,
    /// Consolidated cells summed so far (a rule reading a total reads the
    /// same total for every leaf).
    /// (Keyed as the memo is, not boxed: memory audit 8.)
    pub(super) sums: std::cell::RefCell<CellMap<f64>>,
    /// Where each stored-cell reference of the rules last found its cell:
    /// leaves are evaluated in key order, so the next one is near. Indexed
    /// directly by pre-assigned slot (`0..=1` for `leaf_cursor`, `2..` for
    /// `CellRef::cursor`).
    pub(super) cursors: std::cell::RefCell<Vec<crate::store::ReadCursor>>,
    /// Plain stored cell value carried alongside the outer (`depth == 0`) leaf
    /// from the sparsity scan, avoiding re-probing `StoreView`.
    pub(super) carried_top: Cell<Option<(*const [(usize, ElementId)], f64)>>,
    /// Rule leaves found, in this round, to wait for a total that was asked
    /// for: the next cell that reads one of them waits too, without
    /// following it to the total again. (Stock carried through 36 months:
    /// in each round every month's cell walked down its chain to the first
    /// month still waiting for what it used, 37 million links for 172,800
    /// cells, 8 s.)
    pub(super) waiting: std::cell::RefCell<CellMap<()>>,
    /// Which cursor stored leaves are read through now (the leaves under a
    /// total are read in a run of their own, apart from the leaves being
    /// evaluated).
    pub(super) leaf_cursor: Cell<usize>,
    /// A statement of a consolidated cell is being evaluated: the cells it
    /// refers to are consolidated too, where the cell is.
    pub(super) at_total: Cell<bool>,
    /// What the cells remembered are left with the cube under, for its
    /// next kernel (see `KeptCells`); `None`: they are not kept.
    pub(super) kept: Option<(u64, u64, u64)>,
    /// What earlier kernels of the cube left, and how often it answered.
    pub(super) shared: Option<Arc<KeptCells>>,
    pub(super) kept_hits: Cell<u64>,
    /// Large totals read one by one (see `KERNEL_FETCH_AFTER`).
    pub(super) large_read: Cell<u32>,
    /// What the sub-expressions left to the general evaluation gave, when
    /// they read dimension elements only: by node and the elements of the
    /// (up to four) positions they read (see `Kernel::foreign`).
    pub(super) foreign_values: std::cell::RefCell<FxHashMap<(usize, u128), f64>>,
    /// The positions such a node reads (`None`: more than four, not kept).
    pub(super) foreign_positions: std::cell::RefCell<FxHashMap<usize, Option<Box<[usize]>>>>,
    /// The elements the names of `DB` arguments named (see [`DbArgPlan::Named`]),
    /// by shape, the dimension and the elements of the positions read
    /// (`TARGET_NONE`: none) ...
    pub(super) named: std::cell::RefCell<FxHashMap<(u32, usize, u128), u32>>,
    /// ... and those of names read at every position, for the last cell.
    pub(super) named_here: std::cell::RefCell<(Vec<ElementId>, Vec<(u32, usize, u32)>)>,
}

/// The rule cells and totals the kernels of a cube remembered, left with
/// the cube (`Cube::with_kernel_cells`) for the next ones, with the
/// snapshot read, what its rules read and their structure: a query asking
/// for a balance rolled forward year by year consolidates each year on its
/// own, and each kernel worked the years before it out again (14
/// consolidations of a depreciation schedule took 3 s where all of them at
/// once take 0.3 s). Only for cubes read at a snapshot: their cells cannot
/// change under the key. Every kernel adds what it worked out, and every
/// later one reads all of it (the threads of a consolidation each worked
/// out their part, and only the last one's was kept: a schedule by year
/// after its total took 0.46 s, the source 0.05).
pub(super) struct KeptCells {
    pub(super) key: (u64, u64, u64),
    pub(super) memo: Shards,
    pub(super) sums: Shards,
    pub(super) len: std::sync::atomic::AtomicUsize,
    /// The cells of chained statements (see `Kernel::chain`), kept when
    /// the others are started afresh.
    pub(super) chain: Arc<Shards>,
    pub(super) chain_len: Arc<std::sync::atomic::AtomicUsize>,
}

/// The cells rule kernels left with a cube (see `Cube::with_kernel_cells`):
/// the bytes they hold, for cells of `arity` elements.
pub(crate) fn kept_cells_bytes(slot: &Option<Box<dyn std::any::Any + Send>>, arity: usize) -> usize {
    slot.as_ref().and_then(|c| c.downcast_ref::<Arc<KeptCells>>()).map_or(0, |k| {
        let held = |s: &Shards| s.0.iter().map(|m| m.read().bytes(arity)).sum::<usize>();
        std::mem::size_of::<KeptCells>() + held(&k.memo) + held(&k.sums) + held(&k.chain)
    })
}

/// A map read and added to by several threads, in parts by hash.
pub(super) struct Shards(pub(super) [RwLock<CellMap<f64>>; KEPT_SHARDS]);

pub(super) const KEPT_SHARDS: usize = 16;

impl Shards {
    pub(super) fn new() -> Self {
        Shards(std::array::from_fn(|_| RwLock::new(CellMap::default())))
    }

    pub(super) fn shard(k: &CellKey) -> usize {
        let mut h = rustc_hash::FxHasher::default();
        std::hash::Hash::hash(k, &mut h);
        (std::hash::Hasher::finish(&h) >> 59) as usize % KEPT_SHARDS
    }

    pub(super) fn get(&self, k: &CellKey) -> Option<f64> {
        self.0[Self::shard(k)].read().get(k)
    }

    pub(super) fn extend(&self, items: impl IntoIterator<Item = (CellKey, f64)>) {
        let mut parts: [Vec<(CellKey, f64)>; KEPT_SHARDS] = std::array::from_fn(|_| Vec::new());
        for (k, v) in items {
            parts[Self::shard(&k)].push((k, v));
        }
        for (shard, part) in self.0.iter().zip(parts) {
            if !part.is_empty() {
                let mut shard = shard.write();
                for (k, v) in part {
                    shard.insert(k, v);
                }
            }
        }
    }
}

impl KeptCells {
    pub(super) fn new(key: (u64, u64, u64)) -> Self {
        KeptCells {
            key,
            memo: Shards::new(),
            sums: Shards::new(),
            len: Default::default(),
            chain: Arc::new(Shards::new()),
            chain_len: Default::default(),
        }
    }

    /// The cells of the same snapshot started afresh: the chained ones stay.
    fn afresh(&self) -> Self {
        KeptCells { chain: self.chain.clone(), chain_len: self.chain_len.clone(), ..KeptCells::new(self.key) }
    }
}

/// See `KernelSet::giving`.
pub(super) const KEEP_GIVEN_BELOW: usize = 1 << 18;

/// Cells kept with a cube; past this many they are started afresh.
/// (Few in the crate's own tests, which work out more than that to see
/// what is kept then.)
pub(super) const KEPT_CELLS: usize = if cfg!(test) { 1 << 10 } else { 2 * KERNEL_MEMO_CELLS };
/// Chained cells a kernel holds, and a cube keeps (see `Kernel::chain`).
pub(super) const KERNEL_CHAIN_CELLS: usize = filling(1 << 22);
pub(super) const KEPT_CHAIN_CELLS: usize = 1 << 23;

impl Drop for Kernel<'_> {
    fn drop(&mut self) {
        if self.kept_hits.get() > 0 {
            stats::bump(|s| s.kernel_kept_hits += self.kept_hits.get());
        }
        let summed = self.sums.borrow().len() as u64;
        if summed > 0 {
            stats::bump(|s| s.kernel_sums += summed);
        }
        if !self.tables.give.load(std::sync::atomic::Ordering::Relaxed) {
            if !self.gave_up.get() && self.tables.share_run_chain.load(std::sync::atomic::Ordering::Relaxed) {
                let chain = std::mem::take(&mut *self.chain.borrow_mut());
                if !chain.is_empty()
                    && self.tables.run_chain_len.fetch_add(chain.len(), std::sync::atomic::Ordering::Relaxed)
                        + chain.len()
                        <= KEPT_CHAIN_CELLS
                {
                    self.tables.run_chain.extend(chain.into_entries());
                }
            }
            return;
        }
        let Some(key) = self.kept else {
            if !self.gave_up.get() && self.tables.share_run_chain.load(std::sync::atomic::Ordering::Relaxed) {
                let chain = std::mem::take(&mut *self.chain.borrow_mut());
                if !chain.is_empty()
                    && self.tables.run_chain_len.fetch_add(chain.len(), std::sync::atomic::Ordering::Relaxed)
                        + chain.len()
                        <= KEPT_CHAIN_CELLS
                {
                    self.tables.run_chain.extend(chain.into_entries());
                }
            }
            return;
        };
        let chain = std::mem::take(&mut *self.chain.borrow_mut());
        if self.gave_up.get() || self.memo_len.get() == 0 && self.sums.borrow().is_empty() && chain.is_empty() {
            return;
        }
        let [memo, older] = std::mem::take(&mut *self.memo.borrow_mut());
        let sums = std::mem::take(&mut *self.sums.borrow_mut());
        let n = memo.len() + older.len() + sums.len();
        // (More than a cube keeps: not taken in whole, which held it past its
        // bound until the next kernel; memory audit 8. The chained cells are
        // kept all the same.)
        let fits = n <= KEPT_CELLS;
        if !fits && chain.is_empty() {
            return;
        }
        // The cells of this snapshot (others are let go: started afresh).
        let shared = self.tables.cube.with_kernel_cells(|slot| {
            use std::sync::atomic::Ordering::Relaxed;
            let current = slot.as_ref().and_then(|c| c.downcast_ref::<Arc<KeptCells>>()).filter(|c| c.key == key);
            let c = match current {
                Some(c) if !fits || c.len.load(Relaxed) + n <= KEPT_CELLS => return c.clone(),
                Some(c) => Arc::new(c.afresh()),
                None => Arc::new(KeptCells::new(key)),
            };
            *slot = Some(Box::new(c.clone()));
            c
        });
        if fits {
            shared.len.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            shared.memo.extend(memo.into_entries().chain(older.into_entries()));
            shared.sums.extend(sums.into_entries());
        }
        if !chain.is_empty()
            && shared.chain_len.fetch_add(chain.len(), std::sync::atomic::Ordering::Relaxed) + chain.len()
                <= KEPT_CHAIN_CELLS
        {
            shared.chain.extend(chain.into_entries());
        }
    }
}

impl<'a> Kernel<'a> {
    /// Remembers a consolidated cell's value for the rest of the run;
    /// started afresh past as many as the memo holds (memory audit 8: the
    /// sums of a run had no bound).
    /// A large total of a cube with rules from what the cube keeps of it,
    /// not walked leaf by leaf. As the cells were: the value kept for the
    /// version they were at, when the cubes its rules read are as they
    /// were then. As they are: read as any read of it is, when a value is
    /// kept to be brought up to date. (Each leaf of an allocation divides
    /// by a world total of revenue: after one cell of the sales was
    /// written, the leaves' values now and then walked its 23,000 rule
    /// leaves twice, 25 ms of a 30 ms read, where the total kept is brought
    /// up to date from the one cell.)
    fn kept_total(&self, coords: &[ElementId]) -> Option<f64> {
        let (t, compiled) = (self.tables, self.compiled?);
        if !t.local {
            return None;
        }
        // (As the cells were, a total not kept on its own is worked out
        // from what it is now all the same: read with a slice's other
        // totals, the world total was kept by no one, and each slice
        // brought up to date walked its 23,000 leaves as they were, once
        // for every month.)
        let known = t.cube.rule_latest_get(coords);
        if known.as_ref().is_some_and(|k| k.structure != rules_structure(t.model, t.cube, compiled)) {
            return None;
        }
        if known.is_none() && !t.as_was {
            return None;
        }
        // (Read at the thread's snapshot, which the kernels' cells are of;
        // kernels on threads of their own have none.)
        let now = || -> Option<f64> {
            if t.detached.has_overlay() || t.cube.snapshot_version().is_none() {
                return None;
            }
            match read_cell(t.model, t.cube, coords).ok()? {
                CellValue::Number(v) => Some(v),
                _ => None,
            }
        };
        let value = if t.as_was {
            let (version, deps) = t.then?;
            if let Some(known) = known.filter(|k| k.version == version && *k.deps == *deps) {
                known.sum.value()
            } else {
                // Not kept for then: the total now, less what its leaves
                // moved by since (worked out as a total is brought up to
                // date). A territory not read for a few writes found the
                // world total kept for a later version than its own.
                let now = now()?;
                let weights: Vec<crate::dimension::LeafWeights> =
                    t.dims.iter().zip(coords).map(|(d, &c)| d.leaf_weights(c)).collect();
                let region: Region = weights
                    .iter()
                    .map(|w| Some(Arc::new(w.iter().map(|(e, _)| e).collect::<FxHashSet<_>>())))
                    .collect();
                let (_, _, moved) =
                    leaf_differences(t.model, t.cube, compiled, t.dims, &region, version, deps).ok()??;
                let mut sum = crate::value::Sum::default();
                sum.add(now);
                let mut size = now.abs();
                for (leaf, new, old) in &moved {
                    let w = crate::cube::leaf_weight(&weights, leaf).unwrap_or(0.0);
                    sum.add(-new * w);
                    sum.add(old * w);
                    size += (new * w).abs() + (old * w).abs();
                }
                sum.settled(size)?
            }
        } else {
            now()?
        };
        value.is_finite().then_some(value)
    }

    /// A total of a cube with rules read as it was, when nothing under it
    /// was written since: as it is, read as any read of it is (what the
    /// cube keeps of it, most often). Each leaf of a slice brought up to
    /// date read the total of its own region as it was by walking its few
    /// hundred rule leaves, and again as it is, though one cell of another
    /// region was all that had been written: 0.8 ms a leaf, 150 ms for a
    /// slice of 190 leaves, where summing the slice afresh took 50 (stress
    /// finding C2). `None`: something under it may have changed, or it
    /// cannot be read so.
    fn unchanged_total(
        &self,
        all: &Kernels<'a>,
        coords: &[ElementId],
        weights: &[crate::dimension::LeafWeights],
    ) -> Option<f64> {
        let (t, compiled) = (self.tables, self.compiled?);
        let (_, deps) = t.then?;
        if !t.local || t.detached.has_overlay() {
            return None;
        }
        // The cubes its rules read are as they were (a price written
        // changes the sales' revenue, whatever was written to the sales).
        if !*t.reads_as_then.get_or_init(|| dependency_versions(t.model, t.cube, compiled) == deps) {
            return None;
        }
        // A cell written feeds the leaves that are as it is everywhere but
        // where the rules look aside (units written: the revenue of the
        // same region, product and month): one of them under the total,
        // and the total may have changed.
        if let Some(changed) = t.changed {
            let aside = incremental_positions(t.cube, compiled)?;
            let under = |k: &[ElementId]| {
                weights.iter().enumerate().all(|(p, ws)| aside.contains(&p) || ws.weight_of(k[p]).is_some())
            };
            // (First by the elements written at each position: every
            // total of a slice looked through every cell written since,
            // 150 totals through 4,000 cells, 100 ms and more.)
            let ids = t.changed_ids.get_or_init(|| {
                let mut ids = vec![FxHashSet::default(); t.dims.len()];
                for k in changed.iter() {
                    for (at, e) in ids.iter_mut().zip(k.iter()) {
                        at.insert(*e);
                    }
                }
                ids
            });
            let may = weights.iter().zip(ids).enumerate().all(|(p, (ws, ids))| {
                aside.contains(&p)
                    || if ws.len() <= ids.len() {
                        ws.ids().any(|e| ids.contains(&e))
                    } else {
                        ids.iter().any(|e| ws.weight_of(*e).is_some())
                    }
            });
            if may && changed.iter().any(|k| under(&k)) {
                return None;
            }
        }
        // (A cube with cells written and no list of them: not known.)
        if t.before.is_some() && t.changed.is_none() {
            return None;
        }
        // (Asked for later, once the leaves as they are have read their
        // totals together: read now, each would be brought up to date on
        // its own, a slice of 150 leaves over as many totals of another
        // cube 60 to 190 ms beside other readers.)
        if all.defer {
            all.deferred.set(true);
            return None;
        }
        // From the kernel of the cube as it is: what it summed, was given
        // or finds kept.
        let now = all.now?;
        let at = all.kernels.iter().position(|k| std::ptr::eq(k, self))?;
        now.kernels.get(at)?.consolidated(now, coords, 0).filter(|v| v.is_finite())
    }

    fn keep_sum(&self, coords: &[ElementId], v: f64) {
        let mut sums = self.sums.borrow_mut();
        if sums.len() >= KERNEL_MEMO_CELLS {
            sums.clear();
        }
        sums.insert(self.tables.cell_key(coords), v);
    }
}

/// What a statement gives a cell (see `Kernel::statement`).
pub(super) enum Flow {
    Value(f64),
    /// `CONTINUE`: the next statement is asked.
    Continue,
    /// `STET`: the cell is as without rules.
    Stet,
}

/// Sets a flag back when dropped.
pub(super) struct Reset<'c, T: Copy>(pub(super) &'c Cell<T>, pub(super) T);

impl<T: Copy> Drop for Reset<'_, T> {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

/// Most leaves a kernel sums for one consolidated cell a rule reads.
pub(super) const KERNEL_SUM_CELLS: u128 = 1 << 16;
/// Leaf combinations from which a total of stored cells is read by a scan
/// of its stretch of the store (where that is shorter than the walk).
const HELD_SUM_CELLS: u128 = 64;
/// See `Kernels::slice_totals`.
pub(super) const SLICE_TOTAL_CELLS: u128 = 64;
/// The same once walking the leaves of a cube's small totals has been seen
/// not to pay (see `Kernel::walk_pays`).
pub(super) const SLICE_TOTAL_RULE_CELLS: u128 = 4;
/// Leaves walked under small totals before that is judged.
const WALKED_BEFORE_JUDGED: u64 = 256;

impl<'a> Kernel<'a> {
    pub(super) fn new(tables: &'a KernelTables<'a>) -> Self {
        let kept = tables.kept;
        let shared: Option<Arc<KeptCells>> = kept.and_then(|key| {
            tables.cube.with_kernel_cells(|slot| {
                slot.as_ref().and_then(|c| c.downcast_ref::<Arc<KeptCells>>()).filter(|c| c.key == key).cloned()
            })
        });
        let (memo, memo_len, sums): ([CellMap<f64>; 2], usize, CellMap<f64>) = Default::default();
        // (The clock starts past 0 when cells are remembered: they are looked up.)
        let has_run_chain = tables.run_chain_len.load(std::sync::atomic::Ordering::Relaxed) > 0;
        let reads = u64::from(shared.is_some() || has_run_chain);
        let cursor_slots = tables.compiled.map_or(2, |c| (c.cursor_slots as usize).max(2));
        Kernel {
            kept,
            shared,
            kept_hits: Cell::new(0),
            tables,
            compiled: tables.compiled,
            dims: tables.dims,
            view: match tables.before {
                Some(cells) => tables.detached.view_with(cells),
                None => tables.detached.view(),
            },
            memo: std::cell::RefCell::new(memo),
            memo_len: Cell::new(memo_len),
            chain: Default::default(),
            reads: Cell::new(reads),
            gave_up: Cell::new(false),
            sums: std::cell::RefCell::new(sums),
            cursors: std::cell::RefCell::new(vec![crate::store::ReadCursor::default(); cursor_slots]),
            carried_top: Cell::new(None),
            waiting: Default::default(),
            leaf_cursor: Cell::new(0),
            at_total: Cell::new(false),
            large_read: Cell::new(0),
            foreign_values: Default::default(),
            foreign_positions: Default::default(),
            named: Default::default(),
            named_here: Default::default(),
        }
    }

    /// What the statements for a consolidated cell give, in turn: one gives
    /// its value (`Some(Some(v))`), or (`CONTINUE` past the last, `STET`,
    /// no statement) it is the sum of its leaves (`Some(None)`: a local
    /// currency amount that is 0 above the entities and continues below
    /// them). `None`: not for a kernel.
    pub(super) fn given(&self, all: &Kernels<'a>, coords: &[ElementId], depth: u32) -> Option<Option<f64>> {
        let Some(c) = self.compiled.filter(|c| statement_for(c, coords, CellKind::ConsolidatedNumeric).is_some())
        else {
            return Some(None);
        };
        if self.gave_up.get() {
            return None;
        }
        if depth > KERNEL_DEPTH {
            self.gave_up.set(true);
            return None;
        }
        let given = {
            let _total = Reset(&self.at_total, self.at_total.replace(true));
            let mut given = None;
            for s in c.matching(coords) {
                if !qualifier_applies(&s.qualifier, CellKind::ConsolidatedNumeric) {
                    continue;
                }
                let (room, piece) = c.stack_room();
                match crate::with_stack_of(room, piece, || self.statement(all, &s.expr, coords, depth))? {
                    Flow::Value(v) => {
                        given = Some(v);
                        break;
                    }
                    Flow::Continue => continue,
                    Flow::Stet => break,
                }
            }
            given
        };
        if let Some(v) = given {
            self.keep_sum(coords, v);
        }
        Some(given)
    }

    /// Whether the leaves under a small total of this cube are worked out
    /// one by one: until enough of them have been to tell that most are
    /// empty and that one costs more than a cell looked up does. Then such
    /// totals are read together, from the cells that can hold something.
    /// (The bills of the 27 meters under each of 1,365 substations for 12
    /// months, one in seven of them there, each empty one seven totals of
    /// another cube to find out: 31.6 s walked, 2.7 s read together. Where
    /// the leaves hold something or cost little the walk is the cheaper: an
    /// allocation from totals took 607 ms read together and 182 ms walked.)
    fn walk_pays(&self) -> bool {
        let Some(c) = self.compiled else { return true };
        let (n, empty, ns) = c.walked();
        // (Leaves that wait for totals asked for: each costs those totals,
        // which read together are asked for the leaves that can hold
        // something alone. Seen in the first round, before any walk ends.)
        if c.waited() >= WALKED_BEFORE_JUDGED {
            return false;
        }
        n < WALKED_BEFORE_JUDGED || empty * 4 < n * 3 || ns / n < tuning::walked_leaf_nanos()
    }

    /// The value of a consolidated cell: its leaves (rules included) with
    /// their weights, summed once per cell.
    pub(super) fn consolidated(&self, all: &Kernels<'a>, coords: &[ElementId], depth: u32) -> Option<f64> {
        let key = self.tables.cell_key(coords);
        if let Some(v) = self.sums.borrow().get(&key).or_else(|| self.shared_hit(|s| s.sums.get(&key))) {
            return Some(v);
        }
        if let Some(v) = self.given(all, coords, depth)? {
            return Some(v);
        }
        let _leaves = Reset(&self.at_total, self.at_total.replace(false));
        let weights: Vec<crate::dimension::LeafWeights> =
            self.dims.iter().zip(coords).map(|(d, &c)| d.leaf_weights(c)).collect();
        let cells = weights.iter().fold(1u128, |a, w| a.saturating_mul(w.len() as u128));
        if cells >= KEPT_TOTAL_CELLS {
            if let Some(v) = self.kept_total(coords) {
                self.keep_sum(coords, v);
                return Some(v);
            }
        }
        if self.tables.as_was && cells > SLICE_TOTAL_CELLS {
            if let Some(v) = self.unchanged_total(all, coords, &weights) {
                self.keep_sum(coords, v);
                return Some(v);
            }
            if all.deferred.get() {
                return None;
            }
        }
        let together = if self.walk_pays() { SLICE_TOTAL_CELLS } else { SLICE_TOTAL_RULE_CELLS };
        if cells > KERNEL_SUM_CELLS || (all.slice_totals && cells > together && !self.tables.as_was) {
            // Too many leaves to walk one by one (a ledger line reading the
            // sales of every product and customer: 8.4M of them, a few
            // thousand stored): the cell is consolidated as any read of it
            // is, from the cells that can be non-zero. Not as the cells
            // were, and not with cubes on other nodes.
            if self.tables.as_was || !self.tables.local {
                return None;
            }
            // (Not copied into the sums: the kernels of a year of balances
            // held 369 MB of totals so, most of them a second copy of these.)
            if let Some(v) = self.tables.fetched.read().get(self.tables.packing64.as_ref(), coords) {
                return Some(v);
            }
            if all.defer && self.compiled.is_some() && self.large_read.get() >= KERNEL_FETCH_AFTER {
                self.tables.wanted.lock().insert(coords.into());
                all.deferred.set(true);
                return None;
            }
            self.large_read.set(self.large_read.get() + 1);
            let CellValue::Number(v) = read_cell(self.tables.model, self.tables.cube, coords).ok()? else {
                return None;
            };
            self.keep_sum(coords, v);
            return Some(v);
        }
        if self.compiled.is_none() {
            if let Some((v, _)) = self.tables.summed.read().get(coords).copied() {
                self.keep_sum(coords, v);
                return Some(v);
            }
            if let Some(v) = self.tables.stored_at.and_then(|at| self.tables.cube.stored_sum(at, coords)) {
                self.tables.summed.write().insert(coords.into(), (v, false));
                self.keep_sum(coords, v);
                return Some(v);
            }
        }
        match self.compiled {
            Some(_) => stats::bump(|s| s.kernel_walked += cells.min(u64::MAX as u128) as u64),
            None => stats::bump(|s| s.kernel_stored_walked += cells.min(u64::MAX as u128) as u64),
        }
        // (Timed where rules give the leaves and the total is a small one:
        // see `walk_pays`.)
        let timed = (self.compiled.is_some() && cells <= SLICE_TOTAL_CELLS).then(std::time::Instant::now);
        let mut empty = 0u64;
        let mut sum = crate::value::Sum::default();
        let outer = self.leaf_cursor.replace(1);
        struct Restore<'c>(&'c Cell<usize>, usize);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.0.set(self.1);
            }
        }
        let _restore = Restore(&self.leaf_cursor, outer);
        if cells > 0 {
            // Stored cells alone, lying in a stretch of the store shorter
            // than the walk: one scan of the stretch puts them in a table
            // the walk then reads, in place of a search of the runs for
            // every combination (most of which hold nothing).
            let held: Option<Vec<f64>> = (self.compiled.is_none() && cells >= HELD_SUM_CELLS)
                .then(|| {
                    let region: Vec<Option<Vec<ElementId>>> = weights
                        .iter()
                        .zip(self.dims)
                        .map(|(w, d)| (w.len() * 2 < d.id_capacity()).then(|| w.iter().map(|(e, _)| e).collect()))
                        .collect();
                    ((crate::cube::spanned(&self.view, &region) as u128) < cells).then(|| {
                        let mut table = vec![0.0; cells as usize];
                        self.view.for_each_number_in(&region, |k, v| {
                            let (mut at, mut stride) = (0usize, 1usize);
                            for (w, e) in weights.iter().zip(k) {
                                let Some(i) = w.position(*e) else { return };
                                at += i * stride;
                                stride *= w.len();
                            }
                            table[at] = v;
                        });
                        table
                    })
                })
                .flatten();
            let mut waits = false;
            let mut waited = 0u64;
            let mut at = 0usize;
            let mut idx = vec![0usize; coords.len()];
            let mut leaf = vec![0 as ElementId; coords.len()];
            'cells: loop {
                let mut w = 1.0;
                for (p, i) in idx.iter().enumerate() {
                    let (e, x) = weights[p].get(*i);
                    leaf[p] = e;
                    w *= x;
                }
                let v = match &held {
                    Some(table) => table[at],
                    None => match self.leaf(all, &leaf, depth + 1) {
                        Some(v) => v,
                        // A leaf of a small total that waits for a total
                        // asked for: the other leaves are gone through all
                        // the same, so that what they wait for is asked for
                        // in this round too. (What a month closes with is
                        // what it opened with, which waits for the month
                        // before, less what was used, a total of another
                        // cube: asked for only once the opening was known,
                        // the totals of 36 months took 35 rounds.)
                        None if all.defer && all.deferred.get() && cells <= SLICE_TOTAL_CELLS => {
                            waits = true;
                            waited += 1;
                            0.0
                        }
                        None => return None,
                    },
                };
                at += 1;
                empty += u64::from(v == 0.0);
                sum.add(w * v);
                for d in 0..coords.len() {
                    idx[d] += 1;
                    if idx[d] < weights[d].len() {
                        continue 'cells;
                    }
                    idx[d] = 0;
                }
                break;
            }
            if waits {
                if let Some(c) = self.compiled {
                    c.note_waited(waited);
                }
                return None;
            }
        }
        if let Some(started) = timed {
            if let Some(c) = self.compiled {
                c.note_walked(cells as u64, empty, started.elapsed().as_nanos() as u64);
            }
        }
        let sum = sum.value();
        self.keep_sum(coords, sum);
        if self.compiled.is_none() {
            self.tables.summed.write().insert(coords.into(), (sum, true));
        }
        Some(sum)
    }

    /// A value earlier kernels of the cube left (counted).
    pub(super) fn shared_hit(&self, f: impl FnOnce(&KeptCells) -> Option<f64>) -> Option<f64> {
        let v = self.shared.as_deref().and_then(f);
        if v.is_some() {
            self.kept_hits.set(self.kept_hits.get() + 1);
        }
        v
    }

    /// The value of a numeric leaf cell.
    pub(super) fn leaf(&self, all: &Kernels<'a>, coords: &[ElementId], depth: u32) -> Option<f64> {
        // The statements of the cell, found once: the first here, the rest
        // only when it passes the cell on.
        let mut matching =
            self.compiled.map(|c| c.matching(coords).filter(|s| qualifier_applies(&s.qualifier, CellKind::Numeric)));
        let Some(s) = matching.as_mut().and_then(Iterator::next) else {
            if depth == 0 {
                if let Some((c_ptr, val)) = self.carried_top.get() {
                    // SAFETY: `carried_top` is scoped to `leaf_with_carried` via `Reset`.
                    if unsafe { (&*c_ptr).is_empty() } {
                        return Some(val);
                    }
                }
            }
            // A stored cell: leaves come in key order, so near the last one.
            let mut cursors = self.cursors.borrow_mut();
            let slot = self.leaf_cursor.get();
            return Some(self.view.get_number_near(&mut cursors[slot], coords));
        };
        if self.gave_up.get() {
            return None;
        }
        if depth > KERNEL_DEPTH {
            self.gave_up.set(true);
            return None;
        }
        // (A leaf of a statement over stored cells alone is never
        // remembered: looking for it packed its key and asked two maps and
        // the shared one, under its lock, to find nothing.)
        if self.reads.get() > 0 && !s.settled {
            let memo = self.memo.borrow();
            let key = self.tables.cell_key(coords);
            let found = if s.chained {
                self.chain
                    .borrow()
                    .get(&key)
                    .or_else(|| {
                        (self.tables.run_chain_len.load(std::sync::atomic::Ordering::Relaxed) > 0)
                            .then(|| self.tables.run_chain.get(&key))
                            .flatten()
                    })
                    .or_else(|| self.shared_hit(|s| s.chain.get(&key)))
            } else {
                None
            };
            if let Some(v) = found
                .or_else(|| memo[0].get(&key).or_else(|| memo[1].get(&key)))
                .or_else(|| self.shared_hit(|s| s.memo.get(&key)))
            {
                return Some(v);
            }
        }
        if all.defer
            && !s.settled
            && !self.waiting.borrow().is_empty()
            && self.waiting.borrow().contains(&self.tables.cell_key(coords))
        {
            all.deferred.set(true);
            return None;
        }
        let before = self.reads.get() + 1;
        self.reads.set(before);
        // Chains of rule cells are followed on a stack that grows on the heap.
        let _leaf = Reset(&self.at_total, self.at_total.replace(false));
        // (The statement being evaluated, for the trace.)
        let failed = Cell::new(s.line);
        let (room, piece) = self.compiled.map_or((crate::PART_ROOM, crate::PART_PIECE), Compiled::stack_room);
        let v = crate::with_stack_of(room, piece, || {
            // The statements of the cell in turn, as the general evaluation
            // takes them: `CONTINUE` goes on to the next, and past the last
            // (or at `STET`) the cell is as stored.
            for s in std::iter::once(s).chain(matching.into_iter().flatten()) {
                failed.set(s.line);
                match self.statement(all, &s.expr, coords, depth)? {
                    Flow::Value(v) => return Some(v),
                    Flow::Continue => continue,
                    Flow::Stet => break,
                }
            }
            if depth == 0 {
                if let Some((c_ptr, val)) = self.carried_top.get() {
                    // SAFETY: `carried_top` is scoped to `leaf_with_carried` via `Reset`.
                    if unsafe { (&*c_ptr).is_empty() } {
                        return Some(val);
                    }
                }
            }
            let mut cursors = self.cursors.borrow_mut();
            let slot = self.leaf_cursor.get();
            Some(self.view.get_number_near(&mut cursors[slot], coords))
        });
        if v.is_none() && stats::tracing() && !all.deferred.get() {
            // (The first few: which statements send their leaves to the
            // general evaluation.)
            static SHOWN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if SHOWN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 12 {
                crate::diag!(
                    "[rules] no kernel for line {} of {} at {coords:?} (depth {depth}, gave up {})",
                    failed.get(),
                    self.tables.cube.name(),
                    self.gave_up.get()
                );
            }
        }
        if v.is_none() && all.defer && all.deferred.get() && !s.settled {
            let mut waiting = self.waiting.borrow_mut();
            if waiting.len() >= KERNEL_MEMO_CELLS {
                waiting.clear();
            }
            waiting.insert(self.tables.cell_key(coords), ());
        }
        let v = v?;
        if (self.reads.get() > before || depth > 0) && s.chained && self.chain.borrow().len() < KERNEL_CHAIN_CELLS {
            self.chain.borrow_mut().insert(self.tables.cell_key(coords), v);
        } else if self.reads.get() > before {
            let mut memo = self.memo.borrow_mut();
            if self.memo_len.get() >= KERNEL_MEMO_CELLS {
                memo.swap(0, 1);
                memo[0].clear();
                self.memo_len.set(0);
            }
            memo[0].insert(self.tables.cell_key(coords), v);
            self.memo_len.set(self.memo_len.get() + 1);
        }
        Some(v)
    }

    /// What a statement gives a cell, as in the general evaluation: a
    /// value, or `STET` or `CONTINUE` as its result (or as the branch an
    /// `IF` takes).
    /// The first of the named positions whose element has children at the
    /// cell, with them (`ConsolidateChildren`).
    pub(super) fn children_of(&self, ps: &[usize], coords: &[ElementId]) -> Option<(usize, &[(ElementId, f64)])> {
        ps.iter().find_map(|&p| {
            let (d, e) = (&self.dims[p], coords[p]);
            if d.element_type(e).is_leaf() {
                return None;
            }
            d.owning_hierarchy(e).map(|h| (p, h.children(e)))
        })
    }

    pub(super) fn statement(&self, all: &Kernels<'a>, e: &CExpr, coords: &[ElementId], depth: u32) -> Option<Flow> {
        match e {
            CExpr::Stet => Some(Flow::Stet),
            CExpr::Continue => Some(Flow::Continue),
            // No named dimension with children here: as without the rule.
            CExpr::ConsolidateChildren(ps) if self.children_of(ps, coords).is_none() => Some(Flow::Stet),
            CExpr::Call(f, args)
                if f == "IF" && args.len() == 3 && (stet_branch(&args[1]) || stet_branch(&args[2])) =>
            {
                let branch = if self.expr(all, &args[0], coords, depth)? != 0.0 { &args[1] } else { &args[2] };
                self.statement(all, branch, coords, depth)
            }
            _ => self.expr(all, e, coords, depth).map(Flow::Value),
        }
    }

    /// A sub-expression the kernels do not evaluate, by the general
    /// evaluation when it only reads dimension elements and text cells
    /// (`KernelTables::foreign`): a date compared with one put together
    /// from the year and the period, a status cell compared with a text.
    /// Not text cells when the cells are read as they were: the general
    /// evaluation reads them as they are.
    pub(super) fn foreign(&self, e: &CExpr, coords: &[ElementId]) -> Option<f64> {
        let cells = *self.tables.foreign.get(&(std::ptr::from_ref(e) as usize))?;
        if cells && (self.tables.as_was || !self.tables.local) {
            return None;
        }
        if cells {
            // (Counted as a read: the rule cell asking is remembered, as one
            // that read other rule cells is. A capex line's useful life,
            // found through its asset class, is asked for by every month
            // of its depreciation.)
            self.reads.set(self.reads.get() + 1);
        }
        // Over dimension elements only: worked out once per combination of
        // the elements it reads. (A hire date compared with the last day of
        // each month, `DAYNO(!Year | '-' | ATTRS('Period', !Period, 'MM') |
        // ..)`, put the text together and read it as a date for every
        // employee of every month: 84 dates asked for 150,000 times.)
        // Cells of other cubes (or of this one) read at elements chosen by
        // the cell's own elements alone (a version's forecast start in a
        // lookup cube, compared with a text) are the same for every cell
        // sharing those elements while one evaluation lasts: worked out once
        // per combination too. (A cash-cycle grid asked each metric's
        // lookups again for every cell: 1.3 s for 2,345 cells.)
        let node = std::ptr::from_ref(e) as usize;
        let at = {
            let mut all = self.foreign_positions.borrow_mut();
            let positions = all.entry(node).or_insert_with(|| {
                let mut positions = Vec::new();
                // (No positions: the same for every cell.)
                (lookup_only(e, &mut positions) && positions.len() <= 4).then(|| {
                    positions.sort_unstable();
                    positions.dedup();
                    positions.into_boxed_slice()
                })
            });
            positions.as_ref().map(|ps| (node, ps.iter().fold(0u128, |t, p| (t << 32) | u128::from(coords[*p]))))
        };
        if let Some(v) = at.and_then(|at| self.foreign_values.borrow().get(&at).copied()) {
            return Some(v);
        }
        stats::bump(|s| s.kernel_foreign += 1);
        let v = match self.tables.eval(e, coords)? {
            RV::Num(n) => n,
            _ => return None,
        };
        if let Some(at) = at {
            let mut values = self.foreign_values.borrow_mut();
            if values.len() >= KERNEL_FOREIGN_VALUES {
                values.clear();
            }
            values.insert(at, v);
        }
        Some(v)
    }

    /// The element of `dim` a `DB` argument names at a cell (see
    /// [`DbArgPlan::Named`]): `Some(None)` when it names none, `None` when
    /// the general evaluation is to read the reference (text cells read as
    /// they were, or a name it could not work out).
    pub(super) fn named(
        &self,
        dim: &Arc<Dimension>,
        e: &CExpr,
        shape: u32,
        positions: Option<&[usize]>,
        leaves: &[usize],
        cells: bool,
        coords: &[ElementId],
    ) -> Option<Option<ElementId>> {
        // (As `foreign`: the general evaluation reads text cells as they
        // are, and the rule cell asking is remembered.)
        if cells && (self.tables.as_was || !self.tables.local) {
            return None;
        }
        if cells {
            self.reads.set(self.reads.get() + 1);
        }
        let d = Arc::as_ptr(dim) as usize;
        let positions = positions.filter(|_| leaves.iter().all(|p| self.dims[*p].element_type(coords[*p]).is_leaf()));
        let at = positions.map(|ps| (shape, d, ps.iter().fold(0u128, |t, p| (t << 32) | u128::from(coords[*p]))));
        let known = match at {
            Some(at) => self.named.borrow().get(&at).copied(),
            None => {
                let here = self.named_here.borrow();
                (here.0 == coords)
                    .then(|| here.1.iter().find(|(s, dd, _)| *s == shape && *dd == d).map(|(.., f)| *f))
                    .flatten()
            }
        };
        let found = match known {
            Some(found) => found,
            None => {
                stats::bump(|s| s.kernel_named += 1);
                // Looked up as the general evaluation looks a `DB`
                // argument up: the text it gives, by name, alias, or
                // `Hierarchy:Element`.
                let found = match self.tables.eval(e, coords)? {
                    RV::Continue | RV::Stet => return None,
                    v => lookup(dim, &v.as_text()).unwrap_or(TARGET_NONE),
                };
                match at {
                    Some(at) => {
                        let mut named = self.named.borrow_mut();
                        if named.len() >= KERNEL_FOREIGN_VALUES {
                            named.clear();
                        }
                        named.insert(at, found);
                    }
                    None => {
                        let mut here = self.named_here.borrow_mut();
                        if here.0 != coords {
                            here.0.clear();
                            here.0.extend_from_slice(coords);
                            here.1.clear();
                        }
                        here.1.push((shape, d, found));
                    }
                }
                found
            }
        };
        Some((found != TARGET_NONE).then_some(found))
    }

    pub(super) fn expr(&self, all: &Kernels<'a>, e: &CExpr, coords: &[ElementId], depth: u32) -> Option<f64> {
        // Operators in a row are as deep as the row is long, a ladder of
        // conditions as deep as it has steps.
        if matches!(e, CExpr::Bin(..) | CExpr::Call(..)) {
            return crate::with_stack(|| self.expr_node(all, e, coords, depth));
        }
        self.expr_node(all, e, coords, depth)
    }

    pub(super) fn expr_node(&self, all: &Kernels<'a>, e: &CExpr, coords: &[ElementId], depth: u32) -> Option<f64> {
        Some(match e {
            CExpr::Num(n) => *n,
            CExpr::Cell(subst, how) => {
                if !self.at_total.get() && how.plain {
                    if depth == 0 {
                        if let Some((c_ptr, val)) = self.carried_top.get() {
                            // SAFETY: `carried_top` is scoped to `leaf_with_carried` via `Reset`.
                            let c_subst = unsafe { &*c_ptr };
                            if !c_subst.is_empty() && subst.as_slice() == c_subst {
                                return Some(val);
                            }
                        }
                    }
                    let mut buf = KeyBuf::new(coords);
                    let k = buf.key();
                    for (p, id) in subst {
                        k[*p] = *id;
                    }
                    let mut cursors = self.cursors.borrow_mut();
                    let cur = &mut cursors[how.cursor as usize];
                    return Some(self.view.get_number_near(cur, k));
                }
                let mut buf = KeyBuf::new(coords);
                let k = buf.key();
                for (p, id) in subst {
                    k[*p] = *id;
                }
                if self.at_total.get() {
                    if !how.whole && subst.iter().any(|(p, id)| self.dims[*p].meets(coords[*p], *id)) {
                        return None;
                    }
                    // In a statement of a consolidated cell: the cell
                    // referred to is consolidated wherever this one is.
                    if self.tables.to_text(subst) {
                        return self.foreign(e, coords);
                    }
                    if k.iter().zip(self.dims).any(|(e, d)| d.element_type(*e) == ElementType::Consolidated) {
                        self.consolidated(all, k, depth + 1)?
                    } else {
                        self.leaf(all, k, depth + 1)?
                    }
                } else if subst.iter().all(|(p, id)| leaf_number(self.dims, *p, *id)) {
                    self.leaf(all, k, depth + 1)?
                } else if self.tables.to_text(subst) {
                    return self.foreign(e, coords);
                } else {
                    // A consolidated element: its leaves summed.
                    self.consolidated(all, k, depth + 1)?
                }
            }
            CExpr::PerElement(id, ..) => self.tables.value(*id, coords)?,
            // The children along the first named dimension that has them,
            // each as any cell of the cube (its own statements first).
            CExpr::ConsolidateChildren(ps) => {
                let (p, kids) = self.children_of(ps, coords)?;
                let mut buf = KeyBuf::new(coords);
                let k = buf.key();
                let mut sum = Some(crate::value::Sum::default());
                for &(child, w) in kids {
                    k[p] = child;
                    let v = if k.iter().zip(self.dims).any(|(e, d)| d.element_type(*e) == ElementType::Consolidated) {
                        self.consolidated(all, k, depth + 1)
                    } else {
                        self.leaf(all, k, depth + 1)
                    };
                    match (v, &mut sum) {
                        (Some(v), Some(s)) => s.add(w * v),
                        // Totals still to be fetched: the other children
                        // ask for theirs in the same round.
                        (None, _) if all.deferred.get() => sum = None,
                        (None, _) => return None,
                        (Some(_), None) => {}
                    }
                }
                sum?.value()
            }
            CExpr::Db(..) => {
                let Some(plan) = self.tables.db.get(&(std::ptr::from_ref(e) as usize)) else {
                    return self.foreign(e, coords);
                };
                let other = &all.kernels[plan.target];
                let mut buf = KeyBuf::zeroed(plan.args.len());
                let k = buf.key();
                for (i, a) in plan.args.iter().enumerate() {
                    let mut a = a;
                    while let DbArgPlan::Choose(cond, yes, no) = a {
                        a = if self.expr(all, cond, coords, depth)? != 0.0 { yes } else { no };
                    }
                    k[i] = match a {
                        DbArgPlan::Keep(p) => coords[*p],
                        DbArgPlan::Fixed(id) => *id,
                        // (A consolidation it names is summed below, as one named literally.)
                        DbArgPlan::Table(id, slots) => match self.tables.target(&other.dims[i], *id, slots, coords)? {
                            Some(t) => t,
                            // An unknown element reads as empty.
                            None => return Some(0.0),
                        },
                        // (As `DIMNM` counts: from 1; no element at 0 or
                        // past the last, and what is read there is empty.)
                        DbArgPlan::Place(place) => {
                            let place = self.expr(all, place, coords, depth)? as usize;
                            let at =
                                place.checked_sub(1).and_then(|at| other.dims[i].default_hierarchy()?.member_at(at));
                            match at {
                                Some(t) => t,
                                None => return Some(0.0),
                            }
                        }
                        DbArgPlan::Named { expr, shape, positions, leaves, cells } => {
                            match self.named(
                                &other.dims[i],
                                expr,
                                *shape,
                                positions.as_deref(),
                                leaves,
                                *cells,
                                coords,
                            )? {
                                Some(t) => t,
                                None if plan.unknown_reads_zero(i, other.dims, coords) => return Some(0.0),
                                None => return None,
                            }
                        }
                        DbArgPlan::Choose(..) => unreachable!("chosen above"),
                    };
                }
                match Cube::classify(other.dims, k) {
                    CellKind::ConsolidatedNumeric => other.consolidated(all, k, depth + 1)?,
                    CellKind::Numeric => other.leaf(all, k, depth + 1)?,
                    CellKind::String => return None,
                }
            }
            CExpr::Neg(x) => -self.expr(all, x, coords, depth)?,
            CExpr::Not(x) => f64::from(u8::from(self.expr(all, x, coords, depth)? == 0.0)),
            CExpr::Call(f, args) if f.kind == FuncKind::If && args.len() == 3 => {
                let Some(test) = self.expr(all, &args[0], coords, depth) else {
                    // A test waiting for totals still to be fetched: both
                    // branches ask for theirs in the same round, as the
                    // sides of an operator do, their values unused. (A
                    // month's payment took the closing balance before it
                    // when the month billed nothing: while the bill waited
                    // for its energy, the months before were not gone into,
                    // and the energy of each was asked for a round after
                    // the next one's, 38 rounds, each working the bills out
                    // again.)
                    if all.deferred.get() {
                        for b in &args[1..] {
                            if !self.tables.foreign.contains_key(&(std::ptr::from_ref(b) as usize)) {
                                let _ = self.expr(all, b, coords, depth);
                            }
                        }
                    }
                    return None;
                };
                let branch = if test != 0.0 { &args[1] } else { &args[2] };
                self.expr(all, branch, coords, depth)?
            }
            // Numeric functions of numbers (found when the rules were
            // compiled).
            CExpr::Call(f, args) => {
                let Some((call, _)) = f.numeric.filter(|&(_, takes)| args.len() <= takes as usize) else {
                    return self.foreign(e, coords);
                };
                let a = match args.first() {
                    Some(x) => self.expr(all, x, coords, depth)?,
                    None => 0.0,
                };
                let b = match args.get(1) {
                    Some(x) => self.expr(all, x, coords, depth)?,
                    None => 0.0,
                };
                call(a, b)
            }
            CExpr::Bin(Op::Concat | Op::SEq | Op::SNe | Op::SLt | Op::SGt | Op::SLe | Op::SGe, ..) => {
                return self.foreign(e, coords)
            }
            CExpr::Bin(op, a, b) => {
                let l = self.expr(all, a, coords, depth);
                // (A factor of 0: see `times`.)
                if *op == Op::Mul && l == Some(0.0) && !super::remote::collecting() {
                    return Some(0.0);
                }
                // Totals still to be fetched on the left: the right asks for
                // its own in the same round (one round per total read, a
                // margin of a dozen totals ran out of rounds). Not what the
                // general evaluation answers, which asks for none and would
                // be worked out for nothing: a factor of 0 on the left, once
                // fetched, leaves it unread. (A bill's rates, looked up
                // through a key of text cells, were looked up for every meter
                // of every month while the energy priced was being fetched.)
                if l.is_none()
                    && all.deferred.get()
                    && !self.tables.foreign.contains_key(&(std::ptr::from_ref(&**b) as usize))
                {
                    let _ = self.expr(all, b, coords, depth);
                }
                let (l, r) = (l?, self.expr(all, b, coords, depth)?);
                let truth = |b: bool| f64::from(u8::from(b));
                match op {
                    Op::Pow => l.powf(r),
                    Op::And => truth(l != 0.0 && r != 0.0),
                    Op::Or => truth(l != 0.0 || r != 0.0),
                    Op::Eq => truth(l == r),
                    Op::Ne => truth(l != r),
                    Op::Lt => truth(l < r),
                    Op::Gt => truth(l > r),
                    Op::Le => truth(l <= r),
                    Op::Ge => truth(l >= r),
                    Op::Add => l + r,
                    Op::Sub => l - r,
                    Op::Mul => times(l, r),
                    Op::Div => divide(l, r),
                    Op::SafeDiv => {
                        if r == 0.0 {
                            0.0
                        } else {
                            l / r
                        }
                    }
                    _ => return None,
                }
            }
            _ => return None,
        })
    }
}

/// Whether an expression is `STET` or `CONTINUE`, or an `IF` with one down
/// a branch (what `Kernel::statement` handles).
pub(super) fn stet_branch(e: &CExpr) -> bool {
    match e {
        CExpr::Stet | CExpr::Continue => true,
        CExpr::Call(f, args) if f == "IF" && args.len() == 3 => stet_branch(&args[1]) || stet_branch(&args[2]),
        _ => false,
    }
}

/// Dimension names given literally as the first argument of element and
/// attribute functions; `None` when one of them is computed.
pub(super) fn dimensions_named(text: &str) -> Option<Vec<String>> {
    const FUNCTIONS: &[&str] = &[
        "ATTRS",
        "ATTRN",
        "ELPAR",
        "ELPARN",
        "ELCOMP",
        "ELCOMPN",
        "ELLEV",
        "ELISANC",
        "ELISPAR",
        "ELISCOMP",
        "ELWEIGHT",
        "DIMIX",
        "DIMNM",
        "DIMSIZ",
        "DTYPE",
        "CONSOLIDATECHILDREN",
        "DNEXT",
        "DNLEV",
    ];
    let upper = text.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    let mut out = Vec::new();
    for f in FUNCTIONS {
        let mut from = 0;
        while let Some(i) = upper[from..].find(f) {
            let start = from + i;
            from = start + f.len();
            let before_ok = start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
            let rest = upper[from..].trim_start();
            if !before_ok || !rest.starts_with('(') {
                continue;
            }
            let arg = rest[1..].trim_start();
            if !arg.starts_with('\'') {
                return None;
            }
            // The literal, as written (original case).
            let offset = text.len() - arg.len() + 1;
            let end = text[offset..].find('\'')?;
            let name = &text[offset..offset + end];
            // 'Dim:Hierarchy' names the dimension before the colon.
            out.push(name.split(':').next().unwrap_or(name).trim().to_string());
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Totals asked for together are read in boxes they about fill: a
    /// month's totals of every material and plant, and the few a later
    /// month asked for, are two boxes, not one of both months.
    #[test]
    fn what_is_asked_for_is_read_in_boxes_it_fills() {
        let mut cells: Vec<Vec<ElementId>> = Vec::new();
        for material in 0..100 {
            for plant in 0..12 {
                cells.push(vec![7, material, plant, 5]);
            }
        }
        for material in 0..70 {
            cells.push(vec![7, material, 3, 9]);
        }
        let all: Vec<&[ElementId]> = cells.iter().map(|c| &c[..]).collect();
        let groups = boxes(all.clone(), 0);
        let mut sizes: Vec<usize> = groups.iter().map(Vec::len).collect();
        sizes.sort_unstable();
        assert_eq!(sizes, [70, 1_200]);
        assert!(groups.iter().all(|g| g.iter().all(|c| c[3] == g[0][3])), "a month a box");
        // Every cell once, in one group or another.
        let mut seen: Vec<&[ElementId]> = groups.into_iter().flatten().collect();
        seen.sort_unstable();
        let mut want = all;
        want.sort_unstable();
        assert_eq!(seen, want);
        // A box that is full, or a handful of cells, is left as it is.
        let full: Vec<&[ElementId]> = cells[..1_200].iter().map(|c| &c[..]).collect();
        assert_eq!(boxes(full, 0).len(), 1);
        let few: Vec<&[ElementId]> = [&cells[0][..], &cells[1_250][..]].to_vec();
        assert_eq!(boxes(few, 0).len(), 1);
        assert!(boxes(Vec::new(), 0).is_empty());
    }

    /// Cells asked for in one box are read in parts of at most
    /// `FETCH_CELLS`, in order, every cell once (8.3 million band totals
    /// in one read held 2.3 GB of tables of them at once).
    #[test]
    fn what_is_asked_for_is_read_in_parts_of_at_most_fetch_cells() {
        let n = FETCH_CELLS + FETCH_CELLS / 2;
        let cells: Vec<[ElementId; 2]> = (0..n as u32).map(|i| [i % 1000, i / 1000]).collect();
        let all: Vec<&[ElementId]> = cells.iter().map(|c| &c[..]).collect();
        let groups = fetch_groups(all.clone());
        let sizes: Vec<usize> = groups.iter().map(Vec::len).collect();
        assert_eq!(sizes, [FETCH_CELLS, FETCH_CELLS / 2]);
        let back: Vec<&[ElementId]> = groups.into_iter().flatten().collect();
        assert_eq!(back, all, "in order, every cell once");
        let few: Vec<&[ElementId]> = all[..10].to_vec();
        assert_eq!(fetch_groups(few).len(), 1);
        // A read's tables are of a quarter of a million cells at most (in
        // parts of a million, a year of balances peaked 90 MB higher).
        assert!(FETCH_CELLS <= 1 << 18 && !keeps_slices(FETCH_CELLS));
        assert!(keeps_slices(10) && keeps_slices(FETCH_KEPT_CELLS) && !keeps_slices(FETCH_KEPT_CELLS + 1));
    }

    /// A balance carried forward, asked for at one month and then at the
    /// next: the second finds every item's opening of the months before
    /// kept, though the first worked out more cells than a cube keeps (it
    /// left nothing then, and the second walked every item's chain back
    /// to the first month again).
    #[test]
    fn the_cells_of_a_chain_are_kept_when_the_others_are_too_many() {
        use crate::{CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Op};
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("Chain", dir.path());
        c.storage.sync_mode = crate::config::SyncMode::Never;
        let db = Database::open(c).unwrap();
        let add = |d: &str, n: &str, t| Op::AddElement {
            dimension: d.into(),
            hierarchy: String::new(),
            name: n.into(),
            element_type: t,
        };
        let (items, months) = (400usize, 12usize);
        let mut ops = vec![
            Op::CreateDimension { name: "Item".into() },
            Op::CreateDimension { name: "Month".into() },
            Op::CreateDimension { name: "Figure".into() },
            add("Item", "All", ElementType::Consolidated),
        ];
        for i in 0..items {
            ops.push(add("Item", &format!("i{i}"), ElementType::Numeric));
            ops.push(Op::AddEdge {
                dimension: "Item".into(),
                hierarchy: String::new(),
                parent: "All".into(),
                child: format!("i{i}"),
                weight: 1.0,
            });
        }
        for m in 1..=months {
            ops.push(add("Month", &format!("m{m}"), ElementType::Numeric));
        }
        for f in ["add", "open", "close"] {
            ops.push(add("Figure", f, ElementType::Numeric));
        }
        ops.push(Op::CreateCube {
            name: "Stock".into(),
            dimensions: vec!["Item".into(), "Month".into(), "Figure".into()],
        });
        db.execute(ops).unwrap();
        {
            let model = db.model();
            let cube = model.cube("Stock").unwrap();
            let mut cells = Vec::new();
            for i in 0..items {
                for m in 1..=months {
                    let at = [ElementSpec::new(format!("i{i}")), ElementSpec::new(format!("m{m}")), "add".into()];
                    cells.push(CellWrite { coords: model.resolve(cube, &at).unwrap(), value: ((i + m) as f64).into() });
                }
            }
            db.execute(vec![Op::WriteCells { cube: "Stock".into(), cells }]).unwrap();
        }
        db.execute(vec![Op::SetRules {
            cube: "Stock".into(),
            rules: Some(
                "['open'] = N: IF(DIMIX('Month', !Month) = 1, 0, DB('Stock', !Item, DIMNM('Month', DIMIX('Month', !Month) - 1), 'close'));\n\
                 ['close'] = N: ROUNDP(['open'] + ['add'], 2);"
                    .into(),
            ),
        }])
        .unwrap();
        // (A query: read at a snapshot, which is when a cube keeps cells.)
        let close = |m: usize| {
            let q = format!("SELECT {{[Figure].[Figure].[close]}} ON 0 FROM [Stock] WHERE ([Item].[Item].[All], [Month].[Month].[m{m}])");
            let q = crate::mdx::parse_query(&q).unwrap();
            let r =
                crate::mdx::execute(&db.model(), &q, crate::mdx::MdxOptions::default(), &crate::mdx::AllowAll).unwrap();
            match r.cells.at(0).value {
                crate::CellValue::Number(n) => n,
                ref other => panic!("{other:?}"),
            }
        };
        let through = |m: usize| (0..items).map(|i| (1..=m).map(|k| (i + k) as f64).sum::<f64>()).sum::<f64>();
        // Eleven months of 400 items: 8,800 cells worked out, of the 1,024 kept here.
        assert_eq!(close(11), through(11));
        let _ = stats::take();
        assert_eq!(close(12), through(12));
        let s = stats::take();
        assert!(s.kernel_kept_hits >= items as u64, "{s:?}");
        // Kept by addresses packed into 64 bits (the cube's ids fit them).
        let model = db.model();
        let (packed, wide) = model.cube("Stock").unwrap().with_kernel_cells(|slot| {
            let kept = slot.as_ref().and_then(|c| c.downcast_ref::<Arc<KeptCells>>()).unwrap();
            let count = |f: fn(&CellMap<f64>) -> usize| kept.chain.0.iter().map(|m| f(&m.read())).sum::<usize>();
            (count(|m| m.packed.len()), count(|m| m.wide.len()))
        });
        assert!(packed >= items && wide == 0, "{packed} packed, {wide} not");
    }

    /// A closing balance that adds the month's movements to its opening,
    /// which reads the closing of the month before by name, is a link of the
    /// chain as the opening is: both are kept apart. What only reads the
    /// chain (a flag on the closing) or what the chain only reads (a bill,
    /// read by name a month later) is not.
    #[test]
    fn the_statements_on_the_way_round_a_chain_are_chained() {
        use crate::{Database, DatabaseConfig, ElementType, Op};
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("Chained", dir.path());
        c.storage.sync_mode = crate::config::SyncMode::Never;
        let db = Database::open(c).unwrap();
        let add = |d: &str, n: &str| Op::AddElement {
            dimension: d.into(),
            hierarchy: String::new(),
            name: n.into(),
            element_type: ElementType::Numeric,
        };
        let mut ops = vec![
            Op::CreateDimension { name: "Item".into() },
            Op::CreateDimension { name: "Month".into() },
            Op::CreateDimension { name: "Figure".into() },
            add("Item", "i0"),
        ];
        for m in ["m1", "m2", "m3"] {
            ops.push(add("Month", m));
        }
        for f in ["open", "add", "bill", "paid", "close", "flag"] {
            ops.push(add("Figure", f));
        }
        ops.push(Op::CreateCube {
            name: "Ledger".into(),
            dimensions: vec!["Item".into(), "Month".into(), "Figure".into()],
        });
        db.execute(ops).unwrap();
        let model = db.model();
        let cube = model.cube("Ledger").unwrap();
        let rules = "['open'] = N: IF(DIMIX('Month', !Month) = 1, 0, DB('Ledger', !Item, DIMNM('Month', DIMIX('Month', !Month) - 1), 'close'));
                     ['bill'] = N: ['add'] * 2;
                     ['paid'] = N: IF(DIMIX('Month', !Month) = 1, 0, DB('Ledger', !Item, DIMNM('Month', DIMIX('Month', !Month) - 1), 'bill'));
                     ['close'] = N: ['open'] + ['bill'] - ['paid'];
                     ['flag'] = N: IF(['close'] > 10, 1, 0);";
        let compiled = crate::rules::compile(rules, &model, cube).unwrap();
        let chained: Vec<bool> = compiled.statements.iter().map(|s| s.chained).collect();
        assert_eq!(chained, [true, false, true, true, false], "open, bill, paid, close, flag");
    }

    /// Packed addresses and the others are kept apart and found again.
    #[test]
    fn cell_maps_keep_packed_and_wide_addresses_apart() {
        let mut m: CellMap<f64> = CellMap::default();
        m.insert(CellKey::Packed(7), 1.0);
        m.insert(CellKey::Wide(MemoKey::of(&[7])), 2.0);
        m.insert(CellKey::Wide(MemoKey::of(&[1, 2, 3, 4, 5, 6, 7])), 3.0);
        assert_eq!(m.len(), 3);
        assert_eq!(m.get(&CellKey::Packed(7)), Some(1.0));
        assert_eq!(m.get(&CellKey::Wide(MemoKey::of(&[7]))), Some(2.0));
        assert!(m.contains(&CellKey::Wide(MemoKey::of(&[1, 2, 3, 4, 5, 6, 7]))));
        assert!(!m.contains(&CellKey::Packed(8)));
        m.insert(CellKey::Packed(7), 4.0);
        assert_eq!((m.len(), m.get(&CellKey::Packed(7))), (3, Some(4.0)));
        let shards = Shards::new();
        shards.extend(m.clone().into_entries());
        assert_eq!(shards.get(&CellKey::Packed(7)), Some(4.0));
        assert_eq!(shards.get(&CellKey::Wide(MemoKey::of(&[1, 2, 3, 4, 5, 6, 7]))), Some(3.0));
        assert_eq!(shards.0.iter().map(|s| s.read().len()).sum::<usize>(), 3);
        assert!(m.bytes(7) > m.bytes(1), "a key of seven positions is on the heap");
        m.clear();
        assert!(m.is_empty() && m.get(&CellKey::Packed(7)).is_none());
    }
}
