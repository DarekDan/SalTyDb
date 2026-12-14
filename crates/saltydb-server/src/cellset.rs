//! Cellsets: stored results of `ExecuteMDX`.
//!
//! Like the reference server, a cellset is a snapshot taken when the query runs; later data
//! changes do not alter it, but the update-cells action on `Cellsets('id')` writes
//! through to the cube *and* updates the stored values. Cellsets are kept
//! until deleted or until they expire.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use saltydb_core::mdx::AxisResult;
pub use saltydb_core::mdx::{CellView, Cells, ValueView};

/// One stored cellset. Axes never change; cells can be updated.
pub struct Cellset {
    pub id: String,
    /// The user it was made for: only they read it, as on the reference
    /// server (any of their sessions).
    pub owner: String,
    /// Database the queried cube lives in (`None` = the hosting database).
    pub database: Option<String>,
    pub cube: String,
    pub axes: Vec<Arc<AxisResult>>,
    pub cells: RwLock<Cells>,
    /// The cell properties shown when a request selects none: those the
    /// query's `CELL PROPERTIES` named, else `Ordinal`, `Value` and
    /// `FormattedValue`.
    pub cell_properties: Vec<&'static str>,
    /// About how much memory the cellset takes (worked out when stored,
    /// and again when its cells are given what the query left out).
    pub bytes: std::sync::atomic::AtomicUsize,
    /// Whether a rule gives each cell, and the cells' picklists, were not
    /// worked out when the query ran (the request did not show them): see
    /// `complete_flags`.
    flags_pending: std::sync::atomic::AtomicBool,
}

impl Cellset {
    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    /// The cell properties that are worked out only when asked for (see
    /// `complete_flags`).
    pub const LAZY_PROPERTIES: [&'static str; 4] = ["Updateable", "RuleDerived", "HasPicklist", "PicklistValues"];

    /// Whether a selection of cell properties (`None`: the cellset's own)
    /// shows any that are worked out only when asked for.
    pub fn selects_lazy(properties: Option<&[String]>, own: &[&str]) -> bool {
        match properties {
            Some(sel) => {
                sel.iter().any(|s| s == "*" || Self::LAZY_PROPERTIES.iter().any(|p| p.eq_ignore_ascii_case(s)))
            }
            None => own.iter().any(|o| Self::LAZY_PROPERTIES.contains(o)),
        }
    }

    /// Works out what the query left out of its cells (whether a rule
    /// gives each, and its picklist), before the first reader that shows
    /// or uses it: once, with the rules as they are then.
    pub fn complete_flags(&self, model: &saltydb_core::Model) {
        if !self.flags_pending.load(Ordering::Acquire) {
            return;
        }
        let mut cells = self.cells.write();
        if !self.flags_pending.load(Ordering::Acquire) {
            return;
        }
        let Ok(cube) = model.cube(&self.cube) else { return };
        // (The picklists the reader may see: a list of a dimension or a
        // subset is of the elements the reader may read.)
        let principal = crate::rest::principal();
        let filter = saltydb_core::security::ElementFilter::new(model, &principal);
        let Ok(flags) = saltydb_core::mdx::CellFlags::new(model, cube, &filter) else { return };
        if flags.any() {
            let before = cells.bytes();
            cells.fill_flags(|coords| flags.at(coords).unwrap_or((false, None)));
            let after = cells.bytes();
            self.bytes.fetch_add(after.saturating_sub(before), Ordering::Relaxed);
        }
        self.flags_pending.store(false, Ordering::Release);
    }
}

/// About how much memory a result takes: its cells, and the members of its
/// axes with their names.
fn size_of_result(axes: &[AxisResult], cells: &Cells) -> usize {
    cells.bytes() + axes.iter().map(|a| a.tuples.bytes()).sum::<usize>()
}

/// The cell properties shown by default.
pub const DEFAULT_CELL_PROPERTIES: [&str; 3] = ["Ordinal", "Value", "FormattedValue"];

/// The REST cell properties for a query's `CELL PROPERTIES` (the others it
/// may name have no counterpart).
pub fn rest_cell_properties(mdx: Option<&[String]>) -> Vec<&'static str> {
    let Some(mdx) = mdx else { return DEFAULT_CELL_PROPERTIES.to_vec() };
    // (In the order cells list their properties.)
    [
        ("CELL_ORDINAL", "Ordinal"),
        ("VALUE", "Value"),
        ("FORMAT_STRING", "FormatString"),
        ("FORMATTED_VALUE", "FormattedValue"),
        ("UPDATEABLE", "Updateable"),
        ("LANGUAGE", "Language"),
    ]
    .into_iter()
    .filter(|(name, _)| mdx.iter().any(|p| p == name))
    .map(|(_, rest)| rest)
    .collect()
}

pub struct CellsetStore {
    sets: Mutex<Kept>,
    retention: Duration,
    max: usize,
    /// Most bytes the stored cellsets take together (0: no limit).
    max_bytes: usize,
    counter: AtomicU64,
    seed: std::collections::hash_map::RandomState,
    /// When the store was made, and when the cellsets kept past their time
    /// were last let go (milliseconds after that): see `insert`.
    born: Instant,
    swept: AtomicU64,
}

/// The cellsets kept past their time are let go at most this often.
const SWEEP_EVERY: Duration = Duration::from_secs(1);

const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

impl CellsetStore {
    pub fn new(retention: Duration, max: usize, max_bytes: usize) -> Self {
        CellsetStore {
            sets: Mutex::new(Kept::default()),
            retention,
            max,
            max_bytes,
            counter: AtomicU64::new(0),
            seed: std::collections::hash_map::RandomState::new(),
            born: Instant::now(),
            swept: AtomicU64::new(0),
        }
    }

    fn new_id(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        let mut h = self.seed.build_hasher();
        h.write_u64(n);
        h.write_u128(
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0),
        );
        let mut x = h.finish() as u128 | ((n as u128) << 64);
        (0..16)
            .map(|_| {
                let c = ALPHABET[(x % ALPHABET.len() as u128) as usize] as char;
                x /= ALPHABET.len() as u128;
                c
            })
            .collect()
    }

    /// Stores a result and returns it with its new id.
    pub fn insert(
        &self,
        owner: &str,
        database: Option<String>,
        cube: String,
        axes: Vec<AxisResult>,
        cells: Cells,
        cell_properties: Option<&[String]>,
        flags_pending: bool,
    ) -> Arc<Cellset> {
        let id = self.new_id();
        let bytes = size_of_result(&axes, &cells);
        let cs = Arc::new(Cellset {
            id: id.clone(),
            owner: owner.to_string(),
            bytes: std::sync::atomic::AtomicUsize::new(bytes),
            flags_pending: std::sync::atomic::AtomicBool::new(flags_pending),
            database,
            cube,
            axes: axes.into_iter().map(Arc::new).collect(),
            cells: RwLock::new(cells),
            cell_properties: rest_cell_properties(cell_properties),
        });
        let mut kept = self.sets.lock();
        // Those kept past their time go, looked for at most once a second
        // (none is given out meanwhile: see `get`). Every query looked at
        // every stored cellset for it, reading the clock for each, under
        // the lock all queries store their results through: with 10,000
        // cellsets of clients that delete none, a fraction of a millisecond
        // a query. (Micro-optimizations audit 17.)
        let now = Instant::now();
        let since_born = now.duration_since(self.born).as_millis() as u64;
        if since_born.saturating_sub(self.swept.load(Ordering::Relaxed)) >= SWEEP_EVERY.as_millis() as u64 {
            self.swept.store(since_born, Ordering::Relaxed);
            let retention = self.retention;
            let Kept { by_id, order, held } = &mut *kept;
            by_id.retain(|_, (_, t)| now.duration_since(*t) < retention);
            order.retain(|id| by_id.contains_key(id));
            // (Exact again: a cellset's cells completed since it was stored
            // take more than it was counted at.)
            *held = by_id.values().map(|(c, _)| c.bytes()).sum();
        }
        // The oldest cellset goes for the new one, and the oldest make room
        // for it: a client that never deletes its cellsets holds this much,
        // not every result of twenty minutes. (Found at the front of the
        // queue, with the bytes counted as they come and go: the oldest was
        // looked for among every cellset kept, and their bytes added up,
        // for every query, under the lock every query of the database
        // stores its result through: with the 10,000 cellsets of clients
        // that delete none, a millisecond a query, and the database's
        // queries one at a time through it.)
        if kept.by_id.len() >= self.max {
            kept.pop_oldest();
        }
        if self.max_bytes > 0 {
            while kept.held + bytes > self.max_bytes && kept.pop_oldest() {}
        }
        kept.order.push_back(id.clone());
        kept.held += bytes;
        kept.by_id.insert(id, (cs.clone(), now));
        cs
    }

    /// About how much memory the stored cellsets take.
    pub fn bytes(&self) -> usize {
        self.sets.lock().by_id.values().map(|(c, _)| c.bytes()).sum()
    }

    /// A cellset of `user` (another's is not there for them).
    pub fn get(&self, id: &str, user: &str) -> Option<Arc<Cellset>> {
        let kept = self.sets.lock();
        kept.by_id
            .get(id)
            .filter(|(c, t)| t.elapsed() < self.retention && c.owner.eq_ignore_ascii_case(user))
            .map(|(c, _)| c.clone())
    }

    /// The ids of the cellsets `user` holds, oldest first.
    pub fn ids_of(&self, user: &str) -> Vec<String> {
        let kept = self.sets.lock();
        let mut mine: Vec<(Instant, &String)> = kept
            .by_id
            .iter()
            .filter(|(_, (c, t))| t.elapsed() < self.retention && c.owner.eq_ignore_ascii_case(user))
            .map(|(id, (_, t))| (*t, id))
            .collect();
        mine.sort();
        mine.into_iter().map(|(_, id)| id.clone()).collect()
    }

    pub fn remove(&self, id: &str) -> bool {
        let mut kept = self.sets.lock();
        match kept.by_id.remove(id) {
            // (Its id leaves the queue when it comes to the front, or at
            // the next sweep.)
            Some((c, _)) => {
                kept.held = kept.held.saturating_sub(c.bytes());
                true
            }
            None => false,
        }
    }
}

/// The cellsets a store keeps.
#[derive(Default)]
struct Kept {
    by_id: HashMap<String, (Arc<Cellset>, Instant)>,
    /// The ids in the order they were stored, the oldest first (stored
    /// under the lock, with the time read under it: in the order of their
    /// times). An id removed otherwise stays until it comes to the front,
    /// or until the next sweep.
    order: std::collections::VecDeque<String>,
    /// About the bytes the cellsets kept take: as counted when they were
    /// stored, made exact at every sweep.
    held: usize,
}

impl Kept {
    /// Lets the oldest cellset go (false: there is none).
    fn pop_oldest(&mut self) -> bool {
        while let Some(id) = self.order.pop_front() {
            if let Some((c, _)) = self.by_id.remove(&id) {
                self.held = self.held.saturating_sub(c.bytes());
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saltydb_core::mdx::CellResult;
    use saltydb_core::CellValue;

    fn cells(n: usize) -> Cells {
        (0..n)
            .map(|i| CellResult {
                value: CellValue::Number(i as f64),
                is_null: false,
                coords: None,
                consolidated: false,
                calculated: false,
                rule_derived: false,
                picklist: None,
                format_string: "".into(),
                hidden: false,
                restricted: false,
                annotated: false,
            })
            .collect()
    }

    /// A stored cellset is counted as what its cells take by column, and
    /// counted again when its cells are given what the query left out.
    #[test]
    fn a_stored_cellset_is_counted() {
        let with_coords: Cells = cells(1000)
            .iter()
            .map(|mut c| {
                c.coords = Some(vec![1, 2, 3].into());
                c
            })
            .collect();
        let store = CellsetStore::new(Duration::from_secs(60), 100, 0);
        let cs = store.insert("u", None, "C".into(), Vec::new(), with_coords, None, false);
        // A numeric cell of three coordinates: 21 bytes.
        assert!(cs.bytes() <= 1000 * 21 + 64, "{}", cs.bytes());
        assert_eq!(store.bytes(), cs.bytes());
        assert_eq!(cs.cells.read().view(5).unwrap().formatted(), "5");
    }

    /// The oldest cellsets go when the store passes its byte budget; the
    /// newest stays even when it is larger than the budget by itself.
    #[test]
    fn oldest_cellsets_make_room() {
        let one = size_of_result(&[], &cells(1000));
        let store = CellsetStore::new(Duration::from_secs(60), 100, one * 3 + one / 2);
        let ids: Vec<String> = (0..5)
            .map(|_| store.insert("u", None, "C".into(), Vec::new(), cells(1000), None, false).id.clone())
            .collect();
        assert_eq!(store.bytes(), one * 3);
        assert!(store.get(&ids[0], "u").is_none() && store.get(&ids[1], "u").is_none());
        assert!(ids[2..].iter().all(|id| store.get(id, "u").is_some()));
        let large = store.insert("u", None, "C".into(), Vec::new(), cells(10_000), None, false);
        assert_eq!(store.bytes(), large.bytes());
        assert!(store.get(&large.id, "u").is_some());
        // No budget: nothing goes.
        let store = CellsetStore::new(Duration::from_secs(60), 100, 0);
        for _ in 0..5 {
            store.insert("u", None, "C".into(), Vec::new(), cells(1000), None, false);
        }
        assert_eq!(store.bytes(), one * 5);
    }

    /// The oldest kept goes first, at the most cellsets and past the byte
    /// budget, whatever was deleted in between; a deleted cellset no longer
    /// counts against the budget.
    #[test]
    fn the_oldest_kept_goes_first_after_deletes() {
        let one = size_of_result(&[], &cells(10));
        let put =
            |store: &CellsetStore| store.insert("u", None, "C".into(), Vec::new(), cells(10), None, false).id.clone();
        let store = CellsetStore::new(Duration::from_secs(60), 3, 0);
        let (a, b, c) = (put(&store), put(&store), put(&store));
        assert!(store.remove(&a) && !store.remove(&a));
        let d = put(&store);
        assert!([&b, &c, &d].iter().all(|id| store.get(id, "u").is_some()));
        let e = put(&store);
        assert!(store.get(&b, "u").is_none());
        assert!([&c, &d, &e].iter().all(|id| store.get(id, "u").is_some()));
        assert_eq!(store.bytes(), one * 3);
        let store = CellsetStore::new(Duration::from_secs(60), 100, one * 2 + one / 2);
        let (a, b) = (put(&store), put(&store));
        store.remove(&a);
        let c = put(&store);
        assert!(store.get(&b, "u").is_some() && store.get(&c, "u").is_some());
        let d = put(&store);
        assert!(store.get(&b, "u").is_none());
        assert!(store.get(&c, "u").is_some() && store.get(&d, "u").is_some());
        assert_eq!(store.bytes(), one * 2);
    }
}
