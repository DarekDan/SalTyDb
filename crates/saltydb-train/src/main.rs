//! Workloads for profile-guided builds.
//!
//! A release is built twice when it is profile-guided: once instrumented,
//! to run this program and record which code runs and which way its
//! branches go, and once more with that record (`tools\release.ps1`). The
//! program is built like the programs of a release (the same profile, the
//! same crates), so what it records is about the code a release holds. It
//! is not part of a release.
//!
//! The workloads are the engine's main paths, each a few seconds: grids of
//! leaf cells and of totals in a cube with rules, with writes between
//! them; loops of a process (arithmetic, strings, cell reads and writes);
//! MDX over sets of a large dimension; and large cellsets and long lists
//! through REST. Every one prints what it took, so the program also shows
//! what a build is worth: run a plain build of it and a guided one.
//!
//!   saltydb-train [--quick] [workload ...]     (all of them without arguments)
//!
//! `--quick` runs every workload at a hundredth of its size, in a few
//! seconds also in a debug build: the workspace's tests run it so (see
//! `tests/workloads.rs`), so that a change to the engine that breaks a
//! workload is found by the tests and not by the next release build. Its
//! timings mean nothing.

use saltydb_core::name_prefix;

use saltydb_core::compat::NAME_PREFIX;
use saltydb_server::compat::SCHEMA_ALIAS;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::time::{Duration, Instant};

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::{CellValue, CellWrite, Database, DatabaseConfig, ElementType, Op};
use saltydb_server::config::Config;

/// A dimension of leaves in groups of `per` under one total.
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

fn open(dir: &std::path::Path, name: &str) -> std::sync::Arc<Database> {
    let mut c = DatabaseConfig::in_dir(name, dir.join(name));
    c.storage.sync_mode = SyncMode::Never;
    Database::open(c).expect("database")
}

/// How large the workloads are: as written, or small (`--quick`).
static QUICK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `full`, or `small` in a quick run.
fn sized(full: usize, small: usize) -> usize {
    if QUICK.load(std::sync::atomic::Ordering::Relaxed) {
        small
    } else {
        full
    }
}

/// The best of `rounds` runs.
fn best(rounds: usize, mut f: impl FnMut()) -> Duration {
    (0..rounds)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed()
        })
        .min()
        .unwrap_or_default()
}

fn report(what: &str, took: Duration) {
    println!("{:>10.2} ms  {what}", took.as_secs_f64() * 1000.0);
}

/// Grids of leaf cells and of totals in a cube with rules, read again
/// after a cell is written.
fn grids(dir: &std::path::Path) {
    let (leaves, per) = (sized(2000, 200), sized(100, 10));
    let db = open(dir, "grids");
    let mut ops = Vec::new();
    let names: Vec<String> = (0..leaves).map(|i| format!("e{i}")).collect();
    dim(&mut ops, "A", "All", &names, per, "GA");
    dim(&mut ops, "B", "All", &names, per, "GB");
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
    db.execute(ops).expect("model");
    let (ids, units, price) = {
        let model = db.model();
        let cube = model.cube("Big").expect("cube");
        let ids: Vec<u32> = names
            .iter()
            .map(|n| model.resolve(cube, &[n.as_str().into(), "e0".into(), "Units".into()]).expect("element")[0])
            .collect();
        let mid = |m: &str| model.resolve(cube, &["e0".into(), "e0".into(), m.into()]).expect("measure")[2];
        (ids, mid("Units"), mid("Price"))
    };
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
    let load = best(1, || {
        for chunk in cells.chunks(200_000) {
            db.execute(vec![Op::WriteCells { cube: "Big".into(), cells: chunk.to_vec() }]).expect("cells");
        }
    });
    report("2.7M cells written in transactions of 200,000", load);
    db.execute(vec![Op::SetRules {
        cube: "Big".into(),
        rules: Some("['Revenue'] = N: ['Units'] * ['Price'];\n".into()),
    }])
    .expect("rules");
    let rows = concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([A].[A])}, 0)}");
    let cols = concat!("{HEAD({", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([B].[B])}, 0)}, 50)}");
    let groups = |d: &str| format!("{{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([{d}].[{d}])}}, 1)}}");
    let mut round = 0.0;
    let mut grid = |what: &str, columns: &str, rows: &str, measure: &str| {
        let q = mdx::parse_query(&format!("SELECT {columns} ON 0, {rows} ON 1 FROM [Big] WHERE ([M].[M].[{measure}])"))
            .expect("query");
        let took = best(4, || {
            round += 1.0;
            db.execute(vec![Op::WriteCells {
                cube: "Big".into(),
                cells: vec![CellWrite { coords: vec![ids[1], ids[1], units], value: CellValue::Number(round) }],
            }])
            .expect("write");
            let model = db.model();
            let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).expect("grid");
            std::hint::black_box(r.cells.len());
        });
        report(what, took);
    };
    grid("100,000 stored leaf cells, after a write", cols, rows, "Units");
    grid("100,000 leaf cells a rule calculates, after a write", cols, rows, "Revenue");
    grid("20 x 20 totals of stored cells, after a write", &groups("B"), &groups("A"), "Units");
    grid("20 x 20 totals of rule cells, after a write", &groups("B"), &groups("A"), "Revenue");
    grid("2,000 x 20 totals of rule cells, after a write", &groups("B"), rows, "Revenue");
}

/// Loops of a process.
fn processes(dir: &std::path::Path) {
    use saltydb_ti as ti;
    let db = open(dir, "processes");
    let mut ops = Vec::new();
    let rows: Vec<String> = (0..2000).map(|i| format!("r{i}")).collect();
    let cols: Vec<String> = (0..500).map(|i| format!("c{i}")).collect();
    dim(&mut ops, "R", "AllR", &rows, 100, "RG");
    dim(&mut ops, "C", "AllC", &cols, 100, "CG");
    ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
    db.execute(ops).expect("model");
    let env = ti::Env {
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
    };
    let n = sized(300_000, 3_000);
    for (label, body) in [
        ("arithmetic", "x = x + i * 2 - MOD(i, 7);"),
        ("a comparison of strings", "IF('r' | 'x' @= 'RX'); x = x + 1; ENDIF;"),
        ("string building", "s = 'r' | NumberToString(MOD(i, 2000)) | '-' | TRIM(STR(i, 8, 0));"),
        ("CellPutN", "CellPutN(i, 'Grid', 'r' | NumberToString(MOD(i, 2000)), 'c' | NumberToString(MOD(i, 500)));"),
        (
            "CellGetN",
            "x = x + CellGetN('Grid', 'r' | NumberToString(MOD(i, 2000)), 'c' | NumberToString(MOD(i, 500)));",
        ),
        ("CellGetN of a total", "x = x + CellGetN('Grid', 'RG' | NumberToString(MOD(i, 20)), 'AllC');"),
        (
            "CellIncrementN",
            "CellIncrementN(1, 'Grid', 'r' | NumberToString(MOD(i, 2000)), 'c' | NumberToString(MOD(i, 500)));",
        ),
        ("DIMIX and ELLEV", "x = x + DIMIX('R', 'r' | NumberToString(MOD(i, 2000))) + ELLEV('R', 'AllR');"),
    ] {
        let mut p = ti::Process::new("Loop");
        p.prolog = format!("i = 1; x = 0; WHILE(i <= {n}); {body} i = i + 1; END;");
        let took = best(2, || {
            ti::execute_definition(&db, &p, &[], &env).expect("process");
        });
        report(&format!("a process loop of {n}: {label}"), took);
    }
}

/// MDX over sets of a large dimension.
fn sets(dir: &std::path::Path) {
    let db = open(dir, "sets");
    let mut ops = vec![Op::CreateDimension { name: "Items".into() }, Op::CreateDimension { name: "Kind".into() }];
    let items = sized(200_000, 5_000);
    for i in 0..items {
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
    let made = best(1, || {
        db.execute(std::mem::take(&mut ops)).expect("model");
    });
    report("a dimension of 200,000 elements made", made);
    let cells: Vec<CellWrite> = {
        let model = db.model();
        let cube = model.cube("Stock").expect("cube");
        (0..items)
            .step_by(7)
            .map(|i| CellWrite {
                coords: model.resolve(cube, &[format!("item{i}").as_str().into(), "Amount".into()]).expect("cell"),
                value: CellValue::Number(i as f64 + 1.0),
            })
            .collect()
    };
    db.execute(vec![Op::WriteCells { cube: "Stock".into(), cells }]).expect("cells");
    let model = db.model();
    for (what, q) in [
        (
            "a pattern over 200,000 names, its first five on an axis",
            concat!("WITH SET [Sevens] AS {", name_prefix!(), "FILTERBYPATTERN({", name_prefix!(), "SUBSETALL([Items].[Items])}, \"*7*\")} SELECT {[Kind].[Kind].[Amount]} ON 0, {HEAD([Sevens], 5)} ON 1 FROM [Stock]"),
        ),
        ("200,000 rows NON EMPTY", concat!("SELECT {[Kind].[Kind].[Amount]} ON 0, NON EMPTY {", name_prefix!(), "SUBSETALL([Items].[Items])} ON 1 FROM [Stock]")),
        (
            "a filter on a value over 200,000 members",
            concat!("SELECT {[Kind].[Kind].[Amount]} ON 0, {HEAD(FILTER({", name_prefix!(), "SUBSETALL([Items].[Items])}, [Kind].[Kind].[Amount] > 100000), 100)} ON 1 FROM [Stock]"),
        ),
        (
            "the 50 largest of 200,000 members",
            concat!("SELECT {[Kind].[Kind].[Amount]} ON 0, {TOPCOUNT({", name_prefix!(), "SUBSETALL([Items].[Items])}, 50, [Kind].[Kind].[Amount])} ON 1 FROM [Stock]"),
        ),
        (
            "1,000 cells, each a sum over a set of 50 written out in a calculated member",
            concat!("WITH MEMBER [Kind].[Kind].[Fifty] AS SUM({HEAD({", name_prefix!(), "FILTERBYPATTERN({", name_prefix!(), "SUBSETALL([Items].[Items])}, \"item7*\")}, 50)}, [Kind].[Kind].[Amount]) SELECT {[Kind].[Kind].[Fifty]} ON 0, {HEAD({", name_prefix!(), "SUBSETALL([Items].[Items])}, 1000)} ON 1 FROM [Stock]"),
        ),
        (
            "20,000 cells of a calculated member of two measures",
            concat!("WITH MEMBER [Kind].[Kind].[Both] AS [Kind].[Kind].[Amount] * 2 + [Kind].[Kind].[Other] SELECT {[Kind].[Kind].[Both]} ON 0, {HEAD({", name_prefix!(), "SUBSETALL([Items].[Items])}, 20000)} ON 1 FROM [Stock]"),
        ),
    ] {
        let q = mdx::parse_query(q).expect("query");
        let took = best(3, || {
            let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).expect("mdx");
            std::hint::black_box(r.cells.len());
        });
        report(what, took);
    }
}

/// Large cellsets and long lists through REST.
fn rest(dir: &std::path::Path) {
    let mut config = Config::default();
    let mut db = saltydb_server::config::DatabaseConfig::in_dir("db", dir.join("rest"));
    db.storage.sync_mode = SyncMode::Never;
    config.databases = vec![db];
    let registry = std::sync::Arc::new(saltydb_server::Registry::open(&config).expect("registry"));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("port");
    let port = listener.local_addr().expect("address").port();
    listener.set_nonblocking(true).expect("listener");
    let app = saltydb_server::router(registry.clone());
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime").block_on(async move {
            axum::serve(tokio::net::TcpListener::from_std(listener).expect("listener"), app).await.expect("server");
        });
    });
    let base = format!("http://127.0.0.1:{port}/api/v1");
    let db = registry.get("db").expect("database").clone();
    let (rows, cols) = (sized(2000, 100), sized(500, 50));
    let mut ops = Vec::new();
    for (d, n) in [("R", rows), ("C", cols)] {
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
    ops.push(Op::CreateCube { name: "Wide".into(), dimensions: vec!["R".into(), "C".into()] });
    db.execute(ops).expect("model");
    let cells: Vec<CellWrite> = {
        let model = db.model();
        let cube = model.cube("Wide").expect("cube");
        let at = |r: usize, c: usize| {
            model.resolve(cube, &[format!("R{r}").as_str().into(), format!("C{c}").as_str().into()]).expect("cell")
        };
        let (r, c): (Vec<u32>, Vec<u32>) =
            ((0..rows).map(|i| at(i, 0)[0]).collect(), (0..cols).map(|i| at(0, i)[1]).collect());
        (0..rows * cols)
            .map(|i| CellWrite {
                coords: vec![r[i / cols], c[i % cols]],
                value: CellValue::Number(i as f64 * 0.25 + 1.0),
            })
            .collect()
    };
    for chunk in cells.chunks(200_000) {
        db.execute(vec![Op::WriteCells { cube: "Wide".into(), cells: chunk.to_vec() }]).expect("cells");
    }
    let read = |r: ureq::http::Response<ureq::Body>| {
        let mut sink = std::io::sink();
        std::io::copy(&mut r.into_body().into_reader(), &mut sink).expect("body")
    };
    let all = "SELECT {[C].[C].Members} ON 0, {[R].[R].Members} ON 1 FROM [Wide]";
    for (what, query) in [
        ("a million cells through REST: values", "?$expand=Cells($select=Ordinal,Value)"),
        (
            "a million cells through REST: values and formatted values",
            "?$expand=Cells($select=Ordinal,Value,FormattedValue)",
        ),
        (
            "a million cells through REST: values and axes",
            "?$expand=Axes($expand=Tuples($expand=Members($select=Name))),Cells($select=Ordinal,Value)",
        ),
    ] {
        let took = best(3, || {
            let r = ureq::post(&format!("{base}/ExecuteMDX{query}"))
                .header("Content-Type", "application/json")
                .send(&serde_json::json!({ "MDX": all }).to_string())
                .expect("cellset");
            std::hint::black_box(read(r));
        });
        report(what, took);
    }
    let took = best(3, || {
        let r = ureq::get(&format!("{base}/Dimensions('R')/Hierarchies('R')/Elements?$select=Name"))
            .call()
            .expect("elements");
        std::hint::black_box(read(r));
    });
    report("2,000 element names through REST", took);
    let one = "Dimensions('R')/Hierarchies('R')/Elements('R7')";
    let update = serde_json::json!({ "Cells": [{ "Tuple@odata.bind": [one, "Dimensions('C')/Hierarchies('C')/Elements('C9')"] }], "Value": 5 }).to_string();
    let took = best(1, || {
        for _ in 0..sized(2000, 20) {
            let r = ureq::post(&format!("{base}/Cubes('Wide')/{SCHEMA_ALIAS}.Update"))
                .header("Content-Type", "application/json")
                .send(&update)
                .expect("write");
            std::hint::black_box(read(r));
        }
    });
    report("2,000 single-cell writes through REST", took);
}

fn main() {
    let mut wanted: Vec<String> = std::env::args().skip(1).collect();
    if let Some(at) = wanted.iter().position(|w| w == "--quick") {
        wanted.remove(at);
        QUICK.store(true, std::sync::atomic::Ordering::Relaxed);
        println!("quick: every workload at a hundredth of its size (the sizes named and the timings do not hold)");
    }
    let dir = tempfile::tempdir().expect("a folder for the data");
    let workloads: [(&str, fn(&std::path::Path)); 4] =
        [("grids", grids), ("processes", processes), ("sets", sets), ("rest", rest)];
    let started = Instant::now();
    for (name, run) in workloads {
        if wanted.is_empty() || wanted.iter().any(|w| w == name) {
            println!("{name}");
            run(dir.path());
        }
    }
    println!("all of it: {:.1} s", started.elapsed().as_secs_f64());
}
