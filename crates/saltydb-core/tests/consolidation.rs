//! The consolidation engine: totals are the weighted sums of their leaves
//! whichever way they are worked out (leaf by leaf, by a scan, in closed
//! form, as a slice, brought up to date from the cells written since).

use saltydb_core::config::SyncMode;
use saltydb_core::{CellValue, CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Op};

fn open(dir: &std::path::Path) -> std::sync::Arc<Database> {
    let mut c = DatabaseConfig::in_dir("Cons", dir);
    c.storage.sync_mode = SyncMode::Never;
    Database::open(c).unwrap()
}

fn add(dim: &str, name: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: dim.into(), hierarchy: String::new(), name: name.into(), element_type: t }
}

fn edge(dim: &str, p: &str, c: &str, weight: f64) -> Op {
    Op::AddEdge { dimension: dim.into(), hierarchy: String::new(), parent: p.into(), child: c.into(), weight }
}

/// A dimension of `leaves` numeric elements `<prefix>0..` under `total`.
fn flat(ops: &mut Vec<Op>, dim: &str, prefix: &str, leaves: usize, total: &str) {
    ops.push(Op::CreateDimension { name: dim.into() });
    ops.push(add(dim, total, ElementType::Consolidated));
    for i in 0..leaves {
        ops.push(add(dim, &format!("{prefix}{i}"), ElementType::Numeric));
        ops.push(edge(dim, total, &format!("{prefix}{i}"), 1.0));
    }
}

fn measures(ops: &mut Vec<Op>, dim: &str, names: &[&str]) {
    ops.push(Op::CreateDimension { name: dim.into() });
    for n in names {
        ops.push(add(dim, n, ElementType::Numeric));
    }
}

fn write(db: &Database, cube: &str, at: &[&str], v: f64) {
    let model = db.model();
    let c = model.cube(cube).unwrap();
    let coords = model.resolve(c, &at.iter().map(|n| ElementSpec::new(*n)).collect::<Vec<_>>()).unwrap();
    db.execute(vec![Op::WriteCells { cube: cube.into(), cells: vec![CellWrite { coords, value: v.into() }] }]).unwrap();
}

fn num(db: &Database, cube: &str, at: &[&str]) -> f64 {
    db.read_cell(cube, &at.iter().map(|n| ElementSpec::new(*n)).collect::<Vec<_>>()).unwrap().as_number().unwrap()
}

/// Several cells read together (a grid).
fn nums(db: &Database, cube: &str, cells: &[&[&str]]) -> Vec<f64> {
    let model = db.model();
    let c = model.cube(cube).unwrap();
    let coords: Vec<Vec<u32>> = cells
        .iter()
        .map(|at| model.resolve(c, &at.iter().map(|n| ElementSpec::new(*n)).collect::<Vec<_>>()).unwrap())
        .collect();
    let refs: Vec<&[u32]> = coords.iter().map(Vec::as_slice).collect();
    model
        .read_many(c, &refs)
        .unwrap()
        .into_iter()
        .map(|v| match v {
            CellValue::Number(n) => n,
            CellValue::String(_) => f64::NAN,
        })
        .collect()
}

/// A total of a rule that reads another cube at a consolidated element is
/// the sum of what the rule gives at each leaf: where the other cube's own
/// rules give that consolidated cell, their value, not the sum of its leaves.
#[test]
fn a_total_of_a_rule_reading_another_cubes_rule_total() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    flat(&mut ops, "Kiln", "k", 4, "AllKilns");
    measures(&mut ops, "Bisque", &["Baked", "Glazed"]);
    flat(&mut ops, "Tint", "t", 2, "AllTints");
    ops.push(Op::CreateCube { name: "Shades".into(), dimensions: vec!["Kiln".into(), "Tint".into()] });
    ops.push(Op::CreateCube { name: "Pottery".into(), dimensions: vec!["Kiln".into(), "Bisque".into()] });
    db.execute(ops).unwrap();
    for k in 0..4 {
        write(&db, "Shades", &[&format!("k{k}"), "t0"], 1.0);
        write(&db, "Shades", &[&format!("k{k}"), "t1"], 2.0);
    }
    db.execute(vec![
        Op::SetRules { cube: "Shades".into(), rules: Some("['AllTints'] = C: 7;\n".into()) },
        Op::SetRules {
            cube: "Pottery".into(),
            rules: Some("['Glazed'] = N: DB('Shades', !Kiln, 'AllTints');\n".into()),
        },
    ])
    .unwrap();
    assert_eq!(num(&db, "Shades", &["k1", "AllTints"]), 7.0);
    assert_eq!(num(&db, "Pottery", &["k1", "Glazed"]), 7.0);
    let leaves: f64 = (0..4).map(|k| num(&db, "Pottery", &[&format!("k{k}"), "Glazed"])).sum();
    assert_eq!(leaves, 28.0);
    assert_eq!(num(&db, "Pottery", &["AllKilns", "Glazed"]), leaves);
}

/// A string statement ahead of a numeric one does not hold numeric cells:
/// the total of the numeric statement's cells is the sum of its leaves.
#[test]
fn a_string_statement_does_not_hold_the_leaves_of_a_total() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    flat(&mut ops, "Kiln", "k", 4, "AllKilns");
    measures(&mut ops, "Bisque", &["Baked", "Glazed"]);
    ops.push(add("Bisque", "Remark", ElementType::String));
    ops.push(Op::CreateCube { name: "Pottery".into(), dimensions: vec!["Kiln".into(), "Bisque".into()] });
    db.execute(ops).unwrap();
    for k in 0..4 {
        write(&db, "Pottery", &[&format!("k{k}"), "Baked"], (k + 1) as f64);
    }
    db.execute(vec![Op::SetRules {
        cube: "Pottery".into(),
        rules: Some("['k1'] = S: 'checked';\n['Glazed'] = N: ['Baked'] * 2;\n".into()),
    }])
    .unwrap();
    assert_eq!(num(&db, "Pottery", &["k1", "Glazed"]), 4.0);
    let leaves: f64 = (0..4).map(|k| num(&db, "Pottery", &[&format!("k{k}"), "Glazed"])).sum();
    assert_eq!(leaves, 20.0);
    assert_eq!(num(&db, "Pottery", &["AllKilns", "Glazed"]), leaves);
}

fn small_cube(db: &Database, rules: Option<&str>) {
    let mut ops = Vec::new();
    flat(&mut ops, "Kiln", "k", 6, "AllKilns");
    ops.push(add("Kiln", "FirstKilns", ElementType::Consolidated));
    for k in 0..3 {
        ops.push(edge("Kiln", "FirstKilns", &format!("k{k}"), 1.0));
    }
    measures(&mut ops, "Bisque", &["Baked", "Glazed"]);
    ops.push(Op::CreateCube { name: "Pottery".into(), dimensions: vec!["Kiln".into(), "Bisque".into()] });
    db.execute(ops).unwrap();
    if let Some(r) = rules {
        db.execute(vec![Op::SetRules { cube: "Pottery".into(), rules: Some(r.into()) }]).unwrap();
    }
}

/// A total read, then read again after a large amount came and went: what
/// is left is the sum of the cells that are there, to the last digit.
fn large_amounts_come_and_go(rules: Option<&str>, measure: &str, factor: f64, grid: bool) {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    small_cube(&db, rules);
    let total = |db: &Database| {
        if grid {
            nums(db, "Pottery", &[&["AllKilns", measure], &["FirstKilns", measure]])[0]
        } else {
            num(db, "Pottery", &["AllKilns", measure])
        }
    };
    for (small, large) in [(0.5, 1e12), (1234.56, 1e15), (0.001, 3e13)] {
        write(&db, "Pottery", &["k0", "Baked"], small);
        assert_eq!(total(&db), small * factor, "{small} alone");
        write(&db, "Pottery", &["k1", "Baked"], large);
        assert_eq!(total(&db), (large + small) * factor, "{small} and {large}");
        write(&db, "Pottery", &["k1", "Baked"], 0.0);
        assert_eq!(total(&db), small * factor, "{small} after {large} came and went");
        // Halved step by step, then gone.
        write(&db, "Pottery", &["k2", "Baked"], large);
        let _ = total(&db);
        let mut left = large;
        for _ in 0..50 {
            left = (left / 2.0).floor();
            write(&db, "Pottery", &["k2", "Baked"], left);
            let _ = total(&db);
        }
        write(&db, "Pottery", &["k2", "Baked"], 0.0);
        assert_eq!(total(&db), small * factor, "{small} after {large} went bit by bit");
    }
}

#[test]
fn a_total_kept_up_to_date_keeps_its_digits() {
    large_amounts_come_and_go(None, "Baked", 1.0, false);
}

#[test]
fn a_grid_kept_up_to_date_keeps_its_digits() {
    large_amounts_come_and_go(None, "Baked", 1.0, true);
}

#[test]
fn a_rule_total_kept_up_to_date_keeps_its_digits() {
    large_amounts_come_and_go(Some("['Glazed'] = N: ABS(['Baked']) * 2;\n"), "Glazed", 2.0, false);
}

#[test]
fn a_rule_grid_kept_up_to_date_keeps_its_digits() {
    large_amounts_come_and_go(Some("['Glazed'] = N: ABS(['Baked']) * 2;\n"), "Glazed", 2.0, true);
}

/// Kilns under totals with weights 1, -1, 0.3 and 0, wheels with 1 and
/// 0.1: cube Pottery (Kiln, Wheel, Bisque).
fn weighted_cube(db: &Database, rules: Option<&str>) {
    let mut ops = Vec::new();
    flat(&mut ops, "Kiln", "k", 6, "AllKilns");
    ops.push(add("Kiln", "NetKilns", ElementType::Consolidated));
    for (k, w) in [(0, 1.0), (1, -1.0), (2, 0.3), (3, 0.0)] {
        ops.push(edge("Kiln", "NetKilns", &format!("k{k}"), w));
    }
    ops.push(Op::CreateDimension { name: "Wheel".into() });
    ops.push(add("Wheel", "AllWheels", ElementType::Consolidated));
    for (j, w) in [1.0, 1.0, 0.1].into_iter().enumerate() {
        ops.push(add("Wheel", &format!("w{j}"), ElementType::Numeric));
        ops.push(edge("Wheel", "AllWheels", &format!("w{j}"), w));
    }
    measures(&mut ops, "Bisque", &["Baked", "Glazed"]);
    ops.push(Op::CreateCube {
        name: "Pottery".into(),
        dimensions: vec!["Kiln".into(), "Wheel".into(), "Bisque".into()],
    });
    db.execute(ops).unwrap();
    if let Some(r) = rules {
        db.execute(vec![Op::SetRules { cube: "Pottery".into(), rules: Some(r.into()) }]).unwrap();
    }
}

/// Totals read after every write (so they are brought up to date from the
/// cells written, time after time) are the totals a database holding the
/// same cells sums from its leaves, whatever came and went in between,
/// amounts of every size among them: zero where those are zero, and
/// otherwise the same to a few units in the last place (a sum that held
/// 1e15 keeps the digits of what stays down to 1e-17, not further).
fn kept_totals_are_the_totals_summed_afresh(rules: Option<&str>, measure: &str) {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    weighted_cube(&db, rules);
    let singles: [[&str; 3]; 2] = [["AllKilns", "AllWheels", measure], ["NetKilns", "AllWheels", measure]];
    let grid: [&[&str]; 4] = [
        &["AllKilns", "AllWheels", measure],
        &["NetKilns", "AllWheels", measure],
        &["NetKilns", "w1", measure],
        &["k2", "AllWheels", measure],
    ];
    let amounts = [0.0, 0.0, 0.001, 0.07, 0.5, 3.0, 19.99, 1234.56, -1234.56, 1e9, 3e12, -3e12, 1e15, -1e15];
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let mut cells: std::collections::BTreeMap<(usize, usize), f64> = Default::default();
    let _ = saltydb_core::rules::stats::take();
    let (mut values_updated, mut slices_updated) = (0, 0);
    for step in 0..400 {
        for _ in 0..1 + rnd(3) {
            let at = (rnd(6), rnd(3));
            // (Large amounts mostly go again soon.)
            let v = match cells.get(&at) {
                Some(x) if x.abs() >= 1e9 && rnd(3) > 0 => 0.0,
                _ => amounts[rnd(amounts.len())],
            };
            write(&db, "Pottery", &[&format!("k{}", at.0), &format!("w{}", at.1), "Baked"], v);
            cells.insert(at, v);
        }
        // (One by one first: read after the grid they are taken from it.)
        let mut kept: Vec<f64> = singles.iter().map(|c| num(&db, "Pottery", c)).collect();
        kept.extend(nums(&db, "Pottery", &grid));
        let stats = saltydb_core::rules::stats::take();
        values_updated += stats.values_updated;
        slices_updated += stats.slices_updated;
        if step % 8 != 7 {
            continue;
        }
        let other = tempfile::tempdir().unwrap();
        let fresh = open(other.path());
        weighted_cube(&fresh, rules);
        for (at, v) in &cells {
            if *v != 0.0 {
                write(&fresh, "Pottery", &[&format!("k{}", at.0), &format!("w{}", at.1), "Baked"], *v);
            }
        }
        let mut summed: Vec<f64> = singles.iter().map(|c| num(&fresh, "Pottery", c)).collect();
        summed.extend(nums(&fresh, "Pottery", &grid));
        let _ = saltydb_core::rules::stats::take();
        for (i, (k, s)) in kept.iter().zip(&summed).enumerate() {
            assert!((k - s).abs() <= 4.0 * f64::EPSILON * s.abs(), "after step {step}, cell {i}: kept {k}, summed {s}");
        }
    }
    // (Brought up to date, not summed again every time.)
    assert!(values_updated > 500, "single totals brought up to date: {values_updated}");
    assert!(slices_updated > 250, "grids brought up to date: {slices_updated}");
}

#[test]
fn kept_totals_are_the_totals_summed_afresh_without_rules() {
    kept_totals_are_the_totals_summed_afresh(None, "Baked");
}

#[test]
fn kept_totals_are_the_totals_summed_afresh_with_rules() {
    // (Not linear: its totals are summed from its leaves, not from the
    // stored totals in closed form.)
    kept_totals_are_the_totals_summed_afresh(Some("['Glazed'] = N: ABS(['Baked']) * 0.3;\n"), "Glazed");
}

/// Amounts that cancel leave exactly what does not, in a total large enough
/// to be summed on several threads as in one summed on one.
#[test]
fn amounts_that_cancel_across_scan_threads_leave_no_residue() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let n = 400;
    let mut ops = Vec::new();
    flat(&mut ops, "Kiln", "k", n, "AllKilns");
    flat(&mut ops, "Wheel", "w", n, "AllWheels");
    ops.push(Op::CreateCube { name: "Throws".into(), dimensions: vec!["Kiln".into(), "Wheel".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Throws").unwrap();
    let id = |k: &str, w: &str| model.resolve(cube, &[ElementSpec::new(k), ElementSpec::new(w)]).unwrap();
    // Every amount of the first half of the wheels is taken back in the
    // second half: tenths, which no partial sum holds exactly. One cell
    // holds a little more: what the total comes to.
    let mut cells = Vec::with_capacity(n * n);
    for i in 0..n {
        for j in 0..n / 2 {
            let v = 0.1 * (1 + (i * 31 + j * 17) % 9) as f64;
            let more = if (i, j) == (7, 5) { 1e-7 } else { 0.0 };
            cells.push(CellWrite { coords: id(&format!("k{i}"), &format!("w{j}")), value: (v + more).into() });
            cells.push(CellWrite { coords: id(&format!("k{i}"), &format!("w{}", j + n / 2)), value: (-v).into() });
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Throws".into(), cells }]).unwrap();
    let v = 0.1 * (1 + (7 * 31 + 5 * 17) % 9) as f64;
    let left = (v + 1e-7) - v;
    assert_eq!(num(&db, "Throws", &["AllKilns", "AllWheels"]), left);
    let grid = nums(&db, "Throws", &[&["AllKilns", "AllWheels"], &["k1", "AllWheels"], &["AllKilns", "w3"]]);
    assert_eq!(grid[0], left);
    assert_eq!(grid[1], 0.0);
    let column: f64 = (0..n).map(|i| 0.1 * (1 + (i * 31 + 3 * 17) % 9) as f64).sum();
    assert!((grid[2] - column).abs() < 1e-9, "{} against {column}", grid[2]);
}

/// Pottery (Kiln, Bisque) glazes what is baked at the rate of the kiln's
/// shade: Shades (Kiln, Tint). Four kilns baking 1, 2, 3 and 4, all at 2.
fn shaded_pottery(db: &Database) {
    let mut ops = Vec::new();
    flat(&mut ops, "Kiln", "k", 4, "AllKilns");
    measures(&mut ops, "Bisque", &["Baked", "Glazed"]);
    measures(&mut ops, "Tint", &["t0"]);
    ops.push(Op::CreateCube { name: "Shades".into(), dimensions: vec!["Kiln".into(), "Tint".into()] });
    ops.push(Op::CreateCube { name: "Pottery".into(), dimensions: vec!["Kiln".into(), "Bisque".into()] });
    db.execute(ops).unwrap();
    for k in 0..4 {
        write(db, "Pottery", &[&format!("k{k}"), "Baked"], (k + 1) as f64);
        write(db, "Shades", &[&format!("k{k}"), "t0"], 2.0);
    }
    db.execute(vec![Op::SetRules {
        cube: "Pottery".into(),
        rules: Some("['Glazed'] = N: ['Baked'] * DB('Shades', !Kiln, 't0');\n".into()),
    }])
    .unwrap();
}

fn id(db: &Database, cube: &str, at: &[&str]) -> Vec<u32> {
    let model = db.model();
    model.resolve(model.cube(cube).unwrap(), &at.iter().map(|n| ElementSpec::new(*n)).collect::<Vec<_>>()).unwrap()
}

/// What a sandbox shows of a cube whose rules read a cube the sandbox
/// changed is the sandbox's alone: the base data's totals stay the base
/// data's, also once the base cube has been written as often as the
/// sandbox, and another user's sandbox written as often shows its own.
#[test]
fn totals_seen_through_a_sandbox_stay_in_the_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    shaded_pottery(&db);
    let total = ["AllKilns", "Glazed"];
    let grid: [&[&str]; 2] = [&["AllKilns", "Glazed"], &["k0", "Glazed"]];
    assert_eq!(num(&db, "Pottery", &total), 20.0);
    assert_eq!(nums(&db, "Pottery", &grid), [20.0, 2.0]);
    for (owner, rate) in [("ann", 10.0), ("bob", 100.0)] {
        db.execute(vec![Op::CreateSandbox { owner: owner.into(), name: "Sketch".into() }]).unwrap();
        db.execute(vec![Op::SandboxWrite {
            owner: owner.into(),
            name: "Sketch".into(),
            cube: "Shades".into(),
            cells: vec![CellWrite { coords: id(&db, "Shades", &["k0", "t0"]), value: rate.into() }],
        }])
        .unwrap();
    }
    let seen_by = |db: &Database, owner: &str| -> (f64, Vec<f64>) {
        let model = db.model();
        let view = model.sandbox(owner, "Sketch").unwrap().view(&model);
        let cube = view.cube("Pottery").unwrap();
        let one = view.read_cell(cube, &id(db, "Pottery", &total)).unwrap().as_number().unwrap();
        let cells: Vec<Vec<u32>> = grid.iter().map(|c| id(db, "Pottery", c)).collect();
        let refs: Vec<&[u32]> = cells.iter().map(Vec::as_slice).collect();
        let many = view.read_many(cube, &refs).unwrap().iter().map(|v| v.as_number().unwrap()).collect();
        (one, many)
    };
    let seen = |db: &Database| seen_by(db, "ann");
    // 10 x 1 + 2 x (2 + 3 + 4).
    assert_eq!(seen(&db), (28.0, vec![28.0, 10.0]));
    assert_eq!(seen_by(&db, "bob"), (118.0, vec![118.0, 100.0]));
    assert_eq!(seen(&db), (28.0, vec![28.0, 10.0]));
    assert_eq!(num(&db, "Pottery", &total), 20.0);
    // The base rates change: 2 x 1 + 3 x 2 + 2 x (3 + 4).
    write(&db, "Shades", &["k1", "t0"], 3.0);
    assert_eq!(num(&db, "Pottery", &total), 22.0);
    assert_eq!(nums(&db, "Pottery", &grid), [22.0, 2.0]);
    // And through the sandbox: 10 x 1 + 3 x 2 + 2 x (3 + 4).
    assert_eq!(seen(&db), (30.0, vec![30.0, 10.0]));
    write(&db, "Shades", &["k2", "t0"], 1.0);
    assert_eq!(num(&db, "Pottery", &total), 19.0);
    assert_eq!(nums(&db, "Pottery", &grid), [19.0, 2.0]);
    assert_eq!(seen(&db), (27.0, vec![27.0, 10.0]));
    assert_eq!(seen_by(&db, "bob"), (117.0, vec![117.0, 100.0]));
}

/// What a transaction reads between its writes is its own: after it
/// commits (or is dropped), the totals are those of the cells as they are.
#[test]
fn totals_read_inside_a_transaction_stay_in_the_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    shaded_pottery(&db);
    let total = id(&db, "Pottery", &["AllKilns", "Glazed"]);
    assert_eq!(num(&db, "Pottery", &["AllKilns", "Glazed"]), 20.0);
    {
        let mut tx = db.begin();
        tx.write_one("Shades", id(&db, "Shades", &["k0", "t0"]), 10.0.into(), false).unwrap();
        let model = tx.model();
        let cube = model.cube("Pottery").unwrap().clone();
        assert_eq!(tx.read_cell(&cube, &total).unwrap().as_number().unwrap(), 28.0);
        tx.write_one("Shades", id(&db, "Shades", &["k1", "t0"]), 5.0.into(), false).unwrap();
        tx.commit().unwrap();
    }
    // 10 x 1 + 5 x 2 + 2 x (3 + 4).
    assert_eq!(num(&db, "Pottery", &["AllKilns", "Glazed"]), 34.0);
    {
        // Dropped without committing.
        let mut tx = db.begin();
        tx.write_one("Shades", id(&db, "Shades", &["k2", "t0"]), 100.0.into(), false).unwrap();
        let model = tx.model();
        let cube = model.cube("Pottery").unwrap().clone();
        assert_eq!(tx.read_cell(&cube, &total).unwrap().as_number().unwrap(), 328.0);
    }
    assert_eq!(num(&db, "Pottery", &["AllKilns", "Glazed"]), 34.0);
    write(&db, "Shades", &["k3", "t0"], 1.0);
    // 10 x 1 + 5 x 2 + 2 x 3 + 1 x 4.
    assert_eq!(num(&db, "Pottery", &["AllKilns", "Glazed"]), 30.0);
}

/// A grid of rule totals is brought up to date after a write however many
/// cubes its rules read. (The stamp of the data a cube's rules read was a
/// product that grew with every cube read; from three cubes on it mostly
/// fell among the stamps kept for data that changes unseen, and the grid
/// was summed again after every write.)
#[test]
fn grids_of_rules_reading_several_cubes_are_brought_up_to_date() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    flat(&mut ops, "Kiln", "k", 6, "AllKilns");
    ops.push(add("Kiln", "FirstKilns", ElementType::Consolidated));
    for k in 0..3 {
        ops.push(edge("Kiln", "FirstKilns", &format!("k{k}"), 1.0));
    }
    measures(&mut ops, "Bisque", &["Baked", "Glazed"]);
    measures(&mut ops, "Tint", &["t0"]);
    for lookup in ["Shades", "Slips", "Clays"] {
        ops.push(Op::CreateCube { name: lookup.into(), dimensions: vec!["Kiln".into(), "Tint".into()] });
    }
    ops.push(Op::CreateCube { name: "Pottery".into(), dimensions: vec!["Kiln".into(), "Bisque".into()] });
    db.execute(ops).unwrap();
    let mut baked = [0.0; 6];
    for k in 0..6 {
        baked[k] = (k + 1) as f64;
        write(&db, "Pottery", &[&format!("k{k}"), "Baked"], baked[k]);
        write(&db, "Shades", &[&format!("k{k}"), "t0"], 2.0);
        write(&db, "Slips", &[&format!("k{k}"), "t0"], 0.5 * (k + 1) as f64);
        write(&db, "Clays", &[&format!("k{k}"), "t0"], 1.0);
    }
    db.execute(vec![Op::SetRules {
        cube: "Pottery".into(),
        rules: Some(
            "['Glazed'] = N: ['Baked'] * DB('Shades', !Kiln, 't0') * DB('Slips', !Kiln, 't0') + DB('Clays', !Kiln, 't0');\n"
                .into(),
        ),
    }])
    .unwrap();
    let grid: [&[&str]; 2] = [&["AllKilns", "Glazed"], &["FirstKilns", "Glazed"]];
    let expected = |baked: &[f64; 6]| -> Vec<f64> {
        let leaf = |k: usize| baked[k] * 2.0 * (0.5 * (k + 1) as f64) + 1.0;
        vec![(0..6).map(leaf).sum(), (0..3).map(leaf).sum()]
    };
    assert_eq!(nums(&db, "Pottery", &grid), expected(&baked));
    let _ = saltydb_core::rules::stats::take();
    for round in 0..40 {
        let k = round % 6;
        baked[k] = (round + 2) as f64;
        write(&db, "Pottery", &[&format!("k{k}"), "Baked"], baked[k]);
        assert_eq!(nums(&db, "Pottery", &grid), expected(&baked), "round {round}");
    }
    let stats = saltydb_core::rules::stats::take();
    assert_eq!((stats.slices_computed, stats.slices_updated), (0, 40), "{stats:?}");
}

/// A statement with a formula for leaves and one for totals
/// (`[area] = N: a; C: b;`): each kind of cell takes its own formula, and
/// after `CONTINUE` the statements that follow, as on the reference server
/// (whose answers these are, each worked out by hand as well).
#[test]
fn a_statement_with_a_formula_for_leaves_and_one_for_totals() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    flat(&mut ops, "Kiln", "k", 2, "HotKilns");
    flat(&mut ops, "Wheel", "w", 3, "AllWheels");
    measures(&mut ops, "Bisque", &["Baked", "Thinned", "Stepped", "Turned", "Dipped"]);
    ops.push(Op::CreateCube {
        name: "Pottery".into(),
        dimensions: vec!["Kiln".into(), "Wheel".into(), "Bisque".into()],
    });
    db.execute(ops).unwrap();
    for (k, w, v) in [("k0", "w0", 4.25), ("k0", "w1", -3.0), ("k0", "w2", 0.1), ("k1", "w0", 7.0), ("k1", "w2", 2.5)] {
        write(&db, "Pottery", &[k, w, "Baked"], v);
    }
    let rules = "['Thinned'] = N: ['Baked'] \\ 4; C: ['Baked'] * 2;
['Stepped'] = N: IF(['Baked'] > 5, 1, CONTINUE); C: IF(['Baked'] > 10, 9, CONTINUE);
['Stepped'] = N: 7;
['Stepped'] = C: 70;
['Turned'] = N: IF(['Baked'] > 5, 1, CONTINUE); C: 9;
['Turned'] = N: 7;
['Dipped'] = N: 1; C: IF(['Baked'] > 10, 9, CONTINUE);
['Dipped'] = C: 70;
";
    db.execute(vec![Op::SetRules { cube: "Pottery".into(), rules: Some(rules.into()) }]).unwrap();
    let model = db.model();
    assert!(saltydb_core::rules::check(rules, &model, model.cube("Pottery").unwrap()).is_empty());
    // Rows k0, k1 and their total; columns w0, w1, w2 and their total.
    let expected: [(&str, [f64; 12]); 5] = [
        ("Baked", [4.25, -3.0, 0.1, 1.35, 7.0, 0.0, 2.5, 9.5, 11.25, -3.0, 2.6, 10.85]),
        // A quarter at the leaves, twice the total at totals.
        ("Thinned", [1.0625, -0.75, 0.025, 2.7, 1.75, 0.0, 0.625, 19.0, 22.5, -6.0, 5.2, 21.7]),
        // Leaves: 1 above 5, else on to the next statement (7). Totals: 9
        // above 10, else on to the next statement for totals (the one for
        // leaves between them is passed over): 70.
        ("Stepped", [7.0, 7.0, 7.0, 70.0, 1.0, 7.0, 7.0, 70.0, 9.0, 70.0, 70.0, 9.0]),
        ("Turned", [7.0, 7.0, 7.0, 9.0, 1.0, 7.0, 7.0, 9.0, 9.0, 9.0, 9.0, 9.0]),
        // Totals: 9 above 10, else on to the next statement for totals.
        ("Dipped", [1.0, 1.0, 1.0, 70.0, 1.0, 1.0, 1.0, 70.0, 9.0, 70.0, 70.0, 9.0]),
    ];
    let kilns = ["k0", "k1", "HotKilns"];
    let wheels = ["w0", "w1", "w2", "AllWheels"];
    for (measure, values) in expected {
        let cells: Vec<[&str; 3]> = kilns.iter().flat_map(|k| wheels.iter().map(move |w| [*k, *w, measure])).collect();
        let refs: Vec<&[&str]> = cells.iter().map(|c| c.as_slice()).collect();
        let near = |got: &[f64]| got.iter().zip(&values).all(|(g, v)| (g - v).abs() < 1e-12);
        // One by one, and as one grid.
        let single: Vec<f64> = cells.iter().map(|c| num(&db, "Pottery", c)).collect();
        assert!(near(&single), "{measure} one by one: {single:?}");
        let grid = nums(&db, "Pottery", &refs);
        assert!(near(&grid), "{measure} as a grid: {grid:?}");
    }
    // The other way round is not a statement (nor is it on the reference server).
    let backwards = "['Thinned'] = C: ['Baked'] * 2; N: ['Baked'] \\ 4;";
    assert!(!saltydb_core::rules::check(backwards, &model, model.cube("Pottery").unwrap()).is_empty());
}

/// Kilns k0, k1, k2 with HotKilns = k0 + k1, Shut = k0 + 0 x k1,
/// HalfShut = 0 x HotKilns + k2, Thrice = HotKilns + Shut - k1 and
/// Evened = k0 - Shut.
fn kilns_with_a_weight_of_zero(ops: &mut Vec<Op>) {
    ops.push(Op::CreateDimension { name: "Kiln".into() });
    for k in 0..3 {
        ops.push(add("Kiln", &format!("k{k}"), ElementType::Numeric));
    }
    for (total, children) in [
        ("HotKilns", vec![("k0", 1.0), ("k1", 1.0)]),
        ("Shut", vec![("k0", 1.0), ("k1", 0.0)]),
        ("HalfShut", vec![("HotKilns", 0.0), ("k2", 1.0)]),
        ("Thrice", vec![("HotKilns", 1.0), ("Shut", 1.0), ("k1", -1.0)]),
        ("Evened", vec![("k0", 1.0), ("Shut", -1.0)]),
    ] {
        ops.push(add("Kiln", total, ElementType::Consolidated));
        for (child, weight) in children {
            ops.push(edge("Kiln", total, child, weight));
        }
    }
}

/// A child of weight 0 is no part of a total, as on the reference server
/// (whose answers these are): an error cell beneath it leaves the total a
/// number. A leaf whose weights cancel (1 one way, -1 another) is part of
/// it: its error cell makes the total one, whichever way it is summed.
#[test]
fn a_child_of_weight_zero_is_no_part_of_a_total() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    kilns_with_a_weight_of_zero(&mut ops);
    flat(&mut ops, "Wheel", "w", 2, "AllWheels");
    measures(&mut ops, "Bisque", &["Baked", "Glazed"]);
    ops.push(Op::CreateCube {
        name: "Pottery".into(),
        dimensions: vec!["Kiln".into(), "Wheel".into(), "Bisque".into()],
    });
    db.execute(ops).unwrap();
    for (k, w, v) in [("k0", "w0", 4.25), ("k1", "w0", 7.0), ("k2", "w0", 0.2), ("k0", "w1", -3.0), ("k2", "w1", 11.0)]
    {
        write(&db, "Pottery", &[k, w, "Baked"], v);
    }
    // 7 over 0 at k1, w0: an error cell.
    db.execute(vec![Op::SetRules {
        cube: "Pottery".into(),
        rules: Some("['Glazed'] = N: ['Baked'] / (['Baked'] - 7);\n".into()),
    }])
    .unwrap();
    let (a, b, c, d) = (4.25 / (4.25 - 7.0), 0.2 / (0.2 - 7.0), -3.0 / (-3.0 - 7.0), 11.0 / (11.0 - 7.0));
    let kilns = ["k0", "k1", "k2", "HotKilns", "Shut", "HalfShut", "Thrice", "Evened"];
    let wheels = ["w0", "w1", "AllWheels"];
    // (None: an error cell.)
    let expected: [[Option<f64>; 3]; 8] = [
        [Some(a), Some(c), Some(a + c)],
        [None, Some(0.0), None],
        [Some(b), Some(d), Some(b + d)],
        [None, Some(c), None],
        [Some(a), Some(c), Some(a + c)],
        [Some(b), Some(d), Some(b + d)],
        [None, Some(2.0 * c), None],
        [Some(0.0), Some(0.0), Some(0.0)],
    ];
    let cells: Vec<[&str; 3]> = kilns.iter().flat_map(|k| wheels.iter().map(move |w| [*k, *w, "Glazed"])).collect();
    let refs: Vec<&[&str]> = cells.iter().map(|c| c.as_slice()).collect();
    let single: Vec<f64> = cells.iter().map(|c| num(&db, "Pottery", c)).collect();
    let grid = nums(&db, "Pottery", &refs);
    for (i, want) in expected.iter().flatten().enumerate() {
        for (how, got) in [("alone", single[i]), ("in a grid", grid[i])] {
            match want {
                None => assert!(!got.is_finite(), "{:?} {how}: {got}, an error cell there", cells[i]),
                Some(v) => assert!((got - v).abs() < 1e-12, "{:?} {how}: {got}, {v} there", cells[i]),
            }
        }
    }
}

/// Spreading into a total leaves the cells beneath a child of weight 0 as
/// they are, as on the reference server (whose answers these are).
#[test]
fn spreading_leaves_what_is_beneath_a_child_of_weight_zero() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = vec![Op::CreateDimension { name: "Kiln".into() }];
    for k in ["a", "b", "c", "d", "e"] {
        ops.push(add("Kiln", k, ElementType::Numeric));
    }
    ops.push(add("Kiln", "Crock", ElementType::Consolidated));
    ops.push(add("Kiln", "Heap", ElementType::Consolidated));
    for (p, c, w) in [
        ("Crock", "d", 1.0),
        ("Crock", "e", 1.0),
        ("Heap", "a", 1.0),
        ("Heap", "b", 0.0),
        ("Heap", "c", 1.0),
        ("Heap", "Crock", 0.0),
    ] {
        ops.push(edge("Kiln", p, c, w));
    }
    measures(&mut ops, "Bisque", &["Baked"]);
    ops.push(Op::CreateCube { name: "Pottery".into(), dimensions: vec!["Kiln".into(), "Bisque".into()] });
    db.execute(ops).unwrap();
    let spread = |command: &str| {
        let model = db.model();
        let cube = model.cube("Pottery").unwrap();
        let at = id(&db, "Pottery", &["Heap", "Baked"]);
        let source = saltydb_core::spread::LocalSource(&model);
        let cells = saltydb_core::spread::expand(&model, &source, cube, at, CellValue::String(command.into()), None)
            .unwrap()
            .writes;
        db.execute(vec![Op::WriteCells { cube: "Pottery".into(), cells }]).unwrap();
    };
    let read = || -> Vec<f64> {
        ["a", "b", "c", "d", "e", "Heap"].iter().map(|k| num(&db, "Pottery", &[k, "Baked"])).collect()
    };
    spread("P300");
    assert_eq!(read(), [150.0, 0.0, 150.0, 0.0, 0.0, 300.0]);
    for (k, v) in [("a", 10.0), ("b", 20.0), ("c", 30.0), ("d", 40.0)] {
        write(&db, "Pottery", &[k, "Baked"], v);
    }
    spread("P80");
    assert_eq!(read(), [20.0, 20.0, 60.0, 40.0, 0.0, 80.0]);
    spread("P%50");
    assert_eq!(read(), [10.0, 20.0, 30.0, 40.0, 0.0, 40.0]);
    spread("C");
    assert_eq!(read(), [0.0, 20.0, 0.0, 40.0, 0.0, 0.0]);
}

/// A grid of totals in a cube of many dimensions: the leaf combinations
/// beneath them are more than any count holds (32 to the 26th), and the
/// totals are still the sums of the cells.
#[test]
fn totals_over_more_leaf_combinations_than_can_be_counted() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let n = 26;
    let mut ops = Vec::new();
    let names: Vec<String> = (0..n).map(|d| format!("Ledge{d}")).collect();
    for name in &names {
        flat(&mut ops, name, "s", 32, "All");
    }
    ops.push(Op::CreateCube { name: "Stacks".into(), dimensions: names.clone() });
    db.execute(ops).unwrap();
    let mut total = 0.0;
    let mut first = 0.0;
    for i in 0..32usize {
        let at: Vec<String> = (0..n).map(|d| format!("s{}", (i * (d + 3) + d) % 32)).collect();
        let refs: Vec<&str> = at.iter().map(String::as_str).collect();
        let v = (i + 1) as f64 * 0.5;
        write(&db, "Stacks", &refs, v);
        total += v;
        if at[0] == "s0" {
            first += v;
        }
    }
    let all = vec!["All"; n];
    let mut one = all.clone();
    one[0] = "s0";
    assert_eq!(nums(&db, "Stacks", &[&all, &one]), [total, first]);
    assert_eq!(num(&db, "Stacks", &all), total);
}

/// Totals kept between reads follow everything they depend on: the cells,
/// the hierarchy (a child added, moved, weighted anew, deleted), the rules
/// of the cube and of a cube they read, an attribute and a string cell a
/// rule reads. Each total is read alone and in a grid before and after
/// every change, and compared with the sum of its leaves read one by one.
#[test]
fn kept_totals_follow_what_they_depend_on() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    flat(&mut ops, "Kiln", "k", 5, "AllKilns");
    ops.push(add("Kiln", "FirstKilns", ElementType::Consolidated));
    for k in 0..2 {
        ops.push(edge("Kiln", "FirstKilns", &format!("k{k}"), 1.0));
    }
    ops.push(Op::AddAttribute {
        dimension: "Kiln".into(),
        name: "Flue".into(),
        kind: saltydb_core::AttributeKind::Numeric,
    });
    measures(&mut ops, "Bisque", &["Baked", "Glazed", "Scored", "Shaded"]);
    ops.push(add("Bisque", "Remark", ElementType::String));
    measures(&mut ops, "Tint", &["t0"]);
    ops.push(Op::CreateCube { name: "Shades".into(), dimensions: vec!["Kiln".into(), "Tint".into()] });
    ops.push(Op::CreateCube { name: "Pottery".into(), dimensions: vec!["Kiln".into(), "Bisque".into()] });
    db.execute(ops).unwrap();
    for k in 0..5 {
        write(&db, "Pottery", &[&format!("k{k}"), "Baked"], (k + 1) as f64);
        write(&db, "Shades", &[&format!("k{k}"), "t0"], 2.0);
    }
    let rules = |glazed: &str| {
        format!(
            "['Glazed'] = N: {glazed};
['Scored'] = N: IF(['Remark'] @= 'hot', ABS(['Baked']) * 10, ABS(['Baked']));
['Shaded'] = N: ABS(['Baked']) * DB('Shades', !Kiln, 't0');
"
        )
    };
    let set =
        |cube: &str, text: Option<String>| db.execute(vec![Op::SetRules { cube: cube.into(), rules: text }]).unwrap();
    set("Pottery", Some(rules("ABS(['Baked']) * ATTRN('Kiln', !Kiln, 'Flue')")));
    let check = |what: &str| {
        let model = db.model();
        let kilns = model.dimension("Kiln").unwrap();
        let hierarchy = kilns.default_hierarchy().unwrap();
        for measure in ["Baked", "Glazed", "Scored", "Shaded"] {
            let mut cells: Vec<[&str; 2]> = Vec::new();
            let mut sums: Vec<f64> = Vec::new();
            for total in ["AllKilns", "FirstKilns"] {
                let Some(t) = kilns.find_in(hierarchy, total) else { continue };
                let leaves = kilns.leaf_weights(t);
                sums.push(leaves.iter().map(|(e, w)| w * num(&db, "Pottery", &[kilns.element_name(e), measure])).sum());
                cells.push([total, measure]);
            }
            let refs: Vec<&[&str]> = cells.iter().map(|c| c.as_slice()).collect();
            let single: Vec<f64> = cells.iter().map(|c| num(&db, "Pottery", c)).collect();
            assert_eq!(single, sums, "{measure} alone, {what}");
            assert_eq!(nums(&db, "Pottery", &refs), sums, "{measure} in a grid, {what}");
        }
    };
    let hierarchy = String::new;
    check("at first");
    for k in 0..5 {
        db.execute(vec![Op::SetAttribute {
            dimension: "Kiln".into(),
            hierarchy: hierarchy(),
            element: format!("k{k}"),
            attribute: "Flue".into(),
            value: Some(saltydb_core::AttrValue::Number(1.0 + k as f64)),
        }])
        .unwrap();
        check("after an attribute was set");
    }
    write(&db, "Pottery", &["k3", "Baked"], 40.0);
    check("after a cell was written");
    let remark = |k: &str, text: &str| {
        let coords = id(&db, "Pottery", &[k, "Remark"]);
        db.execute(vec![Op::WriteCells {
            cube: "Pottery".into(),
            cells: vec![CellWrite { coords, value: text.into() }],
        }])
        .unwrap();
    };
    remark("k1", "hot");
    check("after a string cell a rule reads was written");
    remark("k4", "hot");
    remark("k1", "");
    check("after two more were written");
    write(&db, "Shades", &["k2", "t0"], 5.0);
    check("after a cell of a cube the rules read was written");
    set("Shades", Some("['t0'] = N: 7;\n".into()));
    check("after the cube the rules read was given rules");
    set("Shades", None);
    check("after those rules were taken away");
    set("Pottery", Some(rules("ABS(['Baked']) * 3")));
    check("after the rules were changed");
    db.execute(vec![Op::AddEdge {
        dimension: "Kiln".into(),
        hierarchy: hierarchy(),
        parent: "FirstKilns".into(),
        child: "k4".into(),
        weight: 1.0,
    }])
    .unwrap();
    check("after a child was added");
    db.execute(vec![Op::UpdateEdge {
        dimension: "Kiln".into(),
        hierarchy: hierarchy(),
        parent: "FirstKilns".into(),
        child: "k4".into(),
        weight: -0.5,
    }])
    .unwrap();
    check("after a weight was changed");
    db.execute(vec![Op::DeleteEdge {
        dimension: "Kiln".into(),
        hierarchy: hierarchy(),
        parent: "FirstKilns".into(),
        child: "k0".into(),
    }])
    .unwrap();
    check("after a child was taken away");
    db.execute(vec![
        add("Kiln", "k9", ElementType::Numeric),
        edge("Kiln", "AllKilns", "k9", 2.0),
        edge("Kiln", "FirstKilns", "k9", 1.0),
    ])
    .unwrap();
    write(&db, "Pottery", &["k9", "Baked"], 9.0);
    write(&db, "Shades", &["k9", "t0"], 3.0);
    check("after an element was added and written");
    db.execute(vec![Op::DeleteElement { dimension: "Kiln".into(), hierarchy: hierarchy(), name: "k3".into() }])
        .unwrap();
    check("after an element with cells was deleted");
    db.execute(vec![Op::DeleteElement { dimension: "Kiln".into(), hierarchy: hierarchy(), name: "FirstKilns".into() }])
        .unwrap();
    check("after a total was deleted");
}

/// Not a number in a table below: nothing (0).
const Z: f64 = 0.0;

/// The larder's cells as the reference server gives them with N: and C:
/// rules separate, by shelf and figure over the aisles a1, a2,
/// a3, AislePair, AllAisles (each back-checked by hand).
const LARDER_SEPARATE: &[(&str, &str, [f64; 5])] = &[
    ("s1", "Base", [7.25, 14.5, 21.75, 21.75, 43.5]),
    ("s1", "Twice", [14.5, 29.0, 43.5, 7.0, 7.0]),
    ("s1", "Ratio", [1.8125, 3.625, 5.4375, 0.3218390804597701, 0.16091954022988506]),
    ("s1", "Flagged", [Z, Z, 1.0, Z, 1.0]),
    ("s1", "Mixed", [8.25, 15.5, 22.75, 3.0, 3.0]),
    ("s1", "Kids", [21.75, 43.5, 65.25, 65.25, 130.5]),
    ("s1", "Either", [72.5, 145.0, 217.5, 217.5, 5.0]),
    ("s1", "Plain", [6.25, 13.5, 20.75, 1.0, 1.0]),
    ("s1", "Both", [21.75, 43.5, 65.25, 65.25, 130.5]),
    ("s2", "Base", [Z, -12.5, 43.5, -12.5, 31.0]),
    ("s2", "Twice", [Z, -25.0, 87.0, 7.0, 7.0]),
    ("s2", "Ratio", [Z, -3.125, 10.875, -0.56, 0.22580645161290322]),
    ("s2", "Flagged", [Z, Z, 1.0, Z, 1.0]),
    ("s2", "Mixed", [1.0, -11.5, 44.5, 3.0, 3.0]),
    ("s2", "Kids", [Z, -37.5, 130.5, -37.5, 93.0]),
    ("s2", "Either", [Z, -125.0, 435.0, -125.0, 5.0]),
    ("s2", "Plain", [-1.0, -13.5, 42.5, -14.5, 28.0]),
    ("s2", "Both", [Z, -37.5, 130.5, -37.5, 93.0]),
    ("s3", "Base", [50.75, Z, 65.25, 50.75, 116.0]),
    ("s3", "Twice", [101.5, Z, 130.5, 7.0, 7.0]),
    ("s3", "Ratio", [12.6875, Z, 16.3125, 0.13793103448275862, 0.0603448275862069]),
    ("s3", "Flagged", [1.0, Z, 1.0, 2.0, 1.0]),
    ("s3", "Mixed", [51.75, 1.0, 66.25, 3.0, 9.0]),
    ("s3", "Kids", [152.25, Z, 195.75, 152.25, 348.0]),
    ("s3", "Either", [507.5, Z, 652.5, 507.5, 5.0]),
    ("s3", "Plain", [49.75, -1.0, 64.25, 48.75, 113.0]),
    ("s3", "Both", [152.25, Z, 195.75, 152.25, 348.0]),
    ("s4", "Base", [72.5, 79.75, Z, 152.25, 152.25]),
    ("s4", "Twice", [145.0, 159.5, Z, 7.0, 7.0]),
    ("s4", "Ratio", [18.125, 19.9375, Z, 0.04597701149425287, 0.04597701149425287]),
    ("s4", "Flagged", [1.0, 1.0, Z, 1.0, 1.0]),
    ("s4", "Mixed", [73.5, 80.75, 1.0, 9.0, 9.0]),
    ("s4", "Kids", [217.5, 239.25, Z, 456.75, 456.75]),
    ("s4", "Either", [725.0, 797.5, Z, 1522.5, 5.0]),
    ("s4", "Plain", [71.5, 78.75, -1.0, 150.25, 149.25]),
    ("s4", "Both", [217.5, 239.25, Z, 456.75, 456.75]),
    ("s5", "Base", [94.25, 101.5, 108.75, 195.75, 304.5]),
    ("s5", "Twice", [188.5, 203.0, 217.5, 7.0, 7.0]),
    ("s5", "Ratio", [23.5625, 25.375, 27.1875, 0.035759897828863345, 0.022988505747126436]),
    ("s5", "Flagged", [1.0, 1.0, 1.0, 1.0, 1.0]),
    ("s5", "Mixed", [95.25, 102.5, 109.75, 9.0, 9.0]),
    ("s5", "Kids", [282.75, 304.5, 326.25, 587.25, 913.5]),
    ("s5", "Either", [942.5, 1015.0, 1087.5, 1957.5, 5.0]),
    ("s5", "Plain", [93.25, 100.5, 107.75, 193.75, 301.5]),
    ("s5", "Both", [282.75, 304.5, 326.25, 587.25, 913.5]),
    ("FewShelves", "Base", [7.25, 2.0, 65.25, 9.25, 74.5]),
    ("FewShelves", "Twice", [7.0, 7.0, 7.0, 7.0, 7.0]),
    ("FewShelves", "Ratio", [0.9655172413793104, 3.5, 0.10727969348659004, 0.7567567567567568, 0.09395973154362416]),
    ("FewShelves", "Flagged", [Z, Z, 2.0, Z, 2.0]),
    ("FewShelves", "Mixed", [3.0, 3.0, 9.0, 3.0, 9.0]),
    ("FewShelves", "Kids", [11.0, 11.0, 11.0, 11.0, 11.0]),
    ("FewShelves", "Either", [4.0, 4.0, 4.0, 4.0, 5.0]),
    ("FewShelves", "Plain", [5.25, Z, 63.25, 5.25, 68.5]),
    ("FewShelves", "Both", [21.75, 6.0, 195.75, 27.75, 223.5]),
    ("NetShelves", "Base", [-21.75, -79.75, 65.25, -101.5, -36.25]),
    ("NetShelves", "Twice", [7.0, 7.0, 7.0, 7.0, 7.0]),
    (
        "NetShelves",
        "Ratio",
        [-0.3218390804597701, -0.0877742946708464, 0.10727969348659004, -0.06896551724137931, -0.19310344827586207],
    ),
    ("NetShelves", "Flagged", [Z, -1.0, 2.0, -1.0, Z]),
    ("NetShelves", "Mixed", [3.0, 3.0, 9.0, 3.0, 3.0]),
    ("NetShelves", "Kids", [-65.25, -239.25, 195.75, -304.5, -108.75]),
    ("NetShelves", "Either", [4.0, 4.0, 4.0, 4.0, 5.0]),
    ("NetShelves", "Plain", [-21.75, -79.75, 65.25, -101.5, -36.25]),
    ("NetShelves", "Both", [-65.25, -239.25, 195.75, -304.5, -108.75]),
    ("AllShelves", "Base", [32.625, -27.0, 184.875, 5.625, 190.5]),
    ("AllShelves", "Twice", [7.0, 7.0, 7.0, 7.0, 7.0]),
    (
        "AllShelves",
        "Ratio",
        [0.21455938697318008, -0.25925925925925924, 0.03786342123056119, 1.2444444444444445, 0.03674540682414698],
    ),
    ("AllShelves", "Flagged", [0.5, -0.5, 1.0, Z, 1.0]),
    ("AllShelves", "Mixed", [3.0, 3.0, 9.0, 3.0, 9.0]),
    ("AllShelves", "Kids", [87.125, -76.0, 369.875, 0.125, 359.0]),
    ("AllShelves", "Either", [4.0, 4.0, 4.0, 4.0, 5.0]),
    ("AllShelves", "Plain", [30.125, -29.5, 182.375, 0.625, 183.0]),
    ("AllShelves", "Both", [97.875, -81.0, 554.625, 16.875, 571.5]),
];

const LARDER_NOTES: &[(&str, [&str; 5])] = &[
    ("s1", ["", "", "high", "high", "high"]),
    ("s2", ["", "", "high", "", "high"]),
    ("s3", ["high", "", "high", "high", "high"]),
    ("s4", ["high", "high", "", "high", "high"]),
    ("s5", ["high", "high", "high", "high", "high"]),
    ("FewShelves", ["", "", "high", "", "high"]),
    ("NetShelves", ["", "", "high", "", ""]),
    ("AllShelves", ["high", "", "high", "", "high"]),
];

const LARDER_RULES: &str = "['Twice'] = C: 7;\n['Twice'] = N: ['Base'] * 2;\n['Ratio'] = N: ['Base'] \\ 4;\n['Ratio'] = C: ['Twice'] \\ ['Base'];\n['Flagged'] = C: IF(['Base'] > 100, 1, CONTINUE);\n['Flagged'] = N: IF(['Base'] > 20, 1, 0);\n['Flagged'] = C: IF(['Base'] > 50, 2, STET);\n['Mixed'] = N: ['Base'] + 1; C: IF(['Base'] > 60, CONTINUE, 3);\n['Mixed'] = C: 9;\n['Kids'] = N: ['Base'] * 3;\n['Kids', 'AllShelves'] = C: ConsolidateChildren('Shelf');\n['Kids', 'FewShelves'] = C: 11;\n['Either', 'AllAisles'] = C: 5;\n['Either'] = IF(ELLEV('Shelf', !Shelf) = 0, ['Base'] * 10, 4);\n['Note'] = S: IF(['Base'] > 20, 'high', '');\n['Plain', 's1'] = C: 1;\n['Plain'] = N: ['Base'] - 1;";

/// Statements for leaves and statements for totals over the same areas, in
/// either order, with `CONTINUE` and `STET` between them, a statement with
/// both formulas, `ConsolidateChildren`, a statement without a qualifier
/// and a string statement, under weighted and nested totals: every cell as
/// the reference server gives it with N: and C: rules separate, read one by
/// one and as one grid.
#[test]
fn totals_with_separate_statements_for_leaves_and_totals() {
    {
        let table = LARDER_SEPARATE;
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("Cons", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        let mut ops = vec![Op::CreateDimension { name: "Shelf".into() }, Op::CreateDimension { name: "Aisle".into() }];
        for s in ["s1", "s2", "s3", "s4", "s5"] {
            ops.push(add("Shelf", s, ElementType::Numeric));
        }
        for a in ["a1", "a2", "a3"] {
            ops.push(add("Aisle", a, ElementType::Numeric));
        }
        for (d, t) in [
            ("Shelf", "FewShelves"),
            ("Shelf", "NetShelves"),
            ("Shelf", "AllShelves"),
            ("Aisle", "AislePair"),
            ("Aisle", "AllAisles"),
        ] {
            ops.push(add(d, t, ElementType::Consolidated));
        }
        ops.extend([
            edge("Shelf", "FewShelves", "s1", 1.0),
            edge("Shelf", "FewShelves", "s2", 1.0),
            edge("Shelf", "NetShelves", "s3", 1.0),
            edge("Shelf", "NetShelves", "s4", -1.0),
            edge("Shelf", "AllShelves", "FewShelves", 1.0),
            edge("Shelf", "AllShelves", "NetShelves", 1.0),
            edge("Shelf", "AllShelves", "s5", 0.5),
            edge("Aisle", "AislePair", "a1", 1.0),
            edge("Aisle", "AislePair", "a2", 1.0),
            edge("Aisle", "AllAisles", "AislePair", 1.0),
            edge("Aisle", "AllAisles", "a3", 1.0),
        ]);
        measures(&mut ops, "Jar", &["Base", "Twice", "Ratio", "Flagged", "Mixed", "Kids", "Either", "Plain"]);
        ops.push(add("Jar", "Both", ElementType::Consolidated));
        ops.push(edge("Jar", "Both", "Base", 1.0));
        ops.push(edge("Jar", "Both", "Twice", 1.0));
        ops.push(add("Jar", "Note", ElementType::String));
        ops.push(Op::CreateCube {
            name: "Larder".into(),
            dimensions: vec!["Shelf".into(), "Aisle".into(), "Jar".into()],
        });
        db.execute(ops).unwrap();
        for (shelf, aisle, v) in [
            ("s1", "a1", 7.25),
            ("s1", "a2", 14.5),
            ("s1", "a3", 21.75),
            ("s2", "a2", -12.5),
            ("s2", "a3", 43.5),
            ("s3", "a1", 50.75),
            ("s3", "a3", 65.25),
            ("s4", "a1", 72.5),
            ("s4", "a2", 79.75),
            ("s5", "a1", 94.25),
            ("s5", "a2", 101.5),
            ("s5", "a3", 108.75),
        ] {
            write(&db, "Larder", &[shelf, aisle, "Base"], v);
        }
        db.execute(vec![Op::SetRules { cube: "Larder".into(), rules: Some(LARDER_RULES.into()) }]).unwrap();
        let aisles = ["a1", "a2", "a3", "AislePair", "AllAisles"];
        let close = |got: f64, want: f64| (got - want).abs() <= 1e-9 * want.abs().max(1.0);
        let mut wrong = Vec::new();
        // One by one.
        for (shelf, fig, want) in table {
            for (aisle, w) in aisles.iter().zip(want) {
                let got = num(&db, "Larder", &[shelf, aisle, fig]);
                if !close(got, *w) {
                    wrong.push(format!("{shelf} {aisle} {fig}: {got} for {w}"));
                }
            }
        }
        // As one grid, twice (the second time from what the first kept).
        let cells: Vec<[&str; 3]> =
            table.iter().flat_map(|(shelf, fig, _)| aisles.iter().map(move |a| [*shelf, *a, *fig])).collect();
        let refs: Vec<&[&str]> = cells.iter().map(|c| &c[..]).collect();
        for round in 0..2 {
            let got = nums(&db, "Larder", &refs);
            for ((c, got), want) in cells.iter().zip(got).zip(table.iter().flat_map(|(_, _, w)| w.iter())) {
                if !close(got, *want) {
                    wrong.push(format!("grid {round} {c:?}: {got} for {want}"));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{} cells differ:
{}",
            wrong.len(),
            wrong.join(
                "
"
            )
        );
        for (shelf, notes) in LARDER_NOTES {
            for (aisle, want) in aisles.iter().zip(notes) {
                let got = db
                    .read_cell(
                        "Larder",
                        &[ElementSpec::new(*shelf), ElementSpec::new(*aisle), ElementSpec::new("Note")],
                    )
                    .unwrap();
                assert_eq!(got, CellValue::String((*want).into()), "{shelf} {aisle} Note");
            }
        }
    }
}

/// A cube made again (dropped, and created with the same dimensions, as a
/// process rebuilds one) is another cube to everything kept about cubes:
/// a rule that reads it, and a total over it, give the new cube's cells,
/// however alike the two are (the same place in memory, the same number
/// of writes).
#[test]
fn a_cube_made_again_is_read_anew() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    flat(&mut ops, "Wharf", "w", 40, "Every Wharf");
    ops.push(Op::CreateDimension { name: "Tide".into() });
    ops.push(add("Tide", "High", ElementType::Numeric));
    ops.push(Op::CreateCube { name: "Readings".into(), dimensions: vec!["Wharf".into(), "Tide".into()] });
    ops.push(Op::SetRules {
        cube: "Readings".into(),
        rules: Some("['High'] = N: DB('Gauges', !Wharf, 'High') * 2;\n".into()),
    });
    db.execute(ops).unwrap();
    let read = |cube: &str, wharf: &str| {
        db.read_cell(cube, &[ElementSpec::new(wharf), ElementSpec::new("High")]).unwrap().as_number().unwrap()
    };
    for round in 0..40u32 {
        db.execute(vec![Op::CreateCube { name: "Gauges".into(), dimensions: vec!["Wharf".into(), "Tide".into()] }])
            .unwrap();
        let model = db.model();
        let cube = model.cube("Gauges").unwrap();
        let cells = (0..40)
            .map(|i| CellWrite {
                coords: model.resolve(cube, &[format!("w{i}").as_str().into(), "High".into()]).unwrap(),
                value: CellValue::Number(f64::from(round + 1)),
            })
            .collect();
        drop(model);
        db.execute(vec![Op::WriteCells { cube: "Gauges".into(), cells }]).unwrap();
        let value = f64::from(round + 1);
        assert_eq!(read("Gauges", "Every Wharf"), 40.0 * value, "round {round}");
        assert_eq!(read("Readings", "w7"), 2.0 * value, "round {round}");
        assert_eq!(read("Readings", "Every Wharf"), 80.0 * value, "round {round}");
        db.execute(vec![Op::DeleteCube { name: "Gauges".into() }]).unwrap();
    }
}

/// A spread into a total gives the same leaves, to the bit, whatever way
/// the cells got into the store (one write, or a write per cell in another
/// order), and touches nothing outside the total.
#[test]
fn a_spread_does_not_depend_on_how_the_cells_were_written() {
    const KILNS: usize = 60;
    const SHELVES: usize = 7;
    let value = |k: usize, s: usize| ((k * 31 + s * 17) % 23 + 1) as f64 / 7.0;
    let mut results: Vec<Vec<u64>> = Vec::new();
    for one_by_one in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let mut ops = Vec::new();
        flat(&mut ops, "Kiln", "k", KILNS, "All Kilns");
        ops.push(add("Kiln", "Front", ElementType::Consolidated));
        for k in 0..KILNS / 3 {
            ops.push(edge("Kiln", "Front", &format!("k{k}"), 1.0));
        }
        flat(&mut ops, "Shelf", "s", SHELVES, "All Shelves");
        measures(&mut ops, "Bisque", &["Baked", "Glazed"]);
        ops.push(Op::CreateCube {
            name: "Pottery".into(),
            dimensions: vec!["Kiln".into(), "Shelf".into(), "Bisque".into()],
        });
        db.execute(ops).unwrap();
        let mut cells: Vec<(String, String, &str, f64)> = Vec::new();
        for k in 0..KILNS {
            for s in 0..SHELVES {
                cells.push((format!("k{k}"), format!("s{s}"), "Baked", value(k, s)));
                cells.push((format!("k{k}"), format!("s{s}"), "Glazed", value(s, k)));
            }
        }
        if one_by_one {
            for (k, s, m, v) in cells.iter().rev() {
                write(&db, "Pottery", &[k, s, m], *v);
            }
        } else {
            let model = db.model();
            let c = model.cube("Pottery").unwrap();
            let cells = cells
                .iter()
                .map(|(k, s, m, v)| CellWrite {
                    coords: model.resolve(c, &[k.as_str().into(), s.as_str().into(), (*m).into()]).unwrap(),
                    value: (*v).into(),
                })
                .collect();
            db.execute(vec![Op::WriteCells { cube: "Pottery".into(), cells }]).unwrap();
        }
        for (at, command) in [(["Front", "All Shelves", "Baked"], "P1000.3"), (["All Kilns", "s3", "Baked"], "P%37.1")]
        {
            let model = db.model();
            let cube = model.cube("Pottery").unwrap();
            let at = model.resolve(cube, &at.map(ElementSpec::new)).unwrap();
            let source = saltydb_core::spread::LocalSource(&model);
            let cells =
                saltydb_core::spread::expand(&model, &source, cube, at, CellValue::String(command.into()), None)
                    .unwrap()
                    .writes;
            assert!(!cells.is_empty());
            db.execute(vec![Op::WriteCells { cube: "Pottery".into(), cells }]).unwrap();
        }
        let mut bits = Vec::new();
        for k in 0..KILNS {
            for s in 0..SHELVES {
                let (k, s) = (format!("k{k}"), format!("s{s}"));
                bits.push(num(&db, "Pottery", &[&k, &s, "Baked"]).to_bits());
                // The other measure is outside both totals.
                let glazed = num(&db, "Pottery", &[&k, &s, "Glazed"]);
                assert_eq!(glazed, value(s[1..].parse().unwrap(), k[1..].parse().unwrap()));
            }
        }
        // A kiln outside `Front` and off shelf s3 is as it was written.
        assert_eq!(num(&db, "Pottery", &["k40", "s1", "Baked"]), value(40, 1));
        results.push(bits);
    }
    assert_eq!(results[0], results[1]);
}

/// Totals of a small part of a cube read together share their lookups and
/// their scans (leaves under several of them are read once), and each is,
/// to the bit, the total read alone: with amounts that do not add exactly,
/// leaves counted negative, and the cells still as written or in a run.
#[test]
fn totals_read_together_are_the_totals_read_alone() {
    const LOOMS: usize = 200;
    const SHIFTS: usize = 50;
    const BOLTS: usize = 48;
    let build = |dir: &std::path::Path, checkpoint: bool| {
        let db = open(dir);
        let mut ops = Vec::new();
        flat(&mut ops, "Loom", "l", LOOMS, "All Looms");
        ops.push(add("Loom", "Net Looms", ElementType::Consolidated));
        for l in 0..LOOMS {
            ops.push(edge("Loom", "Net Looms", &format!("l{l}"), if l % 3 == 0 { -1.0 } else { 1.0 }));
        }
        for g in 0..2 {
            ops.push(add("Loom", &format!("LG{g}"), ElementType::Consolidated));
            for l in 0..20 {
                ops.push(edge("Loom", &format!("LG{g}"), &format!("l{}", g * 20 + l), if g == 1 { 0.5 } else { 1.0 }));
            }
        }
        flat(&mut ops, "Shift", "s", SHIFTS, "All Shifts");
        ops.push(add("Shift", "SG0", ElementType::Consolidated));
        for s in 0..10 {
            ops.push(edge("Shift", "SG0", &format!("s{s}"), 1.0));
        }
        measures(
            &mut ops,
            "Bolt",
            &(0..BOLTS).map(|b| format!("b{b}")).collect::<Vec<_>>().iter().map(String::as_str).collect::<Vec<_>>(),
        );
        ops.push(Op::CreateCube {
            name: "Weave".into(),
            dimensions: vec!["Loom".into(), "Shift".into(), "Bolt".into()],
        });
        db.execute(ops).unwrap();
        let model = db.model();
        let c = model.cube("Weave").unwrap();
        let mut cells = Vec::with_capacity(LOOMS * SHIFTS * BOLTS);
        for l in 0..LOOMS {
            for s in 0..SHIFTS {
                for b in 0..BOLTS {
                    if (l + s * 3 + b) % 5 == 0 {
                        continue;
                    }
                    let v = ((l * 31 + s * 17 + b * 7) % 1013) as f64 / 7.0
                        + if (l + s) % 11 == 0 { 1.0e9 / 3.0 } else { 0.0 };
                    let at = [format!("l{l}"), format!("s{s}"), format!("b{b}")];
                    cells.push(CellWrite {
                        coords: model.resolve(c, &at.each_ref().map(|n| ElementSpec::new(n.as_str()))).unwrap(),
                        value: v.into(),
                    });
                }
            }
        }
        drop(model);
        db.execute(vec![Op::WriteCells { cube: "Weave".into(), cells }]).unwrap();
        if checkpoint {
            db.checkpoint().unwrap();
        }
        db
    };
    let mut grid: Vec<[&str; 3]> = Vec::new();
    for loom in ["LG0", "LG1"] {
        for shift in ["SG0", "All Shifts", "s4"] {
            for bolt in ["b0", "b1"] {
                grid.push([loom, shift, bolt]);
            }
        }
    }
    for loom in ["All Looms", "Net Looms"] {
        grid.push([loom, "All Shifts", "b3"]);
    }
    grid.push(["LG0", "SG0", "b0"]);
    // Every bolt: no stretch of the store to scan, the leaves are looked up.
    let bolts: Vec<String> = (0..BOLTS).map(|b| format!("b{b}")).collect();
    let mut wide: Vec<[&str; 3]> = Vec::new();
    for loom in ["LG0", "LG1"] {
        for shift in ["SG0", "s4"] {
            wide.extend(bolts.iter().map(|b| [loom, shift, b.as_str()]));
        }
    }
    for checkpoint in [false, true] {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let together = build(a.path(), checkpoint);
        let alone = build(b.path(), checkpoint);
        let mut fractions = false;
        for grid in [&grid, &wide] {
            let cells: Vec<&[&str]> = grid.iter().map(|c| c.as_slice()).collect();
            let got = nums(&together, "Weave", &cells);
            for (at, got) in grid.iter().zip(got) {
                let want = num(&alone, "Weave", at);
                fractions |= want.fract() != 0.0;
                assert_eq!(got.to_bits(), want.to_bits(), "{at:?} (checkpoint: {checkpoint}): {got} and {want}");
            }
        }
        assert!(fractions);
    }
}

/// A rule that reads a total of a cube without rules at every leaf: the
/// total is the same to the bit whether its cells lie together in that
/// cube's store (they are then read by one scan) or apart (each is looked
/// for), and so is every total over the rule.
#[test]
fn a_lookup_total_read_by_a_rule_does_not_depend_on_the_lookup_cubes_order() {
    const VATS: usize = 30;
    const DYES: usize = 80;
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let mut ops = Vec::new();
    flat(&mut ops, "Vat", "v", VATS, "All Vats");
    flat(&mut ops, "Dye", "y", DYES, "All Dyes");
    ops.push(add("Dye", "Net Dyes", ElementType::Consolidated));
    for y in 0..DYES {
        ops.push(edge("Dye", "Net Dyes", &format!("y{y}"), if y % 4 == 0 { -0.5 } else { 1.0 }));
    }
    measures(&mut ops, "Batch", &["Litres", "Cost"]);
    ops.push(Op::CreateCube { name: "Along".into(), dimensions: vec!["Dye".into(), "Vat".into()] });
    ops.push(Op::CreateCube { name: "Across".into(), dimensions: vec!["Vat".into(), "Dye".into()] });
    ops.push(Op::CreateCube { name: "Dyeing".into(), dimensions: vec!["Vat".into(), "Dye".into(), "Batch".into()] });
    db.execute(ops).unwrap();
    {
        let model = db.model();
        let cell = |cube: &str, at: &[&str], v: f64| CellWrite {
            coords: model
                .resolve(model.cube(cube).unwrap(), &at.iter().map(|n| ElementSpec::new(*n)).collect::<Vec<_>>())
                .unwrap(),
            value: v.into(),
        };
        let (mut along, mut across, mut litres) = (Vec::new(), Vec::new(), Vec::new());
        for v in 0..VATS {
            for y in 0..DYES {
                let (vat, dye) = (format!("v{v}"), format!("y{y}"));
                if (v + y) % 3 == 0 {
                    let rate = ((v * 13 + y * 7) % 31 + 1) as f64 / 3.0 + if y % 17 == 0 { 1.0e8 / 7.0 } else { 0.0 };
                    along.push(cell("Along", &[&dye, &vat], rate));
                    across.push(cell("Across", &[&vat, &dye], rate));
                }
                if (v + y) % 2 == 0 {
                    litres.push(cell("Dyeing", &[&vat, &dye, "Litres"], ((v + y * 3) % 11 + 1) as f64 / 9.0));
                }
            }
        }
        drop(model);
        for (cube, cells) in [("Along", along), ("Across", across), ("Dyeing", litres)] {
            db.execute(vec![Op::WriteCells { cube: cube.into(), cells }]).unwrap();
        }
    }
    db.checkpoint().unwrap();
    let mut grid: Vec<[String; 3]> = Vec::new();
    for vat in (0..VATS).map(|v| format!("v{v}")).chain(["All Vats".to_string()]) {
        for dye in ["All Dyes", "Net Dyes", "y3"] {
            grid.push([vat.clone(), dye.to_string(), "Cost".to_string()]);
        }
    }
    let cells: Vec<Vec<&str>> = grid.iter().map(|c| c.iter().map(String::as_str).collect()).collect();
    let cells: Vec<&[&str]> = cells.iter().map(Vec::as_slice).collect();
    let mut results: Vec<Vec<u64>> = Vec::new();
    for rule in [
        "['Cost'] = N: ['Litres'] * DB('Along', 'Net Dyes', !Vat);",
        "['Cost'] = N: ['Litres'] * DB('Across', !Vat, 'Net Dyes');",
    ] {
        db.execute(vec![Op::SetRules { cube: "Dyeing".into(), rules: Some(rule.into()) }]).unwrap();
        let got = nums(&db, "Dyeing", &cells);
        assert!(got.iter().any(|v| v.fract() != 0.0));
        results.push(got.into_iter().map(f64::to_bits).collect());
    }
    assert_eq!(results[0], results[1]);
    // The total itself, read as a cell, and a leaf's cost from it.
    let total = num(&db, "Across", &["v4", "Net Dyes"]);
    assert_eq!(num(&db, "Along", &["Net Dyes", "v4"]).to_bits(), total.to_bits());
    assert_eq!(num(&db, "Dyeing", &["v4", "y2", "Cost"]), num(&db, "Dyeing", &["v4", "y2", "Litres"]) * total);
}
