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

mod changes;
mod shards;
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
    /// new leader of the shard (see [`Remote::settle_owners`]).
    pub fn owners_of_shard(&self, shard: u32) -> Vec<(String, u64, u64)> {
        let lease = Duration::from_secs(self.config.engine.lock_lease_seconds.max(1));
        let ms = |d: Duration| d.as_millis().min(u128::from(u64::MAX)) as u64;
        let mut out: Vec<(String, u64, u64)> = self
            .owned_elsewhere
            .lock()
            .iter()
            .filter(|(_, _, s)| *s == shard)
            .map(|(tx, cube, _)| (cube.clone(), *tx, ms(lease)))
            .collect();
        for c in self.model().cubes().filter(|c| c.shard() == shard) {
            if let Some((tx, left)) = c.owner_lease() {
                out.push((c.name().to_string(), tx, ms(left.unwrap_or(lease).min(lease))));
            }
        }
        out
    }

    /// Takes up ownerships of cubes of a shard that another leader of it
    /// granted (see [`Self::owners_of_shard`]): each owner holds its cube
    /// for what is left of its lease, unless the cube has an owner here.
    pub fn adopt_owners(&self, shard: u32, owners: &[(String, u64, u64)]) {
        let model = self.model();
        for (cube, tx, ms) in owners {
            if let Ok(c) = model.cube(cube) {
                if c.shard() == shard && *ms > 0 {
                    c.adopt_owner(*tx, Duration::from_millis(*ms));
                }
            }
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

    // ----- consensus snapshots -----

    /// Writes an image of the catalog (dimensions and cube definitions,
    /// control cubes' cells) and returns the catalog LSN it reflects.
    pub fn write_catalog_image<W: std::io::Write>(&self, w: W) -> Result<(u64, W)> {
        let _gate = crate::cancel::read(&self.gate, || "the database's model changes to end".into());
        let lsn = self.wal.last_lsn();
        let model = self.model();
        let data = CheckpointData {
            users: model.users().cloned().collect(),
            holds: holds_snapshot(&model),
            locks: model.locks.values().cloned().collect(),
            reservations: model.reservations.clone(),
            prepared: Vec::new(),
            decisions: model.decisions.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            awaiting: model.awaiting.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            decisions_dropped: model.decisions_dropped,
            cluster: model.cluster.clone(),
            annotations: model.annotations.iter().cloned().collect(),
            sandboxes: sandboxes_now(&model),
            private_views: private_views_snapshot(&model),
            private_subsets: private_subsets_snapshot(&model),
            processes: model.processes().cloned().collect(),
            chores: model.chores().cloned().collect(),
            lsn,
            dimensions: model.dimensions().filter(|d| !is_attribute_object(d.name())).cloned().collect(),
            cubes: Vec::new(),
            attribute_cubes: attribute_definitions(&model),
            shard_lsns: Vec::new(),
            catalog_lsn: 0,
        };
        let cubes: Vec<&Arc<Cube>> = model.cubes().filter(|c| c.attribute_dimension().is_none()).collect();
        // Control cubes travel with the catalog; user cubes' cells with their shards.
        let stores: Vec<CellStore> = cubes
            .iter()
            .map(|c| {
                if c.name().starts_with('}') {
                    c.clone_store()
                } else {
                    CellStore::new(c.dimensions().len(), &vec![1; c.dimensions().len()])
                }
            })
            .collect();
        let mut data = data;
        data.cubes = cubes.iter().map(|c| cube_definition(&model, c)).collect();
        let refs: Vec<&CellStore> = stores.iter().collect();
        Ok((lsn, checkpoint::write_image(w, &data, &refs, None)?))
    }

    /// Writes a snapshot of one shard's cells as a manifest and parts (see
    /// `checkpoint::write_snapshot`): the runs are not written again, the
    /// snapshot holds other names of their run files. Returns the shard LSN
    /// it reflects.
    pub fn write_shard_snapshot(&self, shard: u32, manifest: &Path, parts: &Path) -> Result<u64> {
        // No checkpoint meanwhile: it would remove the run files written
        // here before the snapshot has its own names for them.
        let _ckpt = self.checkpoint_lock.lock();
        // The stores are taken with no shard write in flight; the snapshot
        // is written after, without the lock.
        let gate = crate::cancel::write(&self.gate, || "the database's writers to end".into());
        let lsn = self.applied_lsn(Some(shard));
        // (Under the gate: the model published is that of this LSN.)
        let catalog_lsn = self.wal.last_lsn();
        let model = self.model();
        let cubes: Vec<Arc<Cube>> =
            model.cubes().filter(|c| c.attribute_dimension().is_none() && c.shard() == shard).cloned().collect();
        let stores: Vec<CellStore> = cubes.iter().map(|c| c.clone_store()).collect();
        drop(gate);
        let data = CheckpointData {
            users: Vec::new(),
            holds: Vec::new(),
            locks: Vec::new(),
            reservations: Vec::new(),
            prepared: model
                .prepared
                .iter()
                .filter(|(_, p)| p.shard == shard)
                .map(|((t, _), v)| (t.clone(), v.clone()))
                .collect(),
            decisions: Vec::new(),
            awaiting: Vec::new(),
            decisions_dropped: 0,
            cluster: None,
            annotations: Vec::new(),
            sandboxes: Vec::new(),
            private_views: Vec::new(),
            private_subsets: Vec::new(),
            processes: Vec::new(),
            chores: Vec::new(),
            lsn,
            dimensions: Vec::new(),
            cubes: cubes.iter().map(|c| cube_definition(&model, c)).collect(),
            attribute_cubes: Vec::new(),
            shard_lsns: vec![(shard, lsn)],
            catalog_lsn,
        };
        let refs: Vec<&CellStore> = stores.iter().collect();
        let files = checkpoint::RunFiles::new(&self.config.storage.data_directory, &self.run_ids);
        checkpoint::write_snapshot(manifest, parts, &data, &refs, &files)?;
        Ok(lsn)
    }

    /// Replaces the catalog with an image taken at catalog LSN `lsn` (a
    /// replica too far behind for the consensus log). Cubes that survive keep
    /// their cells (minus cells of deleted elements); the state is made
    /// durable with a checkpoint.
    pub fn install_catalog_image(&self, lsn: u64, image: impl std::io::Read) -> Result<()> {
        let data = checkpoint::decode(image)?;
        let cache_limit = self.config.engine.consolidation_cache_entries.max(1);
        {
            let _gate = crate::cancel::write(&self.gate, || "the database's writers to end".into());
            // (Cells purged and loaded, and the model replaced, as one write.)
            let _applying = crate::cube::Applying::begin();
            let old = self.model();
            let mut model = restore(data, cache_limit, &self.shards)?;
            let keys: Vec<NameKey> = model.cubes.keys().cloned().collect();
            // The cells this node has for a cube, without those of elements
            // that no longer exist.
            let purge = |model: &Model, kept: &Arc<Cube>| {
                for (pos, dname) in kept.dimensions().iter().enumerate() {
                    let (Ok(before), Ok(after)) = (old.dimension(dname), model.dimension(dname)) else { continue };
                    let dead: Vec<ElementId> = (0..before.id_capacity() as ElementId)
                        .filter(|id| before.element(*id).is_some() && after.element(*id).is_none())
                        .collect();
                    if !dead.is_empty() {
                        kept.purge(pos, &dead);
                    }
                }
            };
            // The cubes that are where they were keep their cells (the
            // staging cube of a move under way among them).
            let mut moved: Vec<NameKey> = Vec::new();
            for key in keys {
                let new = model.cubes[&key].clone();
                if new.name().starts_with('}') {
                    continue;
                }
                let same = old
                    .cubes
                    .get(&key)
                    .filter(|prev| prev.created_ms() == new.created_ms() && prev.dimensions() == new.dimensions());
                match same {
                    Some(prev) if prev.moved() == new.moved() => {
                        purge(&model, prev);
                        prev.set_shard(new.shard());
                        model.cubes.insert(key, prev.clone());
                    }
                    _ if new.moved().is_some() => moved.push(key),
                    _ => {}
                }
            }
            // A cube moved in what this node missed (or made and moved): the
            // cells this node has for it, if any, are those of the shard the
            // cube left. Its cells are the copy the move wrote to its
            // staging cube and what was written to the cube since: what this
            // node has applied of the copy (in the staging cube, if it has
            // that one: the one the image names, which the copy's further
            // records are written to, or the one this node had), and the
            // rest as it applies the shard's log (see `stage_shard_write`).
            for key in moved {
                let new = model.cubes[&key].clone();
                let copy = new.moved().and_then(|m| {
                    let staged = NameKey::new(&m.staged);
                    [model.cubes.get(&staged), old.cubes.get(&staged)]
                        .into_iter()
                        .flatten()
                        .find(|s| s.created_ms() == m.staged_created_ms && s.dimensions() == new.dimensions())
                        .cloned()
                });
                if let Some(copy) = copy {
                    purge(&model, &copy);
                    model.cubes.insert(key, Arc::new(new.adopting(&copy)));
                }
            }
            model.prepared = old.prepared.clone();
            model.generation = old.generation + 1;
            self.publish(model);
            self.wal.restart_at(lsn + 1)?;
            self.visible.store(lsn, Ordering::Release);
        }
        self.notify_catalog();
        self.checkpoint()?;
        Ok(())
    }

    /// Replaces a shard's cells with a snapshot taken at shard LSN `lsn` on
    /// another node and received as its manifest (at `manifest`) and its
    /// parts (files of the directory `parts`): the parts become run files
    /// here (other names of them), which the stores map as their runs.
    ///
    /// Waits first for this node's catalog to reach the catalog LSN the
    /// snapshot was taken with, as a shard's entry waits for the one it was
    /// validated against: the image's cubes are taken by name and
    /// incarnation, and a cube this node's catalog did not have yet (made,
    /// made again or moved here in what the node missed) lost its cells
    /// for good, the shard's log going on after the snapshot.
    pub fn install_shard_snapshot(&self, shard: u32, lsn: u64, manifest: &Path, parts: &Path) -> Result<()> {
        let catalog_lsn = checkpoint::snapshot_catalog_lsn(manifest)?;
        if catalog_lsn > self.wal.last_lsn() {
            // A cube move in the catalog meanwhile waits for this shard to
            // reach the copy's end, which this snapshot holds: it is told
            // (see `wait_shard_to_apply`).
            struct Pending<'a>(&'a Shards, u32);
            impl Drop for Pending<'_> {
                fn drop(&mut self) {
                    self.0.installing.lock().remove(&self.1);
                }
            }
            self.shards.installing.lock().insert(shard, (lsn, catalog_lsn));
            let _pending = Pending(&self.shards, shard);
            self.wait_catalog_to_apply(catalog_lsn)?;
        }
        {
            // No checkpoint until the stores hold the runs (it would remove
            // their files).
            let _ckpt = self.checkpoint_lock.lock();
            let runs = checkpoint::runs_dir(&self.config.storage.data_directory);
            let (layout, ids) = checkpoint::adopt_snapshot(manifest, &runs, parts, &self.run_ids)?;
            let image = checkpoint::snapshot_image(manifest, &layout)?;
            let _gate = crate::cancel::write(&self.gate, || "the database's writers to end".into());
            let model = self.model();
            let cubes: Vec<Arc<Cube>> =
                model.cubes().filter(|c| c.attribute_dimension().is_none() && c.shard() == shard).cloned().collect();
            let mut loaders: Vec<Option<crate::store::Loader>> = Vec::with_capacity(cubes.len());
            for c in &cubes {
                let caps: Vec<usize> = c
                    .dimensions()
                    .iter()
                    .map(|d| model.dimension(d).map(|d| d.id_capacity()))
                    .collect::<Result<_>>()?;
                loaders.push(Some(CellStore::loader(caps.len(), &caps)));
            }
            // Image cube position -> local cube position (same name and incarnation).
            let map: std::cell::RefCell<Vec<Option<usize>>> = std::cell::RefCell::new(Vec::new());
            let image_prepared: std::cell::RefCell<Vec<(String, checkpoint::PreparedTx)>> =
                std::cell::RefCell::new(Vec::new());
            let loaders_cell = std::cell::RefCell::new(&mut loaders);
            checkpoint::read_image(
                image,
                Some((&runs, Some(&ids))),
                |h| {
                    *image_prepared.borrow_mut() = h.prepared.clone();
                    *map.borrow_mut() = h
                        .cubes
                        .iter()
                        .map(|s| {
                            cubes.iter().position(|c| {
                                NameKey::new(&s.name) == NameKey::new(c.name()) && s.created_ms == c.created_ms()
                            })
                        })
                        .collect();
                    Ok(())
                },
                |chunk| {
                    let Some(Some(i)) = map.borrow().get(chunk.cube as usize).copied() else { return Ok(()) };
                    let mut loaders = loaders_cell.borrow_mut();
                    let Some(l) = loaders[i].as_mut() else { return Ok(()) };
                    let arity = l.arity().max(1);
                    if chunk.numeric_coords.len() != chunk.numeric_values.len() * arity
                        || chunk.text_coords.len() != chunk.text_values.len() * arity
                    {
                        return Err(Error::Stored("shard image: malformed cell data".into()));
                    }
                    if let Some(layout) = chunk.layout {
                        l.set_layout(layout);
                        return Ok(());
                    }
                    if let Some(run) = chunk.run {
                        return Ok(l.push_run_frame(run)?);
                    }
                    if let Some(r) = chunk.run_file {
                        return Ok(l.push_run_file(r.run, r.live, r.file, r.data)?);
                    }
                    if let Some((keys, words, file)) = chunk.filter {
                        l.push_filter_file(keys, words, file);
                        return Ok(());
                    }
                    for (k, v) in chunk.numeric_coords.chunks_exact(arity).zip(chunk.numeric_values) {
                        if v == 0.0 {
                            l.push_removal(k);
                        } else {
                            l.push_number(k, v);
                        }
                    }
                    for (k, v) in chunk.text_coords.chunks_exact(arity).zip(&chunk.text_values) {
                        l.push_text(k, v);
                    }
                    Ok(())
                },
            )?;
            for (c, l) in cubes.iter().zip(loaders.iter_mut()) {
                if let Some(l) = l.take() {
                    c.load_store(l.finish());
                }
            }
            let mut m = (*self.model()).clone();
            let prepared = Arc::make_mut(&mut m.prepared);
            prepared.retain(|_, p| p.shard != shard);
            prepared.extend(image_prepared.into_inner().into_iter().map(|(t, p)| ((t, p.shard), p)));
            m.generation += 1;
            let prepared = |txid: &str| m.prepared.contains_key(&(txid.to_string(), shard));
            self.shards.let_go_finished(shard, lsn, prepared);
            self.publish(m);
            self.shards.log(shard)?.restart_at(lsn + 1)?;
        }
        // Forced: the restarted shard log has nothing in it yet, so an
        // ordinary checkpoint could be skipped and leave the old shard
        // position recorded (a gap on the next start).
        self.checkpoint_with(true)?;
        Ok(())
    }

    /// Applies committed catalog-group entry `lsn` (catalog LSN = log index).
    /// Deterministic on every node: a transaction that fails is recorded as
    /// an empty record and reported as `Ok(Err(..))`. The outer error is a
    /// storage failure.
    pub fn apply_catalog_entry(&self, lsn: u64, timestamp_us: u64, ops: &[Op]) -> Result<Result<u64>> {
        // A cube move takes the cells of its staging cube: where this node
        // holds the staging cube's shard, the shard's log is applied as far
        // as the copy goes first (before the gate, which applying it takes).
        // No entry of that log up to there waits for this record: each was
        // taken before this record was asked for.
        if lsn > self.wal.last_lsn() {
            for op in ops {
                if let Op::MoveCube { staged, pages, .. } = op {
                    if let Some(shard) = self.model().cube(staged).ok().map(|s| s.shard()) {
                        if self.shards.is_local(shard) {
                            self.wait_shard_to_apply(shard, *pages, lsn)?;
                        }
                    }
                }
            }
        }
        let gate = crate::cancel::write(&self.gate, || "the database's writers to end".into());
        if lsn <= self.wal.last_lsn() {
            return Ok(Ok(lsn)); // already applied (restart replay)
        }
        let cache_limit = self.config.engine.consolidation_cache_entries.max(1);
        let ts = timestamp_us / 1000;
        let mut model = (*self.model()).clone();
        let mut effects = Vec::new();
        // Logged as staged: a transaction's operation sent with what its
        // ids meant, with its addresses followed (see `Op::Addressed`).
        let mut logged = Vec::with_capacity(ops.len());
        let staged: Result<()> = ops.iter().try_for_each(|op| match transaction::followed_on(&model, op) {
            Some(op) => {
                stage(&mut model, &op, &mut effects, cache_limit, ts)?;
                logged.push(op.into_owned());
                Ok(())
            }
            None => Ok(()),
        });
        let outcome = match staged {
            Ok(()) => {
                self.wal.append_record(&LogRecord {
                    lsn,
                    timestamp_us,
                    ops: logged,
                    catalog_lsn: 0,
                    user: None,
                    users: Vec::new(),
                    depends: None,
                })?;
                model.generation = self.model().generation + 1;
                Effect::apply_all(effects, ts, &self.shards);
                let membership = ops.iter().rev().find_map(|o| match o {
                    Op::SetClusterMembership { membership } => Some(membership.clone()),
                    _ => None,
                });
                self.publish(model);
                if let Some(m) = membership {
                    if let Some(r) = self.remote.read().clone() {
                        r.membership_applied(self.name(), &m);
                    }
                }
                Ok(lsn)
            }
            Err(e) => {
                self.wal.append_record(&LogRecord {
                    lsn,
                    timestamp_us,
                    ops: Vec::new(),
                    catalog_lsn: 0,
                    user: None,
                    users: Vec::new(),
                    depends: None,
                })?;
                Err(e)
            }
        };
        drop(gate);
        self.notify_catalog();
        Ok(outcome)
    }

    /// Applies committed shard-group entry `lsn` (shard LSN = log index).
    /// Waits until this node's catalog reaches the position the write was
    /// validated against. Writes to cubes deleted (or re-created) since, and
    /// cells of deleted elements, are dropped: they would have been purged
    /// anyway, so every replica ends in the same state.
    pub fn apply_shard_entry(
        &self,
        shard: u32,
        lsn: u64,
        timestamp_us: u64,
        write: &ShardWrite,
        ops: &[Op],
    ) -> Result<Result<u64>> {
        // Until the entry's cells are written, readers take the shard as
        // applied up to where it was before (see [`Self::visible_lsn`]).
        struct Applying<'a>(&'a Shards, u32);
        impl Drop for Applying<'_> {
            fn drop(&mut self) {
                self.0.applying.lock().remove(&self.1);
            }
        }
        {
            let mut applying = self.shards.applying.lock();
            let before = self.applied_lsn(Some(shard));
            applying.insert(shard, before);
        }
        let _applying = Applying(&self.shards, shard);
        self.apply_shard_entry_logged(shard, lsn, timestamp_us, write, ops)
    }

    /// The shard's log position whose cells readers on this node can see:
    /// the log's, less an entry that is logged but still being applied.
    fn visible_lsn(&self, shard: u32) -> u64 {
        let applying = self.shards.applying.lock();
        match applying.get(&shard) {
            Some(before) => *before,
            None => self.applied_lsn(Some(shard)),
        }
    }

    fn apply_shard_entry_logged(
        &self,
        shard: u32,
        lsn: u64,
        timestamp_us: u64,
        write: &ShardWrite,
        ops: &[Op],
    ) -> Result<Result<u64>> {
        if lsn <= self.applied_lsn(Some(shard)) {
            return Ok(Ok(lsn));
        }
        self.wait_catalog_to_apply(write.catalog_lsn)?;
        if ops.iter().any(twophase::is_tx_op) {
            return self.apply_shard_tx(shard, lsn, timestamp_us, ops);
        }
        let _gate = crate::cancel::read(&self.gate, || "the database's model changes to end".into());
        let model = self.model();
        let (kept, batches, failure, refused) = match Self::stage_shard_write(&model, shard, lsn, write, ops) {
            Ok((kept, batches, refused)) => (kept, batches, None, refused),
            Err(e) => {
                left_out(format!("entry {lsn} of shard {shard}: refused as it was applied: {e}"));
                (Vec::new(), Vec::new(), Some(e), None)
            }
        };
        let log = self.shards.log(shard)?;
        let mut cubes: Vec<Arc<Cube>> = batches.iter().map(|((c, _), _)| c.clone()).collect();
        cubes.sort_by_key(|c| NameKey::new(c.name()));
        cubes.dedup_by(|a, b| Arc::ptr_eq(a, b));
        let _commit: Vec<_> = cubes
            .iter()
            .map(|c| crate::cancel::lock(&c.commit, || format!("the writers of cube '{}'", c.name())))
            .collect();
        // Tag with the catalog position at apply time on this node, which is
        // where recovery must replay it.
        let catalog_lsn = self.wal.last_lsn();
        let mut kept = kept;
        let old = self.old_values(&model, &kept);
        kept.extend(old);
        if let Some(e) = failure {
            log.append_record(&LogRecord {
                lsn,
                timestamp_us,
                ops: Vec::new(),
                catalog_lsn,
                user: None,
                users: Vec::new(),
                depends: None,
            })?;
            return Ok(Err(e));
        }
        log.append_record(&LogRecord {
            lsn,
            timestamp_us,
            ops: kept,
            catalog_lsn,
            user: None,
            users: Vec::new(),
            depends: None,
        })?;
        let ts = timestamp_us / 1000;
        let _applying = crate::cube::Applying::begin();
        for ((cube, writes), add) in batches {
            cell_effect(cube, writes, add).apply(ts, &self.shards);
        }
        Ok(match refused {
            Some(e) => Err(e),
            None => Ok(lsn),
        })
    }

    /// The cell writes of a shard entry as this node applies them: the
    /// operations kept (for the log) and their validated cells. Writes to
    /// cubes deleted or re-created since the leader validated them, and
    /// cells of deleted elements, are dropped.
    ///
    /// The last of the result: the write is not to be acknowledged, because
    /// a cube of it has left the shard since the leader validated it (a
    /// move's copy of the cube was adopted on its new shard meanwhile). Its
    /// cells for that cube are dropped as those above are, and the writer
    /// is told, to write again where the cube is now. (It was told nothing:
    /// the write was acknowledged with its cells dropped.)
    ///
    /// `lsn`: the entry's position in the shard's log. A node that took an
    /// image of the catalog in place of records it missed applies entries
    /// from before a move it missed (see `crate::cube::Moved`): the copy,
    /// written to a staging cube that is gone, is the cube's cells and is
    /// written to the cube; and what was written to the cube itself up to
    /// the copy's end is of an earlier stay of the cube on the shard, and
    /// is left out.
    #[allow(clippy::type_complexity)]
    /// The last cells of shard entries this process left out as it applied
    /// them, each with why (the cube, the entry and its shard): what a node
    /// whose copy of a cube lacks cells its leader holds is asked first.
    /// (Of every database of the process: a diagnosis, not an account.)
    #[doc(hidden)]
    pub fn shard_writes_left_out() -> Vec<String> {
        LEFT_OUT.lock().iter().cloned().collect()
    }

    fn stage_shard_write(
        model: &Model,
        shard: u32,
        lsn: u64,
        write: &ShardWrite,
        ops: &[Op],
    ) -> Result<(Vec<Op>, Vec<((Arc<Cube>, Writes), bool)>, Option<Error>)> {
        let mut kept: Vec<Op> = Vec::new();
        let mut batches: Vec<((Arc<Cube>, Writes), bool)> = Vec::new();
        let mut left: Option<String> = None;
        for op in ops {
            let Some((cube, cells)) = op.cell_writes() else { continue };
            let expected =
                write.incarnations.iter().find(|(n, _)| NameKey::new(n) == NameKey::new(cube)).map(|(_, t)| *t);
            // The cube whose cells a write to staging cube `cube` (made at
            // `created`) is a part of the copy of, for this node: one moved
            // here by a move this entry is of.
            let copy_of = |created: Option<u64>| {
                model.cubes().find(|c| {
                    c.shard() == shard
                        && c.moved().is_some_and(|m| {
                            m.shard == shard
                                && lsn <= m.pages
                                && NameKey::new(&m.staged) == NameKey::new(cube)
                                && created.is_none_or(|t| t == m.staged_created_ms)
                        })
                })
            };
            // What is written as it is taken (`to`), and the cube a copy's
            // cells are written to besides, as they are (`copied`).
            let (to, copied) = match model.cube(cube) {
                Ok(c) => {
                    if expected.is_some_and(|t| t != c.created_ms()) {
                        left_out(format!(
                            "'{cube}', entry {lsn} of shard {shard}: the cube was made at {} and the write was for one made at {expected:?}",
                            c.created_ms()
                        ));
                        continue;
                    }
                    if c.shard() != shard {
                        left_out(format!("'{cube}', entry {lsn} of shard {shard}: the cube is in shard {}", c.shard()));
                        left.get_or_insert_with(|| cube.to_string());
                        continue;
                    }
                    if c.moved().is_some_and(|m| m.shard == shard && lsn <= m.pages) {
                        left_out(format!(
                            "'{cube}', entry {lsn} of shard {shard}: of before the move that brought the cube"
                        ));
                        continue;
                    }
                    // (A staging cube still there, of a move this node took
                    // from an image: its cells are the moved cube's too,
                    // and are written to both; a checkpoint keeps the two
                    // apart, and the copy's later records reached the
                    // staging cube alone once the node had been stopped.)
                    let moved = match c.name().starts_with(MOVING_PREFIX) {
                        true => copy_of(Some(c.created_ms())),
                        false => None,
                    };
                    (Some(c), moved)
                }
                // No such cube: the staging cube of the move that brought a
                // cube here, perhaps.
                Err(_) => match copy_of(expected) {
                    Some(moved) => (None, Some(moved)),
                    None => {
                        left_out(format!(
                            "'{cube}', entry {lsn} of shard {shard}: no such cube (catalog as of the write {})",
                            write.catalog_lsn
                        ));
                        continue;
                    }
                },
            };
            let Some(any) = to.or(copied) else { continue };
            let Ok(dims) = model.cube_dimensions(any) else { continue };
            let live: Vec<CellWrite> = cells
                .iter()
                .filter(|w| {
                    w.coords.len() == dims.len() && dims.iter().zip(&w.coords).all(|(d, id)| d.element(*id).is_some())
                })
                .cloned()
                .collect();
            if live.len() < cells.len() {
                left_out(format!(
                    "'{cube}', entry {lsn} of shard {shard}: {} of {} cells at elements that are not there",
                    cells.len() - live.len(),
                    cells.len()
                ));
            }
            if let Some(moved) = copied.filter(|_| !op.adds()) {
                // (Stored cells of the cube, read from it: not checked as a
                // writer's are, against rules the cube has by now.)
                let cells: Writes =
                    live.iter().map(|w| (w.coords.clone().into_boxed_slice(), w.value.clone())).collect();
                kept.push(Op::WriteCells { cube: moved.name().to_string(), cells: live.clone() });
                batches.push(((moved.clone(), cells), false));
            }
            if let Some(c) = to {
                // (Taken by the leader: see `validate_writes_as`.)
                let b = validate_writes_as(model, c.name(), &live, op.adds(), true)?;
                kept.push(op.with_cells(c.name().to_string(), live));
                batches.push((b, op.adds()));
            }
        }
        // Written again whole, the write is the same where nothing of it
        // was applied or it only sets cells; increments applied to other
        // cubes would be added twice.
        let refused = left.map(|cube| {
            if kept.is_empty() || !ops.iter().any(|op| op.adds()) {
                Error::invalid(format!("cube '{cube}' {MOVED}"))
            } else {
                Error::invalid(format!(
                    "cube '{cube}' left the shard while the write was applied: its cells were not written, those of the other cubes were"
                ))
            }
        });
        Ok((kept, batches, refused))
    }

    /// Whether a shard write may share a log entry with others (see
    /// [`Self::apply_shard_entries`]): cell writes only.
    pub fn batchable(ops: &[Op]) -> bool {
        !ops.is_empty() && ops.iter().all(|op| op.cell_writes().is_some())
    }

    /// Applies committed shard-group entry `lsn` holding several writes
    /// (each with its time, what it was validated against and its cell
    /// writes): one record of the shard's log for all of them, so the
    /// record's position stays the entry's. Each write is applied or
    /// rejected by itself, in order, identically on every node; the result
    /// has one outcome per write.
    pub fn apply_shard_entries(
        &self,
        shard: u32,
        lsn: u64,
        writes: &[(u64, &ShardWrite, &[Op], Option<&str>)],
    ) -> Result<Vec<Result<u64>>> {
        struct Applying<'a>(&'a Shards, u32);
        impl Drop for Applying<'_> {
            fn drop(&mut self) {
                self.0.applying.lock().remove(&self.1);
            }
        }
        {
            let mut applying = self.shards.applying.lock();
            let before = self.applied_lsn(Some(shard));
            applying.insert(shard, before);
        }
        let _applying = Applying(&self.shards, shard);
        if lsn <= self.applied_lsn(Some(shard)) {
            return Ok(writes.iter().map(|_| Ok(lsn)).collect());
        }
        let catalog = writes.iter().map(|(_, w, _, _)| w.catalog_lsn).max().unwrap_or(0);
        self.wait_catalog_to_apply(catalog)?;
        let _gate = crate::cancel::read(&self.gate, || "the database's model changes to end".into());
        let model = self.model();
        let mut outcomes = Vec::with_capacity(writes.len());
        let mut kept: Vec<Op> = Vec::new();
        let mut staged: Vec<(u64, Vec<((Arc<Cube>, Writes), bool)>)> = Vec::new();
        // Whose the operations kept are, as runs (see `LogRecord::users`).
        let mut users: Vec<(u32, Option<String>)> = Vec::new();
        for (timestamp_us, write, ops, user) in writes {
            // (Anything but cell writes has an entry of its own.)
            let result = if Self::batchable(ops) {
                Self::stage_shard_write(&model, shard, lsn, write, ops)
            } else {
                Err(Error::invalid("only cell writes share a log entry"))
            };
            match result {
                Ok((ops, batches, refused)) => {
                    match users.last_mut() {
                        Some((count, of)) if of.as_deref() == *user => *count += ops.len() as u32,
                        _ => users.push((ops.len() as u32, user.map(str::to_string))),
                    }
                    kept.extend(ops);
                    staged.push((*timestamp_us, batches));
                    outcomes.push(match refused {
                        Some(e) => Err(e),
                        None => Ok(lsn),
                    });
                }
                Err(e) => outcomes.push(Err(e)),
            }
        }
        let log = self.shards.log(shard)?;
        let mut cubes: Vec<Arc<Cube>> =
            staged.iter().flat_map(|(_, b)| b.iter().map(|((c, _), _)| c.clone())).collect();
        cubes.sort_by_key(|c| NameKey::new(c.name()));
        cubes.dedup_by(|a, b| Arc::ptr_eq(a, b));
        let _commit: Vec<_> = cubes
            .iter()
            .map(|c| crate::cancel::lock(&c.commit, || format!("the writers of cube '{}'", c.name())))
            .collect();
        let timestamp_us = writes.iter().map(|(t, _, _, _)| *t).max().unwrap_or(0);
        // (After the runs of users: of no user's.)
        let old = self.old_values(&model, &kept);
        kept.extend(old);
        // (One user's, as most are: the record says so once.)
        let user = match users.as_slice() {
            [(_, one)] => one.clone(),
            _ => None,
        };
        if users.len() <= 1 {
            users.clear();
        }
        log.append_record(&LogRecord {
            lsn,
            timestamp_us,
            ops: kept,
            catalog_lsn: self.wal.last_lsn(),
            user,
            users,
            depends: None,
        })?;
        let applying = crate::cube::Applying::begin();
        for (timestamp_us, batches) in staged {
            for ((cube, cells), add) in batches {
                cell_effect(cube, cells, add).apply(timestamp_us / 1000, &self.shards);
            }
        }
        drop(applying);
        Ok(outcomes)
    }

    /// Moves a cube to another shard while it stays readable: its cells are
    /// copied into a staging cube on that shard through the shard's own log
    /// (the cube is owned meanwhile, so writers wait), and one record of
    /// the catalog ([`Op::MoveCube`]) gives the cube the staging cube's
    /// shard and cells on every node. Until that record the cube is where
    /// it was, whole; from it, where it goes, whole: a move that stops
    /// anywhere has moved the cube or has not. The staging cube is removed
    /// after it; one left by a move that stopped (hidden by its name) is
    /// cleared by the next move of the cube.
    pub fn move_cube(&self, cube: &str, to: u32) -> Result<()> {
        let model = self.model();
        let c = model.cube(cube)?.clone();
        if c.attribute_dimension().is_some() || c.name().starts_with('}') {
            return Err(Error::invalid("control cubes are kept by every node and cannot move"));
        }
        if to >= self.shards.count {
            return Err(Error::invalid(format!("shard {to} does not exist ({} shards)", self.shards.count)));
        }
        let from = c.shard();
        if from == to {
            return Ok(());
        }
        let remote = self.remote.read().clone();
        let wait = Duration::from_secs(self.config.engine.lock_wait_seconds.max(1));
        let lease = Duration::from_secs(self.config.engine.lock_lease_seconds.max(1));
        let holder = (self.config.sharding.role.as_ref().map_or(0, |r| r.node) << 48)
            | (NEXT_TRANSACTION.fetch_add(1, Ordering::Relaxed) & ((1 << 48) - 1));
        // Own the cube where it is: nothing changes it while it is copied.
        let lock = |db: &Database| -> Result<()> {
            match &remote {
                Some(r) if !r.serves_reads(db.name(), from) => {
                    r.lock_cube(db.name(), from, cube, holder, wait, lease).map(|_| ())
                }
                Some(r) => {
                    r.settle_owners(db.name(), from)?;
                    c.acquire_owner(holder, wait, Some(lease))
                }
                None => c.acquire_owner(holder, wait, Some(lease)),
            }
        };
        // Kept from then on: this fails once the cube is not the move's any
        // more (see `Remote::renew_cube`).
        // (`false`: the leader of the shard has the cube on another shard.)
        let renew = |db: &Database| -> Result<bool> {
            match &remote {
                Some(r) if !r.serves_reads(db.name(), from) => r.renew_cube(db.name(), from, cube, holder, lease),
                _ => match db.model().cube(cube) {
                    Ok(now) if now.shard() != from => Ok(false),
                    _ => db.renew_cube(&c, holder, lease).map(|()| true),
                },
            }
        };
        lock(self)?;
        let unlock = || match &remote {
            Some(r) if !r.serves_reads(self.name(), from) => {
                let _ = r.unlock_cube(self.name(), from, cube, holder);
            }
            _ => c.release_owner(holder),
        };
        let unsure = std::cell::Cell::new(false);
        let result = self.move_cube_owned(&c, to, &lock, &renew, &remote, &unsure);
        // A completed move replaced the cube everywhere: the owned object is
        // out of the catalog, and the writers waiting on it find the cube
        // moved and go to its new shard. A move that failed gives it back,
        // unless it is not known whether its switch was made: then the cube
        // stays held until the hold lapses (see `move_cube_held`).
        if result.is_ok() || !unsure.get() {
            if result.is_err() {
                unlock();
            }
            c.release_owner(holder);
        }
        result
    }

    fn move_cube_owned(
        &self,
        c: &Arc<Cube>,
        to: u32,
        lock: &MoveStep<'_, ()>,
        renew: &MoveStep<'_, bool>,
        remote: &Option<Arc<dyn Remote>>,
        unsure: &std::cell::Cell<bool>,
    ) -> Result<()> {
        let cube = c.name().to_string();
        let staged = format!("{MOVING_PREFIX}{cube}");
        if self.model().cube(&staged).is_ok() {
            // Left over from a move that did not complete: start afresh.
            self.execute(vec![Op::DeleteCube { name: staged.clone() }])?;
        }
        let made = self.execute(vec![
            Op::CreateCube { name: staged.clone(), dimensions: c.dimensions().to_vec() },
            Op::AssignShard { cube: staged.clone(), shard: to },
        ]);
        // A move that fails takes its staging cube away again (a copy of
        // every cell, which stayed until the cube was moved again), unless
        // it is not known whether its switch was made. The answer of the
        // creation may have been lost with the cube made all the same:
        // looked for then too.
        let result = made.and_then(|_| self.move_cube_copied(c, lock, renew, remote, &staged, unsure));
        if result.is_err() && !unsure.get() {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while self.model().cube(&staged).is_ok() {
                if self.execute(vec![Op::DeleteCube { name: staged.clone() }]).is_ok() {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    tracing::warn!(cube, staged, "a move failed; its staging cube stays until the cube is moved again");
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        result
    }

    /// The rest of `move_cube_owned`, once its staging cube is made: the
    /// move itself, with the cube kept for it meanwhile.
    ///
    /// The cube is owned for a lease at a time (its owner may be on another
    /// node, and gone). It is taken again here, before the first cell is
    /// read: what was written to it if the lease lapsed while the staging
    /// cube was made is copied with the rest. From here a thread of its own
    /// keeps it, a third of a lease apart, for as long as the move takes,
    /// whatever holds the move up; and the move stops, with nothing moved,
    /// once the cube is not kept: its hold lapsed all the same, or the shard
    /// has another leader, which knows no owner and lets writers in. (The
    /// hold was renewed every 30 seconds, of a lease of 15, by taking the
    /// cube again, which succeeds without a word after a lapse: a move held
    /// up for longer than the lease copied the cube and switched it over
    /// with writers writing to it, and their writes were gone with the
    /// cube's old shard.)
    fn move_cube_copied(
        &self,
        c: &Arc<Cube>,
        lock: &MoveStep<'_, ()>,
        renew: &MoveStep<'_, bool>,
        remote: &Option<Arc<dyn Remote>>,
        staged: &str,
        unsure: &std::cell::Cell<bool>,
    ) -> Result<()> {
        let lease = Duration::from_secs(self.config.engine.lock_lease_seconds.max(1));
        lock(self)?;
        let hold = MoveHold {
            lease,
            renewed: Mutex::new(std::time::Instant::now()),
            lost: Mutex::new(None),
            done: AtomicBool::new(false),
            left: AtomicBool::new(false),
        };
        std::thread::scope(|s| {
            s.spawn(|| {
                let pause = (lease / 3).max(Duration::from_millis(20));
                loop {
                    let next = std::time::Instant::now() + pause;
                    while std::time::Instant::now() < next {
                        if hold.done.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::sleep(pause.min(Duration::from_millis(20)));
                    }
                    let at = std::time::Instant::now();
                    match renew(self) {
                        Ok(true) => *hold.renewed.lock() = at,
                        // (The shard's leader has the move: nothing to keep.)
                        Ok(false) => {
                            hold.left.store(true, Ordering::Release);
                            return;
                        }
                        // (No answer: asked again, while the lease lasts.)
                        Err(Error::Cluster { .. }) => {}
                        Err(e) => {
                            *hold.lost.lock() = Some(e.to_string());
                            return;
                        }
                    }
                }
            });
            let result = self.move_cube_held(c, renew, remote, staged, unsure, &hold);
            hold.done.store(true, Ordering::Release);
            result
        })
    }

    /// The move, under its hold on the cube (see `move_cube_copied`;
    /// `unsure`: the switch was asked for and it is not known whether it
    /// was made).
    fn move_cube_held(
        &self,
        c: &Arc<Cube>,
        renew: &MoveStep<'_, bool>,
        remote: &Option<Arc<dyn Remote>>,
        staged: &str,
        unsure: &std::cell::Cell<bool>,
        hold: &MoveHold,
    ) -> Result<()> {
        let (cube, from, staged) = (c.name().to_string(), c.shard(), staged.to_string());
        // The cells, page by page, through the target shard's log (`pages`:
        // its position after the last of them).
        let (mut start, mut pages) = (0usize, 0u64);
        loop {
            let page = match remote {
                Some(r) if !r.serves_reads(self.name(), from) => {
                    r.cube_cells(self.name(), from, &cube, start, MOVE_PAGE)?
                }
                _ => c.stored_cells_page(start, MOVE_PAGE)?,
            };
            if page.is_empty() {
                break;
            }
            start += page.len();
            pages = self.execute(vec![Op::WriteCells { cube: staged.clone(), cells: page }])?;
            hold.kept(&cube)?;
        }
        hold.kept(&cube)?;
        // The switch: one record of the catalog, which every node applies
        // (see `Op::MoveCube`). Refused, nothing is moved. Not answered, it
        // is asked for again (it changes nothing where it is made already)
        // until it is known to be made; and a move that has to give up
        // without knowing leaves its staging cube, which the switch needs if
        // it is made yet, and its hold on the cube.
        let switch = || self.execute(vec![Op::MoveCube { cube: cube.clone(), staged: staged.clone(), pages }]);
        let began = std::time::Instant::now();
        loop {
            match switch() {
                Ok(_) => break,
                Err(e @ (Error::Cluster { .. } | Error::Remote(_))) => {
                    unsure.set(true);
                    if began.elapsed() >= MOVE_SWITCH_FOR {
                        tracing::error!(
                            cube,
                            staged,
                            error = %e,
                            "a cube's move to another shard is not known to be made or not: its staging cube stays, and the cube is held on its old shard until the hold lapses. Move the cube again once the catalog takes changes"
                        );
                        return Err(e);
                    }
                    tracing::warn!(cube, error = %e, "a cube's switch to its new shard is not confirmed; asked for again");
                    std::thread::sleep(Duration::from_millis(500));
                }
                Err(e) => return Err(e),
            }
        }
        unsure.set(false);
        // (Not to be undone from here: said, for the cube to be checked.)
        if let Err(e) = hold.kept(&cube) {
            tracing::error!(
                cube,
                error = %e,
                "a cube was switched to its new shard after the move's hold on it was lost: cells written to it in the last seconds may be missing"
            );
        }
        // The cube is kept until the leader of its old shard has the switch
        // too: until then it would take writes for the cube there. (It was
        // let go of once this node had the switch.)
        // (Asked here, not left to the thread that keeps the cube: that one
        // asks every third of a lease.)
        let deadline = std::time::Instant::now() + MOVE_SEEN_FOR;
        while remote.is_some() && !hold.left.load(Ordering::Acquire) {
            match renew(self) {
                Ok(true) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                Ok(true) => {
                    tracing::warn!(cube, "cube moved; the leader of its old shard was not seen to have the move");
                    break;
                }
                // (It has the move; or the cube is not kept there any more,
                // and nothing more can be done for it.)
                Ok(false) | Err(_) => break,
            }
        }
        hold.done.store(true, Ordering::Release);
        // The staging cube goes: every node that has the switch has the
        // cells, and one that has not applies the switch before this.
        if let Err(e) = self.execute(vec![Op::DeleteCube { name: staged.clone() }]) {
            tracing::warn!(cube, staged, error = %e, "cube moved; its staging cube stays until the cube is moved again");
        }
        Ok(())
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

    pub fn rebalance_plan(&self) -> Vec<CubeMove> {
        let model = self.model();
        let shards = self.shards.count as usize;
        if shards < 2 {
            return Vec::new();
        }
        let cubes: Vec<&Arc<Cube>> = model
            .cubes()
            .filter(|c| {
                c.attribute_dimension().is_none() && !c.name().starts_with('}') && !c.name().starts_with(MOVING_PREFIX)
            })
            .collect();
        let n = cubes.len();
        let index: HashMap<NameKey, usize> =
            cubes.iter().enumerate().map(|(i, c)| (NameKey::new(c.name()), i)).collect();
        // Cells as the shard leaders count them (this node holds only its
        // own shards).
        let remote = self.remote.read().clone();
        let weight: Vec<f64> = cubes
            .iter()
            .map(|c| {
                let local = remote.as_ref().is_none_or(|r| r.serves_reads(self.name(), c.shard()));
                let count = if local {
                    let (n, t) = c.stored_cells();
                    (n + t) as u64
                } else {
                    remote.as_ref().and_then(|r| r.cube_cell_count(self.name(), c.shard(), c.name()).ok()).unwrap_or(0)
                };
                count as f64 + 1.0
            })
            .collect();
        let current: Vec<usize> = cubes.iter().map(|c| c.shard() as usize).collect();
        // Rule references between cubes, as symmetric edge weights.
        let mut edges: Vec<HashMap<usize, f64>> = vec![HashMap::new(); n];
        for (i, c) in cubes.iter().enumerate() {
            for dep in crate::rules::direct_dependencies(&model, c).unwrap_or_default() {
                if let Some(&j) = index.get(&NameKey::new(&dep)) {
                    if j != i {
                        *edges[i].entry(j).or_default() += 1.0;
                        *edges[j].entry(i).or_default() += 1.0;
                    }
                }
            }
        }
        // Observed traffic: cells read across nodes between two cubes make
        // their edge heavier (by the order of magnitude), and make an edge
        // where the rules name the cube only at run time.
        for i in 0..n {
            for j in i + 1..n {
                let seen =
                    crate::rules::cross_reads(cubes[i], cubes[j]) + crate::rules::cross_reads(cubes[j], cubes[i]);
                if seen > 0 {
                    let extra = (1.0 + seen as f64).log10();
                    *edges[i].entry(j).or_default() += extra;
                    *edges[j].entry(i).or_default() += extra;
                }
            }
        }
        let total: f64 = weight.iter().sum();
        let target = total / shards as f64;
        let cap = target * 1.25;
        // Connected components, heaviest first.
        let mut comp = vec![usize::MAX; n];
        let mut components: Vec<Vec<usize>> = Vec::new();
        for start in 0..n {
            if comp[start] != usize::MAX {
                continue;
            }
            let id = components.len();
            let mut stack = vec![start];
            let mut members = Vec::new();
            comp[start] = id;
            while let Some(i) = stack.pop() {
                members.push(i);
                for &j in edges[i].keys() {
                    if comp[j] == usize::MAX {
                        comp[j] = id;
                        stack.push(j);
                    }
                }
            }
            members.sort_by(|a, b| {
                weight[*b].partial_cmp(&weight[*a]).unwrap_or(std::cmp::Ordering::Equal).then(a.cmp(b))
            });
            components.push(members);
        }
        components.sort_by(|a, b| {
            let (wa, wb): (f64, f64) = (a.iter().map(|i| weight[*i]).sum(), b.iter().map(|i| weight[*i]).sum());
            wb.partial_cmp(&wa).unwrap_or(std::cmp::Ordering::Equal).then(a[0].cmp(&b[0]))
        });
        let mut load = vec![0.0f64; shards];
        let mut placed = vec![usize::MAX; n];
        let cut_cost = |i: usize, s: usize, placed: &[usize]| -> f64 {
            edges[i]
                .iter()
                .filter(|(j, _)| placed[**j] != usize::MAX && placed[**j] != s)
                .map(|(_, w)| w * target * 0.1)
                .sum()
        };
        for members in &components {
            let w: f64 = members.iter().map(|i| weight[*i]).sum();
            if w <= cap {
                // Whole, on the shard that holds most of it already among
                // those it fits on; else the least loaded.
                let resident = |s: usize| members.iter().filter(|i| current[**i] == s).map(|i| weight[*i]).sum::<f64>();
                let fits: Vec<usize> = (0..shards).filter(|s| load[*s] + w <= cap).collect();
                let s = fits
                    .iter()
                    .copied()
                    .max_by(|a, b| resident(*a).total_cmp(&resident(*b)).then(load[*b].total_cmp(&load[*a])))
                    .unwrap_or_else(|| (0..shards).min_by(|a, b| load[*a].total_cmp(&load[*b])).unwrap_or(0));
                for &i in members {
                    placed[i] = s;
                }
                load[s] += w;
            } else {
                // Too big for one shard: cube by cube, each where it costs
                // least in load and cut edges (its current shard preferred).
                for &i in members {
                    let cost = |s: usize| {
                        (load[s] + weight[i]) / target
                            + cut_cost(i, s, &placed) / target
                            + if current[i] == s { 0.0 } else { 0.01 }
                    };
                    let s = (0..shards).min_by(|a, b| cost(*a).partial_cmp(&cost(*b)).unwrap()).unwrap();
                    placed[i] = s;
                    load[s] += weight[i];
                }
            }
        }
        // Refinement: single moves that lower imbalance plus cut.
        let objective = |placed: &[usize], load: &[f64]| -> f64 {
            let imbalance: f64 = load.iter().map(|l| (l - target).powi(2)).sum::<f64>() / target.max(1.0).powi(2);
            let cut: f64 = (0..n).map(|i| cut_cost(i, placed[i], placed)).sum::<f64>() / target.max(1.0);
            imbalance + cut
        };
        for _ in 0..8 {
            let mut improved = false;
            for i in 0..n {
                let from = placed[i];
                let before = objective(&placed, &load);
                let mut best: Option<(usize, f64)> = None;
                for s in 0..shards {
                    if s == from || load[s] + weight[i] > cap {
                        continue;
                    }
                    placed[i] = s;
                    load[from] -= weight[i];
                    load[s] += weight[i];
                    let after = objective(&placed, &load);
                    placed[i] = from;
                    load[from] += weight[i];
                    load[s] -= weight[i];
                    if after < before - 1e-9 && best.is_none_or(|(_, b)| after < b) {
                        best = Some((s, after));
                    }
                }
                if let Some((s, _)) = best {
                    load[from] -= weight[i];
                    load[s] += weight[i];
                    placed[i] = s;
                    improved = true;
                }
            }
            if !improved {
                break;
            }
        }
        (0..n)
            .filter(|i| placed[*i] != current[*i])
            .map(|i| CubeMove {
                cube: cubes[i].name().to_string(),
                from: current[i] as u32,
                to: placed[i] as u32,
                cells: weight[i] as u64 - 1,
            })
            .collect()
    }

    /// Plans and, when `apply`, carries out a rebalancing (each move as
    /// [`Self::move_cube`]). Returns the plan.
    pub fn rebalance(&self, apply: bool) -> Result<Vec<CubeMove>> {
        let plan = self.rebalance_plan();
        if apply {
            for m in &plan {
                self.move_cube(&m.cube, m.to)?;
            }
        }
        Ok(plan)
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
                        let (r, name) = (&r, db.name());
                        s.spawn(move || {
                            let _ = r.lock_cube(name, *shard, cube, *tx, Duration::ZERO, lease);
                        });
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
mod broken_tests {
    use super::*;

    /// A shard's entry waits for this node's catalog for as long as it
    /// takes, and is applied once the catalog is there; only the database
    /// shutting down ends the wait. (A wait that gave up was a storage
    /// error, which stopped the shard's group on the node for good:
    /// robustness D1.)
    #[test]
    fn a_shard_entry_waits_for_the_catalog_for_as_long_as_it_takes() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("W", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        let ahead = db.wal.last_lsn() + 1;
        std::thread::scope(|s| {
            let waiting = s.spawn(|| db.wait_catalog_to_apply(ahead));
            // (Many times what it waits between looks.)
            std::thread::sleep(Duration::from_millis(500));
            assert!(!waiting.is_finished(), "the wait gave up");
            db.execute(vec![Op::CreateDimension { name: "Late".into() }]).unwrap();
            waiting.join().unwrap().unwrap();
            let never = s.spawn(|| db.wait_catalog_to_apply(ahead + 100));
            std::thread::sleep(Duration::from_millis(200));
            assert!(!never.is_finished());
            db.shutdown.store(true, Ordering::Release);
            assert!(never.join().unwrap().is_err());
        });
    }

    /// A transaction that began before the newest decision let go is not
    /// aborted for want of a decision: its decision may have been let go.
    #[test]
    fn no_abort_for_a_transaction_older_than_the_decisions_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("B", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        let hour: u128 = 3_600_000_000_000;
        let id = |began: u128, n: usize| format!("B-{began:x}-{n}");
        let abort = |txid: String| db.execute(vec![Op::DecideTx { txid, commit: false, shards: Vec::new() }]);
        // While fewer decisions were made than are kept, none was let go.
        abort(id(100 * hour, 0)).unwrap();
        let decided: Vec<Op> = (1..=twophase::KEEP_DECISIONS)
            .map(|n| Op::DecideTx { txid: id(100 * hour + n as u128, n), commit: true, shards: Vec::new() })
            .collect();
        db.execute(decided).unwrap();
        assert_eq!(db.model().decisions.len(), twophase::KEEP_DECISIONS);
        // Began long before the newest let go, and soon after it: not known.
        for began in [50 * hour, 100 * hour + hour / 2] {
            let e = abort(id(began, 7)).unwrap_err().to_string();
            assert!(e.contains("whether it was committed is not known"), "{e}");
        }
        // Began well after it: a decision on it would be among those kept.
        abort(id(102 * hour, 8)).unwrap();
        assert_eq!(db.transaction_decision(&id(102 * hour, 8)), Some(false));
        // One that is kept stands, and is said as before.
        let kept = id(100 * hour + 5, 5);
        assert!(abort(kept).unwrap_err().to_string().contains("already committed"));
    }

    /// A decision is kept, however many others are made after it, until
    /// every shard it names has acknowledged it; then it is let go as the
    /// oldest, and the others in their order. (Let go after 100,000 others
    /// whatever a shard still held: robustness X4.)
    #[test]
    fn a_decision_is_kept_until_its_shards_acknowledged_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("B", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        let hour: u128 = 3_600_000_000_000;
        let id = |began: u128, n: usize| format!("B-{began:x}-{n}");
        let awaited = id(hour, 0);
        db.execute(vec![Op::DecideTx { txid: awaited.clone(), commit: true, shards: vec![2, 0] }]).unwrap();
        let decided: Vec<Op> = (1..=twophase::KEEP_DECISIONS + 1)
            .map(|n| Op::DecideTx { txid: id(hour + n as u128, n), commit: true, shards: Vec::new() })
            .collect();
        db.execute(decided).unwrap();
        // The oldest not awaited went; the awaited one stays.
        assert_eq!(db.transaction_decision(&awaited), Some(true));
        assert_eq!(db.transaction_decision(&id(hour + 1, 1)), None);
        assert_eq!(db.transaction_decision(&id(hour + 2, 2)), Some(true));
        assert_eq!((db.model().decisions.len(), db.decisions_awaiting()), (twophase::KEEP_DECISIONS + 1, 1));
        // Acknowledged by one of its shards (and by one it does not name).
        let ack = |acks: Vec<(String, u32)>| db.execute(vec![Op::AckTx { acks }]).unwrap();
        ack(vec![(awaited.clone(), 2), (awaited.clone(), 7), (id(hour + 2, 2), 0)]);
        assert_eq!(db.transaction_decision(&awaited), Some(true));
        // By the other: let go.
        ack(vec![(awaited.clone(), 0)]);
        assert_eq!(db.transaction_decision(&awaited), None);
        assert_eq!((db.model().decisions.len(), db.decisions_awaiting()), (twophase::KEEP_DECISIONS, 0));
        assert_eq!(db.transaction_decision(&id(hour + 2, 2)), Some(true));
        // Kept through a restart: what is awaited, and what was let go.
        db.execute(vec![Op::DecideTx { txid: id(2 * hour, 9), commit: true, shards: vec![1] }]).unwrap();
        db.checkpoint().unwrap();
        let dropped = db.model().decisions_dropped;
        drop(db);
        let mut c = DatabaseConfig::in_dir("B", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        assert_eq!(db.decisions_awaiting(), 1);
        assert_eq!(db.model().decisions_dropped, dropped);
        assert!(dropped > 0);
    }

    /// The acknowledgements a node owes for the shards it leads: of the
    /// decisions awaiting a shard led here whose copy no longer holds the
    /// transaction prepared.
    #[test]
    fn acknowledgements_are_owed_for_shards_led_that_hold_nothing_prepared() {
        let mut model = Model::default();
        twophase::decide(&mut model, "T-1-0", true, &[0, 1, 2]);
        twophase::decide(&mut model, "T-2-0", false, &[1]);
        Arc::make_mut(&mut model.prepared)
            .insert(("T-1-0".into(), 1), checkpoint::PreparedTx { shard: 1, writes: Vec::new(), since_ms: 0 });
        let due = twophase::acks_due(&model, |s| s != 2);
        assert_eq!(due, vec![("T-1-0".to_string(), 0), ("T-2-0".to_string(), 1)]);
    }

    /// A transaction of cell writes commits as one when the model has
    /// changed since it began only in what its cells do not depend on, and
    /// is staged again when a dimension of its cube has changed.
    #[test]
    fn cell_writes_stand_through_changes_elsewhere() {
        use crate::ops::CellWrite;
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("B", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        let element = |dimension: &str, name: &str| Op::AddElement {
            dimension: dimension.into(),
            hierarchy: String::new(),
            name: name.into(),
            element_type: crate::dimension::ElementType::Numeric,
        };
        db.execute(vec![
            Op::CreateDimension { name: "Item".into() },
            element("Item", "Nails"),
            element("Item", "Screws"),
            Op::CreateDimension { name: "Figure".into() },
            element("Figure", "Units"),
            Op::CreateCube { name: "Stock".into(), dimensions: vec!["Item".into(), "Figure".into()] },
            Op::CreateDimension { name: "Elsewhere".into() },
        ])
        .unwrap();
        let write = |item: u32, units: f64| Op::WriteCells {
            cube: "Stock".into(),
            cells: vec![CellWrite { coords: vec![item, 0], value: CellValue::Number(units) }],
        };
        let units = |item: &str| db.read_cell("Stock", &[item.into(), "Units".into()]).unwrap().as_number().unwrap();
        // (Counted over every database of the process: tests beside this
        // one may add to it, so each step looks for its own change only.)
        let restaged = || transaction::RESTAGED.load(Ordering::Relaxed);

        // A dimension of no cube of the transaction changes meanwhile.
        let mut t = db.begin();
        t.execute(vec![write(0, 12.0)]).unwrap();
        db.execute(vec![element("Elsewhere", "Far")]).unwrap();
        let generation = db.model().generation;
        t.commit().unwrap();
        assert_eq!(units("Nails"), 12.0);
        // (As cell writes: the model is the one the other change left.)
        assert_eq!(db.model().generation, generation);

        // A dimension of its cube changes meanwhile: staged again.
        let before = restaged();
        let mut t = db.begin();
        t.execute(vec![write(1, 7.0)]).unwrap();
        t.execute(vec![Op::IncrementCells {
            cube: "Stock".into(),
            cells: vec![CellWrite { coords: vec![1, 0], value: CellValue::Number(0.5) }],
        }])
        .unwrap();
        db.execute(vec![element("Item", "Bolts")]).unwrap();
        t.commit().unwrap();
        assert!(restaged() > before);
        // (The write, then the increment.)
        assert_eq!((units("Nails"), units("Screws"), units("Bolts")), (12.0, 7.5, 0.0));

        // Increments alone (summed in an overlay of their own, taken out of
        // it before the gate): staged again, they are kept.
        let before = restaged();
        let mut t = db.begin();
        t.execute(vec![Op::IncrementCells {
            cube: "Stock".into(),
            cells: vec![CellWrite { coords: vec![1, 0], value: CellValue::Number(0.25) }],
        }])
        .unwrap();
        db.execute(vec![element("Item", "Washers")]).unwrap();
        t.commit().unwrap();
        assert!(restaged() > before);
        assert_eq!(units("Screws"), 7.75);

        // The cube is locked meanwhile: the write is refused, as it is
        // when it is staged again.
        let mut t = db.begin();
        t.execute(vec![write(0, 99.0)]).unwrap();
        db.execute(vec![Op::SetLock {
            target: crate::ops::LockTarget::Cube("Stock".into()),
            owner: Some("rowan".into()),
        }])
        .unwrap();
        assert!(t.commit().is_err());
        assert_eq!(units("Nails"), 12.0);
    }

    /// A transaction of a million cells (1,048,576) puts them in a file of
    /// their own, not in its log record, with the threshold as it is out of
    /// the box: a record is encoded whole, copied among the records to
    /// write and read back whole (two million cells in one were replayed
    /// holding 381 MB at most, 62 MB from a file). Read back from the file
    /// after a restart. The file is written and synced before the commit
    /// takes the database's gate (alone, for a view made beside the cells)
    /// and the cube's commit lock.
    #[test]
    fn a_million_cells_are_logged_in_a_file_of_their_own() {
        use crate::ops::CellWrite;
        assert_eq!(SPILL_CELLS.load(Ordering::Relaxed), DEFAULT_SPILL_CELLS, "no test of this binary lowers it");
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("B", dir.path());
        c.storage.sync_mode = SyncMode::Always;
        let db = Database::open(c.clone()).unwrap();
        let mut ops = Vec::new();
        for (name, count) in [("R", 2048), ("C", 512)] {
            ops.push(Op::CreateDimension { name: name.into() });
            for i in 0..count {
                ops.push(Op::AddElement {
                    dimension: name.into(),
                    hierarchy: String::new(),
                    name: format!("{name}{i}"),
                    element_type: crate::dimension::ElementType::Numeric,
                });
            }
        }
        ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
        db.execute(ops).unwrap();
        let mut t = db.begin();
        for r in 0..2048u32 {
            let cells = (0..512u32).map(|c| CellWrite { coords: vec![r, c], value: CellValue::Number(1.0) }).collect();
            t.execute(vec![Op::WriteCells { cube: "Grid".into(), cells }]).unwrap();
        }
        t.execute(vec![Op::CreateView {
            cube: "Grid".into(),
            view: crate::view::View {
                name: "Beside".into(),
                kind: crate::view::ViewKind::Native(crate::view::NativeView {
                    columns: Vec::new(),
                    rows: Vec::new(),
                    titles: Vec::new(),
                    suppress_empty_columns: false,
                    suppress_empty_rows: false,
                    format_string: String::new(),
                    extract: crate::view::ViewExtract::default(),
                }),
            },
        }])
        .unwrap();
        let free = std::rc::Rc::new(std::cell::Cell::new(None));
        let seen = free.clone();
        transaction::SPILLED.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |db: &Database| {
                let gate = db.gate.try_write().is_some();
                let commit = db.model().cube("Grid").unwrap().commit.try_lock().is_some();
                seen.set(Some((gate, commit)));
            }))
        });
        t.commit().unwrap();
        assert_eq!(
            free.get(),
            Some((true, true)),
            "the gate and the cube's commit lock free while the file is written"
        );
        let spills = || {
            fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == SPILL_EXTENSION))
                .count()
        };
        assert_eq!(spills(), 1);
        let logged: u64 =
            crate::wal::list_segments(dir.path()).unwrap().iter().map(|(_, p)| fs::metadata(p).unwrap().len()).sum();
        assert!(logged < 1 << 20, "{logged} bytes in the log");
        drop(db);
        let db = Database::open(c).unwrap();
        assert_eq!(db.model().cube("Grid").unwrap().stored_cells().0, 1 << 20);
        let model = db.model();
        assert!(model.view(model.cube("Grid").unwrap(), "Beside").is_ok());
    }

    /// A cell read alone through the database where it is held (an MDX
    /// query's, a spreading's, a routed rule's) makes no block of places
    /// for it, and reads what a read of many reads.
    #[test]
    fn single_cells_read_here_make_no_places() {
        use crate::mdx::CellSource;
        use crate::spread::SpreadSource;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(DatabaseConfig::in_dir("B", dir.path())).unwrap();
        let element = |name: &str, kind| Op::AddElement {
            dimension: "Item".into(),
            hierarchy: String::new(),
            name: name.into(),
            element_type: kind,
        };
        db.execute(vec![
            Op::CreateDimension { name: "Item".into() },
            element("All", crate::dimension::ElementType::Consolidated),
            element("Nails", crate::dimension::ElementType::Numeric),
            element("Screws", crate::dimension::ElementType::Numeric),
            Op::AddEdge {
                dimension: "Item".into(),
                hierarchy: String::new(),
                parent: "All".into(),
                child: "Nails".into(),
                weight: 1.0,
            },
            Op::AddEdge {
                dimension: "Item".into(),
                hierarchy: String::new(),
                parent: "All".into(),
                child: "Screws".into(),
                weight: 1.0,
            },
            Op::CreateDimension { name: "Figure".into() },
            Op::AddElement {
                dimension: "Figure".into(),
                hierarchy: String::new(),
                name: "Units".into(),
                element_type: crate::dimension::ElementType::Numeric,
            },
            Op::CreateCube { name: "Stock".into(), dimensions: vec!["Item".into(), "Figure".into()] },
        ])
        .unwrap();
        db.write_cell("Stock", &["Nails".into(), "Units".into()], 3.0).unwrap();
        db.write_cell("Stock", &["Screws".into(), "Units".into()], 4.5).unwrap();
        let model = db.model();
        let cube = model.cube("Stock").unwrap();
        let made = || crate::places::ONES_MADE.with(|n| n.get());
        let before = made();
        let source = DatabaseSource { db: &db, model: &model };
        for (id, want) in [(0, 7.5), (1, 3.0), (2, 4.5)] {
            assert_eq!(CellSource::read_cell(&*db, &model, cube, &[id, 0]).unwrap(), CellValue::Number(want));
            assert_eq!(crate::rules::CellRouter::read(&*db, &model, cube, &[id, 0]).unwrap(), CellValue::Number(want));
            assert_eq!(source.value(cube, &[id, 0]).unwrap(), want);
            assert_eq!(model.read_many(cube, &[&[id, 0]]).unwrap(), vec![CellValue::Number(want)]);
        }
        assert_eq!(made(), before, "no places made");
        assert!(CellSource::read_cell(&*db, &model, cube, &[9, 0]).is_err(), "an element it does not have");
    }

    /// With `Engine.LogOldValues`, what the cells a transaction holds in
    /// its overlays held is read once a cell as the record is encoded (it
    /// was read at each of the three or four passes the encoding makes over
    /// the cells, a lookup under the cube's lock each), numbers and texts.
    #[test]
    fn old_values_of_overlays_are_read_once_a_cell() {
        use crate::ops::CellWrite;
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("B", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        c.engine.log_old_values = true;
        let db = Database::open(c).unwrap();
        let mut ops = Vec::new();
        for (name, count, kind) in [
            ("R", 30, crate::dimension::ElementType::Numeric),
            ("C", 10, crate::dimension::ElementType::Numeric),
            ("C", 1, crate::dimension::ElementType::String),
        ] {
            if count > 1 {
                ops.push(Op::CreateDimension { name: name.into() });
            }
            for i in 0..count {
                ops.push(Op::AddElement {
                    dimension: name.into(),
                    hierarchy: String::new(),
                    name: format!("{name}{i}{}", if count == 1 { "s" } else { "" }),
                    element_type: kind,
                });
            }
        }
        ops.push(Op::CreateCube { name: "Grid".into(), dimensions: vec!["R".into(), "C".into()] });
        db.execute(ops).unwrap();
        db.write_cell("Grid", &["R2".into(), "C3".into()], 7.0).unwrap();
        db.write_cell("Grid", &["R4".into(), "C0s".into()], CellValue::String("before".into())).unwrap();
        assert_eq!(db.read_cell("Grid", &["R4".into(), "C0s".into()]).unwrap(), CellValue::String("before".into()));
        let mut t = db.begin();
        for r in 0..30u32 {
            let mut cells: Vec<CellWrite> =
                (0..10u32).map(|c| CellWrite { coords: vec![r, c], value: CellValue::Number(1.0) }).collect();
            cells.push(CellWrite { coords: vec![r, 10], value: CellValue::String(format!("row {r}")) });
            t.execute(vec![Op::WriteCells { cube: "Grid".into(), cells }]).unwrap();
        }
        let before = crate::cube::STORED_NOW_READS.with(|n| n.get());
        let lsn = t.commit().unwrap();
        let reads = crate::cube::STORED_NOW_READS.with(|n| n.get()) - before;
        assert_eq!(reads, 330, "a read a cell");
        let mut olds = std::collections::HashMap::new();
        db.logged_changes(|c| {
            // (The transaction's record alone, in the catalog's log.)
            if c.shard.is_none() && c.lsn == lsn {
                olds.insert(c.tuple.join("|"), c.old_value);
            }
            true
        })
        .unwrap();
        assert_eq!(olds.len(), 330);
        assert_eq!(olds["R2|C3"], Some(CellValue::Number(7.0)));
        assert_eq!(olds["R5|C3"], Some(CellValue::Number(0.0)));
        assert_eq!(olds["R4|C0s"], Some(CellValue::String("before".into())));
        assert_eq!(olds["R5|C0s"], Some(CellValue::String(String::new())));
    }

    /// A view and a subset made in a transaction of cell writes (as a
    /// process makes the view it then zeroes out) leave the cells held as
    /// the cells written: no operation and no effect kept per cell, the
    /// commit not staged again; the model with the view and the subset is
    /// published with the cells, in one record that a restart replays.
    /// Made while another writer changed a dimension of no cube of the
    /// transaction, they are staged again on the model as it is.
    #[test]
    fn views_made_beside_cell_writes_keep_the_cells_held_once() {
        use crate::ops::CellWrite;
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("B", dir.path());
        c.storage.sync_mode = SyncMode::Always;
        let db = Database::open(c.clone()).unwrap();
        let element = |dimension: &str, name: &str| Op::AddElement {
            dimension: dimension.into(),
            hierarchy: String::new(),
            name: name.into(),
            element_type: crate::dimension::ElementType::Numeric,
        };
        db.execute(vec![
            Op::CreateDimension { name: "Item".into() },
            element("Item", "Nails"),
            element("Item", "Screws"),
            Op::CreateDimension { name: "Figure".into() },
            element("Figure", "Units"),
            Op::CreateCube { name: "Stock".into(), dimensions: vec!["Item".into(), "Figure".into()] },
            Op::CreateDimension { name: "Elsewhere".into() },
        ])
        .unwrap();
        let view = |name: &str| crate::view::View {
            name: name.into(),
            kind: crate::view::ViewKind::Native(crate::view::NativeView {
                columns: Vec::new(),
                rows: Vec::new(),
                titles: Vec::new(),
                suppress_empty_columns: false,
                suppress_empty_rows: false,
                format_string: String::new(),
                extract: crate::view::ViewExtract::default(),
            }),
        };
        let write = |item: u32, units: f64| Op::WriteCells {
            cube: "Stock".into(),
            cells: vec![CellWrite { coords: vec![item, 0], value: CellValue::Number(units) }],
        };
        for meanwhile in [false, true] {
            let name = if meanwhile { "later" } else { "first" };
            let generation = db.model().generation;
            let mut t = db.begin();
            t.execute(vec![write(0, 3.0)]).unwrap();
            // (A subset changes its dimension: with another change meanwhile,
            // the cells are staged again. A view alone is staged again.)
            let mut made = vec![Op::CreateView { cube: "Stock".into(), view: view(name) }];
            if !meanwhile {
                made.push(Op::CreateSubset {
                    dimension: "Item".into(),
                    hierarchy: String::new(),
                    name: name.into(),
                    expression: None,
                    elements: vec!["Nails".into()],
                });
            }
            t.execute(made).unwrap();
            t.execute(vec![write(1, 4.0)]).unwrap();
            // Held as the cells written, once.
            assert!(!t.keep_effects && t.effects.is_empty());
            assert!(t.ops.iter().all(|o| o.cell_writes().is_none()), "{:?}", t.ops);
            assert!(t.model().views.get(&NameKey::new("Stock")).is_some_and(|v| v.contains_key(&NameKey::new(name))));
            if meanwhile {
                db.execute(vec![element("Elsewhere", "Far")]).unwrap();
            }
            t.commit().unwrap();
            let model = db.model();
            assert_eq!(model.generation, generation + 1 + u64::from(meanwhile));
            assert!(model.view(model.cube("Stock").unwrap(), name).is_ok());
            assert_eq!(model.dimension("Item").unwrap().hierarchy("Item").unwrap().subset(name).is_some(), !meanwhile);
            if meanwhile {
                assert!(model.dimension("Elsewhere").unwrap().lookup("Elsewhere", "Far").is_ok());
            }
            let units =
                |item: &str| db.read_cell("Stock", &[item.into(), "Units".into()]).unwrap().as_number().unwrap();
            assert_eq!((units("Nails"), units("Screws")), (3.0, 4.0));
        }
        drop(db);
        let db = Database::open(c).unwrap();
        let model = db.model();
        for name in ["first", "later"] {
            assert!(model.view(model.cube("Stock").unwrap(), name).is_ok());
        }
        assert!(model.dimension("Item").unwrap().hierarchy("Item").unwrap().subset("first").is_some());
        assert_eq!(db.read_cell("Stock", &["Screws".into(), "Units".into()]).unwrap().as_number(), Some(4.0));
    }

    /// A model change committed by another writer in the moment before a
    /// transaction's commit takes the gate: what the transaction's
    /// addresses meant is worked out outside the gate (it stages the model
    /// changes once more, and held off every writer of the database), and
    /// the cells of the element the transaction added still land at it.
    #[test]
    fn the_addresses_of_a_commit_are_not_followed_under_the_gate() {
        use crate::ops::CellWrite;
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("B", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        let element = |dimension: &str, name: &str| Op::AddElement {
            dimension: dimension.into(),
            hierarchy: String::new(),
            name: name.into(),
            element_type: crate::dimension::ElementType::Numeric,
        };
        db.execute(vec![
            Op::CreateDimension { name: "Item".into() },
            element("Item", "Nails"),
            Op::CreateDimension { name: "Figure".into() },
            element("Figure", "Units"),
            Op::CreateCube { name: "Stock".into(), dimensions: vec!["Item".into(), "Figure".into()] },
        ])
        .unwrap();
        let mut t = db.begin();
        t.execute(vec![element("Item", "Bolts")]).unwrap();
        let bolts = t.model().dimension("Item").unwrap().lookup("Item", "Bolts").unwrap();
        t.execute(vec![Op::WriteCells {
            cube: "Stock".into(),
            cells: vec![CellWrite { coords: vec![bolts, 0], value: CellValue::Number(5.0) }],
        }])
        .unwrap();
        transaction::BEFORE_GATE.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |db: &Database| {
                db.execute(vec![element("Item", "Screws")]).unwrap();
            }))
        });
        transaction::STAGED_UNDER_GATE.with(|n| n.set(0));
        t.commit().unwrap();
        assert_eq!(transaction::STAGED_UNDER_GATE.with(|n| n.get()), 0);
        let units = |item: &str| db.read_cell("Stock", &[item.into(), "Units".into()]).unwrap().as_number().unwrap();
        assert_eq!((units("Bolts"), units("Screws")), (5.0, 0.0));
    }

    /// A database that broke down takes no more changes; it still answers.
    #[test]
    fn a_broken_database_takes_no_more_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("B", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        db.execute(vec![Op::CreateDimension { name: "D".into() }]).unwrap();
        let e = db.break_down("cells logged could not be applied");
        assert!(e.to_string().contains("needs a restart"), "{e}");
        let refused = db.execute(vec![Op::CreateDimension { name: "E".into() }]).unwrap_err();
        assert!(refused.to_string().contains("cells logged could not be applied"), "{refused}");
        let mut t = db.begin();
        t.execute(vec![Op::CreateDimension { name: "F".into() }]).unwrap();
        assert!(t.commit().is_err());
        assert!(db.model().dimension("D").is_ok() && db.model().dimension("E").is_err());
    }
}

#[cfg(test)]
mod cluster_commit_tests {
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
        fn execute(&self, _database: &str, shard: Option<u32>, ops: Vec<Op>) -> Result<RemoteExecuted> {
            let db = self.db.lock().upgrade().unwrap();
            if let Some(shard) = shard {
                // (The holder a commit names, as a node's client sends it.)
                let holder = CURRENT_HOLDER.with(|h| h.get());
                let (write, accepted) = db.prepare_shard(shard, &ops, holder)?;
                let lsn = db.applied_lsn(Some(shard)) + 1;
                let lsn = db.apply_shard_entry(shard, lsn, now_ms() * 1000, &write, &ops)??;
                drop(accepted);
                return Ok(RemoteExecuted { lsn, catalog_lsn: write.catalog_lsn });
            }
            let ops = db.prepare_catalog(ops)?;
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
        let mut c = DatabaseConfig::in_dir("D", dir);
        c.storage.sync_mode = SyncMode::Never;
        c.sharding.shards = 1;
        if cluster {
            c.sharding.role = Some(crate::config::ClusterRole {
                node: 1,
                local_shards: vec![0],
                catalog: true,
                follower_reads: false,
            });
        }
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
                let scratch =
                    || vec![Op::CreateDimension { name: "Scratch".into() }, add("Scratch", "y"), code("Scratch")];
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
                let Op::WriteCells { cells: south, .. } = write_code(&t, "Region", "South", "S") else {
                    unreachable!()
                };
                cells.extend(south);
                t.execute(vec![w]).unwrap();
                db.execute(vec![delete("Region", "South")]).unwrap();
                CURRENT_HOLDER.with(|h| h.set(7));
                t.commit().unwrap();
                assert_eq!(CURRENT_HOLDER.with(|h| h.get()), 7);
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
                let cells = [(ElementSpec::new("Total"), "one"), (ElementSpec::in_hierarchy("H2", "Total"), "two")]
                    .map(|(total, v)| CellWrite {
                        coords: model.resolve(sales, &[total, "Note".into()]).unwrap(),
                        value: CellValue::String(v.into()),
                    });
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
}
