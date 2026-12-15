//! Making runs: frames and files of a run, runs prepared for a store, and
//! the loader that builds runs from cells as they arrive.

use super::*;

/// A range of a sorted run's blocks in their packed form, as an image
/// stores them: written without decoding a cell and loaded back without
/// sorting one. Bit positions are relative to the frame's own words.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RunFrame {
    /// The key layout: bits per position.
    pub bits: Vec<u8>,
    /// The element order the keys are stored under (0: element ids).
    pub layout: u64,
    /// Stored (non-zero) cells of the whole store, all runs and layers.
    pub live: u64,
    /// This run's index (oldest first) and the number of runs.
    pub run: u32,
    pub runs: u32,
    pub first_block: u32,
    pub nkeys: u32,
    pub fences: Vec<u128>,
    pub widths: Vec<u8>,
    pub key_starts: Vec<u64>,
    pub key_words: Vec<u64>,
    /// Per block: base, scale, width (`RAW`: plain values), start.
    pub vblocks: Vec<(i64, u8, u8, u64)>,
    pub value_words: Vec<u64>,
    pub raw: Vec<f64>,
    /// The zone map entries of these blocks (frames hold whole zones).
    pub zones: Vec<(ElementId, ElementId)>,
    /// The run's Bloom filter, on its first frame only.
    pub bloom: Vec<u64>,
    /// The store's key filter and how many keys it counts, on the first
    /// frame of the first run only.
    pub filter: Vec<u64>,
    pub filter_keys: u64,
    /// The run file the frame was read from (0: none); not stored.
    pub file: u64,
}

impl RunFrame {
    /// Visits the frame's cells in key order (removal markers as zeros);
    /// `layout` is the element order its store was written with, if any.
    pub fn for_each_cell(
        &self,
        layout: Option<&std::sync::Arc<Layout>>,
        mut f: impl FnMut(&[ElementId], f64),
    ) -> crate::Result<()> {
        let codec = stored_codec(&self.bits, self.layout, layout)?;
        let (mut keys, mut values) = (PackedKeys::default(), PackedValues::default());
        keys.append_frame(self);
        values.append_frame(self);
        let mut coords = vec![0; codec.shifts.len()];
        for i in 0..keys.len() {
            codec.decode(keys.get(i), &mut coords);
            f(&coords, values.get(i));
        }
        Ok(())
    }
}

impl PackedKeys {
    /// Appends a frame's blocks (in order, continuing the last block).
    pub(super) fn append_frame(&mut self, f: &RunFrame) {
        let base = self.words.len() as u64 * 64;
        for ((&fence, &width), &start) in f.fences.iter().zip(&f.widths).zip(&f.key_starts) {
            self.fences.push(fence);
            self.widths.push(width);
            self.starts.push(base + start);
        }
        self.words.extend_from_slice(&f.key_words);
        self.len += f.nkeys as usize;
    }
}

impl PackedValues {
    pub(super) fn append_frame(&mut self, f: &RunFrame) {
        let (wbase, rbase) = (self.words.len() as u64 * 64, self.raw.len() as u64);
        for &(base, scale, width, start) in &f.vblocks {
            let start = if width == RAW { rbase + start } else { wbase + start };
            self.blocks.push(ValueBlock { base, scale, width, start, pad: [0; 6] });
        }
        self.words.extend_from_slice(&f.value_words);
        self.raw.extend_from_slice(&f.raw);
        self.len += f.nkeys as usize;
    }
}

pub(super) const RUN_FILE_MAGIC: &[u8; 8] = b"SDRUN\0\0\x02";
/// Arrays of a run file: key fences, widths, starts and words, value
/// blocks, words and plain values, the zone map and the Bloom filter.
pub(super) const RUN_SECTIONS: usize = 9;

/// A sorted run as its run file holds it, the arrays mapped from the file.
#[derive(Debug)]
pub struct RunFile {
    /// The key layout: bits per position, and the element order the keys
    /// are stored under (0: element ids).
    pub(super) bits: Vec<u8>,
    pub(super) layout: u64,
    pub(super) keys: PackedKeys,
    pub(super) values: PackedValues,
    pub(super) zones: Vec<(ElementId, ElementId)>,
    pub(super) bloom: Buf<u64>,
}

/// Maps a run file ([`CellStore::write_run_file`]). Only the header is
/// read and checked here; the arrays are read into memory and checked
/// against their checksums in the background.
pub fn open_run_file(path: &std::path::Path) -> crate::Result<RunFile> {
    let bad = |what: &str| crate::Error::Stored(format!("{}: {what}", path.display()));
    let mut map = Mapping::open(path).map_err(|e| bad(&e.to_string()))?;
    let (bits, layout, nkeys, table) = {
        let b = map.bytes();
        let u32_at = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let u64_at = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        if b.len() < 40 || &b[..8] != RUN_FILE_MAGIC {
            return Err(bad("not a run file"));
        }
        let header = u32_at(8) as usize;
        if header < 40 || header > b.len() || crc32fast::hash(&b[16..header]) != u32_at(12) {
            return Err(bad("run file header damaged"));
        }
        let (nkeys, arity, sections) = (u64_at(16) as usize, u32_at(24) as usize, u32_at(28) as usize);
        let at = 40 + arity.next_multiple_of(8);
        if sections != RUN_SECTIONS || at + sections * 24 > header {
            return Err(bad("run file header malformed"));
        }
        let table: Vec<(usize, usize, u32)> = (0..sections)
            .map(|i| at + i * 24)
            .map(|e| (u64_at(e) as usize, u64_at(e + 8) as usize, u32_at(e + 16)))
            .collect();
        (b[40..40 + arity].to_vec(), u64_at(32), nkeys, table)
    };
    for &(offset, bytes, crc) in &table {
        if offset.checked_add(bytes).is_none_or(|end| end > map.bytes().len()) {
            return Err(bad("run file truncated"));
        }
        map.add_section(offset, bytes, crc);
    }
    let map = std::sync::Arc::new(map);
    fn section<T: Plain>(map: &std::sync::Arc<Mapping>, at: (usize, usize, u32)) -> Option<Buf<T>> {
        Buf::mapped(map, at.0, at.1)
    }
    let parts = || -> Option<RunFile> {
        let keys = PackedKeys {
            len: nkeys,
            fences: section(&map, table[0])?,
            widths: section(&map, table[1])?,
            starts: section(&map, table[2])?,
            words: section(&map, table[3])?,
        };
        let values = PackedValues {
            len: nkeys,
            blocks: section(&map, table[4])?,
            words: section(&map, table[5])?,
            raw: section(&map, table[6])?,
        };
        let zones: Buf<u32> = section(&map, table[7])?;
        let bloom: Buf<u64> = section(&map, table[8])?;
        let blocks = nkeys.div_ceil(BLOCK);
        let sized = keys.fences.len() == blocks
            && keys.widths.len() == blocks
            && keys.starts.len() == blocks
            && values.blocks.len() == blocks
            && zones.len() == nkeys.div_ceil(ZONE) * bits.len() * 2
            && bloom.len().is_multiple_of(BLOOM_BLOCK_WORDS);
        sized.then(|| RunFile {
            bits: bits.clone(),
            layout,
            keys,
            values,
            zones: zones.chunks(2).map(|z| (z[0], z[1])).collect(),
            bloom,
        })
    };
    let run = parts().ok_or_else(|| bad("run file malformed"))?;
    if CHECK_NOW.get() {
        if !map.verify() {
            return Err(bad("run file damaged: a checksum does not match"));
        }
    } else {
        crate::mapped::verify_later(&map);
    }
    Ok(run)
}

thread_local! {
    /// Whether run files opened on this thread are read through and checked
    /// before they are taken (a backup checked), not in the background.
    static CHECK_NOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with every run file it opens checked whole first.
pub fn checking_run_files<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            CHECK_NOW.set(self.0);
        }
    }
    let _reset = Reset(CHECK_NOW.replace(true));
    f()
}

/// Numbers sorted into a run of their own ahead of a large write, without
/// the store's lock (writers of one cube prepare theirs at once; only
/// putting the run in place waits for the others): see
/// `CellStore::set_prepared_numbers`.
pub struct PreparedRun {
    pub(super) codec: KeyCodec,
    /// How many cells were given.
    pub(super) cells: usize,
    /// Each key once, in key order, with the cell written last there.
    pub(super) last: Vec<(u128, u32)>,
    /// The other cells of a key written more than once (cell, key).
    pub(super) repeats: Vec<(u32, u128)>,
    /// The run: every key of `last` with its value, zeros too.
    pub(super) run: Run,
    pub(super) zeros: bool,
}

impl PreparedRun {
    /// `None` when a cell does not fit the codec (a dimension outgrew it).
    pub fn new(codec: KeyCodec, cells: &[(&[ElementId], f64)]) -> Option<PreparedRun> {
        if !cells.iter().all(|(c, _)| codec.fits(c)) {
            return None;
        }
        let mut keyed: Vec<(u128, u32)> =
            cells.iter().enumerate().map(|(i, (c, _))| (codec.encode(c), i as u32)).collect();
        // In key order, a key's writes in the order given: the last one stays.
        keyed.sort_unstable();
        let mut last: Vec<(u128, u32)> = Vec::with_capacity(keyed.len());
        let mut repeats = Vec::new();
        for (k, i) in keyed {
            match last.last_mut() {
                Some(l) if l.0 == k => {
                    repeats.push((l.1, k));
                    l.1 = i;
                }
                _ => last.push((k, i)),
            }
        }
        let mut run = RunBuilder::with_capacity(codec.clone(), last.len());
        let mut zeros = false;
        for (k, i) in &last {
            let value = cells[*i as usize].1;
            zeros |= value == 0.0;
            run.push(*k, value);
        }
        Some(PreparedRun { codec, cells: cells.len(), last, repeats, run: run.finish(), zeros })
    }
}

/// Builds a run from keys given in ascending order, a block at a time.
pub(super) struct RunBuilder {
    pub(super) codec: KeyCodec,
    pub(super) keys: PackedKeys,
    pub(super) values: PackedValues,
    pub(super) zones: Vec<(ElementId, ElementId)>,
    pub(super) block_keys: Vec<u128>,
    pub(super) block_values: Vec<f64>,
    pub(super) last: Option<u128>,
    /// The Bloom filter, filled as keys come when their number is known
    /// in advance (else built at the end).
    pub(super) bloom: Vec<u64>,
    /// The run is to be the oldest of its store: no Bloom filter (see
    /// [`Run::without_bloom`]).
    pub(super) oldest: bool,
    /// How many keys the run is to hold (0: not known): its words are
    /// grown to what the blocks so far project, not by doubling.
    pub(super) expected: usize,
}

impl RunBuilder {
    pub(super) fn new(codec: KeyCodec) -> Self {
        RunBuilder {
            codec,
            keys: PackedKeys::default(),
            values: PackedValues::default(),
            zones: Vec::new(),
            block_keys: Vec::new(),
            block_values: Vec::new(),
            last: None,
            bloom: Vec::new(),
            oldest: false,
            expected: 0,
        }
    }

    /// For a run that is to be the oldest of its store: built without a
    /// Bloom filter.
    pub(super) fn oldest(mut self) -> Self {
        self.bloom = Vec::new();
        self.oldest = true;
        self
    }

    /// A builder for at most `expected` keys: the Bloom filter is sized for
    /// them and filled as they come (one pass).
    pub(super) fn with_capacity(codec: KeyCodec, expected: usize) -> Self {
        let words = bloom_words(expected * 10);
        let mut b = RunBuilder { bloom: vec![0u64; words], expected, ..RunBuilder::new(codec) };
        // (The per-block vectors at the size they will have: grown by
        // doubling, they kept up to twice that.)
        let blocks = expected.div_ceil(BLOCK);
        b.keys.fences.reserve(blocks);
        b.keys.widths.reserve(blocks);
        b.keys.starts.reserve(blocks);
        b.values.blocks.reserve(blocks);
        b
    }

    pub(super) fn push(&mut self, k: u128, v: f64) {
        debug_assert!(self.last.is_none_or(|l| l < k));
        self.last = Some(k);
        if !self.bloom.is_empty() {
            bloom_insert(&mut self.bloom, key_hash(Key::Narrow(k)));
        }
        self.block_keys.push(k);
        self.block_values.push(v);
        if self.block_keys.len() == BLOCK {
            self.flush();
        }
    }

    pub(super) fn flush(&mut self) {
        if !self.block_keys.is_empty() {
            // Blocks divide zones: a zone starts with every ZONE/BLOCK-th block.
            if !self.keys.fences.len().is_multiple_of(ZONE / BLOCK) {
                let arity = self.codec.shifts.len();
                let keep = self.zones.len() - arity;
                let mut tail = self.zones.split_off(keep);
                extend_zones(&mut tail, &self.codec, self.block_keys.iter().copied());
                // The block continues the open zone: fold its entry in.
                for p in 0..arity {
                    self.zones.push((tail[p].0.min(tail[arity + p].0), tail[p].1.max(tail[arity + p].1)));
                }
            } else {
                extend_zones(&mut self.zones, &self.codec, self.block_keys.iter().copied());
            }
            if self.expected > 0 {
                // (Each array grown to the size the blocks so far project for
                // the whole run: grown by doubling, a run built from a known
                // number of keys held up to twice its words, and the old and
                // the new array at once at each doubling: memory audit 7.)
                let (done, more) = (self.keys.len, self.expected.saturating_sub(self.keys.len));
                project(self.keys.words.vec_mut(), done, more, 2 * BLOCK);
                project(self.values.words.vec_mut(), done, more, BLOCK);
                project(self.values.raw.vec_mut(), done, more, BLOCK);
            }
            self.keys.push_block(&self.block_keys);
            self.values.push_block(&self.block_values);
            self.block_keys.clear();
            self.block_values.clear();
        }
    }

    pub(super) fn finish(mut self) -> Run {
        self.flush();
        // A run built in memory keeps what it holds, not the room its
        // vectors grew to by doubling (on average 39% more: memory audit 7).
        self.keys.shrink_to_fit();
        self.values.shrink_to_fit();
        self.zones.shrink_to_fit();
        let mut run = Run {
            keys: RunKeys::Narrow(self.keys),
            values: self.values,
            bloom: self.bloom.into(),
            zones: self.zones,
            file: Default::default(),
        };
        if run.bloom.is_empty() && !self.oldest {
            run.bloom = bloom_build(&run).into();
        }
        run
    }
}

/// Makes room in `v` (holding what `done` keys took) for the next block
/// (`block` values at most) and, when that needs more than it has, for the
/// `more` keys still to come at the rate so far, with a sixteenth over.
pub(super) fn project<T>(v: &mut Vec<T>, done: usize, more: usize, block: usize) {
    if v.capacity() - v.len() >= block {
        return;
    }
    let ahead = if done == 0 { 0 } else { v.len() as u128 * more as u128 / done as u128 };
    let ahead = usize::try_from(ahead).unwrap_or(usize::MAX);
    let room = ahead.saturating_add(ahead / 16).max(v.len() / 8).saturating_add(block);
    // (Room there is not, for a count of keys that was said and is not so,
    // is not waited for: the array then grows as its blocks come.)
    if v.try_reserve_exact(room).is_err() {
        v.reserve(block);
    }
}

/// The run of a wide loader's cells (`ids`, `arity` a cell, and `values`):
/// the cells in key order, a later cell of a key winning. Cells that come
/// in key order are taken as they are; cells of other orders are put in
/// order where they lie, by their places held as `I` (a copy of all of them
/// in key order was made beside them: the ids and values of the store
/// twice, memory audit 27). A place that does not fit `I` panics: it is
/// never cut short.
pub(super) fn wide_run<I>(mut ids: Vec<ElementId>, mut values: Vec<f64>, arity: usize) -> Run
where
    I: Copy + Ord + TryFrom<usize> + TryInto<usize>,
{
    let at = |i: I| -> usize { i.try_into().ok().expect("a place") };
    let place = |i: usize| -> I { I::try_from(i).ok().expect("a place that fits") };
    let a = arity.max(1);
    let n = values.len();
    let _: I = place(n.saturating_sub(1));
    let ascending = (1..n).all(|i| ids[(i - 1) * a..i * a] < ids[i * a..(i + 1) * a]);
    if !ascending {
        let key = |i: I| {
            let i = at(i);
            &ids[i * a..(i + 1) * a]
        };
        let mut order: Vec<I> = (0..n).map(place).collect();
        order.sort_by(|&x, &y| key(x).cmp(key(y)).then(x.cmp(&y)));
        order.dedup_by(|later, earlier| {
            let same = key(*later) == key(*earlier);
            if same {
                *earlier = *later;
            }
            same
        });
        // Cell `order[j]` goes to place `j`: cycle by cycle, one cell held
        // aside. (With cells of a key left out the places past the kept ones
        // are those cells' in any order: filled up first, so that the order
        // names every place once.)
        let kept = order.len();
        if kept < n {
            let mut named = vec![false; n];
            for &i in &order {
                named[at(i)] = true;
            }
            order.extend((0..n).filter(|&i| !named[i]).map(place));
        }
        let mut aside = vec![0; a];
        for j in 0..n {
            if at(order[j]) == j {
                continue;
            }
            aside.copy_from_slice(&ids[j * a..(j + 1) * a]);
            let value = values[j];
            let mut k = j;
            loop {
                let next = at(order[k]);
                order[k] = place(k);
                if next == j {
                    ids[k * a..(k + 1) * a].copy_from_slice(&aside);
                    values[k] = value;
                    break;
                }
                ids.copy_within(next * a..(next + 1) * a, k * a);
                values[k] = values[next];
                k = next;
            }
        }
        ids.truncate(kept * a);
        values.truncate(kept);
    }
    if arity == 0 {
        ids.clear();
    }
    ids.shrink_to_fit();
    Run::new(RunKeys::Wide(arity, ids), values, Vec::new())
}

/// How many times a loader of this process was told how many cells come
/// (tests).
static LOADERS_TOLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many times loaders of this process were told how many cells come.
#[doc(hidden)]
pub fn loaders_told() -> u64 {
    LOADERS_TOLD.load(std::sync::atomic::Ordering::Relaxed)
}

pub struct Loader {
    pub(super) store: CellStore,
    /// Narrow cells not yet added to a run (at most `LOAD_CHUNK`).
    pub(super) narrow: Vec<(u128, f64)>,
    /// The run being built, and runs finished before it (oldest first).
    pub(super) builder: Option<RunBuilder>,
    pub(super) built: Vec<Run>,
    /// Cells of a store without packed keys: their ids one after another,
    /// and their values (a boxed key a cell, 16 bytes beside it and an
    /// allocation of its own: memory audit 27).
    pub(super) wide: Vec<ElementId>,
    pub(super) wide_values: Vec<f64>,
    /// Cells outside the layout (written normally at the end).
    pub(super) misfits: Vec<(Box<[ElementId]>, f64)>,
    /// Runs loaded from frames (oldest first), and the store's live cell
    /// count they came with.
    pub(super) loaded: Vec<(PackedKeys, PackedValues, Vec<(ElementId, ElementId)>, Buf<u64>, u64)>,
    /// The store's key filter as the frames carried it.
    pub(super) loaded_filter: Option<KeyFilter>,
    pub(super) loaded_live: Option<u64>,
    /// The element order the image's runs of this store are stored under.
    pub(super) layout: Option<std::sync::Arc<Layout>>,
    /// How many numeric cells are still to be pushed, as far as the source
    /// said ([`Self::expect_numbers`]; 0: not said).
    pub(super) expected: usize,
}

impl Loader {
    pub fn arity(&self) -> usize {
        self.store.arity
    }

    /// Adds a frame of a sorted run. Frames come in order (runs oldest
    /// first, blocks in order); the cells pushed afterwards are newer than
    /// every run.
    /// Whether runs of the key layout `bits` can be taken as they are:
    /// it is the store's, or nothing is stored yet and the store takes it
    /// (ids beyond it repack the store when they are written, as always).
    pub(super) fn takes_layout(&mut self, bits: &[u8], layout: u64) -> crate::Result<bool> {
        if self.store.codec.as_ref().is_some_and(|c| c.bits == bits && c.layout_id() == layout) {
            return Ok(true);
        }
        let empty = self.loaded.is_empty()
            && self.narrow.is_empty()
            && self.builder.is_none()
            && self.built.is_empty()
            && self.store.text.is_empty();
        if self.store.codec.is_some() && empty {
            self.store.codec = Some(stored_codec(bits, layout, self.layout.as_ref())?);
            return Ok(true);
        }
        Ok(false)
    }

    /// The element order the runs that follow are stored under (an image
    /// gives it before a store's runs).
    pub fn set_layout(&mut self, layout: std::sync::Arc<Layout>) {
        self.layout = Some(layout);
    }

    /// Adds a sorted run mapped from its run file as the store's run number
    /// `run` (runs come oldest first); `live` is the store's stored cell
    /// count and `file` the run file's id.
    pub fn push_run_file(&mut self, run: u32, live: u64, file: u64, f: RunFile) -> crate::Result<()> {
        if !self.takes_layout(&f.bits, f.layout)? {
            // Another layout: decode the cells and store them normally.
            let codec = stored_codec(&f.bits, f.layout, self.layout.as_ref())?;
            let mut coords = vec![0; codec.shifts.len()];
            for i in 0..f.keys.len() {
                codec.decode(f.keys.get(i), &mut coords);
                match f.values.get(i) {
                    0.0 => self.push_removal(&coords),
                    v => self.push_number(&coords, v),
                }
            }
            return Ok(());
        }
        self.loaded_live = Some(live);
        while self.loaded.len() <= run as usize {
            self.loaded.push((PackedKeys::default(), PackedValues::default(), Vec::new(), Buf::default(), 0));
        }
        self.loaded[run as usize] = (f.keys, f.values, f.zones, f.bloom, file);
        Ok(())
    }

    pub fn push_run_frame(&mut self, f: RunFrame) -> crate::Result<()> {
        if !self.takes_layout(&f.bits, f.layout)? {
            // Another layout: decode the frame's cells and store them normally.
            let layout = self.layout.clone();
            return f.for_each_cell(layout.as_ref(), |k, v| {
                if v == 0.0 {
                    self.push_removal(k)
                } else {
                    self.push_number(k, v)
                }
            });
        }
        self.loaded_live = Some(f.live);
        while self.loaded.len() <= f.run as usize {
            self.loaded.push((PackedKeys::default(), PackedValues::default(), Vec::new(), Buf::default(), 0));
        }
        if !f.filter.is_empty() {
            self.loaded_filter = Some(KeyFilter::new(f.filter.clone(), f.filter_keys as usize));
        }
        let (keys, values, zones, bloom, file) = &mut self.loaded[f.run as usize];
        keys.append_frame(&f);
        values.append_frame(&f);
        zones.extend_from_slice(&f.zones);
        *file = f.file;
        if !f.bloom.is_empty() {
            *bloom = f.bloom.into();
        }
        Ok(())
    }

    /// The store's key filter, as read from filter file `file`: the next
    /// checkpoint refers to the file while no key is added.
    pub fn push_filter_file(&mut self, keys: u64, words: Vec<u64>, file: u64) {
        self.loaded_filter = Some(KeyFilter::from_file(words, keys as usize, file));
    }

    /// Records a removal (a zero masking an older run's value); nothing
    /// without loaded runs.
    pub fn push_removal(&mut self, coords: &[ElementId]) {
        if self.loaded.is_empty() && self.built.is_empty() && self.builder.is_none() {
            return;
        }
        if let Some(c) = self.store.codec.as_ref().filter(|c| c.fits(coords)) {
            self.narrow.push((c.encode(coords), 0.0));
            if self.narrow.len() >= LOAD_CHUNK {
                self.flush_chunk();
            }
        }
    }

    /// Says how many numeric cells (removals among them) are to be pushed
    /// from here on, as an image states it before a store's loose cells: the
    /// loader makes room for them once, not by doubling as they come (the
    /// ids and values of a store without packed keys were held with up to
    /// twice their room, and three times at each regrowth: memory audit 7).
    /// More or fewer cells may follow: the count sizes, it does not bound.
    pub fn expect_numbers(&mut self, cells: u64) {
        LOADERS_TOLD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let cells = usize::try_from(cells).unwrap_or(usize::MAX);
        self.expected = cells;
        if !self.store.is_narrow() {
            // (A count no machine holds is not asked for at once: the cells
            // then take their room as they come.)
            let ids = cells.saturating_mul(self.store.arity);
            if self.wide.try_reserve_exact(ids).is_err() || self.wide_values.try_reserve_exact(cells).is_err() {
                self.expected = 0;
            }
        }
    }

    /// Adds a numeric cell (each address at most once).
    pub fn push_number(&mut self, coords: &[ElementId], value: f64) {
        if value == 0.0 {
            return;
        }
        match &self.store.codec {
            Some(c) if c.fits(coords) => {
                self.narrow.push((c.encode(coords), value));
                if self.narrow.len() >= LOAD_CHUNK {
                    self.flush_chunk();
                }
            }
            Some(_) => self.misfits.push((coords.into(), value)),
            None => {
                self.wide.extend_from_slice(coords);
                self.wide_values.push(value);
            }
        }
    }

    pub fn push_text(&mut self, coords: &[ElementId], value: &str) {
        self.store.set_text(coords, value);
    }

    /// Adds the collected cells to the run being built when they continue
    /// it in key order (images are written in key order, so a whole cube
    /// normally becomes one run); otherwise they start a newer run.
    pub(super) fn flush_chunk(&mut self) {
        let mut v = std::mem::take(&mut self.narrow);
        if v.is_empty() {
            return;
        }
        if !v.is_sorted_by_key(|(k, _)| *k) {
            v.sort_by_key(|(k, _)| *k);
        }
        v.dedup_by(|later, earlier| {
            let same = later.0 == earlier.0;
            if same {
                earlier.1 = later.1;
            }
            same
        });
        let continues = self.builder.as_ref().is_some_and(|b| b.last.is_none_or(|l| l < v[0].0));
        if !continues {
            if let Some(b) = self.builder.take() {
                self.built.push(b.finish());
            }
            // (The run is sized for the cells said to come, these among
            // them: see `RunBuilder::expected`.)
            let mut b = RunBuilder::new(self.store.codec.clone().expect("narrow store"));
            b.expected = if self.expected == 0 { 0 } else { self.expected.max(v.len()) };
            self.builder = Some(b);
        }
        self.expected = self.expected.saturating_sub(v.len());
        let b = self.builder.as_mut().expect("set above");
        for (k, x) in v {
            b.push(k, x);
        }
    }

    pub fn finish(mut self) -> CellStore {
        if self.store.is_narrow() {
            self.flush_chunk();
            if let Some(b) = self.builder.take() {
                self.built.push(b.finish());
            }
            // Loaded runs (oldest first), then the built ones (newer).
            let codec = self.store.codec.clone().expect("narrow store");
            let total: usize = self.loaded.iter().map(|(k, ..)| k.len()).sum::<usize>()
                + self.built.iter().map(Run::len).sum::<usize>();
            // The frames' filter covers every key they and the cells after
            // them hold; without one, build it with the runs' indexes.
            let carried = self.loaded_filter.is_some();
            let mut filter = match self.loaded_filter.take() {
                Some(f) => f,
                None => KeyFilter::build(total, std::iter::empty()),
            };
            for (mut keys, mut values, mut zones, bloom, file) in std::mem::take(&mut self.loaded) {
                if keys.is_empty() {
                    continue;
                }
                // (Frames were added one after another, the arrays grown by
                // doubling: a run kept the room it grew to, up to twice its
                // cells. A mapped run file is left as it is.)
                keys.shrink_to_fit();
                values.shrink_to_fit();
                zones.shrink_to_fit();
                // The oldest run has no Bloom filter (`Run::without_bloom`),
                // and needs none.
                let oldest = self.store.runs.is_empty();
                let complete =
                    (oldest || !bloom.is_empty()) && zones.len() == keys.len().div_ceil(ZONE) * codec.shifts.len();
                let run = if complete && carried {
                    let run = Run { keys: RunKeys::Narrow(keys), values, bloom, zones, file: Default::default() };
                    if oldest {
                        run.without_bloom()
                    } else {
                        run
                    }
                } else {
                    Run::from_parts(keys, values, &codec, &mut filter, oldest)
                };
                // The run is the file's as it is: the next checkpoint refers to it.
                run.file.store(file, std::sync::atomic::Ordering::Relaxed);
                self.store.runs.push(std::sync::Arc::new(run));
            }
            let mut built = 0;
            for run in std::mem::take(&mut self.built) {
                built += run.len();
                if !run.is_empty() {
                    if !carried {
                        for i in 0..run.len() {
                            filter.insert(key_hash(run.key(i)));
                        }
                    }
                    let run = if self.store.runs.is_empty() { run.without_bloom() } else { run };
                    self.store.runs.push(std::sync::Arc::new(run));
                }
            }
            // With loaded runs the frames carry the live count (built cells
            // may mask or remove run cells).
            self.store.numeric += self.loaded_live.map_or(built, |l| l as usize);
            self.store.filter = filter;
            for (k, v) in std::mem::take(&mut self.misfits) {
                self.store.set_number(&k, v);
            }
            return self.store;
        }
        let run = {
            let (ids, values) = (std::mem::take(&mut self.wide), std::mem::take(&mut self.wide_values));
            // (Places in four bytes where they fit: past 2^32 cells a place
            // in four bytes wrapped and the cells after were lost.)
            if u32::try_from(values.len()).is_ok() {
                wide_run::<u32>(ids, values, self.store.arity)
            } else {
                wide_run::<usize>(ids, values, self.store.arity)
            }
        };
        self.store.numeric += run.len();
        if !run.is_empty() {
            self.store.runs.insert(0, std::sync::Arc::new(run));
        }
        for (k, v) in std::mem::take(&mut self.misfits) {
            self.store.set_number(&k, v);
        }
        self.store
    }
}
