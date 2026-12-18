//! The cells of a query: grids read in blocks, calculated members worked
//! out over them, and the result's cells and axes.

use super::*;

/// Edge weights by parent (and hierarchy) and child.
type AxisWeights = rustc_hash::FxHashMap<(u16, ElementId), rustc_hash::FxHashMap<ElementId, f64>>;

/// The coordinates of a grid's cells in their order (the first axis
/// fastest). They are made a stretch of the first axis at a time, copied and
/// then set a position at a time: made cell by cell they were a tenth of a
/// million-cell grid, and more or less with how the compiler laid out the
/// function they were made in.
/// What the tuples of an axis set: per tuple, the positions of the cube
/// and the element at each, one tuple after another in two arrays. (A
/// vector a tuple before, of sixteen bytes a member: as much again as the
/// axis's set itself, held beside it while the grid was read; memory audit
/// 28.)
#[derive(Default)]
struct AxisSets {
    /// (position, element) of every member of every tuple.
    pairs: Vec<(u32, ElementId)>,
    /// Where each tuple's end in `pairs`.
    ends: Vec<u32>,
}

impl AxisSets {
    fn with_capacity(tuples: usize, members: usize) -> Self {
        AxisSets { pairs: Vec::with_capacity(tuples.saturating_mul(members)), ends: Vec::with_capacity(tuples) }
    }

    fn len(&self) -> usize {
        self.ends.len()
    }

    /// Ends the tuple whose members were added last (`None`: more members
    /// than are counted).
    fn end_tuple(&mut self) -> Option<()> {
        self.ends.push(u32::try_from(self.pairs.len()).ok()?);
        Some(())
    }

    #[inline]
    fn tuple(&self, i: usize) -> &[(u32, ElementId)] {
        let from = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        &self.pairs[from..self.ends[i] as usize]
    }
}

struct Coordinates<'s> {
    /// The context's elements.
    base: &'s [ElementId],
    /// Per axis and tuple: the positions it sets, and to what.
    sets: &'s [AxisSets],
    /// Those of the first axis's tuples at the context, if they are many
    /// times in the grid.
    first: Vec<ElementId>,
    /// The tuples the next cell is of (at least one place: a grid of no
    /// axes is one cell).
    at: Vec<usize>,
}

impl<'s> Coordinates<'s> {
    /// Combinations of the other axes from which on the first axis's
    /// coordinates are copied, not made each time.
    const COPIED_FROM: usize = 8;

    fn new(base: &'s [ElementId], sets: &'s [AxisSets]) -> Self {
        let mut this = Coordinates { base, sets, first: Vec::new(), at: vec![0; sets.len().max(1)] };
        let others = sets.iter().skip(1).fold(1usize, |acc, a| acc.saturating_mul(a.len()));
        if let Some(tuples) = sets.first().filter(|_| others >= Self::COPIED_FROM) {
            let mut first = Vec::new();
            this.add_tuples(tuples, 0..tuples.len(), &mut first);
            this.first = first;
        }
        this
    }

    fn add_tuples(&self, tuples: &AxisSets, which: std::ops::Range<usize>, flat: &mut Vec<ElementId>) {
        flat.reserve(which.len() * self.base.len());
        for i in which {
            let at = flat.len();
            flat.extend_from_slice(self.base);
            for &(p, e) in tuples.tuple(i) {
                flat[at + p as usize] = e;
            }
        }
    }

    /// Adds the coordinates of the next `count` cells (there are as many).
    #[inline(never)]
    fn add(&mut self, mut count: usize, flat: &mut Vec<ElementId>) {
        let n = self.base.len();
        let width = self.sets.first().map_or(1, AxisSets::len);
        while count > 0 {
            let run = (width - self.at[0]).min(count);
            let here = self.at[0]..self.at[0] + run;
            let from = flat.len();
            match self.sets.first() {
                Some(tuples) if self.first.is_empty() => self.add_tuples(tuples, here, flat),
                Some(_) => flat.extend_from_slice(&self.first[here.start * n..here.end * n]),
                None => flat.extend_from_slice(self.base),
            }
            let added = &mut flat[from..];
            for (axis, at) in self.sets.iter().zip(&self.at).skip(1) {
                for &(p, e) in axis.tuple(*at) {
                    added[p as usize..].iter_mut().step_by(n).for_each(|id| *id = e);
                }
            }
            count -= run;
            self.at[0] += run;
            for (k, axis) in self.sets.iter().enumerate() {
                if self.at[k] < axis.len() {
                    break;
                }
                self.at[k] = 0;
                if let Some(next) = self.at.get_mut(k + 1) {
                    *next += 1;
                }
            }
        }
    }
}

impl<'a> Evaluator<'a> {
    /// The cells of a grid's tuples of elements, read as a block, for a
    /// grid that also has tuples with calculated members (see `execute`).
    /// The values read are kept for the formulas of those. `None` when no
    /// axis has a calculated member, when one has nothing else, or when the
    /// block path does not take the rest.
    pub(super) fn element_part(&mut self, ctx: &[Mem], axes: &[Vec<Tuple>]) -> Result<Option<ElementPart>> {
        // (Members of two hierarchies of one dimension meeting: cell by cell.)
        if !self.note_axes(ctx, axes.iter().filter_map(|a| a.first())) {
            return Ok(None);
        }
        let of_elements = |t: &Tuple| t.iter().all(|m| matches!(m.id, MId::Element(_)));
        // Each tuple's place among its axis's tuples of elements.
        let places: Vec<Vec<Option<usize>>> = axes
            .iter()
            .map(|a| {
                let mut next = 0;
                a.iter()
                    .map(|t| {
                        of_elements(t).then(|| {
                            next += 1;
                            next - 1
                        })
                    })
                    .collect()
            })
            .collect();
        let sizes: Vec<usize> = places.iter().map(|p| p.iter().flatten().count()).collect();
        if sizes.contains(&0) || sizes.iter().zip(axes).all(|(n, a)| *n == a.len()) {
            return Ok(None);
        }
        let mut part: Vec<Vec<Tuple>> =
            axes.iter().map(|a| a.iter().filter(|t| of_elements(t)).cloned().collect()).collect();
        let Some(cells) = self.element_grid(ctx, &mut part, &vec![false; axes.len()])? else { return Ok(None) };
        for i in 0..cells.len() {
            if cells.view(i).is_some_and(|c| c.hidden) {
                continue;
            }
            if let (Some(coords), Some(value)) = (cells.coords(i), cells.value(i)) {
                self.prefetched.insert(coords.to_vec(), value);
            }
        }
        Ok(Some(ElementPart { places, sizes, cells }))
    }

    /// Reads the cells of the grid in batches when the cube is stored on
    /// another node (instead of one round trip per cell).
    pub(super) fn prefetch(&mut self, ctx: &[Mem], axes: &[Vec<Tuple>]) -> Result<()> {
        let Some(cube) = self.cube else { return Ok(()) };
        if !self.note_axes(ctx, axes.iter().filter_map(|a| a.first())) {
            return Ok(());
        }
        let total = axes.iter().try_fold(1usize, |acc, a| acc.checked_mul(a.len()));
        let Some(total) = total.filter(|t| *t > 0 && *t <= PREFETCH_MAX) else { return Ok(()) };
        let n = self.dims.len();
        let mut seen = std::collections::HashSet::new();
        let mut coords: Vec<Vec<ElementId>> = Vec::new();
        let mut idx = vec![0usize; axes.len()];
        for i in 0..total {
            crate::cancel::check_every(i, 4096)?;
            let mut c = ctx.to_vec();
            for (k, a) in axes.iter().enumerate().rev() {
                c = self.apply_tuple(&c, &a[idx[k]]);
            }
            let ids: Option<Vec<ElementId>> = c[..n.min(c.len())]
                .iter()
                .map(|m| match m.id {
                    MId::Element(e) => Some(e),
                    MId::Calc(_) => None,
                })
                .collect();
            if let Some(ids) = ids {
                if seen.insert(ids.clone()) {
                    coords.push(ids);
                }
            }
            for (k, a) in axes.iter().enumerate() {
                idx[k] += 1;
                if idx[k] < a.len() {
                    break;
                }
                idx[k] = 0;
            }
        }
        if coords.len() < PREFETCH_MIN {
            return Ok(());
        }
        for chunk in coords.chunks(PREFETCH_BATCH) {
            // Cells another node holds come in one round trip; local ones
            // are computed as one slice.
            let values = match self.source {
                Some(source) => source.read_cells(self.model, cube, crate::places::Places::of(chunk)?)?,
                None => {
                    let refs: Vec<&[ElementId]> = chunk.iter().map(Vec::as_slice).collect();
                    self.model.read_many(cube, &refs)?
                }
            };
            self.prefetched.extend(chunk.iter().cloned().zip(values));
        }
        Ok(())
    }

    /// The grid's cells when every member on the axes and in the context is
    /// an element of the cube (no calculated members): read in blocks as
    /// slices, straight from element ids, without a context or a cache per
    /// cell. `None` when the grid needs the general path.
    pub(super) fn element_grid(
        &mut self,
        ctx: &[Mem],
        axes: &mut [Vec<Tuple>],
        non_empty: &[bool],
    ) -> Result<Option<Cells>> {
        let Some(cube) = self.cube else { return Ok(None) };
        let n = self.dims.len();
        let total = axes
            .iter()
            .try_fold(1usize, |acc, a| acc.checked_mul(a.len()))
            .filter(|t| *t <= self.opts.max_cells.min(MAX_SET_TUPLES))
            .ok_or_else(|| {
                Error::MemoryLimit(format!("a cellset of more than {} cells", self.opts.max_cells.min(MAX_SET_TUPLES)))
            })?;
        if ctx.len() < n || total < PREFETCH_MIN {
            return Ok(None);
        }
        if !self.note_axes(ctx, axes.iter().filter_map(|a| a.first())) {
            return Ok(None);
        }
        // Per axis tuple: the (position, element) it sets; a member of a
        // hierarchy outside the cube's dimensions or a calculated member
        // takes the general path.
        let mut sets: Vec<AxisSets> = Vec::with_capacity(axes.len());
        for a in axes.iter() {
            let mut per_tuple = AxisSets::with_capacity(a.len(), a.first().map_or(0, |t| t.len()));
            for t in a {
                for m in t {
                    let MId::Element(e) = m.id else { return Ok(None) };
                    let Some(p) = self.hiers[m.h as usize].pos else { return Ok(None) };
                    per_tuple.pairs.push((p as u32, e));
                }
                if per_tuple.end_tuple().is_none() {
                    return Ok(None);
                }
            }
            sets.push(per_tuple);
        }
        let mut base = Vec::with_capacity(n);
        for m in &ctx[..n] {
            let MId::Element(e) = m.id else { return Ok(None) };
            base.push(e);
        }
        // (The compiled rules are looked up once: every cell of the grid
        // is asked whether a rule gives it.)
        let compiled = self.model.compiled_rules(cube);
        let with_flags = self.opts.cell_flags;
        let picklists = with_flags.then(|| crate::picklist::Sources::new(self.model, cube, self.filter)).flatten();
        // The dimensions, for the types of the cells' elements (a table of
        // every element's type was made per query: 2.2 ms for a grid of 20
        // cells in a cube over a dimension of a million elements).
        let kinds: Vec<Arc<Dimension>> = self.dims.clone();
        let format_string: Arc<str> = Arc::from("0.00");
        // Every cell of the grid, read in blocks (axis 0 fastest). A grid
        // read in one block (without NON EMPTY, or with it and no larger
        // than a block) has the coordinates of all its cells in one buffer,
        // `n` ids per cell, and its values beside them. A larger grid with
        // NON EMPTY is read sparse: a block's coordinates are a buffer of
        // its own, what the block keeps of the axes is noted as it is read,
        // and only its values that are not empty are kept, by their places,
        // a number in 16 bytes; the kept cells' coordinates are made again
        // from their tuples. (Every cell's coordinates and value were held
        // until NON EMPTY had seen them all: 172 MB at most for a grid of 3
        // million cells that kept 10,000, now 71 MB. A grid of one block
        // holds no more than a block of a sparse one, and its cells are the
        // ones read: made again from their tuples, a million cells NON
        // EMPTY that kept them all took a fifth longer to send.)
        let counts = |v: &CellValue| match v {
            CellValue::Number(x) => *x != 0.0,
            CellValue::String(s) => !s.is_empty(),
        };
        // (The last dimension's element says whether a cell is text.)
        let string_cell = |ids: &[ElementId]| {
            ids.last()
                .zip(kinds.last())
                .is_some_and(|(&e, k)| (e as usize) < k.id_capacity() && k.element_type(e) == ElementType::String)
        };
        let mut keep: Vec<Option<Vec<bool>>> =
            axes.iter().zip(non_empty).map(|(a, ne)| ne.then(|| vec![false; a.len()])).collect();
        let non_empty_asked = keep.iter().any(Option::is_some);
        let mut all_values: Vec<CellValue> = Vec::new();
        // (Sparse: the numbers that are not zero, and the strings, but not
        // an empty one where a zero reads the same, by their places.)
        let mut numbers: Vec<(usize, f64)> = Vec::new();
        let mut texts: Vec<(usize, String)> = Vec::new();
        let mut coordinates = Coordinates::new(&base, &sets);
        let mut done = 0;
        let mut idx = vec![0usize; axes.len()];
        // Cells of another node come in round trips of a batch; local ones
        // in large blocks (a leaf grid is then one scan of its region), a
        // quarter as large with NON EMPTY (a block's values and coordinates
        // are what the grid holds at most, beside what it keeps).
        let batch = if self.source.is_some_and(|s| s.is_remote(self.model, cube)) {
            PREFETCH_BATCH
        } else if non_empty_asked {
            LOCAL_GRID_BATCH / 4
        } else {
            LOCAL_GRID_BATCH
        };
        let sparse = non_empty_asked && total > batch;
        let mut flat: Vec<ElementId> = if sparse { Vec::new() } else { Vec::with_capacity(total * n) };
        // NON EMPTY: an axis keeps the tuples with a non-empty cell against
        // the other axes (by its value, as in the general path); the cell
        // at `idx` counts or not, and `idx` moves on to the next cell.
        let note = |keep: &mut [Option<Vec<bool>>], idx: &mut [usize], counts: bool| {
            if counts && keep.iter().enumerate().any(|(k, m)| m.as_ref().is_some_and(|m| !m[idx[k]])) {
                for (k, m) in keep.iter_mut().enumerate() {
                    if let Some(m) = m {
                        m[idx[k]] = true;
                    }
                }
            }
            for (k, a) in axes.iter().enumerate() {
                idx[k] += 1;
                if idx[k] < a.len() {
                    break;
                }
                idx[k] = 0;
            }
        };
        while done < total {
            crate::cancel::check()?;
            let from = done;
            done += batch.min(total - done);
            if sparse {
                flat.clear();
            }
            let start = flat.len();
            coordinates.add(done - from, &mut flat);
            let refs: Vec<&[ElementId]> = flat[start..].chunks_exact(n).collect();
            let values = match self.source {
                Some(source) => source.read_cells_ref(self.model, cube, &refs)?,
                None => self.model.read_many(cube, &refs)?,
            };
            if !sparse {
                // (A grid read in one block is the block.)
                if all_values.is_empty() {
                    all_values = values;
                } else {
                    all_values.extend(values);
                }
                continue;
            }
            for (i, (v, ids)) in values.into_iter().zip(refs).enumerate() {
                note(&mut keep, &mut idx, counts(&v));
                match v {
                    CellValue::Number(0.0) => {}
                    CellValue::Number(x) => numbers.push((from + i, x)),
                    CellValue::String(s) if s.is_empty() && string_cell(ids) => {}
                    CellValue::String(s) => texts.push((from + i, s)),
                }
            }
        }
        if sparse {
            flat = Vec::new();
        } else if non_empty_asked {
            for v in &all_values {
                note(&mut keep, &mut idx, counts(v));
            }
        }
        // The kept grid, by index arithmetic into the cells read.
        let strides: Vec<usize> = {
            let mut s = Vec::with_capacity(axes.len());
            let mut acc = 1usize;
            for a in axes.iter() {
                s.push(acc);
                acc *= a.len();
            }
            s
        };
        let kept: Vec<Vec<usize>> = keep
            .iter()
            .zip(axes.iter())
            .map(|(m, a)| match m {
                Some(m) => (0..a.len()).filter(|i| m[*i]).collect(),
                None => (0..a.len()).collect(),
            })
            .collect();
        // (The tuples kept stay where they are and the others go: a copy
        // of each kept one was made beside the whole axis, which is all of
        // them where nothing is suppressed.)
        for (k, m) in keep.iter().enumerate() {
            if let Some(m) = m {
                let mut at = 0;
                axes[k].retain(|_| {
                    at += 1;
                    m[at - 1]
                });
            }
        }
        let out_total = kept.iter().fold(1usize, |acc, k| acc * k.len());
        let (model, dims) = (self.model, &self.dims);
        let compiled = compiled.as_ref().and_then(|c| c.as_ref().as_ref().ok());
        // Where the cell at a place of the kept grid (axis 0 fastest) is
        // among the cells read.
        let at_of = |place: usize| -> usize {
            let (mut rest, mut at) = (place, 0usize);
            for (k, s) in kept.iter().zip(&strides) {
                at += k[rest % k.len()] * s;
                rest /= k.len();
            }
            at
        };
        // The coordinates of the cell at a place of the kept grid: the
        // context's, then what its tuples set (the first axis's first, as
        // they were read).
        let ids_of = |place: usize, out: &mut [ElementId]| {
            out.copy_from_slice(&base);
            let mut rest = place;
            for (k, tuples) in kept.iter().zip(&sets) {
                for &(p, e) in tuples.tuple(k[rest % k.len()]) {
                    out[p as usize] = e;
                }
                rest /= k.len();
            }
        };
        // A value read: a number, or a string.
        enum Got<'a> {
            Num(f64),
            Str(&'a str),
        }
        // The cell of these coordinates and value: its number, its flags,
        // and its string and picklist if it has them (an empty string is
        // the flag alone).
        type Made = (f64, u8, Option<String>, Option<Vec<String>>);
        let cell = |ids: &[ElementId], got: Got<'_>| -> Result<Made> {
            let consolidated = kinds
                .iter()
                .zip(ids)
                .any(|(k, &e)| (e as usize) < k.id_capacity() && k.element_type(e) == ElementType::Consolidated);
            let string_cell = string_cell(ids);
            let (value, string, is_null) = match got {
                Got::Str(s) => (0.0, Some(s), false),
                Got::Num(x) if x == 0.0 && string_cell => (0.0, Some(""), false),
                Got::Num(0.0) => (0.0, None, true),
                Got::Num(x) => (x, None, false),
            };
            // (Asked only where the answer is wanted, or decides whether
            // a zero is a value: UNDEFVALS.)
            let rule_derived = match compiled {
                Some(c) if with_flags || c.undefvals => crate::rules::applies(model, cube, c, dims, ids)?,
                _ => false,
            };
            let is_null = is_null && !(rule_derived && compiled.is_some_and(|c| c.undefvals));
            let picklist = picklists.as_ref().and_then(|p| p.at(ids));
            let mut flags = 0;
            for (on, bit) in [
                (is_null, cells::NULL),
                (consolidated && !string_cell, cells::CONSOLIDATED),
                (rule_derived, cells::RULE_DERIVED),
                (string.is_some(), cells::STRING),
            ] {
                if on {
                    flags |= bit;
                }
            }
            Ok((value, flags, string.filter(|s| !s.is_empty()).map(str::to_string), picklist))
        };
        // The cells are made as the columns they are kept in (see
        // `Cells`): a number and a byte each, and their coordinates. Where
        // the grid was read in one block and nothing was left out, the
        // coordinates read are the cells' as they are.
        let whole = !sparse && out_total == total;
        let mut values = vec![0f64; out_total];
        let mut flags = vec![0u8; out_total];
        let mut coords: Vec<ElementId> = if whole { Vec::new() } else { vec![0; out_total * n] };
        // What a stretch of the cells from `from` on is: written to its
        // part of each column; the strings and picklists it has are given
        // back with their cells' numbers.
        type Beside = (Vec<(usize, String)>, Vec<(usize, Vec<String>)>);
        let fill = |from: usize, values: &mut [f64], flags: &mut [u8], coords: &mut [ElementId]| -> Result<Beside> {
            let mut beside: Beside = (Vec::new(), Vec::new());
            // (The places kept rise with the cells, so the values kept are
            // walked once.)
            let first = if !sparse || values.is_empty() { 0 } else { at_of(from) };
            let mut number = numbers.partition_point(|(at, _)| *at < first);
            let mut text = texts.partition_point(|(at, _)| *at < first);
            for i in 0..values.len() {
                let (value, flag, string, picklist) = if whole {
                    let at = from + i;
                    let got = match &all_values[at] {
                        CellValue::Number(x) => Got::Num(*x),
                        CellValue::String(s) => Got::Str(s),
                    };
                    cell(&flat[at * n..at * n + n], got)?
                } else if !sparse {
                    // (Read in one block: the cell's coordinates and value
                    // are among those read.)
                    let at = at_of(from + i);
                    coords[i * n..i * n + n].copy_from_slice(&flat[at * n..at * n + n]);
                    let got = match &all_values[at] {
                        CellValue::Number(x) => Got::Num(*x),
                        CellValue::String(s) => Got::Str(s),
                    };
                    cell(&coords[i * n..i * n + n], got)?
                } else {
                    let at = at_of(from + i);
                    let ids = &mut coords[i * n..i * n + n];
                    ids_of(from + i, ids);
                    while numbers.get(number).is_some_and(|(x, _)| *x < at) {
                        number += 1;
                    }
                    while texts.get(text).is_some_and(|(x, _)| *x < at) {
                        text += 1;
                    }
                    let got = match (numbers.get(number), texts.get(text)) {
                        (Some((x, v)), _) if *x == at => Got::Num(*v),
                        (_, Some((x, s))) if *x == at => Got::Str(s),
                        _ => Got::Num(0.0),
                    };
                    cell(ids, got)?
                };
                values[i] = value;
                flags[i] = flag;
                if let Some(s) = string {
                    beside.0.push((from + i, s));
                }
                if let Some(p) = picklist {
                    beside.1.push((from + i, p));
                }
            }
            Ok(beside)
        };
        // A large grid's cells are made on the cores other work leaves
        // free (as many went to making them, on one thread, as to reading
        // their values on several: 37 of 78 ms for a million cells).
        // (Not where cells have picklists: a list of a dimension or a subset
        // is worked out with the request's element security, which keeps
        // what it learns unshared and is asked on the request's thread.)
        const GRID_CELLS_PARALLEL: usize = 1 << 16;
        let busy = (out_total >= GRID_CELLS_PARALLEL && picklists.is_none()).then(crate::cube::take_threads);
        let threads = busy.as_ref().map_or(1, |b| b.0.min(out_total / 16_384).max(1));
        let per = out_total.div_ceil(threads).max(1);
        let parts: Vec<Result<Beside>> = if threads > 1 {
            let mut of_coords = coords.chunks_mut(per * n);
            crate::par::scope(|s| {
                let running: Vec<_> = values
                    .chunks_mut(per)
                    .zip(flags.chunks_mut(per))
                    .enumerate()
                    .map(|(part, (values, flags))| {
                        let coords = of_coords.next().unwrap_or_default();
                        let fill = &fill;
                        crate::par::spawn(s, move || fill(part * per, values, flags, coords))
                    })
                    .collect();
                // (A panic in one of them is raised again here.)
                running.into_iter().map(|t| t.join().unwrap_or_else(|p| std::panic::resume_unwind(p))).collect()
            })
        } else {
            vec![fill(0, &mut values, &mut flags, &mut coords)]
        };
        drop(busy);
        let (mut strings, mut lists) = (Vec::new(), Vec::new());
        for part in parts {
            let (s, p) = part?;
            strings.extend(s);
            lists.extend(p);
        }
        drop(all_values);
        Ok(Some(Cells::uniform(n, values, flags, if whole { flat } else { coords }, format_string, strings, lists)))
    }

    /// A calculated member's expression as a program over cells of
    /// elements, when it is one: numbers, arithmetic, comparisons, logic
    /// and `IIF` over members and tuples named in the query (and over
    /// other calculated members of the same hierarchy that are such
    /// programs themselves). Every cell it reads then has element
    /// coordinates that follow from the cell's own, so a grid's calculated
    /// cells can be worked out from cells read in blocks. `None`: the
    /// expression needs the interpreter (functions of the current member,
    /// sets, strings, members of other calculated hierarchies).
    ///
    /// `p` is the cube position of the calculated member's hierarchy;
    /// `over` the positions set by the tuples around this expression; each
    /// leaf found is added to `leaves` as the positions it sets.
    pub(super) fn block_program(
        &mut self,
        e: &Expr,
        ctx: &[Mem],
        p: usize,
        over: &[(usize, ElementId)],
        leaves: &mut Vec<Vec<(usize, ElementId)>>,
        depth: usize,
    ) -> Result<Option<BlockExpr>> {
        macro_rules! sub {
            ($e:expr) => {
                match self.block_program($e, ctx, p, over, leaves, depth)? {
                    Some(x) => Box::new(x),
                    None => return Ok(None),
                }
            };
        }
        Ok(Some(match e {
            Expr::Number(n) => BlockExpr::Const(V::Num(*n)),
            Expr::Null => BlockExpr::Const(V::Empty),
            Expr::Id(_) | Expr::Tuple(_) => {
                let items: &[Expr] = match e {
                    Expr::Tuple(items) => items,
                    _ => std::slice::from_ref(e),
                };
                let mut members: Vec<Mem> = Vec::with_capacity(items.len());
                for item in items {
                    let Expr::Id(parts) = item else { return Ok(None) };
                    // An attribute read through its dimension depends on the
                    // current member.
                    if self.attribute_shorthand(parts, ctx, true)?.is_some() {
                        return Ok(None);
                    }
                    match self.eval(item, ctx, None)? {
                        V::Member(Some(m)) => members.push(m),
                        // A member that does not exist: no tuple, no value.
                        V::Member(None) => return Ok(Some(BlockExpr::Const(V::Empty))),
                        _ => return Ok(None),
                    }
                }
                let mut set = over.to_vec();
                let mut inner: Option<u32> = None;
                for m in &members {
                    let Some(pos) = self.hiers[m.h as usize].pos else { return Ok(None) };
                    // A member of another hierarchy than the cell's has at
                    // this position meets it (`Evaluator::meet`): not laid
                    // out by position.
                    if self.several_at(pos) {
                        let apart = match self.axis_h.get(pos) {
                            Some(Some(h)) => *h == m.h,
                            Some(None) => ctx.get(pos).is_some_and(|base| !self.must_meet(*base, *m)),
                            None => false,
                        };
                        if !apart || over.iter().any(|(q, _)| *q == pos) {
                            return Ok(None);
                        }
                    }
                    match m.id {
                        MId::Element(el) => {
                            set.retain(|(q, _)| *q != pos);
                            set.push((pos, el));
                        }
                        // Another calculated member in the calculated
                        // member's place: its program, read from there.
                        MId::Calc(c) if pos == p && inner.is_none() => inner = Some(c),
                        MId::Calc(_) => return Ok(None),
                    }
                }
                match inner {
                    Some(c) => {
                        if depth >= BLOCK_PROGRAM_DEPTH {
                            return Ok(None);
                        }
                        // Elements named beside it for the same position
                        // would be replaced by it.
                        set.retain(|(q, _)| *q != p);
                        let expr = self.calcs[c as usize].expr.clone();
                        match self.block_program(&expr, ctx, p, &set, leaves, depth + 1)? {
                            Some(x) => BlockExpr::Calc(Box::new(x)),
                            None => return Ok(None),
                        }
                    }
                    None => {
                        // A cell that keeps the calculated member reads itself.
                        if !set.iter().any(|(q, _)| *q == p) {
                            return Ok(None);
                        }
                        leaves.push(set);
                        BlockExpr::Leaf(leaves.len() - 1)
                    }
                }
            }
            Expr::Unary { op: UnOp::Neg, expr } => BlockExpr::Neg(sub!(expr)),
            Expr::Unary { op: UnOp::Not, expr } => BlockExpr::Not(sub!(expr)),
            Expr::Binary { op: BinOp::Concat, .. } => return Ok(None),
            Expr::Binary { op, left, right } => {
                BlockExpr::Binary(*op, !self.model.mdx_ignores_case, sub!(left), sub!(right))
            }
            Expr::Call { name, args } if name.eq_ignore_ascii_case("IIF") && args.len() == 3 => {
                BlockExpr::Iif(sub!(&args[0]), sub!(&args[1]), sub!(&args[2]))
            }
            Expr::Call { name, args }
                if name.func().is_some_and(|f| functions::is_of_values(f, args.len())) && args.len() <= 8 =>
            {
                let mut subs = Vec::with_capacity(args.len());
                for a in args {
                    subs.push(*sub!(a));
                }
                BlockExpr::OfValues(name.func().expect("a function"), subs)
            }
            _ => return Ok(None),
        }))
    }

    /// The grid's cells when one axis has calculated members whose
    /// expressions are programs over element cells (see `block_program`)
    /// and everything else is elements: the element cells, and the cells
    /// the programs read, are read in blocks as in `element_grid`; a
    /// calculated cell is then its program over the values read. `None`
    /// when the grid needs the general path.
    pub(super) fn calc_grid(
        &mut self,
        ctx: &[Mem],
        axes: &mut [Vec<Tuple>],
        non_empty: &[bool],
    ) -> Result<Option<Cells>> {
        let Some(cube) = self.cube else { return Ok(None) };
        if !self.note_axes(ctx, axes.iter().filter_map(|a| a.first())) {
            return Ok(None);
        }
        // (Where cells may be hidden from the user, the formulas read cell
        // by cell: each read is checked.)
        if self.calcs.is_empty() || self.masks {
            return Ok(None);
        }
        let n = self.dims.len();
        let Some(total) =
            axes.iter().try_fold(1usize, |acc, a| acc.checked_mul(a.len())).filter(|t| *t <= MAX_SET_TUPLES)
        else {
            return Ok(None);
        };
        if ctx.len() < n || total < PREFETCH_MIN {
            return Ok(None);
        }
        let mut base = Vec::with_capacity(n);
        for m in &ctx[..n] {
            let MId::Element(e) = m.id else { return Ok(None) };
            base.push(e);
        }
        // What each tuple sets (as in `element_grid`: two arrays an axis,
        // not a vector a tuple), and the calculated members of the one axis
        // that has them: which tuple, the member and its position.
        let mut sets: Vec<AxisSets> = Vec::with_capacity(axes.len());
        let mut calc_axis: Option<usize> = None;
        let mut calc_tuples: Vec<(usize, u32, usize)> = Vec::new();
        for (k, a) in axes.iter().enumerate() {
            let mut per_tuple = AxisSets::with_capacity(a.len(), a.first().map_or(0, |t| t.len()));
            for (i, t) in a.iter().enumerate() {
                let mut calc = false;
                for m in t {
                    let Some(p) = self.hiers[m.h as usize].pos else { return Ok(None) };
                    match m.id {
                        MId::Element(e) => per_tuple.pairs.push((p as u32, e)),
                        MId::Calc(c) if !calc && calc_axis.is_none_or(|x| x == k) => {
                            calc = true;
                            calc_tuples.push((i, c, p));
                            calc_axis = Some(k);
                        }
                        // Calculated members on two axes, or two in a tuple:
                        // their order of solving matters.
                        MId::Calc(_) => return Ok(None),
                    }
                }
                if per_tuple.end_tuple().is_none() {
                    return Ok(None);
                }
            }
            sets.push(per_tuple);
        }
        let Some(calc_axis) = calc_axis else { return Ok(None) };
        // Per tuple of the calculated axis: its calculated member, if it has one.
        let mut calc_of: Vec<Option<u32>> = vec![None; axes[calc_axis].len()];
        // The programs, per calculated member (its leaves as positions set).
        let mut programs: HashMap<u32, (BlockExpr, Vec<Vec<(usize, ElementId)>>)> = HashMap::default();
        for (i, c, p) in calc_tuples {
            calc_of[i] = Some(c);
            if programs.contains_key(&c) {
                continue;
            }
            let expr = self.calcs[c as usize].expr.clone();
            let mut leaves = Vec::new();
            match self.block_program(&expr, ctx, p, &[], &mut leaves, 0)? {
                Some(program) => programs.insert(c, (program, leaves)),
                None => return Ok(None),
            };
        }
        // The rows read along the calculated axis: its element tuples, then
        // per calculated tuple the cells its program reads (the tuple's own
        // elements, then what the leaf sets: a leaf has the last word, also
        // over the other axes). Deduplicated so leaves shared with element
        // tuples or other calculated members on the axis are read once!
        #[derive(PartialEq, Eq, Hash)]
        struct RowKey {
            base: Vec<(u32, ElementId)>,
            late: Vec<(usize, ElementId)>,
        }
        struct Row {
            /// The tuple of the calculated axis whose elements it sets.
            tuple: usize,
            late: Vec<(usize, ElementId)>,
        }
        let mut rows: Vec<Row> = Vec::new();
        let mut row_dedup: rustc_hash::FxHashMap<RowKey, usize> = Default::default();
        let mut row_of_leaf: Vec<Vec<usize>> = Vec::with_capacity(calc_of.len());
        let mut intern_row = |tuple: usize, late: Vec<(usize, ElementId)>| -> usize {
            let mut base_elems: Vec<(u32, ElementId)> = sets[calc_axis].tuple(tuple).to_vec();
            for &(p, e) in &late {
                if let Some(slot) = base_elems.iter_mut().find(|(bp, _)| *bp as usize == p) {
                    slot.1 = e;
                }
            }
            let late_only: Vec<(usize, ElementId)> =
                late.iter().copied().filter(|(p, _)| !base_elems.iter().any(|(bp, _)| *bp as usize == *p)).collect();
            let key = RowKey { base: base_elems, late: late_only };
            if let Some(&existing) = row_dedup.get(&key) {
                return existing;
            }
            let idx = rows.len();
            rows.push(Row { tuple, late });
            row_dedup.insert(key, idx);
            idx
        };
        for (tuple, calc) in calc_of.iter().enumerate() {
            match calc {
                None => row_of_leaf.push(vec![intern_row(tuple, Vec::new())]),
                Some(c) => {
                    let leaf_rows: Vec<usize> =
                        programs[c].1.iter().map(|leaf| intern_row(tuple, leaf.clone())).collect();
                    row_of_leaf.push(leaf_rows);
                }
            }
        }
        let lens: Vec<usize> =
            (0..axes.len()).map(|k| if k == calc_axis { rows.len() } else { axes[k].len() }).collect();
        let Some(read_total) =
            lens.iter().try_fold(1usize, |acc, l| acc.checked_mul(*l)).filter(|t| *t <= MAX_SET_TUPLES)
        else {
            return Ok(None);
        };
        let read_strides: Vec<usize> = {
            let mut s = Vec::with_capacity(lens.len());
            let mut acc = 1usize;
            for l in &lens {
                s.push(acc);
                acc *= l;
            }
            s
        };
        let compiled = self.model.compiled_rules(cube);
        let picklists =
            self.opts.cell_flags.then(|| crate::picklist::Sources::new(self.model, cube, self.filter)).flatten();
        let n = n.max(1);
        let mut flat: Vec<ElementId> = Vec::with_capacity(read_total * n);
        let mut read: Vec<CellValue> = Vec::with_capacity(read_total);
        let mut idx = vec![0usize; lens.len()];
        let mut done = 0;
        // (With NON EMPTY in blocks a quarter as large, as in
        // `element_grid`: a block's values are held beside all those read.)
        let batch = if self.source.is_some_and(|s| s.is_remote(self.model, cube)) {
            PREFETCH_BATCH
        } else if non_empty.iter().any(|x| *x) {
            LOCAL_GRID_BATCH / 4
        } else {
            LOCAL_GRID_BATCH
        };
        while done < read_total {
            crate::cancel::check()?;
            let from = done;
            while done < read_total && done - from < batch {
                let at = flat.len();
                flat.extend_from_slice(&base);
                for (k, a) in sets.iter().enumerate() {
                    let tuple = if k == calc_axis { rows[idx[k]].tuple } else { idx[k] };
                    for &(p, e) in a.tuple(tuple) {
                        flat[at + p as usize] = e;
                    }
                }
                for &(p, e) in &rows[idx[calc_axis]].late {
                    flat[at + p] = e;
                }
                for (k, l) in lens.iter().enumerate() {
                    idx[k] += 1;
                    if idx[k] < *l {
                        break;
                    }
                    idx[k] = 0;
                }
                done += 1;
            }
            let refs: Vec<&[ElementId]> = flat[from * n..].chunks_exact(n).collect();
            let values = match self.source {
                Some(source) => source.read_cells_ref(self.model, cube, &refs)?,
                None => self.model.read_many(cube, &refs)?,
            };
            read.extend(values);
        }
        // Every cell of the grid: an element cell is one of the cells read,
        // a calculated cell its program over the cells read for its leaves.
        enum Cell {
            Read(usize),
            Calculated(V, u32),
        }
        let max_calc = programs.keys().copied().max().map_or(0, |m| m as usize + 1);
        let mut prog_table: Vec<Option<BlockExpr>> = (0..max_calc).map(|_| None).collect();
        for (c, (prog, _)) in programs {
            prog_table[c as usize] = Some(prog);
        }
        let as_value = |v: &CellValue| match v {
            CellValue::Number(x) if *x == 0.0 => V::Empty,
            CellValue::Number(x) => V::Num(*x),
            CellValue::String(s) => V::Str(s.clone()),
        };
        // Cache calculated cells evaluated during the NON EMPTY pass so the
        // output assembly pass never evaluates a kept calculated cell twice.
        let mut keep: Vec<Option<Vec<bool>>> =
            axes.iter().zip(non_empty).map(|(a, ne)| ne.then(|| vec![false; a.len()])).collect();
        const CALC_CACHE_MAX: usize = 2_000_000;
        let use_calc_cache = keep.iter().any(Option::is_some) && total <= CALC_CACHE_MAX;
        let mut calc_cache: Vec<Option<V>> = if use_calc_cache { vec![None; total] } else { Vec::new() };
        let axis_strides: Vec<usize> = {
            let mut s = Vec::with_capacity(axes.len());
            let mut acc = 1usize;
            for a in axes.iter() {
                s.push(acc);
                acc *= a.len();
            }
            s
        };
        let make = |idx: &[usize], read: &[CellValue]| -> Cell {
            let mut others = 0usize;
            for (k, &i) in idx.iter().enumerate() {
                if k != calc_axis {
                    others += i * read_strides[k];
                }
            }
            let leaf_rows = &row_of_leaf[idx[calc_axis]];
            match calc_of[idx[calc_axis]] {
                None => Cell::Read(others + leaf_rows[0] * read_strides[calc_axis]),
                Some(c) => {
                    let prog = prog_table[c as usize].as_ref().expect("compiled");
                    let v = run_block(prog, &|leaf| {
                        as_value(&read[others + leaf_rows[leaf] * read_strides[calc_axis]])
                    });
                    Cell::Calculated(if matches!(v, V::Num(x) if x == 0.0) { V::Empty } else { v }, c)
                }
            }
        };
        // NON EMPTY, as in `element_grid`; a calculated cell counts when it
        // has a value.
        if keep.iter().any(Option::is_some) {
            let mut idx = vec![0usize; axes.len()];
            for i in 0..total {
                crate::cancel::check_every(i, 65536)?;
                if keep.iter().enumerate().any(|(k, m)| m.as_ref().is_some_and(|m| !m[idx[k]])) {
                    let counts = match make(&idx, &read) {
                        Cell::Calculated(v, _) => {
                            let non_empty = !Self::is_empty(&v);
                            if use_calc_cache {
                                calc_cache[i] = Some(v);
                            }
                            non_empty
                        }
                        Cell::Read(at) => match &read[at] {
                            CellValue::Number(x) => *x != 0.0,
                            CellValue::String(s) => !s.is_empty(),
                        },
                    };
                    if counts {
                        for (k, m) in keep.iter_mut().enumerate() {
                            if let Some(m) = m {
                                m[idx[k]] = true;
                            }
                        }
                    }
                }
                for (k, a) in axes.iter().enumerate() {
                    idx[k] += 1;
                    if idx[k] < a.len() {
                        break;
                    }
                    idx[k] = 0;
                }
            }
        }
        let kept: Vec<Vec<usize>> = keep
            .iter()
            .zip(axes.iter())
            .map(|(m, a)| match m {
                Some(m) => (0..a.len()).filter(|i| m[*i]).collect(),
                None => (0..a.len()).collect(),
            })
            .collect();
        for (k, m) in keep.iter().enumerate() {
            if let Some(m) = m {
                let mut at = 0;
                axes[k].retain(|_| {
                    at += 1;
                    m[at - 1]
                });
            }
        }
        let kinds: Vec<Arc<Dimension>> = self.dims.clone();
        let plain_format: Arc<str> = Arc::from("0.00");
        let out_total = kept.iter().fold(1usize, |acc, k| acc * k.len());
        let mut formats_vec: Vec<Arc<str>> = vec![plain_format.clone()];
        let mut calc_fmt_id: Vec<u16> = vec![0; max_calc];
        let mut any_custom_fmt = false;
        for (c, prog) in prog_table.iter().enumerate() {
            if prog.is_some() {
                let f: Arc<str> =
                    self.calcs[c].format.as_deref().map_or_else(|| plain_format.clone(), Arc::from);
                let id = match formats_vec.iter().position(|k| Arc::ptr_eq(k, &f) || **k == *f) {
                    Some(at) => at as u16,
                    None if formats_vec.len() < u16::MAX as usize => {
                        formats_vec.push(f);
                        (formats_vec.len() - 1) as u16
                    }
                    None => (formats_vec.len() - 1) as u16,
                };
                if id != 0 {
                    any_custom_fmt = true;
                }
                calc_fmt_id[c] = id;
            }
        }
        let compiled_ok = compiled.as_ref().and_then(|c| c.as_ref().as_ref().ok());
        let check_rules = compiled_ok.filter(|c| self.opts.cell_flags || c.undefvals);
        let undefvals = compiled_ok.is_some_and(|c| c.undefvals);

        let mut values = vec![0f64; out_total];
        let mut flags = vec![0u8; out_total];
        let mut at_col = vec![u32::MAX; out_total];
        let mut len_col = vec![0u8; out_total];
        let mut fmt_col = if any_custom_fmt { vec![0u16; out_total] } else { Vec::new() };

        type PartOut = (Vec<ElementId>, Vec<(usize, String)>, Vec<(usize, Vec<String>)>);
        let model = self.model;
        let dims = &self.dims;
        let fill_part = |from: usize,
                         values: &mut [f64],
                         flags: &mut [u8],
                         at_col: &mut [u32],
                         len_col: &mut [u8],
                         mut fmt_col: Option<&mut [u16]>|
         -> Result<PartOut> {
            let count = values.len();
            let mut part_coords: Vec<ElementId> = Vec::with_capacity(count * n / 2);
            let mut part_strings: Vec<(usize, String)> = Vec::new();
            let mut part_picklists: Vec<(usize, Vec<String>)> = Vec::new();
            let mut pos = vec![0usize; kept.len()];
            if count > 0 {
                let mut rem = from;
                for (k, kk) in kept.iter().enumerate() {
                    let kl = kk.len().max(1);
                    pos[k] = rem % kl;
                    rem /= kl;
                }
            }
            let mut idx = vec![0usize; kept.len()];
            for i in 0..count {
                if (i & 65535) == 0 {
                    crate::cancel::check()?;
                }
                let mut flat_grid_idx = 0usize;
                for (((at, p), k), &s) in idx.iter_mut().zip(&pos).zip(&kept).zip(&axis_strides) {
                    let orig = k[*p];
                    *at = orig;
                    flat_grid_idx += orig * s;
                }
                let cell = match (use_calc_cache, calc_of[idx[calc_axis]]) {
                    (true, Some(c)) => match &calc_cache[flat_grid_idx] {
                        Some(v) => Cell::Calculated(v.clone(), c),
                        None => make(&idx, &read),
                    },
                    _ => make(&idx, &read),
                };
                match cell {
                    Cell::Calculated(v, c) => {
                        let mut fl = crate::mdx::cells::CALCULATED;
                        if let Some(fc) = fmt_col.as_deref_mut() {
                            fc[i] = calc_fmt_id[c as usize];
                        }
                        match v {
                            V::Str(s) => {
                                fl |= crate::mdx::cells::STRING;
                                if !s.is_empty() {
                                    part_strings.push((from + i, s));
                                }
                                values[i] = 0.0;
                            }
                            V::Empty => {
                                fl |= crate::mdx::cells::NULL;
                                values[i] = 0.0;
                            }
                            V::Bool(b) => values[i] = f64::from(u8::from(b)),
                            other => values[i] = Self::num(&other),
                        }
                        flags[i] = fl;
                    }
                    Cell::Read(r) => {
                        let ids = &flat[r * n..r * n + n];
                        let v = &read[r];
                        let (mut string_cell, mut consolidated) = (false, false);
                        for (k, &e) in kinds.iter().zip(ids) {
                            string_cell = false;
                            match if (e as usize) < k.id_capacity() { k.element_type(e) } else { ElementType::Numeric }
                            {
                                ElementType::String => string_cell = true,
                                ElementType::Consolidated => consolidated = true,
                                ElementType::Numeric => {}
                            }
                        }
                        let rule_derived = match check_rules {
                            Some(c) => crate::rules::applies(model, cube, c, dims, ids)?,
                            None => false,
                        };
                        let mut fl = 0u8;
                        if consolidated && !string_cell {
                            fl |= crate::mdx::cells::CONSOLIDATED;
                        }
                        if rule_derived {
                            fl |= crate::mdx::cells::RULE_DERIVED;
                        }
                        if n <= u8::MAX as usize {
                            at_col[i] = part_coords.len() as u32;
                            len_col[i] = n as u8;
                            part_coords.extend_from_slice(ids);
                        }
                        if let Some(p) = picklists.as_ref().and_then(|p| p.at(ids)) {
                            part_picklists.push((from + i, p));
                        }
                        match v {
                            CellValue::String(s) => {
                                fl |= crate::mdx::cells::STRING;
                                if !s.is_empty() {
                                    part_strings.push((from + i, s.clone()));
                                }
                                values[i] = 0.0;
                            }
                            CellValue::Number(x) if *x == 0.0 && string_cell => {
                                fl |= crate::mdx::cells::STRING;
                                values[i] = 0.0;
                            }
                            CellValue::Number(0.0) => {
                                if !(rule_derived && undefvals) {
                                    fl |= crate::mdx::cells::NULL;
                                }
                                values[i] = 0.0;
                            }
                            CellValue::Number(x) => values[i] = *x,
                        }
                        flags[i] = fl;
                    }
                }
                for (k, kk) in kept.iter().enumerate() {
                    pos[k] += 1;
                    if pos[k] < kk.len() {
                        break;
                    }
                    pos[k] = 0;
                }
            }
            Ok((part_coords, part_strings, part_picklists))
        };

        const GRID_CELLS_PARALLEL: usize = 1 << 16;
        let busy = (out_total >= GRID_CELLS_PARALLEL && picklists.is_none()).then(crate::cube::take_threads);
        let threads = busy.as_ref().map_or(1, |b| b.0.min(out_total / 16_384).max(1));
        let per = out_total.div_ceil(threads).max(1);
        let parts: Vec<Result<PartOut>> = if threads > 1 {
            let mut of_at = at_col.chunks_mut(per);
            let mut of_len = len_col.chunks_mut(per);
            let mut of_fmt: Option<std::slice::ChunksMut<'_, u16>> =
                any_custom_fmt.then(|| fmt_col.chunks_mut(per));
            crate::par::scope(|s| {
                let running: Vec<_> = values
                    .chunks_mut(per)
                    .zip(flags.chunks_mut(per))
                    .enumerate()
                    .map(|(part, (v_chunk, f_chunk))| {
                        let a_chunk = of_at.next().unwrap();
                        let l_chunk = of_len.next().unwrap();
                        let fmt_chunk = of_fmt.as_mut().and_then(Iterator::next);
                        let fill_part = &fill_part;
                        crate::par::spawn(s, move || {
                            fill_part(part * per, v_chunk, f_chunk, a_chunk, l_chunk, fmt_chunk)
                        })
                    })
                    .collect();
                running.into_iter().map(|t| t.join().unwrap_or_else(|p| std::panic::resume_unwind(p))).collect()
            })
        } else {
            vec![fill_part(
                0,
                &mut values,
                &mut flags,
                &mut at_col,
                &mut len_col,
                any_custom_fmt.then_some(fmt_col.as_mut_slice()),
            )]
        };
        drop(busy);

        let mut resolved_parts = Vec::with_capacity(parts.len());
        let mut total_coords_len = 0usize;
        for p in parts {
            let p = p?;
            total_coords_len += p.0.len();
            resolved_parts.push(p);
        }
        let mut all_coords = Vec::with_capacity(total_coords_len);
        let mut all_strings = Vec::new();
        let mut all_picklists = Vec::new();
        for (part_idx, (p_coords, p_strings, p_picklists)) in resolved_parts.into_iter().enumerate() {
            let coord_offset = all_coords.len();
            if coord_offset > 0 && !p_coords.is_empty() {
                let c_start = part_idx * per;
                let c_end = ((part_idx + 1) * per).min(out_total);
                for slot in &mut at_col[c_start..c_end] {
                    if *slot != u32::MAX {
                        *slot = u32::try_from(*slot as usize + coord_offset).unwrap_or(u32::MAX);
                    }
                }
            }
            all_coords.extend(p_coords);
            all_strings.extend(p_strings);
            all_picklists.extend(p_picklists);
        }
        let mut cells = Cells::from_indexed(
            values,
            flags,
            all_coords,
            at_col,
            len_col,
            fmt_col,
            formats_vec,
            all_strings,
            all_picklists,
        );
        cells.shrink();
        Ok(Some(cells))
    }

    pub(super) fn cell_result(&mut self, coords: &[Mem]) -> Result<CellResult> {
        // (As it is: see `cell_unmasked`.)
        let coords = &coords[..self.dims.len().min(coords.len())];
        let v = self.cell_unmasked(coords)?;
        let calc = coords.iter().filter_map(|m| match m.id {
            MId::Calc(c) => Some(c),
            _ => None,
        });
        let calc_format =
            calc.clone().reduce(|a, b| self.outer_calc(a, b)).and_then(|c| self.calcs[c as usize].format.clone());
        let calculated = calc.count() > 0;
        let element_coords: Option<Vec<ElementId>> = (!calculated).then(|| {
            coords
                .iter()
                .map(|m| match m.id {
                    MId::Element(e) => e,
                    MId::Calc(_) => 0,
                })
                .collect()
        });
        let mut string_cell = false;
        let mut consolidated = false;
        if let Some(ids) = &element_coords {
            string_cell = crate::Cube::is_text(&self.dims, ids);
            consolidated = self.dims.iter().zip(ids).any(|(d, &e)| !d.element_type(e).is_leaf());
        }
        let format_string: Arc<str> = calc_format.map_or_else(|| Arc::from("0.00"), |f| Arc::from(f.as_str()));
        let (value, is_null) = match v {
            V::Str(s) => (CellValue::String(s), false),
            V::Empty if string_cell => (CellValue::String(String::new()), false),
            V::Empty => (CellValue::Number(0.0), true),
            V::Bool(b) => (CellValue::Number(f64::from(u8::from(b))), false),
            other => (CellValue::Number(Self::num(&other)), false),
        };
        let (calculates, undefvals) = match self.rules_kind {
            Some(kind) => kind,
            None => {
                let rules = self.cube.and_then(|c| self.model.compiled_rules(c));
                let kind = (rules.is_some(), rules.is_some_and(|c| c.as_ref().as_ref().is_ok_and(|c| c.undefvals)));
                self.rules_kind = Some(kind);
                kind
            }
        };
        let rule_derived = match (&element_coords, self.cube) {
            (Some(ids), Some(cube)) if calculates && (self.opts.cell_flags || undefvals) => {
                self.model.rule_applies(cube, ids)?
            }
            _ => false,
        };
        let is_null = is_null && !(rule_derived && undefvals);
        let picklist = match (&element_coords, self.cube) {
            (Some(ids), Some(cube)) if self.opts.cell_flags && crate::picklist::has_sources(self.model, cube) => {
                crate::picklist::picklist(self.model, cube, ids, self.filter)
            }
            _ => None,
        };
        Ok(CellResult {
            value,
            is_null,
            coords: element_coords.map(Coords::from),
            consolidated: consolidated && !string_cell,
            calculated,
            rule_derived,
            picklist: picklist.map(Box::new),
            format_string,
            hidden: false,
            restricted: false,
            annotated: false,
        })
    }

    pub(super) fn axis_result(&self, set: &[Tuple]) -> AxisResult {
        let width = set.first().map_or(0, |t| t.len());
        let hierarchies: Vec<(Arc<Dimension>, String)> = set
            .first()
            .map(|t| {
                t.iter()
                    .map(|m| (self.hiers[m.h as usize].dim.clone(), self.hiers[m.h as usize].hier.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let mut places = vec![Place { member: 0, info: 0, above: 0 }; width * set.len()];
        // Which member is where: each looked up once (a member on an axis
        // of a crossjoin repeats, often in the next row).
        let mut members: Vec<AxisMember> = Vec::new();
        let mut known: rustc_hash::FxHashMap<Mem, u32> = Default::default();
        // Edge weights by parent, each parent's children indexed once: a
        // parent with thousands of children is asked for by every one of
        // them.
        let mut weights = AxisWeights::default();
        let hierarchy_names: Vec<Arc<str>> = self.hiers.iter().map(|h| Arc::from(h.hier.as_str())).collect();
        let (mut text, mut path) = (String::new(), Vec::new());
        for (row, t) in set.iter().enumerate() {
            for (col, m) in t.iter().enumerate() {
                let member = if row > 0 && set[row - 1][col] == *m {
                    places[(row - 1) * width + col].member
                } else {
                    *known.entry(*m).or_insert_with(|| {
                        members.push(self.axis_member(*m, &hierarchy_names, &mut weights, &mut text, &mut path));
                        members.len() as u32 - 1
                    })
                };
                places[row * width + col].member = member;
            }
        }
        // DisplayInfo per tuple position, computed over each hierarchy's
        // member sequence (and in reverse for DisplayInfoAbove). Like the
        // reference server, inner columns are computed within each run of
        // identical outer members, and consecutive repeats of a member
        // count once.
        let (mut uniq, mut map): (Vec<Mem>, Vec<u32>) = (Vec::new(), Vec::new());
        for col in 0..width {
            let mut start = 0;
            while start < set.len() {
                let mut end = start + 1;
                while end < set.len() && set[end][..col] == set[start][..col] {
                    end += 1;
                }
                uniq.clear();
                map.clear();
                for row in &set[start..end] {
                    if uniq.last() != Some(&row[col]) {
                        uniq.push(row[col]);
                    }
                    map.push(uniq.len() as u32 - 1);
                }
                let fwd = self.display_info(&uniq);
                uniq.reverse();
                let rev = self.display_info(&uniq);
                for (row, at) in (start..end).zip(&map) {
                    let place = &mut places[row * width + col];
                    // (Flags of 19 bits.)
                    place.info = fwd[*at as usize] as u32;
                    place.above = rev[rev.len() - 1 - *at as usize] as u32;
                }
                start = end;
            }
        }
        AxisResult { hierarchies, tuples: Tuples::of(members, places, width, set.len()) }
    }

    /// A member as an axis reports it.
    fn axis_member(
        &self,
        m: Mem,
        hierarchy_names: &[Arc<str>],
        weights: &mut AxisWeights,
        text: &mut String,
        path: &mut Vec<ElementId>,
    ) -> AxisMember {
        let hi = &self.hiers[m.h as usize];
        let h = self.h(m.h);
        let (element, ordinal, weight) = match m.id {
            MId::Element(e) => {
                let tables = h.member_tables();
                let parent = if m.via != NO_VIA { Some(m.via) } else { tables.parent(e) };
                let w = parent
                    .and_then(|p| {
                        // (The first edge to a child counts, as a search in order finds it.)
                        let by_child = weights.entry((m.h, p)).or_insert_with(|| {
                            let mut by_child = rustc_hash::FxHashMap::default();
                            for (c, w) in h.children(p) {
                                by_child.entry(*c).or_insert(*w);
                            }
                            by_child
                        });
                        by_child.get(&e).copied()
                    })
                    .unwrap_or(0.0);
                (Some(e), tables.ordinal(e) as i64, w)
            }
            MId::Calc(c) => {
                let before = self.calcs[..c as usize].iter().filter(|x| x.h == m.h && x.meet.is_none()).count();
                // The reference server numbers calculated members from 2 x cardinality + 1.
                (None, 2 * h.len() as i64 + before as i64 + 1, 0.0)
            }
        };
        // (An element's names are copied once each, from where they are
        // kept and from a string kept for the whole axis.)
        let (name, unique_name): (Arc<str>, Arc<str>) = match m.id {
            MId::Element(e) if m.via == NO_VIA => {
                text.clear();
                Self::push_unique_name_of(text, path, &hi.dim, h, e, None);
                (hi.dim.element_name(e).into(), text.as_str().into())
            }
            _ => (self.member_name(m).into(), self.unique_name(m).into()),
        };
        AxisMember {
            dimension: hi.dim.clone(),
            hierarchy: hierarchy_names[m.h as usize].clone(),
            element,
            name,
            unique_name,
            ordinal,
            weight,
            attributes_only: None,
        }
    }

    /// The reference server `DisplayInfo` flags for a sequence of members of one hierarchy:
    /// low byte = number of ancestors shown earlier, second byte = depth
    /// below the outermost of them, 0x10000 = next member is a descendant,
    /// 0x20000 = previous member is a different member with the same parent,
    /// 0x40000 = parent shown above and a later sibling follows in its block.
    pub(super) fn display_info(&self, seq: &[Mem]) -> Vec<i64> {
        let mut out = Vec::with_capacity(seq.len());
        let mut stack: Vec<Mem> = Vec::new();
        // Each member's parent, asked for by the member itself and by its
        // neighbours: looked up once.
        let parents: Vec<Option<Mem>> = seq.iter().map(|m| self.parent(*m)).collect();
        for (i, &m) in seq.iter().enumerate() {
            stack.retain(|a| self.is_ancestor(*a, m));
            let mut flags: i64 = 0;
            if let Some(&outer) = stack.first() {
                let depth = self.mdepth(m).saturating_sub(self.mdepth(outer)) as i64;
                flags |= (stack.len() as i64 & 0xff) | ((depth & 0xff) << 8);
            }
            if let Some(&next) = seq.get(i + 1) {
                if self.is_ancestor(m, next) {
                    flags |= 0x10000;
                }
            }
            let parent = parents[i];
            if i > 0 {
                let prev = seq[i - 1];
                if prev != m && parent.is_some() && parents[i - 1] == parent {
                    flags |= 0x20000;
                }
            }
            if let Some(p) = parent {
                if stack.contains(&p) {
                    for (&later, later_parent) in seq[i + 1..].iter().zip(&parents[i + 1..]) {
                        // (A child of `p` is under it: no walk up needed.)
                        if *later_parent != Some(p) && !self.is_ancestor(p, later) {
                            break;
                        }
                        if *later_parent == Some(p) && later != m {
                            flags |= 0x40000;
                            break;
                        }
                    }
                }
            }
            out.push(flags);
            stack.push(m);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The coordinates of a grid, made in stretches of any length, are the
    /// ones each cell's tuples give.
    #[test]
    fn coordinates_in_stretches() {
        let base: Vec<ElementId> = vec![7, 8, 9, 10];
        let axis = |positions: &[usize], len: usize| -> AxisSets {
            let mut sets = AxisSets::default();
            for t in 0..len {
                sets.pairs.extend(positions.iter().map(|p| (*p as u32, (100 * p + t) as ElementId)));
                sets.end_tuple().unwrap();
            }
            sets
        };
        for sets in [
            vec![],
            vec![axis(&[1, 3], 5)],
            vec![axis(&[2], 1), axis(&[0], 6)],
            vec![axis(&[1], 5), axis(&[3], 3)],
            vec![axis(&[2], 4), axis(&[0, 3], 9)],
            vec![axis(&[3], 3), axis(&[1], 4), axis(&[0], 5)],
            vec![axis(&[], 1), axis(&[2], 3)],
        ] {
            let total: usize = sets.iter().map(AxisSets::len).product();
            let mut expect = Vec::new();
            for cell in 0..total {
                let (mut ids, mut rest) = (base.clone(), cell);
                for a in &sets {
                    a.tuple(rest % a.len()).iter().for_each(|&(p, e)| ids[p as usize] = e);
                    rest /= a.len();
                }
                expect.extend(ids);
            }
            for batch in 1..=total {
                let (mut made, mut coordinates) = (Vec::new(), Coordinates::new(&base, &sets));
                let mut done = 0;
                while done < total {
                    let count = batch.min(total - done);
                    coordinates.add(count, &mut made);
                    done += count;
                }
                assert_eq!(made, expect, "{} axes, {batch} at a time", sets.len());
            }
        }
    }
}
