//! Reads first: requests that change data (cell writes, process runs,
//! model changes) are admitted only onto the cores running reads leave
//! free, at least one at a time. Reads are never held back.
//!
//! A write holds its place while it works, not while it waits (for a
//! majority of its consensus group, for the disk, for another node, for a
//! lock): a waiting write takes no core from a read. Held through the wait,
//! the places bounded how many writes a node could have under way, and so
//! how many could share one entry of a group's log, at the number of cores.
//!
//! Long writes (a process or a chore run, a request with a large body) and
//! short ones (a cell written, an element added) each wait in their own
//! line, and a short write does not count the long ones running against the
//! cores it may take: with reads on every core one write runs at a time,
//! and a load of ten minutes held every planner's cell write for as long.
//! Short writes are brief, so what they take from reads beside a running
//! load is little.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

pub struct Admission {
    enabled: bool,
    cores: usize,
    /// Reads running: counted without the lock (a read is admitted at once,
    /// and every read request of the server passed through one mutex twice).
    reads: AtomicUsize,
    /// Writes waiting for a place: a read that ends wakes them only when
    /// there are some.
    waiters: AtomicUsize,
    state: Mutex<State>,
    released: Condvar,
}

#[derive(Debug, Default, PartialEq)]
struct State {
    /// Writes running, the long ones included.
    writes: usize,
    long: usize,
    /// Writes are admitted in arrival order among their kind, short and
    /// long (none is starved).
    next_ticket: [u64; 2],
    serving: [u64; 2],
}

/// What a request is to admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Read,
    Write,
    /// A write that may run long (see the module's notes).
    Long,
}

/// Requests with bodies from this size on are long writes.
const LONG_BODY: usize = 256 << 10;

/// The kind of a request, from its method, resource and the size of its body.
pub fn kind(method: &str, resource: &str, body: usize) -> Kind {
    if is_read(method, resource) {
        return Kind::Read;
    }
    let r = resource.to_ascii_lowercase();
    let runs = r.contains("processes(")
        || r.contains("chores(")
        || r.contains("executeprocess")
        || r.contains("executechore")
        || r.contains("executecubedrillthrough")
        || r.contains("executerelationaldrillthrough")
        || r.contains("drillthroughscripts(");
    if (runs && method.eq_ignore_ascii_case("POST")) || body >= LONG_BODY {
        Kind::Long
    } else {
        Kind::Write
    }
}

/// Held while a request runs.
pub struct Permit<'a> {
    admission: &'a Admission,
    kind: Kind,
}

thread_local! {
    /// The admission this thread holds a write's place in, and how many
    /// waits deep it is (its place is given up while that is not zero), and
    /// whether the write is a long one.
    static PLACE: std::cell::Cell<(*const Admission, u32, bool)> = const { std::cell::Cell::new((std::ptr::null(), 0, false)) };
}

/// The engine's wait hook (see `saltydb_core::cancel::set_wait_hook`): a
/// write gives its place up for the time it waits.
fn waiting(begins: bool) {
    PLACE.with(|p| {
        let (admission, depth, long) = p.get();
        if admission.is_null() {
            return;
        }
        // SAFETY: set by `enter` on this thread and cleared when its permit,
        // which borrows the admission, is dropped.
        let admission = unsafe { &*admission };
        if begins {
            p.set((admission, depth + 1, long));
            if depth == 0 {
                let mut s = admission.state.lock();
                // (Never below zero: an imbalance would wrap and hold every
                // write off; it is a bug the debug build stops at.)
                debug_assert!(s.writes > 0 && s.long >= usize::from(long), "admission counts out of balance");
                s.writes = s.writes.saturating_sub(1);
                s.long = s.long.saturating_sub(usize::from(long));
                drop(s);
                admission.released.notify_all();
            }
        } else if depth > 0 {
            p.set((admission, depth - 1, long));
            if depth == 1 {
                // Back to work at once: what is left of a write after a
                // wait is short.
                let mut s = admission.state.lock();
                s.writes += 1;
                s.long += usize::from(long);
            }
        }
    });
}

impl Admission {
    pub fn new(enabled: bool) -> Admission {
        saltydb_core::cancel::set_wait_hook(waiting);
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        Admission::with(enabled, cores)
    }

    fn with(enabled: bool, cores: usize) -> Admission {
        Admission {
            enabled,
            cores,
            reads: AtomicUsize::new(0),
            waiters: AtomicUsize::new(0),
            state: Mutex::new(State::default()),
            released: Condvar::new(),
        }
    }

    /// Admits a read (at once) or a short write.
    pub fn enter(&self, read: bool) -> Permit<'_> {
        self.enter_as(if read { Kind::Read } else { Kind::Write })
    }

    /// Admits a request: reads at once; writes when fewer writes run than
    /// the cores reads leave, a short write counting only the short ones
    /// (waiting is cancellable through the thread's token).
    pub fn enter_as(&self, kind: Kind) -> Permit<'_> {
        if kind == Kind::Read {
            self.reads.fetch_add(1, Ordering::Relaxed);
            return Permit { admission: self, kind };
        }
        let mut s = self.state.lock();
        let long = kind == Kind::Long;
        if !self.enabled {
            s.writes += 1;
            s.long += usize::from(long);
        } else {
            let line = usize::from(long);
            let ticket = s.next_ticket[line];
            s.next_ticket[line] += 1;
            let full = |s: &State| {
                let running = if long { s.writes } else { s.writes - s.long };
                running >= self.cores.saturating_sub(self.reads.load(Ordering::Relaxed)).max(1)
            };
            self.waiters.fetch_add(1, Ordering::Relaxed);
            while s.serving[line] != ticket || full(&s) {
                if s.serving[line] == ticket && saltydb_core::cancel::check().is_err() {
                    break;
                }
                self.released.wait_for(&mut s, Duration::from_millis(10));
            }
            self.waiters.fetch_sub(1, Ordering::Relaxed);
            s.serving[line] += 1;
            s.writes += 1;
            s.long += usize::from(long);
            drop(s);
            // The next in line may fit too.
            self.released.notify_all();
            // (A write within a write, as a batch runs its requests, keeps
            // the outer one's place as it is.)
            PLACE.with(|p| {
                if p.get().0.is_null() {
                    p.set((std::ptr::from_ref(self), 0, long));
                }
            });
        }
        Permit { admission: self, kind }
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        // Given up already when the permit goes while its thread waits.
        let waiting = self.kind != Kind::Read
            && PLACE.with(|p| {
                let (admission, depth, _) = p.get();
                if std::ptr::eq(admission, self.admission) {
                    p.set((std::ptr::null(), 0, false));
                    depth > 0
                } else {
                    false
                }
            });
        if self.kind == Kind::Read {
            self.admission.reads.fetch_sub(1, Ordering::Relaxed);
            if self.admission.waiters.load(Ordering::Relaxed) > 0 {
                // (Through the lock: a write between its look at the reads
                // and its wait would miss the wake-up.)
                drop(self.admission.state.lock());
                self.admission.released.notify_all();
            }
            return;
        }
        let mut s = self.admission.state.lock();
        if !waiting {
            s.writes -= 1;
            s.long -= usize::from(self.kind == Kind::Long);
        }
        drop(s);
        self.admission.released.notify_all();
    }
}

/// Whether a request only reads: GETs, and the POST actions that compute
/// results without changing data.
pub fn is_read(method: &str, resource: &str) -> bool {
    if method.eq_ignore_ascii_case("GET") {
        return true;
    }
    if !method.eq_ignore_ascii_case("POST") {
        return false;
    }
    let r = resource.to_ascii_lowercase();
    let action = r.rsplit('/').next().unwrap_or("");
    let action = action.split('?').next().unwrap_or("");
    matches!(action, "executemdx" | "executemdxsetexpression")
        || (r.contains("views(")
            && action.strip_prefix(crate::compat::SCHEMA_ALIAS).and_then(|a| a.strip_prefix('.')) == Some("execute"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_requests() {
        assert!(is_read("GET", "Cubes('x')"));
        assert!(is_read("POST", "ExecuteMDX"));
        assert!(is_read("POST", concat!("Cubes('c')/Views('v')/", crate::schema_alias!(), ".Execute")));
        // (Only the actions there are: no other name starting the same way.)
        assert!(!is_read("POST", "ExecuteMDXCellValues"));
        assert!(!is_read("POST", concat!("Cubes('c')/", crate::schema_alias!(), ".Update")));
        assert!(!is_read("POST", concat!("Processes('p')/", crate::schema_alias!(), ".ExecuteWithReturn")));
        assert!(!is_read("PATCH", "Cubes('c')"));
        // Running a process or a chore is no read (a view's execution is).
        assert!(!is_read("POST", concat!("Processes('p')/", crate::schema_alias!(), ".Execute")));
        assert!(!is_read("POST", concat!("Chores('c')/", crate::schema_alias!(), ".Execute")));
        assert_eq!(kind("POST", concat!("Processes('p')/", crate::schema_alias!(), ".Execute"), 20), Kind::Long);
        assert_eq!(
            kind("POST", concat!("Processes('p')/", crate::schema_alias!(), ".ExecuteWithReturn"), 0),
            Kind::Long
        );
        assert_eq!(kind("POST", "ExecuteProcessWithReturn", 900), Kind::Long);
        assert_eq!(kind("POST", concat!("Chores('c')/", crate::schema_alias!(), ".Execute"), 0), Kind::Long);
        assert_eq!(kind("POST", "ExecuteCubeDrillthrough", 100), Kind::Long);
        assert_eq!(kind("POST", "ExecuteRelationalDrillthrough", 100), Kind::Long);
        assert_eq!(
            kind(
                "POST",
                concat!("Cellsets('x')/Cells(0)/DrillthroughScripts('d')/", crate::schema_alias!(), ".Execute"),
                0
            ),
            Kind::Long
        );
        assert_eq!(kind("GET", "Cellsets('x')/Cells(0)/DrillthroughScripts", 0), Kind::Read);
        assert_eq!(kind("PATCH", "Processes('p')", 900), Kind::Write);
        assert_eq!(kind("POST", concat!("Cubes('c')/", crate::schema_alias!(), ".Update"), 300), Kind::Write);
        assert_eq!(kind("POST", concat!("Cubes('c')/", crate::schema_alias!(), ".UpdateCells"), 1 << 20), Kind::Long);
        assert_eq!(kind("POST", "ExecuteMDX", 1 << 20), Kind::Read);
        assert_eq!(kind("GET", "Processes('p')", 0), Kind::Read);
    }

    /// A short write does not wait for a long one (with reads on every
    /// core one write runs at a time: a load held every cell write for as
    /// long as it ran); long writes wait for each other, and short ones
    /// for short ones.
    #[test]
    fn short_writes_pass_long_ones() {
        let a = Admission::with(true, 1);
        let load = a.enter_as(Kind::Long);
        std::thread::scope(|s| {
            // (On a thread of its own: a thread holds one place.)
            s.spawn(|| {
                // Admitted beside the load (were it not, this would wait for
                // ever: the load is held until the end).
                let cell = a.enter_as(Kind::Write);
                {
                    let s = a.state.lock();
                    assert_eq!((s.writes, s.long), (2, 1));
                }
                // Another short write waits for this one.
                admitted_after_release(&a, Kind::Write, cell);
            });
        });
        // Another long write waits for the load.
        admitted_after_release(&a, Kind::Long, load);
        assert_eq!(*a.state.lock(), State { writes: 0, long: 0, next_ticket: [2, 2], serving: [2, 2] });
    }

    /// A write of `kind`, sent while `held` runs, is admitted only once
    /// `held` is let go of. (By order, not by time: the time a waiting write
    /// was measured from began when its thread did, which on a loaded
    /// machine was long after the wait it was to measure, and it was found
    /// to have waited less than it had.)
    fn admitted_after_release(a: &Admission, kind: Kind, held: Permit<'_>) {
        use std::sync::atomic::AtomicBool;
        let released = AtomicBool::new(false);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                let _next = a.enter_as(kind);
                released.load(Ordering::SeqCst)
            });
            // Let go of once the write waits (it is admitted, wrongly, or
            // waits, within the bound).
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while a.waiters.load(Ordering::SeqCst) == 0 && !waiter.is_finished() {
                assert!(std::time::Instant::now() < deadline, "the write neither waits nor is admitted");
                std::thread::sleep(Duration::from_millis(1));
            }
            // (Some more time to be admitted in, were it to be.)
            std::thread::sleep(Duration::from_millis(30));
            released.store(true, Ordering::SeqCst);
            drop(held);
            assert!(waiter.join().unwrap(), "a write ({kind:?}) admitted while the one before it held its place");
        });
    }

    /// A write that waits gives its place to the next one and takes it
    /// back when its wait is over; waits within waits count once.
    #[test]
    fn waiting_writes_give_their_place_up() {
        let a = Admission::with(true, 1);
        saltydb_core::cancel::set_wait_hook(waiting);
        let first = a.enter(false);
        assert_eq!(a.state.lock().writes, 1);
        let wait = saltydb_core::cancel::waiting_for(|| "a majority".into());
        let inner = saltydb_core::cancel::waiting_for(|| "the disk".into());
        assert_eq!(a.state.lock().writes, 0);
        // Another write gets in meanwhile (one core: it would wait otherwise).
        std::thread::scope(|s| {
            s.spawn(|| {
                let second = a.enter(false);
                assert_eq!(a.state.lock().writes, 1);
                drop(second);
            });
        });
        drop(inner);
        assert_eq!(a.state.lock().writes, 0);
        drop(wait);
        assert_eq!(a.state.lock().writes, 1);
        drop(first);
        assert_eq!(a.state.lock().writes, 0);
        // A permit dropped while its thread waits is not counted down twice.
        let third = a.enter(false);
        let wait = saltydb_core::cancel::waiting_for(|| "a lock".into());
        drop(third);
        drop(wait);
        assert_eq!(*a.state.lock(), State { writes: 0, long: 0, next_ticket: [3, 0], serving: [3, 0] });
    }

    #[test]
    fn writes_wait_for_free_cores() {
        let a = Admission::with(true, 2);
        let r = a.enter(true);
        let w = a.enter(false); // one write always runs
        {
            assert_eq!((a.reads.load(Ordering::Relaxed), a.state.lock().writes), (1, 1));
        }
        let started = std::time::Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                drop(w);
            });
            let _w2 = a.enter(false);
            assert!(started.elapsed() >= Duration::from_millis(40));
        });
        drop(r);
        assert_eq!(a.reads.load(Ordering::Relaxed), 0);
    }
}
