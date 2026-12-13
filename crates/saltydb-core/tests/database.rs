use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::{
    AttrValue, AttributeKind, CellValue, CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Op,
};

fn cfg(dir: &std::path::Path) -> DatabaseConfig {
    let mut c = DatabaseConfig::in_dir("Test", dir);
    c.storage.sync_mode = SyncMode::Never;
    c
}

fn add(dim: &str, name: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: dim.into(), hierarchy: String::new(), name: name.into(), element_type: t }
}

fn edge(dim: &str, p: &str, c: &str, w: f64) -> Op {
    Op::AddEdge { dimension: dim.into(), hierarchy: String::new(), parent: p.into(), child: c.into(), weight: w }
}

/// Region(North, South -> Total), Month(Jan..Dec -> Q1..Q4 -> Year),
/// Measure(Sales, Units, Comment[string]).
fn build_sales(db: &Database) {
    let mut ops = vec![
        Op::CreateDimension { name: "Region".into() },
        Op::CreateDimension { name: "Month".into() },
        Op::CreateDimension { name: "Measure".into() },
    ];
    for r in ["North", "South"] {
        ops.push(add("Region", r, ElementType::Numeric));
    }
    ops.push(add("Region", "Total", ElementType::Consolidated));
    ops.push(edge("Region", "Total", "North", 1.0));
    ops.push(edge("Region", "Total", "South", 1.0));
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    for m in months {
        ops.push(add("Month", m, ElementType::Numeric));
    }
    ops.push(add("Month", "Year", ElementType::Consolidated));
    for q in 0..4 {
        let qn = format!("Q{}", q + 1);
        ops.push(add("Month", &qn, ElementType::Consolidated));
        ops.push(edge("Month", "Year", &qn, 1.0));
        for m in &months[q * 3..q * 3 + 3] {
            ops.push(edge("Month", &qn, m, 1.0));
        }
    }
    ops.push(add("Measure", "Sales", ElementType::Numeric));
    ops.push(add("Measure", "Units", ElementType::Numeric));
    ops.push(add("Measure", "Comment", ElementType::String));
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Region".into(), "Month".into(), "Measure".into()],
    });
    db.execute(ops).unwrap();
}

fn addr(r: &str, m: &str, me: &str) -> Vec<ElementSpec> {
    vec![r.into(), m.into(), me.into()]
}

fn num(db: &Database, r: &str, m: &str, me: &str) -> f64 {
    db.read_cell("Sales", &addr(r, m, me)).unwrap().as_number().unwrap()
}

#[test]
fn leaf_and_consolidated_reads() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build_sales(&db);
    db.write_cell("Sales", &addr("North", "Jan", "Sales"), 10.0).unwrap();
    db.write_cell("Sales", &addr("South", "Jan", "Sales"), 5.0).unwrap();
    db.write_cell("Sales", &addr("North", "Apr", "Sales"), 7.0).unwrap();
    db.write_cell("Sales", &addr("North", "Jan", "Comment"), "hello").unwrap();

    assert_eq!(num(&db, "North", "Jan", "Sales"), 10.0);
    assert_eq!(num(&db, "Total", "Jan", "Sales"), 15.0);
    assert_eq!(num(&db, "North", "Q1", "Sales"), 10.0);
    assert_eq!(num(&db, "Total", "Year", "Sales"), 22.0);
    // Cached value is invalidated by a write.
    db.write_cell("Sales", &addr("South", "Dec", "Sales"), 1.0).unwrap();
    assert_eq!(num(&db, "Total", "Year", "Sales"), 23.0);
    // Names are case and space insensitive.
    assert_eq!(num(&db, "total", "YEAR", "sa les"), 23.0);
    assert_eq!(db.read_cell("Sales", &addr("North", "Jan", "Comment")).unwrap(), CellValue::String("hello".into()));
    // String cells are stored even at consolidated coordinates (the reference server behavior);
    // consolidated numeric cells reject writes.
    assert_eq!(db.read_cell("Sales", &addr("Total", "Jan", "Comment")).unwrap(), CellValue::String(String::new()));
    db.write_cell("Sales", &addr("Total", "Year", "Comment"), "all").unwrap();
    assert_eq!(db.read_cell("Sales", &addr("Total", "Year", "Comment")).unwrap().as_str(), Some("all"));
    assert!(db.write_cell("Sales", &addr("Total", "Jan", "Sales"), 1.0).is_err());
    // Numeric strings are coerced; garbage is rejected.
    db.write_cell("Sales", &addr("North", "Feb", "Units"), "42").unwrap();
    assert_eq!(num(&db, "North", "Feb", "Units"), 42.0);
    assert!(db.write_cell("Sales", &addr("North", "Feb", "Units"), "abc").is_err());
}

#[test]
fn enumerate_and_scan_paths_agree() {
    // A wide dimension forces the scan path for its top consolidation.
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "Item".into() }, Op::CreateDimension { name: "Acct".into() }];
    ops.push(add("Item", "All", ElementType::Consolidated));
    ops.push(add("Item", "Even", ElementType::Consolidated));
    for i in 0..10_000 {
        let n = format!("I{i}");
        ops.push(add("Item", &n, ElementType::Numeric));
        ops.push(edge("Item", "All", &n, 1.0));
        if i % 2 == 0 {
            ops.push(edge("Item", "Even", &n, 2.0));
        }
    }
    ops.push(add("Acct", "A", ElementType::Numeric));
    ops.push(add("Acct", "B", ElementType::Numeric));
    ops.push(add("Acct", "AB", ElementType::Consolidated));
    ops.push(edge("Acct", "AB", "A", 1.0));
    ops.push(edge("Acct", "AB", "B", -1.0));
    ops.push(Op::CreateCube { name: "C".into(), dimensions: vec!["Item".into(), "Acct".into()] });
    db.execute(ops).unwrap();

    let model = db.model();
    let cube = model.cube("C").unwrap().clone();
    let item = model.dimension("Item").unwrap().clone();
    let acct = model.dimension("Acct").unwrap().clone();
    let a = acct.lookup("Acct", "A").unwrap();
    let b = acct.lookup("Acct", "B").unwrap();
    let mut cells = Vec::new();
    let (mut all_a, mut even_ab) = (0.0, 0.0);
    for i in (0..10_000).step_by(7) {
        let id = item.lookup("Item", &format!("I{i}")).unwrap();
        let v = i as f64;
        cells.push(CellWrite { coords: vec![id, a], value: CellValue::Number(v) });
        cells.push(CellWrite { coords: vec![id, b], value: CellValue::Number(1.0) });
        all_a += v;
        if i % 2 == 0 {
            even_ab += 2.0 * (v - 1.0);
        }
    }
    db.execute(vec![Op::WriteCells { cube: "C".into(), cells }]).unwrap();
    // 10k x 1 => scan path (store has ~2.8k cells).
    assert_eq!(db.read_cell("C", &["All".into(), "A".into()]).unwrap().as_number().unwrap(), all_a);
    // 5k x 2 with weights 2 and -1.
    assert_eq!(db.read_cell("C", &["Even".into(), "AB".into()]).unwrap().as_number().unwrap(), even_ab);
    // Small consolidation => enumerate path.
    let id7 = item.lookup("Item", "I7").unwrap();
    assert_eq!(
        db.read_cell_ids(&model, &cube, &[id7, acct.lookup("Acct", "AB").unwrap()]).unwrap(),
        CellValue::Number(6.0)
    );
}

#[test]
fn recovers_from_log_and_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        build_sales(&db);
        db.write_cell("Sales", &addr("North", "Jan", "Sales"), 10.0).unwrap();
        db.write_cell("Sales", &addr("North", "Jan", "Comment"), "c1").unwrap();
        db.shutdown().unwrap();
    }
    {
        // Pure log replay.
        let db = Database::open(cfg(dir.path())).unwrap();
        assert_eq!(num(&db, "Total", "Year", "Sales"), 10.0);
        assert_eq!(db.read_cell("Sales", &addr("North", "Jan", "Comment")).unwrap().as_str(), Some("c1"));
        let lsn = db.checkpoint().unwrap();
        assert_eq!(lsn, db.last_lsn());
        // Changes after the checkpoint go to the log only.
        db.write_cell("Sales", &addr("South", "Feb", "Sales"), 3.0).unwrap();
        db.execute(vec![
            Op::AddAttribute { dimension: "Month".into(), name: "Days".into(), kind: AttributeKind::Numeric },
            Op::SetAttribute {
                dimension: "Month".into(),
                hierarchy: String::new(),
                element: "Q1".into(),
                attribute: "Days".into(),
                value: Some(AttrValue::Number(90.0)),
            },
        ])
        .unwrap();
        db.shutdown().unwrap();
    }
    {
        // Checkpoint + log tail.
        let db = Database::open(cfg(dir.path())).unwrap();
        assert_eq!(num(&db, "Total", "Year", "Sales"), 13.0);
        let model = db.model();
        let month = model.dimension("Month").unwrap();
        let q1 = month.lookup("Month", "Q1").unwrap();
        assert_eq!(month.attribute_value("Days", q1), Some(&AttrValue::Number(90.0)));
        let files: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(files.iter().filter(|f| f.to_string_lossy().starts_with("checkpoint-")).count(), 1);
    }
}

/// A checkpoint that cannot be read, or one that is gone while the files
/// and logs after it remain, stops the open: the database never opens
/// empty, and nothing overwrites what is there (robustness X1).
#[test]
fn a_lost_checkpoint_stops_the_open_instead_of_opening_empty() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        build_sales(&db);
        db.write_cell("Sales", &addr("North", "Jan", "Sales"), 10.0).unwrap();
        db.checkpoint().unwrap();
        db.write_cell("Sales", &addr("South", "Feb", "Sales"), 3.0).unwrap();
        db.shutdown().unwrap();
    }
    let checkpoint = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("checkpoint-"))
        .unwrap();
    let good = std::fs::read(&checkpoint).unwrap();
    // One byte damaged in the middle.
    let mut bad = good.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 0x5A;
    std::fs::write(&checkpoint, &bad).unwrap();
    let Err(e) = Database::open(cfg(dir.path())) else { panic!("a damaged checkpoint does not open") };
    assert!(e.to_string().contains("cannot be read"), "{e}");
    assert_eq!(std::fs::read(&checkpoint).unwrap(), bad, "the file is left as it was");
    // The checkpoint gone: the log after it and its run files are still there.
    std::fs::remove_file(&checkpoint).unwrap();
    let Err(e) = Database::open(cfg(dir.path())) else { panic!("a missing checkpoint does not open") };
    assert!(e.to_string().contains("checkpoint"), "{e}");
    // Put back: everything is there again.
    std::fs::write(&checkpoint, &good).unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    assert_eq!(num(&db, "Total", "Year", "Sales"), 13.0);
}

/// Run files written before the first checkpoint (by it, by a snapshot
/// built before it, or taken from a snapshot being installed) are listed
/// as named by no checkpoint before they are written. A database stopped
/// before the checkpoint that names them opens from its logs, without
/// them; a run file that is not listed still stops the open (the
/// checkpoint that named it is missing).
#[test]
fn run_files_no_checkpoint_named_yet_do_not_stop_the_open() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        build_sales(&db);
        db.write_cell("Sales", &addr("North", "Jan", "Sales"), 10.0).unwrap();
        db.shutdown().unwrap();
    }
    let runs = dir.path().join("runs");
    std::fs::create_dir_all(&runs).unwrap();
    std::fs::write(runs.join("run-0000000000000001.sdrun"), b"half written").unwrap();
    std::fs::write(runs.join("filter-0000000000000002.sdflt"), b"half written").unwrap();
    std::fs::write(dir.path().join("runs.unnamed"), "run-0000000000000001.sdrun\nfilter-0000000000000002.sdflt\n")
        .unwrap();
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        assert_eq!(num(&db, "Total", "Year", "Sales"), 10.0);
        db.shutdown().unwrap();
    }
    assert_eq!(std::fs::read_dir(&runs).unwrap().count(), 0, "the files listed are removed");
    assert!(!dir.path().join("runs.unnamed").exists());
    // One that is not listed.
    std::fs::write(runs.join("run-0000000000000003.sdrun"), b"named by a lost checkpoint").unwrap();
    let Err(e) = Database::open(cfg(dir.path())) else { panic!("a run file nothing lists opened") };
    assert!(e.to_string().contains("no checkpoint"), "{e}");
}

#[test]
fn torn_log_tail_loses_only_last_transaction() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        build_sales(&db);
        db.write_cell("Sales", &addr("North", "Jan", "Sales"), 1.0).unwrap();
        db.write_cell("Sales", &addr("North", "Feb", "Sales"), 2.0).unwrap();
        db.shutdown().unwrap();
    }
    // Cell writes go to the shard log of the cube (catalog holds the model).
    let mut segs: Vec<_> = std::fs::read_dir(dir.path().join("shards").join("0"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "sdtl") && std::fs::metadata(p).unwrap().len() > 12)
        .collect();
    segs.sort();
    let last = segs.last().unwrap();
    let len = std::fs::metadata(last).unwrap().len();
    std::fs::OpenOptions::new().write(true).open(last).unwrap().set_len(len - 2).unwrap();

    let db = Database::open(cfg(dir.path())).unwrap();
    assert_eq!(num(&db, "North", "Jan", "Sales"), 1.0);
    assert_eq!(num(&db, "North", "Feb", "Sales"), 0.0);
    db.write_cell("Sales", &addr("North", "Mar", "Sales"), 3.0).unwrap();
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    assert_eq!(num(&db, "North", "Q1", "Sales"), 4.0);
}

#[test]
fn failed_transaction_is_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build_sales(&db);
    let before = db.last_lsn();
    let err = db.execute(vec![
        add("Region", "West", ElementType::Numeric),
        add("Region", "North", ElementType::Numeric), // duplicate -> whole txn fails
    ]);
    assert!(err.is_err());
    assert_eq!(db.last_lsn(), before);
    assert!(db.model().dimension("Region").unwrap().lookup("Region", "West").is_err());
}

#[test]
fn deleting_element_purges_cells() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build_sales(&db);
    db.write_cell("Sales", &addr("North", "Jan", "Sales"), 10.0).unwrap();
    db.write_cell("Sales", &addr("South", "Jan", "Sales"), 5.0).unwrap();
    db.execute(vec![Op::DeleteElement { dimension: "Region".into(), hierarchy: String::new(), name: "South".into() }])
        .unwrap();
    assert_eq!(num(&db, "Total", "Jan", "Sales"), 10.0);
    assert_eq!(db.model().cube("Sales").unwrap().stored_cells(), (1, 0));
    db.execute(vec![add("Region", "South", ElementType::Numeric)]).unwrap();
    assert_eq!(num(&db, "South", "Jan", "Sales"), 0.0);
    assert!(db.execute(vec![Op::DeleteDimension { name: "Region".into() }]).is_err());
}

#[test]
fn multiple_databases_are_isolated() {
    let root = tempfile::tempdir().unwrap();
    let a = Database::open(cfg(&root.path().join("a"))).unwrap();
    let b = Database::open(cfg(&root.path().join("b"))).unwrap();
    build_sales(&a);
    assert!(b.model().cube("Sales").is_err());
    build_sales(&b);
    a.write_cell("Sales", &addr("North", "Jan", "Sales"), 1.0).unwrap();
    b.write_cell("Sales", &addr("North", "Jan", "Sales"), 2.0).unwrap();
    assert_eq!(num(&a, "Total", "Year", "Sales"), 1.0);
    assert_eq!(num(&b, "Total", "Year", "Sales"), 2.0);
}

#[test]
fn concurrent_writers_and_readers() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build_sales(&db);
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun"];
    let threads: Vec<_> = (0..6)
        .map(|t| {
            let db = Arc::clone(&db);
            let m = months[t];
            std::thread::spawn(move || {
                for i in 1..=200 {
                    db.write_cell("Sales", &addr("North", m, "Units"), i as f64).unwrap();
                    let _ = db.read_cell("Sales", &addr("Total", "Year", "Units")).unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(num(&db, "Total", "Year", "Units"), 1200.0);
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    assert_eq!(num(&db, "Total", "Year", "Units"), 1200.0);
}

#[test]
fn attribute_control_cube() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        build_sales(&db);
        db.execute(vec![
            Op::AddAttribute { dimension: "Month".into(), name: "Days".into(), kind: AttributeKind::Numeric },
            Op::AddAttribute { dimension: "Month".into(), name: "Long".into(), kind: AttributeKind::Alias },
        ])
        .unwrap();
        let model = db.model();
        assert!(model.cube("}ElementAttributes_Month").is_ok());
        assert_eq!(model.dimension("}ElementAttributes_Month").unwrap().default_hierarchy().unwrap().len(), 2);
        // Writing the control cube sets attributes, including on consolidations.
        db.write_cell("}ElementAttributes_Month", &["Q1".into(), "Days".into()], 90.0).unwrap();
        db.write_cell("}ElementAttributes_Month", &["Jan".into(), "Long".into()], "January").unwrap();
        assert_eq!(
            db.read_cell("}ElementAttributes_Month", &["Q1".into(), "Days".into()]).unwrap(),
            CellValue::Number(90.0)
        );
        assert_eq!(
            db.model().dimension("Month").unwrap().lookup("Month", "January").unwrap(),
            db.model().dimension("Month").unwrap().lookup("Month", "Jan").unwrap()
        );
        assert!(db.write_cell("}ElementAttributes_Month", &["Q1".into(), "Days".into()], "lots").is_err());
        // The control cube does not block deleting the dimension's cube use checks.
        assert!(db.execute(vec![Op::DeleteCube { name: "}ElementAttributes_Month".into() }]).is_err());
        db.checkpoint().unwrap();
        db.write_cell("}ElementAttributes_Month", &["Q2".into(), "Days".into()], 91.0).unwrap();
    }
    let db = Database::open(cfg(dir.path())).unwrap();
    assert_eq!(
        db.read_cell("}ElementAttributes_Month", &["Q1".into(), "Days".into()]).unwrap(),
        CellValue::Number(90.0)
    );
    assert_eq!(
        db.read_cell("}ElementAttributes_Month", &["Q2".into(), "Days".into()]).unwrap(),
        CellValue::Number(91.0)
    );
    db.execute(vec![Op::DeleteCube { name: "Sales".into() }, Op::DeleteDimension { name: "Month".into() }]).unwrap();
    assert!(db.model().cube("}ElementAttributes_Month").is_err());
    assert!(db.model().dimension("}ElementAttributes_Month").is_err());
}

#[test]
fn transaction_reads_own_writes_and_is_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let before = db.last_lsn();
    {
        let mut txn = db.begin();
        txn.execute(vec![Op::CreateDimension { name: "T".into() }]).unwrap();
        // Later steps see earlier ones.
        assert!(txn.model().dimension("T").is_ok());
        txn.execute(vec![add("T", "a", ElementType::Numeric)]).unwrap();
        // A failing step is rejected without poisoning the transaction.
        assert!(txn.execute(vec![add("T", "b", ElementType::Numeric), add("T", "a", ElementType::Numeric)]).is_err());
        assert!(txn.model().dimension("T").unwrap().lookup("T", "b").is_err());
        // Dropped without commit: nothing happened.
    }
    assert!(db.model().dimension("T").is_err());
    assert_eq!(db.last_lsn(), before);

    let mut txn = db.begin();
    txn.execute(vec![Op::CreateDimension { name: "T".into() }]).unwrap();
    txn.execute(vec![add("T", "a", ElementType::Numeric)]).unwrap();
    let lsn = txn.commit().unwrap();
    assert_eq!(lsn, before + 1, "one log record per transaction");
    assert!(db.model().dimension("T").unwrap().lookup("T", "a").is_ok());
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    assert!(db.model().dimension("T").unwrap().lookup("T", "a").is_ok());
}

#[test]
fn transaction_cell_writes_are_private_until_commit() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build_sales(&db);
    db.write_cell("Sales", &addr("North", "Jan", "Sales"), 10.0).unwrap();
    let ids = |m: &saltydb_core::Model, r: &str, mo: &str| {
        let c = m.cube("Sales").unwrap();
        (c.clone(), m.resolve(c, &addr(r, mo, "Sales")).unwrap())
    };
    let write = |r: &str, v: f64| {
        let m = db.model();
        let (_, coords) = ids(&m, r, "Feb");
        Op::WriteCells { cube: "Sales".into(), cells: vec![CellWrite { coords, value: CellValue::Number(v) }] }
    };
    {
        let mut txn = db.begin();
        txn.execute(vec![write("South", 5.0)]).unwrap();
        let m = txn.model();
        // The transaction reads its own leaf write and consolidations over it.
        let (c, coords) = ids(&m, "South", "Feb");
        assert_eq!(m.read_cell(&c, &coords).unwrap(), CellValue::Number(5.0));
        let (c, coords) = ids(&m, "Total", "Year");
        assert_eq!(m.read_cell(&c, &coords).unwrap(), CellValue::Number(15.0));
        // Several consolidations read at once (kept as a slice) follow the
        // transaction's later writes too.
        let many = |m: &saltydb_core::Model| {
            let (c, year) = ids(m, "Total", "Year");
            let (_, feb) = ids(m, "Total", "Feb");
            m.read_many(&c, &[&year[..], &feb[..]]).unwrap()
        };
        assert_eq!(many(&m), vec![CellValue::Number(15.0), CellValue::Number(5.0)]);
        txn.execute(vec![write("South", 7.0)]).unwrap();
        let m = txn.model();
        assert_eq!(m.read_cell(&c, &coords).unwrap(), CellValue::Number(17.0));
        assert_eq!(many(&m), vec![CellValue::Number(17.0), CellValue::Number(7.0)]);
        // Others do not see it.
        assert_eq!(db.read_cell("Sales", &addr("Total", "Year", "Sales")).unwrap(), CellValue::Number(10.0));
    }
    // Dropped: rolled back.
    assert_eq!(db.read_cell("Sales", &addr("South", "Feb", "Sales")).unwrap(), CellValue::Number(0.0));
    let mut txn = db.begin();
    txn.execute(vec![write("South", 3.0)]).unwrap();
    txn.commit().unwrap();
    assert_eq!(db.read_cell("Sales", &addr("Total", "Year", "Sales")).unwrap(), CellValue::Number(13.0));
}

#[test]
fn dimension_without_hierarchies() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    db.execute(vec![Op::CreateEmptyDimension { name: "E".into() }]).unwrap();
    let model = db.model();
    let e = model.dimension("E").unwrap();
    assert!(e.default_hierarchy().is_none());
    assert_eq!(e.hierarchies().count(), 0);
    assert!(db.execute(vec![add("E", "x", ElementType::Numeric)]).is_err());
    // An alternate first, then the default hierarchy, which goes first.
    db.execute(vec![Op::CreateHierarchy { dimension: "E".into(), name: "Alt".into() }]).unwrap();
    db.execute(vec![Op::CreateHierarchy { dimension: "E".into(), name: "E".into() }]).unwrap();
    let model = db.model();
    let names: Vec<_> = model.dimension("E").unwrap().hierarchies().map(|h| h.name().to_string()).collect();
    assert_eq!(names, ["E", "Alt", "Leaves"]);
    db.execute(vec![add("E", "x", ElementType::Numeric)]).unwrap();
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    assert!(db.model().dimension("E").unwrap().lookup("E", "x").is_ok());
}

#[test]
fn transactions_lock_only_the_cubes_they_write() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let mut c = cfg(dir.path());
    c.engine.lock_wait_seconds = 1;
    let db = Database::open(c).unwrap();
    build_sales(&db);
    db.execute(vec![Op::CreateCube { name: "Other".into(), dimensions: vec!["Region".into(), "Measure".into()] }])
        .unwrap();
    let write = |cube: &str, addr: &[ElementSpec], v: f64| {
        let m = db.model();
        let c = m.cube(cube).unwrap();
        let coords = m.resolve(c, addr).unwrap();
        Op::WriteCells { cube: cube.into(), cells: vec![CellWrite { coords, value: CellValue::Number(v) }] }
    };
    let mut txn = db.begin();
    txn.execute(vec![write("Sales", &addr("North", "Jan", "Sales"), 5.0)]).unwrap();
    std::thread::scope(|s| {
        // Writers of other cubes and model changes do not wait (one that
        // waited for the owned cube would time out: an error, not a time).
        db.execute(vec![write("Other", &["North".into(), "Units".into()], 2.0)]).unwrap();
        db.execute(vec![Op::CreateDimension { name: "Extra".into() }]).unwrap();
        // A writer of the owned cube times out.
        let err = db.execute(vec![write("Sales", &addr("South", "Jan", "Sales"), 1.0)]).unwrap_err();
        assert!(matches!(err, saltydb_core::Error::LockTimeout(_)), "{err}");
        // ... or proceeds once the transaction commits.
        let waiting = s.spawn(|| db.execute(vec![write("Sales", &addr("South", "Feb", "Sales"), 3.0)]));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!waiting.is_finished(), "the writer waits for the transaction");
        // Commit re-applies the transaction on top of the new dimension.
        txn.commit().unwrap();
        waiting.join().unwrap().unwrap();
    });
    let m = db.model();
    assert!(m.dimension("Extra").is_ok());
    assert_eq!(db.read_cell("Sales", &addr("North", "Jan", "Sales")).unwrap(), CellValue::Number(5.0));
    assert_eq!(db.read_cell("Sales", &addr("South", "Feb", "Sales")).unwrap(), CellValue::Number(3.0));
    assert_eq!(db.read_cell("Other", &["North".into(), "Units".into()]).unwrap(), CellValue::Number(2.0));
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    assert_eq!(db.read_cell("Sales", &addr("North", "Jan", "Sales")).unwrap(), CellValue::Number(5.0));
    assert!(db.model().dimension("Extra").is_ok());
}

/// A snapshot reads the cubes as they were when it was taken: later writes,
/// deleted elements' cells and rule inputs do not show, and writers do not
/// wait for it.
#[test]
fn snapshots_read_one_version() {
    snapshots_body();
}

/// The same with snapshots that copy the stores (large cubes).
#[test]
fn snapshots_by_copy() {
    saltydb_core::cube::set_copy_snapshot_cells(0);
    snapshots_body();
}

/// The same with readers given copies of their own at every write (what a
/// reader of a small cube gets once its writers have replaced many values).
#[test]
fn snapshots_by_frozen_copies() {
    saltydb_core::cube::set_prior_freeze_cells(1);
    snapshots_body();
}

/// A reader of a small cube that runs while 400,000 cells are written
/// reads its version throughout; what is kept for it stays under the
/// limit (a copy of its own, not a value per cell written: memory audit
/// 14), and all of it goes when the reader ends.
#[test]
fn a_reader_beside_a_large_write_holds_a_bounded_amount() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "R".into() }, Op::CreateDimension { name: "C".into() }];
    for i in 0..700 {
        ops.push(add("R", &format!("r{i}"), ElementType::Numeric));
        ops.push(add("C", &format!("c{i}"), ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["R".into(), "C".into()] });
    db.execute(ops).unwrap();
    db.write_cell("Big", &["r0".into(), "c0".into()], 5.0).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap().clone();
    let id = |dim: usize, name: String| -> u32 {
        let at: Vec<ElementSpec> =
            if dim == 0 { vec![name.as_str().into(), "c0".into()] } else { vec!["r0".into(), name.as_str().into()] };
        model.resolve(&cube, &at).unwrap()[dim]
    };
    let rows: Vec<u32> = (0..700).map(|i| id(0, format!("r{i}"))).collect();
    let cols: Vec<u32> = (0..700).map(|i| id(1, format!("c{i}"))).collect();
    let snapshot = saltydb_core::cube::Snapshot::take(std::slice::from_ref(&cube));
    std::thread::scope(|s| {
        s.spawn(|| {
            let cells: Vec<CellWrite> = (0..400_000usize)
                .map(|k| CellWrite {
                    coords: vec![rows[k % 700], cols[k / 700]],
                    value: CellValue::Number(1.0 + k as f64),
                })
                .collect();
            for part in cells.chunks(10_000) {
                db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: part.to_vec() }]).unwrap();
            }
        });
    });
    let (kept, copies) = cube.kept_for_readers();
    assert!(kept < (4 << 16) + 10_000 && copies <= 1, "{kept} values kept, {copies} copies");
    // The reader's version: the cell written before, none of the new ones.
    assert_eq!(model.read_cell(&cube, &[rows[0], cols[0]]).unwrap(), CellValue::Number(5.0));
    assert_eq!(model.read_cell(&cube, &[rows[699], cols[500]]).unwrap(), CellValue::Number(0.0));
    drop(snapshot);
    assert_eq!(cube.kept_for_readers(), (0, 0));
    assert_eq!(model.read_cell(&cube, &[rows[0], cols[0]]).unwrap(), CellValue::Number(1.0));
    assert_eq!(model.read_cell(&cube, &[rows[699], cols[500]]).unwrap(), CellValue::Number(350_700.0));
}

fn snapshots_body() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build_sales(&db);
    db.execute(vec![
        Op::CreateDimension { name: "K".into() },
        add("K", "k", ElementType::Numeric),
        Op::CreateDimension { name: "V".into() },
        add("V", "v", ElementType::Numeric),
        Op::CreateCube { name: "Rate".into(), dimensions: vec!["K".into(), "V".into()] },
        Op::SetRules { cube: "Sales".into(), rules: Some("['Units'] = N: ['Sales'] * DB('Rate', 'k', 'v');\n".into()) },
    ])
    .unwrap();
    db.write_cell("Rate", &["k".into(), "v".into()], 2.0).unwrap();
    db.write_cell("Sales", &addr("North", "Jan", "Sales"), 10.0).unwrap();
    db.write_cell("Sales", &addr("South", "Feb", "Sales"), 5.0).unwrap();
    db.write_cell("Sales", &addr("North", "Mar", "Comment"), "old").unwrap();
    let before = |db: &Database| {
        (
            num(db, "North", "Jan", "Sales"),
            num(db, "Total", "Year", "Sales"),
            num(db, "Total", "Year", "Units"),
            db.read_cell("Sales", &addr("North", "Mar", "Comment")).unwrap(),
        )
    };
    let expected = (10.0, 15.0, 30.0, CellValue::String("old".into()));
    assert_eq!(before(&db), expected);
    let model = db.model();
    let cubes = vec![model.cube("Rate").unwrap().clone(), model.cube("Sales").unwrap().clone()];
    let snapshot = saltydb_core::cube::Snapshot::take(&cubes);
    // Writers carry on (from another thread, as a real writer would).
    std::thread::scope(|s| {
        s.spawn(|| {
            db.write_cell("Sales", &addr("North", "Jan", "Sales"), 100.0).unwrap();
            db.write_cell("Sales", &addr("North", "Apr", "Sales"), 7.0).unwrap();
            db.write_cell("Sales", &addr("South", "Feb", "Sales"), 0.0).unwrap();
            db.write_cell("Sales", &addr("North", "Mar", "Comment"), "new").unwrap();
            db.write_cell("Rate", &["k".into(), "v".into()], 3.0).unwrap();
        });
    });
    assert_eq!(before(&db), expected);
    drop(snapshot);
    assert_eq!(before(&db), (100.0, 107.0, 321.0, CellValue::String("new".into())));
    // Deleted elements: their cells stay visible to a snapshot taken before.
    let model = db.model();
    let snapshot = saltydb_core::cube::Snapshot::take(&[model.cube("Sales").unwrap().clone()]);
    std::thread::scope(|s| {
        s.spawn(|| {
            db.execute(vec![Op::DeleteElement {
                dimension: "Month".into(),
                hierarchy: String::new(),
                name: "Apr".into(),
            }])
            .unwrap()
        });
    });
    let c = model.cube("Sales").unwrap();
    let year = model.resolve(c, &addr("Total", "Year", "Sales")).unwrap();
    assert_eq!(model.read_cell(c, &year).unwrap(), CellValue::Number(107.0));
    drop(snapshot);
    assert_eq!(num(&db, "Total", "Year", "Sales"), 100.0);
}

/// A transaction's writes overlay the shared cube: removing a stored cell
/// and deleting an element show inside the transaction only, scans
/// (consolidations) include them, and the shared cube changes at commit.
#[test]
fn transaction_overlay_removals() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build_sales(&db);
    for (r, m, v) in [("North", "Jan", 10.0), ("South", "Jan", 4.0), ("North", "Apr", 2.0)] {
        db.write_cell("Sales", &addr(r, m, "Sales"), v).unwrap();
    }
    db.write_cell("Sales", &addr("North", "Apr", "Comment"), "x").unwrap();
    let base = db.model();
    let coords = |r: &str, m: &str, me: &str| base.resolve(base.cube("Sales").unwrap(), &addr(r, m, me)).unwrap();
    let mut txn = db.begin();
    txn.execute(vec![Op::WriteCells {
        cube: "Sales".into(),
        cells: vec![CellWrite { coords: coords("North", "Jan", "Sales"), value: CellValue::Number(0.0) }],
    }])
    .unwrap();
    let total = |m: &saltydb_core::Model| {
        let c = m.cube("Sales").unwrap();
        m.read_cell(c, &m.resolve(c, &addr("Total", "Year", "Sales")).unwrap()).unwrap()
    };
    assert_eq!(total(&txn.model()), CellValue::Number(6.0));
    txn.execute(vec![Op::DeleteElement { dimension: "Month".into(), hierarchy: String::new(), name: "Apr".into() }])
        .unwrap();
    assert_eq!(total(&txn.model()), CellValue::Number(4.0));
    // The shared cube is untouched until commit.
    assert_eq!(num(&db, "Total", "Year", "Sales"), 16.0);
    txn.commit().unwrap();
    assert_eq!(num(&db, "Total", "Year", "Sales"), 4.0);
}

#[test]
fn increments_add_to_the_value_at_commit() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build_sales(&db);
    db.write_cell("Sales", &addr("North", "Jan", "Sales"), 10.0).unwrap();
    let cell = |m: &saltydb_core::Model| {
        let c = m.cube("Sales").unwrap();
        (c.clone(), m.resolve(c, &addr("North", "Jan", "Sales")).unwrap())
    };
    let mut txn = db.begin();
    let coords = cell(&txn.model()).1;
    txn.execute(vec![Op::IncrementCells {
        cube: "Sales".into(),
        cells: vec![CellWrite { coords, value: CellValue::Number(5.0) }],
    }])
    .unwrap();
    // The transaction reads its increment over what it saw.
    let m = txn.model();
    let (c, coords) = cell(&m);
    assert_eq!(m.read_cell(&c, &coords).unwrap(), CellValue::Number(15.0));
    // Another writer changes the cell meanwhile (an increment takes no lock).
    db.write_cell("Sales", &addr("North", "Jan", "Sales"), 12.0).unwrap();
    txn.commit().unwrap();
    let m = db.model();
    let (c, coords) = cell(&m);
    assert_eq!(m.read_cell(&c, &coords).unwrap(), CellValue::Number(17.0), "added to the value at commit");
    // Reopened: the log replays the increment the same way.
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    let m = db.model();
    let (c, coords) = cell(&m);
    assert_eq!(m.read_cell(&c, &coords).unwrap(), CellValue::Number(17.0));
}

/// A cube large enough to have sorted runs is checkpointed as run frames
/// (its runs copied as packed) and comes back the same, with later writes
/// and removals over the runs.
#[test]
fn checkpoint_keeps_runs_packed() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..600).map(|i| format!("e{i}")).collect();
    for d in ["A", "B"] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, "All", ElementType::Consolidated));
        for n in &names {
            ops.push(add(d, n, ElementType::Numeric));
            ops.push(edge(d, "All", n, 1.0));
        }
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into()] });
    db.execute(ops).unwrap();
    let m = db.model();
    let c = m.cube("Big").unwrap().clone();
    let ids: Vec<u32> = names.iter().map(|n| m.resolve(&c, &[n.as_str().into(), "e0".into()]).unwrap()[0]).collect();
    let mut seed = 11u64;
    let mut next = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 11) as usize
    };
    let mut total = 0.0;
    let mut written = std::collections::HashMap::new();
    for _ in 0..3 {
        let cells: Vec<CellWrite> = (0..50_000)
            .map(|_| {
                let (a, b, v) = (ids[next() % 600], ids[next() % 600], (next() % 100 + 1) as f64);
                written.insert((a, b), v);
                CellWrite { coords: vec![a, b], value: CellValue::Number(v) }
            })
            .collect();
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
    }
    // Overwrites and removals after the runs formed.
    let cells: Vec<CellWrite> = written
        .keys()
        .take(3000)
        .enumerate()
        .map(|(i, &(a, b))| CellWrite {
            coords: vec![a, b],
            value: CellValue::Number(if i % 2 == 0 { 0.0 } else { 7.0 }),
        })
        .collect();
    for w in &cells {
        let v = w.value.as_number().unwrap();
        if v == 0.0 {
            written.remove(&(w.coords[0], w.coords[1]));
        } else {
            written.insert((w.coords[0], w.coords[1]), v);
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
    for v in written.values() {
        total += v;
    }
    let all = m.resolve(&c, &["All".into(), "All".into()]).unwrap();
    assert_eq!(m.read_cell(&c, &all).unwrap(), CellValue::Number(total));
    let (bytes_before, runs_before) = c.storage();
    assert!(!runs_before.is_empty(), "the cube should have sorted runs");
    db.checkpoint().unwrap();
    drop(m);
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    let m = db.model();
    let c = m.cube("Big").unwrap().clone();
    assert_eq!(c.stored_cells().0, written.len());
    assert_eq!(m.read_cell(&c, &all).unwrap(), CellValue::Number(total));
    for (&(a, b), v) in written.iter().take(5000) {
        assert_eq!(m.read_cell(&c, &[a, b]).unwrap(), CellValue::Number(*v));
    }
    let (bytes_after, runs_after) = c.storage();
    assert!(
        runs_after.len() <= runs_before.len() + 1,
        "runs come back as they were, plus at most one for the recent cells: {runs_before:?} -> {runs_after:?}"
    );
    assert!(bytes_after <= bytes_before * 2, "{bytes_after} vs {bytes_before}");
    // A second checkpoint from the loaded runs reads back too.
    db.checkpoint().unwrap();
    drop(m);
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    let m = db.model();
    let c = m.cube("Big").unwrap().clone();
    assert_eq!(m.read_cell(&c, &all).unwrap(), CellValue::Number(total));
}

/// The names and write times of a data directory's run files.
fn run_files(dir: &std::path::Path) -> std::collections::BTreeMap<String, std::time::SystemTime> {
    std::fs::read_dir(dir.join("runs"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.metadata().unwrap().modified().unwrap()))
        .collect()
}

/// A run file damaged on disk: the database opens (the file's sections are
/// checked after it has), and once the damage is found it takes no change
/// and writes no checkpoint, which would have carried the damaged cells
/// into new files with checksums that match.
#[test]
fn a_damaged_run_file_stops_the_database() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        let mut ops = Vec::new();
        let names: Vec<String> = (0..600).map(|i| format!("e{i}")).collect();
        for d in ["A", "B"] {
            ops.push(Op::CreateDimension { name: d.into() });
            for n in &names {
                ops.push(add(d, n, ElementType::Numeric));
            }
        }
        ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into()] });
        db.execute(ops).unwrap();
        let cells: Vec<CellWrite> = (0..300u32)
            .flat_map(|a| (0..600u32).map(move |b| (a, b)))
            .map(|(a, b)| CellWrite { coords: vec![a, b], value: CellValue::Number(f64::from(a * 7 + b)) })
            .collect();
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
        db.checkpoint().unwrap();
        assert!(db.damage().is_none());
    }
    let run = run_files(dir.path()).into_keys().find(|k| k.starts_with("run-")).expect("a run file");
    let path = dir.path().join("runs").join(run);
    let mut bytes = std::fs::read(&path).unwrap();
    // (In its last section, far from the header, which is checked at once.)
    let at = bytes.len() - 64;
    bytes[at] ^= 0x55;
    std::fs::write(&path, bytes).unwrap();

    let db = Database::open(cfg(dir.path())).unwrap();
    let found = (0..200).find_map(|_| {
        std::thread::sleep(std::time::Duration::from_millis(25));
        db.damage()
    });
    let reason = found.expect("the damage is found in the background");
    assert!(reason.contains("is damaged") && reason.contains("run-"), "{reason}");
    let write = Op::WriteCells {
        cube: "Big".into(),
        cells: vec![CellWrite { coords: vec![0, 0], value: CellValue::Number(1.0) }],
    };
    let refused = db.execute(vec![write]).unwrap_err().to_string();
    assert!(refused.contains("is damaged"), "{refused}");
    let refused = db.checkpoint().unwrap_err().to_string();
    assert!(refused.contains("no checkpoint is written"), "{refused}");
}

/// A checkpoint writes each sorted run to a file of its own once: later
/// checkpoints refer to the files of the runs still held, write only the
/// new runs and remove the files of runs merged away. The store's key
/// filter goes to a file of its own too, written again only once a key was
/// added.
#[test]
fn checkpoints_write_each_run_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..600).map(|i| format!("e{i}")).collect();
    for d in ["A", "B"] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, "All", ElementType::Consolidated));
        for n in &names {
            ops.push(add(d, n, ElementType::Numeric));
            ops.push(edge(d, "All", n, 1.0));
        }
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into()] });
    db.execute(ops).unwrap();
    let m = db.model();
    let c = m.cube("Big").unwrap().clone();
    let ids: Vec<u32> = names.iter().map(|n| m.resolve(&c, &[n.as_str().into(), "e0".into()]).unwrap()[0]).collect();
    let all = m.resolve(&c, &["All".into(), "All".into()]).unwrap();
    let mut written = std::collections::HashMap::new();
    // Every cell of rows `rows`: 600 cells a row.
    let mut write = |db: &Database, rows: std::ops::Range<usize>, v: f64| {
        let cells: Vec<CellWrite> = rows
            .flat_map(|a| (0..600).map(move |b| (a, b)))
            .map(|(a, b)| {
                if v == 0.0 {
                    written.remove(&(a, b));
                } else {
                    written.insert((a, b), v);
                }
                CellWrite { coords: vec![ids[a], ids[b]], value: CellValue::Number(v) }
            })
            .collect();
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
        (written.values().sum::<f64>(), written.len())
    };
    let (total, _) = write(&db, 0..300, 2.0);
    assert!(!c.storage().1.is_empty(), "the cube should have sorted runs");
    db.checkpoint().unwrap();
    let first = run_files(dir.path());
    assert!(first.keys().any(|k| k.starts_with("run-")), "runs go to run files");
    assert_eq!(
        first.keys().filter(|k| k.starts_with("filter-")).count(),
        1,
        "the key filter goes to a file: {first:?}"
    );

    // Cells overwritten, no key added: the next checkpoint refers to the
    // same files, the key filter's included.
    let (total1, _) = write(&db, 0..1, 4.0);
    std::fs::write(dir.path().join("runs").join("run-00000000000000ff.sdrun"), b"left over").unwrap();
    db.checkpoint().unwrap();
    assert_eq!(run_files(dir.path()), first, "nothing is written again; stray files go");

    // A few cells more (no new run): the run files stay as they are, the
    // key filter (new keys) is written anew and the old file goes.
    let (total2, _) = write(&db, 300..301, 5.0);
    assert!(total2 > total1 && total1 > total);
    db.checkpoint().unwrap();
    let after = run_files(dir.path());
    let runs_only = |m: &std::collections::BTreeMap<String, std::time::SystemTime>| {
        m.iter().filter(|(k, _)| k.starts_with("run-")).map(|(k, t)| (k.clone(), *t)).collect::<Vec<_>>()
    };
    assert_eq!(runs_only(&after), runs_only(&first), "held runs are not written again");
    let filters: Vec<&String> = after.keys().filter(|k| k.starts_with("filter-")).collect();
    assert_eq!(filters.len(), 1, "{after:?}");
    assert!(!first.contains_key(filters[0]), "the filter with new keys gets a new file");
    let first = after;

    // Reopened: the same cells, removals over the runs included.
    drop(m);
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    let m = db.model();
    let c = m.cube("Big").unwrap().clone();
    assert_eq!(m.read_cell(&c, &all).unwrap(), CellValue::Number(total2));
    // The runs are mapped from their files, not read onto the heap (the
    // cells written after them make a run of their own).
    let runs = c.storage().1.len();
    assert!(c.mapped_runs() >= 1 && c.mapped_runs() >= runs - 1, "{} of {runs} runs mapped", c.mapped_runs());
    let (total3, count3) = write(&db, 0..2, 0.0);
    db.checkpoint().unwrap();
    let second = run_files(dir.path());
    for (name, time) in &first {
        if let Some(t) = second.get(name) {
            assert_eq!(t, time, "{name} was written again");
        }
    }
    drop(m);
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    let m = db.model();
    let c = m.cube("Big").unwrap().clone();
    assert_eq!(c.stored_cells().0, count3);
    assert_eq!(m.read_cell(&c, &all).unwrap(), CellValue::Number(total3));

    // Enough new cells for new runs and merges: the checkpoint's files are
    // exactly the runs the store holds, and they read back.
    let (total4, count4) = write(&db, 300..600, 3.0);
    db.checkpoint().unwrap();
    let third = run_files(dir.path());
    assert!(third.keys().any(|k| !second.contains_key(k)), "new runs get new files");
    // (A merge in the background may finish between a checkpoint and the
    // look at the store: the checkpoint after the next write matches it.)
    let mut files = third;
    for _ in 0..20 {
        if files.len() <= c.storage().1.len() + 2 {
            break;
        }
        write(&db, 300..301, 3.0);
        db.checkpoint().unwrap();
        files = run_files(dir.path());
    }
    assert!(files.len() <= c.storage().1.len() + 2, "{files:?} for runs {:?}", c.storage().1);
    drop(m);
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    let m = db.model();
    let c = m.cube("Big").unwrap().clone();
    assert_eq!(c.stored_cells().0, count4);
    assert_eq!(m.read_cell(&c, &all).unwrap(), CellValue::Number(total4));
    assert_eq!(m.read_cell(&c, &[ids[0], ids[0]]).unwrap(), CellValue::Number(0.0));
    assert_eq!(m.read_cell(&c, &[ids[300], ids[7]]).unwrap(), CellValue::Number(3.0));
}

/// A string cell holds at most 65,535 bytes: a longer string is refused
/// (and what the cell held stays), alone or among other cells of a write.
#[test]
fn string_cells_have_a_longest_length() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build_sales(&db);
    let at = addr("North", "Jan", "Comment");
    let longest = "x".repeat(saltydb_core::value::MAX_STRING_CELL_BYTES);
    db.write_cell("Sales", &at, longest.clone()).unwrap();
    assert_eq!(db.read_cell("Sales", &at).unwrap(), CellValue::String(longest.clone()));
    // (Bytes, not characters.)
    let wide = "é".repeat(saltydb_core::value::MAX_STRING_CELL_BYTES / 2 + 1);
    for too_long in [format!("{longest}y"), wide] {
        let e = db.write_cell("Sales", &at, too_long).unwrap_err().to_string();
        assert!(e.contains("at most 65535 bytes"), "{e}");
    }
    let model = db.model();
    let cube = model.cube("Sales").unwrap();
    let cells = vec![
        CellWrite {
            coords: model.resolve(cube, &addr("North", "Jan", "Sales")).unwrap(),
            value: CellValue::Number(5.0),
        },
        CellWrite { coords: model.resolve(cube, &at).unwrap(), value: CellValue::String("y".repeat(70_000)) },
    ];
    drop(model);
    assert!(db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells }]).is_err());
    assert_eq!(num(&db, "North", "Jan", "Sales"), 0.0, "nothing of the write is kept");
    assert_eq!(db.read_cell("Sales", &at).unwrap(), CellValue::String(longest));
}

/// A cube whose dimension has grown into three quarters of the room its
/// keys have for it is given wider keys ahead of need, beside its reads and
/// writes: the elements added afterwards are written without the cube's
/// cells being packed again where the write stands.
#[test]
fn a_growing_dimension_gets_wider_keys_ahead_of_need() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "Grows".into() }, Op::CreateDimension { name: "Fixed".into() }];
    for i in 0..40 {
        ops.push(add("Grows", &format!("g{i}"), ElementType::Numeric));
    }
    for i in 0..10 {
        ops.push(add("Fixed", &format!("f{i}"), ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "Growing".into(), dimensions: vec!["Grows".into(), "Fixed".into()] });
    db.execute(ops).unwrap();
    let at = |g: usize, f: usize| -> Vec<ElementSpec> {
        vec![format!("g{g}").as_str().into(), format!("f{f}").as_str().into()]
    };
    for g in 0..40 {
        for f in 0..10 {
            db.write_cell("Growing", &at(g, f), (g * 10 + f) as f64 + 0.5).unwrap();
        }
    }
    let cube = db.model().cube("Growing").unwrap().clone();
    let widen = |db: &Database| {
        let model = db.model();
        model.cube("Growing").unwrap().widen_ahead(|d| model.dimension(d).ok().cloned(), 0, false)
    };
    let bits = cube.key_bits();
    let room = 1usize << bits[0];
    assert!(!widen(&db), "room in every field");
    // The dimension grows to just past three quarters of its field.
    let grown = room * 3 / 4 + 2;
    db.execute((40..grown).map(|i| add("Grows", &format!("g{i}"), ElementType::Numeric)).collect()).unwrap();
    assert_eq!(cube.key_bits(), bits, "adding elements leaves the keys as they are");
    assert!(widen(&db));
    let wider = cube.key_bits();
    assert!(wider[0] > bits[0] && wider[1] == bits[1], "{bits:?} to {wider:?}");
    assert!(!widen(&db), "room again");
    let value = |db: &Database, g: usize, f: usize| db.read_cell("Growing", &at(g, f)).unwrap().as_number().unwrap();
    assert_eq!(cube.stored_cells().0, 400);
    assert_eq!((value(&db, 0, 0), value(&db, 39, 9), value(&db, 17, 3)), (0.5, 399.5, 173.5));
    // Elements past the old field are written as the keys are.
    let more = room + room / 2;
    db.execute((grown..more).map(|i| add("Grows", &format!("g{i}"), ElementType::Numeric)).collect()).unwrap();
    db.write_cell("Growing", &at(more - 1, 4), 12.5).unwrap();
    db.write_cell("Growing", &at(room + 1, 0), 7.0).unwrap();
    assert_eq!(cube.key_bits(), wider);
    assert_eq!((value(&db, more - 1, 4), value(&db, room + 1, 0), value(&db, 39, 9)), (12.5, 7.0, 399.5));
    // Checkpointed and opened again.
    db.checkpoint().unwrap();
    drop(cube);
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    assert_eq!(db.model().cube("Growing").unwrap().stored_cells().0, 402);
    assert_eq!((value(&db, more - 1, 4), value(&db, room + 1, 0), value(&db, 17, 3)), (12.5, 7.0, 173.5));
}

/// A shard's consensus snapshot is a manifest and other names of the
/// shard's run files: building one writes no run a second time. Another
/// node receives it as the manifest and the files, which become that
/// node's own run files, mapped as the runs of its stores.
#[test]
fn shard_snapshots_are_made_of_run_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..600).map(|i| format!("e{i}")).collect();
    for d in ["A", "B"] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, "All", ElementType::Consolidated));
        for n in &names {
            ops.push(add(d, n, ElementType::Numeric));
            ops.push(edge(d, "All", n, 1.0));
        }
    }
    ops.push(add("B", "note", ElementType::String));
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into()] });
    ops.push(Op::CreateCube { name: "FewCells".into(), dimensions: vec!["A".into(), "B".into()] });
    db.execute(ops).unwrap();
    let m = db.model();
    let c = m.cube("Big").unwrap().clone();
    let ids: Vec<u32> = names.iter().map(|n| m.resolve(&c, &[n.as_str().into(), "e0".into()]).unwrap()[0]).collect();
    let note = m.resolve(&c, &["e0".into(), "note".into()]).unwrap()[1];
    let rows = |rows: std::ops::Range<usize>, v: f64| -> Vec<CellWrite> {
        rows.flat_map(|a| (0..600).map(move |b| (a, b)))
            .map(|(a, b)| CellWrite {
                coords: vec![ids[a], ids[b]],
                value: CellValue::Number(v + (a * 600 + b) as f64),
            })
            .collect()
    };
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: rows(0..300, 1.0) }]).unwrap();
    assert!(!c.storage().1.is_empty(), "the cube should have sorted runs");
    db.checkpoint().unwrap();
    let runs_of =
        |dir: &std::path::Path| run_files(dir).into_iter().filter(|(k, _)| k.starts_with("run-")).collect::<Vec<_>>();
    let held = runs_of(dir.path());
    assert!(!held.is_empty());
    // After the checkpoint: a run cell removed, one changed, new ones, a
    // string, and a cube with a few cells and no run.
    let recent = vec![
        CellWrite { coords: vec![ids[3], ids[21]], value: CellValue::Number(0.0) },
        CellWrite { coords: vec![ids[4], ids[28]], value: CellValue::Number(-7.5) },
        CellWrite { coords: vec![ids[450], ids[1]], value: CellValue::Number(12.25) },
        CellWrite { coords: vec![ids[5], note], value: CellValue::String("kept".into()) },
    ];
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: recent }]).unwrap();
    db.execute(vec![Op::WriteCells {
        cube: "FewCells".into(),
        cells: vec![CellWrite { coords: vec![ids[1], ids[2]], value: CellValue::Number(3.0) }],
    }])
    .unwrap();

    let shard = c.shard();
    assert_eq!(m.cube("FewCells").unwrap().shard(), shard);
    let at = tempfile::tempdir().unwrap();
    let (manifest, parts) = (at.path().join("manifest"), at.path().join("parts"));
    let lsn = db.write_shard_snapshot(shard, &manifest, &parts).unwrap();
    assert_eq!(runs_of(dir.path()), held, "no run is written again for a snapshot");
    let files = saltydb_core::snapshot_files(&manifest, &parts).unwrap();
    assert!(files.len() >= 3, "a manifest, runs and a key filter: {files:?}");
    let in_parts: u64 = files[1..].iter().map(|(_, n)| n).sum();
    assert!(files[0].1 * 20 < in_parts, "the manifest holds {} bytes, the files it names {in_parts}", files[0].1);
    // A checkpoint that removes the files from the data directory (as
    // after a merge) leaves the snapshot's names for them.
    for (name, _) in &held {
        std::fs::remove_file(dir.path().join("runs").join(name)).unwrap();
    }
    assert_eq!(saltydb_core::snapshot_files(&manifest, &parts).unwrap(), files);

    // What another node receives: the manifest, and each part as a file.
    let other = tempfile::tempdir().unwrap();
    let stream = other.path().join("received");
    let replica_parts = other.path().join("parts");
    std::fs::create_dir_all(&replica_parts).unwrap();
    for (i, (path, len)) in files.iter().enumerate() {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(path).unwrap().take(*len).read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len() as u64, *len);
        let to = if i == 0 { stream.clone() } else { replica_parts.join(path.file_name().unwrap()) };
        std::fs::write(to, bytes).unwrap();
    }
    let replica_dir = other.path().join("data");
    let replica = Database::open(cfg(&replica_dir)).unwrap();
    let (catalog_lsn, image) = db.write_catalog_image(Vec::new()).unwrap();
    replica.install_catalog_image(catalog_lsn, &image[..]).unwrap();
    replica.install_shard_snapshot(shard, lsn, &stream, &replica_parts).unwrap();
    let cells = |db: &Database, cube: &str| {
        let mut all: Vec<(Vec<u32>, String)> = db
            .model()
            .cube(cube)
            .unwrap()
            .stored_cells_page(0, 1_000_000)
            .unwrap()
            .into_iter()
            .map(|w| (w.coords, format!("{:?}", w.value)))
            .collect();
        all.sort();
        all
    };
    let want = cells(&db, "Big");
    assert_eq!(want.len(), 300 * 600 - 1 + 1 + 1);
    assert!(cells(&replica, "Big") == want, "the cells installed are the cells of the snapshot");
    assert_eq!(cells(&replica, "FewCells"), cells(&db, "FewCells"));
    let rc = replica.model().cube("Big").unwrap().clone();
    assert!(rc.mapped_runs() > 0, "the runs installed are mapped from run files");
    assert_eq!(replica.model().read_cell(&rc, &[ids[3], ids[21]]).unwrap(), CellValue::Number(0.0));
    assert_eq!(replica.model().read_cell(&rc, &[ids[4], ids[28]]).unwrap(), CellValue::Number(-7.5));
    // What was received is the node's own snapshot now.
    let own = saltydb_core::snapshot_files(&stream, &replica_parts).unwrap();
    assert_eq!(own.iter().map(|(_, n)| *n).collect::<Vec<_>>(), files.iter().map(|(_, n)| *n).collect::<Vec<_>>());
    // A snapshot with a part missing or cut short is refused, and nothing changes.
    let short = other.path().join("parts-short");
    std::fs::create_dir_all(&short).unwrap();
    for (path, _) in &files[1..files.len() - 1] {
        std::fs::copy(path, short.join(path.file_name().unwrap())).unwrap();
    }
    assert!(replica.install_shard_snapshot(shard, lsn, &stream, &short).is_err());
    let last = &files[files.len() - 1].0;
    std::fs::write(short.join(last.file_name().unwrap()), &std::fs::read(last).unwrap()[..10]).unwrap();
    assert!(replica.install_shard_snapshot(shard, lsn, &stream, &short).is_err());
    assert!(cells(&replica, "Big") == want);

    // Written on after the snapshot, checkpointed and opened again.
    replica
        .execute(vec![Op::WriteCells {
            cube: "Big".into(),
            cells: vec![CellWrite { coords: vec![ids[599], ids[599]], value: CellValue::Number(1.5) }],
        }])
        .unwrap();
    let after = cells(&replica, "Big");
    assert_eq!(after.len(), want.len() + 1);
    replica.checkpoint().unwrap();
    drop(rc);
    drop(replica);
    let replica = Database::open(cfg(&replica_dir)).unwrap();
    assert!(cells(&replica, "Big") == after);
    assert_eq!(cells(&replica, "FewCells"), cells(&db, "FewCells"));
}

/// A store left alone merges its runs into one in the background.
#[test]
fn idle_stores_merge_to_one_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..600).map(|i| format!("e{i}")).collect();
    for d in ["A", "B"] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, "All", ElementType::Consolidated));
        for n in &names {
            ops.push(add(d, n, ElementType::Numeric));
            ops.push(edge(d, "All", n, 1.0));
        }
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into()] });
    db.execute(ops).unwrap();
    let m = db.model();
    let c = m.cube("Big").unwrap().clone();
    let ids: Vec<u32> = names.iter().map(|n| m.resolve(&c, &[n.as_str().into(), "e0".into()]).unwrap()[0]).collect();
    let mut seed = 5u64;
    let mut next = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 11) as usize
    };
    for _ in 0..8 {
        let cells: Vec<CellWrite> = (0..70_000)
            .map(|_| CellWrite { coords: vec![ids[next() % 600], ids[next() % 600]], value: CellValue::Number(1.0) })
            .collect();
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
    }
    while c.merging() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // A small run after a large one: too small to merge into it by size.
    let cells: Vec<CellWrite> = (0..66_000)
        .map(|_| CellWrite { coords: vec![ids[next() % 600], ids[next() % 600]], value: CellValue::Number(2.0) })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
    while c.merging() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(c.storage().1.len() >= 2, "runs {:?}", c.storage().1);
    let all = m.resolve(&c, &["All".into(), "All".into()]).unwrap();
    let total = m.read_cell(&c, &all).unwrap();
    saltydb_core::cube::set_idle_merge_ms(200);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while c.storage().1.len() != 1 {
        // (Another test may set the idle time back meanwhile.)
        saltydb_core::cube::set_idle_merge_ms(200);
        assert!(std::time::Instant::now() < deadline, "runs {:?} never merged into one", c.storage().1);
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(m.read_cell(&c, &all).unwrap(), total);
    // Cells written since, too few to fill the buffer: an idle store sorts
    // them into a run all the same (a region scan searches a run, and
    // visits every cell of the buffer). The large run is not rewritten for
    // them: they stay a run of their own until they are an eighth of it.
    let sorted = c.storage().1[0];
    let few: Vec<CellWrite> = (0..2_000)
        .map(|_| CellWrite { coords: vec![ids[next() % 600], ids[next() % 600]], value: CellValue::Number(4.0) })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: few }]).unwrap();
    let total = m.read_cell(&c, &all).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while c.storage().1.len() != 2 {
        saltydb_core::cube::set_idle_merge_ms(200);
        assert!(std::time::Instant::now() < deadline, "the buffer never became a run: {:?}", c.storage().1);
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    std::thread::sleep(std::time::Duration::from_millis(700));
    assert_eq!(c.storage().1[0], sorted, "the large run was left alone: {:?}", c.storage().1);
    assert_eq!(m.read_cell(&c, &all).unwrap(), total);
    // Enough of them: one run again.
    let cells: Vec<CellWrite> = (0..60_000)
        .map(|_| CellWrite { coords: vec![ids[next() % 600], ids[next() % 600]], value: CellValue::Number(3.0) })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
    let total = m.read_cell(&c, &all).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !matches!(c.storage().1.as_slice(), [n] if *n > sorted) {
        saltydb_core::cube::set_idle_merge_ms(200);
        assert!(std::time::Instant::now() < deadline, "the buffer never became part of the run: {:?}", c.storage().1);
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(m.read_cell(&c, &all).unwrap(), total);
    saltydb_core::cube::set_idle_merge_ms(30_000);
}

/// An idle store whose element ids scatter the leaves of consolidations is
/// keyed in hierarchy order in the background; reads, writes, checkpoints
/// and reopening work over it.
#[test]
fn idle_stores_are_keyed_in_hierarchy_order() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "P".into() }, Op::CreateDimension { name: "Q".into() }];
    // P: leaves dealt out to eight groups in turn; Q: in order under one.
    for g in 0..8 {
        ops.push(add("P", &format!("g{g}"), ElementType::Consolidated));
    }
    for i in 0..480 {
        ops.push(add("P", &format!("p{i}"), ElementType::Numeric));
        ops.push(edge("P", &format!("g{}", i % 8), &format!("p{i}"), 1.0));
    }
    ops.push(add("Q", "All", ElementType::Consolidated));
    for i in 0..200 {
        ops.push(add("Q", &format!("q{i}"), ElementType::Numeric));
        ops.push(edge("Q", "All", &format!("q{i}"), 1.0));
    }
    ops.push(Op::CreateCube { name: "Laid".into(), dimensions: vec!["P".into(), "Q".into()] });
    db.execute(ops).unwrap();
    let id = |db: &Database, p: &str, q: &str| {
        db.model().resolve(db.model().cube("Laid").unwrap(), &[p.into(), q.into()]).unwrap()
    };
    let p: Vec<u32> = (0..480).map(|i| id(&db, &format!("p{i}"), "q0")[0]).collect();
    let q: Vec<u32> = (0..200).map(|i| id(&db, "p0", &format!("q{i}"))[1]).collect();
    let cells: Vec<CellWrite> = (0..480 * 200)
        .filter(|i| i % 5 != 0)
        .map(|i| CellWrite { coords: vec![p[i % 480], q[i / 480]], value: CellValue::Number((i % 13 + 1) as f64) })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Laid".into(), cells }]).unwrap();
    let read = |db: &Database, a: &str, b: &str| {
        let m = db.model();
        let c = m.cube("Laid").unwrap().clone();
        let at = m.resolve(&c, &[a.into(), b.into()]).unwrap();
        m.read_cell(&c, &at).unwrap()
    };
    let totals = |db: &Database| -> Vec<CellValue> {
        let mut t: Vec<CellValue> = (0..8).map(|g| read(db, &format!("g{g}"), "All")).collect();
        t.push(read(db, "g3", "q17"));
        t.push(read(db, "p250", "All"));
        t.push(read(db, "p250", "q17"));
        t
    };
    let before = totals(&db);
    let c = db.model().cube("Laid").unwrap().clone();
    assert!(!c.keyed_in_hierarchy_order());
    let wait = |c: &saltydb_core::cube::Cube| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !c.keyed_in_hierarchy_order() {
            // Another test may set the idle time back meanwhile.
            saltydb_core::cube::set_idle_merge_ms(200);
            assert!(std::time::Instant::now() < deadline, "the store was never keyed in hierarchy order");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        saltydb_core::cube::set_idle_merge_ms(30_000);
    };
    wait(&c);
    assert_eq!(c.storage().1.len(), 1);
    assert_eq!(totals(&db), before);
    // Writes over the new keys, a new element included.
    db.execute(vec![add("P", "p_new", ElementType::Numeric), edge("P", "g3", "p_new", 1.0)]).unwrap();
    let at = id(&db, "p_new", "q17");
    db.execute(vec![Op::WriteCells {
        cube: "Laid".into(),
        cells: vec![
            CellWrite { coords: at, value: CellValue::Number(1000.0) },
            CellWrite { coords: vec![p[250], q[17]], value: CellValue::Number(0.0) },
        ],
    }])
    .unwrap();
    let after = totals(&db);
    let (CellValue::Number(a), CellValue::Number(b)) = (&before[8], &after[8]) else { panic!("numbers") };
    assert_eq!(*b, *a + 1000.0);
    assert_eq!(after[10], CellValue::Number(0.0));
    // The order survives a checkpoint and reopening, with the runs mapped.
    db.checkpoint().unwrap();
    drop(c);
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    let c = db.model().cube("Laid").unwrap().clone();
    assert!(c.keyed_in_hierarchy_order());
    assert!(c.mapped_runs() > 0);
    assert_eq!(totals(&db), after);
    // And the log replayed over it.
    db.execute(vec![Op::WriteCells {
        cube: "Laid".into(),
        cells: vec![CellWrite { coords: vec![p[250], q[17]], value: CellValue::Number(5.0) }],
    }])
    .unwrap();
    let last = totals(&db);
    drop(c);
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    assert!(db.model().cube("Laid").unwrap().keyed_in_hierarchy_order());
    assert_eq!(totals(&db), last);
    assert_eq!(last[10], CellValue::Number(5.0));
}

/// A catalog image carries control cubes' numeric cells also when they are
/// held in sorted runs (after a reopen), removals over them included.
#[test]
fn catalog_image_carries_cells_held_in_runs() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = Vec::new();
    for d in ["K", "L"] {
        ops.push(Op::CreateDimension { name: d.into() });
        for i in 0..50 {
            ops.push(add(d, &format!("k{i}"), ElementType::Numeric));
        }
    }
    ops.push(Op::CreateCube { name: "}Counters".into(), dimensions: vec!["K".into(), "L".into()] });
    db.execute(ops).unwrap();
    let ids = |db: &Database| -> Vec<u32> {
        let m = db.model();
        let c = m.cube("}Counters").unwrap().clone();
        (0..50).map(|i| m.resolve(&c, &[format!("k{i}").as_str().into(), "k0".into()]).unwrap()[0]).collect()
    };
    let k = ids(&db);
    let cells: Vec<CellWrite> = (0..50)
        .map(|i| CellWrite { coords: vec![k[i], k[(i * 7) % 50]], value: CellValue::Number(i as f64 + 1.0) })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "}Counters".into(), cells }]).unwrap();
    db.checkpoint().unwrap();
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    assert!(!db.model().cube("}Counters").unwrap().storage().1.is_empty(), "loaded cells are held in a run");
    let cells = vec![
        CellWrite { coords: vec![k[3], k[21]], value: CellValue::Number(0.0) },
        CellWrite { coords: vec![k[4], k[28]], value: CellValue::Number(99.0) },
    ];
    db.execute(vec![Op::WriteCells { cube: "}Counters".into(), cells }]).unwrap();
    let (lsn, image) = db.write_catalog_image(Vec::new()).unwrap();

    let other = tempfile::tempdir().unwrap();
    let replica = Database::open(cfg(other.path())).unwrap();
    replica.install_catalog_image(lsn, &image[..]).unwrap();
    let m = replica.model();
    let c = m.cube("}Counters").unwrap().clone();
    let k = ids(&replica);
    assert_eq!(c.stored_cells().0, 49);
    assert_eq!(m.read_cell(&c, &[k[10], k[20]]).unwrap(), CellValue::Number(11.0));
    assert_eq!(m.read_cell(&c, &[k[3], k[21]]).unwrap(), CellValue::Number(0.0));
    assert_eq!(m.read_cell(&c, &[k[4], k[28]]).unwrap(), CellValue::Number(99.0));
}

/// Annotations come back from the log and from a checkpoint, and go with
/// their cube.
#[test]
fn annotations_are_recovered() {
    use saltydb_core::annotation::Annotation;
    let dir = tempfile::tempdir().unwrap();
    let note = |db: &Database, id: &str, region: &str| {
        let model = db.model();
        let cube = model.cube("Sales").unwrap();
        let coords = model.resolve(cube, &[region.into(), "Jan".into(), "Sales".into()]).unwrap();
        Annotation {
            id: id.into(),
            cube: "sales".into(),
            coords,
            text: format!("note {id}"),
            creator: "Admin".into(),
            created_ms: 1_700_000_000_000,
            updated_by: None,
            updated_ms: None,
            extra: vec![("kind".into(), "\"plan\"".into())],
        }
    };
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        build_sales(&db);
        db.execute(vec![Op::SetAnnotation { annotation: note(&db, "a", "North") }]).unwrap();
        db.execute(vec![Op::SetAnnotation { annotation: note(&db, "b", "Total") }]).unwrap();
        // A cell that does not exist, and an id that is not there.
        let mut bad = note(&db, "c", "North");
        bad.coords.pop();
        assert!(db.execute(vec![Op::SetAnnotation { annotation: bad }]).is_err());
        assert!(db.execute(vec![Op::DeleteAnnotation { id: "nope".into() }]).is_err());
    }
    {
        // From the log.
        let db = Database::open(cfg(dir.path())).unwrap();
        let model = db.model();
        let ids: Vec<&str> = model.annotations().iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        let a = model.annotations().get("a").unwrap();
        assert_eq!((a.cube.as_str(), a.text.as_str(), a.extra.len()), ("Sales", "note a", 1));
        assert!(model.annotations().annotated("Sales", &a.coords));
        drop(model);
        db.execute(vec![Op::DeleteAnnotation { id: "a".into() }]).unwrap();
        db.checkpoint().unwrap();
    }
    {
        // From the checkpoint.
        let db = Database::open(cfg(dir.path())).unwrap();
        let ids: Vec<String> = db.model().annotations().iter().map(|a| a.id.clone()).collect();
        assert_eq!(ids, ["b"]);
        db.execute(vec![Op::DeleteCube { name: "Sales".into() }]).unwrap();
        assert!(db.model().annotations().is_empty());
    }
    let db = Database::open(cfg(dir.path())).unwrap();
    assert!(db.model().annotations().is_empty());
}

/// A sandbox layers its cells over the base data: reads through it see
/// consolidations and rules over both, the base data keeps changing under
/// it, and it comes back from the log and from a checkpoint.
#[test]
fn sandboxes_layer_cells_over_the_base() {
    let dir = tempfile::tempdir().unwrap();
    let write = |db: &Database, r: &str, m: &str, me: &str, v: f64| {
        let model = db.model();
        let cube = model.cube("Sales").unwrap();
        CellWrite { coords: model.resolve(cube, &addr(r, m, me)).unwrap(), value: CellValue::Number(v) }
    };
    // What the sandbox shows for a cell.
    let seen = |db: &Database, owner: &str, name: &str, r: &str, m: &str, me: &str| -> f64 {
        let model = db.model();
        let view = model.sandbox(owner, name).unwrap().view(&model);
        let cube = view.cube("Sales").unwrap();
        let coords = view.resolve(cube, &addr(r, m, me)).unwrap();
        view.read_cell(cube, &coords).unwrap().as_number().unwrap()
    };
    let into = |db: &Database, owner: &str, name: &str, cells: Vec<CellWrite>| {
        db.execute(vec![Op::SandboxWrite { owner: owner.into(), name: name.into(), cube: "Sales".into(), cells }])
    };
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        build_sales(&db);
        db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: Some("['Sales'] = N: ['Units'] * 3;".into()) }])
            .unwrap();
        db.execute(vec![Op::WriteCells {
            cube: "Sales".into(),
            cells: vec![write(&db, "North", "Jan", "Units", 10.0), write(&db, "South", "Jan", "Units", 5.0)],
        }])
        .unwrap();
        db.execute(vec![Op::CreateSandbox { owner: "ann".into(), name: "Plan".into() }]).unwrap();
        assert!(db.execute(vec![Op::CreateSandbox { owner: "Ann".into(), name: "plan".into() }]).is_err());
        // An empty sandbox shows the base data.
        assert_eq!(seen(&db, "ann", "plan", "Total", "Q1", "Units"), 15.0);

        into(&db, "ann", "Plan", vec![write(&db, "North", "Jan", "Units", 20.0)]).unwrap();
        assert_eq!(seen(&db, "ann", "Plan", "North", "Jan", "Units"), 20.0);
        assert_eq!(seen(&db, "ann", "Plan", "Total", "Q1", "Units"), 25.0);
        // Rules calculate over the sandbox's cells.
        assert_eq!(seen(&db, "ann", "Plan", "Total", "Year", "Sales"), 75.0);
        // The base data is as it was.
        assert_eq!(num(&db, "North", "Jan", "Units"), 10.0);
        assert_eq!(num(&db, "Total", "Year", "Sales"), 45.0);

        // A change to the base data shows through the sandbox.
        db.execute(vec![Op::WriteCells {
            cube: "Sales".into(),
            cells: vec![write(&db, "South", "Jan", "Units", 7.0)],
        }])
        .unwrap();
        assert_eq!(seen(&db, "ann", "Plan", "Total", "Q1", "Units"), 27.0);
        assert_eq!(num(&db, "Total", "Q1", "Units"), 17.0);

        // What the base data refuses, the sandbox refuses: a consolidated
        // cell, a cell a rule calculates.
        assert!(into(&db, "ann", "Plan", vec![write(&db, "Total", "Jan", "Units", 1.0)]).is_err());
        assert!(into(&db, "ann", "Plan", vec![write(&db, "North", "Jan", "Sales", 1.0)]).is_err());
        assert!(into(&db, "ann", "Nope", vec![write(&db, "North", "Jan", "Units", 1.0)]).is_err());

        // Many small writes (more than are kept as batches).
        for i in 0..150 {
            into(&db, "ann", "Plan", vec![write(&db, "North", "Feb", "Units", f64::from(i))]).unwrap();
        }
        assert_eq!(seen(&db, "ann", "Plan", "North", "Feb", "Units"), 149.0);
        assert_eq!(seen(&db, "ann", "Plan", "Total", "Q1", "Units"), 176.0);
        assert_eq!(db.model().sandbox("ann", "Plan").unwrap().changed_cells(), 2);

        // A copy for another user has the same changes and goes its own way.
        db.execute(vec![Op::CopySandbox {
            owner: "ann".into(),
            name: "Plan".into(),
            to_owner: "bob".into(),
            to_name: "Plan".into(),
        }])
        .unwrap();
        into(&db, "bob", "Plan", vec![write(&db, "North", "Jan", "Units", 1.0)]).unwrap();
        assert_eq!(seen(&db, "bob", "Plan", "North", "Jan", "Units"), 1.0);
        assert_eq!(seen(&db, "ann", "Plan", "North", "Jan", "Units"), 20.0);
        // Each user means their own sandbox by its name.
        assert_eq!(db.model().sandbox("bob", "plan").unwrap().owner, "bob");
        assert!(db.model().sandbox("cy", "Plan").is_none());
    }
    {
        // From the log.
        let db = Database::open(cfg(dir.path())).unwrap();
        assert_eq!(seen(&db, "ann", "Plan", "North", "Jan", "Units"), 20.0);
        assert_eq!(seen(&db, "ann", "Plan", "North", "Feb", "Units"), 149.0);
        assert_eq!(seen(&db, "bob", "Plan", "North", "Jan", "Units"), 1.0);
        // Discarded as it was read (what a publish asks): not once it was
        // written to since, and nothing else of that transaction is done.
        let read = db.model().sandbox("bob", "Plan").unwrap().revision();
        into(&db, "bob", "Plan", vec![write(&db, "North", "Feb", "Units", 3.0)]).unwrap();
        let discard = |at| Op::DiscardSandbox { owner: "bob".into(), name: "Plan".into(), at_revision: Some(at) };
        let refused = db.execute(vec![discard(read)]).unwrap_err().to_string();
        assert!(refused.contains("was changed while it was published"), "{refused}");
        assert_eq!(seen(&db, "bob", "Plan", "North", "Feb", "Units"), 3.0);
        db.execute(vec![discard(db.model().sandbox("bob", "Plan").unwrap().revision())]).unwrap();
        assert!(db.model().sandbox("bob", "Plan").unwrap().changes().is_empty());
        into(&db, "bob", "Plan", vec![write(&db, "North", "Jan", "Units", 1.0)]).unwrap();
        db.execute(vec![Op::DiscardSandbox { owner: "bob".into(), name: "Plan".into(), at_revision: None }]).unwrap();
        assert_eq!(seen(&db, "bob", "Plan", "North", "Jan", "Units"), 10.0);
        db.checkpoint().unwrap();
    }
    {
        // From the checkpoint.
        let db = Database::open(cfg(dir.path())).unwrap();
        assert_eq!(seen(&db, "ann", "Plan", "Total", "Q1", "Units"), 176.0);
        assert!(db.model().sandbox("bob", "Plan").unwrap().changes().is_empty());
        // An element of a changed cell goes: the sandbox shows what is left.
        db.execute(vec![Op::DeleteElement { dimension: "Month".into(), hierarchy: String::new(), name: "Feb".into() }])
            .unwrap();
        assert_eq!(seen(&db, "ann", "Plan", "Total", "Q1", "Units"), 27.0);
        db.execute(vec![Op::DeleteSandbox { owner: "ann".into(), name: "Plan".into() }]).unwrap();
        assert!(db.model().sandbox("ann", "Plan").is_none());
        // Sandboxes go with their cube's changes when the cube goes.
        into(&db, "bob", "Plan", vec![write(&db, "North", "Jan", "Units", 3.0)]).unwrap();
        db.execute(vec![Op::DeleteCube { name: "Sales".into() }]).unwrap();
        assert!(db.model().sandbox("bob", "Plan").unwrap().changes().is_empty());
    }
}

/// Commits from many threads at once with the default sync mode (each is
/// on disk before it returns, several per sync of the log): cell writes to
/// one cube and to others, and model changes between them. Everything
/// acknowledged is there after the database is opened again.
#[test]
fn concurrent_durable_commits_survive_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = cfg(dir.path());
    config.storage.sync_mode = saltydb_core::config::SyncMode::Always;
    let (writers, each) = (8usize, 60usize);
    {
        let db = Database::open(config.clone()).unwrap();
        build_sales(&db);
        db.execute(vec![Op::CreateCube {
            name: "Other".into(),
            dimensions: vec!["Region".into(), "Month".into(), "Measure".into()],
        }])
        .unwrap();
        std::thread::scope(|s| {
            for w in 0..writers {
                let db = &db;
                s.spawn(move || {
                    for i in 0..each {
                        let cube = if w % 2 == 0 { "Sales" } else { "Other" };
                        let model = db.model();
                        let c = model.cube(cube).unwrap();
                        let coords = model
                            .resolve(
                                c,
                                &addr(
                                    if w % 4 < 2 { "North" } else { "South" },
                                    if w < 4 { "Jan" } else { "Feb" },
                                    "Units",
                                ),
                            )
                            .unwrap();
                        drop(model);
                        // Increments: every one of them counts.
                        db.execute(vec![Op::IncrementCells {
                            cube: cube.into(),
                            cells: vec![CellWrite { coords, value: CellValue::Number(1.0) }],
                        }])
                        .unwrap();
                        if i % 20 == 0 {
                            db.execute(vec![Op::CreateDimension { name: format!("D{w}x{i}") }]).unwrap();
                        }
                    }
                });
            }
        });
    }
    let db = Database::open(config).unwrap();
    let model = db.model();
    let mut total = 0.0;
    for cube in ["Sales", "Other"] {
        let c = model.cube(cube).unwrap();
        for r in ["North", "South"] {
            for m in ["Jan", "Feb"] {
                total +=
                    model.read_cell(c, &model.resolve(c, &addr(r, m, "Units")).unwrap()).unwrap().as_number().unwrap();
            }
        }
    }
    assert_eq!(total, (writers * each) as f64, "every acknowledged increment is there");
    for w in 0..writers {
        for i in (0..each).step_by(20) {
            assert!(model.dimension(&format!("D{w}x{i}")).is_ok(), "D{w}x{i}");
        }
    }
}

/// A transaction of cell writes keeps its operations only and works out
/// what they do when it commits; one that also changes the model keeps the
/// effects from that change on, those of its earlier cell writes included.
/// Both commit every cell, increments and later overwrites too, and the
/// cells survive a restart.
#[test]
fn cell_writes_commit_with_and_without_model_changes() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "Row".into() }, Op::CreateDimension { name: "Col".into() }];
    for i in 0..400 {
        ops.push(add("Row", &format!("r{i}"), ElementType::Numeric));
        ops.push(add("Col", &format!("c{i}"), ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "Wide".into(), dimensions: vec!["Row".into(), "Col".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Wide").unwrap().clone();
    let ids = |r: usize, c: usize| {
        model.resolve(&cube, &[format!("r{r}").as_str().into(), format!("c{c}").as_str().into()]).unwrap()
    };
    let read = |db: &Database, r: usize, c: usize| {
        db.read_cell("Wide", &[format!("r{r}").as_str().into(), format!("c{c}").as_str().into()])
            .unwrap()
            .as_number()
            .unwrap()
    };
    // Cells only, more than one part of a commit, written one by one.
    let mut txn = db.begin();
    for i in 0..100_000usize {
        let cells = vec![CellWrite { coords: ids(i / 400, i % 400), value: CellValue::Number(i as f64 + 1.0) }];
        txn.execute(vec![Op::WriteCells { cube: "Wide".into(), cells }]).unwrap();
    }
    for i in 0..10usize {
        let cells = vec![CellWrite { coords: ids(0, i), value: CellValue::Number(0.5) }];
        txn.execute(vec![Op::IncrementCells { cube: "Wide".into(), cells }]).unwrap();
    }
    txn.execute(vec![Op::WriteCells {
        cube: "Wide".into(),
        cells: vec![CellWrite { coords: ids(1, 1), value: CellValue::Number(-7.0) }],
    }])
    .unwrap();
    let seen = txn.model();
    assert_eq!(txn.read_cell(seen.cube("Wide").unwrap(), &ids(0, 3)).unwrap().as_number().unwrap(), 4.5);
    drop(seen);
    txn.commit().unwrap();
    assert_eq!((read(&db, 0, 3), read(&db, 1, 1), read(&db, 249, 399), read(&db, 250, 0)), (4.5, -7.0, 100_000.0, 0.0));
    // Cells, then a model change, then cells again.
    let mut txn = db.begin();
    txn.execute(vec![Op::WriteCells {
        cube: "Wide".into(),
        cells: vec![CellWrite { coords: ids(300, 0), value: CellValue::Number(3.0) }],
    }])
    .unwrap();
    txn.execute(vec![Op::IncrementCells {
        cube: "Wide".into(),
        cells: vec![CellWrite { coords: ids(0, 3), value: CellValue::Number(1.0) }],
    }])
    .unwrap();
    txn.execute(vec![add("Row", "extra", ElementType::Numeric)]).unwrap();
    txn.execute(vec![Op::WriteCells {
        cube: "Wide".into(),
        cells: vec![CellWrite { coords: ids(300, 1), value: CellValue::Number(4.0) }],
    }])
    .unwrap();
    txn.commit().unwrap();
    assert_eq!((read(&db, 300, 0), read(&db, 300, 1), read(&db, 0, 3)), (3.0, 4.0, 5.5));
    assert!(db.model().dimension("Row").unwrap().lookup("Row", "extra").is_ok());
    drop(model);
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    assert_eq!(
        (read(&db, 0, 3), read(&db, 1, 1), read(&db, 249, 399), read(&db, 300, 0), read(&db, 300, 1)),
        (5.5, -7.0, 100_000.0, 3.0, 4.0)
    );
}

/// A transaction of plain cell writes is logged and applied from the cells
/// it wrote (no operation is kept per write): cells written again, cleared
/// to zero, strings, cells of two cubes, an increment after writes to its
/// cube and before them. What it reads meanwhile, what is there after the
/// commit and what is recovered after a restart all agree.
#[test]
fn plain_writes_commit_from_the_cells_written() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build_sales(&db);
    let mut ops = vec![Op::CreateDimension { name: "Row".into() }];
    for i in 0..300 {
        ops.push(add("Row", &format!("r{i}"), ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "Other".into(), dimensions: vec!["Row".into(), "Measure".into()] });
    db.execute(ops).unwrap();
    db.write_cell("Sales", &addr("South", "Feb", "Sales"), 50.0).unwrap();
    db.write_cell("Other", &["r7".into(), "Units".into()], 70.0).unwrap();
    let model = db.model();
    let sales = model.cube("Sales").unwrap().clone();
    let other = model.cube("Other").unwrap().clone();
    let s = |r: &str, m: &str, me: &str| model.resolve(&sales, &addr(r, m, me)).unwrap();
    let o = |i: usize, me: &str| model.resolve(&other, &[format!("r{i}").as_str().into(), me.into()]).unwrap();
    let write = |cube: &str, coords: Vec<u32>, value: CellValue| Op::WriteCells {
        cube: cube.into(),
        cells: vec![CellWrite { coords, value }],
    };
    let bump = |cube: &str, coords: Vec<u32>, by: f64| Op::IncrementCells {
        cube: cube.into(),
        cells: vec![CellWrite { coords, value: CellValue::Number(by) }],
    };
    let mut txn = db.begin();
    // Sales: plain writes only (one cell twice, one cleared, a string).
    txn.execute(vec![write("Sales", s("North", "Jan", "Sales"), CellValue::Number(1.0))]).unwrap();
    txn.execute(vec![write("Sales", s("North", "Jan", "Sales"), CellValue::Number(11.0))]).unwrap();
    txn.execute(vec![write("Sales", s("South", "Feb", "Sales"), CellValue::Number(0.0))]).unwrap();
    txn.execute(vec![write("Sales", s("North", "Mar", "Comment"), CellValue::String("kept".into()))]).unwrap();
    // Other: writes, then an increment of a written cell and of a stored
    // one, then a write over the incremented cell and another increment.
    for i in 0..200 {
        txn.execute(vec![write("Other", o(i, "Sales"), CellValue::Number(i as f64 + 1.0))]).unwrap();
    }
    txn.execute(vec![bump("Other", o(3, "Sales"), 0.5)]).unwrap();
    txn.execute(vec![bump("Other", o(7, "Units"), 5.0)]).unwrap();
    txn.execute(vec![write("Other", o(3, "Sales"), CellValue::Number(100.0))]).unwrap();
    txn.execute(vec![bump("Other", o(3, "Sales"), 0.25)]).unwrap();
    {
        let seen = txn.model();
        let read = |cube: &str, coords: Vec<u32>| txn.read_cell(seen.cube(cube).unwrap(), &coords).unwrap();
        assert_eq!(read("Sales", s("North", "Jan", "Sales")), CellValue::Number(11.0));
        assert_eq!(read("Sales", s("South", "Feb", "Sales")), CellValue::Number(0.0));
        assert_eq!(read("Other", o(3, "Sales")), CellValue::Number(100.25));
        assert_eq!(read("Other", o(7, "Units")), CellValue::Number(75.0));
    }
    // Nothing is there before the commit.
    assert_eq!(num(&db, "North", "Jan", "Sales"), 0.0);
    txn.commit().unwrap();
    drop(model);
    let check = |db: &Database| {
        let other = |i: usize, me: &str| {
            db.read_cell("Other", &[format!("r{i}").as_str().into(), me.into()]).unwrap().as_number().unwrap()
        };
        assert_eq!(num(db, "North", "Jan", "Sales"), 11.0);
        assert_eq!(num(db, "South", "Feb", "Sales"), 0.0);
        assert_eq!(num(db, "Total", "Year", "Sales"), 11.0);
        assert_eq!(db.read_cell("Sales", &addr("North", "Mar", "Comment")).unwrap(), CellValue::String("kept".into()));
        assert_eq!(
            (other(0, "Sales"), other(3, "Sales"), other(199, "Sales"), other(200, "Sales")),
            (1.0, 100.25, 200.0, 0.0)
        );
        assert_eq!(other(7, "Units"), 75.0);
        assert_eq!(db.model().cube("Other").unwrap().stored_cells().0, 201);
    };
    check(&db);
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    check(&db);
}

/// A transaction that only increments a cube holds a sum per cell: the
/// sums land on what the cells hold at commit, the transaction reads its
/// own increments meanwhile, and a plain write among them keeps its place
/// (what was added before it is overwritten, what is added after it is
/// not). The log replays to the same cells.
#[test]
fn increments_are_summed_and_keep_their_place_among_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build_sales(&db);
    let at = |m: &saltydb_core::Model, region: &str, month: &str| {
        m.resolve(m.cube("Sales").unwrap(), &addr(region, month, "Sales")).unwrap()
    };
    let read = |m: &saltydb_core::Model, region: &str, month: &str| {
        let c = m.cube("Sales").unwrap();
        m.read_cell(c, &at(m, region, month)).unwrap()
    };
    let add = |txn: &mut saltydb_core::Transaction, region: &str, month: &str, n: f64| {
        let coords = at(&txn.model(), region, month);
        txn.execute(vec![Op::IncrementCells {
            cube: "Sales".into(),
            cells: vec![CellWrite { coords, value: CellValue::Number(n) }],
        }])
        .unwrap();
    };
    db.write_cell("Sales", &addr("North", "Jan", "Sales"), 10.0).unwrap();
    db.write_cell("Sales", &addr("South", "Jan", "Sales"), 1.0).unwrap();
    // Increments only, several to a cell and in one operation.
    let mut txn = db.begin();
    add(&mut txn, "North", "Jan", 5.0);
    add(&mut txn, "North", "Jan", 2.5);
    add(&mut txn, "South", "Feb", 4.0);
    let (a, b) = (at(&txn.model(), "North", "Jan"), at(&txn.model(), "South", "Jan"));
    txn.execute(vec![Op::IncrementCells {
        cube: "Sales".into(),
        cells: vec![
            CellWrite { coords: a.clone(), value: CellValue::Number(0.5) },
            CellWrite { coords: b, value: CellValue::Number(3.0) },
            CellWrite { coords: a, value: CellValue::Number(1.0) },
        ],
    }])
    .unwrap();
    assert_eq!(read(&txn.model(), "North", "Jan"), CellValue::Number(19.0), "its own increments over what it saw");
    assert_eq!(read(&db.model(), "North", "Jan"), CellValue::Number(10.0), "nothing lands before the commit");
    db.write_cell("Sales", &addr("North", "Jan", "Sales"), 100.0).unwrap();
    txn.commit().unwrap();
    let expect = |db: &Database, cells: &[(&str, &str, f64)]| {
        let m = db.model();
        for (region, month, n) in cells {
            assert_eq!(read(&m, region, month), CellValue::Number(*n), "{region} {month}");
        }
    };
    let first = [("North", "Jan", 109.0), ("South", "Jan", 4.0), ("South", "Feb", 4.0)];
    expect(&db, &first);
    // Increments, a plain write among them, and increments again.
    let mut txn = db.begin();
    add(&mut txn, "North", "Jan", 1.0);
    add(&mut txn, "South", "Feb", 1.0);
    // (Another writer, before the plain write takes the cube for the transaction.)
    db.write_cell("Sales", &addr("South", "Feb", "Sales"), 20.0).unwrap();
    let coords = at(&txn.model(), "North", "Jan");
    txn.execute(vec![Op::WriteCells {
        cube: "Sales".into(),
        cells: vec![CellWrite { coords, value: CellValue::Number(50.0) }],
    }])
    .unwrap();
    add(&mut txn, "North", "Jan", 2.0);
    add(&mut txn, "South", "Jan", 2.0);
    assert_eq!(read(&txn.model(), "North", "Jan"), CellValue::Number(52.0));
    txn.commit().unwrap();
    let second = [("North", "Jan", 52.0), ("South", "Jan", 6.0), ("South", "Feb", 21.0)];
    expect(&db, &second);
    // A plain write first, then increments; and both in one execute.
    let mut txn = db.begin();
    let coords = at(&txn.model(), "South", "Jan");
    txn.execute(vec![Op::WriteCells {
        cube: "Sales".into(),
        cells: vec![CellWrite { coords: coords.clone(), value: CellValue::Number(7.0) }],
    }])
    .unwrap();
    add(&mut txn, "South", "Jan", 1.0);
    let north = at(&txn.model(), "North", "Jan");
    txn.execute(vec![
        Op::IncrementCells {
            cube: "Sales".into(),
            cells: vec![CellWrite { coords: north.clone(), value: CellValue::Number(1.0) }],
        },
        Op::WriteCells {
            cube: "Sales".into(),
            cells: vec![CellWrite { coords: north.clone(), value: CellValue::Number(30.0) }],
        },
        Op::IncrementCells {
            cube: "Sales".into(),
            cells: vec![CellWrite { coords: north, value: CellValue::Number(3.0) }],
        },
    ])
    .unwrap();
    txn.commit().unwrap();
    let third = [("North", "Jan", 33.0), ("South", "Jan", 8.0), ("South", "Feb", 21.0)];
    expect(&db, &third);
    // An increments-only transaction given up leaves nothing.
    let mut txn = db.begin();
    add(&mut txn, "North", "Jan", 1000.0);
    drop(txn);
    expect(&db, &third);
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    expect(&db, &third);
}

/// Application tokens (their hashes) belong to their user: kept through a
/// checkpoint and a reopen, gone with a revoke or with the user.
#[test]
fn application_tokens_are_kept_with_their_user() {
    let dir = tempfile::tempdir().unwrap();
    let token = |id: &str| saltydb_core::security::ApiToken {
        id: id.into(),
        name: format!("for {id}"),
        hash: format!("hash-{id}"),
        created_ms: 1,
        expires_ms: None,
    };
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        db.execute(vec![Op::CreateUser {
            name: "pat".into(),
            friendly_name: None,
            password_hash: None,
            enabled: true,
        }])
        .unwrap();
        db.execute(vec![Op::CreateApiToken { user: "pat".into(), token: token("a1") }]).unwrap();
        db.checkpoint().unwrap();
        db.execute(vec![Op::CreateApiToken { user: "pat".into(), token: token("b2") }]).unwrap();
        assert!(db.execute(vec![Op::CreateApiToken { user: "nobody".into(), token: token("c3") }]).is_err());
    }
    let db = Database::open(cfg(dir.path())).unwrap();
    let model = db.model();
    assert_eq!(model.token("hash-a1").map(|(u, t)| (u.name.as_str(), t.id.as_str())), Some(("pat", "a1")));
    assert!(model.token("hash-b2").is_some());
    drop(model);
    db.execute(vec![Op::DeleteApiToken { user: "pat".into(), id: "a1".into() }]).unwrap();
    assert!(db.model().token("hash-a1").is_none());
    assert!(db.execute(vec![Op::DeleteApiToken { user: "pat".into(), id: "a1".into() }]).is_err());
    db.execute(vec![Op::DeleteUser { name: "pat".into() }]).unwrap();
    assert!(db.model().token("hash-b2").is_none());
}

#[test]
fn transactions_waiting_for_each_other_are_a_deadlock_one_of_them_ends() {
    use std::sync::Barrier;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let mut c = cfg(dir.path());
    c.engine.lock_wait_seconds = 20;
    let db = Database::open(c).unwrap();
    build_sales(&db);
    // One holds the cube and wants the name; the other holds the name and
    // wants the cube.
    let both = Barrier::new(2);
    let started = Instant::now();
    let (first, second) = std::thread::scope(|s| {
        let first = s.spawn(|| {
            let mut t = db.begin();
            t.lock_cube("Sales").unwrap();
            both.wait();
            let r = t.lock_name("Nightly Load");
            // (Held a moment longer, so the other's wait is the one that closes the cycle.)
            std::thread::sleep(Duration::from_millis(300));
            r
        });
        let second = s.spawn(|| {
            let mut t = db.begin();
            t.lock_name("nightly load").unwrap();
            both.wait();
            std::thread::sleep(Duration::from_millis(150));
            t.lock_cube("Sales")
        });
        (first.join().unwrap(), second.join().unwrap())
    });
    // The second's wait closed the cycle: it gave up, and the first got its lock once the second ended.
    assert!(matches!(second, Err(saltydb_core::Error::Deadlock(ref l)) if l == "cube 'Sales'"), "{second:?}");
    first.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "found at once, not after the lock wait");
}

/// Elements added to a subset, and parts of a process or chore changed, are
/// applied to the object as it is when the change lands (what others put
/// there meanwhile stays), and read back the same from the log; elements
/// are not added to a dynamic subset, nor elements that are not there.
#[test]
fn changes_that_name_parts_keep_the_rest_as_it_is_when_they_land() {
    use saltydb_core::ti::{ChorePatch, ChoreTask, Process, ProcessPatch};
    let dir = tempfile::tempdir().unwrap();
    let check = |db: &Database| {
        let m = db.model();
        let d = m.dimension("Region").unwrap();
        let h = d.default_hierarchy().unwrap();
        assert_eq!(h.subset("Pick").unwrap().elements, ["North", "South", "Total"]);
        assert_eq!(m.private_subset("Admin", "Region", "Region", "Mine").unwrap().elements, ["Total", "North"]);
        let p = m.process("Two").unwrap();
        assert_eq!((p.prolog.as_str(), p.epilog.as_str(), p.data.as_str()), ("x = 2;", "y = 2;", "z = 0;"));
        let c = m.chore("Daily").unwrap();
        assert_eq!((c.active, c.frequency_secs, c.tasks.len()), (true, 60, 2));
    };
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        build_sales(&db);
        let sub = |name: &str, elements: &[&str]| Op::AddSubsetElements {
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: name.into(),
            elements: elements.iter().map(|e| e.to_string()).collect(),
            at: None,
        };
        db.execute(vec![Op::CreateSubset {
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: "Pick".into(),
            expression: None,
            elements: vec!["North".into()],
        }])
        .unwrap();
        db.execute(vec![sub("Pick", &["South"])]).unwrap();
        db.execute(vec![sub("Pick", &["Total"])]).unwrap();
        assert!(db.execute(vec![sub("Pick", &["Nowhere"])]).is_err(), "an element that is not there");
        db.execute(vec![Op::CreateSubset {
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: "Dyn".into(),
            expression: Some("{[Region].[North]}".into()),
            elements: Vec::new(),
        }])
        .unwrap();
        assert!(db.execute(vec![sub("Dyn", &["South"])]).is_err(), "a dynamic subset");
        assert!(db.execute(vec![sub("Gone", &["South"])]).is_err(), "a subset that is not there");
        db.execute(vec![Op::CreatePrivateSubset {
            user: "Admin".into(),
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: "Mine".into(),
            expression: None,
            elements: vec!["Total".into()],
        }])
        .unwrap();
        db.execute(vec![Op::AddPrivateSubsetElements {
            user: "Admin".into(),
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: "Mine".into(),
            elements: vec!["North".into()],
        }])
        .unwrap();
        let mut p = Process::new("Two");
        (p.prolog, p.data, p.epilog) = ("x = 0;".into(), "z = 0;".into(), "y = 0;".into());
        db.execute(vec![Op::SetProcess { process: p }]).unwrap();
        let patch = |prolog: Option<&str>, epilog: Option<&str>| Op::PatchProcess {
            name: "two".into(),
            patch: ProcessPatch {
                prolog: prolog.map(String::from),
                epilog: epilog.map(String::from),
                ..Default::default()
            },
        };
        db.execute(vec![patch(Some("x = 2;"), None)]).unwrap();
        db.execute(vec![patch(None, Some("y = 2;"))]).unwrap();
        assert!(db.execute(vec![Op::PatchProcess { name: "None".into(), patch: ProcessPatch::default() }]).is_err());
        let mut c = saltydb_core::ti::Chore::new("Daily", 0);
        c.tasks.push(ChoreTask { process: "Two".into(), parameters: Vec::new() });
        db.execute(vec![Op::SetChore { chore: c }]).unwrap();
        let chore = |patch: ChorePatch| Op::PatchChore { name: "Daily".into(), patch };
        db.execute(vec![chore(ChorePatch { active: Some(true), ..Default::default() })]).unwrap();
        db.execute(vec![chore(ChorePatch { frequency_secs: Some(60), ..Default::default() })]).unwrap();
        let task = |process: &str| ChoreTask { process: process.into(), parameters: Vec::new() };
        db.execute(vec![chore(ChorePatch { add_tasks: vec![task("Two")], ..Default::default() })]).unwrap();
        assert!(
            db.execute(vec![chore(ChorePatch { add_tasks: vec![task("Nothing")], ..Default::default() })]).is_err(),
            "a task of a process that is not there"
        );
        check(&db);
    }
    let db = Database::open(cfg(dir.path())).unwrap();
    check(&db);
}

/// Elements taken out of a subset, and parts of a view changed, are applied
/// to the object as it is when the change lands (elements others added
/// meanwhile, and parts of the view others changed, stay), and read back
/// the same from the log; elements are not taken out of a dynamic subset,
/// nor elements it does not list, nor axes out of an MDX view.
#[test]
fn removals_from_subsets_and_view_changes_keep_the_rest_as_it_is_when_they_land() {
    use saltydb_core::view::{NativeView, SubsetRef, View, ViewAxis, ViewKind, ViewPatch};
    let dir = tempfile::tempdir().unwrap();
    let check = |db: &Database| {
        let m = db.model();
        let d = m.dimension("Region").unwrap();
        let h = d.default_hierarchy().unwrap();
        assert_eq!(h.subset("Pick").unwrap().elements, ["Total", "South"]);
        assert!(h.subset("All").unwrap().elements.is_empty());
        assert_eq!(m.private_subset("Admin", "Region", "Region", "Mine").unwrap().elements, ["North"]);
        let c = m.cube("Sales").unwrap();
        let ViewKind::Native(n) = &m.view(c, "V").unwrap().kind else { panic!("a native view") };
        assert_eq!((n.suppress_empty_rows, n.suppress_empty_columns, n.format_string.as_str()), (true, true, "0.0"));
        assert_eq!(n.rows.len(), 1);
        assert!(matches!(&m.view(c, "Q").unwrap().kind, ViewKind::Mdx { mdx } if mdx.contains("Units")));
    };
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        build_sales(&db);
        let names = |l: &[&str]| l.iter().map(|e| e.to_string()).collect::<Vec<_>>();
        let create = |name: &str, expression: Option<&str>, elements: &[&str]| Op::CreateSubset {
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: name.into(),
            expression: expression.map(String::from),
            elements: names(elements),
        };
        let remove = |name: &str, elements: Option<&[&str]>| Op::RemoveSubsetElements {
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: name.into(),
            elements: elements.map(names),
            at: None,
        };
        let add = |name: &str, elements: &[&str]| Op::AddSubsetElements {
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: name.into(),
            elements: names(elements),
            at: None,
        };
        db.execute(vec![create("Pick", None, &["North", "Total", "north"])]).unwrap();
        // (Added after the removal was asked for, before it lands: kept.)
        db.execute(vec![add("Pick", &["South"])]).unwrap();
        // (Every time it is listed, whatever the case.)
        db.execute(vec![remove("Pick", Some(&["NORTH"]))]).unwrap();
        assert!(db.execute(vec![remove("Pick", Some(&["North"]))]).is_err(), "an element it does not list");
        assert!(db.execute(vec![remove("Pick", Some(&["Nowhere"]))]).is_err(), "an element that is not there");
        db.execute(vec![create("All", None, &["North", "South"]), remove("All", None)]).unwrap();
        db.execute(vec![create("Dyn", Some("{[Region].[North]}"), &[])]).unwrap();
        assert!(db.execute(vec![remove("Dyn", Some(&["North"]))]).is_err(), "a dynamic subset");
        assert!(db.execute(vec![remove("Dyn", None)]).is_err(), "a dynamic subset, all of it");
        assert!(db.execute(vec![remove("Gone", None)]).is_err(), "a subset that is not there");
        db.execute(vec![Op::CreatePrivateSubset {
            user: "Admin".into(),
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: "Mine".into(),
            expression: None,
            elements: names(&["Total", "North"]),
        }])
        .unwrap();
        let private = |elements: &[&str]| Op::RemovePrivateSubsetElements {
            user: "Admin".into(),
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: "Mine".into(),
            elements: Some(names(elements)),
        };
        db.execute(vec![private(&["Total"])]).unwrap();
        assert!(db.execute(vec![private(&["South"])]).is_err(), "an element it does not list");
        let axis = |d: &str| ViewAxis {
            dimension: d.into(),
            hierarchy: d.into(),
            subset: SubsetRef::Expression(format!("{{[{d}].[{d}].Members}}")),
        };
        let native = NativeView {
            columns: vec![axis("Month")],
            rows: vec![axis("Region")],
            titles: Vec::new(),
            suppress_empty_columns: false,
            suppress_empty_rows: false,
            format_string: String::new(),
            extract: Default::default(),
        };
        db.execute(vec![
            Op::CreateView { cube: "Sales".into(), view: View { name: "V".into(), kind: ViewKind::Native(native) } },
            Op::CreateView {
                cube: "Sales".into(),
                view: View {
                    name: "Q".into(),
                    kind: ViewKind::Mdx { mdx: "SELECT {[Measure].[Sales]} ON 0 FROM [Sales]".into() },
                },
            },
        ])
        .unwrap();
        let patch = |name: &str, patch: ViewPatch| Op::PatchView { cube: "Sales".into(), name: name.into(), patch };
        db.execute(vec![patch("V", ViewPatch { suppress_empty_rows: Some(true), ..Default::default() })]).unwrap();
        db.execute(vec![patch("V", ViewPatch { suppress_empty_columns: Some(true), ..Default::default() })]).unwrap();
        db.execute(vec![patch("v", ViewPatch { format_string: Some("0.0".into()), ..Default::default() })]).unwrap();
        assert!(
            db.execute(vec![patch(
                "V",
                ViewPatch { columns: Some(Vec::new()), rows: Some(Vec::new()), ..Default::default() }
            )])
            .is_err(),
            "a view left with no axis"
        );
        assert!(
            db.execute(vec![patch("V", ViewPatch { rows: Some(vec![axis("Nothing")]), ..Default::default() })])
                .is_err(),
            "an axis of a dimension the cube does not have"
        );
        assert!(
            db.execute(vec![patch("Q", ViewPatch { suppress_empty_rows: Some(true), ..Default::default() })]).is_err(),
            "axes of an MDX view"
        );
        assert!(db.execute(vec![patch("None", ViewPatch::default())]).is_err(), "a view that is not there");
        let mdx = "SELECT {[Measure].[Units]} ON 0 FROM [Sales]";
        db.execute(vec![patch("Q", ViewPatch { mdx: Some(mdx.into()), ..Default::default() })]).unwrap();
        check(&db);
    }
    let db = Database::open(cfg(dir.path())).unwrap();
    check(&db);
}

/// A user's private view changed in parts: each change puts its parts into
/// the view as it is then (parts changed before stay), only that user's view
/// of the name changes, and a view the user does not have is refused (as is
/// one made again under a name the user's views have). Read
/// back the same from the log.
#[test]
fn a_private_view_is_changed_in_parts() {
    use saltydb_core::view::{NativeView, SubsetRef, View, ViewAxis, ViewKind, ViewPatch};
    let dir = tempfile::tempdir().unwrap();
    let check = |db: &Database| {
        let m = db.model();
        let c = m.cube("Sales").unwrap();
        let ViewKind::Native(n) = &m.private_view("u1", c, "V").unwrap().kind else { panic!("a native view") };
        assert_eq!((n.suppress_empty_rows, n.suppress_empty_columns, n.format_string.as_str()), (true, true, "0.0"));
        let ViewKind::Native(n) = &m.private_view("u2", c, "V").unwrap().kind else { panic!("a native view") };
        assert_eq!((n.suppress_empty_rows, n.suppress_empty_columns, n.format_string.as_str()), (false, false, ""));
    };
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        build_sales(&db);
        let axis = |d: &str| ViewAxis {
            dimension: d.into(),
            hierarchy: d.into(),
            subset: SubsetRef::Expression(format!("{{[{d}].[{d}].Members}}")),
        };
        let view = View {
            name: "V".into(),
            kind: ViewKind::Native(NativeView {
                columns: vec![axis("Month")],
                rows: vec![axis("Region")],
                titles: Vec::new(),
                suppress_empty_columns: false,
                suppress_empty_rows: false,
                format_string: String::new(),
                extract: Default::default(),
            }),
        };
        for user in ["u1", "u2"] {
            db.execute(vec![Op::CreatePrivateView { user: user.into(), cube: "Sales".into(), view: view.clone() }])
                .unwrap();
        }
        let patch = |user: &str, name: &str, patch: ViewPatch| Op::PatchPrivateView {
            user: user.into(),
            cube: "Sales".into(),
            name: name.into(),
            patch,
        };
        db.execute(vec![patch("u1", "V", ViewPatch { suppress_empty_rows: Some(true), ..Default::default() })])
            .unwrap();
        db.execute(vec![patch("u1", "V", ViewPatch { suppress_empty_columns: Some(true), ..Default::default() })])
            .unwrap();
        db.execute(vec![patch("U1", "v", ViewPatch { format_string: Some("0.0".into()), ..Default::default() })])
            .unwrap();
        assert!(db.execute(vec![patch("u3", "V", ViewPatch::default())]).is_err(), "a view the user does not have");
        assert!(
            db.execute(vec![Op::CreatePrivateView { user: "u1".into(), cube: "Sales".into(), view: view.clone() }])
                .is_err(),
            "a name the user's views have"
        );
        assert!(
            db.execute(vec![patch("u1", "V", ViewPatch { rows: Some(vec![axis("Nothing")]), ..Default::default() })])
                .is_err(),
            "an axis of a dimension the cube does not have"
        );
        check(&db);
    }
    let db = Database::open(cfg(dir.path())).unwrap();
    check(&db);
}

/// A log written before views were created only (where a view, public or
/// private, made under a name taken replaced the one there: a private view
/// `PATCH` was sent so) is read back as it was written: the database opens,
/// with the views it replaced with. (Refused on replay, the database did
/// not open.)
#[test]
fn a_log_whose_views_replaced_views_of_their_name_is_read_back() {
    use saltydb_core::view::{View, ViewKind};
    let dir = tempfile::tempdir().unwrap();
    let mdx = |q: &str| View { name: "V".into(), kind: ViewKind::Mdx { mdx: q.into() } };
    let (old, new) =
        ("SELECT {[Month].[Month].[Jan]} ON 0 FROM [Sales]", "SELECT {[Month].[Month].[Feb]} ON 0 FROM [Sales]");
    let last = {
        let db = Database::open(cfg(dir.path())).unwrap();
        build_sales(&db);
        db.execute(vec![
            Op::CreateView { cube: "Sales".into(), view: mdx(old) },
            Op::CreatePrivateView { user: "u1".into(), cube: "Sales".into(), view: mdx(old) },
        ])
        .unwrap();
        db.last_lsn()
    };
    // The records as an earlier release logged them.
    let wal = saltydb_core::wal::Wal::open(dir.path(), last + 1, SyncMode::Never, 64 << 20).unwrap();
    wal.append(&[Op::CreateView { cube: "Sales".into(), view: mdx(new) }]).unwrap();
    wal.append(&[Op::CreatePrivateView { user: "u1".into(), cube: "Sales".into(), view: mdx(new) }]).unwrap();
    drop(wal);
    let db = Database::open(cfg(dir.path())).unwrap();
    let m = db.model();
    let c = m.cube("Sales").unwrap();
    let query = |v: &View| match &v.kind {
        ViewKind::Mdx { mdx } => mdx.clone(),
        _ => panic!("an MDX view"),
    };
    assert_eq!(query(&m.view(c, "V").unwrap()), new);
    assert_eq!(query(&m.private_view("u1", c, "V").unwrap()), new);
    // Made now, a view of a taken name is still refused.
    assert!(db.execute(vec![Op::CreateView { cube: "Sales".into(), view: mdx(old) }]).is_err());
}

/// Elements put into a static subset at a place (as a process's
/// `SubsetElementInsert` does) and one listing taken out at a place (its
/// `SubsetElementDelete`) land on the list as it is then: a place past the
/// end is the end, and the listing taken out is the one at the place or,
/// where the list changed, the nearest one (none left: nothing). A view's
/// data source settings change alone, and a change that leaves out the
/// view's elements that are no more takes it where one naming them is
/// refused. All read back the same from the log.
#[test]
fn subset_changes_at_a_place_and_view_source_settings_land_on_the_object_as_it_is() {
    use saltydb_core::view::{NativeView, SubsetRef, View, ViewAxis, ViewKind, ViewPatch};
    let dir = tempfile::tempdir().unwrap();
    let check = |db: &Database| {
        let m = db.model();
        let h = m.dimension("Region").unwrap().default_hierarchy().unwrap();
        assert_eq!(h.subset("Pick").unwrap().elements, ["South", "North"]);
        let c = m.cube("Sales").unwrap();
        let ViewKind::Native(n) = &m.view(c, "V").unwrap().kind else { panic!("a native view") };
        let x = n.extract;
        assert_eq!(
            (x.skip_zeroes, x.skip_calcs, x.skip_rule_values, x.skip_consolidated_strings),
            (false, true, true, true)
        );
        assert!(n.suppress_empty_rows);
        assert_eq!(n.rows[0].subset, SubsetRef::Elements(vec!["North".into()]));
    };
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        build_sales(&db);
        let names = |l: &[&str]| l.iter().map(|e| e.to_string()).collect::<Vec<_>>();
        let add = |elements: &[&str], at: Option<usize>| Op::AddSubsetElements {
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: "Pick".into(),
            elements: names(elements),
            at,
        };
        let remove = |elements: Option<&[&str]>, at: Option<usize>| Op::RemoveSubsetElements {
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: "Pick".into(),
            elements: elements.map(names),
            at,
        };
        let pick = |db: &Database| {
            let m = db.model();
            m.dimension("Region").unwrap().default_hierarchy().unwrap().subset("Pick").unwrap().elements.clone()
        };
        db.execute(vec![Op::CreateSubset {
            dimension: "Region".into(),
            hierarchy: "Region".into(),
            name: "Pick".into(),
            expression: None,
            elements: names(&["North", "South"]),
        }])
        .unwrap();
        db.execute(vec![add(&["Total"], Some(1))]).unwrap();
        assert_eq!(pick(&db), ["North", "Total", "South"]);
        db.execute(vec![add(&["North"], Some(99))]).unwrap();
        db.execute(vec![add(&["South"], Some(0))]).unwrap();
        assert_eq!(pick(&db), ["South", "North", "Total", "South", "North"]);
        db.execute(vec![remove(Some(&["North"]), Some(4))]).unwrap();
        assert_eq!(pick(&db), ["South", "North", "Total", "South"]);
        // (Listed at 0 and 3: the one nearer 2 goes.)
        db.execute(vec![remove(Some(&["south"]), Some(2))]).unwrap();
        assert_eq!(pick(&db), ["South", "North", "Total"]);
        db.execute(vec![remove(Some(&["Total"]), Some(0))]).unwrap();
        // (Taken out meanwhile: nothing to take.)
        db.execute(vec![remove(Some(&["Total"]), Some(0))]).unwrap();
        assert_eq!(pick(&db), ["South", "North"]);
        assert!(db.execute(vec![remove(Some(&["South", "North"]), Some(0))]).is_err(), "two at one place");
        assert!(db.execute(vec![remove(None, Some(0))]).is_err(), "all at one place");
        assert!(db.execute(vec![add(&["Nowhere"], Some(0))]).is_err(), "an element that is not there");
        db.execute(vec![crate::add("Region", "Temp", ElementType::Numeric)]).unwrap();
        let axis = |d: &str, subset: SubsetRef| ViewAxis { dimension: d.into(), hierarchy: d.into(), subset };
        let native = NativeView {
            columns: vec![axis("Month", SubsetRef::Expression("{[Month].[Month].Members}".into()))],
            rows: vec![axis("Region", SubsetRef::Elements(names(&["North", "Temp"])))],
            titles: Vec::new(),
            suppress_empty_columns: false,
            suppress_empty_rows: false,
            format_string: String::new(),
            extract: Default::default(),
        };
        db.execute(vec![
            Op::CreateView { cube: "Sales".into(), view: View { name: "V".into(), kind: ViewKind::Native(native) } },
            Op::CreateView {
                cube: "Sales".into(),
                view: View {
                    name: "Q".into(),
                    kind: ViewKind::Mdx { mdx: "SELECT {[Measure].[Sales]} ON 0 FROM [Sales]".into() },
                },
            },
        ])
        .unwrap();
        let patch = |name: &str, patch: ViewPatch| Op::PatchView { cube: "Sales".into(), name: name.into(), patch };
        db.execute(vec![patch("V", ViewPatch { skip_zeroes: Some(false), ..Default::default() })]).unwrap();
        db.execute(vec![patch("V", ViewPatch { skip_rule_values: Some(true), ..Default::default() })]).unwrap();
        db.execute(vec![patch("V", ViewPatch { skip_consolidated_strings: Some(true), ..Default::default() })])
            .unwrap();
        db.execute(vec![patch("V", ViewPatch { skip_calcs: Some(true), ..Default::default() })]).unwrap();
        assert!(
            db.execute(vec![patch("Q", ViewPatch { skip_zeroes: Some(false), ..Default::default() })]).is_err(),
            "source settings of an MDX view"
        );
        db.execute(vec![Op::DeleteElement {
            dimension: "Region".into(),
            hierarchy: String::new(),
            name: "Temp".into(),
        }])
        .unwrap();
        let rows = || ViewPatch { suppress_empty_rows: Some(true), ..Default::default() };
        assert!(db.execute(vec![patch("V", rows())]).is_err(), "a view naming an element that is no more");
        db.execute(vec![patch("V", ViewPatch { drop_missing: true, ..rows() })]).unwrap();
        check(&db);
    }
    let db = Database::open(cfg(dir.path())).unwrap();
    check(&db);
}
