//! Cluster peer protocol and consensus routing (sharding stages S2/S3, see
//! `docs/design/sharding.md`).
//!
//! Nodes talk over TCP with length-prefixed CBOR frames: `u32` little-endian
//! length, then one CBOR-encoded [`Msg`]. Every connection starts with a
//! handshake in which both nodes prove that they know the cluster secret
//! (`Greet`, `Prove`, `Proof`); afterwards it carries request/response
//! pairs. Clients keep a small pool of connections per peer.
//!
//! * `Append` / `Vote`: Raft messages of a consensus group (see `raft.rs`).
//! * `Execute`: a transaction for a group's leader (catalog: model changes;
//!   shard: cell writes). A node that is not the leader answers `NotLeader`
//!   with the leader it knows; callers follow the hint (and wait out
//!   elections).
//! * `ReadCells`, `ExecuteMdx`: served by the leader of the shard (MDX
//!   pushdown: the cellset is materialized next to the cells).

use std::collections::{BTreeSet, HashMap};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crate::config::ClusterConfig;
use openraft::async_runtime::WatchReceiver;
use openraft::errors::{ClientWriteError, RPCError, RaftError, ReplicationClosed, StreamingError, Unreachable};
use openraft::network::{RPCOption, RaftNetworkFactory, RaftNetworkV2};
use openraft::raft::{
    AppendEntriesRequest, AppendError, AppendResult, ConflictHint, SnapshotResponse, TransferLeaderRequest,
    TransferLeaderResponse, VoteRequest, VoteResponse,
};
use openraft::BasicNode;
use parking_lot::{Mutex, RwLock};
use saltydb_core::mdx::{self, AxisMember, AxisResult, CellsetResult, MdxOptions};
use saltydb_core::{
    CellValue, ClusterMembership, Database, ElementId, Error, MemberNode, Model, Op, Remote, RemoteExecuted, Result,
};
use serde::{Deserialize, Serialize};

use crate::peer_wire::{PeerTls, Wire};
use crate::raft::{Cmd, Group, LogId, LogStore, NodeId, Raft, Snapshot, SnapshotMeta, StateMachine, TypeConfig, Vote};
use crate::snapshot::SnapshotData;
use crate::Registry;
use saltydb_core::places::{LeafCells, Places};

const MAX_FRAME: usize = 1 << 30;
/// Longest a consensus write may wait for a quorum.
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Serialize, Deserialize)]
enum Msg {
    /// The handshake: the connecting node names itself and sends a nonce;
    /// the node it reaches answers `Prove`, the connecting node `Proof`,
    /// and the secret itself never travels (security M3).
    Greet {
        node: String,
        nonce: Vec<u8>,
    },
    /// The reached node's nonce, and its proof that it knows the secret.
    Prove {
        nonce: Vec<u8>,
        mac: Vec<u8>,
    },
    /// The connecting node's proof that it knows the secret.
    Proof {
        mac: Vec<u8>,
    },
    Ok,
    Append {
        db: String,
        group: Group,
        req: AppendEntriesRequest<TypeConfig>,
    },
    AppendOk(net::Appended),
    Vote {
        db: String,
        group: Group,
        req: VoteRequest<TypeConfig>,
    },
    VoteOk(VoteResponse<TypeConfig>),
    /// Whether the node would vote for the sender (answered `VoteOk`).
    PreVote {
        db: String,
        group: Group,
        req: VoteRequest<TypeConfig>,
    },
    /// The group's leader hands the group over to one of its members.
    TransferLeader {
        db: String,
        group: Group,
        req: TransferLeaderRequest<TypeConfig>,
    },
    TransferLeaderOk(TransferLeaderResponse<TypeConfig>),
    /// A piece of a snapshot the group's leader sends: the bytes at
    /// `offset` of transfer `id`, the pieces of a transfer in order.
    /// Answered `SnapshotPiece`; the last piece (`end`) once the snapshot
    /// is installed, with `SnapshotOk`.
    Snapshot {
        db: String,
        group: Group,
        id: u64,
        offset: u64,
        data: crate::raft::Bytes,
        end: Option<Box<SnapshotEnd>>,
    },
    SnapshotPiece,
    SnapshotOk(SnapshotResponse<TypeConfig>),
    /// A transaction for the group's leader to commit, on behalf of
    /// transaction `holder` (0: none; see `Remote::execute_as`).
    Execute {
        db: String,
        group: Group,
        ops: Vec<Op>,
        holder: u64,
        /// Who made the change (logged with it where it is applied).
        user: Option<String>,
        /// The catalog position of the node asking: the node answering
        /// waits until its own catalog has reached it (0: not given).
        catalog: u64,
    },
    Executed(RemoteExecuted),
    /// Ownership of a cube for a read-modify-write on another node, taken
    /// at the leader of its shard for `lease_ms` at most.
    LockCube {
        db: String,
        cube: String,
        holder: u64,
        wait_ms: u64,
        lease_ms: u64,
        /// The catalog position of the node asking: the node answering
        /// waits until its own catalog has reached it (0: not given).
        catalog: u64,
    },
    /// The shard log position the leader had applied when it granted a lock.
    Locked {
        lsn: u64,
    },
    UnlockCube {
        db: String,
        cube: String,
        holder: u64,
    },
    /// Keeps a cube for the transaction that owns it at the leader of
    /// `shard` (see `Remote::renew_cube`).
    RenewCube {
        db: String,
        cube: String,
        shard: u32,
        holder: u64,
        lease_ms: u64,
    },
    /// A page of a cube's stored cells (cube moves).
    CubeCells {
        db: String,
        cube: String,
        start: u64,
        limit: u64,
    },
    CellPage(Vec<saltydb_core::CellWrite>),
    CubeCount {
        db: String,
        cube: String,
    },
    Count(u64),
    /// Whether every replica of a shard has applied its log to `index`.
    ShardApplied {
        db: String,
        shard: u32,
        index: u64,
    },
    Applied(bool),
    /// For the group's leader: these nodes become its members (new ones are
    /// first added as learners and caught up).
    ChangeGroup {
        db: String,
        group: Group,
        members: Vec<MemberNode>,
    },
    NotLeader {
        leader: Option<NodeId>,
    },
    /// `sandbox`: read as this sandbox shows the cells (owner, name and
    /// the revision the asking node saw). Answered `CellsAt`, with the
    /// positions of the shards read.
    ReadCells {
        db: String,
        cube: String,
        coords: Places,
        sandbox: Option<(String, String, u64)>,
        /// The catalog position of the node asking: the node answering
        /// waits until its own catalog has reached it (0: not given).
        catalog: u64,
    },
    CellsAt {
        cells: Vec<CellValue>,
        positions: Vec<(u32, u64)>,
    },
    /// Answered `LeavesAt`, as `ReadCells` is.
    LeafCells {
        db: String,
        cube: String,
        under: Vec<ElementId>,
        /// The catalog position of the node asking: the node answering
        /// waits until its own catalog has reached it (0: not given).
        catalog: u64,
    },
    LeavesAt {
        leaves: LeafCells,
        positions: Vec<(u32, u64)>,
    },
    ExecuteMdx {
        db: String,
        mdx: String,
        strict_names: bool,
        identity: Option<(String, Vec<String>, bool)>,
        /// The sandbox the query reads through: owner, name and the
        /// revision the asking node saw.
        sandbox: Option<(String, String, u64)>,
        /// The subsets of the asking session.
        session_subsets: Vec<crate::session_subsets::Entry>,
        /// The catalog position of the node asking: the node answering
        /// waits until its own catalog has reached it (0: not given).
        catalog: u64,
    },
    Cellset(WireCellset),
    Error(WireError),
    /// How far the catalog of the node asked has got (its leader, as the
    /// node asking knows it).
    CatalogPosition {
        db: String,
    },
    CatalogAt(u64),
    /// The time on the node asked (`ClockAt`: milliseconds since 1970 by
    /// its system clock), to compare the nodes' clocks.
    Clock,
    ClockAt(u64),
    /// The cubes of a shard the node asked knows to be owned (see
    /// `Database::owners_of_shard`), asked by a new leader of the shard.
    ShardOwners {
        db: String,
        shard: u32,
    },
    /// Cube, owner, and the milliseconds left of its lease.
    Owners(Vec<(String, u64, u64)>),
    /// Whether the node asked has applied a shard's log to `index`.
    AppliedHere {
        db: String,
        shard: u32,
        index: u64,
    },
    /// The voters of a group as the node asked last applied its members
    /// (`Voters(None)`: its member has not applied the members it has, or
    /// it has none), to tell a member left out that never heard so.
    GroupVoters {
        db: String,
        group: Group,
    },
    Voters(Option<Vec<NodeId>>),
}

mod frame;
mod net;
mod serve;
mod wire;
use frame::*;
pub use net::{Net, NetFactory};
pub use serve::start;
use serve::*;
pub use wire::WireError;
use wire::*;

// ---------------------------------------------------------------------------
// Cluster
// ---------------------------------------------------------------------------

struct Peer {
    id: String,
    address: String,
    pool: Mutex<Vec<Wire>>,
    /// The node could not be reached: until this time a connection to it is
    /// given only the short time of a probe, so the requests routed
    /// meanwhile go on to another node quickly instead of each waiting for
    /// a connection of its own to time out.
    down_until: Mutex<Option<Instant>>,
}

/// How long a connection to another node may take to open (they are on one
/// network: a node that does not answer in this time is down).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a node that could not be reached is taken to be down: it is
/// still tried, but with the short timeout of a probe.
const DOWN_FOR: Duration = Duration::from_secs(1);
/// How long a connection to a node taken to be down may take to open. A
/// node that is back answers in less than a millisecond on one network; a
/// node that is gone costs each request this long instead of the full
/// timeout. (Such a node is never skipped: the first attempt after it is
/// back must reach it, or it stays without word from its leaders long
/// enough to call elections of its own.)
const PROBE_TIMEOUT: Duration = Duration::from_millis(100);

/// Makes a connection between nodes notice a peer that has gone silent
/// (crashed machine, cut cable: nothing closes the connection): the peer
/// is probed once the connection has been quiet for a second, and data
/// it does not acknowledge within three fails the connection. Without it a
/// request sent to such a node waits for the read timeout. A busy peer
/// still answers probes, so long requests are not affected.
fn watch_peer(s: &TcpStream) {
    let sock = socket2::SockRef::from(s);
    let probes = socket2::TcpKeepalive::new().with_time(Duration::from_secs(1)).with_interval(Duration::from_secs(1));
    #[cfg(not(windows))]
    let probes = probes.with_retries(2);
    let _ = sock.set_tcp_keepalive(&probes);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let _ = sock.set_tcp_user_timeout(Some(Duration::from_secs(3)));
}

/// Outcome of a request a node could not serve because it does not lead the
/// group; carries the leader it knows of.
enum Routed<T> {
    Done(T),
    NotLeader(Option<NodeId>),
}

/// What the last piece of a snapshot carries: the vote of the leader that
/// sends it, what the snapshot is of, and how many bytes it has.
#[derive(Debug, Serialize, Deserialize)]
struct SnapshotEnd {
    vote: Vote,
    meta: SnapshotMeta,
    bytes: u64,
}

/// Most bytes of a snapshot in one message.
const SNAPSHOT_PIECE_BYTES: usize = 4 << 20;

/// A snapshot being received from a group's leader.
struct Transfer {
    id: u64,
    /// The offset of the next piece.
    next: u64,
    /// What it is written into (taken out to be installed).
    data: Option<SnapshotData>,
    /// The files it is written into, removed with a transfer that is
    /// given up or whose snapshot is not installed.
    files: (std::path::PathBuf, std::path::PathBuf),
    log: LogStore,
}

impl Drop for Transfer {
    fn drop(&mut self) {
        // (The files closed first: an open file is not removed everywhere.)
        self.data = None;
        self.log.discard_received(&self.files.0, &self.files.1);
    }
}

/// How long ago the request was sent that a majority of a group last
/// acknowledged to its leader `me` (`None`: none yet, or not the leader).
/// The age is worked out when it is asked for, from the time the consensus
/// task published: worked out by that task as it published its state, a
/// task held up for longer than the lease (a machine starved of CPU) left
/// the last, fresh-looking age standing, and the leader answered reads
/// while the others might have elected another.
fn acknowledged_for(m: &openraft::RaftMetrics<TypeConfig>, me: NodeId) -> Option<Duration> {
    use openraft::Instant as _;
    // (A leader that is its group's only voter needs no one's
    // acknowledgement: members being added have no vote yet.)
    let voters = m.membership_config.membership().get_joint_config();
    if !voters.is_empty() && voters.iter().all(|v| v.len() == 1 && v.contains(&me)) {
        return Some(Duration::ZERO);
    }
    m.last_quorum_acked.map(|at| at.elapsed())
}

/// What became of a write proposed to a group.
#[derive(Clone)]
enum Proposed {
    Reply(crate::raft::CmdReply),
    NotLeader(Option<NodeId>),
    TimedOut,
    /// The leader lost the group with the entry in its log: whether the
    /// entry is committed is not known.
    Discarded,
    Failed(String),
}

/// A write waiting to be proposed: the group, the write and where its
/// outcome goes.
type Waiting = (Raft, Cmd, std::sync::mpsc::SyncSender<Proposed>);

/// Writes of one entry at most, and cells.
const BATCH_WRITES: usize = 256;
const BATCH_CELLS: usize = 100_000;

/// Proposes a write to a group and waits for it to be applied here. A
/// command too large for one entry goes as pieces, an entry each (see
/// `raft::Part`): it is applied with the last, whose answer is its own.
async fn propose(raft: Raft, cmd: Cmd) -> Proposed {
    let mut pieces = match cmd.into_pieces(crate::raft::PART_BYTES) {
        Ok(pieces) => pieces,
        Err(cmd) => return propose_entry(&raft, cmd, WRITE_TIMEOUT).await,
    };
    let of = pieces.of();
    let mut outcome = Proposed::Failed("a command of no pieces".into());
    let mut i = 0;
    while let Some(piece) = pieces.next_piece().await {
        // (The last piece is answered once the whole command is applied.)
        let wait = if i + 1 == of { WRITE_TIMEOUT + Duration::from_millis(of as u64 * 250) } else { WRITE_TIMEOUT };
        outcome = propose_entry(&raft, piece, wait).await;
        i += 1;
        if !matches!(&outcome, Proposed::Reply(r) if r.error.is_none()) {
            return outcome;
        }
    }
    if i < of {
        return Proposed::Failed(format!("only {i} pieces of {of} of a command could be written out"));
    }
    outcome
}

async fn propose_entry(raft: &Raft, cmd: Cmd, wait: Duration) -> Proposed {
    match tokio::time::timeout(wait, raft.client_write(cmd)).await {
        Err(_) => Proposed::TimedOut,
        Ok(Ok(resp)) => Proposed::Reply(resp.data),
        // (Also a leader that a majority has not acknowledged for its
        // lease: it names no leader, and is asked again.)
        Ok(Err(RaftError::APIError(ClientWriteError::ForwardToLeader(f)))) => Proposed::NotLeader(f.leader_id),
        Ok(Err(RaftError::APIError(ClientWriteError::LogEntryDiscarded(_)))) => Proposed::Discarded,
        Ok(Err(e)) => Proposed::Failed(e.to_string()),
    }
}

/// The proposer of a shard group: takes the cell writes waiting for the
/// group and proposes them as one entry. A group takes an entry per sync
/// of its log (the consensus library waits for each append to be on disk
/// before it takes the next), so one write per entry was one write per
/// sync whatever the number of writers: 130 a second with one writer in
/// containers, about 300 with sixty-four. The writes that arrive while an
/// entry is on its way make up the next one. Each write of an entry is
/// applied or rejected by itself (`Database::apply_shard_entries`).
async fn proposer(mut waiting: tokio::sync::mpsc::UnboundedReceiver<Waiting>) {
    let cells =
        |cmd: &Cmd| cmd.ops.iter().filter_map(|op| op.cell_writes()).map(|(_, cells)| cells.len()).sum::<usize>();
    // (Whoever's they are: the entry's log record says whose each of its
    // operations is. Held to one user an entry, sixty-four planners saving
    // under their own names got an entry, and its sync, each.)
    loop {
        let Some(first) = waiting.recv().await else { break };
        let mut count = cells(&first.1);
        let mut writes = vec![first];
        while writes.len() < BATCH_WRITES && count < BATCH_CELLS {
            match waiting.try_recv() {
                Ok(next) => {
                    count += cells(&next.1);
                    writes.push(next);
                }
                Err(_) => break,
            }
        }
        let raft = writes[0].0.clone();
        if writes.len() == 1 {
            let (_, cmd, to) = writes.pop().expect("one write");
            let _ = to.send(propose(raft, cmd).await);
            continue;
        }
        let (cmds, to): (Vec<Cmd>, Vec<_>) = writes.into_iter().map(|(_, cmd, to)| (cmd, to)).unzip();
        // (The entry's own user where all its writes are one user's.)
        let user = cmds[0].user.clone().filter(|u| cmds.iter().all(|c| c.user.as_ref() == Some(u)));
        let outcome =
            propose(raft, Cmd { timestamp_us: now_us(), ops: Vec::new(), shard: None, batch: cmds, part: None, user })
                .await;
        match outcome {
            Proposed::Reply(reply) if reply.batch.len() == to.len() => {
                for (to, reply) in to.iter().zip(reply.batch) {
                    let _ = to.send(Proposed::Reply(reply));
                }
            }
            Proposed::Reply(reply) => {
                let why = format!("an entry of {} writes came back with {} outcomes", to.len(), reply.batch.len());
                to.iter().for_each(|to| drop(to.send(Proposed::Failed(why.clone()))));
            }
            other => to.iter().for_each(|to| drop(to.send(other.clone()))),
        }
    }
}

/// This node's view of the cluster: peers, consensus groups and their
/// leaders. Implements the engine's [`Remote`].
pub struct Cluster {
    config: ClusterConfig,
    me: NodeId,
    /// The nodes and shard placement as last applied through a catalog
    /// (seeded from the configuration).
    membership: RwLock<ClusterMembership>,
    peers: RwLock<HashMap<String, Arc<Peer>>>,
    /// How far each other node's clock was from this one's when last
    /// asked (milliseconds, positive: ahead), and whether that was out of
    /// step (see `watch_clocks`).
    clocks: Mutex<HashMap<String, (i64, bool)>>,
    stop: AtomicBool,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
    handle: tokio::runtime::Handle,
    /// The groups started, each with its log's flag of entries held until
    /// a snapshot's install is done (`LogStore::held_flag`), looked at
    /// before a consensus message is handed to the group without a lock
    /// more than this map's (see `refuse_while_held`).
    groups: RwLock<HashMap<(String, Group), (Raft, Arc<AtomicBool>)>>,
    /// The logs of the groups started (told first when the node stops: see
    /// `LogStore::stop`).
    logs: Mutex<HashMap<(String, Group), LogStore>>,
    /// The snapshot each group is receiving from its leader (one a group:
    /// a transfer begun gives up the one before it).
    receiving: Mutex<HashMap<(String, Group), Transfer>>,
    /// Held while a group is started (see `start_group`), and while the
    /// node stops takes the groups (none is started after that).
    starting: Mutex<()>,
    /// The proposers of the shard groups this node has led (see `proposer`).
    proposers: Mutex<HashMap<(String, u32), tokio::sync::mpsc::UnboundedSender<Waiting>>>,
    hints: Mutex<HashMap<(String, Group), NodeId>>,
    registry: Mutex<Weak<Registry>>,
    /// This cluster, to start groups from `&self` (set by `new`).
    this: Mutex<Weak<Cluster>>,
    /// Every node ever in the membership, by id: a node on its way out is
    /// still addressed until it has left every group.
    names: RwLock<HashMap<NodeId, String>>,
    /// Per group this node follows: when the leader last wrote to it, and
    /// the log position the leader had committed then.
    contact: Mutex<HashMap<(String, Group), (Instant, u64)>>,
    /// What the node speaks TLS to the others with (`Cluster.Tls`), read
    /// when the node starts.
    tls: std::sync::OnceLock<Arc<PeerTls>>,
    /// Members of groups this node left are kept running until let go
    /// (see `hold_retirement`).
    #[cfg(feature = "test-support")]
    retire_held: AtomicBool,
    /// The groups a thread is retiring this node's member of (see
    /// `retire_later`).
    retiring: Mutex<std::collections::HashSet<(String, Group)>>,
    /// Per shard this node leads, the term in which it took up the cube
    /// ownerships granted before it led (see `settle_owners`).
    settled: Mutex<HashMap<(String, u32), u64>>,
    /// Held while a shard's are taken up.
    settling: Mutex<HashMap<(String, u32), Arc<Mutex<()>>>>,
}

/// A follower out of touch with its leader for longer than this serves no
/// reads (heartbeats come every 100 ms).
const CONTACT_FRESH: Duration = Duration::from_secs(1);
/// A leader serves reads while a majority acknowledged it no longer ago
/// than this share of the time the others wait before they may elect
/// another (twice the election timeout: 500 ms by default, so 300 ms). The
/// rest is room for the clocks of the machines running at different speeds.
const LEADER_LEASE_SHARE: (u64, u64) = (3, 5);
/// How long a read waits for a leader's lease to be renewed.
const LEASE_WAIT: Duration = Duration::from_millis(600);

impl Cluster {
    /// Cells of a cube from the leader of its shard, as they are or as a
    /// sandbox shows them.
    fn read_cells_from(
        &self,
        database: &str,
        shard: u32,
        cube: &str,
        coords: Places,
        sandbox: Option<(String, String, u64)>,
    ) -> Result<Vec<CellValue>> {
        let catalog = self.catalog_seen(database);
        let msg = || Msg::ReadCells {
            db: database.into(),
            cube: cube.into(),
            coords: coords.clone(),
            sandbox: sandbox.clone(),
            catalog,
        };
        let decode = |m| match m {
            Msg::CellsAt { cells, positions } => {
                self.saw_positions(database, &positions);
                Ok(Routed::Done(cells))
            }
            Msg::NotLeader { leader } => Ok(Routed::NotLeader(leader)),
            other => Err(io_err(format!("unexpected reply {other:?}"))),
        };
        self.route(database, Some(shard), true, || decode(self.here(msg())?), &msg(), decode)
    }

    /// Notes how far the shards were that another node's answer was read
    /// of: this node's copies of them answer no read before they are as far.
    fn saw_positions(&self, database: &str, positions: &[(u32, u64)]) {
        if let Ok(db) = self.database(&self.registry_hint(), database) {
            db.saw_positions(positions);
        }
    }

    pub fn new(config: ClusterConfig) -> Arc<Cluster> {
        let membership = ClusterMembership {
            nodes: config
                .nodes
                .iter()
                .map(|n| MemberNode {
                    id: config.raft_id(&n.id).unwrap_or(1),
                    name: n.id.clone(),
                    address: n.address.clone(),
                })
                .collect(),
            shards: (0..config.shard_count())
                .map(|s| config.replicas(s).iter().filter_map(|n| config.raft_id(&n.id)).collect())
                .collect(),
        };
        let peers = membership
            .nodes
            .iter()
            .filter(|n| n.name != config.node_id)
            .map(|n| {
                (
                    n.name.clone(),
                    Arc::new(Peer {
                        id: n.name.clone(),
                        address: n.address.clone(),
                        pool: Mutex::new(Vec::new()),
                        down_until: Mutex::new(None),
                    }),
                )
            })
            .collect();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("saltydb-raft")
            .enable_all()
            .build()
            .expect("cluster runtime");
        let handle = runtime.handle().clone();
        let cluster = Arc::new(Cluster {
            me: config.raft_id(&config.node_id).unwrap_or(1),
            config,
            membership: RwLock::new(membership.clone()),
            peers: RwLock::new(peers),
            clocks: Mutex::new(HashMap::new()),
            stop: AtomicBool::new(false),
            runtime: Mutex::new(Some(runtime)),
            handle,
            groups: RwLock::new(HashMap::new()),
            logs: Mutex::new(HashMap::new()),
            receiving: Mutex::new(HashMap::new()),
            starting: Mutex::new(()),
            proposers: Mutex::new(HashMap::new()),
            hints: Mutex::new(HashMap::new()),
            registry: Mutex::new(Weak::new()),
            this: Mutex::new(Weak::new()),
            names: RwLock::new(membership.nodes.iter().map(|n| (n.id, n.name.clone())).collect()),
            contact: Mutex::new(HashMap::new()),
            tls: std::sync::OnceLock::new(),
            #[cfg(feature = "test-support")]
            retire_held: AtomicBool::new(false),
            retiring: Mutex::new(std::collections::HashSet::new()),
            settled: Mutex::new(HashMap::new()),
            settling: Mutex::new(HashMap::new()),
        });
        *cluster.this.lock() = Arc::downgrade(&cluster);
        cluster
    }

    pub fn config(&self) -> &ClusterConfig {
        &self.config
    }

    /// The cluster's nodes and shard placement as this node knows them.
    pub fn membership(&self) -> ClusterMembership {
        self.membership.read().clone()
    }

    /// Takes a membership the catalog applied: new peers become reachable,
    /// each database keeps the shards placed here, and the groups of shards
    /// newly placed here start (they are filled by their leaders).
    fn apply_membership(&self, m: &ClusterMembership) {
        *self.membership.write() = m.clone();
        self.names.write().extend(m.nodes.iter().map(|n| (n.id, n.name.clone())));
        {
            let mut peers = self.peers.write();
            for n in m.nodes.iter().filter(|n| n.name != self.config.node_id) {
                let fresh = peers.get(&n.name).is_none_or(|p| p.address != n.address);
                if fresh {
                    peers.insert(
                        n.name.clone(),
                        Arc::new(Peer {
                            id: n.name.clone(),
                            address: n.address.clone(),
                            pool: Mutex::new(Vec::new()),
                            down_until: Mutex::new(None),
                        }),
                    );
                }
            }
        }
        let local: BTreeSet<u32> = m.shards_of(self.me).into_iter().collect();
        let (registry, this) = (self.registry.lock().upgrade(), self.this.lock().upgrade());
        if let (Some(registry), Some(this)) = (registry, this) {
            for db in registry.databases() {
                db.add_local_shards(&local);
                for s in &local {
                    if self.raft(db.name(), Some(*s)).is_none() {
                        if let Err(e) = start_group(&this, db, Some(*s), false) {
                            tracing::warn!(shard = s, error = %e, "cannot start shard group");
                        }
                    }
                }
            }
        }
        // The groups of shards placed elsewhere now: shut down once each
        // has committed the change (asked again by the group as it applies
        // the change, whichever comes last).
        // And the catalog's, on a node removed from the cluster.
        let removed = !m.nodes.iter().any(|n| n.id == self.me);
        let gone: Vec<(String, Group)> =
            self.groups.read().keys().filter(|(_, g)| g.map_or(removed, |s| !local.contains(&s))).cloned().collect();
        for (db, group) in gone {
            self.retire_later(&db, group);
        }
    }

    /// Adds a node to the cluster: it joins the catalog group and takes
    /// over replicas of shards until the nodes hold about as many each, and
    /// fills shards below the replica count. The node must be running at
    /// `address` with a configuration naming this cluster's nodes.
    pub fn add_node(&self, name: &str, address: &str) -> Result<()> {
        // (As at the start: no node on another machine without TLS, unless
        // `Cluster.AllowUnencrypted` asked for it.)
        if !self.config.may_speak_to(address) {
            return Err(Error::invalid(format!(
                "the address '{address}' is reached from other machines and the cluster has no Cluster.Tls: what the nodes send each other would be readable on the way (give every node Cluster.Tls, or set Cluster.AllowUnencrypted on every node)"
            )));
        }
        let mut m = self.membership();
        if m.nodes.iter().any(|n| n.name == name) {
            return Err(Error::invalid(format!("node '{name}' is in the cluster already")));
        }
        let id = m.nodes.iter().map(|n| n.id).max().unwrap_or(0) + 1;
        m.nodes.push(MemberNode { id, name: name.into(), address: address.into() });
        let want = self.config.replica_count().min(m.nodes.len());
        for s in m.shards.iter_mut() {
            if s.len() < want {
                s.push(id);
            }
        }
        // Shards from the fullest nodes until the new node has its share.
        let per_node = |m: &ClusterMembership, n: u64| m.shards_of(n).len();
        loop {
            let mine = per_node(&m, id);
            let Some((donor, most)) =
                m.nodes.iter().map(|n| (n.id, per_node(&m, n.id))).filter(|(n, _)| *n != id).max_by_key(|(_, c)| *c)
            else {
                break;
            };
            if most <= mine + 1 {
                break;
            }
            let Some(s) = m.shards.iter().position(|r| r.contains(&donor) && !r.contains(&id)) else { break };
            let r = &mut m.shards[s];
            r.retain(|n| *n != donor);
            r.push(id);
        }
        self.reshape(m)
    }

    /// Removes a node from the cluster: the shards it held get another
    /// replica first, then it leaves every group. Its process can stop once
    /// this returns.
    pub fn remove_node(&self, name: &str) -> Result<()> {
        let mut m = self.membership();
        let Some(id) = m.id_of(name) else { return Err(Error::not_found("Node", name)) };
        if m.nodes.len() < 2 {
            return Err(Error::invalid("the last node cannot leave"));
        }
        m.nodes.retain(|n| n.id != id);
        for s in m.shards.iter_mut() {
            if s.contains(&id) {
                s.retain(|n| *n != id);
                let fewest = m.nodes.iter().filter(|n| !s.contains(&n.id)).map(|n| n.id).min_by_key(|n| {
                    // (Placement so far; `m.shards` is being edited, so count here.)
                    *n
                });
                if let Some(n) = fewest {
                    s.push(n);
                }
            }
        }
        self.reshape(m)
    }

    /// Brings every consensus group and every catalog to a membership: the
    /// catalog records it first (so every node, the new one included,
    /// knows every address), then the groups change (new members are added
    /// as learners, caught up, then made voters, so each group keeps its
    /// quorum throughout).
    fn reshape(&self, m: ClusterMembership) -> Result<()> {
        let registry = self.registry.lock().upgrade().ok_or_else(|| io_err("not serving"))?;
        let databases: Vec<Arc<Database>> = registry.databases().cloned().collect();
        // Every node learns the membership through the catalog (the leader
        // of a group needs a new node's address to add it); this node's
        // routing keeps the old members until then, so a leaving leader is
        // still reached.
        for db in &databases {
            db.execute(vec![Op::SetClusterMembership { membership: m.clone() }])?;
        }
        for db in &databases {
            self.change_group(db.name(), None, m.nodes.clone())?;
            for (s, replicas) in m.shards.iter().enumerate() {
                let members: Vec<MemberNode> = replicas.iter().filter_map(|id| m.node(*id).cloned()).collect();
                self.change_group(db.name(), Some(s as u32), members)?;
            }
        }
        Ok(())
    }

    /// Changes a group's members at its leader.
    fn change_group(&self, database: &str, group: Group, members: Vec<MemberNode>) -> Result<()> {
        let msg = Msg::ChangeGroup { db: database.into(), group, members: members.clone() };
        self.route(
            database,
            group,
            true,
            || self.change_group_local(database, group, &members),
            &msg,
            |m| match m {
                Msg::Ok => Ok(Routed::Done(())),
                Msg::NotLeader { leader } => Ok(Routed::NotLeader(leader)),
                other => Err(io_err(format!("unexpected reply {other:?}"))),
            },
        )
    }

    fn change_group_local(&self, database: &str, group: Group, members: &[MemberNode]) -> Result<Routed<()>> {
        let Some(raft) = self.raft(database, group) else { return Ok(Routed::NotLeader(None)) };
        if !self.is_leader(&raft) {
            return Ok(Routed::NotLeader(self.raft_leader(&raft)));
        }
        let current: BTreeSet<NodeId> =
            raft.metrics().borrow_watched().membership_config.membership().voter_ids().collect();
        let wanted: BTreeSet<NodeId> = members.iter().map(|n| n.id).collect();
        if current == wanted {
            return Ok(Routed::Done(()));
        }
        for n in members.iter().filter(|n| !current.contains(&n.id)) {
            let (r, id) = (raft.clone(), n.id);
            let added = self.run(async move {
                tokio::time::timeout(WRITE_TIMEOUT, r.add_learner(id, BasicNode::default(), true)).await
            })?;
            match added {
                Ok(Ok(_)) => {}
                Ok(Err(RaftError::APIError(ClientWriteError::ForwardToLeader(f)))) => {
                    return Ok(Routed::NotLeader(f.leader_id))
                }
                Ok(Err(e)) => {
                    return Err(io_err(format!("cannot add node {id} to {}: {e}", group_name(database, group))))
                }
                Err(_) => {
                    return Err(io_err(format!(
                        "node {id} did not catch up with {} in time",
                        group_name(database, group)
                    )))
                }
            }
        }
        // The learners' joint configuration may still be committing: wait it out.
        let deadline = Instant::now() + WRITE_TIMEOUT;
        loop {
            let (r, wanted) = (raft.clone(), wanted.clone());
            let changed =
                self.run(async move { tokio::time::timeout(WRITE_TIMEOUT, r.change_membership(wanted, false)).await })?;
            return match changed {
                Ok(Ok(_)) => Ok(Routed::Done(())),
                Ok(Err(RaftError::APIError(ClientWriteError::ForwardToLeader(f)))) => {
                    Ok(Routed::NotLeader(f.leader_id))
                }
                // (A change before this one still committing, or a leader
                // just elected whose first entry has yet to commit.)
                Ok(Err(RaftError::APIError(ClientWriteError::ChangeMembershipError(
                    openraft::errors::ChangeMembershipError::InProgress(_)
                    | openraft::errors::ChangeMembershipError::UncommittedLeaderLog(_),
                )))) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                Ok(Err(e)) => {
                    let m = raft.metrics();
                    let m = m.borrow_watched();
                    Err(io_err(format!("cannot change the members of {}: {e} (committed {:?}, last {:?}, replication {:?}, voters {:?})", group_name(database, group), m.last_applied, m.last_log_index, m.replication, m.membership_config.membership().voter_ids().collect::<Vec<_>>())))
                }
                Err(_) => {
                    // (What the group was at: whether it has a leader, the
                    // configuration it is in, how far each member got.)
                    let m = raft.metrics();
                    let m = m.borrow_watched();
                    Err(io_err(format!(
                        "{} did not reach a quorum for its new members (leader {:?}, term {}, committed {:?}, last {:?}, membership {:?}, replication {:?})",
                        group_name(database, group),
                        m.current_leader,
                        m.current_term,
                        m.last_applied,
                        m.last_log_index,
                        m.membership_config.membership(),
                        m.replication
                    )))
                }
            };
        }
    }

    /// Runs a future on the cluster runtime from any (non-async) thread.
    fn run<T: Send + 'static>(&self, f: impl std::future::Future<Output = T> + Send + 'static) -> Result<T> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.handle.spawn(async move {
            let _ = tx.send(f.await);
        });
        rx.recv().map_err(|_| io_err("cluster runtime stopped"))
    }

    /// Holds (or lets go) this node's member of a shard group: held, it
    /// sends no heartbeats and calls no elections. With every member but one
    /// held, the group's next leader is that one (tests: a group led by a
    /// chosen node).
    #[cfg(feature = "test-support")]
    pub fn hold_group(&self, db: &str, shard: u32, held: bool) -> Result<()> {
        let raft = self.raft(db, Some(shard)).ok_or_else(|| io_err(format!("no member of shard {shard} here")))?;
        raft.runtime_config().heartbeat(!held);
        raft.runtime_config().elect(!held);
        Ok(())
    }

    /// Holds (or lets go) this node's member of the catalog's group, as
    /// `hold_group` does a shard's (tests: a catalog led by another node).
    #[cfg(feature = "test-support")]
    pub fn hold_catalog(&self, db: &str, held: bool) -> Result<()> {
        let raft = self.raft(db, None).ok_or_else(|| io_err("no member of the catalog here"))?;
        raft.runtime_config().heartbeat(!held);
        raft.runtime_config().elect(!held);
        Ok(())
    }

    /// Holds (or lets go) the shutdown of this node's members of the groups
    /// it left (see `retire_if_removed`): held, a member left out keeps
    /// running until let go (tests: what a node does in the moments before).
    #[cfg(feature = "test-support")]
    pub fn hold_retirement(&self, held: bool) {
        self.retire_held.store(held, Ordering::Release);
    }

    /// The node's TLS, when the cluster has it (read once; an error is one
    /// of the configuration).
    fn peer_tls(&self) -> Result<Option<Arc<PeerTls>>> {
        let Some(cfg) = &self.config.tls else { return Ok(None) };
        if let Some(tls) = self.tls.get() {
            return Ok(Some(tls.clone()));
        }
        let loaded = Arc::new(PeerTls::load(cfg, &self.config.node_id).map_err(Error::Config)?);
        Ok(Some(self.tls.get_or_init(|| loaded).clone()))
    }

    fn connect(&self, peer: &Peer) -> Result<Wire> {
        // (Checked at each connection, not only at the start and in
        // `add_node`: a member the catalog saved, added while another node
        // allowed it or before this one's configuration took
        // `AllowUnencrypted` away, is not spoken to in clear either.)
        if !self.config.may_speak_to(&peer.address) {
            return Err(Error::invalid(format!(
                "Node {} ({}) is reached from other machines and the cluster has no Cluster.Tls: nothing is sent to it in clear (give every node Cluster.Tls, or set Cluster.AllowUnencrypted on every node).",
                peer.id, peer.address
            )));
        }
        let down = peer.down_until.lock().is_some_and(|until| Instant::now() < until);
        let timeout = if down { PROBE_TIMEOUT } else { CONNECT_TIMEOUT };
        let opened = peer
            .address
            .to_socket_addrs()
            .map_err(|e| io_err(format!("cannot resolve {}: {e}", peer.address)))
            .and_then(|mut a| a.next().ok_or_else(|| io_err(format!("cannot resolve {}", peer.address))))
            .and_then(|addr| {
                TcpStream::connect_timeout(&addr, timeout)
                    .map_err(|e| io_err(format!("node {} ({}) unreachable: {e}", peer.id, peer.address)))
            });
        let s = match opened {
            Ok(s) => s,
            Err(e) => {
                *peer.down_until.lock() = Some(Instant::now() + DOWN_FOR);
                return Err(e);
            }
        };
        *peer.down_until.lock() = None;
        watch_peer(&s);
        s.set_nodelay(true).map_err(io_err)?;
        // (The handshake: a node that accepts and does not answer is down.)
        s.set_read_timeout(Some(Duration::from_secs(3))).map_err(io_err)?;
        let mut s = match self.peer_tls()? {
            None => Wire::Plain(s),
            // The node reached shows a certificate that names it.
            Some(tls) => match tls.connect(s, &peer.id) {
                Ok(wire) => wire,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    *peer.down_until.lock() = Some(Instant::now() + DOWN_FOR);
                    return Err(io_err(format!("node {} ({}) did not answer: {e}", peer.id, peer.address)));
                }
                Err(e) => {
                    return Err(io_err(format!(
                        "node {} ({}) refused the TLS connection, or its certificate does not name it: {e}",
                        peer.id, peer.address
                    )))
                }
            },
        };
        match introduce(&mut s, &self.config) {
            Ok(()) => Ok(s),
            // A node that accepts connections and does not answer (frozen).
            Err(Introduced::Silent(e)) => {
                *peer.down_until.lock() = Some(Instant::now() + DOWN_FOR);
                Err(e)
            }
            Err(Introduced::Refused(e)) => Err(e),
        }
    }

    /// Sends one request to a node and waits for the reply as `wait` says.
    ///
    /// A request that did not reach the node is an `unsent` error (and is
    /// tried once more on a fresh connection when a kept one had gone
    /// stale). Once a request was sent, only an idempotent one is sent
    /// again: of any other it is not known whether the node applied it.
    fn call(&self, node: &str, msg: &Msg, idempotent: bool, wait: Wait<'_>) -> Result<Msg> {
        let peer = self.peers.read().get(node).cloned().ok_or_else(|| io_err(format!("unknown node {node}")))?;
        let mut last = None;
        for attempt in 0..2 {
            // A kept connection the node has closed is not used.
            let pooled = loop {
                match peer.pool.lock().pop() {
                    Some(s) if s.still_open() => break Some(s),
                    Some(_) => continue,
                    None => break None,
                }
            };
            let fresh = pooled.is_none();
            let mut s = match pooled {
                Some(s) => s,
                None => self.connect(&peer).map_err(unsent)?,
            };
            if let Err(e) = write_msg(&mut s, msg) {
                // Nothing whole reached the node.
                peer.pool.lock().clear();
                last = Some(unsent(e));
                if fresh {
                    *peer.down_until.lock() = Some(Instant::now() + DOWN_FOR);
                    break;
                }
                continue;
            }
            let _waiting = saltydb_core::cancel::waiting_for(|| format!("node {node} to answer ({})", msg.kind()));
            let started = Instant::now();
            // Whether the wait was given up here (the node may be well).
            let mut gave_up = false;
            let reply = read_reply(&mut s, || {
                let waited = started.elapsed();
                let stop = match wait {
                    _ if waited >= READ_TIMEOUT => {
                        Some(io_err(format!("node {node} did not answer in {}s", READ_TIMEOUT.as_secs())))
                    }
                    Wait::For(limit) if waited >= limit => {
                        Some(io_err(format!("node {node} did not answer in {limit:?}")))
                    }
                    Wait::Leading(db, group, target) => {
                        // (Where it may be taken for one: a member here
                        // that led and stepped down still names itself, and
                        // a request sent on to the new leader was cut off
                        // and a write answered as not confirmed.)
                        let leader = self.raft(db, group).and_then(|r| self.raft_leader(&r));
                        leader
                            .filter(|l| *l != target)
                            .map(|_| io_err(format!("node {node} no longer leads {}", group_name(db, group))))
                    }
                    _ => None,
                };
                gave_up |= stop.is_some();
                stop
            });
            match reply {
                Ok(Msg::Error(e)) => {
                    peer.pool.lock().push(s);
                    return Err(e.into());
                }
                Ok(reply) => {
                    peer.pool.lock().push(s);
                    return Ok(reply);
                }
                Err(e) => {
                    // A connection that broke: the others kept to this node
                    // are as dead, and the node is not tried again at once
                    // (a new connection would wait for a node that has gone
                    // silent). A wait given up here says nothing about the
                    // node: a slow answer to a consensus message must not
                    // cut a healthy node off for a second and with that
                    // start an election.
                    if !gave_up {
                        peer.pool.lock().clear();
                        *peer.down_until.lock() = Some(Instant::now() + DOWN_FOR);
                    }
                    last = Some(e);
                    if !idempotent || attempt == 1 {
                        break;
                    }
                }
            }
        }
        Err(last.unwrap_or_else(|| io_err("request failed")))
    }

    /// The cluster as this node knows it: its nodes, and for the catalog
    /// and every shard of a database the nodes holding it and the one
    /// leading it (`saltydb.ClusterStatus`).
    pub fn status(&self, db: &str) -> serde_json::Value {
        let name = |id: NodeId| self.node_name(id).unwrap_or_else(|| id.to_string());
        let (nodes, shards): (Vec<NodeId>, usize) = {
            let m = self.membership.read();
            (m.nodes.iter().map(|n| n.id).collect(), m.shards.len())
        };
        let groups: Vec<serde_json::Value> = std::iter::once(None)
            .chain((0..shards as u32).map(Some))
            .map(|g: Group| {
                let leads = self.raft(db, g).is_some_and(|r| self.is_leader(&r));
                // How far this node's member of the group has got: its
                // term, the last entry of its log and the last it applied.
                let (term, last_log, applied) = self.raft(db, g).map_or((0, None, None), |r| {
                    let m = r.metrics();
                    let m = m.borrow_watched();
                    (m.current_term, m.last_log_index, m.last_applied.map(|l| l.index))
                });
                serde_json::json!({
                    "Group": match g {
                        None => "catalog".to_string(),
                        Some(s) => format!("shard {s}"),
                    },
                    "Shard": g,
                    "Members": self.members(g).into_iter().map(name).collect::<Vec<_>>(),
                    "Leader": if leads { Some(self.config.node_id.clone()) } else { self.leader_hint(db, g).map(name) },
                    "LedHere": leads,
                    "Term": term,
                    "LastLogIndex": last_log,
                    "AppliedIndex": applied,
                })
            })
            .collect();
        let addresses = self.peers.read();
        let clocks = self.clocks.lock().clone();
        serde_json::json!({
            "Node": self.config.node_id,
            "Nodes": nodes.into_iter().map(|id| {
                let n = name(id);
                serde_json::json!({
                    "Id": n,
                    "Address": addresses.get(&n).map(|p| p.address.clone()).or_else(|| self.config.node(&n).map(|c| c.address.clone())),
                    // (How far its clock is from this node's, as last measured.)
                    "ClockOffsetMs": if n == self.config.node_id { Some(0) } else { clocks.get(&n).map(|(o, _)| *o) },
                })
            }).collect::<Vec<_>>(),
            "Groups": groups,
        })
    }

    /// Asks every other node its time and keeps how far its clock is from
    /// this one's (the answer taken as of the middle of the round trip): a
    /// node more than `CLOCK_STEP_MS` off is logged as a warning, and again
    /// when it is back in step. The times in the nodes' logs (audit, event,
    /// transaction) are their own clocks', and are compared across nodes.
    pub fn measure_clocks(&self) {
        let names: Vec<String> = self.peers.read().keys().cloned().collect();
        for node in names {
            let before = saltydb_core::time::now_ms();
            let Ok(Msg::ClockAt(there)) = self.call(&node, &Msg::Clock, true, Wait::For(CLOCK_ASK)) else { continue };
            let after = saltydb_core::time::now_ms();
            let offset = there as i64 - (before as i64 + after as i64) / 2;
            // (A round trip longer than the step says nothing either way.)
            if after.saturating_sub(before) > CLOCK_STEP_MS as u64 {
                continue;
            }
            let off = offset.abs() > CLOCK_STEP_MS;
            let was = self.clocks.lock().insert(node.clone(), (offset, off)).is_some_and(|(_, o)| o);
            if off && !was {
                tracing::warn!(node = %node, offset_ms = offset, "another node's clock is out of step with this one's: times in the logs of the two do not compare; keep every node's clock synchronized");
            } else if was && !off {
                tracing::info!(node = %node, offset_ms = offset, "another node's clock is in step with this one's again");
            }
        }
    }

    fn node_name(&self, id: NodeId) -> Option<String> {
        self.names.read().get(&id).cloned()
    }

    fn members(&self, group: Group) -> Vec<NodeId> {
        let m = self.membership.read();
        match group {
            None => m.nodes.iter().map(|n| n.id).collect(),
            Some(s) => m.shards.get(s as usize).cloned().unwrap_or_default(),
        }
    }

    fn raft(&self, db: &str, group: Group) -> Option<Raft> {
        self.group(db, group).map(|(r, _)| r)
    }

    /// A group's consensus and its log's flag of entries held (see
    /// `refuse_while_held`).
    fn group(&self, db: &str, group: Group) -> Option<(Raft, Arc<AtomicBool>)> {
        self.groups.read().get(&(db.to_string(), group)).cloned()
    }

    /// A consensus message for a group whose log holds acknowledgements
    /// until a snapshot's install is done is refused at once: its runtime
    /// takes nothing until then (minutes for a large shard), and each
    /// message handed to it would wait there, a thread parked with it, as
    /// many as the sender tries again. The sender takes the refusal as a
    /// node it cannot reach and tries again after a pause.
    ///
    /// `held` is the group's flag (`LogStore::held_flag`): read without a
    /// lock, as every heartbeat and replicated write comes this way.
    fn refuse_while_held(held: &AtomicBool, db: &str, group: Group) -> Result<()> {
        if held.load(Ordering::Acquire) {
            return Err(io_err(format!(
                "{} takes no consensus message until a snapshot's install is done",
                group_name(db, group)
            )));
        }
        Ok(())
    }

    /// Takes up the cube ownerships of every shard this node has come to
    /// lead (see `settle_owners`): at once, not with the first write.
    fn settle_led(&self) {
        let led: Vec<(String, u32)> = self
            .groups
            .read()
            .iter()
            .filter_map(|((db, g), (raft, _))| g.filter(|_| self.is_leader(raft)).map(|s| (db.clone(), s)))
            .collect();
        for (db, shard) in led {
            let _ = self.settle_owners(&db, shard);
        }
    }

    fn is_leader(&self, raft: &Raft) -> bool {
        let m = raft.metrics();
        let m = m.borrow_watched();
        m.current_leader == Some(self.me) && m.state == openraft::ServerState::Leader
    }

    /// The leader this node's member of a group knows of, where it can be
    /// taken for one: this node only while it leads (a leader that a change
    /// of members dropped steps down and still names itself, and was asked
    /// again and again until the request gave up), another only while it is
    /// a voter of the group's members as last committed here or while the
    /// change that drops it has yet to commit (it leads until then).
    fn raft_leader(&self, raft: &Raft) -> Option<NodeId> {
        let m = raft.metrics();
        let m = m.borrow_watched();
        let leader = m.current_leader?;
        if leader == self.me {
            return (m.state == openraft::ServerState::Leader).then_some(leader);
        }
        let config = &m.membership_config;
        let committed = config.log_id().is_some() && *config.log_id() <= m.last_applied;
        (!committed || config.membership().voter_ids().any(|v| v == leader)).then_some(leader)
    }

    /// Best guess of a group's leader.
    fn leader_hint(&self, db: &str, group: Group) -> Option<NodeId> {
        if let Some(r) = self.raft(db, group) {
            if let Some(l) = self.raft_leader(&r) {
                return Some(l);
            }
        }
        // (This node, where it does not lead the group now: a hint kept from
        // before.)
        self.hints.lock().get(&(db.to_string(), group)).copied().filter(|h| *h != self.me)
    }

    /// Whether this node's member of a group has applied a change of members
    /// that leaves this node out: the members the change ends with, or (not
    /// where it leads) the joint ones on the way there, whose new half
    /// leaves it out. (A follower voted out hears no more of the group once
    /// its leader has the new members: it kept the joint ones, still took
    /// itself for a voter, and called elections, its term rising, without
    /// end.)
    fn removed_from(&self, raft: &Raft) -> bool {
        self.left_out(raft).is_some()
    }

    /// How this node's member of a group was left out (see `removed_from`):
    /// `Some(true)` by the joint members on the way to ones without it.
    fn left_out(&self, raft: &Raft) -> Option<bool> {
        let m = raft.metrics();
        let m = m.borrow_watched();
        let config = &m.membership_config;
        if config.log_id().is_none() || *config.log_id() > m.last_applied {
            return None;
        }
        let members = config.membership();
        let joint = members.get_joint_config();
        if joint.last().is_some_and(|v| v.contains(&self.me)) {
            return None;
        }
        if !members.nodes().any(|(id, _)| *id == self.me) {
            return Some(false);
        }
        // (A leader on its way out still has the final members to commit.)
        let voted_out = joint.len() > 1 && joint.iter().any(|v| v.contains(&self.me));
        (voted_out && m.state != openraft::ServerState::Leader).then_some(true)
    }

    /// The voters of a group as this node's member last applied its
    /// members (see `Msg::GroupVoters`).
    fn committed_voters(&self, db: &str, group: Group) -> Option<Vec<NodeId>> {
        let raft = self.raft(db, group)?;
        let m = raft.metrics();
        let m = m.borrow_watched();
        let config = &m.membership_config;
        let applied = config.log_id().is_some() && *config.log_id() <= m.last_applied;
        applied.then(|| config.membership().voter_ids().collect())
    }

    /// Whether a member of a group the catalog places it on has applied
    /// members of the group that leave this node out: what a member here
    /// that never heard of the change learns from the others (its leader
    /// went on to the members without it before it had the joint ones
    /// committed, and sent it nothing more).
    fn left_out_by_the_others(&self, db: &str, group: Group) -> bool {
        let msg = Msg::GroupVoters { db: db.to_string(), group };
        self.members(group).into_iter().filter(|n| *n != self.me).any(|n| {
            let asked = self.node_name(n).map(|name| self.call(&name, &msg, true, Wait::For(CATALOG_ASK)));
            matches!(asked, Some(Ok(Msg::Voters(Some(voters)))) if !voters.contains(&self.me))
        })
    }

    /// Shuts down this node's member of a group once the catalog no longer
    /// places the group here (an added node took a shard's replica over;
    /// for the catalog's group: the node was removed) and the group has
    /// committed a change of members that leaves this node out, as its
    /// member here applied it or, where that member never heard of the
    /// change, as a member the catalog places the group on applied it.
    /// Left running, it named itself the leader where it had led (its
    /// requests for the shard waited for that leader until they gave up),
    /// and a member that missed the change kept calling elections. A
    /// shard's is started again as any group is, when the shard is placed
    /// here again. `true` once nothing is left to do (shut down, or the
    /// group placed here again).
    fn retire_if_removed(&self, db: &str, group: Group) -> bool {
        if self.members(group).contains(&self.me) {
            return true;
        }
        #[cfg(feature = "test-support")]
        while self.retire_held.load(Ordering::Acquire) && !self.stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let Some(raft) = self.raft(db, group) else { return true };
        if !self.removed_from(&raft) && !self.left_out_by_the_others(db, group) {
            return false;
        }
        let key = (db.to_string(), group);
        // (Under the lock groups are started with: the group is not started
        // again on the same files before this one is down. Members of a
        // group only move on: left out as found, it stays left out until
        // the catalog places the group here again.)
        let _starting = self.starting.lock();
        if self.stop.load(Ordering::Acquire) {
            return true;
        }
        let Some(raft) = self.raft(db, group) else { return true };
        if self.members(group).contains(&self.me) {
            return true;
        }
        self.groups.write().remove(&key);
        self.contact.lock().remove(&key);
        self.hints.lock().remove(&key);
        if let Some(log) = self.logs.lock().remove(&key) {
            log.stop();
        }
        tracing::info!(group = %group_name(db, group), "this node left a consensus group: its member here is shut down");
        let _ = self.run(async move { raft.shutdown().await });
        true
    }

    /// Retires, on a thread of its own, this node's member of a group if it
    /// was left out (see `retire_if_removed`): asked from the consensus
    /// runtime, whose threads the shutdown needs.
    fn retire_later(&self, db: &str, group: Group) {
        let Some(this) = self.this.lock().upgrade() else { return };
        // (One thread a group: it asks again until it is done.)
        if !self.retiring.lock().insert((db.to_string(), group)) {
            return;
        }
        let db = db.to_string();
        let key = (db.clone(), group);
        // Left out by joint members: given a few election timeouts first,
        // in which the leader commits the final members (were it to fail
        // before that, the next leader needs the old members' majority, this
        // node's vote among them).
        let joint = self.raft(&db, group).and_then(|r| self.left_out(&r)).unwrap_or(false);
        let grace = Duration::from_millis(self.config.election_timeout_ms() * 4);
        let started = std::thread::Builder::new().name("saltydb-retire".into()).spawn(move || {
            if joint {
                std::thread::sleep(grace);
            }
            // Asked again while the catalog places the group elsewhere and
            // the change of its members is not known here to be made (the
            // catalog takes the placement first; a member that never hears
            // of the change learns it from the others).
            while !this.retire_if_removed(&db, group) && !this.stop.load(Ordering::Acquire) {
                std::thread::sleep(grace);
            }
            this.retiring.lock().remove(&(db, group));
        });
        if let Err(e) = started {
            self.retiring.lock().remove(&key);
            tracing::warn!(error = %e, "a group this node left is not shut down: its thread could not be started");
        }
    }

    /// Sends a request to a group's leader, following `NotLeader` hints and
    /// waiting out elections.
    fn route<T>(
        &self,
        db: &str,
        group: Group,
        idempotent: bool,
        local: impl Fn() -> Result<Routed<T>>,
        remote: &Msg,
        decode: impl Fn(Msg) -> Result<Routed<T>>,
    ) -> Result<T> {
        let members = self.members(group);
        // (Elections take about a second: a group without a leader for this
        // long has lost its majority.)
        let deadline = Instant::now() + ROUTE_TIMEOUT;
        let mut rotate = 0usize;
        // Whether the next try follows the hinted leader: not after a node
        // tried answered that it does not lead and knows no other (the hint
        // may be stale: tried again, it answered the same until the request
        // gave up), the next member is tried instead.
        let mut follow = true;
        let mut last_err: Option<Error> = None;
        let _waiting = saltydb_core::cancel::waiting_for(|| {
            format!("the leader of {} ({})", group_name(db, group), remote.kind())
        });
        loop {
            if Instant::now() > deadline {
                return Err(last_err.unwrap_or_else(|| io_err(format!("no leader for {}", group_name(db, group)))));
            }
            // A hinted leader outside the members is one on its way out of
            // the group: it leads until the change commits.
            let target = std::mem::replace(&mut follow, true)
                .then(|| self.leader_hint(db, group))
                .flatten()
                .filter(|t| members.contains(t) || self.node_name(*t).is_some())
                .unwrap_or_else(|| {
                    rotate += 1;
                    members[rotate % members.len()]
                });
            let outcome = if target == self.me {
                if self.raft(db, group).is_some() {
                    local()
                } else {
                    Ok(Routed::NotLeader(None))
                }
            } else {
                match self.node_name(target) {
                    Some(name) => {
                        self.call(&name, remote, idempotent, Wait::Leading(db, group, target)).and_then(&decode)
                    }
                    None => Ok(Routed::NotLeader(None)),
                }
            };
            match outcome {
                Ok(Routed::Done(v)) => {
                    self.hints.lock().insert((db.to_string(), group), target);
                    return Ok(v);
                }
                Ok(Routed::NotLeader(hint)) => {
                    let mut hints = self.hints.lock();
                    match hint.filter(|h| *h != target) {
                        Some(h) => {
                            hints.insert((db.to_string(), group), h);
                        }
                        None => {
                            hints.remove(&(db.to_string(), group));
                            drop(hints);
                            follow = false;
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
                // A write that was sent and not answered is not sent again:
                // the node may have applied it (an increment would count
                // twice, and a value written again could replace one
                // written and acknowledged since).
                Err(e) if is_transport(&e) && !idempotent && !is_unsent(&e) => {
                    self.hints.lock().remove(&(db.to_string(), group));
                    let why = match &e {
                        Error::Cluster { message, .. } => message.clone(),
                        other => other.to_string(),
                    };
                    return Err(io_err(format!(
                        "the change was sent to the leader of {} and not confirmed ({why}); whether it was applied is not known",
                        group_name(db, group)
                    )));
                }
                Err(e) if is_transport(&e) => {
                    self.hints.lock().remove(&(db.to_string(), group));
                    last_err = Some(e);
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Leader side of a write: prepares and proposes the transaction.
    fn write_local(
        &self,
        db: &Arc<Database>,
        group: Group,
        ops: Vec<Op>,
        holder: u64,
    ) -> Result<Routed<RemoteExecuted>> {
        let Some(raft) = self.raft(db.name(), group) else { return Ok(Routed::NotLeader(None)) };
        if !self.is_leader(&raft) {
            return Ok(Routed::NotLeader(self.raft_leader(&raft)));
        }
        // (`accepted`: the cubes count the write as on its way until this
        // returns, with the write applied here or refused; one that was not
        // confirmed in time, until it is resolved: see
        // `count_until_resolved`.)
        let late = raft.clone();
        let (cmd, mut accepted) = match group {
            None => (
                Cmd {
                    timestamp_us: now_us(),
                    ops: db.prepare_catalog(ops)?,
                    shard: None,
                    batch: Vec::new(),
                    part: None,
                    user: saltydb_core::audit::acting(),
                },
                None,
            ),
            Some(shard) => {
                self.settle_owners(db.name(), shard)?;
                let (w, accepted) = db.prepare_shard(shard, &ops, holder)?;
                (
                    Cmd {
                        timestamp_us: now_us(),
                        ops,
                        shard: Some(w),
                        batch: Vec::new(),
                        part: None,
                        user: saltydb_core::audit::acting(),
                    },
                    Some(accepted),
                )
            }
        };
        // Without a quorum a write would wait forever: give up after a while.
        let _waiting = saltydb_core::cancel::waiting_for(|| {
            format!("a majority of {} to take the change", group_name(db.name(), group))
        });
        let proposed = match group {
            // Cell writes of a shard go through the group's proposer, which
            // puts those waiting together into one entry.
            Some(shard) if Database::batchable(&cmd.ops) => {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                let mut waiting = (raft, cmd, tx);
                loop {
                    let proposer = {
                        let mut proposers = self.proposers.lock();
                        proposers
                            .entry((db.name().to_string(), shard))
                            .or_insert_with(|| {
                                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                                self.handle.spawn(proposer(rx));
                                tx
                            })
                            .clone()
                    };
                    match proposer.send(waiting) {
                        Ok(()) => break,
                        // (Its task is gone: a new one.)
                        Err(back) => {
                            waiting = back.0;
                            self.proposers.lock().remove(&(db.name().to_string(), shard));
                        }
                    }
                }
                rx.recv().map_err(|_| io_err("cluster runtime stopped"))?
            }
            _ => self.run(propose(raft, cmd))?,
        };
        match proposed {
            Proposed::Reply(reply) => match reply.error {
                Some(e) => Err(e.into()),
                None => Ok(Routed::Done(RemoteExecuted { lsn: reply.lsn, catalog_lsn: db.last_lsn() })),
            },
            Proposed::NotLeader(leader) => Ok(Routed::NotLeader(leader)),
            // Not known to have failed: the entry is in the leader's log
            // and is committed if a majority takes it later. Said so, and
            // as the cluster's state, not as a failure (robustness X5: told
            // "did not reach a quorum", a client sent an increment again).
            Proposed::TimedOut => {
                if let Some(accepted) = accepted.take() {
                    Self::count_until_resolved(late, accepted);
                }
                Err(Error::Cluster {
                sent: true,
                message: format!(
                    "{} did not confirm the change within {}s (are enough replicas running?). Whether it was made is not known: it may still be. Read it back before sending it again",
                    group_name(db.name(), group),
                    WRITE_TIMEOUT.as_secs()
                ),
            })
            }
            // (As a write that timed out: not known to have failed.)
            Proposed::Discarded => {
                if let Some(accepted) = accepted.take() {
                    Self::count_until_resolved(late, accepted);
                }
                Err(Error::Cluster {
                    sent: true,
                    message: format!(
                        "{} changed its leader with the change in the old leader's log. Whether it was made is not known: it may still be. Read it back before sending it again",
                        group_name(db.name(), group)
                    ),
                })
            }
            Proposed::Failed(why) => Err(io_err(format!("consensus write failed: {why}"))),
        }
    }

    /// Grants ownership of a cube to a transaction on another node, if this
    /// node leads the cube's shard.
    fn lock_local(
        &self,
        db: &Arc<Database>,
        cube: &str,
        holder: u64,
        wait: Duration,
        lease: Duration,
    ) -> Result<Routed<u64>> {
        let model = db.model();
        let c = model.cube(cube)?;
        let Some(raft) = self.raft(db.name(), Some(c.shard())) else { return Ok(Routed::NotLeader(None)) };
        if !self.is_leader(&raft) {
            return Ok(Routed::NotLeader(self.raft_leader(&raft)));
        }
        self.settle_owners(db.name(), c.shard())?;
        db.own_cube(c, holder, wait, Some(lease))?;
        Ok(Routed::Done(db.applied_lsn(Some(c.shard()))))
    }

    /// Whether every member of a shard group has applied its log to `index`.
    /// The leader knows how far each follower's log has got, not how much of
    /// it the follower has applied: each is asked. (Taken for applied, a
    /// cube move deleted the copy a follower had yet to adopt, and its cube
    /// stayed empty.)
    fn applied_everywhere_local(&self, database: &str, shard: u32, index: u64) -> Result<Routed<bool>> {
        let Some(raft) = self.raft(database, Some(shard)) else { return Ok(Routed::NotLeader(None)) };
        if !self.is_leader(&raft) {
            return Ok(Routed::NotLeader(self.raft_leader(&raft)));
        }
        let others: Vec<NodeId> = self.members(Some(shard)).into_iter().filter(|n| *n != self.me).collect();
        let logged = {
            let m = raft.metrics();
            let m = m.borrow_watched();
            m.replication
                .as_ref()
                .is_some_and(|r| others.iter().all(|n| r.get(n).copied().flatten().is_some_and(|l| l.index >= index)))
        };
        let applied = |n: &NodeId| -> bool {
            let msg = Msg::AppliedHere { db: database.into(), shard, index };
            let asked = self.node_name(*n).map(|name| self.call(&name, &msg, true, Wait::For(CATALOG_ASK)));
            matches!(asked, Some(Ok(Msg::Applied(true))))
        };
        if !logged || !self.applied_here(database, shard, index) {
            return Ok(Routed::Done(false));
        }
        // The followers are asked at the same time: each answer is a round
        // trip of its own. (In turn, the answer took as long as all of them
        // together.)
        let everywhere = match others.as_slice() {
            [] => true,
            [one] => applied(one),
            several => std::thread::scope(|s| {
                let asked: Vec<_> = several.iter().map(|n| s.spawn(|| applied(n))).collect();
                asked.into_iter().all(|a| a.join().unwrap_or(false))
            }),
        };
        Ok(Routed::Done(everywhere))
    }

    /// Whether this node's member of a shard group has applied its log to
    /// `index`.
    fn applied_here(&self, database: &str, shard: u32, index: u64) -> bool {
        let Some(raft) = self.raft(database, Some(shard)) else { return false };
        let m = raft.metrics();
        let applied = m.borrow_watched().last_applied;
        applied.is_some_and(|l| l.index >= index)
    }

    fn renew_local(
        &self,
        db: &Arc<Database>,
        cube: &str,
        shard: u32,
        holder: u64,
        lease: Duration,
    ) -> Result<Routed<bool>> {
        let Some(raft) = self.raft(db.name(), Some(shard)) else { return Ok(Routed::NotLeader(None)) };
        if !self.is_leader(&raft) {
            return Ok(Routed::NotLeader(self.raft_leader(&raft)));
        }
        let model = db.model();
        let c = model.cube(cube)?;
        // (Moved, as the leader of the shard it left has it: its writers
        // find it on its new shard.)
        if c.shard() != shard {
            return Ok(Routed::Done(false));
        }
        self.settle_owners(db.name(), shard)?;
        db.renew_cube(c, holder, lease)?;
        Ok(Routed::Done(true))
    }

    /// Counts a write that was not confirmed in time as on its way to its
    /// cubes until it is applied here or cannot be any more: this node's
    /// member of the group has applied its log up to where it ended when
    /// the wait was given up, or leads the group no longer. (It was let go
    /// of at once: an entry still in the log is applied if a majority takes
    /// it later, into a cube a move had begun to copy meanwhile.)
    fn count_until_resolved(raft: Raft, accepted: saltydb_core::WritesAccepted) {
        let upto = raft.metrics().borrow_watched().last_log_index.unwrap_or(0);
        let started = std::thread::Builder::new().name("saltydb-late-write".into()).spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(600);
            loop {
                let (applied, leads) = {
                    let m = raft.metrics();
                    let m = m.borrow_watched();
                    (m.last_applied.map_or(0, |l| l.index), m.state == openraft::ServerState::Leader)
                };
                if applied >= upto || !leads || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            drop(accepted);
        });
        if let Err(e) = started {
            tracing::warn!(error = %e, "a write not confirmed in time is not counted as on its way");
        }
    }

    fn unlock_local(&self, db: &Arc<Database>, cube: &str, holder: u64) -> Result<Routed<()>> {
        let model = db.model();
        let c = model.cube(cube)?;
        let Some(raft) = self.raft(db.name(), Some(c.shard())) else { return Ok(Routed::NotLeader(None)) };
        if !self.is_leader(&raft) {
            return Ok(Routed::NotLeader(self.raft_leader(&raft)));
        }
        db.release_cube(c, holder);
        Ok(Routed::Done(()))
    }

    fn database(&self, registry: &Weak<Registry>, name: &str) -> Result<Arc<Database>> {
        registry.upgrade().and_then(|r| r.get(name).cloned()).ok_or_else(|| Error::not_found("Database", name))
    }

    /// The catalog position this node has reached, sent along with what it
    /// asks of another node: a cube made a moment ago is known here before
    /// the node its shard is led by has applied the change, and that node
    /// answered "not found" to the first write of the cube (one run in ten
    /// of a test that makes cubes and writes to them at once).
    fn catalog_seen(&self, database: &str) -> u64 {
        self.database(&self.registry_hint(), database).map_or(0, |db| db.last_lsn())
    }

    /// Waits for this node's catalog to come as far as its leader's (a
    /// moment at most): a node that does not know what a request names may
    /// be the moment behind that the change takes to reach it. Where no
    /// leader is known, or it cannot be asked (a node just started), as far
    /// as any of the other nodes.
    pub fn catch_up_catalog(&self, db: &Database) {
        let ask = |id: NodeId| -> Option<u64> {
            let msg = Msg::CatalogPosition { db: db.name().to_string() };
            match self.call(&self.node_name(id)?, &msg, true, Wait::For(CATALOG_ASK)) {
                Ok(Msg::CatalogAt(at)) => Some(at),
                _ => None,
            }
        };
        let leader = self.leader_hint(db.name(), None);
        if leader != Some(self.me) {
            let others = || self.members(None).into_iter().filter(|id| *id != self.me && Some(*id) != leader);
            let furthest = leader.and_then(ask).or_else(|| others().filter_map(ask).max());
            let _ = db.await_catalog_for(furthest.unwrap_or(0), CATALOG_ASK);
        }
    }

    /// MDX pushdown: runs a query on the leader of the cube's shard.
    pub fn execute_mdx(
        &self,
        db: &str,
        shard: u32,
        text: &str,
        opts: MdxOptions,
        model: &Model,
        identity: &crate::auth::Identity,
        sandbox: Option<(String, String, u64)>,
        session_subsets: Vec<crate::session_subsets::Entry>,
    ) -> Result<CellsetResult> {
        let catalog = self.catalog_seen(db);
        let msg = || Msg::ExecuteMdx {
            db: db.into(),
            mdx: text.into(),
            strict_names: opts.strict_names,
            identity: Some((identity.user.clone(), identity.groups.clone(), identity.admin)),
            sandbox: sandbox.clone(),
            session_subsets: session_subsets.clone(),
            catalog,
        };
        let decode = |m| match m {
            Msg::Cellset(w) => Ok(Routed::Done(w)),
            Msg::NotLeader { leader } => Ok(Routed::NotLeader(leader)),
            other => Err(io_err(format!("unexpected reply {other:?}"))),
        };
        let wire = self.route(db, Some(shard), true, || decode(self.here(msg())?), &msg(), decode)?;
        self.saw_positions(db, &wire.positions);
        wire.into_result(model)
    }

    /// The node stops: a group whose runtime waits for entries to be
    /// acknowledged after a snapshot install that cannot end now would not
    /// stop, so they are refused first (`LogStore::stop`).
    fn stop_logs(&self) {
        for (_, log) in self.logs.lock().drain() {
            log.stop();
        }
    }

    pub fn stop(&self) {
        if self.stop.swap(true, Ordering::AcqRel) {
            return;
        }
        let rafts: Vec<Raft> = {
            // (A group being started is done first; none is started after.)
            let _starting = self.starting.lock();
            self.stop_logs();
            self.groups.write().drain().map(|(_, (r, _))| r).collect()
        };
        for r in rafts {
            let _ = self.run(async move { r.shutdown().await });
        }
        if let Some(rt) = self.runtime.lock().take() {
            rt.shutdown_background();
        }
    }
}

fn group_name(db: &str, group: Group) -> String {
    match group {
        None => format!("{db}/catalog"),
        Some(s) => format!("{db}/shard {s}"),
    }
}

fn is_transport(e: &Error) -> bool {
    matches!(e, Error::Cluster { .. })
}

use saltydb_core::time::now_us;

impl Remote for Cluster {
    fn execute(&self, database: &str, shard: Option<u32>, ops: Vec<Op>) -> Result<RemoteExecuted> {
        self.execute_as(database, shard, ops, 0)
    }

    fn execute_as(&self, database: &str, shard: Option<u32>, ops: Vec<Op>, holder: u64) -> Result<RemoteExecuted> {
        let catalog = self.catalog_seen(database);
        let msg = Msg::Execute {
            db: database.into(),
            group: shard,
            ops: ops.clone(),
            holder,
            catalog,
            user: saltydb_core::audit::acting(),
        };
        let registry = self.registry_hint();
        self.route(
            database,
            shard,
            false,
            || {
                let db = self.database(&registry, database)?;
                self.write_local(&db, shard, ops.clone(), holder)
            },
            &msg,
            |m| match m {
                Msg::Executed(r) => Ok(Routed::Done(r)),
                Msg::NotLeader { leader } => Ok(Routed::NotLeader(leader)),
                other => Err(io_err(format!("unexpected reply {other:?}"))),
            },
        )
    }

    fn read_cells(&self, database: &str, shard: u32, cube: &str, coords: Places) -> Result<Vec<CellValue>> {
        self.read_cells_from(database, shard, cube, coords, None)
    }

    fn read_cells_in_sandbox(
        &self,
        database: &str,
        shard: u32,
        cube: &str,
        coords: Places,
        sandbox: (String, String, u64),
    ) -> Result<Vec<CellValue>> {
        self.read_cells_from(database, shard, cube, coords, Some(sandbox))
    }

    fn lock_cube(
        &self,
        database: &str,
        shard: u32,
        cube: &str,
        holder: u64,
        wait: Duration,
        lease: Duration,
    ) -> Result<u64> {
        let msg = Msg::LockCube {
            db: database.into(),
            cube: cube.into(),
            holder,
            wait_ms: wait.as_millis() as u64,
            lease_ms: lease.as_millis() as u64,
            catalog: self.catalog_seen(database),
        };
        let registry = self.registry_hint();
        self.route(
            database,
            Some(shard),
            true,
            || {
                let db = self.database(&registry, database)?;
                self.lock_local(&db, cube, holder, wait, lease)
            },
            &msg,
            |m| match m {
                Msg::Locked { lsn } => Ok(Routed::Done(lsn)),
                Msg::NotLeader { leader } => Ok(Routed::NotLeader(leader)),
                other => Err(io_err(format!("unexpected reply {other:?}"))),
            },
        )
    }

    fn unlock_cube(&self, database: &str, shard: u32, cube: &str, holder: u64) -> Result<()> {
        let msg = Msg::UnlockCube { db: database.into(), cube: cube.into(), holder };
        let registry = self.registry_hint();
        self.route(
            database,
            Some(shard),
            true,
            || {
                let db = self.database(&registry, database)?;
                self.unlock_local(&db, cube, holder)
            },
            &msg,
            |m| match m {
                Msg::Ok => Ok(Routed::Done(())),
                Msg::NotLeader { leader } => Ok(Routed::NotLeader(leader)),
                other => Err(io_err(format!("unexpected reply {other:?}"))),
            },
        )
    }

    fn renew_cube(&self, database: &str, shard: u32, cube: &str, holder: u64, lease: Duration) -> Result<bool> {
        let msg = Msg::RenewCube {
            db: database.into(),
            cube: cube.into(),
            shard,
            holder,
            lease_ms: lease.as_millis() as u64,
        };
        let registry = self.registry_hint();
        self.route(
            database,
            Some(shard),
            true,
            || {
                let db = self.database(&registry, database)?;
                self.renew_local(&db, cube, shard, holder, lease)
            },
            &msg,
            |m| match m {
                Msg::Applied(kept) => Ok(Routed::Done(kept)),
                Msg::NotLeader { leader } => Ok(Routed::NotLeader(leader)),
                other => Err(io_err(format!("unexpected reply {other:?}"))),
            },
        )
    }

    fn cube_cells(
        &self,
        database: &str,
        shard: u32,
        cube: &str,
        start: usize,
        limit: usize,
    ) -> Result<Vec<saltydb_core::CellWrite>> {
        let msg = Msg::CubeCells { db: database.into(), cube: cube.into(), start: start as u64, limit: limit as u64 };
        let registry = self.registry_hint();
        self.route(
            database,
            Some(shard),
            true,
            || {
                let db = self.database(&registry, database)?;
                let model = db.model();
                let c = model.cube(cube)?;
                if !self.serves_reads(database, c.shard()) {
                    return Ok(Routed::NotLeader(self.leader_hint(database, Some(c.shard()))));
                }
                Ok(Routed::Done(c.stored_cells_page(start, limit)?))
            },
            &msg,
            |m| match m {
                Msg::CellPage(cells) => Ok(Routed::Done(cells)),
                Msg::NotLeader { leader } => Ok(Routed::NotLeader(leader)),
                other => Err(io_err(format!("unexpected reply {other:?}"))),
            },
        )
    }

    fn cube_cell_count(&self, database: &str, shard: u32, cube: &str) -> Result<u64> {
        let msg = Msg::CubeCount { db: database.into(), cube: cube.into() };
        let registry = self.registry_hint();
        self.route(
            database,
            Some(shard),
            true,
            || {
                let db = self.database(&registry, database)?;
                let model = db.model();
                let c = model.cube(cube)?;
                if !self.serves_reads(database, c.shard()) {
                    return Ok(Routed::NotLeader(self.leader_hint(database, Some(c.shard()))));
                }
                let (n, t) = c.stored_cells();
                Ok(Routed::Done((n + t) as u64))
            },
            &msg,
            |m| match m {
                Msg::Count(n) => Ok(Routed::Done(n)),
                Msg::NotLeader { leader } => Ok(Routed::NotLeader(leader)),
                other => Err(io_err(format!("unexpected reply {other:?}"))),
            },
        )
    }

    fn shard_applied_everywhere(&self, database: &str, shard: u32, index: u64) -> Result<bool> {
        let msg = Msg::ShardApplied { db: database.into(), shard, index };
        self.route(
            database,
            Some(shard),
            true,
            || self.applied_everywhere_local(database, shard, index),
            &msg,
            |m| match m {
                Msg::Applied(b) => Ok(Routed::Done(b)),
                Msg::NotLeader { leader } => Ok(Routed::NotLeader(leader)),
                other => Err(io_err(format!("unexpected reply {other:?}"))),
            },
        )
    }

    fn follow_catalog(&self, database: &str) {
        if let Ok(db) = self.database(&self.registry_hint(), database) {
            self.catch_up_catalog(&db);
        }
    }

    fn membership_applied(&self, _database: &str, membership: &ClusterMembership) {
        if *self.membership.read() != *membership {
            self.apply_membership(membership);
        }
    }

    /// Cube ownership is a lease in the memory of the shard's leader: a
    /// node that has just been elected does not know the ones its
    /// predecessor granted. Before it grants one or takes a write in a term
    /// of its own, it asks every other node which cubes of the shard it
    /// knows to be owned (the old leader, if it is up, what it granted; every
    /// node, what its transactions own there) and takes them up for what is
    /// left of their leases. (Taken up only with the owner's next renewal,
    /// up to a fifth of a lease later, another writer got in between.) A
    /// node that does not answer in time, or that this node could not reach
    /// a moment ago, is not waited for: what its transactions own lapses
    /// then, as when it is cut off from the leader. Done as soon as the node
    /// leads (see `settle_led`); a grant or write that comes first waits.
    fn settle_owners(&self, database: &str, shard: u32) -> Result<()> {
        let Some(raft) = self.raft(database, Some(shard)) else { return Ok(()) };
        let term = {
            let m = raft.metrics();
            let m = m.borrow_watched();
            if m.current_leader != Some(self.me) {
                return Ok(());
            }
            m.current_term
        };
        let key = (database.to_string(), shard);
        if self.settled.lock().get(&key) == Some(&term) {
            return Ok(());
        }
        let one = self.settling.lock().entry(key.clone()).or_default().clone();
        let _settling = one.lock();
        if self.settled.lock().get(&key) == Some(&term) {
            return Ok(());
        }
        let db = self.database(&self.registry_hint(), database)?;
        let others: Vec<String> = {
            let m = self.membership.read();
            m.nodes.iter().filter(|n| n.id != self.me).map(|n| n.name.clone()).collect()
        };
        let msg = Msg::ShardOwners { db: database.into(), shard };
        let down = |node: &String| {
            let peer = self.peers.read().get(node).cloned();
            peer.is_some_and(|p| p.down_until.lock().is_some_and(|until| Instant::now() < until))
        };
        let ask = |node: &String| match down(node) {
            true => Vec::new(),
            false => match self.call(node, &msg, true, Wait::For(CATALOG_ASK)) {
                Ok(Msg::Owners(owners)) => owners,
                _ => Vec::new(),
            },
        };
        let mut owners = db.owners_of_shard(shard);
        let asked: Vec<Vec<(String, u64, u64)>> = std::thread::scope(|s| {
            let asking: Vec<_> = others.iter().map(|n| s.spawn(|| ask(n))).collect();
            asking.into_iter().map(|a| a.join().unwrap_or_default()).collect()
        });
        owners.extend(asked.into_iter().flatten());
        db.adopt_owners(shard, &owners);
        self.settled.lock().insert(key, term);
        Ok(())
    }

    fn serves_reads(&self, database: &str, shard: u32) -> bool {
        let group = Some(shard);
        let Some(raft) = self.raft(database, group) else { return false };
        if !self.is_leader(&raft) {
            return false;
        }
        // A leader answers reads only while a majority has acknowledged it
        // recently (a lease shorter than the time the others wait before
        // electing another): a leader cut off from the others still takes
        // itself for the leader, and would answer from the past while they
        // go on without it. A lease that has just run out (a slow
        // heartbeat) is waited for briefly.
        if self.members(group).len() <= 1 {
            return true;
        }
        let _waiting = saltydb_core::cancel::waiting_for(|| {
            format!("a majority of {} to acknowledge this leader", group_name(database, group))
        });
        let deadline = Instant::now() + LEASE_WAIT;
        loop {
            // (And one just elected may not have applied what was committed
            // before it: it has once it applied an entry of its own term,
            // the first it logs.)
            let (leads, acknowledged, caught_up) = {
                let m = raft.metrics();
                let m = m.borrow_watched();
                (
                    m.current_leader == Some(self.me) && m.state == openraft::ServerState::Leader,
                    acknowledged_for(&m, self.me),
                    m.last_applied.is_some_and(|at| at.leader_id.term == m.current_term),
                )
            };
            if !leads {
                return false;
            }
            let lease = Duration::from_millis(
                self.config.election_timeout_ms() * 2 * LEADER_LEASE_SHARE.0 / LEADER_LEASE_SHARE.1,
            );
            if caught_up && acknowledged.is_some_and(|age| age <= lease) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn leader_committed(&self, database: &str, shard: u32) -> Option<u64> {
        let (at, committed) = *self.contact.lock().get(&(database.to_string(), Some(shard)))?;
        (at.elapsed() < CONTACT_FRESH).then_some(committed)
    }

    fn leaf_cells(&self, database: &str, shard: u32, cube: &str, under: Vec<ElementId>) -> Result<LeafCells> {
        let catalog = self.catalog_seen(database);
        let msg = || Msg::LeafCells { db: database.into(), cube: cube.into(), under: under.clone(), catalog };
        let decode = |m| match m {
            Msg::LeavesAt { leaves, positions } => {
                self.saw_positions(database, &positions);
                Ok(Routed::Done(leaves))
            }
            Msg::NotLeader { leader } => Ok(Routed::NotLeader(leader)),
            other => Err(io_err(format!("unexpected reply {other:?}"))),
        };
        self.route(database, Some(shard), true, || decode(self.here(msg())?), &msg(), decode)
    }
}

impl Cluster {
    fn registry_hint(&self) -> Weak<Registry> {
        self.registry.lock().clone()
    }

    /// A read routed to a group's leader that finds this node the leader:
    /// asked before (where it was not, or its lease was not yet good), it
    /// may have been elected since. Answered here as another node's request
    /// would be; were it not, the read went from member to member, each
    /// naming this node, until it gave up.
    fn here(&self, msg: Msg) -> Result<Msg> {
        serve::answer(&self.registry_hint(), self, msg)
    }
}

/// Sends a query's result from one end of a connection between nodes to
/// the other, as a node answers another's query (tests: what the two ends
/// hold meanwhile).
#[cfg(feature = "test-support")]
pub fn send_cellset(result: CellsetResult, model: &Model) -> Result<CellsetResult> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(io_err)?;
    let at = listener.local_addr().map_err(io_err)?;
    let sender = std::thread::spawn(move || -> Result<()> {
        let (s, _) = listener.accept().map_err(io_err)?;
        let msg = Msg::Cellset(WireCellset::from(result));
        write_msg(&mut Wire::Plain(s), &msg)
    });
    let mut s = Wire::Plain(TcpStream::connect(at).map_err(io_err)?);
    let reply = read_reply(&mut s, || None);
    sender.join().map_err(|_| io_err("the sender failed"))??;
    match reply? {
        Msg::Cellset(w) => w.into_result(model),
        other => Err(io_err(format!("unexpected reply {}", other.kind()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The age of a leader's last acknowledgement by a majority is worked
    /// out when it is asked for, from when that acknowledged request was
    /// sent: the same published state reads older as time passes (a leader
    /// whose consensus task is held up does not keep a fresh-looking lease).
    /// A sole voter needs no acknowledgement; a node that is not it has none.
    #[test]
    fn a_leaders_acknowledgement_ages_as_it_is_read() {
        let members = |ids: &[NodeId]| {
            Arc::new(crate::raft::StoredMembership::new(
                None,
                openraft::Membership::new_with_defaults(vec![ids.iter().copied().collect()], ids.iter().copied()),
            ))
        };
        let mut m = openraft::RaftMetrics::<TypeConfig>::new_initial(1);
        m.membership_config = members(&[1, 2, 3]);
        assert_eq!(acknowledged_for(&m, 1), None, "none acknowledged yet");
        let at = <openraft::type_config::alias::InstantOf<TypeConfig> as openraft::Instant>::now()
            - Duration::from_millis(300);
        m.last_quorum_acked = Some(openraft::metrics::SerdeInstant::new(at));
        let first = acknowledged_for(&m, 1).unwrap();
        assert!(first >= Duration::from_millis(300), "{first:?}");
        std::thread::sleep(Duration::from_millis(60));
        let later = acknowledged_for(&m, 1).unwrap();
        assert!(later >= first + Duration::from_millis(60), "{first:?} then {later:?}");
        m.membership_config = members(&[1]);
        m.last_quorum_acked = None;
        assert_eq!(acknowledged_for(&m, 1), Some(Duration::ZERO));
        assert_eq!(acknowledged_for(&m, 2), None);
    }

    #[test]
    fn secrets_compare_whole() {
        assert!(crate::auth::same_text("s3cret", "s3cret") && crate::auth::same_text("", ""));
        assert!(
            !crate::auth::same_text("s3cret", "s3creT")
                && !crate::auth::same_text("s3cret", "s3cre")
                && !crate::auth::same_text("", "x")
        );
    }

    /// A message larger than a whole frame is written onto the connection
    /// as it is encoded, with its length counted first; a message is read
    /// from the connection as it arrives, and must be the whole frame.
    #[test]
    fn frames_are_written_and_read_as_they_go() {
        let cells: Vec<CellValue> = (0..20_000).map(|i| CellValue::Number(f64::from(i) + 0.5)).collect();
        let msg = Msg::CellsAt { cells: cells.clone(), positions: vec![(1, 2)] };
        let mut whole = Vec::new();
        write_frame(&mut whole, &msg, usize::MAX).unwrap();
        // Larger than a whole frame: written out twice, the same bytes.
        let mut streamed = Vec::new();
        write_frame(&mut streamed, &msg, 1_000).unwrap();
        assert!(whole.len() > 100_000 && streamed == whole);
        let len = u32::from_le_bytes(whole[..4].try_into().unwrap()) as usize;
        assert_eq!(len, whole.len() - 4);
        // Read as it arrives, a few bytes at a time.
        struct Dribble<'a>(&'a [u8]);
        impl Read for Dribble<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = buf.len().min(self.0.len()).min(7);
                buf[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let mut r = Dribble(&whole[4..]);
        match decode_frame::<_, Msg>(&mut r, len, || None).unwrap() {
            Msg::CellsAt { cells: back, positions } => assert!(back == cells && positions == [(1, 2)]),
            other => panic!("{}", other.kind()),
        }
        // A frame longer than its message, one cut short, one that does not
        // decode: refused (the connection is then dropped).
        let mut longer = whole[4..].to_vec();
        longer.push(0);
        assert!(decode_frame::<_, Msg>(&mut Dribble(&longer), len + 1, || None).is_err());
        assert!(decode_frame::<_, Msg>(&mut Dribble(&whole[4..len]), len, || None).is_err());
        assert!(decode_frame::<_, Msg>(&mut Dribble(&[0xff; 64]), 64, || None).is_err());
        // Nothing more of the connection than the frame is read.
        let mut two = whole[4..].to_vec();
        two.extend_from_slice(b"next");
        let mut r = Dribble(&two);
        assert!(decode_frame::<_, Msg>(&mut r, len, || None).is_ok());
        assert_eq!(r.0, b"next");
        // A wait given up while the frame comes says why.
        struct Silent;
        impl Read for Silent {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(ErrorKind::WouldBlock, "nothing yet"))
            }
        }
        let e = decode_frame::<_, Msg>(&mut Silent, 10, || Some(io_err("the leader changed"))).unwrap_err();
        assert!(e.to_string().contains("the leader changed"), "{e}");
    }

    /// A peer that stops halfway through a frame, on a connection with a
    /// read timeout (a handshake), fails the read when the timeout runs
    /// out: the thread is not held for good.
    #[test]
    fn a_frame_stopped_halfway_times_out() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            // The first half of a message that decodes, then nothing.
            let msg = Msg::CellsAt { cells: vec![CellValue::Number(1.5); 100], positions: Vec::new() };
            let mut frame = Vec::new();
            write_frame(&mut frame, &msg, usize::MAX).unwrap();
            s.write_all(&frame[..frame.len() / 2]).unwrap();
            std::thread::sleep(Duration::from_secs(5));
        });
        let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
        s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(read_msg(&mut s).is_err());
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)), Ok(true));
        peer.join().unwrap();
    }

    /// Places of cells and leaves go as one block of ids each, and come
    /// back as they went; blocks that do not divide into places are
    /// refused as they are read.
    #[test]
    fn places_of_cells_go_as_one_block() {
        let coords = Places::of(&[vec![1, 2, 3], vec![4, 5, 6]]).unwrap();
        let msg =
            Msg::ReadCells { db: "D".into(), cube: "C".into(), coords: coords.clone(), sandbox: None, catalog: 7 };
        let mut buf = Vec::new();
        ciborium::into_writer(&msg, &mut buf).unwrap();
        match ciborium::from_reader::<Msg, _>(&buf[..]).unwrap() {
            Msg::ReadCells { coords: back, .. } => assert_eq!(back, coords),
            other => panic!("{other:?}"),
        }
        let leaves = vec![(vec![1, 2], 1.5), (vec![3, 4], -2.0)];
        let msg = Msg::LeavesAt { leaves: LeafCells::of(&leaves, 2).unwrap(), positions: vec![] };
        let mut buf = Vec::new();
        ciborium::into_writer(&msg, &mut buf).unwrap();
        match ciborium::from_reader::<Msg, _>(&buf[..]).unwrap() {
            Msg::LeavesAt { leaves: back, .. } => assert_eq!(back.into_pairs(), leaves),
            other => panic!("{other:?}"),
        }
        // A block cut short (five ids of places three wide) is refused.
        #[derive(Serialize)]
        struct Raw {
            width: u32,
            ids: Vec<u32>,
        }
        let mut buf = Vec::new();
        ciborium::into_writer(&Raw { width: 3, ids: vec![1, 2, 3, 4, 5] }, &mut buf).unwrap();
        assert!(ciborium::from_reader::<Places, _>(&buf[..]).is_err());
    }

    fn handshake_config(node: &str, secret: &str) -> ClusterConfig {
        let cfg = crate::config::Config::from_json(&format!(
            r#"{{"Cluster":{{"NodeId":"{node}","CatalogNode":"a","Secret":"{secret}","Nodes":[{{"Id":"a","Address":"127.0.0.1:1"}},{{"Id":"b","Address":"127.0.0.1:2"}}]}},
                "Databases":[{{"Name":"P","Storage":{{"DataDirectory":"x"}}}}]}}"#
        ))
        .unwrap();
        cfg.cluster.unwrap()
    }

    /// A member the catalog saved at an address of another machine (added
    /// by `AddNode` while it was allowed) is not spoken to in clear by a
    /// node whose configuration has neither `Tls` nor `AllowUnencrypted`:
    /// the connection is refused before anything is sent.
    #[test]
    fn a_saved_member_on_another_machine_is_not_spoken_to_in_clear() {
        let cluster = Cluster::new(handshake_config("a", "a-secret-nobody-guesses"));
        let mut m = cluster.membership();
        m.nodes.push(MemberNode { id: 9, name: "far".into(), address: "192.0.2.7:7101".into() });
        cluster.apply_membership(&m);
        let peer = cluster.peers.read().get("far").cloned().expect("the saved member is a peer");
        let refused = cluster.connect(&peer).err().expect("refused").to_string();
        assert!(refused.contains("Cluster.Tls") && refused.contains("192.0.2.7:7101"), "{refused}");
        // (One on this machine is tried as before.)
        let near = cluster.peers.read().get("b").cloned().unwrap();
        let tried = cluster.connect(&near).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(!tried.contains("Cluster.Tls"), "{tried}");
    }

    /// A result sent to another node arrives as it was: the same axes,
    /// tuple for tuple and flag for flag, with each member written once
    /// however many tuples it is in; and one whose rows do not fit its
    /// members is refused, not read wrongly.
    #[test]
    fn an_axis_travels_as_its_members_and_rows() {
        use saltydb_core::{mdx, DatabaseConfig, ElementType, Op};
        let dir = tempfile::tempdir().unwrap();
        let mut c = DatabaseConfig::in_dir("W", dir.path());
        c.storage.sync_mode = saltydb_core::config::SyncMode::Never;
        let db = saltydb_core::Database::open(c).unwrap();
        let mut ops = Vec::new();
        for (d, n) in [("Berth", 200usize), ("Tide", 100), ("Gauge", 1)] {
            ops.push(Op::CreateDimension { name: d.into() });
            for i in 0..n {
                ops.push(Op::AddElement {
                    dimension: d.into(),
                    hierarchy: String::new(),
                    name: format!("{d} number {i}"),
                    element_type: ElementType::Numeric,
                });
            }
        }
        ops.push(Op::CreateCube {
            name: "Moorings".into(),
            dimensions: vec!["Berth".into(), "Tide".into(), "Gauge".into()],
        });
        db.execute(ops).unwrap();
        let model = db.model();
        let q = mdx::parse_query(
            "SELECT {[Gauge].[Gauge].[Gauge number 0]} ON 0,              {TM1SUBSETALL([Berth].[Berth])} * {TM1SUBSETALL([Tide].[Tide])} ON 1 FROM [Moorings]",
        )
        .unwrap();
        let result = mdx::execute(&model, &q, mdx::MdxOptions::default(), &mdx::AllowAll).unwrap();
        let shape = |r: &CellsetResult| -> Vec<Vec<Vec<(String, i64, i64, i64)>>> {
            r.axes
                .iter()
                .map(|a| {
                    a.tuples
                        .iter()
                        .map(|t| {
                            t.iter()
                                .map(|m| (m.unique_name.to_string(), m.ordinal, m.display_info, m.display_info_above))
                                .collect()
                        })
                        .collect()
                })
                .collect()
        };
        let before = shape(&result);
        assert_eq!(before[1].len(), 20_000);
        // (What the axes took with every member of every tuple written
        // out, as they were sent before: for the figure alone.)
        if std::env::var_os("SALTYDB_WIRE_SIZES").is_some() {
            #[derive(Serialize)]
            struct Whole {
                dimension: String,
                hierarchy: String,
                element: Option<ElementId>,
                name: String,
                unique_name: String,
                ordinal: i64,
                weight: f64,
                display_info: i64,
                display_info_above: i64,
                attributes_only: Option<Vec<String>>,
            }
            let whole: Vec<Vec<Vec<Whole>>> = result
                .axes
                .iter()
                .map(|a| {
                    a.tuples
                        .iter()
                        .map(|t| {
                            t.iter()
                                .map(|m| Whole {
                                    dimension: m.dimension.name().to_string(),
                                    hierarchy: (&*m.hierarchy).into(),
                                    element: m.element,
                                    name: (&*m.name).into(),
                                    unique_name: (&*m.unique_name).into(),
                                    ordinal: m.ordinal,
                                    weight: m.weight,
                                    display_info: m.display_info,
                                    display_info_above: m.display_info_above,
                                    attributes_only: None,
                                })
                                .collect()
                        })
                        .collect()
                })
                .collect();
            let mut bytes = Vec::new();
            ciborium::into_writer(&whole, &mut bytes).unwrap();
            println!("the same with every member of every tuple written out: {} bytes", bytes.len());
        }
        let wire = WireCellset::from(result);
        assert_eq!(wire.axes[1].members.len(), 300, "each member once");
        let mut bytes = Vec::new();
        ciborium::into_writer(&wire.axes, &mut bytes).unwrap();
        // (Every member of every tuple written out in full, these axes were
        // 7.2 MB; 0.2 MB now.)
        assert!(bytes.len() < 400_000, "{} bytes for two axes", bytes.len());
        if std::env::var_os("SALTYDB_WIRE_SIZES").is_some() {
            println!("axes of 20,000 tuples of two members out of 300: {} bytes", bytes.len());
        }
        let back = wire.into_result(&model).unwrap();
        assert_eq!(shape(&back), before);
        // Rows that name a member the axis does not carry, or are cut short.
        let mut broken =
            WireCellset::from(mdx::execute(&model, &q, mdx::MdxOptions::default(), &mdx::AllowAll).unwrap());
        broken.axes[1].places[0] = 300;
        assert!(broken.into_result(&model).is_err());
        let mut short =
            WireCellset::from(mdx::execute(&model, &q, mdx::MdxOptions::default(), &mdx::AllowAll).unwrap());
        short.axes[1].places.pop();
        assert!(short.into_result(&model).is_err());
    }

    /// Nodes prove the secret to each other without sending it; a node
    /// that does not know it is refused, and a node sent to an address
    /// where something else answers gives nothing of it away (security M3).
    #[test]
    fn the_secret_is_proven_not_sent() {
        const SECRET: &str = "a-secret-nobody-guesses";
        let serve_one = |cluster: Arc<Cluster>| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let t = std::thread::spawn(move || {
                let (s, _) = listener.accept().unwrap();
                let mut s = Wire::Plain(s);
                admit(&mut s, &cluster, Instant::now() + HANDSHAKE_DEADLINE)
            });
            (addr, t)
        };
        let reached = Cluster::new(handshake_config("a", SECRET));
        // A member with the secret.
        let (addr, t) = serve_one(reached.clone());
        let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert!(introduce(&mut s, &handshake_config("b", SECRET)).is_ok());
        assert!(t.join().unwrap());
        // A member with another secret: refused, and it learns so.
        let (addr, t) = serve_one(reached.clone());
        let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert!(matches!(
            introduce(&mut s, &handshake_config("b", "another-secret-entirely")),
            Err(Introduced::Refused(_))
        ));
        assert!(!t.join().unwrap());
        // The handshake of earlier releases (the secret as it is): refused.
        let (addr, t) = serve_one(reached.clone());
        let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        use ciborium::Value as C;
        let hello = C::Map(vec![(
            C::Text("Hello".into()),
            C::Map(vec![
                (C::Text("node".into()), C::Text("b".into())),
                (C::Text("secret".into()), C::Text(SECRET.into())),
            ]),
        )]);
        let mut frame = vec![0u8; 4];
        ciborium::into_writer(&hello, &mut frame).unwrap();
        let len = (frame.len() - 4) as u32;
        frame[..4].copy_from_slice(&len.to_le_bytes());
        s.write_all(&frame).unwrap();
        assert!(!t.join().unwrap());

        // Something else answering: it hears the node's name and a random
        // number, and gets no proof of the secret.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let impostor = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut s = Wire::Plain(s);
            let mut heard = Vec::new();
            let greet = read_msg(&mut s).unwrap();
            heard.push(format!("{greet:?}"));
            write_msg(&mut s, &Msg::Prove { nonce: vec![7; 32], mac: vec![0; 32] }).unwrap();
            s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            let mut rest = Vec::new();
            let _ = s.read_to_end(&mut rest);
            heard.push(String::from_utf8_lossy(&rest).into_owned());
            heard
        });
        let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert!(matches!(introduce(&mut s, &handshake_config("b", SECRET)), Err(Introduced::Refused(_))));
        drop(s);
        let heard = impostor.join().unwrap();
        assert!(heard[0].starts_with("Greet"), "{heard:?}");
        assert!(heard.iter().all(|h| !h.contains(SECRET)) && heard[1].is_empty(), "{heard:?}");

        // A connection that sends its handshake slowly is let go.
        let (addr, t) = serve_one(reached);
        let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
        let started = Instant::now();
        let dribble = std::thread::spawn(move || {
            for b in 64u32.to_le_bytes() {
                if s.write_all(&[b]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            s
        });
        assert!(!t.join().unwrap());
        assert!(started.elapsed() < HANDSHAKE_DEADLINE + Duration::from_secs(2), "{:?}", started.elapsed());
        drop(dribble.join().unwrap());
    }

    /// A shard's group is started once however many ask for it at once (a
    /// node given a shard asked as the membership was applied and as the
    /// first entry came: two groups wrote the same files, and one renamed
    /// the other's vote away), and an entry for a shard the database does
    /// not hold yet starts no group.
    #[test]
    fn a_group_is_started_once_and_only_for_a_shard_held() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("p").to_string_lossy().replace('\\', "/");
        let cfg = crate::config::Config::from_json(&format!(
            r#"{{"Cluster":{{"NodeId":"a","CatalogNode":"a","Secret":"0123456789abcdef","Shards":2,"Replicas":1,
                 "Nodes":[{{"Id":"a","Address":"127.0.0.1:1"}},{{"Id":"b","Address":"127.0.0.1:2"}}]}},
                "Databases":[{{"Name":"P","Storage":{{"DataDirectory":"{data}","SyncMode":"Never"}}}}]}}"#
        ))
        .unwrap();
        let held = cfg.cluster.as_ref().unwrap().local_shards();
        assert_eq!(held.len(), 1, "{held:?}");
        let (mine, other) = (held[0], 1 - held[0]);
        let registry = Arc::new(crate::server::Registry::open(&cfg).unwrap());
        let cluster = registry.cluster().unwrap().clone();
        let db = registry.get("P").unwrap().clone();
        let weak = Arc::downgrade(&registry);

        // The shard of another node: refused, nothing started.
        let Err(e) = raft_for(&weak, &cluster, "P", Some(other)) else { panic!("another node's shard started here") };
        assert!(e.to_string().contains("not held here yet"), "{e}");
        assert!(cluster.raft("P", Some(other)).is_none());

        // Its own shard, asked for by many at once: one group, which elects
        // itself (a vote saved) and keeps running.
        let dir_of = crate::raft::group_dir(&db, Some(mine));
        let gate = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                let (cluster, db, gate) = (&cluster, &db, &gate);
                s.spawn(move || {
                    gate.wait();
                    start_group(cluster, db, Some(mine), true).unwrap();
                });
            }
        });
        // (An entry for it now finds the group there.)
        drop(raft_for(&weak, &cluster, "P", Some(mine)).unwrap());
        assert_eq!(started_at(&dir_of), 1, "groups started on the same files");
        let raft = cluster.raft("P", Some(mine)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let m = raft.metrics().borrow_watched().clone();
            assert!(m.running_state.is_ok(), "{:?}", m.running_state);
            if m.current_leader == Some(cluster.me) {
                break;
            }
            assert!(Instant::now() < deadline, "no leader: {m:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(registry);
    }

    /// A read routed to the leader of a shard's group that finds this node
    /// the leader (elected while the read was routed: a node started again
    /// won its group back) is answered here: it went from member to member,
    /// each naming this node, and gave up after the routing timeout with "no
    /// leader". (Here the shard's only member; the cube asked for does not
    /// exist, so the answer is the error this node's own handling gives.)
    #[test]
    fn a_read_routed_to_this_node_as_the_leader_is_answered_here() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("p").to_string_lossy().replace('\\', "/");
        let cfg = crate::config::Config::from_json(&format!(
            r#"{{"Cluster":{{"NodeId":"a","CatalogNode":"a","Secret":"0123456789abcdef","Shards":2,"Replicas":1,
                 "Nodes":[{{"Id":"a","Address":"127.0.0.1:1"}},{{"Id":"b","Address":"127.0.0.1:2"}}]}},
                "Databases":[{{"Name":"P","Storage":{{"DataDirectory":"{data}","SyncMode":"Never"}}}}]}}"#
        ))
        .unwrap();
        let mine = cfg.cluster.as_ref().unwrap().local_shards()[0];
        let registry = Arc::new(crate::server::Registry::open(&cfg).unwrap());
        let cluster = registry.cluster().unwrap().clone();
        let db = registry.get("P").unwrap().clone();
        // (As the peer service does when it starts.)
        *cluster.registry.lock() = Arc::downgrade(&registry);
        start_group(&cluster, &db, Some(mine), true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while cluster.leader_hint("P", Some(mine)) != Some(cluster.me) {
            assert!(Instant::now() < deadline, "no leader");
            std::thread::sleep(Duration::from_millis(10));
        }
        let started = Instant::now();
        let e = cluster
            .read_cells_from("P", mine, "Nowhere", saltydb_core::places::Places::one(&[0]), None)
            .unwrap_err()
            .to_string();
        let leaves = cluster.leaf_cells("P", mine, "Nowhere", vec![0]).unwrap_err().to_string();
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        for e in [e, leaves] {
            assert!(e.contains("Nowhere") && !e.contains("no leader"), "{e}");
        }
        drop(registry);
    }

    /// A transfer of a snapshot whose piece was being written when the
    /// leader gave up waiting and began another is not put back over that
    /// one: the later transfer goes on with its files, the earlier one is
    /// given up and its files removed.
    #[test]
    fn a_transfer_written_while_another_began_does_not_give_that_one_up() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("p").to_string_lossy().replace('\\', "/");
        let cfg = crate::config::Config::from_json(&format!(
            r#"{{"Cluster":{{"NodeId":"a","CatalogNode":"a","Secret":"0123456789abcdef","Shards":2,"Replicas":1,
                 "Nodes":[{{"Id":"a","Address":"127.0.0.1:1"}},{{"Id":"b","Address":"127.0.0.1:2"}}]}},
                "Databases":[{{"Name":"P","Storage":{{"DataDirectory":"{data}","SyncMode":"Never"}}}}]}}"#
        ))
        .unwrap();
        let registry = Arc::new(crate::server::Registry::open(&cfg).unwrap());
        let cluster = registry.cluster().unwrap().clone();
        let groups = tempfile::tempdir().unwrap();
        let log = LogStore::open(groups.path(), saltydb_core::config::SyncMode::Never).unwrap();
        let transfer = |id: u64| {
            let data = log.receive_snapshot().unwrap();
            let files = (data.data_path().unwrap().to_path_buf(), data.parts_dir().unwrap().to_path_buf());
            Transfer { id, next: 4, data: Some(data), files, log: log.clone() }
        };
        let key = ("P".to_string(), Some(0));
        let (earlier, later) = (transfer(1), transfer(2));
        let (earlier_files, later_files) = (earlier.files.clone(), later.files.clone());
        // (The later one began, and wrote its first piece, while a piece of
        // the earlier one was being written.)
        cluster.receiving.lock().insert(key.clone(), later);
        let e = cluster.keep_receiving(key.clone(), earlier).unwrap_err().to_string();
        assert!(e.contains("given up for a later one"), "{e}");
        assert_eq!(cluster.receiving.lock().get(&key).map(|t| t.id), Some(2));
        assert!(later_files.0.exists(), "the later transfer's files are kept");
        assert!(!earlier_files.0.exists() && !earlier_files.1.exists(), "the earlier transfer's files are removed");
        // With none under way, a transfer is put back.
        cluster.receiving.lock().clear();
        assert!(!later_files.0.exists());
        cluster.keep_receiving(key.clone(), transfer(3)).unwrap();
        assert_eq!(cluster.receiving.lock().get(&key).map(|t| t.id), Some(3));
        cluster.receiving.lock().clear();
        drop(registry);
    }

    /// A group whose log holds entries until a snapshot's install is done
    /// (its consensus runtime waits with them, minutes for a large shard)
    /// refuses consensus messages at once: handed to it, each waited there
    /// with a thread parked, as many as its leader tried again. The node
    /// that stops refuses those entries without telling of a group stopped
    /// by an error, and starts no group once it stops.
    #[test]
    fn a_group_waiting_for_an_install_refuses_messages_and_stops_quietly() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("p").to_string_lossy().replace('\\', "/");
        let cfg = crate::config::Config::from_json(&format!(
            r#"{{"Cluster":{{"NodeId":"a","CatalogNode":"a","Secret":"0123456789abcdef","Shards":2,"Replicas":1,
                 "Nodes":[{{"Id":"a","Address":"127.0.0.1:1"}},{{"Id":"b","Address":"127.0.0.1:2"}}]}},
                "Databases":[{{"Name":"P","Storage":{{"DataDirectory":"{data}","SyncMode":"Never"}}}}]}}"#
        ))
        .unwrap();
        let mine = cfg.cluster.as_ref().unwrap().local_shards()[0];
        let registry = Arc::new(crate::server::Registry::open(&cfg).unwrap());
        let cluster = registry.cluster().unwrap().clone();
        let db = registry.get("P").unwrap().clone();
        let weak = Arc::downgrade(&registry);
        start_group(&cluster, &db, Some(mine), true).unwrap();
        let raft = cluster.raft("P", Some(mine)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let applied = loop {
            let m = raft.metrics().borrow_watched().clone();
            if let Some(applied) = m.last_applied.filter(|_| m.current_leader == Some(cluster.me)) {
                break applied;
            }
            assert!(Instant::now() < deadline, "no leader: {m:?}");
            std::thread::sleep(Duration::from_millis(10));
        };
        let message = move || Msg::Append {
            db: "P".into(),
            group: Some(mine),
            req: AppendEntriesRequest {
                vote: openraft::Vote::new_committed(0, 9),
                prev_log_id: None,
                entries: Vec::new(),
                leader_commit: None,
            },
        };
        // (Taken at once while nothing is held.)
        assert!(handle(&weak, &cluster, message()).is_ok());

        // A purge during an install, and a write after it: held.
        let log = cluster.logs.lock().get(&("P".to_string(), Some(mine))).unwrap().clone();
        log.defer_a_purge(applied).unwrap();
        let r = raft.clone();
        cluster.handle.spawn(async move {
            let cmd = crate::raft::Cmd {
                timestamp_us: 1,
                ops: Vec::new(),
                shard: None,
                batch: Vec::new(),
                part: None,
                user: None,
            };
            let _ = r.client_write(cmd).await;
        });
        wait_for(|| log.holds_acks());
        // (Told by the flag kept beside the group, read without a lock.)
        let (_, held) = cluster.group("P", Some(mine)).unwrap();
        assert!(held.load(Ordering::Acquire));
        // Messages for it are refused at once, however many come (handed
        // to it, the first would wait as long as it does).
        let (tx, rx) = std::sync::mpsc::channel();
        let (w, c) = (weak.clone(), cluster.clone());
        std::thread::spawn(move || {
            let mut answers = Vec::new();
            for _ in 0..50 {
                let vote = Msg::Vote {
                    db: "P".into(),
                    group: Some(mine),
                    req: VoteRequest::new(openraft::Vote::new(9, 9), None),
                };
                for m in [message(), vote] {
                    answers.push(handle(&w, &c, m).map(|_| ()).map_err(|e| e.to_string()));
                }
            }
            let _ = tx.send(answers);
        });
        let answers =
            rx.recv_timeout(Duration::from_secs(5)).expect("a message handed to a waiting group waits with it");
        assert_eq!(answers.len(), 100);
        for a in answers {
            assert!(a.as_ref().is_err_and(|e| e.contains("until a snapshot's install is done")), "{a:?}");
        }

        // The node stops (its first steps): the entries held are refused,
        // the group ends with a storage error, and that is not told.
        cluster.stop.store(true, Ordering::Release);
        {
            let _starting = cluster.starting.lock();
            cluster.stop_logs();
        }
        assert!(!held.load(Ordering::Acquire), "a group that refused what it held still refuses messages");
        let name = group_name("P", Some(mine));
        wait_for(|| serve::WATCHED.lock().iter().any(|(n, _)| *n == name));
        assert!(
            serve::WATCHED.lock().iter().all(|(n, told)| *n != name || !told),
            "a group stopped at a stop was told"
        );
        // No group is started once it stops.
        let dir_of = crate::raft::group_dir(&db, Some(1 - mine));
        assert!(start_group(&cluster, &db, Some(1 - mine), false).is_err());
        assert_eq!(started_at(&dir_of), 0, "a group started on a node that stops");
        cluster.stop.store(false, Ordering::Release);
        cluster.stop();
        drop(registry);
    }

    fn wait_for(what: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !what() {
            assert!(Instant::now() < deadline, "not in time");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A peer that has not shown the secret gets no more than a hello's
    /// worth of memory: a larger first frame is refused before it is read.
    #[test]
    fn a_first_frame_is_small() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sender = std::thread::spawn(move || {
            let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
            s.write_all(&((1u32 << 30) - 1).to_le_bytes()).unwrap();
            s
        });
        let (s, _) = listener.accept().unwrap();
        let mut s = Wire::Plain(s);
        let mut len = [0u8; 4];
        s.read_exact(&mut len).unwrap();
        let refused = read_frame_within(&mut s, len, MAX_HELLO);
        assert!(refused.is_err_and(|e| e.to_string().contains("frame too large")));
        drop(sender.join().unwrap());
    }
}
