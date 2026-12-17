//! Start-up and the server side: the consensus groups started on a node, and the requests of other nodes served.

use super::*;

/// Starts the peer listener and this node's consensus groups.
pub fn start(registry: &Arc<Registry>, cluster: &Arc<Cluster>) -> Result<()> {
    *cluster.registry.lock() = Arc::downgrade(registry);
    let cfg = cluster.config();
    let listen = match &cfg.listen {
        Some(l) => l.clone(),
        None => cfg.node(&cfg.node_id).map(|n| n.address.clone()).unwrap_or_default(),
    };
    // (A certificate that cannot be read, or does not name this node, stops
    // the start.)
    let tls = cluster.peer_tls()?;
    // (Without TLS between machines the configuration was refused, unless
    // `Cluster.AllowUnencrypted` asked for it: said at every start.)
    let in_clear = cfg.unencrypted_addresses();
    if !in_clear.is_empty() {
        tracing::warn!(
            addresses = %in_clear.join(", "),
            "the nodes of the cluster speak without TLS (Cluster.AllowUnencrypted): what they send each other, the cells and the model, is readable on the network between them; give every node Cluster.Tls"
        );
    }
    let listener =
        TcpListener::bind(&listen).map_err(|e| Error::Config(format!("cannot bind peer address {listen}: {e}")))?;
    listener.set_nonblocking(true).map_err(io_err)?;
    tracing::info!(address = %listen, node = %cfg.node_id, "cluster peer protocol listening");
    // The other nodes' clocks, compared with this one's now and then.
    let watched = Arc::downgrade(cluster);
    let clocks = std::thread::Builder::new().name("saltydb-clocks".into()).spawn(move || loop {
        std::thread::sleep(CLOCK_EVERY);
        match watched.upgrade() {
            Some(c) if !c.stop.load(Ordering::Acquire) => c.measure_clocks(),
            _ => return,
        }
    });
    if let Err(e) = clocks {
        tracing::warn!(error = %e, "the nodes' clocks are not compared: its thread could not be started");
    }
    // The cube ownerships of the shards this node comes to lead, taken up
    // as it does (a grant or write that comes first waits for them).
    let watched = Arc::downgrade(cluster);
    let owners = std::thread::Builder::new().name("saltydb-owners".into()).spawn(move || loop {
        std::thread::sleep(Duration::from_millis(100));
        match watched.upgrade() {
            Some(c) if !c.stop.load(Ordering::Acquire) => c.settle_led(),
            _ => return,
        }
    });
    if let Err(e) = owners {
        tracing::warn!(error = %e, "ownerships are taken up by a new leader with its first write: its thread could not be started");
    }
    let weak = Arc::downgrade(registry);
    let c = cluster.clone();
    let handshakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let peers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    std::thread::Builder::new()
        .name("saltydb-peer-listener".into())
        .spawn(move || loop {
            if c.stop.load(Ordering::Acquire) {
                return;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    // (Connections that have not shown the secret yet are
                    // few at once: each holds a thread.)
                    if handshakes.load(Ordering::Acquire) >= MAX_HANDSHAKES
                        || peers.load(Ordering::Acquire) >= MAX_PEER_CONNECTIONS
                    {
                        drop(stream);
                        continue;
                    }
                    if handshakes.fetch_add(1, Ordering::AcqRel) >= MAX_HANDSHAKES {
                        handshakes.fetch_sub(1, Ordering::AcqRel);
                        drop(stream);
                        continue;
                    }
                    let (weak, c, handshakes, peers, tls) =
                        (weak.clone(), c.clone(), handshakes.clone(), peers.clone(), tls.clone());
                    let _ = std::thread::Builder::new()
                        .name("saltydb-peer".into())
                        .spawn(move || serve(stream, tls, weak, c, handshakes, peers));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => {
                    tracing::warn!(error = %e, "peer accept failed");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        })
        .map_err(io_err)?;

    // A membership recorded in a catalog (nodes joined or left since the
    // configuration was written) is what counts.
    for db in registry.databases() {
        if let Some(m) = db.model().cluster.clone() {
            cluster.apply_membership(&m);
        }
    }
    for db in registry.databases() {
        let mut groups: Vec<Group> = vec![None];
        groups.extend(cluster.membership().shards_of(cluster.me).into_iter().map(Some));
        for group in groups {
            let bootstrap = match group {
                None => cfg.is_catalog(),
                Some(s) => cluster.members(Some(s)).first() == Some(&cluster.me),
            };
            start_group(cluster, db, group, bootstrap)?;
        }
    }
    Ok(())
}

/// Longest wait for a node to acknowledge a piece of a snapshot (the last
/// one: to install it). A node that cannot be reached fails at once; this
/// only bounds one that accepted the piece and went silent.
pub(super) const SNAPSHOT_PIECE_TIMEOUT_MS: u64 = 10 * 60 * 1000;

/// Starts a consensus group of a database on this node; a fresh group is
/// initialized with its members when this node bootstraps it (the catalog
/// node, or a shard's first replica), otherwise its leader fills it.
pub(super) fn start_group(cluster: &Arc<Cluster>, db: &Arc<Database>, group: Group, bootstrap: bool) -> Result<()> {
    let cfg = cluster.config();
    // One group started at a time, and looked for again once it is this
    // one's turn: a node given a shard started its group as the membership
    // was applied and as the first entry for it came, both at once, two
    // groups writing the same files (a vote's file renamed away under the
    // other: the group stopped on the node, and the shard's change of
    // members waited out its time).
    let _starting = cluster.starting.lock();
    if cluster.raft(db.name(), group).is_some() {
        return Ok(());
    }
    // (The node stops: its groups were taken, under this lock, and one
    // started now would not be stopped.)
    if cluster.stop.load(Ordering::Acquire) {
        return Err(io_err("cluster stopped"));
    }
    let raft_config = Arc::new(
        openraft::Config {
            // A follower looks for a new leader when it has not heard from
            // the leader for the lease (the longest election timeout) plus
            // its own election timeout, drawn between the two: 0.75 to 1 s
            // with the default of 250 ms. A heartbeat every 100 ms.
            heartbeat_interval: 100.min(cfg.election_timeout_ms() * 2 / 5),
            election_timeout_min: cfg.election_timeout_ms(),
            election_timeout_max: cfg.election_timeout_ms() * 2,
            // By the size of the log unless a number of entries is
            // configured (see `watch_log_size`).
            snapshot_policy: match cfg.snapshot_every_entries {
                0 => openraft::SnapshotPolicy::Never,
                n => openraft::SnapshotPolicy::LogsSinceLast(n),
            },
            max_in_snapshot_log_to_keep: cfg.log_entries_to_keep,
            purge_batch_size: cfg.snapshot_every_entries().clamp(1, 256),
            // How long a piece of a snapshot may take to be acknowledged.
            // The last piece is acknowledged once the receiver has installed
            // the snapshot (a shard's runs: seconds to minutes); with the
            // library's 200 ms the sender gave up, sent the piece again, was
            // told the stream did not match and started over, until an
            // install happened to finish in time (a replica three entries
            // behind took 7 to over 30 s to catch up, for 90,000 cells).
            install_snapshot_timeout: SNAPSHOT_PIECE_TIMEOUT_MS,
            snapshot_max_chunk_size: SNAPSHOT_PIECE_BYTES as u64,
            // A follower that lost entries it had acknowledged (the end of
            // a log that is not synced, `SyncMode: Never`, at a crash) is
            // sent them again; without this its leader stops on finding it
            // behind what it acknowledged.
            allow_log_reversion: Some(true),
            ..Default::default()
        }
        .validate()
        .map_err(|e| Error::Config(format!("consensus configuration: {e}")))?,
    );
    let dir = crate::raft::group_dir(db, group);
    let log = LogStore::open(&dir, db.config().storage.sync_mode).map_err(io_err)?;
    if log.is_empty() && db.applied_lsn(group) > 0 {
        return Err(Error::Config(format!(
            "database '{}' holds data from before it joined the cluster; start cluster nodes with empty data directories",
            db.name()
        )));
    }
    #[cfg(test)]
    STARTED.lock().push(dir.clone());
    let fresh = log.is_empty();
    let sized = (cfg.snapshot_every_entries == 0).then(|| (log.clone(), cfg.snapshot_after_log_bytes()));
    let sm = StateMachine { db: Arc::downgrade(db), group, log: log.clone() };
    let log_of_group = log.clone();
    let net = NetFactory { cluster: Arc::downgrade(cluster), db: db.name().to_string(), group };
    let id = cluster.me;
    let raft = cluster
        .run(async move { Raft::new(id, raft_config, net, log, sm).await })?
        .map_err(|e| io_err(format!("cannot start consensus group: {e}")))?;
    if fresh && bootstrap {
        let members = crate::raft::members(&cluster.members(group));
        let r = raft.clone();
        let _ = cluster.run(async move { r.initialize(members).await })?;
    }
    if let Some((log, after)) = sized {
        cluster.handle.spawn(watch_log_size(raft.clone(), log, after));
    }
    // A group that stops on this node (a storage error) takes part in nothing
    // more until the server restarts: said, not left silent (robustness D1).
    let watched = raft.clone();
    let name = group_name(db.name(), group);
    let stopping = Arc::downgrade(cluster);
    let database = db.name().to_string();
    cluster.handle.spawn(async move {
        let mut metrics = watched.metrics();
        // (Whether this member was found left out of the group: see
        // `Cluster::retire_if_removed`. Asked as it is found left out, again
        // each time after it was taken back in; the catalog asks again when
        // it places the shard elsewhere after the group's change. A member
        // started from its log as the shard is placed back here is found
        // left out at once, and kept: were that the only time asked, a later
        // change dropping it again would leave it running.)
        let mut left = false;
        loop {
            if metrics.changed().await.is_err() {
                return;
            }
            let state = metrics.borrow_watched().running_state.clone();
            match state {
                Ok(()) => {
                    if let Some(c) = stopping.upgrade() {
                        let now = c.removed_from(&watched);
                        if now && !left {
                            c.retire_later(&database, group);
                        }
                        left = now;
                    }
                }
                Err(openraft::errors::Fatal::Stopped) => return,
                // (The node stops: entries held for a snapshot's install
                // are refused, and the group ends with a storage error.)
                Err(_) if stopping.upgrade().is_none_or(|c| c.stop.load(Ordering::Acquire)) => {
                    #[cfg(test)]
                    WATCHED.lock().push((name, false));
                    return;
                }
                Err(e) => {
                    #[cfg(test)]
                    WATCHED.lock().push((name.clone(), true));
                    tracing::error!(group = %name, error = %e, "a consensus group stopped on this node: it serves and votes no more until the server restarts");
                    return;
                }
            }
        }
    });
    let held = log_of_group.held_flag();
    cluster.logs.lock().insert((db.name().to_string(), group), log_of_group);
    cluster.groups.write().insert((db.name().to_string(), group), (raft, held));
    Ok(())
}

/// The directories groups were started on (tests: how many times each).
#[cfg(test)]
pub(super) static STARTED: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());

/// The groups that stopped with an error, and whether that was told
/// (tests).
#[cfg(test)]
pub(super) static WATCHED: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(super) fn started_at(dir: &std::path::Path) -> usize {
    STARTED.lock().iter().filter(|d| d.as_path() == dir).count()
}

/// Has a group build a snapshot once its log has grown by `after` bytes
/// since the last one, and by at least the size of that snapshot. A
/// snapshot is an image of everything the group holds: built every so many
/// entries, as the consensus library offers, a shard of tens of GB was
/// written out again after every ten thousand cell writes. This is the rule
/// checkpoints follow. Runs until the group shuts down.
async fn watch_log_size(raft: Raft, log: LogStore, after: u64) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (written, image) = log.since_snapshot();
        if written >= after.max(image) {
            if raft.trigger().snapshot().await.is_err() {
                return;
            }
            // Time for it to be built before the log is looked at again.
            tokio::time::sleep(Duration::from_secs(4)).await;
        } else if raft.metrics().borrow_watched().running_state.is_err() {
            return;
        }
    }
}

impl Cluster {
    /// Takes a piece of a snapshot a group's leader sends (see
    /// `Msg::Snapshot`): written to the transfer's own files, and with the
    /// last piece the snapshot is handed to the group's consensus, which
    /// installs it (or does not: this node has its entries already) before
    /// the piece is answered. A transfer is given up, and its files
    /// removed, when a piece of it fails or does not follow the one before
    /// it, when another transfer for the group begins, and when its
    /// snapshot is not installed.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn receive_piece(
        &self,
        db: &str,
        group: Group,
        raft: Raft,
        id: u64,
        offset: u64,
        bytes: Vec<u8>,
        end: Option<Box<SnapshotEnd>>,
    ) -> Result<Msg> {
        use tokio::io::{AsyncSeekExt, AsyncWriteExt};
        let key = (db.to_string(), group);
        let mut transfer = if offset == 0 {
            let log = self.logs.lock().get(&key).cloned().ok_or_else(|| io_err("the group is not started here"))?;
            // (The one before it first: its files are closed and removed.)
            drop(self.receiving.lock().remove(&key));
            let data = log.receive_snapshot().map_err(io_err)?;
            let files = match (data.data_path(), data.parts_dir()) {
                (Some(d), Some(p)) => (d.to_path_buf(), p.to_path_buf()),
                _ => return Err(io_err("a snapshot is received into files")),
            };
            Transfer { id, next: 0, data: Some(data), files, log }
        } else {
            let mut receiving = self.receiving.lock();
            match receiving.remove(&key) {
                Some(t) if t.id == id && t.next == offset => t,
                // (A piece of a transfer given up for this one: this one goes on.)
                Some(t) if t.id != id => {
                    receiving.insert(key, t);
                    return Err(io_err(format!("transfer {id:x} of a snapshot was given up for a later one")));
                }
                Some(t) => {
                    drop(receiving);
                    let expected = t.next;
                    drop(t);
                    return Err(io_err(format!(
                        "a piece of a snapshot at offset {offset} where {expected} was expected: the transfer is given up"
                    )));
                }
                None => return Err(io_err(format!("no transfer {id:x} of a snapshot is under way"))),
            }
        };
        let Some(mut data) = transfer.data.take() else { return Err(io_err("the transfer was given up")) };
        let len = bytes.len() as u64;
        let last = end.is_some();
        let written = self.run(async move {
            data.seek(std::io::SeekFrom::Start(offset)).await?;
            data.write_all(&bytes).await?;
            if last {
                data.shutdown().await?;
            }
            std::io::Result::Ok(data)
        })?;
        // (An error drops the transfer: its files go.)
        let data = written.map_err(io_err)?;
        transfer.next = offset + len;
        let Some(end) = end else {
            transfer.data = Some(data);
            self.keep_receiving(key, transfer)?;
            return Ok(Msg::SnapshotPiece);
        };
        let SnapshotEnd { vote, meta, bytes } = *end;
        if bytes != transfer.next {
            return Err(io_err(format!(
                "a snapshot of {bytes} bytes arrived as {}: the transfer is given up",
                transfer.next
            )));
        }
        let installed =
            self.run(async move { raft.install_full_snapshot(vote, Snapshot { meta, snapshot: data }).await })?;
        // (Its files go unless they are the group's snapshot now.)
        drop(transfer);
        match installed {
            Ok(r) => Ok(Msg::SnapshotOk(r)),
            Err(e) => Err(io_err(e)),
        }
    }

    /// Puts a transfer back once a piece of it is written, unless another
    /// transfer for the group began while the piece was written (the
    /// leader gave up waiting for it): that one goes on, and this one is
    /// given up with its files. Put back over it, it gave up the later
    /// transfer, removing the files its pieces had been written to.
    pub(super) fn keep_receiving(&self, key: (String, Group), transfer: Transfer) -> Result<()> {
        let mut receiving = self.receiving.lock();
        if receiving.contains_key(&key) {
            drop(receiving);
            let id = transfer.id;
            drop(transfer);
            return Err(io_err(format!("transfer {id:x} of a snapshot was given up for a later one")));
        }
        receiving.insert(key, transfer);
        Ok(())
    }
}

/// The consensus of the group a message is for, started here if it is not
/// yet (a node added to a shard group hears from its leader first), with
/// its log's flag of entries held (see `Cluster::refuse_while_held`).
pub(super) fn raft_for(
    registry: &Weak<Registry>,
    cluster: &Cluster,
    db: &str,
    group: Group,
) -> Result<(Raft, Arc<AtomicBool>)> {
    if let Some(g) = cluster.group(db, group) {
        return Ok(g);
    }
    let database = cluster.database(registry, db)?;
    // A shard's group is started here only once the database keeps the
    // shard: its leader may send the first entries before this node has the
    // catalog record that gives it the shard, and the database refuses to
    // apply them (a storage error: the group stopped on the node). The
    // leader tries again a moment later.
    if let Some(s) = group {
        if !database.holds_shard(s) {
            return Err(io_err(format!("{} is not held here yet", group_name(db, group))));
        }
    }
    // Nor once the group is placed elsewhere (the catalog's: the node was
    // removed): a member shut down as it left the group
    // (`Cluster::retire_if_removed`) is not started again by a message sent
    // before the change.
    if !cluster.members(group).contains(&cluster.me) {
        return Err(io_err(format!("{} is no longer held here", group_name(db, group))));
    }
    let this = cluster.this.lock().upgrade().ok_or_else(|| io_err("cluster stopped"))?;
    start_group(&this, &database, group, false)?;
    cluster.group(db, group).ok_or_else(|| io_err(format!("{} is not running here", group_name(db, group))))
}

pub(super) const MAX_PEER_CONNECTIONS: usize = 512;
pub(super) const PEER_FRAME_TIMEOUT: Duration = Duration::from_secs(30);

struct ActivePeer(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for ActivePeer {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) fn serve(
    s: TcpStream,
    tls: Option<Arc<PeerTls>>,
    registry: Weak<Registry>,
    cluster: Arc<Cluster>,
    handshakes: Arc<std::sync::atomic::AtomicUsize>,
    peers: Arc<std::sync::atomic::AtomicUsize>,
) {
    serve_with_timeout(s, tls, registry, cluster, handshakes, peers, PEER_FRAME_TIMEOUT);
}

pub(super) fn serve_with_timeout(
    s: TcpStream,
    tls: Option<Arc<PeerTls>>,
    registry: Weak<Registry>,
    cluster: Arc<Cluster>,
    handshakes: Arc<std::sync::atomic::AtomicUsize>,
    peers: Arc<std::sync::atomic::AtomicUsize>,
    frame_timeout: Duration,
) {
    let _ = s.set_nonblocking(false);
    let _ = s.set_nodelay(true);
    watch_peer(&s);
    // (The TLS handshake and the secret's, within one deadline.)
    let deadline = Instant::now() + HANDSHAKE_DEADLINE;
    let wire = match tls {
        None => Ok(Wire::Plain(s)),
        Some(tls) => tls.accept(s, deadline),
    };
    let admitted = match wire {
        Ok(mut wire) => admit(&mut wire, &cluster, deadline).then_some(wire),
        Err(_) => None,
    };
    handshakes.fetch_sub(1, Ordering::AcqRel);
    let Some(mut s) = admitted else { return };
    if peers.fetch_add(1, Ordering::AcqRel) >= MAX_PEER_CONNECTIONS {
        peers.fetch_sub(1, Ordering::AcqRel);
        return;
    }
    let _active = ActivePeer(peers);
    loop {
        let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
        let mut len = [0u8; 4];
        match s.read(&mut len[..1]) {
            Ok(0) => return,
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if cluster.stop.load(Ordering::Acquire) {
                    return;
                }
                continue;
            }
            Err(_) => return,
        }
        let _ = s.set_read_timeout(Some(frame_timeout));
        if s.read_exact(&mut len[1..]).is_err() {
            return;
        }
        let msg = match read_frame_body(&mut s, len) {
            Ok(m) => m,
            Err(_) => return,
        };
        if cluster.stop.load(Ordering::Acquire) {
            return;
        }
        let reply = handle(&registry, &cluster, msg).unwrap_or_else(|e| Msg::Error((&e).into()));
        if write_msg(&mut s, &reply).is_err() {
            return;
        }
    }
}

/// The model as a sandbox shows it on this node, once the node has applied
/// the changes the asking node saw (the sandbox's revision).
pub(super) fn sandbox_view(
    db: &Arc<Database>,
    (owner, name, revision): (String, String, u64),
) -> Result<Arc<saltydb_core::Model>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let model = db.model();
        match model.sandbox(&owner, &name) {
            Some(s) if s.revision() >= revision => return Ok(s.view(&model)),
            _ if Instant::now() >= deadline => {
                return Err(io_err(format!("sandbox '{name}' is not up to date on this node")));
            }
            _ => std::thread::sleep(Duration::from_millis(2)),
        }
    }
}

pub(super) fn handle(registry: &Weak<Registry>, cluster: &Cluster, msg: Msg) -> Result<Msg> {
    // Forwarded requests take their place among this node's own: reads at
    // once, writes on the cores reads leave (see `admission`). Consensus
    // traffic is never held.
    let admitted = match &msg {
        Msg::Execute { .. } | Msg::LockCube { .. } => Some(false),
        Msg::ReadCells { .. }
        | Msg::LeafCells { .. }
        | Msg::ExecuteMdx { .. }
        | Msg::CubeCells { .. }
        | Msg::CubeCount { .. } => Some(true),
        _ => None,
    };
    let admission = admitted.and_then(|_| registry.upgrade()).map(|r| r.admission.clone());
    let _permit = admission.as_ref().zip(admitted).map(|(a, read)| a.enter(read));
    answer(registry, cluster, msg)
}

/// A peer's message answered, once admitted (see `handle`). A read this
/// node routes to the leader of a group, and finds itself the leader
/// (elected while the read was routed), is answered here too.
pub(super) fn answer(registry: &Weak<Registry>, cluster: &Cluster, msg: Msg) -> Result<Msg> {
    Ok(match msg {
        Msg::Append { db, group, req } => {
            let (raft, held) = raft_for(registry, cluster, &db, group)?;
            Cluster::refuse_while_held(&held, &db, group)?;
            // Word from the leader only once the consensus has taken the
            // request as its leader's (a heartbeat of an old term, refused
            // with a higher vote, is not): taken as sent when it came, and
            // the position committed never lowered by a late one.
            let (came, commit) = (Instant::now(), req.leader_commit);
            match cluster.run(async move { raft.append_entries(req).await })? {
                Ok(r) => {
                    if let Some(c) = commit.filter(|_| !matches!(r, Err(AppendError::HigherVote(_)))) {
                        let mut contact = cluster.contact.lock();
                        let kept = contact.entry((db.clone(), group)).or_insert((came, c.index));
                        *kept = (kept.0.max(came), kept.1.max(c.index));
                    }
                    Msg::AppendOk(r.into())
                }
                Err(e) => return Err(io_err(e)),
            }
        }
        Msg::Vote { db, group, req } => {
            let (raft, held) = raft_for(registry, cluster, &db, group)?;
            Cluster::refuse_while_held(&held, &db, group)?;
            match cluster.run(async move { raft.vote(req).await })? {
                Ok(r) => Msg::VoteOk(r),
                Err(e) => return Err(io_err(e)),
            }
        }
        Msg::PreVote { db, group, req } => {
            let (raft, held) = raft_for(registry, cluster, &db, group)?;
            Cluster::refuse_while_held(&held, &db, group)?;
            match cluster.run(async move { raft.pre_vote(req).await })? {
                Ok(r) => Msg::VoteOk(r),
                Err(e) => return Err(io_err(e)),
            }
        }
        Msg::TransferLeader { db, group, req } => {
            let (raft, held) = raft_for(registry, cluster, &db, group)?;
            Cluster::refuse_while_held(&held, &db, group)?;
            match cluster.run(async move { raft.handle_transfer_leader(req).await })? {
                Ok(r) => Msg::TransferLeaderOk(r),
                Err(e) => return Err(io_err(e)),
            }
        }
        Msg::Snapshot { db, group, id, offset, data, end } => {
            let (raft, held) = raft_for(registry, cluster, &db, group)?;
            Cluster::refuse_while_held(&held, &db, group)?;
            cluster.receive_piece(&db, group, raft, id, offset, data.0, end)?
        }
        Msg::Execute { db, group, ops, holder, owns, catalog, user } => {
            let db = cluster.database(registry, &db)?;
            // (A shard's write: the catalog's own changes are proposed
            // where they are applied.)
            if group.is_some() {
                db.await_catalog(catalog)?;
            }
            match saltydb_core::audit::acting_as(user, || {
                cluster.write_local(&db, group, ops, &saltydb_core::Holder { tx: holder, owns })
            })? {
                Routed::Done(r) => Msg::Executed(r),
                Routed::NotLeader(leader) => Msg::NotLeader { leader },
            }
        }
        Msg::AppliedHere { db, shard, index } => Msg::Applied(cluster.applied_here(&db, shard, index)),
        Msg::GroupVoters { db, group } => Msg::Voters(cluster.committed_voters(&db, group)),
        Msg::CatalogPosition { db } => Msg::CatalogAt(cluster.database(registry, &db)?.last_lsn()),
        Msg::Clock => Msg::ClockAt(saltydb_core::time::now_ms()),
        Msg::LockCube { db, cube, holder, wait_ms, lease_ms, catalog } => {
            let db = cluster.database(registry, &db)?;
            db.await_catalog(catalog)?;
            match cluster.lock_local(
                &db,
                &cube,
                holder,
                Duration::from_millis(wait_ms),
                Duration::from_millis(lease_ms),
            )? {
                Routed::Done(lsn) => Msg::Locked { lsn },
                Routed::NotLeader(leader) => Msg::NotLeader { leader },
            }
        }
        Msg::RenewCube { db, cube, shard, holder, lease_ms } => {
            let db = cluster.database(registry, &db)?;
            match cluster.renew_local(&db, &cube, shard, holder, Duration::from_millis(lease_ms))? {
                Routed::Done(kept) => Msg::Applied(kept),
                Routed::NotLeader(leader) => Msg::NotLeader { leader },
            }
        }
        Msg::TransferCube { db, cube, shard, from, to, lease_ms } => {
            let db = cluster.database(registry, &db)?;
            match cluster.transfer_local(&db, &cube, shard, (from, to), Duration::from_millis(lease_ms))? {
                Routed::Done(()) => Msg::Ok,
                Routed::NotLeader(leader) => Msg::NotLeader { leader },
            }
        }
        Msg::UnlockCube { db, cube, holder } => {
            let db = cluster.database(registry, &db)?;
            match cluster.unlock_local(&db, &cube, holder)? {
                Routed::Done(()) => Msg::Ok,
                Routed::NotLeader(leader) => Msg::NotLeader { leader },
            }
        }
        Msg::CubeCells { db, cube, start, limit } => {
            let db = cluster.database(registry, &db)?;
            let model = db.model();
            let c = model.cube(&cube)?;
            if !cluster.serves_reads(db.name(), c.shard()) {
                return Ok(Msg::NotLeader { leader: cluster.leader_hint(db.name(), Some(c.shard())) });
            }
            Msg::CellPage(c.stored_cells_page(start as usize, limit as usize)?)
        }
        Msg::CubeCount { db, cube } => {
            let db = cluster.database(registry, &db)?;
            let model = db.model();
            let c = model.cube(&cube)?;
            if !cluster.serves_reads(db.name(), c.shard()) {
                return Ok(Msg::NotLeader { leader: cluster.leader_hint(db.name(), Some(c.shard())) });
            }
            let (n, t) = c.stored_cells();
            Msg::Count((n + t) as u64)
        }
        Msg::ShardApplied { db, shard, index } => match cluster.applied_everywhere_local(&db, shard, index)? {
            Routed::Done(b) => Msg::Applied(b),
            Routed::NotLeader(leader) => Msg::NotLeader { leader },
        },
        Msg::ChangeGroup { db, group, members } => match cluster.change_group_local(&db, group, &members)? {
            Routed::Done(()) => Msg::Ok,
            Routed::NotLeader(leader) => Msg::NotLeader { leader },
        },
        Msg::ShardOwners { db, shard } => Msg::Owners(cluster.database(registry, &db)?.owners_of_shard(shard)),
        Msg::ReadCells { db, cube, coords, sandbox, catalog } => {
            let refs = coords.refs();
            let db = cluster.database(registry, &db)?;
            db.await_catalog(catalog)?;
            let pin = saltydb_core::ReadPin::default();
            let model = db.model();
            let c = model.cube(&cube)?;
            // (Asked of the leader, not of any copy that thinks itself
            // current: it may be behind what the asking node has seen.)
            if !db.leads(c) || !pin.run(|| db.serves_reads(c)) {
                return Ok(Msg::NotLeader { leader: cluster.leader_hint(db.name(), Some(c.shard())) });
            }
            // (Routed: the cells' rules may read cubes led by other nodes.)
            let cells = pin.run(|| {
                db.routed(|| match sandbox {
                    None => model.read_many(c, &refs),
                    Some(sandbox) => {
                        let view = sandbox_view(&db, sandbox)?;
                        let c = view.cube(&cube)?;
                        // (Together, as outside a sandbox: totals of one
                        // request are summed as a slice, not each alone.)
                        view.read_many(c, &refs)
                    }
                })
            })?;
            Msg::CellsAt { cells, positions: db.positions_read(&pin) }
        }
        Msg::LeafCells { db, cube, under, catalog } => {
            let db = cluster.database(registry, &db)?;
            db.await_catalog(catalog)?;
            let pin = saltydb_core::ReadPin::default();
            let model = db.model();
            let c = model.cube(&cube)?;
            if !db.leads(c) || !pin.run(|| db.serves_reads(c)) {
                return Ok(Msg::NotLeader { leader: cluster.leader_hint(db.name(), Some(c.shard())) });
            }
            let leaves = pin.run(|| saltydb_core::spread::stored_leaves(&model, c, &under))?;
            let leaves = LeafCells::of(&leaves, c.dimensions().len())?;
            Msg::LeavesAt { leaves, positions: db.positions_read(&pin) }
        }
        Msg::ExecuteMdx { db, mdx: text, strict_names, identity, sandbox, session_subsets, catalog } => {
            let identity = identity.map_or_else(crate::auth::Identity::system, |(user, groups, admin)| {
                crate::auth::Identity { user, groups, admin }
            });
            let db = cluster.database(registry, &db)?;
            db.await_catalog(catalog)?;
            let mut model = match sandbox {
                Some(sandbox) => sandbox_view(&db, sandbox)?,
                None => db.model(),
            };
            if !session_subsets.is_empty() {
                model = Arc::new(model.with_session_subsets(&session_subsets));
            }
            let query = mdx::parse_query(&text)?;
            let cube = model.cube(&query.cube.cube)?.clone();
            let pin = saltydb_core::ReadPin::default();
            if !db.leads(&cube) || !pin.run(|| db.serves_reads(&cube)) {
                return Ok(Msg::NotLeader { leader: cluster.leader_hint(db.name(), Some(cube.shard())) });
            }
            let opts = MdxOptions {
                strict_names,
                conceal_unknown_members: crate::config::security(&db).hide_unknown_members,
                ..Default::default()
            };
            let read = pin.clone();
            let result = match db.executor_for_cube(cube.name()) {
                Some(ex) => {
                    // (The snapshot here, not on the shard's worker: see
                    // mdx::take_snapshot.)
                    let taken = mdx::take_snapshot(&model, &query)?;
                    let (m, d) = (model.clone(), db.clone());
                    ex.run(move || {
                        pin.run(|| {
                            let p = identity.principal();
                            let filter = saltydb_core::security::ElementFilter::new(&m, &p);
                            mdx::execute_taken(&m, &query, opts, &filter, Some(&*d), None, Some(taken))
                        })
                    })
                }
                None => pin.run(|| {
                    let p = identity.principal();
                    let filter = saltydb_core::security::ElementFilter::new(&model, &p);
                    mdx::execute_with(&model, &query, opts, &filter, Some(&*db))
                }),
            }?;
            Msg::Cellset(WireCellset { positions: db.positions_read(&read), ..result.into() })
        }
        other => return Err(io_err(format!("unexpected request {other:?}"))),
    })
}
