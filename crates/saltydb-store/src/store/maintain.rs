//! Work on a store's runs behind its readers: merging them, laying them
//! out anew when a dimension changes, and widening a field.

use super::*;

/// Work to merge runs, done without the store's lock (see
/// [`CellStore::merge_job`]).
#[derive(Debug)]
pub struct MergeJob {
    /// Adjacent runs, oldest first.
    pub(super) inputs: Vec<std::sync::Arc<Run>>,
    /// Whether the inputs include the oldest run (removal markers can go).
    pub(super) bottom: bool,
    pub(super) arity: usize,
    /// The key layout (narrow keys), or `None` for wide keys.
    pub(super) codec: Option<KeyCodec>,
}

impl MergeJob {
    /// Whether it merges every run of the store (and so leaves out the
    /// cells removed).
    pub fn is_bottom(&self) -> bool {
        self.bottom
    }

    /// Builds the merged run.
    pub fn run(&self) -> Run {
        let mut sources: Vec<Source<'_>> = self.inputs.iter().map(|r| Source(r, 0)).collect();
        if let Some(c) = &self.codec {
            // Streamed into packed blocks as the keys come (no copy of the
            // merged keys), the Bloom filter filled on the way.
            let expected = self.inputs.iter().map(|r| r.len()).sum::<usize>();
            let mut b = RunBuilder::with_capacity(c.clone(), expected);
            // (A merge of the oldest run makes the store's oldest run.)
            if self.bottom {
                b = b.oldest();
            }
            // The words at the size the inputs take together (memory audit
            // 7: grown by doubling, each doubling held the old words and the
            // new at once, and a merge into one run peaked near three times
            // its final size). What is not used is given back by `finish`.
            let (key_words, value_words) =
                self.inputs.iter().map(|r| r.packed_words()).fold((0, 0), |(a, b), (k, v)| (a + k, b + v));
            b.keys.words.vec_mut().reserve(key_words);
            b.values.words.vec_mut().reserve(value_words);
            merge(&mut sources, |k, v| {
                if self.bottom && v == 0.0 {
                    return;
                }
                if let Key::Narrow(x) = k {
                    b.push(x, v);
                }
            });
            return b.finish();
        }
        let expected = self.inputs.iter().map(|r| r.len()).sum::<usize>();
        let mut keys_w: Vec<ElementId> = Vec::with_capacity(expected * self.arity);
        let mut values = Vec::with_capacity(expected);
        merge(&mut sources, |k, v| {
            if self.bottom && v == 0.0 {
                return;
            }
            if let Key::Wide(x) = k {
                keys_w.extend_from_slice(x);
            }
            values.push(v);
        });
        // (Zeros left out of a bottom merge: the room they had goes back.)
        keys_w.shrink_to_fit();
        values.shrink_to_fit();
        Run::new(RunKeys::Wide(self.arity, keys_w), values, Vec::new())
    }
}

/// Work to store a store's keys under a new element order (see
/// [`CellStore::relayout_job`]).
#[derive(Debug)]
pub struct RelayoutJob {
    /// The store's runs when the job was taken, oldest first (merged
    /// into one before they are re-keyed).
    pub(super) runs: Vec<std::sync::Arc<Run>>,
    pub(super) from: KeyCodec,
    pub(super) to: KeyCodec,
    /// Set by the store when writes outran the job (its buffer was sorted
    /// into a new run) or the key layout changed.
    pub(super) cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Work to pack a store's keys with wider fields, done without the store's
/// lock (see [`CellStore::widen_job`]).
#[derive(Debug)]
pub struct WidenJob {
    /// The store's runs when the job was taken.
    pub(super) runs: Vec<std::sync::Arc<Run>>,
    pub(super) from: KeyCodec,
    pub(super) to: KeyCodec,
    /// Set by the store when the key layout changed some other way.
    pub(super) cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// What a widening job wrote: the runs under the wider fields, in order,
/// and the key filter over their keys.
#[derive(Debug)]
pub struct Widened {
    pub(super) runs: Vec<std::sync::Arc<Run>>,
    pub(super) filter: KeyFilter,
}

impl WidenJob {
    /// The runs written again under the wider fields, in order, with the
    /// key filter over them (the keys change, and with them their hashes);
    /// `None` when the store called the job off.
    pub fn run(&self) -> Option<Widened> {
        let total = self.runs.iter().map(|r| r.len()).sum::<usize>();
        let mut filter = KeyFilter::build(total, std::iter::empty());
        let runs = self
            .runs
            .iter()
            .enumerate()
            .map(|(i, r)| {
                widen_run(r, &self.from, &self.to, Some(&self.cancelled), i == 0, &mut filter).map(std::sync::Arc::new)
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Widened { runs, filter })
    }
}

/// A key of `old` under the wider fields of `next` (the same element order).
#[inline]
pub(super) fn widen_key(k: u128, old: &KeyCodec, next: &KeyCodec, fields: &mut [ElementId]) -> u128 {
    old.decode_raw(k, fields);
    fields.iter().zip(&next.shifts).fold(0u128, |key, (f, s)| key | (u128::from(*f) << s))
}

/// A run written again under wider fields: key by key as it stands (wider
/// fields leave the order of the keys as it is), with its values, and each
/// key put in `filter`. `oldest`: the run is the store's oldest, built
/// without a Bloom filter (see `Run::without_bloom`). `None` when
/// `cancelled` is set meanwhile.
pub(super) fn widen_run(
    run: &Run,
    old: &KeyCodec,
    next: &KeyCodec,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
    oldest: bool,
    filter: &mut KeyFilter,
) -> Option<Run> {
    let RunKeys::Narrow(keys) = &run.keys else { unreachable!("codec/keys mismatch") };
    let mut fields = vec![0 as ElementId; old.shifts.len()];
    let mut out = RunBuilder::with_capacity(next.clone(), run.len());
    if oldest {
        out = out.oldest();
    }
    let (mut kbuf, mut vbuf) = ([0u128; BLOCK], [0f64; BLOCK]);
    for b in 0..keys.fences.len() {
        if b % 64 == 0 && cancelled.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            return None;
        }
        let n = keys.decode_block(b, &mut kbuf);
        run.values.decode_block(b, &mut vbuf);
        for (k, v) in kbuf[..n].iter().zip(&vbuf[..n]) {
            let k = widen_key(*k, old, next, &mut fields);
            filter.insert(key_hash(Key::Narrow(k)));
            out.push(k, *v);
        }
    }
    Some(out.finish())
}

/// Stores of fewer cells are not widened ahead of need (a field that
/// overflows is widened in passing, in 80 ms for a million cells).
pub const WIDEN_AHEAD_CELLS: usize = 1 << 18;
/// Cells in runs made while a widening job ran that are written again as
/// the job is installed, under the store's lock (more, and the job's work
/// is dropped: the store changed too much meanwhile).
pub(super) const WIDEN_INLINE_CELLS: usize = 1 << 20;

/// What a relayout built: the cells as one run under the new order, and
/// the key filter over them.
#[derive(Debug)]
pub struct Relaid {
    pub(super) run: Option<std::sync::Arc<Run>>,
    pub(super) filter: KeyFilter,
}

/// Cells a relayout re-keys and sorts at a time.
pub(super) const RELAYOUT_CHUNK: usize = 1 << 22;
/// Sorted pieces of a relayout merged at a time.
pub(super) const RELAYOUT_FAN: usize = 8;

impl RelayoutJob {
    /// Re-keys the run's cells a chunk at a time, sorts each chunk into a
    /// run and merges those into one (the cells are never held unpacked all
    /// at once). `None` when the store called the job off.
    pub fn run(&self) -> Option<Relaid> {
        let called_off = || self.cancelled.load(std::sync::atomic::Ordering::Relaxed);
        // Several runs (an idle store keeps a large oldest run apart from
        // a few newer ones): merged under the old order first, so newer
        // values win and removed cells go.
        let merged = match self.runs.len() {
            0 | 1 => self.runs.first().cloned(),
            _ => Some(std::sync::Arc::new(
                MergeJob {
                    inputs: self.runs.clone(),
                    bottom: true,
                    arity: self.from.shifts.len(),
                    codec: Some(self.from.clone()),
                }
                .run(),
            )),
        };
        if called_off() {
            return None;
        }
        let total = merged.as_ref().map_or(0, |r| r.len());
        let mut filter = KeyFilter::build(total, std::iter::empty());
        // Sorted pieces by size tier: `RELAYOUT_FAN` of one tier merge into the next.
        let mut tiers: Vec<Vec<std::sync::Arc<Run>>> = Vec::new();
        let merge_all = |inputs: Vec<std::sync::Arc<Run>>| -> std::sync::Arc<Run> {
            std::sync::Arc::new(
                MergeJob { inputs, bottom: true, arity: self.to.shifts.len(), codec: Some(self.to.clone()) }.run(),
            )
        };
        let flush = |chunk: &mut Vec<(u128, f64)>, tiers: &mut Vec<Vec<std::sync::Arc<Run>>>| {
            if chunk.is_empty() {
                return;
            }
            chunk.sort_unstable_by_key(|(k, _)| *k);
            // (Pieces of the one run the store will have: its oldest.)
            let mut b = RunBuilder::with_capacity(self.to.clone(), chunk.len()).oldest();
            for (k, v) in chunk.drain(..) {
                b.push(k, v);
            }
            let mut piece = std::sync::Arc::new(b.finish());
            for t in 0.. {
                if tiers.len() == t {
                    tiers.push(Vec::new());
                }
                tiers[t].push(piece);
                if tiers[t].len() < RELAYOUT_FAN {
                    break;
                }
                piece = merge_all(std::mem::take(&mut tiers[t]));
            }
        };
        if let Some(run) = &merged {
            let RunKeys::Narrow(keys) = &run.keys else { return None };
            let mut chunk: Vec<(u128, f64)> = Vec::with_capacity(RELAYOUT_CHUNK.min(total));
            let mut coords = vec![0; self.from.shifts.len()];
            let mut vals = [0f64; BLOCK];
            for b in 0..run.len().div_ceil(BLOCK) {
                let n = run.values.decode_block(b, &mut vals);
                for (j, &v) in vals[..n].iter().enumerate() {
                    if v == 0.0 {
                        continue;
                    }
                    self.from.decode(keys.get(b * BLOCK + j), &mut coords);
                    // (An element beyond the order's fields: never, as the
                    // order holds every element; dropped rather than packed
                    // into its neighbour's bits.)
                    if !self.to.fits(&coords) {
                        return None;
                    }
                    let k = self.to.encode(&coords);
                    filter.insert(key_hash(Key::Narrow(k)));
                    chunk.push((k, v));
                }
                if chunk.len() + BLOCK > RELAYOUT_CHUNK {
                    if called_off() {
                        return None;
                    }
                    flush(&mut chunk, &mut tiers);
                }
            }
            flush(&mut chunk, &mut tiers);
        }
        if called_off() {
            return None;
        }
        let mut pieces: Vec<std::sync::Arc<Run>> = tiers.into_iter().flatten().collect();
        let run = match pieces.len() {
            0 => None,
            1 => pieces.pop(),
            _ => Some(merge_all(pieces)),
        };
        Some(Relaid { run, filter })
    }
}

/// A sorted source of a merge: a run and the position of its head.
pub(super) struct Source<'a>(pub(super) &'a Run, pub(super) usize);

impl Source<'_> {
    /// The head key of a narrow source (`None` at the end, or for wide keys).
    pub(super) fn head_narrow(&self) -> Option<u128> {
        match &self.0.keys {
            RunKeys::Narrow(ks) if self.1 < ks.len() => Some(ks.get(self.1)),
            _ => None,
        }
    }

    pub(super) fn is_narrow(&self) -> bool {
        matches!(self.0.keys, RunKeys::Narrow(_))
    }

    pub(super) fn head_value(&self) -> f64 {
        self.0.value(self.1)
    }

    /// The head key alone (values are decoded only for the winner).
    pub(super) fn head_key(&self) -> Option<Key<'_>> {
        (self.1 < self.0.len()).then(|| self.0.key(self.1))
    }

    pub(super) fn head(&self) -> Option<(Key<'_>, f64)> {
        (self.1 < self.0.len()).then(|| (self.0.key(self.1), self.0.value(self.1)))
    }

    pub(super) fn advance(&mut self) {
        self.1 += 1;
    }
}

/// Most combinations of leading ids a region scan is split into key ranges
/// by before the cells are scanned (see [`Store::scan_tasks`]).
pub(super) const PREFIX_COMBOS: usize = 256;

/// Calls `f` with the key ranges of `keys[lo..hi]` (sorted, sharing the
/// bits above `lead[0]`) holding the combinations of the leading positions'
/// allowed ids (stored ordinals), position by position; consecutive ids of
/// the last position are one range. Ranges too short, or positions asking
/// for too many of their ids to narrow, are passed whole.
pub(super) fn narrow_spans(
    keys: &PackedKeys,
    codec: &KeyCodec,
    lead: &[(usize, &[ElementId])],
    lo: usize,
    hi: usize,
    f: &mut impl FnMut(usize, usize),
) {
    let Some((&(p, ids), rest)) = lead.split_first() else { return f(lo, hi) };
    if hi - lo < 64 || ids.len() * 8 > hi - lo {
        return f(lo, hi);
    }
    let (mut from, mut i) = (lo, 0);
    while i < ids.len() && from < hi {
        let mut j = i;
        if rest.is_empty() {
            while j + 1 < ids.len() && ids[j + 1] == ids[j] + 1 {
                j += 1;
            }
        }
        let a = keys.partition_point(from, hi, |k| codec.ord_at(k, p) < ids[i]);
        let b = keys.partition_point(a, hi, |k| codec.ord_at(k, p) <= ids[j]);
        if b > a {
            narrow_spans(keys, codec, rest, a, b, f);
        }
        from = b;
        i = j + 1;
    }
}

/// Calls `f` with the index ranges (`from..to`) that hold every key of
/// `keys` (sorted, sharing the bits above `order[0]`) whose ids lie in
/// `region`, narrowing to the key range of each allowed id, position by
/// position from the most significant. Ranges too small or positions too
/// permissive to narrow are passed in full (the caller checks membership).
pub(super) fn box_scan(
    keys: &PackedKeys,
    zones: &[(ElementId, ElementId)],
    lo: usize,
    hi: usize,
    order: &[usize],
    region: &[Option<Vec<ElementId>>],
    codec: &KeyCodec,
    f: &mut impl FnMut(usize, usize),
) {
    // Every key in lo..hi, except those in zones the zone map rules out on
    // a position still constrained.
    let all_from = |lo: usize, f: &mut dyn FnMut(usize, usize)| {
        let arity = codec.shifts.len();
        let constrained: Vec<usize> = order.iter().copied().filter(|&q| region[q].is_some()).collect();
        if constrained.is_empty() || zones.is_empty() || hi - lo < ZONE {
            return f(lo, hi);
        }
        let mut i = lo;
        while i < hi {
            let z = i / ZONE;
            let end = ((z + 1) * ZONE).min(hi);
            let wanted = constrained.iter().all(|&q| {
                let (min, max) = zones[z * arity + q];
                let ids = region[q].as_ref().expect("constrained");
                ids.get(ids.partition_point(|&e| e < min)).is_some_and(|&e| e <= max)
            });
            if wanted {
                f(i, end);
            }
            i = end;
        }
    };
    let all = |f: &mut dyn FnMut(usize, usize)| all_from(lo, f);
    let Some((&p, rest)) = order.split_first() else { return all(f) };
    let (s, b) = (codec.shifts[p], codec.bits[p]);
    let mask = if b >= 128 { u128::MAX } else { (1u128 << b) - 1 };
    let id_of = |k: u128| ((k >> s) & mask) as ElementId;
    let Some(ids) = region[p].as_ref() else {
        // Unconstrained here: the positions below vary freely within each
        // value of this one. With a constraint below, each value's run of
        // keys is narrowed on its own (its end found by galloping, the
        // constraint below by range) while the runs are long; a short run
        // means short runs ahead, and the rest is passed over linearly.
        if hi - lo < 64 || rest.iter().all(|&q| region[q].is_none()) {
            return all(f);
        }
        let mut from = lo;
        while from < hi {
            if hi - from < 64 {
                return all_from(from, f);
            }
            let id = id_of(keys.get(from));
            // Gallop past the run, then pin its end by binary search.
            let (mut step, mut last_in, mut probe) = (1usize, from, from + 1);
            while probe < hi && id_of(keys.get(probe)) == id {
                last_in = probe;
                step *= 2;
                probe = from + step;
            }
            let run_end = keys.partition_point(last_in + 1, probe.min(hi), |k| id_of(k) == id);
            if run_end - from < 64 {
                return all_from(from, f);
            }
            box_scan(keys, zones, from, run_end, rest, region, codec, f);
            from = run_end;
        }
        return;
    };
    if hi - lo < 64 || ids.len() * 8 > hi - lo {
        return all(f);
    }
    // Nothing to narrow below: runs of consecutive ids are one key range
    // each (elements created in hierarchy order have consecutive ids).
    if rest.iter().all(|&q| region[q].is_none()) {
        let mut from = lo;
        let mut i = 0;
        while i < ids.len() && from < hi {
            let mut j = i;
            while j + 1 < ids.len() && ids[j + 1] == ids[j] + 1 {
                j += 1;
            }
            let (first, last) = (ids[i], ids[j]);
            let a = keys.partition_point(from, hi, |k| id_of(k) < first);
            let b = keys.partition_point(a, hi, |k| id_of(k) <= last);
            if b > a {
                f(a, b);
            }
            from = b;
            i = j + 1;
        }
        return;
    }
    let mut from = lo;
    for &id in ids {
        let a = keys.partition_point(from, hi, |k| id_of(k) < id);
        let b = keys.partition_point(a, hi, |k| id_of(k) <= id);
        if b > a {
            box_scan(keys, zones, a, b, rest, region, codec, f);
        }
        from = b;
        if from >= hi {
            break;
        }
    }
}

/// Merges sorted sources (oldest first): each key once, with the newest
/// source's value.
pub(super) fn merge(sources: &mut [Source<'_>], mut f: impl FnMut(Key<'_>, f64)) {
    if let [Source(r, _)] = sources {
        // One run: values decoded a block at a time.
        let mut vals = [0f64; BLOCK];
        for b in 0..r.len().div_ceil(BLOCK) {
            let n = r.values.decode_block(b, &mut vals);
            for (j, v) in vals[..n].iter().enumerate() {
                f(r.key(b * BLOCK + j), *v);
            }
        }
        return;
    }
    if sources.iter().all(Source::is_narrow) {
        // Narrow keys: each source's head decoded once per step.
        let mut heads: Vec<Option<u128>> = sources.iter().map(Source::head_narrow).collect();
        loop {
            let mut best: Option<(usize, u128)> = None;
            for (s, h) in heads.iter().enumerate() {
                if let Some(k) = *h {
                    best = match best {
                        // Equal keys: the later (newer) source wins.
                        Some((b, bk)) if k > bk => Some((b, bk)),
                        _ => Some((s, k)),
                    };
                }
            }
            let Some((winner, k)) = best else { return };
            f(Key::Narrow(k), sources[winner].head_value());
            for (s, h) in heads.iter_mut().enumerate() {
                if *h == Some(k) {
                    sources[s].advance();
                    *h = sources[s].head_narrow();
                }
            }
        }
    }
    loop {
        // The smallest head key; the newest source holding it wins.
        let mut best: Option<(usize, Key<'_>)> = None;
        for (s, src) in sources.iter().enumerate() {
            if let Some(k) = src.head_key() {
                best = match best {
                    None => Some((s, k)),
                    Some((b, bk)) => match key_cmp(k, bk) {
                        std::cmp::Ordering::Less => Some((s, k)),
                        std::cmp::Ordering::Equal => Some((s.max(b), k)),
                        std::cmp::Ordering::Greater => Some((b, bk)),
                    },
                };
            }
        }
        let Some((winner, _)) = best else { return };
        let (key_owned, value) = {
            let (k, v) = sources[winner].head().expect("head");
            (OwnedKey::from(k), v)
        };
        f(key_owned.as_key(), value);
        for src in sources.iter_mut() {
            if src.head_key().is_some_and(|k| key_cmp(k, key_owned.as_key()) == std::cmp::Ordering::Equal) {
                src.advance();
            }
        }
    }
}
