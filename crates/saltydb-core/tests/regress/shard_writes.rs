//! Cell writes as the leader of a shard takes them and a node applies them,
//! beside what changes their cube meanwhile: an owner, a move to another
//! shard, the catalog. What a writer is told was written is written, and
//! what is not written is not acknowledged.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use saltydb_core::{CellWrite, Op};

use crate::*;

/// Two shards, the small model with cube `C` on shard 0 and a second cube
/// `D` beside it, and a short wait for a cube that is owned.
fn sharded() -> Db {
    let db = open_with(|c| {
        c.sharding.shards = 2;
        c.engine.lock_wait_seconds = 1;
    });
    dim(&db, "A", "Tot:C a b c", "Tot>a Tot>b Tot>c*-1");
    dim(&db, "M", "v w s:S vw:C", "vw>v vw>w");
    for name in ["C", "D"] {
        db.execute(vec![
            Op::CreateCube { name: name.into(), dimensions: vec!["A".into(), "M".into()] },
            Op::AssignShard { cube: name.into(), shard: 0 },
        ])
        .unwrap();
    }
    db
}

fn set(db: &Database, cube: &str, at: &[&str], v: f64) -> Op {
    Op::WriteCells {
        cube: cube.into(),
        cells: vec![CellWrite { coords: ids(db, cube, at), value: CellValue::Number(v) }],
    }
}

fn add_to(db: &Database, cube: &str, at: &[&str], v: f64) -> Op {
    Op::IncrementCells {
        cube: cube.into(),
        cells: vec![CellWrite { coords: ids(db, cube, at), value: CellValue::Number(v) }],
    }
}

/// The cube goes to the other shard, as a move leaves it there: another
/// cube object, on shard 1.
fn to_shard_1(db: &Database, cube: &str) {
    db.execute(vec![Op::AssignShard { cube: cube.into(), shard: 1 }]).unwrap();
    assert_eq!(db.model().cube(cube).unwrap().shard(), 1);
}

/// Applies a write taken for shard 0 as its next entry.
fn apply(db: &Database, write: &saltydb_core::ShardWrite, ops: &[Op]) -> saltydb_core::Result<u64> {
    let lsn = db.applied_lsn(Some(0)) + 1;
    db.apply_shard_entry(0, lsn, saltydb_core::time::now_us(), write, ops).unwrap()
}

/// A write that waits for a cube's owner looks the cube up again when the
/// owner lets go: a move that owned the cube has put it on another shard by
/// then, and the write is not taken for the shard it left.
#[test]
fn a_write_that_waited_for_an_owner_finds_the_cube_moved() {
    let db = sharded();
    let owned = db.model().cube("C").unwrap().clone();
    db.own_cube(&owned, 7, Duration::from_secs(1), None).unwrap();
    let ops = vec![set(&db, "C", &["a", "v"], 5.0)];
    std::thread::scope(|s| {
        let waiting = s.spawn(|| db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).map(|_| ()));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!waiting.is_finished(), "the write did not wait for the owner");
        to_shard_1(&db, "C");
        db.release_cube(&owned, 7);
        let e = refused(waiting.join().unwrap());
        assert!(e.to_string().contains("moved to another shard"), "{e}");
    });
}

/// The same with the owner still there when the wait is looked at again (a
/// move that takes longer than a slice of the wait).
#[test]
fn a_write_waiting_for_an_owner_that_stays_finds_the_cube_moved() {
    let db = sharded();
    let owned = db.model().cube("C").unwrap().clone();
    db.own_cube(&owned, 7, Duration::from_secs(1), None).unwrap();
    let ops = vec![set(&db, "C", &["a", "v"], 5.0)];
    std::thread::scope(|s| {
        let waiting = s.spawn(|| db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).map(|_| ()));
        to_shard_1(&db, "C");
        // (The old cube stays owned: the write finds the cube elsewhere.)
        let e = refused(waiting.join().unwrap());
        assert!(e.to_string().contains("moved to another shard"), "{e}");
    });
    db.release_cube(&owned, 7);
}

/// A write for a cube that is owned waits, and gives up after the wait the
/// configuration sets; the owner's own writes are taken at once.
#[test]
fn only_the_owner_writes_a_cube_that_is_owned() {
    let db = sharded();
    let c = db.model().cube("C").unwrap().clone();
    db.own_cube(&c, 7, Duration::from_secs(1), None).unwrap();
    let ops = vec![set(&db, "C", &["a", "v"], 5.0)];
    let began = Instant::now();
    assert!(matches!(
        db.prepare_shard(0, &ops, &saltydb_core::Holder::default()),
        Err(saltydb_core::Error::LockTimeout(_))
    ));
    assert!(began.elapsed() >= Duration::from_millis(900), "{:?}", began.elapsed());
    let (write, accepted) = db.prepare_shard(0, &ops, &saltydb_core::Holder { tx: 7, owns: vec![] }).unwrap();
    apply(&db, &write, &ops).unwrap();
    drop(accepted);
    assert_eq!(num(&db, "C", &["a", "v"]), 5.0);
    db.release_cube(&c, 7);
    db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).unwrap();
}

/// A transaction that comes to own a cube waits for the writes the leader
/// has taken for it and not applied yet: what it reads of the cube from
/// there has them. No write is taken meanwhile.
#[test]
fn a_new_owner_waits_for_the_writes_on_their_way() {
    let db = sharded();
    let c = db.model().cube("C").unwrap().clone();
    let ops = vec![set(&db, "C", &["a", "v"], 5.0)];
    let (write, accepted) = db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).unwrap();
    let owns = AtomicBool::new(false);
    std::thread::scope(|s| {
        let owner = s.spawn(|| {
            let r = db.own_cube(&c, 9, Duration::from_secs(5), None);
            owns.store(true, Ordering::Release);
            r
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(!owns.load(Ordering::Acquire), "the cube was owned with a write on its way");
        // (Not taken either: the owner to be is ahead of it.)
        assert!(db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).is_err());
        apply(&db, &write, &ops).unwrap();
        assert!(!owns.load(Ordering::Acquire), "the write's writer had not been answered");
        drop(accepted);
        owner.join().unwrap().unwrap();
    });
    assert_eq!(num(&db, "C", &["a", "v"]), 5.0);
    db.release_cube(&c, 9);
}

/// An owner to be that gives up waiting for the writes on their way lets
/// go of the cube: writers are not held off by nobody.
#[test]
fn an_owner_that_gives_up_waiting_lets_go() {
    let db = sharded();
    let c = db.model().cube("C").unwrap().clone();
    let ops = vec![set(&db, "C", &["a", "v"], 5.0)];
    let (_write, accepted) = db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).unwrap();
    assert!(matches!(db.own_cube(&c, 9, Duration::from_millis(200), None), Err(saltydb_core::Error::LockTimeout(_))));
    let began = Instant::now();
    let (_w, second) = db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).unwrap();
    assert!(began.elapsed() < Duration::from_millis(500), "{:?}", began.elapsed());
    drop((accepted, second));
    // (Nothing on its way now: owned at once.)
    db.own_cube(&c, 9, Duration::from_millis(200), None).unwrap();
}

/// A write that is refused, or whose writer goes away, is not counted as
/// on its way for ever.
#[test]
fn writes_that_fail_are_not_left_on_their_way() {
    let db = sharded();
    let c = db.model().cube("C").unwrap().clone();
    // (To a total: refused when it is checked, after `C` was taken.)
    let ops = vec![set(&db, "C", &["a", "v"], 1.0), set(&db, "D", &["Tot", "v"], 1.0)];
    assert!(db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).is_err());
    db.own_cube(&c, 9, Duration::from_millis(200), None).unwrap();
    db.release_cube(&c, 9);
}

/// A cube is kept for its owner only while it is the owner's: not after
/// its lease lapsed, not for another transaction, not for none. Taking it
/// again would succeed in each of these cases.
#[test]
fn a_cube_is_kept_only_for_who_owns_it() {
    let db = sharded();
    let c = db.model().cube("C").unwrap().clone();
    let lease = Duration::from_millis(300);
    refused(db.renew_cube(&c, 7, lease));
    db.own_cube(&c, 7, Duration::ZERO, Some(lease)).unwrap();
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(120));
        db.renew_cube(&c, 7, lease).unwrap();
    }
    refused(db.renew_cube(&c, 8, lease));
    refused(db.renew_cube(&c, 0, lease));
    std::thread::sleep(Duration::from_millis(400));
    // Lapsed: a writer is let in, and the owner that was is told so.
    let ops = vec![set(&db, "C", &["a", "v"], 5.0)];
    db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).unwrap();
    refused(db.renew_cube(&c, 7, lease));
    // Another owner since: the same.
    db.own_cube(&c, 8, Duration::from_secs(1), Some(lease)).unwrap();
    refused(db.renew_cube(&c, 7, lease));
    db.renew_cube(&c, 8, lease).unwrap();
}

/// A write whose cube left the shard between its being taken and its being
/// applied is refused, with nothing written: its writer writes it again
/// where the cube is. (It was acknowledged with its cells dropped.)
#[test]
fn a_write_applied_after_its_cube_left_is_refused() {
    let db = sharded();
    let ops = vec![set(&db, "C", &["a", "v"], 5.0)];
    let (write, accepted) = db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).unwrap();
    drop(accepted);
    to_shard_1(&db, "C");
    let e = refused(apply(&db, &write, &ops));
    assert!(e.to_string().contains("moved to another shard"), "{e}");
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
}

/// The same for a write of several cubes of which one left. Where the
/// write only sets cells it is to be written again whole (the cells of the
/// cubes that stayed are set to the same again); where it adds to cells of
/// a cube that stayed, it is not: the writer is told what was written.
#[test]
fn a_write_of_several_cubes_of_which_one_left() {
    let db = sharded();
    let sets = vec![set(&db, "D", &["a", "v"], 3.0), set(&db, "C", &["a", "v"], 5.0)];
    let adds = vec![add_to(&db, "D", &["b", "v"], 2.0), set(&db, "C", &["a", "v"], 5.0)];
    let only_left = vec![add_to(&db, "C", &["b", "v"], 2.0)];
    let taken: Vec<_> = [&sets, &adds, &only_left]
        .iter()
        .map(|ops| db.prepare_shard(0, ops, &saltydb_core::Holder::default()).unwrap().0)
        .collect();
    to_shard_1(&db, "C");
    let e = refused(apply(&db, &taken[0], &sets));
    assert!(e.to_string().contains("moved to another shard"), "{e}");
    assert_eq!(num(&db, "D", &["a", "v"]), 3.0);
    let e = refused(apply(&db, &taken[1], &adds));
    assert!(!e.to_string().contains("moved to another shard"), "{e}");
    assert!(e.to_string().contains("left the shard"), "{e}");
    assert_eq!(num(&db, "D", &["b", "v"]), 2.0);
    // (Nothing of it applied: to be written again, increments and all.)
    let e = refused(apply(&db, &taken[2], &only_left));
    assert!(e.to_string().contains("moved to another shard"), "{e}");
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
    assert_eq!(num(&db, "C", &["b", "v"]), 0.0);
}

/// A write whose cube was deleted, or deleted and made again, before it was
/// applied writes nothing and fails nothing: it is a write made before the
/// deletion. The cube made again does not get it.
#[test]
fn a_write_applied_after_its_cube_was_deleted_writes_nothing() {
    let db = sharded();
    let ops = vec![set(&db, "C", &["a", "v"], 5.0)];
    let (first, _) = db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).unwrap();
    let (second, _) = db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).unwrap();
    db.execute(vec![Op::DeleteCube { name: "C".into() }]).unwrap();
    apply(&db, &first, &ops).unwrap();
    // (A cube's incarnation is its creation time, in milliseconds.)
    std::thread::sleep(Duration::from_millis(5));
    db.execute(vec![
        Op::CreateCube { name: "C".into(), dimensions: vec!["A".into(), "M".into()] },
        Op::AssignShard { cube: "C".into(), shard: 0 },
    ])
    .unwrap();
    apply(&db, &second, &ops).unwrap();
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
    // A write taken for the cube as it is now is written.
    let (third, _) = db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).unwrap();
    apply(&db, &third, &ops).unwrap();
    assert_eq!(num(&db, "C", &["a", "v"]), 5.0);
}

/// A cell of an element deleted before the write is applied is left out;
/// the rest of the write is written.
#[test]
fn cells_of_elements_deleted_meanwhile_are_left_out() {
    let db = sharded();
    let ops = vec![Op::WriteCells {
        cube: "C".into(),
        cells: vec![
            CellWrite { coords: ids(&db, "C", &["a", "v"]), value: CellValue::Number(5.0) },
            CellWrite { coords: ids(&db, "C", &["b", "v"]), value: CellValue::Number(6.0) },
        ],
    }];
    let (write, _) = db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).unwrap();
    db.execute(vec![delete("A", "", "a")]).unwrap();
    apply(&db, &write, &ops).unwrap();
    assert_eq!(num(&db, "C", &["b", "v"]), 6.0);
    assert_eq!(num(&db, "C", &["Tot", "v"]), 6.0);
}

/// An entry applied twice (a restart replays the group's log) is applied
/// once: an increment is not added again.
#[test]
fn an_entry_applied_again_is_not_added_again() {
    let db = sharded();
    let ops = vec![add_to(&db, "C", &["a", "v"], 2.0)];
    let (write, _) = db.prepare_shard(0, &ops, &saltydb_core::Holder::default()).unwrap();
    let lsn = db.applied_lsn(Some(0)) + 1;
    for _ in 0..3 {
        db.apply_shard_entry(0, lsn, saltydb_core::time::now_us(), &write, &ops).unwrap().unwrap();
    }
    assert_eq!(num(&db, "C", &["a", "v"]), 2.0);
    let db = db.reopen_with(|c| c.sharding.shards = 2);
    assert_eq!(num(&db, "C", &["a", "v"]), 2.0);
}

/// Waiting for the catalog to reach a record ends when that record is
/// there, whether or not another follows it. (With the record applied
/// between the wait's two looks at the catalog, the wait was for the record
/// after it: the whole time, where none came.)
#[test]
fn a_wait_for_a_catalog_record_ends_with_that_record() {
    let db = sharded();
    let mut longest = Duration::ZERO;
    for i in 0..400u32 {
        let lsn = db.last_lsn() + 1;
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                let began = Instant::now();
                db.await_catalog_for(lsn, Duration::from_secs(4)).unwrap();
                began.elapsed()
            });
            // (At a different moment of the wait each time.)
            for _ in 0..(i % 40) * 50 {
                std::hint::spin_loop();
            }
            let op = Op::CreateDimension { name: format!("W{i}") };
            db.apply_catalog_entry(lsn, saltydb_core::time::now_us(), &[op]).unwrap().unwrap();
            longest = longest.max(waiter.join().unwrap());
        });
    }
    assert!(longest < Duration::from_secs(2), "a wait took {longest:?}");
}

/// The staging cube of a move of `cube` to shard 1, with the cube's cells
/// copied into it: a move as far as its switch. The position of shard 1's
/// log the copy ends at.
fn copied_to_shard_1(db: &Database, cube: &str) -> (String, u64) {
    let staged = format!("{}{cube}", saltydb_core::MOVING_PREFIX);
    db.execute(vec![
        Op::CreateCube { name: staged.clone(), dimensions: vec!["A".into(), "M".into()] },
        Op::AssignShard { cube: staged.clone(), shard: 1 },
    ])
    .unwrap();
    let cells = db.model().cube(cube).unwrap().stored_cells_page(0, 1000).unwrap();
    let pages = db.execute(vec![Op::WriteCells { cube: staged.clone(), cells }]).unwrap();
    (staged, pages)
}

/// A cube moved to another shard has its cells there, takes writes there,
/// and comes back so from the logs and from a checkpoint; its staging cube
/// is gone.
#[test]
fn a_moved_cube_comes_back_where_it_was_moved_to() {
    let db = sharded();
    put(&db, "C", &["a", "v"], 5.0);
    put(&db, "C", &["b", "v"], 7.0);
    put_s(&db, "C", &["a", "s"], "text");
    db.move_cube("C", 1).unwrap();
    put(&db, "C", &["c", "v"], 2.0);
    let check = |db: &Database| {
        let model = db.model();
        assert_eq!(model.cube("C").unwrap().shard(), 1);
        assert!(model.cubes().all(|c| !c.name().starts_with(saltydb_core::MOVING_PREFIX)));
        assert_eq!(num(db, "C", &["a", "v"]), 5.0);
        assert_eq!(num(db, "C", &["Tot", "v"]), 10.0);
        assert_eq!(text(db, "C", &["a", "s"]), "text");
    };
    check(&db);
    let db = db.reopen_with(|c| c.sharding.shards = 2);
    check(&db);
    db.checkpoint().unwrap();
    let db = db.reopen_with(|c| c.sharding.shards = 2);
    check(&db);
    // And back again, with what was written since.
    put(&db, "C", &["a", "v"], 6.0);
    db.move_cube("C", 0).unwrap();
    assert_eq!(db.model().cube("C").unwrap().shard(), 0);
    assert_eq!(num(&db, "C", &["Tot", "v"]), 11.0);
    let db = db.reopen_with(|c| c.sharding.shards = 2);
    assert_eq!(db.model().cube("C").unwrap().shard(), 0);
    assert_eq!(num(&db, "C", &["Tot", "v"]), 11.0);
}

/// A move that stops before its switch (the node running it stopped, its
/// hold on the cube was lost) has moved nothing: the cube is on its old
/// shard with its cells, takes writes there, and comes back so; the next
/// move of the cube clears what the one that stopped left, and moves the
/// cube with what was written in between.
#[test]
fn a_move_cut_short_before_its_switch_moves_nothing() {
    let db = sharded();
    put(&db, "C", &["a", "v"], 5.0);
    put(&db, "C", &["b", "v"], 7.0);
    copied_to_shard_1(&db, "C");
    let check = |db: &Database, a: f64| {
        assert_eq!(db.model().cube("C").unwrap().shard(), 0);
        assert_eq!(num(db, "C", &["a", "v"]), a);
        assert_eq!(num(db, "C", &["Tot", "v"]), a + 7.0);
    };
    check(&db, 5.0);
    put(&db, "C", &["a", "v"], 9.0);
    check(&db, 9.0);
    let db = db.reopen_with(|c| c.sharding.shards = 2);
    check(&db, 9.0);
    db.checkpoint().unwrap();
    let db = db.reopen_with(|c| c.sharding.shards = 2);
    check(&db, 9.0);
    db.move_cube("C", 1).unwrap();
    assert_eq!(db.model().cube("C").unwrap().shard(), 1);
    assert_eq!(num(&db, "C", &["a", "v"]), 9.0);
    assert_eq!(num(&db, "C", &["Tot", "v"]), 16.0);
    assert!(db.model().cubes().all(|c| !c.name().starts_with(saltydb_core::MOVING_PREFIX)));
}

/// The switch is one record: with it the cube is on its new shard with the
/// copied cells; asked for again (its answer was lost) it changes nothing;
/// without a staging cube it is refused and the cube stays as it is.
#[test]
fn the_switch_of_a_move_is_one_record() {
    let db = sharded();
    put(&db, "C", &["a", "v"], 5.0);
    let switch =
        |staged: &str, pages: u64| db.execute(vec![Op::MoveCube { cube: "C".into(), staged: staged.into(), pages }]);
    refused(switch("Moving_~C", 0));
    assert_eq!(db.model().cube("C").unwrap().shard(), 0);
    assert_eq!(num(&db, "C", &["a", "v"]), 5.0);
    let (staged, pages) = copied_to_shard_1(&db, "C");
    switch(&staged, pages).unwrap();
    assert_eq!(db.model().cube("C").unwrap().shard(), 1);
    put(&db, "C", &["b", "v"], 7.0);
    switch(&staged, pages).unwrap();
    assert_eq!(db.model().cube("C").unwrap().shard(), 1);
    assert_eq!(num(&db, "C", &["Tot", "v"]), 12.0);
    db.execute(vec![Op::DeleteCube { name: staged }]).unwrap();
    assert_eq!(num(&db, "C", &["Tot", "v"]), 12.0);
    let db = db.reopen_with(|c| c.sharding.shards = 2);
    assert_eq!(db.model().cube("C").unwrap().shard(), 1);
    assert_eq!(num(&db, "C", &["Tot", "v"]), 12.0);
}

/// A node applies a move's record of the catalog once it has applied the
/// new shard's log as far as the copy goes: the cube is never there with a
/// part of its cells. (The catalog and a shard's log reach a node apart.)
#[test]
fn the_switch_waits_for_the_copy_on_a_node_that_holds_the_shard() {
    let db = sharded();
    put(&db, "C", &["a", "v"], 5.0);
    let staged = format!("{}C", saltydb_core::MOVING_PREFIX);
    db.execute(vec![
        Op::CreateCube { name: staged.clone(), dimensions: vec!["A".into(), "M".into()] },
        Op::AssignShard { cube: staged.clone(), shard: 1 },
    ])
    .unwrap();
    // The copy, taken by the shard's leader and not applied here yet.
    let cells = db.model().cube("C").unwrap().stored_cells_page(0, 1000).unwrap();
    let page = vec![Op::WriteCells { cube: staged.clone(), cells }];
    let (write, _) = db.prepare_shard(1, &page, &saltydb_core::Holder::default()).unwrap();
    let pages = db.applied_lsn(Some(1)) + 1;
    let switch = vec![Op::MoveCube { cube: "C".into(), staged, pages }];
    let lsn = db.last_lsn() + 1;
    let switched = AtomicBool::new(false);
    std::thread::scope(|s| {
        let catalog = s.spawn(|| {
            let r = db.apply_catalog_entry(lsn, saltydb_core::time::now_us(), &switch);
            switched.store(true, Ordering::Release);
            r
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(!switched.load(Ordering::Acquire), "the cube was switched before its copy was here");
        assert_eq!(db.model().cube("C").unwrap().shard(), 0);
        assert_eq!(num(&db, "C", &["a", "v"]), 5.0);
        db.apply_shard_entry(1, pages, saltydb_core::time::now_us(), &write, &page).unwrap().unwrap();
        catalog.join().unwrap().unwrap().unwrap();
    });
    assert_eq!(db.model().cube("C").unwrap().shard(), 1);
    assert_eq!(num(&db, "C", &["a", "v"]), 5.0);
}
