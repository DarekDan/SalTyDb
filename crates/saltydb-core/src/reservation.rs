//! Data reservations: a user reserves a slice of a cube (an element or a
//! wildcard per dimension) so that, depending on the cube's
//! `DATARESERVATIONMODE` property, other users cannot write into it, or
//! writes need a reservation, as on the reference server.

use serde::{Deserialize, Serialize};

use std::sync::Arc;

use crate::dimension::Dimension;
use crate::model::Model;
use crate::name::NameKey;
use crate::{CellValue, ElementId};

/// A user's reservation of a slice of a cube.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
    pub cube: String,
    pub user: String,
    /// One element name per cube dimension; empty for any element.
    pub address: Vec<String>,
    /// When it was acquired (seconds since the Unix epoch).
    pub time: u64,
}

/// `DATARESERVATIONMODE` of a cube (`}CubeProperties`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Reservations are kept but not enforced (also the empty default).
    Off,
    /// Writes into another user's reservation are refused.
    Allowed,
    /// Writes need the writer's own reservation; reservations are exclusive.
    Required,
    /// Writes need the writer's own reservation; reservations may overlap.
    RequiredShared,
}

impl Mode {
    pub fn parse(s: &str) -> Mode {
        match s.trim().to_ascii_uppercase().as_str() {
            "ALLOWED" => Mode::Allowed,
            "REQUIRED" => Mode::Required,
            "REQUIREDSHARED" => Mode::RequiredShared,
            _ => Mode::Off,
        }
    }
}

fn same(a: &str, b: &str) -> bool {
    NameKey::new(a) == NameKey::new(b)
}

/// Whether `outer` (empty: any element) is `inner` or one of its ancestors
/// (a consolidation covers the elements beneath it).
fn element_covers(d: &Dimension, outer: &str, inner: &str) -> bool {
    if outer.is_empty() || same(outer, inner) {
        return true;
    }
    let Some(h) = d.default_hierarchy() else { return false };
    match (d.lookup_in(h, outer), d.lookup_in(h, inner)) {
        (Ok(o), Ok(i)) => h.is_ancestor(o, i),
        _ => false,
    }
}

impl Reservation {
    /// Whether two addresses share a cell (`dims`: the cube's dimensions).
    pub fn overlaps(&self, dims: &[Arc<Dimension>], address: &[String]) -> bool {
        self.address
            .iter()
            .zip(address)
            .zip(dims)
            .all(|((a, b), d)| b.is_empty() || element_covers(d, a, b) || element_covers(d, b, a))
    }

    /// Whether this reservation lies within `address`.
    pub fn within(&self, address: &[String]) -> bool {
        self.address.iter().zip(address).all(|(a, b)| b.is_empty() || (!a.is_empty() && same(a, b)))
    }

    /// Whether the reservation covers a cell (element names per dimension).
    pub fn covers(&self, dims: &[Arc<Dimension>], cell: &[&str]) -> bool {
        self.address.iter().zip(cell).zip(dims).all(|((a, c), d)| element_covers(d, a, c))
    }

    pub fn same_address(&self, address: &[String]) -> bool {
        self.address.len() == address.len() && self.address.iter().zip(address).all(|(a, b)| same(a, b))
    }

    /// `time|user|e1|...|en` (the reference server's `CubeDataReservationGet` form).
    pub fn describe(&self, delimiter: &str) -> String {
        let mut parts = vec![timestamp(self.time), self.user.clone()];
        parts.extend(self.address.iter().cloned());
        parts.join(delimiter)
    }
}

/// `yyyymmddhhmmss` (UTC).
pub fn timestamp(secs: u64) -> String {
    crate::time::utc(secs as i64).compact()
}

impl Model {
    /// The cube's reservations, newest first.
    pub fn reservations<'a>(&'a self, cube: &'a str) -> impl Iterator<Item = &'a Reservation> + 'a {
        self.reservations.iter().filter(move |r| same(&r.cube, cube))
    }

    /// The cube's `DATARESERVATIONMODE`.
    pub fn reservation_mode(&self, cube: &str) -> Mode {
        use crate::security::{CUBES, CUBE_PROPERTIES};
        let id = |d: &str, e: &str| -> Option<ElementId> {
            let d = self.dimension(d).ok()?;
            d.default_hierarchy().and_then(|h| d.lookup_in(h, e).ok())
        };
        let Ok(props) = self.cube(CUBE_PROPERTIES) else { return Mode::Off };
        let (Some(c), Some(p)) = (id(CUBES, cube), id(CUBE_PROPERTIES, "DATARESERVATIONMODE")) else {
            return Mode::Off;
        };
        match self.read_cell(props, &[c, p]) {
            Ok(CellValue::String(s)) => Mode::parse(&s),
            _ => Mode::Off,
        }
    }

    /// Why `user` may not write a cell under the cube's reservations: the
    /// reference server's code 238 (a reservation is required) or 239
    /// (another user's reservation), or `None`.
    pub fn reservation_conflict(&self, cube: &str, user: &str, cell: &[&str]) -> Option<&'static str> {
        let mode = self.reservation_mode(cube);
        if mode == Mode::Off {
            return None;
        }
        let Ok(dims) = self.cube(cube).and_then(|c| self.cube_dimensions(c)) else { return None };
        let mut own = false;
        let mut other = false;
        for r in self.reservations(cube).filter(|r| r.covers(&dims, cell)) {
            if same(&r.user, user) {
                own = true;
            } else {
                other = true;
            }
        }
        match mode {
            Mode::Off => None,
            Mode::Allowed => other.then_some("239"),
            Mode::Required | Mode::RequiredShared if !own => Some("238"),
            Mode::Required if other => Some("239"),
            _ => None,
        }
    }

    /// Pre-resolves the cube's active data reservations for `user` so a batch
    /// of cell writes can be checked by `ElementId` without per-cell control
    /// cube reads, dimension lookups, or string hashing. Returns `None` when
    /// `DATARESERVATIONMODE` is `Off` (or `Allowed` with no other user's
    /// reservations).
    pub fn reservation_checker(&self, cube: &str, dims: &[Arc<Dimension>], user: &str) -> Option<ReservationChecker> {
        let mode = self.reservation_mode(cube);
        if mode == Mode::Off {
            return None;
        }
        let user_key = NameKey::new(user);
        let mut entries = Vec::new();
        for r in self.reservations(cube) {
            let own = NameKey::new(&r.user) == user_key;
            if mode == Mode::Allowed && own {
                continue;
            }
            if mode == Mode::RequiredShared && !own {
                continue;
            }
            if r.address.len() != dims.len() {
                continue;
            }
            let mut matchers = Vec::with_capacity(dims.len());
            let mut valid = true;
            for (a, d) in r.address.iter().zip(dims) {
                if a.is_empty() {
                    matchers.push(DimCover::Any);
                    continue;
                }
                if let Some(h) = d.default_hierarchy() {
                    if let Ok(id) = d.lookup_in(h, a) {
                        if h.children(id).is_empty() {
                            matchers.push(DimCover::Exact(id));
                        } else {
                            let mut set = rustc_hash::FxHashSet::default();
                            let mut stack = vec![id];
                            while let Some(cur) = stack.pop() {
                                if set.insert(cur) {
                                    for &(child, _) in h.children(cur) {
                                        stack.push(child);
                                    }
                                }
                            }
                            matchers.push(DimCover::Subtree(set));
                        }
                        continue;
                    }
                }
                if let Some(id) = d.other_leaf(a) {
                    matchers.push(DimCover::Exact(id));
                } else {
                    valid = false;
                    break;
                }
            }
            if valid {
                entries.push((own, matchers));
            }
        }
        if mode == Mode::Allowed && entries.is_empty() {
            return None;
        }
        Some(ReservationChecker { mode, entries })
    }
}

enum DimCover {
    Any,
    Exact(ElementId),
    Subtree(rustc_hash::FxHashSet<ElementId>),
}

impl DimCover {
    #[inline]
    fn covers(&self, id: ElementId) -> bool {
        match self {
            DimCover::Any => true,
            DimCover::Exact(e) => *e == id,
            DimCover::Subtree(s) => s.contains(&id),
        }
    }
}

/// Pre-resolved data reservation checker for a batch of cell writes on one cube.
pub struct ReservationChecker {
    mode: Mode,
    entries: Vec<(bool, Vec<DimCover>)>,
}

impl ReservationChecker {
    #[inline]
    pub fn conflict(&self, coords: &[ElementId]) -> Option<&'static str> {
        let mut own = false;
        let mut other = false;
        for (is_own, matchers) in &self.entries {
            if matchers.len() == coords.len() && matchers.iter().zip(coords).all(|(m, &c)| m.covers(c)) {
                if *is_own {
                    own = true;
                } else {
                    other = true;
                }
                if (self.mode == Mode::Allowed && other)
                    || (self.mode == Mode::RequiredShared && own)
                    || (own && other)
                {
                    break;
                }
            }
        }
        match self.mode {
            Mode::Off => None,
            Mode::Allowed => other.then_some("239"),
            Mode::Required | Mode::RequiredShared if !own => Some("238"),
            Mode::Required if other => Some("239"),
            _ => None,
        }
    }
}
