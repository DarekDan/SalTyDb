//! How a cell's coordinates are packed into a key: the layout of a cube's
//! dimensions in bits, and the codec that packs and unpacks keys.

use super::*;

/// A store's own numbering of the elements of each position. Keys hold
/// these ordinals instead of element ids, so the leaves under a
/// consolidated element are neighbours in key order whatever order the
/// elements were created in, and a consolidation reads a few key ranges
/// instead of one per leaf. A position with an empty table, and an id
/// beyond a table, is stored as it is.
#[derive(Debug)]
pub struct Layout {
    /// Identifies the tables (a hash of them, never 0): run files and
    /// frames name the layout their keys were written under.
    pub(super) id: u64,
    /// (The tables of a position are shared by the layouts that have the
    /// same: see `shared_tables`.)
    pub(super) to_ord: Vec<std::sync::Arc<[ElementId]>>,
    pub(super) to_id: Vec<std::sync::Arc<[ElementId]>>,
}

/// The two tables of a position, each way: the element id of each ordinal
/// and the ordinal of each id.
type Tables = (std::sync::Arc<[ElementId]>, std::sync::Arc<[ElementId]>);
type KeptTables = (std::sync::Weak<[ElementId]>, std::sync::Weak<[ElementId]>);

/// The tables of a position for the element id of each ordinal, shared with
/// every layout that numbers a position the same way: the order of a
/// dimension's elements is the same in every cube that has the dimension,
/// and each cube held its own two tables of it (8 bytes an element: a
/// dimension of 2M elements in 40 cubes, 640 MB; memory audit 13). Kept for
/// as long as a layout holds them. `None` unless the table is a permutation
/// of `0..len`.
fn shared_tables(to_id: Vec<ElementId>) -> Option<Tables> {
    use std::hash::Hasher;
    static KEPT: parking_lot::Mutex<Option<rustc_hash::FxHashMap<u64, Vec<KeptTables>>>> =
        parking_lot::Mutex::new(None);
    let mut h = rustc_hash::FxHasher::default();
    h.write_usize(to_id.len());
    for id in &to_id {
        h.write_u32(*id);
    }
    let key = h.finish();
    let find = |kept: &rustc_hash::FxHashMap<u64, Vec<KeptTables>>| -> Option<Tables> {
        kept.get(&key)?.iter().find_map(|(ids, ords)| {
            let (ids, ords) = (ids.upgrade()?, ords.upgrade()?);
            (ids[..] == to_id[..]).then_some((ids, ords))
        })
    };
    if let Some(found) = KEPT.lock().as_ref().and_then(find) {
        return Some(found);
    }
    // (Made without the lock: a table of millions takes a moment.)
    let mut inverse = vec![ElementId::MAX; to_id.len()];
    for (ord, &id) in to_id.iter().enumerate() {
        let slot = inverse.get_mut(id as usize)?;
        if *slot != ElementId::MAX {
            return None;
        }
        *slot = ord as ElementId;
    }
    let made: Tables = (to_id.into(), inverse.into());
    let mut kept = KEPT.lock();
    let kept = kept.get_or_insert_with(Default::default);
    // (Another thread made the same meanwhile: its tables are the ones.)
    if let Some(found) = kept.get(&key).and_then(|list| {
        list.iter().find_map(|(ids, ords)| {
            let (ids, ords) = (ids.upgrade()?, ords.upgrade()?);
            (ids[..] == made.0[..]).then_some((ids, ords))
        })
    }) {
        return Some(found);
    }
    // What no layout holds any more is let go of.
    if kept.len() >= 256 {
        kept.retain(|_, list| {
            list.retain(|(ids, _)| ids.strong_count() > 0);
            !list.is_empty()
        });
    }
    let list = kept.entry(key).or_default();
    list.retain(|(ids, _)| ids.strong_count() > 0);
    list.push((std::sync::Arc::downgrade(&made.0), std::sync::Arc::downgrade(&made.1)));
    Some(made)
}

impl PartialEq for Layout {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Layout {}

impl Layout {
    /// A layout from, per position, the element id of each ordinal; `None`
    /// unless every table is a permutation of `0..len`.
    pub fn from_tables(tables: Vec<Vec<ElementId>>) -> Option<std::sync::Arc<Layout>> {
        let (mut to_id, mut to_ord) = (Vec::with_capacity(tables.len()), Vec::with_capacity(tables.len()));
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for t in tables {
            for &id in &t {
                h = (h ^ id as u64).wrapping_mul(0x100_0000_01b3);
            }
            h = (h ^ (t.len() as u64).rotate_left(32) ^ 0xff).wrapping_mul(0x100_0000_01b3);
            let (ids, ords) = shared_tables(t)?;
            to_id.push(ids);
            to_ord.push(ords);
        }
        Some(std::sync::Arc::new(Layout { id: h.max(1), to_ord, to_id }))
    }

    /// Per position, the element id of each ordinal.
    pub fn tables(&self) -> &[std::sync::Arc<[ElementId]>] {
        &self.to_id
    }

    #[inline]
    pub fn ord_of(&self, position: usize, id: ElementId) -> ElementId {
        self.to_ord[position].get(id as usize).copied().unwrap_or(id)
    }

    #[inline]
    pub(super) fn id_of(&self, position: usize, ord: ElementId) -> ElementId {
        self.to_id[position].get(ord as usize).copied().unwrap_or(ord)
    }
}

/// Bit layout for packing coordinates into a `u128`, with the store's
/// numbering of the elements if it has one (see [`Layout`]; its tables are
/// never longer than a position's bits can hold).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCodec {
    pub(super) bits: Vec<u8>,
    pub(super) shifts: Vec<u8>,
    pub(super) layout: Option<std::sync::Arc<Layout>>,
}

/// The codec of keys stored with `bits` under the layout `id` (0: none),
/// which must be `layout`.
pub(super) fn stored_codec(bits: &[u8], id: u64, layout: Option<&std::sync::Arc<Layout>>) -> crate::Result<KeyCodec> {
    let layout = match (id, layout) {
        (0, _) => None,
        (id, Some(l))
            if l.id == id
                && l.to_id.len() == bits.len()
                && l.to_id.iter().zip(bits).all(|(t, &b)| b >= 32 || t.len() <= 1usize << b) =>
        {
            Some(l.clone())
        }
        _ => return Err(crate::Error::Stored("sorted run: its element order is missing".into())),
    };
    Ok(KeyCodec::from_bits(bits).with_layout(layout))
}

/// The bits a field takes for `len` ids with a third more room: the most a
/// field holds before it is widened ahead of need (three quarters used).
pub(super) fn tight_bits(len: usize) -> u8 {
    let target = len.saturating_mul(4).div_ceil(3).max(2);
    (usize::BITS - (target - 1).leading_zeros()).min(32) as u8
}

impl KeyCodec {
    /// Returns `None` if the capacities don't fit into 128 bits. Each
    /// position gets room to grow (twice its size, 16 ids at least) when
    /// all of them fit that way; a cube of many large dimensions that only
    /// fits without is packed without (and repacked when a dimension grows
    /// past a power of two), not left with unpacked keys, which have no
    /// zone maps, no key filter and no parallel scan.
    pub(super) fn for_capacities(caps: &[usize]) -> Option<KeyCodec> {
        let widths = |roomy: bool| -> Option<Vec<u8>> {
            let mut total = 0u32;
            let mut bits = Vec::with_capacity(caps.len());
            for &cap in caps {
                let target = if roomy { cap.saturating_mul(2).max(16) } else { cap.max(2) };
                let b = usize::BITS - (target - 1).leading_zeros();
                total += b;
                if total > 128 {
                    return None;
                }
                bits.push(b as u8);
            }
            Some(bits)
        };
        let bits = widths(true).or_else(|| widths(false))?;
        Some(KeyCodec::from_bits(&bits))
    }

    pub(super) fn with_layout(mut self, layout: Option<std::sync::Arc<Layout>>) -> KeyCodec {
        self.layout = layout;
        self
    }

    /// The layout's id (0: none).
    pub(super) fn layout_id(&self) -> u64 {
        self.layout.as_ref().map_or(0, |l| l.id)
    }

    #[inline]
    pub(super) fn fits(&self, coords: &[ElementId]) -> bool {
        coords.iter().zip(&self.bits).all(|(&c, &b)| b >= 32 || (c >> b) == 0)
    }

    #[inline]
    pub(super) fn encode(&self, coords: &[ElementId]) -> u128 {
        let mut k = 0u128;
        match &self.layout {
            None => {
                for (&c, &s) in coords.iter().zip(&self.shifts) {
                    k |= (c as u128) << s;
                }
            }
            Some(l) => {
                for (p, (&c, &s)) in coords.iter().zip(&self.shifts).enumerate() {
                    k |= (l.ord_of(p, c) as u128) << s;
                }
            }
        }
        k
    }

    /// The element ids of a packed key.
    #[inline]
    pub(super) fn decode(&self, key: u128, out: &mut [ElementId]) {
        self.decode_raw(key, out);
        self.to_ids(out);
    }

    /// The fields of a packed key as stored: ordinals under a layout
    /// (see [`Self::to_ids`]), else element ids.
    #[inline]
    pub(super) fn decode_raw(&self, key: u128, out: &mut [ElementId]) {
        // (Fields within one half of the key are taken out of that half:
        // 64-bit shifts.)
        let (low, high) = (key as u64, (key >> 64) as u64);
        for ((o, &s), &b) in out.iter_mut().zip(&self.shifts).zip(&self.bits) {
            let (s, b) = (u32::from(s), u32::from(b));
            *o = if b <= 32 && s + b <= 64 {
                ((low >> s) & ((1u64 << b) - 1)) as ElementId
            } else if b <= 32 && s >= 64 {
                ((high >> (s - 64)) & ((1u64 << b) - 1)) as ElementId
            } else {
                let mask = if b >= 128 { u128::MAX } else { (1u128 << b) - 1 };
                ((key >> s) & mask) as ElementId
            };
        }
    }

    /// Turns stored fields into element ids.
    #[inline]
    pub(super) fn to_ids(&self, fields: &mut [ElementId]) {
        if let Some(l) = &self.layout {
            for (p, o) in fields.iter_mut().enumerate() {
                *o = l.id_of(p, *o);
            }
        }
    }

    /// A region of element ids as the keys store it (`None` without a
    /// layout: the ids themselves).
    pub(super) fn stored_region(&self, region: &[Option<Vec<ElementId>>]) -> Option<Vec<Option<Vec<ElementId>>>> {
        let l = self.layout.as_ref()?;
        Some(
            region
                .iter()
                .enumerate()
                .map(|(p, r)| {
                    r.as_ref().map(|ids| {
                        let mut ords: Vec<ElementId> = ids.iter().map(|&e| l.ord_of(p, e)).collect();
                        ords.sort_unstable();
                        ords
                    })
                })
                .collect(),
        )
    }

    /// The field at `position` of a packed key as stored.
    #[inline]
    pub(super) fn ord_at(&self, key: u128, position: usize) -> ElementId {
        let (s, b) = (self.shifts[position], self.bits[position]);
        let mask = if b >= 128 { u128::MAX } else { (1u128 << b) - 1 };
        ((key >> s) & mask) as ElementId
    }

    /// The element id at `position` of a packed key.
    #[inline]
    pub(super) fn id_at(&self, key: u128, position: usize) -> ElementId {
        let ord = self.ord_at(key, position);
        self.layout.as_ref().map_or(ord, |l| l.id_of(position, ord))
    }

    /// A layout from its bits per position.
    pub(super) fn from_bits(bits: &[u8]) -> KeyCodec {
        let mut shifts = Vec::with_capacity(bits.len());
        let mut total = 0u8;
        for &b in bits {
            shifts.push(total);
            total = total.wrapping_add(b);
        }
        KeyCodec { bits: bits.to_vec(), shifts, layout: None }
    }
}
