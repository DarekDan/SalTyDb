//! What a store's cells would take under another order of its positions:
//! the advice an operator asks for before laying a cube's dimensions out
//! anew (never acted on here: a cube of tens of gigabytes is not rebuilt
//! behind anyone's back).
//!
//! Keys are packed with the last position most significant, in blocks of
//! 128 as offsets from the block's first key, and values in blocks of 128
//! in key order. So the order decides how wide a block's offsets are (the
//! positions that vary fastest below the highest one that varies in the
//! block) and how alike a block's values are (a measure most significant
//! keeps each block to one measure).

use super::*;

/// The bytes a cell takes under an order of the positions (see
/// [`CellStore::order_estimates`]).
#[derive(Debug, Clone, PartialEq)]
pub struct OrderEstimate {
    /// The positions from least significant to most: `order[0]` varies
    /// fastest in key order.
    pub order: Vec<usize>,
    /// Keys and values, bytes a cell.
    pub keys: f64,
    pub values: f64,
}

impl OrderEstimate {
    pub fn bytes(&self) -> f64 {
        self.keys + self.values
    }
}

impl CellStore {
    /// The bytes a cell's key and value would take with the positions
    /// packed in each of `orders` (as the store packs its own: under its
    /// element order, the fields as wide as they are), worked out on at most
    /// `most` of the cells, taken evenly. A sample of every `k`th cell has
    /// gaps between keys `k` times as wide, about `log2(k)` bits more an
    /// offset in any order: taken off again, so estimates of a sample are
    /// of the whole. `None` for wide keys.
    pub fn order_estimates(&self, orders: &[Vec<usize>], most: usize) -> Option<Vec<OrderEstimate>> {
        let codec = self.codec.as_ref()?;
        let arity = self.arity;
        let stride = self.numeric.div_ceil(most.max(1)).max(1);
        // The cells as stored fields (ordinals under the element order).
        let mut fields: Vec<ElementId> = Vec::with_capacity(self.numeric.min(most) * arity + arity);
        let mut values: Vec<f64> = Vec::with_capacity(self.numeric.min(most) + 1);
        let mut seen = 0usize;
        self.for_each_number(|ids, v| {
            if seen.is_multiple_of(stride) {
                for (p, &id) in ids.iter().enumerate() {
                    fields.push(codec.layout.as_ref().map_or(id, |l| l.ord_of(p, id)));
                }
                values.push(v);
            }
            seen += 1;
        });
        let n = values.len();
        let mut out = Vec::with_capacity(orders.len());
        for order in orders {
            if order.len() != arity || (0..arity).any(|p| !order.contains(&p)) {
                return None;
            }
            let mut shift = 0u32;
            let mut shifts = vec![0u32; arity];
            for &p in order {
                shifts[p] = shift;
                shift += u32::from(codec.bits[p]);
            }
            let mut cells: Vec<(u128, f64)> = (0..n)
                .map(|i| {
                    let key = (0..arity).fold(0u128, |k, p| k | (u128::from(fields[i * arity + p]) << shifts[p]));
                    (key, values[i])
                })
                .collect();
            cells.sort_unstable_by_key(|(k, _)| *k);
            let keys = PackedKeys::from_sorted(cells.iter().map(|(k, _)| *k));
            let packed = PackedValues::from_vec(cells.iter().map(|(_, v)| *v).collect());
            let per = |b: usize| if n == 0 { 0.0 } else { b as f64 / n as f64 };
            // (The offsets a sample adds, at most what the offsets take.)
            let sampled = (stride as f64).log2() / 8.0;
            let offsets = per(keys.words.len() * 8);
            out.push(OrderEstimate {
                order: order.clone(),
                keys: per(keys.bytes()) - sampled.min(offsets),
                values: per(packed.bytes()),
            });
        }
        Some(out)
    }
}
