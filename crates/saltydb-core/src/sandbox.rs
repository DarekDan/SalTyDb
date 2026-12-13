//! Sandboxes: a user's what-if changes to cells, kept as a layer over the
//! cubes' data.
//!
//! Making a sandbox copies nothing. It holds the cells written into it;
//! a read through it sees those cells over the base data as that data is
//! at the moment of the read (consolidations and rules included), through
//! an overlay cube that shares the base cube's cells. Publishing writes the
//! changed cells to the base data and empties the sandbox.
//!
//! A sandbox belongs to one user, who may share it with others: they read
//! and write the same sandbox. It can be copied to another user.
//!
//! What is written into a sandbox is kept under the sandbox's own lock, not
//! in the model: a write into one changes nothing else, so it takes the
//! database's gate shared, as a cell write does, and the writers of other
//! sandboxes and of the cubes go on meanwhile. (A write into a sandbox was
//! a model change: it took the gate alone and copied the model, and with a
//! fourth of 64 writers writing into sandboxes the database committed 26%
//! fewer changes a second.) The model holds which sandboxes there are, who
//! owns them and whom they are shared with; those change as model changes.

use std::sync::Arc;

use indexmap::IndexMap;
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::{Deserialize, Serialize};

use crate::cube::Cube;
use crate::model::Model;
use crate::name::NameKey;
use crate::ops::CellWrite;

/// Batches of writes kept per cube before they are folded into one.
const MAX_BATCHES: usize = 64;

/// One user's sandbox.
#[derive(Debug, Default)]
pub struct Sandbox {
    pub name: String,
    pub owner: String,
    /// Users the owner shares the sandbox with.
    pub shared_with: Vec<String>,
    /// What was written into it (see the module's notes).
    state: parking_lot::Mutex<State>,
    /// The model as seen through the sandbox, for the base model and the
    /// overlays it was built from.
    seen: Arc<parking_lot::Mutex<Option<Seen>>>,
}

/// What was written into a sandbox. Cheap to copy: the batches are shared.
#[derive(Debug, Clone, Default)]
struct State {
    /// Counts the sandbox's changes (the same on every node of a cluster:
    /// a node that has not applied a change yet shows a lower count).
    revision: u64,
    /// The cells written per cube.
    cubes: IndexMap<NameKey, SandboxCube, FxBuildHasher>,
}

impl Clone for Sandbox {
    /// A copy of the sandbox as it is now, with caches of its own: the
    /// copy is changed apart from the original from here on (a model change
    /// staged on a copy of the model), and an overlay or a view built for
    /// one would be wrong for the other.
    fn clone(&self) -> Sandbox {
        let mut state = self.state.lock().clone();
        for c in state.cubes.values_mut() {
            c.overlay = Arc::default();
        }
        Sandbox {
            name: self.name.clone(),
            owner: self.owner.clone(),
            shared_with: self.shared_with.clone(),
            state: parking_lot::Mutex::new(state),
            seen: Arc::default(),
        }
    }
}

#[derive(Debug)]
struct Seen {
    base_generation: u64,
    overlays: u64,
    model: Arc<Model>,
}

/// The cells written to one cube, in batches as they were written (a later
/// write of a cell wins).
#[derive(Debug, Clone, Default)]
struct SandboxCube {
    cube: String,
    batches: Vec<Arc<Vec<CellWrite>>>,
    /// No cell is in two of the batches: each holds its cells' latest
    /// values (one batch, or the pieces of a checkpoint image).
    distinct: bool,
    /// The overlay built over a base cube. Model snapshots share it: it is
    /// brought up to date by whoever reads through it next.
    overlay: Arc<parking_lot::Mutex<Option<Overlay>>>,
}

#[derive(Debug)]
struct Overlay {
    base: Arc<Cube>,
    base_version: u64,
    /// The cube's rules then: which of the cells written a rule gives (and
    /// are left out) is theirs to say.
    rules: Option<Arc<crate::rules::CubeRules>>,
    /// Batches applied so far.
    applied: usize,
    cube: Arc<Cube>,
    /// Changes whenever the overlay's cells do.
    stamp: u64,
}

/// A sandbox as checkpoints store it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SandboxSnapshot {
    pub name: String,
    pub owner: String,
    pub shared_with: Vec<String>,
    /// The changed cells per cube (each cell once, with its latest value).
    pub cubes: Vec<(String, Vec<CellWrite>)>,
    #[serde(default)]
    pub revision: u64,
}

impl Sandbox {
    pub fn new(owner: &str, name: &str) -> Sandbox {
        Sandbox { name: name.to_string(), owner: owner.to_string(), ..Default::default() }
    }

    /// Whether `user` may read and write the sandbox.
    pub fn open_to(&self, user: &str) -> bool {
        let key = NameKey::new(user);
        NameKey::new(&self.owner) == key || self.shared_with.iter().any(|u| NameKey::new(u) == key)
    }

    /// Counts the sandbox's changes.
    pub fn revision(&self) -> u64 {
        self.state.lock().revision
    }

    pub(crate) fn set_revision(&mut self, revision: u64) {
        self.state.get_mut().revision = revision;
    }

    /// What was written so far (the lock is held only to copy it).
    fn contents(&self) -> State {
        self.state.lock().clone()
    }

    /// The number of changed cells (a cell written twice counts once).
    pub fn changed_cells(&self) -> usize {
        // (Counted where the cells lie: a copy of every cell of every cube
        // was made to count them, for each sandbox a list showed.)
        self.contents()
            .cubes
            .values()
            .map(|c| match c.batches.as_slice() {
                [] => 0,
                batches => {
                    let distinct: rustc_hash::FxHashSet<&[crate::dimension::ElementId]> =
                        batches.iter().flat_map(|b| b.iter()).map(|w| w.coords.as_slice()).collect();
                    distinct.len()
                }
            })
            .sum()
    }

    /// The changed cells per cube: each cell once, with its latest value,
    /// in the order the cells were first written.
    pub fn changes(&self) -> Vec<(String, Vec<CellWrite>)> {
        Self::changes_in(&self.contents())
    }

    fn changes_in(state: &State) -> Vec<(String, Vec<CellWrite>)> {
        state.cubes.values().map(|c| (c.cube.clone(), c.latest())).filter(|(_, cells)| !cells.is_empty()).collect()
    }

    /// `changes`, a cube at a time.
    pub(crate) fn each_cube_changes(
        &self,
        mut each: impl FnMut(&str, &[CellWrite]) -> crate::Result<()>,
    ) -> crate::Result<()> {
        for c in self.contents().cubes.values() {
            // Batches no cell is in twice are given as they are (a list of
            // the latest of every cell was made for every cube at every
            // checkpoint: memory audit 18).
            if c.distinct || c.batches.len() == 1 {
                for cells in c.batches.iter().filter(|b| !b.is_empty()) {
                    each(&c.cube, cells)?;
                }
                continue;
            }
            let cells = c.latest();
            if !cells.is_empty() {
                each(&c.cube, &cells)?;
            }
        }
        Ok(())
    }

    pub fn snapshot(&self) -> SandboxSnapshot {
        let state = self.contents();
        SandboxSnapshot {
            name: self.name.clone(),
            owner: self.owner.clone(),
            shared_with: self.shared_with.clone(),
            cubes: Self::changes_in(&state),
            revision: state.revision,
        }
    }

    pub fn restore(s: SandboxSnapshot) -> Sandbox {
        let mut sandbox = Sandbox { name: s.name, owner: s.owner, shared_with: s.shared_with, ..Default::default() };
        for (cube, cells) in s.cubes {
            sandbox.write(&cube, cells);
        }
        sandbox.set_revision(s.revision);
        sandbox
    }

    /// A copy for another user (or under another name): the same changes,
    /// shared with nobody.
    pub(crate) fn copy_for(&self, owner: &str, name: &str) -> Sandbox {
        let copy = Sandbox::new(owner, name);
        for (cube, cells) in self.changes() {
            copy.write(&cube, cells);
        }
        copy
    }

    /// Writes cells into the sandbox, in place (readers that copied what
    /// was written before go on with that).
    pub(crate) fn write(&self, cube: &str, cells: Vec<CellWrite>) {
        self.writer().write(cube, cells);
    }

    /// Writes cells none of which the sandbox holds for the cube yet (the
    /// pieces of a checkpoint image: each cell once).
    pub(crate) fn write_distinct(&self, cube: &str, cells: Vec<CellWrite>) {
        self.writer().put(cube, cells, true);
    }

    /// The sandbox held for writes: its writers take turns, so what they
    /// log is written in the order it was logged in.
    pub(crate) fn writer(&self) -> Writer<'_> {
        Writer(self.state.lock())
    }

    /// Whether the sandbox holds changes to a cube.
    pub(crate) fn has_cube(&self, cube: &str) -> bool {
        self.state.lock().cubes.contains_key(&NameKey::new(cube))
    }

    /// Forgets every change.
    pub(crate) fn discard(&mut self) {
        let state = self.state.get_mut();
        state.revision += 1;
        state.cubes.clear();
        self.seen = Arc::default();
    }

    /// Forgets the changes to a cube (the cube is gone).
    pub(crate) fn forget_cube(&mut self, cube: &str) {
        self.state.get_mut().cubes.shift_remove(&NameKey::new(cube));
    }

    /// The names of the cubes the sandbox has changed.
    pub fn cubes(&self) -> Vec<String> {
        self.state.lock().cubes.values().map(|c| c.cube.clone()).collect()
    }

    /// The model as seen through the sandbox: the cubes it has changed are
    /// overlays over the model's cubes; everything else is the model's.
    /// Changes that no longer fit the cube (an element was deleted, a rule
    /// now calculates the cell) are left out.
    pub fn view(&self, model: &Arc<Model>) -> Arc<Model> {
        // (The overlays are brought up to date without the sandbox's lock:
        // its writers do not wait for a reader's overlay.)
        let state = self.contents();
        if state.cubes.is_empty() {
            return model.clone();
        }
        let mut overlays = Vec::with_capacity(state.cubes.len());
        let mut stamp = 0u64;
        for (key, changed) in &state.cubes {
            let Some(base) = model.cubes.get(key) else { continue };
            let (cube, s) = changed.overlay_over(base, model);
            stamp = stamp.max(s);
            overlays.push((key.clone(), cube));
        }
        let mut seen = self.seen.lock();
        if let Some(s) = seen.as_ref() {
            if s.base_generation == model.generation && s.overlays == stamp {
                return s.model.clone();
            }
        }
        let mut m = (**model).clone();
        m.generation = crate::database::scratch_generation();
        for (key, cube) in overlays {
            m.cubes.insert(key, cube);
        }
        let m = Arc::new(m);
        *seen = Some(Seen { base_generation: model.generation, overlays: stamp, model: m.clone() });
        m
    }
}

/// A sandbox held for writes (see [`Sandbox::writer`]).
pub(crate) struct Writer<'a>(parking_lot::MutexGuard<'a, State>);

impl Writer<'_> {
    pub(crate) fn write(&mut self, cube: &str, cells: Vec<CellWrite>) {
        self.put(cube, cells, false);
    }

    /// `write`; `distinct`: no cell of `cells` is in the cube's batches.
    fn put(&mut self, cube: &str, cells: Vec<CellWrite>, distinct: bool) {
        let state = &mut *self.0;
        state.revision += 1;
        if cells.is_empty() {
            return;
        }
        let entry = state
            .cubes
            .entry(NameKey::new(cube))
            .or_insert_with(|| SandboxCube { cube: cube.to_string(), ..Default::default() });
        entry.distinct = distinct && (entry.distinct || entry.batches.is_empty());
        entry.batches.push(Arc::new(cells));
        if entry.batches.len() > MAX_BATCHES {
            // One batch with every cell once; the overlay starts over.
            *entry = SandboxCube {
                cube: entry.cube.clone(),
                batches: vec![Arc::new(entry.latest())],
                distinct: true,
                ..Default::default()
            };
        }
    }
}

impl SandboxCube {
    fn latest(&self) -> Vec<CellWrite> {
        let mut at: FxHashMap<&[crate::dimension::ElementId], usize> = FxHashMap::default();
        let mut out: Vec<CellWrite> = Vec::new();
        for w in self.batches.iter().flat_map(|b| b.iter()) {
            match at.get(w.coords.as_slice()) {
                Some(i) => out[*i].value = w.value.clone(),
                None => {
                    at.insert(w.coords.as_slice(), out.len());
                    out.push(w.clone());
                }
            }
        }
        out
    }

    /// The overlay over `base` with every batch applied, and its stamp.
    fn overlay_over(&self, base: &Arc<Cube>, model: &Model) -> (Arc<Cube>, u64) {
        let mut slot = self.overlay.lock();
        let rules = model.cube_rules(base).cloned();
        let current = slot.as_ref().is_some_and(|o| {
            let same_rules = match (&o.rules, &rules) {
                (Some(then), Some(now)) => Arc::ptr_eq(then, now),
                (None, None) => true,
                _ => false,
            };
            same_rules
                && Arc::ptr_eq(&o.base, base)
                && o.base_version == base.data_version()
                && o.applied <= self.batches.len()
        });
        if !current {
            // The base changed (or this is the first read): a fresh overlay.
            let (cube, base_version) = Cube::frozen_private_copy(base);
            *slot = Some(Overlay {
                base: base.clone(),
                base_version,
                rules,
                applied: 0,
                cube: Arc::new(cube),
                stamp: crate::database::scratch_generation(),
            });
        }
        let overlay = slot.as_mut().expect("overlay set above");
        if overlay.applied < self.batches.len() {
            // Readers of the overlay as it is may be in the middle of a
            // query: the new writes go into a fork of it, which the next
            // readers get (a fresh overlay no one has read yet is written
            // as it is).
            if current {
                overlay.cube = Arc::new(overlay.cube.private_fork());
            }
            for batch in &self.batches[overlay.applied..] {
                crate::database::apply_valid_writes(model, base, &overlay.cube, batch);
            }
            overlay.applied = self.batches.len();
            overlay.stamp = crate::database::scratch_generation();
        }
        (overlay.cube.clone(), overlay.stamp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::CellValue;

    fn w(coords: &[u32], v: f64) -> CellWrite {
        CellWrite {
            coords: coords.iter().map(|c| crate::dimension::ElementId::from(*c)).collect(),
            value: CellValue::Number(v),
        }
    }

    #[test]
    fn a_later_write_of_a_cell_wins() {
        let s = Sandbox::new("ann", "plan");
        s.write("c", vec![w(&[1, 2], 1.0), w(&[1, 3], 2.0)]);
        s.write("c", vec![w(&[1, 2], 5.0)]);
        let changes = s.changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].1, vec![w(&[1, 2], 5.0), w(&[1, 3], 2.0)]);
        assert_eq!(s.changed_cells(), 2);
    }

    #[test]
    fn many_batches_fold_into_one() {
        let s = Sandbox::new("ann", "plan");
        for i in 0..200 {
            s.write("c", vec![w(&[1, i % 7], f64::from(i))]);
        }
        assert!(s.state.lock().cubes[&NameKey::new("c")].batches.len() <= MAX_BATCHES + 1);
        assert_eq!(s.changed_cells(), 7);
        let back = Sandbox::restore(s.snapshot());
        assert_eq!(back.changes(), s.changes());
    }

    #[test]
    fn shared_users_may_use_it() {
        let mut s = Sandbox::new("Ann", "plan");
        s.shared_with.push("bob".into());
        assert!(s.open_to("ann") && s.open_to("BOB") && !s.open_to("cy"));
        let copy = s.copy_for("cy", "plan");
        assert!(copy.open_to("cy") && !copy.open_to("bob"));
    }
}
