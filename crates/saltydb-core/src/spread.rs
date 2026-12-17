//! Data spreading: The reference server spreading commands written as cell values.
//!
//! Syntax: `<code>[+|~][<direction>...][<parameters>]`. `+` adds the result
//! to the current values, `~` subtracts it. Directions (`>` right, `<` left,
//! `|` down, `^` up) spread over a range of a cellset grid starting at the
//! written cell; they are ignored for single cells (the cube's update action).
//!
//! | Command | Leaf cell | Consolidated cell |
//! | --- | --- | --- |
//! | `P n` (proportional) | sets `n` | scales the non-empty leaves to total `n`; spreads `n` equally over all leaves (by weight) when they are all empty |
//! | `S n` (equal), `R n` (repeat) | sets `n` | like `P n` when leaves hold data, otherwise refused (in a grid range: equal) |
//! | `P% p` (percent) | multiplies by `p / 100` | multiplies every leaf by `p / 100` |
//! | `C` (clear) | clears | clears every leaf |
//! | `LR n` (repeat leaves) | sets `n` | no change |
//! | `SL a:b` (straight line), `GR a:g` (growth %) | grid ranges only | |
//! | `LS n` (equal over populated leaves) | sets `n` | every non-empty leaf gets the same value, totalling `n`; refused when all are empty |
//! | `RP n` (relative proportional) | sets `n` | with a reference consolidation: spreads `n` in proportion to its leaves; without: like `P n` but refused when empty |
//! | `H` / `RH` | holds / releases the leaf | holds / releases every leaf beneath |
//! | `HC` / `RC` | | holds / releases the consolidated value (`RC` only releases that exact cell) |
//!
//! In a range, `R n` writes `n` to every cell, `S n` writes `n / cells`,
//! `P n` scales the cells to total `n`, `SL` interpolates and `GR` grows
//! from the origin outwards. Cells consolidated along a direction's axis are
//! skipped (unless the range is the origin alone); the other consolidated
//! cells are spread into their leaves.
//!
//! Holds belong to a user and a cube. Spreading into a consolidation keeps
//! held leaves (and the leaves of held consolidations) unchanged and spreads
//! the remainder over the others. Writing a leaf beneath a held
//! consolidation adjusts its unheld siblings so the total stays put; the held
//! consolidation itself refuses writes.
//!
//! A reference cell (`ReferenceCell@odata.bind`) must match the target on
//! its consolidated dimensions and be a leaf where the target is a leaf
//! (else `SpreadConsolidationRuleFailed`). Malformed commands, including
//! `RA`, fail with code 143.

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::cube::{CellKind, Cube};
use crate::dimension::{Dimension, ElementId};
use crate::model::Model;
use crate::ops::CellWrite;
use crate::value::CellValue;
use crate::{Error, Result};

use std::sync::Arc;

/// Largest number of leaves an equal spread (or a hold) may cover.
pub const MAX_EQUAL_LEAVES: u128 = 5_000_000;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Code {
    Proportional,
    Equal,
    Repeat,
    Percent,
    Clear,
    RepeatLeaves,
    StraightLine,
    Growth,
    Hold,
    HoldConsolidated,
    Release,
    ReleaseConsolidated,
    EqualLeaves,
    RelativeProportional,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Directions {
    left: bool,
    right: bool,
    up: bool,
    down: bool,
}

impl Directions {
    fn any(self) -> bool {
        self.left || self.right || self.up || self.down
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Command {
    code: Code,
    /// +1 add, -1 subtract, 0 replace.
    modifier: i8,
    dirs: Directions,
    a: f64,
    b: f64,
}

/// A number written with its thousands parted, without what parts them.
fn ungrouped(text: &str) -> Option<String> {
    let t = text.trim();
    let late = t.find('.').is_some_and(|dot| t[dot..].contains(','));
    if late || !t.contains([',', ' ']) || !t.starts_with(|c: char| c.is_ascii_digit() || "+-.,".contains(c)) {
        return None;
    }
    let kept = t.replace([',', ' '], "");
    kept.parse::<f64>().is_ok_and(f64::is_finite).then_some(kept)
}

fn spread_failed() -> Error {
    Error::TypeMismatch("The values could not be spread over the cells.".into())
}

fn not_updatable() -> Error {
    Error::NotUpdatable("Attempt to update a non-updatable cell".into())
}

fn consolidation_hold() -> Error {
    Error::ConsolidationHold("Unable to update cell data because of Consolidation Hold".into())
}

/// Parses a spreading command; `None` when the text is a plain number.
fn parse(text: &str) -> Option<Result<Command>> {
    let t = text.trim();
    if t.parse::<f64>().is_ok() {
        return None;
    }
    let upper = t.to_ascii_uppercase();
    let codes: &[(&str, Code)] = &[
        ("P%", Code::Percent),
        ("LS", Code::EqualLeaves),
        ("RP", Code::RelativeProportional),
        ("LR", Code::RepeatLeaves),
        ("SL", Code::StraightLine),
        ("GR", Code::Growth),
        ("HC", Code::HoldConsolidated),
        ("RH", Code::Release),
        ("RC", Code::ReleaseConsolidated),
        ("P", Code::Proportional),
        ("S", Code::Equal),
        ("R", Code::Repeat),
        ("C", Code::Clear),
        ("H", Code::Hold),
    ];
    let Some((code, rest)) = codes.iter().find_map(|(p, c)| upper.strip_prefix(p).map(|r| (*c, r))) else {
        return Some(Err(spread_failed()));
    };
    Some(parse_rest(code, rest))
}

fn parse_rest(code: Code, rest: &str) -> Result<Command> {
    let mut rest = rest.trim_start();
    let mut modifier = 0;
    let takes_value = matches!(
        code,
        Code::Proportional
            | Code::Equal
            | Code::Repeat
            | Code::Percent
            | Code::EqualLeaves
            | Code::RelativeProportional
            | Code::RepeatLeaves
            | Code::StraightLine
            | Code::Growth
    );
    if takes_value {
        if let Some(r) = rest.strip_prefix('+') {
            modifier = 1;
            rest = r;
        } else if let Some(r) = rest.strip_prefix('~') {
            modifier = -1;
            rest = r;
        }
    }
    let mut dirs = Directions::default();
    loop {
        rest = rest.trim_start();
        match rest.chars().next() {
            Some('<') => dirs.left = true,
            Some('>') => dirs.right = true,
            Some('^') => dirs.up = true,
            Some('|') => dirs.down = true,
            _ => break,
        }
        rest = &rest[1..];
    }
    // What goes to the leaves beneath one cell has no direction.
    if dirs.any() && matches!(code, Code::EqualLeaves | Code::RelativeProportional | Code::RepeatLeaves) {
        return Err(spread_failed());
    }
    let rest = rest.trim();
    let num = |s: &str| s.trim().parse::<f64>().map_err(|_| spread_failed());
    let (a, b) = match code {
        Code::Clear | Code::Hold | Code::HoldConsolidated | Code::Release | Code::ReleaseConsolidated => {
            if !rest.is_empty() {
                return Err(spread_failed());
            }
            (0.0, 0.0)
        }
        Code::StraightLine | Code::Growth => {
            let (x, y) = rest.split_once(':').ok_or_else(spread_failed)?;
            (num(x)?, num(y)?)
        }
        _ => (num(rest)?, 0.0),
    };
    Ok(Command { code, modifier, dirs, a, b })
}

// ----- holds -----

/// Holds of one user on one cube.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Holds {
    /// Held leaf cells.
    pub leaves: FxHashSet<Vec<ElementId>>,
    /// Held consolidated cells (`HC`).
    pub consolidated: FxHashSet<Vec<ElementId>>,
}

impl Holds {
    pub fn is_empty(&self) -> bool {
        self.leaves.is_empty() && self.consolidated.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HoldAction {
    /// Hold the leaves of the cells.
    Hold,
    /// Hold the (consolidated) cells' values.
    HoldConsolidated,
    /// Release the leaf holds beneath the cells.
    Release,
    /// Release the consolidation hold of exactly these cells.
    ReleaseConsolidated,
}

/// A change of a user's holds (logged as `Op::SetHolds`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HoldChange {
    pub action: HoldAction,
    pub cells: Vec<Vec<ElementId>>,
}

/// Whether cell `outer` covers `inner` (equal, or `inner` a leaf beneath).
fn covers(dims: &[Arc<Dimension>], outer: &[ElementId], inner: &[ElementId]) -> bool {
    dims.iter()
        .zip(outer.iter().zip(inner))
        .all(|(d, (&o, &i))| o == i || (!d.element_type(o).is_leaf() && d.leaf_weights(o).iter().any(|(e, _)| e == i)))
}

/// Applies a hold change (staging of `Op::SetHolds`).
pub fn apply_holds(dims: &[Arc<Dimension>], holds: &mut Holds, change: &HoldChange) -> Result<()> {
    for cell in &change.cells {
        if cell.len() != dims.len() {
            return Err(Error::WrongArity { expected: dims.len(), got: cell.len() });
        }
        match change.action {
            HoldAction::Hold => {
                for leaf in leaf_tuples(dims, cell)? {
                    holds.leaves.insert(leaf);
                }
            }
            HoldAction::HoldConsolidated => {
                // (Of a leaf it holds nothing.)
                if !dims.iter().zip(cell).all(|(d, &e)| d.element_type(e).is_leaf()) {
                    holds.consolidated.insert(cell.clone());
                }
            }
            HoldAction::Release => holds.leaves.retain(|l| !covers(dims, cell, l)),
            HoldAction::ReleaseConsolidated => {
                holds.consolidated.remove(cell);
            }
        }
    }
    Ok(())
}

/// Whether the (possibly consolidated) cell `inner` lies at or beneath `outer`.
fn beneath(dims: &[Arc<Dimension>], outer: &[ElementId], inner: &[ElementId]) -> bool {
    dims.iter().zip(outer.iter().zip(inner)).all(|(d, (&o, &i))| {
        if o == i {
            return true;
        }
        if d.element_type(o).is_leaf() {
            return false;
        }
        let outer_leaves = d.leaf_weights(o);
        let inner_leaves = d.leaf_weights(i);
        !inner_leaves.is_empty() && inner_leaves.iter().all(|(e, _)| outer_leaves.iter().any(|(x, _)| x == e))
    })
}

/// Every leaf tuple beneath a cell (string leaves excluded).
fn leaf_tuples(dims: &[Arc<Dimension>], cell: &[ElementId]) -> Result<Vec<Vec<ElementId>>> {
    let weights: Vec<Vec<(ElementId, f64)>> = dims.iter().zip(cell).map(|(d, &c)| d.leaf_weights(c).to_vec()).collect();
    let count = weights.iter().fold(1u128, |a, w| a.saturating_mul(w.len() as u128));
    if count > MAX_EQUAL_LEAVES {
        return Err(spread_failed());
    }
    Ok(product(&weights).into_iter().map(|(k, _)| k).collect())
}

/// Cross product of weighted leaf lists: (tuple, combined weight).
fn product(weights: &[Vec<(ElementId, f64)>]) -> Vec<(Vec<ElementId>, f64)> {
    if weights.iter().any(Vec::is_empty) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut idx = vec![0usize; weights.len()];
    loop {
        out.push((
            idx.iter().zip(weights).map(|(i, w)| w[*i].0).collect(),
            idx.iter().zip(weights).map(|(i, w)| w[*i].1).product(),
        ));
        let mut d = weights.len();
        loop {
            if d == 0 {
                return out;
            }
            d -= 1;
            idx[d] += 1;
            if idx[d] < weights[d].len() {
                break;
            }
            idx[d] = 0;
        }
    }
}

// ----- expansion -----

/// Where spreading reads cells (the shard leader's data in a cluster).
pub trait SpreadSource {
    /// Current numeric value of a cell (consolidated or leaf).
    fn value(&self, cube: &Cube, coords: &[ElementId]) -> Result<f64>;
    /// Non-empty stored numeric leaves beneath a cell.
    fn leaves(&self, cube: &Cube, under: &[ElementId]) -> Result<Vec<(Vec<ElementId>, f64)>>;
    /// Whether a rule gives a cell (it cannot be written).
    fn ruled(&self, cube: &Cube, coords: &[ElementId]) -> Result<bool>;
    /// The current values of many cells, read together (one message to
    /// a leader on another node, consolidations worked out as a slice).
    fn values(&self, cube: &Cube, cells: &[&[ElementId]]) -> Result<Vec<f64>> {
        cells.iter().map(|c| self.value(cube, c)).collect()
    }
    /// Whether a rule gives each of many cells.
    fn ruled_many(&self, cube: &Cube, cells: &[&[ElementId]]) -> Result<Vec<bool>> {
        cells.iter().map(|c| self.ruled(cube, c)).collect()
    }
    /// The stored leaves beneath each of many cells.
    fn leaves_many(&self, cube: &Cube, unders: &[&[ElementId]]) -> Result<Vec<Vec<(Vec<ElementId>, f64)>>> {
        unders.iter().map(|u| self.leaves(cube, u)).collect()
    }
}

/// Reads the cells held by this process.
pub struct LocalSource<'a>(pub &'a Model);

impl SpreadSource for LocalSource<'_> {
    fn value(&self, cube: &Cube, coords: &[ElementId]) -> Result<f64> {
        Ok(self.0.read_cell(cube, coords)?.as_number().unwrap_or(0.0))
    }

    fn leaves(&self, cube: &Cube, under: &[ElementId]) -> Result<Vec<(Vec<ElementId>, f64)>> {
        stored_leaves(self.0, cube, under)
    }

    fn ruled(&self, cube: &Cube, coords: &[ElementId]) -> Result<bool> {
        self.0.rule_applies(cube, coords)
    }

    fn values(&self, cube: &Cube, cells: &[&[ElementId]]) -> Result<Vec<f64>> {
        Ok(self.0.read_many(cube, cells)?.into_iter().map(|v| v.as_number().unwrap_or(0.0)).collect())
    }

    fn ruled_many(&self, cube: &Cube, cells: &[&[ElementId]]) -> Result<Vec<bool>> {
        self.0.rules_apply(cube, cells)
    }

    fn leaves_many(&self, cube: &Cube, unders: &[&[ElementId]]) -> Result<Vec<Vec<(Vec<ElementId>, f64)>>> {
        stored_leaves_many(self.0, cube, unders)
    }
}

/// Non-empty stored numeric leaves beneath a cell, from the local store.
pub fn stored_leaves(model: &Model, cube: &Cube, under: &[ElementId]) -> Result<Vec<(Vec<ElementId>, f64)>> {
    let dims = model.cube_dimensions(cube)?;
    if under.len() != dims.len() {
        return Err(Error::WrongArity { expected: dims.len(), got: under.len() });
    }
    known(&dims, under)?;
    Ok(scan_region(cube, &leaf_region(&dims, under)))
}

/// Every element of a place one its dimension has (a place asked for by a
/// peer may name ids out of range or of removed elements): not found, as
/// cells read by such ids are.
fn known(dims: &[Arc<Dimension>], under: &[ElementId]) -> Result<()> {
    match dims.iter().zip(under).find(|(d, e)| d.element(**e).is_none()) {
        Some((_, e)) => Err(Error::not_found("Element", format!("#{e}"))),
        None => Ok(()),
    }
}

/// The leaves beneath a cell, by dimension: sorted ids.
fn leaf_region(dims: &[Arc<Dimension>], under: &[ElementId]) -> Vec<Vec<ElementId>> {
    dims.iter()
        .zip(under)
        .map(|(d, &c)| {
            let mut ids: Vec<ElementId> = d.leaf_weights(c).iter().map(|(e, _)| e).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        })
        .collect()
}

/// The non-empty stored numbers of a region, in one order.
fn scan_region(cube: &Cube, region: &[Vec<ElementId>]) -> Vec<(Vec<ElementId>, f64)> {
    // The cells of the region only: the runs are searched by the key ranges
    // the leaves allow (every stored number of the cube was visited and
    // tested, once per total of a range).
    let region: Vec<Option<Vec<ElementId>>> = region.iter().map(|ids| Some(ids.clone())).collect();
    let mut filled = Vec::new();
    cube.with_store(|store| {
        store.for_each_number_in(&region, |k, v| {
            if v != 0.0 {
                filled.push((k.to_vec(), v));
            }
        });
    });
    // In one order whatever the store holds them in (recent writes, runs
    // not yet merged): what is shared out is summed in the order listed.
    // The last position counts most, as in the keys of a merged store.
    filled.sort_unstable_by(|(a, _), (b, _)| a.iter().rev().cmp(b.iter().rev()));
    filled
}

/// [`stored_leaves`] beneath each of many cells (a range of totals): one
/// scan of the region they cover together when that region is no larger
/// than theirs added up (totals along one dimension, as a row or a column
/// of a grid), a scan each otherwise (two totals apart in two dimensions
/// together cover cells beneath neither). Each list is in the order
/// [`stored_leaves`] gives.
pub fn stored_leaves_many(
    model: &Model,
    cube: &Cube,
    unders: &[&[ElementId]],
) -> Result<Vec<Vec<(Vec<ElementId>, f64)>>> {
    let dims = model.cube_dimensions(cube)?;
    if let Some(u) = unders.iter().find(|u| u.len() != dims.len()) {
        return Err(Error::WrongArity { expected: dims.len(), got: u.len() });
    }
    for u in unders {
        known(&dims, u)?;
    }
    let regions: Vec<Vec<Vec<ElementId>>> = unders.iter().map(|u| leaf_region(&dims, u)).collect();
    let size = |r: &[Vec<ElementId>]| r.iter().fold(1u128, |a, ids| a.saturating_mul(ids.len() as u128));
    let mut union: Vec<Vec<ElementId>> = vec![Vec::new(); dims.len()];
    for r in &regions {
        for (u, ids) in union.iter_mut().zip(r) {
            u.extend_from_slice(ids);
        }
    }
    for u in &mut union {
        u.sort_unstable();
        u.dedup();
    }
    let apart = regions.iter().fold(0u128, |a, r| a.saturating_add(size(r)));
    if regions.len() < 2 || size(&union) > apart {
        return Ok(regions.iter().map(|r| scan_region(cube, r)).collect());
    }
    let mut lists = vec![Vec::new(); regions.len()];
    for (k, v) in scan_region(cube, &union) {
        for (list, r) in lists.iter_mut().zip(&regions) {
            if k.iter().zip(r).all(|(e, ids)| ids.binary_search(e).is_ok()) {
                list.push((k.clone(), v));
            }
        }
    }
    Ok(lists)
}

/// What a written value turns into.
#[derive(Debug, Default)]
pub struct Expansion {
    pub writes: Vec<CellWrite>,
    pub holds: Option<HoldChange>,
}

impl Expansion {
    fn writes(writes: Vec<CellWrite>) -> Self {
        Expansion { writes, holds: None }
    }
}

/// The reference cell of a relative spread (`RP`).
pub struct Reference<'a> {
    pub cube: &'a Cube,
    pub coords: Vec<ElementId>,
}

/// One cell of a cellset grid (one page of axes 0 and 1).
#[derive(Debug, Clone)]
pub struct GridCell {
    /// `None` for cells involving calculated members.
    pub coords: Option<Vec<ElementId>>,
    pub consolidated: bool,
    pub string: bool,
    /// The column (axis 0) tuple has a consolidated member.
    pub col_consolidated: bool,
    /// The row (axis 1) tuple has a consolidated member.
    pub row_consolidated: bool,
}

/// A cellset page laid out row by row.
#[derive(Debug, Clone)]
pub struct Grid {
    pub cols: usize,
    pub cells: Vec<GridCell>,
}

struct Ctx<'a> {
    model: &'a Model,
    src: &'a dyn SpreadSource,
    cube: &'a Cube,
    /// (The model's list for the cube, shared: one was built per update.)
    dims: std::rc::Rc<[Arc<Dimension>]>,
    holds: Option<&'a Holds>,
    /// The stored leaves of the held consolidations met so far (listed
    /// once a spread, not once per leaf written beneath one).
    held_leaves: HeldLeaves,
    /// The stored leaves of the totals of a range, listed together before
    /// they are spread into (each taken once).
    listed: std::cell::RefCell<FxHashMap<Vec<ElementId>, Vec<(Vec<ElementId>, f64)>>>,
}

type HeldLeaves = std::cell::RefCell<FxHashMap<Vec<ElementId>, std::rc::Rc<Vec<(Vec<ElementId>, f64)>>>>;

/// Turns a value written to a cell into leaf writes (spreading commands on
/// numeric cells; everything else is written as is) or a hold change.
pub fn expand(
    model: &Model,
    src: &dyn SpreadSource,
    cube: &Cube,
    coords: Vec<ElementId>,
    value: CellValue,
    holds: Option<&Holds>,
) -> Result<Expansion> {
    expand_with(model, src, cube, coords, value, holds, None)
}

/// [`expand`] with the reference cell of a relative spread.
pub fn expand_with(
    model: &Model,
    src: &dyn SpreadSource,
    cube: &Cube,
    coords: Vec<ElementId>,
    value: CellValue,
    holds: Option<&Holds>,
    reference: Option<&Reference>,
) -> Result<Expansion> {
    let dims = model.cube_dims(cube)?;
    if coords.len() != dims.len() {
        return Ok(Expansion::writes(vec![CellWrite { coords, value }])); // reported by validation
    }
    let kind = Cube::classify(&dims, &coords);
    let ctx = Ctx {
        model,
        src,
        cube,
        dims,
        holds: holds.filter(|h| !h.is_empty()),
        held_leaves: Default::default(),
        listed: Default::default(),
    };
    let text = match &value {
        CellValue::String(t) if kind != CellKind::String => t.clone(),
        CellValue::Number(n) if kind == CellKind::Numeric => return Ok(Expansion::writes(ctx.leaf(coords, *n)?)),
        _ => return Ok(Expansion::writes(vec![CellWrite { coords, value }])),
    };
    // No text clears a number, and commas (before the decimals) and spaces
    // may part its thousands.
    if text.trim().is_empty() {
        return match kind {
            CellKind::Numeric => Ok(Expansion::writes(ctx.leaf(coords, 0.0)?)),
            _ => Ok(Expansion::writes(vec![CellWrite { coords, value: CellValue::Number(0.0) }])),
        };
    }
    let text = ungrouped(&text).unwrap_or(text);
    let Some(cmd) = parse(&text) else {
        return match text.trim().parse::<f64>() {
            Ok(n) if kind == CellKind::Numeric => Ok(Expansion::writes(ctx.leaf(coords, n)?)),
            _ => Ok(Expansion::writes(vec![CellWrite { coords, value }])),
        };
    };
    let cmd = cmd?;
    if let Some(action) = hold_action(cmd.code) {
        return Ok(Expansion { writes: Vec::new(), holds: Some(HoldChange { action, cells: vec![coords] }) });
    }
    if kind == CellKind::Numeric {
        // (What goes to the leaves beneath a cell is no command for a leaf.)
        if matches!(cmd.code, Code::EqualLeaves | Code::RelativeProportional | Code::RepeatLeaves) {
            return Err(spread_failed());
        }
        if src.ruled(cube, &coords)? {
            return match cmd.code {
                Code::Clear => Ok(Expansion::default()),
                _ => Err(not_updatable()),
            };
        }
        let current = src.value(cube, &coords)?;
        let v = match cmd.code {
            Code::Proportional | Code::Equal | Code::Repeat | Code::StraightLine | Code::Growth => cmd.a,
            Code::Percent => current * (cmd.a / 100.0),
            Code::Clear => 0.0,
            _ => return Err(not_updatable()),
        };
        return Ok(Expansion::writes(ctx.leaf(coords, ctx.modified(cmd, current, v))?));
    }
    let current = src.value(cube, &coords)?;
    let spread = match cmd.code {
        Code::Clear => Spread::Clear,
        Code::Percent => Spread::Total(ctx.modified(cmd, current, current * (cmd.a / 100.0)), false),
        Code::RepeatLeaves => Spread::Repeat(cmd.a, cmd.modifier),
        Code::Proportional => Spread::Total(ctx.modified(cmd, current, cmd.a), true),
        Code::Equal | Code::Repeat | Code::StraightLine | Code::Growth => {
            Spread::Total(ctx.modified(cmd, current, cmd.a), false)
        }
        Code::EqualLeaves => Spread::EqualFilled(cmd.a, cmd.modifier),
        Code::RelativeProportional => match reference {
            None => Spread::Total(ctx.modified(cmd, current, cmd.a), false),
            Some(r) => return Ok(Expansion::writes(ctx.relative(&coords, r, cmd)?)),
        },
        _ => return Err(not_updatable()),
    };
    Ok(Expansion::writes(ctx.consolidated(&coords, spread)?))
}

/// Whether `value` written to a non-string cell parses as a directional
/// spreading command (so the cellset's 2D page grid is required).
pub fn needs_grid(cell_is_string: bool, value: &CellValue) -> bool {
    match value {
        CellValue::String(t) if !cell_is_string && !t.trim().is_empty() && !t.contains(',') => {
            matches!(parse(t), Some(Ok(c)) if c.dirs.any())
        }
        _ => false,
    }
}

/// Expands a value written to a cellset cell (`origin` indexes `grid.cells`).
/// Commands with directions spread over the range; anything else behaves like
/// [`expand`].
pub fn expand_grid(
    model: &Model,
    src: &dyn SpreadSource,
    cube: &Cube,
    grid: &Grid,
    origin: usize,
    value: CellValue,
    holds: Option<&Holds>,
) -> Result<Expansion> {
    let cell = &grid.cells[origin];
    let cmd = match &value {
        CellValue::String(t) if !cell.string && !t.trim().is_empty() && !t.contains(',') => parse(t),
        _ => None,
    };
    let cmd = match cmd {
        Some(Ok(c)) if c.dirs.any() => c,
        Some(Err(e)) => return Err(e),
        _ => {
            let coords = cell.coords.clone().ok_or_else(spread_failed)?;
            return expand(model, src, cube, coords, value, holds);
        }
    };
    let dims = model.cube_dims(cube)?;
    let ctx = Ctx {
        model,
        src,
        cube,
        dims,
        holds: holds.filter(|h| !h.is_empty()),
        held_leaves: Default::default(),
        listed: Default::default(),
    };
    let cols = grid.cols.max(1);
    let rows = grid.cells.len() / cols;
    let (r0, c0) = (origin / cols, origin % cols);
    let col_range: Vec<usize> = match (cmd.dirs.left, cmd.dirs.right) {
        (true, true) => (0..cols).collect(),
        (false, true) => (c0..cols).collect(),
        (true, false) => (0..=c0).rev().collect(),
        (false, false) => vec![c0],
    };
    let row_range: Vec<usize> = match (cmd.dirs.up, cmd.dirs.down) {
        (true, true) => (0..rows).collect(),
        (false, true) => (r0..rows).collect(),
        (true, false) => (0..=r0).rev().collect(),
        (false, false) => vec![r0],
    };
    let horizontal = cmd.dirs.left || cmd.dirs.right;
    let vertical = cmd.dirs.up || cmd.dirs.down;
    let all: Vec<usize> = row_range.iter().flat_map(|&r| col_range.iter().map(move |&c| r * cols + c)).collect();
    let single = all.len() == 1;
    let mut range: Vec<&GridCell> = all
        .iter()
        .map(|&i| &grid.cells[i])
        .filter(|g| single || !((horizontal && g.col_consolidated) || (vertical && g.row_consolidated) || g.string))
        .filter(|g| g.coords.is_some())
        .collect();
    if range.is_empty() {
        return Err(not_updatable());
    }
    let mut coords: Vec<&Vec<ElementId>> = range.iter().map(|g| g.coords.as_ref().expect("filtered")).collect();
    if let Some(action) = hold_action(cmd.code) {
        return Ok(Expansion {
            writes: Vec::new(),
            holds: Some(HoldChange { action, cells: coords.into_iter().cloned().collect() }),
        });
    }
    // Leaves a rule gives are no part of the range (asked of them together).
    let leaves: Vec<&[ElementId]> =
        range.iter().zip(&coords).filter(|(g, _)| !g.consolidated).map(|(_, c)| c.as_slice()).collect();
    let mut ruled = src.ruled_many(cube, &leaves)?.into_iter();
    let free: Vec<bool> = range.iter().map(|g| g.consolidated || !ruled.next().unwrap_or(false)).collect();
    if free.contains(&false) {
        let mut keep = free.iter();
        range.retain(|_| *keep.next().expect("one each"));
        let mut keep = free.iter();
        coords.retain(|_| *keep.next().expect("one each"));
        if range.is_empty() && cmd.code != Code::Clear {
            return Err(not_updatable());
        }
    }
    let current: Vec<f64> = src.values(cube, &coords.iter().map(|c| c.as_slice()).collect::<Vec<_>>())?;
    let n = range.len();
    let targets: Vec<Option<f64>> = match cmd.code {
        Code::Repeat => current.iter().map(|&c| Some(ctx.modified(cmd, c, cmd.a))).collect(),
        Code::Equal => current.iter().map(|&c| Some(ctx.modified(cmd, c, cmd.a / n as f64))).collect(),
        Code::Proportional => {
            let total: f64 = current.iter().sum();
            if total == 0.0 {
                return Err(Error::Invalid("A proportional spread needs cells whose total is not zero.".into()));
            }
            current.iter().map(|&c| Some(ctx.modified(cmd, c, c * cmd.a / total))).collect()
        }
        Code::Percent => current.iter().map(|&c| Some(ctx.modified(cmd, c, c * cmd.a / 100.0))).collect(),
        Code::Clear => vec![None; n],
        Code::StraightLine => (0..n)
            .map(|i| if n == 1 { cmd.a } else { cmd.a + (cmd.b - cmd.a) * i as f64 / (n - 1) as f64 })
            .zip(&current)
            .map(|(v, &c)| Some(ctx.modified(cmd, c, v)))
            .collect(),
        Code::Growth => (0..n)
            .map(|i| cmd.a * (1.0 + cmd.b / 100.0).powi(i as i32))
            .zip(&current)
            .map(|(v, &c)| Some(ctx.modified(cmd, c, v)))
            .collect(),
        _ => return Err(spread_failed()),
    };
    // The leaves beneath the totals of the range, listed together.
    let totals: Vec<&[ElementId]> =
        range.iter().zip(&coords).filter(|(g, _)| g.consolidated).map(|(_, c)| c.as_slice()).collect();
    if totals.len() > 1 {
        let lists = src.leaves_many(cube, &totals)?;
        ctx.listed.borrow_mut().extend(totals.iter().map(|t| t.to_vec()).zip(lists));
    }
    let mut writes = Vec::new();
    for ((g, c), t) in range.iter().zip(coords).zip(targets) {
        if g.consolidated {
            let spread = match t {
                Some(v) => Spread::Total(v, true),
                None => Spread::Clear,
            };
            writes.extend(ctx.consolidated(c, spread)?);
        } else {
            writes.extend(ctx.leaf(c.clone(), t.unwrap_or(0.0))?);
        }
    }
    Ok(Expansion::writes(writes))
}

fn hold_action(code: Code) -> Option<HoldAction> {
    match code {
        Code::Hold => Some(HoldAction::Hold),
        Code::HoldConsolidated => Some(HoldAction::HoldConsolidated),
        Code::Release => Some(HoldAction::Release),
        Code::ReleaseConsolidated => Some(HoldAction::ReleaseConsolidated),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
enum Spread {
    /// New consolidated total; `true`: spread equally when the leaves are empty.
    Total(f64, bool),
    /// The same value in every non-empty leaf, together the number (its
    /// share of it, whatever the leaves weigh; with +/~: that share added
    /// or subtracted).
    EqualFilled(f64, i8),
    /// The number in every non-empty leaf (with +/~: added or subtracted).
    Repeat(f64, i8),
    Clear,
}

impl Ctx<'_> {
    fn modified(&self, cmd: Command, current: f64, v: f64) -> f64 {
        match cmd.modifier {
            1 => current + v,
            -1 => current - v,
            _ => v,
        }
    }

    fn held_leaf(&self, k: &[ElementId], target: &[ElementId]) -> bool {
        let Some(h) = self.holds else { return false };
        h.leaves.contains(k) || h.consolidated.iter().any(|c| c.as_slice() != target && covers(&self.dims, c, k))
    }

    /// Parts stored leaves into those held and those that can be written;
    /// the ones a rule gives are neither.
    #[allow(clippy::type_complexity)]
    fn part(
        &self,
        ruled: bool,
        leaves: Vec<(Vec<ElementId>, f64)>,
        target: &[ElementId],
    ) -> Result<(Vec<(Vec<ElementId>, f64)>, Vec<(Vec<ElementId>, f64)>)> {
        let (mut held, mut free) = (Vec::new(), Vec::new());
        let given = match ruled {
            true => self.src.ruled_many(self.cube, &leaves.iter().map(|(k, _)| k.as_slice()).collect::<Vec<_>>())?,
            false => Vec::new(),
        };
        for (i, (k, v)) in leaves.into_iter().enumerate() {
            if given.get(i).copied().unwrap_or(false) {
                continue;
            }
            match self.held_leaf(&k, target) {
                true => held.push((k, v)),
                false => free.push((k, v)),
            }
        }
        Ok((held, free))
    }

    /// Writes a number to a leaf, keeping held consolidations above it.
    fn leaf(&self, coords: Vec<ElementId>, value: f64) -> Result<Vec<CellWrite>> {
        let mut out = Vec::new();
        if let Some(h) = self.holds {
            let above: Vec<&Vec<ElementId>> =
                h.consolidated.iter().filter(|c| covers(&self.dims, c, &coords)).collect();
            if !above.is_empty() {
                let old = self.src.value(self.cube, &coords)?;
                for hc in above {
                    let weights = self.weights(hc);
                    let w = weight_of(&weights, &coords);
                    let delta = (value - old) * w;
                    if delta == 0.0 {
                        continue;
                    }
                    let listed = self.held_leaves.borrow().get(hc).cloned();
                    let listed = match listed {
                        Some(l) => l,
                        None => {
                            let l = std::rc::Rc::new(self.src.leaves(self.cube, hc)?);
                            self.held_leaves.borrow_mut().insert(hc.clone(), l.clone());
                            l
                        }
                    };
                    let mut others: Vec<(Vec<ElementId>, f64)> =
                        listed.iter().filter(|(k, _)| *k != coords && !h.leaves.contains(k)).cloned().collect();
                    if crate::rules::gives_leaves(self.model, self.cube, &self.dims, hc) {
                        let cells: Vec<&[ElementId]> = others.iter().map(|(k, _)| k.as_slice()).collect();
                        let mut given = self.src.ruled_many(self.cube, &cells)?.into_iter();
                        others.retain(|_| !given.next().unwrap_or(false));
                    }
                    let others_w: f64 = others.iter().map(|(k, v)| v * weight_of(&weights, k)).sum();
                    if others_w == 0.0 {
                        return Err(consolidation_hold());
                    }
                    let factor = (others_w - delta) / others_w;
                    out.extend(
                        others.into_iter().map(|(k, v)| CellWrite { coords: k, value: CellValue::Number(v * factor) }),
                    );
                }
            }
        }
        out.push(CellWrite { coords, value: CellValue::Number(value) });
        Ok(out)
    }

    fn weights(&self, coords: &[ElementId]) -> Vec<FxHashMap<ElementId, f64>> {
        self.dims.iter().zip(coords).map(|(d, &c)| d.leaf_weights(c).iter().collect()).collect()
    }

    /// What the leaves a rule gives beneath a cell add to it: what is left
    /// of it without the `stored` ones, which none gives.
    fn of_rules(
        &self,
        coords: &[ElementId],
        weights: &[FxHashMap<ElementId, f64>],
        stored: &[&[(Vec<ElementId>, f64)]],
    ) -> Result<f64> {
        let mut left = crate::value::Sum::default();
        left.add(self.src.value(self.cube, coords)?);
        for (k, v) in stored.iter().copied().flatten() {
            left.add(-v * weight_of(weights, k));
        }
        Ok(left.value())
    }

    /// Spreads into the leaves of a consolidated cell. The leaves a rule
    /// gives are left as they are, and a new total is shared out among the
    /// others: what they lack of it.
    fn consolidated(&self, coords: &[ElementId], spread: Spread) -> Result<Vec<CellWrite>> {
        if self.holds.is_some_and(|h| h.consolidated.contains(coords)) {
            return Err(consolidation_hold());
        }
        // (A total a rule gives cannot be made another.)
        if matches!(spread, Spread::Total(..)) && self.src.ruled(self.cube, coords)? {
            return Err(Error::SpreadConsolidationRule);
        }
        let weights = self.weights(coords);
        let ruled = crate::rules::gives_leaves(self.model, self.cube, &self.dims, coords);
        let listed = self.listed.borrow_mut().remove(coords);
        let leaves = match listed {
            Some(l) => l,
            None => self.src.leaves(self.cube, coords)?,
        };
        let (held, free) = self.part(ruled, leaves, coords)?;
        let write = |list: &[(Vec<ElementId>, f64)], f: &dyn Fn(f64) -> f64| -> Vec<CellWrite> {
            list.iter().map(|(k, v)| CellWrite { coords: k.clone(), value: CellValue::Number(f(*v)) }).collect()
        };
        match spread {
            Spread::Clear => Ok(write(&free, &|_| 0.0)),
            Spread::Repeat(n, m) => Ok(write(&free, &|v| match m {
                1 => v + n,
                -1 => v - n,
                _ => n,
            })),
            Spread::EqualFilled(n, m) => {
                if self.holds.is_some_and(|h| h.consolidated.iter().any(|c| beneath(&self.dims, coords, c))) {
                    return Err(consolidation_hold());
                }
                if free.is_empty() {
                    return Err(not_updatable());
                }
                let share = n / free.len() as f64;
                Ok(write(&free, &|v| match m {
                    1 => v + share,
                    -1 => v - share,
                    _ => share,
                }))
            }
            Spread::Total(n, equal_when_empty) => {
                let held_w: f64 = held.iter().map(|(k, v)| v * weight_of(&weights, k)).sum();
                let free_w: f64 = free.iter().map(|(k, v)| v * weight_of(&weights, k)).sum();
                let given = if ruled { self.of_rules(coords, &weights, &[&held, &free])? } else { 0.0 };
                let remaining = n - held_w - given;
                if !free.is_empty() && free_w != 0.0 {
                    let factor = remaining / free_w;
                    return Ok(write(&free, &|v| v * factor));
                }
                if !equal_when_empty && held.is_empty() {
                    return Err(not_updatable());
                }
                // Every unheld leaf gets x with sum(weight * x) = remaining.
                let lists: Vec<Vec<(ElementId, f64)>> =
                    self.dims.iter().zip(coords).map(|(d, &c)| d.leaf_weights(c).to_vec()).collect();
                let count = lists.iter().fold(1u128, |a, w| a.saturating_mul(w.len() as u128));
                if count == 0 || count > MAX_EQUAL_LEAVES {
                    return Err(spread_failed());
                }
                let mut targets: Vec<(Vec<ElementId>, f64)> =
                    product(&lists).into_iter().filter(|(k, _)| !self.held_leaf(k, coords)).collect();
                if ruled {
                    let cells: Vec<&[ElementId]> = targets.iter().map(|(k, _)| k.as_slice()).collect();
                    let mut given = self.src.ruled_many(self.cube, &cells)?.into_iter();
                    targets.retain(|_| !given.next().unwrap_or(false));
                }
                let weight_sum: f64 = targets.iter().map(|(_, w)| w).sum();
                if targets.is_empty() {
                    return Err(not_updatable());
                }
                if weight_sum == 0.0 {
                    return Err(spread_failed());
                }
                let x = remaining / weight_sum;
                Ok(targets.into_iter().map(|(k, _)| CellWrite { coords: k, value: CellValue::Number(x) }).collect())
            }
        }
    }
}

impl Ctx<'_> {
    /// `RP` with a reference: spreads in proportion to the reference's leaves.
    fn relative(&self, coords: &[ElementId], r: &Reference, cmd: Command) -> Result<Vec<CellWrite>> {
        if self.holds.is_some_and(|h| h.consolidated.contains(coords)) {
            return Err(consolidation_hold());
        }
        let ref_dims = r.cube.dimensions();
        if ref_dims.len() != self.dims.len()
            || ref_dims.iter().zip(self.dims.iter()).any(|(a, b)| !a.eq_ignore_ascii_case(b.name()))
            || r.coords.len() != coords.len()
        {
            return Err(spread_failed());
        }
        for ((d, &t), &x) in self.dims.iter().zip(coords).zip(&r.coords) {
            let target_leaf = d.element_type(t).is_leaf();
            if !target_leaf && x != t {
                return Err(spread_failed());
            }
            if target_leaf && !d.element_type(x).is_leaf() {
                return Err(Error::SpreadConsolidationRule);
            }
        }
        if self.src.ruled(self.cube, coords)? {
            return Err(Error::SpreadConsolidationRule);
        }
        let weights = self.weights(coords);
        let ruled = crate::rules::gives_leaves(self.model, self.cube, &self.dims, coords);
        // Reference leaf -> target leaf: the target's own elements where it is a leaf.
        let map = |k: &[ElementId]| -> Vec<ElementId> {
            k.iter()
                .zip(coords)
                .zip(self.dims.iter())
                .map(|((&e, &t), d)| if d.element_type(t).is_leaf() { t } else { e })
                .collect()
        };
        let (_, refs) = self.part(
            ruled,
            self.src.leaves(r.cube, &r.coords)?.into_iter().map(|(k, v)| (map(&k), v)).collect(),
            coords,
        )?;
        let total: f64 = refs.iter().map(|(k, v)| v * weight_of(&weights, k)).sum();
        if total == 0.0 {
            return Err(spread_failed());
        }
        let (held, free) = self.part(ruled, self.src.leaves(self.cube, coords)?, coords)?;
        let mut amount = cmd.a;
        if cmd.modifier == 0 {
            amount -= held.iter().map(|(k, v)| v * weight_of(&weights, k)).sum::<f64>();
            if ruled {
                amount -= self.of_rules(coords, &weights, &[&held, &free])?;
            }
        }
        let current: FxHashMap<Vec<ElementId>, f64> = free.into_iter().collect();
        let mut out = Vec::new();
        let share: FxHashMap<&Vec<ElementId>, f64> = refs.iter().map(|(k, v)| (k, amount * v / total)).collect();
        for (k, s) in &share {
            let cur = current.get(*k).copied().unwrap_or(0.0);
            out.push(CellWrite { coords: (*k).clone(), value: CellValue::Number(self.modified(cmd, cur, *s)) });
        }
        if cmd.modifier == 0 {
            // Leaves without a reference value end up empty.
            for (k, _) in current.iter().filter(|(k, _)| !share.contains_key(k)) {
                out.push(CellWrite { coords: k.clone(), value: CellValue::Number(0.0) });
            }
        }
        Ok(out)
    }
}

fn weight_of(weights: &[FxHashMap<ElementId, f64>], k: &[ElementId]) -> f64 {
    k.iter().zip(weights).map(|(e, w)| w.get(e).copied().unwrap_or(0.0)).product()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(s: &str) -> Command {
        parse(s).unwrap().unwrap()
    }

    #[test]
    fn parsing() {
        assert!(parse("100").is_none());
        assert_eq!(cmd("P140").code, Code::Proportional);
        assert_eq!(cmd("p 200").a, 200.0);
        assert_eq!(cmd("P%-50").a, -50.0);
        assert_eq!(cmd("c").code, Code::Clear);
        assert_eq!(cmd("LS4").code, Code::EqualLeaves);
        assert_eq!(cmd("RP+10").modifier, 1);
        assert!(parse("RA10").unwrap().is_err());
        assert!(parse("S+").unwrap().is_err());
        assert!(parse("100P").unwrap().is_err());
        assert!(parse("LE40").unwrap().is_err());
        let c = cmd("R+>|10");
        assert_eq!((c.code, c.modifier, c.dirs.right, c.dirs.down, c.a), (Code::Repeat, 1, true, true, 10.0));
        let c = cmd("SL<10:40");
        assert_eq!((c.code, c.dirs.left, c.a, c.b), (Code::StraightLine, true, 10.0, 40.0));
        assert_eq!(cmd("GR^10:5").b, 5.0);
        assert_eq!(cmd("R~1").modifier, -1);
        assert_eq!(cmd("RH").code, Code::Release);
        assert_eq!(cmd("RC").code, Code::ReleaseConsolidated);
        assert_eq!(cmd("HC").code, Code::HoldConsolidated);
        assert_eq!(cmd("H>").code, Code::Hold);
        assert!(parse("SL>10").unwrap().is_err());
        assert!(parse("R>").unwrap().is_err());
        assert!(parse("HN").unwrap().is_err());
    }
}
