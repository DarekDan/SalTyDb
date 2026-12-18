//! The rule engine's work counters on small fixed models, checked against
//! the figures kept in `tests/data/work_counters.json` in every test run:
//! more work (or less) than kept fails here, not only in a performance
//! baseline run on one machine (`tools/perf`). The models stay below every
//! size at which work is shared out to other threads (the counters are kept
//! per thread), so the figures are the same on any machine.
//!
//! After a change that moves a figure on purpose, look at what moved and
//! write the new figures: `SALTYDB_ACCEPT_COUNTERS=1 cargo test -p
//! saltydb-core --test work_counters`.

use saltydb_core::name_prefix;

use std::collections::BTreeMap;

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::{AttrValue, AttributeKind, CellValue, CellWrite, Database, DatabaseConfig, ElementType, Op};

/// How far a counter may move before the test fails: a tenth, as the
/// baseline runner allows.
const SLACK: f64 = 0.10;
/// The counters checked: work done (and work saved, through caches).
const COUNTERS: &[&str] = &[
    "reads",
    "consolidations",
    "consolidation_hits",
    "nonzero_sets",
    "nonzero_keys",
    "dense_cells",
    "consolidated_cells",
    "stored_scanned",
    "stored_scans",
    "stored_region_ids",
    "kernel_walked",
    "kernel_stored_walked",
    "kernel_rounds",
    "slices_computed",
    "closed_forms",
    "rule_leaves_computed",
    "rule_leaves_reused",
];

/// Every rule leaf a consolidation works out is kept, whatever it took (by
/// default leaves cheaper than `tuning::KEPT_LEAF_NANOS` are not: how many
/// are kept would follow the machine), and every non-zero set is kept for
/// the regions inside its own, whatever it took to list (by default sets
/// listed in less than `tuning::WIDE_SET_MICROS` are not: a store group's
/// set was found inside the product groups' one on a slow machine or build
/// and listed again on a fast one). Each test sets them; they all set them
/// alike.
fn keep_every_leaf() {
    saltydb_core::rules::tuning::KEPT_LEAF_NANOS.store(0, std::sync::atomic::Ordering::Relaxed);
    saltydb_core::rules::tuning::WIDE_SET_MICROS.store(0, std::sync::atomic::Ordering::Relaxed);
}

fn kept_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/work_counters.json")
}

/// The counters of the work done on this thread since they were last taken.
fn counters() -> BTreeMap<String, u64> {
    let s = saltydb_core::rules::stats::take();
    let all: BTreeMap<&str, u64> = [
        ("reads", s.reads),
        ("consolidations", s.consolidations),
        ("consolidation_hits", s.consolidation_hits),
        ("nonzero_sets", s.nonzero_sets),
        ("nonzero_keys", s.nonzero_keys),
        ("dense_cells", s.dense_cells),
        ("consolidated_cells", s.consolidated_cells),
        ("stored_scanned", s.stored_scanned),
        ("stored_scans", s.stored_scans),
        ("stored_region_ids", s.stored_region_ids),
        ("kernel_walked", s.kernel_walked),
        ("kernel_stored_walked", s.kernel_stored_walked),
        ("kernel_rounds", s.kernel_rounds),
        ("slices_computed", s.slices_computed),
        ("closed_forms", s.closed_forms),
        ("rule_leaves_computed", s.rule_leaves_computed),
        ("rule_leaves_reused", s.rule_leaves_reused),
    ]
    .into_iter()
    .collect();
    COUNTERS.iter().map(|c| (c.to_string(), all[c])).collect()
}

/// The figures that differ from those kept by more than [`SLACK`].
fn moved(kept: &BTreeMap<String, u64>, now: &BTreeMap<String, u64>) -> Vec<String> {
    let mut out = Vec::new();
    for c in COUNTERS {
        let (k, n) = (kept.get(*c).copied().unwrap_or(0), now.get(*c).copied().unwrap_or(0));
        if (n as f64 - k as f64).abs() > k as f64 * SLACK {
            let way = if n > k { "more work" } else { "less" };
            out.push(format!("{c}: {k} kept, {n} now ({way})"));
        }
    }
    out
}

/// Checks (or, with `SALTYDB_ACCEPT_COUNTERS=1`, writes) the figures of one
/// measurement. Tests of this binary run at once: the file is read and
/// written under one lock.
fn check(name: &str, now: BTreeMap<String, u64>) {
    static FILE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _held = FILE.lock().unwrap_or_else(|e| e.into_inner());
    let path = kept_path();
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| "{}".into());
    let mut kept: BTreeMap<String, BTreeMap<String, u64>> = serde_json::from_str(&text).unwrap();
    if std::env::var("SALTYDB_ACCEPT_COUNTERS").is_ok_and(|v| v == "1") {
        kept.insert(name.to_string(), now);
        std::fs::write(&path, serde_json::to_string_pretty(&kept).unwrap() + "\n").unwrap();
        return;
    }
    let Some(k) = kept.get(name) else {
        panic!("no figures kept for '{name}' in {}: run with SALTYDB_ACCEPT_COUNTERS=1", path.display())
    };
    let moved = moved(k, &now);
    assert!(
        moved.is_empty(),
        "work counters of '{name}' moved by more than a tenth (rerun with SALTYDB_ACCEPT_COUNTERS=1 once \
         the change is meant):\n  {}",
        moved.join("\n  ")
    );
}

fn dim(ops: &mut Vec<Op>, name: &str, total: &str, leaves: &[String], per: usize, prefix: &str) {
    let add = |n: &str, t| Op::AddElement {
        dimension: name.into(),
        hierarchy: String::new(),
        name: n.into(),
        element_type: t,
    };
    let edge = |p: &str, c: &str| Op::AddEdge {
        dimension: name.into(),
        hierarchy: String::new(),
        parent: p.into(),
        child: c.into(),
        weight: 1.0,
    };
    ops.push(Op::CreateDimension { name: name.into() });
    ops.push(add(total, ElementType::Consolidated));
    for (g, chunk) in leaves.chunks(per).enumerate() {
        let gn = format!("{prefix}{g}");
        ops.push(add(&gn, ElementType::Consolidated));
        ops.push(edge(total, &gn));
        for l in chunk {
            ops.push(add(l, ElementType::Numeric));
            ops.push(edge(&gn, l));
        }
    }
}

fn open(dir: &std::path::Path) -> std::sync::Arc<Database> {
    let mut c = DatabaseConfig::in_dir("W", dir);
    c.storage.sync_mode = SyncMode::Never;
    Database::open(c).unwrap()
}

fn grid_sum(r: &mdx::CellsetResult) -> f64 {
    r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).sum()
}

/// A balance carried from month to month on one desk, plus the month's net
/// result over every desk and line (a ledger's carried-forward line), read
/// cold for every unit at the last month, and every line at that month.
#[test]
fn a_balance_carried_forward() {
    keep_every_leaf();
    const UNITS: usize = 20;
    const DESKS: usize = 40;
    const LINES: usize = 12;
    const PER: usize = 8;
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let units: Vec<String> = (0..UNITS).map(|i| format!("u{i}")).collect();
    let desks: Vec<String> = (0..DESKS).map(|i| format!("d{i}")).collect();
    let lines: Vec<String> = (0..LINES).map(|i| format!("n{i}")).collect();
    let months: Vec<String> = (1..=12).map(|m| format!("m{m:02}")).collect();
    let mut ops = Vec::new();
    dim(&mut ops, "Unit", "All Units", &units, 5, "UG");
    dim(&mut ops, "Desk", "All Desks", &desks, 10, "DG");
    dim(&mut ops, "Line", "Net Result", &lines, 4, "LG");
    ops.push(Op::AddElement {
        dimension: "Line".into(),
        hierarchy: String::new(),
        name: "Carried".into(),
        element_type: ElementType::Numeric,
    });
    dim(&mut ops, "Month", "Year Total", &months, 3, "QG");
    ops.push(Op::AddAttribute { dimension: "Month".into(), name: "Before".into(), kind: AttributeKind::String });
    ops.push(Op::AddAttribute { dimension: "Month".into(), name: "Number".into(), kind: AttributeKind::Numeric });
    for (i, m) in months.iter().enumerate() {
        ops.push(Op::SetAttribute {
            dimension: "Month".into(),
            hierarchy: String::new(),
            element: m.clone(),
            attribute: "Number".into(),
            value: Some(AttrValue::Number((i + 1) as f64)),
        });
        if i > 0 {
            ops.push(Op::SetAttribute {
                dimension: "Month".into(),
                hierarchy: String::new(),
                element: m.clone(),
                attribute: "Before".into(),
                value: Some(AttrValue::Text(months[i - 1].clone())),
            });
        }
    }
    ops.push(Op::CreateCube {
        name: "Book".into(),
        dimensions: vec!["Unit".into(), "Month".into(), "Desk".into(), "Line".into()],
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Book").unwrap();
    // The month's net result of each unit, summed here as written.
    let mut net = vec![[0.0f64; 12]; UNITS];
    let mut by_line = vec![[0.0f64; LINES]; UNITS];
    let mut written = std::collections::HashMap::new();
    for u in 0..UNITS {
        for mi in 0..months.len() {
            for k in 0..PER {
                let desk = (u * 7 + mi * 11 + k * 13) % DESKS;
                let line = (u + k * 5) % LINES;
                let v = ((u + mi + k) % 17) as f64 - 6.0;
                *written.entry((u, mi, desk, line)).or_insert(0.0) = v;
            }
        }
    }
    let mut cells = Vec::new();
    for (&(u, mi, desk, line), &v) in &written {
        net[u][mi] += v;
        if mi == 11 {
            by_line[u][line] += v;
        }
        let coords = [units[u].as_str(), months[mi].as_str(), desks[desk].as_str(), lines[line].as_str()];
        let coords: Vec<_> = coords.iter().map(|s| (*s).into()).collect();
        cells.push(CellWrite { coords: model.resolve(cube, &coords).unwrap(), value: CellValue::Number(v) });
    }
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Book".into(), cells }]).unwrap();
    let rules = "[] = N: IF(ATTRN('Month', !Month, 'Number') > 12, 1, CONTINUE);
['Carried', 'd0'] = N: IF(ATTRN('Month', !Month, 'Number') = 1, 0,
    DB('Book', !Unit, ATTRS('Month', !Month, 'Before'), 'd0', 'Carried'))
  + DB('Book', !Unit, !Month, 'All Desks', 'Net Result');\n";
    db.execute(vec![Op::SetRules { cube: "Book".into(), rules: Some(rules.into()) }]).unwrap();
    // Carried at the last month: every month's net result (the first month
    // carries none in, and adds its own).
    let carried: Vec<f64> = (0..UNITS).map(|u| net[u].iter().sum()).collect();
    let one_month = mdx::parse_query(concat!(
        "SELECT {[Month].[Month].[m12]} ON 0, {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([Unit].[Unit])}, 0)} ON 1 \
         FROM [Book] WHERE ([Desk].[Desk].[All Desks], [Line].[Line].[Carried])"
    ))
    .unwrap();
    let _ = counters();
    let r = mdx::execute(&db.model(), &one_month, MdxOptions::default(), &AllowAll).unwrap();
    let got: Vec<f64> = r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).collect();
    assert_eq!(got, carried);
    check("a_balance_carried_forward/one_month", counters());

    // Cold again: every line of every unit at the last month.
    db.execute(vec![Op::SetRules { cube: "Book".into(), rules: None }]).unwrap();
    db.execute(vec![Op::SetRules { cube: "Book".into(), rules: Some(rules.into()) }]).unwrap();
    let every_line = mdx::parse_query(concat!(
        "SELECT {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([Line].[Line])}, 0)} ON 0, \
         {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([Unit].[Unit])}, 0)} ON 1 FROM [Book] \
         WHERE ([Desk].[Desk].[All Desks], [Month].[Month].[m12])"
    ))
    .unwrap();
    let _ = counters();
    let r = mdx::execute(&db.model(), &every_line, MdxOptions::default(), &AllowAll).unwrap();
    let want: f64 = by_line.iter().flatten().sum::<f64>() + carried.iter().sum::<f64>();
    assert_eq!(grid_sum(&r), want);
    check("a_balance_carried_forward/every_line", counters());
}

/// Revenue as quantity times a price of another cube, on few of the cells
/// (sparse), read cold at the grand total and by product group, then by
/// store group (its leaves kept from the groups' read).
#[test]
fn revenue_from_a_price_list() {
    keep_every_leaf();
    const PRODUCTS: usize = 60;
    const STORES: usize = 50;
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let products: Vec<String> = (0..PRODUCTS).map(|i| format!("p{i}")).collect();
    let stores: Vec<String> = (0..STORES).map(|i| format!("s{i}")).collect();
    let months: Vec<String> = (1..=12).map(|m| format!("m{m:02}")).collect();
    let mut ops = Vec::new();
    dim(&mut ops, "Product", "All Products", &products, 10, "PG");
    dim(&mut ops, "Store", "All Stores", &stores, 10, "SG");
    dim(&mut ops, "Month", "Year", &months, 3, "Q");
    ops.push(Op::CreateDimension { name: "Measure".into() });
    for m in ["Qty", "Revenue"] {
        ops.push(Op::AddElement {
            dimension: "Measure".into(),
            hierarchy: String::new(),
            name: m.into(),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Product".into(), "Store".into(), "Month".into(), "Measure".into()],
    });
    ops.push(Op::CreateCube { name: "Price".into(), dimensions: vec!["Product".into(), "Month".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let (sales, price) = (model.cube("Sales").unwrap(), model.cube("Price").unwrap());
    let price_of = |p: usize, m: usize| (1 + (p * 3 + m) % 9) as f64;
    let mut qty = std::collections::HashMap::new();
    for p in 0..PRODUCTS {
        for m in 0..12 {
            for k in 0..3 {
                *qty.entry((p, (p * 7 + m * 3 + k * 17) % STORES, m)).or_insert(0.0) = ((p + m + k) % 5 + 1) as f64;
            }
        }
    }
    let mut sales_cells = Vec::new();
    for (&(p, s, m), &q) in &qty {
        let at = [products[p].as_str(), stores[s].as_str(), months[m].as_str(), "Qty"];
        let at: Vec<_> = at.iter().map(|s| (*s).into()).collect();
        sales_cells.push(CellWrite { coords: model.resolve(sales, &at).unwrap(), value: CellValue::Number(q) });
    }
    let mut price_cells = Vec::new();
    for p in 0..PRODUCTS {
        for m in 0..12 {
            let at = [products[p].as_str().into(), months[m].as_str().into()];
            price_cells.push(CellWrite {
                coords: model.resolve(price, &at).unwrap(),
                value: CellValue::Number(price_of(p, m)),
            });
        }
    }
    drop(model);
    db.execute(vec![
        Op::WriteCells { cube: "Sales".into(), cells: sales_cells },
        Op::WriteCells { cube: "Price".into(), cells: price_cells },
    ])
    .unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Sales".into(),
        rules: Some("['Revenue'] = N: ['Qty'] * DB('Price', !Product, !Month);\n".into()),
    }])
    .unwrap();
    let revenue: f64 = qty.iter().map(|(&(p, _, m), &q)| q * price_of(p, m)).sum();
    let top = mdx::parse_query(
        "SELECT {[Measure].[Measure].[Revenue]} ON 0 FROM [Sales] \
         WHERE ([Product].[Product].[All Products], [Store].[Store].[All Stores], [Month].[Month].[Year])",
    )
    .unwrap();
    let _ = counters();
    let r = mdx::execute(&db.model(), &top, MdxOptions::default(), &AllowAll).unwrap();
    assert_eq!(grid_sum(&r), revenue);
    check("revenue_from_a_price_list/grand_total", counters());

    db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: None }]).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Sales".into(),
        rules: Some("['Revenue'] = N: ['Qty'] * DB('Price', !Product, !Month);\n".into()),
    }])
    .unwrap();
    let groups = mdx::parse_query(concat!(
        "SELECT {[Month].[Month].[Q0], [Month].[Month].[Q1], [Month].[Month].[Q2], [Month].[Month].[Q3]} ON 0, \
         {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([Product].[Product])}, 1)} ON 1 FROM [Sales] \
         WHERE ([Store].[Store].[All Stores], [Measure].[Measure].[Revenue])"
    ))
    .unwrap();
    let _ = counters();
    let r = mdx::execute(&db.model(), &groups, MdxOptions::default(), &AllowAll).unwrap();
    assert_eq!(r.cells.len(), 6 * 4);
    assert_eq!(grid_sum(&r), revenue);
    check("revenue_from_a_price_list/groups_by_quarter", counters());

    // The stores' totals, a shape over the same leaves with nothing changed:
    // each leaf is found kept, none is worked out again.
    let stores = mdx::parse_query(concat!(
        "SELECT {[Month].[Month].[Year]} ON 0, {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([Store].[Store])}, 1)} ON 1 \
         FROM [Sales] WHERE ([Product].[Product].[All Products], [Measure].[Measure].[Revenue])",
    ))
    .unwrap();
    let _ = counters();
    let r = mdx::execute(&db.model(), &stores, MdxOptions::default(), &AllowAll).unwrap();
    assert_eq!(r.cells.len(), 5);
    assert_eq!(grid_sum(&r), revenue);
    let now = counters();
    assert_eq!((now["rule_leaves_computed"], now["rule_leaves_reused"]), (0, qty.len() as u64));
    check("revenue_from_a_price_list/stores_after_groups", now);
}

/// The check itself: a figure a tenth above or below the kept one fails,
/// within a tenth passes, and a counter kept at zero allows none.
#[test]
fn a_figure_moved_by_more_than_a_tenth_is_reported() {
    let of = |pairs: &[(&str, u64)]| pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect::<BTreeMap<_, _>>();
    let kept = of(&[("reads", 100), ("consolidations", 0)]);
    assert!(moved(&kept, &of(&[("reads", 110)])).is_empty());
    assert!(moved(&kept, &of(&[("reads", 90)])).is_empty());
    assert_eq!(moved(&kept, &of(&[("reads", 111)])).len(), 1);
    assert_eq!(moved(&kept, &of(&[("reads", 89)])).len(), 1);
    assert_eq!(moved(&kept, &of(&[("reads", 100), ("consolidations", 1)])).len(), 1);
}
