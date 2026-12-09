//! MDX evaluation.
//!
//! Design notes:
//! * **Security**: every set an operator produces is passed through the
//!   [`MemberFilter`] before any other operator sees it, so invisible members
//!   can never leak into later steps (counts, heads, filters, ...).
//! * **Short-circuiting**: set evaluation carries an optional `limit` hint.
//!   Operators that only need a prefix (`Head`, `Subset`, `TopCount` is not
//!   one of them) pass it down, so e.g. `Head(Filter(set, cond), 5)` stops
//!   evaluating `cond` after five matches. Limits always count members
//!   *after* security filtering.
//! * **Caching**: cell values are cached per query by coordinate, so
//!   calculated members referenced repeatedly are computed once.
//! * **Strict names** (default): member and level references must name the
//!   hierarchy (`[Dim].[Hier].[Member]`); unique names in results always
//!   carry the caret path from the root (`[Dim].[Hier].[Total^North]`).

use std::collections::HashMap;
use std::sync::Arc;

use super::ast::*;
use super::cells::{self, Cells};
use super::format::format_number;
use super::func::{FnName, Func};
use crate::cube::Cube;
use crate::dimension::{AttrValue, Dimension, ElementId, ElementType, Hierarchy};
use crate::model::Model;
use crate::name::NameKey;
use crate::value::CellValue;
use crate::{Error, Result};

/// Decides which elements the executing user may see.
pub trait MemberFilter: Send + Sync {
    fn visible(&self, dimension: &str, hierarchy: &str, element: ElementId) -> bool;
    /// Whether any element may be hidden from the user (`false`: nobody
    /// need ask about each).
    fn restricts_elements(&self) -> bool {
        true
    }
    /// Whether elements of `dimension` may be hidden from the user (asked
    /// where a name is no element's: see
    /// `MdxOptions::conceal_unknown_members`).
    fn restricts_dimension(&self, _dimension: &str) -> bool {
        self.restricts_elements()
    }
    /// The requesting user's private subset of that name (it takes
    /// precedence over a public subset with the same name).
    fn private_subset(&self, _dimension: &str, _hierarchy: &str, _name: &str) -> Option<crate::dimension::Subset> {
        None
    }
    /// Whether the user may read `cube` at all: asked for a cube an
    /// expression names (`[cube].(tuple)`, `LookupCube`), which need not
    /// be the one the query is of.
    fn cube_readable(&self, _cube: &Cube) -> bool {
        true
    }
    /// Whether cells of `cube` may be hidden from the user (cell security).
    fn hides_cells(&self, _cube: &Cube) -> bool {
        false
    }
    /// The user's name.
    fn user(&self) -> &str {
        ""
    }
    /// Whether the user may not read a cell of `cube`. Such a cell is
    /// empty to every expression of a query (a filter's condition, the
    /// value a set is ordered or cut by, a calculated member's formula).
    fn cell_hidden(&self, _cube: &Cube, _coords: &[ElementId]) -> bool {
        false
    }
}

/// The server's other databases, for `[database].[cube].(tuple)`.
pub trait Databases: Sync {
    /// A cube of another database as the caller may read it; `None` when
    /// `database` names the database the query runs in.
    fn open(&self, database: &str, cube: &str) -> Result<Option<ForeignCube>>;
}

/// A cube of another database, opened for reading.
pub struct ForeignCube {
    pub model: Arc<Model>,
    /// The caller's view of that database's members.
    pub filter: Box<dyn MemberFilter>,
    /// Where its cells are read (`None`: from the model).
    pub source: Option<Arc<dyn CellSource + Send + Sync>>,
    /// Whether the caller may read a cell (`None`: every cell).
    pub readable: Option<Box<dyn Fn(&Model, &Cube, &[ElementId]) -> bool + Send + Sync>>,
}

/// No security (every member visible).
/// Where cell values come from (a database reads other nodes' shards
/// remotely; without a source, cells are read from the model).
pub trait CellSource: Sync {
    fn read_cell(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> Result<CellValue>;

    /// Reads many cells at once (one round trip for cells stored on
    /// another node).
    fn read_cells(&self, model: &Model, cube: &Cube, coords: Vec<Vec<ElementId>>) -> Result<Vec<CellValue>> {
        coords.iter().map(|c| self.read_cell(model, cube, c)).collect()
    }

    /// A cell at totals made for the query (see `rules::read_total`), or
    /// `None` where the source cannot work it out here (the cube's cells
    /// are another node's): the totals' members are then summed.
    fn read_total(
        &self,
        model: &Model,
        cube: &Cube,
        coords: &[ElementId],
        totals: &crate::rules::Totals,
    ) -> Result<Option<CellValue>> {
        crate::rules::read_total(model, cube, coords, totals).map(Some)
    }

    /// [`Self::read_cells`] over borrowed addresses (a source that reads
    /// locally needs no copy of them).
    fn read_cells_ref(&self, model: &Model, cube: &Cube, coords: &[&[ElementId]]) -> Result<Vec<CellValue>> {
        self.read_cells(model, cube, coords.iter().map(|c| c.to_vec()).collect())
    }

    /// Whether the cube's cells are read from another node (worth reading
    /// in batches).
    fn is_remote(&self, _model: &Model, _cube: &Cube) -> bool {
        false
    }
}

/// Grids with NON EMPTY axes larger than this find their candidate tuples
/// from the cells that can be non-zero (see `sparse_non_empty`); tests lower
/// it to take that path on small grids.
#[doc(hidden)]
pub static SPARSE_NON_EMPTY_CELLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 20);
/// The same for a cube whose rules calculate: a cell of such a cube may be
/// a formula over totals of other cubes, worked out for every tuple where
/// few hold anything. (A bill for each of 40,000 meters over 12 months,
/// 61,210 of the 480,300 non-empty: 15.7 s every time with each worked out,
/// 1.9 s and then 45 ms from the cells that can be non-zero.)
pub static SPARSE_NON_EMPTY_RULE_CELLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 14);
/// Cells read per batch (one round trip to another node, or one slice).
const PREFETCH_BATCH: usize = 65536;
/// Cells of a grid read per block from this node.
const LOCAL_GRID_BATCH: usize = 1 << 22;
/// Grids smaller than this are read cell by cell.
const PREFETCH_MIN: usize = 16;
/// The cells of a grid's tuples of elements (see `Evaluator::element_part`):
/// each axis's tuples of elements numbered (`None`: a tuple with a
/// calculated member), how many each axis has, and their cells, the first
/// axis varying fastest; a cell is taken when the grid is put together.
struct ElementPart {
    places: Vec<Vec<Option<usize>>>,
    sizes: Vec<usize>,
    cells: Cells,
}

/// The cells a trial evaluation asked for (see `Evaluator::prefetch_for`):
/// those of the query's cube by their coordinates, and those named with
/// their cube, `[cube].(tuple)`.
#[derive(Default)]
struct Wanted {
    own: Vec<Vec<ElementId>>,
    named: Vec<(String, Vec<ElementId>)>,
}

/// Calculated cells of a grid evaluated to decide whether what they read is
/// worth reading ahead (see `Evaluator::prefetch_calculated`).
const PREFETCH_SAMPLE: usize = 8;

/// Grids larger than this are not prefetched (cells are read as needed).
const PREFETCH_MAX: usize = 1_000_000;

/// Tuples of a product tested at once where it is walked for those that hold
/// something (`NonEmpty` where the cells do not narrow it).
const NON_EMPTY_BLOCK: usize = 1 << 16;

pub struct AllowAll;

impl MemberFilter for AllowAll {
    fn visible(&self, _: &str, _: &str, _: ElementId) -> bool {
        true
    }
    fn restricts_elements(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MdxOptions {
    /// Require `[Dim].[Hierarchy].[Member]` references.
    pub strict_names: bool,
    /// Every cell through the interpreter, one by one: none of the paths
    /// that read a grid in blocks or find the non-empty tuples of a large
    /// grid from the stored cells. The results are the same; tests compare
    /// the two.
    pub cell_by_cell: bool,
    /// NON EMPTY by reading the whole grid (in blocks), never from the
    /// stored cells alone. The results are the same; tests compare the two.
    pub dense_non_empty: bool,
    /// Work out, for every cell, whether a rule gives it and which picklist
    /// it offers. Asking a rule set about each cell of a grid is work most
    /// requests never read the answer of (they show values): `false`
    /// leaves both out (`CellsetResult::flags_pending` says so), to be
    /// filled in with `CellFlags` if they are asked for after all.
    pub cell_flags: bool,
    /// A name that is no member, in a dimension elements of which may be
    /// hidden from the user, is what a hidden element's name is (no
    /// member) instead of an error: the two are then not told apart, and
    /// names cannot be tried for whether they are elements.
    pub conceal_unknown_members: bool,
    /// Most cells a cellset may have (at most `MAX_SET_TUPLES`): a larger
    /// one fails the query with `MemoryLimit` before its cells are made.
    pub max_cells: usize,
}

impl Default for MdxOptions {
    fn default() -> Self {
        MdxOptions {
            strict_names: true,
            cell_by_cell: false,
            dense_non_empty: false,
            cell_flags: true,
            conceal_unknown_members: false,
            max_cells: MAX_SET_TUPLES,
        }
    }
}

/// A name in lower case, for telling functions apart by it: kept in place
/// (a function is called for every cell or tuple of a query, and a string
/// made for its name each time was most of calling a cheap one).
struct Lower {
    buf: [u8; Lower::INLINE],
    len: usize,
    long: Option<Box<str>>,
}

impl Lower {
    const INLINE: usize = 40;

    fn of(name: &str) -> Lower {
        let mut buf = [0u8; Lower::INLINE];
        if name.len() > Lower::INLINE {
            return Lower { buf, len: 0, long: Some(name.to_ascii_lowercase().into_boxed_str()) };
        }
        // (Lower case of the ASCII letters only: every other byte, and so
        // the text's encoding, stays as it is.)
        for (to, from) in buf.iter_mut().zip(name.bytes()) {
            *to = from.to_ascii_lowercase();
        }
        Lower { buf, len: name.len(), long: None }
    }

    fn as_str(&self) -> &str {
        match &self.long {
            Some(s) => s,
            None => std::str::from_utf8(&self.buf[..self.len]).unwrap_or_default(),
        }
    }
}

impl std::ops::Deref for Lower {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq<&str> for Lower {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

fn err(msg: impl Into<String>) -> Error {
    Error::Invalid(format!("MDX error: {}", msg.into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MId {
    Element(ElementId),
    Calc(u32),
}

/// A member of a query hierarchy (`h` indexes the query's hierarchy table).
/// Like the reference server, members are path-aware: an element with several parents is a
/// different member under each parent (`via` = the parent it was reached
/// through, `NO_VIA` = its first parent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mem {
    pub h: u16,
    pub id: MId,
    pub via: ElementId,
}

const NO_VIA: ElementId = ElementId::MAX;

/// What a cell shows whose calculated member leads back to the cell itself
/// (the reference server's text).
const RECURSION: &str = "#error (recursion)";

/// Another cube a calculated member is worked out in: per dimension of
/// that cube, the position of the same dimension in the query's cube
/// (its member there is the coordinate) or the element the tuple gave.
struct Elsewhere {
    cube: Arc<Cube>,
    at: Vec<std::result::Result<usize, ElementId>>,
}

impl Mem {
    fn el(h: u16, e: ElementId) -> Mem {
        Mem { h, id: MId::Element(e), via: NO_VIA }
    }

    fn calc(h: u16, c: u32) -> Mem {
        Mem { h, id: MId::Calc(c), via: NO_VIA }
    }

    fn same_element(&self, o: &Mem) -> bool {
        self.h == o.h && self.id == o.id
    }
}

type Tuple = Vec<Mem>;

thread_local! {
    /// Sets of queries (`WITH SET`) worked out on this thread (tests).
    static NAMED_SETS_MADE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Sets written out in queries kept for their later evaluations (tests).
    static INLINE_SETS_KEPT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many sets written out in queries this thread has kept so far.
#[doc(hidden)]
pub fn inline_sets_kept() -> u64 {
    INLINE_SETS_KEPT.with(|n| n.get())
}

/// The members of a level of a hierarchy in its order, and the place of
/// each element among them.
struct Level {
    members: Vec<Mem>,
    /// By element and the parent it is reached through.
    place: HashMap<(MId, ElementId), usize>,
}

/// A set a function only reads: one of the query's or a kept one where it
/// is held, or its own.
enum SetRead {
    Shared(Arc<Vec<Tuple>>),
    Own(Vec<Tuple>),
}

impl std::ops::Deref for SetRead {
    type Target = [Tuple];
    fn deref(&self) -> &[Tuple] {
        match self {
            SetRead::Shared(set) => set,
            SetRead::Own(set) => set,
        }
    }
}

/// What is known of a set written out in a query.
#[derive(Clone)]
enum InlineSet {
    /// Evaluated once so far.
    Seen,
    /// It reads the context it is evaluated in (or may): evaluated anew
    /// every time.
    Varies,
    /// The same wherever it is evaluated: kept.
    Kept(Arc<Vec<Tuple>>),
}

/// A cell's format from its members' `Format` attribute, as on the
/// reference server: the first member that has one, the column axis's
/// members first, then the rows' and the further axes', then the slicer's.
/// A type prefix (`b:`) is dropped; a calculated member's
/// `FORMAT_STRING` stays.
fn element_formats(model: &Model, axes: &[AxisResult], query_axes: usize, cells: &mut Cells) -> Result<()> {
    const ATTR: &str = "Format";
    if !axes.iter().any(|a| a.hierarchies.iter().any(|(d, _)| d.attribute(ATTR).is_some())) {
        return Ok(());
    }
    let of_tuple = |t: TupleRef<'_>| -> Result<Option<Arc<str>>> {
        for m in t.iter() {
            let Some(e) = m.element else { continue };
            match model.attribute(&m.dimension, ATTR, e)?.as_deref() {
                Some(crate::dimension::AttrValue::Text(s)) if !s.trim().is_empty() => {
                    let s = s.trim();
                    let b = s.as_bytes();
                    let typed = b.len() > 2 && b[1] == b':' && b[0].is_ascii_alphabetic();
                    return Ok(Some(Arc::from(if typed { &s[2..] } else { s })));
                }
                _ => {}
            }
        }
        Ok(None)
    };
    // (Each tuple's format is numbered among the cells' once, not looked
    // for at every cell.)
    let mut number = |f: Option<Arc<str>>| f.map(|f| cells.format_id(&f));
    let per_axis: Vec<Vec<Option<u16>>> = axes[..query_axes.min(axes.len())]
        .iter()
        .map(|a| a.tuples.iter().map(|t| Ok(number(of_tuple(t)?))).collect::<Result<_>>())
        .collect::<Result<_>>()?;
    let slicer = match axes.get(query_axes).and_then(|a| a.tuples.first()) {
        Some(t) => number(of_tuple(t)?),
        None => None,
    };
    if slicer.is_none() && per_axis.iter().all(|a| a.iter().all(Option::is_none)) {
        return Ok(());
    }
    for k in 0..cells.len() {
        if cells.is_calculated(k) {
            continue;
        }
        let mut rest = k;
        let mut found = None;
        for formats in &per_axis {
            let n = formats.len().max(1);
            if found.is_none() {
                found = formats.get(rest % n).copied().flatten();
            }
            rest /= n;
        }
        if let Some(f) = found.or(slicer) {
            cells.set_format_id(k, f);
        }
    }
    Ok(())
}

/// Functions that make a set from their arguments and nothing else.
const SET_FUNCTIONS_OF_THEIR_ARGUMENTS: &[&str] = &[
    "head",
    "tail",
    "subset",
    "hierarchize",
    "distinct",
    "union",
    "except",
    "intersect",
    "crossjoin",
    "descendants",
    "ancestors",
    "ancestor",
    "drilldownmember",
    "tm1drilldownmember",
    "tm1subsetall",
    "tm1filterbylevel",
    "tm1filterbypattern",
    "tm1sort",
    "tm1sortbyindex",
    "tm1subsettoset",
];

/// Methods that give members, levels or sets from what they are called on
/// and nothing else.
const METHODS_OF_THEIR_TARGET: &[&str] = &[
    "members",
    "allmembers",
    "children",
    "siblings",
    "parent",
    "firstchild",
    "lastchild",
    "firstsibling",
    "lastsibling",
    "nextmember",
    "prevmember",
    "lag",
    "lead",
    "item",
    "ancestors",
    "levels",
    "level",
];

/// Whether an expression is a set by the way it is written: braces, a
/// range, a name (a set of the query, where it is one), a function (those
/// kept are set functions), or the members, children or siblings of
/// something. (An item, a parent or a tuple is not.)
fn written_as_set(e: &Expr) -> bool {
    match e {
        Expr::Set(_) | Expr::Range(..) | Expr::Call { .. } | Expr::Id(_) => true,
        Expr::Method { name, .. } => {
            matches!(name.to_ascii_lowercase().as_str(), "members" | "allmembers" | "children" | "siblings")
        }
        _ => false,
    }
}

/// Whether an expression, asked for its first tuples, makes little more
/// than those: a set of the query's, members, and the functions that stop
/// where they have enough, over such sets. What is made whole and then cut
/// short (the members of a hierarchy, descendants, an order not kept) is
/// not asked piece by piece.
fn stops_early(e: &Expr) -> bool {
    use crate::mdx::func::Func;
    match e {
        Expr::Id(_) | Expr::Tuple(_) => true,
        Expr::Set(items) => items.iter().all(stops_early),
        Expr::Binary { op: BinOp::Mul, left, right } => stops_early(left) && stops_early(right),
        Expr::Method { name, .. } => matches!(
            name.to_ascii_lowercase().as_str(),
            "currentmember"
                | "parent"
                | "firstchild"
                | "lastchild"
                | "prevmember"
                | "nextmember"
                | "defaultmember"
                | "item"
                | "lag"
                | "lead"
        ),
        Expr::Call { name, args } => match name.func() {
            Some(
                Func::Filter
                | Func::Except
                | Func::Intersect
                | Func::Distinct
                | Func::Unorder
                | Func::Head
                | Func::Subset
                | Func::Generate
                | Func::Drilldownmember
                | Func::Tm1drilldownmember
                | Func::Tm1filterbylevel,
            ) => args.first().is_some_and(stops_early),
            // (Of a member: walked as far as is asked for.)
            Some(Func::Descendants) => true,
            // (Kept in full from its first evaluation.)
            Some(Func::Order | Func::Topcount | Func::Bottomcount) => matches!(args.first(), Some(Expr::Id(_))),
            Some(Func::Crossjoin | Func::Union) => args.iter().all(stops_early),
            _ => false,
        },
        _ => false,
    }
}

/// Hashes an expression as it is written. `false` for expressions with
/// parts no kept set is made of (arithmetic, comparisons, cell references).
fn hash_expr(e: &Expr, h: &mut rustc_hash::FxHasher) -> bool {
    use std::hash::{Hash, Hasher};
    match e {
        Expr::Number(n) => {
            h.write_u8(1);
            h.write_u64(n.to_bits());
            true
        }
        Expr::Str(s) => {
            h.write_u8(2);
            s.hash(h);
            true
        }
        Expr::Id(parts) => {
            h.write_u8(3);
            parts.hash(h);
            true
        }
        Expr::Tuple(items) | Expr::Set(items) => {
            h.write_u8(if matches!(e, Expr::Tuple(_)) { 4 } else { 5 });
            h.write_usize(items.len());
            items.iter().all(|i| hash_expr(i, h))
        }
        Expr::Call { name, args } => {
            h.write_u8(6);
            name.hash(h);
            h.write_usize(args.len());
            args.iter().all(|a| hash_expr(a, h))
        }
        Expr::Method { target, name, args } => {
            h.write_u8(7);
            name.hash(h);
            h.write_usize(args.as_ref().map_or(usize::MAX, |a| a.len()));
            hash_expr(target, h) && args.iter().flatten().all(|a| hash_expr(a, h))
        }
        Expr::Range(a, b) => {
            h.write_u8(8);
            hash_expr(a, h) && hash_expr(b, h)
        }
        _ => false,
    }
}

/// How many sets of queries this thread has worked out so far.
#[doc(hidden)]
pub fn named_sets_made() -> u64 {
    NAMED_SETS_MADE.with(|n| n.get())
}

#[derive(Debug, Clone)]
enum V {
    Empty,
    Num(f64),
    Str(String),
    Bool(bool),
    Member(Option<Mem>),
    Tuple(Tuple),
    Set(Vec<Tuple>),
    Hier(u16),
    Level(u16, u32),
    /// A hierarchy's levels (`h.Levels` without an argument).
    Levels(u16),
    Flag(String),
}

/// Most starts of paths a query remembers the hierarchies of.
const NAMED_HIERS: usize = 32;

/// The start of a path as written and the hierarchy it names.
struct NamedHier {
    first: String,
    second: Option<String>,
    member_follows: bool,
    found: (u16, usize),
}

struct HInfo {
    dim: Arc<Dimension>,
    hier: String,
    /// The hierarchy's position in the dimension (see `Evaluator::h`).
    at: usize,
    /// Position of the dimension in the cube, if it is a cube dimension.
    pos: Option<usize>,
    /// Context slot (after the cube positions) for hierarchies outside the
    /// cube, so `CurrentMember` works for them too.
    slot: Option<usize>,
}

/// Members of several hierarchies of one dimension in one cell: the cell
/// is that of the leaves under all of them (a column of one hierarchy
/// against a row of another, a slicer in one and an axis in the other, a
/// tuple that names another hierarchy than the cell's). The context holds
/// one member for each dimension of the cube: where two meet it holds a
/// calculated member made for them, which reads as the total of those
/// leaves.
struct Meet {
    /// The members, one of each hierarchy, in the order they came.
    parts: Vec<Mem>,
    /// The leaves under every one of them, each with the product of its
    /// weights under them.
    leaves: Vec<(ElementId, f64)>,
    /// The leaves as a set (of the first part's hierarchy), when every
    /// weight is 1: read as one total.
    set: Option<Arc<Vec<Tuple>>>,
}

struct Calc {
    /// `Some`: not a member of the query's, see `Meet`.
    meet: Option<Arc<Meet>>,
    /// The member it was named under.
    parent: Option<Mem>,
    h: u16,
    name: String,
    /// (Shared: evaluating a cell took a copy of the whole tree, a string
    /// per name written in it.)
    expr: Arc<Expr>,
    solve_order: i64,
    format: Option<String>,
}

mod result;
pub use result::*;

mod memory;
pub use memory::{queries as query_memory, Gauge};

pub struct Evaluator<'a> {
    model: &'a Model,
    /// `None` for standalone set expressions (no cell values available).
    cube: Option<&'a Cube>,
    dims: Vec<Arc<Dimension>>,
    opts: MdxOptions,
    filter: &'a dyn MemberFilter,
    /// Whether cells of the cube may be hidden from the user (see `cell`).
    masks: bool,
    /// Whether the cube's rules calculate, and whether they are of
    /// `UNDEFVALS`: asked once for a query, where every cell asks. (Each
    /// cell of a grid asked the model both, the rules found and their
    /// structure hashed each time.)
    rules_kind: Option<(bool, bool)>,
    hiers: Vec<HInfo>,
    calcs: Vec<Calc>,
    set_exprs: HashMap<NameKey, Expr>,
    /// The query's sets (`WITH SET`) worked out so far: each once, as the
    /// user may see it, and shared by everything that refers to it.
    sets: HashMap<NameKey, Arc<Vec<Tuple>>>,
    /// Sets written out in the query that are the same wherever they are
    /// evaluated (see [`Self::inline_set`]), by what they are written as.
    inline_sets: HashMap<u64, Vec<(Expr, InlineSet)>>,
    /// The levels asked for so far (see [`Self::level`]).
    levels: std::cell::RefCell<HashMap<(u16, u32), Arc<Level>>>,
    /// Cells worked out by calculated members, by their context; no more
    /// than `CELL_MEMO` (memory audit 16: one entry per calculated cell,
    /// some 250 bytes, without a bound).
    cache: rustc_hash::FxHashMap<Box<[Mem]>, V>,
    depth: usize,
    /// Whether the tuples `sparse_non_empty` last gave are exactly the
    /// non-empty ones (a cube without rules, every member a leaf: each
    /// tuple is one stored cell, and those that hold nothing were not
    /// listed), not a superset to be tested cell by cell.
    sparse_exact: bool,
    /// Hierarchy of each context slot after the cube positions.
    extra_slots: Vec<u16>,
    /// The hierarchies the starts of paths were found to name, by the
    /// names as written (see `resolve_hierarchy`).
    named_hiers: Vec<NamedHier>,
    /// Unknown members evaluate to nothing instead of failing (the reference server
    /// `ExecuteMDXSetExpression` behavior).
    lenient_members: bool,
    source: Option<&'a dyn CellSource>,
    /// Cells of other cubes read through `[cube].(...)`.
    foreign: HashMap<(String, Vec<ElementId>), V>,
    /// Elements may be hidden from the user (see `hidden`).
    secured: bool,
    /// Whether an element a query named or reached is hidden from the user,
    /// by hierarchy and element (asked once).
    hidden_seen: HashMap<(u16, ElementId), bool>,
    /// The names that are elements hidden from the user (no member).
    hidden_ids: std::collections::HashSet<Vec<IdPart>>,
    /// The cubes expressions have named that the user may read, each with
    /// whether cells of it may be hidden from the user (asked once a cube).
    named_cubes: Vec<(usize, bool)>,
    /// Cells of the query's cube read ahead in batches from another node.
    prefetched: rustc_hash::FxHashMap<Vec<ElementId>, CellValue>,
    /// While set, cells not prefetched are noted here and read as empty
    /// instead of fetched (see `prefetch_for`).
    collecting: Option<Wanted>,
    /// Set while a calculated member is worked out in another cube (see
    /// `cube_tuple`): the cells its formula reads are that cube's.
    elsewhere: Option<Elsewhere>,
    /// The cells of calculated members being worked out, outermost first
    /// (see `entered`).
    evaluating: Vec<u64>,
    /// The query's sets being worked out, outermost first: a set that
    /// names itself, or two that name each other, are told (worked out
    /// again from inside without end, they overflowed the stack, which
    /// ends the process).
    making_sets: Vec<NameKey>,
    /// The members made for members of several hierarchies (see `Meet`),
    /// by their parts in the order of their hierarchies.
    meets: HashMap<Vec<Mem>, Mem>,
    /// The default member at each position of the cube, once asked for:
    /// what a context holds where the query has put nothing.
    defaults: Vec<Mem>,
    /// Whether the default member at each position of the cube holds every
    /// leaf of its dimension once, where it was asked (see `placed`).
    covers: HashMap<usize, bool>,
    /// What the query holds (see `memory`).
    holding: memory::Holding,
    /// The hierarchy the axes of the grid being worked out put at each
    /// position of the cube (see `note_axes`).
    axis_h: Vec<Option<u16>>,
    /// The members identifiers stood for so far. A member named in an
    /// expression evaluated per tuple (the value of an ORDER, the test of
    /// a FILTER) is looked up by its names once, not for every tuple.
    members_by_id: HashMap<Vec<IdPart>, Mem>,
    databases: Option<&'a dyn Databases>,
    /// The query's context once its slicer is known (named sets are
    /// evaluated in it).
    set_context: Option<Vec<Mem>>,
    /// Aggregates over a set that is the same everywhere (a query's set or
    /// a kept one), and the rank tables of `Rank` over one, by the set,
    /// the value expression and the context the set's tuples do not replace
    /// (see `Evaluator::kept_key`); the set is held so that its address
    /// is not used again. A share of the sum over 20 groups summed the 20
    /// at each of 40,000 cells; a rank among 2,000 evaluated the 2,000
    /// values at each of 2,000 rows.
    kept_aggregates: HashMap<KeptKey, (Arc<Vec<Tuple>>, V)>,
    rank_tables: HashMap<KeptKey, (Arc<Vec<Tuple>>, Arc<RankTable>)>,
    /// `Order`, `TopCount` (in full) and `Filter` of such a set, the same
    /// way (a calculated member ordering a set of 20,000 sorted it at each
    /// of 1,000 cells: 30 s).
    kept_sets: HashMap<KeptKey, (Arc<Vec<Tuple>>, Arc<Vec<Tuple>>)>,
    /// The tuples `kept_sets` holds together (no more than `KEPT_TUPLES`).
    kept_tuples: usize,
    /// Whether all tuples of such a set are of the same hierarchies, by its
    /// address (held). Checked at every cell, it cost a rank by place eight
    /// times what it saved.
    uniform: HashMap<usize, (Arc<Vec<Tuple>>, bool)>,
    /// Those of them a noting pass has noted the cells of (see
    /// `prefetch_for`): noted once, not at every cell.
    noted: std::collections::HashSet<KeptKey>,
    /// The first tuples of a filter of such a set, where only those were
    /// asked for (its first item): the set (held), the tuples found, and
    /// whether they are all that pass. Asked again at the same key for no
    /// more than these, they are given from here.
    limited: HashMap<KeptKey, (Arc<Vec<Tuple>>, Arc<Vec<Tuple>>, bool)>,
    /// Every member's place in its hierarchy, depth first, for
    /// `Hierarchize`: made once for a hierarchy. (Made at every call: 30,000
    /// places, at each cell of a member that asks.)
    hier_orders: HashMap<u16, Arc<HashMap<ElementId, usize>>>,
    /// Whether no tuple of such a set is in it twice, by its address
    /// (held): what is left of it by `Except` or `Intersect` then needs
    /// no second look.
    distinct: HashMap<usize, (Arc<Vec<Tuple>>, bool)>,
    /// A set being evaluated met a member that is not there (the children
    /// or first child of a leaf, the parent of a root, an item past the
    /// end): see `eval_axes`.
    missing_member: std::cell::Cell<bool>,
}

/// See `Evaluator::kept_aggregates`: the set's and the expression's
/// addresses, the function, and the context with the set's hierarchies set
/// to its first tuple.
type KeptKey = (usize, usize, u8, Vec<Mem>);

/// What `Evaluator::kept_set` found.
/// Most cells of calculated members one query keeps; past it, the rest
/// are worked out again where they are asked for again (memory audit 16).
const CELL_MEMO: usize = 1 << 20;

/// Most tuples one query keeps of set functions' results over sets that
/// are the same everywhere; past it, they are computed again.
pub(super) const KEPT_TUPLES: usize = 1 << 21;

enum Kept {
    Done(Vec<Tuple>),
    Compute(Option<(KeptKey, Arc<Vec<Tuple>>)>, Vec<Tuple>),
    Not,
}

/// The places and values of a set's tuples for `Rank`.
struct RankTable {
    /// Each tuple's first place and its value.
    places: HashMap<Tuple, (usize, f64)>,
    /// The values (not NaN), largest first.
    values: Vec<f64>,
}

const MAX_DEPTH: usize = 40;
/// Calculated members worked out inside each other at most. A member that
/// leads back to its own cell is found as that (`entered`); this only
/// bounds how far a chain goes (the stack grows as it does). (At 40, sixty
/// members built on one another, or a running total asked for at its
/// sixtieth period alone, failed as "recursive".)
const CALC_DEPTH: usize = 4096;

impl<'a> Evaluator<'a> {
    pub fn new(model: &'a Model, cube: &'a Cube, opts: MdxOptions, filter: &'a dyn MemberFilter) -> Result<Self> {
        let dims = model.cube_dimensions(cube)?;
        Ok(Evaluator {
            rules_kind: None,
            model,
            cube: Some(cube),
            dims,
            opts,
            filter,
            masks: filter.hides_cells(cube),
            hiers: Vec::new(),
            calcs: Vec::new(),
            set_exprs: HashMap::default(),
            sets: HashMap::default(),
            inline_sets: HashMap::default(),
            levels: Default::default(),
            cache: Default::default(),
            depth: 0,
            sparse_exact: false,
            extra_slots: Vec::new(),
            named_hiers: Vec::new(),
            lenient_members: false,
            source: None,
            foreign: HashMap::default(),
            named_cubes: Vec::new(),
            secured: filter.restricts_elements(),
            hidden_seen: HashMap::default(),
            hidden_ids: Default::default(),
            prefetched: Default::default(),
            collecting: None,
            elsewhere: None,
            evaluating: Vec::new(),
            making_sets: Vec::new(),
            meets: HashMap::default(),
            defaults: Vec::new(),
            axis_h: Vec::new(),
            members_by_id: HashMap::default(),
            databases: None,
            set_context: None,
            kept_aggregates: HashMap::default(),
            rank_tables: HashMap::default(),
            kept_sets: HashMap::default(),
            kept_tuples: 0,
            covers: HashMap::default(),
            holding: Default::default(),
            uniform: HashMap::default(),
            noted: Default::default(),
            limited: Default::default(),
            hier_orders: HashMap::default(),
            distinct: HashMap::default(),
            missing_member: std::cell::Cell::new(false),
        })
    }

    /// Reads cells through `source` (e.g. a clustered database).
    pub fn with_source(mut self, source: &'a dyn CellSource) -> Self {
        self.source = Some(source);
        self
    }

    pub fn with_databases(mut self, databases: &'a dyn Databases) -> Self {
        self.databases = Some(databases);
        self
    }

    fn read_raw(&self, cube: &Cube, ids: &[ElementId]) -> Result<CellValue> {
        if self.cube.is_some_and(|c| std::ptr::eq(c, cube)) {
            if let Some(v) = self.prefetched.get(ids) {
                return Ok(v.clone());
            }
        }
        match self.source {
            Some(s) => s.read_cell(self.model, cube, ids),
            None => self.model.read_cell(cube, ids),
        }
    }

    // ----- hierarchy table -----

    fn hier_index(&mut self, dim: &Arc<Dimension>, hier: &str) -> u16 {
        use crate::name::names_equal;
        if let Some(i) =
            self.hiers.iter().position(|h| names_equal(h.dim.name(), dim.name()) && names_equal(&h.hier, hier))
        {
            return i as u16;
        }
        let pos = self.dims.iter().position(|d| names_equal(d.name(), dim.name()));
        let h = dim.hierarchy(hier).expect("hierarchy checked by caller");
        let slot = if pos.is_none() {
            self.extra_slots.push(self.hiers.len() as u16);
            Some(self.dims.len() + self.extra_slots.len() - 1)
        } else {
            None
        };
        let at = dim.hierarchy_position(hier).expect("hierarchy checked by caller");
        self.hiers.push(HInfo { dim: dim.clone(), hier: h.name().to_string(), at, pos, slot });
        (self.hiers.len() - 1) as u16
    }

    fn h(&self, h: u16) -> &Hierarchy {
        // By position: this is asked for with every member a query handles.
        let hi = &self.hiers[h as usize];
        hi.dim.hierarchy_at(hi.at).expect("hierarchy exists")
    }

    fn mdepth(&self, m: Mem) -> u32 {
        match m.id {
            // The depth of the occurrence the member stands for: its first
            // (see `MemberTables`), or the one under the parent it was
            // reached through.
            MId::Element(e) => {
                let tables = self.h(m.h).member_tables();
                if m.via != NO_VIA {
                    tables.depth(m.via).map_or(0, |d| d + 1)
                } else {
                    tables.depth(e).unwrap_or(0)
                }
            }
            MId::Calc(c) => self.calcs[c as usize].parent.map_or(0, |p| self.mdepth(p) + 1),
        }
    }

    /// Default member of a cube position: first root element of the
    /// dimension's default hierarchy (the reference server behavior).
    fn default_member(&mut self, pos: usize) -> Result<Mem> {
        let dim = self.dims[pos].clone();
        // (One emptied has none: the first of a hierarchy that has.)
        let hname = dim
            .default_hierarchy()
            .filter(|h| !h.is_empty())
            .or_else(|| dim.hierarchies().find(|h| !h.is_empty()))
            .or_else(|| dim.hierarchies().next())
            .map(|h| h.name().to_string())
            .ok_or_else(|| err(format!("dimension '{}' has no hierarchy", dim.name())))?;
        let h = self.hier_index(&dim, &hname);
        self.first_root(h).ok_or_else(|| err(format!("hierarchy '{}' is empty", hname)))
    }

    fn default_context(&mut self) -> Result<Vec<Mem>> {
        if self.defaults.is_empty() {
            self.defaults = (0..self.dims.len()).map(|p| self.default_member(p)).collect::<Result<_>>()?;
        }
        Ok(self.defaults.clone())
    }

    /// Registers the hierarchies of the cube's dimensions that a query
    /// names, wherever it does: whether two of one dimension meet in a cell
    /// must not depend on which was named first.
    pub(super) fn register_hierarchies(&mut self, q: &Query) {
        // (A dimension of one hierarchy has nothing to meet.)
        let of_several: Vec<Arc<Dimension>> =
            self.dims.iter().filter(|d| d.hierarchies().nth(1).is_some()).cloned().collect();
        if of_several.is_empty() {
            return;
        }
        let mut named: Vec<&[IdPart]> = Vec::new();
        for w in &q.with {
            match w {
                WithItem::Member { path, expr, .. } => {
                    named.push(path);
                    named_in(expr, &mut named);
                }
                WithItem::Set { expr, .. } => named_in(expr, &mut named),
            }
        }
        for e in q.axes.iter().map(|a| &a.set).chain(&q.slicer) {
            named_in(e, &mut named);
        }
        for parts in named.iter().filter(|p| p.len() >= 2) {
            let Some(dim) = of_several.iter().find(|d| crate::name::names_equal(d.name(), &parts[0].name)) else {
                continue;
            };
            if dim.hierarchy(&parts[1].name).is_some() && dim.hierarchy_position(&parts[1].name).is_some() {
                self.hier_index(dim, &parts[1].name);
            }
        }
    }

    /// Whether more than one hierarchy of the dimension at a position of
    /// the cube has been named in the query so far.
    fn several_at(&self, p: usize) -> bool {
        self.hiers.iter().filter(|h| h.pos == Some(p)).count() > 1
    }

    /// Whether `m`, put where a context holds `base`, meets it instead of
    /// taking its place: both are elements (or `base` is such a meeting
    /// already), of different hierarchies, and `base` was put there by the
    /// query (the default member is what stands where nothing was).
    fn must_meet(&self, base: Mem, m: Mem) -> bool {
        let MId::Element(_) = m.id else { return false };
        match base.id {
            MId::Calc(c) => self.calcs[c as usize].meet.is_some(),
            MId::Element(_) => {
                base.h != m.h
                    && self.hiers[m.h as usize].pos.is_some_and(|p| self.defaults.get(p).is_some_and(|d| *d != base))
            }
        }
    }

    /// The member that stands for `m` met with `base` (see `Meet`).
    fn meet(&mut self, base: Mem, m: Mem) -> Mem {
        let mut parts = match base.id {
            MId::Calc(c) => self.calcs[c as usize].meet.as_ref().map_or_else(Vec::new, |x| x.parts.clone()),
            MId::Element(_) => vec![base],
        };
        match parts.iter_mut().find(|x| x.h == m.h) {
            Some(same) => *same = m,
            None => parts.push(m),
        }
        if let [one] = parts.as_slice() {
            return self.placed(*one);
        }
        self.meeting(parts)
    }

    /// `m` as the context holds it where the query puts it. A context holds
    /// the default member where the query has put nothing, and that takes
    /// no part in a cell: the default member put there by the query does,
    /// and is held as a meeting of itself alone. (Where it holds every leaf
    /// the two are the same.)
    fn placed(&mut self, m: Mem) -> Mem {
        let Some(p) = self.hiers[m.h as usize].pos else { return m };
        if !self.several_at(p) || self.defaults.get(p).is_none_or(|d| d.h != m.h || d.id != m.id) {
            return m;
        }
        let covers = match self.covers.get(&p) {
            Some(covers) => *covers,
            None => {
                let covers = match m.id {
                    MId::Element(e) => {
                        let dim = &self.dims[p];
                        let under = dim.leaf_weights(e);
                        let leaves = (0..dim.id_capacity() as ElementId)
                            .filter(|e| dim.element(*e).is_some() && dim.element_type(*e).is_leaf())
                            .count();
                        under.len() == leaves && under.iter().all(|(_, w)| w == 1.0)
                    }
                    MId::Calc(_) => true,
                };
                self.covers.insert(p, covers);
                covers
            }
        };
        if covers {
            m
        } else {
            self.meeting(vec![m])
        }
    }

    /// The member that stands for `parts`, members of as many hierarchies.
    fn meeting(&mut self, parts: Vec<Mem>) -> Mem {
        let last = *parts.last().expect("a member at least");
        let mut key = parts.clone();
        key.sort_by_key(|x| x.h);
        if let Some(made) = self.meets.get(&key) {
            return *made;
        }
        let dim = self.hiers[last.h as usize].dim.clone();
        let mut leaves: Vec<(ElementId, f64)> = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            let MId::Element(e) = part.id else { continue };
            let under = dim.leaf_weights(e);
            if i == 0 {
                leaves = under.iter().collect();
            } else {
                let weights: rustc_hash::FxHashMap<ElementId, f64> = under.iter().collect();
                leaves = leaves.into_iter().filter_map(|(l, w)| weights.get(&l).map(|x| (l, w * x))).collect();
            }
        }
        leaves.retain(|(_, w)| *w != 0.0);
        let h = parts[0].h;
        let set = leaves
            .iter()
            .all(|(_, w)| *w == 1.0)
            .then(|| Arc::new(leaves.iter().map(|(l, _)| vec![Mem::el(h, *l)]).collect()));
        let name = parts.iter().map(|x| self.member_name(*x)).collect::<Vec<_>>().join(" & ");
        self.calcs.push(Calc {
            meet: Some(Arc::new(Meet { parts, leaves, set })),
            parent: None,
            h: last.h,
            name,
            expr: Arc::new(Expr::Null),
            // (Under every member of the query's: their formulas are
            // worked out at this cell, which then reads as a total.)
            solve_order: i64::MIN,
            format: None,
        });
        let made = Mem::calc(last.h, self.calcs.len() as u32 - 1);
        self.meets.insert(key, made);
        made
    }

    /// The cell of members of several hierarchies (see `Meet`): the total
    /// of the leaves under all of them, worked out as a total of the cube
    /// is (its rules apply); leaf by leaf where the leaves have weights.
    fn meet_value(&mut self, meet: &Meet, coords: &[Mem]) -> Result<V> {
        let h = meet.parts[0].h;
        let Some(p) = self.hiers[h as usize].pos else { return Ok(V::Empty) };
        // One member alone (see `placed`): its own cell.
        if let [one] = meet.parts.as_slice() {
            let mut c = coords.to_vec();
            c[p] = *one;
            return self.cell_unmasked(&c);
        }
        let at = |leaf: ElementId| {
            let mut c = coords.to_vec();
            c[p] = Mem::el(h, leaf);
            c
        };
        match (meet.leaves.as_slice(), &meet.set) {
            ([], _) => return Ok(V::Empty),
            // One leaf: its cell, text too.
            ([(leaf, w)], _) if *w == 1.0 => return self.cell_unmasked(&at(*leaf)),
            (_, Some(set)) => {
                if let Some(v) = self.aggregate_cell(set, coords)? {
                    return Ok(v);
                }
            }
            _ => {}
        }
        let mut sum = 0.0;
        for (n, (leaf, w)) in meet.leaves.iter().enumerate() {
            crate::cancel::check_every(n, 1024)?;
            if let V::Num(x) = self.cell_unmasked(&at(*leaf))? {
                sum += x * w;
            }
        }
        Ok(if sum == 0.0 { V::Empty } else { V::Num(sum) })
    }

    /// What a calculated member gives at a cell it was entered for.
    fn calc_value(&mut self, c: u32, coords: &[Mem]) -> Result<V> {
        if let Some(meet) = self.calcs[c as usize].meet.clone() {
            return self.meet_value(&meet, coords);
        }
        let expr = self.calcs[c as usize].expr.clone();
        match crate::with_stack(|| self.eval_scalar(&expr, coords)) {
            // What is wrong with one cell is what that cell says: the query
            // is answered.
            Err(e) => match cell_error(&e) {
                Some(text) => Ok(V::Str(text)),
                None => Err(e),
            },
            done => done,
        }
    }

    /// Refuses what has no cell: a set whose tuples are not all of the
    /// same hierarchies in the same order, a hierarchy twice in a tuple,
    /// and a hierarchy in two places of the query (two axes, or an axis
    /// and the WHERE clause). The first ended the server (the axis was
    /// laid out by its first tuple, the others indexed past their end);
    /// the others were answered with one of the two members left out
    /// without a word, where the reference server refuses each.
    fn check_places(&self, slicer: &[Mem], axes: &[Vec<Tuple>]) -> Result<()> {
        let named = |h: u16| {
            let hi = &self.hiers[h as usize];
            format!("[{}].[{}]", hi.dim.name(), hi.hier)
        };
        let twice = |t: &[Mem]| (1..t.len()).find(|i| t[..*i].iter().any(|m| m.h == t[*i].h)).map(|i| t[i].h);
        if let Some(h) = twice(slicer) {
            return Err(err(format!("Duplicate dimension in tuple: {} is named twice in the WHERE clause", named(h))));
        }
        let mut taken: Vec<u16> = slicer.iter().map(|m| m.h).collect();
        let in_where = taken.len();
        for (k, axis) in axes.iter().enumerate() {
            let Some(first) = axis.first() else { continue };
            if let Some(h) = twice(first) {
                return Err(err(format!(
                    "Duplicate dimension in tuple: {} is named twice in a tuple of axis {k}",
                    named(h)
                )));
            }
            if axis.iter().any(|t| t.len() != first.len() || t.iter().zip(first).any(|(m, f)| m.h != f.h)) {
                return Err(err(format!(
                    "Tuple has incorrect dimensionality for its set: the tuples of axis {k} are not all of the same hierarchies"
                )));
            }
            for m in first {
                if let Some(at) = taken.iter().position(|h| *h == m.h) {
                    return Err(err(if at < in_where {
                        format!("{} is on axis {k} and in the WHERE clause", named(m.h))
                    } else {
                        format!("Dimension inconsistency: {} is on more than one axis", named(m.h))
                    }));
                }
            }
            taken.extend(first.iter().map(|m| m.h));
        }
        Ok(())
    }

    /// The hierarchy the axes of a grid put at each position of the cube,
    /// kept for the programs of the calculated members worked out over it
    /// (`block_program`); `false` when members of two hierarchies of one
    /// dimension meet in its cells (two axes, or an axis and the context),
    /// which the paths that lay elements out by position do not take.
    fn note_axes<'t>(&mut self, ctx: &[Mem], firsts: impl Iterator<Item = &'t Tuple>) -> bool {
        let n = self.dims.len();
        let mut axis_h: Vec<Option<u16>> = vec![None; n];
        let mut apart = true;
        for first in firsts {
            for m in first {
                let Some(p) = self.hiers[m.h as usize].pos.filter(|p| *p < n) else { continue };
                if !self.several_at(p) {
                    continue;
                }
                if axis_h[p].is_some_and(|h| h != m.h) || ctx.get(p).is_some_and(|base| self.must_meet(*base, *m)) {
                    apart = false;
                }
                axis_h[p] = Some(m.h);
            }
        }
        self.axis_h = axis_h;
        apart
    }

    // ----- security -----

    fn visible(&self, m: Mem) -> bool {
        match m.id {
            MId::Calc(_) => true,
            MId::Element(e) => {
                let hi = &self.hiers[m.h as usize];
                self.filter.visible(hi.dim.name(), &hi.hier, e)
            }
        }
    }

    /// Applies security (and the limit hint) to a freshly materialized set.
    fn secure(&self, set: Vec<Tuple>, limit: Option<usize>) -> Vec<Tuple> {
        // (Nobody's elements are hidden from an administrator: the set as
        // it is, not asked about member by member.)
        let mut out: Vec<Tuple> =
            if self.secured { set.into_iter().filter(|t| t.iter().all(|m| self.visible(*m))).collect() } else { set };
        if let Some(l) = limit {
            out.truncate(l);
        }
        out
    }

    // ----- names -----

    fn member_name(&self, m: Mem) -> String {
        match m.id {
            MId::Element(e) => self.hiers[m.h as usize].dim.element_name(e).to_string(),
            MId::Calc(c) => self.calcs[c as usize].name.clone(),
        }
    }

    /// `[Dim].[Hier].[...]` for an element's first occurrence (see
    /// [`Self::member_path`]).
    pub fn unique_name_of(dim: &Dimension, h: &Hierarchy, e: ElementId) -> String {
        let (mut out, mut path) = (String::new(), Vec::new());
        Self::push_unique_name_of(&mut out, &mut path, dim, h, e, None);
        out
    }

    /// Appends the unique name of an occurrence of an element (`via`: the
    /// parent it was reached through, `None` for its first occurrence) to
    /// `out` (`path` is working space).
    fn push_unique_name_of(
        out: &mut String,
        path: &mut Vec<ElementId>,
        dim: &Dimension,
        h: &Hierarchy,
        e: ElementId,
        via: Option<ElementId>,
    ) {
        Self::member_path(path, h, e, via);
        out.reserve(16 + dim.name().len() + h.name().len() + 16 * path.len());
        out.push('[');
        push_esc(out, dim.name());
        out.push_str("].[");
        push_esc(out, h.name());
        out.push_str("].[");
        for (i, id) in path.iter().rev().enumerate() {
            if i > 0 {
                out.push('^');
            }
            push_esc(out, dim.element_name(*id));
        }
        out.push(']');
    }

    /// The elements that name an occurrence of an element, as the reference
    /// server names it: the element alone when it occurs once in the
    /// hierarchy, otherwise it and its ancestors up to the first that tells
    /// this occurrence from the element's other ones (`P-10009` under its
    /// family and under new launches: `Family A^P-10009`, `New
    /// Launches^P-10009`). Element first, then up. (The whole path from the
    /// root was written before.)
    fn member_path(path: &mut Vec<ElementId>, h: &Hierarchy, e: ElementId, via: Option<ElementId>) {
        path.clear();
        path.push(e);
        let tables = h.member_tables();
        if tables.is_single() || (h.parents(e).len() <= 1 && via.is_none() && Self::occurs_once(h, e)) {
            return;
        }
        // This occurrence's ancestors: the parent it was reached through,
        // then first parents up.
        let mut own = vec![e];
        let mut cur = via.or_else(|| tables.parent(e));
        while let Some(p) = cur {
            own.push(p);
            if own.len() > 10_000 {
                break;
            }
            cur = tables.parent(p);
        }
        // Every occurrence's ancestors (a few; capped).
        let mut all: Vec<Vec<ElementId>> = Vec::new();
        let mut stack: Vec<Vec<ElementId>> = vec![vec![e]];
        while let Some(p) = stack.pop() {
            let top = *p.last().expect("a path");
            let parents = h.parents(top);
            if parents.is_empty() || p.len() > 10_000 {
                all.push(p);
            } else {
                for q in parents {
                    let mut next = p.clone();
                    next.push(*q);
                    stack.push(next);
                }
            }
            if all.len() + stack.len() > 4096 {
                break;
            }
        }
        if all.len() <= 1 {
            return;
        }
        // The fewest ancestors that no other occurrence shares.
        let mut k = 0;
        while k + 1 < own.len() && all.iter().any(|q| *q != own && q.len() > k && q[..=k] == own[..=k]) {
            k += 1;
        }
        path.clear();
        path.extend_from_slice(&own[..=k]);
    }

    /// Whether an element and all its ancestors have one parent each (it
    /// occurs once).
    fn occurs_once(h: &Hierarchy, e: ElementId) -> bool {
        let mut cur = e;
        for _ in 0..10_000 {
            match h.parents(cur) {
                [] => return true,
                [p] => cur = *p,
                _ => return false,
            }
        }
        true
    }

    fn unique_name(&self, m: Mem) -> String {
        let hi = &self.hiers[m.h as usize];
        match m.id {
            MId::Element(e) => {
                let (mut out, mut path) = (String::new(), Vec::new());
                Self::push_unique_name_of(
                    &mut out,
                    &mut path,
                    &hi.dim,
                    self.h(m.h),
                    e,
                    (m.via != NO_VIA).then_some(m.via),
                );
                out
            }
            MId::Calc(c) => {
                format!("[{}].[{}].[{}]", esc(hi.dim.name()), esc(&hi.hier), esc(&self.calcs[c as usize].name))
            }
        }
    }

    /// A subset of a hierarchy: the user's private one first, then the public one.
    fn find_subset(&self, h: u16, name: &str) -> Option<crate::dimension::Subset> {
        let hi = &self.hiers[h as usize];
        self.filter.private_subset(hi.dim.name(), &hi.hier, name).or_else(|| self.h(h).subset(name).cloned())
    }

    /// The members of a subset (dynamic subsets are evaluated).
    fn subset_set(&mut self, h: u16, subset: &crate::dimension::Subset, limit: Option<usize>) -> Result<Vec<Tuple>> {
        let s: Vec<Tuple> = match &subset.expression {
            Some(src) => {
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    self.depth -= 1;
                    return Err(err(format!("subset '{}' is recursive", subset.name)));
                }
                let e = super::parser::parse_expression(src);
                let r = e.and_then(|e| {
                    let base = self.default_context()?;
                    self.eval_set(&e, &base, None)
                });
                self.depth -= 1;
                r?
            }
            None => subset.elements.iter().filter_map(|e| self.find_member(h, e)).map(|m| vec![m]).collect(),
        };
        Ok(self.secure(s, limit))
    }

    fn find_member(&self, h: u16, name: &str) -> Option<Mem> {
        // An element whose own name has a caret in it: the name as it is,
        // before it is read as a path. (`[x^y]` answered with the element
        // `y` under `x`, or with none.)
        if name.contains('^') {
            if let Ok(e) = self.hiers[h as usize].dim.lookup_in(self.h(h), name) {
                return Some(Mem::el(h, e));
            }
        }
        let leaf = name.rsplit('^').next().unwrap_or(name);
        let key = NameKey::new(leaf);
        if let Some(i) = self.calcs.iter().position(|c| c.h == h && NameKey::new(&c.name) == key) {
            return Some(Mem::calc(h, i as u32));
        }
        let hi = &self.hiers[h as usize];
        let e = hi.dim.lookup_in(self.h(h), leaf).ok()?;
        // A caret path selects the member under a specific parent.
        let via = name
            .rsplit('^')
            .nth(1)
            .and_then(|p| hi.dim.lookup_in(self.h(h), p).ok())
            .filter(|p| {
                let parents = self.h(h).parents(e);
                parents.len() > 1 && parents.contains(p) && self.h(h).member_tables().parent(e) != Some(*p)
            })
            .unwrap_or(NO_VIA);
        Some(Mem { h, id: MId::Element(e), via })
    }

    /// Depth-first walk of a hierarchy (the reference server `.Members`): roots in index order,
    /// children in edge order; multi-parent elements appear under each parent.
    fn dfs_members(&self, h: u16) -> Vec<Mem> {
        let hier = self.h(h);
        let mut out = Vec::with_capacity(hier.len());
        let mut stack: Vec<Mem> = hier.roots().map(|e| Mem::el(h, e)).collect();
        stack.reverse();
        while let Some(m) = stack.pop() {
            out.push(m);
            let mut kids = self.children(m);
            kids.reverse();
            stack.extend(kids);
        }
        out
    }

    /// Resolves `[Dim].[Hier]` (or `[Dim]`) at the start of a path.
    /// Returns the hierarchy and how many parts were consumed.
    fn resolve_hierarchy(&mut self, parts: &[IdPart], member_follows: bool) -> Result<Option<(u16, usize)>> {
        // What the same names were found to be before, in this query: an
        // expression evaluated at every cell or tuple names its hierarchies
        // each time (a dimension and a hierarchy looked up by name, the
        // hierarchy's name copied, the query's hierarchies searched).
        let second = parts.get(1).map(|p| &*p.name);
        let known = self.named_hiers.iter().find(|n| {
            n.member_follows == member_follows && *n.first == *parts[0].name && n.second.as_deref() == second
        });
        if let Some(known) = known {
            return Ok(Some(known.found));
        }
        let found = self.find_hierarchy(parts, member_follows)?;
        if let Some(found) = found {
            if self.named_hiers.len() < NAMED_HIERS {
                self.named_hiers.push(NamedHier {
                    first: parts[0].name.to_string(),
                    second: second.map(str::to_string),
                    member_follows,
                    found,
                });
            }
        }
        Ok(found)
    }

    fn find_hierarchy(&mut self, parts: &[IdPart], member_follows: bool) -> Result<Option<(u16, usize)>> {
        let Ok(dim) = self.model.dimension(&parts[0].name) else { return Ok(None) };
        let dim = dim.clone();
        if let Some(p1) = parts.get(1) {
            if let Some(h) = dim.hierarchy(&p1.name) {
                let hn = h.name().to_string();
                return Ok(Some((self.hier_index(&dim, &hn), 2)));
            }
        }
        // Control dimensions (`}ElementAttributes_X`, ...) have a single
        // hierarchy, so `[}Dim].[Member]` is unambiguous (common the reference server idiom).
        if member_follows && parts.len() > 1 && self.opts.strict_names && !dim.name().starts_with('}') {
            return Err(err(format!(
                "'{}' must be fully qualified as [{}].[<hierarchy>].[{}]",
                parts.iter().map(|p| format!("[{}]", p.name)).collect::<Vec<_>>().join("."),
                parts[0].name,
                parts.last().unwrap().name
            )));
        }
        let hn = dim
            .default_hierarchy()
            .or_else(|| dim.hierarchies().next())
            .map(|h| h.name().to_string())
            .ok_or_else(|| err(format!("dimension '{}' has no hierarchy", dim.name())))?;
        Ok(Some((self.hier_index(&dim, &hn), 1)))
    }

    /// The query's set of this name, worked out the first time it is asked
    /// for: once, where the query's slicer puts it (a set the slicer
    /// itself needs: before that), with the members the user may not see
    /// left out.
    fn query_set(&mut self, key: &NameKey) -> Result<Option<Arc<Vec<Tuple>>>> {
        if let Some(set) = self.sets.get(key) {
            return Ok(Some(set.clone()));
        }
        let Some(expr) = self.set_exprs.get(key).cloned() else { return Ok(None) };
        if self.making_sets.contains(key) {
            let through: Vec<&str> = self.making_sets.iter().map(|k| k.as_str()).collect();
            return Err(err(format!(
                "the set '{}' is defined by itself (through {})",
                key.as_str(),
                through.join(", ")
            )));
        }
        let ctx = match &self.set_context {
            Some(ctx) => ctx.clone(),
            None => self.default_context()?,
        };
        self.making_sets.push(key.clone());
        let made = crate::with_stack(|| self.eval_set(&expr, &ctx, None));
        self.making_sets.pop();
        let set = Arc::new(made?);
        NAMED_SETS_MADE.with(|n| n.set(n.get() + 1));
        self.sets.insert(key.clone(), set.clone());
        Ok(Some(set))
    }

    /// The set an expression names when it is one of the query's sets and
    /// nothing else (`[S]`, `{[S]}`), as it is held: for what only reads
    /// a set. A calculated member that counts a set, sums over it or takes
    /// an item of it is evaluated at every cell, and copied the set each
    /// time (0.3 ms a cell for a set of 20,000 tuples).
    fn shared_set(&mut self, e: &Expr, ctx: &[Mem]) -> Result<Option<Arc<Vec<Tuple>>>> {
        let parts = match e {
            Expr::Id(parts) => parts,
            Expr::Set(items) => match items.as_slice() {
                [Expr::Id(parts)] => parts,
                // (A set written out and kept: see `inline_set`.)
                _ => return self.inline_set(e, ctx, false),
            },
            _ => return self.inline_set(e, ctx, false),
        };
        if parts.len() != 1 {
            return self.inline_set(e, ctx, false);
        }
        let key = NameKey::new(&parts[0].name);
        if !self.sets.contains_key(&key) && !self.set_exprs.contains_key(&key) {
            return self.inline_set(e, ctx, false);
        }
        // (What the name would be taken for before a set of the query.)
        if self.members_by_id.contains_key(parts.as_slice()) || self.attribute_shorthand(parts, ctx, false)?.is_some() {
            return Ok(None);
        }
        self.query_set(&key)
    }

    /// A set argument for a function that only reads it: taken where it is
    /// held when it is one of the query's sets or a kept one (no copy of
    /// it, a vector per tuple, at every cell a calculated member is
    /// evaluated for), evaluated otherwise.
    fn set_to_read(&mut self, e: &Expr, ctx: &[Mem]) -> Result<SetRead> {
        Ok(match self.shared_set(e, ctx)? {
            Some(set) => SetRead::Shared(set),
            None => SetRead::Own(self.eval_set(e, ctx, None)?),
        })
    }

    fn resolve_id(&mut self, parts: &[IdPart], limit: Option<usize>) -> Result<V> {
        if parts.len() == 1 {
            let key = NameKey::new(&parts[0].name);
            if let Some(set) = self.query_set(&key)? {
                // (As much of it as is asked for: `HEAD` of a long set
                // copies its head.)
                let n = limit.map_or(set.len(), |l| l.min(set.len()));
                return Ok(V::Set(set[..n].to_vec()));
            }
        }
        match self.resolve_hierarchy(parts, true)? {
            Some((h, used)) if used == parts.len() => Ok(V::Hier(h)),
            Some((h, used)) => {
                let name = &parts.last().unwrap().name;
                // Level names: }HierarchyProperties names, or level000, level001, ...
                if let Some(n) = self.h(h).level_by_name(name) {
                    if self.find_member(h, name).is_none() {
                        return Ok(V::Level(h, n));
                    }
                }
                let _ = used;
                if self.find_member(h, name).is_none() {
                    // [Dim].[Hier].[Subset] stands for the subset's members.
                    if let Some(sub) = self.find_subset(h, name) {
                        return Ok(V::Set(self.subset_set(h, &sub, limit)?));
                    }
                }
                // (An element hidden from the user is no member where it is
                // named: left out of a set, as a set made by a function
                // leaves it out, and no cell in a tuple.)
                let found = self.find_member(h, name);
                if let Some(m) = found {
                    if self.secured && self.hidden(m) {
                        self.hidden_ids.insert(parts.to_vec());
                        return Ok(V::Member(None));
                    }
                }
                match found {
                    Some(m) => Ok(V::Member(Some(m))),
                    None if self.lenient_members => Ok(V::Member(None)),
                    // (Answered as a hidden element's name is: see
                    // `MdxOptions::conceal_unknown_members`.)
                    None if self.opts.conceal_unknown_members
                        && self.secured
                        && self.filter.restricts_dimension(self.hiers[h as usize].dim.name()) =>
                    {
                        self.hidden_ids.insert(parts.to_vec());
                        Ok(V::Member(None))
                    }
                    None => Err(Error::not_found("Element", name.to_string())),
                }
            }
            None => Err(no_object(&parts[0].name)),
        }
    }

    // ----- coercions -----

    fn to_set(&self, v: V) -> Result<Vec<Tuple>> {
        Ok(match v {
            V::Set(s) => s,
            V::Tuple(t) => vec![t],
            V::Member(Some(m)) => vec![vec![m]],
            V::Member(None) => {
                self.missing_member.set(true);
                vec![]
            }
            V::Empty => vec![],
            V::Hier(h) => self.dfs_members(h).into_iter().map(|m| vec![m]).collect(),
            other => return Err(err(format!("expected a set, got {other:?}"))),
        })
    }

    fn to_member(&self, v: V) -> Result<Option<Mem>> {
        match v {
            V::Member(m) => Ok(m),
            V::Tuple(t) if t.len() == 1 => Ok(Some(t[0])),
            V::Set(s) if s.len() == 1 && s[0].len() == 1 => Ok(Some(s[0][0])),
            V::Set(s) if s.is_empty() => Ok(None),
            other => Err(err(format!("expected a member, got {other:?}"))),
        }
    }

    fn to_tuple(&self, v: V) -> Result<Tuple> {
        match v {
            V::Member(Some(m)) => Ok(vec![m]),
            V::Tuple(t) => Ok(t),
            V::Set(s) if s.len() == 1 => Ok(s.into_iter().next().unwrap()),
            other => Err(err(format!("expected a tuple, got {other:?}"))),
        }
    }

    fn apply_tuple(&mut self, ctx: &[Mem], t: &[Mem]) -> Vec<Mem> {
        let mut c = ctx.to_vec();
        for m in t {
            let hi = &self.hiers[m.h as usize];
            if let Some(p) = hi.pos {
                // (Beside a member of another hierarchy of its dimension,
                // not in its place: see `Meet`.)
                c[p] = if self.must_meet(c[p], *m) { self.meet(c[p], *m) } else { self.placed(*m) };
            } else if let Some(s) = hi.slot {
                while c.len() <= s {
                    let h = self.extra_slots[c.len() - self.dims.len()];
                    let first = self.first_root(h).unwrap_or(Mem::el(h, 0));
                    c.push(first);
                }
                c[s] = *m;
            }
        }
        c
    }

    /// Scalar value of an evaluated expression in a context.
    fn scalar(&mut self, v: V, ctx: &[Mem]) -> Result<V> {
        match v {
            V::Member(Some(m)) => {
                let c = self.apply_tuple(ctx, &[m]);
                self.cell(&c)
            }
            V::Member(None) => Ok(V::Empty),
            V::Tuple(t) => {
                let c = self.apply_tuple(ctx, &t);
                self.cell(&c)
            }
            V::Set(s) if s.len() == 1 => {
                let c = self.apply_tuple(ctx, &s[0]);
                self.cell(&c)
            }
            v @ (V::Empty | V::Num(_) | V::Str(_) | V::Bool(_)) => Ok(v),
            // Who asks.
            V::Flag(f) if f == "USERNAME" => Ok(V::Str(self.filter.user().to_string())),
            V::Flag(f) => match self.bare_member(&f) {
                Some(m) => self.scalar(V::Member(Some(m)), ctx),
                None => Err(no_object(&f)),
            },
            other => Err(err(format!("expected a value, got {other:?}"))),
        }
    }

    /// A member named by its name alone, where names need not be qualified
    /// and one dimension of the cube has it.
    fn bare_member(&mut self, name: &str) -> Option<Mem> {
        if self.opts.strict_names {
            return None;
        }
        let mut found = None;
        for dim in self.dims.clone() {
            let hier = dim.default_hierarchy()?.name().to_string();
            let h = self.hier_index(&dim, &hier);
            if let Some(m) = self.find_member(h, name) {
                if found.replace(m).is_some() {
                    return None;
                }
            }
        }
        found
    }

    fn eval_scalar(&mut self, e: &Expr, ctx: &[Mem]) -> Result<V> {
        if let Expr::Id(parts) = e {
            // (A member found before is no attribute.)
            if let Some(m) = self.members_by_id.get(parts.as_slice()) {
                return self.scalar(V::Member(Some(*m)), ctx);
            }
            if let Some(v) = self.attribute_shorthand(parts, ctx, true)? {
                return Ok(v);
            }
        }
        // A tuple read for its value with a member that does not exist (the
        // previous member of a level's first): read as if that member were
        // left out, as the reference server does (its cell at the current
        // member there), not as no cell.
        if let Expr::Tuple(items) = e {
            let mut t = Vec::new();
            let mut missing = false;
            for i in items {
                match self.eval(i, ctx, None)? {
                    V::Member(None) => missing = true,
                    // (Nothing at all, or an empty set: no cell, as before.)
                    V::Empty => return Ok(V::Empty),
                    V::Set(s) if s.is_empty() => return Ok(V::Empty),
                    v => t.extend(self.to_tuple(v)?),
                }
            }
            if missing {
                let c = self.apply_tuple(ctx, &t);
                return self.cell(&c);
            }
            return self.scalar(V::Tuple(t), ctx);
        }
        let v = self.eval(e, ctx, None)?;
        self.scalar(v, ctx)
    }

    fn num(v: &V) -> f64 {
        match v {
            V::Num(n) => *n,
            V::Bool(b) => f64::from(u8::from(*b)),
            V::Str(s) => s.trim().parse().unwrap_or(0.0),
            _ => 0.0,
        }
    }

    fn text(v: &V) -> String {
        match v {
            V::Str(s) => s.clone(),
            V::Num(n) => crate::dimension::format_number(*n),
            V::Bool(b) => {
                if *b {
                    "True".into()
                } else {
                    "False".into()
                }
            }
            _ => String::new(),
        }
    }

    fn truthy(v: &V) -> bool {
        match v {
            V::Bool(b) => *b,
            V::Num(n) => *n != 0.0,
            V::Str(s) => !s.is_empty(),
            _ => false,
        }
    }

    fn is_empty(v: &V) -> bool {
        matches!(v, V::Empty) || matches!(v, V::Str(s) if s.is_empty())
    }

    /// Whether a cell keeps its tuple under NON EMPTY: it holds a value (a
    /// number that is not zero, a string that is not empty), stored or
    /// calculated. A string a rule gives counts like a number a rule
    /// gives: there are no feeders to tell the one from the other. (It did
    /// not, while `NonEmpty`, `Filter` and a process's view extract counted
    /// it; the reference server counts it where it is fed, and everywhere
    /// in a cube without feeders.)
    /// (A cell the user may not read counts by the value it holds, as on
    /// the reference server: its row stays, its cells shown empty.)
    fn counts_as_non_empty(&mut self, coords: &[Mem]) -> Result<bool> {
        Ok(!Self::is_empty(&self.cell_unmasked(coords)?))
    }

    /// `Aggregate(set)` as one cell: the cell at a total of the set's
    /// members, worked out the way a consolidated cell is (the cube's rules
    /// apply to it; see `rules::read_total`), not the sum of the members'
    /// cells. A ratio rule gives the ratio of the totals, where the sum
    /// adds the members' ratios up. The other members of the cell that are
    /// such aggregates themselves stand as totals in the same cell (two
    /// rollups crossing are one cell). `None`: the set is summed, tuple by
    /// tuple. That is so for a set with calculated members, for tuples
    /// that are not every combination of their members (the reference
    /// server reads the first as the calculated member alone and the
    /// second as empty), beside a calculated member that is no aggregate,
    /// for a hierarchy outside the cube, and where cells may be hidden
    /// from the user (each cell is then read as the user may read it).
    fn aggregate_cell(&mut self, set: &[Tuple], ctx: &[Mem]) -> Result<Option<V>> {
        let Some(cube) = self.cube else { return Ok(None) };
        let n = self.dims.len();
        if self.masks || self.collecting.is_some() || self.elsewhere.is_some() || ctx.len() < n {
            return Ok(None);
        }
        let mut at: Vec<Option<Vec<ElementId>>> = vec![None; n];
        if !self.totals_of(set, &mut at) {
            return Ok(None);
        }
        for p in 0..n {
            let MId::Calc(c) = ctx[p].id else { continue };
            if at[p].is_some() {
                continue;
            }
            // (Members of several hierarchies: the leaves under them all.)
            if let Some(meet) = self.calcs[c as usize].meet.clone() {
                match &meet.set {
                    Some(set) if !set.is_empty() && self.totals_of(set, &mut at) && at[p].is_some() => continue,
                    _ => return Ok(None),
                }
            }
            let expr = self.calcs[c as usize].expr.clone();
            let Expr::Call { name, args } = &*expr else { return Ok(None) };
            if !name.eq_ignore_ascii_case("aggregate") || args.len() != 1 {
                return Ok(None);
            }
            let other = self.eval_set(&args[0], ctx, None)?;
            if !self.totals_of(&other, &mut at) || at[p].is_none() {
                return Ok(None);
            }
        }
        let mut ids = Vec::with_capacity(n);
        let mut totals: Vec<Option<Arc<[ElementId]>>> = Vec::with_capacity(n);
        for (m, members) in ctx[..n].iter().zip(at) {
            match (members, m.id) {
                // One member: the member itself.
                (Some(members), _) if members.len() == 1 => {
                    ids.push(members[0]);
                    totals.push(None);
                }
                (Some(members), _) => {
                    ids.push(members[0]);
                    totals.push(Some(members.into()));
                }
                (None, MId::Element(e)) => {
                    ids.push(e);
                    totals.push(None);
                }
                (None, MId::Calc(_)) => return Ok(None),
            }
        }
        let value = match self.source {
            Some(s) => s.read_total(self.model, cube, &ids, &totals)?,
            None => Some(crate::rules::read_total(self.model, cube, &ids, &totals)?),
        };
        Ok(value.map(|v| match v {
            CellValue::Number(0.0) => V::Empty,
            CellValue::Number(n) => V::Num(n),
            CellValue::String(s) => V::Str(s),
        }))
    }

    /// The members of a set per cube position, for `aggregate_cell`: the
    /// set's tuples must be elements of the same cube hierarchies, of
    /// positions not taken in `at`, and every combination of their members
    /// (each counted once).
    fn totals_of(&self, set: &[Tuple], at: &mut [Option<Vec<ElementId>>]) -> bool {
        let Some(first) = set.first() else { return false };
        let mut positions = Vec::with_capacity(first.len());
        for m in first {
            match self.hiers[m.h as usize].pos {
                Some(p) if p < at.len() && at[p].is_none() && !positions.contains(&p) => positions.push(p),
                _ => return false,
            }
        }
        let mut members: Vec<Vec<ElementId>> = vec![Vec::new(); positions.len()];
        let mut seen: Vec<rustc_hash::FxHashSet<ElementId>> = vec![Default::default(); positions.len()];
        let mut tuples: rustc_hash::FxHashSet<Vec<ElementId>> = Default::default();
        for t in set {
            if t.len() != first.len() {
                return false;
            }
            let mut key = Vec::with_capacity(t.len());
            for (i, m) in t.iter().enumerate() {
                let MId::Element(e) = m.id else { return false };
                if m.h != first[i].h {
                    return false;
                }
                if seen[i].insert(e) {
                    members[i].push(e);
                }
                key.push(e);
            }
            tuples.insert(key);
        }
        let all = members.iter().try_fold(1usize, |n, m| n.checked_mul(m.len()));
        if all != Some(tuples.len()) {
            return false;
        }
        for (p, m) in positions.into_iter().zip(members) {
            at[p] = Some(m);
        }
        true
    }

    // ----- cells -----

    /// A cell's value as an expression of the query reads it: a cell the
    /// user may not read (cell security) is empty. (It was read as it is:
    /// a filter on a hidden cell's value, a `TopCount` by it or a
    /// calculated member over it told the user what the cell holds. The
    /// reference server reads such a cell as empty.)
    fn cell(&mut self, coords: &[Mem]) -> Result<V> {
        let v = self.cell_unmasked(coords)?;
        if self.masks && !matches!(v, V::Empty) {
            let coords = &coords[..self.dims.len().min(coords.len())];
            let ids: Option<Vec<ElementId>> = coords
                .iter()
                .map(|m| match m.id {
                    MId::Element(e) => Some(e),
                    MId::Calc(_) => None,
                })
                .collect();
            if let (Some(ids), Some(cube)) = (ids, self.cube) {
                if self.filter.cell_hidden(cube, &ids) {
                    return Ok(V::Empty);
                }
            }
        }
        Ok(v)
    }

    /// Of two calculated members a cell names (`a` of the earlier dimension
    /// of the cube), the one worked out last, outermost: that of the higher
    /// solve order; between equal solve orders, the earlier dimension's, as
    /// the reference server does (whichever is defined later, and whichever
    /// axis either is on).
    pub(super) fn outer_calc(&self, a: u32, b: u32) -> u32 {
        if self.calcs[b as usize].solve_order > self.calcs[a as usize].solve_order {
            b
        } else {
            a
        }
    }

    /// A cell's value as it is, whoever asks (see `cell`): for what the
    /// query's grid shows (the server blanks what the user may not read)
    /// and for which tuples zero suppression keeps.
    fn cell_unmasked(&mut self, coords: &[Mem]) -> Result<V> {
        let coords = &coords[..self.dims.len().min(coords.len())];
        if self.elsewhere.is_some() {
            return self.cell_elsewhere(coords);
        }
        if let Some(v) = self.cache.get(coords) {
            return Ok(v.clone());
        }
        let calc = coords
            .iter()
            .filter_map(|m| match m.id {
                MId::Calc(c) => Some(c),
                _ => None,
            })
            .reduce(|a, b| self.outer_calc(a, b));
        let v = match calc {
            Some(c) => {
                let Some(mark) = self.entered(c, coords) else {
                    return Ok(V::Str(RECURSION.into()));
                };
                self.depth += 1;
                if self.depth > CALC_DEPTH {
                    self.depth -= 1;
                    self.evaluating.truncate(mark);
                    return Err(err(format!(
                        "calculated member '{}' is worked out more than {CALC_DEPTH} members deep",
                        self.calcs[c as usize].name
                    )));
                }
                let r = self.calc_value(c, coords);
                self.depth -= 1;
                self.evaluating.truncate(mark);
                // Like stored cells, a calculated zero is an empty cell (the reference server).
                match r? {
                    V::Num(0.0) => V::Empty,
                    v => v,
                }
            }
            None => {
                let ids: Vec<ElementId> = coords
                    .iter()
                    .map(|m| match m.id {
                        MId::Element(e) => e,
                        MId::Calc(_) => unreachable!(),
                    })
                    .collect();
                let cube = self.cube.ok_or_else(|| err("cell values are not available in a set expression"))?;
                if let Some(wanted) = self.collecting.as_mut() {
                    if !self.prefetched.contains_key(&ids) {
                        wanted.own.push(ids);
                        return Ok(V::Empty);
                    }
                }
                match self.read_raw(cube, &ids)? {
                    CellValue::Number(0.0) => V::Empty,
                    CellValue::Number(n) => V::Num(n),
                    CellValue::String(s) => V::Str(s),
                }
            }
        };
        if self.collecting.is_none() && self.cache.len() < CELL_MEMO {
            self.cache.insert(coords.into(), v.clone());
        }
        Ok(v)
    }

    // ----- expression evaluation -----

    fn eval_set(&mut self, e: &Expr, ctx: &[Mem], limit: Option<usize>) -> Result<Vec<Tuple>> {
        // (All of a set is kept: one asked for up to a limit is evaluated
        // up to it, as before.)
        if limit.is_none() {
            if let Some(set) = self.inline_set(e, ctx, true)? {
                return Ok(set.to_vec());
            }
        }
        self.eval_set_anew(e, ctx, limit)
    }

    /// The set written out as `e`, when it is kept: a set that is the same
    /// wherever in the query it is evaluated is kept from its second
    /// evaluation on, by what it is written as, and every later one takes
    /// it from there. (A set written inside a condition or a calculated
    /// member is evaluated at every tuple or cell: `FILTER(s,
    /// {...}.Item(0).Item(0) = x.CurrentMember)` made its set anew for
    /// every tuple of `s`.) A set is the same everywhere when it is made
    /// of members named outright, the query's own sets, hierarchies and
    /// levels, through functions and methods that make sets and members
    /// from their arguments alone; anything that reads the current member
    /// or a cell is evaluated every time. A set evaluated once (an axis)
    /// is not kept: nothing would read it. `visit`: this is an evaluation
    /// of the set (otherwise only a set kept already is given).
    fn inline_set(&mut self, e: &Expr, ctx: &[Mem], visit: bool) -> Result<Option<Arc<Vec<Tuple>>>> {
        if !matches!(e, Expr::Set(_) | Expr::Call { .. } | Expr::Method { .. } | Expr::Range(..)) {
            return Ok(None);
        }
        let mut h = rustc_hash::FxHasher::default();
        if !hash_expr(e, &mut h) {
            return Ok(None);
        }
        let key = std::hash::Hasher::finish(&h);
        let known = self
            .inline_sets
            .get(&key)
            .and_then(|same| same.iter().find(|(written, _)| written == e))
            .map(|(_, known)| known.clone());
        let put = |me: &mut Self, state: InlineSet| {
            let same = me.inline_sets.entry(key).or_default();
            match same.iter_mut().find(|(written, _)| written == e) {
                Some(entry) => entry.1 = state,
                None => same.push((e.clone(), state)),
            }
        };
        Ok(match known {
            Some(InlineSet::Kept(set)) => Some(set),
            Some(InlineSet::Varies) => None,
            Some(InlineSet::Seen) if visit => {
                if self.same_everywhere(e)? {
                    let set = Arc::new(self.eval_set_anew(e, ctx, None)?);
                    INLINE_SETS_KEPT.with(|n| n.set(n.get() + 1));
                    put(self, InlineSet::Kept(set.clone()));
                    Some(set)
                } else {
                    put(self, InlineSet::Varies);
                    None
                }
            }
            None if visit => {
                put(self, InlineSet::Seen);
                None
            }
            _ => None,
        })
    }

    /// Whether an expression gives the same members, levels or set
    /// wherever in the query it is evaluated (see [`Self::inline_set`]).
    /// Asked once the expression has been evaluated, so that the members
    /// it names are known as members.
    fn same_everywhere(&mut self, e: &Expr) -> Result<bool> {
        Ok(match e {
            Expr::Number(_) | Expr::Str(_) => true,
            Expr::Id(parts) => {
                if self.members_by_id.contains_key(parts.as_slice()) || self.hidden_ids.contains(parts.as_slice()) {
                    return Ok(true);
                }
                if parts.len() == 1 {
                    let key = NameKey::new(&parts[0].name);
                    // One of the query's sets, or a word such as ASC or SELF.
                    if self.sets.contains_key(&key) || self.set_exprs.contains_key(&key) {
                        return Ok(true);
                    }
                    if !parts[0].bracketed() && self.model.dimension(&parts[0].name).is_err() {
                        return Ok(true);
                    }
                }
                // A hierarchy by its whole name (not a name that is read
                // as an attribute of the current member first).
                let attribute = (2..=3).contains(&parts.len())
                    && self
                        .model
                        .dimension(&parts[0].name)
                        .is_ok_and(|d| d.attribute(&parts[parts.len() - 1].name).is_some());
                !attribute && matches!(self.resolve_hierarchy(parts, true)?, Some((_, used)) if used == parts.len())
            }
            Expr::Tuple(items) | Expr::Set(items) => {
                for i in items {
                    if !self.same_everywhere(i)? {
                        return Ok(false);
                    }
                }
                true
            }
            Expr::Range(a, b) => self.same_everywhere(a)? && self.same_everywhere(b)?,
            Expr::Call { name, args } => {
                if !SET_FUNCTIONS_OF_THEIR_ARGUMENTS.contains(&name.to_ascii_lowercase().as_str()) {
                    return Ok(false);
                }
                for a in args {
                    if !self.same_everywhere(a)? {
                        return Ok(false);
                    }
                }
                true
            }
            Expr::Method { target, name, args } => {
                if !METHODS_OF_THEIR_TARGET.contains(&name.to_ascii_lowercase().as_str())
                    || !self.same_everywhere(target)?
                {
                    return Ok(false);
                }
                for a in args.iter().flatten() {
                    if !self.same_everywhere(a)? {
                        return Ok(false);
                    }
                }
                true
            }
            _ => false,
        })
    }

    fn eval_set_anew(&mut self, e: &Expr, ctx: &[Mem], limit: Option<usize>) -> Result<Vec<Tuple>> {
        let v = self.eval(e, ctx, limit)?;
        let s = self.to_set(v)?;
        Ok(self.secure(s, limit))
    }

    fn eval(&mut self, e: &Expr, ctx: &[Mem], limit: Option<usize>) -> Result<V> {
        let v = self.eval_any(e, ctx, limit)?;
        // (What a function or a method reaches: see `hidden`.)
        if self.secured && matches!(e, Expr::Method { .. } | Expr::Call { .. }) {
            return Ok(self.shown_value(v));
        }
        Ok(v)
    }

    fn eval_any(&mut self, e: &Expr, ctx: &[Mem], limit: Option<usize>) -> Result<V> {
        Ok(match e {
            Expr::Number(n) => V::Num(*n),
            Expr::Str(s) => V::Str(s.clone()),
            Expr::Null => V::Empty,
            Expr::Id(parts) => {
                if let Some(m) = self.members_by_id.get(parts.as_slice()) {
                    return Ok(V::Member(Some(*m)));
                }
                if self.secured && self.hidden_ids.contains(parts.as_slice()) {
                    return Ok(V::Member(None));
                }
                // Bare flag words used as function arguments (ASC, SELF, ...).
                if parts.len() == 1
                    && !parts[0].bracketed()
                    && self.model.dimension(&parts[0].name).is_err()
                    && !self.sets.contains_key(&NameKey::new(&parts[0].name))
                    && !self.set_exprs.contains_key(&NameKey::new(&parts[0].name))
                {
                    return Ok(V::Flag(parts[0].name.to_ascii_uppercase()));
                }
                if let Some(v) = self.attribute_shorthand(parts, ctx, false)? {
                    return Ok(v);
                }
                let v = self.resolve_id(parts, limit)?;
                if let V::Member(Some(m)) = &v {
                    self.members_by_id.insert(parts.clone(), *m);
                }
                v
            }
            Expr::CubeTuple { cube, items } => match &cube.database {
                None => self.cube_tuple(&cube.cube, items, ctx)?,
                Some(d) => self.foreign_cube_tuple(d, &cube.cube, items, ctx)?,
            },
            Expr::Tuple(items) => {
                let mut t = Vec::new();
                for i in items {
                    let v = self.eval(i, ctx, None)?;
                    // A member that does not exist (before the first, the
                    // first of an empty set): no tuple, so nothing in a
                    // set and no value.
                    if matches!(&v, V::Member(None) | V::Empty) || matches!(&v, V::Set(s) if s.is_empty()) {
                        return Ok(V::Member(None));
                    }
                    t.extend(self.to_tuple(v)?);
                }
                V::Tuple(t)
            }
            Expr::Set(items) => {
                let mut out: Vec<Tuple> = Vec::new();
                for i in items {
                    let remaining = limit.map(|l| l.saturating_sub(out.len()));
                    if remaining == Some(0) {
                        break;
                    }
                    let s = self.eval_set(i, ctx, remaining)?;
                    out.extend(s);
                }
                V::Set(self.secure(out, limit))
            }
            Expr::Range(a, b) => {
                let a = self.eval(a, ctx, None)?;
                let b = self.eval(b, ctx, None)?;
                let (Some(a), Some(b)) = (self.to_member(a)?, self.to_member(b)?) else { return Ok(V::Set(vec![])) };
                let level = self.level(a.h, self.mdepth(a));
                // (Both of the first one's hierarchy and level, or nothing.)
                if a.h != b.h || self.mdepth(a) != self.mdepth(b) {
                    return Err(Error::invalid(
                        "MDX runtime error: Member range operator (:) :Members not of same level (rte 180)",
                    ));
                }
                let (ia, ib) = (self.place_in_level(&level, a), self.place_in_level(&level, b));
                let set = match (ia, ib) {
                    (Some(x), Some(y)) => {
                        let (lo, hi) = if x <= y { (x, y) } else { (y, x) };
                        level.members[lo..=hi].iter().map(|m| vec![*m]).collect()
                    }
                    _ => vec![],
                };
                V::Set(self.secure(set, limit))
            }
            Expr::Unary { op: UnOp::Neg, expr } => match self.eval_scalar(expr, ctx)? {
                V::Empty => V::Empty,
                v => V::Num(-Self::num(&v)),
            },
            Expr::Unary { op: UnOp::Not, expr } => V::Bool(!Self::truthy(&self.eval_scalar(expr, ctx)?)),
            // (Operators and methods in a row are as deep as the row is long.)
            Expr::Binary { op, left, right } => crate::with_stack(|| self.binary(*op, left, right, ctx, limit))?,
            Expr::Case { operand, whens, otherwise } => {
                let subject = match operand {
                    Some(o) => Some(self.eval_scalar(o, ctx)?),
                    None => None,
                };
                for (w, t) in whens {
                    let hit = match &subject {
                        Some(s) => {
                            let wv = self.eval_scalar(w, ctx)?;
                            compare(s, &wv, !self.model.mdx_ignores_case) == Some(std::cmp::Ordering::Equal)
                        }
                        None => Self::truthy(&self.eval_scalar(w, ctx)?),
                    };
                    if hit {
                        return self.eval(t, ctx, limit);
                    }
                }
                match otherwise {
                    Some(o) => self.eval(o, ctx, limit)?,
                    None => V::Empty,
                }
            }
            Expr::Is { expr, what } => {
                if matches!(**what, Expr::Null) {
                    let v = self.eval(expr, ctx, None)?;
                    return Ok(V::Bool(match v {
                        V::Member(m) => m.is_none(),
                        other => matches!(self.scalar(other, ctx)?, V::Empty),
                    }));
                }
                if matches!(&**what, Expr::Id(p) if p.len() == 1 && p[0].name.eq_ignore_ascii_case("EMPTY")) {
                    let v = self.eval_scalar(expr, ctx)?;
                    return Ok(V::Bool(Self::is_empty(&v)));
                }
                let a = self.eval(expr, ctx, None)?;
                let b = self.eval(what, ctx, None)?;
                // (Levels and hierarchies are compared too.)
                match (&a, &b) {
                    (V::Level(h, d), V::Level(k, e)) => return Ok(V::Bool((h, d) == (k, e))),
                    (V::Hier(h), V::Hier(k)) => return Ok(V::Bool(h == k)),
                    _ => {}
                }
                V::Bool(self.to_member(a)? == self.to_member(b)?)
            }
            Expr::Method { target, name, args } => {
                crate::with_stack(|| self.method(target, name, args.as_deref(), ctx, limit))?
            }
            // (As deep as calls are nested: a ladder of conditions.)
            Expr::Call { name, args } => crate::with_stack(|| self.call(name, args, ctx, limit))?,
        })
    }

    /// How many tuples of `e` to ask for first when `limit` of them are
    /// wanted after some are dropped (by a filter, a difference, doubles
    /// taken out): four times as many, and four times that each time it
    /// was not enough (see `pull_more`). `None`: all of it, as when
    /// nothing is limited, when `e` would be made whole anyway, and where
    /// elements are hidden from the user (those go after the limit counts).
    fn pull_first(&self, e: &Expr, limit: Option<usize>) -> Option<usize> {
        limit
            .filter(|_| !self.secured && !self.opts.cell_by_cell && stops_early(e))
            .map(|l| l.saturating_mul(4).max(64))
    }

    /// After `asked` tuples of a set gave `got` and `out` of them were
    /// left: whether more must be asked for (`Some`: how many, or all).
    fn pull_more(asked: Option<usize>, got: usize, out: usize, limit: Option<usize>) -> Option<Option<usize>> {
        match (asked, limit) {
            (Some(k), Some(l)) if out < l && got >= k => Some(k.checked_mul(4).filter(|k| *k <= 1 << 22)),
            _ => None,
        }
    }

    /// The union of sets, or its first `limit` tuples: the later sets are
    /// not made once the earlier ones give enough, and each is asked for
    /// as much as is needed.
    fn union_of(&mut self, parts: &[&Expr], all: bool, ctx: &[Mem], limit: Option<usize>) -> Result<Vec<Tuple>> {
        let mut out: Vec<Tuple> = Vec::new();
        for e in parts {
            if limit.is_some_and(|l| out.len() >= l) {
                break;
            }
            let mut ask = self.pull_first(e, limit);
            let before = out.len();
            loop {
                let s = self.eval_set(e, ctx, ask)?;
                let got = s.len();
                // (Asked again, the set begins as it did: with ALL what
                // it gave before is put back.)
                out.truncate(if all { before } else { out.len() });
                out = union(out, s, all, true);
                match Self::pull_more(ask, got, out.len(), limit) {
                    Some(more) => ask = more,
                    None => break,
                }
            }
        }
        Ok(out)
    }

    /// The count of a set made here, compared with a number written out
    /// (`Count(Filter(...)) > 0`, `{...}.Count = 0`): the set is made as
    /// far as one tuple past the number, which compares with it as the
    /// whole count does. `None` for anything else, and for a set that is
    /// held or kept (its count is its length).
    fn count_against(&mut self, e: &Expr, number: &Expr, ctx: &[Mem]) -> Result<Option<V>> {
        let Expr::Number(n) = number else { return Ok(None) };
        if !(*n >= 0.0 && *n < 1.0e9) || self.opts.cell_by_cell {
            return Ok(None);
        }
        use crate::mdx::func::Func;
        let set = match e {
            Expr::Call { name, args } if name.func() == Some(Func::Count) && args.len() == 1 => &args[0],
            Expr::Method { target, name, args }
                if name.eq_ignore_ascii_case("count") && args.as_ref().is_none_or(|a| a.is_empty()) =>
            {
                let made = match &**target {
                    Expr::Set(_) => true,
                    Expr::Call { name, .. } => matches!(
                        name.func(),
                        Some(
                            Func::Filter
                                | Func::Except
                                | Func::Intersect
                                | Func::Crossjoin
                                | Func::Generate
                                | Func::Nonempty
                                | Func::Union
                                | Func::Head
                                | Func::Subset
                        )
                    ),
                    _ => false,
                };
                if !made {
                    return Ok(None);
                }
                &**target
            }
            _ => return Ok(None),
        };
        if self.shared_set(set, ctx)?.is_some() {
            return Ok(None);
        }
        if let Some(kept) = self.inline_set(set, ctx, true)? {
            return Ok(Some(V::Num(kept.len() as f64)));
        }
        Ok(Some(V::Num(self.eval_set_anew(set, ctx, Some(*n as usize + 1))?.len() as f64)))
    }

    fn binary(&mut self, op: BinOp, left: &Expr, right: &Expr, ctx: &[Mem], limit: Option<usize>) -> Result<V> {
        // Set operators.
        if matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul) {
            // (The first tuples of a product are of the first of each set.)
            let each = if op == BinOp::Mul { limit } else { None };
            // A sum or difference of sets of which the first tuples are
            // wanted, the first written as a set: made as far as needed.
            if op != BinOp::Mul
                && limit.is_some()
                && !self.secured
                && (matches!(left, Expr::Set(_)) || self.shared_set(left, ctx)?.is_some())
            {
                if op == BinOp::Add {
                    let out = self.union_of(&[left, right], false, ctx, limit)?;
                    return Ok(V::Set(self.secure(out, limit)));
                }
                // (A set of the query's is read where it is held.)
                let shared = self.shared_set(left, ctx)?;
                let mut ask = if shared.is_some() { None } else { self.pull_first(left, limit) };
                let mut a = match shared {
                    Some(set) => SetRead::Shared(set),
                    None => SetRead::Own(self.eval_set(left, ctx, ask)?),
                };
                let b: std::collections::HashSet<Tuple> = self.eval_set(right, ctx, None)?.into_iter().collect();
                loop {
                    let got = a.len();
                    let wanted = limit.unwrap_or(usize::MAX);
                    let out: Vec<Tuple> = a.iter().filter(|t| !b.contains(*t)).take(wanted).cloned().collect();
                    match Self::pull_more(ask, got, out.len(), limit) {
                        Some(more) => {
                            ask = more;
                            a = SetRead::Own(self.eval_set(left, ctx, ask)?);
                        }
                        None => return Ok(V::Set(self.secure(out, limit))),
                    }
                }
            }
            let l = self.eval(left, ctx, each)?;
            if matches!(l, V::Set(_)) {
                let r = self.eval(right, ctx, each)?;
                let (a, b) = (self.to_set(l)?, self.to_set(r)?);
                let s = match op {
                    BinOp::Add => union(a, b, false, true),
                    BinOp::Sub => {
                        // (As `Except`: the second set looked up, not searched.)
                        let b: std::collections::HashSet<Tuple> = b.into_iter().collect();
                        a.into_iter().filter(|t| !b.contains(t)).collect()
                    }
                    _ => crossjoin(&a, &b, limit)?,
                };
                return Ok(V::Set(self.secure(s, limit)));
            }
            let lv = self.scalar(l, ctx)?;
            let rv = self.eval_scalar(right, ctx)?;
            return Ok(arith(op, &lv, &rv));
        }
        match op {
            BinOp::And => {
                Ok(V::Bool(Self::truthy(&self.eval_scalar(left, ctx)?) && Self::truthy(&self.eval_scalar(right, ctx)?)))
            }
            BinOp::Or => {
                Ok(V::Bool(Self::truthy(&self.eval_scalar(left, ctx)?) || Self::truthy(&self.eval_scalar(right, ctx)?)))
            }
            BinOp::Xor => {
                Ok(V::Bool(Self::truthy(&self.eval_scalar(left, ctx)?) ^ Self::truthy(&self.eval_scalar(right, ctx)?)))
            }
            BinOp::Div | BinOp::Pow => {
                let (l, r) = (self.eval_scalar(left, ctx)?, self.eval_scalar(right, ctx)?);
                Ok(arith(op, &l, &r))
            }
            BinOp::Concat => {
                let (l, r) = (self.eval_scalar(left, ctx)?, self.eval_scalar(right, ctx)?);
                Ok(V::Str(Self::text(&l) + &Self::text(&r)))
            }
            _ => {
                let (l, r) = match (self.count_against(left, right, ctx)?, self.count_against(right, left, ctx)?) {
                    (Some(l), _) => (l, self.eval_scalar(right, ctx)?),
                    (None, Some(r)) => (self.eval_scalar(left, ctx)?, r),
                    (None, None) => (self.eval_scalar(left, ctx)?, self.eval_scalar(right, ctx)?),
                };
                // The reference server: a number never compares with a string (every operator
                // yields false), e.g. a numeric cell `<> ''`.
                if matches!((&l, &r), (V::Num(_), V::Str(_)) | (V::Str(_), V::Num(_))) {
                    return Ok(V::Bool(false));
                }
                let o = compare(&l, &r, !self.model.mdx_ignores_case);
                use std::cmp::Ordering::*;
                Ok(V::Bool(match op {
                    BinOp::Eq => o == Some(Equal),
                    BinOp::Ne => o != Some(Equal),
                    BinOp::Lt => o == Some(Less),
                    BinOp::Le => matches!(o, Some(Less | Equal)),
                    BinOp::Gt => o == Some(Greater),
                    BinOp::Ge => matches!(o, Some(Greater | Equal)),
                    _ => unreachable!(),
                }))
            }
        }
    }

    // ----- member navigation -----
}

mod functions;
mod grid;
mod navigate;
mod query;

fn esc(s: &str) -> String {
    s.replace(']', "]]")
}

/// Appends a name with its closing brackets doubled (as `esc` gives it).
fn push_esc(out: &mut String, s: &str) {
    if !s.contains(']') {
        return out.push_str(s);
    }
    for c in s.chars() {
        if c == ']' {
            out.push(']');
        }
        out.push(c);
    }
}

fn describe(v: &V) -> &'static str {
    match v {
        V::Member(_) => "a member",
        V::Tuple(_) => "a tuple",
        V::Set(_) => "a set",
        V::Hier(_) => "a hierarchy",
        V::Level(..) => "a level",
        _ => "a value",
    }
}

/// The order of two values. `exact`: texts are told apart by case (what the
/// comparison operators do unless `Engine.MdxCaseSensitive` is off); a sort
/// passes `false`.
fn compare(a: &V, b: &V, exact: bool) -> Option<std::cmp::Ordering> {
    let order = |a: &str, b: &str| if exact { a.cmp(b) } else { text_order(a, b) };
    match (a, b) {
        (V::Str(a), V::Str(b)) => Some(order(a, b)),
        (V::Str(_), _) | (_, V::Str(_)) => Some(order(&Evaluator::text(a), &Evaluator::text(b))),
        _ => Evaluator::num(a).partial_cmp(&Evaluator::num(b)),
    }
}

/// A name that stands for nothing.
fn no_object(name: &str) -> Error {
    Error::invalid(format!("\"{name}\" : object not found (rte 77)"))
}

/// What a calculated cell shows of an error in working it out (`None`: an
/// error of the query's, or of the server's).
fn cell_error(e: &Error) -> Option<String> {
    let Error::Invalid(text) = e else { return None };
    if let Some(of) = text.strip_prefix("MDX runtime error: ") {
        let function = of.split(':').next().unwrap_or("");
        return match function {
            "STRTOMEMBER" | "STRTOSET" | "STRTOTUPLE" => {
                Some(format!("{function}: Error in value expression: \"\"  (rte 340)"))
            }
            // (A cube the user may not read is the query's error.)
            "LOOKUPCUBE" if of.contains("ObjectSecurity") => None,
            "LOOKUPCUBE" => Some("LOOKUPCUBE: Cannot resolve cube context (rte 362)".into()),
            _ => None,
        };
    }
    (text.contains("(rte ")).then(|| text.clone())
}

/// The order of two texts in a sort, and in a comparison without
/// `Engine.MdxCaseSensitive`: without regard to case (as upper case),
/// spaces counted, as on the reference server. (Rules and processes
/// leave spaces out: `scalar::text_order`.)
fn text_order(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        return a.bytes().map(|c| c.to_ascii_uppercase()).cmp(b.bytes().map(|c| c.to_ascii_uppercase()));
    }
    a.chars().map(crate::scalar::upper).cmp(b.chars().map(crate::scalar::upper))
}

mod block;
use block::*;

/// A tuple as the set operators compare it: by its elements, whichever
/// parent each was reached through. (`Union`, `Except`, `Intersect` and `+`
/// take an element under two parents for one member, as the reference
/// server does: the first occurrence met is kept. `Distinct` and a set
/// written out keep every occurrence.)
/// (Compared in place, nothing made: an `Except` of a set of 20,000 at each
/// of 1,000 cells took 15% longer with a tuple made for each comparison.)
#[derive(Clone, Copy)]
pub(super) struct ByElement<'a>(pub(super) &'a [Mem]);

impl PartialEq for ByElement<'_> {
    fn eq(&self, o: &Self) -> bool {
        self.0.len() == o.0.len() && self.0.iter().zip(o.0).all(|(a, b)| a.same_element(b))
    }
}

impl Eq for ByElement<'_> {}

impl std::hash::Hash for ByElement<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_usize(self.0.len());
        for m in self.0 {
            m.h.hash(state);
            m.id.hash(state);
        }
    }
}

/// The tuples of `a` then those of `b` not met before: with `elements`,
/// compared by element (`ByElement`), otherwise occurrence by occurrence.
fn union(mut a: Vec<Tuple>, b: Vec<Tuple>, all: bool, elements: bool) -> Vec<Tuple> {
    if all {
        a.extend(b);
        return a;
    }
    // (The tuples are looked up where they lie: a copy of each was made
    // for the set of those seen.)
    let first: Vec<bool> = if elements {
        let mut seen: std::collections::HashSet<ByElement<'_>> =
            std::collections::HashSet::with_capacity(a.len() + b.len());
        a.iter().chain(&b).map(|t| seen.insert(ByElement(t))).collect()
    } else {
        let mut seen: std::collections::HashSet<&Tuple> = std::collections::HashSet::with_capacity(a.len() + b.len());
        a.iter().chain(&b).map(|t| seen.insert(t)).collect()
    };
    let mut first = first.into_iter();
    a.extend(b);
    a.retain(|_| first.next().unwrap_or(true));
    a
}

/// Largest set (or cellset) a query may materialize. Like the reference server's temporary
/// pool, exceeding it fails the query instead of exhausting memory.
pub const MAX_SET_TUPLES: usize = 20_000_000;

fn check_size(a: usize, b: usize) -> Result<usize> {
    a.checked_mul(b)
        .filter(|n| *n <= MAX_SET_TUPLES)
        .ok_or_else(|| Error::MemoryLimit(format!("a set of more than {MAX_SET_TUPLES} tuples")))
}

/// The product of two sets, or its first `limit` tuples.
fn crossjoin(a: &[Tuple], b: &[Tuple], limit: Option<usize>) -> Result<Vec<Tuple>> {
    let size = match limit {
        Some(l) => a.len().saturating_mul(b.len()).min(l),
        None => check_size(a.len(), b.len())?,
    };
    let width = a.first().map_or(0, Vec::len) + b.first().map_or(0, Vec::len);
    memory::queries().check(memory::tuples(size, width))?;
    let mut out = Vec::with_capacity(size);
    for x in a {
        if out.len() >= size {
            break;
        }
        for y in &b[..b.len().min(size - out.len())] {
            // (One block per tuple: a copy of `x` grew to take `y`.)
            let mut t = Vec::with_capacity(x.len() + y.len());
            t.extend_from_slice(x);
            t.extend_from_slice(y);
            out.push(t);
        }
    }
    Ok(out)
}

/// Whether an expression reads no cell, with the one hierarchy whose
/// current member it reads (`Some(None)`: none). `None` when it may read
/// a cell, or reads the current members of several hierarchies. Decided on
/// the safe side, by the shape of the expression alone: literals, logic,
/// comparisons, arithmetic and some text functions over the name, unique
/// name, caption or a property of `<hierarchy>.CurrentMember` (or of its
/// parents). A member, tuple or anything else in a value context may read
/// a cell. (Judged wrongly, cells are read one by one; results are the
/// same.)
fn member_condition(e: &Expr) -> Option<Option<&[IdPart]>> {
    fn both<'e>(a: Option<&'e [IdPart]>, b: Option<&'e [IdPart]>) -> Option<Option<&'e [IdPart]>> {
        match (a, b) {
            (Some(x), Some(y)) => {
                let same =
                    x.len() == y.len() && x.iter().zip(y).all(|(p, q)| NameKey::new(&p.name) == NameKey::new(&q.name));
                same.then_some(Some(x))
            }
            (x, None) | (None, x) => Some(x),
        }
    }
    fn chain(e: &Expr) -> Option<&[IdPart]> {
        match e {
            Expr::Method { target, name, args: None } if name.eq_ignore_ascii_case("currentmember") => {
                match &**target {
                    Expr::Id(parts) => Some(parts),
                    _ => None,
                }
            }
            Expr::Method { target, name, args: None } if name.eq_ignore_ascii_case("parent") => chain(target),
            _ => None,
        }
    }
    const TEXT: &[&str] = &["iif", "left", "right", "mid", "len", "ucase", "lcase", "instr", "trim", "ltrim", "rtrim"];
    match e {
        Expr::Number(_) | Expr::Str(_) | Expr::Null => Some(None),
        Expr::Unary { expr, .. } => member_condition(expr),
        Expr::Binary { left, right, .. } => both(member_condition(left)?, member_condition(right)?),
        Expr::Call { name, args } if TEXT.iter().any(|f| name.eq_ignore_ascii_case(f)) => {
            args.iter().try_fold(None, |acc, a| both(acc, member_condition(a)?))
        }
        Expr::Method { target, name, args: None }
            if ["name", "uniquename", "caption"].iter().any(|n| name.eq_ignore_ascii_case(n)) =>
        {
            chain(target).map(Some)
        }
        Expr::Method { target, name, args: Some(args) }
            if name.eq_ignore_ascii_case("properties") && matches!(&args[..], [Expr::Str(_)]) =>
        {
            chain(target).map(Some)
        }
        _ => None,
    }
}

/// The identifiers of an expression.
fn named_in<'e>(e: &'e Expr, out: &mut Vec<&'e [IdPart]>) {
    crate::with_stack(|| match e {
        Expr::Id(parts) => out.push(parts),
        Expr::Tuple(items) | Expr::Set(items) => items.iter().for_each(|e| named_in(e, out)),
        Expr::Call { args, .. } => args.iter().for_each(|e| named_in(e, out)),
        Expr::Method { target, args, .. } => {
            named_in(target, out);
            args.iter().flatten().for_each(|e| named_in(e, out));
        }
        Expr::Unary { expr, .. } => named_in(expr, out),
        Expr::Binary { left, right, .. } => {
            named_in(left, out);
            named_in(right, out);
        }
        Expr::Range(a, b) => {
            named_in(a, out);
            named_in(b, out);
        }
        Expr::Case { operand, whens, otherwise } => {
            operand.iter().for_each(|e| named_in(e, out));
            for (when, then) in whens {
                named_in(when, out);
                named_in(then, out);
            }
            otherwise.iter().for_each(|e| named_in(e, out));
        }
        Expr::Is { expr, what } => {
            named_in(expr, out);
            named_in(what, out);
        }
        Expr::CubeTuple { items, .. } => items.iter().for_each(|e| named_in(e, out)),
        _ => {}
    })
}

/// The combinations of one tuple of each set, the last set's tuples in
/// turn first, each given when it is asked for and none of its tuples
/// copied. (Every combination was listed first, its tuples copied into it
/// and into every list on the way: a hundred bytes and more a combination,
/// of up to twenty million.)
struct Combinations<'s> {
    sets: Vec<&'s [Tuple]>,
    at: Vec<usize>,
    done: bool,
}

impl<'s> Combinations<'s> {
    fn new(sets: Vec<&'s [Tuple]>) -> Result<Self> {
        // (Refused past what a list of them could hold, as it was.)
        sets.iter().try_fold(1, |n, s| check_size(n, s.len()))?;
        Ok(Combinations { done: sets.iter().any(|s| s.is_empty()), at: vec![0; sets.len()], sets })
    }

    /// The next combination, in `out`; `false` after the last.
    fn next_into(&mut self, out: &mut Vec<&'s Tuple>) -> bool {
        if self.done {
            return false;
        }
        out.clear();
        out.extend(self.sets.iter().zip(&self.at).map(|(s, i)| &s[*i]));
        let mut k = self.sets.len();
        loop {
            if k == 0 {
                self.done = true;
                break;
            }
            k -= 1;
            self.at[k] += 1;
            if self.at[k] < self.sets[k].len() {
                break;
            }
            self.at[k] = 0;
        }
        true
    }
}

#[cfg(test)]
mod combination_tests {
    use super::*;

    fn set(dim: u16, n: u32) -> Vec<Tuple> {
        (0..n).map(|i| vec![Mem { h: dim, id: MId::Element(i), via: NO_VIA }]).collect()
    }

    fn all(sets: &[Vec<Tuple>]) -> Vec<Vec<Tuple>> {
        let mut combos = Combinations::new(sets.iter().map(Vec::as_slice).collect()).unwrap();
        let (mut out, mut part) = (Vec::new(), Vec::new());
        while combos.next_into(&mut part) {
            out.push(part.iter().map(|t| (*t).clone()).collect());
        }
        out
    }

    /// The combinations as the lists of them were: every one once, the last
    /// set's tuples in turn first; one of nothing for no sets, none where a
    /// set is empty, and more than a set may hold refused.
    #[test]
    fn combinations_are_given_in_the_order_they_were_listed_in() {
        // (As they were listed.)
        fn listed(sets: &[Vec<Tuple>]) -> Vec<Vec<Tuple>> {
            let mut acc: Vec<Vec<Tuple>> = vec![vec![]];
            for s in sets {
                acc =
                    acc.iter().flat_map(|p| s.iter().map(|t| p.iter().cloned().chain([t.clone()]).collect())).collect();
            }
            acc
        }
        for sizes in [vec![], vec![1], vec![3], vec![2, 3], vec![3, 1, 2], vec![2, 0, 3], vec![0], vec![4, 3, 2, 2]] {
            let sets: Vec<Vec<Tuple>> = sizes.iter().enumerate().map(|(d, n)| set(d as u16, *n)).collect();
            let got = all(&sets);
            assert_eq!(got.len(), sizes.iter().product::<u32>() as usize, "{sizes:?}");
            assert!(got == listed(&sets), "{sizes:?}");
        }
        let big = set(0, 5_000);
        assert!(Combinations::new(vec![&big, &big]).is_err());
    }
}
