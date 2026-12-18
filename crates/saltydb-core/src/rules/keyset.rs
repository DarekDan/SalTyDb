//! Sets of cell addresses kept sorted, without duplicates: as flat runs of
//! element ids, or, for large sets of five to sixteen positions whose ids fit
//! 128 bits between them, as one packed key per address (a third of the
//! memory at twelve positions). The order is the store's key order (the last
//! position most significant), so iterating a set reads the store's cells in
//! order, and unions are merges. A set can also hold dense boxes (every
//! combination of some elements per position), which are listed on the fly
//! instead of kept.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::Arc;

use crate::dimension::ElementId;
use crate::error::Result;

/// Most positions of an address kept packed (and read back in place).
const PACKED_ARITY: usize = 16;
/// Sets of at least this many addresses are kept packed where they can be.
const PACK_FROM: usize = 1 << 15;

#[derive(Debug, Clone)]
pub(crate) struct CarriedValues {
    /// Substituted `(pos, ElementId)` coordinates of the plain stored source
    /// cells these values came from (empty when directly from `Support::Stored`
    /// at the listed addresses; populated when mapped 1-to-1 by `Gen::Same`).
    pub(crate) subst: Box<[(usize, ElementId)]>,
    /// Values aligned 1-to-1 with `KeySet::len()`.
    pub(crate) values: Arc<[f64]>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct KeySet {
    arity: usize,
    keys: Keys,
    /// Boxes whose cells are all in the set (none of them is listed).
    boxes: Vec<Arc<DenseBox>>,
    /// Values carried alongside the listed addresses from a store scan.
    carried: Option<CarriedValues>,
}

/// The listed addresses of a set, in key order.
#[derive(Debug, Clone)]
enum Keys {
    Flat(Vec<ElementId>),
    Packed(Arc<Packing>, Vec<u128>),
}

impl Default for Keys {
    fn default() -> Self {
        Keys::Flat(Vec::new())
    }
}

impl PartialEq for KeySet {
    fn eq(&self, other: &KeySet) -> bool {
        self.arity == other.arity
            && self.boxes == other.boxes
            && self.len() == other.len()
            && self.iter().zip(other.iter()).all(|(a, b)| *a == *b)
    }
}

/// An address of a set: a slice of the set's ids, or the ids of a packed
/// key. Reads as a slice of element ids.
#[derive(Debug, Clone, Copy)]
pub(crate) enum KeyRef<'a> {
    Slice(&'a [ElementId]),
    Inline([ElementId; PACKED_ARITY], u8),
}

impl std::ops::Deref for KeyRef<'_> {
    type Target = [ElementId];

    #[inline]
    fn deref(&self) -> &[ElementId] {
        match self {
            KeyRef::Slice(s) => s,
            KeyRef::Inline(ids, n) => &ids[..*n as usize],
        }
    }
}

/// The addresses of a set in order (see [`KeySet::iter`]).
pub(crate) enum KeyIter<'a> {
    Flat(std::slice::ChunksExact<'a, ElementId>),
    Packed(&'a Packing, std::slice::Iter<'a, u128>),
}

impl<'a> Iterator for KeyIter<'a> {
    type Item = KeyRef<'a>;

    #[inline]
    fn next(&mut self) -> Option<KeyRef<'a>> {
        match self {
            KeyIter::Flat(chunks) => chunks.next().map(KeyRef::Slice),
            KeyIter::Packed(packing, keys) => keys.next().map(|k| packing.key(*k)),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            KeyIter::Flat(chunks) => chunks.size_hint(),
            KeyIter::Packed(_, keys) => keys.size_hint(),
        }
    }
}

impl ExactSizeIterator for KeyIter<'_> {}

/// Every combination of the given elements per position: the area of a rule
/// statement whose sparsity is unknown.
#[derive(Debug, PartialEq)]
pub(crate) struct DenseBox {
    /// Elements per position, sorted.
    sets: Vec<Vec<ElementId>>,
    /// The statement's line (for messages and statistics).
    pub line: usize,
}

impl DenseBox {
    pub(crate) fn cells(&self) -> u128 {
        self.sets.iter().fold(1u128, |a, s| a.saturating_mul(s.len() as u128))
    }

    pub(crate) fn contains(&self, k: &[ElementId]) -> bool {
        self.sets.iter().zip(k).all(|(s, e)| s.binary_search(e).is_ok())
    }

    /// The box's cells in the store's order, `block` at a time, without
    /// those of the boxes listed before it.
    pub(crate) fn for_each_block(
        &self,
        earlier: &[Arc<DenseBox>],
        block: usize,
        mut f: impl FnMut(&KeySet) -> Result<()>,
    ) -> Result<()> {
        let arity = self.sets.len();
        if arity == 0 || self.sets.iter().any(Vec::is_empty) {
            return Ok(());
        }
        // (A block is small: listed flat, its vector used again.)
        let mut flat: Vec<ElementId> = Vec::new();
        let mut give = |flat: &mut Vec<ElementId>| -> Result<()> {
            let cells = KeySet { arity, keys: Keys::Flat(std::mem::take(flat)), boxes: Vec::new(), carried: None };
            let r = f(&cells);
            if let Keys::Flat(mut back) = cells.keys {
                back.clear();
                *flat = back;
            }
            r
        };
        let mut idx = vec![0usize; arity];
        let mut key: Vec<ElementId> = self.sets.iter().map(|s| s[0]).collect();
        'cells: loop {
            if !earlier.iter().any(|b| b.contains(&key)) {
                flat.extend_from_slice(&key);
                if flat.len() >= block * arity {
                    give(&mut flat)?;
                }
            }
            // The first position turns fastest: the store's order.
            for d in 0..arity {
                idx[d] += 1;
                if idx[d] < self.sets[d].len() {
                    key[d] = self.sets[d][idx[d]];
                    continue 'cells;
                }
                idx[d] = 0;
                key[d] = self.sets[d][0];
            }
            break;
        }
        if !flat.is_empty() {
            give(&mut flat)?;
        }
        Ok(())
    }
}

/// The store's order: the last position most significant.
#[inline]
pub(crate) fn key_cmp(a: &[ElementId], b: &[ElementId]) -> Ordering {
    a.iter().rev().cmp(b.iter().rev())
}

impl KeySet {
    pub(crate) fn empty(arity: usize) -> KeySet {
        KeySet { arity, keys: Keys::default(), boxes: Vec::new(), carried: None }
    }

    pub(crate) fn carried(&self) -> Option<(&[(usize, ElementId)], &[f64])> {
        let c = self.carried.as_ref()?;
        (c.values.len() == self.len()).then_some((&c.subst, &c.values))
    }

    pub(crate) fn carried_arc(&self) -> Option<(&[(usize, ElementId)], &Arc<[f64]>)> {
        let c = self.carried.as_ref()?;
        (c.values.len() == self.len()).then_some((&c.subst, &c.values))
    }

    pub(crate) fn with_carried(mut self, subst: Box<[(usize, ElementId)]>, values: Arc<[f64]>) -> Self {
        if values.len() == self.len() && self.boxes.is_empty() {
            self.carried = Some(CarriedValues { subst, values });
        }
        self
    }

    pub(crate) fn clear_carried(&mut self) {
        self.carried = None;
    }

    pub(crate) fn set_carried_subst(&mut self, subst: Box<[(usize, ElementId)]>) {
        if let Some(c) = self.carried.as_mut() {
            if c.subst.is_empty() {
                c.subst = subst;
            }
        }
    }

    /// The union of sorted parts of packed keys and aligned values, merged and
    /// deduplicated in separate columnar `(Vec<u128>, Vec<f64>)` arrays without
    /// struct padding or split-copying.
    pub(crate) fn from_sorted_parts_with_values(packing: &Packing, mut parts: Vec<(Vec<u128>, Vec<f64>)>) -> KeySet {
        let arity = packing.arity();
        parts.retain(|(k, _)| !k.is_empty());
        let (mut packed, mut vals) = if parts.windows(2).all(|w| w[0].0.last() < w[1].0.first()) {
            let mut it = parts.into_iter();
            let (mut all_k, mut all_v) = it.next().unwrap_or_default();
            let more: usize = it.as_slice().iter().map(|(k, _)| k.len()).sum();
            all_k.reserve(more);
            all_v.reserve(more);
            for (pk, pv) in it {
                all_k.extend_from_slice(&pk);
                all_v.extend_from_slice(&pv);
            }
            (all_k, all_v)
        } else {
            while parts.len() > 1 {
                let mut pairs: Vec<((Vec<u128>, Vec<f64>), Option<(Vec<u128>, Vec<f64>)>)> =
                    Vec::with_capacity(parts.len().div_ceil(2));
                let mut it = parts.into_iter();
                while let Some(a) = it.next() {
                    pairs.push((a, it.next()));
                }
                parts = crate::par::scope(|s| {
                    let workers: Vec<_> = pairs
                        .into_iter()
                        .map(|(a, b)| {
                            crate::par::spawn(s, move || match b {
                                Some(b) => merge_sorted_columns(a, b),
                                None => a,
                            })
                        })
                        .collect();
                    workers.into_iter().map(|w| w.join().expect("merge thread")).collect()
                });
            }
            parts.pop().unwrap_or_default()
        };
        if !packed.windows(2).all(|w| w[0] < w[1]) {
            let mut w = 1;
            for r in 1..packed.len() {
                if packed[r] != packed[w - 1] {
                    packed[w] = packed[r];
                    vals[w] = vals[r];
                    w += 1;
                }
            }
            packed.truncate(w);
            vals.truncate(w);
        }
        let keys = if packs(arity) && packed.len() >= PACK_FROM {
            Keys::Packed(Arc::new(packing.clone()), packed)
        } else {
            Keys::Flat(packing.unpack_all(&packed))
        };
        let carried = (!vals.is_empty()).then(|| CarriedValues { subst: Box::new([]), values: Arc::from(vals) });
        KeySet { arity, keys, boxes: Vec::new(), carried }
    }

    /// The union of sorted parts of packed keys (see [`Packing::pack`]),
    /// merged and deduplicated: what parallel scans of one store produce.
    pub(crate) fn from_sorted_parts(packing: &Packing, mut parts: Vec<Vec<u128>>) -> KeySet {
        let arity = packing.arity();
        parts.retain(|p| !p.is_empty());
        // Parts in key order already (one run scanned in order): end to end.
        let packed = if parts.windows(2).all(|w| w[0].last() < w[1].first()) {
            let mut it = parts.into_iter();
            let mut all = it.next().unwrap_or_default();
            all.reserve(it.as_slice().iter().map(Vec::len).sum());
            for part in it {
                all.extend_from_slice(&part);
            }
            all.dedup();
            all
        } else {
            // Pairwise merges until one remains (each level halves the count).
            while parts.len() > 1 {
                // The pairs of a level merge side by side.
                let mut pairs: Vec<(Vec<u128>, Option<Vec<u128>>)> = Vec::with_capacity(parts.len().div_ceil(2));
                let mut it = parts.into_iter();
                while let Some(a) = it.next() {
                    pairs.push((a, it.next()));
                }
                parts = crate::par::scope(|s| {
                    let workers: Vec<_> = pairs
                        .into_iter()
                        .map(|(a, b)| {
                            crate::par::spawn(s, move || match b {
                                Some(b) => merge_sorted(a, b),
                                None => a,
                            })
                        })
                        .collect();
                    workers.into_iter().map(|w| w.join().expect("merge thread")).collect()
                });
            }
            let mut packed = parts.pop().unwrap_or_default();
            packed.dedup();
            packed
        };
        let keys = if packs(arity) && packed.len() >= PACK_FROM {
            Keys::Packed(Arc::new(packing.clone()), packed)
        } else {
            Keys::Flat(packing.unpack_all(&packed))
        };
        KeySet { arity, keys, boxes: Vec::new(), carried: None }
    }

    /// A set from addresses already strictly sorted and without duplicates
    /// in the store's key order.
    pub(crate) fn from_sorted_flat(arity: usize, flat: Vec<ElementId>) -> KeySet {
        if arity == 0 {
            return KeySet::empty(0);
        }
        debug_assert_eq!(flat.len() % arity, 0);
        debug_assert!({
            let n = flat.len() / arity;
            (1..n).all(|i| {
                key_cmp(&flat[(i - 1) * arity..i * arity], &flat[i * arity..(i + 1) * arity]) == Ordering::Less
            })
        });
        KeySet { arity, keys: settle(arity, Keys::Flat(flat)), boxes: Vec::new(), carried: None }
    }

    /// A set from addresses in any order (sorted and deduplicated here).
    pub(crate) fn from_flat(arity: usize, flat: Vec<ElementId>) -> KeySet {
        if arity == 0 {
            return KeySet::empty(0);
        }
        debug_assert_eq!(flat.len() % arity, 0);
        KeySet { arity, keys: sort_dedup(arity, flat), boxes: Vec::new(), carried: None }
    }

    /// A set from flat addresses and their aligned values (sorted and
    /// deduplicated together here).
    pub(crate) fn from_flat_with_values(arity: usize, flat: Vec<ElementId>, values: Vec<f64>) -> KeySet {
        if arity == 0 || flat.is_empty() {
            return KeySet::empty(arity);
        }
        debug_assert_eq!(flat.len(), values.len() * arity);
        let (keys, vals) = sort_dedup_values(arity, flat, values);
        let carried = (!vals.is_empty()).then(|| CarriedValues { subst: Box::new([]), values: Arc::from(vals) });
        KeySet { arity, keys, boxes: Vec::new(), carried }
    }

    /// Every combination of `sets` (elements per position, sorted), listed
    /// when the set is evaluated.
    pub(crate) fn dense(sets: Vec<Vec<ElementId>>, line: usize) -> KeySet {
        KeySet {
            arity: sets.len(),
            keys: Keys::default(),
            boxes: vec![Arc::new(DenseBox { sets, line })],
            carried: None,
        }
    }

    /// Bytes it takes: its listed addresses as allocated (capacity, not
    /// length: a budget counted lengths and held up to twice as much,
    /// memory audit 26) and the element lists of its dense boxes.
    pub(crate) fn bytes(&self) -> usize {
        let listed = match &self.keys {
            Keys::Flat(flat) => flat.capacity() * std::mem::size_of::<ElementId>(),
            Keys::Packed(_, keys) => keys.capacity() * std::mem::size_of::<u128>(),
        };
        let boxes: usize = self
            .boxes
            .iter()
            .map(|b| b.sets.iter().map(|s| s.capacity() * std::mem::size_of::<ElementId>()).sum::<usize>())
            .sum();
        let carried = self.carried.as_ref().map_or(0, |c| c.values.len() * std::mem::size_of::<f64>());
        listed + boxes + carried
    }

    /// The addresses listed one by one (not those of the dense boxes).
    pub(crate) fn len(&self) -> usize {
        match &self.keys {
            Keys::Flat(flat) => flat.len().checked_div(self.arity).unwrap_or(0),
            Keys::Packed(_, keys) => keys.len(),
        }
    }

    fn listed_none(&self) -> bool {
        match &self.keys {
            Keys::Flat(flat) => flat.is_empty(),
            Keys::Packed(_, keys) => keys.is_empty(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.listed_none() && self.boxes.is_empty()
    }

    /// The addresses listed one by one, flat.
    pub(crate) fn flat(&self) -> Cow<'_, [ElementId]> {
        match &self.keys {
            Keys::Flat(flat) => Cow::Borrowed(flat),
            Keys::Packed(packing, keys) => Cow::Owned(packing.unpack_all(keys)),
        }
    }

    /// The addresses listed one by one, flat, as their vector.
    pub(crate) fn into_flat(self) -> Vec<ElementId> {
        match self.keys {
            Keys::Flat(flat) => flat,
            Keys::Packed(packing, keys) => packing.unpack_all(&keys),
        }
    }

    /// The set's packed keys, each with only the given positions left in
    /// it (`None` for a set kept flat): two keys alike there are alike so
    /// reduced, without being unpacked.
    pub(crate) fn projected(&self, positions: impl Iterator<Item = usize>) -> Option<(&[u128], u128)> {
        match &self.keys {
            Keys::Flat(_) => None,
            Keys::Packed(packing, keys) => {
                let mask = positions.fold(0u128, |m, p| {
                    let (shift, bits) = packing.fields[p];
                    m | ((u128::MAX >> (128 - bits)) << shift)
                });
                Some((keys, mask))
            }
        }
    }

    /// Checks whether the set is kept packed and every key has the same
    /// element id at each of `positions` (without unpacking any key!).
    pub(crate) fn packed_constant_at(&self, positions: &[usize]) -> Option<bool> {
        let Keys::Packed(packing, keys) = &self.keys else { return None };
        let Some(&first) = keys.first() else { return Some(true) };
        let mask = positions.iter().fold(0u128, |m, &p| {
            let (shift, bits) = packing.fields[p];
            m | ((u128::MAX >> (128 - bits)) << shift)
        });
        let want = first & mask;
        Some(keys.iter().all(|&k| (k & mask) == want))
    }

    /// When `self` is kept packed and replacing `positions` with `replaced`
    /// grows one or more position bit-widths (while still fitting in 128 bits),
    /// repacks every key directly by bit-shifting fields in `u128` without
    /// unpacking to flat `Vec<ElementId>`!
    pub(crate) fn repack_replacing(&self, replaced: &[(usize, ElementId)]) -> Option<(Arc<Packing>, Vec<u128>)> {
        let Keys::Packed(old_p, keys) = &self.keys else { return None };
        let mut top = old_p.tops();
        for &(p, e) in replaced {
            top[p] = top[p].max(e);
        }
        let new_p = Arc::new(Packing::fitting(&top)?);
        let arity = self.arity;
        // Build per-position `(old_shift, old_mask, new_shift)` for kept positions,
        // and pre-placed `u128` mask for replaced positions.
        let mut kept_fields: Vec<(u32, u128, u32)> = Vec::with_capacity(arity);
        let mut placed = 0u128;
        for p in 0..arity {
            if let Some(&(_, e)) = replaced.iter().find(|&&(q, _)| q == p) {
                placed |= new_p.place(p, e);
            } else {
                let (oshift, obits) = old_p.fields[p];
                let omask = u128::MAX >> (128 - obits);
                let (nshift, _) = new_p.fields[p];
                kept_fields.push((oshift, omask, nshift));
            }
        }
        let same_shifts = kept_fields.iter().all(|&(os, _, ns)| os == ns);
        let out = if same_shifts {
            let keep_mask = kept_fields.iter().fold(0u128, |m, &(os, om, _)| m | (om << os));
            keys.iter().map(|&k| (k & keep_mask) | placed).collect()
        } else {
            keys.iter()
                .map(|&k| {
                    let mut v = placed;
                    for &(os, om, ns) in &kept_fields {
                        v |= ((k >> os) & om) << ns;
                    }
                    v
                })
                .collect()
        };
        Some((new_p, out))
    }
    pub(crate) fn packing_with(&self, replaced: impl Iterator<Item = (usize, ElementId)>) -> Option<Arc<Packing>> {
        match &self.keys {
            Keys::Flat(_) => None,
            Keys::Packed(packing, _) => {
                let mut top = vec![0 as ElementId; self.arity];
                for (p, e) in replaced {
                    top[p] = top[p].max(e);
                }
                packing.fits(&top).then(|| packing.clone())
            }
        }
    }

    /// A set from packed keys in any order (sorted and deduplicated here).
    pub(crate) fn from_packed(packing: Arc<Packing>, mut keys: Vec<u128>) -> KeySet {
        let arity = packing.arity();
        if !keys.windows(2).all(|w| w[0] < w[1]) {
            keys.sort_unstable();
            keys.dedup();
        }
        KeySet { arity, keys: settle(arity, Keys::Packed(packing, keys)), boxes: Vec::new(), carried: None }
    }

    /// A set from strictly sorted packed keys (without re-checking or sorting).
    pub(crate) fn from_sorted_packed(packing: Arc<Packing>, keys: Vec<u128>) -> KeySet {
        let arity = packing.arity();
        debug_assert!(keys.windows(2).all(|w| w[0] < w[1]));
        KeySet { arity, keys: settle(arity, Keys::Packed(packing, keys)), boxes: Vec::new(), carried: None }
    }

    /// The dense boxes (see `DenseBox::for_each_block`).
    pub(crate) fn boxes(&self) -> &[Arc<DenseBox>] {
        &self.boxes
    }

    /// All the set's cells: listed ones and those of its boxes.
    pub(crate) fn cells(&self) -> u128 {
        self.boxes.iter().fold(self.len() as u128, |a, b| a.saturating_add(b.cells()))
    }

    pub(crate) fn iter(&self) -> KeyIter<'_> {
        match &self.keys {
            Keys::Flat(flat) => KeyIter::Flat(flat.chunks_exact(self.arity.max(1))),
            Keys::Packed(packing, keys) => KeyIter::Packed(packing, keys.iter()),
        }
    }

    /// The address at an index (in order).
    #[inline]
    pub(crate) fn key(&self, i: usize) -> KeyRef<'_> {
        match &self.keys {
            Keys::Flat(flat) => KeyRef::Slice(&flat[i * self.arity..(i + 1) * self.arity]),
            Keys::Packed(packing, keys) => packing.key(keys[i]),
        }
    }

    /// A fast hash of all coordinates of key `i` except `skip_pos` and the
    /// measure (last) position, used to partition independent roll-forward
    /// chains across worker threads without splitting any series across
    /// threads.
    #[inline]
    pub(crate) fn series_hash(&self, i: usize, skip_pos: usize) -> u64 {
        let last = self.arity.saturating_sub(1);
        match &self.keys {
            Keys::Flat(flat) => {
                let k = &flat[i * self.arity..(i + 1) * self.arity];
                let mut h = 0x517c_c1b7_2722_0a95u64;
                for (p, &e) in k.iter().enumerate() {
                    if p != skip_pos && p != last {
                        h = h.wrapping_add(u64::from(e)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    }
                }
                h ^ (h >> 32)
            }
            Keys::Packed(packing, keys) => {
                let mut mask = !0u128;
                for p in [skip_pos, last] {
                    if p < packing.fields.len() {
                        let (shift, bits) = packing.fields[p];
                        mask &= !(((1u128 << bits) - 1) << shift);
                    }
                }
                let masked = keys[i] & mask;
                let mut h = (masked as u64) ^ ((masked >> 64) as u64).rotate_left(29);
                h = h.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                h ^ (h >> 32)
            }
        }
    }

    /// Keeps the listed addresses `f` accepts (the order is kept).
    pub(crate) fn retain(&mut self, mut f: impl FnMut(&[ElementId]) -> bool) {
        let a = self.arity;
        if a == 0 {
            return;
        }
        let old_len = self.len();
        let mut kept_vals = self
            .carried
            .as_ref()
            .filter(|c| c.values.len() == old_len)
            .map(|c| (c.subst.clone(), c.values.clone(), Vec::with_capacity(old_len)));
        match &mut self.keys {
            Keys::Flat(flat) => {
                let mut w = 0;
                for r in 0..flat.len() / a {
                    if f(&flat[r * a..(r + 1) * a]) {
                        if w != r {
                            flat.copy_within(r * a..(r + 1) * a, w * a);
                        }
                        if let Some((_, src, dst)) = kept_vals.as_mut() {
                            dst.push(src[r]);
                        }
                        w += 1;
                    }
                }
                flat.truncate(w * a);
            }
            Keys::Packed(packing, keys) => {
                let packing = packing.clone();
                let mut r = 0;
                keys.retain(|k| {
                    let ok = f(&packing.key(*k));
                    if ok {
                        if let Some((_, src, dst)) = kept_vals.as_mut() {
                            dst.push(src[r]);
                        }
                    }
                    r += 1;
                    ok
                });
            }
        }
        self.carried = kept_vals.and_then(|(subst, src, dst)| {
            if dst.is_empty() {
                None
            } else if dst.len() == src.len() {
                Some(CarriedValues { subst, values: src })
            } else {
                Some(CarriedValues { subst, values: Arc::from(dst) })
            }
        });
    }

    /// The set's cells whose element at each given position is among the
    /// given ones (the order is kept; boxes are narrowed).
    pub(crate) fn within(&self, tests: &[(usize, &rustc_hash::FxHashSet<ElementId>)]) -> KeySet {
        let a = self.arity;
        let old_len = self.len();
        let mut kept_vals = self
            .carried
            .as_ref()
            .filter(|c| self.boxes.is_empty() && c.values.len() == old_len)
            .map(|c| (c.subst.clone(), &c.values, Vec::with_capacity(old_len)));
        let keys = match &self.keys {
            Keys::Flat(flat) => {
                let mut out = Vec::with_capacity(flat.len());
                if a > 0 {
                    for (idx, k) in flat.chunks_exact(a).enumerate() {
                        if tests.iter().all(|(p, set)| set.contains(&k[*p])) {
                            out.extend_from_slice(k);
                            if let Some((_, src, dst)) = kept_vals.as_mut() {
                                dst.push(src[idx]);
                            }
                        }
                    }
                }
                Keys::Flat(trimmed(out))
            }
            Keys::Packed(packing, keys) => {
                let mut kept: Vec<u128> = Vec::with_capacity(keys.len());
                for (idx, &raw) in keys.iter().enumerate() {
                    let k = packing.key(raw);
                    if tests.iter().all(|(p, set)| set.contains(&k[*p])) {
                        kept.push(raw);
                        if let Some((_, src, dst)) = kept_vals.as_mut() {
                            dst.push(src[idx]);
                        }
                    }
                }
                Keys::Packed(packing.clone(), trimmed(kept))
            }
        };
        let boxes: Vec<Arc<DenseBox>> = self
            .boxes
            .iter()
            .filter_map(|b| {
                let mut sets = b.sets.clone();
                for (p, set) in tests {
                    sets[*p].retain(|e| set.contains(e));
                }
                (!sets.iter().any(Vec::is_empty)).then(|| Arc::new(DenseBox { sets, line: b.line }))
            })
            .collect();
        let carried = kept_vals.and_then(|(subst, src, dst)| {
            if !boxes.is_empty() || dst.is_empty() {
                None
            } else if dst.len() == src.len() {
                Some(CarriedValues { subst, values: (*src).clone() })
            } else {
                Some(CarriedValues { subst, values: Arc::from(dst) })
            }
        });
        KeySet { arity: a, keys: settle(a, keys), boxes, carried }
    }

    /// The listed addresses of this set that `other` does not list.
    pub(crate) fn difference(&self, other: &KeySet) -> KeySet {
        let a = self.arity;
        let keys = match common_packing(a, &self.keys, &other.keys) {
            Some(p) => {
                let (x, y) = (as_packed(a, &self.keys, &p), as_packed(a, &other.keys, &p));
                Keys::Packed(p, packed_difference(&x, &y))
            }
            None => Keys::Flat(flat_difference(a, &as_flat(&self.keys), &as_flat(&other.keys))),
        };
        KeySet { arity: a, keys: settle(a, keys), boxes: Vec::new(), carried: None }
    }

    /// Adds the listed addresses of a set that lists none of this one's
    /// (in place: see `union`).
    pub(crate) fn absorb(&mut self, disjoint: &KeySet) {
        if disjoint.is_empty() {
            return;
        }
        self.carried = None;
        let a = self.arity;
        let own = std::mem::take(&mut self.keys);
        self.keys = match common_packing(a, &own, &disjoint.keys) {
            Some(p) => {
                let mut x = into_packed(a, own, &p);
                merge_disjoint_packed(&mut x, &as_packed(a, &disjoint.keys, &p));
                Keys::Packed(p, x)
            }
            None => {
                let mut x = into_flat(own);
                merge_disjoint(a, &mut x, &as_flat(&disjoint.keys));
                Keys::Flat(x)
            }
        };
    }

    /// The addresses both sets list (`None` when either holds dense boxes).
    pub(crate) fn intersection(&self, other: &KeySet) -> Option<KeySet> {
        if !self.boxes.is_empty() || !other.boxes.is_empty() {
            return None;
        }
        let a = self.arity;
        let src_carried = match (&self.carried, &other.carried) {
            (Some(c), _) if c.values.len() == self.len() => Some((true, c)),
            (_, Some(c)) if c.values.len() == other.len() => Some((false, c)),
            _ => None,
        };
        let mut out_vals = src_carried.map(|_| Vec::new());
        let keys = match common_packing(a, &self.keys, &other.keys) {
            Some(p) => {
                let (x, y) = (as_packed(a, &self.keys, &p), as_packed(a, &other.keys, &p));
                let mut out = Vec::new();
                let (mut i, mut j) = (0, 0);
                while i < x.len() && j < y.len() {
                    match x[i].cmp(&y[j]) {
                        Ordering::Less => i += 1,
                        Ordering::Greater => j += 1,
                        Ordering::Equal => {
                            out.push(x[i]);
                            if let (Some((from_self, c)), Some(dst)) = (src_carried, out_vals.as_mut()) {
                                dst.push(c.values[if from_self { i } else { j }]);
                            }
                            i += 1;
                            j += 1;
                        }
                    }
                }
                Keys::Packed(p, out)
            }
            None => {
                let (x, y) = (as_flat(&self.keys), as_flat(&other.keys));
                let mut out = Vec::new();
                let (mut i, mut j) = (0, 0);
                while i < x.len() && j < y.len() {
                    match key_cmp(&x[i..i + a], &y[j..j + a]) {
                        Ordering::Less => i += a,
                        Ordering::Greater => j += a,
                        Ordering::Equal => {
                            out.extend_from_slice(&x[i..i + a]);
                            if let (Some((from_self, c)), Some(dst)) = (src_carried, out_vals.as_mut()) {
                                dst.push(c.values[if from_self { i / a } else { j / a }]);
                            }
                            i += a;
                            j += a;
                        }
                    }
                }
                Keys::Flat(out)
            }
        };
        let carried = match (src_carried, out_vals) {
            (Some((_, c)), Some(vals)) if !vals.is_empty() => {
                let values = if vals.len() == c.values.len() { c.values.clone() } else { Arc::from(vals) };
                Some(CarriedValues { subst: c.subst.clone(), values })
            }
            _ => None,
        };
        Some(KeySet { arity: a, keys: settle(a, keys), boxes: Vec::new(), carried })
    }

    /// The addresses of all the sets: the smallest are merged first, so a
    /// large set is copied once.
    pub(crate) fn union_all(arity: usize, mut parts: Vec<KeySet>) -> KeySet {
        parts.retain(|p| !p.is_empty());
        loop {
            match parts.len() {
                0 => return KeySet::empty(arity),
                1 => return parts.pop().expect("one part"),
                _ => {
                    parts.sort_unstable_by_key(|p| std::cmp::Reverse(p.len()));
                    let (x, y) = (parts.pop().expect("two parts"), parts.pop().expect("two parts"));
                    parts.push(x.union(y));
                }
            }
        }
    }

    /// Both sets' addresses (a merge).
    pub(crate) fn union(self, other: KeySet) -> KeySet {
        if self.is_empty() {
            return KeySet { arity: self.arity.max(other.arity), ..other };
        }
        if other.is_empty() {
            return self;
        }
        let a = self.arity;
        let mut boxes = self.boxes;
        for b in other.boxes {
            if !boxes.iter().any(|x| Arc::ptr_eq(x, &b) || **x == *b) {
                boxes.push(b);
            }
        }
        // A small set into a large one, or into a very large one whatever
        // its own size: what the large one does not list is put into its
        // own vector, from the back. (Merged into a new one, a set of
        // millions of cells was held twice for every few stored cells added
        // to it.)
        let in_place = |x: usize, y: usize| x.min(y).saturating_mul(4) <= x.max(y) || x.max(y) >= IN_PLACE;
        let (x, y) = (self.keys, other.keys);
        let (cx, cy) = (self.carried, other.carried);
        let (nx, ny) = (count(a, &x), count(a, &y));
        if boxes.is_empty() && nx > 0 && ny > 0 {
            if let (Some(cx), Some(cy)) = (&cx, &cy) {
                if cx.subst == cy.subst && cx.values.len() == nx && cy.values.len() == ny {
                    if let Some(p) = common_packing(a, &x, &y) {
                        let (px, py) = (as_packed(a, &x, &p), as_packed(a, &y, &p));
                        if px[..].eq(&py[..]) {
                            let keys = into_packed(a, x, &p);
                            return KeySet {
                                arity: a,
                                keys: settle(a, Keys::Packed(p, keys)),
                                boxes,
                                carried: Some(cx.clone()),
                            };
                        }
                    } else {
                        let (fx, fy) = (as_flat(&x), as_flat(&y));
                        if fx[..].eq(&fy[..]) {
                            let keys = into_flat(x);
                            return KeySet {
                                arity: a,
                                keys: settle(a, Keys::Flat(keys)),
                                boxes,
                                carried: Some(cx.clone()),
                            };
                        }
                    }
                }
            }
        }
        let keys = if nx == 0 {
            y
        } else if ny == 0 {
            x
        } else {
            match common_packing(a, &x, &y) {
                Some(p) => {
                    let (x, y) = (into_packed(a, x, &p), into_packed(a, y, &p));
                    let merged = if in_place(nx, ny) {
                        let (mut large, small) = if x.len() >= y.len() { (x, y) } else { (y, x) };
                        let only = packed_difference(&small, &large);
                        drop(small);
                        merge_disjoint_packed(&mut large, &only);
                        large
                    } else {
                        let mut out = merge_sorted(x, y);
                        out.dedup();
                        out
                    };
                    Keys::Packed(p, merged)
                }
                None => {
                    let (x, y) = (into_flat(x), into_flat(y));
                    Keys::Flat(if in_place(nx, ny) {
                        let (mut large, small) = if x.len() >= y.len() { (x, y) } else { (y, x) };
                        let only = flat_difference(a, &small, &large);
                        merge_disjoint(a, &mut large, &only);
                        large
                    } else {
                        let mut out = Vec::with_capacity(x.len() + y.len());
                        let (mut i, mut j) = (0, 0);
                        while i < x.len() && j < y.len() {
                            let (p, q) = (&x[i..i + a], &y[j..j + a]);
                            match key_cmp(p, q) {
                                Ordering::Less => {
                                    out.extend_from_slice(p);
                                    i += a;
                                }
                                Ordering::Greater => {
                                    out.extend_from_slice(q);
                                    j += a;
                                }
                                Ordering::Equal => {
                                    out.extend_from_slice(p);
                                    i += a;
                                    j += a;
                                }
                            }
                        }
                        out.extend_from_slice(&x[i..]);
                        out.extend_from_slice(&y[j..]);
                        out
                    })
                }
            }
        };
        let mut out = KeySet { arity: a, keys: settle(a, keys), boxes, carried: None };
        // A box's cells are not listed as well.
        if !out.boxes.is_empty() {
            let boxes = out.boxes.clone();
            out.retain(|k| !boxes.iter().any(|b| b.contains(k)));
        }
        out
    }
}

/// Whether addresses of this many positions are kept packed at all (four
/// or fewer are 16 bytes flat, as a packed key is).
fn packs(arity: usize) -> bool {
    (5..=PACKED_ARITY).contains(&arity)
}

fn count(arity: usize, keys: &Keys) -> usize {
    match keys {
        Keys::Flat(flat) => flat.len().checked_div(arity).unwrap_or(0),
        Keys::Packed(_, keys) => keys.len(),
    }
}

/// The largest id at each position of flat addresses.
fn tops(arity: usize, flat: &[ElementId]) -> Vec<ElementId> {
    let mut top = vec![0 as ElementId; arity];
    for k in flat.chunks_exact(arity.max(1)) {
        for (t, &e) in top.iter_mut().zip(k) {
            *t = (*t).max(e);
        }
    }
    top
}

/// Large flat addresses packed where they can be, few packed ones flat.
fn settle(arity: usize, keys: Keys) -> Keys {
    match keys {
        Keys::Flat(flat) if packs(arity) && flat.len() / arity >= PACK_FROM => {
            match Packing::fitting(&tops(arity, &flat)) {
                Some(p) => {
                    let packed = flat.chunks_exact(arity).map(|k| p.pack(k).0).collect();
                    Keys::Packed(Arc::new(p), packed)
                }
                None => Keys::Flat(flat),
            }
        }
        Keys::Packed(p, keys) if keys.len() < PACK_FROM / 2 => Keys::Flat(p.unpack_all(&keys)),
        keys => keys,
    }
}

/// The packing two sets' addresses are compared in (`None`: flat). One
/// set's own where the other's ids fit it; otherwise one that fits both.
/// Two flat sets are packed when they are large between them.
fn common_packing(arity: usize, x: &Keys, y: &Keys) -> Option<Arc<Packing>> {
    if !packs(arity) {
        return None;
    }
    let fitting = |a: Vec<ElementId>, b: Vec<ElementId>| {
        let top: Vec<ElementId> = a.iter().zip(&b).map(|(a, b)| *a.max(b)).collect();
        Packing::fitting(&top).map(Arc::new)
    };
    match (x, y) {
        (Keys::Packed(p, a), Keys::Packed(q, b)) => {
            if Arc::ptr_eq(p, q) || **p == **q {
                return Some(p.clone());
            }
            // The larger set's packing where the smaller one's ids fit it:
            // only the smaller one is packed again. (Each set packs by its
            // own largest ids, and two of 6M and 2M cells were both packed
            // again for every merge.)
            let ((large, _), (small, few)) = if a.len() >= b.len() { ((p, a), (q, b)) } else { ((q, b), (p, a)) };
            let mut top = vec![0 as ElementId; arity];
            for k in few {
                for (t, e) in top.iter_mut().zip(small.key(*k).iter()) {
                    *t = (*t).max(*e);
                }
            }
            if large.fits(&top) {
                Some(large.clone())
            } else {
                fitting(large.tops(), top)
            }
        }
        (Keys::Packed(p, _), Keys::Flat(flat)) | (Keys::Flat(flat), Keys::Packed(p, _)) => {
            let top = tops(arity, flat);
            if p.fits(&top) {
                Some(p.clone())
            } else {
                fitting(p.tops(), top)
            }
        }
        (Keys::Flat(a), Keys::Flat(b)) => {
            if (a.len() + b.len()) / arity < PACK_FROM {
                return None;
            }
            fitting(tops(arity, a), tops(arity, b))
        }
    }
}

/// A set's addresses packed one way (its own vector when it is packed so).
fn as_packed<'a>(arity: usize, keys: &'a Keys, p: &Arc<Packing>) -> Cow<'a, [u128]> {
    match keys {
        Keys::Packed(q, keys) if Arc::ptr_eq(p, q) || **p == **q => Cow::Borrowed(keys),
        Keys::Packed(q, keys) => Cow::Owned(keys.iter().map(|k| p.pack(&q.key(*k)).0).collect()),
        Keys::Flat(flat) => Cow::Owned(flat.chunks_exact(arity).map(|k| p.pack(k).0).collect()),
    }
}

fn into_packed(arity: usize, keys: Keys, p: &Arc<Packing>) -> Vec<u128> {
    match keys {
        Keys::Packed(q, keys) if Arc::ptr_eq(p, &q) || **p == *q => keys,
        other => as_packed(arity, &other, p).into_owned(),
    }
}

fn as_flat(keys: &Keys) -> Cow<'_, [ElementId]> {
    match keys {
        Keys::Flat(flat) => Cow::Borrowed(flat),
        Keys::Packed(p, keys) => Cow::Owned(p.unpack_all(keys)),
    }
}

fn into_flat(keys: Keys) -> Vec<ElementId> {
    match keys {
        Keys::Flat(flat) => flat,
        Keys::Packed(p, keys) => p.unpack_all(&keys),
    }
}

/// How the keys of a cube are packed into `u128` so that the order of the
/// packed keys is key order: each position in its own bits, a later position
/// above the earlier ones. Up to four positions take 32 bits each; more
/// take the bits the cube's store gives them (which add up to 128 at most).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Packing {
    /// (shift, bits) per position.
    fields: Vec<(u32, u32)>,
}

impl Packing {
    /// For keys of `arity` positions whose ids take `bits` each in the
    /// store (`None` for a store that does not pack its keys). `None` when
    /// they cannot be packed.
    pub(crate) fn new(arity: usize, bits: Option<&[u8]>) -> Option<Packing> {
        if arity <= 4 {
            return Some(Packing { fields: (0..arity as u32).map(|p| (32 * p, 32)).collect() });
        }
        let bits = bits.filter(|b| b.len() == arity)?;
        Packing::within(bits, 128)
    }

    /// For keys whose ids take `bits` each, in at most `total` bits.
    pub(crate) fn within(bits: &[u8], total: u32) -> Option<Packing> {
        let mut fields = Vec::with_capacity(bits.len());
        let mut shift = 0u32;
        for &b in bits {
            let b = u32::from(b).clamp(1, 32);
            fields.push((shift, b));
            shift += b;
        }
        (shift <= total).then_some(Packing { fields })
    }

    pub(crate) fn arity(&self) -> usize {
        self.fields.len()
    }

    /// The packed key, and whether an id did not fit its bits (the key is
    /// then of no use).
    #[inline]
    pub(crate) fn pack(&self, k: &[ElementId]) -> (u128, bool) {
        let (mut out, mut over) = (0u128, 0u64);
        for (&e, &(shift, bits)) in k.iter().zip(&self.fields) {
            out |= u128::from(e) << shift;
            over |= u64::from(e) >> bits;
        }
        (out, over != 0)
    }

    /// An element at a position, in its place in a packed key (it fits:
    /// see `pack`).
    #[inline]
    pub(crate) fn place(&self, p: usize, e: ElementId) -> u128 {
        u128::from(e) << self.fields[p].0
    }

    /// Packing for keys of `arity` positions whose ids are at most `top`
    /// per position (`None` when they do not fit 128 bits).
    pub(crate) fn fitting(top: &[ElementId]) -> Option<Packing> {
        let bits: Vec<u8> = top.iter().map(|t| (ElementId::BITS - t.leading_zeros()).max(1) as u8).collect();
        if top.len() <= 4 {
            return Packing::new(top.len(), None);
        }
        Packing::new(top.len(), Some(&bits))
    }

    /// The largest id each position holds.
    fn tops(&self) -> Vec<ElementId> {
        self.fields.iter().map(|&(_, bits)| ((1u64 << bits) - 1) as ElementId).collect()
    }

    /// Whether ids up to `top` per position fit.
    fn fits(&self, top: &[ElementId]) -> bool {
        top.len() == self.fields.len() && top.iter().zip(&self.fields).all(|(t, &(_, bits))| u64::from(*t) >> bits == 0)
    }

    #[inline]
    pub(crate) fn unpack(&self, k: u128, out: &mut Vec<ElementId>) {
        for &(shift, bits) in &self.fields {
            out.push(((k >> shift) as u64 & ((1u64 << bits) - 1)) as ElementId);
        }
    }

    fn unpack_all(&self, keys: &[u128]) -> Vec<ElementId> {
        let mut flat = Vec::with_capacity(keys.len() * self.fields.len());
        for &k in keys {
            self.unpack(k, &mut flat);
        }
        flat
    }

    /// A packed key's address (of at most `PACKED_ARITY` positions). Each
    /// id is taken from the half of the key it lies in (a shift of the whole
    /// 128 bits per position was a third of walking a set of 6M keys); one
    /// that lies across the halves from the whole key.
    #[inline]
    fn key<'a>(&self, k: u128) -> KeyRef<'a> {
        let (low, high) = (k as u64, (k >> 64) as u64);
        let mut ids = [0 as ElementId; PACKED_ARITY];
        for (slot, &(shift, bits)) in ids.iter_mut().zip(&self.fields) {
            let mask = (1u64 << bits) - 1;
            *slot = if shift + bits <= 64 {
                (low >> shift) & mask
            } else if shift >= 64 {
                (high >> (shift - 64)) & mask
            } else {
                (k >> shift) as u64 & mask
            } as ElementId;
        }
        KeyRef::Inline(ids, self.fields.len() as u8)
    }
}

/// Sets of this many addresses or more take another set into their own
/// vector (see `KeySet::union`).
const IN_PLACE: usize = 1 << 18;

/// A vector made with room for the most it could hold, without the room it
/// did not need when that is more than a quarter (grown as it filled, a set
/// of millions of keys was copied at every doubling and held one and a half
/// times over meanwhile).
fn trimmed<T>(mut v: Vec<T>) -> Vec<T> {
    if v.len() < v.capacity() / 4 * 3 {
        v.shrink_to_fit();
    }
    v
}

/// The addresses of `x` that `y` does not hold (both in key order).
fn flat_difference(a: usize, x: &[ElementId], y: &[ElementId]) -> Vec<ElementId> {
    let mut out = Vec::with_capacity(x.len());
    let (mut i, mut j) = (0, 0);
    while i < x.len() {
        let p = &x[i..i + a];
        while j < y.len() && key_cmp(&y[j..j + a], p) == Ordering::Less {
            j += a;
        }
        if j >= y.len() || key_cmp(&y[j..j + a], p) != Ordering::Equal {
            out.extend_from_slice(p);
        }
        i += a;
    }
    trimmed(out)
}

fn packed_difference(x: &[u128], y: &[u128]) -> Vec<u128> {
    let mut out = Vec::with_capacity(x.len());
    let mut j = 0;
    for &k in x {
        while j < y.len() && y[j] < k {
            j += 1;
        }
        if j >= y.len() || y[j] != k {
            out.push(k);
        }
    }
    trimmed(out)
}

/// Merges addresses into a vector that holds none of them (both in key
/// order), from the back, in the vector's own space.
fn merge_disjoint(a: usize, x: &mut Vec<ElementId>, y: &[ElementId]) {
    if a == 0 || y.is_empty() {
        return;
    }
    let (mut i, mut j) = (x.len(), y.len());
    x.resize(i + j, 0);
    let mut w = x.len();
    while j > 0 {
        if i > 0 && key_cmp(&x[i - a..i], &y[j - a..j]) == Ordering::Greater {
            x.copy_within(i - a..i, w - a);
            i -= a;
        } else {
            x[w - a..w].copy_from_slice(&y[j - a..j]);
            j -= a;
        }
        w -= a;
    }
}

fn merge_disjoint_packed(x: &mut Vec<u128>, y: &[u128]) {
    if y.is_empty() {
        return;
    }
    let (mut i, mut j) = (x.len(), y.len());
    x.resize(i + j, 0);
    let mut w = x.len();
    while j > 0 {
        if i > 0 && x[i - 1] > y[j - 1] {
            x[w - 1] = x[i - 1];
            i -= 1;
        } else {
            x[w - 1] = y[j - 1];
            j -= 1;
        }
        w -= 1;
    }
}

fn merge_sorted(a: Vec<u128>, b: Vec<u128>) -> Vec<u128> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i] <= b[j] {
            out.push(a[i]);
            i += 1;
        } else {
            out.push(b[j]);
            j += 1;
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

fn merge_sorted_columns((ak, av): (Vec<u128>, Vec<f64>), (bk, bv): (Vec<u128>, Vec<f64>)) -> (Vec<u128>, Vec<f64>) {
    let total = ak.len() + bk.len();
    let mut ok = Vec::with_capacity(total);
    let mut ov = Vec::with_capacity(total);
    let (mut i, mut j) = (0, 0);
    while i < ak.len() && j < bk.len() {
        if ak[i] <= bk[j] {
            ok.push(ak[i]);
            ov.push(av[i]);
            i += 1;
        } else {
            ok.push(bk[j]);
            ov.push(bv[j]);
            j += 1;
        }
    }
    ok.extend_from_slice(&ak[i..]);
    ov.extend_from_slice(&av[i..]);
    ok.extend_from_slice(&bk[j..]);
    ov.extend_from_slice(&bv[j..]);
    (ok, ov)
}

fn sort_dedup_values(arity: usize, mut flat: Vec<ElementId>, mut vals: Vec<f64>) -> (Keys, Vec<f64>) {
    let n = flat.len() / arity;
    let strictly_sorted =
        (1..n).all(|i| key_cmp(&flat[(i - 1) * arity..i * arity], &flat[i * arity..(i + 1) * arity]) == Ordering::Less);
    if strictly_sorted {
        return (settle(arity, Keys::Flat(flat)), vals);
    }
    if arity <= 4 {
        let mut pairs: Vec<(u128, f64)> = flat
            .chunks_exact(arity)
            .zip(vals.iter().copied())
            .map(|(k, v)| (k.iter().enumerate().fold(0u128, |acc, (p, &e)| acc | (u128::from(e) << (32 * p))), v))
            .collect();
        pairs.sort_unstable_by_key(|p| p.0);
        pairs.dedup_by_key(|p| p.0);
        flat.clear();
        vals.clear();
        for (k, v) in pairs {
            for p in 0..arity {
                flat.push((k >> (32 * p)) as ElementId);
            }
            vals.push(v);
        }
        if flat.capacity() > flat.len() + flat.len() / 4 {
            flat.shrink_to_fit();
            vals.shrink_to_fit();
        }
        return (Keys::Flat(flat), vals);
    }
    if let Some(p) = Packing::fitting(&tops(arity, &flat)) {
        let mut pairs: Vec<(u128, f64)> =
            flat.chunks_exact(arity).zip(vals.iter().copied()).map(|(k, v)| (p.pack(k).0, v)).collect();
        drop(flat);
        pairs.sort_unstable_by_key(|x| x.0);
        pairs.dedup_by_key(|x| x.0);
        vals.clear();
        let keys = if packs(arity) && pairs.len() >= PACK_FROM {
            let mut packed = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                packed.push(k);
                vals.push(v);
            }
            Keys::Packed(Arc::new(p), packed)
        } else {
            let mut unpacked = Vec::with_capacity(pairs.len() * arity);
            for (k, v) in pairs {
                p.unpack(k, &mut unpacked);
                vals.push(v);
            }
            Keys::Flat(unpacked)
        };
        if vals.capacity() > vals.len() + vals.len() / 4 {
            vals.shrink_to_fit();
        }
        return (keys, vals);
    }
    let mut idx: Vec<u32> = (0..n as u32).collect();
    idx.sort_unstable_by(|&a, &b| {
        let (a, b) = (a as usize, b as usize);
        key_cmp(&flat[a * arity..(a + 1) * arity], &flat[b * arity..(b + 1) * arity])
    });
    let mut out: Vec<ElementId> = Vec::with_capacity(flat.len());
    let mut out_vals: Vec<f64> = Vec::with_capacity(vals.len());
    for i in idx {
        let k = &flat[i as usize * arity..(i as usize + 1) * arity];
        if out.len() >= arity && &out[out.len() - arity..] == k {
            continue;
        }
        out.extend_from_slice(k);
        out_vals.push(vals[i as usize]);
    }
    (Keys::Flat(out), out_vals)
}

/// Flat addresses in the store's order, each once: flat, or packed when
/// there are many (see `settle`).
fn sort_dedup(arity: usize, mut flat: Vec<ElementId>) -> Keys {
    let n = flat.len() / arity;
    let strictly_sorted =
        (1..n).all(|i| key_cmp(&flat[(i - 1) * arity..i * arity], &flat[i * arity..(i + 1) * arity]) == Ordering::Less);
    if strictly_sorted {
        return settle(arity, Keys::Flat(flat));
    }
    if arity <= 4 {
        // Packed: position p in bits 32p.., so u128 order is the store's order.
        let mut packed: Vec<u128> = flat
            .chunks_exact(arity)
            .map(|k| k.iter().enumerate().fold(0u128, |acc, (p, &e)| acc | (u128::from(e) << (32 * p))))
            .collect();
        packed.sort_unstable();
        packed.dedup();
        flat.clear();
        for k in packed {
            for p in 0..arity {
                flat.push((k >> (32 * p)) as ElementId);
            }
        }
        // (Duplicates gone: the room they took given back when it is much.)
        if flat.capacity() > flat.len() + flat.len() / 4 {
            flat.shrink_to_fit();
        }
        return Keys::Flat(flat);
    }
    // More positions: packed too where the ids listed fit 128 bits between
    // them (each position in the bits of its largest id, a later position
    // above the earlier ones, so the packed order is the keys'). Sorting
    // the addresses through an index and writing them out in order made a
    // second copy of them and compared twelve numbers a time: the 6M cells
    // of a running balance (296 MB) took 0.35 s and as much memory again.
    if let Some(p) = Packing::fitting(&tops(arity, &flat)) {
        let mut packed: Vec<u128> = flat.chunks_exact(arity).map(|k| p.pack(k).0).collect();
        drop(flat);
        packed.sort_unstable();
        packed.dedup();
        return if packs(arity) && packed.len() >= PACK_FROM {
            Keys::Packed(Arc::new(p), packed)
        } else {
            Keys::Flat(p.unpack_all(&packed))
        };
    }
    let mut idx: Vec<u32> = (0..n as u32).collect();
    idx.sort_unstable_by(|&a, &b| {
        let (a, b) = (a as usize, b as usize);
        key_cmp(&flat[a * arity..(a + 1) * arity], &flat[b * arity..(b + 1) * arity])
    });
    let mut out: Vec<ElementId> = Vec::with_capacity(flat.len());
    for i in idx {
        let k = &flat[i as usize * arity..(i as usize + 1) * arity];
        if out.len() >= arity && &out[out.len() - arity..] == k {
            continue;
        }
        out.extend_from_slice(k);
    }
    Keys::Flat(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Packed keys keep the order of the keys (the last position counts
    /// most) and unpack to what was packed, for four positions and for more;
    /// an id too large for its bits is reported.
    #[test]
    fn packing_keeps_order_and_ids() {
        for bits in [vec![32u8, 32, 32], vec![11, 11, 3, 3, 3, 2], vec![20, 1, 17, 9, 30, 4, 12]] {
            let packing = Packing::new(bits.len(), Some(&bits)).unwrap();
            let mut seed = 3u64;
            let mut rnd = |m: u64| {
                seed = crate::xorshift(seed);
                seed % m
            };
            let wide = bits.len() > 4;
            let keys: Vec<Vec<ElementId>> = (0..500)
                .map(|_| bits.iter().map(|&b| rnd(if wide { 1 << b.min(31) } else { 1 << 31 }) as ElementId).collect())
                .collect();
            for a in &keys {
                let (pa, over) = packing.pack(a);
                assert!(!over);
                let mut back = Vec::new();
                packing.unpack(pa, &mut back);
                assert_eq!(&back, a);
                assert_eq!(&*packing.key(pa), &a[..]);
                for b in &keys {
                    assert_eq!(pa.cmp(&packing.pack(b).0), key_cmp(a, b), "{a:?} {b:?}");
                }
            }
            if wide {
                let mut big = keys[0].clone();
                big[2] = 1 << bits[2];
                assert!(packing.pack(&big).1);
            }
        }
        // More bits than a packed key has, or a store that does not pack.
        assert!(Packing::new(5, Some(&[32, 32, 32, 32, 1])).is_none());
        assert!(Packing::new(5, None).is_none());
        assert!(Packing::new(4, None).is_some());
    }

    #[test]
    fn small_sets_merge_into_large_ones_in_place() {
        // Six positions (not packed as four are), ids by a fixed scramble.
        let key = |n: u32| [n % 7, n % 5, n / 3 % 11, n % 3, n / 7, n % 2];
        let flat = |ns: &[u32]| ns.iter().flat_map(|&n| key(n)).collect::<Vec<_>>();
        let large: Vec<u32> = (0..400).filter(|n| n % 3 != 0).collect();
        let small: Vec<u32> = (0..400).filter(|n| n % 31 == 0 || n % 97 == 1).collect();
        let (x, y) = (KeySet::from_flat(6, flat(&large)), KeySet::from_flat(6, flat(&small)));
        let all: Vec<u32> = (0..400).filter(|n| n % 3 != 0 || n % 31 == 0 || n % 97 == 1).collect();
        let want = KeySet::from_flat(6, flat(&all));
        for merged in [x.clone().union(y.clone()), y.clone().union(x.clone())] {
            assert_eq!(merged.flat(), want.flat());
        }
        let mut grown = x.clone();
        grown.absorb(&y.difference(&x));
        assert_eq!(grown.flat(), want.flat());
        // In key order, each address once.
        assert!(want.iter().zip(want.iter().skip(1)).all(|(p, q)| key_cmp(&p, &q) == Ordering::Less));
    }

    #[test]
    fn sets_sort_merge_and_filter() {
        for arity in [2usize, 3, 6] {
            let keys: Vec<Vec<ElementId>> =
                (0..200u32).map(|i| (0..arity as u32).map(|p| (i * 7 + p * 13) % 11).collect()).collect();
            let flat: Vec<ElementId> = keys.iter().flatten().copied().collect();
            let s = KeySet::from_flat(arity, flat);
            let mut expected: Vec<Vec<ElementId>> = keys.clone();
            expected.sort_by(|a, b| key_cmp(a, b));
            expected.dedup();
            assert_eq!(s.iter().map(|k| k.to_vec()).collect::<Vec<_>>(), expected);
            let half = KeySet::from_flat(arity, expected.iter().step_by(2).flatten().copied().collect());
            let other = KeySet::from_flat(arity, expected.iter().skip(1).step_by(2).flatten().copied().collect());
            assert_eq!(half.clone().union(other), s);
            let mut f = s.clone();
            f.retain(|k| k[0] % 2 == 0);
            assert!(f.iter().all(|k| k[0] % 2 == 0));
            assert_eq!(f.len(), expected.iter().filter(|k| k[0] % 2 == 0).count());
        }
    }

    /// Large sets are kept packed and small ones flat; every operation gives
    /// the addresses a plain sorted list of them gives, whichever way each
    /// side is kept and whether or not their ids take the same bits.
    #[test]
    fn packed_sets_are_the_sets_their_addresses_make() {
        use std::collections::BTreeSet;
        type Model = BTreeSet<Vec<ElementId>>;
        // Keys in the store's order: compared from the last position.
        let ordered = |m: &Model| -> Vec<Vec<ElementId>> {
            let mut v: Vec<Vec<ElementId>> = m.iter().cloned().collect();
            v.sort_by(|a, b| key_cmp(a, b));
            v
        };
        let listed = |s: &KeySet| -> Vec<Vec<ElementId>> { s.iter().map(|k| k.to_vec()).collect() };
        for arity in [7usize, 12] {
            // `wide`: ids that take more bits at two positions.
            let make = |n: u32, step: u32, wide: bool| -> Model {
                (0..n)
                    .map(|i| {
                        let x = i.wrapping_mul(step).wrapping_mul(2_654_435_761);
                        (0..arity as u32)
                            .map(|p| {
                                let range = if wide && p % 5 == 1 { 3_000 } else { 3 + 5 * p };
                                (x >> (2 * p)) % range
                            })
                            .collect()
                    })
                    .collect()
            };
            let set = |m: &Model| KeySet::from_flat(arity, m.iter().flatten().copied().collect());
            let big = make(90_000, 1, false);
            let other = make(70_000, 3, true);
            let few = make(300, 7, true);
            let (sb, so, sf) = (set(&big), set(&other), set(&few));
            assert!(matches!(sb.keys, Keys::Packed(..)) && matches!(so.keys, Keys::Packed(..)), "arity {arity}");
            assert!(matches!(sf.keys, Keys::Flat(..)));
            assert!(sb.bytes() < sb.len() * arity * 4);
            assert_eq!(listed(&sb), ordered(&big));
            assert_eq!(sb.key(sb.len() / 2).to_vec(), ordered(&big)[sb.len() / 2]);
            assert_eq!(sb.flat().len(), big.len() * arity);
            for (x, mx) in [(&sb, &big), (&so, &other), (&sf, &few)] {
                for (y, my) in [(&sb, &big), (&so, &other), (&sf, &few)] {
                    let union: Model = mx.union(my).cloned().collect();
                    let difference: Model = mx.difference(my).cloned().collect();
                    let both: Model = mx.intersection(my).cloned().collect();
                    assert_eq!(listed(&x.clone().union(y.clone())), ordered(&union));
                    assert_eq!(listed(&x.difference(y)), ordered(&difference));
                    assert_eq!(listed(&x.intersection(y).unwrap()), ordered(&both));
                    let mut grown = x.clone();
                    grown.absorb(&y.difference(x));
                    assert_eq!(listed(&grown), ordered(&union));
                    assert_eq!(x.clone().union(y.clone()), set(&union));
                }
            }
            let mut kept = sb.clone();
            kept.retain(|k| k[2] % 2 == 0);
            let even: Model = big.iter().filter(|k| k[2] % 2 == 0).cloned().collect();
            assert_eq!(listed(&kept), ordered(&even));
            let allowed: rustc_hash::FxHashSet<ElementId> = [0, 3, 4].into_iter().collect();
            let inside: Model = big.iter().filter(|k| allowed.contains(&k[1])).cloned().collect();
            assert_eq!(listed(&sb.within(&[(1, &allowed)])), ordered(&inside));
            assert_eq!(sb.clone().into_flat(), ordered(&big).concat());
        }
    }

    #[test]
    fn boxes_list_their_cells_once_and_in_order() {
        let listed = KeySet::from_flat(2, vec![1, 1, 9, 9, 2, 5]);
        let first = KeySet::dense(vec![vec![1, 2, 3], vec![5, 6]], 1);
        let second = KeySet::dense(vec![vec![2, 3, 4], vec![6, 7]], 2);
        let all = KeySet::union_all(2, vec![listed, first, second]);
        // (2, 5) is in the first box: only (1, 1) and (9, 9) stay listed.
        assert_eq!(all.iter().map(|k| k.to_vec()).collect::<Vec<_>>(), vec![vec![1, 1], vec![9, 9]]);
        assert_eq!(all.cells(), 2 + 6 + 6);
        let mut cells: Vec<Vec<ElementId>> = Vec::new();
        for (i, b) in all.boxes().iter().enumerate() {
            b.for_each_block(&all.boxes()[..i], 4, |block| {
                assert!(block.len() <= 4);
                cells.extend(block.iter().map(|k| k.to_vec()));
                Ok(())
            })
            .unwrap();
        }
        // The 6 cells of one box and the other's 4 that are not in it.
        assert_eq!(cells.len(), 6 + 4);
        let mut unique = cells.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), cells.len());
        // Each box in the store's order (the first position turns fastest).
        assert!(cells[..6].windows(2).all(|w| key_cmp(&w[0], &w[1]) == Ordering::Less));
    }
}
