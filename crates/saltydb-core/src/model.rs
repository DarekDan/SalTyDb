//! An immutable snapshot of the database catalog.
//!
//! Readers grab an `Arc<Model>` and work against it without locks; model
//! transactions build a new `Model` (sharing unchanged dimensions and cubes
//! through `Arc`) and publish it atomically.

use std::sync::Arc;

use indexmap::IndexMap;
use rustc_hash::FxBuildHasher;

use crate::cube::Cube;
use crate::dimension::{AttrValue, AttributeKind, Dimension, ElementId};
use crate::name::NameKey;
use crate::value::CellValue;
use crate::{Error, Result};
use rustc_hash::FxHashMap;

#[derive(Debug, Clone, Default)]
pub struct Model {
    /// Incremented on every model change; part of cache validity stamps.
    pub generation: u64,
    /// The cluster's nodes and shard placement, once set through the catalog.
    pub cluster: Option<crate::config::ClusterMembership>,
    pub(crate) dimensions: IndexMap<NameKey, Arc<Dimension>, FxBuildHasher>,
    pub(crate) cubes: IndexMap<NameKey, Arc<Cube>, FxBuildHasher>,
    /// Rules per cube.
    pub(crate) rules: IndexMap<NameKey, Arc<crate::rules::CubeRules>, FxBuildHasher>,
    /// User accounts (see `security`).
    pub(crate) users: Arc<IndexMap<NameKey, crate::security::UserInfo, FxBuildHasher>>,
    /// Private views per (user, cube), in creation order.
    pub(crate) private_views:
        Arc<IndexMap<(NameKey, NameKey), IndexMap<NameKey, Arc<crate::view::View>, FxBuildHasher>, FxBuildHasher>>,
    /// Private subsets per (user, dimension, hierarchy), in creation order.
    pub(crate) private_subsets: Arc<
        IndexMap<
            (NameKey, NameKey, NameKey),
            IndexMap<NameKey, crate::dimension::Subset, FxBuildHasher>,
            FxBuildHasher,
        >,
    >,
    /// The subsets of the session this model is shown to (dimension,
    /// hierarchy, subset); empty in the database's own model.
    pub(crate) session_subsets: Arc<Vec<(NameKey, NameKey, crate::dimension::Subset)>>,
    /// Cell annotations.
    pub(crate) annotations: Arc<crate::annotation::Annotations>,
    /// Sandboxes per (owner, name).
    pub(crate) sandboxes: Arc<IndexMap<(NameKey, NameKey), Arc<crate::sandbox::Sandbox>, FxBuildHasher>>,
    /// Data spreading holds per (user, cube).
    pub(crate) holds: Arc<IndexMap<(NameKey, NameKey), Arc<crate::spread::Holds>, FxBuildHasher>>,
    /// Public views per cube, in creation order.
    pub(crate) views: Arc<IndexMap<NameKey, IndexMap<NameKey, Arc<crate::view::View>, FxBuildHasher>, FxBuildHasher>>,
    /// Processes, in creation order.
    pub(crate) processes: Arc<IndexMap<NameKey, Arc<crate::ti::Process>, FxBuildHasher>>,
    /// Chores, in creation order.
    pub(crate) chores: Arc<IndexMap<NameKey, Arc<crate::ti::Chore>, FxBuildHasher>>,
    /// Object locks: the target and the user holding the lock.
    pub(crate) locks: Arc<IndexMap<(u8, NameKey, NameKey), (crate::ops::LockTarget, String), FxBuildHasher>>,
    /// Data reservations, newest first.
    pub(crate) reservations: Arc<Vec<crate::reservation::Reservation>>,
    /// Two-phase transactions prepared on this node's shards, by (id, shard).
    pub(crate) prepared: Arc<std::collections::BTreeMap<(String, u32), crate::checkpoint::PreparedTx>>,
    /// The catalog's two-phase decisions (most recent last; bounded, those
    /// still awaited not counted).
    pub(crate) decisions: Arc<IndexMap<String, bool, FxBuildHasher>>,
    /// Decisions some shard holding the transaction prepared has yet to
    /// acknowledge, with those shards: kept whatever their number.
    pub(crate) awaiting: Arc<std::collections::BTreeMap<String, Vec<u32>>>,
    /// When the newest decision let go began (nanoseconds since 1970, from
    /// its id; 0: none let go): one on a transaction begun before this
    /// (or not long after) may have been made and let go.
    pub(crate) decisions_dropped: u64,
    /// The rules of attribute cubes, by the dimension whose attributes they
    /// give (kept from `rules`: see `note_attribute_rules`).
    pub(crate) attribute_rules: Arc<FxHashMap<NameKey, Arc<crate::rules::CubeRules>>>,
    /// A numeric attribute value of 0 written is kept (the database's
    /// `Engine.KeepNumericAttributeZeros`, set when it publishes a model).
    pub(crate) keep_attribute_zeros: bool,
    /// Texts written are kept without the white space around them (the
    /// database's `Engine.TrimText`, set when it publishes a model).
    pub(crate) trim_text: bool,
    /// Texts compared in MDX are compared without regard to case (the
    /// database's `Engine.MdxCaseSensitive` off, set when it publishes a
    /// model). A model of no database tells them apart, as the setting's
    /// default does.
    pub(crate) mdx_ignores_case: bool,
    /// The log is being replayed: what it holds was valid when it was
    /// written, whatever the settings say now.
    pub(crate) replaying: bool,
    /// The most changed cells one user's sandboxes hold together (the
    /// database's `DatabaseConfig::max_sandbox_cells_per_user`, set when it
    /// publishes a model); 0: no limit.
    pub(crate) sandbox_cells_per_user: usize,
}

impl Model {
    /// Takes the database's settings the engine reads from its model.
    pub(crate) fn set_engine(&mut self, engine: &crate::config::EngineConfig) {
        self.keep_attribute_zeros = engine.keep_numeric_attribute_zeros;
        self.trim_text = engine.trim_text;
        self.mdx_ignores_case = !engine.mdx_case_sensitive;
    }
}

/// Identifies the structure of a set of dimensions: changes when any of
/// them changes, and only then (consolidation caches are keyed by it, so
/// changes to unrelated dimensions keep them).
pub fn structure_stamp(dims: &[Arc<crate::dimension::Dimension>]) -> u64 {
    dims.iter().fold(0x5174_d0b5_u64, |acc, d| acc.wrapping_mul(1_000_003).wrapping_add(d.version()))
}

/// Addresses one element of a cube dimension. `hierarchy: None` means the
/// dimension's default (same-named) hierarchy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElementSpec {
    pub hierarchy: Option<String>,
    pub element: String,
}

impl ElementSpec {
    pub fn new(element: impl Into<String>) -> Self {
        ElementSpec { hierarchy: None, element: element.into() }
    }

    pub fn in_hierarchy(hierarchy: impl Into<String>, element: impl Into<String>) -> Self {
        ElementSpec { hierarchy: Some(hierarchy.into()), element: element.into() }
    }
}

impl From<&str> for ElementSpec {
    fn from(s: &str) -> Self {
        ElementSpec::new(s)
    }
}

impl Model {
    pub fn dimensions(&self) -> impl ExactSizeIterator<Item = &Arc<Dimension>> {
        self.dimensions.values()
    }

    pub fn cubes(&self) -> impl ExactSizeIterator<Item = &Arc<Cube>> {
        self.cubes.values()
    }

    pub fn dimension(&self, name: &str) -> Result<&Arc<Dimension>> {
        crate::name::with_key(name, |k| self.dimensions.get(k)).ok_or_else(|| Error::not_found("Dimension", name))
    }

    /// Finds again which dimensions' attribute cubes have rules.
    pub(crate) fn note_attribute_rules(&mut self) {
        let of = |k: &NameKey| Some(NameKey::new(self.cubes.get(k)?.attribute_dimension()?));
        self.attribute_rules = Arc::new(self.rules.iter().filter_map(|(k, r)| Some((of(k)?, r.clone()))).collect());
        for (k, d) in self.dimensions.iter_mut() {
            let rules = self.attribute_rules.get(k);
            if rules.map(Arc::as_ptr) != d.ruled.as_ref().map(Arc::as_ptr) {
                let d = Arc::make_mut(d);
                d.ruled = rules.cloned();
                d.touch();
            }
        }
    }

    /// Makes this the model the rules of attribute cubes give aliases from.
    pub(crate) fn publish_attribute_rules(self: &Arc<Self>) {
        self.attribute_rules.values().for_each(|r| r.publish(self));
    }

    /// The rules that can give a dimension's attribute (any of its
    /// attributes: `None`).
    pub fn rules_of_attribute(&self, d: &Dimension, attribute: Option<&str>) -> Option<&Arc<crate::rules::CubeRules>> {
        if self.attribute_rules.is_empty() {
            return None;
        }
        crate::name::with_key(d.name(), |k| self.attribute_rules.get(k))
            .filter(|r| attribute.is_none_or(|a| r.gives_attribute(d, a)))
    }

    /// Whether rules can give attributes of any dimension.
    pub fn has_attribute_rules(&self) -> bool {
        !self.attribute_rules.is_empty()
    }

    /// Whether rules can give attributes of a dimension.
    pub fn has_rules_of_attributes(&self, d: &Dimension) -> bool {
        self.rules_of_attribute(d, None).is_some()
    }

    /// The attribute cube of a dimension.
    pub fn attribute_cube(&self, d: &Dimension) -> Result<&Arc<Cube>> {
        self.cube(&format!("{}{}", crate::cube::ATTRIBUTES_PREFIX, d.name()))
    }

    /// An attribute of an element: what a rule of the attribute cube gives,
    /// the value written otherwise (`None`: none, or an empty one a rule
    /// gives).
    pub fn attribute<'a>(
        &self,
        d: &'a Dimension,
        attribute: &str,
        e: ElementId,
    ) -> Result<Option<std::borrow::Cow<'a, AttrValue>>> {
        use std::borrow::Cow;
        let stored = || Ok(d.attribute_value(attribute, e).map(Cow::Borrowed));
        if self.rules_of_attribute(d, Some(attribute)).is_none() {
            return stored();
        }
        let cube = self.attribute_cube(d)?;
        let Ok(a) = self.cube_dims(cube)?[1].cell_element(attribute) else { return stored() };
        Ok(match self.read_cell_ex(cube, &[e, a])? {
            (_, false) => return stored(),
            (CellValue::Number(n), _) => (n != 0.0).then_some(Cow::Owned(AttrValue::Number(n))),
            (CellValue::String(t), _) => (!t.is_empty()).then_some(Cow::Owned(AttrValue::Text(t))),
        })
    }

    /// Rules of a cube (the text, whether or not it compiles).
    pub fn cube_rules(&self, cube: &Cube) -> Option<&Arc<crate::rules::CubeRules>> {
        self.rules.get(cube.key())
    }

    /// Compiled rules of a cube, if it has rules that compile and that
    /// calculate something. (Not those of an attribute cube, which has no
    /// cells of its own to list or add up: see `compiled_attribute_rules`.)
    /// Rules without a statement, the feeders of a cube that others read
    /// (`SKIPCHECK; FEEDERS; ['x'] => ...`), give no cell a value: the cube
    /// is read as one without rules, its totals in one pass over its cells.
    /// (It was read as a rule cube: 273 totals of a week each over 130,000
    /// stored cells took 125 ms, where they take 3.)
    pub fn compiled_rules(
        &self,
        cube: &Cube,
    ) -> Option<Arc<std::result::Result<crate::rules::Compiled, crate::rules::RuleError>>> {
        if cube.attribute_dimension().is_some() {
            return None;
        }
        self.cube_rules(cube)
            .map(|r| r.compiled(self, cube))
            .filter(|c| c.as_ref().as_ref().is_ok_and(|c| !c.calculates_nothing()))
    }

    /// Whether rules give cells of the cube their values: it has rules
    /// that compile and calculate something. What a reader asks before it
    /// treats the cube as a rule cube (flags of rule-derived cells, lists
    /// of what can hold something, rights worked out by rules). (Asked as
    /// "does it have a rule text" in six places: a cube of feeders alone
    /// was a rule cube to them.)
    pub fn calculates(&self, cube: &Cube) -> bool {
        self.compiled_rules(cube).is_some()
    }

    /// Compiled rules of an attribute cube, if it has rules that compile.
    pub(crate) fn compiled_attribute_rules(
        &self,
        cube: &Cube,
    ) -> Option<Arc<std::result::Result<crate::rules::Compiled, crate::rules::RuleError>>> {
        if self.attribute_rules.is_empty() {
            return None;
        }
        let dim = cube.attribute_dimension()?;
        let rules = crate::name::with_key(dim, |k| self.attribute_rules.get(k))?;
        Some(rules.compiled(self, cube)).filter(|c| c.is_ok())
    }

    /// User accounts, in creation order.
    pub fn users(&self) -> impl Iterator<Item = &crate::security::UserInfo> {
        self.users.values()
    }

    pub fn user(&self, name: &str) -> Option<&crate::security::UserInfo> {
        crate::name::with_key(name, |k| self.users.get(k))
    }

    /// The user an application token (by its hash) belongs to, and the token.
    pub fn token(&self, hash: &str) -> Option<(&crate::security::UserInfo, &crate::security::ApiToken)> {
        self.users.values().find_map(|u| u.tokens.iter().find(|t| t.hash == hash).map(|t| (u, t)))
    }

    /// A user's private views of a cube, in creation order.
    /// The database's cell annotations.
    pub fn annotations(&self) -> &crate::annotation::Annotations {
        &self.annotations
    }

    pub fn private_views(&self, user: &str, cube: &Cube) -> Vec<Arc<crate::view::View>> {
        self.private_views
            .get(&(NameKey::new(user), NameKey::new(cube.name())))
            .map(|v| v.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn private_view(&self, user: &str, cube: &Cube, name: &str) -> Result<Arc<crate::view::View>> {
        self.private_views
            .get(&(NameKey::new(user), NameKey::new(cube.name())))
            .and_then(|v| crate::name::with_key(name, |k| v.get(k)))
            .cloned()
            .ok_or_else(|| Error::not_found("View", name))
    }

    /// This model as one session sees it: with the session's own subsets,
    /// which are found before private and public subsets of the same name.
    pub fn with_session_subsets(&self, subsets: &[(String, String, crate::dimension::Subset)]) -> Model {
        let mut m = self.clone();
        m.session_subsets =
            Arc::new(subsets.iter().map(|(d, h, s)| (NameKey::new(d), NameKey::new(h), s.clone())).collect());
        m
    }

    /// The session's subsets of a hierarchy, in creation order.
    pub fn session_subsets(&self, dimension: &str, hierarchy: &str) -> Vec<&crate::dimension::Subset> {
        let (d, h) = (NameKey::new(dimension), NameKey::new(hierarchy));
        self.session_subsets.iter().filter(|(sd, sh, _)| *sd == d && *sh == h).map(|(_, _, s)| s).collect()
    }

    pub fn session_subset(&self, dimension: &str, hierarchy: &str, name: &str) -> Option<&crate::dimension::Subset> {
        let key = NameKey::new(name);
        self.session_subsets(dimension, hierarchy).into_iter().find(|s| NameKey::new(&s.name) == key)
    }

    /// A user's private subsets of a hierarchy, in creation order.
    pub fn private_subsets(&self, user: &str, dimension: &str, hierarchy: &str) -> Vec<&crate::dimension::Subset> {
        self.private_subsets
            .get(&(NameKey::new(user), NameKey::new(dimension), NameKey::new(hierarchy)))
            .map(|v| v.values().collect())
            .unwrap_or_default()
    }

    pub fn private_subset(
        &self,
        user: &str,
        dimension: &str,
        hierarchy: &str,
        name: &str,
    ) -> Option<&crate::dimension::Subset> {
        // The session's own subset of that name comes first.
        if !self.session_subsets.is_empty() {
            if let Some(s) = self.session_subset(dimension, hierarchy, name) {
                return Some(s);
            }
        }
        self.private_subsets
            .get(&(NameKey::new(user), NameKey::new(dimension), NameKey::new(hierarchy)))
            .and_then(|v| crate::name::with_key(name, |k| v.get(k)))
    }

    /// The user holding a lock on an object, if it is locked.
    pub fn lock_owner(&self, target: &crate::ops::LockTarget) -> Option<&str> {
        if self.locks.is_empty() {
            return None;
        }
        self.locks.get(&target.key()).map(|(_, o)| o.as_str())
    }

    /// Whether any object is locked.
    pub fn has_locks(&self) -> bool {
        !self.locks.is_empty()
    }

    /// Every sandbox, in creation order.
    pub fn sandboxes(&self) -> impl Iterator<Item = &Arc<crate::sandbox::Sandbox>> {
        self.sandboxes.values()
    }

    /// The sandbox `user` means by `name`: their own, else one shared
    /// with them.
    pub fn sandbox(&self, user: &str, name: &str) -> Option<&Arc<crate::sandbox::Sandbox>> {
        let key = NameKey::new(name);
        self.sandboxes
            .get(&(NameKey::new(user), key.clone()))
            .or_else(|| self.sandboxes.iter().find(|((_, n), s)| *n == key && s.open_to(user)).map(|(_, s)| s))
    }

    /// A user's data spreading holds on a cube.
    pub fn holds(&self, user: &str, cube: &str) -> Option<&Arc<crate::spread::Holds>> {
        self.holds.get(&(NameKey::new(user), NameKey::new(cube)))
    }

    /// Public views of a cube, in creation order.
    /// Processes in creation order.
    pub fn processes(&self) -> impl Iterator<Item = &Arc<crate::ti::Process>> {
        self.processes.values()
    }

    /// Chores in creation order.
    pub fn chores(&self) -> impl Iterator<Item = &Arc<crate::ti::Chore>> {
        self.chores.values()
    }

    pub fn chore(&self, name: &str) -> Result<&Arc<crate::ti::Chore>> {
        crate::name::with_key(name, |k| self.chores.get(k)).ok_or_else(|| Error::not_found("Chore", name))
    }

    pub fn process(&self, name: &str) -> Result<&Arc<crate::ti::Process>> {
        crate::name::with_key(name, |k| self.processes.get(k)).ok_or_else(|| Error::not_found("Process", name))
    }

    pub fn views(&self, cube: &Cube) -> Vec<Arc<crate::view::View>> {
        crate::name::with_key(cube.name(), |k| self.views.get(k))
            .map(|v| v.values().cloned().collect())
            .unwrap_or_default()
    }

    /// The type of an element of an attribute control dimension: its
    /// attribute's kind (`None`: an element of another dimension).
    pub fn attribute_type(&self, d: &Dimension, e: ElementId) -> Option<&'static str> {
        let of = d.name().strip_prefix(crate::cube::ATTRIBUTES_PREFIX)?;
        Some(match self.dimension(of).ok()?.attribute(d.element_name(e))?.kind {
            crate::dimension::AttributeKind::Alias => "AA",
            crate::dimension::AttributeKind::Numeric => "AN",
            crate::dimension::AttributeKind::String => "AS",
        })
    }

    pub fn view(&self, cube: &Cube, name: &str) -> Result<Arc<crate::view::View>> {
        self.views
            .get(&NameKey::new(cube.name()))
            .and_then(|v| crate::name::with_key(name, |k| v.get(k)))
            .cloned()
            .ok_or_else(|| Error::not_found("View", name))
    }

    pub fn cube(&self, name: &str) -> Result<&Arc<Cube>> {
        crate::name::with_key(name, |k| self.cubes.get(k)).ok_or_else(|| Error::not_found("Cube", name))
    }

    /// The cube's dimensions, in cube order.
    pub fn cube_dimensions(&self, cube: &Cube) -> Result<Vec<Arc<Dimension>>> {
        cube.dimensions().iter().map(|d| self.dimension(d).cloned()).collect()
    }

    /// The cube's dimensions, like [`Model::cube_dimensions`], for hot paths:
    /// kept per thread and checked against this model on every call (no
    /// allocation and no shared reference counts touched when unchanged).
    /// The check is a place and a pointer per dimension: where each
    /// dimension stood among the model's when the list was kept, and that
    /// the one standing there now is the same. (It was a lookup by name per
    /// dimension, a fold and a hash each, for every cell read by itself.)
    pub fn cube_dims(&self, cube: &Cube) -> Result<std::rc::Rc<[Arc<Dimension>]>> {
        type Kept = (std::rc::Rc<[Arc<Dimension>]>, std::rc::Rc<[usize]>);
        thread_local! {
            /// By the cube's own number (its dimensions are its for good; an
            /// address is the next cube's).
            static DIMS: std::cell::RefCell<rustc_hash::FxHashMap<u64, Kept>> =
                std::cell::RefCell::new(rustc_hash::FxHashMap::default());
        }
        thread_local! {
            /// The model generation the lists were kept for.
            static KEPT_FOR: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        }
        // Lists kept for another generation are let go, all of them: each
        // holds its dimensions as they were, and a thread that read a cube
        // once kept a dimension edited since (all of it) for as long as the
        // thread lived.
        if KEPT_FOR.with(|g| g.replace(self.generation)) != self.generation {
            DIMS.with(|m| m.borrow_mut().clear());
        }
        let key = cube.instance();
        let names = cube.dimensions();
        if let Some((hit, places)) = DIMS.with(|m| m.borrow().get(&key).cloned()) {
            // (A dimension made again, or moved by another's removal, is
            // not where it was: the list is made anew below.)
            let valid = hit.len() == names.len()
                && hit
                    .iter()
                    .zip(places.iter())
                    .all(|(d, at)| self.dimensions.get_index(*at).is_some_and(|(_, m)| Arc::ptr_eq(m, d)));
            if valid {
                return Ok(hit);
            }
        }
        let dims: std::rc::Rc<[Arc<Dimension>]> = self.cube_dimensions(cube)?.into();
        let places: Option<Vec<usize>> =
            names.iter().map(|n| crate::name::with_key(n, |k| self.dimensions.get_index_of(k))).collect();
        DIMS.with(|m| {
            let mut m = m.borrow_mut();
            if m.len() >= 4096 {
                m.clear();
            }
            match places {
                Some(places) => {
                    m.insert(key, (dims.clone(), places.into()));
                }
                None => {
                    m.remove(&key);
                }
            }
        });
        Ok(dims)
    }

    /// User cubes that use a dimension (attribute control cubes excluded).
    pub fn user_cubes_using(&self, dimension: &str) -> Vec<(Arc<Cube>, usize)> {
        self.cubes_using(dimension).into_iter().filter(|(c, _)| c.attribute_dimension().is_none()).collect()
    }

    /// Cubes that use a dimension, with the dimension's position.
    pub fn cubes_using(&self, dimension: &str) -> Vec<(Arc<Cube>, usize)> {
        let key = NameKey::new(dimension);
        self.cubes
            .values()
            .filter_map(|c| c.dimensions().iter().position(|d| NameKey::new(d) == key).map(|p| (c.clone(), p)))
            .collect()
    }

    /// Reads a cell addressed by element ids.
    pub fn read_cell(&self, cube: &Cube, coords: &[ElementId]) -> Result<CellValue> {
        Ok(self.read_cell_ex(cube, coords)?.0)
    }

    /// Reads many cells of a cube at once (consolidations computed together
    /// as a slice).
    pub fn read_many(&self, cube: &Cube, coords: &[&[ElementId]]) -> Result<Vec<CellValue>> {
        let dims = self.cube_dims(cube)?;
        for c in coords {
            if c.len() != dims.len() {
                return Err(Error::WrongArity { expected: dims.len(), got: c.len() });
            }
            for (d, &e) in dims.iter().zip(c.iter()) {
                if d.element(e).is_none() {
                    return Err(Error::not_found("Element", format!("#{e}")));
                }
            }
        }
        if cube.attribute_dimension().is_some() {
            if self.compiled_attribute_rules(cube).is_some() {
                return coords.iter().map(|c| self.read_cell(cube, c)).collect();
            }
            // Straight from the attribute store, an attribute's name and
            // kind found once for the cells of it that follow one another
            // (each cell looked the cube's rules and dimensions up again
            // and was checked a second time).
            let mut last: Option<(ElementId, &str, Option<AttributeKind>)> = None;
            return Ok(coords
                .iter()
                .map(|c| {
                    let (attr, kind) = match last {
                        Some((id, attr, kind)) if id == c[1] => (attr, kind),
                        _ => {
                            let attr = dims[1].element_name(c[1]);
                            let kind = dims[0].attribute(attr).map(|a| a.kind);
                            last = Some((c[1], attr, kind));
                            (attr, kind)
                        }
                    };
                    attribute_cell(kind, dims[0].attribute_value(attr, c[0]))
                })
                .collect());
        }
        if let Some(compiled) = self.compiled_rules(cube) {
            let c = compiled.as_ref().as_ref().expect("filtered to compiled rules");
            return crate::rules::read_many(self, cube, c, &dims, coords);
        }
        Ok(cube.read_many(&dims, coords, crate::model::structure_stamp(&dims)))
    }

    /// Reads a cell and reports whether a rule calculated it.
    pub fn read_cell_ex(&self, cube: &Cube, coords: &[ElementId]) -> Result<(CellValue, bool)> {
        if cube.attribute_dimension().is_none() {
            if let Some(compiled) = self.compiled_rules(cube) {
                // The stored value is read only if no rule gives the cell's.
                let dims = self.cube_dims(cube)?;
                if coords.len() != dims.len() {
                    return Err(Error::WrongArity { expected: dims.len(), got: coords.len() });
                }
                if let Some((_, &c)) = dims.iter().zip(coords).find(|(d, c)| d.element(**c).is_none()) {
                    return Err(Error::not_found("Element", format!("#{c}")));
                }
                let c = compiled.as_ref().as_ref().expect("filtered to compiled rules");
                return crate::rules::read(self, cube, c, &dims, coords);
            }
        } else if let Some(compiled) = self.compiled_attribute_rules(cube) {
            let dims = self.cube_dims(cube)?;
            if coords.len() != dims.len() {
                return Err(Error::WrongArity { expected: dims.len(), got: coords.len() });
            }
            let c = compiled.as_ref().as_ref().expect("filtered to compiled rules");
            return crate::rules::read(self, cube, c, &dims, coords);
        }
        Ok((self.read_cell_plain(cube, coords)?, false))
    }

    /// Whether a rule calculates a cell (such cells cannot be written).
    pub fn rule_applies(&self, cube: &Cube, coords: &[ElementId]) -> Result<bool> {
        let compiled = self.compiled_rules(cube).or_else(|| self.compiled_attribute_rules(cube));
        let Some(compiled) = compiled else { return Ok(false) };
        let dims = self.cube_dims(cube)?;
        let c = compiled.as_ref().as_ref().expect("filtered to compiled rules");
        crate::rules::applies(self, cube, c, &dims, coords)
    }

    /// [`Model::rule_applies`] for many cells of a cube, the rules and the
    /// dimensions found once.
    pub fn rules_apply(&self, cube: &Cube, cells: &[&[ElementId]]) -> Result<Vec<bool>> {
        let compiled = self.compiled_rules(cube).or_else(|| self.compiled_attribute_rules(cube));
        let Some(compiled) = compiled else { return Ok(vec![false; cells.len()]) };
        let dims = self.cube_dims(cube)?;
        let c = compiled.as_ref().as_ref().expect("filtered to compiled rules");
        cells.iter().map(|k| crate::rules::applies(self, cube, c, &dims, k)).collect()
    }

    /// A cell as it is stored, without the cube's rules: a total is the
    /// sum of the stored cells beneath it.
    pub fn read_cell_plain(&self, cube: &Cube, coords: &[ElementId]) -> Result<CellValue> {
        let dims = self.cube_dims(cube)?;
        if coords.len() != dims.len() {
            return Err(Error::WrongArity { expected: dims.len(), got: coords.len() });
        }
        for (d, &c) in dims.iter().zip(coords) {
            if d.element(c).is_none() {
                return Err(Error::not_found("Element", format!("#{c}")));
            }
        }
        if cube.attribute_dimension().is_some() {
            // Attribute cubes read the attribute store directly; there is no
            // consolidation in attribute cubes.
            let attr = dims[1].element_name(coords[1]);
            return Ok(attribute_cell(
                dims[0].attribute(attr).map(|a| a.kind),
                dims[0].attribute_value(attr, coords[0]),
            ));
        }
        Ok(cube.read(&dims, coords, structure_stamp(&dims)))
    }

    /// [`Model::read_cell_plain`] for many cells of a cube: the totals
    /// worked out together as a slice.
    pub fn read_many_plain(&self, cube: &Cube, coords: &[&[ElementId]]) -> Result<Vec<CellValue>> {
        if cube.attribute_dimension().is_some() {
            return coords.iter().map(|c| self.read_cell_plain(cube, c)).collect();
        }
        let dims = self.cube_dims(cube)?;
        for c in coords {
            if c.len() != dims.len() {
                return Err(Error::WrongArity { expected: dims.len(), got: c.len() });
            }
            if let Some((_, &e)) = dims.iter().zip(c.iter()).find(|(d, e)| d.element(**e).is_none()) {
                return Err(Error::not_found("Element", format!("#{e}")));
            }
        }
        Ok(cube.read_many(&dims, coords, structure_stamp(&dims)))
    }

    /// Resolves element names to ids for a cube address.
    pub fn resolve(&self, cube: &Cube, specs: &[ElementSpec]) -> Result<Vec<ElementId>> {
        if specs.len() != cube.dimensions().len() {
            return Err(Error::WrongArity { expected: cube.dimensions().len(), got: specs.len() });
        }
        cube.dimensions()
            .iter()
            .zip(specs)
            .map(|(dname, spec)| {
                let dim = self.dimension(dname)?;
                match spec.hierarchy.as_deref() {
                    Some(h) => dim.lookup(h, &spec.element),
                    None => dim.cell_element(&spec.element),
                }
            })
            .collect()
    }
}

/// A cell of an attribute cube: the attribute's value for the element, or
/// what an attribute of its kind holds where none is set.
fn attribute_cell(kind: Option<AttributeKind>, value: Option<&AttrValue>) -> CellValue {
    match (kind, value) {
        (Some(AttributeKind::Numeric), Some(AttrValue::Number(n))) => CellValue::Number(*n),
        (Some(AttributeKind::Numeric), _) => CellValue::Number(0.0),
        (_, Some(AttrValue::Text(t))) => CellValue::String(t.clone()),
        _ => CellValue::String(String::new()),
    }
}
