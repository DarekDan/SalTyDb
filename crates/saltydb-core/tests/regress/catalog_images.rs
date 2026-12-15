//! A node that is behind takes an image of the catalog in place of the
//! records it missed, and goes on with the shards' logs from where it was:
//! its cubes hold then what the cubes of a node that missed nothing hold,
//! also where a cube was moved to another shard in what it missed.
//!
//! Two databases are fed the same records, as two nodes of a cluster are:
//! one all of them, the other up to a point, then the image and the rest of
//! the shards' logs.

use saltydb_core::{CellWrite, Op, ShardWrite};

use crate::*;

/// A record a node is fed: of the catalog (position, time, operations) or
/// of a shard's log (shard, position, time, what it was taken against,
/// operations).
enum Record {
    Catalog(u64, u64, Vec<Op>),
    Shard(u32, u64, u64, ShardWrite, Vec<Op>),
}

/// The node that misses nothing, and what it was fed, in order.
struct Lead {
    db: Db,
    fed: Vec<Record>,
    clock: u64,
}

fn two_shards() -> Db {
    open_with(|c| c.sharding.shards = 2)
}

impl Lead {
    /// The small model with cube `C` on shard 0.
    fn new() -> Lead {
        let mut lead = Lead { db: two_shards(), fed: Vec::new(), clock: 1_700_000_000_000_000 };
        let mut ops = vec![Op::CreateDimension { name: "A".into() }];
        ops.extend(elements("A", "", "Tot:C a b c", "Tot>a Tot>b Tot>c"));
        lead.catalog(ops);
        let mut ops = vec![Op::CreateDimension { name: "M".into() }];
        ops.extend(elements("M", "", "v w", ""));
        lead.catalog(ops);
        lead.catalog(vec![
            Op::CreateCube { name: "C".into(), dimensions: vec!["A".into(), "M".into()] },
            Op::AssignShard { cube: "C".into(), shard: 0 },
        ]);
        lead
    }

    fn tick(&mut self) -> u64 {
        self.clock += 10_000;
        self.clock
    }

    /// A record of the catalog.
    fn catalog(&mut self, ops: Vec<Op>) {
        let (lsn, at) = (self.db.last_lsn() + 1, self.tick());
        self.db.apply_catalog_entry(lsn, at, &ops).unwrap().unwrap();
        self.fed.push(Record::Catalog(lsn, at, ops));
    }

    /// A record of a shard's log.
    fn cells(&mut self, shard: u32, ops: Vec<Op>) -> u64 {
        let (write, _) = self.db.prepare_shard(shard, &ops, &saltydb_core::Holder::default()).unwrap();
        let (lsn, at) = (self.db.applied_lsn(Some(shard)) + 1, self.tick());
        self.db.apply_shard_entry(shard, lsn, at, &write, &ops).unwrap().unwrap();
        self.fed.push(Record::Shard(shard, lsn, at, write, ops));
        lsn
    }

    fn set(&mut self, at: &[&str], v: f64) {
        let shard = self.db.model().cube("C").unwrap().shard();
        let op = Op::WriteCells {
            cube: "C".into(),
            cells: vec![CellWrite { coords: ids(&self.db, "C", at), value: CellValue::Number(v) }],
        };
        self.cells(shard, vec![op]);
    }

    /// Cube `C` moved to `to`, as a move makes it: a staging cube, the
    /// cells copied into it a cell a record (so that a node can be behind
    /// in the middle of the copy), the switch, the staging cube deleted.
    fn move_c(&mut self, to: u32) {
        let staged = self.move_c_as_far_as_the_switch(to);
        self.catalog(vec![Op::DeleteCube { name: staged }]);
    }

    /// The same without the staging cube deleted; its name.
    fn move_c_as_far_as_the_switch(&mut self, to: u32) -> String {
        let staged = format!("{}C", saltydb_core::MOVING_PREFIX);
        self.catalog(vec![
            Op::CreateCube { name: staged.clone(), dimensions: vec!["A".into(), "M".into()] },
            Op::AssignShard { cube: staged.clone(), shard: to },
        ]);
        let cells = self.db.model().cube("C").unwrap().stored_cells_page(0, 1000).unwrap();
        let mut pages = self.db.applied_lsn(Some(to));
        for cell in cells {
            pages = self.cells(to, vec![Op::WriteCells { cube: staged.clone(), cells: vec![cell] }]);
        }
        self.catalog(vec![Op::MoveCube { cube: "C".into(), staged: staged.clone(), pages }]);
        staged
    }

    /// How many records were fed so far.
    fn now(&self) -> usize {
        self.fed.len()
    }

    /// A node fed the first `seen` records, without those of `lacking`'s
    /// shard after the first `lacking.1` of that shard's (a node is behind
    /// on each log by itself); then the image of the catalog as it is now,
    /// and what it lacks of the shards' logs.
    fn behind(&self, seen: usize, lacking: Option<(u32, u64)>) -> Db {
        let node = two_shards();
        let held_back = |shard: u32, lsn: u64| lacking.is_some_and(|(s, after)| s == shard && lsn > after);
        let cells = |node: &Database, shard: u32, lsn: u64, at: u64, write: &ShardWrite, ops: &[Op]| {
            if lsn > node.applied_lsn(Some(shard)) {
                // (Refused or not, as on any node: what counts is what the
                // cubes hold.)
                let _ = node.apply_shard_entry(shard, lsn, at, write, ops).unwrap();
            }
        };
        for record in &self.fed[..seen] {
            match record {
                Record::Catalog(lsn, at, ops) => {
                    node.apply_catalog_entry(*lsn, *at, ops).unwrap().unwrap();
                }
                Record::Shard(shard, lsn, at, write, ops) if !held_back(*shard, *lsn) => {
                    cells(&node, *shard, *lsn, *at, write, ops)
                }
                Record::Shard(..) => {}
            }
        }
        let (lsn, image) = self.db.write_catalog_image(Vec::new()).unwrap();
        node.install_catalog_image(lsn, &image[..]).unwrap();
        for record in &self.fed {
            if let Record::Shard(shard, lsn, at, write, ops) = record {
                cells(&node, *shard, *lsn, *at, write, ops);
            }
        }
        node
    }
}

const CELLS: [[&str; 2]; 6] = [["a", "v"], ["b", "v"], ["c", "v"], ["a", "w"], ["b", "w"], ["c", "w"]];

/// Every cell of `C`, on the node as on the one that missed nothing, also
/// after the node is stopped and started.
#[track_caller]
fn same_cells(lead: &Lead, node: Db, what: &str) {
    let check = |node: &Database, when: &str| {
        assert_eq!(
            node.model().cube("C").unwrap().shard(),
            lead.db.model().cube("C").unwrap().shard(),
            "{what}, {when}: the cube's shard"
        );
        for at in CELLS {
            assert_eq!(num(node, "C", &at[..]), num(&lead.db, "C", &at[..]), "{what}, {when}: {at:?}");
        }
    };
    check(&node, "after the image");
    check(&node.reopen_with(|c| c.sharding.shards = 2), "started again");
}

/// Nothing moved in what the node missed: it keeps the cells it has, and
/// the shards' logs bring the rest.
#[test]
fn a_node_behind_keeps_its_cells_where_nothing_moved() {
    let mut lead = Lead::new();
    lead.set(&["a", "v"], 1.0);
    lead.set(&["b", "v"], 2.0);
    let seen = lead.now();
    lead.set(&["c", "v"], 3.0);
    lead.catalog(vec![add("A", "", "d", ElementType::Numeric), edge("A", "", "Tot", "d", 1.0)]);
    lead.set(&["a", "w"], 4.0);
    same_cells(&lead, lead.behind(seen, None), "nothing moved");
    same_cells(&lead, lead.behind(seen, Some((0, 1))), "nothing moved, a write behind");
}

/// The cube was moved in what the node missed, the whole move: its cells
/// are the copy the new shard's log holds, and what was written since.
#[test]
fn a_node_behind_a_whole_move() {
    let mut lead = Lead::new();
    lead.set(&["a", "v"], 1.0);
    lead.set(&["b", "v"], 2.0);
    lead.set(&["a", "w"], 9.0);
    let seen = lead.now();
    // (Written where the node does not see it, and carried by the copy.)
    lead.set(&["c", "v"], 3.0);
    lead.move_c(1);
    lead.set(&["b", "v"], 20.0);
    lead.set(&["c", "w"], 6.0);
    same_cells(&lead, lead.behind(seen, None), "a whole move missed");
    // Further behind on the old shard: what it lacks there is in the copy.
    same_cells(&lead, lead.behind(seen, Some((0, 1))), "a whole move missed, behind on the old shard");
}

/// The node was behind in the middle of a move: it has the staging cube
/// and a part of the copy, or all of it, and not the switch; and it lacks
/// a write of the cube's old shard, which the copy carries.
#[test]
fn a_node_behind_in_the_middle_of_a_move() {
    let mut lead = Lead::new();
    lead.set(&["a", "v"], 1.0);
    lead.set(&["b", "v"], 2.0);
    lead.set(&["c", "v"], 3.0);
    lead.set(&["a", "w"], 9.0);
    let before = lead.now();
    lead.move_c(1);
    lead.set(&["b", "v"], 20.0);
    lead.set(&["c", "w"], 6.0);
    // (The staging cube is the first record of the move; the copy is the
    // four that follow, of shard 1; then the switch.)
    for copied in 0..=4usize {
        let what = format!("the staging cube and {copied} of 4 cells of the copy");
        same_cells(&lead, lead.behind(before + 1 + copied, None), &what);
        same_cells(&lead, lead.behind(before + 1 + copied, Some((0, 2))), &format!("{what}, behind on the old shard"));
    }
}

/// The cube was on the shard before, moved away and moved back in what the
/// node missed: what the shard's log holds of the cube's first stay is not
/// the cube's any more (a cell written then and cleared since is empty),
/// and the copy of the second move is.
#[test]
fn a_node_behind_a_cube_that_left_and_came_back() {
    let mut lead = Lead::new();
    lead.set(&["a", "v"], 1.0);
    lead.move_c(1);
    lead.set(&["b", "v"], 2.0);
    let seen = lead.now();
    lead.set(&["c", "v"], 3.0);
    lead.set(&["a", "w"], 4.0);
    lead.move_c(0);
    lead.set(&["c", "v"], 0.0);
    lead.set(&["b", "w"], 5.0);
    lead.move_c(1);
    lead.set(&["c", "w"], 6.0);
    same_cells(&lead, lead.behind(seen, None), "left and came back");
    // And behind from before the first stay.
    same_cells(&lead, lead.behind(3, None), "left and came back, behind from the start");
    // And behind on the shard it came back to, in the middle of its first
    // stay there.
    same_cells(&lead, lead.behind(seen, Some((1, 1))), "left and came back, behind on that shard");
}

/// The image is of a catalog that still has the staging cube of the move
/// the node missed (the move had switched the cube and not yet deleted it):
/// the copy the node has yet to apply is written to that staging cube, and
/// is the cube's cells.
#[test]
fn a_node_behind_a_move_whose_staging_cube_is_still_there() {
    let mut lead = Lead::new();
    lead.set(&["a", "v"], 1.0);
    lead.set(&["b", "v"], 2.0);
    lead.set(&["c", "v"], 3.0);
    lead.set(&["a", "w"], 9.0);
    let before = lead.now();
    lead.move_c_as_far_as_the_switch(1);
    lead.set(&["b", "v"], 20.0);
    lead.set(&["c", "w"], 6.0);
    same_cells(&lead, lead.behind(before, None), "the staging cube still there, the whole move missed");
    for copied in 0..=4usize {
        let what = format!("the staging cube still there, {copied} of 4 cells of the copy");
        same_cells(&lead, lead.behind(before + 1 + copied, Some((0, 2))), &what);
    }
}

/// A cube made and moved in what the node missed.
#[test]
fn a_node_behind_a_cube_made_and_moved() {
    let mut lead = Lead::new();
    lead.catalog(vec![add("A", "", "d", ElementType::Numeric)]);
    let seen = lead.now();
    lead.set(&["a", "v"], 1.0);
    lead.set(&["b", "w"], 2.0);
    lead.move_c(1);
    lead.set(&["c", "v"], 3.0);
    // (Behind from before the cube was made: the first three records are
    // the two dimensions and the cube.)
    same_cells(&lead, lead.behind(2, None), "made and moved");
    same_cells(&lead, lead.behind(seen, None), "moved, with an element added before");
}

/// A node applies its shards' logs and the catalog's each at its own pace.
/// One that has the rules a later record of the catalog set over a cube's
/// cells before it applies the write that came first holds the write's
/// cells all the same, as the node that took them in order does: the
/// leader took the write when no rule gave those cells, and it is not asked
/// again. (Such a node refused the write, and its copy of the cube held
/// none of its cells for good.) The same with a lock set since.
#[test]
fn cells_written_before_rules_are_kept_by_a_node_that_has_the_rules_first() {
    for lock in [false, true] {
        let mut lead = Lead::new();
        for (at, v) in [(["a", "v"], 5.0), (["b", "v"], 7.0), (["c", "w"], 2.5)] {
            lead.set(&at, v);
        }
        match lock {
            false => lead.catalog(vec![Op::SetRules {
                cube: "C".into(),
                rules: Some("['v'] = N: IF(!A @= 'a', STET, ['w'] * 10);".into()),
            }]),
            true => lead.catalog(vec![Op::SetLock {
                target: saltydb_core::ops::LockTarget::Cube("C".into()),
                owner: Some("ada".into()),
            }]),
        }
        // A node that is fed the catalog first, whole, and the shard's log after.
        let node = two_shards();
        for record in &lead.fed {
            if let Record::Catalog(lsn, at, ops) = record {
                node.apply_catalog_entry(*lsn, *at, ops).unwrap().unwrap();
            }
        }
        for record in &lead.fed {
            if let Record::Shard(shard, lsn, at, write, ops) = record {
                let applied = node.apply_shard_entry(*shard, *lsn, *at, write, ops).unwrap();
                assert!(applied.is_ok(), "lock {lock}: a write the leader took was refused: {applied:?}");
            }
        }
        let held = |db: &Database| db.model().cube("C").unwrap().stored_cells_page(0, 100).unwrap().len();
        assert_eq!((held(&lead.db), held(&node)), (3, 3), "lock {lock}");
        // As read (the rule's cells and the cells it leaves as they are).
        for at in CELLS {
            assert_eq!(cell(&node, "C", &at), cell(&lead.db, "C", &at), "lock {lock}: {at:?}");
        }
        // And with the rules gone again, on both.
        if !lock {
            let (lsn, at) = (lead.db.last_lsn() + 1, lead.tick());
            let ops = vec![Op::SetRules { cube: "C".into(), rules: None }];
            lead.db.apply_catalog_entry(lsn, at, &ops).unwrap().unwrap();
            node.apply_catalog_entry(lsn, at, &ops).unwrap().unwrap();
            assert_eq!(num(&node, "C", &["b", "v"]), 7.0);
            assert_eq!(num(&lead.db, "C", &["b", "v"]), 7.0);
        }
    }
}

/// The same of a transaction over shards: its cells were taken when it was
/// prepared, and a node that has rules or a lock set since before it applies
/// the commit holds them as the node that applied it first does.
#[test]
fn cells_of_a_transaction_are_kept_by_a_node_that_has_the_rules_first() {
    for lock in [false, true] {
        let mut lead = Lead::new();
        let named = |at: [&str; 2], v: f64| (at.iter().map(|s| s.to_string()).collect(), CellValue::Number(v));
        let cells = vec![named(["a", "v"], 5.0), named(["b", "v"], 7.0), named(["c", "w"], 2.5)];
        let writes = vec![named_cells(&lead.db, "C", cells)];
        for ops in [
            vec![Op::PrepareTx { txid: "t1".into(), shard: 0, writes }],
            vec![Op::CommitTx { txid: "t1".into(), shard: 0 }],
        ] {
            let write = ShardWrite { catalog_lsn: lead.db.last_lsn(), incarnations: Vec::new() };
            let (lsn, at) = (lead.db.applied_lsn(Some(0)) + 1, lead.tick());
            lead.db.apply_shard_entry(0, lsn, at, &write, &ops).unwrap().unwrap();
            lead.fed.push(Record::Shard(0, lsn, at, write, ops));
        }
        match lock {
            false => lead.catalog(vec![Op::SetRules {
                cube: "C".into(),
                rules: Some("['v'] = N: IF(!A @= 'a', STET, ['w'] * 10);".into()),
            }]),
            true => lead.catalog(vec![Op::SetLock {
                target: saltydb_core::ops::LockTarget::Cube("C".into()),
                owner: Some("ada".into()),
            }]),
        }
        let node = two_shards();
        for record in &lead.fed {
            if let Record::Catalog(lsn, at, ops) = record {
                node.apply_catalog_entry(*lsn, *at, ops).unwrap().unwrap();
            }
        }
        for record in &lead.fed {
            if let Record::Shard(shard, lsn, at, write, ops) = record {
                node.apply_shard_entry(*shard, *lsn, *at, write, ops).unwrap().unwrap();
            }
        }
        let held = |db: &Database| db.model().cube("C").unwrap().stored_cells_page(0, 100).unwrap().len();
        assert_eq!((held(&lead.db), held(&node)), (3, 3), "lock {lock}");
        for at in CELLS {
            assert_eq!(cell(&node, "C", &at), cell(&lead.db, "C", &at), "lock {lock}: {at:?}");
        }
    }
}

/// And where an element of a written cell has become a total since: the
/// node that has that change first leaves that cell out and keeps the
/// entry's other cells, and holds what the node that took them in order
/// holds. (It refused the whole entry.)
#[test]
fn cells_at_an_element_made_a_total_since_are_left_out_alone() {
    let mut lead = Lead::new();
    let shard = lead.db.model().cube("C").unwrap().shard();
    let cells = [(["a", "v"], 5.0), (["b", "v"], 7.0), (["c", "w"], 2.5)]
        .map(|(at, v)| CellWrite { coords: ids(&lead.db, "C", &at), value: CellValue::Number(v) });
    lead.cells(shard, vec![Op::WriteCells { cube: "C".into(), cells: cells.to_vec() }]);
    lead.catalog(elements("A", "", "a1", "a>a1"));
    let node = two_shards();
    for record in &lead.fed {
        if let Record::Catalog(lsn, at, ops) = record {
            node.apply_catalog_entry(*lsn, *at, ops).unwrap().unwrap();
        }
    }
    for record in &lead.fed {
        if let Record::Shard(shard, lsn, at, write, ops) = record {
            let applied = node.apply_shard_entry(*shard, *lsn, *at, write, ops).unwrap();
            assert!(applied.is_ok(), "an entry the leader took was refused: {applied:?}");
        }
    }
    assert_eq!(num(&node, "C", &["b", "v"]), 7.0);
    assert_eq!(num(&node, "C", &["c", "w"]), 2.5);
    for at in CELLS {
        assert_eq!(cell(&node, "C", &at), cell(&lead.db, "C", &at), "{at:?}");
    }
    assert_eq!(num(&node, "C", &["Tot", "v"]), num(&lead.db, "C", &["Tot", "v"]));
}

/// Cell writes of `cube` by names, with what each name meant in `db`
/// (leaves of the dimensions' own hierarchy), as a node that prepares a
/// transaction over shards sends them.
fn named_cells(db: &Db, cube: &str, cells: Vec<(Vec<String>, CellValue)>) -> saltydb_core::ops::NamedCells {
    let at = |names: &[String]| ids(db, cube, &names.iter().map(String::as_str).collect::<Vec<_>>());
    let coords: Vec<Vec<saltydb_core::ElementId>> = cells.iter().map(|(names, _)| at(names)).collect();
    let mut meant: Vec<Vec<saltydb_core::ops::AddressedElement>> = vec![Vec::new(); coords[0].len()];
    for ((names, _), ids) in cells.iter().zip(&coords) {
        for (k, (name, &id)) in names.iter().zip(ids).enumerate() {
            if !meant[k].iter().any(|e| e.id == id) {
                meant[k].push(saltydb_core::ops::AddressedElement {
                    id,
                    name: name.clone(),
                    element_type: saltydb_core::ElementType::Numeric,
                    hierarchy: None,
                });
            }
        }
    }
    saltydb_core::ops::NamedCells { cube: cube.into(), cells, add: false, meant, coords }
}

/// The writes of a transaction over shards that do not say what their names
/// meant (no list of elements, no places of cells) are left out on commit,
/// as on every replica: names alone are not looked up. (They were looked
/// up in any hierarchy, a way kept for writes logged before the lists.)
#[test]
fn writes_that_do_not_say_what_their_names_meant_are_left_out() {
    for bare in [false, true] {
        let mut lead = Lead::new();
        let named = |at: [&str; 2], v: f64| (at.iter().map(|s| s.to_string()).collect(), CellValue::Number(v));
        let mut writes = named_cells(&lead.db, "C", vec![named(["a", "v"], 5.0), named(["b", "w"], 7.0)]);
        if bare {
            writes.meant.clear();
            writes.coords.clear();
        }
        for ops in [
            vec![Op::PrepareTx { txid: "t1".into(), shard: 0, writes: vec![writes.clone()] }],
            vec![Op::CommitTx { txid: "t1".into(), shard: 0 }],
        ] {
            let write = ShardWrite { catalog_lsn: lead.db.last_lsn(), incarnations: Vec::new() };
            let (lsn, at) = (lead.db.applied_lsn(Some(0)) + 1, lead.tick());
            lead.db.apply_shard_entry(0, lsn, at, &write, &ops).unwrap().unwrap();
        }
        let held = lead.db.model().cube("C").unwrap().stored_cells_page(0, 100).unwrap().len();
        assert_eq!(held, if bare { 0 } else { 2 }, "bare {bare}");
    }
}
