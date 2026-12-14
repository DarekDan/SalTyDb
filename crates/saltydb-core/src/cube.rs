//! Cubes: sparse cell storage plus the consolidation engine.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use rustc_hash::FxHashMap;

use crate::dimension::{Dimension, ElementId, ElementType, LeafWeights};
use crate::store::{CellStore, Overlay, PriorValues, StoreView};
use crate::striped::{ReadMostly, Striped};
use crate::value::{CellValue, Sum};

/// Above this many leaf combinations a consolidation scans the stored cells
/// instead of enumerating every combination (unless the store is larger).
const ENUMERATE_LIMIT: u128 = 4096;

/// Name prefix of the attribute control cube/dimension of a dimension.
pub const ATTRIBUTES_PREFIX: &str = "}ElementAttributes_";

pub struct Cube {
    /// A number no other cube of the process has (see `instance`).
    instance: u64,
    name: String,
    /// The name as the model's maps hold it (folded once: the rules of a
    /// cube were found by folding and hashing its name for every cell read).
    key: crate::name::NameKey,
    dimensions: Vec<String>,
    /// (Its readers spread over stripes: see `ReadMostly`.)
    store: Arc<ReadMostly<Cells>>,
    data_version: AtomicU64,
    /// For a transaction's private cube: the cube its writes overlay (its
    /// own cells are only the overlay).
    base: Option<Arc<Cube>>,
    /// For a private cube: the end of the versions it has been given (see
    /// [`Cube::next_version`]).
    private_until: AtomicU64,
    /// Versions read by active snapshots (with their reader counts). While
    /// there are any, writes keep the values they replace in the prior log.
    snapshots: Mutex<std::collections::BTreeMap<u64, usize>>,
    cache: Striped<Versioned>,
    cache_limit: usize,
    /// Creation time (ms since the Unix epoch).
    created_ms: u64,
    /// Last data change (ms since the Unix epoch).
    data_updated_ms: AtomicU64,
    /// For `}ElementAttributes_<dim>` control cubes: the dimension whose
    /// attributes the cube exposes. Such cubes hold no cells of their own.
    attribute_dimension: Option<String>,
    /// The move that last brought the cube to its shard, if one did (see
    /// [`Moved`]).
    moved: Option<Moved>,
    /// Shard owning the cube's cells.
    shard: AtomicU32,
    /// Serializes "append to log + apply" for writers of this cube so the
    /// in-memory order always matches log order.
    pub(crate) commit: Mutex<()>,
    /// The transaction that has written this cube and not committed yet (0:
    /// none). Other writers of the cube wait for it.
    /// The owning transaction (0: none) and, for an owner on another node
    /// of a cluster, when its lease lapses.
    owner: Mutex<(u64, Option<std::time::Instant>)>,
    owner_released: parking_lot::Condvar,
    /// Writes the leader of the cube's shard has taken for the cube and not
    /// applied yet (a cluster: a write is checked against the owner when it
    /// is taken, and applied once its group has it). Changed under `owner`;
    /// a new owner waits for them (see `accept_write`).
    accepted: std::sync::atomic::AtomicU64,
    /// Consolidations of a cube with rules (valid for one model generation
    /// and one state of the cubes the rules read).
    rule_cache: Striped<Versioned>,
    /// Totals of the cube's stored cells that rule kernels of other cubes
    /// summed, by (structure, data version): see `Cube::stored_sum`.
    stored_sums: Striped<Versioned>,
    /// The scan a cube move is reading its pages from (see
    /// `stored_cells_page`).
    pages: Mutex<Option<CellPages>>,
    /// Single consolidations as last computed (structure, version, sum,
    /// times brought up to date), to bring up to date from the cells
    /// changed since instead of summing their leaves again. (The sum with
    /// the digits it keeps beyond its value: see `Sum::settled`.)
    latest: Striped<crate::keymap::KeyMap<(u64, u64, Sum, u32)>>,
    /// The same for consolidations of a cube with rules.
    rule_latest: Striped<RuleLatests>,
    /// Recent numeric changes (to bring cached slices up to date).
    changes: Mutex<crate::slice::RecentChanges>,
    /// A transaction's copy: a total of it was read again after a write,
    /// so its writes are listed in `changes` (looked at once a write).
    lists_writes: std::sync::atomic::AtomicBool,
    /// Computed slices of this cube.
    slices: Mutex<crate::slice::SliceCache>,
    /// Background workers merging the cell store's runs (up to
    /// MERGE_WORKERS: small runs keep merging while a large merge runs).
    merging: Arc<std::sync::atomic::AtomicUsize>,
    /// The dimension versions the store's element order was last checked
    /// against (see [`Cube::relayout_if_due`]).
    layout_checked: Arc<Mutex<Vec<u64>>>,
    /// A background thread is storing the cells under a new element order.
    relaying: Arc<std::sync::atomic::AtomicBool>,
    /// What the last rule kernel over this cube worked out, for the next
    /// (the rule engine's; see `rules::KeptCells`). Kept with the cube: it
    /// goes when the cube does.
    kernel_cells: Mutex<Option<Box<dyn std::any::Any + Send>>>,
    /// `kernel_cells` holds something: the next write lets it go (it is
    /// of a version of the cube no later reader asks for; memory audit 8:
    /// an idle cube kept its last query's cells for good).
    kernel_held: std::sync::atomic::AtomicBool,
    /// The tick of the cache clock (`CACHE_TICK`) at which a cache of the
    /// cube was last used: the cubes used longest ago give up their caches
    /// first when they hold more together than the budget allows.
    used_tick: AtomicU64,
    /// The time reads of the cube have taken since its caches were last
    /// let go, in nanoseconds, less what reads of other cubes inside them
    /// took (see [`Cube::kept_cost`]).
    kept_cost_ns: AtomicU64,
}

/// Cells read under one hold of a cube's cells' lock by
/// [`Cube::stored_now_of`] (a writer of the store waits for no more).
const STORED_NOW_PART: usize = 4096;

#[cfg(test)]
thread_local! {
    /// Cells this thread read with `Cube::stored_now` and
    /// `Cube::stored_now_of` (the tests: how often each is read).
    pub(crate) static STORED_NOW_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// The time reads inside the read under way on this thread have taken
    /// (see [`Charging`]).
    static INNER_READS_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Charges the time a read takes to its cube, less the reads of other
/// cubes inside it (each charged to its own), while it is held.
pub(crate) struct Charging<'a> {
    cost: &'a AtomicU64,
    began: std::time::Instant,
    outer_inner: u64,
}

impl Drop for Charging<'_> {
    fn drop(&mut self) {
        let took = self.began.elapsed().as_nanos() as u64;
        let inner = INNER_READS_NS.with(|c| c.replace(self.outer_inner.saturating_add(took)));
        self.cost.fetch_add(took.saturating_sub(inner), Ordering::Relaxed);
    }
}

/// The clock caches are stamped with when they are used (see
/// [`Cube::kept_used`]); moved on by whoever enforces the budget.
static CACHE_TICK: AtomicU64 = AtomicU64::new(1);

/// Sets the budget of every cube's caches together (`Server.CacheMemoryMb`,
/// in bytes; 0: none): a slice too large for it is not kept.
pub fn set_cache_budget(bytes: usize) {
    crate::slice::set_cache_budget(bytes);
}

/// Moves the cache clock on (once per round of the budget's keeper) and
/// gives the tick it is at now.
pub fn tick_caches() -> u64 {
    let now = CACHE_TICK.fetch_add(1, Ordering::Relaxed) + 1;
    crate::rules::forget_dropped();
    now
}

impl Drop for Cube {
    /// What the rule engine keeps about the cube, in caches of the
    /// process, goes once the cube has (a cube deleted from a running
    /// database left its key sets there until others pushed them out:
    /// memory audit 3). Noted here, let go of later: this may run under
    /// one of those caches' locks.
    fn drop(&mut self) {
        crate::rules::cube_dropped(self.instance);
    }
}

/// The current cells and the older values active snapshots still read.
struct Cells {
    store: CellStore,
    prior: PriorValues,
    /// A private cube's writes over its base (shared with the views held
    /// of them).
    overlay: Arc<Overlay>,
    /// A sandbox overlay's base as it was when the overlay was made (see
    /// [`Cube::frozen_private_copy`]): what it reads under its writes
    /// instead of the base's cells as they are at each read.
    frozen: Option<Arc<CellStore>>,
    /// The cells as they were at a registered snapshot's version, made once
    /// `prior` held `PRIOR_FREEZE_CELLS` (see `Cells::freeze_readers`):
    /// what its readers read from then on, and writers keep nothing for
    /// them.
    as_of: Vec<(u64, Arc<CellStore>)>,
}

impl Cells {
    fn empty(arity: usize, caps: &[usize]) -> Cells {
        Cells {
            store: CellStore::new(arity, caps),
            prior: PriorValues::default(),
            as_of: Vec::new(),
            overlay: Arc::default(),
            frozen: None,
        }
    }

    fn view(&self, at: Option<u64>) -> StoreView<'_> {
        match at {
            Some(v) => match self.as_of.iter().find(|(a, _)| *a == v) {
                Some((_, copy)) => StoreView::current(copy),
                None => StoreView::at(&self.store, &self.prior, v),
            },
            None => StoreView::current(&self.store),
        }
    }

    /// Whether a registered snapshot reads through `prior` (has no copy
    /// of its own): writers then keep the values they replace.
    fn needs_prior(&self, registered: &std::collections::BTreeMap<u64, usize>) -> bool {
        registered.keys().any(|v| !self.as_of.iter().any(|(a, _)| a == v))
    }

    /// Gives every registered snapshot without one a copy of the cells as
    /// they were at its version (the store's runs shared, its recent writes
    /// and the cells changed since copied), and lets `prior` go: nothing
    /// reads it any more. A reader that runs while the cube is written
    /// holds that much, not every value written meanwhile (~110 to 150
    /// bytes a cell: memory audit 14).
    fn freeze_readers(&mut self, registered: &std::collections::BTreeMap<u64, usize>) {
        for &v in registered.keys() {
            if self.as_of.iter().any(|(a, _)| *a == v) {
                continue;
            }
            let mut copy = self.store.clone();
            for (k, old) in self.prior.values_at(v) {
                match old {
                    CellValue::Number(n) => {
                        copy.set_number(k, *n);
                    }
                    CellValue::String(s) => copy.set_text(k, s),
                }
            }
            self.as_of.push((v, Arc::new(copy)));
        }
        self.prior.clear();
    }
}

thread_local! {
    /// The cube versions this thread reads (innermost snapshot last).
    static READ_AT: std::cell::RefCell<Vec<(usize, u64, Option<Arc<CellStore>>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Cubes at least this large are snapshotted by copying their store (its
/// runs are shared, so the copy is the recent writes only) instead of
/// having writers keep the values they replace.
static COPY_SNAPSHOT_CELLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1 << 20);

/// Values replaced while readers are registered from which new readers
/// take a copy of the store instead of registering.
const PRIOR_COPY_CELLS: usize = 1 << 16;

/// Values replaced while readers are registered from which the registered
/// readers are given copies of their own (see `Cells::freeze_readers`).
static PRIOR_FREEZE_CELLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(4 << 16);

/// Sets the count of kept values from which registered readers get copies
/// of their own (tests).
#[doc(hidden)]
pub fn set_prior_freeze_cells(n: usize) {
    PRIOR_FREEZE_CELLS.store(n.max(1), Ordering::Relaxed);
}

/// Sets the size from which snapshots copy stores (tests).
#[doc(hidden)]
pub fn set_copy_snapshot_cells(n: usize) {
    COPY_SNAPSHOT_CELLS.store(n, Ordering::Relaxed);
}

/// A consistent read of several cubes: while it lives, this thread reads
/// each of them as of the version it had when the snapshot was taken, and
/// writers keep the values they replace for it (instead of waiting).
pub struct Snapshot {
    /// (cube, version, whether the version was registered with the cube)
    cubes: Vec<(Arc<Cube>, u64, bool)>,
    depth: usize,
}

/// Writes applying their cells now, and writes applied since the process
/// began (see `Snapshot::capture_consistent`).
static APPLYING: AtomicU64 = AtomicU64::new(0);
static APPLIED: AtomicU64 = AtomicU64::new(0);

/// Held while a write applies its cells: one across every cube of a write
/// of several (a snapshot taken meanwhile could see some of them written
/// and not the others).
pub(crate) struct Applying(());

impl Applying {
    pub(crate) fn begin() -> Applying {
        APPLYING.fetch_add(1, Ordering::SeqCst);
        Applying(())
    }
}

impl Drop for Applying {
    fn drop(&mut self) {
        APPLIED.fetch_add(1, Ordering::SeqCst);
        APPLYING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Times a snapshot of several cubes is taken without their commit locks
/// before it waits for them.
const OPTIMISTIC_SNAPSHOTS: usize = 8;

impl Snapshot {
    /// The versions of a snapshot of `cubes`, one state across them, without
    /// their commit locks when it can: taken when no write is applying its
    /// cells, and kept when none applied any meanwhile (two writes one after
    /// the other are never seen with the second and not the first). Else,
    /// after a few tries, taken with the cubes' writers paused. (Every query
    /// took the commit locks of every cube it read, one at a time, for a
    /// moment: the queries of many cores lined up behind each other there,
    /// six locks for a query of a chain of rule cubes, and behind the
    /// writers.)
    pub fn capture_consistent(cubes: &[Arc<Cube>]) -> Taken {
        for _ in 0..OPTIMISTIC_SNAPSHOTS {
            let applied = APPLIED.load(Ordering::SeqCst);
            if APPLYING.load(Ordering::SeqCst) == 0 {
                let taken = Snapshot::capture(cubes);
                if APPLYING.load(Ordering::SeqCst) == 0 && APPLIED.load(Ordering::SeqCst) == applied {
                    return taken;
                }
            }
            std::hint::spin_loop();
        }
        let _paused: Vec<_> = cubes
            .iter()
            .map(|c| crate::cancel::lock(&c.commit, || format!("the writers of cube '{}'", c.name())))
            .collect();
        Snapshot::capture(cubes)
    }

    /// Takes a snapshot of `cubes`. For one consistent state across them,
    /// call it with their commit locks held (writers of several cubes apply
    /// under those locks).
    pub fn take(cubes: &[Arc<Cube>]) -> Snapshot {
        Snapshot::capture(cubes).install()
    }

    /// The versions of a snapshot of `cubes`, to be read on another thread
    /// (`Taken::install`): taken where the commit locks are held, read on a
    /// shard's worker, which then never waits for a commit lock (a writer
    /// holding one may be waiting for that worker).
    pub fn capture(cubes: &[Arc<Cube>]) -> Taken {
        let cubes = cubes
            .iter()
            .map(|c| {
                let (v, copy) = c.snapshot_state();
                (c.clone(), v, copy)
            })
            .collect();
        Taken { cubes, installed: false }
    }
}

/// The move that last brought a cube to its shard: part of the cube's
/// definition, with its name and shard.
///
/// The cube's cells there are the copy the move wrote through the shard's
/// log, to its staging cube, and what was written to the cube after it. A
/// node that follows the catalog record by record has them when it applies
/// the move's record. A node that is given an image of the catalog in place
/// of the records it missed knows from this that a move it missed made the
/// cells it holds for the cube another cube's, as it were; which records of
/// the shard's log are the copy (those written to the staging cube, up to
/// `pages`); and that what the log holds for the cube itself up to there is
/// of an earlier stay of the cube on the shard, and not its cells. (It kept
/// the cells it had, of the cube's old shard, and let the copy's records
/// go, their staging cube being gone: its cube missed what the copy alone
/// carried and kept what had been cleared since.)
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Moved {
    /// The staging cube the copy was written to, and its creation time
    /// (another move's staging cube has the name too).
    pub staged: String,
    pub staged_created_ms: u64,
    /// The shard the move brought the cube to.
    pub shard: u32,
    /// The position of that shard's log the copy ends at.
    pub pages: u64,
}

/// The snapshot entries this thread reads at, for a thread doing part of its
/// work (`par::spawn`): the part reads as of the same versions.
pub(crate) type ReadAt = Vec<(usize, u64, Option<Arc<CellStore>>)>;

pub(crate) fn snapshot_entries() -> ReadAt {
    READ_AT.with(|r| r.borrow().clone())
}

/// Runs `f` reading at `entries` (see `snapshot_entries`). The versions
/// stay registered by the snapshot of the thread that took them, which
/// outlives the part (a scope joins its parts before it ends).
pub(crate) fn reading_at<R>(entries: ReadAt, f: impl FnOnce() -> R) -> R {
    if entries.is_empty() {
        return f();
    }
    let depth = READ_AT.with(|r| {
        let mut r = r.borrow_mut();
        let depth = r.len();
        r.extend(entries);
        depth
    });
    let out = f();
    READ_AT.with(|r| r.borrow_mut().truncate(depth));
    out
}

/// A snapshot taken and not yet read (see `Snapshot::capture`). Dropped
/// without being installed, it lets the versions it holds go.
pub struct Taken {
    cubes: Vec<(Arc<Cube>, u64, Option<Arc<CellStore>>)>,
    installed: bool,
}

impl Taken {
    /// Reads the snapshot on this thread while the returned one lives.
    pub fn install(mut self) -> Snapshot {
        self.installed = true;
        let entries: Vec<_> =
            self.cubes.iter().map(|(c, v, copy)| (Arc::as_ptr(c) as usize, *v, copy.clone())).collect();
        let taken = self.cubes.iter().map(|(c, v, copy)| (c.clone(), *v, copy.is_none())).collect();
        let depth = READ_AT.with(|r| {
            let mut r = r.borrow_mut();
            let depth = r.len();
            r.extend(entries);
            depth
        });
        Snapshot { cubes: taken, depth }
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        if !self.installed {
            for (c, v, copy) in &self.cubes {
                if copy.is_none() {
                    c.release_snapshot(*v);
                }
            }
        }
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        READ_AT.with(|r| r.borrow_mut().truncate(self.depth));
        for (c, v, registered) in &self.cubes {
            if *registered {
                c.release_snapshot(*v);
            }
        }
    }
}

/// States (structure, data version) a cache keeps values for at once:
/// concurrent queries read slightly different snapshots.
const CACHE_STATES: usize = 8;

/// Computed values for a few states of the cube; the oldest state goes
/// first when the cache is full.
#[derive(Default)]
struct Versioned {
    slots: Vec<((u64, u64), crate::keymap::KeyMap<f64>)>,
    entries: usize,
}

impl Versioned {
    fn len(&self) -> usize {
        self.slots.iter().map(|(_, m)| m.len()).sum()
    }

    /// Bytes held, for keys of `arity` elements.
    fn bytes(&self, arity: usize) -> usize {
        crate::heap::vec(&self.slots) + self.slots.iter().map(|(_, m)| m.bytes(arity)).sum::<usize>()
    }

    fn get(&self, state: (u64, u64), coords: &[ElementId]) -> Option<f64> {
        self.slots.iter().rev().find(|(s, _)| *s == state).and_then(|(_, m)| m.get(coords).copied())
    }

    fn put(&mut self, state: (u64, u64), coords: &[ElementId], value: f64, limit: usize) {
        let slot = self.slot_for(state, limit);
        if self.slots[slot].1.insert(coords, value).is_none() {
            self.entries += 1;
        }
    }

    /// Where a state's values go, room made for it first.
    fn slot_for(&mut self, state: (u64, u64), limit: usize) -> usize {
        if self.entries >= limit || (self.slots.len() >= CACHE_STATES && !self.slots.iter().any(|(s, _)| *s == state)) {
            if self.slots.len() <= 1 {
                self.slots.clear();
                self.entries = 0;
            } else {
                let (_, dropped) = self.slots.remove(0);
                self.entries -= dropped.len();
            }
        }
        match self.slots.iter().position(|(s, _)| *s == state) {
            Some(i) => i,
            None => {
                self.slots.push((state, Default::default()));
                self.slots.len() - 1
            }
        }
    }
}

/// Cells of the rule cache written under one hold of its stripes' locks (a
/// grid of 40,000 totals took and gave a lock back once per total; readers
/// of a stripe wait no longer than this many cells).
const RULE_CACHE_BATCH: usize = 4096;

impl std::fmt::Debug for Cube {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cube").field("name", &self.name).field("dimensions", &self.dimensions).finish()
    }
}

/// How a cell address is classified. Any string element makes a string
/// cell; string cells are stored even at consolidated coordinates (as in
/// The reference server). Otherwise any consolidated element makes a computed numeric cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKind {
    Numeric,
    String,
    ConsolidatedNumeric,
}

/// A scan of a cube's stored cells, handed out a page at a time.
struct CellPages {
    pages: std::sync::mpsc::Receiver<Vec<crate::ops::CellWrite>>,
    /// The cells handed out so far.
    next: usize,
    limit: usize,
}

/// A scan nobody has taken a page from for this long ends (the cells it
/// holds are let go).
const PAGES_IDLE: std::time::Duration = std::time::Duration::from_secs(600);

impl CellPages {
    fn over(cells: crate::store::DetachedView, limit: usize) -> CellPages {
        use std::sync::mpsc::TrySendError;
        let (tx, pages) = std::sync::mpsc::sync_channel::<Vec<crate::ops::CellWrite>>(1);
        let scan = move || {
            let view = cells.view();
            let mut out = Vec::with_capacity(limit);
            let mut gone = false;
            // Hands a page over; an empty one says the scan is complete.
            let hand = |mut page: Vec<crate::ops::CellWrite>| -> bool {
                let since = std::time::Instant::now();
                loop {
                    match tx.try_send(page) {
                        Ok(()) => return true,
                        Err(TrySendError::Disconnected(_)) => return false,
                        Err(TrySendError::Full(p)) if since.elapsed() < PAGES_IDLE => {
                            page = p;
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        Err(TrySendError::Full(_)) => return false,
                    }
                }
            };
            let mut push = |w: crate::ops::CellWrite| {
                if gone {
                    return;
                }
                out.push(w);
                if out.len() == limit {
                    gone = !hand(std::mem::replace(&mut out, Vec::with_capacity(limit)));
                }
            };
            view.for_each_number(|k, v| {
                push(crate::ops::CellWrite { coords: k.to_vec(), value: CellValue::Number(v) })
            });
            view.for_each_text(|k, v| {
                push(crate::ops::CellWrite { coords: k.to_vec(), value: CellValue::String(v.to_string()) })
            });
            if !gone && (out.is_empty() || hand(out)) {
                hand(Vec::new());
            }
        };
        if let Err(e) = std::thread::Builder::new().name("saltydb-cell-pages".into()).spawn(scan) {
            tracing::warn!(error = %e, "no thread to read a cube's cells");
        }
        CellPages { pages, next: 0, limit }
    }

    /// The next page; empty once every cell has been handed out.
    fn page(&mut self) -> crate::Result<Vec<crate::ops::CellWrite>> {
        let page = self.pages.recv().map_err(|_| {
            crate::Error::invalid("the reading of the cube's cells was abandoned; start the move again")
        })?;
        self.next += page.len();
        Ok(page)
    }
}

impl Cube {
    pub fn new(name: &str, dimensions: Vec<String>, caps: &[usize], cache_limit: usize, now_ms: u64) -> Self {
        Cube {
            instance: INSTANCES.fetch_add(1, Ordering::Relaxed),
            name: name.to_string(),
            key: crate::name::NameKey::new(name),
            store: Arc::new(ReadMostly::new(Cells::empty(dimensions.len(), caps), true)),
            base: None,
            private_until: AtomicU64::new(0),
            dimensions,
            data_version: AtomicU64::new(0),
            snapshots: Mutex::new(std::collections::BTreeMap::new()),
            cache: Striped::default(),
            cache_limit,
            created_ms: now_ms,
            data_updated_ms: AtomicU64::new(now_ms),
            attribute_dimension: None,
            moved: None,
            rule_cache: Striped::default(),
            stored_sums: Striped::default(),
            pages: Mutex::new(None),
            latest: Striped::default(),
            rule_latest: Striped::default(),
            changes: Mutex::new(crate::slice::RecentChanges::default()),
            lists_writes: std::sync::atomic::AtomicBool::new(false),
            slices: Mutex::new(crate::slice::SliceCache::default()),
            merging: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            layout_checked: Arc::new(Mutex::new(Vec::new())),
            relaying: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            kernel_cells: Mutex::new(None),
            kernel_held: std::sync::atomic::AtomicBool::new(false),
            used_tick: AtomicU64::new(0),
            kept_cost_ns: AtomicU64::new(0),
            shard: AtomicU32::new(0),
            commit: Mutex::new(()),
            owner: Mutex::new((0, None)),
            owner_released: parking_lot::Condvar::new(),
            accepted: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Makes transaction `tx` this cube's owner, waiting (up to `timeout`,
    /// and while the current work is not cancelled) for another owner to
    /// finish. With a `lease` (an owner on another node) the ownership
    /// lapses by itself after that long.
    pub(crate) fn acquire_owner(
        &self,
        tx: u64,
        timeout: std::time::Duration,
        lease: Option<std::time::Duration>,
    ) -> crate::error::Result<()> {
        self.acquire_owner_watched(tx, timeout, lease, None)
    }

    /// `acquire_owner`, with the waits of this node's transactions written
    /// down in `waits`: a wait that closes a cycle gives up at once.
    pub(crate) fn acquire_owner_watched(
        &self,
        tx: u64,
        timeout: std::time::Duration,
        lease: Option<std::time::Duration>,
        waits: Option<&crate::deadlock::Waits>,
    ) -> crate::error::Result<()> {
        let deadline = std::time::Instant::now() + timeout;
        let mut waiting = None;
        loop {
            let holder = {
                // Taken under the commit lock: a plain writer holding it
                // checks ownership without a race.
                let _commit = crate::cancel::lock(&self.commit, || format!("the writers of cube '{}'", self.name));
                let mut owner = self.owner.lock();
                let holder = Self::live_owner(&owner);
                if holder == 0 || holder == tx {
                    *owner = (tx, lease.map(|l| std::time::Instant::now() + l));
                    if holder == tx {
                        return Ok(());
                    }
                    0
                } else {
                    holder
                }
            };
            if holder == 0 {
                // Its owner now: no more writes are taken for the cube. The
                // ones taken before are waited for (without the commit
                // lock, which applying them takes): what the owner reads of
                // the cube from here has them. (A move copied the cube's
                // cells with writes still on their way to it: acknowledged,
                // applied to the cube after the copy, and gone with the
                // cube's old shard.)
                let _waiting = crate::cancel::waiting_for(|| format!("the writes under way to cube '{}'", self.name));
                let mut owner = self.owner.lock();
                while self.accepted.load(std::sync::atomic::Ordering::Acquire) > 0 {
                    let cancelled = crate::cancel::check();
                    let now = std::time::Instant::now();
                    if cancelled.is_err() || now >= deadline {
                        if owner.0 == tx {
                            *owner = (0, None);
                            self.owner_released.notify_all();
                        }
                        cancelled?;
                        return Err(crate::error::Error::LockTimeout(self.name.clone()));
                    }
                    let wait = (deadline - now).min(std::time::Duration::from_millis(100));
                    self.owner_released.wait_for(&mut owner, wait);
                }
                return Ok(());
            }
            let Some(waits) = waits else {
                self.wait_released(deadline)?;
                continue;
            };
            waits.wait(tx, || format!("cube '{}'", self.name), holder, &mut waiting)?;
            // (Looked at again every so often: the owner may change while
            // this one waits.)
            let slice = deadline.min(std::time::Instant::now() + std::time::Duration::from_millis(250));
            match self.wait_released(slice) {
                Err(crate::error::Error::LockTimeout(_)) if std::time::Instant::now() < deadline => {}
                r => r?,
            }
        }
    }

    /// Keeps the cube for its owner `tx` for another `lease`: only if `tx`
    /// still owns it. (Asking for the cube again takes it again where it
    /// has no owner: after a lease that lapsed, or on a node that has come
    /// to lead the shard and knows no owner, with what others wrote
    /// meanwhile gone unnoticed.)
    pub(crate) fn renew_owner(&self, tx: u64, lease: Option<std::time::Duration>) -> bool {
        let mut owner = self.owner.lock();
        if tx == 0 || Self::live_owner(&owner) != tx {
            return false;
        }
        owner.1 = lease.map(|l| std::time::Instant::now() + l);
        true
    }

    /// Takes a write for the cube, on the leader of its shard, if the cube
    /// has no owner other than `holder`: counted until [`Self::write_done`]
    /// (see `accepted`).
    pub(crate) fn accept_write(&self, holder: u64) -> bool {
        let owner = self.owner.lock();
        let live = Self::live_owner(&owner);
        if live != 0 && live != holder {
            return false;
        }
        self.accepted.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        true
    }

    /// A write taken with [`Self::accept_write`] is applied, or will not be.
    pub(crate) fn write_done(&self) {
        let _owner = self.owner.lock();
        self.accepted.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        self.owner_released.notify_all();
    }

    /// Hands the cube from one owner to another without letting it go in
    /// between (a transaction that commits and goes on: no writer waiting
    /// for the cube gets it meanwhile).
    pub(crate) fn transfer_owner(&self, from: u64, to: u64) {
        let mut owner = self.owner.lock();
        if owner.0 == from {
            owner.0 = to;
        }
    }

    pub(crate) fn release_owner(&self, tx: u64) {
        let mut owner = self.owner.lock();
        if owner.0 == tx {
            *owner = (0, None);
            self.owner_released.notify_all();
        }
    }

    /// The owner recorded, unless its lease lapsed.
    fn live_owner(owner: &(u64, Option<std::time::Instant>)) -> u64 {
        match owner.1 {
            Some(until) if until <= std::time::Instant::now() => 0,
            _ => owner.0,
        }
    }

    /// The owning transaction and how much longer its lease runs (`None`:
    /// until it lets go), if it has one.
    pub(crate) fn owner_lease(&self) -> Option<(u64, Option<std::time::Duration>)> {
        let owner = self.owner.lock();
        match Self::live_owner(&owner) {
            0 => None,
            tx => Some((tx, owner.1.map(|until| until.saturating_duration_since(std::time::Instant::now())))),
        }
    }

    /// Makes `tx` the owner, for `lease`, if the cube has no other: an
    /// ownership another node's leader granted, taken up by this one (see
    /// `Database::adopt_owners`). Writes already taken are not waited for:
    /// they were taken by this leader with no owner known.
    pub(crate) fn adopt_owner(&self, tx: u64, lease: std::time::Duration) {
        let mut owner = self.owner.lock();
        if Self::live_owner(&owner) == 0 {
            *owner = (tx, Some(std::time::Instant::now() + lease));
        }
    }

    /// The owning transaction, if any (call with the commit lock held).
    pub(crate) fn owner(&self) -> u64 {
        Self::live_owner(&self.owner.lock())
    }

    /// Waits until the cube has no owner other than `holder` (or the deadline
    /// passes, or the current work is cancelled).
    pub(crate) fn wait_released_for(&self, holder: u64, deadline: std::time::Instant) -> crate::error::Result<()> {
        let _waiting = crate::cancel::waiting_for(|| format!("cube '{}', owned by a running transaction", self.name));
        let mut owner = self.owner.lock();
        loop {
            let live = Self::live_owner(&owner);
            if live == 0 || live == holder {
                return Ok(());
            }
            crate::cancel::check()?;
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(crate::error::Error::LockTimeout(self.name.clone()));
            }
            let wait = (deadline - now).min(std::time::Duration::from_millis(100));
            self.owner_released.wait_for(&mut owner, wait);
        }
    }

    /// Waits until the cube has no owner (or the deadline passes, or the
    /// current work is cancelled).
    pub(crate) fn wait_released(&self, deadline: std::time::Instant) -> crate::error::Result<()> {
        self.wait_released_for(0, deadline)
    }

    /// The `}ElementAttributes_<dim>` control cube of a dimension.
    pub(crate) fn attribute_cube(dim: &str, now_ms: u64) -> Self {
        let ctrl = format!("{ATTRIBUTES_PREFIX}{dim}");
        let mut c = Cube::new(&ctrl, vec![dim.to_string(), ctrl.clone()], &[1, 1], 1, now_ms);
        c.attribute_dimension = Some(dim.to_string());
        c
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Dimension names in cube order.
    pub fn dimensions(&self) -> &[String] {
        &self.dimensions
    }

    /// For attribute control cubes: the dimension whose attributes it holds.
    pub fn attribute_dimension(&self) -> Option<&str> {
        self.attribute_dimension.as_deref()
    }

    /// Shard owning this cube's cells.
    pub fn shard(&self) -> u32 {
        self.shard.load(Ordering::Acquire)
    }

    /// The move that last brought the cube to its shard (see [`Moved`]).
    pub fn moved(&self) -> Option<&Moved> {
        self.moved.as_ref()
    }

    pub(crate) fn set_moved(&mut self, moved: Option<Moved>) {
        self.moved = moved;
    }

    pub(crate) fn set_shard(&self, shard: u32) {
        self.shard.store(shard, Ordering::Release);
    }

    pub fn created_ms(&self) -> u64 {
        self.created_ms
    }

    pub fn data_updated_ms(&self) -> u64 {
        self.data_updated_ms.load(Ordering::Acquire)
    }

    pub(crate) fn set_times(&mut self, created_ms: u64, data_updated_ms: u64) {
        self.created_ms = created_ms;
        *self.data_updated_ms.get_mut() = data_updated_ms;
    }

    pub(crate) fn touch(&self, now_ms: u64) {
        self.data_updated_ms.store(now_ms, Ordering::Release);
    }

    /// What tells this cube from every other the process has had: its
    /// address does not (a cube that is dropped leaves it to the next one
    /// made, and a cube made again with the same dimensions and loaded the
    /// same way has the same versions too). What is kept about a cube
    /// beyond the cube's life is kept by this.
    pub fn instance(&self) -> u64 {
        self.instance
    }

    /// The cube's name as the model's maps hold it.
    pub(crate) fn key(&self) -> &crate::name::NameKey {
        &self.key
    }

    pub fn data_version(&self) -> u64 {
        self.data_version.load(Ordering::Acquire)
    }

    /// The version the next write gives the cube. A private copy (a
    /// transaction's, a sandbox's) takes its versions from a range no cube's
    /// own versions reach, a stretch at a time, each version given once in
    /// the process: what is kept by the versions of the cubes a rule reads
    /// (totals of other cubes, shared with every view of the model) is then
    /// never taken for another state's. Counted on from the base cube's
    /// version, a copy written once had the version the base cube has after
    /// its next write: a total read through a sandbox, or inside a
    /// transaction between two of its writes, was served to everyone else
    /// from then on.
    fn next_version(&self) -> u64 {
        let next = self.data_version() + 1;
        if self.base.is_none() || next < self.private_until.load(Ordering::Relaxed) {
            return next;
        }
        let start = PRIVATE_VERSIONS.fetch_add(PRIVATE_VERSIONS_AT_ONCE, Ordering::Relaxed);
        self.private_until.store(start + PRIVATE_VERSIONS_AT_ONCE, Ordering::Relaxed);
        start
    }

    /// The version this thread reads: its snapshot's, or the current one.
    pub fn read_version(&self) -> u64 {
        self.snapshot_version().unwrap_or_else(|| self.data_version())
    }

    /// What rule kernels left with the cube (see `kernel_cells`), to read
    /// or change under its lock.
    pub(crate) fn with_kernel_cells<R>(&self, f: impl FnOnce(&mut Option<Box<dyn std::any::Any + Send>>) -> R) -> R {
        let mut slot = self.kernel_cells.lock();
        let out = f(&mut slot);
        if slot.is_some() {
            self.kernel_held.store(true, Ordering::Relaxed);
        }
        out
    }

    /// The version of this thread's snapshot of the cube, if any.
    pub(crate) fn snapshot_version(&self) -> Option<u64> {
        let me = std::ptr::from_ref(self) as usize;
        READ_AT.with(|r| r.borrow().iter().rev().find(|(p, _, _)| *p == me).map(|(_, v, _)| *v))
    }

    /// This thread's snapshot copy of the cube's store, if its snapshot is
    /// one.
    fn snapshot_copy(&self) -> Option<Arc<CellStore>> {
        let me = std::ptr::from_ref(self) as usize;
        READ_AT.with(|r| r.borrow().iter().rev().find(|(p, _, _)| *p == me).and_then(|(_, _, c)| c.clone()))
    }

    /// A snapshot of the cube: its version, and for large cubes a copy of
    /// the store at that version (otherwise the version is registered and
    /// writers keep the values they replace).
    fn snapshot_state(&self) -> (u64, Option<Arc<CellStore>>) {
        if self.base.is_none() {
            let cells = self.store.read();
            // (Also a cube that was small when its readers began and has
            // been written to since: each new reader that registers keeps
            // the values replaced since the oldest one, and readers that
            // overlap kept them for as long as they came, ~110 to 150 bytes
            // a cell written: memory audit 14. A copy holds them no longer.)
            if cells.store.numeric_len() >= COPY_SNAPSHOT_CELLS.load(Ordering::Relaxed)
                || cells.prior.len() >= PRIOR_COPY_CELLS
            {
                return (self.data_version(), Some(Arc::new(cells.store.clone())));
            }
        }
        (self.register_snapshot(), None)
    }

    fn register_snapshot(&self) -> u64 {
        // Under the cells' lock: no write lands between reading the version
        // and registering it.
        let _cells = self.store.read();
        let v = self.data_version();
        *self.snapshots.lock().entry(v).or_default() += 1;
        v
    }

    fn release_snapshot(&self, v: u64) {
        let (oldest_before, oldest_after, gone) = {
            let mut s = self.snapshots.lock();
            let before = s.keys().next().copied();
            let mut gone = false;
            if let Some(n) = s.get_mut(&v) {
                *n -= 1;
                if *n == 0 {
                    s.remove(&v);
                    gone = true;
                }
            }
            (before, s.keys().next().copied(), gone)
        };
        let copy = gone && self.store.read().as_of.iter().any(|(a, _)| *a == v);
        if !copy && (oldest_before == oldest_after || self.store.read().prior.is_empty()) {
            return;
        }
        let mut cells = self.store.write();
        // Re-read under the write lock: snapshots may have come and gone.
        let registered = self.snapshots.lock();
        cells.as_of.retain(|(a, _)| registered.contains_key(a));
        match registered.keys().next().copied() {
            None => cells.prior.clear(),
            Some(oldest) => cells.prior.prune(oldest),
        }
    }

    /// Values kept for readers of older versions, and their copies of the
    /// cells (measurements, tests).
    #[doc(hidden)]
    pub fn kept_for_readers(&self) -> (usize, usize) {
        let cells = self.store.read();
        (cells.prior.len(), cells.as_of.len())
    }

    /// Approximate heap bytes of the numeric cells, and the sizes of the
    /// store's sorted runs.
    pub fn storage(&self) -> (usize, Vec<usize>) {
        let s = self.store.read();
        (s.store.numeric_bytes(), s.store.run_lengths())
    }

    /// Where the numeric cells take their bytes, part by part
    /// (measurements).
    pub fn footprint(&self) -> crate::store::Footprint {
        self.store.read().store.footprint()
    }

    /// The bytes a cell's key and value would take with the cube's
    /// dimensions in other orders, fewest first (the order as now among
    /// them): of all orders for up to five dimensions, else of the order as
    /// now with each dimension moved to either end. Worked out on a copy of
    /// the cells (writers go on), on at most 65,536 of them taken evenly.
    /// Advice for an operator, never acted on. `None` for keys that are not
    /// packed.
    pub fn order_advice(&self) -> Option<Vec<crate::store::OrderEstimate>> {
        let copy = self.store.read().store.clone();
        let mut est = copy.order_estimates(&candidate_orders(self.dimensions.len()), 1 << 16)?;
        est.sort_by(|a, b| a.bytes().total_cmp(&b.bytes()));
        Some(est)
    }

    /// Whether the cells are keyed in hierarchy order (see
    /// [`Cube::relayout_if_due`]).
    pub fn keyed_in_hierarchy_order(&self) -> bool {
        self.store.read().store.layout().is_some()
    }

    /// How many sorted runs are mapped from their run files.
    pub fn mapped_runs(&self) -> usize {
        self.store.read().store.mapped_runs()
    }

    /// Whether background merges of the cell store are under way.
    pub fn merging(&self) -> bool {
        self.merging.load(Ordering::Acquire) > 0
    }

    /// Whether the cube stores any text.
    pub(crate) fn holds_text(&self) -> bool {
        let cells = self.store.read();
        match &self.base {
            Some(base) => cells.overlay.texts().next().is_some() || base.holds_text(),
            None => cells.store.text_len() > 0,
        }
    }

    pub fn stored_cells(&self) -> (usize, usize) {
        if let Some(base) = &self.base {
            let (n, t) = base.stored_cells();
            return (n + self.store.read().overlay.len(), t);
        }
        let s = self.store.read();
        (s.store.numeric_len(), s.store.text_len())
    }

    /// Runs `f` on the cells as of version `at` (`None`: current). A
    /// private cube reads its overlay over its base (only its own
    /// transaction writes either, so versions do not apply).
    fn with_view<R>(&self, at: Option<u64>, f: impl FnOnce(&StoreView<'_>) -> R) -> R {
        if at.is_some() {
            if let Some(copy) = self.snapshot_copy() {
                // A large cube's snapshot: its own copy, no lock.
                return f(&StoreView::current(&copy));
            }
        }
        let cells = self.store.read();
        match (&self.base, &cells.frozen) {
            (None, _) => f(&cells.view(at)),
            (Some(_), Some(frozen)) => f(&StoreView::overlaid(frozen, &cells.overlay)),
            (Some(base), None) => {
                let b = base.store.read();
                f(&StoreView::overlaid(&b.store, &cells.overlay))
            }
        }
    }

    ///
    /// The element of the last dimension says whether a cell holds text,
    /// as on the reference server: a text element of another dimension is
    /// a leaf like any.
    pub fn classify(dims: &[Arc<Dimension>], coords: &[ElementId]) -> CellKind {
        // (One look at each element: this is asked several times a cell.)
        let (mut last, mut consolidated) = (ElementType::Numeric, false);
        for (d, &c) in dims.iter().zip(coords) {
            last = d.element_type(c);
            consolidated |= last == ElementType::Consolidated;
        }
        if last == ElementType::String {
            CellKind::String
        } else if consolidated {
            CellKind::ConsolidatedNumeric
        } else {
            CellKind::Numeric
        }
    }

    /// Whether a cell holds text.
    pub fn is_text(dims: &[Arc<Dimension>], coords: &[ElementId]) -> bool {
        dims.last().zip(coords.last()).is_some_and(|(d, &c)| d.element_type(c) == ElementType::String)
    }

    /// Reads one cell. `dims` must be the cube's dimensions from the same
    /// model snapshot that produced `coords`; `model_generation` identifies
    /// that snapshot for cache validation.
    /// What the cube stores at `coords` now, as a number or (`text`) a
    /// text: 0 or the empty text where nothing is stored. Under the cube's
    /// commit lock, what a write about to be applied replaces.
    pub fn stored_now(&self, coords: &[ElementId], text: bool) -> CellValue {
        #[cfg(test)]
        STORED_NOW_READS.with(|n| n.set(n.get() + 1));
        match text {
            true => CellValue::String(self.with_view(None, |v| v.get_text(coords).to_string())),
            false => CellValue::Number(self.with_view(None, |v| v.get_number(coords))),
        }
    }

    /// [`Self::stored_now`] of the cells of an overlay, numbers then texts
    /// (as `Overlay::numbers` and `Overlay::texts` give them), the cells'
    /// lock taken once for each `STORED_NOW_PART` of them.
    pub(crate) fn stored_now_of(&self, cells: &crate::store::Overlay) -> (Vec<f64>, Vec<String>) {
        #[cfg(test)]
        STORED_NOW_READS.with(|n| n.set(n.get() + cells.len() as u64));
        let mut numbers = Vec::with_capacity(cells.len());
        let mut keys = cells.numbers().map(|(k, _)| k).peekable();
        while keys.peek().is_some() {
            self.with_view(None, |v| numbers.extend(keys.by_ref().take(STORED_NOW_PART).map(|k| v.get_number(k))));
        }
        let mut texts = Vec::new();
        let mut keys = cells.texts().map(|(k, _)| k).peekable();
        while keys.peek().is_some() {
            self.with_view(None, |v| {
                texts.extend(keys.by_ref().take(STORED_NOW_PART).map(|k| v.get_text(k).to_string()))
            });
        }
        (numbers, texts)
    }

    pub fn read(&self, dims: &[Arc<Dimension>], coords: &[ElementId], model_generation: u64) -> CellValue {
        let at = self.snapshot_version();
        match Self::classify(dims, coords) {
            CellKind::Numeric => CellValue::Number(self.with_view(at, |v| v.get_number(coords))),
            CellKind::String => CellValue::String(self.with_view(at, |v| v.get_text(coords).to_string())),
            CellKind::ConsolidatedNumeric => {
                CellValue::Number(self.read_consolidated(dims, coords, model_generation, at))
            }
        }
    }

    fn read_consolidated(
        &self,
        dims: &[Arc<Dimension>],
        coords: &[ElementId],
        model_generation: u64,
        at: Option<u64>,
    ) -> f64 {
        // A value kept for the version is taken without the cells' lock: a
        // version is published once its cells are in, and a value is kept
        // for it only by a reader that saw them. (Every reader of a cube
        // took the cells' lock for a total kept.)
        let seen = (model_generation, at.unwrap_or_else(|| self.data_version()));
        if let Some(Some(x)) = self.cache.read(coords, |c| c.get(seen, coords)) {
            self.used();
            return x;
        }
        let _charging = self.charging();
        // The version is read with the cells' lock held, so the value
        // computed matches it.
        let (state, value) = self.with_view(at, |v| {
            let state = (model_generation, at.unwrap_or_else(|| self.data_version()));
            if state != seen {
                if let Some(Some(x)) = self.cache.read(coords, |c| c.get(state, coords)) {
                    self.used();
                    return (state, Err(x));
                }
            }
            // The sum of an earlier version, with the terms of the cells
            // changed since as they are now added to it and their terms as
            // they were taken away.
            let known = self.latest.read(coords, |l| l.get(coords).copied()).flatten();
            if let Some((structure, version, mut sum, updates)) = known {
                if structure == state.0 && version < state.1 && updates < LATEST_UPDATES {
                    if self.base.is_some() {
                        self.lists_writes.store(true, Ordering::Relaxed);
                    }
                    if let Some(changed) = self.changes.lock().changed(version, state.1, LATEST_CHANGES) {
                        let weights: Vec<LeafWeights> =
                            dims.iter().zip(coords).map(|(d, &c)| d.leaf_weights(c)).collect();
                        let mut moved = 0.0;
                        for (k, old) in &changed {
                            let new = v.get_number(k);
                            if new != *old {
                                if let (Some(is), Some(was)) =
                                    (leaf_term(&weights, k, new), leaf_term(&weights, k, *old))
                                {
                                    sum.add(is);
                                    sum.add(-was);
                                    moved += is.abs() + was.abs();
                                }
                            }
                        }
                        // (Left too small to be told from rounding: summed
                        // from the leaves below.)
                        if sum.settled(moved).is_some() {
                            crate::rules::stats::bump(|s| s.values_updated += 1);
                            return (state, Ok((sum, updates + 1)));
                        }
                    }
                }
            }
            // A scan of a large store runs without the cells' lock (writers
            // and other readers carry on); lookups are quick enough under it.
            if v.numeric_len() >= DETACH_CELLS && !enumerates(dims, coords) {
                return (state, Ok((Sum::default(), u32::MAX)));
            }
            (state, Ok((consolidate(v, dims, coords), 0)))
        });
        let value = match value {
            Ok((_, u32::MAX)) => {
                let detached = self.with_view(at, |v| v.detach());
                Ok((consolidate(&detached.view(), dims, coords), 0))
            }
            other => other,
        };
        match value {
            Err(cached) => cached,
            Ok((sum, updates)) => {
                let value = sum.value();
                let limit = crate::striped::share(self.cache_limit);
                self.cache.write(coords, |c| c.put(state, coords, value, limit));
                self.used();
                self.latest.write(coords, |latest| {
                    if latest.len() >= crate::striped::share(LATEST_ENTRIES) {
                        latest.clear();
                    }
                    // Kept unless a newer version got there first.
                    if latest.get(coords).is_none_or(|(s, v, ..)| *s != state.0 || *v < state.1) {
                        latest.insert(coords, (state.0, state.1, sum.normalized(), updates));
                    }
                });
                value
            }
        }
    }

    /// The last value kept for a consolidation of this cube with rules.
    pub(crate) fn rule_latest_get(&self, coords: &[ElementId]) -> Option<RuleLatest> {
        self.rule_latest.read(coords, |l| l.map.get(coords).cloned()).flatten()
    }

    /// Keeps a consolidation of this cube with rules, unless a newer
    /// version of it is kept already.
    pub(crate) fn rule_latest_put(&self, coords: &[ElementId], mut value: RuleLatest) {
        // (Not what a transaction or a sandbox sees: it cannot be brought
        // up to date, and would stand in the way of what everyone else does.)
        if is_private_version(value.version) || value.deps.iter().any(|v| is_private_version(*v)) {
            return;
        }
        let share = crate::striped::share(LATEST_ENTRIES);
        self.rule_latest.write(coords, |kept| {
            // (The entries of a cube at one state have the same versions of
            // the cubes its rules read: held once a stripe, not a list each.)
            match &kept.deps {
                Some(d) if **d == *value.deps => value.deps = d.clone(),
                _ => kept.deps = Some(value.deps.clone()),
            }
            let latest = &mut kept.map;
            if latest.len() >= share {
                latest.clear();
            }
            // Newer: of a later version of this cube, or of the same with later
            // versions of the cubes its rules read (writes to those alone leave
            // this cube's version as it is; a value not moved forward for them
            // was brought up to date again from its first version at every read,
            // through every write since).
            let newer = |l: &RuleLatest| {
                l.version < value.version
                    || (l.version == value.version
                        && l.deps.len() == value.deps.len()
                        && l.deps != value.deps
                        && l.deps.iter().zip(value.deps.iter()).all(|(was, is)| was <= is))
            };
            if latest.get(coords).is_none_or(|l| l.structure != value.structure || newer(l)) {
                latest.insert(coords, value);
            }
        });
    }

    /// Reads many cells at once. Consolidations not cached are computed as
    /// one slice: a single pass over the stored cells when that is cheaper
    /// than computing them one by one.
    /// The numeric leaf cells among `coords` read by one region scan, in
    /// the order of `coords` (zero for the other kinds of cell); `None`
    /// when the cells are not a grid worth scanning (consolidated cells
    /// among them, or a region holding far more cells than the grid).
    /// The numeric leaves of a large block of cells (0 for the others),
    /// read on several threads, each looking for a cell near the one
    /// before. `None` when there is one core to spare or less: a sparse
    /// grid of 100,000 leaves took 18 ms on one.
    fn leaves_on_threads(&self, at: Option<u64>, dims: &[Arc<Dimension>], coords: &[&[ElementId]]) -> Option<Vec<f64>> {
        let busy = take_threads();
        let threads = busy.0.min(coords.len() / 8192);
        if threads < 2 {
            return None;
        }
        let detached = self.with_view(at, |v| v.detach());
        let mut out = vec![0.0; coords.len()];
        let per = coords.len().div_ceil(threads);
        crate::par::scope(|s| {
            for (slots, cells) in out.chunks_mut(per).zip(coords.chunks(per)) {
                let detached = &detached;
                crate::par::spawn(s, move || {
                    let view = detached.view();
                    let mut near = crate::store::ReadCursor::default();
                    for (slot, c) in slots.iter_mut().zip(cells) {
                        if c.len() == dims.len() && Self::classify(dims, c) == CellKind::Numeric {
                            *slot = view.get_number_near(&mut near, c);
                        }
                    }
                });
            }
        });
        Some(out)
    }

    fn leaf_grid(&self, v: &StoreView<'_>, dims: &[Arc<Dimension>], coords: &[&[ElementId]]) -> Option<Vec<CellValue>> {
        let store = v.plain()?;
        let n = dims.len();
        // Distinct ids per position (each checked once); every coordinate
        // must be a numeric leaf.
        let mut per_pos: Vec<Vec<ElementId>> = vec![Vec::new(); n];
        let mut seen: Vec<Vec<bool>> = dims.iter().map(|d| vec![false; d.id_capacity()]).collect();
        for c in coords {
            if c.len() != n {
                return None;
            }
            for (p, &e) in c.iter().enumerate() {
                let slot = seen[p].get_mut(e as usize)?;
                if !*slot {
                    if dims[p].element_type(e) != ElementType::Numeric {
                        return None;
                    }
                    *slot = true;
                    per_pos[p].push(e);
                }
            }
        }
        for ids in per_pos.iter_mut() {
            ids.sort_unstable();
        }
        let combos = per_pos.iter().try_fold(1usize, |acc, ids| acc.checked_mul(ids.len()))?;
        // The grid should fill most of its box (sparse grids are cheaper by lookup).
        if combos > coords.len() * 2 {
            return None;
        }
        let region: Vec<Option<Vec<ElementId>>> =
            per_pos.iter().zip(dims).map(|(ids, d)| (ids.len() * 2 < d.id_capacity()).then(|| ids.clone())).collect();
        let tasks = {
            let busy = crate::cube::take_threads();
            let tasks = store.scan_tasks(busy.0 * 4, &region);
            let spanned: usize = tasks.iter().map(|t| t.cells()).sum();
            if spanned > coords.len() * 4 {
                return None;
            }
            (tasks, busy)
        };
        let (tasks, busy) = tasks;
        // Index of every id at every position, and the grid in mixed radix.
        let index: Vec<Vec<u32>> = per_pos
            .iter()
            .zip(dims)
            .map(|(ids, d)| {
                let mut t = vec![u32::MAX; d.id_capacity()];
                for (i, &e) in ids.iter().enumerate() {
                    if let Some(slot) = t.get_mut(e as usize) {
                        *slot = i as u32;
                    }
                }
                t
            })
            .collect();
        let mut strides = vec![1usize; n];
        for p in (0..n.saturating_sub(1)).rev() {
            strides[p] = strides[p + 1] * per_pos[p + 1].len();
        }
        let slot = |k: &[ElementId]| -> Option<usize> {
            let mut at = 0usize;
            for p in 0..n {
                let i = *index[p].get(k[p] as usize)?;
                if i == u32::MAX {
                    return None;
                }
                at += i as usize * strides[p];
            }
            Some(at)
        };
        let grid: Vec<std::sync::atomic::AtomicU64> =
            (0..combos).map(|_| std::sync::atomic::AtomicU64::new(0)).collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        crate::par::scope(|s| {
            for _ in 0..busy.0.max(1) {
                crate::par::spawn(s, || loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&task) = tasks.get(i) else { break };
                    store.scan_task(task, &region, &mut |k, x| {
                        if let Some(at) = slot(k) {
                            grid[at].store(x.to_bits(), Ordering::Relaxed);
                        }
                    });
                });
            }
        });
        drop(busy);
        // (As the cells they are read as: one pass over a million of them.)
        Some(
            coords
                .iter()
                .map(|c| CellValue::Number(slot(c).map_or(0.0, |at| f64::from_bits(grid[at].load(Ordering::Relaxed)))))
                .collect(),
        )
    }

    pub fn read_many(&self, dims: &[Arc<Dimension>], coords: &[&[ElementId]], model_generation: u64) -> Vec<CellValue> {
        let _charging = self.charging();
        let at = self.snapshot_version();
        // A large grid of leaf cells: one scan of the region they span
        // instead of a lookup per cell, when the region is about as dense
        // as the grid.
        let grid = if coords.len() >= GRID_SCAN_CELLS {
            self.with_view(at, |v| self.leaf_grid(v, dims, coords))
        } else {
            None
        };
        if let Some(g) = grid {
            // Numeric leaves all of them: the values as read.
            return g;
        }
        // (Made after the grid has had its turn: a million cells of
        // nothing were written first and thrown away.)
        let mut out = vec![CellValue::Number(0.0); coords.len()];
        // A large block that is no dense grid: its numeric leaves on the
        // cores other scans leave free.
        let grid: Option<Vec<f64>> =
            if coords.len() >= GRID_SCAN_CELLS { self.leaves_on_threads(at, dims, coords) } else { None };
        let (state, todo, values) = self.with_view(at, |v| {
            let state = (model_generation, at.unwrap_or_else(|| self.data_version()));
            let mut todo = Vec::new();
            {
                // (Every stripe read once for the grid, shared with other
                // readers: the cache was one mutex, held by one grid at a
                // time for its whole loop.)
                let cache = self.cache.reader();
                // Leaves are looked for near the one before (a grid asks
                // for its cells in an order close to the store's: a search
                // from the start for each was most of a sparse grid's read).
                let mut near = crate::store::ReadCursor::default();
                for (i, c) in coords.iter().enumerate() {
                    out[i] = match Self::classify(dims, c) {
                        CellKind::Numeric => CellValue::Number(match &grid {
                            Some(g) => g[i],
                            None => v.get_number_near(&mut near, c),
                        }),
                        CellKind::String => CellValue::String(v.get_text(c).to_string()),
                        CellKind::ConsolidatedNumeric => match cache.get(c, |m| m.get(state, c)) {
                            Some(x) => CellValue::Number(x),
                            None => {
                                todo.push(i);
                                continue;
                            }
                        },
                    };
                }
            }
            if todo.len() == 1 {
                // On its own below (kept to be brought up to date).
                return (state, todo, Ok(Vec::new()));
            }
            if !todo.is_empty() && v.numeric_len() >= DETACH_CELLS {
                // Computed below without the cells' lock.
                return (state, todo, Err(v.detach()));
            }
            let targets: Vec<&[ElementId]> = todo.iter().map(|&i| coords[i]).collect();
            let values = self.slice_values(v, dims, &targets, state);
            (state, todo, Ok(values))
        });
        if let [i] = todo[..] {
            out[i] = CellValue::Number(self.read_consolidated(dims, coords[i], model_generation, at));
            return out;
        }
        let values = match values {
            Ok(v) => v,
            Err(detached) => {
                let targets: Vec<&[ElementId]> = todo.iter().map(|&i| coords[i]).collect();
                self.slice_values(&detached.view(), dims, &targets, state)
            }
        };
        let limit = crate::striped::share(self.cache_limit);
        for (&i, &value) in todo.iter().zip(&values) {
            out[i] = CellValue::Number(value);
        }
        self.cache.write_many(todo.iter().map(|&i| coords[i]).zip(values), |c, k, v| c.put(state, k, v, limit));
        out
    }

    /// Consolidations of many cells at version `state.1`: from a cached
    /// slice of the same cells, brought up to date with the cells changed
    /// since, or computed (and cached).
    fn slice_values(
        &self,
        v: &StoreView<'_>,
        dims: &[Arc<Dimension>],
        targets: &[&[ElementId]],
        state: (u64, u64),
    ) -> Vec<f64> {
        let values = |sums: &[Sum]| -> Vec<f64> { sums.iter().map(|s| s.value()).collect() };
        if targets.len() < 2 || self.base.is_some() {
            return values(&consolidate_many(v, dims, targets));
        }
        let (structure, version) = state;
        let slot = self.slices.lock().slot(targets, structure);
        self.used();
        {
            // Reused or brought up to date under the slot's lock (cheap).
            let mut guard = slot.lock();
            if let Some(e) = guard.as_mut() {
                if e.version == version {
                    crate::rules::stats::bump(|s| s.slices_reused += 1);
                    return e.values();
                }
                let budget = crate::slice::update_budget(v.numeric_len());
                if e.version < version {
                    if let Some(changed) = self.changes.lock().changed(e.version, version, budget) {
                        // (Each changed cell's term as it is now is added
                        // and its term as it was taken away, as wholes: see
                        // `Sums::change`.)
                        let moved = if changed.len().saturating_mul(targets.len()) <= DIRECT_UPDATE_WORK {
                            // Few changes: each changed leaf's weight in the
                            // targets' elements (worked out once per
                            // element), without mapping every leaf of the
                            // slice.
                            let mut sums = e.sums.clone();
                            let mut moved = vec![0.0; targets.len()];
                            let mut memo: Vec<Vec<(u32, f64)>> =
                                dims.iter().map(|d| vec![(0, 0.0); d.id_capacity()]).collect();
                            let mut stamp = 0u32;
                            for (k, old) in &changed {
                                let new = v.get_number(k);
                                if new == *old {
                                    continue;
                                }
                                stamp += 1;
                                for (t, target) in targets.iter().enumerate() {
                                    let (mut is, mut was) = (new, *old);
                                    for p in 0..dims.len() {
                                        let el = target[p];
                                        let Some(slot) = memo[p].get_mut(el as usize) else {
                                            (is, was) = (0.0, 0.0);
                                            break;
                                        };
                                        if slot.0 != stamp {
                                            let weight = if el == k[p] {
                                                1.0
                                            } else {
                                                let lw = dims[p].leaf_weights(el);
                                                lw.weight_of(k[p]).unwrap_or(0.0)
                                            };
                                            *slot = (stamp, weight);
                                        }
                                        is *= slot.1;
                                        was *= slot.1;
                                        if slot.1 == 0.0 {
                                            break;
                                        }
                                    }
                                    if is != 0.0 {
                                        sums[t].add(is);
                                    }
                                    if was != 0.0 {
                                        sums[t].add(-was);
                                    }
                                    moved[t] += is.abs() + was.abs();
                                }
                            }
                            sums.iter()
                                .zip(&moved)
                                .all(|(s, m)| s.settled(*m).is_some())
                                .then(|| sums.iter().map(|s| s.normalized()).collect::<Vec<Sum>>())
                        } else {
                            let slice = crate::slice::Slice::new(dims, targets);
                            let mut sums = slice.moving(&e.sums);
                            for (k, old) in &changed {
                                let new = v.get_number(k);
                                if new != *old {
                                    sums.change(k, new, *old);
                                }
                            }
                            sums.finish_moved()
                        };
                        // (A cell left too small to be told from rounding:
                        // the slice is summed again below.)
                        if let Some(sums) = moved {
                            e.sums = sums;
                            e.version = version;
                            crate::rules::stats::bump(|s| s.slices_updated += 1);
                            return e.values();
                        }
                    }
                }
            }
        }
        // Computed without the slot's lock (others are not held up), then
        // kept unless a newer version got there first.
        crate::rules::stats::bump(|s| s.slices_computed += 1);
        let sums = consolidate_many(v, dims, targets);
        let values = values(&sums);
        let mut guard = slot.lock();
        if guard.as_ref().is_none_or(|e| e.version < version) {
            *guard = Some(crate::slice::SliceEntry {
                deps: Vec::new(),
                version,
                sums: sums.iter().map(|s| s.normalized()).collect(),
                leaves: None,
                updates: 0,
                slice: None,
            });
        }
        values
    }

    /// Cached slices (rules keep theirs here too).
    pub(crate) fn slice_cache(&self) -> &Mutex<crate::slice::SliceCache> {
        &self.slices
    }

    /// Cells changed between two versions, with their values at `from`,
    /// for what rules make of them: `None` also when a string cell was
    /// written since `from` (a rule may read it, and what it held is not
    /// kept; a total of a rule that tests a remark stayed as it was after
    /// the remark was written).
    pub(crate) fn changed_cells(&self, from: u64, to: u64, limit: usize) -> Option<FxHashMap<Box<[ElementId]>, f64>> {
        // (A transaction's copy lists its writes for its plain totals only:
        // what rules make of them is worked out whole there.)
        if self.base.is_some() {
            return None;
        }
        let mut changes = self.changes.lock();
        if changes.text_changed_since(from) {
            return None;
        }
        changes.changed(from, to, limit)
    }

    /// The numeric cells changed after version `from` up to `to`, with
    /// their values at `to` (where [`Self::changed_cells`] gives them at
    /// `from`): for a reader of an earlier version than something kept is
    /// of. A query that began before a write found the totals others had
    /// brought up to date since kept for a later version than its own,
    /// and summed each from its leaves, 15 ms for a total of 23,000 where
    /// working back from the one kept takes a fraction of one (stress
    /// finding C2). `None` as there.
    pub(crate) fn changed_cells_ahead(
        &self,
        from: u64,
        to: u64,
        limit: usize,
    ) -> Option<FxHashMap<Box<[ElementId]>, f64>> {
        if self.base.is_some() {
            return None;
        }
        // The cells, then the changes, as a write takes them: none lands
        // between what the changes list and what the cells hold.
        let cells = self.store.read();
        let mut changes = self.changes.lock();
        if changes.text_changed_since(from) {
            return None;
        }
        let mut changed = changes.changed(from, to, limit)?;
        let later = changes.replaced_after(to, &changed);
        for (k, v) in changed.iter_mut() {
            *v = later.get(k).copied().unwrap_or_else(|| cells.store.get_number(k));
        }
        Some(changed)
    }

    /// One number written to (or added in) a transaction's private copy of
    /// a cube: what `apply_writes` and `apply_increments` do for one
    /// numeric cell, without a list of one.
    pub(crate) fn apply_private_number(&self, coords: &[ElementId], n: f64, add: bool, now_ms: u64) {
        debug_assert!(self.base.is_some(), "a transaction's copy");
        self.touch(now_ms);
        // What the cell held is listed while totals are read between the
        // writes (they are brought up to date from it), and not looked up
        // otherwise.
        let wanted = self.lists_writes.load(Ordering::Relaxed);
        let old = if add || wanted { self.with_view(None, |view| view.get_number(coords)) } else { 0.0 };
        let value = if add { old + n } else { n };
        let mut cells = self.store.write();
        let version = self.next_version();
        Arc::make_mut(&mut cells.overlay).put(coords, &CellValue::Number(value));
        let mut changes = self.changes.lock();
        if !wanted {
            changes.reset(version);
        } else if !changes.record_private(version, coords, old) {
            self.lists_writes.store(false, Ordering::Relaxed);
        }
        drop(changes);
        self.data_version.store(version, Ordering::Release);
    }

    /// Applies validated leaf writes atomically with respect to readers.
    pub(crate) fn apply_writes(&self, writes: &[(Box<[ElementId]>, CellValue)], now_ms: u64) {
        self.apply_cells(writes, false, now_ms, None)
    }

    /// [`Self::apply_writes`] with the numbers sorted into a run already
    /// (see [`Self::prepare_writes`]).
    pub(crate) fn apply_prepared_writes(
        &self,
        writes: &[(Box<[ElementId]>, CellValue)],
        prepared: Option<crate::store::PreparedRun>,
        now_ms: u64,
    ) {
        self.apply_cells(writes, false, now_ms, prepared)
    }

    /// Adds the values to the cells as they are now.
    pub(crate) fn apply_increments(&self, writes: &[(Box<[ElementId]>, CellValue)], now_ms: u64) {
        self.apply_cells(writes, true, now_ms, None)
    }

    /// A large write's numbers sorted into a run before the write takes the
    /// cube's locks (a load's writers of one cube do this at once). `None`
    /// for a write written cell by cell.
    pub(crate) fn prepare_writes(&self, writes: &[(Box<[ElementId]>, CellValue)]) -> Option<crate::store::PreparedRun> {
        if self.base.is_some() || writes.len() < BULK_RUN_CELLS {
            return None;
        }
        let pairs = bulk_numbers(writes)?;
        let codec = self.store.read().store.key_codec()?;
        crate::store::PreparedRun::new(codec, &pairs)
    }

    fn apply_cells(
        &self,
        writes: &[(Box<[ElementId]>, CellValue)],
        add: bool,
        now_ms: u64,
        prepared: Option<crate::store::PreparedRun>,
    ) {
        self.touch(now_ms);
        if add && self.base.is_some() {
            // A private copy: the increments resolve against what this
            // transaction reads (only it writes the overlay).
            // (A cell incremented twice here takes both: the second is
            // added to the first, not to what the cell held before.)
            let mut resolved: Vec<(Box<[ElementId]>, CellValue)> = Vec::with_capacity(writes.len());
            let mut seen: FxHashMap<&[ElementId], usize> = FxHashMap::default();
            for (coords, v) in writes {
                match v {
                    CellValue::Number(n) => {
                        let earlier = if writes.len() > 1 { seen.get(&**coords).copied() } else { None };
                        match earlier {
                            Some(at) => {
                                if let CellValue::Number(sum) = &mut resolved[at].1 {
                                    *sum += n;
                                }
                            }
                            None => {
                                if writes.len() > 1 {
                                    seen.insert(coords, resolved.len());
                                }
                                resolved.push((
                                    coords.clone(),
                                    CellValue::Number(self.with_view(None, |view| view.get_number(coords)) + n),
                                ));
                            }
                        }
                    }
                    other => resolved.push((coords.clone(), other.clone())),
                }
            }
            return self.apply_cells(&resolved, false, now_ms, None);
        }
        let mut cells = self.store.write();
        let version = self.next_version();
        if self.base.is_some() {
            let overlay = Arc::make_mut(&mut cells.overlay);
            for (k, v) in writes {
                overlay.put(k, v);
            }
            // Overlay writes are not logged: nothing before this version
            // can be brought up to date from the log.
            self.changes.lock().reset(version);
            self.data_version.store(version, Ordering::Release);
            return;
        }
        let keep = cells.needs_prior(&self.snapshots.lock());
        let mut changes = self.changes.lock();
        let Cells { store, prior, .. } = &mut *cells;
        store.mark_written();
        // More changes than the log keeps: nothing before this version can
        // be brought up to date from it either way (recording each one only
        // to drop the oldest took a fifth of a large write).
        let logged = writes.len() <= crate::slice::CHANGE_LOG_CELLS;
        if !logged {
            changes.reset(version);
        }
        // A large write of numbers: sorted into a run at once.
        let pairs = if !add && writes.len() >= BULK_RUN_CELLS { bulk_numbers(writes) } else { None };
        if let Some(pairs) = pairs {
            let olds = match prepared {
                Some(p) => store.set_prepared_numbers(p, &pairs).or_else(|| store.set_numbers_as_run(&pairs)),
                None => store.set_numbers_as_run(&pairs),
            };
            if let Some(olds) = olds {
                if keep || logged {
                    for ((coords, n), old) in pairs.iter().zip(&olds) {
                        if keep {
                            prior.record(coords, version, CellValue::Number(*old));
                        }
                        if logged && old != n {
                            changes.record(version, coords, *old);
                        }
                    }
                }
                for (coords, value) in writes {
                    if let CellValue::String(s) = value {
                        if keep {
                            prior.record(coords, version, CellValue::String(store.get_text(coords).to_string()));
                        }
                        changes.text_changed(version);
                        store.set_text(coords, s)
                    }
                }
                return self.applied(cells, changes, version);
            }
        }
        for (coords, value) in writes {
            match value {
                CellValue::Number(n) => {
                    let n = if add { store.get_number(coords) + *n } else { *n };
                    let old = store.set_number(coords, n);
                    if keep {
                        prior.record(coords, version, CellValue::Number(old));
                    }
                    if logged && old != n {
                        changes.record(version, coords, old);
                    }
                }
                CellValue::String(s) => {
                    if keep {
                        prior.record(coords, version, CellValue::String(store.get_text(coords).to_string()));
                    }
                    changes.text_changed(version);
                    store.set_text(coords, s)
                }
            }
        }
        self.applied(cells, changes, version);
    }

    /// The end of a write: the version published, the buffer frozen when
    /// full, merges and a filter rebuild started when due.
    fn applied(
        &self,
        mut cells: crate::striped::WriteGuard<'_, Cells>,
        changes: parking_lot::MutexGuard<'_, crate::slice::RecentChanges>,
        version: u64,
    ) {
        // Readers that would keep more replaced values than this get copies
        // of their own.
        if cells.prior.len() >= PRIOR_FREEZE_CELLS.load(Ordering::Relaxed) {
            let registered = self.snapshots.lock();
            cells.freeze_readers(&registered);
        }
        let store = &mut cells.store;
        self.data_version.store(version, Ordering::Release);
        store.freeze_full();
        let due = store.merge_due();
        let filter_due = store.filter_rebuild_due();
        drop(changes);
        drop(cells);
        if self.kernel_held.load(Ordering::Relaxed) && self.kernel_held.swap(false, Ordering::Relaxed) {
            *self.kernel_cells.lock() = None;
        }
        if due {
            self.start_merge_worker();
        }
        if filter_due {
            // One pass over every key, on a copy (runs shared), installed
            // with the keys written meanwhile.
            let cells = self.store.clone();
            let spawned = std::thread::Builder::new().name("saltydb-filter".into()).spawn(move || {
                let copy = cells.read().store.clone();
                let built = crate::store::CellStore::rebuild_filter_on(&copy);
                cells.write().store.install_filter(built);
            });
            if spawned.is_err() {
                self.store.write().store.install_filter(None);
            }
        }
        // Merges run on a background worker that installs its results and
        // keeps going while merges are due, so no reader or writer waits.
    }

    /// Starts a merge worker unless MERGE_WORKERS run already; it merges
    /// while merges are due (everything, once the store has been idle for
    /// the idle time).
    fn start_merge_worker(&self) {
        let mut n = self.merging.load(Ordering::Acquire);
        while n < MERGE_WORKERS {
            match self.merging.compare_exchange(n, n + 1, Ordering::AcqRel, Ordering::Acquire) {
                Err(now) => n = now,
                Ok(_) => {
                    let (cells, merging) = (self.store.clone(), self.merging.clone());
                    let spawned = std::thread::Builder::new().name("saltydb-merge".into()).spawn(move || loop {
                        let job = {
                            let mut c = cells.write();
                            let idle = c.store.idle_for() >= idle_merge();
                            c.store.merge_job(idle)
                        };
                        let Some(job) = job else {
                            merging.fetch_sub(1, Ordering::AcqRel);
                            break;
                        };
                        let run = job.run();
                        cells.write().store.complete_merge(job, run);
                    });
                    if spawned.is_err() {
                        self.merging.fetch_sub(1, Ordering::AcqRel);
                    }
                    break;
                }
            }
        }
    }

    /// After a large write has landed: what it left in the buffer is sorted
    /// into a run now. A load ends with up to a buffer of cells unsorted,
    /// and every scan of a part of the cube walks all of them until the
    /// store has been idle long enough to be tidied: the first queries
    /// after a load, which come at once, took three to five times as long
    /// as the same queries half a minute later.
    pub(crate) fn settle(&self) {
        if self.base.is_some() {
            return;
        }
        let due = {
            let mut c = self.store.write();
            c.store.freeze_settled();
            c.store.merge_due()
        };
        if due {
            self.start_merge_worker();
        }
    }

    /// Merges the runs into one before returning (measurements).
    #[doc(hidden)]
    pub fn compact_now(&self) {
        if self.base.is_some() {
            return;
        }
        let mut c = self.store.write();
        while let Some(job) = c.store.merge_all_job() {
            let run = job.run();
            c.store.complete_merge(job, run);
        }
    }

    /// Merges every run (and the buffer) into one, which leaves out the
    /// cells removed, without holding the store while the merge runs:
    /// readers and writers go on (cells written meanwhile stay in the
    /// buffer). Waits for a merge in flight first. Gives whether it merged.
    pub fn merge_all(&self) -> bool {
        if self.base.is_some() {
            return false;
        }
        let mut merged = false;
        loop {
            let job = {
                let mut c = self.store.write();
                let job = c.store.merge_all_job();
                if job.is_none() && !c.store.merging() {
                    return merged;
                }
                job
            };
            let Some(job) = job else {
                // (A worker holds runs: they come back merged.)
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let bottom = job.is_bottom();
            let run = job.run();
            if self.store.write().store.complete_merge(job, run) {
                merged = true;
                if bottom {
                    return true;
                }
            }
        }
    }

    /// Merges the runs of a store idle for the idle time down to one, in the
    /// background (called by the maintenance thread).
    pub fn compact_if_idle(&self) {
        if self.base.is_some() {
            return;
        }
        let due = {
            let c = self.store.read();
            c.store.idle_for() >= idle_merge() && c.store.idle_merge_due()
        };
        if due {
            self.start_merge_worker();
        }
    }

    /// Stores the cells of an idle store in hierarchy order when the order
    /// they are in scatters the leaves of consolidations: the leaves under
    /// a consolidated element then lie next to each other in the keys, and
    /// a consolidation reads a few stretches of the store instead of
    /// seeking for every leaf. Called by the maintenance thread; the work
    /// runs in the background and gives way to writes. `dimension` looks
    /// a dimension up by name.
    pub fn relayout_if_due(&self, dimension: impl Fn(&str) -> Option<Arc<Dimension>>) {
        if self.base.is_some() || self.relaying.load(Ordering::Acquire) || self.merging.load(Ordering::Acquire) > 0 {
            return;
        }
        let current = {
            let c = self.store.read();
            let s = &c.store;
            if !s.is_narrow()
                || s.numeric_len() < RELAYOUT_MIN_CELLS
                || s.idle_for() < idle_merge()
                || s.idle_merge_due()
                || s.relayout_pending()
            {
                return;
            }
            s.layout().cloned()
        };
        let Some(dims) = self.dimensions.iter().map(|d| dimension(d)).collect::<Option<Vec<_>>>() else { return };
        let versions: Vec<u64> = dims.iter().map(|d| d.version()).collect();
        if *self.layout_checked.lock() == versions {
            return;
        }
        let mut due = false;
        let tables: Vec<Vec<ElementId>> = dims
            .iter()
            .enumerate()
            .map(|(p, d)| {
                let (order, leaves) = hierarchy_order(d);
                // Leaves next to each other in the hierarchy that are not
                // neighbours among the leaves as the keys order them now.
                let ord = |id: ElementId| current.as_ref().map_or(id, |l| l.ord_of(p, id));
                let mut by_ord: Vec<u32> = (0..leaves as u32).collect();
                by_ord.sort_unstable_by_key(|&i| ord(order[i as usize]));
                let mut rank = vec![0u32; leaves];
                for (r, &i) in by_ord.iter().enumerate() {
                    rank[i as usize] = r as u32;
                }
                let breaks = rank.windows(2).filter(|w| w[1] != w[0] + 1).count();
                if breaks >= RELAYOUT_MIN_BREAKS && breaks * 8 > leaves {
                    due = true;
                    order
                } else {
                    current.as_ref().map(|l| l.tables()[p].to_vec()).unwrap_or_default()
                }
            })
            .collect();
        if !due {
            *self.layout_checked.lock() = versions;
            return;
        }
        if self.relaying.swap(true, Ordering::AcqRel) {
            return;
        }
        let (cells, relaying, checked) = (self.store.clone(), self.relaying.clone(), self.layout_checked.clone());
        let work = {
            let relaying = relaying.clone();
            move || {
                let job = cells.write().store.relayout_job(tables);
                let settled = match job {
                    // The store cannot take the order: not again until the
                    // dimensions change.
                    None => true,
                    Some(job) => {
                        let built = job.run();
                        cells.write().store.complete_relayout(job, built)
                    }
                };
                if settled {
                    *checked.lock() = versions;
                }
                relaying.store(false, Ordering::Release);
            }
        };
        if std::thread::Builder::new().name("saltydb-relayout".into()).spawn(work).is_err() {
            relaying.store(false, Ordering::Release);
        }
    }

    /// Gives the keys of a large store wider fields before a dimension
    /// outgrows them (see `CellStore::widen_job`): the runs are written
    /// again in the background while the cube is read and written, where a
    /// write that overflows a field has them written again under the
    /// cube's lock. Called by the maintenance thread.
    pub fn widen_if_due(&self, dimension: impl Fn(&str) -> Option<Arc<Dimension>>) {
        self.widen_ahead(dimension, crate::store::WIDEN_AHEAD_CELLS, true);
    }

    /// As [`Self::widen_if_due`], for stores of `min_cells` or more, in
    /// the background or before returning. Whether a job was started.
    #[doc(hidden)]
    pub fn widen_ahead(
        &self,
        dimension: impl Fn(&str) -> Option<Arc<Dimension>>,
        min_cells: usize,
        background: bool,
    ) -> bool {
        if self.base.is_some() || self.relaying.load(Ordering::Acquire) {
            return false;
        }
        let Some(dims) = self.dimensions.iter().map(|d| dimension(d)).collect::<Option<Vec<_>>>() else { return false };
        let caps: Vec<usize> = dims.iter().map(|d| d.id_capacity()).collect();
        if !self.store.read().store.widen_due(&caps, min_cells) || self.relaying.swap(true, Ordering::AcqRel) {
            return false;
        }
        let (cells, relaying) = (self.store.clone(), self.relaying.clone());
        let work = {
            let relaying = relaying.clone();
            move || {
                let job = cells.write().store.widen_job(&caps, min_cells);
                if let Some(job) = job {
                    let started = std::time::Instant::now();
                    let built = job.run();
                    let done = cells.write().store.complete_widen(job, built);
                    tracing::info!(
                        done,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "cell store given wider keys ahead of need"
                    );
                }
                relaying.store(false, Ordering::Release);
            }
        };
        if !background {
            work();
        } else if std::thread::Builder::new().name("saltydb-widen".into()).spawn(work).is_err() {
            relaying.store(false, Ordering::Release);
        }
        true
    }

    /// The bits of each position of the store's keys (tests).
    #[doc(hidden)]
    pub fn key_bits(&self) -> Vec<u8> {
        self.store.read().store.key_bits().map(<[u8]>::to_vec).unwrap_or_default()
    }

    pub(crate) fn purge(&self, pos: usize, dead: &[ElementId]) {
        let mut cells = self.store.write();
        let version = self.next_version();
        if let Some(base) = &self.base {
            // Remove the base's cells of those elements in the overlay.
            let dead: rustc_hash::FxHashSet<ElementId> = dead.iter().copied().collect();
            let frozen = cells.frozen.clone();
            let overlay = Arc::make_mut(&mut cells.overlay);
            overlay.clear_where(|k| dead.contains(&k[pos]));
            let b = base.store.read();
            let under: &CellStore = frozen.as_deref().unwrap_or(&b.store);
            let mut region: Vec<Option<Vec<ElementId>>> = vec![None; under.arity()];
            let mut ids: Vec<ElementId> = dead.iter().copied().collect();
            ids.sort_unstable();
            region[pos] = Some(ids);
            under.for_each_number_in(&region, |k, _| overlay.insert_if_absent(k, CellValue::Number(0.0)));
            under.for_each_text(|k, _| {
                if dead.contains(&k[pos]) {
                    overlay.insert_if_absent(k, CellValue::String(String::new()));
                }
            });
            self.changes.lock().reset(version);
            self.data_version.store(version, Ordering::Release);
            return;
        }
        let snapshots = cells.needs_prior(&self.snapshots.lock());
        let Cells { store, prior, .. } = &mut *cells;
        if dead.is_empty() {
            return;
        }
        // The cells of those elements, found by a scan of their part of the
        // store (the runs are searched by key range), and cleared as
        // writes of zero are: a cube none of whose cells uses the elements
        // is left as it is, and one that has some is not rewritten for
        // them. (Every deleted element used to cost every cube over its
        // dimension three passes over all its cells and a rewrite.)
        let mut region: Vec<Option<Vec<ElementId>>> = vec![None; store.arity()];
        let mut ids = dead.to_vec();
        ids.sort_unstable();
        ids.dedup();
        let of_dead: rustc_hash::FxHashSet<ElementId> = ids.iter().copied().collect();
        region[pos] = Some(ids);
        let mut numbers: Vec<(Box<[ElementId]>, f64)> = Vec::new();
        store.for_each_number_in(&region, |k, v| numbers.push((k.into(), v)));
        let mut texts: Vec<(Box<[ElementId]>, String)> = Vec::new();
        store.for_each_text(|k, v| {
            if of_dead.contains(&k[pos]) {
                texts.push((k.into(), v.to_string()));
            }
        });
        if numbers.is_empty() && texts.is_empty() {
            return;
        }
        {
            let mut changes = self.changes.lock();
            for (k, v) in &numbers {
                if snapshots {
                    prior.record(k, version, CellValue::Number(*v));
                }
                changes.record(version, k, *v);
            }
        }
        if !texts.is_empty() {
            self.changes.lock().text_changed(version);
        }
        for (k, v) in texts {
            store.set_text(&k, "");
            // (Kept only for a reader: it was kept, and never let go, with
            // none.)
            if snapshots {
                prior.record(&k, version, CellValue::String(v));
            }
        }
        store.mark_written();
        for (k, _) in &numbers {
            store.set_number(k, 0.0);
        }
        self.data_version.store(version, Ordering::Release);
    }

    /// Runs `f` on the cells as of the version this thread reads.
    /// The cells as of the current snapshot, held without the cells' lock.
    pub(crate) fn detached_view(&self) -> crate::store::DetachedView {
        let at = self.snapshot_version();
        self.with_view(at, |v| v.detach())
    }

    /// The cells this thread reads, held without the cells' lock, and
    /// their version.
    pub(crate) fn detached_view_at(&self) -> (u64, crate::store::DetachedView) {
        let at = self.snapshot_version();
        self.with_view(at, |v| (at.unwrap_or_else(|| self.data_version()), v.detach()))
    }

    /// Stored numeric cells as this thread reads them (a count, cheap).
    pub(crate) fn numeric_len(&self) -> usize {
        let at = self.snapshot_version();
        self.with_view(at, |v| v.numeric_len())
    }

    /// Visits the stored numbers of a region, on the cores other scans
    /// leave free where the store can be scanned in parts: each thread
    /// with a state of its own (`make`), given back when the scan is done,
    /// one of them where one thread did it all. The order cells are met in
    /// is not the keys': for what does not depend on it.
    pub(crate) fn scan_numbers<W: Send>(
        &self,
        region: &[Option<Vec<ElementId>>],
        make: impl Fn() -> W + Sync,
        each: impl Fn(&mut W, &[ElementId], f64) + Sync,
    ) -> Vec<W> {
        self.with_store(|store| {
            let Some(base) = store.plain() else {
                let mut w = make();
                store.for_each_number_in(region, |k, v| each(&mut w, k, v));
                return vec![w];
            };
            let cores = crate::numa::cores();
            let busy = SCANNING.load(Ordering::Relaxed);
            let threads = cores.saturating_sub(busy).clamp(MIN_SCAN_THREADS.min(cores), cores);
            let tasks = base.scan_tasks(threads * 4, region);
            let spanned: usize = tasks.iter().map(|t| t.cells()).sum();
            let threads = threads.min(spanned / CELLS_PER_SCAN_THREAD);
            if threads <= 1 || tasks.len() <= 2 {
                let mut w = make();
                for task in tasks {
                    base.scan_task(task, region, &mut |k, v| each(&mut w, k, v));
                }
                return vec![w];
            }
            SCANNING.fetch_add(threads, Ordering::Relaxed);
            struct Done(usize);
            impl Drop for Done {
                fn drop(&mut self) {
                    SCANNING.fetch_sub(self.0, Ordering::Relaxed);
                }
            }
            let _done = Done(threads);
            let next = std::sync::atomic::AtomicUsize::new(0);
            crate::par::scope(|s| {
                let workers: Vec<_> = (0..threads)
                    .map(|_| {
                        crate::par::spawn(s, || {
                            let mut w = make();
                            loop {
                                let i = next.fetch_add(1, Ordering::Relaxed);
                                let Some(&task) = tasks.get(i) else { break };
                                base.scan_task(task, region, &mut |k, v| each(&mut w, k, v));
                            }
                            w
                        })
                    })
                    .collect();
                workers.into_iter().map(|w| w.join().expect("scan thread")).collect()
            })
        })
    }

    pub fn with_store<R>(&self, f: impl FnOnce(&StoreView<'_>) -> R) -> R {
        let at = self.snapshot_version();
        // Large stores are scanned without the cells' lock (writers carry on).
        match self.with_view(at, |v| (v.numeric_len() >= DETACH_CELLS).then(|| v.detach())) {
            Some(d) => f(&d.view()),
            None => self.with_view(at, f),
        }
    }

    pub(crate) fn rule_cache_get(&self, generation: u64, stamp: u64, coords: &[ElementId]) -> Option<f64> {
        let hit = self.rule_cache.read(coords, |c| c.get((generation, stamp), coords)).flatten();
        if hit.is_some() {
            self.used();
        }
        hit
    }

    /// What the rule cache holds of each of several cells.
    pub(crate) fn rule_cache_get_many(&self, generation: u64, stamp: u64, cells: &[&[ElementId]]) -> Vec<Option<f64>> {
        // (Every stripe read once, shared with other readers.)
        let kept = self.rule_cache.reader();
        let out: Vec<Option<f64>> = cells.iter().map(|c| kept.get(c, |m| m.get((generation, stamp), c))).collect();
        drop(kept);
        if out.iter().any(Option::is_some) {
            self.used();
        }
        out
    }

    pub(crate) fn rule_cache_put_many<'a>(
        &self,
        generation: u64,
        stamp: u64,
        cells: impl Iterator<Item = (&'a [ElementId], f64)>,
    ) {
        // (A stripe's lock taken once for all its cells, in batches: other
        // readers of the stripe wait no longer than one batch.)
        let limit = crate::striped::share(self.cache_limit);
        let mut cells = cells.peekable();
        while cells.peek().is_some() {
            let part = cells.by_ref().take(RULE_CACHE_BATCH);
            self.rule_cache.write_many(part, |c, k, v| c.put((generation, stamp), k, v, limit));
        }
        self.used();
    }

    /// A total of the cube's stored cells that rule kernels summed at
    /// `state` (structure, data version), if one is kept. Not with the
    /// consolidations a read of the cube keeps: a kernel adds the leaves up
    /// in an order of its own, and either taking the other's value could
    /// differ from what it gave before in the last digit. (A grid of 58,400
    /// rule cells each reading a window of 31 days of a cube without rules
    /// summed every window again whenever it was read: 45 ms each time.)
    pub(crate) fn stored_sum(&self, state: (u64, u64), coords: &[ElementId]) -> Option<f64> {
        let hit = self.stored_sums.read(coords, |c| c.get(state, coords)).flatten();
        if hit.is_some() {
            self.used();
        }
        hit
    }

    /// Keeps totals of the cube's stored cells that rule kernels summed at
    /// `state` (see `stored_sum`), within the limit of the cube's caches.
    pub(crate) fn keep_stored_sums<'a>(&self, state: (u64, u64), cells: impl Iterator<Item = (&'a [ElementId], f64)>) {
        // (Not what a transaction or a sandbox sees: its versions are its
        // own, and no one else reads them.)
        if is_private_version(state.1) {
            return;
        }
        // (An eighth of what the cube's other caches may hold each: these
        // are the small totals rule cells read, a grid's worth, and a whole
        // allowance more would let what each cube keeps grow by half.)
        let limit = crate::striped::share(self.cache_limit / 8);
        let mut cells = cells.peekable();
        while cells.peek().is_some() {
            let part = cells.by_ref().take(RULE_CACHE_BATCH);
            self.stored_sums.write_many(part, |c, k, v| c.put(state, k, v, limit));
        }
        self.used();
    }

    /// Totals remembered by the rule cache.
    pub(crate) fn rule_cache_len(&self) -> usize {
        self.rule_cache.sum(Versioned::len)
    }

    pub(crate) fn rule_cache_put(&self, generation: u64, stamp: u64, coords: &[ElementId], value: f64) {
        let limit = crate::striped::share(self.cache_limit);
        self.rule_cache.write(coords, |c| c.put((generation, stamp), coords, value, limit));
        self.used();
    }

    /// The cube's caches were used now (see `used_tick`).
    fn used(&self) {
        let now = CACHE_TICK.load(Ordering::Relaxed);
        if self.used_tick.load(Ordering::Relaxed) != now {
            self.used_tick.store(now, Ordering::Relaxed);
        }
    }

    /// When the cube's caches were last used (a tick of the cache clock; 0:
    /// never).
    pub fn kept_used(&self) -> u64 {
        self.used_tick.load(Ordering::Relaxed)
    }

    /// Charges the time of a read of the cube to what its caches cost
    /// (until the guard is dropped).
    pub(crate) fn charging(&self) -> Charging<'_> {
        Charging {
            cost: &self.kept_cost_ns,
            began: std::time::Instant::now(),
            outer_inner: INNER_READS_NS.with(|c| c.replace(0)),
        }
    }

    /// About what the cube's caches would take to work out again: the time
    /// reads of the cube have taken since they were last let go, less the
    /// reads of other cubes inside them. (Reads answered from the caches
    /// add little; the first reads that filled them, most of it.)
    pub fn kept_cost(&self) -> std::time::Duration {
        std::time::Duration::from_nanos(self.kept_cost_ns.load(Ordering::Relaxed))
    }

    /// About how many bytes the cube's caches hold: consolidations and rule
    /// totals kept (as last computed, to bring up to date, and by state),
    /// slices and what rule kernels left (memory audit 1, 2, 8).
    pub fn kept_bytes(&self) -> usize {
        self.kept_parts().iter().map(|(_, b)| b).sum()
    }

    /// What each kind of the cube's caches holds, in bytes (measurements).
    #[doc(hidden)]
    pub fn kept_parts(&self) -> [(&'static str, usize); 7] {
        // (Worked out from the maps' capacities and the cube's arity, each
        // key a cell's coordinates: no entry is visited. A flat 90 bytes an
        // entry said 1.2 to 3.2 times what the caches held.)
        let arity = self.dimensions.len();
        let latest = self.latest.bytes(|l| l.bytes(arity));
        [
            ("consolidations", self.cache.bytes(|c| c.bytes(arity))),
            ("rule consolidations", self.rule_cache.bytes(|c| c.bytes(arity))),
            ("stored sums", self.stored_sums.bytes(|c| c.bytes(arity))),
            ("kept totals", latest),
            ("kept rule totals", self.rule_latest.bytes(|l| l.bytes(arity))),
            ("slices", self.slices.lock().bytes(arity)),
            ("kernel cells", crate::rules::kept_cells_bytes(&self.kernel_cells.lock(), arity)),
        ]
    }

    /// Lets every cache of the cube go (they are worked out again as they
    /// are asked for).
    pub fn drop_kept(&self) {
        self.cache.clear();
        self.rule_cache.clear();
        self.stored_sums.clear();
        // (Emptied maps keep their tables: replaced, they let them go. A
        // cube told to give its caches up kept the tables of its kept
        // totals, some 60 MB for a million of them.)
        self.latest.clear();
        self.rule_latest.clear();
        *self.slices.lock() = crate::slice::SliceCache::default();
        *self.kernel_cells.lock() = None;
        self.kept_cost_ns.store(0, Ordering::Relaxed);
    }

    /// A transaction-private cube: same definition and cells, and fresh
    /// caches. Its writes are kept in an overlay over `base` (no copy of the
    /// base's cells) and never reach the base. The transaction owns the base
    /// meanwhile, so the base does not change under it.
    pub(crate) fn private_copy(base: &Arc<Cube>) -> Cube {
        let caps = vec![1; base.dimensions.len()];
        let mut c = Cube::new(&base.name, base.dimensions.clone(), &caps, base.cache_limit, base.created_ms);
        // (Written cell by cell by its one transaction: a lock of one stripe,
        // not a lock per stripe for every cell.)
        c.store = Arc::new(ReadMostly::new(Cells::empty(base.dimensions.len(), &caps), false));
        let base_cube = base.clone();
        let base = &*base_cube;
        c.attribute_dimension = base.attribute_dimension.clone();
        c.set_times(base.created_ms, base.data_updated_ms());
        c.set_shard(base.shard());
        c.base = Some(base_cube.clone());
        // (A version of its own from the start, and nothing before it to be
        // brought up to date from.)
        let version = c.next_version();
        *c.data_version.get_mut() = version;
        c.changes.get_mut().reset(version);
        c
    }

    /// A sandbox's overlay over `base`, and the base version it reads: a
    /// private copy over the base's cells as they are now (the store
    /// frozen: its runs shared, its recent writes copied). A sandbox's
    /// readers hold its overlay for a whole query: over the base as it is
    /// at each read, a query saw base writes land halfway through it
    /// (totals of one state, leaves of the next). A newer base gets a new
    /// overlay.
    pub(crate) fn frozen_private_copy(base: &Arc<Cube>) -> (Cube, u64) {
        let c = Cube::private_copy(base);
        let (frozen, version) = {
            // (The version is published under the cells' lock: it is the
            // version of the cells copied.)
            let b = base.store.read();
            (Arc::new(b.store.clone()), base.data_version())
        };
        c.store.write().frozen = Some(frozen);
        (c, version)
    }

    /// Another private copy over the same base (frozen as this one's is)
    /// holding this one's writes so far, shared until either is written:
    /// a sandbox's overlay brought up to date for new readers while readers
    /// of this one go on reading it as it was.
    pub(crate) fn private_fork(&self) -> Cube {
        let base = self.base.as_ref().expect("a private copy");
        let c = Cube::private_copy(base);
        {
            let from = self.store.read();
            let mut to = c.store.write();
            to.overlay = from.overlay.clone();
            to.frozen = from.frozen.clone();
        }
        c
    }

    /// A transaction-private cube that shows none of the cube's cells (the
    /// transaction cleared it): an overlay over an empty cube, so nothing is
    /// held per cell cleared.
    pub(crate) fn private_cleared(original: &Arc<Cube>) -> Cube {
        let caps = vec![1; original.dimensions.len()];
        let mut empty =
            Cube::new(&original.name, original.dimensions.clone(), &caps, original.cache_limit, original.created_ms);
        empty.attribute_dimension = original.attribute_dimension.clone();
        empty.set_times(original.created_ms, original.data_updated_ms());
        empty.set_shard(original.shard());
        *empty.data_version.get_mut() = original.data_version() + 1;
        Cube::private_copy(&Arc::new(empty))
    }

    /// Empties the cube: every stored number and string goes. Readers of
    /// open snapshots keep what they read (the cells are remembered for
    /// them); otherwise nothing is held or written per cell.
    pub(crate) fn clear_cells(&self, now_ms: u64) {
        debug_assert!(self.base.is_none(), "a transaction's copy is replaced, not cleared");
        self.touch(now_ms);
        let mut cells = self.store.write();
        let version = self.data_version() + 1;
        if cells.store.numeric_len() == 0 && cells.store.text_len() == 0 {
            return;
        }
        // Readers of open snapshots get the cells as they are now, a copy
        // sharing the runs (every cell was kept for them as a replaced value,
        // ~110 to 150 bytes each).
        let registered = self.snapshots.lock();
        if cells.needs_prior(&registered) {
            cells.freeze_readers(&registered);
        }
        drop(registered);
        let store = &mut cells.store;
        *store = store.emptied();
        self.changes.lock().reset(version);
        self.data_version.store(version, Ordering::Release);
    }

    /// A private copy's writes so far, as cell writes.
    pub(crate) fn overlay_writes(&self) -> Vec<crate::ops::CellWrite> {
        let cells = self.store.read();
        let numbers = cells
            .overlay
            .numbers()
            .map(|(k, n)| crate::ops::CellWrite { coords: k.to_vec(), value: CellValue::Number(n) });
        let texts = cells
            .overlay
            .texts()
            .map(|(k, s)| crate::ops::CellWrite { coords: k.to_vec(), value: CellValue::String(s.to_string()) });
        numbers.chain(texts).collect()
    }

    /// Takes a private copy's writes out of it (the transaction commits).
    pub(crate) fn take_overlay(&self) -> Overlay {
        Arc::unwrap_or_clone(std::mem::take(&mut self.store.write().overlay))
    }

    /// This cube (name, dimensions, creation time) over the cells of
    /// `from`, on `from`'s shard: the two share one store from here on (a
    /// cube move; see `Op::MoveCube`).
    pub(crate) fn adopting(&self, from: &Cube) -> Cube {
        debug_assert!(self.base.is_none() && from.base.is_none());
        let mut c = Cube::new(
            &self.name,
            self.dimensions.clone(),
            &vec![1; self.dimensions.len()],
            self.cache_limit,
            self.created_ms,
        );
        c.attribute_dimension = self.attribute_dimension.clone();
        c.set_times(self.created_ms, from.data_updated_ms().max(self.data_updated_ms()));
        c.set_shard(from.shard());
        c.store = from.store.clone();
        *c.data_version.get_mut() = from.data_version().max(self.data_version()) + 1;
        c.merging = from.merging.clone();
        c.layout_checked = from.layout_checked.clone();
        c.relaying = from.relaying.clone();
        c.moved = self.moved.clone();
        c
    }

    /// Stored cells `start..start + limit` in the store's order (a cube
    /// move copies a cube page by page; the cube is owned meanwhile, so the
    /// order holds). The pages come from one scan of the cells as they
    /// were when the first page was asked for: a page that follows the one
    /// before it is the next of that scan (each page used to scan the
    /// store from its beginning, the square of the cube's size over a
    /// move); any other page starts a scan and reads up to it.
    pub fn stored_cells_page(&self, start: usize, limit: usize) -> crate::Result<Vec<crate::ops::CellWrite>> {
        let limit = limit.max(1);
        let mut held = self.pages.lock();
        if !held.as_ref().is_some_and(|s| s.next == start && s.limit == limit) {
            let at = self.snapshot_version();
            let cells = self.with_view(at, |v| v.detach());
            let mut scan = CellPages::over(cells, limit);
            while scan.next < start {
                if scan.page()?.is_empty() {
                    break;
                }
            }
            if scan.next != start {
                return Ok(Vec::new());
            }
            *held = Some(scan);
        }
        let page = held.as_mut().expect("set above").page();
        if !matches!(&page, Ok(p) if !p.is_empty()) {
            *held = None;
        }
        page
    }

    pub fn clone_store(&self) -> CellStore {
        debug_assert!(self.base.is_none(), "private cubes are never copied");
        self.store.read().store.image_copy()
    }

    /// Replaces every cell (snapshot readers then see the new cells).
    pub(crate) fn load_store(&self, mut store: CellStore) {
        store.compact();
        let _applying = Applying::begin();
        let mut cells = self.store.write();
        cells.store = store;
        cells.prior.clear();
        let v = self.data_version.fetch_add(1, Ordering::AcqRel) + 1;
        self.changes.lock().reset(v);
    }
}

/// Where the versions of private copies of cubes start (see
/// [`Cube::next_version`]): above any number of writes a cube sees.
const PRIVATE_VERSIONS_FROM: u64 = 1 << 62;
/// Versions a private copy is given at a time (a process writes its copy
/// cell by cell: one counter for all would be fought over).
const PRIVATE_VERSIONS_AT_ONCE: u64 = 1 << 16;
static PRIVATE_VERSIONS: AtomicU64 = AtomicU64::new(PRIVATE_VERSIONS_FROM);

/// The next cube's `instance`.
static INSTANCES: AtomicU64 = AtomicU64::new(1);

/// Whether a version is a private copy's (a transaction's or a sandbox's
/// view of a cube).
pub(crate) fn is_private_version(version: u64) -> bool {
    version >= PRIVATE_VERSIONS_FROM
}

/// A consolidation of a cube with rules as last computed: for one rules
/// structure, one version of the cube and of the cubes its rules lead to.
/// The consolidations of a cube with rules as last computed, and the
/// versions of the cubes its rules read that the last of them was of.
#[derive(Default)]
pub(crate) struct RuleLatests {
    map: crate::keymap::KeyMap<RuleLatest>,
    deps: Option<Arc<[u64]>>,
}

impl RuleLatests {
    /// Bytes held, for keys of `arity` elements. (The dependencies an
    /// entry names are the map's own, shared.)
    fn bytes(&self, arity: usize) -> usize {
        self.map.bytes(arity) + self.deps.as_ref().map_or(0, |d| 16 + d.len() * 8)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RuleLatest {
    pub structure: u64,
    pub version: u64,
    pub deps: Arc<[u64]>,
    /// Its sum, with the digits it keeps beyond its value.
    pub sum: Sum,
    /// Times brought up to date since it was computed from its leaves.
    pub updates: u32,
}

/// Single consolidations kept per cube to be brought up to date.
const LATEST_ENTRIES: usize = 1 << 16;
/// Most changed cells a single consolidation is brought up to date from.
pub(crate) const LATEST_CHANGES: usize = 4096;
/// Merge workers per cube: while one rewrites a large run, another keeps
/// the small runs of recent writes few.
const MERGE_WORKERS: usize = 2;
/// A store without writes for this many milliseconds merges its runs into one.
static IDLE_MERGE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(30_000);

/// Writes of at least this many numbers are sorted into a run at once (see
/// `CellStore::set_numbers_as_run`).
const BULK_RUN_CELLS: usize = 1 << 16;

/// The numbers of a write that has at least BULK_RUN_CELLS of them.
fn bulk_numbers(writes: &[(Box<[ElementId]>, CellValue)]) -> Option<Vec<(&[ElementId], f64)>> {
    let pairs: Vec<(&[ElementId], f64)> = writes
        .iter()
        .filter_map(|(k, v)| match v {
            CellValue::Number(n) => Some((&**k, *n)),
            CellValue::String(_) => None,
        })
        .collect();
    (pairs.len() >= BULK_RUN_CELLS).then_some(pairs)
}

/// Stores from this many numeric cells on are keyed in hierarchy order.
const RELAYOUT_MIN_CELLS: usize = 1 << 16;
/// A position is given a new element order from this many breaks on (and
/// when more than an eighth of its leaves start one).
const RELAYOUT_MIN_BREAKS: usize = 64;

/// The element ids of a dimension in the order a store keys them: the
/// leaves in the order the default hierarchy lists them under its
/// consolidations (a leaf under several parents where it comes first),
/// then every other id. Also returns the number of those leaves.
fn hierarchy_order(d: &Dimension) -> (Vec<ElementId>, usize) {
    let cap = d.id_capacity();
    let mut placed = vec![false; cap];
    let mut order = Vec::with_capacity(cap);
    if let Some(h) = d.default_hierarchy() {
        let mut visited = vec![false; cap];
        let mut stack: Vec<ElementId> = h.roots().collect();
        stack.reverse();
        while let Some(id) = stack.pop() {
            let Some(seen) = visited.get_mut(id as usize) else { continue };
            if std::mem::replace(seen, true) {
                continue;
            }
            let kids = h.children(id);
            if kids.is_empty() {
                placed[id as usize] = true;
                order.push(id);
            } else {
                stack.extend(kids.iter().rev().map(|k| k.0));
            }
        }
    }
    let leaves = order.len();
    order.extend((0..cap as ElementId).filter(|&i| !placed[i as usize]));
    (order, leaves)
}

fn idle_merge() -> std::time::Duration {
    std::time::Duration::from_millis(IDLE_MERGE_MS.load(Ordering::Relaxed))
}

/// Sets how long a store stays idle before its runs merge into one (tests).
#[doc(hidden)]
pub fn set_idle_merge_ms(ms: u64) {
    IDLE_MERGE_MS.store(ms, Ordering::Relaxed);
}
/// Times a consolidation is brought up to date before it is computed from
/// its leaves again (differences add rounding errors).
pub(crate) const LATEST_UPDATES: u32 = 1024;

/// A leaf cell's term in a consolidation with these leaf weights per
/// dimension: its value times its weight at every position, multiplied in
/// turn as a slice's sums and `enumerate` do it, so the term taken away for
/// a cell that changed is the term that was added for it (`None`: not one
/// of its leaves).
fn leaf_term(weights: &[LeafWeights], key: &[ElementId], value: f64) -> Option<f64> {
    let mut x = value;
    for (ws, e) in weights.iter().zip(key) {
        x *= ws.weight_of(*e)?;
    }
    Some(x)
}

/// The weight of a leaf cell in a consolidation with these leaf weights per
/// dimension (`None`: it is not one of its leaves).
pub(crate) fn leaf_weight(weights: &[LeafWeights], key: &[ElementId]) -> Option<f64> {
    let mut w = 1.0;
    for (ws, e) in weights.iter().zip(key) {
        w *= ws.weight_of(*e)?;
    }
    Some(w)
}

/// Whether a consolidation is computed by looking its leaf combinations up
/// one by one (few of them) rather than by a scan.
fn enumerates(dims: &[Arc<Dimension>], coords: &[ElementId]) -> bool {
    let mut combos: u128 = 1;
    for (d, &c) in dims.iter().zip(coords) {
        let n = d.leaf_weights(c).len() as u128;
        if n == 0 {
            return true;
        }
        combos = combos.saturating_mul(n);
    }
    combos <= ENUMERATE_LIMIT
}

/// How a consolidation is summed.
enum Summing {
    /// It has no leaves.
    Nothing,
    /// Its leaf combinations (so many) are looked up one by one.
    Lookups(Vec<LeafWeights>, u128),
    /// The stretch of the store its leaves span (so many cells) is scanned.
    Scan(crate::slice::Slice, Vec<Option<Vec<ElementId>>>, usize),
}

/// Looking every leaf combination of a consolidation up, or scanning the
/// stretch of the store its leaves span: whichever is less work.
fn summing(store: &StoreView<'_>, dims: &[Arc<Dimension>], coords: &[ElementId]) -> Summing {
    let weights: Vec<LeafWeights> = dims.iter().zip(coords).map(|(d, &c)| d.leaf_weights(c)).collect();
    if weights.iter().any(|w| w.is_empty()) {
        return Summing::Nothing;
    }
    let combos = weights.iter().fold(1u128, |acc, w| acc.saturating_mul(w.len() as u128));
    if combos <= ENUMERATE_LIMIT {
        return Summing::Lookups(weights, combos);
    }
    let slice = crate::slice::Slice::new(dims, &[coords]);
    let region = slice_region(dims, &slice);
    let spanned = spanned(store, &region);
    if combos.saturating_mul(LOOKUP_PER_SCANNED_CELL) <= spanned as u128 {
        Summing::Lookups(weights, combos)
    } else {
        Summing::Scan(slice, region, spanned)
    }
}

/// The stored cells a scan of a region visits.
pub(crate) fn spanned(store: &StoreView<'_>, region: &[Option<Vec<ElementId>>]) -> usize {
    store.plain().map_or(store.numeric_len(), |s| s.scan_tasks(1, region).iter().map(|t| t.cells()).sum())
}

/// Sums the weighted leaf cells under a (partly) consolidated address.
fn consolidate(store: &StoreView<'_>, dims: &[Arc<Dimension>], coords: &[ElementId]) -> Sum {
    match summing(store, dims, coords) {
        Summing::Nothing => Sum::default(),
        Summing::Lookups(weights, _) => enumerate(store, &weights),
        Summing::Scan(slice, region, _) => scan_region(store, &slice, &region, 1)[0],
    }
}

/// Consolidations whose leaves are few next to the store. Each is summed
/// as it would be alone (its leaves looked up, or its stretch scanned),
/// but those that share leaves share the work: the leaf combinations of
/// the totals that look theirs up are looked up once and added to every
/// total above them, and the totals that scan are summed by one scan of
/// the stretch they span together. Every total is given its own leaves in
/// the order its own lookups or its own scan give them, so it is the same
/// sum to the bit.
fn consolidate_each(store: &StoreView<'_>, dims: &[Arc<Dimension>], targets: &[&[ElementId]]) -> Vec<Sum> {
    enum How {
        Nothing,
        Lookups(Vec<LeafWeights>),
        Scan,
    }
    let mut out = vec![Sum::default(); targets.len()];
    let (mut looked, mut lookups) = (Vec::new(), 0u128);
    let (mut scanned, mut spans) = (Vec::new(), 0usize);
    // (A scan's slice is not kept: its tables are as long as its
    // dimensions, for every total.)
    let mut how: Vec<How> = targets
        .iter()
        .enumerate()
        .map(|(t, coords)| match summing(store, dims, coords) {
            Summing::Nothing => How::Nothing,
            Summing::Lookups(weights, combos) => {
                looked.push(t);
                lookups = lookups.saturating_add(combos);
                How::Lookups(weights)
            }
            Summing::Scan(_, _, cells) => {
                scanned.push(t);
                spans = spans.saturating_add(cells);
                How::Scan
            }
        })
        .collect();
    let of = |which: &[usize]| -> Vec<&[ElementId]> { which.iter().map(|&t| targets[t]).collect() };
    if looked.len() > 1 {
        let slice = crate::slice::Slice::new(dims, &of(&looked));
        // The leaf combinations are looked up, or read by one scan of the
        // stretch they span and then walked in the order of the lookups:
        // whichever is less work.
        let cells = slice.region_cells();
        let region = slice_region(dims, &slice);
        let scan = (cells <= HELD_CELLS)
            .then(|| spanned(store, &region) as u128)
            .filter(|&s| s < cells.saturating_mul(LOOKUP_PER_SCANNED_CELL));
        if scan.map_or(cells, |s| s / LOOKUP_PER_SCANNED_CELL) < lookups {
            for (&t, sum) in looked.iter().zip(enumerate_slice(store, &slice, scan.map(|_| &region[..]))) {
                out[t] = sum;
                how[t] = How::Nothing;
            }
        }
    }
    // (Only a store scanned in its own order whatever the region: a view
    // over changes scans a region without bounds another way.)
    if scanned.len() > 1 && store.plain().is_some() {
        let slice = crate::slice::Slice::new(dims, &of(&scanned));
        let region = slice_region(dims, &slice);
        if spanned(store, &region) <= spans {
            for (&t, sum) in scanned.iter().zip(scan_region(store, &slice, &region, scanned.len())) {
                out[t] = sum;
                how[t] = How::Nothing;
            }
        }
    }
    for (t, how) in how.into_iter().enumerate() {
        match how {
            How::Nothing => {}
            How::Lookups(weights) => out[t] = enumerate(store, &weights),
            How::Scan => out[t] = consolidate(store, dims, targets[t]),
        }
    }
    out
}

/// A point lookup (Bloom filter, block search) costs about this many steps
/// of a scan over the stored cells (which also runs on several threads).
const LOOKUP_PER_SCANNED_CELL: u128 = 8;

/// Consolidations of many cells: one pass over the stored cells, or one by
/// one when enumerating their leaves is cheaper.
fn consolidate_many(store: &StoreView<'_>, dims: &[Arc<Dimension>], targets: &[&[ElementId]]) -> Vec<Sum> {
    if targets.len() < 2 {
        return targets.iter().map(|t| consolidate(store, dims, t)).collect();
    }
    let slice = crate::slice::Slice::new(dims, targets);
    if slice.combinations.saturating_mul(LOOKUP_PER_SCANNED_CELL) <= store.numeric_len() as u128 {
        return consolidate_each(store, dims, targets);
    }
    scan_slice(store, dims, &slice, targets.len())
}

/// The region the leaves of a slice span: per position the sorted leaf
/// ids, or `None` where they are most of the dimension (which does not
/// narrow a scan).
fn slice_region(dims: &[Arc<Dimension>], slice: &crate::slice::Slice) -> Vec<Option<Vec<ElementId>>> {
    slice.region_sorted().into_iter().zip(dims).map(|(r, d)| r.filter(|ids| ids.len() * 2 < d.id_capacity())).collect()
}

/// Consolidations summed in one pass over the stored cells inside the
/// region their leaves span.
fn scan_slice(store: &StoreView<'_>, dims: &[Arc<Dimension>], slice: &crate::slice::Slice, targets: usize) -> Vec<Sum> {
    scan_region(store, slice, &slice_region(dims, slice), targets)
}

fn scan_region(
    store: &StoreView<'_>,
    slice: &crate::slice::Slice,
    region: &[Option<Vec<ElementId>>],
    targets: usize,
) -> Vec<Sum> {
    if let Some(base) = store.plain() {
        // The cores other scans leave free (a lone scan takes them all,
        // concurrent scans share the machine), at least MIN_SCAN_THREADS;
        // no more threads than the cells to visit keep busy.
        let cores = crate::numa::cores();
        let busy = SCANNING.load(Ordering::Relaxed);
        let threads = cores.saturating_sub(busy).clamp(MIN_SCAN_THREADS.min(cores), cores);
        let tasks = base.scan_tasks(threads * 4, region);
        let spanned: usize = tasks.iter().map(|t| t.cells()).sum();
        let threads = threads.min(spanned / CELLS_PER_SCAN_THREAD);
        if threads > 1 && tasks.len() > 2 {
            SCANNING.fetch_add(threads, Ordering::Relaxed);
            struct Done(usize);
            impl Drop for Done {
                fn drop(&mut self) {
                    SCANNING.fetch_sub(self.0, Ordering::Relaxed);
                }
            }
            let _done = Done(threads);
            let next = std::sync::atomic::AtomicUsize::new(0);
            // Many cells: one table of them the threads add to together,
            // not one each (see `SharedSums`).
            if threads.saturating_mul(targets).saturating_mul(std::mem::size_of::<Sum>()) > SCAN_SUMS_EACH_BYTES {
                let shared = slice.shared_sums();
                crate::par::scope(|s| {
                    let workers: Vec<_> = (0..threads)
                        .map(|_| {
                            crate::par::spawn(s, || {
                                let mut sums = shared.local();
                                loop {
                                    let i = next.fetch_add(1, Ordering::Relaxed);
                                    let Some(&task) = tasks.get(i) else { break };
                                    base.scan_task(task, region, &mut |k, v| sums.add(k, v));
                                }
                                sums.finish();
                            })
                        })
                        .collect();
                    for w in workers {
                        w.join().expect("scan thread");
                    }
                });
                return shared.finish_sums();
            }
            // (Each thread's sums with the digits they kept: as rounded
            // values, parts that cancel between threads left a residue.)
            let parts: Vec<Vec<Sum>> = crate::par::scope(|s| {
                let workers: Vec<_> = (0..threads)
                    .map(|_| {
                        crate::par::spawn(s, || {
                            let mut sums = slice.sums();
                            loop {
                                let i = next.fetch_add(1, Ordering::Relaxed);
                                let Some(&task) = tasks.get(i) else { break };
                                base.scan_task(task, region, &mut |k, v| sums.add(k, v));
                            }
                            sums.finish_sums()
                        })
                    })
                    .collect();
                workers.into_iter().map(|w| w.join().expect("scan thread")).collect()
            });
            let mut total = vec![Sum::default(); targets];
            for p in parts {
                for (t, x) in total.iter_mut().zip(p) {
                    t.merge(x);
                }
            }
            return total;
        }
        let mut sums = slice.sums();
        for task in tasks {
            base.scan_task(task, region, &mut |k, v| sums.add(k, v));
        }
        return sums.finish_sums();
    }
    let mut sums = slice.sums();
    store.for_each_number_in(region, |k, v| sums.add(k, v));
    sums.finish_sums()
}

/// The sums of a scan's cells, over all its threads, past which the
/// threads add to one table of them instead of one each.
const SCAN_SUMS_EACH_BYTES: usize = 64 << 20;

/// Stores at least this large are scanned without the cells' lock.
const DETACH_CELLS: usize = 1 << 20;
/// Changed cells times cells of a slice up to which a slice is brought up
/// to date change by change (beyond: through the slice's leaf mapping).
const DIRECT_UPDATE_WORK: usize = 1 << 22;
/// Grids of at least this many leaf cells are read by a region scan.
const GRID_SCAN_CELLS: usize = 1 << 14;
/// A scan takes a thread for every so many stored cells it visits.
const CELLS_PER_SCAN_THREAD: usize = 1 << 16;
/// Threads a scan uses at least, however many other scans run.
const MIN_SCAN_THREADS: usize = 2;
/// Scan threads running now, over every cube.
static SCANNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Threads a parallel piece of work (a scan, a rule kernel pass) may take
/// now: the cores other such work leaves free, at least MIN_SCAN_THREADS,
/// at most the cores; one (the work is done on its caller's thread) once
/// such work has twice the cores busy. (At least two however busy the
/// machine was, N large queries at once ran 2N scan threads beside their
/// own N: architecture A9.) The threads count as busy until the guard drops.
pub(crate) fn take_threads() -> BusyThreads {
    let cores = crate::numa::cores();
    let busy = SCANNING.load(Ordering::Relaxed);
    let threads =
        if busy >= cores * 2 { 1 } else { cores.saturating_sub(busy).clamp(MIN_SCAN_THREADS.min(cores), cores) };
    SCANNING.fetch_add(threads, Ordering::Relaxed);
    BusyThreads(threads)
}

pub(crate) struct BusyThreads(pub usize);

impl Drop for BusyThreads {
    fn drop(&mut self) {
        SCANNING.fetch_sub(self.0, Ordering::Relaxed);
    }
}

/// Leaf combinations up to which their values are held in a table (8 bytes
/// each) to be read by a scan and added in the order of lookups.
const HELD_CELLS: u128 = 1 << 20;

/// Odometer over every leaf combination of a slice's region, each cell
/// found added to the totals above it: a total is given its leaves in the
/// order `enumerate` gives them (ascending ids, the last position turning
/// fastest). With `scan`, the cells are not looked up one by one: a scan
/// of that region puts them in a table the odometer then walks.
fn enumerate_slice(
    store: &StoreView<'_>,
    slice: &crate::slice::Slice,
    scan: Option<&[Option<Vec<ElementId>>]>,
) -> Vec<Sum> {
    let ids: Vec<Vec<ElementId>> = slice.region_sorted().into_iter().flatten().collect();
    let mut sums = slice.sums();
    if ids.iter().any(|v| v.is_empty()) {
        return sums.finish_sums();
    }
    let n = ids.len();
    let mut idx = vec![0usize; n];
    let mut key: Vec<ElementId> = ids.iter().map(|v| v[0]).collect();
    let held: Option<Vec<f64>> = scan.map(|region| {
        let mut strides = vec![1usize; n];
        for p in (0..n.saturating_sub(1)).rev() {
            strides[p] = strides[p + 1] * ids[p + 1].len();
        }
        let ordinals: Vec<Vec<u32>> = ids
            .iter()
            .map(|v| {
                let mut table = vec![u32::MAX; v.last().map_or(0, |&m| m as usize + 1)];
                for (i, &id) in v.iter().enumerate() {
                    table[id as usize] = i as u32;
                }
                table
            })
            .collect();
        let mut cells = vec![0.0; ids.iter().map(Vec::len).product()];
        store.for_each_number_in(region, |k, v| {
            let mut at = 0usize;
            for p in 0..n {
                match ordinals[p].get(k[p] as usize) {
                    Some(&o) if o != u32::MAX => at += o as usize * strides[p],
                    _ => return,
                }
            }
            cells[at] = v;
        });
        cells
    });
    let lens: Vec<usize> = ids.iter().map(Vec::len).collect();
    let id_at = |d: usize, i: usize| ids[d][i];
    let mut ahead = Ahead::new(&lens, &key, id_at);
    let mut at = 0usize;
    loop {
        let v = match &held {
            Some(cells) => cells[at],
            None => {
                ahead.next(store, &lens, id_at);
                store.get_number(&key)
            }
        };
        at += 1;
        if v != 0.0 {
            sums.add(&key, v);
        }
        let mut d = n;
        loop {
            if d == 0 {
                return sums.finish_sums();
            }
            d -= 1;
            idx[d] += 1;
            if idx[d] < ids[d].len() {
                key[d] = ids[d][idx[d]];
                break;
            }
            idx[d] = 0;
            key[d] = ids[d][0];
        }
    }
}

/// Lookups an enumeration of leaf combinations asks the store's key filter
/// to bring into the cache ahead of it (see `Ahead`).
const LOOKUPS_AHEAD: usize = 16;

/// A second odometer over the leaf combinations an enumeration looks up,
/// `LOOKUPS_AHEAD` of them in front: each combination it passes has its
/// block of the key filter, the first thing a lookup reads (a cache miss a
/// combination on a large store), asked for while the lookups behind it
/// run.
struct Ahead {
    idx: Vec<usize>,
    key: Vec<ElementId>,
    done: bool,
}

impl Ahead {
    fn new(lens: &[usize], first: &[ElementId], at: impl Fn(usize, usize) -> ElementId) -> Ahead {
        let mut a = Ahead { idx: vec![0; lens.len()], key: first.to_vec(), done: false };
        for _ in 0..LOOKUPS_AHEAD {
            a.step(lens, &at);
        }
        a
    }

    /// Asks for the combination in front, and moves on.
    #[inline]
    fn next(&mut self, store: &StoreView<'_>, lens: &[usize], at: impl Fn(usize, usize) -> ElementId) {
        if !self.done {
            store.prefetch_number(&self.key);
            self.step(lens, at);
        }
    }

    fn step(&mut self, lens: &[usize], at: impl Fn(usize, usize) -> ElementId) {
        let mut d = lens.len();
        loop {
            if d == 0 {
                self.done = true;
                return;
            }
            d -= 1;
            self.idx[d] += 1;
            if self.idx[d] < lens[d] {
                self.key[d] = at(d, self.idx[d]);
                return;
            }
            self.idx[d] = 0;
            self.key[d] = at(d, 0);
        }
    }
}

/// Odometer over every leaf combination, probing the hash map for each.
fn enumerate(store: &StoreView<'_>, weights: &[LeafWeights]) -> Sum {
    let n = weights.len();
    let mut idx = vec![0usize; n];
    let mut key: Vec<ElementId> = weights.iter().map(|w| w.get(0).0).collect();
    let mut sum = Sum::default();
    let lens: Vec<usize> = weights.iter().map(LeafWeights::len).collect();
    let at = |d: usize, i: usize| weights[d].get(i).0;
    let mut ahead = Ahead::new(&lens, &key, at);
    loop {
        ahead.next(store, &lens, at);
        let v = store.get_number(&key);
        if v != 0.0 {
            // (Weight by weight, as `leaf_term`.)
            let mut term = v;
            for (&i, ws) in idx.iter().zip(weights) {
                term *= ws.get(i).1;
            }
            sum.add(term);
        }
        // advance
        let mut d = n;
        loop {
            if d == 0 {
                return sum;
            }
            d -= 1;
            idx[d] += 1;
            if idx[d] < weights[d].len() {
                key[d] = weights[d].get(idx[d]).0;
                break;
            }
            idx[d] = 0;
            key[d] = weights[d].get(0).0;
        }
    }
}

/// The orders of `n` positions `Cube::order_advice` weighs (each from
/// least significant to most): every one for up to five, else the order as
/// it is with each position moved to the most significant end and to the
/// least.
fn candidate_orders(n: usize) -> Vec<Vec<usize>> {
    fn all(rest: &mut Vec<usize>, at: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if rest.is_empty() {
            out.push(at.clone());
        }
        for i in 0..rest.len() {
            let p = rest.remove(i);
            at.push(p);
            all(rest, at, out);
            at.pop();
            rest.insert(i, p);
        }
    }
    let mut out = Vec::new();
    if n <= 5 {
        all(&mut (0..n).collect(), &mut Vec::new(), &mut out);
        return out;
    }
    let now: Vec<usize> = (0..n).collect();
    out.push(now.clone());
    for p in 0..n {
        let rest: Vec<usize> = now.iter().copied().filter(|q| *q != p).collect();
        let mut top = rest.clone();
        top.push(p);
        let mut bottom = vec![p];
        bottom.extend(&rest);
        for o in [top, bottom] {
            if !out.contains(&o) {
                out.push(o);
            }
        }
    }
    out
}

#[cfg(test)]
mod charging_tests {
    use super::*;
    use std::time::Duration;

    /// A read of one cube inside a read of another is charged to the inner
    /// cube alone: the outer one is charged what it took less that.
    #[test]
    fn a_read_inside_another_is_charged_to_its_own_cube() {
        let (a, b) = (Cube::new("A", vec!["d".into()], &[1], 1, 0), Cube::new("B", vec!["d".into()], &[1], 1, 0));
        let began = std::time::Instant::now();
        {
            let _outer = a.charging();
            std::thread::sleep(Duration::from_millis(20));
            {
                let _inner = b.charging();
                std::thread::sleep(Duration::from_millis(60));
            }
            {
                // (Its own cube again: charged to it, apart.)
                let _again = a.charging();
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let took = began.elapsed();
        let (ca, cb) = (a.kept_cost(), b.kept_cost());
        assert!(cb >= Duration::from_millis(60), "{cb:?}");
        assert!(ca >= Duration::from_millis(25), "{ca:?}");
        assert!(ca + cb <= took, "{ca:?} + {cb:?} over {took:?}");
        // A read after on the thread starts from nothing inside it.
        {
            let _later = b.charging();
        }
        assert!(b.kept_cost() - cb < Duration::from_millis(10));
    }
}

#[cfg(test)]
mod ahead_tests {
    use super::*;

    /// The odometer in front passes the combinations the enumeration looks
    /// up, in its order, `LOOKUPS_AHEAD` in front, and stops at the last.
    #[test]
    fn lookups_are_asked_for_in_the_order_they_come_ahead_of_them() {
        let ids: Vec<Vec<ElementId>> = vec![vec![3, 9], vec![1, 4, 7], vec![2, 5, 8, 11]];
        let lens: Vec<usize> = ids.iter().map(Vec::len).collect();
        let at = |d: usize, i: usize| ids[d][i];
        let mut all = Vec::new();
        for a in &ids[0] {
            for b in &ids[1] {
                for c in &ids[2] {
                    all.push(vec![*a, *b, *c]);
                }
            }
        }
        let first: Vec<ElementId> = ids.iter().map(|v| v[0]).collect();
        let mut ahead = Ahead::new(&lens, &first, at);
        let mut passed = Vec::new();
        while !ahead.done {
            passed.push(ahead.key.clone());
            ahead.step(&lens, at);
        }
        assert_eq!(passed, all[LOOKUPS_AHEAD..].to_vec());
        // Fewer combinations than that: nothing in front.
        let few = [2usize, 3];
        let ahead = Ahead::new(&few, &[0, 0], |_, i| i as ElementId);
        assert!(ahead.done);
    }
}
