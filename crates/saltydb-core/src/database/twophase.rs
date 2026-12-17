//! Two-phase commit on a cluster, for transactions spanning consensus groups:
//! model changes together with cell writes, or cell writes of several shards
//! (process runs, atomic batches).
//!
//! 1. **Prepare**: each shard group logs `PrepareTx` with the transaction's
//!    writes to its cubes, addressed by element names (the model changes may
//!    create elements). The shard keeps them without applying them.
//! 2. **Decide**: the catalog group logs the model changes together with
//!    `DecideTx { commit: true }` in one entry. That entry is the commit
//!    point: once it is applied, the transaction has happened.
//! 3. **Commit**: each shard group logs `CommitTx`, which applies the prepared
//!    writes in that shard's log order, with names resolved against the
//!    catalog the decision produced.
//!
//! A failure before the decision records `DecideTx { commit: false }` and
//! then `AbortTx` on the prepared shards. Shard leaders accept `CommitTx` and
//! `AbortTx` only once the matching decision is in their catalog. If the
//! coordinator stops midway, the leader of each shard with a prepared
//! transaction finishes it: after a grace period it commits or aborts as the
//! catalog decided, and without a decision after a longer one it records an
//! abort (the first decision stands, so a late commit fails instead).

use super::*;
use crate::checkpoint::PreparedTx;
use crate::ops::{AddressedElement, NamedCells};

/// Decisions kept in the catalog (they are looked up by shards finishing a
/// transaction, normally moments after it was decided).
pub(super) const KEEP_DECISIONS: usize = 100_000;
/// How much later than the oldest decision kept a transaction must have
/// begun for a decision on it to be among those kept, if there was one: a
/// transaction is decided after it begins, by as long as its coordinator
/// takes to prepare its shards.
const DECIDED_WITHIN_NS: u128 = 3_600_000_000_000;

#[cfg(test)]
thread_local! {
    /// Run once by a two-phase commit of this thread once the node that
    /// sends it has checked its writes, before the shards are asked to
    /// prepare them (the tests: a rule's condition or a lock changed in
    /// that moment).
    pub(super) static BEFORE_PREPARE: std::cell::RefCell<Option<Box<dyn FnOnce(&Database)>>> =
        const { std::cell::RefCell::new(None) };
}

/// When a transaction began, from its id (see `new_txid`).
fn began_ns(txid: &str) -> Option<u128> {
    let mut parts = txid.rsplitn(3, '-');
    let (_count, nanos) = (parts.next()?, parts.next()?);
    u128::from_str_radix(nanos, 16).ok()
}

/// Whether a decision on `txid` may have been made and let go since: the
/// catalog lets the oldest decisions go past `KEEP_DECISIONS`, and this
/// transaction began before (or not long after) the newest let go. Nothing
/// kept says whether it was committed, and "no decision" is not "never
/// decided" (robustness X4). Decisions a shard holding the transaction
/// prepared has yet to acknowledge are not let go (see `let_go`): this is
/// for a shard the decision did not name (its prepare got no answer).
pub(super) fn decision_may_be_gone(model: &Model, txid: &str) -> bool {
    if model.decisions_dropped == 0 || model.decisions.contains_key(txid) {
        return false;
    }
    match began_ns(txid) {
        Some(began) => began < u128::from(model.decisions_dropped) + DECIDED_WITHIN_NS,
        // (Ids of another make: nothing to go by.)
        None => false,
    }
}

/// Records a decision, kept until each of `shards` has acknowledged it.
pub(super) fn decide(model: &mut Model, txid: &str, commit: bool, shards: &[u32]) {
    Arc::make_mut(&mut model.decisions).insert(txid.to_string(), commit);
    if !shards.is_empty() {
        let mut awaited = shards.to_vec();
        awaited.sort_unstable();
        awaited.dedup();
        Arc::make_mut(&mut model.awaiting).insert(txid.to_string(), awaited);
    }
    let_go(model);
}

/// Takes acknowledgements of decisions by the shards that held their
/// transactions prepared (see `Op::AckTx`).
pub(super) fn acknowledged(model: &mut Model, acks: &[(String, u32)]) {
    if acks.iter().any(|(txid, _)| model.awaiting.contains_key(txid)) {
        let awaiting = Arc::make_mut(&mut model.awaiting);
        for (txid, shard) in acks {
            if let Some(shards) = awaiting.get_mut(txid) {
                shards.retain(|s| s != shard);
                if shards.is_empty() {
                    awaiting.remove(txid);
                }
            }
        }
    }
    let_go(model);
}

/// Lets the oldest decisions go past `KEEP_DECISIONS` of those no shard
/// awaits, and none a shard has yet to acknowledge: a shard that was without a quorum while the others
/// committed, and came back after that many other transactions, found no
/// decision, recorded an abort for a committed transaction and dropped its
/// part of it (robustness X4).
fn let_go(model: &mut Model) {
    if model.decisions.len() <= KEEP_DECISIONS + model.awaiting.len() {
        return;
    }
    let decisions = Arc::make_mut(&mut model.decisions);
    while decisions.len() > KEEP_DECISIONS + model.awaiting.len() {
        let Some(i) = decisions.keys().position(|t| !model.awaiting.contains_key(t)) else { break };
        let (txid, _) = decisions.shift_remove_index(i).expect("a decision");
        let began = began_ns(&txid).map_or(0, |b| u64::try_from(b).unwrap_or(u64::MAX));
        model.decisions_dropped = model.decisions_dropped.max(began);
    }
}

/// The acknowledgements due from the shards this node leads (`leads`): a
/// decision awaits a shard whose copy here no longer holds its transaction
/// prepared (committed or aborted there). Asked of the model as it is once
/// the node is known to lead the shard, so that the copy has every entry
/// committed before (a prepare among them).
pub(super) fn acks_due(model: &Model, leads: impl Fn(u32) -> bool) -> Vec<(String, u32)> {
    let mut due = Vec::new();
    for (txid, shards) in model.awaiting.iter() {
        for &shard in shards {
            if leads(shard) && !model.prepared.contains_key(&(txid.clone(), shard)) {
                due.push((txid.clone(), shard));
            }
        }
    }
    due
}
/// A prepared transaction older than this is finished by its shard leader.
const RESOLVE_AFTER_MS: u64 = 5_000;
/// A prepared transaction without a decision after this is aborted.
const ABORT_AFTER_MS: u64 = 30_000;
/// How long a shard leader waits for a decision to replicate to it.
const DECISION_WAIT: Duration = Duration::from_secs(30);
/// How long a coordinator whose decision got no answer looks for it in
/// the catalog.
const DECISION_READ_BACK: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 10_000 });

pub(super) fn is_tx_op(op: &Op) -> bool {
    matches!(op, Op::PrepareTx { .. } | Op::CommitTx { .. } | Op::AbortTx { .. })
}

pub(super) fn is_data(op: &Op) -> bool {
    op.cell_writes().is_some_and(|(cube, _)| !is_attribute_object(cube) && !cube.starts_with('}'))
}

/// Applies a prepared transaction's writes. A name is taken for the element
/// of that name, type and hierarchy it stood for where the writes were
/// staged (see [`NamedCells::meant`]), as a commit on one node follows its
/// cells. Cells whose elements no longer exist so, or that no longer take
/// the value, are dropped the same way on every replica, and so are writes
/// that do not say what their names meant (one list a dimension, one place
/// a cell). Whether a rule gives a cell its value or a lock holds it is not
/// asked: the shard's leader asked it as it took the prepare (see
/// [`Database::validate_prepared`]), and a replica that has rules or a lock
/// set since before it applies the commit keeps the cells as the others do
/// (see `validate_writes_as`).
pub(super) fn stage_commit(model: &mut Model, p: &PreparedTx, effects: &mut Vec<Effect>) -> Result<()> {
    for w in &p.writes {
        let Some((c, found)) = followed_here(model, w) else { continue };
        let cells: Vec<CellWrite> = found
            .into_iter()
            .filter(|cell| validate_writes_as(model, c.name(), std::slice::from_ref(cell), w.add, true).is_ok())
            .collect();
        if cells.is_empty() {
            continue;
        }
        let (cube, writes) = validate_writes_as(model, c.name(), &cells, w.add, true)?;
        effects.push(if w.add { Effect::Increments { cube, writes } } else { Effect::Writes { cube, writes } });
    }
    Ok(())
}

/// The cells of `w` at the elements of `model` their names stood for
/// where the writes were staged (see [`stage_commit`]): those of an element
/// that no longer exists so are left out. `None`: the cube is gone, or
/// the writes do not say what their names meant.
fn followed_here(model: &Model, w: &NamedCells) -> Option<(Arc<Cube>, Vec<CellWrite>)> {
    let c = model.cube(&w.cube).ok()?.clone();
    let dims = model.cube_dimensions(&c).ok()?;
    if w.meant.len() != dims.len() || w.coords.len() != w.cells.len() {
        return None;
    }
    // Per dimension, each element meant (by its id where the writes were
    // staged, and by its name) and its element here (`None`: none of that
    // name, type and hierarchy).
    let meant: Vec<rustc_hash::FxHashMap<ElementId, Option<ElementId>>> = w
        .meant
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
    let mut cells = Vec::with_capacity(w.cells.len());
    'cells: for ((names, value), at) in w.cells.iter().zip(&w.coords) {
        if names.len() != dims.len() || at.len() != dims.len() {
            continue;
        }
        let mut coords = Vec::with_capacity(names.len());
        for (k, id) in at.iter().enumerate() {
            match meant[k].get(id).copied().flatten() {
                Some(id) => coords.push(id),
                None => continue 'cells,
            }
        }
        cells.push(CellWrite { coords, value: value.clone() });
    }
    Some((c, cells))
}

/// Cell writes of a cube by element names, from ids of `model`, with what
/// each name meant there (see [`NamedCells::meant`]).
fn named(model: &Model, cube: &str, cells: &[CellWrite], add: bool) -> Result<NamedCells> {
    let c = model.cube(cube)?;
    let dims = model.cube_dimensions(c)?;
    let mut seen: Vec<rustc_hash::FxHashSet<ElementId>> = vec![Default::default(); dims.len()];
    let mut meant: Vec<Vec<AddressedElement>> = vec![Vec::new(); dims.len()];
    let coords = cells.iter().map(|w| w.coords.to_vec()).collect();
    let cells = cells
        .iter()
        .map(|w| {
            let names = dims
                .iter()
                .zip(&w.coords)
                .enumerate()
                .map(|(k, (d, &id))| {
                    if seen[k].insert(id) {
                        if let Some(e) = d.element(id) {
                            meant[k].push(AddressedElement {
                                id,
                                name: e.name.to_string(),
                                element_type: e.etype,
                                hierarchy: e.hierarchy.as_ref().map(|h| h.as_str().to_string()),
                            });
                        }
                    }
                    d.element_name(id).to_string()
                })
                .collect();
            (names, w.value.clone())
        })
        .collect();
    Ok(NamedCells { cube: c.name().to_string(), cells, add, meant, coords })
}

fn new_txid(db: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{db}-{nanos:x}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

impl Database {
    /// Two-phase transactions prepared on this node's shards and not yet
    /// committed or aborted.
    pub fn prepared_transactions(&self) -> usize {
        self.model().prepared.len()
    }

    /// The catalog's decision on a two-phase transaction, if any.
    pub fn transaction_decision(&self, txid: &str) -> Option<bool> {
        self.model().decisions.get(txid).copied()
    }

    /// Prepares cell writes on their shard without deciding: what a
    /// coordinator that stopped after the first phase leaves behind (tests
    /// of the resolver). Returns the transaction id.
    #[doc(hidden)]
    pub fn prepare_without_decision(&self, cube: &str, cells: &[CellWrite]) -> Result<String> {
        let remote = self.remote.read().clone().ok_or_else(|| Error::invalid("cluster peers are not connected"))?;
        let model = self.model();
        let shard = model.cube(cube)?.shard();
        let txid = new_txid(self.name());
        let writes = vec![named(&model, cube, cells, false)?];
        remote.execute(self.name(), Some(shard), vec![Op::PrepareTx { txid: txid.clone(), shard, writes }])?;
        Ok(txid)
    }

    /// Commits `ops` (model changes and cell writes, or cell writes of
    /// several shards) atomically; cell coordinates are ids of `model`.
    pub(super) fn commit_two_phase(&self, model: &Model, ops: Vec<Op>) -> Result<u64> {
        let (cells, catalog): (Vec<Op>, Vec<Op>) = ops.into_iter().partition(is_data);
        let mut shards: BTreeMap<u32, Vec<NamedCells>> = BTreeMap::new();
        for op in &cells {
            let Some((cube, cells)) = op.cell_writes() else { continue };
            // What a write refuses (a cell a rule calculates, a lock, a
            // total), refused here first, on this node's model, before any
            // shard is asked; each shard's leader asks it again as it takes
            // the prepare (see `validate_prepared`), where it is decided.
            self.routed(|| validate_writes(model, cube, cells, op.adds()))?;
            let shard = model.cube(cube)?.shard();
            shards.entry(shard).or_default().push(named(model, cube, cells, op.adds())?);
        }
        self.run_two_phase(catalog, shards)
    }

    /// A finished transaction's operations (ids of `staged`), committed
    /// atomically when they span consensus groups. `None` when one group
    /// takes them all.
    pub(super) fn commit_staged_two_phase(&self, staged: &Model, ops: &[Op]) -> Result<Option<u64>> {
        let committed = self.model();
        let mut shards: BTreeMap<u32, Vec<NamedCells>> = BTreeMap::new();
        let catalog: Vec<Op> = ops.iter().filter(|o| !is_data(o)).cloned().collect();
        // Cubes the transaction creates are placed now, so their writes can
        // be prepared on their shard before the catalog creates them.
        let catalog = self.place_new_cubes(&committed, catalog);
        let created = |cube: &str| {
            catalog.iter().any(|o| matches!(o, Op::CreateCube { name, .. } if NameKey::new(name) == NameKey::new(cube)))
        };
        let placed = |cube: &str| {
            catalog.iter().rev().find_map(|o| match o {
                Op::AssignShard { cube: c, shard } if NameKey::new(c) == NameKey::new(cube) => Some(*shard),
                _ => None,
            })
        };
        for op in ops {
            let Some((cube, cells)) = op.cell_writes() else { continue };
            if !is_data(op) {
                continue;
            }
            let shard = if created(cube) {
                match placed(cube) {
                    Some(s) => s,
                    None => return Ok(None),
                }
            } else {
                let Ok(c) = committed.cube(cube) else { return Ok(None) };
                if staged.cube(cube).ok().map(|s| s.created_ms()) != Some(c.created_ms()) {
                    return Ok(None);
                }
                c.shard()
            };
            shards.entry(shard).or_default().push(named(staged, cube, cells, op.adds())?);
        }
        if shards.len() + usize::from(!catalog.is_empty()) <= 1 {
            return Ok(None);
        }
        self.run_two_phase(catalog, shards).map(Some)
    }

    fn run_two_phase(&self, catalog: Vec<Op>, shards: BTreeMap<u32, Vec<NamedCells>>) -> Result<u64> {
        #[cfg(test)]
        if let Some(meanwhile) = BEFORE_PREPARE.with(|h| h.borrow_mut().take()) {
            meanwhile(self);
        }
        let remote = self.remote.read().clone().ok_or_else(|| Error::invalid("cluster peers are not connected"))?;
        let txid = new_txid(self.name());
        // The shards prepare at the same time: each is an entry of its own
        // group, and none waits for another's. (One after the other, a
        // transaction over S shards took S rounds of consensus before its
        // decision and S after.) From a shard's own worker they are sent in
        // turn, as before: see `executor::on_worker`.
        // For the transaction that commits (see `Remote::execute_as`): each
        // shard's leader holds its writes to the cubes' owners, and refuses
        // them where it has lost a cube it owned. (Sent for none, a commit
        // over several groups wrote cubes other transactions owned.) A shard
        // that refuses has prepared nothing, and the others are aborted.
        let holder = CURRENT_HOLDER.with(|h| h.borrow().clone());
        let prepare = |shard: u32, writes: Vec<NamedCells>| {
            let ops = vec![Op::PrepareTx { txid: txid.clone(), shard, writes }];
            remote.execute_as(self.name(), Some(shard), ops, &holder)
        };
        let together = shards.len() > 1 && !crate::executor::on_worker();
        let mut answers: Vec<(u32, Result<RemoteExecuted>)> = Vec::with_capacity(shards.len());
        if together {
            std::thread::scope(|s| {
                let sent: Vec<_> = shards
                    .into_iter()
                    .map(|(shard, writes)| {
                        let carried = crate::context::Carried::capture();
                        let prepare = &prepare;
                        (shard, s.spawn(move || carried.run(|| prepare(shard, writes))))
                    })
                    .collect();
                for (shard, handle) in sent {
                    let answer =
                        handle.join().unwrap_or_else(|_| Err(Error::invalid("a shard's prepare ended in a panic")));
                    answers.push((shard, answer));
                }
            });
        } else {
            for (shard, writes) in shards {
                let answer = prepare(shard, writes);
                let failed = answer.is_err();
                answers.push((shard, answer));
                if failed {
                    break;
                }
            }
        }
        // Aborted at every shard a prepare was sent to: one whose answer was
        // lost may have prepared all the same (its leader stopped with the
        // entry taken by a majority), and the decision names it so that its
        // next leader finds it and finishes it. (Named only where it said it
        // had prepared, a prepare whose answer was lost was held at its shard
        // until the resolver came to it, every owner of its cubes waiting;
        // and with every answer lost, no abort was recorded at all.) An abort
        // where nothing was prepared does nothing.
        let prepared: Vec<u32> = answers.iter().filter(|(_, a)| a.is_ok()).map(|(shard, _)| *shard).collect();
        let unsure: Vec<u32> = answers.iter().filter(|(_, a)| a.is_err()).map(|(shard, _)| *shard).collect();
        let prepared_at: BTreeMap<u32, u64> =
            answers.iter().filter_map(|(shard, a)| a.as_ref().ok().map(|r| (*shard, r.lsn))).collect();
        if let Some((_, Err(e))) = answers.into_iter().find(|(_, a)| a.is_err()) {
            // (No commit was proposed: an abort that gets no answer is not
            // read back, the transaction cannot have committed.)
            self.abort_two_phase(&remote, &txid, &prepared, &unsure, false);
            return Err(e);
        }
        let mut decide = catalog;
        decide.push(Op::DecideTx { txid: txid.clone(), commit: true, shards: prepared.clone() });
        for shard in &prepared {
            self.shards.saw_two_phase(*shard);
        }
        let lsn = match remote.execute(self.name(), None, decide) {
            Ok(r) => {
                self.wait_catalog(r.catalog_lsn, CATALOG_WAIT)?;
                r.lsn
            }
            // The decision may have been made all the same (an entry that
            // did not reach a majority in time is still in the leader's
            // log): the catalog says, not the error. Told it had failed, a
            // client sent a committed transaction again (robustness X5).
            Err(e) => {
                let unknown = matches!(e, Error::Cluster { sent: true, .. });
                let committed = (unknown && self.decision_within(&txid, DECISION_READ_BACK) == Some(true))
                    || self.abort_two_phase(&remote, &txid, &prepared, &[], true);
                if !committed {
                    return Err(e);
                }
                tracing::warn!(%txid, error = %e, "two-phase commit: the decision was made after all");
                self.wal.last_lsn()
            }
        };
        // This node's reads of each shard then wait for its commit: by its
        // position, or, when the commit got no answer, until its copy of the
        // shard no longer has the transaction prepared. (The time its reads
        // stay on the leaders is not enough: a decision or a commit can take
        // longer than that.)
        let commit = |shard: u32| match remote.execute(
            self.name(),
            Some(shard),
            vec![Op::CommitTx { txid: txid.clone(), shard }],
        ) {
            Ok(r) => self.shards.saw(shard, r.lsn),
            Err(e) => {
                // Decided: the shard's leader finishes it.
                tracing::warn!(%txid, shard, error = %e, "two-phase commit: shard commit deferred");
                self.shards.saw_unfinished(shard, &txid, prepared_at.get(&shard).copied().unwrap_or(0));
            }
        };
        if together {
            std::thread::scope(|s| {
                for shard in prepared {
                    let carried = crate::context::Carried::capture();
                    let commit = &commit;
                    s.spawn(move || carried.run(|| commit(shard)));
                }
            });
        } else {
            prepared.into_iter().for_each(commit);
        }
        Ok(lsn)
    }

    /// The catalog's decision on a transaction, waited for on this node
    /// for `wait` at most.
    fn decision_within(&self, txid: &str, wait: Duration) -> Option<bool> {
        let deadline = std::time::Instant::now() + wait;
        loop {
            if let Some(d) = self.model().decisions.get(txid) {
                return Some(*d);
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            self.wait_for_catalog_after(self.wal.last_lsn(), left.min(Duration::from_millis(200)));
        }
    }

    /// Records an abort decision naming the shards that `prepared` and those
    /// whose prepare may have been taken without an answer (`unsure`), then
    /// drops the prepared writes at all of them: at `prepared` before this
    /// returns, at `unsure` from a thread of its own (their leader may be
    /// gone, and the next one is a while coming: the failed transaction is
    /// not held up for it; the decision names them, and their next leader
    /// finishes them if this does not get there). Without a recorded
    /// decision the shards are left to their leaders. `true` when the
    /// transaction turns out to be committed: the abort was refused because
    /// the decision to commit stands. Looked for in the catalog only when a
    /// commit was `proposed` (before, a transaction whose prepares and abort
    /// both failed, its catalog's and a shard's leaders stopped together,
    /// waited the whole read-back for a commit nobody had asked for).
    fn abort_two_phase(
        &self,
        remote: &Arc<dyn Remote>,
        txid: &str,
        prepared: &[u32],
        unsure: &[u32],
        proposed: bool,
    ) -> bool {
        let mut named: Vec<u32> = prepared.iter().chain(unsure).copied().collect();
        named.sort_unstable();
        named.dedup();
        if named.is_empty() {
            return false;
        }
        match remote.execute(self.name(), None, vec![Op::DecideTx { txid: txid.into(), commit: false, shards: named }])
        {
            Ok(_) => {
                for &shard in prepared {
                    let op = vec![Op::AbortTx { txid: txid.into(), shard }];
                    if let Err(e) = remote.execute(self.name(), Some(shard), op) {
                        tracing::info!(%txid, shard, error = %e, "two-phase commit: abort left to the shard's leader");
                    }
                }
                let later: Vec<u32> = unsure.iter().filter(|s| !prepared.contains(s)).copied().collect();
                if !later.is_empty() {
                    let (remote, db, id) = (remote.clone(), self.name().to_string(), txid.to_string());
                    let started = std::thread::Builder::new().name("saltydb-abort-unsure".into()).spawn(move || {
                        for shard in later {
                            let op = vec![Op::AbortTx { txid: id.clone(), shard }];
                            if let Err(e) = remote.execute(&db, Some(shard), op) {
                                tracing::info!(txid = %id, shard, error = %e, "two-phase commit: abort left to the shard's leader");
                            }
                        }
                    });
                    if let Err(e) = started {
                        tracing::warn!(%txid, error = %e, "two-phase commit: abort left to the shards' leaders");
                    }
                }
                false
            }
            Err(e) => {
                tracing::warn!(%txid, error = %e, "two-phase commit: abort deferred");
                proposed && self.decision_within(txid, DECISION_READ_BACK) == Some(true)
            }
        }
    }

    /// Refuses a prepare's writes to the cubes of `shard` where a write of
    /// them would be refused here (a cell a rule calculates, a text cell of
    /// a text rule, a lock, a total, a value the cell cannot take): asked by
    /// the shard's leader as it takes the prepare, on the model and data it
    /// has then, so the transaction is aborted on every shard and nothing of
    /// it is written. (The node that sends the transaction checks its
    /// writes too, on its own model: a cell a rule came to calculate after
    /// that check was written under the rule, and showed once the rule let
    /// go of it.) Not asked as the prepare or its commit is applied: what
    /// the leader took, every replica applies alike. A cube the transaction
    /// makes, not there yet, is not asked.
    pub(super) fn validate_prepared(&self, model: &Model, shard: u32, writes: &[NamedCells]) -> Result<()> {
        for w in writes {
            if model.cube(&w.cube).map_or(true, |c| c.shard() != shard) {
                continue;
            }
            let Some((c, cells)) = followed_here(model, w) else { continue };
            if !cells.is_empty() {
                // (Rules that read the cubes of other nodes read them there.)
                self.routed(|| validate_writes(model, c.name(), &cells, w.add))?;
            }
        }
        Ok(())
    }

    /// The check of a shard's writes to a cube at the shard's leader
    /// (`prepare_shard`): with the reads of its rules sent where the cubes
    /// they read are served, when they read a cube another node leads, and
    /// here alone otherwise, as a database on its own checks a write. (Asked
    /// here alone, a condition on another node's cube was read from this
    /// node's copy of it, empty or behind: a write of a cell the rule
    /// calculates there was taken, and one of a cell it leaves free
    /// refused.)
    pub(super) fn validate_shard_write(
        &self,
        model: &Model,
        cube: &str,
        cells: &[CellWrite],
        add: bool,
    ) -> Result<Arc<Cube>> {
        let elsewhere = model.cube(cube).is_ok_and(|c| crate::rules::rules_read_elsewhere(self, model, c));
        let check = || validate_writes(model, cube, cells, add);
        Ok(if elsewhere { self.routed(check) } else { check() }?.0)
    }

    /// Leader-side check of a transaction op: `CommitTx` / `AbortTx` wait
    /// until the matching decision has reached this node's catalog.
    pub(super) fn prepare_tx_op(&self, op: &Op) -> Result<()> {
        let (txid, commit) = match op {
            // The cubes may not exist yet (created by the same transaction).
            Op::PrepareTx { .. } => return Ok(()),
            Op::CommitTx { txid, .. } => (txid, true),
            Op::AbortTx { txid, .. } => (txid, false),
            _ => return Ok(()),
        };
        let deadline = std::time::Instant::now() + DECISION_WAIT;
        loop {
            match self.model().decisions.get(txid) {
                Some(d) if *d == commit => return Ok(()),
                Some(_) => return Err(Error::invalid(format!("transaction {txid} was decided otherwise"))),
                None => {}
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(Error::Remote(format!("no decision on transaction {txid} yet")));
            }
            self.wait_for_catalog_after(self.wal.last_lsn(), left.min(Duration::from_millis(200)));
        }
    }

    /// Applies a shard entry holding transaction ops (prepare, commit,
    /// abort) through staging; deterministic on every replica.
    pub(super) fn apply_shard_tx(&self, shard: u32, lsn: u64, timestamp_us: u64, ops: &[Op]) -> Result<Result<u64>> {
        let gate = crate::cancel::write(&self.gate, || "the database's writers to end".into());
        let cache_limit = self.config.engine.consolidation_cache_entries.max(1);
        let ts = timestamp_us / 1000;
        let current = self.model();
        let mut model = (*current).clone();
        // (Counted where it was proposed: see `apply_catalog_entry`.)
        model.sandbox_cells_per_user = 0;
        let mut effects = Vec::new();
        let log = self.shards.log(shard)?;
        let catalog_lsn = self.wal.last_lsn();
        let staged: Result<()> = ops.iter().try_for_each(|op| stage(&mut model, op, &mut effects, cache_limit, ts));
        if let Err(e) = staged {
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
            ops: ops.to_vec(),
            catalog_lsn,
            user: None,
            users: Vec::new(),
            depends: None,
        })?;
        model.generation = current.generation + 1;
        Effect::apply_all(effects, ts, &self.shards);
        // Unfinished transactions this entry finished are let go here: a
        // node whose reads never ask kept them.
        let prepared = |txid: &str| model.prepared.contains_key(&(txid.to_string(), shard));
        self.shards.let_go_finished(shard, lsn, prepared);
        self.publish(model);
        drop(gate);
        Ok(Ok(lsn))
    }

    /// Tells the catalog which decisions the shards this node leads no
    /// longer hold prepared (see `acks_due`), all in one entry: each
    /// decision is kept until every shard it names has said so.
    fn acknowledge_decisions(&self, remote: &dyn Remote) {
        let awaited: BTreeSet<u32> = self.model().awaiting.values().flatten().copied().collect();
        if awaited.is_empty() {
            return;
        }
        let led: BTreeSet<u32> =
            awaited.into_iter().filter(|s| self.shards.is_local(*s) && remote.serves_reads(self.name(), *s)).collect();
        if led.is_empty() {
            return;
        }
        let acks = acks_due(&self.model(), |s| led.contains(&s));
        if acks.is_empty() {
            return;
        }
        if let Err(e) = remote.execute(self.name(), None, vec![Op::AckTx { acks }]) {
            tracing::info!(error = %e, "two-phase commit: decisions not acknowledged yet");
        }
    }

    /// Two-phase decisions the catalog keeps until a shard that held their
    /// transactions prepared has acknowledged them.
    pub fn decisions_awaiting(&self) -> usize {
        self.model().awaiting.len()
    }

    /// Finishes prepared transactions whose coordinator stopped (run by the
    /// maintenance thread on every node; only shard leaders act).
    pub(super) fn resolve_prepared(&self) {
        if self.config.sharding.role.is_none() {
            return;
        }
        let Some(remote) = self.remote.read().clone() else { return };
        self.resolve_prepared_through(&*remote);
    }

    /// A round of [`Self::resolve_prepared`] through `remote`.
    fn resolve_prepared_through(&self, remote: &dyn Remote) {
        self.acknowledge_decisions(remote);
        self.finish_unfinished_everywhere(remote);
        let model = self.model();
        if model.prepared.is_empty() {
            return;
        }
        let now = now_ms();
        for ((txid, _), p) in model.prepared.iter() {
            let age = now.saturating_sub(p.since_ms);
            if age < RESOLVE_AFTER_MS || !remote.serves_reads(self.name(), p.shard) {
                continue;
            }
            let op = match model.decisions.get(txid) {
                Some(true) => Op::CommitTx { txid: txid.clone(), shard: p.shard },
                Some(false) => Op::AbortTx { txid: txid.clone(), shard: p.shard },
                // (Not aborted: left prepared, for someone to look at.)
                None if decision_may_be_gone(&model, txid) => {
                    static TOLD: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());
                    let mut told = TOLD.lock();
                    if !told.contains(txid) {
                        told.push(txid.clone());
                        tracing::error!(%txid, shard = p.shard, "two-phase commit: a prepared transaction is older than the decisions the catalog keeps: whether it was committed is not known, and it is left prepared");
                    }
                    continue;
                }
                None if age >= ABORT_AFTER_MS => {
                    match remote.execute(
                        self.name(),
                        None,
                        vec![Op::DecideTx { txid: txid.clone(), commit: false, shards: vec![p.shard] }],
                    ) {
                        Ok(_) => Op::AbortTx { txid: txid.clone(), shard: p.shard },
                        // Committed meanwhile: commit on the next round.
                        Err(e) => {
                            tracing::info!(%txid, error = %e, "two-phase commit: abort not recorded");
                            continue;
                        }
                    }
                }
                None => continue,
            };
            tracing::info!(%txid, shard = p.shard, ?op, "two-phase commit: finishing a prepared transaction");
            if let Err(e) = remote.execute(self.name(), Some(p.shard), vec![op]) {
                tracing::warn!(%txid, error = %e, "two-phase commit: cannot finish yet");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The other nodes, as a coordinator sees them when the answer to its
    /// decision is lost: the shards prepare and commit, the decision is
    /// made (in the catalog, here the database's own) and the coordinator
    /// is told the request got no answer.
    struct AnswerLost {
        db: Mutex<Weak<Database>>,
        made: bool,
        seen: Mutex<Vec<String>>,
        /// Positions the shards answer a prepare and a commit with (`None`:
        /// the commit gets no answer).
        shard_lsns: (u64, Mutex<Option<u64>>),
        /// The database stands for a replica of the shards whose last word
        /// from their leaders was before the transaction.
        replica: bool,
        /// How long a shard takes to answer a commit.
        commit_takes: Duration,
        /// A shard whose leader refuses the prepare (another transaction
        /// owns a cube it writes).
        refuse: Option<u32>,
        /// Shards whose prepare is taken and its answer lost (the leader
        /// stopped with the entry taken by a majority).
        lost: Vec<u32>,
        /// The catalog's leader stopped: an abort gets no answer, and is
        /// not recorded.
        abort_lost: bool,
        /// The transactions the shards' writes were sent for.
        holders: Mutex<Vec<u64>>,
    }

    impl Remote for AnswerLost {
        fn execute(&self, _database: &str, shard: Option<u32>, ops: Vec<Op>) -> Result<RemoteExecuted> {
            let what = match &ops[ops.len() - 1] {
                Op::PrepareTx { .. } => "prepare",
                Op::DecideTx { commit: true, .. } => "decide",
                Op::DecideTx { commit: false, .. } => "abort",
                Op::CommitTx { .. } => "commit",
                Op::AbortTx { .. } => "abort shard",
                _ => "other",
            };
            if what == "prepare" && shard.is_some_and(|s| self.lost.contains(&s)) {
                self.seen.lock().push("prepare lost".into());
                return Err(Error::Cluster { sent: true, message: "raft stopped".into() });
            }
            if what == "prepare" && shard.is_some() && shard == self.refuse {
                self.seen.lock().push("refused".into());
                return Err(Error::LockTimeout("Sales".into()));
            }
            self.seen.lock().push(what.to_string());
            if what == "commit" {
                std::thread::sleep(self.commit_takes);
            }
            if shard.is_some() {
                let lsn = match what {
                    "commit" => self
                        .shard_lsns
                        .1
                        .lock()
                        .ok_or_else(|| Error::Cluster { sent: true, message: "no answer".into() })?,
                    _ => self.shard_lsns.0,
                };
                return Ok(RemoteExecuted { lsn, catalog_lsn: 0 });
            }
            let db = self.db.lock().upgrade().unwrap();
            if self.replica {
                db.execute(ops)?;
                return Ok(RemoteExecuted { lsn: db.last_lsn(), catalog_lsn: db.last_lsn() });
            }
            if what == "abort" && self.abort_lost {
                return Err(Error::Cluster { sent: true, message: "raft stopped".into() });
            }
            if what == "decide" && !self.made {
                return Err(Error::Cluster { sent: true, message: "no answer".into() });
            }
            // (An abort after a commit was decided is refused, as the
            // catalog refuses it: the first decision stands.)
            db.execute(ops)?;
            match what {
                "decide" => Err(Error::Cluster { sent: true, message: "no answer".into() }),
                _ => Ok(RemoteExecuted { lsn: db.last_lsn(), catalog_lsn: db.last_lsn() }),
            }
        }
        fn execute_as(&self, d: &str, shard: Option<u32>, ops: Vec<Op>, holder: &Holder) -> Result<RemoteExecuted> {
            self.holders.lock().push(holder.tx);
            self.execute(d, shard, ops)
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
        fn read_cells_in_sandbox(
            &self,
            _: &str,
            _: u32,
            _: &str,
            _: Places,
            _: (String, String, u64),
        ) -> Result<Vec<CellValue>> {
            Ok(Vec::new())
        }
        fn serves_reads(&self, _: &str, _: u32) -> bool {
            !self.replica
        }
        fn leader_committed(&self, _: &str, _: u32) -> Option<u64> {
            self.replica.then_some(0)
        }
        fn leaf_cells(&self, _: &str, _: u32, _: &str, _: Vec<ElementId>) -> Result<LeafCells> {
            Ok(LeafCells::default())
        }
    }

    fn with_answers_lost(name: &str, made: bool) -> (tempfile::TempDir, Arc<Database>, Arc<AnswerLost>) {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir(name, dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
        let remote = Arc::new(AnswerLost {
            db: Mutex::new(Arc::downgrade(&db)),
            made,
            seen: Mutex::new(Vec::new()),
            shard_lsns: (1, Mutex::new(Some(1))),
            replica: false,
            refuse: None,
            lost: Vec::new(),
            abort_lost: false,
            holders: Mutex::new(Vec::new()),
            commit_takes: Duration::ZERO,
        });
        db.set_remote(remote.clone());
        (dir, db, remote)
    }

    /// A decision whose answer was lost is read back from the catalog: made
    /// after all, the transaction is answered as committed and its shards
    /// commit (told it had failed, a client sent a committed transaction
    /// again: robustness X5); not made, it is aborted and answered so.
    #[test]
    fn a_decision_that_got_no_answer_is_read_back() {
        let shards = || BTreeMap::from([(0u32, Vec::new()), (1u32, Vec::new())]);
        let (_dir, db, remote) = with_answers_lost("Made", true);
        db.run_two_phase(Vec::new(), shards()).unwrap();
        assert_eq!(db.model().decisions.values().copied().collect::<Vec<_>>(), [true]);
        let seen = remote.seen.lock().clone();
        assert_eq!(seen.iter().filter(|s| *s == "commit").count(), 2, "{seen:?}");
        assert!(!seen.iter().any(|s| s.starts_with("abort")), "{seen:?}");

        let (_dir, db, remote) = with_answers_lost("Unmade", false);
        assert!(db.run_two_phase(Vec::new(), shards()).is_err());
        assert_eq!(db.model().decisions.values().copied().collect::<Vec<_>>(), [false]);
        let seen = remote.seen.lock().clone();
        assert_eq!(seen.iter().filter(|s| *s == "abort shard").count(), 2, "{seen:?}");
        assert!(!seen.iter().any(|s| s == "commit"), "{seen:?}");
    }

    /// The shards of a two-phase transaction prepare for the transaction
    /// that commits (each leader holds the writes to the cubes' owners), and
    /// one that refuses fails the commit: no decision to commit is made, the
    /// abort names both shards (the refusal is an answer like any other
    /// failed one: an abort where nothing was prepared does nothing), and
    /// both are sent it. (The prepares were sent for nobody: a
    /// commit over several groups wrote cubes other transactions owned.)
    #[test]
    fn a_shard_that_refuses_its_prepare_aborts_the_transaction_at_the_others() {
        let shards = BTreeMap::from([(0u32, Vec::new()), (1u32, Vec::new())]);
        let (_dir, db, _) = with_answers_lost("Refused", true);
        let remote = Arc::new(AnswerLost {
            db: Mutex::new(Arc::downgrade(&db)),
            made: true,
            seen: Mutex::new(Vec::new()),
            shard_lsns: (1, Mutex::new(Some(1))),
            replica: false,
            refuse: Some(1),
            lost: Vec::new(),
            abort_lost: false,
            holders: Mutex::new(Vec::new()),
            commit_takes: Duration::ZERO,
        });
        db.set_remote(remote.clone());
        let holder = Holder { tx: 9, owns: vec!["Sales".into()] };
        let _restore = RestoreHolder(CURRENT_HOLDER.with(|h| h.replace(holder)));
        let failed = db.run_two_phase(Vec::new(), shards);
        assert!(matches!(failed, Err(Error::LockTimeout(_))), "{failed:?}");
        assert_eq!(*remote.holders.lock(), [9, 9], "a prepare was sent for no transaction");
        let seen = aborts_sent(&remote, 2);
        assert_eq!(seen, ["abort", "abort shard", "abort shard", "prepare", "refused"]);
        assert_eq!(db.model().decisions.values().copied().collect::<Vec<_>>(), [false]);
        assert_eq!(db.model().awaiting.values().cloned().collect::<Vec<_>>(), [vec![0u32, 1]]);
    }

    /// What `remote` was sent, sorted, once `aborts` aborts reached shards
    /// (some are sent from a thread of their own).
    fn aborts_sent(remote: &AnswerLost, aborts: usize) -> Vec<String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let mut seen = remote.seen.lock().clone();
            if seen.iter().filter(|s| *s == "abort shard").count() >= aborts || std::time::Instant::now() >= deadline {
                seen.sort();
                return seen;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A two-phase transaction whose prepare at a shard got no answer (the
    /// shard's leader stopped with the entry taken by a majority) is aborted
    /// at that shard too: the decision names it, so its next leader finds
    /// the decision for what it holds prepared, and it is sent the abort.
    /// With every prepare's answer lost, the abort is recorded all the same.
    /// (Named only where it said it had prepared, the shard whose answer was
    /// lost held the writes prepared until its resolver came to them, every
    /// owner of the cubes waiting; with every answer lost, no decision was
    /// recorded, and they were held until the abort that comes after half a
    /// minute.)
    #[test]
    fn a_prepare_whose_answer_was_lost_is_aborted_at_its_shard_too() {
        for lost in [vec![1u32], vec![0, 1]] {
            let (_dir, db, _) = with_answers_lost("Lost", true);
            let remote = Arc::new(AnswerLost {
                db: Mutex::new(Arc::downgrade(&db)),
                made: true,
                seen: Mutex::new(Vec::new()),
                shard_lsns: (1, Mutex::new(Some(1))),
                replica: false,
                refuse: None,
                lost: lost.clone(),
                abort_lost: false,
                holders: Mutex::new(Vec::new()),
                commit_takes: Duration::ZERO,
            });
            db.set_remote(remote.clone());
            let failed = db.run_two_phase(Vec::new(), BTreeMap::from([(0u32, Vec::new()), (1u32, Vec::new())]));
            assert!(matches!(failed, Err(Error::Cluster { sent: true, .. })), "{lost:?}: {failed:?}");
            assert_eq!(db.model().decisions.values().copied().collect::<Vec<_>>(), [false], "{lost:?}");
            assert_eq!(db.model().awaiting.values().cloned().collect::<Vec<_>>(), [vec![0u32, 1]], "{lost:?}");
            let seen = aborts_sent(&remote, 2);
            assert_eq!(seen.iter().filter(|s| *s == "abort shard").count(), 2, "{lost:?}: {seen:?}");
            assert!(!seen.iter().any(|s| s == "commit" || s == "decide"), "{lost:?}: {seen:?}");
        }
    }

    /// A two-phase transaction whose prepares failed, and whose abort got no
    /// answer (the leaders of the catalog and of a shard stopped together),
    /// fails at once: no commit was proposed, so the catalog is not searched
    /// for one. Its shards are left to their leaders, nothing committed.
    /// (It waited the whole read-back of a decision whose answer was lost,
    /// ten seconds, for a commit nobody had asked for.)
    #[test]
    fn a_failed_prepare_whose_abort_got_no_answer_fails_at_once() {
        for lost in [vec![1u32], vec![0, 1]] {
            let (_dir, db, _) = with_answers_lost("AbortLost", true);
            let remote = Arc::new(AnswerLost {
                db: Mutex::new(Arc::downgrade(&db)),
                made: true,
                seen: Mutex::new(Vec::new()),
                shard_lsns: (1, Mutex::new(Some(1))),
                replica: false,
                refuse: None,
                lost: lost.clone(),
                abort_lost: true,
                holders: Mutex::new(Vec::new()),
                commit_takes: Duration::ZERO,
            });
            db.set_remote(remote.clone());
            let began = std::time::Instant::now();
            let failed = db.run_two_phase(Vec::new(), BTreeMap::from([(0u32, Vec::new()), (1u32, Vec::new())]));
            let took = began.elapsed();
            assert!(matches!(failed, Err(Error::Cluster { sent: true, .. })), "{lost:?}: {failed:?}");
            assert!(took < DECISION_READ_BACK, "{lost:?}: failed after {took:?}");
            assert!(db.model().decisions.is_empty(), "{lost:?}");
            let seen = remote.seen.lock().clone();
            assert!(!seen.iter().any(|s| s == "commit" || s == "decide" || s == "abort shard"), "{lost:?}: {seen:?}");
        }
    }

    /// An abort at a shard that never prepared the transaction, and one sent
    /// again after the shard dropped it, do nothing: the shard's leader
    /// takes them (the decision is an abort), and its copy applies them with
    /// nothing prepared and its cells as they were.
    #[test]
    fn an_abort_where_nothing_is_prepared_and_an_abort_sent_again_do_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("Again", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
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
        ops.push(Op::CreateCube { name: "X".into(), dimensions: vec!["A".into(), "B".into()] });
        db.execute(ops).unwrap();
        db.execute(vec![Op::WriteCells {
            cube: "X".into(),
            cells: vec![CellWrite { coords: vec![0, 0], value: CellValue::Number(2.0) }],
        }])
        .unwrap();
        let shard = db.model().cube("X").unwrap().shard();
        let cell = || db.read_cell("X", &["e".into(), "e".into()]).unwrap();
        let txid = new_txid(db.name());
        db.execute(vec![Op::DecideTx { txid: txid.clone(), commit: false, shards: vec![shard] }]).unwrap();
        let abort = Op::AbortTx { txid: txid.clone(), shard };
        db.prepare_tx_op(&abort).unwrap();
        let mut next = db.applied_lsn(Some(shard)) + 1;
        db.apply_shard_tx(shard, next, 0, std::slice::from_ref(&abort)).unwrap().unwrap();
        assert_eq!((db.prepared_transactions(), cell()), (0, CellValue::Number(2.0)), "nothing prepared");
        // Prepared, aborted, and aborted again.
        let model = db.model();
        let writes = vec![named(
            &model,
            "X",
            &[CellWrite { coords: vec![0, 0], value: CellValue::Number(9.0) }],
            false,
        )
        .unwrap()];
        next += 1;
        db.apply_shard_tx(shard, next, 0, &[Op::PrepareTx { txid: txid.clone(), shard, writes }]).unwrap().unwrap();
        assert_eq!(db.prepared_transactions(), 1);
        for _ in 0..2 {
            next += 1;
            db.apply_shard_tx(shard, next, 0, std::slice::from_ref(&abort)).unwrap().unwrap();
            assert_eq!((db.prepared_transactions(), cell()), (0, CellValue::Number(2.0)), "aborted again");
        }
    }

    /// A coordinator's reads of a shard its two-phase transaction wrote wait
    /// for the commit on its own copy of the shard, however long the decision
    /// or the commit took: by the commit's position, or, when the commit got
    /// no answer, until the copy no longer has the transaction prepared. (Its
    /// reads stayed on the leader for two seconds and then went to its copy,
    /// which, told by its leader of nothing newer, answered as before the
    /// transaction.)
    #[test]
    fn reads_after_a_slow_two_phase_commit_wait_for_it() {
        for answered in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut c = DatabaseConfig::in_dir("Slow", dir.path());
            c.storage.sync_mode = SyncMode::Never;
            let db = Database::open(c).unwrap();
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
            ops.push(Op::CreateCube { name: "X".into(), dimensions: vec!["A".into(), "B".into()] });
            db.execute(ops).unwrap();
            let shard = db.model().cube("X").unwrap().shard();
            let remote = Arc::new(AnswerLost {
                db: Mutex::new(Arc::downgrade(&db)),
                made: true,
                seen: Mutex::new(Vec::new()),
                shard_lsns: (900, Mutex::new(answered.then_some(1000))),
                replica: true,
                refuse: None,
                lost: Vec::new(),
                abort_lost: false,
                holders: Mutex::new(Vec::new()),
                commit_takes: Duration::ZERO,
            });
            db.set_remote(remote.clone());
            db.run_two_phase(Vec::new(), BTreeMap::from([(shard, Vec::new())])).unwrap();
            // The two seconds are over (the decision took that long).
            db.shards.seen.lock().get_mut(&shard).unwrap().1 = None;
            let model = db.model();
            let cube = model.cube("X").unwrap();
            assert!(db.applied_lsn(Some(shard)) < 900);
            assert!(!db.serves_reads(cube), "the copy answered before it had the commit (answered: {answered})");
            if !answered {
                // The copy has the prepare and not the transaction: finished.
                db.shards.unfinished.lock().get_mut(&shard).unwrap()[0].1 = 0;
                assert!(db.serves_reads(cube));
                assert!(db.shards.unfinished.lock().is_empty());
            }
        }
    }

    /// The unfinished two-phase transactions a node keeps for its reads are
    /// let go when its copy of the shard applies their end, whether or not a
    /// read asks; on a node that holds no copy of the shard, when its
    /// resolver has sent the commit again and the shard made it. (They were
    /// let go only by a read of the copy: a node without one, or whose reads
    /// went to the leader, kept every one for good.)
    #[test]
    fn unfinished_two_phase_commits_are_let_go_on_apply_or_when_sent_again() {
        let open = |name: &str| {
            let dir = tempfile::tempdir().unwrap();
            let mut c = DatabaseConfig::in_dir(name, dir.path());
            c.storage.sync_mode = SyncMode::Never;
            let db = Database::open(c).unwrap();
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
            ops.push(Op::CreateCube { name: "X".into(), dimensions: vec!["A".into(), "B".into()] });
            db.execute(ops).unwrap();
            let shard = db.model().cube("X").unwrap().shard();
            let remote = Arc::new(AnswerLost {
                db: Mutex::new(Arc::downgrade(&db)),
                made: true,
                seen: Mutex::new(Vec::new()),
                shard_lsns: (1, Mutex::new(None)),
                replica: true,
                refuse: None,
                lost: Vec::new(),
                abort_lost: false,
                holders: Mutex::new(Vec::new()),
                commit_takes: Duration::ZERO,
            });
            db.set_remote(remote.clone());
            (dir, db, shard, remote)
        };
        // Its copy applies the prepare and then the commit.
        let (_dir, db, shard, _) = open("Applied");
        db.run_two_phase(Vec::new(), BTreeMap::from([(shard, Vec::new())])).unwrap();
        let txid = db.shards.unfinished.lock().get(&shard).expect("kept for the reads here")[0].0.clone();
        let next = db.applied_lsn(Some(shard)) + 1;
        let prepare = Op::PrepareTx { txid: txid.clone(), shard, writes: Vec::new() };
        db.apply_shard_tx(shard, next, 0, &[prepare]).unwrap().unwrap();
        assert!(!db.shards.unfinished.lock().is_empty(), "let go while still prepared");
        db.apply_shard_tx(shard, next + 1, 0, &[Op::CommitTx { txid, shard }]).unwrap().unwrap();
        assert!(db.shards.unfinished.lock().is_empty(), "kept after the copy applied the commit");
        // A node that holds no copy of the shard.
        let (_dir, db, shard, remote) = open("Elsewhere");
        *db.shards.local.write() = Some(BTreeSet::new());
        db.run_two_phase(Vec::new(), BTreeMap::from([(shard, Vec::new())])).unwrap();
        assert_eq!(db.shards.unfinished_of(shard).len(), 1, "not kept for the next read");
        // The resolver sends it again: still no answer, kept; made, let go.
        let commits = || remote.seen.lock().iter().filter(|s| *s == "commit").count();
        db.resolve_prepared_through(&*remote);
        assert_eq!((db.shards.unfinished_of(shard).len(), commits()), (1, 2), "let go while not made");
        *remote.shard_lsns.1.lock() = Some(5);
        db.resolve_prepared_through(&*remote);
        assert!(db.shards.unfinished.lock().is_empty(), "kept after the commit was made");
    }

    /// The leader's reads of a shard whose commit of this node's two-phase
    /// transaction got no answer: the commit is sent again first, and the
    /// read answered once it is made; while it cannot be, no read of the
    /// shard is answered. (The leader's copy read as before the transaction
    /// until its resolver came to the transaction, seconds later.)
    #[test]
    fn a_leaders_read_after_a_commit_without_answer_finishes_it_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("Unanswered", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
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
        ops.push(Op::CreateCube { name: "X".into(), dimensions: vec!["A".into(), "B".into()] });
        db.execute(ops).unwrap();
        let shard = db.model().cube("X").unwrap().shard();
        let remote = Arc::new(AnswerLost {
            db: Mutex::new(Arc::downgrade(&db)),
            made: true,
            seen: Mutex::new(Vec::new()),
            shard_lsns: (900, Mutex::new(None)),
            replica: false,
            refuse: None,
            lost: Vec::new(),
            abort_lost: false,
            holders: Mutex::new(Vec::new()),
            commit_takes: Duration::ZERO,
        });
        db.set_remote(remote.clone());
        db.run_two_phase(Vec::new(), BTreeMap::from([(shard, Vec::new())])).unwrap();
        let commits = || remote.seen.lock().iter().filter(|s| *s == "commit").count();
        assert_eq!(commits(), 1);
        let model = db.model();
        let cube = model.cube("X").unwrap();
        // Still not answered: no read of the shard here, nor from another node.
        assert!(!db.serves_reads(cube), "the leader read before the commit was made");
        assert!(db.read_cells(&model, cube, Places::one(&[0, 0])).is_err());
        let sandbox = crate::sandbox::Sandbox::new("u", "s");
        let e = db.read_remote_in_sandbox(cube, Places::one(&[0, 0]), &sandbox).unwrap_err().to_string();
        assert!(e.contains("not yet finished"), "{e}");
        assert_eq!(commits(), 3, "the commit was not sent again");
        // Answered: made, then read.
        *remote.shard_lsns.1.lock() = Some(1000);
        assert!(db.serves_reads(cube));
        assert_eq!(commits(), 4);
        assert!(db.shards.unfinished.lock().is_empty());
        assert_eq!(db.seen_lsn(shard), 1000);
        // (Once: nothing is sent again after.)
        assert!(db.serves_reads(cube));
        assert_eq!(commits(), 4);
    }

    /// Reads of a shard made together while a commit of this node's there
    /// gets no answer: the commit is sent again once for them all, each
    /// answered by that try. (Each sent it again in turn: with the shard's
    /// leader not answering, a read waited out every try ahead of it.)
    #[test]
    fn reads_together_send_an_unanswered_commit_again_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("Together", dir.path());
        c.storage.sync_mode = SyncMode::Never;
        let db = Database::open(c).unwrap();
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
        ops.push(Op::CreateCube { name: "X".into(), dimensions: vec!["A".into(), "B".into()] });
        db.execute(ops).unwrap();
        let shard = db.model().cube("X").unwrap().shard();
        let remote = Arc::new(AnswerLost {
            db: Mutex::new(Arc::downgrade(&db)),
            made: true,
            seen: Mutex::new(Vec::new()),
            shard_lsns: (900, Mutex::new(None)),
            replica: false,
            refuse: None,
            lost: Vec::new(),
            abort_lost: false,
            holders: Mutex::new(Vec::new()),
            commit_takes: Duration::from_millis(500),
        });
        db.set_remote(remote.clone());
        db.run_two_phase(Vec::new(), BTreeMap::from([(shard, Vec::new())])).unwrap();
        let commits = || remote.seen.lock().iter().filter(|s| *s == "commit").count();
        assert_eq!(commits(), 1);
        let model = db.model();
        let cube = model.cube("X").unwrap();
        const READS: usize = 4;
        let together = std::sync::Barrier::new(READS);
        std::thread::scope(|s| {
            for _ in 0..READS {
                s.spawn(|| {
                    together.wait();
                    assert!(!db.serves_reads(cube), "read before the commit was made");
                });
            }
        });
        // (One try, or two for a read held up past the first: not one each.)
        assert!(commits() - 1 < READS, "sent again {} times for {READS} reads", commits() - 1);
        assert_eq!(db.shards.unfinished_of(shard).len(), 1);
    }
}
