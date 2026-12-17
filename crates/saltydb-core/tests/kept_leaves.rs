//! Rule leaves consolidations work out are kept for later consolidations of
//! another shape over the same leaves (`rules::kept_leaves`), and never
//! given for cells that changed: a write to the cube or to a cube its rules
//! read, a rule change, a change of a dimension or of an attribute the
//! rules read, a sandbox's or a transaction's own cells. Each figure read
//! with the leaves kept is checked against the same read with nothing kept.
//!
//! The tests of this binary share the process's budget and kept leaves:
//! they run one at a time.

use std::sync::Mutex;

use saltydb_core::config::SyncMode;
use saltydb_core::rules::{self, stats, tuning};
use saltydb_core::{AttrValue, AttributeKind, CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Op};

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// One test at a time, each keeping every rule leaf whatever it took (by
/// default those cheaper than `tuning::KEPT_LEAF_NANOS` are not, which the
/// machine decides).
fn serial() -> (std::sync::MutexGuard<'static, ()>, tuning::Held) {
    let one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    (one, tuning::hold_time(&tuning::KEPT_LEAF_NANOS, 0))
}

fn add(d: &str, n: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: d.into(), hierarchy: String::new(), name: n.into(), element_type: t }
}

fn edge(d: &str, parent: &str, child: &str) -> Op {
    Op::AddEdge {
        dimension: d.into(),
        hierarchy: String::new(),
        parent: parent.into(),
        child: child.into(),
        weight: 1.0,
    }
}

const BRANCHES: usize = 40;
const RULES: &str =
    "['charge'] = N: IF(['volume'] > 50, ['volume'] * DB('Tariffs', !Period, 'rate'), ['volume'] * 2);\n\
                     ['levy'] = N: IF(['charge'] > 300, ['charge'] * ATTRN('Branch', !Branch, 'share'), 5);\n\
                     ['net'] = N: ['charge'] - ['levy'];";

/// A toll cube of branches (in four groups), months (in quarters) and
/// lines: the volume stored, the charge from a tariff cube, a levy by a
/// share each branch has, and the net.
fn tolls(dir: &std::path::Path) -> std::sync::Arc<Database> {
    let mut c = DatabaseConfig::in_dir("Tolls", dir);
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = vec![
        Op::CreateDimension { name: "Branch".into() },
        Op::CreateDimension { name: "Period".into() },
        Op::CreateDimension { name: "Line".into() },
        add("Branch", "Network", ElementType::Consolidated),
        add("Period", "Year", ElementType::Consolidated),
    ];
    for g in 0..4 {
        ops.push(add("Branch", &format!("g{g}"), ElementType::Consolidated));
        ops.push(edge("Branch", "Network", &format!("g{g}")));
    }
    for b in 0..BRANCHES {
        ops.push(add("Branch", &format!("b{b}"), ElementType::Numeric));
        ops.push(edge("Branch", &format!("g{}", b % 4), &format!("b{b}")));
    }
    for q in 1..=4 {
        ops.push(add("Period", &format!("Q{q}"), ElementType::Consolidated));
        ops.push(edge("Period", "Year", &format!("Q{q}")));
    }
    for m in 1..=12 {
        ops.push(add("Period", &format!("m{m}"), ElementType::Numeric));
        ops.push(edge("Period", &format!("Q{}", (m - 1) / 3 + 1), &format!("m{m}")));
    }
    for l in ["volume", "charge", "levy", "net", "rate"] {
        ops.push(add("Line", l, ElementType::Numeric));
    }
    ops.push(Op::AddAttribute { dimension: "Branch".into(), name: "share".into(), kind: AttributeKind::Numeric });
    ops.push(Op::CreateCube {
        name: "Tolls".into(),
        dimensions: vec!["Branch".into(), "Period".into(), "Line".into()],
    });
    ops.push(Op::CreateCube { name: "Tariffs".into(), dimensions: vec!["Period".into(), "Line".into()] });
    db.execute(ops).unwrap();
    let mut attrs = Vec::new();
    for b in 0..BRANCHES {
        attrs.push(Op::SetAttribute {
            dimension: "Branch".into(),
            hierarchy: String::new(),
            element: format!("b{b}"),
            attribute: "share".into(),
            value: Some(AttrValue::Number(0.05 + (b % 5) as f64 / 100.0)),
        });
    }
    db.execute(attrs).unwrap();
    let mut cells = Vec::new();
    for b in 0..BRANCHES {
        for m in 1..=12 {
            let v = ((b * 37 + m * 11) % 90 + 10) as f64;
            cells.push(CellWrite {
                coords: ids(&db, "Tolls", &[&format!("b{b}"), &format!("m{m}"), "volume"]),
                value: v.into(),
            });
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Tolls".into(), cells }]).unwrap();
    let mut rates = Vec::new();
    for m in 1..=12 {
        rates.push(CellWrite {
            coords: ids(&db, "Tariffs", &[&format!("m{m}"), "rate"]),
            value: (3.0 + m as f64 / 4.0).into(),
        });
    }
    db.execute(vec![Op::WriteCells { cube: "Tariffs".into(), cells: rates }]).unwrap();
    db.execute(vec![Op::SetRules { cube: "Tolls".into(), rules: Some(RULES.into()) }]).unwrap();
    db
}

fn ids(db: &Database, cube: &str, at: &[&str]) -> Vec<u32> {
    let model = db.model();
    model.resolve(model.cube(cube).unwrap(), &at.iter().map(|n| ElementSpec::new(*n)).collect::<Vec<_>>()).unwrap()
}

const LINES: [&str; 3] = ["charge", "levy", "net"];

/// A third: the groups' totals of the charge by quarter.
fn by_group_quarter() -> Vec<[String; 3]> {
    (0..4).flat_map(|g| (1..=4).map(move |q| [format!("g{g}"), format!("Q{q}"), "charge".into()])).collect()
}

/// The first shape: the quarters' totals of the lines over the network.
fn by_quarter() -> Vec<[String; 3]> {
    let mut out = Vec::new();
    for q in 1..=4 {
        for l in LINES {
            out.push(["Network".into(), format!("Q{q}"), l.into()]);
        }
    }
    out
}

/// The second: the groups' totals of the lines over the year.
fn by_group() -> Vec<[String; 3]> {
    let mut out = Vec::new();
    for g in 0..4 {
        for l in LINES {
            out.push([format!("g{g}"), "Year".into(), l.into()]);
        }
    }
    out
}

/// Reads cells of the toll cube through `model` (the database's, a
/// sandbox's or a transaction's).
fn read(db: &Database, model: &saltydb_core::Model, cells: &[[String; 3]]) -> Vec<f64> {
    let cube = model.cube("Tolls").unwrap();
    let coords: Vec<Vec<u32>> = cells.iter().map(|c| ids(db, "Tolls", &[&c[0], &c[1], &c[2]])).collect();
    let refs: Vec<&[u32]> = coords.iter().map(Vec::as_slice).collect();
    model.read_many(cube, &refs).unwrap().iter().map(|v| v.as_number().unwrap()).collect()
}

/// The same read with nothing kept and keeping nothing: what the cells
/// are worked out to from what they read. (Every cache of the cubes is
/// let go before it and after it.)
fn fresh(db: &Database, model: &saltydb_core::Model, cells: &[[String; 3]]) -> Vec<f64> {
    let _none = tuning::hold(&tuning::KEPT_LEAVES_BYTES, 0);
    let drop = || model.cubes().for_each(|c| c.drop_kept());
    drop();
    let v = read(db, model, cells);
    drop();
    v
}

/// (Leaves worked out, leaves found kept) by the read.
fn counted(f: impl FnOnce() -> Vec<f64>) -> (Vec<f64>, u64, u64) {
    stats::take();
    let v = f();
    let s = stats::take();
    (v, s.rule_leaves_computed, s.rule_leaves_reused)
}

/// Totals of another shape over the same rule leaves find them kept: none
/// is worked out again, and the totals are those worked out afresh.
#[test]
fn rule_leaves_are_reused_by_totals_of_another_shape() {
    let _one = serial();
    let dir = tempfile::tempdir().unwrap();
    let db = tolls(dir.path());
    let model = db.model();
    let (quarters, first, reused) = counted(|| read(&db, &model, &by_quarter()));
    // The charge at each branch and month (the levy's totals have a plan
    // of their own, the net's are the charge's less the levy's).
    assert_eq!((first, reused), (12 * BRANCHES as u64, 0));
    assert_eq!(rules::kept_leaves(model.cube("Tolls").unwrap()), 12 * BRANCHES);
    let (groups, computed, reused) = counted(|| read(&db, &model, &by_group()));
    assert_eq!((computed, reused), (0, first));
    assert_eq!(groups, fresh(&db, &model, &by_group()));
    assert_eq!(quarters, fresh(&db, &model, &by_quarter()));
    // With nothing kept, the second shape works every leaf out again.
    let _none = tuning::hold(&tuning::KEPT_LEAVES_BYTES, 0);
    model.cube("Tolls").unwrap().drop_kept();
    read(&db, &model, &by_quarter());
    let (_, computed, reused) = counted(|| read(&db, &model, &by_group()));
    assert_eq!((computed, reused), (0, 0), "nothing counted when nothing is kept");
    assert_eq!(rules::kept_leaves(model.cube("Tolls").unwrap()), 0);
    drop(_none);
    // Nor leaves that took less than `KEPT_LEAF_NANOS` each (here, all).
    let _dear = tuning::hold_time(&tuning::KEPT_LEAF_NANOS, 1_000_000_000);
    model.cube("Tolls").unwrap().drop_kept();
    let (again, computed, _) = counted(|| read(&db, &model, &by_quarter()));
    assert_eq!((again, computed), (quarters, 0));
    assert_eq!(rules::kept_leaves(model.cube("Tolls").unwrap()), 0);
}

/// Each change of what the rule leaves read: the leaves kept before it are
/// not given after it, and the totals read after it are those worked out
/// afresh.
#[test]
fn kept_rule_leaves_are_not_given_after_what_they_read_changes() {
    let _one = serial();
    type Change = fn(&Database);
    let changes: [(&str, Change); 6] = [
        ("a write to the cube", |db| {
            let at = ids(db, "Tolls", &["b3", "m2", "volume"]);
            db.execute(vec![Op::WriteCells {
                cube: "Tolls".into(),
                cells: vec![CellWrite { coords: at, value: 75.0.into() }],
            }])
            .unwrap();
        }),
        ("a write to a cube the rules read", |db| {
            let at = ids(db, "Tariffs", &["m5", "rate"]);
            db.execute(vec![Op::WriteCells {
                cube: "Tariffs".into(),
                cells: vec![CellWrite { coords: at, value: 9.5.into() }],
            }])
            .unwrap();
        }),
        ("a change of the rules", |db| {
            let rules = RULES.replace("['volume'] * 2", "['volume'] * 3");
            db.execute(vec![Op::SetRules { cube: "Tolls".into(), rules: Some(rules) }]).unwrap();
        }),
        ("a branch moved to another group", |db| {
            db.execute(vec![
                Op::DeleteEdge {
                    dimension: "Branch".into(),
                    hierarchy: String::new(),
                    parent: "g1".into(),
                    child: "b5".into(),
                },
                edge("Branch", "g2", "b5"),
            ])
            .unwrap();
        }),
        ("a new branch", |db| {
            db.execute(vec![add("Branch", "b99", ElementType::Numeric), edge("Branch", "g0", "b99")]).unwrap();
            let at = ids(db, "Tolls", &["b99", "m1", "volume"]);
            db.execute(vec![Op::WriteCells {
                cube: "Tolls".into(),
                cells: vec![CellWrite { coords: at, value: 80.0.into() }],
            }])
            .unwrap();
        }),
        ("an attribute the rules read", |db| {
            db.execute(vec![Op::SetAttribute {
                dimension: "Branch".into(),
                hierarchy: String::new(),
                element: "b7".into(),
                attribute: "share".into(),
                value: Some(AttrValue::Number(0.5)),
            }])
            .unwrap();
        }),
    ];
    for (what, change) in changes {
        let dir = tempfile::tempdir().unwrap();
        let db = tolls(dir.path());
        let groups_before = fresh(&db, &db.model(), &by_group());
        // The leaves kept: read for the quarters.
        read(&db, &db.model(), &by_quarter());
        assert!(rules::kept_leaves(db.model().cube("Tolls").unwrap()) > 0);
        change(&db);
        let model = db.model();
        // The groups, a shape not read before: every leaf worked out again.
        let (groups, computed, reused) = counted(|| read(&db, &model, &by_group()));
        // And kept for the cells as they are now.
        let (quarters, computed_after, _) = counted(|| read(&db, &model, &by_quarter()));
        let want = fresh(&db, &model, &by_group());
        assert_ne!(groups_before, want, "{what}: the change changes the totals");
        assert_eq!(groups, want, "{what}: the groups");
        assert_eq!(quarters, fresh(&db, &model, &by_quarter()), "{what}: the quarters");
        assert_eq!(reused, 0, "{what}: leaves kept before it");
        assert!(computed > 0, "{what}");
        assert_eq!(computed_after, 0, "{what}: the quarters after the groups");
    }
}

/// A sandbox's reads do not see the leaves kept for the base data, and keep
/// none of their own; so with a transaction's reads of its own writes, and
/// the base data's reads see neither. Here they changed a rate of the cube
/// the rules read: the toll cube read is the base data's own.
#[test]
fn kept_rule_leaves_stay_with_the_cells_they_were_worked_out_from() {
    let _one = serial();
    let dir = tempfile::tempdir().unwrap();
    let db = tolls(dir.path());
    let base_groups = fresh(&db, &db.model(), &by_group());
    read(&db, &db.model(), &by_quarter());
    db.execute(vec![
        Op::CreateSandbox { owner: "ann".into(), name: "Draft".into() },
        Op::SandboxWrite {
            owner: "ann".into(),
            name: "Draft".into(),
            cube: "Tariffs".into(),
            cells: vec![CellWrite { coords: ids(&db, "Tariffs", &["m8", "rate"]), value: 12.0.into() }],
        },
    ])
    .unwrap();
    let model = db.model();
    let view = model.sandbox("ann", "Draft").unwrap().view(&model);
    let (seen, _, reused) = counted(|| read(&db, &view, &by_group()));
    let kept = rules::kept_leaves(model.cube("Tolls").unwrap());
    let sandbox = fresh(&db, &view, &by_group());
    assert_ne!(sandbox, base_groups);
    assert_eq!(seen, sandbox);
    assert_eq!(reused, 0, "the base data's leaves, in the sandbox");
    // The base data's leaves are its own: those of the sandbox were not kept.
    assert_eq!(kept, 12 * BRANCHES, "the base data's leaves alone");
    read(&db, &db.model(), &by_quarter());
    let (base, _, reused) = counted(|| read(&db, &db.model(), &by_group()));
    assert!(reused > 0);
    assert_eq!(base, base_groups);
    // A transaction reads its own writes; others do not, until it commits.
    // (A shape neither has read: worked out from the leaves.)
    let base_cells = fresh(&db, &db.model(), &by_group_quarter());
    read(&db, &db.model(), &by_quarter());
    let mut tx = db.begin();
    tx.write_one("Tariffs", ids(&db, "Tariffs", &["m6", "rate"]), 20.0.into(), false).unwrap();
    let inside = tx.model();
    let (in_tx, _, reused_in) = counted(|| read(&db, &inside, &by_group_quarter()));
    assert_ne!(in_tx, base_cells);
    let (outside, _, reused) = counted(|| read(&db, &db.model(), &by_group_quarter()));
    assert_eq!(outside, base_cells, "outside the transaction");
    assert!(reused > 0);
    assert_eq!(in_tx, fresh(&db, &inside, &by_group_quarter()));
    assert_eq!(reused_in, 0, "the base data's leaves, in the transaction");
    tx.commit().unwrap();
    let model = db.model();
    read(&db, &model, &by_quarter());
    let (after, _, reused) = counted(|| read(&db, &model, &by_group_quarter()));
    assert!(reused > 0);
    assert_eq!(after, in_tx);
    assert_eq!(after, fresh(&db, &model, &by_group_quarter()));
}

/// Under a budget too small for every cube's leaves, what is kept stays
/// within it, and every total read is still what it works out to.
#[test]
fn kept_rule_leaves_stay_within_their_budget() {
    let _one = serial();
    let budget = 64 << 10;
    let _small = tuning::hold(&tuning::KEPT_LEAVES_BYTES, budget);
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let dbs: Vec<_> = dirs.iter().map(|d| tolls(d.path())).collect();
    let mut answers = Vec::new();
    for db in &dbs {
        answers.push((read(db, &db.model(), &by_quarter()), read(db, &db.model(), &by_group())));
        assert!(rules::kept_leaves_held() <= budget, "{} bytes held", rules::kept_leaves_held());
    }
    for (db, (q, g)) in dbs.iter().zip(&answers) {
        assert_eq!((read(db, &db.model(), &by_group()), read(db, &db.model(), &by_quarter())), (g.clone(), q.clone()));
        assert!(rules::kept_leaves_held() <= budget);
    }
    let kept: usize = dbs.iter().map(|db| rules::kept_leaves(db.model().cube("Tolls").unwrap())).sum();
    assert!(kept > 0 && kept < 4 * 3 * 12 * BRANCHES, "{kept} leaves kept of {}", 4 * 3 * 12 * BRANCHES);
    for db in &dbs {
        db.model().cube("Tolls").unwrap().drop_kept();
    }
}

/// Counts what the binary holds (for the measurement below).
struct Counting;

static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static PEAK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        use std::sync::atomic::Ordering::Relaxed;
        let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
        PEAK.fetch_max(live, Relaxed);
        std::alloc::System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        LIVE.fetch_sub(layout.size(), std::sync::atomic::Ordering::Relaxed);
        std::alloc::System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// First reads of totals of different shapes over the same rule leaves, as
/// a report opens one view after another: a toll cube of `SALTYDB_LEAF_SITES`
/// sites (default 20,000, in 100 regions) by 12 months by six measures,
/// each duty reading a total of 32 lanes of a passages cube and a tariff.
/// Each shape read once, in turn, with no leaves kept (`RuleLeafCacheMb`
/// 0, as before they were kept), with the budget the core starts with
/// (64 MB), and with 8 MB, as a server keeps them; time,
/// rule leaves worked out and reused, what is kept, and the most the
/// process held over what it held before the shapes.
#[test]
#[ignore = "performance measurement"]
fn first_reads_of_totals_of_other_shapes() {
    use std::sync::atomic::Ordering::Relaxed;
    // (As a server keeps them: leaves cheaper than `KEPT_LEAF_NANOS` not.)
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let sites: usize = std::env::var("SALTYDB_LEAF_SITES").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000);
    let build = |dir: &std::path::Path| {
        let mut c = DatabaseConfig::in_dir("Tollage", dir);
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        let mut ops = vec![
            Op::CreateDimension { name: "Site".into() },
            Op::CreateDimension { name: "Month".into() },
            Op::CreateDimension { name: "Measure".into() },
            Op::CreateDimension { name: "Lane".into() },
            add("Site", "All sites", ElementType::Consolidated),
            add("Month", "Year", ElementType::Consolidated),
            add("Lane", "All lanes", ElementType::Consolidated),
        ];
        for r in 0..100 {
            ops.push(add("Site", &format!("r{r}"), ElementType::Consolidated));
            ops.push(edge("Site", "All sites", &format!("r{r}")));
        }
        for s in 0..sites {
            ops.push(add("Site", &format!("s{s}"), ElementType::Numeric));
            ops.push(edge("Site", &format!("r{}", s % 100), &format!("s{s}")));
        }
        for q in 1..=4 {
            ops.push(add("Month", &format!("Q{q}"), ElementType::Consolidated));
            ops.push(edge("Month", "Year", &format!("Q{q}")));
        }
        for m in 1..=12 {
            ops.push(add("Month", &format!("m{m}"), ElementType::Numeric));
            ops.push(edge("Month", &format!("Q{}", (m - 1) / 3 + 1), &format!("m{m}")));
        }
        for l in 0..32 {
            ops.push(add("Lane", &format!("l{l}"), ElementType::Numeric));
            ops.push(edge("Lane", "All lanes", &format!("l{l}")));
        }
        for m in ["units", "rate", "duty", "levy", "net", "rebate", "margin", "cost"] {
            ops.push(add("Measure", m, ElementType::Numeric));
        }
        ops.push(Op::CreateCube {
            name: "Tollage".into(),
            dimensions: vec!["Site".into(), "Month".into(), "Measure".into()],
        });
        ops.push(Op::CreateCube {
            name: "Passages".into(),
            dimensions: vec!["Site".into(), "Month".into(), "Lane".into()],
        });
        ops.push(Op::CreateCube { name: "Tariff".into(), dimensions: vec!["Month".into(), "Measure".into()] });
        db.execute(ops).unwrap();
        let model = db.model();
        let (tollage, passages) = (model.cube("Tollage").unwrap(), model.cube("Passages").unwrap());
        let site = |s: usize| {
            model.resolve(tollage, &[format!("s{s}").as_str().into(), "m1".into(), "units".into()]).unwrap()[0]
        };
        let month = |m: usize| {
            model.resolve(tollage, &["s0".into(), format!("m{m}").as_str().into(), "units".into()]).unwrap()[1]
        };
        let units = model.resolve(tollage, &["s0".into(), "m1".into(), "units".into()]).unwrap()[2];
        let lane = |l: usize| {
            model.resolve(passages, &["s0".into(), "m1".into(), format!("l{l}").as_str().into()]).unwrap()[2]
        };
        let (mut f, mut t) = (Vec::new(), Vec::new());
        for s in 0..sites {
            for m in 1..=12 {
                f.push(CellWrite {
                    coords: vec![site(s), month(m), units],
                    value: ((((s * 7 + m) % 50) + 1) as f64).into(),
                });
                for l in (s % 4..32).step_by(4) {
                    t.push(CellWrite {
                        coords: vec![site(s), month(m), lane(l)],
                        value: (((s + l + m) % 9 + 1) as f64).into(),
                    });
                }
            }
        }
        drop(model);
        db.execute(vec![Op::WriteCells { cube: "Tollage".into(), cells: f }]).unwrap();
        db.execute(vec![Op::WriteCells { cube: "Passages".into(), cells: t }]).unwrap();
        let mut rates = Vec::new();
        for m in 1..=12 {
            rates.push(CellWrite {
                coords: ids(&db, "Tariff", &[&format!("m{m}"), "rate"]),
                value: (1.0 + m as f64 / 10.0).into(),
            });
        }
        db.execute(vec![Op::WriteCells { cube: "Tariff".into(), cells: rates }]).unwrap();
        db.execute(vec![Op::SetRules {
            cube: "Tollage".into(),
            rules: Some(
                "['duty'] = N: IF(['units'] > 10, ['units'] * DB('Tariff', !Month, 'rate') + DB('Passages', !Site, !Month, 'All lanes'), ['units']);\n\
                 ['levy'] = N: IF(['duty'] > 40, ['duty'] / 10, 1);\n\
                 ['net'] = N: ['duty'] - ['levy'];\n\
                 ['rebate'] = N: IF(['net'] > 60, ['net'] / 20, 0);\n\
                 ['margin'] = N: ['net'] - ['rebate'];\n\
                 ['cost'] = N: IF(['units'] > 25, ['duty'] / 3, ['duty'] / 2);"
                    .into(),
            ),
        }])
        .unwrap();
        db
    };
    let measures = "{[Measure].[Measure].[duty], [Measure].[Measure].[levy], [Measure].[Measure].[net], [Measure].[Measure].[rebate], [Measure].[Measure].[margin], [Measure].[Measure].[cost]}";
    let shapes = [
        ("the months' totals of six measures", format!("SELECT {{[Month].[Month].[Year].Children, [Month].[Month].[Q1].Children, [Month].[Month].[Q2].Children, [Month].[Month].[Q3].Children, [Month].[Month].[Q4].Children}} ON 0, {measures} ON 1 FROM [Tollage] WHERE ([Site].[Site].[All sites])")),
        ("the regions' totals of six measures", format!("SELECT {measures} ON 0, {{[Site].[Site].[All sites].Children}} ON 1 FROM [Tollage] WHERE ([Month].[Month].[Year])")),
        ("the regions by quarter, net", "SELECT {[Month].[Month].[Year].Children} ON 0, {[Site].[Site].[All sites].Children} ON 1 FROM [Tollage] WHERE ([Measure].[Measure].[net])".to_string()),
        ("the year's total of each measure", format!("SELECT {measures} ON 0 FROM [Tollage] WHERE ([Site].[Site].[All sites], [Month].[Month].[Year])")),
    ];
    // (In turns, `SALTYDB_LEAF_ROUNDS` times: the machine's swings fall on
    // each alike.)
    let rounds: usize = std::env::var("SALTYDB_LEAF_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let configs = [("nothing kept", 0usize), ("64 MB", 64 << 20), ("8 MB", 8 << 20)];
    for (label, budget) in (0..rounds).flat_map(|_| configs) {
        let _budget = tuning::hold(&tuning::KEPT_LEAVES_BYTES, budget);
        let dir = tempfile::tempdir().unwrap();
        let db = build(dir.path());
        let model = db.model();
        let before = LIVE.load(Relaxed);
        PEAK.store(before, Relaxed);
        println!("{label}:");
        let mut all = std::time::Duration::ZERO;
        for (what, q) in &shapes {
            let parsed = saltydb_core::mdx::parse_query(q).unwrap();
            stats::take();
            let t = std::time::Instant::now();
            let r = saltydb_core::mdx::execute(
                &model,
                &parsed,
                saltydb_core::mdx::MdxOptions::default(),
                &saltydb_core::mdx::AllowAll,
            )
            .unwrap();
            let took = t.elapsed();
            all += took;
            let s = stats::take();
            let sum: f64 = r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).sum();
            println!(
                "  {what}: {took:?}, leaves worked out {} reused {} ({} ms looking and keeping), sum {sum}",
                s.rule_leaves_computed,
                s.rule_leaves_reused,
                s.ns_kept_leaves / 1_000_000
            );
        }
        let tollage = model.cube("Tollage").unwrap();
        println!(
            "  all {all:?}; kept {} leaves, {} MB of rule leaves (held in all {} MB, budget {} MB); peak {} MB over the start, {} MB held after",
            rules::kept_leaves(tollage),
            tollage.kept_parts().iter().find(|p| p.0 == "rule leaves").unwrap().1 >> 20,
            rules::kept_leaves_held() >> 20,
            budget >> 20,
            (PEAK.load(Relaxed) - before) >> 20,
            LIVE.load(Relaxed).saturating_sub(before) >> 20,
        );
        assert!(budget == 0 || rules::kept_leaves_held() <= budget);
        drop(model);
        for c in db.model().cubes() {
            c.drop_kept();
        }
    }
}
