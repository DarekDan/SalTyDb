//! What a process holds for its data source and for its own text (the most
//! held over what was held before). In a file of its own: it counts every
//! allocation of the test binary.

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

/// One measurement at a time: the counts are the process's.
static MEASURING: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn env(dir: &std::path::Path) -> ti::Env {
    ti::Env {
        file_root: dir.to_path_buf(),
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
    }
}

/// A process over the members of a dimension, or of a subset that lists
/// its elements, makes a record's name when it is the record's turn: every
/// name was copied into a list before the first record (24 bytes and the
/// name a member).
#[test]
fn a_subset_source_holds_no_list_of_its_names() {
    use saltydb_ti::{DataSource, SourceValue, VarKind, Variable};
    let _one = MEASURING.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let n = 200_000usize;
    let name = |i: usize| format!("Ledger account {i:07}");
    let mut ops = vec![Op::CreateDimension { name: "Account".into() }];
    for i in 0..n {
        ops.push(Op::AddElement {
            dimension: "Account".into(),
            hierarchy: String::new(),
            name: name(i),
            element_type: saltydb_core::ElementType::Numeric,
        });
    }
    // (Listed backwards: the subset's order is not the dimension's.)
    ops.push(Op::CreateSubset {
        dimension: "Account".into(),
        hierarchy: String::new(),
        name: "Listed".into(),
        expression: None,
        elements: (0..n).rev().map(name).collect(),
    });
    ops.push(Op::CreateSubset {
        dimension: "Account".into(),
        hierarchy: String::new(),
        name: "Worked out".into(),
        expression: Some("{[Account].[Account].Members}".into()),
        elements: Vec::new(),
    });
    db.execute(ops).unwrap();
    let env = env(dir.path());
    let names = n * (24 + name(0).len());
    let mut p = ti::Process::new("Walk");
    p.variables =
        vec![Variable { name: "vName".into(), kind: VarKind::String, position: 1, start_byte: 0, end_byte: 0 }];
    p.prolog = "n = 0; sFirst = ''; sLast = '';".into();
    p.data = "n = n + 1; IF(n = 1); sFirst = vName; ENDIF; sLast = vName;".into();
    p.epilog = "IF(n <> 200000); ProcessError; ENDIF; \
                TextOutput('ends.txt', sFirst, sLast);"
        .into();
    for (subset, first, last, held) in
        [("All", 0, n - 1, false), ("Listed", n - 1, 0, false), ("Worked out", 0, n - 1, true)]
    {
        p.data_source = DataSource {
            kind: "SUBSET".into(),
            properties: vec![
                ("dataSourceNameForServer".into(), SourceValue::Text("Account".into())),
                ("subset".into(), SourceValue::Text(subset.into())),
            ],
        };
        let mut least = usize::MAX;
        let mut time = std::time::Duration::MAX;
        for _ in 0..3 {
            let before = LIVE.load(Ordering::Relaxed);
            PEAK.store(before, Ordering::Relaxed);
            let t = std::time::Instant::now();
            let out = ti::execute_definition(&db, &p, &[], &env).unwrap();
            time = time.min(t.elapsed());
            least = least.min(PEAK.load(Ordering::Relaxed) - before);
            assert!(matches!(out.status, ti::Status::CompletedSuccessfully), "{subset}: {:?}", out.status);
        }
        let ends = std::fs::read_to_string(dir.path().join("ends.txt")).unwrap();
        assert_eq!(ends.trim_end(), format!("\"{}\",\"{}\"", name(first), name(last)), "{subset}");
        println!(
            "subset source '{subset}': {n} records in {time:?}; peak {:.2} MB (the names as a list: {:.2} MB)",
            least as f64 / (1 << 20) as f64,
            names as f64 / (1 << 20) as f64
        );
        // (A subset that is worked out gives its names as a list still.)
        if !held {
            assert!(least < names / 4, "'{subset}': {least} bytes held for {n} records ({names} of names)");
        }
    }
}

/// What compiling a long procedure holds at most, against its text and
/// what the compiled program keeps (a measurement, run with `--ignored
/// --nocapture`): the tokens of a procedure are held as a list while it is
/// parsed.
#[test]
#[ignore = "memory measurement"]
fn memory_of_compiling_a_long_procedure() {
    let _one = MEASURING.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::from("sName = ''; nTotal = 0;\r\n");
    for i in 0..10 {
        text.push_str(&format!("nCount{i} = {i};\r\n"));
    }
    let mut i = 0;
    while text.len() < 1 << 20 {
        text.push_str(&format!(
            "IF(nCount{} > {i} & sName @= 'Ledger account {i}');\r\n  nTotal = nTotal + CellGetN('Ledger', sName, 'Amount') * {i}.5;\r\nENDIF;\r\n",
            i % 10
        ));
        i += 1;
    }
    let mut p = ti::Process::new("Long");
    p.prolog = text;
    let mb = |b: usize| b as f64 / (1 << 20) as f64;
    let mut least = usize::MAX;
    let mut kept = 0;
    let mut time = std::time::Duration::MAX;
    for _ in 0..3 {
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let t = std::time::Instant::now();
        let program = ti::parse::compile(&p).unwrap();
        time = time.min(t.elapsed());
        least = least.min(PEAK.load(Ordering::Relaxed) - before);
        kept = LIVE.load(Ordering::Relaxed) - before;
        drop(program);
    }
    println!(
        "a procedure of {:.2} MB ({i} statements of three lines): compiled in {time:?}, {:.2} MB held at most, {:.2} MB kept by the program",
        mb(p.prolog.len()),
        mb(least),
        mb(kept)
    );
}

/// A process over the members of a dimension, or of a subset that lists
/// its elements, whose records add elements to the dimension, delete some
/// and change the subset, gets the records the dimension and the subset
/// held when the source was opened, in their order, as when every name was
/// copied into a list before the first record.
#[test]
fn a_subset_source_gives_the_names_it_was_opened_with() {
    use saltydb_ti::{DataSource, SourceValue, VarKind, Variable};
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let name = |i: usize| format!("Ledger account {i:07}");
    let mut ops = vec![Op::CreateDimension { name: "Account".into() }];
    for i in 0..6 {
        ops.push(Op::AddElement {
            dimension: "Account".into(),
            hierarchy: String::new(),
            name: name(i),
            element_type: saltydb_core::ElementType::Numeric,
        });
    }
    ops.push(Op::CreateSubset {
        dimension: "Account".into(),
        hierarchy: String::new(),
        name: "Listed".into(),
        expression: None,
        elements: [4, 1, 5, 0, 3, 2].into_iter().map(name).collect(),
    });
    db.execute(ops).unwrap();
    let env = env(dir.path());
    let mut p = ti::Process::new("Walk");
    p.variables =
        vec![Variable { name: "vName".into(), kind: VarKind::String, position: 1, start_byte: 0, end_byte: 0 }];
    p.prolog = "n = 0;".into();
    // (Each record adds an element at the front of the dimension and of the
    // subset; the first deletes the third element and takes the subset's
    // second out.)
    p.data = "n = n + 1; TextOutput('seen.txt', vName); \
              sAdded = 'Added ' | NumberToString(n); \
              DimensionElementInsertDirect('Account', 'Ledger account 0000000', sAdded, 'N'); \
              SubsetElementInsert('Account', 'Listed', sAdded, 1); \
              IF(n = 1); DimensionElementDeleteDirect('Account', 'Ledger account 0000002'); \
              SubsetElementDelete('Account', 'Listed', 3); ENDIF;"
        .into();
    for (subset, order) in [("All", [0, 1, 2, 3, 4, 5]), ("Listed", [4, 1, 5, 0, 3, 2])] {
        p.data_source = DataSource {
            kind: "SUBSET".into(),
            properties: vec![
                ("dataSourceNameForServer".into(), SourceValue::Text("Account".into())),
                ("subset".into(), SourceValue::Text(subset.into())),
            ],
        };
        let out = ti::execute_definition(&db, &p, &[], &env).unwrap();
        assert!(matches!(out.status, ti::Status::CompletedSuccessfully), "{subset}: {:?}", out.status);
        let seen = std::fs::read_to_string(dir.path().join("seen.txt")).unwrap();
        let expected: Vec<String> = order.into_iter().map(|i| format!("\"{}\"", name(i))).collect();
        assert_eq!(seen.lines().collect::<Vec<_>>(), expected, "{subset}");
        // (The dimension and the subset changed: as they were, for the next.)
        let model = db.model();
        let h = model.dimension("Account").unwrap().default_hierarchy().unwrap();
        assert!(h.members().len() == 11 && h.subset("Listed").unwrap().elements.len() == 11, "{subset}");
        drop(model);
        let mut ops =
            vec![Op::DeleteDimension { name: "Account".into() }, Op::CreateDimension { name: "Account".into() }];
        for i in 0..6 {
            ops.push(Op::AddElement {
                dimension: "Account".into(),
                hierarchy: String::new(),
                name: name(i),
                element_type: saltydb_core::ElementType::Numeric,
            });
        }
        ops.push(Op::CreateSubset {
            dimension: "Account".into(),
            hierarchy: String::new(),
            name: "Listed".into(),
            expression: None,
            elements: [4, 1, 5, 0, 3, 2].into_iter().map(name).collect(),
        });
        db.execute(ops).unwrap();
    }
}
