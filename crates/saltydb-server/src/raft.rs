//! Consensus (sharding stage S3): one openraft group per database for the
//! catalog (every node is a voter) and one per shard (its replicas).
//!
//! * The **Raft log** of a group lives in `<data>/raft/<group>/`: an
//!   append-only file of CRC-framed CBOR entries plus the current vote.
//! * The **state machine** is the database itself. Entry `i` of the catalog
//!   group becomes catalog record `i`, entry `i` of a shard group shard record
//!   `i` (blank and membership entries become empty records), so the
//!   database's own logs and checkpoints double as the applied state and
//!   recovery works exactly as on a single node.
//! * **Snapshots**: a catalog snapshot is an image of the catalog (dimensions,
//!   cube definitions); a shard snapshot holds the shard's cells: a manifest
//!   and other names of the shard's run files, so that building one writes
//!   what a checkpoint would (the runs written since the last, the recent
//!   cells) and not the shard. Snapshots are built once the log has grown by
//!   `SnapshotAfterLogMb` and by the size of the last one (or every
//!   `SnapshotEveryEntries` entries), after which the Raft log up to them is
//!   purged. A replica too far behind receives the leader's snapshot as one
//!   stream (see `snapshot.rs`), installs it and makes it durable with a
//!   database checkpoint.
//! * **Large commands** go as several entries (see [`Part`]): an entry is
//!   replicated within a heartbeat or not at all, so its size is bounded.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use futures_util::{Stream, TryStreamExt};
use openraft::storage::{
    EntryResponder, IOFlushed, LogState, RaftLogReader, RaftLogStorage, RaftSnapshotBuilder, RaftStateMachine,
};
use openraft::type_config::alias::{EntryOf, LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf, VoteOf};
use openraft::{BasicNode, EntryPayload};
use parking_lot::Mutex;
use saltydb_core::config::SyncMode;
use saltydb_core::{Database, Op, ShardWrite};

use crate::snapshot::SnapshotData;
use serde::{Deserialize, Serialize};

/// Payload of a group's log entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cmd {
    pub timestamp_us: u64,
    pub ops: Vec<Op>,
    /// Shard groups: what the write was validated against.
    pub shard: Option<ShardWrite>,
    /// Several writes in one entry (the fields above are then unused): the
    /// cell writes of a shard that were waiting to be proposed when the
    /// one before them was on its way. A group takes one entry per sync
    /// of its log, so this is what lets it take more than one write per
    /// sync. Each is applied or rejected by itself (see `CmdReply::batch`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub batch: Vec<Cmd>,
    /// A piece of a command too large for one entry (the fields above
    /// are then unused, but for the time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<Part>,
    /// Who made the change: the log record of every replica names them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

/// A piece of a command too large for one entry. The consensus library
/// gives a follower one heartbeat's time (100 ms) to take an entry and
/// answer, and tries again from the start when it has not: an entry that
/// takes longer to send, decode and log is never replicated, and while a
/// node logs one it neither sends nor hears heartbeats. A transaction of
/// 900,000 cells did not commit at all. So a command of more than
/// [`PART_BYTES`] is written out (as an entry would hold it) and cut into
/// pieces, each proposed as an entry of its own. A replica keeps the
/// pieces as they are applied (files of the group's directory, see
/// [`Staged`]; in the database each is an empty record, so that records
/// keep the entries' positions) and applies the command when the last one
/// comes: as one transaction, at the last piece's position.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Part {
    /// The command's id, and when it was proposed (µs).
    pub id: u64,
    pub started_us: u64,
    /// This piece's number, and how many there are.
    pub seq: u32,
    pub of: u32,
    pub bytes: Bytes,
}

/// Bytes, written as a byte string (a sequence of numbers otherwise).
#[derive(Clone, Default)]
pub struct Bytes(pub Vec<u8>);

impl std::fmt::Debug for Bytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} bytes", self.0.len())
    }
}

impl Serialize for Bytes {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&self.0)
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Bytes, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Bytes;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("bytes")
            }
            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Bytes, E> {
                Ok(Bytes(v.to_vec()))
            }
            fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Bytes, E> {
                Ok(Bytes(v))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Bytes, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1 << 20));
                while let Some(b) = seq.next_element::<u8>()? {
                    out.push(b);
                }
                Ok(Bytes(out))
            }
        }
        d.deserialize_byte_buf(V)
    }
}

/// Most bytes of a command one entry holds.
pub const PART_BYTES: usize = 512 << 10;
/// Commands of fewer operations and cells than this are not measured.
const PART_WEIGHT: usize = 2_000;
/// How long after its first piece a command's last one may come (by the
/// times the entries carry).
const PART_TTL_US: u64 = 3_600_000_000;

impl Cmd {
    /// Operations and cells: what the command's size goes by.
    fn weight(&self) -> usize {
        fn written(op: &Op) -> usize {
            let meant = |m: &[Vec<saltydb_core::ops::AddressedElement>]| m.iter().map(Vec::len).sum::<usize>();
            match op {
                // (A transaction's write sent with what its ids meant: its
                // cells and those.)
                Op::Addressed { meant: m, op } => written(op) + meant(m),
                Op::SandboxWrite { cells, .. } => cells.len(),
                Op::SetHolds { change, .. } => change.cells.len(),
                Op::PrepareTx { writes, .. } => writes.iter().map(|w| w.cells.len() + meant(&w.meant)).sum(),
                op => op.cell_writes().map_or(0, |(_, cells)| cells.len()),
            }
        }
        let cells = |ops: &[Op]| ops.iter().map(|op| 1 + written(op)).sum::<usize>();
        cells(&self.ops) + self.batch.iter().map(Cmd::weight).sum::<usize>()
    }

    /// The command as pieces of at most `max` bytes each, when it is
    /// larger than that (`Err`: it goes as one entry, and is given back).
    ///
    /// The pieces are written out as they are taken, not all at once: the
    /// command is written out once to count its bytes (how many pieces
    /// there are, which every piece says), then again on a thread of its
    /// own a piece at a time, at most two ahead of the one taken. A command
    /// of a million cells was held as its whole encoding besides itself
    /// while its pieces were proposed one by one.
    // (The command given back as it is, not boxed: it is moved on at once.)
    #[allow(clippy::result_large_err)]
    pub fn into_pieces(self, max: usize) -> std::result::Result<Pieces, Cmd> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let max = max.max(1);
        if self.part.is_some() || self.weight() < PART_WEIGHT.min(max) {
            return Err(self);
        }
        let mut counted = Counted(0);
        if ciborium::into_writer(&self, &mut counted).is_err() {
            return Err(self);
        }
        let of = counted.0.div_ceil(max);
        let Ok(of) = u32::try_from(of) else { return Err(self) };
        if of <= 1 {
            return Err(self);
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
        let id = now.rotate_left(20)
            ^ u64::from(std::process::id())
            ^ NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let at = self.timestamp_us;
        // Written straight into the pieces, each sent once it is full (the
        // command is not held a second time as one run of bytes).
        struct Cut {
            piece: Vec<u8>,
            max: usize,
            seq: u32,
            of: u32,
            id: u64,
            at: u64,
            tx: tokio::sync::mpsc::Sender<Cmd>,
        }
        impl Cut {
            fn send(&mut self) -> std::io::Result<()> {
                let bytes = std::mem::replace(&mut self.piece, Vec::with_capacity(self.max.min(1 << 20)));
                let cmd = Cmd {
                    timestamp_us: self.at,
                    ops: Vec::new(),
                    shard: None,
                    batch: Vec::new(),
                    part: Some(Part {
                        id: self.id,
                        started_us: self.at,
                        seq: self.seq,
                        of: self.of,
                        bytes: Bytes(bytes),
                    }),
                    user: None,
                };
                self.seq += 1;
                // (Nobody takes them any more: the command was given up.)
                self.tx.blocking_send(cmd).map_err(|_| std::io::Error::other("the pieces are no longer taken"))
            }
        }
        impl Write for Cut {
            fn write(&mut self, mut buf: &[u8]) -> std::io::Result<usize> {
                let n = buf.len();
                while !buf.is_empty() {
                    let take = buf.len().min(self.max - self.piece.len());
                    self.piece.extend_from_slice(&buf[..take]);
                    buf = &buf[take..];
                    if self.piece.len() == self.max {
                        self.send()?;
                    }
                }
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut cut = Cut { piece: Vec::with_capacity(max.min(1 << 20)), max, seq: 0, of, id, at, tx };
        let cmd = self;
        std::thread::Builder::new()
            .name("saltydb-pieces".into())
            .spawn(move || {
                if ciborium::into_writer(&cmd, &mut cut).is_ok() && !cut.piece.is_empty() {
                    let _ = cut.send();
                }
                // (Written out twice, the same both times: as many pieces as
                // counted. Fewer, and the command is not applied: see
                // `Pieces`.)
                debug_assert!(cut.seq == cut.of || cut.tx.is_closed(), "{} pieces of {}", cut.seq, cut.of);
            })
            .expect("a thread to write out a command's pieces");
        Ok(Pieces { of, rx })
    }

    /// [`Self::into_pieces`], all of them at once.
    #[cfg(test)]
    pub fn pieces(&self, max: usize) -> Option<Vec<Cmd>> {
        self.clone().into_pieces(max).ok().map(Iterator::collect)
    }
}

/// Counts bytes written (what a message or a command is written out to
/// once, for its length).
pub(crate) struct Counted(pub(crate) usize);

impl Write for Counted {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The pieces of a command (see [`Cmd::into_pieces`]), written out as
/// they are taken. Dropped before the last, the rest are not written. They
/// end early only if the command could not be written out: whoever takes
/// them must then not take the command for applied (it is not: its last
/// piece never comes).
pub struct Pieces {
    of: u32,
    rx: tokio::sync::mpsc::Receiver<Cmd>,
}

impl Pieces {
    /// How many pieces there are.
    pub fn of(&self) -> usize {
        self.of as usize
    }

    /// The next piece (from async code).
    pub async fn next_piece(&mut self) -> Option<Cmd> {
        self.rx.recv().await
    }
}

/// The pieces in turn (from code that is not async: it waits for each).
impl Iterator for Pieces {
    type Item = Cmd;
    fn next(&mut self) -> Option<Cmd> {
        self.rx.blocking_recv()
    }
}

/// The pieces of large commands a group has applied so far (see
/// [`Part`]): a directory per command under `<group>/staged`, a file per
/// piece. A command whose last piece has not come within [`PART_TTL_US`]
/// is dropped when an entry of a later time is applied: on every replica
/// at the same entry, so the last piece, should it come after all, finds
/// its command gone on all of them or on none.
///
/// A snapshot holds no pieces: none is built while a command is still
/// coming (the builder waits), and pieces are applied one at a time with
/// the builder, so a snapshot's position never lies between a command's
/// pieces. A node that installs a snapshot therefore has every piece of
/// every command that ends after it in its log.
pub struct Staged {
    dir: PathBuf,
    /// `(started_us, id)` of the commands still coming (`None`: not read
    /// from the directory yet).
    open: Mutex<Option<Vec<(u64, u64)>>>,
    /// Whether any may be (so that entries need not ask under the lock).
    any: std::sync::atomic::AtomicBool,
}

impl Staged {
    fn new(dir: PathBuf) -> Staged {
        Staged { dir, open: Mutex::new(None), any: std::sync::atomic::AtomicBool::new(true) }
    }

    fn path(&self, done: bool, started_us: u64, id: u64) -> PathBuf {
        self.dir.join(format!("{}-{started_us:016x}-{id:016x}", if done { "done" } else { "open" }))
    }

    /// The commands still coming, read from the directory the first time.
    fn open<'a>(&self, held: &'a mut Option<Vec<(u64, u64)>>) -> &'a mut Vec<(u64, u64)> {
        held.get_or_insert_with(|| {
            let mut out = Vec::new();
            for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                let Some(rest) = name.strip_prefix("open-") else { continue };
                if let Some((Ok(started), Ok(id))) =
                    rest.split_once('-').map(|(a, b)| (u64::from_str_radix(a, 16), u64::from_str_radix(b, 16)))
                {
                    out.push((started, id));
                }
            }
            out.sort_unstable();
            out
        })
    }

    fn note(&self, open: &[(u64, u64)]) {
        self.any.store(!open.is_empty(), std::sync::atomic::Ordering::Relaxed);
    }

    /// Drops the commands whose first piece is older than an entry of
    /// time `now_us` allows.
    fn expire(&self, now_us: u64) {
        if !self.any.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let mut held = self.open.lock();
        let open = self.open(&mut held);
        open.retain(|(started, id)| {
            let keep = started.saturating_add(PART_TTL_US) >= now_us;
            if !keep {
                let _ = std::fs::remove_dir_all(self.path(false, *started, *id));
            }
            keep
        });
        self.note(open);
    }

    /// Removes the pieces of commands applied a while ago (they are kept
    /// that long for a node that stops before its database has the
    /// command on disk, and is given the last piece again).
    fn clean(&self) {
        let old = std::time::Duration::from_secs(600);
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let done = e.file_name().to_string_lossy().starts_with("done-");
            if done && e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > old)) {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }

    /// Forgets everything: the group's state was replaced by a snapshot.
    fn wipe(&self) {
        let mut held = self.open.lock();
        let _ = std::fs::remove_dir_all(&self.dir);
        *held = Some(Vec::new());
        self.note(&[]);
    }

    /// Runs `f` if no command is still coming, with pieces kept from being
    /// applied meanwhile (`None` otherwise).
    fn if_none_open<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        let mut held = self.open.lock();
        if !self.open(&mut held).is_empty() {
            return None;
        }
        self.clean();
        Some(f())
    }

    /// Applies the entry at `index` that holds a piece.
    fn apply(&self, db: &Database, group: Group, index: u64, now_us: u64, part: &Part) -> std::io::Result<CmdReply> {
        self.expire(now_us);
        let mut held = self.open.lock();
        let key = (part.started_us, part.id);
        let (open_dir, done_dir) = (self.path(false, key.0, key.1), self.path(true, key.0, key.1));
        let piece = |dir: &Path, seq: u32| dir.join(format!("{seq:08x}"));
        let refuse = |why: &str| -> std::io::Result<CmdReply> {
            let mut reply = StateMachine::apply_one(db, group, index, None)?;
            reply.error = Some((&saltydb_core::Error::invalid(why.to_string())).into());
            Ok(reply)
        };
        if part.of == 0 || part.seq >= part.of {
            return refuse("a piece of a command out of its range");
        }
        if part.seq + 1 < part.of {
            // (A piece given again after its command was applied goes
            // where the others are.)
            let dir = if done_dir.exists() { &done_dir } else { &open_dir };
            if !dir.exists() {
                // (The new directories' entries synced too: a piece that a
                // crash loses is one the other replicas still have.)
                let made_staged = !self.dir.exists();
                std::fs::create_dir_all(dir)?;
                if made_staged {
                    if let Some(group) = self.dir.parent() {
                        sync_dir(group)?;
                    }
                }
                sync_dir(&self.dir)?;
            }
            let mut f = File::create(piece(dir, part.seq))?;
            f.write_all(&part.bytes.0)?;
            f.sync_all()?;
            sync_dir(dir)?;
            if !done_dir.exists() {
                let open = self.open(&mut held);
                if !open.contains(&key) {
                    open.push(key);
                }
                self.note(open);
            }
            return StateMachine::apply_one(db, group, index, None);
        }
        // The last piece: the command, as its entry would have held it.
        let mut dir = if open_dir.exists() { &open_dir } else { &done_dir };
        // (A command still coming has had every piece before its last
        // applied: its last is proposed only once they all were. One of them
        // missing here is this node's storage, not the command: refused
        // here, the command would be applied on the other replicas only.)
        let still_coming = dir == &open_dir && self.open(&mut held).contains(&key);
        // (Looked for one by one, no room made by the count the entry
        // gives: a count that is not the command's own finds a piece
        // missing.)
        if let Some(seq) = (0..part.of - 1).find(|seq| !piece(dir, *seq).is_file()) {
            if still_coming {
                let lost = format!("piece {seq} of a large command is missing from {}", dir.display());
                return Err(std::io::Error::new(std::io::ErrorKind::NotFound, lost));
            }
            return refuse("the transaction was given up: the pieces before its last did not all arrive in time");
        }
        // Marked as done before the command is applied, not after: a node
        // that stopped between the two had the command in its database and
        // its pieces still as a command coming, and built no snapshot until
        // an entry an hour later dropped them (an idle group: never). Stopped
        // after this, it is given the last piece again and finds the others
        // here. (The pieces' files not open yet: a folder with open files is
        // not renamed on Windows.)
        if dir == &open_dir {
            let _ = std::fs::remove_dir_all(&done_dir);
            if std::fs::rename(&open_dir, &done_dir).is_ok() {
                sync_dir(&self.dir)?;
                dir = &done_dir;
            }
        }
        // (Read from the files one after another: the command is not
        // held as its bytes beside itself.)
        let files = (0..part.of - 1).map(|seq| File::open(piece(dir, seq))).collect::<std::io::Result<Vec<_>>>()?;
        struct InTurn<'a>(std::vec::IntoIter<File>, Option<File>, &'a [u8]);
        impl Read for InTurn<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                loop {
                    if self.1.is_none() {
                        self.1 = self.0.next();
                    }
                    let Some(f) = self.1.as_mut() else { return self.2.read(buf) };
                    match f.read(buf)? {
                        0 if !buf.is_empty() => self.1 = None,
                        n => return Ok(n),
                    }
                }
            }
        }
        let pieces = BufReader::with_capacity(1 << 16, InTurn(files.into_iter(), None, &part.bytes.0));
        let cmd = ciborium::from_reader::<Cmd, _>(pieces);
        let reply = match &cmd {
            Ok(cmd) => StateMachine::apply_one(db, group, index, Some(cmd))?,
            Err(_) => refuse("the pieces of a command do not make it up")?,
        };
        #[cfg(test)]
        if staged_tests::STOPS_AFTER_APPLYING.with(|s| s.get()) {
            return Err(io("stopped"));
        }
        // (Not renamed above, held by another program a moment: once more.)
        if open_dir.exists() {
            let _ = std::fs::remove_dir_all(&done_dir);
            let _ = std::fs::rename(&open_dir, &done_dir);
            let _ = sync_dir(&self.dir);
        }
        let open = self.open(&mut held);
        open.retain(|k| *k != key);
        self.note(open);
        Ok(reply)
    }
}

/// Outcome of applying an entry: the record's LSN, or why the transaction
/// was rejected (identically on every replica).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CmdReply {
    pub lsn: u64,
    pub error: Option<crate::cluster::WireError>,
    /// For an entry of several writes: the outcome of each, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub batch: Vec<CmdReply>,
}

// (What the consensus library prints of a command in its own logging.)
impl std::fmt::Display for Cmd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.part {
            Some(p) => write!(f, "piece {} of {} of command {:x}", p.seq + 1, p.of, p.id),
            None if !self.batch.is_empty() => write!(f, "{} writes", self.batch.len()),
            None => write!(f, "{} operations", self.ops.len()),
        }
    }
}

openraft::declare_raft_types!(
    pub TypeConfig:
        D = Cmd,
        R = CmdReply,
        NodeId = u64,
        Node = BasicNode,
);

pub type NodeId = u64;
pub type Raft = openraft::Raft<TypeConfig, StateMachine>;
pub type LogId = LogIdOf<TypeConfig>;
pub type Vote = VoteOf<TypeConfig>;
pub type Entry = EntryOf<TypeConfig>;
pub type StoredMembership = StoredMembershipOf<TypeConfig>;
pub type SnapshotMeta = SnapshotMetaOf<TypeConfig>;
pub type Snapshot = SnapshotOf<TypeConfig, SnapshotData>;

/// A log id (tests).
#[cfg(test)]
pub(crate) fn leader(term: u64, node: NodeId) -> openraft::type_config::alias::CommittedLeaderIdOf<TypeConfig> {
    openraft::type_config::alias::CommittedLeaderIdOf::<TypeConfig> { term, node_id: node }
}

/// Group id: `None` = catalog, `Some(s)` = shard `s`.
pub type Group = Option<u32>;

pub fn group_dir(db: &Database, group: Group) -> PathBuf {
    let root = db.config().storage.data_directory.join("raft");
    match group {
        None => root.join("catalog"),
        Some(s) => root.join(format!("shard-{s}")),
    }
}

// ---------------------------------------------------------------------------
// Log storage
// ---------------------------------------------------------------------------

const LOG_FILE: &str = "raft.log";
/// What a file of the log's folder keeps (the vote, the purged index):
/// `None` where there is no such file, and only there. A file that is
/// there and cannot be read stops the node from starting: read as nothing
/// kept, a vote given would be given again in the same term, to another
/// candidate (two leaders of one term), and a purged index forgotten.
fn read_kept<T: serde::de::DeserializeOwned>(path: &Path) -> std::io::Result<Option<T>> {
    match std::fs::read(path) {
        Ok(b) => ciborium::from_reader(&b[..]).map(Some).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "{}: the file cannot be read ({e}). It is left as it is; remove this node's data folder to have it join again from a snapshot, or restore it from a backup",
                    path.display()
                ),
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(std::io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    }
}

/// The version of what a group's folder keeps (the log's entries, the
/// vote, the snapshot's metadata as the consensus library writes them),
/// in the file `format`. A folder of another version is refused, not
/// read (see `check_format`).
const FORMAT_FILE: &str = "format";
const FORMAT: u32 = 2;

/// Refuses a group's folder written in another format, and marks a new
/// one with this version's. A folder with consensus state and no mark is
/// of the version before the mark.
fn check_format(dir: &Path) -> std::io::Result<()> {
    let mark = dir.join(FORMAT_FILE);
    let found = match std::fs::read_to_string(&mark) {
        Ok(text) => Some(text.trim().parse::<u32>().unwrap_or(0)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(std::io::Error::new(e.kind(), format!("{}: {e}", mark.display()))),
    };
    if found == Some(FORMAT) {
        return Ok(());
    }
    let holds_state = [LOG_FILE, VOTE_FILE, PURGED_FILE, MEMBERSHIP_FILE, SNAPSHOT_META]
        .iter()
        .any(|name| std::fs::metadata(dir.join(name)).is_ok_and(|m| m.len() > 0));
    if found.is_some() || holds_state {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{}: the consensus state is of format {} and this version reads format {FORMAT}. It is left as it is and not read: make the data directories of the cluster's nodes again with this version (port the model in again)",
                dir.display(),
                found.unwrap_or(1)
            ),
        ));
    }
    write_atomic(dir, FORMAT_FILE, format!("{FORMAT}\n").as_bytes(), true)
}

const VOTE_FILE: &str = "vote";
const MEMBERSHIP_FILE: &str = "membership";
const PURGED_FILE: &str = "purged";
const SNAPSHOT_META: &str = "snapshot.meta";
/// Snapshot images are files named after their snapshot (an image may
/// still be sending while a newer one is written).
const SNAPSHOT_PREFIX: &str = "snapshot-";
/// An image being received from the leader (each transfer into a file of
/// its own: one that is retried, or another begun while the first is being
/// installed, never writes into the other's file).
const SNAPSHOT_RECEIVING: &str = "snapshot.receiving-";
/// An image being built.
const SNAPSHOT_BUILDING: &str = "snapshot.building";
/// The log id of the snapshot being installed, kept from before the
/// database takes it until it is the current one (see `installed_at`).
const SNAPSHOT_INSTALLING: &str = "snapshot.installing";
/// The directories of the parts of shard snapshots (each under a name of
/// its own: a directory is never renamed, its files may be open).
const PARTS_PREFIX: &str = "parts-";

/// A name no other snapshot of this node has.
fn new_name() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{now:x}-{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// A new directory name for a snapshot's parts.
fn new_parts(dir: &Path) -> PathBuf {
    dir.join(format!("{PARTS_PREFIX}{}", new_name()))
}

struct LogInner {
    path: PathBuf,
    dir: PathBuf,
    file: File,
    /// (index, offset, frame length) of every entry, in index order.
    offsets: Vec<(u64, u64, u64)>,
    end: u64,
    last_log_id: Option<LogId>,
    last_purged: Option<LogId>,
    vote: Option<Vote>,
    committed: Option<LogId>,
    sync: bool,
    /// The most recent entries, contiguous by index, each with its size in
    /// the file: applying and replicating read them from memory instead of
    /// reopening the file.
    tail: std::collections::VecDeque<(Entry, u64)>,
    /// The sizes of the entries in `tail`, added up.
    tail_bytes: u64,
}

/// Entries kept in memory at the end of the log.
const TAIL_ENTRIES: usize = 4096;
/// Bytes of entries (as written to the file) kept in memory at the end of
/// the log; the newest entry is kept whatever its size. Entries of cells
/// take several times their file size in memory, and a cube move or a
/// load writes pages of 100,000 cells: by count alone the tail of every
/// group could hold gigabytes.
const TAIL_BYTES: u64 = 32 << 20;

#[derive(Clone)]
pub struct LogStore {
    inner: Arc<Mutex<LogInner>>,
    /// The pieces of large commands applied so far.
    staged: Arc<Staged>,
    /// Held while the group's current snapshot is replaced: one that is
    /// installed and one that is built here are made current one after the
    /// other, the older never over the newer (see `save_built_snapshot`).
    saving: Arc<Mutex<()>>,
    /// What the log may purge for good (see [`Purging`]).
    purging: Arc<Mutex<Purging>>,
    /// `Purging::holding`, read without its lock.
    holding: Arc<AtomicBool>,
}

/// A purge is made durable only up to what the state machine has made
/// durable: the consensus library purges the log up to a snapshot it is
/// installing as soon as it hands the snapshot over, while the install is
/// still under way. Recorded at once, a node stopped before the install's
/// checkpoint started with its log purged past what its database held,
/// and its group stopped for good (`purged > applied`). Such a purge is
/// taken in memory and recorded once the install is done.
///
/// Entries appended while such a purge waits follow a gap in the log file,
/// and a node stopped before the purge is recorded cuts them at its start
/// (`close_a_gap`): its database may not hold the snapshot before them.
/// So they are not acknowledged until the purge is recorded (a leader
/// elected during the install appends after the snapshot, and entries a
/// node acknowledged make up a commit's quorum: cut at a start, a write
/// told as committed could be lost at a failure more).
#[derive(Default)]
struct Purging {
    /// A snapshot is being installed.
    installing: bool,
    /// How far the state machine has applied (last told).
    applied: u64,
    /// A purge taken in memory only.
    deferred: Option<LogId>,
    /// The acknowledgements of entries appended after `deferred`, in order,
    /// told once it is recorded.
    held: Vec<Ack>,
    /// The group stops: nothing more is held (the consensus runtime waits
    /// for each append to be told, and its shutdown with it).
    stopped: bool,
    /// Whether `held` has any (changed with it, under the same lock): read
    /// without a lock on every consensus message (see `LogStore::held_flag`).
    holding: Arc<AtomicBool>,
}

/// Tells the consensus library that entries appended are kept.
type Ack = Box<dyn FnOnce(std::io::Result<()>) + Send>;

impl Purging {
    /// The purge that waited is recorded: the entries after it are told.
    fn settled(&mut self) {
        self.deferred = None;
        self.holding.store(false, Ordering::Release);
        for ack in self.held.drain(..) {
            ack(Ok(()));
        }
    }

    /// The entries held are told they are not kept (the purge before them
    /// will not be recorded on this run).
    fn refuse_held(&mut self, why: &str) {
        self.holding.store(false, Ordering::Release);
        for ack in self.held.drain(..) {
            ack(Err(std::io::Error::other(why.to_string())));
        }
    }
}

fn io<E: std::fmt::Display>(e: E) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

/// Truncates a file (through a write handle: an append-only handle may not
/// change the length on every platform).
fn set_len(path: &Path, len: u64) -> std::io::Result<()> {
    OpenOptions::new().write(true).open(path)?.set_len(len)
}

// (The failure of a vote to be saved ends its consensus group on this node:
// renames are tried again while another program holds the file.)
use saltydb_core::wal::rename_over;

fn write_atomic(dir: &Path, name: &str, bytes: &[u8], sync: bool) -> std::io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    let mut f = File::create(&tmp)?;
    f.write_all(bytes)?;
    if sync {
        f.sync_all()?;
    }
    rename_over(&tmp, &dir.join(name))?;
    // The rename is the directory's change: kept only once the directory is
    // synced too (a vote that is lost in a crash breaks Raft's promises).
    if sync {
        sync_dir(dir)?;
    }
    Ok(())
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

// (Windows makes a rename durable with the file; a directory cannot be synced.)
#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

impl LogStore {
    pub fn open(dir: &Path, sync_mode: SyncMode) -> std::io::Result<LogStore> {
        std::fs::create_dir_all(dir)?;
        check_format(dir)?;
        // (Transfers of a snapshot that a stop cut short.)
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                if e.file_name().to_string_lossy().starts_with(SNAPSHOT_RECEIVING) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let path = dir.join(LOG_FILE);
        let file = OpenOptions::new().create(true).read(true).append(true).open(&path)?;
        let len = file.metadata()?.len();
        // Index the log, truncating a torn tail.
        let mut offsets = Vec::new();
        let mut last_log_id = None;
        let mut reader = BufReader::new(File::open(&path)?);
        let mut pos = 0u64;
        while pos + 8 <= len {
            let mut hdr = [0u8; 8];
            if reader.read_exact(&mut hdr).is_err() {
                break;
            }
            let n = u32::from_le_bytes(hdr[..4].try_into().unwrap()) as u64;
            let crc = u32::from_le_bytes(hdr[4..].try_into().unwrap());
            if pos + 8 + n > len {
                break;
            }
            let mut buf = vec![0u8; n as usize];
            if reader.read_exact(&mut buf).is_err() || crc32fast::hash(&buf) != crc {
                break;
            }
            // A frame of zeros (a length and a checksum of zero, as a file
            // grown and not yet written leaves it) is no entry: damage, cut
            // away at the tail or refused in the middle as a bad checksum is.
            if n == 0 {
                break;
            }
            let entry: Entry = ciborium::from_reader(&buf[..]).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "{}: the entry at offset {pos} cannot be read ({e}). It is left as it is; remove this node's data folder to have it join again from a snapshot, or restore it from a backup",
                        path.display()
                    ),
                )
            })?;
            offsets.push((entry.log_id.index, pos, 8 + n));
            last_log_id = Some(entry.log_id);
            pos += 8 + n;
        }
        if pos < len {
            // Whole entries after the bad one: damage in the middle, not a
            // write cut short. Cut there, entries this node acknowledged
            // were dropped without a word (robustness X6): the log is
            // refused as it is.
            let whole = |payload: &[u8]| ciborium::from_reader::<Entry, _>(payload).is_ok();
            if let Some(later) = saltydb_core::wal::frame_after(&path, pos, whole)? {
                return Err(std::io::Error::other(format!(
                    "{}: a damaged entry at offset {pos}, and whole entries after it (from offset {later}): the consensus log is damaged in its middle. It is left as it is; remove this node's data folder to have it join again from a snapshot, or restore it from a backup",
                    path.display()
                )));
            }
            tracing::warn!(path = %path.display(), offset = pos, "truncating damaged raft log tail");
            set_len(&path, pos)?;
        }
        let vote = read_kept(&dir.join(VOTE_FILE))?;
        let last_purged: Option<LogId> = read_kept(&dir.join(PURGED_FILE))?;
        if last_log_id.is_none() {
            last_log_id = last_purged;
        }
        let holding = Arc::new(AtomicBool::new(false));
        Ok(LogStore {
            purging: Arc::new(Mutex::new(Purging { holding: holding.clone(), ..Purging::default() })),
            holding,
            saving: Arc::new(Mutex::new(())),
            staged: Arc::new(Staged::new(dir.join("staged"))),
            inner: Arc::new(Mutex::new(LogInner {
                path,
                dir: dir.to_path_buf(),
                file,
                offsets,
                end: pos,
                last_log_id,
                last_purged,
                vote,
                committed: None,
                sync: sync_mode != SyncMode::Never,
                tail: std::collections::VecDeque::new(),
                tail_bytes: 0,
            })),
        })
    }

    fn read_range(&self, start: u64, end_excl: u64) -> std::io::Result<Vec<Entry>> {
        let inner = self.inner.lock();
        if inner.tail.front().is_some_and(|f| f.0.log_id.index <= start) {
            let base = inner.tail[0].0.log_id.index;
            let from = (start - base) as usize;
            let to = (end_excl.saturating_sub(base)).min(inner.tail.len() as u64) as usize;
            return Ok(inner.tail.range(from.min(to)..to).map(|(e, _)| e.clone()).collect());
        }
        let first = inner.offsets.partition_point(|(i, _, _)| *i < start);
        let mut out = Vec::new();
        if first >= inner.offsets.len() {
            return Ok(out);
        }
        let mut f = File::open(&inner.path)?;
        f.seek(SeekFrom::Start(inner.offsets[first].1))?;
        let mut r = BufReader::new(f);
        for &(idx, _, n) in &inner.offsets[first..] {
            if idx >= end_excl {
                break;
            }
            let mut buf = vec![0u8; n as usize];
            r.read_exact(&mut buf)?;
            out.push(ciborium::from_reader(&buf[8..]).map_err(io)?);
        }
        Ok(out)
    }

    /// Log id of entry `index`, if present (or the last purged one).
    pub fn log_id_at(&self, index: u64) -> Option<LogId> {
        if let Some(p) = self.inner.lock().last_purged.filter(|p| p.index == index) {
            return Some(p);
        }
        self.read_range(index, index + 1).ok()?.into_iter().next().map(|e| e.log_id)
    }

    pub fn is_empty(&self) -> bool {
        let inner = self.inner.lock();
        inner.offsets.is_empty() && inner.vote.is_none() && inner.last_purged.is_none()
    }

    fn dir(&self) -> PathBuf {
        self.inner.lock().dir.clone()
    }

    /// Removes entries up to `log_id` by rewriting the log file.
    fn purge_upto(&self, log_id: LogId) -> std::io::Result<()> {
        let mut inner = self.inner.lock();
        let cut = inner.offsets.partition_point(|(i, _, _)| *i <= log_id.index);
        let mut buf = vec![0u8; 8];
        ciborium::into_writer(&log_id, &mut buf).map_err(io)?;
        write_atomic(&inner.dir.clone(), PURGED_FILE, &buf[8..], true)?;
        if cut > 0 {
            let start = inner.offsets.get(cut).map_or(inner.end, |o| o.1);
            inner.file.flush()?;
            let mut tail = Vec::new();
            let mut f = File::open(&inner.path)?;
            f.seek(SeekFrom::Start(start))?;
            f.read_to_end(&mut tail)?;
            let dir = inner.dir.clone();
            write_atomic(&dir, LOG_FILE, &tail, true)?;
            inner.file = OpenOptions::new().read(true).append(true).open(&inner.path)?;
            let rest: Vec<(u64, u64, u64)> = inner.offsets[cut..].iter().map(|(i, o, n)| (*i, o - start, *n)).collect();
            inner.offsets = rest;
            inner.end -= start;
        }
        while inner.tail.front().is_some_and(|e| e.0.log_id.index <= log_id.index) {
            if let Some((_, n)) = inner.tail.pop_front() {
                inner.tail_bytes -= n;
            }
        }
        inner.last_purged = Some(log_id);
        if inner.last_log_id.is_none_or(|l| l.index < log_id.index) {
            inner.last_log_id = Some(log_id);
        }
        Ok(())
    }

    /// A purge as the consensus library sees it, recorded for good only
    /// up to what the state machine has made durable (see [`Purging`]).
    fn purge_as_far_as_safe(&self, log_id: LogId) -> std::io::Result<()> {
        let mut purging = self.purging.lock();
        if !purging.installing && log_id.index <= purging.applied {
            self.purge_upto(log_id)?;
            if purging.deferred.is_some_and(|d| d.index <= log_id.index) {
                purging.settled();
            }
            return Ok(());
        }
        if purging.deferred.is_none_or(|d| d.index < log_id.index) {
            purging.deferred = Some(log_id);
        }
        // In memory: the log reads as purged; its file and the `purged`
        // file stay as they are, and entries after the purge are appended
        // after those there (a gap that is closed when the purge is
        // recorded, or at the next start: `close_a_gap`), and acknowledged
        // only once it is recorded (`tell_when_kept`).
        let mut inner = self.inner.lock();
        while inner.tail.front().is_some_and(|e| e.0.log_id.index <= log_id.index) {
            if let Some((_, n)) = inner.tail.pop_front() {
                inner.tail_bytes -= n;
            }
        }
        inner.last_purged = Some(log_id);
        if inner.last_log_id.is_none_or(|l| l.index < log_id.index) {
            inner.last_log_id = Some(log_id);
        }
        tracing::debug!(dir = %inner.dir.display(), index = log_id.index, "a purge waits for the state machine");
        Ok(())
    }

    /// The state machine has applied (durably) up to `applied`: a purge
    /// that waited for it is recorded.
    fn applied(&self, applied: u64) -> std::io::Result<()> {
        let mut purging = self.purging.lock();
        purging.applied = applied;
        if purging.installing {
            return Ok(());
        }
        match purging.deferred {
            Some(d) if d.index <= applied => {
                self.purge_upto(d)?;
                purging.settled();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Entries were appended: `ack` is told at once, or, where they follow
    /// a purge that is not recorded yet, once it is (see [`Purging`]).
    fn tell_when_kept(&self, ack: Ack) {
        let mut purging = self.purging.lock();
        if purging.deferred.is_none() {
            drop(purging);
            ack(Ok(()));
        } else if purging.stopped {
            drop(purging);
            ack(Err(std::io::Error::other("the group stops while a snapshot's install is under way")));
        } else {
            purging.held.push(ack);
            purging.holding.store(true, Ordering::Release);
        }
    }

    /// Entries appended wait to be acknowledged: the group's consensus
    /// runtime waits with them (the library takes nothing else until an
    /// append is told), until the purge before them is recorded, minutes
    /// for a large snapshot's install. Consensus messages for the group are
    /// refused meanwhile, not queued behind it (see `serve::handle`).
    pub fn holds_acks(&self) -> bool {
        self.holding.load(Ordering::Acquire)
    }

    /// Whether entries appended wait to be acknowledged (see `holds_acks`),
    /// as a flag read without a lock: a consensus message (every heartbeat
    /// and replicated write) looks at it before it is handed to the group.
    pub fn held_flag(&self) -> Arc<AtomicBool> {
        self.holding.clone()
    }

    /// Tests: a purge taken during a snapshot's install (the install not
    /// done), so the entries appended after it are held.
    #[cfg(test)]
    pub(crate) fn defer_a_purge(&self, log_id: LogId) -> std::io::Result<()> {
        self.purging.lock().installing = true;
        self.purge_as_far_as_safe(log_id)
    }

    /// The group stops: entries waiting for a snapshot's install to be
    /// acknowledged are told they are not (they may be cut at the start).
    pub fn stop(&self) {
        let mut purging = self.purging.lock();
        purging.stopped = true;
        purging.refuse_held("the group stops while a snapshot's install is under way");
    }

    /// At the start: a log file with a gap in its entries (a purge taken
    /// in memory during a snapshot's install, and entries appended after
    /// it, when the node stopped). Where the install was done (the current
    /// snapshot covers the gap) the purge is recorded; where it was not,
    /// the database may hold only what is before the gap and the entries
    /// after it are cut (the snapshot and they are sent again). None of
    /// them was acknowledged: entries after a purge not recorded are
    /// acknowledged only once it is (see [`Purging`]).
    fn close_a_gap(&self) -> std::io::Result<()> {
        let (gap, dir) = {
            let inner = self.inner.lock();
            let gap = inner.offsets.windows(2).find(|w| w[1].0 != w[0].0 + 1).map(|w| (w[0].0, w[1].0, w[1].1));
            (gap, inner.dir.clone())
        };
        let Some((before, after, offset)) = gap else { return Ok(()) };
        let snapshot = current_snapshot(&dir).and_then(|(meta, _, _)| meta.last_log_id);
        if let Some(s) = snapshot.filter(|s| s.index + 1 >= after) {
            tracing::warn!(dir = %dir.display(), before, after, snapshot = s.index, "the consensus log holds a gap its snapshot covers: purged up to the snapshot");
            self.purge_upto(s)?;
            // (Further gaps, if any.)
            return self.close_a_gap();
        }
        tracing::warn!(dir = %dir.display(), before, after, "the consensus log holds a gap left by a snapshot install that did not finish: the entries after it are cut");
        let mut inner = self.inner.lock();
        inner.file.flush()?;
        set_len(&inner.path, offset)?;
        let keep = inner.offsets.partition_point(|(i, _, _)| *i <= before);
        inner.offsets.truncate(keep);
        inner.end = offset;
        inner.tail.clear();
        inner.tail_bytes = 0;
        let last = inner.offsets.last().map(|(i, _, _)| *i);
        let purged = inner.last_purged;
        drop(inner);
        let last_id = match last {
            Some(i) => self.log_id_at(i),
            None => purged,
        };
        self.inner.lock().last_log_id = last_id;
        Ok(())
    }

    /// Appends entries to the file and the in-memory tail.
    fn append_entries(&self, entries: impl IntoIterator<Item = Entry>) -> std::io::Result<()> {
        let mut inner = self.inner.lock();
        let mut buf = Vec::new();
        let mut frames = Vec::new();
        let mut appended = Vec::new();
        for e in entries {
            let mut payload = Vec::new();
            ciborium::into_writer(&e, &mut payload).map_err(io)?;
            let n = payload.len() as u64;
            buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            buf.extend_from_slice(&crc32fast::hash(&payload).to_le_bytes());
            buf.extend_from_slice(&payload);
            frames.push((e.log_id, n));
            appended.push(e);
        }
        inner.file.write_all(&buf)?;
        inner.file.flush()?;
        if inner.sync {
            inner.file.sync_data()?;
        }
        for (e, (log_id, n)) in appended.into_iter().zip(frames) {
            let end = inner.end;
            inner.offsets.push((log_id.index, end, 8 + n));
            inner.end += 8 + n;
            inner.last_log_id = Some(log_id);
            if inner.tail.back().is_some_and(|b| b.0.log_id.index + 1 != e.log_id.index) {
                inner.tail.clear();
                inner.tail_bytes = 0;
            }
            inner.tail.push_back((e, n));
            inner.tail_bytes += n;
        }
        while inner.tail.len() > TAIL_ENTRIES || (inner.tail_bytes > TAIL_BYTES && inner.tail.len() > 1) {
            if let Some((_, n)) = inner.tail.pop_front() {
                inner.tail_bytes -= n;
            }
        }
        Ok(())
    }

    fn membership_path(&self) -> PathBuf {
        self.inner.lock().dir.join(MEMBERSHIP_FILE)
    }
}

fn bounds(range: &impl RangeBounds<u64>) -> (u64, u64) {
    let start = match range.start_bound() {
        Bound::Included(s) => *s,
        Bound::Excluded(s) => s + 1,
        Bound::Unbounded => 0,
    };
    let end = match range.end_bound() {
        Bound::Included(e) => e + 1,
        Bound::Excluded(e) => *e,
        Bound::Unbounded => u64::MAX,
    };
    (start, end)
}

impl RaftLogReader<TypeConfig> for LogStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + std::fmt::Debug + Send>(
        &mut self,
        range: RB,
    ) -> Result<Vec<Entry>, std::io::Error> {
        let (s, e) = bounds(&range);
        self.read_range(s, e)
    }

    async fn read_vote(&mut self) -> Result<Option<Vote>, std::io::Error> {
        Ok(self.inner.lock().vote)
    }
}

impl RaftLogStorage<TypeConfig> for LogStore {
    type LogReader = LogStore;

    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, std::io::Error> {
        on_disk(|| self.close_a_gap())?;
        let inner = self.inner.lock();
        Ok(LogState { last_purged_log_id: inner.last_purged, last_log_id: inner.last_log_id })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &Vote) -> Result<(), std::io::Error> {
        on_disk(|| {
            let mut inner = self.inner.lock();
            let mut buf = Vec::new();
            ciborium::into_writer(vote, &mut buf).map_err(io)?;
            write_atomic(&inner.dir, VOTE_FILE, &buf, true)?;
            inner.vote = Some(*vote);
            Ok(())
        })
    }

    async fn save_committed(&mut self, committed: Option<LogId>) -> Result<(), std::io::Error> {
        self.inner.lock().committed = committed;
        Ok(())
    }

    async fn read_committed(&mut self) -> Result<Option<LogId>, std::io::Error> {
        Ok(self.inner.lock().committed)
    }

    async fn append<I>(&mut self, entries: I, callback: IOFlushed<TypeConfig>) -> Result<(), std::io::Error>
    where
        I: IntoIterator<Item = Entry> + Send,
        I::IntoIter: Send,
    {
        let result = on_disk(|| self.append_entries(entries));
        match result {
            Ok(()) => {
                self.tell_when_kept(Box::new(move |r| callback.io_completed(r)));
                Ok(())
            }
            Err(e) => {
                let err = std::io::Error::new(e.kind(), e.to_string());
                callback.io_completed(Err(e));
                Err(err)
            }
        }
    }

    async fn truncate_after(&mut self, last_log_id: Option<LogId>) -> Result<(), std::io::Error> {
        // The entries after `last_log_id` go: from the index after it on.
        let from = last_log_id.map_or(0, |l| l.index + 1);
        on_disk(|| -> std::io::Result<()> {
            let mut inner = self.inner.lock();
            let keep = inner.offsets.partition_point(|(i, _, _)| *i < from);
            if keep == inner.offsets.len() {
                return Ok(());
            }
            let cut = inner.offsets[keep].1;
            inner.file.flush()?;
            set_len(&inner.path, cut)?;
            inner.offsets.truncate(keep);
            inner.end = cut;
            while inner.tail.back().is_some_and(|e| e.0.log_id.index >= from) {
                if let Some((_, n)) = inner.tail.pop_back() {
                    inner.tail_bytes -= n;
                }
            }
            Ok(())
        })?;
        // Recompute the last log id from the file.
        let last = { self.inner.lock().offsets.last().map(|(i, _, _)| *i) };
        let last_id = match last {
            Some(i) => self.log_id_at(i),
            None => self.inner.lock().last_purged,
        };
        self.inner.lock().last_log_id = last_id;
        Ok(())
    }

    async fn purge(&mut self, log_id: LogId) -> Result<(), std::io::Error> {
        on_disk(|| self.purge_as_far_as_safe(log_id))
    }
}

/// The log's file work, from the consensus runtime: while it waits for the
/// disk (a write, an fsync) the runtime's other tasks go on on another
/// worker. Two groups syncing at once held both workers, and every group's
/// heartbeats, timers and votes waited (architecture A5). On a runtime of
/// one thread (tests) it runs in place.
fn on_disk<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        _ => f(),
    }
}

// ---------------------------------------------------------------------------
// State machine
// ---------------------------------------------------------------------------

pub struct StateMachine {
    pub db: Weak<Database>,
    pub group: Group,
    pub log: LogStore,
}

impl StateMachine {
    fn db(&self) -> Result<Arc<Database>, std::io::Error> {
        self.db.upgrade().ok_or_else(|| io("database closed"))
    }

    fn apply_one(db: &Database, group: Group, index: u64, cmd: Option<&Cmd>) -> std::io::Result<CmdReply> {
        // Several writes in one entry of a shard group.
        if let (Some(shard), Some(c)) = (group, cmd.filter(|c| !c.batch.is_empty())) {
            let empty = ShardWrite { catalog_lsn: 0, incarnations: Vec::new() };
            // (Each with its user: the writes of an entry may be several
            // users'.)
            let writes: Vec<(u64, &ShardWrite, &[Op], Option<&str>)> = c
                .batch
                .iter()
                .map(|w| (w.timestamp_us, w.shard.as_ref().unwrap_or(&empty), w.ops.as_slice(), w.user.as_deref()))
                .collect();
            let outcomes = db.apply_shard_entries(shard, index, &writes).map_err(io)?;
            let batch = outcomes
                .into_iter()
                .map(|o| match o {
                    Ok(lsn) => CmdReply { lsn, error: None, batch: Vec::new() },
                    Err(e) => CmdReply { lsn: index, error: Some((&e).into()), batch: Vec::new() },
                })
                .collect();
            return Ok(CmdReply { lsn: index, error: None, batch });
        }
        let (ts, ops) = match cmd {
            Some(c) => (c.timestamp_us, c.ops.as_slice()),
            None => (0, &[][..]),
        };
        // (Logged as the change of the user who made it, on every replica.)
        let user = cmd.and_then(|c| c.user.clone());
        let outcome = saltydb_core::audit::acting_as(user, || match group {
            None => db.apply_catalog_entry(index, ts, ops),
            Some(s) => {
                let empty = ShardWrite { catalog_lsn: 0, incarnations: Vec::new() };
                let w = cmd.and_then(|c| c.shard.as_ref()).unwrap_or(&empty);
                db.apply_shard_entry(s, index, ts, w, ops)
            }
        })
        .map_err(io)?;
        Ok(match outcome {
            Ok(lsn) => CmdReply { lsn, error: None, batch: Vec::new() },
            Err(e) => CmdReply { lsn: index, error: Some((&e).into()), batch: Vec::new() },
        })
    }
}

impl StateMachine {
    fn stored_membership(&self) -> Result<StoredMembership, std::io::Error> {
        match std::fs::read(self.log.membership_path()) {
            Ok(b) => ciborium::from_reader(&b[..]).map_err(io),
            Err(_) => Ok(StoredMembership::default()),
        }
    }
}

/// Makes the image at `data` (with its parts in `parts`, for a shard's)
/// the group's current snapshot: renamed after the snapshot, recorded with
/// its metadata; older images and their parts are removed (those still
/// being sent are removed later).
fn save_snapshot(dir: &Path, meta: &SnapshotMeta, data: &Path, parts: &Path) -> std::io::Result<PathBuf> {
    // (Named after the entry it is of: two snapshots of one entry hold the
    // same state.)
    let (term, index) = meta.last_log_id.map_or((0, 0), |l| (l.leader_id.term, l.index));
    let name = format!("{SNAPSHOT_PREFIX}{term}-{index}.data");
    let path = dir.join(&name);
    if data != path {
        let _ = std::fs::remove_file(&path);
        rename_over(data, &path)?;
    }
    let parts_name = parts.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let mut buf = Vec::new();
    ciborium::into_writer(&(meta, &name, &parts_name), &mut buf).map_err(io)?;
    write_atomic(dir, SNAPSHOT_META, &buf, true)?;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with(SNAPSHOT_PREFIX) && n.ends_with(".data") && n != name {
                let _ = std::fs::remove_file(e.path());
            }
            if n.starts_with(PARTS_PREFIX) && n != parts_name {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    Ok(path)
}

/// Makes a snapshot built on this node the group's current one, unless the
/// current one is of a later log entry: then the built one is thrown away
/// and the current one stands (its metadata, image and parts are given
/// back). A snapshot is built beside what the state machine does, so one
/// from the leader can be installed while a build is under way: the build,
/// of where this node was before, finished last and was made current over
/// it. The log had been purged up to the installed snapshot by then, and
/// consensus stopped the node on finding its log purged past its snapshot
/// (a replica that had fallen behind, catching up).
fn save_built_snapshot(
    dir: &Path,
    meta: SnapshotMeta,
    built: &Path,
    parts: &Path,
) -> std::io::Result<(SnapshotMeta, PathBuf, PathBuf)> {
    if let Some((current, path, current_parts)) = current_snapshot(dir) {
        if current.last_log_id > meta.last_log_id {
            tracing::info!(
                built = ?meta.last_log_id,
                current = ?current.last_log_id,
                "a snapshot built behind the current one is not kept"
            );
            let _ = std::fs::remove_file(built);
            let _ = std::fs::remove_dir_all(parts);
            return Ok((current, path, current_parts));
        }
    }
    let path = save_snapshot(dir, &meta, built, parts)?;
    Ok((meta, path, parts.to_path_buf()))
}

impl LogStore {
    /// How much log the group has written since its last snapshot, and
    /// that snapshot's size, in bytes.
    pub fn since_snapshot(&self) -> (u64, u64) {
        // (A shard's snapshot counts as what was written for it: its
        // manifest. Its runs are the data directory's own files.)
        let (index, image) = match current_snapshot(&self.dir()) {
            Some((meta, path, _)) => {
                (meta.last_log_id.map_or(0, |l| l.index), std::fs::metadata(path).map_or(0, |m| m.len()))
            }
            None => (0, 0),
        };
        let inner = self.inner.lock();
        let at = inner.offsets.partition_point(|(i, _, _)| *i <= index);
        let from = inner.offsets.get(at).map_or(inner.end, |(_, offset, _)| *offset);
        (inner.end.saturating_sub(from), image)
    }
}

/// The log id of entry `index` where the log has it no more and the
/// database is there: a snapshot installed (the one being installed, or
/// the current one) whose purge was not recorded when the node stopped.
fn installed_at(dir: &Path, index: u64) -> Option<LogId> {
    let installing = std::fs::read(dir.join(SNAPSHOT_INSTALLING))
        .ok()
        .and_then(|b| ciborium::from_reader::<Option<LogId>, _>(&b[..]).ok())
        .flatten();
    let current = current_snapshot(dir).and_then(|(meta, _, _)| meta.last_log_id);
    [installing, current].into_iter().flatten().find(|l| l.index == index)
}

/// The current snapshot's metadata, image file and directory of parts.
fn current_snapshot(dir: &Path) -> Option<(SnapshotMeta, PathBuf, PathBuf)> {
    let bytes = std::fs::read(dir.join(SNAPSHOT_META)).ok()?;
    let (meta, name, parts): (SnapshotMeta, String, String) = ciborium::from_reader(&bytes[..]).ok()?;
    let path = dir.join(name);
    path.exists().then_some((meta, path, dir.join(parts)))
}

impl RaftStateMachine<TypeConfig> for StateMachine {
    type SnapshotData = SnapshotData;
    type SnapshotBuilder = SnapshotBuilder;

    async fn applied_state(&mut self) -> Result<(Option<LogId>, StoredMembership), std::io::Error> {
        let db = self.db()?;
        let applied = db.applied_lsn(self.group);
        let log_id = if applied == 0 {
            None
        } else {
            self.log.log_id_at(applied).or_else(|| installed_at(&self.log.dir(), applied))
        };
        self.log.applied(applied)?;
        Ok((log_id, self.stored_membership()?))
    }

    async fn apply<Strm>(&mut self, entries: Strm) -> Result<(), std::io::Error>
    where
        Strm: Stream<Item = Result<EntryResponder<TypeConfig>, std::io::Error>> + Unpin + Send,
    {
        let db = self.db()?;
        let group = self.group;
        // (The entries of one call, read from this node's log: taken
        // together, so that the database's work is one task off the
        // runtime's workers.)
        let entries: Vec<EntryResponder<TypeConfig>> = entries.try_collect().await?;
        let membership_path = self.log.membership_path();
        let staged = self.log.staged.clone();
        let log = self.log.clone();
        // The database may block (fsync, waiting for the catalog): keep it
        // off the runtime's worker threads.
        tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
            for (e, responder) in entries {
                let e = &e;
                let index = e.log_id.index;
                let r = match &e.payload {
                    EntryPayload::Normal(cmd) => match &cmd.part {
                        Some(part) => staged.apply(&db, group, index, cmd.timestamp_us, part),
                        None => {
                            staged.expire(cmd.timestamp_us);
                            StateMachine::apply_one(&db, group, index, Some(cmd))
                        }
                    },
                    EntryPayload::Blank => StateMachine::apply_one(&db, group, index, None),
                    EntryPayload::Membership(m) => {
                        let stored = StoredMembership::new(Some(e.log_id), m.clone());
                        let mut buf = Vec::new();
                        ciborium::into_writer(&stored, &mut buf).map_err(io)?;
                        let dir = membership_path.parent().expect("group dir").to_path_buf();
                        write_atomic(&dir, MEMBERSHIP_FILE, &buf, true)?;
                        StateMachine::apply_one(&db, group, index, None)
                    }
                }?;
                // The entry is in the database, as durably as the database
                // keeps anything, with its position: its writer is answered
                // now, not when the entries after it are applied too.
                if let Some(responder) = responder {
                    responder.send(r);
                }
            }
            log.applied(db.applied_lsn(group))?;
            Ok(())
        })
        .await
        .map_err(io)?
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        SnapshotBuilder { db: self.db.clone(), group: self.group, log: self.log.clone() }
    }

    async fn install_snapshot(&mut self, meta: &SnapshotMeta, snapshot: SnapshotData) -> Result<(), std::io::Error> {
        // Until the install is done, the log purges nothing for good (and
        // entries appended after the purge are not acknowledged).
        self.log.purging.lock().installing = true;
        struct Installing(LogStore, bool);
        impl Drop for Installing {
            fn drop(&mut self) {
                let mut purging = self.0.purging.lock();
                purging.installing = false;
                if !self.1 {
                    // (The group stops on the error: its runtime waits for
                    // the entries held to be told.)
                    purging.refuse_held("the snapshot's install did not finish");
                }
            }
        }
        impl Installing {
            fn done(&mut self) {
                self.1 = true;
            }
        }
        let mut installing = Installing(self.log.clone(), false);
        let db = self.db()?;
        let group = self.group;
        snapshot.sync_all().await?;
        let parts = snapshot.parts_dir().map(Path::to_path_buf);
        let received = snapshot
            .data_path()
            .map(Path::to_path_buf)
            .ok_or_else(|| io("a snapshot to install is one that was received"))?;
        drop(snapshot);
        let index = meta.last_log_id.map_or(0, |l| l.index);
        let dir = self.log.dir();
        let meta = meta.clone();
        let staged = self.log.staged.clone();
        let saving = self.log.saving.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            // (No command is still coming where a snapshot was taken.)
            staged.wipe();
            // The snapshot's log id, for the database's position once it
            // has taken it and before the snapshot is the current one.
            let mut buf = Vec::new();
            ciborium::into_writer(&meta.last_log_id, &mut buf).map_err(io)?;
            write_atomic(&dir, SNAPSHOT_INSTALLING, &buf, true)?;
            let parts = parts.unwrap_or_else(|| new_parts(&dir));
            match group {
                None => {
                    db.install_catalog_image(index, std::io::BufReader::with_capacity(1 << 20, File::open(&received)?))
                }
                // (The parts received become run files.)
                Some(s) => db.install_shard_snapshot(s, index, &received, &parts),
            }
            .map_err(io)?;
            let mut buf = Vec::new();
            ciborium::into_writer(&meta.last_membership, &mut buf).map_err(io)?;
            write_atomic(&dir, MEMBERSHIP_FILE, &buf, true)?;
            {
                let _saving = saving.lock();
                save_snapshot(&dir, &meta, &received, &parts)?;
            }
            let log = &installing.0;
            log.purging.lock().installing = false;
            log.applied(db.applied_lsn(group))?;
            installing.done();
            let _ = std::fs::remove_file(dir.join(SNAPSHOT_INSTALLING));
            Ok(())
        })
        .await
        .map_err(io)??;
        tracing::info!(group = ?self.group, index, "installed consensus snapshot");
        Ok(())
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<Snapshot>, std::io::Error> {
        let Some((meta, path, parts)) = current_snapshot(&self.log.dir()) else { return Ok(None) };
        let data = SnapshotData::open(&path, &parts)?;
        Ok(Some(Snapshot { meta, snapshot: data }))
    }
}

pub struct SnapshotBuilder {
    db: Weak<Database>,
    group: Group,
    log: LogStore,
}

impl RaftSnapshotBuilder<TypeConfig> for SnapshotBuilder {
    type SnapshotData = SnapshotData;

    async fn build_snapshot(&mut self) -> Result<Snapshot, std::io::Error> {
        let group = self.group;
        let building = self.log.dir().join(SNAPSHOT_BUILDING);
        let parts = new_parts(&self.log.dir());
        let index = loop {
            let db = self.db.upgrade().ok_or_else(|| io("database closed"))?;
            let (target, target_parts, staged) = (building.clone(), parts.clone(), self.log.staged.clone());
            let built = tokio::task::spawn_blocking(move || {
                // Not while a large command's pieces are still coming (see `Staged`).
                staged.if_none_open(|| -> saltydb_core::Result<u64> {
                    let Some(shard) = group else {
                        let w = std::io::BufWriter::with_capacity(1 << 20, File::create(&target)?);
                        let (index, mut w) = db.write_catalog_image(w)?;
                        w.flush()?;
                        w.get_ref().sync_all()?;
                        return Ok(index);
                    };
                    // A manifest, and other names of the shard's run files.
                    db.write_shard_snapshot(shard, &target, &target_parts)
                })
            })
            .await
            .map_err(io)?;
            match built {
                Some(index) => break index.map_err(io)?,
                None => tokio::time::sleep(std::time::Duration::from_millis(250)).await,
            }
        };
        let last_log_id = if index == 0 { None } else { self.log.log_id_at(index) };
        let sm = StateMachine { db: self.db.clone(), group: self.group, log: self.log.clone() };
        let membership = sm.stored_membership()?;
        let meta = SnapshotMeta { last_log_id, last_membership: membership };
        // (Not over a later one installed meanwhile.)
        let (meta, path, parts) = {
            let _saving = self.log.saving.lock();
            save_built_snapshot(&self.log.dir(), meta, &building, &parts)?
        };
        let data = SnapshotData::open(&path, &parts)?;
        Ok(Snapshot { meta, snapshot: data })
    }
}

impl LogStore {
    /// What a snapshot sent by the leader is received into: files (a
    /// snapshot can be as large as the shard), the manifest or image into
    /// one, each part into its own, all new for this transfer.
    pub fn receive_snapshot(&self) -> std::io::Result<SnapshotData> {
        let dir = self.dir();
        let name = new_name();
        SnapshotData::receive(
            &dir.join(format!("{SNAPSHOT_RECEIVING}{name}")),
            &dir.join(format!("{PARTS_PREFIX}{name}")),
        )
    }

    /// Removes what a transfer was received into, unless it became the
    /// group's current snapshot (a transfer given up, or a snapshot the
    /// consensus did not install: this node had its entries already).
    pub fn discard_received(&self, data: &Path, parts: &Path) {
        let _saving = self.saving.lock();
        let _ = std::fs::remove_file(data);
        if current_snapshot(&self.dir()).is_none_or(|(_, _, current)| current != parts) {
            let _ = std::fs::remove_dir_all(parts);
        }
    }
}

/// Members of a group, keyed by consensus node id.
pub fn members(ids: &[NodeId]) -> BTreeMap<NodeId, BasicNode> {
    ids.iter().map(|id| (*id, BasicNode::default())).collect()
}

#[cfg(test)]
mod staged_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// The log's file work does not hold a worker of the consensus runtime:
    /// with every worker's task waiting for the disk, another task still
    /// runs (two groups syncing at once held both workers, and heartbeats,
    /// timers and votes waited: architecture A5).
    #[test]
    fn file_work_leaves_the_runtime_its_workers() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Arc::new(std::sync::Mutex::new(held));
        runtime.block_on(async {
            let (begun_tx, mut begun) = tokio::sync::mpsc::channel::<()>(2);
            let waiting: Vec<_> = (0..2)
                .map(|_| {
                    let (held, begun_tx) = (held.clone(), begun_tx.clone());
                    tokio::spawn(async move {
                        on_disk(|| {
                            let _ = begun_tx.try_send(());
                            // (The disk, slow: until the test lets go.)
                            let _ = held.lock().unwrap().recv_timeout(std::time::Duration::from_secs(20));
                        })
                    })
                })
                .collect();
            // (Told from this thread, which is no worker: both tasks wait
            // for the disk, then a task more is given to the runtime.)
            let limit = std::time::Duration::from_secs(5);
            let both = tokio::time::timeout(limit, async { (begun.recv().await, begun.recv().await) }).await.is_ok();
            // (By the clock: with no worker left the runtime's timers wait
            // too, and the task runs only once the disk lets go.)
            let asked = std::time::Instant::now();
            let beat = tokio::spawn(async { 7 }).await.unwrap();
            let took = asked.elapsed();
            drop(release);
            for w in waiting {
                w.await.unwrap();
            }
            assert!(both, "the tasks did not both reach the disk");
            assert!(beat == 7 && took < limit, "no worker left for a heartbeat: it took {took:?}");
        });
    }

    /// A group's folder is marked with the version of what it keeps when it
    /// is first opened, and opens again with that mark; one with consensus
    /// state of the version before the mark (none), or another mark, is
    /// refused with the folder and both versions named, and left as it is.
    /// Transfers of a snapshot a stop cut short are removed as it opens.
    #[test]
    fn a_group_folder_of_another_format_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        assert_eq!(*append_told(&log, vec![entry(1, 1)]).lock(), vec![true]);
        drop(log);
        assert_eq!(std::fs::read_to_string(dir.path().join(FORMAT_FILE)).unwrap().trim(), FORMAT.to_string());
        std::fs::write(dir.path().join(format!("{SNAPSHOT_RECEIVING}cut")), b"half").unwrap();
        let log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        assert_eq!(indexes(&log.read_range(0, 10).unwrap()), vec![(1, 1)]);
        assert!(!dir.path().join(format!("{SNAPSHOT_RECEIVING}cut")).exists(), "a cut transfer is removed");
        drop(log);
        let refused = |dir: &Path, was: &str| {
            let before = std::fs::read(dir.join(LOG_FILE)).unwrap();
            let e = LogStore::open(dir, SyncMode::Never).err().expect("a folder of another format is refused");
            let text = e.to_string();
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
            assert!(
                text.contains(&dir.display().to_string())
                    && text.contains(&format!("of format {was} "))
                    && text.contains(&format!("reads format {FORMAT}")),
                "{text}"
            );
            assert_eq!(std::fs::read(dir.join(LOG_FILE)).unwrap(), before, "the folder is left as it is");
        };
        // The version before the mark: state and no mark.
        std::fs::remove_file(dir.path().join(FORMAT_FILE)).unwrap();
        refused(dir.path(), "1");
        assert!(!dir.path().join(FORMAT_FILE).exists(), "a refused folder is not marked");
        // Another mark.
        std::fs::write(dir.path().join(FORMAT_FILE), format!("{}\n", FORMAT + 1)).unwrap();
        refused(dir.path(), &(FORMAT + 1).to_string());
        // A new folder with an empty log file (no state) is taken and marked.
        let fresh = tempfile::tempdir().unwrap();
        std::fs::write(fresh.path().join(LOG_FILE), b"").unwrap();
        drop(LogStore::open(fresh.path(), SyncMode::Never).unwrap());
        assert!(fresh.path().join(FORMAT_FILE).exists());
    }

    fn entry(term: u64, index: u64) -> Entry {
        Entry {
            log_id: LogId::new(leader(term, 1), index),
            payload: EntryPayload::Normal(Cmd {
                timestamp_us: index,
                ops: Vec::new(),
                shard: None,
                batch: Vec::new(),
                part: None,
                user: None,
            }),
        }
    }

    fn indexes(v: &[Entry]) -> Vec<(u64, u64)> {
        v.iter().map(|e| (e.log_id.leader_id.term, e.log_id.index)).collect()
    }

    /// Entries appended to a log, acknowledged through `tell_when_kept`:
    /// what each acknowledgement was told, in order, as it is told.
    fn append_told(log: &LogStore, entries: Vec<Entry>) -> Arc<Mutex<Vec<bool>>> {
        let told = Arc::new(Mutex::new(Vec::new()));
        log.append_entries(entries).unwrap();
        let t = told.clone();
        log.tell_when_kept(Box::new(move |r| t.lock().push(r.is_ok())));
        told
    }

    /// A purge past what the state machine holds (the consensus library
    /// purges up to a snapshot as soon as it hands it over, while the
    /// install is under way) is not recorded until the state machine has
    /// it, and entries appended after it are not acknowledged until then.
    /// A node stopped before that starts with what its log had (the
    /// entries appended after the purge, behind a gap and never
    /// acknowledged, cut), and one stopped once the snapshot was current
    /// starts purged up to it.
    #[test]
    fn a_purge_waits_for_the_snapshot_being_installed() {
        let id = |index: u64| LogId::new(leader(1, 1), index);
        let recorded = |dir: &Path| read_kept::<LogId>(&dir.join(PURGED_FILE)).unwrap().map(|l| l.index);
        // A log of entries 1 to 5, applied up to 3 and purged there; a
        // snapshot of entry 19 being installed, the log purged up to it and
        // entries 20 and 21 appended.
        let stopped = |dir: &Path| {
            let log = LogStore::open(dir, SyncMode::Never).unwrap();
            assert_eq!(*append_told(&log, (1..=5).map(|i| entry(1, i)).collect()).lock(), vec![true]);
            log.applied(3).unwrap();
            log.purge_as_far_as_safe(id(3)).unwrap();
            assert_eq!(recorded(dir), Some(3), "a purge of what is applied is recorded at once");
            log.purging.lock().installing = true;
            log.purge_as_far_as_safe(id(19)).unwrap();
            assert_eq!(log.inner.lock().last_purged, Some(id(19)), "the log reads as purged");
            assert_eq!(recorded(dir), Some(3), "a purge past the state machine is not recorded");
            let told = append_told(&log, vec![entry(1, 20), entry(1, 21)]);
            assert!(told.lock().is_empty(), "entries after a purge not recorded are not acknowledged");
            (log, told)
        };
        // Stopped there: the entries never acknowledged are cut.
        let dir = tempfile::tempdir().unwrap();
        drop(stopped(dir.path()));
        let log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        log.close_a_gap().unwrap();
        assert_eq!(indexes(&log.read_range(0, 100).unwrap()), vec![(1, 4), (1, 5)]);
        assert_eq!(log.inner.lock().last_log_id, Some(id(5)));
        assert_eq!(recorded(dir.path()), Some(3));
        // The install done: recorded, the entries after it acknowledged.
        let dir = tempfile::tempdir().unwrap();
        let (log, told) = stopped(dir.path());
        log.purging.lock().installing = false;
        log.applied(19).unwrap();
        assert_eq!(recorded(dir.path()), Some(19));
        assert_eq!(*told.lock(), vec![true]);
        drop(log);
        let log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        log.close_a_gap().unwrap();
        assert_eq!(indexes(&log.read_range(0, 100).unwrap()), vec![(1, 20), (1, 21)]);
        // Stopped once the snapshot was the current one, before the purge
        // was recorded: purged up to it at the start, and the database's
        // position (entry 19) has its log id.
        let dir = tempfile::tempdir().unwrap();
        drop(stopped(dir.path()));
        let meta = SnapshotMeta { last_log_id: Some(id(19)), last_membership: StoredMembership::default() };
        let (data, parts) = (dir.path().join("received"), dir.path().join(format!("{PARTS_PREFIX}a")));
        std::fs::write(&data, "image").unwrap();
        std::fs::create_dir_all(&parts).unwrap();
        save_snapshot(dir.path(), &meta, &data, &parts).unwrap();
        let log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        log.close_a_gap().unwrap();
        assert_eq!(indexes(&log.read_range(0, 100).unwrap()), vec![(1, 20), (1, 21)]);
        assert_eq!(recorded(dir.path()), Some(19));
        assert_eq!(installed_at(dir.path(), 19), Some(id(19)));
        assert_eq!(installed_at(dir.path(), 18), None);
    }

    /// Entries appended after a purge taken during a snapshot's install (a
    /// leader elected meanwhile appends after the snapshot) are
    /// acknowledged only once the purge is recorded, and every entry
    /// acknowledged is in the log at the next start: acknowledged entries
    /// make up a commit's quorum, and cut at a start a write told as
    /// committed could be lost at a failure more. Where the database has
    /// taken the snapshot but the install is not done (the snapshot not yet
    /// the current one), nothing is acknowledged yet; nor where the purge
    /// came before the install began. A group that stops tells the entries
    /// held that they are not kept.
    #[test]
    fn entries_acknowledged_after_a_snapshot_install_survive_a_restart() {
        let id = |index: u64| LogId::new(leader(1, 1), index);
        let dir = tempfile::tempdir().unwrap();
        let log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        append_told(&log, (1..=5).map(|i| entry(1, i)).collect());
        log.applied(5).unwrap();
        // The purge before the install has begun (the library's order).
        log.purge_as_far_as_safe(id(19)).unwrap();
        let first = append_told(&log, vec![entry(2, 20)]);
        log.purging.lock().installing = true;
        let second = append_told(&log, vec![entry(2, 21), entry(2, 22)]);
        // The database has the snapshot; the install is not done.
        log.applied(19).unwrap();
        assert!(first.lock().is_empty() && second.lock().is_empty(), "acknowledged before the install was done");
        // Done.
        log.purging.lock().installing = false;
        log.applied(19).unwrap();
        assert_eq!((first.lock().clone(), second.lock().clone()), (vec![true], vec![true]));
        let after = append_told(&log, vec![entry(2, 23)]);
        assert_eq!(*after.lock(), vec![true], "entries after the install are acknowledged at once");
        drop(log);
        // Started again (and with no current snapshot: the purge was
        // recorded): every entry acknowledged is there.
        let log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        log.close_a_gap().unwrap();
        assert_eq!(indexes(&log.read_range(0, 100).unwrap()), vec![(2, 20), (2, 21), (2, 22), (2, 23)]);
        assert_eq!(log.inner.lock().last_log_id, Some(LogId::new(leader(2, 1), 23)));
        // A purge past what is applied (no install) holds them too, until
        // the state machine has applied as far.
        let dir = tempfile::tempdir().unwrap();
        let log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        append_told(&log, (1..=5).map(|i| entry(1, i)).collect());
        log.purge_as_far_as_safe(id(4)).unwrap();
        let held = append_told(&log, vec![entry(1, 6)]);
        assert!(held.lock().is_empty());
        assert!(log.holds_acks() && log.held_flag().load(Ordering::Acquire));
        log.applied(5).unwrap();
        assert_eq!(*held.lock(), vec![true]);
        assert!(!log.holds_acks() && !log.held_flag().load(Ordering::Acquire));
        // A group that stops refuses what it holds, and holds nothing more.
        log.purging.lock().installing = true;
        log.purge_as_far_as_safe(id(30)).unwrap();
        let held = append_told(&log, vec![entry(1, 31)]);
        assert!(log.holds_acks());
        log.stop();
        assert!(!log.holds_acks());
        assert_eq!(*held.lock(), vec![false]);
        assert_eq!(*append_told(&log, vec![entry(1, 32)]).lock(), vec![false]);
    }

    /// A log folder whose files were changed at random (the log, the vote,
    /// the purged index; `saltydb_core::garbled`, the same on every run)
    /// opens or is refused, and one that opens gives its entries or an
    /// error: nothing stops the node.
    #[test]
    fn a_log_of_damaged_files_opens_or_is_refused() {
        use saltydb_core::{CellValue, CellWrite, Op};
        let dir = tempfile::tempdir().unwrap();
        {
            let log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
            for index in 1..=30u64 {
                let cells = (0..20u32)
                    .map(|i| CellWrite { coords: vec![i, 7], value: CellValue::Number(f64::from(i) + index as f64) })
                    .collect();
                log.append_entries([Entry {
                    log_id: LogId::new(leader(1, 1), index),
                    payload: EntryPayload::Normal(Cmd {
                        timestamp_us: index,
                        ops: vec![Op::WriteCells { cube: "C".into(), cells }],
                        shard: None,
                        batch: Vec::new(),
                        part: None,
                        user: None,
                    }),
                }])
                .unwrap();
            }
            let vote = Vote::new(3, 1);
            let mut buf = Vec::new();
            ciborium::into_writer(&vote, &mut buf).unwrap();
            write_atomic(dir.path(), VOTE_FILE, &buf, false).unwrap();
            let mut buf = Vec::new();
            ciborium::into_writer(&LogId::new(leader(1, 1), 4), &mut buf).unwrap();
            write_atomic(dir.path(), PURGED_FILE, &buf, false).unwrap();
        }
        let files: Vec<std::path::PathBuf> = {
            let mut files: Vec<_> =
                std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
            files.sort();
            files
        };
        assert!(files.len() >= 3, "{files:?}");
        let whole: Vec<Vec<u8>> = files.iter().map(|f| std::fs::read(f).unwrap()).collect();
        let (mut seed, mut opened) = (0x51A7_5EED_0000_0006u64, 0);
        for n in 0..600 {
            let copy = tempfile::tempdir().unwrap();
            for (i, (file, bytes)) in files.iter().zip(&whole).enumerate() {
                let bytes = if i == n % files.len() { saltydb_core::garbled(&mut seed, bytes) } else { bytes.clone() };
                std::fs::write(copy.path().join(file.file_name().unwrap()), bytes).unwrap();
            }
            if let Ok(log) = LogStore::open(copy.path(), SyncMode::Never) {
                opened += 1;
                let _ = log.read_range(1, 40);
            }
        }
        assert!(opened > 0 && opened < 600, "{opened} of 600 opened");
    }

    /// Frames that pass their length and checksum and are no entry: zeros
    /// at the end are cut away (a file grown and not written), zeros
    /// before whole entries refuse the log, and an entry that cannot be
    /// decoded refuses it naming the file and the place.
    #[test]
    fn frames_that_are_no_entries_are_cut_away_or_refused() {
        let blank = |index: u64| Entry { log_id: LogId::new(leader(1, 1), index), payload: EntryPayload::Blank };
        let written = |dir: &Path| -> Vec<u8> {
            let log = LogStore::open(dir, SyncMode::Never).unwrap();
            log.append_entries((1..=3).map(blank)).unwrap();
            drop(log);
            std::fs::read(dir.join(LOG_FILE)).unwrap()
        };
        let frame = |payload: &[u8]| {
            let mut f = (payload.len() as u32).to_le_bytes().to_vec();
            f.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
            f.extend_from_slice(payload);
            f
        };
        // Zeros at the end.
        let dir = tempfile::tempdir().unwrap();
        let whole = written(dir.path());
        let mut bytes = whole.clone();
        bytes.extend_from_slice(&[0; 40]);
        std::fs::write(dir.path().join(LOG_FILE), bytes).unwrap();
        let log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        assert_eq!(log.inner.lock().last_log_id.map(|l| l.index), Some(3));
        drop(log);
        assert_eq!(std::fs::read(dir.path().join(LOG_FILE)).unwrap(), whole, "the zeros are cut away");
        // Zeros, then whole entries.
        let dir = tempfile::tempdir().unwrap();
        let whole = written(dir.path());
        let mut bytes = vec![0; 8];
        bytes.extend_from_slice(&whole);
        std::fs::write(dir.path().join(LOG_FILE), &bytes).unwrap();
        let why = LogStore::open(dir.path(), SyncMode::Never).err().expect("a log of zeros before entries opened");
        assert!(why.to_string().contains(LOG_FILE) && why.to_string().contains("offset 0"), "{why}");
        assert_eq!(std::fs::read(dir.path().join(LOG_FILE)).unwrap(), bytes, "the log is left as it is");
        // An entry that cannot be decoded.
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = written(dir.path());
        let at = bytes.len();
        bytes.extend_from_slice(&frame(&[0xff, 0x13, 0x37]));
        std::fs::write(dir.path().join(LOG_FILE), &bytes).unwrap();
        let why = LogStore::open(dir.path(), SyncMode::Never).err().expect("a log with an entry that is none opened");
        assert!(why.to_string().contains(LOG_FILE) && why.to_string().contains(&format!("offset {at}")), "{why}");
        assert_eq!(std::fs::read(dir.path().join(LOG_FILE)).unwrap(), bytes, "the log is left as it is");
    }

    /// A snapshot built on this node is not made current over a later one
    /// (one installed from the leader while it was being built): the later
    /// one stands with its image, and the built one is gone. One built at
    /// the same entry or a later one replaces it.
    #[test]
    fn a_snapshot_built_behind_the_current_one_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let at = |index: u64| SnapshotMeta {
            last_log_id: Some(LogId::new(leader(2, 1), index)),
            last_membership: StoredMembership::default(),
        };
        let image = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let parts = |name: &str| {
            let path = dir.path().join(format!("{PARTS_PREFIX}{name}"));
            std::fs::create_dir_all(&path).unwrap();
            path
        };
        // Installed from the leader, at entry 18.
        save_snapshot(dir.path(), &at(18), &image("received", "installed"), &parts("a")).unwrap();
        // A build of entry 5 finishes afterwards.
        let (built, built_parts) = (image("building", "built behind"), parts("b"));
        let (meta, path, _) = save_built_snapshot(dir.path(), at(5), &built, &built_parts).unwrap();
        assert_eq!(meta.last_log_id.map(|l| l.index), Some(18));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "installed");
        let (current, current_path, _) = current_snapshot(dir.path()).unwrap();
        assert_eq!((current.last_log_id.map(|l| l.index), current_path), (Some(18), path));
        assert!(!built.exists() && !built_parts.exists(), "the build left behind is still there");
        // A build of a later entry replaces it.
        let (meta, path, _) =
            save_built_snapshot(dir.path(), at(20), &image("building", "built ahead"), &parts("c")).unwrap();
        assert_eq!(meta.last_log_id.map(|l| l.index), Some(20));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "built ahead");
        assert_eq!(current_snapshot(dir.path()).unwrap().0.last_log_id.map(|l| l.index), Some(20));
        // And so does one of the same entry (the first there is, too).
        let (meta, _, _) = save_built_snapshot(dir.path(), at(20), &image("building", "again"), &parts("d")).unwrap();
        assert_eq!(meta.last_log_id.map(|l| l.index), Some(20));
    }

    /// A vote or a purged index that is kept and cannot be read stops the
    /// log from opening; neither file there, nothing is kept. (Either read
    /// as nothing kept before: a node could vote twice in a term.)
    #[test]
    fn a_vote_that_cannot_be_read_is_not_no_vote() {
        for name in [VOTE_FILE, PURGED_FILE] {
            let dir = tempfile::tempdir().unwrap();
            drop(LogStore::open(dir.path(), SyncMode::Never).unwrap());
            // (A folder of the file's name: what reading it gives is an
            // error that is not "no such file", on every system.)
            std::fs::create_dir(dir.path().join(name)).unwrap();
            let refused = LogStore::open(dir.path(), SyncMode::Never).err().expect("opened");
            assert!(refused.to_string().contains(name), "{refused}");
            std::fs::remove_dir(dir.path().join(name)).unwrap();
            // And one that is not what was written (cut short).
            std::fs::write(dir.path().join(name), [0x9f]).unwrap();
            assert!(LogStore::open(dir.path(), SyncMode::Never).is_err(), "{name}");
        }
    }

    /// Large entries leave the in-memory tail by their size, not their
    /// number; what is read is the same from memory and from the file.
    #[test]
    fn tail_is_bounded_by_bytes() {
        use saltydb_core::{CellValue, CellWrite, Op};
        let dir = tempfile::tempdir().unwrap();
        let log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        let page = |index: u64| {
            let cells = (0..100_000u32)
                .map(|i| CellWrite { coords: vec![i, i / 3, 7], value: CellValue::Number(f64::from(i) + index as f64) })
                .collect();
            Entry {
                log_id: LogId::new(leader(1, 1), index),
                payload: EntryPayload::Normal(Cmd {
                    timestamp_us: index,
                    ops: vec![Op::WriteCells { cube: "C".into(), cells }],
                    shard: None,
                    batch: Vec::new(),
                    part: None,
                    user: None,
                }),
            }
        };
        for i in 1..=60 {
            log.append_entries([page(i)]).unwrap();
        }
        let (held, bytes) = {
            let inner = log.inner.lock();
            (inner.tail.len(), inner.tail_bytes)
        };
        assert!(bytes <= TAIL_BYTES && (1..60).contains(&held), "{held} entries, {bytes} bytes");
        assert_eq!(bytes, log.inner.lock().tail.iter().map(|(_, n)| *n).sum::<u64>());
        // Entries before the tail come from the file, and are the same.
        let all = log.read_range(1, 61).unwrap();
        assert_eq!(indexes(&all), (1..=60).map(|i| (1, i)).collect::<Vec<_>>());
        let EntryPayload::Normal(first) = &all[0].payload else { panic!("payload") };
        let EntryPayload::Normal(want) = &page(1).payload else { panic!("payload") };
        assert_eq!(first.ops, want.ops);
        // One entry larger than the bound is kept all the same.
        let dir = tempfile::tempdir().unwrap();
        let log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        let huge = Entry {
            log_id: LogId::new(leader(1, 1), 1),
            payload: EntryPayload::Normal(Cmd {
                timestamp_us: 1,
                ops: vec![Op::WriteCells {
                    cube: "C".into(),
                    cells: vec![CellWrite {
                        coords: vec![1],
                        value: CellValue::String("x".repeat(TAIL_BYTES as usize + 10)),
                    }],
                }],
                shard: None,
                batch: Vec::new(),
                part: None,
                user: None,
            }),
        };
        log.append_entries([huge]).unwrap();
        assert_eq!(log.inner.lock().tail.len(), 1);
    }

    fn elements(dim: &str, range: std::ops::Range<u32>) -> Vec<Op> {
        range
            .map(|i| Op::AddElement {
                dimension: dim.into(),
                hierarchy: String::new(),
                name: format!("element number {i}"),
                element_type: saltydb_core::ElementType::Numeric,
            })
            .collect()
    }

    /// A large command cut into pieces is the command again when the
    /// pieces are put together; a small one is not cut.
    #[test]
    fn commands_are_cut_into_pieces_and_put_together() {
        let mut ops = vec![Op::CreateDimension { name: "Wide".into() }];
        ops.extend(elements("Wide", 0..5_000));
        let cmd = Cmd { timestamp_us: 77, ops, shard: None, batch: Vec::new(), part: None, user: None };
        let mut whole = Vec::new();
        ciborium::into_writer(&cmd, &mut whole).unwrap();
        let pieces = cmd.pieces(4_096).expect("larger than a piece");
        assert_eq!(pieces.len(), whole.len().div_ceil(4_096));
        let mut together = Vec::new();
        for (i, p) in pieces.iter().enumerate() {
            let part = p.part.as_ref().unwrap();
            assert!(p.ops.is_empty() && p.timestamp_us == 77);
            assert_eq!((part.seq as usize, part.of as usize, part.started_us), (i, pieces.len(), 77));
            assert_eq!(part.id, pieces[0].part.as_ref().unwrap().id);
            // An entry holds a piece as its bytes, not a number apiece.
            let mut entry = Vec::new();
            ciborium::into_writer(p, &mut entry).unwrap();
            assert!(
                entry.len() < part.bytes.0.len() + 128,
                "{} bytes for a piece of {}",
                entry.len(),
                part.bytes.0.len()
            );
            let back: Cmd = ciborium::from_reader(&entry[..]).unwrap();
            together.extend_from_slice(&back.part.unwrap().bytes.0);
        }
        assert!(together == whole);
        let back: Cmd = ciborium::from_reader(&together[..]).unwrap();
        assert_eq!(back.ops, cmd.ops);
        // Small commands, and pieces themselves, go as they are.
        assert!(Cmd {
            timestamp_us: 1,
            ops: elements("Wide", 0..10),
            shard: None,
            batch: Vec::new(),
            part: None,
            user: None
        }
        .pieces(4_096)
        .is_none());
        assert!(cmd.pieces(whole.len()).is_none());
        assert!(pieces[0].pieces(16).is_none());
        // Another command has another id.
        assert_ne!(cmd.pieces(4_096).unwrap()[0].part.as_ref().unwrap().id, pieces[0].part.as_ref().unwrap().id);
    }

    /// A large command's pieces are written out as they are taken: no more
    /// than one waits ahead of the one taken, and pieces given up stop the
    /// writing (peak memory #23: all of them were held while the first was
    /// proposed).
    #[test]
    fn pieces_are_written_out_as_they_are_taken() {
        let mut ops = vec![Op::CreateDimension { name: "Wide".into() }];
        ops.extend(elements("Wide", 0..20_000));
        let cmd = Cmd { timestamp_us: 5, ops, shard: None, batch: Vec::new(), part: None, user: None };
        let mut whole = Vec::new();
        ciborium::into_writer(&cmd, &mut whole).unwrap();
        let mut pieces = cmd.clone().into_pieces(4_096).expect("larger than a piece");
        let of = pieces.of();
        assert!(of > 50 && of == whole.len().div_ceil(4_096));
        let first = pieces.next().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(pieces.rx.len() <= 1, "{} pieces written ahead", pieces.rx.len());
        let mut together = first.part.unwrap().bytes.0;
        let mut seen = 1;
        for p in pieces.by_ref() {
            let part = p.part.unwrap();
            assert_eq!((part.seq as usize, part.of as usize), (seen, of));
            together.extend_from_slice(&part.bytes.0);
            seen += 1;
        }
        assert!(seen == of && together == whole);
        // Given up after one: the rest are not written.
        let mut pieces = cmd.into_pieces(4_096).expect("larger than a piece");
        pieces.next().unwrap();
        drop(pieces);
    }

    /// A transaction's write sent to the catalog with what its ids meant
    /// weighs its cells, as the write does by itself: a large one is cut
    /// into pieces. (It weighed one operation, and went as one entry
    /// whatever its size.)
    #[test]
    fn a_write_sent_with_what_its_ids_meant_weighs_its_cells() {
        use saltydb_core::{CellValue, CellWrite};
        let cells: Vec<CellWrite> =
            (0..5_000).map(|i| CellWrite { coords: vec![i, 0], value: CellValue::String(format!("c{i}")) }).collect();
        let write = Op::WriteCells { cube: "}ElementAttributes_Wide".into(), cells };
        let cmd =
            |op: Op| Cmd { timestamp_us: 1, ops: vec![op], shard: None, batch: Vec::new(), part: None, user: None };
        let alone = cmd(write.clone());
        let addressed = cmd(Op::Addressed { meant: Vec::new(), op: Box::new(write) });
        assert_eq!(addressed.weight(), alone.weight());
        assert!(addressed.pieces(4_096).is_some());
    }

    /// Writes into a sandbox, holds and a shard's prepared writes weigh
    /// their cells, and a write sent with what its ids meant those too: a
    /// large one is cut into pieces. (They weighed one operation each, and
    /// went as one entry whatever their size.)
    #[test]
    fn writes_into_sandboxes_holds_and_prepared_writes_weigh_their_cells() {
        use saltydb_core::ops::{AddressedElement, NamedCells};
        use saltydb_core::{CellValue, CellWrite, ElementType};
        const N: u32 = 5_000;
        let cmd =
            |op: Op| Cmd { timestamp_us: 1, ops: vec![op], shard: None, batch: Vec::new(), part: None, user: None };
        let cells: Vec<CellWrite> =
            (0..N).map(|i| CellWrite { coords: vec![i, 0], value: CellValue::Number(f64::from(i)) }).collect();
        let sandbox =
            Op::SandboxWrite { owner: "ann".into(), name: "S".into(), cube: "Wide".into(), cells: cells.clone() };
        let holds = Op::SetHolds {
            user: "ann".into(),
            cube: "Wide".into(),
            change: saltydb_core::spread::HoldChange {
                action: saltydb_core::spread::HoldAction::Hold,
                cells: cells.iter().map(|c| c.coords.clone()).collect(),
            },
        };
        let prepared = Op::PrepareTx {
            txid: "t".into(),
            shard: 0,
            writes: vec![NamedCells {
                cube: "Wide".into(),
                cells: (0..N).map(|i| (vec![format!("e{i}"), "v".into()], CellValue::Number(1.0))).collect(),
                add: false,
                meant: Vec::new(),
                coords: Vec::new(),
            }],
        };
        for (what, op) in [("sandbox", sandbox), ("holds", holds), ("prepared", prepared)] {
            let c = cmd(op);
            assert_eq!(c.weight(), 1 + N as usize, "{what}");
            assert!(c.pieces(4_096).is_some());
        }
        let element = |i: u32| AddressedElement {
            id: i,
            name: format!("e{i}"),
            element_type: ElementType::Numeric,
            hierarchy: None,
        };
        let meant = vec![(0..N).map(element).collect(), Vec::new()];
        let one = vec![CellWrite { coords: vec![0, 0], value: CellValue::Number(1.0) }];
        let write = Op::SandboxWrite { owner: "ann".into(), name: "S".into(), cube: "Wide".into(), cells: one };
        let c = cmd(Op::Addressed { meant, op: Box::new(write) });
        assert_eq!(c.weight(), 2 + N as usize);
        assert!(c.pieces(4_096).is_some());
    }

    /// The pieces of a command are kept as their entries are applied (an
    /// empty record each), and the command is applied with the last one,
    /// at its position. A command whose pieces stop coming is dropped by a
    /// later entry's time, and its last piece is then refused; no snapshot
    /// is built in between.
    #[test]
    fn pieces_are_applied_as_one_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = saltydb_core::DatabaseConfig::in_dir("Pieces", dir.path().join("data"));
        cfg.storage.sync_mode = SyncMode::Never;
        let db = Database::open(cfg).unwrap();
        let staged = Staged::new(dir.path().join("staged"));
        let command = |dim: &str, n: u32, at: u64| {
            let mut ops = vec![Op::CreateDimension { name: dim.into() }];
            ops.extend(elements(dim, 0..n));
            Cmd {
                timestamp_us: at,
                ops: db.prepare_catalog(ops).unwrap(),
                shard: None,
                batch: Vec::new(),
                part: None,
                user: None,
            }
        };
        let part = |c: &Cmd| c.part.clone().unwrap();
        let base = db.last_lsn();
        let t0 = 1_700_000_000_000_000u64;

        // All pieces in turn.
        let pieces = command("First", 3_000, t0).pieces(8_192).unwrap();
        assert!(pieces.len() >= 4);
        assert_eq!(staged.if_none_open(|| 1), Some(1));
        for (i, p) in pieces.iter().enumerate() {
            let index = base + 1 + i as u64;
            let reply = staged.apply(&db, None, index, p.timestamp_us, &part(p)).unwrap();
            assert!(reply.error.is_none(), "{:?}", reply.error);
            assert_eq!((reply.lsn, db.last_lsn()), (index, index));
            let last = i + 1 == pieces.len();
            assert_eq!(db.model().dimension("First").is_ok(), last, "the command is applied with its last piece");
            assert_eq!(staged.if_none_open(|| 1).is_some(), last, "no snapshot between the pieces");
        }
        assert!(db.model().dimension("First").unwrap().id_capacity() >= 3_000);
        let mut at = base + pieces.len() as u64;

        // The last piece given again (a node that stopped before its
        // database had the command on disk): the pieces are still there.
        let again = Staged::new(dir.path().join("staged"));
        assert_eq!(again.if_none_open(|| 1), Some(1));
        assert!(dir
            .path()
            .join("staged")
            .read_dir()
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("done-")));

        // A command left unfinished: read again from the directory by a
        // node that starts, dropped by an entry an hour later, its last
        // piece refused from then on (with an empty record).
        let pieces = command("Second", 3_000, t0 + 5).pieces(8_192).unwrap();
        for p in &pieces[..2] {
            at += 1;
            staged.apply(&db, None, at, p.timestamp_us, &part(p)).unwrap();
        }
        let restarted = Staged::new(dir.path().join("staged"));
        assert_eq!(restarted.if_none_open(|| 1), None);
        restarted.expire(t0 + 5 + PART_TTL_US);
        assert_eq!(restarted.if_none_open(|| 1), None, "kept for as long as its last piece may come");
        restarted.expire(t0 + 6 + PART_TTL_US);
        assert_eq!(restarted.if_none_open(|| 1), Some(1));
        at += 1;
        let last = pieces.last().unwrap();
        let reply = restarted.apply(&db, None, at, last.timestamp_us, &part(last)).unwrap();
        assert!(reply.error.is_some());
        assert_eq!(db.last_lsn(), at, "a refused command leaves an empty record");
        assert!(db.model().dimension("Second").is_err());

        // A piece of a command still coming lost from this node's disk: a
        // storage error (the other replicas have it), not a refusal.
        let pieces = command("Third", 3_000, t0 + 10).pieces(8_192).unwrap();
        for (i, p) in pieces.iter().enumerate() {
            at += 1;
            if i + 1 < pieces.len() {
                let reply = restarted.apply(&db, None, at, p.timestamp_us, &part(p)).unwrap();
                assert!(reply.error.is_none());
                continue;
            }
            let open = restarted.path(false, t0 + 10, part(p).id);
            std::fs::remove_file(open.join(format!("{:08x}", 1))).unwrap();
            assert!(restarted.apply(&db, None, at, p.timestamp_us, &part(p)).is_err());
            at -= 1;
        }
        assert!(db.model().dimension("Third").is_err());
        let mut wrong = part(&pieces[0]);
        wrong.seq = wrong.of;
        at += 1;
        assert!(restarted.apply(&db, None, at, t0, &wrong).unwrap().error.is_some());
        assert_eq!(db.last_lsn(), at);

        // A snapshot installed: nothing is kept.
        restarted.wipe();
        assert_eq!(restarted.if_none_open(|| 1), Some(1));
        assert!(!dir.path().join("staged").exists());
    }

    /// Reads served from the in-memory tail match the file after appends,
    /// truncation and purging, and reads before the tail fall back to it.
    #[test]
    fn tail_matches_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        let n = TAIL_ENTRIES as u64 + 100;
        log.append_entries((1..=n).map(|i| entry(1, i))).unwrap();
        let all = log.read_range(1, n + 1).unwrap();
        assert_eq!(all.len() as u64, n);
        assert_eq!(indexes(&log.read_range(n - 5, n + 10).unwrap()), (n - 5..=n).map(|i| (1, i)).collect::<Vec<_>>());
        // Truncate the last 10 and append them again with a new term.
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        // (The entries after entry n - 10 go.)
        rt.block_on(log.truncate_after(Some(LogId::new(leader(1, 1), n - 10)))).unwrap();
        assert_eq!(log.read_range(n - 12, n + 1).unwrap().len(), 3);
        log.append_entries((n - 9..=n).map(|i| entry(2, i))).unwrap();
        let after = log.read_range(n - 12, n + 1).unwrap();
        assert_eq!(indexes(&after)[2..4], [(1, n - 10), (2, n - 9)]);
        // The same entries reopened from the file.
        let reopened = LogStore::open(dir.path(), SyncMode::Never).unwrap();
        assert_eq!(indexes(&reopened.read_range(n - 12, n + 1).unwrap()), indexes(&after));
        assert_eq!(indexes(&reopened.read_range(1, 4).unwrap()), indexes(&log.read_range(1, 4).unwrap()));
        drop(reopened);
        // Purging drops entries from both.
        log.purge_upto(LogId::new(leader(2, 1), n - 5)).unwrap();
        assert_eq!(indexes(&log.read_range(1, n + 1).unwrap()), (n - 4..=n).map(|i| (2, i)).collect::<Vec<_>>());
    }
}
