//! What a query gives: the members of its axes, its cells one by one
//! (the cells of a whole result are columns: see `mdx::cells`), and the
//! flags of cells worked out when asked for.

use super::*;

/// Result member as reported in cellset axes.
#[derive(Debug, Clone)]
pub struct AxisMember {
    pub dimension: Arc<Dimension>,
    pub hierarchy: Arc<str>,
    /// `None` for calculated members.
    pub element: Option<ElementId>,
    pub name: Arc<str>,
    pub unique_name: Arc<str>,
    /// 1-based position (calculated members follow the hierarchy's elements).
    pub ordinal: i64,
    pub weight: f64,
    /// Attributes requested with `DIMENSION PROPERTIES` (`None`: all).
    pub attributes_only: Option<Arc<Vec<String>>>,
}

#[derive(Debug, Clone)]
pub struct AxisResult {
    /// (dimension, hierarchy name) per tuple position.
    pub hierarchies: Vec<(Arc<Dimension>, String)>,
    pub tuples: Tuples,
}

/// The tuples of an axis: each member that is on it once, and the tuples
/// as rows of where their members are. (A vector per tuple of members of
/// 120 bytes each was most of what a long axis took: 885,000 rows of two
/// members held 230 MB, 21 MB now.)
#[derive(Debug, Clone, Default)]
pub struct Tuples {
    members: Vec<AxisMember>,
    /// `width` a tuple.
    places: Vec<Place>,
    width: usize,
    /// (A tuple may have no members.)
    len: usize,
}

/// A member in a tuple, and the display flags it has there.
#[derive(Debug, Clone, Copy)]
pub(super) struct Place {
    pub(super) member: u32,
    pub(super) info: u32,
    pub(super) above: u32,
}

/// A member as a tuple of an axis holds it.
#[derive(Debug, Clone, Copy)]
pub struct TupleMember<'a> {
    pub member: &'a AxisMember,
    pub display_info: i64,
    pub display_info_above: i64,
}

impl std::ops::Deref for TupleMember<'_> {
    type Target = AxisMember;
    fn deref(&self) -> &AxisMember {
        self.member
    }
}

/// A tuple of an axis.
#[derive(Debug, Clone, Copy)]
pub struct TupleRef<'a> {
    members: &'a [AxisMember],
    places: &'a [Place],
}

impl<'a> TupleRef<'a> {
    pub fn len(&self) -> usize {
        self.places.len()
    }

    pub fn is_empty(&self) -> bool {
        self.places.is_empty()
    }

    pub fn get(&self, i: usize) -> Option<TupleMember<'a>> {
        self.places.get(i).map(|p| TupleMember {
            member: &self.members[p.member as usize],
            display_info: p.info.into(),
            display_info_above: p.above.into(),
        })
    }

    pub fn first(&self) -> Option<TupleMember<'a>> {
        self.get(0)
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = TupleMember<'a>> + use<'a> {
        let this = *self;
        (0..this.places.len()).map(move |i| this.get(i).expect("within the tuple"))
    }

    pub fn iter_indexed(&self) -> impl ExactSizeIterator<Item = (usize, TupleMember<'a>)> + use<'a> {
        let this = *self;
        (0..this.places.len()).map(move |i| {
            let p = this.places[i];
            (
                p.member as usize,
                TupleMember {
                    member: &this.members[p.member as usize],
                    display_info: p.info.into(),
                    display_info_above: p.above.into(),
                },
            )
        })
    }
}

impl std::ops::Index<usize> for TupleRef<'_> {
    type Output = AxisMember;
    fn index(&self, i: usize) -> &AxisMember {
        &self.members[self.places[i].member as usize]
    }
}

impl Tuples {
    pub(super) fn of(members: Vec<AxisMember>, places: Vec<Place>, width: usize, len: usize) -> Tuples {
        debug_assert_eq!(places.len(), width * len);
        Tuples { members, places, width, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, i: usize) -> Option<TupleRef<'_>> {
        (i < self.len)
            .then(|| TupleRef { members: &self.members, places: &self.places[i * self.width..(i + 1) * self.width] })
    }

    /// The tuple at `i`, which there is.
    pub fn at(&self, i: usize) -> TupleRef<'_> {
        self.get(i).expect("a tuple of the axis")
    }

    pub fn first(&self) -> Option<TupleRef<'_>> {
        self.get(0)
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = TupleRef<'_>> {
        (0..self.len).map(|i| self.at(i))
    }

    /// The first `n` tuples.
    pub fn head(&self, n: usize) -> Tuples {
        let len = n.min(self.len);
        Tuples {
            members: self.members.clone(),
            places: self.places[..len * self.width].to_vec(),
            width: self.width,
            len,
        }
    }

    /// The members that are on the axis, each once.
    pub fn members(&self) -> &[AxisMember] {
        &self.members
    }

    pub(super) fn members_mut(&mut self) -> &mut [AxisMember] {
        &mut self.members
    }

    /// About the memory they take.
    pub fn bytes(&self) -> usize {
        let names = |m: &AxisMember| m.name.len() + m.unique_name.len();
        std::mem::size_of_val(&self.places[..])
            + std::mem::size_of_val(&self.members[..])
            + self.members.iter().map(names).sum::<usize>()
    }

    /// From tuples of members with their display flags (another node's
    /// result): a member that is there again is held once.
    /// The axis as it is held, for sending it as it is: the width of a
    /// tuple, the number of tuples, and for every place of every tuple, in
    /// order, the index of its member in [`Self::members`] and the two
    /// display flags it has there.
    pub fn places(&self) -> (usize, usize, impl ExactSizeIterator<Item = (u32, u32, u32)> + '_) {
        (self.width, self.len, self.places.iter().map(|p| (p.member, p.info, p.above)))
    }

    /// An axis from what [`Self::members`] and [`Self::places`] gave.
    /// `None` when the places are not `width` a tuple for `len` tuples, or
    /// name a member that is not there.
    pub fn from_places(
        members: Vec<AxisMember>,
        width: usize,
        len: usize,
        places: impl IntoIterator<Item = (u32, u32, u32)>,
    ) -> Option<Tuples> {
        let places: Vec<Place> =
            places.into_iter().map(|(member, info, above)| Place { member, info, above }).collect();
        if width.checked_mul(len) != Some(places.len()) || places.iter().any(|p| p.member as usize >= members.len()) {
            return None;
        }
        Some(Tuples { members, places, width, len })
    }

    pub fn from_members(tuples: Vec<Vec<(AxisMember, i64, i64)>>) -> Tuples {
        let width = tuples.first().map_or(0, Vec::len);
        let len = tuples.len();
        let mut members: Vec<AxisMember> = Vec::new();
        let mut seen: rustc_hash::FxHashMap<(Arc<str>, Arc<str>, Arc<str>, i64), u32> = Default::default();
        let mut places = Vec::with_capacity(width * len);
        for (m, info, above) in tuples.into_iter().flatten() {
            let key = (Arc::from(m.dimension.name()), m.hierarchy.clone(), m.unique_name.clone(), m.ordinal);
            let member = *seen.entry(key).or_insert_with(|| {
                members.push(m);
                members.len() as u32 - 1
            });
            places.push(Place { member, info: info as u32, above: above as u32 });
        }
        // (Tuples of one axis are of one width: the sender checked it.)
        let len = places.len().checked_div(width).unwrap_or(len);
        Tuples { members, places, width, len }
    }
}

impl<'a> IntoIterator for &'a Tuples {
    type Item = TupleRef<'a>;
    type IntoIter = Box<dyn ExactSizeIterator<Item = TupleRef<'a>> + 'a>;
    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

/// The element coordinates of a cell: a stretch of a buffer the cells of
/// one result share (a grid of a million cells holds one buffer, not a
/// vector per cell).
#[derive(Debug, Clone)]
pub struct Coords {
    pub(super) buf: Arc<[ElementId]>,
    // (Two words less in every cell of a result than a place and a length
    // of the machine's size.)
    pub(super) at: u32,
    pub(super) len: u32,
}

impl Coords {
    /// The `len` ids at `at` of a buffer many cells share.
    pub fn shared(buf: &Arc<[ElementId]>, at: usize, len: usize) -> Coords {
        debug_assert!(at + len <= buf.len());
        match (u32::try_from(at), u32::try_from(len)) {
            (Ok(at), Ok(len)) => Coords { buf: buf.clone(), at, len },
            // (Past 4G ids in one buffer: a buffer of its own.)
            _ => Coords::from(buf[at..at + len].to_vec()),
        }
    }
}

impl std::ops::Deref for Coords {
    type Target = [ElementId];
    fn deref(&self) -> &[ElementId] {
        &self.buf[self.at as usize..(self.at + self.len) as usize]
    }
}

impl From<Vec<ElementId>> for Coords {
    fn from(v: Vec<ElementId>) -> Coords {
        let len = v.len() as u32;
        Coords { buf: v.into(), at: 0, len }
    }
}

#[derive(Debug, Clone)]
pub struct CellResult {
    pub value: CellValue,
    /// True when the value is empty (numeric null).
    pub is_null: bool,
    /// Element coordinates when the cell maps to stored data (no calculated
    /// member involved).
    pub coords: Option<Coords>,
    pub consolidated: bool,
    pub calculated: bool,
    /// Calculated by a cube rule.
    pub rule_derived: bool,
    /// Picklist values offered for the cell (few cells have one: a
    /// pointer in each, not a vector's three words).
    #[allow(clippy::box_collection)]
    pub picklist: Option<Box<Vec<String>>>,
    pub format_string: Arc<str>,
    /// Security hides the cell from the user: it reads as empty, and its
    /// formatted value is empty too.
    pub hidden: bool,
    /// Cell security makes the cell read-only (or hides it) for the user.
    pub restricted: bool,
    /// The cell has an annotation.
    pub annotated: bool,
}

impl CellResult {
    /// The value as text in the cell's format: worked out when asked for
    /// (most requests for large grids never ask).
    pub fn formatted(&self) -> String {
        match &self.value {
            _ if self.hidden => String::new(),
            CellValue::String(s) => s.clone(),
            CellValue::Number(n) => format_number(if self.is_null { 0.0 } else { *n }, &self.format_string),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CellsetResult {
    pub database: Option<String>,
    pub cube: String,
    /// Query axes followed by the slicer axis (if any).
    pub axes: Vec<AxisResult>,
    /// The cells, the first axis varying fastest (by column: see
    /// [`Cells`]).
    pub cells: Cells,
    /// The query's `CELL PROPERTIES` (upper case), if it had the clause.
    pub cell_properties: Option<Vec<String>>,
    /// The cells' `rule_derived` and `picklist` were not worked out (see
    /// `MdxOptions::cell_flags`), and the cube has rules or picklists.
    pub flags_pending: bool,
}

/// Whether a rule gives a cell of a cube, and the cell's picklist: what
/// `MdxOptions::cell_flags` leaves out, for the cells of one cube.
pub struct CellFlags<'a> {
    pub(super) model: &'a Model,
    pub(super) cube: &'a Cube,
    pub(super) dims: Vec<Arc<Dimension>>,
    pub(super) compiled: Option<Arc<std::result::Result<crate::rules::Compiled, crate::rules::RuleError>>>,
    pub(super) picklists: bool,
    sources: Option<crate::picklist::Sources<'a>>,
}

impl<'a> CellFlags<'a> {
    /// The picklists as the user `filter` answers for may see them.
    pub fn new(model: &'a Model, cube: &'a Cube, filter: &'a dyn super::MemberFilter) -> Result<Self> {
        Ok(CellFlags {
            model,
            cube,
            dims: model.cube_dimensions(cube)?,
            compiled: model.compiled_rules(cube),
            picklists: crate::picklist::has_sources(model, cube),
            sources: crate::picklist::Sources::new(model, cube, filter),
        })
    }

    /// Whether any cell of the cube has either.
    pub fn any(&self) -> bool {
        self.compiled.is_some() || self.picklists
    }

    /// `(rule_derived, picklist)` of the cell at `ids`.
    pub fn at(&self, ids: &[ElementId]) -> Result<(bool, Option<Vec<String>>)> {
        let rule_derived = match self.compiled.as_ref().and_then(|c| c.as_ref().as_ref().ok()) {
            Some(c) => crate::rules::applies(self.model, self.cube, c, &self.dims, ids)?,
            None => false,
        };
        let picklist = self.sources.as_ref().and_then(|s| s.at(ids));
        Ok((rule_derived, picklist))
    }
}
