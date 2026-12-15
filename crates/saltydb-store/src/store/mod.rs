//! Sparse cell storage.
//!
//! Cells are kept in two hash maps, one per cell type, so a numeric cell costs
//! a key plus an 8 byte `f64` and never carries string machinery. Coordinates
//! (one element id per dimension) are bit-packed into a single `u128` key
//! whenever the dimensions' id spaces fit in 128 bits, which covers the vast
//! majority of planning cubes (e.g. 12 dimensions with up to ~500 elements, or
//! 8 dimensions with up to ~32k elements each). Each dimension gets headroom
//! bits; when a dimension outgrows its slot the store transparently repacks.
//! Cubes that do not fit fall back to boxed `[u32]` keys.

use rustc_hash::FxHashMap;

use crate::mapped::{bytes_of, Buf, Mapping, Plain};
use crate::value::CellValue;
use crate::ElementId;

mod codec;
pub use codec::*;

mod run;
pub use run::*;

mod text;

mod advice;
pub use advice::*;
use text::*;

#[derive(Debug, Clone)]
pub struct CellStore {
    arity: usize,
    codec: Option<KeyCodec>,
    /// Every key held (see [`KeyFilter`]).
    filter: KeyFilter,
    /// Recent numeric writes (zero: removed), sorted into a run once full.
    /// Shared with the copies of the store (a reader's snapshot) and
    /// copied by the first write after one was taken, as the string cells:
    /// a snapshot costs a few reference counts, whatever the store holds.
    buffer: std::sync::Arc<Keys<f64>>,
    /// Sorted runs, oldest first; newer ones take precedence.
    runs: Vec<std::sync::Arc<Run>>,
    /// Runs a merge job holds (see [`Self::merge_job`]).
    in_flight: Vec<std::sync::Arc<Run>>,
    /// When a cell was last written (idle stores merge down to one run).
    last_write: std::time::Instant,
    /// Non-zero numeric cells.
    numeric: usize,
    /// The string cells, in parts shared with the copies of the store.
    text: std::sync::Arc<TextKeys>,
    interned: Interned,
    /// Set while a job re-numbers the keys (see [`Self::relayout_job`]);
    /// the flag tells the job its work is no longer wanted.
    relayout: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Set while a job packs the keys with wider fields ahead of need (see
    /// [`Self::widen_job`]), likewise.
    widening: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

/// Where a store's numeric cells take their bytes (see
/// [`CellStore::footprint`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Footprint {
    /// The buffer of recent writes (a hash map).
    pub buffer: usize,
    /// The sorted runs' keys: block fences, widths and packed offsets (or
    /// the ids of wide keys).
    pub keys: usize,
    /// The headers of the value blocks (24 bytes per 128 values).
    pub value_blocks: usize,
    /// Values packed as scaled integers.
    pub value_words: usize,
    /// Values held as plain `f64`s.
    pub value_raw: usize,
    /// The runs' Bloom filters.
    pub bloom: usize,
    /// The runs' zone maps.
    pub zones: usize,
    /// The store's key filter.
    pub key_filter: usize,
    /// Value blocks by bits per value: 0 (every value the same), 1 to 8,
    /// 9 to 16, 17 to 32, 33 to 64, then plain `f64`s.
    pub value_widths: [usize; 6],
    /// Key blocks by bits per offset: 0, 1 to 8, 9 to 16, 17 to 32, 33 to
    /// 64, 65 to 128.
    pub key_widths: [usize; 6],
}

impl Footprint {
    /// The bucket of plain `f64` blocks in [`Self::value_widths`].
    pub const RAW: usize = 5;

    fn bucket(width: u32) -> usize {
        match width {
            0 => 0,
            1..=8 => 1,
            9..=16 => 2,
            17..=32 => 3,
            33..=64 => 4,
            _ => 5,
        }
    }

    /// Every part together (what [`CellStore::numeric_bytes`] says).
    pub fn total(&self) -> usize {
        self.buffer
            + self.keys
            + self.value_blocks
            + self.value_words
            + self.value_raw
            + self.bloom
            + self.zones
            + self.key_filter
    }
}

/// Follows a run's keys forward for a scan of an older run: asked, in
/// ascending order, whether the run holds a key. It keeps one block of the
/// run unpacked, steps through it key by key, and finds the next block by
/// its first key, so a key costs a comparison or two instead of a packed
/// read per probe (a scan of seven runs of equal size took 144 ns per cell
/// with those, against 10 ns for one run).
struct RunCursor {
    /// The unpacked block (`usize::MAX`: none yet), its keys and the
    /// position of the first key not yet passed.
    block: usize,
    keys: Box<[u128; BLOCK]>,
    len: usize,
    at: usize,
}

impl RunCursor {
    fn new() -> RunCursor {
        RunCursor { block: usize::MAX, keys: Box::new([0; BLOCK]), len: 0, at: 0 }
    }

    /// Whether the run holds `k` (keys asked for never go down).
    #[inline]
    fn holds(&mut self, run: &PackedKeys, k: u128) -> bool {
        if self.block == usize::MAX || self.keys[self.len - 1] < k {
            // The last block from the next one on that begins at or before
            // `k`: looked for in doubling steps, as it is mostly near.
            let start = if self.block == usize::MAX { 0 } else { self.block + 1 };
            let rest = &run.fences[start.min(run.fences.len())..];
            if rest.first().is_none_or(|f| *f > k) {
                return false;
            }
            let mut hi = 1;
            while hi < rest.len() && rest[hi] <= k {
                hi *= 2;
            }
            let lo = hi / 2;
            let ahead = lo + rest[lo..hi.min(rest.len())].partition_point(|f| *f <= k);
            self.block = start + ahead - 1;
            self.len = run.decode_block(self.block, &mut self.keys);
            self.at = 0;
            if self.keys[self.len - 1] < k {
                // Between this block and the next.
                return false;
            }
        }
        // The block's last key is not below `k`, so stepping stops inside
        // it. The first steps are taken without a branch: whether the next
        // key of a run is below the one asked for is a coin toss the
        // processor cannot predict when runs interleave.
        const MASK: usize = BLOCK - 1;
        let keys = &*self.keys;
        let mut at = self.at;
        at += usize::from(keys[at & MASK] < k);
        at += usize::from(keys[at & MASK] < k);
        at += usize::from(keys[at & MASK] < k);
        while keys[at & MASK] < k {
            at += 1;
        }
        self.at = at;
        keys[at & MASK] == k
    }
}

/// One part of a region scan (see [`CellStore::scan_tasks`]).
#[derive(Debug, Clone, Copy)]
pub enum ScanTask {
    /// The hash map layers (recent writes).
    Layers,
    /// Positions `lo..hi` of run `run`, `cells` of them inside the spans
    /// of the region.
    Run { run: usize, lo: usize, hi: usize, cells: usize },
    /// Everything (stores without packed keys).
    All,
}

impl ScanTask {
    /// Stored cells the part visits at most (those of runs).
    pub fn cells(&self) -> usize {
        match self {
            ScanTask::Run { cells, .. } => *cells,
            _ => 0,
        }
    }
}

/// Builds a store from many cells at once (checkpoint loads): numeric cells
/// are collected and sorted into one run instead of passing through the
/// write buffer and merges.
/// Cells a loader collects before adding them to a run.
const LOAD_CHUNK: usize = 1 << 20;

/// Blocks per run frame (1M keys).
const FRAME_BLOCKS: usize = 8192;

mod build;
pub use build::*;

mod maintain;
pub use maintain::*;

enum OwnedKey {
    Narrow(u128),
    Wide(Box<[ElementId]>),
}

impl OwnedKey {
    fn from(k: Key<'_>) -> Self {
        match k {
            Key::Narrow(x) => OwnedKey::Narrow(x),
            Key::Wide(x) => OwnedKey::Wide(x.into()),
        }
    }

    fn as_key(&self) -> Key<'_> {
        match self {
            OwnedKey::Narrow(x) => Key::Narrow(*x),
            OwnedKey::Wide(x) => Key::Wide(x),
        }
    }
}

impl CellStore {
    pub fn new(arity: usize, initial_caps: &[usize]) -> Self {
        debug_assert_eq!(arity, initial_caps.len());
        let codec = KeyCodec::for_capacities(initial_caps);
        let narrow = codec.is_some();
        CellStore {
            arity,
            codec,
            filter: KeyFilter::default(),
            buffer: std::sync::Arc::new(Keys::new(narrow)),
            runs: Vec::new(),
            in_flight: Vec::new(),
            last_write: std::time::Instant::now(),
            numeric: 0,
            text: std::sync::Arc::new(TextKeys::new(narrow)),
            interned: Interned::default(),
            relayout: None,
            widening: None,
        }
    }

    /// This store without its cells: the same keys' layout, nothing stored.
    /// (A filter rebuild under way still collects the keys written from
    /// here on: what it installs then covers them.)
    pub fn emptied(&self) -> CellStore {
        let narrow = self.codec.is_some();
        CellStore {
            arity: self.arity,
            codec: self.codec.clone(),
            filter: KeyFilter { rebuilding: self.filter.rebuilding, ..Default::default() },
            buffer: std::sync::Arc::new(Keys::new(narrow)),
            runs: Vec::new(),
            in_flight: Vec::new(),
            last_write: std::time::Instant::now(),
            numeric: 0,
            text: std::sync::Arc::new(TextKeys::new(narrow)),
            interned: Interned::default(),
            relayout: None,
            widening: None,
        }
    }

    /// A copy for an image (checkpoint, shard snapshot): a clone that keeps
    /// the key filter (a snapshot copy for a reader has none).
    pub fn image_copy(&self) -> CellStore {
        let mut c = self.clone();
        // The bits go along unless a file holds them as they are (then the
        // checkpoint refers to the file).
        let bits = if self.filter.file() != 0 { Default::default() } else { self.filter.bits.clone() };
        c.filter = KeyFilter {
            bits,
            borrowed: true,
            inserted: self.filter.inserted,
            generation: self.filter.generation,
            saved: self.filter.saved.clone(),
            ..Default::default()
        };
        c
    }

    /// A key filter over every key the buffer and the runs hold (superseded
    /// ones too: they are few, and the filter only needs to cover what is
    /// stored). `None` for wide keys.
    fn build_filter(&self) -> Option<KeyFilter> {
        self.codec.as_ref()?;
        let mut hashes = Vec::with_capacity(self.buffer.len() + self.runs.iter().map(|r| r.len()).sum::<usize>());
        if let Keys::Narrow(m) = &*self.buffer {
            hashes.extend(m.keys().map(|k| key_hash(Key::Narrow(*k))));
        }
        for r in &self.runs {
            for i in 0..r.len() {
                hashes.push(key_hash(r.key(i)));
            }
        }
        Some(KeyFilter::build(hashes.len(), hashes.iter().copied()))
    }

    /// Rebuilds the key filter in place (small stores, loads).
    fn rebuild_filter(&mut self) {
        if let Some(f) = self.build_filter() {
            self.filter = f;
        }
    }

    /// Whether the key filter has outgrown itself and no rebuild is under
    /// way; `true` marks one as started (the caller runs
    /// [`Self::rebuild_filter_on`] on a copy, then
    /// [`Self::install_filter`]). Small stores rebuild in place instead.
    pub fn filter_rebuild_due(&mut self) -> bool {
        if self.codec.is_none() || self.filter.rebuilding || !self.filter.full() {
            return false;
        }
        if self.numeric < FILTER_BACKGROUND_CELLS {
            self.rebuild_filter();
            return false;
        }
        self.filter.rebuilding = true;
        true
    }

    /// The new key filter of a copy taken when a rebuild was due, with the
    /// layout it was built for.
    pub fn rebuild_filter_on(copy: &CellStore) -> Option<(KeyCodec, KeyFilterParts)> {
        let codec = copy.codec.as_ref()?;
        let f = copy.build_filter()?;
        Some((codec.clone(), KeyFilterParts { bits: f.bits.to_vec(), inserted: f.inserted }))
    }

    /// Installs a filter rebuilt on a copy: the keys written since go in
    /// too. Dropped when the layout changed meanwhile (the next write
    /// starts over).
    pub fn install_filter(&mut self, built: Option<(KeyCodec, KeyFilterParts)>) {
        let pending = std::mem::take(&mut self.filter.pending);
        self.filter.rebuilding = false;
        let Some((codec, parts)) = built else { return };
        if self.codec.as_ref() != Some(&codec) {
            return;
        }
        let mut f = KeyFilter::new(parts.bits, parts.inserted);
        for h in pending {
            f.insert(h);
        }
        self.filter = f;
    }

    pub fn arity(&self) -> usize {
        self.arity
    }

    pub fn numeric_len(&self) -> usize {
        self.numeric
    }

    pub fn text_len(&self) -> usize {
        self.text.len()
    }

    pub fn is_narrow(&self) -> bool {
        self.codec.is_some()
    }

    /// A loader for a new store (see [`Loader`]).
    /// The sorted runs as frames (oldest run first), for an image; `false`
    /// when the store has none to write this way (wide keys, or no runs),
    /// and then every cell goes through [`Self::for_each_number`].
    /// (The frames go where `f` puts them, with its own errors.)
    pub fn run_frames<E>(&self, mut f: impl FnMut(RunFrame) -> Result<(), E>) -> Result<bool, E> {
        let n = self.image_runs();
        for r in 0..n {
            self.run_frames_at(r, r == 0, &mut f)?;
        }
        Ok(n > 0)
    }

    /// How many runs an image can hold as frames: all of them, or none
    /// (wide keys).
    pub fn image_runs(&self) -> usize {
        if self.codec.is_none() || self.runs.iter().any(|r| !matches!(r.keys, RunKeys::Narrow(_))) {
            0
        } else {
            self.runs.len()
        }
    }

    /// How many runs are mapped from their run files (not held on the heap).
    pub fn mapped_runs(&self) -> usize {
        self.runs
            .iter()
            .filter(|r| matches!(&r.keys, RunKeys::Narrow(k) if k.words.is_mapped() || k.fences.is_mapped()))
            .count()
    }

    /// The run file of run `r` (0: none).
    pub fn run_file(&self, r: usize) -> u64 {
        self.runs[r].file.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Records the file run `r` was written to (shared with every copy of
    /// the store that holds the run).
    pub fn set_run_file(&self, r: usize, id: u64) {
        self.runs[r].file.store(id, std::sync::atomic::Ordering::Relaxed);
    }

    /// The key filter's words and the keys it counts (no words when a file
    /// holds them, see [`Self::key_filter_file`]).
    pub fn key_filter_len(&self) -> (usize, u64) {
        (self.filter.bits.len(), self.filter.inserted as u64)
    }

    /// Hands the key filter's words to `put` a piece at a time (a copy of
    /// the whole filter, 1.5 to 3 bytes a cell, is never made: the words are
    /// shared with the store, which may set bits meanwhile, for keys this
    /// copy does not hold).
    pub fn key_filter_words(&self, mut put: impl FnMut(&[u64]) -> std::io::Result<()>) -> std::io::Result<()> {
        const PIECE: usize = 1 << 21;
        let bits = &self.filter.bits;
        let mut piece = Vec::with_capacity(PIECE.min(bits.len()));
        for start in (0..bits.len()).step_by(PIECE) {
            piece.clear();
            piece.extend((start..(start + PIECE).min(bits.len())).map(|i| bits.word(i)));
            put(&piece)?;
        }
        Ok(())
    }

    /// The file holding the key filter as it is (0: none).
    pub fn key_filter_file(&self) -> u64 {
        self.filter.file()
    }

    /// Records the file the key filter was written to (shared with the store
    /// this one was copied from).
    pub fn set_key_filter_file(&self, id: u64) {
        self.filter.set_file(id);
    }

    /// Writes run `r` (see [`Self::image_runs`]) as a run file: a header
    /// with the key layout, the id of the element order and a table of sections, then the run's arrays
    /// as they are held, each at a 16-byte boundary, so that a store maps
    /// them back without reading them ([`open_run_file`]). Returns the
    /// bytes written.
    pub fn write_run_file(&self, r: usize, w: &mut impl std::io::Write) -> std::io::Result<u64> {
        let codec = self.codec.as_ref().expect("narrow store");
        let run = &self.runs[r];
        let RunKeys::Narrow(keys) = &run.keys else { unreachable!("checked") };
        let vals = &run.values;
        let zones: Vec<u32> = run.zones.iter().flat_map(|z| [z.0, z.1]).collect();
        let sections: [&[u8]; RUN_SECTIONS] = [
            bytes_of(&keys.fences),
            bytes_of(&keys.widths),
            bytes_of(&keys.starts),
            bytes_of(&keys.words),
            bytes_of(&vals.blocks),
            bytes_of(&vals.words),
            bytes_of(&vals.raw),
            bytes_of(&zones),
            bytes_of(&run.bloom),
        ];
        let table = 40 + codec.bits.len().next_multiple_of(8);
        let header = (table + RUN_SECTIONS * 24).next_multiple_of(16);
        let mut head = vec![0u8; header];
        head[..8].copy_from_slice(RUN_FILE_MAGIC);
        head[8..12].copy_from_slice(&(header as u32).to_le_bytes());
        head[16..24].copy_from_slice(&(keys.len() as u64).to_le_bytes());
        head[24..28].copy_from_slice(&(codec.bits.len() as u32).to_le_bytes());
        head[28..32].copy_from_slice(&(RUN_SECTIONS as u32).to_le_bytes());
        head[32..40].copy_from_slice(&codec.layout_id().to_le_bytes());
        head[40..40 + codec.bits.len()].copy_from_slice(&codec.bits);
        let mut offset = header;
        for (i, s) in sections.iter().enumerate() {
            let e = table + i * 24;
            head[e..e + 8].copy_from_slice(&(offset as u64).to_le_bytes());
            head[e + 8..e + 16].copy_from_slice(&(s.len() as u64).to_le_bytes());
            head[e + 16..e + 20].copy_from_slice(&crc32fast::hash(s).to_le_bytes());
            offset = (offset + s.len()).next_multiple_of(16);
        }
        let crc = crc32fast::hash(&head[16..]);
        head[12..16].copy_from_slice(&crc.to_le_bytes());
        w.write_all(&head)?;
        for s in sections {
            w.write_all(s)?;
            w.write_all(&[0u8; 16][..s.len().next_multiple_of(16) - s.len()])?;
        }
        Ok(offset as u64)
    }

    /// The frames of run `r` (see [`Self::image_runs`]), the first with the
    /// store's key filter if asked.
    pub fn run_frames_at<E>(
        &self,
        r: usize,
        with_filter: bool,
        mut f: impl FnMut(RunFrame) -> Result<(), E>,
    ) -> Result<(), E> {
        let codec = self.codec.as_ref().expect("narrow store");
        let bits = codec.bits.clone();
        let arity = codec.shifts.len();
        {
            let run = &self.runs[r];
            let RunKeys::Narrow(keys) = &run.keys else { unreachable!("checked") };
            let vals = &run.values;
            let nblocks = keys.fences.len();
            let mut b0 = 0;
            while b0 < nblocks {
                let b1 = (b0 + FRAME_BLOCKS).min(nblocks);
                let kw0 = (keys.starts[b0] / 64) as usize;
                let kw1 = if b1 < nblocks { (keys.starts[b1] / 64) as usize } else { keys.words.len() };
                // Packed value blocks index the words, raw ones the raw values;
                // both advance with the blocks.
                let first_from = |from: usize, raw: bool| -> Option<u64> {
                    vals.blocks[from..].iter().find(|b| (b.width == RAW) == raw).map(|b| b.start)
                };
                let vw0 = first_from(b0, false).unwrap_or(vals.words.len() as u64 * 64) / 64;
                let vw1 = first_from(b1, false).unwrap_or(vals.words.len() as u64 * 64) / 64;
                let rw0 = first_from(b0, true).unwrap_or(vals.raw.len() as u64);
                let rw1 = first_from(b1, true).unwrap_or(vals.raw.len() as u64);
                let nkeys = (b1 * BLOCK).min(keys.len()) - b0 * BLOCK;
                f(RunFrame {
                    bits: bits.clone(),
                    layout: codec.layout_id(),
                    live: self.numeric as u64,
                    run: r as u32,
                    runs: self.runs.len() as u32,
                    first_block: b0 as u32,
                    nkeys: nkeys as u32,
                    fences: keys.fences[b0..b1].to_vec(),
                    widths: keys.widths[b0..b1].to_vec(),
                    key_starts: keys.starts[b0..b1].iter().map(|s| s - kw0 as u64 * 64).collect(),
                    key_words: keys.words[kw0..kw1].to_vec(),
                    vblocks: vals.blocks[b0..b1]
                        .iter()
                        .map(|b| {
                            (b.base, b.scale, b.width, if b.width == RAW { b.start - rw0 } else { b.start - vw0 * 64 })
                        })
                        .collect(),
                    value_words: vals.words[vw0 as usize..vw1 as usize].to_vec(),
                    raw: vals.raw[rw0 as usize..rw1 as usize].to_vec(),
                    zones: run.zones
                        [b0 / (ZONE / BLOCK) * arity..(b1.div_ceil(ZONE / BLOCK) * arity).min(run.zones.len())]
                        .to_vec(),
                    bloom: if b0 == 0 { run.bloom.to_vec() } else { Vec::new() },
                    filter: if b0 == 0 && with_filter { self.filter.bits.to_vec() } else { Vec::new() },
                    filter_keys: if b0 == 0 && with_filter { self.filter.inserted as u64 } else { 0 },
                    file: 0,
                })?;
                b0 = b1;
            }
        }
        Ok(())
    }

    /// Visits the cells of the hash map layers (newest value of each key),
    /// zeros included: they mask values the runs hold.
    pub fn for_each_layer_number(&self, mut f: impl FnMut(&[ElementId], f64)) {
        let Some(codec) = &self.codec else { return };
        let mut buf = vec![0; self.arity];
        if let Keys::Narrow(m) = &*self.buffer {
            for (k, v) in m {
                codec.decode(*k, &mut buf);
                f(&buf, *v);
            }
        }
    }

    /// How many cells [`Self::for_each_layer_number`] visits.
    pub fn layer_numbers(&self) -> usize {
        match (&self.codec, &*self.buffer) {
            (Some(_), Keys::Narrow(m)) => m.len(),
            _ => 0,
        }
    }

    pub fn loader(arity: usize, initial_caps: &[usize]) -> Loader {
        Loader {
            store: CellStore::new(arity, initial_caps),
            narrow: Vec::new(),
            builder: None,
            built: Vec::new(),
            wide: Vec::new(),
            wide_values: Vec::new(),
            misfits: Vec::new(),
            loaded: Vec::new(),
            loaded_live: None,
            loaded_filter: None,
            layout: None,
            expected: 0,
        }
    }

    /// Runs and their sizes (for statistics and tests).
    /// The bits each position of a key takes in this store, when its keys
    /// are packed (every id stored fits in them, unless the store keeps an
    /// element order of its own).
    pub fn key_bits(&self) -> Option<&[u8]> {
        self.codec.as_ref().map(|c| c.bits.as_slice())
    }

    /// The positions from the most significant bits of the packed keys
    /// down: the order cells are sorted in (`None` without packed keys).
    pub fn significance(&self) -> Option<Vec<usize>> {
        let codec = self.codec.as_ref()?;
        let mut order: Vec<usize> = (0..self.arity).collect();
        order.sort_by_key(|&p| std::cmp::Reverse(codec.shifts[p]));
        Some(order)
    }

    /// Cells of the runs a scan of `region` (sorted ids per position, or
    /// `None` for any) visits at most: those of the key ranges its leading
    /// positions narrow it to.
    pub fn region_span_cells(&self, region: &[Option<Vec<ElementId>>]) -> usize {
        self.scan_tasks(1, region).iter().map(ScanTask::cells).sum()
    }

    pub fn run_lengths(&self) -> Vec<usize> {
        self.runs.iter().map(|r| r.len()).collect()
    }

    /// Approximate heap bytes of the numeric cells, the key filter included.
    pub fn numeric_bytes(&self) -> usize {
        self.buffer_bytes() + self.runs.iter().map(|r| r.bytes()).sum::<usize>() + self.filter.bytes()
    }

    /// Approximate heap bytes of the buffer of recent writes.
    fn buffer_bytes(&self) -> usize {
        let per = if self.is_narrow() { 16 + 8 } else { 8 + 4 * self.arity + 8 };
        // Hash maps: about 7/8 full, one control byte per slot.
        self.buffer.len() * (per + 1) * 8 / 7
    }

    /// Where the numeric cells take their bytes, part by part (one pass
    /// over the blocks' headers: for measurements, not for every read).
    pub fn footprint(&self) -> Footprint {
        let mut f = Footprint { buffer: self.buffer_bytes(), key_filter: self.filter.bytes(), ..Default::default() };
        for run in &self.runs {
            match &run.keys {
                RunKeys::Narrow(k) => {
                    f.keys += k.bytes();
                    for &w in k.widths.iter() {
                        f.key_widths[Footprint::bucket(u32::from(w))] += 1;
                    }
                }
                RunKeys::Wide(_, flat) => f.keys += flat.len() * 4,
            }
            let v = &run.values;
            f.value_blocks += v.blocks.len() * std::mem::size_of::<ValueBlock>();
            f.value_words += v.words.len() * 8;
            f.value_raw += v.raw.len() * 8;
            for b in v.blocks.iter() {
                let i = if b.width == RAW { Footprint::RAW } else { Footprint::bucket(u32::from(b.width)) };
                f.value_widths[i] += 1;
            }
            f.bloom += run.bloom.len() * 8;
            f.zones += run.zones.len() * 8;
        }
        f
    }

    #[inline]
    fn key<'a>(&self, coords: &'a [ElementId]) -> Option<Key<'a>> {
        match &self.codec {
            Some(c) => c.fits(coords).then(|| Key::Narrow(c.encode(coords))),
            None => Some(Key::Wide(coords)),
        }
    }

    #[inline]
    fn lookup(&self, key: Key<'_>) -> Option<f64> {
        if let Key::Narrow(_) = key {
            if !self.filter.may_contain(key_hash(key)) {
                return None;
            }
        }
        if let Some(v) = self.buffer.get(key) {
            return Some(v);
        }
        if !self.runs.is_empty() {
            let h = key_hash(key);
            // A key the store's filter let through and no newer run holds
            // is in the oldest run (or one of the filter's few mistakes):
            // that run's own filter, as large as the store's for a store
            // that is mostly one run, is not asked (a cache miss per read,
            // and its pages stay out of memory where the run is mapped).
            let covered = matches!(key, Key::Narrow(_)) && !self.filter.bits.is_empty();
            for (i, r) in self.runs.iter().enumerate().rev() {
                if let Some(v) = r.get_probed(key, h, !(covered && i == 0)) {
                    return Some(v);
                }
            }
        }
        None
    }

    #[inline]
    pub fn get_number(&self, coords: &[ElementId]) -> f64 {
        self.key(coords).and_then(|k| self.lookup(k)).unwrap_or(0.0)
    }

    /// Asks for the block of the store's key filter a read of `coords`
    /// looks at first to be brought into the cache: a loop of many lookups
    /// asks a few cells ahead, as writes do (batching 6).
    #[inline]
    pub fn prefetch_number(&self, coords: &[ElementId]) {
        if let Some(key @ Key::Narrow(_)) = self.key(coords) {
            self.filter.prefetch(key_hash(key));
        }
    }

    /// A number read by a caller that visits cells in roughly ascending key
    /// order (a rule evaluated over a sorted set of leaves): in each run the
    /// key is looked for from where the last one was found, by galloping,
    /// so a near neighbour costs a few probes instead of a Bloom filter
    /// probe and a search of the whole run.
    pub fn get_number_near(&self, cur: &mut ReadCursor, coords: &[ElementId]) -> f64 {
        let Some(key) = self.key(coords) else { return 0.0 };
        let Key::Narrow(k) = key else { return self.lookup(key).unwrap_or(0.0) };
        let hash = key_hash(key);
        if !self.filter.may_contain(hash) {
            return 0.0;
        }
        if let Some(v) = self.buffer.get(key) {
            return v;
        }
        if cur.pos.len() != self.runs.len() {
            cur.pos = vec![0; self.runs.len()];
        }
        for (r, run) in self.runs.iter().enumerate().rev() {
            // An absent key is told by the run's Bloom filter at once (a
            // copy of a store carries no key filter of its own; with one,
            // the oldest run's is not asked: see `lookup`).
            if !(r == 0 && !self.filter.bits.is_empty()) && !bloom_may_contain(&run.bloom, hash) {
                continue;
            }
            let RunKeys::Narrow(keys) = &run.keys else {
                if let Some(v) = run.get(key) {
                    return v;
                }
                continue;
            };
            let len = keys.len();
            if len == 0 {
                continue;
            }
            let i = cur.pos[r].min(len - 1);
            let here = keys.get(i);
            let (lo, hi) = if here < k {
                // Forward: double the step until a key at or past `k`.
                let (mut lo, mut step) = (i + 1, 1usize);
                let mut hi = lo;
                while hi < len && keys.get(hi) < k {
                    lo = hi + 1;
                    step *= 2;
                    hi = i + step;
                }
                (lo, hi.min(len))
            } else if here > k {
                // Backward: double the step until a key at or before `k`.
                let (mut hi, mut step) = (i, 1usize);
                let mut lo = i.saturating_sub(step);
                while lo > 0 && keys.get(lo) > k {
                    hi = lo;
                    step *= 2;
                    lo = i.saturating_sub(step);
                }
                (lo, hi)
            } else {
                cur.pos[r] = i;
                return run.value(i);
            };
            let idx = keys.partition_point(lo, hi, |x| x < k);
            cur.pos[r] = idx.min(len - 1);
            if idx < len && keys.get(idx) == k {
                return run.value(idx);
            }
        }
        0.0
    }

    pub fn get_text(&self, coords: &[ElementId]) -> &str {
        match (&*self.text, &self.codec) {
            (TextKeys::Narrow(m), Some(c)) => {
                if !c.fits(coords) {
                    return "";
                }
                m.get(&c.encode(coords)).map(|s| &**s).unwrap_or("")
            }
            (TextKeys::Wide(m), _) => m.get(coords).map(|s| &**s).unwrap_or(""),
            _ => unreachable!("codec/keys mismatch"),
        }
    }

    /// Marks the store written now (see [`Self::idle_for`]): once for a
    /// write of many cells, not for each (the clock was read for every
    /// cell stored).
    pub fn mark_written(&mut self) {
        self.last_write = std::time::Instant::now();
    }

    /// Stores a number (`0` removes the cell) and returns the value it
    /// replaces. The store is not marked written (see [`Self::mark_written`]).
    pub fn set_number(&mut self, coords: &[ElementId], value: f64) -> f64 {
        self.ensure_fits(coords);
        let key = self.key(coords).expect("fits after ensure_fits");
        let old = self.lookup(key).unwrap_or(0.0);
        if let Key::Narrow(_) = key {
            if self.filter.bits.is_empty() && !self.filter.rebuilding {
                // No filter yet (a new or repacked store): build one now.
                self.rebuild_filter();
            }
            self.filter.insert(key_hash(key));
        }
        match (old != 0.0, value != 0.0) {
            (false, true) => self.numeric += 1,
            (true, false) => self.numeric -= 1,
            _ => {}
        }
        // A removal must mask older layers; with none, the entry can go.
        let older = !self.runs.is_empty();
        match (std::sync::Arc::make_mut(&mut self.buffer), key) {
            (Keys::Narrow(m), Key::Narrow(k)) => {
                if value == 0.0 && !older {
                    m.remove(&k);
                } else {
                    m.insert(k, value);
                }
            }
            (Keys::Wide(m), Key::Wide(k)) => {
                if value == 0.0 && !older {
                    m.remove(k);
                } else {
                    m.insert(k.into(), value);
                }
            }
            _ => unreachable!("codec/keys mismatch"),
        }
        old
    }

    /// Writes many numbers at once (a load, a large transaction): the cells
    /// sorted into a run of their own, newer than every cell before (the
    /// write buffer is frozen first), the last write of a cell winning; a
    /// zero removes. Gives each cell's value before the write, in the order
    /// given (a cell written twice: the value before both). Put cell by cell
    /// into the write buffer and sorted into a run from there, a write of
    /// 250,000 cells took 100 ms; this way less than half. `None`, nothing
    /// written, for a store without packed keys.
    pub fn set_numbers_as_run(&mut self, cells: &[(&[ElementId], f64)]) -> Option<Vec<f64>> {
        self.codec.as_ref()?;
        for (coords, _) in cells {
            self.ensure_fits(coords);
        }
        let prepared = PreparedRun::new(self.codec.clone()?, cells)?;
        self.set_prepared_numbers(prepared, cells)
    }

    /// The codec a write is to be prepared with, outside the store's lock
    /// (see [`PreparedRun`]).
    pub fn key_codec(&self) -> Option<KeyCodec> {
        self.codec.clone()
    }

    /// [`Self::set_numbers_as_run`] with the cells sorted into their run
    /// already (`cells` as they were prepared). `None`, nothing written,
    /// when the store's keys changed since (a dimension outgrew its bits,
    /// another element order): the caller writes them the usual way.
    pub fn set_prepared_numbers(&mut self, prepared: PreparedRun, cells: &[(&[ElementId], f64)]) -> Option<Vec<f64>> {
        let codec = self.codec.as_ref()?;
        if codec.bits != prepared.codec.bits
            || codec.layout_id() != prepared.codec.layout_id()
            || prepared.cells != cells.len()
        {
            return None;
        }
        self.last_write = std::time::Instant::now();
        // An empty store has nothing to look up.
        let empty = self.numeric == 0 && self.runs.is_empty() && self.buffer.is_empty();
        let mut olds = vec![0.0; cells.len()];
        if !empty {
            // (A key written twice is looked up for each of its writes:
            // both had the value before.)
            for (i, k) in &prepared.repeats {
                olds[*i as usize] = self.lookup(Key::Narrow(*k)).unwrap_or(0.0);
            }
        }
        if self.filter.bits.is_empty() && !self.filter.rebuilding {
            self.rebuild_filter();
        }
        if !self.buffer.is_empty() {
            self.freeze();
        }
        // Each key looked up and put in the store's filter in one pass: the
        // filter's block for the key is read once (a cache miss a key).
        const AHEAD: usize = 16;
        for (j, (k, i)) in prepared.last.iter().enumerate() {
            if let Some((ahead, _)) = prepared.last.get(j + AHEAD) {
                self.filter.prefetch(key_hash(Key::Narrow(*ahead)));
            }
            let old = if empty { 0.0 } else { self.lookup(Key::Narrow(*k)).unwrap_or(0.0) };
            olds[*i as usize] = old;
            let value = cells[*i as usize].1;
            match (old != 0.0, value != 0.0) {
                (false, true) => self.numeric += 1,
                (true, false) => self.numeric -= 1,
                _ => {}
            }
            self.filter.insert(key_hash(Key::Narrow(*k)));
        }
        // (Zeros mask older runs; with none they are left out.)
        let run = if prepared.zeros && self.runs.is_empty() {
            let mut run = RunBuilder::with_capacity(prepared.codec, prepared.last.len());
            for (k, i) in &prepared.last {
                if cells[*i as usize].1 != 0.0 {
                    run.push(*k, cells[*i as usize].1);
                }
            }
            run.finish()
        } else {
            prepared.run
        };
        if !run.is_empty() {
            let run = if self.runs.is_empty() { run.without_bloom() } else { run };
            self.runs.push(std::sync::Arc::new(run));
        }
        Some(olds)
    }

    /// Stores a string; `""` removes the cell.
    pub fn set_text(&mut self, coords: &[ElementId], value: &str) {
        self.ensure_fits(coords);
        let remove = value.is_empty();
        match (std::sync::Arc::make_mut(&mut self.text), &self.codec) {
            (TextKeys::Narrow(m), Some(c)) => {
                let k = c.encode(coords);
                if remove {
                    m.remove(&k);
                } else {
                    m.insert(k, self.interned.text(value));
                }
            }
            (TextKeys::Wide(m), _) => {
                if remove {
                    m.remove(coords);
                } else {
                    m.insert(coords.into(), self.interned.text(value));
                }
            }
            _ => unreachable!("codec/keys mismatch"),
        }
    }

    /// Visits every numeric cell in encoded form (any order).
    fn for_each_key(&self, mut f: impl FnMut(Key<'_>, f64)) {
        // The buffer masks the runs.
        let masked = |k: Key<'_>| -> bool { self.buffer.get(k).is_some() };
        match &*self.buffer {
            Keys::Narrow(m) => m.iter().filter(|(_, v)| **v != 0.0).for_each(|(k, v)| f(Key::Narrow(*k), *v)),
            Keys::Wide(m) => m.iter().filter(|(_, v)| **v != 0.0).for_each(|(k, v)| f(Key::Wide(k), *v)),
        }
        // Runs merged in key order, masked by the hash map layers.
        let mut sources: Vec<Source<'_>> = self.runs.iter().map(|r| Source(r, 0)).collect();
        let layered = !self.buffer.is_empty();
        merge(&mut sources, |k, v| {
            if v != 0.0 && !(layered && masked(k)) {
                f(k, v);
            }
        });
    }

    /// Visits every stored numeric cell.
    pub fn for_each_number(&self, mut f: impl FnMut(&[ElementId], f64)) {
        let mut buf = vec![0; self.arity];
        let codec = self.codec.as_ref();
        self.for_each_key(|k, v| match k {
            Key::Narrow(x) => {
                codec.expect("narrow").decode(x, &mut buf);
                f(&buf, v);
            }
            Key::Wide(x) => f(x, v),
        });
    }

    /// Visits the numeric cells inside a region (per position, the sorted
    /// ids allowed, or `None` for any). Runs are searched by key range,
    /// dimension by dimension from the most significant, instead of scanned.
    pub fn for_each_number_in(&self, region: &[Option<Vec<ElementId>>], mut f: impl FnMut(&[ElementId], f64)) {
        let inside = |k: &[ElementId]| {
            k.iter().zip(region).all(|(e, r)| r.as_ref().is_none_or(|ids| ids.binary_search(e).is_ok()))
        };
        let Some(codec) = self.codec.as_ref().filter(|_| region.iter().any(Option::is_some)) else {
            return self.for_each_number(|k, v| {
                if inside(k) {
                    f(k, v)
                }
            });
        };
        let _ = codec;
        for task in self.scan_tasks(1, region) {
            self.scan_task(task, region, &mut f);
        }
    }

    /// Splits a region scan into independent parts (the hash map layers,
    /// and about `parts` of what the runs hold of the region), to run on
    /// several threads; each cell of the region is visited by exactly one
    /// part. The runs are narrowed here to the key spans of the ids allowed
    /// at the leading position, so the parts share the cells to visit
    /// evenly (not the runs: a region is often a small stretch of them) and
    /// their sizes say what the scan costs.
    pub fn scan_tasks(&self, parts: usize, region: &[Option<Vec<ElementId>>]) -> Vec<ScanTask> {
        let Some(codec) = &self.codec else { return vec![ScanTask::All] };
        let stored = codec.stored_region(region);
        let region = stored.as_deref().unwrap_or(region);
        // The constrained positions from the most significant down, as long
        // as the combinations of their ids stay few: each combination is a
        // key range of its own (a region pinning year, period and entity is
        // a short stretch of the runs, however large they are).
        let mut order: Vec<usize> = (0..self.arity).collect();
        order.sort_by_key(|&p| std::cmp::Reverse(codec.shifts[p]));
        let mut lead: Vec<(usize, &[ElementId])> = Vec::new();
        let mut combos = 1usize;
        for &p in &order {
            let Some(ids) = region.get(p).and_then(Option::as_ref) else { break };
            // (A position that would take the combinations past the limit
            // is not taken: it would not narrow, and the one above it then
            // could not join consecutive ids into one range.)
            let next = combos.saturating_mul(ids.len());
            if !lead.is_empty() && next > PREFIX_COMBOS {
                break;
            }
            lead.push((p, ids));
            combos = next;
        }
        let mut spans: Vec<(usize, usize, usize)> = Vec::new();
        for (r, run) in self.runs.iter().enumerate() {
            let len = run.len();
            match &run.keys {
                RunKeys::Narrow(keys) if len >= 64 && !lead.is_empty() => {
                    narrow_spans(keys, codec, &lead, 0, len, &mut |a, b| spans.push((r, a, b)));
                }
                _ if len > 0 => spans.push((r, 0, len)),
                _ => {}
            }
        }
        let total: usize = spans.iter().map(|s| s.2 - s.1).sum();
        let chunk = (total / parts.max(1)).max(1 << 13);
        let mut tasks = vec![ScanTask::Layers];
        // Parts of about `chunk` cells: large spans are cut, small
        // neighbours go together (the scan skips what lies between them).
        let mut open: Option<(usize, usize, usize, usize)> = None;
        for (r, mut a, b) in spans {
            while a < b {
                match &mut open {
                    Some((run, _, hi, cells)) if *run == r => {
                        let take = (chunk - *cells).min(b - a);
                        *hi = a + take;
                        *cells += take;
                        a += take;
                    }
                    _ => {
                        if let Some((run, lo, hi, cells)) = open.take() {
                            tasks.push(ScanTask::Run { run, lo, hi, cells });
                        }
                        let take = chunk.min(b - a);
                        open = Some((r, a, a + take, take));
                        a += take;
                    }
                }
                if let Some((run, lo, hi, cells)) = open {
                    if cells >= chunk {
                        tasks.push(ScanTask::Run { run, lo, hi, cells });
                        open = None;
                    }
                }
            }
        }
        if let Some((run, lo, hi, cells)) = open {
            tasks.push(ScanTask::Run { run, lo, hi, cells });
        }
        tasks
    }

    /// Visits the cells of one part of a region scan (see [`Self::scan_tasks`]).
    pub fn scan_task(&self, task: ScanTask, region: &[Option<Vec<ElementId>>], f: &mut impl FnMut(&[ElementId], f64)) {
        // Membership per constrained position as a bitset: one test per
        // cell and position instead of a binary search.
        fn masks_of(region: &[Option<Vec<ElementId>>]) -> Vec<Option<Vec<u64>>> {
            region
                .iter()
                .map(|r| {
                    r.as_ref().map(|ids| {
                        let top = ids.last().map_or(0, |&m| m as usize + 1);
                        let mut bits = vec![0u64; top.div_ceil(64)];
                        for &id in ids {
                            bits[id as usize / 64] |= 1 << (id % 64);
                        }
                        bits
                    })
                })
                .collect()
        }
        fn in_masks(masks: &[Option<Vec<u64>>], k: &[ElementId]) -> bool {
            k.iter().zip(masks).all(|(e, m)| {
                m.as_ref().is_none_or(|bits| bits.get(*e as usize / 64).is_some_and(|w| w & (1 << (*e % 64)) != 0))
            })
        }
        let codec = match (&self.codec, task) {
            (Some(c), ScanTask::Layers | ScanTask::Run { .. }) => c,
            _ => {
                let masks = masks_of(region);
                return self.for_each_number(|k, v| {
                    if in_masks(&masks, k) {
                        f(k, v)
                    }
                });
            }
        };
        // Under a layout the keys hold ordinals: the region is turned into
        // them, cells are tested as stored and only those inside are turned
        // back into element ids.
        let ordinals = codec.stored_region(region);
        let region = ordinals.as_deref().unwrap_or(region);
        let masks = masks_of(region);
        let inside = |k: &[ElementId]| in_masks(&masks, k);
        // The same test on a packed key: only the constrained positions are
        // taken out of it (shift, field mask, bitset).
        let tests: Vec<(u32, u128, &[u64])> = masks
            .iter()
            .enumerate()
            .filter_map(|(p, m)| {
                let (s, b) = (u32::from(codec.shifts[p]), codec.bits[p]);
                let mask = if b >= 128 { u128::MAX } else { (1u128 << b) - 1 };
                m.as_ref().map(|bits| (s, mask, bits.as_slice()))
            })
            .collect();
        let key_inside = |k: u128| -> bool {
            tests.iter().all(|&(s, mask, bits)| {
                let e = ((k >> s) & mask) as usize;
                bits.get(e / 64).is_some_and(|w| w & (1 << (e % 64)) != 0)
            })
        };
        // Keys that fit in 64 bits (most cubes): the same test and the
        // fields of a key with 64-bit shifts.
        let low_only =
            codec.shifts.iter().zip(&codec.bits).all(|(&s, &b)| b <= 32 && u32::from(s) + u32::from(b) <= 64);
        let tests64: Vec<(u32, u64, &[u64])> = tests.iter().map(|&(s, mask, bits)| (s, mask as u64, bits)).collect();
        let fields64: Vec<(u32, u64)> = codec
            .shifts
            .iter()
            .zip(&codec.bits)
            .map(|(&s, &b)| (u32::from(s), if b >= 64 { u64::MAX } else { (1u64 << b) - 1 }))
            .collect();
        let has_layout = codec.layout.is_some();
        let mut buf = vec![0; self.arity];
        // Hash map layers in full (they are small), filtered.
        let layered = !self.buffer.is_empty();
        let masked = |k: u128| -> bool { self.buffer.get(Key::Narrow(k)).is_some() };
        let (r, lo, hi) = match task {
            ScanTask::Run { run, lo, hi, .. } => (run, lo, hi),
            _ => {
                if let Keys::Narrow(m) = &*self.buffer {
                    for (k, v) in m {
                        codec.decode_raw(*k, &mut buf);
                        if *v != 0.0 && inside(&buf) {
                            codec.to_ids(&mut buf);
                            f(&buf, *v);
                        }
                    }
                }
                return;
            }
        };
        // Positions from the most significant bits down.
        let mut order: Vec<usize> = (0..self.arity).collect();
        order.sort_by_key(|&p| std::cmp::Reverse(codec.shifts[p]));
        {
            let run = &self.runs[r];
            let RunKeys::Narrow(keys) = &run.keys else { return };
            debug_assert!(hi <= keys.len());
            let newer = &self.runs[r + 1..];
            // Cells superseded by a newer run: keys are visited in ascending
            // order, so each newer run is followed with a forward-only cursor
            // (sequential reads, no Bloom probes into large runs).
            let mut cursors: Vec<RunCursor> = newer.iter().map(|_| RunCursor::new()).collect();
            let mut superseded = |k: u128| -> bool {
                for (n, c) in newer.iter().zip(cursors.iter_mut()) {
                    // A Bloom filter that stays in cache answers faster.
                    if n.bloom.len() * 8 <= BLOOM_CACHED_BYTES {
                        if n.get(Key::Narrow(k)).is_some() {
                            return true;
                        }
                        continue;
                    }
                    let RunKeys::Narrow(nk) = &n.keys else { continue };
                    if c.holds(nk, k) {
                        return true;
                    }
                }
                false
            };
            let (mut kblock, mut kseen, mut vblock, mut vseen) = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
            let mut kbuf = [0u128; BLOCK];
            let mut vbuf = [0f64; BLOCK];
            box_scan(keys, &run.zones, lo, hi, &order, region, codec, &mut |from, to| {
                let mut at = from;
                while at < to {
                    // One block's part of the range at a time.
                    let b = at / BLOCK;
                    let end = ((b + 1) * BLOCK).min(to);
                    // The keys first: most cells of a scan that cannot
                    // narrow are outside the region, and their values stay
                    // packed. A block read for several keys, or visited a
                    // second time, is unpacked whole; a lone hit in a block
                    // is read on its own.
                    if kblock != b && (end - at >= 4 || kseen == b) {
                        keys.decode_block(b, &mut kbuf);
                        kblock = b;
                    }
                    kseen = b;
                    for i in at..end {
                        let j = i % BLOCK;
                        let k = if kblock == b { kbuf[j] } else { keys.get(i) };
                        let inside = if low_only {
                            let k = k as u64;
                            tests64.iter().all(|&(s, mask, bits)| {
                                let e = ((k >> s) & mask) as usize;
                                bits.get(e / 64).is_some_and(|w| w & (1 << (e % 64)) != 0)
                            })
                        } else {
                            key_inside(k)
                        };
                        if !inside {
                            continue;
                        }
                        let v = if vblock == b {
                            vbuf[j]
                        } else if vseen == b {
                            run.values.decode_block(b, &mut vbuf);
                            vblock = b;
                            vbuf[j]
                        } else {
                            vseen = b;
                            run.value(i)
                        };
                        if v == 0.0 || (layered && masked(k)) || (!newer.is_empty() && superseded(k)) {
                            continue;
                        }
                        if low_only {
                            let k = k as u64;
                            for (o, &(s, mask)) in buf.iter_mut().zip(&fields64) {
                                *o = ((k >> s) & mask) as ElementId;
                            }
                        } else {
                            codec.decode_raw(k, &mut buf);
                        }
                        if has_layout {
                            codec.to_ids(&mut buf);
                        }
                        f(&buf, v);
                    }
                    at = end;
                }
            });
        }
    }

    /// Visits every stored string cell.
    pub fn for_each_text(&self, mut f: impl FnMut(&[ElementId], &str)) {
        let mut buf = vec![0; self.arity];
        match (&*self.text, &self.codec) {
            (TextKeys::Narrow(m), Some(c)) => {
                for (&k, v) in m.iter() {
                    c.decode(k, &mut buf);
                    f(&buf, v);
                }
            }
            (TextKeys::Wide(m), _) => {
                for (k, v) in m.iter() {
                    f(k, v);
                }
            }
            _ => unreachable!("codec/keys mismatch"),
        }
    }

    /// Work to keep the store compact: freezes a full buffer and returns a
    /// job sorting it (with the newest small runs) or merging runs, to run
    /// without the store's lock; `None` when nothing is due or a job is
    /// already out.
    pub fn merge_job(&mut self, idle: bool) -> Option<MergeJob> {
        if idle && self.buffer.len() >= IDLE_FREEZE_CELLS {
            self.freeze();
        } else {
            self.freeze_full();
        }
        let take = self.merge_plan(idle);
        self.job_of(take)
    }

    /// A job merging every run (and the buffer) into one, whatever their
    /// sizes: for measurements and tests of a settled store.
    pub fn merge_all_job(&mut self) -> Option<MergeJob> {
        if !self.buffer.is_empty() {
            self.freeze();
        }
        let avail =
            self.runs.iter().rev().take_while(|r| !self.in_flight.iter().any(|f| std::sync::Arc::ptr_eq(f, r))).count();
        self.job_of(if avail < 2 { 0 } else { avail })
    }

    /// Whether a merge job holds runs (a worker is merging them).
    pub fn merging(&self) -> bool {
        !self.in_flight.is_empty()
    }

    fn job_of(&mut self, take: usize) -> Option<MergeJob> {
        if take == 0 {
            return None;
        }
        let inputs = self.runs[self.runs.len() - take..].to_vec();
        self.in_flight.extend(inputs.iter().cloned());
        Some(MergeJob { inputs, bottom: take == self.runs.len(), arity: self.arity, codec: self.codec.clone() })
    }

    /// Whether a merge job is due (runs to merge beyond those in flight).
    pub fn merge_due(&self) -> bool {
        self.merge_plan(false) > 0
    }

    /// How long since a cell was written.
    pub fn idle_for(&self) -> std::time::Duration {
        self.last_write.elapsed()
    }

    /// Whether an idle store still has runs to merge into one, or a
    /// buffer to sort into a run.
    pub fn idle_merge_due(&self) -> bool {
        self.merge_plan(true) > 0 || self.buffer.len() >= IDLE_FREEZE_CELLS
    }

    /// Sorts the buffer into a run (the newest) once it is full, so lookups
    /// and scans see one hash map however far merges lag behind.
    pub fn freeze_full(&mut self) {
        if self.buffer.len() >= BUFFER_CELLS {
            self.freeze();
        }
    }

    /// Sorts a buffer worth sorting into a run without waiting for it to
    /// fill or for the store to go idle (see `Cube::settle` in the engine).
    pub fn freeze_settled(&mut self) {
        if self.buffer.len() >= IDLE_FREEZE_CELLS {
            self.freeze();
        }
    }

    fn freeze(&mut self) {
        self.cancel_relayout();
        let narrow = self.is_narrow();
        let full = std::sync::Arc::unwrap_or_clone(std::mem::replace(
            &mut self.buffer,
            std::sync::Arc::new(Keys::new(narrow)),
        ));
        let run = match (full, &self.codec) {
            (Keys::Narrow(m), Some(c)) => {
                let mut v: Vec<(u128, f64)> = m.into_iter().collect();
                v.sort_unstable_by_key(|(k, _)| *k);
                let mut b = RunBuilder::with_capacity(c.clone(), v.len());
                for (k, x) in v {
                    b.push(k, x);
                }
                b.finish()
            }
            (Keys::Wide(m), _) => {
                let mut v: Vec<(Box<[ElementId]>, f64)> = m.into_iter().collect();
                v.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                let mut flat = Vec::with_capacity(v.len() * self.arity);
                for (k, _) in &v {
                    flat.extend_from_slice(k);
                }
                Run::new(RunKeys::Wide(self.arity, flat), v.iter().map(|(_, x)| *x).collect(), Vec::new())
            }
            _ => unreachable!("codec/keys mismatch"),
        };
        if !run.is_empty() {
            let run = if self.runs.is_empty() && self.codec.is_some() { run.without_bloom() } else { run };
            self.runs.push(std::sync::Arc::new(run));
        }
    }

    /// The newest runs a merge would take now: how many, from the end of
    /// the runs that are not held by a job in flight. Tiered: a run is taken
    /// while what merges into it is at least 1/MERGE_RATIO of its size, or
    /// while there are too many runs.
    fn merge_plan(&self, idle: bool) -> usize {
        let avail =
            self.runs.iter().rev().take_while(|r| !self.in_flight.iter().any(|f| std::sync::Arc::ptr_eq(f, r))).count();
        if idle {
            // Everything, unless the oldest run dwarfs the rest.
            let runs = &self.runs[self.runs.len() - avail..];
            let newer: usize = runs.iter().skip(1).map(|r| r.len()).sum();
            let keep_oldest = avail >= 2 && newer * IDLE_REWRITE_RATIO < runs[0].len();
            let take = if keep_oldest { avail - 1 } else { avail };
            return if take < 2 { 0 } else { take };
        }
        let mut take = 0;
        let mut merged = 0usize;
        for r in self.runs[self.runs.len() - avail..].iter().rev() {
            if take == 0 || merged * MERGE_RATIO >= r.len() || avail - take > MAX_RUNS {
                take += 1;
                merged += r.len();
            } else {
                break;
            }
        }
        if take < 2 {
            0
        } else {
            take
        }
    }

    /// Runs due merges in place (bulk loads, which hold the store anyway).
    pub fn compact(&mut self) {
        while let Some(job) = self.merge_job(false) {
            let run = job.run();
            self.complete_merge(job, run);
        }
    }

    /// Installs a merged run, unless the store changed shape since the job
    /// was taken (then the work is dropped and redone later). Gives whether
    /// it was installed.
    pub fn complete_merge(&mut self, job: MergeJob, run: Run) -> bool {
        self.in_flight.retain(|f| !job.inputs.iter().any(|i| std::sync::Arc::ptr_eq(f, i)));
        let n = job.inputs.len();
        // The inputs stay adjacent wherever newer runs were added or merged.
        let Some(first) = job.inputs.first() else { return false };
        let Some(p) = self.runs.iter().position(|r| std::sync::Arc::ptr_eq(r, first)) else { return false };
        let adjacent = self.runs.len() >= p + n
            && self.runs[p..p + n].iter().zip(&job.inputs).all(|(a, b)| std::sync::Arc::ptr_eq(a, b));
        if !adjacent || job.codec != self.codec {
            return false;
        }
        let merged = if !run.is_empty() { vec![std::sync::Arc::new(run)] } else { Vec::new() };
        self.runs.splice(p..p + n, merged);
        true
    }

    /// Rebuilds the numeric cells as one run, keeping cells `keep` accepts
    /// (decoded coordinates), optionally under a new layout.
    fn collapse(&mut self, codec: Option<KeyCodec>, mut keep: impl FnMut(&[ElementId]) -> bool) {
        self.cancel_relayout();
        let mut cells: Vec<(Box<[ElementId]>, f64)> = Vec::with_capacity(self.numeric);
        self.for_each_number(|k, v| {
            if keep(k) {
                cells.push((k.into(), v));
            }
        });
        let narrow = codec.is_some();
        let run = match &codec {
            Some(c) => {
                let mut v: Vec<(u128, f64)> = cells.iter().map(|(k, x)| (c.encode(k), *x)).collect();
                v.sort_unstable_by_key(|(k, _)| *k);
                let keys: Vec<u128> = v.iter().map(|(k, _)| *k).collect();
                Run::narrow(&keys, v.iter().map(|(_, x)| *x).collect(), c).without_bloom()
            }
            None => {
                cells.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                let mut flat = Vec::with_capacity(cells.len() * self.arity);
                for (k, _) in &cells {
                    flat.extend_from_slice(k);
                }
                Run::new(RunKeys::Wide(self.arity, flat), cells.iter().map(|(_, x)| *x).collect(), Vec::new())
            }
        };
        self.numeric = run.len();
        self.buffer = std::sync::Arc::new(Keys::new(narrow));
        self.runs = if !run.is_empty() { vec![std::sync::Arc::new(run)] } else { Vec::new() };
        self.filter = KeyFilter::default();
        // Strings follow the layout.
        if codec != self.codec {
            let next = TextKeys::new(narrow);
            let old = std::mem::replace(&mut self.text, std::sync::Arc::new(next));
            let from = std::mem::replace(&mut self.codec, codec);
            let mut coords = vec![0; self.arity];
            match (&*old, &from) {
                (TextKeys::Narrow(m), Some(c)) => {
                    for (k, v) in m.iter() {
                        c.decode(*k, &mut coords);
                        self.insert_text_unchecked(&coords, v);
                    }
                }
                (TextKeys::Wide(m), _) => {
                    for (k, v) in m.iter() {
                        self.insert_text_unchecked(k, v);
                    }
                }
                _ => unreachable!("codec/keys mismatch"),
            }
        } else {
            self.codec = codec;
        }
        // Keys are encoded anew: the filter over them is built now (the
        // one run has no Bloom filter of its own to answer reads meanwhile).
        self.rebuild_filter();
    }

    /// Removes every cell whose coordinate on dimension `pos` is in `dead`.
    pub fn purge(&mut self, pos: usize, dead: &[ElementId]) -> usize {
        if dead.is_empty() {
            return 0;
        }
        let dead: rustc_hash::FxHashSet<ElementId> = dead.iter().copied().collect();
        let before = self.numeric + self.text.len();
        let codec = self.codec.clone();
        self.collapse(codec, |k| !dead.contains(&k[pos]));
        match &self.codec {
            Some(c) => {
                if let TextKeys::Narrow(m) = std::sync::Arc::make_mut(&mut self.text) {
                    m.retain(|k| !dead.contains(&c.id_at(*k, pos)));
                }
            }
            None => {
                if let TextKeys::Wide(m) = std::sync::Arc::make_mut(&mut self.text) {
                    m.retain(|k| !dead.contains(&k[pos]));
                }
            }
        }
        before - (self.numeric + self.text.len())
    }

    fn ensure_fits(&mut self, coords: &[ElementId]) {
        assert_eq!(coords.len(), self.arity, "coordinate arity mismatch");
        let Some(codec) = &self.codec else { return };
        if codec.fits(coords) {
            return;
        }
        // The positions that overflow get the bits for twice the id (room
        // to grow); the others, and the element order, stay as they are.
        let widened = |roomy: bool| -> Vec<u8> {
            let mut bits = codec.bits.clone();
            for (b, &c) in bits.iter_mut().zip(coords) {
                if *b < 32 && (c >> *b) != 0 {
                    let target = if roomy { (c as usize + 1).saturating_mul(2) } else { c as usize + 1 };
                    *b = (usize::BITS - (target.max(2) - 1).leading_zeros()) as u8;
                }
            }
            bits
        };
        // (Without the room to grow, where the keys only fit that way.)
        let total = |bits: &[u8]| bits.iter().map(|&b| b as u32).sum::<u32>();
        let mut bits = widened(true);
        if total(&bits) > 128 {
            bits = widened(false);
        }
        let fits = total(&bits) <= 128;
        let next = fits.then(|| KeyCodec::from_bits(&bits).with_layout(codec.layout.clone()));
        tracing::debug!(arity = self.arity, cells = self.numeric + self.text.len(), "repacking cell store");
        if let Some(next) = &next {
            self.widen(next);
            return;
        }
        self.collapse(next, |_| true);
    }

    /// Packs the keys with wider fields (the same element order). A wider
    /// field leaves the order of the keys as it is, so every run is written
    /// again as it stands, key by key, with its values: one pass and the
    /// memory of the run being written, where the store used to be read
    /// out into a boxed key per cell, sorted and built as one run (about
    /// 100 bytes a cell in passing, under the write lock, whenever a
    /// dimension outgrew its bits).
    fn widen(&mut self, next: &KeyCodec) {
        let Some(old) = self.codec.clone() else { return self.collapse(Some(next.clone()), |_| true) };
        debug_assert_eq!(old.layout_id(), next.layout_id());
        self.cancel_relayout();
        let total = self.runs.iter().map(|r| r.len()).sum::<usize>() + self.buffer.len();
        let mut filter = KeyFilter::build(total, std::iter::empty());
        self.runs = self
            .runs
            .iter()
            .enumerate()
            .map(|(i, run)| {
                std::sync::Arc::new(widen_run(run, &old, next, None, i == 0, &mut filter).expect("not called off"))
            })
            .collect();
        self.widen_recent(&old, next, filter);
    }

    /// The recent writes and the strings under wider fields, and the store
    /// taking them as its key layout (its runs are under them already) with
    /// `filter`, which covers the runs' keys and is given the recent ones.
    fn widen_recent(&mut self, old: &KeyCodec, next: &KeyCodec, mut filter: KeyFilter) {
        let mut fields = vec![0 as ElementId; self.arity];
        if let Keys::Narrow(m) = std::sync::Arc::make_mut(&mut self.buffer) {
            let entries = std::mem::take(m);
            m.reserve(entries.len());
            m.extend(entries.into_iter().map(|(k, v)| {
                let k = widen_key(k, old, next, &mut fields);
                filter.insert(key_hash(Key::Narrow(k)));
                (k, v)
            }));
        }
        if let TextKeys::Narrow(m) = &*self.text {
            let wider = m.iter().map(|(k, v)| (widen_key(*k, old, next, &mut fields), v.clone())).collect();
            self.text = std::sync::Arc::new(TextKeys::Narrow(wider));
        }
        // (Keys are encoded anew, and the filter with them: the oldest run
        // has no Bloom filter of its own to answer reads meanwhile.)
        self.filter = filter;
        self.codec = Some(next.clone());
        // (A job that was widening them ahead of need has nothing left to do.)
        if let Some(flag) = self.widening.take() {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The bits per position the keys should have for dimensions of
    /// `caps` ids, where a field is three quarters used: room for twice the
    /// ids. `None` while every field has room, or when the wider keys
    /// would not fit.
    fn bits_ahead(&self, caps: &[usize]) -> Option<Vec<u8>> {
        let codec = self.codec.as_ref()?;
        if caps.len() != self.arity {
            return None;
        }
        let mut bits = codec.bits.clone();
        let mut due = false;
        for (b, &cap) in bits.iter_mut().zip(caps) {
            if *b < 32 && cap.saturating_mul(4) > (1usize << *b).saturating_mul(3) {
                let want = (usize::BITS - (cap.saturating_mul(2).max(2) - 1).leading_zeros()).min(32) as u8;
                if want > *b {
                    *b = want;
                    due = true;
                }
            }
        }
        (due && bits.iter().map(|&b| u32::from(b)).sum::<u32>() <= 128).then_some(bits)
    }

    /// Whether [`Self::widen_job`] has work for dimensions of `caps` ids.
    pub fn widen_due(&self, caps: &[usize], min_cells: usize) -> bool {
        self.widening.is_none()
            && self.relayout.is_none()
            && self.numeric >= min_cells
            && self.image_runs() == self.runs.len()
            && self.bits_ahead(caps).is_some()
    }

    /// Work to pack the keys with wider fields before a dimension outgrows
    /// them, done without the store's lock: [`WidenJob::run`], then
    /// [`Self::complete_widen`]. A field that overflows is widened where
    /// the write that overflows it stands, with every run written again
    /// under the store's write lock: 77 ns a cell, minutes for a cube of
    /// tens of GB, and nothing reads the cube meanwhile. So a store whose
    /// dimension (of `caps` ids) has used three quarters of its field is
    /// given a wider one here, while it is read and written as before.
    /// `None` when no field is that full, the store is small, or a job
    /// that changes the keys is already out.
    pub fn widen_job(&mut self, caps: &[usize], min_cells: usize) -> Option<WidenJob> {
        if !self.widen_due(caps, min_cells) {
            return None;
        }
        let from = self.codec.clone()?;
        let to = KeyCodec::from_bits(&self.bits_ahead(caps)?).with_layout(from.layout.clone());
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.widening = Some(cancelled.clone());
        Some(WidenJob { runs: self.runs.clone(), from, to, cancelled })
    }

    /// Installs the runs a widening job wrote: the runs made since (the
    /// buffer sorted into one, merges of those) are written again here, as
    /// are the recent writes and the strings. `false`, and nothing changes,
    /// when the key layout changed since the job was taken or the runs made
    /// since are too many to write again under the lock.
    pub fn complete_widen(&mut self, job: WidenJob, built: Option<Widened>) -> bool {
        let ours = self.widening.as_ref().is_some_and(|f| std::sync::Arc::ptr_eq(f, &job.cancelled));
        if ours {
            self.widening = None;
        }
        let Some(Widened { runs: built, mut filter }) = built else { return false };
        if !ours
            || self.codec.as_ref() != Some(&job.from)
            || built.len() != job.runs.len()
            || self.image_runs() != self.runs.len()
        {
            return false;
        }
        let of_job = |r: &std::sync::Arc<Run>| job.runs.iter().position(|j| std::sync::Arc::ptr_eq(j, r));
        let since: usize = self.runs.iter().filter(|r| of_job(r).is_none()).map(|r| r.len()).sum();
        if since > WIDEN_INLINE_CELLS.max(self.numeric / 16) {
            return false;
        }
        self.cancel_relayout();
        self.runs = self
            .runs
            .iter()
            .enumerate()
            .map(|(at, r)| match of_job(r) {
                Some(i) => built[i].clone(),
                None => std::sync::Arc::new(
                    widen_run(r, &job.from, &job.to, None, at == 0, &mut filter).expect("not called off"),
                ),
            })
            .collect();
        self.widen_recent(&job.from, &job.to, filter);
        true
    }

    fn cancel_relayout(&mut self) {
        if let Some(flag) = self.relayout.take() {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The store's element order, if its keys are stored under one.
    pub fn layout(&self) -> Option<&std::sync::Arc<Layout>> {
        self.codec.as_ref()?.layout.as_ref()
    }

    /// Work to store the keys under a new element order (per position, the
    /// element id of each ordinal; empty: element ids as they are), done
    /// without the store's lock: [`RelayoutJob::run`], then
    /// [`Self::complete_relayout`]. `None` when the store cannot take one
    /// now: wide keys, a job already out, merges in flight, or tables
    /// that are not permutations or do not fit the key.
    pub fn relayout_job(&mut self, tables: Vec<Vec<ElementId>>) -> Option<RelayoutJob> {
        let from = self.codec.clone()?;
        if self.relayout.is_some()
            || !self.in_flight.is_empty()
            || self.image_runs() != self.runs.len()
            || tables.len() != self.arity
        {
            return None;
        }
        let layout = Layout::from_tables(tables)?;
        // Every key is written again, so each field of a position with an
        // element order takes the bits its elements need with a third more
        // room (where widening ahead of need starts: see `bits_ahead`), not
        // the room the keys were given before: a spare bit in a field below
        // the highest that varies in a block of keys widens every offset of
        // the block by one.
        // (An element beyond the order is stored as its id: the field holds
        // the largest the runs hold too. Runs without zone maps keep the
        // fields as they were, grown to the order.)
        let held = self.held_ids(&from);
        let mut bits = from.bits.clone();
        for (p, (b, t)) in bits.iter_mut().zip(layout.tables()).enumerate() {
            match &held {
                Some(held) if !t.is_empty() => *b = tight_bits(t.len().max(held[p] as usize + 1)),
                _ => {
                    while *b < 32 && t.len() > 1usize << *b {
                        *b += 1;
                    }
                }
            }
        }
        if bits.iter().map(|&b| b as u32).sum::<u32>() > 128 {
            return None;
        }
        let to = KeyCodec::from_bits(&bits).with_layout(Some(layout));
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.relayout = Some(cancelled.clone());
        Some(RelayoutJob { runs: self.runs.clone(), from, to, cancelled })
    }

    /// The largest element id each position holds in the runs, from their
    /// zone maps (`None` where a run has none): a stored field below the
    /// length of the position's order is an ordinal, of an id below it.
    fn held_ids(&self, from: &KeyCodec) -> Option<Vec<ElementId>> {
        let arity = self.arity;
        let mut most: Vec<ElementId> = vec![0; arity];
        for run in &self.runs {
            if run.zones.len() != run.len().div_ceil(ZONE) * arity {
                return None;
            }
            for z in run.zones.chunks(arity) {
                for (m, (_, hi)) in most.iter_mut().zip(z) {
                    *m = (*m).max(*hi);
                }
            }
        }
        if let Some(l) = &from.layout {
            for (m, t) in most.iter_mut().zip(&l.to_id) {
                if (*m as usize) < t.len() {
                    *m = (t.len() - 1) as ElementId;
                }
            }
        }
        Some(most)
    }

    /// Installs the run a relayout built: the recent writes and the strings
    /// are re-keyed here (they are few). `false`, and nothing changes, when
    /// the store's runs or key layout changed since the job was taken.
    pub fn complete_relayout(&mut self, job: RelayoutJob, built: Option<Relaid>) -> bool {
        let ours = self.relayout.as_ref().is_some_and(|f| std::sync::Arc::ptr_eq(f, &job.cancelled));
        if ours {
            self.relayout = None;
        }
        let Some(built) = built else { return false };
        let same = self.runs.len() == job.runs.len()
            && self.runs.iter().zip(&job.runs).all(|(a, b)| std::sync::Arc::ptr_eq(a, b));
        if !ours || !same || !self.in_flight.is_empty() || self.codec.as_ref() != Some(&job.from) {
            return false;
        }
        // Keys written meanwhile may name elements made since the job's
        // order was taken, which the tighter fields need not hold: the job
        // is dropped then (the next one has them in its order).
        let mut coords = vec![0; self.arity];
        let fits = |k: u128, coords: &mut [ElementId]| {
            job.from.decode(k, coords);
            job.to.fits(coords)
        };
        let buffered = match &*self.buffer {
            Keys::Narrow(m) => m.keys().all(|k| fits(*k, &mut coords)),
            Keys::Wide(_) => false,
        };
        let texts = match &*self.text {
            TextKeys::Narrow(m) => m.iter().all(|(k, _)| fits(*k, &mut coords)),
            TextKeys::Wide(_) => false,
        };
        if !buffered || !texts {
            return false;
        }
        let mut filter = built.filter;
        if let Keys::Narrow(m) = std::sync::Arc::make_mut(&mut self.buffer) {
            let old = std::mem::take(m);
            m.reserve(old.len());
            for (k, v) in old {
                job.from.decode(k, &mut coords);
                let k = job.to.encode(&coords);
                filter.insert(key_hash(Key::Narrow(k)));
                m.insert(k, v);
            }
        }
        if let TextKeys::Narrow(m) = &*self.text {
            let renumbered = m
                .iter()
                .map(|(k, v)| {
                    job.from.decode(*k, &mut coords);
                    (job.to.encode(&coords), v.clone())
                })
                .collect();
            self.text = std::sync::Arc::new(TextKeys::Narrow(renumbered));
        }
        self.codec = Some(job.to);
        self.runs = built.run.into_iter().collect();
        self.filter = filter;
        true
    }

    /// Whether a relayout job is out.
    pub fn relayout_pending(&self) -> bool {
        self.relayout.is_some()
    }

    fn insert_text_unchecked(&mut self, coords: &[ElementId], v: &std::sync::Arc<str>) {
        match (std::sync::Arc::make_mut(&mut self.text), &self.codec) {
            (TextKeys::Narrow(m), Some(c)) => {
                m.insert(c.encode(coords), v.clone());
            }
            (TextKeys::Wide(m), _) => {
                m.insert(coords.into(), v.clone());
            }
            _ => unreachable!(),
        }
    }
}

mod view;
pub use view::*;

#[cfg(test)]
mod tests;
