//! Many users at once: how reads and writes scale with the threads doing
//! them on a model of the shape planning models have, and what a reader
//! waits for while others write. A workload that scales clearly worse on
//! one database than the same work on a database per thread waits for
//! something the threads share.
//!
//! The model: a chain of rule cubes (rates and prices, looked up through
//! an attribute, feed Sales; Alloc shares a pool out by Sales totals;
//! Summary reads both), consolidations over two hierarchies of Region and
//! of Product, string rules, and users of different rights: element
//! security on Region (each territory's users see their own) and on
//! Product (some users not every family), cell security by version on
//! Sales and Summary, and a few administrators.
//!
//! Ignored (performance measurement):
//! `cargo test --release -p saltydb-core --test concurrency_perf -- --ignored --nocapture --test-threads=1`.
//! Sizes: `SALTYDB_CONC_SCALE` (leaves of Region and Product, x1 = 96 and
//! 240), `SALTYDB_CONC_USERS` (96), `SALTYDB_CONC_SECONDS` (each measured
//! point, 1.5), `SALTYDB_CONC_CONTROL_DBS` (the most databases of the
//! control, 64: more threads share them), `SALTYDB_CONC_WRITE_PAUSE_US`
//! (a writer's rest between writes of the mixed workload, 0),
//! `SALTYDB_CONC_SYNC` (`always`: each commit on disk before it returns;
//! by default the log is not synced).
//!
//! The thread counts double up to the machine's own threads (and those):
//! a machine of many cores shows what one of a few cannot.

use saltydb_core::name_prefix;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::sync::Arc;
use std::time::Instant;

use saltydb_core::mdx::{self, ast::Query, MdxOptions};
use saltydb_core::model::Model;
use saltydb_core::security::{ElementFilter, Principal};
use saltydb_core::{CellValue, CellWrite, Database, Op};
use saltydb_ti::{self as ti, Process};

#[path = "concurrency/model.rs"]
mod model;
use model::*;

/// Queries beside writers committing back to back: a query sees each
/// write whole (two cells written together always add up), a user sees
/// only the territories its rights give, and no write is lost.
#[test]
fn queries_beside_writers_see_whole_writes_and_their_own_rights() {
    let s = Sizes { per_territory: 3, per_family: 4, users: 16, seconds: 0.0 };
    let dir = tempfile::tempdir().unwrap();
    let db = build(dir.path(), &s);
    let people = users(&s);
    // Two writers, each of its own pair of cells (a, b: a + b = 1000).
    let pair =
        |w: usize| [0, 1].map(|j| [region(w, 0), product(2, j), "Budget".to_string(), month(0), "Units".to_string()]);
    let ids = |at: &[String; 5]| {
        let m = db.model();
        m.resolve(m.cube("Sales").unwrap(), &at.iter().map(|n| n.as_str().into()).collect::<Vec<_>>()).unwrap()
    };
    let write = |w: usize, n: f64| {
        let [a, b] = pair(w);
        let cells = vec![
            CellWrite { coords: ids(&a), value: CellValue::Number(n) },
            CellWrite { coords: ids(&b), value: CellValue::Number(1000.0 - n) },
        ];
        db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells }]).unwrap();
    };
    write(0, 500.0);
    write(1, 500.0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let last: Vec<f64> = std::thread::scope(|sc| {
        let writers: Vec<_> = (0..2)
            .map(|w| {
                let (write, stop) = (&write, &stop);
                sc.spawn(move || {
                    let mut n = 0.0;
                    for k in 0..4000 {
                        n = (k % 997 + 1) as f64;
                        write(w, n);
                    }
                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    n
                })
            })
            .collect();
        for r in 0..3 {
            let (db, people, stop, pair) = (&db, &people, &stop, &pair);
            sc.spawn(move || {
                let mut seen = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) || seen == 0 {
                    for w in 0..2 {
                        let [a, b] = pair(w);
                        let q = mdx::parse_query(&format!(
                            "SELECT {{[Product].[Product].[{}], [Product].[Product].[{}]}} ON 0 FROM [Sales] \
                             WHERE ([Region].[Region].[{}], [Version].[Version].[Budget], [Month].[Month].[M01], [SalesM].[SalesM].[Units])",
                            a[1], b[1], a[0]
                        ))
                        .unwrap();
                        let model = db.model();
                        let cells = mdx::execute(&model, &q, MdxOptions::default(), &saltydb_core::mdx::AllowAll).unwrap().cells;
                        let sum: f64 = (0..2).map(|i| cells.value(i).and_then(|v| v.as_number()).unwrap_or(0.0)).sum();
                        assert_eq!(sum, 1000.0, "a write seen in part");
                    }
                    // A user of territory t sees World and its own territory.
                    let u = &people[r * 5 % people.len()];
                    if !u.admin {
                        let q = mdx::parse_query(&query_texts(u).iter().find(|(k, _)| *k == "hot").unwrap().1).unwrap();
                        let model = db.model();
                        let p = Principal::new(u.name.clone(), u.groups.clone(), false);
                        let r = mdx::execute(&model, &q, MdxOptions::default(), &ElementFilter::new(&model, &p)).unwrap();
                        let rows: Vec<String> = r.axes[1].tuples.iter().map(|t| t[0].name.to_string()).collect();
                        assert_eq!(rows, ["World".to_string(), format!("T{}", u.territory)], "{}", u.name);
                    }
                    seen += 1;
                }
            });
        }
        writers.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let model = db.model();
    for (w, n) in last.into_iter().enumerate() {
        let [a, b] = pair(w);
        let c = model.cube("Sales").unwrap();
        assert_eq!(model.read_cell(c, &ids(&a)).unwrap(), CellValue::Number(n), "writer {w}'s last write");
        assert_eq!(model.read_cell(c, &ids(&b)).unwrap(), CellValue::Number(1000.0 - n));
    }
}

/// The queries a user runs, parsed.
fn queries(u: &User) -> Vec<(&'static str, Query)> {
    query_texts(u).into_iter().map(|(k, t)| (k, mdx::parse_query(&t).unwrap_or_else(|e| panic!("{k}: {e}")))).collect()
}

/// One query as the user (its rights worked out afresh, as for a request).
fn read(model: &Model, u: &User, q: &Query) -> usize {
    let p = Principal::new(u.name.clone(), u.groups.clone(), u.admin);
    let filter = ElementFilter::new(model, &p);
    mdx::execute(model, q, MdxOptions::default(), &filter).unwrap().cells.len()
}

/// The model built `count` times over, side by side (the control: the
/// same work with nothing shared between the databases).
fn databases(root: &std::path::Path, count: usize, s: &Sizes) -> Vec<Arc<Database>> {
    let built: Vec<Arc<Database>> = std::thread::scope(|sc| {
        let per = count.div_ceil(std::thread::available_parallelism().map_or(1, |n| n.get())).max(1);
        let handles: Vec<_> = (0..count)
            .collect::<Vec<_>>()
            .chunks(per)
            .map(|part| {
                let part = part.to_vec();
                sc.spawn(move || part.into_iter().map(|i| build(&root.join(format!("db{i}")), s)).collect::<Vec<_>>())
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    built
}

/// Each user's queries once (what is kept after it is what the measured
/// readers find, as on a server that has been up a while).
fn settle(db: &Database, users: &[User], queries: &[Vec<(&'static str, Query)>]) -> usize {
    let model = db.model();
    users.iter().zip(queries).map(|(u, qs)| qs.iter().map(|(_, q)| read(&model, u, q)).sum::<usize>()).sum()
}

/// Secured readers: every user's queries on one database, on threads
/// doubling up to the machine's, beside the same work by administrators
/// (no security) and the same work on a database per thread (nothing
/// shared). Readers that scale less on one database than on many wait for
/// something the database shares; secured readers that scale less than
/// administrators wait for something security shares.
#[test]
#[ignore = "performance measurement"]
fn secured_readers() {
    let s = sizes();
    let dir = tempfile::tempdir().unwrap();
    let counts = thread_counts();
    let most = *counts.last().unwrap();
    let control_dbs = most.min(env_or("SALTYDB_CONC_CONTROL_DBS", 64usize)).max(1);
    let t = Instant::now();
    let shared = build(&dir.path().join("shared"), &s);
    println!("model built in {:.1}s", t.elapsed().as_secs_f64());
    let all = users(&s);
    let admins: Vec<User> =
        all.iter().map(|u| User { admin: true, groups: vec!["ADMIN".into()], ..u.clone() }).collect();
    let qs: Vec<_> = all.iter().map(queries).collect();
    let cells = settle(&shared, &all, &qs);
    settle(&shared, &admins, &qs);
    println!("{} users, {cells} cells a round of their queries", all.len());
    let separate = databases(&dir.path().join("control"), control_dbs, &s);
    for db in &separate {
        settle(db, &all, &qs);
    }
    let workloads: [(&str, &[Arc<Database>], &[User]); 3] = [
        ("secured readers, one database", std::slice::from_ref(&shared), &all),
        ("administrators reading, one database", std::slice::from_ref(&shared), &admins),
        ("secured readers, a database per thread", &separate, &all),
    ];
    for (what, dbs, people) in workloads {
        let mut one = 0.0;
        for &threads in &counts {
            let (tally, took) = measure(
                threads,
                s.seconds,
                |t| t.reads,
                |i, until| {
                    let db = &dbs[i % dbs.len()];
                    let mine = played(i, threads, people.len());
                    let mut tally = Tally::default();
                    let mut k = 0usize;
                    while Instant::now() < until {
                        let u = mine[k % mine.len()];
                        let (_, q) = &qs[u][(k / mine.len()) % qs[u].len()];
                        let model = db.model();
                        tally.cells += read(&model, &people[u], q) as u64;
                        tally.reads += 1;
                        k += 1;
                    }
                    tally
                },
            );
            let rate = tally.reads as f64 / took;
            if threads == 1 {
                one = rate;
            }
            println!("{what}, {threads} threads: {rate:.0} reads/s ({:.1}x one)", rate / one);
        }
    }
}

/// The role of thread `i` of a mixed workload: most read; of every eight,
/// one writes cells, one plans in a sandbox, one runs a process.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Role {
    Reader,
    Writer,
    Sandbox,
    Process,
}

fn role(i: usize) -> Role {
    match i % 8 {
        3 => Role::Writer,
        6 => Role::Sandbox,
        7 => Role::Process,
        _ => Role::Reader,
    }
}

/// A writer's cells: its own slice (a leaf of its territory, its family,
/// its version), a batch over its territory, a cell every writer writes
/// (the hot slice), and the pool every allocation reads.
struct Writes {
    own: Vec<Vec<u32>>,
    batch: Vec<Vec<u32>>,
    hot: Vec<u32>,
    pool: Vec<u32>,
}

fn writes_of(model: &Model, s: &Sizes, u: &User) -> Writes {
    let ids = |cube: &str, at: &[String]| {
        let c = model.cube(cube).unwrap();
        model.resolve(c, &at.iter().map(|n| n.as_str().into()).collect::<Vec<_>>()).unwrap()
    };
    let named = slices(s, u);
    Writes {
        own: named.own.iter().map(|a| ids("Sales", a)).collect(),
        batch: named.batch.iter().map(|a| ids("Sales", a)).collect(),
        hot: ids("Sales", &named.hot),
        pool: ids("Pool", &named.pool),
    }
}

/// The process a user runs (see `process_prolog`).
fn process_of(s: &Sizes, u: &User) -> Process {
    let mut proc = Process::new(&format!("Plan{}", u.name));
    proc.prolog = process_prolog(s, u);
    proc
}

/// What every thread of a mixed workload shares.
struct Mix<'a> {
    s: &'a Sizes,
    people: &'a [User],
    qs: &'a [Vec<(&'static str, Query)>],
    /// The cube the writers write: `Sales` (what the readers read, through
    /// the chain), or `Scratch` (read by nobody: the readers' kept results
    /// stay, and what is left between them is what they share).
    target: &'a str,
    files: &'a std::path::Path,
}

/// A writer's rest between writes (`SALTYDB_CONC_WRITE_PAUSE_US`; none by
/// default, each writer then writing as fast as it can: thousands of
/// commits a second, which no reader keeps up with. 5000 has each write
/// some 200 times a second, as people entering figures do).
fn pause() {
    let us: u64 = env_or("SALTYDB_CONC_WRITE_PAUSE_US", 0u64);
    if us > 0 {
        std::thread::sleep(std::time::Duration::from_micros(us));
    }
}

/// One thread of a mixed workload, until `until`.
fn mixed_thread(db: &Database, mix: &Mix, i: usize, threads: usize, until: Instant) -> Tally {
    let (s, people, qs, dir) = (mix.s, mix.people, mix.qs, mix.files);
    let mine = played(i, threads, people.len());
    let me = &people[mine[0]];
    let mut tally = Tally::default();
    let mut k = 0usize;
    let scratch = mix.target == "Scratch";
    let role = match role(i) {
        // (Its process writes Sales.)
        Role::Process if scratch => Role::Writer,
        r => r,
    };
    match role {
        Role::Reader => {
            while Instant::now() < until {
                let u = mine[k % mine.len()];
                let (_, q) = &qs[u][(k / mine.len()) % qs[u].len()];
                let t = Instant::now();
                let model = db.model();
                tally.cells += read(&model, &people[u], q) as u64;
                tally.latencies.push(t.elapsed().as_micros().min(u32::MAX as u128) as u32);
                tally.reads += 1;
                k += 1;
            }
        }
        Role::Writer => {
            let w = writes_of(&db.model(), s, me);
            while Instant::now() < until {
                pause();
                let value = (k % 97 + 1) as f64;
                let cells: Vec<CellWrite> = match k % 5 {
                    0 | 1 => {
                        vec![CellWrite { coords: w.own[k % w.own.len()].clone(), value: CellValue::Number(value) }]
                    }
                    2 => w
                        .batch
                        .iter()
                        .map(|c| CellWrite { coords: c.clone(), value: CellValue::Number(value) })
                        .collect(),
                    3 => vec![CellWrite { coords: w.hot.clone(), value: CellValue::Number(value) }],
                    _ if scratch => vec![CellWrite { coords: w.hot.clone(), value: CellValue::Number(value + 1.0) }],
                    _ => {
                        db.execute(vec![Op::WriteCells {
                            cube: "Pool".into(),
                            cells: vec![CellWrite { coords: w.pool.clone(), value: CellValue::Number(1000.0 + value) }],
                        }])
                        .unwrap();
                        tally.writes += 1;
                        tally.cells += 1;
                        k += 1;
                        continue;
                    }
                };
                tally.cells += cells.len() as u64;
                db.execute(vec![Op::WriteCells { cube: mix.target.into(), cells }]).unwrap();
                tally.writes += 1;
                k += 1;
            }
        }
        Role::Sandbox => {
            let w = writes_of(&db.model(), s, me);
            let q = &qs[mine[0]][0].1;
            while Instant::now() < until {
                pause();
                db.execute(vec![Op::SandboxWrite {
                    owner: me.name.clone(),
                    name: "Plan".into(),
                    cube: "Sales".into(),
                    cells: vec![CellWrite {
                        coords: w.own[k % w.own.len()].clone(),
                        value: CellValue::Number((k % 89) as f64 + 1.0),
                    }],
                }])
                .unwrap();
                tally.writes += 1;
                let t = Instant::now();
                let model = db.model();
                let view = model.sandbox(&me.name, "Plan").unwrap().view(&model);
                tally.cells += read(&view, me, q) as u64;
                tally.latencies.push(t.elapsed().as_micros().min(u32::MAX as u128) as u32);
                tally.reads += 1;
                k += 1;
            }
        }
        Role::Process => {
            let proc = process_of(s, me);
            let env = ti::Env::new(dir.to_path_buf(), me.name.clone());
            while Instant::now() < until {
                pause();
                ti::execute_definition(db, &proc, &[], &env).unwrap();
                tally.writes += 1;
            }
        }
    }
    tally
}

/// Readers beside writers: most threads read as their users, and of every
/// eight one writes cells (single cells of its own slice, batches over its
/// territory, a cell every writer writes, the pool every allocation
/// reads), one plans in a sandbox of its own (writes there and reads
/// through it) and one runs a process (reads the chain, writes forecast
/// cells). On one database and on a database per thread; the readers'
/// query times while the others write (p50, p99, slowest).
#[test]
#[ignore = "performance measurement"]
fn readers_beside_writers() {
    let s = sizes();
    let dir = tempfile::tempdir().unwrap();
    let counts = thread_counts();
    let most = *counts.last().unwrap();
    let control_dbs = most.min(env_or("SALTYDB_CONC_CONTROL_DBS", 64usize)).max(1);
    let all = users(&s);
    let qs: Vec<_> = all.iter().map(queries).collect();
    let shared = build(&dir.path().join("shared"), &s);
    let separate = databases(&dir.path().join("control"), control_dbs, &s);
    for db in std::iter::once(&shared).chain(&separate) {
        let mut ops = Vec::new();
        for u in &all {
            ops.push(Op::CreateSandbox { owner: u.name.clone(), name: "Plan".into() });
        }
        db.execute(ops).unwrap();
        settle(db, &all, &qs);
    }
    let files = dir.path().join("files");
    std::fs::create_dir_all(&files).unwrap();
    // What a query costs that finds its kept results gone (a cell of its
    // user's slice and the pool written just before): the readers' times
    // below are against these.
    for (kind, at) in qs[0].iter().map(|(k, _)| *k).zip(0..) {
        let mut times: Vec<u32> = (0..9)
            .map(|n| {
                let u = &all[n * 7 % all.len()];
                let w = writes_of(&shared.model(), &s, u);
                shared
                    .execute(vec![
                        Op::WriteCells {
                            cube: "Sales".into(),
                            cells: vec![CellWrite {
                                coords: w.own[n % 12].clone(),
                                value: CellValue::Number(n as f64 + 7.0),
                            }],
                        },
                        Op::WriteCells {
                            cube: "Pool".into(),
                            cells: vec![CellWrite {
                                coords: w.pool.clone(),
                                value: CellValue::Number(n as f64 + 900.0),
                            }],
                        },
                    ])
                    .unwrap();
                let t = Instant::now();
                read(&shared.model(), u, &qs[n * 7 % all.len()][at].1);
                t.elapsed().as_micros() as u32
            })
            .collect();
        times.sort_unstable();
        println!("a {kind} query after a write of its slice: median {}, max {}", ms(times[4]), ms(times[8]));
    }
    let workloads = [
        ("mixed, one database", std::slice::from_ref(&shared), "Sales"),
        ("mixed, writers of a cube nobody reads, one database", std::slice::from_ref(&shared), "Scratch"),
        ("mixed, a database per thread", &separate[..], "Sales"),
    ];
    for (what, dbs, target) in workloads {
        // (What the workload before left to work out is not this one's.)
        for db in dbs {
            settle(db, &all, &qs);
        }
        let mix = Mix { s: &s, people: &all, qs: &qs, target, files: &files };
        let mut one = 0.0;
        for &threads in &counts {
            let (mut tally, took) = measure(
                threads,
                s.seconds,
                |t| t.reads,
                |i, until| mixed_thread(&dbs[i % dbs.len()], &mix, i, threads, until),
            );
            let reads = tally.reads as f64 / took;
            if threads == 1 {
                one = reads;
            }
            let roles: Vec<Role> = (0..threads).map(role).collect();
            let readers = roles.iter().filter(|r| **r == Role::Reader).count();
            println!(
                "{what}, {threads} threads ({readers} readers): {reads:.0} reads/s ({:.1}x one), {:.0} writes/s, {:.0} cells/s written or read; reader latency {}",
                reads / one,
                tally.writes as f64 / took,
                tally.cells as f64 / took,
                percentiles(&mut tally.latencies)
            );
        }
    }
}

/// Writers at once: every thread commits cells of its own slice of Sales
/// (single cells, then batches of a hundred-odd), on one database and on a
/// database per thread. Commits of one cube that scale less than commits
/// of separate databases wait for the cube's commit path.
#[test]
#[ignore = "performance measurement"]
fn writers_at_once() {
    let s = sizes();
    let dir = tempfile::tempdir().unwrap();
    let counts = thread_counts();
    let most = *counts.last().unwrap();
    let control_dbs = most.min(env_or("SALTYDB_CONC_CONTROL_DBS", 64usize)).max(1);
    let all = users(&s);
    let shared = build(&dir.path().join("shared"), &s);
    let separate = databases(&dir.path().join("control"), control_dbs, &s);
    // A cube of Sales' shape per thread, beside it.
    let dims: Vec<String> = ["Region", "Product", "Version", "Month", "SalesM"].map(String::from).to_vec();
    shared
        .execute((0..most).map(|i| Op::CreateCube { name: format!("W{i}"), dimensions: dims.clone() }).collect())
        .unwrap();
    for batch in [false, true] {
        let workloads = [
            ("one database", std::slice::from_ref(&shared), false),
            ("one database, a cube per thread", std::slice::from_ref(&shared), true),
            ("a database per thread", &separate[..], false),
        ];
        for (what, dbs, own_cube) in workloads {
            let mut one = 0.0;
            for &threads in &counts {
                let (tally, took) = measure(
                    threads,
                    s.seconds,
                    |t| t.cells,
                    |i, until| {
                        let db = &dbs[i % dbs.len()];
                        let cube = if own_cube { format!("W{i}") } else { "Sales".to_string() };
                        let w = writes_of(&db.model(), &s, &all[i % all.len()]);
                        let mut tally = Tally::default();
                        let mut k = 0usize;
                        while Instant::now() < until {
                            let value = CellValue::Number((k % 97 + 1) as f64);
                            let cells: Vec<CellWrite> = if batch {
                                w.batch.iter().map(|c| CellWrite { coords: c.clone(), value: value.clone() }).collect()
                            } else {
                                vec![CellWrite { coords: w.own[k % w.own.len()].clone(), value }]
                            };
                            tally.cells += cells.len() as u64;
                            db.execute(vec![Op::WriteCells { cube: cube.clone(), cells }]).unwrap();
                            tally.writes += 1;
                            k += 1;
                        }
                        tally
                    },
                );
                let rate = tally.cells as f64 / took;
                if threads == 1 {
                    one = rate;
                }
                let kind = if batch { "batches" } else { "single cells" };
                println!(
                    "writers of {kind}, {what}, {threads} threads: {:.0} commits/s, {rate:.0} cells/s ({:.1}x one)",
                    tally.writes as f64 / took,
                    rate / one
                );
            }
        }
    }
}

/// Totals brought up to date after writes, through large totals of other
/// cubes taken from what those keep (as they were and as they are), give
/// what the same totals worked out afresh give.
#[test]
fn totals_after_writes_match_totals_worked_out_afresh() {
    let s = Sizes { per_territory: 12, per_family: 40, users: 4, seconds: 0.0 };
    let dir = tempfile::tempdir().unwrap();
    let db = build(&dir.path().join("updated"), &s);
    let texts: Vec<String> = (0..3)
        .flat_map(|t| {
            [
                format!(
                    "SELECT {{[SumM].[SumM].[Margin], [SumM].[SumM].[Overhead]}} ON 0 FROM [Summary] \
                     WHERE ([Region].[Region].[T{t}], [Version].[Version].[Forecast], [Month].[Month].[Year])"
                ),
                format!(
                    "SELECT {{[AllocM].[AllocM].[Share], [AllocM].[AllocM].[Allocated]}} ON 0, \
                     {{[Region].[Region].[T{t}].Children}} ON 1 FROM [Alloc] \
                     WHERE ([Version].[Version].[Forecast], [Month].[Month].[M01])"
                ),
            ]
        })
        .collect();
    let values_of = |db: &Database, only: Option<usize>| -> Vec<Vec<f64>> {
        texts
            .iter()
            .enumerate()
            .filter(|(i, _)| only.is_none_or(|t| i / 2 == t))
            .map(|(_, t)| {
                let q = mdx::parse_query(t).unwrap();
                let r = mdx::execute(&db.model(), &q, MdxOptions::default(), &saltydb_core::mdx::AllowAll).unwrap();
                (0..r.cells.len()).map(|i| r.cells.value(i).and_then(|v| v.as_number()).unwrap_or(f64::NAN)).collect()
            })
            .collect()
    };
    // Sales cells, and a price (which the sales' revenue reads: a total of
    // the sales as it was is not then the one kept for the sales' version).
    let write = |db: &Database, n: usize| {
        let model = db.model();
        let (cube, at) = if n % 4 == 3 {
            ("Prices", vec![product(n % 12, 1), month(n % 2), "Price".to_string()])
        } else {
            (
                "Sales",
                vec![region(n % 3, n), product(n % 12, n), "Forecast".to_string(), month(n % 2), "Units".to_string()],
            )
        };
        let coords = model
            .resolve(model.cube(cube).unwrap(), &at.iter().map(|x| x.as_str().into()).collect::<Vec<_>>())
            .unwrap();
        drop(model);
        db.execute(vec![Op::WriteCells {
            cube: cube.into(),
            cells: vec![CellWrite { coords, value: CellValue::Number(3.0 + n as f64 * 11.0) }],
        }])
        .unwrap();
    };
    // Read after every write: each total brought up to date from the one
    // before (a mistake in one is carried into every later one). One
    // territory each time: the others fall a few writes behind, and find
    // the totals of the sales kept for later versions than theirs.
    values_of(&db, None);
    for n in 0..12 {
        write(&db, n);
        values_of(&db, Some(n * 2 % 3));
    }
    let updated = values_of(&db, None);
    // The same model and writes, read once at the end.
    let fresh = build(&dir.path().join("fresh"), &s);
    for n in 0..12 {
        write(&fresh, n);
    }
    let afresh = values_of(&fresh, None);
    for (a, b) in updated.iter().flatten().zip(afresh.iter().flatten()) {
        assert!((a - b).abs() <= 1e-9 * b.abs().max(1.0), "{a} brought up to date, {b} afresh");
    }
}

/// Queries reading two cubes beside writers of both, without the cubes'
/// commit locks when they can: a write of both is seen whole, and of two
/// writes one after the other the second is never seen without the first.
#[test]
fn queries_of_two_cubes_see_writes_whole_and_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = saltydb_core::DatabaseConfig::in_dir("Pair", dir.path());
    c.storage.sync_mode = saltydb_core::config::SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    flat(&mut ops, "K", &["k0".to_string(), "k1".to_string()]);
    flat(&mut ops, "M", &["x".to_string()]);
    for cube in ["A", "B", "S"] {
        ops.push(Op::CreateCube { name: cube.into(), dimensions: vec!["K".into(), "M".into()] });
    }
    db.execute(ops).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "S".into(),
        rules: Some("['x'] = N: DB('A', !K, 'x') + DB('B', !K, 'x');\n".into()),
    }])
    .unwrap();
    let at = |k: &str| {
        let m = db.model();
        m.resolve(m.cube("A").unwrap(), &[k.into(), "x".into()]).unwrap()
    };
    let cell = |cube: &str, k: &str, v: f64| Op::WriteCells {
        cube: cube.into(),
        cells: vec![CellWrite { coords: at(k), value: CellValue::Number(v) }],
    };
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|sc| {
        let (db, stop, cell) = (&db, &stop, &cell);
        sc.spawn(move || {
            for n in 1..3000 {
                let n = n as f64;
                // k0: both cubes in one write (a + b is always 0).
                db.execute(vec![cell("A", "k0", n), cell("B", "k0", -n)]).unwrap();
                // k1: A, then B in a write of its own (a + b is 0 or 1,
                // never -1: B's write without A's before it).
                db.execute(vec![cell("A", "k1", n)]).unwrap();
                db.execute(vec![cell("B", "k1", -n)]).unwrap();
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        for _ in 0..4 {
            sc.spawn(move || {
                let q =
                    mdx::parse_query("SELECT {[K].[K].[k0], [K].[K].[k1]} ON 0 FROM [S] WHERE ([M].[M].[x])").unwrap();
                let mut seen = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) || seen == 0 {
                    let r = mdx::execute(&db.model(), &q, MdxOptions::default(), &saltydb_core::mdx::AllowAll).unwrap();
                    let v = |i| r.cells.value(i).and_then(|v| v.as_number()).unwrap_or(0.0);
                    assert_eq!(v(0), 0.0, "a write of both cubes seen in part");
                    assert!(v(1) == 0.0 || v(1) == 1.0, "a write seen without the one before it: {}", v(1));
                    seen += 1;
                }
            });
        }
    });
}

/// A transaction that adds an element and writes its cell, beside queries
/// of every element: a query that finds the element finds its cell. (The
/// model is published before the cells are put in; a query that took its
/// snapshot between the two, without the cube's commit lock, would read the
/// new element empty.)
#[test]
fn an_element_added_with_its_cell_is_never_seen_without_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = saltydb_core::DatabaseConfig::in_dir("Grows", dir.path());
    c.storage.sync_mode = saltydb_core::config::SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    flat(&mut ops, "K", &["n0".to_string()]);
    flat(&mut ops, "M", &["x".to_string()]);
    ops.push(Op::CreateCube { name: "A".into(), dimensions: vec!["K".into(), "M".into()] });
    db.execute(ops).unwrap();
    let add = |n: usize| {
        let name = format!("n{n}");
        let mut tx = db.begin();
        if n > 0 {
            tx.execute(vec![Op::AddElement {
                dimension: "K".into(),
                hierarchy: String::new(),
                name: name.clone(),
                element_type: saltydb_core::ElementType::Numeric,
            }])
            .unwrap();
        }
        let m = tx.model();
        let coords = m.resolve(m.cube("A").unwrap(), &[name.as_str().into(), "x".into()]).unwrap();
        tx.write_one("A", coords, CellValue::Number(n as f64 + 1.0), false).unwrap();
        tx.commit().unwrap();
    };
    add(0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|sc| {
        let (db, stop, add) = (&db, &stop, &add);
        sc.spawn(move || {
            for n in 1..1500 {
                add(n);
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        for _ in 0..4 {
            sc.spawn(move || {
                let q = mdx::parse_query(concat!(
                    "SELECT {",
                    name_prefix!(),
                    "SUBSETALL([K].[K])} ON 0 FROM [A] WHERE ([M].[M].[x])"
                ))
                .unwrap();
                let mut seen = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) || seen == 0 {
                    let r = mdx::execute(&db.model(), &q, MdxOptions::default(), &saltydb_core::mdx::AllowAll).unwrap();
                    let elements = r.axes[0].tuples.len();
                    for i in 0..elements {
                        let v = r.cells.value(i).and_then(|v| v.as_number()).unwrap_or(0.0);
                        assert_eq!(v, i as f64 + 1.0, "element {i} of {elements} seen without its cell");
                    }
                    seen += 1;
                }
            });
        }
    });
}

/// The queries of one territory in the model of these tests: its margin
/// (totals read one by one through the chain) and its allocation (a slice).
fn chain_queries(t: usize, v: &str) -> Vec<Query> {
    [
        format!(
            "SELECT {{[SumM].[SumM].[Margin], [SumM].[SumM].[Overhead]}} ON 0 FROM [Summary] \
             WHERE ([Region].[Region].[T{t}], [Version].[Version].[{v}], [Month].[Month].[Year])"
        ),
        format!(
            "SELECT {{[AllocM].[AllocM].[Share], [AllocM].[AllocM].[Allocated]}} ON 0, \
             {{[Region].[Region].[T{t}].Children}} ON 1 FROM [Alloc] \
             WHERE ([Version].[Version].[{v}], [Month].[Month].[Year])"
        ),
    ]
    .iter()
    .map(|t| mdx::parse_query(t).unwrap())
    .collect()
}

fn numbers(r: &saltydb_core::mdx::CellsetResult) -> Vec<f64> {
    (0..r.cells.len()).map(|i| r.cells.value(i).and_then(|v| v.as_number()).unwrap_or(f64::NAN)).collect()
}

/// Units written to one region of a territory, in the forecast.
fn write_units(db: &Database, t: usize, n: usize) {
    let model = db.model();
    let at = [region(t, n % 12), product(n % 12, n % 20), "Forecast".to_string(), month(n % 12), "Units".to_string()];
    let coords =
        model.resolve(model.cube("Sales").unwrap(), &at.iter().map(|x| x.as_str().into()).collect::<Vec<_>>()).unwrap();
    drop(model);
    db.execute(vec![Op::WriteCells {
        cube: "Sales".into(),
        cells: vec![CellWrite { coords, value: CellValue::Number(5.0 + n as f64 * 7.0) }],
    }])
    .unwrap();
}

fn close(a: &[f64], b: &[f64]) {
    assert_eq!(a.len(), b.len());
    for (a, b) in a.iter().zip(b) {
        assert!((a - b).abs() <= 1e-9 * b.abs().max(1.0), "{a} here, {b} afresh");
    }
}

/// A territory's allocation after cells of another territory were written
/// is brought up to date from what is kept, as many territories as there
/// are readers: its slice is not summed again, and the totals its leaves
/// read (each region's sales, the world's) are not walked leaf by leaf,
/// as they are or as they were (stress finding C2: with more readers than
/// eight slices were kept for, 50 ms and more a read; each leaf walked a
/// region's few hundred rule leaves twice and the world's 23,000 once a
/// month).
#[test]
fn a_slice_is_brought_up_to_date_without_walking_what_its_leaves_read() {
    let s = Sizes { per_territory: 12, per_family: 20, users: 4, seconds: 0.0 };
    let dir = tempfile::tempdir().unwrap();
    let db = build(&dir.path().join("kept"), &s);
    let all = saltydb_core::mdx::AllowAll;
    let run = |db: &Database, q: &Query| numbers(&mdx::execute(&db.model(), q, MdxOptions::default(), &all).unwrap());
    // More slices read than were kept (eight a cube): every territory, in
    // two versions. The allocations alone: nothing reads the world's
    // total on its own, and it is kept by no one as a single total.
    let territories = TERRITORIES;
    let every = || {
        (0..territories).flat_map(|t| ["Forecast", "Budget"].into_iter().map(move |v| chain_queries(t, v).remove(1)))
    };
    for q in every() {
        run(&db, &q);
    }
    let fresh = build(&dir.path().join("fresh"), &s);
    for round in 0..4 {
        // (The same eight months each time: their world totals are summed
        // once, the first time, and kept from then on.)
        for m in 0..8 {
            write_units(&db, 1 + round % (territories - 1), 1 + m + round * 12);
            write_units(&fresh, 1 + round % (territories - 1), 1 + m + round * 12);
        }
        // Territory 0, written by none of these: its own totals are as
        // they were, the world's are not.
        saltydb_core::rules::stats::take();
        run(&db, &chain_queries(0, "Forecast")[1]);
        let st = saltydb_core::rules::stats::take();
        // (What is summed is the totals of the region written, read
        // together: its few hundred leaves, not the slice's or the world's.)
        if round == 0 {
            continue;
        }
        assert!(st.slices_updated >= 1, "round {round}");
        assert!(st.consolidated_cells < 2_000, "round {round}: {} leaves summed again", st.consolidated_cells);
        assert!(st.kernel_walked < 1_000, "round {round}: {} leaves walked for the totals read", st.kernel_walked);
    }
    for q in every() {
        close(&run(&db, &q), &run(&fresh, &q));
    }
}

/// A query that began before a write reads totals others have brought up
/// to date since: kept for a later version than its own. It works back
/// from them through the cells written between (they were summed from
/// their leaves again, 15 ms for a total of 23,000, every reader behind a
/// writer: stress finding C2), and gives what the cells held when it began.
#[test]
fn a_reader_behind_what_is_kept_works_back_from_it() {
    let s = Sizes { per_territory: 12, per_family: 20, users: 4, seconds: 0.0 };
    let dir = tempfile::tempdir().unwrap();
    let db = build(&dir.path().join("behind"), &s);
    let then = build(&dir.path().join("then"), &s);
    let all = saltydb_core::mdx::AllowAll;
    let run = |db: &Database, q: &Query| numbers(&mdx::execute(&db.model(), q, MdxOptions::default(), &all).unwrap());
    let queries = chain_queries(0, "Forecast");
    for q in &queries {
        run(&db, q);
    }
    // A write, the snapshots of queries that begin now, another write (of
    // the territory read and of another), and readers that bring what is
    // kept past the snapshots.
    write_units(&db, 0, 1);
    write_units(&then, 0, 1);
    let model = db.model();
    let taken: Vec<_> = queries.iter().map(|q| mdx::take_snapshot(&model, q).unwrap()).collect();
    write_units(&db, 0, 2);
    write_units(&db, 1, 3);
    for q in &queries {
        run(&db, q);
    }
    for (q, taken) in queries.iter().zip(taken) {
        saltydb_core::rules::stats::take();
        let r = mdx::execute_taken(&model, q, MdxOptions::default(), &all, None, None, Some(taken)).unwrap();
        let st = saltydb_core::rules::stats::take();
        assert_eq!((st.consolidations, st.slices_computed), (0, 0), "summed from its leaves again");
        assert!(st.values_updated + st.slices_updated >= 1);
        close(&numbers(&r), &run(&then, q));
    }
    // What is kept stayed where the later readers brought it.
    let now = build(&dir.path().join("now"), &s);
    for (t, n) in [(0, 1), (0, 2), (1, 3)] {
        write_units(&now, t, n);
    }
    for q in &queries {
        close(&run(&db, q), &run(&now, q));
    }
}

/// Writes, readers and snapshots in a random order: a query run at a
/// snapshot taken at any point, however far what is kept has been brought
/// past it or how many writes lie between, gives what a database holding
/// the writes up to that point gives when it works everything out afresh.
#[test]
fn readers_at_any_version_read_what_was_there() {
    let s = Sizes { per_territory: 12, per_family: 20, users: 4, seconds: 0.0 };
    let dir = tempfile::tempdir().unwrap();
    let all = saltydb_core::mdx::AllowAll;
    let run = |db: &Database, q: &Query| numbers(&mdx::execute(&db.model(), q, MdxOptions::default(), &all).unwrap());
    let write = |db: &Database, t: usize, n: usize, value: f64| {
        let model = db.model();
        let at =
            [region(t, n % 12), product(n % 12, n % 20), "Forecast".to_string(), month(n % 12), "Units".to_string()];
        let coords = model
            .resolve(model.cube("Sales").unwrap(), &at.iter().map(|x| x.as_str().into()).collect::<Vec<_>>())
            .unwrap();
        drop(model);
        db.execute(vec![Op::WriteCells {
            cube: "Sales".into(),
            cells: vec![CellWrite { coords, value: CellValue::Number(value) }],
        }])
        .unwrap();
    };
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    for round in 0..3 {
        let db = build(&dir.path().join(format!("live{round}")), &s);
        let mut history: Vec<(usize, usize, f64)> = Vec::new();
        // (The queries of a snapshot, what it took, the model it took it
        // of, and the writes made before it.)
        let mut snapshots = Vec::new();
        for step in 0..60 {
            match next(6) {
                0 => {
                    let queries = chain_queries(next(TERRITORIES), "Forecast");
                    let model = db.model();
                    let taken: Vec<_> = queries.iter().map(|q| mdx::take_snapshot(&model, q).unwrap()).collect();
                    snapshots.push((queries, taken, model, history.len()));
                }
                1 | 2 => {
                    for q in &chain_queries(next(TERRITORIES), "Forecast") {
                        run(&db, q);
                    }
                }
                _ => {
                    // (Now and then the value a cell had: a write that changes nothing.)
                    let (t, n) = (next(TERRITORIES), next(40));
                    let value = if next(5) == 0 { 0.0 } else { (1 + next(9)) as f64 * 3.5 + step as f64 };
                    write(&db, t, n, value);
                    history.push((t, n, value));
                }
            }
        }
        // The snapshots, the latest first and then the others: what is
        // kept is worked back, and back again from there.
        snapshots.reverse();
        if snapshots.len() > 2 {
            let at = next(snapshots.len());
            snapshots.swap(0, at);
        }
        for (i, (queries, taken, model, writes)) in snapshots.into_iter().enumerate() {
            let then = build(&dir.path().join(format!("then{round}_{i}")), &s);
            for (t, n, value) in &history[..writes] {
                write(&then, *t, *n, *value);
            }
            for (q, taken) in queries.iter().zip(taken) {
                let r = mdx::execute_taken(&model, q, MdxOptions::default(), &all, None, None, Some(taken)).unwrap();
                close(&numbers(&r), &run(&then, q));
            }
        }
        let now = build(&dir.path().join(format!("now{round}")), &s);
        for (t, n, value) in &history {
            write(&now, *t, *n, *value);
        }
        for t in 0..TERRITORIES {
            for q in &chain_queries(t, "Forecast") {
                close(&run(&db, q), &run(&now, q));
            }
        }
    }
}

/// Writers that each move units between two cells in one write, and
/// readers of the totals over them at the same time: a total is the same
/// whenever it is read, whether it is summed, taken from what is kept or
/// brought up to date from the cells written since. A reader never sees
/// one cell of a write without the other.
#[test]
fn a_total_over_cells_moved_together_never_changes() {
    let s = Sizes { per_territory: 12, per_family: 20, users: 4, seconds: 0.0 };
    let dir = tempfile::tempdir().unwrap();
    let db = build(&dir.path().join("moved"), &s);
    let all = saltydb_core::mdx::AllowAll;
    let total = |t: &str| {
        mdx::parse_query(&format!(
            "SELECT {{[SalesM].[SalesM].[Units]}} ON 0 FROM [Sales] WHERE ([Region].[Region].[{t}], \
             [Product].[Product].[AllProducts], [Version].[Version].[Forecast], [Month].[Month].[Year])"
        ))
        .unwrap()
    };
    let run = |q: &Query| numbers(&mdx::execute(&db.model(), q, MdxOptions::default(), &all).unwrap())[0];
    let world = total("World");
    let territories: Vec<Query> = (0..3).map(|t| total(&format!("T{t}"))).collect();
    let before: Vec<f64> = std::iter::once(&world).chain(&territories).map(run).collect();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let reads = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        // A writer a territory: two cells of one region and month, of two products.
        for t in 0..3usize {
            let (db, stop) = (&db, &stop);
            scope.spawn(move || {
                let model = db.model();
                let cell = |p: usize| {
                    let at = [region(t, 1), product(p, 3), "Forecast".to_string(), month(4), "Units".to_string()];
                    model
                        .resolve(
                            model.cube("Sales").unwrap(),
                            &at.iter().map(|x| x.as_str().into()).collect::<Vec<_>>(),
                        )
                        .unwrap()
                };
                let (a, b) = (cell(1), cell(2));
                let read = |c: &[saltydb_core::ElementId]| {
                    db.model().read_cell(db.model().cube("Sales").unwrap(), c).unwrap().as_number().unwrap_or(0.0)
                };
                let (mut x, mut y) = (read(&a), read(&b));
                let mut n = 0u32;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    // (Whole amounts: the sum of the two is exact.)
                    let moved = f64::from(1 + n % 7);
                    x += moved;
                    y -= moved;
                    n += 1;
                    db.execute(vec![Op::WriteCells {
                        cube: "Sales".into(),
                        cells: vec![
                            CellWrite { coords: a.clone(), value: CellValue::Number(x) },
                            CellWrite { coords: b.clone(), value: CellValue::Number(y) },
                        ],
                    }])
                    .unwrap();
                }
            });
        }
        for r in 0..4usize {
            let (world, territories, before, run, stop, reads) = (&world, &territories, &before, &run, &stop, &reads);
            scope.spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let i = (reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + r) % 4;
                    let got = if i == 0 { run(world) } else { run(&territories[i - 1]) };
                    assert!(
                        (got - before[i]).abs() <= 1e-6 * before[i].abs().max(1.0),
                        "total {i}: {got}, was {}",
                        before[i]
                    );
                }
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(1500));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    assert!(reads.load(std::sync::atomic::Ordering::Relaxed) > 100, "the readers read");
    let after: Vec<f64> = std::iter::once(&world).chain(&territories).map(run).collect();
    close(&after, &before);
}

/// A publish of a sandbox of 200,000 cells beside a writer of another cube
/// (cube Big of 500 by 400 cells, a rule over all of it whose condition
/// reads cube Flags, holding none): how long the publish takes alone and
/// beside the writer, and the longest the other writer's write of one cell
/// waits meanwhile. Medians of five rounds.
#[test]
#[ignore = "performance measurement"]
fn a_publish_beside_a_writer_of_another_cube() {
    let element = |d: &str, n: String| Op::AddElement {
        dimension: d.into(),
        hierarchy: String::new(),
        name: n,
        element_type: saltydb_core::ElementType::Numeric,
    };
    let (mut alone, mut totals, mut waits) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..5 {
        let dir = tempfile::tempdir().unwrap();
        let mut c = saltydb_core::DatabaseConfig::in_dir("Pub", dir.path());
        c.storage.sync_mode = saltydb_core::config::SyncMode::Never;
        let db = Arc::new(Database::open(c).unwrap());
        let mut ops = Vec::new();
        for (d, n) in [("X", 500), ("Y", 400), ("F", 1)] {
            ops.push(Op::CreateDimension { name: d.into() });
            ops.extend((0..n).map(|i| element(d, format!("{d}{i}"))));
        }
        for (cube, dims) in [("Big", ["X", "Y"]), ("Flags", ["Y", "F"]), ("Side", ["Y", "F"])] {
            ops.push(Op::CreateCube { name: cube.into(), dimensions: dims.map(String::from).to_vec() });
        }
        ops.push(Op::CreateSandbox { owner: "ann".into(), name: "S".into() });
        db.execute(ops).unwrap();
        let rules = "[] = N: IF(DB('Flags', !Y, 'F0') > 0, 1, STET);";
        db.execute(vec![Op::SetRules { cube: "Big".into(), rules: Some(rules.into()) }]).unwrap();
        let model = db.model();
        let big = model.cube("Big").unwrap();
        let first = model.resolve(big, &["X0".into(), "Y0".into()]).unwrap();
        let cells: Vec<CellWrite> = (0..500u32)
            .flat_map(|x| (0..400u32).map(move |y| (x, y)))
            .map(|(x, y)| CellWrite { coords: vec![first[0] + x, first[1] + y], value: CellValue::Number(1.0) })
            .collect();
        drop(model);
        let fill = |v: f64| {
            let cells = cells.iter().map(|c| CellWrite { coords: c.coords.clone(), value: CellValue::Number(v) });
            let cells = cells.collect();
            db.execute(vec![Op::SandboxWrite { owner: "ann".into(), name: "S".into(), cube: "Big".into(), cells }])
                .unwrap();
        };
        let publish = || {
            let began = Instant::now();
            db.execute(vec![Op::PublishSandbox { owner: "ann".into(), name: "S".into(), at_revision: None }]).unwrap();
            began.elapsed()
        };
        fill(1.0);
        alone.push(publish().as_secs_f64() * 1000.0);
        fill(2.0);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (total, wait) = std::thread::scope(|s| {
            let writer = s.spawn(|| {
                let mut longest = std::time::Duration::ZERO;
                let mut i = 0u32;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let began = Instant::now();
                    db.write_cell("Side", &[format!("Y{}", i % 400).as_str().into(), "F0".into()], f64::from(i))
                        .unwrap();
                    longest = longest.max(began.elapsed());
                    i += 1;
                }
                longest
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            let total = publish();
            std::thread::sleep(std::time::Duration::from_millis(20));
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            (total, writer.join().unwrap())
        });
        assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 0);
        totals.push(total.as_secs_f64() * 1000.0);
        waits.push(wait.as_secs_f64() * 1000.0);
    }
    let median = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    println!(
        "publish of 200,000 cells: {:.0} ms alone (rounds {alone:.0?}), {:.0} ms beside the writer (rounds {totals:.0?}); \
         the other writer's longest wait {:.1} ms (rounds {waits:.1?})",
        median(&mut alone.clone()),
        median(&mut totals.clone()),
        median(&mut waits.clone())
    );
}
