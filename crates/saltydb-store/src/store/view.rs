//! What readers hold of a store: the values a snapshot still needs, the
//! overlay of a transaction's own writes, and views of both.

use super::*;

/// Values cells had before later writes, kept while snapshots read the
/// cube: coordinates -> (version of the write that replaced the value, the
/// value before it), oldest first.
#[derive(Debug, Default, Clone)]
pub struct PriorValues {
    pub(super) entries: FxHashMap<Box<[ElementId]>, Vec<(u64, CellValue)>>,
}

impl PriorValues {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Records the value a cell had before the write that makes `version`
    /// (only the first write of a cell per version counts).
    pub fn record(&mut self, coords: &[ElementId], version: u64, old: CellValue) {
        // (The key is made only for a cell not written before: it was made
        // for every cell written while a snapshot was open.)
        let list = match self.entries.get_mut(coords) {
            Some(list) => list,
            None => self.entries.entry(coords.into()).or_default(),
        };
        if list.last().is_none_or(|(v, _)| *v != version) {
            list.push((version, old));
        }
    }

    /// Drops what no snapshot at `oldest` or later needs.
    pub fn prune(&mut self, oldest: u64) {
        self.entries.retain(|_, list| {
            list.retain(|(v, _)| *v > oldest);
            !list.is_empty()
        });
    }

    /// Every cell changed since `version`, with its value as of then.
    pub fn values_at(&self, version: u64) -> impl Iterator<Item = (&[ElementId], &CellValue)> {
        self.entries.iter().filter_map(move |(k, list)| list.iter().find(|(v, _)| *v > version).map(|(_, c)| (&**k, c)))
    }

    /// The cell's value as of `version`, if it changed since.
    #[inline]
    pub(super) fn at(&self, coords: &[ElementId], version: u64) -> Option<&CellValue> {
        self.entries.get(coords)?.iter().find(|(v, _)| *v > version).map(|(_, c)| c)
    }
}

/// Where a reader of cells in roughly key order last found a key, per run
/// (see [`CellStore::get_number_near`]).
#[derive(Debug, Default, Clone)]
pub struct ReadCursor {
    pub(super) pos: Vec<usize>,
}

/// Numeric cells kept for a transaction: the keys side by side in blocks,
/// the values likewise, and a table of where each key is. A cell takes its
/// coordinates, its value and about six bytes of the table (28 bytes for
/// three dimensions), where a boxed key in a hash map took 70 and an
/// allocation: a load holds one of these per cell it writes until it
/// commits.
#[derive(Debug, Clone, Default)]
pub(super) struct PackedCells {
    /// Coordinates per key (set by the first key).
    pub(super) arity: usize,
    /// `SLOTS` keys to a block.
    pub(super) keys: Vec<Vec<ElementId>>,
    pub(super) values: Vec<Vec<f64>>,
    /// Keys held, those taken out included.
    pub(super) slots: usize,
    /// Where each key is.
    pub(super) table: hashbrown::HashTable<u32>,
    /// Keys taken out (a cell rewritten as a string): rare.
    pub(super) gone: rustc_hash::FxHashSet<u32>,
}

/// Keys to a block of a transaction's cells (a block grows as a vector
/// does, to at most this many: a megabyte of keys of four coordinates).
pub(super) const SLOTS: usize = 1 << 16;

#[inline]
pub(super) fn slot_hash(k: &[ElementId]) -> u64 {
    use std::hash::Hasher;
    let mut h = rustc_hash::FxHasher::default();
    for id in k {
        h.write_u32(*id);
    }
    h.finish()
}

#[inline]
pub(super) fn slot_key(keys: &[Vec<ElementId>], arity: usize, slot: u32) -> &[ElementId] {
    let at = (slot as usize % SLOTS) * arity;
    &keys[slot as usize / SLOTS][at..at + arity]
}

impl PackedCells {
    pub(super) fn len(&self) -> usize {
        self.slots - self.gone.len()
    }

    #[inline]
    pub(super) fn find(&self, k: &[ElementId]) -> Option<u32> {
        if self.slots == 0 || k.len() != self.arity {
            return None;
        }
        self.table.find(slot_hash(k), |slot| slot_key(&self.keys, self.arity, *slot) == k).copied()
    }

    #[inline]
    pub(super) fn get(&self, k: &[ElementId]) -> Option<f64> {
        self.find(k).map(|slot| self.values[slot as usize / SLOTS][slot as usize % SLOTS])
    }

    pub(super) fn put(&mut self, k: &[ElementId], v: f64) {
        match self.find(k) {
            Some(slot) => self.values[slot as usize / SLOTS][slot as usize % SLOTS] = v,
            None => self.push(k, v),
        }
    }

    /// Adds to a key's value (a key not held starts at zero).
    pub(super) fn add(&mut self, k: &[ElementId], v: f64) {
        match self.find(k) {
            Some(slot) => self.values[slot as usize / SLOTS][slot as usize % SLOTS] += v,
            None => self.push(k, v),
        }
    }

    /// Takes in a key not held.
    pub(super) fn push(&mut self, k: &[ElementId], v: f64) {
        if self.slots == 0 {
            self.arity = k.len();
        }
        debug_assert_eq!(k.len(), self.arity, "one cube's cells");
        if self.slots.is_multiple_of(SLOTS) && self.keys.len() == self.slots / SLOTS {
            self.keys.push(Vec::new());
            self.values.push(Vec::new());
        }
        let slot = self.slots as u32;
        self.keys[self.slots / SLOTS].extend_from_slice(k);
        self.values[self.slots / SLOTS].push(v);
        self.slots += 1;
        let (keys, arity) = (&self.keys, self.arity);
        self.table.insert_unique(slot_hash(k), slot, |slot| slot_hash(slot_key(keys, arity, *slot)));
    }

    /// Takes a key out (its place stays, skipped).
    pub(super) fn remove(&mut self, k: &[ElementId]) {
        if self.slots == 0 || k.len() != self.arity {
            return;
        }
        let (keys, arity) = (&self.keys, self.arity);
        if let Ok(entry) = self.table.find_entry(slot_hash(k), |slot| slot_key(keys, arity, *slot) == k) {
            let (slot, _) = entry.remove();
            self.gone.insert(slot);
        }
    }

    /// The keys held, in the order they were first written.
    pub(super) fn slots(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.slots as u32).filter(|slot| self.gone.is_empty() || !self.gone.contains(slot))
    }

    #[inline]
    pub(super) fn at(&self, slot: u32) -> (&[ElementId], f64) {
        (slot_key(&self.keys, self.arity, slot), self.values[slot as usize / SLOTS][slot as usize % SLOTS])
    }
}

/// Cells written over a base store (a transaction's uncommitted writes;
/// zero and empty values stand for removed cells). Numbers and strings are
/// kept apart: the numbers packed (see `PackedCells`), the strings, far
/// fewer, in a map.
#[derive(Debug, Clone, Default)]
pub struct Overlay {
    pub(super) numbers: PackedCells,
    pub(super) texts: FxHashMap<Box<[ElementId]>, Box<str>>,
}

impl Overlay {
    pub fn len(&self) -> usize {
        self.numbers.len() + self.texts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn contains_key(&self, k: &[ElementId]) -> bool {
        self.numbers.find(k).is_some() || (!self.texts.is_empty() && self.texts.contains_key(k))
    }

    /// The cell as a number, if it was written (a string cell reads 0).
    #[inline]
    pub fn number(&self, k: &[ElementId]) -> Option<f64> {
        match self.numbers.get(k) {
            Some(n) => Some(n),
            None => (!self.texts.is_empty() && self.texts.contains_key(k)).then_some(0.0),
        }
    }

    /// The cell as a string, if it was written (a numeric cell reads "").
    pub fn text(&self, k: &[ElementId]) -> Option<&str> {
        match self.texts.get(k) {
            Some(s) => Some(s),
            None => self.numbers.find(k).is_some().then_some(""),
        }
    }

    /// Writes a cell (over what was written to it before).
    pub fn insert(&mut self, k: Box<[ElementId]>, v: CellValue) {
        match v {
            CellValue::Number(n) => self.put_number(&k, n),
            CellValue::String(s) => {
                self.numbers.remove(&k);
                self.texts.insert(k, s.into_boxed_str());
            }
        }
    }

    /// Writes a cell from a key held elsewhere.
    pub fn put(&mut self, k: &[ElementId], v: &CellValue) {
        match v {
            CellValue::Number(n) => self.put_number(k, *n),
            CellValue::String(s) => {
                self.numbers.remove(k);
                self.texts.insert(k.into(), s.as_str().into());
            }
        }
    }

    pub(super) fn put_number(&mut self, k: &[ElementId], n: f64) {
        if !self.texts.is_empty() {
            self.texts.remove(k);
        }
        self.numbers.put(k, n);
    }

    /// Adds to a numeric cell (one not written starts at zero): a sum of
    /// increments.
    pub fn add_number(&mut self, k: &[ElementId], n: f64) {
        self.numbers.add(k, n);
    }

    /// Writes a cell unless it was written already.
    pub fn insert_if_absent(&mut self, k: &[ElementId], v: CellValue) {
        if !self.contains_key(k) {
            self.put(k, &v);
        }
    }

    pub fn extend(&mut self, cells: impl IntoIterator<Item = (Box<[ElementId]>, CellValue)>) {
        for (k, v) in cells {
            self.insert(k, v);
        }
    }

    /// The numeric cells written (zeroes, which stand for removed cells,
    /// included), in the order they were first written.
    pub fn numbers(&self) -> impl Iterator<Item = (&[ElementId], f64)> {
        self.numbers.slots().map(|slot| self.numbers.at(slot))
    }

    /// The string cells written (empty ones included).
    pub fn texts(&self) -> impl Iterator<Item = (&[ElementId], &str)> {
        self.texts.iter().map(|(k, v)| (&**k, &**v))
    }

    /// Every cell written, taken out.
    pub fn into_cells(self) -> impl Iterator<Item = (Box<[ElementId]>, CellValue)> {
        // (The table goes at once and each block of keys and values as
        // its cells have been handed out: a commit takes these a part at a
        // time into the store.)
        let PackedCells { arity, keys, values, gone, .. } = self.numbers;
        let gone = std::sync::Arc::new(gone);
        keys.into_iter()
            .zip(values)
            .enumerate()
            .flat_map(move |(block, (keys, values))| {
                let gone = gone.clone();
                (0..values.len())
                    .filter(move |&i| gone.is_empty() || !gone.contains(&((block * SLOTS + i) as u32)))
                    .map(move |i| (Box::from(&keys[i * arity..(i + 1) * arity]), CellValue::Number(values[i])))
            })
            .chain(self.texts.into_iter().map(|(k, s)| (k, CellValue::String(s.into_string()))))
    }

    /// Clears (to zero or the empty string) the written cells `gone` holds.
    pub fn clear_where(&mut self, gone: impl Fn(&[ElementId]) -> bool) {
        let numbers = &mut self.numbers;
        for slot in 0..numbers.slots {
            if gone(slot_key(&numbers.keys, numbers.arity, slot as u32)) {
                numbers.values[slot / SLOTS][slot % SLOTS] = 0.0;
            }
        }
        for (k, v) in self.texts.iter_mut() {
            if gone(k) {
                *v = "".into();
            }
        }
    }
}

/// The cells of a store as of one version: the current cells, or older
/// values from the prior log for cells changed since; or a base store with
/// an overlay of writes on top.
pub struct StoreView<'a> {
    pub(super) store: &'a CellStore,
    pub(super) prior: Option<(&'a PriorValues, u64)>,
    pub(super) overlay: Option<&'a std::sync::Arc<Overlay>>,
}

/// A view's cells held without the store's lock: runs, recent writes and
/// overlay are shared; older values are copied. Long scans use it so
/// writers never wait for them.
///
/// (The overlay is a transaction's, which writes and reads by turns: it is
/// copied only by a write made while a view of it is still held. It was
/// copied for every view: 260 MB a read for a process that had written ten
/// million cells.)
pub struct DetachedView {
    pub(super) store: CellStore,
    pub(super) prior: Option<(PriorValues, u64)>,
    pub(super) overlay: Option<std::sync::Arc<Overlay>>,
}

impl DetachedView {
    /// The same cells with `cells` written over them (for a view with no
    /// overlay of its own).
    pub fn view_with<'a>(&'a self, cells: &'a std::sync::Arc<Overlay>) -> StoreView<'a> {
        debug_assert!(self.overlay.is_none());
        StoreView { store: &self.store, prior: self.prior.as_ref().map(|(u, v)| (u, *v)), overlay: Some(cells) }
    }

    /// Whether the view carries an overlay of uncommitted writes.
    pub fn has_overlay(&self) -> bool {
        self.overlay.is_some()
    }

    pub fn view(&self) -> StoreView<'_> {
        StoreView {
            store: &self.store,
            prior: self.prior.as_ref().map(|(u, v)| (u, *v)),
            overlay: self.overlay.as_ref(),
        }
    }
}

impl<'a> StoreView<'a> {
    /// The same cells, held without the store's lock.
    pub fn detach(&self) -> DetachedView {
        DetachedView {
            store: self.store.clone(),
            prior: self.prior.map(|(u, v)| (u.clone(), v)),
            overlay: self.overlay.cloned(),
        }
    }

    pub fn current(store: &'a CellStore) -> Self {
        StoreView { store, prior: None, overlay: None }
    }

    pub fn at(store: &'a CellStore, prior: &'a PriorValues, version: u64) -> Self {
        StoreView { store, prior: (!prior.is_empty()).then_some((prior, version)), overlay: None }
    }

    /// `base` with `overlay` written over it.
    pub fn overlaid(base: &'a CellStore, overlay: &'a std::sync::Arc<Overlay>) -> Self {
        StoreView { store: base, prior: None, overlay: Some(overlay) }
    }

    pub fn numeric_len(&self) -> usize {
        self.store.numeric_len() + self.prior.map_or(0, |(u, _)| u.len()) + self.overlay.map_or(0, |o| o.len())
    }

    /// The store itself when the view adds nothing over it (no older
    /// values, no overlay): it can then be scanned in parallel parts.
    pub fn plain(&self) -> Option<&'a CellStore> {
        (self.overlay.is_none() && self.prior.is_none()).then_some(self.store)
    }

    #[inline]
    pub fn get_number(&self, coords: &[ElementId]) -> f64 {
        if let Some(o) = self.overlay {
            if let Some(n) = o.number(coords) {
                return n;
            }
        }
        if let Some((u, v)) = self.prior {
            if let Some(old) = u.at(coords, v) {
                return match old {
                    CellValue::Number(n) => *n,
                    CellValue::String(_) => 0.0,
                };
            }
        }
        self.store.get_number(coords)
    }

    /// [`CellStore::prefetch_number`] (the overlay and older values, small
    /// and asked first, are not).
    #[inline]
    pub fn prefetch_number(&self, coords: &[ElementId]) {
        self.store.prefetch_number(coords);
    }

    /// [`CellStore::get_number_near`] through the view (a view with older
    /// values or an overlay reads the usual way).
    #[inline]
    pub fn get_number_near(&self, cur: &mut ReadCursor, coords: &[ElementId]) -> f64 {
        if self.overlay.is_some() || self.prior.is_some() {
            return self.get_number(coords);
        }
        self.store.get_number_near(cur, coords)
    }

    pub fn get_text(&self, coords: &[ElementId]) -> &'a str {
        if let Some(o) = self.overlay {
            if let Some(s) = o.text(coords) {
                return s;
            }
        }
        if let Some((u, v)) = self.prior {
            if let Some(old) = u.at(coords, v) {
                return match old {
                    CellValue::String(s) => s,
                    CellValue::Number(_) => "",
                };
            }
        }
        self.store.get_text(coords)
    }

    /// Visits every numeric cell stored as of the view's version.
    pub fn for_each_number(&self, mut f: impl FnMut(&[ElementId], f64)) {
        if let Some(o) = self.overlay {
            self.store.for_each_number(|k, x| {
                if !o.contains_key(k) {
                    f(k, x);
                }
            });
            for (k, n) in o.numbers() {
                {
                    if n != 0.0 {
                        f(k, n);
                    }
                }
            }
            return;
        }
        let Some((u, v)) = self.prior else { return self.store.for_each_number(f) };
        self.store.for_each_number(|k, x| {
            if u.at(k, v).is_none() {
                f(k, x);
            }
        });
        for (k, list) in &u.entries {
            if let Some((_, CellValue::Number(n))) = list.iter().find(|(w, _)| *w > v) {
                if *n != 0.0 {
                    f(k, *n);
                }
            }
        }
    }

    /// Visits the numeric cells inside a region (see
    /// [`CellStore::for_each_number_in`]) as of the view's version.
    pub fn for_each_number_in(&self, region: &[Option<Vec<ElementId>>], mut f: impl FnMut(&[ElementId], f64)) {
        if let Some(store) = self.plain() {
            return store.for_each_number_in(region, f);
        }
        // The store's region scan, corrected by the overlay or the older values.
        let inside = |k: &[ElementId]| {
            k.iter().zip(region).all(|(e, r)| r.as_ref().is_none_or(|ids| ids.binary_search(e).is_ok()))
        };
        if let Some(o) = self.overlay {
            self.store.for_each_number_in(region, |k, x| {
                if !o.contains_key(k) {
                    f(k, x);
                }
            });
            for (k, n) in o.numbers() {
                if n != 0.0 && inside(k) {
                    f(k, n);
                }
            }
            return;
        }
        let Some((u, v)) = self.prior else { return self.store.for_each_number_in(region, f) };
        self.store.for_each_number_in(region, |k, x| {
            if u.at(k, v).is_none() {
                f(k, x);
            }
        });
        for (k, list) in &u.entries {
            if let Some((_, CellValue::Number(n))) = list.iter().find(|(w, _)| *w > v) {
                if *n != 0.0 && inside(k) {
                    f(k, *n);
                }
            }
        }
    }

    /// Visits every string cell stored as of the view's version.
    pub fn for_each_text(&self, mut f: impl FnMut(&[ElementId], &str)) {
        if let Some(o) = self.overlay {
            self.store.for_each_text(|k, x| {
                if !o.contains_key(k) {
                    f(k, x);
                }
            });
            for (k, s) in o.texts() {
                if !s.is_empty() {
                    f(k, s);
                }
            }
            return;
        }
        let Some((u, v)) = self.prior else { return self.store.for_each_text(f) };
        self.store.for_each_text(|k, x| {
            if u.at(k, v).is_none() {
                f(k, x);
            }
        });
        for (k, list) in &u.entries {
            if let Some((_, CellValue::String(s))) = list.iter().find(|(w, _)| *w > v) {
                if !s.is_empty() {
                    f(k, s);
                }
            }
        }
    }
}
