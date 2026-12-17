//! Where rules can be non-zero, worked out the cheap way: scans of a cube
//! pinned below the leading positions of its keys, predicates tying one
//! dimension to another, and intersections whose parts are each large.
//! Values are checked against sums worked out here; the rule counters show
//! how the work was done.

use saltydb_core::config::SyncMode;
use saltydb_core::{
    AttrValue, AttributeKind, CellValue, CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Op,
};

fn open(dir: &std::path::Path) -> std::sync::Arc<Database> {
    let mut c = DatabaseConfig::in_dir("S", dir);
    c.storage.sync_mode = SyncMode::Never;
    Database::open(c).unwrap()
}

fn add(d: &str, n: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: d.into(), hierarchy: String::new(), name: n.into(), element_type: t }
}

fn edge(d: &str, p: &str, c: &str) -> Op {
    Op::AddEdge { dimension: d.into(), hierarchy: String::new(), parent: p.into(), child: c.into(), weight: 1.0 }
}

/// A dimension of `n` leaves `{prefix}{i}` under `All {d}`.
fn dimension(ops: &mut Vec<Op>, d: &str, prefix: &str, n: usize) {
    ops.push(Op::CreateDimension { name: d.into() });
    ops.push(add(d, &format!("All {d}"), ElementType::Consolidated));
    for i in 0..n {
        let e = format!("{prefix}{i}");
        ops.push(add(d, &e, ElementType::Numeric));
        ops.push(edge(d, &format!("All {d}"), &e));
    }
}

fn measures(ops: &mut Vec<Op>, d: &str, names: &[&str]) {
    ops.push(Op::CreateDimension { name: d.into() });
    for n in names {
        ops.push(add(d, n, ElementType::Numeric));
    }
}

fn write(db: &Database, cube: &str, cells: Vec<(Vec<String>, f64)>) {
    let model = db.model();
    let c = model.cube(cube).unwrap();
    let cells = cells
        .into_iter()
        .map(|(names, v)| CellWrite {
            coords: model.resolve(c, &names.iter().map(ElementSpec::new).collect::<Vec<_>>()).unwrap(),
            value: v.into(),
        })
        .collect();
    db.execute(vec![Op::WriteCells { cube: cube.into(), cells }]).unwrap();
}

fn number(db: &Database, cube: &str, names: &[&str]) -> f64 {
    let address: Vec<ElementSpec> = names.iter().map(|n| ElementSpec::new(*n)).collect();
    match db.read_cell(cube, &address).unwrap() {
        CellValue::Number(n) => n,
        CellValue::String(s) => panic!("text {s}"),
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0)
}

/// A total over months and units of a cube reading another cube's totals
/// over items and brasks: each month and unit is a consolidation there,
/// pinned in the positions its keys sort by last. After a few of them the
/// shape is scanned once with month and unit open; the rest are lookups,
/// and a write is seen at once.
#[test]
fn repeated_scans_of_one_shape_are_answered_from_one_scan() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Month", "m", 6);
    dimension(&mut ops, "Unit", "u", 5);
    dimension(&mut ops, "Item", "i", 40);
    dimension(&mut ops, "Brask", "b", 30);
    measures(&mut ops, "Fig", &["Qty", "Rate", "Amount"]);
    measures(&mut ops, "Line", &["Gross"]);
    ops.push(Op::CreateCube {
        name: "Orders".into(),
        dimensions: ["Month", "Unit", "Item", "Brask", "Fig"].map(String::from).to_vec(),
    });
    ops.push(Op::CreateCube { name: "Book".into(), dimensions: ["Month", "Unit", "Line"].map(String::from).to_vec() });
    db.execute(ops).unwrap();
    let mut cells = Vec::new();
    let mut expected = 0.0;
    for m in 0..6 {
        for u in 0..5 {
            for i in 0..40 {
                for b in 0..30 {
                    if (m + u + i * 3 + b * 7) % 11 != 0 {
                        continue;
                    }
                    let (q, r) = ((1 + (i + b) % 5) as f64, (2 + (m * u + i) % 7) as f64);
                    let at = |f: &str| {
                        vec![format!("m{m}"), format!("u{u}"), format!("i{i}"), format!("b{b}"), f.to_string()]
                    };
                    cells.push((at("Qty"), q));
                    cells.push((at("Rate"), r));
                    expected += q * r;
                }
            }
        }
    }
    write(&db, "Orders", cells);
    db.execute(vec![
        Op::SetRules { cube: "Orders".into(), rules: Some("SKIPCHECK;\n['Amount'] = N: ['Qty'] * ['Rate'];\n".into()) },
        Op::SetRules {
            cube: "Book".into(),
            rules: Some(
                "SKIPCHECK;\n['Gross'] = N: ABS(DB('Orders', !Month, !Unit, 'All Item', 'All Brask', 'Amount'));\n"
                    .into(),
            ),
        },
    ])
    .unwrap();
    let _ = saltydb_core::rules::stats::take();
    let total = number(&db, "Book", &["All Month", "All Unit", "Gross"]);
    let stats = saltydb_core::rules::stats::take();
    assert!(close(total, expected), "{total} vs {expected}");
    assert!(stats.open_scans >= 1 && stats.open_hits >= 10, "{stats:?}");
    // A month and unit alone, as a plain scan finds them.
    let one = number(&db, "Orders", &["m2", "u3", "All Item", "All Brask", "Amount"]);
    assert!(close(number(&db, "Book", &["m2", "u3", "Gross"]), one));
    // A new cell (none was there: (5 + 4) % 11 != 0) is in the next total.
    write(
        &db,
        "Orders",
        vec![
            (["m5", "u4", "i0", "b0", "Qty"].map(String::from).to_vec(), 10.0),
            (["m5", "u4", "i0", "b0", "Rate"].map(String::from).to_vec(), 0.5),
        ],
    );
    let total = number(&db, "Book", &["All Month", "All Unit", "Gross"]);
    assert!(close(total, expected + 5.0), "{total}");
}

/// `IF(ATTRS('Quindle', !Quindle, 'Unit') @= !Unit, DB(... !Quindle ...), 0)`: the
/// source does not name the unit, so each of its cells could be at any of
/// 4,100 units, 33.6M cells for 8,192 quindles; the predicate pins the unit to
/// the quindle's while the cells are listed, and the total is worked out over
/// the quindles' 8,192 cells.
#[test]
fn a_predicate_tying_two_dimensions_bounds_the_cells_as_they_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let (units, quindles) = (4_100, 8_192);
    let mut ops = Vec::new();
    dimension(&mut ops, "Unit", "u", units);
    dimension(&mut ops, "Quindle", "d", quindles);
    measures(&mut ops, "Line", &["Pay"]);
    measures(&mut ops, "Fig", &["Salary"]);
    ops.push(Op::AddAttribute { dimension: "Quindle".into(), name: "Unit".into(), kind: AttributeKind::String });
    for d in 0..quindles {
        ops.push(Op::SetAttribute {
            dimension: "Quindle".into(),
            hierarchy: String::new(),
            element: format!("d{d}"),
            attribute: "Unit".into(),
            value: Some(AttrValue::Text(format!("u{}", d % units))),
        });
    }
    ops.push(Op::CreateCube { name: "Zorvel".into(), dimensions: ["Quindle", "Fig"].map(String::from).to_vec() });
    ops.push(Op::CreateCube {
        name: "Ledger".into(),
        dimensions: ["Unit", "Quindle", "Line"].map(String::from).to_vec(),
    });
    db.execute(ops).unwrap();
    let cells: Vec<(Vec<String>, f64)> =
        (0..quindles).map(|d| (vec![format!("d{d}"), "Salary".into()], (d % 97 + 1) as f64)).collect();
    let expected: f64 = cells.iter().map(|(_, v)| v).sum();
    write(&db, "Zorvel", cells);
    db.execute(vec![Op::SetRules {
        cube: "Ledger".into(),
        rules: Some("SKIPCHECK;\n['Pay'] = N: IF(ATTRS('Quindle', !Quindle, 'Unit') @= !Unit, DB('Zorvel', !Quindle, 'Salary'), 0);\n".into()),
    }])
    .unwrap();
    let _ = saltydb_core::rules::stats::take();
    let t = std::time::Instant::now();
    let total = number(&db, "Ledger", &["All Unit", "All Quindle", "Pay"]);
    let stats = saltydb_core::rules::stats::take();
    assert!(close(total, expected), "{total} vs {expected}");
    assert_eq!(stats.consolidated_cells, quindles as u64, "{stats:?}");
    assert_eq!(stats.dense_cells, 0, "{stats:?}");
    assert!(t.elapsed() < std::time::Duration::from_secs(20), "{:?}", t.elapsed());
    // Quindles 7 and 4,107 are at unit 7: salaries 8 and 34.
    assert_eq!(number(&db, "Ledger", &["u7", "All Quindle", "Pay"]), 8.0 + 34.0);
}

/// `A * B` where each factor alone is non-zero over tens of thousands of
/// cells and both together over a few thousand: the second is listed too
/// and the two intersected, so only the cells where both are non-zero are
/// evaluated.
#[test]
fn large_parts_of_an_intersection_are_intersected() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Month", "m", 3);
    dimension(&mut ops, "Unit", "u", 400);
    dimension(&mut ops, "Quindle", "d", 400);
    measures(&mut ops, "Line", &["Feemark"]);
    measures(&mut ops, "Fig", &["Base", "Pct"]);
    ops.push(Op::CreateCube { name: "Plan".into(), dimensions: ["Month", "Unit", "Fig"].map(String::from).to_vec() });
    ops.push(Op::CreateCube {
        name: "Quorbel".into(),
        dimensions: ["Month", "Quindle", "Fig"].map(String::from).to_vec(),
    });
    ops.push(Op::CreateCube {
        name: "Cost".into(),
        dimensions: ["Month", "Unit", "Quindle", "Line"].map(String::from).to_vec(),
    });
    db.execute(ops).unwrap();
    // 40 units with a base and 30 quindles with a share, each month.
    let mut plan = Vec::new();
    let mut share = Vec::new();
    let mut expected = 0.0;
    for m in 0..3 {
        let bases: Vec<f64> = (0..40).map(|u| (u * 3 + m + 1) as f64).collect();
        let pcts: Vec<f64> = (0..30).map(|d| (d + 2 * m + 1) as f64 / 100.0).collect();
        for (u, b) in bases.iter().enumerate() {
            plan.push((vec![format!("m{m}"), format!("u{}", u * 10), "Base".into()], *b));
        }
        for (d, p) in pcts.iter().enumerate() {
            share.push((vec![format!("m{m}"), format!("d{}", d * 13), "Pct".into()], *p));
        }
        expected += bases.iter().sum::<f64>() * pcts.iter().sum::<f64>();
    }
    write(&db, "Plan", plan);
    write(&db, "Quorbel", share);
    db.execute(vec![Op::SetRules {
        cube: "Cost".into(),
        rules: Some("SKIPCHECK;\n['Feemark'] = N: DB('Plan', !Month, !Unit, 'Base') * DB('Quorbel', !Month, !Quindle, 'Pct');\n".into()),
    }])
    .unwrap();
    let _ = saltydb_core::rules::stats::take();
    let total = number(&db, "Cost", &["All Month", "All Unit", "All Quindle", "Feemark"]);
    let stats = saltydb_core::rules::stats::take();
    assert!(close(total, expected), "{total} vs {expected}");
    assert_eq!(stats.consolidated_cells, 3 * 40 * 30, "{stats:?}");
}

/// A product of two measures stored over the same cells: the second part of
/// the intersection is not listed (a sample of the first is looked up in
/// it), and the capped first try counts it instead of listing it, so the
/// stored cells are scanned about once.
#[test]
fn parts_over_the_same_cells_are_listed_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Vane", "v", 1000);
    dimension(&mut ops, "Strut", "s", 1000);
    measures(&mut ops, "Fig", &["Glim", "Throck", "Tithe"]);
    ops.push(Op::CreateCube { name: "Wharf".into(), dimensions: ["Vane", "Strut", "Fig"].map(String::from).to_vec() });
    db.execute(ops).unwrap();
    let mut seed = 5u64;
    let mut rnd = |n: u64| {
        seed = saltydb_core::xorshift(seed);
        seed % n
    };
    let mut at = std::collections::HashMap::new();
    for _ in 0..300_000 {
        let (v, s) = (rnd(1000), rnd(1000));
        at.insert((v, s), ((rnd(9) + 1) as f64, (rnd(5) + 1) as f64));
    }
    let mut cells = Vec::new();
    for ((v, s), (g, t)) in &at {
        cells.push((vec![format!("v{v}"), format!("s{s}"), "Glim".into()], *g));
        cells.push((vec![format!("v{v}"), format!("s{s}"), "Throck".into()], *t));
    }
    write(&db, "Wharf", cells);
    let expected: f64 = at.values().map(|(g, t)| g * t).sum();
    db.execute(vec![Op::SetRules {
        cube: "Wharf".into(),
        rules: Some("['Tithe'] = N: ['Glim'] * ['Throck'];".into()),
    }])
    .unwrap();
    let _ = saltydb_core::rules::stats::take();
    let total = number(&db, "Wharf", &["All Vane", "All Strut", "Tithe"]);
    let stats = saltydb_core::rules::stats::take();
    assert!(close(total, expected), "{total} vs {expected}");
    // One listing of a measure's cells and a count of the other stopped
    // past the cap (the rule's own cells are a second set, not scanned).
    let cells = at.len() as u64;
    assert!(stats.stored_scanned < cells + cells / 2, "{cells} cells: {stats:?}");
    assert_eq!(stats.nonzero_keys, 2 * cells, "{stats:?}");
}

/// An allocation of totals by a share: `DB('Wharf', 'All Vane', !Strut,
/// 'Glim')` is non-zero for two struts in three only. Its few totals are
/// applied to the listed shares by their struts, not spread over every vane
/// to be intersected; only the shares under a total are computed.
#[test]
fn a_part_read_at_a_total_narrows_without_being_listed() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Vane", "v", 50);
    dimension(&mut ops, "Strut", "s", 400);
    measures(&mut ops, "Fig", &["Glim", "Throck", "Tithe"]);
    ops.push(Op::CreateCube { name: "Wharf".into(), dimensions: ["Vane", "Strut", "Fig"].map(String::from).to_vec() });
    db.execute(ops).unwrap();
    let mut cells = Vec::new();
    let mut glim = vec![0.0; 400];
    let mut throck = vec![0.0; 400];
    for v in 0..50 {
        for s in 0..400 {
            let t = ((v * 7 + s) % 9 + 1) as f64;
            throck[s] += t;
            cells.push((vec![format!("v{v}"), format!("s{s}"), "Throck".into()], t));
            if s % 3 != 0 && v % 5 == 0 {
                let g = (s % 11 + 1) as f64;
                glim[s] += g;
                cells.push((vec![format!("v{v}"), format!("s{s}"), "Glim".into()], g));
            }
        }
    }
    write(&db, "Wharf", cells);
    db.execute(vec![Op::SetRules {
        cube: "Wharf".into(),
        rules: Some(r"['Tithe'] = N: DB('Wharf', 'All Vane', !Strut, 'Glim') * ['Throck'] \ DB('Wharf', 'All Vane', !Strut, 'Throck');".into()),
    }])
    .unwrap();
    // Each strut's total share allocates its whole total.
    let expected: f64 = (0..400).filter(|s| throck[*s] != 0.0).map(|s| glim[s]).sum();
    let _ = saltydb_core::rules::stats::take();
    let total = number(&db, "Wharf", &["All Vane", "All Strut", "Tithe"]);
    let stats = saltydb_core::rules::stats::take();
    assert!(close(total, expected), "{total} vs {expected}");
    let struts_with_totals = (0..400).filter(|s| s % 3 != 0).count() as u64;
    assert_eq!(stats.consolidated_cells, 50 * struts_with_totals, "{stats:?}");
}

/// A query read through the database (as the server reads it) evaluates a
/// rule over another cube with the kernels: a database on its own installs
/// no cluster router, which would have the rules assume cubes held by other
/// nodes and evaluate every leaf on its own.
#[test]
fn a_database_on_its_own_reads_other_cubes_with_kernels() {
    use saltydb_core::mdx::{self, AllowAll, CellSource, MdxOptions};
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Vane", "v", 100);
    dimension(&mut ops, "Strut", "s", 100);
    measures(&mut ops, "Fig", &["Glim", "Tithe"]);
    measures(&mut ops, "Rate", &["Throck"]);
    ops.push(Op::CreateCube { name: "Wharf".into(), dimensions: ["Vane", "Strut", "Fig"].map(String::from).to_vec() });
    ops.push(Op::CreateCube { name: "Quorbel".into(), dimensions: ["Strut", "Rate"].map(String::from).to_vec() });
    db.execute(ops).unwrap();
    let mut cells = Vec::new();
    let mut expected = 0.0;
    for v in 0..100 {
        for s in 0..100 {
            let g = ((v + s) % 7 + 1) as f64;
            expected += g * (s % 4 + 1) as f64;
            cells.push((vec![format!("v{v}"), format!("s{s}"), "Glim".into()], g));
        }
    }
    write(&db, "Wharf", cells);
    write(&db, "Quorbel", (0..100).map(|s| (vec![format!("s{s}"), "Throck".into()], (s % 4 + 1) as f64)).collect());
    db.execute(vec![Op::SetRules {
        cube: "Wharf".into(),
        rules: Some("['Tithe'] = N: ['Glim'] * DB('Quorbel', !Strut, 'Throck');".into()),
    }])
    .unwrap();
    let query = mdx::parse_query(
        "SELECT {[Fig].[Fig].[Tithe]} ON 0 FROM [Wharf] WHERE ([Vane].[Vane].[All Vane], [Strut].[Strut].[All Strut])",
    )
    .unwrap();
    let _ = saltydb_core::rules::stats::take();
    let r = mdx::execute_with(&db.model(), &query, MdxOptions::default(), &AllowAll, Some(&*db as &dyn CellSource))
        .unwrap();
    let stats = saltydb_core::rules::stats::take();
    let got = match &r.cells.at(0).value {
        CellValue::Number(n) => *n,
        other => panic!("{other:?}"),
    };
    assert!(close(got, expected), "{got} vs {expected}");
    // The consolidation, not its 10,000 leaves one by one.
    assert!(stats.reads < 100, "{stats:?}");
}

/// A total over a rule reading an attribute follows a change of the
/// attribute, read through the database as the server reads it (the value
/// kept for the total is brought up to date from the cells changed since;
/// an attribute is not one of them).
#[test]
fn a_total_follows_an_attribute_the_rule_reads() {
    use saltydb_core::mdx::{self, AllowAll, CellSource, MdxOptions};
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Vane", "v", 40);
    dimension(&mut ops, "Strut", "s", 30);
    measures(&mut ops, "Fig", &["Glim", "Tithe"]);
    ops.push(Op::AddAttribute { dimension: "Vane".into(), name: "Rate".into(), kind: AttributeKind::Numeric });
    let rate = |v: usize| (v % 3 + 1) as f64;
    for v in 0..40 {
        ops.push(Op::SetAttribute {
            dimension: "Vane".into(),
            hierarchy: String::new(),
            element: format!("v{v}"),
            attribute: "Rate".into(),
            value: Some(AttrValue::Number(rate(v))),
        });
    }
    ops.push(Op::CreateCube { name: "Wharf".into(), dimensions: ["Vane", "Strut", "Fig"].map(String::from).to_vec() });
    db.execute(ops).unwrap();
    let mut cells = Vec::new();
    for v in 0..40 {
        for s in 0..30 {
            cells.push((vec![format!("v{v}"), format!("s{s}"), "Glim".into()], ((v + s) % 5 + 1) as f64));
        }
    }
    write(&db, "Wharf", cells);
    db.execute(vec![Op::SetRules {
        cube: "Wharf".into(),
        rules: Some("['Tithe'] = N: ['Glim'] * ATTRN('Vane', !Vane, 'Rate');".into()),
    }])
    .unwrap();
    let expected = |rate: &dyn Fn(usize) -> f64| -> f64 {
        (0..40).flat_map(|v| (0..30).map(move |s| (v, s))).map(|(v, s)| ((v + s) % 5 + 1) as f64 * rate(v)).sum()
    };
    let query = mdx::parse_query(
        "SELECT {[Fig].[Fig].[Tithe]} ON 0 FROM [Wharf] WHERE ([Vane].[Vane].[All Vane], [Strut].[Strut].[All Strut])",
    )
    .unwrap();
    let total = || match &mdx::execute_with(
        &db.model(),
        &query,
        MdxOptions::default(),
        &AllowAll,
        Some(&*db as &dyn CellSource),
    )
    .unwrap()
    .cells
    .at(0)
    .value
    {
        CellValue::Number(n) => *n,
        other => panic!("{other:?}"),
    };
    assert!(close(total(), expected(&rate)));
    db.execute(vec![Op::SetAttribute {
        dimension: "Vane".into(),
        hierarchy: String::new(),
        element: "v3".into(),
        attribute: "Rate".into(),
        value: Some(AttrValue::Number(50.0)),
    }])
    .unwrap();
    let changed = |v: usize| if v == 3 { 50.0 } else { rate(v) };
    let got = total();
    assert!(close(got, expected(&changed)), "{got} vs {}", expected(&changed));
    // Written as a cell of the attribute cube, as the REST API writes it.
    write(&db, "}ElementAttributes_Vane", vec![(vec!["v4".into(), "Rate".into()], 70.0)]);
    let again = |v: usize| match v {
        3 => 50.0,
        4 => 70.0,
        _ => rate(v),
    };
    let got = total();
    assert!(close(got, expected(&again)), "{got} vs {}", expected(&again));
}

/// The cells that may hold a value under a total are those of each of its
/// slices too: a slice asked for after the total takes them from the total's
/// instead of listing them again, and gives the value a sum by hand gives.
#[test]
fn a_slice_of_a_total_takes_its_cells_from_the_totals() {
    use saltydb_core::mdx::{self, AllowAll, CellSource, MdxOptions};
    let _sets = saltydb_core::rules::tuning::hold_time(&saltydb_core::rules::tuning::WIDE_SET_MICROS, 0);
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Vane", "v", 40);
    dimension(&mut ops, "Strut", "s", 30);
    measures(&mut ops, "Fig", &["Glim", "Tithe"]);
    ops.push(Op::CreateCube { name: "Wharf".into(), dimensions: ["Vane", "Strut", "Fig"].map(String::from).to_vec() });
    db.execute(ops).unwrap();
    let stored = |v: usize, s: usize| if (v + s).is_multiple_of(3) { ((v * 7 + s) % 11 + 1) as f64 } else { 0.0 };
    let mut cells = Vec::new();
    for v in 0..40 {
        for s in 0..30 {
            if stored(v, s) != 0.0 {
                cells.push((vec![format!("v{v}"), format!("s{s}"), "Glim".into()], stored(v, s)));
            }
        }
    }
    write(&db, "Wharf", cells);
    db.execute(vec![Op::SetRules {
        cube: "Wharf".into(),
        rules: Some("SKIPCHECK;\n['Tithe'] = N: IF(['Glim'] > 4, ['Glim'] * 3, ['Glim']);".into()),
    }])
    .unwrap();
    let ask = |vane: &str| {
        let query =
            mdx::parse_query(&format!("SELECT {{[Fig].[Fig].[Tithe]}} ON 0 FROM [Wharf] WHERE ([Vane].[Vane].[{vane}], [Strut].[Strut].[All Strut])")).unwrap();
        match &mdx::execute_with(&db.model(), &query, MdxOptions::default(), &AllowAll, Some(&*db as &dyn CellSource))
            .unwrap()
            .cells
            .at(0)
            .value
        {
            CellValue::Number(n) => *n,
            other => panic!("{other:?}"),
        }
    };
    let of = |v: usize| (0..30).map(|s| stored(v, s)).map(|x| if x > 4.0 { x * 3.0 } else { x }).sum::<f64>();
    assert!(close(ask("All Vane"), (0..40).map(of).sum()));
    let _ = saltydb_core::rules::stats::take();
    for v in [0, 7, 39] {
        let got = ask(&format!("v{v}"));
        assert!(close(got, of(v)), "v{v}: {got} vs {}", of(v));
    }
    let s = saltydb_core::rules::stats::take();
    assert!(s.nonzero_within_hits >= 3, "slices listed from the total's cells: {s:?}");
}

/// `IF(a condition over the elements, DB(...), STET)`: where the condition
/// holds for no element of the region asked for, the cells the `DB` reads
/// are not listed at all; where it holds for some, only under those.
#[test]
fn a_condition_no_element_passes_lists_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let (vanes, struts) = (40, 3_000);
    let mut ops = Vec::new();
    dimension(&mut ops, "Vane", "v", vanes);
    dimension(&mut ops, "Strut", "s", struts);
    measures(&mut ops, "Fig", &["Glim", "Tithe"]);
    ops.push(Op::AddAttribute { dimension: "Vane".into(), name: "Open".into(), kind: AttributeKind::Numeric });
    for v in 0..5 {
        ops.push(Op::SetAttribute {
            dimension: "Vane".into(),
            hierarchy: String::new(),
            element: format!("v{v}"),
            attribute: "Open".into(),
            value: Some(AttrValue::Number(1.0)),
        });
    }
    ops.push(Op::CreateCube { name: "Wharf".into(), dimensions: ["Vane", "Strut", "Fig"].map(String::from).to_vec() });
    db.execute(ops).unwrap();
    let cells: Vec<(Vec<String>, f64)> =
        (0..struts).map(|s| (vec!["v0".into(), format!("s{s}"), "Glim".into()], (s % 7 + 1) as f64)).collect();
    let all: f64 = cells.iter().map(|(_, v)| v).sum();
    write(&db, "Wharf", cells);
    db.execute(vec![Op::SetRules {
        cube: "Wharf".into(),
        rules: Some("SKIPCHECK;\n['Tithe'] = N: IF(ATTRN('Vane', !Vane, 'Open') = 1, DB('Wharf', 'v0', !Strut, 'Glim'), STET);\n".into()),
    }])
    .unwrap();
    let _ = saltydb_core::rules::stats::take();
    assert_eq!(number(&db, "Wharf", &["v20", "All Strut", "Tithe"]), 0.0);
    let stats = saltydb_core::rules::stats::take();
    assert!(stats.stored_scanned < struts as u64, "the cells read are not listed: {stats:?}");
    assert_eq!(stats.consolidated_cells, 0, "{stats:?}");
    assert!(close(number(&db, "Wharf", &["v3", "All Strut", "Tithe"]), all));
    let _ = saltydb_core::rules::stats::take();
    let total = number(&db, "Wharf", &["All Vane", "All Strut", "Tithe"]);
    let stats = saltydb_core::rules::stats::take();
    assert!(close(total, 5.0 * all), "{total} vs {}", 5.0 * all);
    assert_eq!(stats.consolidated_cells, 5 * struts as u64, "only under the vanes the condition holds for: {stats:?}");
}

/// Leaves that each read a large total of another cube (one per vane, each
/// over 90,000 leaf combinations): the totals are read together, in one
/// pass over the other cube, and the result is what a sum by hand gives.
#[test]
fn large_totals_of_another_cube_are_read_together() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Vane", "v", 40);
    dimension(&mut ops, "Strut", "s", 300);
    dimension(&mut ops, "Quindle", "d", 300);
    dimension(&mut ops, "Unit", "u", 30);
    measures(&mut ops, "Fig", &["Glim", "Tithe"]);
    measures(&mut ops, "Line", &["In", "Out"]);
    ops.push(Op::CreateCube {
        name: "Zorvel".into(),
        dimensions: ["Vane", "Strut", "Quindle", "Fig"].map(String::from).to_vec(),
    });
    ops.push(Op::CreateCube { name: "Wharf".into(), dimensions: ["Vane", "Unit", "Line"].map(String::from).to_vec() });
    db.execute(ops).unwrap();
    let glim = |i: usize| (i % 9 + 1) as f64;
    let mut cells = Vec::new();
    for v in 0..40 {
        for i in 0..50 {
            cells.push((
                vec![
                    format!("v{v}"),
                    format!("s{}", (v * 7 + i) % 300),
                    format!("d{}", (i * 13 + v) % 300),
                    "Glim".into(),
                ],
                glim(i + v),
            ));
        }
    }
    write(&db, "Zorvel", cells);
    let mut cells = Vec::new();
    for v in 0..40 {
        for u in 0..30 {
            cells.push((vec![format!("v{v}"), format!("u{u}"), "In".into()], ((v + u) % 5 + 1) as f64));
        }
    }
    write(&db, "Wharf", cells);
    db.execute(vec![
        Op::SetRules {
            cube: "Zorvel".into(),
            rules: Some("SKIPCHECK;\n['Tithe'] = N: IF(['Glim'] > 4, ['Glim'] * 2, ['Glim']);\n".into()),
        },
        Op::SetRules {
            cube: "Wharf".into(),
            rules: Some(
                "SKIPCHECK;\n['Out'] = N: ['In'] * DB('Zorvel', !Vane, 'All Strut', 'All Quindle', 'Tithe');\n".into(),
            ),
        },
    ])
    .unwrap();
    let tithe = |v: usize| (0..50).map(|i| glim(i + v)).map(|x| if x > 4.0 { x * 2.0 } else { x }).sum::<f64>();
    let expected: f64 = (0..40).map(|v| (0..30).map(|u| ((v + u) % 5 + 1) as f64).sum::<f64>() * tithe(v)).sum();
    let _ = saltydb_core::rules::stats::take();
    let total = number(&db, "Wharf", &["All Vane", "All Unit", "Out"]);
    let stats = saltydb_core::rules::stats::take();
    assert!(close(total, expected), "{total} vs {expected}");
    assert!(stats.slices_computed >= 1, "the totals read as one slice: {stats:?}");
    assert!(close(
        number(&db, "Wharf", &["v7", "All Unit", "Out"]),
        (0..30).map(|u| ((7 + u) % 5 + 1) as f64).sum::<f64>() * tithe(7)
    ));
}

/// Conditions over the elements of two dimensions whose parts each read
/// one of them (an index against an index, a text attribute, a name put
/// together from both): the parts are worked out once per element, and
/// the totals are what counting by hand gives, whether the cells are
/// listed (90,000 combinations), answered in closed form (one vane) or
/// evaluated by kernels.
#[test]
fn conditions_taken_apart_give_the_same_totals() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let n = 300;
    let mut ops = Vec::new();
    dimension(&mut ops, "Vane", "v", n);
    dimension(&mut ops, "Strut", "s", n);
    measures(&mut ops, "Fig", &["Glim", "Tithe", "Throck"]);
    ops.push(Op::AddAttribute { dimension: "Vane".into(), name: "Tag".into(), kind: AttributeKind::String });
    for v in (0..n).step_by(3) {
        ops.push(Op::SetAttribute {
            dimension: "Vane".into(),
            hierarchy: String::new(),
            element: format!("v{v}"),
            attribute: "Tag".into(),
            value: Some(AttrValue::Text("x".into())),
        });
    }
    ops.push(Op::CreateCube { name: "Wharf".into(), dimensions: ["Vane", "Strut", "Fig"].map(String::from).to_vec() });
    db.execute(ops).unwrap();
    let glim = |v: usize, s: usize| if (v + s).is_multiple_of(7) { (v % 5 + 1) as f64 } else { 0.0 };
    let mut cells = Vec::new();
    for v in 0..n {
        for s in 0..n {
            if glim(v, s) != 0.0 {
                cells.push((vec![format!("v{v}"), format!("s{s}"), "Glim".into()], glim(v, s)));
            }
        }
    }
    write(&db, "Wharf", cells);
    // (Both dimensions start with their total: the indexes of v0 and s0 are 2.)
    db.execute(vec![Op::SetRules {
        cube: "Wharf".into(),
        rules: Some(
            "SKIPCHECK;\n\
             ['Tithe'] = N: IF(DIMIX('Vane', !Vane) <= DIMIX('Strut', !Strut) & (ATTRS('Vane', !Vane, 'Tag') @= '' % DIMIX('Strut', !Strut) >= 100), 1, 0);\n\
             ['Throck'] = N: ['Glim'] * IF((!Vane | '/' | !Strut) @= 'v3/s4' % DIMIX('Vane', !Vane) > 200, 5, 1);\n"
                .into(),
        ),
    }])
    .unwrap();
    let tithe = |v: usize, s: usize| v <= s && (!v.is_multiple_of(3) || s + 2 >= 100);
    let throck = |v: usize, s: usize| glim(v, s) * if (v == 3 && s == 4) || v + 2 > 200 { 5.0 } else { 1.0 };
    let over = |vs: std::ops::Range<usize>, f: &dyn Fn(usize, usize) -> f64| {
        vs.flat_map(|v| (0..n).map(move |s| (v, s))).map(|(v, s)| f(v, s)).sum::<f64>()
    };
    let count = |v: usize, s: usize| f64::from(u8::from(tithe(v, s)));
    let got = number(&db, "Wharf", &["All Vane", "All Strut", "Tithe"]);
    assert!(close(got, over(0..n, &count)), "{got} vs {}", over(0..n, &count));
    for v in [0, 3, 7, 150, 299] {
        let got = number(&db, "Wharf", &[&format!("v{v}"), "All Strut", "Tithe"]);
        assert!(close(got, over(v..v + 1, &count)), "v{v}: {got} vs {}", over(v..v + 1, &count));
    }
    let got = number(&db, "Wharf", &["All Vane", "All Strut", "Throck"]);
    assert!(close(got, over(0..n, &throck)), "{got} vs {}", over(0..n, &throck));
    let got = number(&db, "Wharf", &["v3", "All Strut", "Throck"]);
    assert!(close(got, over(3..4, &throck)), "{got} vs {}", over(3..4, &throck));
}

/// The cells a statement can give in its area are listed once: a query
/// reading its measure beside others (another region) takes them from
/// the query that read it alone, and the totals agree.
#[test]
fn a_statement_listed_for_one_query_serves_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Vane", "v", 200);
    // More totals over the same leaves.
    for t in 0..20 {
        ops.push(add("Vane", &format!("T{t}"), ElementType::Consolidated));
        for v in 0..200 {
            ops.push(edge("Vane", &format!("T{t}"), &format!("v{v}")));
        }
    }
    dimension(&mut ops, "Strut", "s", 200);
    measures(&mut ops, "Fig", &["Glim", "Tithe", "Throck"]);
    ops.push(Op::CreateCube { name: "Wharf".into(), dimensions: ["Vane", "Strut", "Fig"].map(String::from).to_vec() });
    db.execute(ops).unwrap();
    let glim = |v: usize, s: usize| if (v * 3 + s).is_multiple_of(11) { (v % 4 + 1) as f64 } else { 0.0 };
    let cells = (0..200)
        .flat_map(|v| (0..200).map(move |s| (v, s)))
        .filter(|(v, s)| glim(*v, *s) != 0.0)
        .map(|(v, s)| (vec![format!("v{v}"), format!("s{s}"), "Glim".into()], glim(v, s)))
        .collect();
    write(&db, "Wharf", cells);
    db.execute(vec![Op::SetRules {
        cube: "Wharf".into(),
        rules: Some("SKIPCHECK;\n['Tithe'] = N: IF(DIMIX('Vane', !Vane) < DIMIX('Strut', !Strut), ['Glim'] * 2, 0);\n['Throck'] = N: IF(['Glim'] > 2, ['Glim'], 0);\n".into()),
    }])
    .unwrap();
    let tithe: f64 = (0..200)
        .flat_map(|v| (0..200).map(move |s| (v, s)))
        .filter(|(v, s)| v < s)
        .map(|(v, s)| glim(v, s) * 2.0)
        .sum();
    let mdx = |measures: &str, vane: &str| {
        use saltydb_core::mdx::{self, AllowAll, CellSource, MdxOptions};
        let query = mdx::parse_query(&format!(
            "SELECT {{{measures}}} ON 0, {{{vane}}} ON 1 FROM [Wharf] WHERE ([Strut].[Strut].[All Strut])"
        ))
        .unwrap();
        mdx::execute_with(&db.model(), &query, MdxOptions::default(), &AllowAll, Some(&*db as &dyn CellSource))
            .unwrap()
            .cells
            .iter()
            .map(|c| match &c.value {
                CellValue::Number(n) => *n,
                other => panic!("{other:?}"),
            })
            .collect::<Vec<f64>>()
    };
    assert!(close(mdx("[Fig].[Fig].[Tithe]", "[Vane].[Vane].[All Vane]")[0], tithe));
    let _ = saltydb_core::rules::stats::take();
    let rows: Vec<String> = (0..20).map(|t| format!("[Vane].[Vane].[T{t}]")).collect();
    let got = mdx("[Fig].[Fig].[Tithe], [Fig].[Fig].[Throck]", &rows.join(", "));
    let s = saltydb_core::rules::stats::take();
    assert!(got.iter().step_by(2).all(|g| close(*g, tithe)), "{got:?} vs {tithe}");
    assert!(s.statement_hits >= 1, "the statement's cells taken from the first query: {s:?}");
}

/// A balance rolled forward month by month from an input another cube
/// holds per version. A version without inputs lists nothing and evaluates
/// nothing, though the roll-forward leaves the month open. In one with
/// inputs, the year-end balances asked for after the total come from what
/// the total's kernels (on several threads) worked out, and follow a write.
/// (N: and C: statements of one measure are separate, as in the model this
/// stands for.)
#[test]
fn a_roll_forward_over_another_cube_lists_nothing_without_inputs_and_keeps_its_cells() {
    use saltydb_core::mdx::{self, AllowAll, CellSource, MdxOptions};
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("S", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let vanes = 1_000;
    let months: Vec<String> = (0..36).map(|i| format!("{}-{:02}", 2024 + i / 12, i % 12 + 1)).collect();
    let set = |d: &str, e: &str, a: &str, v: AttrValue| Op::SetAttribute {
        dimension: d.into(),
        hierarchy: String::new(),
        element: e.into(),
        attribute: a.into(),
        value: Some(v),
    };
    let mut ops = vec![Op::CreateDimension { name: "Month".into() }, add("Month", "Total", ElementType::Consolidated)];
    for y in ["2024", "2025", "2026"] {
        ops.push(add("Month", y, ElementType::Consolidated));
        ops.push(edge("Month", "Total", y));
    }
    for m in &months {
        ops.push(add("Month", m, ElementType::Numeric));
        ops.push(edge("Month", &m[..4], m));
    }
    for (a, k) in [("Prev", AttributeKind::String), ("Last", AttributeKind::String), ("Idx", AttributeKind::Numeric)] {
        ops.push(Op::AddAttribute { dimension: "Month".into(), name: a.into(), kind: k });
    }
    for (i, m) in months.iter().enumerate() {
        ops.push(set("Month", m, "Idx", AttrValue::Number(i as f64 + 1.0)));
        if i > 0 {
            ops.push(set("Month", m, "Prev", AttrValue::Text(months[i - 1].clone())));
        }
    }
    for y in ["2024", "2025", "2026"] {
        ops.push(set("Month", y, "Last", AttrValue::Text(format!("{y}-12"))));
    }
    dimension(&mut ops, "Vane", "v", vanes);
    ops.push(Op::CreateDimension { name: "Strut".into() });
    ops.push(add("Strut", "a", ElementType::Numeric));
    ops.push(add("Strut", "b", ElementType::Numeric));
    measures(&mut ops, "Fig", &["Tithe", "Throck"]);
    measures(&mut ops, "Line", &["Amt"]);
    ops.push(Op::CreateCube {
        name: "Quorbel".into(),
        dimensions: ["Strut", "Vane", "Line"].map(String::from).to_vec(),
    });
    ops.push(Op::CreateCube {
        name: "Wharf".into(),
        dimensions: ["Strut", "Vane", "Month", "Fig"].map(String::from).to_vec(),
    });
    db.execute(ops).unwrap();
    let amt = |v: usize| (v % 13 + 1) as f64 * 36.0;
    write(&db, "Quorbel", (0..vanes).map(|v| (vec!["a".into(), format!("v{v}"), "Amt".into()], amt(v))).collect());
    db.execute(vec![Op::SetRules {
        cube: "Wharf".into(),
        rules: Some(
            "SKIPCHECK;\n\
             ['Tithe'] = N: DB('Quorbel', !Strut, !Vane, 'Amt') \\ 36;\n\
             ['Throck'] = N: ['Tithe'] + IF(ATTRN('Month', !Month, 'Idx') = 1, 0, DB('Wharf', !Strut, !Vane, ATTRS('Month', !Month, 'Prev'), 'Throck'));\n\
             ['Throck'] = C: IF(ELLEV('Month', !Month) = 1, DB('Wharf', !Strut, !Vane, ATTRS('Month', !Month, 'Last'), 'Throck'), CONTINUE);\n"
                .into(),
        ),
    }])
    .unwrap();
    let read = |text: &str| -> Vec<f64> {
        let query = mdx::parse_query(text).unwrap();
        mdx::execute_with(&db.model(), &query, MdxOptions::default(), &AllowAll, Some(&*db as &dyn CellSource))
            .unwrap()
            .cells
            .iter()
            .map(|c| match &c.value {
                CellValue::Number(n) => *n,
                other => panic!("{other:?}"),
            })
            .collect()
    };
    let total = |s: &str| {
        format!("SELECT {{[Fig].[Fig].[Tithe], [Fig].[Fig].[Throck]}} ON 0 FROM [Wharf] WHERE ([Strut].[Strut].[{s}], [Vane].[Vane].[All Vane], [Month].[Month].[Total])")
    };
    let years = "SELECT {[Fig].[Fig].[Throck]} ON 0, {[Month].[Month].[2024], [Month].[Month].[2025], [Month].[Month].[2026]} ON 1 FROM [Wharf] WHERE ([Strut].[Strut].[a], [Vane].[Vane].[All Vane])";
    // Without inputs: nothing listed, nothing evaluated.
    let _ = saltydb_core::rules::stats::take();
    assert_eq!(read(&total("b")), vec![0.0, 0.0]);
    let s = saltydb_core::rules::stats::take();
    assert_eq!(s.consolidated_cells, 0, "{s:?}");
    assert_eq!(s.dense_cells, 0, "{s:?}");
    // With inputs: the balance at month i is i 36ths of the amount.
    let check = |amt: &dyn Fn(usize) -> f64| {
        let all: f64 = (0..vanes).map(amt).sum();
        let got = read(&total("a"));
        assert!(close(got[0], all), "{} vs {all}", got[0]);
        assert!(close(got[1], all / 36.0 * 666.0), "{} vs {}", got[1], all / 36.0 * 666.0);
        let _ = saltydb_core::rules::stats::take();
        let got = read(years);
        let s = saltydb_core::rules::stats::take();
        for (y, g) in got.iter().enumerate() {
            let want = all / 36.0 * (12.0 * (y as f64 + 1.0));
            assert!(close(*g, want), "year {y}: {g} vs {want}");
        }
        s
    };
    let s = check(&amt);
    // (From the leaves the total's read kept, or from what its kernels left
    // with the cube.)
    assert!(
        s.rule_leaves_reused + s.kernel_kept_hits >= vanes as u64,
        "the year ends come from what the total's read kept: {s:?}"
    );
    // After a write, from the cells as they are.
    write(&db, "Quorbel", vec![(vec!["a".into(), "v5".into(), "Amt".into()], 3600.0)]);
    check(&|v| if v == 5 { 3600.0 } else { amt(v) });
}

/// A loan amortised by rules that roll its balance forward: after a rate
/// (an attribute) changes, a query answers as a database built with the new
/// rate does, read through the database as the server reads it.
#[test]
fn a_rolled_forward_balance_follows_an_attribute() {
    use saltydb_core::mdx::{self, AllowAll, CellSource, MdxOptions};
    fn build(dir: &std::path::Path, vehicle_rate: f64) -> std::sync::Arc<Database> {
        let db = open(dir);
        let months: Vec<String> = (0..24).map(|i| format!("{}-{:02}", 2024 + i / 12, i % 12 + 1)).collect();
        let mut ops =
            vec![Op::CreateDimension { name: "Month".into() }, add("Month", "Total", ElementType::Consolidated)];
        for y in ["2024", "2025"] {
            ops.push(add("Month", y, ElementType::Consolidated));
            ops.push(edge("Month", "Total", y));
        }
        for m in &months {
            ops.push(add("Month", m, ElementType::Numeric));
            ops.push(edge("Month", &m[..4], m));
        }
        ops.push(Op::AddAttribute { dimension: "Month".into(), name: "Prev".into(), kind: AttributeKind::String });
        ops.push(Op::AddAttribute { dimension: "Month".into(), name: "Last".into(), kind: AttributeKind::String });
        ops.push(Op::AddAttribute { dimension: "Month".into(), name: "Idx".into(), kind: AttributeKind::Numeric });
        let set = |d: &str, e: &str, a: &str, v: AttrValue| Op::SetAttribute {
            dimension: d.into(),
            hierarchy: String::new(),
            element: e.into(),
            attribute: a.into(),
            value: Some(v),
        };
        for (i, m) in months.iter().enumerate() {
            ops.push(set("Month", m, "Idx", AttrValue::Number(i as f64 + 1.0)));
            ops.push(set("Month", m, "Last", AttrValue::Text(m.clone())));
            if i > 0 {
                ops.push(set("Month", m, "Prev", AttrValue::Text(months[i - 1].clone())));
            }
        }
        ops.push(set("Month", "2024", "Last", AttrValue::Text("2024-12".into())));
        ops.push(set("Month", "2025", "Last", AttrValue::Text("2025-12".into())));
        ops.push(set("Month", "Total", "Last", AttrValue::Text("2025-12".into())));
        ops.push(Op::CreateDimension { name: "Loan".into() });
        ops.push(add("Loan", "AllLoans", ElementType::Consolidated));
        for (loan, rate, term, start) in [("Mortgage", 6.0, 20.0, 2.0), ("Vehicle", vehicle_rate, 12.0, 8.0)] {
            ops.push(add("Loan", loan, ElementType::Numeric));
            ops.push(edge("Loan", "AllLoans", loan));
            let _ = (rate, term, start);
        }
        for a in ["AnnualRate", "TermMonths", "StartIdx"] {
            ops.push(Op::AddAttribute { dimension: "Loan".into(), name: a.into(), kind: AttributeKind::Numeric });
        }
        for (loan, rate, term, start) in [("Mortgage", 6.0, 20.0, 2.0), ("Vehicle", vehicle_rate, 12.0, 8.0)] {
            ops.push(set("Loan", loan, "AnnualRate", AttrValue::Number(rate)));
            ops.push(set("Loan", loan, "TermMonths", AttrValue::Number(term)));
            ops.push(set("Loan", loan, "StartIdx", AttrValue::Number(start)));
        }
        measures(&mut ops, "LoanMeasure", &["Principal", "Payment", "Interest", "PrincipalPaid", "Balance"]);
        ops.push(Op::CreateCube {
            name: "Loan".into(),
            dimensions: ["Loan", "Month", "LoanMeasure"].map(String::from).to_vec(),
        });
        db.execute(ops).unwrap();
        write(
            &db,
            "Loan",
            vec![
                (vec!["Mortgage".into(), "2024-02".into(), "Principal".into()], 100000.0),
                (vec!["Vehicle".into(), "2024-08".into(), "Principal".into()], 24000.0),
            ],
        );
        let live = "ATTRN('Month', !Month, 'Idx') >= ATTRN('Loan', !Loan, 'StartIdx') & ATTRN('Month', !Month, 'Idx') < ATTRN('Loan', !Loan, 'StartIdx') + ATTRN('Loan', !Loan, 'TermMonths')";
        let opening = "IF(ATTRN('Month', !Month, 'Idx') = ATTRN('Loan', !Loan, 'StartIdx'), DB('Loan', !Loan, 'Total', 'Principal'), DB('Loan', !Loan, ATTRS('Month', !Month, 'Prev'), 'Balance'))";
        let rate = "(ATTRN('Loan', !Loan, 'AnnualRate') / 1200)";
        let rules = format!(
            "SKIPCHECK;\n\
             ['Payment'] = N: IF({live}, DB('Loan', !Loan, 'Total', 'Principal') * {rate} / (1 - (1 + {rate}) ^ (-ATTRN('Loan', !Loan, 'TermMonths'))), 0);\n\
             ['Interest'] = N: IF({live}, {opening} * {rate}, 0);\n\
             ['PrincipalPaid'] = N: ['Payment'] - ['Interest'];\n\
             ['Balance'] = N: IF(ATTRN('Month', !Month, 'Idx') < ATTRN('Loan', !Loan, 'StartIdx'), 0, {opening} - ['PrincipalPaid']);\n\
             ['Balance'] = C: IF(ELLEV('Month', !Month) = 0, CONTINUE, DB('Loan', !Loan, ATTRS('Month', !Month, 'Last'), 'Balance'));\n"
        );
        db.execute(vec![Op::SetRules { cube: "Loan".into(), rules: Some(rules) }]).unwrap();
        db
    }
    let read = |db: &Database, text: &str| -> Vec<f64> {
        let query = mdx::parse_query(text).unwrap();
        mdx::execute_with(&db.model(), &query, MdxOptions::default(), &AllowAll, Some(db as &dyn CellSource))
            .unwrap()
            .cells
            .iter()
            .map(|c| match &c.value {
                CellValue::Number(n) => *n,
                other => panic!("{other:?}"),
            })
            .collect()
    };
    let first = "SELECT {[LoanMeasure].[LoanMeasure].[Payment], [LoanMeasure].[LoanMeasure].[Interest], [LoanMeasure].[LoanMeasure].[PrincipalPaid], [LoanMeasure].[LoanMeasure].[Balance]} ON 0, {[Loan].[Loan].Members} * {[Month].[Month].[2024-02], [Month].[Month].[2024-03], [Month].[Month].[2024-08], [Month].[Month].[2024-12], [Month].[Month].[2024], [Month].[Month].[2025-07], [Month].[Month].[2025-09], [Month].[Month].[2025], [Month].[Month].[Total]} ON 1 FROM [Loan]";
    let after = "SELECT {[LoanMeasure].[LoanMeasure].[Payment], [LoanMeasure].[LoanMeasure].[Interest], [LoanMeasure].[LoanMeasure].[Balance]} ON 0, {[Loan].[Loan].[Vehicle], [Loan].[Loan].[AllLoans]} * {[Month].[Month].[2024-08], [Month].[Month].[2025-07], [Month].[Month].[2025], [Month].[Month].[Total]} ON 1 FROM [Loan]";
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let db = build(a.path(), 9.0);
    let fresh = build(b.path(), 12.0);
    let _ = read(&db, first);
    write(&db, "}ElementAttributes_Loan", vec![(vec!["Vehicle".into(), "AnnualRate".into()], 12.0)]);
    let (got, want) = (read(&db, after), read(&fresh, after));
    for (i, (g, w)) in got.iter().zip(&want).enumerate() {
        assert!((g - w).abs() <= 1e-6 * w.abs().max(1.0), "cell {i}: {g} vs {w}\n{got:?}\n{want:?}");
    }
}

/// Totals keep the digits plain addition drops: leaves of 1e16, 1, -1e16
/// and -1, summed in that order, are 0 (added plainly the 1 is lost against
/// 1e16 and the total is -1), stored or given by a rule, read alone or in a
/// grid.
#[test]
fn totals_of_cancelling_leaves_are_exact() {
    use saltydb_core::mdx::{self, AllowAll, CellSource, MdxOptions};
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Vane", "v", 4);
    dimension(&mut ops, "Strut", "s", 2);
    measures(&mut ops, "Fig", &["Glim", "Tithe"]);
    ops.push(Op::CreateCube { name: "Wharf".into(), dimensions: ["Vane", "Strut", "Fig"].map(String::from).to_vec() });
    db.execute(ops).unwrap();
    let amounts = [1e16, 1.0, -1e16, -1.0];
    let mut cells = Vec::new();
    for (v, a) in amounts.iter().enumerate() {
        for s in 0..2 {
            cells.push((vec![format!("v{v}"), format!("s{s}"), "Glim".into()], *a));
        }
    }
    write(&db, "Wharf", cells);
    db.execute(vec![Op::SetRules {
        cube: "Wharf".into(),
        rules: Some("SKIPCHECK;\n['Tithe'] = N: IF(['Glim'] <> 0, ['Glim'], 0);\n".into()),
    }])
    .unwrap();
    for m in ["Glim", "Tithe"] {
        assert_eq!(number(&db, "Wharf", &["All Vane", "s0", m]), 0.0, "{m} alone");
        assert_eq!(number(&db, "Wharf", &["All Vane", "All Strut", m]), 0.0, "{m} over both");
        let q = mdx::parse_query(&format!("SELECT {{[Strut].[Strut].[s0], [Strut].[Strut].[s1], [Strut].[Strut].[All Strut]}} ON 0 FROM [Wharf] WHERE ([Vane].[Vane].[All Vane], [Fig].[Fig].[{m}])")).unwrap();
        let r = mdx::execute_with(&db.model(), &q, MdxOptions::default(), &AllowAll, Some(&*db as &dyn CellSource))
            .unwrap();
        for c in &r.cells {
            assert_eq!(c.value.as_number().unwrap_or(0.0), 0.0, "{m} in a grid: {:?}", c.value);
        }
    }
}

/// A rule that copies another cube's value across dimensions it does not
/// read (a price list's price on every unit and partner): its total is the
/// other cube's total times the weights of those dimensions, without
/// visiting the 200 million leaves it covers.
#[test]
fn a_value_copied_across_unread_dimensions_sums_in_closed_form() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Zandrel", "b", 50);
    dimension(&mut ops, "Pivvet", "q", 2000);
    dimension(&mut ops, "Ostrun", "r", 2000);
    // q0 and q1 again under a half-weighted total.
    ops.push(add("Pivvet", "Half", ElementType::Consolidated));
    for q in ["q0", "q1"] {
        ops.push(Op::AddEdge {
            dimension: "Pivvet".into(),
            hierarchy: String::new(),
            parent: "Half".into(),
            child: q.into(),
            weight: 0.5,
        });
    }
    measures(&mut ops, "Tag", &["Cost"]);
    measures(&mut ops, "Lot", &["Cost", "Units"]);
    ops.push(Op::CreateCube { name: "Quellmark".into(), dimensions: ["Zandrel", "Tag"].map(String::from).to_vec() });
    ops.push(Op::CreateCube {
        name: "Brindock".into(),
        dimensions: ["Pivvet", "Ostrun", "Zandrel", "Lot"].map(String::from).to_vec(),
    });
    db.execute(ops).unwrap();
    let prices: Vec<f64> = (0..50).map(|i| 1.25 + i as f64 * 0.5).collect();
    write(
        &db,
        "Quellmark",
        prices.iter().enumerate().map(|(i, p)| (vec![format!("b{i}"), "Cost".into()], *p)).collect(),
    );
    db.execute(vec![Op::SetRules {
        cube: "Brindock".into(),
        rules: Some("SKIPCHECK;\n['Cost'] = N: DB('Quellmark', !Zandrel, 'Cost') * 2 + 1;\n".into()),
    }])
    .unwrap();
    let total: f64 = prices.iter().sum();
    let t = std::time::Instant::now();
    let all = number(&db, "Brindock", &["All Pivvet", "All Ostrun", "All Zandrel", "Cost"]);
    assert!(close(all, 2000.0 * 2000.0 * (2.0 * total + 50.0)), "{all}");
    assert!(
        close(number(&db, "Brindock", &["Half", "All Ostrun", "b3", "Cost"]), 2000.0 * (2.0 * prices[3] + 1.0)),
        "half"
    );
    assert!(close(number(&db, "Brindock", &["q7", "r9", "All Zandrel", "Cost"]), 2.0 * total + 50.0), "one unit");
    assert!(t.elapsed() < std::time::Duration::from_secs(20), "{:?}", t.elapsed());
}

/// A rate taken from an override where one is entered and from another
/// cube otherwise, on every one of 200 million cells: its total is the
/// other cube's part in closed form, corrected at the overrides.
#[test]
fn an_override_or_a_copied_value_sums_in_closed_form() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Zandrel", "b", 50);
    dimension(&mut ops, "Pivvet", "q", 2000);
    dimension(&mut ops, "Ostrun", "r", 2000);
    measures(&mut ops, "Tag", &["Cost"]);
    measures(&mut ops, "Lot", &["Rate", "Over"]);
    ops.push(Op::CreateCube { name: "Quellmark".into(), dimensions: ["Zandrel", "Tag"].map(String::from).to_vec() });
    ops.push(Op::CreateCube {
        name: "Brindock".into(),
        dimensions: ["Pivvet", "Ostrun", "Zandrel", "Lot"].map(String::from).to_vec(),
    });
    db.execute(ops).unwrap();
    let prices: Vec<f64> = (0..50).map(|i| 3.0 + i as f64).collect();
    write(
        &db,
        "Quellmark",
        prices.iter().enumerate().map(|(i, p)| (vec![format!("b{i}"), "Cost".into()], *p)).collect(),
    );
    let overrides = [("q1", "r2", 3usize, 0.5), ("q7", "r7", 10, -2.0), ("q1999", "r0", 49, 9.0)];
    write(
        &db,
        "Brindock",
        overrides
            .iter()
            .map(|(q, r, b, v)| (vec![q.to_string(), r.to_string(), format!("b{b}"), "Over".into()], *v))
            .collect(),
    );
    db.execute(vec![Op::SetRules {
        cube: "Brindock".into(),
        rules: Some(
            "SKIPCHECK;\n['Rate'] = N: IF(['Over'] <> 0, ['Over'], DB('Quellmark', !Zandrel, 'Cost') / 100);\n".into(),
        ),
    }])
    .unwrap();
    let t = std::time::Instant::now();
    let base: f64 = prices.iter().map(|p| p / 100.0).sum::<f64>() * 2000.0 * 2000.0;
    let fix: f64 = overrides.iter().map(|(_, _, b, v)| v - prices[*b] / 100.0).sum();
    let all = number(&db, "Brindock", &["All Pivvet", "All Ostrun", "All Zandrel", "Rate"]);
    assert!(close(all, base + fix), "{all} against {}", base + fix);
    assert!(
        close(number(&db, "Brindock", &["q1", "All Ostrun", "b3", "Rate"]), 1999.0 * prices[3] / 100.0 + 0.5),
        "one unit"
    );
    assert!(t.elapsed() < std::time::Duration::from_secs(20), "{:?}", t.elapsed());
}

/// A product of factors over separate dimensions (4 million combinations
/// of two dimensions of 2,000): summed as the product of each one's sum.
#[test]
fn a_product_over_separate_dimensions_sums_factor_by_factor() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Pivvet", "q", 2000);
    dimension(&mut ops, "Ostrun", "r", 2000);
    measures(&mut ops, "Lot", &["Rate"]);
    ops.push(Op::CreateCube {
        name: "Brindock".into(),
        dimensions: ["Pivvet", "Ostrun", "Lot"].map(String::from).to_vec(),
    });
    db.execute(ops).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Brindock".into(),
        rules: Some(
            "SKIPCHECK;\n['Rate'] = N: (DIMIX('Pivvet', !Pivvet) - 1) * (DIMIX('Ostrun', !Ostrun) - 1) * 2;\n".into(),
        ),
    }])
    .unwrap();
    let t = std::time::Instant::now();
    // The leaves are elements 2 to 2001 (the total is first): DIMIX - 1 runs 1..=2000.
    let side: f64 = (1..=2000).map(f64::from).sum();
    let all = number(&db, "Brindock", &["All Pivvet", "All Ostrun", "Rate"]);
    assert!(close(all, side * side * 2.0), "{all}");
    assert!(t.elapsed() < std::time::Duration::from_secs(20), "{:?}", t.elapsed());
}

/// Stock carried from month to month, each month using a total of another
/// cube that a rule works out (what is demanded of each product times what
/// the product takes of the material): the opening of the last of twelve
/// months is what the months before it add up to, worked out here. The
/// totals of the other cube are read together a month at a time, however
/// many months the chain has (past the eighth they were read one by one),
/// and each from the few products that take the material, not from every
/// product demanded (the part written first in the rule was listed: twenty
/// times the cells).
#[test]
fn stock_carried_through_months_reads_what_was_used_together() {
    const MATERIALS: usize = 150;
    const PLANTS: usize = 8;
    const PRODUCTS: usize = 100;
    const MONTHS: usize = 12;
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Material", "r", MATERIALS);
    dimension(&mut ops, "Plant", "p", PLANTS);
    dimension(&mut ops, "Product", "f", PRODUCTS);
    dimension(&mut ops, "Month", "m", MONTHS);
    ops.push(Op::AddAttribute { dimension: "Month".into(), name: "Before".into(), kind: AttributeKind::String });
    for m in 1..MONTHS {
        ops.push(Op::SetAttribute {
            dimension: "Month".into(),
            hierarchy: String::new(),
            element: format!("m{m}"),
            attribute: "Before".into(),
            value: Some(AttrValue::Text(format!("m{}", m - 1))),
        });
    }
    ops.push(Op::CreateDimension { name: "StockM".into() });
    for n in ["Opening", "Receipts", "Used"] {
        ops.push(add("StockM", n, ElementType::Numeric));
    }
    ops.push(add("StockM", "Closing", ElementType::Consolidated));
    for (child, weight) in [("Opening", 1.0), ("Receipts", 1.0), ("Used", -1.0)] {
        ops.push(Op::AddEdge {
            dimension: "StockM".into(),
            hierarchy: String::new(),
            parent: "Closing".into(),
            child: child.into(),
            weight,
        });
    }
    let cube = |name: &str, dims: &[&str]| Op::CreateCube {
        name: name.into(),
        dimensions: dims.iter().map(|d| (*d).to_string()).collect(),
    };
    ops.push(cube("Demand", &["Product", "Plant", "Month"]));
    ops.push(cube("Parts", &["Product", "Material"]));
    ops.push(cube("Need", &["Product", "Material", "Plant", "Month"]));
    ops.push(cube("Stock", &["Material", "Plant", "Month", "StockM"]));
    db.execute(ops).unwrap();
    // Most products are demanded at a plant and month; two or three take a material.
    let demand = |f: usize, p: usize, m: usize| {
        if (f + p + m).is_multiple_of(4) {
            0.0
        } else {
            (5 + (f * 3 + p * 7 + m) % 20) as f64
        }
    };
    let takes = |f: usize, r: usize| if (f * 7 + r).is_multiple_of(15) { (1 + (f + r) % 5) as f64 / 2.0 } else { 0.0 };
    let receipt =
        |r: usize, p: usize, m: usize| if (r + p * 2 + m).is_multiple_of(5) { (100 + r * 10 + m) as f64 } else { 0.0 };
    let (mut d, mut parts, mut receipts) = (Vec::new(), Vec::new(), Vec::new());
    for f in 0..PRODUCTS {
        for p in 0..PLANTS {
            for m in 0..MONTHS {
                if demand(f, p, m) != 0.0 {
                    d.push((vec![format!("f{f}"), format!("p{p}"), format!("m{m}")], demand(f, p, m)));
                }
            }
        }
        for r in 0..MATERIALS {
            if takes(f, r) != 0.0 {
                parts.push((vec![format!("f{f}"), format!("r{r}")], takes(f, r)));
            }
        }
    }
    for r in 0..MATERIALS {
        for p in 0..PLANTS {
            for m in 0..MONTHS {
                if receipt(r, p, m) != 0.0 {
                    receipts.push((
                        vec![format!("r{r}"), format!("p{p}"), format!("m{m}"), "Receipts".into()],
                        receipt(r, p, m),
                    ));
                }
            }
        }
    }
    write(&db, "Demand", d);
    write(&db, "Parts", parts);
    write(&db, "Stock", receipts);
    db.execute(vec![
        Op::SetRules {
            cube: "Need".into(),
            rules: Some("[] = N: DB('Demand', !Product, !Plant, !Month) * DB('Parts', !Product, !Material);\n".into()),
        },
        Op::SetRules {
            cube: "Stock".into(),
            rules: Some(
                "['Opening'] = N: IF(ATTRS('Month', !Month, 'Before') @= '', 100,
    DB('Stock', !Material, !Plant, ATTRS('Month', !Month, 'Before'), 'Closing'));
['Used'] = N: DB('Need', 'All Product', !Material, !Plant, !Month);\n"
                    .into(),
            ),
        },
    ])
    .unwrap();
    // The same, month after month, in plain arithmetic.
    let mut expected = 0.0;
    for r in 0..MATERIALS {
        for p in 0..PLANTS {
            let mut opening = 100.0;
            for m in 0..MONTHS - 1 {
                let used: f64 = (0..PRODUCTS).map(|f| demand(f, p, m) * takes(f, r)).sum();
                opening = opening + receipt(r, p, m) - used;
            }
            expected += opening;
        }
    }
    // One total of what was used, by itself: from the products that take
    // the material (about 7 of 100), not from those demanded at the plant
    // and month (75), which the rule names first.
    let _ = saltydb_core::rules::stats::take();
    let used = number(&db, "Need", &["All Product", "r5", "p1", "m3"]);
    let st = saltydb_core::rules::stats::take();
    assert!(close(used, (0..PRODUCTS).map(|f| demand(f, 1, 3) * takes(f, 5)).sum()), "{used}");
    assert!(st.nonzero_keys < 20, "listed by what is demanded, not by what takes the material: {st:?}");
    let _ = saltydb_core::rules::stats::take();
    let last = format!("m{}", MONTHS - 1);
    let got = number(&db, "Stock", &["All Material", "All Plant", &last, "Opening"]);
    let st = saltydb_core::rules::stats::take();
    assert!(close(got, expected), "{got} here, {expected} worked out");
    // 1,200 chains of eleven months: what each month used is asked for
    // while its opening still waits for the month before, so all 13,200
    // totals are read together after the first round (asked for only once
    // the opening was known, they took a round a month).
    assert!(st.slices_computed <= 3, "a round a month: {st:?}");
    assert!(st.nonzero_sets < 200, "the totals used were read one by one: {st:?}");

    // What is used read only where the month opened with something (it
    // always did): now a month's use cannot be asked for before its opening
    // is known, and the chain takes a round a month, eleven of them. Past
    // the eighth round the totals were read one by one; a cell whose chain
    // waits is not followed down again by the months after it; and a
    // month's 1,200 totals are read as a box of their own, not as one box
    // with the few a later month asked for.
    db.execute(vec![Op::SetRules {
        cube: "Stock".into(),
        rules: Some(
            "['Opening'] = N: IF(ATTRS('Month', !Month, 'Before') @= '', 100,
    DB('Stock', !Material, !Plant, ATTRS('Month', !Month, 'Before'), 'Closing'));
['Used'] = N: IF(['Opening'] > -1000000000, DB('Need', 'All Product', !Material, !Plant, !Month), 0);\n"
                .into(),
        ),
    }])
    .unwrap();
    db.execute(vec![Op::SetRules { cube: "Need".into(), rules: None }]).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Need".into(),
        rules: Some("[] = N: DB('Demand', !Product, !Plant, !Month) * DB('Parts', !Product, !Material);\n".into()),
    }])
    .unwrap();
    let _ = saltydb_core::rules::stats::take();
    let got = number(&db, "Stock", &["All Material", "All Plant", &last, "Opening"]);
    let st = saltydb_core::rules::stats::take();
    println!("{st:?}");
    assert!(close(got, expected), "{got} here, {expected} worked out");
    assert!(st.slices_computed >= 10, "a round a month here: {st:?}");
    assert!(st.kernel_walked < 2_000_000, "every month followed its chain down again in every round: {st:?}");
    assert!(st.nonzero_sets < 200, "the totals used were read one by one past the eighth round: {st:?}");
}

/// Stock carried through a test of a total of another cube: a month that
/// used more than 40 closes with the month before's closing less what it
/// used, any other with that closing and what it received (both read the
/// month before by name). While the test waits for the total used, both
/// ways on are gone into, so every month's total is asked for in the same
/// round: not a round a month (the month before was asked for only once
/// the test was known). The closing of the last month is the one worked
/// out here.
#[test]
fn a_chain_through_a_test_of_a_total_asks_for_every_month_together() {
    const MATERIALS: usize = 100;
    const PLANTS: usize = 4;
    const PRODUCTS: usize = 100;
    const MONTHS: usize = 12;
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Material", "r", MATERIALS);
    dimension(&mut ops, "Plant", "p", PLANTS);
    dimension(&mut ops, "Product", "f", PRODUCTS);
    dimension(&mut ops, "Month", "m", MONTHS);
    ops.push(Op::AddAttribute { dimension: "Month".into(), name: "Before".into(), kind: AttributeKind::String });
    for m in 1..MONTHS {
        ops.push(Op::SetAttribute {
            dimension: "Month".into(),
            hierarchy: String::new(),
            element: format!("m{m}"),
            attribute: "Before".into(),
            value: Some(AttrValue::Text(format!("m{}", m - 1))),
        });
    }
    measures(&mut ops, "StockM", &["Receipts", "Closing"]);
    let cube = |name: &str, dims: &[&str]| Op::CreateCube {
        name: name.into(),
        dimensions: dims.iter().map(|d| (*d).to_string()).collect(),
    };
    ops.push(cube("Demand", &["Product", "Plant", "Month"]));
    ops.push(cube("Parts", &["Product", "Material"]));
    ops.push(cube("Need", &["Product", "Material", "Plant", "Month"]));
    ops.push(cube("Stock", &["Material", "Plant", "Month", "StockM"]));
    db.execute(ops).unwrap();
    let demand = |f: usize, p: usize, m: usize| {
        if (f + p + m).is_multiple_of(4) {
            0.0
        } else {
            (5 + (f * 3 + p * 7 + m) % 20) as f64
        }
    };
    let takes = |f: usize, r: usize| if (f * 7 + r).is_multiple_of(15) { (1 + (f + r) % 5) as f64 / 2.0 } else { 0.0 };
    let receipt =
        |r: usize, p: usize, m: usize| if (r + p * 2 + m).is_multiple_of(5) { (100 + r * 10 + m) as f64 } else { 0.0 };
    let (mut d, mut parts, mut receipts) = (Vec::new(), Vec::new(), Vec::new());
    for f in 0..PRODUCTS {
        for p in 0..PLANTS {
            for m in 0..MONTHS {
                if demand(f, p, m) != 0.0 {
                    d.push((vec![format!("f{f}"), format!("p{p}"), format!("m{m}")], demand(f, p, m)));
                }
            }
        }
        for r in 0..MATERIALS {
            if takes(f, r) != 0.0 {
                parts.push((vec![format!("f{f}"), format!("r{r}")], takes(f, r)));
            }
        }
    }
    for r in 0..MATERIALS {
        for p in 0..PLANTS {
            for m in 0..MONTHS {
                if receipt(r, p, m) != 0.0 {
                    receipts.push((
                        vec![format!("r{r}"), format!("p{p}"), format!("m{m}"), "Receipts".into()],
                        receipt(r, p, m),
                    ));
                }
            }
        }
    }
    write(&db, "Demand", d);
    write(&db, "Parts", parts);
    write(&db, "Stock", receipts);
    db.execute(vec![
        Op::SetRules {
            cube: "Need".into(),
            rules: Some("[] = N: DB('Demand', !Product, !Plant, !Month) * DB('Parts', !Product, !Material);
".into()),
        },
        Op::SetRules {
            cube: "Stock".into(),
            rules: Some(
                "['Closing'] = N: IF(ATTRS('Month', !Month, 'Before') @= '', 100,
    IF(DB('Need', 'All Product', !Material, !Plant, !Month) > 40,
        DB('Stock', !Material, !Plant, ATTRS('Month', !Month, 'Before'), 'Closing') - DB('Need', 'All Product', !Material, !Plant, !Month),
        DB('Stock', !Material, !Plant, ATTRS('Month', !Month, 'Before'), 'Closing') + ['Receipts']));
"
                    .into(),
            ),
        },
    ])
    .unwrap();
    // The same, month after month, in plain arithmetic.
    let mut expected = 0.0;
    for r in 0..MATERIALS {
        for p in 0..PLANTS {
            let mut closing = 100.0;
            for m in 1..MONTHS {
                let used: f64 = (0..PRODUCTS).map(|f| demand(f, p, m) * takes(f, r)).sum();
                closing = if used > 40.0 { closing - used } else { closing + receipt(r, p, m) };
            }
            expected += closing;
        }
    }
    let _ = saltydb_core::rules::stats::take();
    let last = format!("m{}", MONTHS - 1);
    let got = number(&db, "Stock", &["All Material", "All Plant", &last, "Closing"]);
    let st = saltydb_core::rules::stats::take();
    assert!(close(got, expected), "{got} here, {expected} worked out");
    assert!(st.kernel_rounds <= 3, "a round a month: {st:?}");
}

/// A cell of another cube read at the place a cell of this one holds
/// (`DB('Curve', DIMNM('Age', ['MoB']), 'Left')`: what is left of a loan at
/// the months it has been on the book) is read by the kernels: the element
/// at the place, with no name made and looked up. A place of 0 or past the
/// last element reads nothing. The totals are the sums worked out here from
/// the inputs. (No kernel followed such a reference: every cell whose
/// statement had one went through the general evaluation, 2.8 of 4.3 s of
/// a first read of three million such cells.)
#[test]
fn a_cell_read_at_the_place_another_cell_holds() {
    const LOANS: usize = 300;
    const MONTHS: usize = 24;
    const AGES: usize = 20;
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Loan", "l", LOANS);
    dimension(&mut ops, "Month", "m", MONTHS);
    let ages: Vec<String> = (0..AGES).map(|a| format!("a{a}")).collect();
    measures(&mut ops, "Age", &ages.iter().map(String::as_str).collect::<Vec<_>>());
    measures(&mut ops, "LentM", &["Amount", "Start"]);
    measures(&mut ops, "CurveM", &["Left"]);
    measures(&mut ops, "BookM", &["MoB", "Balance", "Before"]);
    let cube = |name: &str, dims: &[&str]| Op::CreateCube {
        name: name.into(),
        dimensions: dims.iter().map(|d| (*d).to_string()).collect(),
    };
    ops.push(cube("Lent", &["Loan", "LentM"]));
    ops.push(cube("Curve", &["Age", "CurveM"]));
    ops.push(cube("Book", &["Loan", "Month", "BookM"]));
    db.execute(ops).unwrap();
    // Two loans in three are lent, in a month of the first eighteen.
    let mut seed = 0x10A4_B00Cu64;
    let mut next = |below: u64| {
        seed = saltydb_core::xorshift(seed);
        seed % below
    };
    let lent: Vec<Option<(f64, usize)>> =
        (0..LOANS).map(|_| (next(3) > 0).then(|| ((1000 + next(9000)) as f64, 1 + next(18) as usize))).collect();
    let left: Vec<f64> = (0..AGES).map(|a| 1.0 - a as f64 * 0.04).collect();
    let mut cells = Vec::new();
    for (l, loan) in lent.iter().enumerate() {
        if let Some((amount, start)) = loan {
            cells.push((vec![format!("l{l}"), "Amount".to_string()], *amount));
            cells.push((vec![format!("l{l}"), "Start".to_string()], *start as f64));
        }
    }
    write(&db, "Lent", cells);
    write(
        &db,
        "Curve",
        left.iter().enumerate().map(|(a, v)| (vec![format!("a{a}"), "Left".to_string()], *v)).collect(),
    );
    // (The months come after `All Month` in their dimension: a month's
    // number is its place less one.)
    db.execute(vec![Op::SetRules {
        cube: "Book".into(),
        rules: Some(
            "['MoB'] = N: IF(DB('Lent', !Loan, 'Start') = 0 % DIMIX('Month', !Month) - 1 < DB('Lent', !Loan, 'Start'), 0, \
               DIMIX('Month', !Month) - DB('Lent', !Loan, 'Start'));\n\
             ['Balance'] = N: IF(['MoB'] = 0, 0, DB('Lent', !Loan, 'Amount') * DB('Curve', DIMNM('Age', ['MoB']), 'Left'));\n\
             ['Before'] = N: IF(['MoB'] = 0, 0, DB('Lent', !Loan, 'Amount') * DB('Curve', DIMNM('Age', ['MoB'] - 1), 'Left'));"
                .into(),
        ),
    }])
    .unwrap();
    // What the rules say, from the inputs: a loan's months on the book in
    // month m (1 in the month it is lent), and what is left at that place.
    let at = |place: usize| if (1..=AGES).contains(&place) { left[place - 1] } else { 0.0 };
    let expected = |month: usize, before: usize| -> f64 {
        lent.iter()
            .flatten()
            .filter(|(_, start)| month >= *start)
            .map(|(amount, start)| amount * at(month - start + 1 - before))
            .sum()
    };
    // The totals over every month first, by the kernels: no cell of them
    // is left to the general evaluation. (A month's own total is of fewer
    // cells than the kernels take.)
    let (all, all_before): (f64, f64) =
        (1..=MONTHS).map(|m| (expected(m, 0), expected(m, 1))).fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1));
    let _ = saltydb_core::rules::stats::take();
    assert!(close(number(&db, "Book", &["All Loan", "All Month", "Balance"]), all));
    assert!(close(number(&db, "Book", &["All Loan", "All Month", "Before"]), all_before));
    let s = saltydb_core::rules::stats::take();
    assert!(s.reads < 200, "{} cells read by the general evaluation", s.reads);
    assert!(all > 0.0 && all_before > 0.0 && all_before != all, "{all} {all_before}");
    for m in 1..=MONTHS {
        let month = format!("m{}", m - 1);
        let (balance, before) = (expected(m, 0), expected(m, 1));
        assert!(close(number(&db, "Book", &["All Loan", &month, "Balance"]), balance), "{month}: {balance}");
        assert!(close(number(&db, "Book", &["All Loan", &month, "Before"]), before), "{month} before: {before}");
    }
    // Past the last age (a loan lent in month 1 is at place 21 in month 21)
    // and at place 0 (the month it is lent, one before): nothing.
    let (old, _) = lent.iter().enumerate().find_map(|(l, x)| x.filter(|x| x.1 <= 3).map(|x| (l, x))).unwrap();
    assert_eq!(number(&db, "Book", &[&format!("l{old}"), "m23", "Balance"]), 0.0);
    let (new, (_, start)) = lent.iter().enumerate().find_map(|(l, x)| x.map(|x| (l, x))).unwrap();
    assert_eq!(number(&db, "Book", &[&format!("l{new}"), &format!("m{}", start - 1), "Before"]), 0.0);
    assert!(number(&db, "Book", &[&format!("l{new}"), &format!("m{}", start - 1), "Balance"]) > 0.0);
}

/// A cube whose rules calculate nothing (feeders alone, as the cubes other
/// cubes read have them, or comments alone) is read as a cube without
/// rules: its totals are its cells' sums, made together in one pass, no
/// cell of it is a rule's, and it can be written. With a statement added
/// the rules calculate again. (Such a cube was read through the rule
/// engine, each total on its own: 273 totals over 130,000 stored cells
/// took 125 ms, where they take 3.)
#[test]
fn rules_that_calculate_nothing_leave_a_cube_a_plain_one() {
    const ITEMS: usize = 60;
    const DAYS: usize = 90;
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    dimension(&mut ops, "Item", "i", ITEMS);
    dimension(&mut ops, "Day", "d", DAYS);
    // (The week ending at each day: totals that share their leaves.)
    for d in 0..DAYS {
        ops.push(add("Day", &format!("week to d{d}"), ElementType::Consolidated));
        for k in d.saturating_sub(6)..=d {
            ops.push(edge("Day", &format!("week to d{d}"), &format!("d{k}")));
        }
    }
    measures(&mut ops, "M", &["Qty", "Twice"]);
    ops.push(Op::CreateCube { name: "Sold".into(), dimensions: vec!["Item".into(), "Day".into(), "M".into()] });
    db.execute(ops).unwrap();
    let mut seed = 0x5EED_F00Du64;
    let mut qty = vec![vec![0.0f64; DAYS]; ITEMS];
    let mut cells = Vec::new();
    for (i, row) in qty.iter_mut().enumerate() {
        for (d, q) in row.iter_mut().enumerate() {
            seed = saltydb_core::xorshift(seed);
            if !seed.is_multiple_of(3) {
                *q = (seed % 97) as f64 + 1.0;
                cells.push((vec![format!("i{i}"), format!("d{d}"), "Qty".to_string()], *q));
            }
        }
    }
    write(&db, "Sold", cells);
    let weeks = |twice: bool| -> Vec<f64> {
        let model = db.model();
        let cube = model.cube("Sold").unwrap();
        let coords: Vec<Vec<u32>> = (0..DAYS)
            .map(|d| {
                let names =
                    ["All Item".to_string(), format!("week to d{d}"), if twice { "Twice" } else { "Qty" }.to_string()];
                model.resolve(cube, &names.iter().map(ElementSpec::new).collect::<Vec<_>>()).unwrap()
            })
            .collect();
        let refs: Vec<&[u32]> = coords.iter().map(Vec::as_slice).collect();
        model.read_many(cube, &refs).unwrap().into_iter().map(|v| v.as_number().unwrap()).collect()
    };
    let expected: Vec<f64> =
        (0..DAYS).map(|d| (d.saturating_sub(6)..=d).map(|k| qty.iter().map(|row| row[k]).sum::<f64>()).sum()).collect();
    let plain = weeks(false);
    assert_eq!(plain, expected);
    // A query that leaves out what is empty and asks for the cells' flags:
    // its rows, its values and which cells a rule gives.
    let asked = || {
        use saltydb_core::mdx::{self, AllowAll, MdxOptions};
        let q = mdx::parse_query(
            "SELECT {[M].[M].[Qty], [M].[M].[Twice]} ON 0, NON EMPTY {[Item].[Item].Members} * {[Day].[Day].[d3], [Day].[Day].[week to d9]} ON 1 FROM [Sold]",
        )
        .unwrap();
        let r = mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
        let rows: Vec<String> = r.axes[1].tuples.iter().map(|t| format!("{}|{}", t[0].name, t[1].name)).collect();
        let cells: Vec<(f64, bool)> =
            r.cells.iter().map(|c| (c.value.as_number().unwrap_or(0.0), c.rule_derived)).collect();
        (rows, cells)
    };
    let asked_plain = asked();
    assert!(asked_plain.0.len() > ITEMS && asked_plain.1.iter().all(|c| !c.1));
    for rules in ["SKIPCHECK;\nFEEDERS;\n['Qty'] => ['Twice'];", "# Nothing is calculated here.\n", "SKIPCHECK;\n"] {
        db.execute(vec![Op::SetRules { cube: "Sold".into(), rules: Some(rules.into()) }]).unwrap();
        let _ = saltydb_core::rules::stats::take();
        assert_eq!(weeks(false), expected, "{rules:?}");
        let s = saltydb_core::rules::stats::take();
        assert_eq!((s.reads, s.consolidations, s.nonzero_sets), (0, 0, 0), "read by the rule engine: {rules:?}");
        let model = db.model();
        let cube = model.cube("Sold").unwrap();
        let cell = model.resolve(cube, &["i1".into(), "d1".into(), "Twice".into()]).unwrap();
        assert!(!model.rule_applies(cube, &cell).unwrap(), "{rules:?}");
        assert!(model.compiled_rules(cube).is_none() && !model.calculates(cube), "{rules:?}");
        let _ = saltydb_core::rules::stats::take();
        assert_eq!(asked(), asked_plain, "{rules:?}");
        let s = saltydb_core::rules::stats::take();
        assert_eq!((s.reads, s.nonzero_sets), (0, 0), "a query read it by the rule engine: {rules:?}");
        write(&db, "Sold", vec![(vec!["i1".into(), "d1".into(), "Twice".into()], 0.0)]);
    }
    // A statement: the rules calculate, and the cell is theirs.
    db.execute(vec![Op::SetRules { cube: "Sold".into(), rules: Some("['Twice'] = N: ['Qty'] * 2;".into()) }]).unwrap();
    assert_eq!(weeks(true), expected.iter().map(|v| v * 2.0).collect::<Vec<_>>());
    let model = db.model();
    let cube = model.cube("Sold").unwrap();
    let cell = model.resolve(cube, &["i1".into(), "d1".into(), "Twice".into()]).unwrap();
    assert!(model.rule_applies(cube, &cell).unwrap() && model.compiled_rules(cube).is_some() && model.calculates(cube));
    drop(model);
    assert!(asked().1.iter().any(|c| c.1), "no cell of the query is a rule's");
}
