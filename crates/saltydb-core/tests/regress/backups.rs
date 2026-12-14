//! Backups taken while the database works: each opens as a data folder of
//! its own, with every write acknowledged before it began and none that
//! came after it ended; the files it holds stay when checkpoints and
//! merges drop them from the data folder; damage to it is found; it goes
//! only where it cannot be mistaken for the data folder.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use saltydb_core::{database::verify_backup, CellWrite, Op};

use crate::*;

const CELLS: [[&str; 2]; 4] = [["a", "v"], ["b", "v"], ["c", "v"], ["a", "w"]];

fn counters() -> Db {
    let db = open();
    dim(&db, "A", "Tot:C a b c", "Tot>a Tot>b Tot>c");
    dim(&db, "M", "v w", "");
    cube(&db, "C", &["A", "M"]);
    db
}

fn open_at(dir: &Path) -> Arc<Database> {
    Database::open(config(dir)).unwrap_or_else(|e| panic!("{} does not open: {e}", dir.display()))
}

/// Writers set their cells to rising counts while backups are taken, with
/// checkpoints and model changes beside them: each backup holds, for every
/// cell, a count at least the last acknowledged before it began and at
/// most one past the last acknowledged when it ended.
#[test]
fn backups_taken_under_writers_hold_what_was_acknowledged_before_them() {
    let db = counters();
    let backups = tempfile::tempdir().unwrap();
    let acked: Vec<AtomicU64> = CELLS.iter().map(|_| AtomicU64::new(0)).collect();
    let stop = AtomicBool::new(false);
    let mut taken = Vec::new();
    std::thread::scope(|s| {
        for (w, at) in CELLS.iter().enumerate() {
            let (db, acked, stop) = (&db, &acked, &stop);
            s.spawn(move || {
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    let op = Op::WriteCells {
                        cube: "C".into(),
                        cells: vec![CellWrite { coords: ids(db, "C", &at[..]), value: CellValue::Number(n as f64) }],
                    };
                    db.execute(vec![op]).unwrap();
                    acked[w].store(n, Ordering::Relaxed);
                }
            });
        }
        // Checkpoints and elements coming and going beside the backups.
        let churn = s.spawn(|| {
            let mut i = 0;
            while !stop.load(Ordering::Relaxed) {
                i += 1;
                db.execute(vec![add("A", "A", &format!("x{i}"), ElementType::Numeric)]).unwrap();
                if i % 3 == 0 {
                    db.checkpoint().unwrap();
                }
                db.execute(vec![delete("A", "A", &format!("x{i}"))]).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
        });
        while acked.iter().any(|a| a.load(Ordering::Relaxed) < 20) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut failed = None;
        for b in 0..3 {
            let before: Vec<u64> = acked.iter().map(|a| a.load(Ordering::Relaxed)).collect();
            let to = backups.path().join(format!("b{b}"));
            match db.backup_into(&to) {
                Ok(report) => assert_eq!(report.path, to),
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
            let after: Vec<u64> = acked.iter().map(|a| a.load(Ordering::Relaxed)).collect();
            taken.push((to, before, after));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // (Stopped before anything is checked: a panic here leaves the
        // writers running and the scope waiting for them.)
        stop.store(true, Ordering::Relaxed);
        churn.join().unwrap();
        if let Some(e) = failed {
            panic!("a backup failed: {e}");
        }
    });
    for (to, before, after) in &taken {
        assert!(!to.with_extension("partial").exists());
        verify_backup(to).unwrap();
        let restored = open_at(to);
        for (w, at) in CELLS.iter().enumerate() {
            let has = num(&restored, "C", &at[..]) as u64;
            assert!(
                has >= before[w] && has <= after[w] + 1,
                "{}: {at:?} holds {has}; acknowledged {} before the backup, {} after",
                to.display(),
                before[w],
                after[w]
            );
        }
    }
}

/// A folder restored from a backup holds no log: what is written to it
/// after it opens is kept through a stop with no checkpoint in between (its
/// shard's log goes on after the backup's position, not from 1).
#[test]
fn writes_to_a_restored_backup_are_kept_through_a_restart() {
    let db = counters();
    for n in 1..=50 {
        put(&db, "C", &["a", "v"], f64::from(n));
    }
    put(&db, "C", &["b", "w"], 7.0);
    let backups = tempfile::tempdir().unwrap();
    let to = backups.path().join("b");
    db.backup_into(&to).unwrap();
    // Changes after the backup are not in it.
    put(&db, "C", &["a", "v"], 99.0);
    drop(db);

    let restored = open_at(&to);
    assert_eq!(num(&restored, "C", &["a", "v"]), 50.0);
    assert_eq!(num(&restored, "C", &["b", "w"]), 7.0);
    put(&restored, "C", &["a", "v"], 51.0);
    put(&restored, "C", &["c", "v"], 3.0);
    restored.shutdown().unwrap();
    drop(restored);
    let again = open_at(&to);
    assert_eq!(num(&again, "C", &["a", "v"]), 51.0);
    assert_eq!(num(&again, "C", &["c", "v"]), 3.0);
    assert_eq!(num(&again, "C", &["b", "w"]), 7.0);
}

/// A cube of 180,000 cells, in run files.
fn big() -> (Db, f64) {
    let db = open();
    let mut ops = Vec::new();
    let names: Vec<String> = (0..600).map(|i| format!("e{i}")).collect();
    for d in ["A", "B"] {
        ops.push(Op::CreateDimension { name: d.into() });
        for n in &names {
            ops.push(add(d, d, n, ElementType::Numeric));
        }
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["A".into(), "B".into()] });
    db.execute(ops).unwrap();
    let cells: Vec<CellWrite> = (0..300u32)
        .flat_map(|a| (0..600u32).map(move |b| (a, b)))
        .map(|(a, b)| CellWrite { coords: vec![a, b], value: CellValue::Number(f64::from(a * 7 + b)) })
        .collect();
    let total: f64 = cells.iter().map(|c| if let CellValue::Number(n) = c.value { n } else { 0.0 }).sum();
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
    db.checkpoint().unwrap();
    (db, total)
}

fn sum(db: &Database) -> f64 {
    let m = db.model();
    let c = m.cube("Big").unwrap().clone();
    let mut total = 0.0;
    for a in 0..300u32 {
        for b in 0..600u32 {
            if let CellValue::Number(n) = m.read_cell(&c, &[a, b]).unwrap() {
                total += n;
            }
        }
    }
    total
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join("runs"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// The run files a backup refers to are its own: the data folder's
/// checkpoints and merges that drop them afterwards leave the backup whole.
#[test]
fn a_backup_keeps_its_run_files_when_the_data_folder_drops_them() {
    let (db, total) = big();
    // Recent cells beside the runs, one of them over a run's cell.
    let write = |a: u32, b: u32, v: f64| {
        db.execute(vec![Op::WriteCells {
            cube: "Big".into(),
            cells: vec![CellWrite { coords: vec![a, b], value: CellValue::Number(v) }],
        }])
        .unwrap();
    };
    write(0, 1, 1000.0);
    write(299, 599, 0.0);
    let expected = total - 1.0 + 1000.0 - f64::from(299 * 7 + 599);
    let backups = tempfile::tempdir().unwrap();
    let to = backups.path().join("b");
    let report = db.backup_into(&to).unwrap();
    let held = files_in(&to);
    assert!(held.iter().any(|f| f.starts_with("run-")), "{held:?}");
    // (180,000 cells: about 4.6 bytes a cell; the oldest run carries no
    // Bloom filter.)
    assert!(report.bytes > 500_000, "{report:?}");
    // The cube deleted in the data folder: the next checkpoint removes its
    // files.
    db.execute(vec![Op::DeleteCube { name: "Big".into() }]).unwrap();
    db.checkpoint().unwrap();
    let now = files_in(db.dir.path());
    assert!(held.iter().all(|f| !now.contains(f)), "the data folder still holds them: {held:?} {now:?}");
    verify_backup(&to).unwrap();
    let restored = open_at(&to);
    assert_eq!(sum(&restored), expected);
    assert_eq!(num_at(&restored, 0, 1), 1000.0);
    assert_eq!(num_at(&restored, 299, 599), 0.0);
}

fn num_at(db: &Database, a: u32, b: u32) -> f64 {
    let m = db.model();
    let c = m.cube("Big").unwrap().clone();
    match m.read_cell(&c, &[a, b]).unwrap() {
        CellValue::Number(n) => n,
        other => panic!("{other:?}"),
    }
}

/// Damage to a backup is found: a byte changed in a run file (with its
/// manifest entry changed to match, the run file's own checksums find
/// it), a file added, a file missing, the manifest gone.
#[test]
fn damage_to_a_backup_is_found() {
    let (db, _) = big();
    let backups = tempfile::tempdir().unwrap();
    let to = backups.path().join("b");
    db.backup_into(&to).unwrap();
    verify_backup(&to).unwrap();
    let manifest = to.join("backup.json");
    let original = std::fs::read(&manifest).unwrap();
    let run = files_in(&to).into_iter().find(|f| f.starts_with("run-")).unwrap();
    let path = to.join("runs").join(&run);
    let bytes = std::fs::read(&path).unwrap();
    // (Its own file: the backup's other name for it would change the data
    // folder's too.)
    std::fs::remove_file(&path).unwrap();
    let mut damaged = bytes.clone();
    let at = damaged.len() - 64;
    damaged[at] ^= 0x55;
    std::fs::write(&path, &damaged).unwrap();
    let e = verify_backup(&to).unwrap_err().to_string();
    assert!(e.contains(&run) && e.contains("not as the backup wrote it"), "{e}");
    // The manifest made to agree: the run file's checksums still tell.
    let mut m: serde_json::Value = serde_json::from_slice(&original).unwrap();
    for f in m["Files"].as_array_mut().unwrap() {
        if f["Path"] == format!("runs/{run}") {
            f["Crc32"] = crc32fast::hash(&damaged).into();
        }
    }
    std::fs::write(&manifest, serde_json::to_vec(&m).unwrap()).unwrap();
    let e = verify_backup(&to).unwrap_err().to_string();
    assert!(e.contains(&run) && e.contains("checksum"), "{e}");
    std::fs::write(&path, &bytes).unwrap();
    std::fs::write(&manifest, &original).unwrap();
    verify_backup(&to).unwrap();
    // A file the backup did not write.
    std::fs::write(to.join("runs").join("run-00000000000000ff.sdrun"), b"left over").unwrap();
    let e = verify_backup(&to).unwrap_err().to_string();
    assert!(e.contains("not one of the backup's files"), "{e}");
    std::fs::remove_file(to.join("runs").join("run-00000000000000ff.sdrun")).unwrap();
    // A file missing.
    std::fs::remove_file(&path).unwrap();
    assert!(verify_backup(&to).unwrap_err().to_string().contains(&run));
    std::fs::write(&path, &bytes).unwrap();
    // No manifest: not a backup.
    std::fs::remove_file(&manifest).unwrap();
    assert!(verify_backup(&to).unwrap_err().to_string().contains("backup.json"));
    // The data folder was not touched by any of it.
    drop(db.backup_into(&backups.path().join("again")).unwrap());
}

/// A backup goes into an empty folder outside the data folder; one refused
/// leaves nothing behind.
#[test]
fn a_backup_goes_outside_the_data_folder_into_an_empty_one() {
    let db = counters();
    put(&db, "C", &["a", "v"], 1.0);
    let inside = db.dir.path().join("backup");
    let e = db.backup_into(&inside).unwrap_err().to_string();
    assert!(e.contains("outside the data folder"), "{e}");
    assert!(!inside.exists() && !inside.with_extension("partial").exists());
    let e = db.backup_into(db.dir.path().parent().unwrap()).unwrap_err().to_string();
    assert!(e.contains("outside the data folder"), "{e}");
    // Inside it under folders not made yet (as `<backups>/<database>/<time>`
    // where the backups' folder is in the data folder), or come back into it
    // through folders not made yet: refused too.
    let deep = db.dir.path().join("backups").join("C").join("now");
    let e = db.backup_into(&deep).unwrap_err().to_string();
    assert!(e.contains("outside the data folder"), "{e}");
    assert!(!db.dir.path().join("backups").exists());
    let name = db.dir.path().file_name().unwrap();
    let back = db.dir.path().parent().unwrap().join("not-there").join("..").join(name).join("b");
    let e = db.backup_into(&back).unwrap_err().to_string();
    assert!(e.contains("outside the data folder"), "{e}");
    let backups = tempfile::tempdir().unwrap();
    std::fs::write(backups.path().join("x"), b"x").unwrap();
    let e = db.backup_into(backups.path()).unwrap_err().to_string();
    assert!(e.contains("not empty"), "{e}");
    // An empty folder that is there is taken.
    let empty = backups.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    db.backup_into(&empty).unwrap();
    verify_backup(&empty).unwrap();
    // No other names of files are left in the data folder.
    let left: Vec<_> = std::fs::read_dir(db.dir.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("backup-staging-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// Backups into the configured folder: each in a folder of its own, the
/// oldest removed beyond the number kept.
#[test]
fn backups_in_the_configured_folder_keep_the_newest() {
    let backups = tempfile::tempdir().unwrap();
    let db = open_with(|c| {
        c.storage.backup_directory = Some(backups.path().to_path_buf());
        c.storage.backup_keep = 2;
    });
    dim(&db, "A", "a b", "");
    dim(&db, "M", "v", "");
    cube(&db, "C", &["A", "M"]);
    let mut lsns = Vec::new();
    for n in 1..=3 {
        put(&db, "C", &["a", "v"], f64::from(n));
        lsns.push(db.backup().unwrap().lsn);
    }
    let kept = db.backups().unwrap();
    assert_eq!(kept.iter().map(|(_, m)| m.lsn).collect::<Vec<_>>(), lsns[1..].to_vec());
    for (path, m) in &kept {
        assert!(path.starts_with(backups.path().join("R")));
        assert_eq!(m.database, "R");
    }
    let newest = open_at(&kept[1].0);
    assert_eq!(num(&newest, "C", &["a", "v"]), 3.0);
    // Without a configured folder, no backup.
    let other = open();
    assert!(other.backup().unwrap_err().to_string().contains("BackupDirectory"));
}

/// Every file under a folder that holds `bytes`.
fn files_holding(dir: &Path, bytes: &[u8]) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                todo.push(p);
            } else if std::fs::read(&p).is_ok_and(|b| b.windows(bytes.len()).any(|w| w == bytes)) {
                out.push(p);
            }
        }
    }
    out
}

/// A value cleared and a value written over stay in a run file the latest
/// checkpoint still refers to; a purge leaves neither anywhere in the data
/// folder, and the database opens again with what it held.
#[test]
fn a_purge_leaves_no_deleted_value_in_the_data_folder() {
    let db = counters();
    // (No decimal form of ten places or fewer: stored as plain f64s, which
    // a search finds.)
    let (cleared, over) = (1e5 / 3.0, 2e5 / 3.0);
    put(&db, "C", &["a", "v"], cleared);
    put(&db, "C", &["b", "v"], over);
    put(&db, "C", &["c", "v"], 5.0);
    // (Sorted into a run, which the checkpoint writes into a run file.)
    for c in db.model().cubes() {
        c.compact_now();
    }
    db.checkpoint().unwrap();
    put(&db, "C", &["a", "v"], 0.0);
    put(&db, "C", &["b", "v"], 2.0);
    db.checkpoint().unwrap();
    let dir = db.dir.path().to_path_buf();
    for v in [cleared, over] {
        assert!(
            !files_holding(&dir, &v.to_le_bytes()).is_empty(),
            "{v} is not on disk before the purge: the test shows nothing"
        );
    }
    let report = db.purge_deleted().unwrap();
    assert!(report.left.is_empty(), "left: {:?}", report.left);
    assert!(report.cubes >= 1 && report.removed >= 1, "{report:?}");
    for v in [cleared, over] {
        assert_eq!(files_holding(&dir, &v.to_le_bytes()), Vec::<std::path::PathBuf>::new(), "{v} is still on disk");
    }
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
    assert_eq!(num(&db, "C", &["b", "v"]), 2.0);
    let db = db.reopen();
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
    assert_eq!(num(&db, "C", &["b", "v"]), 2.0);
    assert_eq!(num(&db, "C", &["c", "v"]), 5.0);
}
