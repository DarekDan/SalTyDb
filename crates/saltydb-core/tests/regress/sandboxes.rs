//! Sandboxes: what they show over the base data, what they store, how they
//! meet structure changes, rules, other sandboxes, processes and recovery.

use saltydb_core::{CellWrite, Op};

use crate::*;

fn make(db: &Database, owner: &str, name: &str) {
    db.execute(vec![Op::CreateSandbox { owner: owner.into(), name: name.into() }]).unwrap();
}

fn write(db: &Database, at: &[&str], value: CellValue) -> saltydb_core::Result<u64> {
    db.execute(vec![Op::SandboxWrite {
        owner: "ann".into(),
        name: "S".into(),
        cube: "C".into(),
        cells: vec![CellWrite { coords: ids(db, "C", at), value }],
    }])
}

fn inside(db: &Database, at: &[&str], v: f64) {
    write(db, at, CellValue::Number(v)).unwrap();
}

/// What sandbox S of ann shows.
fn seen(db: &Database, cube: &str, at: &[&str]) -> CellValue {
    let model = db.model();
    let view = model.sandbox("ann", "S").unwrap().view(&model);
    let c = view.cube(cube).unwrap();
    view.read_cell(c, &view.resolve(c, &specs(at)).unwrap()).unwrap()
}

fn shown(db: &Database, at: &[&str]) -> f64 {
    seen(db, "C", at).as_number().unwrap()
}

/// Sandbox S of ann over the small cube with a, b and c at 1, 2 and 4.
fn boxed() -> Db {
    let db = small();
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "C", &["b", "v"], 2.0);
    put(&db, "C", &["c", "v"], 4.0);
    make(&db, "ann", "S");
    for u in ["ann", "bob", "cy"] {
        db.execute(vec![Op::CreateUser { name: u.into(), friendly_name: None, password_hash: None, enabled: true }])
            .unwrap();
    }
    db
}

/// A cell cleared in the sandbox is empty there: 2 - 4 in place of 1 + 2 - 4.
#[test]
fn a_cell_cleared_inside_hides_the_base() {
    let db = boxed();
    inside(&db, &["a", "v"], 0.0);
    assert_eq!(shown(&db, &["a", "v"]), 0.0);
    assert_eq!(shown(&db, &["Tot", "v"]), -2.0);
    assert_eq!(num(&db, "C", &["Tot", "v"]), -1.0);
    // The base is written: the sandbox still shows its empty cell.
    put(&db, "C", &["a", "v"], 50.0);
    assert_eq!(shown(&db, &["a", "v"]), 0.0);
}

/// A value written back as the base has it is still the sandbox's own.
#[test]
fn a_value_equal_to_the_base_stays_when_the_base_changes() {
    let db = boxed();
    inside(&db, &["a", "v"], 1.0);
    put(&db, "C", &["a", "v"], 9.0);
    assert_eq!(shown(&db, &["a", "v"]), 1.0);
}

/// Text in a sandbox, at a total too.
#[test]
fn text_inside_a_sandbox() {
    let db = boxed();
    put_s(&db, "C", &["a", "s"], "base");
    write(&db, &["Tot", "s"], CellValue::String("inside".into())).unwrap();
    write(&db, &["a", "s"], CellValue::String(String::new())).unwrap();
    assert_eq!(seen(&db, "C", &["Tot", "s"]), CellValue::String("inside".into()));
    assert_eq!(seen(&db, "C", &["a", "s"]), CellValue::String(String::new()));
    assert_eq!(text(&db, "C", &["a", "s"]), "base");
    assert_eq!(text(&db, "C", &["Tot", "s"]), "");
}

/// Many writes of one cell are one change.
#[test]
fn writes_of_one_cell_are_one_change() {
    let db = boxed();
    for i in 0..20 {
        inside(&db, &["a", "v"], f64::from(i));
    }
    let model = db.model();
    let s = model.sandbox("ann", "S").unwrap();
    assert_eq!(s.changed_cells(), 1);
    let changes = s.changes();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].1[0].value, CellValue::Number(19.0));
}

/// Rules read the sandbox's cells, in the cube and through `DB` from
/// another cube that the sandbox did not change.
#[test]
fn rules_of_another_cube_read_the_sandbox() {
    let db = boxed();
    cube(&db, "D", &["A", "M"]);
    rules(&db, "D", "['w'] = N: DB('C', !A, 'v') * 10;");
    inside(&db, &["b", "v"], 7.0);
    // 10 x (1 + 7 - 4)
    assert_eq!(seen(&db, "D", &["Tot", "w"]), CellValue::Number(40.0));
    assert_eq!(num(&db, "D", &["Tot", "w"]), -10.0);
}

/// Two sandboxes of one user do not see each other.
#[test]
fn two_sandboxes_are_apart() {
    let db = boxed();
    make(&db, "ann", "T");
    inside(&db, &["a", "v"], 100.0);
    let model = db.model();
    let view = model.sandbox("ann", "T").unwrap().view(&model);
    let c = view.cube("C").unwrap();
    assert_eq!(view.read_cell(c, &ids(&db, "C", &["a", "v"])).unwrap(), CellValue::Number(1.0));
}

/// Elements added after the sandbox was made are usable in it.
#[test]
fn elements_added_later_are_usable_inside() {
    let db = boxed();
    inside(&db, &["a", "v"], 10.0);
    db.execute(vec![add("A", "", "d", ElementType::Numeric), edge("A", "", "Tot", "d", 1.0)]).unwrap();
    inside(&db, &["d", "v"], 5.0);
    // 10 + 2 - 4 + 5
    assert_eq!(shown(&db, &["Tot", "v"]), 13.0);
}

/// A transaction that only writes into a sandbox, committed after another
/// writer deleted an element it wrote: those cells are left out (as the
/// delete would have purged them) and the rest commits, live and from the
/// log; an element of that name added later is empty inside. (The commit
/// failed whole: the writes were checked against the model as it is,
/// where their transaction's commit of other changes follows them.)
#[test]
fn writes_inside_of_an_element_deleted_meanwhile_are_left_out() {
    let db = boxed();
    let mut tx = db.begin();
    let cells = [(&["a", "v"], 10.0), (&["b", "v"], 20.0)]
        .map(|(at, v)| CellWrite { coords: ids(&db, "C", at), value: CellValue::Number(v) });
    tx.execute(vec![Op::SandboxWrite { owner: "ann".into(), name: "S".into(), cube: "C".into(), cells: cells.into() }])
        .unwrap();
    db.execute(vec![delete("A", "", "b")]).unwrap();
    tx.commit().unwrap();
    let check = |db: &Db| {
        // 10 - 4
        assert_eq!((shown(db, &["a", "v"]), shown(db, &["Tot", "v"])), (10.0, 6.0));
    };
    check(&db);
    let db = db.reopen();
    check(&db);
    db.execute(vec![add("A", "", "b", ElementType::Numeric)]).unwrap();
    assert_eq!(shown(&db, &["b", "v"]), 0.0);
    // Nothing was written: no record.
    let mut tx = db.begin();
    let b = ids(&db, "C", &["b", "v"]);
    let cells = vec![CellWrite { coords: b, value: CellValue::Number(1.0) }];
    tx.execute(vec![Op::SandboxWrite { owner: "ann".into(), name: "S".into(), cube: "C".into(), cells }]).unwrap();
    db.execute(vec![delete("A", "", "b")]).unwrap();
    let last = db.last_lsn();
    tx.commit().unwrap();
    assert_eq!(db.last_lsn(), last);
}

/// An element deleted and put back has no cell in the sandbox either.
#[test]
fn an_element_put_back_is_empty_inside() {
    let db = boxed();
    inside(&db, &["a", "v"], 10.0);
    db.execute(vec![delete("A", "", "a")]).unwrap();
    db.execute(vec![add("A", "", "a", ElementType::Numeric), edge("A", "", "Tot", "a", 1.0)]).unwrap();
    assert_eq!(shown(&db, &["a", "v"]), 0.0);
    assert_eq!(shown(&db, &["Tot", "v"]), -2.0);
}

/// A weight changed in the base changes the sandbox's totals.
#[test]
fn weights_changed_later_count_inside() {
    let db = boxed();
    inside(&db, &["c", "v"], 10.0);
    db.execute(vec![Op::UpdateEdge {
        dimension: "A".into(),
        hierarchy: "A".into(),
        parent: "Tot".into(),
        child: "c".into(),
        weight: 2.0,
    }])
    .unwrap();
    // 1 + 2 + 2 x 10
    assert_eq!(shown(&db, &["Tot", "v"]), 23.0);
}

/// A rule set after a cell was written inside decides there too, and the
/// cell is dropped from the sandbox for good: without the rule again it is
/// the base's, live, from the log and from a checkpoint, whether or not the
/// sandbox was read while the rule was there (memory audit 15: a sandbox
/// keeps its cells once, not the writes beside them). The other cells stay.
#[test]
fn a_cell_a_rule_takes_is_dropped_for_good() {
    for read_between in [true, false] {
        let db = boxed();
        inside(&db, &["a", "w"], 10.0);
        inside(&db, &["b", "v"], 7.0);
        let revision = db.model().sandbox("ann", "S").unwrap().revision();
        rules(&db, "C", "['w'] = N: ['v'] + 100;");
        if read_between {
            assert_eq!(shown(&db, &["a", "w"]), 101.0);
        }
        let s = db.model().sandbox("ann", "S").unwrap().clone();
        assert_eq!((s.changed_cells(), s.revision()), (1, revision + 1));
        db.execute(vec![Op::SetRules { cube: "C".into(), rules: None }]).unwrap();
        let check = |db: &Db| {
            assert_eq!(shown(db, &["a", "w"]), 0.0);
            assert_eq!(shown(db, &["b", "v"]), 7.0);
            assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 1);
        };
        check(&db);
        let db = db.reopen();
        check(&db);
        db.checkpoint().unwrap();
        check(&db.reopen());
    }
}

/// An element that becomes a total drops the sandbox's cells of it for
/// good, as one deleted does: a leaf again, it is empty inside.
#[test]
fn a_cell_of_an_element_made_a_total_is_dropped_for_good() {
    let db = boxed();
    inside(&db, &["a", "v"], 10.0);
    db.execute(vec![add("A", "", "a1", ElementType::Numeric), edge("A", "", "a", "a1", 1.0)]).unwrap();
    assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 0);
    let db = db.reopen();
    assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 0);
}

/// The cells written inside, numbers, texts and cells cleared, read the
/// same through the sandbox, a copy of it, and both after a restart from
/// the log and from a checkpoint; published, the base holds them.
#[test]
fn valid_cells_read_and_publish_as_written() {
    let db = boxed();
    inside(&db, &["a", "v"], 0.0);
    inside(&db, &["b", "w"], 8.0);
    inside(&db, &["b", "w"], 9.0);
    write(&db, &["a", "s"], CellValue::String("t".into())).unwrap();
    write(&db, &["b", "v"], CellValue::String("12".into())).unwrap();
    db.execute(vec![Op::CopySandbox {
        owner: "ann".into(),
        name: "S".into(),
        to_owner: "bob".into(),
        to_name: "S".into(),
    }])
    .unwrap();
    // The copy goes its own way.
    db.execute(vec![Op::SandboxWrite {
        owner: "bob".into(),
        name: "S".into(),
        cube: "C".into(),
        cells: vec![CellWrite { coords: ids(&db, "C", &["c", "v"]), value: CellValue::Number(5.0) }],
    }])
    .unwrap();
    let through = |db: &Db, owner: &str, at: &[&str]| {
        let model = db.model();
        let view = model.sandbox(owner, "S").unwrap().view(&model);
        let c = view.cube("C").unwrap();
        view.read_cell(c, &view.resolve(c, &specs(at)).unwrap()).unwrap()
    };
    let check = |db: &Db| {
        for owner in ["ann", "bob"] {
            assert_eq!(through(db, owner, &["a", "v"]), CellValue::Number(0.0));
            assert_eq!(through(db, owner, &["b", "vw"]), CellValue::Number(21.0));
            assert_eq!(through(db, owner, &["a", "s"]), CellValue::String("t".into()));
        }
        assert_eq!(through(db, "ann", &["Tot", "v"]), CellValue::Number(8.0));
        assert_eq!(through(db, "bob", &["Tot", "v"]), CellValue::Number(7.0));
        assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 4);
        assert_eq!(db.model().sandbox("bob", "S").unwrap().changed_cells(), 5);
    };
    check(&db);
    let db = db.reopen();
    check(&db);
    db.checkpoint().unwrap();
    let db = db.reopen();
    check(&db);
    let ops: Vec<Op> = db
        .model()
        .sandbox("ann", "S")
        .unwrap()
        .changes()
        .into_iter()
        .map(|(cube, cells)| Op::WriteCells { cube, cells })
        .collect();
    db.execute(ops).unwrap();
    assert_eq!(
        (num(&db, "C", &["a", "v"]), num(&db, "C", &["b", "vw"]), num(&db, "C", &["Tot", "v"])),
        (0.0, 21.0, 8.0)
    );
    let model = db.model();
    let c = model.cube("C").unwrap();
    assert_eq!(model.read_cell(c, &ids(&db, "C", &["a", "s"])).unwrap(), CellValue::String("t".into()));
}

/// A database whose users' sandboxes hold at most `most` changed cells
/// together: the small cube, sandboxes S and T of ann and S of bob.
fn limited(most: usize) -> Db {
    let db = open_with(|c| c.max_sandbox_cells_per_user = most);
    dim(&db, "A", "Tot:C a b c", "Tot>a Tot>b Tot>c*-1");
    dim(&db, "M", "v w s:S vw:C", "vw>v vw>w");
    cube(&db, "C", &["A", "M"]);
    make(&db, "ann", "S");
    make(&db, "ann", "T");
    make(&db, "bob", "S");
    db
}

fn into(db: &Database, owner: &str, name: &str, cells: &[[&str; 2]]) -> saltydb_core::Result<u64> {
    db.execute(vec![Op::SandboxWrite {
        owner: owner.into(),
        name: name.into(),
        cube: "C".into(),
        cells: cells
            .iter()
            .map(|at| CellWrite { coords: ids(db, "C", &at[..]), value: CellValue::Number(1.0) })
            .collect(),
    }])
}

fn full(e: saltydb_core::Error) {
    assert!(matches!(e, saltydb_core::Error::SandboxFull(_)), "{e}");
}

/// One user's sandboxes hold at most so many changed cells together: a
/// write that would pass it is refused whole at the boundary and changes
/// nothing; a cell written again counts once; another user, and the same
/// user in another database, have their own; a transaction's write and a
/// copy are held to it too.
#[test]
fn a_users_sandboxes_hold_at_most_so_many_cells() {
    let db = limited(4);
    into(&db, "ann", "S", &[["a", "v"], ["b", "v"], ["a", "v"]]).unwrap();
    into(&db, "ann", "T", &[["c", "v"]]).unwrap();
    // Three held: one more fits, cells held already count nothing.
    full(refused(into(&db, "ann", "T", &[["a", "w"], ["b", "w"]])));
    let ann = |db: &Db| {
        (
            db.model().sandbox("ann", "S").unwrap().changed_cells(),
            db.model().sandbox("ann", "T").unwrap().changed_cells(),
        )
    };
    assert_eq!(ann(&db), (2, 1));
    let revision = db.model().sandbox("ann", "T").unwrap().revision();
    into(&db, "ann", "T", &[["c", "v"], ["a", "w"]]).unwrap();
    assert_eq!(ann(&db), (2, 2));
    full(refused(into(&db, "ann", "S", &[["c", "w"]])));
    assert_eq!(db.model().sandbox("ann", "T").unwrap().revision(), revision + 1);
    // Inside a transaction, as one with another change stages it.
    let mut tx = db.begin();
    let staged = tx.execute(vec![
        Op::SandboxWrite {
            owner: "ann".into(),
            name: "S".into(),
            cube: "C".into(),
            cells: vec![CellWrite { coords: ids(&db, "C", &["c", "w"]), value: CellValue::Number(1.0) }],
        },
        Op::ShareSandbox { owner: "ann".into(), name: "S".into(), users: Vec::new() },
    ]);
    full(refused(staged));
    drop(tx);
    // Bob's are his own; a copy of ann's for him fits his, not hers.
    into(&db, "bob", "S", &[["a", "v"], ["b", "v"], ["c", "v"]]).unwrap();
    let copy = |to_owner: &str, to_name: &str| {
        db.execute(vec![Op::CopySandbox {
            owner: "ann".into(),
            name: "T".into(),
            to_owner: to_owner.into(),
            to_name: to_name.into(),
        }])
    };
    full(refused(copy("ann", "U")));
    full(refused(copy("bob", "U")));
    into(&db, "bob", "S", &[["a", "v"]]).unwrap();
    // Another database: ann's sandboxes there are apart.
    let other = limited(4);
    into(&other, "ann", "S", &[["a", "v"], ["b", "v"], ["c", "v"], ["a", "w"]]).unwrap();
    full(refused(into(&other, "ann", "T", &[["b", "w"]])));
    // No limit: as many as are written.
    let free = limited(0);
    into(&free, "ann", "S", &[["a", "v"], ["b", "v"], ["c", "v"], ["a", "w"], ["b", "w"], ["c", "w"]]).unwrap();
}

/// A transaction's write into a sandbox that names a cell twice counts it
/// once against the limit, as a write outside a transaction does (it was
/// counted twice and refused, so was such a write on a cluster).
#[test]
fn a_cell_named_twice_in_a_transactions_write_counts_once() {
    let db = limited(2);
    let mut tx = db.begin();
    let at = |e: &str| CellWrite { coords: ids(&db, "C", &[e, "v"]), value: CellValue::Number(1.0) };
    tx.execute(vec![Op::SandboxWrite {
        owner: "ann".into(),
        name: "S".into(),
        cube: "C".into(),
        cells: vec![at("a"), at("a"), at("b")],
    }])
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 2);
}

/// What a user's sandboxes hold is counted where it lies: publishing,
/// discarding and deleting a sandbox give its cells back, as does a model
/// change that drops some (a rule now calculates them), and a restart
/// counts what the sandboxes hold again.
#[test]
fn a_users_share_is_given_back_and_counted_again() {
    let db = limited(4);
    let fill = |db: &Db| into(db, "ann", "T", &[["a", "w"], ["b", "w"], ["c", "w"]]);
    into(&db, "ann", "S", &[["a", "v"]]).unwrap();
    fill(&db).unwrap();
    full(refused(into(&db, "ann", "S", &[["b", "v"]])));
    // Restarted, from the log and from a checkpoint: still full.
    let db = db.reopen_with(|c| c.max_sandbox_cells_per_user = 4);
    full(refused(into(&db, "ann", "S", &[["b", "v"]])));
    db.checkpoint().unwrap();
    let db = db.reopen_with(|c| c.max_sandbox_cells_per_user = 4);
    full(refused(into(&db, "ann", "S", &[["b", "v"]])));
    // A rule takes the cells of w: three given back.
    rules(&db, "C", "['w'] = N: 1;");
    into(&db, "ann", "S", &[["b", "v"], ["c", "v"]]).unwrap();
    db.execute(vec![Op::SetRules { cube: "C".into(), rules: None }]).unwrap();
    // Discarded.
    db.execute(vec![Op::DiscardSandbox { owner: "ann".into(), name: "S".into(), at_revision: None }]).unwrap();
    fill(&db).unwrap();
    full(refused(into(&db, "ann", "S", &[["a", "v"], ["b", "v"]])));
    // Deleted.
    db.execute(vec![Op::DeleteSandbox { owner: "ann".into(), name: "T".into() }]).unwrap();
    into(&db, "ann", "S", &[["a", "v"], ["b", "v"], ["c", "v"], ["a", "w"]]).unwrap();
    full(refused(into(&db, "ann", "S", &[["b", "w"]])));
    // Published (written to the base and discarded, as a client does).
    let s = db.model().sandbox("ann", "S").unwrap().clone();
    let mut ops: Vec<Op> = s.changes().into_iter().map(|(cube, cells)| Op::WriteCells { cube, cells }).collect();
    ops.push(Op::DiscardSandbox { owner: "ann".into(), name: "S".into(), at_revision: Some(s.revision()) });
    db.execute(ops).unwrap();
    into(&db, "ann", "S", &[["a", "v"], ["b", "v"], ["c", "v"], ["a", "w"]]).unwrap();
}

/// A sandbox write that is refused changes nothing in it.
#[test]
fn a_refused_write_inside_changes_nothing() {
    let db = boxed();
    refused(write(&db, &["Tot", "v"], CellValue::Number(1.0)));
    refused(write(&db, &["a", "v"], CellValue::String("abc".into())));
    assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 0);
}

/// A sandbox is open to its owner and to whom it is shared with, until it
/// is shared with others instead.
#[test]
fn sharing_opens_and_closes_a_sandbox() {
    let db = boxed();
    let share = |users: &[&str]| {
        db.execute(vec![Op::ShareSandbox {
            owner: "ann".into(),
            name: "S".into(),
            users: users.iter().map(|u| (*u).to_string()).collect(),
        }])
    };
    let open_to = |u: &str| db.model().sandboxes().next().unwrap().open_to(u);
    assert!(open_to("ANN") && !open_to("bob"));
    share(&["bob", "cy"]).unwrap();
    assert!(open_to("Bob") && open_to("cy"));
    share(&["cy"]).unwrap();
    assert!(!open_to("bob") && open_to("cy"));
    share(&[]).unwrap();
    assert!(!open_to("cy") && open_to("ann"));
}

/// A copy to a name that is taken, or of a sandbox that is not there, is
/// refused.
#[test]
fn a_copy_needs_a_source_and_a_free_name() {
    let db = boxed();
    make(&db, "bob", "Taken");
    let copy = |from: &str, to: &str| {
        db.execute(vec![Op::CopySandbox {
            owner: "ann".into(),
            name: from.into(),
            to_owner: "bob".into(),
            to_name: to.into(),
        }])
    };
    refused(copy("S", "taken"));
    refused(copy("Nope", "New"));
    copy("S", "New").unwrap();
    assert!(db.model().sandbox("bob", "new").is_some());
}

/// A sandbox with text, removals and numbers comes back from the log and
/// from a checkpoint, with whom it is shared with.
#[test]
fn a_sandbox_comes_back() {
    let db = boxed();
    inside(&db, &["a", "v"], 0.0);
    inside(&db, &["b", "w"], 8.0);
    write(&db, &["a", "s"], CellValue::String("t".into())).unwrap();
    db.execute(vec![Op::ShareSandbox { owner: "ann".into(), name: "S".into(), users: vec!["bob".into()] }]).unwrap();
    let check = |db: &Db| {
        assert_eq!(shown(db, &["Tot", "v"]), -2.0);
        assert_eq!(shown(db, &["b", "vw"]), 10.0);
        assert_eq!(seen(db, "C", &["a", "s"]), CellValue::String("t".into()));
        assert!(db.model().sandbox("ann", "S").unwrap().open_to("bob"));
        assert_eq!(num(db, "C", &["Tot", "v"]), -1.0);
    };
    let db = db.reopen();
    check(&db);
    db.checkpoint().unwrap();
    check(&db.reopen());
}

/// A query run on the sandbox's view: totals, filters and zero suppression
/// follow the sandbox.
#[test]
fn queries_follow_the_sandbox() {
    let db = boxed();
    inside(&db, &["a", "v"], 0.0);
    inside(&db, &["b", "v"], 30.0);
    let model = db.model();
    let view = model.sandbox("ann", "S").unwrap().view(&model);
    let run = |q: &str| {
        let q = mdx::parse_query(q).unwrap();
        let r = mdx::execute(&view, &q, MdxOptions::default(), &AllowAll).unwrap();
        let mut names = Vec::new();
        for t in r.axes[0].tuples.iter() {
            names.push(t[0].name.to_string());
        }
        names.join(" ")
    };
    assert_eq!(run("SELECT NON EMPTY {[A].[A].[Tot].Children} ON 0 FROM [C] WHERE ([M].[M].[v])"), "b c");
    assert_eq!(run("SELECT {FILTER({[A].[A].[Tot].Children}, [C].([M].[M].[v]) > 10)} ON 0 FROM [C]"), "b");
}

/// Deleting a user's sandbox leaves another user's of the same name.
#[test]
fn a_deleted_sandbox_is_its_owners_alone() {
    let db = boxed();
    make(&db, "bob", "S");
    db.execute(vec![Op::DeleteSandbox { owner: "ann".into(), name: "s".into() }]).unwrap();
    assert!(db.model().sandbox("ann", "S").is_none());
    assert!(db.model().sandbox("bob", "S").is_some());
    refused(db.execute(vec![Op::DeleteSandbox { owner: "ann".into(), name: "S".into() }]));
}

/// Writes into a sandbox go into it in place, beside model changes that
/// copy what it holds (a share staged ahead of the database's gate, a
/// transaction with a write inside and a share): none is lost, and the log
/// and a checkpoint give back the same.
#[test]
fn writes_inside_beside_model_changes_lose_nothing() {
    let db = boxed();
    make(&db, "ann", "T");
    let cells: [[&str; 2]; 4] = [["a", "v"], ["b", "v"], ["c", "v"], ["a", "w"]];
    std::thread::scope(|s| {
        for (t, at) in cells.iter().enumerate() {
            let db = &db;
            s.spawn(move || {
                for i in 1..=40 {
                    inside(db, &at[..], (t * 100 + i) as f64);
                }
            });
        }
        let db = &db;
        s.spawn(move || {
            for i in 0..40 {
                let users = if i % 2 == 0 { vec!["bob".to_string()] } else { Vec::new() };
                db.execute(vec![Op::ShareSandbox { owner: "ann".into(), name: "S".into(), users }]).unwrap();
                db.execute(vec![
                    Op::SandboxWrite {
                        owner: "ann".into(),
                        name: "T".into(),
                        cube: "C".into(),
                        cells: vec![CellWrite {
                            coords: ids(db, "C", &["b", "w"]),
                            value: CellValue::Number(f64::from(i)),
                        }],
                    },
                    Op::ShareSandbox { owner: "ann".into(), name: "T".into(), users: vec!["cy".into()] },
                ])
                .unwrap();
            }
        });
    });
    let check = |db: &Db| {
        assert_eq!(shown(db, &["a", "v"]), 40.0);
        assert_eq!(shown(db, &["b", "v"]), 140.0);
        assert_eq!(shown(db, &["c", "v"]), 240.0);
        assert_eq!(shown(db, &["a", "w"]), 340.0);
        let model = db.model();
        let s = model.sandbox("ann", "S").unwrap();
        assert_eq!((s.revision(), s.changed_cells()), (160, 4));
        assert!(!s.open_to("bob"));
        let t = model.sandbox("ann", "T").unwrap();
        assert_eq!((t.revision(), t.changed_cells()), (40, 1));
        assert!(t.open_to("cy"));
        assert_eq!(t.changes()[0].1[0].value, CellValue::Number(39.0));
        assert_eq!(num(db, "C", &["a", "v"]), 1.0);
    };
    check(&db);
    let db = db.reopen();
    check(&db);
    db.checkpoint().unwrap();
    check(&db.reopen());
}

/// A write inside between a transaction's change to the sandbox and its
/// commit stays (the race with staging ahead of the gate is the test above).
#[test]
fn a_change_staged_before_a_write_inside_keeps_the_write() {
    let db = boxed();
    inside(&db, &["a", "v"], 5.0);
    let mut tx = db.begin();
    tx.execute(vec![Op::ShareSandbox { owner: "ann".into(), name: "S".into(), users: vec!["bob".into()] }]).unwrap();
    inside(&db, &["b", "v"], 7.0);
    tx.commit().unwrap();
    assert_eq!(shown(&db, &["b", "v"]), 7.0);
    assert!(db.model().sandbox("ann", "S").unwrap().open_to("bob"));
    let db = db.reopen();
    assert_eq!(shown(&db, &["b", "v"]), 7.0);
    assert_eq!(db.model().sandbox("ann", "S").unwrap().revision(), 2);
}

/// Cell writes between writes into a sandbox are not tagged with the
/// sandbox's records in the catalog's log: all of both come back from the
/// logs, in their order, without a checkpoint and after one in the middle.
#[test]
fn cell_writes_between_writes_inside_come_back() {
    let db = boxed();
    let both = |db: &Db, from: i32| {
        for i in from..from + 10 {
            inside(db, &["a", "v"], f64::from(i));
            put(db, "C", &["b", "v"], f64::from(i * 2));
            inside(db, &["c", "w"], f64::from(i * 3));
            put(db, "C", &["a", "w"], f64::from(i * 5));
        }
    };
    both(&db, 1);
    let check = |db: &Db, last: i32| {
        assert_eq!(shown(db, &["a", "v"]), f64::from(last));
        assert_eq!(shown(db, &["c", "w"]), f64::from(last * 3));
        assert_eq!(num(db, "C", &["b", "v"]), f64::from(last * 2));
        assert_eq!(num(db, "C", &["a", "w"]), f64::from(last * 5));
        assert_eq!(num(db, "C", &["a", "v"]), 1.0);
        assert_eq!(db.model().sandbox("ann", "S").unwrap().revision(), u64::try_from(last).unwrap() * 2);
    };
    check(&db, 10);
    let db = db.reopen();
    check(&db, 10);
    db.checkpoint().unwrap();
    both(&db, 11);
    check(&db, 20);
    check(&db.reopen(), 20);
}

/// A cell a rule takes only while the data says so (its statement can
/// leave the cell to what is stored: `STET`) is not dropped when a model
/// change is published while the rule takes it: the rule hides it while it
/// takes it, and it is there again once the data says otherwise, live, from
/// the log and from a checkpoint. (It was dropped for good, or not, by
/// what the data said as the model change came: a node that replays the
/// change, or another replica, can see other data then.)
#[test]
fn a_cell_a_rule_takes_only_while_the_data_says_so_stays() {
    let db = boxed();
    rules(&db, "C", "['w'] = N: IF(['v'] = 1, STET, 5);");
    inside(&db, &["a", "w"], 10.0);
    assert_eq!(shown(&db, &["a", "w"]), 10.0);
    put(&db, "C", &["a", "v"], 0.0);
    assert_eq!(shown(&db, &["a", "w"]), 5.0);
    db.execute(vec![add("A", "", "d", ElementType::Numeric)]).unwrap();
    assert_eq!(shown(&db, &["a", "w"]), 5.0);
    // Its changes written to the base meanwhile: refused whole, as a
    // write of the cell is. (A publish would leave the cell out: see
    // `a_publish_leaves_out_the_cells_a_rule_calculates`.)
    let to_base = |db: &Db| {
        let s = db.model().sandbox("ann", "S").unwrap().clone();
        db.execute(s.changes().into_iter().map(|(cube, cells)| Op::WriteCells { cube, cells }).collect())
    };
    refused(to_base(&db));
    put(&db, "C", &["a", "v"], 1.0);
    let check = |db: &Db| {
        assert_eq!(shown(db, &["a", "w"]), 10.0);
        assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 1);
    };
    check(&db);
    let db = db.reopen();
    check(&db);
    db.checkpoint().unwrap();
    let db = db.reopen();
    check(&db);
    publish(&db).unwrap();
    assert_eq!(num(&db, "C", &["a", "w"]), 10.0);
    assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 0);
}

/// Many sandboxes holding many cells are checked side by side when a model
/// change is published (the database's writers wait meanwhile): each drops
/// the cells a rule now takes, as one checked alone does, live and from
/// the log.
#[test]
fn many_sandboxes_of_many_cells_drop_what_a_rule_takes() {
    let db = open();
    let mut ops = Vec::new();
    for d in ["X", "Y"] {
        ops.push(Op::CreateDimension { name: d.into() });
        for i in 0..300 {
            ops.push(add(d, "", &format!("{d}{i}"), ElementType::Numeric));
        }
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["X".into(), "Y".into()] });
    for owner in ["ann", "bob", "cy"] {
        ops.push(Op::CreateSandbox { owner: owner.into(), name: "S".into() });
    }
    db.execute(ops).unwrap();
    let x0 = ids(&db, "Big", &["X0", "Y0"]);
    for owner in ["ann", "bob", "cy"] {
        let cells = (0..300u32)
            .flat_map(|x| (0..300u32).map(move |y| (x, y)))
            .map(|(x, y)| CellWrite { coords: vec![x0[0] + x, x0[1] + y], value: CellValue::Number(1.0) })
            .collect();
        db.execute(vec![Op::SandboxWrite { owner: owner.into(), name: "S".into(), cube: "Big".into(), cells }])
            .unwrap();
    }
    let held = |db: &Db| {
        ["ann", "bob", "cy"].map(|o| {
            let s = db.model().sandbox(o, "S").unwrap().clone();
            (s.changed_cells(), s.revision())
        })
    };
    assert_eq!(held(&db), [(90_000, 1); 3]);
    rules(&db, "Big", "['X7'] = N: 1;");
    assert_eq!(held(&db), [(89_700, 2); 3]);
    assert_eq!(held(&db.reopen()), [(89_700, 2); 3]);
}

/// A cell whose first statement passes it on only to the next (`CONTINUE`,
/// no `STET`) and whose next statement calculates it whatever the data is
/// calculated whatever the data: it is dropped for good at the model
/// change, as one the first statement takes is. (Only the first statement
/// was asked: the cell stayed, hidden for good, and publishing the sandbox
/// failed for good.) Where a statement on the way may leave the cell to
/// what is stored, it stays; the model change goes through either way.
#[test]
fn a_cell_a_rule_takes_past_a_continue_is_dropped_for_good() {
    for (rule, kept) in [
        ("['w'] = N: IF(['v'] = 1, CONTINUE, 5); ['w'] = N: ['v'] + 100;", 0),
        ("['w'] = N: IF(['v'] = 1, CONTINUE, 5); ['w'] = N: IF(['v'] = 1, STET, 7);", 1),
    ] {
        let db = boxed();
        inside(&db, &["a", "w"], 10.0);
        rules(&db, "C", rule);
        db.execute(vec![add("A", "", "d", ElementType::Numeric)]).unwrap();
        assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), kept, "{rule}");
        db.execute(vec![Op::SetRules { cube: "C".into(), rules: None }]).unwrap();
        let check = |db: &Db| {
            assert_eq!(shown(db, &["a", "w"]), if kept == 1 { 10.0 } else { 0.0 }, "{rule}");
            assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), kept, "{rule}");
        };
        check(&db);
        check(&db.reopen());
    }
}

fn publish(db: &Database) -> saltydb_core::Result<u64> {
    db.execute(vec![Op::PublishSandbox { owner: "ann".into(), name: "S".into(), at_revision: None }])
}

/// A cell a rule calculates when the sandbox is published, number or
/// text, is left out and discarded with the rest; the other cells are
/// published and the sandbox ends empty. The base shows the rule's value,
/// as the sandbox showed it; with the rule gone it shows that nothing was
/// written there, live and replayed from the log. (The publish failed
/// whole, and the user could neither publish nor clear that cell.)
#[test]
fn a_publish_leaves_out_the_cells_a_rule_calculates() {
    let db = boxed();
    rules(&db, "C", "['w'] = N: IF(['v'] > 10, ['v'] * 2, STET);\n['s'] = S: IF(['v'] > 10, 'big', STET);");
    inside(&db, &["a", "w"], 5.0);
    write(&db, &["a", "s"], CellValue::String("mine".into())).unwrap();
    inside(&db, &["b", "w"], 6.0);
    inside(&db, &["c", "v"], 7.0);
    // From here a rule calculates a's w and s.
    put(&db, "C", &["a", "v"], 20.0);
    assert_eq!((shown(&db, &["a", "w"]), seen(&db, "C", &["a", "s"])), (40.0, CellValue::String("big".into())));
    publish(&db).unwrap();
    assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 0);
    assert_eq!((num(&db, "C", &["a", "w"]), text(&db, "C", &["a", "s"])), (40.0, "big".to_string()));
    assert_eq!((num(&db, "C", &["b", "w"]), num(&db, "C", &["c", "v"])), (6.0, 7.0));
    assert!(
        Database::shard_writes_left_out()
            .iter()
            .any(|l| l.starts_with("2 cells of 'C' of sandbox 'S' of 'ann'") && l.ends_with("the first (a, w)")),
        "{:?}",
        Database::shard_writes_left_out()
    );
    db.execute(vec![Op::SetRules { cube: "C".into(), rules: None }]).unwrap();
    let stored = |db: &Database| {
        (num(db, "C", &["a", "w"]), text(db, "C", &["a", "s"]), num(db, "C", &["b", "w"]), num(db, "C", &["c", "v"]))
    };
    assert_eq!(stored(&db), (0.0, String::new(), 6.0, 7.0));
    let db = db.reopen();
    assert_eq!(stored(&db), (0.0, String::new(), 6.0, 7.0));
    assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 0);
}

/// Whether a rule calculates a cell is judged on the data as it is before
/// the publish: a cell the publish writes does not decide it for another,
/// either way. a's w is the rule's and the publish clears the condition:
/// a's w is still left out (the base shows its own, empty, cell; the
/// sandbox, where the condition is cleared, showed the value written, as
/// the rule leaves it there). b's w is not the rule's and the publish meets the
/// condition: b's w is written (the base shows the rule's value, as the
/// sandbox showed it, over the value written).
#[test]
fn a_publish_judges_its_cells_on_the_data_before_it() {
    let db = boxed();
    rules(&db, "C", "['w'] = N: IF(['v'] > 10, ['v'] * 2, STET);");
    inside(&db, &["a", "w"], 5.0);
    put(&db, "C", &["a", "v"], 20.0);
    inside(&db, &["a", "v"], 1.0);
    inside(&db, &["b", "w"], 6.0);
    inside(&db, &["b", "v"], 30.0);
    assert_eq!((shown(&db, &["a", "w"]), shown(&db, &["b", "w"])), (5.0, 60.0));
    publish(&db).unwrap();
    assert_eq!((num(&db, "C", &["a", "v"]), num(&db, "C", &["a", "w"])), (1.0, 0.0));
    assert_eq!((num(&db, "C", &["b", "v"]), num(&db, "C", &["b", "w"])), (30.0, 60.0));
    db.execute(vec![Op::SetRules { cube: "C".into(), rules: None }]).unwrap();
    assert_eq!((num(&db, "C", &["a", "w"]), num(&db, "C", &["b", "w"])), (0.0, 6.0));
    let db = db.reopen();
    assert_eq!((num(&db, "C", &["a", "w"]), num(&db, "C", &["b", "w"])), (0.0, 6.0));
}

/// A lock still refuses a publish whole, a cell a rule calculates included:
/// a sandbox that holds only such a cell is not emptied past a lock on
/// its cube.
#[test]
fn a_lock_refuses_a_publish_of_a_rules_cell() {
    let db = boxed();
    rules(&db, "C", "['w'] = N: IF(['v'] > 10, ['v'] * 2, STET);");
    inside(&db, &["a", "w"], 5.0);
    put(&db, "C", &["a", "v"], 20.0);
    let lock = |owner: Option<&str>| Op::SetLock {
        target: saltydb_core::ops::LockTarget::Cube("C".into()),
        owner: owner.map(String::from),
    };
    db.execute(vec![lock(Some("bob"))]).unwrap();
    assert!(publish(&db).is_err());
    assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 1);
    db.execute(vec![lock(None)]).unwrap();
    publish(&db).unwrap();
    assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 0);
}

/// A publish gives every cell of the sandbox back to its owner's limit
/// (`max_sandbox_cells_per_user`), those it left out for a rule too: they
/// are discarded with the rest.
#[test]
fn a_publish_gives_back_the_cells_it_left_out_too() {
    let db = limited(2);
    rules(&db, "C", "['w'] = N: IF(['v'] > 10, ['v'] * 2, STET);");
    into(&db, "ann", "S", &[["a", "w"], ["b", "w"]]).unwrap();
    full(into(&db, "ann", "T", &[["c", "w"]]).unwrap_err());
    put(&db, "C", &["a", "v"], 20.0);
    db.execute(vec![Op::PublishSandbox { owner: "ann".into(), name: "S".into(), at_revision: None }]).unwrap();
    assert_eq!((num(&db, "C", &["a", "w"]), num(&db, "C", &["b", "w"])), (40.0, 1.0));
    into(&db, "ann", "T", &[["a", "v"], ["c", "w"]]).unwrap();
    full(into(&db, "ann", "S", &[["c", "v"]]).unwrap_err());
}
