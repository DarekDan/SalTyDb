//! Readers never see half a transaction: writers move amounts between
//! leaves (one request, one process run, one publish, one spread) so a
//! total stays the same, and readers that read the total and the leaves
//! must always find the invariant.

use saltydb_server::sandbox_header;
use saltydb_server::schema_alias;

use saltydb_core::compat::NAME_PREFIX;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use crate::*;

const LEAVES: usize = 10;
const TOTAL: f64 = 1000.0;

/// Cube Iso of L (All over l0..l9) and M (v, w), each l holding 100 of v
/// and of w.
fn iso() -> Arc<Server> {
    let s = serve();
    let leaves: Vec<String> = (0..LEAVES).map(|i| format!("l{i}")).collect();
    let edges: Vec<String> = leaves.iter().map(|l| format!("All>{l}")).collect();
    s.ok("POST", "Dimensions", dimension("L", &format!("All:C {}", leaves.join(" ")), &edges.join(" ")));
    s.ok("POST", "Dimensions", dimension("M", "v w", ""));
    s.ok("POST", "Cubes", cube("Iso", &["L", "M"]));
    let mut updates = Vec::new();
    for l in &leaves {
        for m in ["v", "w"] {
            updates.push(json!({ "Tuple@odata.bind": bind(&[("L", l), ("M", m)]), "Value": TOTAL / LEAVES as f64 }));
        }
    }
    s.ok("POST", concat!("Cubes('Iso')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    Arc::new(s)
}

/// A reader of All and every leaf of `m` in one query (under `headers`):
/// the violations it saw.
fn reader(s: &Server, stop: &AtomicBool, m: &str, headers: &[(&str, &str)]) -> Vec<String> {
    let q = format!("SELECT {{[L].[L].[All], {NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([L].[L])}}, 0)}} ON 0 FROM [Iso] WHERE ([M].[M].[{m}])");
    let mut bad = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let a = s.send("POST", "ExecuteMDX?$expand=Cells($select=Value)", headers, &json!({ "MDX": q }));
        if a.status != 201 {
            bad.push(format!("{} {}", a.status, a.text));
            continue;
        }
        let vals: Vec<f64> =
            a.body["Cells"].as_array().unwrap().iter().map(|c| c["Value"].as_f64().unwrap_or(0.0)).collect();
        let sum: f64 = vals[1..].iter().sum();
        if (vals[0] - TOTAL).abs() > 1e-6 || (sum - TOTAL).abs() > 1e-6 {
            bad.push(format!("total {} leaves {sum}", vals[0]));
        }
    }
    bad
}

/// Runs a writer and readers for `ms`: the violations.
fn check(
    s: &Arc<Server>,
    ms: u64,
    m: &'static str,
    headers: &'static [(&'static str, &'static str)],
    writer: impl FnOnce(&Server, &AtomicBool) + Send + 'static,
) -> Vec<String> {
    let s2 = s.clone();
    within_on(120, "isolation", Some(s), move || {
        let stop = AtomicBool::new(false);
        let bad = Mutex::new(Vec::new());
        std::thread::scope(|sc| {
            let w = sc.spawn(|| writer(&s2, &stop));
            for _ in 0..3 {
                sc.spawn(|| {
                    let b = reader(&s2, &stop, m, headers);
                    bad.lock().unwrap().extend(b);
                });
            }
            std::thread::sleep(Duration::from_millis(ms));
            stop.store(true, Ordering::Relaxed);
            w.join().unwrap();
        });
        bad.into_inner().unwrap()
    })
}

#[track_caller]
fn none_seen(bad: Vec<String>) {
    assert!(bad.is_empty(), "{} half-seen transactions, e.g. {:?}", bad.len(), &bad[..bad.len().min(3)]);
}

/// Moves amounts between two leaves in single requests.
fn mover(s: &Server, stop: &AtomicBool, m: &str, headers: &[(&str, &str)]) {
    let mut vals = [TOTAL / LEAVES as f64; LEAVES];
    let mut rng = Rng(0xdead_beef);
    while !stop.load(Ordering::Relaxed) {
        let (i, j) = (rng.below(LEAVES), rng.below(LEAVES));
        if i == j {
            continue;
        }
        let x = rng.below(50) as f64;
        vals[i] -= x;
        vals[j] += x;
        let updates = json!({ "Updates": [
            { "Tuple@odata.bind": bind(&[("L", &format!("l{i}")), ("M", m)]), "Value": vals[i] },
            { "Tuple@odata.bind": bind(&[("L", &format!("l{j}")), ("M", m)]), "Value": vals[j] },
        ] });
        let a = s.send("POST", concat!("Cubes('Iso')/", schema_alias!(), ".UpdateCells"), headers, &updates);
        assert!(a.status < 300, "{}", a.text);
    }
}

#[test]
fn transfers_in_one_request_are_seen_whole() {
    let s = iso();
    none_seen(check(&s, 2500, "v", &[], |s, stop| mover(s, stop, "v", &[])));
}

#[test]
fn transfers_of_ten_cells_in_one_request_are_seen_whole() {
    let s = iso();
    none_seen(check(&s, 2000, "w", &[], |s, stop| {
        let mut rng = Rng(77);
        while !stop.load(Ordering::Relaxed) {
            // A new random split of the total over all ten leaves.
            let mut parts: Vec<f64> = (0..LEAVES).map(|_| rng.below(100) as f64 + 1.0).collect();
            let sum: f64 = parts.iter().sum();
            let mut acc = 0.0;
            for p in parts.iter_mut().take(LEAVES - 1) {
                *p = (*p * TOTAL / sum).floor();
                acc += *p;
            }
            parts[LEAVES - 1] = TOTAL - acc;
            let updates: Vec<Value> = parts
                .iter()
                .enumerate()
                .map(|(i, p)| json!({ "Tuple@odata.bind": bind(&[("L", &format!("l{i}")), ("M", "w")]), "Value": p }))
                .collect();
            let a = s.post(concat!("Cubes('Iso')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
            assert!(a.status < 300, "{}", a.text);
        }
    }));
}

#[test]
fn transfers_by_a_process_run_are_seen_whole() {
    let s = iso();
    process(
        &s,
        "Move",
        "i = 1;\nWHILE(i <= 20);\n f = 'l' | NumberToString(MOD(i, 10));\n t = 'l' | NumberToString(MOD(i * 3 + 1, 10));\n IF(f @<> t);\n  x = 7;\n  CellPutN(CellGetN('Iso', f, 'v') - x, 'Iso', f, 'v');\n  CellPutN(CellGetN('Iso', t, 'v') + x, 'Iso', t, 'v');\n ENDIF;\n i = i + 1;\nEND;\n",
    );
    none_seen(check(&s, 2500, "v", &[], |s, stop| {
        while !stop.load(Ordering::Relaxed) {
            let a = run(s, "Move");
            assert_eq!(run_status(&a), "CompletedSuccessfully", "{}", a.text);
        }
    }));
}

#[test]
fn transfers_by_concurrent_process_runs_are_seen_whole() {
    let s = iso();
    process(
        &s,
        "Shift",
        "Synchronized('Iso');\nCellPutN(CellGetN('Iso', 'l1', 'w') - 3, 'Iso', 'l1', 'w');\nCellPutN(CellGetN('Iso', 'l2', 'w') + 3, 'Iso', 'l2', 'w');\n",
    );
    process(
        &s,
        "Back",
        "Synchronized('Iso');\nCellPutN(CellGetN('Iso', 'l2', 'w') - 3, 'Iso', 'l2', 'w');\nCellPutN(CellGetN('Iso', 'l1', 'w') + 3, 'Iso', 'l1', 'w');\n",
    );
    none_seen(check(&s, 2500, "w", &[], |s, stop| {
        std::thread::scope(|sc| {
            for p in ["Shift", "Back", "Shift"] {
                sc.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let a = run(s, p);
                        assert!(a.status != 0, "{}", a.text);
                    }
                });
            }
        });
    }));
}

#[test]
fn a_sandbox_publish_is_seen_whole() {
    let s = iso();
    s.ok("POST", "Sandboxes", json!({ "Name": "Pub", "IncludeInSandboxDimension": false }));
    none_seen(check(&s, 2500, "v", &[], |s, stop| {
        let mut flip = false;
        while !stop.load(Ordering::Relaxed) {
            flip = !flip;
            let (x, y) = if flip { (50.0, 150.0) } else { (150.0, 50.0) };
            let updates = json!({ "Updates": [
                { "Tuple@odata.bind": bind(&[("L", "l3"), ("M", "v")]), "Value": x },
                { "Tuple@odata.bind": bind(&[("L", "l4"), ("M", "v")]), "Value": y },
            ] });
            let a = s.send(
                "POST",
                concat!("Cubes('Iso')/", schema_alias!(), ".UpdateCells"),
                &[(sandbox_header!(), "Pub")],
                &updates,
            );
            assert!(a.status < 300, "{}", a.text);
            let p = s.post(concat!("Sandboxes('Pub')/", schema_alias!(), ".Publish"), json!({}));
            assert_eq!(p.status, 204, "{}", p.text);
        }
    }));
}

#[test]
fn readers_inside_a_sandbox_see_base_transfers_whole() {
    let s = iso();
    s.ok("POST", "Sandboxes", json!({ "Name": "Look", "IncludeInSandboxDimension": false }));
    none_seen(check(&s, 2000, "v", &[(sandbox_header!(), "Look")], |s, stop| mover(s, stop, "v", &[])));
}

/// A sandbox that holds a write of its own reads the base under it: base
/// transfers landing during a query through it are seen whole too.
#[test]
fn readers_of_a_written_sandbox_see_base_transfers_whole() {
    let s = iso();
    s.ok("POST", "Sandboxes", json!({ "Name": "Own", "IncludeInSandboxDimension": false }));
    let a = s.send(
        "POST",
        concat!("Cubes('Iso')/", schema_alias!(), ".Update"),
        &[(sandbox_header!(), "Own")],
        &json!({ "Cells": [{ "Tuple": ["l0", "w"] }], "Value": 5 }),
    );
    assert_eq!(a.status, 204, "{}", a.text);
    none_seen(check(&s, 2500, "v", &[(sandbox_header!(), "Own")], |s, stop| mover(s, stop, "v", &[])));
}

#[test]
fn transfers_inside_a_sandbox_are_seen_whole_inside() {
    let s = iso();
    s.ok("POST", "Sandboxes", json!({ "Name": "In", "IncludeInSandboxDimension": false }));
    none_seen(check(&s, 2000, "w", &[(sandbox_header!(), "In")], |s, stop| {
        mover(s, stop, "w", &[(sandbox_header!(), "In")])
    }));
    // The base did not move.
    let v = values(&s, "SELECT {[L].[L].[l0]} ON 0 FROM [Iso] WHERE ([M].[M].[w])");
    assert_eq!(v, vec![json!(100)]);
}

#[test]
fn proportional_spreads_of_the_total_are_seen_whole() {
    let s = iso();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let s2 = s.clone();
    within_on(120, "spreads", Some(&s), move || {
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                let mut flip = false;
                while !stop.load(Ordering::Relaxed) {
                    flip = !flip;
                    let code = if flip { "P2000" } else { "P1000" };
                    let a = s2.post(
                        concat!("Cubes('Iso')/", schema_alias!(), ".Update"),
                        json!({ "Cells": [{ "Tuple": ["All", "v"] }], "Value": code }),
                    );
                    assert!(a.status < 300, "{}", a.text);
                }
            });
            for _ in 0..3 {
                sc.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        let a = s2.post(
                            "ExecuteMDX?$expand=Cells($select=Value)",
                            json!({ "MDX": "SELECT {[L].[L].[All], [L].[L].[l0], [L].[L].[l9]} ON 0 FROM [Iso] WHERE ([M].[M].[v])" }),
                        );
                        let c: Vec<f64> = a.body["Cells"].as_array().unwrap().iter().map(|c| c["Value"].as_f64().unwrap_or(0.0)).collect();
                        let ok = (c[0] == 1000.0 && c[1] == 100.0 && c[2] == 100.0) || (c[0] == 2000.0 && c[1] == 200.0 && c[2] == 200.0);
                        if !ok {
                            seen2.lock().unwrap().push(format!("{c:?}"));
                        }
                    }
                });
            }
            std::thread::sleep(Duration::from_millis(2000));
            stop.store(true, Ordering::Relaxed);
        });
    });
    let seen = seen.lock().unwrap();
    assert!(seen.is_empty(), "{} half spreads, e.g. {:?}", seen.len(), &seen[..seen.len().min(3)]);
}

#[test]
fn two_cubes_written_by_one_run_agree_for_a_rule_reading_both() {
    let s = iso();
    s.ok("POST", "Cubes", cube("Mirror", &["L", "M"]));
    // Mirror's w reads Iso's v: one run writes both Iso v and Mirror v.
    s.ok("PATCH", "Cubes('Mirror')", json!({ "Rules": "['w'] = N: DB('Iso', !L, 'v');\n" }));
    process(
        &s,
        "Both",
        "n = CellGetN('Iso', 'l5', 'v') + 1;\nCellPutN(n, 'Iso', 'l5', 'v');\nCellPutN(n, 'Mirror', 'l5', 'v');\n",
    );
    let s2 = s.clone();
    let bad = within_on(120, "two cubes", Some(&s), move || {
        let stop = AtomicBool::new(false);
        let bad = AtomicU64::new(0);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let a = run(&s2, "Both");
                    assert_eq!(run_status(&a), "CompletedSuccessfully", "{}", a.text);
                }
            });
            for _ in 0..3 {
                sc.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        let a = s2.post("ExecuteMDX?$expand=Cells($select=Value)", json!({ "MDX": "SELECT {[M].[M].[v], [M].[M].[w]} ON 0 FROM [Mirror] WHERE ([L].[L].[l5])" }));
                        let (v, w) = (a.body["Cells"][0]["Value"].as_f64(), a.body["Cells"][1]["Value"].as_f64());
                        // Before the first run: Mirror v empty, w = 100.
                        if v.unwrap_or(0.0) != w.unwrap_or(-1.0) && !(v.unwrap_or(0.0) == 0.0 && w == Some(100.0)) {
                            bad.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
            std::thread::sleep(Duration::from_millis(2000));
            stop.store(true, Ordering::Relaxed);
        });
        bad.into_inner()
    });
    assert_eq!(bad, 0, "a reader saw one cube of a run and not the other");
}

#[test]
fn an_acknowledged_write_is_read_at_once_from_another_connection() {
    let s = iso();
    let s2 = s.clone();
    within_on(60, "read your writes", Some(&s), move || {
        let other = Server { base: s2.base.clone(), registry: s2.registry.clone(), dir: None, agent: agent() };
        for i in 0..400 {
            s2.ok(
                "POST",
                concat!("Cubes('Iso')/", schema_alias!(), ".Update"),
                json!({ "Cells": [{ "Tuple": ["l7", "w"] }], "Value": i }),
            );
            let v = values(&other, "SELECT {[L].[L].[All]} ON 0 FROM [Iso] WHERE ([M].[M].[w])");
            assert_eq!(v[0].as_f64().unwrap(), 900.0 + i as f64, "write {i} not seen in the total");
        }
    });
}

#[test]
fn reads_during_checkpoints_are_whole() {
    let s = iso();
    let db = s.registry.default_db().clone();
    none_seen(check(&s, 2000, "v", &[], move |s, stop| {
        std::thread::scope(|sc| {
            sc.spawn(|| mover(s, stop, "v", &[]));
            while !stop.load(Ordering::Relaxed) {
                db.checkpoint().unwrap();
            }
        });
    }));
}

#[test]
fn transfers_beside_model_changes_are_seen_whole() {
    let s = iso();
    none_seen(check(&s, 2500, "v", &[], |s, stop| {
        std::thread::scope(|sc| {
            sc.spawn(|| mover(s, stop, "v", &[]));
            let mut i = 0;
            while !stop.load(Ordering::Relaxed) {
                // An empty leaf added under All and taken away again.
                s.ok(
                    "POST",
                    "Dimensions('L')/Hierarchies('L')/Elements",
                    json!({ "Name": format!("z{i}"), "Type": "Numeric" }),
                );
                s.ok(
                    "POST",
                    "Dimensions('L')/Hierarchies('L')/Edges",
                    json!({ "ParentName": "All", "ComponentName": format!("z{i}"), "Weight": 1 }),
                );
                s.ok("DELETE", &format!("Dimensions('L')/Hierarchies('L')/Elements('z{i}')"), Value::Null);
                i += 1;
            }
        });
    }));
}

#[test]
fn transfers_in_batches_of_requests() {
    let s = iso();
    none_seen(check(&s, 2000, "w", &[], |s, stop| {
        let mut vals = [TOTAL / LEAVES as f64; LEAVES];
        let mut k = 0usize;
        while !stop.load(Ordering::Relaxed) {
            let (i, j) = (k % LEAVES, (k + 3) % LEAVES);
            vals[i] -= 5.0;
            vals[j] += 5.0;
            // One request of two cells inside a $batch (the request is the transaction).
            let body = json!({ "Updates": [
                { "Tuple@odata.bind": bind(&[("L", &format!("l{i}")), ("M", "w")]), "Value": vals[i] },
                { "Tuple@odata.bind": bind(&[("L", &format!("l{j}")), ("M", "w")]), "Value": vals[j] },
            ] });
            let a = s.post("$batch", json!({ "requests": [{ "id": "1", "method": "POST", "url": concat!("Cubes('Iso')/", schema_alias!(), ".UpdateCells"), "headers": { "Content-Type": "application/json" }, "body": body }] }));
            assert_eq!(a.status, 200, "{}", a.text);
            k += 1;
        }
    }));
}
