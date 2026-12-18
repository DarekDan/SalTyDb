//! Consensus snapshots: images of the catalog and of a shard written for a
//! node that is behind, and installed by it.

use super::*;

impl Database {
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
            reservations: (*model.reservations).clone(),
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
                    if let Some(count) = chunk.count {
                        l.expect_numbers(count);
                        return Ok(());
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
}
