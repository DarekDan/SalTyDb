//! What a loader holds at most while it takes a store's cells (in a file
//! of its own: it counts every allocation of the test binary).

use saltydb_store::store::CellStore;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // (Counted as the new block beside the old one: what a block that
        // cannot grow where it lies takes while it is copied.)
        let live = LIVE.fetch_add(new_size, Ordering::Relaxed) + new_size;
        PEAK.fetch_max(live, Ordering::Relaxed);
        let p = System.realloc(ptr, layout, new_size);
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        p
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// One measurement at a time: they read one counter.
static MEASURING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The most held beyond what was held before `f`, and what `f` leaves held.
fn held<T>(f: impl FnOnce() -> T) -> (usize, usize, T) {
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let out = f();
    (PEAK.load(Ordering::Relaxed) - before, LIVE.load(Ordering::Relaxed) - before, out)
}

const ARITY: usize = 6;

/// Cell `i` of a store whose keys do not pack (six positions of 30 bits).
fn wide_cell(i: u32) -> [u32; ARITY] {
    [i % 13, 1 << 29, i / 7, 3, i % 1000, i]
}

/// The cells of a store without packed keys, loaded as an image gives them
/// (the few of the write buffer in no order, then the runs' in key order,
/// their number said first), take little more than the store they make:
/// their ids and values were held with the room they grew to by doubling
/// and then copied whole in key order (memory audits 7 and 27).
#[test]
fn a_wide_load_told_its_cells_holds_them_once() {
    let _one = MEASURING.lock().unwrap_or_else(|e| e.into_inner());
    let n = 600_000u32;
    let caps = [1usize << 30; ARITY];
    let load = |told: bool| {
        held(|| {
            let mut l = CellStore::loader(ARITY, &caps);
            if told {
                l.expect_numbers(u64::from(n));
            }
            // (The last cells first: they are not in key order.)
            for i in (n - 1000..n).chain(0..n - 1000) {
                l.push_number(&wide_cell(i), f64::from(i % 977) + 0.25);
            }
            l.finish()
        })
    };
    let (peak, kept, store) = load(true);
    assert_eq!(store.numeric_len(), n as usize);
    assert_eq!(store.get_number(&wide_cell(n - 1)), f64::from((n - 1) % 977) + 0.25);
    assert_eq!(store.get_number(&wide_cell(12_345)), f64::from(12_345 % 977) + 0.25);
    let cells = (ARITY * 4 + 8) * n as usize;
    println!("told: peak {peak} kept {kept} cells {cells}");
    // The ids and values once, the cells' places (4 bytes) while they are
    // put in order, and what the run adds (packed values, its filter).
    assert!(peak < cells + cells / 2, "peak {peak} for cells of {cells}");
    drop(store);
    let (peak, kept, store) = load(false);
    println!("not told: peak {peak} kept {kept} cells {cells}");
    assert_eq!(store.numeric_len(), n as usize);
}
