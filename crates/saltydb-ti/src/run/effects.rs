//! What the built-in functions do to the model and the world outside it:
//! sandboxes, commands, subsets, attributes, dimension changes, cells,
//! files, called processes and views.

use super::*;

impl<'db> Run<'db, '_> {
    /// `ServerSandboxesDelete`: deletes the sandboxes (of every user) that
    /// match all the conditions in the arguments, each argument one
    /// condition or a list of them separated by commas.
    pub(super) fn delete_sandboxes(&mut self, f: &mut Frame<'_>, a: &[Val]) -> Flow<Val> {
        let conditions: Vec<String> = a
            .iter()
            .flat_map(|v| v.text().split(',').map(|c| c.trim().to_string()).collect::<Vec<_>>())
            .filter(|c| !c.is_empty())
            .collect();
        if conditions.is_empty() {
            return Err(Signal::Fatal(" Invalid value".into()));
        }
        let model = self.model();
        let mut ops = Vec::new();
        for sb in model.sandboxes() {
            match sandbox_matches(&conditions, &sb.owner, &sb.name) {
                Some(true) => ops.push(Op::DeleteSandbox { owner: sb.owner.clone(), name: sb.name.clone() }),
                Some(false) => {}
                None => return minor(format!("Invalid sandbox filter \"{}\"", conditions.join(","))),
            }
        }
        if ops.is_empty() {
            return Ok(Val::Num(0.0));
        }
        if self.sandbox.as_ref().is_some_and(|(o, n)| {
            ops.iter().any(|op| matches!(op, Op::DeleteSandbox { owner, name } if owner == o && name == n))
        }) {
            self.sandbox = None;
        }
        self.direct(f, ops)
    }

    /// `ExecuteCommand`: runs a command line (through the system shell),
    /// waiting for it when `wait` is set.
    pub(super) fn execute_command(&mut self, process: &str, command: &str, wait: bool) -> Flow<Val> {
        // In the audit log: who had which process start which program, as
        // the server's account, or try to. The program alone (the command
        // line's first word) and the line's length: a command line may hold
        // a password. (Nothing recorded it.)
        let program: String = command.split_whitespace().next().unwrap_or("").chars().take(120).collect();
        let note = |what: &str| {
            self.tx.database().audit_event(
                &self.env.user,
                "Process",
                process,
                format!("ExecuteCommand {what}: {program} (a command line of {} characters)", command.chars().count()),
            );
        };
        if !self.env.allow_commands {
            note("refused (switched off)");
            return minor("ExecuteCommand is switched off on this server (Processes.AllowExecuteCommand)");
        }
        note("run");
        #[cfg(windows)]
        let mut cmd = {
            use std::os::windows::process::CommandExt;
            let mut c = std::process::Command::new("cmd");
            c.raw_arg("/C").raw_arg(command);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = std::process::Command::new("sh");
            c.arg("-c").arg(command);
            c
        };
        cmd.current_dir(&self.env.file_root).stdin(std::process::Stdio::null());
        if !self.env.commands_inherit_environment {
            cmd.env_clear();
            for name in super::COMMAND_ENVIRONMENT {
                if let Some(value) = std::env::var_os(name) {
                    cmd.env(name, value);
                }
            }
        } else {
            for (name, _) in std::env::vars_os() {
                if name.to_string_lossy().to_ascii_uppercase().starts_with("SALTYDB_") {
                    cmd.env_remove(name);
                }
            }
        }
        if !wait {
            cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            return match cmd.spawn() {
                Ok(_) => Ok(Val::Num(0.0)),
                Err(e) => minor(format!("Unable to execute command \"{command}\": {e}")),
            };
        }
        // (The exit code is not checked, as on the reference server.)
        cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        match cmd.status() {
            Ok(_) => Ok(Val::Num(0.0)),
            Err(e) => minor(format!("Unable to execute command \"{command}\": {e}")),
        }
    }

    /// Changes a public subset's elements or expression. A static subset
    /// stays one change of its list (an element put in at a place, one
    /// listing or all taken out), made to the list as it is when the run
    /// commits: changes others made to it meanwhile stay. One made dynamic,
    /// or a dynamic one made a list, is made again whole.
    pub(super) fn subset_change(&mut self, f: &mut Frame<'_>, op: Builtin, a: &[Val], hier: &str) -> Flow<Val> {
        let s = |i: usize| a.get(i).map(Val::text).unwrap_or_default();
        let n = |i: usize| a.get(i).map_or(0.0, Val::num);
        let model = self.model();
        let (d, h) = hierarchy_of(&model, &s(0), hier).map_err(Signal::Minor)?;
        let sub = h.subset(&s(1)).ok_or_else(|| Signal::Minor(no_subset(&s(1), d, h)))?.clone();
        let (dimension, hierarchy) = (d.name().to_string(), h.name().to_string());
        let listed = sub.expression.is_none();
        let (mut expression, mut elements) = (sub.expression.clone(), sub.elements.clone());
        // (A dynamic subset one element is put into or taken out of is a
        // list of those it had, as on the reference server.)
        if matches!(op, Builtin::SubsetElementInsert | Builtin::SubsetElementDelete) && expression.is_some() {
            elements = subset_elements(&model, d, &sub);
            expression = None;
        }
        match op {
            Builtin::SubsetElementInsert => {
                let missing = || {
                    Signal::Minor(format!("Dimension element \"{}\" not found in dimension \"{}\"", s(2), place(d, h)))
                };
                let id = d.lookup_in(h, &s(2)).map_err(|_| missing())?;
                let name = d.element_name(id).to_string();
                // (Place 0: the end. No place: refused, as on the reference
                // server.)
                let pos = match n(3) {
                    0.0 => None,
                    p if p >= 1.0 && p as usize <= elements.len() + 1 => Some(p as usize - 1),
                    p => return Err(Signal::Fatal(format!("Subset \"{}\" has no position {p}", sub.name))),
                };
                if listed {
                    drop(model);
                    let elements = vec![name];
                    let at = pos;
                    return self
                        .direct(f, vec![Op::AddSubsetElements { dimension, hierarchy, name: sub.name, elements, at }]);
                }
                elements.insert(pos.unwrap_or(elements.len()), name);
            }
            Builtin::SubsetElementDelete => {
                let at = format!("{}:{}", place(d, h), sub.name);
                let i = match n(2) {
                    p if p >= 1.0 && p as usize <= elements.len() => p as usize - 1,
                    p => {
                        return minor(format!(
                            "Unable to delete element at position \"{p}\" from dimension:subset \"{at}\""
                        ))
                    }
                };
                let gone = elements.remove(i);
                if listed {
                    drop(model);
                    let (elements, at) = (Some(vec![gone]), Some(i));
                    return self.direct(
                        f,
                        vec![Op::RemoveSubsetElements { dimension, hierarchy, name: sub.name, elements, at }],
                    );
                }
            }
            Builtin::SubsetDeleteAllElements => {
                if listed {
                    drop(model);
                    let (elements, at) = (None, None);
                    return self.direct(
                        f,
                        vec![Op::RemoveSubsetElements { dimension, hierarchy, name: sub.name, elements, at }],
                    );
                }
                expression = None;
                elements.clear();
            }
            // (No set: the elements it has, as a list; a list stays as it is.)
            _ if s(2).trim().is_empty() => {
                if listed {
                    return Ok(Val::Num(0.0));
                }
                elements = subset_elements(&model, d, &sub);
                expression = None;
            }
            _ => {
                // (A set that cannot be worked out, or is of another
                // dimension, stops the process; one of no members does not.)
                let opts = saltydb_core::mdx::MdxOptions::default();
                let right = match saltydb_core::mdx::execute_set(&model, &s(2), opts, &saltydb_core::mdx::AllowAll) {
                    Ok(set) => {
                        let first = set.tuples.first().and_then(|t| t.first().map(|m| m.dimension.name().to_string()));
                        first.is_none_or(|dim| saltydb_core::name::names_equal(&dim, d.name()))
                    }
                    Err(_) => false,
                };
                if !right {
                    return Err(Signal::Fatal(format!("Could not create dynamic subset: expression: {}", s(2))));
                }
                expression = Some(s(2));
                elements.clear();
            }
        }
        drop(model);
        let replace = vec![
            Op::DeleteSubset { dimension: dimension.clone(), hierarchy: hierarchy.clone(), name: sub.name.clone() },
            Op::CreateSubset { dimension, hierarchy, name: sub.name, expression, elements },
        ];
        self.direct(f, replace)
    }

    /// Creates a public subset, or one for the run (see `Temporary`).
    pub(super) fn create_subset(
        &mut self,
        f: &mut Frame<'_>,
        dim: &str,
        hier: &str,
        name: String,
        expression: Option<String>,
        temporary: bool,
    ) -> Flow<Val> {
        let model = self.model();
        let (d, h) = hierarchy_of(&model, dim, hier).map_err(Signal::Minor)?;
        let (dimension, hierarchy) = (d.name().to_string(), h.name().to_string());
        let there = place(d, h);
        let existing = h.subset(&name).cloned();
        let held = self.temporaries.iter().position(|t| t.is_subset(&dimension, &hierarchy, &name));
        let create = |name: String, expression: Option<String>, elements: Vec<String>| Op::CreateSubset {
            dimension: dimension.clone(),
            hierarchy: hierarchy.clone(),
            name,
            expression,
            elements,
        };
        match (held, &existing, temporary) {
            // One for the run hides this one until it ends.
            (Some(i), _, false) if self.temporaries[i].hidden.is_none() => {
                self.temporaries[i].hidden = Some(create(name, expression, Vec::new()));
                return Ok(Val::Num(0.0));
            }
            (Some(_), ..) | (None, Some(_), false) => {
                return minor(format!("Subset \"{name}\" already exists in dimension \"{there}\" "))
            }
            _ => {}
        }
        let delete = existing.as_ref().map(|e| Op::DeleteSubset {
            dimension: dimension.clone(),
            hierarchy: hierarchy.clone(),
            name: e.name.clone(),
        });
        let ops = delete.into_iter().chain([create(name.clone(), expression, Vec::new())]).collect();
        let hidden = existing.map(|e| create(e.name, e.expression, e.elements));
        drop(model);
        let done = self.direct(f, ops)?;
        if temporary {
            let object = TemporaryObject::Subset { dimension, hierarchy, name };
            self.temporaries.push(Temporary { object, hidden });
        }
        Ok(done)
    }

    /// Deletes a public subset, if it is there: one of the run first, which
    /// leaves the one it hid.
    pub(super) fn destroy_subset(&mut self, f: &mut Frame<'_>, dim: &str, hier: &str, name: &str) -> Flow<Val> {
        let model = self.model();
        let (d, h) = hierarchy_of(&model, dim, hier).map_err(Signal::Minor)?;
        let (dimension, hierarchy) = (d.name().to_string(), h.name().to_string());
        if h.subset(name).is_none() {
            return Ok(Val::Num(0.0));
        }
        drop(model);
        match self.temporaries.iter().position(|t| t.is_subset(&dimension, &hierarchy, name)) {
            Some(i) => {
                let ops = self.temporaries.remove(i).end();
                self.direct(f, ops)
            }
            None => self.direct(f, vec![Op::DeleteSubset { dimension, hierarchy, name: name.into() }]),
        }
    }

    /// `PublishView`: the user's private view made public (a native one's
    /// private subsets with it, where asked for).
    pub(super) fn publish_view(
        &mut self,
        f: &mut Frame<'_>,
        cube: &str,
        view: &str,
        subsets: bool,
        over: bool,
    ) -> Flow<Val> {
        use saltydb_core::view::{SubsetRef, ViewKind};
        let model = self.model();
        let c = model.cube(cube).map_err(|_| Signal::Minor(format!("Cube \"{cube}\" Not Found")))?.clone();
        let user = self.env.user.clone();
        let missing = || Signal::Minor(format!("View \"{view}\" in cube \"{}\" not found", c.name()));
        if model.view(&c, view).is_ok() && !over {
            return minor(format!("View \"{view}\" already exists"));
        }
        let v = model.private_view(&user, &c, view).map_err(|_| missing())?;
        let mut ops = Vec::new();
        if let ViewKind::Native(nv) = &v.kind {
            for a in nv.columns.iter().chain(&nv.rows).chain(nv.titles.iter().map(|t| &t.axis)) {
                let SubsetRef::Named(name) = &a.subset else { continue };
                let Some(own) = model.private_subset(&user, &a.dimension, &a.hierarchy, name) else { continue };
                if !subsets {
                    return minor(format!("View \"{view}\" in cube \"{}\" contains private subsets", c.name()));
                }
                let (dimension, hierarchy) = (a.dimension.clone(), a.hierarchy.clone());
                let public =
                    model.dimension(&a.dimension).ok().and_then(|d| d.hierarchy(&a.hierarchy)?.subset(name).cloned());
                if let Some(s) = public {
                    ops.push(Op::DeleteSubset {
                        dimension: dimension.clone(),
                        hierarchy: hierarchy.clone(),
                        name: s.name,
                    });
                }
                ops.push(Op::CreateSubset {
                    dimension: dimension.clone(),
                    hierarchy: hierarchy.clone(),
                    name: own.name.clone(),
                    expression: own.expression.clone(),
                    elements: own.elements.clone(),
                });
                ops.push(Op::DeletePrivateSubset { user: user.clone(), dimension, hierarchy, name: own.name.clone() });
            }
        }
        if let Ok(public) = model.view(&c, view) {
            ops.push(Op::DeleteView { cube: c.name().to_string(), name: public.name.clone() });
        }
        ops.push(Op::CreateView { cube: c.name().to_string(), view: (*v).clone() });
        ops.push(Op::DeletePrivateView { user, cube: c.name().to_string(), name: v.name.clone() });
        self.direct(f, ops)
    }

    /// `PublishSubset`: the user's private subset made public.
    pub(super) fn publish_subset(&mut self, f: &mut Frame<'_>, dim: &str, name: &str, over: bool) -> Flow<Val> {
        let model = self.model();
        let (d, h) = hierarchy_of(&model, dim, "").map_err(Signal::Minor)?;
        let user = self.env.user.clone();
        let (dimension, hierarchy) = (d.name().to_string(), h.name().to_string());
        let own = model
            .private_subset(&user, &dimension, &hierarchy, name)
            .cloned()
            .ok_or_else(|| Signal::Minor(no_subset(name, d, h)))?;
        let mut ops = Vec::new();
        if let Some(public) = h.subset(name) {
            if !over {
                return minor(format!("Subset \"{name}\" already exists in dimension \"{}\" ", place(d, h)));
            }
            ops.push(Op::DeleteSubset {
                dimension: dimension.clone(),
                hierarchy: hierarchy.clone(),
                name: public.name.clone(),
            });
        }
        ops.push(Op::CreateSubset {
            dimension: dimension.clone(),
            hierarchy: hierarchy.clone(),
            name: own.name.clone(),
            expression: own.expression.clone(),
            elements: own.elements.clone(),
        });
        ops.push(Op::DeletePrivateSubset { user, dimension, hierarchy, name: own.name.clone() });
        drop(model);
        self.direct(f, ops)
    }

    /// Deletes an attribute, if it is there (a dimension that is not aborts
    /// the process).
    pub(super) fn delete_attribute(&mut self, f: &mut Frame<'_>, dim: &str, name: &str) -> Flow<Val> {
        let model = self.model();
        let missing = || Signal::Fatal(format!("Dimension \"{dim}\" not found"));
        let there = model.dimension(dim).map_err(|_| missing())?.attribute(name).is_some();
        drop(model);
        match there {
            true => self.direct(f, vec![Op::DeleteAttribute { dimension: dim.into(), name: name.into() }]),
            false => Ok(Val::Num(0.0)),
        }
    }

    /// Sets an element attribute.
    pub(super) fn attr_put(
        &mut self,
        f: &mut Frame<'_>,
        value: &Val,
        dim: &str,
        hier: &str,
        elem: &str,
        attr: &str,
    ) -> Flow<Val> {
        let model = self.model();
        let (d, h) = hierarchy_of(&model, dim, hier).map_err(Signal::Fatal)?;
        let def = d.attribute(attr).ok_or_else(|| Signal::Minor(format!("Attribute \"{attr}\" not found")))?;
        if matches!(value, Val::Num(_)) && def.kind != AttributeKind::Numeric {
            return minor("Attribute type mismatch");
        }
        if d.lookup_in(h, elem).is_err() {
            return minor(format!("Element \"{elem}\" not found in dimension \"{}\"", place(d, h)));
        }
        if model.rules_of_attribute(d, Some(attr)).is_some() {
            let cell = model.attribute_cube(d).and_then(|c| {
                let at = [d.lookup_in(h, elem)?, model.cube_dims(c)?[1].cell_element(attr)?];
                model.rule_applies(c, &at)
            });
            if cell.unwrap_or(false) {
                return minor("Rule applies to cell");
            }
        }
        let v = match (def.kind, value) {
            (AttributeKind::Numeric, v) => AttrValue::Number(v.num()),
            (_, v) => AttrValue::Text(v.text()),
        };
        let op = Op::SetAttribute {
            dimension: d.name().to_string(),
            hierarchy: hier.to_string(),
            element: elem.to_string(),
            attribute: def.name.clone(),
            value: Some(v),
        };
        self.direct(f, vec![op])
    }

    /// Element insertion, deletion and edges, in the default hierarchy
    /// (`hier` empty) or a named one. `rest` are the arguments after the
    /// dimension (and hierarchy).
    pub(super) fn dimension_change(
        &mut self,
        f: &mut Frame<'_>,
        op: Builtin,
        hier: &str,
        rest: &[Val],
        dim: &str,
    ) -> Flow<Val> {
        use Builtin::*;
        let s = |i: usize| rest.get(i).map(Val::text).unwrap_or_default();
        let n = |i: usize| rest.get(i).map_or(0.0, Val::num);
        let void = Ok(Val::Num(0.0));
        let direct = matches!(
            op,
            DimensionElementInsertDirect
                | DimensionElementDeleteDirect
                | DimensionElementComponentAddDirect
                | DimensionElementComponentDeleteDirect
                | HierarchyElementInsertDirect
                | HierarchyElementDeleteDirect
                | HierarchyElementComponentAddDirect
                | HierarchyElementComponentDeleteDirect
        );
        let model = self.meta(f);
        // (A dimension or hierarchy that is not there aborts the process.)
        let d = model.dimension(dim).cloned().map_err(|_| {
            Signal::Fatal(match hier {
                "" => format!("Dimension \"{dim}\" not found."),
                hier => format!("Dimension \"{dim}:{hier}\" not found."),
            })
        })?;
        let h = match hier {
            "" => d.default_hierarchy(),
            name => d.hierarchy(name),
        }
        .ok_or_else(|| Signal::Fatal(format!("Dimension \"{}:{hier}\" not found.", d.name())))?;
        let hname = if hier.is_empty() { String::new() } else { h.name().to_string() };
        // The changes are worked out first and made once this function no
        // longer holds the model: a model nothing else refers to is changed
        // in place, where a shared one would be copied for every change.
        let (direct, ops): (bool, Vec<Op>) = match op {
            DimensionElementInsert
            | DimensionElementInsertDirect
            | HierarchyElementInsert
            | HierarchyElementInsertDirect => {
                let t = match s(2).as_str() {
                    "N" | "n" => saltydb_core::dimension::ElementType::Numeric,
                    "S" | "s" => saltydb_core::dimension::ElementType::String,
                    "C" | "c" => saltydb_core::dimension::ElementType::Consolidated,
                    other => return Err(Signal::Fatal(format!("Undefined element type \"{other}\""))),
                };
                let elem = s(1);
                // (No name: no element, as on the reference server.)
                if elem.trim().is_empty() {
                    return void;
                }
                if d.lookup_in(h, &elem).is_ok() {
                    return void;
                }
                let dimension = d.name().to_string();
                // Before another element, where one that is there is named.
                let before = match s(0) {
                    none if none.is_empty() => None,
                    named => d.lookup_in(h, &named).ok().map(|b| d.element_name(b).to_string()),
                };
                let mut place = None;
                if let Some(before) = before {
                    match direct {
                        true => {
                            place = Some(Op::PlaceElements {
                                dimension: dimension.clone(),
                                hierarchy: hname.clone(),
                                places: vec![(elem.clone(), before)],
                            })
                        }
                        false => f.placed.push((dimension.clone(), hname.clone(), elem.clone(), before)),
                    }
                }
                let add = Op::AddElement { dimension, hierarchy: hname, name: elem, element_type: t };
                (direct, std::iter::once(add).chain(place).collect())
            }
            DimensionElementDelete
            | DimensionElementDeleteDirect
            | HierarchyElementDelete
            | HierarchyElementDeleteDirect => {
                let Ok(id) = d.lookup_in(h, &s(0)) else {
                    return minor(format!(
                        "Invalid key: Dimension Name: \"{}\", Element Name (Key): \"{}\"",
                        d.name(),
                        s(0)
                    ));
                };
                let (dimension, name) = (d.name().to_string(), d.element_name(id).to_string());
                let op = match direct {
                    true => Op::DeleteElement { dimension, hierarchy: hname, name },
                    // (Deleted at the end of the procedure, unless it is
                    // put back before: a dimension rebuilt in a procedure
                    // keeps the cells of the elements it keeps, as on the
                    // reference server.)
                    false => Op::DetachElement { dimension, hierarchy: hname, name },
                };
                (direct, vec![op])
            }
            DimensionElementComponentAdd
            | DimensionElementComponentAddDirect
            | HierarchyElementComponentAdd
            | HierarchyElementComponentAddDirect => {
                let parent = d.lookup_in(h, &s(0)).map_err(|_| self.bad_key(&d, &s(0)))?;
                let dimension = d.name().to_string();
                let parent_name = d.element_name(parent).to_string();
                let mut ops = Vec::with_capacity(1);
                let child = match d.lookup_in(h, &s(1)) {
                    Ok(child) => {
                        if h.parents(child).contains(&parent) {
                            return void;
                        }
                        d.element_name(child).to_string()
                    }
                    // One that is not there is made, before the parent.
                    Err(_) if !s(1).trim().is_empty() => {
                        let (hierarchy, name) = (hname.clone(), s(1).trim().to_string());
                        ops.push(Op::AddElement {
                            dimension: dimension.clone(),
                            hierarchy: hierarchy.clone(),
                            name: name.clone(),
                            element_type: saltydb_core::dimension::ElementType::Numeric,
                        });
                        match direct {
                            true => ops.push(Op::PlaceElements {
                                dimension: dimension.clone(),
                                hierarchy,
                                places: vec![(name.clone(), parent_name.clone())],
                            }),
                            false => f.placed.push((dimension.clone(), hierarchy, name.clone(), parent_name.clone())),
                        }
                        name
                    }
                    Err(_) => return Err(self.bad_key(&d, &s(1))),
                };
                ops.push(Op::AddEdge { dimension, hierarchy: hname, parent: parent_name, child, weight: n(2) });
                (direct, ops)
            }
            DimensionElementComponentDelete
            | DimensionElementComponentDeleteDirect
            | HierarchyElementComponentDelete
            | HierarchyElementComponentDeleteDirect => {
                // (The direct form passes over an element that is no
                // component of the parent.)
                if direct {
                    let found = (d.lookup_in(h, &s(0)), d.lookup_in(h, &s(1)));
                    if let (Ok(parent), Ok(child)) = found {
                        if !h.parents(child).contains(&parent) {
                            return void;
                        }
                    }
                }
                let op =
                    Op::DeleteEdge { dimension: d.name().to_string(), hierarchy: hname, parent: s(0), child: s(1) };
                (direct, vec![op])
            }
            _ => {
                let ops = h
                    .members()
                    .map(|id| Op::DetachElement {
                        dimension: d.name().to_string(),
                        hierarchy: hname.clone(),
                        name: d.element_name(id).to_string(),
                    })
                    .collect();
                (false, ops)
            }
        };
        drop(d);
        drop(model);
        for op in ops {
            self.metadata(f, direct, op)?;
        }
        void
    }

    /// The call stack for the debugger, innermost frame first.
    pub(super) fn debug_frames(&self, f: &Frame<'_>) -> Vec<crate::debug::StackFrame> {
        let mut out = vec![self.frame_snapshot(f)];
        out.extend(self.debug_stack.iter().rev().cloned());
        out
    }

    pub(super) fn frame_snapshot(&self, f: &Frame<'_>) -> crate::debug::StackFrame {
        let variables = f
            .program
            .symbols
            .iter()
            .enumerate()
            .filter(|(_, sym)| !matches!(sym.binding, Binding::Const(_)))
            .map(|(i, sym)| {
                let value = match f.get(i, &self.globals) {
                    Val::Num(n) => ParamValue::Number(n),
                    Val::Str(s) => ParamValue::Text(s),
                };
                (sym.name.to_uppercase(), value)
            })
            .collect();
        crate::debug::StackFrame {
            process: f.process.name.clone(),
            procedure: f.procedure,
            line: f.line,
            record: f.record.as_ref().map_or(0, |(_, n)| *n),
            variables,
        }
    }

    /// A reservation address: `text` split by `delim`, one element (or
    /// empty, for any) per dimension of the cube.
    pub(super) fn reservation_address(&self, cube: &str, text: &str, delim: &str) -> Flow<Vec<String>> {
        let model = self.model();
        let c = model.cube(cube).map_err(|_| Signal::Fatal(format!("Cube \"{cube}\" Not Found")))?.clone();
        let parts: Vec<String> =
            if delim.is_empty() { vec![text.to_string()] } else { text.split(delim).map(String::from).collect() };
        if parts.len() != c.dimensions().len() {
            return Err(Signal::Fatal("Wrong Number of Dimension Elements.".into()));
        }
        let mut out = Vec::with_capacity(parts.len());
        for (dname, e) in c.dimensions().iter().zip(parts) {
            if e.is_empty() {
                out.push(e);
                continue;
            }
            let d = self.dim(&model, dname)?;
            let id = d.default_hierarchy().and_then(|h| d.lookup_in(h, &e).ok()).ok_or_else(|| self.bad_key(&d, &e))?;
            out.push(d.element_name(id).to_string());
        }
        Ok(out)
    }

    pub(super) fn reservation_user(&self, user: &str) -> Flow<()> {
        match self.model().user(user) {
            Some(_) => Ok(()),
            None => Err(Signal::Fatal(format!("Client \"{user}\" does not exist"))),
        }
    }

    pub(super) fn bad_key(&self, d: &Dimension, e: &str) -> Signal {
        Signal::Minor(format!("Invalid key: Dimension Name: \"{}\", Element Name (Key): \"{e}\"", d.name()))
    }

    pub(super) fn dim(&self, model: &Model, name: &str) -> Flow<Arc<Dimension>> {
        model.dimension(name).cloned().map_err(|_| Signal::Minor(format!("Dimension \"{name}\" Not Found")))
    }

    /// The model element functions see (pending dimension changes included).
    pub(super) fn meta(&self, f: &Frame<'_>) -> Arc<Model> {
        f.meta.clone().unwrap_or_else(|| self.model())
    }

    /// Adds an attribute after another (before all of them: none named).
    pub(super) fn add_attribute(
        &mut self,
        f: &mut Frame<'_>,
        dimension: String,
        after: String,
        name: String,
        kind: saltydb_core::dimension::AttributeKind,
    ) -> Flow<Val> {
        let after = after.trim().to_string();
        let model = self.model();
        let missing = || Signal::Fatal(format!("Dimension \"{dimension}\" not found"));
        let d = model.dimension(&dimension).map_err(|_| missing())?;
        // (One that is there stays what it is.)
        if d.attribute(&name).is_some() {
            return Ok(Val::Num(0.0));
        }
        if !after.is_empty() {
            let known = d.attribute(&after).is_some();
            if !known {
                return Err(Signal::Fatal(format!("Attribute \"{after}\" not found in dimension \"{dimension}\"")));
            }
        }
        drop(model);
        let place = Op::PlaceAttribute { dimension: dimension.clone(), name: name.clone(), after };
        self.direct(f, vec![Op::AddAttribute { dimension, name, kind }, place])
    }

    /// Applies model changes at once.
    pub(super) fn direct(&mut self, f: &mut Frame<'_>, ops: Vec<Op>) -> Flow<Val> {
        self.tx.execute(ops.clone()).map_err(|e| match ops.last() {
            Some(op) => match refused(&e, op) {
                Refused::AtTheEnd(message) => Signal::Fatal(message),
                Refused::Here(signal) => signal,
            },
            None => Signal::Minor(e.to_string()),
        })?;
        if f.meta.is_some() {
            // Rebuild the pending view on top of the change.
            let mut m = self.model();
            let mm = Arc::make_mut(&mut m);
            f.pending.retain(|op| saltydb_core::database::stage_detached(mm, op).is_ok());
            f.meta = Some(m);
        }
        Ok(Val::Num(0.0))
    }

    /// A dimension change: at once (direct) or at the end of the procedure.
    pub(super) fn metadata(&mut self, f: &mut Frame<'_>, direct: bool, op: Op) -> Flow<Val> {
        if direct {
            return self.direct(f, vec![op]);
        }
        let mut m = f.meta.take().unwrap_or_else(|| self.model());
        // Unique after the first change of the procedure: staged in place.
        let staged = saltydb_core::database::stage_detached(Arc::make_mut(&mut m), &op);
        f.meta = Some(m);
        match staged.map_err(|e| refused(&e, &op)) {
            Ok(()) => f.pending.push(op),
            // (The run goes on to the end of the procedure.)
            Err(Refused::AtTheEnd(message)) => _ = f.refused.get_or_insert(message),
            Err(Refused::Here(signal)) => return Err(signal),
        }
        Ok(Val::Num(0.0))
    }

    /// Resolves `cube, e1, ..., en` starting at argument `at`.
    pub(super) fn cell(&self, model: &Model, a: &[Val], at: usize) -> Flow<(Arc<Cube>, Vec<ElementId>)> {
        let (cube, _, coords) = self.cell_with_dims(model, a, at)?;
        Ok((cube, coords))
    }

    pub(super) fn cell_with_dims(
        &self,
        model: &Model,
        a: &[Val],
        at: usize,
    ) -> Flow<(Arc<Cube>, std::rc::Rc<[Arc<Dimension>]>, Vec<ElementId>)> {
        let name: std::borrow::Cow<'_, str> = match a.get(at) {
            Some(Val::Str(s)) => std::borrow::Cow::Borrowed(s.as_str()),
            Some(v) => std::borrow::Cow::Owned(v.text()),
            None => std::borrow::Cow::Borrowed(""),
        };
        let elems = &a[at + 1..];
        let of = (std::ptr::from_ref(model) as usize, model.generation);
        let mut held = self.cell_cube.borrow_mut();
        if !held.as_ref().is_some_and(|c| c.model == of && c.name == *name) {
            *held = None;
            let cube = model.cube(&name).map_err(|_| Signal::Fatal(format!("Cube \"{name}\" Not Found")))?.clone();
            if elems.len() != cube.dimensions().len() {
                return Err(Signal::Fatal("Wrong Number of Dimension Elements.".into()));
            }
            let dims = model.cube_dims(&cube).map_err(|e| Signal::Minor(e.to_string()))?;
            *held = Some(CellCube { name: name.into_owned(), model: of, cube, dims });
        }
        let CellCube { cube, dims, .. } = held.as_ref().expect("set above");
        if elems.len() != dims.len() {
            return Err(Signal::Fatal("Wrong Number of Dimension Elements.".into()));
        }
        let cube = cube.clone();
        let dims_rc = dims.clone();
        let mut coords = Vec::with_capacity(elems.len());
        for (d, e) in dims.iter().zip(elems) {
            let ename: std::borrow::Cow<'_, str> = match e {
                Val::Str(s) => std::borrow::Cow::Borrowed(s.as_str()),
                v => std::borrow::Cow::Owned(v.text()),
            };
            let id = d.default_hierarchy().and_then(|h| element_named(d, h, &ename)).or_else(|| d.other_leaf(&ename));
            coords.push(id.ok_or_else(|| self.bad_key(d, &ename))?);
        }
        Ok((cube, dims_rc, coords))
    }

    pub(super) fn path(&self, file: &str) -> Flow<PathBuf> {
        self.env.resolve(file).map_err(Signal::Minor)
    }

    /// Returns the buffered writer for `file`, opening and caching its
    /// resolved path on the first write of the procedure.
    pub(super) fn file_writer<'a>(&self, f: &'a mut Frame<'_>, file: &str) -> Flow<&'a mut BufWriter<File>> {
        let p = match f.file_paths.get(file) {
            Some(p) => p.clone(),
            None => {
                let p = self.path(file)?;
                f.file_paths.insert(file.to_string(), p.clone());
                p
            }
        };
        if !f.files.contains_key(&p) {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let opened = self
                .env
                .open_write(&p)
                .map_err(|e| Signal::Minor(format!("Unable to open file \"{}\": {e}", p.display())))?;
            f.files.insert(p.clone(), BufWriter::with_capacity(1 << 16, opened));
        }
        Ok(f.files.get_mut(&p).expect("opened above"))
    }

    /// Appends a line to an output file; the first write of a procedure
    /// starts the file afresh.
    #[allow(dead_code)]
    pub(super) fn write_line(&mut self, f: &mut Frame<'_>, file: &str, line: &str) -> Flow<()> {
        let w = self.file_writer(f, file)?;
        w.write_all(line.as_bytes()).and_then(|_| w.write_all(b"\r\n")).map_err(|e| Signal::Minor(e.to_string()))
    }

    pub(super) fn execute_process(&mut self, f: &mut Frame<'_>, args: &[Expr]) -> Flow<Val> {
        let a = self.args(f, args)?;
        let name = a.first().map(Val::text).unwrap_or_default();
        let failed = |name: &str| {
            format!(" Errors occurred during execution of process \"{name}\".  Check error log file for that process for more details")
        };
        let model = self.model();
        // Like the reference server, calling a process that does not exist aborts.
        let Ok(child) = model.process(&name).cloned() else {
            return Err(Signal::Abort);
        };
        // Compiled the first time it is called in this run.
        let key = Arc::as_ptr(&child) as usize;
        let program = match self.compiled.get(&key) {
            Some((_, program)) => Some(program.clone()),
            None => parse::compile(&child).ok().map(|p| {
                let program = Arc::new(p);
                self.compiled.insert(key, (child.clone(), program.clone()));
                program
            }),
        };
        let mut passed = Vec::new();
        for pair in a[1..].chunks(2) {
            let pname = pair[0].text();
            let Some(prm) = child.parameters.iter().find(|p| p.name.eq_ignore_ascii_case(&pname)) else {
                return Err(Signal::Abort);
            };
            let value = match pair.get(1) {
                Some(Val::Num(x)) => ParamValue::Number(*x),
                Some(Val::Str(x)) => ParamValue::Text(x.clone()),
                None => prm.value.clone(),
            };
            // (A value of the other type aborts too.)
            if matches!(value, ParamValue::Number(_)) != matches!(prm.value, ParamValue::Number(_)) {
                return Err(Signal::Abort);
            }
            passed.push((prm.name.clone(), value));
        }
        if self.depth >= self.env.max_depth {
            return Err(Signal::Fatal(format!("Process \"{}\" is nested too deeply", child.name)));
        }
        self.depth += 1;
        if self.debug.is_some() {
            let frame = self.frame_snapshot(f);
            self.debug_stack.push(frame);
        }
        let outcome = self.process_compiled(&child, program, &passed);
        if self.debug.is_some() {
            self.debug_stack.pop();
        }
        self.depth -= 1;
        let outcome = outcome.map_err(|e| Signal::Fatal(e.to_string()))?;
        if let Some(log) = outcome.log {
            self.child_logs.push(log);
        }
        let code = outcome.exit_code;
        // The global variable of that name, for a process that declares it
        // (`NumericGlobalVariable('ProcessReturnCode')`, before the call or
        // after it): what the last process called ended with, as on the
        // reference server. (It was declared and stayed 0.)
        self.globals.insert("processreturncode".into(), Val::Num(f64::from(code)));
        if matches!(code, 5 | 7 | 9 | 11 | 20) {
            f.soft = Some(failed(&child.name));
        }
        Ok(Val::Num(f64::from(code)))
    }

    /// `RunProcess`: the process runs by itself, on a thread of its own and
    /// in its own transaction, and the caller goes on at once (0: started).
    /// A database not opened as shared has nothing to hand it to: it runs
    /// here, as `ExecuteProcess` would, and 0 is returned.
    pub(super) fn run_process(&mut self, f: &mut Frame<'_>, args: &[Expr]) -> Flow<Val> {
        let a = self.args(f, args)?;
        let name = a.first().map(Val::text).unwrap_or_default();
        let model = self.model();
        let Ok(child) = model.process(&name).cloned() else {
            return minor(format!("Process \"{name}\" not found"));
        };
        let mut passed = Vec::new();
        for pair in a[1..].chunks(2) {
            let pname = pair[0].text();
            let Some(prm) = child.parameters.iter().find(|p| p.name.eq_ignore_ascii_case(&pname)) else {
                return minor(format!("Parameter \"{pname}\" not found in process \"{name}\""));
            };
            let value = match pair.get(1) {
                Some(Val::Num(x)) => ParamValue::Number(*x),
                Some(Val::Str(x)) => ParamValue::Text(x.clone()),
                None => prm.value.clone(),
            };
            passed.push((prm.name.clone(), value));
        }
        if let Some(db) = self.tx.database().shared() {
            self.start_apart(db, "RunProcess", child.name.clone(), passed, None)?;
            return Ok(Val::Num(0.0));
        }
        let outcome = self.process_compiled(&child, None, &passed).map_err(|e| Signal::Fatal(e.to_string()))?;
        if let Some(log) = outcome.log {
            self.child_logs.push(log);
        }
        Ok(Val::Num(0.0))
    }

    /// Starts a process on a thread and in a transaction of its own (for
    /// `what`: `RunProcess` or `AsyncExecuteProcess`); `task` is told what
    /// it ended with.
    pub(super) fn start_apart(
        &self,
        db: Arc<Database>,
        what: &str,
        child_name: String,
        passed: Vec<(String, ParamValue)>,
        task: Option<Arc<extensions::Task>>,
    ) -> Flow<()> {
        // Bounded: one thread per call, and a call in a data loop is a
        // call per record (architecture A9).
        use std::sync::atomic::{AtomicUsize, Ordering};
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        let most = (saltydb_core::numa::cores() * 4).max(16);
        if RUNNING.fetch_add(1, Ordering::AcqRel) >= most {
            RUNNING.fetch_sub(1, Ordering::AcqRel);
            return minor(format!("{what}: {most} processes started this way are running already"));
        }
        /// (Also when the run panics: whoever waits for it is let go.)
        struct Done(Option<Arc<extensions::Task>>);
        impl Drop for Done {
            fn drop(&mut self) {
                RUNNING.fetch_sub(1, Ordering::AcqRel);
                if let Some(task) = &self.0 {
                    task.finish(11);
                }
            }
        }
        let env = self.env.clone();
        let name = child_name.clone();
        let label = what.to_string();
        let started = std::thread::Builder::new().name("saltydb-runprocess".into()).spawn(move || {
            let done = Done(task);
            // Listed among the server's running work and cancellable
            // there (architecture A4): its starter does not wait for it.
            let listed = env.hooks.as_ref().and_then(|h| h.background(&child_name, &env.user));
            let (token, _listed) = listed.map_or((None, None), |(t, l)| (Some(t), Some(l)));
            let previous = saltydb_core::cancel::install(token);
            extensions::own_task(done.0.clone());
            let code = match execute(&db, &child_name, &passed, &env) {
                Ok(outcome) => outcome.exit_code,
                Err(e) => {
                    tracing::warn!(process = %child_name, error = %e, "{label} failed");
                    11
                }
            };
            extensions::own_task(None);
            if let Some(task) = &done.0 {
                task.finish(code);
            }
            saltydb_core::cancel::install(previous);
        });
        if let Err(e) = started {
            RUNNING.fetch_sub(1, Ordering::AcqRel);
            return minor(format!("{what}: no thread to run \"{name}\" on: {e}"));
        }
        Ok(())
    }

    pub(super) fn view_function(&mut self, f: &mut Frame<'_>, op: Builtin, a: &[Val]) -> Flow<Val> {
        use saltydb_core::view::{NativeView, SubsetRef, View, ViewAxis, ViewKind, ViewPatch};
        let s = |i: usize| a.get(i).map(Val::text).unwrap_or_default();
        let n = |i: usize| a.get(i).map_or(0.0, Val::num);
        let model = self.model();
        let cube = match model.cube(&s(0)) {
            Ok(cube) => cube.clone(),
            Err(_) if op == Builtin::ViewExists => return Ok(Val::Num(0.0)),
            Err(_) => return minor(format!("Cube \"{}\" Not Found", s(0))),
        };
        let existing = model.view(&cube, &s(1)).ok();
        let missing = || Signal::Minor(format!("View \"{}\" in cube \"{}\" not found", s(1), cube.name()));
        let held = self.temporaries.iter().position(|t| t.is_view(cube.name(), &s(1)));
        // A view created: one for the run hides another of its name.
        let create = |run: &mut Self, f: &mut Frame<'_>, kind: ViewKind, temporary: bool| -> Flow<Val> {
            let view = View { name: s(1), kind };
            let op = |view: View| Op::CreateView { cube: cube.name().to_string(), view };
            match (held, temporary) {
                (Some(i), false) if run.temporaries[i].hidden.is_none() => {
                    run.temporaries[i].hidden = Some(op(view));
                    return Ok(Val::Num(0.0));
                }
                (Some(_), _) => return minor(format!("View \"{}\" already exists", s(1))),
                (None, false) if existing.is_some() => return minor(format!("View \"{}\" already exists", s(1))),
                _ => {}
            }
            // (One for the run takes the place of the view it hides.)
            let hides =
                existing.as_deref().map(|v| Op::DeleteView { cube: cube.name().to_string(), name: v.name.clone() });
            let done = run.direct(f, hides.into_iter().chain([op(view)]).collect())?;
            if temporary {
                let object = TemporaryObject::View { cube: cube.name().to_string(), name: s(1) };
                let hidden = existing.as_deref().map(|v| op(v.clone()));
                run.temporaries.push(Temporary { object, hidden });
            }
            Ok(done)
        };
        let native = |v: &Option<Arc<View>>| -> Option<NativeView> {
            match v.as_deref().map(|v| &v.kind) {
                Some(ViewKind::Native(nv)) => Some(nv.clone()),
                _ => None,
            }
        };
        // A view changed: only the parts the function sets, put into the
        // view as it is when the run commits (parts others changed
        // meanwhile stay; the whole view as the run had it put them back).
        let save = |run: &mut Self, f: &mut Frame<'_>, mut patch: ViewPatch| -> Flow<Val> {
            // (A view keeps what it had besides the elements deleted since.)
            patch.drop_missing = true;
            let name = existing.as_deref().map_or_else(|| s(1), |v| v.name.clone());
            run.direct(f, vec![Op::PatchView { cube: cube.name().to_string(), name, patch }])
        };
        match op {
            Builtin::ViewExists => Ok(Val::Num(f64::from(u8::from(existing.is_some())))),
            Builtin::ViewDestroy => {
                // (A view that is not there is no error, as on the
                // reference server: processes destroy before they create.)
                if existing.is_none() {
                    return Ok(Val::Num(0.0));
                }
                match held {
                    Some(i) => {
                        let ops = self.temporaries.remove(i).end();
                        self.direct(f, ops)
                    }
                    None => self.direct(f, vec![Op::DeleteView { cube: cube.name().to_string(), name: s(1) }]),
                }
            }
            Builtin::ViewCreate => {
                // Every dimension on the titles, all elements.
                let titles = cube
                    .dimensions()
                    .iter()
                    .map(|d| saltydb_core::view::ViewTitle {
                        axis: ViewAxis {
                            dimension: d.clone(),
                            hierarchy: d.clone(),
                            subset: SubsetRef::Expression(format!(
                                "{{{1}SUBSETALL([{0}].[{0}])}}",
                                d.replace(']', "]]"),
                                saltydb_core::compat::NAME_PREFIX
                            )),
                        },
                        selected: None,
                    })
                    .collect();
                create(
                    self,
                    f,
                    ViewKind::Native(NativeView {
                        columns: Vec::new(),
                        rows: Vec::new(),
                        titles,
                        suppress_empty_columns: false,
                        suppress_empty_rows: false,
                        format_string: String::new(),
                        extract: saltydb_core::view::ViewExtract::default(),
                    }),
                    n(2) != 0.0,
                )
            }
            Builtin::ViewCreateByMdx | Builtin::ViewMdxSet => {
                // (A native view has no query to set.)
                let set = op == Builtin::ViewMdxSet;
                if set && !existing.as_deref().is_some_and(|v| matches!(v.kind, ViewKind::Mdx { .. })) {
                    return Err(missing());
                }
                // (A query that cannot be read, or of another cube, stops
                // the process.)
                let own = saltydb_core::mdx::parse_query(&s(2)).is_ok_and(|q| {
                    q.cube.database.is_some() || saltydb_core::name::names_equal(&q.cube.cube, cube.name())
                });
                if !own {
                    return Err(Signal::Fatal(format!(
                        "Unable to create view \"{}\" in cube \"{}\" ",
                        s(1),
                        cube.name()
                    )));
                }
                if !set {
                    return create(self, f, ViewKind::Mdx { mdx: s(2) }, n(3) != 0.0);
                }
                save(self, f, ViewPatch { mdx: Some(s(2)), ..ViewPatch::default() })
            }
            Builtin::ViewSuppressZeroesSet
            | Builtin::ViewColumnSuppressZeroesSet
            | Builtin::ViewRowSuppressZeroesSet => {
                if native(&existing).is_none() {
                    return Err(missing());
                }
                let mut patch = ViewPatch::default();
                if op != Builtin::ViewColumnSuppressZeroesSet {
                    patch.suppress_empty_rows = Some(n(2) != 0.0);
                }
                if op != Builtin::ViewRowSuppressZeroesSet {
                    patch.suppress_empty_columns = Some(n(2) != 0.0);
                }
                save(self, f, patch)
            }
            Builtin::ViewZeroOut => {
                if existing.is_none() {
                    return Err(missing());
                }
                self.zero_out(&cube, &s(1))?;
                Ok(Val::Num(0.0))
            }
            // What the view gives as a data source is kept with the view:
            // the process that reads it need not be the one that set it up
            // (the settings were this run's, and a view prepared by another
            // process was read with the defaults).
            Builtin::ViewExtractSkipZeroesSet
            | Builtin::ViewExtractSkipCalcsSet
            | Builtin::ViewExtractSkipRuleValuesSet
            | Builtin::ViewExtractSkipConsolidatedStringsSet => {
                if existing.is_none() {
                    return Err(missing());
                }
                // (An MDX view gives its cellset: the settings do not apply.)
                if native(&existing).is_none() {
                    return Ok(Val::Num(0.0));
                }
                let on = Some(n(2) != 0.0);
                let mut patch = ViewPatch::default();
                match op {
                    Builtin::ViewExtractSkipZeroesSet => patch.skip_zeroes = on,
                    Builtin::ViewExtractSkipCalcsSet => patch.skip_calcs = on,
                    Builtin::ViewExtractSkipRuleValuesSet => patch.skip_rule_values = on,
                    _ => patch.skip_consolidated_strings = on,
                }
                save(self, f, patch)
            }
            _ => {
                use saltydb_core::view::{AxisMove, AxisPlace, TitleElement};
                let Some(nv) = native(&existing) else {
                    return Err(missing());
                };
                let dim = s(2);
                if op == Builtin::ViewSubsetAssign {
                    let missing = || Signal::Minor(format!("Dimension \"{dim}\" not found"));
                    let d = model.dimension(&dim).map_err(|_| missing())?;
                    if !cube.dimensions().iter().any(|c| saltydb_core::name::names_equal(c, d.name())) {
                        return Err(missing());
                    }
                }
                // The entry for the dimension, wherever it is.
                let same = |x: &&ViewAxis| x.dimension.eq_ignore_ascii_case(&dim);
                let entry = (nv.titles.iter().map(|t| &t.axis).find(same))
                    .or_else(|| nv.rows.iter().find(same))
                    .or_else(|| nv.columns.iter().find(same));
                let Some(entry) = entry else {
                    // (One that is not in the cube is passed over.)
                    return Ok(Val::Num(0.0));
                };
                // (Only the dimension moved is named: it is taken off its
                // axis and put on the other as the view is when the run
                // commits. The axis it went to, given whole from the run's
                // copy, undid what other runs changed on it meanwhile.)
                let place = |i: f64| (i as usize).max(1) - 1;
                let (to, subset) = match op {
                    Builtin::ViewSubsetAssign => (AxisPlace::Titles(TitleElement::Kept), Some(SubsetRef::Named(s(3)))),
                    Builtin::ViewColumnDimensionSet => (AxisPlace::Columns(place(n(3))), None),
                    Builtin::ViewRowDimensionSet => (AxisPlace::Rows(place(n(3))), None),
                    Builtin::ViewTitleDimensionSet => (AxisPlace::Titles(TitleElement::Kept), None),
                    Builtin::ViewTitleElementSet => {
                        let members = axis_members(&model, entry);
                        let selected = members.get(place(n(3))).cloned();
                        (AxisPlace::Titles(TitleElement::Set(selected)), None)
                    }
                    _ => return Ok(Val::Num(0.0)),
                };
                let dimension = entry.dimension.clone();
                let axis_move = Some(AxisMove { dimension, to, subset });
                save(self, f, ViewPatch { axis_move, ..ViewPatch::default() })
            }
        }
    }

    /// Clears the leaf cells of a view.
    pub(super) fn zero_out(&mut self, cube: &Arc<Cube>, view: &str) -> Flow<()> {
        let model = self.data_model();
        let cube = &model.cube(cube.name()).map_err(|e| Signal::Minor(e.to_string()))?.clone();
        let query = match model.view(cube, view).map(|v| v.kind.clone()) {
            Ok(saltydb_core::view::ViewKind::Mdx { mdx }) => Some(mdx),
            _ => None,
        };
        if let Some(mdx) = query {
            let cells = source::mdx_view_leaves(&model, cube, &mdx).map_err(Signal::Minor)?;
            drop(model);
            if self.working().is_none() {
                for (coords, v) in cells {
                    let zero = match v {
                        CellValue::String(_) => CellValue::String(String::new()),
                        CellValue::Number(_) => CellValue::Number(0.0),
                    };
                    self.tx.write_one(cube.name(), coords, zero, false).map_err(|e| Signal::Minor(e.to_string()))?;
                }
            } else {
                let writes: Vec<CellWrite> = cells
                    .into_iter()
                    .map(|(coords, v)| CellWrite {
                        coords,
                        value: match v {
                            CellValue::String(_) => CellValue::String(String::new()),
                            CellValue::Number(_) => CellValue::Number(0.0),
                        },
                    })
                    .collect();
                if !writes.is_empty() {
                    self.write_cells(cube.name().to_string(), writes, false)
                        .map_err(|e| Signal::Minor(e.to_string()))?;
                }
            }
            return Ok(());
        }

        // Fast path: an unfiltered native view over a rule-free data cube
        // outside a sandbox clears the entire cube in O(1) memory via
        // `Op::ClearCube` (unless old-value transaction logging is enabled
        // or the cube is locked).
        if self.working().is_none()
            && !self.tx.database().config().engine.log_old_values
            && !model.has_locks()
            && source::native_view_covers_entire_unruled_cube(&model, cube, view)
        {
            let name = cube.name().to_string();
            drop(model);
            self.tx.execute(vec![Op::ClearCube { cube: name }]).map_err(|e| Signal::Minor(e.to_string()))?;
            return Ok(());
        }

        let cube_name = cube.name().to_string();
        let in_sandbox = self.working().is_some();
        source::for_each_native_zero_out_block(&model, cube, view, |block| {
            if in_sandbox {
                self.write_cells(cube_name.clone(), block, false).map_err(|e| e.to_string())
            } else {
                for w in block {
                    self.tx.write_one(&cube_name, w.coords, w.value, false).map_err(|e| e.to_string())?;
                }
                Ok(())
            }
        })
        .map_err(Signal::Minor)?;
        Ok(())
    }
}

/// What becomes of a process whose dimension change is not made.
enum Refused {
    /// It is aborted at the end of the procedure.
    AtTheEnd(String),
    Here(Signal),
}

/// How a process ends over a dimension change that is not made: a name that
fn refused(e: &saltydb_core::error::Error, op: &Op) -> Refused {
    use saltydb_core::error::Error;
    let (Op::AddElement { dimension, hierarchy, name, .. } | Op::AddEdge { dimension, hierarchy, parent: name, .. }) =
        op
    else {
        return Refused::Here(Signal::Minor(e.to_string()));
    };
    let into = if hierarchy.is_empty() { dimension } else { hierarchy };
    if hierarchy.eq_ignore_ascii_case(saltydb_core::dimension::LEAVES_HIERARCHY)
        && matches!(e, Error::LeafConsolidation(_) | Error::LeavesConsolidation)
    {
        return Refused::Here(Signal::Fatal(format!(
            "Cannot insert a consolidated element (\"{name}\") into an all leaves hierarchy (\"{dimension}:{hierarchy}\")"
        )));
    }
    match e {
        Error::LeafTypeConflict(_) if matches!(op, Op::AddElement { .. }) => Refused::AtTheEnd(format!(
            "Insertion of element \"{name}\" into hierarchy \"{into}\" failed because the leaf already exists in the dimension and is of a different leaf type."
        )),
        Error::LeafConsolidation(_) => Refused::AtTheEnd(format!(
            "Insertion of leaf \"{name}\" into hierarchy \"{into}\" failed because a consolidated element by that name already exists in the dimension."
        )),
        _ => Refused::Here(Signal::Minor(e.to_string())),
    }
}
