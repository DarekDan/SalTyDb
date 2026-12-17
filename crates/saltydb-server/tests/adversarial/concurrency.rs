//! Work that competes: model changes against cell writes, queries,
//! processes, checkpoints, sandboxes and locks, repeated for as many
//! interleavings as the time budget allows. Nothing hangs (every test is
//! bounded), no connection breaks, and what was acknowledged is there.

use saltydb_core::name_prefix;
use saltydb_server::sandbox_header;
use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use saltydb_server::compat::SCHEMA_ALIAS;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::*;

fn srv() -> Arc<Server> {
    Arc::new(small_server())
}

/// Runs `workers` (each given its index and the stop flag) for `ms`, all
/// bounded together by `secs`: what each returned.
fn race<T: Send + 'static>(
    s: &Arc<Server>,
    secs: u64,
    ms: u64,
    workers: Vec<Box<dyn FnOnce(&Server, &AtomicBool) -> T + Send>>,
) -> Vec<T> {
    let s2 = s.clone();
    within_on(secs, "a race", Some(s), move || {
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            let hs: Vec<_> = workers
                .into_iter()
                .map(|w| {
                    let (s, stop) = (&*s2, &stop);
                    sc.spawn(move || w(s, stop))
                })
                .collect();
            std::thread::sleep(Duration::from_millis(ms));
            stop.store(true, Ordering::Relaxed);
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        })
    })
}

type Work<T> = Box<dyn FnOnce(&Server, &AtomicBool) -> T + Send>;

/// A worker that sets leaf cells to an increasing count: the last value
/// acknowledged.
fn setter(leaf: &'static str, m: &'static str) -> Work<u64> {
    Box::new(move |s: &Server, stop: &AtomicBool| {
        let mut n = 0;
        while !stop.load(Ordering::Relaxed) {
            let a = s.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), update(leaf, m, (n + 1) as f64));
            assert!(a.status == 204, "{} {}", a.status, a.text);
            n += 1;
        }
        n
    })
}

fn none(f: impl FnOnce(&Server, &AtomicBool) + Send + 'static) -> Work<u64> {
    Box::new(move |s, stop| {
        f(s, stop);
        0
    })
}

#[test]
fn element_churn_against_cell_writes() {
    let s = srv();
    let got = race(
        &s,
        60,
        2000,
        vec![
            setter("a", "v"),
            setter("b", "v"),
            none(|s, stop| {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    s.ok(
                        "POST",
                        "Dimensions('A')/Hierarchies('A')/Elements",
                        json!({ "Name": format!("n{i}"), "Type": "Numeric" }),
                    );
                    s.ok(
                        "POST",
                        "Dimensions('A')/Hierarchies('A')/Edges",
                        json!({ "ParentName": "Tot", "ComponentName": format!("n{i}"), "Weight": 1 }),
                    );
                    if i > 2 {
                        s.ok(
                            "DELETE",
                            &format!("Dimensions('A')/Hierarchies('A')/Elements('n{}')", i - 2),
                            Value::Null,
                        );
                    }
                    i += 1;
                }
            }),
        ],
    );
    assert_eq!(num(&s, "a", "v"), got[0] as f64);
    assert_eq!(num(&s, "b", "v"), got[1] as f64);
    assert_eq!(num(&s, "Tot", "v"), (got[0] + got[1]) as f64);
}

#[test]
fn dimension_rebuilt_whole_against_reads_and_writes() {
    let s = srv();
    put(&s, "c", "v", 100);
    let errors = Arc::new(AtomicU64::new(0));
    let e2 = errors.clone();
    let got = race(
        &s,
        60,
        2000,
        vec![
            setter("a", "v"),
            none(move |s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let a = s.post(
                        "ExecuteMDX?$expand=Cells($select=Value)",
                        json!({ "MDX": "SELECT {[A].[A].[Tot], [A].[A].[c]} ON 0 FROM [C] WHERE ([M].[M].[v])" }),
                    );
                    if a.status != 201 {
                        e2.fetch_add(1, Ordering::Relaxed);
                        eprintln!("{} {}", a.status, a.text);
                    }
                }
            }),
            none(|s, stop| {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    // The whole hierarchy sent again, an extra leaf each time.
                    let extra = format!("x{i}");
                    let h =
                        hierarchy("A", &format!("Tot:C a b c {extra}"), &format!("Tot>a Tot>b Tot>c*-1 Tot>{extra}"));
                    s.ok("PATCH", "Dimensions('A')/Hierarchies('A')", h);
                    i += 1;
                }
            }),
        ],
    );
    assert_eq!(errors.load(Ordering::Relaxed), 0, "reads failed during rebuilds");
    assert_eq!(num(&s, "c", "v"), 100.0, "a rebuild lost a cell");
    assert_eq!(num(&s, "a", "v"), got[0] as f64);
}

#[test]
fn the_same_dimension_made_by_eight_clients_at_once() {
    for round in 0..10 {
        let s = srv();
        let s2 = s.clone();
        let created = within_on(60, "creates", Some(&s), move || {
            std::thread::scope(|sc| {
                let hs: Vec<_> = (0..8)
                    .map(|i| {
                        let s = &s2;
                        sc.spawn(move || s.post("Dimensions", dimension("Same", &format!("e{i}"), "")).status)
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
            })
        });
        assert_eq!(created.iter().filter(|c| **c == 201).count(), 1, "round {round}: {created:?}");
        assert!(created.iter().all(|c| *c == 201 || (400..500).contains(c)), "{created:?}");
        let els = names(&s.get("Dimensions('Same')/Hierarchies('Same')/Elements?$select=Name").body);
        assert_eq!(els.len(), 1, "two creates mixed: {els:?}");
    }
}

#[test]
fn the_same_element_added_by_eight_clients_at_once() {
    for _ in 0..10 {
        let s = srv();
        let s2 = s.clone();
        let created = within_on(60, "adds", Some(&s), move || {
            std::thread::scope(|sc| {
                let hs: Vec<_> = (0..8)
                    .map(|_| {
                        let s = &s2;
                        sc.spawn(move || {
                            s.post(
                                "Dimensions('A')/Hierarchies('A')/Elements",
                                json!({ "Name": "same", "Type": "Numeric" }),
                            )
                            .status
                        })
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
            })
        });
        assert_eq!(created.iter().filter(|c| **c == 201).count(), 1, "{created:?}");
    }
}

#[test]
fn the_same_cube_made_and_deleted_by_many_clients() {
    let s = srv();
    let got = race(
        &s,
        60,
        2000,
        (0..6)
            .map(|i| {
                none(move |s, stop| {
                    while !stop.load(Ordering::Relaxed) {
                        let a = if i % 2 == 0 {
                            s.post("Cubes", cube("Flip", &["A", "M"]))
                        } else {
                            s.delete("Cubes('Flip')")
                        };
                        assert!(a.status < 500 && a.status != 0, "{} {}", a.status, a.text);
                        let w = s.post(concat!("Cubes('Flip')/", schema_alias!(), ".Update"), update("a", "v", 1));
                        assert!(w.status < 500 && w.status != 0, "{} {}", w.status, w.text);
                    }
                })
            })
            .collect(),
    );
    let _ = got;
    alive(&s);
}

#[test]
fn writes_to_a_cube_being_deleted() {
    let s = srv();
    race(
        &s,
        60,
        1500,
        vec![
            none(|s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let a = s.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), update("a", "v", 1));
                    assert!(a.status == 204 || a.status == 404, "{} {}", a.status, a.text);
                }
            }),
            none(|s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let _ = s.delete("Cubes('C')");
                    s.ok("POST", "Cubes", cube("C", &["A", "M"]));
                }
            }),
        ],
    );
    alive(&s);
}

#[test]
fn queries_against_hierarchy_moves_keep_the_grand_total() {
    let s = serve();
    s.ok("POST", "Dimensions", dimension("A", "Top:C G1:C G2:C a b c d", "Top>G1 Top>G2 G1>a G1>b G2>c G2>d"));
    s.ok("POST", "Dimensions", dimension("M", "v", ""));
    s.ok("POST", "Cubes", cube("C", &["A", "M"]));
    for (e, v) in [("a", 1), ("b", 2), ("c", 4), ("d", 8)] {
        s.ok("POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), update(e, "v", v));
    }
    let s = Arc::new(s);
    let bad = Arc::new(Mutex::new(Vec::new()));
    let b2 = bad.clone();
    race(
        &s,
        60,
        2000,
        vec![
            none(move |s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let a = s.post(
                        "ExecuteMDX?$expand=Cells($select=Value)",
                        json!({ "MDX": "SELECT {[A].[A].[Top]} ON 0 FROM [C] WHERE ([M].[M].[v])" }),
                    );
                    if a.body["Cells"][0]["Value"] != json!(15) {
                        b2.lock().unwrap().push(format!("{} {}", a.status, a.text));
                    }
                }
            }),
            none(|s, stop| {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    // Moves b between G1 and G2 in one change of the hierarchy.
                    let (g, other) = if i % 2 == 0 { ("G2", "G1") } else { ("G1", "G2") };
                    let edges = format!("Top>G1 Top>G2 G1>a G2>c G2>d {g}>b");
                    let _ = other;
                    s.ok(
                        "PATCH",
                        "Dimensions('A')/Hierarchies('A')",
                        hierarchy("A", "Top:C G1:C G2:C a b c d", &edges),
                    );
                    i += 1;
                }
            }),
        ],
    );
    let bad = bad.lock().unwrap();
    assert!(bad.is_empty(), "{} reads saw another total: {:?}", bad.len(), &bad[..bad.len().min(3)]);
}

use std::sync::Mutex;

#[test]
fn lock_and_unlock_against_writers() {
    let s = srv();
    let got = race(
        &s,
        60,
        1500,
        vec![
            Box::new(|s: &Server, stop: &AtomicBool| {
                let mut ok = 0;
                let mut n = 0;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    let a = s.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), update("a", "v", n as f64));
                    assert!(a.status != 0 && a.status < 500 || a.body["error"].is_object(), "{} {}", a.status, a.text);
                    if a.status == 204 {
                        ok = n;
                    }
                }
                ok
            }),
            none(|s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    s.ok("POST", concat!("Cubes('C')/", schema_alias!(), ".Lock"), json!({}));
                    s.ok("POST", concat!("Cubes('C')/", schema_alias!(), ".Unlock"), json!({}));
                }
            }),
        ],
    );
    let _ = s.post(concat!("Cubes('C')/", schema_alias!(), ".Unlock"), json!({}));
    assert_eq!(num(&s, "a", "v"), got[0] as f64, "the last acknowledged write is not what is read");
    alive(&s);
}

#[test]
fn sandbox_publishes_against_base_writes() {
    let s = srv();
    s.ok("POST", "Sandboxes", json!({ "Name": "P", "IncludeInSandboxDimension": false }));
    let got = race(
        &s,
        60,
        2000,
        vec![
            setter("b", "v"),
            Box::new(|s: &Server, stop: &AtomicBool| {
                let mut n = 0;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    let a = s.send(
                        "POST",
                        concat!("Cubes('C')/", schema_alias!(), ".Update"),
                        &[(sandbox_header!(), "P")],
                        &update("a", "v", n as f64),
                    );
                    assert_eq!(a.status, 204, "{}", a.text);
                    let p = s.post(concat!("Sandboxes('P')/", schema_alias!(), ".Publish"), json!({}));
                    assert_eq!(p.status, 204, "{}", p.text);
                }
                n
            }),
        ],
    );
    assert_eq!(num(&s, "b", "v"), got[0] as f64, "a publish overwrote a base write of another cell");
    assert_eq!(num(&s, "a", "v"), got[1] as f64);
}

#[test]
fn two_sandboxes_publishing_the_same_cell() {
    let s = srv();
    for b in ["S1", "S2"] {
        s.ok("POST", "Sandboxes", json!({ "Name": b, "IncludeInSandboxDimension": false }));
    }
    race(
        &s,
        60,
        1500,
        ["S1", "S2"]
            .into_iter()
            .map(|b| {
                none(move |s, stop| {
                    let v = if b == "S1" { 1.0 } else { 2.0 };
                    while !stop.load(Ordering::Relaxed) {
                        let a = s.send(
                            "POST",
                            concat!("Cubes('C')/", schema_alias!(), ".Update"),
                            &[(sandbox_header!(), b)],
                            &update("a", "v", v),
                        );
                        assert_eq!(a.status, 204, "{}", a.text);
                        let p = s.post(&format!("Sandboxes('{b}')/{SCHEMA_ALIAS}.Publish"), json!({}));
                        assert!(
                            p.status == 204 || (400..500).contains(&p.status) || p.body["error"].is_object(),
                            "{} {}",
                            p.status,
                            p.text
                        );
                    }
                })
            })
            .collect(),
    );
    let v = num(&s, "a", "v");
    assert!(v == 1.0 || v == 2.0, "{v}");
}

#[test]
fn sandboxes_made_and_deleted_while_written() {
    let s = srv();
    race(
        &s,
        60,
        1500,
        vec![
            none(|s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let a = s.send(
                        "POST",
                        concat!("Cubes('C')/", schema_alias!(), ".Update"),
                        &[(sandbox_header!(), "Eph")],
                        &update("a", "v", 5),
                    );
                    assert!(a.status == 204 || (400..500).contains(&a.status), "{} {}", a.status, a.text);
                    let r = s.send(
                        "POST",
                        "ExecuteMDX?$expand=Cells($select=Value)",
                        &[(sandbox_header!(), "Eph")],
                        &json!({ "MDX": "SELECT {[A].[A].[Tot]} ON 0 FROM [C] WHERE ([M].[M].[v])" }),
                    );
                    assert!(r.status == 201 || (400..500).contains(&r.status), "{} {}", r.status, r.text);
                }
            }),
            none(|s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let _ = s.post("Sandboxes", json!({ "Name": "Eph", "IncludeInSandboxDimension": false }));
                    let _ = s.delete("Sandboxes('Eph')");
                }
            }),
        ],
    );
    assert_eq!(num(&s, "a", "v"), 0.0, "a sandbox write reached the base");
}

#[test]
fn checkpoints_against_writes_then_restart() {
    let s = srv();
    let db = s.registry.default_db().clone();
    let got = race(
        &s,
        60,
        2000,
        vec![
            setter("a", "v"),
            setter("b", "w"),
            none(move |_, stop| {
                while !stop.load(Ordering::Relaxed) {
                    db.checkpoint().unwrap();
                }
            }),
        ],
    );
    let s = Arc::try_unwrap(s).ok().expect("one owner").restart();
    assert_eq!(num(&s, "a", "v"), got[0] as f64);
    assert_eq!(num(&s, "b", "w"), got[1] as f64);
}

#[test]
fn two_checkpoints_at_once_repeatedly() {
    let s = srv();
    put(&s, "a", "v", 3);
    let db = s.registry.default_db().clone();
    let db2 = db.clone();
    race(
        &s,
        60,
        1500,
        vec![
            none(move |_, stop| {
                while !stop.load(Ordering::Relaxed) {
                    db.checkpoint().unwrap();
                }
            }),
            none(move |_, stop| {
                while !stop.load(Ordering::Relaxed) {
                    db2.checkpoint().unwrap();
                }
            }),
            setter("c", "w"),
        ],
    );
    let s = Arc::try_unwrap(s).ok().expect("one owner").restart();
    assert_eq!(num(&s, "a", "v"), 3.0);
}

#[test]
fn model_changes_by_processes_against_rest_writes() {
    let s = srv();
    process(&s, "Grow", "i = 0;\nWHILE(i < 20);\n DimensionElementInsert('A', '', 'p' | NumberToString(i), 'N');\n DimensionElementComponentAdd('A', 'Tot', 'p' | NumberToString(i), 1);\n CellPutN(1, 'C', 'p' | NumberToString(i), 'w');\n i = i + 1;\nEND;\n");
    process(&s, "Shrink", "i = 0;\nWHILE(i < 20);\n IF(DIMIX('A', 'p' | NumberToString(i)) > 0);\n  DimensionElementDelete('A', 'p' | NumberToString(i));\n ENDIF;\n i = i + 1;\nEND;\n");
    let got = race(
        &s,
        90,
        2000,
        vec![
            setter("a", "v"),
            none(|s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    for p in ["Grow", "Shrink"] {
                        let a = run(s, p);
                        assert!(a.status != 0, "{}", a.text);
                    }
                }
            }),
        ],
    );
    assert_eq!(num(&s, "a", "v"), got[0] as f64);
    alive(&s);
}

#[test]
fn cancelling_whatever_runs_under_load() {
    let s = srv();
    process(&s, "Busy", "i = 0;\nWHILE(i < 200000);\n i = i + 1;\nEND;\nCellIncrementN(1, 'C', 'c', 'v');\n");
    let done = Arc::new(AtomicU64::new(0));
    let d2 = done.clone();
    race(
        &s,
        90,
        2500,
        vec![
            none(move |s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let a = run(s, "Busy");
                    assert!(a.status != 0, "{}", a.text);
                    if run_status(&a) == "CompletedSuccessfully" {
                        d2.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }),
            none(|s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let list = s.get("Threads").body;
                    for t in list["value"].as_array().into_iter().flatten() {
                        if t["Function"].as_str().unwrap_or("").contains("Busy") {
                            let _ = s.post(&format!("Threads({})/{SCHEMA_ALIAS}.CancelOperation", t["ID"]), json!({}));
                        }
                    }
                    std::thread::sleep(Duration::from_millis(7));
                }
            }),
            setter("a", "w"),
        ],
    );
    assert_eq!(num(&s, "c", "v"), done.load(Ordering::Relaxed) as f64, "a cancelled run left its increment");
}

#[test]
fn readers_writers_processes_and_model_changes_all_at_once() {
    let s = srv();
    s.ok("PATCH", "Cubes('C')", json!({ "Rules": "['w'] = N: ['v'] * 3;\n" }));
    process(&s, "Bump", "CellIncrementN(1, 'C', 'c', 'v');\n");
    let bumps = Arc::new(AtomicU64::new(0));
    let b2 = bumps.clone();
    let bad = Arc::new(AtomicU64::new(0));
    let bad2 = bad.clone();
    let got = race(
        &s,
        120,
        3000,
        vec![
            setter("a", "v"),
            setter("b", "v"),
            none(move |s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let a = run(s, "Bump");
                    if run_status(&a) == "CompletedSuccessfully" {
                        b2.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }),
            none(move |s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let a = s.post(
                        "ExecuteMDX?$expand=Cells($select=Value)",
                        json!({ "MDX": "SELECT {[M].[M].[v], [M].[M].[w]} ON 0 FROM [C] WHERE ([A].[A].[Tot])" }),
                    );
                    // (An empty cell is null: 0.)
                    let n = |c: &Value| if c.is_null() { Some(0.0) } else { c.as_f64() };
                    let v = n(&a.body["Cells"][0]["Value"]);
                    let w = n(&a.body["Cells"][1]["Value"]);
                    if (a.status != 201 || v.zip(w).is_none_or(|(v, w)| (w - 3.0 * v).abs() > 1e-9))
                        && bad2.fetch_add(1, Ordering::Relaxed) < 3
                    {
                        eprintln!("inconsistent: {} {}", a.status, a.text);
                    }
                }
            }),
            none(|s, stop| {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    s.ok("POST", "Dimensions", dimension(&format!("Tmp{i}"), "x", ""));
                    s.ok("DELETE", &format!("Dimensions('Tmp{i}')"), Value::Null);
                    i += 1;
                }
            }),
            none(|s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let _ = s.get("Threads");
                    let _ = s.get("Server");
                    std::thread::sleep(Duration::from_millis(3));
                }
            }),
        ],
    );
    assert_eq!(bad.load(Ordering::Relaxed), 0, "inconsistent reads");
    let c = bumps.load(Ordering::Relaxed) as f64;
    assert_eq!(num(&s, "Tot", "v"), (got[0] + got[1]) as f64 - c);
    assert_eq!(num(&s, "c", "v"), c);
}

#[test]
fn many_writers_of_their_own_cells_each_keep_their_last_write() {
    let s = srv();
    let got = race(
        &s,
        60,
        2000,
        vec![
            setter("a", "v"),
            setter("b", "v"),
            setter("c", "v"),
            setter("a", "w"),
            setter("b", "w"),
            setter("c", "w"),
        ],
    );
    for (i, (e, m)) in [("a", "v"), ("b", "v"), ("c", "v"), ("a", "w"), ("b", "w"), ("c", "w")].iter().enumerate() {
        assert_eq!(num(&s, e, m), got[i] as f64, "{e} {m}");
    }
    assert_eq!(num(&s, "Tot", "w"), (got[3] + got[4]) as f64 - got[5] as f64);
}

#[test]
fn read_modify_write_processes_serialize() {
    let s = srv();
    process(&s, "RMW", "Synchronized('C');\nx = CellGetN('C', 'a', 'v');\ni = 0;\nWHILE(i < 2000);\n i = i + 1;\nEND;\nCellPutN(x + 1, 'C', 'a', 'v');\n");
    let done = Arc::new(AtomicU64::new(0));
    let d = done.clone();
    race(
        &s,
        90,
        2500,
        (0..6)
            .map(|_| {
                let d = d.clone();
                none(move |s, stop| {
                    while !stop.load(Ordering::Relaxed) {
                        if run_status(&run(s, "RMW")) == "CompletedSuccessfully" {
                            d.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                })
            })
            .collect(),
    );
    assert_eq!(num(&s, "a", "v"), done.load(Ordering::Relaxed) as f64, "a read-modify-write lost an update");
}

#[test]
fn attribute_updates_against_queries_by_alias() {
    let s = srv();
    s.ok("POST", "Dimensions('A')/Hierarchies('A')/ElementAttributes", json!({ "Name": "Nick", "Type": "Alias" }));
    put(&s, "a", "v", 6);
    let bad = Arc::new(AtomicU64::new(0));
    let b2 = bad.clone();
    race(
        &s,
        60,
        1500,
        vec![
            none(|s, stop| {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    s.ok(
                        "POST",
                        concat!("Cubes('}ElementAttributes_A')/", schema_alias!(), ".Update"),
                        json!({ "Cells": [{ "Tuple": ["a", "Nick"] }], "Value": format!("alias{}", i % 3) }),
                    );
                    i += 1;
                }
            }),
            none(move |s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let a = s.post(
                        "ExecuteMDX?$expand=Cells($select=Value)",
                        json!({ "MDX": "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])" }),
                    );
                    if a.body["Cells"][0]["Value"] != json!(6) {
                        b2.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }),
        ],
    );
    assert_eq!(bad.load(Ordering::Relaxed), 0);
}

#[test]
fn reservations_acquired_and_released_by_many_runs() {
    let s = srv();
    process(&s, "Reserve", "CubeDataReservationAcquire('C', '', 0, 'a|v');\nCellIncrementN(1, 'C', 'a', 'v');\nCubeDataReservationRelease('C', '', 0, 'a|v');\n");
    let ok = Arc::new(AtomicU64::new(0));
    let o = ok.clone();
    race(
        &s,
        90,
        2000,
        (0..4)
            .map(|_| {
                let o = o.clone();
                none(move |s, stop| {
                    while !stop.load(Ordering::Relaxed) {
                        let a = run(s, "Reserve");
                        assert!(a.status != 0, "{}", a.text);
                        if run_status(&a) == "CompletedSuccessfully" {
                            o.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                })
            })
            .collect(),
    );
    let v = num(&s, "a", "v");
    assert!(v <= ok.load(Ordering::Relaxed) as f64 && v >= 0.0, "{v}");
    alive(&s);
}

#[test]
fn batches_of_writes_against_batches_of_reads() {
    let s = srv();
    race(
        &s,
        60,
        1500,
        vec![
            none(|s, stop| {
                let mut n = 0;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    let parts: Vec<Value> = ["a", "b", "c"]
                        .iter()
                        .enumerate()
                        .map(|(i, e)| json!({ "id": i.to_string(), "method": "POST", "url": concat!("Cubes('C')/", schema_alias!(), ".Update"), "headers": { "Content-Type": "application/json" }, "body": update(e, "v", n) }))
                        .collect();
                    let a = s.post("$batch", json!({ "requests": parts }));
                    assert_eq!(a.status, 200, "{}", a.text);
                }
            }),
            none(|s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let parts: Vec<Value> = (0..5)
                        .map(|i| json!({ "id": i.to_string(), "method": "POST", "url": "ExecuteMDX?$expand=Cells($select=Value)", "headers": { "Content-Type": "application/json" }, "body": { "MDX": "SELECT {[A].[A].Members} ON 0 FROM [C] WHERE ([M].[M].[v])" } }))
                        .collect();
                    let a = s.post("$batch", json!({ "requests": parts }));
                    assert_eq!(a.status, 200, "{}", a.text);
                }
            }),
        ],
    );
    alive(&s);
}

#[test]
fn views_and_subsets_changed_while_executed() {
    let s = srv();
    s.ok(
        "POST",
        "Dimensions('A')/Hierarchies('A')/Subsets",
        json!({ "Name": "Sub", "Expression": "{[A].[A].[a], [A].[A].[b]}" }),
    );
    s.ok("POST", "Cubes('C')/Views", json!({ "@odata.type": concat!(type_namespace!(), ".MDXView"), "Name": "V", "MDX": "SELECT {[A].[A].[Tot]} ON 0 FROM [C] WHERE ([M].[M].[v])" }));
    race(
        &s,
        60,
        1500,
        vec![
            none(|s, stop| {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    let e = if i % 2 == 0 { "{[A].[A].[a]}" } else { "{[A].[A].[b], [A].[A].[c]}" };
                    s.ok("PATCH", "Dimensions('A')/Hierarchies('A')/Subsets('Sub')", json!({ "Expression": e }));
                    let m = if i % 2 == 0 {
                        "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])"
                    } else {
                        "SELECT {[A].[A].[Tot]} ON 0 FROM [C] WHERE ([M].[M].[v])"
                    };
                    s.ok(
                        "PATCH",
                        "Cubes('C')/Views('V')",
                        json!({ "@odata.type": concat!(type_namespace!(), ".MDXView"), "MDX": m }),
                    );
                    i += 1;
                }
            }),
            none(|s, stop| {
                while !stop.load(Ordering::Relaxed) {
                    let a = s.post(
                        concat!("Cubes('C')/Views('V')/", schema_alias!(), ".Execute?$expand=Cells($select=Value)"),
                        json!({}),
                    );
                    assert_eq!(a.status, 201, "{}", a.text);
                    let b = s.post(
                        "ExecuteMDXSetExpression?$expand=Tuples",
                        json!({ "MDX": concat!("{", name_prefix!(), "SUBSETTOSET([A].[A], \"Sub\")}") }),
                    );
                    assert!(b.status == 201 || (400..500).contains(&b.status), "{} {}", b.status, b.text);
                }
            }),
        ],
    );
    alive(&s);
}
