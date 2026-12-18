//! Cells of cubes this node does not hold: the router that reads them
//! from other nodes, what is remembered of them within a query, and what
//! is read ahead.

use super::*;

/// Reads cells of other cubes for `DB()` (a clustered database reads cubes
/// led by other nodes remotely).
pub trait CellRouter: Sync {
    fn read(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> Result<CellValue>;
    /// Many cells of one cube in one round trip.
    fn read_many(&self, model: &Model, cube: &Cube, coords: crate::places::Places) -> Result<Vec<CellValue>> {
        coords.rows().map(|c| self.read(model, cube, c)).collect()
    }
    /// Whether this node holds the current data of a cube (its changes are
    /// visible to the consolidation cache).
    fn local(&self, cube: &Cube) -> bool;
    /// The router as something work handed to another thread can keep and
    /// ask there (`context::Carried`); `None`: it stays on its thread.
    fn shared(&self) -> Option<Arc<dyn CellRouter + Send + Sync>> {
        None
    }
}

/// This thread's router, to take along with work handed to another thread.
pub(crate) fn router_to_carry() -> Option<Arc<dyn CellRouter + Send + Sync>> {
    routed(|r| r.and_then(|r| r.shared()))
}

/// Runs `f` with `router` serving `DB()` reads.
pub fn with_router<R>(router: &dyn CellRouter, f: impl FnOnce() -> R) -> R {
    // SAFETY: only the lifetime is erased, to keep the pointer in a
    // thread-local; it is dereferenced in `routed` alone, while `router`
    // is borrowed here (the previous value is restored before returning).
    let ptr: *const (dyn CellRouter + 'static) = unsafe { std::mem::transmute(router as *const dyn CellRouter) };
    let prev = ROUTER.with(|r| r.replace(Some(ptr)));
    let checked = CHECKED_HERE.with(|c| c.replace(false));
    struct Restore(Option<*const (dyn CellRouter + 'static)>, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            ROUTER.with(|r| r.set(self.0));
            CHECKED_HERE.with(|c| c.set(self.1));
        }
    }
    let _restore = Restore(prev, checked);
    f()
}

/// Where a thread's work stands to the router that serves `DB()`.
///
/// A router that can be shared (a database's) goes with work handed to
/// another thread (`context::Carried`), and the work asks it there as on
/// the thread it came from. One that cannot stays on the thread
/// `with_router` was called on: the work then runs without it, and reads
/// the cubes of this node's copy as a database on its own does. That is right
/// where everything the work reads is on this node, which `reads_here`
/// answers and every parallel path asks first; it is wrong, without a
/// sign, anywhere else (another node's cube read from this node's copy of
/// it). The rule held by convention: here it is carried along and checked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hop {
    /// This thread's own work: its router, if any, is the one to ask.
    Here,
    /// Handed over from a thread with a router, after a cube's reads were
    /// found to be on this node.
    CheckedHere,
    /// Handed over from a thread with a router, and nothing was asked of
    /// it first: a read of another cube here would not know where the
    /// cube is.
    Unchecked,
}

/// What work handed over from this thread is to run as.
pub(crate) fn hop_from_here() -> Hop {
    if ROUTER.with(|r| r.get()).is_none() {
        // (Handed on: as it came.)
        return HOP.with(|h| h.get());
    }
    match CHECKED_HERE.with(|c| c.get()) {
        true => Hop::CheckedHere,
        false => Hop::Unchecked,
    }
}

/// Runs `f` as work handed over with `hop`.
pub(crate) fn hopped<R>(hop: Hop, f: impl FnOnce() -> R) -> R {
    let prev = HOP.with(|h| h.replace(hop));
    struct Restore(Hop);
    impl Drop for Restore {
        fn drop(&mut self) {
            HOP.with(|h| h.set(self.0));
        }
    }
    let _restore = Restore(prev);
    f()
}

/// Whether this thread reads another cube without knowing where it is:
/// its work came from a thread with a router that was never asked.
pub(super) fn reads_blind() -> bool {
    ROUTER.with(|r| r.get()).is_none() && HOP.with(|h| h.get()) == Hop::Unchecked
}

thread_local! {
    /// Cells of cubes led by other nodes, read by rules during one query
    /// (`None` outside `with_remote_memo`).
    pub(super) static REMOTE_MEMO: std::cell::RefCell<Option<FxHashMap<(usize, Vec<ElementId>), CellValue>>> =
        const { std::cell::RefCell::new(None) };
    /// While set, remote cells not in the memo are not fetched but noted
    /// here (by cube name), and read as empty (see `prefetch_remote`).
    pub(super) static COLLECTING: std::cell::RefCell<Option<FxHashMap<String, Vec<Vec<ElementId>>>>> =
        const { std::cell::RefCell::new(None) };
}

/// Cells of a batch below which a collecting pass is not worth its while.
pub(super) const PREFETCH_MIN_CELLS: usize = 4;

/// Fetches the cells of other nodes that evaluating `f` will read, in one
/// round trip per cube, before `f` runs for real: `f` is run once with
/// every such cell not yet known reading as empty while their addresses are
/// noted (rule caches are not fed meanwhile: the data of other nodes is
/// uncacheable anyway), then the memo is filled and `f` runs again.
/// Branches on remote values may still read a few cells one by one.
pub(super) fn prefetch_remote<R>(r: &dyn CellRouter, model: &Model, f: impl Fn() -> R) -> R {
    let outer = COLLECTING.with(|c| c.borrow().is_some());
    if outer || REMOTE_MEMO.with(|m| m.borrow().is_none()) {
        return f();
    }
    COLLECTING.with(|c| *c.borrow_mut() = Some(FxHashMap::default()));
    let _ = f();
    let wanted = COLLECTING.with(|c| c.borrow_mut().take()).unwrap_or_default();
    // (Each cube's places as one block: the noted lists go as they are
    // taken in, not copied cell by cell for the message.)
    let mut asks: Vec<(&Arc<Cube>, crate::places::Places)> = Vec::with_capacity(wanted.len());
    for (name, mut coords) in wanted {
        let Ok(cube) = model.cube(&name) else { continue };
        coords.sort_unstable();
        coords.dedup();
        let Ok(places) = crate::places::Places::of(&coords) else { continue };
        drop(coords);
        asks.push((cube, places));
    }
    // The cubes are asked for at the same time: each is a round trip to
    // the node that leads it, and none waits for another's. (In turn, a
    // block whose rules read three cubes of other nodes waited for three
    // round trips one after the other.)
    let answers: Vec<Option<Vec<CellValue>>> = if asks.len() > 1 {
        std::thread::scope(|s| {
            let sent: Vec<_> = asks
                .iter()
                .map(|(cube, coords)| {
                    let carried = crate::context::Carried::capture();
                    s.spawn(move || carried.run(|| r.read_many(model, cube, coords.clone()).ok()))
                })
                .collect();
            sent.into_iter().map(|h| h.join().ok().flatten()).collect()
        })
    } else {
        asks.iter().map(|(cube, coords)| r.read_many(model, cube, coords.clone()).ok()).collect()
    };
    REMOTE_MEMO.with(|m| {
        if let Some(m) = m.borrow_mut().as_mut() {
            for ((cube, coords), values) in asks.iter().zip(answers) {
                let Some(values) = values else { continue };
                for (k, v) in coords.rows().zip(values) {
                    m.insert((cube.instance() as usize, k.to_vec()), v);
                }
            }
        }
    });
    f()
}

/// Whether remote cells are being noted, not read (see `prefetch_remote`).
pub(super) fn collecting() -> bool {
    COLLECTING.with(|c| c.borrow().is_some())
}

/// Whether the rules of a cube read a cube that another node leads.
pub(super) fn reaches_remote(r: &dyn CellRouter, model: &Model, cube: &Cube, compiled: &Compiled) -> bool {
    match reach(model, cube, compiled) {
        Some(reach) => reach.cubes.iter().filter_map(|d| model.cube(d).ok()).any(|c| !r.local(c)),
        None => model.cubes().any(|c| !r.local(c)),
    }
}

/// Whether the rules that judge a write of `cube` (its own, or those of
/// the attribute cube it is) read a cube that `r` does not serve here:
/// the write is then checked with those reads sent where the cube is
/// served (see `Database::validate_shard_write`). No for a cube without
/// rules, or whose rules do not compile.
pub(crate) fn rules_read_elsewhere(r: &dyn CellRouter, model: &Model, cube: &Cube) -> bool {
    let compiled = model.compiled_rules(cube).or_else(|| model.compiled_attribute_rules(cube));
    compiled.as_deref().and_then(|c| c.as_ref().ok()).is_some_and(|c| reaches_remote(r, model, cube, c))
}

/// Whether everything the rules of a cube read is on this node: a database
/// on its own, or one of a cluster that serves the reads of the cube and
/// of every cube its rules lead to. The cube's cells and theirs are then
/// read as a single database reads them (kernels across cubes, kept sets
/// and totals brought up to date after a write); where any of them is led
/// by another node its cells change unseen, and none of that holds. (Asked
/// of the router alone, every cube of a clustered database took the slow
/// paths, the ones whose cubes were all on one node too.)
pub(super) fn reads_here(model: &Model, cube: &Cube, compiled: Option<&Compiled>) -> bool {
    routed(|r| match r {
        None => true,
        Some(r) => {
            let here = r.local(cube) && compiled.is_none_or(|c| !reaches_remote(r, model, cube, c));
            if here {
                CHECKED_HERE.with(|c| c.set(true));
            }
            here
        }
    })
}

/// Runs `f` remembering the cells rules read from other nodes, so each is
/// fetched once (one query reads one snapshot).
pub fn with_remote_memo<R>(f: impl FnOnce() -> R) -> R {
    let prev = REMOTE_MEMO.with(|m| m.replace(Some(FxHashMap::default())));
    struct Restore(Option<FxHashMap<(usize, Vec<ElementId>), CellValue>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = self.0.take();
            REMOTE_MEMO.with(|m| *m.borrow_mut() = prev);
        }
    }
    let _restore = Restore(prev);
    f()
}

/// Reads a cell through the router, remembering cells of other nodes.
pub(super) fn routed_read(r: &dyn CellRouter, model: &Model, cube: &Cube, coords: &[ElementId]) -> Result<CellValue> {
    if r.local(cube) {
        return r.read(model, cube, coords);
    }
    let key = (cube.instance() as usize, coords.to_vec());
    if let Some(v) = REMOTE_MEMO.with(|m| m.borrow().as_ref().and_then(|m| m.get(&key).cloned())) {
        return Ok(v);
    }
    let noted = COLLECTING.with(|c| {
        c.borrow_mut().as_mut().map(|w| w.entry(cube.name().to_string()).or_default().push(coords.to_vec())).is_some()
    });
    if noted {
        return Ok(CellValue::Number(0.0));
    }
    let v = r.read(model, cube, coords)?;
    REMOTE_MEMO.with(|m| {
        if let Some(m) = m.borrow_mut().as_mut() {
            m.insert(key, v.clone());
        }
    });
    Ok(v)
}

/// How often the rules of one cube read cells of another that is led by
/// another node, as this node saw it (by cube instance): what rebalancing
/// weighs the edge between the two cubes with.
pub(super) static CROSS_READS: std::sync::LazyLock<parking_lot::Mutex<FxHashMap<(usize, usize), u64>>> =
    std::sync::LazyLock::new(Default::default);

pub(super) fn note_cross_read(reader: &Cube, source: &Cube) {
    let mut seen = CROSS_READS.lock();
    // (Cubes that are gone leave entries behind: start over now and then.)
    if seen.len() > 100_000 {
        seen.clear();
    }
    *seen.entry((reader.instance() as usize, source.instance() as usize)).or_default() += 1;
}

/// Cells of `source` the rules of `reader` read across nodes so far.
pub fn cross_reads(reader: &Cube, source: &Cube) -> u64 {
    CROSS_READS.lock().get(&(reader.instance() as usize, source.instance() as usize)).copied().unwrap_or(0)
}

/// Runs `f` with the router serving `DB()` reads on this thread, if there
/// is one. (Lent for the call only: it is the borrow `with_router` was
/// given, which outlives nothing but that call.)
pub(super) fn routed<R>(f: impl FnOnce(Option<&dyn CellRouter>) -> R) -> R {
    // SAFETY: the pointer is set only by `with_router`, which holds the
    // borrow it was made from until it has put the previous value back; it
    // is on this thread's stack below this call, so the borrow is live for
    // all of `f`, and the reference does not leave `f`.
    f(ROUTER.with(|r| r.get()).map(|p| unsafe { &*p }))
}

pub(super) static UNCACHEABLE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 62);

/// Whether a dependency stamp can be cached by (one of `UNCACHEABLE` cannot:
/// the data of other nodes changes unseen, and what the clock gives).
pub(crate) fn cacheable(stamp: u64) -> bool {
    stamp < 1 << 62
}
