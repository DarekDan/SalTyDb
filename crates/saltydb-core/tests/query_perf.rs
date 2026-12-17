//! Cost of a consolidating query over rules when its caches are cold (the
//! data changed since the last query), the case under constant writes.
//! Ignored: `cargo test --release -p saltydb-core --test query_perf -- --ignored --nocapture`.

use saltydb_core::name_prefix;

use saltydb_core::compat::NAME_PREFIX;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::{CellValue, CellWrite, Database, DatabaseConfig, ElementType, Op};

const REGIONS: usize = 60;
const PRODUCTS: usize = 80;
const MONTHS: usize = 12;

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

#[test]
#[ignore = "performance measurement"]
fn cold_consolidating_query() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("P", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let regions: Vec<String> = (0..REGIONS).map(|i| format!("r{i:03}")).collect();
    let products: Vec<String> = (0..PRODUCTS).map(|i| format!("p{i:03}")).collect();
    let months: Vec<String> = (0..MONTHS).map(|i| format!("m{:02}", i + 1)).collect();
    let mut ops = Vec::new();
    dim(&mut ops, "Region", "All Regions", &regions, 10, "RG");
    dim(&mut ops, "Product", "All Products", &products, 10, "PG");
    dim(&mut ops, "Month", "Year", &months, 3, "Q");
    for (d, els) in [("Measure", vec!["Units", "Sales"]), ("PriceM", vec!["Price"])] {
        ops.push(Op::CreateDimension { name: d.into() });
        for e in els {
            ops.push(Op::AddElement {
                dimension: d.into(),
                hierarchy: String::new(),
                name: e.into(),
                element_type: ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Prices".into(), dimensions: vec!["Product".into(), "PriceM".into()] });
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Region".into(), "Product".into(), "Month".into(), "Measure".into()],
    });
    ops.push(Op::SetRules {
        cube: "Sales".into(),
        rules: Some("['Sales'] = N: ['Units'] * DB('Prices', !Product, 'Price');\n".into()),
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let ids = |cube: &str, names: &[&str]| {
        model.resolve(model.cube(cube).unwrap(), &names.iter().map(|n| (*n).into()).collect::<Vec<_>>()).unwrap()
    };
    let prices: Vec<CellWrite> = (0..PRODUCTS)
        .map(|p| CellWrite {
            coords: ids("Prices", &[&products[p], "Price"]),
            value: CellValue::Number((p % 7 + 1) as f64),
        })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Prices".into(), cells: prices }]).unwrap();
    let mut seed = 12345u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let cells: Vec<CellWrite> = (0..20_000)
        .map(|_| CellWrite {
            coords: ids("Sales", &[&regions[rnd(REGIONS)], &products[rnd(PRODUCTS)], &months[rnd(MONTHS)], "Units"]),
            value: CellValue::Number((rnd(100) + 1) as f64),
        })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells }]).unwrap();
    let q = mdx::parse_query(concat!(
        "SELECT {[Measure].[Measure].[Units], [Measure].[Measure].[Sales]} ON 0, \
         {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([Product].[Product])}, 0)} ON 1 FROM [Sales] \
         WHERE ([Region].[Region].[All Regions], [Month].[Month].[Year])"
    ))
    .unwrap();
    // Reading through a snapshot while writes pile up in the undo log.
    {
        let model = db.model();
        let cubes = vec![model.cube("Prices").unwrap().clone(), model.cube("Sales").unwrap().clone()];
        let snap = saltydb_core::cube::Snapshot::take(&cubes);
        for batch in 0..5 {
            std::thread::scope(|sc| {
                sc.spawn(|| {
                    let cells: Vec<CellWrite> = (0..2000)
                        .map(|i| CellWrite {
                            coords: ids(
                                "Sales",
                                &[
                                    &regions[(i * 7 + batch) % REGIONS],
                                    &products[(i * 13) % PRODUCTS],
                                    &months[i % MONTHS],
                                    "Units",
                                ],
                            ),
                            value: CellValue::Number((i % 50 + batch) as f64),
                        })
                        .collect();
                    db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells }]).unwrap();
                });
            });
            let t = std::time::Instant::now();
            mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
            let first = t.elapsed();
            let t = std::time::Instant::now();
            mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
            println!("snapshot, {} writes behind: {first:?} then {:?}", (batch + 1) * 2000, t.elapsed());
        }
        drop(snap);
    }
    let one = ids("Sales", &[&regions[0], &products[0], &months[0], "Units"]);
    for round in 0..6 {
        // A write between queries: every query starts cold.
        db.execute(vec![Op::WriteCells {
            cube: "Sales".into(),
            cells: vec![CellWrite { coords: one.clone(), value: CellValue::Number(round as f64 + 1.0) }],
        }])
        .unwrap();
        let model = db.model();
        let _ = saltydb_core::rules::stats::take();
        let t = std::time::Instant::now();
        mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
        let cold = t.elapsed();
        let s = saltydb_core::rules::stats::take();
        let t = std::time::Instant::now();
        mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
        println!(
            "cold {cold:?} warm {:?} | reads {} consolidations {} hits {} sets {} hits {} keys {} scanned {} consolidated {} ns_stored {} ns_fp {} ns_expand {} ns_cache {}",
            t.elapsed(), s.reads, s.consolidations, s.consolidation_hits, s.nonzero_sets, s.nonzero_hits, s.nonzero_keys,
            s.stored_scanned, s.consolidated_cells, s.ns_stored / 1000, s.ns_fingerprint / 1000, s.ns_expand / 1000, s.ns_cache / 1000
        );
    }
    // Concurrent readers, with and without a writer.
    for (readers, writer, pause_us) in
        [(8usize, false, 0u64), (8, true, 0), (1, true, 1000), (4, true, 1000), (8, true, 1000)]
    {
        let writes = std::sync::atomic::AtomicUsize::new(0);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let lat = std::sync::Mutex::new(Vec::new());
        let counts = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|sc| {
            if writer {
                sc.spawn(|| {
                    let mut i = 0usize;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        i += 1;
                        let cells: Vec<CellWrite> = (0..20)
                            .map(|k| CellWrite {
                                coords: ids(
                                    "Sales",
                                    &[
                                        &regions[(i + k) % REGIONS],
                                        &products[(i * 3 + k) % PRODUCTS],
                                        &months[k % MONTHS],
                                        "Units",
                                    ],
                                ),
                                value: CellValue::Number((i % 50 + 1) as f64),
                            })
                            .collect();
                        db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells }]).unwrap();
                        writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if pause_us > 0 {
                            std::thread::sleep(std::time::Duration::from_micros(pause_us));
                        }
                    }
                });
            }
            for _ in 0..readers {
                sc.spawn(|| {
                    for _ in 0..80 / readers {
                        let model = db.model();
                        let t = std::time::Instant::now();
                        mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
                        lat.lock().unwrap().push(t.elapsed());
                    }
                    let st = saltydb_core::rules::stats::take();
                    counts.lock().unwrap().push((st.slices_computed, st.slices_updated, st.slices_reused));
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            // Readers finish on their own; then the writer stops.
            while lat.lock().unwrap().len() < 80 {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let t_all = std::time::Instant::now();
        let _ = t_all;
        let c = counts.into_inner().unwrap();
        let (sc, su, sr) = c.iter().fold((0, 0, 0), |a, x| (a.0 + x.0, a.1 + x.1, a.2 + x.2));
        println!("  slices computed {sc} updated {su} reused {sr}");
        let mut l = lat.into_inner().unwrap();
        l.sort();
        println!(
            "{readers} readers, writer {writer} pause {pause_us}us ({} writes): p50 {:?} p90 {:?}",
            writes.load(std::sync::atomic::Ordering::Relaxed),
            l[l.len() / 2],
            l[l.len() * 9 / 10]
        );
    }
}

/// A transaction writing one cell of a large cube costs the same as on a
/// small one: its writes overlay the cube (no copy).
#[test]
#[ignore = "performance measurement"]
fn transaction_on_large_cube() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("P", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let n = 1000usize;
    let mut ops = Vec::new();
    for d in ["A", "B"] {
        ops.push(Op::CreateDimension { name: d.into() });
        for i in 0..n {
            ops.push(Op::AddElement {
                dimension: d.into(),
                hierarchy: String::new(),
                name: format!("{d}{i}"),
                element_type: ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into()] });
    db.execute(ops).unwrap();
    for a in 0..n as u32 {
        let cells: Vec<CellWrite> =
            (0..n as u32).map(|b| CellWrite { coords: vec![a, b], value: CellValue::Number(1.0) }).collect();
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
    }
    for round in 0..5 {
        let t = std::time::Instant::now();
        let mut txn = db.begin();
        txn.execute(vec![Op::WriteCells {
            cube: "Big".into(),
            cells: vec![CellWrite { coords: vec![1, 1], value: CellValue::Number(round as f64) }],
        }])
        .unwrap();
        let m = txn.model();
        let v = m.read_cell(m.cube("Big").unwrap(), &[1, 1]).unwrap();
        assert_eq!(v, CellValue::Number(round as f64));
        txn.commit().unwrap();
        println!("1M-cell cube, one-cell transaction: {:?}", t.elapsed());
    }
}

/// A large cube (`SALTYDB_LARGE_CELLS`, default 10M cells over 4 dimensions
/// of 2,000 leaves): memory per cell, load rate, checkpoint and reopen
/// times, point reads, and slices over a small region and the whole cube.
#[test]
#[ignore = "performance measurement"]
fn large_cube() {
    let cells: usize = std::env::var("SALTYDB_LARGE_CELLS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000_000);
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let cfg = || {
        let mut c = DatabaseConfig::in_dir("L", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        c
    };
    let db = Database::open(cfg()).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    for d in ["A", "B", "C", "D"] {
        dim(&mut ops, d, "All", &names, 100, "G");
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into(), "C".into(), "D".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let ids: Vec<u32> = {
        let c = model.cube("Big").unwrap();
        names
            .iter()
            .map(|n| model.resolve(c, &[n.as_str().into(), "e0".into(), "e0".into(), "e0".into()]).unwrap()[0])
            .collect()
    };
    let mut seed = 99u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let t = std::time::Instant::now();
    let mut written = 0;
    while written < cells {
        let batch: Vec<CellWrite> = (0..100_000.min(cells - written))
            .map(|_| CellWrite {
                coords: (0..4).map(|_| ids[rnd(leaves)]).collect(),
                value: CellValue::Number((rnd(100) + 1) as f64),
            })
            .collect();
        written += batch.len();
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: batch }]).unwrap();
    }
    let load = t.elapsed();
    let cube = db.model().cube("Big").unwrap().clone();
    let t = std::time::Instant::now();
    while cube.merging() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    println!("background merges settled {:?} after the load", t.elapsed());
    let (stored, _) = cube.stored_cells();
    let (bytes, runs) = cube.storage();
    println!(
        "loaded {stored} cells in {load:?} ({:.0}/s); ~{:.1} bytes/cell; runs {runs:?}",
        stored as f64 / load.as_secs_f64(),
        bytes as f64 / stored as f64
    );
    let f = cube.footprint();
    let per = |b: usize| b as f64 / stored as f64;
    println!(
        "footprint: keys {:.2}, values {:.2} (raw {:.2}), value blocks {:.2}, bloom {:.2}, zones {:.2}, key filter {:.2} bytes/cell",
        per(f.keys),
        per(f.value_words + f.value_raw),
        per(f.value_raw),
        per(f.value_blocks),
        per(f.bloom),
        per(f.zones),
        per(f.key_filter)
    );
    println!("value blocks by width (0, 1-8, 9-16, 17-32, 33-64, raw): {:?}", f.value_widths);
    println!("key blocks by width (0, 1-8, 9-16, 17-32, 33-64, 65-128): {:?}", f.key_widths);
    // Point reads.
    let probes: Vec<Vec<u32>> = (0..1_000_000).map(|_| (0..4).map(|_| ids[rnd(leaves)]).collect()).collect();
    let t = std::time::Instant::now();
    let mut hit = 0;
    let m = db.model();
    for p in &probes {
        if let CellValue::Number(n) = m.read_cell(&cube, p).unwrap() {
            if n != 0.0 {
                hit += 1;
            }
        }
    }
    println!("1M point reads: {:?} ({hit} stored)", t.elapsed());
    // Slices: one group of A by B's groups (small region); the whole cube by A's groups.
    for (label, mdx) in [
        ("small region", "SELECT {[B].[B].[All].Children} ON 0, {[A].[A].[G0].Children} ON 1 FROM [Big] WHERE ([C].[C].[G0], [D].[D].[G0])"),
        ("whole cube", "SELECT {[B].[B].[All].Children} ON 0, {[A].[A].[All].Children} ON 1 FROM [Big] WHERE ([C].[C].[All], [D].[D].[All])"),
    ] {
        let q = mdx::parse_query(mdx).unwrap();
        let t = std::time::Instant::now();
        mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
        let first = t.elapsed();
        let t = std::time::Instant::now();
        mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
        println!("slice, {label}: {first:?} then {:?}", t.elapsed());
    }
    // Writes while cold scans run (each query a new slice over the whole cube).
    {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (worst, writes) = std::thread::scope(|sc| {
            let w = sc.spawn(|| {
                let mut worst = std::time::Duration::ZERO;
                let mut n = 0;
                let mut seed = 5u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let batch: Vec<CellWrite> = (0..100)
                        .map(|_| {
                            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                            let k = |s: u64| ids[(s % leaves as u64) as usize];
                            CellWrite {
                                coords: vec![k(seed >> 10), k(seed >> 20), k(seed >> 30), k(seed >> 40)],
                                value: CellValue::Number(1.0),
                            }
                        })
                        .collect();
                    let t = std::time::Instant::now();
                    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: batch }]).unwrap();
                    worst = worst.max(t.elapsed());
                    n += 1;
                }
                (worst, n)
            });
            let t = std::time::Instant::now();
            for g in 1..5 {
                let q = mdx::parse_query(&format!("SELECT {{[B].[B].[All].Children}} ON 0, {{[A].[A].[All].Children}} ON 1 FROM [Big] WHERE ([C].[C].[G{g}], [D].[D].[All])")).unwrap();
                mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
            }
            println!("4 cold scans while writing: {:?}", t.elapsed());
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            w.join().unwrap()
        });
        println!("writes meanwhile: {writes}, slowest {worst:?}");
    }
    // Checkpoint and reopen.
    let (stored, _) = cube.stored_cells();
    let t = std::time::Instant::now();
    db.checkpoint().unwrap();
    let took = t.elapsed();
    let on_disk = || -> u64 {
        let files = |d: std::path::PathBuf, ext: &'static str| {
            std::fs::read_dir(d)
                .into_iter()
                .flatten()
                .flatten()
                .filter(move |e| e.path().extension().is_some_and(|x| x == ext))
                .map(|e| e.metadata().unwrap().len())
                .sum::<u64>()
        };
        files(dir.path().to_path_buf(), "sdcp") + files(dir.path().join("runs"), "sdrun")
    };
    println!("checkpoint: {took:?}, {:.1} bytes/cell on disk", on_disk() as f64 / stored as f64);
    // A checkpoint after a few more writes: the runs are on disk already.
    let batch: Vec<CellWrite> = (0..10_000)
        .map(|i| CellWrite {
            coords: vec![ids[i % leaves], ids[(i / 7) % leaves], ids[(i / 3) % leaves], ids[i % 11]],
            value: CellValue::Number(1.0 + i as f64),
        })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: batch }]).unwrap();
    let (stored, _) = cube.stored_cells();
    let t = std::time::Instant::now();
    db.checkpoint().unwrap();
    println!(
        "checkpoint after 10K writes: {:?}, {:.1} bytes/cell on disk",
        t.elapsed(),
        on_disk() as f64 / stored as f64
    );
    drop(cube);
    drop(m);
    drop(db);
    let t = std::time::Instant::now();
    let db = Database::open(cfg()).unwrap();
    let (n, _) = db.model().cube("Big").unwrap().stored_cells();
    assert_eq!(n, stored);
    println!("reopened in {:?}", t.elapsed());
}

/// Rule consolidations over a large sparse cube (`SALTYDB_RULE_CELLS`,
/// default 1M stored Units/Price pairs over 2,000 x 2,000 leaves): the
/// first consolidation of a rule measure, the same after one write (caches
/// cold), and a grid of rule consolidations by group.
#[test]
#[ignore = "performance measurement"]
fn large_rule_consolidation() {
    let cells: usize = std::env::var("SALTYDB_RULE_CELLS").ok().and_then(|v| v.parse().ok()).unwrap_or(1_000_000);
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, 100, "GA");
    dim(&mut ops, "B", "All", &names, 100, "GB");
    ops.push(Op::CreateDimension { name: "M".into() });
    for m in ["Units", "Price", "Revenue", "Margin"] {
        ops.push(Op::AddElement {
            dimension: "M".into(),
            hierarchy: String::new(),
            name: m.into(),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(cube, &[n.as_str().into(), "e0".into(), "Units".into()]).unwrap()[0])
        .collect();
    let mid = |m: &str| model.resolve(cube, &["e0".into(), "e0".into(), m.into()]).unwrap()[2];
    let (units, price) = (mid("Units"), mid("Price"));
    let mut seed = 7u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let mut batch = Vec::new();
    for _ in 0..cells {
        let (a, b) = (ids[rnd(leaves)], ids[rnd(leaves)]);
        batch.push(CellWrite { coords: vec![a, b, units], value: CellValue::Number((rnd(9) + 1) as f64) });
        batch.push(CellWrite { coords: vec![a, b, price], value: CellValue::Number(2.0) });
        if batch.len() >= 200_000 {
            db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: std::mem::take(&mut batch) }]).unwrap();
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: batch }]).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Big".into(),
        rules: Some("['Revenue'] = N: ['Units'] * ['Price'];\n['Margin'] = N: ['Revenue'] - ['Units'] / 2;".into()),
    }])
    .unwrap();
    let read = |m: &str| {
        let model = db.model();
        let c = model.cube("Big").unwrap();
        let coords = model.resolve(c, &["All".into(), "All".into(), m.into()]).unwrap();
        model.read_cell(c, &coords).unwrap()
    };
    for label in ["first", "cached"] {
        saltydb_core::rules::stats::take();
        let t = std::time::Instant::now();
        let v = read("Margin");
        println!("rule consolidation over {cells} cells, {label}: {:?} ({v:?})", t.elapsed());
        if label == "first" {
            println!("  {:?}", saltydb_core::rules::stats::take());
        }
    }
    db.execute(vec![Op::WriteCells {
        cube: "Big".into(),
        cells: vec![CellWrite { coords: vec![ids[1], ids[2], units], value: CellValue::Number(3.0) }],
    }])
    .unwrap();
    let t = std::time::Instant::now();
    read("Margin");
    println!("rule consolidation after one write: {:?}", t.elapsed());
    let q = mdx::parse_query(
        "SELECT {[B].[B].[All].Children} ON 0, {[A].[A].[All].Children} ON 1 FROM [Big] WHERE ([M].[M].[Revenue])",
    )
    .unwrap();
    for label in ["cold", "warm"] {
        let t = std::time::Instant::now();
        mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
        println!("20 x 20 grid of rule consolidations, {label}: {:?}", t.elapsed());
    }
    let t = std::time::Instant::now();
    db.execute(vec![Op::WriteCells {
        cube: "Big".into(),
        cells: vec![CellWrite { coords: vec![ids[3], ids[4], units], value: CellValue::Number(3.0) }],
    }])
    .unwrap();
    mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
    println!("grid after one write: {:?}", t.elapsed());
}

/// A balance rolled forward (`Opening` reads the previous period's
/// `Closing` through a computed `DB` argument) over `SALTYDB_ROLL_PERIODS`
/// periods (default 1,000) and `SALTYDB_ROLL_ACCOUNTS` accounts (default
/// 2,000): the total closing balance, cold and after one write.
#[test]
#[ignore = "performance measurement"]
fn roll_forward_consolidation() {
    let var = |n: &str, d: usize| std::env::var(n).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    let (periods, accounts) = (var("SALTYDB_ROLL_PERIODS", 1000), var("SALTYDB_ROLL_ACCOUNTS", 2000));
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let add = |d: &str, n: &str, t| Op::AddElement {
        dimension: d.into(),
        hierarchy: String::new(),
        name: n.into(),
        element_type: t,
    };
    let edge = |d: &str, p: &str, c: &str| Op::AddEdge {
        dimension: d.into(),
        hierarchy: String::new(),
        parent: p.into(),
        child: c.into(),
        weight: 1.0,
    };
    let mut ops = vec![
        Op::CreateDimension { name: "Period".into() },
        Op::CreateDimension { name: "Acc".into() },
        Op::CreateDimension { name: "Bm".into() },
    ];
    // Periods first: p0 is element 1.
    for i in 0..periods {
        ops.push(add("Period", &format!("p{i}"), ElementType::Numeric));
    }
    ops.push(add("Period", "All", ElementType::Consolidated));
    ops.push(add("Acc", "TA", ElementType::Consolidated));
    for i in 0..periods {
        ops.push(edge("Period", "All", &format!("p{i}")));
    }
    for a in 0..accounts {
        ops.push(add("Acc", &format!("a{a}"), ElementType::Numeric));
        ops.push(edge("Acc", "TA", &format!("a{a}")));
    }
    for m in ["Opening", "Move", "Closing"] {
        ops.push(add("Bm", m, ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "Roll".into(), dimensions: vec!["Period".into(), "Acc".into(), "Bm".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Roll").unwrap();
    let id = |p: &str, a: &str, m: &str| model.resolve(cube, &[p.into(), a.into(), m.into()]).unwrap();
    let pids: Vec<u32> = (0..periods).map(|i| id(&format!("p{i}"), "a0", "Move")[0]).collect();
    let aids: Vec<u32> = (0..accounts).map(|a| id("p0", &format!("a{a}"), "Move")[1]).collect();
    let mv = id("p0", "a0", "Move")[2];
    let mut cells = Vec::new();
    let mut expected = 0.0;
    for (a, &aid) in aids.iter().enumerate() {
        for i in (a % 10..periods).step_by(10) {
            cells.push(CellWrite { coords: vec![pids[i], aid, mv], value: CellValue::Number(1.0) });
            expected += (periods - i) as f64;
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Roll".into(), cells }]).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Roll".into(),
        rules: Some(
            "['Closing'] = N: ['Opening'] + ['Move'];\n\
             ['Opening'] = N: IF(DIMIX('Period', !Period) = 1, 0, DB('Roll', DIMNM('Period', DIMIX('Period', !Period) - 1), !Acc, 'Closing'));"
                .into(),
        ),
    }])
    .unwrap();
    let total = || db.read_cell("Roll", &["All".into(), "TA".into(), "Closing".into()]).unwrap();
    let _ = saltydb_core::rules::stats::take();
    let t = std::time::Instant::now();
    let v = total();
    println!("roll-forward over {periods} periods x {accounts} accounts, first: {:?} ({v:?})", t.elapsed());
    assert_eq!(v, CellValue::Number(expected));
    let s = saltydb_core::rules::stats::take();
    println!(
        "  reads {} sets {} keys {} consolidated cells {} pred evals {}",
        s.reads, s.nonzero_sets, s.nonzero_keys, s.consolidated_cells, s.pred_evals
    );
    println!("  {s:?}");
    db.execute(vec![Op::WriteCells {
        cube: "Roll".into(),
        cells: vec![CellWrite { coords: vec![pids[0], aids[0], mv], value: CellValue::Number(3.0) }],
    }])
    .unwrap();
    let t = std::time::Instant::now();
    let v = total();
    println!("roll-forward after one write: {:?} ({v:?})", t.elapsed());
}

/// Planning workloads at scale (`SALTYDB_PLAN_PRODUCTS` leaves, default
/// 2,000, x 24 periods x 50 entities, about 40% of the Units cells stored):
/// W2 FX through an attribute-driven rate lookup, W4 allocation from totals,
/// W5 constants and attribute-scaled measures, W6 a four-cube chain, W7
/// conditional rules. For each: the total cold, again, and after one write.
#[test]
#[ignore = "performance measurement"]
fn planning_workloads() {
    use saltydb_core::{AttrValue, AttributeKind};
    let products: usize = std::env::var("SALTYDB_PLAN_PRODUCTS").ok().and_then(|v| v.parse().ok()).unwrap_or(2000);
    let (periods, entities) = (24usize, 50usize);
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("P", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let add = |d: &str, n: &str, t| Op::AddElement {
        dimension: d.into(),
        hierarchy: String::new(),
        name: n.into(),
        element_type: t,
    };
    let attr = |d: &str, e: &str, a: &str, v: AttrValue| Op::SetAttribute {
        dimension: d.into(),
        hierarchy: String::new(),
        element: e.into(),
        attribute: a.into(),
        value: Some(v),
    };
    let mut ops = Vec::new();
    let pnames: Vec<String> = (0..products).map(|i| format!("p{i}")).collect();
    dim(&mut ops, "Product", "AllProducts", &pnames, 100, "PG");
    ops.push(Op::AddAttribute { dimension: "Product".into(), name: "Weight".into(), kind: AttributeKind::Numeric });
    ops.push(Op::AddAttribute { dimension: "Product".into(), name: "Cat".into(), kind: AttributeKind::String });
    for (i, p) in pnames.iter().enumerate() {
        ops.push(attr("Product", p, "Weight", AttrValue::Number((i % 7 + 1) as f64)));
        ops.push(attr("Product", p, "Cat", AttrValue::Text(if i % 3 == 0 { "A".into() } else { "B".into() })));
    }
    let enames: Vec<String> = (0..entities).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "Entity", "AllEntities", &enames, 10, "Region");
    ops.push(Op::AddAttribute { dimension: "Entity".into(), name: "Currency".into(), kind: AttributeKind::String });
    let currencies: Vec<String> = (0..10).map(|i| format!("CUR{i}")).collect();
    for (i, e) in enames.iter().enumerate() {
        ops.push(attr("Entity", e, "Currency", AttrValue::Text(currencies[i % 10].clone())));
    }
    let tnames: Vec<String> = (0..periods).map(|i| format!("t{i:02}")).collect();
    dim(&mut ops, "Period", "AllPeriods", &tnames, 12, "Year");
    ops.push(Op::CreateDimension { name: "Currency".into() });
    for c in &currencies {
        ops.push(add("Currency", c, ElementType::Numeric));
    }
    for (d, members) in [
        ("M", vec!["Units", "Amount", "AmountUSD", "Cost", "Driver", "Allocated", "Fixed", "Scaled", "Big", "ByCat"]),
        ("RM", vec!["Rate"]),
        ("PLM", vec!["Revenue", "Margin"]),
        ("BSM", vec!["Receivables"]),
        ("CFM", vec!["Collections"]),
    ] {
        ops.push(Op::CreateDimension { name: d.into() });
        for m in members {
            ops.push(add(d, m, ElementType::Numeric));
        }
    }
    let cube = |n: &str, dims: &[&str]| Op::CreateCube {
        name: n.into(),
        dimensions: dims.iter().map(|d| d.to_string()).collect(),
    };
    ops.push(cube("Sales", &["Entity", "Product", "Period", "M"]));
    ops.push(cube("Rates", &["Currency", "Period", "RM"]));
    ops.push(cube("PL", &["Entity", "Product", "Period", "PLM"]));
    ops.push(cube("BS", &["Entity", "Product", "Period", "BSM"]));
    ops.push(cube("CF", &["Entity", "Product", "Period", "CFM"]));
    db.execute(ops).unwrap();
    let model = db.model();
    let sales = model.cube("Sales").unwrap();
    let id = |cube: &saltydb_core::Cube, names: &[&str]| {
        model.resolve(cube, &names.iter().map(|n| (*n).into()).collect::<Vec<_>>()).unwrap()
    };
    let eids: Vec<u32> = enames.iter().map(|e| id(sales, &[e, "p0", "t00", "Units"])[0]).collect();
    let pids: Vec<u32> = pnames.iter().map(|p| id(sales, &["e0", p, "t00", "Units"])[1]).collect();
    let tids: Vec<u32> = tnames.iter().map(|t| id(sales, &["e0", "p0", t, "Units"])[2]).collect();
    let m = |name: &str| id(sales, &["e0", "p0", "t00", name])[3];
    let (units, amount, cost, driver) = (m("Units"), m("Amount"), m("Cost"), m("Driver"));
    let mut seed = 11u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let mut batch = Vec::new();
    let mut stored = 0usize;
    for &e in &eids {
        for &p in &pids {
            for &t in &tids {
                if rnd(5) < 2 {
                    let u = (rnd(99) + 1) as f64;
                    batch.push(CellWrite { coords: vec![e, p, t, units], value: CellValue::Number(u) });
                    batch.push(CellWrite { coords: vec![e, p, t, amount], value: CellValue::Number(u * 10.0) });
                    batch.push(CellWrite {
                        coords: vec![e, p, t, driver],
                        value: CellValue::Number((rnd(9) + 1) as f64),
                    });
                    stored += 1;
                }
                if rnd(50) == 0 {
                    batch.push(CellWrite { coords: vec![e, p, t, cost], value: CellValue::Number(1000.0) });
                }
                if batch.len() >= 200_000 {
                    db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: std::mem::take(&mut batch) }])
                        .unwrap();
                }
            }
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: batch }]).unwrap();
    let rates = model.cube("Rates").unwrap();
    let mut rate_cells = Vec::new();
    for (i, c) in currencies.iter().enumerate() {
        for (j, t) in tnames.iter().enumerate() {
            rate_cells.push(CellWrite {
                coords: id(rates, &[c, t, "Rate"]),
                value: CellValue::Number(0.5 + i as f64 * 0.1 + j as f64 * 0.001),
            });
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Rates".into(), cells: rate_cells }]).unwrap();
    let set_rules = |cube: &str, text: &str| {
        db.execute(vec![Op::SetRules { cube: cube.into(), rules: Some(text.into()) }]).unwrap()
    };
    set_rules(
        "Sales",
        concat!(
            "['AmountUSD'] = N: ['Amount'] * DB('Rates', ATTRS('Entity', !Entity, 'Currency'), !Period, 'Rate');\n",
            "['Allocated'] = N: DB('Sales', 'AllEntities', !Product, !Period, 'Cost') * ['Driver'] \\ DB('Sales', 'AllEntities', !Product, !Period, 'Driver');\n",
            "['Fixed'] = N: 3;\n",
            "['Scaled'] = N: ['Units'] * ATTRN('Product', !Product, 'Weight');\n",
            "['Big'] = N: IF(['Units'] > 50, ['Units'], 0);\n",
            "['ByCat'] = N: IF(ATTRS('Product', !Product, 'Cat') @= 'A', ['Units'] * 2, ['Units']);"
        ),
    );
    set_rules(
        "PL",
        "['Revenue'] = N: DB('Sales', !Entity, !Product, !Period, 'Amount');\n['Margin'] = N: ['Revenue'] * 0.3;",
    );
    set_rules("BS", "['Receivables'] = N: DB('PL', !Entity, !Product, !Period, 'Revenue') * 0.2;");
    set_rules("CF", "['Collections'] = N: DB('BS', !Entity, !Product, !Period, 'Receivables') - DB('PL', !Entity, !Product, !Period, 'Margin');");
    println!("planning workloads: {products} products x {periods} periods x {entities} entities, {stored} stored Units cells");
    let total = |cube: &str, measure: &str| -> f64 {
        match db
            .read_cell(cube, &["AllEntities".into(), "AllProducts".into(), "AllPeriods".into(), measure.into()])
            .unwrap()
        {
            CellValue::Number(n) => n,
            other => panic!("{other:?}"),
        }
    };
    let mut next = 77.0;
    let mut write_units = || {
        next += 1.0;
        let cells = vec![
            CellWrite { coords: vec![eids[1], pids[1], tids[1], units], value: CellValue::Number(next) },
            CellWrite { coords: vec![eids[1], pids[1], tids[1], amount], value: CellValue::Number(next * 10.0) },
        ];
        db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells }]).unwrap();
    };
    for (label, cube, measure) in [
        ("W2 FX through attribute rate lookup", "Sales", "AmountUSD"),
        ("W4 allocation from totals", "Sales", "Allocated"),
        ("W5a constant broadcast", "Sales", "Fixed"),
        ("W5b attribute-scaled units", "Sales", "Scaled"),
        ("W7a data condition", "Sales", "Big"),
        ("W7b attribute condition", "Sales", "ByCat"),
        ("W6 four-cube chain", "CF", "Collections"),
    ] {
        let _ = saltydb_core::rules::stats::take();
        let t = std::time::Instant::now();
        let v1 = total(cube, measure);
        let cold = t.elapsed();
        let t = std::time::Instant::now();
        let _ = total(cube, measure);
        let warm = t.elapsed();
        write_units();
        let t = std::time::Instant::now();
        let v2 = total(cube, measure);
        let after = t.elapsed();
        let s = saltydb_core::rules::stats::take();
        println!(
            "{label}: cold {cold:?} ({v1}), again {warm:?}, after one write {after:?} ({v2}); cells {} closed {} dense {} updates {}",
            s.consolidated_cells, s.closed_forms, s.dense_cells, s.values_updated
        );
    }
}

/// Region scans narrowed by zone maps: a cube whose trailing dimension is
/// clustered by the leading one (each customer buys from a few product
/// groups, as real data is), queried for one product group over every
/// customer. The key order cannot narrow a trailing position below an
/// unconstrained one; the zone maps skip the zones without the group.
#[test]
#[ignore = "performance measurement"]
fn zone_maps() {
    let cells: usize = std::env::var("SALTYDB_ZONE_CELLS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000_000);
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Z", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    for d in ["Customer", "Month", "Product"] {
        dim(&mut ops, d, "All", &names, 100, "G");
    }
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Customer".into(), "Month".into(), "Product".into()],
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let ids: Vec<u32> = {
        let c = model.cube("Sales").unwrap();
        names.iter().map(|n| model.resolve(c, &[n.as_str().into(), "e0".into(), "e0".into()]).unwrap()[0]).collect()
    };
    let mut seed = 7u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let mut written = 0;
    while written < cells {
        let batch: Vec<CellWrite> = (0..100_000.min(cells - written))
            .map(|_| {
                let customer = rnd(leaves);
                // Two product groups per customer (its own and the next).
                let product = ((customer / 100 + rnd(2)) % 20) * 100 + rnd(100);
                CellWrite { coords: vec![ids[customer], ids[rnd(leaves)], ids[product]], value: CellValue::Number(1.0) }
            })
            .collect();
        written += batch.len();
        db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: batch }]).unwrap();
    }
    let cube = db.model().cube("Sales").unwrap().clone();
    while cube.merging() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (_, runs) = cube.storage();
    println!("runs {runs:?}");
    for (label, mdx) in [
        ("one product group, every customer", "SELECT {[Customer].[Customer].[All].Children} ON 0, {[Product].[Product].[G3]} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])"),
        ("one product, every customer", "SELECT {[Customer].[Customer].[All].Children} ON 0, {[Product].[Product].[e333]} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])"),
        ("one month group, every customer", "SELECT {[Customer].[Customer].[All].Children} ON 0, {[Month].[Month].[G3]} ON 1 FROM [Sales] WHERE ([Product].[Product].[All])"),
    ] {
        let q = mdx::parse_query(mdx).unwrap();
        let t = std::time::Instant::now();
        mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
        let first = t.elapsed();
        let t = std::time::Instant::now();
        mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
        println!("{label}: {first:?} then {:?}", t.elapsed());
    }
}

/// Keys in hierarchy order: the cube of [`zone_maps`], but with elements
/// created in an order that scatters each group's leaves over the ids
/// (leaf `i` belongs to group `i % 20`). The queries are timed over keys in
/// element id order, then again once the idle store has been keyed in
/// hierarchy order (`SALTYDB_ORDER_CELLS`, default 10M cells).
#[test]
#[ignore = "performance measurement"]
fn hierarchy_order() {
    let cells: usize = std::env::var("SALTYDB_ORDER_CELLS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000_000);
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("O", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    for d in ["Customer", "Month", "Product"] {
        let add = |n: &str, t| Op::AddElement {
            dimension: d.into(),
            hierarchy: String::new(),
            name: n.into(),
            element_type: t,
        };
        let edge = |p: &str, c: &str| Op::AddEdge {
            dimension: d.into(),
            hierarchy: String::new(),
            parent: p.into(),
            child: c.into(),
            weight: 1.0,
        };
        ops.push(Op::CreateDimension { name: d.into() });
        for n in &names {
            ops.push(add(n, ElementType::Numeric));
        }
        ops.push(add("All", ElementType::Consolidated));
        for g in 0..20 {
            ops.push(add(&format!("G{g}"), ElementType::Consolidated));
            ops.push(edge("All", &format!("G{g}")));
            for i in (g..leaves).step_by(20) {
                ops.push(edge(&format!("G{g}"), &names[i]));
            }
        }
    }
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Customer".into(), "Month".into(), "Product".into()],
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let ids: Vec<u32> = {
        let c = model.cube("Sales").unwrap();
        names.iter().map(|n| model.resolve(c, &[n.as_str().into(), "e0".into(), "e0".into()]).unwrap()[0]).collect()
    };
    drop(model);
    let mut seed = 7u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let mut written = 0;
    while written < cells {
        let batch: Vec<CellWrite> = (0..100_000.min(cells - written))
            .map(|_| {
                let customer = rnd(leaves);
                // Two product groups per customer (its own and the next).
                let product = (customer % 20 + rnd(2)) % 20 + rnd(100) * 20;
                CellWrite { coords: vec![ids[customer], ids[rnd(leaves)], ids[product]], value: CellValue::Number(1.0) }
            })
            .collect();
        written += batch.len();
        db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: batch }]).unwrap();
    }
    let cube = db.model().cube("Sales").unwrap().clone();
    // Each round asks for another group: nothing computed in a round
    // before is reused (slices are kept and brought up to date otherwise).
    let queries = |g: usize| {
        [
            ("one product group, every customer", format!("SELECT {{[Customer].[Customer].[All].Children}} ON 0, {{[Product].[Product].[G{g}]}} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])")),
            ("one month group, every customer", format!("SELECT {{[Customer].[Customer].[All].Children}} ON 0, {{[Month].[Month].[G{g}]}} ON 1 FROM [Sales] WHERE ([Product].[Product].[All])")),
            ("one customer group, every product", format!("SELECT {{[Product].[Product].[All].Children}} ON 0, {{[Customer].[Customer].[G{g}]}} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])")),
            ("one group of each", format!("SELECT {{[Customer].[Customer].[G{g}]}} ON 0, {{[Product].[Product].[G{g}]}} ON 1 FROM [Sales] WHERE ([Month].[Month].[G{g}])")),
            ("one product group", format!("SELECT {{[Customer].[Customer].[All]}} ON 0, {{[Product].[Product].[G{g}]}} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])")),
            ("one month group", format!("SELECT {{[Customer].[Customer].[All]}} ON 0, {{[Product].[Product].[All]}} ON 1 FROM [Sales] WHERE ([Month].[Month].[G{g}])")),
            ("one customer group", format!("SELECT {{[Customer].[Customer].[G{g}]}} ON 0, {{[Product].[Product].[All]}} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])")),
        ]
    };
    let mut round = 0.0;
    let mut measure = |label: &str, g: usize| {
        println!("{label}: runs {:?}", cube.storage().1);
        for (name, mdx) in queries(g) {
            // Writes between queries, more than single consolidations are
            // brought up to date with.
            round += 1.0;
            let cells: Vec<CellWrite> = (0..6000)
                .map(|i| CellWrite {
                    coords: vec![ids[i % leaves], ids[i / leaves], ids[i * 13 % leaves]],
                    value: CellValue::Number(round),
                })
                .collect();
            db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells }]).unwrap();
            let q = mdx::parse_query(&mdx).unwrap();
            let t = std::time::Instant::now();
            mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
            println!("  {name}: {:?}", t.elapsed());
        }
    };
    // The same totals in either order.
    let totals = || {
        let m = db.model();
        for at in [["G5", "All", "All"], ["All", "G5", "All"], ["All", "All", "G5"], ["G5", "G5", "G5"]] {
            let at = m.resolve(&cube, &at.map(Into::into)).unwrap();
            println!("  {:?}", m.read_cell(&cube, &at).unwrap());
        }
    };
    // One run in element id order (nothing merges or reorders meanwhile:
    // the store is not left idle long enough).
    saltydb_core::cube::set_idle_merge_ms(3_600_000);
    while cube.storage().1.len() != 1 {
        while cube.merging() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        cube.compact_now();
    }
    assert!(!cube.keyed_in_hierarchy_order());
    let bytes = |label: &str| {
        let (stored, f) = (cube.stored_cells().0 as f64, cube.footprint());
        println!("{label}: keys {:.2}, all {:.2} bytes/cell", f.keys as f64 / stored, f.total() as f64 / stored);
    };
    bytes("element id order");
    measure("element id order", 3);
    measure("element id order, again", 4);
    totals();
    let t = std::time::Instant::now();
    saltydb_core::cube::set_idle_merge_ms(300);
    while !cube.keyed_in_hierarchy_order() || cube.merging() || cube.storage().1.len() != 1 {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    saltydb_core::cube::set_idle_merge_ms(3_600_000);
    println!("keyed in hierarchy order {:?} later", t.elapsed());
    bytes("hierarchy order");
    totals();
    measure("hierarchy order", 7);
    measure("hierarchy order, again", 8);
}

/// Reads against writes on one cube: point reads and small consolidations
/// from several threads while other threads write batches, with 0, 1 and 4
/// writers (`SALTYDB_MIX_CELLS`, default 10M cells). Reports read latency
/// percentiles and the write rate: what a cube-wide write lock costs.
#[test]
#[ignore = "performance measurement"]
fn reads_against_writes() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    let cells: usize = std::env::var("SALTYDB_MIX_CELLS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000_000);
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("M", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    for d in ["Customer", "Month", "Product"] {
        dim(&mut ops, d, "All", &names, 100, "G");
    }
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Customer".into(), "Month".into(), "Product".into()],
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Sales").unwrap().clone();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(&cube, &[n.as_str().into(), "e0".into(), "e0".into()]).unwrap()[0])
        .collect();
    let groups: Vec<u32> = (0..20)
        .map(|g| model.resolve(&cube, &[format!("G{g}").as_str().into(), "e0".into(), "e0".into()]).unwrap()[0])
        .collect();
    drop(model);
    let rnd = |seed: &mut u64, n: usize| {
        *seed = saltydb_core::xorshift(*seed);
        (*seed % n as u64) as usize
    };
    let mut seed = 11u64;
    let mut written = 0;
    while written < cells {
        let batch: Vec<CellWrite> = (0..100_000.min(cells - written))
            .map(|_| CellWrite {
                coords: vec![ids[rnd(&mut seed, leaves)], ids[rnd(&mut seed, leaves)], ids[rnd(&mut seed, leaves)]],
                value: CellValue::Number(1.0),
            })
            .collect();
        written += batch.len();
        db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: batch }]).unwrap();
    }
    saltydb_core::cube::set_idle_merge_ms(3_600_000);
    while cube.storage().1.len() != 1 {
        while cube.merging() {
            std::thread::sleep(Duration::from_millis(20));
        }
        cube.compact_now();
    }
    let percentiles = |mut v: Vec<Duration>| {
        v.sort();
        let at = |p: f64| v[((v.len() - 1) as f64 * p) as usize];
        format!("n {} p50 {:?} p99 {:?} max {:?}", v.len(), at(0.5), at(0.99), at(1.0))
    };
    for writers in [0usize, 1, 4] {
        let stop = AtomicBool::new(false);
        let period = Duration::from_secs(4);
        let (points, groups_read, batches) = std::thread::scope(|s| {
            let readers: Vec<_> = (0..4)
                .map(|r| {
                    let (db, cube, ids, groups, stop) = (&db, &cube, &ids, &groups, &stop);
                    s.spawn(move || {
                        let mut seed = 100 + r as u64;
                        let (mut points, mut cons) = (Vec::new(), Vec::new());
                        while !stop.load(Ordering::Relaxed) {
                            let m = db.model();
                            for _ in 0..100 {
                                let at = [
                                    ids[rnd(&mut seed, leaves)],
                                    ids[rnd(&mut seed, leaves)],
                                    ids[rnd(&mut seed, leaves)],
                                ];
                                let t = Instant::now();
                                m.read_cell(cube, &at).unwrap();
                                points.push(t.elapsed());
                            }
                            // One group on every position: about 12K cells.
                            let at =
                                [groups[rnd(&mut seed, 20)], groups[rnd(&mut seed, 20)], groups[rnd(&mut seed, 20)]];
                            let t = Instant::now();
                            m.read_cell(cube, &at).unwrap();
                            cons.push(t.elapsed());
                        }
                        (points, cons)
                    })
                })
                .collect();
            let writers: Vec<_> = (0..writers)
                .map(|w| {
                    let (db, ids, stop) = (&db, &ids, &stop);
                    s.spawn(move || {
                        let mut seed = 1000 + w as u64;
                        let mut batches = Vec::new();
                        while !stop.load(Ordering::Relaxed) {
                            let batch: Vec<CellWrite> = (0..1000)
                                .map(|_| CellWrite {
                                    coords: vec![
                                        ids[rnd(&mut seed, leaves)],
                                        ids[rnd(&mut seed, leaves)],
                                        ids[rnd(&mut seed, leaves)],
                                    ],
                                    value: CellValue::Number(2.0),
                                })
                                .collect();
                            let t = Instant::now();
                            db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: batch }]).unwrap();
                            batches.push(t.elapsed());
                        }
                        batches
                    })
                })
                .collect();
            std::thread::sleep(period);
            stop.store(true, Ordering::Relaxed);
            let (mut points, mut cons) = (Vec::new(), Vec::new());
            for r in readers {
                let (p, c) = r.join().unwrap();
                points.extend(p);
                cons.extend(c);
            }
            let batches: Vec<Duration> = writers.into_iter().flat_map(|w| w.join().unwrap()).collect();
            (points, cons, batches)
        });
        println!("{writers} writers (4 readers, {period:?}): runs {}", cube.storage().1.len());
        println!("  point reads: {}", percentiles(points));
        println!("  group consolidations: {}", percentiles(groups_read));
        if !batches.is_empty() {
            println!(
                "  write batches of 1000: {} ({:.0} cells/s)",
                percentiles(batches.clone()),
                batches.len() as f64 * 1000.0 / period.as_secs_f64()
            );
        }
        while cube.merging() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// MDX engine over a 10M-cell cube (`SALTYDB_MDX_CELLS`): a 4M-cell leaf
/// grid (dense and NON EMPTY), set functions over cell values (FILTER,
/// TOPCOUNT, ORDER), a crossjoin, and consolidated grids.
#[test]
#[ignore = "performance measurement"]
fn mdx_engine() {
    let cells: usize = std::env::var("SALTYDB_MDX_CELLS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000_000);
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("X", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    for d in ["Customer", "Month", "Product"] {
        dim(&mut ops, d, "All", &names, 100, "G");
    }
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Customer".into(), "Month".into(), "Product".into()],
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Sales").unwrap().clone();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(&cube, &[n.as_str().into(), "e0".into(), "e0".into()]).unwrap()[0])
        .collect();
    drop(model);
    let mut seed = 5u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let mut written = 0;
    while written < cells {
        let batch: Vec<CellWrite> = (0..100_000.min(cells - written))
            .map(|_| CellWrite {
                coords: vec![ids[rnd(leaves)], ids[rnd(leaves)], ids[rnd(leaves)]],
                value: CellValue::Number((rnd(1000) + 1) as f64),
            })
            .collect();
        written += batch.len();
        db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: batch }]).unwrap();
    }
    saltydb_core::cube::set_idle_merge_ms(3_600_000);
    while cube.storage().1.len() != 1 {
        while cube.merging() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        cube.compact_now();
    }
    let queries = [
        ("leaf grid 2000 x 2000 (4M cells)", concat!("SELECT {", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Customer].[Customer])}, 0)} ON 0, {", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Product].[Product])}, 0)} ON 1 FROM [Sales] WHERE ([Month].[Month].[e1])")),
        ("leaf grid 2000 x 2000 NON EMPTY", concat!("SELECT NON EMPTY {", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Customer].[Customer])}, 0)} ON 0, NON EMPTY {", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Product].[Product])}, 0)} ON 1 FROM [Sales] WHERE ([Month].[Month].[e1])")),
        ("consolidated grid 20 x 20 groups", "SELECT {[Customer].[Customer].[All].Children} ON 0, {[Product].[Product].[All].Children} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])"),
        ("groups x leaves 20 x 2000", concat!("SELECT {[Customer].[Customer].[All].Children} ON 0, {", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Product].[Product])}, 0)} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])")),
        ("FILTER 20 groups by value", "SELECT {FILTER({[Customer].[Customer].[All].Children}, [Sales].([Month].[Month].[All], [Product].[Product].[All]) > 2500000)} ON 0 FROM [Sales] WHERE ([Month].[Month].[All], [Product].[Product].[All])"),
        ("FILTER 2000 leaves by value", concat!("SELECT {FILTER({", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Customer].[Customer])}, 0)}, [Sales].([Month].[Month].[All], [Product].[Product].[All]) > 2500000)} ON 0 FROM [Sales] WHERE ([Month].[Month].[All], [Product].[Product].[All])")),
        ("TOPCOUNT 10 of 2000 customers", concat!("SELECT {TOPCOUNT({", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Customer].[Customer])}, 0)}, 10, [Sales].([Month].[Month].[All], [Product].[Product].[All]))} ON 0 FROM [Sales] WHERE ([Month].[Month].[All], [Product].[Product].[All])")),
        ("ORDER 2000 customers by value", concat!("SELECT {ORDER({", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Customer].[Customer])}, 0)}, [Sales].([Month].[Month].[All], [Product].[Product].[All]), BDESC)} ON 0 FROM [Sales] WHERE ([Month].[Month].[All], [Product].[Product].[All])")),
        ("crossjoin 2000 x 20 on one axis", concat!("SELECT {CROSSJOIN({", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Customer].[Customer])}, 0)}, {[Product].[Product].[All].Children})} ON 0 FROM [Sales] WHERE ([Month].[Month].[All])")),
    ];
    // Zero-suppressed crossjoins far larger than the stored cells.
    for (name, mdx) in [
        (
            "NON EMPTY customers x products (4M tuples) x 1 month",
            concat!(
                "SELECT {[Month].[Month].[e1]} ON 0, NON EMPTY {CROSSJOIN({",
                name_prefix!(),
                "FILTERBYLEVEL({",
                name_prefix!(),
                "SUBSETALL([Customer].[Customer])}, 0)}, {",
                name_prefix!(),
                "FILTERBYLEVEL({",
                name_prefix!(),
                "SUBSETALL([Product].[Product])}, 0)})} ON 1 FROM [Sales]"
            )
            .to_string(),
        ),
        (
            "NON EMPTY customers x products (4M tuples) x 20 month groups",
            concat!(
                "SELECT {[Month].[Month].[All].Children} ON 0, NON EMPTY {CROSSJOIN({",
                name_prefix!(),
                "FILTERBYLEVEL({",
                name_prefix!(),
                "SUBSETALL([Customer].[Customer])}, 0)}, {",
                name_prefix!(),
                "FILTERBYLEVEL({",
                name_prefix!(),
                "SUBSETALL([Product].[Product])}, 0)})} ON 1 FROM [Sales]"
            )
            .to_string(),
        ),
        (
            "NON EMPTY 100 customers x months x products (400M tuples) on one axis",
            concat!(
                "SELECT NON EMPTY {{[Customer].[Customer].[G3].Children} * {",
                name_prefix!(),
                "FILTERBYLEVEL({",
                name_prefix!(),
                "SUBSETALL([Month].[Month])}, 0)} * {",
                name_prefix!(),
                "FILTERBYLEVEL({",
                name_prefix!(),
                "SUBSETALL([Product].[Product])}, 0)}} ON 0 FROM [Sales]"
            )
            .to_string(),
        ),
        (
            "NON EMPTY customers x products (4M tuples) x 2 month groups",
            concat!(
                "SELECT {[Month].[Month].[G3], [Month].[Month].[G4]} ON 0, NON EMPTY {CROSSJOIN({",
                name_prefix!(),
                "FILTERBYLEVEL({",
                name_prefix!(),
                "SUBSETALL([Customer].[Customer])}, 0)}, {",
                name_prefix!(),
                "FILTERBYLEVEL({",
                name_prefix!(),
                "SUBSETALL([Product].[Product])}, 0)})} ON 1 FROM [Sales]"
            )
            .to_string(),
        ),
    ] {
        let q = mdx::parse_query(&mdx).unwrap();
        let t = std::time::Instant::now();
        match mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll) {
            Ok(r) => println!(
                "{name}: {:?} ({} tuples on the last axis, {} cells)",
                t.elapsed(),
                r.axes.last().map_or(0, |a| a.tuples.len()),
                r.cells.len()
            ),
            Err(e) => println!("{name}: failed after {:?}: {e}", t.elapsed()),
        }
    }
    for (name, mdx) in queries {
        let q = mdx::parse_query(mdx).unwrap();
        let mut times = Vec::new();
        for _ in 0..3 {
            // A write between runs: caches brought up to date, not reused as is.
            db.execute(vec![Op::WriteCells {
                cube: "Sales".into(),
                cells: vec![CellWrite {
                    coords: vec![ids[0], ids[0], ids[0]],
                    value: CellValue::Number(times.len() as f64 + 1.0),
                }],
            }])
            .unwrap();
            let t = std::time::Instant::now();
            let r = mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
            times.push((t.elapsed(), r.cells.len()));
        }
        println!("{name}: {:?} then {:?} then {:?} ({} cells)", times[0].0, times[1].0, times[2].0, times[0].1);
    }
    // The read alone for the 20 x 2000 consolidated grid, warm.
    let m = db.model();
    let groups: Vec<u32> = (0..20)
        .map(|g| m.resolve(&cube, &[format!("G{g}").as_str().into(), "e0".into(), "e0".into()]).unwrap()[0])
        .collect();
    let all = m.resolve(&cube, &["e0".into(), "All".into(), "e0".into()]).unwrap()[1];
    let coords: Vec<Vec<u32>> = groups.iter().flat_map(|g| ids.iter().map(move |p| vec![*g, all, *p])).collect();
    let refs: Vec<&[u32]> = coords.iter().map(Vec::as_slice).collect();
    for _ in 0..3 {
        let t = std::time::Instant::now();
        let v = m.read_many(&cube, &refs).unwrap();
        println!("read_many 20 x 2000 consolidated: {:?} ({} values)", t.elapsed(), v.len());
    }
    for i in 0..3 {
        db.execute(vec![Op::WriteCells {
            cube: "Sales".into(),
            cells: vec![CellWrite { coords: vec![ids[0], ids[0], ids[0]], value: CellValue::Number(50.0 + i as f64) }],
        }])
        .unwrap();
        let t = std::time::Instant::now();
        let v = m.read_many(&cube, &refs).unwrap();
        println!("read_many 20 x 2000 consolidated after a write: {:?} ({} values)", t.elapsed(), v.len());
    }
}

/// The write path on a loaded cube (`SALTYDB_WRITE_CELLS`, default 5M):
/// batches of new cells, of overwrites and of single cells, in cells per
/// second, and a bulk load from empty.
#[test]
#[ignore = "performance measurement"]
fn write_path() {
    let cells: usize = std::env::var("SALTYDB_WRITE_CELLS").ok().and_then(|v| v.parse().ok()).unwrap_or(5_000_000);
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("W", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    for d in ["Customer", "Month", "Product"] {
        dim(&mut ops, d, "All", &names, 100, "G");
    }
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Customer".into(), "Month".into(), "Product".into()],
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Sales").unwrap().clone();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(&cube, &[n.as_str().into(), "e0".into(), "e0".into()]).unwrap()[0])
        .collect();
    drop(model);
    let mut seed = 9u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let t = std::time::Instant::now();
    let mut written = 0;
    let mut sample: Vec<Vec<u32>> = Vec::new();
    while written < cells {
        let batch: Vec<CellWrite> = (0..100_000.min(cells - written))
            .map(|_| CellWrite {
                coords: vec![ids[rnd(leaves)], ids[rnd(leaves)], ids[rnd(leaves)]],
                value: CellValue::Number(1.0),
            })
            .collect();
        if sample.len() < 200_000 {
            sample.extend(batch.iter().take(20_000).map(|c| c.coords.clone()));
        }
        written += batch.len();
        db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: batch }]).unwrap();
    }
    println!("bulk load: {:.0} cells/s", cells as f64 / t.elapsed().as_secs_f64());
    while cube.merging() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let run = |label: &str, batches: usize, size: usize, make: &mut dyn FnMut(usize) -> Vec<u32>| {
        let all: Vec<Vec<CellWrite>> = (0..batches)
            .map(|b| {
                (0..size)
                    .map(|i| CellWrite { coords: make(b * size + i), value: CellValue::Number(2.0 + b as f64) })
                    .collect()
            })
            .collect();
        let t = std::time::Instant::now();
        for batch in all {
            db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: batch }]).unwrap();
        }
        let e = t.elapsed();
        println!(
            "{label}: {:.0} cells/s ({:?} per batch of {size})",
            (batches * size) as f64 / e.as_secs_f64(),
            e / batches as u32
        );
    };
    let mut seed2 = 77u64;
    let mut rnd2 = |n: usize| {
        seed2 = saltydb_core::xorshift(seed2);
        (seed2 % n as u64) as usize
    };
    run("new cells, batches of 1000", 200, 1000, &mut |_| {
        vec![ids[rnd2(leaves)], ids[rnd2(leaves)], ids[rnd2(leaves)]]
    });
    run("overwrites, batches of 1000", 200, 1000, &mut |i| sample[i % sample.len()].clone());
    run("new cells, one per write", 20_000, 1, &mut |_| vec![ids[rnd2(leaves)], ids[rnd2(leaves)], ids[rnd2(leaves)]]);
    run("overwrites, one per write", 20_000, 1, &mut |i| sample[(i * 7) % sample.len()].clone());
}

/// The process interpreter: loops of arithmetic, string building, cell
/// reads and cell writes, per iteration.
#[test]
#[ignore = "performance measurement"]
fn process_loops() {
    use saltydb_ti as ti;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let rows: Vec<String> = (0..2000).map(|i| format!("r{i}")).collect();
    let cols: Vec<String> = (0..500).map(|i| format!("c{i}")).collect();
    dim(&mut ops, "R", "AllR", &rows, 100, "RG");
    dim(&mut ops, "C", "AllC", &cols, 100, "CG");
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
    // A process called for every iteration: twenty lines of its own.
    let mut helper = ti::Process::new("Helper");
    helper.parameters = vec![ti::Parameter {
        name: "pN".into(),
        kind: ti::VarKind::Numeric,
        value: ti::ParamValue::Number(0.0),
        prompt: String::new(),
    }];
    helper.prolog = (0..20)
        .map(|i| {
            format!(
                "v{i} = pN * {i} + MOD(pN, {});
",
                i + 2
            )
        })
        .collect();
    db.execute(vec![Op::SetProcess { process: helper }]).unwrap();
    let n = 500_000;
    for (label, body) in [
        ("arithmetic", "x = x + i * 2 - MOD(i, 7);".to_string()),
        ("arithmetic without a function", "x = x + i * 2 - i / 7;".to_string()),
        ("a comparison of strings", "IF('r' | 'x' @= 'RX'); x = x + 1; ENDIF;".to_string()),
        ("string building", "s = 'r' | NumberToString(MOD(i, 2000)) | '-' | TRIM(STR(i, 8, 0));".to_string()),
        ("CellPutN", "CellPutN(i, 'Grid', 'r' | NumberToString(MOD(i, 2000)), 'c' | NumberToString(MOD(i, 500)));".to_string()),
        ("CellGetN", "x = x + CellGetN('Grid', 'r' | NumberToString(MOD(i, 2000)), 'c' | NumberToString(MOD(i, 500)));".to_string()),
        ("CellGetN of a total", "x = x + CellGetN('Grid', 'RG' | NumberToString(MOD(i, 20)), 'AllC');".to_string()),
        ("CellIncrementN", "CellIncrementN(1, 'Grid', 'r' | NumberToString(MOD(i, 2000)), 'c' | NumberToString(MOD(i, 500)));".to_string()),
        ("CellPutN then CellGetN", "CellPutN(i, 'Grid', 'r' | NumberToString(MOD(i, 2000)), 'c' | NumberToString(MOD(i, 500))); x = x + CellGetN('Grid', 'r' | NumberToString(MOD(i, 1999)), 'c' | NumberToString(MOD(i, 499)));".to_string()),
        ("ExecuteProcess of 20 lines", "ExecuteProcess('Helper', 'pN', i);".to_string()),
        ("DIMIX and ELLEV", "x = x + DIMIX('R', 'r' | NumberToString(MOD(i, 2000))) + ELLEV('R', 'AllR');".to_string()),
    ] {
        let mut p = ti::Process::new("Loop");
        p.prolog = format!("i = 1; x = 0; WHILE(i <= {n}); {body} i = i + 1; END;");
        let t = std::time::Instant::now();
        let out = ti::execute_definition(&db, &p, &[], &env).unwrap();
        let e = t.elapsed();
        println!("{label}: {:?} for {n} iterations ({:.0} ns each), {:?}", e, e.as_nanos() as f64 / n as f64, out.status);
    }
}

/// The parts of a cell write as a process makes it, through the engine's
/// own interface: resolving the names, and staging one cell in a
/// transaction (`cargo test --release -p saltydb-core --test query_perf write_path_parts -- --ignored --nocapture`).
#[test]
#[ignore = "performance measurement"]
fn write_path_parts() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let rows: Vec<String> = (0..2000).map(|i| format!("r{i}")).collect();
    let cols: Vec<String> = (0..500).map(|i| format!("c{i}")).collect();
    dim(&mut ops, "R", "AllR", &rows, 100, "RG");
    dim(&mut ops, "C", "AllC", &cols, 100, "CG");
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
    db.execute(ops).unwrap();
    let n = 500_000usize;
    let mut txn = db.begin();
    let t = std::time::Instant::now();
    let mut sum = 0u64;
    for i in 0..n {
        let m = txn.model();
        let cube = m.cube("Grid").unwrap();
        let coords = m.resolve(cube, &[rows[i % 2000].as_str().into(), cols[i % 500].as_str().into()]).unwrap();
        sum += u64::from(coords[0]);
    }
    println!("the model and a cell's names resolved: {:.0} ns each ({sum})", t.elapsed().as_nanos() as f64 / n as f64);
    let m = txn.model();
    let cube = m.cube("Grid").unwrap().clone();
    let coords: Vec<Vec<u32>> = (0..n)
        .map(|i| m.resolve(&cube, &[rows[i % 2000].as_str().into(), cols[i % 500].as_str().into()]).unwrap())
        .collect();
    drop(m);
    let t = std::time::Instant::now();
    for (i, k) in coords.iter().enumerate() {
        txn.execute(vec![Op::WriteCells {
            cube: "Grid".into(),
            cells: vec![CellWrite { coords: k.clone(), value: CellValue::Number(i as f64 + 1.0) }],
        }])
        .unwrap();
    }
    println!("one cell staged in a transaction: {:.0} ns each", t.elapsed().as_nanos() as f64 / n as f64);
    let t = std::time::Instant::now();
    let mut x = 0.0;
    for k in &coords {
        if let CellValue::Number(v) = txn.read_cell(&cube, k).unwrap() {
            x += v;
        }
    }
    println!("one cell read through the transaction: {:.0} ns each ({x})", t.elapsed().as_nanos() as f64 / n as f64);
    let t = std::time::Instant::now();
    txn.commit().unwrap();
    println!("committed in {:?}", t.elapsed());
}

/// Single edits of a large dimension: one element, one edge, one write
/// after them, with and without a cube over the dimension.
#[test]
#[ignore = "performance measurement"]
fn dimension_edits() {
    let n = 200_000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("E", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let add =
        |n: String, t| Op::AddElement { dimension: "R".into(), hierarchy: String::new(), name: n, element_type: t };
    let edge = |c: String| Op::AddEdge {
        dimension: "R".into(),
        hierarchy: String::new(),
        parent: "All".into(),
        child: c,
        weight: 1.0,
    };
    let mut ops = vec![Op::CreateDimension { name: "R".into() }, Op::CreateDimension { name: "C".into() }];
    ops.push(add("All".into(), ElementType::Consolidated));
    for i in 0..n {
        ops.push(add(format!("R{i}"), ElementType::Numeric));
        ops.push(edge(format!("R{i}")));
    }
    for i in 0..50 {
        ops.push(Op::AddElement {
            dimension: "C".into(),
            hierarchy: String::new(),
            name: format!("C{i}"),
            element_type: ElementType::Numeric,
        });
    }
    let t = std::time::Instant::now();
    db.execute(ops).unwrap();
    println!("dimension of {n} elements built in {:?}", t.elapsed());
    let round = |label: &str, k: usize| {
        let t = std::time::Instant::now();
        for i in 0..20 {
            db.execute(vec![add(format!("new{k}_{i}"), ElementType::Numeric)]).unwrap();
        }
        println!("{label}: one element added: {:?}", t.elapsed() / 20);
        let t = std::time::Instant::now();
        for i in 0..20 {
            db.execute(vec![edge(format!("new{k}_{i}"))]).unwrap();
        }
        println!("{label}: one edge added: {:?}", t.elapsed() / 20);
    };
    {
        let model = db.model();
        let d = model.dimension("R").unwrap();
        let t = std::time::Instant::now();
        let copy: saltydb_core::dimension::Dimension = (**d).clone();
        println!("copy of the dimension: {:?}", t.elapsed());
        let t = std::time::Instant::now();
        drop(copy);
        println!("copy dropped: {:?}", t.elapsed());
    }
    round("no cube", 0);
    db.execute(vec![Op::CreateCube { name: "X".into(), dimensions: vec!["R".into(), "C".into()] }]).unwrap();
    round("empty cube", 1);
    let cells: Vec<CellWrite> = {
        let model = db.model();
        let cube = model.cube("X").unwrap();
        (0..100_000)
            .map(|i| CellWrite {
                coords: model
                    .resolve(cube, &[format!("R{}", i * 2).as_str().into(), format!("C{}", i % 50).as_str().into()])
                    .unwrap(),
                value: CellValue::Number(1.0),
            })
            .collect()
    };
    db.execute(vec![Op::WriteCells { cube: "X".into(), cells }]).unwrap();
    round("cube of 100K cells", 2);
}

/// Set functions over a long flat list of members: ordering that keeps the
/// hierarchy (the default of `Order`), and set differences.
#[test]
#[ignore = "performance measurement"]
fn large_set_functions() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("S", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let n = 30_000usize;
    let leaves: Vec<String> = (0..n).map(|i| format!("k{i}")).collect();
    let mut ops = Vec::new();
    dim(&mut ops, "Item", "AllItems", &leaves, 300, "IG");
    ops.push(Op::CreateDimension { name: "Fig".into() });
    ops.push(Op::AddElement {
        dimension: "Fig".into(),
        hierarchy: String::new(),
        name: "v".into(),
        element_type: ElementType::Numeric,
    });
    // A second dimension of 100 sides, each with a region.
    let sides: Vec<String> = (0..100).map(|i| format!("s{i}")).collect();
    dim(&mut ops, "Side", "AllSides", &sides, 100, "SG");
    let set_attr = |d: &str, e: &str, a: &str, v: &str| Op::SetAttribute {
        dimension: d.into(),
        hierarchy: String::new(),
        element: e.into(),
        attribute: a.into(),
        value: Some(saltydb_core::AttrValue::Text(v.into())),
    };
    ops.push(Op::AddAttribute {
        dimension: "Item".into(),
        name: "Colour".into(),
        kind: saltydb_core::AttributeKind::String,
    });
    ops.push(Op::AddAttribute {
        dimension: "Side".into(),
        name: "Region".into(),
        kind: saltydb_core::AttributeKind::String,
    });
    for (i, l) in leaves.iter().enumerate() {
        ops.push(set_attr("Item", l, "Colour", ["Red", "Green", "Blue"][i % 3]));
    }
    for (i, sd) in sides.iter().enumerate() {
        ops.push(set_attr("Side", sd, "Region", if i % 4 == 0 { "North" } else { "South" }));
    }
    ops.push(Op::CreateCube { name: "Items".into(), dimensions: vec!["Item".into(), "Fig".into(), "Side".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Items").unwrap().clone();
    let first = model.resolve(&cube, &["k0".into(), "v".into(), "s0".into()]).unwrap();
    let ids: Vec<u32> = leaves
        .iter()
        .map(|l| model.resolve(&cube, &[l.as_str().into(), "v".into(), "s0".into()]).unwrap()[0])
        .collect();
    let cells: Vec<CellWrite> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| CellWrite {
            coords: vec![*id, first[1], first[2]],
            value: CellValue::Number(((i * 7919) % 10_007) as f64),
        })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Items".into(), cells }]).unwrap();
    let model = db.model();
    let all = concat!(name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Item].[Item])}, 0)");
    for (name, mdx) in [
        ("ORDER 30000 leaves, DESC (hierarchy kept)", format!("SELECT {{ORDER({{{all}}}, [Fig].[Fig].[v], DESC)}} ON 0 FROM [Items] WHERE ([Fig].[Fig].[v])")),
        ("ORDER 30000 leaves, BDESC", format!("SELECT {{ORDER({{{all}}}, [Fig].[Fig].[v], BDESC)}} ON 0 FROM [Items] WHERE ([Fig].[Fig].[v])")),
        ("FILTER 30000 leaves by value", format!("SELECT {{FILTER({{{all}}}, [Fig].[Fig].[v] > 5000)}} ON 0 FROM [Items] WHERE ([Fig].[Fig].[v])")),
        ("TOPCOUNT 100 of 30000 leaves", format!("SELECT {{TOPCOUNT({{{all}}}, 100, [Fig].[Fig].[v])}} ON 0 FROM [Items] WHERE ([Fig].[Fig].[v])")),
        ("EXCEPT 30000 leaves, 15000 of them", format!("SELECT {{EXCEPT({{{all}}}, {{HEAD({{{all}}}, 15000)}})}} ON 0 FROM [Items] WHERE ([Fig].[Fig].[v])")),
        ("INTERSECT 30000 leaves, 15000 of them", format!("SELECT {{INTERSECT({{{all}}}, {{TAIL({{{all}}}, 15000)}})}} ON 0 FROM [Items] WHERE ([Fig].[Fig].[v])")),
        // A limit over a filter; conditions and keys that read no cell.
        ("HEAD 10 of FILTER 30000 leaves by value", format!("SELECT {{HEAD(FILTER({{{all}}}, [Fig].[Fig].[v] > 0), 10)}} ON 0 FROM [Items] WHERE ([Fig].[Fig].[v], [Side].[Side].[s0])")),
        ("FILTER 30000 leaves by attribute", format!("SELECT {{FILTER({{{all}}}, [Item].[Item].CurrentMember.Properties('Colour') = 'Red')}} ON 0 FROM [Items] WHERE ([Fig].[Fig].[v], [Side].[Side].[s0])")),
        ("ORDER 30000 leaves by attribute", format!("SELECT {{ORDER({{{all}}}, [Item].[Item].CurrentMember.Properties('Colour'), BASC)}} ON 0 FROM [Items] WHERE ([Fig].[Fig].[v], [Side].[Side].[s0])")),
        ("FILTER 100 sides x 3000 leaves by the side's region", format!("SELECT {{FILTER(CROSSJOIN({{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([Side].[Side])}}, 0)}}, {{HEAD({{{all}}}, 3000)}}), [Side].[Side].CurrentMember.Properties('Region') = 'North')}} ON 0 FROM [Items] WHERE ([Fig].[Fig].[v])")),
        (concat!(name_prefix!(), "SORT 30000 leaves"), format!("SELECT {{{NAME_PREFIX}SORT({{{all}}}, ASC)}} ON 0 FROM [Items] WHERE ([Fig].[Fig].[v], [Side].[Side].[s0])")),
        (concat!(name_prefix!(), "FILTERBYPATTERN 30000 leaves"), format!("SELECT {{{NAME_PREFIX}FILTERBYPATTERN({{{all}}}, \"*7*\")}} ON 0 FROM [Items] WHERE ([Fig].[Fig].[v], [Side].[Side].[s0])")),
    ] {
        let q = mdx::parse_query(&mdx).unwrap();
        let t = std::time::Instant::now();
        let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
        println!("{name}: {:?} ({} cells)", t.elapsed(), r.cells.len());
    }
}

/// Set functions over 30,000 tuples of two hierarchies (300 items by 100
/// sides) beside the same over 30,000 members of one: a set of tuples
/// should cost what a set of members of its size does. Each query is run
/// three times and the best is given.
#[test]
#[ignore = "performance measurement"]
fn set_functions_over_tuples() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let long: Vec<String> = (0..30_000).map(|i| format!("L{i}")).collect();
    let items: Vec<String> = (0..300).map(|i| format!("k{i}")).collect();
    let sides: Vec<String> = (0..100).map(|i| format!("s{i}")).collect();
    let mut ops = Vec::new();
    dim(&mut ops, "Long", "AllLong", &long, 300, "LG");
    dim(&mut ops, "Item", "AllItems", &items, 30, "IG");
    dim(&mut ops, "Side", "AllSides", &sides, 10, "SG");
    ops.push(Op::CreateDimension { name: "Fig".into() });
    ops.push(Op::AddElement {
        dimension: "Fig".into(),
        hierarchy: String::new(),
        name: "v".into(),
        element_type: ElementType::Numeric,
    });
    ops.push(Op::CreateCube {
        name: "Pairs".into(),
        dimensions: vec!["Long".into(), "Item".into(), "Side".into(), "Fig".into()],
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Pairs").unwrap().clone();
    let id = |l: &str, k: &str, s: &str| model.resolve(&cube, &[l.into(), k.into(), s.into(), "v".into()]).unwrap();
    let value = |i: usize| CellValue::Number(((i * 7919) % 10_007) as f64);
    // The same 30,000 values along the long hierarchy and over the pairs.
    let mut cells: Vec<CellWrite> = Vec::new();
    for (i, l) in long.iter().enumerate() {
        cells.push(CellWrite { coords: id(l, "k0", "s0"), value: value(i) });
    }
    for (i, k) in items.iter().enumerate() {
        for (j, s) in sides.iter().enumerate() {
            if i + j > 0 {
                cells.push(CellWrite { coords: id("L0", k, s), value: value(i * 100 + j) });
            }
        }
    }
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Pairs".into(), cells }]).unwrap();
    let model = db.model();
    let leaves = |d: &str| format!("{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([{d}].[{d}])}}, 0)");
    let one = leaves("Long");
    let two = format!("CROSSJOIN({{{}}}, {{{}}})", leaves("Item"), leaves("Side"));
    let at_one = "WHERE ([Item].[Item].[k0], [Side].[Side].[s0], [Fig].[Fig].[v])";
    let at_two = "WHERE ([Long].[Long].[L0], [Fig].[Fig].[v])";
    let me_one = "[Long].[Long].CurrentMember";
    let me_two = "([Item].[Item].CurrentMember, [Side].[Side].CurrentMember)";
    let mut cases: Vec<(String, String)> = Vec::new();
    for (what, set, at, me, name) in [
        ("members", &one, at_one, me_one, "[Long].[Long].CurrentMember.Name <> 'L7'"),
        (
            "tuples",
            &two,
            at_two,
            me_two,
            "[Item].[Item].CurrentMember.Name <> 'k7' OR [Side].[Side].CurrentMember.Name <> 's7'",
        ),
    ] {
        let q = |body: String| format!("SELECT {{{body}}} ON 0 FROM [Pairs] {at}");
        let per_cell = |member: String| {
            format!(
                "WITH SET [S] AS {{{set}}} MEMBER [Fig].[Fig].[n] AS {member} SELECT {{[Fig].[Fig].[n]}} ON 0, \
                 {{HEAD({{{set}}}, 200)}} ON 1 FROM [Pairs] {}",
                at.replace(", [Fig].[Fig].[v]", "")
            )
        };
        cases.extend([
            (format!("the set alone, 30000 {what}"), q(set.clone())),
            (format!("FILTER 30000 {what} by value"), q(format!("FILTER({{{set}}}, [Fig].[Fig].[v] > 5000)"))),
            (format!("FILTER 30000 {what} by name"), q(format!("FILTER({{{set}}}, {name})"))),
            (
                format!("EXCEPT 30000 {what}, 15000 of them"),
                q(format!("EXCEPT({{{set}}}, {{HEAD({{{set}}}, 15000)}})")),
            ),
            (
                format!("INTERSECT 30000 {what}, 15000 of them"),
                q(format!("INTERSECT({{{set}}}, {{TAIL({{{set}}}, 15000)}})")),
            ),
            (format!("GENERATE 30000 {what}, each itself"), q(format!("GENERATE({{{set}}}, {{{me}}})"))),
            (
                format!("GENERATE 30000 {what}, each itself where over a value"),
                q(format!("GENERATE({{{set}}}, FILTER({{{me}}}, [Fig].[Fig].[v] > 5000))")),
            ),
            (
                format!("200 cells: COUNT of FILTER of 30000 {what}"),
                per_cell("COUNT(FILTER([S], ([Fig].[Fig].[v]) > 5000))".to_string()),
            ),
            (
                format!("200 cells: COUNT of EXCEPT of 30000 {what} and the cell's"),
                per_cell(format!("COUNT(EXCEPT([S], {{{me}}}))")),
            ),
            (
                format!("200 cells: first of FILTER of 30000 {what}"),
                per_cell("FILTER([S], ([Fig].[Fig].[v]) > 5000).Item(0).Item(0).Name".to_string()),
            ),
            (
                format!("200 cells: first of EXCEPT of 30000 {what} and the cell's"),
                per_cell(format!("EXCEPT([S], {{{me}}}).Item(0).Item(0).Name")),
            ),
            (
                format!("200 cells: first of GENERATE of 30000 {what}"),
                per_cell(format!("GENERATE([S], {{{me}}}).Item(0).Item(0).Name")),
            ),
        ]);
    }
    cases.extend([
        (
            "GENERATE 300 items, the top 3 of 100 sides of each".to_string(),
            format!(
                "SELECT {{GENERATE({{{}}}, TOPCOUNT(CROSSJOIN({{[Item].[Item].CurrentMember}}, {{{}}}), 3, [Fig].[Fig].[v]))}} ON 0 FROM [Pairs] {at_two}",
                leaves("Item"),
                leaves("Side")
            ),
        ),
        (
            "200 cells: first of a CROSSJOIN of 300 by 100".to_string(),
            format!(
                "WITH MEMBER [Fig].[Fig].[n] AS CROSSJOIN({{{}}}, {{[Side].[Side].CurrentMember.Parent.Children}}).Item(0).Item(0).Name \
                 SELECT {{[Fig].[Fig].[n]}} ON 0, {{HEAD({{{two}}}, 200)}} ON 1 FROM [Pairs] WHERE ([Long].[Long].[L0])",
                leaves("Item")
            ),
        ),
    ]);
    // A count compared with a number written out stops at the tuple that
    // settles it; with one worked out (`0 + 0`) the whole set is counted.
    for (what, zero) in [("any", "0"), ("any, the whole counted", "0 + 0")] {
        cases.extend([
            (
                format!("FILTER 300 items by whether {what} of 100 sides is over a value"),
                format!(
                    "SELECT {{FILTER({{{}}}, COUNT(FILTER({{{}}}, [Fig].[Fig].[v] > 5000)) > {zero})}} ON 0 FROM [Pairs] {at_two}",
                    leaves("Item"),
                    leaves("Side")
                ),
            ),
            (
                format!("200 cells: whether {what} of 30000 tuples but the cell's is left"),
                format!(
                    "WITH SET [S] AS {{{two}}} MEMBER [Fig].[Fig].[n] AS IIF(COUNT(EXCEPT([S], {{{me_two}}})) > {zero}, 1, 0)                      SELECT {{[Fig].[Fig].[n]}} ON 0, {{HEAD({{{two}}}, 200)}} ON 1 FROM [Pairs] WHERE ([Long].[Long].[L0])"
                ),
            ),
            (
                format!("200 cells: whether {what} of 30000 members, drilled down, is first"),
                format!(
                    "WITH MEMBER [Fig].[Fig].[n] AS IIF({NAME_PREFIX}DRILLDOWNMEMBER({{[Long].[Long].[AllLong], [Long].[Long].CurrentMember}}, ALL, RECURSIVE).Item({zero}).Item(0).Name = 'AllLong', 1, 0)                      SELECT {{[Fig].[Fig].[n]}} ON 0, {{HEAD({{{one}}}, 200)}} ON 1 FROM [Pairs] WHERE ([Item].[Item].[k0], [Side].[Side].[s0])"
                ),
            ),
        ]);
    }
    // What an item is taken from, at each of 200 cells, over members and
    // over tuples.
    for (what, set, me, rows, at) in [
        ("members", &one, me_one, &one, "WHERE ([Item].[Item].[k0], [Side].[Side].[s0])"),
        ("tuples", &two, me_two, &two, "WHERE ([Long].[Long].[L0])"),
    ] {
        for (name, from) in [
            ("a set and the cell's, no tuple twice", format!("DISTINCT({{{me}, [S]}})")),
            ("a set with the cell's added", format!("({{{me}}} + [S])")),
            ("a set less the cell's", format!("([S] - {{{me}}})")),
            ("a filter of a set less the cell's", format!("FILTER(EXCEPT([S], {{{me}}}), ([Fig].[Fig].[v]) > 5000)")),
            (
                "a filter of a filter",
                "FILTER(FILTER([S], ([Fig].[Fig].[v]) > 2000), ([Fig].[Fig].[v]) < 8000)".to_string(),
            ),
            ("a set in order less the cell's", format!("EXCEPT(ORDER([S], ([Fig].[Fig].[v]), BDESC), {{{me}}})")),
            ("a set, the cell's put first", format!("HIERARCHIZE({{{me}, [S]}})")),
            ("the last of a set less the cell's", format!("TAIL(EXCEPT([S], {{{me}}}), 1)")),
        ] {
            cases.push((
                format!("200 cells: first of {name}, 30000 {what}"),
                format!(
                    "WITH SET [S] AS {{{set}}} MEMBER [Fig].[Fig].[n] AS {from}.Item(0).Item(0).Name                      SELECT {{[Fig].[Fig].[n]}} ON 0, {{HEAD({{{rows}}}, 200)}} ON 1 FROM [Pairs] {at}"
                ),
            ));
        }
    }
    cases.extend([
        ("HEAD 10 of the members of 30000".to_string(), format!("SELECT {{HEAD([Long].[Long].Members, 10)}} ON 0 FROM [Pairs] {at_one}")),
        ("HEAD 10 of the leaves of 30000".to_string(), format!("SELECT {{HEAD({one}, 10)}} ON 0 FROM [Pairs] {at_one}")),
        ("HEAD 10 of the descendants of 30000".to_string(), format!("SELECT {{HEAD(DESCENDANTS([Long].[Long].[AllLong]), 10)}} ON 0 FROM [Pairs] {at_one}")),
        ("200 cells: first leaf under the cell's parent's parent".to_string(), format!(
            "WITH MEMBER [Fig].[Fig].[n] AS DESCENDANTS([Long].[Long].CurrentMember.Parent.Parent, 2).Item(0).Item(0).Name              SELECT {{[Fig].[Fig].[n]}} ON 0, {{HEAD({one}, 200)}} ON 1 FROM [Pairs] WHERE ([Item].[Item].[k0], [Side].[Side].[s0])")),
        ("200 cells: first leaf under the cell's parent's parent, by level".to_string(), format!(
            "WITH MEMBER [Fig].[Fig].[n] AS {NAME_PREFIX}FILTERBYLEVEL(DESCENDANTS([Long].[Long].CurrentMember.Parent.Parent), 0).Item(0).Item(0).Name              SELECT {{[Fig].[Fig].[n]}} ON 0, {{HEAD({one}, 200)}} ON 1 FROM [Pairs] WHERE ([Item].[Item].[k0], [Side].[Side].[s0])")),
    ]);
    for (name, mdx) in cases {
        let q = mdx::parse_query(&mdx).unwrap();
        let mut best = std::time::Duration::MAX;
        let mut n = 0;
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
            best = best.min(t.elapsed());
            n = r.cells.len();
        }
        println!("{name}: {best:?} ({n} cells)");
    }
}

/// A process that builds a dimension: elements and edges queued in the
/// Prolog and applied when it ends. The time per element must not grow
/// with the number of elements.
#[test]
#[ignore = "performance measurement"]
fn process_builds_a_dimension() {
    for n in [10_000usize, 20_000, 40_000] {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("B", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        db.execute(vec![Op::CreateDimension { name: "Built".into() }]).unwrap();
        let env = saltydb_ti::Env {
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
        let mut p = saltydb_ti::Process::new("Build");
        p.prolog = format!(
            "DimensionElementInsert('Built', '', 'Every', 'C'); i = 1; WHILE(i <= {n}); e = 'b' | NumberToString(i); DimensionElementInsert('Built', '', e, 'N'); DimensionElementComponentAdd('Built', 'Every', e, 1); i = i + 1; END;"
        );
        let t = std::time::Instant::now();
        let out = saltydb_ti::execute_definition(&db, &p, &[], &env).unwrap();
        let e = t.elapsed();
        let size = db.model().dimension("Built").unwrap().default_hierarchy().unwrap().len();
        println!(
            "{n} elements and edges: {:?} ({:.1} µs per element), {:?}, {size} members",
            e,
            e.as_micros() as f64 / n as f64,
            out.status
        );
    }
}

/// Single-cell writes with the default sync mode (every commit is on disk
/// before it is acknowledged), from 1, 4 and 16 threads: on one cube, on a
/// cube per thread, and with every fourth thread writing into a sandbox
/// (logged to the catalog, the gate shared). Commits per second should grow
/// with the writers.
#[test]
#[ignore = "performance measurement"]
fn durable_writes() {
    let seconds: u64 = std::env::var("SALTYDB_WRITE_SECONDS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("D", dir.path());
    // (SALTYDB_WRITE_SYNC=never: no syncs, so what the writers wait for is
    // the engine's locks, not the disk.)
    c.storage.sync_mode = match std::env::var("SALTYDB_WRITE_SYNC").as_deref() {
        Ok("never") => SyncMode::Never,
        _ => SyncMode::Always,
    };
    let db = Database::open(c).unwrap();
    let names: Vec<String> = (0..1000).map(|i| format!("e{i}")).collect();
    let mut ops = Vec::new();
    dim(&mut ops, "Row", "All", &names, 100, "G");
    dim(&mut ops, "Col", "All", &names, 100, "G");
    for i in 0..16 {
        ops.push(Op::CreateCube { name: format!("W{i}"), dimensions: vec!["Row".into(), "Col".into()] });
    }
    ops.push(Op::CreateSandbox { owner: "admin".into(), name: "Plan".into() });
    // (SALTYDB_WRITE_OBJECTS=n: n more dimensions and cubes, a model of the
    // size a model change copies.)
    let objects: usize = std::env::var("SALTYDB_WRITE_OBJECTS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for i in 0..objects {
        dim(&mut ops, &format!("X{i}"), "All", &names[..2], 2, "G");
        ops.push(Op::CreateCube { name: format!("X{i}"), dimensions: vec![format!("X{i}"), "Col".into()] });
    }
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("W0").unwrap().clone();
    let ids: Vec<u32> =
        names.iter().map(|n| model.resolve(&cube, &[n.as_str().into(), "e0".into()]).unwrap()[0]).collect();
    drop(model);
    for (shape, cubes, sandbox) in [
        ("one cube", 1usize, false),
        ("a cube per writer", 16, false),
        ("a cube per writer, every fourth into a sandbox", 16, true),
    ] {
        for writers in [1usize, 4, 16, 32, 64] {
            let stop = std::sync::atomic::AtomicBool::new(false);
            let syncs = db.log_syncs();
            let t = std::time::Instant::now();
            let (commits, slowest): (u64, std::time::Duration) = std::thread::scope(|s| {
                let handles: Vec<_> = (0..writers)
                    .map(|w| {
                        let (db, ids, stop) = (&db, &ids, &stop);
                        s.spawn(move || {
                            let (mut n, mut worst, mut seed) = (0u64, std::time::Duration::ZERO, 77 + w as u64);
                            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                                let cells = vec![CellWrite {
                                    coords: vec![ids[(seed >> 20) as usize % 1000], ids[(seed >> 40) as usize % 1000]],
                                    value: CellValue::Number(n as f64 + 1.0),
                                }];
                                let cube = format!("W{}", w % cubes);
                                let op = if sandbox && w % 4 == 3 {
                                    Op::SandboxWrite { owner: "admin".into(), name: "Plan".into(), cube, cells }
                                } else {
                                    Op::WriteCells { cube, cells }
                                };
                                let t = std::time::Instant::now();
                                db.execute(vec![op]).unwrap();
                                worst = worst.max(t.elapsed());
                                n += 1;
                            }
                            (n, worst)
                        })
                    })
                    .collect();
                std::thread::sleep(std::time::Duration::from_secs(seconds));
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap())
                    .fold((0, std::time::Duration::ZERO), |a, b| (a.0 + b.0, a.1.max(b.1)))
            });
            let e = t.elapsed().as_secs_f64();
            println!("{shape}, {writers} writers: {:.0} commits/s (slowest {:?})", commits as f64 / e, slowest);
            // (Not counted as a figure of the baseline: it depends on the
            // disk's speed against the writers'.)
            let syncs = db.log_syncs() - syncs;
            println!("  .. {commits} commits in {syncs} syncs: {:.2} a sync", commits as f64 / syncs.max(1) as f64);
        }
    }
}

/// Grids with calculated members among their columns (a difference, a
/// share, a condition), against the same grid without them.
#[test]
#[ignore = "performance measurement"]
fn calculated_members_grid() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("K", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let names: Vec<String> = (0..2000).map(|i| format!("e{i}")).collect();
    let mut ops = Vec::new();
    for d in ["Customer", "Month", "Product"] {
        dim(&mut ops, d, "All", &names, 100, "G");
    }
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Customer".into(), "Month".into(), "Product".into()],
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Sales").unwrap().clone();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(&cube, &[n.as_str().into(), "e0".into(), "e0".into()]).unwrap()[0])
        .collect();
    drop(model);
    let mut seed = 9u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    for _ in 0..10 {
        let cells: Vec<CellWrite> = (0..100_000)
            .map(|_| CellWrite {
                coords: vec![ids[rnd(2000)], ids[rnd(2000)], ids[rnd(2000)]],
                value: CellValue::Number((rnd(1000) + 1) as f64),
            })
            .collect();
        db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells }]).unwrap();
    }
    db.model().cube("Sales").unwrap().compact_now();
    let customers =
        concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Customer].[Customer])}, 0)}");
    let with = "WITH MEMBER [Product].[Product].[Diff] AS [Product].[Product].[G0] - [Product].[Product].[G1] \
                MEMBER [Product].[Product].[Share] AS [Product].[Product].[G0] / [Product].[Product].[All] \
                MEMBER [Product].[Product].[Flag] AS IIF([Product].[Product].[G0] > [Product].[Product].[G1], 1, 0) ";
    let groups = "[Product].[Product].[All].Children";
    let calcs = "[Product].[Product].[Diff], [Product].[Product].[Share], [Product].[Product].[Flag]";
    for (name, mdx) in [
        ("2000 customers x 20 groups", format!("SELECT {{{groups}}} ON 0, {customers} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])")),
        ("2000 customers x (20 groups + 3 calculated)", format!("{with}SELECT {{{groups}, {calcs}}} ON 0, {customers} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])")),
        ("2000 customers x 3 calculated", format!("{with}SELECT {{{calcs}}} ON 0, {customers} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])")),
        ("NON EMPTY 2000 customers x (20 groups + 3 calculated)", format!("{with}SELECT {{{groups}, {calcs}}} ON 0, NON EMPTY {customers} ON 1 FROM [Sales] WHERE ([Month].[Month].[G3])")),
        // Formulas the block path does not take: the current member, an aggregate over a set.
        ("2000 customers x (20 groups + previous member)", format!("WITH MEMBER [Product].[Product].[Prev] AS ([Product].[Product].[G1], [Customer].[Customer].CurrentMember.PrevMember) SELECT {{{groups}, [Product].[Product].[Prev]}} ON 0, {customers} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])")),
        ("2000 customers x (20 groups + sum of three)", format!("WITH MEMBER [Product].[Product].[Three] AS SUM({{[Product].[Product].[G0], [Product].[Product].[G1], [Product].[Product].[G2]}}) SELECT {{{groups}, [Product].[Product].[Three]}} ON 0, {customers} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])")),
        // A rank among a set of the query, by a value; a share of a total over a set the rows do not change.
        ("2000 customers x (1 group + rank among 2000 by value)", format!("WITH SET [Cs] AS {customers} MEMBER [Product].[Product].[Place] AS RANK([Customer].[Customer].CurrentMember, [Cs], [Product].[Product].[G0]) SELECT {{[Product].[Product].[G0], [Product].[Product].[Place]}} ON 0, {customers} ON 1 FROM [Sales] WHERE ([Month].[Month].[All])")),
        ("2000 customers x 20 groups, share of the customer groups' sum", format!("WITH MEMBER [Month].[Month].[Part] AS [Month].[Month].[All] / SUM({{[Customer].[Customer].[All].Children}}, [Month].[Month].[All]) SELECT {{{groups}}} ON 0, {customers} ON 1 FROM [Sales] WHERE ([Month].[Month].[Part])")),
        ("2000 customers x 2000 months x (1 group + 1 calculated), NON EMPTY rows", format!("{with}SELECT {{[Product].[Product].[G0], [Product].[Product].[Diff]}} ON 0, NON EMPTY {{CROSSJOIN({customers}, {{[Month].[Month].[G0].Children}})}} ON 1 FROM [Sales]")),
        ("2000 customers x 2000 months (4M tuples) x (1 group + 1 calculated), NON EMPTY rows", format!("{with}SELECT {{[Product].[Product].[G0], [Product].[Product].[Diff]}} ON 0, NON EMPTY {{CROSSJOIN({customers}, {{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([Month].[Month])}}, 0)}})}} ON 1 FROM [Sales]")),
    ] {
        let q = mdx::parse_query(&mdx).unwrap();
        // A write between runs: every run computes its values afresh.
        let mut times = Vec::new();
        for round in 0..3 {
            let model = db.model();
            let cube = model.cube("Sales").unwrap().clone();
            let at = model.resolve(&cube, &["e1".into(), "e1".into(), "e1".into()]).unwrap();
            drop(model);
            db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: vec![CellWrite { coords: at, value: CellValue::Number(round as f64 + 1.0) }] }]).unwrap();
            let model = db.model();
            let t = std::time::Instant::now();
            let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
            times.push(t.elapsed());
            let checksum = r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).sum::<f64>();
            if round == 2 {
                println!("{name}: {:?} ({} cells, checksum {checksum:.3})", times, r.cells.len());
            }
        }
    }
}

/// A query of one cell of a cube over a large dimension: what every query
/// pays before it reads a cell.
#[test]
#[ignore = "performance measurement"]
fn small_query_over_a_large_dimension() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let items: Vec<String> = (0..1_000_000).map(|i| format!("i{i}")).collect();
    dim(&mut ops, "Item", "AllItems", &items, 1000, "IG");
    dim(&mut ops, "M", "AllM", &["m0".to_string(), "m1".to_string()], 2, "MG");
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["Item".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let q = mdx::parse_query("SELECT {[M].[M].[m0]} ON 0, {[Item].[Item].[i5], [Item].[Item].[i77]} ON 1 FROM [Big]")
        .unwrap();
    let mut times = Vec::new();
    for _ in 0..20 {
        let t = std::time::Instant::now();
        mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
        times.push(t.elapsed());
    }
    times.sort();
    println!("two cells of a cube over 1M elements: first {:?}, median {:?}", times[19], times[10]);
    // Twenty cells: what grids of 16 cells or more pay besides.
    let rows: Vec<String> = (0..10).map(|i| format!("[Item].[Item].[i{}]", i * 31)).collect();
    let q = mdx::parse_query(&format!(
        "SELECT {{[M].[M].[m0], [M].[M].[m1]}} ON 0, {{{}}} ON 1 FROM [Big]",
        rows.join(", ")
    ))
    .unwrap();
    let mut times = Vec::new();
    for _ in 0..20 {
        let t = std::time::Instant::now();
        mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
        times.push(t.elapsed());
    }
    times.sort();
    println!("twenty cells of a cube over 1M elements: first {:?}, median {:?}", times[19], times[10]);
}

/// A query of two cells of a cube of a million numeric cells and half a
/// million string cells, with recent writes still in the write buffer:
/// what taking a snapshot of such a cube costs each query.
#[test]
#[ignore = "performance measurement"]
fn small_query_over_many_string_cells() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let rows: Vec<String> = (0..4400).map(|i| format!("r{i}")).collect();
    dim(&mut ops, "R", "AllR", &rows, 100, "RG");
    ops.push(Op::CreateDimension { name: "C".into() });
    for i in 0..375 {
        let element_type = if i < 250 { ElementType::Numeric } else { ElementType::String };
        ops.push(Op::AddElement {
            dimension: "C".into(),
            hierarchy: String::new(),
            name: format!("c{i}"),
            element_type,
        });
    }
    ops.push(Op::CreateCube { name: "Notes".into(), dimensions: vec!["R".into(), "C".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Notes").unwrap().clone();
    let ids = |r: usize, c: usize| {
        model.resolve(&cube, &[format!("r{r}").as_str().into(), format!("c{c}").as_str().into()]).unwrap()
    };
    for chunk in (0..4400).collect::<Vec<usize>>().chunks(200) {
        let mut cells = Vec::new();
        for &r in chunk {
            for c in 0..375 {
                let value = if c < 250 {
                    CellValue::Number((r * c + 1) as f64)
                } else {
                    CellValue::String(format!("note {r} {c}"))
                };
                cells.push(CellWrite { coords: ids(r, c), value });
            }
        }
        db.execute(vec![Op::WriteCells { cube: "Notes".into(), cells }]).unwrap();
    }
    // Recent writes, still in the buffer.
    let cells = (0..30_000)
        .map(|i| CellWrite { coords: ids(i % 4400, i % 250), value: CellValue::Number(i as f64 + 0.5) })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Notes".into(), cells }]).unwrap();
    let q = mdx::parse_query("SELECT {[C].[C].[c0], [C].[C].[c300]} ON 0, {[R].[R].[r5]} ON 1 FROM [Notes]").unwrap();
    let mut times = Vec::new();
    for _ in 0..20 {
        let t = std::time::Instant::now();
        mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
        times.push(t.elapsed());
    }
    times.sort();
    println!("two cells beside 1.1M numeric and 550K string cells: slowest {:?}, median {:?}", times[19], times[10]);
}

/// A long row axis: 200,000 tuples of two members against one column.
#[test]
#[ignore = "performance measurement"]
fn long_axis() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let rows: Vec<String> = (0..2000).map(|i| format!("R{i}")).collect();
    let cols: Vec<String> = (0..500).map(|i| format!("C{i}")).collect();
    dim(&mut ops, "R", "AllR", &rows, 2000, "RG");
    dim(&mut ops, "C", "AllC", &cols, 500, "CG");
    dim(&mut ops, "M", "AllM", &["m0".to_string(), "m1".to_string()], 2, "MG");
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["R".into(), "C".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap().clone();
    let cells: Vec<CellWrite> = (0..2000usize)
        .flat_map(|r| (0..500usize).filter(move |c| (r * 31 + c * 17) % 5 == 0).map(move |c| (r, c)))
        .map(|(r, c)| CellWrite {
            coords: model
                .resolve(&cube, &[format!("R{r}").as_str().into(), format!("C{c}").as_str().into(), "m0".into()])
                .unwrap(),
            value: CellValue::Number((r * 500 + c) as f64 + 0.5),
        })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
    let model = db.model();
    let rows = concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([R].[R])}, 0)}");
    let cols = concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([C].[C])}, 0)}");
    for (name, mdx) in [
        (
            "200K rows of two members",
            format!("SELECT {{[M].[M].[m0]}} ON 0, {{CROSSJOIN({rows}, {{HEAD({cols}, 100)}})}} ON 1 FROM [Big]"),
        ),
        (
            "200K rows of two members, NON EMPTY",
            format!(
                "SELECT {{[M].[M].[m0]}} ON 0, NON EMPTY {{CROSSJOIN({rows}, {{HEAD({cols}, 100)}})}} ON 1 FROM [Big]"
            ),
        ),
        (
            "1M rows of two members, NON EMPTY",
            format!("SELECT {{[M].[M].[m0]}} ON 0, NON EMPTY {{CROSSJOIN({rows}, {cols})}} ON 1 FROM [Big]"),
        ),
    ] {
        let q = mdx::parse_query(&mdx).unwrap();
        for _ in 0..2 {
            let t = std::time::Instant::now();
            let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
            println!("{name}: {:?} ({} cells)", t.elapsed(), r.cells.len());
        }
    }
}

/// A rule consolidation over a million cells in a cube of three dimensions
/// and in one of six (three more of a few elements each): what the number
/// of dimensions costs the first read and a read after one write.
#[test]
#[ignore = "performance measurement"]
fn rule_consolidation_by_arity() {
    // `SALTYDB_ONE_THREAD=1`: the kernels on one thread (what a leaf costs).
    if std::env::var_os("SALTYDB_ONE_THREAD").is_some() {
        saltydb_core::rules::tuning::KERNEL_PARALLEL_CELLS.store(usize::MAX, std::sync::atomic::Ordering::Relaxed);
    }
    let cells = 1_000_000usize;
    let leaves = 2000usize;
    for extra in [0usize, 3] {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("R", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        let mut ops = Vec::new();
        let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
        dim(&mut ops, "A", "All", &names, 100, "GA");
        dim(&mut ops, "B", "All", &names, 100, "GB");
        let few: Vec<String> = (0..4).map(|i| format!("x{i}")).collect();
        let mut dims: Vec<String> = vec!["A".into(), "B".into()];
        for x in 0..extra {
            dim(&mut ops, &format!("X{x}"), "All", &few, 2, "GX");
            dims.push(format!("X{x}"));
        }
        ops.push(Op::CreateDimension { name: "M".into() });
        for m in ["Units", "Price", "Revenue", "Margin"] {
            ops.push(Op::AddElement {
                dimension: "M".into(),
                hierarchy: String::new(),
                name: m.into(),
                element_type: ElementType::Numeric,
            });
        }
        dims.push("M".into());
        ops.push(Op::CreateCube { name: "Big".into(), dimensions: dims.clone() });
        db.execute(ops).unwrap();
        let model = db.model();
        let cube = model.cube("Big").unwrap();
        let address = |a: &str, b: &str, x: &str, m: &str| {
            let mut spec: Vec<saltydb_core::ElementSpec> = vec![a.into(), b.into()];
            spec.extend((0..extra).map(|_| x.into()));
            spec.push(m.into());
            model.resolve(cube, &spec).unwrap()
        };
        let base = address("e0", "e0", "x0", "Units");
        let price = address("e0", "e0", "x0", "Price")[extra + 2];
        let ids: Vec<u32> = names.iter().map(|n| address(n, "e0", "x0", "Units")[0]).collect();
        let xs: Vec<u32> = few.iter().map(|n| if extra > 0 { address("e0", "e0", n, "Units")[2] } else { 0 }).collect();
        let mut seed = 7u64;
        let mut rnd = |n: usize| {
            seed = saltydb_core::xorshift(seed);
            (seed % n as u64) as usize
        };
        let mut batch = Vec::new();
        for _ in 0..cells {
            let mut coords = base.clone();
            coords[0] = ids[rnd(leaves)];
            coords[1] = ids[rnd(leaves)];
            for x in 0..extra {
                coords[2 + x] = xs[rnd(4)];
            }
            let mut priced = coords.clone();
            priced[extra + 2] = price;
            batch.push(CellWrite { coords, value: CellValue::Number((rnd(9) + 1) as f64) });
            batch.push(CellWrite { coords: priced, value: CellValue::Number(2.0) });
            if batch.len() >= 200_000 {
                db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: std::mem::take(&mut batch) }]).unwrap();
            }
        }
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: batch }]).unwrap();
        db.execute(vec![Op::SetRules {
            cube: "Big".into(),
            rules: Some("['Revenue'] = N: ['Units'] * ['Price'];\n['Margin'] = N: ['Revenue'] - ['Units'] / 2;".into()),
        }])
        .unwrap();
        drop(model);
        let total = |m: &str| {
            let model = db.model();
            let c = model.cube("Big").unwrap();
            let mut spec: Vec<saltydb_core::ElementSpec> = vec!["All".into(); extra + 2];
            spec.push(m.into());
            let coords = model.resolve(c, &spec).unwrap();
            model.read_cell(c, &coords).unwrap()
        };
        // `SALTYDB_MERGED=1`: the store merged into one run first (as an
        // idle store is), instead of the runs a load leaves behind.
        if std::env::var_os("SALTYDB_MERGED").is_some() {
            saltydb_core::cube::set_idle_merge_ms(100);
            let c = db.model().cube("Big").unwrap().clone();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while c.storage().1.len() != 1 && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            saltydb_core::cube::set_idle_merge_ms(3_600_000);
        }
        println!("  runs: {:?}", db.model().cube("Big").unwrap().storage().1);
        saltydb_core::rules::stats::take();
        let t = std::time::Instant::now();
        let v = total("Margin");
        let first = t.elapsed();
        let stats = saltydb_core::rules::stats::take();
        let mut one = base.clone();
        one[0] = ids[1];
        one[1] = ids[2];
        db.execute(vec![Op::WriteCells {
            cube: "Big".into(),
            cells: vec![CellWrite { coords: one, value: CellValue::Number(3.0) }],
        }])
        .unwrap();
        let t = std::time::Instant::now();
        total("Margin");
        println!("{} dimensions: first read {first:?} ({v:?}), after one write {:?}", extra + 3, t.elapsed());
        println!("  {stats:?}");
    }
}

/// A grid of leaf cells a rule calculates beside the same grid of stored
/// leaf cells: 2,000 rows by 50 columns.
#[test]
#[ignore = "performance measurement"]
fn rule_leaf_grid() {
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, 100, "GA");
    dim(&mut ops, "B", "All", &names, 100, "GB");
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
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(cube, &[n.as_str().into(), "e0".into(), "Units".into()]).unwrap()[0])
        .collect();
    let mid = |m: &str| model.resolve(cube, &["e0".into(), "e0".into(), m.into()]).unwrap()[2];
    let (units, price) = (mid("Units"), mid("Price"));
    let mut cells = Vec::new();
    for a in 0..leaves {
        for b in (a % 3..leaves).step_by(3) {
            cells.push(CellWrite {
                coords: vec![ids[a], ids[b], units],
                value: CellValue::Number((a + b) as f64 + 1.0),
            });
            cells.push(CellWrite { coords: vec![ids[a], ids[b], price], value: CellValue::Number(2.0) });
        }
    }
    for chunk in cells.chunks(200_000) {
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: chunk.to_vec() }]).unwrap();
    }
    drop(model);
    let rows = concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([A].[A])}, 0)}");
    let cols = concat!("{HEAD({", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([B].[B])}, 0)}, 50)}");
    for label in ["Units before the cube has rules", "Units", "Revenue", "Revenue where a condition gives it"] {
        let m = label.split(' ').next().unwrap();
        // (`SALTYDB_NO_RULES=1`: the cube stays without rules throughout.)
        if label == "Units" && std::env::var_os("SALTYDB_NO_RULES").is_none() {
            db.execute(vec![Op::SetRules {
                cube: "Big".into(),
                rules: Some("['Revenue'] = N: ['Units'] * ['Price'];\n".into()),
            }])
            .unwrap();
        }
        // (A rule that may leave a cell as it is: whether it gives a cell is
        // its condition worked out at the cell.)
        if label.ends_with("gives it") {
            db.execute(vec![Op::SetRules {
                cube: "Big".into(),
                rules: Some(
                    "['Revenue'] = N: IF(['Units'] > 1500, ['Units'] * ['Price'], STET);
"
                    .into(),
                ),
            }])
            .unwrap();
        }
        let q = mdx::parse_query(&format!("SELECT {cols} ON 0, {rows} ON 1 FROM [Big] WHERE ([M].[M].[{m}])")).unwrap();
        let mut times = Vec::new();
        let mut sum = 0.0;
        for round in 0..3 {
            db.execute(vec![Op::WriteCells {
                cube: "Big".into(),
                cells: vec![CellWrite {
                    coords: vec![ids[1], ids[1], units],
                    value: CellValue::Number(round as f64 + 2.0),
                }],
            }])
            .unwrap();
            let model = db.model();
            let t = std::time::Instant::now();
            let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
            times.push(t.elapsed());
            sum = r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).sum();
        }
        println!("100,000 leaf cells of {label}: {times:?} (sum {sum})");
        // The same grid for a request that shows values only: no cell is
        // asked whether a rule gives it.
        let mut values = Vec::new();
        for _ in 0..3 {
            let model = db.model();
            let t = std::time::Instant::now();
            let r =
                mdx::execute(&model, &q, MdxOptions { cell_flags: false, ..MdxOptions::default() }, &AllowAll).unwrap();
            values.push(t.elapsed());
            assert_eq!(r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).sum::<f64>(), sum);
        }
        println!("100,000 leaf cells of {label}, values only: {values:?}");
        // The same cells read one by one.
        let model = db.model();
        let cube = model.cube("Big").unwrap().clone();
        let mid = model.resolve(&cube, &["e0".into(), "e0".into(), m.into()]).unwrap()[2];
        let t = std::time::Instant::now();
        let mut one_by_one = 0.0;
        for a in 0..leaves {
            for b in 0..50 {
                one_by_one += model.read_cell(&cube, &[ids[a], ids[b], mid]).unwrap().as_number().unwrap_or(0.0);
            }
        }
        println!(
            "  one by one: {:.0} ns each (sum {one_by_one})",
            t.elapsed().as_nanos() as f64 / (leaves * 50) as f64
        );
    }
    // (The rule of the measurements that follow, as before the last one.)
    if std::env::var_os("SALTYDB_NO_RULES").is_none() {
        db.execute(vec![Op::SetRules {
            cube: "Big".into(),
            rules: Some(
                "['Revenue'] = N: ['Units'] * ['Price'];
"
                .into(),
            ),
        }])
        .unwrap();
    }
    // Grids of totals, as a view shows them: groups by groups (20 x 20,
    // each over 100 x 100 leaves), and every row against the groups
    // (2,000 x 20), first after a write and again.
    let groups = |d: &str| format!("{{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([{d}].[{d}])}}, 1)}}");
    for (label, rows) in [("20 x 20 totals", groups("A")), ("2,000 leaves x 20 totals", rows.to_string())] {
        for m in ["Units", "Revenue"] {
            let q =
                mdx::parse_query(&format!("SELECT {} ON 0, {rows} ON 1 FROM [Big] WHERE ([M].[M].[{m}])", groups("B")))
                    .unwrap();
            let mut times = Vec::new();
            let mut sum = 0.0;
            for round in 0..3 {
                if round < 2 {
                    db.execute(vec![Op::WriteCells {
                        cube: "Big".into(),
                        cells: vec![CellWrite {
                            coords: vec![ids[1], ids[1], units],
                            value: CellValue::Number(round as f64 + 7.0),
                        }],
                    }])
                    .unwrap();
                }
                let model = db.model();
                let t = std::time::Instant::now();
                let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
                times.push(t.elapsed());
                sum = r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).sum();
            }
            println!(
                "{label} of {m}: after a write {:?} and {:?}, again {:?} (sum {sum})",
                times[0], times[1], times[2]
            );
        }
    }
}

/// The same rule consolidation asked for by one thread and by eight at
/// once, each time after a write that leaves nothing cached: whether the
/// eight share one computation.
#[test]
#[ignore = "performance measurement"]
fn concurrent_first_reads() {
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, 100, "GA");
    dim(&mut ops, "B", "All", &names, 100, "GB");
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
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(cube, &[n.as_str().into(), "e0".into(), "Units".into()]).unwrap()[0])
        .collect();
    let mid = |m: &str| model.resolve(cube, &["e0".into(), "e0".into(), m.into()]).unwrap()[2];
    let (units, price) = (mid("Units"), mid("Price"));
    let mut cells = Vec::new();
    for a in 0..leaves {
        for b in (a % 4..leaves).step_by(4) {
            cells.push(CellWrite {
                coords: vec![ids[a], ids[b], units],
                value: CellValue::Number((a + b) as f64 + 1.0),
            });
            cells.push(CellWrite { coords: vec![ids[a], ids[b], price], value: CellValue::Number(2.0) });
        }
    }
    for chunk in cells.chunks(200_000) {
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: chunk.to_vec() }]).unwrap();
    }
    drop(model);
    // Without rules: a total of stored cells, after a write each time.
    for threads in [1usize, 8, 1, 8] {
        db.execute(vec![Op::WriteCells {
            cube: "Big".into(),
            cells: vec![CellWrite { coords: vec![ids[3], ids[3], units], value: CellValue::Number(threads as f64) }],
        }])
        .unwrap();
        db.model().cube("Big").unwrap().compact_now();
        db.execute(vec![Op::WriteCells {
            cube: "Big".into(),
            cells: vec![CellWrite {
                coords: vec![ids[5], ids[5], price],
                value: CellValue::Number(threads as f64 + 1.5),
            }],
        }])
        .unwrap();
        let t = std::time::Instant::now();
        let cpu: std::time::Duration = std::thread::scope(|s| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    s.spawn(|| {
                        let t = std::time::Instant::now();
                        db.read_cell("Big", &["GA3".into(), "All".into(), "Units".into()]).unwrap();
                        db.read_cell("Big", &["All".into(), "GB7".into(), "Price".into()]).unwrap();
                        t.elapsed()
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).sum()
        });
        println!("no rules, {threads} readers of two cold totals: {:?} (their times added up: {cpu:?})", t.elapsed());
    }
    // A rule the engine sums leaf by leaf (a condition on a cell).
    for rules in ["['Revenue'] = N: IF(['Units'] > 500.RUN, ['Units'] * ['Price'], ['Price']);\n"] {
        for (run, threads) in [1usize, 8, 1, 8].into_iter().enumerate() {
            // New rules each time: nothing kept from the run before. (A
            // threshold of its own, which whole units cannot tell from 500:
            // a comment alone leaves the rules calculating as they did, and
            // what was worked out from them is kept.)
            db.execute(vec![Op::SetRules {
                cube: "Big".into(),
                rules: Some(rules.replace("RUN", &(run + 1).to_string())),
            }])
            .unwrap();
            saltydb_core::rules::stats::take();
            let t = std::time::Instant::now();
            let cpu: std::time::Duration = std::thread::scope(|s| {
                let workers: Vec<_> = (0..threads)
                    .map(|_| {
                        s.spawn(|| {
                            let t = std::time::Instant::now();
                            db.read_cell("Big", &["All".into(), "All".into(), "Revenue".into()]).unwrap();
                            t.elapsed()
                        })
                    })
                    .collect();
                workers.into_iter().map(|w| w.join().unwrap()).sum()
            });
            println!("{threads} readers of a cold total: {:?} (their times added up: {cpu:?})", t.elapsed());
        }
    }
}

/// Elements deleted from a dimension of a cube of two million cells: one
/// no cell uses, one with 1,000 cells (the median of ten each), and twenty
/// at once. The merges of the load are over first: while one went on in
/// the background, a deletion took half as long again.
#[test]
#[ignore = "performance measurement"]
fn element_deletes_on_a_large_cube() {
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, 100, "GA");
    dim(&mut ops, "B", "All", &names, 100, "GB");
    ops.push(Op::CreateDimension { name: "M".into() });
    ops.push(Op::AddElement {
        dimension: "M".into(),
        hierarchy: String::new(),
        name: "Units".into(),
        element_type: ElementType::Numeric,
    });
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(cube, &[n.as_str().into(), "e0".into(), "Units".into()]).unwrap()[0])
        .collect();
    let units = model.resolve(cube, &["e0".into(), "e0".into(), "Units".into()]).unwrap()[2];
    let mut cells = Vec::new();
    // Rows 0..1999 except those from 1900 on, every other column.
    for a in 0..1900 {
        for b in (a % 2..leaves).step_by(2) {
            cells.push(CellWrite {
                coords: vec![ids[a], ids[b], units],
                value: CellValue::Number((a + b) as f64 + 1.0),
            });
        }
    }
    for chunk in cells.chunks(200_000) {
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: chunk.to_vec() }]).unwrap();
    }
    cube.compact_now();
    drop(model);
    let total = || db.read_cell("Big", &["All".into(), "All".into(), "Units".into()]).unwrap().as_number().unwrap();
    let stored = || db.model().cube("Big").unwrap().stored_cells().0;
    println!("{} cells, total {}", stored(), total());
    let delete = |names: &[String]| {
        let ops = names
            .iter()
            .map(|n| Op::DeleteElement { dimension: "A".into(), hierarchy: String::new(), name: n.clone() })
            .collect();
        let t = std::time::Instant::now();
        db.execute(ops).unwrap();
        t.elapsed()
    };
    // (A merge under way is not stopped by `compact_now`. Not asleep: the
    // processor would clock down.)
    let loaded = std::time::Instant::now();
    while loaded.elapsed() < std::time::Duration::from_millis(500) {
        std::hint::spin_loop();
    }
    let median = |from: usize| {
        let mut times: Vec<_> = (from..from + 10).map(|i| delete(&[format!("e{i}")])).collect();
        times.sort_unstable();
        times[5]
    };
    println!("an element no cell uses deleted: {:?} ({} cells)", median(1950), stored());
    println!("an element of 1,000 cells deleted: {:?} ({} cells, total {})", median(7), stored(), total());
    let twenty: Vec<String> = (100..120).map(|i| format!("e{i}")).collect();
    println!(
        "twenty elements of 1,000 cells each deleted at once: {:?} ({} cells, total {})",
        delete(&twenty),
        stored(),
        total()
    );
}

/// What a shard's consensus snapshot costs to build over a cube held in
/// run files, against writing the shard out as one stream (what building
/// one did before, and what sending one to a replica still does), and what
/// installing the stream on another node costs.
#[test]
#[ignore = "performance measurement"]
fn shard_snapshot_of_a_large_cube() {
    let leaves = 3000usize;
    let dir = tempfile::tempdir().unwrap();
    let open = |at: &std::path::Path| {
        let mut c = DatabaseConfig::in_dir("R", at);
        c.storage.sync_mode = SyncMode::Never;
        Database::open(c).unwrap()
    };
    let db = open(&dir.path().join("a"));
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, 100, "GA");
    dim(&mut ops, "B", "All", &names, 100, "GB");
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap().clone();
    let ids: Vec<u32> =
        names.iter().map(|n| model.resolve(&cube, &[n.as_str().into(), "e0".into()]).unwrap()[0]).collect();
    let mut cells = Vec::new();
    for a in 0..leaves {
        for b in (a % 2..leaves).step_by(2) {
            cells.push(CellWrite {
                coords: vec![ids[a], ids[b]],
                value: CellValue::Number((a * 7 + b) as f64 * 0.25 + 1.0),
            });
        }
    }
    for chunk in cells.chunks(200_000) {
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: chunk.to_vec() }]).unwrap();
    }
    let t = std::time::Instant::now();
    db.checkpoint().unwrap();
    println!("{} cells in runs of {:?}; checkpoint {:?}", cube.stored_cells().0, cube.storage().1, t.elapsed());
    // A thousand cells more since the checkpoint.
    let more: Vec<CellWrite> = (0..1000)
        .map(|i| CellWrite { coords: vec![ids[i], ids[(i + 1) % 2 + 2 * (i % 700)]], value: CellValue::Number(0.5) })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: more }]).unwrap();
    let shard = cube.shard();
    for round in 0..2 {
        let (manifest, parts) = (dir.path().join(format!("m{round}")), dir.path().join(format!("p{round}")));
        let t = std::time::Instant::now();
        let lsn = db.write_shard_snapshot(shard, &manifest, &parts).unwrap();
        let built = t.elapsed();
        let files = saltydb_core::snapshot_files(&manifest, &parts).unwrap();
        let in_parts: u64 = files[1..].iter().map(|(_, n)| n).sum();
        println!(
            "snapshot {round}: built in {built:?}; manifest {} bytes, {} parts of {} bytes together",
            files[0].1,
            files.len() - 1,
            in_parts
        );
        if round == 1 {
            // As a replica receives it: every byte written out once (and
            // synced), the manifest and each part to a file of its own.
            use std::io::Read;
            let (stream, received) = (dir.path().join("stream"), dir.path().join("pb"));
            std::fs::create_dir_all(&received).unwrap();
            let t = std::time::Instant::now();
            let mut bytes = 0;
            for (i, (path, len)) in files.iter().enumerate() {
                let to = if i == 0 { stream.clone() } else { received.join(path.file_name().unwrap()) };
                let mut w = std::fs::File::create(to).unwrap();
                bytes += std::io::copy(&mut std::fs::File::open(path).unwrap().take(*len), &mut w).unwrap();
                w.sync_all().unwrap();
            }
            println!("the snapshot as a replica receives it: {bytes} bytes written in {:?}", t.elapsed());
            let replica = open(&dir.path().join("b"));
            let (catalog_lsn, image) = db.write_catalog_image(Vec::new()).unwrap();
            replica.install_catalog_image(catalog_lsn, &image[..]).unwrap();
            let t = std::time::Instant::now();
            replica.install_shard_snapshot(shard, lsn, &stream, &dir.path().join("pb")).unwrap();
            let rc = replica.model().cube("Big").unwrap().clone();
            println!(
                "installed on another node in {:?}: {} cells, {} runs mapped",
                t.elapsed(),
                rc.stored_cells().0,
                rc.mapped_runs()
            );
            assert_eq!(rc.stored_cells().0, cube.stored_cells().0);
        }
    }
}

/// Grids of totals over a rule that reads another cube, after a write to
/// that cube and after a write to the cube itself: 20 x 20 totals of
/// 10,000 leaves each, and 2,000 x 20 of 100 each.
#[test]
#[ignore = "performance measurement"]
fn totals_after_a_write_to_a_cube_the_rules_read() {
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, 100, "GA");
    dim(&mut ops, "B", "All", &names, 100, "GB");
    for (d, els) in [("M", vec!["Units", "Revenue"]), ("PM", vec!["Price"])] {
        ops.push(Op::CreateDimension { name: d.into() });
        for e in els {
            ops.push(Op::AddElement {
                dimension: d.into(),
                hierarchy: String::new(),
                name: e.into(),
                element_type: ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Rates".into(), dimensions: vec!["B".into(), "PM".into()] });
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into(), "M".into()] });
    ops.push(Op::SetRules {
        cube: "Big".into(),
        rules: Some("['Revenue'] = N: ['Units'] * DB('Rates', !B, 'Price');\n".into()),
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(cube, &[n.as_str().into(), "e0".into(), "Units".into()]).unwrap()[0])
        .collect();
    let units = model.resolve(cube, &["e0".into(), "e0".into(), "Units".into()]).unwrap()[2];
    let rates = model.cube("Rates").unwrap();
    let rate = |b: usize| model.resolve(rates, &[names[b].as_str().into(), "Price".into()]).unwrap();
    db.execute(vec![Op::WriteCells {
        cube: "Rates".into(),
        cells: (0..leaves)
            .map(|b| CellWrite { coords: rate(b), value: CellValue::Number((b % 5 + 1) as f64) })
            .collect(),
    }])
    .unwrap();
    let mut cells = Vec::new();
    for a in 0..leaves {
        for b in (a % 3..leaves).step_by(3) {
            cells.push(CellWrite {
                coords: vec![ids[a], ids[b], units],
                value: CellValue::Number((a + b) as f64 + 1.0),
            });
        }
    }
    for chunk in cells.chunks(200_000) {
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: chunk.to_vec() }]).unwrap();
    }
    let one_rate = rate(7);
    drop(model);
    let groups = |d: &str| format!("{{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([{d}].[{d}])}}, 1)}}");
    let rows = concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([A].[A])}, 0)}").to_string();
    for (label, rows) in [("20 x 20 totals", groups("A")), ("2,000 leaves x 20 totals", rows)] {
        let q =
            mdx::parse_query(&format!("SELECT {} ON 0, {rows} ON 1 FROM [Big] WHERE ([M].[M].[Revenue])", groups("B")))
                .unwrap();
        let read = |what: &str| {
            saltydb_core::rules::stats::take();
            let model = db.model();
            let t = std::time::Instant::now();
            let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
            let took = t.elapsed();
            let sum: f64 = r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).sum();
            let s = saltydb_core::rules::stats::take();
            println!("{label}, {what}: {took:?} (sum {sum}; slices computed {}, updated {}, reused {}; consolidations {}, hits {}, values updated {})", s.slices_computed, s.slices_updated, s.slices_reused, s.consolidations, s.consolidation_hits, s.values_updated);
        };
        read("first");
        read("again");
        for round in 0..2 {
            db.execute(vec![Op::WriteCells {
                cube: "Rates".into(),
                cells: vec![CellWrite { coords: one_rate.clone(), value: CellValue::Number(round as f64 + 9.0) }],
            }])
            .unwrap();
            read("after a rate was written");
        }
        for round in 0..2 {
            db.execute(vec![Op::WriteCells {
                cube: "Big".into(),
                cells: vec![CellWrite {
                    coords: vec![ids[1], ids[1], units],
                    value: CellValue::Number(round as f64 + 7.0),
                }],
            }])
            .unwrap();
            read("after units were written");
        }
    }
}

/// What holding a grid's values as cell values (24 bytes each) costs
/// against holding them as numbers (8): the vector made from a grid of
/// bits, as a leaf grid makes it, and read once, as a result's cells are
/// made from it; and a grid of a million leaf cells queried end to end.
#[test]
#[ignore = "performance measurement"]
fn grid_values_as_numbers() {
    let n = 1_000_000usize;
    let grid: Vec<std::sync::atomic::AtomicU64> =
        (0..n).map(|i| std::sync::atomic::AtomicU64::new((i as f64 * 0.5).to_bits())).collect();
    let load = |i: usize| f64::from_bits(grid[i].load(std::sync::atomic::Ordering::Relaxed));
    let best = |f: &mut dyn FnMut() -> f64| {
        let mut times: Vec<std::time::Duration> = (0..15)
            .map(|_| {
                let t = std::time::Instant::now();
                std::hint::black_box(f());
                t.elapsed()
            })
            .collect();
        times.sort();
        (times[0], times[times.len() / 2])
    };
    let as_cells = best(&mut || {
        let v: Vec<CellValue> = (0..n).map(|i| CellValue::Number(load(i))).collect();
        v.iter().map(|c| c.as_number().unwrap_or(0.0)).sum()
    });
    let as_numbers = best(&mut || {
        let v: Vec<f64> = (0..n).map(load).collect();
        v.iter().sum()
    });
    println!(
        "a million values made and read once: as cell values {:?} (median {:?}), as numbers {:?} (median {:?})",
        as_cells.0, as_cells.1, as_numbers.0, as_numbers.1
    );

    // The query the values are for.
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (d, count) in [("Rows", 2000usize), ("Cols", 500)] {
        ops.push(Op::CreateDimension { name: d.into() });
        for i in 0..count {
            ops.push(Op::AddElement {
                dimension: d.into(),
                hierarchy: String::new(),
                name: format!("{d}{i}"),
                element_type: ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["Rows".into(), "Cols".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Grid").unwrap();
    let at = |r: usize, c: usize| {
        model.resolve(cube, &[format!("Rows{r}").as_str().into(), format!("Cols{c}").as_str().into()]).unwrap()
    };
    let (rows, cols): (Vec<u32>, Vec<u32>) =
        ((0..2000).map(|r| at(r, 0)[0]).collect(), (0..500).map(|c| at(0, c)[1]).collect());
    let cells: Vec<CellWrite> = (0..n)
        .map(|i| CellWrite { coords: vec![rows[i / 500], cols[i % 500]], value: CellValue::Number(i as f64 + 0.5) })
        .collect();
    drop(model);
    for chunk in cells.chunks(200_000) {
        db.execute(vec![Op::WriteCells { cube: "Grid".into(), cells: chunk.to_vec() }]).unwrap();
    }
    let q = mdx::parse_query(concat!(
        "SELECT {",
        name_prefix!(),
        "SUBSETALL([Cols].[Cols])} ON 0, {",
        name_prefix!(),
        "SUBSETALL([Rows].[Rows])} ON 1 FROM [Grid]"
    ))
    .unwrap();
    let model = db.model();
    let query = best(&mut || {
        let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
        r.cells.len() as f64
    });
    println!(
        "a grid of a million leaf cells queried: {:?} (median {:?}); a result cell is {} bytes, a cell value {}",
        query.0,
        query.1,
        std::mem::size_of::<saltydb_core::mdx::CellResult>(),
        std::mem::size_of::<CellValue>()
    );
    let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
    println!(
        "the result's cells held by column: {:.1} bytes/cell",
        r.cells.bytes() as f64 / r.cells.len().max(1) as f64
    );
}

/// A set of the query (`WITH SET`) referred to once, six times, and from a
/// calculated member evaluated at every cell.
#[test]
#[ignore = "performance measurement"]
fn query_sets_referred_to_many_times() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "Items".into() }, Op::CreateDimension { name: "Kind".into() }];
    for i in 0..200_000 {
        ops.push(Op::AddElement {
            dimension: "Items".into(),
            hierarchy: String::new(),
            name: format!("item{i}"),
            element_type: ElementType::Numeric,
        });
    }
    for k in ["Amount", "Other"] {
        ops.push(Op::AddElement {
            dimension: "Kind".into(),
            hierarchy: String::new(),
            name: k.into(),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube { name: "Stock".into(), dimensions: vec!["Items".into(), "Kind".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Stock").unwrap();
    let cells: Vec<CellWrite> = (0..200_000usize)
        .step_by(7)
        .map(|i| CellWrite {
            coords: model.resolve(cube, &[format!("item{i}").as_str().into(), "Amount".into()]).unwrap(),
            value: CellValue::Number(i as f64 + 1.0),
        })
        .collect();
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Stock".into(), cells }]).unwrap();
    db.execute(vec![Op::CreateSubset {
        dimension: "Items".into(),
        hierarchy: String::new(),
        name: "Picked".into(),
        expression: Some(
            concat!(
                "{HEAD({",
                name_prefix!(),
                "FILTERBYPATTERN({",
                name_prefix!(),
                "SUBSETALL([Items].[Items])}, \"item3*\")}, 50)}"
            )
            .into(),
        ),
        elements: Vec::new(),
    }])
    .unwrap();
    let model = db.model();
    let run = |label: &str, q: &str| {
        let q = mdx::parse_query(q).unwrap();
        let mut times: Vec<std::time::Duration> = (0..5)
            .map(|_| {
                let t = std::time::Instant::now();
                let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
                std::hint::black_box(r.cells.len());
                t.elapsed()
            })
            .collect();
        times.sort();
        println!("{label}: {:?} (median {:?})", times[0], times[2]);
    };
    let set = concat!(
        "WITH SET [Sevens] AS {",
        name_prefix!(),
        "FILTERBYPATTERN({",
        name_prefix!(),
        "SUBSETALL([Items].[Items])}, \"*7*\")}"
    );
    run(
        "the set on an axis once (its first five)",
        &format!("{set} SELECT {{[Kind].[Kind].[Amount]}} ON 0, {{HEAD([Sevens], 5)}} ON 1 FROM [Stock]"),
    );
    run(
        "the set referred to six times",
        &format!("{set} SELECT {{[Kind].[Kind].[Amount]}} ON 0, {{HEAD([Sevens], 5), TAIL([Sevens], 5), SUBSET([Sevens], 10, 5), SUBSET([Sevens], 20, 5), SUBSET([Sevens], 30, 5), SUBSET([Sevens], 40, 5)}} ON 1 FROM [Stock]"),
    );
    // Sets written out where they are evaluated at every tuple or cell.
    run(
        "a filter over 1,000 members whose condition takes an item of a set of 20,000 written out in it",
        concat!("SELECT {[Kind].[Kind].[Amount]} ON 0, {FILTER({HEAD({", name_prefix!(), "SUBSETALL([Items].[Items])}, 1000)}, {TAIL({HEAD({", name_prefix!(), "SUBSETALL([Items].[Items])}, 20000)}, 19990)}.Item(0).Item(0).Name = [Items].[Items].CurrentMember.Name)} ON 1 FROM [Stock]"),
    );
    run(
        "1,000 cells, each summing over a set of 50 written out in the member",
        concat!("WITH MEMBER [Kind].[Kind].[Fifty] AS SUM({HEAD({", name_prefix!(), "FILTERBYPATTERN({", name_prefix!(), "SUBSETALL([Items].[Items])}, \"item7*\")}, 50)}, [Kind].[Kind].[Amount]) SELECT {[Kind].[Kind].[Fifty]} ON 0, {HEAD({", name_prefix!(), "SUBSETALL([Items].[Items])}, 1000)} ON 1 FROM [Stock]"),
    );
    let small = concat!("WITH SET [Some] AS {HEAD({", name_prefix!(), "SUBSETALL([Items].[Items])}, 20000)}");
    run(
        "1,000 cells, each counting a set of 20,000",
        &format!("{small} MEMBER [Kind].[Kind].[Counted] AS COUNT([Some]) SELECT {{[Kind].[Kind].[Counted]}} ON 0, {{HEAD({{{NAME_PREFIX}SUBSETALL([Items].[Items])}}, 1000)}} ON 1 FROM [Stock]"),
    );
    run(
        "1,000 cells, each counting what EXCEPT leaves of a set of 20,000",
        &format!("{small} MEMBER [Kind].[Kind].[Left] AS COUNT(EXCEPT([Some], {{[Items].[Items].CurrentMember}})) SELECT {{[Kind].[Kind].[Left]}} ON 0, {{HEAD({{{NAME_PREFIX}SUBSETALL([Items].[Items])}}, 1000)}} ON 1 FROM [Stock]"),
    );
    run(
        "1,000 cells, each the first of a set of 20,000 in reverse order",
        &format!("{small} MEMBER [Kind].[Kind].[Last] AS ORDER([Some], [Items].[Items].CurrentMember.Name, BDESC).ITEM(0).ITEM(0).Name SELECT {{[Kind].[Kind].[Last]}} ON 0, {{HEAD({{{NAME_PREFIX}SUBSETALL([Items].[Items])}}, 1000)}} ON 1 FROM [Stock]"),
    );
    let written: Vec<String> = (0..300).map(|i| format!("[Items].[Items].[item{}]", i * 7)).collect();
    run(
        "1,000 cells, each summing over 300 members written out",
        &format!("WITH MEMBER [Kind].[Kind].[Many] AS SUM({{{}}}, [Kind].[Kind].[Amount]) SELECT {{[Kind].[Kind].[Many]}} ON 0, {{HEAD({{{NAME_PREFIX}SUBSETALL([Items].[Items])}}, 1000)}} ON 1 FROM [Stock]", written.join(", ")),
    );
    run(
        "1,000 tuples filtered by membership in a dynamic subset of 50",
        concat!("SELECT {[Kind].[Kind].[Amount]} ON 0, {FILTER({HEAD({", name_prefix!(), "SUBSETALL([Items].[Items])}, 1000)}, COUNT(INTERSECT({[Items].[Items].CurrentMember}, [Items].[Items].[Picked])) > 0)} ON 1 FROM [Stock]"),
    );
    run(
        "1,000 cells, each the first of a set of 20,000",
        &format!("{small} MEMBER [Kind].[Kind].[First] AS ([Some].ITEM(0), [Kind].[Kind].[Amount]) SELECT {{[Kind].[Kind].[First]}} ON 0, {{HEAD({{{NAME_PREFIX}SUBSETALL([Items].[Items])}}, 1000)}} ON 1 FROM [Stock]"),
    );
}

/// Shapes of MDX requests whose cost follows from how they are written
/// (the candidates of docs/design/performance-audit.md): a `Generate`
/// without ALL, the `-` of two sets, `DistinctCount`, the previous member
/// at every cell, a calculated member with many members written out, and
/// a long query in a model of many cubes.
#[test]
#[ignore = "performance measurement"]
fn mdx_request_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "Items".into() }, Op::CreateDimension { name: "Kind".into() }];
    for i in 0..200_000 {
        ops.push(Op::AddElement {
            dimension: "Items".into(),
            hierarchy: String::new(),
            name: format!("item{i}"),
            element_type: ElementType::Numeric,
        });
    }
    for k in ["Amount", "Other"] {
        ops.push(Op::AddElement {
            dimension: "Kind".into(),
            hierarchy: String::new(),
            name: k.into(),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateDimension { name: "Flag".into() });
    ops.push(Op::AddElement {
        dimension: "Flag".into(),
        hierarchy: String::new(),
        name: "On".into(),
        element_type: ElementType::Numeric,
    });
    ops.push(Op::CreateCube { name: "Stock".into(), dimensions: vec!["Items".into(), "Kind".into()] });
    for i in 0..300 {
        ops.push(Op::CreateCube { name: format!("Side{i}"), dimensions: vec!["Kind".into(), "Flag".into()] });
    }
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Stock").unwrap();
    let cells: Vec<CellWrite> = (0..200_000usize)
        .step_by(7)
        .map(|i| CellWrite {
            coords: model.resolve(cube, &[format!("item{i}").as_str().into(), "Amount".into()]).unwrap(),
            value: CellValue::Number(i as f64 + 1.0),
        })
        .collect();
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Stock".into(), cells }]).unwrap();
    let model = db.model();
    let run = |label: &str, q: &str, rounds: usize| {
        let parsed = mdx::parse_query(q).unwrap();
        let mut times: Vec<std::time::Duration> = (0..rounds)
            .map(|_| {
                let t = std::time::Instant::now();
                let r = mdx::execute(&model, &parsed, MdxOptions::default(), &AllowAll).unwrap();
                std::hint::black_box(r.cells.len());
                t.elapsed()
            })
            .collect();
        times.sort();
        println!("{label}: {:?}", times[0]);
    };
    let all = concat!("{", name_prefix!(), "SUBSETALL([Items].[Items])}");
    let amount = "{[Kind].[Kind].[Amount]}";
    for n in [3_000, 30_000] {
        run(&format!("Generate over {n} tuples, one tuple each"), &format!("SELECT {amount} ON 0, {{TAIL(GENERATE({{HEAD({all}, {n})}}, {{[Items].[Items].CurrentMember}}), 10)}} ON 1 FROM [Stock]"), 2);
    }
    run(
        "a set of 30,000 minus a set of 15,000",
        &format!(
            "SELECT {amount} ON 0, {{HEAD({{HEAD({all}, 30000)}} - {{HEAD({all}, 15000)}}, 10)}} ON 1 FROM [Stock]"
        ),
        2,
    );
    run("DistinctCount of 20,000 tuples", &format!("WITH MEMBER [Kind].[Kind].[N] AS DISTINCTCOUNT({{HEAD({all}, 20000)}}) SELECT {{[Kind].[Kind].[N]}} ON 0 FROM [Stock]"), 2);
    run(
        "5,000 cells, each less its previous member's (a level of 200,000)",
        &format!("WITH MEMBER [Kind].[Kind].[Change] AS [Kind].[Kind].[Amount] - ([Kind].[Kind].[Amount], [Items].[Items].CurrentMember.PrevMember) SELECT {{[Kind].[Kind].[Change]}} ON 0, {{HEAD({all}, 5000)}} ON 1 FROM [Stock]"),
        2,
    );
    let some = format!("WITH SET [Some] AS {{HEAD({all}, 20000)}}");
    run("1,000 cells, each its rank in a set of 20,000 of the query", &format!("{some} MEMBER [Kind].[Kind].[Place] AS RANK([Items].[Items].CurrentMember, [Some]) SELECT {{[Kind].[Kind].[Place]}} ON 0, {{HEAD({all}, 1000)}} ON 1 FROM [Stock]"), 2);
    run("100 cells, each the median over a set of 20,000 of the query", &format!("{some} MEMBER [Kind].[Kind].[Middle] AS MEDIAN([Some], [Kind].[Kind].[Amount]) SELECT {{[Kind].[Kind].[Middle]}} ON 0, {{HEAD({all}, 100)}} ON 1 FROM [Stock]"), 2);
    run("100 cells, each counting a filter of a set of 20,000 of the query", &format!("{some} MEMBER [Kind].[Kind].[Large] AS COUNT(FILTER([Some], [Kind].[Kind].[Amount] > 50000)) SELECT {{[Kind].[Kind].[Large]}} ON 0, {{HEAD({all}, 100)}} ON 1 FROM [Stock]"), 2);
    let written: String = (0..300).map(|i| format!("[Items].[Items].[item{}]", i * 3)).collect::<Vec<_>>().join(", ");
    run(
        "20,000 cells of a member counting 300 members written out",
        &format!("WITH MEMBER [Kind].[Kind].[Mine] AS COUNT({{{written}}}) SELECT {{[Kind].[Kind].[Mine]}} ON 0, {{HEAD({all}, 20000)}} ON 1 FROM [Stock]"),
        2,
    );
    let long: String = (0..20_000).map(|i| format!("[Items].[Items].[item{i}]")).collect::<Vec<_>>().join(", ");
    run(
        "20,000 members written out on an axis, in a model of 300 cubes",
        &format!("SELECT {amount} ON 0, {{{long}}} ON 1 FROM [Stock]"),
        3,
    );
    run(
        "two cells, in a model of 300 cubes",
        &format!("SELECT {amount} ON 0, {{[Items].[Items].[item1], [Items].[Items].[item2]}} ON 1 FROM [Stock]"),
        5,
    );
}

/// Queries as an ordinary user (not an administrator), against the same
/// queries unrestricted: a 1,000 x 1,000 grid and a crossjoin of a million
/// tuples on one axis, with no security cube, with element security on one
/// dimension, and with a cell security cube as well. After each query, the
/// cell security pass the server makes over the cells (`cell_level` per
/// cell, or one plan per cellset).
#[test]
#[ignore = "performance measurement"]
fn secured_queries() {
    use saltydb_core::security::{ElementFilter, Principal};
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("S", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    let mut ops = Vec::new();
    for d in ["Customer", "Product"] {
        dim(&mut ops, d, "All", &names, 100, "G");
    }
    dim(&mut ops, "Month", "Year", &["m1".to_string(), "m2".to_string()], 2, "Q");
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Customer".into(), "Product".into(), "Month".into()],
    });
    ops.push(Op::CreateGroup { name: "Readers".into() });
    db.execute(ops).unwrap();
    let mut seed = 7u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let model = db.model();
    let cube = model.cube("Sales").unwrap().clone();
    let id = |n: &str| model.resolve(&cube, &[n.into(), "e0".into(), "m1".into()]).unwrap()[0];
    let ids: Vec<u32> = names.iter().map(|n| id(n)).collect();
    let m1 = model.resolve(&cube, &["e0".into(), "e0".into(), "m1".into()]).unwrap()[2];
    drop(model);
    let cells: Vec<CellWrite> = (0..1_000_000)
        .map(|_| CellWrite {
            coords: vec![ids[rnd(leaves)], ids[rnd(leaves)], m1],
            value: CellValue::Number((rnd(100) + 1) as f64),
        })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells }]).unwrap();
    let first = |d: &str, n: usize| (0..n).map(|i| format!("[{d}].[{d}].[e{i}]")).collect::<Vec<_>>().join(", ");
    let queries = [
        ("grid 1000 x 1000", format!("SELECT {{{}}} ON 0, {{{}}} ON 1 FROM [Sales] WHERE ([Month].[Month].[m1])", first("Customer", 1000), first("Product", 1000))),
        ("crossjoin 2000 x 500 on one axis", format!("SELECT {{[Month].[Month].[m1]}} ON 0, {{CROSSJOIN({{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([Customer].[Customer])}}, 0)}}, {{{}}})}} ON 1 FROM [Sales]", first("Product", 500))),
    ];
    let run = |label: &str, principal: Option<&Principal>| {
        for (name, text) in &queries {
            let q = mdx::parse_query(text).unwrap();
            let model = db.model();
            let t = std::time::Instant::now();
            let r = match principal {
                None => mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap(),
                Some(p) => mdx::execute(&model, &q, MdxOptions::default(), &ElementFilter::new(&model, p)).unwrap(),
            };
            let query = t.elapsed();
            let t = std::time::Instant::now();
            let mut hidden = 0usize;
            if let Some(security) = principal.and_then(|p| p.cell_security(&model, model.cube("Sales").unwrap())) {
                // (As the server's pass: the coordinates read where they
                // are, no cell put together.)
                for i in 0..r.cells.len() {
                    if let Some(coords) = r.cells.coords(i) {
                        if security.level(coords).is_some_and(|l| !l.can_read()) {
                            hidden += 1;
                        }
                    }
                }
            }
            println!(
                "{label}, {name}: query {query:?}, cell security {:?} ({} cells, {hidden} hidden)",
                t.elapsed(),
                r.cells.len()
            );
        }
    };
    let user = Principal::new("u".into(), vec!["Readers".into()], false);
    let strings = |cube: &str, cells: Vec<(Vec<String>, String)>| {
        let model = db.model();
        let c = model.cube(cube).unwrap();
        let cells = cells
            .into_iter()
            .map(|(names, v)| CellWrite {
                coords: model.resolve(c, &names.iter().map(|n| n.as_str().into()).collect::<Vec<_>>()).unwrap(),
                value: CellValue::String(v),
            })
            .collect();
        db.execute(vec![Op::WriteCells { cube: cube.into(), cells }]).unwrap();
    };
    run("administrator", None);
    run("user, no security cubes", Some(&Principal::new("u".into(), vec!["Readers".into()], false)));
    // Element security on Product: the user reads all but every tenth.
    db.execute(vec![Op::CreateCube {
        name: "}ElementSecurity_Product".into(),
        dimensions: vec!["Product".into(), "}Groups".into()],
    }])
    .unwrap();
    let cells: Vec<(Vec<String>, String)> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (vec![n.clone(), "Readers".into()], if i % 10 == 9 { "NONE" } else { "READ" }.to_string()))
        .collect();
    strings("}ElementSecurity_Product", cells);
    run("user, element security on Product", Some(&Principal::new("u".into(), vec!["Readers".into()], false)));
    // Cell security by customer: every seventh customer's cells hidden.
    db.execute(vec![Op::CreateCube {
        name: "}CellSecurity_Sales".into(),
        dimensions: vec!["Customer".into(), "}Groups".into()],
    }])
    .unwrap();
    let cells: Vec<(Vec<String>, String)> = names
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 7 == 0)
        .map(|(_, n)| (vec![n.clone(), "Readers".into()], "NONE".to_string()))
        .collect();
    strings("}CellSecurity_Sales", cells);
    run("user, element and cell security", Some(&user));
}

/// `NonEmpty` and `NonEmptyCrossJoin` against `NON EMPTY` on an axis, over
/// a crossjoin of 2,000 customers by 2,000 products (4M tuples, 1M stored
/// cells), and over customers by the 20 product groups (consolidated
/// cells).
#[test]
#[ignore = "performance measurement"]
fn nonempty_functions() {
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("N", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    let mut ops = Vec::new();
    for d in ["Customer", "Product"] {
        dim(&mut ops, d, "All", &names, 100, "G");
    }
    dim(&mut ops, "Month", "Year", &["m1".to_string(), "m2".to_string()], 2, "Q");
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Customer".into(), "Product".into(), "Month".into()],
    });
    db.execute(ops).unwrap();
    let mut seed = 11u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let model = db.model();
    let cube = model.cube("Sales").unwrap().clone();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(&cube, &[n.as_str().into(), "e0".into(), "m1".into()]).unwrap()[0])
        .collect();
    let m1 = model.resolve(&cube, &["e0".into(), "e0".into(), "m1".into()]).unwrap()[2];
    drop(model);
    let cells: Vec<CellWrite> = (0..1_000_000)
        .map(|_| CellWrite {
            coords: vec![ids[rnd(leaves)], ids[rnd(leaves)], m1],
            value: CellValue::Number((rnd(100) + 1) as f64),
        })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells }]).unwrap();
    // Timed on a settled store: a merge of the load landing in one query made it
    // two to three times slower at random.
    while cube.merging() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    cube.compact_now();
    let cust =
        concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Customer].[Customer])}, 0)}");
    let prod = concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Product].[Product])}, 0)}");
    let groups = "{[Product].[Product].[All].Children}";
    let queries = [
        ("NON EMPTY axis, customers x products", format!("SELECT {{[Month].[Month].[m1]}} ON 0, NON EMPTY {{CROSSJOIN({cust}, {prod})}} ON 1 FROM [Sales]")),
        ("NonEmptyCrossJoin, customers x products", format!("SELECT {{NONEMPTYCROSSJOIN({cust}, {prod})}} ON 0 FROM [Sales] WHERE ([Month].[Month].[m1])")),
        ("NonEmpty(CrossJoin), customers x products", format!("SELECT {{NONEMPTY(CROSSJOIN({cust}, {prod}))}} ON 0 FROM [Sales] WHERE ([Month].[Month].[m1])")),
        ("NON EMPTY axis, customers x groups", format!("SELECT {{[Month].[Month].[Year]}} ON 0, NON EMPTY {{CROSSJOIN({cust}, {groups})}} ON 1 FROM [Sales]")),
        ("the same axis with nothing suppressed, customers x groups", format!("SELECT {{[Month].[Month].[m1]}} ON 0, {{CROSSJOIN({cust}, {groups})}} ON 1 FROM [Sales]")),
        ("NonEmpty(CrossJoin), customers x groups", format!("SELECT {{NONEMPTY(CROSSJOIN({cust}, {groups}))}} ON 0 FROM [Sales] WHERE ([Month].[Month].[Year])")),
        ("NonEmpty with a second set, customers x groups", format!("SELECT {{[Month].[Month].[Year]}} ON 0, {{NONEMPTY(CROSSJOIN({cust}, {groups}), {{[Month].[Month].[m1], [Month].[Month].[m2]}})}} ON 1 FROM [Sales]")),
    ];
    for (name, text) in &queries {
        let q = mdx::parse_query(text).unwrap();
        let t = std::time::Instant::now();
        let r = mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
        // (The sets by themselves are on the one axis, the month in the slicer:
        // a hierarchy is in one place of a query.)
        println!("{name}: {:?} ({} rows)", t.elapsed(), r.axes.iter().map(|a| a.tuples.len()).max().unwrap_or(0));
    }
}

/// Text cells a rule gives from a lookup cube that has rules of its own:
/// every cell is worked out by the general evaluation, which reads the
/// lookup cube through a `DB` (micro-optimizations audit 2).
#[test]
#[ignore = "performance measurement"]
fn rule_text_from_a_lookup_cube() {
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, 100, "GA");
    dim(&mut ops, "B", "All", &names, 100, "GB");
    for (d, elements) in [("M", ["Units", "Label"]), ("S", ["Rate", "Flag"])] {
        ops.push(Op::CreateDimension { name: d.into() });
        for (i, m) in elements.into_iter().enumerate() {
            ops.push(Op::AddElement {
                dimension: d.into(),
                hierarchy: String::new(),
                name: m.into(),
                element_type: if i == 0 { ElementType::Numeric } else { ElementType::String },
            });
        }
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into(), "M".into()] });
    ops.push(Op::CreateCube { name: "Status".into(), dimensions: vec!["A".into(), "S".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let status = model.cube("Status").unwrap();
    let cells: Vec<CellWrite> = names
        .iter()
        .enumerate()
        .map(|(i, n)| CellWrite {
            coords: model.resolve(status, &[n.as_str().into(), "Flag".into()]).unwrap(),
            value: CellValue::String(if i % 2 == 0 { "open" } else { "closed" }.into()),
        })
        .collect();
    drop(model);
    db.execute(vec![
        Op::WriteCells { cube: "Status".into(), cells },
        Op::SetRules { cube: "Status".into(), rules: Some("['Rate'] = N: 2;\n".into()) },
        Op::SetRules {
            cube: "Big".into(),
            rules: Some("['Label'] = S: DB('Status', !A, 'Flag') | '/' | !B;\n".into()),
        },
    ])
    .unwrap();
    let rows = concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([A].[A])}, 0)}");
    let cols = concat!("{HEAD({", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([B].[B])}, 0)}, 50)}");
    let q = mdx::parse_query(&format!("SELECT {cols} ON 0, {rows} ON 1 FROM [Big] WHERE ([M].[M].[Label])")).unwrap();
    let mut times = Vec::new();
    let mut open = 0usize;
    for _ in 0..3 {
        let model = db.model();
        let t = std::time::Instant::now();
        let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
        times.push(t.elapsed());
        open = r.cells.iter().filter(|c| matches!(&c.value, CellValue::String(s) if s.starts_with("open/"))).count();
    }
    println!("100,000 text cells a rule gives from a lookup cube: {times:?} ({open} open)");
    assert_eq!(open, 50_000);
}

/// A grid whose cells have picklists: one written out, one a dimension's
/// elements, one a dynamic subset's members (micro-optimizations audit 3).
#[test]
#[ignore = "performance measurement"]
fn grid_of_cells_with_picklists() {
    use saltydb_core::{AttrValue, AttributeKind};
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("K", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..2000).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, 100, "GA");
    let people: Vec<String> = (0..200).map(|i| format!("p{i}")).collect();
    dim(&mut ops, "P", "Everyone", &people, 50, "GP");
    ops.push(Op::CreateSubset {
        dimension: "P".into(),
        hierarchy: String::new(),
        name: "First".into(),
        expression: Some(
            concat!("{HEAD({", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([P].[P])}, 0)}, 20)}")
                .into(),
        ),
        elements: vec![],
    });
    ops.push(Op::CreateDimension { name: "M".into() });
    let lists = [("Kind", "static:Open:Closed:On Hold"), ("Owner", "dimension:P"), ("Reviewer", "subset:P:First")];
    for (m, _) in lists {
        ops.push(Op::AddElement {
            dimension: "M".into(),
            hierarchy: String::new(),
            name: m.into(),
            element_type: ElementType::String,
        });
    }
    ops.push(Op::AddAttribute { dimension: "M".into(), name: "Picklist".into(), kind: AttributeKind::String });
    for (m, def) in lists {
        ops.push(Op::SetAttribute {
            dimension: "M".into(),
            hierarchy: String::new(),
            element: m.into(),
            attribute: "Picklist".into(),
            value: Some(AttrValue::Text(def.into())),
        });
    }
    ops.push(Op::CreateCube { name: "Tasks".into(), dimensions: vec!["A".into(), "M".into()] });
    db.execute(ops).unwrap();
    let rows = concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([A].[A])}, 0)}");
    let q = mdx::parse_query(&format!("SELECT {{[M].[M].Members}} ON 0, {rows} ON 1 FROM [Tasks]")).unwrap();
    let mut times = Vec::new();
    let mut values = 0usize;
    for _ in 0..3 {
        let model = db.model();
        let t = std::time::Instant::now();
        let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
        times.push(t.elapsed());
        values = r.cells.iter().map(|c| c.picklist.as_ref().map_or(0, |p| p.len())).sum();
    }
    println!("6,000 cells with picklists: {times:?} ({values} values offered)");
    assert_eq!(values, 2000 * (3 + 205 + 20));
}

/// Rolling a slice forward: 130,000 cells of one period to another with a
/// process that reads and writes cell by cell, and with `CubeSliceCopy`;
/// and a loop that reads a total after every write.
#[test]
#[ignore = "performance measurement"]
fn slice_rollforward_in_a_process() {
    use saltydb_ti as ti;
    const ITEMS: usize = 1300;
    const DAYS: usize = 100;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let items: Vec<String> = (0..ITEMS).map(|i| format!("i{i}")).collect();
    let days: Vec<String> = (0..DAYS).map(|i| format!("d{i}")).collect();
    dim(&mut ops, "Item", "All Items", &items, 100, "IG");
    dim(&mut ops, "Day", "All Days", &days, 10, "DG");
    ops.push(Op::CreateDimension { name: "Period".into() });
    for p in ["P1", "P2", "P3", "P4"] {
        ops.push(Op::AddElement {
            dimension: "Period".into(),
            hierarchy: String::new(),
            name: p.into(),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube { name: "Stock".into(), dimensions: vec!["Item".into(), "Day".into(), "Period".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Stock").unwrap();
    let cells: Vec<CellWrite> = (0..ITEMS * DAYS)
        .map(|n| CellWrite {
            coords: model
                .resolve(cube, &[items[n / DAYS].as_str().into(), days[n % DAYS].as_str().into(), "P1".into()])
                .unwrap(),
            value: CellValue::Number((n % 97 + 1) as f64),
        })
        .collect();
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Stock".into(), cells }]).unwrap();
    let env = ti::Env {
        file_root: dir.path().to_path_buf(),
        user: "admin".into(),
        max_depth: 16,
        security_access: true,
        hash_password: None,
        verify_password: None,
        sandbox: None,
        hooks: None,
        allow_commands: false,
        commands_inherit_environment: true,
        files_anywhere: false,
        refuse: None,
    };
    let expected: f64 = (0..ITEMS * DAYS).map(|n| (n % 97 + 1) as f64).sum();
    let total = |period: &str| {
        db.read_cell("Stock", &["All Items".into(), "All Days".into(), period.into()]).unwrap().as_number().unwrap()
    };
    let cell_loop = format!(
        "i = 0;
WHILE(i < {ITEMS});
  item = 'i' | NumberToString(i);
  d = 0;
  WHILE(d < {DAYS});
    day = 'd' | NumberToString(d);
    CellPutN(CellGetN('Stock', item, day, 'P1'), 'Stock', item, day, 'P2');
    d = d + 1;
  END;
  i = i + 1;
END;"
    );
    let total_loop = "i = 0;
x = 0;
WHILE(i < 2000);
  CellPutN(i, 'Stock', 'i' | NumberToString(MOD(i, 1300)), 'd' | NumberToString(MOD(i, 100)), 'P4');
  x = x + CellGetN('Stock', 'All Items', 'All Days', 'P4');
  i = i + 1;
END;";
    for (label, code, period, count) in [
        ("CellGetN and CellPutN for each cell", cell_loop.as_str(), "P2", ITEMS * DAYS),
        ("CubeSliceCopy", "n = CubeSliceCopy('Stock', 'Stock', '', 'Period', 'P1', 'P3');", "P3", ITEMS * DAYS),
        ("CellPutN then CellGetN of the cube's total", total_loop, "", 2000),
    ] {
        let mut p = ti::Process::new("Roll");
        p.prolog = code.into();
        let t = std::time::Instant::now();
        let out = ti::execute_definition(&db, &p, &[], &env).unwrap();
        let e = t.elapsed();
        assert_eq!(out.status, ti::Status::CompletedSuccessfully, "{label}: {:?}", out.log.map(|l| l.lines));
        if !period.is_empty() {
            assert_eq!(total(period), expected, "{label}");
        }
        println!("{label}: {e:?} for {count} cells ({:.0} ns each)", e.as_nanos() as f64 / count as f64);
    }
}

/// A slice of a large cube taken by a process: proportional spreads at
/// totals of 1,000 leaves, and a view of one period of 24 as a data source,
/// in a cube of 2.4 million cells.
#[test]
#[ignore = "performance measurement"]
fn spread_and_view_extract_of_a_slice() {
    use saltydb_ti as ti;
    const ITEMS: usize = 1000;
    const DAYS: usize = 100;
    const PERIODS: usize = 24;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let items: Vec<String> = (0..ITEMS).map(|i| format!("i{i}")).collect();
    let days: Vec<String> = (0..DAYS).map(|i| format!("d{i}")).collect();
    dim(&mut ops, "Item", "All Items", &items, 100, "IG");
    dim(&mut ops, "Day", "All Days", &days, 10, "DG");
    ops.push(Op::CreateDimension { name: "Period".into() });
    for p in 1..=PERIODS {
        ops.push(Op::AddElement {
            dimension: "Period".into(),
            hierarchy: String::new(),
            name: format!("P{p}"),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube { name: "Stock".into(), dimensions: vec!["Item".into(), "Day".into(), "Period".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Stock").unwrap();
    let mut cells: Vec<CellWrite> = Vec::with_capacity(ITEMS * DAYS * PERIODS);
    for p in 1..=PERIODS {
        let period = format!("P{p}");
        for n in 0..ITEMS * DAYS {
            cells.push(CellWrite {
                coords: model
                    .resolve(
                        cube,
                        &[items[n / DAYS].as_str().into(), days[n % DAYS].as_str().into(), period.as_str().into()],
                    )
                    .unwrap(),
                value: CellValue::Number((n % 97 + 1) as f64),
            });
        }
    }
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Stock".into(), cells }]).unwrap();
    let env = ti::Env {
        file_root: dir.path().to_path_buf(),
        user: "admin".into(),
        max_depth: 16,
        security_access: true,
        hash_password: None,
        verify_password: None,
        sandbox: None,
        hooks: None,
        allow_commands: false,
        commands_inherit_environment: true,
        files_anywhere: false,
        refuse: None,
    };
    let run = |p: &ti::Process| {
        let t = std::time::Instant::now();
        let out = ti::execute_definition(&db, p, &[], &env).unwrap();
        assert_eq!(out.status, ti::Status::CompletedSuccessfully, "{:?}", out.log.map(|l| l.lines));
        t.elapsed()
    };
    let mut spread = ti::Process::new("Spread");
    spread.prolog = (0..10)
        .map(|k| format!("CellPutProportionalSpread({}, 'Stock', 'IG{k}', 'DG{k}', 'P{}');\n", 50_000 + k, k + 1))
        .collect();
    let e = run(&spread);
    println!("10 proportional spreads over 1,000 leaves each: {e:?} ({:?} each)", e / 10);
    for k in 0..10usize {
        let (i, g, p) = (format!("IG{k}"), format!("DG{k}"), format!("P{}", k + 1));
        let got = db
            .read_cell("Stock", &[i.as_str().into(), g.as_str().into(), p.as_str().into()])
            .unwrap()
            .as_number()
            .unwrap();
        assert!((got - (50_000 + k) as f64).abs() < 1e-6, "{k}: {got}");
    }
    let mut extract = ti::Process::new("Extract");
    extract.prolog = "SubsetCreate('Period', 'one'); SubsetElementInsert('Period', 'one', 'P17', 1);
ViewCreate('Stock', 'slice'); ViewSubsetAssign('Stock', 'slice', 'Period', 'one');
ViewExtractSkipZeroesSet('Stock', 'slice', 1); ViewExtractSkipCalcsSet('Stock', 'slice', 1);"
        .into();
    run(&extract);
    let mut read = ti::Process::new("Read");
    read.data_source = ti::DataSource {
        kind: concat!(name_prefix!(), "CubeView").into(),
        properties: vec![
            ("dataSourceNameForServer".into(), ti::SourceValue::Text("Stock".into())),
            ("view".into(), ti::SourceValue::Text("slice".into())),
        ],
    };
    let var =
        |name: &str, kind, position| ti::Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 };
    read.variables = vec![
        var("vI", ti::VarKind::String, 1),
        var("vD", ti::VarKind::String, 2),
        var("vP", ti::VarKind::String, 3),
        var("vN", ti::VarKind::Numeric, 4),
    ];
    read.prolog = "n = 0; t = 0;".into();
    read.data = "n = n + 1; t = t + vN;".into();
    read.epilog = format!("IF(n <> {}); ProcessError; ENDIF;", ITEMS * DAYS);
    let mut times = Vec::new();
    for _ in 0..3 {
        times.push(run(&read));
    }
    println!("a view of 1 period of {PERIODS} as a data source, 100,000 cells of 2,400,000: {times:?}");
}

/// Grids of totals in a small part of a cube of 2.4 million cells, each
/// read once: leaves and their subtotals (every leaf cell is under two of
/// the cells asked for), and totals whose leaves lie in the same stretch of
/// the store.
#[test]
#[ignore = "performance measurement"]
fn totals_of_a_small_part_of_a_large_cube() {
    const ITEMS: usize = 1000;
    const DAYS: usize = 100;
    const PERIODS: usize = 24;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let items: Vec<String> = (0..ITEMS).map(|i| format!("i{i}")).collect();
    let days: Vec<String> = (0..DAYS).map(|i| format!("d{i}")).collect();
    dim(&mut ops, "Item", "All Items", &items, 250, "IG");
    dim(&mut ops, "Day", "All Days", &days, 10, "DG");
    ops.push(Op::CreateDimension { name: "Period".into() });
    for p in 1..=PERIODS {
        ops.push(Op::AddElement {
            dimension: "Period".into(),
            hierarchy: String::new(),
            name: format!("P{p}"),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube { name: "Stock".into(), dimensions: vec!["Item".into(), "Day".into(), "Period".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Stock").unwrap();
    let mut cells: Vec<CellWrite> = Vec::with_capacity(ITEMS * DAYS * PERIODS);
    for p in 1..=PERIODS {
        let period = format!("P{p}");
        for n in 0..ITEMS * DAYS {
            cells.push(CellWrite {
                coords: model
                    .resolve(
                        cube,
                        &[items[n / DAYS].as_str().into(), days[n % DAYS].as_str().into(), period.as_str().into()],
                    )
                    .unwrap(),
                value: CellValue::Number((n % 97 + 1) as f64 / 8.0),
            });
        }
    }
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Stock".into(), cells }]).unwrap();
    db.checkpoint().unwrap();
    let model = db.model();
    let cube = model.cube("Stock").unwrap();
    let read = |grid: &[[String; 3]]| {
        let coords: Vec<Vec<u32>> =
            grid.iter().map(|at| model.resolve(cube, &at.each_ref().map(|n| n.as_str().into())).unwrap()).collect();
        let refs: Vec<&[u32]> = coords.iter().map(Vec::as_slice).collect();
        let t = std::time::Instant::now();
        let sum: f64 = model.read_many(cube, &refs).unwrap().iter().map(|v| v.as_number().unwrap()).sum();
        (t.elapsed(), sum)
    };
    // One group of 250 items by every day and every group of ten days, four
    // periods at a time.
    let mut times = Vec::new();
    let mut checksum = 0.0;
    for round in 0..3 {
        let mut grid = Vec::new();
        for p in 1..=4 {
            for day in days.iter().cloned().chain((0..DAYS / 10).map(|g| format!("DG{g}"))) {
                grid.push(["IG0".to_string(), day, format!("P{}", round * 4 + p)]);
            }
        }
        let (e, sum) = read(&grid);
        times.push(e);
        checksum += sum;
    }
    println!("440 cells, days and groups of days of 250 items: {times:?} (checksum {checksum})");
    // The four groups of items over all days, two periods at a time.
    let mut times = Vec::new();
    let mut checksum = 0.0;
    for round in 0..3 {
        let mut grid = Vec::new();
        for p in 1..=2 {
            for g in 0..4 {
                grid.push([format!("IG{g}"), "All Days".to_string(), format!("P{}", 12 + round * 2 + p)]);
            }
        }
        let (e, sum) = read(&grid);
        times.push(e);
        checksum += sum;
    }
    println!("8 totals of 25,000 cells each in two periods: {times:?} (checksum {checksum})");
}

/// Totals over a rule that reads a total of a lookup cube per leaf: 2,000
/// totals of 2,000 leaf combinations each (a tenth of them stored), in a
/// lookup cube whose stretches follow the totals and in one where they do
/// not.
#[test]
#[ignore = "performance measurement"]
fn rule_reading_totals_of_a_lookup_cube() {
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, 100, "GA");
    dim(&mut ops, "B", "All", &names, 100, "GB");
    ops.push(Op::CreateDimension { name: "M".into() });
    for e in ["Units", "Revenue"] {
        ops.push(Op::AddElement {
            dimension: "M".into(),
            hierarchy: String::new(),
            name: e.into(),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube { name: "Along".into(), dimensions: vec!["B".into(), "A".into()] });
    ops.push(Op::CreateCube { name: "Across".into(), dimensions: vec!["A".into(), "B".into()] });
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(cube, &[n.as_str().into(), "e0".into(), "Units".into()]).unwrap()[0])
        .collect();
    let units = model.resolve(cube, &["e0".into(), "e0".into(), "Units".into()]).unwrap()[2];
    drop(model);
    for lookup in ["Along", "Across"] {
        let mut cells = Vec::new();
        for a in 0..leaves {
            for b in (a % 10..leaves).step_by(10) {
                cells.push(CellWrite {
                    coords: if lookup == "Along" { vec![ids[b], ids[a]] } else { vec![ids[a], ids[b]] },
                    value: CellValue::Number(((a + b) % 9 + 1) as f64 / 4.0),
                });
            }
        }
        db.execute(vec![Op::WriteCells { cube: lookup.into(), cells }]).unwrap();
    }
    let mut cells = Vec::new();
    for a in 0..leaves {
        for b in (a % 7..leaves).step_by(7) {
            cells.push(CellWrite {
                coords: vec![ids[a], ids[b], units],
                value: CellValue::Number((a + b) as f64 + 1.0),
            });
        }
    }
    for chunk in cells.chunks(200_000) {
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: chunk.to_vec() }]).unwrap();
    }
    db.checkpoint().unwrap();
    let groups = |d: &str| format!("{{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([{d}].[{d}])}}, 1)}}");
    let q = mdx::parse_query(&format!(
        "SELECT {} ON 0, {} ON 1 FROM [Big] WHERE ([M].[M].[Revenue])",
        groups("B"),
        groups("A")
    ))
    .unwrap();
    for (label, rule) in [
        ("stretches along the totals", "['Revenue'] = N: ['Units'] * DB('Along', 'All', !A);\n"),
        ("stretches across the totals", "['Revenue'] = N: ['Units'] * DB('Across', !A, 'All');\n"),
        ("a total of 100 in place of it", "['Revenue'] = N: ['Units'] * DB('Along', 'GB0', !A);\n"),
        ("a leaf in place of the total", "['Revenue'] = N: ['Units'] * DB('Across', !A, 'e0');\n"),
    ] {
        let mut times = Vec::new();
        let mut sum = 0.0;
        for _ in 0..3 {
            // (Set anew: every read is a first read.)
            db.execute(vec![Op::SetRules { cube: "Big".into(), rules: None }]).unwrap();
            db.execute(vec![Op::SetRules { cube: "Big".into(), rules: Some(rule.into()) }]).unwrap();
            let model = db.model();
            let t = std::time::Instant::now();
            let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
            times.push(t.elapsed());
            sum = r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).sum();
        }
        println!("20 x 20 totals, a lookup total of 2,000 per leaf, {label}: {times:?} (sum {sum})");
    }
}

/// A checkpoint of many small cubes written to since the last one: a run
/// file and a filter file for each, all made durable before the checkpoint
/// refers to them.
#[test]
#[ignore = "performance measurement"]
fn checkpoint_of_many_cubes() {
    const CUBES: usize = 150;
    let dir = tempfile::tempdir().unwrap();
    let c = DatabaseConfig::in_dir("T", dir.path());
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let items: Vec<String> = (0..2000).map(|i| format!("i{i}")).collect();
    dim(&mut ops, "Item", "All Items", &items, 100, "IG");
    ops.push(Op::CreateDimension { name: "M".into() });
    for m in ["a", "b", "c", "d"] {
        ops.push(Op::AddElement {
            dimension: "M".into(),
            hierarchy: String::new(),
            name: m.into(),
            element_type: ElementType::Numeric,
        });
    }
    for c in 0..CUBES {
        ops.push(Op::CreateCube { name: format!("C{c}"), dimensions: vec!["Item".into(), "M".into()] });
    }
    db.execute(ops).unwrap();
    let mut times = Vec::new();
    for round in 0..3 {
        let model = db.model();
        let mut ops = Vec::new();
        for c in 0..CUBES {
            let name = format!("C{c}");
            let cube = model.cube(&name).unwrap();
            let cells = (0..8000)
                .map(|n| CellWrite {
                    coords: model
                        .resolve(cube, &[items[n / 4].as_str().into(), ["a", "b", "c", "d"][n % 4].into()])
                        .unwrap(),
                    value: CellValue::Number((n + c + round) as f64 + 0.5),
                })
                .collect();
            ops.push(Op::WriteCells { cube: name, cells });
        }
        drop(model);
        db.execute(ops).unwrap();
        let t = std::time::Instant::now();
        db.checkpoint().unwrap();
        times.push(t.elapsed());
    }
    println!("a checkpoint of {CUBES} cubes of 8,000 cells written since the last: {times:?}");
}

/// `NON EMPTY` over the leaves of a rule cube: 2,000 by 2,000 tuples, a
/// third of them given a value by a rule, the candidates listed from the
/// rule's key set.
#[test]
#[ignore = "performance measurement"]
fn non_empty_over_rule_cells() {
    let leaves = 2000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, 100, "GA");
    dim(&mut ops, "B", "All", &names, 100, "GB");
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
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(cube, &[n.as_str().into(), "e0".into(), "Units".into()]).unwrap()[0])
        .collect();
    let mid = |m: &str| model.resolve(cube, &["e0".into(), "e0".into(), m.into()]).unwrap()[2];
    let (units, price) = (mid("Units"), mid("Price"));
    drop(model);
    let mut cells = Vec::new();
    for a in 0..leaves {
        for b in (a % 3..leaves).step_by(3) {
            cells.push(CellWrite {
                coords: vec![ids[a], ids[b], units],
                value: CellValue::Number((a + b) as f64 + 1.0),
            });
            cells.push(CellWrite { coords: vec![ids[a], ids[b], price], value: CellValue::Number(2.0) });
        }
    }
    for chunk in cells.chunks(200_000) {
        db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: chunk.to_vec() }]).unwrap();
    }
    db.execute(vec![Op::SetRules {
        cube: "Big".into(),
        rules: Some("['Revenue'] = N: ['Units'] * ['Price'];\n".into()),
    }])
    .unwrap();
    let q = mdx::parse_query(concat!(
        "SELECT {[M].[M].[Revenue]} ON 0, NON EMPTY {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([A].[A])}, 0)} * \
         {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([B].[B])}, 0)} ON 1 FROM [Big]"
    ))
    .unwrap();
    let mut times = Vec::new();
    let mut rows = 0;
    for _ in 0..3 {
        let model = db.model();
        let t = std::time::Instant::now();
        let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
        times.push(t.elapsed());
        rows = r.axes[1].tuples.len();
    }
    println!(
        "NON EMPTY over 4M tuples of a rule cube: {:?} then {:?} then {:?} ({rows} rows)",
        times[0], times[1], times[2]
    );
    // A grid of the rule's cells and the stored ones beside them, with and
    // without the cells' flags (whether a rule gives each, worked out per
    // cell where they are asked for).
    let grid = mdx::parse_query(concat!(
        "SELECT {[M].[M].Members} ON 0, {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([A].[A])}, 0)} * \
         {HEAD(",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([B].[B])}, 0), 100)} ON 1 FROM [Big]"
    ))
    .unwrap();
    for (rule, flags) in [("plain", false), ("plain", true), ("conditional", false), ("conditional", true)] {
        // (A rule that may leave a cell as it is: whether it gives a cell
        // is its condition worked out at the cell.)
        if rule == "conditional" && !flags {
            db.execute(vec![Op::SetRules {
                cube: "Big".into(),
                rules: Some(
                    "['Revenue'] = N: IF(['Units'] > 1500, ['Units'] * ['Price'], STET);
"
                    .into(),
                ),
            }])
            .unwrap();
        }
        let model = db.model();
        let opts = MdxOptions { cell_flags: flags, ..MdxOptions::default() };
        let mut best = std::time::Duration::MAX;
        let mut cells = 0;
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let r = mdx::execute(&model, &grid, opts, &AllowAll).unwrap();
            best = best.min(t.elapsed());
            cells = r.cells.len();
        }
        println!(
            "grid of {cells} cells of a {rule} rule cube, {}: {best:?}",
            if flags { "with flags" } else { "values only" }
        );
    }
}

/// Readers at once: how reads scale with the threads doing them, on one
/// cube. A read that scales less than its threads waits for something the
/// others hold.
#[test]
#[ignore = "performance measurement"]
fn readers_at_once() {
    let leaves = 1000usize;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("R", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, 50, "GA");
    dim(&mut ops, "B", "All", &names, 50, "GB");
    ops.push(Op::CreateDimension { name: "M".into() });
    for m in ["Units", "Price", "Revenue"] {
        ops.push(Op::AddElement {
            dimension: "M".into(),
            hierarchy: String::new(),
            name: m.into(),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube { name: "Plain".into(), dimensions: vec!["A".into(), "B".into(), "M".into()] });
    ops.push(Op::CreateCube { name: "Ruled".into(), dimensions: vec!["A".into(), "B".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Plain").unwrap();
    let ids: Vec<u32> = names
        .iter()
        .map(|n| model.resolve(cube, &[n.as_str().into(), "e0".into(), "Units".into()]).unwrap()[0])
        .collect();
    let mid = |m: &str| model.resolve(cube, &["e0".into(), "e0".into(), m.into()]).unwrap()[2];
    let (units, price) = (mid("Units"), mid("Price"));
    drop(model);
    for cube in ["Plain", "Ruled"] {
        let mut cells = Vec::new();
        for a in 0..leaves {
            for b in (a % 4..leaves).step_by(4) {
                cells.push(CellWrite {
                    coords: vec![ids[a], ids[b], units],
                    value: CellValue::Number((a + b) as f64 + 1.0),
                });
                cells.push(CellWrite { coords: vec![ids[a], ids[b], price], value: CellValue::Number(2.0) });
            }
        }
        for chunk in cells.chunks(200_000) {
            db.execute(vec![Op::WriteCells { cube: cube.into(), cells: chunk.to_vec() }]).unwrap();
        }
    }
    db.execute(vec![Op::SetRules {
        cube: "Ruled".into(),
        rules: Some("['Revenue'] = N: ['Units'] * ['Price'];\n".into()),
    }])
    .unwrap();
    let groups = |d: &str| format!("{{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([{d}].[{d}])}}, 1)}}");
    let shapes = [
        ("a group total of a plain cube", "Plain", "Units", true),
        ("a group total of a rule cube", "Ruled", "Revenue", true),
        ("a grid of 20 x 20 group totals, plain", "Plain", "Units", false),
        ("a grid of 20 x 20 group totals, rules", "Ruled", "Revenue", false),
    ];
    for (what, cube, m, single) in shapes {
        let text = if single {
            format!("SELECT {{[A].[A].[GA3]}} ON 0, {{[B].[B].[GB7]}} ON 1 FROM [{cube}] WHERE ([M].[M].[{m}])")
        } else {
            format!("SELECT {} ON 0, {} ON 1 FROM [{cube}] WHERE ([M].[M].[{m}])", groups("A"), groups("B"))
        };
        let q = mdx::parse_query(&text).unwrap();
        // (Once first: what is kept after it is what every reader reads.)
        mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
        let mut one = 0.0;
        // Doubling up to the machine's threads, and those (a machine of
        // many cores shows what one of a few cannot).
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let mut counts: Vec<usize> =
            std::iter::successors(Some(1usize), |n| Some(n * 2)).take_while(|n| *n < cores).collect();
        counts.push(cores);
        for threads in counts {
            let each = if single { 12000 } else { 1200 };
            // (The best of three: a laptop's clock moves between runs.)
            let rate = (0..3)
                .map(|_| {
                    let t = std::time::Instant::now();
                    std::thread::scope(|s| {
                        for _ in 0..threads {
                            let (db, q) = (&db, &q);
                            s.spawn(move || {
                                for _ in 0..each {
                                    mdx::execute(&db.model(), q, MdxOptions::default(), &AllowAll).unwrap();
                                }
                            });
                        }
                    });
                    (threads * each) as f64 / t.elapsed().as_secs_f64()
                })
                .fold(0.0, f64::max);
            if threads == 1 {
                one = rate;
            }
            println!("{what}, {threads} readers: {rate:.0} queries/s ({:.1}x one)", rate / one);
        }
    }
}

/// Writers of other cubes while model changes write many cells: each change
/// adds an element and writes 200,000 cells of its own cube. The writers'
/// slowest commit shows how long a change held them off.
#[test]
#[ignore = "performance measurement"]
fn writers_beside_a_model_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("B", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let names: Vec<String> = (0..1000).map(|i| format!("e{i}")).collect();
    let mut ops = Vec::new();
    dim(&mut ops, "Row", "All", &names, 100, "G");
    dim(&mut ops, "Col", "All", &names, 100, "G");
    for cube in ["Big", "W0", "W1", "W2", "W3"] {
        ops.push(Op::CreateCube { name: cube.into(), dimensions: vec!["Row".into(), "Col".into()] });
    }
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap().clone();
    let ids: Vec<u32> =
        names.iter().map(|n| model.resolve(&cube, &[n.as_str().into(), "e0".into()]).unwrap()[0]).collect();
    drop(model);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let (writes, slowest, changes, change_time) = std::thread::scope(|s| {
        let writers: Vec<_> = (0..4)
            .map(|w| {
                let (db, ids, stop) = (&db, &ids, &stop);
                s.spawn(move || {
                    let (mut n, mut worst) = (0u64, std::time::Duration::ZERO);
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let cells = vec![CellWrite {
                            coords: vec![ids[n as usize % 1000], ids[w]],
                            value: CellValue::Number(n as f64 + 1.0),
                        }];
                        let t = std::time::Instant::now();
                        db.execute(vec![Op::WriteCells { cube: format!("W{w}"), cells }]).unwrap();
                        worst = worst.max(t.elapsed());
                        n += 1;
                    }
                    (n, worst)
                })
            })
            .collect();
        let mut changes = 0;
        let mut took = std::time::Duration::ZERO;
        for i in 0..5 {
            let mut ops = vec![Op::AddElement {
                dimension: "Col".into(),
                hierarchy: String::new(),
                name: format!("x{i}"),
                element_type: ElementType::Numeric,
            }];
            let cells: Vec<CellWrite> = (0..200_000usize)
                .map(|k| CellWrite {
                    coords: vec![ids[k % 1000], ids[(k / 1000) % 1000]],
                    value: CellValue::Number((i * 1_000_000 + k) as f64),
                })
                .collect();
            ops.push(Op::WriteCells { cube: "Big".into(), cells });
            let t = std::time::Instant::now();
            db.execute(ops).unwrap();
            took += t.elapsed();
            changes += 1;
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let (n, worst) = writers
            .into_iter()
            .map(|h| h.join().unwrap())
            .fold((0, std::time::Duration::ZERO), |a, b| (a.0 + b.0, a.1.max(b.1)));
        (n, worst, changes, took)
    });
    println!(
        "{changes} model changes of 200,000 cells: {:?} each; 4 writers of other cubes: {writes} commits, slowest {slowest:?}",
        change_time / changes
    );
}

fn process_env(dir: &std::path::Path) -> saltydb_ti::Env {
    saltydb_ti::Env {
        file_root: dir.to_path_buf(),
        user: "admin".into(),
        max_depth: 16,
        security_access: true,
        hash_password: None,
        verify_password: None,
        sandbox: None,
        hooks: None,
        allow_commands: false,
        commands_inherit_environment: true,
        files_anywhere: false,
        refuse: None,
    }
}

/// A process reading a cube view whose four variables are the elements of
/// three dimensions and the value.
fn view_reader(cube: &str, view: &str, names: [&str; 3]) -> saltydb_ti::Process {
    use saltydb_ti as ti;
    let mut p = ti::Process::new("Reader");
    p.data_source = ti::DataSource {
        kind: concat!(name_prefix!(), "CubeView").into(),
        properties: vec![
            ("dataSourceNameForServer".into(), ti::SourceValue::Text(cube.into())),
            ("view".into(), ti::SourceValue::Text(view.into())),
        ],
    };
    let var =
        |name: &str, kind, position| ti::Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 };
    p.variables = vec![
        var(names[0], ti::VarKind::String, 1),
        var(names[1], ti::VarKind::String, 2),
        var(names[2], ti::VarKind::String, 3),
        var("vN", ti::VarKind::Numeric, 4),
    ];
    p
}

/// A process that seeds one version from another, as planning models do:
/// it clears the target slice (`ViewZeroOut` of a view of its own), then
/// reads the source through a view whose subsets it makes and writes every
/// cell into the target with `CellPutN`, all in one run. Against the same
/// load without the clearing, and the clearing alone. (Measured over HTTP on
/// a migrated model: such a seed of a million cells took 180 s against 11 s
/// on the reference server, where the load alone took 5.6 s and the
/// clearing alone 1.2 s.)
#[test]
#[ignore = "performance measurement"]
fn process_reloads_cells_it_cleared() {
    use saltydb_ti as ti;
    const ITEMS: usize = 2000;
    const BUYERS: usize = 400;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let items: Vec<String> = (0..ITEMS).map(|i| format!("i{i}")).collect();
    let buyers: Vec<String> = (0..BUYERS).map(|i| format!("k{i}")).collect();
    dim(&mut ops, "Item", "All Items", &items, 100, "IG");
    dim(&mut ops, "Buyer", "All Buyers", &buyers, 50, "BG");
    ops.push(Op::CreateDimension { name: "Edition".into() });
    for v in ["Source", "Target"] {
        ops.push(Op::AddElement {
            dimension: "Edition".into(),
            hierarchy: String::new(),
            name: v.into(),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube { name: "Flow".into(), dimensions: vec!["Edition".into(), "Item".into(), "Buyer".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Flow").unwrap();
    // A quarter of the item-buyer pairs in both editions (the target as an
    // earlier seed left it).
    let held = || (0..ITEMS * BUYERS).filter(|n| n % 4 == 1);
    let mut cells = Vec::new();
    for e in ["Source", "Target"] {
        for n in held() {
            cells.push(CellWrite {
                coords: model
                    .resolve(cube, &[e.into(), items[n / BUYERS].as_str().into(), buyers[n % BUYERS].as_str().into()])
                    .unwrap(),
                value: CellValue::Number((n % 89 + 1) as f64),
            });
        }
    }
    let count = cells.len() / 2;
    drop(model);
    for chunk in cells.chunks(200_000) {
        db.execute(vec![Op::WriteCells { cube: "Flow".into(), cells: chunk.to_vec() }]).unwrap();
    }
    // A rule over the target that leaves its cells writable (STET), as a
    // forecast's actual months are.
    db.execute(vec![Op::SetRules {
        cube: "Flow".into(),
        rules: Some("['Target'] = N: IF(ELLEV('Item', !Item) > 5, 1, STET);\n".into()),
    }])
    .unwrap();
    let env = process_env(dir.path());
    let clear = "ViewCreate('Flow', 'zo', 1); SubsetCreate('Edition', 'zo', 1); SubsetElementInsert('Edition', 'zo', 'Target', 1);
ViewSubsetAssign('Flow', 'zo', 'Edition', 'zo'); ViewZeroOut('Flow', 'zo');\n";
    let source = "ViewCreate('Flow', 'src', 1); SubsetCreate('Edition', 'src', 1); SubsetElementInsert('Edition', 'src', 'Source', 1);
ViewSubsetAssign('Flow', 'src', 'Edition', 'src');
ViewExtractSkipZeroesSet('Flow', 'src', 1); ViewExtractSkipCalcsSet('Flow', 'src', 1); ViewExtractSkipRuleValuesSet('Flow', 'src', 0);
DatasourceType = 'VIEW'; DatasourceNameForServer = 'Flow'; DatasourceCubeview = 'src';\n";
    let total = || {
        db.read_cell("Flow", &["Target".into(), "All Items".into(), "All Buyers".into()]).unwrap().as_number().unwrap()
    };
    let expected: f64 = held().map(|n| ((n % 89 + 1) * 2) as f64).sum();
    // The clearing in a process of its own, called first (as a utility
    // process is).
    let mut helper = ti::Process::new("Clear");
    helper.prolog = clear.into();
    db.execute(vec![Op::SetProcess { process: helper }]).unwrap();
    for (label, prolog, load) in [
        ("cleared by a process it calls, then loaded", format!("ExecuteProcess('Clear');\n{source}"), true),
        ("cleared, then loaded", format!("{clear}{source}"), true),
        ("loaded without clearing", source.to_string(), true),
        ("cleared only", clear.to_string(), false),
    ] {
        let mut p = view_reader("Flow", "src", ["vE", "vI", "vB"]);
        p.prolog = if load { prolog } else { format!("{prolog}ProcessQuit;") };
        p.data = "CellPutN(vN * 2, 'Flow', 'Target', vI, vB);".into();
        let t = std::time::Instant::now();
        let out = ti::execute_definition(&db, &p, &[], &env).unwrap();
        let e = t.elapsed();
        if load {
            assert_eq!(out.status, ti::Status::CompletedSuccessfully, "{label}: {:?}", out.log.map(|l| l.lines));
            assert_eq!(total(), expected, "{label}");
        }
        println!("a seed of {count} cells, {label}: {e:?}");
    }
}

/// Totals cached for a cube with rules, then a subset made on one of its
/// dimensions (a client saving one, or a process making one for a view):
/// the subset changes no cell, so the totals read again come from the
/// cache. And a process reading the same totals through a view whose
/// subsets it makes, run three times: the later runs read what the first
/// worked out. (Measured over HTTP on a migrated model: a trial balance
/// read so took 24 s on every run against 0.23 s on the reference server,
/// and 16 ms for the same cells read again by a query.)
#[test]
#[ignore = "performance measurement"]
fn totals_after_a_subset_is_made() {
    use saltydb_ti as ti;
    const ITEMS: usize = 2000;
    const PARTS: usize = 500;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let items: Vec<String> = (0..ITEMS).map(|i| format!("i{i}")).collect();
    let parts: Vec<String> = (0..PARTS).map(|i| format!("p{i}")).collect();
    dim(&mut ops, "Item", "All Items", &items, 100, "IG");
    dim(&mut ops, "Part", "All Parts", &parts, 50, "PG");
    ops.push(Op::CreateDimension { name: "Gauge".into() });
    for m in ["Qty", "Rate", "Worth"] {
        ops.push(Op::AddElement {
            dimension: "Gauge".into(),
            hierarchy: String::new(),
            name: m.into(),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube { name: "Ledge".into(), dimensions: vec!["Item".into(), "Part".into(), "Gauge".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Ledge").unwrap();
    let mut cells = Vec::new();
    for n in (0..ITEMS * PARTS).filter(|n| n % 3 == 0) {
        let (i, p) = (items[n / PARTS].as_str(), parts[n % PARTS].as_str());
        cells.push(CellWrite {
            coords: model.resolve(cube, &[i.into(), p.into(), "Qty".into()]).unwrap(),
            value: CellValue::Number((n % 13 + 1) as f64),
        });
        cells.push(CellWrite {
            coords: model.resolve(cube, &[i.into(), p.into(), "Rate".into()]).unwrap(),
            value: CellValue::Number((n % 7 + 1) as f64 / 4.0),
        });
    }
    drop(model);
    for chunk in cells.chunks(200_000) {
        db.execute(vec![Op::WriteCells { cube: "Ledge".into(), cells: chunk.to_vec() }]).unwrap();
    }
    db.execute(vec![Op::SetRules { cube: "Ledge".into(), rules: Some("['Worth'] = N: ['Qty'] * ['Rate'];\n".into()) }])
        .unwrap();
    let q = mdx::parse_query(concat!(
        "SELECT {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([Part].[Part])}, 0)} ON 0, \
         {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([Item].[Item])}, 1)} ON 1 FROM [Ledge] WHERE ([Gauge].[Gauge].[Worth])"
    ))
    .unwrap();
    let query = || {
        let t = std::time::Instant::now();
        let r = mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
        (t.elapsed(), r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).sum::<f64>())
    };
    let (first, sum) = query();
    let (again, _) = query();
    db.execute(vec![Op::CreateSubset {
        dimension: "Item".into(),
        hierarchy: String::new(),
        name: "picked".into(),
        expression: None,
        elements: vec!["i7".into(), "i9".into()],
    }])
    .unwrap();
    let (after, sum_after) = query();
    assert_eq!(sum, sum_after);
    println!("20 x 500 totals of a rule: first {first:?}, again {again:?}, after a subset is made {after:?}");
    let env = process_env(dir.path());
    let mut p = view_reader("Ledge", "tb", ["vI", "vP", "vG"]);
    p.prolog = concat!("ViewCreate('Ledge', 'tb', 1);
SubsetCreate('Gauge', 'tb', 1); SubsetElementInsert('Gauge', 'tb', 'Worth', 1); ViewSubsetAssign('Ledge', 'tb', 'Gauge', 'tb');
SubsetCreateByMDX('tb_i', '{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Item])}, 1)}', 'Item', 1); ViewSubsetAssign('Ledge', 'tb', 'Item', 'tb_i');
SubsetCreateByMDX('tb_p', '{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([Part])}, 0)}', 'Part', 1); ViewSubsetAssign('Ledge', 'tb', 'Part', 'tb_p');
ViewExtractSkipZeroesSet('Ledge', 'tb', 1); ViewExtractSkipCalcsSet('Ledge', 'tb', 0); ViewExtractSkipRuleValuesSet('Ledge', 'tb', 0);
DatasourceType = 'VIEW'; DatasourceNameForServer = 'Ledge'; DatasourceCubeview = 'tb'; t = 0;")
        .into();
    p.data = "t = t + vN;".into();
    let mut times = Vec::new();
    for _ in 0..3 {
        let t = std::time::Instant::now();
        let out = ti::execute_definition(&db, &p, &[], &env).unwrap();
        times.push(t.elapsed());
        assert_eq!(out.status, ti::Status::CompletedSuccessfully, "{:?}", out.log.map(|l| l.lines));
    }
    println!("the same totals read by a process through a view it makes: {times:?}");
}

/// A balance carried forward month by month (a ledger's current-year
/// earnings: last month's balance plus this month's net income, read at the
/// total of all cost centers), read cold for every entity at one month and
/// at two. Each cell is a chain of up to twelve months, each link a total
/// over every account and cost center. One month (130 cells) goes cell by
/// cell; two months (260 cells) is a block the kernels take. (Measured over
/// HTTP on a migrated model, cold: one month 0.85 s, two months 21 s, the
/// grid of every account beside it 23 s; the reference server 0.21 s, 0.39 s
/// and 0.57 s.)
#[test]
#[ignore = "performance measurement"]
fn balance_carried_forward_in_a_grid() {
    use saltydb_core::{AttrValue, AttributeKind};
    const UNITS: usize = 130;
    const DESKS: usize = 500;
    const LINES: usize = 60;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let units: Vec<String> = (0..UNITS).map(|i| format!("u{i}")).collect();
    let desks: Vec<String> = (0..DESKS).map(|i| format!("d{i}")).collect();
    let lines: Vec<String> = (0..LINES).map(|i| format!("n{i}")).collect();
    let months: Vec<String> = (1..=12).map(|m| format!("m{m:02}")).collect();
    dim(&mut ops, "Unit", "All Units", &units, 10, "UG");
    dim(&mut ops, "Desk", "All Desks", &desks, 50, "DG");
    dim(&mut ops, "Line", "Net Result", &lines, 10, "LG");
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
    // 60 cells a unit and month, on desks and lines spread about.
    let mut cells = Vec::new();
    for u in 0..UNITS {
        for (mi, m) in months.iter().enumerate() {
            for k in 0..60usize {
                let desk = (u * 37 + mi * 11 + k * 101) % DESKS;
                let line = (u + k * 7) % LINES;
                cells.push(CellWrite {
                    coords: model
                        .resolve(
                            cube,
                            &[
                                units[u].as_str().into(),
                                m.as_str().into(),
                                desks[desk].as_str().into(),
                                lines[line].as_str().into(),
                            ],
                        )
                        .unwrap(),
                    value: CellValue::Number(((u + mi + k) % 17) as f64 - 6.0),
                });
            }
        }
    }
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Book".into(), cells }]).unwrap();
    // (First a statement over every leaf that passes them on, as a ledger's
    // copy of closed months into its forecasts does: no total is the cube's
    // own sum.)
    let rules = "[] = N: IF(ATTRN('Month', !Month, 'Number') > 12, 1, CONTINUE);
['Carried', 'd0'] = N: IF(ATTRN('Month', !Month, 'Number') = 1, 0,
    DB('Book', !Unit, ATTRS('Month', !Month, 'Before'), 'd0', 'Carried'))
  + DB('Book', !Unit, !Month, 'All Desks', 'Net Result');\n";
    let grid = |months: &str| {
        mdx::parse_query(&format!(
            "SELECT {{{months}}} ON 0, {{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([Unit].[Unit])}}, 0)}} ON 1 FROM [Book] \
             WHERE ([Desk].[Desk].[All Desks], [Line].[Line].[Carried])"
        ))
        .unwrap()
    };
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
    for (label, q) in [
        ("one month (130 cells)", grid("[Month].[Month].[m12]")),
        ("two months (260 cells)", grid("[Month].[Month].[m11], [Month].[Month].[m12]")),
        ("every line at one month (7,930 cells)", every_line),
    ] {
        let mut times = Vec::new();
        let mut sum = 0.0;
        for _ in 0..2 {
            // (Set anew: every read is a first read.)
            db.execute(vec![Op::SetRules { cube: "Book".into(), rules: None }]).unwrap();
            db.execute(vec![Op::SetRules { cube: "Book".into(), rules: Some(rules.into()) }]).unwrap();
            let _ = saltydb_core::rules::stats::take();
            let t = std::time::Instant::now();
            let r = mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
            times.push(t.elapsed());
            sum = r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).sum();
        }
        println!("a balance carried forward, cold, {label}: {times:?} (sum {sum})");
        println!("  {:?}", saltydb_core::rules::stats::take());
    }
}

/// Stock carried from month to month: a month opens with what the month
/// before closed with, and closes with that plus what was received less
/// what was used, which is a total of another cube (every product's need
/// of the material). Read cold at the last of 36 months for every material
/// and plant together, at the twelfth, and for all months. (Measured over
/// HTTP on a model of 400 materials and 12 plants, cold: the last month
/// 11.4 s, the twelfth 2.0 s, every month 7.6 s; the reference server
/// 2.2 s for every month.)
#[test]
#[ignore = "performance measurement"]
fn stock_carried_forward_through_a_total_of_another_cube() {
    use saltydb_core::{AttrValue, AttributeKind};
    let materials_n: usize = std::env::var("SALTYDB_STOCK_MATERIALS").ok().and_then(|v| v.parse().ok()).unwrap_or(400);
    const PLANTS: usize = 12;
    const PRODUCTS: usize = 200;
    const MONTHS: usize = 36;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("T", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let materials: Vec<String> = (0..materials_n).map(|i| format!("r{i}")).collect();
    let plants: Vec<String> = (0..PLANTS).map(|i| format!("p{i}")).collect();
    let products: Vec<String> = (0..PRODUCTS).map(|i| format!("f{i}")).collect();
    let months: Vec<String> = (1..=MONTHS).map(|m| format!("m{m:02}")).collect();
    dim(&mut ops, "Material", "All Materials", &materials, 50, "MC");
    dim(&mut ops, "Plant", "All Plants", &plants, 4, "PR");
    dim(&mut ops, "Product", "All Products", &products, 20, "PF");
    dim(&mut ops, "Month", "All Months", &months, 12, "Y");
    ops.push(Op::AddAttribute { dimension: "Month".into(), name: "Before".into(), kind: AttributeKind::String });
    for (i, m) in months.iter().enumerate().skip(1) {
        ops.push(Op::SetAttribute {
            dimension: "Month".into(),
            hierarchy: String::new(),
            element: m.clone(),
            attribute: "Before".into(),
            value: Some(AttrValue::Text(months[i - 1].clone())),
        });
    }
    ops.push(Op::CreateDimension { name: "StockM".into() });
    for (name, t) in [
        ("Opening", ElementType::Numeric),
        ("Receipts", ElementType::Numeric),
        ("Used", ElementType::Numeric),
        ("Closing", ElementType::Consolidated),
    ] {
        ops.push(Op::AddElement {
            dimension: "StockM".into(),
            hierarchy: String::new(),
            name: name.into(),
            element_type: t,
        });
    }
    for (child, weight) in [("Opening", 1.0), ("Receipts", 1.0), ("Used", -1.0)] {
        ops.push(Op::AddEdge {
            dimension: "StockM".into(),
            hierarchy: String::new(),
            parent: "Closing".into(),
            child: child.into(),
            weight,
        });
    }
    ops.push(Op::CreateCube {
        name: "Need".into(),
        dimensions: vec!["Product".into(), "Material".into(), "Plant".into(), "Month".into()],
    });
    ops.push(Op::CreateCube {
        name: "Demand".into(),
        dimensions: vec!["Product".into(), "Plant".into(), "Month".into()],
    });
    ops.push(Op::CreateCube { name: "Parts".into(), dimensions: vec!["Product".into(), "Material".into()] });
    ops.push(Op::CreateCube {
        name: "Orders".into(),
        dimensions: vec!["Material".into(), "Plant".into(), "Month".into()],
    });
    ops.push(Op::AddAttribute { dimension: "Material".into(), name: "Lead".into(), kind: AttributeKind::Numeric });
    for (i, r) in materials.iter().enumerate().filter(|(i, _)| i % 4 != 0) {
        ops.push(Op::SetAttribute {
            dimension: "Material".into(),
            hierarchy: String::new(),
            element: r.clone(),
            attribute: "Lead".into(),
            value: Some(AttrValue::Number((i % 4) as f64)),
        });
    }
    ops.push(Op::CreateCube {
        name: "Stock".into(),
        dimensions: vec!["Material".into(), "Plant".into(), "Month".into(), "StockM".into()],
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let (need, stock) = (model.cube("Need").unwrap(), model.cube("Stock").unwrap());
    let at =
        |cube, names: &[&str]| model.resolve(cube, &names.iter().map(|n| (*n).into()).collect::<Vec<_>>()).unwrap();
    let (mut needs, mut receipts) = (Vec::new(), Vec::new());
    let mut seed = 0x51ED_270B_1F3A_9C4Du64;
    let mut next = |n: u64| {
        seed = saltydb_core::xorshift(seed);
        seed % n
    };
    for r in 0..materials_n {
        // (Three products need a material, in half the plants and most months.)
        for k in 0..3 {
            let f = (r * 7 + k * 61) % PRODUCTS;
            for p in (0..PLANTS).filter(|p| (p + r + k) % 2 == 0) {
                for m in 0..MONTHS {
                    if next(10) < 8 {
                        needs.push(CellWrite {
                            coords: at(need, &[&products[f], &materials[r], &plants[p], &months[m]]),
                            value: CellValue::Number((1 + next(400)) as f64 / 4.0),
                        });
                    }
                }
            }
        }
        for p in 0..PLANTS {
            for m in 0..MONTHS {
                if next(12) == 0 {
                    receipts.push(CellWrite {
                        coords: at(stock, &[&materials[r], &plants[p], &months[m], "Receipts"]),
                        value: CellValue::Number((500 * (1 + next(30))) as f64),
                    });
                }
            }
        }
    }
    println!("{} needs, {} receipts", needs.len(), receipts.len());
    drop(model);
    db.execute(vec![Op::WriteCells { cube: "Need".into(), cells: needs }]).unwrap();
    // (The same amounts as orders, for the variant that reads them a lead time later.)
    let orders: Vec<CellWrite> =
        receipts.iter().map(|w| CellWrite { coords: w.coords[..3].to_vec(), value: w.value.clone() }).collect();
    db.execute(vec![Op::WriteCells { cube: "Orders".into(), cells: orders }]).unwrap();
    db.execute(vec![Op::WriteCells { cube: "Stock".into(), cells: receipts }]).unwrap();
    // (What the model measured had beside the two statements: a statement
    // for the closing of a year, passed on at a month; receipts read a
    // lead time earlier, by the month's place in its dimension.)
    let variant: u32 = std::env::var("SALTYDB_STOCK_VARIANT").ok().and_then(|v| v.parse().ok()).unwrap_or(7);
    let mut rules = String::new();
    if variant & 1 != 0 {
        rules.push_str(
            "['Closing'] = C: IF(ELLEV('Month', !Month) > 0, DB('Stock', !Material, !Plant, 'm36', 'Closing'), CONTINUE);\n",
        );
    }
    rules.push_str(
        "['Opening'] = N: IF(ATTRS('Month', !Month, 'Before') @= '', 100,
    DB('Stock', !Material, !Plant, ATTRS('Month', !Month, 'Before'), 'Closing'));
['Used'] = N: DB('Need', 'All Products', !Material, !Plant, !Month);\n",
    );
    if variant & 2 != 0 {
        rules.push_str(
            "['Receipts'] = N: DB('Orders', !Material, !Plant, DIMNM('Month', DIMIX('Month', !Month) - ATTRN('Material', !Material, 'Lead')));\n",
        );
    }
    println!("variant {variant}");
    // (The need worked out by a rule: what is demanded of each product times
    // what the product takes of the material. The same numbers, as far as
    // the totals of a material, plant and month go, are not: other data.)
    if variant & 4 != 0 {
        let model = db.model();
        let (demand, parts) = (model.cube("Demand").unwrap(), model.cube("Parts").unwrap());
        let at =
            |cube, names: &[&str]| model.resolve(cube, &names.iter().map(|n| (*n).into()).collect::<Vec<_>>()).unwrap();
        let (mut d, mut p) = (Vec::new(), Vec::new());
        for f in 0..PRODUCTS {
            for pl in (0..PLANTS).filter(|pl| (pl + f) % 5 < 2) {
                for m in (0..MONTHS).filter(|m| (m + f + pl) % 5 != 0) {
                    d.push(CellWrite {
                        coords: at(demand, &[&products[f], &plants[pl], &months[m]]),
                        value: CellValue::Number((10 + (f * 13 + pl * 7 + m) % 500) as f64),
                    });
                }
            }
            for k in 0..6 {
                p.push(CellWrite {
                    coords: at(parts, &[&products[f], &materials[(f * 17 + k * 67) % materials_n]]),
                    value: CellValue::Number((1 + (f + k * 3) % 40) as f64 / 10.0),
                });
            }
        }
        drop(model);
        db.execute(vec![Op::WriteCells { cube: "Need".into(), cells: Vec::new() }]).unwrap();
        db.execute(vec![Op::WriteCells { cube: "Demand".into(), cells: d }]).unwrap();
        db.execute(vec![Op::WriteCells { cube: "Parts".into(), cells: p }]).unwrap();
    }
    let need_rules = "[] = N: DB('Demand', !Product, !Plant, !Month) * DB('Parts', !Product, !Material);\n";
    let total = |month: &str, measure: &str| {
        mdx::parse_query(&format!(
            "SELECT {{[StockM].[StockM].[{measure}]}} ON 0 FROM [Stock] WHERE ([Material].[Material].[All Materials], \
             [Plant].[Plant].[All Plants], [Month].[Month].[{month}])"
        ))
        .unwrap()
    };
    for (label, q) in [
        ("what was used, every month", total("All Months", "Used")),
        ("the opening of the twelfth month", total("m12", "Opening")),
        ("the opening of the last month", total("m36", "Opening")),
        ("the opening of every month", total("All Months", "Opening")),
        ("the closing of every month", total("All Months", "Closing")),
    ] {
        if std::env::var("SALTYDB_STOCK_ONLY").is_ok_and(|only| !label.contains(&only)) {
            continue;
        }
        let mut times = Vec::new();
        let mut sum = 0.0;
        for _ in 0..2 {
            // (Every read a first read, of what was needed too.)
            if variant & 4 != 0 {
                db.execute(vec![Op::SetRules { cube: "Need".into(), rules: None }]).unwrap();
                db.execute(vec![Op::SetRules { cube: "Need".into(), rules: Some(need_rules.into()) }]).unwrap();
            }
            db.execute(vec![Op::SetRules { cube: "Stock".into(), rules: None }]).unwrap();
            db.execute(vec![Op::SetRules { cube: "Stock".into(), rules: Some(rules.clone()) }]).unwrap();
            let _ = saltydb_core::rules::stats::take();
            let t = std::time::Instant::now();
            let r = mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).unwrap();
            times.push(t.elapsed());
            sum = r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).sum();
            println!("  {:?}", saltydb_core::rules::stats::take());
        }
        println!("stock carried forward, cold, {label}: {times:?} (sum {sum})");
    }
}

/// Totals whose leaf combinations are looked up one by one (400 each, most
/// of them not stored) in a cube of 10 million cells, whose key filter is
/// larger than the processor's cache: each lookup's first read is a block
/// of that filter.
#[test]
#[ignore = "performance measurement"]
fn totals_looked_up_over_a_large_key_filter() {
    const LEAVES: usize = 20_000;
    let cells_wanted: usize =
        std::env::var("SALTYDB_FILTER_CELLS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000_000);
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("F", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..LEAVES).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, 10, "GA");
    dim(&mut ops, "B", "All", &names, 10, "GB");
    let four: Vec<String> = (0..4).map(|i| format!("m{i}")).collect();
    dim(&mut ops, "M", "All M", &four, 4, "GM");
    ops.push(Op::CreateCube { name: "F".into(), dimensions: vec!["A".into(), "B".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("F").unwrap();
    let a: Vec<u32> =
        names.iter().map(|n| model.resolve(cube, &[n.as_str().into(), "e0".into(), "m0".into()]).unwrap()[0]).collect();
    let b: Vec<u32> =
        names.iter().map(|n| model.resolve(cube, &["e0".into(), n.as_str().into(), "m0".into()]).unwrap()[1]).collect();
    let m: Vec<u32> =
        four.iter().map(|n| model.resolve(cube, &["e0".into(), "e0".into(), n.as_str().into()]).unwrap()[2]).collect();
    drop(model);
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut written = 0;
    while written < cells_wanted {
        let cells: Vec<CellWrite> = (0..1_000_000.min(cells_wanted - written))
            .map(|_| {
                let r = next();
                CellWrite {
                    coords: vec![
                        a[(r % LEAVES as u64) as usize],
                        b[((r >> 20) % LEAVES as u64) as usize],
                        m[((r >> 40) % 4) as usize],
                    ],
                    value: CellValue::Number(((r >> 50) % 97 + 1) as f64),
                }
            })
            .collect();
        written += cells.len();
        db.execute(vec![Op::WriteCells { cube: "F".into(), cells }]).unwrap();
    }
    db.checkpoint().unwrap();
    let model = db.model();
    let cube = model.cube("F").unwrap();
    let groups = LEAVES / 10;
    for round in 0..3 {
        let coords: Vec<Vec<u32>> = (0..4000)
            .map(|_| {
                let r = next();
                let at = [
                    format!("GA{}", r as usize % groups),
                    format!("GB{}", (r >> 24) as usize % groups),
                    "All M".to_string(),
                ];
                model.resolve(cube, &at.each_ref().map(|n| n.as_str().into())).unwrap()
            })
            .collect();
        let t = std::time::Instant::now();
        let mut sum = 0.0;
        for k in &coords {
            sum += model.read_cell(cube, k).unwrap().as_number().unwrap();
        }
        println!(
            "4000 totals of 400 combinations looked up over {written} cells, round {round}: {:?} (sum {sum})",
            t.elapsed()
        );
    }
}
