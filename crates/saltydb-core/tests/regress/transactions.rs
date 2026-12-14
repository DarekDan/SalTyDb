//! Transactions: what they see, what others see of them, what a failure or
//! a drop leaves, and how they meet model changes and each other.

use std::time::Duration;

use saltydb_core::{Op, Transaction};

use crate::*;

fn tx_put(tx: &mut Transaction<'_>, at: &[&str], v: f64) -> saltydb_core::Result<()> {
    let model = tx.model();
    let coords = model.resolve(model.cube("C").unwrap(), &specs(at)).unwrap();
    tx.write_one("C", coords, CellValue::Number(v), false)
}

fn tx_num(tx: &Transaction<'_>, at: &[&str]) -> f64 {
    let model = tx.model();
    let c = model.cube("C").unwrap();
    tx.read_cell(c, &model.resolve(c, &specs(at)).unwrap()).unwrap().as_number().unwrap()
}

/// A transaction that is dropped leaves nothing, and frees its cube.
#[test]
fn a_dropped_transaction_leaves_nothing() {
    let db = small();
    {
        let mut tx = db.begin();
        tx_put(&mut tx, &["a", "v"], 5.0).unwrap();
        tx.execute(vec![Op::CreateDimension { name: "New".into() }]).unwrap();
    }
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
    assert!(db.model().dimension("New").is_err());
    put(&db, "C", &["a", "v"], 1.0);
}

/// A transaction that wrote nothing commits without a log record.
#[test]
fn an_empty_transaction_writes_no_record() {
    let db = small();
    let before = db.last_lsn();
    db.begin().commit().unwrap();
    assert_eq!(db.last_lsn(), before);
}

/// An operation that fails inside a transaction leaves what came before it;
/// the transaction may still commit that.
#[test]
fn a_failed_operation_leaves_the_transaction_usable() {
    let db = small();
    let mut tx = db.begin();
    tx_put(&mut tx, &["a", "v"], 5.0).unwrap();
    refused(tx.execute(vec![Op::DeleteCube { name: "Nope".into() }]));
    tx_put(&mut tx, &["b", "v"], 6.0).unwrap();
    tx.commit().unwrap();
    assert_eq!(num(&db, "C", &["Tot", "v"]), 11.0);
}

/// What a transaction builds it can use at once: a dimension, a cube over
/// it, cells, totals and rules; others see it all at the commit.
#[test]
fn a_transaction_uses_what_it_builds() {
    let db = small();
    let mut tx = db.begin();
    let mut ops = vec![Op::CreateDimension { name: "Z".into() }];
    ops.extend(elements("Z", "", "T:C x y", "T>x T>y*3"));
    ops.push(Op::CreateCube { name: "K".into(), dimensions: vec!["Z".into(), "M".into()] });
    ops.push(Op::SetRules { cube: "K".into(), rules: Some("['w'] = N: ['v'] * 2;".into()) });
    tx.execute(ops).unwrap();
    let model = tx.model();
    let k = model.cube("K").unwrap();
    let at = |names: &[&str]| model.resolve(k, &specs(names)).unwrap();
    tx.write_one("K", at(&["y", "v"]), CellValue::Number(5.0), false).unwrap();
    let model = tx.model();
    let k = model.cube("K").unwrap();
    let read = |names: &[&str]| tx.read_cell(k, &model.resolve(k, &specs(names)).unwrap()).unwrap();
    // 5 x 2 x 3
    assert_eq!(read(&["T", "w"]), CellValue::Number(30.0));
    assert!(db.model().cube("K").is_err());
    tx.commit().unwrap();
    assert_eq!(num(&db, "K", &["T", "w"]), 30.0);
}

/// Deleting a cube and making it again inside one transaction empties it.
#[test]
fn a_cube_made_again_in_one_transaction_is_empty() {
    let db = small();
    put(&db, "C", &["a", "v"], 5.0);
    let mut tx = db.begin();
    tx.execute(vec![
        Op::DeleteCube { name: "C".into() },
        Op::CreateCube { name: "C".into(), dimensions: vec!["M".into(), "A".into()] },
    ])
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(num(&db, "C", &["v", "a"]), 0.0);
    assert_eq!(db.model().cube("C").unwrap().dimensions(), ["M", "A"]);
}

/// Two transactions write two cubes at the same time; both commit, in
/// either order.
#[test]
fn transactions_of_two_cubes_do_not_wait() {
    let db = small();
    cube(&db, "D", &["A", "M"]);
    let mut one = db.begin();
    tx_put(&mut one, &["a", "v"], 1.0).unwrap();
    let mut two = db.begin();
    two.write_one("D", ids(&db, "D", &["a", "v"]), CellValue::Number(2.0), false).unwrap();
    two.commit().unwrap();
    one.commit().unwrap();
    assert_eq!((num(&db, "C", &["a", "v"]), num(&db, "D", &["a", "v"])), (1.0, 2.0));
}

/// A writer of a cube a transaction owns waits for it and then writes:
/// the last to commit stands.
#[test]
fn a_writer_waits_for_the_owner_of_the_cube() {
    let db = small();
    let mut tx = db.begin();
    tx_put(&mut tx, &["a", "v"], 1.0).unwrap();
    let other = db.db.clone();
    let writer = std::thread::spawn(move || {
        put(&other, "C", &["a", "v"], 2.0);
    });
    std::thread::sleep(Duration::from_millis(50));
    assert!(!writer.is_finished(), "it did not wait");
    tx.commit().unwrap();
    writer.join().unwrap();
    assert_eq!(num(&db, "C", &["a", "v"]), 2.0);
}

/// Cells written before and after a structure change in one transaction,
/// the elements they name moved by it.
#[test]
fn cells_before_and_after_a_structure_change() {
    let db = small();
    let mut tx = db.begin();
    tx_put(&mut tx, &["a", "v"], 1.0).unwrap();
    tx.execute(vec![delete("A", "", "b"), add("A", "", "d", ElementType::Numeric), edge("A", "", "Tot", "d", 10.0)])
        .unwrap();
    tx_put(&mut tx, &["d", "v"], 2.0).unwrap();
    // 1 + 2 x 10
    assert_eq!(tx_num(&tx, &["Tot", "v"]), 21.0);
    tx.commit().unwrap();
    assert_eq!(num(&db, "C", &["Tot", "v"]), 21.0);
}

/// A cell written and its element deleted in one transaction: no cell.
#[test]
fn a_cell_of_an_element_deleted_later_is_no_cell() {
    let db = small();
    let mut tx = db.begin();
    tx_put(&mut tx, &["a", "v"], 1.0).unwrap();
    tx_put(&mut tx, &["b", "v"], 2.0).unwrap();
    tx.execute(vec![delete("A", "", "a")]).unwrap();
    assert_eq!(tx_num(&tx, &["Tot", "v"]), 2.0);
    tx.commit().unwrap();
    assert_eq!(db.model().cube("C").unwrap().stored_cells(), (1, 0));
}

/// A transaction adds an element and writes, increments and annotates its
/// cells; another writer adds an element to the same dimension meanwhile,
/// which takes the id the transaction's element had. The commit, staged
/// again on the changed model, leaves every cell and the annotation at the
/// transaction's element and none at the other, live and from the log.
/// (They landed at the other element: the addresses were ids of the
/// transaction's model.)
#[test]
fn a_transactions_cells_follow_its_element_past_one_added_meanwhile() {
    let db = small();
    let mut tx = db.begin();
    tx.execute(vec![add("A", "", "d", ElementType::Numeric), edge("A", "", "Tot", "d", 1.0)]).unwrap();
    tx_put(&mut tx, &["d", "v"], 4.0).unwrap();
    let model = tx.model();
    let at = |names: &[&str]| model.resolve(model.cube("C").unwrap(), &specs(names)).unwrap();
    tx.write_one("C", at(&["d", "w"]), CellValue::Number(2.0), true).unwrap();
    tx.write_one("C", at(&["d", "s"]), CellValue::String("dee".into()), false).unwrap();
    let note = saltydb_core::annotation::Annotation {
        id: "n".into(),
        cube: "C".into(),
        coords: at(&["d", "v"]),
        text: "on d".into(),
        creator: "u".into(),
        created_ms: 1,
        updated_by: None,
        updated_ms: None,
        extra: Vec::new(),
    };
    tx.execute(vec![Op::SetAnnotation { annotation: note }]).unwrap();
    db.execute(vec![add("A", "", "e", ElementType::Numeric), edge("A", "", "Tot", "e", 1.0)]).unwrap();
    assert_eq!(ids(&db, "C", &["e", "v"]), at(&["d", "v"]), "the other element took the transaction's id");
    tx.commit().unwrap();
    let check = |db: &Db| {
        assert_eq!(
            [num(db, "C", &["d", "v"]), num(db, "C", &["d", "w"]), num(db, "C", &["Tot", "vw"])],
            [4.0, 2.0, 6.0]
        );
        assert_eq!([num(db, "C", &["e", "v"]), num(db, "C", &["e", "w"])], [0.0, 0.0]);
        assert_eq!((text(db, "C", &["d", "s"]), text(db, "C", &["e", "s"])), ("dee".to_string(), String::new()));
        let model = db.model();
        let found = model.annotations().get("n").expect("the annotation").coords.clone();
        assert_eq!(found, ids(db, "C", &["d", "v"]));
    };
    check(&db);
    let db = db.reopen();
    check(&db);
    assert_eq!(db.model().annotations().get("n").unwrap().text, "on d");
}

/// Cells a transaction wrote to an element another writer deleted
/// meanwhile are left out at its commit (as the delete would have purged
/// them had the transaction committed first); its other cells commit, and
/// an element of that name added later starts empty, live and from the
/// log. (The commit failed whole, naming the element by its id.)
#[test]
fn a_transactions_cells_of_an_element_deleted_meanwhile_are_left_out() {
    for model_change in [false, true] {
        let db = small();
        let mut tx = db.begin();
        tx_put(&mut tx, &["a", "v"], 1.0).unwrap();
        tx_put(&mut tx, &["b", "v"], 2.0).unwrap();
        tx_put(&mut tx, &["b", "w"], 3.0).unwrap();
        if model_change {
            tx.execute(vec![add("A", "", "d", ElementType::Numeric)]).unwrap();
        }
        db.execute(vec![delete("A", "", "b")]).unwrap();
        tx.commit().unwrap_or_else(|e| panic!("model change {model_change}: {e}"));
        let check = |db: &Db| {
            assert_eq!([num(db, "C", &["a", "v"]), num(db, "C", &["Tot", "vw"])], [1.0, 1.0], "{model_change}");
            assert_eq!(db.model().cube("C").unwrap().stored_cells(), (1, 0), "{model_change}");
        };
        check(&db);
        let db = db.reopen();
        check(&db);
        db.execute(vec![add("A", "", "b", ElementType::Numeric)]).unwrap();
        assert_eq!(num(&db, "C", &["b", "v"]), 0.0);
    }
}

/// A transaction's holds follow the elements they named as its cells do:
/// a hold of an element it added stays at that element where another
/// writer added one to the same dimension meanwhile, and a hold of an
/// element deleted meanwhile is left out while the rest commits, live and
/// from the log. (The first held the other writer's element; the second
/// failed the commit whole.)
#[test]
fn a_transactions_holds_follow_its_elements() {
    use saltydb_core::spread::{HoldAction, HoldChange};
    let db = small();
    let mut tx = db.begin();
    tx.execute(vec![add("A", "", "d", ElementType::Numeric), edge("A", "", "Tot", "d", 1.0)]).unwrap();
    let model = tx.model();
    let at = |names: &[&str]| model.resolve(model.cube("C").unwrap(), &specs(names)).unwrap();
    let cells = vec![at(&["d", "v"]), at(&["a", "v"]), at(&["b", "v"])];
    tx.execute(vec![Op::SetHolds {
        user: "ann".into(),
        cube: "C".into(),
        change: HoldChange { action: HoldAction::Hold, cells },
    }])
    .unwrap();
    db.execute(vec![add("A", "", "e", ElementType::Numeric), delete("A", "", "b")]).unwrap();
    assert_eq!(ids(&db, "C", &["e", "v"]), at(&["d", "v"]), "the other element took the transaction's id");
    tx.commit().unwrap();
    let check = |db: &Db| {
        let mut held: Vec<Vec<saltydb_core::ElementId>> =
            db.model().holds("ann", "C").expect("the holds").leaves.iter().cloned().collect();
        held.sort();
        let mut want = vec![ids(db, "C", &["d", "v"]), ids(db, "C", &["a", "v"])];
        want.sort();
        assert_eq!(held, want);
    };
    check(&db);
    let db = db.reopen();
    check(&db);
}

/// A write that names an element that is gone is refused with the
/// element's name and dimension, not its place in the dimension.
#[test]
fn a_write_to_a_deleted_element_names_it() {
    let db = small();
    let at = ids(&db, "C", &["b", "v"]);
    db.execute(vec![delete("A", "", "b")]).unwrap();
    let e = refused(db.execute(vec![Op::WriteCells {
        cube: "C".into(),
        cells: vec![saltydb_core::CellWrite { coords: at, value: CellValue::Number(1.0) }],
    }]));
    assert!(e.to_string().contains("'A:b'"), "{e}");
}

/// Increments from many threads all land: 8 x 50 x 1.
#[test]
fn increments_from_many_threads_all_land() {
    let db = small();
    let at = ids(&db, "C", &["a", "v"]);
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (db, at) = (db.db.clone(), at.clone());
            std::thread::spawn(move || {
                for _ in 0..50 {
                    let mut tx = db.begin();
                    tx.write_one("C", at.clone(), CellValue::Number(1.0), true).unwrap();
                    tx.commit().unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(num(&db, "C", &["a", "v"]), 400.0);
}

/// A read-modify-write under the cube's lock loses no update: 4 x 25.
#[test]
fn read_modify_write_under_the_cubes_lock() {
    let db = small();
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let db = db.db.clone();
            std::thread::spawn(move || {
                for _ in 0..25 {
                    let mut tx = db.begin();
                    tx.lock_cube("C").unwrap();
                    let v = tx_num(&tx, &["a", "v"]);
                    tx_put(&mut tx, &["a", "v"], v + 1.0).unwrap();
                    tx.commit().unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(num(&db, "C", &["a", "v"]), 100.0);
}

/// A named lock keeps transactions of one name apart, not others.
#[test]
fn a_named_lock_is_its_names_alone() {
    let db = small();
    let mut one = db.begin();
    one.lock_name("nightly").unwrap();
    let mut two = db.begin();
    two.lock_name("other").unwrap();
    two.commit().unwrap();
    let other = db.db.clone();
    let waiting = std::thread::spawn(move || {
        let mut tx = other.begin();
        tx.lock_name("NIGHTLY").unwrap();
        tx.commit().unwrap();
    });
    std::thread::sleep(Duration::from_millis(50));
    assert!(!waiting.is_finished());
    drop(one);
    waiting.join().unwrap();
}

/// A writer that waits past the limit gives up with an error that names
/// the cube; the owner is not disturbed.
#[test]
fn a_wait_past_the_limit_gives_up() {
    let db = open_with(|c| c.engine.lock_wait_seconds = 1);
    dim(&db, "A", "a", "");
    dim(&db, "M", "v", "");
    cube(&db, "C", &["A", "M"]);
    let mut tx = db.begin();
    tx_put(&mut tx, &["a", "v"], 1.0).unwrap();
    let other = db.db.clone();
    let e = std::thread::spawn(move || other.write_cell("C", &specs(&["a", "v"]), 2.0).unwrap_err().to_string())
        .join()
        .unwrap();
    assert!(e.contains("Timed out") && e.contains("'C'"), "{e}");
    tx.commit().unwrap();
    assert_eq!(num(&db, "C", &["a", "v"]), 1.0);
}

/// Model changes of others go on while a transaction holds a cube; an
/// element they add is usable by the transaction's successor.
#[test]
fn model_changes_go_on_beside_a_transaction() {
    let db = small();
    let mut tx = db.begin();
    tx_put(&mut tx, &["a", "v"], 1.0).unwrap();
    db.execute(vec![Op::CreateDimension { name: "Beside".into() }]).unwrap();
    assert!(db.model().dimension("Beside").is_ok());
    tx.commit().unwrap();
    assert_eq!(num(&db, "C", &["a", "v"]), 1.0);
}

/// Nine good writes and one of a cube that is not there: none of them stays.
#[test]
fn an_error_leaves_no_part_of_the_transaction() {
    let db = small();
    let mut tx = db.begin();
    for i in 0..9 {
        tx_put(&mut tx, &["a", "v"], f64::from(i)).unwrap();
    }
    assert!(tx.write_one("Nope", vec![0, 0], CellValue::Number(1.0), false).is_err());
    drop(tx);
    assert_eq!(db.model().cube("C").unwrap().stored_cells(), (0, 0));
}

/// The sequence number grows with every commit and never with a refusal.
#[test]
fn sequence_numbers_grow_with_commits_only() {
    let db = small();
    let a = db.write_cell("C", &specs(&["a", "v"]), 1.0).unwrap();
    assert!(db.write_cell("C", &specs(&["Tot", "v"]), 1.0).is_err());
    let b = db.write_cell("C", &specs(&["a", "v"]), 2.0).unwrap();
    assert!(b > a);
}

/// Elements deleted one after another in a transaction take their cells
/// with them, numbers and texts, at whichever position of the cube; cells
/// written between two deletions stay, those of an element put back
/// included, and the log gives the same when replayed.
#[test]
fn deletions_with_writes_between_them() {
    let db = open();
    dim(&db, "A", "a b c d e", "");
    dim(&db, "M", "u v t:S", "");
    cube(&db, "C", &["A", "M"]);
    for (i, e) in ["a", "b", "c", "d", "e"].iter().enumerate() {
        put(&db, "C", &[e, "u"], i as f64 + 1.0);
        put(&db, "C", &[e, "v"], 10.0);
        put_s(&db, "C", &[e, "t"], e);
    }
    let write = |tx: &saltydb_core::Transaction<'_>, at: &[&str], v: f64| {
        let coords = tx.model().resolve(tx.model().cube("C").unwrap(), &specs(at)).unwrap();
        Op::WriteCells {
            cube: "C".into(),
            cells: vec![saltydb_core::CellWrite { coords, value: CellValue::Number(v) }],
        }
    };
    let mut tx = db.begin();
    let op = write(&tx, &["a", "u"], 100.0);
    tx.execute(vec![op]).unwrap();
    tx.execute(vec![delete("A", "", "a"), delete("A", "", "b"), delete("M", "", "v")]).unwrap();
    tx.execute(vec![add("A", "", "a", ElementType::Numeric)]).unwrap();
    let op = write(&tx, &["a", "u"], 5.0);
    tx.execute(vec![op]).unwrap();
    tx.execute(vec![delete("A", "", "c")]).unwrap();
    tx.commit().unwrap();
    let check = |db: &Database| {
        assert_eq!(num(db, "C", &["a", "u"]), 5.0);
        assert_eq!(text(db, "C", &["a", "t"]), "");
        assert_eq!((num(db, "C", &["d", "u"]), num(db, "C", &["e", "u"])), (4.0, 5.0));
        assert_eq!((text(db, "C", &["d", "t"]), text(db, "C", &["e", "t"])), ("d".into(), "e".into()));
        assert_eq!(db.model().cube("C").unwrap().stored_cells(), (3, 2));
    };
    check(&db);
    let db = db.reopen();
    check(&db);
}
