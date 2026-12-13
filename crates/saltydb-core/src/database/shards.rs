//! A database's shards: which cubes each holds, the log of each, and what
//! a staged change does to them.

use super::*;

/// Side effects on shared cube stores, applied once a transaction is logged.
pub(super) enum Effect {
    Purge {
        cube: Arc<Cube>,
        pos: usize,
        dead: Vec<ElementId>,
    },
    Writes {
        cube: Arc<Cube>,
        writes: Writes,
    },
    /// Values added to the cells as they are when the effect lands.
    Increments {
        cube: Arc<Cube>,
        writes: Writes,
    },
    /// Every stored cell of the cube goes.
    Clear {
        cube: Arc<Cube>,
    },
}

impl Shards {
    /// Writes cells into a cube on the executor of its shard, with its
    /// numbers sorted into a run already when `prepared`; gives the cells
    /// back (to be let go of once the caller's locks are released).
    pub(super) fn apply_writes(
        &self,
        cube: &Arc<Cube>,
        writes: Writes,
        prepared: Option<crate::store::PreparedRun>,
        now_ms: u64,
    ) -> Writes {
        if !cube.name().starts_with('}') && !self.is_local(cube.shard()) {
            return writes;
        }
        let cube = cube.clone();
        let _applying = crate::cube::Applying::begin();
        self.executor(cube.shard()).run(move || {
            cube.apply_prepared_writes(&writes, prepared, now_ms);
            writes
        })
    }
}

impl Effect {
    /// Purges of one position of one cube made one, as long as no cells of
    /// the cube are written between them: finding the cells of an element
    /// is a scan, which finds those of many elements as well. (Twenty
    /// elements deleted at once had every cube over their dimension
    /// scanned twenty times.)
    pub(super) fn gather_purges(effects: &mut Vec<Effect>) {
        let purges = |e: &&Effect| matches!(e, Effect::Purge { .. });
        if effects.iter().filter(purges).nth(1).is_none() {
            return;
        }
        // Where the purge of a cube's position that later ones join is,
        // the cubes by their address (each is held by its effect).
        let mut open: rustc_hash::FxHashMap<(usize, usize), usize> = rustc_hash::FxHashMap::default();
        let mut gathered: Vec<Effect> = Vec::new();
        for effect in effects.drain(..) {
            match effect {
                Effect::Purge { cube, pos, dead } => {
                    let key = (Arc::as_ptr(&cube) as usize, pos);
                    match open.get(&key).map(|at| &mut gathered[*at]) {
                        Some(Effect::Purge { dead: into, .. }) => into.extend(dead),
                        _ => {
                            open.insert(key, gathered.len());
                            gathered.push(Effect::Purge { cube, pos, dead });
                        }
                    }
                }
                Effect::Writes { .. } | Effect::Increments { .. } | Effect::Clear { .. } => {
                    let cube = Arc::as_ptr(effect.cube()) as usize;
                    open.retain(|(of, _), _| *of != cube);
                    gathered.push(effect);
                }
            }
        }
        *effects = gathered;
    }

    /// The cube whose cells it changes.
    pub(super) fn cube(&self) -> &Arc<Cube> {
        match self {
            Effect::Purge { cube, .. }
            | Effect::Writes { cube, .. }
            | Effect::Increments { cube, .. }
            | Effect::Clear { cube } => cube,
        }
    }

    /// Applies a transaction's effects in their order.
    pub(super) fn apply_all(mut effects: Vec<Effect>, now_ms: u64, shards: &Shards) {
        let _applying = crate::cube::Applying::begin();
        Effect::gather_purges(&mut effects);
        effects.into_iter().for_each(|e| e.apply(now_ms, shards));
    }

    /// Applies the effect on the executor of the cube's shard.
    pub(super) fn apply(self, now_ms: u64, shards: &Shards) {
        let shard = self.cube().shard();
        // In a cluster, cells of other nodes' shards are not kept here
        // (control cubes are kept by every node).
        let control = self.cube().name().starts_with('}');
        if !control && !shards.is_local(shard) {
            return;
        }
        let _applying = crate::cube::Applying::begin();
        shards.executor(shard).run(move || match self {
            Effect::Purge { cube, pos, dead } => cube.purge(pos, &dead),
            Effect::Writes { cube, writes } => cube.apply_writes(&writes, now_ms),
            Effect::Increments { cube, writes } => cube.apply_increments(&writes, now_ms),
            Effect::Clear { cube } => cube.clear_cells(now_ms),
        });
    }
}

/// Shard logs and executors of one database.
pub(super) struct Shards {
    pub(super) root: PathBuf,
    /// Number of shards new cubes are spread over.
    pub(super) count: u32,
    pub(super) pinned: bool,
    pub(super) threads_per_shard: usize,
    pub(super) sync_mode: SyncMode,
    pub(super) segment_bytes: u64,
    pub(super) executors: Mutex<HashMap<u32, Arc<ShardExecutor>>>,
    pub(super) logs: RwLock<HashMap<u32, Arc<Wal>>>,
    /// Shards stored on this node (`None`: all of them).
    pub(super) local: RwLock<Option<BTreeSet<u32>>>,
    /// Whether replicas here serve reads (see `ClusterRole::follower_reads`).
    pub(super) follower_reads: bool,
    /// Per shard: the highest log position this node has seen committed for
    /// it (writes it forwarded, and the commits of two-phase transactions it
    /// ran), and until when a two-phase commit it took part in keeps its reads
    /// on the leader (spares a replica the wait for the commit; what the reads
    /// see does not hang on it). A replica serves a read once it has applied
    /// that much.
    pub(super) seen: Mutex<HashMap<u32, (u64, Option<Instant>)>>,
    /// Per shard: two-phase transactions this node decided whose commit on the
    /// shard got no answer (its leader finishes it), with the log position of
    /// their prepare. A replica serves no read of the shard until it has
    /// applied the prepare and the transaction is no longer prepared there.
    /// Every read of the shard through this node sends their commits again
    /// first (see `Database::finish_unfinished`), and so does the resolver
    /// each round whether or not a read comes. Let go when a commit sent
    /// again is made, as the replica here applies their end (or a snapshot
    /// past it), and when it is asked whether it is current: a node keeps
    /// them no longer than the shard takes to make the commit.
    pub(super) unfinished: Mutex<HashMap<u32, Vec<(String, u64)>>>,
    /// Whether `unfinished` holds anything (read without its lock on every
    /// decision of where a read is served).
    pub(super) any_unfinished: AtomicBool,
    /// Per shard, held while this node sends the commits of its unfinished
    /// two-phase transactions there again (see
    /// `Database::finish_unfinished`).
    pub(super) finishing: Mutex<HashMap<u32, Arc<Mutex<()>>>>,
    /// Per shard, while an entry is being applied: the log position before
    /// it. An entry is logged first and its cells written after; a reader
    /// that asks how far the shard is applied must not count the entry
    /// until its cells are there.
    pub(super) applying: Mutex<HashMap<u32, u64>>,
    /// Per shard, while a snapshot of it waits to be installed here (for
    /// this node's catalog to reach the one it was taken with): the shard
    /// LSN and the catalog LSN it was taken at.
    pub(super) installing: Mutex<HashMap<u32, (u64, u64)>>,
    /// Reads a replica here answered (statistics).
    pub(super) served_by_replica: AtomicU64,
}

/// Longest a read waits for the local replica to apply what this node has
/// seen committed before it goes to the leader instead.
pub(super) const FOLLOWER_WAIT: Duration = Duration::from_millis(500);
/// How long after a two-phase commit a shard's reads stay on the leader.
pub(super) const TWO_PHASE_LEADER_READS: Duration = Duration::from_secs(2);

/// Runtime information about a shard.
#[derive(Debug, Clone)]
pub struct ShardInfo {
    pub id: u32,
    pub numa_node: Option<u32>,
    pub threads: usize,
    pub cubes: Vec<String>,
    pub stored_cells: usize,
    pub last_lsn: u64,
}

impl Shards {
    pub(super) fn new(config: &DatabaseConfig) -> Shards {
        let topo = numa::topology();
        let sh = &config.sharding;
        let count = if sh.shards == 0 { topo.node_count() as u32 } else { sh.shards }.max(1);
        // Pinning only buys locality when there is more than one NUMA node.
        let pinned = match sh.executors {
            ExecutorMode::Auto => topo.node_count() > 1,
            ExecutorMode::Dedicated => true,
            ExecutorMode::Inline => false,
        };
        let threads_per_shard = if sh.threads_per_shard > 0 {
            sh.threads_per_shard
        } else {
            let shards_per_node = count.div_ceil(topo.node_count() as u32).max(1) as usize;
            (topo.nodes[0].cpus.len() / shards_per_node).max(1)
        };
        let root = config.storage.data_directory.join("shards");
        // In a cluster: the shards the configuration places here, and every
        // shard this node holds a log of (a node that joined later holds
        // shards its configuration file does not say; the membership in
        // the catalog is only applied once the database is open).
        let local = sh.role.as_ref().map(|r| {
            let mut local: BTreeSet<u32> = r.local_shards.iter().copied().collect();
            for e in fs::read_dir(&root).into_iter().flatten().flatten() {
                let held = e.path().is_dir() && fs::read_dir(e.path()).is_ok_and(|mut d| d.next().is_some());
                if let (true, Some(id)) = (held, e.file_name().to_str().and_then(|n| n.parse::<u32>().ok())) {
                    local.insert(id);
                }
            }
            local
        });
        Shards {
            root,
            count,
            pinned,
            threads_per_shard,
            sync_mode: config.storage.sync_mode,
            segment_bytes: config.storage.log_segment_bytes,
            executors: Mutex::new(HashMap::new()),
            logs: RwLock::new(HashMap::new()),
            local: RwLock::new(local),
            follower_reads: sh.role.as_ref().is_none_or(|r| r.follower_reads),
            seen: Mutex::new(HashMap::new()),
            unfinished: Mutex::new(HashMap::new()),
            any_unfinished: AtomicBool::new(false),
            finishing: Mutex::new(HashMap::new()),
            applying: Mutex::new(HashMap::new()),
            installing: Mutex::new(HashMap::new()),
            served_by_replica: AtomicU64::new(0),
        }
    }

    /// A write to `shard` committed at `lsn` through this node.
    pub(super) fn saw(&self, shard: u32, lsn: u64) {
        let mut seen = self.seen.lock();
        let e = seen.entry(shard).or_insert((0, None));
        e.0 = e.0.max(lsn);
    }

    /// A two-phase commit this node took part in wrote `shard`.
    pub(super) fn saw_two_phase(&self, shard: u32) {
        let mut seen = self.seen.lock();
        let e = seen.entry(shard).or_insert((0, None));
        e.1 = Some(Instant::now() + TWO_PHASE_LEADER_READS);
    }

    /// A two-phase transaction this node decided, prepared on `shard` at
    /// `prepared_at`, whose commit there got no answer.
    /// (Kept on every node, a copy of the shard here or not: a read of it
    /// at its leader, or sent there, may not see the commit either.)
    pub(super) fn saw_unfinished(&self, shard: u32, txid: &str, prepared_at: u64) {
        self.unfinished.lock().entry(shard).or_default().push((txid.to_string(), prepared_at));
        self.any_unfinished.store(true, Ordering::Release);
    }

    /// The unfinished two-phase transactions of `shard` (see `unfinished`).
    pub(super) fn unfinished_of(&self, shard: u32) -> Vec<String> {
        if !self.any_unfinished.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.unfinished.lock().get(&shard).map_or_else(Vec::new, |txs| txs.iter().map(|(t, _)| t.clone()).collect())
    }

    /// The shards with unfinished two-phase transactions (see `unfinished`).
    pub(super) fn unfinished_shards(&self) -> Vec<u32> {
        if !self.any_unfinished.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.unfinished.lock().keys().copied().collect()
    }

    /// An unfinished two-phase transaction of `shard` committed there.
    pub(super) fn finished(&self, shard: u32, txid: &str) {
        let mut unfinished = self.unfinished.lock();
        if let Some(txs) = unfinished.get_mut(&shard) {
            txs.retain(|(t, _)| t != txid);
            if txs.is_empty() {
                unfinished.remove(&shard);
            }
        }
        self.any_unfinished.store(!unfinished.is_empty(), Ordering::Release);
    }

    /// Lets go the unfinished two-phase transactions of `shard` (see
    /// `unfinished`) the local replica, applied to `applied` with the
    /// transactions `prepared` says prepared, has finished. Whether none is
    /// left.
    pub(super) fn let_go_finished(&self, shard: u32, applied: u64, prepared: impl Fn(&str) -> bool) -> bool {
        let mut unfinished = self.unfinished.lock();
        let Some(txs) = unfinished.get_mut(&shard) else { return true };
        txs.retain(|(txid, at)| applied < *at || prepared(txid));
        let done = txs.is_empty();
        if done {
            unfinished.remove(&shard);
            self.any_unfinished.store(!unfinished.is_empty(), Ordering::Release);
        }
        done
    }

    /// Whether every unfinished two-phase transaction of `shard` (see
    /// `unfinished`) is finished on the local replica, which has applied
    /// `applied` and has the transactions `prepared` says prepared (asked
    /// after `applied` was read). Finished ones are let go.
    fn unfinished_done(&self, shard: u32, applied: u64, prepared: impl Fn(&str) -> bool) -> bool {
        self.let_go_finished(shard, applied, prepared)
    }

    /// Whether the local replica of `shard` (at `applied`) has everything
    /// this node has seen committed to it and everything its leader had
    /// committed at last contact (`committed`), waiting a little for it.
    /// `prepared` says whether the replica has a two-phase transaction
    /// prepared on the shard.
    pub(super) fn replica_current(
        &self,
        shard: u32,
        committed: u64,
        applied: impl Fn() -> u64,
        prepared: impl Fn(&str) -> bool,
    ) -> bool {
        let _waiting = crate::cancel::waiting_for(|| format!("this node's copy of shard {shard} to catch up"));
        let deadline = Instant::now() + FOLLOWER_WAIT;
        loop {
            let (lsn, leader_until) = self.seen.lock().get(&shard).copied().unwrap_or((0, None));
            if leader_until.is_some_and(|t| Instant::now() < t) {
                return false;
            }
            // (How far the replica is applied is read before which
            // transactions it has prepared: a transaction not prepared at a
            // position past its prepare has been committed or aborted.)
            let at = applied();
            if at >= lsn.max(committed) && self.unfinished_done(shard, at, &prepared) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub(super) fn is_local(&self, shard: u32) -> bool {
        self.local.read().as_ref().is_none_or(|l| l.contains(&shard))
    }

    pub(super) fn executor(&self, shard: u32) -> Arc<ShardExecutor> {
        let mut ex = self.executors.lock();
        ex.entry(shard)
            .or_insert_with(|| {
                if self.pinned && self.is_local(shard) {
                    let node = numa::topology().node_for_shard(shard).clone();
                    tracing::info!(
                        shard,
                        numa_node = node.id,
                        threads = self.threads_per_shard,
                        "starting shard executor"
                    );
                    ShardExecutor::pinned(shard, node, self.threads_per_shard)
                } else {
                    ShardExecutor::inline(shard)
                }
            })
            .clone()
    }

    pub(super) fn dir(&self, shard: u32) -> PathBuf {
        self.root.join(shard.to_string())
    }

    /// Shard ids that have a log directory on disk.
    pub(super) fn existing(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = fs::read_dir(&self.root)
            .map(|rd| rd.flatten().filter_map(|e| e.file_name().to_string_lossy().parse().ok()).collect())
            .unwrap_or_default();
        ids.sort_unstable();
        ids
    }

    pub(super) fn open_log(&self, shard: u32, next_lsn: u64) -> Result<Arc<Wal>> {
        let wal = Arc::new(Wal::open(&self.dir(shard), next_lsn, self.sync_mode, self.segment_bytes)?);
        self.logs.write().insert(shard, wal.clone());
        Ok(wal)
    }

    pub(super) fn log(&self, shard: u32) -> Result<Arc<Wal>> {
        if !self.is_local(shard) {
            return Err(Error::invalid(format!("shard {shard} is stored on another node")));
        }
        if let Some(l) = self.logs.read().get(&shard) {
            return Ok(l.clone());
        }
        let mut logs = self.logs.write();
        if let Some(l) = logs.get(&shard) {
            return Ok(l.clone());
        }
        let wal = Arc::new(Wal::open(&self.dir(shard), 1, self.sync_mode, self.segment_bytes)?);
        logs.insert(shard, wal.clone());
        Ok(wal)
    }

    pub(super) fn all_logs(&self) -> Vec<(u32, Arc<Wal>)> {
        let mut v: Vec<_> = self.logs.read().iter().map(|(k, v)| (*k, v.clone())).collect();
        v.sort_by_key(|(k, _)| *k);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cell write's record is written to the file after its cells were
    /// applied and its cube let go: when that write fails, the database
    /// takes no more changes (memory holds what the log does not), and a
    /// restart has the log's state, without the failed write.
    #[test]
    fn a_failed_log_write_after_the_cells_went_in_stops_the_changes() {
        let dir = tempfile::tempdir().unwrap();
        let config = || {
            let mut c = DatabaseConfig::in_dir("R", dir.path());
            c.storage.sync_mode = SyncMode::Never;
            c
        };
        let db = Database::open(config()).unwrap();
        let mut ops = Vec::new();
        for name in ["A", "B"] {
            ops.push(Op::CreateDimension { name: name.into() });
            for e in ["e", "f"] {
                ops.push(Op::AddElement {
                    dimension: name.into(),
                    hierarchy: String::new(),
                    name: e.into(),
                    element_type: crate::ElementType::Numeric,
                });
            }
        }
        ops.push(Op::CreateCube { name: "X".into(), dimensions: vec!["A".into(), "B".into()] });
        db.execute(ops).unwrap();
        let write = |db: &Database, v: f64| {
            let model = db.model();
            let cube = model.cube("X").unwrap();
            let coords = model.resolve(cube, &["e".into(), "e".into()]).unwrap();
            db.execute(vec![Op::WriteCells {
                cube: "X".into(),
                cells: vec![crate::CellWrite { coords, value: CellValue::Number(v) }],
            }])
        };
        write(&db, 1.0).unwrap();
        let shard = db.model().cube("X").unwrap().shard();
        db.shards.log(shard).unwrap().fail_next_write();
        let e = write(&db, 2.0).unwrap_err().to_string();
        assert!(e.contains("needs a restart") && e.contains("after its cells were applied"), "{e}");
        let e = write(&db, 3.0).unwrap_err().to_string();
        assert!(e.contains("needs a restart"), "{e}");
        db.shutdown().unwrap();
        drop(db);
        let db = Database::open(config()).unwrap();
        assert_eq!(db.read_cell("X", &["e".into(), "e".into()]).unwrap(), CellValue::Number(1.0));
        write(&db, 4.0).unwrap();
    }

    /// The purges of a cube's position become one, up to a write of the cube.
    #[test]
    fn purges_are_gathered_up_to_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = DatabaseConfig::in_dir("R", dir.path());
        config.storage.sync_mode = SyncMode::Never;
        let db = Database::open(config).unwrap();
        let mut ops = Vec::new();
        for name in ["A", "B"] {
            ops.push(Op::CreateDimension { name: name.into() });
            ops.push(Op::AddElement {
                dimension: name.into(),
                hierarchy: String::new(),
                name: "e".into(),
                element_type: crate::ElementType::Numeric,
            });
        }
        for name in ["X", "Y"] {
            ops.push(Op::CreateCube { name: name.into(), dimensions: vec!["A".into(), "B".into()] });
        }
        db.execute(ops).unwrap();
        let cubes = ["X", "Y"].map(|c| db.model().cube(c).unwrap().clone());
        let purge = |c: usize, pos: usize, id: ElementId| Effect::Purge { cube: cubes[c].clone(), pos, dead: vec![id] };
        let mut effects = vec![
            purge(0, 0, 1),
            purge(1, 0, 1),
            purge(0, 0, 2),
            purge(0, 1, 7),
            Effect::Writes { cube: cubes[0].clone(), writes: Default::default() },
            purge(1, 0, 2),
            purge(0, 0, 3),
            purge(0, 0, 4),
        ];
        Effect::gather_purges(&mut effects);
        let said: Vec<String> = effects
            .iter()
            .map(|e| match e {
                Effect::Purge { cube, pos, dead } => format!("{} {pos} {dead:?}", cube.name()),
                e => format!("{} written", e.cube().name()),
            })
            .collect();
        assert_eq!(said, ["X 0 [1, 2]", "Y 0 [1, 2]", "X 1 [7]", "X written", "X 0 [3, 4]"]);
    }
}
