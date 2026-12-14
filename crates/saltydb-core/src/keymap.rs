//! A map keyed by cell coordinates whose keys are packed into one 128-bit
//! number where they fit (memory audit 1, 2, 8): an entry is then the
//! number and the value in the table, with no allocation of its own, where
//! a boxed key took a fat pointer in the table and an allocation of its own
//! (about 70 to 100 bytes an entry, against 24 for a number and a value).
//!
//! The packing is fixed by the first key's arity: 32 bits a position for up
//! to four positions, otherwise 128 bits shared evenly (25 bits a position
//! for five, 21 for six, 16 for eight). A key with an id too large for its
//! field is kept boxed beside the packed ones, so any key is taken.

use rustc_hash::FxHashMap;

use crate::dimension::ElementId;
use crate::rules::Packing;

/// A key as a [`KeyMap`] holds it, kept apart from the map (the map's
/// entry found again by it, the coordinates made again from it): packed,
/// with no allocation of its own, or boxed where it does not fit. (Two
/// words for the packed key: 24 bytes, where a `u128` would align it to
/// 32.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MapKey {
    Packed([u64; 2]),
    Boxed(Box<[ElementId]>),
}

#[inline]
fn joined(p: &[u64; 2]) -> u128 {
    u128::from(p[0]) | (u128::from(p[1]) << 64)
}

pub(crate) struct KeyMap<V> {
    /// Fixed by the first key (`None` before it, or for keys too wide).
    packing: Option<Option<Packing>>,
    packed: FxHashMap<u128, V>,
    boxed: FxHashMap<Box<[ElementId]>, V>,
}

impl<V> Default for KeyMap<V> {
    fn default() -> Self {
        KeyMap { packing: None, packed: FxHashMap::default(), boxed: FxHashMap::default() }
    }
}

/// The packing of keys of `arity` positions: 128 bits shared evenly.
fn packing_for(arity: usize) -> Option<Packing> {
    if arity == 0 {
        return None;
    }
    let bits = vec![(128 / arity).min(32) as u8; arity];
    Packing::new(arity, Some(&bits))
}

impl<V> KeyMap<V> {
    /// The packed key of `k`, where it fits.
    #[inline]
    fn packed_key(&self, k: &[ElementId]) -> Option<u128> {
        let packing = self.packing.as_ref()?.as_ref()?;
        if k.len() != packing.arity() {
            return None;
        }
        match packing.pack(k) {
            (key, false) => Some(key),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn get(&self, k: &[ElementId]) -> Option<&V> {
        match self.packed_key(k) {
            Some(key) => self.packed.get(&key),
            None => self.boxed.get(k),
        }
    }

    /// Puts `v` at `k`; the value it replaces.
    #[inline]
    pub(crate) fn insert(&mut self, k: &[ElementId], v: V) -> Option<V> {
        if self.packing.is_none() {
            self.packing = Some(packing_for(k.len()));
        }
        match self.packed_key(k) {
            Some(key) => self.packed.insert(key, v),
            None => self.boxed.insert(k.into(), v),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.packed.len() + self.boxed.len()
    }

    pub(crate) fn clear(&mut self) {
        self.packed.clear();
        self.boxed.clear();
    }

    /// The key `k` is held by (the packing fixed by it if it is the first).
    pub(crate) fn key_of(&mut self, k: &[ElementId]) -> MapKey {
        if self.packing.is_none() {
            self.packing = Some(packing_for(k.len()));
        }
        match self.packed_key(k) {
            Some(x) => MapKey::Packed([x as u64, (x >> 64) as u64]),
            None => MapKey::Boxed(k.into()),
        }
    }

    /// Puts `v` at a key made by [`Self::key_of`]; the value it replaces.
    pub(crate) fn insert_key(&mut self, key: &MapKey, v: V) -> Option<V> {
        match key {
            MapKey::Packed(p) => self.packed.insert(joined(p), v),
            MapKey::Boxed(b) => self.boxed.insert(b.clone(), v),
        }
    }

    pub(crate) fn remove_key(&mut self, key: &MapKey) -> Option<V> {
        match key {
            MapKey::Packed(p) => self.packed.remove(&joined(p)),
            MapKey::Boxed(b) => self.boxed.remove(b),
        }
    }

    /// The coordinates of a key made by [`Self::key_of`].
    pub(crate) fn coords(&self, key: &MapKey) -> Box<[ElementId]> {
        match key {
            MapKey::Packed(p) => {
                let packing = self.packing.as_ref().and_then(Option::as_ref).expect("packed by it");
                let mut out = Vec::with_capacity(packing.arity());
                packing.unpack(joined(p), &mut out);
                out.into()
            }
            MapKey::Boxed(b) => b.clone(),
        }
    }

    /// Entries it has room for.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.packed.capacity() + self.boxed.capacity()
    }

    /// Bytes held, for keys of `arity` positions.
    pub(crate) fn bytes(&self, arity: usize) -> usize {
        crate::heap::map(&self.packed)
            + crate::heap::map(&self.boxed)
            + crate::heap::boxed::<ElementId>(self.boxed.len(), arity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_of_any_arity_and_size_are_kept() {
        for arity in [1usize, 3, 4, 5, 8, 12] {
            let mut m: KeyMap<f64> = KeyMap::default();
            let width = (128 / arity).min(32) as u32;
            let small: Vec<ElementId> = (0..arity as u32).collect();
            // (An id over its field, where fields are narrower than 32 bits.)
            let mut large = small.clone();
            large[arity - 1] = if width < 32 { 1 << width } else { u32::MAX };
            assert_eq!(m.insert(&small, 1.0), None);
            assert_eq!(m.insert(&large, 2.0), None);
            assert_eq!(m.insert(&small, 3.0), Some(1.0));
            assert_eq!((m.get(&small), m.get(&large), m.len()), (Some(&3.0), Some(&2.0), 2));
            if width < 32 {
                assert_eq!((m.packed.len(), m.boxed.len()), (1, 1));
            }
            m.clear();
            assert_eq!(m.len(), 0);
        }
    }
}
