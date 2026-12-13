//! Picklists: allowed values offered for a cell.
//!
//! A cell's picklist comes from the `}PickList_<cube>` control cube (same
//! dimensions plus `}PickList`, element `Value`) when it holds a definition
//! for the cell, else from the `Picklist` attribute of the first cell
//! coordinate whose element has one. Definitions:
//!
//! * `static:A:B:C` (the character after `static` is the separator, e.g.
//!   `static|A|B`)
//! * `dimension:Dim`: the elements of the dimension's default hierarchy
//! * `subset:Dim:Subset`: the members of a public subset
//!
//! A list naming a dimension or a subset is the elements the user who asks
//! may read: worked out with the request's element security (a dynamic
//! subset's query too), as any other list of elements is.

use std::sync::Arc;

use parking_lot::Mutex;
use rustc_hash::FxHashMap;

use crate::cube::Cube;
use crate::dimension::{AttrValue, Dimension, ElementId};
use crate::mdx::MemberFilter;
use crate::model::Model;
use crate::value::CellValue;

const ATTRIBUTE: &str = "Picklist";

fn control_cube(cube: &str) -> String {
    format!("}}PickList_{cube}")
}

/// Whether any picklist can apply to cells of a cube (cheap pre-check).
pub fn has_sources(model: &Model, cube: &Cube) -> bool {
    model.cube(&control_cube(cube.name())).is_ok()
        || cube.dimensions().iter().any(|d| model.dimension(d).is_ok_and(|d| d.attribute(ATTRIBUTE).is_some()))
}

/// The picklist values of a cell, if it has a picklist, as the user
/// `filter` answers for may see them.
pub fn picklist(model: &Model, cube: &Cube, coords: &[ElementId], filter: &dyn MemberFilter) -> Option<Vec<String>> {
    Sources::new(model, cube, filter)?.at(coords)
}

/// Where the picklists of a cube's cells come from, found once for the
/// cells of a request. (Every cell of a grid found the control cube by a
/// name it put together, both cubes' dimensions by name and the attribute
/// in each of them; a list given as a dimension or a subset was made anew
/// for every cell having it, a dynamic subset's query run for each.
/// Micro-optimizations audit 3.)
pub struct Sources<'a> {
    model: &'a Model,
    /// The asking user's element security.
    filter: &'a dyn MemberFilter,
    /// The control cube, with the element of its last dimension the
    /// definitions are held at.
    control: Option<(&'a Cube, ElementId)>,
    dims: Vec<Arc<Dimension>>,
    /// The cube's dimensions that have the attribute, by position.
    with_attribute: Vec<usize>,
    /// The lists of the definitions naming a dimension or a subset, by the
    /// definition as written: the same for as long as the model is.
    lists: Mutex<FxHashMap<Box<str>, Option<Arc<Vec<String>>>>>,
}

impl<'a> Sources<'a> {
    /// `None`: no cell of the cube has a picklist.
    pub fn new(model: &'a Model, cube: &Cube, filter: &'a dyn MemberFilter) -> Option<Self> {
        let dims = model.cube_dimensions(cube).ok()?;
        let control = model.cube(&control_cube(cube.name())).ok().and_then(|pc| {
            let pdims = model.cube_dimensions(pc).ok()?;
            if pdims.len() != dims.len() + 1 {
                return None;
            }
            let last = &pdims[dims.len()];
            let value = last.lookup_in(last.default_hierarchy()?, "Value").ok()?;
            Some((&**pc, value))
        });
        let with_attribute: Vec<usize> =
            dims.iter().enumerate().filter(|(_, d)| d.attribute(ATTRIBUTE).is_some()).map(|(p, _)| p).collect();
        if control.is_none() && with_attribute.is_empty() {
            return None;
        }
        Some(Sources { model, filter, control, dims, with_attribute, lists: Mutex::new(FxHashMap::default()) })
    }

    /// The picklist values of the cell at `coords`, if it has a picklist.
    pub fn at(&self, coords: &[ElementId]) -> Option<Vec<String>> {
        if let Some((pc, value)) = self.control {
            let mut k = Vec::with_capacity(coords.len() + 1);
            k.extend_from_slice(coords);
            k.push(value);
            if let Ok(CellValue::String(def)) = self.model.read_cell(pc, &k) {
                if let Some(v) = self.list(&def) {
                    return Some(v);
                }
            }
        }
        for &p in &self.with_attribute {
            let (Some(d), Some(&e)) = (self.dims.get(p), coords.get(p)) else { break };
            if let Some(AttrValue::Text(def)) = self.model.attribute(d, ATTRIBUTE, e).ok().flatten().as_deref() {
                if let Some(v) = self.list(def) {
                    return Some(v);
                }
            }
        }
        None
    }

    fn list(&self, def: &str) -> Option<Vec<String>> {
        let def = def.trim();
        // (A list written out is as soon split as looked up.)
        if def.get(..6).is_none_or(|start| start.eq_ignore_ascii_case("static")) {
            return parse(self.model, def, self.filter);
        }
        if let Some(known) = self.lists.lock().get(def) {
            return known.as_deref().cloned();
        }
        // (Outside the lock: a dynamic subset's members are a query.)
        let made = parse(self.model, def, self.filter).map(Arc::new);
        self.lists.lock().insert(def.into(), made.clone());
        made.as_deref().cloned()
    }
}

/// Whether a cell has a picklist without the value (nothing, an empty cell,
/// is in every list).
pub fn refuses(model: &Model, cube: &Cube, coords: &[ElementId], value: &CellValue, filter: &dyn MemberFilter) -> bool {
    let (text, number) = match value {
        CellValue::Number(n) => (String::new(), Some(*n)),
        CellValue::String(t) => (t.trim().to_lowercase(), None),
    };
    if number == Some(0.0) || number.is_none() && text.is_empty() {
        return false;
    }
    picklist(model, cube, coords, filter).is_some_and(|list| {
        !list.iter().any(|v| match number {
            Some(n) => v.trim().parse() == Ok(n),
            None => v.trim().to_lowercase() == text,
        })
    })
}

fn parse(model: &Model, def: &str, filter: &dyn MemberFilter) -> Option<Vec<String>> {
    let def = def.trim();
    if def.is_empty() {
        return None;
    }
    let lower = def.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("static").map(|_| &def[6..]) {
        let mut chars = rest.chars();
        let sep = chars.next()?;
        return Some(chars.as_str().split(sep).map(str::to_string).collect());
    }
    if lower.starts_with("dimension:") {
        let d = model.dimension(&def[10..]).ok()?;
        let h = d.default_hierarchy()?;
        let hidden = filter.restricts_elements();
        return Some(
            h.members()
                .filter(|&e| !hidden || filter.visible(d.name(), h.name(), e))
                .map(|e| d.element_name(e).to_string())
                .collect(),
        );
    }
    if lower.starts_with("subset:") {
        let (dim, sub) = def[7..].split_once(':')?;
        let d = model.dimension(dim).ok()?;
        let h = d.default_hierarchy()?;
        let s = h.subset(sub)?;
        return Some(match &s.expression {
            None if !filter.restricts_elements() => s.elements.clone(),
            None => s
                .elements
                .iter()
                .filter(|name| d.lookup_in(h, name).is_ok_and(|e| filter.visible(d.name(), h.name(), e)))
                .cloned()
                .collect(),
            Some(expr) => {
                let axis = crate::mdx::execute_set(model, expr, crate::mdx::MdxOptions::default(), filter).ok()?;
                axis.tuples.iter().filter_map(|t| t.first().map(|m| m.name.to_string())).collect()
            }
        });
    }
    None
}
