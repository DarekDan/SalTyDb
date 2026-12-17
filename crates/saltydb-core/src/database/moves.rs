//! Cubes moved between shards, and the plan that balances the shards.

use super::*;

impl Database {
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
                let denom = target.max(1.0);
                for &i in members {
                    let cost = |s: usize| {
                        (load[s] + weight[i]) / denom
                            + cut_cost(i, s, &placed) / denom
                            + if current[i] == s { 0.0 } else { 0.01 }
                    };
                    let s = least_cost_shard(shards, cost);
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
}

fn least_cost_shard(shards: usize, cost: impl Fn(usize) -> f64) -> usize {
    (0..shards).min_by(|a, b| cost(*a).total_cmp(&cost(*b))).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    /// Regression [Bug-C1]: `rebalance_plan` cost comparison must never panic
    /// even when `target == 0.0` produces `0.0 / 0.0` (`NaN`) in `cost()`.
    #[test]
    fn rebalance_cost_comparison_tolerates_zero_target_nan() {
        let shards = 2usize;
        let target = 0.0f64;
        let load = [0.0f64; 2];
        let weight = [0.0f64];
        let current = [0usize];
        let cost = |s: usize| (load[s] + weight[0]) / target + if current[0] == s { 0.0 } else { 0.01 };
        assert!(cost(0).is_nan());
        let chosen = super::least_cost_shard(shards, cost);
        assert!(chosen < shards);
    }
}
