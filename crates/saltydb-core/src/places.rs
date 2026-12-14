//! Places of cells of one cube, one after another in one block of ids
//! (`width` a place): what a read of many cells asks another node for, and
//! the leaves it answers with, without a heap block a cell on either end.

use serde::{Deserialize, Serialize};

use crate::dimension::ElementId;
use crate::error::{Error, Result};

#[cfg(test)]
thread_local! {
    /// Places of one cell made on this thread (the tests: reads that make
    /// none).
    pub(crate) static ONES_MADE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The places of cells of one cube, `width` ids each.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Raw")]
pub struct Places {
    width: u32,
    ids: Vec<ElementId>,
}

/// The form on the wire, checked before it is taken as [`Places`].
#[derive(Deserialize)]
struct Raw {
    width: u32,
    ids: Vec<ElementId>,
}

impl TryFrom<Raw> for Places {
    type Error = Error;
    fn try_from(r: Raw) -> Result<Places> {
        let fits = if r.width == 0 { r.ids.is_empty() } else { r.ids.len().is_multiple_of(r.width as usize) };
        if !fits {
            return Err(Error::Remote("places of cells cut short".into()));
        }
        Ok(Places { width: r.width, ids: r.ids })
    }
}

impl Places {
    /// No place yet, of `width` ids each, room made for `cells`.
    pub fn with_capacity(width: usize, cells: usize) -> Places {
        Places { width: width as u32, ids: Vec::with_capacity(width * cells) }
    }

    /// The place of one cell.
    pub fn one(place: &[ElementId]) -> Places {
        #[cfg(test)]
        ONES_MADE.with(|n| n.set(n.get() + 1));
        Places { width: place.len() as u32, ids: place.to_vec() }
    }

    /// The places given, all of one width.
    pub fn of<R: AsRef<[ElementId]>>(rows: &[R]) -> Result<Places> {
        let width = rows.first().map_or(0, |r| r.as_ref().len());
        let mut out = Places::with_capacity(width, rows.len());
        for r in rows {
            out.push(r.as_ref())?;
        }
        Ok(out)
    }

    /// One place more, as wide as the others.
    pub fn push(&mut self, place: &[ElementId]) -> Result<()> {
        if self.ids.is_empty() && self.width == 0 {
            self.width = place.len() as u32;
        }
        if place.len() != self.width as usize {
            return Err(Error::invalid("cells of one read have different numbers of coordinates"));
        }
        if self.width == 0 {
            return Err(Error::invalid("a cell names no coordinates"));
        }
        self.ids.extend_from_slice(place);
        Ok(())
    }

    /// Ids a place.
    pub fn width(&self) -> usize {
        self.width as usize
    }

    /// How many places.
    pub fn len(&self) -> usize {
        self.ids.len().checked_div(self.width as usize).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// The places, in order.
    pub fn rows(&self) -> std::slice::ChunksExact<'_, ElementId> {
        self.ids.chunks_exact((self.width as usize).max(1))
    }

    /// The places, borrowed.
    pub fn refs(&self) -> Vec<&[ElementId]> {
        self.rows().collect()
    }
}

/// Stored leaves beneath a cell: their places and their numbers, in one
/// order.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawLeaves")]
pub struct LeafCells {
    places: Places,
    values: Vec<f64>,
}

#[derive(Deserialize)]
struct RawLeaves {
    places: Places,
    values: Vec<f64>,
}

impl TryFrom<RawLeaves> for LeafCells {
    type Error = Error;
    fn try_from(r: RawLeaves) -> Result<LeafCells> {
        if r.places.len() != r.values.len() {
            return Err(Error::Remote("leaves cut short".into()));
        }
        Ok(LeafCells { places: r.places, values: r.values })
    }
}

impl LeafCells {
    /// Leaves of `width` ids each.
    pub fn of(leaves: &[(Vec<ElementId>, f64)], width: usize) -> Result<LeafCells> {
        let mut places = Places::with_capacity(width, leaves.len());
        places.width = width as u32;
        let mut values = Vec::with_capacity(leaves.len());
        for (k, v) in leaves {
            if k.len() != width {
                return Err(Error::WrongArity { expected: width, got: k.len() });
            }
            places.ids.extend_from_slice(k);
            values.push(*v);
        }
        Ok(LeafCells { places, values })
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Each leaf's place and number.
    pub fn iter(&self) -> impl Iterator<Item = (&[ElementId], f64)> {
        self.places.rows().zip(self.values.iter().copied())
    }

    /// The leaves as owned places and numbers (what spreading works on).
    pub fn into_pairs(self) -> Vec<(Vec<ElementId>, f64)> {
        self.iter().map(|(k, v)| (k.to_vec(), v)).collect()
    }

    /// [`Self::into_pairs`] of leaves another node answered with, for a
    /// cube of `width` dimensions: places of another width are refused by
    /// the node that asked (they were taken as they came, and spread over
    /// as cells of the cube).
    pub fn into_pairs_of(self, width: usize) -> Result<Vec<(Vec<ElementId>, f64)>> {
        if !self.is_empty() && self.places.width() != width {
            return Err(Error::Remote(format!(
                "leaves of {} coordinates answered for a cube of {width} dimensions",
                self.places.width()
            )));
        }
        Ok(self.into_pairs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_are_one_block_of_one_width() {
        let p = Places::of(&[vec![1, 2, 3], vec![4, 5, 6]]).unwrap();
        assert_eq!((p.width(), p.len()), (3, 2));
        assert_eq!(p.refs(), vec![&[1, 2, 3][..], &[4, 5, 6][..]]);
        assert!(Places::of(&[vec![1], vec![1, 2]]).is_err());
        assert!(Places::of(&[Vec::<ElementId>::new()]).is_err());
        let none = Places::of::<Vec<ElementId>>(&[]).unwrap();
        assert!(none.is_empty() && none.rows().next().is_none());
    }

    #[test]
    fn places_from_another_node_are_checked() {
        let back: Places = serde_json::from_str(r#"{"width":2,"ids":[1,2,3,4]}"#).unwrap();
        assert_eq!(back.len(), 2);
        assert!(serde_json::from_str::<Places>(r#"{"width":4,"ids":[1,2,3,4,5,6]}"#).is_err());
        assert!(serde_json::from_str::<Places>(r#"{"width":0,"ids":[1]}"#).is_err());
        let leaves = vec![(vec![1, 2], 1.5), (vec![3, 4], -2.0)];
        let l = LeafCells::of(&leaves, 2).unwrap();
        let text = serde_json::to_string(&l).unwrap();
        let back: LeafCells = serde_json::from_str(&text).unwrap();
        assert_eq!(back.into_pairs(), leaves);
        assert!(LeafCells::of(&leaves, 3).is_err());
        assert!(serde_json::from_str::<LeafCells>(r#"{"places":{"width":2,"ids":[1,2]},"values":[1.0,2.0]}"#).is_err());
    }

    /// Regression (security L13): leaves another node answered with were
    /// taken at whatever width they came. The node that asked refuses
    /// those that are not as wide as its cube; none at all are none of any
    /// width.
    #[test]
    fn leaves_of_another_width_than_the_cube_are_refused() {
        let wide = r#"{"places":{"width":1,"ids":[1,2]},"values":[1.0,2.0]}"#;
        let leaves = || serde_json::from_str::<LeafCells>(wide).unwrap();
        assert_eq!(leaves().into_pairs_of(1).unwrap(), vec![(vec![1], 1.0), (vec![2], 2.0)]);
        let refused = leaves().into_pairs_of(2).unwrap_err().to_string();
        assert!(refused.contains("leaves of 1 coordinates answered for a cube of 2 dimensions"), "{refused}");
        assert!(LeafCells::default().into_pairs_of(2).unwrap().is_empty());
    }
}
