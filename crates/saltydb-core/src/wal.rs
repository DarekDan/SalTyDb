//! Transaction log (write-ahead log).
//!
//! Format (`txlog-<first lsn>.sdtl` segments):
//!
//! ```text
//! segment := header record*
//! header  := "SDTXLOG\0" version:u32le          (12 bytes)
//! record  := len:u32le crc32:u32le payload[len]
//! payload := CBOR(LogRecord)
//! ```
//!
//! Records are appended in LSN order and each committed transaction is one
//! record. Framing with a length and CRC32 lets recovery stream the log
//! sequentially and detect a torn final write after a crash; the damaged tail
//! is truncated and everything before it is replayed. Segments roll over at
//! a configurable size and are deleted once a checkpoint covers them.
//!
//! Durability is grouped (sync mode `Always`): appending a record writes
//! it to the file under the lock of the log, and making it durable is a
//! second step outside that lock. Of the writers waiting for their records
//! to be on disk, one syncs the file, for all records written so far, and
//! the others wait for it: the commits that arrive while a sync is running
//! share the next one. A caller may release its own locks between the two
//! steps (see [`Wal::append_deferred`] and [`Wal::wait_durable`]).

use crate::time::now_us;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::config::SyncMode;
use crate::ops::Op;
use crate::{Error, Result};

const MAGIC: &[u8; 8] = b"SDTXLOG\0";
/// The one version read: a log of another is refused.
const VERSION: u32 = 5;
const HEADER_LEN: u64 = 12;
const MAX_RECORD: u32 = 1 << 30;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogRecord {
    pub lsn: u64,
    pub timestamp_us: u64,
    pub ops: Vec<Op>,
    /// Shard logs: catalog LSN the transaction was validated against.
    /// Recovery applies the record after that catalog record and before
    /// the next one.
    pub catalog_lsn: u64,
    /// Who made the change (the user the writing thread acted for); none
    /// for changes made by no user.
    #[serde(deserialize_with = "crate::stored::required")]
    pub user: Option<String>,
    /// Where the operations of a record are not all one user's (the
    /// writes of several users in one entry of a shard's log): whose they
    /// are, as runs of so many operations, in order. Empty otherwise:
    /// `user` says it for all of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<(u32, Option<String>)>,
    /// Shard logs, single server: the catalog record the cells depend on,
    /// where it is before `catalog_lsn` (the last catalog record not
    /// written aside, see `Wal::append_encoded_aside`: writes into
    /// sandboxes are not waited for). Recovery leaves the record out only
    /// when that one is missing. `None`: `catalog_lsn`.
    #[serde(deserialize_with = "crate::stored::required")]
    pub depends: Option<u64>,
}

/// Operations encoded for a log record (see `Wal::encode_ops`).
impl LogRecord {
    /// The user the operation at `index` of the record is of.
    pub fn user_of(&self, index: usize) -> Option<&str> {
        if self.users.is_empty() {
            return self.user.as_deref();
        }
        let mut upto = 0usize;
        for (count, user) in &self.users {
            upto += *count as usize;
            if index < upto {
                return user.as_deref();
            }
        }
        None
    }
}

/// Operations encoded ahead of their record, with the checksum of a large
/// encoding worked out ahead too (see [`Wal::encode_ops`]).
pub struct EncodedOps(Vec<u8>, Option<crc32fast::Hasher>);

impl EncodedOps {
    /// The operations, read back from their encoding.
    pub(crate) fn decode(&self) -> Result<Vec<Op>> {
        ciborium::from_reader(&self.0[..]).map_err(|e| Error::Log(format!("decode: {e}")))
    }
}

/// The most bytes a reader of a log keeps from one record to the next.
const READ_KEPT: usize = 1 << 20;

/// From this size on, the checksum of encoded operations is worked out
/// before the log's lock and joined to the record's under it (joining
/// costs about what hashing a few kilobytes does).
const CRC_AHEAD: usize = 16 << 10;

/// An unsigned integer as CBOR writes it (the shortest form).
fn cbor_uint(out: &mut Vec<u8>, v: u64) {
    if v < 24 {
        out.push(v as u8);
    } else if v <= u8::MAX as u64 {
        out.extend([0x18, v as u8]);
    } else if v <= u16::MAX as u64 {
        out.push(0x19);
        out.extend((v as u16).to_be_bytes());
    } else if v <= u32::MAX as u64 {
        out.push(0x1A);
        out.extend((v as u32).to_be_bytes());
    } else {
        out.push(0x1B);
        out.extend(v.to_be_bytes());
    }
}

/// A record to write, borrowing its operations (the same wire form as
/// [`LogRecord`]: a transaction of a hundred thousand cells is not copied
/// to be logged).
#[derive(Serialize)]
struct LogRecordRef<'a, O: Serialize + ?Sized> {
    lsn: u64,
    timestamp_us: u64,
    ops: &'a O,
    catalog_lsn: u64,
    user: Option<&'a str>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    users: &'a [(u32, Option<String>)],
    depends: Option<u64>,
}

/// A text string as CBOR writes it.
fn cbor_text(out: &mut Vec<u8>, s: &str) {
    let start = out.len();
    cbor_uint(out, s.len() as u64);
    out[start] |= 0x60;
    out.extend(s.as_bytes());
}

pub struct Wal {
    dir: PathBuf,
    sync_mode: SyncMode,
    segment_bytes: u64,
    /// The records taken and not yet in the file (see [`Wal::flush_to`]).
    inner: Mutex<Inner>,
    /// The file of the log. Taken before `inner` where both are.
    file: Mutex<Segment>,
    /// Whether a writer is handing records to the file now; the others
    /// wait on `flushed` for it.
    flushing: Mutex<bool>,
    flushed: parking_lot::Condvar,
    /// `flushing`, read without its lock (see `FLUSH_SPINS`).
    flush_busy: std::sync::atomic::AtomicBool,
    /// Every record up to this LSN is in the file.
    flushed_lsn: AtomicU64,
    /// Counts the writes to the file that failed: the records that waited
    /// for one, and those taken behind them, are refused, and their LSNs
    /// are given again.
    epoch: AtomicU64,
    /// The first LSN each of those writes lost, by the count before it: a
    /// record taken before the failure and below that LSN is in the file
    /// (its writer may learn of the failure before it learns of its own
    /// write).
    lost_from: Mutex<Vec<u64>>,
    /// Bytes written since the last checkpoint.
    bytes_since_checkpoint: AtomicU64,
    /// Every record up to this LSN is on disk.
    durable_lsn: AtomicU64,
    /// Whether a writer is syncing the file now; the others wait on
    /// `synced` for it.
    syncing: Mutex<bool>,
    synced: parking_lot::Condvar,
    /// Syncs of the file made for records (measurements).
    syncs: AtomicU64,
    /// The last record in the file, as a sync counts the writers on their
    /// way (a record only taken is not counted: the sync would start
    /// without it).
    written_lsn: AtomicU64,
    /// Who the next sync waits for (see `Gathering`).
    gathering: Mutex<Gathering>,
    /// The `written_lsn` the writer about to sync waits for (0: none); the
    /// write that reaches it wakes the writer on `gathered` (see
    /// `Wal::gather`).
    gather_until: AtomicU64,
    gather_lock: Mutex<()>,
    gathered: parking_lot::Condvar,
    /// Why the log takes no more records: a write that could not be undone,
    /// or a sync that failed (after which what the file holds on disk is
    /// unknown: a sync retried may report success for pages the system
    /// already dropped). Until a restart replays the log, appends and waits
    /// for durability fail with it (robustness X2, X3).
    failed: Mutex<Option<String>>,
    /// The next record write fails midway (tests).
    #[cfg(test)]
    fail_write: std::sync::atomic::AtomicBool,
    /// See [`Wal::dependent_lsn`].
    dependent_lsn: AtomicU64,
}

/// How a sync gathers the records of the writers the sync before let go.
///
/// The first writer back from a sync would start the next one at once, with
/// the records written during the sync and few others: writers settled into
/// two halves taking turns, each sync covering half of them. The writer that
/// is to sync waits a moment for the others, when the last sync showed that
/// there are others: for all of them, never longer than half a sync takes
/// (the sync it saves is a whole one), and not for a while after a wait
/// that did not gather them (writers that do something between two commits,
/// or that arrive one after another through a lock), a longer while each
/// time.
#[derive(Debug, Default)]
struct Gathering {
    /// Records the last sync covered, and the ones written while it ran.
    covered: u64,
    during: u64,
    /// How long a sync takes lately.
    took: std::time::Duration,
    /// Syncs left that do not wait.
    rest: u32,
    /// Waits in a row that did not gather the writers they were for.
    failures: u32,
}

/// Looks a writer takes at a write to the file under way before it sleeps
/// until the write is done.
const FLUSH_SPINS: u32 = 64;
/// How long a writer whose record another writer is writing looks for it
/// before it sleeps (see `flush_to`).
const FLUSH_SPIN_TIME: std::time::Duration = std::time::Duration::from_micros(50);
/// Writes of the file a writer makes in a row for the records taken while
/// it writes (see `flush_to`).
const FLUSH_ROUNDS: usize = 8;

/// The longest a sync waits for others.
const GATHER_MOST: std::time::Duration = std::time::Duration::from_millis(1);
/// Syncs that do not wait after a wait that did not gather the writers it
/// was for: twice as many after each such wait in a row, up to
/// `GATHER_REST << GATHER_REST_DOUBLINGS`.
const GATHER_REST: u32 = 16;
const GATHER_REST_DOUBLINGS: u32 = 5;

impl Gathering {
    /// The records to wait for, and how long at most. `None`: nobody.
    fn wait(&mut self) -> Option<(u64, std::time::Duration)> {
        // All of them, however many. (It was for twice as many as there are
        // processors at most, from when each record was written to the file
        // under the log's lock and the late writers took longer to arrive
        // than the wait was worth. With the writes shared, 64 writers of
        // sixteen cubes then fell into two halves again, each sync covering
        // 33 of them: 40 thousand commits a second, 57 with all of them
        // waited for.)
        let target = self.covered + self.during;
        if target < 2 {
            return None;
        }
        if self.rest > 0 {
            self.rest -= 1;
            return None;
        }
        let most = (self.took / 2).min(GATHER_MOST);
        (!most.is_zero()).then_some((target, most))
    }

    /// What a wait for `target` records came to: `from` were there before
    /// it, `to` after it.
    fn waited(&mut self, target: u64, from: u64, to: u64) {
        // Worth it when it gathered them, all but an eighth (or one): a sync that
        // leaves writers behind has them wait a whole sync more, and the
        // wait is lost on those that were there. (Writers of one cube arrive
        // through the cube's lock, one every 30 microseconds: half a sync
        // gathered 44 of 64, for a tenth fewer commits a second than no wait
        // at all.)
        // (Nobody came: not worth it either, whatever the count.)
        if from < target && (to <= from || to + (target / 8).max(1) < target) {
            self.rest = GATHER_REST << self.failures.min(GATHER_REST_DOUBLINGS);
            self.failures += 1;
        } else {
            self.failures = 0;
        }
    }

    fn synced(&mut self, covered: u64, during: u64, took: std::time::Duration) {
        (self.covered, self.during) = (covered, during);
        self.took = if self.took.is_zero() { took } else { (self.took * 7 + took) / 8 };
    }
}

/// A record given its place in the log and not yet written to the file
/// (see [`Wal::take_encoded`]).
#[must_use = "a record taken is written with `Wal::write_taken`"]
pub(crate) struct Taken {
    lsn: u64,
    epoch: u64,
}

impl Taken {
    pub(crate) fn lsn(&self) -> u64 {
        self.lsn
    }
}

struct Inner {
    /// The records taken since the last write to the file, framed as the
    /// file holds them, one after another.
    pending: Vec<u8>,
    next_lsn: u64,
}

/// The segment the log writes to.
struct Segment {
    file: File,
    /// The file of the segment again, to sync it without the lock.
    handle: Arc<File>,
    len: u64,
    /// A buffer to take the pending records' place (kept, not allocated
    /// for each write).
    spare: Vec<u8>,
}

fn segment_name(first_lsn: u64) -> String {
    format!("txlog-{first_lsn:020}.sdtl")
}

/// Lists log segments as `(first_lsn, path)` sorted by LSN.
pub fn list_segments(dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let mut out = Vec::new();
    if !dir.exists() {
        return Ok(out);
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if let Some(num) = name.strip_prefix("txlog-").and_then(|r| r.strip_suffix(".sdtl")) {
            if let Ok(lsn) = num.parse::<u64>() {
                out.push((lsn, path));
            }
        }
    }
    out.sort_by_key(|(l, _)| *l);
    Ok(out)
}

fn create_segment(dir: &Path, first_lsn: u64) -> Result<(File, Arc<File>)> {
    let path = dir.join(segment_name(first_lsn));
    let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&path)?;
    f.write_all(MAGIC)?;
    f.write_all(&VERSION.to_le_bytes())?;
    f.sync_all()?;
    // (Its name too: records synced into a file whose directory entry a
    // power loss takes are gone with it. Robustness X10.)
    sync_dir(dir);
    // Opened again, not duplicated: a duplicate shares the file object, and
    // on Windows the operations on one file object wait for each other (an
    // append would wait for the sync it is meant to overlap).
    let handle = Arc::new(OpenOptions::new().write(true).open(&path)?);
    Ok((f, handle))
}

impl Wal {
    /// Opens the log for appending. A fresh segment is always started at
    /// `next_lsn` so recovery never appends to a possibly repaired file.
    pub fn open(dir: &Path, next_lsn: u64, sync_mode: SyncMode, segment_bytes: u64) -> Result<Wal> {
        fs::create_dir_all(dir)?;
        // An empty segment from a previous run with the same start would be
        // overwritten; that is fine because it contains no records.
        let (file, handle) = create_segment(dir, next_lsn)?;
        Ok(Wal {
            dir: dir.to_path_buf(),
            sync_mode,
            segment_bytes,
            file: Mutex::new(Segment { file, handle, len: HEADER_LEN, spare: Vec::new() }),
            flushing: Mutex::new(false),
            flush_busy: std::sync::atomic::AtomicBool::new(false),
            flushed: parking_lot::Condvar::new(),
            flushed_lsn: AtomicU64::new(next_lsn.saturating_sub(1)),
            epoch: AtomicU64::new(0),
            lost_from: Mutex::new(Vec::new()),
            bytes_since_checkpoint: AtomicU64::new(0),
            durable_lsn: AtomicU64::new(next_lsn.saturating_sub(1)),
            syncing: Mutex::new(false),
            synced: parking_lot::Condvar::new(),
            syncs: AtomicU64::new(0),
            written_lsn: AtomicU64::new(next_lsn.saturating_sub(1)),
            gathering: Mutex::default(),
            gather_until: AtomicU64::new(0),
            gather_lock: Mutex::new(()),
            gathered: parking_lot::Condvar::new(),
            failed: Mutex::new(None),
            #[cfg(test)]
            fail_write: std::sync::atomic::AtomicBool::new(false),
            inner: Mutex::new(Inner { pending: Vec::new(), next_lsn }),
            dependent_lsn: AtomicU64::new(next_lsn.saturating_sub(1)),
        })
    }

    /// LSN of the last appended record (0 if none): the last one in the
    /// file. (A record is appended once it is there.)
    pub fn last_lsn(&self) -> u64 {
        self.flushed_lsn.load(Ordering::Acquire)
    }

    pub fn bytes_since_checkpoint(&self) -> u64 {
        self.bytes_since_checkpoint.load(Ordering::Relaxed)
    }

    /// Appends one transaction and makes it durable according to the sync
    /// mode. Returns the assigned LSN.
    pub fn append(&self, ops: &[Op]) -> Result<u64> {
        self.append_tagged(ops, 0)
    }

    /// Appends a record tagged with the catalog LSN it depends on.
    pub fn append_tagged(&self, ops: &[Op], catalog_lsn: u64) -> Result<u64> {
        let lsn = self.append_deferred(ops, catalog_lsn)?;
        self.wait_durable(lsn)?;
        Ok(lsn)
    }

    /// Appends a record without waiting for it to be on disk: the caller
    /// applies it, releases its locks and then calls [`Self::wait_durable`]
    /// before it acknowledges the transaction. (Others may see the change
    /// a moment before it is durable; a crash in that moment loses only
    /// what was never acknowledged.)
    pub fn append_deferred(&self, ops: &[Op], catalog_lsn: u64) -> Result<u64> {
        self.append_deferred_from(ops, catalog_lsn)
    }

    /// [`Self::append_deferred`] for operations in any form that is written
    /// as a list of operations (see `ops::TxOps`).
    pub(crate) fn append_deferred_from<O: Serialize + ?Sized>(&self, ops: &O, catalog_lsn: u64) -> Result<u64> {
        // (Encoded before the log is taken: the operations of one writer
        // were encoded while every other writer waited for the log.)
        let encoded = Self::encode_ops(ops)?;
        self.append_encoded(&encoded, catalog_lsn)
    }

    /// Operations encoded ahead of their record (see [`Self::append_encoded`]):
    /// a write of a quarter of a million cells takes 14 ms to encode, which
    /// its writer spends before it takes the cube's lock.
    pub fn encode_ops<O: Serialize + ?Sized>(ops: &O) -> Result<EncodedOps> {
        let mut bytes = Vec::with_capacity(256);
        ciborium::into_writer(ops, &mut bytes).map_err(|e| Error::Log(format!("encode: {e}")))?;
        let crc = (bytes.len() >= CRC_AHEAD).then(|| {
            let mut h = crc32fast::Hasher::new();
            h.update(&bytes);
            h
        });
        Ok(EncodedOps(bytes, crc))
    }

    /// [`Self::append_deferred`] for operations encoded already: the same
    /// record, byte for byte.
    pub fn append_encoded(&self, ops: &EncodedOps, catalog_lsn: u64) -> Result<u64> {
        let taken = self.take_with(ops, catalog_lsn, catalog_lsn, false)?;
        self.write_taken(taken)
    }

    /// [`Self::append_encoded`] of a catalog record no cell write depends
    /// on (writes into sandboxes): it does not move [`Self::dependent_lsn`].
    pub(crate) fn append_encoded_aside(&self, ops: &EncodedOps) -> Result<u64> {
        let taken = self.take_with(ops, 0, 0, true)?;
        self.write_taken(taken)
    }

    /// The last record taken that was not written aside (see
    /// [`Self::append_encoded_aside`]).
    pub(crate) fn dependent_lsn(&self) -> u64 {
        self.dependent_lsn.load(Ordering::Acquire)
    }

    /// Gives the record its place in the log (its LSN, after every record
    /// taken before it) without writing it to the file: see
    /// [`Self::write_taken`], which must follow. A caller that applies the
    /// record between the two has a change in memory that is not in the
    /// file until then, and must stop taking changes if the write fails.
    /// `depends` (at most `catalog_lsn`) is the catalog record the cells
    /// depend on (see `LogRecord::depends`).
    pub(crate) fn take_encoded(&self, ops: &EncodedOps, catalog_lsn: u64, depends: u64) -> Result<Taken> {
        self.take_with(ops, catalog_lsn, depends, false)
    }

    fn take_with(&self, ops: &EncodedOps, catalog_lsn: u64, depends: u64, aside: bool) -> Result<Taken> {
        let user = crate::audit::acting();
        let depends = (depends < catalog_lsn).then_some(depends);
        // The record as a map of its six fields, in their order (as
        // `LogRecordRef` is written without `users`), the operations as
        // they were encoded: a user or a dependency there is none of is
        // written too, as null. What does not depend on the record's place
        // is made before the lock.
        const NULL: u8 = 0xF6;
        let field = |name: &str, value: Option<u64>, out: &mut Vec<u8>| {
            out.push(0x60 | name.len() as u8);
            out.extend(name.as_bytes());
            if let Some(v) = value {
                cbor_uint(out, v);
            }
        };
        let mut tail = Vec::with_capacity(64);
        field("catalog_lsn", Some(catalog_lsn), &mut tail);
        field("user", None, &mut tail);
        match &user {
            Some(u) => cbor_text(&mut tail, u),
            None => tail.push(NULL),
        }
        field("depends", depends, &mut tail);
        if depends.is_none() {
            tail.push(NULL);
        }
        let mut head = Vec::with_capacity(64);
        // (The time is the record's place in the log: read under the lock.)
        let inner = self.inner.lock();
        let lsn = inner.next_lsn;
        head.push(0xA6);
        field("lsn", Some(lsn), &mut head);
        field("timestamp_us", Some(now_us()), &mut head);
        field("ops", None, &mut head);
        let epoch = match &ops.1 {
            // (The checksum of a large encoding joined, not worked out here.)
            Some(ops_crc) => {
                let mut crc = crc32fast::Hasher::new();
                crc.update(&head);
                crc.combine(ops_crc);
                crc.update(&tail);
                self.take_payload_summed(inner, &[&head, &ops.0, &tail], crc.finalize(), aside)?
            }
            None => self.take_payload(inner, &[&head, &ops.0, &tail], aside)?,
        };
        Ok(Taken { lsn, epoch })
    }

    /// Returns once a record taken by [`Self::take_encoded`] is in the file
    /// (one of the writers waiting writes the records taken for all of
    /// them). Gives its LSN.
    pub(crate) fn write_taken(&self, taken: Taken) -> Result<u64> {
        self.flush_to(taken.lsn, taken.epoch)?;
        Ok(taken.lsn)
    }

    /// The next write to the file fails half way (tests of what follows).
    #[cfg(test)]
    pub(crate) fn fail_next_write(&self) {
        self.fail_write.store(true, Ordering::Relaxed);
    }

    /// Returns once every record up to `lsn` is on disk (sync mode
    /// `Always`; at once with `Never`, which promises less). One of
    /// the writers waiting syncs the file for all of them.
    pub fn wait_durable(&self, lsn: u64) -> Result<()> {
        if self.sync_mode != SyncMode::Always || self.durable_lsn.load(Ordering::Acquire) >= lsn {
            return Ok(());
        }
        self.check()?;
        // (Shown as what the request waits for, and time a write does not
        // hold a place among the running writes for.)
        let _waiting = crate::cancel::waiting_for(|| "the transaction log to be on disk".to_string());
        loop {
            if self.durable_lsn.load(Ordering::Acquire) >= lsn {
                return Ok(());
            }
            let mut syncing = self.syncing.lock();
            if self.durable_lsn.load(Ordering::Acquire) >= lsn {
                return Ok(());
            }
            if *syncing {
                self.synced.wait(&mut syncing);
                continue;
            }
            *syncing = true;
            drop(syncing);
            let durable = self.durable_lsn.load(Ordering::Acquire);
            self.gather(durable);
            // Everything written so far: records in earlier segments were
            // synced when their segment was closed.
            let (handle, written) = {
                let segment = self.file.lock();
                (segment.handle.clone(), self.flushed_lsn.load(Ordering::Acquire))
            };
            // (Not again after a failure: see `failed`.)
            let began = std::time::Instant::now();
            let result =
                self.check().and_then(|()| handle.sync_data().map_err(|e| self.fail(format!("sync failed: {e}"))));
            self.gathering.lock().synced(
                written.saturating_sub(durable),
                self.written_lsn.load(Ordering::Relaxed).saturating_sub(written),
                began.elapsed(),
            );
            self.syncs.fetch_add(1, Ordering::Relaxed);
            let mut syncing = self.syncing.lock();
            *syncing = false;
            if result.is_ok() {
                self.durable_lsn.fetch_max(written, Ordering::AcqRel);
            }
            self.synced.notify_all();
            drop(syncing);
            if let Err(e) = result {
                tracing::error!(error = %e, lsn, "transaction log sync failed");
                return Err(e);
            }
        }
    }

    /// Waits for the records a sync is worth waiting for (see
    /// `Gathering`); records up to `durable` are on disk.
    fn gather(&self, durable: u64) {
        let Some((target, most)) = self.gathering.lock().wait() else { return };
        let from = self.written_lsn.load(Ordering::SeqCst).saturating_sub(durable);
        let to = self.wait_written(durable, target, most);
        self.gathering.lock().waited(target, from, to);
    }

    /// Waits until `target` records past `durable` are in the file, for
    /// `most` at most; gives how many are.
    fn wait_written(&self, durable: u64, target: u64, most: std::time::Duration) -> u64 {
        let pending = || self.written_lsn.load(Ordering::SeqCst).saturating_sub(durable);
        let deadline = std::time::Instant::now() + most;
        // Asleep until the write that brings the records waited for wakes
        // it (see `flush_pending`), or until the wait is over. (It spun on
        // `yield_now`, a core busy for the whole wait, because a timer of
        // the system is coarser than the wait: the timer only ends a wait
        // that gathered nobody, after which the next syncs do not wait.)
        // (Stored before `written_lsn` is read, which the writer stores
        // before it reads this: one of the two sees the other.)
        self.gather_until.store(durable + target, Ordering::SeqCst);
        let mut held = self.gather_lock.lock();
        while pending() < target && !self.gathered.wait_until(&mut held, deadline).timed_out() {}
        drop(held);
        self.gather_until.store(0, Ordering::SeqCst);
        pending()
    }

    /// Syncs of the file made for records so far (measurements).
    pub fn syncs(&self) -> u64 {
        self.syncs.load(Ordering::Relaxed)
    }

    /// Appends a record replicated from another node, keeping its LSN and
    /// timestamp. The LSN must be the next one of this log.
    pub fn append_record(&self, record: &LogRecord) -> Result<u64> {
        let lsn = {
            let inner = self.inner.lock();
            if record.lsn != inner.next_lsn {
                return Err(Error::Log(format!(
                    "replicated LSN {} does not follow {}",
                    record.lsn,
                    inner.next_lsn - 1
                )));
            }
            let acting = crate::audit::acting();
            let r = LogRecordRef {
                lsn: record.lsn,
                timestamp_us: record.timestamp_us,
                ops: record.ops.as_slice(),
                catalog_lsn: record.catalog_lsn,
                // (Several users' operations name their users themselves.)
                user: match record.users.is_empty() {
                    true => record.user.as_deref().or(acting.as_deref()),
                    false => None,
                },
                users: &record.users,
                depends: record.depends,
            };
            self.write_record(inner, &r)?
        };
        self.wait_durable(lsn)?;
        Ok(lsn)
    }

    fn write_record<O: Serialize + ?Sized>(
        &self,
        inner: parking_lot::MutexGuard<'_, Inner>,
        record: &LogRecordRef<'_, O>,
    ) -> Result<u64> {
        let lsn = record.lsn;
        let mut payload = Vec::with_capacity(256);
        ciborium::into_writer(&record, &mut payload).map_err(|e| Error::Log(format!("encode: {e}")))?;
        self.write_payload(inner, lsn, &[&payload])
    }

    /// Takes a record's payload, given in parts, and returns once it is in
    /// the file.
    ///
    /// Under the log's lock the record is only framed into the pending
    /// records; the write to the file is made without it, by one writer at a
    /// time for every record pending then (see [`Self::flush_to`]). (Each
    /// record was written to the file under the lock: 3 of the 4.5
    /// microseconds a single-cell commit takes, and the step the writers of a
    /// shard took turns at. Sixteen writers of sixteen cubes committed less
    /// than half of what one did alone.)
    fn write_payload(&self, inner: parking_lot::MutexGuard<'_, Inner>, lsn: u64, parts: &[&[u8]]) -> Result<u64> {
        let epoch = self.take_payload(inner, parts, false)?;
        self.flush_to(lsn, epoch)?;
        Ok(lsn)
    }

    /// Puts a record among the pending ones (its LSN is the next); gives the
    /// epoch it was taken in.
    fn take_payload(&self, inner: parking_lot::MutexGuard<'_, Inner>, parts: &[&[u8]], aside: bool) -> Result<u64> {
        let mut hasher = crc32fast::Hasher::new();
        for p in parts {
            hasher.update(p);
        }
        self.take_payload_summed(inner, parts, hasher.finalize(), aside)
    }

    /// [`Self::take_payload`] with the payload's checksum given.
    fn take_payload_summed(
        &self,
        mut inner: parking_lot::MutexGuard<'_, Inner>,
        parts: &[&[u8]],
        crc: u32,
        aside: bool,
    ) -> Result<u64> {
        self.check()?;
        let len = u32::try_from(parts.iter().map(|p| p.len()).sum::<usize>())
            .ok()
            .filter(|l| *l <= MAX_RECORD)
            .ok_or_else(|| Error::Log("transaction too large for one log record".into()))?;
        inner.pending.reserve(8 + len as usize);
        inner.pending.extend(len.to_le_bytes());
        inner.pending.extend(crc.to_le_bytes());
        for p in parts {
            inner.pending.extend(*p);
        }
        if !aside {
            self.dependent_lsn.fetch_max(inner.next_lsn, Ordering::AcqRel);
        }
        inner.next_lsn += 1;
        Ok(self.epoch.load(Ordering::Acquire))
    }

    /// Returns once record `lsn`, taken in `epoch`, is in the file: one of
    /// the writers waiting writes the pending records for all of them.
    fn flush_to(&self, lsn: u64, epoch: u64) -> Result<()> {
        // A write under way takes a few microseconds, less than going to
        // sleep and being woken does: looked for first. (The record is in
        // the file if it was written with no write having failed before
        // that: in this order.)
        let began = std::time::Instant::now();
        for i in 1u32.. {
            if !self.flush_busy.load(Ordering::Relaxed) {
                break;
            }
            if self.flushed_lsn.load(Ordering::Acquire) >= lsn && self.epoch.load(Ordering::Acquire) == epoch {
                return Ok(());
            }
            std::hint::spin_loop();
            if i % FLUSH_SPINS == 0 && began.elapsed() > FLUSH_SPIN_TIME {
                break;
            }
        }
        loop {
            {
                let mut flushing = self.flushing.lock();
                loop {
                    if self.epoch.load(Ordering::Acquire) != epoch {
                        // A write failed since the record was taken. The
                        // record was in the file before it, or it was part
                        // of that write or behind it: then it is not in the
                        // file, and nothing of it stays.
                        return match lsn < self.lost_from.lock()[epoch as usize] {
                            true => Ok(()),
                            false => {
                                Err(Error::Log("write failed: a write to the transaction log before it failed".into()))
                            }
                        };
                    }
                    if self.flushed_lsn.load(Ordering::Acquire) >= lsn {
                        return Ok(());
                    }
                    if !*flushing {
                        break;
                    }
                    self.flushed.wait(&mut flushing);
                }
                *flushing = true;
                self.flush_busy.store(true, Ordering::Relaxed);
            }
            let result = {
                let mut segment = self.file.lock();
                let result = self.flush_pending(&mut segment);
                // The records taken while that write went on are written by
                // this writer too, a few writes more: their writers, spinning
                // meanwhile, find them in the file without one of them being
                // woken to write them. (Each write was handed to a writer that
                // slept and was woken: twelve writers of a cube each, of one
                // database, committed 1.5 times what one did, against 4.4 on
                // databases of their own.)
                // (This writer's record was in the first: a later write that
                // fails is its own writers' to be told of, as they are.)
                for _ in 1..FLUSH_ROUNDS {
                    if result.is_err() || self.inner.lock().pending.is_empty() {
                        break;
                    }
                    if self.flush_pending(&mut segment).is_err() {
                        break;
                    }
                }
                result
            };
            let mut flushing = self.flushing.lock();
            *flushing = false;
            self.flush_busy.store(false, Ordering::Relaxed);
            self.flushed.notify_all();
            drop(flushing);
            result?;
        }
    }

    /// Writes the pending records to the file, as one write. If it fails,
    /// none of them is in the file, and neither they nor the records taken
    /// since stay: their LSNs are the next ones again.
    fn flush_pending(&self, segment: &mut Segment) -> Result<()> {
        let (batch, last) = {
            let mut inner = self.inner.lock();
            if inner.pending.is_empty() {
                return Ok(());
            }
            let spare = std::mem::take(&mut segment.spare);
            (std::mem::replace(&mut inner.pending, spare), inner.next_lsn - 1)
        };
        let first = self.flushed_lsn.load(Ordering::Acquire) + 1;
        // (A segment is closed between writes, not inside one: the records
        // of one write are in the file together or not at all.)
        let rolled = if segment.len > HEADER_LEN && segment.len + batch.len() as u64 > self.segment_bytes {
            self.roll(segment, first)
        } else {
            Ok(())
        };
        let res = rolled.and_then(|()| {
            // To the file (not yet to disk: see `wait_durable`).
            #[cfg(not(test))]
            let written = segment.file.write_all(&batch);
            // (In tests, a write that fails midway when asked for.)
            #[cfg(test)]
            let written = match self.fail_write.swap(false, Ordering::Relaxed) {
                true => segment
                    .file
                    .write_all(&batch[..batch.len() / 2])
                    .and_then(|()| Err(std::io::Error::other("no space left (test)"))),
                false => segment.file.write_all(&batch),
            };
            written.map_err(|e| {
                // Part of the write may be in the file (robustness X2): the
                // file is cut back to its last whole record; if that fails,
                // the log takes no more records.
                tracing::error!(error = %e, lsn = first, "transaction log write failed");
                match self.undo_write(segment) {
                    Ok(()) => Error::Log(format!("write failed: {e}")),
                    Err(undo) => self.fail(format!("write failed ({e}) and could not be undone ({undo})")),
                }
            })
        });
        let len = batch.len() as u64;
        segment.spare = batch;
        segment.spare.clear();
        match res {
            Ok(()) => {
                segment.len += len;
                self.bytes_since_checkpoint.fetch_add(len, Ordering::Relaxed);
                self.flushed_lsn.store(last, Ordering::Release);
                self.written_lsn.store(last, Ordering::SeqCst);
                self.wake_gatherer(last);
                Ok(())
            }
            Err(e) => {
                // The records of this write and those taken since are let
                // go of (their writers are told: see `flush_to`).
                let mut inner = self.inner.lock();
                inner.pending.clear();
                inner.next_lsn = first;
                self.lost_from.lock().push(first);
                self.epoch.fetch_add(1, Ordering::AcqRel);
                Err(e)
            }
        }
    }

    /// Wakes the writer about to sync when it waits for records up to
    /// `last` at most (see `gather`), `written_lsn` stored before.
    fn wake_gatherer(&self, last: u64) {
        let until = self.gather_until.load(Ordering::SeqCst);
        if until != 0 && last >= until {
            let _held = self.gather_lock.lock();
            self.gathered.notify_one();
        }
    }

    /// Cuts the segment back to its last whole record, on disk.
    fn undo_write(&self, segment: &mut Segment) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom};
        segment.file.set_len(segment.len)?;
        segment.file.seek(SeekFrom::Start(segment.len))?;
        segment.file.sync_all()
    }

    /// The log takes no more records (see `failed`); the error to return.
    fn fail(&self, why: String) -> Error {
        tracing::error!(reason = %why, "the transaction log takes no more records until the server restarts");
        let mut failed = self.failed.lock();
        let why = failed.get_or_insert(why).clone();
        Error::Log(format!("the transaction log takes no more records until the server restarts: {why}"))
    }

    /// Whether the log still takes records.
    fn check(&self) -> Result<()> {
        match self.failed.lock().as_ref() {
            None => Ok(()),
            Some(why) => {
                Err(Error::Log(format!("the transaction log takes no more records until the server restarts: {why}")))
            }
        }
    }

    /// Closes the segment (every record in the file) and starts one at
    /// `first_lsn`.
    fn roll(&self, segment: &mut Segment, first_lsn: u64) -> Result<()> {
        self.check()?;
        segment.file.sync_all().map_err(|e| self.fail(format!("sync failed: {e}")))?;
        // The closed segment is on disk, and with it every record so far.
        self.durable_lsn.fetch_max(self.flushed_lsn.load(Ordering::Acquire), Ordering::AcqRel);
        let (file, handle) = create_segment(&self.dir, first_lsn)?;
        segment.file = file;
        segment.handle = handle;
        segment.len = HEADER_LEN;
        Ok(())
    }

    /// Continues the log at `next` (after a consensus snapshot replaced the
    /// state up to `next - 1`). Older segments are deleted by the next
    /// checkpoint.
    pub fn restart_at(&self, next: u64) -> Result<()> {
        let mut segment = self.file.lock();
        self.flush_pending(&mut segment)?;
        self.roll(&mut segment, next)?;
        let mut inner = self.inner.lock();
        inner.next_lsn = next;
        self.flushed_lsn.store(next - 1, Ordering::Release);
        self.written_lsn.store(next - 1, Ordering::SeqCst);
        // (A writer about to sync that waits for records the restart moved
        // the log past slept out its whole wait.)
        self.wake_gatherer(next - 1);
        Ok(())
    }

    /// Starts a new segment at the next LSN (used by checkpoints so older
    /// segments become deletable). Returns the new segment's first LSN.
    pub fn rotate(&self) -> Result<u64> {
        let mut segment = self.file.lock();
        self.flush_pending(&mut segment)?;
        let next = self.flushed_lsn.load(Ordering::Acquire) + 1;
        self.roll(&mut segment, next)?;
        self.bytes_since_checkpoint.store(0, Ordering::Relaxed);
        Ok(next)
    }

    /// Deletes segments that start before `first_needed_lsn`'s segment.
    pub fn delete_segments_before(&self, first_needed_lsn: u64) -> Result<()> {
        for (lsn, path) in list_segments(&self.dir)? {
            if lsn < first_needed_lsn {
                fs::remove_file(&path)?;
            }
        }
        Ok(())
    }
}

/// Writes operations to a file of their own in frames (length, checksum,
/// operations), as the log frames its records: the cell writes of a
/// transaction too large for one record (see `Op::SpilledCells`).
pub(crate) struct FrameWriter {
    file: BufWriter<File>,
    path: PathBuf,
}

impl FrameWriter {
    pub(crate) fn create(path: &Path) -> Result<FrameWriter> {
        Ok(FrameWriter { file: BufWriter::with_capacity(1 << 20, File::create(path)?), path: path.to_path_buf() })
    }

    pub(crate) fn push(&mut self, ops: &[Op]) -> Result<()> {
        let mut payload = Vec::new();
        ciborium::into_writer(&ops, &mut payload).map_err(|e| Error::Log(format!("encode: {e}")))?;
        let len = u32::try_from(payload.len())
            .ok()
            .filter(|l| *l <= MAX_RECORD)
            .ok_or_else(|| Error::Log("frame too large".into()))?;
        self.file.write_all(&len.to_le_bytes())?;
        self.file.write_all(&crc32fast::hash(&payload).to_le_bytes())?;
        self.file.write_all(&payload)?;
        Ok(())
    }

    /// Everything written is in the file (and on disk, with `sync`).
    pub(crate) fn finish(mut self, sync: bool) -> Result<()> {
        self.file.flush()?;
        if sync {
            self.file.get_ref().sync_all()?;
            // (And its name: the record that names the file is next.)
            if let Some(dir) = self.path.parent() {
                sync_dir(dir);
            }
        }
        Ok(())
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// Reads a file of frames (see [`FrameWriter`]), every one of which has to
/// be whole: the file was complete before anything referred to it.
pub(crate) fn read_frames(path: &Path, mut each: impl FnMut(Vec<Op>) -> Result<()>) -> Result<()> {
    let damaged = |why: &str| Error::Log(format!("{}: {why}", path.display()));
    let mut reader = BufReader::with_capacity(1 << 20, File::open(path).map_err(|e| damaged(&e.to_string()))?);
    let mut buf = Vec::new();
    loop {
        let mut frame = [0u8; 8];
        match read_full(&mut reader, &mut frame)? {
            0 => return Ok(()),
            8 => {}
            _ => return Err(damaged("torn frame header")),
        }
        let len = u32::from_le_bytes(frame[0..4].try_into().unwrap());
        let crc = u32::from_le_bytes(frame[4..8].try_into().unwrap());
        if len > MAX_RECORD {
            return Err(damaged("frame too large"));
        }
        buf.resize(len as usize, 0);
        reader.read_exact(&mut buf).map_err(|_| damaged("truncated frame"))?;
        if crc32fast::hash(&buf) != crc {
            return Err(damaged("checksum mismatch"));
        }
        each(ciborium::from_reader(&buf[..]).map_err(|e| damaged(&format!("decode: {e}")))?)?;
    }
}

/// Streams all intact records from the log directory with `lsn > after`.
/// A torn or corrupt tail of the *last* segment is truncated; corruption in
/// an earlier segment is reported as an error. Returns the last LSN seen.
pub fn replay(dir: &Path, after: u64, mut apply: impl FnMut(LogRecord) -> Result<()>) -> Result<u64> {
    let mut reader = LogReader::open(dir, after)?;
    while let Some(record) = reader.next_record()? {
        apply(record)?;
    }
    Ok(reader.last_lsn())
}

/// Pull-based reader over a log directory (used to merge several logs
/// during recovery). Same damage handling as [`replay`].
pub struct LogReader {
    segments: std::collections::VecDeque<(PathBuf, bool)>,
    current: Option<SegmentReader>,
    last: u64,
    /// Live reading: stop after this LSN.
    upto: Option<u64>,
    /// Recovery from nothing: the log must start at LSN 1 (see
    /// [`Self::from_the_start`]).
    strict: bool,
    /// Live reading: a segment was passed over that a checkpoint had
    /// taken, so the next record does not follow the last one read.
    after_a_gap: bool,
}

struct SegmentReader {
    path: PathBuf,
    is_last: bool,
    /// Of a log that is being written: its end is where the writer is, and
    /// a record not whole yet is not damage (see `next_frame`).
    live: bool,
    file_len: u64,
    reader: BufReader<File>,
    offset: u64,
    buf: Vec<u8>,
}

impl LogReader {
    pub fn open(dir: &Path, after: u64) -> Result<LogReader> {
        let mut segments = list_segments(dir)?;
        // The last segment is the last one that holds anything, not the
        // last by name: a snapshot install that did not get to its
        // checkpoint leaves an empty segment named after an LSN the log has
        // yet to reach, and with that one taken for the last, the torn tail
        // of the segment being written was damage in an earlier one, and
        // the database did not open (robustness X7). Empty segments after
        // it hold no records and are not read.
        let holds = |p: &PathBuf| fs::metadata(p).is_ok_and(|m| m.len() > HEADER_LEN);
        if let Some(last) = segments.iter().rposition(|(_, p)| holds(p)) {
            for (first, path) in segments.drain(last + 1..) {
                tracing::warn!(path = %path.display(), first_lsn = first, "an empty log segment after the last record: not read");
            }
        }
        let count = segments.len();
        let segments = segments.into_iter().enumerate().map(|(i, (_, p))| (p, i + 1 == count)).collect();
        Ok(LogReader { segments, current: None, last: after, upto: None, strict: false, after_a_gap: false })
    }

    /// Reads a log that is still being written, up to record `upto`
    /// (committed records only). Never modifies files.
    pub fn open_live(dir: &Path, after: u64, upto: u64) -> Result<LogReader> {
        let segments = list_segments(dir)?;
        // Only segments that can hold records after `after` are needed.
        let start = segments.iter().rposition(|(first, _)| *first <= after + 1).unwrap_or(0);
        let segments = segments.into_iter().skip(start).map(|(_, p)| (p, false)).collect();
        Ok(LogReader { segments, current: None, last: after, upto: Some(upto), strict: false, after_a_gap: false })
    }

    /// Reads one segment of a log that is still being written, up to record
    /// `upto`, whatever its first record is. A segment that is gone (a
    /// checkpoint took it meanwhile) or only now being made gives no
    /// record. Never modifies files.
    pub fn open_segment_live(segment: &Path, upto: u64) -> LogReader {
        LogReader {
            segments: std::iter::once((segment.to_path_buf(), false)).collect(),
            current: None,
            last: 0,
            upto: Some(upto),
            strict: false,
            after_a_gap: false,
        }
    }

    /// Reading to recover: from nothing (no checkpoint before it) the log
    /// must start at LSN 1. One that starts later lost its beginning with a
    /// checkpoint that is no longer there, and replaying the rest onto an
    /// empty model would open a database that is missing its data
    /// (robustness X1).
    pub fn from_the_start(mut self) -> Self {
        self.strict = true;
        self
    }

    /// LSN of the last record returned (or the starting point).
    pub fn last_lsn(&self) -> u64 {
        self.last
    }

    pub fn next_record(&mut self) -> Result<Option<LogRecord>> {
        if self.upto.is_some_and(|u| self.last >= u) {
            return Ok(None);
        }
        loop {
            if self.current.is_none() {
                let Some((path, is_last)) = self.segments.pop_front() else { return Ok(None) };
                if self.upto.is_none() {
                    self.current = SegmentReader::open(path, is_last)?;
                    continue;
                }
                // A log that is being written, read beside its checkpoints:
                // a segment that is gone since the segments were listed was
                // taken by one (what it held is in no log any more, and the
                // records after it do not follow those before it); one whose
                // header is not whole yet is only now being made, and one
                // that is refused is, on Windows, being deleted. The last
                // two are looked at again for a moment. (Each was an error
                // to whoever read the changes then.)
                let mut tries = 0;
                self.current = loop {
                    let failed = match SegmentReader::open(path.clone(), is_last) {
                        Ok(segment) => {
                            break segment.map(|mut s| {
                                s.live = true;
                                s
                            })
                        }
                        Err(e) => e,
                    };
                    if fs::metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                        self.after_a_gap = true;
                        break None;
                    }
                    tries += 1;
                    if tries > 100 {
                        return Err(failed);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                };
                continue;
            }
            let seg = self.current.as_mut().expect("checked");
            match seg.next_frame()? {
                None => self.current = None,
                Some(record) => {
                    if record.lsn <= self.last {
                        continue; // already covered by a checkpoint
                    }
                    if record.lsn != self.last + 1 && self.last == 0 && self.strict {
                        return Err(Error::Log(format!(
                            "{}: the log starts at LSN {} with no checkpoint before it: the checkpoint that held what came first is missing. The database is not opened; restore the data folder from a backup",
                            seg.path.display(),
                            record.lsn
                        )));
                    }
                    if record.lsn != self.last + 1 && self.last != 0 && !std::mem::take(&mut self.after_a_gap) {
                        return Err(Error::Log(format!(
                            "{}: LSN gap, expected {} got {}",
                            seg.path.display(),
                            self.last + 1,
                            record.lsn
                        )));
                    }
                    self.last = record.lsn;
                    return Ok(Some(record));
                }
            }
        }
    }
}

impl SegmentReader {
    fn open(path: PathBuf, is_last: bool) -> Result<Option<SegmentReader>> {
        let file = OpenOptions::new().read(true).write(true).open(&path)?;
        let file_len = file.metadata()?.len();
        let mut reader = BufReader::with_capacity(256 * 1024, file);
        let mut header = [0u8; HEADER_LEN as usize];
        if file_len < HEADER_LEN || reader.read_exact(&mut header).is_err() || &header[..8] != MAGIC {
            if is_last {
                tracing::warn!(path = %path.display(), "ignoring incomplete log segment header");
                return Ok(None);
            }
            return Err(Error::Log(format!("{}: bad segment header", path.display())));
        }
        let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
        if version != VERSION {
            let why = crate::checkpoint::another_version("log", version, VERSION);
            return Err(Error::Log(format!("{}: {why}", path.display())));
        }
        Ok(Some(SegmentReader { path, is_last, live: false, file_len, reader, offset: HEADER_LEN, buf: Vec::new() }))
    }

    fn next_frame(&mut self) -> Result<Option<LogRecord>> {
        let mut frame = [0u8; 8];
        match read_full(&mut self.reader, &mut frame)? {
            0 => return Ok(None),
            8 => {}
            // (Being written: the reader ends where the writer is.)
            _ if self.live => return Ok(None),
            _ => {
                truncate_tail(&self.path, self.is_last, self.offset, "torn frame header", false)?;
                return Ok(None);
            }
        }
        let len = u32::from_le_bytes(frame[0..4].try_into().unwrap());
        let crc = u32::from_le_bytes(frame[4..8].try_into().unwrap());
        // A log that is being written has grown since it was opened, and its
        // last record may be on its way into the file: one that is not
        // all there yet ends the read, as the end of the file does. (A
        // record's number is given before the record is in the file, so a
        // reader up to the last number met half a record: an error of a
        // truncated record to whoever read the changes then.)
        if self.live && len <= MAX_RECORD && self.offset + 8 + len as u64 > self.file_len {
            self.file_len = fs::metadata(&self.path)?.len();
            if self.offset + 8 + len as u64 > self.file_len {
                return Ok(None);
            }
        }
        if len > MAX_RECORD || self.offset + 8 + len as u64 > self.file_len {
            truncate_tail(&self.path, self.is_last, self.offset, "truncated record", len > MAX_RECORD)?;
            return Ok(None);
        }
        self.buf.resize(len as usize, 0);
        self.reader.read_exact(&mut self.buf)?;
        if crc32fast::hash(&self.buf) != crc {
            truncate_tail(&self.path, self.is_last, self.offset, "checksum mismatch", true)?;
            return Ok(None);
        }
        let record: LogRecord = ciborium::from_reader(&self.buf[..])
            .map_err(|e| Error::Log(format!("{}: decode at {}: {e}", self.path.display(), self.offset)))?;
        self.offset += 8 + len as u64;
        // (The bytes of a large record are not kept beside the record
        // while it is used, nor for the records after it.)
        if self.buf.capacity() > READ_KEPT {
            self.buf = Vec::new();
        }
        Ok(Some(record))
    }
}
/// Renames `from` over `to`. On Windows a file another program has open
/// (a virus scanner or a backup agent, right after it was written) can be
/// neither renamed nor replaced while it is held: tried again for a second
/// (robustness D4).
pub fn rename_over(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::rename(from, to) {
            // (Access denied, a sharing or a lock violation.)
            Err(e) if cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33)) && tries < 40 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            done => return done,
        }
    }
}

/// Makes a directory's entries durable (a file created or renamed in it).
#[cfg(unix)]
pub(crate) fn sync_dir(dir: &Path) {
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
}

// (Windows keeps a file's name with the file; a directory cannot be synced.)
#[cfg(not(unix))]
pub(crate) fn sync_dir(_dir: &Path) {}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// Bytes after a damaged frame gone through for a whole one.
const DAMAGE_SCAN_BYTES: u64 = 256 << 20;

/// Where a whole frame starts after `from` in a file of frames (a length,
/// a checksum, a payload): one whose length fits the file, whose checksum
/// matches and whose payload `whole` takes for a record. `None` when
/// there is none in the bytes gone through.
///
/// A write cut short by a crash leaves nothing whole after it. Whole
/// records after a bad frame mean the file is damaged in its middle, and
/// cutting it there would drop records that were acknowledged.
pub fn frame_after(path: &Path, from: u64, whole: impl Fn(&[u8]) -> bool) -> std::io::Result<Option<u64>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    if from + 1 >= len {
        return Ok(None);
    }
    f.seek(SeekFrom::Start(from + 1))?;
    let mut tail = Vec::new();
    f.take(DAMAGE_SCAN_BYTES).read_to_end(&mut tail)?;
    // (Bytes that happen to read as a length that fits are checked as a
    // frame, which is its length to hash: within a bound, so that a long
    // tail of such bytes does not hold the start up.)
    let mut hashed = 0usize;
    let most = tail.len().saturating_mul(8).saturating_add(64 << 20);
    for at in 0..tail.len().saturating_sub(8) {
        let n = u32::from_le_bytes(tail[at..at + 4].try_into().unwrap()) as usize;
        if n == 0 || n > MAX_RECORD as usize || at + 8 + n > tail.len() {
            continue;
        }
        hashed += n;
        if hashed > most {
            return Ok(None);
        }
        let crc = u32::from_le_bytes(tail[at + 4..at + 8].try_into().unwrap());
        let payload = &tail[at + 8..at + 8 + n];
        if crc32fast::hash(payload) == crc && whole(payload) {
            return Ok(Some(from + 1 + at as u64));
        }
    }
    Ok(None)
}

/// Cuts the last segment back to `offset`, where a frame is not whole:
/// the tail of a write a crash cut short. Not when whole records follow
/// (the damage is in the middle: the log is refused as it is, robustness
/// X6). `damaged`: the frame is all there and wrong, not merely short; what
/// is cut is kept beside the segment, as `<segment>.damaged`.
fn truncate_tail(path: &Path, is_last: bool, offset: u64, why: &str, damaged: bool) -> Result<()> {
    if !is_last {
        return Err(Error::Log(format!("{}: {why} at offset {offset}", path.display())));
    }
    let later = frame_after(path, offset, |payload| ciborium::from_reader::<LogRecord, _>(payload).is_ok())?;
    if let Some(later) = later {
        return Err(Error::Log(format!(
            "{}: {why} at offset {offset}, and whole records after it (from offset {later}): the log is damaged in its middle, not cut short at its end. The database is not opened and the file is left as it is; restore the data folder from a backup or a replica",
            path.display()
        )));
    }
    if damaged {
        let aside = PathBuf::from(format!("{}.damaged", path.display()));
        let kept = (|| -> std::io::Result<u64> {
            let mut from = File::open(path)?;
            from.seek(SeekFrom::Start(offset))?;
            let mut to = File::create(&aside)?;
            let n = std::io::copy(&mut from, &mut to)?;
            to.sync_all()?;
            Ok(n)
        })();
        match kept {
            Ok(bytes) => tracing::warn!(path = %aside.display(), bytes, "the damaged log tail is kept aside"),
            Err(e) => {
                tracing::warn!(path = %aside.display(), error = %e, "the damaged log tail could not be kept aside")
            }
        }
    }
    tracing::warn!(path = %path.display(), offset, reason = why, "truncating damaged log tail");
    let mut f = OpenOptions::new().write(true).open(path)?;
    f.set_len(offset)?;
    f.seek(SeekFrom::End(0))?;
    f.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A log read while it is written ends where the writer is: a record
    /// that is on its way into the file (its header there and half of it,
    /// or half its header) is the end of what is read, not damage, and the
    /// file is left as it is. Read to recover, the same file is cut back.
    /// (A record's number is given before the record is in the file: a
    /// reader up to the last number met half a record and answered an
    /// error of a truncated record.)
    #[test]
    fn a_record_in_the_making_ends_a_live_read() {
        for cut in [3usize, 8, 20] {
            let dir = tempfile::tempdir().unwrap();
            let wal = Wal::open(dir.path(), 1, SyncMode::Never, 1 << 20).unwrap();
            for name in ["a", "b", "c"] {
                wal.append_deferred(&[op(name)], 0).unwrap();
            }
            drop(wal);
            let (_, segment) = list_segments(dir.path()).unwrap().pop().unwrap();
            let whole = fs::read(&segment).unwrap();
            // The first record again, as far as `cut` bytes of it.
            let again = &whole[HEADER_LEN as usize..];
            assert!(again.len() > 60, "{}", again.len());
            let mut file = OpenOptions::new().append(true).open(&segment).unwrap();
            file.write_all(&again[..cut]).unwrap();
            drop(file);
            let mut live = LogReader::open_live(dir.path(), 0, 4).unwrap();
            let mut seen = Vec::new();
            while let Some(record) = live.next_record().unwrap() {
                seen.push(record.lsn);
            }
            assert_eq!(seen, [1, 2, 3], "cut at {cut}");
            let mut one = LogReader::open_segment_live(&segment, 4);
            assert_eq!(std::iter::from_fn(|| one.next_record().unwrap()).count(), 3);
            assert_eq!(fs::metadata(&segment).unwrap().len(), (whole.len() + cut) as u64, "left as it is");
            // To recover, the half record is cut off.
            let mut recovering = LogReader::open(dir.path(), 0).unwrap();
            assert_eq!(std::iter::from_fn(|| recovering.next_record().unwrap()).count(), 3);
            assert_eq!(fs::metadata(&segment).unwrap().len(), whole.len() as u64);
        }
    }

    /// A record whose write failed midway is not in the log, not later and
    /// not under the LSN the next record takes: what reached the file is cut
    /// off and what was buffered is dropped (robustness X2).
    #[test]
    fn a_failed_write_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Never, 1 << 20).unwrap();
        assert_eq!(wal.append_deferred(&[op("a")], 0).unwrap(), 1);
        wal.fail_write.store(true, Ordering::Relaxed);
        assert!(wal.append_deferred(&[op("lost")], 0).is_err());
        assert_eq!(wal.append_deferred(&[op("b")], 0).unwrap(), 2);
        drop(wal);
        let mut seen = Vec::new();
        replay(dir.path(), 0, |r| {
            seen.push(r);
            Ok(())
        })
        .unwrap();
        let names: Vec<(u64, String)> = seen
            .iter()
            .map(|r| match &r.ops[0] {
                Op::CreateDimension { name } => (r.lsn, name.clone()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(names, [(1, "a".to_string()), (2, "b".to_string())]);
    }

    /// The writer about to sync sleeps while it waits for the others, and
    /// the write that brings the last of the records it waits for wakes it
    /// (it spun on `yield_now` for the whole wait); with nobody coming, it
    /// gives up when the wait is over.
    #[test]
    fn a_sync_waiting_for_writers_is_woken_by_their_write() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Always, 16 * 1024).unwrap();
        let long = std::time::Duration::from_secs(20);
        std::thread::scope(|s| {
            let waiting = s.spawn(|| {
                let began = std::time::Instant::now();
                (wal.wait_written(0, 3, long), began.elapsed())
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            for name in ["a", "b", "c"] {
                wal.append_deferred(&[op(name)], 0).unwrap();
            }
            let (written, took) = waiting.join().unwrap();
            assert_eq!(written, 3);
            assert!(took < std::time::Duration::from_secs(5), "{took:?}");
        });
        // Nobody: back when the wait is over, with what there is.
        let began = std::time::Instant::now();
        assert_eq!(wal.wait_written(3, 2, std::time::Duration::from_millis(30)), 0);
        assert!(began.elapsed() >= std::time::Duration::from_millis(30));
        assert_eq!(wal.gather_until.load(Ordering::SeqCst), 0);
    }

    /// A restart of the log past the records a writer about to sync waits
    /// for wakes it (it slept out its whole wait).
    #[test]
    fn a_sync_waiting_for_writers_is_woken_by_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Always, 16 * 1024).unwrap();
        let long = std::time::Duration::from_secs(20);
        std::thread::scope(|s| {
            let waiting = s.spawn(|| {
                let began = std::time::Instant::now();
                (wal.wait_written(0, 3, long), began.elapsed())
            });
            while wal.gather_until.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            wal.restart_at(11).unwrap();
            let (written, took) = waiting.join().unwrap();
            assert_eq!(written, 10);
            assert!(took < std::time::Duration::from_secs(5), "{took:?}");
        });
    }

    /// Writers share the writes to the file. Where one fails, every record
    /// that was part of it or taken behind it is refused, and the log holds
    /// exactly the records whose writers were told they are in it, under
    /// LSNs without a gap, each LSN the one its writer was given.
    #[test]
    fn a_failed_write_refuses_all_it_held_and_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Never, 16 * 1024).unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let mut kept: Vec<(u64, String)> = std::thread::scope(|s| {
            let writers: Vec<_> = (0..8)
                .map(|w| {
                    let (wal, stop) = (&wal, &stop);
                    s.spawn(move || {
                        let (mut kept, mut refused) = (Vec::new(), 0u32);
                        for i in 0..400 {
                            let name = format!("w{w}-{i}");
                            match wal.append_deferred(&[op(&name)], 0) {
                                Ok(lsn) => kept.push((lsn, name)),
                                Err(_) => refused += 1,
                            }
                        }
                        stop.store(true, Ordering::Relaxed);
                        (kept, refused)
                    })
                })
                .collect();
            // (A write fails, then some twenty records go through.)
            while !stop.load(Ordering::Relaxed) {
                wal.fail_write.store(true, Ordering::Relaxed);
                let from = wal.last_lsn();
                while !stop.load(Ordering::Relaxed)
                    && (wal.fail_write.load(Ordering::Relaxed) || wal.last_lsn() < from + 20)
                {
                    std::thread::yield_now();
                }
            }
            wal.fail_write.store(false, Ordering::Relaxed);
            let mut all = Vec::new();
            let mut refused = 0;
            for w in writers {
                let (kept, r) = w.join().unwrap();
                all.extend(kept);
                refused += r;
            }
            assert!(refused > 0, "no write failed");
            all
        });
        kept.sort();
        assert!(!kept.is_empty());
        assert_eq!(wal.last_lsn(), kept.len() as u64);
        drop(wal);
        let mut seen = Vec::new();
        replay(dir.path(), 0, |r| {
            match &r.ops[0] {
                Op::CreateDimension { name } => seen.push((r.lsn, name.clone())),
                other => panic!("{other:?}"),
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, kept);
        assert!(seen.iter().enumerate().all(|(i, (lsn, _))| *lsn == i as u64 + 1));
    }

    /// After a sync failed, the log takes nothing more: a retried sync may
    /// report pages the system already dropped as on disk.
    #[test]
    fn a_failed_log_takes_no_more_records() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Always, 1 << 20).unwrap();
        wal.append_deferred(&[op("a")], 0).unwrap();
        let e = wal.fail("sync failed: test".into());
        assert!(e.to_string().contains("no more records"));
        assert!(wal.append_deferred(&[op("b")], 0).is_err());
        assert!(wal.wait_durable(5).is_err());
        assert!(wal.rotate().is_err());
    }

    fn op(n: &str) -> Op {
        Op::CreateDimension { name: n.into() }
    }

    /// A record of several users' operations says whose each is, as runs;
    /// read back, each operation has its user, and a record of one user
    /// says so once, as before.
    #[test]
    fn a_record_of_several_users_names_each_operations_user() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Always, 1 << 20).unwrap();
        let record = |lsn: u64, user: Option<&str>, users: Vec<(u32, Option<String>)>| LogRecord {
            lsn,
            timestamp_us: 5,
            ops: vec![op("a"), op("b"), op("c"), op("d")],
            catalog_lsn: 0,
            user: user.map(str::to_string),
            users,
            depends: None,
        };
        let runs = vec![(1, Some("ana".to_string())), (2, None), (1, Some("bo".to_string()))];
        wal.append_record(&record(1, None, runs.clone())).unwrap();
        wal.append_record(&record(2, Some("cy"), Vec::new())).unwrap();
        // (Who the writing thread acts for is not put over a record that
        // names its users itself.)
        crate::audit::act_as("the applier", || wal.append_record(&record(3, None, runs.clone()))).unwrap();
        drop(wal);
        let mut seen = Vec::new();
        replay(dir.path(), 0, |r| {
            seen.push(r);
            Ok(())
        })
        .unwrap();
        let whose =
            |r: &LogRecord| -> Vec<Option<String>> { (0..5).map(|i| r.user_of(i).map(str::to_string)).collect() };
        let ana_bo = vec![Some("ana".to_string()), None, None, Some("bo".to_string()), None];
        assert_eq!((seen[0].user.as_deref(), &seen[0].users), (None, &runs));
        assert_eq!(whose(&seen[0]), ana_bo);
        assert_eq!((seen[1].user.as_deref(), seen[1].users.len()), (Some("cy"), 0));
        assert_eq!(whose(&seen[1]), vec![Some("cy".to_string()); 5]);
        assert_eq!((seen[2].user.as_deref(), whose(&seen[2])), (None, ana_bo));
    }

    /// A record names the user its writer acted for, encoded whole or
    /// ahead, short names and long; a record of no user names none
    /// (security R2).
    #[test]
    fn records_name_their_user() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Always, 1 << 20).unwrap();
        let long = "u".repeat(300);
        wal.append_deferred(&[op("a")], 0).unwrap();
        crate::audit::act_as("rowan", || wal.append_deferred(&[op("b")], 0)).unwrap();
        crate::audit::act_as("rowan", || wal.append_encoded(&Wal::encode_ops(&[op("c")][..]).unwrap(), 7)).unwrap();
        crate::audit::act_as(&long, || wal.append_encoded(&Wal::encode_ops(&[op("d")][..]).unwrap(), 0)).unwrap();
        wal.append_encoded(&Wal::encode_ops(&[op("e")][..]).unwrap(), 0).unwrap();
        drop(wal);
        let mut seen = Vec::new();
        replay(dir.path(), 0, |r| {
            seen.push(r);
            Ok(())
        })
        .unwrap();
        let users: Vec<Option<&str>> = seen.iter().map(|r| r.user.as_deref()).collect();
        assert_eq!(users, [None, Some("rowan"), Some("rowan"), Some(long.as_str()), None]);
        assert_eq!(seen[2].catalog_lsn, 7);
    }

    /// Operations encoded ahead of their record read back as those of a
    /// record encoded whole, with positions and catalog positions of every
    /// size the record's integers take.
    #[test]
    fn records_of_operations_encoded_ahead_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Always, 1 << 20).unwrap();
        let catalogs = [0u64, 23, 24, 255, 256, 65_535, 65_536, u32::MAX as u64, u32::MAX as u64 + 1];
        for (i, c) in catalogs.iter().enumerate() {
            let ops = [op(&format!("d{i}")), op("e")];
            if i % 2 == 0 {
                wal.append_encoded(&Wal::encode_ops(&ops[..]).unwrap(), *c).unwrap();
            } else {
                wal.append_deferred(&ops, *c).unwrap();
            }
        }
        drop(wal);
        let mut seen = Vec::new();
        replay(dir.path(), 0, |r| {
            seen.push(r);
            Ok(())
        })
        .unwrap();
        assert_eq!(seen.len(), catalogs.len());
        for (i, (r, c)) in seen.iter().zip(catalogs).enumerate() {
            assert_eq!((r.lsn, r.catalog_lsn, r.ops.len()), (i as u64 + 1, c, 2));
            assert!(matches!(&r.ops[0], Op::CreateDimension { name } if *name == format!("d{i}")));
        }
        let mut b = Vec::new();
        for v in [0u64, 23, 24, 255, 256, 65_535, 65_536, u32::MAX as u64, u64::MAX] {
            b.clear();
            cbor_uint(&mut b, v);
            let mut expected = Vec::new();
            ciborium::into_writer(&v, &mut expected).unwrap();
            assert_eq!(b, expected, "{v}");
        }
    }

    #[test]
    fn append_and_replay() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Always, 1 << 20).unwrap();
        assert_eq!(wal.append(&[op("a")]).unwrap(), 1);
        assert_eq!(wal.append(&[op("b"), op("c")]).unwrap(), 2);
        drop(wal);
        let mut seen = Vec::new();
        let last = replay(dir.path(), 0, |r| {
            seen.push(r);
            Ok(())
        })
        .unwrap();
        assert_eq!(last, 2);
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].ops.len(), 2);
    }

    /// A record whose operations' checksum was worked out before the log's
    /// lock (a large encoding) is read back like any other, beside small
    /// ones, with the user and the catalog position it names.
    #[test]
    fn large_records_summed_ahead_are_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Always, 1 << 24).unwrap();
        let big: Vec<Op> = (0..2000).map(|i| op(&format!("dimension-{i:05}"))).collect();
        let encoded = Wal::encode_ops(&big).unwrap();
        assert!(encoded.1.is_some(), "large enough to be summed ahead");
        assert_eq!(wal.append(&[op("a")]).unwrap(), 1);
        assert_eq!(crate::audit::act_as("rowan", || wal.append_encoded(&encoded, 1)).unwrap(), 2);
        assert_eq!(wal.append(&[op("b")]).unwrap(), 3);
        drop(wal);
        let mut seen = Vec::new();
        replay(dir.path(), 0, |r| {
            seen.push(r);
            Ok(())
        })
        .unwrap();
        assert_eq!(seen.len(), 3);
        assert_eq!((seen[1].ops.len(), seen[1].catalog_lsn, seen[1].user.as_deref()), (2000, 1, Some("rowan")));
        assert!(matches!(&seen[1].ops[1999], Op::CreateDimension { name } if name == "dimension-01999"));
    }

    /// Writers that wait for their records to be on disk share the syncs
    /// of the file; every record is there, in order, when the log is read
    /// back, across segments too.
    #[test]
    fn concurrent_appends_share_syncs() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Always, 16 * 1024).unwrap();
        let (threads, each) = (8u64, 200u64);
        std::thread::scope(|s| {
            for t in 0..threads {
                let wal = &wal;
                s.spawn(move || {
                    for i in 0..each {
                        // Written, then made durable as a second step.
                        let lsn = wal.append_deferred(&[op(&format!("t{t}-{i}"))], 0).unwrap();
                        wal.wait_durable(lsn).unwrap();
                        assert!(wal.durable_lsn.load(Ordering::Acquire) >= lsn);
                    }
                });
            }
        });
        let records = threads * each;
        assert_eq!(wal.last_lsn(), records);
        assert_eq!(wal.durable_lsn.load(Ordering::Acquire), records);
        assert!(wal.syncs() <= records, "{} syncs for {records} records", wal.syncs());
        assert!(list_segments(dir.path()).unwrap().len() > 1, "the log rolled over while written");
        // Nothing to wait for once it is on disk; other modes never wait.
        wal.wait_durable(records).unwrap();
        drop(wal);
        let mut seen = Vec::new();
        assert_eq!(
            replay(dir.path(), 0, |r| {
                seen.push(r.lsn);
                Ok(())
            })
            .unwrap(),
            records
        );
        assert_eq!(seen, (1..=records).collect::<Vec<_>>());
        let lazy = Wal::open(dir.path(), records + 1, SyncMode::Never, 1 << 20).unwrap();
        let lsn = lazy.append_deferred(&[op("z")], 0).unwrap();
        lazy.wait_durable(lsn).unwrap();
        assert_eq!(lazy.syncs(), 0);
    }

    /// A file renamed over one another program holds open for a moment (a
    /// scanner, a backup agent) is renamed once it is let go, not refused
    /// (robustness D4); over one nobody holds, at once.
    #[test]
    fn a_rename_waits_out_a_file_held_for_a_moment() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("vote.tmp"), dir.path().join("vote"));
        std::fs::write(&to, b"old").unwrap();
        std::fs::write(&from, b"new").unwrap();
        rename_over(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        // (Held without leave to delete or replace it, as such programs
        // hold files on Windows; elsewhere a held file is renamed over.)
        std::fs::write(&from, b"newer").unwrap();
        #[cfg(windows)]
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new().read(true).share_mode(1).open(&to).unwrap()
        };
        #[cfg(not(windows))]
        let held = File::open(&to).unwrap();
        #[cfg(windows)]
        assert!(std::fs::rename(&from, &to).is_err(), "a held file is renamed over: the test tells nothing");
        let began = std::time::Instant::now();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(held);
        });
        rename_over(&from, &to).unwrap();
        #[cfg(windows)]
        assert!(began.elapsed() >= std::time::Duration::from_millis(150), "{:?}", began.elapsed());
        let _ = began;
        holder.join().unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"newer");
        assert!(!from.exists());
    }

    /// A writer is told its record is in the file only once it is: whether
    /// it wrote the record itself, found it written by another as it looked
    /// a moment, or another wrote it in a round more after its own.
    #[test]
    fn a_record_reported_written_is_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Never, 1 << 20).unwrap();
        let (threads, each) = (12u64, 2000u64);
        std::thread::scope(|s| {
            for t in 0..threads {
                let wal = &wal;
                s.spawn(move || {
                    for i in 0..each {
                        let lsn = wal.append_deferred(&[op(&format!("t{t}-{i}"))], 0).unwrap();
                        let flushed = wal.flushed_lsn.load(Ordering::Acquire);
                        assert!(flushed >= lsn, "record {lsn} reported written, the file holds up to {flushed}");
                    }
                });
            }
        });
        let records = threads * each;
        assert_eq!(wal.flushed_lsn.load(Ordering::Acquire), records);
        drop(wal);
        let mut seen = Vec::new();
        replay(dir.path(), 0, |r| {
            seen.push(r.lsn);
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, (1..=records).collect::<Vec<_>>());
    }

    #[test]
    fn torn_tail_is_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Never, 1 << 20).unwrap();
        wal.append(&[op("a")]).unwrap();
        wal.append(&[op("b")]).unwrap();
        drop(wal);
        let (_, path) = list_segments(dir.path()).unwrap().pop().unwrap();
        let len = fs::metadata(&path).unwrap().len();
        OpenOptions::new().write(true).open(&path).unwrap().set_len(len - 3).unwrap();
        let mut n = 0;
        assert_eq!(
            replay(dir.path(), 0, |_| {
                n += 1;
                Ok(())
            })
            .unwrap(),
            1
        );
        assert_eq!(n, 1);
        // File was repaired: a second replay sees the same single record.
        assert_eq!(replay(dir.path(), 0, |_| Ok(())).unwrap(), 1);
    }

    /// A sync waits for the writers the last one showed, within half of
    /// what a sync takes; a lone writer's never, and not for a while after
    /// a wait that gathered nobody.
    #[test]
    fn a_sync_waits_for_others_only_where_there_are_some() {
        use std::time::Duration;
        let ms = Duration::from_millis;
        let mut g = Gathering::default();
        assert!(g.wait().is_none(), "nothing known yet");
        g.synced(1, 0, ms(1));
        assert!(g.wait().is_none(), "a lone writer");
        g.synced(1, 1, ms(1));
        assert_eq!(g.wait(), Some((2, Duration::from_micros(500))));
        // Gathered: it goes on waiting.
        g.waited(2, 1, 2);
        assert!(g.wait().is_some());
        // Nobody came: the next ones do not wait.
        g.waited(2, 1, 1);
        for _ in 0..GATHER_REST {
            assert!(g.wait().is_none());
        }
        assert!(g.wait().is_some());
        // Nobody again: twice as many do not wait. Gathered after that: as
        // few as at first after the next wait that fails.
        g.waited(2, 1, 1);
        for _ in 0..GATHER_REST * 2 {
            assert!(g.wait().is_none());
        }
        assert!(g.wait().is_some());
        g.waited(2, 1, 2);
        g.waited(2, 1, 1);
        for _ in 0..GATHER_REST {
            assert!(g.wait().is_none());
        }
        assert!(g.wait().is_some());
        // All of them are waited for, never longer than a millisecond. A
        // wait that leaves more than an eighth of them out was not worth
        // it; one that leaves one out, of few, was.
        g.synced(40, 24, Duration::from_secs(60));
        assert_eq!(g.wait(), Some((64, GATHER_MOST)));
        g.waited(64, 32, 57);
        assert!(g.wait().is_some());
        g.waited(64, 32, 44);
        assert!(g.wait().is_none());
        let mut few = Gathering::default();
        few.synced(3, 1, ms(1));
        few.waited(4, 1, 3);
        assert!(few.wait().is_some());
        few.waited(4, 1, 2);
        assert!(few.wait().is_none());
    }

    /// Where the frames of a segment start.
    fn frames(path: &Path) -> Vec<u64> {
        let bytes = fs::read(path).unwrap();
        let (mut at, mut out) = (HEADER_LEN as usize, Vec::new());
        while at + 8 <= bytes.len() {
            out.push(at as u64);
            at += 8 + u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        }
        out
    }

    fn flip(path: &Path, at: u64) {
        let mut bytes = fs::read(path).unwrap();
        bytes[at as usize] ^= 0x55;
        fs::write(path, bytes).unwrap();
    }

    /// A record damaged in the middle of the log is not a torn tail: the
    /// log is refused and left as it is. Damaged at its end, the tail is
    /// cut and kept aside.
    #[test]
    fn damage_in_the_middle_is_not_cut_away() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Never, 1 << 20).unwrap();
        for name in ["a", "b", "c"] {
            wal.append(&[op(name)]).unwrap();
        }
        drop(wal);
        let (_, path) = list_segments(dir.path()).unwrap().pop().unwrap();
        let starts = frames(&path);
        assert_eq!(starts.len(), 3);
        let len = fs::metadata(&path).unwrap().len();
        // The second record's payload.
        flip(&path, starts[1] + 10);
        let e = replay(dir.path(), 0, |_| Ok(())).unwrap_err().to_string();
        assert!(e.contains("damaged in its middle"), "{e}");
        assert_eq!(fs::metadata(&path).unwrap().len(), len);
        // Its length made too large to fit: the same.
        flip(&path, starts[1] + 10);
        flip(&path, starts[1] + 3);
        let e = replay(dir.path(), 0, |_| Ok(())).unwrap_err().to_string();
        assert!(e.contains("damaged in its middle"), "{e}");
        assert_eq!(fs::metadata(&path).unwrap().len(), len);
        flip(&path, starts[1] + 3);
        assert_eq!(replay(dir.path(), 0, |_| Ok(())).unwrap(), 3);
        // The last record: cut, and kept aside.
        flip(&path, starts[2] + 10);
        assert_eq!(replay(dir.path(), 0, |_| Ok(())).unwrap(), 2);
        assert_eq!(fs::metadata(&path).unwrap().len(), starts[2]);
        let aside = PathBuf::from(format!("{}.damaged", path.display()));
        assert_eq!(fs::metadata(&aside).unwrap().len(), len - starts[2]);
        // (What is kept aside is no segment.)
        assert_eq!(list_segments(dir.path()).unwrap().len(), 1);
    }

    /// An empty segment named after an LSN the log has not reached does
    /// not make the segment being written an earlier one: its torn tail is
    /// cut as a tail.
    #[test]
    fn an_empty_segment_ahead_is_not_the_last() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Never, 1 << 20).unwrap();
        wal.append(&[op("a")]).unwrap();
        wal.append(&[op("b")]).unwrap();
        drop(wal);
        let (_, path) = list_segments(dir.path()).unwrap().pop().unwrap();
        drop(create_segment(dir.path(), 100).unwrap());
        assert_eq!(list_segments(dir.path()).unwrap().len(), 2);
        let len = fs::metadata(&path).unwrap().len();
        OpenOptions::new().write(true).open(&path).unwrap().set_len(len - 3).unwrap();
        assert_eq!(replay(dir.path(), 0, |_| Ok(())).unwrap(), 1);
        assert_eq!(replay(dir.path(), 0, |_| Ok(())).unwrap(), 1);
    }

    #[test]
    fn segments_roll_and_skip_checkpointed() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), 1, SyncMode::Never, 4096).unwrap();
        let big = "x".repeat(1500);
        for _ in 0..10 {
            wal.append(&[op(&big)]).unwrap();
        }
        assert!(list_segments(dir.path()).unwrap().len() > 2);
        drop(wal);
        let mut lsns = Vec::new();
        replay(dir.path(), 4, |r| {
            lsns.push(r.lsn);
            Ok(())
        })
        .unwrap();
        assert_eq!(lsns, (5..=10).collect::<Vec<_>>());
    }
    /// A record says its user and what it depends on also where there is
    /// neither (as null), written from operations encoded ahead or whole;
    /// a log with a record that lacks either is refused, not read as if
    /// the record said none.
    #[test]
    fn a_log_whose_record_lacks_its_user_or_dependency_is_refused() {
        for (field, lacking) in [("user", 0), ("user", 1), ("depends", 0), ("depends", 1)] {
            let dir = tempfile::tempdir().unwrap();
            let wal = Wal::open(dir.path(), 1, SyncMode::Always, 1 << 20).unwrap();
            wal.append(&[op("a")]).unwrap();
            let whole = LogRecord {
                lsn: 2,
                timestamp_us: 5,
                ops: vec![op("b")],
                catalog_lsn: 0,
                user: None,
                users: Vec::new(),
                depends: None,
            };
            wal.append_record(&whole).unwrap();
            drop(wal);
            assert_eq!(replay(dir.path(), 0, |_| Ok(())).unwrap(), 2);
            let files: Vec<PathBuf> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().path()).collect();
            let [file] = &files[..] else { panic!("one segment: {files:?}") };
            let bytes = fs::read(file).unwrap();
            let mut out = bytes[..HEADER_LEN as usize].to_vec();
            let (mut at, mut records) = (HEADER_LEN as usize, 0);
            while at < bytes.len() {
                let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
                let mut record: ciborium::Value = ciborium::from_reader(&bytes[at + 8..at + 8 + len]).unwrap();
                let ciborium::Value::Map(fields) = &mut record else { panic!("a map") };
                let names: Vec<&str> = fields.iter().map(|(k, _)| k.as_text().unwrap()).collect();
                assert_eq!(names, ["lsn", "timestamp_us", "ops", "catalog_lsn", "user", "depends"]);
                if records == lacking {
                    fields.retain(|(k, _)| k.as_text() != Some(field));
                }
                let mut payload = Vec::new();
                ciborium::into_writer(&record, &mut payload).unwrap();
                out.extend((payload.len() as u32).to_le_bytes());
                out.extend(crc32fast::hash(&payload).to_le_bytes());
                out.extend(payload);
                at += 8 + len;
                records += 1;
            }
            assert_eq!(records, 2);
            fs::write(file, out).unwrap();
            let refused = replay(dir.path(), 0, |_| Ok(())).unwrap_err().to_string();
            assert!(
                refused.contains(&format!("missing field `{field}`")),
                "record {lacking} without {field}: {refused}"
            );
        }
    }
}
