//! The consensus network: Raft messages sent to a peer.

use super::*;
use tokio::io::AsyncReadExt;

pub struct NetFactory {
    pub(super) cluster: Weak<Cluster>,
    pub(super) db: String,
    pub(super) group: Group,
}

pub struct Net {
    cluster: Weak<Cluster>,
    db: String,
    group: Group,
    target: NodeId,
}

impl RaftNetworkFactory<TypeConfig> for NetFactory {
    type Network = Net;

    async fn new_client(&mut self, target: NodeId, _node: &BasicNode) -> Net {
        Net { cluster: self.cluster.clone(), db: self.db.clone(), group: self.group, target }
    }
}

pub(super) type RpcErr = RPCError<TypeConfig>;

fn unreachable(e: impl std::fmt::Display) -> Unreachable<TypeConfig> {
    Unreachable::<TypeConfig>::from_string(e.to_string())
}

/// What a follower answered to entries sent to it, as it travels (the
/// consensus library's own answer is not one it writes out).
#[derive(Debug, Serialize, Deserialize)]
pub(super) enum Appended {
    /// Taken: the last entry the follower has of those sent.
    Upto(Option<LogId>),
    /// The entry before those sent is not in the follower's log, with
    /// entries of its log to find where the two part.
    Conflict(LogId, Option<Vec<LogId>>),
    /// The follower has seen a higher vote.
    HigherVote(Vote),
}

impl From<AppendResult<TypeConfig>> for Appended {
    fn from(r: AppendResult<TypeConfig>) -> Appended {
        match r {
            Ok(upto) => Appended::Upto(upto),
            Err(AppendError::Conflict { log_id, hint }) => Appended::Conflict(log_id, hint.map(|h| h.log_ids)),
            Err(AppendError::HigherVote(vote)) => Appended::HigherVote(vote),
        }
    }
}

impl From<Appended> for AppendResult<TypeConfig> {
    fn from(a: Appended) -> AppendResult<TypeConfig> {
        match a {
            Appended::Upto(upto) => Ok(upto),
            Appended::Conflict(log_id, hint) => {
                Err(AppendError::Conflict { log_id, hint: hint.map(ConflictHint::new) })
            }
            Appended::HigherVote(vote) => Err(AppendError::HigherVote(vote)),
        }
    }
}

/// A transfer's number: no other transfer of this node, nor one of
/// another, has it.
fn transfer_id(me: NodeId) -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    (now << 16) ^ (me << 48) ^ NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Net {
    /// Sends a consensus message and waits for its reply as long as the
    /// sender itself does (a thread must not stay parked on a node that
    /// has stopped answering).
    async fn send(&self, msg: Msg, option: &RPCOption) -> std::result::Result<Msg, Error> {
        let cluster = self.cluster.upgrade().ok_or_else(|| io_err("cluster stopped"))?;
        let name = cluster.node_name(self.target).ok_or_else(|| io_err("unknown node"))?;
        let limit = option.hard_ttl().max(Duration::from_millis(200));
        tokio::task::spawn_blocking(move || cluster.call(&name, &msg, true, Wait::For(limit))).await.map_err(io_err)?
    }
}

impl RaftNetworkV2<TypeConfig> for Net {
    type SnapshotData = SnapshotData;

    /// How long replication to a node that could not be reached pauses
    /// before it tries again (the library's default starts at 200 ms and
    /// doubles up to a second): a node that is back hears from its leaders
    /// within this time, well before it would look for leaders of its own.
    fn backoff(&self) -> Option<openraft::network::Backoff> {
        Some(openraft::network::Backoff::new(std::iter::repeat(Duration::from_millis(150))))
    }

    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<TypeConfig>,
        option: RPCOption,
    ) -> std::result::Result<AppendResult<TypeConfig>, RpcErr> {
        match self.send(Msg::Append { db: self.db.clone(), group: self.group, req: rpc }, &option).await {
            Ok(Msg::AppendOk(r)) => Ok(r.into()),
            Ok(other) => Err(RPCError::Unreachable(unreachable(format!("unexpected reply {other:?}")))),
            Err(e) => Err(RPCError::Unreachable(unreachable(e))),
        }
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> std::result::Result<VoteResponse<TypeConfig>, RpcErr> {
        match self.send(Msg::Vote { db: self.db.clone(), group: self.group, req: rpc }, &option).await {
            Ok(Msg::VoteOk(r)) => Ok(r),
            Ok(other) => Err(RPCError::Unreachable(unreachable(format!("unexpected reply {other:?}")))),
            Err(e) => Err(RPCError::Unreachable(unreachable(e))),
        }
    }

    /// Whether the node would vote for this one, asked without raising
    /// anyone's term (the library's own default grants it unasked).
    async fn pre_vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> std::result::Result<VoteResponse<TypeConfig>, RpcErr> {
        match self.send(Msg::PreVote { db: self.db.clone(), group: self.group, req: rpc }, &option).await {
            Ok(Msg::VoteOk(r)) => Ok(r),
            Ok(other) => Err(RPCError::Unreachable(unreachable(format!("unexpected reply {other:?}")))),
            Err(e) => Err(RPCError::Unreachable(unreachable(e))),
        }
    }

    /// A leader hands the group over: a leader that a change of members
    /// left out tells the member with the most of the log to take over, so
    /// the group is not without a leader for an election timeout.
    async fn transfer_leader(
        &mut self,
        req: TransferLeaderRequest<TypeConfig>,
        option: RPCOption,
    ) -> std::result::Result<TransferLeaderResponse<TypeConfig>, RpcErr> {
        match self.send(Msg::TransferLeader { db: self.db.clone(), group: self.group, req }, &option).await {
            Ok(Msg::TransferLeaderOk(r)) => Ok(r),
            Ok(other) => Err(RPCError::Unreachable(unreachable(format!("unexpected reply {other:?}")))),
            Err(e) => Err(RPCError::Unreachable(unreachable(e))),
        }
    }

    /// Sends a snapshot: its bytes a piece at a time, each acknowledged
    /// before the next is read (a snapshot can be as large as the shard),
    /// the last with the snapshot's metadata and the leader's vote. The
    /// node installs the snapshot on the last piece and answers it only
    /// then. A transfer that fails anywhere is begun again from its start
    /// by the consensus library, under a new number.
    async fn full_snapshot(
        &mut self,
        vote: Vote,
        snapshot: Snapshot,
        cancel: impl std::future::Future<Output = ReplicationClosed> + Send + 'static,
        option: RPCOption,
    ) -> std::result::Result<SnapshotResponse<TypeConfig>, StreamingError<TypeConfig>> {
        let me = self.cluster.upgrade().map_or(0, |c| c.me);
        let id = transfer_id(me);
        let size = option.snapshot_chunk_size().unwrap_or(SNAPSHOT_PIECE_BYTES).clamp(1, SNAPSHOT_PIECE_BYTES);
        let Snapshot { meta, snapshot: mut data } = snapshot;
        let sending = async {
            let mut offset = 0u64;
            // (A piece is read ahead of the one sent: the last piece is
            // known for the last when it is sent, and is never empty but
            // for a snapshot of no bytes.)
            let mut piece =
                read_piece(&mut data, size).await.map_err(|e| StreamingError::Unreachable(unreachable(e)))?;
            loop {
                let next = if piece.len() < size {
                    Vec::new()
                } else {
                    read_piece(&mut data, size).await.map_err(|e| StreamingError::Unreachable(unreachable(e)))?
                };
                let last = next.is_empty();
                let len = piece.len() as u64;
                let msg = Msg::Snapshot {
                    db: self.db.clone(),
                    group: self.group,
                    id,
                    offset,
                    data: crate::raft::Bytes(std::mem::take(&mut piece)),
                    end: last.then(|| Box::new(SnapshotEnd { vote, meta: meta.clone(), bytes: offset + len })),
                };
                match self.send(msg, &option).await {
                    Ok(Msg::SnapshotOk(r)) if last => return Ok(r),
                    Ok(Msg::SnapshotPiece) if !last => {}
                    Ok(other) => {
                        return Err(StreamingError::Unreachable(unreachable(format!("unexpected reply {other:?}"))))
                    }
                    Err(e) => return Err(StreamingError::Unreachable(unreachable(e))),
                }
                offset += len;
                piece = next;
            }
        };
        tokio::select! {
            sent = sending => sent,
            closed = cancel => Err(StreamingError::Closed(closed)),
        }
    }
}

/// The next `size` bytes of a snapshot (fewer at its end).
async fn read_piece(data: &mut SnapshotData, size: usize) -> std::io::Result<Vec<u8>> {
    let mut piece = vec![0u8; size];
    let mut have = 0;
    while have < size {
        match data.read(&mut piece[have..]).await? {
            0 => break,
            n => have += n,
        }
    }
    piece.truncate(have);
    Ok(piece)
}
