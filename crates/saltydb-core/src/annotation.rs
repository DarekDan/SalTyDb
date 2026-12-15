//! Cell annotations: notes users attach to a cell of a cube.
//!
//! An annotation belongs to one cell (one element per dimension of the
//! cube, consolidated or not). It is part of the catalog: logged,
//! checkpointed and replicated like views and subsets, and removed with
//! its cube.

use std::sync::Arc;

use indexmap::IndexMap;
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::{Deserialize, Serialize};

use crate::dimension::ElementId;
use crate::name::NameKey;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Annotation {
    pub id: String,
    pub cube: String,
    /// The annotated cell: one element per dimension of the cube.
    pub coords: Vec<ElementId>,
    pub text: String,
    pub creator: String,
    /// Milliseconds since the Unix epoch.
    pub created_ms: u64,
    #[serde(deserialize_with = "crate::stored::required")]
    pub updated_by: Option<String>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub updated_ms: Option<u64>,
    /// Further properties a client stored with the annotation: name and
    /// JSON value.
    pub extra: Vec<(String, String)>,
}

/// The annotations of a database, with the annotated cells per cube.
#[derive(Debug, Clone, Default)]
pub struct Annotations {
    by_id: IndexMap<String, Arc<Annotation>, FxBuildHasher>,
    /// Per cube: how many annotations each annotated cell has.
    cells: FxHashMap<NameKey, FxHashMap<Vec<ElementId>, u32>>,
}

impl Annotations {
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&Arc<Annotation>> {
        self.by_id.get(id)
    }

    /// In creation order.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<Annotation>> {
        self.by_id.values()
    }

    /// Whether a cube has any annotation at all.
    pub fn any_in(&self, cube: &str) -> bool {
        self.cells.get(&NameKey::new(cube)).is_some_and(|c| !c.is_empty())
    }

    /// Whether a cell of `cube` is annotated, for many cells: the cube is
    /// looked up once (`None`: none of its cells is).
    pub fn annotated_in<'a>(&'a self, cube: &str) -> Option<impl Fn(&[ElementId]) -> bool + 'a> {
        let cells = self.cells.get(&NameKey::new(cube)).filter(|c| !c.is_empty())?;
        Some(move |coords: &[ElementId]| cells.contains_key(coords))
    }

    pub fn annotated(&self, cube: &str, coords: &[ElementId]) -> bool {
        self.cells.get(&NameKey::new(cube)).is_some_and(|c| c.contains_key(coords))
    }

    /// Adds an annotation, or replaces the one of the same id.
    pub(crate) fn set(&mut self, a: Annotation) {
        self.remove(&a.id);
        *self.cells.entry(NameKey::new(&a.cube)).or_default().entry(a.coords.clone()).or_insert(0) += 1;
        self.by_id.insert(a.id.clone(), Arc::new(a));
    }

    pub(crate) fn remove(&mut self, id: &str) -> Option<Arc<Annotation>> {
        let a = self.by_id.shift_remove(id)?;
        let key = NameKey::new(&a.cube);
        if let Some(cells) = self.cells.get_mut(&key) {
            if let Some(n) = cells.get_mut(&a.coords) {
                *n -= 1;
                if *n == 0 {
                    cells.remove(&a.coords);
                }
            }
            if cells.is_empty() {
                self.cells.remove(&key);
            }
        }
        Some(a)
    }

    /// Drops a deleted cube's annotations.
    pub(crate) fn remove_cube(&mut self, cube: &str) {
        let key = NameKey::new(cube);
        if self.cells.remove(&key).is_some() {
            self.by_id.retain(|_, a| NameKey::new(&a.cube) != key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(id: &str, cube: &str, coords: &[ElementId]) -> Annotation {
        Annotation {
            id: id.into(),
            cube: cube.into(),
            coords: coords.to_vec(),
            text: id.into(),
            creator: "u".into(),
            created_ms: 1,
            updated_by: None,
            updated_ms: None,
            extra: Vec::new(),
        }
    }

    #[test]
    fn cells_follow_their_annotations() {
        let mut all = Annotations::default();
        all.set(note("a", "Sales", &[1, 2]));
        all.set(note("b", "sales", &[1, 2]));
        all.set(note("c", "Other", &[3]));
        assert!(all.annotated("SALES", &[1, 2]));
        assert!(!all.annotated("Sales", &[2, 1]));
        assert!(all.remove("a").is_some());
        assert!(all.annotated("Sales", &[1, 2]));
        // Replacing moves the annotation's cell.
        all.set(note("b", "Sales", &[5, 5]));
        assert!(!all.annotated("Sales", &[1, 2]));
        assert!(all.annotated("Sales", &[5, 5]));
        all.remove_cube("sales");
        assert!(!all.any_in("Sales"));
        assert_eq!(all.len(), 1);
        assert!(all.remove("b").is_none());
    }
}
