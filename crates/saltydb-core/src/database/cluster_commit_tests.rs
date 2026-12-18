use super::*;
use crate::annotation::Annotation;
use crate::dimension::{AttrValue, AttributeKind, ElementType};

/// A cluster of one node, as a database sees it: the catalog and shard
/// 0 are this database's own, their entries applied as every node
/// applies them.
struct OneNode {
    db: parking_lot::Mutex<Weak<Database>>,
}

impl Remote for OneNode {
    fn execute(&self, database: &str, shard: Option<u32>, ops: Vec<Op>) -> Result<RemoteExecuted> {
        self.execute_as(database, shard, ops, &Holder::default())
    }
    // (The holder a commit names, as a node's client sends it: none with a
    // plain `execute`.)
    fn execute_as(&self, _: &str, shard: Option<u32>, ops: Vec<Op>, holder: &Holder) -> Result<RemoteExecuted> {
        // (Entries applied one at a time, as a group's log takes them: two
        // at once took the same position, and one of them was lost.)
        static APPLYING: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        let db = self.db.lock().upgrade().unwrap();
        if let Some(shard) = shard {
            let (write, accepted) = db.prepare_shard(shard, &ops, holder)?;
            let _applying = APPLYING.lock();
            let lsn = db.applied_lsn(Some(shard)) + 1;
            let lsn = db.apply_shard_entry(shard, lsn, now_ms() * 1000, &write, &ops)??;
            drop(accepted);
            return Ok(RemoteExecuted { lsn, catalog_lsn: write.catalog_lsn });
        }
        let ops = db.prepare_catalog(ops)?;
        let _applying = APPLYING.lock();
        let lsn = db.last_lsn() + 1;
        let lsn = db.apply_catalog_entry(lsn, now_ms() * 1000, &ops)??;
        Ok(RemoteExecuted { lsn, catalog_lsn: lsn })
    }
    fn lock_cube(&self, _: &str, _: u32, _: &str, _: u64, _: Duration, _: Duration) -> Result<u64> {
        Ok(0)
    }
    fn unlock_cube(&self, _: &str, _: u32, _: &str, _: u64) -> Result<()> {
        Ok(())
    }
    fn renew_cube(&self, _: &str, _: u32, _: &str, _: u64, _: Duration) -> Result<bool> {
        Ok(true)
    }
    fn cube_cells(&self, _: &str, _: u32, _: &str, _: usize, _: usize) -> Result<Vec<CellWrite>> {
        Ok(Vec::new())
    }
    fn cube_cell_count(&self, _: &str, _: u32, _: &str) -> Result<u64> {
        Ok(0)
    }
    fn shard_applied_everywhere(&self, _: &str, _: u32, _: u64) -> Result<bool> {
        Ok(true)
    }
    fn read_cells(&self, _: &str, _: u32, _: &str, _: Places) -> Result<Vec<CellValue>> {
        Ok(Vec::new())
    }
    fn serves_reads(&self, _: &str, _: u32) -> bool {
        true
    }
    fn leader_committed(&self, _: &str, _: u32) -> Option<u64> {
        None
    }
    fn leaf_cells(&self, _: &str, _: u32, _: &str, _: Vec<ElementId>) -> Result<LeafCells> {
        Ok(LeafCells::default())
    }
}

fn add(dimension: &str, name: &str) -> Op {
    Op::AddElement {
        dimension: dimension.into(),
        hierarchy: String::new(),
        name: name.into(),
        element_type: ElementType::Numeric,
    }
}

fn delete(dimension: &str, name: &str) -> Op {
    Op::DeleteElement { dimension: dimension.into(), hierarchy: String::new(), name: name.into() }
}

fn code(dimension: &str) -> Op {
    Op::AddAttribute { dimension: dimension.into(), name: "Code".into(), kind: AttributeKind::String }
}

/// The ids of a cell of `cube` in `t`'s model.
fn at(t: &Transaction<'_>, cube: &str, names: &[&str]) -> Vec<ElementId> {
    let model = t.model();
    let specs: Vec<ElementSpec> = names.iter().map(|n| (*n).into()).collect();
    model.resolve(model.cube(cube).unwrap(), &specs).unwrap()
}

/// A write of attribute `Code` of an element, by its id in `t`'s model.
fn write_code(t: &Transaction<'_>, dimension: &str, element: &str, value: &str) -> Op {
    let cube = format!("{ATTRIBUTES_PREFIX}{dimension}");
    let coords = at(t, &cube, &[element, "Code"]);
    Op::WriteCells { cube, cells: vec![CellWrite { coords, value: CellValue::String(value.into()) }] }
}

/// A database with dimension Region (North, South) and its attribute
/// Code, dimension Measure (Units) and cube Sales over the two, with
/// sandbox S of ann: a cluster of one node, or alone.
fn region(dir: &Path, cluster: bool) -> Arc<Database> {
    region_with(dir, cluster, |_| {})
}

/// [`region`], with its configuration changed by `tune` first.
fn region_with(dir: &Path, cluster: bool, tune: impl FnOnce(&mut DatabaseConfig)) -> Arc<Database> {
    let mut c = DatabaseConfig::in_dir("D", dir);
    c.storage.sync_mode = SyncMode::Never;
    c.sharding.shards = 1;
    if cluster {
        c.sharding.role =
            Some(crate::config::ClusterRole { node: 1, local_shards: vec![0], catalog: true, follower_reads: false });
    }
    tune(&mut c);
    let db = Database::open(c).unwrap();
    if cluster {
        db.set_remote(Arc::new(OneNode { db: parking_lot::Mutex::new(Arc::downgrade(&db)) }));
    }
    db.execute(vec![Op::CreateDimension { name: "Region".into() }, add("Region", "North"), add("Region", "South")])
        .unwrap();
    db.execute(vec![code("Region")]).unwrap();
    db.execute(vec![Op::CreateDimension { name: "Measure".into() }, add("Measure", "Units")]).unwrap();
    db.execute(vec![Op::CreateCube { name: "Sales".into(), dimensions: vec!["Region".into(), "Measure".into()] }])
        .unwrap();
    db.execute(vec![Op::CreateSandbox { owner: "ann".into(), name: "S".into() }]).unwrap();
    db
}

fn code_of(db: &Database, element: &str) -> Option<String> {
    let model = db.model();
    let d = model.dimension("Region").unwrap();
    let id = d.lookup("Region", element).ok()?;
    match d.attribute_value("Code", id) {
        Some(AttrValue::Text(t)) => Some(t.clone()),
        None => None,
        other => panic!("{other:?}"),
    }
}

/// The cells written into sandbox S, by element names.
fn inside(db: &Database) -> Option<Vec<(Vec<String>, CellValue)>> {
    let model = db.model();
    let s = model.sandbox("ann", "S")?;
    let mut out = Vec::new();
    for (cube, cells) in s.changes() {
        let dims = model.cube_dimensions(model.cube(&cube).unwrap()).unwrap();
        for c in cells {
            let names: Vec<String> =
                dims.iter().zip(&c.coords).map(|(d, id)| d.element_name(*id).to_string()).collect();
            out.push((names, c.value));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Some(out)
}

/// The annotations, by id, with the element names of their cells.
fn notes(db: &Database) -> Vec<(String, Vec<String>)> {
    let model = db.model();
    let mut out: Vec<(String, Vec<String>)> = model
        .annotations()
        .iter()
        .map(|a| {
            let dims = model.cube_dimensions(model.cube(&a.cube).unwrap()).unwrap();
            let names = dims.iter().zip(&a.coords).map(|(d, id)| d.element_name(*id).to_string()).collect();
            (a.id.clone(), names)
        })
        .collect();
    out.sort();
    out
}

fn units(db: &Database, region: &str) -> f64 {
    db.read_cell("Sales", &[region.into(), "Units".into()]).unwrap().as_number().unwrap_or(0.0)
}

/// Runs `script` on a database alone and on a cluster of one node,
/// and gives what `seen` makes of both (the same).
fn on_both<T: PartialEq + std::fmt::Debug>(mut script: impl FnMut(&Database), seen: impl Fn(&Database) -> T) -> T {
    let mut out = Vec::new();
    for cluster in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = region(dir.path(), cluster);
        script(&db);
        out.push(seen(&db));
    }
    let cluster = out.pop().unwrap();
    let alone = out.pop().unwrap();
    assert_eq!(cluster, alone, "a cluster ends where one node ends");
    alone
}

/// Commits `t`, another writer's element West added to Region first.
fn commit_after_west(db: &Database, t: Transaction<'_>) {
    db.execute(vec![add("Region", "West")]).unwrap();
    t.commit().unwrap();
}

/// On a cluster, a transaction's attribute write of an element it
/// added counts what its own later operations did to that element as
/// on one node: a value of an element it deleted and added again is
/// gone (on a cluster it stayed, followed by name to the element added
/// again), and a write into a dimension it made and deleted is dropped
/// (it failed, after the model changes had committed: the commit said
/// it failed), or into one it made again under the name (the value is
/// not the dimension's made again).
#[test]
fn a_write_counts_the_transactions_own_later_changes() {
    let seen = on_both(
        |db| {
            let mut t = db.begin();
            t.execute(vec![add("Region", "East")]).unwrap();
            let w = write_code(&t, "Region", "East", "E");
            t.execute(vec![w, delete("Region", "East"), add("Region", "East")]).unwrap();
            // (A write of the element added again stays.)
            t.execute(vec![add("Region", "Mid")]).unwrap();
            let w = write_code(&t, "Region", "Mid", "M");
            t.execute(vec![w]).unwrap();
            commit_after_west(db, t);

            let mut t = db.begin();
            t.execute(vec![Op::CreateDimension { name: "Scratch".into() }, add("Scratch", "x"), code("Scratch")])
                .unwrap();
            let w = write_code(&t, "Scratch", "x", "X");
            t.execute(vec![w]).unwrap();
            t.execute(vec![Op::DeleteDimension { name: "Scratch".into() }, add("Region", "Low")]).unwrap();
            t.commit().unwrap();

            // Made again under the name: another dimension, without the value.
            let mut t = db.begin();
            let scratch = || vec![Op::CreateDimension { name: "Scratch".into() }, add("Scratch", "y"), code("Scratch")];
            t.execute(scratch()).unwrap();
            let w = write_code(&t, "Scratch", "y", "Y");
            t.execute(vec![w]).unwrap();
            t.execute(vec![Op::DeleteDimension { name: "Scratch".into() }]).unwrap();
            t.execute(scratch()).unwrap();
            t.commit().unwrap();
        },
        |db| {
            let model = db.model();
            let d = model.dimension("Scratch").unwrap();
            let y = d.lookup("Scratch", "y").unwrap();
            let low = model.dimension("Region").unwrap().lookup("Region", "Low").is_ok();
            let codes = ["East", "Mid", "West"].map(|e| code_of(db, e));
            (codes, low, d.attribute_value("Code", y).cloned())
        },
    );
    assert_eq!(seen, ([None, Some("M".into()), None], true, None));
}

/// A transaction that added an element and wrote an attribute of it
/// and of another, committed after another writer deleted the other:
/// the write of that one is left out and the rest commits, on a
/// cluster as on one node (on a cluster, the commit failed whole). The
/// holder of a commit on a cluster is put back. An attribute deleted
/// meanwhile fails the commit by name on both, and nothing of it is
/// committed.
#[test]
fn a_write_of_an_element_deleted_meanwhile_is_left_out() {
    let seen = on_both(
        |db| {
            let mut t = db.begin();
            t.execute(vec![add("Region", "East"), add("Region", "Mid")]).unwrap();
            let mut w = write_code(&t, "Region", "East", "E");
            let Op::WriteCells { cells, .. } = &mut w else { unreachable!() };
            let Op::WriteCells { cells: south, .. } = write_code(&t, "Region", "South", "S") else { unreachable!() };
            cells.extend(south);
            t.execute(vec![w]).unwrap();
            db.execute(vec![delete("Region", "South")]).unwrap();
            let seven = Holder { tx: 7, owns: vec!["Sales".into()] };
            CURRENT_HOLDER.with(|h| *h.borrow_mut() = seven.clone());
            t.commit().unwrap();
            assert_eq!(CURRENT_HOLDER.with(|h| h.borrow().clone()), seven);
        },
        |db| {
            let d = db.model().dimension("Region").unwrap().clone();
            (d.lookup("Region", "South").is_ok(), d.lookup("Region", "Mid").is_ok(), code_of(db, "East"))
        },
    );
    assert_eq!(seen, (false, true, Some("E".into())));

    let seen = on_both(
        |db| {
            let mut t = db.begin();
            t.execute(vec![add("Region", "Far")]).unwrap();
            let w = write_code(&t, "Region", "Far", "F");
            t.execute(vec![w]).unwrap();
            db.execute(vec![Op::DeleteAttribute { dimension: "Region".into(), name: "Code".into() }]).unwrap();
            let failed = t.commit().unwrap_err().to_string();
            assert!(failed.contains("ElementAttributes_Region"), "{failed}");
        },
        |db| db.model().dimension("Region").unwrap().lookup("Region", "Far").is_ok(),
    );
    assert!(!seen);
}

fn edge(dimension: &str, parent: &str, child: &str) -> Op {
    Op::AddEdge {
        dimension: dimension.into(),
        hierarchy: String::new(),
        parent: parent.into(),
        child: child.into(),
        weight: 1.0,
    }
}

/// An attribute written of an element a transaction added, which a
/// later operation of it made a consolidation (the same id, another
/// type), committed after another writer added an element: the value
/// is the element's on a cluster as on one node, and the other
/// element has none. (On a cluster it was dropped: the type it was
/// written with was looked for where the transaction left it.)
#[test]
fn a_write_of_an_element_a_later_operation_retyped_stays() {
    let seen = on_both(
        |db| {
            let mut t = db.begin();
            t.execute(vec![add("Region", "East")]).unwrap();
            let w = write_code(&t, "Region", "East", "E");
            t.execute(vec![w, edge("Region", "East", "North")]).unwrap();
            commit_after_west(db, t);
        },
        |db| {
            let d = db.model().dimension("Region").unwrap().clone();
            let east = d.element(d.lookup("Region", "East").unwrap()).unwrap().etype;
            (east, code_of(db, "East"), code_of(db, "West"))
        },
    );
    assert_eq!(seen, (ElementType::Consolidated, Some("E".into()), None));
}

/// Writes into a sandbox naming an element a transaction added, then
/// the sandbox discarded or deleted by the transaction: on a cluster as
/// on one node, nothing of them is left (on a cluster, they were
/// written after the discard, or failed after the delete with the rest
/// committed), while a write after the discard stays at the element it
/// named, not at the other writer's.
#[test]
fn writes_into_a_sandbox_keep_their_place_among_the_operations() {
    let sandbox = |name: &str| Op::CreateSandbox { owner: "ann".into(), name: name.into() };
    let write = |t: &Transaction<'_>, name: &str, region: &str, v: f64| Op::SandboxWrite {
        owner: "ann".into(),
        name: name.into(),
        cube: "Sales".into(),
        cells: vec![CellWrite { coords: at(t, "Sales", &[region, "Units"]), value: CellValue::Number(v) }],
    };
    let seen = on_both(
        |db| {
            let mut t = db.begin();
            t.execute(vec![add("Region", "East")]).unwrap();
            let w = write(&t, "S", "East", 5.0);
            t.execute(vec![w, Op::DiscardSandbox { owner: "ann".into(), name: "S".into(), at_revision: None }])
                .unwrap();
            t.execute(vec![add("Region", "Mid")]).unwrap();
            let w = write(&t, "S", "Mid", 9.0);
            t.execute(vec![w, sandbox("T")]).unwrap();
            let w = write(&t, "T", "East", 7.0);
            t.execute(vec![w, Op::DeleteSandbox { owner: "ann".into(), name: "T".into() }]).unwrap();
            commit_after_west(db, t);
        },
        |db| (inside(db), db.model().sandbox("ann", "T").is_some()),
    );
    assert_eq!(seen, (Some(vec![(vec!["Mid".into(), "Units".into()], CellValue::Number(9.0))]), false));
}

/// An annotation of a cell of an element a transaction added, deleted
/// by the transaction: gone on a cluster as on one node (on a cluster,
/// it was set after the delete, and stayed), while another stays at
/// the element it named, not at the other writer's.
#[test]
fn an_annotation_set_and_deleted_by_a_transaction_is_gone() {
    let note = |t: &Transaction<'_>, id: &str| Op::SetAnnotation {
        annotation: Annotation {
            id: id.into(),
            cube: "Sales".into(),
            coords: at(t, "Sales", &["East", "Units"]),
            text: "a note".into(),
            creator: "ann".into(),
            created_ms: 1,
            updated_by: None,
            updated_ms: None,
            extra: Vec::new(),
        },
    };
    let seen = on_both(
        |db| {
            let mut t = db.begin();
            t.execute(vec![add("Region", "East")]).unwrap();
            let (a, b) = (note(&t, "a"), note(&t, "b"));
            t.execute(vec![a, Op::DeleteAnnotation { id: "a".into() }, b]).unwrap();
            commit_after_west(db, t);
        },
        notes,
    );
    assert_eq!(seen, vec![("b".to_string(), vec!["East".to_string(), "Units".to_string()])]);
}

/// A data cube's cell of an element a transaction wrote, then deleted
/// and added again: empty on a cluster as on one node (on a cluster,
/// the write was named on the model as the transaction left it, and
/// landed on the element added again), and its other cells stay.
#[test]
fn a_data_cell_of_an_element_deleted_and_added_again_is_gone() {
    let seen = on_both(
        |db| {
            let mut t = db.begin();
            t.execute(vec![add("Region", "East")]).unwrap();
            let cells = [("East", 5.0), ("North", 3.0)]
                .map(|(r, v)| CellWrite { coords: at(&t, "Sales", &[r, "Units"]), value: CellValue::Number(v) });
            t.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: cells.into() }]).unwrap();
            t.execute(vec![delete("Region", "East"), add("Region", "East")]).unwrap();
            commit_after_west(db, t);
        },
        |db| ["East", "North", "West"].map(|r| units(db, r)),
    );
    assert_eq!(seen, [0.0, 3.0, 0.0]);
}

/// Data cube cells written by a run (alone, and with a model change of
/// its own, which commits on a cluster in two phases), where another
/// writer made their leaf East a consolidation, or deleted it and added
/// it again as a string, after the run began: the cells of East are
/// left out and
/// the rest commits, on a cluster as on one node. (On a cluster the
/// cells were taken by East's name alone: the run's shard write was
/// refused whole, or its value written into the string element.)
#[test]
fn a_data_cell_of_an_element_another_writer_retyped_is_left_out() {
    let string = Op::AddElement {
        dimension: "Region".into(),
        hierarchy: String::new(),
        name: "East".into(),
        element_type: ElementType::String,
    };
    let meanwhile: [Vec<Op>; 2] = [vec![edge("Region", "East", "North")], vec![delete("Region", "East"), string]];
    for (i, other) in meanwhile.into_iter().enumerate() {
        for own_change in [false, true] {
            let seen = on_both(
                |db| {
                    db.execute(vec![add("Region", "East")]).unwrap();
                    let mut t = db.begin();
                    if own_change {
                        t.execute(vec![add("Region", "Mid")]).unwrap();
                    }
                    // (Before the run writes the cube: a delete purges
                    // its cells, and waits for a writer that owns it.)
                    db.execute(other.clone()).unwrap();
                    let cells = [("East", 5.0), ("North", 3.0), ("South", 2.0)].map(|(r, v)| CellWrite {
                        coords: at(&t, "Sales", &[r, "Units"]),
                        value: CellValue::Number(v),
                    });
                    t.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: cells.into() }]).unwrap();
                    t.commit().unwrap();
                },
                |db| {
                    let d = db.model().dimension("Region").unwrap().clone();
                    let east = d.element(d.lookup("Region", "East").unwrap()).unwrap().etype;
                    let mid = d.lookup("Region", "Mid").is_ok();
                    let east_value = db.read_cell("Sales", &["East".into(), "Units".into()]).unwrap();
                    (east, east_value, units(db, "North"), units(db, "South"), mid)
                },
            );
            let east = match i {
                0 => (ElementType::Consolidated, CellValue::Number(3.0)),
                _ => (ElementType::String, CellValue::Number(0.0)),
            };
            assert_eq!(seen, (east.0, east.1, 3.0, 2.0, own_change), "{i} {own_change}");
        }
    }
}

/// Text cells of two consolidations of one name, each its own
/// hierarchy's, written by a run that also changes the model (its
/// cells go through the shard's prepared writes): two cells, on a
/// cluster as on one node. (The prepared writes took each name for one
/// element of it: both values went to one consolidation, the last.)
#[test]
fn text_cells_of_two_consolidations_of_one_name_stay_two() {
    let seen = on_both(
        |db| {
            let note = Op::AddElement {
                dimension: "Measure".into(),
                hierarchy: String::new(),
                name: "Note".into(),
                element_type: ElementType::String,
            };
            let total = |hierarchy: &str| Op::AddElement {
                dimension: "Region".into(),
                hierarchy: hierarchy.into(),
                name: "Total".into(),
                element_type: ElementType::Consolidated,
            };
            db.execute(vec![note, total(""), edge("Region", "Total", "North")]).unwrap();
            db.execute(vec![Op::CreateHierarchy { dimension: "Region".into(), name: "H2".into() }]).unwrap();
            db.execute(vec![total("H2")]).unwrap();
            let mut t = db.begin();
            t.execute(vec![add("Region", "Mid")]).unwrap();
            let model = t.model();
            let sales = model.cube("Sales").unwrap();
            let cells = [(ElementSpec::new("Total"), "one"), (ElementSpec::in_hierarchy("H2", "Total"), "two")].map(
                |(total, v)| CellWrite {
                    coords: model.resolve(sales, &[total, "Note".into()]).unwrap(),
                    value: CellValue::String(v.into()),
                },
            );
            drop(model);
            t.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: cells.into() }]).unwrap();
            commit_after_west(db, t);
        },
        |db| {
            let read = |total: ElementSpec| db.read_cell("Sales", &[total, "Note".into()]).unwrap();
            (read(ElementSpec::new("Total")), read(ElementSpec::in_hierarchy("H2", "Total")))
        },
    );
    assert_eq!(seen, (CellValue::String("one".into()), CellValue::String("two".into())));
}

/// A transaction on a cluster whose operations cannot be staged again
/// on the model it began on commits nothing and says so, as on one
/// node (its ids were sent as they were, for whatever elements have
/// them now).
#[test]
fn a_transaction_whose_ids_cannot_be_followed_commits_nothing_on_a_cluster() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    let mut t = db.begin();
    t.execute(vec![add("Region", "East")]).unwrap();
    let w = write_code(&t, "Region", "East", "E");
    t.execute(vec![w]).unwrap();
    transaction::FOR_CLUSTER_FAILS.with(|f| f.set(true));
    let failed = t.commit();
    transaction::FOR_CLUSTER_FAILS.with(|f| f.set(false));
    let failed = failed.unwrap_err().to_string();
    assert!(failed.contains("could not be followed"), "{failed}");
    assert!(db.model().dimension("Region").unwrap().lookup("Region", "East").is_err());
}

/// A run on a cluster that adds 100,000 elements and writes an
/// attribute of each commits in a time that goes with its operations:
/// each element is named once for the catalog and followed once there.
/// (Each write was looked at again after every later operation of the
/// run: some 5,000,000,000 looks.) It ends as on one node.
#[test]
fn a_large_run_commits_on_a_cluster_in_a_time_that_goes_with_its_operations() {
    const N: usize = 100_000;
    let mut took = Vec::new();
    let seen = on_both(
        |db| {
            let mut t = db.begin();
            let mut ops = Vec::with_capacity(2 * N);
            // (North and South are 0 and 1, the attribute Code 0.)
            for i in 0..N {
                ops.push(add("Region", &format!("E{i}")));
                ops.push(Op::WriteCells {
                    cube: format!("{ATTRIBUTES_PREFIX}Region"),
                    cells: vec![CellWrite {
                        coords: vec![(2 + i) as ElementId, 0],
                        value: CellValue::String(format!("c{i}")),
                    }],
                });
            }
            t.execute(ops).unwrap();
            transaction::ADDRESSES_NAMED.with(|n| n.set(0));
            let started = Instant::now();
            t.commit().unwrap();
            took.push(started.elapsed());
            let named = transaction::ADDRESSES_NAMED.with(|n| n.get());
            if db.config.sharding.role.is_some() {
                assert_eq!(named, 4 * N as u64, "each element and the attribute, named and followed once each");
            }
        },
        |db| {
            let d = db.model().dimension("Region").unwrap().clone();
            (d.default_hierarchy().unwrap().len(), code_of(db, "E0"), code_of(db, &format!("E{}", N - 1)))
        },
    );
    assert_eq!(seen, (N + 2, Some("c0".into()), Some(format!("c{}", N - 1))));
    assert!(took[1] < Duration::from_secs(60), "{took:?}");
}

/// The node a run is on, behind another node's model change that the
/// shard's leader has applied: the catalog's change is made as the
/// run's cells reach the shard, and the node catches up only when told
/// to follow the catalog.
struct Behind {
    node: OneNode,
    change: parking_lot::Mutex<Option<Vec<Op>>>,
    followed: AtomicBool,
}

impl Remote for Behind {
    fn execute(&self, database: &str, shard: Option<u32>, ops: Vec<Op>) -> Result<RemoteExecuted> {
        if shard.is_some() {
            if let Some(change) = self.change.lock().take() {
                self.node.execute(database, None, change)?;
            }
        }
        self.node.execute(database, shard, ops)
    }
    fn execute_as(&self, database: &str, shard: Option<u32>, ops: Vec<Op>, holder: &Holder) -> Result<RemoteExecuted> {
        if shard.is_some() {
            if let Some(change) = self.change.lock().take() {
                self.node.execute(database, None, change)?;
            }
        }
        self.node.execute_as(database, shard, ops, holder)
    }
    fn follow_catalog(&self, _: &str) {
        self.followed.store(true, Ordering::Release);
    }
    fn lock_cube(&self, d: &str, s: u32, c: &str, h: u64, w: Duration, l: Duration) -> Result<u64> {
        self.node.lock_cube(d, s, c, h, w, l)
    }
    fn unlock_cube(&self, d: &str, s: u32, c: &str, h: u64) -> Result<()> {
        self.node.unlock_cube(d, s, c, h)
    }
    fn renew_cube(&self, d: &str, s: u32, c: &str, h: u64, l: Duration) -> Result<bool> {
        self.node.renew_cube(d, s, c, h, l)
    }
    fn cube_cells(&self, d: &str, s: u32, c: &str, a: usize, b: usize) -> Result<Vec<CellWrite>> {
        self.node.cube_cells(d, s, c, a, b)
    }
    fn cube_cell_count(&self, d: &str, s: u32, c: &str) -> Result<u64> {
        self.node.cube_cell_count(d, s, c)
    }
    fn shard_applied_everywhere(&self, d: &str, s: u32, i: u64) -> Result<bool> {
        self.node.shard_applied_everywhere(d, s, i)
    }
    fn read_cells(&self, d: &str, s: u32, c: &str, x: Places) -> Result<Vec<CellValue>> {
        self.node.read_cells(d, s, c, x)
    }
    fn serves_reads(&self, d: &str, s: u32) -> bool {
        self.node.serves_reads(d, s)
    }
    fn leader_committed(&self, d: &str, s: u32) -> Option<u64> {
        self.node.leader_committed(d, s)
    }
    fn leaf_cells(&self, d: &str, s: u32, c: &str, u: Vec<ElementId>) -> Result<LeafCells> {
        self.node.leaf_cells(d, s, c, u)
    }
}

/// A run without model changes of its own, on a node that has not yet
/// applied another node's change of an element it wrote (a leaf made a
/// consolidation): the shard refuses the cell, the node follows the
/// catalog, and the run commits without that cell, as one node leaves
/// it out. (The run failed whole, nothing of it committed.)
#[test]
fn a_run_on_a_node_behind_the_catalog_drops_the_cells_another_node_changed() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    let behind = Arc::new(Behind {
        node: OneNode { db: parking_lot::Mutex::new(Arc::downgrade(&db)) },
        change: parking_lot::Mutex::new(Some(vec![
            add("Region", "Upper"),
            Op::AddEdge {
                dimension: "Region".into(),
                hierarchy: String::new(),
                parent: "North".into(),
                child: "Upper".into(),
                weight: 1.0,
            },
        ])),
        followed: AtomicBool::new(false),
    });
    db.set_remote(behind.clone());
    let mut t = db.begin();
    for (region, value) in [("North", 5.0), ("South", 7.0)] {
        let coords = at(&t, "Sales", &[region, "Units"]);
        t.write_one("Sales", coords, CellValue::Number(value), false).unwrap();
    }
    t.commit().unwrap();
    assert!(behind.followed.load(Ordering::Acquire), "the node did not follow the catalog");
    assert_eq!(units(&db, "South"), 7.0);
    assert_eq!(units(&db, "North"), 0.0, "the cell of the leaf made a consolidation was written");
}

/// The leader of shard 0 on another node, as the node a transaction runs
/// on sees it: the owner it has for the cube, and the cubes it was told
/// are given up. `leads`: whether this node leads the shard itself;
/// `lapsed`: whether its lease for reads has run out meanwhile.
struct Elsewhere {
    node: OneNode,
    leads: AtomicBool,
    lapsed: AtomicBool,
    owner: parking_lot::Mutex<u64>,
    given_up: parking_lot::Mutex<Vec<(String, u64)>>,
}

impl Elsewhere {
    fn of(db: &Arc<Database>, leads: bool) -> Arc<Elsewhere> {
        let elsewhere = Arc::new(Elsewhere {
            node: OneNode { db: parking_lot::Mutex::new(Arc::downgrade(db)) },
            leads: AtomicBool::new(leads),
            lapsed: AtomicBool::new(false),
            owner: parking_lot::Mutex::new(0),
            given_up: parking_lot::Mutex::new(Vec::new()),
        });
        db.set_remote(elsewhere.clone());
        elsewhere
    }
}

impl Remote for Elsewhere {
    fn execute(&self, database: &str, shard: Option<u32>, ops: Vec<Op>) -> Result<RemoteExecuted> {
        self.node.execute(database, shard, ops)
    }
    fn execute_as(&self, database: &str, shard: Option<u32>, ops: Vec<Op>, holder: &Holder) -> Result<RemoteExecuted> {
        self.node.execute_as(database, shard, ops, holder)
    }
    fn lock_cube(&self, _: &str, _: u32, cube: &str, holder: u64, _: Duration, _: Duration) -> Result<u64> {
        let mut owner = self.owner.lock();
        if *owner != 0 && *owner != holder {
            return Err(Error::LockTimeout(cube.to_string()));
        }
        *owner = holder;
        Ok(0)
    }
    fn unlock_cube(&self, _: &str, _: u32, cube: &str, holder: u64) -> Result<()> {
        let mut owner = self.owner.lock();
        if *owner == holder {
            *owner = 0;
        }
        self.given_up.lock().push((cube.to_string(), holder));
        Ok(())
    }
    fn renew_cube(&self, _: &str, _: u32, cube: &str, holder: u64, _: Duration) -> Result<bool> {
        match *self.owner.lock() == holder {
            true => Ok(true),
            false => Err(Error::invalid(format!("cube '{cube}' is no longer held for the work that asks to keep it"))),
        }
    }
    fn cube_cells(&self, d: &str, s: u32, c: &str, a: usize, b: usize) -> Result<Vec<CellWrite>> {
        self.node.cube_cells(d, s, c, a, b)
    }
    fn cube_cell_count(&self, d: &str, s: u32, c: &str) -> Result<u64> {
        self.node.cube_cell_count(d, s, c)
    }
    fn shard_applied_everywhere(&self, d: &str, s: u32, i: u64) -> Result<bool> {
        self.node.shard_applied_everywhere(d, s, i)
    }
    fn read_cells(&self, d: &str, s: u32, c: &str, x: Places) -> Result<Vec<CellValue>> {
        self.node.read_cells(d, s, c, x)
    }
    fn serves_reads(&self, _: &str, _: u32) -> bool {
        self.leads.load(Ordering::Acquire) && !self.lapsed.load(Ordering::Acquire)
    }
    fn leads_shard(&self, _: &str, _: u32) -> bool {
        self.leads.load(Ordering::Acquire)
    }
    fn leader_committed(&self, d: &str, s: u32) -> Option<u64> {
        self.node.leader_committed(d, s)
    }
    fn leaf_cells(&self, d: &str, s: u32, c: &str, u: Vec<ElementId>) -> Result<LeafCells> {
        self.node.leaf_cells(d, s, c, u)
    }
}

fn owner_of(db: &Database, cube: &str) -> Option<u64> {
    db.model().cube(cube).unwrap().owner_lease().map(|(tx, _)| tx)
}

/// A node that comes to lead a shard does not take up the ownership of a
/// transaction that has ended, told by a node that led the shard before
/// and was not told that the cube was given up (an owner gives its cube up
/// at the shard's leader only), and lets go of one its own copy has from
/// when it led the shard itself: the owner's node tells that the
/// transaction has ended. (Taken up, it was held for the rest of its
/// lease, fifteen seconds as configured, with every writer of the cube
/// waiting; so were the runs of a process on a cluster a node of which was
/// started again and again.) An ownership no node tells ended is taken up
/// as before.
#[test]
fn a_new_leader_does_not_take_up_the_cubes_of_transactions_that_have_ended() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    let lease = Duration::from_secs(15);
    // Told by a leader of before, and ended as its node tells.
    db.adopt_owners(0, &ShardOwners { owned: vec![("Sales".into(), 77, 13_000)], ended: vec![77] });
    assert_eq!(owner_of(&db, "Sales"), None);
    // In this node's own copy, from when it led the shard before.
    let c = db.model().cube("Sales").unwrap().clone();
    db.own_cube(&c, 78, Duration::ZERO, Some(lease)).unwrap();
    db.adopt_owners(0, &ShardOwners { owned: vec![], ended: vec![78] });
    assert_eq!(owner_of(&db, "Sales"), None);
    // (One no node tells ended.)
    db.adopt_owners(0, &ShardOwners { owned: vec![("Sales".into(), 79, 13_000)], ended: vec![77] });
    assert_eq!(owner_of(&db, "Sales"), Some(79));
    db.release_cube(&c, 79);

    // A transaction of this node that owned the cube at the shard's leader
    // is told ended to a node that asks, once it has: by its number, with
    // no cube and no time left.
    let elsewhere = Elsewhere::of(&db, false);
    let mut t = db.begin();
    let id = t.id();
    t.lock_cube("Sales").unwrap();
    assert_eq!(*elsewhere.owner.lock(), id);
    assert_eq!(db.owners_of_shard(0), ShardOwners { owned: vec![("Sales".to_string(), id, 15_000)], ended: vec![] });
    drop(t);
    assert_eq!(*elsewhere.owner.lock(), 0);
    assert_eq!(db.owners_of_shard(0), ShardOwners { owned: vec![], ended: vec![id] });
    // Its own ended transactions are not taken up by this node either.
    db.adopt_owners(0, &ShardOwners { owned: vec![("Sales".into(), id, 13_000)], ended: vec![] });
    assert_eq!(owner_of(&db, "Sales"), None);
}

/// The renewal of a cube's lease at the leader of its shard keeps the
/// cube for a transaction that owns it there, and takes it again for
/// nobody: not for one that has ended and given the cube up (the cube
/// stayed owned by the ended transaction for a lease, with every writer of
/// it waiting), nor for one that lost it there (see
/// `a_transaction_that_lost_its_cube_has_its_write_refused`).
#[test]
fn a_renewal_after_its_transaction_ended_gives_the_cube_up_again() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    let elsewhere = Elsewhere::of(&db, false);
    let lease = Duration::from_secs(15);
    // (A transaction that still owns the cube keeps it.)
    let mut t = db.begin();
    let id = t.id();
    t.lock_cube("Sales").unwrap();
    db.renew_at_leader(&*elsewhere, id, "Sales", 0, lease);
    assert_eq!(*elsewhere.owner.lock(), id);
    drop(t);
    assert_eq!(*elsewhere.owner.lock(), 0);
    // The renewal that was on its way when the transaction ended.
    db.renew_at_leader(&*elsewhere, id, "Sales", 0, lease);
    assert_eq!(*elsewhere.owner.lock(), 0);
}

/// A transaction that took a cube on the node that led the cube's shard,
/// and ends when another node leads it: the new leader took the ownership
/// up when it came to lead, and is told that the cube is given up (it held
/// it for a lease, with every writer of the cube waiting for a transaction
/// that had ended). While the node leads, nobody else is told.
#[test]
fn a_cube_taken_by_the_leader_is_given_up_at_the_node_that_leads_since() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    let elsewhere = Elsewhere::of(&db, true);
    let mut t = db.begin();
    t.lock_cube("Sales").unwrap();
    drop(t);
    assert_eq!(*elsewhere.given_up.lock(), vec![]);
    assert_eq!(db.owners_of_shard(0), ShardOwners::default());

    let mut t = db.begin();
    let id = t.id();
    t.lock_cube("Sales").unwrap();
    assert_eq!(owner_of(&db, "Sales"), Some(id));
    elsewhere.leads.store(false, Ordering::Release);
    drop(t);
    assert_eq!(owner_of(&db, "Sales"), None);
    assert_eq!(*elsewhere.given_up.lock(), vec![("Sales".to_string(), id)]);
    assert_eq!(db.owners_of_shard(0), ShardOwners { owned: vec![], ended: vec![id] });
}

/// Only a transaction's own node tells that it has ended. An ownership a
/// node that led the shard before tells with no time left (its lease runs
/// out within the millisecond) is not taken for an ended transaction: the
/// transaction may live on, owning its cubes at the shard's leader. (Taken
/// for ended, this node let go of the cube its own copy held for the
/// transaction and did not take up what the transaction's node told owned:
/// another writer got the cube while the transaction still wrote it.)
#[test]
fn an_ownership_told_with_no_time_left_is_not_taken_for_an_ended_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    let c = db.model().cube("Sales").unwrap().clone();
    db.own_cube(&c, 77, Duration::ZERO, Some(Duration::from_secs(15))).unwrap();
    let told = ShardOwners { owned: vec![("Sales".into(), 77, 0), ("Sales".into(), 77, 15_000)], ended: vec![] };
    db.adopt_owners(0, &told);
    assert_eq!(owner_of(&db, "Sales"), Some(77), "the cube of a transaction that lives on was let go");
    db.release_cube(&c, 77);
    db.adopt_owners(0, &told);
    assert_eq!(owner_of(&db, "Sales"), Some(77), "what its node told owned was not taken up");
}

/// The ended transactions a node tells are forgotten after two leases also
/// where no node comes to lead a shard: they were forgotten only then, and
/// a node that ran transactions for days without a change of leader kept
/// every one of them.
#[test]
fn ended_transactions_are_forgotten_without_a_change_of_leader() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    // (Two leases of fifteen seconds, and a second, ago.)
    let Some(long_ago) = Instant::now().checked_sub(Duration::from_secs(31)) else { return };
    db.ended_elsewhere.lock().push_back((long_ago, 1));
    db.owner_ended(2);
    assert_eq!(db.ended_elsewhere.lock().iter().map(|(_, tx)| *tx).collect::<Vec<_>>(), vec![2]);
}

/// A transaction that took a cube on the node that leads the cube's shard,
/// and ends while the node still leads it with its lease for reads run
/// out (a heartbeat late under load), tells no other node: the cube was
/// given up where it is owned. (Asked whether the node serves reads, the
/// end of every such transaction waited up to 600 ms a cube for a majority
/// to acknowledge the leader, and then sent the node itself the cube's
/// release.)
#[test]
fn a_cube_given_up_by_the_leader_with_its_read_lease_run_out_is_told_nobody() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    let elsewhere = Elsewhere::of(&db, true);
    let mut t = db.begin();
    t.lock_cube("Sales").unwrap();
    elsewhere.lapsed.store(true, Ordering::Release);
    drop(t);
    assert_eq!(owner_of(&db, "Sales"), None);
    assert_eq!(*elsewhere.given_up.lock(), vec![]);
    assert_eq!(db.owners_of_shard(0), ShardOwners::default());
}

/// Shard 0 led by this node or by another, with this database's copy of
/// the cube standing for the leader's: ownerships are taken, kept and
/// given up on it as the leader does, and the leader's writes are this
/// database's (`OneNode`). `leads`: whether this node leads the shard.
/// `transfers`: the cubes passed at the leader from one transaction to
/// another.
struct Led {
    node: OneNode,
    leads: AtomicBool,
    transfers: parking_lot::Mutex<Vec<(String, u64, u64)>>,
}

impl Led {
    fn of(db: &Arc<Database>, leads: bool) -> Arc<Led> {
        let led = Arc::new(Led {
            node: OneNode { db: parking_lot::Mutex::new(Arc::downgrade(db)) },
            leads: AtomicBool::new(leads),
            transfers: parking_lot::Mutex::new(Vec::new()),
        });
        db.set_remote(led.clone());
        led
    }

    fn db(&self) -> Arc<Database> {
        self.node.db.lock().upgrade().unwrap()
    }
}

impl Remote for Led {
    fn execute(&self, database: &str, shard: Option<u32>, ops: Vec<Op>) -> Result<RemoteExecuted> {
        self.node.execute(database, shard, ops)
    }
    fn execute_as(&self, database: &str, shard: Option<u32>, ops: Vec<Op>, holder: &Holder) -> Result<RemoteExecuted> {
        self.node.execute_as(database, shard, ops, holder)
    }
    fn lock_cube(&self, _: &str, _: u32, cube: &str, holder: u64, wait: Duration, lease: Duration) -> Result<u64> {
        let db = self.db();
        let c = db.model().cube(cube)?.clone();
        db.own_cube(&c, holder, wait, Some(lease))?;
        Ok(0)
    }
    fn unlock_cube(&self, _: &str, _: u32, cube: &str, holder: u64) -> Result<()> {
        let db = self.db();
        let c = db.model().cube(cube)?.clone();
        db.release_cube(&c, holder);
        Ok(())
    }
    fn renew_cube(&self, _: &str, _: u32, cube: &str, holder: u64, lease: Duration) -> Result<bool> {
        let db = self.db();
        let c = db.model().cube(cube)?.clone();
        db.renew_cube(&c, holder, lease).map(|()| true)
    }
    fn transfer_cube(&self, _: &str, _: u32, cube: &str, from: u64, to: u64, lease: Duration) -> Result<()> {
        self.transfers.lock().push((cube.to_string(), from, to));
        let db = self.db();
        let c = db.model().cube(cube)?.clone();
        db.transfer_cube(&c, from, to, lease)
    }
    fn cube_cells(&self, d: &str, s: u32, c: &str, a: usize, b: usize) -> Result<Vec<CellWrite>> {
        self.node.cube_cells(d, s, c, a, b)
    }
    fn cube_cell_count(&self, d: &str, s: u32, c: &str) -> Result<u64> {
        self.node.cube_cell_count(d, s, c)
    }
    fn shard_applied_everywhere(&self, d: &str, s: u32, i: u64) -> Result<bool> {
        self.node.shard_applied_everywhere(d, s, i)
    }
    fn read_cells(&self, d: &str, s: u32, c: &str, x: Places) -> Result<Vec<CellValue>> {
        self.node.read_cells(d, s, c, x)
    }
    fn serves_reads(&self, _: &str, _: u32) -> bool {
        self.leads.load(Ordering::Acquire)
    }
    fn leader_committed(&self, d: &str, s: u32) -> Option<u64> {
        self.node.leader_committed(d, s)
    }
    fn leaf_cells(&self, d: &str, s: u32, c: &str, u: Vec<ElementId>) -> Result<LeafCells> {
        self.node.leaf_cells(d, s, c, u)
    }
}

/// A transaction that took a cube while its node led the cube's shard
/// keeps it after another node has come to lead the shard: its node
/// renews the ownership the new leader took up. (Nothing renewed it: the
/// new leader held it for what it was told was left of the lease, and then
/// let another writer take the cube while the transaction still read and
/// wrote it.) One round of renewals is made here, with leases of a minute:
/// the database's own rounds come every five seconds.
#[test]
fn a_cube_taken_by_the_leader_stays_owned_once_another_node_leads() {
    let dir = tempfile::tempdir().unwrap();
    let db = region_with(dir.path(), true, |c| {
        c.engine.lock_lease_seconds = 60;
        c.engine.lock_wait_seconds = 1;
    });
    let led = Led::of(&db, true);
    let mut t = db.begin();
    let id = t.id();
    t.lock_cube("Sales").unwrap();
    assert_eq!(owner_of(&db, "Sales"), Some(id));
    // Another node leads the shard, and took the ownership up for what
    // was left of its lease.
    led.leads.store(false, Ordering::Release);
    let c = db.model().cube("Sales").unwrap().clone();
    c.release_owner(id);
    db.adopt_owners(0, &ShardOwners { owned: vec![("Sales".into(), id, 300)], ended: vec![] });
    db.renew_leases();
    std::thread::sleep(Duration::from_millis(500));
    let mut other = db.begin();
    let taken = other.lock_cube("Sales");
    assert!(
        matches!(taken, Err(Error::LockTimeout(_))),
        "another writer took the cube of a transaction that still runs: {taken:?}"
    );
    assert_eq!(owner_of(&db, "Sales"), Some(id));
    drop(other);
    drop(t);
    assert_eq!(owner_of(&db, "Sales"), None);
}

/// A transaction that has lost its cube at the leader of the cube's shard
/// (a leader that was not told of the ownership, or a lease that ran out
/// while its node was cut off) has its write refused, also after another
/// writer has had the cube, and a renewal does not take the cube again for
/// it. (The renewal took the cube again where the leader had no owner for
/// it, and the leader took the write of a transaction it knew no owner
/// for: written on what the transaction had read before the other writer
/// wrote, the other writer's value was lost.)
#[test]
fn a_transaction_that_lost_its_cube_has_its_write_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = region_with(dir.path(), true, |c| c.engine.lock_wait_seconds = 1);
    let led = Led::of(&db, false);
    let mut t = db.begin();
    let id = t.id();
    t.lock_cube("Sales").unwrap();
    assert_eq!(owner_of(&db, "Sales"), Some(id));
    let north = at(&t, "Sales", &["North", "Units"]);
    // Lost at the leader; another writer has the cube and lets it go.
    db.model().cube("Sales").unwrap().release_owner(id);
    let mut other = db.begin();
    other.write_one("Sales", north.clone(), CellValue::Number(7.0), false).unwrap();
    other.commit().unwrap();
    db.renew_at_leader(&*led, id, "Sales", 0, Duration::from_secs(15));
    assert_eq!(owner_of(&db, "Sales"), None, "a renewal took again the cube its transaction had lost");
    t.write_one("Sales", north, CellValue::Number(1.0), false).unwrap();
    let written = t.commit();
    assert!(written.is_err(), "the write of a transaction that had lost its cube was taken");
    led.leads.store(true, Ordering::Release);
    assert_eq!(units(&db, "North"), 7.0);
}

/// A transaction that commits and goes on keeps the cubes it locked by
/// name at the leader of their shard on another node: its heir owns them
/// there, with no gap. (They were given up there when the transaction
/// ended, and another writer could take them between the commit and the
/// heir's next read.)
#[test]
fn a_transaction_that_goes_on_keeps_the_cubes_it_locked_at_another_node() {
    let dir = tempfile::tempdir().unwrap();
    let db = region_with(dir.path(), true, |c| c.engine.lock_wait_seconds = 1);
    let led = Led::of(&db, false);
    let mut t = db.begin();
    let id = t.id();
    t.lock_cube("Sales").unwrap();
    let north = at(&t, "Sales", &["North", "Units"]);
    t.write_one("Sales", north.clone(), CellValue::Number(1.0), false).unwrap();
    t.commit_and_continue().unwrap();
    let heir = t.id();
    assert_ne!(heir, id);
    assert_eq!(owner_of(&db, "Sales"), Some(heir), "the heir does not own the cube locked by name");
    let mut other = db.begin();
    assert!(other.lock_cube("Sales").is_err(), "another writer took the cube between the commit and the heir");
    drop(other);
    // The heir writes as the cube's owner.
    t.write_one("Sales", north, CellValue::Number(2.0), false).unwrap();
    t.commit().unwrap();
    assert_eq!(owner_of(&db, "Sales"), None);
    led.leads.store(true, Ordering::Release);
    assert_eq!(units(&db, "North"), 2.0);
}

/// A transaction that took a cube by name while its node led the cube's
/// shard, and commits and goes on when another node leads it: the cube
/// passes to the heir at that leader too. (Passed in this node's copy
/// only, the leader kept it for the transaction that had ended, nothing
/// renewed it for the heir, and once its lease ran out another writer
/// could take it.)
#[test]
fn a_cube_taken_by_the_leader_passes_to_the_heir_at_the_node_that_leads_since() {
    let dir = tempfile::tempdir().unwrap();
    let db = region_with(dir.path(), true, |c| c.engine.lock_wait_seconds = 1);
    let led = Led::of(&db, true);
    let mut t = db.begin();
    let id = t.id();
    t.lock_cube("Sales").unwrap();
    led.leads.store(false, Ordering::Release);
    t.commit_and_continue().unwrap();
    let heir = t.id();
    assert_eq!(*led.transfers.lock(), vec![("Sales".to_string(), id, heir)]);
    assert_eq!(owner_of(&db, "Sales"), Some(heir));
    drop(t);
    assert_eq!(owner_of(&db, "Sales"), None);
}

/// A cube passed on at the leader of its shard, asked again (the answer
/// to the first was lost, and the request is made again): passed, and
/// kept for the heir. (Refused, the transaction that went on did not know
/// it owned the cube there and renewed nothing, and every writer of the
/// cube waited out the lease.) Not passed for a transaction that never
/// owned it.
#[test]
fn a_cube_passed_on_twice_stays_with_the_heir() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    let c = db.model().cube("Sales").unwrap().clone();
    let lease = Duration::from_secs(15);
    db.own_cube(&c, 7, Duration::from_secs(1), Some(lease)).unwrap();
    db.transfer_cube(&c, 7, 8, lease).unwrap();
    db.transfer_cube(&c, 7, 8, lease).unwrap();
    assert_eq!(owner_of(&db, "Sales"), Some(8));
    assert!(db.transfer_cube(&c, 9, 10, lease).is_err());
    assert_eq!(owner_of(&db, "Sales"), Some(8));
}

/// A transaction that changes the model and writes a cube commits in two
/// phases, and its shard's leader holds its writes to the cube's owner as
/// it holds a write of one shard: an increment of a cube another
/// transaction owns waits for it, and is refused once the wait runs out,
/// with nothing of the transaction committed or left prepared; once the
/// owner has ended, the same commit goes through. (The prepare was taken
/// for nobody and waited for nobody: the increment went into the cube
/// while its owner still read and wrote it.)
#[test]
fn a_commit_in_two_phases_waits_for_the_owner_of_a_cube_it_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = region_with(dir.path(), true, |c| c.engine.lock_wait_seconds = 1);
    let led = Led::of(&db, false);
    let mut owner = db.begin();
    owner.lock_cube("Sales").unwrap();
    let run = |db: &Database| {
        let mut t = db.begin();
        t.execute(vec![add("Region", "Mid")]).unwrap();
        let north = at(&t, "Sales", &["North", "Units"]);
        t.write_one("Sales", north, CellValue::Number(4.0), true).unwrap();
        t.commit()
    };
    let refused = run(&db);
    assert!(
        matches!(refused, Err(Error::LockTimeout(_))),
        "taken while another transaction owned the cube: {refused:?}"
    );
    assert!(db.model().dimension("Region").unwrap().lookup("Region", "Mid").is_err());
    assert_eq!(db.prepared_transactions(), 0);
    drop(owner);
    run(&db).unwrap();
    led.leads.store(true, Ordering::Release);
    assert_eq!(units(&db, "North"), 4.0);
    assert!(db.model().dimension("Region").unwrap().lookup("Region", "Mid").is_ok());
}

/// A transaction that has lost its cube at the leader of the cube's shard
/// and commits in two phases (it changes the model too) has its commit
/// refused, as a write of one shard is: nothing of it is committed or left
/// prepared, and another writer's value stays. (Its prepare was asked
/// nothing: its write went over what the other writer had written since
/// it read the cube.)
#[test]
fn a_commit_in_two_phases_of_a_transaction_that_lost_its_cube_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = region_with(dir.path(), true, |c| c.engine.lock_wait_seconds = 1);
    let led = Led::of(&db, false);
    let mut t = db.begin();
    let id = t.id();
    t.execute(vec![add("Region", "Mid")]).unwrap();
    let north = at(&t, "Sales", &["North", "Units"]);
    t.write_one("Sales", north.clone(), CellValue::Number(1.0), false).unwrap();
    assert_eq!(owner_of(&db, "Sales"), Some(id));
    // Lost at the leader; another writer has the cube and lets it go.
    db.model().cube("Sales").unwrap().release_owner(id);
    let mut other = db.begin();
    other.write_one("Sales", north, CellValue::Number(7.0), false).unwrap();
    other.commit().unwrap();
    let written = t.commit();
    assert!(written.is_err(), "the commit of a transaction that had lost its cube was taken");
    assert!(db.model().dimension("Region").unwrap().lookup("Region", "Mid").is_err());
    assert_eq!(db.prepared_transactions(), 0);
    led.leads.store(true, Ordering::Release);
    assert_eq!(units(&db, "North"), 7.0);
}

/// Shard 0 led by this node, whose commits of two-phase transactions wait
/// until `go` is set (`reached`: one is waiting).
struct CommitHeld {
    node: OneNode,
    reached: AtomicBool,
    go: AtomicBool,
}

impl Remote for CommitHeld {
    fn execute(&self, database: &str, shard: Option<u32>, ops: Vec<Op>) -> Result<RemoteExecuted> {
        if ops.iter().any(|o| matches!(o, Op::CommitTx { .. })) {
            self.reached.store(true, Ordering::Release);
            while !self.go.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        self.node.execute(database, shard, ops)
    }
    fn execute_as(&self, database: &str, shard: Option<u32>, ops: Vec<Op>, holder: &Holder) -> Result<RemoteExecuted> {
        self.node.execute_as(database, shard, ops, holder)
    }
    fn lock_cube(&self, d: &str, s: u32, c: &str, h: u64, w: Duration, l: Duration) -> Result<u64> {
        self.node.lock_cube(d, s, c, h, w, l)
    }
    fn unlock_cube(&self, d: &str, s: u32, c: &str, h: u64) -> Result<()> {
        self.node.unlock_cube(d, s, c, h)
    }
    fn renew_cube(&self, d: &str, s: u32, c: &str, h: u64, l: Duration) -> Result<bool> {
        self.node.renew_cube(d, s, c, h, l)
    }
    fn cube_cells(&self, d: &str, s: u32, c: &str, a: usize, b: usize) -> Result<Vec<CellWrite>> {
        self.node.cube_cells(d, s, c, a, b)
    }
    fn cube_cell_count(&self, d: &str, s: u32, c: &str) -> Result<u64> {
        self.node.cube_cell_count(d, s, c)
    }
    fn shard_applied_everywhere(&self, d: &str, s: u32, i: u64) -> Result<bool> {
        self.node.shard_applied_everywhere(d, s, i)
    }
    fn read_cells(&self, d: &str, s: u32, c: &str, x: Places) -> Result<Vec<CellValue>> {
        self.node.read_cells(d, s, c, x)
    }
    fn serves_reads(&self, _: &str, _: u32) -> bool {
        true
    }
    fn leader_committed(&self, d: &str, s: u32) -> Option<u64> {
        self.node.leader_committed(d, s)
    }
    fn leaf_cells(&self, d: &str, s: u32, c: &str, u: Vec<ElementId>) -> Result<LeafCells> {
        self.node.leaf_cells(d, s, c, u)
    }
}

/// A transaction that comes to own a cube while another transaction's
/// writes to it are prepared (a commit in two phases, decided and not yet
/// committed on the cube's shard) waits for them: what it reads of the cube
/// has them, and its write on what it read keeps them. (The prepared writes
/// counted as on their way only until the prepare was applied: the owner
/// read the cube without the increment, the commit put it in, and the
/// owner's write on what it had read took it out again.) A transaction
/// that asks for the cube at the leader while writes to it stay prepared
/// waits for them too, and gives up once its wait runs out.
#[test]
fn a_cube_owned_while_writes_to_it_are_prepared_waits_for_their_commit() {
    let dir = tempfile::tempdir().unwrap();
    let db = region_with(dir.path(), true, |c| c.engine.lock_wait_seconds = 2);
    let held = Arc::new(CommitHeld {
        node: OneNode { db: parking_lot::Mutex::new(Arc::downgrade(&db)) },
        reached: AtomicBool::new(false),
        go: AtomicBool::new(false),
    });
    db.set_remote(held.clone());
    // (Let go if the test fails before it lets the commit go itself.)
    struct Go<'a>(&'a AtomicBool);
    impl Drop for Go<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    std::thread::scope(|s| {
        let _go = Go(&held.go);
        let committing = s.spawn(|| {
            let mut t = db.begin();
            t.execute(vec![add("Region", "Mid")]).unwrap();
            let north = at(&t, "Sales", &["North", "Units"]);
            t.write_one("Sales", north, CellValue::Number(4.0), true).unwrap();
            t.commit().unwrap();
        });
        while !held.reached.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(db.prepared_transactions(), 1);
        // Asked for at the leader by another node's transaction: not had
        // while the writes stay prepared.
        let c = db.model().cube("Sales").unwrap().clone();
        let asked = db.own_cube(&c, 77, Duration::from_millis(300), Some(Duration::from_secs(15)));
        assert!(matches!(asked, Err(Error::LockTimeout(_))), "owned over prepared writes: {asked:?}");
        assert_eq!(owner_of(&db, "Sales"), None);
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            held.go.store(true, Ordering::Release);
        });
        let mut t = db.begin();
        t.lock_cube("Sales").unwrap();
        let c = t.model().cube("Sales").unwrap().clone();
        let north = at(&t, "Sales", &["North", "Units"]);
        let read = t.read_cell(&c, &north).unwrap().as_number().unwrap_or(0.0);
        committing.join().unwrap();
        t.write_one("Sales", north, CellValue::Number(read + 1.0), false).unwrap();
        t.commit().unwrap();
    });
    assert_eq!(db.prepared_transactions(), 0);
    assert_eq!(units(&db, "North"), 5.0, "the prepared increment was lost");
}

/// Two transactions that commit in two phases at once, each owning the
/// cube of one shard and incrementing the cube the other owns: each
/// shard's leader waits for the other owner, the waits run out, and both
/// commits are refused with nothing of either committed or left prepared
/// (neither holds the other up beyond its wait). Run again one after the
/// other, both go through.
#[test]
fn two_commits_in_two_phases_waiting_on_each_others_cube_both_give_up() {
    let dir = tempfile::tempdir().unwrap();
    let db = region_with(dir.path(), true, |c| {
        c.engine.lock_wait_seconds = 1;
        c.sharding.shards = 2;
        c.sharding.role = Some(crate::config::ClusterRole {
            node: 1,
            local_shards: vec![0, 1],
            catalog: true,
            follower_reads: false,
        });
    });
    let _led = Led::of(&db, true);
    db.execute(vec![Op::CreateCube { name: "Costs".into(), dimensions: vec!["Region".into(), "Measure".into()] }])
        .unwrap();
    let shard = |c: &str| db.model().cube(c).unwrap().shard();
    if shard("Costs") == shard("Sales") {
        db.move_cube("Costs", 1 - shard("Sales")).unwrap();
    }
    assert_ne!(shard("Costs"), shard("Sales"));
    let run = |mine: &str, theirs: &str, both: Option<&std::sync::Barrier>| {
        let mut t = db.begin();
        t.lock_cube(mine).unwrap();
        let north = at(&t, mine, &["North", "Units"]);
        t.write_one(mine, north.clone(), CellValue::Number(1.0), false).unwrap();
        t.write_one(theirs, north, CellValue::Number(10.0), true).unwrap();
        if let Some(both) = both {
            both.wait();
        }
        t.commit()
    };
    let both = std::sync::Barrier::new(2);
    let began = std::time::Instant::now();
    let (a, b) = std::thread::scope(|s| {
        let a = s.spawn(|| run("Sales", "Costs", Some(&both)));
        let b = s.spawn(|| run("Costs", "Sales", Some(&both)));
        (a.join().unwrap(), b.join().unwrap())
    });
    // (One whose wait runs out a little later than the other's may find
    // the other ended, and commit: never both.)
    assert!(matches!(a, Ok(_) | Err(Error::LockTimeout(_))), "{a:?}");
    assert!(matches!(b, Ok(_) | Err(Error::LockTimeout(_))), "{b:?}");
    assert!(a.is_err() || b.is_err(), "both commits went through");
    assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
    assert_eq!(db.prepared_transactions(), 0);
    let north = |c: &str| db.read_cell(c, &["North".into(), "Units".into()]).unwrap().as_number().unwrap_or(0.0);
    let seen = match (a.is_ok(), b.is_ok()) {
        (true, _) => (1.0, 10.0),
        (_, true) => (10.0, 1.0),
        _ => (0.0, 0.0),
    };
    assert_eq!((north("Sales"), north("Costs")), seen);
    run("Sales", "Costs", None).unwrap();
    run("Costs", "Sales", None).unwrap();
    // (The second wrote its own cube over the first one's increment.)
    assert_eq!((north("Sales"), north("Costs")), (11.0, 1.0));
    assert_eq!(db.prepared_transactions(), 0);
}

/// A transaction that comes to own a cube with another transaction's
/// writes to it left prepared, the catalog's decision on them made and
/// not sent to the shard (their coordinator lost the shard's answer, its
/// leader stopped), finishes them as decided and goes on at once: it reads
/// the committed writes, and not the aborted ones. (It waited for the
/// shard's leader to finish them after five seconds, or gave up first:
/// under runs that restart a node, every run that wrote the cube took five
/// seconds.)
#[test]
fn a_cube_owned_over_decided_prepared_writes_finishes_them_and_goes_on() {
    for commit in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db = region_with(dir.path(), true, |c| c.engine.lock_wait_seconds = 2);
        let north = {
            let t = db.begin();
            at(&t, "Sales", &["North", "Units"])
        };
        let txid = db
            .prepare_without_decision("Sales", &[CellWrite { coords: north.clone(), value: CellValue::Number(3.0) }])
            .unwrap();
        let shards = if commit { vec![0] } else { Vec::new() };
        db.execute(vec![Op::DecideTx { txid: txid.clone(), commit, shards }]).unwrap();
        assert_eq!(db.prepared_transactions(), 1);
        let began = std::time::Instant::now();
        let mut t = db.begin();
        t.lock_cube("Sales").unwrap();
        assert!(began.elapsed() < Duration::from_millis(1500), "{commit}: owned after {:?}", began.elapsed());
        assert_eq!(db.prepared_transactions(), 0, "{commit}");
        let c = t.model().cube("Sales").unwrap().clone();
        let read = t.read_cell(&c, &north).unwrap().as_number().unwrap_or(0.0);
        assert_eq!(read, if commit { 3.0 } else { 0.0 }, "{commit}");
        t.write_one("Sales", north, CellValue::Number(read + 1.0), false).unwrap();
        t.commit().unwrap();
        assert_eq!(units(&db, "North"), if commit { 4.0 } else { 1.0 }, "{commit}");
    }
}

/// Two nodes of a cluster, as their databases see it: an entry proposed
/// through either is prepared by it (as the leader prepares it) and
/// applied on both, in one order, as every replica applies it.
struct Pair {
    me: usize,
    all: Arc<parking_lot::Mutex<Vec<Weak<Database>>>>,
}

impl Pair {
    fn dbs(&self) -> Vec<Arc<Database>> {
        self.all.lock().iter().map(|d| d.upgrade().unwrap()).collect()
    }
}

impl Remote for Pair {
    fn execute(&self, database: &str, shard: Option<u32>, ops: Vec<Op>) -> Result<RemoteExecuted> {
        self.execute_as(database, shard, ops, &Holder::default())
    }
    fn execute_as(&self, _: &str, shard: Option<u32>, ops: Vec<Op>, holder: &Holder) -> Result<RemoteExecuted> {
        static APPLYING: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        let dbs = self.dbs();
        let leader = &dbs[self.me];
        let ts = now_ms() * 1000;
        if let Some(shard) = shard {
            let (write, accepted) = leader.prepare_shard(shard, &ops, holder)?;
            let _applying = APPLYING.lock();
            let lsn = leader.applied_lsn(Some(shard)) + 1;
            let outcomes: Vec<Result<u64>> =
                dbs.iter().map(|db| db.apply_shard_entry(shard, lsn, ts, &write, &ops).unwrap()).collect();
            drop(accepted);
            let lsn = outcomes.into_iter().nth(self.me).unwrap()?;
            return Ok(RemoteExecuted { lsn, catalog_lsn: write.catalog_lsn });
        }
        let ops = leader.prepare_catalog(ops)?;
        let _applying = APPLYING.lock();
        let lsn = leader.last_lsn() + 1;
        let outcomes: Vec<Result<u64>> = dbs.iter().map(|db| db.apply_catalog_entry(lsn, ts, &ops).unwrap()).collect();
        let lsn = outcomes.into_iter().nth(self.me).unwrap()?;
        Ok(RemoteExecuted { lsn, catalog_lsn: lsn })
    }
    fn lock_cube(&self, _: &str, _: u32, _: &str, _: u64, _: Duration, _: Duration) -> Result<u64> {
        Ok(0)
    }
    fn unlock_cube(&self, _: &str, _: u32, _: &str, _: u64) -> Result<()> {
        Ok(())
    }
    fn renew_cube(&self, _: &str, _: u32, _: &str, _: u64, _: Duration) -> Result<bool> {
        Ok(true)
    }
    fn cube_cells(&self, _: &str, _: u32, _: &str, _: usize, _: usize) -> Result<Vec<CellWrite>> {
        Ok(Vec::new())
    }
    fn cube_cell_count(&self, _: &str, _: u32, _: &str) -> Result<u64> {
        Ok(0)
    }
    fn shard_applied_everywhere(&self, _: &str, _: u32, _: u64) -> Result<bool> {
        Ok(true)
    }
    fn read_cells(&self, _: &str, _: u32, _: &str, _: Places) -> Result<Vec<CellValue>> {
        Ok(Vec::new())
    }
    fn serves_reads(&self, _: &str, _: u32) -> bool {
        true
    }
    fn leader_committed(&self, _: &str, _: u32) -> Option<u64> {
        None
    }
    fn leaf_cells(&self, _: &str, _: u32, _: &str, _: Vec<ElementId>) -> Result<LeafCells> {
        Ok(LeafCells::default())
    }
}

/// Two nodes whose limits on the changed cells one user's sandboxes hold
/// (`max_sandbox_cells_per_user`, a setting of each node) differ end with
/// the same sandboxes: a write past the limit of the node that proposes it
/// is refused before it is proposed, and an entry is applied on every node
/// whatever its own limit says. (Each node checked the limit as it applied
/// the entry: a write proposed through the node without a limit was
/// applied there and refused on the other, and the replicas went apart.)
#[test]
fn nodes_with_other_sandbox_limits_hold_the_same_sandboxes() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let all = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let dbs: Vec<Arc<Database>> = [0usize, 2]
        .into_iter()
        .zip(&dirs)
        .enumerate()
        .map(|(me, (most, dir))| {
            let mut c = DatabaseConfig::in_dir("D", dir.path());
            c.storage.sync_mode = SyncMode::Never;
            c.sharding.shards = 1;
            c.sharding.role = Some(crate::config::ClusterRole {
                node: 1,
                local_shards: vec![0],
                catalog: true,
                follower_reads: false,
            });
            c.max_sandbox_cells_per_user = most;
            let db = Database::open(c).unwrap();
            all.lock().push(Arc::downgrade(&db));
            db.set_remote(Arc::new(Pair { me, all: all.clone() }));
            db
        })
        .collect();
    let (free, limited) = (&dbs[0], &dbs[1]);
    free.execute(vec![
        Op::CreateDimension { name: "Region".into() },
        add("Region", "North"),
        add("Region", "South"),
        add("Region", "East"),
    ])
    .unwrap();
    free.execute(vec![Op::CreateDimension { name: "Measure".into() }, add("Measure", "Units")]).unwrap();
    free.execute(vec![Op::CreateCube { name: "Sales".into(), dimensions: vec!["Region".into(), "Measure".into()] }])
        .unwrap();
    free.execute(vec![Op::CreateSandbox { owner: "ann".into(), name: "S".into() }]).unwrap();
    let write = |db: &Database, region: &str| {
        let model = db.model();
        let c = model.cube("Sales").unwrap();
        let coords = model.resolve(c, &[region.into(), "Units".into()]).unwrap();
        db.execute(vec![Op::SandboxWrite {
            owner: "ann".into(),
            name: "S".into(),
            cube: "Sales".into(),
            cells: vec![CellWrite { coords, value: CellValue::Number(1.0) }],
        }])
    };
    write(limited, "North").unwrap();
    write(limited, "South").unwrap();
    // Past the limit of the node it is sent to: refused there, nowhere applied.
    let refused = write(limited, "East").unwrap_err();
    assert!(matches!(refused, Error::SandboxFull(_)), "{refused}");
    // Through the node without one: applied on both.
    write(free, "East").unwrap();
    free.execute(vec![Op::CopySandbox {
        owner: "ann".into(),
        name: "S".into(),
        to_owner: "ann".into(),
        to_name: "T".into(),
    }])
    .unwrap();
    let seen = |db: &Database| {
        let model = db.model();
        let s = |name: &str| model.sandbox("ann", name).map(|s| (s.changed_cells(), s.revision(), s.changes()));
        (db.last_lsn(), s("S"), s("T"))
    };
    assert_eq!(seen(free), seen(limited), "the replicas went apart");
    assert_eq!(seen(free).1.unwrap().0, 3);
    assert_eq!(seen(free).2.unwrap().0, 3);
}

/// Writes into a sandbox staged by a transaction one after another (a
/// process writing cell by cell) are written into the cells its model
/// holds of the sandbox, not into a copy of them each: the cells are
/// copied once, at the first write, and not again, also after a read.
/// (Each write staged the model anew and copied every cell the sandbox
/// held of the cube: a sandbox of a million cells, 12 ms a write.)
#[test]
fn writes_into_a_sandbox_staged_one_by_one_copy_its_cells_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), false);
    let write = |t: &Transaction<'_>, region: &str, v: f64| Op::SandboxWrite {
        owner: "ann".into(),
        name: "S".into(),
        cube: "Sales".into(),
        cells: vec![CellWrite { coords: at(t, "Sales", &[region, "Units"]), value: CellValue::Number(v) }],
    };
    let mut t = db.begin();
    let w = write(&t, "North", 1.0);
    db.execute(vec![w]).unwrap();
    let held = |t: &Transaction<'_>| t.model().sandbox("ann", "S").unwrap().cells_at("Sales").unwrap();
    let w = write(&t, "North", 2.0);
    t.execute(vec![w]).unwrap();
    let first = held(&t);
    for v in [3.0, 4.0] {
        let w = write(&t, "South", v);
        t.execute(vec![w]).unwrap();
        let _ = t.read_cell(&t.model().cube("Sales").unwrap().clone(), &at(&t, "Sales", &["North", "Units"]));
        assert_eq!(held(&t), first, "the cells were copied");
    }
    // A write refused stages nothing of its batch.
    let ok = write(&t, "North", 7.0);
    let bad = Op::SandboxWrite {
        owner: "ann".into(),
        name: "S".into(),
        cube: "Sales".into(),
        cells: vec![CellWrite { coords: vec![0], value: CellValue::Number(1.0) }],
    };
    assert!(t.execute(vec![ok, bad]).is_err());
    let s = t.model().sandbox("ann", "S").unwrap().changes();
    assert_eq!(
        s[0].1.iter().map(|c| c.value.clone()).collect::<Vec<_>>(),
        vec![CellValue::Number(2.0), CellValue::Number(4.0)]
    );
    t.commit().unwrap();
    assert_eq!(inside(&db).unwrap().len(), 2);
}

/// On a cluster, an entry of writes into sandboxes is written into the
/// sandboxes' cells in place on every node, as on one node, not into a copy
/// of them each (a sandbox of a million cells: 12 ms a write of one cell,
/// with the gate held alone); an entry one of whose writes is refused
/// writes none, on a cluster as on one node.
#[test]
fn writes_into_a_sandbox_on_a_cluster_are_written_in_place() {
    let seen = on_both(
        |db| {
            let model = db.model();
            let c = model.cube("Sales").unwrap().clone();
            let at = |r: &str| model.resolve(&c, &[r.into(), "Units".into()]).unwrap();
            let write = |r: &str, v: f64| Op::SandboxWrite {
                owner: "ann".into(),
                name: "S".into(),
                cube: "Sales".into(),
                cells: vec![CellWrite { coords: at(r), value: CellValue::Number(v) }],
            };
            db.execute(vec![write("North", 1.0)]).unwrap();
            let held = || db.model().sandbox("ann", "S").unwrap().cells_at("Sales").unwrap();
            let first = held();
            db.execute(vec![write("South", 2.0), write("North", 3.0)]).unwrap();
            assert_eq!(held(), first, "the cells were copied");
            let bad = Op::SandboxWrite {
                owner: "ann".into(),
                name: "S".into(),
                cube: "Sales".into(),
                cells: vec![CellWrite { coords: vec![0], value: CellValue::Number(1.0) }],
            };
            assert!(db.execute(vec![write("North", 9.0), bad]).is_err());
        },
        |db| (inside(db), db.model().sandbox("ann", "S").unwrap().revision()),
    );
    let units = |r: &str, v: f64| (vec![r.to_string(), "Units".to_string()], CellValue::Number(v));
    assert_eq!(seen, (Some(vec![units("North", 3.0), units("South", 2.0)]), 3));
}

/// On a cluster an entry of writes into two sandboxes is seen whole or not
/// at all: each sandbox it writes is held until all are written, as on one
/// node. (Each was written and let go of in turn: with the second held, a
/// reader saw the first written and the second not.)
#[test]
fn an_entry_of_writes_into_two_sandboxes_is_seen_whole() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    db.execute(vec![Op::CreateSandbox { owner: "ann".into(), name: "T".into() }]).unwrap();
    let model = db.model();
    let c = model.cube("Sales").unwrap().clone();
    let coords = model.resolve(&c, &["North".into(), "Units".into()]).unwrap();
    let write = |name: &str| Op::SandboxWrite {
        owner: "ann".into(),
        name: name.into(),
        cube: "Sales".into(),
        cells: vec![CellWrite { coords: coords.clone(), value: CellValue::Number(1.0) }],
    };
    let ops = vec![write("S"), write("T")];
    let (s, t) = (model.sandbox("ann", "S").unwrap().clone(), model.sandbox("ann", "T").unwrap().clone());
    let lsn = db.last_lsn() + 1;
    let held = t.writer();
    std::thread::scope(|scope| {
        let applied = scope.spawn(|| db.apply_catalog_entry(lsn, now_ms() * 1000, &ops).unwrap().unwrap());
        std::thread::sleep(Duration::from_millis(300));
        assert_ne!(s.try_changed_cells(), Some(1), "half of the entry was seen");
        drop(held);
        assert_eq!(applied.join().unwrap(), lsn);
    });
    assert_eq!((s.changed_cells(), t.changed_cells()), (1, 1));
}

/// Cube Flags beside Sales, and a rule of Sales that calculates a
/// region's Units while its flag is set.
fn flagged(db: &Database) {
    db.execute(vec![Op::CreateCube { name: "Flags".into(), dimensions: vec!["Region".into(), "Measure".into()] }])
        .unwrap();
    let rules = "['Units'] = N: IF(DB('Flags', !Region, 'Units') > 0, 100, STET);";
    db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: Some(rules.into()) }]).unwrap();
}

/// The flag of `region` set to `v`.
fn flag(db: &Database, region: &str, v: f64) {
    db.write_cell("Flags", &[region.into(), "Units".into()], v).unwrap();
}

/// `region`'s Units written into sandbox S of ann.
fn into_s(db: &Database, region: &str, v: f64) {
    let t = db.begin();
    let coords = at(&t, "Sales", &[region, "Units"]);
    drop(t);
    db.execute(vec![Op::SandboxWrite {
        owner: "ann".into(),
        name: "S".into(),
        cube: "Sales".into(),
        cells: vec![CellWrite { coords, value: CellValue::Number(v) }],
    }])
    .unwrap();
}

fn publish_s() -> Op {
    Op::PublishSandbox { owner: "ann".into(), name: "S".into(), at_revision: None }
}

/// A publish leaves out a cell a rule calculates (its rule reads another
/// cube) on a cluster as on one node: what the groups take, and every
/// node applies, is the writes it came to, not the publish.
#[test]
fn a_publish_leaves_a_rules_cell_out_on_a_cluster_as_on_one_node() {
    let seen = on_both(
        |db| {
            flagged(db);
            into_s(db, "North", 5.0);
            into_s(db, "South", 6.0);
            flag(db, "North", 1.0);
            db.execute(vec![publish_s()]).unwrap();
            assert_eq!(units(db, "North"), 100.0);
            db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: None }]).unwrap();
        },
        |db| (inside(db), units(db, "North"), units(db, "South")),
    );
    assert_eq!(seen, (Some(Vec::new()), 0.0, 6.0));
}

/// Which cells a rule calculates is decided as the publish commits, under
/// the gate, not when it was staged: a flag another writer clears or sets
/// in between, in another cube, decides it either way.
#[test]
fn a_publish_decides_the_rules_cells_as_it_commits() {
    for set in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = region(dir.path(), false);
        flagged(&db);
        into_s(&db, "North", 5.0);
        flag(&db, "North", if set { 0.0 } else { 1.0 });
        let mut t = db.begin();
        t.execute(vec![publish_s()]).unwrap();
        transaction::BEFORE_GATE.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |db: &Database| flag(db, "North", if set { 1.0 } else { 0.0 })))
        });
        t.commit().unwrap();
        assert_eq!(inside(&db), Some(Vec::new()), "{set}");
        db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: None }]).unwrap();
        // Set in between: left out. Cleared in between: written.
        assert_eq!(units(&db, "North"), if set { 0.0 } else { 5.0 }, "{set}");
    }
}

/// `region`'s flag written into sandbox S of ann.
fn flag_in_s(db: &Database, region: &str, v: f64) {
    let t = db.begin();
    let coords = at(&t, "Flags", &[region, "Units"]);
    drop(t);
    db.execute(vec![Op::SandboxWrite {
        owner: "ann".into(),
        name: "S".into(),
        cube: "Flags".into(),
        cells: vec![CellWrite { coords, value: CellValue::Number(v) }],
    }])
    .unwrap();
}

/// A publish that changes the flag (in another cube) of a cell it also
/// publishes judges that cell on the flag as it was, alone and on a
/// cluster alike, and is not refused: flag cleared, the cell the rule
/// calculated stays left out (the base's own cell shows, as the sandbox
/// showed it); flag set, the cell is written and the rule's value shows
/// over it, as the sandbox showed it.
#[test]
fn a_publish_that_changes_a_flag_in_another_cube_judges_on_the_flag_before() {
    for set in [false, true] {
        let seen = on_both(
            |db| {
                flagged(db);
                into_s(db, "North", 5.0);
                flag(db, "North", if set { 0.0 } else { 1.0 });
                flag_in_s(db, "North", if set { 1.0 } else { 0.0 });
                db.execute(vec![publish_s()]).unwrap();
            },
            |db| (inside(db), units(db, "North")),
        );
        assert_eq!(seen, (Some(Vec::new()), if set { 100.0 } else { 0.0 }), "{set}");
    }
}

/// On a cluster, a rule that comes to calculate a cell between the moment
/// the publish is worked out and the moment its shard takes the write:
/// the publish is worked out again and leaves the cell out. (It failed
/// whole with the rule's refusal, and the sandbox kept every cell.)
#[test]
fn a_publish_on_a_cluster_is_worked_out_again_when_a_rule_comes_to_calculate_a_cell() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    flagged(&db);
    into_s(&db, "North", 5.0);
    into_s(&db, "South", 6.0);
    transaction::PUBLISH_RESOLVED.with(|h| {
        *h.borrow_mut() = Some(Box::new(|db: &Database| flag(db, "North", 1.0)));
    });
    db.execute(vec![publish_s()]).unwrap();
    assert_eq!(inside(&db), Some(Vec::new()));
    assert_eq!((units(&db, "North"), units(&db, "South")), (100.0, 6.0));
    db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: None }]).unwrap();
    assert_eq!(units(&db, "North"), 0.0);
}

/// A write of a cell a rule calculates, beside a model change, is refused
/// on a cluster as on one node, and nothing of it is written. (It went
/// through the two-phase commit, which asked nothing of the cells, and the
/// value was stored under the rule, to show once the rule let go.)
#[test]
fn a_cell_a_rule_calculates_is_refused_beside_a_model_change_on_a_cluster_too() {
    let seen = on_both(
        |db| {
            flagged(db);
            flag(db, "North", 1.0);
            let t = db.begin();
            let coords = at(&t, "Sales", &["North", "Units"]);
            drop(t);
            let write = Op::WriteCells {
                cube: "Sales".into(),
                cells: vec![CellWrite { coords, value: CellValue::Number(7.0) }],
            };
            let refused = db.execute(vec![write, Op::CreateDimension { name: "Year".into() }]);
            assert!(matches!(refused, Err(Error::RuleApplies(_))), "{refused:?}");
            db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: None }]).unwrap();
        },
        |db| (units(db, "North"), db.model().dimension("Year").is_ok()),
    );
    assert_eq!(seen, (0.0, false));
}

/// `meanwhile` run once by this thread's next two-phase commit, after the
/// node that sends it has checked its writes and before the shards prepare
/// them.
fn before_prepare(meanwhile: impl FnOnce(&Database) + 'static) {
    twophase::BEFORE_PREPARE.with(|h| *h.borrow_mut() = Some(Box::new(meanwhile)));
}

/// A lock on cube Sales for bob (`None`: taken off).
fn lock_sales(owner: Option<&str>) -> Op {
    Op::SetLock { target: LockTarget::Cube("Sales".into()), owner: owner.map(String::from) }
}

/// North's Units at 7 beside a model change: a commit in two phases.
fn seven_beside_a_change(db: &Database) -> Result<u64> {
    let t = db.begin();
    let coords = at(&t, "Sales", &["North", "Units"]);
    drop(t);
    let write =
        Op::WriteCells { cube: "Sales".into(), cells: vec![CellWrite { coords, value: CellValue::Number(7.0) }] };
    db.execute(vec![write, Op::CreateDimension { name: "Year".into() }])
}

/// A rule that comes to calculate a cell between the check of the node
/// that sends a two-phase commit and the prepare of the cell's shard: the
/// shard refuses the prepare, and nothing of the transaction is committed.
/// (Only the sending node asked: the value was written under the rule,
/// and showed once the rule let go of the cell.)
#[test]
fn a_cell_a_rule_comes_to_calculate_before_its_shard_prepares_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    flagged(&db);
    before_prepare(|db| flag(db, "North", 1.0));
    let refused = seven_beside_a_change(&db);
    assert!(matches!(refused, Err(Error::RuleApplies(_))), "{refused:?}");
    assert_eq!(db.prepared_transactions(), 0);
    db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: None }]).unwrap();
    assert_eq!((units(&db, "North"), db.model().dimension("Year").is_ok()), (0.0, false));
}

/// A publish whose cell a rule comes to calculate between the sending
/// node's check and the shard's prepare: refused at the prepare, worked
/// out again, and the cell is left out. (It was written under the rule.)
#[test]
fn a_publish_leaves_out_a_cell_a_rule_comes_to_calculate_before_its_shard_prepares() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    flagged(&db);
    into_s(&db, "North", 5.0);
    into_s(&db, "South", 6.0);
    before_prepare(|db| flag(db, "North", 1.0));
    db.execute(vec![publish_s()]).unwrap();
    assert_eq!(inside(&db), Some(Vec::new()));
    assert_eq!((units(&db, "North"), units(&db, "South")), (100.0, 6.0));
    db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: None }]).unwrap();
    assert_eq!(units(&db, "North"), 0.0);
}

/// A lock set on a cube between the sending node's check and the shard's
/// prepare refuses a two-phase write of it, and a publish whole (the
/// sandbox keeps its cells), as a lock refuses a write on one node.
#[test]
fn a_lock_set_before_the_shard_prepares_refuses_the_write_and_the_publish() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), true);
    before_prepare(|db| {
        db.execute(vec![lock_sales(Some("bob"))]).unwrap();
    });
    let refused = seven_beside_a_change(&db);
    assert!(matches!(refused, Err(Error::AccessDenied { .. })), "{refused:?}");
    db.execute(vec![lock_sales(None)]).unwrap();
    assert_eq!((units(&db, "North"), db.model().dimension("Year").is_ok()), (0.0, false));
    into_s(&db, "North", 5.0);
    before_prepare(|db| {
        db.execute(vec![lock_sales(Some("bob"))]).unwrap();
    });
    let refused = db.execute(vec![publish_s()]);
    assert!(matches!(refused, Err(Error::AccessDenied { .. })), "{refused:?}");
    assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 1);
    db.execute(vec![lock_sales(None)]).unwrap();
    db.execute(vec![publish_s()]).unwrap();
    assert_eq!((units(&db, "North"), db.prepared_transactions()), (5.0, 0));
}

/// Publishes of this thread whose writes worked out before the gate were
/// kept under it.
fn kept() -> u32 {
    transaction::PUBLISHES_KEPT.with(std::cell::Cell::get)
}

/// ann's S published on a database alone, `meanwhile` run just before the
/// commit takes the gate; whether the writes worked out before it were
/// kept.
fn publish_with(db: &Database, meanwhile: impl FnOnce(&Database) + 'static) -> bool {
    let before = kept();
    transaction::BEFORE_GATE.with(|h| *h.borrow_mut() = Some(Box::new(meanwhile)));
    db.execute(vec![publish_s()]).unwrap();
    kept() == before + 1
}

/// A publish is worked out before the commit takes the gate, and what it
/// came to is kept under the gate when nothing it depends on has changed:
/// nothing written meanwhile, or a cube its rules do not read. A write to
/// a cube the rules' condition reads, landing in between, has it worked
/// out again under the gate, and the cell it now calculates is left out.
#[test]
fn a_publish_worked_out_before_the_gate_is_kept_only_while_its_inputs_stay() {
    for (case, other) in [("nothing", None), ("another cube", Some("Other")), ("the flags", Some("Flags"))] {
        let dir = tempfile::tempdir().unwrap();
        let db = region(dir.path(), false);
        flagged(&db);
        db.execute(vec![Op::CreateCube { name: "Other".into(), dimensions: vec!["Region".into(), "Measure".into()] }])
            .unwrap();
        into_s(&db, "North", 5.0);
        into_s(&db, "South", 6.0);
        let kept = publish_with(&db, move |db| {
            if let Some(cube) = other {
                db.write_cell(cube, &["North".into(), "Units".into()], 1.0).unwrap();
            }
        });
        assert_eq!(kept, other != Some("Flags"), "{case}");
        assert_eq!(inside(&db), Some(Vec::new()), "{case}");
        db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: None }]).unwrap();
        let north = if other == Some("Flags") { 0.0 } else { 5.0 };
        assert_eq!((units(&db, "North"), units(&db, "South")), (north, 6.0), "{case}");
    }
}

/// A publish whose rules read the clock is worked out again under the gate:
/// what it depends on cannot be known to stay.
#[test]
fn a_publish_whose_rules_read_the_clock_is_worked_out_under_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), false);
    let rules = "['Units'] = N: IF(NOW() > 1e12, 100, STET);";
    db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: Some(rules.into()) }]).unwrap();
    into_s(&db, "North", 5.0);
    assert!(!publish_with(&db, |_| {}));
    db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: None }]).unwrap();
    assert_eq!(units(&db, "North"), 5.0);
}

/// A cluster of one node, as [`OneNode`], whose shard `away` is led by
/// another node: this node holds a copy of it and serves no read of it,
/// and a read of its cells is answered as the other node has them
/// (`there`, every cell).
struct Apart {
    one: OneNode,
    away: u32,
    there: parking_lot::Mutex<f64>,
}

impl Remote for Apart {
    fn execute(&self, database: &str, shard: Option<u32>, ops: Vec<Op>) -> Result<RemoteExecuted> {
        self.one.execute(database, shard, ops)
    }
    fn execute_as(&self, database: &str, shard: Option<u32>, ops: Vec<Op>, holder: &Holder) -> Result<RemoteExecuted> {
        self.one.execute_as(database, shard, ops, holder)
    }
    fn lock_cube(&self, d: &str, s: u32, c: &str, h: u64, w: Duration, l: Duration) -> Result<u64> {
        self.one.lock_cube(d, s, c, h, w, l)
    }
    fn unlock_cube(&self, d: &str, s: u32, c: &str, h: u64) -> Result<()> {
        self.one.unlock_cube(d, s, c, h)
    }
    fn renew_cube(&self, d: &str, s: u32, c: &str, h: u64, l: Duration) -> Result<bool> {
        self.one.renew_cube(d, s, c, h, l)
    }
    fn cube_cells(&self, d: &str, s: u32, c: &str, a: usize, b: usize) -> Result<Vec<CellWrite>> {
        self.one.cube_cells(d, s, c, a, b)
    }
    fn cube_cell_count(&self, d: &str, s: u32, c: &str) -> Result<u64> {
        self.one.cube_cell_count(d, s, c)
    }
    fn shard_applied_everywhere(&self, d: &str, s: u32, i: u64) -> Result<bool> {
        self.one.shard_applied_everywhere(d, s, i)
    }
    fn read_cells(&self, _: &str, shard: u32, _: &str, places: Places) -> Result<Vec<CellValue>> {
        assert_eq!(shard, self.away, "a cell of a shard this node leads was read remotely");
        Ok(vec![CellValue::Number(*self.there.lock()); places.len()])
    }
    fn serves_reads(&self, _: &str, shard: u32) -> bool {
        shard != self.away
    }
    fn leader_committed(&self, d: &str, s: u32) -> Option<u64> {
        self.one.leader_committed(d, s)
    }
    fn leaf_cells(&self, d: &str, s: u32, c: &str, u: Vec<ElementId>) -> Result<LeafCells> {
        self.one.leaf_cells(d, s, c, u)
    }
}

/// A plain write of a cell whose rule's condition reads a cube led by
/// another node is judged, at the leader of the written cube's shard, on
/// that cube as the other node has it, not on this node's copy of it:
/// the flag set there and not here refuses the write of the cell the rule
/// calculates, and the flag set here and cleared there lets it through.
/// (The copy was read: the first was written under the rule, the second
/// refused.)
#[test]
fn a_plain_write_is_judged_on_the_cube_its_rule_reads_where_that_cube_is_led() {
    for (here, there) in [(0.0, 1.0), (1.0, 0.0)] {
        let dir = tempfile::tempdir().unwrap();
        let db = region_with(dir.path(), true, |c| {
            c.sharding.shards = 2;
            c.sharding.role = Some(crate::config::ClusterRole {
                node: 1,
                local_shards: vec![0, 1],
                catalog: true,
                follower_reads: false,
            });
        });
        let sales = db.model().cube("Sales").unwrap().shard();
        let away = 1 - sales;
        let one = OneNode { db: parking_lot::Mutex::new(Arc::downgrade(&db)) };
        db.set_remote(Arc::new(Apart { one, away, there: parking_lot::Mutex::new(there) }));
        db.execute(vec![
            Op::CreateCube { name: "Flags".into(), dimensions: vec!["Region".into(), "Measure".into()] },
            Op::AssignShard { cube: "Flags".into(), shard: away },
        ])
        .unwrap();
        let rules = "['Units'] = N: IF(DB('Flags', !Region, 'Units') > 0, 100, STET);";
        db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: Some(rules.into()) }]).unwrap();
        if here > 0.0 {
            flag(&db, "North", here);
        }
        let written = db.write_cell("Sales", &["North".into(), "Units".into()], 7.0);
        match there > 0.0 {
            true => assert!(matches!(written, Err(Error::RuleApplies(_))), "{written:?}"),
            false => {
                written.unwrap();
                assert_eq!(db.routed(|| units(&db, "North")), 7.0);
            }
        }
    }
}

/// Times this thread worked out what a publish comes to.
fn worked_out() -> u32 {
    transaction::PUBLISHES_WORKED_OUT.with(std::cell::Cell::get)
}

/// A publish sent on its own on a database alone (`Database::execute`) is
/// worked out once before the commit takes the gate, and once more under
/// it only where something it depends on changed in between: not also as
/// it is taken, where what it came to was never used. What that refused is
/// refused as before, with the same errors and before the gate: a sandbox
/// that is gone, one changed since the revision asked for, a lock.
#[test]
fn a_publish_on_its_own_is_worked_out_once_a_commit_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let db = region(dir.path(), false);
    flagged(&db);
    into_s(&db, "North", 5.0);
    into_s(&db, "South", 6.0);
    let before = (worked_out(), kept());
    db.execute(vec![publish_s()]).unwrap();
    assert_eq!((worked_out(), kept()), (before.0 + 1, before.1 + 1));
    assert_eq!((units(&db, "North"), units(&db, "South")), (5.0, 6.0));
    // A write the rule's condition reads, in between: worked out again
    // under the gate, and the cell it now calculates left out.
    into_s(&db, "North", 7.0);
    let before = worked_out();
    assert!(!publish_with(&db, |db| flag(db, "North", 1.0)));
    assert_eq!(worked_out(), before + 2);
    db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: None }]).unwrap();
    assert_eq!(units(&db, "North"), 5.0);
    // Refused before the gate, with the errors staging gave.
    let refused = |db: &Database, op: Op| {
        transaction::BEFORE_GATE.with(|h| *h.borrow_mut() = Some(Box::new(|_: &Database| panic!("the gate"))));
        let e = db.execute(vec![op]).unwrap_err();
        transaction::BEFORE_GATE.with(|h| *h.borrow_mut() = None);
        e
    };
    let gone = Op::PublishSandbox { owner: "ann".into(), name: "Nope".into(), at_revision: None };
    assert!(matches!(refused(&db, gone), Error::NotFound { kind: "Sandbox", .. }));
    into_s(&db, "North", 8.0);
    let revision = db.model().sandbox("ann", "S").unwrap().revision();
    let stale = Op::PublishSandbox { owner: "ann".into(), name: "S".into(), at_revision: Some(revision - 1) };
    let e = refused(&db, stale);
    assert!(matches!(&e, Error::Invalid(m) if m.contains("was changed while it was published")), "{e:?}");
    db.execute(vec![lock_sales(Some("bob"))]).unwrap();
    let e = refused(&db, publish_s());
    assert!(matches!(e, Error::AccessDenied { .. }), "{e:?}");
    db.execute(vec![lock_sales(None)]).unwrap();
    assert_eq!(db.model().sandbox("ann", "S").unwrap().changed_cells(), 1);
    db.execute(vec![publish_s()]).unwrap();
    assert_eq!(units(&db, "North"), 8.0);
}
