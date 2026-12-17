//! What a query's sets take while it runs: the most held and how many
//! blocks were asked for (in a file of its own: it counts every allocation
//! of the test binary).

use saltydb_core::compat::NAME_PREFIX;

use saltydb_core::config::{DatabaseConfig, SyncMode};
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::ops::Op;
use saltydb_core::{CellValue, CellWrite, Database, ElementType};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static BLOCKS: AtomicUsize = AtomicUsize::new(0);
/// Blocks of 16, 32 and 48 bytes held now (a tuple of one, two or three
/// members is one), and how many were held when the most was held.
static SMALL: [AtomicUsize; 3] = [AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0)];
static SMALL_AT_PEAK: [AtomicUsize; 3] = [AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0)];

/// Which of `SMALL` counts blocks of `size` bytes.
fn small(size: usize) -> Option<usize> {
    matches!(size, 16 | 32 | 48).then(|| size / 16 - 1)
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        if let Some(i) = small(layout.size()) {
            SMALL[i].fetch_add(1, Ordering::Relaxed);
        }
        if PEAK.fetch_max(live, Ordering::Relaxed) < live {
            for (at_peak, now) in SMALL_AT_PEAK.iter().zip(&SMALL) {
                at_peak.store(now.load(Ordering::Relaxed), Ordering::Relaxed);
            }
        }
        BLOCKS.fetch_add(1, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        if let Some(i) = small(layout.size()) {
            SMALL[i].fetch_sub(1, Ordering::Relaxed);
        }
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// One measurement at a time: they read one counter.
static MEASURING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// What `f` held at most beyond what was held before it, the blocks it
/// asked for, and how long it took.
fn held<T>(f: impl FnOnce() -> T) -> (usize, usize, std::time::Duration, T) {
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let blocks = BLOCKS.load(Ordering::Relaxed);
    let t = std::time::Instant::now();
    let out = f();
    let took = t.elapsed();
    (PEAK.load(Ordering::Relaxed).saturating_sub(before), BLOCKS.load(Ordering::Relaxed) - blocks, took, out)
}

/// A cube of docks by cranes by shifts with `cells` cells written at
/// random places.
fn lifts(docks: usize, cranes: usize, cells: usize) -> (tempfile::TempDir, std::sync::Arc<Database>) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (name, prefix, count) in [("Dock", "d", docks), ("Crane", "c", cranes), ("Shift", "s", 3)] {
        ops.push(Op::CreateDimension { name: name.into() });
        ops.push(Op::AddElement {
            dimension: name.into(),
            hierarchy: String::new(),
            name: format!("All {name}"),
            element_type: ElementType::Consolidated,
        });
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{prefix}{i}"),
                element_type: ElementType::Numeric,
            });
            ops.push(Op::AddEdge {
                dimension: name.into(),
                hierarchy: String::new(),
                parent: format!("All {name}"),
                child: format!("{prefix}{i}"),
                weight: 1.0,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Lifts".into(), dimensions: vec!["Dock".into(), "Crane".into(), "Shift".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Lifts").unwrap().clone();
    let id = |at: [String; 3]| model.resolve(&cube, &at.map(|n| n.as_str().into())).unwrap();
    let dock: Vec<u32> = (0..docks).map(|i| id([format!("d{i}"), "c0".into(), "s0".into()])[0]).collect();
    let crane: Vec<u32> = (0..cranes).map(|i| id(["d0".into(), format!("c{i}"), "s0".into()])[1]).collect();
    let shift: Vec<u32> = (0..3).map(|i| id(["d0".into(), "c0".into(), format!("s{i}")])[2]).collect();
    drop(model);
    let mut seed = 11u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let mut written = 0;
    while written < cells {
        let batch: Vec<CellWrite> = (0..100_000.min(cells - written))
            .map(|_| CellWrite {
                coords: vec![dock[rnd(docks)], crane[rnd(cranes)], shift[rnd(3)]],
                value: CellValue::Number((rnd(1000) + 1) as f64),
            })
            .collect();
        written += batch.len();
        db.execute(vec![Op::WriteCells { cube: "Lifts".into(), cells: batch }]).unwrap();
    }
    (dir, db)
}

/// The most the sets of large queries hold and what they cost (a
/// measurement: `--ignored --nocapture`).
#[test]
#[ignore = "memory measurement"]
fn memory_of_large_sets() {
    let _one = MEASURING.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, db) = lifts(1000, 1000, 800_000);
    let leaves = |d: &str| format!("{{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([{d}].[{d}])}}, 0)}}");
    let (docks, cranes, shifts) = (leaves("Dock"), leaves("Crane"), leaves("Shift"));
    let pairs = format!("WITH SET [Pairs] AS NONEMPTY({{{docks} * {cranes}}}, {{[Shift].[Shift].[s0]}}) ");
    let queries = [
        ("NON EMPTY docks x cranes x shifts on one axis", format!("SELECT NON EMPTY {{{docks} * {cranes} * {shifts}}} ON 0 FROM [Lifts]")),
        ("NON EMPTY docks x cranes on rows", format!("SELECT {{[Shift].[Shift].[s0]}} ON 0, NON EMPTY {{{docks} * {cranes}}} ON 1 FROM [Lifts]")),
        ("docks x cranes, all of them, on rows", format!("SELECT {{[Shift].[Shift].[s0]}} ON 0, {{{docks} * {cranes}}} ON 1 FROM [Lifts]")),
        ("a set of the query's on rows", format!("{pairs}SELECT {{[Shift].[Shift].[s0]}} ON 0, {{[Pairs]}} ON 1 FROM [Lifts]")),
        ("ORDER of a set of the query's", format!("{pairs}SELECT {{[Shift].[Shift].[s0]}} ON 0, {{ORDER([Pairs], [Shift].[Shift].[s0], BDESC)}} ON 1 FROM [Lifts]")),
        ("TOPCOUNT 10 of a set of the query's", format!("{pairs}SELECT {{[Shift].[Shift].[s0]}} ON 0, {{TOPCOUNT([Pairs], 10, [Shift].[Shift].[s0])}} ON 1 FROM [Lifts]")),
        ("HEAD 10 of the ORDER of a set of the query's", format!("{pairs}SELECT {{[Shift].[Shift].[s0]}} ON 0, {{HEAD(ORDER([Pairs], [Shift].[Shift].[s0], BDESC), 10)}} ON 1 FROM [Lifts]")),
        ("a member counting a FILTER of a set of the query's at 1,000 cells", format!("WITH SET [D] AS {docks} MEMBER [Shift].[Shift].[Busy] AS COUNT(FILTER([D], [Shift].[Shift].[All Shift] > 500)) SELECT {{[Shift].[Shift].[Busy]}} ON 0, {cranes} ON 1 FROM [Lifts]")),
    ];
    for (name, q) in &queries {
        let parsed = mdx::parse_query(q).unwrap();
        let model = db.model();
        // (The first run fills the cube's caches, which stay held: what is
        // told is the last run's, and the shortest time.)
        let (mut last, mut least) = ((0, 0, 0), std::time::Duration::MAX);
        let mut peaks = Vec::new();
        for _ in 0..3 {
            let (peak, blocks, took, rows) = held(|| {
                let r = mdx::execute(&model, &parsed, MdxOptions::default(), &AllowAll).unwrap();
                r.axes.get(r.axes.len().min(2).saturating_sub(1)).map_or(0, |a| a.tuples.len())
            });
            last = (peak, blocks, rows);
            least = least.min(took);
            peaks.push(peak / 100_000);
        }
        let ((peak, blocks, rows), took) = (last, least);
        println!("(peaks of the runs, in 0.1 MB: {peaks:?})");
        let small: Vec<usize> = SMALL_AT_PEAK.iter().map(|n| n.load(Ordering::Relaxed)).collect();
        println!(
            "{name}: {rows} tuples, peak {:.1} MB ({:.0} B a tuple), {blocks} blocks ({:.1} a tuple), {took:.2?}; blocks of 16/32/48 bytes held at the peak: {small:?}",
            peak as f64 / 1e6,
            peak as f64 / rows.max(1) as f64,
            blocks as f64 / rows.max(1) as f64
        );
    }
}

/// What a query held at most, the blocks it asked for and the tuples of
/// its last axis.
fn run(db: &Database, q: &str) -> (usize, usize, usize) {
    let (peak, blocks, rows, _) = run_counting(db, q);
    (peak, blocks, rows)
}

/// `run`, and the blocks of 16, 32 and 48 bytes held when the most was
/// held (a tuple of one, two or three members is one).
fn run_counting(db: &Database, q: &str) -> (usize, usize, usize, [usize; 3]) {
    let parsed = mdx::parse_query(q).unwrap();
    let model = db.model();
    let (peak, blocks, _, rows) = held(|| {
        let r = mdx::execute(&model, &parsed, MdxOptions::default(), &AllowAll).unwrap();
        r.axes.get(r.axes.len().min(2).saturating_sub(1)).map_or(0, |a| a.tuples.len())
    });
    let small = [0, 1, 2].map(|i| SMALL_AT_PEAK[i].load(Ordering::Relaxed));
    (peak, blocks, rows, small)
}

const DOCKS: usize = 4000;
const CRANES: usize = 25;

fn leaves(d: &str) -> String {
    format!("{{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([{d}].[{d}])}}, 0)}}")
}

/// `Order`, `TopCount` and `BottomCount` of a set of the query's order it
/// where it is held and copy the tuples they give: no copy of the set is
/// made first (a vector a tuple), nor one of the whole result to keep it
/// (two blocks a tuple of the set more than now).
#[test]
fn ordering_a_set_of_the_querys_copies_what_it_gives() {
    let _one = MEASURING.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, db) = lifts(DOCKS, CRANES, 60_000);
    let with = format!("WITH SET [D] AS {} ", leaves("Dock"));
    let rows = |set: &str| format!("{with}SELECT {{[Shift].[Shift].[s0]}} ON 0, {{{set}}} ON 1 FROM [Lifts]");
    // The set made and ten rows of it shown: what every query here does.
    let (_, base, n) = run(&db, &rows("HEAD([D], 10)"));
    assert_eq!(n, 10);
    for (set, most) in [
        ("TOPCOUNT([D], 10, [Shift].[Shift].[s0])", 11.0),
        ("BOTTOMCOUNT([D], 10, [Shift].[Shift].[s0])", 9.0),
        ("HEAD(ORDER([D], [Shift].[Shift].[s0], BDESC), 10)", 9.0),
        ("HEAD(ORDER([D], [Shift].[Shift].[s0], DESC), 10)", 11.0),
    ] {
        let (_, blocks, n) = run(&db, &rows(set));
        assert_eq!(n, 10, "{set}");
        let each = (blocks.saturating_sub(base)) as f64 / DOCKS as f64;
        println!("{set}: {each:.2} blocks a tuple of the set");
        assert!(each < most, "{set}: {each:.2} blocks a tuple of the set");
    }
}

/// A set function's result over a set of the query's is kept, for each
/// context it is worked out in, as the places of its tuples in the set
/// (four bytes a tuple), not as a copy of the tuples (a vector each).
#[test]
fn a_kept_result_is_the_places_of_its_tuples() {
    let _one = MEASURING.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, db) = lifts(DOCKS, CRANES, 60_000);
    let cranes = leaves("Crane");
    let with = format!("WITH SET [D] AS {} ", leaves("Dock"));
    let member = |value: &str| {
        format!(
            "{with}MEMBER [Shift].[Shift].[Lead] AS {value} SELECT {{[Shift].[Shift].[Lead]}} ON 0, {cranes} ON 1 FROM [Lifts]"
        )
    };
    // A value over the set at every crane, nothing ordered or kept.
    let (plain_peak, plain, n) = run(&db, &member("MAX([D], [Shift].[Shift].[s0])"));
    assert_eq!(n, CRANES);
    for (value, most) in [
        // (Every tuple passes.)
        ("COUNT(FILTER([D], [Shift].[Shift].[s0] < 2000))", 5.8),
        ("MAX(HEAD(ORDER([D], [Shift].[Shift].[s0], BDESC), 3), [Shift].[Shift].[s0])", 5.0),
        ("MAX(TOPCOUNT([D], 3, [Shift].[Shift].[s0]), [Shift].[Shift].[s0])", 5.0),
    ] {
        let (peak, blocks, n) = run(&db, &member(value));
        assert_eq!(n, CRANES);
        let each = (blocks as f64 - plain as f64) / (DOCKS * CRANES) as f64;
        let bytes = (peak as f64 - plain_peak as f64) / (DOCKS * CRANES) as f64;
        println!(
            "{value}: {each:.2} blocks and {bytes:.1} bytes at the peak a tuple and context more than a plain value"
        );
        assert!(each < most, "{value}: {each:.2} blocks a tuple and context");
    }
}

/// `TopCount` without a value takes the first tuples of its set: no more
/// of the set is made than those (a crossjoin of 100,000 tuples was made
/// for its first five).
#[test]
fn a_topcount_without_a_value_asks_for_its_first_tuples() {
    let _one = MEASURING.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, db) = lifts(DOCKS, CRANES, 60_000);
    let rows = |set: &str| format!("SELECT {{[Shift].[Shift].[s0]}} ON 0, {{{set}}} ON 1 FROM [Lifts]");
    let pairs = format!("{} * {}", leaves("Dock"), leaves("Crane"));
    let (_, head, n) = run(&db, &rows(&format!("HEAD({{{pairs}}}, 5)")));
    assert_eq!(n, 5);
    let (_, top, n) = run(&db, &rows(&format!("TOPCOUNT({{{pairs}}}, 5)")));
    assert_eq!(n, 5);
    let (_, bottom, n) = run(&db, &rows(&format!("BOTTOMCOUNT({{{pairs}}}, 5)")));
    assert_eq!(n, 5);
    println!("head {head}, top {top}, bottom {bottom} blocks");
    assert!(top < head + 2000, "{top} blocks for the first five, {head} for HEAD");
    assert!(bottom > DOCKS * CRANES, "the last five of the whole set");
}

/// While a grid of elements is read, the tuples of its axes are held once
/// (a vector each): what they set in the cube is beside them in two arrays,
/// not a second vector a tuple; an axis of one set is that set, not a copy
/// of it; and what NON EMPTY keeps of an axis stays where it is (memory
/// audit 28: two to four times the axis was held).
#[test]
fn a_grid_holds_the_tuples_of_its_axes_once() {
    let _one = MEASURING.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, db) = lifts(DOCKS, CRANES, 60_000);
    let (docks, cranes, shifts) = (leaves("Dock"), leaves("Crane"), leaves("Shift"));
    // Every pair on the rows: a tuple is a block of 32 bytes.
    let q = format!("SELECT {{[Shift].[Shift].[s0]}} ON 0, {{{docks} * {cranes}}} ON 1 FROM [Lifts]");
    let (peak, blocks, n, small) = run_counting(&db, &q);
    assert_eq!(n, DOCKS * CRANES);
    println!(
        "pairs on the rows: {:.0} B and {:.2} blocks a tuple, {} blocks of 32 bytes at the peak",
        peak as f64 / n as f64,
        blocks as f64 / n as f64,
        small[1]
    );
    assert!(small[1] < n + n / 5, "{} blocks of 32 bytes for {n} tuples", small[1]);
    assert!(blocks < n + n / 2, "{blocks} blocks for {n} tuples");
    // The same as a set of the query's: the set and the axis.
    let q = format!(
        "WITH SET [P] AS {{{docks} * {cranes}}} SELECT {{[Shift].[Shift].[s0]}} ON 0, {{[P]}} ON 1 FROM [Lifts]"
    );
    let (_, blocks, n, small) = run_counting(&db, &q);
    assert_eq!(n, DOCKS * CRANES);
    println!("a set of the query's on the rows: {} blocks of 32 bytes at the peak, {blocks} blocks", small[1]);
    // (The set, and the axis made of it: not a third time on the way.)
    assert!(blocks < 2 * n + n * 7 / 10, "{blocks} blocks for {n} tuples");
    assert!(small[1] < 2 * n + n / 5, "{} blocks of 32 bytes for {n} tuples", small[1]);
    // NON EMPTY triples on one axis: a block of 48 bytes each, those the
    // axis is found among and then those kept.
    let q = format!("SELECT NON EMPTY {{{docks} * {cranes} * {shifts}}} ON 0 FROM [Lifts]");
    let (_, blocks, n, small) = run_counting(&db, &q);
    assert!(n > 40_000, "{n}");
    println!("NON EMPTY triples: {n} tuples, {} blocks of 48 bytes at the peak, {blocks} blocks", small[2]);
    let all = DOCKS * CRANES * 3;
    assert!(small[2] < all + n / 2, "{} blocks of 48 bytes for {all} tuples, {n} of them kept", small[2]);
    // (What is kept is not copied: a block a kept tuple more. 2.37 blocks
    // a tuple of the axis as it is found, 2.55 with the copies.)
    assert!(blocks < all * 24 / 10 + n / 2, "{blocks} blocks for {all} tuples, {n} of them kept");
    // NON EMPTY pairs under a calculated member worked out from the cells
    // read: likewise.
    let q = format!(
        "WITH MEMBER [Shift].[Shift].[Twice] AS [Shift].[Shift].[s0] * 2 SELECT {{[Shift].[Shift].[Twice]}} ON 0, NON EMPTY {{{docks} * {cranes}}} ON 1 FROM [Lifts]"
    );
    let (_, _, n, small) = run_counting(&db, &q);
    assert!(n > 10_000, "{n}");
    println!("NON EMPTY pairs under a calculated member: {n} tuples, {} blocks of 32 bytes at the peak", small[1]);
    let all = DOCKS * CRANES;
    assert!(small[1] < all + n / 2, "{} blocks of 32 bytes for {all} tuples, {n} of them kept", small[1]);
}
