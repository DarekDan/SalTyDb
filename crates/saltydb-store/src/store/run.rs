//! A sorted run of cells: its packed keys and values, the kernels that
//! unpack them, and the filter that says which keys a run may hold.

use super::*;

#[derive(Debug, Clone)]
pub(super) enum Keys<V> {
    Narrow(FxHashMap<u128, V>),
    Wide(FxHashMap<Box<[ElementId]>, V>),
}

impl<V> Keys<V> {
    pub(super) fn new(narrow: bool) -> Self {
        if narrow {
            Keys::Narrow(FxHashMap::default())
        } else {
            Keys::Wide(FxHashMap::default())
        }
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Keys::Narrow(m) => m.len(),
            Keys::Wide(m) => m.len(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A key in the store's encoding.
#[derive(Clone, Copy)]
pub(super) enum Key<'a> {
    Narrow(u128),
    Wide(&'a [ElementId]),
}

impl Keys<f64> {
    #[inline]
    pub(super) fn get(&self, key: Key<'_>) -> Option<f64> {
        match (self, key) {
            (Keys::Narrow(m), Key::Narrow(k)) => m.get(&k).copied(),
            (Keys::Wide(m), Key::Wide(k)) => m.get(k).copied(),
            _ => unreachable!("codec/keys mismatch"),
        }
    }
}

/// Sorted, immutable numeric cells (unique keys, ascending). A zero value
/// marks a cell removed after an older run stored it.
#[derive(Debug)]
pub struct Run {
    pub(super) keys: RunKeys,
    pub(super) values: PackedValues,
    /// Bloom filter over the keys (about 10 bits per key): most lookups of
    /// absent cells skip the run without searching it.
    pub(super) bloom: Buf<u64>,
    /// Zone map (narrow keys): per zone of `ZONE` keys and per position, the
    /// smallest and largest stored field (element id, or ordinal under a
    /// layout) in it (`zone * arity + position`). A
    /// region scan skips the zones that hold no requested id on a
    /// constrained position, which the key order cannot narrow for positions
    /// below an unconstrained one.
    pub(super) zones: Vec<(ElementId, ElementId)>,
    /// The run file that holds this run (0: none yet): a checkpoint writes
    /// a run once and refers to its file from then on.
    pub(super) file: std::sync::atomic::AtomicU64,
}

/// Keys per zone of the zone map.
pub(super) const ZONE: usize = BLOCK * 8;

/// Folds `keys` (ascending, starting a zone) into `zones`, one entry per
/// position per zone; `keys` may end mid-zone only as the last call.
pub(super) fn extend_zones(
    zones: &mut Vec<(ElementId, ElementId)>,
    codec: &KeyCodec,
    keys: impl IntoIterator<Item = u128>,
) {
    let arity = codec.shifts.len();
    for (i, k) in keys.into_iter().enumerate() {
        if i % ZONE == 0 {
            zones.extend(std::iter::repeat_n((ElementId::MAX, 0), arity));
        }
        let start = zones.len() - arity;
        for p in 0..arity {
            let e = codec.ord_at(k, p);
            let m = &mut zones[start + p];
            m.0 = m.0.min(e);
            m.1 = m.1.max(e);
        }
    }
}

#[inline]
pub(super) fn key_hash(key: Key<'_>) -> u64 {
    let h = match key {
        Key::Narrow(k) => (k as u64) ^ ((k >> 64) as u64).rotate_left(29),
        Key::Wide(k) => k.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100_0000_01b3)),
    };
    // splitmix64 finalizer
    let mut z = h.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

pub(super) const BLOOM_HASHES: u32 = 4;
/// Bloom filters up to this size are probed during scans; larger runs are
/// followed with a cursor instead (random probes into them miss the cache).
pub(super) const BLOOM_CACHED_BYTES: usize = 2 << 20;

/// The words of a filter of `bits` bits: whole blocks, as many as the bits
/// need. (They used to be rounded up to a power of two, which gave a run 10
/// to 20 bits per key and the key filter 12 to 24: on average half as much
/// again as asked for, and with the two filters together about as much
/// memory as the cells themselves.)
pub(super) fn bloom_words(bits: usize) -> usize {
    bits.div_ceil(64).max(BLOOM_BLOCK_WORDS).div_ceil(BLOOM_BLOCK_WORDS) * BLOOM_BLOCK_WORDS
}

pub(super) fn bloom_build(run: &Run) -> Vec<u64> {
    let words = bloom_words(run.len() * 10);
    let mut bits = vec![0u64; words];
    for i in 0..run.len() {
        bloom_insert(&mut bits, key_hash(run.key(i)));
    }
    bits
}

/// Words per Bloom block: one cache line. A key's bits all fall in one
/// block (blocked Bloom filter), so a probe into a filter far larger than
/// the cache costs one miss instead of one per bit.
pub(super) const BLOOM_BLOCK_WORDS: usize = 8;

/// The block and the bit masks per word a key sets.
#[inline]
pub(super) fn bloom_block(bits: &[u64], h: u64) -> (usize, [(usize, u64); BLOOM_HASHES as usize]) {
    bloom_block_of(bits.len(), h)
}

/// [`bloom_block`] of a filter of `len` words.
#[inline]
pub(super) fn bloom_block_of(len: usize, h: u64) -> (usize, [(usize, u64); BLOOM_HASHES as usize]) {
    let blocks = len / BLOOM_BLOCK_WORDS;
    // (The hash scaled to the count of blocks.)
    let block = (((h >> 32) * blocks as u64) >> 32) as usize;
    let mut masks = [(0usize, 0u64); BLOOM_HASHES as usize];
    let mut x = h as u32;
    for m in &mut masks {
        // 9 bits per probe: 3 for the word, 6 for the bit.
        *m = ((x & 7) as usize, 1u64 << ((x >> 3) & 63));
        x = x.rotate_right(9) ^ (x >> 2);
    }
    (block * BLOOM_BLOCK_WORDS, masks)
}

#[inline]
pub(super) fn bloom_insert(bits: &mut [u64], h: u64) {
    let (base, masks) = bloom_block(bits, h);
    for (w, m) in masks {
        bits[base + w] |= m;
    }
}

/// Whether a key may be among those inserted; `true` for a filter with no
/// bits (the oldest run of a store with a key filter has none: see
/// [`Run::without_bloom`]).
#[inline]
pub(super) fn bloom_may_contain(bits: &[u64], h: u64) -> bool {
    if bits.is_empty() {
        return true;
    }
    let (base, masks) = bloom_block(bits, h);
    masks.iter().all(|&(w, m)| bits[base + w] & m != 0)
}

/// Keys per packed block.
pub(super) const BLOCK: usize = 128;

/// Sorted packed keys, compressed: blocks of 128 keys stored as bit-packed
/// differences from the block's first key (at the width the block needs).
#[derive(Debug, Default)]
pub struct PackedKeys {
    pub(super) len: usize,
    /// First key of each block.
    pub(super) fences: Buf<u128>,
    /// Per block: bits per difference, and where its bits start.
    pub(super) widths: Buf<u8>,
    pub(super) starts: Buf<u64>,
    pub(super) words: Buf<u64>,
}

#[inline]
pub(super) fn read_bits(words: &[u64], mut pos: u64, width: u32) -> u128 {
    let mut out: u128 = 0;
    let mut got = 0u32;
    while got < width {
        // (A position past the words comes of a damaged file's tables:
        // read as zero, not as an index out of bounds, which ends the
        // server, and at every start once the block is read: robustness X8.)
        let w = words.get((pos / 64) as usize).copied().unwrap_or(0);
        let off = (pos % 64) as u32;
        let take = (64 - off).min(width - got);
        let chunk = if take == 64 { w } else { (w >> off) & ((1u64 << take) - 1) };
        out |= (chunk as u128) << got;
        got += take;
        pos += take as u64;
    }
    out
}

/// Reads up to 64 bits at a bit position (one or two words).
#[inline]
pub(super) fn read_u64(words: &[u64], pos: u64, width: u32) -> u64 {
    let i = (pos / 64) as usize;
    let off = (pos % 64) as u32;
    // (Past the words: zero, see `read_bits`.)
    let mut v = words.get(i).copied().unwrap_or(0) >> off;
    if off + width > 64 {
        v |= words.get(i + 1).copied().unwrap_or(0) << (64 - off);
    }
    if width == 64 {
        v
    } else {
        v & ((1u64 << width) - 1)
    }
}

pub(super) fn write_bits(words: &mut Vec<u64>, mut pos: u64, width: u32, value: u128) {
    let mut put = 0u32;
    while put < width {
        let i = (pos / 64) as usize;
        if i >= words.len() {
            words.push(0);
        }
        let off = (pos % 64) as u32;
        let take = (64 - off).min(width - put);
        let chunk = ((value >> put) as u64) & if take == 64 { u64::MAX } else { (1u64 << take) - 1 };
        words[i] |= chunk << off;
        put += take;
        pos += take as u64;
    }
}

impl PackedKeys {
    /// Gives back the room its arrays have beyond what they hold.
    pub(super) fn shrink_to_fit(&mut self) {
        self.fences.shrink_to_fit();
        self.widths.shrink_to_fit();
        self.starts.shrink_to_fit();
        self.words.shrink_to_fit();
    }

    /// Packs keys given in ascending order.
    pub(super) fn from_sorted(keys: impl IntoIterator<Item = u128>) -> PackedKeys {
        let mut p = PackedKeys::default();
        let mut block: Vec<u128> = Vec::with_capacity(BLOCK);
        for k in keys {
            block.push(k);
            if block.len() == BLOCK {
                p.push_block(&block);
                block.clear();
            }
        }
        if !block.is_empty() {
            p.push_block(&block);
        }
        p
    }

    pub(super) fn push_block(&mut self, block: &[u128]) {
        let first = block[0];
        let span = block[block.len() - 1] - first;
        let width = 128 - span.leading_zeros();
        let start = self.words.len() as u64 * 64;
        self.fences.push(first);
        self.widths.push(width as u8);
        self.starts.push(start);
        if width > 0 {
            let mut pos = start;
            let words = self.words.vec_mut();
            for &k in block {
                write_bits(words, pos, width, k - first);
                pos += width as u64;
            }
        }
        self.len += block.len();
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn get(&self, i: usize) -> u128 {
        let (b, j) = (i / BLOCK, i % BLOCK);
        let w = self.widths[b] as u32;
        if w == 0 {
            return self.fences[b];
        }
        let at = self.starts[b] + (j as u64) * u64::from(w);
        // (Nearly always 64 bits or fewer a key within its block: one or
        // two words read, where the general read loops over a 128-bit
        // value: 13 ns a key, and a search reads several.)
        if w <= 64 {
            return self.fences[b] + u128::from(read_u64(&self.words, at, w));
        }
        self.fences[b] + read_bits(&self.words, at, w)
    }

    /// Unpacks block `b` into `out`; returns how many keys it holds.
    pub fn decode_block(&self, b: usize, out: &mut [u128; BLOCK]) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            let w = u32::from(self.widths[b]);
            if (1..=wide::MAX_WIDTH).contains(&w) && wide::enabled() {
                let n = if b + 1 == self.fences.len() { self.len - b * BLOCK } else { BLOCK };
                // SAFETY: the processor has AVX2 (checked at run time).
                unsafe { wide::keys(&self.words, self.starts[b], w, self.fences[b], &mut out[..n]) };
                return n;
            }
        }
        self.decode_block_plain(b, out)
    }

    /// [`Self::decode_block`] in portable code.
    pub(super) fn decode_block_plain(&self, b: usize, out: &mut [u128; BLOCK]) -> usize {
        let n = if b + 1 == self.fences.len() { self.len - b * BLOCK } else { BLOCK };
        let (w, first) = (self.widths[b] as u32, self.fences[b]);
        if w == 0 {
            out[..n].fill(first);
            return n;
        }
        let start = self.starts[b];
        if w <= 64 {
            for (j, o) in out[..n].iter_mut().enumerate() {
                *o = first + u128::from(read_u64(&self.words, start + j as u64 * u64::from(w), w));
            }
        } else {
            for (j, o) in out[..n].iter_mut().enumerate() {
                *o = first + read_bits(&self.words, start + j as u64 * u64::from(w), w);
            }
        }
        n
    }

    /// Position of a key.
    #[inline]
    pub fn find(&self, key: u128) -> Option<usize> {
        let b = self.fences.partition_point(|f| *f <= key).checked_sub(1)?;
        let first = self.fences[b];
        let w = self.widths[b] as u32;
        let count = if b + 1 == self.fences.len() { self.len - b * BLOCK } else { BLOCK };
        let diff = key - first;
        if w < 128 && diff >> w != 0 {
            return None;
        }
        let (mut lo, mut hi) = (0usize, count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let d = if w == 0 { 0 } else { read_bits(&self.words, self.starts[b] + (mid as u64) * w as u64, w) };
            match d.cmp(&diff) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(b * BLOCK + mid),
            }
        }
        None
    }

    /// First position in `lo..hi` where `pred` stops holding (`pred`
    /// holds for a prefix).
    pub fn partition_point(&self, lo: usize, hi: usize, pred: impl Fn(u128) -> bool) -> usize {
        let (mut lo, mut hi) = (lo, hi);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if pred(self.get(mid)) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    pub(super) fn bytes(&self) -> usize {
        self.fences.len() * (16 + 1 + 8) + self.words.len() * 8
    }
}

/// Powers of ten values are scaled by before packing.
/// Blocks of packed keys and values unpacked four at a time with AVX2,
/// chosen at run time on processors that have it (`SALTYDB_NO_SIMD=1`
/// turns it off). Each value is one unaligned 8-byte load, shifted and
/// masked in its lane; no gather instruction is used (slow on processors
/// with the Downfall mitigation). The results are the same bits as the
/// portable loops give: integers below 2^51 convert exactly, and the
/// division by the power of ten is the same operation.
#[cfg(target_arch = "x86_64")]
pub(super) mod wide {
    use std::arch::x86_64::*;
    use std::sync::atomic::{AtomicU8, Ordering};

    use super::{pow10, read_u64, ValueBlock, RAW};

    /// The widest packed value one 8-byte load holds at any bit offset.
    pub(super) const MAX_WIDTH: u32 = 56;

    /// 0: not looked at yet; 1: on; 2: off.
    static STATE: AtomicU8 = AtomicU8::new(0);

    pub(super) fn enabled() -> bool {
        match STATE.load(Ordering::Relaxed) {
            1 => true,
            2 => false,
            _ => {
                let on = is_x86_feature_detected!("avx2") && std::env::var_os("SALTYDB_NO_SIMD").is_none();
                STATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
                on
            }
        }
    }

    /// Turns the kernels on or off (measurements and tests); `None` looks
    /// at the processor again.
    #[cfg(test)]
    pub(in crate::store) fn force(on: Option<bool>) {
        STATE.store(
            match on {
                Some(true) if is_x86_feature_detected!("avx2") => 1,
                Some(_) => 2,
                None => 0,
            },
            Ordering::Relaxed,
        );
    }

    /// Whether a block of values converts exactly: packed (not plain
    /// `f64`s), and every integer in it below 2^51 in magnitude.
    pub(super) fn fits(blk: ValueBlock) -> bool {
        blk.width != RAW && blk.width != 0 && blk.width <= 50 && blk.base.unsigned_abs() < (1 << 50)
    }

    fn as_bytes(words: &[u64]) -> &[u8] {
        // SAFETY: any u64 slice is readable as bytes.
        unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), words.len() * 8) }
    }

    /// How many values from bit `start` on can be read with 8-byte loads
    /// that stay inside the buffer.
    fn loadable(bytes: &[u8], start: u64, w: u64, n: usize) -> usize {
        let safe = (bytes.len().saturating_sub(8) as u64 * 8).saturating_sub(start) / w.max(1);
        n.min(safe as usize)
    }

    #[target_feature(enable = "avx2")]
    unsafe fn load4(bytes: &[u8], pos: u64, w: u64) -> __m256i {
        let at = |k: u64| {
            let p = pos + k * w;
            (bytes.as_ptr().add((p >> 3) as usize).cast::<u64>().read_unaligned() >> (p & 7)) as i64
        };
        _mm256_set_epi64x(at(3), at(2), at(1), at(0))
    }

    /// Keys of a block: `first` plus each packed difference (`w` bits,
    /// 1 to 56).
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn keys(words: &[u64], start: u64, w: u32, first: u128, out: &mut [u128]) {
        let bytes = as_bytes(words);
        let mask = _mm256_set1_epi64x(((1u64 << w) - 1) as i64);
        let (first_lo, first_hi) =
            (_mm256_set1_epi64x(first as u64 as i64), _mm256_set1_epi64x((first >> 64) as u64 as i64));
        // Unsigned compare through the sign bit, for the carry into the
        // high half.
        let sign = _mm256_set1_epi64x(i64::MIN);
        let flo = _mm256_xor_si256(first_lo, sign);
        let groups = loadable(bytes, start, u64::from(w), out.len()) / 4;
        let dst = out.as_mut_ptr().cast::<__m256i>();
        for g in 0..groups {
            let v = _mm256_and_si256(load4(bytes, start + (g as u64 * 4) * u64::from(w), u64::from(w)), mask);
            let lo = _mm256_add_epi64(first_lo, v);
            let carry = _mm256_cmpgt_epi64(flo, _mm256_xor_si256(lo, sign));
            let hi = _mm256_sub_epi64(first_hi, carry);
            let a = _mm256_unpacklo_epi64(lo, hi);
            let b = _mm256_unpackhi_epi64(lo, hi);
            _mm256_storeu_si256(dst.add(g * 2), _mm256_permute2x128_si256(a, b, 0x20));
            _mm256_storeu_si256(dst.add(g * 2 + 1), _mm256_permute2x128_si256(a, b, 0x31));
        }
        for (j, o) in out.iter_mut().enumerate().skip(groups * 4) {
            *o = first + u128::from(read_u64(words, start + j as u64 * u64::from(w), w));
        }
    }

    /// Values of a block that [`fits`].
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn values(words: &[u64], blk: ValueBlock, out: &mut [f64]) {
        let bytes = as_bytes(words);
        let w = u32::from(blk.width);
        let mask = _mm256_set1_epi64x(((1u64 << w) - 1) as i64);
        let base = _mm256_set1_epi64x(blk.base);
        // An integer below 2^51 as a double: its bits added to those of
        // 1.5 * 2^52, less that number.
        let magic_i = _mm256_set1_epi64x(0x4338_0000_0000_0000);
        let magic_d = _mm256_set1_pd(6_755_399_441_055_744.0);
        let pow = _mm256_set1_pd(pow10(blk.scale));
        let groups = loadable(bytes, blk.start, u64::from(w), out.len()) / 4;
        for g in 0..groups {
            let off = _mm256_and_si256(load4(bytes, blk.start + (g as u64 * 4) * u64::from(w), u64::from(w)), mask);
            let x = _mm256_add_epi64(base, off);
            let d = _mm256_sub_pd(_mm256_castsi256_pd(_mm256_add_epi64(x, magic_i)), magic_d);
            let v = if blk.scale == 0 { d } else { _mm256_div_pd(d, pow) };
            _mm256_storeu_pd(out.as_mut_ptr().add(g * 4), v);
        }
        for (j, o) in out.iter_mut().enumerate().skip(groups * 4) {
            let off = read_u64(words, blk.start + j as u64 * u64::from(w), w) as i64;
            let x = (blk.base + off) as f64;
            *o = if blk.scale == 0 { x } else { x / pow10(blk.scale) };
        }
    }
}

/// (To ten places: rates, exchange rates and shares are stored to five and
/// more, and a block with one such went to plain `f64`s, eight bytes a
/// value. A scale past what a value needs is never tried: the least that
/// reads every value back bit for bit is taken.)
pub(super) const POW10: [f64; 11] = [1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10];

/// The power of ten a block of a run scales its values by. The scale is a
/// byte of the file: one past the table (a damaged file, which its checksum
/// tells) reads as the last, not as an index out of bounds, which ends the
/// server.
#[inline(always)]
pub(super) fn pow10(scale: u8) -> f64 {
    POW10[(scale as usize).min(POW10.len() - 1)]
}

/// A block stored as plain `f64`s.
pub(super) const RAW: u8 = u8::MAX;

/// One block of packed values (stored in run files as it is).
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub(super) struct ValueBlock {
    /// Smallest scaled value of the block.
    pub(super) base: i64,
    /// Bit position in `words`, or index in `raw`.
    pub(super) start: u64,
    /// Values are integers divided by `10^scale`.
    pub(super) scale: u8,
    /// Bits per value above `base`; `RAW` for plain `f64`s.
    pub(super) width: u8,
    pub(super) pad: [u8; 6],
}

// SAFETY: `repr(C)`, 24 bytes without implicit padding, integers only.
unsafe impl Plain for ValueBlock {}
const _: () = assert!(std::mem::size_of::<ValueBlock>() == 24);

/// Run values in blocks of 128. Planning data is mostly integers or
/// decimals with few places, so a block whose values are all exact
/// multiples of `10^-k` (k <= 10) is stored as offsets from its smallest value
/// at the bit width the block needs (amounts from 1 to 100: 7 bits); other
/// blocks keep plain `f64`s. Decoding reproduces every value bit for bit
/// (checked when packing).
#[derive(Debug, Default)]
pub struct PackedValues {
    pub(super) len: usize,
    pub(super) blocks: Buf<ValueBlock>,
    pub(super) words: Buf<u64>,
    pub(super) raw: Buf<f64>,
}

impl PackedValues {
    /// Gives back the room its arrays have beyond what they hold.
    pub(super) fn shrink_to_fit(&mut self) {
        self.blocks.shrink_to_fit();
        self.words.shrink_to_fit();
        self.raw.shrink_to_fit();
    }

    pub(super) fn from_vec(values: Vec<f64>) -> PackedValues {
        let mut p = PackedValues::default();
        for block in values.chunks(BLOCK) {
            p.push_block(block);
        }
        p
    }

    /// The scaled integers of a block, if every value decodes back exactly.
    pub(super) fn scaled(block: &[f64], scale: usize) -> Option<(i64, i64)> {
        let (mut lo, mut hi) = (i64::MAX, i64::MIN);
        for &v in block {
            let x = (v * POW10[scale]).round();
            if !x.is_finite() || x.abs() >= 9.0e15 {
                return None;
            }
            let i = x as i64;
            if ((i as f64) / POW10[scale]).to_bits() != v.to_bits() {
                return None;
            }
            lo = lo.min(i);
            hi = hi.max(i);
        }
        Some((lo, hi))
    }

    pub(super) fn push_block(&mut self, block: &[f64]) {
        self.len += block.len();
        let packed = (0..POW10.len()).find_map(|s| Self::scaled(block, s).map(|r| (s, r)));
        match packed {
            Some((scale, (lo, hi))) => {
                let span = (hi - lo) as u64;
                let width = 64 - span.leading_zeros();
                let start = self.words.len() as u64 * 64;
                self.blocks.push(ValueBlock { base: lo, scale: scale as u8, width: width as u8, start, pad: [0; 6] });
                if width > 0 {
                    let mut pos = start;
                    let words = self.words.vec_mut();
                    for &v in block {
                        let i = (v * POW10[scale]).round() as i64;
                        write_bits(words, pos, width, (i - lo) as u64 as u128);
                        pos += width as u64;
                    }
                }
            }
            None => {
                self.blocks.push(ValueBlock {
                    base: 0,
                    scale: 0,
                    width: RAW,
                    start: self.raw.len() as u64,
                    pad: [0; 6],
                });
                self.raw.extend_from_slice(block);
            }
        }
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(super) fn get(&self, i: usize) -> f64 {
        let b = self.blocks[i / BLOCK];
        let j = (i % BLOCK) as u64;
        match b.width {
            RAW => self.raw.get(b.start as usize + j as usize).copied().unwrap_or(0.0),
            0 => (b.base as f64) / pow10(b.scale),
            w => {
                let n = (b.base + read_u64(&self.words, b.start + j * w as u64, w as u32) as i64) as f64;
                if b.scale == 0 {
                    n
                } else {
                    n / pow10(b.scale)
                }
            }
        }
    }

    /// Decodes block `b` into `out`; returns how many values it holds.
    pub(super) fn decode_block(&self, b: usize, out: &mut [f64; BLOCK]) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            let blk = self.blocks[b];
            if wide::fits(blk) && wide::enabled() {
                let n = (self.len - b * BLOCK).min(BLOCK);
                // SAFETY: the processor has AVX2 (checked at run time).
                unsafe { wide::values(&self.words, blk, &mut out[..n]) };
                return n;
            }
        }
        self.decode_block_plain(b, out)
    }

    /// [`Self::decode_block`] in portable code.
    pub(super) fn decode_block_plain(&self, b: usize, out: &mut [f64; BLOCK]) -> usize {
        let n = (self.len - b * BLOCK).min(BLOCK);
        let blk = self.blocks[b];
        match blk.width {
            RAW => match (blk.start as usize).checked_add(n).and_then(|end| self.raw.get(blk.start as usize..end)) {
                Some(raw) => out[..n].copy_from_slice(raw),
                None => out[..n].fill(0.0),
            },
            w => {
                let pow = pow10(blk.scale);
                for (j, o) in out[..n].iter_mut().enumerate() {
                    let off = if w == 0 {
                        0
                    } else {
                        read_u64(&self.words, blk.start + j as u64 * w as u64, w as u32) as i64
                    };
                    let x = (blk.base + off) as f64;
                    *o = if blk.scale == 0 { x } else { x / pow };
                }
            }
        }
        n
    }

    pub(super) fn bytes(&self) -> usize {
        self.blocks.len() * std::mem::size_of::<ValueBlock>() + self.words.len() * 8 + self.raw.len() * 8
    }
}

#[derive(Debug)]
pub(super) enum RunKeys {
    Narrow(PackedKeys),
    /// `arity` ids per key, flattened.
    Wide(usize, Vec<ElementId>),
}

impl Run {
    /// The words its packed keys and values take (0 for wide keys or raw
    /// values): what a run merged from it needs, at most about.
    pub(super) fn packed_words(&self) -> (usize, usize) {
        let keys = match &self.keys {
            RunKeys::Narrow(k) => k.words.len(),
            RunKeys::Wide(..) => 0,
        };
        (keys, self.values.words.len())
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.len() == 0
    }

    #[inline]
    pub(super) fn value(&self, i: usize) -> f64 {
        self.values.get(i)
    }

    /// A run over sorted keys; `zones` is the zone map of narrow keys under
    /// the store's layout (see [`extend_zones`]), empty for wide keys.
    pub(super) fn new(keys: RunKeys, values: Vec<f64>, zones: Vec<(ElementId, ElementId)>) -> Run {
        let mut values = PackedValues::from_vec(values);
        values.words.shrink_to_fit();
        values.blocks.shrink_to_fit();
        values.raw.shrink_to_fit();
        let mut run = Run { keys, values, bloom: Buf::default(), zones, file: Default::default() };
        run.bloom = bloom_build(&run).into();
        run
    }

    /// A run from loaded packed parts (see [`RunFrame`]): the Bloom filter
    /// and zone map are rebuilt from the keys.
    pub(super) fn from_parts(
        keys: PackedKeys,
        values: PackedValues,
        codec: &KeyCodec,
        filter: &mut KeyFilter,
        oldest: bool,
    ) -> Run {
        // One pass over the keys: Bloom filter, zone map and the store's key
        // filter together (a load of a billion cells decodes each key once).
        let arity = codec.shifts.len();
        let mut zones = Vec::with_capacity(keys.len().div_ceil(ZONE) * arity);
        // (The oldest run of the store has none: see `Self::without_bloom`.)
        let words = if oldest { 0 } else { bloom_words(keys.len() * 10) };
        let mut bloom = vec![0u64; words];
        for i in 0..keys.len() {
            let k = keys.get(i);
            let h = key_hash(Key::Narrow(k));
            if !oldest {
                bloom_insert(&mut bloom, h);
            }
            filter.insert(h);
            if i % ZONE == 0 {
                zones.extend(std::iter::repeat_n((ElementId::MAX, 0), arity));
            }
            let start = zones.len() - arity;
            for p in 0..arity {
                let e = codec.ord_at(k, p);
                let m = &mut zones[start + p];
                m.0 = m.0.min(e);
                m.1 = m.1.max(e);
            }
        }
        Run { keys: RunKeys::Narrow(keys), values, bloom: bloom.into(), zones, file: Default::default() }
    }

    /// This run without its Bloom filter, for the oldest run of a store
    /// with narrow keys: a read asks the store's key filter, which covers
    /// every key held, and looks in the oldest run when no newer one holds
    /// the key, so that run's filter (10 bits a key, most of the cells) is
    /// never asked (see `CellStore::lookup`). A run with no filter is
    /// searched by any read that reaches it.
    pub(super) fn without_bloom(mut self) -> Run {
        self.bloom = Buf::default();
        self
    }

    /// A narrow run over sorted keys, with its zone map.
    pub(super) fn narrow(keys: &[u128], values: Vec<f64>, codec: &KeyCodec) -> Run {
        let mut zones = Vec::with_capacity(keys.len().div_ceil(ZONE) * codec.shifts.len());
        extend_zones(&mut zones, codec, keys.iter().copied());
        Run::new(RunKeys::Narrow(PackedKeys::from_sorted(keys.iter().copied())), values, zones)
    }

    #[inline]
    pub(super) fn get(&self, key: Key<'_>) -> Option<f64> {
        self.get_hashed(key, key_hash(key))
    }

    #[inline]
    pub(super) fn get_hashed(&self, key: Key<'_>, hash: u64) -> Option<f64> {
        self.get_probed(key, hash, true)
    }

    /// `probe`: whether the run's own filter is asked first (not for a key
    /// another filter has all but placed in this run).
    #[inline]
    pub(super) fn get_probed(&self, key: Key<'_>, hash: u64, probe: bool) -> Option<f64> {
        if probe && !bloom_may_contain(&self.bloom, hash) {
            return None;
        }
        let i = match (&self.keys, key) {
            (RunKeys::Narrow(ks), Key::Narrow(k)) => ks.find(k)?,
            (RunKeys::Wide(n, flat), Key::Wide(k)) => {
                let count = flat.len() / n;
                let (mut lo, mut hi) = (0usize, count);
                loop {
                    if lo >= hi {
                        return None;
                    }
                    let mid = (lo + hi) / 2;
                    match flat[mid * n..mid * n + n].cmp(k) {
                        std::cmp::Ordering::Less => lo = mid + 1,
                        std::cmp::Ordering::Greater => hi = mid,
                        std::cmp::Ordering::Equal => break mid,
                    }
                }
            }
            _ => unreachable!("codec/keys mismatch"),
        };
        Some(self.values.get(i))
    }

    pub(super) fn key(&self, i: usize) -> Key<'_> {
        match &self.keys {
            RunKeys::Narrow(ks) => Key::Narrow(ks.get(i)),
            RunKeys::Wide(n, flat) => Key::Wide(&flat[i * n..i * n + n]),
        }
    }

    /// Heap bytes held.
    pub(super) fn bytes(&self) -> usize {
        let keys = match &self.keys {
            RunKeys::Narrow(k) => k.bytes(),
            RunKeys::Wide(_, f) => f.len() * 4,
        };
        keys + self.values.bytes() + self.bloom.len() * 8 + self.zones.len() * 8
    }
}

pub(super) fn key_cmp(a: Key<'_>, b: Key<'_>) -> std::cmp::Ordering {
    match (a, b) {
        (Key::Narrow(x), Key::Narrow(y)) => x.cmp(&y),
        (Key::Wide(x), Key::Wide(y)) => x.cmp(y),
        _ => unreachable!("codec/keys mismatch"),
    }
}

/// Cells written since the last freeze stay in a hash map up to this many;
/// then they are sorted into a run.
pub(super) const BUFFER_CELLS: usize = 1 << 16;
/// An idle store sorts a buffer of at least this many cells into a run
/// without waiting for it to fill: a region scan visits every cell of the
/// buffer, and searches a run.
pub(super) const IDLE_FREEZE_CELLS: usize = 1 << 10;
/// An idle store merges its runs into one, except that the oldest run is
/// left alone while everything newer is less than 1/this of it: a few
/// cells written to a large cube must not rewrite the cube.
pub(super) const IDLE_REWRITE_RATIO: usize = 8;
/// Runs kept before the newest are merged whatever their sizes. Each run
/// costs a point read a Bloom probe and a scan a cursor; merging a run
/// much larger than what merges into it rewrites it for little.
pub(super) const MAX_RUNS: usize = 12;
/// A run is merged into when what merges into it is at least this fraction
/// of its size (tiers about 3x apart: a cell is rewritten about
/// log3(cells / buffer) times over a load).
pub(super) const MERGE_RATIO: usize = 2;

/// Numeric cells: a hash map of recent writes over sorted, shared runs.
/// String cells: a hash map.
/// A Bloom filter over every key a store has held (narrow keys): a write
/// of a key never stored skips the search of every layer for the value it
/// replaces (the common case of a load), and a read of an absent cell
/// answers at once. Removals leave it alone, so it is rebuilt at twice the
/// size once the keys inserted outgrow it. A copy of a store (a snapshot
/// for a reader) shares the bits: they only gain keys, so they cover what
/// the copy holds for as long as it lives, and the oldest run, which most
/// cells are in, needs no Bloom filter of its own. A copy written to takes
/// the bits for its own first (see [`Self::insert`]).
#[derive(Debug, Default)]
pub(super) struct KeyFilter {
    pub(super) bits: std::sync::Arc<FilterBits>,
    /// The bits are another store's (this is a copy of it): the first key
    /// this one adds copies them.
    pub(super) borrowed: bool,
    pub(super) inserted: usize,
    /// A rebuild is under way on another thread (see
    /// [`CellStore::filter_rebuild_due`]): keys inserted meanwhile are kept
    /// to go into the new filter as well.
    pub(super) rebuilding: bool,
    pub(super) pending: Vec<u64>,
    /// Bumped by every change to the bits.
    pub(super) generation: u64,
    /// The generation written to a filter file and that file's id (0:
    /// none), shared with the copies of the store a checkpoint is written
    /// from: a checkpoint refers to the file while the bits are unchanged.
    pub(super) saved: std::sync::Arc<(std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64)>,
}

impl Clone for KeyFilter {
    fn clone(&self) -> Self {
        KeyFilter { bits: self.bits.clone(), borrowed: true, inserted: self.inserted, ..Default::default() }
    }
}

/// The words of a key filter, shared by a store and its copies. Only the
/// store that owns them sets bits (a copy that adds a key takes a copy of
/// its own first), while copies read them on other threads: words that
/// are read and written as atomics, relaxed (a bit set after a copy was
/// taken is for a key the copy does not hold; one set before was set
/// under the store's lock the copy was taken under).
#[derive(Debug, Default)]
pub(super) struct FilterBits(Box<[std::sync::atomic::AtomicU64]>);

impl FilterBits {
    pub(super) fn from_vec(words: Vec<u64>) -> FilterBits {
        FilterBits(words.into_iter().map(std::sync::atomic::AtomicU64::new).collect())
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub(super) fn word(&self, i: usize) -> u64 {
        self.0[i].load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The words as they are now.
    pub(super) fn to_vec(&self) -> Vec<u64> {
        (0..self.len()).map(|i| self.word(i)).collect()
    }

    #[inline]
    pub(super) fn may_contain(&self, h: u64) -> bool {
        let (base, masks) = bloom_block_of(self.len(), h);
        masks.iter().all(|&(w, m)| self.word(base + w) & m != 0)
    }

    /// Sets the key's bits (by the one store that owns the words: a load
    /// and a store, no read-modify-write).
    #[inline]
    fn insert(&self, h: u64) {
        let (base, masks) = bloom_block_of(self.len(), h);
        for (w, m) in masks {
            let word = &self.0[base + w];
            word.store(word.load(std::sync::atomic::Ordering::Relaxed) | m, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn as_ptr(&self) -> *const u64 {
        self.0.as_ptr() as *const u64
    }
}

/// Bits per inserted key the filter is rebuilt below.
pub(super) const FILTER_MIN_BITS_PER_KEY: usize = 8;
/// Stores at least this large rebuild their key filter on a background
/// thread (a rebuild is one pass over every key).
pub(super) const FILTER_BACKGROUND_CELLS: usize = 1 << 22;

/// A key filter's contents, built away from the store.
pub struct KeyFilterParts {
    pub(super) bits: Vec<u64>,
    pub(super) inserted: usize,
}

impl KeyFilter {
    /// Heap bytes held: the bits and the keys kept for a rebuild.
    pub(super) fn bytes(&self) -> usize {
        self.bits.len() * 8 + self.pending.capacity() * 8
    }

    pub(super) fn new(bits: Vec<u64>, inserted: usize) -> KeyFilter {
        KeyFilter {
            bits: std::sync::Arc::new(FilterBits::from_vec(bits)),
            inserted,
            generation: 1,
            ..Default::default()
        }
    }

    /// A filter with these bits, loaded from file `file`.
    pub(super) fn from_file(bits: Vec<u64>, inserted: usize, file: u64) -> KeyFilter {
        let f = KeyFilter::new(bits, inserted);
        f.saved.0.store(f.generation, std::sync::atomic::Ordering::Relaxed);
        f.saved.1.store(file, std::sync::atomic::Ordering::Relaxed);
        f
    }

    /// The file holding exactly these bits (0: none).
    pub(super) fn file(&self) -> u64 {
        let (gen, file) = (
            self.saved.0.load(std::sync::atomic::Ordering::Acquire),
            self.saved.1.load(std::sync::atomic::Ordering::Acquire),
        );
        if gen == self.generation {
            file
        } else {
            0
        }
    }

    /// Records that these bits were written to file `file`.
    pub(super) fn set_file(&self, file: u64) {
        self.saved.1.store(file, std::sync::atomic::Ordering::Release);
        self.saved.0.store(self.generation, std::sync::atomic::Ordering::Release);
    }

    /// Asks for the key's block of the filter to be brought into the cache
    /// (a loop over many keys asks a few keys ahead).
    #[inline]
    pub(super) fn prefetch(&self, h: u64) {
        #[cfg(target_arch = "x86_64")]
        if !self.bits.is_empty() {
            let (base, _) = bloom_block_of(self.bits.len(), h);
            // SAFETY: `base` is a block of `bits`; a prefetch reads nothing.
            unsafe {
                std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(
                    self.bits.as_ptr().add(base) as *const i8
                )
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = h;
    }

    /// Whether the key may be stored (`true` without a filter).
    #[inline]
    pub(super) fn may_contain(&self, h: u64) -> bool {
        self.bits.is_empty() || self.bits.may_contain(h)
    }

    #[inline]
    pub(super) fn insert(&mut self, h: u64) {
        if !self.bits.is_empty() && !self.bits.may_contain(h) {
            // A key the filter covers already (written before) leaves the
            // bits as they are. A copy's first key of its own takes the
            // bits for itself (they are its store's and its other copies').
            if self.borrowed {
                self.bits = std::sync::Arc::new(FilterBits::from_vec(self.bits.to_vec()));
                self.borrowed = false;
            }
            self.bits.insert(h);
            self.inserted += 1;
            self.generation += 1;
        }
        if self.rebuilding {
            self.pending.push(h);
        }
    }

    /// Whether the keys inserted have outgrown the filter (or there is none).
    #[inline]
    pub(super) fn full(&self) -> bool {
        self.inserted * FILTER_MIN_BITS_PER_KEY >= self.bits.len() * 64
    }

    /// A filter over `keys` at 12 bits per key or more (rebuilt below 8).
    pub(super) fn build(keys: usize, hashes: impl Iterator<Item = u64>) -> KeyFilter {
        let mut bits = vec![0u64; bloom_words(keys.max(1 << 12) * 12)];
        let mut inserted = 0;
        for h in hashes {
            bloom_insert(&mut bits, h);
            inserted += 1;
        }
        KeyFilter::new(bits, inserted)
    }
}
