//! Large writes of cells that are not a transaction's: what they hold at
//! most while they are applied and while they are replayed, and that they
//! write what a small write of the same cells writes. In a file of its own:
//! it counts every allocation of the test binary.

use saltydb_core::config::{DatabaseConfig, SyncMode};
use saltydb_core::ops::Op;
use saltydb_core::{CellValue, CellWrite, Database, ElementType};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
        PEAK.fetch_max(live, Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// One test at a time: the counts are the process's, and so is the number
/// of cells from which a write gives its cells up.
static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// From how many cells a write gives its cells up, as the engine has it.
const GIVEN: usize = 1 << 16;

fn config(dir: &std::path::Path) -> DatabaseConfig {
    let mut c = DatabaseConfig::in_dir("T", dir);
    c.storage.sync_mode = SyncMode::Never;
    c
}

/// A database with a cube `Grid` of `rows` numeric rows by 500 numeric
/// columns, a text column `Note` and a total `Total` after them.
fn grid(c: &DatabaseConfig, rows: usize) -> std::sync::Arc<Database> {
    let db = Database::open(c.clone()).unwrap();
    let mut ops = Vec::new();
    for (name, prefix, count) in [("R", "r", rows), ("C", "c", 500)] {
        ops.push(Op::CreateDimension { name: name.into() });
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{prefix}{i}"),
                element_type: ElementType::Numeric,
            });
        }
    }
    for (name, element_type) in [("Note", ElementType::String), ("Total", ElementType::Consolidated)] {
        ops.push(Op::AddElement { dimension: "C".into(), hierarchy: String::new(), name: name.into(), element_type });
    }
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
    db.execute(ops).unwrap();
    db
}

fn number(i: usize) -> CellWrite {
    CellWrite {
        coords: vec![(i / 500) as u32, (i % 500) as u32],
        value: CellValue::Number((i % 1000) as f64 * 0.25 + 1.0),
    }
}

fn mb(b: usize) -> f64 {
    b as f64 / (1 << 20) as f64
}

/// What one write of `n` cells holds at most over what was held before it
/// (the list of the cells, made before, not counted), how long it takes,
/// and what replaying it holds at most and how long that takes.
fn write_and_replay(n: usize, given: usize) -> (usize, std::time::Duration, usize, std::time::Duration) {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path());
    let db = grid(&c, n.div_ceil(500));
    let cells: Vec<CellWrite> = (0..n).map(number).collect();
    let was = saltydb_core::database::set_given_cells(given);
    let start = LIVE.load(Relaxed);
    PEAK.store(start, Relaxed);
    let t = std::time::Instant::now();
    db.execute(vec![Op::WriteCells { cube: "Grid".into(), cells }]).unwrap();
    let took = t.elapsed();
    let written = PEAK.load(Relaxed) - start;
    saltydb_core::database::set_given_cells(was);
    assert_eq!(db.model().cube("Grid").unwrap().stored_cells().0, n);
    drop(db);
    let start = LIVE.load(Relaxed);
    PEAK.store(start, Relaxed);
    let t = std::time::Instant::now();
    let db = Database::open(c).unwrap();
    let opened = t.elapsed();
    let replayed = PEAK.load(Relaxed) - start;
    let model = db.model();
    let cube = model.cube("Grid").unwrap();
    assert_eq!(cube.stored_cells().0, n);
    for i in [0, 1, n / 2, n - 1] {
        let cell = number(i);
        assert_eq!(model.read_cell(cube, &cell.coords).unwrap(), cell.value, "cell {i}");
    }
    (written, took, replayed, opened)
}

/// A large write that is not a transaction's holds its cells once while it
/// is applied (they were held as the cells asked for and as the cells
/// applied), and its record is replayed a part at a time (every cell of the
/// record was held again as the write to apply).
#[test]
fn a_large_write_holds_its_cells_once() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let n = 1_000_000;
    // (The cells as a list of two coordinates each.)
    let list = n * (std::mem::size_of::<CellWrite>() + 8);
    let (kept, ..) = write_and_replay(n, usize::MAX);
    let (given, _, replayed, _) = write_and_replay(n, GIVEN);
    println!(
        "{n} cells (a list of {:.0} MB) written: {:.0} MB at most over the list, {:.0} MB with the list kept; replayed: {:.0} MB at most",
        mb(list),
        mb(given),
        mb(kept),
        mb(replayed)
    );
    assert!(given + list / 2 < kept, "{given} bytes held with the cells given up, {kept} with them kept");
    assert!(given < list * 2, "{given} bytes held over a list of {list}");
    assert!(replayed < list * 2, "{replayed} bytes held to replay a list of {list}");
}

/// The same for two million cells, with the time (a measurement, run with
/// `--ignored --nocapture`, in a release build for the times).
#[test]
#[ignore = "memory measurement"]
fn memory_of_a_large_write() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let n = 2_000_000;
    for (how, given) in [("the list kept", usize::MAX), ("the list given up", GIVEN)] {
        for _ in 0..3 {
            let (written, took, replayed, opened) = write_and_replay(n, given);
            println!(
                "{n} cells in one write, {how}: {:.0} MB at most over the list, {:.2} s; replayed: {:.0} MB at most, {:.2} s",
                mb(written),
                took.as_secs_f64(),
                mb(replayed),
                opened.as_secs_f64()
            );
        }
    }
}

/// The cells of every kind a write takes, some of them twice.
fn mixed(rows: usize) -> Vec<CellWrite> {
    let mut cells = Vec::new();
    for r in 0..rows as u32 {
        cells.push(CellWrite { coords: vec![r, 0], value: CellValue::Number(r as f64 + 0.5) });
        // (A number as text, with blanks; text into a text cell, and a
        // number into one.)
        cells.push(CellWrite { coords: vec![r, 1], value: CellValue::String(format!("  {r}.25 ")) });
        cells.push(CellWrite { coords: vec![r, 500], value: CellValue::String(format!("note {r}")) });
        if r % 7 == 0 {
            cells.push(CellWrite { coords: vec![r, 500], value: CellValue::Number(r as f64) });
        }
        // (Written twice: the last one stays.)
        cells.push(CellWrite { coords: vec![r, 2], value: CellValue::Number(1.0) });
        cells.push(CellWrite { coords: vec![r, 2], value: CellValue::Number(-(r as f64)) });
    }
    cells
}

/// Every cell of the grid's first three columns and its text column.
fn read_all(db: &Database, rows: usize) -> Vec<CellValue> {
    let model = db.model();
    let cube = model.cube("Grid").unwrap();
    let mut out = Vec::new();
    for r in 0..rows as u32 {
        for c in [0, 1, 2, 500] {
            out.push(model.read_cell(cube, &[r, c]).unwrap());
        }
    }
    out
}

/// A write that gives its cells up writes what the same write with its
/// cells kept writes, of every kind of cell; increments add to it; a write
/// with a cell that is refused writes nothing; and replayed (the record a
/// part at a time) the cells are the same.
#[test]
fn a_write_that_gives_its_cells_up_writes_the_same() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    // (More cells than a part of a replayed record holds: 262,144.)
    let rows = 60_000;
    let mut all = Vec::new();
    for given in [usize::MAX, 1] {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path());
        let db = grid(&c, rows);
        let was = saltydb_core::database::set_given_cells(given);
        let cells = mixed(rows);
        assert!(cells.len() > 300_000);
        db.execute(vec![Op::WriteCells { cube: "Grid".into(), cells }]).unwrap();
        // Increments, in two operations of one write.
        let adds = |by: f64| -> Vec<CellWrite> {
            (0..rows as u32).map(|r| CellWrite { coords: vec![r, 0], value: CellValue::Number(by) }).collect()
        };
        db.execute(vec![
            Op::IncrementCells { cube: "Grid".into(), cells: adds(10.0) },
            Op::IncrementCells { cube: "Grid".into(), cells: adds(100.0) },
        ])
        .unwrap();
        // A total among the cells: nothing of the write is written.
        let mut refused: Vec<CellWrite> =
            (0..rows as u32).map(|r| CellWrite { coords: vec![r, 3], value: CellValue::Number(9.0) }).collect();
        refused.push(CellWrite { coords: vec![5, 501], value: CellValue::Number(9.0) });
        let e = db.execute(vec![Op::WriteCells { cube: "Grid".into(), cells: refused }]).unwrap_err();
        assert!(matches!(e, saltydb_core::Error::ConsolidatedWrite(_)), "{e}");
        saltydb_core::database::set_given_cells(was);
        let model = db.model();
        let cube = model.cube("Grid").unwrap();
        assert_eq!(model.read_cell(cube, &[5, 3]).unwrap(), CellValue::Number(0.0));
        assert_eq!(model.read_cell(cube, &[7, 0]).unwrap(), CellValue::Number(117.5));
        assert_eq!(model.read_cell(cube, &[7, 1]).unwrap(), CellValue::Number(7.25));
        assert_eq!(model.read_cell(cube, &[7, 2]).unwrap(), CellValue::Number(-7.0));
        assert_eq!(model.read_cell(cube, &[8, 500]).unwrap(), CellValue::String("note 8".into()));
        let now = read_all(&db, rows);
        drop(model);
        drop(db);
        let db = Database::open(c).unwrap();
        assert!(read_all(&db, rows) == now, "replayed, the cells differ (given from {given})");
        all.push(now);
    }
    assert!(all[0] == all[1], "the cells differ with the cells given up");
}

/// A large write that finds its cube held by a transaction waits for it and
/// then writes every cell (its cells, given up when it first tried, are
/// read back from its record).
#[test]
fn a_large_write_that_waits_for_a_transaction_writes_every_cell() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let db = grid(&config(dir.path()), 400);
    let n = 200_000;
    assert!(n >= GIVEN);
    let mut holder = db.begin();
    holder.lock_cube("Grid").unwrap();
    std::thread::scope(|s| {
        let write = s.spawn(|| {
            let t = std::time::Instant::now();
            let cells: Vec<CellWrite> = (0..n).map(number).collect();
            db.execute(vec![Op::WriteCells { cube: "Grid".into(), cells }]).unwrap();
            t.elapsed()
        });
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(!write.is_finished(), "the write did not wait for the transaction");
        holder.execute(vec![Op::WriteCells { cube: "Grid".into(), cells: vec![number(3)] }]).unwrap();
        holder.commit().unwrap();
        assert!(write.join().unwrap() >= std::time::Duration::from_millis(1000));
    });
    let model = db.model();
    let cube = model.cube("Grid").unwrap();
    assert_eq!(cube.stored_cells().0, n);
    for i in (0..n).step_by(997) {
        assert_eq!(model.read_cell(cube, &number(i).coords).unwrap(), number(i).value, "cell {i}");
    }
}

/// Increments of more cells than a part of a replayed record holds, some
/// cells more than once, add to the cells once each time they are asked
/// for, as they are applied, replayed a part at a time, and when the write
/// waited for a transaction that held its cube (its cells read back from
/// its record): the same cells as the same increments with their cells kept.
#[test]
fn a_large_increment_adds_once_applied_waited_for_and_replayed() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let rows = 600;
    let increments = || -> Vec<CellWrite> {
        let mut cells: Vec<CellWrite> = (0..rows * 500)
            .map(|i| CellWrite { coords: vec![(i / 500) as u32, (i % 500) as u32], value: CellValue::Number(0.5) })
            .collect();
        // (Asked for again, in the part after: added twice.)
        cells.extend((0..1000).map(|i| CellWrite { coords: vec![0, (i % 500) as u32], value: CellValue::Number(2.0) }));
        cells
    };
    let read = |db: &Database| -> Vec<CellValue> {
        let model = db.model();
        let cube = model.cube("Grid").unwrap();
        (0..rows as u32).flat_map(|r| [0, 1, 250, 499].map(|c| model.read_cell(cube, &[r, c]).unwrap())).collect()
    };
    let mut all = Vec::new();
    for (given, held) in [(usize::MAX, false), (GIVEN, false), (GIVEN, true)] {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path());
        let db = grid(&c, rows);
        let base: Vec<CellWrite> = (0..rows * 500).map(number).collect();
        db.execute(vec![Op::WriteCells { cube: "Grid".into(), cells: base }]).unwrap();
        let was = saltydb_core::database::set_given_cells(given);
        if held {
            let mut holder = db.begin();
            holder.lock_cube("Grid").unwrap();
            std::thread::scope(|s| {
                let write = s.spawn(|| {
                    db.execute(vec![Op::IncrementCells { cube: "Grid".into(), cells: increments() }]).unwrap()
                });
                std::thread::sleep(std::time::Duration::from_millis(500));
                assert!(!write.is_finished(), "the increments did not wait for the transaction");
                holder.commit().unwrap();
                write.join().unwrap();
            });
        } else {
            db.execute(vec![Op::IncrementCells { cube: "Grid".into(), cells: increments() }]).unwrap();
        }
        saltydb_core::database::set_given_cells(was);
        {
            let model = db.model();
            let cube = model.cube("Grid").unwrap();
            let base = |i: usize| match number(i).value {
                CellValue::Number(n) => n,
                _ => unreachable!(),
            };
            assert_eq!(model.read_cell(cube, &[0, 7]).unwrap(), CellValue::Number(base(7) + 0.5 + 4.0));
            assert_eq!(model.read_cell(cube, &[1, 7]).unwrap(), CellValue::Number(base(507) + 0.5));
        }
        let now = read(&db);
        drop(db);
        let db = Database::open(c).unwrap();
        assert!(read(&db) == now, "replayed, the cells differ (given from {given}, held {held})");
        all.push(now);
    }
    assert!(all[0] == all[1] && all[1] == all[2], "the cells differ with the cells given up");
}
