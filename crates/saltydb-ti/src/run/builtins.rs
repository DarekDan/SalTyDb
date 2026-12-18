//! The built-in functions of the process language: what each call does.

use super::*;

/// (Attribute values per language are not kept: a deliberate deviation.)
const NO_LANGUAGES: &str = "Attribute values per language are not supported: nothing was written";

impl<'db> Run<'db, '_> {
    pub(super) fn call(&mut self, f: &mut Frame<'_>, func: Func, args: &[Expr]) -> Flow<Val> {
        let spec = functions::spec(func);
        if spec.op == Builtin::ExecuteProcess {
            return self.execute_process(f, args);
        }
        if spec.op == Builtin::RunProcess {
            return self.run_process(f, args);
        }
        let a = self.args(f, args)?;
        if spec.op == Builtin::Pure {
            // The arguments move into the call: no copies of their text.
            let vals: smallvec::SmallVec<[saltydb_core::scalar::Scalar; 6]> = a
                .into_iter()
                .map(|v| match v {
                    Val::Num(x) => saltydb_core::scalar::Scalar::Num(x),
                    Val::Str(x) => saltydb_core::scalar::Scalar::Str(x),
                })
                .collect();
            // (No number at all in a process; a rule's is 0, see scalar.rs.)
            if spec.name.eq_ignore_ascii_case("UNDEF") {
                return Ok(Val::Num(f64::NAN));
            }
            if spec.name.eq_ignore_ascii_case("NUMBR") {
                let text = vals.first().map(saltydb_core::scalar::Scalar::text).unwrap_or_default();
                return match saltydb_core::scalar::numbr(&text) {
                    x if x.is_finite() => Ok(Val::Num(x)),
                    _ => minor(format!("Cannot convert string \"{text}\" to a real number")),
                };
            }
            return Ok(match saltydb_core::scalar::call(spec.name, &vals) {
                Some(saltydb_core::scalar::Scalar::Num(x)) => Val::Num(x),
                Some(saltydb_core::scalar::Scalar::Str(x)) => super::text_within_limit(x)?,
                None => Val::Num(0.0),
            });
        }
        match self.builtin(f, spec, a) {
            Err(Signal::Minor(msg)) if functions::aborts(spec.op) => Err(Signal::Fatal(msg)),
            done => done,
        }
    }

    fn builtin(&mut self, f: &mut Frame<'_>, spec: &functions::Spec, a: Args) -> Flow<Val> {
        let s = |i: usize| a.get(i).map(Val::text).unwrap_or_default();
        let n = |i: usize| a.get(i).map_or(0.0, Val::num);
        let void = Ok(Val::Num(0.0));
        // Batched changes stay in their procedure: dimension changes in Prolog
        // and Metadata (applied when it ends), cell changes outside Metadata.
        // The reference server silently ignores both in the wrong procedure;
        // here they are errors (use the Direct functions to change dimensions
        // in Data).
        if functions::is_deferred_metadata(spec.op) && f.procedure == Procedure::Data {
            return minor("Dimension changes are batched in Prolog and Metadata; use the Direct function in Data");
        }
        if functions::is_cell_write(spec.op) && f.procedure == Procedure::Metadata {
            return minor("Cell changes are not allowed in Metadata; write cells in Prolog, Data or Epilog");
        }
        if functions::is_deferred_metadata(spec.op) && !matches!(f.procedure, Procedure::Prolog | Procedure::Metadata) {
            // Epilog, like the reference server: additions are silently
            // ignored, removals fail.
            return match spec.op {
                Builtin::DimensionElementInsert | Builtin::DimensionElementComponentAdd => void,
                _ => minor("Operation available only in Prolog or Metadata contexts"),
            };
        }
        match spec.op {
            Builtin::Pure => unreachable!("handled above"),
            Builtin::ProcessQuit => Err(Signal::Quit),
            Builtin::ProcessBreak => Err(Signal::Break),
            Builtin::ProcessError => Err(Signal::Error),
            Builtin::ProcessRollback => Err(Signal::Rollback),
            Builtin::ItemReject => Err(Signal::Reject(s(0))),
            Builtin::ItemSkip => Err(Signal::Skip),
            Builtin::ExecuteProcess | Builtin::RunProcess => unreachable!("handled above"),
            // (Ends the run as ProcessQuit does.)
            Builtin::ChoreQuit => Err(Signal::Quit),
            Builtin::ProcessExists => Ok(Val::Num(f64::from(u8::from(self.model().process(&s(0)).is_ok())))),
            // (As on the reference server, which aborts the process.)
            Builtin::DisableBulkLoadMode if f.procedure != Procedure::Epilog => {
                Err(Signal::Fatal(" DisableBulkLoadMode can only be called on the Epilog tab".into()))
            }
            Builtin::EnableBulkLoadMode
            | Builtin::DisableBulkLoadMode
            | Builtin::BatchUpdateStart
            | Builtin::BatchUpdateFinish
            | Builtin::LockOn
            | Builtin::LockOff
            | Builtin::AllowExternalRequests
            | Builtin::SubsetFormatStyleSet => void,
            // (How a subset is shown is kept by none: it must be there.)
            Builtin::SubsetAliasSet | Builtin::SubsetExpandAboveSet | Builtin::HierarchySubsetAliasSet => {
                let by_hier = spec.op == Builtin::HierarchySubsetAliasSet;
                let (hier, name) = if by_hier { (s(1), s(2)) } else { (String::new(), s(1)) };
                let model = self.model();
                let (d, h) = hierarchy_of(&model, &s(0), &hier).map_err(Signal::Minor)?;
                h.subset(&name).ok_or_else(|| Signal::Minor(no_subset(&name, d, h)))?;
                void
            }
            Builtin::ExecuteCommand => self.execute_command(&f.process.name, &s(0), n(1) != 0.0),
            Builtin::Sleep => {
                std::thread::sleep(std::time::Duration::from_millis(n(0).clamp(0.0, 60_000.0) as u64));
                void
            }
            Builtin::NumericGlobalVariable
            | Builtin::StringGlobalVariable
            | Builtin::NumericSessionVariable
            | Builtin::StringSessionVariable => void,
            Builtin::AsciiOutput | Builtin::TextOutput => {
                use std::io::Write;
                let file: std::borrow::Cow<'_, str> = match a.first() {
                    Some(Val::Str(s)) => std::borrow::Cow::Borrowed(s.as_str()),
                    Some(v) => std::borrow::Cow::Owned(v.text()),
                    None => std::borrow::Cow::Borrowed(""),
                };
                let delim = f.var_text("DatasourceASCIIDelimiter");
                let quote = f.var_text("DatasourceASCIIQuoteCharacter");
                let sep = if delim.is_empty() { "," } else { &delim };
                let w = self.file_writer(f, &file)?;
                let write_res: std::io::Result<()> = (|| {
                    for (idx, v) in a[1..].iter().enumerate() {
                        if idx > 0 {
                            w.write_all(sep.as_bytes())?;
                        }
                        w.write_all(quote.as_bytes())?;
                        match v {
                            Val::Str(s) => w.write_all(s.as_bytes())?,
                            Val::Num(x) => w.write_all(format_number(*x).as_bytes())?,
                        }
                        w.write_all(quote.as_bytes())?;
                    }
                    w.write_all(b"\r\n")
                })();
                write_res.map_err(|e| Signal::Minor(e.to_string()))?;
                void
            }
            Builtin::LogOutput => {
                tracing::info!(target: "saltydb_ti::output", process = %f.process.name, level = %s(0), "{}", s(1));
                void
            }
            Builtin::AsciiDelete => {
                let name = s(0);
                let p = self.path(&name)?;
                f.files.remove(&p);
                f.file_paths.retain(|_, cached| *cached != p);
                let _ = std::fs::remove_file(p);
                void
            }
            Builtin::SetOutputCharacterSet | Builtin::SetOutputEscapeDoubleQuote => void,
            // }CubeProperties LOGGING: YES or NO (the transaction log).
            Builtin::CubeSetLogChanges => {
                let model = self.model();
                model.cube(&s(0)).map_err(|_| Signal::Minor(format!("Cube \"{}\" Not Found", s(0))))?;
                let Some(coords) = cube_property_cell(&model, &s(0), "LOGGING") else { return void };
                let value = CellValue::String(if n(1) != 0.0 { "YES" } else { "NO" }.into());
                self.tx
                    .execute(vec![Op::WriteCells {
                        cube: saltydb_core::security::CUBE_PROPERTIES.into(),
                        cells: vec![CellWrite { coords, value }],
                    }])
                    .map_err(|e| Signal::Minor(e.to_string()))?;
                void
            }
            Builtin::FileExists if s(0).trim().is_empty() => void,
            Builtin::FileExists => Ok(Val::Num(f64::from(u8::from(self.path(&s(0))?.exists())))),
            Builtin::NumberToString => {
                let x = n(0);
                if !x.is_finite() {
                    return minor("Invalid real number \"nullptr\" ");
                }
                Ok(Val::Str(number_to_string(x)))
            }
            Builtin::NumberToStringEx => {
                let x = n(0);
                if !x.is_finite() {
                    return minor("Invalid real number \"nullptr\" ");
                }
                match s(1) {
                    // (No format writes nothing.)
                    none if none.is_empty() => Ok(Val::Str(none)),
                    format => Ok(Val::Str(saltydb_core::mdx::format::format_in_process(x, &format, &s(2), &s(3)))),
                }
            }
            // (No text is 0.)
            Builtin::StringToNumber if s(0).trim().is_empty() => void,
            Builtin::StringToNumber => match number_in(&s(0)) {
                Some(x) => Ok(Val::Num(x)),
                None => minor(format!("Cannot convert string \"{}\" to a real number", s(0))),
            },
            Builtin::StringToNumberEx => {
                let (dec, thou) = (s(1), s(2));
                let mut t = s(0);
                if !thou.is_empty() {
                    t = t.replace(&thou, "");
                }
                if !dec.is_empty() && dec != "." {
                    t = t.replace(&dec, ".");
                }
                match t.trim() {
                    "" => void,
                    number => number
                        .parse()
                        .map(Val::Num)
                        .map_err(|_| Signal::Minor(format!("Cannot convert string \"{}\" to a real number", s(0)))),
                }
            }
            Builtin::Expand => expand(&s(0), f).map(Val::Str),
            Builtin::Rand => Ok(Val::Num(rand_unit())),
            Builtin::Now => Ok(Val::Num(serial_now())),
            Builtin::Today => Ok(Val::Str(date_string(serial_now().floor(), n(0) != 0.0))),
            Builtin::Date => Ok(Val::Str(date_string(n(0).floor(), n(1) != 0.0))),
            Builtin::Dayno => Ok(Val::Num(saltydb_core::scalar::day_number(&s(0)))),
            Builtin::Timst => Ok(Val::Str(timst(saltydb_core::scalar::windowed(n(0), n(2)), &s(1)))),
            Builtin::Timvl => {
                Ok(Val::Num(saltydb_core::scalar::timvl(saltydb_core::scalar::windowed(n(0), n(2)), &s(1))))
            }
            Builtin::SetOdbcUnicode => void,
            Builtin::UndefinedCellValue => void,
            Builtin::IsUndefinedCellValue => Ok(Val::Num(f64::from(u8::from(n(0) == 0.0 || !n(0).is_finite())))),
            Builtin::CubeSetIsVirtual => {
                self.model().cube(&s(0)).map_err(|_| Signal::Minor(format!("Cube \"{}\" Not Found", s(0))))?;
                void
            }
            Builtin::HierarchyHasOrphanedLeaves => {
                let model = self.meta(f);
                let orphans = hierarchy_of(&model, &s(0), &s(1))
                    .is_ok_and(|(d, h)| h.members().any(|e| d.element_type(e).is_leaf() && h.parents(e).is_empty()));
                Ok(Val::Num(f64::from(u8::from(orphans))))
            }
            Builtin::PublishView => self.publish_view(f, &s(0), &s(1), n(2) != 0.0, n(3) != 0.0),
            Builtin::PublishSubset => self.publish_subset(f, &s(0), &s(1), n(2) != 0.0),
            // The components of a 'yy-mm-dd' / 'yyyy-mm-dd' date, as written.
            Builtin::Day | Builtin::Month | Builtin::Year => {
                let parts: Vec<f64> = s(0).split(['-', '/']).map(|p| p.trim().parse().unwrap_or(0.0)).collect();
                let i = match spec.op {
                    Builtin::Year => 0,
                    Builtin::Month => 1,
                    _ => 2,
                };
                Ok(Val::Num(parts.get(i).copied().unwrap_or(0.0)))
            }
            Builtin::FormatDate if a.len() > 2 => {
                let fmt = self.formatters.get(n(2).max(0.0) as usize).cloned().unwrap_or_default();
                Ok(Val::Str(fmt.format(n(0), &s(1))))
            }
            Builtin::FormatDate => Ok(Val::Str(format_date(n(0), &s(1)))),
            Builtin::ParseDate if a.len() > 2 => {
                let fmt = self.formatters.get(n(2).max(0.0) as usize).cloned().unwrap_or_default();
                Ok(Val::Num(fmt.parse(&s(0), &s(1)).unwrap_or(0.0)))
            }
            Builtin::ParseDate => parse_date(&s(0), &s(1))
                .map(Val::Num)
                .ok_or_else(|| Signal::Minor(format!("Unable to parse date \"{}\" with format \"{}\"", s(0), s(1)))),
            Builtin::CellGetN => {
                let model = self.model();
                let (cube, coords) = self.cell(&model, &a, 0)?;
                match self.read_value(&cube, &coords).map_err(|e| Signal::Minor(e.to_string()))? {
                    CellValue::Number(x) => Ok(Val::Num(x)),
                    CellValue::String(_) => minor("Cell type is string"),
                }
            }
            Builtin::CellGetS => {
                let model = self.model();
                let (cube, coords) = self.cell(&model, &a, 0)?;
                match self.read_value(&cube, &coords).map_err(|e| Signal::Minor(e.to_string()))? {
                    CellValue::String(x) => Ok(Val::Str(x)),
                    CellValue::Number(_) => minor("Cell type is real"),
                }
            }
            Builtin::CellPutN | Builtin::CellPutS | Builtin::CellIncrementN => {
                let model = self.model();
                let (cube, dims, coords) = self.cell_with_dims(&model, &a, 1)?;
                // An attribute cube's cell is the attribute's kind: a
                // consolidated element holds its attributes like any other.
                let kind = match cube.attribute_dimension() {
                    Some(_) => {
                        let at = dims.len() - 1;
                        Cube::classify(&dims[at..], &coords[at..])
                    }
                    None => Cube::classify(&dims, &coords),
                };
                let value = match (spec.op, kind) {
                    (_, CellKind::ConsolidatedNumeric) if spec.op != Builtin::CellPutS => {
                        return minor("Cell type is consolidated")
                    }
                    (Builtin::CellPutS, CellKind::Numeric | CellKind::ConsolidatedNumeric) => {
                        return minor("Cell type is real")
                    }
                    (Builtin::CellPutN | Builtin::CellIncrementN, CellKind::String) => {
                        return minor("Cell type is string")
                    }
                    (Builtin::CellPutS, _) => CellValue::String(s(0)),
                    (Builtin::CellIncrementN, _) => {
                        let x = n(0);
                        if !x.is_finite() {
                            return minor("Invalid real number \"nullptr\" ");
                        }
                        CellValue::Number(x)
                    }
                    _ => {
                        let x = n(0);
                        if !x.is_finite() {
                            return minor("Invalid real number \"nullptr\" ");
                        }
                        CellValue::Number(x)
                    }
                };
                if model.rule_applies(&cube, &coords).unwrap_or(false) {
                    return minor("Rule applies to cell");
                }
                let increment = spec.op == Builtin::CellIncrementN;
                drop(model);
                if self.working().is_none() {
                    self.tx
                        .write_one(cube.name(), coords, value, increment)
                        .map_err(|e| Signal::Minor(e.to_string()))?;
                } else {
                    let cells = vec![CellWrite { coords, value }];
                    self.write_cells(cube.name().to_string(), cells, increment)
                        .map_err(|e| Signal::Minor(e.to_string()))?;
                }
                void
            }
            // The value spread over the cell's non-empty leaves in proportion
            // to what they hold (a leaf takes it as it is).
            Builtin::CellPutProportionalSpread => {
                let model = self.model();
                let (cube, dims, coords) = self.cell_with_dims(&model, &a, 1)?;
                let x = n(0);
                if !x.is_finite() {
                    return minor("Invalid real number \"nullptr\" ");
                }
                let writes: Vec<(Vec<ElementId>, f64)> = match Cube::classify(&dims, &coords) {
                    CellKind::String => return minor("Cell type is string"),
                    CellKind::Numeric => vec![(coords, x)],
                    _ => {
                        if model.rule_applies(&cube, &coords).unwrap_or(false) {
                            return minor("Rule applies to cell");
                        }
                        let total = match self.read_value(&cube, &coords).map_err(|e| Signal::Minor(e.to_string()))? {
                            CellValue::Number(t) => t,
                            CellValue::String(_) => 0.0,
                        };
                        if total == 0.0 {
                            return minor("Proportional spread: the cell is empty");
                        }
                        let leaves = saltydb_core::spread::stored_leaves(&model, &cube, &coords)
                            .map_err(|e| Signal::Minor(e.to_string()))?;
                        let mut out = Vec::with_capacity(leaves.len());
                        for (leaf, _) in leaves {
                            let v = match self.read_value(&cube, &leaf).map_err(|e| Signal::Minor(e.to_string()))? {
                                CellValue::Number(v) => v,
                                CellValue::String(_) => 0.0,
                            };
                            if v != 0.0 && !model.rule_applies(&cube, &leaf).unwrap_or(false) {
                                out.push((leaf, v));
                            }
                        }
                        // The leaves a rule gives stay: the others make up
                        // what they lack of the value.
                        let weights: Vec<rustc_hash::FxHashMap<ElementId, f64>> =
                            dims.iter().zip(&coords).map(|(d, &c)| d.leaf_weights(c).iter().collect()).collect();
                        let of = |k: &[ElementId]| -> f64 {
                            k.iter().zip(&weights).map(|(e, w)| w.get(e).copied().unwrap_or(0.0)).product()
                        };
                        let written: f64 = out.iter().map(|(k, v)| v * of(k)).sum();
                        if written == 0.0 {
                            return minor("Proportional spread: no cell to write is filled");
                        }
                        let given = match saltydb_core::rules::gives_leaves(&model, &cube, &dims, &coords) {
                            true => total - written,
                            false => 0.0,
                        };
                        let factor = (x - given) / written;
                        for (_, v) in &mut out {
                            *v *= factor;
                        }
                        out
                    }
                };
                for (leaf, v) in writes {
                    if self.working().is_none() {
                        self.tx
                            .write_one(cube.name(), leaf, CellValue::Number(v), false)
                            .map_err(|e| Signal::Minor(e.to_string()))?;
                    } else {
                        let cells = vec![CellWrite { coords: leaf, value: CellValue::Number(v) }];
                        self.write_cells(cube.name().to_string(), cells, false)
                            .map_err(|e| Signal::Minor(e.to_string()))?;
                    }
                }
                void
            }
            Builtin::CellIsUpdateable => {
                let model = self.model();
                let (cube, coords) = self.cell(&model, &a, 0)?;
                let dims = model.cube_dims(&cube).map_err(|e| Signal::Minor(e.to_string()))?;
                // (Attributes are of consolidated elements as of any other.)
                let total = cube.attribute_dimension().is_none()
                    && matches!(Cube::classify(&dims, &coords), CellKind::ConsolidatedNumeric);
                let ok = !total && !model.rule_applies(&cube, &coords).unwrap_or(false);
                Ok(Val::Num(f64::from(u8::from(ok))))
            }
            Builtin::CubeClearData if self.working().is_some() => {
                minor("CubeClearData clears the base data: not inside a sandbox")
            }
            Builtin::ServerActiveSandboxSet => {
                let name = s(0);
                self.sandbox = if name.trim().is_empty() || name.eq_ignore_ascii_case("[Base]") {
                    None
                } else {
                    match self.model().sandbox(&self.env.user, &name) {
                        Some(sb) => Some((sb.owner.clone(), sb.name.clone())),
                        None => return minor(format!("Sandbox \"{name}\" Not Found")),
                    }
                };
                void
            }
            Builtin::ServerActiveSandboxGet => {
                Ok(Val::Str(self.sandbox.as_ref().map(|(_, name)| name.clone()).unwrap_or_default()))
            }
            Builtin::CubeClearData => {
                let model = self.model();
                // (A cube that is not there has nothing to clear, as on the
                // reference server.)
                let Ok(cube) = model.cube(&s(0)).cloned() else { return void };
                // Every stored cell, the values beneath cells a rule
                // calculates too (as on the reference server).
                self.tx
                    .execute(vec![Op::ClearCube { cube: cube.name().to_string() }])
                    .map_err(|e| Signal::Minor(e.to_string()))?;
                void
            }
            Builtin::CubeCreate => {
                let dims = a[1..].iter().map(Val::text).collect();
                self.direct(f, vec![Op::CreateCube { name: s(0), dimensions: dims }])
            }
            // (What is not there is destroyed already, as on the reference
            // server: processes destroy before they create.)
            Builtin::CubeDestroy if self.model().cube(&s(0)).is_err() => void,
            Builtin::CubeDestroy => self.direct(f, vec![Op::DeleteCube { name: s(0) }]),
            Builtin::CubeExists => Ok(Val::Num(f64::from(u8::from(self.model().cube(&s(0)).is_ok())))),
            Builtin::CubeGetLogChanges => {
                let model = self.model();
                model.cube(&s(0)).map_err(|_| Signal::Minor(format!("Cube \"{}\" Not Found", s(0))))?;
                let off = cube_property_cell(&model, &s(0), "LOGGING")
                    .and_then(|coords| {
                        model
                            .cube(saltydb_core::security::CUBE_PROPERTIES)
                            .ok()
                            .and_then(|c| model.read_cell(c, &coords).ok())
                    })
                    .is_some_and(|v| matches!(v, CellValue::String(t) if t.trim().eq_ignore_ascii_case("NO")));
                Ok(Val::Num(if off { 0.0 } else { 1.0 }))
            }
            Builtin::CubeRuleDestroy if self.model().cube(&s(0)).is_err() => void,
            Builtin::CubeRuleDestroy => self.direct(f, vec![Op::SetRules { cube: s(0), rules: None }]),
            Builtin::DimensionCreate => self.direct(f, vec![Op::CreateDimension { name: s(0) }]),
            Builtin::DimensionDestroy if self.model().dimension(&s(0)).is_err() => void,
            Builtin::DimensionDestroy => self.direct(f, vec![Op::DeleteDimension { name: s(0) }]),
            Builtin::DimensionExists => Ok(Val::Num(f64::from(u8::from(self.meta(f).dimension(&s(0)).is_ok())))),
            Builtin::DimensionElementInsert
            | Builtin::DimensionElementInsertDirect
            | Builtin::DimensionElementDelete
            | Builtin::DimensionElementDeleteDirect
            | Builtin::DimensionElementComponentAdd
            | Builtin::DimensionElementComponentAddDirect
            | Builtin::DimensionElementComponentDelete
            | Builtin::DimensionElementComponentDeleteDirect
            | Builtin::DimensionDeleteAllElements => self.dimension_change(f, spec.op, "", &a[1..], &s(0)),
            Builtin::HierarchyElementInsert
            | Builtin::HierarchyElementInsertDirect
            | Builtin::HierarchyElementDelete
            | Builtin::HierarchyElementDeleteDirect
            | Builtin::HierarchyElementComponentAdd
            | Builtin::HierarchyElementComponentAddDirect
            | Builtin::HierarchyElementComponentDelete
            | Builtin::HierarchyElementComponentDeleteDirect
            | Builtin::HierarchyDeleteAllElements => {
                let hier = s(1);
                self.dimension_change(f, spec.op, &hier, &a[2..], &s(0))
            }
            Builtin::HierarchyExists => {
                let model = self.meta(f);
                Ok(Val::Num(f64::from(u8::from(
                    model.dimension(&s(0)).ok().is_some_and(|d| d.hierarchy(&s(1)).is_some()),
                ))))
            }
            Builtin::HierarchyCreate => self.direct(f, vec![Op::CreateHierarchy { dimension: s(0), name: s(1) }]),
            Builtin::HierarchyDestroy if !self.model().dimension(&s(0)).is_ok_and(|d| d.hierarchy(&s(1)).is_some()) => {
                void
            }
            Builtin::HierarchyDestroy => self.direct(f, vec![Op::DeleteHierarchy { dimension: s(0), name: s(1) }]),
            Builtin::HierarchyElementExists => {
                let model = self.meta(f);
                let ok = model
                    .dimension(&s(0))
                    .ok()
                    .is_some_and(|d| d.hierarchy(&s(1)).is_some_and(|h| d.lookup_in(h, &s(2)).is_ok()));
                Ok(Val::Num(f64::from(u8::from(ok))))
            }
            Builtin::ElementIndex
            | Builtin::ElementName
            | Builtin::ElementCount
            | Builtin::ElementType
            | Builtin::ElementLevel
            | Builtin::ElementParent
            | Builtin::ElementParentCount
            | Builtin::ElementComponent
            | Builtin::ElementComponentCount
            | Builtin::ElementIsAncestor
            | Builtin::ElementIsParent
            | Builtin::ElementIsComponent
            | Builtin::ElementWeight => {
                let classic = match spec.op {
                    Builtin::ElementIndex => Builtin::Dimix,
                    Builtin::ElementName => Builtin::Dimnm,
                    Builtin::ElementCount => Builtin::Dimsiz,
                    Builtin::ElementType => Builtin::Dtype,
                    Builtin::ElementLevel => Builtin::Ellev,
                    Builtin::ElementParent => Builtin::Elpar,
                    Builtin::ElementParentCount => Builtin::Elparn,
                    Builtin::ElementComponent => Builtin::Elcomp,
                    Builtin::ElementComponentCount => Builtin::Elcompn,
                    Builtin::ElementIsAncestor => Builtin::Elisanc,
                    Builtin::ElementIsParent => Builtin::Elispar,
                    Builtin::ElementIsComponent => Builtin::Eliscomp,
                    _ => Builtin::Elweight,
                };
                let model = self.meta(f);
                let mut args = vec![a[0].clone()];
                args.extend_from_slice(&a[2..]);
                Ok(element_function(&model, classic, &args, Some(&s(1))))
            }
            Builtin::ElementAttrS | Builtin::ElementAttrN => {
                let model = self.meta(f);
                let classic = if spec.op == Builtin::ElementAttrS { Builtin::Attrs } else { Builtin::Attrn };
                match attribute_check(&model, &s(0), Some(&s(1)), &s(2), &s(3), classic == Builtin::Attrn) {
                    None => {
                        Ok(element_function(&model, classic, &[a[0].clone(), a[2].clone(), a[3].clone()], Some(&s(1))))
                    }
                    Some(problem) => attribute_failed(f, classic == Builtin::Attrs, problem),
                }
            }
            Builtin::ElementAttrPutS | Builtin::ElementAttrPutN => {
                let (value, dim, hier, elem, attr) = (&a[0], s(1), s(2), s(3), s(4));
                if !s(5).trim().is_empty() {
                    return Err(Signal::Minor(NO_LANGUAGES.into()));
                }
                self.attr_put(f, value, &dim, &hier, &elem, &attr)
            }
            Builtin::AttrSl | Builtin::AttrNl | Builtin::ElementAttrSl | Builtin::ElementAttrNl => {
                // (dimension, [hierarchy,] element, attribute, language): the
                // attribute's own value whatever the language (values per
                // language are not kept: a deliberate deviation).
                let at = usize::from(matches!(spec.op, Builtin::ElementAttrSl | Builtin::ElementAttrNl));
                let (dim, elem, attr) = (s(0), s(1 + at), s(2 + at));
                let numeric = matches!(spec.op, Builtin::AttrNl | Builtin::ElementAttrNl);
                let model = self.meta(f);
                let classic = if numeric { Builtin::Attrn } else { Builtin::Attrs };
                let args = [Val::Str(dim.clone()), Val::Str(elem.clone()), Val::Str(attr.clone())];
                match attribute_check(&model, &dim, None, &elem, &attr, numeric) {
                    None => Ok(element_function(&model, classic, &args, None)),
                    Some(problem) => attribute_failed(f, !numeric, problem),
                }
            }
            Builtin::PrincipalName => {
                let model = self.meta(f);
                let (d, h) = hierarchy_of(&model, &s(0), "").map_err(|e| Signal::Minor(format!("{e}.")))?;
                // (A name that is no element's is itself.)
                Ok(Val::Str(d.lookup_in(h, &s(1)).map_or_else(|_| s(1), |id| d.element_name(id).to_string())))
            }
            Builtin::SubsetCreateByMdx => {
                let (name, mdx) = (s(0), s(1));
                // The third argument is the dimension or the temporary flag.
                let (given, temporary) = match a.get(2) {
                    Some(Val::Str(d)) => (Some(d.clone()).filter(|d| !d.is_empty()), n(3) != 0.0),
                    Some(Val::Num(t)) => (None, *t != 0.0),
                    None => (None, false),
                };
                let dim = match given {
                    Some(d) => d,
                    // The dimension of the first member of the set. (Of a
                    // set that cannot be worked out, or of no members, it
                    // is not known: the process stops, as on the reference
                    // server. With the dimension given the set is kept as
                    // it is.)
                    None => {
                        let model = self.model();
                        let opts = saltydb_core::mdx::MdxOptions::default();
                        let set = saltydb_core::mdx::execute_set(&model, &mdx, opts, &saltydb_core::mdx::AllowAll);
                        let first = set.ok().and_then(|r| {
                            r.tuples.first().and_then(|t| t.first().map(|m| m.dimension.name().to_string()))
                        });
                        let unknown = || Signal::Minor(format!("Could not create dynamic subset: expression: {mdx}"));
                        first.ok_or_else(unknown)?
                    }
                };
                self.create_subset(f, &dim, "", name, Some(mdx), temporary)
            }
            Builtin::HierarchySubsetCreate => self.create_subset(f, &s(0), &s(1), s(2), None, n(3) != 0.0),
            Builtin::HierarchySubsetDestroy => self.destroy_subset(f, &s(0), &s(1), &s(2)),
            Builtin::HierarchySubsetExists => {
                let model = self.model();
                let ok = hierarchy_of(&model, &s(0), &s(1)).is_ok_and(|(_, h)| h.subset(&s(2)).is_some());
                Ok(Val::Num(f64::from(u8::from(ok))))
            }
            Builtin::HierarchySubsetElementInsert | Builtin::HierarchySubsetMdxSet => {
                let op = if spec.op == Builtin::HierarchySubsetMdxSet {
                    Builtin::SubsetMdxSet
                } else {
                    Builtin::SubsetElementInsert
                };
                let args: Vec<Val> = a.iter().enumerate().filter(|(i, _)| *i != 1).map(|(_, v)| v.clone()).collect();
                self.subset_change(f, op, &args, &s(1))
            }
            Builtin::HierarchySubsetGetSize | Builtin::HierarchySubsetGetElementName => {
                let model = self.model();
                let elements = subset_members_in(&model, &s(0), &s(1), &s(2)).map_err(Signal::Minor)?;
                if spec.op == Builtin::HierarchySubsetGetSize {
                    Ok(Val::Num(elements.len() as f64))
                } else {
                    subset_place(&elements, n(3), &format!("{}:{}:{}", s(0), s(1), s(2))).map(Val::Str)
                }
            }
            Builtin::CubeDimensionCountGet => {
                let model = self.model();
                let cube = model.cube(&s(0)).map_err(|_| Signal::Minor(format!("Cube \"{}\" Not Found", s(0))))?;
                Ok(Val::Num(cube.dimensions().len() as f64))
            }
            // Data reservations (addresses: element names joined by a delimiter, '|' by default).
            Builtin::CubeDataReservationAcquire => {
                let (cube, user) = (s(0), s(1));
                let address = self.reservation_address(&cube, &s(3), &delimiter(a.get(4)))?;
                self.reservation_user(&user)?;
                let model = self.model();
                let shared = model.reservation_mode(&cube) == saltydb_core::reservation::Mode::RequiredShared;
                // Reserving for someone else needs ManageDataReservation,
                // taking over another's reservation DataReservationOverride.
                if !user.eq_ignore_ascii_case(&self.env.user) && !self.capability("ManageDataReservation") {
                    return minor("The ManageDataReservation capability is needed to reserve for another user");
                }
                let force = n(2) != 0.0 && self.capability("DataReservationOverride");
                let dims = model
                    .cube(&cube)
                    .and_then(|c| model.cube_dimensions(c))
                    .map_err(|e| Signal::Fatal(e.to_string()))?;
                let taken = model
                    .reservations(&cube)
                    .any(|r| !NameKey::new(&r.user).eq(&NameKey::new(&user)) && r.overlaps(&dims, &address));
                if taken && !force && !shared {
                    return Ok(Val::Num(0.0));
                }
                let time =
                    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                self.direct(f, vec![Op::ReserveData { cube, user, address, force, time }])?;
                Ok(Val::Num(1.0))
            }
            Builtin::CubeDataReservationRelease | Builtin::CubeDataReservationReleaseAll => {
                let (cube, user) = (s(0), s(1));
                let address = self.reservation_address(&cube, &s(2), &delimiter(a.get(3)))?;
                if !user.is_empty() {
                    self.reservation_user(&user)?;
                }
                if !user.eq_ignore_ascii_case(&self.env.user) && !self.capability("ManageDataReservation") {
                    return minor(
                        "The ManageDataReservation capability is needed to release another user's reservations",
                    );
                }
                let all = spec.op == Builtin::CubeDataReservationReleaseAll;
                if !all && !self.model().reservations(&cube).any(|r| r.same_address(&address)) {
                    return Ok(Val::Num(0.0));
                }
                self.direct(f, vec![Op::ReleaseData { cube, user, address, all }])?;
                Ok(if all { Val::Num(0.0) } else { Val::Num(1.0) })
            }
            Builtin::CubeDataReservationGet => {
                let (cube, user) = (s(1), s(2));
                let model = self.model();
                let mine = model
                    .reservations(&cube)
                    .filter(|r| user.is_empty() || NameKey::new(&r.user) == NameKey::new(&user));
                let i = (n(0) as usize).max(1) - 1;
                let out = mine.into_iter().nth(i).map(|r| r.describe(&s(3))).unwrap_or_default();
                Ok(Val::Str(out))
            }
            Builtin::CubeDataReservationGetConflicts => {
                let (cube, user) = (s(1), s(2));
                let delim = delimiter(a.get(4));
                let address = self.reservation_address(&cube, &s(3), &delim)?;
                self.reservation_user(&user)?;
                let model = self.model();
                let dims = model
                    .cube(&cube)
                    .and_then(|c| model.cube_dimensions(c))
                    .map_err(|e| Signal::Fatal(e.to_string()))?;
                let theirs = model
                    .reservations(&cube)
                    .filter(|r| NameKey::new(&r.user) != NameKey::new(&user) && r.overlaps(&dims, &address));
                let i = (n(0) as usize).max(1) - 1;
                let out = theirs.into_iter().nth(i).map(|r| r.describe(&delim)).unwrap_or_default();
                Ok(Val::Str(out))
            }
            Builtin::RuleLoadFromFile => {
                let path = self.path(&s(1))?;
                let text = self
                    .env
                    .open_read(&path)
                    .and_then(std::io::read_to_string)
                    .map_err(|e| Signal::Minor(format!("Unable to open file \"{}\": {e}", s(1))))?;
                self.direct(f, vec![Op::SetRules { cube: s(0), rules: Some(text) }])
            }
            Builtin::WildcardFileSearch => Ok(Val::Str(wildcard_file_search(&self.path(&s(0))?, &s(1)))),
            Builtin::AddClient
            | Builtin::ElementSecurityPut
            | Builtin::SecurityOverlayCreateGlobalDefault
            | Builtin::SecurityOverlayDestroyGlobalDefault
            | Builtin::SecurityOverlayGlobalLockCell
            | Builtin::SecurityOverlayGlobalLockNode
            | Builtin::CellSecurityCubeCreate
            | Builtin::CellSecurityCubeDestroy
            | Builtin::CellSecurityPut
            | Builtin::AssignClientPassword
            | Builtin::DeleteClient
            | Builtin::AddGroup
            | Builtin::DeleteGroup
            | Builtin::AssignClientToGroup
            | Builtin::RemoveClientFromGroup
                if !self.env.security_access =>
            {
                // The reference server aborts the run.
                Err(Signal::Fatal(format!("{}: the process has no security access (HasSecurityAccess)", spec.name)))
            }
            // Like the reference server, clients and groups are added and
            // removed when the procedure ends.
            Builtin::AddClient => {
                f.pending.push(Op::CreateUser { name: s(0), friendly_name: None, password_hash: None, enabled: true });
                void
            }
            Builtin::AssignClientPassword => {
                let Some(hash) = self.env.hash_password else { return minor("Passwords cannot be set here") };
                let min = self.tx.database().config().security.password_minimum_length;
                if s(1).chars().count() < min {
                    return minor(format!("The password must have at least {min} characters."));
                }
                if self.tx.database().config().security.password_deny_common
                    && saltydb_core::security::common_password(&s(1))
                {
                    return minor("The password is one of those tried first by anyone guessing: choose another.");
                }
                let history = self.tx.database().config().security.password_history;
                if let (true, Some(verify)) = (history > 0, self.env.verify_password) {
                    let model = self.model();
                    if model.user(&s(0)).is_some_and(|u| u.had_password(&s(1), history as usize - 1, verify)) {
                        return minor(format!("The password is one of the last {history}: choose another."));
                    }
                }
                // Like the other client changes: when the procedure ends.
                f.pending.push(Op::UpdateUser {
                    name: s(0),
                    friendly_name: None,
                    password_hash: Some(hash(&s(1))),
                    enabled: None,
                    earlier_kept: history.saturating_sub(1),
                });
                void
            }
            Builtin::DeleteClient => {
                f.pending.push(Op::DeleteUser { name: s(0) });
                void
            }
            Builtin::AddGroup => {
                f.pending.push(Op::CreateGroup { name: s(0) });
                void
            }
            Builtin::DeleteGroup => {
                f.pending.push(Op::DeleteGroup { name: s(0) });
                void
            }
            Builtin::AssignClientToGroup | Builtin::RemoveClientFromGroup => {
                let model = self.model();
                // A client or group that does not exist (yet) is ignored.
                let Some(mut groups) = saltydb_core::security::Principal::for_user(&model, &s(0)).map(|p| p.groups)
                else {
                    return void;
                };
                let group_exists = model
                    .dimension(saltydb_core::security::GROUPS)
                    .ok()
                    .and_then(|d| d.default_hierarchy().map(|h| d.lookup_in(h, &s(1)).is_ok()))
                    .unwrap_or(false);
                if !group_exists {
                    return void;
                }
                groups.retain(|g| !g.eq_ignore_ascii_case(&s(1)));
                if spec.op == Builtin::AssignClientToGroup {
                    groups.push(s(1));
                }
                self.direct(f, vec![Op::SetUserGroups { user: s(0), groups }])
            }
            Builtin::NoOp => void,
            Builtin::ArrayCreateN
            | Builtin::ArrayCreateS
            | Builtin::ArrayPushN
            | Builtin::ArrayPushS
            | Builtin::ArrayGetN
            | Builtin::ArrayGetS
            | Builtin::ArraySetN
            | Builtin::ArraySetS
            | Builtin::ArraySize
            | Builtin::ArrayClear
            | Builtin::ArrayDestroy
            | Builtin::ArraySort
            | Builtin::ArrayFindN
            | Builtin::ArrayFindS
            | Builtin::ArraySum
            | Builtin::ArraySplit
            | Builtin::ArrayJoin
            | Builtin::AsyncExecuteProcess
            | Builtin::JoinAsyncExecuteProcess
            | Builtin::AsyncExecuteProcessResult
            | Builtin::ProcessCommit
            | Builtin::CubeSliceCopy => self.extension(f, spec.op, &a),
            Builtin::Synchronized => {
                let name = s(0);
                let is_cube = self.model().cube(&name).is_ok();
                let r = if is_cube { self.tx.lock_cube(&name) } else { self.tx.lock_name(&name) };
                r.map_err(|e| Signal::Minor(e.to_string()))?;
                void
            }
            // Security changes apply when the run commits (no refresh needed).
            Builtin::SecurityRefresh => void,
            Builtin::Unsupported => minor("This function is not supported yet"),
            // Takes }HierarchyProperties (level names, default member) for one
            // dimension, or for every dimension when none is named.
            Builtin::RefreshMdxHierarchy => {
                let model = self.model();
                let dims: Vec<String> = match s(0) {
                    d if d.is_empty() => {
                        model.dimensions().map(|d| d.name().to_string()).filter(|n| !n.starts_with('}')).collect()
                    }
                    d => vec![d],
                };
                let ops: Vec<Op> =
                    dims.iter().filter_map(|d| saltydb_core::database::hierarchy_properties_op(&model, d)).collect();
                if !ops.is_empty() {
                    self.direct(f, ops)?;
                }
                void
            }
            Builtin::OdbcOpen | Builtin::OdbcOpenEx => {
                let source = s(0);
                let conn = crate::odbc::Connection::open(&source, &s(1), &s(2))
                    .map_err(|_| Signal::Fatal(format!("Unable to open data source: \"{source}\"")))?;
                self.odbc.insert(NameKey::new(&source), conn);
                void
            }
            Builtin::OdbcOutput => {
                let source = s(0);
                let sql: String = a[1..].iter().map(Val::text).collect();
                let failed =
                    |why: &str| Signal::Fatal(format!("Error executing SQL query: \"{sql}\". Error: \"{why}\""));
                let conn = self.odbc.get(&NameKey::new(&source)).ok_or_else(|| failed("..."))?;
                conn.execute(&sql).map_err(|why| failed(&why))?;
                void
            }
            Builtin::OdbcClose => {
                self.odbc.remove(&NameKey::new(&s(0)));
                void
            }
            Builtin::CellSecurityCubeCreate => {
                // The mask ('1:0:1') picks the cube's dimensions; the cell
                // security cube adds }Groups.
                let (cube, mask) = (s(0), s(1));
                let model = self.model();
                let c = model.cube(&cube).map_err(|_| Signal::Minor(format!("Cube \"{cube}\" not found")))?;
                let flags: Vec<bool> = mask.split(':').map(|x| x.trim() == "1").collect();
                if flags.len() != c.dimensions().len() || !flags.iter().any(|f| *f) {
                    return minor(format!("Invalid dimension mask \"{mask}\" for cube \"{cube}\""));
                }
                let name = format!("{}{}", saltydb_core::security::CELL_SECURITY_PREFIX, c.name());
                if model.cube(&name).is_ok() {
                    return Ok(Val::Num(0.0));
                }
                let mut dims: Vec<String> =
                    c.dimensions().iter().zip(&flags).filter(|(_, f)| **f).map(|(d, _)| d.clone()).collect();
                dims.push(saltydb_core::security::GROUPS.into());
                self.direct(f, vec![Op::CreateCube { name, dimensions: dims }])?;
                Ok(Val::Num(1.0))
            }
            Builtin::CellSecurityCubeDestroy => {
                let name = format!("{}{}", saltydb_core::security::CELL_SECURITY_PREFIX, s(0));
                let model = self.model();
                model.cube(&s(0)).map_err(|_| Signal::Minor(format!("Cube \"{}\" Not Found", s(0))))?;
                if model.cube(&name).is_ok() {
                    self.direct(f, vec![Op::DeleteCube { name }])?;
                }
                Ok(Val::Num(1.0))
            }
            Builtin::CellSecurityPut | Builtin::CellSecurityGet => {
                // (level,) cube, the cell security cube's elements, group.
                let put = spec.op == Builtin::CellSecurityPut;
                let base = usize::from(put);
                let cube = s(base);
                let model = self.model();
                let name = format!("{}{}", saltydb_core::security::CELL_SECURITY_PREFIX, cube);
                let Ok(cs) = model.cube(&name) else {
                    return if put {
                        minor(format!("Cube \"{cube}\" has no cell security cube"))
                    } else {
                        Ok(Val::Str(String::new()))
                    };
                };
                let dims = model.cube_dimensions(cs).map_err(|e| Signal::Minor(e.to_string()))?;
                if a.len() != base + 1 + dims.len() {
                    return minor(format!("{} needs {} element arguments and a group", spec.name, dims.len() - 1));
                }
                let mut coords = Vec::with_capacity(dims.len());
                for (i, d) in dims.iter().enumerate() {
                    let name = s(base + 1 + i);
                    let id = d.default_hierarchy().and_then(|h| d.lookup_in(h, &name).ok());
                    let Some(id) = id else {
                        return minor(format!("Element \"{name}\" not found in dimension \"{}\"", d.name()));
                    };
                    coords.push(id);
                }
                if put {
                    let level = s(0).trim().to_ascii_uppercase();
                    self.direct(
                        f,
                        vec![Op::WriteCells {
                            cube: cs.name().to_string(),
                            cells: vec![saltydb_core::ops::CellWrite { coords, value: CellValue::String(level) }],
                        }],
                    )
                } else {
                    Ok(Val::Str(match model.read_cell(cs, &coords) {
                        Ok(CellValue::String(v)) => v,
                        _ => String::new(),
                    }))
                }
            }
            Builtin::ElementSecurityPut => {
                let (level, dim, element, group) = (s(0), s(1), s(2), s(3));
                let model = self.model();
                let d = model.dimension(&dim).map_err(|_| Signal::Minor(format!("Dimension \"{dim}\" not found")))?;
                let e = d.default_hierarchy().and_then(|h| d.lookup_in(h, &element).ok());
                let Some(e) = e else {
                    return minor(format!("Element \"{element}\" not found in dimension \"{dim}\""));
                };
                let groups = model.dimension(saltydb_core::security::GROUPS).ok();
                let g =
                    groups.as_ref().and_then(|gd| gd.default_hierarchy().and_then(|h| gd.lookup_in(h, &group).ok()));
                let Some(g) = g else { return minor(format!("Group \"{group}\" not found")) };
                let cube = format!("{}{}", saltydb_core::security::ELEMENT_SECURITY_PREFIX, d.name());
                let mut ops = Vec::new();
                if model.cube(&cube).is_err() {
                    ops.push(Op::CreateCube {
                        name: cube.clone(),
                        dimensions: vec![d.name().to_string(), saltydb_core::security::GROUPS.into()],
                    });
                }
                ops.push(Op::WriteCells {
                    cube,
                    cells: vec![saltydb_core::ops::CellWrite {
                        coords: vec![e, g],
                        value: CellValue::String(level.trim().to_ascii_uppercase()),
                    }],
                });
                self.direct(f, ops)
            }
            Builtin::SecurityOverlayCreateGlobalDefault => {
                // The mask ('1:0:1') picks the cube's dimensions the overlay
                // keys on; the overlay cube adds }SecurityOverlay.
                use saltydb_core::security::{OVERLAY_DIMENSION, OVERLAY_ELEMENT, OVERLAY_PREFIX};
                let (cube, mask) = (s(0), s(1));
                let model = self.model();
                let c = model.cube(&cube).map_err(|_| Signal::Minor(format!("Cube \"{cube}\" not found")))?;
                let flags: Vec<bool> = mask.split(':').map(|x| x.trim() == "1").collect();
                if flags.len() != c.dimensions().len() || !flags.iter().any(|f| *f) {
                    return minor(format!("Invalid dimension mask \"{mask}\" for cube \"{cube}\""));
                }
                let mut dims: Vec<String> =
                    c.dimensions().iter().zip(&flags).filter(|(_, f)| **f).map(|(d, _)| d.clone()).collect();
                dims.push(OVERLAY_DIMENSION.into());
                let mut ops = Vec::new();
                if model.dimension(OVERLAY_DIMENSION).is_err() {
                    ops.push(Op::CreateDimension { name: OVERLAY_DIMENSION.into() });
                    ops.push(Op::AddElement {
                        dimension: OVERLAY_DIMENSION.into(),
                        hierarchy: String::new(),
                        name: OVERLAY_ELEMENT.into(),
                        // A string element: locks are stored at any
                        // coordinates, consolidations included.
                        element_type: saltydb_core::dimension::ElementType::String,
                    });
                }
                let name = format!("{OVERLAY_PREFIX}{}", c.name());
                if model.cube(&name).is_ok() {
                    ops.push(Op::DeleteCube { name: name.clone() });
                }
                ops.push(Op::CreateCube { name, dimensions: dims });
                self.direct(f, ops)
            }
            Builtin::SecurityOverlayDestroyGlobalDefault => {
                let name = format!("{}{}", saltydb_core::security::OVERLAY_PREFIX, s(0));
                let model = self.model();
                model.cube(&s(0)).map_err(|_| Signal::Minor(format!("Cube \"{}\" Not Found", s(0))))?;
                if model.cube(&name).is_err() {
                    return void;
                }
                self.direct(f, vec![Op::DeleteCube { name }])
            }
            Builtin::SecurityOverlayGlobalLockCell | Builtin::SecurityOverlayGlobalLockNode => {
                // Locks (1) or unlocks (0) exactly the cell the elements name
                // (a node lock does not reach the node's descendants, as on
                // the reference server).
                let value = n(0);
                let cube = s(1);
                let model = self.model();
                let ov_name = format!("{}{}", saltydb_core::security::OVERLAY_PREFIX, cube);
                let ov = model
                    .cube(&ov_name)
                    .map_err(|_| Signal::Minor(format!("No security overlay for cube \"{cube}\"")))?;
                let (_, picked) =
                    ov.dimensions().split_last().ok_or_else(|| Signal::Minor("invalid overlay".into()))?;
                if a.len() < 2 + picked.len() {
                    return minor(format!("{} needs {} element arguments", spec.name, picked.len()));
                }
                let dims = model.cube_dimensions(ov).map_err(|e| Signal::Minor(e.to_string()))?;
                let mut coords = Vec::with_capacity(dims.len());
                for (i, d) in dims.iter().enumerate() {
                    let name =
                        if i < picked.len() { s(2 + i) } else { saltydb_core::security::OVERLAY_ELEMENT.to_string() };
                    let id = d.default_hierarchy().and_then(|h| d.lookup_in(h, &name).ok());
                    let Some(id) = id else {
                        return minor(format!("Element \"{name}\" not found in dimension \"{}\"", d.name()));
                    };
                    coords.push(id);
                }
                let value = if value != 0.0 { "1".to_string() } else { String::new() };
                self.direct(
                    f,
                    vec![Op::WriteCells {
                        cube: ov.name().to_string(),
                        cells: vec![saltydb_core::ops::CellWrite { coords, value: CellValue::String(value) }],
                    }],
                )
            }
            Builtin::ElementSecurityGet => {
                let (dim, element, group) = (s(0), s(1), s(2));
                let model = self.model();
                // The level stored for the group, else what the reference
                // server reports for unassigned elements.
                let stored = (|| {
                    let d = model.dimension(&dim).ok()?;
                    let e = d.default_hierarchy().and_then(|h| d.lookup_in(h, &element).ok())?;
                    let gd = model.dimension(saltydb_core::security::GROUPS).ok()?;
                    let g = gd.default_hierarchy().and_then(|h| gd.lookup_in(h, &group).ok())?;
                    let c =
                        model.cube(&format!("{}{}", saltydb_core::security::ELEMENT_SECURITY_PREFIX, d.name())).ok()?;
                    match model.read_cell(c, &[e, g]).ok()? {
                        CellValue::String(v) if !v.trim().is_empty() => Some(v),
                        _ => None,
                    }
                })();
                Ok(Val::Str(stored.unwrap_or_else(|| {
                    if group.eq_ignore_ascii_case(saltydb_core::security::ADMIN) {
                        "ADMIN".into()
                    } else {
                        "WRITE".into()
                    }
                })))
            }
            // (The sort itself is set with the dimension's properties.)
            Builtin::DimensionSortOrder | Builtin::HierarchySortOrder => {
                let by_hier = spec.op == Builtin::HierarchySortOrder;
                let at = 1 + usize::from(by_hier);
                let model = self.meta(f);
                hierarchy_of(&model, &s(0), &if by_hier { s(1) } else { String::new() })
                    .map_err(|e| Signal::Minor(format!("{e}.")))?;
                let check = |i: usize, what: &str, names: &[&str]| match s(i) {
                    given if given.is_empty() || names.iter().any(|n| n.eq_ignore_ascii_case(&given)) => Ok(()),
                    given => Err(Signal::Minor(format!("Invalid {what} \"{given}\"."))),
                };
                let senses = ["Ascending", "Descending"];
                check(at, "component sort type", &["ByInput", "ByName"])?;
                check(at + 1, "component sort sense", &senses)?;
                check(at + 2, "element sort type", &["ByInput", "ByName", "ByLevel", "ByHierarchy"])?;
                check(at + 3, "element sort sense", &senses)?;
                void
            }
            Builtin::Dimix
            | Builtin::Dimnm
            | Builtin::Dimsiz
            | Builtin::Dtype
            | Builtin::Ellev
            | Builtin::Elpar
            | Builtin::Elparn
            | Builtin::Elcomp
            | Builtin::Elcompn
            | Builtin::Elisanc
            | Builtin::Elispar
            | Builtin::Eliscomp
            | Builtin::Elweight
            | Builtin::Tabdim => {
                let model = self.meta(f);
                Ok(element_function(&model, spec.op, &a, None))
            }
            Builtin::Attrs | Builtin::Attrn => {
                let model = self.meta(f);
                match attribute_check(&model, &s(0), None, &s(1), &s(2), spec.op == Builtin::Attrn) {
                    None => Ok(element_function(&model, spec.op, &a, None)),
                    Some(problem) => attribute_failed(f, spec.op == Builtin::Attrs, problem),
                }
            }
            Builtin::AttrPutS | Builtin::AttrPutN => {
                let (value, dim, elem, attr) = (&a[0], s(1), s(2), s(3));
                if !s(4).trim().is_empty() {
                    return Err(Signal::Minor(NO_LANGUAGES.into()));
                }
                self.attr_put(f, value, &dim, "", &elem, &attr)
            }
            Builtin::AttrInsert => {
                let kind = attribute_kind(&s(3))?;
                self.add_attribute(f, s(0), s(1), s(2), kind)
            }
            Builtin::AttrDelete => self.delete_attribute(f, &s(0), &s(1)),
            // (Attributes belong to the dimension: the hierarchy is not needed.)
            Builtin::ElementAttrInsert => {
                let kind = attribute_kind(&s(4))?;
                self.add_attribute(f, s(0), s(2), s(3), kind)
            }
            Builtin::ElementAttrDelete => self.delete_attribute(f, &s(0), &s(2)),
            Builtin::HierarchyElementPrincipalName => {
                let model = self.meta(f);
                let (d, h) = hierarchy_of(&model, &s(0), &s(1)).map_err(|e| Signal::Minor(format!("{e}.")))?;
                Ok(Val::Str(d.lookup_in(h, &s(2)).map_or_else(|_| s(2), |id| d.element_name(id).to_string())))
            }
            Builtin::SubsetElementExists
            | Builtin::SubsetElementGetIndex
            | Builtin::HierarchySubsetElementExists
            | Builtin::HierarchySubsetElementGetIndex => {
                // (dimension, [hierarchy,] subset, element[, start])
                let by_hier =
                    matches!(spec.op, Builtin::HierarchySubsetElementExists | Builtin::HierarchySubsetElementGetIndex);
                let at = usize::from(by_hier);
                let hier = if by_hier { s(1) } else { String::new() };
                let model = self.model();
                let index = matches!(spec.op, Builtin::SubsetElementGetIndex | Builtin::HierarchySubsetElementGetIndex);
                let members = match subset_members_in(&model, &s(0), &hier, &s(1 + at)) {
                    Ok(members) => members,
                    // (Nothing is in what is not there.)
                    Err(_) if !index => return void,
                    Err(e) => return minor(e),
                };
                let wanted = hierarchy_of(&model, &s(0), &hier)
                    .ok()
                    .and_then(|(d, h)| d.lookup_in(h, &s(2 + at)).ok().map(|id| NameKey::new(d.element_name(id))));
                let start = match index {
                    true => {
                        let from = n(3 + at);
                        subset_place(&members, from, &format!("{}:{}", s(0), s(1 + at)))?;
                        from as usize - 1
                    }
                    false => 0,
                };
                let found = wanted
                    .and_then(|w| members.iter().skip(start).position(|m| NameKey::new(m) == w))
                    .map(|i| i + start + 1);
                Ok(Val::Num(if index { found.map_or(0.0, |i| i as f64) } else { f64::from(u8::from(found.is_some())) }))
            }
            Builtin::SubsetMdxGet | Builtin::HierarchySubsetMdxGet => {
                let by_hier = spec.op == Builtin::HierarchySubsetMdxGet;
                let model = self.model();
                let (hier, name) = if by_hier { (s(1), s(2)) } else { (String::new(), s(1)) };
                let (d, h) = hierarchy_of(&model, &s(0), &hier).map_err(Signal::Minor)?;
                let sub = h.subset(&name).ok_or_else(|| Signal::Minor(no_subset(&name, d, h)))?;
                Ok(Val::Str(sub.expression.clone().unwrap_or_default()))
            }
            Builtin::SubsetIsAllSet | Builtin::HierarchySubsetIsAllSet => {
                // Set: the subset holds every element of the hierarchy, as a
                // list (no expression: `SubsetMDXGet` reads empty there too),
                // as the hierarchy is when the run commits (elements others
                // added meanwhile are in it); cleared: it keeps them (a list
                // is left as it is, so what others put into it or took out
                // meanwhile stays).
                let by_hier = spec.op == Builtin::HierarchySubsetIsAllSet;
                let (hier, sub, flag) = if by_hier { (s(1), s(2), n(3)) } else { (String::new(), s(1), n(2)) };
                let model = self.model();
                let (d, h) = hierarchy_of(&model, &s(0), &hier).map_err(Signal::Minor)?;
                let existing = h.subset(&sub).ok_or_else(|| Signal::Minor(no_subset(&sub, d, h)))?.clone();
                if flag == 0.0 && existing.expression.is_none() {
                    return Ok(Val::Num(0.0));
                }
                let (dimension, hierarchy) = (d.name().to_string(), h.name().to_string());
                if flag != 0.0 {
                    drop(model);
                    return self.direct(f, vec![Op::SetSubsetAll { dimension, hierarchy, name: existing.name }]);
                }
                let elements = subset_members_in(&model, &dimension, &hierarchy, &sub).map_err(Signal::Minor)?;
                let expression = None;
                self.direct(
                    f,
                    vec![
                        Op::DeleteSubset {
                            dimension: dimension.clone(),
                            hierarchy: hierarchy.clone(),
                            name: existing.name.clone(),
                        },
                        Op::CreateSubset { dimension, hierarchy, name: existing.name, expression, elements },
                    ],
                )
            }
            Builtin::HierarchySubsetElementDelete | Builtin::HierarchySubsetDeleteAllElements => {
                let op = if spec.op == Builtin::HierarchySubsetElementDelete {
                    Builtin::SubsetElementDelete
                } else {
                    Builtin::SubsetDeleteAllElements
                };
                let args: Vec<Val> = a.iter().enumerate().filter(|(i, _)| *i != 1).map(|(_, v)| v.clone()).collect();
                self.subset_change(f, op, &args, &s(1))
            }
            Builtin::SubsetCreate => self.create_subset(f, &s(0), "", s(1), None, n(2) != 0.0),
            Builtin::SubsetDestroy => self.destroy_subset(f, &s(0), "", &s(1)),
            Builtin::SubsetExists => {
                let model = self.model();
                let ok = hierarchy_of(&model, &s(0), "").is_ok_and(|(_, h)| h.subset(&s(1)).is_some());
                Ok(Val::Num(f64::from(u8::from(ok))))
            }
            Builtin::SubsetElementInsert
            | Builtin::SubsetElementDelete
            | Builtin::SubsetDeleteAllElements
            | Builtin::SubsetMdxSet => self.subset_change(f, spec.op, &a, ""),
            Builtin::SubsetGetSize | Builtin::SubsetGetElementName => {
                let model = self.model();
                let elements = subset_members(&model, &s(0), &s(1)).map_err(Signal::Minor)?;
                if spec.op == Builtin::SubsetGetSize {
                    Ok(Val::Num(elements.len() as f64))
                } else {
                    subset_place(&elements, n(2), &format!("{}:{}", s(0), s(1))).map(Val::Str)
                }
            }
            Builtin::ViewCreate
            | Builtin::ViewDestroy
            | Builtin::ViewExists
            | Builtin::ViewSubsetAssign
            | Builtin::ViewColumnDimensionSet
            | Builtin::ViewRowDimensionSet
            | Builtin::ViewTitleDimensionSet
            | Builtin::ViewTitleElementSet
            | Builtin::ViewExtractSkipZeroesSet
            | Builtin::ViewExtractSkipCalcsSet
            | Builtin::ViewExtractSkipRuleValuesSet
            | Builtin::ViewZeroOut
            | Builtin::ViewSuppressZeroesSet
            | Builtin::ViewColumnSuppressZeroesSet
            | Builtin::ViewRowSuppressZeroesSet
            | Builtin::ViewCreateByMdx
            | Builtin::ViewMdxSet
            | Builtin::ViewExtractSkipConsolidatedStringsSet => self.view_function(f, spec.op, &a),
            Builtin::GetProcessName => Ok(Val::Str(f.process.name.clone())),
            Builtin::GetUseActiveSandboxProperty => Ok(Val::Num(f64::from(u8::from(self.use_active)))),
            Builtin::SetUseActiveSandboxProperty => {
                self.use_active = n(0) != 0.0;
                void
            }
            Builtin::ServerSandboxExists => {
                Ok(Val::Num(f64::from(u8::from(self.model().sandbox(&self.env.user, &s(0)).is_some()))))
            }
            Builtin::ServerSandboxListCountGet => Ok(Val::Num(self.user_sandboxes().len() as f64)),
            Builtin::ServerSandboxGet => {
                let i = n(0) as usize;
                Ok(Val::Str(if i == 0 {
                    String::new()
                } else {
                    self.user_sandboxes().get(i - 1).cloned().unwrap_or_default()
                }))
            }
            Builtin::ServerSandboxesDelete => self.delete_sandboxes(f, &a),
            Builtin::ServerShutDown => {
                if let Some(h) = &self.env.hooks {
                    h.shutdown();
                }
                void
            }
            Builtin::CubeAttrInsert | Builtin::DimensionAttrInsert => {
                let kind = attribute_kind(&s(2))?;
                self.direct(
                    f,
                    vec![Op::AddObjectAttribute { cubes: spec.op == Builtin::CubeAttrInsert, name: s(1), kind }],
                )
            }
            Builtin::CubeAttrDelete | Builtin::DimensionAttrDelete => {
                let cubes = spec.op == Builtin::CubeAttrDelete;
                let attrs = if cubes {
                    saltydb_core::security::CUBE_ATTRIBUTES
                } else {
                    saltydb_core::security::DIMENSION_ATTRIBUTES
                };
                let model = self.model();
                let there = model.dimension(attrs).is_ok_and(|d| d.lookup(attrs, &s(0)).is_ok());
                match there {
                    true => self.direct(f, vec![Op::DeleteObjectAttribute { cubes, name: s(0) }]),
                    false => void,
                }
            }
            Builtin::CubeAttrPutS | Builtin::CubeAttrPutN | Builtin::DimensionAttrPutS | Builtin::DimensionAttrPutN => {
                let cubes = matches!(spec.op, Builtin::CubeAttrPutS | Builtin::CubeAttrPutN);
                let model = self.model();
                let coords = object_attribute_cell(&model, cubes, &s(1), &s(2))?;
                let value = match &a[0] {
                    Val::Num(x) => CellValue::Number(*x),
                    Val::Str(x) => CellValue::String(x.clone()),
                };
                let cube = object_attribute_cube(cubes).to_string();
                self.tx
                    .execute(vec![Op::WriteCells { cube, cells: vec![CellWrite { coords, value }] }])
                    .map_err(|e| Signal::Minor(e.to_string()))?;
                void
            }
            Builtin::CubeAttrS | Builtin::CubeAttrN | Builtin::DimensionAttrS | Builtin::DimensionAttrN => {
                let cubes = matches!(spec.op, Builtin::CubeAttrS | Builtin::CubeAttrN);
                let numeric = matches!(spec.op, Builtin::CubeAttrN | Builtin::DimensionAttrN);
                let model = self.model();
                let coords = object_attribute_cell(&model, cubes, &s(0), &s(1))?;
                let value =
                    model.cube(object_attribute_cube(cubes)).ok().and_then(|c| model.read_cell(c, &coords).ok());
                Ok(match (numeric, value) {
                    (true, Some(CellValue::Number(x))) => Val::Num(x),
                    (true, _) => Val::Num(0.0),
                    (false, Some(CellValue::String(x))) => Val::Str(x),
                    (false, Some(CellValue::Number(x))) => Val::Str(format_number(x)),
                    (false, _) => Val::Str(String::new()),
                })
            }
            Builtin::DimensionTopElementInsert | Builtin::HierarchyTopElementInsert => {
                let (hier, name) =
                    if spec.op == Builtin::HierarchyTopElementInsert { (s(1), s(3)) } else { (String::new(), s(2)) };
                let model = self.meta(f);
                let exists = hierarchy_of(&model, &s(0), &hier)
                    .map(|(d, h)| d.lookup_in(h, &name).is_ok())
                    .map_err(|e| Signal::Minor(format!("{e}.")))?;
                drop(model);
                if exists {
                    return void;
                }
                self.direct(
                    f,
                    vec![Op::AddElement {
                        dimension: s(0),
                        hierarchy: hier,
                        name,
                        element_type: ElementType::Consolidated,
                    }],
                )
            }
            Builtin::HierarchyContainsAllLeaves => {
                let model = self.meta(f);
                let all = model.dimension(&s(0)).ok().is_some_and(|d| hierarchy_has_all_leaves(d, &s(1)));
                Ok(Val::Num(f64::from(u8::from(all))))
            }
            Builtin::CubeTimeLastUpdated => {
                let model = self.model();
                // Days since 30 Dec 1899 (UTC), as the reference server gives it.
                Ok(Val::Num(model.cube(&s(0)).map_or(0.0, |c| c.data_updated_ms() as f64 / 86_400_000.0 + 25_569.0)))
            }
            Builtin::CubeRuleAppend => {
                let model = self.model();
                let cube =
                    model.cube(&s(0)).map_err(|_| Signal::Minor(format!("Cube \"{}\" Not Found", s(0))))?.clone();
                let mut text = model.cube_rules(&cube).map(|r| r.text.clone()).unwrap_or_default();
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&s(1));
                let wrong = saltydb_core::rules::check(&s(1), &model, &cube);
                if let Some(e) = wrong.first() {
                    return minor(format!("Error compiling new rule statement for cube \"{}\" {e:?}", cube.name()));
                }
                drop(model);
                self.direct(f, vec![Op::SetRules { cube: cube.name().to_string(), rules: Some(text) }])
            }
            Builtin::DimensionUpdateDirect => {
                let model = self.model();
                hierarchy_of(&model, &s(0), "").map_err(|e| Signal::Minor(format!("{e}.")))?;
                void
            }
            Builtin::GetProcessErrorFilename => {
                if f.lines.is_empty() {
                    return Ok(Val::Str(String::new()));
                }
                if f.log_name.is_none() {
                    f.log_name = self.env.hooks.as_ref().and_then(|h| h.error_log_name(&f.process.name));
                }
                Ok(Val::Str(f.log_name.clone().unwrap_or_default()))
            }
            Builtin::GetProcessErrorFileDirectory => {
                Ok(Val::Str(self.env.hooks.as_ref().map(|h| h.error_log_directory()).unwrap_or_default()))
            }
            Builtin::ReturnViewHandle => {
                let model = self.model();
                let cube =
                    model.cube(&s(0)).map_err(|_| Signal::Minor(format!("Cube \"{}\" not found", s(0))))?.clone();
                if model.view(&cube, &s(1)).is_err() {
                    return minor(format!("View \"{}\" in cube \"{}\" not found", s(1), cube.name()));
                }
                self.drill = Some(DrillReturn::View { cube: cube.name().to_string(), view: s(1) });
                void
            }
            Builtin::ReturnSqlTableHandle => {
                let model = self.data_model();
                let records = source::open(&model, f.process, &f.vars, &f.program, self.env).map_err(Signal::Minor)?;
                let mut vars: Vec<&crate::process::Variable> = f.process.variables.iter().collect();
                vars.sort_by_key(|v| v.position);
                let columns: Vec<String> = vars.iter().map(|v| v.name.clone()).collect();
                let mut rows = Vec::new();
                for rec in records.take(DRILL_ROWS) {
                    let rec = rec.map_err(Signal::Minor)?;
                    rows.push(rec.data.into_cell_values());
                }
                self.drill = Some(DrillReturn::Rows { columns, rows });
                void
            }
            Builtin::NewDateFormatter => {
                self.formatters.push(DateFormatter::new(&s(0), &s(1), &s(2), &s(3), &s(4)));
                Ok(Val::Num((self.formatters.len() - 1) as f64))
            }
            Builtin::ClientUser => Ok(Val::Str(self.env.user.clone())),
        }
    }
}
