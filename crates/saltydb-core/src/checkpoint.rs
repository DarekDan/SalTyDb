//! Checkpoints: a full, consistent image of the model at a given LSN.
//!
//! ```text
//! file   := "SDCKPT\0\0" version:u32le frame* end
//! frame  := kind:u8 len:u32le crc32:u32le payload
//! kinds  := 1 header  (CBOR: the positions the image stands at, the cube definitions
//!                      without cells, locks and reservations)
//!           10 catalog (CBOR: a piece of the model, after the header: some users,
//!                      a process, a sandbox or 64Ki of its cells, the start of a
//!                      dimension or 64Ki of its elements, members, edges or
//!                      attribute values, ...)
//!           2 cells   (CBOR: up to 64Ki cells of one cube, by header position)
//!           3 end     (CBOR: number of frames before it)
//!           4 numbers (binary: up to 64Ki numeric cells of one cube, packed)
//!           5 run     (binary: a range of blocks of one sorted run, as packed in memory)
//!           6 run ref (binary: a sorted run held in a run file)
//!           8 layout  (binary: the element order a store's runs are keyed under, each
//!                      position's table written once an image and referred to after)
//!           9 filter ref (binary: a store's key filter held in a filter file)
//!           11 count  (binary: how many numeric cells of one cube the numbers frames
//!                      after it hold, so that their store is sized once)
//! runs/run-<id>.sdrun := "SDRUN\0\0\0" run-frame* end
//! runs/filter-<id>.sdflt := "SDFLT01\0" keys words word* crc32
//! ```
//! Runs are immutable, so a checkpoint file does not hold them: each run is
//! written once to a run file of its own, and checkpoints refer to it for as
//! long as the store holds the run. A store's key filter is written to a file
//! of its own as well, and the next checkpoint refers to that file when no
//! key was added since. A checkpoint therefore writes only what changed since
//! the one before: new runs (new writes, merge results), the filters of stores
//! written to, and the recent cells; files no checkpoint refers to any more
//! are removed.
//! A shard's consensus snapshot is made the same way (see `write_snapshot`):
//! an image that refers to run files, and beside it other names (hard
//! links) of those files, so that building one writes no run a second time.
//! A catalog's is one stream, its runs held as run frames.
//! A store with sorted runs writes them as run frames (its packed blocks
//! copied, no cell decoded) followed by its recent cells as numbers frames
//! (zeros included, as they mask run values); loading appends the blocks
//! back without sorting. Stores without runs write numbers frames only.
//! A numbers frame packs each cell's coordinates into one integer (the
//! frame's own bit widths per dimension) and stores the difference from the
//! previous cell's (cells come in key order, so differences are small); values
//! are packed per block of 128 as scaled integers at the bits the block needs,
//! like runs in memory.
//! Images are written and read a frame at a time, so neither side holds a
//! cube's cells twice, nor the model: a dimension is written from where it
//! lies and made from its pieces as they are read. Files are written to a temporary name, fsynced, then
//! atomically renamed to `checkpoint-<lsn>.sdcp`. Consensus snapshots use
//! the same format.

use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::dimension::{Dimension, DimensionBuilder, DimensionPiece, ElementId};
use crate::{Error, Result};

const MAGIC: &[u8; 8] = b"SDCKPT\0\0";
/// The one version read: a data directory of another is refused (and its
/// key filters, which are read through it).
const VERSION: u32 = 13;
const HEADER: u8 = 1;
const CELLS: u8 = 2;
const END: u8 = 3;
const NUMBERS: u8 = 4;
const RUN: u8 = 5;
const RUNREF: u8 = 6;
const LAYOUT: u8 = 8;
const FILTERREF: u8 = 9;
const CATALOG: u8 = 10;
const COUNT: u8 = 11;
/// Cells per cells frame.
const CHUNK: usize = 1 << 16;

/// In a layout frame, a table written before in the image follows: its
/// number among the image's tables.
const TABLE_WRITTEN: u32 = u32::MAX;

/// The element orders an image has written: each table once, by the table
/// held (the stores of cubes that share a dimension share its table). Each
/// cube's whole tables were written into every image: a dimension of 2M
/// elements in 40 cubes, 320 MB (memory audit 13).
#[derive(Default)]
struct TablesOut {
    written: rustc_hash::FxHashMap<*const ElementId, u32>,
}

impl TablesOut {
    /// The layout frame of cube `cube`.
    fn frame(&mut self, cube: u32, layout: &crate::store::Layout) -> Vec<u8> {
        let tables = layout.tables();
        let mut out = Vec::with_capacity(8 + tables.len() * 8);
        put_u32(&mut out, cube);
        put_u32(&mut out, tables.len() as u32);
        for t in tables {
            let next = self.written.len() as u32;
            match self.written.entry(t.as_ptr()) {
                std::collections::hash_map::Entry::Occupied(e) => {
                    put_u32(&mut out, TABLE_WRITTEN);
                    put_u32(&mut out, *e.get());
                }
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(next);
                    put_u32(&mut out, t.len() as u32);
                    out.reserve(t.len() * 4);
                    out.extend(t.iter().flat_map(|x| x.to_le_bytes()));
                }
            }
        }
        out
    }
}

/// The element orders an image has given, in the order they were written.
#[derive(Default)]
struct TablesIn {
    read: Vec<Arc<[ElementId]>>,
}

impl TablesIn {
    /// A layout frame: the cube and its layout.
    fn frame(&mut self, buf: &[u8]) -> Result<(u32, Arc<crate::store::Layout>)> {
        let mut c = Cursor { buf, pos: 0 };
        let (cube, n) = (c.u32()?, c.u32()? as usize);
        let bad = || Error::Stored("image: malformed element order".into());
        let (mut tables, mut new) = (Vec::new(), Vec::new());
        for p in 0..n {
            let len = c.u32()?;
            if len == TABLE_WRITTEN {
                let t = self.read.get(c.u32()? as usize).ok_or_else(bad)?;
                tables.push(t.to_vec());
            } else {
                tables.push(
                    c.take(len as usize * 4)?.as_chunks::<4>().0.iter().map(|x| u32::from_le_bytes(*x)).collect(),
                );
                new.push(p);
            }
        }
        let layout = crate::store::Layout::from_tables(tables).ok_or_else(bad)?;
        self.read.extend(new.into_iter().map(|p| layout.tables()[p].clone()));
        Ok((cube, layout))
    }
}

/// Cells of one cube (by its position among the header's cubes).
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct CellChunk {
    pub cube: u32,
    pub numeric_coords: Vec<ElementId>,
    pub numeric_values: Vec<f64>,
    pub text_coords: Vec<ElementId>,
    pub text_values: Vec<String>,
    /// A run frame instead of cells.
    #[serde(skip)]
    pub run: Option<crate::store::RunFrame>,
    /// The store's key filter (keys counted, words, the file it came from)
    /// instead of cells.
    #[serde(skip)]
    pub filter: Option<(u64, Vec<u64>, u64)>,
    /// A sorted run mapped from its run file instead of cells.
    #[serde(skip)]
    pub run_file: Option<RunRef>,
    /// The element order the store's runs are keyed under (it precedes
    /// them) instead of cells.
    #[serde(skip)]
    pub layout: Option<std::sync::Arc<crate::store::Layout>>,
    /// How many numeric cells the cube's numbers frames that follow hold,
    /// instead of cells.
    #[serde(skip)]
    pub count: Option<u64>,
}

/// A run a checkpoint refers to: the store's run number, its stored cell
/// count, the run file's id and the run mapped from it.
#[derive(Debug)]
pub(crate) struct RunRef {
    pub run: u32,
    pub live: u64,
    pub file: u64,
    pub data: crate::store::RunFile,
}

// ----- run files -----

/// The run files of a data directory, for one checkpoint.
pub(crate) struct RunFiles<'a> {
    dir: PathBuf,
    /// The next run file id.
    next: &'a std::sync::atomic::AtomicU64,
    /// Files the checkpoint refers to (those of them that are filter
    /// files), and the bytes it wrote to new ones.
    used: std::cell::RefCell<std::collections::HashSet<u64>>,
    filters: std::cell::RefCell<std::collections::HashSet<u64>>,
    written: std::cell::Cell<u64>,
    /// New files are listed as named by no checkpoint (none is there).
    note: bool,
}

fn run_file_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("run-{id:016x}.sdrun"))
}

fn filter_file_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("filter-{id:016x}.sdflt"))
}

/// The id of a run or filter file (they share one numbering).
fn run_file_id(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let hex = name
        .strip_prefix("run-")
        .and_then(|n| n.strip_suffix(".sdrun"))
        .or_else(|| name.strip_prefix("filter-").and_then(|n| n.strip_suffix(".sdflt")))?;
    u64::from_str_radix(hex, 16).ok()
}

/// (2: a key's block is its hash scaled to the count, whatever the count.)
const FILTER_MAGIC: &[u8; 8] = b"SDFLT02\0";

/// Writes a store's key filter as a file: magic, keys counted, word count,
/// the words, and a CRC32 of all of that.
#[cfg(test)]
fn write_filter_file(w: &mut impl Write, keys: u64, bits: &[u64]) -> std::io::Result<u64> {
    write_filter_words(w, keys, bits.len(), |put| bits.chunks(1 << 21).try_for_each(put))
}

/// A filter file of `words` words, which `each` hands over a piece at a
/// time.
fn write_filter_words(
    w: &mut impl Write,
    keys: u64,
    words: usize,
    each: impl FnOnce(&mut dyn FnMut(&[u64]) -> std::io::Result<()>) -> std::io::Result<()>,
) -> std::io::Result<u64> {
    let mut h = crc32fast::Hasher::new();
    let mut head = Vec::with_capacity(24);
    head.extend_from_slice(FILTER_MAGIC);
    put_u64(&mut head, keys);
    put_u64(&mut head, words as u64);
    h.update(&head);
    w.write_all(&head)?;
    let mut written = 0usize;
    each(&mut |piece: &[u64]| {
        let bytes = crate::mapped::bytes_of(piece);
        h.update(bytes);
        written += piece.len();
        w.write_all(bytes)
    })?;
    if written != words {
        return Err(std::io::Error::other("the key filter changed size while it was written"));
    }
    w.write_all(&h.finalize().to_le_bytes())?;
    Ok(28 + words as u64 * 8)
}

/// Reads a filter file back: the keys counted and the words. The words are
/// read into their list a piece at a time. (The file was read whole and the
/// words then copied out of it: twice the filter of a large cube at once,
/// when the server starts and when a snapshot is installed.)
fn read_filter_file(path: &Path) -> Result<(u64, Vec<u64>)> {
    let failed = |e: std::io::Error| Error::Stored(format!("filter file {}: {e}", path.display()));
    let bad = || Error::Stored(format!("filter file {}: malformed", path.display()));
    let mismatch = || Error::Stored(format!("filter file {}: checksum mismatch", path.display()));
    let mut file = File::open(path).map_err(failed)?;
    let len = file.metadata().map_err(failed)?.len();
    let mut head = [0u8; 24];
    if len < 28 {
        return Err(bad());
    }
    file.read_exact(&mut head).map_err(failed)?;
    if &head[..8] != FILTER_MAGIC {
        return Err(bad());
    }
    let keys = u64::from_le_bytes(head[8..16].try_into().unwrap());
    let n = u64::from_le_bytes(head[16..24].try_into().unwrap());
    // (Words for what the file holds, whatever it says it holds: the
    // checksum is told first, as it was.)
    let held = (len - 28) / 8;
    let mut hash = crc32fast::Hasher::new();
    hash.update(&head);
    let mut words = vec![0u64; held as usize];
    let mut piece = vec![0u8; (1 << 16).min(words.len() * 8)];
    let mut at = 0;
    while at < words.len() {
        let bytes = piece.len().min((words.len() - at) * 8);
        file.read_exact(&mut piece[..bytes]).map_err(failed)?;
        hash.update(&piece[..bytes]);
        for (w, x) in words[at..].iter_mut().zip(piece[..bytes].as_chunks::<8>().0) {
            *w = u64::from_le_bytes(*x);
        }
        at += bytes / 8;
    }
    let mut rest = Vec::new();
    file.read_to_end(&mut rest).map_err(failed)?;
    let Some(sum_at) = rest.len().checked_sub(4) else { return Err(bad()) };
    hash.update(&rest[..sum_at]);
    if hash.finalize() != u32::from_le_bytes(rest[sum_at..].try_into().unwrap()) {
        return Err(mismatch());
    }
    if sum_at != 0 || n != held {
        return Err(bad());
    }
    Ok((keys, words))
}

#[cfg(test)]
mod filter_file_tests {
    use super::*;

    /// A filter file is read back as written, also one of more words than
    /// are read at once and one of none; one changed or cut short is
    /// refused with the words it was refused with.
    #[test]
    fn a_filter_file_is_read_back_a_piece_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        for n in [0usize, 1, 8_191, 8_192, 8_193, 20_000] {
            let words: Vec<u64> = (0..n as u64).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 7).collect();
            let mut bytes = Vec::new();
            assert_eq!(write_filter_file(&mut bytes, 42 + n as u64, &words).unwrap(), bytes.len() as u64);
            fs::write(&path, &bytes).unwrap();
            assert_eq!(read_filter_file(&path).unwrap(), (42 + n as u64, words), "{n} words");
            let said = |bytes: &[u8]| {
                fs::write(&path, bytes).unwrap();
                read_filter_file(&path).unwrap_err().to_string()
            };
            // A byte changed anywhere: the checksum (the magic first).
            for at in [8, 16, 23, bytes.len() / 2, bytes.len() - 1] {
                let mut changed = bytes.clone();
                changed[at] ^= 0x40;
                assert!(said(&changed).ends_with("checksum mismatch."), "{n} words, byte {at}");
            }
            let mut changed = bytes.clone();
            changed[0] ^= 1;
            assert!(said(&changed).ends_with("malformed."));
            // Cut short, or with more after it.
            assert!(said(&bytes[..27]).ends_with("malformed."));
            if n > 0 {
                assert!(said(&bytes[..bytes.len() - 1]).ends_with("checksum mismatch."));
                assert!(said(&bytes[..bytes.len() - 8]).ends_with("checksum mismatch."));
            }
            let mut longer = bytes.clone();
            longer.extend([0u8; 3]);
            assert!(said(&longer).ends_with("checksum mismatch."));
            // A count that is not the file's, under a checksum that holds.
            let mut miscounted = bytes[..bytes.len() - 4].to_vec();
            miscounted[16..24].copy_from_slice(&(n as u64 + 1).to_le_bytes());
            let sum = crc32fast::hash(&miscounted);
            miscounted.extend(sum.to_le_bytes());
            assert!(said(&miscounted).ends_with("malformed."));
        }
    }
}

/// The directory of a data directory's run files.
pub(crate) fn runs_dir(dir: &Path) -> PathBuf {
    dir.join("runs")
}

/// The first unused run file id of a data directory.
pub(crate) fn next_run_id(dir: &Path) -> u64 {
    let ids = fs::read_dir(runs_dir(dir)).into_iter().flatten().flatten().filter_map(|e| run_file_id(&e.path()));
    ids.max().map_or(1, |m| m + 1)
}

impl<'a> RunFiles<'a> {
    pub(crate) fn new(dir: &Path, next: &'a std::sync::atomic::AtomicU64) -> Self {
        RunFiles {
            // (With a checkpoint there, files it does not name are removed
            // by the next one; with none, they stop the open: listed.)
            note: list_checkpoints(dir).map_or(true, |c| c.is_empty()),
            dir: runs_dir(dir),
            next,
            used: Default::default(),
            filters: Default::default(),
            written: Default::default(),
        }
    }

    /// The files the image refers to, in the order of their ids: whether
    /// it is a filter file, its id and where it is.
    pub(crate) fn used_files(&self) -> Vec<(bool, u64, PathBuf)> {
        let filters = self.filters.borrow();
        let mut ids: Vec<u64> = self.used.borrow().iter().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .map(|id| {
                let filter = filters.contains(&id);
                (filter, id, if filter { filter_file_path(&self.dir, id) } else { run_file_path(&self.dir, id) })
            })
            .collect()
    }

    /// A file about to be written, listed where no checkpoint is there
    /// (see `UNNAMED`).
    fn note(&self, path: &Path) -> Result<()> {
        match path.file_name().and_then(|n| n.to_str()) {
            Some(name) if self.note => note_unnamed(&self.dir, &[name.to_string()]),
            _ => Ok(()),
        }
    }

    /// Bytes written to new run files.
    pub(crate) fn written(&self) -> u64 {
        self.written.get()
    }

    /// The file of the store's run `r`: written now unless the run has one.
    fn file_of(&self, store: &crate::store::CellStore, r: usize) -> Result<u64> {
        let mut id = store.run_file(r);
        // A file can be gone while its run lives on in a copy of a store.
        if id == 0 || !run_file_path(&self.dir, id).exists() {
            id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            fs::create_dir_all(&self.dir)?;
            let path = run_file_path(&self.dir, id);
            self.note(&path)?;
            let tmp = path.with_extension("sdrun.tmp");
            {
                let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
                let bytes = store.write_run_file(r, &mut w)?;
                w.flush()?;
                w.get_ref().sync_all()?;
                self.written.set(self.written.get() + bytes);
            }
            crate::wal::rename_over(&tmp, &path)?;
            store.set_run_file(r, id);
        }
        self.used.borrow_mut().insert(id);
        Ok(id)
    }

    /// The file of the store's key filter: written now unless the filter is
    /// in one as it is (no key was added since). 0 without a filter.
    fn filter_file_of(&self, store: &crate::store::CellStore) -> Result<u64> {
        let mut id = store.key_filter_file();
        if id == 0 || !filter_file_path(&self.dir, id).exists() {
            let (words, keys) = store.key_filter_len();
            if words == 0 {
                return Ok(0);
            }
            id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            fs::create_dir_all(&self.dir)?;
            let path = filter_file_path(&self.dir, id);
            self.note(&path)?;
            let tmp = path.with_extension("sdflt.tmp");
            {
                let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
                let bytes = write_filter_words(&mut w, keys, words, |put| store.key_filter_words(put))?;
                w.flush()?;
                w.get_ref().sync_all()?;
                self.written.set(self.written.get() + bytes);
            }
            crate::wal::rename_over(&tmp, &path)?;
            store.set_key_filter_file(id);
        }
        self.used.borrow_mut().insert(id);
        self.filters.borrow_mut().insert(id);
        Ok(id)
    }

    /// Makes the new run files' names durable (before the checkpoint that
    /// refers to them is).
    fn sync(&self) {
        if self.written.get() > 0 {
            sync_dir(&self.dir);
        }
    }

    /// Removes the run files the checkpoint just written does not refer to.
    /// A file still mapped by a run that readers hold may refuse to go
    /// (Windows); the next checkpoint tries again. Gives the files that
    /// stayed.
    pub(crate) fn remove_unused(&self) -> Vec<PathBuf> {
        let used = self.used.borrow();
        let mut left = Vec::new();
        for e in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let path = e.path();
            if run_file_id(&path).is_none_or(|id| !used.contains(&id)) && fs::remove_file(&path).is_err() {
                left.push(path);
            }
        }
        left
    }
}

/// The next frame: its kind and checked payload.
fn read_frame(r: &mut impl Read) -> Result<(u8, Vec<u8>)> {
    let mut head = [0u8; 9];
    r.read_exact(&mut head).map_err(|_| Error::Stored("image truncated".into()))?;
    let len = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
    let crc = u32::from_le_bytes(head[5..9].try_into().unwrap());
    // (Read as it comes, not into a buffer of the length the head states:
    // the head has no checksum of its own, and a damaged length of 4 GB on
    // a machine without that memory aborted the server instead of failing
    // the read; robustness C1.)
    let mut buf = Vec::with_capacity(len.min(64 << 20));
    r.take(len as u64).read_to_end(&mut buf).map_err(|_| Error::Stored("image truncated".into()))?;
    if buf.len() != len {
        return Err(Error::Stored("image truncated".into()));
    }
    if crc32fast::hash(&buf) != crc {
        return Err(Error::Stored("image checksum mismatch".into()));
    }
    Ok((head[0], buf))
}

// ----- run frames -----

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let b = self.buf.get(self.pos..self.pos + n).ok_or_else(|| Error::Stored("run frame truncated".into()))?;
        self.pos += n;
        Ok(b)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn u64s(&mut self, n: usize) -> Result<Vec<u64>> {
        self.take(n * 8)?.as_chunks::<8>().0.iter().map(|c| Ok(u64::from_le_bytes(*c))).collect()
    }
}

fn encode_run(cube: u32, f: &crate::store::RunFrame) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        64 + f.fences.len() * 40 + f.key_words.len() * 8 + f.value_words.len() * 8 + f.raw.len() * 8,
    );
    put_u32(&mut out, cube);
    put_u32(&mut out, f.bits.len() as u32);
    out.extend_from_slice(&f.bits);
    put_u64(&mut out, f.layout);
    put_u64(&mut out, f.live);
    put_u32(&mut out, f.run);
    put_u32(&mut out, f.runs);
    put_u32(&mut out, f.first_block);
    put_u32(&mut out, f.nkeys);
    put_u32(&mut out, f.fences.len() as u32);
    for &x in &f.fences {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.extend_from_slice(&f.widths);
    for &x in &f.key_starts {
        put_u64(&mut out, x);
    }
    put_u32(&mut out, f.key_words.len() as u32);
    for &x in &f.key_words {
        put_u64(&mut out, x);
    }
    for &(base, scale, width, start) in &f.vblocks {
        put_u64(&mut out, base as u64);
        out.push(scale);
        out.push(width);
        put_u64(&mut out, start);
    }
    put_u32(&mut out, f.value_words.len() as u32);
    for &x in &f.value_words {
        put_u64(&mut out, x);
    }
    put_u32(&mut out, f.raw.len() as u32);
    for &x in &f.raw {
        put_u64(&mut out, x.to_bits());
    }
    put_u32(&mut out, f.zones.len() as u32);
    for &(lo, hi) in &f.zones {
        put_u32(&mut out, lo);
        put_u32(&mut out, hi);
    }
    put_u32(&mut out, f.bloom.len() as u32);
    out.extend(f.bloom.iter().flat_map(|w| w.to_le_bytes()));
    put_u32(&mut out, f.filter.len() as u32);
    out.extend(f.filter.iter().flat_map(|w| w.to_le_bytes()));
    put_u64(&mut out, f.filter_keys);
    out
}

fn decode_run(buf: &[u8]) -> Result<CellChunk> {
    let mut c = Cursor { buf, pos: 0 };
    let cube = c.u32()?;
    let nbits = c.u32()? as usize;
    let bits = c.take(nbits)?.to_vec();
    let layout = c.u64()?;
    let live = c.u64()?;
    let (run, runs, first_block, nkeys) = (c.u32()?, c.u32()?, c.u32()?, c.u32()?);
    let nblocks = c.u32()? as usize;
    let fences = c.take(nblocks * 16)?.as_chunks::<16>().0.iter().map(|x| u128::from_le_bytes(*x)).collect();
    let widths = c.take(nblocks)?.to_vec();
    let key_starts = c.u64s(nblocks)?;
    let n = c.u32()? as usize;
    let key_words = c.u64s(n)?;
    let mut vblocks = Vec::with_capacity(nblocks);
    for _ in 0..nblocks {
        let base = c.u64()? as i64;
        let (scale, width) = (c.u8()?, c.u8()?);
        let start = c.u64()?;
        vblocks.push((base, scale, width, start));
    }
    let n = c.u32()? as usize;
    let value_words = c.u64s(n)?;
    let n = c.u32()? as usize;
    let raw = c.u64s(n)?.into_iter().map(f64::from_bits).collect();
    let n = c.u32()? as usize;
    let mut zones = Vec::with_capacity(n);
    for _ in 0..n {
        zones.push((c.u32()?, c.u32()?));
    }
    let n = c.u32()? as usize;
    let bloom = c.u64s(n)?;
    let n = c.u32()? as usize;
    let filter = c.u64s(n)?;
    let filter_keys = c.u64()?;
    if c.pos != buf.len() {
        return Err(Error::Stored("run frame: trailing bytes".into()));
    }
    let frame = crate::store::RunFrame {
        bits,
        layout,
        live,
        run,
        runs,
        first_block,
        nkeys,
        fences,
        widths,
        key_starts,
        key_words,
        vblocks,
        value_words,
        raw,
        zones,
        bloom,
        filter,
        filter_keys,
        file: 0,
    };
    Ok(CellChunk { cube, run: Some(frame), ..Default::default() })
}

fn frame<W: Write>(w: &mut W, kind: u8, payload: &impl Serialize) -> Result<()> {
    let mut buf = Vec::new();
    ciborium::into_writer(payload, &mut buf).map_err(|e| Error::Stored(format!("image encode: {e}")))?;
    frame_bytes(w, kind, &buf)
}

fn frame_bytes<W: Write>(w: &mut W, kind: u8, buf: &[u8]) -> Result<()> {
    let len = u32::try_from(buf.len()).map_err(|_| Error::Stored("image frame too large".into()))?;
    w.write_all(&[kind])?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&crc32fast::hash(buf).to_le_bytes())?;
    w.write_all(buf)?;
    Ok(())
}

// ----- numbers frames -----

fn put_varint(out: &mut Vec<u8>, mut v: u128) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_varint(buf: &[u8], pos: &mut usize) -> Result<u128> {
    let mut v: u128 = 0;
    let mut shift = 0u32;
    loop {
        let b = *buf.get(*pos).ok_or_else(|| Error::Stored("numbers frame truncated".into()))?;
        *pos += 1;
        if shift >= 128 {
            return Err(Error::Stored("numbers frame: bad varint".into()));
        }
        v |= ((b & 0x7f) as u128) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
    }
}

fn zigzag(v: i128) -> u128 {
    ((v << 1) ^ (v >> 127)) as u128
}

fn unzigzag(v: u128) -> i128 {
    ((v >> 1) as i128) ^ -((v & 1) as i128)
}

const POW10: [f64; 5] = [1.0, 10.0, 100.0, 1000.0, 10000.0];

/// The scale and range of a block whose values are exact multiples of 10^-scale.
fn scaled(block: &[f64]) -> Option<(usize, i64, i64)> {
    'scales: for (s, pow) in POW10.iter().enumerate() {
        let (mut lo, mut hi) = (i64::MAX, i64::MIN);
        for &v in block {
            let x = (v * pow).round();
            if !x.is_finite() || x.abs() >= 9.0e15 {
                continue 'scales;
            }
            let i = x as i64;
            if ((i as f64) / pow).to_bits() != v.to_bits() {
                continue 'scales;
            }
            lo = lo.min(i);
            hi = hi.max(i);
        }
        return Some((s, lo, hi));
    }
    None
}

/// Encodes numeric cells (`arity` ids per cell, in the store's key order).
fn encode_numbers(cube: u32, arity: usize, coords: &[ElementId], values: &[f64]) -> Vec<u8> {
    let n = values.len();
    let mut out = Vec::with_capacity(n * 6 + 16);
    put_varint(&mut out, cube as u128);
    put_varint(&mut out, arity as u128);
    put_varint(&mut out, n as u128);
    // Bits per dimension for this frame.
    let mut widths = vec![0u8; arity];
    for cell in coords.chunks(arity.max(1)) {
        for (w, &id) in widths.iter_mut().zip(cell) {
            *w = (*w).max((32 - id.leading_zeros()) as u8);
        }
    }
    let total: u32 = widths.iter().map(|w| *w as u32).sum();
    let packed = total <= 127;
    out.push(u8::from(packed));
    if packed {
        out.extend_from_slice(&widths);
        let mut prev: u128 = 0;
        for cell in coords.chunks(arity.max(1)) {
            let mut k: u128 = 0;
            let mut shift = 0u32;
            for (&id, &w) in cell.iter().zip(&widths) {
                k |= (id as u128) << shift;
                shift += w as u32;
            }
            put_varint(&mut out, zigzag(k as i128 - prev as i128));
            prev = k;
        }
    } else {
        let mut prev = vec![0i128; arity];
        for cell in coords.chunks(arity.max(1)) {
            for (p, &id) in prev.iter_mut().zip(cell) {
                put_varint(&mut out, zigzag(id as i128 - *p));
                *p = id as i128;
            }
        }
    }
    for block in values.chunks(128) {
        match scaled(block) {
            Some((s, lo, hi)) => {
                let width = 64 - ((hi - lo) as u64).leading_zeros();
                out.push(1 + s as u8);
                put_varint(&mut out, zigzag(lo as i128));
                out.push(width as u8);
                let (mut acc, mut bits) = (0u128, 0u32);
                for &v in block {
                    let i = (v * POW10[s]).round() as i64;
                    acc |= ((i - lo) as u64 as u128) << bits;
                    bits += width;
                    while bits >= 8 {
                        out.push(acc as u8);
                        acc >>= 8;
                        bits -= 8;
                    }
                }
                if bits > 0 {
                    out.push(acc as u8);
                }
            }
            None => {
                out.push(0);
                for v in block {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
    }
    out
}

fn decode_numbers(buf: &[u8]) -> Result<CellChunk> {
    let bad = || Error::Stored("numbers frame truncated".into());
    let mut pos = 0usize;
    let cube = get_varint(buf, &mut pos)? as u32;
    let arity = get_varint(buf, &mut pos)? as usize;
    let n = get_varint(buf, &mut pos)? as usize;
    let packed = *buf.get(pos).ok_or_else(bad)? == 1;
    pos += 1;
    let mut coords = Vec::with_capacity(n * arity);
    if packed {
        let widths = buf.get(pos..pos + arity).ok_or_else(bad)?.to_vec();
        pos += arity;
        let mut prev: i128 = 0;
        for _ in 0..n {
            let k = prev + unzigzag(get_varint(buf, &mut pos)?);
            prev = k;
            let mut k = k as u128;
            for &w in &widths {
                coords.push((k & ((1u128 << w) - 1)) as ElementId);
                k >>= w;
            }
        }
    } else {
        let mut prev = vec![0i128; arity];
        for _ in 0..n {
            for p in prev.iter_mut() {
                *p += unzigzag(get_varint(buf, &mut pos)?);
                coords.push(*p as ElementId);
            }
        }
    }
    let mut values = Vec::with_capacity(n);
    while values.len() < n {
        let count = (n - values.len()).min(128);
        let kind = *buf.get(pos).ok_or_else(bad)?;
        pos += 1;
        if kind == 0 {
            for _ in 0..count {
                let b = buf.get(pos..pos + 8).ok_or_else(bad)?;
                values.push(f64::from_le_bytes(b.try_into().unwrap()));
                pos += 8;
            }
            continue;
        }
        let scale = (kind - 1) as usize;
        let lo = unzigzag(get_varint(buf, &mut pos)?) as i64;
        let width = *buf.get(pos).ok_or_else(bad)? as u32;
        pos += 1;
        // (A scale or a width no block is written with is a damaged file,
        // said as one: not an index past the table or a shift past the
        // word, which end the server. Security audit I1.)
        if scale >= POW10.len() || width > 64 {
            return Err(bad());
        }
        let (mut acc, mut bits) = (0u128, 0u32);
        for _ in 0..count {
            while bits < width {
                acc |= (*buf.get(pos).ok_or_else(bad)? as u128) << bits;
                pos += 1;
                bits += 8;
            }
            let off = if width == 0 { 0 } else { (acc & ((1u128 << width) - 1)) as u64 as i64 };
            acc = if width == 0 { acc } else { acc >> width };
            bits -= width;
            let x = lo.wrapping_add(off) as f64;
            values.push(if scale == 0 { x } else { x / POW10[scale] });
        }
    }
    Ok(CellChunk { cube, numeric_coords: coords, numeric_values: values, ..Default::default() })
}

/// Writes an image: the header, then each store's cells (`stores[i]`
/// belongs to the header's cube `i`), a frame at a time. With `files`,
/// sorted runs go to run files (those that have none yet) and the image
/// refers to them.
pub(crate) fn write_image<W: Write>(
    mut w: W,
    header: &CheckpointData,
    stores: &[&crate::store::CellStore],
    files: Option<&RunFiles>,
) -> Result<W> {
    w.write_all(MAGIC)?;
    w.write_all(&VERSION.to_le_bytes())?;
    let mut frames = 0u64;
    write_catalog(&mut w, header, &mut frames)?;
    let mut tables = TablesOut::default();
    for (i, store) in stores.iter().enumerate() {
        let arity = store.arity();
        let mut chunk = CellChunk { cube: i as u32, ..Default::default() };
        let mut failed: Option<Error> = None;
        let flush = |chunk: &mut CellChunk, w: &mut W, frames: &mut u64| -> Result<()> {
            if !chunk.numeric_values.is_empty() {
                frame_bytes(
                    w,
                    NUMBERS,
                    &encode_numbers(chunk.cube, arity, &chunk.numeric_coords, &chunk.numeric_values),
                )?;
                *frames += 1;
            }
            if !chunk.text_values.is_empty() {
                let text = CellChunk {
                    cube: chunk.cube,
                    text_coords: std::mem::take(&mut chunk.text_coords),
                    text_values: std::mem::take(&mut chunk.text_values),
                    ..Default::default()
                };
                frame(w, CELLS, &text)?;
                *frames += 1;
            }
            *chunk = CellChunk { cube: i as u32, ..Default::default() };
            Ok(())
        };
        let push_number = |k: &[ElementId], v: f64, chunk: &mut CellChunk, w: &mut W, frames: &mut u64| {
            chunk.numeric_coords.extend_from_slice(k);
            chunk.numeric_values.push(v);
            if chunk.numeric_values.len() >= CHUNK {
                flush(chunk, w, frames)
            } else {
                Ok(())
            }
        };
        // The element order the runs are keyed under goes before them.
        if let Some(layout) = store.layout().filter(|_| store.image_runs() > 0) {
            frame_bytes(&mut w, LAYOUT, &tables.frame(i as u32, layout))?;
            frames += 1;
        }
        // Sorted runs go as they are packed; the recent cells follow them.
        let as_runs = match files {
            Some(files) if store.image_runs() > 0 => {
                let runs = store.image_runs();
                for r in 0..runs {
                    let id = files.file_of(store, r)?;
                    let mut out = Vec::with_capacity(28);
                    put_u32(&mut out, i as u32);
                    put_u32(&mut out, r as u32);
                    put_u32(&mut out, runs as u32);
                    put_u64(&mut out, id);
                    put_u64(&mut out, store.numeric_len() as u64);
                    frame_bytes(&mut w, RUNREF, &out)?;
                    frames += 1;
                }
                let filter = files.filter_file_of(store)?;
                if filter != 0 {
                    let mut out = Vec::with_capacity(12);
                    put_u32(&mut out, i as u32);
                    put_u64(&mut out, filter);
                    frame_bytes(&mut w, FILTERREF, &out)?;
                    frames += 1;
                }
                true
            }
            _ => store.run_frames(|f| -> Result<()> {
                frame_bytes(&mut w, RUN, &encode_run(i as u32, &f))?;
                frames += 1;
                Ok(())
            })?,
        };
        // How many cells follow as numbers, so that the store they are
        // loaded into makes room for them once (memory audit 7).
        let count = if as_runs { store.layer_numbers() } else { store.numeric_len() };
        if count > 0 {
            let mut out = Vec::with_capacity(12);
            put_u32(&mut out, i as u32);
            put_u64(&mut out, count as u64);
            frame_bytes(&mut w, COUNT, &out)?;
            frames += 1;
        }
        let mut written = 0usize;
        if as_runs {
            store.for_each_layer_number(|k, v| {
                written += 1;
                if failed.is_none() {
                    failed = push_number(k, v, &mut chunk, &mut w, &mut frames).err();
                }
            });
        } else {
            store.for_each_number(|k, v| {
                written += 1;
                if failed.is_none() {
                    failed = push_number(k, v, &mut chunk, &mut w, &mut frames).err();
                }
            });
        }
        debug_assert_eq!(written, count, "the numbers of cube {i}");
        store.for_each_text(|k, v| {
            if failed.is_some() {
                return;
            }
            chunk.text_coords.extend_from_slice(k);
            chunk.text_values.push(v.to_string());
            if chunk.text_values.len() >= CHUNK {
                if let Err(e) = flush(&mut chunk, &mut w, &mut frames) {
                    failed = Some(e);
                }
            }
        });
        if let Some(e) = failed {
            return Err(e);
        }
        flush(&mut chunk, &mut w, &mut frames)?;
        debug_assert!(arity == 0 || chunk.numeric_coords.len().is_multiple_of(arity.max(1)));
    }
    frame(&mut w, END, &frames)?;
    if let Some(files) = files {
        files.sync();
    }
    Ok(w)
}

/// Reads an image a frame at a time: the header, then every cells frame
/// (`runs`: where the run files the image refers to are, and, for an
/// image made elsewhere, the id each of its files has here).
pub(crate) fn read_image<R: Read>(
    mut r: R,
    runs: Option<(&Path, Option<&std::collections::HashMap<u64, u64>>)>,
    on_header: impl FnOnce(CheckpointData) -> Result<()>,
    mut on_cells: impl FnMut(CellChunk) -> Result<()>,
) -> Result<()> {
    let mut magic = [0u8; 12];
    r.read_exact(&mut magic).map_err(|_| Error::Stored("not an image".into()))?;
    if &magic[..8] != MAGIC {
        return Err(Error::Stored("not an image".into()));
    }
    let version = u32::from_le_bytes(magic[8..12].try_into().unwrap());
    if version != VERSION {
        return Err(Error::Stored(another_version("image", version, VERSION)));
    }
    let mut on_header = Some(on_header);
    let mut catalog: Option<Assembling> = None;
    let mut tables = TablesIn::default();
    // The model goes to the caller when its last piece is in: before the
    // first frame of cells.
    fn deliver<F: FnOnce(CheckpointData) -> Result<()>>(
        catalog: &mut Option<Assembling>,
        on_header: &mut Option<F>,
    ) -> Result<()> {
        match (catalog.take(), on_header.take()) {
            (Some(catalog), Some(on_header)) => on_header(catalog.finish()),
            (None, None) => Ok(()),
            _ => Err(Error::Stored("image: cells before the header".into())),
        }
    }
    let mut frames = 0u64;
    loop {
        let (kind, buf) = read_frame(&mut r)?;
        let decode = |e: ciborium::de::Error<std::io::Error>| Error::Stored(format!("image decode: {e}"));
        match kind {
            HEADER => {
                if catalog.is_some() || on_header.is_none() {
                    return Err(Error::Stored("image: two headers".into()));
                }
                catalog = Some(Assembling::new(ciborium::from_reader(&buf[..]).map_err(decode)?));
            }
            CATALOG => {
                let catalog =
                    catalog.as_mut().ok_or_else(|| Error::Stored("image: a piece of the model out of place".into()))?;
                catalog.add(ciborium::from_reader(&buf[..]).map_err(decode)?)?;
            }
            CELLS => {
                deliver(&mut catalog, &mut on_header)?;
                on_cells(ciborium::from_reader(&buf[..]).map_err(decode)?)?;
            }
            NUMBERS => {
                deliver(&mut catalog, &mut on_header)?;
                on_cells(decode_numbers(&buf)?)?;
            }
            RUN => {
                deliver(&mut catalog, &mut on_header)?;
                on_cells(decode_run(&buf)?)?;
            }
            RUNREF => {
                deliver(&mut catalog, &mut on_header)?;
                let mut c = Cursor { buf: &buf, pos: 0 };
                let (cube, run, _count) = (c.u32()?, c.u32()?, c.u32()?);
                let (file, live) = (c.u64()?, c.u64()?);
                let (dir, ids) = runs.ok_or_else(|| Error::Stored("image: a run file outside a checkpoint".into()))?;
                let file = local_file(ids, file)?;
                // The file mapped as this store's run number `run`.
                let data = crate::store::open_run_file(&run_file_path(dir, file))?;
                on_cells(CellChunk { cube, run_file: Some(RunRef { run, live, file, data }), ..Default::default() })?;
            }
            FILTERREF => {
                deliver(&mut catalog, &mut on_header)?;
                let mut c = Cursor { buf: &buf, pos: 0 };
                let (cube, file) = (c.u32()?, c.u64()?);
                let (dir, ids) =
                    runs.ok_or_else(|| Error::Stored("image: a filter file outside a checkpoint".into()))?;
                let file = local_file(ids, file)?;
                let (keys, words) = read_filter_file(&filter_file_path(dir, file))?;
                on_cells(CellChunk { cube, filter: Some((keys, words, file)), ..Default::default() })?;
            }
            COUNT => {
                deliver(&mut catalog, &mut on_header)?;
                let mut c = Cursor { buf: &buf, pos: 0 };
                let (cube, count) = (c.u32()?, c.u64()?);
                on_cells(CellChunk { cube, count: Some(count), ..Default::default() })?;
            }
            LAYOUT => {
                deliver(&mut catalog, &mut on_header)?;
                let (cube, layout) = tables.frame(&buf)?;
                on_cells(CellChunk { cube, layout: Some(layout), ..Default::default() })?;
            }
            END => {
                let count: u64 = ciborium::from_reader(&buf[..]).map_err(decode)?;
                if count != frames {
                    return Err(Error::Stored("image: frame count mismatch".into()));
                }
                // (An image without cells: the model is all of it.)
                if catalog.is_some() {
                    deliver(&mut catalog, &mut on_header)?;
                }
                return Ok(());
            }
            k => return Err(Error::Stored(format!("image: unknown frame kind {k}"))),
        }
        frames += 1;
    }
}

/// The id here of a file an image refers to.
fn local_file(ids: Option<&std::collections::HashMap<u64, u64>>, file: u64) -> Result<u64> {
    match ids {
        None => Ok(file),
        Some(ids) => {
            ids.get(&file).copied().ok_or_else(|| Error::Stored(format!("image: file {file} is not among its parts")))
        }
    }
}

// ----- shard snapshots -----

/// A shard's consensus snapshot is a *manifest* file and a directory of
/// *parts*:
///
/// ```text
/// manifest := "SDSNAP1\0" image-len:u64le trailer-len:u32le crc32:u32le
///             image trailer
/// trailer  := count:u32le (filter:u8 id:u64le len:u64le)* crc32:u32le
/// parts    := part-000000, part-000001, ...
/// ```
///
/// The image is a checkpoint's (run refs, filter refs, the recent cells);
/// the parts are the run and filter files it refers to, under other names
/// (hard links: the files stay when checkpoints and merges remove them from
/// the data directory, and cost nothing while the stores still hold them).
/// Sent to another node, a snapshot is one stream: the manifest, then each
/// part's bytes in order. The node receiving it writes the manifest and
/// each part to a file of its own as they arrive, and takes the parts as
/// run files of its own (other names again, under its own ids).
const SNAPSHOT_MAGIC: &[u8; 8] = b"SDSNAP1\0";
const SNAPSHOT_HEAD: u64 = 24;
/// The longest list of parts a snapshot's head may give (17 bytes a part:
/// about four million parts). The head is read from another node's stream
/// and the list is held while it arrives: a length past this is refused,
/// not made room for (up to 4 GiB).
const MOST_LISTED: u64 = 64 << 20;

/// What a snapshot's manifest says of it.
pub(crate) struct SnapshotLayout {
    image: u64,
    /// The manifest's length: where the parts begin in the stream.
    prefix: u64,
    /// Per part: whether it is a filter file, its id where the snapshot
    /// was made, and its length.
    parts: Vec<(bool, u64, u64)>,
}

fn part_path(dir: &Path, i: usize) -> PathBuf {
    dir.join(format!("part-{i:06}"))
}

/// The length of a snapshot stream's head.
pub const SNAPSHOT_STREAM_HEAD: usize = SNAPSHOT_HEAD as usize;

/// From the head of a stream being received: where the list of its parts
/// begins in it and where the manifest ends. `None` for a stream that is
/// not a shard snapshot (it is one file).
pub fn snapshot_stream_manifest(head: &[u8]) -> Option<(u64, u64)> {
    if head.len() < SNAPSHOT_STREAM_HEAD
        || &head[..8] != SNAPSHOT_MAGIC
        || crc32fast::hash(&head[..20]) != u32::from_le_bytes(head[20..24].try_into().unwrap())
    {
        return None;
    }
    let image = u64::from_le_bytes(head[8..16].try_into().unwrap());
    let list = u64::from(u32::from_le_bytes(head[16..20].try_into().unwrap()));
    if list > MOST_LISTED {
        return None;
    }
    let at = SNAPSHOT_HEAD.checked_add(image)?;
    Some((at, at.checked_add(list)?))
}

/// From the list of parts of a stream being received: where each part
/// goes in `dir`, and its length.
pub fn snapshot_stream_parts(list: &[u8], dir: &Path) -> Result<Vec<(PathBuf, u64)>> {
    Ok(parts_listed(list)?.iter().enumerate().map(|(i, (_, _, len))| (part_path(dir, i), *len)).collect())
}

/// The parts a manifest's trailer lists.
fn parts_listed(trailer: &[u8]) -> Result<Vec<(bool, u64, u64)>> {
    let len = trailer.len();
    if len < 8 || crc32fast::hash(&trailer[..len - 4]) != u32::from_le_bytes(trailer[len - 4..].try_into().unwrap()) {
        return Err(Error::Stored("snapshot: list of parts damaged".into()));
    }
    let mut c = Cursor { buf: &trailer[..len - 4], pos: 0 };
    let count = c.u32()? as usize;
    let mut parts = Vec::with_capacity(count.min(1 << 16));
    for _ in 0..count {
        parts.push((c.u8()? != 0, c.u64()?, c.u64()?));
    }
    Ok(parts)
}

/// Another name for a file (a copy where the file system gives none).
pub(crate) fn link_or_copy(from: &Path, to: &Path) -> std::io::Result<()> {
    let _ = fs::remove_file(to);
    // (A copy is a new file: on disk before a checkpoint refers to it as
    // a run file it never writes again. A link is the file that was synced
    // when it was written. Robustness X11.)
    fs::hard_link(from, to).or_else(|_| {
        fs::copy(from, to)?;
        File::open(to)?.sync_all()
    })
}

/// Writes a shard snapshot (see [`SNAPSHOT_MAGIC`]): the manifest at
/// `manifest`, the parts in the new directory `parts`. Runs that have no
/// run file yet are written to one, which the next checkpoint refers to.
/// The caller keeps checkpoints away meanwhile (they remove the files no
/// checkpoint refers to).
pub(crate) fn write_snapshot(
    manifest: &Path,
    parts: &Path,
    header: &CheckpointData,
    stores: &[&crate::store::CellStore],
    files: &RunFiles,
) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    fs::create_dir_all(parts)?;
    let mut w = BufWriter::with_capacity(1 << 20, File::create(manifest)?);
    w.write_all(&[0u8; SNAPSHOT_HEAD as usize])?;
    let mut w = write_image(w, header, stores, Some(files))?;
    let image = w.stream_position()? - SNAPSHOT_HEAD;
    let used = files.used_files();
    let mut trailer = Vec::with_capacity(8 + used.len() * 17);
    put_u32(&mut trailer, used.len() as u32);
    for (i, (filter, id, path)) in used.iter().enumerate() {
        let to = part_path(parts, i);
        link_or_copy(path, &to)?;
        trailer.push(u8::from(*filter));
        put_u64(&mut trailer, *id);
        put_u64(&mut trailer, fs::metadata(&to)?.len());
    }
    let crc = crc32fast::hash(&trailer);
    put_u32(&mut trailer, crc);
    w.write_all(&trailer)?;
    let mut head = Vec::with_capacity(SNAPSHOT_HEAD as usize);
    head.extend_from_slice(SNAPSHOT_MAGIC);
    put_u64(&mut head, image);
    put_u32(&mut head, trailer.len() as u32);
    let crc = crc32fast::hash(&head);
    put_u32(&mut head, crc);
    w.seek(SeekFrom::Start(0))?;
    w.write_all(&head)?;
    w.flush()?;
    w.get_ref().sync_all()?;
    sync_dir(parts);
    Ok(())
}

/// The layout of the snapshot whose manifest (or whole stream) is at
/// `path`; `None` for a file that is not a shard snapshot (a catalog's
/// image).
pub(crate) fn snapshot_layout(path: &Path) -> Result<Option<SnapshotLayout>> {
    use std::io::{Seek, SeekFrom};
    let bad = |what: &str| Error::Stored(format!("snapshot {}: {what}", path.display()));
    let mut f = File::open(path)?;
    let mut head = [0u8; SNAPSHOT_HEAD as usize];
    if f.read_exact(&mut head).is_err() || &head[..8] != SNAPSHOT_MAGIC {
        return Ok(None);
    }
    if crc32fast::hash(&head[..20]) != u32::from_le_bytes(head[20..24].try_into().unwrap()) {
        return Err(bad("header damaged"));
    }
    let image = u64::from_le_bytes(head[8..16].try_into().unwrap());
    let len = u32::from_le_bytes(head[16..20].try_into().unwrap()) as usize;
    if len as u64 > MOST_LISTED {
        return Err(bad("its list of parts is longer than any snapshot's"));
    }
    let at = SNAPSHOT_HEAD.checked_add(image).ok_or_else(|| bad("malformed"))?;
    f.seek(SeekFrom::Start(at))?;
    let mut trailer = vec![0u8; len];
    f.read_exact(&mut trailer).map_err(|_| bad("truncated"))?;
    let parts = parts_listed(&trailer).map_err(|_| bad("list of parts damaged"))?;
    Ok(Some(SnapshotLayout { image, prefix: at + len as u64, parts }))
}

/// The files a snapshot's stream is made of, in order, with the bytes each
/// gives it: the manifest and its parts (for a file that is not a shard
/// snapshot, the file).
pub fn snapshot_files(manifest: &Path, parts: &Path) -> Result<Vec<(PathBuf, u64)>> {
    let Some(layout) = snapshot_layout(manifest)? else {
        return Ok(vec![(manifest.to_path_buf(), fs::metadata(manifest)?.len())]);
    };
    let mut out = vec![(manifest.to_path_buf(), layout.prefix)];
    for (i, (_, _, len)) in layout.parts.iter().enumerate() {
        let path = part_path(parts, i);
        if fs::metadata(&path).map_or(true, |m| m.len() != *len) {
            return Err(Error::Stored(format!(
                "snapshot {}: part {i} is missing or not as it was written",
                manifest.display()
            )));
        }
        out.push((path, *len));
    }
    Ok(out)
}

/// Takes the parts of a snapshot received from another node (its manifest
/// at `manifest`, its parts in `parts`, each a file of its own) as run and
/// filter files of the data directory: another name for each, under a new
/// id. Gives the layout and the new id of every file. The caller keeps
/// checkpoints away until the stores hold the runs.
pub(crate) fn adopt_snapshot(
    manifest: &Path,
    runs: &Path,
    parts: &Path,
    next: &std::sync::atomic::AtomicU64,
) -> Result<(SnapshotLayout, std::collections::HashMap<u64, u64>)> {
    let bad = |what: String| Error::Stored(format!("snapshot {}: {what}", manifest.display()));
    let layout = snapshot_layout(manifest)?.ok_or_else(|| bad("not a shard snapshot".into()))?;
    if fs::metadata(manifest)?.len() != layout.prefix {
        return Err(bad("the manifest is not of the length it gives".into()));
    }
    // Every part there and whole before any is taken.
    for (i, (_, _, len)) in layout.parts.iter().enumerate() {
        if fs::metadata(part_path(parts, i)).map_or(true, |m| m.len() != *len) {
            return Err(bad(format!("part {i} is missing or cut short")));
        }
    }
    fs::create_dir_all(runs)?;
    let mut ids = std::collections::HashMap::new();
    let mut taken = Vec::with_capacity(layout.parts.len());
    for (i, (filter, id, _)) in layout.parts.iter().enumerate() {
        let new = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = if *filter { filter_file_path(runs, new) } else { run_file_path(runs, new) };
        taken.push((part_path(parts, i), path));
        ids.insert(*id, new);
    }
    // (Listed before any is there: see `note_unnamed`.)
    let names: Vec<String> =
        taken.iter().filter_map(|(_, p)| p.file_name().and_then(|n| n.to_str()).map(str::to_string)).collect();
    note_unnamed(runs, &names)?;
    for (from, to) in &taken {
        link_or_copy(from, to)?;
    }
    sync_dir(runs);
    sync_dir(parts);
    Ok((layout, ids))
}

/// The list of the run and filter files that no checkpoint names yet
/// (beside the directory of run files), where none names them at all: the
/// parts a snapshot's install takes, and the run files the first
/// checkpoint or a snapshot built before it writes. A node stopped before
/// a checkpoint names them held run files with no checkpoint, which the
/// open takes for a checkpoint that was lost, and did not open.
const UNNAMED: &str = "runs.unnamed";

/// Lists files (names in the directory of run files `runs`) as written
/// and named by no checkpoint, on disk before they are written.
fn note_unnamed(runs: &Path, names: &[String]) -> Result<()> {
    let marker = runs.with_file_name(UNNAMED);
    let mut f = fs::OpenOptions::new().create(true).append(true).open(&marker)?;
    let mut list = String::new();
    for name in names {
        list.push_str(name);
        list.push('\n');
    }
    f.write_all(list.as_bytes())?;
    f.sync_all()?;
    if let Some(dir) = marker.parent() {
        sync_dir(dir);
    }
    Ok(())
}

/// A checkpoint is written: the files listed are named by it, or no
/// longer used (it removes those).
pub(crate) fn named(dir: &Path) {
    if fs::remove_file(dir.join(UNNAMED)).is_ok() {
        sync_dir(dir);
    }
}

/// At open: the files listed as named by no checkpoint (see `UNNAMED`).
/// With no checkpoint at all nothing needs them (the logs hold what the
/// database has; an install that did not get to its checkpoint is not
/// part of it, and its snapshot is sent again), and they are removed.
/// With a checkpoint, those it does not name are removed by the next one.
/// Gives the names of the files removed (a file still open elsewhere can
/// stay listed in its directory until it is closed).
pub(crate) fn remove_unnamed(dir: &Path, has_checkpoint: bool) -> Result<Vec<String>> {
    let marker = dir.join(UNNAMED);
    let Ok(list) = fs::read_to_string(&marker) else { return Ok(Vec::new()) };
    let mut removed = Vec::new();
    if !has_checkpoint {
        let runs = runs_dir(dir);
        for name in list.lines().filter(|n| run_file_id(Path::new(n)).is_some() && !n.contains(['/', '\\'])) {
            match fs::remove_file(runs.join(name)) {
                Ok(()) => removed.push(name.to_string()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        sync_dir(&runs);
        tracing::warn!(dir = %dir.display(), files = removed.len(), "removed run files no checkpoint named (written before the first checkpoint, or by a snapshot install that did not finish)");
    }
    fs::remove_file(&marker)?;
    sync_dir(dir);
    Ok(removed)
}

/// The catalog LSN a shard's snapshot was taken at (see
/// `CheckpointData::catalog_lsn`; 0 for one that does not say).
pub(crate) fn snapshot_catalog_lsn(manifest: &Path) -> Result<u64> {
    let layout = snapshot_layout(manifest)?
        .ok_or_else(|| Error::Stored(format!("snapshot {}: not a shard snapshot", manifest.display())))?;
    let mut r = snapshot_image(manifest, &layout)?;
    let mut magic = [0u8; 12];
    r.read_exact(&mut magic).map_err(|_| Error::Stored("not an image".into()))?;
    if &magic[..8] != MAGIC {
        return Err(Error::Stored("not an image".into()));
    }
    let (kind, buf) = read_frame(&mut r)?;
    if kind != HEADER {
        return Err(Error::Stored("image: no header".into()));
    }
    let head: Head = ciborium::from_reader(&buf[..]).map_err(|e| Error::Stored(format!("image decode: {e}")))?;
    Ok(head.catalog_lsn)
}

/// The image of the snapshot at `path`, to read.
pub(crate) fn snapshot_image(path: &Path, layout: &SnapshotLayout) -> Result<impl Read> {
    use std::io::{Seek, SeekFrom};
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(SNAPSHOT_HEAD))?;
    Ok(BufReader::with_capacity(1 << 20, f.take(layout.image)))
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CubeSnapshot {
    pub name: String,
    pub dimensions: Vec<String>,
    /// Flattened coordinates, `dimensions.len()` ids per cell.
    pub numeric_coords: Vec<ElementId>,
    pub numeric_values: Vec<f64>,
    pub text_coords: Vec<ElementId>,
    pub text_values: Vec<String>,
    pub created_ms: u64,
    pub data_updated_ms: u64,
    /// Shard owning the cube.
    pub shard: u32,
    #[serde(deserialize_with = "crate::stored::required")]
    pub rules: Option<String>,
    pub views: Vec<crate::view::View>,
    /// The move that last brought the cube to its shard.
    #[serde(deserialize_with = "crate::stored::required")]
    pub moved: Option<crate::cube::Moved>,
}

/// A two-phase transaction a shard has prepared.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreparedTx {
    pub shard: u32,
    pub writes: Vec<crate::ops::NamedCells>,
    /// When it was prepared (ms since the epoch).
    pub since_ms: u64,
}

/// The model of an image. What can be large is shared with the model it
/// was taken from, and written from there a piece at a time (the whole of
/// it was copied into structures of its own, then into one buffer: two to
/// three times the model's dimensions, sandbox cells, annotations and
/// processes at every checkpoint, and no image past 4 GB of them. Memory
/// audit 18.)
pub(crate) struct CheckpointData {
    pub users: Vec<crate::security::UserInfo>,
    /// Cell annotations, in creation order.
    pub annotations: Vec<Arc<crate::annotation::Annotation>>,
    /// Sandboxes with their changed cells.
    pub sandboxes: Vec<Arc<crate::sandbox::Sandbox>>,
    /// Private views: (user, cube, views).
    pub private_views: Vec<(String, String, Vec<crate::view::View>)>,
    /// Private subsets: (user, dimension, hierarchy, subsets).
    pub private_subsets: Vec<(String, String, String, Vec<crate::dimension::Subset>)>,
    /// Data spreading holds: (user, cube, holds).
    pub holds: Vec<(String, String, crate::spread::Holds)>,
    /// Processes in creation order.
    pub processes: Vec<Arc<crate::ti::Process>>,
    /// Chores in creation order.
    pub chores: Vec<Arc<crate::ti::Chore>>,
    /// Object locks: (target, owner).
    pub locks: Vec<(crate::ops::LockTarget, String)>,
    /// Data reservations, newest first.
    pub reservations: Vec<crate::reservation::Reservation>,
    /// Prepared two-phase transactions (of the shards in the image).
    pub prepared: Vec<(String, PreparedTx)>,
    /// Two-phase decisions (catalog).
    pub decisions: Vec<(String, bool)>,
    /// The decisions shards have yet to acknowledge, with those shards.
    pub awaiting: Vec<(String, Vec<u32>)>,
    /// When the newest decision let go began (see `Model::decisions_dropped`).
    pub decisions_dropped: u64,
    pub cluster: Option<crate::config::ClusterMembership>,
    pub lsn: u64,
    pub dimensions: Vec<Arc<Dimension>>,
    pub cubes: Vec<CubeSnapshot>,
    /// The attribute cubes that have rules or views (made with their
    /// dimensions, their values in those).
    pub attribute_cubes: Vec<CubeSnapshot>,
    /// Last LSN of each shard log covered by the checkpoint.
    pub shard_lsns: Vec<(u32, u64)>,
    /// A shard's snapshot: the catalog LSN the node it was taken on had
    /// applied (its cubes are those of that catalog). 0 elsewhere.
    pub catalog_lsn: u64,
}

/// The header frame as written: what is small of the model.
#[derive(Serialize)]
struct HeadOut<'a> {
    lsn: u64,
    shard_lsns: &'a [(u32, u64)],
    cluster: &'a Option<crate::config::ClusterMembership>,
    decisions: &'a [(String, bool)],
    awaiting: &'a [(String, Vec<u32>)],
    decisions_dropped: u64,
    locks: &'a [(crate::ops::LockTarget, String)],
    reservations: &'a [crate::reservation::Reservation],
    cubes: &'a [CubeSnapshot],
    attribute_cubes: &'a [CubeSnapshot],
    #[serde(skip_serializing_if = "is_zero")]
    catalog_lsn: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The header frame as read (the fields of `HeadOut`).
#[derive(Deserialize)]
struct Head {
    lsn: u64,
    shard_lsns: Vec<(u32, u64)>,
    #[serde(deserialize_with = "crate::stored::required")]
    cluster: Option<crate::config::ClusterMembership>,
    decisions: Vec<(String, bool)>,
    awaiting: Vec<(String, Vec<u32>)>,
    decisions_dropped: u64,
    locks: Vec<(crate::ops::LockTarget, String)>,
    reservations: Vec<crate::reservation::Reservation>,
    cubes: Vec<CubeSnapshot>,
    attribute_cubes: Vec<CubeSnapshot>,
    #[serde(default)]
    catalog_lsn: u64,
}

/// A catalog frame as written: a piece of the model.
#[derive(Serialize)]
enum PieceOut<'a> {
    Users(&'a [crate::security::UserInfo]),
    Annotations(&'a [Arc<crate::annotation::Annotation>]),
    /// A sandbox; its cells follow.
    Sandbox {
        name: &'a str,
        owner: &'a str,
        shared_with: &'a [String],
        revision: u64,
    },
    /// Cells of the sandbox before, in a cube.
    SandboxCells(&'a str, &'a [&'a crate::ops::CellWrite]),
    PrivateViews(&'a (String, String, Vec<crate::view::View>)),
    PrivateSubsets(&'a (String, String, String, Vec<crate::dimension::Subset>)),
    Holds(&'a (String, String, crate::spread::Holds)),
    Process(&'a crate::ti::Process),
    Chores(&'a [Arc<crate::ti::Chore>]),
    Prepared(&'a (String, PreparedTx)),
    Dimension(&'a DimensionPiece),
}

/// A catalog frame as read (the variants of `PieceOut`).
#[derive(Deserialize)]
enum Piece {
    Users(Vec<crate::security::UserInfo>),
    Annotations(Vec<Arc<crate::annotation::Annotation>>),
    Sandbox { name: String, owner: String, shared_with: Vec<String>, revision: u64 },
    SandboxCells(String, Vec<crate::ops::CellWrite>),
    PrivateViews((String, String, Vec<crate::view::View>)),
    PrivateSubsets((String, String, String, Vec<crate::dimension::Subset>)),
    Holds((String, String, crate::spread::Holds)),
    Process(Arc<crate::ti::Process>),
    Chores(Vec<Arc<crate::ti::Chore>>),
    Prepared((String, PreparedTx)),
    Dimension(DimensionPiece),
}

/// Users, annotations and chores go this many a frame.
const SMALL_ITEMS: usize = 1024;

/// Writes the header and the model's pieces.
fn write_catalog<W: Write>(w: &mut W, d: &CheckpointData, frames: &mut u64) -> Result<()> {
    let head = HeadOut {
        lsn: d.lsn,
        shard_lsns: &d.shard_lsns,
        cluster: &d.cluster,
        decisions: &d.decisions,
        awaiting: &d.awaiting,
        decisions_dropped: d.decisions_dropped,
        locks: &d.locks,
        reservations: &d.reservations,
        cubes: &d.cubes,
        attribute_cubes: &d.attribute_cubes,
        catalog_lsn: d.catalog_lsn,
    };
    frame(w, HEADER, &head)?;
    *frames += 1;
    let mut put = |piece: PieceOut| -> Result<()> {
        *frames += 1;
        frame(w, CATALOG, &piece)
    };
    for users in d.users.chunks(SMALL_ITEMS) {
        put(PieceOut::Users(users))?;
    }
    for annotations in d.annotations.chunks(SMALL_ITEMS) {
        put(PieceOut::Annotations(annotations))?;
    }
    for s in &d.sandboxes {
        put(PieceOut::Sandbox { name: &s.name, owner: &s.owner, shared_with: &s.shared_with, revision: s.revision() })?;
        s.each_cube_changes(CHUNK, |cube, cells| put(PieceOut::SandboxCells(cube, cells)))?;
    }
    for v in &d.private_views {
        put(PieceOut::PrivateViews(v))?;
    }
    for s in &d.private_subsets {
        put(PieceOut::PrivateSubsets(s))?;
    }
    for h in &d.holds {
        put(PieceOut::Holds(h))?;
    }
    for p in &d.processes {
        put(PieceOut::Process(p))?;
    }
    for chores in d.chores.chunks(SMALL_ITEMS) {
        put(PieceOut::Chores(chores))?;
    }
    for p in &d.prepared {
        put(PieceOut::Prepared(p))?;
    }
    for dimension in &d.dimensions {
        dimension.pieces(&mut |piece| put(PieceOut::Dimension(&piece)))?;
    }
    Ok(())
}

/// The model of an image being read, put together from its pieces.
struct Assembling {
    data: CheckpointData,
    dimension: Option<DimensionBuilder>,
    /// The sandbox whose cells are coming, and the revision it is to have.
    sandbox: Option<(crate::sandbox::Sandbox, u64)>,
}

impl Assembling {
    fn new(head: Head) -> Self {
        Assembling {
            data: CheckpointData {
                users: Vec::new(),
                annotations: Vec::new(),
                sandboxes: Vec::new(),
                private_views: Vec::new(),
                private_subsets: Vec::new(),
                holds: Vec::new(),
                processes: Vec::new(),
                chores: Vec::new(),
                locks: head.locks,
                reservations: head.reservations,
                prepared: Vec::new(),
                decisions: head.decisions,
                awaiting: head.awaiting,
                decisions_dropped: head.decisions_dropped,
                cluster: head.cluster,
                lsn: head.lsn,
                dimensions: Vec::new(),
                cubes: head.cubes,
                attribute_cubes: head.attribute_cubes,
                shard_lsns: head.shard_lsns,
                catalog_lsn: head.catalog_lsn,
            },
            dimension: None,
            sandbox: None,
        }
    }

    fn add(&mut self, piece: Piece) -> Result<()> {
        match piece {
            Piece::Users(users) => self.data.users.extend(users),
            Piece::Annotations(annotations) => self.data.annotations.extend(annotations),
            Piece::Sandbox { name, owner, shared_with, revision } => {
                self.close_sandbox();
                let mut sandbox = crate::sandbox::Sandbox::new(&owner, &name);
                sandbox.shared_with = shared_with;
                self.sandbox = Some((sandbox, revision));
            }
            Piece::SandboxCells(cube, cells) => {
                let (sandbox, _) =
                    self.sandbox.as_mut().ok_or_else(|| Error::Stored("image: cells before their sandbox".into()))?;
                // (An image holds each cell of a sandbox's cube once.)
                sandbox.write_distinct(&cube, cells);
            }
            Piece::PrivateViews(views) => self.data.private_views.push(views),
            Piece::PrivateSubsets(subsets) => self.data.private_subsets.push(subsets),
            Piece::Holds(holds) => self.data.holds.push(holds),
            Piece::Process(process) => self.data.processes.push(process),
            Piece::Chores(chores) => self.data.chores.extend(chores),
            Piece::Prepared(prepared) => self.data.prepared.push(prepared),
            Piece::Dimension(DimensionPiece::Start { name, attributes }) => {
                self.close_dimension();
                self.dimension = Some(DimensionBuilder::new(name, attributes));
            }
            Piece::Dimension(piece) => self
                .dimension
                .as_mut()
                .ok_or_else(|| Error::Stored("image: a piece before its dimension".into()))?
                .add(piece)?,
        }
        Ok(())
    }

    fn close_sandbox(&mut self) {
        if let Some((mut sandbox, revision)) = self.sandbox.take() {
            sandbox.set_revision(revision);
            self.data.sandboxes.push(Arc::new(sandbox));
        }
    }

    fn close_dimension(&mut self) {
        if let Some(builder) = self.dimension.take() {
            self.data.dimensions.push(Arc::new(builder.finish()));
        }
    }

    fn finish(mut self) -> CheckpointData {
        self.close_sandbox();
        self.close_dimension();
        self.data
    }
}

/// Why a file of format `version` (of a log or an `image`) is refused
/// where this one reads `reads`: formats are not kept across versions in
/// the beta.
pub(crate) fn another_version(what: &str, version: u32, reads: u32) -> String {
    format!(
        "unsupported {what} version {version}: written by another version of SalTyDB (this one reads {what} version {reads}). Formats are not kept across versions in the beta: make the data folder again with this version (port the model in again)"
    )
}

/// Whether the image at `path` is of another format than this version reads.
pub(crate) fn of_another_version(path: &Path) -> bool {
    let mut head = [0u8; 12];
    std::fs::File::open(path).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head)).is_ok()
        && &head[..8] == MAGIC
        && u32::from_le_bytes(head[8..12].try_into().unwrap()) != VERSION
}

pub(crate) fn checkpoint_path(dir: &Path, lsn: u64) -> PathBuf {
    dir.join(format!("checkpoint-{lsn:020}.sdcp"))
}

pub(crate) fn list_checkpoints(dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let mut out = Vec::new();
    if !dir.exists() {
        return Ok(out);
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if let Some(num) = name.strip_prefix("checkpoint-").and_then(|r| r.strip_suffix(".sdcp")) {
            if let Ok(lsn) = num.parse::<u64>() {
                out.push((lsn, path));
            }
        }
    }
    out.sort_by_key(|(l, _)| *l);
    Ok(out)
}

/// Writes a checkpoint file (see the module docs), streamed from the stores.
pub(crate) fn write(
    dir: &Path,
    header: &CheckpointData,
    stores: &[&crate::store::CellStore],
    files: &RunFiles,
) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let final_path = checkpoint_path(dir, header.lsn);
    let tmp = final_path.with_extension("sdcp.tmp");
    {
        let file = File::create(&tmp)?;
        let mut w = write_image(BufWriter::with_capacity(1 << 20, file), header, stores, Some(files))?;
        w.flush()?;
        w.get_ref().sync_all()?;
    }
    crate::wal::rename_over(&tmp, &final_path)?;
    sync_dir(dir);
    Ok(final_path)
}

/// An image read back with every cube's cells in its snapshot.
pub(crate) fn decode(r: impl Read) -> Result<CheckpointData> {
    let mut data: Option<CheckpointData> = None;
    let cubes = std::cell::RefCell::new(Vec::<CubeSnapshot>::new());
    let mut layouts = std::collections::HashMap::new();
    read_image(
        r,
        None,
        |mut h| {
            *cubes.borrow_mut() = std::mem::take(&mut h.cubes);
            data = Some(h);
            Ok(())
        },
        |c| {
            let mut cubes = cubes.borrow_mut();
            let s = cubes.get_mut(c.cube as usize).ok_or_else(|| Error::Stored("image: unknown cube".into()))?;
            // A run's cells in the order they are applied: runs oldest
            // first, then the cells after them (zeros remove).
            if let Some(layout) = c.layout {
                layouts.insert(c.cube, layout);
                return Ok(());
            }
            if let Some(run) = &c.run {
                run.for_each_cell(layouts.get(&c.cube), |k, v| {
                    s.numeric_coords.extend_from_slice(k);
                    s.numeric_values.push(v);
                })?;
            }
            s.numeric_coords.extend(c.numeric_coords);
            s.numeric_values.extend(c.numeric_values);
            s.text_coords.extend(c.text_coords);
            s.text_values.extend(c.text_values);
            Ok(())
        },
    )?;
    let mut data = data.ok_or_else(|| Error::Stored("image: no header".into()))?;
    data.cubes = cubes.into_inner();
    Ok(data)
}

/// Reads a checkpoint file a frame at a time.
pub(crate) fn read(
    path: &Path,
    on_header: impl FnOnce(CheckpointData) -> Result<()>,
    on_cells: impl FnMut(CellChunk) -> Result<()>,
) -> Result<()> {
    let file = File::open(path)?;
    let runs = path.parent().map(runs_dir);
    read_image(BufReader::with_capacity(1 << 20, file), runs.as_deref().map(|r| (r, None)), on_header, on_cells)
        .map_err(|e| Error::Stored(format!("{}: {e}", path.display())))
}

#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}

#[cfg(test)]
mod numbers_tests {
    use super::*;

    /// A snapshot head whose list of parts is longer than any snapshot's
    /// (its checksum right) is not taken as one: neither as a stream
    /// arrives from another node nor as a received manifest is read, no
    /// room is made for the list it gives.
    #[test]
    fn a_snapshot_head_giving_a_huge_list_is_refused() {
        let head = |list: u32| {
            let mut head = Vec::with_capacity(SNAPSHOT_HEAD as usize);
            head.extend_from_slice(SNAPSHOT_MAGIC);
            put_u64(&mut head, 100);
            put_u32(&mut head, list);
            let crc = crc32fast::hash(&head);
            put_u32(&mut head, crc);
            head
        };
        assert_eq!(snapshot_stream_manifest(&head(40)), Some((124, 164)));
        assert_eq!(snapshot_stream_manifest(&head(u32::MAX)), None);
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("manifest");
        let mut bytes = head(u32::MAX);
        bytes.resize(200, 0);
        fs::write(&manifest, &bytes).unwrap();
        let refused = snapshot_layout(&manifest).err().expect("refused").to_string();
        assert!(refused.contains("longer than any snapshot"), "{refused}");
    }

    /// An image writes each element order once: the layout of a second
    /// cube with the same order refers to the table written (memory audit
    /// 13), and reads back as the same tables, shared.
    #[test]
    fn an_order_shared_by_cubes_is_written_once() {
        let big: Vec<ElementId> = (0..20_000).rev().collect();
        let small: Vec<ElementId> = (0..30).map(|i| i * 7 % 30).collect();
        let a = crate::store::Layout::from_tables(vec![big.clone(), small.clone()]).unwrap();
        let b = crate::store::Layout::from_tables(vec![(0..5).collect(), big.clone()]).unwrap();
        assert!(Arc::ptr_eq(&a.tables()[0], &b.tables()[1]), "held once");
        let mut out = TablesOut::default();
        let (fa, fb, fa2) = (out.frame(0, &a), out.frame(1, &b), out.frame(2, &a));
        assert!(fa.len() > big.len() * 4);
        assert!(fb.len() < 64, "{} bytes", fb.len());
        assert!(fa2.len() < 64, "{} bytes", fa2.len());
        let mut tin = TablesIn::default();
        let (ca, la) = tin.frame(&fa).unwrap();
        let (cb, lb) = tin.frame(&fb).unwrap();
        let (ca2, la2) = tin.frame(&fa2).unwrap();
        assert_eq!((ca, cb, ca2), (0, 1, 2));
        assert_eq!(la.tables()[0][..], big[..]);
        assert_eq!(la.tables()[1][..], small[..]);
        assert_eq!(lb.tables()[1][..], big[..]);
        assert_eq!(lb.tables()[0][..], [0, 1, 2, 3, 4]);
        assert!(*la == *a && *lb == *b && *la2 == *a);
        // A reference to a table not written is refused.
        let mut bad = Vec::new();
        for x in [0, 1, TABLE_WRITTEN, 9] {
            put_u32(&mut bad, x);
        }
        assert!(TablesIn::default().frame(&bad).is_err());
    }

    fn round_trip(arity: usize, coords: Vec<ElementId>, values: Vec<f64>) -> usize {
        let bytes = encode_numbers(7, arity, &coords, &values);
        let chunk = decode_numbers(&bytes).unwrap();
        assert_eq!(chunk.cube, 7);
        assert_eq!(chunk.numeric_coords, coords);
        assert_eq!(chunk.numeric_values.len(), values.len());
        for (a, b) in chunk.numeric_values.iter().zip(&values) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
        bytes.len()
    }

    /// Numbers frames decode to the cells encoded: packed keys (sorted and
    /// unsorted), per-dimension deltas for wide coordinates, and every kind of
    /// value block.
    #[test]
    fn numbers_frames_round_trip() {
        let mut seed = 7u64;
        let mut rnd = |n: u64| {
            seed = crate::xorshift(seed);
            seed % n
        };
        let mut cells: Vec<[u32; 4]> =
            (0..5000).map(|_| [rnd(2000) as u32, rnd(2000) as u32, rnd(2000) as u32, rnd(50) as u32]).collect();
        cells.sort_by_key(|c| (c[3], c[2], c[1], c[0]));
        cells.dedup();
        let coords: Vec<ElementId> = cells.iter().flatten().copied().collect();
        let mut values: Vec<f64> = (0..cells.len()).map(|i| (i % 100 + 1) as f64).collect();
        values[3] = 0.25;
        values[200] = f64::NAN;
        values[300] = 1234.56;
        values[1000] = -0.0;
        let n = cells.len();
        let size = round_trip(4, coords.clone(), values.clone());
        assert!(size < n * 6, "{size} bytes for {n} cells");
        // Unsorted cells still decode.
        let mut rev = coords.clone();
        rev.reverse();
        round_trip(4, rev, values.clone());
        // Wide coordinates (5 x 30 bits).
        let wide: Vec<ElementId> = (0..500).flat_map(|i| [i, 1 << 29, i * 3, 7, 1_000_000_000]).collect();
        round_trip(5, wide, (0..500).map(|i| i as f64 * 0.001).collect());
        round_trip(2, Vec::new(), Vec::new());
    }
}

#[cfg(test)]
mod stored_fields_tests {
    use serde::de::DeserializeOwned;
    use serde::Serialize;

    /// Whether `value`, written out and read back without its field `field`,
    /// is refused.
    fn refused_without<T: Serialize + DeserializeOwned>(value: &T, field: &str) -> bool {
        let mut v = ciborium::Value::serialized(value).unwrap();
        let ciborium::Value::Map(entries) = &mut v else { panic!("a map") };
        let before = entries.len();
        entries.retain(|(k, _)| k.as_text() != Some(field));
        assert_eq!(entries.len() + 1, before, "{field} written");
        let mut bytes = Vec::new();
        ciborium::into_writer(&v, &mut bytes).unwrap();
        ciborium::from_reader::<T, _>(&bytes[..]).is_err()
    }

    /// What images, logs and consensus entries hold is written whole and
    /// read whole: a field left out is refused, not taken as its default
    /// (the formats are versioned, and a file of another version is refused
    /// before its frames are read).
    #[test]
    fn a_stored_field_left_out_is_refused() {
        let cube = super::CubeSnapshot {
            name: "C".into(),
            dimensions: vec!["A".into()],
            numeric_coords: Vec::new(),
            numeric_values: Vec::new(),
            text_coords: Vec::new(),
            text_values: Vec::new(),
            created_ms: 1,
            data_updated_ms: 2,
            shard: 0,
            rules: None,
            views: Vec::new(),
            moved: None,
        };
        // (Its `Option`s: `stored::tests`.)
        for field in ["created_ms", "data_updated_ms", "shard", "views"] {
            assert!(refused_without(&cube, field), "CubeSnapshot.{field}");
        }
        let sandbox = crate::sandbox::SandboxSnapshot { revision: 3, ..Default::default() };
        assert!(refused_without(&sandbox, "revision"), "SandboxSnapshot.revision");
        let view = crate::view::NativeView {
            columns: Vec::new(),
            rows: Vec::new(),
            titles: Vec::new(),
            suppress_empty_columns: false,
            suppress_empty_rows: false,
            format_string: String::new(),
            extract: crate::view::ViewExtract::default(),
        };
        assert!(refused_without(&view, "extract"), "NativeView.extract");
        assert!(
            refused_without(&crate::view::ViewExtract::default(), "skip_consolidated_strings"),
            "ViewExtract.skip_consolidated_strings"
        );
        let record = crate::wal::LogRecord {
            lsn: 1,
            timestamp_us: 1,
            ops: Vec::new(),
            catalog_lsn: 0,
            user: None,
            users: Vec::new(),
            depends: None,
        };
        assert!(refused_without(&record, "catalog_lsn"), "LogRecord.catalog_lsn");
        let named = crate::ops::NamedCells {
            cube: "C".into(),
            cells: Vec::new(),
            add: false,
            meant: Vec::new(),
            coords: Vec::new(),
        };
        for field in ["add", "meant", "coords"] {
            assert!(refused_without(&named, field), "NamedCells.{field}");
        }
    }
    /// The header frame says the cluster's members also where there is no
    /// cluster (as null): one without them is refused.
    #[test]
    fn a_header_without_its_cluster_is_refused() {
        let head = super::HeadOut {
            lsn: 1,
            shard_lsns: &[],
            cluster: &None,
            decisions: &[],
            awaiting: &[],
            decisions_dropped: 0,
            locks: &[],
            reservations: &[],
            cubes: &[],
            attribute_cubes: &[],
            catalog_lsn: 0,
        };
        let (nulls, read) = crate::stored::testing::nulls_and_not_refused::<super::Head>(&head);
        assert_eq!((nulls, read), (vec!["cluster".to_string()], Vec::new()));
    }
}
