//! A transaction: the model it sees, the cubes it owns, its commit and
//! rollback, and what it logs of its changes.

use super::*;
use crate::ops::AddressedElement;

/// Generations handed to transaction-private model snapshots. They live in
/// their own range so they never collide with committed generations in the
/// per-cube consolidation caches.
pub(super) static SCRATCH_GENERATION: AtomicU64 = AtomicU64::new(1 << 63);

/// Transaction ids (cube ownership); 0 means "no owner".
pub(super) static NEXT_TRANSACTION: AtomicU64 = AtomicU64::new(1);

/// A multi-step transaction; see [`Database::begin`].
pub struct Transaction<'a> {
    pub(super) db: &'a Database,
    pub(super) id: u64,
    /// Cubes this transaction owns until it ends.
    pub(super) owned: Vec<Arc<Cube>>,
    /// Cubes owned at the leader of their shard on another node.
    pub(super) owned_remote: Vec<Arc<Cube>>,
    /// Named locks held (see [`Self::lock_name`]).
    pub(super) named: Vec<String>,
    pub(super) base_generation: u64,
    /// `Database::sandbox_writes` when the transaction began.
    pub(super) sandbox_writes: u64,
    pub(super) model: Model,
    /// The model the transaction began on: where its operations are staged
    /// again from to learn which element each cell address meant, when the
    /// commit stages them on a model others have changed meanwhile.
    pub(super) base: Arc<Model>,
    /// What the staged operations do to the cells, once the transaction
    /// has staged something other than cell writes (`keep_effects`). A
    /// transaction of cell writes only keeps none: they are worked out
    /// from its operations again, in parts, when it commits, so a load
    /// holds each cell written once less.
    pub(super) effects: Vec<Effect>,
    pub(super) keep_effects: bool,
    pub(super) ops: Vec<Op>,
    /// Cubes whose plain cell writes are held only as the cells written,
    /// in the transaction's private overlay of the cube: no operation is
    /// kept per write, and the log record and the cells applied are taken
    /// from the overlay when the transaction commits. A process loading a
    /// cube holds each cell it writes once, however often it writes it. For
    /// transactions of cell writes only (see `materialize`), and not for
    /// a cube the transaction also increments (see `kept`).
    pub(super) streamed: std::collections::HashSet<NameKey>,
    /// Cubes whose cell writes are kept as operations: an increment is
    /// added to what the cell holds when it lands, so its order among the
    /// writes of its cube has to stay.
    pub(super) kept: std::collections::HashSet<NameKey>,
    /// Cubes the transaction has only incremented: the sum of the
    /// increments per cell (increments to different cells, and to the same
    /// cell, land the same in any order), where an operation per increment
    /// was kept. A plain write to such a cube turns the sums into one
    /// operation ahead of it, and the cube's writes are kept in order from
    /// there (see `kept`). A load that accumulates holds a sum per cell.
    pub(super) adding: HashMap<NameKey, crate::store::Overlay>,
    /// The cube the last single cell was written to (see `write_one`).
    pub(super) last: Option<LastWrite>,
    /// Cubes cleared while the transaction held cell writes only: what it
    /// had written to them is dropped, their private copies show them
    /// empty, and the clear is logged and applied ahead of everything else
    /// when the transaction commits, so a process that clears a cube and
    /// loads it holds each cell once, as a plain load does. (Staged as an
    /// operation instead once the transaction changes the model.)
    pub(super) cleared: Vec<Arc<Cube>>,
    pub(super) now: u64,
    /// Private copies of the cubes this transaction wrote, holding its
    /// uncommitted cells (keyed by cube; the original cube identifies which
    /// cube object the copy belongs to).
    pub(super) private: HashMap<NameKey, (Arc<Cube>, Arc<Cube>)>,
    /// The model readers of this transaction see (cached until the next
    /// model change).
    pub(super) read_model: parking_lot::Mutex<Option<Arc<Model>>>,
    /// Whether a model change (anything but cell writes) is staged: known
    /// without walking the staged operations on every read.
    pub(super) staged_model: bool,
    /// The cubes asked for by name (`lock_cube`) and owned here: with the
    /// named locks, what a transaction that commits and goes on keeps.
    pub(super) locked: Vec<NameKey>,
    /// The transaction that goes on where this one commits (see
    /// `commit_and_continue`): it takes over the named locks and the cubes
    /// asked for by name when this one ends.
    pub(super) heir: Option<u64>,
    /// Operations this transaction does not take (see [`Self::refuse`]),
    /// and whether one was asked for.
    pub(super) refuse: Option<fn(&Op) -> bool>,
    pub(super) refused: bool,
    /// Whether its operations were taken without being staged on its model
    /// (see [`Self::execute_to_commit`]): what staging them refuses is
    /// refused by the commit, before it takes the gate.
    pub(super) unstaged: bool,
}

impl<'a> Transaction<'a> {
    /// Refuses from now on the operations `which` picks: each is answered
    /// [`Error::SignInAgain`] and noted (see [`Self::refused`]). A process
    /// run for a session whose user gave their credentials longer ago than
    /// `Security.ReauthMinutes` changes no user, group or right.
    pub fn refuse(&mut self, which: fn(&Op) -> bool) {
        self.refuse = Some(which);
    }

    /// Whether an operation was refused (see [`Self::refuse`]).
    pub fn refused(&self) -> bool {
        self.refused
    }

    /// Where the waits of the database's transactions are written down.
    pub fn waits(&self) -> &'a crate::deadlock::Waits {
        &self.db.waits
    }
}

impl Transaction<'_> {
    /// The database the transaction belongs to.
    pub fn database(&self) -> &Database {
        self.db
    }

    /// Snapshot of the transaction's catalog structure without allocating a
    /// fresh `Model` when no private base-cube overlays exist (for example,
    /// during sandbox-only runs, where `Transaction::model()` stays cached
    /// even across `SandboxWrite`s when `read_model` is only invalidated on
    /// structural changes or when `self.private` changes).
    pub fn catalog_model(&self) -> &Model {
        &self.model
    }

    /// Snapshot of the model including this transaction's changes so far,
    /// staged cell writes included.
    pub fn model(&self) -> Arc<Model> {
        let mut cached = self.read_model.lock();
        if let Some(m) = cached.as_ref() {
            return m.clone();
        }
        let mut m = self.model.clone();
        m.generation = SCRATCH_GENERATION.fetch_add(1, Ordering::Relaxed);
        for (key, (original, copy)) in &self.private {
            if let Some(c) = m.cubes.get_mut(key) {
                if Arc::ptr_eq(c, original) {
                    *c = copy.clone();
                }
            }
        }
        let m = Arc::new(m);
        *cached = Some(m.clone());
        m
    }

    /// Reads a cell as this transaction sees it: from its private copy of a
    /// cube it has written, otherwise as the database serves reads (on a
    /// cluster: from this node once it has applied what this node saw
    /// committed, else from the leader of the cube's shard).
    pub fn read_cell(&self, cube: &Cube, coords: &[ElementId]) -> Result<CellValue> {
        let model = self.model();
        // Staged model changes (elements, hierarchies) exist here only.
        if self.staged_model || crate::name::with_key(cube.name(), |k| self.private.contains_key(k)) {
            return model.read_cell(cube, coords);
        }
        let cube = model.cube(cube.name())?;
        // Read where it is when its cells are here (a process reading cell
        // by cell comes through for every cell: no lists of one).
        if self.db.remote.read().is_none() || self.db.serves_reads(cube) {
            return model.read_cell(cube, coords);
        }
        Ok(self
            .db
            .read_cells(&model, cube, crate::places::Places::one(coords))?
            .pop()
            .unwrap_or(CellValue::Number(0.0)))
    }

    /// Takes ownership of a cube before reading it for a later write (a
    /// read-modify-write such as an increment), so no other writer changes
    /// it in between.
    pub fn lock_cube(&mut self, cube: &str) -> Result<()> {
        let c = self.model.cube(cube)?.clone();
        self.own(&c)?;
        let key = NameKey::new(c.name());
        if !self.locked.contains(&key)
            && self.owned.iter().chain(&self.owned_remote).any(|o| NameKey::new(o.name()) == key)
        {
            self.locked.push(key);
        }
        Ok(())
    }

    /// The transaction's number (in the waits written down for deadlocks).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Takes a named lock of this node until the transaction ends (the
    /// `Synchronized` of processes with a name that is not a cube's).
    pub fn lock_name(&mut self, name: &str) -> Result<()> {
        let key = name.to_lowercase();
        if self.named.contains(&key) {
            return Ok(());
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(self.db.config.engine.lock_wait_seconds.max(1));
        let (locks, released) = &self.db.named_locks;
        let mut held = locks.lock();
        let mut waiting = None;
        loop {
            match held.get(&key) {
                None => break,
                Some(&h) if h == self.id => return Ok(()),
                Some(&h) => self.db.waits.wait(self.id, || format!("lock '{name}'"), h, &mut waiting)?,
            }
            crate::cancel::check()?;
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(Error::LockTimeout(name.to_string()));
            }
            released.wait_for(&mut held, (deadline - now).min(Duration::from_millis(100)));
        }
        held.insert(key.clone(), self.id);
        self.named.push(key);
        Ok(())
    }

    /// Makes this transaction the owner of a cube: at the leader of the
    /// cube's shard when that is another node (the owner there holds every
    /// node's writers off, and this node's reads of the cube first catch up
    /// with what the leader had applied), here otherwise.
    pub(super) fn own(&mut self, c: &Arc<Cube>) -> Result<()> {
        if c.attribute_dimension().is_some()
            || self.owned.iter().chain(&self.owned_remote).any(|o| NameKey::new(o.name()) == NameKey::new(c.name()))
        {
            return Ok(());
        }
        // Owners are recorded on the committed cube (the staged model may
        // hold a copy); a cube new to this transaction is nobody else's.
        let committed = self.db.model().cube(c.name()).ok().cloned();
        let c = committed.as_ref().unwrap_or(c);
        let wait = Duration::from_secs(self.db.config.engine.lock_wait_seconds.max(1));
        let remote = self.db.remote.read().clone();
        match remote {
            Some(r)
                if committed.is_some() && !c.name().starts_with('}') && !r.serves_reads(self.db.name(), c.shard()) =>
            {
                let lease = Duration::from_secs(self.db.config.engine.lock_lease_seconds.max(1));
                let lsn = r.lock_cube(self.db.name(), c.shard(), c.name(), self.id, wait, lease)?;
                self.owned_remote.push(c.clone());
                // Renewed from here on, for as long as the transaction lives.
                self.db.owned_elsewhere.lock().push((self.id, c.name().to_string(), c.shard()));
                self.db.shards.saw(c.shard(), lsn);
                // This node's copy of the shard catches up with what the
                // leader had applied when it granted the lock; other writers
                // of the cube are held off from here on, so the copy then
                // stays current for the cube while it is owned.
                let deadline = std::time::Instant::now() + wait;
                while self.db.shards.is_local(c.shard()) && self.db.visible_lsn(c.shard()) < lsn {
                    crate::cancel::check()?;
                    if std::time::Instant::now() >= deadline {
                        return Err(Error::LockTimeout(c.name().to_string()));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            _ => {
                if let Some(r) = &remote {
                    r.settle_owners(self.db.name(), c.shard())?;
                }
                self.db.own_settled(c, self.id, wait, None, Some(&self.db.waits))?;
                self.owned.push(c.clone());
                // A cube of a cluster's shard this node leads: renewed at
                // the shard's leader once another node leads it (see
                // `spawn_lease_renewal`).
                if remote.is_some() && committed.is_some() && !c.name().starts_with('}') {
                    self.db.owned_here.lock().push((self.id, c.name().to_string(), c.shard()));
                }
            }
        }
        Ok(())
    }

    /// Stages operations. If any of them fails, none of them is staged and
    /// the transaction stays usable.
    /// Writes one cell (`add`: increments it), as `execute` does with one
    /// `WriteCells` or `IncrementCells` of that cell. A process writing
    /// cell by cell comes here for every cell: once a cube's writes are
    /// held as the cells written (or its increments as sums), the next
    /// number for a numeric cell of the same cube goes straight there
    /// (688 ns a cell through `execute`: the operation and its lists, the
    /// cube and its dimensions looked up by name again, three keys made
    /// of the cube's name).
    pub fn write_one(&mut self, cube: &str, coords: Vec<ElementId>, value: CellValue, add: bool) -> Result<()> {
        if let (Some(last), CellValue::Number(n)) = (&self.last, &value) {
            let fits = last.adds == add
                && last.name == cube
                && n.is_finite()
                && coords.len() == last.dims.len()
                && last
                    .dims
                    .iter()
                    .zip(&coords)
                    .all(|(d, c)| d.element(*c).is_some() && d.element_type(*c) == ElementType::Numeric);
            if fits {
                if add {
                    match self.adding.get_mut(&last.key) {
                        Some(sums) => sums.add_number(&coords, *n),
                        None => unreachable!("the cube's sums are held while it is remembered"),
                    }
                }
                last.copy.apply_private_number(&coords, *n, add, self.now);
                return Ok(());
            }
        }
        let cells = vec![CellWrite { coords, value }];
        let op = if add {
            Op::IncrementCells { cube: cube.to_string(), cells }
        } else {
            Op::WriteCells { cube: cube.to_string(), cells }
        };
        self.execute(vec![op])?;
        // Held as cells (or sums) now: the next write may go straight there.
        if !self.keep_effects && !cube.starts_with('}') && !self.model.has_locks() {
            let key = NameKey::new(cube);
            let held = if add { self.adding.contains_key(&key) } else { self.streamed.contains(&key) };
            if let Some((original, copy)) = self.private.get(&key).filter(|_| held) {
                if let Ok(dims) = self.model.cube_dims(original) {
                    self.last = Some(LastWrite {
                        name: cube.to_string(),
                        key,
                        copy: copy.clone(),
                        dims: dims.to_vec(),
                        adds: add,
                    });
                }
            }
        }
        Ok(())
    }

    pub fn execute(&mut self, ops: Vec<Op>) -> Result<()> {
        if self.refuse.is_some_and(|which| ops.iter().any(which)) {
            self.refused = true;
            return Err(Error::sign_in_again("A change to users, groups, security or tokens"));
        }
        // (Whatever is staged here may change how the next cell is held.)
        self.last = None;
        let cache_limit = self.db.config.engine.consolidation_cache_entries.max(1);
        let ops = self.db.place_new_cubes(&self.model, ops);
        // On a cluster, a publish is worked out here, on the transaction's
        // model, into the writes and the discard it comes to (see
        // `Database::publish_resolved`).
        let ops = match self.db.config.sharding.role.is_some() {
            true => {
                let (ops, left_out) = self.db.routed(|| super::publish_resolved(&self.model, ops))?;
                super::report_left_out(left_out);
                ops
            }
            false => ops,
        };
        let plain_clears = !self.keep_effects
            && (!self.staged_model || self.ops.iter().all(|o| o.leaves_cells() || o.cell_writes().is_some()))
            && !ops.is_empty()
            && ops
                .iter()
                .all(|o| matches!(o, Op::ClearCube { cube } if !is_attribute_object(cube) && !cube.starts_with('}')));
        if plain_clears {
            // Checked first (none is staged if one fails), then taken.
            let mut cubes = Vec::with_capacity(ops.len());
            for op in &ops {
                let Op::ClearCube { cube } = op else { unreachable!("checked above") };
                let c = self.model.cube(cube)?.clone();
                self.own(&c)?;
                stage(&mut self.model, op, &mut Vec::new(), cache_limit, self.now)?;
                cubes.push(c);
            }
            for c in cubes {
                let key = NameKey::new(c.name());
                self.streamed.remove(&key);
                self.adding.remove(&key);
                self.kept.remove(&key);
                self.ops.retain(|o| !o.cell_writes().is_some_and(|(name, _)| NameKey::new(name) == key));
                self.private.insert(key, (c.clone(), Arc::new(Cube::private_cleared(&c))));
                if !self.cleared.iter().any(|x| Arc::ptr_eq(x, &c)) {
                    self.cleared.push(c);
                }
            }
            *self.read_model.lock() = None;
            return Ok(());
        }
        // Views and subsets, while the transaction holds cell writes only:
        // staged on its model alone, the cells written before and after
        // held as they were. (A process makes the view it then zeroes out:
        // a view made first had the cells written kept as operations and
        // as what they do both: a million of them held 124 MB once staged,
        // 25 MB without the view.)
        // They are logged after the cells and published with them (see
        // `commit`): nothing of the cells depends on them.
        if !self.keep_effects && !ops.is_empty() && ops.iter().all(Op::leaves_cells) {
            let mut scratch = self.model.clone();
            let mut none = Vec::new();
            for op in &ops {
                stage(&mut scratch, op, &mut none, cache_limit, self.now)?;
            }
            debug_assert!(none.is_empty(), "views and subsets do nothing to cells");
            self.model = scratch;
            *self.read_model.lock() = None;
            self.ops.extend(ops);
            return Ok(());
        }
        self.own_written(&ops)?;
        let mut effects = Vec::new();
        // Cell writes leave the model unchanged: validate them in place.
        let cells_only = ops.iter().all(|o| o.cell_writes().is_some_and(|(cube, _)| !is_attribute_object(cube)));
        if !cells_only {
            self.materialize(None);
            self.explicit_clears();
        }
        // Per cube written here: whether it is incremented, and written plainly.
        // (Plain writes with no sums held need none of this: a process
        // writing cell by cell comes through here for every cell.)
        let mut kinds: smallvec::SmallVec<[(NameKey, bool, bool); 2]> = smallvec::SmallVec::new();
        let relevant = !self.adding.is_empty() || ops.iter().any(|o| o.adds());
        for op in ops.iter().filter(|_| relevant) {
            let Some((cube, _)) = op.cell_writes() else { continue };
            let key = NameKey::new(cube);
            let at = match kinds.iter().position(|(k, ..)| *k == key) {
                Some(at) => at,
                None => {
                    kinds.push((key, false, false));
                    kinds.len() - 1
                }
            };
            if op.adds() {
                kinds[at].1 = true;
            } else {
                kinds[at].2 = true;
            }
        }
        for (key, adds, writes) in kinds {
            // Increments are summed (see `adding`) while they are all the
            // transaction does to a cube of the model's cells; with plain
            // writes to it, both are kept as operations, in their order.
            let summed = adds
                && !writes
                && cells_only
                && !self.keep_effects
                && !self.kept.contains(&key)
                && !self.streamed.contains(&key)
                && !key.as_str().starts_with('}');
            if (adds && !summed) || (writes && self.adding.contains_key(&key)) {
                self.materialize(Some(&key));
                self.kept.insert(key);
            }
        }
        if cells_only {
            for op in &ops {
                stage(&mut self.model, op, &mut effects, cache_limit, self.now)?;
            }
        } else {
            if !self.keep_effects {
                // The first change other than a cell write: from here on
                // the effects are kept, those of the cells written so far
                // included.
                let mut so_far = Vec::new();
                for op in &self.ops {
                    if let Op::ClearCube { cube } = op {
                        so_far.push(Effect::Clear { cube: self.model.cube(cube)?.clone() });
                    }
                    if let Some((cube, cells)) = op.cell_writes() {
                        let (written, writes) = validate_writes(&self.model, cube, cells, op.adds())?;
                        so_far.push(cell_effect(written, writes, op.adds()));
                    }
                }
                self.effects = so_far;
                self.keep_effects = true;
            }
            if ops.iter().all(|o| matches!(o, Op::SandboxWrite { .. })) {
                // Writes into sandboxes only: checked whole first, then
                // staged on the model in place (none is staged if one
                // fails). On a copy of the model every write copied the
                // cells the sandbox held of the cube (a sandbox of a
                // million cells: 12 ms a write of one cell); in place they
                // are copied once, at the transaction's first write.
                // Validate before touching `read_model`, then preserve
                // `read_model` when uniquely owned so mixed `CellGet*` /
                // `CellPut*` TI loops do not re-clone `Model` per cell.
                for op in &ops {
                    let Op::SandboxWrite { owner, name, cube, cells } = op else { unreachable!("checked above") };
                    stage::check_sandbox_write(&self.model, owner, name, cube, cells)?;
                }
                crate::sandbox::check_shares(&self.model, &ops)?;
                let mut cached = self.read_model.lock();
                if cached.as_ref().is_some_and(|m| Arc::strong_count(m) > 1) {
                    *cached = None;
                }
                let mut held_sb = Vec::new();
                let mut cached_shared_sandboxes = false;
                if let Some(m) = cached.as_mut() {
                    if let Some(inner) = Arc::get_mut(m) {
                        cached_shared_sandboxes = Arc::ptr_eq(&inner.sandboxes, &self.model.sandboxes);
                        for op in &ops {
                            if let Op::SandboxWrite { owner, name, .. } = op {
                                let k = (NameKey::new(owner), NameKey::new(name));
                                if let Some(sb) = inner.sandboxes.get(&k) {
                                    sb.clear_seen();
                                }
                                if !cached_shared_sandboxes {
                                    if let Some(sb) = Arc::make_mut(&mut inner.sandboxes).shift_remove(&k) {
                                        held_sb.push(k);
                                        drop(sb);
                                    }
                                }
                            }
                        }
                        if cached_shared_sandboxes {
                            inner.sandboxes = Arc::default();
                        }
                    }
                }
                for op in &ops {
                    stage(&mut self.model, op, &mut effects, cache_limit, self.now)?;
                }
                if let Some(m) = cached.as_mut() {
                    if let Some(inner) = Arc::get_mut(m) {
                        if cached_shared_sandboxes {
                            inner.sandboxes = self.model.sandboxes.clone();
                        } else {
                            for k in held_sb {
                                if let Some(sb) = self.model.sandboxes.get(&k) {
                                    Arc::make_mut(&mut inner.sandboxes).insert(k, sb.clone());
                                }
                            }
                        }
                    }
                }
            } else {
                let mut scratch = self.model.clone();
                for op in &ops {
                    stage(&mut scratch, op, &mut effects, cache_limit, self.now)?;
                }
                self.model = scratch;
                *self.read_model.lock() = None;
            }
        }
        Effect::gather_purges(&mut effects);
        self.apply_private(&effects);
        self.staged_model |= ops.iter().any(|o| o.cell_writes().is_none());
        // A cell write joins the one staged before it when both are of the
        // same kind for the same cube: a process writing cell by cell
        // keeps one operation and one effect per run of writes to a cube,
        // not one of each (with their allocations) per cell.
        for effect in effects.into_iter().filter(|_| self.keep_effects) {
            match (self.effects.last_mut(), effect) {
                (Some(Effect::Writes { cube: last, writes: into }), Effect::Writes { cube, writes })
                    if Arc::ptr_eq(last, &cube) =>
                {
                    into.extend(writes)
                }
                (Some(Effect::Increments { cube: last, writes: into }), Effect::Increments { cube, writes })
                    if Arc::ptr_eq(last, &cube) =>
                {
                    into.extend(writes)
                }
                (_, effect) => self.effects.push(effect),
            }
        }
        for op in ops {
            // Increments alone: summed per cell.
            if let Op::IncrementCells { cube, cells } = &op {
                let key = NameKey::new(cube);
                let plain = !self.keep_effects && !is_attribute_object(cube) && !cube.starts_with('}');
                if plain
                    && !self.kept.contains(&key)
                    && !self.streamed.contains(&key)
                    && self.private.contains_key(&key)
                {
                    let sums = self.adding.entry(key).or_default();
                    for cell in cells {
                        // (As validated when staged: a number, or one as text.)
                        let n = match &cell.value {
                            CellValue::Number(n) => *n,
                            CellValue::String(s) => s.trim().parse().unwrap_or(0.0),
                        };
                        sums.add_number(&cell.coords, n);
                    }
                    continue;
                }
            }
            // Plain writes to a cube of the transaction's own: the private
            // overlay holds them.
            if let Op::WriteCells { cube, .. } = &op {
                let key = NameKey::new(cube);
                let plain = !self.keep_effects && !is_attribute_object(cube) && !cube.starts_with('}');
                if plain && !self.kept.contains(&key) && self.private.contains_key(&key) {
                    self.streamed.insert(key);
                    continue;
                }
            }
            match (self.ops.last_mut(), op) {
                (Some(Op::WriteCells { cube: last, cells: into }), Op::WriteCells { cube, cells }) if *last == cube => {
                    into.extend(cells)
                }
                (Some(Op::IncrementCells { cube: last, cells: into }), Op::IncrementCells { cube, cells })
                    if *last == cube =>
                {
                    into.extend(cells)
                }
                (
                    Some(Op::SandboxWrite { owner: lo, name: ln, cube: lc, cells: into }),
                    Op::SandboxWrite { owner, name, cube, cells },
                ) if *lo == owner && *ln == name && *lc == cube => into.extend(cells),
                (_, op) => self.ops.push(op),
            }
        }
        Ok(())
    }

    /// Owns the cubes `ops` write, before they are staged, so their
    /// private copies start from a state no other writer changes
    /// afterwards.
    fn own_written(&mut self, ops: &[Op]) -> Result<()> {
        for op in ops {
            // Increments are relative: they need no ownership.
            let written = match op {
                Op::ClearCube { cube } => Some(cube.as_str()),
                _ => op.cell_writes().filter(|_| !op.adds()).map(|(cube, _)| cube),
            };
            if let Some(cube) = written {
                if let Ok(c) = self.model.cube(cube).cloned() {
                    self.own(&c)?;
                }
            }
            // A publish writes the cubes of the sandbox's changes. (A cube
            // the sandbox comes to change before the commit is not owned:
            // a publish at a revision is then refused, and made again.)
            if let Op::PublishSandbox { owner, name, .. } = op {
                let cubes = self.model.sandbox(owner, name).map(|s| s.cubes()).unwrap_or_default();
                for cube in cubes {
                    if let Ok(c) = self.model.cube(&cube).cloned() {
                        self.own(&c)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// [`Self::execute`] of the operations of a transaction that commits
    /// next with nothing else (`Database::execute`). Publishes of
    /// sandboxes alone, on a database on its own, are not staged here: the
    /// commit works them out on the model as it is then, before it takes
    /// the gate and where anything they depend on changed under it, and
    /// what they come to here was never used. (Each was worked out here
    /// once more for nothing: whether a rule calculates each of its cells
    /// was asked once more than the commit asks it.) The cubes
    /// they write are owned here as before, and what staging them refuses
    /// (a sandbox that is gone or changed since its revision, a lock, a
    /// total, a value a cell cannot take) the commit refuses with the same
    /// error before it takes the gate.
    pub(super) fn execute_to_commit(&mut self, ops: Vec<Op>) -> Result<()> {
        let alone = self.db.config.sharding.role.is_none()
            && self.ops.is_empty()
            && self.refuse.is_none()
            && !ops.is_empty()
            && ops.iter().all(|o| matches!(o, Op::PublishSandbox { .. }));
        if !alone {
            return self.execute(ops);
        }
        self.own_written(&ops)?;
        self.keep_effects = true;
        self.staged_model = true;
        self.unstaged = true;
        self.ops = ops;
        Ok(())
    }

    /// Turns the cell writes held only in private overlays into operations
    /// again (of one cube, or of all): before anything that needs the
    /// writes in their order among the other operations.
    pub(super) fn materialize(&mut self, cube: Option<&NameKey>) {
        let keys: Vec<NameKey> = match cube {
            Some(k) => self.streamed.take(k).into_iter().collect(),
            None => self.streamed.drain().collect(),
        };
        for key in keys {
            if let Some((original, copy)) = self.private.get(&key) {
                // First: nothing else of this cube has been kept so far.
                self.ops.insert(0, Op::WriteCells { cube: original.name().to_string(), cells: copy.overlay_writes() });
            }
        }
        // The sums of increments likewise, after what is kept so far (a
        // write to their cube that follows is kept after them).
        let summed: Vec<NameKey> = match cube {
            Some(k) => self.adding.contains_key(k).then(|| k.clone()).into_iter().collect(),
            None => self.adding.keys().cloned().collect(),
        };
        for key in summed {
            let Some(sums) = self.adding.remove(&key) else { continue };
            if let Some((original, _)) = self.private.get(&key) {
                let cells = sums
                    .numbers()
                    .map(|(k, n)| CellWrite { coords: k.to_vec(), value: CellValue::Number(n) })
                    .collect();
                self.ops.push(Op::IncrementCells { cube: original.name().to_string(), cells });
            }
        }
    }

    /// Turns the clears held aside (see `cleared`) into operations, ahead
    /// of everything staged (what the transaction had written to those
    /// cubes before was dropped when they were cleared). After
    /// `materialize`, which puts overlays first as well.
    pub(super) fn explicit_clears(&mut self) {
        for c in std::mem::take(&mut self.cleared).into_iter().rev() {
            self.ops.insert(0, Op::ClearCube { cube: c.name().to_string() });
        }
    }

    /// Applies staged cell effects to this transaction's private cube
    /// copies, so its own reads see them.
    pub(super) fn apply_private(&mut self, effects: &[Effect]) {
        for e in effects {
            if let Effect::Clear { cube } = e {
                // The transaction reads the cube empty from here on (its
                // own writes so far are cleared with the rest).
                self.private.insert(NameKey::new(cube.name()), (cube.clone(), Arc::new(Cube::private_cleared(cube))));
                *self.read_model.lock() = None;
                continue;
            }
            let (cube, apply): (&Arc<Cube>, &dyn Fn(&Cube)) = match e {
                Effect::Writes { cube, writes } => (cube, &|c: &Cube| c.apply_writes(writes, self.now)),
                Effect::Increments { cube, writes } => (cube, &|c: &Cube| c.apply_increments(writes, self.now)),
                Effect::Purge { cube, pos, dead } => (cube, &|c: &Cube| c.purge(*pos, dead)),
                Effect::Clear { .. } => unreachable!("handled above"),
            };
            let key = NameKey::new(cube.name());
            let stale = self.private.get(&key).is_none_or(|(original, _)| !Arc::ptr_eq(original, cube));
            if stale {
                if matches!(e, Effect::Purge { .. }) {
                    continue;
                }
                self.private.insert(key.clone(), (cube.clone(), Arc::new(Cube::private_copy(cube))));
                *self.read_model.lock() = None;
            }
            if let Some((_, copy)) = self.private.get(&key) {
                apply(copy);
            }
        }
    }

    /// Commits what is staged, as `commit` does, and goes on as a new
    /// transaction: the cubes and names it held are let go, and what it
    /// wrote stays whatever comes after. (If the commit fails, nothing of
    /// it stays, and the transaction is new all the same.)
    ///
    /// What was asked for by name stays held without a gap: the named locks
    /// (`lock_name`) and the cubes locked by name (`lock_cube`) pass to the
    /// new transaction when this one ends, so work that takes turns under
    /// such a lock still does after a commit in its middle. The cubes
    /// owned only because they were written are let go.
    pub fn commit_and_continue(&mut self) -> Result<u64> {
        // The number of the transaction that goes on is known before this
        // one ends (it is whom the locks pass to); the transaction itself
        // is begun after, on the model as the commit leaves it.
        let stand_in = self.db.begin();
        let id = stand_in.id;
        self.heir = Some(id);
        let (named, locked) = (self.named.clone(), self.locked.clone());
        let (refuse, refused) = (self.refuse, self.refused);
        let kept: Vec<Arc<Cube>> =
            self.owned.iter().filter(|c| locked.contains(&NameKey::new(c.name()))).cloned().collect();
        let done = std::mem::replace(self, stand_in).commit();
        let mut next = self.db.begin();
        next.id = id;
        next.named = named;
        (next.refuse, next.refused) = (refuse, refused);
        let wait = Duration::from_secs(self.db.config.engine.lock_wait_seconds.max(1));
        for held in kept {
            // (A cube the commit made anew, with a dimension of its own
            // changed, is asked for again: nobody else has had it yet.)
            let now = next.model.cube(held.name()).ok().cloned();
            let cube = match now {
                Some(now) if !Arc::ptr_eq(&now, &held) => {
                    held.release_owner(id);
                    if now.acquire_owner_watched(id, wait, None, Some(&self.db.waits)).is_err() {
                        continue;
                    }
                    now
                }
                Some(_) => held,
                None => {
                    held.release_owner(id);
                    continue;
                }
            };
            next.locked.push(NameKey::new(cube.name()));
            next.owned.push(cube);
        }
        // The cubes asked for by name at the leaders of their shards on
        // other nodes, passed on there as this one ended (see `Drop`).
        let passed: Vec<(String, u32)> = {
            let elsewhere = self.db.owned_elsewhere.lock();
            elsewhere.iter().filter(|(tx, _, _)| *tx == id).map(|(_, c, s)| (c.clone(), *s)).collect()
        };
        for (name, shard) in passed {
            match next.model.cube(&name).ok().filter(|c| c.shard() == shard) {
                Some(c) => {
                    next.locked.push(NameKey::new(c.name()));
                    next.owned_remote.push(c.clone());
                }
                None => {
                    self.db.owned_elsewhere.lock().retain(|(tx, c, _)| !(*tx == id && *c == name));
                    if let Some(r) = self.db.remote.read().clone() {
                        let _ = r.unlock_cube(self.db.name(), shard, &name, id);
                    }
                }
            }
        }
        // (The stand-in holds nothing: it ends here.)
        *self = next;
        done
    }

    /// Logs all staged operations as one catalog record and publishes them.
    pub fn commit(mut self) -> Result<u64> {
        if self.ops.is_empty() && self.streamed.is_empty() && self.adding.is_empty() && self.cleared.is_empty() {
            return Ok(self.db.wal.last_lsn());
        }
        self.db.refuse_if_broken()?;
        // Dimensions with sort settings are sorted once their structure changed.
        let sorts = sort_ops(&self.model, &self.ops);
        if !sorts.is_empty() {
            self.execute(sorts)?;
        }
        let db = self.db;
        let sandbox_writes_only = !self.ops.is_empty()
            && self.streamed.is_empty()
            && self.adding.is_empty()
            && self.cleared.is_empty()
            && self.ops.iter().all(|o| matches!(o, Op::SandboxWrite { .. }));
        if db.config.sharding.role.is_none() && sandbox_writes_only {
            // Writes into sandboxes only: into them in place, checked
            // again against the model as it is, with their addresses
            // followed onto it from the model they were staged on (ids of
            // the transaction's model: no operation of it changed one).
            let base = self.base.clone();
            return db.execute_sandbox_writes_staged(std::mem::take(&mut self.ops), Some(&base));
        }
        if db.config.sharding.role.is_some() {
            // On a cluster the staged changes commit through consensus (and
            // are applied by every node's state machine).
            self.materialize(None);
            self.explicit_clears();
            let cache_limit = db.config.engine.consolidation_cache_entries.max(1);
            let ops = for_cluster(&self.base, std::mem::take(&mut self.ops), cache_limit, self.now)?;
            let model = std::mem::take(&mut self.model);
            // The cubes it owns, as the database has them (not those it
            // makes: nobody else has had them).
            let committed = db.model();
            let owns = self
                .owned
                .iter()
                .chain(&self.owned_remote)
                .filter(|c| committed.cube(c.name()).is_ok())
                .map(|c| c.name().to_string())
                .collect();
            return db.commit_staged_on_cluster(&model, ops, Holder { tx: self.id, owns });
        }
        // Only cell writes and no model change since the transaction began:
        // the model stays as it is, so model changes are only held off
        // (shared gate) while the cells are logged and applied.
        // (`}ClientProperties` writes also change users: they commit as model changes.)
        // Views and subsets beside them (see `execute`) are a model change
        // the cells do not depend on: the gate is held alone until the model
        // with them is published, and shared while the cells go in.
        let cells_only = self.ops.iter().all(|o| {
            o.leaves_cells()
                || o.cell_writes().is_some_and(|(cube, _)| {
                    !is_attribute_object(cube) && NameKey::new(cube) != NameKey::new(crate::security::CLIENT_PROPERTIES)
                })
        });
        if cells_only {
            let views = self.ops.iter().any(Op::leaves_cells);
            // The writes held in private overlays, taken out of them.
            let streamed: Vec<(Arc<Cube>, crate::store::Overlay)> = self
                .streamed
                .drain()
                .filter_map(|key| {
                    self.private.get(&key).map(|(original, copy)| (original.clone(), copy.take_overlay()))
                })
                .collect();
            // The sums of increments, with the cubes they are for.
            let added: Vec<(Arc<Cube>, crate::store::Overlay)> = std::mem::take(&mut self.adding)
                .into_iter()
                .filter_map(|(key, sums)| self.private.get(&key).map(|(original, _)| (original.clone(), sums)))
                .collect();
            let cells: usize = streamed.iter().chain(&added).map(|(_, cells)| cells.len()).sum();
            let log_old = db.config.engine.log_old_values;
            let spill = cells >= SPILL_CELLS.load(Ordering::Relaxed).max(1);
            // Too many for one record (a record holds 1 GB): into a file of
            // their own first, which the record then names. Written and
            // synced before the gate and the cubes' commit locks are taken
            // (under them, a million cells beside a view held off every
            // writer of the database while they went to disk, and without a
            // view the writers and paused readers of the cubes), unless what
            // the cells held goes beside them (`Engine.LogOldValues`): that
            // is read under the locks.
            let mut spilled = match spill && !log_old {
                true => Some(spill_cells(db, self.id, &streamed, &added, false)?),
                false => None,
            };
            let (shared, alone) = match views {
                false => (Some(crate::cancel::read(&db.gate, || "the database's model changes to end".into())), None),
                true => (None, Some(crate::cancel::write(&db.gate, || "the database's writers to end".into()))),
            };
            db.refuse_if_broken()?;
            let current = db.model();
            if self.cells_stand_in(&current) {
                // The views and subsets staged again on the model as it is
                // (the same one, unless what changed meanwhile is nothing
                // the cells depend on).
                let published = match views {
                    false => None,
                    true => {
                        let cache_limit = db.config.engine.consolidation_cache_entries.max(1);
                        let mut next = (*current).clone();
                        for op in self.ops.iter().filter(|o| o.leaves_cells()) {
                            stage(&mut next, op, &mut Vec::new(), cache_limit, self.now)?;
                        }
                        next.generation = current.generation + 1;
                        Some(next)
                    }
                };
                let effects = std::mem::take(&mut self.effects);
                let mut written: Vec<Arc<Cube>> = if self.keep_effects {
                    effects.iter().map(|e| e.cube().clone()).collect()
                } else {
                    self.ops
                        .iter()
                        .filter_map(|o| o.cell_writes().and_then(|(cube, _)| self.model.cube(cube).ok().cloned()))
                        .collect()
                };
                written.extend(streamed.iter().map(|(cube, _)| cube.clone()));
                written.extend(added.iter().map(|(cube, _)| cube.clone()));
                // Cleared cubes: emptied ahead of the cells, in the log and here.
                let cleared = std::mem::take(&mut self.cleared);
                let clears: Vec<Op> = cleared.iter().map(|c| Op::ClearCube { cube: c.name().to_string() }).collect();
                written.extend(cleared.iter().cloned());
                written.sort_by_key(|c| NameKey::new(c.name()));
                written.dedup_by(|a, b| Arc::ptr_eq(a, b));
                // Logged and applied under the written cubes' commit locks:
                // snapshots see all of the transaction or none of it.
                let paused: Vec<_> = written
                    .iter()
                    .map(|c| crate::cancel::lock(&c.commit, || format!("the writers of cube '{}'", c.name())))
                    .collect();
                // What the cells held, read under the locks
                // (`Engine.LogOldValues`): of the operations, and of the
                // overlays (in the record, or in each frame of a file of
                // spilled cells beside the cells it is of).
                let old = db.old_values(&db.model(), &self.ops);
                self.ops.extend(old);
                let lsn = if spill {
                    let file = match spilled.take() {
                        Some(file) => file,
                        None => spill_cells(db, self.id, &streamed, &added, log_old)?,
                    };
                    let name = file.name().to_string();
                    self.ops.insert(0, Op::SpilledCells { file: name, cells: cells as u64 });
                    for op in clears.iter().rev() {
                        self.ops.insert(0, op.clone());
                    }
                    let lsn = db.wal.append_deferred(&self.ops, 0)?;
                    db.spills.lock().push((lsn, file.keep()));
                    lsn
                } else {
                    let overlays: Vec<(&str, &crate::store::Overlay)> =
                        streamed.iter().map(|(cube, cells)| (cube.name(), cells)).collect();
                    let adds: Vec<(&str, &crate::store::Overlay)> =
                        added.iter().map(|(cube, cells)| (cube.name(), cells)).collect();
                    // (Read as the record is encoded: a list of them, a
                    // coordinate list each, was made beside the overlay.)
                    let old: Vec<(&Cube, &crate::store::Overlay)> = match log_old {
                        true => streamed.iter().chain(&added).map(|(cube, cells)| (&**cube, cells)).collect(),
                        false => Vec::new(),
                    };
                    db.wal.append_deferred_from(
                        &crate::ops::TxOps {
                            clears: &clears,
                            overlays: &overlays,
                            adds: &adds,
                            ops: &self.ops,
                            old: &old,
                        },
                        0,
                    )?
                };
                let now = self.now;
                // (One across every cube the commit writes.)
                let applying = crate::cube::Applying::begin();
                // (Published from before the cells are in, with the gate
                // shared from there, as a model change publishes its own.)
                if let Some(next) = published {
                    db.publish(next);
                }
                let gate = match (shared, alone) {
                    (Some(shared), _) => shared,
                    (None, Some(alone)) => parking_lot::RwLockWriteGuard::downgrade(alone),
                    (None, None) => unreachable!("the gate is held one way or the other"),
                };
                for cube in cleared {
                    Effect::Clear { cube }.apply(now, &db.shards);
                }
                // The overlays' cells first (as logged), a part at a time.
                let both = streamed.into_iter().map(|s| (s, false)).chain(added.into_iter().map(|s| (s, true)));
                for ((cube, cells), adds) in both {
                    let mut cells = cells.into_cells();
                    loop {
                        let part: Writes = cells.by_ref().take(COMMIT_PART_CELLS).collect();
                        if part.is_empty() {
                            break;
                        }
                        cell_effect(cube.clone(), part, adds).apply(now, &db.shards);
                    }
                }
                let mut failed = None;
                if self.keep_effects {
                    Effect::apply_all(effects, now, &db.shards);
                } else {
                    // Worked out from the operations, a part at a time. (They
                    // were validated against this same model when staged.)
                    for op in &self.ops {
                        let Some((cube, cells)) = op.cell_writes() else { continue };
                        for part in cells.chunks(COMMIT_PART_CELLS) {
                            match validate_writes(&self.model, cube, part, op.adds()) {
                                Ok((written, writes)) => cell_effect(written, writes, op.adds()).apply(now, &db.shards),
                                // The log holds cells the memory does not: the
                                // database takes no more writes until a restart
                                // replays its log (architecture A12).
                                Err(e) => {
                                    failed = Some(db.break_down(&format!(
                                        "cells of cube '{cube}' staged and logged at {lsn} could not be applied: {e}"
                                    )))
                                }
                            }
                        }
                    }
                }
                drop(applying);
                drop(paused);
                if cells >= SETTLE_CELLS {
                    written.iter().for_each(|c| c.settle());
                }
                drop(gate);
                db.notify_catalog();
                // On disk before it is acknowledged, with the locks released.
                db.wal.wait_durable(lsn)?;
                if views {
                    audit_model_changes(db, &self.ops, now);
                }
                return match failed {
                    Some(e) => Err(e),
                    None => Ok(lsn),
                };
            }
            // Staged again from the operations below: the cells taken out
            // of the overlays go back among them, as `materialize` puts
            // them (a file they were spilled to is removed).
            drop(spilled);
            for (cube, cells) in streamed {
                self.ops.insert(0, Op::WriteCells { cube: cube.name().to_string(), cells: overlay_writes(&cells) });
            }
            for (cube, cells) in added {
                self.ops.push(Op::IncrementCells { cube: cube.name().to_string(), cells: overlay_writes(&cells) });
            }
        }
        // (From here the writes are staged again from the operations.)
        RESTAGED.fetch_add(1, Ordering::Relaxed);
        self.materialize(None);
        self.explicit_clears();
        let cache_limit = db.config.engine.consolidation_cache_entries.max(1);
        // The cell addresses of the operations are element ids of the model
        // they were staged on. Ids are places in a dimension's pool: an
        // element this transaction added and one another writer added
        // meanwhile may have the same id, and an element deleted meanwhile
        // has none. Each address is followed to the element it meant, by
        // name, on the model the operations are staged on again (see
        // `follow`); a cell of an element that is gone is left out, as the
        // delete would have purged it had the transaction committed first.
        // (Worked out only when the operations are staged again.)
        let mut then: Option<Vec<Then>> = None;
        // What the publishes among the operations left out for a rule, said
        // once the commit is done (as the last staging decided it).
        let left_out = std::cell::RefCell::new(Vec::new());
        let restage = |current: &Model, ops: &[Op], then: Option<&[Then]>, now: u64| -> Result<Restaged> {
            left_out.borrow_mut().clear();
            let mut model = current.clone();
            let mut effects = Vec::new();
            let mut followed = Vec::new();
            for (i, op) in ops.iter().enumerate() {
                let dims = match then.map_or(&Then::Plain, |then| &then[i]) {
                    Then::Plain => None,
                    Then::Dims(dims) => Some(dims),
                    Then::Lost => {
                        return Err(Error::invalid(
                            "the transaction's cell addresses could not be followed onto the model as others \
                             changed it: nothing of it is committed",
                        ))
                    }
                };
                // A publish, worked out here (as it commits: see below)
                // into the writes and the discard it comes to, which are
                // what is logged.
                if let Op::PublishSandbox { owner, name, at_revision } = op {
                    let (resolved, lines) = super::stage::publish_ops(&model, owner, name, *at_revision)?;
                    for op in &resolved {
                        stage(&mut model, op, &mut effects, cache_limit, now)?;
                    }
                    left_out.borrow_mut().extend(lines);
                    followed.push((i, resolved));
                    continue;
                }
                match dims.map_or(Followed::Same, |dims| follow(op, dims, &model)) {
                    Followed::Same => stage(&mut model, op, &mut effects, cache_limit, now)?,
                    Followed::Changed(op) => {
                        stage(&mut model, &op, &mut effects, cache_limit, now)?;
                        followed.push((i, vec![*op]));
                    }
                    Followed::Gone => followed.push((i, Vec::new())),
                }
            }
            Ok((model, effects, followed))
        };
        // Other model changes were committed meanwhile: this transaction's
        // operations are applied again on top of them, before the gate is
        // taken. (Under it, the copy of the model and the staging of a large
        // dimension edit held off every writer of the database for as long
        // as they took: architecture A10. The gate is held for the log
        // record, the cells and the swap.)
        // What was written into sandboxes is written into them in place,
        // outside model changes: operations that copied a sandbox's contents
        // when they were staged are staged again if a sandbox was written
        // since (the count is read before the copy is made).
        let copies = self.ops.iter().any(super::stage::copies_sandbox_contents);
        // A publish leaves out the cells a rule calculates as it commits,
        // on the data the commit lands on (where no cell is written and no
        // sandbox changes: under the gate). It is worked out before the
        // gate, with what that depends on (`publish_inputs`, taken first),
        // and that is kept under the gate where none of it has changed
        // since; otherwise, or where that cannot be known (rules that read
        // the clock, a model change in the transaction), it is worked out
        // again under the gate. (Worked out under the gate alone, a publish
        // of 200,000 cells held off every writer of the database for as
        // long as it took.)
        let publishes = self.ops.iter().any(|o| matches!(o, Op::PublishSandbox { .. }));
        let (gate, current, (mut model, effects, followed)) = loop {
            let mut ahead: Option<(u64, u64, Restaged, Option<Vec<u64>>)> = None;
            {
                let writes = db.sandbox_writes();
                let current = db.model();
                let stale = copies && writes != self.sandbox_writes;
                if !(current.generation == self.base_generation && self.keep_effects) || stale || publishes {
                    let moved = current.generation != self.base_generation;
                    let then =
                        moved.then(|| then.get_or_insert_with(|| self.staged_dimensions(cache_limit)).as_slice());
                    let inputs = publishes.then(|| super::publish::publish_inputs(&current, &self.ops)).flatten();
                    match restage(&current, &self.ops, then, self.now) {
                        Ok(restaged) => ahead = Some((current.generation, writes, restaged, inputs)),
                        // (Decided under the gate, on the data as it is
                        // then: a lock may have gone meanwhile.)
                        Err(_) if publishes && !self.unstaged => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            #[cfg(test)]
            if let Some(meanwhile) = BEFORE_GATE.with(|h| h.borrow_mut().take()) {
                meanwhile(db);
            }
            let gate = crate::cancel::write(&db.gate, || "the database's writers to end".into());
            db.refuse_if_broken()?;
            let current = db.model();
            // (Under the gate, no sandbox is written.)
            let writes = db.sandbox_writes();
            let fresh = |staged_at: u64| !copies || staged_at == writes;
            // (A publish's inputs as they are now, under the gate, against
            // those it was worked out with.)
            let unchanged = |inputs: &Option<Vec<u64>>| {
                !publishes || inputs.is_some() && *inputs == super::publish::publish_inputs(&current, &self.ops)
            };
            let restaged = match ahead {
                Some((generation, at, restaged, inputs))
                    if generation == current.generation && fresh(at) && unchanged(&inputs) =>
                {
                    #[cfg(test)]
                    if publishes {
                        PUBLISHES_KEPT.with(|n| n.set(n.get() + 1));
                    }
                    restaged
                }
                None if current.generation == self.base_generation
                    && self.keep_effects
                    && fresh(self.sandbox_writes)
                    && !publishes =>
                {
                    (std::mem::take(&mut self.model), std::mem::take(&mut self.effects), Vec::new())
                }
                // (The model moved again while that was done: under the
                // gate, where it moves no more.)
                _ => {
                    let moved = current.generation != self.base_generation;
                    if moved && then.is_none() {
                        // What the addresses meant is worked out from the
                        // operations and the model the transaction began
                        // on alone: outside the gate (it stages the model
                        // changes once more), and then round again. (Under
                        // it, it held off every writer of the database.)
                        drop(gate);
                        then = Some(self.staged_dimensions(cache_limit));
                        continue;
                    }
                    restage(&current, &self.ops, then.as_deref().filter(|_| moved), self.now)?
                }
            };
            break (gate, current, restaged);
        };
        // Logged as staged: with the addresses followed to their elements,
        // and a publish as the writes and the discard it came to.
        for (i, ops) in followed.into_iter().rev() {
            self.ops.splice(i..=i, ops);
        }
        // Written here, under the gate; made durable after the gate is
        // released, so the writers held off by a model change wait for its
        // record to be written, not for the disk. (Shard records are tagged
        // with catalog LSNs: a cell write waits for the catalog record it is
        // tagged with before it is logged.)
        // What the cells held (`Engine.LogOldValues`): under the gate, no
        // cube is written.
        let old = db.old_values(&current, &self.ops);
        self.ops.extend(old);
        let lsn = db.wal.append_deferred(&self.ops, 0)?;
        model.generation = current.generation + 1;
        let now = self.now;
        // Applied under the written cubes' commit locks (in name order), so a
        // query reading them with writers paused sees all or nothing. The
        // locks are taken under the gate alone, the model published, and the
        // cells applied with the gate shared: writers of other cubes go on
        // with the new model meanwhile, and those of these cubes (and the
        // queries reading them) wait for the locks. (The gate was held alone
        // for the cells too, and a process that changed a dimension and
        // wrote a million cells held off every writer of the database while
        // they went in: architecture A10.)
        let mut written: Vec<Arc<Cube>> = effects.iter().map(|e| e.cube().clone()).collect();
        written.sort_by_key(|c| NameKey::new(c.name()));
        written.dedup_by(|a, b| Arc::ptr_eq(a, b));
        let paused: Vec<_> = written
            .iter()
            .map(|c| crate::cancel::lock(&c.commit, || format!("the writers of cube '{}'", c.name())))
            .collect();
        // (Applying from before the model is published: a query taking the
        // new model meanwhile waits for the cells too.)
        let applying = crate::cube::Applying::begin();
        db.publish(model);
        // (Shared until the cells are in: a checkpoint, which takes the gate
        // alone, finds them all.)
        let gate = parking_lot::RwLockWriteGuard::downgrade(gate);
        Effect::apply_all(effects, now, &db.shards);
        drop(applying);
        drop(paused);
        drop(gate);
        db.notify_catalog();
        db.wal.wait_durable(lsn)?;
        audit_model_changes(db, &self.ops, now);
        super::report_left_out(left_out.take());
        Ok(lsn)
    }
}

/// The audit log's entries of a committed model change (`Engine.AuditLog`).
fn audit_model_changes(db: &Database, ops: &[Op], now: u64) {
    if !db.config.engine.audit_log {
        return;
    }
    let user = crate::audit::actor();
    let entries: Vec<crate::audit::AuditEntry> = grouped_ops(ops)
        .into_iter()
        .map(|(object_type, object_name, description)| crate::audit::AuditEntry {
            id: 0,
            time: now,
            user: user.clone(),
            description,
            object_type: object_type.to_string(),
            object_name,
            hash: String::new(),
        })
        .collect();
    db.audit.append(entries);
}

/// Commits that staged their operations again as a model change does
/// (counted for the tests).
pub(super) static RESTAGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    /// Run once by a publish of this thread on a cluster once it has been
    /// worked out, before it is sent (the tests: a rule's condition changed
    /// in that moment).
    pub(super) static PUBLISH_RESOLVED: std::cell::RefCell<Option<Box<dyn FnOnce(&Database)>>> =
        const { std::cell::RefCell::new(None) };
    /// Run once by a commit of this thread just before it takes the gate
    /// alone (the tests: a model change committed in that moment).
    pub(super) static BEFORE_GATE: std::cell::RefCell<Option<Box<dyn FnOnce(&Database)>>> =
        const { std::cell::RefCell::new(None) };
    /// Run once by a commit of this thread once it has written and synced
    /// a file of spilled cells (the tests: which locks it holds then).
    pub(super) static SPILLED: std::cell::RefCell<Option<Box<dyn FnOnce(&Database)>>> =
        const { std::cell::RefCell::new(None) };
    /// Publishes of this thread whose writes, worked out before the gate,
    /// were kept under it (see `publish_inputs`).
    pub(super) static PUBLISHES_KEPT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Times this thread worked out what a publish comes to
    /// (`stage::publish_ops`).
    pub(crate) static PUBLISHES_WORKED_OUT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Times this thread worked out what a transaction's addresses meant
    /// while it held the gate alone.
    pub(super) static STAGED_UNDER_GATE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// A model staged again, what it does to the cells, and the operations
/// whose cell addresses were followed to other ids (by their place among
/// the operations; `None`: left out, every element it addressed is gone).
/// The model staged again, its effects, and the operations logged in place
/// of some (by position: none where an operation is gone).
type Restaged = (Model, Vec<Effect>, Vec<(usize, Vec<Op>)>);

/// What an operation's cell addresses meant when it was staged.
enum Then {
    /// It has none.
    Plain,
    /// Ids of these dimensions of its cube (in the cube's order).
    Dims(Vec<Arc<Dimension>>),
    /// Not known: the transaction's operations could not be staged again
    /// on the model it began on.
    Lost,
}

/// An operation whose cell addresses were followed onto another model.
pub(super) enum Followed {
    /// Every address means the same ids there.
    Same,
    /// With the ids there (cells of elements that are gone left out).
    Changed(Box<Op>),
    /// It addresses an element that is gone, and nothing else is left.
    Gone,
}

/// The cube of an operation that carries cell addresses (element ids):
/// cell writes, increments, writes into sandboxes, annotations and holds.
pub(super) fn addresses(op: &Op) -> Option<&str> {
    match op {
        Op::WriteCells { cube, .. }
        | Op::IncrementCells { cube, .. }
        | Op::SandboxWrite { cube, .. }
        | Op::SetHolds { cube, .. } => Some(cube),
        Op::SetAnnotation { annotation } => Some(&annotation.cube),
        _ => None,
    }
}

/// Follows an operation's cell addresses, ids of `then` (its cube's
/// dimensions as they were when it was staged), to the elements they
/// meant in `now` (see [`Dimension::element_as_in`]). A cell of an element
/// `now` does not have is left out (a hold of one too); an annotation of
/// one is gone. Ids `then` did not have stay as they are (staging says
/// what is wrong).
pub(super) fn follow(op: &Op, then: &[Arc<Dimension>], now: &Model) -> Followed {
    let Some(cube) = addresses(op) else { return Followed::Same };
    let Some(dims) = now.cube(cube).ok().and_then(|c| now.cube_dimensions(c).ok()) else { return Followed::Same };
    if dims.len() != then.len() {
        return Followed::Same;
    }
    let moved: Vec<usize> = (0..dims.len()).filter(|&i| !Arc::ptr_eq(&dims[i], &then[i])).collect();
    if moved.is_empty() {
        return Followed::Same;
    }
    // (Each id once: a load writes the same elements again and again.)
    let mut seen: Vec<HashMap<ElementId, Option<ElementId>>> = vec![HashMap::new(); moved.len()];
    // `None`: an element is gone; else the address there, if it differs.
    let map = |coords: &[ElementId]| -> Option<Option<Vec<ElementId>>> {
        let mut out: Option<Vec<ElementId>> = None;
        for (k, &i) in moved.iter().enumerate() {
            let Some(&id) = coords.get(i) else { continue };
            if then[i].element(id).is_none() {
                continue;
            }
            let now_id = *seen[k].entry(id).or_insert_with(|| dims[i].element_as_in(&then[i], id));
            let now_id = now_id?;
            if now_id != id {
                out.get_or_insert_with(|| coords.to_vec())[i] = now_id;
            }
        }
        Some(out)
    };
    remap(op, map)
}

/// An operation with each cell address mapped by `map`: `None`, the cell
/// is left out (an annotation is gone); `Some(None)`, it stays as it is;
/// `Some(Some(coords))`, it moves there.
fn remap(op: &Op, mut map: impl FnMut(&[ElementId]) -> Option<Option<Vec<ElementId>>>) -> Followed {
    let Some(cube) = addresses(op) else { return Followed::Same };
    if let Op::SetAnnotation { annotation } = op {
        return match map(&annotation.coords) {
            None => Followed::Gone,
            Some(None) => Followed::Same,
            Some(Some(coords)) => {
                let mut annotation = annotation.clone();
                annotation.coords = coords;
                Followed::Changed(Box::new(Op::SetAnnotation { annotation }))
            }
        };
    }
    if let Op::SetHolds { user, cube, change } = op {
        // (A hold of an element that is gone holds nothing.)
        let mut out: Option<Vec<Vec<ElementId>>> = None;
        for (at, cell) in change.cells.iter().enumerate() {
            match map(cell) {
                Some(None) => {
                    if let Some(out) = out.as_mut() {
                        out.push(cell.clone());
                    }
                }
                to => out.get_or_insert_with(|| change.cells[..at].to_vec()).extend(to.flatten()),
            }
        }
        let Some(cells) = out else { return Followed::Same };
        if cells.is_empty() {
            return Followed::Gone;
        }
        let change = crate::spread::HoldChange { action: change.action, cells };
        return Followed::Changed(Box::new(Op::SetHolds { user: user.clone(), cube: cube.clone(), change }));
    }
    let cells = match op {
        Op::WriteCells { cells, .. } | Op::IncrementCells { cells, .. } | Op::SandboxWrite { cells, .. } => cells,
        _ => return Followed::Same,
    };
    // Copied from the first cell that changes.
    let mut out: Option<Vec<CellWrite>> = None;
    for (at, cell) in cells.iter().enumerate() {
        let to = match map(&cell.coords) {
            Some(None) => {
                if let Some(out) = out.as_mut() {
                    out.push(cell.clone());
                }
                continue;
            }
            Some(Some(coords)) => Some(CellWrite { coords, value: cell.value.clone() }),
            None => None,
        };
        let out = out.get_or_insert_with(|| cells[..at].to_vec());
        out.extend(to);
    }
    let Some(cells) = out else { return Followed::Same };
    if cells.is_empty() {
        return Followed::Gone;
    }
    Followed::Changed(Box::new(match op {
        Op::SandboxWrite { owner, name, cube, .. } => {
            Op::SandboxWrite { owner: owner.clone(), name: name.clone(), cube: cube.clone(), cells }
        }
        _ => op.with_cells(cube.to_string(), cells),
    }))
}

/// Calls `f` with each cell address of an operation that carries them.
fn each_address(op: &Op, mut f: impl FnMut(&[ElementId])) {
    match op {
        Op::WriteCells { cells, .. } | Op::IncrementCells { cells, .. } | Op::SandboxWrite { cells, .. } => {
            cells.iter().for_each(|c| f(&c.coords))
        }
        Op::SetAnnotation { annotation } => f(&annotation.coords),
        Op::SetHolds { change, .. } => change.cells.iter().for_each(|c| f(c)),
        _ => {}
    }
}

/// Per dimension of an operation's cube (`dims`, as the operation is
/// staged), each element its cell addresses name, once: what
/// [`follow_meant`] follows them by. (Ids the dimension does not have are
/// left as they are, as [`follow`] leaves them.)
fn meant(op: &Op, dims: &[Arc<Dimension>]) -> Vec<Vec<AddressedElement>> {
    let mut seen: Vec<rustc_hash::FxHashSet<ElementId>> = vec![Default::default(); dims.len()];
    let mut out: Vec<Vec<AddressedElement>> = vec![Vec::new(); dims.len()];
    each_address(op, |coords| {
        for (k, (&id, d)) in coords.iter().zip(dims).enumerate() {
            if !seen[k].insert(id) {
                continue;
            }
            if let Some(e) = d.element(id) {
                out[k].push(AddressedElement {
                    id,
                    name: e.name.to_string(),
                    element_type: e.etype,
                    hierarchy: e.hierarchy.as_ref().map(|h| h.as_str().to_string()),
                });
            }
        }
    });
    out
}

#[cfg(test)]
thread_local! {
    /// Elements of cell addresses this thread named for a cluster's
    /// catalog, and followed by those names (the tests: they are as many
    /// as the cells, whatever the number of operations).
    pub(super) static ADDRESSES_NAMED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Whether [`for_cluster`] on this thread finds its operations cannot
    /// be staged again on the model their transaction began on (the tests).
    pub(super) static FOR_CLUSTER_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`follow`] for an operation sent with what its ids meant where it was
/// staged (see [`Op::Addressed`]) in place of the dimensions themselves:
/// each id is followed by its element's name, type and hierarchy, as
/// [`Dimension::element_as_in`] follows it, to the same ids.
pub(super) fn follow_meant(op: &Op, meant: &[Vec<AddressedElement>], now: &Model) -> Followed {
    let Some(cube) = addresses(op) else { return Followed::Same };
    let Some(dims) = now.cube(cube).ok().and_then(|c| now.cube_dimensions(c).ok()) else { return Followed::Same };
    if dims.len() != meant.len() {
        return Followed::Same;
    }
    #[cfg(test)]
    ADDRESSES_NAMED.with(|n| n.set(n.get() + meant.iter().map(|m| m.len() as u64).sum::<u64>()));
    // Per dimension, each id named and its id now (`None`: gone).
    let there: Vec<rustc_hash::FxHashMap<ElementId, Option<ElementId>>> = meant
        .iter()
        .zip(&dims)
        .map(|(named, d)| {
            named
                .iter()
                .map(|e| {
                    let h = e.hierarchy.as_deref().map(NameKey::new);
                    (e.id, d.element_like(e.id, &e.name, e.element_type, h.as_ref()))
                })
                .collect()
        })
        .collect();
    if there.iter().all(|m| m.iter().all(|(id, now)| *now == Some(*id))) {
        return Followed::Same;
    }
    let map = |coords: &[ElementId]| -> Option<Option<Vec<ElementId>>> {
        let mut out: Option<Vec<ElementId>> = None;
        for (i, there) in there.iter().enumerate() {
            let Some(id) = coords.get(i) else { continue };
            let Some(&now_id) = there.get(id) else { continue };
            let now_id = now_id?;
            if now_id != *id {
                out.get_or_insert_with(|| coords.to_vec())[i] = now_id;
            }
        }
        Some(out)
    };
    remap(op, map)
}

/// An operation as it is staged and logged: one sent with what its ids
/// meant (see [`Op::Addressed`]) with its addresses followed onto `model`
/// (`None`: every element it addressed is gone), any other as it is.
pub(super) fn followed_on<'a>(model: &Model, op: &'a Op) -> Option<std::borrow::Cow<'a, Op>> {
    use std::borrow::Cow;
    match op {
        Op::Addressed { meant, op } => match follow_meant(op, meant, model) {
            Followed::Same => Some(Cow::Borrowed(&**op)),
            Followed::Changed(op) => Some(Cow::Owned(*op)),
            Followed::Gone => None,
        },
        op => Some(Cow::Borrowed(op)),
    }
}

/// A transaction's operations as its commit on a cluster sends them, in
/// their order, so that the catalog, staging them on its model as it is,
/// ends where the commit of the same operations on one node ends.
///
/// - Those of them bound for the catalog with cell addresses (writes of
///   attribute and control cubes, writes into sandboxes, annotations,
///   holds) go with what their ids meant where they were staged (see
///   [`Op::Addressed`]): the catalog follows them by name as it stages
///   them, at their place among the rest, as a commit on one node follows
///   them (see [`follow`]). (The catalog gives an element the transaction
///   added its id on its own model, where another writer's element added
///   meanwhile may have the id the transaction's model gave: the attribute
///   value of a run's new element landed on the other one.)
/// - Cell writes of data cubes go to their shards by element names once
///   the catalog has committed (see `commit_staged_on_cluster`): the cells
///   the transaction's later operations purged, staged in order on the
///   model it began on, are left out here, and a write whose cube a later
///   operation deleted (or made again) is dropped, as the commit on one
///   node purges them. (Named on the model as the transaction left it, a
///   cell of an element it deleted and added again landed on the element
///   added again.)
///
/// One walk of the operations: what they cost is the number of operations
/// and cells. If an operation cannot be staged again on the model the
/// transaction began on, what their ids meant is not known: nothing of it
/// is committed, as on one node (sent as they were, the ids of the
/// transaction's model landed on whatever elements have them now).
fn for_cluster(base: &Model, ops: Vec<Op>, cache_limit: usize, now: u64) -> Result<Vec<Op>> {
    if !ops.iter().any(|op| addresses(op).is_some()) {
        return Ok(ops);
    }
    let mut model = base.clone();
    let mut effects: Vec<Effect> = Vec::new();
    // Data cube writes: their place, their cube there, and the effects
    // staged before them.
    let mut data: Vec<(usize, Arc<Cube>, usize)> = Vec::new();
    let mut meant_at: Vec<(usize, Vec<Vec<AddressedElement>>)> = Vec::new();
    for (at, op) in ops.iter().enumerate() {
        if let Some(cube) = addresses(op) {
            if let Ok(c) = model.cube(cube).cloned() {
                if super::twophase::is_data(op) {
                    data.push((at, c, effects.len()));
                    // (A data cube's cells change nothing the operations
                    // after them go by.)
                    continue;
                }
                if let Ok(dims) = model.cube_dimensions(&c) {
                    meant_at.push((at, meant(op, &dims)));
                }
            }
        }
        let failed = stage(&mut model, op, &mut effects, cache_limit, now).is_err();
        #[cfg(test)]
        let failed = failed || FOR_CLUSTER_FAILS.with(|f| f.get());
        if failed {
            return Err(Error::invalid(
                "the transaction's cell addresses could not be followed onto the model as others changed it: \
                 nothing of it is committed",
            ));
        }
    }
    #[cfg(test)]
    ADDRESSES_NAMED
        .with(|n| n.set(n.get() + meant_at.iter().flat_map(|(_, m)| m).map(|m| m.len() as u64).sum::<u64>()));
    // What the effects after each write did to its cube: per cube and
    // position, the last purge of each element; per cube, the last clear.
    let ptr = |c: &Arc<Cube>| Arc::as_ptr(c) as usize;
    let written: rustc_hash::FxHashSet<usize> = data.iter().map(|(_, c, _)| ptr(c)).collect();
    let mut purged: rustc_hash::FxHashMap<(usize, usize), rustc_hash::FxHashMap<ElementId, usize>> = Default::default();
    let mut cleared: rustc_hash::FxHashMap<usize, usize> = Default::default();
    for (i, e) in effects.iter().enumerate() {
        match e {
            Effect::Purge { cube, pos, dead } if written.contains(&ptr(cube)) => {
                let last = purged.entry((ptr(cube), *pos)).or_default();
                dead.iter().for_each(|&id| {
                    last.insert(id, i);
                });
            }
            Effect::Clear { cube } if written.contains(&ptr(cube)) => {
                cleared.insert(ptr(cube), i);
            }
            _ => {}
        }
    }
    let mut data = data.into_iter().peekable();
    let mut meant_at = meant_at.into_iter().peekable();
    let mut out = Vec::with_capacity(ops.len());
    for (at, op) in ops.into_iter().enumerate() {
        if let Some((_, meant)) = meant_at.next_if(|(i, _)| *i == at) {
            out.push(Op::Addressed { meant, op: Box::new(op) });
            continue;
        }
        let Some((_, cube, mark)) = data.next_if(|(i, _, _)| *i == at) else {
            out.push(op);
            continue;
        };
        let p = ptr(&cube);
        let same = model.cube(cube.name()).is_ok_and(|now| Arc::ptr_eq(now, &cube));
        if !same || cleared.get(&p).is_some_and(|&i| i >= mark) {
            continue;
        }
        let positions: Vec<(usize, &rustc_hash::FxHashMap<ElementId, usize>)> =
            (0..cube.dimensions().len()).filter_map(|pos| purged.get(&(p, pos)).map(|m| (pos, m))).collect();
        if positions.is_empty() {
            out.push(op);
            continue;
        }
        let kept = remap(&op, |coords| {
            let gone = positions
                .iter()
                .any(|(pos, last)| coords.get(*pos).and_then(|id| last.get(id)).is_some_and(|&i| i >= mark));
            (!gone).then_some(None)
        });
        match kept {
            Followed::Same => out.push(op),
            Followed::Changed(op) => out.push(*op),
            Followed::Gone => {}
        }
    }
    Ok(out)
}

impl Transaction<'_> {
    /// Per staged operation, the dimensions its cell addresses are ids of:
    /// its cube's, on the model the transaction began on with the
    /// operations before it staged (all but the cell writes of data and
    /// attribute cubes). If one of those cannot be staged there again, the
    /// operations after it are `Lost`.
    fn staged_dimensions(&self, cache_limit: usize) -> Vec<Then> {
        #[cfg(test)]
        if self.db.gate.is_locked_exclusive() {
            STAGED_UNDER_GATE.with(|n| n.set(n.get() + 1));
        }
        let mut then = (*self.base).clone();
        let mut lost = false;
        let mut out = Vec::with_capacity(self.ops.len());
        for op in &self.ops {
            out.push(match addresses(op) {
                None => Then::Plain,
                Some(_) if lost => Then::Lost,
                Some(cube) => match then.cube(cube).and_then(|c| then.cube_dimensions(c)) {
                    Ok(dims) => Then::Dims(dims),
                    Err(_) => Then::Lost,
                },
            });
            // (Cells of data and attribute cubes change nothing the
            // operations after them go by. What others write, such as an
            // annotation, a sandbox's cells or a user's properties, is
            // staged: an operation after it may need it, such as the delete
            // of the annotation.)
            let passed_by =
                op.cell_writes().is_some_and(|(cube, _)| !cube.starts_with('}') || is_attribute_object(cube));
            if !passed_by && !lost {
                lost = stage(&mut then, op, &mut Vec::new(), cache_limit, self.now).is_err();
            }
        }
        out
    }

    /// Whether the cells this transaction wrote stand in `current` as they
    /// were staged: the model is the one it began with, or it has changed
    /// only in what these cells do not depend on. Their cubes, those cubes'
    /// dimensions and rules are the same objects, and the locks and
    /// reservations are the same. (A cell write committed as a model change
    /// whenever any model change had been committed since it began: a
    /// subset saved or a dimension of another cube edited during a load had
    /// the load staged again, whole, and committed with every writer of the
    /// database held off: architecture A10.)
    fn cells_stand_in(&self, current: &Model) -> bool {
        if current.generation == self.base_generation {
            return true;
        }
        let mine = &self.model;
        if !mine.locks.keys().eq(current.locks.keys()) || mine.reservations.len() != current.reservations.len() {
            return false;
        }
        let same = |cube: &Arc<Cube>| {
            current.cube(cube.name()).is_ok_and(|now| Arc::ptr_eq(now, cube))
                && mine.cube(cube.name()).is_ok_and(|then| Arc::ptr_eq(then, cube))
                && cube.dimensions().iter().all(|d| match (mine.dimension(d), current.dimension(d)) {
                    (Ok(then), Ok(now)) => Arc::ptr_eq(then, now),
                    _ => false,
                })
                && match (mine.cube_rules(cube), current.cube_rules(cube)) {
                    (Some(then), Some(now)) => Arc::ptr_eq(then, now),
                    (None, None) => true,
                    _ => false,
                }
        };
        self.private.values().all(|(original, _)| same(original))
            && self.cleared.iter().all(same)
            && self.ops.iter().all(|o| match o.cell_writes() {
                Some((cube, _)) => mine.cube(cube).is_ok_and(same),
                None => true,
            })
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        let mut released = Vec::new();
        let mut passed = Vec::new();
        for c in self.owned.drain(..) {
            match self.heir {
                Some(heir) if self.locked.contains(&NameKey::new(c.name())) => {
                    c.transfer_owner(self.id, heir);
                    passed.push(c);
                }
                _ => {
                    c.release_owner(self.id);
                    released.push(c);
                }
            }
        }
        let cluster = self.db.remote.read().clone();
        if cluster.is_some() {
            let mut here = self.db.owned_here.lock();
            if let Some(heir) = self.heir {
                for (tx, cube, _) in here.iter_mut() {
                    if *tx == self.id && passed.iter().any(|c| c.name() == cube) {
                        *tx = heir;
                    }
                }
            }
            here.retain(|(tx, _, _)| *tx != self.id);
        }
        // Passed on in this node's copy, on a node that leads the shard no
        // longer: at the leader too, which took the ownership up (renewed
        // for the heir from here on). (Passed here only, the leader kept
        // it for this transaction, and its lease ran out.)
        let lease = Duration::from_secs(self.db.config.engine.lock_lease_seconds.max(1));
        if let (Some(r), Some(heir)) = (&cluster, self.heir) {
            for c in passed.iter().filter(|c| !r.leads_shard(self.db.name(), c.shard())) {
                let _ = r.transfer_cube(self.db.name(), c.shard(), c.name(), self.id, heir, lease);
            }
        }
        // A cube owned here as the leader of its shard, on a node that
        // leads the shard no longer: the new leader took the ownership up
        // (see `Remote::settle_owners`) and is told that it has ended. (Not
        // told, it held the cube for a lease, and every writer of the cube
        // waited for a transaction that had ended.)
        let mut told = false;
        let remote = if released.is_empty() { None } else { cluster.clone() };
        if let Some(r) = remote {
            let model = self.db.model();
            for c in released {
                let data = c.attribute_dimension().is_none() && !c.name().starts_with('}');
                if data && model.cube(c.name()).is_ok() && !r.leads_shard(self.db.name(), c.shard()) {
                    told = true;
                    let _ = r.unlock_cube(self.db.name(), c.shard(), c.name(), self.id);
                }
            }
        }
        // (A transaction that goes on under this number is not ended.)
        if (told || !self.owned_remote.is_empty()) && self.heir.is_none() {
            self.db.owner_ended(self.id);
        }
        if !self.named.is_empty() {
            let (locks, released) = &self.db.named_locks;
            let mut held = locks.lock();
            for n in self.named.drain(..) {
                if held.get(&n) == Some(&self.id) {
                    match self.heir {
                        Some(heir) => held.insert(n, heir),
                        None => held.remove(&n),
                    };
                }
            }
            released.notify_all();
        }
        if !self.owned_remote.is_empty() {
            // Those asked for by name pass to the heir at the leader (see
            // `commit_and_continue`), with no moment between in which
            // another writer could take them; the others are given up. (A
            // node that cannot be reached lets the lease lapse.)
            let kept: Vec<Arc<Cube>> = match (&cluster, self.heir) {
                (Some(r), Some(heir)) => self
                    .owned_remote
                    .iter()
                    .filter(|c| self.locked.contains(&NameKey::new(c.name())))
                    .filter(|c| r.transfer_cube(self.db.name(), c.shard(), c.name(), self.id, heir, lease).is_ok())
                    .cloned()
                    .collect(),
                _ => Vec::new(),
            };
            {
                let mut elsewhere = self.db.owned_elsewhere.lock();
                elsewhere.retain(|(tx, _, _)| *tx != self.id);
                if let Some(heir) = self.heir {
                    elsewhere.extend(kept.iter().map(|c| (heir, c.name().to_string(), c.shard())));
                }
            }
            if let Some(r) = &cluster {
                for c in self.owned_remote.drain(..) {
                    if !kept.iter().any(|k| Arc::ptr_eq(k, &c)) {
                        let _ = r.unlock_cube(self.db.name(), c.shard(), c.name(), self.id);
                    }
                }
            }
        }
    }
}

/// A change's description with what it names (in quotes) left out: changes
/// of one kind to one object read the same.
fn kind_of(description: &str) -> String {
    let mut out = String::with_capacity(description.len());
    let mut quoted = false;
    for ch in description.chars() {
        if ch == '\'' {
            quoted = !quoted;
            out.push(ch);
        } else if !quoted {
            out.push(ch);
        }
    }
    out
}

/// A transaction's audit entries, the changes of one kind to one object as
/// one entry: "Element 'a' added, and 199 more of the same kind". (A
/// process building a dimension of 100,000 elements wrote 200,000 entries,
/// each written out and hashed: 3.4 times the time the build took without
/// the log.)
#[cfg(test)]
fn grouped(entries: impl Iterator<Item = (&'static str, String, String)>) -> Vec<(&'static str, String, String)> {
    let mut groups = Groups::default();
    for entry in entries {
        groups.add(entry);
    }
    groups.entries()
}

/// The audit entries of a transaction's operations, grouped (see
/// `grouped`). The operations a large build is made of (elements, edges,
/// attributes of a dimension) are counted by their kind and dimension
/// without being written out: only the first of each group is. (Written
/// out each, a dimension of 200,000 elements took a quarter longer to
/// build.)
fn grouped_ops(ops: &[Op]) -> Vec<(&'static str, String, String)> {
    let mut groups = Groups::default();
    // The group of a kind of operation on a dimension, once known.
    let mut known: std::collections::HashMap<(u8, &str), usize> = std::collections::HashMap::new();
    for op in ops {
        let quick = match op {
            Op::AddElement { dimension, .. } => Some((0, dimension.as_str())),
            Op::DeleteElement { dimension, .. } | Op::DetachElement { dimension, .. } => Some((1, dimension.as_str())),
            Op::AddEdge { dimension, .. } => Some((2, dimension.as_str())),
            Op::DeleteEdge { dimension, .. } => Some((3, dimension.as_str())),
            Op::AddAttribute { dimension, .. } => Some((4, dimension.as_str())),
            Op::DeleteAttribute { dimension, .. } => Some((5, dimension.as_str())),
            _ => None,
        };
        if let Some(&group) = quick.and_then(|q| known.get(&q)) {
            groups.out[group].4 += 1;
            continue;
        }
        let Some(entry) = audit_of(op) else { continue };
        let group = groups.add(entry);
        if let Some(q) = quick {
            known.insert(q, group);
        }
    }
    groups.entries()
}

/// Audit entries by object and kind, wherever they come in the transaction
/// (a dimension built adds an element, then its edge, then the next
/// element), in the order each group was first seen.
#[derive(Default)]
struct Groups {
    out: Vec<(&'static str, String, String, String, usize)>,
    at: std::collections::HashMap<(&'static str, String, String), usize>,
}

impl Groups {
    /// Counts an entry in its group, which is returned.
    fn add(&mut self, (object_type, object_name, description): (&'static str, String, String)) -> usize {
        let kind = kind_of(&description);
        match self.at.entry((object_type, object_name.clone(), kind.clone())) {
            std::collections::hash_map::Entry::Occupied(e) => {
                self.out[*e.get()].4 += 1;
                *e.get()
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(self.out.len());
                self.out.push((object_type, object_name, description, kind, 1));
                self.out.len() - 1
            }
        }
    }

    fn entries(self) -> Vec<(&'static str, String, String)> {
        self.out
            .into_iter()
            .map(|(t, n, d, _, count)| match count {
                1 => (t, n, d),
                _ => (t, n, format!("{d}, and {} more of the same kind", count - 1)),
            })
            .collect()
    }
}

/// What the audit log says of a model change: the object's type, its name
/// and what was done.
pub(super) fn audit_of(op: &Op) -> Option<(&'static str, String, String)> {
    Some(match op {
        Op::CreateDimension { name } | Op::CreateEmptyDimension { name } => {
            ("Dimension", name.clone(), "Dimension created".into())
        }
        Op::DeleteDimension { name } => ("Dimension", name.clone(), "Dimension deleted".into()),
        Op::CreateHierarchy { dimension, name } => {
            ("Hierarchy", format!("{dimension}:{name}"), "Hierarchy created".into())
        }
        Op::DeleteHierarchy { dimension, name } => {
            ("Hierarchy", format!("{dimension}:{name}"), "Hierarchy deleted".into())
        }
        Op::ReplaceHierarchy { dimension, hierarchy, .. } => {
            ("Hierarchy", format!("{dimension}:{hierarchy}"), "Hierarchy replaced".into())
        }
        Op::AddElement { dimension, name, .. } => ("Dimension", dimension.clone(), format!("Element '{name}' added")),
        Op::DeleteElement { dimension, name, .. } | Op::DetachElement { dimension, name, .. } => {
            ("Dimension", dimension.clone(), format!("Element '{name}' deleted"))
        }
        Op::AddEdge { dimension, parent, child, .. } => {
            ("Dimension", dimension.clone(), format!("'{child}' added to '{parent}'"))
        }
        Op::DeleteEdge { dimension, parent, child, .. } => {
            ("Dimension", dimension.clone(), format!("'{child}' removed from '{parent}'"))
        }
        Op::AddAttribute { dimension, name, .. } => {
            ("Dimension", dimension.clone(), format!("Attribute '{name}' added"))
        }
        Op::DeleteAttribute { dimension, name } => {
            ("Dimension", dimension.clone(), format!("Attribute '{name}' deleted"))
        }
        Op::CreateSubset { dimension, hierarchy, name, .. } => {
            ("Subset", format!("{dimension}:{hierarchy}:{name}"), "Subset saved".into())
        }
        Op::DeleteSubset { dimension, hierarchy, name } => {
            ("Subset", format!("{dimension}:{hierarchy}:{name}"), "Subset deleted".into())
        }
        Op::AddSubsetElements { dimension, hierarchy, name, .. }
        | Op::RemoveSubsetElements { dimension, hierarchy, name, .. }
        | Op::SetSubsetAll { dimension, hierarchy, name } => {
            ("Subset", format!("{dimension}:{hierarchy}:{name}"), "Subset saved".into())
        }
        Op::CreateCube { name, .. } => ("Cube", name.clone(), "Cube created".into()),
        Op::DeleteCube { name } => ("Cube", name.clone(), "Cube deleted".into()),
        Op::SetRules { cube, rules } => {
            ("Cube", cube.clone(), if rules.is_some() { "Rules saved".into() } else { "Rules deleted".into() })
        }
        Op::CreateView { cube, view } => ("View", format!("{cube}:{}", view.name), "View saved".into()),
        Op::DeleteView { cube, name } => ("View", format!("{cube}:{name}"), "View deleted".into()),
        Op::PatchView { cube, name, .. } => ("View", format!("{cube}:{name}"), "View saved".into()),
        Op::SetProcess { process } => ("Process", process.name.clone(), "Process saved".into()),
        Op::PatchProcess { name, .. } => ("Process", name.clone(), "Process saved".into()),
        Op::DeleteProcess { name } => ("Process", name.clone(), "Process deleted".into()),
        Op::SetChore { chore } => ("Chore", chore.name.clone(), "Chore saved".into()),
        Op::PatchChore { name, .. } => ("Chore", name.clone(), "Chore saved".into()),
        Op::DeleteChore { name } => ("Chore", name.clone(), "Chore deleted".into()),
        Op::CreateUser { name, .. } => ("User", name.clone(), "User created".into()),
        Op::UpdateUser { name, password_hash, .. } => (
            "User",
            name.clone(),
            if password_hash.is_some() { "Password changed".into() } else { "User changed".into() },
        ),
        Op::DeleteUser { name } => ("User", name.clone(), "User deleted".into()),
        Op::CreateApiToken { user, token } => {
            ("User", user.clone(), format!("Application token '{}' created", token.name))
        }
        Op::DeleteApiToken { user, id } => ("User", user.clone(), format!("Application token {id} revoked")),
        Op::SetUserGroups { user, groups } => ("User", user.clone(), format!("Groups set to {}", groups.join(", "))),
        Op::CreateGroup { name } => ("Group", name.clone(), "Group created".into()),
        Op::DeleteGroup { name } => ("Group", name.clone(), "Group deleted".into()),
        _ => return None,
    })
}

/// A cell change as a write-ahead log record holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct LoggedChange {
    /// The shard's log it is in (`None`: the catalog log).
    pub shard: Option<u32>,
    pub lsn: u64,
    /// When it was committed (microseconds since the Unix epoch).
    pub time_us: u64,
    pub cube: String,
    pub tuple: Vec<String>,
    /// The value written, or the amount added (`increment`).
    pub value: CellValue,
    pub increment: bool,
    /// Who made the change, when the log knows (see `LogRecord::user`).
    pub user: Option<String>,
    /// What the cell held before, where the log has it
    /// (`Engine.LogOldValues`).
    pub old_value: Option<CellValue>,
}

/// Cells per frame of a file of spilled cells.
pub(super) const SPILL_FRAME_CELLS: usize = 1 << 18;

/// The cells of an overlay as writes.
fn overlay_writes(cells: &crate::store::Overlay) -> Vec<CellWrite> {
    let numbers = cells.numbers().map(|(k, n)| CellWrite { coords: k.to_vec(), value: CellValue::Number(n) });
    let texts = cells.texts().map(|(k, s)| CellWrite { coords: k.to_vec(), value: CellValue::String(s.to_string()) });
    numbers.chain(texts).collect()
}

/// A file of spilled cells (see `spill_cells`): removed when dropped,
/// unless a record names it (`SpillFile::keep`).
pub(super) struct SpillFile {
    name: String,
    path: Option<std::path::PathBuf>,
}

impl SpillFile {
    fn name(&self) -> &str {
        &self.name
    }

    /// The file is named by a record: kept, until a checkpoint covers it.
    fn keep(mut self) -> std::path::PathBuf {
        self.path.take().expect("kept once")
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Writes the cells of a transaction's overlays (`streamed`, then the sums
/// of increments, `added`) to a file of their own, in frames, synced as the
/// log is, with what their cubes store at each cell beside them in each
/// frame when `old` (`Engine.LogOldValues`: read as they are written, so
/// under the cubes' commit locks).
fn spill_cells(
    db: &Database,
    id: u64,
    streamed: &[(Arc<Cube>, crate::store::Overlay)],
    added: &[(Arc<Cube>, crate::store::Overlay)],
    old: bool,
) -> Result<SpillFile> {
    let name = format!("cells-{id:016x}.{SPILL_EXTENSION}");
    let path = db.config.storage.data_directory.join(&name);
    let file = SpillFile { name, path: Some(path.clone()) };
    let mut out = crate::wal::FrameWriter::create(&path)?;
    let both = streamed.iter().map(|s| (s, false)).chain(added.iter().map(|s| (s, true)));
    for ((cube, written), adds) in both {
        let numbers = written.numbers().map(|(k, n)| CellWrite { coords: k.to_vec(), value: CellValue::Number(n) });
        let texts =
            written.texts().map(|(k, s)| CellWrite { coords: k.to_vec(), value: CellValue::String(s.to_string()) });
        let mut all = numbers.chain(texts);
        loop {
            let part: Vec<CellWrite> = all.by_ref().take(SPILL_FRAME_CELLS).collect();
            if part.is_empty() {
                break;
            }
            let old = old.then(|| {
                let cells = part
                    .iter()
                    .map(|w| CellWrite {
                        coords: w.coords.clone(),
                        value: cube.stored_now(&w.coords, matches!(w.value, CellValue::String(_))),
                    })
                    .collect();
                Op::OldValues { cube: cube.name().to_string(), cells }
            });
            let cube = cube.name().to_string();
            let write =
                if adds { Op::IncrementCells { cube, cells: part } } else { Op::WriteCells { cube, cells: part } };
            match old {
                Some(old) => out.push(&[write, old])?,
                None => out.push(&[write])?,
            }
        }
    }
    debug_assert_eq!(out.path(), path);
    out.finish(db.config.storage.sync_mode != SyncMode::Never)?;
    #[cfg(test)]
    if let Some(then) = SPILLED.with(|h| h.borrow_mut().take()) {
        then(db);
    }
    Ok(file)
}

/// Cells per part in which a transaction of cell writes applies them when
/// it commits.
pub(super) const COMMIT_PART_CELLS: usize = 1 << 16;

/// A transaction that wrote this many cells was a load: the cubes it wrote
/// are tidied when it commits (see [`Cube::settle`]).
pub(super) const SETTLE_CELLS: usize = 1 << 14;

#[cfg(test)]
mod audit_grouping_tests {
    use super::*;

    /// A transaction's changes of one kind to one object are one audit
    /// entry, however they interleave; other changes keep their own.
    #[test]
    fn like_changes_are_one_entry() {
        let e = |t: &'static str, n: &str, d: &str| (t, n.to_string(), d.to_string());
        let got = grouped(
            vec![
                e("Dimension", "Quay", "Element 'a' added"),
                e("Dimension", "Quay", "Edge 'T' -> 'a' added"),
                e("Dimension", "Quay", "Element 'b' added"),
                e("Dimension", "Quay", "Edge 'T' -> 'b' added"),
                e("Dimension", "Dock", "Element 'c' added"),
                e("Cube", "Ledger", "Cube created"),
            ]
            .into_iter(),
        );
        let descriptions: Vec<&str> = got.iter().map(|(_, _, d)| d.as_str()).collect();
        assert_eq!(
            descriptions,
            [
                "Element 'a' added, and 1 more of the same kind",
                "Edge 'T' -> 'a' added, and 1 more of the same kind",
                "Element 'c' added",
                "Cube created",
            ]
        );
    }

    /// Counting a build's operations by kind gives what writing each out
    /// and grouping the entries gives.
    #[test]
    fn operations_are_grouped_as_their_entries_are() {
        let element = |dimension: &str, name: &str| Op::AddElement {
            dimension: dimension.into(),
            hierarchy: String::new(),
            name: name.into(),
            element_type: crate::ElementType::Numeric,
        };
        let edge = |dimension: &str, child: &str| Op::AddEdge {
            dimension: dimension.into(),
            hierarchy: String::new(),
            parent: "T".into(),
            child: child.into(),
            weight: 1.0,
        };
        let ops = vec![
            Op::CreateDimension { name: "Quay".into() },
            element("Quay", "a"),
            edge("Quay", "a"),
            Op::CreateDimension { name: "Dock".into() },
            element("Dock", "c"),
            element("Quay", "b"),
            edge("Quay", "b"),
            Op::CreateCube { name: "Ledger".into(), dimensions: vec!["Quay".into(), "Dock".into()] },
            edge("Dock", "c"),
            element("Quay", "d"),
        ];
        let counted = grouped_ops(&ops);
        assert_eq!(counted, grouped(ops.iter().filter_map(audit_of)));
        assert!(counted.iter().any(|(_, n, d)| n == "Quay" && d == "Element 'a' added, and 2 more of the same kind"));
    }
}
