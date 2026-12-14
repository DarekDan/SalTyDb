use super::*;

/// A shard's entry waits for this node's catalog for as long as it
/// takes, and is applied once the catalog is there; only the database
/// shutting down ends the wait. (A wait that gave up was a storage
/// error, which stopped the shard's group on the node for good:
/// robustness D1.)
#[test]
fn a_shard_entry_waits_for_the_catalog_for_as_long_as_it_takes() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("W", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let ahead = db.wal.last_lsn() + 1;
    std::thread::scope(|s| {
        let waiting = s.spawn(|| db.wait_catalog_to_apply(ahead));
        // (Many times what it waits between looks.)
        std::thread::sleep(Duration::from_millis(500));
        assert!(!waiting.is_finished(), "the wait gave up");
        db.execute(vec![Op::CreateDimension { name: "Late".into() }]).unwrap();
        waiting.join().unwrap().unwrap();
        let never = s.spawn(|| db.wait_catalog_to_apply(ahead + 100));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!never.is_finished());
        db.shutdown.store(true, Ordering::Release);
        assert!(never.join().unwrap().is_err());
    });
}

/// A transaction that began before the newest decision let go is not
/// aborted for want of a decision: its decision may have been let go.
#[test]
fn no_abort_for_a_transaction_older_than_the_decisions_kept() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("B", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let hour: u128 = 3_600_000_000_000;
    let id = |began: u128, n: usize| format!("B-{began:x}-{n}");
    let abort = |txid: String| db.execute(vec![Op::DecideTx { txid, commit: false, shards: Vec::new() }]);
    // While fewer decisions were made than are kept, none was let go.
    abort(id(100 * hour, 0)).unwrap();
    let decided: Vec<Op> = (1..=twophase::KEEP_DECISIONS)
        .map(|n| Op::DecideTx { txid: id(100 * hour + n as u128, n), commit: true, shards: Vec::new() })
        .collect();
    db.execute(decided).unwrap();
    assert_eq!(db.model().decisions.len(), twophase::KEEP_DECISIONS);
    // Began long before the newest let go, and soon after it: not known.
    for began in [50 * hour, 100 * hour + hour / 2] {
        let e = abort(id(began, 7)).unwrap_err().to_string();
        assert!(e.contains("whether it was committed is not known"), "{e}");
    }
    // Began well after it: a decision on it would be among those kept.
    abort(id(102 * hour, 8)).unwrap();
    assert_eq!(db.transaction_decision(&id(102 * hour, 8)), Some(false));
    // One that is kept stands, and is said as before.
    let kept = id(100 * hour + 5, 5);
    assert!(abort(kept).unwrap_err().to_string().contains("already committed"));
}

/// A decision is kept, however many others are made after it, until
/// every shard it names has acknowledged it; then it is let go as the
/// oldest, and the others in their order. (Let go after 100,000 others
/// whatever a shard still held: robustness X4.)
#[test]
fn a_decision_is_kept_until_its_shards_acknowledged_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("B", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let hour: u128 = 3_600_000_000_000;
    let id = |began: u128, n: usize| format!("B-{began:x}-{n}");
    let awaited = id(hour, 0);
    db.execute(vec![Op::DecideTx { txid: awaited.clone(), commit: true, shards: vec![2, 0] }]).unwrap();
    let decided: Vec<Op> = (1..=twophase::KEEP_DECISIONS + 1)
        .map(|n| Op::DecideTx { txid: id(hour + n as u128, n), commit: true, shards: Vec::new() })
        .collect();
    db.execute(decided).unwrap();
    // The oldest not awaited went; the awaited one stays.
    assert_eq!(db.transaction_decision(&awaited), Some(true));
    assert_eq!(db.transaction_decision(&id(hour + 1, 1)), None);
    assert_eq!(db.transaction_decision(&id(hour + 2, 2)), Some(true));
    assert_eq!((db.model().decisions.len(), db.decisions_awaiting()), (twophase::KEEP_DECISIONS + 1, 1));
    // Acknowledged by one of its shards (and by one it does not name).
    let ack = |acks: Vec<(String, u32)>| db.execute(vec![Op::AckTx { acks }]).unwrap();
    ack(vec![(awaited.clone(), 2), (awaited.clone(), 7), (id(hour + 2, 2), 0)]);
    assert_eq!(db.transaction_decision(&awaited), Some(true));
    // By the other: let go.
    ack(vec![(awaited.clone(), 0)]);
    assert_eq!(db.transaction_decision(&awaited), None);
    assert_eq!((db.model().decisions.len(), db.decisions_awaiting()), (twophase::KEEP_DECISIONS, 0));
    assert_eq!(db.transaction_decision(&id(hour + 2, 2)), Some(true));
    // Kept through a restart: what is awaited, and what was let go.
    db.execute(vec![Op::DecideTx { txid: id(2 * hour, 9), commit: true, shards: vec![1] }]).unwrap();
    db.checkpoint().unwrap();
    let dropped = db.model().decisions_dropped;
    drop(db);
    let mut c = DatabaseConfig::in_dir("B", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    assert_eq!(db.decisions_awaiting(), 1);
    assert_eq!(db.model().decisions_dropped, dropped);
    assert!(dropped > 0);
}

/// The acknowledgements a node owes for the shards it leads: of the
/// decisions awaiting a shard led here whose copy no longer holds the
/// transaction prepared.
#[test]
fn acknowledgements_are_owed_for_shards_led_that_hold_nothing_prepared() {
    let mut model = Model::default();
    twophase::decide(&mut model, "T-1-0", true, &[0, 1, 2]);
    twophase::decide(&mut model, "T-2-0", false, &[1]);
    Arc::make_mut(&mut model.prepared)
        .insert(("T-1-0".into(), 1), checkpoint::PreparedTx { shard: 1, writes: Vec::new(), since_ms: 0 });
    let due = twophase::acks_due(&model, |s| s != 2);
    assert_eq!(due, vec![("T-1-0".to_string(), 0), ("T-2-0".to_string(), 1)]);
}

/// A transaction of cell writes commits as one when the model has
/// changed since it began only in what its cells do not depend on, and
/// is staged again when a dimension of its cube has changed.
#[test]
fn cell_writes_stand_through_changes_elsewhere() {
    use crate::ops::CellWrite;
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("B", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let element = |dimension: &str, name: &str| Op::AddElement {
        dimension: dimension.into(),
        hierarchy: String::new(),
        name: name.into(),
        element_type: crate::dimension::ElementType::Numeric,
    };
    db.execute(vec![
        Op::CreateDimension { name: "Item".into() },
        element("Item", "Nails"),
        element("Item", "Screws"),
        Op::CreateDimension { name: "Figure".into() },
        element("Figure", "Units"),
        Op::CreateCube { name: "Stock".into(), dimensions: vec!["Item".into(), "Figure".into()] },
        Op::CreateDimension { name: "Elsewhere".into() },
    ])
    .unwrap();
    let write = |item: u32, units: f64| Op::WriteCells {
        cube: "Stock".into(),
        cells: vec![CellWrite { coords: vec![item, 0], value: CellValue::Number(units) }],
    };
    let units = |item: &str| db.read_cell("Stock", &[item.into(), "Units".into()]).unwrap().as_number().unwrap();
    // (Counted over every database of the process: tests beside this
    // one may add to it, so each step looks for its own change only.)
    let restaged = || transaction::RESTAGED.load(Ordering::Relaxed);

    // A dimension of no cube of the transaction changes meanwhile.
    let mut t = db.begin();
    t.execute(vec![write(0, 12.0)]).unwrap();
    db.execute(vec![element("Elsewhere", "Far")]).unwrap();
    let generation = db.model().generation;
    t.commit().unwrap();
    assert_eq!(units("Nails"), 12.0);
    // (As cell writes: the model is the one the other change left.)
    assert_eq!(db.model().generation, generation);

    // A dimension of its cube changes meanwhile: staged again.
    let before = restaged();
    let mut t = db.begin();
    t.execute(vec![write(1, 7.0)]).unwrap();
    t.execute(vec![Op::IncrementCells {
        cube: "Stock".into(),
        cells: vec![CellWrite { coords: vec![1, 0], value: CellValue::Number(0.5) }],
    }])
    .unwrap();
    db.execute(vec![element("Item", "Bolts")]).unwrap();
    t.commit().unwrap();
    assert!(restaged() > before);
    // (The write, then the increment.)
    assert_eq!((units("Nails"), units("Screws"), units("Bolts")), (12.0, 7.5, 0.0));

    // Increments alone (summed in an overlay of their own, taken out of
    // it before the gate): staged again, they are kept.
    let before = restaged();
    let mut t = db.begin();
    t.execute(vec![Op::IncrementCells {
        cube: "Stock".into(),
        cells: vec![CellWrite { coords: vec![1, 0], value: CellValue::Number(0.25) }],
    }])
    .unwrap();
    db.execute(vec![element("Item", "Washers")]).unwrap();
    t.commit().unwrap();
    assert!(restaged() > before);
    assert_eq!(units("Screws"), 7.75);

    // The cube is locked meanwhile: the write is refused, as it is
    // when it is staged again.
    let mut t = db.begin();
    t.execute(vec![write(0, 99.0)]).unwrap();
    db.execute(vec![Op::SetLock { target: crate::ops::LockTarget::Cube("Stock".into()), owner: Some("rowan".into()) }])
        .unwrap();
    assert!(t.commit().is_err());
    assert_eq!(units("Nails"), 12.0);
}

/// A transaction of a million cells (1,048,576) puts them in a file of
/// their own, not in its log record, with the threshold as it is out of
/// the box: a record is encoded whole, copied among the records to
/// write and read back whole (two million cells in one were replayed
/// holding 381 MB at most, 62 MB from a file). Read back from the file
/// after a restart. The file is written and synced before the commit
/// takes the database's gate (alone, for a view made beside the cells)
/// and the cube's commit lock.
#[test]
fn a_million_cells_are_logged_in_a_file_of_their_own() {
    use crate::ops::CellWrite;
    assert_eq!(SPILL_CELLS.load(Ordering::Relaxed), DEFAULT_SPILL_CELLS, "no test of this binary lowers it");
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("B", dir.path());
    c.storage.sync_mode = SyncMode::Always;
    let db = Database::open(c.clone()).unwrap();
    let mut ops = Vec::new();
    for (name, count) in [("R", 2048), ("C", 512)] {
        ops.push(Op::CreateDimension { name: name.into() });
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{name}{i}"),
                element_type: crate::dimension::ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
    db.execute(ops).unwrap();
    let mut t = db.begin();
    for r in 0..2048u32 {
        let cells = (0..512u32).map(|c| CellWrite { coords: vec![r, c], value: CellValue::Number(1.0) }).collect();
        t.execute(vec![Op::WriteCells { cube: "Grid".into(), cells }]).unwrap();
    }
    t.execute(vec![Op::CreateView {
        cube: "Grid".into(),
        view: crate::view::View {
            name: "Beside".into(),
            kind: crate::view::ViewKind::Native(crate::view::NativeView {
                columns: Vec::new(),
                rows: Vec::new(),
                titles: Vec::new(),
                suppress_empty_columns: false,
                suppress_empty_rows: false,
                format_string: String::new(),
                extract: crate::view::ViewExtract::default(),
            }),
        },
    }])
    .unwrap();
    let free = std::rc::Rc::new(std::cell::Cell::new(None));
    let seen = free.clone();
    transaction::SPILLED.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |db: &Database| {
            let gate = db.gate.try_write().is_some();
            let commit = db.model().cube("Grid").unwrap().commit.try_lock().is_some();
            seen.set(Some((gate, commit)));
        }))
    });
    t.commit().unwrap();
    assert_eq!(free.get(), Some((true, true)), "the gate and the cube's commit lock free while the file is written");
    let spills = || {
        fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == SPILL_EXTENSION))
            .count()
    };
    assert_eq!(spills(), 1);
    let logged: u64 =
        crate::wal::list_segments(dir.path()).unwrap().iter().map(|(_, p)| fs::metadata(p).unwrap().len()).sum();
    assert!(logged < 1 << 20, "{logged} bytes in the log");
    drop(db);
    let db = Database::open(c).unwrap();
    assert_eq!(db.model().cube("Grid").unwrap().stored_cells().0, 1 << 20);
    let model = db.model();
    assert!(model.view(model.cube("Grid").unwrap(), "Beside").is_ok());
}

/// A cell read alone through the database where it is held (an MDX
/// query's, a spreading's, a routed rule's) makes no block of places
/// for it, and reads what a read of many reads.
#[test]
fn single_cells_read_here_make_no_places() {
    use crate::mdx::CellSource;
    use crate::spread::SpreadSource;
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(DatabaseConfig::in_dir("B", dir.path())).unwrap();
    let element = |name: &str, kind| Op::AddElement {
        dimension: "Item".into(),
        hierarchy: String::new(),
        name: name.into(),
        element_type: kind,
    };
    db.execute(vec![
        Op::CreateDimension { name: "Item".into() },
        element("All", crate::dimension::ElementType::Consolidated),
        element("Nails", crate::dimension::ElementType::Numeric),
        element("Screws", crate::dimension::ElementType::Numeric),
        Op::AddEdge {
            dimension: "Item".into(),
            hierarchy: String::new(),
            parent: "All".into(),
            child: "Nails".into(),
            weight: 1.0,
        },
        Op::AddEdge {
            dimension: "Item".into(),
            hierarchy: String::new(),
            parent: "All".into(),
            child: "Screws".into(),
            weight: 1.0,
        },
        Op::CreateDimension { name: "Figure".into() },
        Op::AddElement {
            dimension: "Figure".into(),
            hierarchy: String::new(),
            name: "Units".into(),
            element_type: crate::dimension::ElementType::Numeric,
        },
        Op::CreateCube { name: "Stock".into(), dimensions: vec!["Item".into(), "Figure".into()] },
    ])
    .unwrap();
    db.write_cell("Stock", &["Nails".into(), "Units".into()], 3.0).unwrap();
    db.write_cell("Stock", &["Screws".into(), "Units".into()], 4.5).unwrap();
    let model = db.model();
    let cube = model.cube("Stock").unwrap();
    let made = || crate::places::ONES_MADE.with(|n| n.get());
    let before = made();
    let source = DatabaseSource { db: &db, model: &model };
    for (id, want) in [(0, 7.5), (1, 3.0), (2, 4.5)] {
        assert_eq!(CellSource::read_cell(&*db, &model, cube, &[id, 0]).unwrap(), CellValue::Number(want));
        assert_eq!(crate::rules::CellRouter::read(&*db, &model, cube, &[id, 0]).unwrap(), CellValue::Number(want));
        assert_eq!(source.value(cube, &[id, 0]).unwrap(), want);
        assert_eq!(model.read_many(cube, &[&[id, 0]]).unwrap(), vec![CellValue::Number(want)]);
    }
    assert_eq!(made(), before, "no places made");
    assert!(CellSource::read_cell(&*db, &model, cube, &[9, 0]).is_err(), "an element it does not have");
}

/// With `Engine.LogOldValues`, what the cells a transaction holds in
/// its overlays held is read once a cell as the record is encoded (it
/// was read at each of the three or four passes the encoding makes over
/// the cells, a lookup under the cube's lock each), numbers and texts.
#[test]
fn old_values_of_overlays_are_read_once_a_cell() {
    use crate::ops::CellWrite;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("B", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    c.engine.log_old_values = true;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (name, count, kind) in [
        ("R", 30, crate::dimension::ElementType::Numeric),
        ("C", 10, crate::dimension::ElementType::Numeric),
        ("C", 1, crate::dimension::ElementType::String),
    ] {
        if count > 1 {
            ops.push(Op::CreateDimension { name: name.into() });
        }
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{name}{i}{}", if count == 1 { "s" } else { "" }),
                element_type: kind,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
    db.execute(ops).unwrap();
    db.write_cell("Grid", &["R2".into(), "C3".into()], 7.0).unwrap();
    db.write_cell("Grid", &["R4".into(), "C0s".into()], CellValue::String("before".into())).unwrap();
    assert_eq!(db.read_cell("Grid", &["R4".into(), "C0s".into()]).unwrap(), CellValue::String("before".into()));
    let mut t = db.begin();
    for r in 0..30u32 {
        let mut cells: Vec<CellWrite> =
            (0..10u32).map(|c| CellWrite { coords: vec![r, c], value: CellValue::Number(1.0) }).collect();
        cells.push(CellWrite { coords: vec![r, 10], value: CellValue::String(format!("row {r}")) });
        t.execute(vec![Op::WriteCells { cube: "Grid".into(), cells }]).unwrap();
    }
    let before = crate::cube::STORED_NOW_READS.with(|n| n.get());
    let lsn = t.commit().unwrap();
    let reads = crate::cube::STORED_NOW_READS.with(|n| n.get()) - before;
    assert_eq!(reads, 330, "a read a cell");
    let mut olds = std::collections::HashMap::new();
    db.logged_changes(|c| {
        // (The transaction's record alone, in the catalog's log.)
        if c.shard.is_none() && c.lsn == lsn {
            olds.insert(c.tuple.join("|"), c.old_value);
        }
        true
    })
    .unwrap();
    assert_eq!(olds.len(), 330);
    assert_eq!(olds["R2|C3"], Some(CellValue::Number(7.0)));
    assert_eq!(olds["R5|C3"], Some(CellValue::Number(0.0)));
    assert_eq!(olds["R4|C0s"], Some(CellValue::String("before".into())));
    assert_eq!(olds["R5|C0s"], Some(CellValue::String(String::new())));
}

/// A view and a subset made in a transaction of cell writes (as a
/// process makes the view it then zeroes out) leave the cells held as
/// the cells written: no operation and no effect kept per cell, the
/// commit not staged again; the model with the view and the subset is
/// published with the cells, in one record that a restart replays.
/// Made while another writer changed a dimension of no cube of the
/// transaction, they are staged again on the model as it is.
#[test]
fn views_made_beside_cell_writes_keep_the_cells_held_once() {
    use crate::ops::CellWrite;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("B", dir.path());
    c.storage.sync_mode = SyncMode::Always;
    let db = Database::open(c.clone()).unwrap();
    let element = |dimension: &str, name: &str| Op::AddElement {
        dimension: dimension.into(),
        hierarchy: String::new(),
        name: name.into(),
        element_type: crate::dimension::ElementType::Numeric,
    };
    db.execute(vec![
        Op::CreateDimension { name: "Item".into() },
        element("Item", "Nails"),
        element("Item", "Screws"),
        Op::CreateDimension { name: "Figure".into() },
        element("Figure", "Units"),
        Op::CreateCube { name: "Stock".into(), dimensions: vec!["Item".into(), "Figure".into()] },
        Op::CreateDimension { name: "Elsewhere".into() },
    ])
    .unwrap();
    let view = |name: &str| crate::view::View {
        name: name.into(),
        kind: crate::view::ViewKind::Native(crate::view::NativeView {
            columns: Vec::new(),
            rows: Vec::new(),
            titles: Vec::new(),
            suppress_empty_columns: false,
            suppress_empty_rows: false,
            format_string: String::new(),
            extract: crate::view::ViewExtract::default(),
        }),
    };
    let write = |item: u32, units: f64| Op::WriteCells {
        cube: "Stock".into(),
        cells: vec![CellWrite { coords: vec![item, 0], value: CellValue::Number(units) }],
    };
    for meanwhile in [false, true] {
        let name = if meanwhile { "later" } else { "first" };
        let generation = db.model().generation;
        let mut t = db.begin();
        t.execute(vec![write(0, 3.0)]).unwrap();
        // (A subset changes its dimension: with another change meanwhile,
        // the cells are staged again. A view alone is staged again.)
        let mut made = vec![Op::CreateView { cube: "Stock".into(), view: view(name) }];
        if !meanwhile {
            made.push(Op::CreateSubset {
                dimension: "Item".into(),
                hierarchy: String::new(),
                name: name.into(),
                expression: None,
                elements: vec!["Nails".into()],
            });
        }
        t.execute(made).unwrap();
        t.execute(vec![write(1, 4.0)]).unwrap();
        // Held as the cells written, once.
        assert!(!t.keep_effects && t.effects.is_empty());
        assert!(t.ops.iter().all(|o| o.cell_writes().is_none()), "{:?}", t.ops);
        assert!(t.model().views.get(&NameKey::new("Stock")).is_some_and(|v| v.contains_key(&NameKey::new(name))));
        if meanwhile {
            db.execute(vec![element("Elsewhere", "Far")]).unwrap();
        }
        t.commit().unwrap();
        let model = db.model();
        assert_eq!(model.generation, generation + 1 + u64::from(meanwhile));
        assert!(model.view(model.cube("Stock").unwrap(), name).is_ok());
        assert_eq!(model.dimension("Item").unwrap().hierarchy("Item").unwrap().subset(name).is_some(), !meanwhile);
        if meanwhile {
            assert!(model.dimension("Elsewhere").unwrap().lookup("Elsewhere", "Far").is_ok());
        }
        let units = |item: &str| db.read_cell("Stock", &[item.into(), "Units".into()]).unwrap().as_number().unwrap();
        assert_eq!((units("Nails"), units("Screws")), (3.0, 4.0));
    }
    drop(db);
    let db = Database::open(c).unwrap();
    let model = db.model();
    for name in ["first", "later"] {
        assert!(model.view(model.cube("Stock").unwrap(), name).is_ok());
    }
    assert!(model.dimension("Item").unwrap().hierarchy("Item").unwrap().subset("first").is_some());
    assert_eq!(db.read_cell("Stock", &["Screws".into(), "Units".into()]).unwrap().as_number(), Some(4.0));
}

/// A model change committed by another writer in the moment before a
/// transaction's commit takes the gate: what the transaction's
/// addresses meant is worked out outside the gate (it stages the model
/// changes once more, and held off every writer of the database), and
/// the cells of the element the transaction added still land at it.
#[test]
fn the_addresses_of_a_commit_are_not_followed_under_the_gate() {
    use crate::ops::CellWrite;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("B", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let element = |dimension: &str, name: &str| Op::AddElement {
        dimension: dimension.into(),
        hierarchy: String::new(),
        name: name.into(),
        element_type: crate::dimension::ElementType::Numeric,
    };
    db.execute(vec![
        Op::CreateDimension { name: "Item".into() },
        element("Item", "Nails"),
        Op::CreateDimension { name: "Figure".into() },
        element("Figure", "Units"),
        Op::CreateCube { name: "Stock".into(), dimensions: vec!["Item".into(), "Figure".into()] },
    ])
    .unwrap();
    let mut t = db.begin();
    t.execute(vec![element("Item", "Bolts")]).unwrap();
    let bolts = t.model().dimension("Item").unwrap().lookup("Item", "Bolts").unwrap();
    t.execute(vec![Op::WriteCells {
        cube: "Stock".into(),
        cells: vec![CellWrite { coords: vec![bolts, 0], value: CellValue::Number(5.0) }],
    }])
    .unwrap();
    transaction::BEFORE_GATE.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |db: &Database| {
            db.execute(vec![element("Item", "Screws")]).unwrap();
        }))
    });
    transaction::STAGED_UNDER_GATE.with(|n| n.set(0));
    t.commit().unwrap();
    assert_eq!(transaction::STAGED_UNDER_GATE.with(|n| n.get()), 0);
    let units = |item: &str| db.read_cell("Stock", &[item.into(), "Units".into()]).unwrap().as_number().unwrap();
    assert_eq!((units("Bolts"), units("Screws")), (5.0, 0.0));
}

/// A database that broke down takes no more changes; it still answers.
#[test]
fn a_broken_database_takes_no_more_changes() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("B", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    db.execute(vec![Op::CreateDimension { name: "D".into() }]).unwrap();
    let e = db.break_down("cells logged could not be applied");
    assert!(e.to_string().contains("needs a restart"), "{e}");
    let refused = db.execute(vec![Op::CreateDimension { name: "E".into() }]).unwrap_err();
    assert!(refused.to_string().contains("cells logged could not be applied"), "{refused}");
    let mut t = db.begin();
    t.execute(vec![Op::CreateDimension { name: "F".into() }]).unwrap();
    assert!(t.commit().is_err());
    assert!(db.model().dimension("D").is_ok() && db.model().dimension("E").is_err());
}
