//! Cube rules (the reference server rule language), evaluated **without feeders**.
//!
//! A cell takes the value of the first statement whose area and qualifier
//! match it (`STET` falls back to the stored or consolidated value,
//! `CONTINUE` tries the next statement). Consolidated cells are summed from
//! their leaves *including rule-calculated leaves*, as in the reference server with complete
//! feeders. Instead of feeders, each leaf statement is analysed for sparsity:
//! `['Rev'] = N: ['Units'] * ['Price']` can only be non-zero where `Units`
//! is, so a consolidation of `Rev` visits the stored `Units` cells (and,
//! recursively, rule-calculated sources). Statements that cannot be bounded
//! this way (a constant, a function of unknown sparsity) are evaluated over
//! every leaf in their area within the consolidation.
//!
//! Compiled rules are cached by the structure they depend on (`rules_structure`:
//! the rules text and the dimensions they read), not per model generation;
//! consolidations of ruled cubes are cached per cube and updated as the cells
//! they read change (incrementally, where a change can be followed).

mod keyset;
pub mod parser;

pub(crate) use keyset::KeySet;
pub(crate) use keyset::Packing;

use std::cell::Cell;
use std::sync::Arc;

use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::cube::{CellKind, Cube};
use crate::dimension::{format_number, AttrValue, AttributeKind, Dimension, ElementId, ElementType};
use crate::model::Model;
use crate::name::NameKey;
use crate::value::CellValue;
use crate::{Error, Result};

use parser::{ElemRef, Op, Qualifier, RExpr};
pub use parser::{RuleError, Statement};

/// Most nested rule evaluations (cell references, `DB`) before a cell is
/// reported as recursive.
const MAX_DEPTH: u32 = 5_000;
/// Largest number of leaf cells listed for a statement whose candidates
/// come from dimension predicates.
const DENSE_LIMIT: u128 = 20_000_000;
/// Most keys a set of non-zero cells is widened to (see `expand_inner`).
const EXPAND_LIMIT: usize = 1 << 25;
/// Keys of an intersection's most selective part above which the next part
/// is listed too and intersected with it.
const INTERSECT_ABOVE: usize = 1 << 14;
/// Most keys a part of an intersection may list on the first try (see
/// `support_keys_with`).
const INTERSECT_CAP: usize = 1 << 16;
/// Areas of statements of unknown sparsity up to this many leaf cells are
/// listed with the other candidates; larger ones are walked block by block
/// when the consolidation is evaluated (see `keyset::DenseBox`).
const DENSE_LISTED: u128 = 1 << 18;

/// Per-thread counters of rule work (for profiling; see `stats::take`).
pub mod stats {
    use std::cell::RefCell;

    #[derive(Debug, Default, Clone)]
    pub struct Stats {
        /// Rule cells evaluated (`read`).
        pub reads: u64,
        /// Consolidations computed (cache misses).
        pub consolidations: u64,
        /// Consolidation cache hits.
        pub consolidation_hits: u64,
        /// Sparsity sets computed (cache misses) and their total size.
        pub nonzero_sets: u64,
        pub nonzero_keys: u64,
        pub nonzero_hits: u64,
        /// Sparsity sets taken from a kept set of a region around theirs.
        pub nonzero_within_hits: u64,
        /// A statement's cells in a region taken from those listed for it
        /// before (in a region of other measures around the same area).
        pub statement_hits: u64,
        /// Rule leaves consolidations worked out (not found kept: see
        /// `leaves`), and those they found kept.
        pub rule_leaves_computed: u64,
        pub rule_leaves_reused: u64,
        /// Time (ns) spent looking for leaves kept, and keeping them.
        pub ns_kept_leaves: u64,
        /// Rule cells and totals a kernel found among those earlier kernels
        /// of the cube left with it.
        pub kernel_kept_hits: u64,
        /// Totals kernels held in their sums when they were done (a total
        /// fetched for them is read where the fetch keeps it, not copied).
        pub kernel_sums: u64,
        /// Rounds kernels went through the leaves of a block in, the totals
        /// they asked for read between them.
        pub kernel_rounds: u64,
        /// Sub-expressions kernels had the general evaluation work out
        /// (`Kernel::foreign`).
        pub kernel_foreign: u64,
        /// Names of `DB` arguments kernels had the general evaluation work
        /// out (`DbArgPlan::Named`), each looked up once.
        pub kernel_named: u64,
        /// Sparsity sets brought up to date from the cells changed since
        /// they were computed.
        pub nonzero_updates: u64,
        /// Of those, sets that had cells added in place: no reader held
        /// the set of the version before (it was copied).
        pub nonzero_updates_in_place: u64,
        /// Slices computed in full, brought up to date, and reused as is.
        pub slices_computed: u64,
        pub slices_updated: u64,
        pub slices_reused: u64,
        /// Slices answered from a kept slice whose cells include theirs.
        pub slices_contained: u64,
        /// Single consolidations brought up to date from the cells changed
        /// since they were computed.
        pub values_updated: u64,
        /// Leaf combinations kernels walked one by one for the totals of
        /// cubes with rules that rule cells read.
        pub kernel_walked: u64,
        /// Leaf combinations kernels walked for the totals of cubes without
        /// rules that rule cells read (stored cells alone).
        pub kernel_stored_walked: u64,
        /// Consolidations answered in closed form (no leaves visited).
        pub closed_forms: u64,
        /// Leaf cells enumerated densely.
        pub dense_cells: u64,
        /// Leaf cells visited by consolidations.
        pub consolidated_cells: u64,
        /// Stored cells scanned to find non-zero cells of a region.
        pub stored_scanned: u64,
        /// Scans started, and the ids of the regions they were asked for.
        pub stored_scans: u64,
        pub stored_region_ids: u64,
        /// Time (ns) in stored scans, region fingerprints, key expansion and
        /// cache copies.
        pub ns_stored: u64,
        pub ns_fingerprint: u64,
        pub ns_expand: u64,
        pub ns_cache: u64,
        pub ns_pred: u64,
        pub pred_evals: u64,
        /// Dense cells per (cube, rule line).
        pub dense_by_rule: std::collections::BTreeMap<(String, usize), u64>,
        /// Region shapes scanned with their trailing pinned positions open,
        /// and scans answered from them.
        pub open_scans: u64,
        pub open_hits: u64,
    }

    thread_local! {
        pub(super) static STATS: RefCell<Stats> = RefCell::new(Stats::default());
    }

    pub(crate) fn bump(f: impl FnOnce(&mut Stats)) {
        STATS.with(|s| f(&mut s.borrow_mut()));
    }

    pub(super) fn tracing() -> bool {
        crate::diagnostics::rule_trace()
    }

    /// With `SALTYDB_RULE_TRACE` set, prints the counters every 100k rule
    /// cells (to watch long evaluations).
    pub(super) fn trace() {
        if tracing() {
            STATS.with(|s| {
                let s = s.borrow();
                if s.reads % 100_000 == 0 {
                    crate::diag!("[rules] reads {} consolidations {} (hits {}) sets {} (hits {}, keys {}) dense {} pred evals {} consolidated cells {}",
                        s.reads, s.consolidations, s.consolidation_hits, s.nonzero_sets, s.nonzero_hits, s.nonzero_keys,
                        s.dense_cells, s.pred_evals, s.consolidated_cells);
                }
            });
        }
    }

    /// Returns and resets this thread's counters.
    pub fn take() -> Stats {
        STATS.with(|s| std::mem::take(&mut *s.borrow_mut()))
    }
}

/// Cells remembered per generation during one evaluation: when a
/// generation is full it becomes the previous one and the one before is
/// dropped, so the most recent cells (the ones a roll-forward reads back)
/// stay known.
const MEMO_CELLS: usize = 1 << 21;
/// Most per-element values remembered during one evaluation.
const ELEMENT_VALUES: usize = 1 << 22;

/// Values of rule cells per cube (by address), and whether a rule gave them.
/// (A cell keyed as the kernels' memo is: an address of up to six elements
/// in the key itself, not boxed: memory audit 10.)
type Memo = FxHashMap<usize, FxHashMap<kernel::MemoKey, (f64, bool)>>;

/// What the evaluation in progress on a thread has worked out so far.
#[derive(Default)]
struct Scratch {
    /// Rule cells that read other rule cells (current and previous
    /// generation).
    cells: [Memo; 2],
    cells_len: usize,
    /// Values of dimension-only expressions per element (by expression id).
    elements: FxHashMap<(u64, ElementId), RV>,
    /// Elements such expressions name in a `DB` argument's dimension.
    targets: FxHashMap<(u64, ElementId), Option<ElementId>>,
    /// What the cells of a cube read at a snapshot are remembered under
    /// (see `snapshot_read`), by the cube's own number and the snapshot's
    /// version; `None`: its reads are not remembered. The same for as long
    /// as the evaluation lasts: the data does not change under it.
    snapshot_keys: Vec<(u64, u64, Option<u64>)>,
}

/// Ids of per-element expressions (unique per compilation).
static NEXT_ELEMENT_EXPR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    /// Rule cells read on this thread (a clock: a cell that read others is
    /// remembered).
    static READS: Cell<u64> = const { Cell::new(0) };
    /// Cells being evaluated on this thread (by cube address and address):
    /// a cell reached again while it is being evaluated is a circular
    /// reference, an error cell as on the reference server.
    static ACTIVE: std::cell::RefCell<FxHashSet<(usize, Box<[ElementId]>)>> = std::cell::RefCell::new(FxHashSet::default());
    /// Values found by the evaluation in progress on this thread (one cell
    /// read, or one batch): cells that chains of rules lead back to, such
    /// as last period's closing balance, and dimension functions per
    /// element are evaluated once. Emptied when the evaluation ends, so it
    /// never outlives the data it was read from.
    static SCRATCH: std::cell::RefCell<Scratch> = std::cell::RefCell::new(Scratch::default());
    /// Whether `SCRATCH` holds anything.
    static SCRATCH_USED: Cell<bool> = const { Cell::new(false) };
    static ROUTER: Cell<Option<*const (dyn CellRouter + 'static)>> = const { Cell::new(None) };
    /// Where this thread's work stands to a router (see `remote::Hop`).
    static HOP: Cell<remote::Hop> = const { Cell::new(remote::Hop::Here) };
    /// Under this thread's router, some cube's reads were found to be all
    /// on this node (`reads_here`).
    static CHECKED_HERE: Cell<bool> = const { Cell::new(false) };
}

mod remote;
pub use remote::*;

mod compile;
pub use compile::*;

mod eval;
pub use eval::*;

mod consolidate;
pub use consolidate::*;

/// Thresholds of the leaf kernels (tests lower them to exercise kernels and
/// their threads on small models).
#[doc(hidden)]
pub mod tuning {
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Consolidations over at least this many leaves evaluate them with a
    /// kernel.
    pub static KERNEL_MIN_CELLS: AtomicUsize = AtomicUsize::new(256);
    /// Blocks of at least this many leaves are evaluated on several threads.
    pub static KERNEL_PARALLEL_CELLS: AtomicUsize = AtomicUsize::new(1 << 15);

    /// Time (ms) a consolidation may spend evaluating every leaf of areas
    /// whose sparsity is unknown.
    pub static DENSE_BUDGET_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(10_000);

    pub(super) fn dense_budget() -> std::time::Duration {
        std::time::Duration::from_millis(DENSE_BUDGET_MS.load(Ordering::Relaxed))
    }

    /// Time (µs) a non-zero set takes to list from which it is kept for the
    /// regions inside its own. 0: every set is, and is used for every region
    /// inside it whatever that costs (for tests).
    pub static WIDE_SET_MICROS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(2_000);

    pub(super) fn wide_set() -> std::time::Duration {
        std::time::Duration::from_micros(WIDE_SET_MICROS.load(Ordering::Relaxed))
    }

    /// Time (ns) a leaf under small totals of a cube takes on average from
    /// which, most of them empty, such totals are read together (see
    /// `Kernel::walk_pays`). 0: whatever they take (for tests).
    pub static WALKED_LEAF_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1_000);

    pub(super) fn walked_leaf_nanos() -> u64 {
        WALKED_LEAF_NANOS.load(Ordering::Relaxed)
    }

    pub(super) fn kernel_min_cells() -> usize {
        KERNEL_MIN_CELLS.load(Ordering::Relaxed)
    }

    pub(super) fn kernel_parallel_cells() -> usize {
        KERNEL_PARALLEL_CELLS.load(Ordering::Relaxed)
    }

    /// Memory (bytes) the non-zero sets of every cube are kept in
    /// (`Server.RuleSetCacheMb`): process-wide, a constant of 256 MB until
    /// a machine with far more memory, and one with far less, wanted
    /// another (architecture B6).
    pub static NZ_CACHE_BYTES: AtomicUsize = AtomicUsize::new(256 << 20);
    /// Memory (bytes) the statement sets are kept in
    /// (`Server.StatementSetCacheMb`).
    pub static STATEMENT_SETS_BYTES: AtomicUsize = AtomicUsize::new(128 << 20);

    pub(super) fn nz_cache_bytes() -> usize {
        NZ_CACHE_BYTES.load(Ordering::Relaxed)
    }

    pub(super) fn statement_sets_bytes() -> usize {
        STATEMENT_SETS_BYTES.load(Ordering::Relaxed)
    }

    /// Memory (bytes) the rule leaves consolidations worked out are kept
    /// in for later ones, every cube's together (`Server.RuleLeafCacheMb`;
    /// see `leaves`). 0: none are kept.
    pub static KEPT_LEAVES_BYTES: AtomicUsize = AtomicUsize::new(64 << 20);

    pub(super) fn kept_leaves_bytes() -> usize {
        KEPT_LEAVES_BYTES.load(Ordering::Relaxed)
    }

    /// Time (ns) a rule leaf takes to work out, on average over a block of
    /// a consolidation, from which the block's leaves are kept (see
    /// `leaves`): those cheaper are worked out again about as fast as
    /// they are kept and looked up. 0: every leaf is (for tests).
    pub static KEPT_LEAF_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(250);

    pub(super) fn kept_leaf_nanos() -> u64 {
        KEPT_LEAF_NANOS.load(Ordering::Relaxed)
    }

    /// Time (µs) a consolidation of a slice waits once it has the cells it
    /// works its leaves out from, before it does (for tests of a write
    /// meanwhile). 0: none.
    #[doc(hidden)]
    pub static PAUSE_AFTER_DETACHING_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    pub(super) fn pause_after_detaching() {
        let us = PAUSE_AFTER_DETACHING_US.load(Ordering::Relaxed);
        if us > 0 {
            std::thread::sleep(std::time::Duration::from_micros(us));
        }
    }

    /// Whether rules of many statements are compiled with an index of them
    /// (`false`: every cell is tested against each, to measure what the
    /// index saves).
    pub static STATEMENT_INDEX: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

    /// A setting changed for as long as this is held, and put back when it
    /// is dropped (a test that panics leaves nothing changed for the tests
    /// after it).
    #[must_use = "the setting is put back when this is dropped"]
    pub struct Held(Was);

    enum Was {
        Count(&'static AtomicUsize, usize),
        Time(&'static std::sync::atomic::AtomicU64, u64),
    }

    /// Sets a count for as long as the result is held.
    pub fn hold(setting: &'static AtomicUsize, value: usize) -> Held {
        Held(Was::Count(setting, setting.swap(value, Ordering::Relaxed)))
    }

    /// Sets a time for as long as the result is held.
    pub fn hold_time(setting: &'static std::sync::atomic::AtomicU64, value: u64) -> Held {
        Held(Was::Time(setting, setting.swap(value, Ordering::Relaxed)))
    }

    impl Drop for Held {
        fn drop(&mut self) {
            match self.0 {
                Was::Count(setting, was) => setting.store(was, Ordering::Relaxed),
                Was::Time(setting, was) => setting.store(was, Ordering::Relaxed),
            }
        }
    }
}

mod kernel;
pub(crate) use kernel::kept_cells_bytes;
pub use kernel::kernel_kept_cells;

mod leaves;
use kernel::*;
use leaves::Keeping;
pub(crate) use leaves::{drop_kept_leaves, kept_leaves_bytes};
pub use leaves::{kept_leaves, kept_leaves_held};

mod deps;
pub use deps::*;

mod sparsity;
pub(crate) use sparsity::kept::{cube_dropped, forget_cubes, forget_dropped};
pub use sparsity::stored::gives_leaves;
use sparsity::*;
