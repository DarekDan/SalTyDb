//! The cells of a query's result, by column.
//!
//! A result of a million cells is a million of everything a cell has. A
//! cell as a structure ([`CellResult`]) takes 80 bytes and a share in its
//! coordinates; kept by column, a numeric cell of a cube of three
//! dimensions takes 21: its number, a byte of flags and its coordinates.
//! What few cells have (a string, a picklist, a format other than the
//! result's first) is kept beside, and costs the others nothing. A cell is
//! put together again when one is asked for ([`Cells::get`]); a response
//! reads the columns as they are ([`Cells::view`]).

use std::collections::HashMap;
use std::sync::Arc;

use super::eval::{CellResult, Coords};
use super::format::format_number;
use crate::{CellValue, ElementId};

pub(crate) const NULL: u8 = 1;
pub(crate) const CONSOLIDATED: u8 = 2;
pub(crate) const CALCULATED: u8 = 4;
pub(crate) const RULE_DERIVED: u8 = 8;
pub(crate) const HIDDEN: u8 = 16;
pub(crate) const RESTRICTED: u8 = 32;
pub(crate) const ANNOTATED: u8 = 64;
pub(crate) const STRING: u8 = 128;

/// Where the cells' coordinates are in the column of them.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
enum Places {
    /// No cell yet.
    #[default]
    Unset,
    /// Every cell has this many ids, one cell's after another's (a grid of
    /// elements: nothing is kept per cell).
    Uniform(usize),
    /// Per cell, where its ids begin (`u32::MAX`: it has none, a calculated
    /// member's cell) and how many there are.
    Indexed { at: Vec<u32>, len: Vec<u8> },
}

/// The cells of a result (see the module).
///
/// Written (to another node) column by column as they are, and read back
/// into columns: no cell is put together on either side. Columns read
/// that do not fit together are refused (see `Columns`).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "Columns")]
pub struct Cells {
    /// A number; of a string cell, which string it is (see `string`).
    values: Vec<f64>,
    flags: Vec<u8>,
    coords: Vec<ElementId>,
    places: Places,
    /// Which of `formats` a cell has; empty while every cell has the first.
    format: Vec<u16>,
    formats: Vec<Arc<str>>,
    /// The strings, one after another, and where each ends (string 0, the
    /// empty one, is in neither).
    text: String,
    ends: Vec<usize>,
    picklists: HashMap<u32, Vec<String>>,
}

/// The columns of [`Cells`] as they are read, before they are known to
/// fit together.
#[derive(serde::Deserialize)]
struct Columns {
    values: Vec<f64>,
    flags: Vec<u8>,
    coords: Vec<ElementId>,
    places: Places,
    format: Vec<u16>,
    formats: Vec<Arc<str>>,
    text: String,
    ends: Vec<usize>,
    picklists: HashMap<u32, Vec<String>>,
}

impl TryFrom<Columns> for Cells {
    type Error = String;

    /// The columns, if every cell can be read from them as `Cells` reads
    /// one (lengths, the places of coordinates, formats and strings).
    fn try_from(c: Columns) -> std::result::Result<Cells, String> {
        let n = c.values.len();
        let places = match &c.places {
            Places::Unset => n == 0,
            Places::Uniform(w) => w.checked_mul(n) == Some(c.coords.len()),
            Places::Indexed { at, len } => {
                at.len() == n
                    && len.len() == n
                    && at.iter().zip(len).all(|(a, l)| *a == u32::MAX || *a as usize + *l as usize <= c.coords.len())
            }
        };
        let strings = c.ends.windows(2).all(|w| w[0] <= w[1])
            && c.ends.iter().all(|e| *e <= c.text.len() && c.text.is_char_boundary(*e));
        let fits = c.flags.len() == n
            && places
            && (n == 0 || !c.formats.is_empty())
            && (c.format.is_empty() || c.format.len() == n)
            && c.format.iter().all(|f| (*f as usize) < c.formats.len())
            && strings
            && c.picklists.keys().all(|k| (*k as usize) < n);
        if !fits {
            return Err("cells whose columns do not fit together".into());
        }
        Ok(Cells {
            values: c.values,
            flags: c.flags,
            coords: c.coords,
            places: c.places,
            format: c.format,
            formats: c.formats,
            text: c.text,
            ends: c.ends,
            picklists: c.picklists,
        })
    }
}

/// A cell's value, borrowed from the columns.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ValueView<'a> {
    Number(f64),
    String(&'a str),
}

/// A cell as a response shows it (see [`Cells::view`]).
pub struct CellView<'a> {
    pub value: ValueView<'a>,
    pub is_null: bool,
    pub consolidated: bool,
    pub calculated: bool,
    pub rule_derived: bool,
    pub picklist: Option<&'a Vec<String>>,
    pub format_string: &'a str,
    pub hidden: bool,
    pub restricted: bool,
    pub annotated: bool,
}

impl CellView<'_> {
    /// The value as text in the cell's format (as `CellResult::formatted`).
    pub fn formatted(&self) -> String {
        match &self.value {
            _ if self.hidden => String::new(),
            ValueView::String(s) => (*s).to_string(),
            ValueView::Number(n) => format_number(if self.is_null { 0.0 } else { *n }, self.format_string),
        }
    }
}

impl Cells {
    pub fn new() -> Cells {
        Cells::default()
    }

    /// For `n` cells.
    pub fn with_capacity(n: usize) -> Cells {
        Cells { values: Vec::with_capacity(n), flags: Vec::with_capacity(n), ..Cells::default() }
    }

    /// A grid of elements, its columns filled by the caller: `width` ids a
    /// cell in `coords`, one format for all, and the strings and picklists
    /// of the cells that have one (a string cell's flag says it is one; an
    /// empty string is not listed).
    pub(crate) fn uniform(
        width: usize,
        mut values: Vec<f64>,
        flags: Vec<u8>,
        coords: Vec<ElementId>,
        format: Arc<str>,
        strings: impl IntoIterator<Item = (usize, String)>,
        picklists: impl IntoIterator<Item = (usize, Vec<String>)>,
    ) -> Cells {
        debug_assert!(values.len() == flags.len() && coords.len() == values.len() * width);
        let mut out = Cells { formats: vec![format], places: Places::Uniform(width), ..Cells::default() };
        for (i, s) in strings {
            values[i] = f64::from_bits(out.keep_string(&s));
        }
        out.picklists = picklists.into_iter().map(|(i, p)| (i as u32, p)).collect();
        out.values = values;
        out.flags = flags;
        out.coords = coords;
        out
    }

    /// Constructs `Cells` from pre-filled indexed columns (for parallel
    /// `calc_grid` assembly across element and calculated cells).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_indexed(
        mut values: Vec<f64>,
        flags: Vec<u8>,
        coords: Vec<ElementId>,
        at: Vec<u32>,
        len: Vec<u8>,
        format: Vec<u16>,
        formats: Vec<Arc<str>>,
        strings: impl IntoIterator<Item = (usize, String)>,
        picklists: impl IntoIterator<Item = (usize, Vec<String>)>,
    ) -> Cells {
        let mut out = Cells {
            formats,
            format,
            places: Places::Indexed { at, len },
            coords,
            ..Cells::default()
        };
        for (i, s) in strings {
            values[i] = f64::from_bits(out.keep_string(&s));
        }
        out.picklists = picklists.into_iter().map(|(i, p)| (i as u32, p)).collect();
        out.values = values;
        out.flags = flags;
        out
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Gives back what the columns hold beyond their cells.
    pub fn shrink(&mut self) {
        self.values.shrink_to_fit();
        self.flags.shrink_to_fit();
        self.coords.shrink_to_fit();
        self.format.shrink_to_fit();
        self.text.shrink_to_fit();
        self.ends.shrink_to_fit();
        if let Places::Indexed { at, len } = &mut self.places {
            at.shrink_to_fit();
            len.shrink_to_fit();
        }
    }

    /// Which string a text is, kept if it is not the empty one.
    fn keep_string(&mut self, s: &str) -> u64 {
        if s.is_empty() {
            return 0;
        }
        self.text.push_str(s);
        self.ends.push(self.text.len());
        self.ends.len() as u64
    }

    fn string(&self, k: u64) -> &str {
        let k = k as usize;
        if k == 0 || k > self.ends.len() {
            return "";
        }
        let from = if k == 1 { 0 } else { self.ends[k - 2] };
        &self.text[from..self.ends[k - 1]]
    }

    /// Which of the formats one is, added if it is new.
    pub(crate) fn format_id(&mut self, f: &Arc<str>) -> u16 {
        // (Nearly always the format of the cell before, the same string.)
        let last = self.format.last().map_or(0, |l| *l as usize);
        if self.formats.get(last).is_some_and(|l| Arc::ptr_eq(l, f)) {
            return last as u16;
        }
        if let Some(at) = self.formats.iter().position(|k| Arc::ptr_eq(k, f) || **k == **f) {
            return at as u16;
        }
        // (More formats than the column can number share the last.)
        if self.formats.len() < u16::MAX as usize {
            self.formats.push(f.clone());
        }
        (self.formats.len() - 1) as u16
    }

    /// Gives cell `i` a format (see `format_id`).
    pub(crate) fn set_format_id(&mut self, i: usize, id: u16) {
        if self.format.is_empty() {
            if id == 0 {
                return;
            }
            self.format = vec![0; self.values.len()];
        }
        self.format[i] = id;
    }

    fn push_parts(
        &mut self,
        value: ValueView<'_>,
        mut flags: u8,
        coords: Option<&[ElementId]>,
        format: &Arc<str>,
        picklist: Option<Vec<String>>,
    ) {
        let i = self.values.len();
        match value {
            ValueView::Number(x) => {
                flags &= !STRING;
                self.values.push(x);
            }
            ValueView::String(s) => {
                flags |= STRING;
                let k = self.keep_string(s);
                self.values.push(f64::from_bits(k));
            }
        }
        self.flags.push(flags);
        // (Coordinates longer than the column can say, or past what it can
        // address, are not kept: such a cell cannot be written to.)
        let coords = coords.filter(|k| k.len() <= u8::MAX as usize);
        let uniform = match (&self.places, coords) {
            (Places::Unset, Some(k)) if i == 0 => Some(k.len()),
            (Places::Uniform(w), Some(k)) if *w == k.len() => Some(*w),
            _ => None,
        };
        match uniform {
            Some(w) => {
                self.places = Places::Uniform(w);
                self.coords.extend_from_slice(coords.unwrap_or_default());
            }
            None => {
                if !matches!(self.places, Places::Indexed { .. }) {
                    let w = match self.places {
                        Places::Uniform(w) => w,
                        _ => 0,
                    };
                    self.places = Places::Indexed {
                        at: (0..i).map(|c| u32::try_from(c * w).unwrap_or(u32::MAX)).collect(),
                        len: vec![w as u8; i],
                    };
                }
                let Places::Indexed { at, len } = &mut self.places else { unreachable!() };
                match coords.filter(|k| self.coords.len() + k.len() < u32::MAX as usize) {
                    Some(k) => {
                        at.push(self.coords.len() as u32);
                        len.push(k.len() as u8);
                        self.coords.extend_from_slice(k);
                    }
                    None => {
                        at.push(u32::MAX);
                        len.push(0);
                    }
                }
            }
        }
        let id = self.format_id(format);
        if !self.format.is_empty() {
            self.format.push(id);
        } else if id != 0 {
            self.format = vec![0; i];
            self.format.push(id);
        }
        if let Some(p) = picklist {
            self.picklists.insert(i as u32, p);
        }
    }

    /// Adds a cell.
    pub fn push(&mut self, c: CellResult) {
        let mut flags = 0;
        for (on, bit) in [
            (c.is_null, NULL),
            (c.consolidated, CONSOLIDATED),
            (c.calculated, CALCULATED),
            (c.rule_derived, RULE_DERIVED),
            (c.hidden, HIDDEN),
            (c.restricted, RESTRICTED),
            (c.annotated, ANNOTATED),
        ] {
            if on {
                flags |= bit;
            }
        }
        let value = match &c.value {
            CellValue::Number(x) => ValueView::Number(*x),
            CellValue::String(s) => ValueView::String(s),
        };
        self.push_parts(value, flags, c.coords.as_deref(), &c.format_string, c.picklist.map(|p| *p));
    }

    /// Adds cell `i` of other cells (column to column: no cell is put
    /// together in between).
    pub fn push_from(&mut self, other: &Cells, i: usize) {
        let flags = other.flags[i];
        let value = if flags & STRING != 0 {
            ValueView::String(other.string(other.values[i].to_bits()))
        } else {
            ValueView::Number(other.values[i])
        };
        let format = other.formats[other.format.get(i).map_or(0, |f| *f as usize)].clone();
        self.push_parts(value, flags, other.coords(i), &format, other.picklists.get(&(i as u32)).cloned());
    }

    /// The element coordinates of cell `i` (`None`: a calculated member is
    /// part of it).
    #[inline]
    pub fn coords(&self, i: usize) -> Option<&[ElementId]> {
        match &self.places {
            Places::Unset => None,
            Places::Uniform(w) => self.coords.get(i * w..i * w + w),
            Places::Indexed { at, len } => {
                let from = *at.get(i)?;
                (from != u32::MAX).then(|| &self.coords[from as usize..from as usize + len[i] as usize])
            }
        }
    }

    /// The value of cell `i`.
    pub fn value(&self, i: usize) -> Option<CellValue> {
        let flags = *self.flags.get(i)?;
        Some(if flags & STRING != 0 {
            CellValue::String(self.string(self.values[i].to_bits()).to_string())
        } else {
            CellValue::Number(self.values[i])
        })
    }

    /// Cell `i`, put together.
    pub fn get(&self, i: usize) -> Option<CellResult> {
        let flags = *self.flags.get(i)?;
        Some(CellResult {
            value: self.value(i)?,
            is_null: flags & NULL != 0,
            coords: self.coords(i).map(|k| Coords::from(k.to_vec())),
            consolidated: flags & CONSOLIDATED != 0,
            calculated: flags & CALCULATED != 0,
            rule_derived: flags & RULE_DERIVED != 0,
            picklist: self.picklists.get(&(i as u32)).cloned().map(Box::new),
            format_string: self.formats[self.format.get(i).map_or(0, |f| *f as usize)].clone(),
            hidden: flags & HIDDEN != 0,
            restricted: flags & RESTRICTED != 0,
            annotated: flags & ANNOTATED != 0,
        })
    }

    /// Cell `i`, which there is.
    pub fn at(&self, i: usize) -> CellResult {
        self.get(i).expect("a cell of the result")
    }

    /// The cells, each put together.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = CellResult> + '_ {
        (0..self.len()).map(|i| self.at(i))
    }

    pub const FLAG_NULL: u8 = NULL;
    pub const FLAG_CONSOLIDATED: u8 = CONSOLIDATED;
    pub const FLAG_CALCULATED: u8 = CALCULATED;
    pub const FLAG_RULE_DERIVED: u8 = RULE_DERIVED;
    pub const FLAG_HIDDEN: u8 = HIDDEN;
    pub const FLAG_RESTRICTED: u8 = RESTRICTED;
    pub const FLAG_ANNOTATED: u8 = ANNOTATED;
    pub const FLAG_STRING: u8 = STRING;

    /// Direct read-only view of the underlying columns for tight serialization loops.
    #[inline]
    pub fn raw_columns(&self) -> (&[f64], &[u8], &[u16], &[Arc<str>]) {
        (&self.values, &self.flags, &self.format, &self.formats)
    }

    /// Resolves a string index stored in `values[i].to_bits()` when `FLAG_STRING` is set.
    #[inline]
    pub fn string_at(&self, bits: u64) -> &str {
        self.string(bits)
    }

    /// Format index of cell `i`.
    #[inline]
    pub fn format_index(&self, i: usize) -> usize {
        if self.format.is_empty() {
            0
        } else {
            self.format[i] as usize
        }
    }

    /// Cell `i` for writing it out: what a response shows of a cell, read
    /// from the columns without taking a share in anything (a response of
    /// a million cells asks a million times).
    #[inline]
    pub fn view(&self, i: usize) -> Option<CellView<'_>> {
        let flags = *self.flags.get(i)?;
        Some(CellView {
            value: if flags & STRING != 0 {
                ValueView::String(self.string(self.values[i].to_bits()))
            } else {
                ValueView::Number(self.values[i])
            },
            is_null: flags & NULL != 0,
            consolidated: flags & CONSOLIDATED != 0,
            calculated: flags & CALCULATED != 0,
            rule_derived: flags & RULE_DERIVED != 0,
            picklist: if self.picklists.is_empty() { None } else { self.picklists.get(&(i as u32)) },
            format_string: &self.formats[if self.format.is_empty() { 0 } else { self.format[i] as usize }],
            hidden: flags & HIDDEN != 0,
            restricted: flags & RESTRICTED != 0,
            annotated: flags & ANNOTATED != 0,
        })
    }

    /// Whether a calculated member is part of cell `i`.
    pub fn is_calculated(&self, i: usize) -> bool {
        self.flags[i] & CALCULATED != 0
    }

    /// Marks cell `i` as one the user may not write to.
    pub fn restrict(&mut self, i: usize) {
        self.flags[i] |= RESTRICTED;
    }

    /// Hides cell `i` from the user: it reads as empty.
    pub fn hide(&mut self, i: usize) {
        self.values[i] = 0.0;
        self.flags[i] = (self.flags[i] & !(STRING | ANNOTATED)) | NULL | HIDDEN;
    }

    /// Says whether cell `i` has an annotation.
    pub fn set_annotated(&mut self, i: usize, annotated: bool) {
        if annotated {
            self.flags[i] |= ANNOTATED;
        } else {
            self.flags[i] &= !ANNOTATED;
        }
    }

    /// Gives cell `i` a format.
    pub fn set_format(&mut self, i: usize, format: &Arc<str>) {
        let id = self.format_id(format);
        self.set_format_id(i, id);
    }

    /// Sets, for every cell with coordinates that no calculated member is
    /// part of, whether a rule gives it and its picklist, as `flags` says.
    pub fn fill_flags(&mut self, mut flags: impl FnMut(&[ElementId]) -> (bool, Option<Vec<String>>)) {
        for i in 0..self.len() {
            if self.flags[i] & CALCULATED != 0 {
                continue;
            }
            let Some(coords) = self.coords(i) else { continue };
            let (rule_derived, picklist) = flags(coords);
            if rule_derived {
                self.flags[i] |= RULE_DERIVED;
            } else {
                self.flags[i] &= !RULE_DERIVED;
            }
            match picklist {
                Some(p) => {
                    self.picklists.insert(i as u32, p);
                }
                None if self.picklists.is_empty() => {}
                None => {
                    self.picklists.remove(&(i as u32));
                }
            }
        }
    }

    /// About how much memory the cells take.
    pub fn bytes(&self) -> usize {
        self.values.capacity() * 8
            + self.flags.capacity()
            + self.coords.capacity() * std::mem::size_of::<ElementId>()
            + self.format.capacity() * 2
            + match &self.places {
                Places::Indexed { at, len } => at.capacity() * 4 + len.capacity(),
                _ => 0,
            }
            + self.text.capacity()
            + self.ends.capacity() * std::mem::size_of::<usize>()
            + self.formats.iter().map(|f| f.len() + 16).sum::<usize>()
            + self
                .picklists
                .values()
                .map(|p| 48 + p.iter().map(|s| s.len() + std::mem::size_of::<String>()).sum::<usize>())
                .sum::<usize>()
    }
}

impl FromIterator<CellResult> for Cells {
    fn from_iter<T: IntoIterator<Item = CellResult>>(iter: T) -> Cells {
        let iter = iter.into_iter();
        let mut out = Cells::with_capacity(iter.size_hint().0);
        for c in iter {
            out.push(c);
        }
        out.shrink();
        out
    }
}

impl<'a> IntoIterator for &'a Cells {
    type Item = CellResult;
    type IntoIter = Box<dyn ExactSizeIterator<Item = CellResult> + 'a>;
    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(i: usize) -> CellResult {
        CellResult {
            value: match i % 5 {
                0 => CellValue::String(format!("text {i}")),
                1 => CellValue::String(String::new()),
                _ => CellValue::Number(i as f64 * 1.5),
            },
            is_null: i.is_multiple_of(7),
            coords: (i % 11 != 3).then(|| Coords::from(vec![i as ElementId, 2, (i % 3) as ElementId])),
            consolidated: i.is_multiple_of(2),
            calculated: i % 11 == 3,
            rule_derived: i.is_multiple_of(3),
            picklist: i.is_multiple_of(13).then(|| Box::new(vec!["a".to_string(), format!("b{i}")])),
            format_string: Arc::from(if i.is_multiple_of(9) { "#,##0" } else { "0.00" }),
            hidden: i.is_multiple_of(17),
            restricted: i.is_multiple_of(19),
            annotated: i.is_multiple_of(23),
        }
    }

    fn all(c: &CellResult) -> impl PartialEq + std::fmt::Debug {
        (
            c.value.clone(),
            c.is_null,
            c.coords.as_ref().map(|k| k.to_vec()),
            c.consolidated,
            c.calculated,
            c.rule_derived,
            c.picklist.clone(),
            c.format_string.to_string(),
            c.hidden,
            c.restricted,
            c.annotated,
        )
    }

    /// Cells kept by column are the cells that were put in: every part of
    /// each, whichever way the columns were filled.
    #[test]
    fn cells_come_back_as_they_went_in() {
        for n in [0, 1, 2, 3, 4, 500] {
            for from in [0, 1, 3, 4] {
                let made: Vec<CellResult> = (from..from + n).map(cell).collect();
                let cells: Cells = made.iter().cloned().collect();
                assert_eq!(cells.len(), n);
                for (i, c) in made.iter().enumerate() {
                    assert_eq!(
                        format!("{:?}", all(&cells.at(i))),
                        format!("{:?}", all(c)),
                        "cell {i} of {n} from {from}"
                    );
                    let v = cells.view(i).unwrap();
                    assert_eq!(v.formatted(), c.formatted());
                    assert_eq!(cells.coords(i).map(<[_]>::to_vec), c.coords.as_ref().map(|k| k.to_vec()));
                    assert_eq!(cells.is_calculated(i), c.calculated);
                }
                // Column to column.
                let mut copy = Cells::new();
                for i in (0..n).rev() {
                    copy.push_from(&cells, i);
                }
                for i in 0..n {
                    assert_eq!(format!("{:?}", all(&copy.at(n - 1 - i))), format!("{:?}", all(&made[i])));
                }
                assert!(cells.get(n).is_none() && cells.view(n).is_none() && cells.coords(n).is_none());
            }
        }
    }

    /// Cells written out and read back are the cells written, column by
    /// column; columns that do not fit together are refused.
    #[test]
    fn cells_written_out_read_back_as_they_were() {
        for n in [0, 1, 4, 500] {
            for from in [0, 3] {
                let made: Vec<CellResult> = (from..from + n).map(cell).collect();
                let cells: Cells = made.iter().cloned().collect();
                let mut bytes = Vec::new();
                ciborium::into_writer(&cells, &mut bytes).unwrap();
                let back: Cells = ciborium::from_reader(&bytes[..]).unwrap();
                assert_eq!(back.len(), n);
                for (i, c) in made.iter().enumerate() {
                    assert_eq!(format!("{:?}", all(&back.at(i))), format!("{:?}", all(c)), "cell {i} of {n}");
                }
            }
        }
        // A grid: its coordinates, a run of ids.
        let grid: Cells =
            (0..100).map(|i| CellResult { coords: Some(Coords::from(vec![i as ElementId, 1])), ..cell(2) }).collect();
        let mut bytes = Vec::new();
        ciborium::into_writer(&grid, &mut bytes).unwrap();
        let back: Cells = ciborium::from_reader(&bytes[..]).unwrap();
        assert!(matches!(back.places, Places::Uniform(2)));
        assert_eq!(back.coords(99), Some(&[99, 1][..]));
        // Columns that do not fit together.
        let broken: [fn(&mut Cells); 9] = [
            |c| {
                c.flags.pop();
            },
            |c| c.places = Places::Uniform(3),
            |c| c.places = Places::Unset,
            |c| c.formats.clear(),
            |c| c.format = vec![7; c.values.len()],
            |c| c.format = vec![0; 3],
            |c| c.ends.push(c.text.len() + 1),
            |c| {
                c.picklists.insert(c.values.len() as u32, Vec::new());
            },
            |c| {
                if let Places::Indexed { at, .. } = &mut c.places {
                    at[0] = c.coords.len() as u32;
                }
            },
        ];
        for (k, f) in broken.iter().enumerate() {
            let mut cells: Cells = (0..40).map(cell).collect();
            assert!(matches!(cells.places, Places::Indexed { .. }));
            f(&mut cells);
            let mut bytes = Vec::new();
            ciborium::into_writer(&cells, &mut bytes).unwrap();
            assert!(ciborium::from_reader::<Cells, _>(&bytes[..]).is_err(), "broken columns {k} were read");
        }
    }

    /// A grid of elements holds nothing per cell but a number, a byte and
    /// its coordinates.
    #[test]
    fn a_grid_of_numbers_is_its_numbers_and_coordinates() {
        let cells: Cells = (0..1000)
            .map(|i| CellResult {
                value: CellValue::Number(i as f64),
                is_null: false,
                coords: Some(Coords::from(vec![i as ElementId, 1, 2])),
                consolidated: false,
                calculated: false,
                rule_derived: false,
                picklist: None,
                format_string: Arc::from("0.00"),
                hidden: false,
                restricted: false,
                annotated: false,
            })
            .collect();
        assert!(cells.bytes() <= 1000 * (8 + 1 + 12) + 64, "{} bytes", cells.bytes());
    }

    #[test]
    fn cells_are_marked_where_they_are() {
        let mut cells: Cells = (0..50).map(|i| cell(i * 5 + 2)).collect();
        cells.hide(4);
        cells.restrict(5);
        cells.set_annotated(6, true);
        cells.set_format(7, &Arc::from("0%"));
        let c = cells.at(4);
        assert!(c.hidden && c.is_null && c.value == CellValue::Number(0.0) && c.formatted().is_empty());
        assert!(cells.at(5).restricted && cells.at(6).annotated);
        assert_eq!(&*cells.at(7).format_string, "0%");
        assert_eq!(&*cells.at(8).format_string, &*cell(42).format_string);
        cells.fill_flags(|k| (k[0] % 2 == 0, (k[0] == 12).then(|| vec!["x".to_string()])));
        for i in 0..50 {
            let c = cells.at(i);
            let Some(k) = &c.coords else { continue };
            assert_eq!(c.rule_derived, k[0] % 2 == 0);
            assert_eq!(c.picklist.is_some(), k[0] == 12);
        }
    }
}
