//! What a cube's caches hold, against what it says they hold (the figure
//! `Server.CacheMemoryMb` keeps the caches of all cubes within). In a file
//! of its own: it counts every allocation of the test binary.
//!
//! Each case fills one cube's caches the way queries do, then lets them go:
//! the bytes freed are what they held.

use saltydb_core::name_prefix;

use saltydb_core::compat::NAME_PREFIX;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::{CellValue, CellWrite, Database, DatabaseConfig, ElementType, Op};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        LIVE.fetch_add(new, Ordering::Relaxed);
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// One case at a time: the count is of the whole binary.
static ONE: Mutex<()> = Mutex::new(());

/// A dimension `name` with `groups` totals of `per` leaves each under `T`.
fn dim(ops: &mut Vec<Op>, name: &str, groups: usize, per: usize) {
    let add =
        |n: String, t| Op::AddElement { dimension: name.into(), hierarchy: String::new(), name: n, element_type: t };
    let edge = |p: String, c: String| Op::AddEdge {
        dimension: name.into(),
        hierarchy: String::new(),
        parent: p,
        child: c,
        weight: 1.0,
    };
    ops.push(Op::CreateDimension { name: name.into() });
    ops.push(add("T".into(), ElementType::Consolidated));
    for g in 0..groups {
        ops.push(add(format!("g{g}"), ElementType::Consolidated));
        ops.push(edge("T".into(), format!("g{g}")));
        for l in 0..per {
            ops.push(add(format!("g{g}l{l}"), ElementType::Numeric));
            ops.push(edge(format!("g{g}"), format!("g{g}l{l}")));
        }
    }
}

/// A cube `C` of `d` dimensions, the first two of 20 groups of 10 leaves,
/// the others of 2 groups of 2, with cells under every total; rules if
/// given.
fn cube(d: usize, rules: Option<&str>) -> (tempfile::TempDir, std::sync::Arc<Database>) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("M", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..d).map(|i| format!("D{i}")).collect();
    for (i, n) in names.iter().enumerate() {
        let (groups, per) = if i < 2 { (20, 10) } else { (2, 2) };
        dim(&mut ops, n, groups, per);
    }
    ops.push(Op::CreateCube { name: "C".into(), dimensions: names.clone() });
    db.execute(ops).unwrap();
    let model = db.model();
    let c = model.cube("C").unwrap().clone();
    let mut cells = Vec::new();
    for a in 0..200usize {
        for b in (a % 7..200).step_by(7) {
            let mut at: Vec<saltydb_core::ElementSpec> = vec![
                format!("g{}l{}", a / 10, a % 10).as_str().into(),
                format!("g{}l{}", b / 10, b % 10).as_str().into(),
            ];
            for i in 2..d {
                at.push(format!("g{}l{}", (a + i) % 2, (b + i) % 2).as_str().into());
            }
            cells.push(CellWrite { coords: model.resolve(&c, &at).unwrap(), value: CellValue::Number((a * b) as f64) });
        }
    }
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "C".into(), cells }]).unwrap();
    if let Some(r) = rules {
        db.execute(vec![Op::SetRules { cube: "C".into(), rules: Some(r.into()) }]).unwrap();
    }
    (dir, db)
}

/// Totals read cell by cell: every total of the first dimension with every
/// leaf of the second, the third at each of its totals, the others at their
/// tops.
fn read_totals(db: &Database, d: usize) {
    let model = db.model();
    let c = model.cube("C").unwrap();
    let tops: Vec<String> = std::iter::once("T".to_string()).chain((0..20).map(|g| format!("g{g}"))).collect();
    let leaves: Vec<String> = (0..200).map(|l| format!("g{}l{}", l / 10, l % 10)).collect();
    for a in &tops {
        for b in &leaves {
            for third in ["T", "g0", "g1"] {
                let mut at: Vec<saltydb_core::ElementSpec> = vec![a.as_str().into(), b.as_str().into(), third.into()];
                at.extend((3..d).map(|_| "T".into()));
                let coords = model.resolve(c, &at).unwrap();
                model.read_cell(c, &coords).unwrap();
            }
        }
    }
}

/// A grid of totals by a query: the slice cache.
fn query_grid(db: &Database, d: usize) {
    let model = db.model();
    let wher: Vec<String> = (2..d).map(|i| format!("[D{i}].[D{i}].[T]")).collect();
    let q = format!(
        "SELECT {{[D0].[D0].[T].Children}} ON 0, {{{NAME_PREFIX}FILTERBYLEVEL({{DESCENDANTS([D1].[D1].[T])}}, 0)}} ON 1 FROM [C]{}",
        if wher.is_empty() { String::new() } else { format!(" WHERE ({})", wher.join(", ")) }
    );
    let q = mdx::parse_query(&q).unwrap();
    mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
}

/// What the cube's caches hold (the bytes freed when they are let go) and
/// what the cube says they hold.
fn held(db: &Database) -> (usize, usize) {
    let model = db.model();
    let c = model.cube("C").unwrap().clone();
    drop(model);
    let said = c.kept_bytes();
    let parts: Vec<String> = c.kept_parts().iter().filter(|(_, b)| *b > 0).map(|(n, b)| format!("{n} {b}")).collect();
    println!("    ({})", parts.join(", "));
    let before = LIVE.load(Ordering::Relaxed);
    c.drop_kept();
    let after = LIVE.load(Ordering::Relaxed);
    (before.saturating_sub(after), said)
}

fn case(name: &str, d: usize, rules: Option<&str>, fill: impl Fn(&Database, usize)) -> (String, usize, usize) {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, db) = cube(d, rules);
    // (Once first: what a query sets up for good is not a cache.)
    fill(&db, d);
    held(&db);
    fill(&db, d);
    let (freed, said) = held(&db);
    (format!("{name}, {d} dimensions"), freed, said)
}

const RULES: &str = "['D1':'g0l0'] = N: ['D1':'g0l1'] * 2 + ['D1':'g0l2'];
['D2':'g1l0'] = N: ['D2':'g0l1'] * 3;
['D2':'g1l1'] = N: ['D2':'g0l0'] + ['D2':'g1l0'];";

/// What each kind of cache holds against what is said, for narrow and wide
/// cubes. Said is to be within a quarter above or below held: the budget
/// keeps the caches of all cubes within what it is told by it.
#[test]
fn what_caches_say_they_hold_is_what_they_hold() {
    let mut rows = Vec::new();
    for d in [3usize, 8] {
        rows.push(case("totals read one by one", d, None, read_totals));
        rows.push(case("a grid of totals", d, None, query_grid));
        rows.push(case("rule totals read one by one", d, Some(RULES), read_totals));
        rows.push(case("a grid of rule totals", d, Some(RULES), query_grid));
    }
    let mut wrong = Vec::new();
    println!("{:<45} {:>12} {:>12} {:>7}", "case", "held", "said", "said/held");
    for (name, freed, said) in &rows {
        let ratio = *said as f64 / (*freed).max(1) as f64;
        println!("{name:<45} {freed:>12} {said:>12} {ratio:>7.2}");
        if *freed > 64 * 1024 && !(0.75..=1.25).contains(&ratio) {
            wrong.push(format!("{name}: holds {freed} bytes, says {said}"));
        }
    }
    assert!(rows.iter().any(|(_, f, _)| *f > 64 * 1024), "no case filled its caches");
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// What a cube's caches took to work out is charged to it, by the reads of
/// another cube's rules too, and not to the cube whose rules read it; it
/// starts again when the caches are let go (`Server.CacheMemoryMb` gives
/// up the caches that cost least a byte first).
#[test]
fn reads_are_charged_to_the_cube_they_work_out() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, db) = cube(3, None);
    let dims: Vec<String> = (0..3).map(|i| format!("D{i}")).collect();
    db.execute(vec![Op::CreateCube { name: "R".into(), dimensions: dims }]).unwrap();
    db.execute(vec![Op::SetRules { cube: "R".into(), rules: Some("[] = N: DB('C', 'T', !D1, !D2) * 2;".into()) }])
        .unwrap();
    let model = db.model();
    let (c, r) = (model.cube("C").unwrap().clone(), model.cube("R").unwrap().clone());
    assert_eq!((c.kept_cost(), r.kept_cost()), (std::time::Duration::ZERO, std::time::Duration::ZERO));
    let q = concat!(
        "SELECT {[D0].[D0].[T].Children} ON 0, {",
        name_prefix!(),
        "FILTERBYLEVEL({DESCENDANTS([D1].[D1].[T])}, 0)} ON 1 FROM [R] WHERE ([D2].[D2].[T])"
    );
    let began = std::time::Instant::now();
    mdx::execute(&model, &mdx::parse_query(q).unwrap(), MdxOptions::default(), &AllowAll).unwrap();
    let took = began.elapsed();
    let (cost_c, cost_r) = (c.kept_cost(), r.kept_cost());
    println!("C {cost_c:?}, R {cost_r:?}, the query {took:?}");
    // C was read by R's rules alone; neither holds the other's time.
    assert!(cost_c > std::time::Duration::ZERO && cost_r > std::time::Duration::ZERO, "{cost_c:?} {cost_r:?}");
    assert!(cost_c + cost_r <= took, "{cost_c:?} + {cost_r:?} over {took:?}");
    c.drop_kept();
    assert_eq!(c.kept_cost(), std::time::Duration::ZERO);
    assert_eq!(r.kept_cost(), cost_r);
}
