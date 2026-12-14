//! Dimensions, hierarchies, elements and element attributes.
//!
//! Storage model:
//! * Every dimension owns an *element pool*; each element gets a stable
//!   [`ElementId`] that is never reused. Cube cells are addressed by these ids.
//! * Leaf elements (numeric / string) are shared by all hierarchies of a
//!   dimension, exactly like the reference server: the leaf `Jan` in hierarchy `Period` and in
//!   alternate hierarchy `Quarters` is the same cell coordinate.
//! * Consolidated elements belong to a single hierarchy; two hierarchies may
//!   each own a consolidation with the same name.
//! * As in the reference server, once a dimension has an alternate hierarchy it also gets an
//!   automatically maintained `Leaves` hierarchy holding every leaf.
//! * Attribute values are keyed by element id, so numeric (and string)
//!   attributes can be stored against consolidated elements too.
//!
//! Committed dimensions are immutable (`Arc<Dimension>`); edits operate on a
//! clone inside a transaction, so readers never observe a half-applied change.

use std::sync::Arc;

use indexmap::IndexMap;
use parking_lot::RwLock;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::cow::{PartMap, PartVec};
use crate::name::{validate_name, NameKey, Owner};
use crate::{Error, Result};

pub type ElementId = saltydb_store::ElementId;

/// Name of the automatic all-leaves hierarchy.
pub const LEAVES_HIERARCHY: &str = "Leaves";

fn is_leaves_key(k: &NameKey) -> bool {
    k.as_str() == "leaves"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ElementType {
    Numeric,
    String,
    Consolidated,
}

impl ElementType {
    pub fn is_leaf(self) -> bool {
        !matches!(self, ElementType::Consolidated)
    }

    /// The reference server REST spelling (`Numeric`, `String`, `Consolidated`).
    pub fn as_str(self) -> &'static str {
        match self {
            ElementType::Numeric => "Numeric",
            ElementType::String => "String",
            ElementType::Consolidated => "Consolidated",
        }
    }

    /// The reference server enum value (1, 2, 3).
    pub fn code(self) -> i64 {
        match self {
            ElementType::Numeric => 1,
            ElementType::String => 2,
            ElementType::Consolidated => 3,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "numeric" | "n" | "1" => Some(ElementType::Numeric),
            "string" | "s" | "2" => Some(ElementType::String),
            "consolidated" | "c" | "3" => Some(ElementType::Consolidated),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElementEntry {
    pub name: std::sync::Arc<str>,
    pub etype: ElementType,
    /// Owning hierarchy for consolidated elements; `None` for shared leaves.
    pub hierarchy: Option<Owner>,
    pub alive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttributeKind {
    Numeric,
    String,
    Alias,
}

impl AttributeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AttributeKind::Numeric => "Numeric",
            AttributeKind::String => "String",
            AttributeKind::Alias => "Alias",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "numeric" | "n" => Some(AttributeKind::Numeric),
            "string" | "s" | "text" => Some(AttributeKind::String),
            "alias" | "a" => Some(AttributeKind::Alias),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttributeDef {
    pub name: String,
    pub kind: AttributeKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AttrValue {
    Number(f64),
    Text(String),
}

/// Weighted leaf expansion of an element: `(leaf id, accumulated weight)`,
/// sorted by leaf id. A leaf's own is held in place (a block was allocated
/// and freed for every leaf coordinate asked about: every coordinate of
/// every total of a grid). A consolidation whose leaves all count once, as
/// nearly every one does, holds their ids alone: four bytes a leaf, where
/// a weight beside each took sixteen (for every consolidation, of every
/// hierarchy, the leaves beneath it: the most a large dimension holds).
#[derive(Debug, Clone)]
pub enum LeafWeights {
    /// Of a consolidation with nothing beneath it.
    None,
    /// Of a leaf: itself, once.
    One(ElementId),
    /// Of a consolidation whose leaves all count once: shared with its
    /// hierarchy (and with any consolidation of the dimension over the same
    /// leaves).
    Unit(Arc<[ElementId]>),
    /// Of a consolidation with other weights: likewise shared.
    Weighted(Arc<[(ElementId, f64)]>),
}

impl LeafWeights {
    /// Whether every leaf's weight is 1: the sum of the leaves needs no
    /// multiplying, as nearly every consolidation's. Found when the
    /// leaves are first listed and kept with them until the hierarchy
    /// changes, so no sum looks through the weights to find it out.
    #[inline]
    pub fn unit(&self) -> bool {
        !matches!(self, LeafWeights::Weighted(_))
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            LeafWeights::None => 0,
            LeafWeights::One(_) => 1,
            LeafWeights::Unit(ids) => ids.len(),
            LeafWeights::Weighted(pairs) => pairs.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The leaves with their weights, in order of leaf id.
    #[inline]
    pub fn iter(&self) -> LeafIter<'_> {
        match self {
            LeafWeights::None => LeafIter::Ids([].iter()),
            LeafWeights::One(id) => LeafIter::Ids(std::slice::from_ref(id).iter()),
            LeafWeights::Unit(ids) => LeafIter::Ids(ids.iter()),
            LeafWeights::Weighted(pairs) => LeafIter::Pairs(pairs.iter()),
        }
    }

    /// The leaves alone, in order of leaf id.
    #[inline]
    pub fn ids(&self) -> impl ExactSizeIterator<Item = ElementId> + DoubleEndedIterator + Clone + '_ {
        self.iter().map(|(e, _)| e)
    }

    /// The ids of leaves that all count once, as they are held (`None` for
    /// other weights).
    #[inline]
    pub fn unit_ids(&self) -> Option<&[ElementId]> {
        match self {
            LeafWeights::None => Some(&[]),
            LeafWeights::One(id) => Some(std::slice::from_ref(id)),
            LeafWeights::Unit(ids) => Some(ids),
            LeafWeights::Weighted(_) => None,
        }
    }

    /// The `i`th leaf with its weight.
    #[inline]
    pub fn get(&self, i: usize) -> (ElementId, f64) {
        match self {
            LeafWeights::None => panic!("no leaf {i} of none"),
            LeafWeights::One(id) => {
                assert_eq!(i, 0, "leaf {i} of one");
                (*id, 1.0)
            }
            LeafWeights::Unit(ids) => (ids[i], 1.0),
            LeafWeights::Weighted(pairs) => pairs[i],
        }
    }

    /// Where a leaf is among these (`None`: not one of them).
    #[inline]
    pub fn position(&self, id: ElementId) -> Option<usize> {
        match self {
            LeafWeights::None => None,
            LeafWeights::One(e) => (*e == id).then_some(0),
            LeafWeights::Unit(ids) => ids.binary_search(&id).ok(),
            LeafWeights::Weighted(pairs) => pairs.binary_search_by_key(&id, |(e, _)| *e).ok(),
        }
    }

    /// The weight of a leaf among these (`None`: not one of them).
    #[inline]
    pub fn weight_of(&self, id: ElementId) -> Option<f64> {
        match self {
            LeafWeights::None => None,
            LeafWeights::One(e) => (*e == id).then_some(1.0),
            LeafWeights::Unit(ids) => ids.binary_search(&id).ok().map(|_| 1.0),
            LeafWeights::Weighted(pairs) => pairs.binary_search_by_key(&id, |(e, _)| *e).ok().map(|i| pairs[i].1),
        }
    }

    pub fn to_vec(&self) -> Vec<(ElementId, f64)> {
        self.iter().collect()
    }
}

/// The leaves of a [`LeafWeights`] with their weights.
#[derive(Clone, Debug)]
pub enum LeafIter<'a> {
    Ids(std::slice::Iter<'a, ElementId>),
    Pairs(std::slice::Iter<'a, (ElementId, f64)>),
}

impl Iterator for LeafIter<'_> {
    type Item = (ElementId, f64);
    #[inline]
    fn next(&mut self) -> Option<(ElementId, f64)> {
        match self {
            LeafIter::Ids(it) => it.next().map(|&e| (e, 1.0)),
            LeafIter::Pairs(it) => it.next().copied(),
        }
    }
    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            LeafIter::Ids(it) => it.size_hint(),
            LeafIter::Pairs(it) => it.size_hint(),
        }
    }
}

impl DoubleEndedIterator for LeafIter<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<(ElementId, f64)> {
        match self {
            LeafIter::Ids(it) => it.next_back().map(|&e| (e, 1.0)),
            LeafIter::Pairs(it) => it.next_back().copied(),
        }
    }
}

impl ExactSizeIterator for LeafIter<'_> {}

/// The leaf lists of a dimension's consolidations, each held once: two
/// consolidations over the same leaves (a total of one child, the same
/// rollup in two hierarchies) share one list. Weak, so a list no hierarchy
/// keeps any more goes; a copy of the dimension starts with none.
#[derive(Default)]
struct LeafLists(parking_lot::Mutex<FxHashMap<u64, Vec<WeakList>>>);

enum WeakList {
    Unit(std::sync::Weak<[ElementId]>),
    Weighted(std::sync::Weak<[(ElementId, f64)]>),
}

impl Clone for LeafLists {
    fn clone(&self) -> Self {
        LeafLists::default()
    }
}

impl std::fmt::Debug for LeafLists {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LeafLists")
    }
}

impl LeafLists {
    /// The list of these leaves the dimension holds, or this one, held
    /// from now on.
    fn intern(&self, list: LeafWeights) -> LeafWeights {
        use std::hash::{Hash, Hasher};
        let mut h = rustc_hash::FxHasher::default();
        match &list {
            LeafWeights::Unit(ids) => ids.hash(&mut h),
            LeafWeights::Weighted(pairs) => {
                for (e, w) in pairs.iter() {
                    e.hash(&mut h);
                    w.to_bits().hash(&mut h);
                }
            }
            LeafWeights::None | LeafWeights::One(_) => return list,
        }
        let key = h.finish();
        let mut map = self.0.lock();
        let held = map.entry(key).or_default();
        for w in held.iter() {
            match (w, &list) {
                (WeakList::Unit(w), LeafWeights::Unit(ids)) => {
                    if let Some(found) = w.upgrade().filter(|f| f[..] == ids[..]) {
                        return LeafWeights::Unit(found);
                    }
                }
                (WeakList::Weighted(w), LeafWeights::Weighted(pairs)) => {
                    let same = |f: &[(ElementId, f64)]| {
                        f.len() == pairs.len()
                            && f.iter().zip(pairs.iter()).all(|(a, b)| a.0 == b.0 && a.1.to_bits() == b.1.to_bits())
                    };
                    if let Some(found) = w.upgrade().filter(|f| same(f)) {
                        return LeafWeights::Weighted(found);
                    }
                }
                _ => {}
            }
        }
        held.retain(|w| match w {
            WeakList::Unit(w) => w.strong_count() > 0,
            WeakList::Weighted(w) => w.strong_count() > 0,
        });
        held.push(match &list {
            LeafWeights::Unit(ids) => WeakList::Unit(Arc::downgrade(ids)),
            LeafWeights::Weighted(pairs) => WeakList::Weighted(Arc::downgrade(pairs)),
            LeafWeights::None | LeafWeights::One(_) => unreachable!("returned above"),
        });
        // What no hierarchy holds any more is let go of now and then.
        if map.len() > 1024 && map.len().is_power_of_two() {
            map.retain(|_, held| {
                held.retain(|w| match w {
                    WeakList::Unit(w) => w.strong_count() > 0,
                    WeakList::Weighted(w) => w.strong_count() > 0,
                });
                !held.is_empty()
            });
        }
        list
    }
}

// ---------------------------------------------------------------------------
// Hierarchy
// ---------------------------------------------------------------------------

/// The parents of an element in a hierarchy, held in place up to four (as
/// large as the vector it was, which had its one parent in a block of its
/// own for every element: memory audit 12).
type Parents = smallvec::SmallVec<[ElementId; 4]>;

/// The parents of every element of a hierarchy: the one parent nearly
/// every element has in a table by element id (4 bytes an element of the
/// dimension, in parts shared with the copies of the hierarchy), and the
/// parents of the few with several beside it, in the order they were
/// given. (A map entry per element before, 37 bytes of it: memory audit
/// 12.)
#[derive(Clone, Default, Debug)]
struct ParentTable {
    one: PartVec<ElementId>,
    several: PartMap<ElementId, Parents>,
}

impl ParentTable {
    /// No parent.
    const NONE: ElementId = ElementId::MAX;
    /// Several: see `several`.
    const SEVERAL: ElementId = ElementId::MAX - 1;

    #[inline]
    fn of(&self, id: ElementId) -> &[ElementId] {
        match self.one.get(id as usize) {
            None | Some(&Self::NONE) => &[],
            Some(&Self::SEVERAL) => self.several.get(&id).map(|ps| ps.as_slice()).unwrap_or(&[]),
            Some(p) => std::slice::from_ref(p),
        }
    }

    /// Gives `child` another parent, after those it has.
    fn add(&mut self, child: ElementId, parent: ElementId) {
        while self.one.len() <= child as usize {
            self.one.push(Self::NONE);
        }
        match self.one[child as usize] {
            Self::NONE => *self.one.at_mut(child as usize) = parent,
            Self::SEVERAL => self.several.or_default(child).push(parent),
            first => {
                self.several.insert(child, Parents::from_slice(&[first, parent]));
                *self.one.at_mut(child as usize) = Self::SEVERAL;
            }
        }
    }

    /// Takes `parent` from the parents of `child`.
    fn remove(&mut self, child: ElementId, parent: ElementId) {
        match self.one.get(child as usize).copied() {
            None | Some(Self::NONE) => {}
            Some(Self::SEVERAL) => {
                let Some(ps) = self.several.get_mut(&child) else { return };
                ps.retain(|p| *p != parent);
                if ps.len() <= 1 {
                    let left = ps.first().copied().unwrap_or(Self::NONE);
                    self.several.remove(&child);
                    *self.one.at_mut(child as usize) = left;
                }
            }
            Some(p) if p == parent => *self.one.at_mut(child as usize) = Self::NONE,
            Some(_) => {}
        }
    }

    /// Takes every parent from `child` and gives them.
    fn take(&mut self, child: ElementId) -> Parents {
        match self.one.get(child as usize).copied() {
            None | Some(Self::NONE) => Parents::new(),
            Some(Self::SEVERAL) => {
                *self.one.at_mut(child as usize) = Self::NONE;
                self.several.remove(&child).unwrap_or_default()
            }
            Some(p) => {
                *self.one.at_mut(child as usize) = Self::NONE;
                Parents::from_slice(&[p])
            }
        }
    }
}

pub struct Hierarchy {
    name: String,
    /// Members in hierarchy order; the position is the element `Index`.
    members: Members,
    /// The consolidations of the hierarchy by name. Its leaves are the
    /// dimension's, found by name there and here by membership: each
    /// hierarchy held every leaf it has again, about 30 bytes a leaf a
    /// hierarchy (memory audit 12), the `Leaves` hierarchy every leaf.
    by_name: PartMap<NameKey, ElementId>,
    /// (Each parent's list is shared with the copies of the hierarchy
    /// until it is changed.)
    children: PartMap<ElementId, Arc<Vec<(ElementId, f64)>>>,
    parents: ParentTable,
    /// Public subsets, in creation order.
    subsets: IndexMap<NameKey, Subset, FxBuildHasher>,
    /// Level names by depth (`}HierarchyProperties`); empty for the default
    /// `levelNNN`.
    level_names: Vec<String>,
    /// The default member's name (`}HierarchyProperties`), if set.
    default_member: Option<String>,
    /// Lazily computed leaf expansions. Hierarchies are immutable once
    /// committed, so the cache never needs invalidation; clones start empty.
    leaf_cache: RwLock<FxHashMap<ElementId, LeafWeights>>,
    /// The hierarchy's `Structure`, once worked out (as the leaf cache:
    /// forgotten with every change).
    structure_cache: std::sync::OnceLock<u8>,
    /// The members counted once per path to them (see `instances`).
    instances_cache: std::sync::OnceLock<usize>,
    /// The depth of every member by element id, once a query asked for it
    /// (forgotten with every change, as the caches above).
    depth_cache: std::sync::OnceLock<Arc<Vec<u32>>>,
    /// Every member's first parent and place in the order, by element id
    /// (as the depths: once asked for, until the next change).
    tables_cache: std::sync::OnceLock<Arc<MemberTables>>,
    /// Every member's place in the order, by element id (likewise).
    places_cache: std::sync::OnceLock<Arc<Vec<u32>>>,
    /// The level of every consolidation, once a caller asked for many
    /// (likewise; see `Dimension::levels`).
    levels_cache: std::sync::OnceLock<Arc<LevelTable>>,
    /// What the hierarchy holds, as a number (likewise; see
    /// `Dimension::fingerprint`).
    fingerprint_cache: std::sync::OnceLock<u64>,
}

/// The members of a hierarchy in their order. A copy of a hierarchy shares
/// them: a model change copies every dimension it touches, and one element
/// added to a dimension of 200,000 copied (and hashed again) two lists of
/// that length and every parent's list of children, 2.4 ms. A change
/// copies the order (four bytes a member) and a part of the set.
#[derive(Clone, Default)]
struct Members {
    order: Arc<Vec<ElementId>>,
    /// Which elements are members: a bit by element id, in parts shared
    /// with the copies. (A map entry a member before: memory audit 12.)
    has: PartVec<u64>,
}

impl Members {
    fn len(&self) -> usize {
        self.order.len()
    }

    fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    fn iter(&self) -> std::slice::Iter<'_, ElementId> {
        self.order.iter()
    }

    fn get_index(&self, at: usize) -> Option<&ElementId> {
        self.order.get(at)
    }

    #[inline]
    fn contains(&self, id: &ElementId) -> bool {
        self.has.get(*id as usize / 64).is_some_and(|word| word >> (id % 64) & 1 == 1)
    }

    /// Adds a member at the end (one there already stays where it is).
    fn insert(&mut self, id: ElementId) {
        if !self.contains(&id) {
            while self.has.len() <= id as usize / 64 {
                self.has.push(0);
            }
            *self.has.at_mut(id as usize / 64) |= 1 << (id % 64);
            Arc::make_mut(&mut self.order).push(id);
        }
    }

    /// Takes a member out; those after it move up.
    fn shift_remove(&mut self, id: &ElementId) {
        if self.contains(id) {
            *self.has.at_mut(*id as usize / 64) &= !(1 << (id % 64));
            let order = Arc::make_mut(&mut self.order);
            if let Some(at) = order.iter().position(|m| m == id) {
                order.remove(at);
            }
        }
    }
}

impl FromIterator<ElementId> for Members {
    fn from_iter<I: IntoIterator<Item = ElementId>>(ids: I) -> Self {
        let mut members = Members::default();
        for id in ids {
            members.insert(id);
        }
        members
    }
}

/// A hierarchy's members by element id: what an axis asks of every member
/// it shows, read from a table where the hierarchy's maps (as large as the
/// hierarchy) cost a search each.
#[derive(Debug)]
pub struct MemberTables {
    /// The first parent (`ElementId::MAX`: none, or no member): the one an
    /// element is first met under, walking the hierarchy depth first from
    /// its roots in order. (Not the first of its parents as listed: a product
    /// in its family and under a later root of new launches, listed under the
    /// later root first, is its family's on the reference server.)
    parent: Vec<ElementId>,
    /// The depth (root = 0) of that first occurrence (`u32::MAX`: none).
    depth: Vec<u32>,
    /// No member has two parents: the first parents are all of them.
    single: bool,
    /// The place (from 1) where an element is first met walking the
    /// hierarchy depth first from its roots, a member under each of its
    /// parents (0: no member): its ordinal on the reference server.
    ordinal: Vec<u64>,
    /// Where no member has two parents: each member's place in the walk
    /// (`u32::MAX`: none) and the members under it, itself included. The
    /// members under `a` are the places `place[a]..place[a] + size[a]`.
    /// (Walking up from `id` to look for `a` took a step per level: the
    /// display flags of a set of a chain 5,000 levels deep asked it of
    /// every member and its ancestors, and took a minute.)
    place: Vec<u32>,
    size: Vec<u32>,
}

impl MemberTables {
    /// See `MemberTables::ordinal`.
    #[inline]
    pub fn ordinal(&self, id: ElementId) -> u64 {
        if self.single {
            // (Each member is met once: its ordinal is its place in the walk.)
            return self.place.get(id as usize).map_or(0, |p| p.wrapping_add(1) as u64);
        }
        self.ordinal.get(id as usize).copied().unwrap_or(0)
    }

    /// Whether `ancestor` is above `id`, where every member has one parent
    /// at most (`None` otherwise: the hierarchy has to be searched).
    #[inline]
    pub fn is_above(&self, ancestor: ElementId, id: ElementId) -> Option<bool> {
        if !self.single {
            return None;
        }
        let at = |e: ElementId| self.place.get(e as usize).copied().filter(|p| *p != u32::MAX);
        Some(match (at(ancestor), at(id)) {
            (Some(a), Some(i)) => a < i && i - a < self.size[ancestor as usize],
            _ => false,
        })
    }

    #[inline]
    pub fn parent(&self, id: ElementId) -> Option<ElementId> {
        self.parent.get(id as usize).copied().filter(|p| *p != ElementId::MAX)
    }

    /// The depth (root = 0) of an element's first occurrence (see `parent`).
    /// No member has two parents.
    pub fn is_single(&self) -> bool {
        self.single
    }

    pub fn depth(&self, id: ElementId) -> Option<u32> {
        self.depth.get(id as usize).copied().filter(|d| *d != u32::MAX)
    }
}

impl Clone for Hierarchy {
    fn clone(&self) -> Self {
        Hierarchy {
            name: self.name.clone(),
            members: self.members.clone(),
            by_name: self.by_name.clone(),
            children: self.children.clone(),
            parents: self.parents.clone(),
            subsets: self.subsets.clone(),
            level_names: self.level_names.clone(),
            default_member: self.default_member.clone(),
            leaf_cache: RwLock::new(FxHashMap::default()),
            structure_cache: std::sync::OnceLock::new(),
            instances_cache: std::sync::OnceLock::new(),
            depth_cache: std::sync::OnceLock::new(),
            tables_cache: std::sync::OnceLock::new(),
            places_cache: std::sync::OnceLock::new(),
            levels_cache: std::sync::OnceLock::new(),
            fingerprint_cache: std::sync::OnceLock::new(),
        }
    }
}

/// A public subset of a hierarchy: dynamic (an MDX set expression) or
/// static (a list of element names, kept in order).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Subset {
    pub name: String,
    pub expression: Option<String>,
    pub elements: Vec<String>,
}

/// Puts elements into a static subset (a dynamic one is refused): before
/// the listing at index `at`, or at the end (`None`, or an index past it).
pub fn add_to_static_subset(sub: &mut Subset, elements: &[String], at: Option<usize>) -> Result<()> {
    if sub.expression.is_some() {
        return Err(Error::invalid(format!("Subset '{}' is dynamic: elements are added to a static subset", sub.name)));
    }
    let at = at.map_or(sub.elements.len(), |i| i.min(sub.elements.len()));
    sub.elements.splice(at..at, elements.iter().cloned());
    Ok(())
}

/// The elements a static subset keeps once one listing of `element` is
/// taken out: the one at index `at`, or the one nearest it (the earlier of
/// two as near). A listing names it by name or alias, or by its name where
/// the element is no more. A dynamic subset is refused; one that lists the
/// element no more (another change took it out meanwhile) keeps what it has.
pub fn kept_without_one_listing(
    d: &Dimension,
    h: &Hierarchy,
    sub: &Subset,
    element: &str,
    at: usize,
) -> Result<Vec<String>> {
    if sub.expression.is_some() {
        return Err(Error::invalid(format!(
            "Subset '{}' is dynamic: elements are taken out of a static subset",
            sub.name
        )));
    }
    let id = d.lookup_in(h, element).ok();
    let names = |listed: &String| {
        crate::name::names_equal(listed, element) || id.is_some_and(|id| d.lookup_in(h, listed).ok() == Some(id))
    };
    let nearest = sub
        .elements
        .iter()
        .enumerate()
        .filter(|(_, listed)| names(listed))
        .min_by_key(|(i, _)| (i.abs_diff(at), *i))
        .map(|(i, _)| i);
    let mut kept = sub.elements.clone();
    if let Some(i) = nearest {
        kept.remove(i);
    }
    Ok(kept)
}

/// The elements a static subset keeps once `elements` (each by name or
/// alias, taken out every time it is listed; `None`: all of them) are
/// taken out. A dynamic subset is refused, as is an element it does not
/// list.
pub fn kept_in_static_subset(
    d: &Dimension,
    h: &Hierarchy,
    sub: &Subset,
    elements: Option<&[String]>,
) -> Result<Vec<String>> {
    if sub.expression.is_some() {
        return Err(Error::invalid(format!(
            "Subset '{}' is dynamic: elements are taken out of a static subset",
            sub.name
        )));
    }
    let Some(elements) = elements else { return Ok(Vec::new()) };
    let listed: Vec<Option<ElementId>> = sub.elements.iter().map(|e| d.lookup_in(h, e).ok()).collect();
    let mut out = Vec::with_capacity(elements.len());
    for e in elements {
        let id = d.lookup_in(h, e)?;
        if !listed.contains(&Some(id)) {
            return Err(Error::not_found("Element", d.element_name(id).to_string()));
        }
        out.push(id);
    }
    Ok(sub
        .elements
        .iter()
        .zip(&listed)
        .filter(|(_, id)| !id.is_some_and(|id| out.contains(&id)))
        .map(|(e, _)| e.clone())
        .collect())
}

impl std::fmt::Debug for Hierarchy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hierarchy").field("name", &self.name).field("members", &self.members.len()).finish()
    }
}

/// An edge `parent -> child` with a consolidation weight.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Edge {
    pub parent: ElementId,
    pub child: ElementId,
    pub weight: f64,
}

impl Hierarchy {
    fn new(name: &str) -> Self {
        Hierarchy {
            name: name.to_string(),
            members: Members::default(),
            by_name: PartMap::default(),
            children: PartMap::default(),
            parents: ParentTable::default(),
            subsets: IndexMap::default(),
            level_names: Vec::new(),
            default_member: None,
            leaf_cache: RwLock::new(FxHashMap::default()),
            structure_cache: std::sync::OnceLock::new(),
            instances_cache: std::sync::OnceLock::new(),
            depth_cache: std::sync::OnceLock::new(),
            tables_cache: std::sync::OnceLock::new(),
            places_cache: std::sync::OnceLock::new(),
            levels_cache: std::sync::OnceLock::new(),
            fingerprint_cache: std::sync::OnceLock::new(),
        }
    }

    /// MDX depth of every member (roots = 0; an element reached through
    /// several parents counts at its shallowest position).
    pub fn depths(&self) -> FxHashMap<ElementId, u32> {
        let mut depth: FxHashMap<ElementId, u32> = FxHashMap::default();
        let mut queue: std::collections::VecDeque<ElementId> = self.roots().collect();
        for r in &queue {
            depth.insert(*r, 0);
        }
        while let Some(e) = queue.pop_front() {
            let d = depth[&e];
            for &(c, _) in self.children(e) {
                if let std::collections::hash_map::Entry::Vacant(v) = depth.entry(c) {
                    v.insert(d + 1);
                    queue.push_back(c);
                }
            }
        }
        depth
    }

    /// MDX depth of every member by element id (`u32::MAX` for an id that
    /// is no member), for a dimension holding `capacity` ids. Worked out
    /// once per state of the hierarchy and shared by the queries over it.
    pub fn depth_table(&self, capacity: usize) -> Arc<Vec<u32>> {
        self.depth_cache
            .get_or_init(|| {
                let mut depth = vec![u32::MAX; capacity];
                let mut queue: std::collections::VecDeque<ElementId> = self.roots().collect();
                for r in &queue {
                    depth[*r as usize] = 0;
                }
                while let Some(e) = queue.pop_front() {
                    let d = depth[e as usize];
                    for &(c, _) in self.children(e) {
                        if depth[c as usize] == u32::MAX {
                            depth[c as usize] = d + 1;
                            queue.push_back(c);
                        }
                    }
                }
                Arc::new(depth)
            })
            .clone()
    }

    /// The members' first parents and places by element id, worked out once
    /// per state of the hierarchy.
    pub fn member_tables(&self) -> &MemberTables {
        self.tables_cache.get_or_init(|| {
            let capacity = self.members.iter().map(|id| *id as usize + 1).max().unwrap_or(0);
            let mut parent = vec![ElementId::MAX; capacity];
            let mut depth = vec![u32::MAX; capacity];
            let single = self.members.iter().all(|id| self.parents(*id).len() <= 1);
            // Depth first from the roots in order, children in order: the
            // first time an element is met gives its parent and depth.
            let mut stack: Vec<(ElementId, ElementId, u32)> = self.roots().map(|r| (r, ElementId::MAX, 0)).collect();
            stack.reverse();
            let mut walk: Vec<ElementId> = Vec::new();
            while let Some((e, p, d)) = stack.pop() {
                let Some(slot) = depth.get_mut(e as usize) else { continue };
                if *slot != u32::MAX {
                    continue;
                }
                *slot = d;
                parent[e as usize] = p;
                walk.push(e);
                for (c, _) in self.children(e).iter().rev() {
                    if depth.get(*c as usize).is_some_and(|x| *x == u32::MAX) {
                        stack.push((*c, e, d + 1));
                    }
                }
            }
            // (In a hierarchy of single parents the walk is depth first:
            // the members under one follow it in one run.)
            let (mut place, mut size) = (Vec::new(), Vec::new());
            if single {
                place = vec![u32::MAX; capacity];
                size = vec![0u32; capacity];
                for (i, e) in walk.iter().enumerate() {
                    place[*e as usize] = i as u32;
                }
                for e in walk.iter().rev() {
                    size[*e as usize] += 1;
                    let p = parent[*e as usize];
                    if p != ElementId::MAX {
                        size[p as usize] += size[*e as usize];
                    }
                }
            }
            if single {
                // (The ordinals are the places: two more walks of the
                // hierarchy and 8 bytes a member are not spent on them. They
                // took most of a first query's time over a large dimension.)
                return Arc::new(MemberTables { parent, depth, single, ordinal: Vec::new(), place, size });
            }
            // Each element's ordinal: a subtree met before is passed over by
            // the members under it (under every parent counted), not walked
            // again.
            let mut under = vec![0u64; capacity];
            let mut state = vec![0u8; capacity];
            let mut stack: Vec<ElementId> = self.roots().collect();
            while let Some(&e) = stack.last() {
                match state.get(e as usize).copied() {
                    Some(0) => {
                        state[e as usize] = 1;
                        for (c, _) in self.children(e) {
                            if state.get(*c as usize) == Some(&0) {
                                stack.push(*c);
                            }
                        }
                    }
                    Some(1) => {
                        stack.pop();
                        let below = self.children(e).iter().map(|(c, _)| under.get(*c as usize).copied().unwrap_or(0));
                        under[e as usize] = below.fold(1u64, u64::saturating_add);
                        state[e as usize] = 2;
                    }
                    _ => {
                        stack.pop();
                    }
                }
            }
            let mut ordinal = vec![0u64; capacity];
            let mut at = 0u64;
            let mut todo: Vec<ElementId> = self.roots().collect();
            todo.reverse();
            while let Some(e) = todo.pop() {
                let Some(slot) = ordinal.get_mut(e as usize) else { continue };
                if *slot != 0 {
                    at = at.saturating_add(under[e as usize]);
                    continue;
                }
                at += 1;
                *slot = at;
                for (c, _) in self.children(e).iter().rev() {
                    todo.push(*c);
                }
            }
            Arc::new(MemberTables { parent, depth, single, ordinal, place, size })
        })
    }

    /// The members' places in the order by element id (`u32::MAX`: no
    /// member), worked out once per state of the hierarchy.
    fn places(&self) -> &[u32] {
        self.places_cache.get_or_init(|| {
            let capacity = self.members.iter().map(|id| *id as usize + 1).max().unwrap_or(0);
            let mut places = vec![u32::MAX; capacity];
            for (at, id) in self.members.iter().enumerate() {
                places[*id as usize] = at as u32;
            }
            Arc::new(places)
        })
    }

    /// The name of the level at MDX depth `depth` (root = 0): its
    /// `}HierarchyProperties` name, or `levelNNN`.
    pub fn level_name(&self, depth: u32) -> String {
        match self.level_names.get(depth as usize) {
            Some(n) if !n.is_empty() => n.clone(),
            _ => format!("level{depth:03}"),
        }
    }

    /// The depth of the level with this name (custom or `levelNNN`).
    pub fn level_by_name(&self, name: &str) -> Option<u32> {
        if let Some(i) = self.level_names.iter().position(|n| !n.is_empty() && NameKey::new(n) == NameKey::new(name)) {
            return Some(i as u32);
        }
        name.to_ascii_lowercase().strip_prefix("level").and_then(|d| d.parse().ok())
    }

    /// How many levels have a stored name (custom or empty).
    pub fn level_names_len(&self) -> usize {
        self.level_names.len()
    }

    /// The default member's name, if `}HierarchyProperties` set one.
    pub fn default_member_name(&self) -> Option<&str> {
        self.default_member.as_deref()
    }

    pub fn subsets(&self) -> impl ExactSizeIterator<Item = &Subset> {
        self.subsets.values()
    }

    pub fn subset(&self, name: &str) -> Option<&Subset> {
        crate::name::with_key(name, |k| self.subsets.get(k))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_leaves(&self) -> bool {
        self.name.eq_ignore_ascii_case(LEAVES_HIERARCHY)
    }

    pub fn len(&self) -> usize {
        self.members.len()
    }

    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// The members counted once per place in the hierarchy: an element
    /// under two parents counts twice, and so does everything below it.
    pub fn instances(&self) -> usize {
        *self.instances_cache.get_or_init(|| self.count_instances())
    }

    fn count_instances(&self) -> usize {
        if !self.members().any(|m| self.parents(m).len() > 1) {
            return self.len();
        }
        fn count(h: &Hierarchy, id: ElementId, memo: &mut FxHashMap<ElementId, usize>) -> usize {
            if let Some(n) = memo.get(&id) {
                return *n;
            }
            let n = h.children(id).iter().fold(1usize, |n, (c, _)| n.saturating_add(count(h, *c, memo)));
            memo.insert(id, n);
            n
        }
        let mut memo = FxHashMap::default();
        self.roots().fold(0usize, |n, r| n.saturating_add(count(self, r, &mut memo)))
    }

    /// Members in hierarchy order.
    pub fn members(&self) -> impl ExactSizeIterator<Item = ElementId> + '_ {
        self.members.iter().copied()
    }

    /// The member at a position of the hierarchy's order.
    pub fn member_at(&self, index: usize) -> Option<ElementId> {
        self.members.get_index(index).copied()
    }

    pub fn contains(&self, id: ElementId) -> bool {
        self.members.contains(&id)
    }

    /// Zero-based position of the element in the hierarchy.
    pub fn index_of(&self, id: ElementId) -> Option<usize> {
        self.places().get(id as usize).copied().filter(|at| *at != u32::MAX).map(|at| at as usize)
    }

    pub fn children(&self, id: ElementId) -> &[(ElementId, f64)] {
        self.children.get(&id).map(|kids| kids.as_slice()).unwrap_or(&[])
    }

    pub fn parents(&self, id: ElementId) -> &[ElementId] {
        self.parents.of(id)
    }

    pub fn edges(&self) -> impl Iterator<Item = Edge> + '_ {
        // Deterministic order: parents in member order, children in edge order.
        self.members
            .iter()
            .flat_map(move |p| self.children(*p).iter().map(move |&(c, w)| Edge { parent: *p, child: c, weight: w }))
    }

    pub fn roots(&self) -> impl Iterator<Item = ElementId> + '_ {
        self.members.iter().copied().filter(move |id| self.parents(*id).is_empty())
    }

    /// The reference server element level: 0 for leaves, 1 + max(child level) for consolidations.
    pub fn level(&self, id: ElementId) -> u32 {
        fn go(h: &Hierarchy, id: ElementId, depth: u32) -> u32 {
            let kids = h.children(id);
            if kids.is_empty() || depth > 10_000 {
                return 0;
            }
            1 + kids.iter().map(|(c, _)| go(h, *c, depth + 1)).max().unwrap_or(0)
        }
        go(self, id, 0)
    }

    /// The reference server `Structure`: 0 when every bottom element sits at the same depth
    /// below its root (balanced), 2 otherwise (unbalanced).
    pub fn structure(&self) -> u8 {
        *self.structure_cache.get_or_init(|| self.work_out_structure())
    }

    /// Forgets what was worked out about the hierarchy as it was.
    fn forget(&mut self) {
        let cache = self.leaf_cache.get_mut();
        if !cache.is_empty() {
            cache.clear();
        }
        self.structure_cache = std::sync::OnceLock::new();
        self.instances_cache = std::sync::OnceLock::new();
        self.depth_cache = std::sync::OnceLock::new();
        self.tables_cache = std::sync::OnceLock::new();
        self.places_cache = std::sync::OnceLock::new();
        self.levels_cache = std::sync::OnceLock::new();
        self.fingerprint_cache = std::sync::OnceLock::new();
    }

    fn work_out_structure(&self) -> u8 {
        let mut depth: FxHashMap<ElementId, u32> = FxHashMap::default();
        let mut queue: std::collections::VecDeque<ElementId> = self.roots().collect();
        for r in &queue {
            depth.insert(*r, 0);
        }
        while let Some(e) = queue.pop_front() {
            let d = depth[&e];
            for &(c, _) in self.children(e) {
                if let std::collections::hash_map::Entry::Vacant(e) = depth.entry(c) {
                    e.insert(d + 1);
                    queue.push_back(c);
                }
            }
        }
        let mut leaf_depths =
            self.members.iter().filter(|m| self.children(**m).is_empty()).filter_map(|m| depth.get(m));
        match leaf_depths.next() {
            None => 0,
            Some(first) => {
                if leaf_depths.all(|d| d == first) {
                    0
                } else {
                    2
                }
            }
        }
    }

    /// Is `ancestor` reachable upwards from `id` (or equal to it)?
    pub fn is_ancestor(&self, ancestor: ElementId, id: ElementId) -> bool {
        if ancestor == id {
            return true;
        }
        // A chain of single parents (the usual hierarchy) is walked as it is.
        let mut id = id;
        let mut steps = 0usize;
        loop {
            match self.parents(id) {
                [] => return false,
                [p] if steps <= self.members.len() => {
                    if *p == ancestor {
                        return true;
                    }
                    id = *p;
                    steps += 1;
                }
                _ => break,
            }
        }
        let mut stack: Vec<ElementId> = self.parents(id).to_vec();
        let mut seen = rustc_hash::FxHashSet::default();
        while let Some(p) = stack.pop() {
            if p == ancestor {
                return true;
            }
            if seen.insert(p) {
                stack.extend_from_slice(self.parents(p));
            }
        }
        false
    }

    /// (By the key of its name, which the caller has or finds: the
    /// dimension and each hierarchy a leaf is in held a copy of their own,
    /// an allocation each. Memory audit 12.)
    fn insert_member(&mut self, id: ElementId, key: NameKey, leaf: bool) {
        self.places_cache = std::sync::OnceLock::new();
        self.tables_cache = std::sync::OnceLock::new();
        self.members.insert(id);
        if !leaf {
            self.by_name.insert(key, id);
        }
    }

    fn remove_member(&mut self, id: ElementId, name: &str) {
        self.places_cache = std::sync::OnceLock::new();
        self.tables_cache = std::sync::OnceLock::new();
        if let Some(kids) = self.children.remove(&id) {
            for (c, _) in kids.iter() {
                self.parents.remove(*c, id);
            }
        }
        {
            for p in self.parents.take(id) {
                if let Some(kids) = self.children.get_mut(&p) {
                    let kids = Arc::make_mut(kids);
                    kids.retain(|(c, _)| *c != id);
                    if kids.is_empty() {
                        self.children.remove(&p);
                    }
                }
            }
        }
        self.members.shift_remove(&id);
        self.by_name.remove(&NameKey::new(name));
    }

    /// Weighted leaf expansion, cached. String leaves never consolidate.
    /// A child of weight 0 is no part of its parent, as on the reference
    /// server: what lies beneath it only through such children is left out
    /// (it adds nothing to the total, an error cell there does not make the
    /// total one, and spreading into the total leaves it alone). A leaf
    /// whose weights cancel over several paths stays, with weight 0.
    fn leaf_weights(&self, id: ElementId, pool: &PartVec<ElementEntry>, lists: &LeafLists) -> LeafWeights {
        if let Some(hit) = self.leaf_cache.read().get(&id) {
            return hit.clone();
        }
        let mut acc: FxHashMap<ElementId, f64> = FxHashMap::default();
        let mut stack: Vec<(ElementId, f64)> = vec![(id, 1.0)];
        while let Some((e, w)) = stack.pop() {
            match pool[e as usize].etype {
                ElementType::Numeric => *acc.entry(e).or_insert(0.0) += w,
                ElementType::String => {}
                ElementType::Consolidated => {
                    for &(c, cw) in self.children(e) {
                        if cw != 0.0 {
                            stack.push((c, w * cw));
                        }
                    }
                }
            }
        }
        let mut v: Vec<(ElementId, f64)> = acc.into_iter().collect();
        v.sort_unstable_by_key(|(e, _)| *e);
        let list = if v.iter().all(|(_, w)| *w == 1.0) {
            LeafWeights::Unit(v.iter().map(|(e, _)| *e).collect())
        } else {
            LeafWeights::Weighted(v.into())
        };
        let list = lists.intern(list);
        self.leaf_cache.write().insert(id, list.clone());
        list
    }
}

// ---------------------------------------------------------------------------
// Dimension
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Dimension {
    name: String,
    pool: PartVec<ElementEntry>,
    /// Live leaf elements by name (shared across hierarchies).
    leaves: PartMap<NameKey, ElementId>,
    hierarchies: IndexMap<NameKey, Hierarchy, FxBuildHasher>,
    /// The leaf lists of the hierarchies' consolidations, each held once.
    leaf_lists: LeafLists,
    attributes: IndexMap<NameKey, AttributeDef, FxBuildHasher>,
    attr_values: FxHashMap<NameKey, PartMap<ElementId, AttrValue>>,
    /// Alias value -> element id (alias values are unique per dimension).
    aliases: PartMap<NameKey, ElementId>,
    /// Elements taken out of a hierarchy (hierarchy, name) in the
    /// transaction under way, kept until it releases them.
    detached: FxHashMap<(NameKey, NameKey), ElementId>,
    /// Changes whenever the dimension changes (cache validity).
    version: u64,
    /// Element levels worked out so far, for one version of the dimension.
    levels: LevelCache,
    /// The rules of its attribute cube, which may give aliases.
    pub(crate) ruled: Option<Arc<crate::rules::CubeRules>>,
}

/// The levels of a hierarchy's consolidations (see `Dimension::levels`).
#[derive(Debug, Default)]
pub struct LevelTable {
    by_id: FxHashMap<ElementId, u32>,
    /// The highest level of any member (0 when every member is a leaf).
    max: u32,
}

/// Element levels of one hierarchy, read without a lock: for a caller about
/// to ask for many (a listing of elements, a sort by level, a rule asking
/// for the number of levels).
#[derive(Clone)]
pub struct Levels<'a> {
    d: &'a Dimension,
    table: Arc<LevelTable>,
}

impl Levels<'_> {
    /// An element's level, as `Dimension::element_level` gives it.
    pub fn of(&self, id: ElementId) -> u32 {
        if self.d.pool[id as usize].etype.is_leaf() {
            return 0;
        }
        // (A consolidation that is no member of the hierarchy: level 1, as
        // one without children.)
        self.table.by_id.get(&id).copied().unwrap_or(1)
    }

    /// The highest level of any member of the hierarchy.
    pub fn max(&self) -> u32 {
        self.table.max
    }
}

/// Levels by (hierarchy, element) for the dimension version they were
/// worked out at. A copy of a dimension starts with none.
#[derive(Debug, Default)]
struct LevelCache(parking_lot::Mutex<(u64, FxHashMap<(usize, ElementId), u32>)>);

impl Clone for LevelCache {
    fn clone(&self) -> Self {
        LevelCache::default()
    }
}

/// Dimension versions: unique across the process, so a changed dimension
/// never reuses a version.
static NEXT_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_version() -> u64 {
    NEXT_VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Dimension {
    /// The dimension's version: changes whenever the dimension does.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Marks the dimension as changed.
    pub(crate) fn touch(&mut self) {
        self.version = next_version();
        self.forget();
    }

    /// A dimension changed again (inside one transaction, say) is changed
    /// in place: what its hierarchies worked out before no longer holds.
    fn forget(&mut self) {
        for h in self.hierarchies.values_mut() {
            h.forget();
        }
    }

    pub fn new(name: &str) -> Result<Self> {
        validate_name("Dimension", name)?;
        let mut hierarchies = IndexMap::default();
        hierarchies.insert(NameKey::new(name), Hierarchy::new(name));
        Ok(Dimension {
            name: name.to_string(),
            pool: PartVec::default(),
            leaves: PartMap::default(),
            hierarchies,
            attributes: IndexMap::default(),
            attr_values: FxHashMap::default(),
            aliases: PartMap::default(),
            detached: FxHashMap::default(),
            version: next_version(),
            levels: LevelCache::default(),
            leaf_lists: LeafLists::default(),
            ruled: None,
        })
    }

    /// A dimension without any hierarchy, as the reference server creates one when no
    /// hierarchy is supplied. Creating a hierarchy with the dimension's name
    /// later makes it the default hierarchy.
    pub fn new_empty(name: &str) -> Result<Self> {
        let mut d = Dimension::new(name)?;
        d.hierarchies.clear();
        Ok(d)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Size of the element id space (including dead ids).
    pub fn id_capacity(&self) -> usize {
        self.pool.len()
    }

    pub fn element(&self, id: ElementId) -> Option<&ElementEntry> {
        self.pool.get(id as usize).filter(|e| e.alive)
    }

    pub fn element_name(&self, id: ElementId) -> &str {
        &self.pool[id as usize].name
    }

    pub fn element_type(&self, id: ElementId) -> ElementType {
        self.pool[id as usize].etype
    }

    /// The hierarchy named like the dimension (absent for a dimension
    /// created without hierarchies).
    pub fn default_hierarchy(&self) -> Option<&Hierarchy> {
        crate::name::with_key(&self.name, |k| self.hierarchies.get(k))
    }

    pub fn hierarchies(&self) -> impl Iterator<Item = &Hierarchy> {
        self.hierarchies.values()
    }

    /// `Leaves` once the dimension has alternate hierarchies, else empty.
    pub fn all_leaves_hierarchy_name(&self) -> &str {
        if self.hierarchies.keys().any(is_leaves_key) {
            LEAVES_HIERARCHY
        } else {
            ""
        }
    }

    pub fn hierarchy(&self, name: &str) -> Option<&Hierarchy> {
        crate::name::with_key(name, |k| self.hierarchies.get(k))
    }

    /// A hierarchy and its position among the dimension's hierarchies, for
    /// `hierarchy_at`: callers that ask for the same hierarchy many times
    /// (a query, per member) look its name up once.
    pub fn hierarchy_position(&self, name: &str) -> Option<usize> {
        crate::name::with_key(name, |k| self.hierarchies.get_index_of(k))
    }

    /// The hierarchy at a position `hierarchy_position` gave (of this same
    /// state of the dimension).
    pub fn hierarchy_at(&self, position: usize) -> Option<&Hierarchy> {
        self.hierarchies.get_index(position).map(|(_, h)| h)
    }

    pub fn hierarchy_or_err(&self, name: &str) -> Result<&Hierarchy> {
        self.hierarchy(name).ok_or_else(|| Error::not_found("Hierarchy", name))
    }

    /// Mutable access for user edits of what `Leaves` has none of (edges, an
    /// order, level names).
    fn editable_hierarchy(&mut self, name: &str) -> Result<&mut Hierarchy> {
        let key = NameKey::new(name);
        if is_leaves_key(&key) && self.hierarchies.contains_key(&key) {
            return Err(Error::LeafConsolidation(format!("the Leaves hierarchy of '{}' holds leaves only", self.name)));
        }
        self.hierarchies.get_mut(&key).ok_or_else(|| Error::not_found("Hierarchy", name))
    }

    /// Whether another hierarchy has a consolidation of this name.
    fn consolidated_elsewhere(&self, hierarchy: &NameKey, name: &NameKey) -> bool {
        self.hierarchies.iter().any(|(k, h)| {
            k != hierarchy && h.by_name.get(name).is_some_and(|id| !self.pool[*id as usize].etype.is_leaf())
        })
    }

    /// The element of a hierarchy with this name (not an alias): one of its
    /// consolidations, or a leaf of the dimension the hierarchy has.
    pub fn find_in(&self, h: &Hierarchy, name: &str) -> Option<ElementId> {
        crate::name::with_key(name, |key| self.named_in(h, key))
    }

    /// The element of this dimension that is element `id` of `other`, an
    /// earlier or later state of it: the same id where that holds the same
    /// element (name, type and hierarchy), else the element of that name and
    /// type (a leaf of the dimension, or a consolidation of the same
    /// hierarchy). `None` when this state has no such element (deleted), or
    /// `other` has no element `id`. (Ids are places in the dimension's
    /// pool: two states that each added an element have given the same id
    /// to different elements.)
    pub fn element_as_in(&self, other: &Dimension, id: ElementId) -> Option<ElementId> {
        let then = other.element(id)?;
        self.element_like(id, &then.name, then.etype, then.hierarchy.map(Owner::key))
    }

    /// The element named `name`, of type `etype`, a consolidation of
    /// `hierarchy`'s own (`None`: a leaf): the one at `id` if that is it,
    /// else the one of that name (see [`Self::element_as_in`]).
    pub fn element_like(
        &self,
        id: ElementId,
        name: &str,
        etype: ElementType,
        hierarchy: Option<&NameKey>,
    ) -> Option<ElementId> {
        let key = NameKey::new(name);
        let alike = |e: &ElementEntry| {
            e.etype == etype && e.hierarchy.map(Owner::key) == hierarchy && NameKey::new(&e.name) == key
        };
        if self.element(id).is_some_and(alike) {
            return Some(id);
        }
        let found = match hierarchy {
            None => self.leaves.get(&key).copied(),
            Some(h) => self.hierarchies.get(h).and_then(|h| h.by_name.get(&key).copied()),
        }?;
        self.element(found).is_some_and(alike).then_some(found)
    }

    #[inline]
    fn named_in<Q>(&self, h: &Hierarchy, key: &Q) -> Option<ElementId>
    where
        NameKey: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        h.by_name.get(key).copied().or_else(|| self.leaves.get(key).copied().filter(|id| h.contains(*id)))
    }

    /// Resolves an element (by name or alias) within a hierarchy.
    pub fn lookup(&self, hierarchy: &str, name: &str) -> Result<ElementId> {
        let h = self.hierarchy_or_err(hierarchy)?;
        self.lookup_in(h, name)
    }

    pub fn lookup_in(&self, h: &Hierarchy, name: &str) -> Result<ElementId> {
        // (Folded without allocating: every cell a process addresses by
        // names comes through here once per dimension.)
        let found = crate::name::with_key(name, |key| {
            self.named_in(h, key).or_else(|| self.aliases.get(key).copied().filter(|id| h.contains(*id)))
        });
        // (An alias a rule gives: after the names and the aliases written.)
        let found = found.or_else(|| self.ruled.as_ref()?.alias(name).filter(|id| h.contains(*id)));
        found.ok_or_else(|| Error::not_found("Element", name))
    }

    /// The leaf of `Leaves` with this name: what a cell's address means by a
    /// name the default hierarchy does not have.
    pub fn other_leaf(&self, name: &str) -> Option<ElementId> {
        if self.hierarchies.len() == 1 {
            return None;
        }
        self.lookup_in(self.hierarchy(LEAVES_HIERARCHY)?, name).ok()
    }

    /// The consolidation with this name, where the default hierarchy has
    /// none and exactly one other has it.
    pub fn only_consolidation(&self, name: &str) -> Option<ElementId> {
        if self.hierarchies.len() == 1 {
            return None;
        }
        let mut found = None;
        for h in self.hierarchies.values().filter(|h| !h.is_leaves()) {
            if let Ok(id) = self.lookup_in(h, name) {
                if found.replace(id).is_some_and(|before| before != id) {
                    return None;
                }
            }
        }
        found
    }

    /// Whether the cell of a total of one hierarchy, asked for at an element
    /// that hierarchy does not have, is that of the leaves under both.
    pub fn meets(&self, total: ElementId, element: ElementId) -> bool {
        self.hierarchies.len() > 1
            && !self.pool[total as usize].etype.is_leaf()
            && self.owning_hierarchy(total).is_some_and(|h| !h.contains(element))
    }

    /// The leaves under both of two elements, with the products of their
    /// weights.
    pub fn met(&self, a: ElementId, b: ElementId) -> Vec<(ElementId, f64)> {
        let under: rustc_hash::FxHashMap<ElementId, f64> = self.leaf_weights(b).iter().collect();
        let both = self.leaf_weights(a);
        both.iter().filter_map(|(l, w)| under.get(&l).map(|x| (l, w * x))).filter(|(_, w)| *w != 0.0).collect()
    }

    /// An element as a cell's address names it: of the default hierarchy,
    /// or a leaf of another.
    pub fn cell_element(&self, name: &str) -> Result<ElementId> {
        self.lookup(&self.name, name).or_else(|e| self.other_leaf(name).ok_or(e))
    }

    /// As [`Self::cell_element`], and `Hierarchy:Element` for an element of
    /// a hierarchy: a consolidation of another one has no other name.
    pub fn cell_element_or_path(&self, name: &str) -> Result<ElementId> {
        self.cell_element(name).or_else(|e| match name.split_once(':') {
            Some((h, en)) if self.hierarchy(h.trim()).is_some() => self.lookup(h.trim(), en.trim()),
            _ => Err(e),
        })
    }

    /// The reference server element level within a hierarchy: 0 for leaves, otherwise
    /// 1 + the highest child level (so an empty consolidation is level 1).
    ///
    /// For one element now and then: a cold call walks only the element's
    /// subtree. A caller about to ask for many elements of one hierarchy
    /// takes `levels` once instead.
    pub fn element_level(&self, h: &Hierarchy, id: ElementId) -> u32 {
        if self.pool[id as usize].etype.is_leaf() {
            return 0;
        }
        if let Some(table) = h.levels_cache.get() {
            if let Some(l) = table.by_id.get(&id) {
                return *l;
            }
        }
        // Remembered per version of the dimension: one walk of a subtree
        // gives the level of every consolidation in it.
        fn go(
            d: &Dimension,
            h: &Hierarchy,
            id: ElementId,
            depth: u32,
            key: usize,
            known: &mut FxHashMap<(usize, ElementId), u32>,
        ) -> u32 {
            if d.pool[id as usize].etype.is_leaf() || depth > 10_000 {
                return 0;
            }
            if let Some(l) = known.get(&(key, id)) {
                return *l;
            }
            let l = 1 + h.children(id).iter().map(|(c, _)| go(d, h, *c, depth + 1, key, known)).max().unwrap_or(0);
            known.insert((key, id), l);
            l
        }
        let mut cache = self.levels.0.lock();
        if cache.0 != self.version {
            *cache = (self.version, FxHashMap::default());
        }
        go(self, h, id, 0, std::ptr::from_ref(h) as usize, &mut cache.1)
    }

    /// Every level of a hierarchy, for a caller that asks for many: worked
    /// out in one pass over the hierarchy's consolidations the first time,
    /// kept until the hierarchy changes, then read without a lock. (Leaves
    /// are known by their type and take no room.)
    pub fn levels<'a>(&'a self, h: &'a Hierarchy) -> Levels<'a> {
        let table = h
            .levels_cache
            .get_or_init(|| {
                let mut by_id = FxHashMap::default();
                let mut walk = |id: ElementId| {
                    // The subtree walk of `element_level`, into this table.
                    fn go(
                        d: &Dimension,
                        h: &Hierarchy,
                        id: ElementId,
                        depth: u32,
                        known: &mut FxHashMap<ElementId, u32>,
                    ) -> u32 {
                        if d.pool[id as usize].etype.is_leaf() || depth > 10_000 {
                            return 0;
                        }
                        if let Some(l) = known.get(&id) {
                            return *l;
                        }
                        let l =
                            1 + h.children(id).iter().map(|(c, _)| go(d, h, *c, depth + 1, known)).max().unwrap_or(0);
                        known.insert(id, l);
                        l
                    }
                    go(self, h, id, 0, &mut by_id)
                };
                let mut max = 0;
                for id in h.members() {
                    max = max.max(walk(id));
                }
                by_id.shrink_to_fit();
                Arc::new(LevelTable { by_id, max })
            })
            .clone();
        Levels { d: self, table }
    }

    /// Owning hierarchy for an element id (default hierarchy for leaves).
    pub fn owning_hierarchy(&self, id: ElementId) -> Option<&Hierarchy> {
        match self.pool[id as usize].hierarchy.map(Owner::key) {
            // (The first hierarchy is nearly always the one: its name is
            // compared before a name is hashed, with every total read.)
            Some(k) => match self.hierarchies.get_index(0) {
                Some((first, h)) if first == k => Some(h),
                _ => self.hierarchies.get(k),
            },
            None => self.default_hierarchy().or_else(|| self.hierarchies.values().next()),
        }
    }

    /// A number that changes when the elements, the structure or the
    /// weights of a hierarchy do, the same on every server that holds the
    /// same (entity tags). Worked out once per version.
    pub fn fingerprint(&self, h: &Hierarchy) -> u64 {
        use std::hash::Hasher;
        *h.fingerprint_cache.get_or_init(|| {
            let mut hash = rustc_hash::FxHasher::default();
            for id in h.members() {
                hash.write(self.element_name(id).as_bytes());
                hash.write_u32(id);
                hash.write_u8(self.element_type(id).code() as u8);
                for (c, w) in h.children(id) {
                    hash.write_u32(*c);
                    hash.write_u64(w.to_bits());
                }
            }
            hash.finish()
        })
    }

    /// Weighted leaf expansion of any element of this dimension.
    pub fn leaf_weights(&self, id: ElementId) -> LeafWeights {
        let entry = &self.pool[id as usize];
        match entry.etype {
            // (A text element is a leaf too: of any dimension but the
            // last its cells are numbers.)
            ElementType::Numeric | ElementType::String => LeafWeights::One(id),
            ElementType::Consolidated => match self.owning_hierarchy(id) {
                Some(h) => h.leaf_weights(id, &self.pool, &self.leaf_lists),
                None => LeafWeights::None,
            },
        }
    }

    /// How many numeric leaves lie beneath an element, whatever their
    /// weights (`leaf_weights` leaves out what is reached through children
    /// of weight 0 alone): the element itself where it is a leaf.
    pub fn leaves_beneath(&self, id: ElementId) -> usize {
        match self.pool[id as usize].etype {
            ElementType::Numeric => 1,
            ElementType::String => 0,
            ElementType::Consolidated => {
                let Some(h) = self.owning_hierarchy(id) else { return 0 };
                let mut seen: FxHashSet<ElementId> = FxHashSet::default();
                let mut leaves = 0;
                let mut stack = vec![id];
                while let Some(e) = stack.pop() {
                    match self.pool[e as usize].etype {
                        ElementType::Numeric => leaves += 1,
                        ElementType::String => {}
                        ElementType::Consolidated => {
                            stack.extend(h.children(e).iter().map(|(c, _)| *c).filter(|c| seen.insert(*c)));
                        }
                    }
                }
                leaves
            }
        }
    }

    // ----- mutations (only ever applied to a transaction-private clone) -----

    pub fn add_hierarchy(&mut self, name: &str) -> Result<()> {
        validate_name("Hierarchy", name)?;
        let key = NameKey::new(name);
        if is_leaves_key(&key) {
            return Err(Error::invalid("'Leaves' is a reserved hierarchy name"));
        }
        if self.hierarchies.contains_key(&key) {
            return Err(Error::exists("Hierarchy", name));
        }
        if key == NameKey::new(&self.name) {
            // The default hierarchy always comes first.
            self.hierarchies.shift_insert(0, key, Hierarchy::new(name));
        } else {
            self.hierarchies.insert(key, Hierarchy::new(name));
        }
        self.sync_leaves_hierarchy();
        Ok(())
    }

    /// Removes an alternate hierarchy; returns element ids that died.
    pub fn remove_hierarchy(&mut self, name: &str) -> Result<Vec<ElementId>> {
        let key = NameKey::new(name);
        if key == NameKey::new(&self.name) {
            return Err(Error::invalid("the default hierarchy cannot be deleted"));
        }
        if is_leaves_key(&key) {
            return Err(Error::invalid("the Leaves hierarchy is maintained automatically and cannot be deleted"));
        }
        let h = self.hierarchies.shift_remove(&key).ok_or_else(|| Error::not_found("Hierarchy", name))?;
        let mut dead = Vec::new();
        for id in h.members.iter().copied() {
            if self.release_if_orphan(id) {
                dead.push(id);
            }
        }
        self.sync_leaves_hierarchy();
        Ok(dead)
    }

    pub fn add_element(&mut self, hierarchy: &str, name: &str, etype: ElementType) -> Result<ElementId> {
        self.forget();
        validate_name("Element", name)?;
        let key = NameKey::new(name);
        let hkey = NameKey::new(hierarchy);
        let h = self.hierarchy_or_err(hierarchy)?;
        if self.named_in(h, &key).is_some() {
            return Err(Error::exists("Element", name));
        }
        if !etype.is_leaf() && is_leaves_key(&hkey) {
            return Err(Error::LeavesConsolidation);
        }
        // (One name is a leaf of the dimension or consolidations of its
        // hierarchies, never both.)
        if self.hierarchies.len() > 1 {
            let taken = match etype.is_leaf() {
                true => self.consolidated_elsewhere(&hkey, &key),
                false => self.leaves.contains_key(&key),
            };
            if taken {
                return Err(Error::LeafConsolidation(name.to_string()));
            }
        }
        if let Some(&owner) = self.aliases.get(&key) {
            // (The alias of an element taken out goes with its element.)
            if !self.detached.values().any(|e| *e == owner) {
                return Err(Error::exists("Element", name));
            }
            self.aliases.remove(&key);
        }
        // One taken out and put back is the element it was.
        // (No keys made for a dimension that only grows: building one of
        // 200,000 elements took a fifth longer with them.)
        let detached = match self.detached.is_empty() {
            true => None,
            false => self.detached.remove(&(hkey.clone(), key.clone())),
        };
        if let Some(id) = detached {
            let entry = &self.pool[id as usize];
            if entry.alive && entry.etype == etype {
                self.hierarchies.get_mut(&hkey).expect("checked").insert_member(id, key, etype.is_leaf());
                self.put_in_leaves(id);
                return Ok(id);
            }
            // (As another type it is another element: the caller has
            // released the one that was.)
            debug_assert!(!entry.alive || self.leaves.get(&key) != Some(&id));
        }
        let id = if etype.is_leaf() {
            if let Some(&existing) = self.leaves.get(&key) {
                let et = self.pool[existing as usize].etype;
                if et != etype {
                    return Err(Error::LeafTypeConflict(format!(
                        "leaf '{name}' already exists in dimension '{}' as {}",
                        self.name,
                        et.as_str()
                    )));
                }
                existing
            } else {
                let id = self.alloc(name, &key, etype, None)?;
                self.leaves.insert(key.clone(), id);
                id
            }
        } else {
            self.alloc(name, &key, etype, Some(hkey.clone()))?
        };
        // (A leaf the dimension had: by the key it is held by.)
        let key = match etype.is_leaf() {
            true => self.leaves.get_key(key.as_str()).cloned().unwrap_or(key),
            false => key,
        };
        self.hierarchies.get_mut(&hkey).expect("checked").insert_member(id, key, etype.is_leaf());
        self.put_in_leaves(id);
        Ok(id)
    }

    /// Puts a leaf in `Leaves`, where the dimension has it.
    fn put_in_leaves(&mut self, id: ElementId) {
        let ElementEntry { name, etype, .. } = &self.pool[id as usize];
        if !etype.is_leaf() || self.hierarchies.len() == 1 {
            return;
        }
        let name = name.clone();
        let key = self.leaf_key(&name);
        let Some(lh) = self.leaves_hierarchy_mut() else { return };
        if lh.contains(id) {
            return;
        }
        lh.insert_member(id, key, true);
        if !self.detached.is_empty() {
            self.detached.remove(&(NameKey::new(LEAVES_HIERARCHY), NameKey::new(&name)));
        }
    }

    /// (`key`: the name's key, whose text the element shares where the
    /// name is written as its key is.)
    fn alloc(
        &mut self,
        name: &str,
        key: &NameKey,
        etype: ElementType,
        hierarchy: Option<NameKey>,
    ) -> Result<ElementId> {
        let id = ElementId::try_from(self.pool.len()).map_err(|_| Error::invalid("dimension element limit reached"))?;
        let hierarchy = hierarchy.as_ref().map(owner).transpose()?;
        self.pool.push(ElementEntry { name: key.text_of(name), etype, hierarchy, alive: true });
        Ok(id)
    }

    /// The key of a leaf's name: the one the dimension holds it by, shared.
    fn leaf_key(&self, name: &Arc<str>) -> NameKey {
        crate::name::with_key(name, |k| self.leaves.get_key(k).cloned()).unwrap_or_else(|| NameKey::of(name))
    }

    /// Removes an element from a hierarchy (from `Leaves`: from every
    /// hierarchy). Returns `Some(id)` when the element no longer exists
    /// anywhere in the dimension (its cells must be purged from cubes).
    pub fn remove_element(&mut self, hierarchy: &str, name: &str) -> Result<Option<ElementId>> {
        self.forget();
        let id = self.lookup(hierarchy, name)?;
        let key = NameKey::new(hierarchy);
        self.take_out(&key, id, false);
        Ok(self.release_if_orphan(id).then_some(id))
    }

    /// Takes an element out of a hierarchy (out of `Leaves`: out of every
    /// hierarchy), kept until `release`.
    pub fn detach_element(&mut self, hierarchy: &str, name: &str) -> Result<()> {
        self.forget();
        let id = self.lookup(hierarchy, name)?;
        let key = NameKey::new(hierarchy);
        self.take_out(&key, id, true);
        Ok(())
    }

    /// Takes an element out of a hierarchy, or out of all of them.
    fn take_out(&mut self, hierarchy: &NameKey, id: ElementId, keep: bool) {
        let name = self.pool[id as usize].name.clone();
        let everywhere = is_leaves_key(hierarchy);
        for (k, h) in &mut self.hierarchies {
            if (everywhere || k == hierarchy) && h.contains(id) {
                h.remove_member(id, &name);
                if keep {
                    self.detached.insert((k.clone(), NameKey::new(&name)), id);
                }
            }
        }
    }

    /// The element taken out under this name, deleted if it is put back as
    /// another type: its id, when it is no more.
    pub fn release_retyped(&mut self, hierarchy: &str, name: &str, etype: ElementType) -> Option<ElementId> {
        if self.detached.is_empty() {
            return None;
        }
        let key = (NameKey::new(hierarchy), NameKey::new(name));
        let id = *self.detached.get(&key)?;
        if self.pool[id as usize].etype == etype {
            return None;
        }
        self.detached.remove(&key);
        self.release_if_orphan(id).then_some(id)
    }

    /// Deletes the elements taken out and not put back; those no hierarchy
    /// holds any more.
    pub fn release(&mut self) -> Vec<ElementId> {
        self.forget();
        let mut ids: Vec<ElementId> = std::mem::take(&mut self.detached).into_values().collect();
        ids.sort_unstable();
        ids.dedup();
        ids.retain(|id| self.pool[*id as usize].alive && self.release_if_orphan(*id));
        ids
    }

    fn leaves_hierarchy_mut(&mut self) -> Option<&mut Hierarchy> {
        self.hierarchies.iter_mut().find(|(k, _)| is_leaves_key(k)).map(|(_, h)| h)
    }

    /// Whether no hierarchy holds an element.
    fn release_would_end(&self, id: ElementId) -> bool {
        !self.hierarchies.iter().any(|(_, h)| h.contains(id))
    }

    /// Marks an element dead when no hierarchy holds it.
    fn release_if_orphan(&mut self, id: ElementId) -> bool {
        if !self.release_would_end(id) {
            return false;
        }
        let name = self.pool[id as usize].name.clone();
        if let Some(lh) = self.leaves_hierarchy_mut() {
            if lh.contains(id) {
                lh.remove_member(id, &name);
            }
        }
        let entry = self.pool.at_mut(id as usize);
        entry.alive = false;
        if entry.etype.is_leaf() {
            self.leaves.remove(&NameKey::new(&name));
        }
        for (key, values) in self.attr_values.iter_mut() {
            if let Some(AttrValue::Text(t)) = values.remove(&id) {
                if self.attributes.get(key).is_some_and(|d| d.kind == AttributeKind::Alias) {
                    self.aliases.remove(&NameKey::new(&t));
                }
            }
        }
        true
    }

    /// Maintains the automatic `Leaves` hierarchy. Like the reference server it is created
    /// with the first alternate hierarchy and then kept (even when the
    /// alternates are deleted again); it always lists every live leaf.
    fn sync_leaves_hierarchy(&mut self) {
        let alternates = self.hierarchies.keys().filter(|k| !is_leaves_key(k)).count() > 1;
        let leaves_key = NameKey::new(LEAVES_HIERARCHY);
        // (Listed where it was made, as on the reference server.)
        if self.hierarchies.contains_key(&leaves_key) {
            return;
        }
        if !alternates {
            return;
        }
        let mut h = Hierarchy::new(LEAVES_HIERARCHY);
        for (id, e) in self.pool.iter().enumerate() {
            if e.alive && e.etype.is_leaf() {
                h.insert_member(id as ElementId, self.leaf_key(&e.name), true);
            }
        }
        self.hierarchies.insert(leaves_key, h);
    }

    /// Adds `child` under `parent`. Like the reference server, a numeric parent that belongs
    /// to this hierarchy only is converted to a consolidated element; its id
    /// is returned so its stored cells can be purged.
    pub fn add_edge(&mut self, hierarchy: &str, parent: &str, child: &str, weight: f64) -> Result<Option<ElementId>> {
        self.forget();
        if !weight.is_finite() {
            return Err(Error::invalid("edge weight must be finite"));
        }
        self.editable_hierarchy(hierarchy)?;
        let p = self.lookup(hierarchy, parent)?;
        let c = self.lookup(hierarchy, child)?;
        let hkey = NameKey::new(hierarchy);
        let (pname, cname) = (self.pool[p as usize].name.clone(), self.pool[c as usize].name.clone());
        if self.pool[c as usize].etype == ElementType::String {
            return Err(Error::TextComponent(cname.to_string()));
        }
        let mut converted = None;
        match self.pool[p as usize].etype {
            ElementType::Consolidated => {}
            ElementType::String => {
                return Err(Error::LeafTypeConflict(format!("string element '{pname}' cannot have children")))
            }
            ElementType::Numeric => {
                let shared = self.hierarchies.iter().any(|(k, h)| !is_leaves_key(k) && *k != hkey && h.contains(p));
                if shared {
                    return Err(Error::LeafConsolidation(pname.to_string()));
                }
                converted = Some((p, owner(&hkey)?));
            }
        }
        {
            let h = self.hierarchies.get_mut(&hkey).expect("checked");
            if h.is_ancestor(c, p) {
                return Err(Error::Cycle { parent: pname.to_string(), child: cname.to_string() });
            }
            // (Through the child's parents: a parent may have a million
            // children, a child has few parents.)
            if h.parents(c).contains(&p) {
                return Err(Error::DuplicateEdge { parent: pname.to_string(), child: cname.to_string() });
            }
            Arc::make_mut(h.children.or_default(p)).push((c, weight));
            h.parents.add(c, p);
        }
        if let Some((id, owner)) = converted {
            let entry = self.pool.at_mut(id as usize);
            entry.etype = ElementType::Consolidated;
            entry.hierarchy = Some(owner);
            // (No longer a leaf of the dimension: each hierarchy that has it
            // finds it by name itself.)
            let key = NameKey::new(&pname);
            for h in self.hierarchies.values_mut() {
                if h.contains(id) && !h.is_leaves() {
                    h.by_name.insert(key.clone(), id);
                }
            }
            self.leaves.remove(&NameKey::new(&pname));
            if let Some(lh) = self.leaves_hierarchy_mut() {
                lh.remove_member(id, &pname);
            }
        }
        Ok(converted.map(|(id, _)| id))
    }

    pub fn set_edge_weight(&mut self, hierarchy: &str, parent: &str, child: &str, weight: f64) -> Result<()> {
        self.forget();
        if !weight.is_finite() {
            return Err(Error::invalid("edge weight must be finite"));
        }
        self.editable_hierarchy(hierarchy)?;
        let p = self.lookup(hierarchy, parent)?;
        let c = self.lookup(hierarchy, child)?;
        let h = self.editable_hierarchy(hierarchy)?;
        let slot = h
            .children
            .get_mut(&p)
            .and_then(|kids| Arc::make_mut(kids).iter_mut().find(|(k, _)| *k == c))
            .ok_or_else(|| Error::not_found("Edge", format!("{parent},{child}")))?;
        slot.1 = weight;
        Ok(())
    }

    /// Sorts every hierarchy: the children of each consolidation by name
    /// (`components` = `ByName`), then the elements `ByName`, `ByLevel` (stable
    /// by level) or `ByHierarchy` (each root followed by its descendants,
    /// depth first). Names compare as element names do (case and spaces
    /// ignored).
    pub fn sort(&mut self, elements: &str, elements_descending: bool, components: &str, components_descending: bool) {
        self.forget();
        let names: Vec<NameKey> = self.pool.iter().map(|e| NameKey::new(&e.name)).collect();
        let hnames: Vec<NameKey> = self.hierarchies.keys().cloned().collect();
        for hk in hnames {
            let levels: FxHashMap<ElementId, u32> = {
                let h = &self.hierarchies[&hk];
                let levels = self.levels(h);
                h.members().map(|id| (id, levels.of(id))).collect()
            };
            let h = self.hierarchies.get_mut(&hk).expect("listed");
            if h.is_leaves() {
                continue;
            }
            if components.eq_ignore_ascii_case("ByName") {
                let with_children: Vec<ElementId> = h.children.iter().map(|(p, _)| *p).collect();
                for p in with_children {
                    let kids = Arc::make_mut(h.children.get_mut(&p).expect("listed"));
                    kids.sort_by(|a, b| {
                        let o = names[a.0 as usize].cmp(&names[b.0 as usize]);
                        if components_descending {
                            o.reverse()
                        } else {
                            o
                        }
                    });
                }
            }
            let mut members: Vec<ElementId> = h.members.iter().copied().collect();
            match elements.to_ascii_lowercase().as_str() {
                "byname" => members.sort_by(|a, b| {
                    let o = names[*a as usize].cmp(&names[*b as usize]);
                    if elements_descending {
                        o.reverse()
                    } else {
                        o
                    }
                }),
                "bylevel" => members.sort_by(|a, b| {
                    let o = levels.get(a).cmp(&levels.get(b));
                    if elements_descending {
                        o.reverse()
                    } else {
                        o
                    }
                }),
                "byhierarchy" => {
                    let mut out = Vec::with_capacity(members.len());
                    let mut seen = rustc_hash::FxHashSet::default();
                    let roots: Vec<ElementId> =
                        members.iter().copied().filter(|id| h.parents(*id).is_empty()).collect();
                    for r in roots {
                        let mut stack = vec![r];
                        while let Some(id) = stack.pop() {
                            if !seen.insert(id) {
                                continue;
                            }
                            out.push(id);
                            if let Some(kids) = h.children.get(&id) {
                                stack.extend(kids.iter().rev().map(|(k, _)| *k));
                            }
                        }
                    }
                    out.extend(members.iter().copied().filter(|id| !seen.contains(id)));
                    members = out;
                }
                _ => {}
            }
            h.members = members.into_iter().collect();
            h.places_cache = std::sync::OnceLock::new();
            h.leaf_cache.write().clear();
        }
    }

    /// Sets the level names (by depth) and default member of a hierarchy.
    pub fn set_hierarchy_properties(
        &mut self,
        hierarchy: &str,
        level_names: &[String],
        default_member: Option<&str>,
    ) -> Result<()> {
        let h = self.editable_hierarchy(hierarchy)?;
        h.level_names = level_names.to_vec();
        while h.level_names.last().is_some_and(String::is_empty) {
            h.level_names.pop();
        }
        h.default_member = default_member.filter(|d| !d.is_empty()).map(str::to_string);
        Ok(())
    }

    /// Puts the named elements first in the hierarchy, in the given order;
    /// the others follow in their current order.
    pub fn reorder_elements(&mut self, hierarchy: &str, names: &[String]) -> Result<()> {
        self.forget();
        let mut first: Vec<ElementId> = Vec::with_capacity(names.len());
        let mut named: FxHashSet<ElementId> = FxHashSet::default();
        for n in names {
            let id = self.lookup(hierarchy, n)?;
            if named.insert(id) {
                first.push(id);
            }
        }
        let h = self.editable_hierarchy(hierarchy)?;
        let rest: Vec<ElementId> = h.members.iter().copied().filter(|id| !named.contains(id)).collect();
        h.members = first.into_iter().chain(rest).collect();
        h.places_cache = std::sync::OnceLock::new();
        h.leaf_cache.write().clear();
        Ok(())
    }

    /// Puts each element of a pair before the other, one pair after the
    /// other; one that is not there changes nothing.
    pub fn place_elements(&mut self, hierarchy: &str, places: &[(String, String)]) -> Result<()> {
        self.forget();
        let mut pairs: Vec<(ElementId, ElementId)> = Vec::with_capacity(places.len());
        for (name, before) in places {
            if let (Ok(e), Ok(b)) = (self.lookup(hierarchy, name), self.lookup(hierarchy, before)) {
                if e != b {
                    pairs.push((e, b));
                }
            }
        }
        if pairs.is_empty() {
            return Ok(());
        }
        let h = self.hierarchies.get_mut(&NameKey::new(hierarchy)).expect("looked up in");
        // As a list of which follows which: a pair is four links.
        const END: ElementId = ElementId::MAX;
        let members: Vec<ElementId> = h.members.iter().copied().collect();
        let mut next: FxHashMap<ElementId, ElementId> = FxHashMap::default();
        let mut previous: FxHashMap<ElementId, ElementId> = FxHashMap::default();
        for (a, b) in
            std::iter::once(END).chain(members.iter().copied()).zip(members.iter().copied().chain(std::iter::once(END)))
        {
            next.insert(a, b);
            previous.insert(b, a);
        }
        for (e, b) in pairs {
            let (Some(&p), Some(&n)) = (previous.get(&e), next.get(&e)) else { continue };
            next.insert(p, n);
            previous.insert(n, p);
            let Some(&q) = previous.get(&b) else { continue };
            next.insert(q, e);
            previous.insert(e, q);
            next.insert(e, b);
            previous.insert(b, e);
        }
        let mut order = Vec::with_capacity(members.len());
        let mut at = END;
        while let Some(&e) = next.get(&at).filter(|e| **e != END) {
            order.push(e);
            at = e;
        }
        debug_assert_eq!(order.len(), members.len());
        h.members = order.into_iter().collect();
        h.places_cache = std::sync::OnceLock::new();
        h.leaf_cache.write().clear();
        Ok(())
    }

    pub fn remove_edge(&mut self, hierarchy: &str, parent: &str, child: &str) -> Result<()> {
        self.forget();
        self.editable_hierarchy(hierarchy)?;
        let p = self.lookup(hierarchy, parent)?;
        let c = self.lookup(hierarchy, child)?;
        let h = self.editable_hierarchy(hierarchy)?;
        let found = match h.children.get_mut(&p) {
            Some(kids) => {
                let kids = Arc::make_mut(kids);
                let before = kids.len();
                kids.retain(|(k, _)| *k != c);
                before != kids.len()
            }
            None => false,
        };
        if !found {
            return Err(Error::not_found("Edge", format!("{parent},{child}")));
        }
        if h.children.get(&p).is_some_and(|kids| kids.is_empty()) {
            h.children.remove(&p);
        }
        h.parents.remove(c, p);
        Ok(())
    }

    // ----- attributes -----

    pub fn attributes(&self) -> impl ExactSizeIterator<Item = &AttributeDef> {
        self.attributes.values()
    }

    pub fn attribute(&self, name: &str) -> Option<&AttributeDef> {
        crate::name::with_key(name, |k| self.attributes.get(k))
    }

    /// Adds a public subset. Static subsets may only name existing elements.
    pub fn add_subset(&mut self, hierarchy: &str, subset: Subset) -> Result<()> {
        validate_name("Subset", &subset.name)?;
        let key = NameKey::new(&subset.name);
        let hname = self.hierarchy_or_err(hierarchy)?.name().to_string();
        for e in &subset.elements {
            self.lookup(&hname, e)?;
        }
        let h = self.hierarchies.get_mut(&NameKey::new(&hname)).expect("checked");
        if h.subsets.contains_key(&key) {
            return Err(Error::exists("Subset", subset.name.clone()));
        }
        h.subsets.insert(key, subset);
        Ok(())
    }

    /// Puts elements into a static subset as it is now, before the listing
    /// at index `at` or at the end (a dynamic one is refused: its elements
    /// are what its expression gives).
    pub fn add_subset_elements(
        &mut self,
        hierarchy: &str,
        name: &str,
        elements: &[String],
        at: Option<usize>,
    ) -> Result<()> {
        let hname = self.hierarchy_or_err(hierarchy)?.name().to_string();
        for e in elements {
            self.lookup(&hname, e)?;
        }
        let h = self.hierarchies.get_mut(&NameKey::new(&hname)).expect("checked");
        let sub = h.subsets.get_mut(&NameKey::new(name)).ok_or_else(|| Error::not_found("Subset", name))?;
        add_to_static_subset(sub, elements, at)
    }

    /// Takes elements out of a static subset as it is now (`None`: all of
    /// them; see `kept_in_static_subset`). `at`, with one element given:
    /// only one listing of it (see `kept_without_one_listing`).
    pub fn remove_subset_elements(
        &mut self,
        hierarchy: &str,
        name: &str,
        elements: Option<&[String]>,
        at: Option<usize>,
    ) -> Result<()> {
        let h = self.hierarchy_or_err(hierarchy)?;
        let hname = h.name().to_string();
        let sub = h.subsets.get(&NameKey::new(name)).ok_or_else(|| Error::not_found("Subset", name))?;
        let kept = match (at, elements) {
            (Some(at), Some([one])) => kept_without_one_listing(self, h, sub, one, at)?,
            (Some(_), _) => {
                return Err(Error::invalid(format!(
                    "Subset '{name}': a listing at a place is taken out of one element"
                )))
            }
            (None, _) => kept_in_static_subset(self, h, sub, elements)?,
        };
        let h = self.hierarchies.get_mut(&NameKey::new(&hname)).expect("checked");
        h.subsets.get_mut(&NameKey::new(name)).expect("checked").elements = kept;
        Ok(())
    }

    /// Makes a subset (static or dynamic) a list of every element of its
    /// hierarchy as it is now, in the hierarchy's order.
    pub fn set_subset_all(&mut self, hierarchy: &str, name: &str) -> Result<()> {
        let h = self.hierarchy_or_err(hierarchy)?;
        let hname = h.name().to_string();
        if h.subset(name).is_none() {
            return Err(Error::not_found("Subset", name));
        }
        let all: Vec<String> =
            (0..h.len()).filter_map(|i| h.member_at(i)).map(|id| self.element_name(id).to_string()).collect();
        let h = self.hierarchies.get_mut(&NameKey::new(&hname)).expect("checked");
        let sub = h.subsets.get_mut(&NameKey::new(name)).expect("checked");
        sub.expression = None;
        sub.elements = all;
        Ok(())
    }

    pub fn remove_subset(&mut self, hierarchy: &str, name: &str) -> Result<()> {
        let h = self
            .hierarchies
            .get_mut(&NameKey::new(hierarchy))
            .ok_or_else(|| Error::not_found("Hierarchy", hierarchy))?;
        h.subsets.shift_remove(&NameKey::new(name)).map(|_| ()).ok_or_else(|| Error::not_found("Subset", name))
    }

    pub fn add_attribute(&mut self, name: &str, kind: AttributeKind) -> Result<()> {
        validate_name("ElementAttribute", name)?;
        let key = NameKey::new(name);
        if self.attributes.contains_key(&key) {
            return Err(Error::exists("ElementAttribute", name));
        }
        self.attributes.insert(key, AttributeDef { name: name.to_string(), kind });
        Ok(())
    }

    /// Puts an attribute after another (before all of them: an empty name).
    pub fn place_attribute(&mut self, name: &str, after: &str) -> Result<()> {
        let missing = |n: &str| Error::not_found("ElementAttribute", n);
        let from = self.attributes.get_index_of(&NameKey::new(name)).ok_or_else(|| missing(name))?;
        let to = match after {
            "" => 0,
            after => {
                let at = self.attributes.get_index_of(&NameKey::new(after)).ok_or_else(|| missing(after))?;
                if at < from {
                    at + 1
                } else {
                    at
                }
            }
        };
        self.attributes.move_index(from, to);
        Ok(())
    }

    pub fn remove_attribute(&mut self, name: &str) -> Result<()> {
        let key = NameKey::new(name);
        let def = self.attributes.shift_remove(&key).ok_or_else(|| Error::not_found("ElementAttribute", name))?;
        if let Some(values) = self.attr_values.remove(&key) {
            if def.kind == AttributeKind::Alias {
                for v in values.values() {
                    if let AttrValue::Text(t) = v {
                        self.aliases.remove(&NameKey::new(t));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn attribute_value(&self, attr: &str, id: ElementId) -> Option<&AttrValue> {
        crate::name::with_key(attr, |k| self.attr_values.get(k))?.get(&id)
    }

    /// All attribute values of an element, in attribute definition order.
    pub fn element_attributes(&self, id: ElementId) -> impl Iterator<Item = (&AttributeDef, Option<&AttrValue>)> {
        self.attributes.iter().map(move |(k, def)| (def, self.attr_values.get(k).and_then(|m| m.get(&id))))
    }

    /// Sets (or with `None` clears) an attribute value. Values may be set
    /// on consolidated elements too. An empty text clears; so does a numeric
    /// 0, unless `keep_zero` (`Engine.KeepNumericAttributeZeros`: kept, as
    /// the reference server keeps it, and shown where an attribute never set
    /// is left out).
    pub fn set_attribute(
        &mut self,
        id: ElementId,
        attr: &str,
        value: Option<AttrValue>,
        keep_zero: bool,
    ) -> Result<()> {
        let key = NameKey::new(attr);
        let def = self.attributes.get(&key).ok_or_else(|| Error::not_found("ElementAttribute", attr))?.clone();
        if self.element(id).is_none() {
            return Err(Error::not_found("Element", format!("#{id}")));
        }
        let value = match (def.kind, value) {
            (_, None) => None,
            (AttributeKind::Numeric, Some(AttrValue::Number(n))) => {
                (n != 0.0 || keep_zero).then_some(AttrValue::Number(n))
            }
            (AttributeKind::Numeric, Some(AttrValue::Text(t))) => {
                if t.trim().is_empty() {
                    None
                } else {
                    let n: f64 = t
                        .trim()
                        .parse()
                        .map_err(|_| Error::TypeMismatch(format!("attribute '{attr}' is numeric, got {t:?}")))?;
                    (n != 0.0 || keep_zero).then_some(AttrValue::Number(n))
                }
            }
            (_, Some(AttrValue::Text(t))) => (!t.is_empty()).then_some(AttrValue::Text(t)),
            (_, Some(AttrValue::Number(n))) => Some(AttrValue::Text(format_number(n))),
        };
        if def.kind == AttributeKind::Alias {
            if let Some(AttrValue::Text(new)) = &value {
                let nk = NameKey::new(new);
                if self.aliases.get(&nk).is_some_and(|&other| other != id) {
                    return Err(Error::exists("Alias", new.clone()));
                }
                if self.hierarchies.values().any(|h| self.named_in(h, &nk).is_some_and(|e| e != id)) {
                    return Err(Error::exists("Element", new.clone()));
                }
            }
            if let Some(AttrValue::Text(old)) = self.attr_values.get(&key).and_then(|m| m.get(&id)) {
                self.aliases.remove(&NameKey::new(old));
            }
            if let Some(AttrValue::Text(new)) = &value {
                self.aliases.insert(NameKey::new(new), id);
            }
        }
        let values = self.attr_values.entry(key).or_default();
        match value {
            Some(v) => {
                values.insert(id, v);
            }
            None => {
                values.remove(&id);
            }
        }
        Ok(())
    }

    // ----- image support -----

    /// The dimension as the pieces an image holds it in (see
    /// `DimensionPiece`), in the order `DimensionBuilder` takes them. (The
    /// whole dimension was copied into one structure, every name, member,
    /// edge and attribute value of it, for every checkpoint: memory audit
    /// 18.)
    pub(crate) fn pieces(&self, emit: &mut dyn FnMut(DimensionPiece) -> Result<()>) -> Result<()> {
        emit(DimensionPiece::Start {
            name: self.name.clone(),
            attributes: self.attributes.values().cloned().collect(),
        })?;
        in_pieces(self.pool.iter().cloned(), |p| emit(DimensionPiece::Elements(p)))?;
        for h in self.hierarchies.values() {
            emit(DimensionPiece::Hierarchy {
                name: h.name.clone(),
                subsets: h.subsets.values().cloned().collect(),
                level_names: h.level_names.clone(),
                default_member: h.default_member.clone(),
            })?;
            in_pieces(h.members.iter().copied(), |p| emit(DimensionPiece::Members(p)))?;
            in_pieces(h.edges().map(|e| (e.parent, e.child, e.weight)), |p| emit(DimensionPiece::Edges(p)))?;
        }
        for (i, key) in self.attributes.keys().enumerate() {
            let Some(values) = self.attr_values.get(key) else { continue };
            // (By element, for an image that is the same for the same
            // dimension.)
            let mut sorted: Vec<(ElementId, &AttrValue)> = values.iter().map(|(id, v)| (*id, v)).collect();
            sorted.sort_by_key(|(id, _)| *id);
            in_pieces(sorted.into_iter().map(|(id, v)| (id, v.clone())), |p| {
                emit(DimensionPiece::AttrValues(i as u32, p))
            })?;
        }
        Ok(())
    }
}

/// At most this many elements, members, edges or attribute values go in a
/// piece.
const PIECE: usize = 1 << 16;

fn in_pieces<T>(items: impl Iterator<Item = T>, mut emit: impl FnMut(Vec<T>) -> Result<()>) -> Result<()> {
    let mut piece = Vec::new();
    for item in items {
        piece.push(item);
        if piece.len() == PIECE {
            emit(std::mem::take(&mut piece))?;
        }
    }
    if !piece.is_empty() {
        emit(piece)?;
    }
    Ok(())
}

/// A piece of a dimension as images hold it: `Start`, the elements by id,
/// then each hierarchy (its members in order, its edges), then the
/// attribute values (by the attribute's place among `Start`'s).
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum DimensionPiece {
    Start { name: String, attributes: Vec<AttributeDef> },
    Elements(Vec<ElementEntry>),
    Hierarchy { name: String, subsets: Vec<Subset>, level_names: Vec<String>, default_member: Option<String> },
    Members(Vec<ElementId>),
    Edges(Vec<(ElementId, ElementId, f64)>),
    AttrValues(u32, Vec<(ElementId, AttrValue)>),
}

/// Makes a dimension from its pieces, as they come.
pub(crate) struct DimensionBuilder {
    dim: Dimension,
    /// The hierarchy whose members and edges are coming.
    hierarchy: Option<Hierarchy>,
}

impl DimensionBuilder {
    pub(crate) fn new(name: String, attributes: Vec<AttributeDef>) -> Self {
        let mut dim = Dimension {
            name,
            pool: PartVec::default(),
            leaves: PartMap::default(),
            hierarchies: IndexMap::default(),
            attributes: IndexMap::default(),
            attr_values: FxHashMap::default(),
            aliases: PartMap::default(),
            detached: FxHashMap::default(),
            version: next_version(),
            levels: LevelCache::default(),
            leaf_lists: LeafLists::default(),
            ruled: None,
        };
        for def in attributes {
            let key = NameKey::new(&def.name);
            dim.attr_values.insert(key.clone(), PartMap::default());
            dim.attributes.insert(key, def);
        }
        DimensionBuilder { dim, hierarchy: None }
    }

    pub(crate) fn add(&mut self, piece: DimensionPiece) -> Result<()> {
        let no_hierarchy = || Error::Stored("image: members before their hierarchy".into());
        match piece {
            DimensionPiece::Start { .. } => return Err(Error::Stored("image: a dimension inside another".into())),
            DimensionPiece::Elements(entries) => {
                for e in entries {
                    if e.alive && e.etype.is_leaf() {
                        self.dim.leaves.insert(NameKey::of(&e.name), self.dim.pool.len() as ElementId);
                    }
                    self.dim.pool.push(e);
                }
            }
            DimensionPiece::Hierarchy { name, subsets, level_names, default_member } => {
                self.close();
                let mut h = Hierarchy::new(&name);
                for s in subsets {
                    h.subsets.insert(NameKey::new(&s.name), s);
                }
                h.level_names = level_names;
                h.default_member = default_member;
                self.hierarchy = Some(h);
            }
            DimensionPiece::Members(ids) => {
                let h = self.hierarchy.as_mut().ok_or_else(no_hierarchy)?;
                for id in ids {
                    let entry = self
                        .dim
                        .pool
                        .get(id as usize)
                        .ok_or_else(|| Error::Stored(format!("image: bad element id {id}")))?;
                    let leaf = entry.etype.is_leaf();
                    let key = match leaf {
                        true => self.dim.leaf_key(&entry.name),
                        false => NameKey::of(&entry.name),
                    };
                    h.insert_member(id, key, leaf);
                }
            }
            DimensionPiece::Edges(edges) => {
                let h = self.hierarchy.as_mut().ok_or_else(no_hierarchy)?;
                for (p, c, w) in edges {
                    Arc::make_mut(h.children.or_default(p)).push((c, w));
                    h.parents.add(c, p);
                }
            }
            DimensionPiece::AttrValues(attribute, values) => {
                let unknown = || Error::Stored(format!("image: values of an unknown attribute {attribute}"));
                let (key, def) = self.dim.attributes.get_index(attribute as usize).ok_or_else(unknown)?;
                let alias = def.kind == AttributeKind::Alias;
                let map = self.dim.attr_values.get_mut(key).ok_or_else(unknown)?;
                for (id, v) in values {
                    if alias {
                        if let AttrValue::Text(t) = &v {
                            self.dim.aliases.insert(NameKey::new(t), id);
                        }
                    }
                    map.insert(id, v);
                }
            }
        }
        Ok(())
    }

    fn close(&mut self) {
        if let Some(h) = self.hierarchy.take() {
            self.dim.hierarchies.insert(NameKey::new(&h.name), h);
        }
    }

    pub(crate) fn finish(mut self) -> Dimension {
        self.close();
        self.dim
    }

    /// The dimension put together again from its own pieces.
    #[cfg(test)]
    fn rebuilt(d: &Dimension) -> Dimension {
        let mut builder: Option<DimensionBuilder> = None;
        d.pieces(&mut |piece| match (piece, &mut builder) {
            (DimensionPiece::Start { name, attributes }, _) => {
                builder = Some(DimensionBuilder::new(name, attributes));
                Ok(())
            }
            (piece, Some(b)) => b.add(piece),
            (_, None) => unreachable!(),
        })
        .unwrap();
        builder.unwrap().finish()
    }
}

pub(crate) use crate::scalar::number_text as format_number;

/// The owner of a hierarchy's consolidations (see [`Owner`]).
fn owner(key: &NameKey) -> Result<Owner> {
    Owner::of(key).ok_or_else(|| Error::invalid("too many hierarchy names have owned consolidations"))
}

/// What the element functions of rules and of processes ask of a
/// hierarchy (`DIMIX`, `ELPAR`, `ELISANC`, ...). Each language finds the
/// dimension, the hierarchy and the elements its own way (they differ in
/// what a name may be) and asks here: the answers were written out twice,
/// line for line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElementFn {
    /// `DIMIX`: the place of an element, from 1 (0: none).
    Index,
    /// `DIMNM`: the element at a place.
    Name,
    /// `DIMSIZ`: how many elements there are.
    Size,
    /// `DTYPE`: `N`, `S` or `C`.
    Type,
    /// `ELLEV`: the element's level (0: a leaf).
    Level,
    /// `ELPARN`, `ELCOMPN`: how many parents, or components, it has.
    ParentCount,
    ChildCount,
    /// `ELPAR`, `ELCOMP`: its parent, or component, at a place.
    Parent,
    Child,
    /// `ELISANC(a, b)`: whether `a` is above `b` (not itself).
    IsAncestor,
    /// `ELISPAR(a, b)`: whether `a` is a parent of `b`.
    IsParent,
    /// `ELISCOMP(a, b)`: whether `a` is a component of `b`.
    IsComponent,
    /// `ELWEIGHT(a, b)`: the weight of `b` in `a`.
    Weight,
}

/// What an element function gives.
#[derive(Debug, Clone, PartialEq)]
pub enum ElementAnswer {
    Num(f64),
    Text(String),
}

impl ElementFn {
    /// The function of a name (in upper case), if it is one of these.
    pub fn named(name: &str) -> Option<ElementFn> {
        Some(match name {
            "DIMIX" => ElementFn::Index,
            "DIMNM" => ElementFn::Name,
            "DIMSIZ" => ElementFn::Size,
            "DTYPE" => ElementFn::Type,
            "ELLEV" => ElementFn::Level,
            "ELPARN" => ElementFn::ParentCount,
            "ELCOMPN" => ElementFn::ChildCount,
            "ELPAR" => ElementFn::Parent,
            "ELCOMP" => ElementFn::Child,
            "ELISANC" => ElementFn::IsAncestor,
            "ELISPAR" => ElementFn::IsParent,
            "ELISCOMP" => ElementFn::IsComponent,
            "ELWEIGHT" => ElementFn::Weight,
            _ => return None,
        })
    }

    /// Whether the function gives text (a number otherwise).
    pub fn gives_text(self) -> bool {
        matches!(self, ElementFn::Name | ElementFn::Type | ElementFn::Parent | ElementFn::Child)
    }

    /// What the function gives where there is nothing to ask (no such
    /// dimension, hierarchy or element): no text, or zero.
    pub fn nothing(self) -> ElementAnswer {
        if self.gives_text() {
            ElementAnswer::Text(String::new())
        } else {
            ElementAnswer::Num(0.0)
        }
    }

    /// The function's answer in a hierarchy: `a` is the element it is
    /// asked about (the first of two for the functions of two), `b` the
    /// second, `place` the place counted from 1 (`DIMNM`, `ELPAR`,
    /// `ELCOMP`). An element that was not found is `None`.
    pub fn answer(
        self,
        d: &Dimension,
        h: &Hierarchy,
        a: Option<ElementId>,
        b: Option<ElementId>,
        place: usize,
    ) -> ElementAnswer {
        use ElementAnswer::{Num, Text};
        // Place 0 is no element's: the name asked for there is the empty
        // text, as for a place past the end. (Read as place 1, "the period
        // before" by index, `DIMNM(d, DIMIX(d, !d) - 1)`, was the first
        // period itself at the first period: counted twice, or a cell that
        // reads itself.)
        if place == 0 && matches!(self, ElementFn::Name | ElementFn::Parent | ElementFn::Child) {
            return Text(String::new());
        }
        let at = place.max(1) - 1;
        let name = |e: Option<ElementId>| Text(e.map(|e| d.element_name(e).to_string()).unwrap_or_default());
        match self {
            ElementFn::Size => Num(h.len() as f64),
            ElementFn::Name => name(h.member_at(at)),
            _ => {
                let Some(a) = a else { return self.nothing() };
                match self {
                    ElementFn::Index => Num(h.index_of(a).map_or(0.0, |i| (i + 1) as f64)),
                    ElementFn::Type => Text(
                        match d.element_type(a) {
                            ElementType::Numeric => "N",
                            ElementType::String => "S",
                            ElementType::Consolidated => "C",
                        }
                        .into(),
                    ),
                    ElementFn::Level => Num(f64::from(d.element_level(h, a))),
                    ElementFn::ParentCount => Num(h.parents(a).len() as f64),
                    ElementFn::ChildCount => Num(h.children(a).len() as f64),
                    ElementFn::Parent => name(h.parents(a).get(at).copied()),
                    ElementFn::Child => name(h.children(a).get(at).map(|(c, _)| *c)),
                    _ => {
                        let Some(b) = b else { return self.nothing() };
                        Num(match self {
                            // (Not an ancestor of itself, as on the reference server.)
                            ElementFn::IsAncestor => f64::from(u8::from(a != b && h.is_ancestor(a, b))),
                            ElementFn::IsParent => f64::from(u8::from(h.parents(b).contains(&a))),
                            ElementFn::IsComponent => f64::from(u8::from(h.parents(a).contains(&b))),
                            _ => h.children(a).iter().find(|(c, _)| *c == b).map_or(0.0, |(_, w)| *w),
                        })
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn period() -> Dimension {
        let mut d = Dimension::new("Period").unwrap();
        for m in ["Jan", "Feb", "Mar"] {
            d.add_element("Period", m, ElementType::Numeric).unwrap();
        }
        d.add_element("Period", "Q1", ElementType::Consolidated).unwrap();
        for m in ["Jan", "Feb", "Mar"] {
            d.add_edge("Period", "Q1", m, 1.0).unwrap();
        }
        d
    }

    /// A consolidation whose leaves each count once is marked so with its
    /// leaves, the first time they are listed and each time after; a
    /// weight other than 1, or a leaf reached twice, takes the mark away,
    /// also from the consolidations above, as soon as the hierarchy changes.
    #[test]
    fn a_consolidation_of_leaves_counted_once_is_marked() {
        let mut d = period();
        let (q1, jan) = (d.lookup("Period", "Q1").unwrap(), d.lookup("Period", "Jan").unwrap());
        assert!(d.leaf_weights(q1).unit() && d.leaf_weights(q1).unit() && d.leaf_weights(jan).unit());
        d.add_element("Period", "Year", ElementType::Consolidated).unwrap();
        d.add_edge("Period", "Year", "Q1", 1.0).unwrap();
        let year = d.lookup("Period", "Year").unwrap();
        assert!(d.leaf_weights(year).unit());
        // A leaf reached by two paths counts twice in the total above.
        d.add_edge("Period", "Year", "Jan", 1.0).unwrap();
        assert!(d.leaf_weights(q1).unit() && !d.leaf_weights(year).unit());
        assert_eq!(d.leaf_weights(year).iter().find(|(e, _)| *e == jan).unwrap().1, 2.0);
        // A weight that is not 1, beneath both.
        d.add_element("Period", "Returns", ElementType::Numeric).unwrap();
        d.add_edge("Period", "Q1", "Returns", -1.0).unwrap();
        assert!(!d.leaf_weights(q1).unit() && !d.leaf_weights(q1).unit() && !d.leaf_weights(year).unit());
        assert!(LeafWeights::None.unit());
    }

    /// A dimension changed twice in one transaction is changed in place the
    /// second time: what was worked out in between is forgotten.
    #[test]
    fn a_change_in_place_forgets_what_was_worked_out() {
        let mut d = period();
        let q1 = d.lookup("Period", "Q1").unwrap();
        assert_eq!(d.leaf_weights(q1).len(), 3);
        assert_eq!(d.default_hierarchy().unwrap().structure(), 0);
        d.add_element("Period", "Apr", ElementType::Numeric).unwrap();
        d.add_element("Period", "Half", ElementType::Consolidated).unwrap();
        d.add_edge("Period", "Q1", "Half", 1.0).unwrap();
        d.add_edge("Period", "Half", "Apr", 1.0).unwrap();
        assert_eq!(d.leaf_weights(q1).len(), 4);
        assert_eq!(d.default_hierarchy().unwrap().structure(), 2);
    }

    /// A leaf's name is keyed once for the dimension and every hierarchy
    /// the leaf is in, as built and as read back from a checkpoint; a name
    /// written as its key is shares its text with the key too; and an
    /// element's parents take no block of their own.
    #[test]
    fn a_leaf_is_keyed_once_for_all_its_hierarchies() {
        let mut d = Dimension::new("Berth").unwrap();
        d.add_hierarchy("By Quay").unwrap();
        for h in ["Berth", "By Quay"] {
            d.add_element(h, "North Mooring", ElementType::Numeric).unwrap();
            d.add_element(h, "south", ElementType::Numeric).unwrap();
        }
        let check = |d: &Dimension| {
            for (name, key) in [("North Mooring", "northmooring"), ("south", "south")] {
                let held = d.leaves.get_key(key).unwrap().as_str().as_ptr();
                assert_eq!(d.hierarchies.len(), 3);
                for h in d.hierarchies.values() {
                    // (Leaves are named by the dimension alone.)
                    assert!(h.by_name.get_key(key).is_none(), "{name} in {}", h.name);
                    assert_eq!(d.find_in(h, name), d.leaves.get(key).copied(), "{name} in {}", h.name);
                }
                let id = d.lookup("Berth", name).unwrap();
                assert_eq!(d.element_name(id), name);
                assert_eq!(d.element_name(id).as_ptr() == held, name == key);
            }
        };
        check(&d);
        check(&DimensionBuilder::rebuilt(&d));
        assert_eq!(std::mem::size_of::<Parents>(), std::mem::size_of::<Vec<ElementId>>());
    }

    /// Leaves are named by the dimension and found in a hierarchy by
    /// membership: one taken out of a hierarchy is no longer found there, a
    /// name a hierarchy has already is refused, and a leaf made a
    /// consolidation is found by name in each hierarchy that has it.
    #[test]
    fn leaves_are_found_in_a_hierarchy_by_membership() {
        let mut d = Dimension::new("Berth").unwrap();
        d.add_hierarchy("By Quay").unwrap();
        for h in ["Berth", "By Quay"] {
            for l in ["North", "South"] {
                d.add_element(h, l, ElementType::Numeric).unwrap();
            }
        }
        assert!(d.add_element("By Quay", "north", ElementType::Numeric).is_err(), "a name the hierarchy has");
        d.remove_element("By Quay", "South").unwrap();
        assert!(d.lookup("By Quay", "South").is_err());
        assert!(d.lookup("Berth", "South").is_ok());
        // A leaf of Berth alone under which another goes is a consolidation.
        d.add_element("Berth", "East", ElementType::Numeric).unwrap();
        d.add_element("Berth", "Pier", ElementType::Numeric).unwrap();
        d.add_edge("Berth", "East", "Pier", 1.0).unwrap();
        let east = d.lookup("Berth", "East").unwrap();
        assert_eq!(d.element_type(east), ElementType::Consolidated);
        assert_eq!(d.find_in(d.hierarchy("Berth").unwrap(), "EAST"), Some(east));
        assert!(d.lookup("By Quay", "East").is_err() && d.lookup("Leaves", "East").is_err());
        assert!(d.hierarchy("Berth").unwrap().by_name.get(&NameKey::new("pier")).is_none(), "a leaf");
    }

    /// An element names the hierarchy owning it in four bytes (an element
    /// takes 24 bytes, it took 40), kept through a leaf made a consolidation,
    /// an image's pieces and their bytes, and an earlier state of the
    /// dimension.
    #[test]
    fn an_element_names_its_owning_hierarchy_in_four_bytes() {
        assert_eq!(std::mem::size_of::<ElementEntry>(), 24);
        let mut d = Dimension::new("Berth").unwrap();
        d.add_hierarchy("By Quay").unwrap();
        for l in ["North", "South"] {
            d.add_element("By Quay", l, ElementType::Numeric).unwrap();
        }
        let quay = d.add_element("By Quay", "All Quays", ElementType::Consolidated).unwrap();
        d.add_edge("By Quay", "All Quays", "North", 1.0).unwrap();
        // A leaf of one hierarchy alone made a consolidation is that hierarchy's.
        d.add_element("Berth", "East", ElementType::Numeric).unwrap();
        d.add_element("Berth", "Pier", ElementType::Numeric).unwrap();
        d.add_edge("Berth", "East", "Pier", 1.0).unwrap();
        let east = d.lookup("Berth", "East").unwrap();
        let north = d.lookup("By Quay", "North").unwrap();
        let owner = |d: &Dimension, id| d.element(id).unwrap().hierarchy.map(|o| o.as_str().to_string());
        let owning = |d: &Dimension, id| d.owning_hierarchy(id).unwrap().name().to_string();
        assert_eq!(owner(&d, quay).as_deref(), Some("byquay"));
        assert_eq!(owner(&d, east).as_deref(), Some("berth"));
        assert_eq!(owner(&d, north), None);
        assert_eq!((owning(&d, quay), owning(&d, east)), ("By Quay".to_string(), "Berth".to_string()));
        let rebuilt = DimensionBuilder::rebuilt(&d);
        assert_eq!(owner(&rebuilt, quay).as_deref(), Some("byquay"));
        assert_eq!(owning(&rebuilt, quay), "By Quay");
        assert_eq!(rebuilt.element_as_in(&d, quay), Some(quay));
        assert_eq!(rebuilt.element_like(quay, "All Quays", ElementType::Consolidated, None), None, "a leaf it is not");
        let mut bytes = Vec::new();
        ciborium::into_writer(&d.element(quay).unwrap(), &mut bytes).unwrap();
        let back: ElementEntry = ciborium::from_reader(&bytes[..]).unwrap();
        assert_eq!(back.hierarchy, d.element(quay).unwrap().hierarchy);
        assert!(bytes.windows(6).any(|w| w == b"byquay"), "written as the name");
    }

    /// The members of a hierarchy are the elements put in and not taken
    /// out, in the order they were put in, and a copy changes apart.
    #[test]
    fn members_come_and_go() {
        let mut m: Members = [5, 70_000, 5, 64].into_iter().collect();
        assert_eq!((m.len(), m.iter().copied().collect::<Vec<_>>()), (3, vec![5, 70_000, 64]));
        assert!(m.contains(&5) && m.contains(&64) && m.contains(&70_000));
        assert!(!m.contains(&0) && !m.contains(&63) && !m.contains(&65) && !m.contains(&4_000_000));
        let before = m.clone();
        m.shift_remove(&70_000);
        m.shift_remove(&9);
        m.insert(6);
        assert_eq!(m.iter().copied().collect::<Vec<_>>(), vec![5, 64, 6]);
        assert!(!m.contains(&70_000) && m.contains(&6));
        assert!(before.contains(&70_000) && !before.contains(&6) && before.len() == 3);
    }

    /// An element's parents are the ones it was given, in their order,
    /// whether it has one (held in the table) or several (held beside it),
    /// through every way they come and go.
    #[test]
    fn parents_are_kept_in_order_as_they_come_and_go() {
        let mut t = ParentTable::default();
        assert!(t.of(7).is_empty());
        t.add(7, 3);
        assert_eq!(t.of(7), &[3]);
        t.add(7, 9);
        t.add(7, 5);
        assert_eq!(t.of(7), &[3, 9, 5]);
        t.remove(7, 4);
        t.remove(7, 3);
        assert_eq!(t.of(7), &[9, 5]);
        t.remove(7, 9);
        assert_eq!((t.of(7), t.several.len()), (&[5][..], 0));
        t.remove(7, 6);
        assert_eq!(t.of(7), &[5]);
        t.remove(7, 5);
        assert!(t.of(7).is_empty() && t.of(2).is_empty() && t.of(4000).is_empty());
        t.add(2, 8);
        t.add(2, 1);
        assert_eq!((t.take(2).as_slice(), t.of(2), t.several.len()), (&[8, 1][..], &[][..], 0));
        t.add(2, 6);
        assert_eq!((t.take(2).as_slice(), t.take(2).len(), t.take(90).len()), (&[6][..], 0, 0));
        // A copy shares the table and changes apart.
        t.add(1500, 2);
        let mut copy = t.clone();
        copy.add(1500, 4);
        copy.add(3, 1);
        assert_eq!((t.of(1500), copy.of(1500), t.of(3).len(), copy.of(3)), (&[2][..], &[2, 4][..], 0, &[1][..]));
    }

    /// A copy and its original share their parts and change apart.
    #[test]
    fn copies_change_apart() {
        let mut d = Dimension::new("Big").unwrap();
        d.add_element("Big", "All", ElementType::Consolidated).unwrap();
        for i in 0..5000 {
            d.add_element("Big", &format!("e{i}"), ElementType::Numeric).unwrap();
            d.add_edge("Big", "All", &format!("e{i}"), 1.0).unwrap();
        }
        d.add_attribute("Label", AttributeKind::Alias).unwrap();
        let e7 = d.lookup("Big", "e7").unwrap();
        d.set_attribute(e7, "Label", Some(AttrValue::Text("seven".into())), false).unwrap();
        let before = d.clone();
        d.add_element("Big", "new", ElementType::Numeric).unwrap();
        d.add_edge("Big", "All", "new", 2.0).unwrap();
        d.remove_edge("Big", "All", "e9").unwrap();
        assert!(d.remove_element("Big", "e7").unwrap().is_some());
        let all = d.lookup("Big", "All").unwrap();
        assert_eq!(d.leaf_weights(all).len(), 4999);
        assert!(d.lookup("Big", "seven").is_err());
        assert!(d.lookup("Big", "e7").is_err());
        assert!(d.lookup("Big", "NEW").is_ok());
        assert_eq!(d.default_hierarchy().unwrap().len(), 5001);
        // The original is as it was.
        assert_eq!(before.leaf_weights(all).len(), 5000);
        assert_eq!(before.lookup("Big", "seven").unwrap(), e7);
        assert!(before.lookup("Big", "new").is_err());
        assert_eq!(before.default_hierarchy().unwrap().len(), 5001);
        let e9 = before.lookup("Big", "e9").unwrap();
        assert_eq!(before.default_hierarchy().unwrap().parents(e9), &[all]);
        assert!(d.default_hierarchy().unwrap().parents(e9).is_empty());
    }

    /// A consolidation whose leaves all count once holds their ids alone,
    /// and consolidations over the same leaves share one list: a total of
    /// one child, the same rollup in another hierarchy. Other weights keep
    /// their weights.
    #[test]
    fn leaf_lists_of_unit_weights_are_ids_held_once() {
        let mut d = Dimension::new("D").unwrap();
        d.add_hierarchy("Alt").unwrap();
        for h in ["D", "Alt"] {
            for c in ["Total", "Sub"] {
                d.add_element(h, c, ElementType::Consolidated).unwrap();
            }
            for l in ["a", "b", "c"] {
                d.add_element(h, l, ElementType::Numeric).unwrap();
                d.add_edge(h, "Sub", l, 1.0).unwrap();
            }
            d.add_edge(h, "Total", "Sub", 1.0).unwrap();
        }
        d.add_element("Alt", "Net", ElementType::Consolidated).unwrap();
        d.add_edge("Alt", "Net", "a", 1.0).unwrap();
        d.add_edge("Alt", "Net", "b", -1.0).unwrap();
        let list = |h: &str, n: &str| d.leaf_weights(d.lookup(h, n).unwrap());
        let (LeafWeights::Unit(total), LeafWeights::Unit(sub), LeafWeights::Unit(alt)) =
            (list("D", "Total"), list("D", "Sub"), list("Alt", "Total"))
        else {
            panic!("lists of ids");
        };
        assert_eq!(total.len(), 3);
        assert!(Arc::ptr_eq(&total, &sub), "a total of one child");
        assert!(Arc::ptr_eq(&total, &alt), "the same rollup in another hierarchy");
        let net = list("Alt", "Net");
        assert!(matches!(net, LeafWeights::Weighted(_)) && !net.unit());
        let (a, b) = (d.lookup("D", "a").unwrap(), d.lookup("D", "b").unwrap());
        assert_eq!(net.to_vec(), vec![(a, 1.0), (b, -1.0)]);
        assert_eq!((net.weight_of(b), net.position(b), net.weight_of(9999)), (Some(-1.0), Some(1), None));
        let one = list("D", "a");
        assert_eq!((one.len(), one.get(0), one.unit_ids()), (1, (a, 1.0), Some(&[a][..])));
    }

    #[test]
    fn leaf_expansion_with_weights() {
        let mut d = period();
        d.add_element("Period", "Net", ElementType::Consolidated).unwrap();
        d.add_edge("Period", "Net", "Q1", 1.0).unwrap();
        d.add_edge("Period", "Net", "Jan", -1.0).unwrap();
        let net = d.lookup("Period", "net").unwrap();
        let w = d.leaf_weights(net);
        let jan = d.lookup("Period", "Jan").unwrap();
        // Jan appears via Q1 (+1) and directly (-1) => 0.
        assert_eq!(w.iter().find(|(e, _)| *e == jan).unwrap().1, 0.0);
        assert_eq!(w.len(), 3);
        assert_eq!(d.default_hierarchy().unwrap().level(net), 2);
    }

    #[test]
    fn levels_taken_at_once_are_the_levels_asked_one_by_one() {
        let mut d = period();
        d.add_element("Period", "Net", ElementType::Consolidated).unwrap();
        d.add_edge("Period", "Net", "Q1", 1.0).unwrap();
        d.add_element("Period", "Hollow", ElementType::Consolidated).unwrap();
        let ids: Vec<ElementId> = d.default_hierarchy().unwrap().members().collect();
        let one_by_one: Vec<u32> = ids.iter().map(|id| d.element_level(d.default_hierarchy().unwrap(), *id)).collect();
        let h = d.default_hierarchy().unwrap();
        let levels = d.levels(h);
        assert_eq!(ids.iter().map(|id| levels.of(*id)).collect::<Vec<_>>(), one_by_one);
        assert_eq!(levels.max(), 2);
        assert_eq!(levels.of(d.lookup("Period", "Hollow").unwrap()), 1);
        // A change forgets them.
        d.add_element("Period", "Top", ElementType::Consolidated).unwrap();
        d.add_edge("Period", "Top", "Net", 1.0).unwrap();
        let h = d.default_hierarchy().unwrap();
        assert_eq!(d.levels(h).max(), 3);
        assert_eq!(d.element_level(h, d.lookup("Period", "Net").unwrap()), 2);
    }

    #[test]
    fn cycles_and_duplicates_rejected() {
        let mut d = period();
        d.add_element("Period", "Year", ElementType::Consolidated).unwrap();
        d.add_edge("Period", "Year", "Q1", 1.0).unwrap();
        assert!(matches!(d.add_edge("Period", "Q1", "Year", 1.0), Err(Error::Cycle { .. })));
        assert!(d.add_edge("Period", "Q1", "Q1", 1.0).is_err());
        assert!(matches!(d.add_edge("Period", "Year", "Q1", 2.0), Err(Error::DuplicateEdge { .. })));
        d.set_edge_weight("Period", "Year", "Q1", 0.5).unwrap();
        assert_eq!(d.default_hierarchy().unwrap().children(d.lookup("Period", "Year").unwrap())[0].1, 0.5);
    }

    #[test]
    fn numeric_parent_becomes_consolidated() {
        let mut d = period();
        let jan = d.lookup("Period", "Jan").unwrap();
        assert_eq!(d.add_edge("Period", "Jan", "Feb", 1.0).unwrap(), Some(jan));
        assert_eq!(d.element_type(jan), ElementType::Consolidated);
    }

    #[test]
    fn leaves_shared_across_hierarchies() {
        let mut d = period();
        assert_eq!(d.all_leaves_hierarchy_name(), "");
        d.add_hierarchy("Alt").unwrap();
        assert_eq!(d.all_leaves_hierarchy_name(), "Leaves");
        assert_eq!(d.hierarchies().last().unwrap().len(), 3);
        let jan_alt = d.add_element("Alt", "jan", ElementType::Numeric).unwrap();
        assert_eq!(jan_alt, d.lookup("Period", "Jan").unwrap());
        let q1_alt = d.add_element("Alt", "Q1", ElementType::Consolidated).unwrap();
        assert_ne!(q1_alt, d.lookup("Period", "Q1").unwrap());
        assert!(matches!(d.add_element("Alt", "Feb", ElementType::String), Err(Error::LeafTypeConflict(_))));
        let x = d.add_element("Leaves", "X", ElementType::Numeric).unwrap();
        assert!(d.lookup("Period", "X").is_err());
        assert_eq!(d.add_element("Period", "X", ElementType::Numeric).unwrap(), x);
        assert!(matches!(d.add_element("Leaves", "Q", ElementType::Consolidated), Err(Error::LeavesConsolidation)));
        assert!(matches!(d.add_element("Leaves", "Q1", ElementType::Numeric), Err(Error::LeafConsolidation(_))));
        assert!(matches!(d.add_element("Alt", "Feb", ElementType::Consolidated), Err(Error::LeafConsolidation(_))));
        // It stays in `Leaves`, and is the same when it is put back.
        assert_eq!(d.remove_element("Alt", "Jan").unwrap(), None);
        assert_eq!(d.remove_element("Period", "Jan").unwrap(), None);
        assert_eq!(d.hierarchy("Leaves").unwrap().len(), 4);
        assert_eq!(d.add_element("Period", "Jan", ElementType::Numeric).unwrap(), jan_alt);
        assert_eq!(d.remove_element("Leaves", "Jan").unwrap(), Some(jan_alt));
        assert!(d.lookup("Period", "Jan").is_err());
        assert_eq!(d.hierarchy("Leaves").unwrap().len(), 3);
        d.remove_hierarchy("Alt").unwrap();
        // Like the reference server, Leaves stays once created.
        assert_eq!(d.all_leaves_hierarchy_name(), "Leaves");
    }

    #[test]
    fn structure_balanced_vs_unbalanced() {
        let mut d = period();
        assert_eq!(d.default_hierarchy().unwrap().structure(), 0);
        d.add_element("Period", "Note", ElementType::String).unwrap();
        assert_eq!(d.default_hierarchy().unwrap().structure(), 2);
    }

    #[test]
    fn numeric_attribute_on_consolidation_and_alias() {
        let mut d = period();
        d.add_attribute("Days", AttributeKind::Numeric).unwrap();
        d.add_attribute("Long", AttributeKind::Alias).unwrap();
        let q1 = d.lookup("Period", "Q1").unwrap();
        d.set_attribute(q1, "Days", Some(AttrValue::Number(90.0)), false).unwrap();
        assert_eq!(d.attribute_value("days", q1), Some(&AttrValue::Number(90.0)));
        let jan = d.lookup("Period", "Jan").unwrap();
        d.set_attribute(jan, "Long", Some(AttrValue::Text("January".into())), false).unwrap();
        assert_eq!(d.lookup("Period", "january").unwrap(), jan);
        let feb = d.lookup("Period", "Feb").unwrap();
        assert!(d.set_attribute(feb, "Long", Some(AttrValue::Text("Mar".into())), false).is_err());
    }

    #[test]
    fn snapshot_roundtrip() {
        let mut d = period();
        d.add_attribute("Days", AttributeKind::Numeric).unwrap();
        let q1 = d.lookup("Period", "Q1").unwrap();
        d.set_attribute(q1, "Days", Some(AttrValue::Number(90.0)), false).unwrap();
        d.add_hierarchy("Alt").unwrap();
        let d2 = DimensionBuilder::rebuilt(&d);
        assert_eq!(d2.lookup("Period", "Q1").unwrap(), q1);
        assert_eq!(d2.leaf_weights(q1).len(), 3);
        assert_eq!(d2.attribute_value("Days", q1), Some(&AttrValue::Number(90.0)));
        assert_eq!(d2.all_leaves_hierarchy_name(), "Leaves");
    }
}
