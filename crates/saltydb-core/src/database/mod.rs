//! The database: transactions, durability, recovery and shards.
//!
//! # Shards
//! Cube cell data is partitioned into **shards** (groups of whole cubes,
//! see `docs/design/sharding.md`). Each shard has its own transaction log
//! (`<data>/shards/<id>/`) and an executor whose worker threads are pinned to
//! one NUMA node; all mutations of the shard's cell stores run there, so
//! their memory is NUMA-local. The **catalog log** (`<data>/`) records model
//! changes (dimensions, cubes, attributes, placement) plus the rare cell
//! transactions that span several shards.
//!
//! Every shard record is tagged with the catalog LSN it was validated
//! against. Recovery merges the logs on that tag: a shard record tagged `L`
//! is applied after catalog record `L` and before `L + 1`, which reproduces
//! the original commit order (cell writes and model changes never commit
//! concurrently: model transactions hold the gate exclusively).
//!
//! # Concurrency
//! * Readers take an `Arc<Model>` snapshot and never block writers of other
//!   cubes; cell reads take a short read lock on one cube's store.
//! * Cell-only transactions run concurrently with each other. They hold the
//!   `gate` in shared mode plus the commit mutex of every cube they touch
//!   (acquired in name order), so log order equals apply order per cube.
//! * Model transactions (anything that changes dimensions, cubes or
//!   attribute values) hold the `gate` exclusively, build a new model
//!   copy-on-write, log it, and publish it atomically.
//! * Writes into sandboxes hold the `gate` in shared mode plus the lock of
//!   every sandbox they write (in name order), log to the catalog and write
//!   into the sandboxes in place: the model stays as it is (see
//!   `crate::sandbox`).
//!
//! # Attribute control objects
//! As in the reference server, a dimension with attributes has a `}ElementAttributes_<dim>`
//! control dimension (one element per attribute) and a control cube of the
//! same name. Writing a cell of that cube sets an attribute value, which is
//! how the reference server clients edit attributes. Both objects are derived from the
//! dimension and never stored separately.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Condvar, Mutex, RwLock};

use crate::checkpoint::{self, CheckpointData, CubeSnapshot};
use crate::config::{DatabaseConfig, ExecutorMode, SyncMode};
use crate::cube::{CellKind, Cube, ATTRIBUTES_PREFIX};
use crate::dimension::{format_number, AttrValue, AttributeKind, Dimension, ElementId, ElementType};
use crate::executor::ShardExecutor;
use crate::model::{ElementSpec, Model};
use crate::name::{validate_name, NameKey};
use crate::numa;
use crate::ops::{CellWrite, LockTarget, Op};
use crate::placement;
use crate::places::{LeafCells, Places};
use crate::store::CellStore;
use crate::value::CellValue;
use crate::wal::{LogReader, LogRecord, Wal};
use crate::{Error, Result};

type Writes = Vec<(Box<[ElementId]>, CellValue)>;

pub(crate) use crate::time::now_ms;

fn is_attribute_object(name: &str) -> bool {
    name.len() > ATTRIBUTES_PREFIX.len() && name[..ATTRIBUTES_PREFIX.len()].eq_ignore_ascii_case(ATTRIBUTES_PREFIX)
}

/// The other nodes of a cluster, as seen by one database (implemented by the
/// server's peer protocol).
pub trait Remote: Send + Sync {
    /// Commits a transaction through a consensus group: the catalog
    /// (`shard: None`, model changes) or a shard (cell writes). Returns once
    /// the group's leader has applied it.
    fn execute(&self, database: &str, shard: Option<u32>, ops: Vec<Op>) -> Result<RemoteExecuted>;
    /// [`Self::execute`] on behalf of transaction `holder` (0: none): the
    /// shard leader lets the writes of a cube's owner through and holds
    /// other writers off while a cube is owned.
    fn execute_as(&self, database: &str, shard: Option<u32>, ops: Vec<Op>, holder: u64) -> Result<RemoteExecuted> {
        let _ = holder;
        self.execute(database, shard, ops)
    }
    /// Makes transaction `holder` the owner of a cube at the leader of its
    /// shard (waiting up to `wait` for another owner), for `lease` at most.
    /// Returns the shard log position the leader had applied, which this
    /// node's reads of the cube then wait for.
    fn lock_cube(
        &self,
        database: &str,
        shard: u32,
        cube: &str,
        holder: u64,
        wait: Duration,
        lease: Duration,
    ) -> Result<u64>;
    /// Gives a cube up at the leader of its shard.
    fn unlock_cube(&self, database: &str, shard: u32, cube: &str, holder: u64) -> Result<()>;
    /// Keeps a cube `holder` owns at the leader of `shard` for another
    /// `lease`. Fails if `holder` does not own it there any more (its
    /// lease lapsed, or the shard has another leader): [`Self::lock_cube`]
    /// would take it again without a word. `false`: the cube is on another
    /// shard there by now (it has been moved, and its writers go there).
    fn renew_cube(&self, database: &str, shard: u32, cube: &str, holder: u64, lease: Duration) -> Result<bool>;
    /// A page of a cube's stored cells from the leader of its shard (see
    /// [`Cube::stored_cells_page`]).
    fn cube_cells(&self, database: &str, shard: u32, cube: &str, start: usize, limit: usize) -> Result<Vec<CellWrite>>;
    /// Stored cells of a cube (numeric and text), from the leader of its shard.
    fn cube_cell_count(&self, database: &str, shard: u32, cube: &str) -> Result<u64>;
    /// Whether every replica of a shard has applied its log up to `index`
    /// (asked of the leader).
    fn shard_applied_everywhere(&self, database: &str, shard: u32, index: u64) -> Result<bool>;
    /// The catalog applied a cluster membership (a node joined or left).
    fn membership_applied(&self, database: &str, membership: &crate::config::ClusterMembership) {
        let _ = (database, membership);
    }
    /// Before this node, as the leader of `shard`, grants a cube's
    /// ownership or takes a write: the ownerships the shard's leaders
    /// granted before this one took over are taken up first (they lived in
    /// the old leader's memory only). Nothing to do where no other node
    /// can have led the shard.
    fn settle_owners(&self, database: &str, shard: u32) -> Result<()> {
        let _ = (database, shard);
        Ok(())
    }
    /// Reads cells of a cube from the leader of its shard.
    fn read_cells(&self, database: &str, shard: u32, cube: &str, coords: Places) -> Result<Vec<CellValue>>;
    /// Reads cells of a cube as a sandbox (owner, name, and the revision
    /// the asking node saw) shows them, from the leader of its shard.
    fn read_cells_in_sandbox(
        &self,
        database: &str,
        shard: u32,
        cube: &str,
        coords: Places,
        sandbox: (String, String, u64),
    ) -> Result<Vec<CellValue>> {
        let _ = (database, shard, coords, sandbox);
        Err(Error::invalid(format!(
            "cells of '{cube}' are read through a sandbox on the node that leads the cube's shard"
        )))
    }
    /// Whether this node serves reads of a shard (it leads the shard group).
    fn serves_reads(&self, database: &str, shard: u32) -> bool;
    /// Brings this node's catalog as far as its leader's (a moment at
    /// most): a run's cells a shard refused for a model change this node
    /// had yet to apply are resolved again on it.
    fn follow_catalog(&self, database: &str) {
        let _ = database;
    }
    /// For a replica of a shard here: the shard log position the leader had
    /// committed as of its last message, when that message is recent (a
    /// replica out of touch with its leader does not know what it misses).
    fn leader_committed(&self, database: &str, shard: u32) -> Option<u64>;
    /// Non-empty stored numeric leaves beneath a cell, from the shard leader
    /// (data spreading).
    fn leaf_cells(&self, database: &str, shard: u32, cube: &str, under: Vec<ElementId>) -> Result<LeafCells>;
}

/// Spreading reads through a database: local when this node serves the
/// cube's reads, otherwise from the shard leader.
pub struct DatabaseSource<'a> {
    pub db: &'a Database,
    pub model: &'a Model,
}

impl crate::spread::SpreadSource for DatabaseSource<'_> {
    fn value(&self, cube: &Cube, coords: &[ElementId]) -> Result<f64> {
        let v = self.db.read_one(self.model, cube, coords)?;
        Ok(v.as_number().unwrap_or(0.0))
    }

    fn leaves(&self, cube: &Cube, under: &[ElementId]) -> Result<Vec<(Vec<ElementId>, f64)>> {
        match self.db.remote.read().clone() {
            Some(r) if !self.db.serves_reads(cube) => {
                self.db.refuse_if_unfinished(cube.shard())?;
                Ok(r.leaf_cells(self.db.name(), cube.shard(), cube.name(), under.to_vec())?.into_pairs())
            }
            _ => crate::spread::stored_leaves(self.model, cube, under),
        }
    }

    fn ruled(&self, cube: &Cube, coords: &[ElementId]) -> Result<bool> {
        self.db.routed(|| self.model.rule_applies(cube, coords))
    }

    fn values(&self, cube: &Cube, cells: &[&[ElementId]]) -> Result<Vec<f64>> {
        if cells.is_empty() {
            return Ok(Vec::new());
        }
        let read = self.db.read_cells(self.model, cube, Places::of(cells)?)?;
        if read.len() != cells.len() {
            return Err(Error::Remote("remote read returned the wrong number of values".into()));
        }
        Ok(read.into_iter().map(|v| v.as_number().unwrap_or(0.0)).collect())
    }

    fn ruled_many(&self, cube: &Cube, cells: &[&[ElementId]]) -> Result<Vec<bool>> {
        self.db.routed(|| self.model.rules_apply(cube, cells))
    }

    fn leaves_many(&self, cube: &Cube, unders: &[&[ElementId]]) -> Result<Vec<Vec<(Vec<ElementId>, f64)>>> {
        match self.db.remote.read().clone() {
            Some(r) if !self.db.serves_reads(cube) => {
                self.db.refuse_if_unfinished(cube.shard())?;
                unders
                    .iter()
                    .map(|u| Ok(r.leaf_cells(self.db.name(), cube.shard(), cube.name(), u.to_vec())?.into_pairs()))
                    .collect()
            }
            _ => crate::spread::stored_leaves_many(self.model, cube, unders),
        }
    }
}

/// The writes a shard's leader has taken for their cubes (see
/// [`Database::prepare_shard`]): held until the write is applied on the
/// leader, or is known not to be.
#[derive(Debug, Default)]
pub struct WritesAccepted(Vec<Arc<Cube>>);

impl Drop for WritesAccepted {
    fn drop(&mut self) {
        for cube in &self.0 {
            cube.write_done();
        }
    }
}

/// A shard write prepared by the leader of the shard group.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ShardWrite {
    /// Catalog position the write was validated against.
    pub catalog_lsn: u64,
    /// Creation time of every cube written: a cube deleted and re-created in
    /// the meantime is a different cube and does not receive the write.
    pub incarnations: Vec<(String, u64)>,
}

impl Database {
    /// Runs `f` with this database routing `DB()` reads to the nodes that
    /// hold the cubes, when it is part of a cluster. A database on its own
    /// reads everything here: with a router the rules would assume cubes of
    /// other nodes (no kernels across cubes, no cached sets), and a query of
    /// a sales cube over a price list and rates took 7.9 s instead of 2.
    pub fn routed<R>(&self, f: impl FnOnce() -> R) -> R {
        if self.remote.read().is_some() {
            crate::rules::with_router(self, f)
        } else {
            f()
        }
    }
}

impl crate::mdx::CellSource for Database {
    fn read_cell(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> Result<CellValue> {
        self.routed(|| self.read_one(model, cube, coords))
    }

    fn read_cells(&self, model: &Model, cube: &Cube, coords: Places) -> Result<Vec<CellValue>> {
        let n = coords.len();
        let values = self.routed(|| Database::read_cells(self, model, cube, coords))?;
        if values.len() != n {
            return Err(Error::Remote("remote read returned the wrong number of values".into()));
        }
        Ok(values)
    }

    fn read_total(
        &self,
        model: &Model,
        cube: &Cube,
        coords: &[ElementId],
        totals: &crate::rules::Totals,
    ) -> Result<Option<CellValue>> {
        if self.remote.read().is_none() || self.serves_reads(cube) {
            return self.routed(|| crate::rules::read_total(model, cube, coords, totals)).map(Some);
        }
        Ok(None)
    }

    fn read_cells_ref(&self, model: &Model, cube: &Cube, coords: &[&[ElementId]]) -> Result<Vec<CellValue>> {
        if self.remote.read().is_none() || self.serves_reads(cube) {
            return self.routed(|| model.read_many(cube, coords));
        }
        crate::mdx::CellSource::read_cells(self, model, cube, Places::of(coords)?)
    }

    fn is_remote(&self, _model: &Model, cube: &Cube) -> bool {
        !self.is_local_cube(cube) && self.remote.read().is_some()
    }
}

impl crate::rules::CellRouter for Database {
    fn read(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> Result<CellValue> {
        self.read_one(model, cube, coords)
    }

    fn read_many(&self, model: &Model, cube: &Cube, coords: Places) -> Result<Vec<CellValue>> {
        self.read_cells(model, cube, coords)
    }

    fn shared(&self) -> Option<Arc<dyn crate::rules::CellRouter + Send + Sync>> {
        Database::shared(self).map(|db| db as Arc<dyn crate::rules::CellRouter + Send + Sync>)
    }

    fn local(&self, cube: &Cube) -> bool {
        self.serves_reads(cube)
    }
}

/// Result of a remote transaction.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct RemoteExecuted {
    pub lsn: u64,
    /// Catalog position after the transaction (model changes).
    pub catalog_lsn: u64,
}

/// How long a node waits for its replica of the catalog to catch up with a
/// model change it forwarded (read-your-writes).
const CATALOG_WAIT: Duration = Duration::from_secs(30);

thread_local! {
    /// The read-locality pin of the query this thread runs (see
    /// [`ReadPin`]).
    static READ_PIN: std::cell::RefCell<Option<ReadPin>> = const { std::cell::RefCell::new(None) };
}

/// Where one query's reads are served, decided once per shard for the whole
/// query. Whether a replica serves reads changes as writes go through the
/// node (it waits for what the node saw committed); a query deciding per
/// cell could read some cells here and the rest from the leader, at a newer
/// version. Clone the pin into the threads a query runs on.
#[derive(Clone, Default)]
pub struct ReadPin(Arc<Mutex<HashMap<u32, bool>>>);

impl ReadPin {
    /// The pin in force on this thread, if any (for a part of its work done
    /// on another thread).
    pub fn current() -> Option<ReadPin> {
        READ_PIN.with(|p| p.borrow().clone())
    }

    /// Runs `f` with this pin in force on the current thread.
    pub fn run<R>(&self, f: impl FnOnce() -> R) -> R {
        let previous = READ_PIN.with(|p| p.borrow_mut().replace(self.clone()));
        let r = f();
        READ_PIN.with(|p| *p.borrow_mut() = previous);
        r
    }
}

mod apply;
mod changes;
mod moves;
mod shards;
mod snapshots;
pub use shards::*;

pub struct Database {
    /// The database itself, shared (set when it is opened): what work
    /// started from inside a request (`RunProcess`) is handed.
    this: std::sync::OnceLock<std::sync::Weak<Database>>,
    /// Model changes (see `crate::audit`).
    audit: crate::audit::AuditLog,
    config: DatabaseConfig,
    /// (Read by every request: its readers spread over stripes, see
    /// `ReadMostly`.)
    model: crate::striped::ReadMostly<Arc<Model>>,
    gate: RwLock<()>,
    /// Counts the transactions that wrote into sandboxes in place: a model
    /// change staged ahead of the gate with a copy of a sandbox's contents
    /// is staged again under it if this moved (see `Transaction::commit`).
    sandbox_writes: AtomicU64,
    /// Catalog log (model changes and cross-shard cell transactions).
    wal: Wal,
    shards: Shards,
    checkpoint_lock: Mutex<()>,
    /// Held while a backup is written (one at a time).
    backup_lock: Mutex<()>,
    /// Size of the last checkpoint image written or found at open: an
    /// automatic checkpoint waits for at least that much log, so writing
    /// images never costs more than about twice the log written.
    last_image_bytes: AtomicU64,
    /// Held until the database is shut down or dropped (see `lock_directory`).
    lock: Mutex<Option<fs::File>>,
    /// The files of spilled cells the log refers to, with the LSN of the
    /// record that does: removed once a checkpoint covers it.
    spills: Mutex<Vec<(u64, PathBuf)>>,
    /// The next run file id (see the checkpoint module).
    run_ids: AtomicU64,
    shutdown: AtomicBool,
    /// Other nodes (cluster mode).
    remote: RwLock<Option<Arc<dyn Remote>>>,
    /// Signalled whenever a catalog record is appended.
    catalog_signal: (Mutex<()>, Condvar),
    /// The catalog record the published model is of, at least.
    visible: AtomicU64,
    /// Named locks (`Synchronized`) and the transactions holding them.
    named_locks: (Mutex<HashMap<String, u64>>, Condvar),
    /// Which of this node's transactions wait for which (see `deadlock`).
    waits: crate::deadlock::Waits,
    /// Why the database takes no more changes, once it broke down (see
    /// `break_down`).
    broken: std::sync::OnceLock<String>,
    /// Cubes owned at the leaders of their shards on other nodes by
    /// transactions running here (transaction, cube, shard): their leases
    /// are renewed while the transactions live (`spawn_lease_renewal`).
    owned_elsewhere: Mutex<Vec<(u64, String, u32)>>,
    /// Transactions of this node that owned cubes at the leaders of their
    /// shards and have ended, with when (see `ended_owners`).
    ended_elsewhere: Mutex<std::collections::VecDeque<(Instant, u64)>>,
    /// Round trips made to read cells from other nodes.
    remote_reads: AtomicU64,
}

/// The name of the file that is locked while a database is open.
const LOCK_FILE: &str = "database.lock";

/// Locks a data directory for this opening of it: two at once (a second
/// server started on the same folder) wrote one log, and each the other's
/// records away. The system lets the lock go when the process ends,
/// however it does. `None` where files cannot be locked (some network
/// file systems): told, and opened without.
fn lock_directory(dir: &Path) -> Result<Option<fs::File>> {
    let path = dir.join(LOCK_FILE);
    let file = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    // (A database dropped a moment ago may still be held by a thread of
    // its own that is about to find it gone.)
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(fs::TryLockError::WouldBlock) => {
                return Err(Error::Stored(format!(
                    "{}: the data folder is in use by another server (the file is locked). Two servers must not open one folder",
                    path.display()
                )))
            }
            Err(fs::TryLockError::Error(e)) => {
                tracing::warn!(path = %path.display(), error = %e, "the data folder cannot be locked: nothing keeps a second server from opening it");
                return Ok(None);
            }
        }
    }
}

impl Drop for Database {
    /// What the rule engine kept about this database's cubes goes with
    /// it: the caches are the process's, shared by every database, and a
    /// closed database's sets stayed in them until others pushed them out
    /// (architecture B6).
    fn drop(&mut self) {
        let cubes = self.model.read().cubes().map(|c| c.instance() as usize).collect();
        crate::rules::forget_cubes(&cubes);
        crate::rules::forget_dropped();
    }
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database").field("name", &self.config.name).finish()
    }
}

mod twophase;

/// The `SetHierarchyProperties` op taking a dimension's default hierarchy
/// properties from `}HierarchyProperties` (`hierarchy0`), when it changes
/// something.
pub fn hierarchy_properties_op(model: &Model, dimension: &str) -> Option<Op> {
    use crate::security::{DIMENSIONS, HIERARCHIES, HIERARCHY_LEVELS, HIERARCHY_PROPERTIES};
    let cube = model.cube(HIERARCHY_PROPERTIES).ok()?;
    let id = |d: &str, e: &str| -> Option<ElementId> {
        let d = model.dimension(d).ok()?;
        d.default_hierarchy().and_then(|h| d.lookup_in(h, e).ok())
    };
    let (obj, h0) = (id(DIMENSIONS, dimension)?, id(HIERARCHIES, "hierarchy0")?);
    let prop = |p: &str| -> String {
        match id(HIERARCHY_PROPERTIES, p).map(|pid| model.read_cell(cube, &[obj, h0, pid])) {
            Some(Ok(CellValue::String(s))) => s.trim().to_string(),
            _ => String::new(),
        }
    };
    let level_names: Vec<String> = (0..HIERARCHY_LEVELS).map(|i| prop(&format!("level{i:03}"))).collect();
    let default_member = prop("defaultMember");
    let d = model.dimension(dimension).ok()?;
    let h = d.default_hierarchy()?;
    let mut trimmed = level_names.clone();
    while trimmed.last().is_some_and(String::is_empty) {
        trimmed.pop();
    }
    let current: Vec<String> = (0..trimmed.len() as u32).map(|i| h.level_name(i)).collect();
    let wanted: Vec<String> = trimmed
        .iter()
        .enumerate()
        .map(|(i, n)| if n.is_empty() { format!("level{i:03}") } else { n.clone() })
        .collect();
    let unchanged = current == wanted
        && h.level_names_len() == trimmed.len()
        && h.default_member_name().unwrap_or("") == default_member;
    if unchanged {
        return None;
    }
    Some(Op::SetHierarchyProperties {
        dimension: d.name().to_string(),
        hierarchy: h.name().to_string(),
        level_names: trimmed,
        default_member,
    })
}

/// `SortDimension` ops for the dimensions whose structure `ops` change and
/// whose `}DimensionProperties` ask for sorting (as on the reference server,
/// sorting happens at the next structure change, not when the property is set).
fn sort_ops(model: &Model, ops: &[Op]) -> Vec<Op> {
    use crate::security::{DIMENSIONS, DIMENSION_PROPERTIES};
    if model.cube(DIMENSION_PROPERTIES).is_err() && model.cube(crate::security::HIERARCHY_PROPERTIES).is_err() {
        return Vec::new();
    }
    let mut touched: Vec<&str> = Vec::new();
    for op in ops {
        let d = match op {
            Op::AddElement { dimension, .. }
            | Op::DeleteElement { dimension, .. }
            | Op::DetachElement { dimension, .. }
            | Op::AddEdge { dimension, .. }
            | Op::DeleteEdge { dimension, .. }
            | Op::UpdateEdge { dimension, .. }
            | Op::PlaceElements { dimension, .. }
            | Op::ReplaceHierarchy { dimension, .. }
            | Op::ReorderElements { dimension, .. } => dimension.as_str(),
            Op::SortDimension { dimension, .. } | Op::SetHierarchyProperties { dimension, .. } => {
                touched.retain(|t| NameKey::new(t) != NameKey::new(dimension));
                continue;
            }
            _ => continue,
        };
        if !d.starts_with('}') && !touched.iter().any(|t| NameKey::new(t) == NameKey::new(d)) {
            touched.push(d);
        }
    }
    let id = |d: &str, e: &str| -> Option<ElementId> {
        let d = model.dimension(d).ok()?;
        d.default_hierarchy().and_then(|h| d.lookup_in(h, e).ok())
    };
    let mut out = Vec::new();
    for d in &touched {
        if let Some(op) = hierarchy_properties_op(model, d) {
            out.push(op);
        }
    }
    for d in touched {
        let Some(obj) = id(DIMENSIONS, d) else { continue };
        let Ok(props) = model.cube(DIMENSION_PROPERTIES) else { continue };
        let prop = |p: &str| -> String {
            match id(DIMENSION_PROPERTIES, p).map(|pid| model.read_cell(props, &[obj, pid])) {
                Some(Ok(CellValue::String(s))) => s.trim().to_string(),
                _ => String::new(),
            }
        };
        let (elements, components) = (prop("SORTELEMENTSTYPE"), prop("SORTCOMPONENTSTYPE"));
        let sorts_elements = ["byname", "bylevel", "byhierarchy"].contains(&elements.to_ascii_lowercase().as_str());
        let sorts_components = components.eq_ignore_ascii_case("ByName");
        if !sorts_elements && !sorts_components {
            continue;
        }
        let Ok(dim) = model.dimension(d) else { continue };
        out.push(Op::SortDimension {
            dimension: dim.name().to_string(),
            elements,
            elements_descending: prop("SORTELEMENTSSENSE").eq_ignore_ascii_case("DESCENDING"),
            components,
            components_descending: prop("SORTCOMPONENTSSENSE").eq_ignore_ascii_case("DESCENDING"),
        });
    }
    out
}

/// Files of cell writes of transactions too large for one log record
/// (see `Op::SpilledCells`): `cells-<transaction>.spill` beside the log.
const SPILL_EXTENSION: &str = "spill";

/// Cells from which a transaction's cell writes go to a file of their own
/// instead of into its log record (which may hold 1 GB): the record then
/// only names the file, which holds them in frames of `SPILL_FRAME_CELLS`.
/// A record is encoded whole and copied among the records to write, and
/// read back whole (replay, `TransactionLogEntries`): two million cells in
/// one record were replayed holding 381 MB at most, 62 MB from a file.
/// (A variable: tests lower it.)
static SPILL_CELLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(DEFAULT_SPILL_CELLS);

/// See `SPILL_CELLS`.
pub(super) const DEFAULT_SPILL_CELLS: usize = 1 << 20;

/// Sets the number of cells from which a transaction's writes are logged
/// in a file of their own (tests).
#[doc(hidden)]
pub fn set_spill_cells(n: usize) {
    SPILL_CELLS.store(n, Ordering::Relaxed);
}

mod recover;
use recover::*;

impl Database {
    /// Opens (or creates) the database and recovers its state from disk.
    pub fn open(config: DatabaseConfig) -> Result<Arc<Database>> {
        config.validate()?;
        let dir = config.storage.data_directory.clone();
        fs::create_dir_all(&dir)?;
        let lock = lock_directory(&dir)?;
        remove_temp_files(&dir);
        let cache_limit = config.engine.consolidation_cache_entries.max(1);
        let shards = Shards::new(&config);

        let started = std::time::Instant::now();
        let mut model = Model::default();
        let mut checkpoint_lsn = 0;
        let mut shard_start: HashMap<u32, u64> = HashMap::new();
        let mut image_bytes = 0u64;
        // The newest checkpoint, or nothing opens: the logs before it are
        // gone (a checkpoint deletes the ones it covers), so falling back to
        // an older one, or to none, opened the database empty, and the next
        // checkpoint then overwrote the damaged one (robustness X1).
        let checkpoints = checkpoint::list_checkpoints(&dir)?;
        // (Run files written with no checkpoint in the folder, which none
        // named before the stop: removed, the logs hold what the database
        // has; see `checkpoint::remove_unnamed`.)
        let undone = checkpoint::remove_unnamed(&dir, !checkpoints.is_empty())?;
        if let Some((lsn, path)) = checkpoints.last() {
            match restore_checkpoint(path, cache_limit, &shards) {
                Ok((m, positions)) => {
                    model = m;
                    checkpoint_lsn = *lsn;
                    image_bytes = fs::metadata(path).map_or(0, |m| m.len());
                    shard_start = positions;
                    tracing::info!(lsn, path = %path.display(), "loaded checkpoint");
                }
                // (Of another version: refused, as a log of one is.)
                Err(e) if checkpoint::of_another_version(path) => {
                    return Err(Error::Log(format!("the checkpoint {}: {e}", path.display())))
                }
                Err(e) => {
                    return Err(Error::Log(format!(
                        "the checkpoint {} cannot be read ({e}): the database is not opened, so that nothing overwrites it. Restore the data folder from a backup; or, to start from an older checkpoint or from the logs alone (losing what only this one holds), move the file aside",
                        path.display()
                    )))
                }
            }
        } else if checkpoint::runs_dir(&dir)
            .read_dir()
            .is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| !undone.iter().any(|n| e.file_name() == n.as_str()))))
        {
            // (Run files with no checkpoint to name them: the checkpoint was
            // removed, not never written.)
            return Err(Error::Log(format!(
                "{} holds run files but no checkpoint: the checkpoint that names them is missing. The database is not opened; restore the data folder from a backup",
                dir.display()
            )));
        }

        // Merge the catalog log with every shard log (see module docs).
        let mut readers: Vec<(u32, LogReader, Option<LogRecord>)> = Vec::new();
        for id in shards.existing() {
            let after = shard_start.get(&id).copied().unwrap_or(0);
            readers.push((id, LogReader::open(&shards.dir(id), after)?.from_the_start(), None));
        }
        let mut catalog = LogReader::open(&dir, checkpoint_lsn)?.from_the_start();
        let mut replayed = 0u64;
        // Records of cells whose catalog record is not there: logged before
        // it was on disk and never acknowledged (nothing that was
        // acknowledged came after them in their cubes, see `execute_cells`).
        // On a cluster a record is logged once its catalog record is applied.
        let single = config.sharding.role.is_none();
        let mut left_out = 0u64;
        // Records kept that are tagged past the catalog's end (what they
        // depend on is there; writes into sandboxes after it are not).
        let mut past_the_end = 0u64;
        model.set_engine(&config.engine);
        model.replaying = true;
        let mut spills: Vec<(u64, PathBuf)> = Vec::new();
        loop {
            let next = catalog.next_record()?;
            for (_, reader, pending) in readers.iter_mut() {
                loop {
                    if pending.is_none() {
                        *pending = reader.next_record()?;
                    }
                    let due = matches!(pending, Some(r) if next.as_ref().is_none_or(|c| r.catalog_lsn < c.lsn));
                    if !due {
                        break;
                    }
                    let r = pending.take().expect("checked");
                    if single && next.is_none() && r.catalog_lsn > catalog.last_lsn() {
                        if r.depends.unwrap_or(r.catalog_lsn) > catalog.last_lsn() {
                            left_out += 1;
                            continue;
                        }
                        past_the_end += 1;
                    }
                    replay_record(&mut model, &r, cache_limit, &shards, &dir, &mut spills)?;
                    replayed += 1;
                }
            }
            match next {
                Some(c) => {
                    replay_record(&mut model, &c, cache_limit, &shards, &dir, &mut spills)?;
                    replayed += 1;
                }
                None => break,
            }
        }
        model.generation += 1;
        let last_lsn = catalog.last_lsn();
        // Files of spilled cells no record after the checkpoint names: of
        // transactions the checkpoint covers, or that never committed.
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                let path = e.path();
                if path.extension().is_some_and(|x| x == SPILL_EXTENSION) && !spills.iter().any(|(_, p)| *p == path) {
                    let _ = fs::remove_file(path);
                }
            }
        }
        tracing::info!(
            checkpoint_lsn,
            last_lsn,
            replayed,
            shard_logs = readers.len(),
            dimensions = model.dimensions.len(),
            cubes = model.cubes.len(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "database recovered"
        );

        let wal = Wal::open(&dir, last_lsn + 1, config.storage.sync_mode, config.storage.log_segment_bytes)?;
        for (id, reader, _) in &readers {
            shards.open_log(*id, reader.last_lsn() + 1)?;
        }
        // A shard the checkpoint has a position for and whose log folder
        // is not there (a folder restored from a backup holds no logs): its
        // log goes on after that position. Begun again at 1, its next
        // records would be taken for ones the checkpoint covers and left
        // out of the next recovery.
        for (id, lsn) in &shard_start {
            if *lsn > 0 && shards.is_local(*id) && !readers.iter().any(|(r, _, _)| r == id) {
                shards.open_log(*id, lsn + 1)?;
            }
        }
        model.replaying = false;
        let waits = crate::deadlock::Waits::new(&config.name);
        let db = Arc::new(Database {
            this: std::sync::OnceLock::new(),
            audit: crate::audit::AuditLog::open_keeping(
                dir.join(crate::audit::FILE),
                crate::audit::Keeping {
                    max_bytes: config.engine.audit_log_max_mb.max(1) << 20,
                    keep_days: config.engine.audit_log_keep_days,
                },
            ),
            config,
            model: crate::striped::ReadMostly::new(
                {
                    let model = Arc::new(model);
                    model.publish_attribute_rules();
                    model
                },
                true,
            ),
            gate: RwLock::new(()),
            sandbox_writes: AtomicU64::new(0),
            lock: Mutex::new(lock),
            wal,
            shards,
            checkpoint_lock: Mutex::new(()),
            backup_lock: Mutex::new(()),
            last_image_bytes: AtomicU64::new(image_bytes),
            spills: Mutex::new(spills),
            run_ids: AtomicU64::new(checkpoint::next_run_id(&dir)),
            shutdown: AtomicBool::new(false),
            remote: RwLock::new(None),
            catalog_signal: (Mutex::new(()), Condvar::new()),
            visible: AtomicU64::new(0),
            named_locks: (Mutex::new(HashMap::new()), Condvar::new()),
            waits,
            broken: std::sync::OnceLock::new(),
            owned_elsewhere: Mutex::new(Vec::new()),
            ended_elsewhere: Mutex::new(std::collections::VecDeque::new()),
            remote_reads: AtomicU64::new(0),
        });
        spawn_maintenance(Arc::downgrade(&db));
        spawn_lease_renewal(Arc::downgrade(&db));
        if db.config.storage.backup_every_hours > 0 && db.config.storage.backup_directory.is_some() {
            let every = Duration::from_secs(u64::from(db.config.storage.backup_every_hours) * 3600);
            backup::spawn_backups(Arc::downgrade(&db), every);
        }
        let _ = db.this.set(Arc::downgrade(&db));
        if left_out > 0 {
            tracing::warn!(records = left_out, "cell writes that were never acknowledged are left out: the catalog record they follow did not reach the disk");
        }
        if left_out > 0 || past_the_end > 0 {
            // Out of the log before anything is written: the catalog's next
            // records take the numbers those were tagged with, and a later
            // recovery would find them due (or place the records kept after
            // the catalog's new records). (Not opened without it.)
            db.checkpoint_with(true)?;
        }
        Ok(db)
    }

    /// Records an event that is no model change (a login, a logout) in the
    /// audit log, when it is on.
    pub fn audit_event(&self, user: &str, object_type: &str, object_name: &str, description: String) {
        if self.config.engine.audit_log {
            let time =
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
            self.audit.append(vec![crate::audit::AuditEntry {
                id: 0,
                time,
                user: user.to_string(),
                description,
                object_type: object_type.to_string(),
                object_name: object_name.to_string(),
                hash: String::new(),
            }]);
        }
    }

    /// Changes the audit log's entries where they lie and makes its chain
    /// again (see [`crate::audit::Log::rewrite`]): how many were changed,
    /// and the id of the first.
    pub fn rewrite_audit_log(
        &self,
        change: impl FnMut(&mut crate::audit::AuditEntry) -> bool,
    ) -> Result<(usize, Option<u64>)> {
        self.audit.rewrite(change).map_err(Error::Io)
    }

    /// The audit log's entries that `keep` accepts, oldest first.
    pub fn audit_log(&self, keep: impl FnMut(&crate::audit::AuditEntry) -> bool) -> Vec<crate::audit::AuditEntry> {
        self.audit.read(keep)
    }

    /// Gives every entry of the audit log to `visit`, oldest first, as it
    /// is read, until `visit` answers false.
    pub fn audit_log_each(&self, visit: impl FnMut(crate::audit::AuditEntry) -> bool) {
        self.audit.each(visit)
    }

    /// The database as shared, while it is open.
    pub fn shared(&self) -> Option<Arc<Database>> {
        self.this.get().and_then(std::sync::Weak::upgrade)
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    /// Takes the database out of writing: what was logged can no longer be
    /// assumed to be what memory holds. Reads go on; every change is refused
    /// until a restart replays the log. Gives the error to answer with.
    pub(crate) fn break_down(&self, reason: &str) -> Error {
        if self.broken.set(reason.to_string()).is_ok() {
            tracing::error!(database = self.name(), reason, "the database takes no more changes until it is restarted");
        }
        Error::Log(format!("the database needs a restart to recover: {reason}"))
    }

    /// Why the database answers no more, once a run file of its data was
    /// found damaged: its cells are not what was stored. Served on, they
    /// were answers no one could tell from right ones; merged into new run
    /// files and checkpointed, they got fresh checksums and the damage
    /// could no longer be found at all (robustness X8). The database takes
    /// no change and writes no checkpoint from then on, and its server
    /// answers requests with this.
    pub fn damage(&self) -> Option<String> {
        let file = crate::mapped::damaged_under(&self.config.storage.data_directory)?;
        let reason = format!(
            "the run file {} is damaged (its checksum does not match): restore the data folder from a backup or a replica",
            file.display()
        );
        self.break_down(&reason);
        Some(reason)
    }

    /// `Err` once the database broke down (see `break_down`) or is shut down.
    pub(crate) fn refuse_if_broken(&self) -> Result<()> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(Error::Log("the database is shut down".into()));
        }
        match self.broken.get() {
            Some(reason) => Err(Error::Log(format!("the database needs a restart to recover: {reason}"))),
            None => Ok(()),
        }
    }

    pub fn config(&self) -> &DatabaseConfig {
        &self.config
    }

    /// Current model snapshot.
    pub fn model(&self) -> Arc<Model> {
        self.model.read().clone()
    }

    /// Syncs of the logs made for records so far, the catalog's and the
    /// shards' (measurements).
    #[doc(hidden)]
    pub fn log_syncs(&self) -> u64 {
        self.wal.syncs() + self.shards.all_logs().iter().map(|(_, l)| l.syncs()).sum::<u64>()
    }

    /// LSN of the last catalog record.
    pub fn last_lsn(&self) -> u64 {
        self.wal.last_lsn()
    }

    /// The catalog record whose changes a reader sees, at least: the last
    /// one is logged a moment before its model is published.
    pub fn visible_catalog(&self) -> u64 {
        self.visible.load(Ordering::Acquire)
    }

    /// Number of shards new cubes are spread over.
    pub fn shard_count(&self) -> u32 {
        self.shards.count
    }

    /// Executor of the shard owning a cube (run cellset materialization and
    /// other read-heavy work there for NUMA locality).
    pub fn executor_for_cube(&self, cube: &str) -> Option<Arc<ShardExecutor>> {
        let model = self.model();
        model.cube(cube).ok().map(|c| self.shards.executor(c.shard()))
    }

    /// Per-shard runtime information.
    pub fn shard_info(&self) -> Vec<ShardInfo> {
        let model = self.model();
        let mut ids: BTreeSet<u32> = (0..self.shards.count).collect();
        ids.extend(model.cubes().map(|c| c.shard()));
        ids.into_iter()
            .map(|id| {
                let cubes: Vec<&Arc<Cube>> =
                    model.cubes().filter(|c| c.shard() == id && c.attribute_dimension().is_none()).collect();
                let ex = self.shards.executor(id);
                ShardInfo {
                    id,
                    numa_node: ex.numa_node(),
                    threads: ex.threads(),
                    stored_cells: cubes
                        .iter()
                        .map(|c| {
                            let (n, s) = c.stored_cells();
                            n + s
                        })
                        .sum(),
                    cubes: cubes.iter().map(|c| c.name().to_string()).collect(),
                    last_lsn: self.shards.logs.read().get(&id).map_or(0, |l| l.last_lsn()),
                }
            })
            .collect()
    }

    /// Executes a transaction atomically: either every operation is applied
    /// and logged, or none is. Returns the LSN of the record in the log it
    /// went to (shard log for single-shard cell writes, catalog otherwise).
    pub fn execute(&self, ops: Vec<Op>) -> Result<u64> {
        if ops.is_empty() {
            return Ok(self.wal.last_lsn());
        }
        self.refuse_if_broken()?;
        let cells_only = ops.iter().all(|op| match op {
            // Attribute and control cube writes go through the catalog (control
            // cubes such as security are kept by every node).
            Op::WriteCells { cube, .. } | Op::IncrementCells { cube, .. } => {
                !is_attribute_object(cube) && !cube.starts_with('}')
            }
            _ => false,
        });
        if let Some(role) = self.config.sharding.role.clone() {
            return self.execute_clustered(ops, cells_only, role.catalog);
        }
        if ops.iter().all(|op| matches!(op, Op::SandboxWrite { .. })) {
            return self.execute_sandbox_writes(ops);
        }
        if cells_only {
            self.execute_cells(ops)
        } else {
            self.execute_model(ops)
        }
    }

    /// Cluster routing: model changes go through the catalog group, cell
    /// writes through the group of the cubes' shard. Transactions spanning
    /// shards, or mixing model changes and cell writes, need two-phase commit
    /// (stage S4) and are rejected.
    fn execute_clustered(&self, ops: Vec<Op>, cells_only: bool, _catalog: bool) -> Result<u64> {
        let remote = self.remote.read().clone().ok_or_else(|| Error::invalid("cluster peers are not connected"))?;
        if !cells_only {
            if ops
                .iter()
                .any(|o| o.cell_writes().is_some_and(|(cube, _)| !is_attribute_object(cube) && !cube.starts_with('}')))
            {
                let model = self.model();
                return self.commit_two_phase(&model, ops);
            }
            let r = remote.execute(self.name(), None, ops)?;
            self.wait_catalog(r.catalog_lsn, CATALOG_WAIT)?;
            return Ok(r.lsn);
        }
        let model = self.model();
        let mut shards = BTreeSet::new();
        for op in &ops {
            if let Some((cube, _)) = op.cell_writes() {
                shards.insert(model.cube(cube)?.shard());
            }
        }
        if shards.len() > 1 {
            return self.commit_two_phase(&model, ops);
        }
        let mut shard = *shards.iter().next().expect("at least one shard");
        // The cube moved to another shard while the write waited, or as it
        // was applied (nothing of it was written then): again, where the
        // cube is now. This node's catalog may not have the move yet: it is
        // waited for a moment between tries, for a few seconds in all. (One
        // more try was made, at once, where this node's catalog said the
        // cube was: on the shard it had just left, as often as not.)
        let give_up = std::time::Instant::now() + MOVED_RETRY_FOR;
        let lsn = loop {
            match remote.execute_as(self.name(), Some(shard), ops.clone(), CURRENT_HOLDER.with(|h| h.get())) {
                Err(Error::Invalid(m)) if m.contains(MOVED) => {
                    if std::time::Instant::now() >= give_up {
                        return Err(Error::Invalid(m));
                    }
                    let now = |db: &Database| {
                        let model = db.model();
                        ops.iter()
                            .find_map(|o| o.cell_writes().and_then(|(c, _)| model.cube(c).ok().map(|c| c.shard())))
                    };
                    if now(self) == Some(shard) {
                        self.wait_for_catalog_after(self.wal.last_lsn(), Duration::from_millis(100));
                    }
                    shard = now(self).ok_or_else(|| Error::invalid(m))?;
                }
                other => break other?.lsn,
            }
        };
        // (The shard the write went to: what this node's reads of the cube
        // then wait for. It was the shard the first try was sent to.)
        self.shards.saw(shard, lsn);
        Ok(lsn)
    }

    // ----- consensus groups (cluster mode) -----

    /// Leader side of a catalog transaction: places new cubes. The result is
    /// what gets proposed to the catalog group.
    pub fn prepare_catalog(&self, ops: Vec<Op>) -> Result<Vec<Op>> {
        if ops
            .iter()
            .any(|o| o.cell_writes().is_some_and(|(cube, _)| !is_attribute_object(cube) && !cube.starts_with('}')))
        {
            return Err(Error::invalid("a transaction cannot mix model changes and cell writes on a cluster yet"));
        }
        let model = self.model();
        let mut ops = self.place_new_cubes(&model, ops);
        let sorts = sort_ops(&model, &ops);
        ops.extend(sorts);
        Ok(ops)
    }

    /// Leader side of a shard transaction: validates it (so most errors are
    /// reported before consensus), waits while a cube it writes is owned by
    /// a transaction other than `holder` (a read-modify-write in progress,
    /// here or on another node), and records what it depends on.
    ///
    /// The cubes written count the write as on its way until what is
    /// returned with it is dropped: a transaction that comes to own one of
    /// them meanwhile waits for it (see `Cube::accept_write`). To be held
    /// until the write is applied here.
    pub fn prepare_shard(&self, shard: u32, ops: &[Op], holder: u64) -> Result<(ShardWrite, WritesAccepted)> {
        let mut model = self.model();
        let mut incarnations = Vec::new();
        let mut accepted = WritesAccepted::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(self.config.engine.lock_wait_seconds.max(1));
        for op in ops {
            match op {
                Op::WriteCells { cube, cells } | Op::IncrementCells { cube, cells } => {
                    let (mut c, _) = validate_writes(&model, cube, cells, op.adds())?;
                    if c.attribute_dimension().is_none() {
                        // Owned: wait in slices, and look the cube up again
                        // after every wait, the one that found it released
                        // too (a move replaces it, on another shard, and lets
                        // go of the one it owned when it is done). (A wait
                        // that ended with the cube released went on with the
                        // model read before it: a write that had waited for a
                        // move was taken for the shard the cube had left,
                        // dropped when it was applied, and acknowledged.)
                        loop {
                            let slice = (std::time::Instant::now() + Duration::from_millis(200)).min(deadline);
                            let released = match c.wait_released_for(holder, slice) {
                                Ok(()) => true,
                                Err(Error::LockTimeout(_)) if std::time::Instant::now() < deadline => false,
                                Err(e) => return Err(e),
                            };
                            model = self.model();
                            let now = model.cube(cube)?.clone();
                            if now.shard() != shard {
                                return Err(Error::invalid(format!("cube '{cube}' {MOVED}")));
                            }
                            // (Taken with the cube still unowned: an owner
                            // may have come between the wait and here.)
                            if released && Arc::ptr_eq(&now, &c) && c.accept_write(holder) {
                                accepted.0.push(c.clone());
                                break;
                            }
                            c = now;
                        }
                    }
                    incarnations.push((c.name().to_string(), c.created_ms()));
                }
                op if twophase::is_tx_op(op) => {
                    self.prepare_tx_op(op)?;
                }
                _ => return Err(Error::invalid("shard transactions may only write cells")),
            }
        }
        Ok((ShardWrite { catalog_lsn: self.wal.last_lsn(), incarnations }, accepted))
    }

    /// The cubes of a shard this node knows to be owned, by whom and for
    /// how much longer: those its transactions own at the shard's leader
    /// (renewed for a lease at a time), and those owned in its own copy (as
    /// the shard's leader, or once its leader, it granted them). Asked by a
    /// new leader of the shard (see [`Remote::settle_owners`]). With them,
    /// the transactions of this node that have ended (no cube named, no
    /// time left: see [`Self::adopt_owners`]).
    pub fn owners_of_shard(&self, shard: u32) -> Vec<(String, u64, u64)> {
        let lease = Duration::from_secs(self.config.engine.lock_lease_seconds.max(1));
        let ms = |d: Duration| d.as_millis().min(u128::from(u64::MAX)) as u64;
        let mut out = self.owned_at_leader(shard);
        for c in self.model().cubes().filter(|c| c.shard() == shard) {
            if let Some((tx, left)) = c.owner_lease() {
                out.push((c.name().to_string(), tx, ms(left.unwrap_or(lease).min(lease))));
            }
        }
        out.extend(self.ended_owners().into_iter().map(|tx| (String::new(), tx, 0)));
        out
    }

    /// The cubes of a shard this node's transactions own at the shard's
    /// leader, each for a lease from now (they are renewed several times a
    /// lease): what a node that has come to lead the shard takes up of its
    /// own. Not what its own copy has owned: that is held there already,
    /// and an owner that let go of its cube while the other nodes were
    /// asked got it back for a lease (every writer of the cube then waited
    /// for a transaction that had ended).
    pub fn owned_at_leader(&self, shard: u32) -> Vec<(String, u64, u64)> {
        let lease = Duration::from_secs(self.config.engine.lock_lease_seconds.max(1)).as_millis();
        let lease = lease.min(u128::from(u64::MAX)) as u64;
        let owned = self.owned_elsewhere.lock();
        owned.iter().filter(|(_, _, s)| *s == shard).map(|(tx, cube, _)| (cube.clone(), *tx, lease)).collect()
    }

    /// A transaction of this node that owned cubes at the leaders of their
    /// shards has ended (see [`Self::ended_owners`]).
    pub(super) fn owner_ended(&self, tx: u64) {
        self.ended_elsewhere.lock().push_back((Instant::now(), tx));
    }

    /// The transactions of this node that owned cubes at the leaders of
    /// their shards and ended within the last two leases. An owner gives
    /// its cube up at the shard's leader only: a node that led the shard
    /// before still has the ownership in its copy until the lease runs
    /// out, and tells it to the next node that comes to lead. Told with it
    /// that the transaction has ended, that leader does not take it up
    /// (see [`Self::adopt_owners`]). No ownership of an ended transaction
    /// outlasts a lease, so none is left once these are forgotten.
    fn ended_owners(&self) -> Vec<u64> {
        let keep = Duration::from_secs(self.config.engine.lock_lease_seconds.max(1)) * 2;
        let mut ended = self.ended_elsewhere.lock();
        while ended.front().is_some_and(|(at, _)| at.elapsed() > keep) {
            ended.pop_front();
        }
        ended.iter().map(|(_, tx)| *tx).collect()
    }

    /// Takes up ownerships of cubes of a shard that another leader of it
    /// granted (see [`Self::owners_of_shard`]): each owner holds its cube
    /// for what is left of its lease, unless the cube has an owner here.
    /// Not those of a transaction that has ended (told by its node with no
    /// time left, or one of this node's own): they are not taken up, and
    /// let go where this node's copy has them from when it led the shard
    /// before. (Taken up, they were held for the rest of their leases, and
    /// every writer of the cube waited for a transaction that had ended.)
    pub fn adopt_owners(&self, shard: u32, owners: &[(String, u64, u64)]) {
        let model = self.model();
        let mut ended: rustc_hash::FxHashSet<u64> =
            owners.iter().filter(|(_, _, ms)| *ms == 0).map(|(_, tx, _)| *tx).collect();
        ended.extend(self.ended_owners());
        if !ended.is_empty() {
            for c in model.cubes().filter(|c| c.shard() == shard) {
                if let Some((tx, _)) = c.owner_lease().filter(|(tx, _)| ended.contains(tx)) {
                    c.release_owner(tx);
                }
            }
        }
        for (cube, tx, ms) in owners {
            if let Ok(c) = model.cube(cube) {
                if c.shard() == shard && *ms > 0 && !ended.contains(tx) {
                    c.adopt_owner(*tx, Duration::from_millis(*ms));
                }
            }
        }
    }

    /// Renews the lease of a cube a transaction of this node owns at the
    /// leader of the cube's shard (see `spawn_lease_renewal`): taken again
    /// where the leader has no owner for it (a new leader that was not told
    /// of it).
    fn renew_at_leader(&self, remote: &dyn Remote, tx: u64, cube: &str, shard: u32, lease: Duration) {
        let _ = remote.lock_cube(self.name(), shard, cube, tx, Duration::ZERO, lease);
        // The transaction ended meanwhile: it gave the cube up before this
        // took it again, and no one gave it up after that (every writer of
        // the cube then waited for the lease to run out).
        if !self.owned_elsewhere.lock().iter().any(|(t, c, _)| *t == tx && c == cube) {
            let _ = remote.unlock_cube(self.name(), shard, cube, tx);
        }
    }

    /// Makes transaction `holder` (on another node) the owner of a cube here,
    /// the leader of its shard (see [`Remote::lock_cube`]).
    pub fn own_cube(&self, cube: &Cube, holder: u64, wait: Duration, lease: Option<Duration>) -> Result<()> {
        cube.acquire_owner(holder, wait, lease)
    }

    /// Keeps a cube for the transaction that owns it here (see
    /// [`Remote::renew_cube`]).
    pub fn renew_cube(&self, cube: &Cube, holder: u64, lease: Duration) -> Result<()> {
        match cube.renew_owner(holder, Some(lease)) {
            true => Ok(()),
            false => Err(Error::invalid(format!(
                "cube '{}' is no longer held for the work that asks to keep it",
                cube.name()
            ))),
        }
    }

    /// Gives up the ownership of a cube taken with [`Self::own_cube`].
    pub fn release_cube(&self, cube: &Cube, holder: u64) {
        cube.release_owner(holder);
    }

    /// Reads answered by a replica of a shard on this node (not its leader).
    pub fn reads_served_by_replicas(&self) -> u64 {
        self.shards.served_by_replica.load(Ordering::Relaxed)
    }

    /// Last applied entry of a group (catalog or shard log position).
    pub fn applied_lsn(&self, shard: Option<u32>) -> u64 {
        match shard {
            None => self.wal.last_lsn(),
            Some(s) => self.shards.logs.read().get(&s).map_or(0, |l| l.last_lsn()),
        }
    }

    /// Shards placed on this node by the cluster's membership: this node
    /// keeps their cells from here on. A shard taken away is not dropped:
    /// its group stops sending entries once this node has left it, and the
    /// cells it holds are stale copies that no read is served from.
    /// Whether the cells of a shard are kept here (every shard outside a
    /// cluster).
    pub fn holds_shard(&self, shard: u32) -> bool {
        self.shards.is_local(shard)
    }

    pub fn add_local_shards(&self, shards: &BTreeSet<u32>) {
        let mut local = self.shards.local.write();
        match local.as_mut() {
            Some(l) => l.extend(shards.iter().copied()),
            None => *local = Some(shards.clone()),
        }
    }

    /// Plans a placement of the cubes over the shards: cubes bound by rules
    /// (`DB()`) stay together where they fit, shards end up with about the
    /// same number of stored cells, and as few cubes move as that allows
    /// (see the sharding design, "Placement"). Returns the moves.
    /// Cells of `source` that the rules of `reader` read from another node
    /// so far, as this node saw it.
    pub fn observed_cross_reads(&self, reader: &str, source: &str) -> u64 {
        let model = self.model();
        match (model.cube(reader), model.cube(source)) {
            (Ok(r), Ok(s)) => crate::rules::cross_reads(r, s),
            _ => 0,
        }
    }

    /// Connects this database to the other nodes of its cluster.
    pub fn set_remote(&self, remote: Arc<dyn Remote>) {
        *self.remote.write() = Some(remote);
    }

    /// Whether the cells of a cube are stored on this node.
    pub fn is_local_cube(&self, cube: &Cube) -> bool {
        cube.attribute_dimension().is_some() || cube.name().starts_with('}') || self.shards.is_local(cube.shard())
    }

    /// Reads cells of a cube, from another node when this node does not
    /// serve its reads (see [`Self::serves_reads`]; within a query, the
    /// same place as the query's other reads).
    pub fn read_cells(&self, model: &Model, cube: &Cube, coords: Places) -> Result<Vec<CellValue>> {
        let remote = self.remote.read().clone();
        let here = remote.is_none() || self.serves_reads(cube);
        if here {
            let refs = coords.refs();
            return model.read_many(cube, &refs);
        }
        self.refuse_if_unfinished(cube.shard())?;
        self.remote_reads.fetch_add(1, Ordering::Relaxed);
        remote.expect("checked").read_cells(self.name(), cube.shard(), cube.name(), coords)
    }

    /// [`Self::read_cells`] of one cell. (Read here, as the one cell it is:
    /// a block of places and a list of them borrowed were made for it, two
    /// of the three allocations a cell an MDX query or a spreading reads
    /// alone; the list of the one value read is still made.)
    pub fn read_one(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> Result<CellValue> {
        if self.remote.read().is_none() || self.serves_reads(cube) {
            return model
                .read_many(cube, std::slice::from_ref(&coords))?
                .pop()
                .ok_or_else(|| Error::Remote("remote read returned no value".into()));
        }
        self.read_cells(model, cube, Places::one(coords))?
            .pop()
            .ok_or_else(|| Error::Remote("remote read returned no value".into()))
    }

    /// Reads cells of a cube this node does not serve as a sandbox shows
    /// them: from the node that leads the cube's shard, which has the
    /// cube's cells for the sandbox to lie over.
    pub fn read_remote_in_sandbox(
        &self,
        cube: &Cube,
        coords: Places,
        sandbox: &crate::sandbox::Sandbox,
    ) -> Result<Vec<CellValue>> {
        let Some(remote) = self.remote.read().clone() else {
            return Err(Error::invalid("no other node to read from"));
        };
        self.refuse_if_unfinished(cube.shard())?;
        self.remote_reads.fetch_add(1, Ordering::Relaxed);
        remote.read_cells_in_sandbox(
            self.name(),
            cube.shard(),
            cube.name(),
            coords,
            (sandbox.owner.clone(), sandbox.name.clone(), sandbox.revision()),
        )
    }

    /// Round trips this database has made to read cells from other nodes.
    pub fn remote_read_requests(&self) -> u64 {
        self.remote_reads.load(Ordering::Relaxed)
    }

    /// Whether reads of a cube are served by this node (single node, or the
    /// leader of the cube's shard group).
    pub fn serves_reads(&self, cube: &Cube) -> bool {
        if cube.attribute_dimension().is_some() || cube.name().starts_with('}') {
            return true;
        }
        let Some(r) = self.remote.read().clone() else { return true };
        let shard = cube.shard();
        let decide = || {
            // A two-phase commit of this node on the shard that got no
            // answer is finished first: until it is, the shard's leader may
            // not have it either (it read as before the transaction until
            // the leader's resolver came to it, seconds later).
            let finished = self.finish_unfinished(&*r, shard);
            if !self.shards.is_local(shard) {
                return false;
            }
            if r.serves_reads(self.name(), shard) {
                return finished;
            }
            // A replica: once it has applied what this node saw written and
            // what its leader had committed at last contact.
            let prepared = |txid: &str| self.model().prepared.contains_key(&(txid.to_string(), shard));
            let current = self.shards.follower_reads
                && r.leader_committed(self.name(), shard).is_some_and(|committed| {
                    self.shards.replica_current(shard, committed, || self.visible_lsn(shard), prepared)
                });
            if current {
                self.shards.served_by_replica.fetch_add(1, Ordering::Relaxed);
            }
            current
        };
        match READ_PIN.with(|p| p.borrow().clone()) {
            // One decision per shard for the whole query.
            Some(pin) => {
                let mut pinned = pin.0.lock();
                if let Some(v) = pinned.get(&shard) {
                    return *v;
                }
                let v = decide();
                pinned.insert(shard, v);
                v
            }
            None => decide(),
        }
    }

    /// Sends again, to the leader of `shard`, the commits of this node's
    /// two-phase transactions there that got no answer (`CommitTx` of a
    /// transaction no longer prepared does nothing). `true` when none is
    /// left: a read of the shard answered after that has them, wherever it
    /// is served.
    fn finish_unfinished(&self, remote: &dyn Remote, shard: u32) -> bool {
        if self.shards.unfinished_of(shard).is_empty() {
            return true;
        }
        // (Not from a shard's worker, which the commit may wait for.)
        if crate::executor::on_worker() {
            return false;
        }
        let one = self.shards.finishing.lock().entry(shard).or_default().clone();
        // Being sent already (by a read, or by the resolver): its answer is
        // this one's. (Each sent them again in turn: with the shard's leader
        // not answering, a read waited out as many tries as were ahead of
        // it, ten seconds or more each.)
        let Some(_one) = one.try_lock() else {
            drop(one.lock());
            return self.shards.unfinished_of(shard).is_empty();
        };
        for txid in self.shards.unfinished_of(shard) {
            match remote.execute(self.name(), Some(shard), vec![Op::CommitTx { txid: txid.clone(), shard }]) {
                Ok(r) => {
                    self.shards.saw(shard, r.lsn);
                    self.shards.finished(shard, &txid);
                }
                Err(e) => {
                    tracing::warn!(%txid, shard, error = %e, "two-phase commit: shard commit still not made");
                    return false;
                }
            }
        }
        true
    }

    /// Sends again the unfinished two-phase commits of every shard (see
    /// `finish_unfinished`): run by the resolver each round, so that a node
    /// lets them go once made whether or not a read of the shard comes.
    pub(super) fn finish_unfinished_everywhere(&self, remote: &dyn Remote) {
        for shard in self.shards.unfinished_shards() {
            self.finish_unfinished(remote, shard);
        }
    }

    /// Refuses a read of `shard` from another node while a two-phase commit
    /// of this node there is not known to be made (see
    /// `finish_unfinished`): its leader may not have it.
    pub fn refuse_if_unfinished(&self, shard: u32) -> Result<()> {
        if self.shards.unfinished_of(shard).is_empty() {
            return Ok(());
        }
        Err(Error::Cluster {
            sent: false,
            message: format!(
                "a transaction this node committed is not yet finished on shard {shard} (its commit there got no answer); try again in a moment"
            ),
        })
    }

    /// Whether the reads of a cube are served here by the leader of its
    /// shard (or by the only node there is): what a read another node sent
    /// here asks for. (A copy that is not the leader's may be behind what
    /// the node asking has seen.)
    pub fn leads(&self, cube: &Cube) -> bool {
        if cube.attribute_dimension().is_some() || cube.name().starts_with('}') {
            return true;
        }
        let remote = self.remote.read().clone();
        remote.is_none_or(|r| self.shards.is_local(cube.shard()) && r.serves_reads(self.name(), cube.shard()))
    }

    /// The log positions of the shards the reads under `pin` were of, as
    /// far as they can have seen: asked once the reads are made, for the
    /// node they were made for.
    pub fn positions_read(&self, pin: &ReadPin) -> Vec<(u32, u64)> {
        let read: Vec<(u32, bool)> = pin.0.lock().iter().map(|(s, here)| (*s, *here)).collect();
        read.into_iter()
            .map(|(shard, here)| {
                // (An entry being applied counts: some of its cells may be
                // there.)
                let applied = if here { self.applied_lsn(Some(shard)) } else { 0 };
                (shard, applied.max(self.seen_lsn(shard)))
            })
            .collect()
    }

    /// What this node read from others had these positions of these shards:
    /// its own copies serve reads once they have applied as much.
    pub fn saw_positions(&self, positions: &[(u32, u64)]) {
        for (shard, lsn) in positions {
            self.shards.saw(*shard, *lsn);
        }
    }

    /// The highest log position of a shard this node has seen, in what it
    /// wrote and in what the shard's leader answered.
    pub fn seen_lsn(&self, shard: u32) -> u64 {
        self.shards.seen.lock().get(&shard).map_or(0, |(lsn, _)| *lsn)
    }

    // ----- catalog replication -----

    fn notify_catalog(&self) {
        let _g = self.catalog_signal.0.lock();
        self.catalog_signal.1.notify_all();
    }

    /// Waits until the catalog has a record after `after` (or the timeout
    /// passes). Returns the last catalog LSN.
    pub fn wait_for_catalog_after(&self, after: u64, timeout: Duration) -> u64 {
        let deadline = std::time::Instant::now() + timeout;
        let mut g = self.catalog_signal.0.lock();
        while self.wal.last_lsn() <= after {
            if self.catalog_signal.1.wait_until(&mut g, deadline).timed_out() {
                break;
            }
        }
        self.wal.last_lsn()
    }

    /// Waits until this node's catalog includes `lsn`, a position another
    /// node of the cluster had reached when it asked something of this one
    /// (0: none given).
    pub fn await_catalog(&self, lsn: u64) -> Result<()> {
        self.await_catalog_for(lsn, CATALOG_WAIT)
    }

    /// As [`Self::await_catalog`], this long at most.
    pub fn await_catalog_for(&self, lsn: u64, most: Duration) -> Result<()> {
        // (Not the last record logged: its model may not be published yet.)
        if lsn == 0 || self.visible_catalog() >= lsn {
            return Ok(());
        }
        self.wait_catalog(lsn, most)
    }

    /// Waits until this node's catalog includes `lsn` (read-your-writes
    /// after a change forwarded to the catalog node).
    /// Waits, to apply a shard's entry, for this node's catalog to reach
    /// the LSN the entry was validated against: for as long as it takes, a
    /// log line every two minutes, until the database shuts down. (A deadline
    /// made the wait a storage error, on which the consensus library stops
    /// the shard's group on this node for good: a node cut off from the
    /// catalog's leader for two minutes lost its replicas until a restart;
    /// robustness D1.)
    /// Waits, to apply a catalog record that takes cells written through a
    /// shard's log (a cube move), for this node to have applied that log up
    /// to `lsn`: for as long as it takes, as `wait_catalog_to_apply` does
    /// the other way round. Not for a snapshot of that shard that reaches
    /// `lsn` and waits to be installed until the catalog has passed
    /// `catalog_lsn` (the record waiting): each would wait for the other.
    /// The snapshot replaces the cells the record takes, and its cubes are
    /// those of a catalog that has the record.
    fn wait_shard_to_apply(&self, shard: u32, lsn: u64, catalog_lsn: u64) -> Result<()> {
        let _waiting = crate::cancel::waiting_for(|| format!("this node's copy of shard {shard} to reach LSN {lsn}"));
        let started = std::time::Instant::now();
        let mut told = Duration::ZERO;
        let snapshot_holds_it =
            || self.shards.installing.lock().get(&shard).is_some_and(|(s, c)| *s >= lsn && *c >= catalog_lsn);
        while self.visible_lsn(shard) < lsn && !snapshot_holds_it() {
            if self.shutdown.load(Ordering::Acquire) {
                return Err(Error::Remote(format!(
                    "shard {shard} did not reach LSN {lsn} before the database shut down"
                )));
            }
            let waited = started.elapsed();
            if waited >= told + Duration::from_secs(120) {
                told = waited;
                tracing::warn!(
                    database = self.name(),
                    shard,
                    lsn,
                    seconds = waited.as_secs(),
                    "a cube move in the catalog waits for this node's copy of the cube's new shard to catch up"
                );
            }
            std::thread::sleep(Duration::from_millis(if waited < Duration::from_millis(50) { 1 } else { 10 }));
        }
        Ok(())
    }

    fn wait_catalog_to_apply(&self, lsn: u64) -> Result<()> {
        // (How long it waits before it looks whether the database shuts
        // down; short in tests, which wait out several.)
        const LOOKS_EVERY: Duration = Duration::from_millis(if cfg!(test) { 40 } else { 10_000 });
        let started = std::time::Instant::now();
        let mut told = Duration::ZERO;
        loop {
            match self.wait_catalog(lsn, LOOKS_EVERY) {
                Ok(()) => return Ok(()),
                Err(_) if !self.shutdown.load(Ordering::Acquire) => {
                    let waited = started.elapsed();
                    if waited >= told + Duration::from_secs(120) {
                        told = waited;
                        tracing::warn!(
                            database = self.name(),
                            lsn,
                            seconds = waited.as_secs(),
                            "a shard's entry waits for this node's catalog to catch up"
                        );
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub(crate) fn wait_catalog(&self, lsn: u64, timeout: Duration) -> Result<()> {
        let _waiting = crate::cancel::waiting_for(|| format!("this node's catalog to reach LSN {lsn}"));
        let deadline = std::time::Instant::now() + timeout;
        while self.wal.last_lsn() < lsn {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(Error::Remote(format!("catalog replication did not reach LSN {lsn}")));
            }
            // (For the record before it to be passed, not for the last one
            // as it is read here: with the record applied between the check
            // above and that read, the wait was for the record after it,
            // which a caller that is itself the one changing the catalog
            // waited the whole time for. A cube move stood still for 30
            // seconds after it had made its staging cube.)
            self.wait_for_catalog_after(lsn - 1, left);
        }
        // The LSN is logged before the entry's model is published (both under
        // the gate): wait for the publication too.
        drop(crate::cancel::read(&self.gate, || "the database's model changes to end".into()));
        Ok(())
    }

    /// Publishes a model, with the database's settings the engine reads
    /// from it (the gate is held: the last record logged is in it).
    pub(super) fn publish(&self, mut model: Model) {
        model.set_engine(&self.config.engine);
        let model = Arc::new(model);
        model.publish_attribute_rules();
        let mut held = match self.model.try_write() {
            Some(held) => held,
            None => {
                let _waiting = crate::cancel::waiting_for(|| "the readers of the model".into());
                self.model.write()
            }
        };
        // (The model it replaces is let go of after the lock: the last
        // reference to a large one frees all of it, and every reader waited.)
        let old = std::mem::replace(&mut *held, model);
        drop(held);
        drop(old);
        self.visible.store(self.wal.last_lsn(), Ordering::Release);
    }

    /// What the cells of `ops`' cell writes hold now, for
    /// `Engine.LogOldValues` (see `Op::OldValues`): one operation per cube
    /// written, each cell once. Read under the written cubes' commit locks,
    /// before the writes are applied; nothing without the setting.
    ///
    /// (The setting is read once a write; what it costs when on is kept out
    /// of the writers' code, as code the compiler lays out apart and takes
    /// for the path not taken.)
    #[inline]
    pub(super) fn old_values(&self, model: &Model, ops: &[Op]) -> Vec<Op> {
        if !self.config.engine.log_old_values {
            return Vec::new();
        }
        std::hint::cold_path();
        Self::read_old_values(model, ops)
    }

    #[cold]
    #[inline(never)]
    fn read_old_values(model: &Model, ops: &[Op]) -> Vec<Op> {
        let mut out: Vec<(NameKey, Op, std::collections::HashSet<Vec<ElementId>>)> = Vec::new();
        for op in ops {
            let Some((cube, cells)) = op.cell_writes() else { continue };
            let Ok(c) = model.cube(cube) else { continue };
            let key = NameKey::new(c.name());
            let at = match out.iter().position(|(k, _, _)| *k == key) {
                Some(at) => at,
                None => {
                    out.push((
                        key,
                        Op::OldValues { cube: c.name().to_string(), cells: Vec::new() },
                        Default::default(),
                    ));
                    out.len() - 1
                }
            };
            let (_, Op::OldValues { cells: old, .. }, seen) = &mut out[at] else { unreachable!() };
            for w in cells {
                if seen.insert(w.coords.clone()) {
                    let value = c.stored_now(&w.coords, matches!(w.value, CellValue::String(_)));
                    old.push(CellWrite { coords: w.coords.clone(), value });
                }
            }
        }
        out.into_iter().map(|(_, op, _)| op).collect()
    }

    fn execute_cells(&self, ops: Vec<Op>) -> Result<u64> {
        let deadline = std::time::Instant::now() + Duration::from_secs(self.config.engine.lock_wait_seconds.max(1));
        loop {
            let gate = crate::cancel::read(&self.gate, || "the database's model changes to end".into());
            self.refuse_if_broken()?;
            let model = self.model();
            let mut batches: Vec<((Arc<Cube>, Writes), bool)> = Vec::with_capacity(ops.len());
            for op in &ops {
                if let Some((cube, cells)) = op.cell_writes() {
                    batches.push((validate_writes(&model, cube, cells, op.adds())?, op.adds()));
                }
            }
            // Before the locks: the record encoded (a small write's too: it
            // was encoded under the cubes' locks and the log's), a large
            // write's numbers sorted into their run (the writers of a cube
            // do this at once).
            let mut encoded = Wal::encode_ops(&ops)?;
            let mut prepared: Vec<Option<crate::store::PreparedRun>> = batches
                .iter()
                .map(|((cube, writes), add)| if *add { None } else { cube.prepare_writes(writes) })
                .collect();
            let mut cubes: Vec<Arc<Cube>> = batches.iter().map(|((c, _), _)| c.clone()).collect();
            cubes.sort_by_key(|c| NameKey::new(c.name()));
            cubes.dedup_by(|a, b| Arc::ptr_eq(a, b));
            let locks: Vec<_> = cubes
                .iter()
                .map(|c| crate::cancel::lock_briefly(&c.commit, || format!("the writers of cube '{}'", c.name())))
                .collect();
            if let Some(owned) = cubes.iter().find(|c| c.owner() != 0).cloned() {
                // A transaction holds the cube: wait for it without holding
                // any lock (its commit needs the gate), then validate again.
                drop(locks);
                drop(gate);
                owned.wait_released(deadline)?;
                continue;
            }
            let shards: BTreeSet<u32> = cubes.iter().map(|c| c.shard()).collect();
            // What the cells held, read under the locks (`Engine.LogOldValues`).
            let old = self.old_values(&model, &ops);
            if !old.is_empty() {
                let mut all = ops.clone();
                all.extend(old);
                encoded = Wal::encode_ops(&all)?;
            }
            // The record takes its place in the log under the locks (so the
            // log holds a cube's writes in the order they are applied), and
            // is written to the file once they are released, and made
            // durable after that (see `Wal::wait_durable`): the writers of a
            // cube, and of the cubes of a shard, share the writes and the
            // syncs of the log. (The cube's lock was held across the write
            // to the file: writers of one cube committed half as fast from
            // four of them as one alone; architecture L-W6.)
            let mut tag = 0;
            let (taken, lsn, log) = if shards.len() == 1 {
                // Read the catalog position while holding the cube locks, so the
                // tag orders this write after any catalog record touching them.
                let catalog_lsn = self.wal.last_lsn();
                // (The write is acknowledged once the catalog record it is
                // tagged with is on disk too, not logged after it: under
                // the locks and the gate that wait held the model changes
                // off, whose record it was, and two commits shared a sync
                // where thirty do. A record found after a crash without
                // its catalog record was never acknowledged: recovery
                // leaves it out.)
                // What it waits for is the last catalog record it depends
                // on: writes into sandboxes are logged to the catalog aside
                // and not waited for (every sandbox write cost the cell
                // writers beside it a catalog sync: a quarter of 64 writers
                // into sandboxes halved the commits each sync covered). The
                // records of its cubes in the catalog were in the file
                // before their locks were let go, at or before
                // `catalog_lsn`.
                tag = self.wal.dependent_lsn().min(catalog_lsn);
                let shard = *shards.iter().next().expect("one shard");
                let log = self.shards.log(shard)?;
                let taken = log.take_encoded(&encoded, catalog_lsn, tag)?;
                let lsn = taken.lsn();
                (Some(taken), lsn, Some(log))
            } else {
                // Cross-shard transactions stay atomic through the catalog log,
                // written to the file under the locks: the next writer of
                // these cubes tags its record with the catalog's last
                // position in the file, which must be this one or later.
                let lsn = self.wal.append_encoded(&encoded, 0)?;
                self.notify_catalog();
                (None, lsn, None)
            };
            let now = now_ms();
            // (The cells written are let go of after the locks.)
            let mut written = Vec::with_capacity(batches.len());
            let applying = crate::cube::Applying::begin();
            for (((cube, writes), add), prepared) in batches.into_iter().zip(prepared.drain(..)) {
                if add {
                    cell_effect(cube, writes, add).apply(now, &self.shards);
                } else {
                    written.push(self.shards.apply_writes(&cube, writes, prepared, now));
                }
            }
            drop(applying);
            drop(locks);
            // In the file before the gate is let go: a checkpoint (the gate
            // alone) covers every record applied, and finds it in the file.
            let in_file = match (&log, taken) {
                (Some(log), Some(taken)) => log.write_taken(taken).map(|_| ()),
                _ => Ok(()),
            };
            if let Err(e) = in_file {
                // Applied, and not in the log (nor, maybe, records others
                // applied after it): memory is no longer what the log holds.
                return Err(self
                    .break_down(&format!("a write to the transaction log failed after its cells were applied: {e}")));
            }
            drop(gate);
            drop(written);
            match &log {
                Some(log) => {
                    log.wait_durable(lsn)?;
                    self.wal.wait_durable(tag)?;
                }
                None => self.wal.wait_durable(lsn)?,
            }
            return Ok(lsn);
        }
    }

    /// Writes into sandboxes (every operation a `SandboxWrite`), on one
    /// node: under the gate shared and the sandboxes' own locks, logged to
    /// the catalog and written into the sandboxes in place. The model is not
    /// copied, and model changes are only held off while it is logged.
    pub(super) fn execute_sandbox_writes(&self, ops: Vec<Op>) -> Result<u64> {
        self.execute_sandbox_writes_staged(ops, None)
    }

    /// As [`Self::execute_sandbox_writes`], for writes whose addresses are
    /// ids of `staged_on` (a transaction's model): where the model has
    /// changed since, each address is followed to the element it named
    /// (see `transaction::follow`), and cells of an element deleted
    /// meanwhile are left out, as the delete would have purged them had
    /// the writes come first. (They were checked against the model as it
    /// is alone: a write after such a delete failed whole, and one after an
    /// element was added could not tell.)
    pub(super) fn execute_sandbox_writes_staged(&self, ops: Vec<Op>, staged_on: Option<&Model>) -> Result<u64> {
        let mut encoded = Wal::encode_ops(&ops)?;
        let gate = crate::cancel::read(&self.gate, || "the database's model changes to end".into());
        self.refuse_if_broken()?;
        let model = self.model();
        let ops = match staged_on {
            Some(then) if then.generation != model.generation => {
                let mut changed = false;
                let mut kept = Vec::with_capacity(ops.len());
                for op in ops {
                    let dims = transaction::addresses(&op)
                        .and_then(|cube| then.cube(cube).and_then(|c| then.cube_dimensions(c)).ok());
                    match dims.map_or(transaction::Followed::Same, |dims| transaction::follow(&op, &dims, &model)) {
                        transaction::Followed::Same => kept.push(op),
                        transaction::Followed::Changed(op) => {
                            changed = true;
                            kept.push(*op);
                        }
                        transaction::Followed::Gone => changed = true,
                    }
                }
                if kept.is_empty() {
                    return Ok(self.wal.last_lsn());
                }
                if changed {
                    encoded = Wal::encode_ops(&kept)?;
                }
                kept
            }
            _ => ops,
        };
        let mut cubes = Vec::with_capacity(ops.len());
        let mut sandboxes: Vec<((NameKey, NameKey), Arc<crate::sandbox::Sandbox>)> = Vec::new();
        for op in &ops {
            let Op::SandboxWrite { owner, name, cube, cells } = op else {
                unreachable!("only writes into sandboxes come here")
            };
            cubes.push(stage::check_sandbox_write(&model, owner, name, cube, cells)?);
            let key = (NameKey::new(owner), NameKey::new(name));
            if !sandboxes.iter().any(|(k, _)| *k == key) {
                let s = model.sandboxes.get(&key).expect("checked above").clone();
                sandboxes.push((key, s));
            }
        }
        // (In name order, as the cubes' locks are taken.)
        sandboxes.sort_by(|a, b| a.0.cmp(&b.0));
        let mut writers: Vec<_> = sandboxes.iter().map(|(_, s)| s.writer()).collect();
        // (Aside: no cell write of a cube depends on it.)
        let lsn = self.wal.append_encoded_aside(&encoded)?;
        for (op, cube) in ops.into_iter().zip(cubes) {
            let Op::SandboxWrite { owner, name, cells, .. } = op else { unreachable!() };
            let key = (NameKey::new(&owner), NameKey::new(&name));
            let at = sandboxes.iter().position(|(k, _)| *k == key).expect("held above");
            writers[at].write(&cube, cells);
        }
        self.sandbox_writes.fetch_add(1, Ordering::AcqRel);
        drop(writers);
        drop(gate);
        self.notify_catalog();
        self.wal.wait_durable(lsn)?;
        Ok(lsn)
    }

    /// See the field: read before a sandbox's contents are copied.
    pub(super) fn sandbox_writes(&self) -> u64 {
        self.sandbox_writes.load(Ordering::Acquire)
    }

    fn execute_model(&self, ops: Vec<Op>) -> Result<u64> {
        let mut txn = self.begin();
        txn.execute(ops)?;
        txn.commit()
    }

    /// Adds an `AssignShard` op after every `CreateCube` that has none:
    /// new cubes go to the least loaded shard. The decision is logged, so
    /// replay is deterministic.
    fn place_new_cubes(&self, model: &Model, ops: Vec<Op>) -> Vec<Op> {
        if !ops.iter().any(|o| matches!(o, Op::CreateCube { .. })) {
            return ops;
        }
        let mut loads = vec![0u64; self.shards.count as usize];
        for c in model.cubes().filter(|c| c.attribute_dimension().is_none()) {
            if let Some(l) = loads.get_mut(c.shard() as usize) {
                let (n, s) = c.stored_cells();
                // Weight: stored cells, plus one so empty cubes still spread.
                *l += (n + s) as u64 + 1;
            }
        }
        // In a cluster, a cube written in the same transaction it is created
        // in must live on this node (the transaction cannot span nodes).
        let written_here: BTreeSet<NameKey> = match &self.config.sharding.role {
            Some(_) => ops.iter().filter_map(|o| o.cell_writes().map(|(cube, _)| NameKey::new(cube))).collect(),
            None => BTreeSet::new(),
        };
        let assigned: Vec<NameKey> = ops
            .iter()
            .filter_map(|o| if let Op::AssignShard { cube, .. } = o { Some(NameKey::new(cube)) } else { None })
            .collect();
        let mut out = Vec::with_capacity(ops.len() + 1);
        for op in ops {
            let create = if let Op::CreateCube { name, .. } = &op { Some(name.clone()) } else { None };
            out.push(op);
            if let Some(name) = create {
                if !assigned.contains(&NameKey::new(&name)) {
                    let shard = if written_here.contains(&NameKey::new(&name)) {
                        let local: Vec<u64> = loads
                            .iter()
                            .enumerate()
                            .map(|(s, l)| if self.shards.is_local(s as u32) { *l } else { u64::MAX })
                            .collect();
                        placement::least_loaded(&local)
                    } else {
                        placement::least_loaded(&loads)
                    };
                    loads[shard as usize] += 1;
                    out.push(Op::AssignShard { cube: name, shard });
                }
            }
        }
        out
    }

    /// Commits a transaction's operations on a cluster, where one consensus
    /// group cannot yet take model changes together with cell writes, nor
    /// cell writes of several shards (that needs two-phase commit): model
    /// changes (and every other operation bound for the catalog) commit
    /// first, in their order, as one entry, then the cell writes of each
    /// shard. The catalog follows the cell addresses of the operations it
    /// takes by name as it stages them (see `transaction::for_cluster`);
    /// cell coordinates of data cubes are followed to the element of the
    /// same name, type and hierarchy on the committed model, since element
    /// ids are assigned by the catalog group (see
    /// [`Dimension::element_as_in`]), and a cell of an element that no
    /// longer stands so is left out, as on one node. Each step is atomic;
    /// the sequence is not.
    fn commit_staged_on_cluster(&self, staged: &Model, ops: Vec<Op>, holder: u64) -> Result<u64> {
        // The shard leaders let the owner's writes through (see
        // [`Transaction::own`]).
        let _restore = RestoreHolder(CURRENT_HOLDER.with(|h| h.replace(holder)));
        if let Some(lsn) = self.commit_staged_two_phase(staged, &ops)? {
            return Ok(lsn);
        }
        let is_data =
            |o: &Op| o.cell_writes().is_some_and(|(cube, _)| !is_attribute_object(cube) && !cube.starts_with('}'));
        let (cells, catalog): (Vec<Op>, Vec<Op>) = ops.into_iter().partition(is_data);
        let mut lsn = self.last_lsn();
        if !catalog.is_empty() {
            lsn = self.execute(catalog)?;
        }
        if cells.is_empty() {
            return Ok(lsn);
        }
        let (catalog_at, model) = (self.last_lsn(), self.model());
        for (_, group) in Self::cells_on(staged, &model, &cells) {
            let cubes: Vec<NameKey> =
                group.iter().filter_map(|o| o.cell_writes().map(|(c, _)| NameKey::new(c))).collect();
            lsn = match self.execute(group) {
                Ok(at) => at,
                // Refused for what the cells meant on a model this node had
                // not caught up with (another node's model change: a leaf
                // made a consolidation, an element deleted): the catalog is
                // caught up and the cells are resolved again on it, once,
                // and those that no longer stand so are left out, as one
                // node leaves them out. (The run failed whole.)
                Err(e) if !matches!(e, Error::Cluster { .. }) => {
                    if let Some(remote) = self.remote.read().clone() {
                        remote.follow_catalog(self.name());
                    }
                    if self.last_lsn() <= catalog_at {
                        return Err(e);
                    }
                    let refused: Vec<Op> = cells
                        .iter()
                        .filter(|o| o.cell_writes().is_some_and(|(c, _)| cubes.contains(&NameKey::new(c))))
                        .cloned()
                        .collect();
                    let mut at = lsn;
                    for (_, again) in Self::cells_on(staged, &self.model(), &refused) {
                        at = self.execute(again)?;
                    }
                    at
                }
                Err(e) => return Err(e),
            };
        }
        Ok(lsn)
    }

    /// Cell writes of data cubes, ids of `staged`, followed onto `model`
    /// (see [`Self::commit_staged_on_cluster`]), by the shard they go to.
    fn cells_on(staged: &Model, model: &Model, cells: &[Op]) -> BTreeMap<u32, Vec<Op>> {
        let mut by_shard: BTreeMap<u32, Vec<Op>> = BTreeMap::new();
        for op in cells {
            let Some((cube, cells)) = op.cell_writes() else { continue };
            let (Ok(old), Ok(new)) = (staged.cube(cube), model.cube(cube)) else { continue };
            let (Ok(old_dims), Ok(new_dims)) = (staged.cube_dimensions(old), model.cube_dimensions(new)) else {
                continue;
            };
            // (Each id once per dimension: a load writes the same elements
            // again and again.)
            let mut seen: Vec<rustc_hash::FxHashMap<ElementId, Option<ElementId>>> =
                vec![Default::default(); new_dims.len()];
            let mut writes = Vec::with_capacity(cells.len());
            'cells: for c in cells {
                let mut coords = Vec::with_capacity(c.coords.len());
                for (k, ((od, nd), id)) in old_dims.iter().zip(&new_dims).zip(&c.coords).enumerate() {
                    match *seen[k].entry(*id).or_insert_with(|| nd.element_as_in(od, *id)) {
                        Some(nid) => coords.push(nid),
                        None => continue 'cells,
                    }
                }
                writes.push(CellWrite { coords, value: c.value.clone() });
            }
            if !writes.is_empty() {
                by_shard.entry(new.shard()).or_default().push(op.with_cells(new.name().to_string(), writes));
            }
        }
        by_shard
    }

    /// Starts a multi-step transaction (process runs, OData atomicity groups).
    ///
    /// The transaction works on a snapshot of the model plus private copies
    /// of the cubes it writes, and sees all its own changes. It locks only
    /// the cubes it writes (other writers of those cubes wait; readers and
    /// writers of other cubes do not). Commit takes the database's write
    /// lock briefly, re-applies the transaction's operations if other model
    /// changes were committed meanwhile, and logs everything as one catalog
    /// record. Dropping it without committing discards everything.
    pub fn begin(&self) -> Transaction<'_> {
        // (Before the model: see `Transaction::sandbox_writes`.)
        let sandbox_writes = self.sandbox_writes();
        let base = self.model();
        // Ids are distinct across a cluster: the node's number leads.
        let node = self.config.sharding.role.as_ref().map_or(0, |r| r.node);
        Transaction {
            db: self,
            id: (node << 48) | (NEXT_TRANSACTION.fetch_add(1, Ordering::Relaxed) & ((1 << 48) - 1)),
            owned: Vec::new(),
            owned_remote: Vec::new(),
            named: Vec::new(),
            base_generation: base.generation,
            sandbox_writes,
            model: (*base).clone(),
            base,
            effects: Vec::new(),
            keep_effects: false,
            ops: Vec::new(),
            streamed: Default::default(),
            kept: Default::default(),
            adding: HashMap::new(),
            last: None,
            cleared: Vec::new(),
            now: now_ms(),
            private: HashMap::new(),
            read_model: parking_lot::Mutex::new(None),
            staged_model: false,
            locked: Vec::new(),
            heir: None,
            refuse: None,
            refused: false,
        }
    }

    // ----- convenience API -----

    pub fn write_cell(&self, cube: &str, address: &[ElementSpec], value: impl Into<CellValue>) -> Result<u64> {
        let model = self.model();
        let c = model.cube(cube)?;
        let coords = model.resolve(c, address)?;
        self.execute(vec![Op::WriteCells {
            cube: c.name().to_string(),
            cells: vec![CellWrite { coords, value: value.into() }],
        }])
    }

    pub fn read_cell(&self, cube: &str, address: &[ElementSpec]) -> Result<CellValue> {
        let model = self.model();
        let c = model.cube(cube)?;
        let coords = model.resolve(c, address)?;
        model.read_cell(c, &coords)
    }

    /// Reads a cell addressed by element ids within a given model snapshot.
    pub fn read_cell_ids(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> Result<CellValue> {
        model.read_cell(cube, coords)
    }

    // ----- checkpoints -----

    /// Writes a checkpoint of the catalog and every shard and deletes the log
    /// segments it covers. Returns the catalog LSN of the checkpoint.
    pub fn checkpoint(&self) -> Result<u64> {
        self.checkpoint_with(false)
    }

    fn checkpoint_with(&self, force: bool) -> Result<u64> {
        Ok(self.checkpoint_leaving(force)?.0)
    }

    /// Writes a checkpoint (see [`Self::checkpoint`]); gives its position
    /// and the files it left that it would have removed (an older image or
    /// a run file a reader still has mapped: the next checkpoint tries
    /// again).
    fn checkpoint_leaving(&self, force: bool) -> Result<(u64, Vec<PathBuf>)> {
        if let Some(reason) = self.damage() {
            return Err(Error::Stored(format!("no checkpoint is written: {reason}")));
        }
        let _ckpt = self.checkpoint_lock.lock();
        if self.shutdown.load(Ordering::Acquire) {
            return Err(Error::Stored("no checkpoint is written: the database is shut down".into()));
        }
        let dir = &self.config.storage.data_directory;
        let (model, stores, lsn, shard_lsns, sandboxes) = {
            let _gate = crate::cancel::write(&self.gate, || "the database's writers to end".into());
            let lsn = self.wal.last_lsn();
            let logs = self.shards.all_logs();
            let unchanged = logs.iter().all(|(_, l)| l.bytes_since_checkpoint() == 0);
            if !force && unchanged && checkpoint::list_checkpoints(dir)?.last().is_some_and(|(l, _)| *l == lsn) {
                return Ok((lsn, Vec::new()));
            }
            let model = self.model();
            let stores: Vec<(Arc<Cube>, CellStore)> = model
                .cubes()
                .filter(|c| c.attribute_dimension().is_none())
                .map(|c| (c.clone(), c.clone_store()))
                .collect();
            // (Copied here: what is written into a sandbox goes into it in
            // place, under the gate shared. The batches are shared.)
            let sandboxes = sandboxes_now(&model);
            let first_new = self.wal.rotate()?;
            debug_assert_eq!(first_new, lsn + 1);
            let mut shard_lsns = Vec::with_capacity(logs.len());
            for (id, log) in &logs {
                let next = log.rotate()?;
                shard_lsns.push((*id, next - 1));
            }
            (model, stores, lsn, shard_lsns, sandboxes)
        };
        let started = std::time::Instant::now();
        let data = image_header(&model, &stores, lsn, shard_lsns.clone(), sandboxes);
        // Streamed from the stores' shared runs (the cubes are not copied).
        let refs: Vec<&CellStore> = stores.iter().map(|(_, s)| s).collect();
        let files = checkpoint::RunFiles::new(dir, &self.run_ids);
        let path = checkpoint::write(dir, &data, &refs, &files)?;
        checkpoint::named(dir);
        // What this checkpoint cost to write (runs written before stay).
        self.last_image_bytes.store(fs::metadata(&path).map_or(0, |m| m.len()) + files.written(), Ordering::Relaxed);
        drop(stores);
        self.wal.delete_segments_before(lsn + 1)?;
        self.spills.lock().retain(|(at, path)| {
            if *at <= lsn {
                let _ = fs::remove_file(path);
            }
            *at > lsn
        });
        let logs: HashMap<u32, Arc<Wal>> = self.shards.all_logs().into_iter().collect();
        for (id, shard_lsn) in &shard_lsns {
            if let Some(log) = logs.get(id) {
                log.delete_segments_before(shard_lsn + 1)?;
            }
        }
        let mut left = Vec::new();
        for (old, p) in checkpoint::list_checkpoints(dir)? {
            if old < lsn && fs::remove_file(&p).is_err() {
                left.push(p);
            }
        }
        left.extend(files.remove_unused());
        tracing::info!(lsn, shards = shard_lsns.len(), path = %path.display(), elapsed_ms = started.elapsed().as_millis() as u64, "checkpoint written");
        Ok((lsn, left))
    }

    /// Removes deleted and overwritten cell values from the data folder's
    /// files at once: merges every cube's runs into one (which leaves out
    /// the cells removed), writes a checkpoint (which removes the log
    /// segments, the older image and the run files that held them), and
    /// removes the damaged log tails kept beside log segments. Backups,
    /// sandboxes and the audit log are not reached.
    pub fn purge_deleted(&self) -> Result<PurgeReport> {
        let started = Instant::now();
        let dir = self.config.storage.data_directory.clone();
        let before = files_under(&dir);
        let cubes = self.model().cubes().filter(|c| c.merge_all()).count();
        let (lsn, mut left) = self.checkpoint_leaving(true)?;
        for path in before.iter().filter(|p| p.extension().is_some_and(|x| x == "damaged")) {
            if fs::remove_file(path).is_err() && path.exists() {
                left.push(path.clone());
            }
        }
        let removed = before.iter().filter(|p| !p.exists()).count();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        tracing::info!(lsn, cubes, removed, left = left.len(), elapsed_ms, "deleted values purged");
        Ok(PurgeReport { lsn, cubes, removed, left, elapsed_ms })
    }

    /// Bytes logged (catalog and shards) since the last checkpoint.
    fn log_bytes_since_checkpoint(&self) -> u64 {
        self.wal.bytes_since_checkpoint()
            + self.shards.all_logs().iter().map(|(_, l)| l.bytes_since_checkpoint()).sum::<u64>()
    }

    /// Stops background maintenance, and lets the folder go: from here on
    /// the database takes no changes (another server may have opened it).
    /// (Nothing is left to flush: a record is handed to the system as it is
    /// written.)
    pub fn shutdown(&self) -> Result<()> {
        {
            // (With no commit under way: what was let in is written.)
            let _gate = crate::cancel::write(&self.gate, || "the database's writers to end".into());
            self.shutdown.store(true, Ordering::Release);
        }
        let _checkpoint = self.checkpoint_lock.lock();
        self.lock.lock().take();
        Ok(())
    }
}

mod transaction;
pub use transaction::*;

mod backup;
pub use backup::{verify_backup, BackupFile, BackupManifest, BackupReport};

/// What [`Database::purge_deleted`] did: the checkpoint's position, the
/// cubes merged, how many files went and those that could not go yet.
#[derive(Debug, Clone)]
pub struct PurgeReport {
    pub lsn: u64,
    pub cubes: usize,
    pub removed: usize,
    pub left: Vec<PathBuf>,
    pub elapsed_ms: u64,
}

/// Every file under a folder, in its folders too.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => todo.push(e.path()),
                Ok(t) if t.is_file() => out.push(e.path()),
                _ => {}
            }
        }
    }
    out
}

/// The header of a whole database's image (a checkpoint, a backup): the
/// model as `model` holds it, with the cubes of `stores`.
fn image_header(
    model: &Model,
    stores: &[(Arc<Cube>, CellStore)],
    lsn: u64,
    shard_lsns: Vec<(u32, u64)>,
    sandboxes: Vec<Arc<crate::sandbox::Sandbox>>,
) -> CheckpointData {
    CheckpointData {
        users: model.users().cloned().collect(),
        holds: holds_snapshot(model),
        locks: model.locks.values().cloned().collect(),
        reservations: model.reservations.clone(),
        prepared: model.prepared.iter().map(|((t, _), v)| (t.clone(), v.clone())).collect(),
        decisions: model.decisions.iter().map(|(k, v)| (k.clone(), *v)).collect(),
        awaiting: model.awaiting.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        decisions_dropped: model.decisions_dropped,
        cluster: model.cluster.clone(),
        annotations: model.annotations.iter().cloned().collect(),
        sandboxes,
        private_views: private_views_snapshot(model),
        private_subsets: private_subsets_snapshot(model),
        processes: model.processes().cloned().collect(),
        chores: model.chores().cloned().collect(),
        lsn,
        dimensions: model.dimensions().filter(|d| !is_attribute_object(d.name())).cloned().collect(),
        cubes: stores.iter().map(|(c, _)| cube_definition(model, c)).collect(),
        attribute_cubes: attribute_definitions(model),
        shard_lsns,
        catalog_lsn: 0,
    }
}

/// Copies of the model's sandboxes as they are now (see `Sandbox::clone`).
fn sandboxes_now(model: &Model) -> Vec<Arc<crate::sandbox::Sandbox>> {
    model.sandboxes.values().map(|s| Arc::new((**s).clone())).collect()
}

/// A step of a cube move that takes or keeps the cube (see `move_cube`).
type MoveStep<'a, T> = dyn Fn(&Database) -> Result<T> + Sync + 'a;

/// How long a move asks for the catalog's switch again while it is not
/// known to be made.
const MOVE_SWITCH_FOR: Duration = Duration::from_secs(300);
/// How long a move keeps its cube for the leader of the cube's old shard to
/// have the switch.
const MOVE_SEEN_FOR: Duration = Duration::from_secs(60);

/// A move's hold on its cube (see `Database::move_cube_copied`).
struct MoveHold {
    lease: Duration,
    /// When the cube was last kept.
    renewed: Mutex<std::time::Instant>,
    /// Why the cube is not the move's any more.
    lost: Mutex<Option<String>>,
    /// The move has no more use for the cube.
    done: AtomicBool,
    /// The leader of the cube's old shard has the cube on another shard.
    left: AtomicBool,
}

impl MoveHold {
    /// Whether the cube is still the move's.
    fn kept(&self, cube: &str) -> Result<()> {
        if let Some(why) = self.lost.lock().clone() {
            return Err(Error::invalid(format!(
                "the move of cube '{cube}' lost its hold on the cube ({why}): nothing was moved; move it again"
            )));
        }
        if self.renewed.lock().elapsed() >= self.lease {
            return Err(Error::invalid(format!(
                "the move of cube '{cube}' could not keep the cube for longer than {}s: nothing was moved; move it again",
                self.lease.as_secs()
            )));
        }
        Ok(())
    }
}

/// See `Database::shard_writes_left_out`.
static LEFT_OUT: Mutex<std::collections::VecDeque<String>> = Mutex::new(std::collections::VecDeque::new());

fn left_out(what: String) {
    let mut all = LEFT_OUT.lock();
    if all.len() >= 64 {
        all.pop_front();
    }
    all.push_back(what);
}

/// One move of a rebalancing plan.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CubeMove {
    pub cube: String,
    pub from: u32,
    pub to: u32,
    /// Stored cells that move.
    pub cells: u64,
}

/// Cells per page of a cube move.
const MOVE_PAGE: usize = 100_000;
/// Names of the staging cubes of cube moves.
pub const MOVING_PREFIX: &str = "Moving_~";
/// How long a write whose cube has moved is sent again for (see
/// `Database::execute_clustered`).
const MOVED_RETRY_FOR: Duration = Duration::from_secs(5);
/// Says, in an error, that a cube left the shard a write was waiting on.
const MOVED: &str = "moved to another shard";

thread_local! {
    /// The transaction whose writes the current thread commits through the
    /// cluster (0: none); see [`Remote::execute_as`].
    static CURRENT_HOLDER: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Puts back the holder [`CURRENT_HOLDER`] had when it is dropped (a panic
/// on the way included).
struct RestoreHolder(u64);

impl Drop for RestoreHolder {
    fn drop(&mut self) {
        CURRENT_HOLDER.with(|h| h.set(self.0));
    }
}

fn remove_temp_files(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.path().extension().is_some_and(|x| x == "tmp") {
                let _ = fs::remove_file(e.path());
            }
            // (The other names a backup that did not finish gave run files.)
            if e.file_name().to_string_lossy().starts_with(backup::STAGING_PREFIX) {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
}

/// Says that a thread the database relies on could not be started: without
/// it there are no checkpoints, or prepared transactions are not finished,
/// or leases are not renewed, and nothing else would tell (robustness D3).
fn not_started(thread: &str, error: Option<std::io::Error>) {
    if let Some(error) = error {
        tracing::error!(thread, %error, "a maintenance thread of the database could not be started: what it does is not done");
    }
}

/// Renews the leases of the cubes transactions of this node own at the
/// leaders of their shards on other nodes, several times per lease.
///
/// The lease is what frees a cube whose owner's node died: it is short
/// (`Engine.LockLeaseSeconds`), and a transaction that lives longer keeps
/// its ownership by renewing it. A node that is cut off from a leader for
/// longer than the lease loses its ownership there; its transaction's
/// writes are still applied when it commits, but other writers of the cube
/// are no longer held off meanwhile.
fn spawn_lease_renewal(db: Weak<Database>) {
    let started = std::thread::Builder::new().name("saltydb-leases".into()).spawn(move || loop {
        let Some(db) = db.upgrade() else { return };
        if db.shutdown.load(Ordering::Acquire) {
            return;
        }
        let lease = Duration::from_secs(db.config.engine.lock_lease_seconds.max(1));
        let owned = db.owned_elsewhere.lock().clone();
        if let Some(r) = db.remote.read().clone().filter(|_| !owned.is_empty()) {
            // (Another owner by now, or no leader: nothing to renew.) A
            // few at a time: each renewal is a round trip to the cube's
            // leader, and a transaction over many cubes of other nodes must
            // have them all renewed well within a lease.
            for some in owned.chunks(8) {
                std::thread::scope(|s| {
                    for (tx, cube, shard) in some {
                        let (r, db) = (&r, &db);
                        s.spawn(move || db.renew_at_leader(&**r, *tx, cube, *shard, lease));
                    }
                });
            }
        }
        let pause = (lease / 5).clamp(Duration::from_millis(200), Duration::from_secs(5));
        drop(db);
        std::thread::sleep(pause);
    });
    not_started("saltydb-leases", started.err());
}

fn spawn_maintenance(db: Weak<Database>) {
    let interval = 1000;
    // Two threads: prepared transactions are resolved on time whatever the
    // other work takes (a checkpoint may take minutes).
    let resolving = db.clone();
    let resolver = std::thread::Builder::new().name("saltydb-resolve".into()).spawn(move || loop {
        std::thread::sleep(Duration::from_millis(interval));
        let Some(db) = resolving.upgrade() else { return };
        if db.shutdown.load(Ordering::Acquire) {
            return;
        }
        db.resolve_prepared();
    });
    not_started("saltydb-resolve", resolver.err());
    let maintenance = std::thread::Builder::new().name("saltydb-maintenance".into()).spawn(move || loop {
        std::thread::sleep(Duration::from_millis(interval));
        let Some(db) = db.upgrade() else { return };
        if db.shutdown.load(Ordering::Acquire) {
            return;
        }
        // (Nothing is merged or written from a damaged file.)
        if db.damage().is_some() {
            continue;
        }
        let model = db.model();
        for c in model.cubes() {
            c.compact_if_idle();
            c.relayout_if_due(|d| model.dimension(d).ok().cloned());
            c.widen_if_due(|d| model.dimension(d).ok().cloned());
        }
        drop(model);
        let limit = db.config.storage.checkpoint_after_log_bytes;
        // At least as much log as the last image is large: a load of a large
        // cube does not rewrite the whole store every few seconds.
        let due = limit.max(db.last_image_bytes.load(Ordering::Relaxed));
        if limit > 0 && db.log_bytes_since_checkpoint() >= due {
            if let Err(e) = db.checkpoint() {
                tracing::error!(error = %e, "automatic checkpoint failed");
            }
        }
    });
    not_started("saltydb-maintenance", maintenance.err());
}

// ---------------------------------------------------------------------------
// Staging: apply one operation to a transaction-private model copy.
// ---------------------------------------------------------------------------

mod stage;
pub use stage::*;

#[cfg(test)]
mod broken_tests;

#[cfg(test)]
mod cluster_commit_tests;
