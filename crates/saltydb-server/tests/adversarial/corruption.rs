//! What a server keeps must come back whole: over restarts (with and
//! without checkpoints, with writers still writing at the stop), over
//! model changes that rebuild dimensions, delete and re-add elements,
//! change hierarchies and remake cubes, and over damaged files (refused
//! or recovered, never served as other data).

use saltydb_server::sandbox_header;
use saltydb_server::schema_alias;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::*;

fn files(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files(&p, ext));
        } else if p.extension().is_some_and(|x| x == ext) {
            out.push(p);
        }
    }
    out.sort();
    out
}

#[test]
fn ten_restarts_with_writes_between() {
    let mut s = small_server();
    for i in 1..=10 {
        put(&s, "a", "v", i);
        put(&s, "b", "s", format!("t{i}"));
        s = s.restart();
        assert_eq!(cell(&s, "a", "v"), json!(i), "restart {i}");
        assert_eq!(cell(&s, "b", "s"), json!(format!("t{i}")));
    }
}

#[test]
fn checkpoint_then_writes_then_restart() {
    let s = small_server();
    put(&s, "a", "v", 1);
    s.registry.default_db().checkpoint().unwrap();
    put(&s, "a", "v", 2);
    put(&s, "b", "v", 3);
    let s = s.restart();
    assert_eq!(cell(&s, "Tot", "v"), json!(5));
}

#[test]
fn checkpoints_and_restarts_alternating() {
    let mut s = small_server();
    for i in 1..=5 {
        put(&s, "c", "v", i);
        s.registry.default_db().checkpoint().unwrap();
        put(&s, "a", "v", i * 10);
        s = s.restart();
        assert_eq!(cell(&s, "Tot", "v"), json!(i * 10 - i));
        s.registry.default_db().checkpoint().unwrap();
    }
}

#[test]
fn a_restart_right_after_a_checkpoint_with_nothing_after() {
    let s = small_server();
    put(&s, "a", "v", 4);
    s.registry.default_db().checkpoint().unwrap();
    s.registry.default_db().checkpoint().unwrap();
    let s = s.restart();
    let s = s.restart();
    assert_eq!(cell(&s, "a", "v"), json!(4));
}

#[test]
fn a_dimension_rebuilt_whole_keeps_the_cells_of_its_kept_elements() {
    let s = small_server();
    put(&s, "a", "v", 1);
    put(&s, "b", "v", 2);
    put(&s, "c", "v", 4);
    // The same elements in another order, a new one, new weights.
    s.ok("PATCH", "Dimensions('A')/Hierarchies('A')", hierarchy("A", "c b a n Tot:C", "Tot>a*2 Tot>b Tot>c Tot>n"));
    assert_eq!(cell(&s, "Tot", "v"), json!(8));
    let s = s.restart();
    assert_eq!(cell(&s, "Tot", "v"), json!(8));
    assert_eq!(cell(&s, "c", "v"), json!(4));
}

#[test]
fn a_dimension_rebuilt_without_an_element_and_with_it_again() {
    let s = small_server();
    put(&s, "a", "v", 1);
    put(&s, "b", "v", 2);
    s.ok("PATCH", "Dimensions('A')/Hierarchies('A')", hierarchy("A", "Tot:C b c", "Tot>b Tot>c*-1"));
    s.ok("PATCH", "Dimensions('A')/Hierarchies('A')", hierarchy("A", "Tot:C a b c", "Tot>a Tot>b Tot>c*-1"));
    assert_eq!(num(&s, "a", "v"), 0.0, "a cell of a removed element came back");
    let s = s.restart();
    assert_eq!(num(&s, "a", "v"), 0.0, "a cell of a removed element came back after a restart");
    assert_eq!(cell(&s, "Tot", "v"), json!(2));
}

#[test]
fn an_element_deleted_and_added_again_has_no_old_cells_over_restarts() {
    let s = small_server();
    put(&s, "a", "v", 5);
    s.registry.default_db().checkpoint().unwrap();
    s.ok("DELETE", "Dimensions('A')/Hierarchies('A')/Elements('a')", Value::Null);
    s.ok("POST", "Dimensions('A')/Hierarchies('A')/Elements", json!({ "Name": "a", "Type": "Numeric" }));
    s.ok(
        "POST",
        "Dimensions('A')/Hierarchies('A')/Edges",
        json!({ "ParentName": "Tot", "ComponentName": "a", "Weight": 1 }),
    );
    assert_eq!(num(&s, "a", "v"), 0.0);
    let s = s.restart();
    assert_eq!(num(&s, "a", "v"), 0.0, "an old cell came back from the checkpoint");
    put(&s, "a", "v", 7);
    let s = s.restart();
    assert_eq!(cell(&s, "Tot", "v"), json!(7));
}

#[test]
fn an_element_deleted_and_added_a_hundred_times() {
    let s = small_server();
    for i in 0..100 {
        put(&s, "a", "v", i + 1);
        s.ok("DELETE", "Dimensions('A')/Hierarchies('A')/Elements('a')", Value::Null);
        s.ok("POST", "Dimensions('A')/Hierarchies('A')/Elements", json!({ "Name": "a", "Type": "Numeric" }));
        if i % 25 == 0 {
            s.registry.default_db().checkpoint().unwrap();
        }
    }
    put(&s, "b", "v", 3);
    let s = s.restart();
    assert_eq!(num(&s, "a", "v"), 0.0);
    assert_eq!(cell(&s, "Tot", "v"), json!(3));
}

#[test]
fn an_element_changed_to_a_total_and_back() {
    let s = small_server();
    put(&s, "a", "v", 5);
    let a = s.patch("Dimensions('A')/Hierarchies('A')/Elements('a')", json!({ "Type": "Consolidated" }));
    survived(&s, &a, "a type change");
    let a = s.patch("Dimensions('A')/Hierarchies('A')/Elements('a')", json!({ "Type": "Numeric" }));
    survived(&s, &a, "a type change back");
    let v = num(&s, "a", "v");
    let s = s.restart();
    assert_eq!(num(&s, "a", "v"), v, "a restart changed the cell");
}

#[test]
fn an_element_renamed_keeps_its_cells() {
    let s = small_server();
    put(&s, "a", "v", 5);
    let a = s.patch("Dimensions('A')/Hierarchies('A')/Elements('a')", json!({ "Name": "alpha" }));
    survived(&s, &a, "a rename");
    if a.status < 300 {
        assert_eq!(cell(&s, "alpha", "v"), json!(5));
        let s = s.restart();
        assert_eq!(cell(&s, "alpha", "v"), json!(5));
        assert_eq!(cell(&s, "Tot", "v"), json!(5));
    }
}

#[test]
fn alternate_hierarchies_over_restarts_and_deletion() {
    let s = small_server();
    put(&s, "a", "v", 1);
    put(&s, "b", "v", 2);
    put(&s, "c", "v", 4);
    s.ok("POST", "Dimensions('A')/Hierarchies", hierarchy("Alt", "X:C a b c", "X>a X>c"));
    let q = "SELECT {[A].[Alt].[X]} ON 0 FROM [C] WHERE ([M].[M].[v])";
    assert_eq!(values(&s, q), vec![json!(5)]);
    let s = s.restart();
    assert_eq!(values(&s, q), vec![json!(5)]);
    s.ok("DELETE", "Dimensions('A')/Hierarchies('Alt')", Value::Null);
    assert_eq!(cell(&s, "Tot", "v"), json!(-1), "deleting a hierarchy changed the cells");
    let s = s.restart();
    assert_eq!(cell(&s, "Tot", "v"), json!(-1));
}

#[test]
fn a_leaf_only_in_an_alternate_hierarchy_keeps_its_cell() {
    let s = small_server();
    s.ok("POST", "Dimensions('A')/Hierarchies", hierarchy("Alt", "Y:C a extra", "Y>a Y>extra"));
    let a = s.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), json!({ "Cells": [{ "Tuple@odata.bind": ["Dimensions('A')/Hierarchies('Alt')/Elements('extra')", "Dimensions('M')/Hierarchies('M')/Elements('v')"] }], "Value": 9 }));
    survived(&s, &a, "a write through another hierarchy");
    if a.status == 204 {
        let q = "SELECT {[A].[Alt].[Y]} ON 0 FROM [C] WHERE ([M].[M].[v])";
        assert_eq!(values(&s, q), vec![json!(9)]);
        s.registry.default_db().checkpoint().unwrap();
        let s = s.restart();
        assert_eq!(values(&s, q), vec![json!(9)]);
    }
}

#[test]
fn a_cube_deleted_and_made_again_has_no_old_cells() {
    let s = small_server();
    put(&s, "a", "v", 5);
    s.registry.default_db().checkpoint().unwrap();
    s.ok("DELETE", "Cubes('C')", Value::Null);
    s.ok("POST", "Cubes", cube("C", &["A", "M"]));
    assert_eq!(num(&s, "a", "v"), 0.0);
    let s = s.restart();
    assert_eq!(num(&s, "a", "v"), 0.0, "old cells came back after a restart");
}

#[test]
fn a_dimension_deleted_and_made_again_under_a_new_cube() {
    let s = small_server();
    put(&s, "a", "v", 5);
    s.ok("DELETE", "Cubes('C')", Value::Null);
    s.ok("DELETE", "Dimensions('A')", Value::Null);
    s.ok("POST", "Dimensions", dimension("A", "Tot:C a", "Tot>a"));
    s.ok("POST", "Cubes", cube("C", &["A", "M"]));
    let s = s.restart();
    assert_eq!(num(&s, "a", "v"), 0.0);
}

#[test]
fn a_cube_with_its_dimensions_reordered_keeps_its_cells() {
    let s = small_server();
    put(&s, "a", "v", 5);
    let a = s.patch("Cubes('C')", json!({ "Dimensions@odata.bind": ["Dimensions('M')", "Dimensions('A')"] }));
    survived(&s, &a, "a reorder");
    let v = values(&s, "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])");
    assert_eq!(v, vec![json!(5)]);
    let s = s.restart();
    let v = values(&s, "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])");
    assert_eq!(v, vec![json!(5)]);
}

#[test]
fn a_stop_while_writers_write_keeps_every_acknowledged_write() {
    for round in 0..3 {
        let s = Arc::new(small_server());
        let stop = Arc::new(AtomicBool::new(false));
        let writers: Vec<_> = ["a", "b", "c"]
            .into_iter()
            .map(|e| {
                let (s, stop) = (s.clone(), stop.clone());
                std::thread::spawn(move || {
                    let mut last = 0;
                    let mut n = 0;
                    while !stop.load(Ordering::Relaxed) {
                        n += 1;
                        let a = s.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), update(e, "v", n));
                        if a.status == 204 {
                            last = n;
                        } else {
                            break;
                        }
                    }
                    last
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(300 + round * 100));
        // The stop comes while they write.
        s.registry.shutdown();
        stop.store(true, Ordering::Relaxed);
        let acked: Vec<u64> =
            writers.into_iter().map(|h| within(30, "writers stop", move || h.join().unwrap())).collect();
        let s = Arc::try_unwrap(s).ok().expect("one owner");
        let mut s = s;
        let s = s.restart_with(|_| {});
        for (e, n) in ["a", "b", "c"].iter().zip(&acked) {
            let v = num(&s, e, "v");
            assert!(v >= *n as f64 && v <= *n as f64 + 1.0, "round {round}: {e} acknowledged {n}, found {v}");
        }
    }
}

#[test]
fn a_stop_while_model_changes_and_writes_run() {
    let s = Arc::new(small_server());
    let stop = Arc::new(AtomicBool::new(false));
    let (s2, st2) = (s.clone(), stop.clone());
    let changer = std::thread::spawn(move || {
        let mut made = 0;
        while !st2.load(Ordering::Relaxed) {
            let a = s2.post(
                "Dimensions('A')/Hierarchies('A')/Elements",
                json!({ "Name": format!("m{made}"), "Type": "Numeric" }),
            );
            if a.status != 201 {
                break;
            }
            let w = s2.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), update(&format!("m{made}"), "v", 1));
            if w.status != 204 {
                break;
            }
            made += 1;
        }
        made
    });
    std::thread::sleep(Duration::from_millis(400));
    s.registry.shutdown();
    stop.store(true, Ordering::Relaxed);
    let made = within(30, "changer stops", move || changer.join().unwrap());
    let mut s = Arc::try_unwrap(s).ok().expect("one owner");
    let s = s.restart_with(|_| {});
    for i in 0..made {
        assert_eq!(cell(&s, &format!("m{i}"), "v"), json!(1), "m{i} lost (made {made})");
    }
}

#[test]
fn text_cells_and_empty_strings_over_restarts() {
    let s = small_server();
    put(&s, "a", "s", "keep");
    put(&s, "b", "s", "gone");
    put(&s, "b", "s", "");
    put(&s, "c", "s", " spaced ");
    s.registry.default_db().checkpoint().unwrap();
    put(&s, "a", "s", "kept");
    let s = s.restart();
    assert_eq!(cell(&s, "a", "s"), json!("kept"));
    assert_eq!(cell(&s, "b", "s"), json!(""));
    let c = cell(&s, "c", "s");
    assert!(c == json!(" spaced ") || c == json!(" spaced") || c == json!("spaced"), "{c}");
}

#[test]
fn a_sandbox_published_after_a_restart() {
    let s = small_server();
    put(&s, "a", "v", 1);
    s.ok("POST", "Sandboxes", json!({ "Name": "Keep", "IncludeInSandboxDimension": false }));
    let a = s.send(
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        &[(sandbox_header!(), "Keep")],
        &update("a", "v", 10),
    );
    assert_eq!(a.status, 204);
    s.registry.default_db().checkpoint().unwrap();
    let s = s.restart();
    s.ok("POST", concat!("Sandboxes('Keep')/", schema_alias!(), ".Publish"), json!({}));
    assert_eq!(cell(&s, "a", "v"), json!(10));
    let s = s.restart();
    assert_eq!(cell(&s, "a", "v"), json!(10));
}

#[test]
fn a_hundred_thousand_cells_over_a_checkpoint_and_restart() {
    let s = serve();
    let n = 1000;
    let leaves: Vec<String> = (0..n).map(|i| format!("r{i}")).collect();
    let edges: Vec<String> = leaves.iter().map(|l| format!("All>{l}")).collect();
    s.ok("POST", "Dimensions", dimension("R", &format!("All:C {}", leaves.join(" ")), &edges.join(" ")));
    let ks: Vec<String> = (0..100).map(|i| format!("k{i}")).collect();
    let kedges: Vec<String> = ks.iter().map(|l| format!("K>{l}")).collect();
    s.ok("POST", "Dimensions", dimension("Kd", &format!("K:C {}", ks.join(" ")), &kedges.join(" ")));
    s.ok("POST", "Cubes", cube("Big", &["R", "Kd"]));
    for chunk in leaves.chunks(100) {
        let mut updates = Vec::new();
        for r in chunk {
            for k in &ks {
                updates.push(json!({ "Tuple@odata.bind": bind(&[("R", r), ("Kd", k)]), "Value": 1 }));
            }
        }
        s.ok("POST", concat!("Cubes('Big')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    }
    s.registry.default_db().checkpoint().unwrap();
    s.ok(
        "POST",
        concat!("Cubes('Big')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["r0", "k0"] }], "Value": 1001 }),
    );
    let s = s.restart();
    let v = values(&s, "SELECT {[R].[R].[All]} ON 0 FROM [Big] WHERE ([Kd].[Kd].[K])");
    assert_eq!(v, vec![json!(101_000)]);
}

#[test]
fn garbage_after_the_end_of_every_log() {
    let s = small_server();
    put(&s, "a", "v", 6);
    put(&s, "b", "s", "x");
    s.registry.shutdown();
    let dir = s.dir.as_ref().unwrap().path().to_path_buf();
    let logs = files(&dir, "sdtl");
    assert!(!logs.is_empty());
    for l in &logs {
        let mut bytes = std::fs::read(l).unwrap();
        bytes.extend_from_slice(&[0xAB; 37]);
        bytes.extend_from_slice(&[0, 0, 0, 0, 0xff, 0xff, 0xff, 0x7f]);
        std::fs::write(l, bytes).unwrap();
    }
    let mut s = s;
    let s = s.restart_with(|_| {});
    assert_eq!(cell(&s, "a", "v"), json!(6));
    assert_eq!(cell(&s, "b", "s"), json!("x"));
    put(&s, "c", "v", 1);
    let s = s.restart();
    assert_eq!(cell(&s, "Tot", "v"), json!(5));
}

#[test]
fn a_log_cut_in_the_middle_of_its_last_record() {
    let s = small_server();
    put(&s, "a", "v", 1);
    put(&s, "a", "v", 2);
    s.registry.shutdown();
    let dir = s.dir.as_ref().unwrap().path().to_path_buf();
    for l in files(&dir, "sdtl") {
        let len = std::fs::metadata(&l).unwrap().len();
        if len > 20 {
            std::fs::OpenOptions::new().write(true).open(&l).unwrap().set_len(len - 5).unwrap();
        }
    }
    let mut s = s;
    let s = s.restart_with(|_| {});
    let v = num(&s, "a", "v");
    assert!(v == 1.0 || v == 2.0 || v == 0.0, "{v}");
    alive(&s);
}

#[test]
fn a_damaged_run_file_is_refused_not_served() {
    let s = small_server();
    for i in 0..50 {
        put(&s, "a", "v", i + 1);
    }
    s.registry.default_db().checkpoint().unwrap();
    s.registry.shutdown();
    let dir = s.dir.as_ref().unwrap().path().to_path_buf();
    let runs = files(&dir, "sdrun");
    if runs.is_empty() {
        return;
    }
    for r in &runs {
        let mut bytes = std::fs::read(r).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x55;
        std::fs::write(r, bytes).unwrap();
    }
    let mut s = s;
    let s = within(60, "open a damaged folder", move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.restart_with(|_| {})));
        r.ok()
    });
    if let Some(s) = s {
        let a = s.post(
            "ExecuteMDX?$expand=Cells($select=Value)",
            json!({ "MDX": "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])" }),
        );
        assert_ne!(a.status, 0, "{}", a.text);
        if a.status == 201 {
            let v = &a.body["Cells"][0]["Value"];
            assert_eq!(*v, json!(50), "a damaged file served other data");
        }
    }
}

#[test]
fn a_leftover_temporary_file_is_ignored() {
    let s = small_server();
    put(&s, "a", "v", 3);
    s.registry.default_db().checkpoint().unwrap();
    s.registry.shutdown();
    let dir = s.dir.as_ref().unwrap().path().to_path_buf();
    std::fs::write(dir.join("checkpoint-99999999999999999999.sdcp.tmp"), b"half written").unwrap();
    std::fs::write(dir.join("run-ffffffffffffffff.sdrun.tmp"), b"half written").unwrap();
    let mut s = s;
    let s = s.restart_with(|_| {});
    assert_eq!(cell(&s, "a", "v"), json!(3));
}

#[test]
fn a_restart_keeps_attributes_and_their_aliases() {
    let s = small_server();
    s.ok("POST", "Dimensions('A')/Hierarchies('A')/ElementAttributes", json!({ "Name": "Nick", "Type": "Alias" }));
    s.ok(
        "POST",
        concat!("Cubes('}ElementAttributes_A')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["a", "Nick"] }], "Value": "Alfa" }),
    );
    put(&s, "a", "v", 8);
    s.registry.default_db().checkpoint().unwrap();
    let s = s.restart();
    assert_eq!(cell(&s, "Alfa", "v"), json!(8));
}

#[test]
fn processes_and_chores_survive_a_restart() {
    let s = small_server();
    process(&s, "Keep", "CellIncrementN(1, 'C', 'a', 'v');\n");
    let s = s.restart();
    let a = run(&s, "Keep");
    assert_eq!(run_status(&a), "CompletedSuccessfully", "{}", a.text);
    assert_eq!(cell(&s, "a", "v"), json!(1));
}
