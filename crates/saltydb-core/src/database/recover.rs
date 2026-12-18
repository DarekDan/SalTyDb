//! Recovery: replaying log records, restoring a checkpoint, and putting
//! a model together from what was stored.

use super::*;

/// Applies one log record to the model during recovery.
pub(super) fn replay_record(
    model: &mut Model,
    record: LogRecord,
    cache_limit: usize,
    shards: &Shards,
    dir: &Path,
    spills: &mut Vec<(u64, PathBuf)>,
) -> Result<()> {
    let ts = record.timestamp_us / 1000;
    let mut staged = std::mem::take(model);
    let mut effects: Vec<Effect> = Vec::new();
    let lsn = record.lsn;
    let failed = |e: Error| Error::Log(format!("replay of LSN {lsn} failed: {e}"));
    // (Sandboxes are checked against a model it changes, as when it was
    // published: see `sandbox::recheck_all`.)
    let changes_model = record.ops.iter().any(|op| {
        !matches!(
            op,
            Op::WriteCells { .. } | Op::IncrementCells { .. } | Op::SandboxWrite { .. } | Op::SpilledCells { .. }
        )
    });
    for op in record.ops {
        if let Op::SpilledCells { file, .. } = &op {
            // The cells of the file, a frame at a time, where the record
            // stands among the operations.
            Effect::apply_all(std::mem::take(&mut effects), ts, shards);
            let path = dir.join(file);
            crate::wal::read_frames(&path, |ops| {
                let mut effects: Vec<Effect> = Vec::new();
                for op in &ops {
                    stage(&mut staged, op, &mut effects, cache_limit, ts)?;
                }
                Effect::apply_all(effects, ts, shards);
                Ok(())
            })
            .map_err(failed)?;
            spills.push((lsn, path));
            continue;
        }
        let adds = op.adds();
        let op = match op {
            // The cells of a large write a part at a time, as a file of
            // spilled cells gives them, each part let go of once it is
            // applied (every cell of the record was held again as the write
            // to apply, beside the record and the bytes it was read from:
            // two million cells in one record were replayed holding 381 MB
            // at most).
            Op::WriteCells { cube, cells } | Op::IncrementCells { cube, cells } if cells.len() > SPILL_FRAME_CELLS => {
                Effect::apply_all(std::mem::take(&mut effects), ts, shards);
                let mut cells = cells.into_iter();
                loop {
                    let cells: Vec<CellWrite> = cells.by_ref().take(SPILL_FRAME_CELLS).collect();
                    if cells.is_empty() {
                        break;
                    }
                    let cube = cube.clone();
                    let part = if adds { Op::IncrementCells { cube, cells } } else { Op::WriteCells { cube, cells } };
                    let mut effects: Vec<Effect> = Vec::new();
                    stage(&mut staged, &part, &mut effects, cache_limit, ts).map_err(failed)?;
                    Effect::apply_all(effects, ts, shards);
                }
                continue;
            }
            op => op,
        };
        stage(&mut staged, &op, &mut effects, cache_limit, ts).map_err(failed)?;
    }
    Effect::apply_all(effects, ts, shards);
    *model = staged;
    model.generation += 1;
    if changes_model {
        crate::sandbox::recheck_all(model);
    }
    Ok(())
}

/// Loads a checkpoint file a frame at a time: the model from its header,
/// then each cube's cells into a store that is compacted as it fills.
pub(super) fn restore_checkpoint(
    path: &Path,
    cache_limit: usize,
    shards: &Shards,
) -> Result<(Model, HashMap<u32, u64>)> {
    let mut model: Option<Model> = None;
    let mut positions = HashMap::new();
    let mut names: Vec<String> = Vec::new();
    let stores: std::cell::RefCell<Vec<Option<crate::store::Loader>>> = std::cell::RefCell::new(Vec::new());
    checkpoint::read(
        path,
        |header| {
            positions = header.shard_lsns.iter().copied().collect();
            names = header.cubes.iter().map(|c| c.name.clone()).collect();
            let m = restore(header, cache_limit, shards)?;
            for n in &names {
                let c = m.cube(n)?;
                let caps: Vec<usize> =
                    c.dimensions().iter().map(|d| m.dimension(d).map(|d| d.id_capacity())).collect::<Result<_>>()?;
                stores.borrow_mut().push(Some(CellStore::loader(caps.len(), &caps)));
            }
            model = Some(m);
            Ok(())
        },
        |chunk| {
            let mut stores = stores.borrow_mut();
            let store = stores
                .get_mut(chunk.cube as usize)
                .and_then(Option::as_mut)
                .ok_or_else(|| Error::Stored("checkpoint: cells of an unknown cube".into()))?;
            let arity = store.arity().max(1);
            if chunk.numeric_coords.len() != chunk.numeric_values.len() * arity
                || chunk.text_coords.len() != chunk.text_values.len() * arity
            {
                return Err(Error::Stored("checkpoint: malformed cell data".into()));
            }
            if let Some(count) = chunk.count {
                store.expect_numbers(count);
                return Ok(());
            }
            if let Some(layout) = chunk.layout {
                store.set_layout(layout);
                return Ok(());
            }
            if let Some(run) = chunk.run {
                return Ok(store.push_run_frame(run)?);
            }
            if let Some(r) = chunk.run_file {
                return Ok(store.push_run_file(r.run, r.live, r.file, r.data)?);
            }
            if let Some((keys, words, file)) = chunk.filter {
                store.push_filter_file(keys, words, file);
                return Ok(());
            }
            for (k, v) in chunk.numeric_coords.chunks_exact(arity).zip(chunk.numeric_values) {
                if v == 0.0 {
                    store.push_removal(k);
                } else {
                    store.push_number(k, v);
                }
            }
            for (k, v) in chunk.text_coords.chunks_exact(arity).zip(&chunk.text_values) {
                store.push_text(k, v);
            }
            Ok(())
        },
    )?;
    let model = model.ok_or_else(|| Error::Stored("checkpoint: no header".into()))?;
    for (n, s) in names.iter().zip(stores.into_inner().iter_mut()) {
        if let Some(s) = s.take() {
            model.cube(n)?.load_store(s.finish());
        }
    }
    Ok((model, positions))
}

pub(super) fn private_views_snapshot(model: &Model) -> Vec<(String, String, Vec<crate::view::View>)> {
    model
        .private_views
        .iter()
        .map(|((u, c), v)| {
            (u.as_str().to_string(), c.as_str().to_string(), v.values().map(|x| (**x).clone()).collect())
        })
        .collect()
}

pub(super) fn private_subsets_snapshot(model: &Model) -> Vec<(String, String, String, Vec<crate::dimension::Subset>)> {
    model
        .private_subsets
        .iter()
        .map(|((u, d, h), s)| {
            (u.as_str().to_string(), d.as_str().to_string(), h.as_str().to_string(), s.values().cloned().collect())
        })
        .collect()
}

pub(super) fn holds_snapshot(model: &Model) -> Vec<(String, String, crate::spread::Holds)> {
    model
        .holds
        .iter()
        .map(|((u, c), h)| {
            let user = model.user(u.as_str()).map_or_else(|| u.as_str().to_string(), |x| x.name.clone());
            let cube = model.cube(c.as_str()).map_or_else(|_| c.as_str().to_string(), |x| x.name().to_string());
            (user, cube, (**h).clone())
        })
        .collect()
}

pub(super) fn restore(data: CheckpointData, cache_limit: usize, shards: &Shards) -> Result<Model> {
    let mut model = Model::default();
    if !data.users.is_empty() {
        let users = Arc::make_mut(&mut model.users);
        for u in data.users {
            users.insert(NameKey::new(&u.name), u);
        }
    }
    if !data.annotations.is_empty() {
        let all = Arc::make_mut(&mut model.annotations);
        for a in data.annotations {
            all.set(Arc::unwrap_or_clone(a));
        }
    }
    if !data.private_views.is_empty() {
        let pv = Arc::make_mut(&mut model.private_views);
        for (user, cube, views) in data.private_views {
            let map = pv.entry((NameKey::new(&user), NameKey::new(&cube))).or_default();
            for v in views {
                map.insert(NameKey::new(&v.name), Arc::new(v));
            }
        }
    }
    if !data.private_subsets.is_empty() {
        let ps = Arc::make_mut(&mut model.private_subsets);
        for (user, dim, hier, subsets) in data.private_subsets {
            let map = ps.entry((NameKey::new(&user), NameKey::new(&dim), NameKey::new(&hier))).or_default();
            for s in subsets {
                map.insert(NameKey::new(&s.name), s);
            }
        }
    }
    if !data.processes.is_empty() {
        let procs = Arc::make_mut(&mut model.processes);
        for p in data.processes {
            procs.insert(NameKey::new(&p.name), p);
        }
    }
    if !data.chores.is_empty() {
        let chores = Arc::make_mut(&mut model.chores);
        for c in data.chores {
            chores.insert(NameKey::new(&c.name), c);
        }
    }
    if !data.sandboxes.is_empty() {
        let sandboxes = Arc::make_mut(&mut model.sandboxes);
        for s in data.sandboxes {
            let key = (NameKey::new(&s.owner), NameKey::new(&s.name));
            sandboxes.insert(key, s);
        }
    }
    if !data.holds.is_empty() {
        let holds = Arc::make_mut(&mut model.holds);
        for (user, cube, h) in data.holds {
            holds.insert((NameKey::new(&user), NameKey::new(&cube)), Arc::new(h));
        }
    }
    if !data.locks.is_empty() {
        let locks = Arc::make_mut(&mut model.locks);
        for (target, owner) in data.locks {
            locks.insert(target.key(), (target, owner));
        }
    }
    model.reservations = Arc::new(data.reservations);
    model.prepared = Arc::new(data.prepared.into_iter().map(|(t, p)| ((t, p.shard), p)).collect());
    model.decisions = Arc::new(data.decisions.into_iter().collect());
    model.awaiting = Arc::new(data.awaiting.into_iter().collect());
    model.decisions_dropped = data.decisions_dropped;
    model.cluster = data.cluster;
    for d in data.dimensions {
        model.dimensions.insert(NameKey::new(d.name()), d);
    }
    let names: Vec<String> = model.dimensions().map(|d| d.name().to_string()).collect();
    for n in names {
        sync_attribute_objects(&mut model, &n, cache_limit, now_ms())?;
    }
    for cs in data.cubes {
        let caps: Vec<usize> =
            cs.dimensions.iter().map(|d| model.dimension(d).map(|d| d.id_capacity())).collect::<Result<_>>()?;
        let arity = caps.len();
        if cs.numeric_coords.len() != cs.numeric_values.len() * arity
            || cs.text_coords.len() != cs.text_values.len() * arity
        {
            return Err(Error::Stored(format!("checkpoint: malformed cell data for cube '{}'", cs.name)));
        }
        let shard = cs.shard;
        // Build the store on the shard's executor (NUMA first-touch).
        let rules = cs.rules.clone();
        let views = cs.views.clone();
        let moved = cs.moved.clone();
        let cube = shards.executor(shard).run(move || {
            let mut store = CellStore::new(arity, &caps);
            for (k, v) in cs.numeric_coords.chunks_exact(arity).zip(cs.numeric_values) {
                store.set_number(k, v);
            }
            for (k, v) in cs.text_coords.chunks_exact(arity).zip(&cs.text_values) {
                store.set_text(k, v);
            }
            let mut cube = Cube::new(&cs.name, cs.dimensions, &caps, cache_limit, cs.created_ms);
            cube.set_times(cs.created_ms, cs.data_updated_ms);
            cube.set_shard(shard);
            cube.set_moved(moved);
            cube.load_store(store);
            cube
        });
        if let Some(r) = rules {
            model.rules.insert(NameKey::new(cube.name()), crate::rules::CubeRules::new(r));
        }
        if !views.is_empty() {
            let map = Arc::make_mut(&mut model.views).entry(NameKey::new(cube.name())).or_default();
            for v in views {
                map.insert(NameKey::new(&v.name), Arc::new(v));
            }
        }
        model.cubes.insert(NameKey::new(cube.name()), Arc::new(cube));
    }
    for cs in data.attribute_cubes {
        let key = NameKey::new(&cs.name);
        if !model.cubes.contains_key(&key) {
            continue;
        }
        if let Some(r) = cs.rules {
            model.rules.insert(key.clone(), crate::rules::CubeRules::new(r));
        }
        if !cs.views.is_empty() {
            let map = Arc::make_mut(&mut model.views).entry(key.clone()).or_default();
            for v in cs.views {
                map.insert(NameKey::new(&v.name), Arc::new(v));
            }
        }
    }
    model.note_attribute_rules();
    Ok(model)
}
