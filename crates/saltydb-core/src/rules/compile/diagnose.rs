//! What a rule text says about itself without being evaluated: its errors
//! and warnings, the areas it calculates, and each statement described.

use super::*;

/// Errors of a rule text (the rule check action); empty when it compiles.
pub fn check(text: &str, model: &Model, cube: &Cube) -> Vec<RuleError> {
    match compile(text, model, cube) {
        Ok(_) => Vec::new(),
        Err(e) => vec![e],
    }
}

/// An area whose cells a cube's rules calculate whatever the cell.
pub struct CalculatedArea {
    /// Its cells of text (otherwise its leaf cells of numbers).
    pub strings: bool,
    /// Positions and elements of the default hierarchies or leaves.
    pub area: Vec<(usize, Vec<ElementId>)>,
}

/// The areas of statements that give every cell of theirs a value: that
/// neither `STET` nor `CONTINUE`, and that no statement before them leaves a
/// cell of theirs stored.
pub fn calculated_areas(text: &str, model: &Model, cube: &Cube) -> Vec<CalculatedArea> {
    let Ok(c) = compile(text, model, cube) else { return Vec::new() };
    let Ok(dims) = model.cube_dimensions(cube) else { return Vec::new() };
    fn stets(e: &CExpr) -> bool {
        match e {
            CExpr::Stet => true,
            CExpr::Continue | CExpr::Num(_) | CExpr::Str(_) => false,
            CExpr::Cell(..) | CExpr::DimElem(_) | CExpr::ConsolidateChildren(_) => false,
            CExpr::Neg(a) | CExpr::Not(a) | CExpr::PerElement(_, _, a) => stets(a),
            CExpr::Bin(_, a, b) => stets(a) || stets(b),
            CExpr::Db(cube, args) => stets(cube) || args.iter().any(stets),
            CExpr::Call(_, args) | CExpr::Consolidated(_, args) => args.iter().any(stets),
        }
    }
    let overlap = |a: &CStmt, b: &CStmt| {
        a.area.iter().all(|(p, x)| {
            b.area.iter().filter(|(q, _)| q == p).all(|(_, y)| x.iter().any(|id| y.binary_search(id).is_ok()))
        })
    };
    let mut out = Vec::new();
    for (strings, kind) in [(false, CellKind::Numeric), (true, CellKind::String)] {
        for (i, s) in c.statements.iter().enumerate() {
            if s.passes || !qualifier_applies(&s.qualifier, kind) {
                continue;
            }
            // (A statement for another kind of cell is passed over: it
            // leaves no cell of this kind stored.)
            let left = |t: &CStmt| qualifier_applies(&t.qualifier, kind) && stets(&t.expr);
            if c.statements[..i].iter().any(|t| left(t) && overlap(t, s)) {
                continue;
            }
            let of_kind = |p: usize, id: ElementId| match strings {
                true => lookup(&dims[p], dims[p].element_name(id)) == Some(id),
                false => leaf_number(&dims, p, id),
            };
            let area: Vec<(usize, Vec<ElementId>)> = s
                .area
                .iter()
                .map(|(p, ids)| (*p, ids.iter().copied().filter(|id| of_kind(*p, *id)).collect()))
                .collect();
            if area.iter().all(|(_, ids)| !ids.is_empty()) {
                out.push(CalculatedArea { strings, area });
            }
        }
    }
    out
}

/// Statements that compile but are likely programmed wrong (for a port's
/// report): a leaf statement that reads a dimension only through a fixed
/// total of it (`DB(.., 'All Currency', ..)` with no `!Currency`) gives the
/// same value at every leaf of that dimension in its area, so totals over
/// the dimension count it once per leaf. The reference server shows it once
/// where feeders reach only one of those leaves; here the statement is
/// taken as written. Likewise a leaf statement that is not zero where the
/// cells it reads are empty (`1 - ['x']`) adds that value for every leaf
/// of a total. Empty when the rules do not compile.
pub fn warnings(text: &str, model: &Model, cube: &Cube) -> Vec<RuleError> {
    let Ok(compiled) = compile(text, model, cube) else { return Vec::new() };
    let Ok(dims) = model.cube_dimensions(cube) else { return Vec::new() };
    let own = NameKey::new(cube.name());
    // Per position: whether the value can change along it, and a total of
    // it the expression reads at a fixed element.
    fn visit(
        e: &CExpr,
        own: &NameKey,
        dims: &[Arc<Dimension>],
        depends: &mut [bool],
        totals: &mut [Option<ElementId>],
    ) {
        let total = |p: usize, id: ElementId, totals: &mut [Option<ElementId>]| {
            if dims[p].element_type(id) == ElementType::Consolidated {
                totals[p].get_or_insert(id);
            }
        };
        match e {
            CExpr::DimElem(p) | CExpr::PerElement(_, p, _) => depends[*p] = true,
            CExpr::Cell(subst, _) => {
                for (p, d) in depends.iter_mut().enumerate() {
                    match subst.iter().find(|(q, _)| *q == p) {
                        Some((_, id)) => total(p, *id, totals),
                        None => *d = true,
                    }
                }
            }
            CExpr::Db(c, args) => {
                let same = matches!(&**c, CExpr::Str(n) if NameKey::new(n) == *own) && args.len() == dims.len();
                for (i, a) in args.iter().enumerate() {
                    match a {
                        CExpr::Str(name) if same => match lookup(&dims[i], name) {
                            Some(id) => total(i, id, totals),
                            None => depends[i] = true,
                        },
                        _ => visit(a, own, dims, depends, totals),
                    }
                }
                visit(c, own, dims, depends, totals);
            }
            CExpr::Neg(x) | CExpr::Not(x) => visit(x, own, dims, depends, totals),
            CExpr::Bin(_, a, b) => {
                visit(a, own, dims, depends, totals);
                visit(b, own, dims, depends, totals);
            }
            CExpr::Call(_, args) | CExpr::Consolidated(_, args) => {
                args.iter().for_each(|a| visit(a, own, dims, depends, totals))
            }
            CExpr::ConsolidateChildren(ps) => ps.iter().for_each(|p| depends[*p] = true),
            CExpr::Num(_) | CExpr::Str(_) | CExpr::Stet | CExpr::Continue => {}
        }
    }
    // The value where every cell the expression reads is empty, when it
    // does not depend on the elements of the cell.
    fn at_empty(e: &CExpr) -> Option<f64> {
        Some(match e {
            CExpr::Num(n) => *n,
            CExpr::Cell(..) | CExpr::Db(..) => 0.0,
            CExpr::Neg(x) => -at_empty(x)?,
            CExpr::Not(x) => f64::from(u8::from(at_empty(x)? == 0.0)),
            CExpr::Call(f, args) if f == "IF" && args.len() == 3 => {
                if at_empty(&args[0])? != 0.0 {
                    at_empty(&args[1])?
                } else {
                    at_empty(&args[2])?
                }
            }
            CExpr::Bin(op, a, b) => {
                let (l, r) = (at_empty(a)?, at_empty(b)?);
                let b = |x: bool| f64::from(u8::from(x));
                match op {
                    Op::Add => l + r,
                    Op::Sub => l - r,
                    Op::Mul => l * r,
                    Op::SafeDiv => {
                        if r == 0.0 {
                            0.0
                        } else {
                            l / r
                        }
                    }
                    Op::Div if r != 0.0 => l / r,
                    Op::Eq => b(l == r),
                    Op::Ne => b(l != r),
                    Op::Lt => b(l < r),
                    Op::Gt => b(l > r),
                    Op::Le => b(l <= r),
                    Op::Ge => b(l >= r),
                    Op::And => b(l != 0.0 && r != 0.0),
                    Op::Or => b(l != 0.0 || r != 0.0),
                    _ => return None,
                }
            }
            _ => return None,
        })
    }
    let mut out = Vec::new();
    for s in compiled.statements.iter().filter(|s| matches!(s.qualifier, Qualifier::Leaf | Qualifier::Any)) {
        if let Some(v) = at_empty(&s.expr).filter(|v| *v != 0.0 && v.is_finite()) {
            out.push(RuleError {
                line: s.line,
                message: format!(
                    "gives {v} where every cell it reads is empty, so totals over its area add {v} for each of their leaves                      (the reference server counts only the leaves its feeders reach). Give 0 when the cells it reads are empty, or calculate the total with a C: statement"
                ),
            });
        }
        let mut depends = vec![false; dims.len()];
        let mut totals = vec![None; dims.len()];
        visit(&s.expr, &own, &dims, &mut depends, &mut totals);
        for (p, id) in totals.iter().enumerate().filter_map(|(p, t)| t.map(|id| (p, id))) {
            if depends[p] {
                continue;
            }
            // A statement for one leaf of the dimension gives it once.
            let leaves: usize = match s.area.iter().find(|(q, _)| *q == p) {
                Some((_, ids)) => ids.iter().map(|i| dims[p].leaf_weights(*i).len()).sum(),
                None => dims[p].default_hierarchy().map_or(0, |h| {
                    (0..h.len())
                        .filter_map(|i| h.member_at(i))
                        .filter(|e| dims[p].element_type(*e).is_leaf())
                        .collect::<FxHashSet<_>>()
                        .len()
                }),
            };
            if leaves <= 1 {
                continue;
            }
            let (dim, total) = (dims[p].name(), dims[p].element_name(id));
            out.push(RuleError {
                line: s.line,
                message: format!(
                    "reads '{total}' of {dim} without !{dim}: the same value at each of {leaves} leaves of {dim}, so totals over {dim} count it {leaves} times \
                     (the reference server counts only the leaves its feeders reach). Calculate the total with a C: statement, or read !{dim}"
                ),
            });
        }
    }
    out
}

/// How consolidations over a leaf statement's cells are answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sparsity {
    /// From the consolidations of the cells it reads: no leaf is visited.
    ClosedForm,
    /// Always zero.
    Empty,
    /// Where the cell itself is stored (`STET`).
    Stored,
    /// Where the cells it reads are non-zero.
    Sources,
    /// Where a condition over dimension elements holds.
    Elements,
    /// Unknown: every leaf of its area (within the time budget).
    Dense,
}

/// A leaf statement as the engine treats it (diagnostics).
#[derive(Debug, Clone, PartialEq)]
pub struct StatementInfo {
    /// 1-based line of the statement in the rule text.
    pub line: usize,
    pub sparsity: Sparsity,
    /// Whether its leaves are evaluated by kernels (in parallel, against
    /// one view of the cells) when they have to be visited.
    pub kernel: bool,
    /// Whether it reads its own cube through `DB` (values of such
    /// statements are computed again after writes; their candidate cells
    /// are still brought up to date).
    pub reads_own_cube: bool,
}

/// The leaf statements of compiled rules, as the engine treats them: how
/// their consolidations are answered and how their leaves are evaluated.
pub fn describe(cube: &Cube, compiled: &Compiled) -> Vec<StatementInfo> {
    fn sparsity(s: &Support) -> Sparsity {
        match s {
            Support::Empty => Sparsity::Empty,
            Support::All => Sparsity::Dense,
            Support::Stored => Sparsity::Stored,
            Support::Gen(_) => Sparsity::Sources,
            Support::Pred { .. } => Sparsity::Elements,
            // The most selective part bounds the statement.
            Support::Inter(parts) => {
                let of: Vec<Sparsity> = parts.iter().map(sparsity).collect();
                [Sparsity::Empty, Sparsity::Stored, Sparsity::Sources, Sparsity::Elements]
                    .into_iter()
                    .find(|k| of.contains(k))
                    .unwrap_or(Sparsity::Dense)
            }
        }
    }
    // What `Kernel::expr` evaluates (the own-cube `DB` references by their
    // shape; the elements they name are only known per cell).
    fn kernel(e: &CExpr, cube: &Cube, own: &mut bool) -> bool {
        match e {
            CExpr::Num(_) | CExpr::Cell(..) | CExpr::PerElement(..) | CExpr::ConsolidateChildren(_) => true,
            CExpr::Neg(x) | CExpr::Not(x) => kernel(x, cube, own),
            CExpr::Bin(op, a, b) => {
                !matches!(op, Op::Concat | Op::SEq | Op::SNe | Op::SLt | Op::SGt | Op::SLe | Op::SGe)
                    && kernel(a, cube, own)
                    && kernel(b, cube, own)
            }
            CExpr::Call(f, args) if f == "IF" && args.len() == 3 => args.iter().all(|a| kernel(a, cube, own)),
            CExpr::Call(f, args) => {
                crate::scalar::signature(f.as_str()).is_some_and(|(takes, gives)| {
                    gives == crate::scalar::Returns::Num
                        && args.len() <= takes.len().min(2)
                        && takes.iter().all(|t| *t == crate::scalar::Returns::Num)
                }) && args.iter().all(|a| kernel(a, cube, own))
            }
            CExpr::Db(c, args) => {
                let CExpr::Str(n) = &**c else { return false };
                *own |= NameKey::new(n) == NameKey::new(cube.name());
                fn arg(a: &CExpr, cube: &Cube, own: &mut bool) -> bool {
                    match a {
                        CExpr::DimElem(_) | CExpr::Str(_) | CExpr::PerElement(..) => true,
                        CExpr::Call(f, xs) if f == "IF" && xs.len() == 3 => {
                            kernel(&xs[0], cube, own) && arg(&xs[1], cube, own) && arg(&xs[2], cube, own)
                        }
                        _ => false,
                    }
                }
                args.iter().all(|a| arg(a, cube, own))
            }
            _ => false,
        }
    }
    compiled
        .statements
        .iter()
        .filter(|s| matches!(s.qualifier, Qualifier::Any | Qualifier::Leaf))
        .map(|s| {
            let mut reads_own_cube = false;
            // (`STET` as the statement's result, see `Kernel::statement`.)
            fn statement(e: &CExpr, cube: &Cube, own: &mut bool) -> bool {
                match e {
                    CExpr::Stet | CExpr::Continue => true,
                    CExpr::Call(f, args) if f == "IF" && args.len() == 3 => {
                        kernel(&args[0], cube, own) && statement(&args[1], cube, own) && statement(&args[2], cube, own)
                    }
                    _ => kernel(e, cube, own),
                }
            }
            let kernel = statement(&s.expr, cube, &mut reads_own_cube);
            StatementInfo {
                line: s.line,
                sparsity: if s.linear.is_some() { Sparsity::ClosedForm } else { sparsity(&s.support) },
                kernel,
                reads_own_cube,
            }
        })
        .collect()
}
