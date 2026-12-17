//! What a process holds in memory while it writes cells (a measurement,
//! run with `--ignored --nocapture`). In a file of its own: it counts every
//! allocation of the test binary.

use saltydb_core::name_prefix;

use saltydb_core::config::{DatabaseConfig, SyncMode};
use saltydb_core::ops::Op;
use saltydb_core::Database;
use saltydb_ti as ti;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Taken by the tests that assert on what is held at most, which they
/// read from one counter: one at a time.
static MEASURING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A process writing a million cells one by one: the most it holds beyond
/// what was allocated before it started, per cell.
#[test]
#[ignore = "memory measurement"]
fn memory_per_cell_written() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (name, prefix, count) in [("R", "r", 2000), ("C", "c", 500)] {
        ops.push(Op::CreateDimension { name: name.into() });
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{prefix}{i}"),
                element_type: saltydb_core::ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
    db.execute(ops).unwrap();
    let env = ti::Env {
        file_root: dir.path().to_path_buf(),
        user: "admin".into(),
        max_depth: 16,
        security_access: true,
        hash_password: None,
        verify_password: None,
        sandbox: None,
        hooks: None,
        allow_commands: true,
        commands_inherit_environment: true,
        files_anywhere: true,
        refuse: None,
    };
    let n = 1_000_000;
    for (label, call) in [("CellPutN", "CellPutN(i + 1,"), ("CellIncrementN", "CellIncrementN(1,")] {
        let mut p = ti::Process::new("Load");
        p.prolog = format!(
            "i = 0; WHILE(i < {n}); {call} 'Grid', 'r' | NumberToString(INT(i / 500)), 'c' | NumberToString(MOD(i, 500))); i = i + 1; END;"
        );
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let t = std::time::Instant::now();
        let out = ti::execute_definition(&db, &p, &[], &env).unwrap();
        let peak = PEAK.load(Ordering::Relaxed) - before;
        println!(
            "{label}: {n} cells in {:?}, {:?}; peak {} MB over the start, {} bytes per cell",
            t.elapsed(),
            out.status,
            peak >> 20,
            peak / n
        );
    }
}

/// A process reading a text file of a million records, and one reading a
/// view of a million cells: the most each holds beyond what was allocated
/// before it started, and how long it takes.
#[test]
#[ignore = "memory measurement"]
fn memory_of_data_sources() {
    use saltydb_ti::{DataSource, SourceValue, VarKind, Variable};
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (name, prefix, count) in [("R", "r", 2000), ("C", "c", 500)] {
        ops.push(Op::CreateDimension { name: name.into() });
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{prefix}{i}"),
                element_type: saltydb_core::ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
    db.execute(ops).unwrap();
    let env = ti::Env {
        file_root: dir.path().to_path_buf(),
        user: "admin".into(),
        max_depth: 16,
        security_access: true,
        hash_password: None,
        verify_password: None,
        sandbox: None,
        hooks: None,
        allow_commands: true,
        commands_inherit_environment: true,
        files_anywhere: true,
        refuse: None,
    };
    let n = 1_000_000usize;
    let mut text = String::with_capacity(n * 24);
    for i in 0..n {
        text.push_str(&format!("r{},c{},{}.5,\"note {}\"\r\n", i / 500, i % 500, i, i % 97));
    }
    let file_bytes = text.len();
    std::fs::write(dir.path().join("in.csv"), text).unwrap();
    let var = |name: &str, kind, position| Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 };
    let measure = |label: &str, p: &ti::Process| {
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let t = std::time::Instant::now();
        let out = ti::execute_definition(&db, p, &[], &env).unwrap();
        let peak = PEAK.load(Ordering::Relaxed) - before;
        println!("{label}: {n} records in {:?}, {:?}; peak {} MB over the start", t.elapsed(), out.status, peak >> 20);
    };
    // The file, counted only.
    let mut p = ti::Process::new("Read");
    p.data_source = DataSource {
        kind: "ASCII".into(),
        properties: vec![("dataSourceNameForServer".into(), SourceValue::Text("in.csv".into()))],
    };
    p.variables = vec![
        var("vR", VarKind::String, 1),
        var("vC", VarKind::String, 2),
        var("vN", VarKind::Numeric, 3),
        var("vS", VarKind::String, 4),
    ];
    p.prolog = "n = 0; t = 0;".into();
    p.data = "n = n + 1; t = t + vN;".into();
    println!("a text file of {} MB", file_bytes >> 20);
    measure("text source, counted", &p);
    // The file, loaded into the cube.
    p.data = "CellPutN(vN, 'Grid', vR, vC);".into();
    measure("text source, loaded", &p);
    // The cube's cells through a view of all of it.
    let mut p = ti::Process::new("Export");
    p.prolog = "ViewCreate('Grid', 'all'); ViewExtractSkipZeroesSet('Grid', 'all', 1); n = 0; t = 0;".into();
    p.data_source = DataSource {
        kind: concat!(name_prefix!(), "CubeView").into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text("Grid".into())),
            ("view".into(), SourceValue::Text("all".into())),
        ],
    };
    p.variables = vec![var("vR", VarKind::String, 1), var("vC", VarKind::String, 2), var("vN", VarKind::Numeric, 3)];
    p.data = "n = n + 1; t = t + vN;".into();
    measure("view source, counted", &p);
    // The same with zeros kept: the view's combinations walked.
    p.prolog = "ViewCreate('Grid', 'zeros'); ViewExtractSkipZeroesSet('Grid', 'zeros', 0); n = 0; t = 0;".into();
    p.data_source.properties[1].1 = SourceValue::Text("zeros".into());
    measure("view source, zeros kept (walked)", &p);
}

/// A rule consolidation read again after every write: what the engine's
/// caches hold after many rounds (each write makes a new version of the
/// data, and the sets of non-zero cells are cached by version).
#[test]
#[ignore = "memory measurement"]
fn memory_of_rule_caches_under_writes() {
    use saltydb_core::{CellValue, CellWrite, ElementType};
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for d in ["A", "B"] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(Op::AddElement {
            dimension: d.into(),
            hierarchy: String::new(),
            name: "All".into(),
            element_type: ElementType::Consolidated,
        });
        for i in 0..700 {
            ops.push(Op::AddElement {
                dimension: d.into(),
                hierarchy: String::new(),
                name: format!("{d}{i}"),
                element_type: ElementType::Numeric,
            });
            ops.push(Op::AddEdge {
                dimension: d.into(),
                hierarchy: String::new(),
                parent: "All".into(),
                child: format!("{d}{i}"),
                weight: 1.0,
            });
        }
    }
    ops.push(Op::CreateDimension { name: "M".into() });
    for m in ["Units", "Price", "Revenue"] {
        ops.push(Op::AddElement {
            dimension: "M".into(),
            hierarchy: String::new(),
            name: m.into(),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into(), "M".into()] });
    ops.push(Op::CreateDimension { name: "PM".into() });
    ops.push(Op::AddElement {
        dimension: "PM".into(),
        hierarchy: String::new(),
        name: "Rate".into(),
        element_type: ElementType::Numeric,
    });
    ops.push(Op::CreateCube { name: "Rates".into(), dimensions: vec!["A".into(), "PM".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap().clone();
    let at = |a: usize, b: usize, m: &str| {
        model.resolve(&cube, &[format!("A{a}").as_str().into(), format!("B{b}").as_str().into(), m.into()]).unwrap()
    };
    let mut cells = Vec::new();
    for a in 0..700 {
        for b in (a % 2..700).step_by(2) {
            cells.push(CellWrite { coords: at(a, b, "Units"), value: CellValue::Number((a + b) as f64 + 1.0) });
            cells.push(CellWrite { coords: at(a, b, "Price"), value: CellValue::Number(2.0) });
        }
    }
    let stored = cells.len();
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Big".into(),
        rules: Some("['Revenue'] = N: ['Units'] * DB('Rates', !A, 'Rate');\n".into()),
    }])
    .unwrap();
    for a in (0..700).step_by(2) {
        db.write_cell("Rates", &[format!("A{a}").as_str().into(), "Rate".into()], 1.5).unwrap();
    }
    let total = || db.read_cell("Big", &["All".into(), "All".into(), "Revenue".into()]).unwrap().as_number().unwrap();
    total();
    let before = LIVE.load(Ordering::Relaxed);
    let t = std::time::Instant::now();
    let rounds = 300;
    for round in 0..rounds {
        // A cell that was empty: the set of non-zero cells grows.
        // A rate that was empty: the cells of its row become non-zero.
        db.write_cell("Rates", &[format!("A{}", 2 * round + 1).as_str().into(), "Rate".into()], 2.0).unwrap();
        total();
        if round == 9 || round == 99 || round + 1 == rounds {
            let held = LIVE.load(Ordering::Relaxed).saturating_sub(before);
            println!(
                "{stored} stored cells, after {} writes each followed by a read: {} MB more held ({:?} per round)",
                round + 1,
                held >> 20,
                t.elapsed() / (round as u32 + 1)
            );
        }
    }
}

/// A view of a million stored cells emptied with `ViewZeroOut`, and a view
/// of a cube with rules read as a data source (a million records, half of
/// them what a rule gives): the most each holds beyond what was allocated
/// before it started, and how long it takes.
#[test]
#[ignore = "memory measurement"]
fn memory_of_zero_out_and_rule_extract() {
    use saltydb_core::{CellValue, CellWrite};
    use saltydb_ti::{DataSource, SourceValue, VarKind, Variable};
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (name, prefix, count) in [("R", "r", 2000), ("C", "c", 500)] {
        ops.push(Op::CreateDimension { name: name.into() });
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{prefix}{i}"),
                element_type: saltydb_core::ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateDimension { name: "K".into() });
    for k in ["held", "given"] {
        ops.push(Op::AddElement {
            dimension: "K".into(),
            hierarchy: String::new(),
            name: k.into(),
            element_type: saltydb_core::ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
    ops.push(Op::CreateCube { name: "Ruled".into(), dimensions: vec!["R".into(), "C".into(), "K".into()] });
    db.execute(ops).unwrap();
    db.execute(vec![Op::SetRules { cube: "Ruled".into(), rules: Some("['given'] = N: ['held'] * 2;\n".into()) }])
        .unwrap();
    let model = db.model();
    let n = 1_000_000usize;
    let grid = model.cube("Grid").unwrap().clone();
    let ruled = model.cube("Ruled").unwrap().clone();
    let (mut plain, mut under) = (Vec::with_capacity(n), Vec::with_capacity(n / 2));
    for i in 0..n {
        let (r, c) = (format!("r{}", i / 500), format!("c{}", i % 500));
        let coords = model.resolve(&grid, &[r.as_str().into(), c.as_str().into()]).unwrap();
        plain.push(CellWrite { coords, value: CellValue::Number(i as f64 + 1.0) });
        if i % 2 == 0 {
            let coords = model.resolve(&ruled, &[r.as_str().into(), c.as_str().into(), "held".into()]).unwrap();
            under.push(CellWrite { coords, value: CellValue::Number(i as f64 + 1.0) });
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Grid".into(), cells: plain }]).unwrap();
    db.execute(vec![Op::WriteCells { cube: "Ruled".into(), cells: under }]).unwrap();
    let env = ti::Env {
        file_root: dir.path().to_path_buf(),
        user: "admin".into(),
        max_depth: 16,
        security_access: true,
        hash_password: None,
        verify_password: None,
        sandbox: None,
        hooks: None,
        allow_commands: true,
        commands_inherit_environment: true,
        files_anywhere: true,
        refuse: None,
    };
    let measure = |label: &str, p: &ti::Process| {
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let t = std::time::Instant::now();
        let out = ti::execute_definition(&db, p, &[], &env).unwrap();
        let peak = PEAK.load(Ordering::Relaxed) - before;
        println!(
            "{label}: {n} cells in {:?}, {:?}; peak {} MB over the start, {} bytes per cell",
            t.elapsed(),
            out.status,
            peak >> 20,
            peak / n
        );
    };
    let var = |name: &str, kind, position| Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 };
    let mut p = ti::Process::new("Export");
    p.prolog = "ViewCreate('Ruled', 'all'); n = 0; t = 0;".into();
    p.data_source = DataSource {
        kind: concat!(name_prefix!(), "CubeView").into(),
        properties: vec![
            ("dataSourceNameForServer".into(), SourceValue::Text("Ruled".into())),
            ("view".into(), SourceValue::Text("all".into())),
        ],
    };
    p.variables = vec![
        var("vR", VarKind::String, 1),
        var("vC", VarKind::String, 2),
        var("vK", VarKind::String, 3),
        var("vN", VarKind::Numeric, 4),
    ];
    p.data = "n = n + 1; t = t + vN;".into();
    p.epilog = "IF(n <> 1000000); ProcessError; ENDIF;".into();
    measure("view of a cube with rules, counted", &p);
    let mut p = ti::Process::new("Clear");
    p.prolog = "ViewCreate('Grid', 'all'); ViewZeroOut('Grid', 'all');".into();
    measure("ViewZeroOut", &p);
    assert_eq!(db.model().cube("Grid").unwrap().stored_cells().0, 0);
}

/// A million stored cells written to zero in one transaction, as
/// `ViewZeroOut` does: what the list of writes, the staging and the
/// commit each hold at most; alone, and after a change to the model in
/// the same transaction (a view made first, as a process does before it
/// zeroes the view out), when the writes are kept as operations and as
/// effects both.
#[test]
#[ignore = "memory measurement"]
fn memory_of_a_transaction_writing_a_million_zeros() {
    use saltydb_core::{CellValue, CellWrite};
    use std::sync::atomic::Ordering::Relaxed;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (name, prefix, count) in [("R", "r", 2000), ("C", "c", 500)] {
        ops.push(Op::CreateDimension { name: name.into() });
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{prefix}{i}"),
                element_type: saltydb_core::ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let grid = model.cube("Grid").unwrap().clone();
    let n = 1_000_000usize;
    let coords: Vec<Vec<saltydb_core::ElementId>> = (0..n)
        .map(|i| {
            let (r, c) = (format!("r{}", i / 500), format!("c{}", i % 500));
            model.resolve(&grid, &[r.as_str().into(), c.as_str().into()]).unwrap()
        })
        .collect();
    drop((model, grid));
    let cells = coords
        .iter()
        .enumerate()
        .map(|(i, k)| CellWrite { coords: k.clone(), value: CellValue::Number(i as f64 + 1.0) });
    db.execute(vec![Op::WriteCells { cube: "Grid".into(), cells: cells.collect() }]).unwrap();
    let mb = |b: usize| b >> 20;
    for with_view in [false, true] {
        let start = LIVE.load(Relaxed);
        PEAK.store(start, Relaxed);
        let writes: Vec<CellWrite> =
            coords.iter().map(|k| CellWrite { coords: k.clone(), value: CellValue::Number(0.0) }).collect();
        let listed = LIVE.load(Relaxed) - start;
        let mut t = db.begin();
        if with_view {
            let view = saltydb_core::view::View {
                name: "all".into(),
                kind: saltydb_core::view::ViewKind::Native(saltydb_core::view::NativeView {
                    columns: Vec::new(),
                    rows: Vec::new(),
                    titles: Vec::new(),
                    suppress_empty_columns: false,
                    suppress_empty_rows: false,
                    format_string: String::new(),
                    extract: saltydb_core::view::ViewExtract::default(),
                }),
            };
            t.execute(vec![Op::CreateView { cube: "Grid".into(), view }]).unwrap();
        }
        let before = LIVE.load(Relaxed);
        PEAK.store(before, Relaxed);
        t.execute(vec![Op::WriteCells { cube: "Grid".into(), cells: writes }]).unwrap();
        let staging = PEAK.load(Relaxed) - before;
        let staged = LIVE.load(Relaxed) - start;
        let before = LIVE.load(Relaxed);
        PEAK.store(before, Relaxed);
        t.commit().unwrap();
        println!(
            "{}: the list of writes {} MB; staging {} MB at most over it, {} MB held once staged; the commit {} MB at most over that ({} MB over the start)",
            if with_view { "after a model change" } else { "alone" },
            mb(listed),
            mb(staging),
            mb(staged),
            mb(PEAK.load(Relaxed) - before),
            mb(PEAK.load(Relaxed) - start)
        );
        assert_eq!(db.model().cube("Grid").unwrap().stored_cells().0, 0);
        // (Written again for the next round.)
        let cells = coords.iter().map(|k| CellWrite { coords: k.clone(), value: CellValue::Number(1.0) }).collect();
        db.execute(vec![Op::WriteCells { cube: "Grid".into(), cells }]).unwrap();
    }
}

/// What one write costs beside a reader in a cube of string cells, and
/// what reading a total costs inside a transaction that has written many
/// cells: neither copies the cells there are.
#[test]
#[ignore = "memory measurement"]
fn memory_of_copies_for_readers() {
    use saltydb_core::ops::CellWrite;
    use saltydb_core::{CellValue, ElementType};
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (name, prefix, count) in [("R", "r", 2000), ("C", "c", 1000)] {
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
    for (name, prefix, count) in [("R", "r", 2000), ("C", "c", 1000)] {
        ops.push(Op::AddElement {
            dimension: name.into(),
            hierarchy: String::new(),
            name: "All".into(),
            element_type: ElementType::Consolidated,
        });
        for i in 0..count {
            ops.push(Op::AddEdge {
                dimension: name.into(),
                hierarchy: String::new(),
                parent: "All".into(),
                child: format!("{prefix}{i}"),
                weight: 1.0,
            });
        }
    }
    ops.push(Op::CreateDimension { name: "Kind".into() });
    ops.push(Op::AddElement {
        dimension: "Kind".into(),
        hierarchy: String::new(),
        name: "Note".into(),
        element_type: ElementType::String,
    });
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
    ops.push(Op::CreateCube { name: "Notes".into(), dimensions: vec!["R".into(), "C".into(), "Kind".into()] });
    db.execute(ops).unwrap();
    let m = db.model();
    let (grid, notes) = (m.cube("Grid").unwrap().clone(), m.cube("Notes").unwrap().clone());
    let g0 = m.resolve(&grid, &["r0".into(), "c0".into()]).unwrap();
    let n0 = m.resolve(&notes, &["r0".into(), "c0".into(), "Note".into()]).unwrap();
    let all = m.resolve(&grid, &["All".into(), "All".into()]).unwrap();
    drop(m);
    let cost = |what: &str, f: &mut dyn FnMut()| {
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let t = std::time::Instant::now();
        f();
        println!("{what}: {:.2} MB at most, {:?}", (PEAK.load(Ordering::Relaxed) - before) as f64 / 1e6, t.elapsed());
    };

    // Two million strings; a value in ten is its own, the others are few.
    let before = LIVE.load(Ordering::Relaxed);
    for r in 0..2000u32 {
        let cells = (0..1000u32)
            .map(|c| CellWrite {
                coords: vec![n0[0] + r, n0[1] + c, n0[2]],
                value: CellValue::String(if c % 10 == 0 {
                    format!("note {r} on {c}")
                } else {
                    format!("state {}", c % 7)
                }),
            })
            .collect();
        db.execute(vec![Op::WriteCells { cube: "Notes".into(), cells }]).unwrap();
    }
    println!("2,000,000 string cells: {:.1} B each", (LIVE.load(Ordering::Relaxed) - before) as f64 / 2e6);
    // (A checkpoint under way holds a copy of every store: what a snapshot
    // of a large cube holds too.)
    let write = |c: u32| Op::WriteCells {
        cube: "Notes".into(),
        cells: vec![CellWrite { coords: vec![n0[0] + 3, n0[1] + c, n0[2]], value: CellValue::String("new".into()) }],
    };
    std::thread::scope(|s| {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (ready, started) = std::sync::mpsc::channel::<()>();
        let db = &db;
        s.spawn(move || {
            ready.send(()).unwrap();
            db.checkpoint().unwrap();
            drop(wait);
        });
        started.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        cost("a string written beside a checkpoint (its own memory included)", &mut || {
            db.execute(vec![write(5)]).unwrap();
        });
        drop(go);
    });

    // A transaction that has written two million cells reads totals.
    let mut t = db.begin();
    for r in 0..2000u32 {
        let cells = (0..1000u32)
            .map(|c| CellWrite { coords: vec![g0[0] + r, g0[1] + c], value: CellValue::Number(f64::from(r + c)) })
            .collect();
        t.execute(vec![Op::WriteCells { cube: "Grid".into(), cells }]).unwrap();
    }
    cost("the total read in a transaction of 2,000,000 cells", &mut || {
        let m = t.model();
        let sum = m.read_cell(m.cube("Grid").unwrap(), &all).unwrap().as_number().unwrap();
        // (2000 rows of 0..999, and 1000 columns of 0..1999.)
        assert_eq!(sum, 2000.0 * 499_500.0 + 1000.0 * 1_999_000.0);
    });
    t.commit().unwrap();
}

/// What the rows of a long axis take: 400,000 tuples of two members.
#[test]
#[ignore = "memory measurement"]
fn memory_of_a_long_axis() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (name, prefix, count) in [("R", "row", 4000), ("C", "column", 100), ("M", "measure", 2)] {
        ops.push(Op::CreateDimension { name: name.into() });
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{prefix} {i}"),
                element_type: saltydb_core::ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into(), "M".into()] });
    db.execute(ops).unwrap();
    let q = saltydb_core::mdx::parse_query(
        "SELECT {[M].[M].[measure 0]} ON 0, {[R].[R].Members} * {[C].[C].Members} ON 1 FROM [Grid]",
    )
    .unwrap();
    for _ in 0..2 {
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let t = std::time::Instant::now();
        let r = saltydb_core::mdx::execute(
            &db.model(),
            &q,
            saltydb_core::mdx::MdxOptions::default(),
            &saltydb_core::mdx::AllowAll,
        )
        .unwrap();
        let took = t.elapsed();
        let rows = r.axes[1].tuples.len() as f64;
        println!(
            "{rows} rows of two members: {:.1} B a row held, {:.1} B a row at most, in {took:?}",
            (LIVE.load(Ordering::Relaxed) - before) as f64 / rows,
            (PEAK.load(Ordering::Relaxed) - before) as f64 / rows
        );
    }
}

/// What totals over every leaf of a rule hold while they are worked out
/// cold: every year by every version at the top of a cube of 1.4 million
/// local-currency cells, read in another currency through a rate per year
/// and unit, one line of it taken from the totals of a second cube.
/// (Measured over HTTP on a migrated model: such a grid of 80 totals of a
/// ledger, 6.9 million rule leaves and 20 million candidate keys listed for
/// its 76 statements, raised the server's peak working set from 560 MB to
/// 3.4 GB for a moment, where the reference server's peak stayed at 2.8 GB;
/// it took 6.6 s against 16 s there. This shape holds 64 bytes a leaf at
/// most: what the migrated model holds beyond it is not reproduced here.)
#[test]
#[ignore = "memory measurement"]
fn memory_of_totals_over_every_rule_leaf() {
    use saltydb_core::{CellValue, CellWrite, ElementType};
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let add = |d: &str, n: &str, t| Op::AddElement {
        dimension: d.into(),
        hierarchy: String::new(),
        name: n.into(),
        element_type: t,
    };
    let edge = |d: &str, p: &str, n: &str| Op::AddEdge {
        dimension: d.into(),
        hierarchy: String::new(),
        parent: p.into(),
        child: n.into(),
        weight: 1.0,
    };
    let mut ops = Vec::new();
    let sizes = [
        ("Season", "All Seasons", 7),
        ("Draft", "All Drafts", 4),
        ("Unit", "All Units", 200),
        ("Line", "Net", 250),
        ("Item", "All Items", 2000),
    ];
    for (d, top, n) in sizes {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, top, ElementType::Consolidated));
        for i in 0..n {
            let leaf = format!("{d} {i}");
            ops.push(add(d, &leaf, ElementType::Numeric));
            ops.push(edge(d, top, &leaf));
        }
    }
    ops.push(Op::CreateDimension { name: "Coin".into() });
    for m in ["Local", "Common"] {
        ops.push(add("Coin", m, ElementType::Numeric));
    }
    ops.push(Op::CreateCube {
        name: "Ledger".into(),
        dimensions: vec!["Season".into(), "Draft".into(), "Unit".into(), "Line".into(), "Coin".into()],
    });
    ops.push(Op::CreateCube { name: "Rate".into(), dimensions: vec!["Season".into(), "Unit".into()] });
    ops.push(Op::CreateDimension { name: "Gauge".into() });
    for m in ["Qty", "Worth"] {
        ops.push(add("Gauge", m, ElementType::Numeric));
    }
    // A cube of trade whose totals per unit one ledger line takes, as a
    // ledger takes its sales lines from a sales cube.
    ops.push(Op::CreateCube {
        name: "Trade".into(),
        dimensions: vec!["Season".into(), "Draft".into(), "Unit".into(), "Item".into(), "Gauge".into()],
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let ledger = model.cube("Ledger").unwrap();
    let rate = model.cube("Rate").unwrap();
    let trade = model.cube("Trade").unwrap();
    let mut traded = Vec::new();
    for s in 0..7 {
        for v in 0..4 {
            for u in 0..200 {
                for i in (u % 40..2000).step_by(40) {
                    let key = [
                        format!("Season {s}").as_str().into(),
                        format!("Draft {v}").as_str().into(),
                        format!("Unit {u}").as_str().into(),
                        format!("Item {i}").as_str().into(),
                        "Qty".into(),
                    ];
                    traded.push(CellWrite {
                        coords: model.resolve(trade, &key).unwrap(),
                        value: CellValue::Number(((s + v + u + i) % 13 + 1) as f64),
                    });
                }
            }
        }
    }
    let mut rates = Vec::new();
    for s in 0..7 {
        for u in 0..200 {
            rates.push(CellWrite {
                coords: model
                    .resolve(rate, &[format!("Season {s}").as_str().into(), format!("Unit {u}").as_str().into()])
                    .unwrap(),
                value: CellValue::Number(1.0 + ((s + u) % 9) as f64 / 10.0),
            });
        }
    }
    let mut cells = Vec::new();
    for s in 0..7 {
        for v in 0..4 {
            for u in 0..200 {
                for l in 0..250 {
                    let key = [
                        format!("Season {s}").as_str().into(),
                        format!("Draft {v}").as_str().into(),
                        format!("Unit {u}").as_str().into(),
                        format!("Line {l}").as_str().into(),
                        "Local".into(),
                    ];
                    cells.push(CellWrite {
                        coords: model.resolve(ledger, &key).unwrap(),
                        value: CellValue::Number(((s * 7 + v * 3 + u + l) % 101) as f64 - 50.0),
                    });
                }
            }
        }
    }
    let stored = cells.len() + traded.len();
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Rate".into(), cells: rates }]).unwrap();
    for (cube, cells) in [("Ledger", cells), ("Trade", traded)] {
        for chunk in cells.chunks(200_000) {
            db.execute(vec![Op::WriteCells { cube: cube.into(), cells: chunk.to_vec() }]).unwrap();
        }
    }
    db.execute(vec![Op::SetRules { cube: "Trade".into(), rules: Some("['Worth'] = N: ['Qty'] * 2.5;\n".into()) }])
        .unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Ledger".into(),
        rules: Some(
            "['Line 0', 'Local'] = N: DB('Trade', !Season, !Draft, !Unit, 'All Items', 'Worth');
['Common'] = N: ['Local'] * DB('Rate', !Season, !Unit);\n"
                .into(),
        ),
    }])
    .unwrap();
    let q = saltydb_core::mdx::parse_query(concat!(
        "SELECT {",
        name_prefix!(),
        "SUBSETALL([Draft].[Draft])} ON 0, {",
        name_prefix!(),
        "SUBSETALL([Season].[Season])} ON 1 FROM [Ledger] \
         WHERE ([Unit].[Unit].[All Units], [Line].[Line].[Net], [Coin].[Coin].[Common])"
    ))
    .unwrap();
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let t = std::time::Instant::now();
    let r = saltydb_core::mdx::execute(
        &db.model(),
        &q,
        saltydb_core::mdx::MdxOptions::default(),
        &saltydb_core::mdx::AllowAll,
    )
    .unwrap();
    let took = t.elapsed();
    let peak = PEAK.load(Ordering::Relaxed) - before;
    println!(
        "{} totals over {stored} rule leaves, cold: peak {} MB over the start, {} bytes per leaf, held after {} MB, in {took:?}",
        r.cells.len(),
        peak >> 20,
        peak / stored,
        LIVE.load(Ordering::Relaxed).saturating_sub(before) >> 20
    );
}

/// What a large dimension holds per element: 200,000 leaves, named as
/// people name them (capitals and a space), under 2,000 groups in each of
/// two hierarchies (memory audit 12).
#[test]
#[ignore = "memory measurement"]
fn memory_of_a_large_dimension() {
    use saltydb_core::{Dimension, ElementType};
    const LEAVES: usize = 200_000;
    const GROUPS: usize = 2_000;
    let before = LIVE.load(Ordering::Relaxed);
    let t = std::time::Instant::now();
    let mut d = Dimension::new("Berth").unwrap();
    d.add_hierarchy("By Quay").unwrap();
    for h in ["Berth", "By Quay"] {
        for g in 0..GROUPS {
            d.add_element(h, &format!("{h} Group {g:05}"), ElementType::Consolidated).unwrap();
        }
        for i in 0..LEAVES {
            let leaf = format!("Mooring {i:07}");
            d.add_element(h, &leaf, ElementType::Numeric).unwrap();
            let group = if h == "Berth" { i % GROUPS } else { i * 7 % GROUPS };
            d.add_edge(h, &format!("{h} Group {group:05}"), &leaf, 1.0).unwrap();
        }
    }
    let took = t.elapsed();
    let held = LIVE.load(Ordering::Relaxed) - before;
    println!(
        "a dimension of {LEAVES} leaves in two hierarchies: {:.1} B an element held, built in {took:?}",
        held as f64 / LEAVES as f64
    );
    // The leaf lists of every consolidation, as totals ask for them: a total
    // of each hierarchy over its groups (the same leaves in both).
    for h in ["Berth", "By Quay"] {
        d.add_element(h, &format!("{h} All"), ElementType::Consolidated).unwrap();
        for g in 0..GROUPS {
            d.add_edge(h, &format!("{h} All"), &format!("{h} Group {g:05}"), 1.0).unwrap();
        }
    }
    let before = LIVE.load(Ordering::Relaxed);
    let mut entries = 0;
    for h in ["Berth", "By Quay"] {
        for name in std::iter::once(format!("{h} All")).chain((0..GROUPS).map(|g| format!("{h} Group {g:05}"))) {
            entries += d.leaf_weights(d.lookup(h, &name).unwrap()).len();
        }
    }
    let lists = LIVE.load(Ordering::Relaxed) - before;
    println!(
        "leaf lists of every consolidation: {:.1} MB held for {entries} leaves listed ({:.1} MB as pairs of a leaf and a weight)",
        lists as f64 / 1e6,
        (entries * 16) as f64 / 1e6
    );
    drop(d);
}

/// What a checkpoint, and the opening of a database from it, hold beyond
/// the model for a large dimension: 300,000 leaves under groups, each with
/// a text attribute (memory audit 18).
#[test]
#[ignore = "memory measurement"]
fn memory_of_a_checkpoint_of_a_large_dimension() {
    use saltydb_core::{AttrValue, AttributeKind, ElementType};
    const LEAVES: usize = 300_000;
    let dir = tempfile::tempdir().unwrap();
    let config = || {
        let mut c = DatabaseConfig::in_dir("T", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        c
    };
    let db = Database::open(config()).unwrap();
    let mut ops = vec![
        Op::CreateDimension { name: "Berth".into() },
        Op::AddAttribute { dimension: "Berth".into(), name: "Note".into(), kind: AttributeKind::String },
    ];
    for g in 0..LEAVES / 100 {
        ops.push(Op::AddElement {
            dimension: "Berth".into(),
            hierarchy: String::new(),
            name: format!("Berth Group {g:05}"),
            element_type: ElementType::Consolidated,
        });
    }
    for i in 0..LEAVES {
        let leaf = format!("Mooring {i:07}");
        ops.push(Op::AddElement {
            dimension: "Berth".into(),
            hierarchy: String::new(),
            name: leaf.clone(),
            element_type: ElementType::Numeric,
        });
        ops.push(Op::AddEdge {
            dimension: "Berth".into(),
            hierarchy: String::new(),
            parent: format!("Berth Group {:05}", i / 100),
            child: leaf.clone(),
            weight: 1.0,
        });
        ops.push(Op::SetAttribute {
            dimension: "Berth".into(),
            hierarchy: String::new(),
            element: leaf,
            attribute: "Note".into(),
            value: Some(AttrValue::Text(format!("note on mooring {i}"))),
        });
    }
    db.execute(ops).unwrap();
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let t = std::time::Instant::now();
    db.checkpoint().unwrap();
    let (wrote, wrote_in) = (PEAK.load(Ordering::Relaxed) - before, t.elapsed());
    drop(db);
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let t = std::time::Instant::now();
    let db = Database::open(config()).unwrap();
    let (held, at_most) = (LIVE.load(Ordering::Relaxed) - before, PEAK.load(Ordering::Relaxed) - before);
    println!(
        "a checkpoint of a dimension of {LEAVES} leaves: {:.1} MB at most while written ({wrote_in:?}); opened from it in {:?} holding {:.1} MB, {:.1} MB at most",
        wrote as f64 / 1e6,
        t.elapsed(),
        held as f64 / 1e6,
        at_most as f64 / 1e6
    );
    let model = db.model();
    let d = model.dimension("Berth").unwrap();
    let last = d.lookup("Berth", &format!("Mooring {:07}", LEAVES - 1)).unwrap();
    assert_eq!(d.attribute_value("Note", last), Some(&AttrValue::Text(format!("note on mooring {}", LEAVES - 1))));
    assert_eq!(d.leaf_weights(d.lookup("Berth", "Berth Group 00007").unwrap()).len(), 100);
}

/// A grid of every member of one dimension by every member of another,
/// 8.4 million cells, few of them stored: what its result holds a cell.
/// (Measured over HTTP on a migrated model: such a grid of customers by
/// products raised the server's memory by about 2.5 GB, where the
/// reference server streamed it with none.)
#[test]
#[ignore = "memory measurement"]
fn memory_of_a_grid_of_millions_of_cells() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (name, prefix, count) in [("R", "row", 3000), ("C", "column", 2800), ("M", "measure", 1)] {
        ops.push(Op::CreateDimension { name: name.into() });
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{prefix} {i}"),
                element_type: saltydb_core::ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Grid").unwrap();
    let cells: Vec<saltydb_core::CellWrite> = (0..20_000)
        .map(|i| saltydb_core::CellWrite {
            coords: model
                .resolve(
                    cube,
                    &[
                        format!("row {}", i * 7 % 3000).as_str().into(),
                        format!("column {}", i * 13 % 2800).as_str().into(),
                        "measure 0".into(),
                    ],
                )
                .unwrap(),
            value: saltydb_core::CellValue::Number(i as f64 + 1.0),
        })
        .collect();
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Grid".into(), cells }]).unwrap();
    let q = saltydb_core::mdx::parse_query(
        "SELECT {[C].[C].Members} ON 0, {[R].[R].Members} ON 1 FROM [Grid] WHERE ([M].[M].[measure 0])",
    )
    .unwrap();
    for _ in 0..2 {
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let t = std::time::Instant::now();
        let r = saltydb_core::mdx::execute(
            &db.model(),
            &q,
            saltydb_core::mdx::MdxOptions::default(),
            &saltydb_core::mdx::AllowAll,
        )
        .unwrap();
        let took = t.elapsed();
        let n = r.cells.len() as f64;
        println!(
            "{n} cells: {:.1} B a cell held, {:.1} B a cell at most, in {took:?}",
            (LIVE.load(Ordering::Relaxed) - before) as f64 / n,
            (PEAK.load(Ordering::Relaxed) - before) as f64 / n
        );
    }
}

/// A NON EMPTY grid of three million cells, a hundred by a hundred of
/// them kept, read cell by cell (the narrowing from the stored cells off):
/// its blocks are what it holds, not every cell's coordinates and value
/// (172 MB were held until NON EMPTY had seen them all; 71 now).
#[test]
fn a_non_empty_grid_holds_a_block_not_every_cell() {
    let peak = non_empty_grid(
        "SELECT NON EMPTY {[C].[C].Members} ON 0, NON EMPTY {[R].[R].Members} ON 1 FROM [Grid] WHERE ([M].[M].[measure 0])",
        1.0,
        (15, 20),
    );
    assert!(peak < 100 << 20, "{} MB held at most", peak >> 20);
}

/// A NON EMPTY grid no larger than a block (200 rows by 300 columns, a
/// hundred by a hundred kept) is read in one block, its kept cells taken
/// from the cells read with their coordinates and values.
#[test]
fn a_non_empty_grid_of_one_block_keeps_the_cells_read() {
    non_empty_grid(
        "SELECT NON EMPTY {[C].[C].Members} ON 0, NON EMPTY {[R].[R].Members} ON 1 FROM [Grid] WHERE ([M].[M].[measure 0])",
        1.0,
        (2, 3),
    );
}

/// The same grid with a calculated member beside each row: its cells are
/// worked out where they are wanted, not each held before NON EMPTY, and the
/// cells are read in blocks a quarter as large (240 MB were held at most;
/// 151 now).
#[test]
fn a_non_empty_calculated_grid_does_not_hold_every_cell() {
    let peak = non_empty_grid(
        "WITH MEMBER [M].[M].[double] AS [M].[M].[measure 0] * 2 \
         SELECT NON EMPTY {[C].[C].Members} ON 0, NON EMPTY {[R].[R].Members} * {[M].[M].[double]} ON 1 FROM [Grid]",
        2.0,
        (15, 20),
    );
    assert!(peak < 200 << 20, "{} MB held at most", peak >> 20);
}

/// A grid of a hundred times `spread` rows by columns with a hundred
/// rows and columns holding values (each `spread` apart), read with this
/// query (the narrowing from the stored cells off): what it holds at most,
/// its cells checked against what was stored times `factor`.
fn non_empty_grid(mdx: &str, factor: f64, spread: (usize, usize)) -> usize {
    use std::sync::atomic::Ordering::Relaxed;
    let _one = MEASURING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (name, prefix, count) in [("R", "row", 100 * spread.0), ("C", "column", 100 * spread.1), ("M", "measure", 1)] {
        ops.push(Op::CreateDimension { name: name.into() });
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{prefix} {i}"),
                element_type: saltydb_core::ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Grid").unwrap();
    let cells: Vec<saltydb_core::CellWrite> = (0..100)
        .flat_map(|i| (0..100).map(move |j| (i, j)))
        .filter(|(i, j)| i == j || (i * 3 + j) % 7 == 0)
        .map(|(i, j)| saltydb_core::CellWrite {
            coords: model
                .resolve(
                    cube,
                    &[
                        format!("row {}", i * spread.0).as_str().into(),
                        format!("column {}", j * spread.1).as_str().into(),
                        "measure 0".into(),
                    ],
                )
                .unwrap(),
            value: saltydb_core::CellValue::Number((i * 100 + j) as f64 + 0.5),
        })
        .collect();
    let (stored, sum): (usize, f64) = (
        cells.len(),
        cells.iter().map(|c| if let saltydb_core::CellValue::Number(x) = c.value { x } else { 0.0 }).sum(),
    );
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Grid".into(), cells }]).unwrap();
    let q = saltydb_core::mdx::parse_query(mdx).unwrap();
    let sparse_from = saltydb_core::mdx::eval::SPARSE_NON_EMPTY_CELLS.swap(u64::MAX, Relaxed);
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let r = saltydb_core::mdx::execute(
        &db.model(),
        &q,
        saltydb_core::mdx::MdxOptions::default(),
        &saltydb_core::mdx::AllowAll,
    );
    let peak = PEAK.load(Relaxed) - before;
    saltydb_core::mdx::eval::SPARSE_NON_EMPTY_CELLS.store(sparse_from, Relaxed);
    let r = r.unwrap();
    assert_eq!((r.axes[0].tuples.len(), r.axes[1].tuples.len(), r.cells.len()), (100, 100, 10_000));
    // Each kept cell has its own coordinates and value (columns fastest).
    let model = db.model();
    let cube = model.cube("Grid").unwrap();
    let (mut found, mut total) = (0, 0.0);
    for (i, j) in (0..100).flat_map(|i| (0..100).map(move |j| (i, j))) {
        let cell = r.cells.get(i * 100 + j).unwrap();
        let at = model
            .resolve(
                cube,
                &[
                    format!("row {}", i * spread.0).as_str().into(),
                    format!("column {}", j * spread.1).as_str().into(),
                    "measure 0".into(),
                ],
            )
            .unwrap();
        if !cell.calculated {
            assert_eq!(cell.coords.as_deref(), Some(at.as_slice()));
        }
        match cell.value {
            saltydb_core::CellValue::Number(x) if x != 0.0 => {
                assert_eq!(x, ((i * 100 + j) as f64 + 0.5) * factor);
                (found, total) = (found + 1, total + x);
            }
            _ => assert!(cell.is_null),
        }
    }
    assert_eq!((found, total), (stored, sum * factor));
    peak
}

/// A checkpoint writes a sandbox cube's cells from the batches they were
/// written in where no cell is in two of them (one batch, or the pieces a
/// database opened from its image holds): a list of the latest of every
/// cell was made for each cube first (memory audit 18). Where a cell was
/// written twice its latest value is written, the cells of the later
/// batches alone looked up (the latest of every cell was listed first).
#[test]
fn a_checkpoint_writes_sandbox_cells_from_where_they_are() {
    let _one = MEASURING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    use saltydb_core::{CellValue, CellWrite, ElementType};
    let dir = tempfile::tempdir().unwrap();
    let config = || {
        let mut c = DatabaseConfig::in_dir("T", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        c
    };
    let db = Database::open(config()).unwrap();
    let (rows, cols) = (1000u32, 300u32);
    let mut ops = Vec::new();
    for (name, count) in [("Quay", rows), ("Tide", cols)] {
        ops.push(Op::CreateDimension { name: name.into() });
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{name} {i}"),
                element_type: ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Harbour".into(), dimensions: vec!["Quay".into(), "Tide".into()] });
    ops.push(Op::CreateSandbox { owner: "admin".into(), name: "Draft".into() });
    db.execute(ops).unwrap();
    let cells: Vec<CellWrite> = (0..rows)
        .flat_map(|r| (0..cols).map(move |c| CellWrite { coords: vec![r, c], value: CellValue::Number(1.0) }))
        .collect();
    let write = |cells: Vec<CellWrite>| {
        db.execute(vec![Op::SandboxWrite {
            owner: "admin".into(),
            name: "Draft".into(),
            cube: "Harbour".into(),
            cells,
        }])
        .unwrap()
    };
    write(cells);
    let checkpoint = |db: &Database| {
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        db.checkpoint().unwrap();
        PEAK.load(Ordering::Relaxed) - before
    };
    let n = (rows * cols) as usize;
    let peak = checkpoint(&db);
    println!("a checkpoint of a sandbox of {n} cells: {:.1} MB at most", peak as f64 / 1e6);
    assert!(peak < 8 << 20, "{peak} bytes to write a sandbox of {n} cells");
    // Opened from the image (in pieces), and written again.
    drop(db);
    let db = Database::open(config()).unwrap();
    let sandbox = |db: &Database| db.model().sandbox("admin", "Draft").unwrap().clone();
    assert_eq!(sandbox(&db).changed_cells(), n);
    let peak = checkpoint(&db);
    assert!(peak < 8 << 20, "{peak} bytes to write a sandbox of {n} cells opened from an image");
    // A cell written again: its latest value is kept.
    db.execute(vec![Op::SandboxWrite {
        owner: "admin".into(),
        name: "Draft".into(),
        cube: "Harbour".into(),
        cells: vec![CellWrite { coords: vec![7, 9], value: CellValue::Number(5.0) }],
    }])
    .unwrap();
    let peak = checkpoint(&db);
    println!("with a cell written again: {:.1} MB at most", peak as f64 / 1e6);
    assert!(peak < 8 << 20, "{peak} bytes to write a sandbox of {n} cells, one written again");
    drop(db);
    let db = Database::open(config()).unwrap();
    assert_eq!(sandbox(&db).changed_cells(), n);
    let model = db.model();
    let view = model.sandbox("admin", "Draft").unwrap().view(&model);
    let cube = view.cube("Harbour").unwrap();
    assert_eq!(view.read_cell(cube, &[7, 9]).unwrap().as_number(), Some(5.0));
    assert_eq!(view.read_cell(cube, &[7, 10]).unwrap().as_number(), Some(1.0));
}

/// Two million cells written in one transaction (in parts of 65,536, or
/// as one list), logged in one record (cells from 8 million on spilled)
/// against spilled into a file (from a million on, as now), synced; and
/// the same cells as one write of a list (not a transaction): what each
/// holds at most and how long it takes, and what replaying it holds.
#[test]
#[ignore = "memory measurement"]
fn memory_of_large_writes_logged_and_spilled() {
    use saltydb_core::{CellValue, CellWrite};
    use std::sync::atomic::Ordering::Relaxed;
    let mb = |b: usize| b as f64 / (1 << 20) as f64;
    let n = 2_000_000usize;
    for (how, spill, parts) in [
        ("a transaction in parts, one record", 8 << 20, true),
        ("a transaction in parts, spilled", 1 << 20, true),
        ("a transaction of one list, one record", 8 << 20, false),
        ("a transaction of one list, spilled", 1 << 20, false),
        ("one write of a list", 1 << 20, false),
    ] {
        saltydb_core::database::set_spill_cells(spill);
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("T", dir.path());
        c.storage.sync_mode = SyncMode::Always;
        let db = Database::open(c.clone()).unwrap();
        let mut ops = Vec::new();
        for (name, prefix, count) in [("R", "r", 4000), ("C", "c", 500)] {
            ops.push(Op::CreateDimension { name: name.into() });
            for i in 0..count {
                ops.push(Op::AddElement {
                    dimension: name.into(),
                    hierarchy: String::new(),
                    name: format!("{prefix}{i}"),
                    element_type: saltydb_core::ElementType::Numeric,
                });
            }
        }
        ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
        db.execute(ops).unwrap();
        let cell = |i: usize| CellWrite {
            coords: vec![(i / 500) as u32, (i % 500) as u32],
            value: CellValue::Number((i % 1000) as f64 * 0.25 + 1.0),
        };
        let start = LIVE.load(Relaxed);
        PEAK.store(start, Relaxed);
        let t0 = std::time::Instant::now();
        if how == "one write of a list" {
            db.execute(vec![Op::WriteCells { cube: "Grid".into(), cells: (0..n).map(cell).collect() }]).unwrap();
        } else {
            let mut t = db.begin();
            let part = if parts { 1 << 16 } else { n };
            for from in (0..n).step_by(part) {
                t.execute(vec![Op::WriteCells {
                    cube: "Grid".into(),
                    cells: (from..(from + part).min(n)).map(cell).collect(),
                }])
                .unwrap();
            }
            t.commit().unwrap();
        }
        let took = t0.elapsed();
        println!(
            "{how}: {:.0} MB at most over the start, {:.0} MB held after, {:.2} s",
            mb(PEAK.load(Relaxed) - start),
            mb(LIVE.load(Relaxed).saturating_sub(start)),
            took.as_secs_f64()
        );
        assert_eq!(db.model().cube("Grid").unwrap().stored_cells().0 as usize, n);
        // Replayed when the database opens again.
        drop(db);
        let start = LIVE.load(Relaxed);
        PEAK.store(start, Relaxed);
        let db = Database::open(c).unwrap();
        println!("  replayed: {:.0} MB at most over the start", mb(PEAK.load(Relaxed) - start));
        assert_eq!(db.model().cube("Grid").unwrap().stored_cells().0 as usize, n);
    }
    saltydb_core::database::set_spill_cells(1 << 20);
}

/// What a sandbox of a million changed cells holds, per cell: once the
/// cells are written (in writes of 65,536, as a client sends them), and
/// once a read through the sandbox has made its overlay (memory audit 15).
#[test]
#[ignore = "memory measurement"]
fn memory_per_sandbox_cell() {
    let _one = MEASURING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    use saltydb_core::{CellValue, CellWrite, ElementType};
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let side = 100u32;
    let mut ops = Vec::new();
    for name in ["Berth", "Shift", "Crane"] {
        ops.push(Op::CreateDimension { name: name.into() });
        for i in 0..side {
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: format!("{name} {i}"),
                element_type: ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Yard".into(), dimensions: vec!["Berth".into(), "Shift".into(), "Crane".into()] });
    ops.push(Op::CreateSandbox { owner: "admin".into(), name: "Draft".into() });
    db.execute(ops).unwrap();
    let n = (side * side * side) as usize;
    let start = LIVE.load(Ordering::Relaxed);
    let mut batch = Vec::with_capacity(1 << 16);
    let write = |batch: &mut Vec<CellWrite>| {
        db.execute(vec![Op::SandboxWrite {
            owner: "admin".into(),
            name: "Draft".into(),
            cube: "Yard".into(),
            cells: std::mem::take(batch),
        }])
        .unwrap();
    };
    for a in 0..side {
        for b in 0..side {
            for c in 0..side {
                batch.push(CellWrite { coords: vec![a, b, c], value: CellValue::Number(f64::from(a + b + c)) });
                if batch.len() == 1 << 16 {
                    write(&mut batch);
                }
            }
        }
    }
    write(&mut batch);
    let written = LIVE.load(Ordering::Relaxed) - start;
    let model = db.model();
    let view = model.sandbox("admin", "Draft").unwrap().view(&model);
    let cube = view.cube("Yard").unwrap();
    assert_eq!(view.read_cell(cube, &[3, 4, 5]).unwrap().as_number(), Some(12.0));
    let read = LIVE.load(Ordering::Relaxed) - start;
    println!(
        "a sandbox of {n} cells: {:.1} B a cell written, {:.1} B a cell once read through",
        written as f64 / n as f64,
        read as f64 / n as f64
    );
    assert_eq!(model.sandbox("admin", "Draft").unwrap().changed_cells(), n);
    // What a model change costs the sandbox: an element added (its cells
    // checked again), and a rule that takes one of them.
    let at = std::time::Instant::now();
    db.execute(vec![Op::AddElement {
        dimension: "Crane".into(),
        hierarchy: String::new(),
        name: "Crane new".into(),
        element_type: ElementType::Numeric,
    }])
    .unwrap();
    let added = at.elapsed();
    let at = std::time::Instant::now();
    db.execute(vec![Op::SetRules {
        cube: "Yard".into(),
        rules: Some("['Crane 0', 'Shift 0', 'Berth 0'] = N: 5;".into()),
    }])
    .unwrap();
    println!("an element added: {added:?}; a rule set: {:?}", at.elapsed());
    assert_eq!(db.model().sandbox("admin", "Draft").unwrap().changed_cells(), n - 1);
}
