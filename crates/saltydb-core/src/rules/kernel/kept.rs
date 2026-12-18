//! What the rule kernels of a cube leave with it for the next ones (see
//! `KeptCells`).

use super::*;

/// The rule cells and totals the kernels of a cube remembered, left with
/// the cube (`Cube::with_kernel_cells`) for the next ones, with the
/// snapshot read, what its rules read and their structure: a query asking
/// for a balance rolled forward year by year consolidates each year on its
/// own, and each kernel worked the years before it out again (14
/// consolidations of a depreciation schedule took 3 s where all of them at
/// once take 0.3 s). Only for cubes read at a snapshot: their cells cannot
/// change under the key. Every kernel adds what it worked out, and every
/// later one reads all of it (the threads of a consolidation each worked
/// out their part, and only the last one's was kept: a schedule by year
/// after its total took 0.46 s, the source 0.05).
pub(in crate::rules) struct KeptCells {
    pub(in crate::rules) key: (u64, u64, u64),
    pub(in crate::rules) memo: Shards,
    pub(in crate::rules) sums: Shards,
    pub(in crate::rules) len: std::sync::atomic::AtomicUsize,
    /// The cells of chained statements (see `Kernel::chain`), kept when
    /// the others are started afresh.
    pub(in crate::rules) chain: Arc<Shards>,
    pub(in crate::rules) chain_len: Arc<std::sync::atomic::AtomicUsize>,
}

/// The cells rule kernels left with a cube (see `Cube::with_kernel_cells`):
/// the bytes they hold, for cells of `arity` elements.
pub(crate) fn kept_cells_bytes(slot: &Option<Box<dyn std::any::Any + Send>>, arity: usize) -> usize {
    slot.as_ref().and_then(|c| c.downcast_ref::<Arc<KeptCells>>()).map_or(0, |k| {
        let held = |s: &Shards| s.0.iter().map(|m| m.read().bytes(arity)).sum::<usize>();
        std::mem::size_of::<KeptCells>() + held(&k.memo) + held(&k.sums) + held(&k.chain)
    })
}

/// The rule cells (not totals, nor cells of chains) the kernels of a cube
/// left with it (measurements and tests).
#[doc(hidden)]
pub fn kernel_kept_cells(cube: &Cube) -> usize {
    cube.with_kernel_cells(|slot| {
        slot.as_ref()
            .and_then(|c| c.downcast_ref::<Arc<KeptCells>>())
            .map_or(0, |k| k.memo.0.iter().map(|m| m.read().len()).sum())
    })
}

/// A map read and added to by several threads, in parts by hash.
pub(in crate::rules) struct Shards(pub(in crate::rules) [RwLock<CellMap<f64>>; KEPT_SHARDS]);

pub(in crate::rules) const KEPT_SHARDS: usize = 16;

impl Shards {
    pub(in crate::rules) fn new() -> Self {
        Shards(std::array::from_fn(|_| RwLock::new(CellMap::default())))
    }

    pub(in crate::rules) fn shard(k: &CellKey) -> usize {
        let mut h = rustc_hash::FxHasher::default();
        std::hash::Hash::hash(k, &mut h);
        (std::hash::Hasher::finish(&h) >> 59) as usize % KEPT_SHARDS
    }

    pub(in crate::rules) fn get(&self, k: &CellKey) -> Option<f64> {
        self.0[Self::shard(k)].read().get(k)
    }

    pub(in crate::rules) fn extend(&self, items: impl IntoIterator<Item = (CellKey, f64)>) {
        let mut parts: [Vec<(CellKey, f64)>; KEPT_SHARDS] = std::array::from_fn(|_| Vec::new());
        for (k, v) in items {
            parts[Self::shard(&k)].push((k, v));
        }
        for (shard, part) in self.0.iter().zip(parts) {
            if !part.is_empty() {
                let mut shard = shard.write();
                for (k, v) in part {
                    shard.insert(k, v);
                }
            }
        }
    }
}

impl KeptCells {
    pub(in crate::rules) fn new(key: (u64, u64, u64)) -> Self {
        KeptCells {
            key,
            memo: Shards::new(),
            sums: Shards::new(),
            len: Default::default(),
            chain: Arc::new(Shards::new()),
            chain_len: Default::default(),
        }
    }

    /// The cells of the same snapshot started afresh: the chained ones stay.
    pub(in crate::rules) fn afresh(&self) -> Self {
        KeptCells { chain: self.chain.clone(), chain_len: self.chain_len.clone(), ..KeptCells::new(self.key) }
    }
}
