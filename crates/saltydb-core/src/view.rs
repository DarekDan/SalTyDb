//! Public cube views: MDX views and native views (column, row and title
//! subsets with empty-row/column suppression). Native views are executed by
//! compiling them to MDX.

use serde::{Deserialize, Serialize};

use crate::cube::Cube;
use crate::dimension::{Dimension, Hierarchy};
use crate::error::{Error, Result};
use crate::mdx::{CellSource, MdxOptions, MemberFilter};
use crate::model::Model;
use crate::name::NameKey;
use crate::ElementId;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct View {
    pub name: String,
    pub kind: ViewKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ViewKind {
    Mdx { mdx: String },
    Native(NativeView),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeView {
    pub columns: Vec<ViewAxis>,
    pub rows: Vec<ViewAxis>,
    pub titles: Vec<ViewTitle>,
    pub suppress_empty_columns: bool,
    pub suppress_empty_rows: bool,
    pub format_string: String,
    /// What the view gives as a process's data source.
    pub extract: ViewExtract,
}

/// What a view gives when a process reads it as its data source (the
/// `ViewExtractSkip...Set` functions). The settings are the view's: a view
/// one process prepares is read with them by another, as on the reference
/// server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewExtract {
    /// Leaves out empty cells (a zero, an empty string).
    pub skip_zeroes: bool,
    /// Leaves out consolidated cells.
    pub skip_calcs: bool,
    /// Leaves out cells a rule gives.
    pub skip_rule_values: bool,
    /// Leaves out strings stored at consolidated coordinates (given
    /// otherwise, also when consolidated cells are left out).
    pub skip_consolidated_strings: bool,
}

impl Default for ViewExtract {
    fn default() -> Self {
        ViewExtract { skip_zeroes: true, skip_calcs: true, skip_rule_values: false, skip_consolidated_strings: false }
    }
}

/// One dimension of a view axis and the subset that selects its members.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewAxis {
    pub dimension: String,
    pub hierarchy: String,
    pub subset: SubsetRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SubsetRef {
    /// A public subset of the hierarchy.
    Named(String),
    /// An unnamed static subset.
    Elements(Vec<String>),
    /// An unnamed dynamic subset (MDX set expression).
    Expression(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewTitle {
    pub axis: ViewAxis,
    /// Selected element (default: the subset's first member).
    #[serde(deserialize_with = "crate::stored::required")]
    pub selected: Option<String>,
}

/// A dimension of a native view taken off the axis it is on and put on
/// another (the process functions `View...DimensionSet`, `ViewSubsetAssign`,
/// `ViewTitleElementSet`), as the view is when the change lands: the other
/// entries of both axes stay as they are then. A dimension the view no
/// longer has is passed over.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxisMove {
    pub dimension: String,
    pub to: AxisPlace,
    /// The subset the entry takes (`None`: the one it has).
    #[serde(deserialize_with = "crate::stored::required")]
    pub subset: Option<SubsetRef>,
}

/// Where an [`AxisMove`] puts its dimension.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AxisPlace {
    /// On the columns, before the entry at this index (0-based; at the end
    /// where there are fewer).
    Columns(usize),
    /// On the rows, likewise.
    Rows(usize),
    /// At the end of the titles.
    Titles(TitleElement),
}

/// The element a dimension put on the titles shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TitleElement {
    /// The one it had there (none where it was on another axis).
    Kept,
    /// This one (`None`: the subset's first member).
    Set(Option<String>),
}

/// The parts of a view a change gives (`None`: kept as they are when the
/// change lands, so parts changed meanwhile by others stay).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ViewPatch {
    /// A native view's axes given: each replaces that axis, and a
    /// dimension put on one is taken off the axes not given.
    #[serde(deserialize_with = "crate::stored::required")]
    pub columns: Option<Vec<ViewAxis>>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub rows: Option<Vec<ViewAxis>>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub titles: Option<Vec<ViewTitle>>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub suppress_empty_columns: Option<bool>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub suppress_empty_rows: Option<bool>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub format_string: Option<String>,
    /// What the view gives as a process's data source (`ViewExtract`).
    #[serde(deserialize_with = "crate::stored::required")]
    pub skip_zeroes: Option<bool>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub skip_calcs: Option<bool>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub skip_rule_values: Option<bool>,
    #[serde(deserialize_with = "crate::stored::required")]
    pub skip_consolidated_strings: Option<bool>,
    /// A native view's dimension taken off its axis and put on another.
    #[serde(deserialize_with = "crate::stored::required")]
    pub axis_move: Option<AxisMove>,
    /// The view made an MDX view of this query.
    #[serde(deserialize_with = "crate::stored::required")]
    pub mdx: Option<String>,
    /// A native view's elements that are no more are left out of it (as
    /// the view functions of a process keep a view) before it is checked;
    /// otherwise a view naming one is refused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub drop_missing: bool,
}

impl ViewPatch {
    /// Whether the patch gives parts of a native view.
    fn native(&self) -> bool {
        self.columns.is_some()
            || self.rows.is_some()
            || self.titles.is_some()
            || self.suppress_empty_columns.is_some()
            || self.suppress_empty_rows.is_some()
            || self.format_string.is_some()
            || self.skip_zeroes.is_some()
            || self.skip_calcs.is_some()
            || self.skip_rule_values.is_some()
            || self.skip_consolidated_strings.is_some()
            || self.axis_move.is_some()
    }

    /// The given parts put into `v` (parts of a native view into an MDX view,
    /// or a native view left with no axis, are refused).
    pub fn apply(&self, v: &mut View) -> Result<()> {
        if let Some(mdx) = &self.mdx {
            v.kind = ViewKind::Mdx { mdx: mdx.clone() };
        }
        if !self.native() {
            return Ok(());
        }
        let ViewKind::Native(n) = &mut v.kind else {
            return Err(Error::invalid(format!("View '{}' is an MDX view: it has no axes to change", v.name)));
        };
        let moved: Vec<NameKey> = [&self.columns, &self.rows]
            .into_iter()
            .flatten()
            .flatten()
            .chain(self.titles.iter().flatten().map(|t| &t.axis))
            .map(|a| NameKey::new(&a.dimension))
            .collect();
        let stays = |a: &ViewAxis| !moved.contains(&NameKey::new(&a.dimension));
        n.columns.retain(stays);
        n.rows.retain(stays);
        n.titles.retain(|t| stays(&t.axis));
        if let Some(columns) = &self.columns {
            n.columns = columns.clone();
        }
        if let Some(rows) = &self.rows {
            n.rows = rows.clone();
        }
        if let Some(titles) = &self.titles {
            n.titles = titles.clone();
        }
        if let Some(m) = &self.axis_move {
            m.apply(n);
        }
        if let Some(b) = self.suppress_empty_columns {
            n.suppress_empty_columns = b;
        }
        if let Some(b) = self.suppress_empty_rows {
            n.suppress_empty_rows = b;
        }
        if let Some(f) = &self.format_string {
            n.format_string = f.clone();
        }
        let x = &mut n.extract;
        for (to, given) in [
            (&mut x.skip_zeroes, self.skip_zeroes),
            (&mut x.skip_calcs, self.skip_calcs),
            (&mut x.skip_rule_values, self.skip_rule_values),
            (&mut x.skip_consolidated_strings, self.skip_consolidated_strings),
        ] {
            if let Some(b) = given {
                *to = b;
            }
        }
        if n.columns.is_empty() && n.rows.is_empty() && n.titles.is_empty() {
            return Err(Error::invalid(format!("View '{}' would have no axis", v.name)));
        }
        Ok(())
    }
}

impl AxisMove {
    fn apply(&self, n: &mut NativeView) {
        let key = NameKey::new(&self.dimension);
        let same = |a: &ViewAxis| NameKey::new(&a.dimension) == key;
        let (mut entry, mut had) = (None, None);
        for list in [&mut n.columns, &mut n.rows] {
            if let Some(i) = list.iter().position(same) {
                entry = Some(list.remove(i));
            }
        }
        if let Some(i) = n.titles.iter().position(|t| same(&t.axis)) {
            let t = n.titles.remove(i);
            had = t.selected;
            entry = Some(t.axis);
        }
        let Some(mut entry) = entry else { return };
        if let Some(subset) = &self.subset {
            entry.subset = subset.clone();
        }
        match &self.to {
            AxisPlace::Columns(i) => n.columns.insert((*i).min(n.columns.len()), entry),
            AxisPlace::Rows(i) => n.rows.insert((*i).min(n.rows.len()), entry),
            AxisPlace::Titles(element) => {
                let selected = match element {
                    TitleElement::Kept => had,
                    TitleElement::Set(e) => e.clone(),
                };
                n.titles.push(ViewTitle { axis: entry, selected });
            }
        }
    }
}

fn esc(s: &str) -> String {
    s.replace(']', "]]")
}

fn quote(s: &str) -> String {
    s.replace('"', "\"\"")
}

impl ViewAxis {
    fn hier(&self) -> String {
        format!("[{}].[{}]", esc(&self.dimension), esc(&self.hierarchy))
    }

    /// The axis entry's members as an MDX set. One that may come out empty
    /// with nothing in it to tell its hierarchy names that too: the
    /// hierarchy stays on its axis.
    pub fn set_mdx(&self) -> String {
        let nothing = || format!("HEAD({{{}.DEFAULTMEMBER}}, 0)", self.hier());
        match &self.subset {
            SubsetRef::Named(n) => {
                format!("{{{}SubsetToSet({}, \"{}\")}}", crate::compat::NAME_PREFIX, self.hier(), quote(n))
            }
            SubsetRef::Elements(e) => {
                let items = e.iter().map(|x| format!("{}.[{}]", self.hier(), esc(x)));
                format!("{{{}}}", std::iter::once(nothing()).chain(items).collect::<Vec<_>>().join(", "))
            }
            // (An expression that may end in a `//` or `--` comment ends a
            // line: the comment must not take the brace after it.)
            SubsetRef::Expression(x) => {
                let end = if x.contains("//") || x.contains("--") { "\n" } else { "" };
                match self.selects(x) {
                    Selects::Nothing => format!("{{{}}}", nothing()),
                    Selects::Members => format!("{{{}, {x}{end}}}", nothing()),
                    Selects::Set => format!("{{{x}{end}}}"),
                }
            }
        }
    }
}

/// What an axis's expression is, by how it is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Selects {
    /// Not to be read, or the empty set. (One that cannot be read gives no
    /// members, as on the reference server.)
    Nothing,
    /// Members named one by one (or a range of them).
    Members,
    /// A set made by a function, or of a whole hierarchy.
    Set,
}

impl ViewAxis {
    fn selects(&self, expression: &str) -> Selects {
        use crate::mdx::ast::Expr;
        fn kind(e: &Expr) -> Selects {
            match e {
                Expr::Set(items) => items.iter().map(kind).find(|k| *k != Selects::Nothing).unwrap_or(Selects::Nothing),
                Expr::Id(parts) if parts.len() > 2 => Selects::Members,
                Expr::Method { name, .. } if name.eq_ignore_ascii_case("members") => Selects::Set,
                Expr::Range(..) | Expr::Method { .. } => Selects::Members,
                _ => Selects::Set,
            }
        }
        crate::mdx::parser::parse_expression(expression).map_or(Selects::Nothing, |e| kind(&e))
    }

    /// Whether the entry is every element of its hierarchy, whatever the
    /// data: known without working it out.
    pub fn is_all(&self) -> bool {
        let SubsetRef::Expression(x) = &self.subset else { return false };
        let mut e = match crate::mdx::parser::parse_expression(x) {
            Ok(e) => e,
            Err(_) => return false,
        };
        while let crate::mdx::ast::Expr::Set(items) = &mut e {
            if items.len() != 1 {
                return false;
            }
            e = items.remove(0);
        }
        let of = match &e {
            crate::mdx::ast::Expr::Call { name, args } if name.eq_ignore_ascii_case(crate::compat::SUBSET_ALL) => {
                args.first()
            }
            crate::mdx::ast::Expr::Method { target, name, args: None } if name.eq_ignore_ascii_case("members") => {
                Some(&**target)
            }
            _ => None,
        };
        let Some(crate::mdx::ast::Expr::Id(parts)) = of else { return false };
        let is = |i: usize, name: &str| NameKey::new(&parts[i].name) == NameKey::new(name);
        match parts.len() {
            1 => is(0, &self.dimension) && NameKey::new(&self.hierarchy) == NameKey::new(&self.dimension),
            2 => is(0, &self.dimension) && is(1, &self.hierarchy),
            _ => false,
        }
    }
}

/// An element of a hierarchy by its name, alias or path of parents.
fn element(d: &Dimension, h: &Hierarchy, name: &str) -> Option<ElementId> {
    d.lookup_in(h, name).or_else(|_| d.lookup_in(h, name.rsplit('^').next().unwrap_or(name))).ok()
}

/// Whether a view gives each dimension of its cube one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placed {
    Once,
    /// A dimension of the cube is on no axis; or none is missing and a
    /// hierarchy is there twice.
    NotAll,
    /// A dimension is missing and a hierarchy is there twice.
    Twice,
}

impl NativeView {
    /// Whether the view places the dimensions of its cube. (Two hierarchies
    /// of one dimension may both be placed.)
    pub fn placed(&self, cube: &Cube) -> Placed {
        let mut seen = std::collections::HashSet::new();
        let mut twice = false;
        for a in self.columns.iter().chain(&self.rows).chain(self.titles.iter().map(|t| &t.axis)) {
            twice |= !seen.insert((NameKey::new(&a.dimension), NameKey::new(&a.hierarchy)));
        }
        let missing = cube.dimensions().iter().any(|d| !seen.iter().any(|(s, _)| *s == NameKey::new(d)));
        match (missing, twice) {
            (false, false) => Placed::Once,
            (true, true) => Placed::Twice,
            _ => Placed::NotAll,
        }
    }

    /// Checks that the view's hierarchies, subsets and elements exist.
    pub fn check(&self, model: &Model, cube: &Cube) -> Result<()> {
        for a in self.columns.iter().chain(&self.rows).chain(self.titles.iter().map(|t| &t.axis)) {
            if !cube.dimensions().iter().any(|d| NameKey::new(d) == NameKey::new(&a.dimension)) {
                return Err(Error::invalid(format!("dimension '{}' is not in cube '{}'", a.dimension, cube.name())));
            }
            let d = model.dimension(&a.dimension)?;
            let h = d.hierarchy_or_err(&a.hierarchy)?;
            match &a.subset {
                SubsetRef::Named(n) => {
                    h.subset(n).ok_or_else(|| Error::not_found("Subset", n.clone()))?;
                }
                SubsetRef::Elements(es) => {
                    for e in es {
                        d.lookup_in(h, e)?;
                    }
                }
                SubsetRef::Expression(_) => {}
            }
        }
        for t in &self.titles {
            if let Some(s) = &t.selected {
                model.dimension(&t.axis.dimension)?.lookup(&t.axis.hierarchy, s)?;
            }
        }
        Ok(())
    }

    /// Leaves out the elements that are no more.
    pub fn without_missing(&mut self, model: &Model) {
        let axes = self.columns.iter_mut().chain(&mut self.rows);
        for a in axes.chain(self.titles.iter_mut().map(|t| &mut t.axis)) {
            let Ok(d) = model.dimension(&a.dimension) else { continue };
            let Some(h) = d.hierarchy(&a.hierarchy) else { continue };
            if let SubsetRef::Elements(es) = &mut a.subset {
                es.retain(|e| d.lookup_in(h, e).is_ok());
            }
        }
        for t in &mut self.titles {
            let Ok(d) = model.dimension(&t.axis.dimension) else { continue };
            let gone = |s: &String| d.lookup(&t.axis.hierarchy, s).is_err();
            if t.selected.as_ref().is_some_and(gone) {
                t.selected = None;
            }
        }
    }

    /// The view with the element each title stands at: the selected one
    /// while its subset has it, else the subset's first. `None`: the
    /// subset of a title has no elements.
    pub fn settled(
        &self,
        model: &Model,
        opts: MdxOptions,
        filter: &dyn MemberFilter,
        source: Option<&dyn CellSource>,
    ) -> Result<Option<NativeView>> {
        let mut view = self.clone();
        for t in &mut view.titles {
            let d = model.dimension(&t.axis.dimension)?;
            let h = d.hierarchy_or_err(&t.axis.hierarchy)?;
            let selected = t.selected.as_deref().and_then(|s| element(d, h, s));
            if t.axis.is_all() {
                if selected.is_none() {
                    t.selected = None;
                }
                continue;
            }
            let visible = |e: ElementId| filter.visible(d.name(), h.name(), e);
            let names: Vec<String> = match &t.axis.subset {
                SubsetRef::Elements(es) => es.clone(),
                SubsetRef::Expression(x) if t.axis.selects(x) == Selects::Nothing => Vec::new(),
                _ => {
                    // (One the user may not see is in no set made for them:
                    // it stays where it is, its cells hidden.)
                    if selected.is_some_and(|e| !visible(e)) {
                        continue;
                    }
                    let set = crate::mdx::execute_set_with(model, &t.axis.set_mdx(), opts, filter, source)?;
                    set.tuples.iter().filter_map(|t| t.first().map(|m| m.name.to_string())).collect()
                }
            };
            let mut there = names.iter().filter_map(|n| element(d, h, n).map(|e| (n, e)));
            if selected.is_some_and(|s| there.clone().any(|(_, e)| e == s)) {
                continue;
            }
            match there.find(|(_, e)| visible(*e)) {
                Some((name, _)) => t.selected = Some(name.clone()),
                None => return Ok(None),
            }
        }
        Ok(Some(view))
    }

    /// The MDX query equivalent to the view. (Elements it names that are no
    /// more are left out of its axes.)
    pub fn to_mdx(&self, cube: &str) -> String {
        // An axis without dimensions holds the empty tuple (one row or column).
        let axis = |entries: &[ViewAxis]| -> String {
            if entries.is_empty() {
                "{()}".to_string()
            } else {
                let sets: Vec<String> = entries.iter().map(ViewAxis::set_mdx).collect();
                format!("{} {}", crate::compat::IGNORE_BAD_TUPLES, sets.join(" * "))
            }
        };
        let ne = |b: bool| if b { "NON EMPTY " } else { "" };
        let mut q = format!(
            "SELECT {}{} ON 0, {}{} ON 1",
            ne(self.suppress_empty_columns),
            axis(&self.columns),
            ne(self.suppress_empty_rows),
            axis(&self.rows)
        );
        q.push_str(&format!(" FROM [{}]", esc(cube)));
        if !self.titles.is_empty() {
            let members: Vec<String> = self
                .titles
                .iter()
                .map(|t| match &t.selected {
                    Some(s) => format!("{}.[{}]", t.axis.hier(), esc(s)),
                    None => format!("{}.ITEM(0).ITEM(0)", t.axis.set_mdx()),
                })
                .collect();
            q.push_str(&format!(" WHERE ({})", members.join(", ")));
        }
        q
    }
}

impl View {
    /// MDX executed for the view.
    pub fn mdx(&self, cube: &str) -> String {
        match &self.kind {
            ViewKind::Mdx { mdx } => mdx.clone(),
            ViewKind::Native(n) => n.to_mdx(cube),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_view_compiles_to_mdx() {
        let ax = |d: &str, s: SubsetRef| ViewAxis { dimension: d.into(), hierarchy: d.into(), subset: s };
        let v = NativeView {
            columns: vec![ax("M", SubsetRef::Elements(vec!["X".into(), "Y]".into()]))],
            rows: vec![
                ax("R", SubsetRef::Named("Leaves".into())),
                ax("P", SubsetRef::Expression("[P].[P].Members".into())),
            ],
            titles: vec![ViewTitle {
                axis: ax("V", SubsetRef::Elements(vec!["Act".into()])),
                selected: Some("Act".into()),
            }],
            suppress_empty_columns: false,
            suppress_empty_rows: true,
            format_string: "0.00".into(),
            extract: ViewExtract::default(),
        };
        assert_eq!(
            v.to_mdx("C"),
            format!(
                "SELECT {IGNORE} {{HEAD({{[M].[M].DEFAULTMEMBER}}, 0), [M].[M].[X], [M].[M].[Y]]]}} ON 0, NON EMPTY {IGNORE} {{{NAME_PREFIX}SubsetToSet([R].[R], \"Leaves\")}} * {{[P].[P].Members}} ON 1 FROM [C] WHERE ([V].[V].[Act])",
                IGNORE = crate::compat::IGNORE_BAD_TUPLES,
                NAME_PREFIX = crate::compat::NAME_PREFIX
            )
        );
    }
}
