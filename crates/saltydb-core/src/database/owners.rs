//! Cube ownership across the nodes of a cluster: what a node tells a new
//! leader of a shard of the cubes owned there, and what that leader takes
//! up of it (see [`Remote::settle_owners`]).

use std::time::{Duration, Instant};

use super::{Database, Model, Op, Remote, WritesAccepted, MOVED};
use crate::cube::Cube;
use crate::error::{Error, Result};
use crate::name::NameKey;
use std::sync::Arc;

/// How long a cube's new owner waits for decided two-phase writes to it
/// before it finishes them itself (see [`Database::own_settled`]): their
/// coordinator sends the decision at once, and is given the time to.
const FINISH_DECIDED_AFTER: Duration = Duration::from_millis(250);

/// What a node knows of the cube ownerships of a shard, as it tells a new
/// leader of the shard (see [`Database::owners_of_shard`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ShardOwners {
    /// Cube, owning transaction, and the milliseconds left of its lease.
    pub owned: Vec<(String, u64, u64)>,
    /// The transactions of the node told that owned cubes at the leaders of
    /// their shards and ended within the last two leases.
    pub ended: Vec<u64>,
}

/// The transaction a shard write is made for (see [`Remote::execute_as`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Holder {
    /// The transaction's number (0: none).
    pub tx: u64,
    /// The cubes it owns (it read them for its writes): the leader of
    /// their shard takes its writes to them only while it owns them there
    /// still. (One that had lost a cube, its lease run out or the leader
    /// not told of it, had its write taken on top of what it read before
    /// another writer changed the cube.)
    pub owns: Vec<String>,
}

impl Holder {
    /// Whether the transaction owns `cube` (and a write of it must find
    /// it owned by the transaction at the leader).
    pub(super) fn owns(&self, cube: &str) -> bool {
        self.tx != 0 && self.owns.iter().any(|c| NameKey::new(c) == NameKey::new(cube))
    }
}

impl Database {
    /// Takes a write of data cube `cube` of `shard` on the shard's leader
    /// for `holder` (see [`Database::prepare_shard`]): the holder's own
    /// cube only while it owns it here still; another while no other
    /// transaction owns it, waited for until `deadline`. Counted in
    /// `accepted` as on its way; `model` is the model it was taken on.
    pub(super) fn admit_write(
        &self,
        shard: u32,
        cube: &str,
        holder: &Holder,
        deadline: Instant,
        model: &mut Arc<Model>,
        accepted: &mut WritesAccepted,
    ) -> Result<Arc<Cube>> {
        if holder.owns(cube) {
            // The holder's own cube: taken only while it owns it here still
            // (nobody else wrote it since it was read).
            *model = self.model();
            let c = model.cube(cube)?.clone();
            if c.shard() != shard {
                return Err(Error::invalid(format!("cube '{cube}' {MOVED}")));
            }
            if !c.accept_owned_write(holder.tx) {
                return Err(Error::invalid(format!(
                    "cube '{cube}' is no longer held for the work that writes it (its lease ran out, or the node \
                     that leads the cube's shard since was not told of it); nothing of the work is written: do it \
                     again"
                )));
            }
            accepted.0.push(c.clone());
            return Ok(c);
        }
        // Owned: wait in slices, and look the cube up again after every
        // wait, the one that found it released too (a move replaces it, on
        // another shard, and lets go of the one it owned when it is done).
        // (A wait that ended with the cube released went on with the model
        // read before it: a write that had waited for a move was taken for
        // the shard the cube had left, dropped when it was applied, and
        // acknowledged.)
        let mut c = model.cube(cube)?.clone();
        loop {
            let slice = (Instant::now() + Duration::from_millis(200)).min(deadline);
            let released = match c.wait_released_for(holder.tx, slice) {
                Ok(()) => true,
                Err(Error::LockTimeout(_)) if Instant::now() < deadline => false,
                Err(e) => return Err(e),
            };
            *model = self.model();
            let now = model.cube(cube)?.clone();
            if now.shard() != shard {
                return Err(Error::invalid(format!("cube '{cube}' {MOVED}")));
            }
            // (Taken with the cube still unowned: an owner may have come
            // between the wait and here.)
            if released && Arc::ptr_eq(&now, &c) && c.accept_write(holder.tx) {
                accepted.0.push(c.clone());
                return Ok(c);
            }
            c = now;
        }
    }

    /// The cubes of a shard this node knows to be owned, by whom and for
    /// how much longer: those its transactions own at the shard's leader
    /// (renewed for a lease at a time), and those owned in its own copy (as
    /// the shard's leader, or once its leader, it granted them). Asked by a
    /// new leader of the shard (see [`Remote::settle_owners`]). With them,
    /// the transactions of this node that have ended (see
    /// [`Self::adopt_owners`]).
    pub fn owners_of_shard(&self, shard: u32) -> ShardOwners {
        let lease = Duration::from_secs(self.config.engine.lock_lease_seconds.max(1));
        let ms = |d: Duration| d.as_millis().min(u128::from(u64::MAX)) as u64;
        let mut owned = self.owned_at_leader(shard);
        for c in self.model().cubes().filter(|c| c.shard() == shard) {
            if let Some((tx, left)) = c.owner_lease() {
                owned.push((c.name().to_string(), tx, ms(left.unwrap_or(lease).min(lease))));
            }
        }
        ShardOwners { owned, ended: self.ended_owners() }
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
    /// shards has ended (see [`Self::ended_owners`]). Those ended longer
    /// ago are forgotten here too: they were forgotten only when a node
    /// came to lead a shard, and a node that ran transactions for days
    /// without one kept each of them.
    pub(super) fn owner_ended(&self, tx: u64) {
        let mut ended = self.ended_elsewhere.lock();
        self.forget_ended(&mut ended);
        ended.push_back((Instant::now(), tx));
    }

    /// Forgets the ended transactions told for two leases already.
    fn forget_ended(&self, ended: &mut std::collections::VecDeque<(Instant, u64)>) {
        let keep = Duration::from_secs(self.config.engine.lock_lease_seconds.max(1)) * 2;
        while ended.front().is_some_and(|(at, _)| at.elapsed() > keep) {
            ended.pop_front();
        }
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
        let mut ended = self.ended_elsewhere.lock();
        self.forget_ended(&mut ended);
        ended.iter().map(|(_, tx)| *tx).collect()
    }

    /// Takes up ownerships of cubes of a shard that another leader of it
    /// granted (see [`Self::owners_of_shard`]): each owner holds its cube
    /// for what is left of its lease, unless the cube has an owner here.
    /// Not those of a transaction that has ended (told by its node, or one
    /// of this node's own): they are not taken up, and let go where this
    /// node's copy has them from when it led the shard before. (Taken up,
    /// they were held for the rest of their leases, and every writer of the
    /// cube waited for a transaction that had ended.) Only the transaction's
    /// own node tells that it has ended: an ownership told with no time
    /// left is one whose lease is running out, and its transaction may live
    /// on (taken for ended, the cubes its node told owned at the leader were
    /// not taken up, and another writer got them while it still wrote).
    pub fn adopt_owners(&self, shard: u32, owners: &ShardOwners) {
        let model = self.model();
        let mut ended: rustc_hash::FxHashSet<u64> = owners.ended.iter().copied().collect();
        ended.extend(self.ended_owners());
        if !ended.is_empty() {
            for c in model.cubes().filter(|c| c.shard() == shard) {
                if let Some((tx, _)) = c.owner_lease().filter(|(tx, _)| ended.contains(tx)) {
                    c.release_owner(tx);
                }
            }
        }
        for (cube, tx, ms) in &owners.owned {
            if let Ok(c) = model.cube(cube) {
                if c.shard() == shard && *ms > 0 && !ended.contains(tx) {
                    c.adopt_owner(*tx, Duration::from_millis(*ms));
                }
            }
        }
    }

    /// One round of `spawn_lease_renewal`: renews the cubes this node's
    /// transactions own at the leaders of their shards, and those taken in
    /// this node's copy of a shard another node leads by now.
    pub(super) fn renew_leases(&self) {
        let lease = Duration::from_secs(self.config.engine.lock_lease_seconds.max(1));
        let mut owned = self.owned_elsewhere.lock().clone();
        let here = self.owned_here.lock().clone();
        let Some(r) = self.remote.read().clone().filter(|_| !owned.is_empty() || !here.is_empty()) else { return };
        owned.extend(here.into_iter().filter(|(_, _, shard)| !r.leads_shard(self.name(), *shard)));
        // (Another owner by now, or no leader: nothing to renew.) A few at
        // a time: each renewal is a round trip to the cube's leader, and a
        // transaction over many cubes of other nodes must have them all
        // renewed well within a lease.
        for some in owned.chunks(8) {
            std::thread::scope(|s| {
                for (tx, cube, shard) in some {
                    let r = &r;
                    s.spawn(move || self.renew_at_leader(&**r, *tx, cube, *shard, lease));
                }
            });
        }
    }

    /// Renews the lease of a cube a transaction of this node owns at the
    /// leader of the cube's shard (see `spawn_lease_renewal`), if it owns
    /// it there still. Not taken again where the leader has no owner for it
    /// (its lease ran out, or a new leader was not told of it): another
    /// writer may have had the cube meanwhile, and the transaction's write
    /// on what it read before is refused (see [`Database::prepare_shard`]).
    /// (Taken again, the write was taken, and the other writer's lost.)
    pub(super) fn renew_at_leader(&self, remote: &dyn Remote, tx: u64, cube: &str, shard: u32, lease: Duration) {
        let _ = remote.renew_cube(self.name(), shard, cube, tx, lease);
    }

    /// Makes transaction `holder` (on another node) the owner of a cube here,
    /// the leader of its shard (see [`Remote::lock_cube`]).
    pub fn own_cube(&self, cube: &Cube, holder: u64, wait: Duration, lease: Option<Duration>) -> Result<()> {
        self.own_settled(cube, holder, wait, lease, None)
    }

    /// Makes transaction `tx` the owner of `cube` here (see
    /// [`Cube::acquire_owner_watched`]), and then waits, within the same
    /// `wait`, until no writes of a two-phase transaction to the cube stay
    /// prepared on this node: what the owner reads of the cube has them.
    /// (They counted as on their way only until the prepare was applied: an
    /// owner read the cube without them, their commit put them in, and the
    /// owner's write on what it had read took them out again.) Not had in
    /// time: given up again, and refused with `LockTimeout`.
    ///
    /// Those the catalog has decided and that stay prepared a moment on are
    /// finished from here, as the decision says (see
    /// [`Self::finish_decided`]): their coordinator lost the shard's answer
    /// (its leader stopped), and the shard's leader finishes them on its own
    /// only once they are five seconds old. (Waited for, every transaction
    /// that came to own the cube meanwhile took that long, or gave up.)
    pub(super) fn own_settled(
        &self,
        cube: &Cube,
        tx: u64,
        wait: Duration,
        lease: Option<Duration>,
        waits: Option<&crate::deadlock::Waits>,
    ) -> Result<()> {
        let deadline = Instant::now() + wait;
        let had = cube.owner() == tx;
        cube.acquire_owner_watched(tx, wait, lease, waits)?;
        if had {
            return Ok(());
        }
        let _waiting = crate::cancel::waiting_for(|| format!("the prepared writes to cube '{}'", cube.name()));
        let mut finish_at = Instant::now() + FINISH_DECIDED_AFTER;
        while self.has_prepared_writes(cube.name()) {
            let cancelled = crate::cancel::check();
            if cancelled.is_err() || Instant::now() >= deadline {
                cube.release_owner(tx);
                cancelled?;
                return Err(Error::LockTimeout(cube.name().to_string()));
            }
            if Instant::now() >= finish_at {
                self.finish_decided(cube.name());
                finish_at = Instant::now() + FINISH_DECIDED_AFTER;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }

    /// Sends the decision on each two-phase transaction with writes to cube
    /// `name` prepared here that the catalog has decided to the leader of
    /// its shard (`CommitTx` or `AbortTx`; one already finished does
    /// nothing). Those without a decision are left to their coordinator and
    /// the resolver. Sent from a thread of its own, one at a time per
    /// transaction: the owner's wait stays bounded by its own deadline
    /// however long the shard's leader takes to answer.
    fn finish_decided(&self, name: &str) {
        /// The transactions being finished (database, transaction, shard).
        static FINISHING: parking_lot::Mutex<Vec<(String, String, u32)>> = parking_lot::Mutex::new(Vec::new());
        let Some(remote) = self.remote.read().clone() else { return };
        let key = NameKey::new(name);
        let model = self.model();
        for ((txid, _), p) in model.prepared.iter() {
            if !p.writes.iter().any(|w| NameKey::new(&w.cube) == key) {
                continue;
            }
            let op = match model.decisions.get(txid) {
                Some(true) => Op::CommitTx { txid: txid.clone(), shard: p.shard },
                Some(false) => Op::AbortTx { txid: txid.clone(), shard: p.shard },
                None => continue,
            };
            let at = (self.name().to_string(), txid.clone(), p.shard);
            {
                let mut finishing = FINISHING.lock();
                if finishing.contains(&at) {
                    continue;
                }
                finishing.push(at.clone());
            }
            tracing::info!(%txid, shard = p.shard, ?op, cube = name, "two-phase commit: finishing a decided transaction for a cube's owner");
            let remote = remote.clone();
            let send = at.clone();
            let started = std::thread::Builder::new().name("saltydb-finish-decided".into()).spawn(move || {
                let (db, txid, shard) = &send;
                if let Err(e) = remote.execute(db, Some(*shard), vec![op]) {
                    tracing::warn!(%txid, error = %e, "two-phase commit: cannot finish yet");
                }
                FINISHING.lock().retain(|f| f != &send);
            });
            if started.is_err() {
                FINISHING.lock().retain(|f| f != &at);
            }
        }
    }

    /// Whether a two-phase transaction's writes to cube `name` are prepared
    /// on this node and not yet committed or aborted.
    fn has_prepared_writes(&self, name: &str) -> bool {
        let key = NameKey::new(name);
        self.model().prepared.values().any(|p| p.writes.iter().any(|w| NameKey::new(&w.cube) == key))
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

    /// Passes a cube transaction `from` owns here, the leader of its shard,
    /// to transaction `to` (see [`Remote::transfer_cube`]).
    pub fn transfer_cube(&self, cube: &Cube, from: u64, to: u64, lease: Duration) -> Result<()> {
        match cube.pass_owner(from, to, Some(lease)) {
            true => Ok(()),
            false => {
                Err(Error::invalid(format!("cube '{}' is no longer held for the work that passes it on", cube.name())))
            }
        }
    }

    /// Gives up the ownership of a cube taken with [`Self::own_cube`].
    pub fn release_cube(&self, cube: &Cube, holder: u64) {
        cube.release_owner(holder);
    }
}
