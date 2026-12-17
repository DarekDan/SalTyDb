//! Committed entries of the consensus groups applied: the catalog's, a
//! shard's one by one and in batches.

use super::*;

impl Database {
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
        // Writes into sandboxes alone: checked, then written into the
        // sandboxes in place, as on one node (see `execute_sandbox_writes`).
        // Staged on a copy of the model, each copied every cell its sandbox
        // held of the cube (a sandbox of a million cells: 12 ms a write of
        // one cell, on every node, with the gate held alone).
        if !ops.is_empty() && ops.iter().all(|o| matches!(o, Op::SandboxWrite { .. })) {
            let outcome = self.apply_sandbox_writes(lsn, timestamp_us, ops);
            drop(gate);
            self.notify_catalog();
            return outcome;
        }
        let cache_limit = self.config.engine.consolidation_cache_entries.max(1);
        let ts = timestamp_us / 1000;
        let mut model = (*self.model()).clone();
        // (The changed cells a user's sandboxes may hold were counted where
        // the entry was proposed: every node applies it, whatever its own
        // setting says. See `sandbox::check_shares`.)
        model.sandbox_cells_per_user = 0;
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

    /// [`Self::apply_catalog_entry`] of an entry of writes into sandboxes
    /// alone (the gate held alone): each checked against the model as it
    /// is, then all written into their sandboxes in place, or none (an
    /// empty record) where one is refused.
    fn apply_sandbox_writes(&self, lsn: u64, timestamp_us: u64, ops: &[Op]) -> Result<Result<u64>> {
        let model = self.model();
        let mut checked = Vec::with_capacity(ops.len());
        let mut refused = None;
        for op in ops {
            let Op::SandboxWrite { owner, name, cube, cells } = op else { unreachable!("writes into sandboxes only") };
            match stage::check_sandbox_write(&model, owner, name, cube, cells) {
                Ok(c) => checked.push(((NameKey::new(owner), NameKey::new(name)), c)),
                Err(e) => {
                    refused = Some(e);
                    break;
                }
            }
        }
        self.wal.append_record(&LogRecord {
            lsn,
            timestamp_us,
            ops: if refused.is_some() { Vec::new() } else { ops.to_vec() },
            catalog_lsn: 0,
            user: None,
            users: Vec::new(),
            depends: None,
        })?;
        if let Some(e) = refused {
            return Ok(Err(e));
        }
        // Every sandbox written is held until all are written, as on one
        // node: a reader sees the entry whole or not at all. (In name order,
        // as `execute_sandbox_writes` takes them.)
        let mut keys: Vec<&(NameKey, NameKey)> = checked.iter().map(|(k, _)| k).collect();
        keys.sort();
        keys.dedup();
        let mut writers: Vec<_> =
            keys.iter().map(|k| model.sandboxes.get(*k).expect("checked above").writer()).collect();
        for (key, (cube, writes)) in &checked {
            let at = keys.iter().position(|k| *k == key).expect("held above");
            writers[at].write(&model, cube, writes);
        }
        drop(writers);
        self.sandbox_writes.fetch_add(1, Ordering::AcqRel);
        Ok(Ok(lsn))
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
    pub(super) fn visible_lsn(&self, shard: u32) -> u64 {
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
    /// Cells a publish or a merge of a sandbox left out for a rule are
    /// among them (see `publish_ops`).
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
}
