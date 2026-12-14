//! Rules read under a router, as every read of a clustered database is:
//! where the node serves the cube and every cube its rules lead to, the
//! cells are worked out as a single database works them out (the same
//! values by the same paths, counted); where one of those cubes is another
//! node's, the same values by the paths that ask the router.

use saltydb_core::config::SyncMode;
use saltydb_core::rules::{self, CellRouter};
use saltydb_core::{CellValue, CellWrite, Cube, Database, DatabaseConfig, ElementId, ElementType, Model, Op, Result};

/// A router over one model: the cubes named are another node's (their
/// cells are read through it, one request each, counted), the rest this
/// node's.
struct Router {
    elsewhere: Vec<&'static str>,
    asked: std::sync::atomic::AtomicUsize,
    /// Requests for many cells at once: how many, how many under way now,
    /// and the most there were under way at one time.
    trips: std::sync::atomic::AtomicUsize,
    under_way: std::sync::atomic::AtomicUsize,
    most_under_way: std::sync::atomic::AtomicUsize,
}

impl Router {
    fn of(elsewhere: &[&'static str]) -> Router {
        Router {
            elsewhere: elsewhere.to_vec(),
            asked: Default::default(),
            trips: Default::default(),
            under_way: Default::default(),
            most_under_way: Default::default(),
        }
    }

    fn asked(&self) -> usize {
        self.asked.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl CellRouter for Router {
    fn read(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> Result<CellValue> {
        if !self.local(cube) {
            self.asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        model.read_cell(cube, coords)
    }

    fn read_many(&self, model: &Model, cube: &Cube, coords: saltydb_core::places::Places) -> Result<Vec<CellValue>> {
        use std::sync::atomic::Ordering::SeqCst;
        self.trips.fetch_add(1, SeqCst);
        let now = self.under_way.fetch_add(1, SeqCst) + 1;
        self.most_under_way.fetch_max(now, SeqCst);
        // (As long as a round trip to another node takes.)
        std::thread::sleep(std::time::Duration::from_millis(40));
        let values = coords.rows().map(|c| model.read_cell(cube, c)).collect();
        self.under_way.fetch_sub(1, SeqCst);
        values
    }

    fn local(&self, cube: &Cube) -> bool {
        !self.elsewhere.iter().any(|n| n.eq_ignore_ascii_case(cube.name()))
    }
}

const LEAVES: usize = 120;

/// `Big` (A x B x M) with `Revenue = Units * DB('Rates', !A, !B)`, and
/// `Rates` (A x B), and a third cube the rule reads too, `Factor` (A x F).
fn build() -> (tempfile::TempDir, std::sync::Arc<Database>) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for d in ["A", "B"] {
        ops.push(Op::CreateDimension { name: d.into() });
        let add =
            |n: String, t| Op::AddElement { dimension: d.into(), hierarchy: String::new(), name: n, element_type: t };
        let edge = |p: String, c: String| Op::AddEdge {
            dimension: d.into(),
            hierarchy: String::new(),
            parent: p,
            child: c,
            weight: 1.0,
        };
        ops.push(add("All".into(), ElementType::Consolidated));
        for g in 0..LEAVES / 20 {
            ops.push(add(format!("G{g}"), ElementType::Consolidated));
            ops.push(edge("All".into(), format!("G{g}")));
        }
        for i in 0..LEAVES {
            ops.push(add(format!("e{i}"), ElementType::Numeric));
            ops.push(edge(format!("G{}", i / 20), format!("e{i}")));
        }
    }
    ops.push(Op::CreateDimension { name: "M".into() });
    for m in ["Units", "Revenue", "Twice"] {
        ops.push(Op::AddElement {
            dimension: "M".into(),
            hierarchy: String::new(),
            name: m.into(),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateDimension { name: "F".into() });
    ops.push(Op::AddElement {
        dimension: "F".into(),
        hierarchy: String::new(),
        name: "f".into(),
        element_type: ElementType::Numeric,
    });
    ops.push(Op::CreateCube { name: "Factor".into(), dimensions: vec!["A".into(), "F".into()] });
    ops.push(Op::CreateCube { name: "Rates".into(), dimensions: vec!["A".into(), "B".into()] });
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let big = model.cube("Big").unwrap();
    let id = |n: &str| model.resolve(big, &[n.into(), "e0".into(), "Units".into()]).unwrap()[0];
    let ids: Vec<u32> = (0..LEAVES).map(|i| id(&format!("e{i}"))).collect();
    let units = model.resolve(big, &["e0".into(), "e0".into(), "Units".into()]).unwrap()[2];
    let only = model.resolve(model.cube("Factor").unwrap(), &["e0".into(), "f".into()]).unwrap()[1];
    drop(model);
    let mut factor = Vec::new();
    let mut rates = Vec::new();
    let mut cells = Vec::new();
    for a in 0..LEAVES {
        factor.push(CellWrite { coords: vec![ids[a], only], value: CellValue::Number((a % 4) as f64 + 0.5) });
        for b in 0..LEAVES {
            if (a + b) % 3 == 0 {
                rates.push(CellWrite {
                    coords: vec![ids[a], ids[b]],
                    value: CellValue::Number(((a * 7 + b) % 11) as f64 / 4.0 + 0.25),
                });
            }
            if (a * 3 + b) % 5 != 0 {
                cells.push(CellWrite {
                    coords: vec![ids[a], ids[b], units],
                    value: CellValue::Number(((a + 2 * b) % 13) as f64 + 1.0),
                });
            }
        }
    }
    db.execute(vec![
        Op::WriteCells { cube: "Factor".into(), cells: factor },
        Op::WriteCells { cube: "Rates".into(), cells: rates },
        Op::WriteCells { cube: "Big".into(), cells },
    ])
    .unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Big".into(),
        rules: Some(
            "['Revenue'] = N: ['Units'] * DB('Rates', !A, !B) * DB('Factor', !A, 'f');\n['Twice'] = N: ['Revenue'] * 2;"
                .into(),
        ),
    }])
    .unwrap();
    (dir, db)
}

/// The totals a test asks for: the grand total and every pair of groups,
/// of each rule measure.
fn totals(model: &Model) -> Vec<Vec<ElementId>> {
    let big = model.cube("Big").unwrap();
    let mut out = Vec::new();
    let groups: Vec<String> =
        std::iter::once("All".to_string()).chain((0..LEAVES / 20).map(|g| format!("G{g}"))).collect();
    for m in ["Revenue", "Twice"] {
        for a in &groups {
            for b in &groups {
                out.push(model.resolve(big, &[a.as_str().into(), b.as_str().into(), m.into()]).unwrap());
            }
        }
    }
    out
}

fn read(model: &Model, coords: &[Vec<ElementId>], router: Option<&Router>) -> (Vec<CellValue>, rules::stats::Stats) {
    let big = model.cube("Big").unwrap();
    let refs: Vec<&[ElementId]> = coords.iter().map(Vec::as_slice).collect();
    let _ = rules::stats::take();
    let values = match router {
        Some(r) => rules::with_router(r, || rules::with_remote_memo(|| model.read_many(big, &refs))).unwrap(),
        None => model.read_many(big, &refs).unwrap(),
    };
    (values, rules::stats::take())
}

#[test]
fn rules_whose_cubes_are_all_here_are_read_as_on_one_database() {
    // (A database each: nothing one read keeps is there for the next.)
    let alone = {
        let (_d, db) = build();
        let model = db.model();
        read(&model, &totals(&model), None)
    };
    assert!(alone.0.iter().all(|v| matches!(v, CellValue::Number(x) if *x > 0.0)), "the totals hold values");
    let here = {
        let (_d, db) = build();
        let model = db.model();
        let router = Router::of(&[]);
        let got = read(&model, &totals(&model), Some(&router));
        assert_eq!(router.asked(), 0);
        got
    };
    let elsewhere = {
        let (_d, db) = build();
        let model = db.model();
        let router = Router::of(&["Factor"]);
        let got = read(&model, &totals(&model), Some(&router));
        let trips = router.trips.load(std::sync::atomic::Ordering::SeqCst);
        assert!(router.asked() + trips > 0, "the cube of another node is asked for through the router");
        got
    };
    // The same values, to the bit, whichever way.
    assert_eq!(here.0, alone.0);
    assert_eq!(elsewhere.0, alone.0);
    // With everything here, the same work as a database on its own; with a
    // cube elsewhere, the rule's leaves are evaluated one by one.
    assert_eq!(here.1.reads, alone.1.reads, "here: {:?}\nalone: {:?}", here.1, alone.1);
    assert!(
        elsewhere.1.reads > alone.1.reads.saturating_mul(10).max(1000),
        "elsewhere: {:?}\nalone: {:?}",
        elsewhere.1,
        alone.1
    );
}

/// After a write, what was kept of the totals is brought up to date under
/// a router that serves everything here, as on a database on its own: the
/// new values, and not all of the work again.
#[test]
fn kept_totals_follow_a_write_when_everything_is_here() {
    let run = |router: Option<Router>| {
        let (_d, db) = build();
        let coords = totals(&db.model());
        let first = read(&db.model(), &coords, router.as_ref());
        let model = db.model();
        let big = model.cube("Big").unwrap();
        let at = model.resolve(big, &["e6".into(), "e9".into(), "Units".into()]).unwrap();
        drop(model);
        db.execute(vec![Op::WriteCells {
            cube: "Big".into(),
            cells: vec![CellWrite { coords: at, value: CellValue::Number(1000.0) }],
        }])
        .unwrap();
        let second = read(&db.model(), &coords, router.as_ref());
        (first, second)
    };
    let (alone_first, alone_second) = run(None);
    let (here_first, here_second) = run(Some(Router::of(&[])));
    assert_eq!(here_first.0, alone_first.0);
    assert_eq!(here_second.0, alone_second.0);
    assert_ne!(alone_second.0, alone_first.0, "the write shows in the totals");
    assert_eq!(here_second.1.reads, alone_second.1.reads, "here: {:?}\nalone: {:?}", here_second.1, alone_second.1);
    // (Brought up to date from what changed, not worked out again.)
    assert!(alone_second.1.slices_updated >= 1, "{:?}", alone_second.1);
    assert_eq!(here_second.1.slices_updated, alone_second.1.slices_updated, "{:?}", here_second.1);
    assert_eq!(here_second.1.slices_computed, alone_second.1.slices_computed, "{:?}", here_second.1);
}

/// The cells of several cubes of other nodes that a block of rule cells
/// reads are asked for in one request a cube, the requests under way at
/// the same time; the values are those of a database on its own.
#[test]
fn the_cubes_of_other_nodes_are_asked_for_together() {
    use std::sync::atomic::Ordering::SeqCst;
    let alone = {
        let (_d, db) = build();
        let model = db.model();
        read(&model, &totals(&model), None)
    };
    let (_d, db) = build();
    let model = db.model();
    let router = Router::of(&["Rates", "Factor"]);
    let got = read(&model, &totals(&model), Some(&router));
    assert_eq!(got.0, alone.0);
    assert!(router.trips.load(SeqCst) >= 2, "a request for each cube");
    assert_eq!(router.most_under_way.load(SeqCst), 2, "both under way at once");
}

/// Work handed to another thread runs without its thread's router. Where
/// nothing was asked of the router first (whether the cubes read are on
/// this node), a rule's read of another cube there is refused: it would
/// read this node's copy of a cube that another node may hold. (It read
/// the copy, without a sign.) Work that comes from no router reads as a
/// database on its own does.
#[test]
fn a_rule_on_another_thread_does_not_read_a_cube_it_cannot_place() {
    let (_d, db) = build();
    let model = db.model();
    let big = model.cube("Big").unwrap();
    let cell = model.resolve(big, &["e3".into(), "e0".into(), "Revenue".into()]).unwrap();
    let alone = model.read_cell(big, &cell).unwrap();
    assert!(matches!(alone, CellValue::Number(x) if x > 0.0), "{alone:?}");
    let on_another_thread = |carried: saltydb_core::context::Carried| {
        std::thread::scope(|s| s.spawn(|| carried.run(|| model.read_cell(big, &cell))).join())
    };
    // From a thread without a router: read.
    let carried = saltydb_core::context::Carried::capture();
    assert_eq!(on_another_thread(carried).unwrap().unwrap(), alone);
    // From under a router that was asked nothing: refused (in a build
    // with assertions, loudly).
    let router = Router::of(&["Rates"]);
    let carried = rules::with_router(&router, saltydb_core::context::Carried::capture);
    let read = on_another_thread(carried);
    assert!(read.is_err() || read.as_ref().is_ok_and(|r| r.is_err()), "{read:?}");
    assert_eq!(router.asked(), 0);
    // The reads of a query under the router go on as they did: the paths
    // that hand work over ask first.
    let (values, _) = read_under(&model, &router);
    assert!(values.iter().all(|v| matches!(v, CellValue::Number(x) if *x > 0.0)));
}

/// A router that work handed to another thread can take along.
struct Shared(std::sync::Arc<Router>);

impl CellRouter for Shared {
    fn read(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> Result<CellValue> {
        self.0.read(model, cube, coords)
    }
    fn read_many(&self, model: &Model, cube: &Cube, coords: saltydb_core::places::Places) -> Result<Vec<CellValue>> {
        self.0.read_many(model, cube, coords)
    }
    fn local(&self, cube: &Cube) -> bool {
        self.0.local(cube)
    }
    fn shared(&self) -> Option<std::sync::Arc<dyn CellRouter + Send + Sync>> {
        Some(std::sync::Arc::new(Shared(self.0.clone())))
    }
}

/// A router that can be shared goes with work handed to another thread:
/// a rule's read of a cube another node holds asks it there, as on the
/// thread the work came from. (It stayed behind, and the cells of a query
/// worked out on the pool's threads read this node's copy of such cubes.)
#[test]
fn a_router_that_can_be_shared_goes_with_the_work() {
    let (_d, db) = build();
    let model = db.model();
    let big = model.cube("Big").unwrap();
    let cell = model.resolve(big, &["e3".into(), "e0".into(), "Revenue".into()]).unwrap();
    let alone = model.read_cell(big, &cell).unwrap();
    let router = Shared(std::sync::Arc::new(Router::of(&["Rates"])));
    let carried = rules::with_router(&router, saltydb_core::context::Carried::capture);
    assert_eq!(router.0.asked(), 0);
    let read = std::thread::scope(|s| s.spawn(|| carried.run(|| model.read_cell(big, &cell))).join());
    assert_eq!(read.unwrap().unwrap(), alone);
    assert!(router.0.asked() > 0, "the cube of another node was not asked for through the router");
    // (The thread is left without a router afterwards.)
    let after = std::thread::scope(|s| {
        s.spawn(|| {
            let carried = saltydb_core::context::Carried::capture();
            carried.run(|| model.read_cell(big, &cell))
        })
        .join()
    });
    assert_eq!(after.unwrap().unwrap(), alone);
}

fn read_under(model: &Model, router: &Router) -> (Vec<CellValue>, rules::stats::Stats) {
    read(model, &totals(model), Some(router))
}
