//! The MDX functions: methods of members, sets and levels (`.Children`,
//! `.Properties`), cells of other cubes, and the set and value functions.

use super::*;

/// Whether a function's value is one of its arguments' values alone (see
/// `of_values`), called with this many arguments.
pub(super) fn is_of_values(func: Func, args: usize) -> bool {
    match func {
        Func::Abs | Func::Int | Func::Fix | Func::Sqr | Func::Sgn | Func::Isempty => args >= 1,
        Func::Round => args >= 1,
        Func::Coalesceempty => args >= 1,
        _ => false,
    }
}

/// The value of a function of its arguments' values alone (`is_of_values`),
/// for the interpreter and for a block program alike.
pub(super) fn of_values(func: Func, vals: &[V]) -> V {
    match func {
        Func::Abs | Func::Int | Func::Fix | Func::Sqr | Func::Sgn => match &vals[0] {
            V::Empty => V::Empty,
            v => {
                let n = Evaluator::num(v);
                V::Num(match func {
                    Func::Abs => n.abs(),
                    Func::Int => n.floor(),
                    Func::Fix => n.trunc(),
                    Func::Sqr => n.sqrt(),
                    _ => n.signum() * f64::from(u8::from(n != 0.0)),
                })
            }
        },
        Func::Round => {
            let n = Evaluator::num(&vals[0]);
            let d = vals.get(1).map_or(0, |d| Evaluator::num(d) as i32);
            let f = 10f64.powi(d);
            V::Num((n * f).round() / f)
        }
        Func::Isempty => V::Bool(Evaluator::is_empty(&vals[0])),
        // The first of them that is not empty.
        _ => vals.iter().find(|v| !matches!(v, V::Empty)).cloned().unwrap_or(V::Empty),
    }
}

impl<'a> Evaluator<'a> {
    pub(super) fn method(
        &mut self,
        target: &Expr,
        name: &str,
        args: Option<&[Expr]>,
        ctx: &[Mem],
        limit: Option<usize>,
    ) -> Result<V> {
        let lname = Lower::of(name);
        if matches!(lname.as_str(), "count" | "item") {
            // (A set written out here is evaluated here: counted as an
            // evaluation of it, and kept from its second on. Only what is
            // written as a set: an item of a tuple is a member of it, and
            // a tuple kept as a set of one would give the tuple.)
            let shared = if !written_as_set(target) {
                None
            } else {
                match self.shared_set(target, ctx)? {
                    Some(set) => Some(set),
                    None => self.inline_set(target, ctx, true)?,
                }
            };
            if let Some(set) = shared {
                if lname == "count" {
                    return Ok(V::Num(set.len() as f64));
                }
                let i = args.and_then(|a| a.first()).ok_or_else(|| err("Item() expects an index"))?;
                let i = place_asked(Self::num(&self.eval_scalar(i, ctx)?), "ITEM", 241)?;
                return Ok(match set.get(i) {
                    Some(t) if t.len() == 1 => V::Member(Some(t[0])),
                    Some(t) => V::Tuple(t.clone()),
                    None => V::Member(None),
                });
            }
        }
        // An item at a place written out needs the set up to that place.
        let upto = match (lname.as_str(), args.and_then(|a| a.first())) {
            ("item", Some(Expr::Number(i))) if *i >= 0.0 && *i < 1.0e9 && args.is_some_and(|a| a.len() == 1) => {
                Some(*i as usize + 1)
            }
            // (A place worked out: worked out first. One that cannot be
            // is met again below, after the set.)
            ("item", Some(i)) if args.is_some_and(|a| a.len() == 1) && !self.opts.cell_by_cell => {
                match self.eval_scalar(i, ctx) {
                    Ok(V::Num(n)) if (0.0..1.0e9).contains(&n) => Some(n as usize + 1),
                    _ => None,
                }
            }
            _ => None,
        };
        let tv = match self.eval(target, ctx, upto) {
            // `[d].[h].[x].Members` with no member or level x: the reference server's runtime error.
            Err(Error::NotFound { kind: "Element", name: missing }) if lname == "members" => {
                return Err(Error::Invalid(format!(
                    "MDX runtime error: Could not execute MDX expression. Error Code:rte100. Error:\"{missing}\""
                )));
            }
            other => other?,
        };
        let arg = |i: usize| args.and_then(|a| a.get(i));
        Ok(match (lname.as_str(), tv) {
            ("members" | "allmembers", V::Hier(h)) => {
                let mut s: Vec<Tuple> = self.dfs_members(h).into_iter().map(|m| vec![m]).collect();
                if lname == "allmembers" {
                    s.extend(
                        (0..self.calcs.len())
                            .filter(|c| self.calcs[*c].h == h && self.calcs[*c].meet.is_none())
                            .map(|c| vec![Mem::calc(h, c as u32)]),
                    );
                }
                V::Set(self.secure(s, limit))
            }
            // An unknown name (lenient set expressions): the reference server's runtime error.
            ("members", V::Member(None)) => {
                return Err(Error::Invalid(
                    "MDX runtime error: Could not execute MDX expression. Error Code:rte100.".into(),
                ));
            }
            ("members", V::Level(h, d)) => {
                let s = self.level_members(h, d).into_iter().map(|m| vec![m]).collect();
                V::Set(self.secure(s, limit))
            }
            ("children", V::Member(Some(m))) => {
                let children = self.children(m);
                if children.is_empty() {
                    self.missing_member.set(true);
                }
                V::Set(self.secure(children.into_iter().map(|m| vec![m]).collect(), limit))
            }
            ("siblings", V::Member(Some(m))) => {
                V::Set(self.secure(self.siblings(m).into_iter().map(|m| vec![m]).collect(), limit))
            }
            ("parent", V::Member(Some(m))) => V::Member(self.parent(m)),
            ("firstchild", V::Member(Some(m))) => V::Member(self.children(m).first().copied()),
            ("lastchild", V::Member(Some(m))) => V::Member(self.children(m).last().copied()),
            ("firstsibling", V::Member(Some(m))) => V::Member(self.siblings(m).first().copied()),
            ("lastsibling", V::Member(Some(m))) => V::Member(self.siblings(m).last().copied()),
            ("nextmember" | "prevmember" | "lag" | "lead", V::Member(Some(m))) => {
                let n = match (lname.as_str(), arg(0)) {
                    ("nextmember", _) => 1,
                    ("prevmember", _) => -1,
                    (l, Some(a)) => {
                        let k = Self::num(&self.eval_scalar(a, ctx)?) as i64;
                        if l == "lag" {
                            k.saturating_neg()
                        } else {
                            k
                        }
                    }
                    (l, None) => {
                        if l == "lag" {
                            -1
                        } else {
                            1
                        }
                    }
                };
                let level = self.level(m.h, self.mdepth(m));
                let mut i = self.place_in_level(&level, m).map(|i| (i as i64).saturating_add(n));
                // Lag and Lead past either end of the level stop at its first
                // or last member, as on the reference server (M03.Lag(5) is M01,
                // M12.Lead(1) M12, a member alone on its level is its own lag);
                // PrevMember and NextMember there have none.
                if matches!(lname.as_str(), "lag" | "lead") && !level.members.is_empty() {
                    i = i.map(|i| i.clamp(0, level.members.len() as i64 - 1));
                }
                V::Member(i.and_then(|i| usize::try_from(i).ok()).and_then(|i| level.members.get(i).copied()))
            }
            ("name", V::Member(Some(m))) => V::Str(self.member_name(m)),
            ("uniquename", V::Member(Some(m))) => V::Str(self.unique_name_text(m)),
            ("caption", V::Member(Some(m))) => V::Str(self.caption(m)?),
            ("name" | "uniquename" | "caption", V::Member(None)) => V::Str(String::new()),
            // From a member that does not exist there is nowhere to go.
            (
                "parent" | "firstchild" | "lastchild" | "firstsibling" | "lastsibling" | "nextmember" | "prevmember"
                | "lag" | "lead",
                V::Member(None),
            ) => V::Member(None),
            ("children" | "siblings", V::Member(None)) => V::Set(Vec::new()),
            ("name", V::Hier(h)) => V::Str(self.hiers[h as usize].hier.clone()),
            ("uniquename", V::Hier(h)) if !self.opts.strict_names => V::Str(self.hierarchy_unique_name(h)),
            ("uniquename", V::Hier(h)) => {
                let hi = &self.hiers[h as usize];
                V::Str(format!("[{}].[{}]", esc(hi.dim.name()), esc(&hi.hier)))
            }
            ("uniquename", V::Level(h, d)) => {
                let hi = &self.hiers[h as usize];
                let hierarchy = match self.opts.strict_names {
                    true => format!("[{}].[{}]", esc(hi.dim.name()), esc(&hi.hier)),
                    false => self.hierarchy_unique_name(h),
                };
                V::Str(format!("{hierarchy}.[{}]", esc(&self.h(h).level_name(d))))
            }
            ("level", V::Member(Some(m))) => V::Level(m.h, self.mdepth(m)),
            ("ordinal", V::Level(_, d)) => V::Num(d as f64),
            ("name", V::Level(h, d)) => V::Str(self.h(h).level_name(d)),
            ("levels", V::Hier(h)) => match arg(0) {
                Some(a) => match self.eval_scalar(a, ctx)? {
                    V::Num(n) => {
                        let depths = self.h(h).depth_table(self.hiers[h as usize].dim.id_capacity());
                        let deepest = depths.iter().copied().filter(|d| *d != u32::MAX).max().unwrap_or(0);
                        // (A level the hierarchy does not have is an error, as on the
                        // reference server.)
                        if n < 0.0 || n as u32 > deepest {
                            return Err(Error::Invalid(format!(
                                "MDX runtime error: Levels({n}): the hierarchy has levels 0 to {deepest}"
                            )));
                        }
                        V::Level(h, n as u32)
                    }
                    // The reference server takes a string argument as level 0
                    // (`[h].[levelNNN]` names a level by depth).
                    V::Str(_) => V::Level(h, 0),
                    _ => return Err(err("Levels() expects a number or name")),
                },
                None => V::Levels(h),
            },
            ("count", V::Levels(h)) => {
                let depths = self.h(h).depth_table(self.hiers[h as usize].dim.id_capacity());
                V::Num(depths.iter().copied().filter(|d| *d != u32::MAX).max().map_or(0.0, |d| d as f64 + 1.0))
            }
            // Runtime errors the reference server reports as the cell value.
            ("ordinal", V::Member(_)) => V::Str("ORDINAL: Object not a level (rte 160)".into()),
            ("membervalue", V::Member(_)) => V::Str("MEMBERVALUE: the member has no value of its own".into()),
            ("hierarchy" | "dimension", V::Member(Some(m))) => V::Hier(m.h),
            ("hierarchy" | "dimension", V::Level(h, _)) => V::Hier(h),
            ("currentmember", V::Hier(h)) => V::Member(self.current_member(h, ctx)),
            ("defaultmember", V::Hier(h)) => V::Member(self.first_root(h)),
            ("count", v) => V::Num(self.to_set(v)?.len() as f64),
            ("item", v) => {
                let i = arg(0).ok_or_else(|| err("Item() expects an index"))?;
                let i = place_asked(Self::num(&self.eval_scalar(i, ctx)?), "ITEM", 241)?;
                match v {
                    V::Tuple(t) => V::Member(t.get(i).copied()),
                    other => {
                        let s = self.to_set(other)?;
                        match s.get(i) {
                            Some(t) if t.len() == 1 => V::Member(Some(t[0])),
                            Some(t) => V::Tuple(t.clone()),
                            None => V::Member(None),
                        }
                    }
                }
            }
            ("value", v) => self.scalar(v, ctx)?,
            ("properties", V::Member(Some(m))) => {
                let p = arg(0).ok_or_else(|| err("Properties() expects a name"))?;
                let p = Self::text(&self.eval_scalar(p, ctx)?);
                let typed = match arg(1) {
                    Some(a) => Self::flag(&self.eval(a, ctx, None)?).as_deref() == Some("TYPED"),
                    None => false,
                };
                if typed {
                    self.typed_property(m, &p)?
                } else {
                    self.property(m, &p)?
                }
            }
            ("properties", V::Member(None)) => V::Str(String::new()),
            ("ancestors", _) => return Err(err("use Ancestors(member, level)")),
            (n, v) => return Err(err(format!("'{n}' is not valid on {}", describe(&v)))),
        })
    }

    /// A member's unique name as a value of an expression (`.UniqueName`,
    /// `MEMBER_UNIQUE_NAME`, `MemberToStr`). With strict names it is the
    /// name members carry everywhere, with the hierarchy. Without (the
    /// reference server's dialect) it is the reference server's text, which
    /// queries written for it compare against: `[Dim].[Member]` for the
    /// hierarchy named like the dimension, and ancestors in front
    /// (`[Dim].[Parent^Member]`) only for an element that occurs more than
    /// once (see `member_path`).
    pub(super) fn unique_name_text(&self, m: Mem) -> String {
        if self.opts.strict_names {
            return self.unique_name(m);
        }
        let hi = &self.hiers[m.h as usize];
        let name = match m.id {
            MId::Element(e) => {
                let mut path = Vec::new();
                Self::member_path(&mut path, self.h(m.h), e, (m.via != NO_VIA).then_some(m.via));
                path.iter().rev().map(|id| hi.dim.element_name(*id)).collect::<Vec<_>>().join("^")
            }
            MId::Calc(_) => self.member_name(m),
        };
        if NameKey::new(hi.dim.name()) == NameKey::new(&hi.hier) {
            format!("[{}].[{}]", esc(hi.dim.name()), esc(&name))
        } else {
            format!("[{}].[{}].[{}]", esc(hi.dim.name()), esc(&hi.hier), esc(&name))
        }
    }

    /// Whether an expression is the name of an element of a hierarchy
    /// (whoever may see it).
    fn names_an_element(&mut self, e: &Expr) -> Result<bool> {
        let Expr::Id(parts) = e else { return Ok(false) };
        let Some((h, used)) = self.resolve_hierarchy(parts, false)? else { return Ok(false) };
        Ok(used < parts.len() && self.hiers[h as usize].dim.lookup_in(self.h(h), &parts[parts.len() - 1].name).is_ok())
    }

    /// A count given to a function (`Head`, `Tail`): a set there is an
    /// error, as on the reference server, not a number of 0.
    fn count_arg(&mut self, a: &Expr, ctx: &[Mem]) -> Result<V> {
        match self.eval(a, ctx, None)? {
            V::Set(_) => Err(err("a set is given where a number is taken")),
            v => self.scalar(v, ctx),
        }
    }

    /// A member's caption: its `Caption` attribute, or its name.
    fn caption(&self, m: Mem) -> Result<String> {
        Ok(match m.id {
            MId::Element(e) => match self.model.attribute(&self.hiers[m.h as usize].dim, "Caption", e)?.as_deref() {
                Some(AttrValue::Text(t)) => t.clone(),
                _ => self.member_name(m),
            },
            MId::Calc(_) => self.member_name(m),
        })
    }

    pub(super) fn property(&self, m: Mem, p: &str) -> Result<V> {
        Ok(match p.to_ascii_uppercase().as_str() {
            "MEMBER_NAME" | "NAME" => V::Str(self.member_name(m)),
            // The reference server leaves out the hierarchy when it is named like the dimension.
            "MEMBER_UNIQUE_NAME" | "UNIQUE_NAME" if !self.opts.strict_names => V::Str(self.unique_name_text(m)),
            "MEMBER_UNIQUE_NAME" | "UNIQUE_NAME" => {
                let hi = &self.hiers[m.h as usize];
                let u = self.unique_name(m);
                if NameKey::new(hi.dim.name()) == NameKey::new(&hi.hier) {
                    let prefix = format!("[{}].", esc(hi.dim.name()));
                    V::Str(u.replacen(&format!("{prefix}[{}].", esc(&hi.hier)), &prefix, 1))
                } else {
                    V::Str(u)
                }
            }
            "MEMBER_CAPTION" => V::Str(self.caption(m)?),
            // Like every property read without TYPED, the numbers come as text.
            "LEVEL_NUMBER" => V::Str(self.mdepth(m).to_string()),
            "CHILDREN_CARDINALITY" => V::Str(self.children(m).len().to_string()),
            "PARENT_UNIQUE_NAME" => match self.parent(m) {
                Some(p) => self.property(p, "MEMBER_UNIQUE_NAME")?,
                None => V::Str(String::new()),
            },
            "PARENT_LEVEL" => V::Str(self.parent(m).map_or(0, |p| self.mdepth(p)).to_string()),
            "PARENT_COUNT" => V::Str("1".into()),
            // The weight under its parent (a root's: 0).
            "MEMBER_WEIGHT" => V::Str(format!("{:.6}", self.member_weight(m))),
            // 1: a regular member; 4: a calculated one.
            "MEMBER_TYPE" => V::Str(if matches!(m.id, MId::Calc(_)) { "4" } else { "1" }.into()),
            "MEMBER_ORDINAL" | "ELEMENT_INDEX" => V::Str(match m.id {
                MId::Element(e) => self.h(m.h).index_of(e).map_or(0, |i| i + 1).to_string(),
                MId::Calc(_) => "0".into(),
            }),
            "DIMENSION_UNIQUE_NAME" => V::Str(format!("[{}]", esc(self.hiers[m.h as usize].dim.name()))),
            "HIERARCHY_UNIQUE_NAME" => V::Str(self.hierarchy_unique_name(m.h)),
            "LEVEL_UNIQUE_NAME" => V::Str(format!(
                "{}.[{}]",
                self.hierarchy_unique_name(m.h),
                esc(&self.h(m.h).level_name(self.mdepth(m)))
            )),
            "MEMBER_KEY" | "KEY" => V::Str(String::new()),
            // 1: numeric, 2: string, 3: consolidated.
            "ELEMENT_TYPE" => V::Str(match m.id {
                MId::Element(e) => self.hiers[m.h as usize].dim.element_type(e).code().to_string(),
                MId::Calc(_) => String::new(),
            }),
            // (Leaves are level 0.)
            "ELEMENT_LEVEL" => V::Str(match m.id {
                MId::Element(e) => self.hiers[m.h as usize].dim.element_level(self.h(m.h), e).to_string(),
                MId::Calc(_) => "0".into(),
            }),
            _ => match m.id {
                MId::Element(e) => match self.model.attribute(&self.hiers[m.h as usize].dim, p, e)?.as_deref() {
                    Some(AttrValue::Text(t)) => V::Str(t.clone()),
                    // A numeric attribute read as text has six decimals.
                    Some(AttrValue::Number(n)) => V::Str(format!("{n:.6}")),
                    None => V::Str(String::new()),
                },
                MId::Calc(_) => V::Str(String::new()),
            },
        })
    }

    /// A member's weight under its parent (0 without one).
    fn member_weight(&self, m: Mem) -> f64 {
        let (MId::Element(e), Some(Mem { id: MId::Element(p), .. })) = (m.id, self.parent(m)) else { return 0.0 };
        self.h(m.h).children(p).iter().find(|(c, _)| *c == e).map_or(0.0, |(_, w)| *w)
    }

    /// A member's property as a pattern is matched with it: an alias never
    /// written is the element's name, a number is as it is written.
    fn text_to_match(&self, m: Mem, p: &str) -> Result<String> {
        if let MId::Element(e) = m.id {
            let dim = &self.hiers[m.h as usize].dim;
            match (dim.attribute(p).map(|a| a.kind), self.model.attribute(dim, p, e)?.as_deref()) {
                (_, Some(AttrValue::Number(n))) => return Ok(crate::dimension::format_number(*n)),
                (Some(crate::dimension::AttributeKind::Alias), None) => return Ok(self.member_name(m)),
                (Some(crate::dimension::AttributeKind::Alias), Some(AttrValue::Text(t))) if t.is_empty() => {
                    return Ok(self.member_name(m))
                }
                _ => {}
            }
        }
        Ok(Self::text(&self.property(m, p)?))
    }

    /// `[Dim]` for the hierarchy named like its dimension, else `[Dim].[Hier]`.
    pub(super) fn hierarchy_unique_name(&self, h: u16) -> String {
        let hi = &self.hiers[h as usize];
        if NameKey::new(hi.dim.name()) == NameKey::new(&hi.hier) {
            format!("[{}]", esc(hi.dim.name()))
        } else {
            format!("[{}].[{}]", esc(hi.dim.name()), esc(&hi.hier))
        }
    }

    /// `Properties(name, TYPED)`: numeric attributes as numbers.
    pub(super) fn typed_property(&self, m: Mem, p: &str) -> Result<V> {
        if let MId::Element(e) = m.id {
            let dim = &self.hiers[m.h as usize].dim;
            if let Some(def) = dim.attribute(p) {
                return Ok(match (def.kind, self.model.attribute(dim, p, e)?.as_deref()) {
                    (_, Some(AttrValue::Number(n))) => V::Num(*n),
                    // (One never written is 0, as on the reference server.)
                    (crate::dimension::AttributeKind::Numeric, _) => V::Num(0.0),
                    (_, Some(AttrValue::Text(t))) => V::Str(t.clone()),
                    _ => V::Str(String::new()),
                });
            }
        }
        self.property(m, p)
    }

    /// The reference server attribute shorthands: `[Dim].[Attr]` and `[Dim].[Hier].[Attr]`
    /// (when no member of that name exists) are the attribute value of the
    /// hierarchy's current member.
    pub(super) fn attribute_shorthand(&mut self, parts: &[IdPart], ctx: &[Mem], value: bool) -> Result<Option<V>> {
        if !(2..=3).contains(&parts.len()) {
            return Ok(None);
        }
        let Ok(dim) = self.model.dimension(&parts[0].name) else { return Ok(None) };
        let dim = dim.clone();
        let attr = &parts[parts.len() - 1].name;
        if dim.attribute(attr).is_none() {
            return Ok(None);
        }
        let hname = if parts.len() == 3 {
            match dim.hierarchy(&parts[1].name) {
                Some(h) => h.name().to_string(),
                None => return Ok(None),
            }
        } else {
            // In a value context the attribute wins over a same-named hierarchy.
            if !value && dim.hierarchy(&parts[1].name).is_some() {
                return Ok(None);
            }
            match dim.default_hierarchy().or_else(|| dim.hierarchies().next()) {
                Some(h) => h.name().to_string(),
                None => return Ok(None),
            }
        };
        let h = self.hier_index(&dim, &hname);
        if self.find_member(h, attr).is_some() {
            return Ok(None);
        }
        Ok(Some(match self.current_member(h, ctx) {
            Some(m) => self.typed_property(m, attr)?,
            None => V::Empty,
        }))
    }

    /// `[database].[cube].(tuple)`: reads a cell of a cube of another
    /// database. The tuple is evaluated in that database (its dimensions,
    /// members and subsets). A dimension the tuple leaves out takes the
    /// query's current member of the dimension of the same name, when that
    /// database has such a member, else its default member there.
    pub(super) fn foreign_cube_tuple(&mut self, database: &str, cube: &str, items: &[Expr], ctx: &[Mem]) -> Result<V> {
        let Some(databases) = self.databases else {
            return Err(Error::not_found("Database", database));
        };
        let Some(foreign) = databases.open(database, cube)? else {
            return self.cube_tuple(cube, items, ctx);
        };
        let target = foreign.model.cube(cube)?.clone();
        let mut there = Evaluator::new(&foreign.model, &target, self.opts, &*foreign.filter)?;
        if let Some(source) = &foreign.source {
            there = there.with_source(&**source);
        }
        let mut c = there.default_context()?;
        for p in 0..there.dims.len() {
            let dim = there.dims[p].clone();
            let key = NameKey::new(dim.name());
            let Some(m) = ctx.iter().find(|m| NameKey::new(self.hiers[m.h as usize].dim.name()) == key) else {
                continue;
            };
            let MId::Element(e) = m.id else { continue };
            let here = &self.hiers[m.h as usize];
            if dim.hierarchy(&here.hier).is_none() {
                continue;
            }
            let h = there.hier_index(&dim, &here.hier.clone());
            if let Some(same) = there.find_member(h, here.dim.element_name(e)) {
                c[p] = same;
            }
        }
        let start = c.clone();
        for i in items {
            match there.eval(i, &start, None)? {
                V::Member(None) => return Ok(V::Empty),
                other => {
                    let t = there.to_tuple(other)?;
                    c = there.apply_tuple(&c, &t);
                }
            }
        }
        let mut ids = Vec::with_capacity(there.dims.len());
        for m in &c[..there.dims.len()] {
            match m.id {
                MId::Element(e) => ids.push(e),
                MId::Calc(_) => return Ok(V::Empty),
            }
        }
        if foreign.readable.as_ref().is_some_and(|readable| !readable(&foreign.model, &target, &ids)) {
            return Ok(V::Empty);
        }
        let key = (format!("{database}\u{0}{cube}"), ids);
        if let Some(v) = self.foreign.get(&key) {
            return Ok(v.clone());
        }
        let v = match there.read_raw(&target, &key.1)? {
            CellValue::Number(0.0) => V::Empty,
            CellValue::Number(n) => V::Num(n),
            CellValue::String(s) => V::Str(s),
        };
        self.foreign.insert(key, v.clone());
        Ok(v)
    }

    /// Notes that a calculated member's cell is being worked out (in this
    /// cube, or in the one a member is worked out in), and gives where the
    /// note is to be taken away again; `None` when that cell is being
    /// worked out already: its formula has led back to it. The cell then
    /// shows an error and the query goes on, as on the reference server
    /// (a report with one such column failed as a whole).
    pub(super) fn entered(&mut self, calc: u32, coords: &[Mem]) -> Option<usize> {
        use std::hash::{Hash, Hasher};
        let mut h = rustc_hash::FxHasher::default();
        calc.hash(&mut h);
        coords.hash(&mut h);
        self.elsewhere.as_ref().map(|e| Arc::as_ptr(&e.cube) as usize).hash(&mut h);
        let key = h.finish();
        if self.evaluating.contains(&key) {
            return None;
        }
        self.evaluating.push(key);
        Some(self.evaluating.len() - 1)
    }

    /// A cell of the cube a calculated member is worked out in (see
    /// `Elsewhere`): of the calculated members at the positions that cube
    /// has, the one of the highest solve order gives it; with none, the
    /// cube's own cell.
    pub(super) fn cell_elsewhere(&mut self, coords: &[Mem]) -> Result<V> {
        let Some(there) = self.elsewhere.as_ref() else { return Ok(V::Empty) };
        let calc = there
            .at
            .iter()
            .filter_map(|p| match p {
                Ok(p) => match coords[*p].id {
                    MId::Calc(c) => Some(c),
                    MId::Element(_) => None,
                },
                Err(_) => None,
            })
            .reduce(|a, b| self.outer_calc(a, b));
        if let Some(c) = calc {
            let Some(mark) = self.entered(c, coords) else {
                return Ok(V::Str(RECURSION.into()));
            };
            self.depth += 1;
            if self.depth > CALC_DEPTH {
                self.depth -= 1;
                self.evaluating.truncate(mark);
                return Err(err(format!(
                    "calculated member '{}' is worked out more than {CALC_DEPTH} members deep",
                    self.calcs[c as usize].name
                )));
            }
            let r = self.calc_value(c, coords);
            self.depth -= 1;
            self.evaluating.truncate(mark);
            return Ok(match r? {
                V::Num(0.0) => V::Empty,
                v => v,
            });
        }
        let ids: Vec<ElementId> = there
            .at
            .iter()
            .map(|p| match p {
                Ok(p) => match coords[*p].id {
                    MId::Element(e) => e,
                    MId::Calc(_) => unreachable!("no calculated member is left"),
                },
                Err(e) => *e,
            })
            .collect();
        let target = there.cube.clone();
        self.read_named(&target, ids)
    }

    /// A cell of a cube by its elements, read once per query (and asked for
    /// with the others when cells are read ahead).
    /// Whether cells of a cube an expression names may be hidden from the
    /// user; an error when the user may not read the cube at all (the
    /// reference server's, as for the cube of a query).
    pub(super) fn named_cube(&mut self, target: &Arc<Cube>) -> Result<bool> {
        let at = Arc::as_ptr(target) as usize;
        if let Some((_, hides)) = self.named_cubes.iter().find(|(p, _)| *p == at) {
            return Ok(*hides);
        }
        if !self.filter.cube_readable(target) {
            return Err(Error::AccessDenied { code: "65", message: "ObjectSecurityNoReadRights".into() });
        }
        let hides = self.filter.hides_cells(target);
        self.named_cubes.push((at, hides));
        Ok(hides)
    }

    pub(super) fn read_named(&mut self, target: &Arc<Cube>, ids: Vec<ElementId>) -> Result<V> {
        // A cell the user may not read is empty to an expression, by its
        // cube's name as by its members alone (see `cell`).
        if self.named_cube(target)? && self.filter.cell_hidden(target, &ids) {
            return Ok(V::Empty);
        }
        let key = (target.name().to_string(), ids);
        if let Some(v) = self.foreign.get(&key) {
            return Ok(v.clone());
        }
        if let Some(wanted) = self.collecting.as_mut() {
            wanted.named.push(key);
            return Ok(V::Empty);
        }
        let v = match self.read_raw(target, &key.1)? {
            CellValue::Number(0.0) => V::Empty,
            CellValue::Number(n) => V::Num(n),
            CellValue::String(s) => V::Str(s),
        };
        self.foreign.insert(key, v.clone());
        Ok(v)
    }

    /// `[cube].(tuple)`: reads a cell of any cube (see `Expr::CubeTuple`).
    pub(super) fn cube_tuple(&mut self, cube: &str, items: &[Expr], ctx: &[Mem]) -> Result<V> {
        // (A tuple names its cube: what a member is being worked out in
        // does not reach into it.)
        let outer = self.elsewhere.take();
        let v = self.cube_tuple_cell(cube, items, ctx);
        self.elsewhere = outer;
        v
    }

    pub(super) fn cube_tuple_cell(&mut self, cube: &str, items: &[Expr], ctx: &[Mem]) -> Result<V> {
        let target = self.model.cube(cube)?.clone();
        self.named_cube(&target)?;
        let mut given: Vec<Mem> = Vec::new();
        for i in items {
            let v = self.eval(i, ctx, None)?;
            match v {
                V::Member(None) => return Ok(V::Empty),
                other => given.extend(self.to_tuple(other)?),
            }
        }
        // The query's own cube, at a calculated member of the query (named
        // in the tuple, or the current member of a dimension it leaves
        // out): the cell of that tuple as it is without the cube's name,
        // the member's formula worked out there. (Such a cell read empty:
        // a lookup through `[Version].[x]`, itself `[Locked] + 0`, gave
        // nothing where the reference server gives the locked amount, and
        // every member built on it went wrong.)
        // (By the members' positions in the cube, which the context is
        // laid out by: looking the dimensions up by name for every tuple
        // made an ORDER of 2,000 members by such a cell a third slower.)
        let n = self.dims.len();
        if self.cube.is_some_and(|c| std::ptr::eq(c, &*target)) && ctx.len() >= n {
            let mut ids = Vec::with_capacity(n);
            for (p, current) in ctx[..n].iter().enumerate() {
                let m = given.iter().rev().find(|m| self.hiers[m.h as usize].pos == Some(p)).unwrap_or(current);
                match m.id {
                    MId::Element(e) if m == current || !self.must_meet(*current, *m) => ids.push(e),
                    // (A member of another hierarchy than the cell's: met.)
                    MId::Element(_) => {
                        let c = self.apply_tuple(ctx, &given);
                        return self.cell(&c);
                    }
                    MId::Calc(_) => {
                        let c = self.apply_tuple(ctx, &given);
                        return self.cell(&c);
                    }
                }
            }
            return self.read_named(&target, ids);
        }
        let tdims = self.model.cube_dimensions(&target)?;
        let mut ids = Vec::with_capacity(tdims.len());
        // Another cube, at a calculated member of a dimension it has too:
        // the member's formula worked out in that cube, the cells it reads
        // that cube's (the reference server: a difference of two versions
        // looked up in a cube of rates is the difference of their rates).
        let mut calculated = false;
        for d in &tdims {
            let key = NameKey::new(d.name());
            let of_dim = |m: &Mem| NameKey::new(self.hiers[m.h as usize].dim.name()) == key;
            let m = given.iter().rev().find(|m| of_dim(m)).copied().or_else(|| ctx.iter().find(|m| of_dim(m)).copied());
            let id = match m {
                Some(Mem { id: MId::Element(e), .. }) => e,
                Some(_) => {
                    calculated = true;
                    0
                }
                None => {
                    let h = d
                        .default_hierarchy()
                        .or_else(|| d.hierarchies().next())
                        .ok_or_else(|| err(format!("dimension '{}' has no hierarchy", d.name())))?;
                    h.roots()
                        .next()
                        .or_else(|| h.members().next())
                        .ok_or_else(|| err(format!("dimension '{}' is empty", d.name())))?
                }
            };
            ids.push(id);
        }
        if calculated {
            let at = tdims
                .iter()
                .zip(&ids)
                .map(|(d, id)| {
                    let key = NameKey::new(d.name());
                    self.dims.iter().position(|q| NameKey::new(q.name()) == key).ok_or(*id)
                })
                .collect();
            let c = self.apply_tuple(ctx, &given);
            self.elsewhere = Some(Elsewhere { cube: target, at });
            let v = self.cell_unmasked(&c);
            self.elsewhere = None;
            return v;
        }
        self.read_named(&target, ids)
    }

    pub(super) fn flag(v: &V) -> Option<String> {
        match v {
            V::Flag(f) => Some(f.clone()),
            V::Str(s) => Some(s.to_ascii_uppercase()),
            _ => None,
        }
    }

    /// More functions, kept out of `call` so its stack frame stays small
    /// (expressions nest deeply).
    #[inline(never)]
    pub(super) fn call_more(
        &mut self,
        name: &FnName,
        args: &[Expr],
        ctx: &[Mem],
        limit: Option<usize>,
    ) -> Result<Option<V>> {
        // (A name that is no function's: `call` says so.)
        let Some(func) = name.func() else { return Ok(None) };
        let lname = func.name();
        let need = |n: usize| {
            if args.len() < n {
                Err(err(format!("{name}() expects at least {n} argument(s)")))
            } else {
                Ok(())
            }
        };
        Ok(Some(match func {
            Func::Topsum | Func::Toppercent | Func::Bottomsum | Func::Bottompercent => {
                // Ordered by value (descending for TOP), taken until the
                // running total reaches the target (the item crossing it
                // included); the target of the PERCENT forms is that
                // percentage of the set's total.
                need(3)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let target = Self::num(&self.eval_scalar(&args[1], ctx)?);
                let mut keyed = Vec::with_capacity(set.len());
                for t in set {
                    let c = self.apply_tuple(ctx, &t);
                    keyed.push((Self::num(&self.eval_scalar(&args[2], &c)?), t));
                }
                let top = lname.starts_with("top");
                if top {
                    keyed.sort_by(|a, b| b.0.total_cmp(&a.0));
                } else {
                    keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
                }
                let goal = if lname.ends_with("percent") {
                    keyed.iter().map(|(v, _)| *v).sum::<f64>() * target / 100.0
                } else {
                    target
                };
                let mut out = Vec::new();
                let mut running = 0.0;
                for (v, t) in keyed {
                    if (top && running >= goal) || (!top && running >= goal && !out.is_empty()) {
                        break;
                    }
                    running += v;
                    out.push(t);
                }
                V::Set(self.secure(out, limit))
            }
            // Without a level there is no time dimension to follow: a member
            // that is not there.
            Func::Periodstodate | Func::Openingperiod | Func::Closingperiod if args.is_empty() => V::Member(None),
            Func::Periodstodate | Func::Openingperiod | Func::Closingperiod => {
                need(1)?;
                let lv = self.eval(&args[0], ctx, None)?;
                let V::Level(h, depth) = lv else {
                    return Err(err(format!("{}() expects a level", name.to_ascii_uppercase())));
                };
                let m = match args.get(1) {
                    Some(a) => {
                        let v = self.eval(a, ctx, None)?;
                        self.to_member(v)?
                    }
                    None => self.current_member(h, ctx),
                };
                let Some(m) = m else {
                    return Ok(Some(if lname == "periodstodate" { V::Set(vec![]) } else { V::Member(None) }));
                };
                if lname == "periodstodate" {
                    // From the first period under the member's ancestor at
                    // the level, through the member.
                    let mut anc = m;
                    while self.mdepth(anc) > depth {
                        match self.parent(anc) {
                            Some(p) => anc = p,
                            None => break,
                        }
                    }
                    let mut out = Vec::new();
                    for x in self.descendants(anc, "SELF", Some(self.mdepth(m)), usize::MAX) {
                        let stop = x.same_element(&m);
                        out.push(vec![x]);
                        if stop {
                            break;
                        }
                    }
                    V::Set(self.secure(out, limit))
                } else {
                    let under = self.descendants(m, "SELF", Some(depth), usize::MAX);
                    V::Member(if lname == "openingperiod" { under.first().copied() } else { under.last().copied() })
                }
            }
            // The member of another hierarchy that is the same element (by
            // name): a leaf seen through an alternate hierarchy, say.
            Func::Linkmember => {
                need(2)?;
                let m = self.eval(&args[0], ctx, None)?;
                let Some(m) = self.to_member(m)? else { return Ok(Some(V::Member(None))) };
                let V::Hier(h) = self.eval(&args[1], ctx, None)? else {
                    return Err(err("LinkMember() expects a hierarchy"));
                };
                let name = match m.id {
                    MId::Element(e) => self.hiers[m.h as usize].dim.element_name(e).to_string(),
                    MId::Calc(_) => return Ok(Some(V::Member(None))),
                };
                V::Member(self.find_member(h, &name).filter(|x| matches!(x.id, MId::Element(_))))
            }
            // A number as text in a format (`#,##0.00`, `0.0%`, ...); text as it is.
            Func::Format => {
                need(2)?;
                let v = self.eval_scalar(&args[0], ctx)?;
                let f = Self::text(&self.eval_scalar(&args[1], ctx)?);
                V::Str(match v {
                    V::Num(n) => crate::mdx::format::format_number(n, &f),
                    V::Empty => String::new(),
                    other => Self::text(&other),
                })
            }
            Func::Cousin => {
                need(2)?;
                let a = self.eval(&args[0], ctx, None)?;
                let b = self.eval(&args[1], ctx, None)?;
                let (Some(m), Some(anc)) = (self.to_member(a)?, self.to_member(b)?) else {
                    return Ok(Some(V::Member(None)));
                };
                // The member at the same position under the other ancestor.
                let (depth, top) = (self.mdepth(m), self.mdepth(anc));
                let mut own = m;
                while self.mdepth(own) > top {
                    match self.parent(own) {
                        Some(p) => own = p,
                        None => return Ok(Some(V::Member(None))),
                    }
                }
                let pos =
                    self.descendants(own, "SELF", Some(depth), usize::MAX).iter().position(|x| x.same_element(&m));
                V::Member(pos.and_then(|i| self.descendants(anc, "SELF", Some(depth), usize::MAX).get(i).copied()))
            }
            Func::Extract => {
                need(2)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let mut hs = Vec::new();
                for a in &args[1..] {
                    match self.eval(a, ctx, None)? {
                        V::Hier(h) => hs.push(h),
                        V::Member(Some(m)) => hs.push(m.h),
                        _ => return Err(err("EXTRACT() expects hierarchies")),
                    }
                }
                let mut out: Vec<Tuple> = Vec::new();
                let mut seen: std::collections::HashSet<Vec<(u16, MId)>> = std::collections::HashSet::new();
                for t in set {
                    let picked: Tuple = hs.iter().filter_map(|h| t.iter().find(|m| m.h == *h).copied()).collect();
                    if picked.len() == hs.len() && seen.insert(picked.iter().map(|m| (m.h, m.id)).collect()) {
                        out.push(picked);
                    }
                }
                V::Set(self.secure(out, limit))
            }
            Func::Drilldownlevel | Func::Drilluplevel => {
                need(1)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let level = match args.get(1) {
                    Some(a) => match self.eval(a, ctx, None)? {
                        V::Level(_, d) => Some(d),
                        _ => None,
                    },
                    None => None,
                };
                let depths: Vec<u32> = set.iter().filter_map(|t| t.first().map(|m| self.mdepth(*m))).collect();
                let deepest = depths.iter().copied().max().unwrap_or(0);
                let mut out = Vec::new();
                if lname == "drilldownlevel" {
                    // Members at the level (default: the deepest present) are
                    // followed by their children.
                    let at = level.unwrap_or(deepest);
                    for t in set {
                        let m = t.first().copied();
                        out.push(t.clone());
                        if let (1, Some(m)) = (t.len(), m) {
                            if self.mdepth(m) == at {
                                out.extend(self.children(m).into_iter().map(|c| vec![c]));
                            }
                        }
                    }
                } else {
                    // Members below the level (default: one above the deepest)
                    // are removed.
                    let keep_to = level.unwrap_or(deepest.saturating_sub(1));
                    out = set.into_iter().filter(|t| t.first().is_none_or(|m| self.mdepth(*m) <= keep_to)).collect();
                }
                V::Set(self.secure(out, limit))
            }
            Func::Ascendants => {
                need(1)?;
                let v = self.eval(&args[0], ctx, None)?;
                let mut out = Vec::new();
                let mut m = self.to_member(v)?;
                while let Some(x) = m {
                    out.push(vec![x]);
                    m = self.parent(x);
                }
                V::Set(self.secure(out, limit))
            }
            Func::Unorder => {
                // (Keeps the order: no benefit in reordering here.)
                need(1)?;
                let set = self.eval_set(&args[0], ctx, limit)?;
                V::Set(self.secure(set, limit))
            }
            // After the members of one parent, the query's members under it.
            Func::Addcalculatedmembers => {
                need(1)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let mut out: Vec<Tuple> = Vec::with_capacity(set.len());
                let parent_of = |me: &Self, t: &Tuple| match t.as_slice() {
                    [m] => Some((m.h, me.parent(*m))),
                    _ => None,
                };
                for (i, t) in set.iter().enumerate() {
                    out.push(t.clone());
                    let Some((h, parent)) = parent_of(self, t) else { continue };
                    if set.get(i + 1).is_some_and(|next| parent_of(self, next) == Some((h, parent))) {
                        continue;
                    }
                    for (c, calc) in self.calcs.iter().enumerate() {
                        let member = vec![Mem::calc(h, c as u32)];
                        let same = match (calc.parent, parent) {
                            (Some(a), Some(b)) => a.same_element(&b),
                            (None, None) => true,
                            _ => false,
                        };
                        if calc.meet.is_none() && calc.h == h && same && !set.contains(&member) {
                            out.push(member);
                        }
                    }
                }
                V::Set(self.secure(out, limit))
            }
            Func::Nametoset => {
                need(1)?;
                let s = Self::text(&self.eval_scalar(&args[0], ctx)?);
                let e = crate::mdx::parser::parse_expression(&s)
                    .map_err(|e| Error::Invalid(format!("MDX runtime error: NAMETOSET: {e}")))?;
                match self.eval(&e, ctx, None)? {
                    V::Member(Some(m)) => V::Set(self.secure(vec![vec![m]], limit)),
                    V::Member(None) => V::Set(vec![]),
                    _ => return Err(err("NAMETOSET() expects a member name")),
                }
            }
            Func::Isgeneration => {
                need(2)?;
                let v = self.eval(&args[0], ctx, None)?;
                let n = Self::num(&self.eval_scalar(&args[1], ctx)?) as i64;
                // Generations count from the leaves (0).
                V::Bool(self.to_member(v)?.is_some_and(|m| self.generation(m) as i64 == n))
            }
            Func::Distinctcount => {
                // Distinct tuples (like the reference server, without
                // evaluating their cells).
                need(1)?;
                let shared = self.shared_set(&args[0], ctx)?;
                let owned;
                let set: &[Tuple] = match &shared {
                    Some(set) => set,
                    None => {
                        owned = self.eval_set(&args[0], ctx, None)?;
                        &owned
                    }
                };
                // (By element: the parent a member was reached through
                // does not tell two of them apart.)
                let seen: std::collections::HashSet<Vec<(u16, MId)>> =
                    set.iter().map(|t| t.iter().map(|m| (m.h, m.id)).collect()).collect();
                V::Num(seen.len() as f64)
            }
            Func::Covariance | Func::Covariancen | Func::Correlation => {
                need(2)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let mut pairs = Vec::new();
                for t in &set {
                    let c = self.apply_tuple(ctx, t);
                    let y = self.eval_scalar(&args[1], &c)?;
                    let x = match args.get(2) {
                        Some(e) => self.eval_scalar(e, &c)?,
                        None => self.cell(&c)?,
                    };
                    if !matches!(y, V::Empty) && !matches!(x, V::Empty) {
                        pairs.push((Self::num(&y), Self::num(&x)));
                    }
                }
                let n = pairs.len() as f64;
                if pairs.is_empty() || (lname == "covariancen" && pairs.len() < 2) {
                    return Ok(Some(V::Empty));
                }
                let (my, mx) = (pairs.iter().map(|p| p.0).sum::<f64>() / n, pairs.iter().map(|p| p.1).sum::<f64>() / n);
                let sxy: f64 = pairs.iter().map(|(y, x)| (y - my) * (x - mx)).sum();
                match lname {
                    "covariance" => V::Num(sxy / n),
                    "covariancen" => V::Num(sxy / (n - 1.0)),
                    _ => {
                        let sy: f64 = pairs.iter().map(|(y, _)| (y - my) * (y - my)).sum::<f64>().sqrt();
                        let sx: f64 = pairs.iter().map(|(_, x)| (x - mx) * (x - mx)).sum::<f64>().sqrt();
                        if sy == 0.0 || sx == 0.0 {
                            V::Empty
                        } else {
                            V::Num(sxy / (sy * sx))
                        }
                    }
                }
            }
            Func::Exists => {
                // Tuples of the first set related to a tuple of the second: in
                // each hierarchy both have, the same member or one an ancestor
                // of the other (Microsoft MDX; not in the reference server).
                need(2)?;
                let a = self.eval_set(&args[0], ctx, None)?;
                let b = self.eval_set(&args[1], ctx, None)?;
                let related =
                    |x: &Mem, y: &Mem| x.same_element(y) || self.is_ancestor(*x, *y) || self.is_ancestor(*y, *x);
                let out: Vec<Tuple> = a
                    .into_iter()
                    .filter(|t| {
                        b.iter().any(|u| t.iter().all(|x| u.iter().filter(|y| y.h == x.h).all(|y| related(x, y))))
                    })
                    .collect();
                V::Set(self.secure(out, limit))
            }
            _ => return Ok(None),
        }))
    }

    pub(super) fn call(&mut self, name: &FnName, args: &[Expr], ctx: &[Mem], limit: Option<usize>) -> Result<V> {
        if let Some(v) = self.call_more(name, args, ctx, limit)? {
            return Ok(v);
        }
        let Some(func) = name.func() else { return Err(err(format!("unknown function '{name}'"))) };
        let lname = func.name();
        let need = |n: usize| {
            if args.len() < n {
                Err(err(format!("{name}() expects at least {n} argument(s)")))
            } else {
                Ok(())
            }
        };
        Ok(match func {
            // ----- sets -----
            Func::Filter => {
                need(2)?;
                // A condition that reads no cell needs nothing read ahead.
                let cond = member_condition(&args[1]).map(|h| h.map(<[IdPart]>::to_vec));
                // A set of the query's or a kept one is walked where it is
                // held; the tuples that pass are copied.
                if let Some(set) = self.shared_set(&args[0], ctx)? {
                    // What passes is the same wherever the context outside
                    // the set's hierarchies is: worked out once there, as an
                    // ordered set is. (A member counting the items of a set
                    // of 20,000 over a threshold filtered the set again in
                    // each of 100 cells: 0.76 s.)
                    let mut key = self.kept_key(&set, Some(&args[1]), 30, ctx);
                    if let Some(k) = &key {
                        if self.collecting.is_some() {
                            if !self.noted.insert(k.clone()) {
                                return Ok(V::Set(Vec::new()));
                            }
                            if limit.is_some() {
                                key = None;
                            }
                        } else if let Some((_, out)) = self.kept_sets.get(k) {
                            // (As much of it as is asked for; all of it
                            // where elements are hidden from the user.)
                            let n =
                                if self.secured { out.len() } else { limit.map_or(out.len(), |l| l.min(out.len())) };
                            let out = out[..n].iter().map(|&i| set[i as usize].clone()).collect();
                            return Ok(V::Set(self.secure(out, limit)));
                        }
                    }
                    // Asked for up to a limit (its first item): as far as
                    // the limit, and what is found is kept for the same
                    // asked again at the key. (The first that passes of
                    // 30,000, at each of 200 cells: the cells of all 30,000
                    // were read ahead each time, 1.4 s.) Not where elements
                    // are hidden from the user.
                    let upto = limit;
                    let firsts = key.clone().filter(|_| limit.is_some() && !self.secured);
                    if let (Some(k), Some(l)) = (&firsts, limit) {
                        if let Some((_, found, all)) = self.limited.get(k) {
                            if *all || found.len() >= l {
                                return Ok(V::Set(found[..l.min(found.len())].to_vec()));
                            }
                        }
                    }
                    if limit.is_some() {
                        key = None;
                    }
                    let pred = args[1].clone();
                    let mut out = Vec::new();
                    // (Where in the set the tuples that pass are: what is kept.)
                    let mut passed: Vec<u32> = Vec::new();
                    // (Cells are read ahead for as many tuples as the limit
                    // may need, four times as many each time it was not
                    // enough.)
                    let (mut at, mut step) = (0, upto.map_or(set.len(), |l| l.saturating_mul(4).max(8)));
                    // While cells are noted every one reads as empty and
                    // nothing passes: the cells of the first tuples are
                    // noted, not those of the whole set. (At each of 200
                    // cells a filter asked for its first of 30,000 noted
                    // them all: 0.4 ms a cell.)
                    let end = match (upto, &self.collecting) {
                        (Some(l), Some(_)) => set.len().min(l.saturating_mul(4).max(16)),
                        _ => set.len(),
                    };
                    while at < end && upto.is_none_or(|l| out.len() < l) {
                        let part = &set[at..end.min(at.saturating_add(step))];
                        if cond.is_none() {
                            self.prefetch_for(part, ctx, |me, c| me.eval_scalar(&pred, c).map(|_| ()))?;
                        }
                        for (i, t) in part.iter().enumerate() {
                            if upto.is_some_and(|l| out.len() >= l) {
                                break;
                            }
                            let c = self.apply_tuple(ctx, t);
                            if Self::truthy(&self.eval_scalar(&args[1], &c)?) {
                                out.push(t.clone());
                                passed.push((at + i) as u32);
                            }
                        }
                        at += part.len();
                        step = step.saturating_mul(4);
                    }
                    if let (Some(k), Some(l), None) = (firsts, upto, &self.collecting) {
                        self.limited.insert(k, (set.clone(), Arc::new(out.clone()), out.len() < l));
                    }
                    self.keep_set(key.map(|k| (k, set.clone())), &passed);
                    return Ok(V::Set(self.secure(out, limit)));
                }
                // (Under a limit the set is asked for as far as is needed:
                // see `pull_first`.)
                let mut ask = self.pull_first(&args[0], limit);
                let mut set = self.eval_set(&args[0], ctx, ask)?;
                let pred = args[1].clone();
                // (Under a limit, cells are read ahead as the tuples are
                // reached: see below.)
                if cond.is_none() && limit.is_none() {
                    self.prefetch_for(&set, ctx, |me, c| me.eval_scalar(&pred, c).map(|_| ()))?;
                }
                // A condition on one hierarchy's current member alone (or on
                // none) is asked once per member of it. (A filter of 100
                // sides by 3,000 items on the side's region asked 300,000
                // times: 0.41 s.)
                let by: Option<Option<u16>> = match &cond {
                    _ if self.opts.cell_by_cell => None,
                    None => None,
                    Some(None) => Some(None),
                    Some(Some(parts)) => {
                        let current = Expr::Method {
                            target: Box::new(Expr::Id(parts.clone())),
                            name: "CurrentMember".into(),
                            args: None,
                        };
                        match self.eval(&current, ctx, None) {
                            Ok(V::Member(Some(m))) => Some(Some(m.h)),
                            _ => None,
                        }
                    }
                };
                let mut asked: HashMap<Option<Mem>, bool> = HashMap::default();
                // (While cells are noted nothing passes: the cells of the
                // first tuples are noted, as above.)
                let noting = match (limit, &self.collecting) {
                    (Some(l), Some(_)) => l.saturating_mul(4).max(16),
                    _ => usize::MAX,
                };
                let out = loop {
                    let mut out = Vec::new();
                    let (mut ahead, mut step) = (0, limit.map_or(0, |l| l.saturating_mul(4).max(8)));
                    for (i, t) in set.iter().enumerate() {
                        if limit.is_some_and(|l| out.len() >= l) || i >= noting {
                            break; // short-circuit: the outer operator has enough
                        }
                        if limit.is_some() && cond.is_none() && i == ahead {
                            ahead = set.len().min(i.saturating_add(step));
                            step = step.saturating_mul(4);
                            self.prefetch_for(&set[i..ahead], ctx, |me, c| me.eval_scalar(&pred, c).map(|_| ()))?;
                        }
                        let t = t.clone();
                        let key = by.map(|h| h.and_then(|h| t.iter().find(|m| m.h == h).copied()));
                        let pass = match key.and_then(|k| asked.get(&k).copied()) {
                            Some(p) => p,
                            None => {
                                let c = self.apply_tuple(ctx, &t);
                                let p = Self::truthy(&self.eval_scalar(&args[1], &c)?);
                                if let Some(k) = key {
                                    asked.insert(k, p);
                                }
                                p
                            }
                        };
                        if pass {
                            out.push(t);
                        }
                    }
                    match Self::pull_more(ask, set.len(), out.len(), limit).filter(|_| self.collecting.is_none()) {
                        Some(more) => {
                            ask = more;
                            set = self.eval_set(&args[0], ctx, ask)?;
                        }
                        None => break out,
                    }
                };
                V::Set(self.secure(out, limit))
            }
            Func::Head => {
                need(1)?;
                let n = match args.get(1) {
                    Some(a) => Self::num(&self.count_arg(a, ctx)?).max(0.0) as usize,
                    None => 1,
                };
                let n = limit.map_or(n, |l| l.min(n));
                V::Set(self.eval_set(&args[0], ctx, Some(n))?)
            }
            Func::Tail => {
                need(1)?;
                let n = match args.get(1) {
                    Some(a) => Self::num(&self.count_arg(a, ctx)?).max(0.0) as usize,
                    None => 1,
                };
                let shared = self.shared_set(&args[0], ctx)?;
                let owned;
                let s: &[Tuple] = match &shared {
                    Some(set) => set,
                    None => {
                        owned = self.eval_set(&args[0], ctx, None)?;
                        &owned
                    }
                };
                let start = s.len().saturating_sub(n);
                V::Set(self.secure(s[start..].to_vec(), limit))
            }
            Func::Subset => {
                need(2)?;
                let start = Self::num(&self.eval_scalar(&args[1], ctx)?);
                let count = match args.get(2) {
                    Some(a) => Some(place_asked(Self::num(&self.eval_scalar(a, ctx)?), "SUBSET", 305)?),
                    None => None,
                };
                // (Before the first there is nothing.)
                if start < 0.0 {
                    return Ok(V::Set(vec![]));
                }
                let start = start as usize;
                let inner_limit = count.map(|c| start.saturating_add(limit.map_or(c, |l| l.min(c))));
                let shared = self.shared_set(&args[0], ctx)?;
                let owned;
                let s: &[Tuple] = match &shared {
                    Some(set) => set,
                    None => {
                        owned = self.eval_set(&args[0], ctx, inner_limit)?;
                        &owned
                    }
                };
                let end = count.map_or(s.len(), |c| start.saturating_add(c).min(s.len()));
                V::Set(self.secure(s.get(start.min(s.len())..end).unwrap_or(&[]).to_vec(), limit))
            }
            Func::Order => {
                need(2)?;
                let desc = match args.get(2) {
                    Some(a) => {
                        let f = self.eval(a, ctx, None)?;
                        matches!(Self::flag(&f).as_deref(), Some("DESC" | "BDESC"))
                    }
                    None => false,
                };
                let hierarchical = match args.get(2) {
                    Some(a) => !matches!(Self::flag(&self.eval(a, ctx, None)?).as_deref(), Some("BASC" | "BDESC")),
                    None => true,
                };
                let tag = 10 + u8::from(desc) * 2 + u8::from(hierarchical);
                let (key, set) = match self.kept_set(&args[0], Some(&args[1]), tag, ctx, limit)? {
                    Kept::Done(out) => return Ok(V::Set(self.secure(out, limit))),
                    // (A set held elsewhere is ordered where it is: its
                    // tuples' places are, and the tuples asked for copied.
                    // A copy of the whole set was made first, a vector a
                    // tuple, and another of the result to keep it.)
                    Kept::Compute(key, set) => (key, SetRead::Shared(set)),
                    Kept::Not => (None, SetRead::Own(self.eval_set(&args[0], ctx, None)?)),
                };
                let key_expr = args[1].clone();
                if member_condition(&key_expr).is_none() {
                    self.prefetch_for(&set, ctx, |me, c| me.eval_scalar(&key_expr, c).map(|_| ()))?;
                }
                let mut values = Vec::with_capacity(set.len());
                for t in set.iter() {
                    let c = self.apply_tuple(ctx, t);
                    values.push(self.eval_scalar(&args[1], &c)?);
                }
                let cmp = |a: &V, b: &V| {
                    let o = compare(a, b, false).unwrap_or(std::cmp::Ordering::Equal);
                    if desc {
                        o.reverse()
                    } else {
                        o
                    }
                };
                let places = if hierarchical {
                    self.order_hierarchically(&set, values, &key_expr, ctx, desc)?
                } else {
                    let mut places: Vec<u32> = (0..set.len() as u32).collect();
                    places.sort_by(|a, b| cmp(&values[*a as usize], &values[*b as usize]));
                    places
                };
                self.keep_set(key, &places);
                // (All of them where elements are hidden from the user:
                // they go before the limit counts.)
                let upto = if self.secured { places.len() } else { limit.unwrap_or(places.len()) };
                V::Set(self.secure(placed(set, &places, upto), limit))
            }
            Func::Topcount | Func::Bottomcount => {
                need(2)?;
                let n = place_asked(Self::num(&self.eval_scalar(&args[1], ctx)?), &lname.to_ascii_uppercase(), 174)?;
                // Without a value to order by: the first n as they come
                // for the top, the last n, the last first, for the bottom
                // (the reference server; they were ordered by the cell
                // each stands at).
                if args.len() == 2 {
                    // (The top: no more of the set than its first n is
                    // asked for, unless elements may be hidden in it.)
                    let ask = (lname == "topcount" && !self.secured).then_some(n);
                    let mut out = self.eval_set(&args[0], ctx, ask)?;
                    if lname == "bottomcount" {
                        out.reverse();
                    }
                    out.truncate(n);
                    return Ok(V::Set(self.secure(out, limit)));
                }
                // (Kept in full order; each call takes its first n.)
                let tag = if lname == "topcount" { 20 } else { 21 };
                let (key, set) =
                    match self.kept_set(&args[0], args.get(2), tag, ctx, Some(limit.map_or(n, |l| l.min(n))))? {
                        Kept::Done(mut out) => {
                            out.truncate(n);
                            return Ok(V::Set(self.secure(out, limit)));
                        }
                        Kept::Compute(key, set) => (key, SetRead::Shared(set)),
                        Kept::Not => (None, SetRead::Own(self.eval_set(&args[0], ctx, None)?)),
                    };
                let value_expr = args.get(2).cloned();
                self.prefetch_for(&set, ctx, |me, c| match &value_expr {
                    Some(e) => me.eval_scalar(e, c).map(|_| ()),
                    None => me.cell(c).map(|_| ()),
                })?;
                let mut values = Vec::with_capacity(set.len());
                for t in set.iter() {
                    let c = self.apply_tuple(ctx, t);
                    let v = match args.get(2) {
                        Some(e) => self.eval_scalar(e, &c)?,
                        None => self.cell(&c)?,
                    };
                    values.push(Self::num(&v));
                }
                // The tuples' places in order of their values, equal ones
                // as they stand in the set. (The tuples were sorted, a
                // copy of a set held elsewhere, and the result copied again
                // to keep it.)
                let top = lname == "topcount";
                let by = |a: &u32, b: &u32| {
                    let (x, y) = (values[*a as usize], values[*b as usize]);
                    (if top { y.total_cmp(&x) } else { x.total_cmp(&y) }).then(a.cmp(b))
                };
                let mut places: Vec<u32> = (0..set.len() as u32).collect();
                if key.is_none() && n < places.len() {
                    // Not kept: the first n are found and ordered, not all.
                    if n > 0 {
                        places.select_nth_unstable_by(n - 1, by);
                    }
                    places.truncate(n);
                }
                places.sort_unstable_by(by);
                self.keep_set(key, &places);
                V::Set(self.secure(placed(set, &places, n), limit))
            }
            Func::Hierarchize => {
                need(1)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let post = match args.get(1) {
                    Some(a) => Self::flag(&self.eval(a, ctx, None)?).as_deref() == Some("POST"),
                    None => false,
                };
                let mut orders: HashMap<u16, Arc<HashMap<ElementId, usize>>> = HashMap::default();
                let mut keyed: Vec<(Vec<(usize, u32)>, Tuple)> = Vec::with_capacity(set.len());
                for t in set {
                    let mut key = Vec::with_capacity(t.len());
                    for m in &t {
                        let ord = match orders.get(&m.h) {
                            Some(ord) => ord,
                            None => {
                                let ord = match self.hier_orders.get(&m.h) {
                                    Some(ord) => ord.clone(),
                                    None => {
                                        let ord = Arc::new(self.hier_order(m.h));
                                        self.hier_orders.insert(m.h, ord.clone());
                                        ord
                                    }
                                };
                                orders.entry(m.h).or_insert(ord)
                            }
                        };
                        let pos = match m.id {
                            MId::Element(e) => ord.get(&e).copied().unwrap_or(usize::MAX),
                            MId::Calc(c) => usize::MAX - 1_000_000 + c as usize,
                        };
                        let d = self.mdepth(*m);
                        key.push((pos, if post { u32::MAX - d } else { d }));
                    }
                    keyed.push((key, t));
                }
                if post {
                    // Children before parents: sort by subtree end.
                    keyed.sort_by(|a, b| {
                        let ka: Vec<_> = a.0.iter().map(|(p, d)| (*p, *d)).collect();
                        let kb: Vec<_> = b.0.iter().map(|(p, d)| (*p, *d)).collect();
                        ka.cmp(&kb)
                    });
                    let mut result: Vec<Tuple> = Vec::new();
                    let mut pending: Vec<Tuple> = Vec::new();
                    for (_, t) in keyed {
                        while let Some(top) = pending.last() {
                            if top.len() == 1 && t.len() == 1 && self.is_ancestor(top[0], t[0]) {
                                break;
                            }
                            result.push(pending.pop().unwrap());
                        }
                        pending.push(t);
                    }
                    while let Some(p) = pending.pop() {
                        result.push(p);
                    }
                    V::Set(self.secure(result, limit))
                } else {
                    let places = |k: &(Vec<(usize, u32)>, Tuple), l: &(Vec<(usize, u32)>, Tuple)| {
                        k.0.iter().map(|x| x.0).cmp(l.0.iter().map(|x| x.0))
                    };
                    // The first of them asked for: those are found, then
                    // put in order (tuples at the same place stay as they
                    // came, as when all are put in order).
                    match limit.filter(|l| !self.secured && *l > 0 && *l < keyed.len()) {
                        Some(l) => {
                            let mut numbered: Vec<(usize, (Vec<(usize, u32)>, Tuple))> =
                                keyed.into_iter().enumerate().collect();
                            let cmp = |a: &(usize, (Vec<(usize, u32)>, Tuple)),
                                       b: &(usize, (Vec<(usize, u32)>, Tuple))| {
                                places(&a.1, &b.1).then(a.0.cmp(&b.0))
                            };
                            numbered.select_nth_unstable_by(l - 1, cmp);
                            numbered.truncate(l);
                            numbered.sort_unstable_by(cmp);
                            keyed = numbered.into_iter().map(|(_, k)| k).collect();
                        }
                        None => keyed.sort_by(places),
                    }
                    V::Set(self.secure(keyed.into_iter().map(|(_, t)| t).collect(), limit))
                }
            }
            Func::Distinct => {
                need(1)?;
                let mut ask = self.pull_first(&args[0], limit);
                let out = loop {
                    let s = self.eval_set(&args[0], ctx, ask)?;
                    let got = s.len();
                    let out = union(s, vec![], false, false);
                    match Self::pull_more(ask, got, out.len(), limit) {
                        Some(more) => ask = more,
                        None => break out,
                    }
                };
                V::Set(self.secure(out, limit))
            }
            Func::Union => {
                need(2)?;
                let all = args.last().and_then(|a| {
                    matches!(a, Expr::Id(p) if p.len() == 1 && p[0].name.eq_ignore_ascii_case("ALL")).then_some(())
                });
                let parts: Vec<&Expr> = args[..args.len() - usize::from(all.is_some())].iter().collect();
                let out = self.union_of(&parts, all.is_some(), ctx, limit)?;
                V::Set(self.secure(out, limit))
            }
            Func::Except | Func::Intersect => {
                need(2)?;
                // The first set read where it is held (a set of the query's);
                // a short second set compared tuple by tuple instead of
                // hashed. (`Except` of a set of 20,000 and the current
                // member, at each of 1,000 cells: the set copied and every
                // tuple of it hashed, 1.9 s.)
                // (One made here is asked for as far as is needed: see
                // `pull_first`.)
                let shared = self.shared_set(&args[0], ctx)?;
                let mut ask = if shared.is_some() { None } else { self.pull_first(&args[0], limit) };
                let mut a = match shared {
                    Some(set) => SetRead::Shared(set),
                    None => SetRead::Own(self.eval_set(&args[0], ctx, ask)?),
                };
                let b = self.eval_set(&args[1], ctx, None)?;
                let of = |t: &Tuple| t.iter().map(|m| m.h).collect::<Vec<_>>();
                if let (Some(x), Some(y)) = (a.first(), b.first()) {
                    if of(x) != of(y) {
                        return Err(err(format!("{}: the sets are of other hierarchies", name.to_ascii_uppercase())));
                    }
                }
                let keep = lname == "intersect";
                let every = args
                    .get(2)
                    .is_some_and(|e| matches!(e, Expr::Id(p) if p.len() == 1 && p[0].name.eq_ignore_ascii_case("ALL")));
                // What is left of a set with no tuple twice has none twice:
                // known once for a set of the query's. (Tuples of two
                // hierarchies were hashed again at every cell: 2 ms a cell
                // for 30,000, four times what members took.) Otherwise the
                // first of each tuple is kept as they come, and no more
                // than are asked for.
                // (Tuples compared by element: see `ByElement`.)
                let b: Vec<ByElement<'_>> = b.iter().map(|t| ByElement(t)).collect();
                let hashed: std::collections::HashSet<ByElement<'_>> =
                    if b.len() <= 8 { Default::default() } else { b.iter().copied().collect() };
                let out = loop {
                    let distinct = every
                        || match &a {
                            SetRead::Shared(set) => self.distinct(set),
                            SetRead::Own(set) => all_different(set),
                        };
                    let mut seen: std::collections::HashSet<ByElement<'_>> = Default::default();
                    let mut out: Vec<Tuple> = Vec::new();
                    for t in a.iter() {
                        if limit.is_some_and(|l| out.len() >= l) {
                            break;
                        }
                        let key = ByElement(t);
                        let there = if b.len() <= 8 { b.contains(&key) } else { hashed.contains(&key) };
                        if there == keep && (distinct || seen.insert(key)) {
                            out.push(t.clone());
                        }
                    }
                    drop(seen);
                    match Self::pull_more(ask, a.len(), out.len(), limit) {
                        Some(more) => {
                            ask = more;
                            a = SetRead::Own(self.eval_set(&args[0], ctx, ask)?);
                        }
                        None => break out,
                    }
                };
                V::Set(self.secure(out, limit))
            }
            Func::Crossjoin => {
                need(1)?;
                // (The first tuples of a product are of the first of each
                // set.)
                let mut acc = self.eval_set(&args[0], ctx, limit)?;
                for a in &args[1..] {
                    let s = self.eval_set(a, ctx, limit)?;
                    acc = crossjoin(&acc, &s, limit)?;
                }
                V::Set(self.secure(acc, limit))
            }
            Func::Nonemptycrossjoin => {
                need(1)?;
                let mut factors = Vec::new();
                for a in args {
                    self.factors(a, ctx, &mut factors)?;
                }
                let out = self.non_empty_tuples(factors, None, ctx, limit)?;
                V::Set(self.secure(out, limit))
            }
            Func::Nonempty => {
                need(1)?;
                let mut factors = Vec::new();
                self.factors(&args[0], ctx, &mut factors)?;
                let filter_set = match args.get(1) {
                    Some(a) => Some(self.eval_set(a, ctx, None)?),
                    None => None,
                };
                let out = self.non_empty_tuples(factors, filter_set, ctx, limit)?;
                V::Set(self.secure(out, limit))
            }
            Func::Generate => {
                need(2)?;
                // (A set of the query's is read where it is held.)
                let outer = self.set_to_read(&args[0], ctx)?;
                let all = args.get(2).is_some();
                // Text of each tuple, put together with the delimiter.
                let named_all =
                    matches!(args.get(2), Some(Expr::Id(p)) if p.len() == 1 && p[0].name.eq_ignore_ascii_case("ALL"));
                let of_text = match outer.first() {
                    None => all && !named_all,
                    Some(t) => {
                        let c = self.apply_tuple(ctx, t);
                        matches!(self.eval(&args[1], &c, Some(1))?, V::Str(_) | V::Num(_) | V::Bool(_))
                    }
                };
                if of_text {
                    let delimiter = match args.get(2) {
                        Some(a) => Self::text(&self.eval_scalar(a, ctx)?),
                        None => String::new(),
                    };
                    let mut made = String::new();
                    for (i, t) in outer.iter().enumerate() {
                        if i > 0 {
                            made.push_str(&delimiter);
                        }
                        let c = self.apply_tuple(ctx, t);
                        made.push_str(&Self::text(&self.eval_scalar(&args[1], &c)?));
                    }
                    return Ok(V::Str(made));
                }
                let mut out: Vec<Tuple> = Vec::new();
                // (The tuples seen so far, kept through the loop: gathered
                // anew for every tuple of the first set, 30,000 of them
                // hashed 450 million tuples. Each is held once, in the
                // order it came in: the set of those seen is what is given.
                // A copy of every tuple was kept beside the result.)
                let mut seen: indexmap::IndexSet<Tuple> = indexmap::IndexSet::new();
                for (i, t) in outer.iter().enumerate() {
                    crate::cancel::check_every(i, 64)?;
                    let c = self.apply_tuple(ctx, t);
                    // (With ALL every tuple counts towards a limit.)
                    let rest = if all { limit.map(|l| l.saturating_sub(out.len())) } else { None };
                    let s = self.eval_set(&args[1], &c, rest)?;
                    if all {
                        // (Generates of generates with ALL: a thousand times
                        // a million tuples were gathered until memory ran
                        // out, past the limit every other set keeps.)
                        super::check_size(out.len().saturating_add(s.len()), 1)?;
                        out.extend(s);
                    } else {
                        seen.extend(s);
                    }
                    if limit.is_some_and(|l| out.len().max(seen.len()) >= l) {
                        break;
                    }
                }
                if !all {
                    out = seen.into_iter().collect();
                }
                V::Set(self.secure(out, limit))
            }
            Func::Descendants => {
                need(1)?;
                let base = self.eval(&args[0], ctx, None)?;
                let roots: Vec<Mem> = self.to_set(base)?.into_iter().filter_map(|t| t.first().copied()).collect();
                let mut flag = "SELF_BEFORE_AFTER".to_string();
                let mut depth_arg: Option<V> = None;
                for a in &args[1..] {
                    let v = self.eval(a, ctx, None)?;
                    match v {
                        V::Flag(f) => flag = f,
                        V::Str(s) => flag = s.to_ascii_uppercase(),
                        V::Empty => {}
                        other => depth_arg = Some(other),
                    }
                }
                let mut out = Vec::new();
                // (As far as is asked for; all of them where elements are
                // hidden from the user.)
                let upto = limit.filter(|_| !self.secured).unwrap_or(usize::MAX);
                for r in roots {
                    if out.len() >= upto {
                        break;
                    }
                    let target = match &depth_arg {
                        Some(V::Level(_, d)) => Some(*d),
                        // (A distance past the deepest level reaches none.)
                        Some(v) => Some(self.mdepth(r).saturating_add(Self::num(v) as u32)),
                        None => None,
                    };
                    let f = if depth_arg.is_some() && args.len() == 2 { "SELF" } else { flag.as_str() };
                    out.extend(self.descendants(r, f, target, upto - out.len()).into_iter().map(|m| vec![m]));
                }
                V::Set(self.secure(out, limit))
            }
            Func::Ancestors | Func::Ancestor => {
                need(2)?;
                let m = self.eval(&args[0], ctx, None)?;
                let Some(m) = self.to_member(m)? else { return Ok(V::Member(None)) };
                let v = self.eval(&args[1], ctx, None)?;
                let target = match v {
                    V::Level(_, d) => d,
                    // (Above the root there is nothing.)
                    other => match self.mdepth(m).checked_sub(Self::num(&other) as u32) {
                        Some(target) => target,
                        None if lname == "ancestor" => return Ok(V::Member(None)),
                        None => return Ok(V::Set(vec![])),
                    },
                };
                let mut chain = Vec::new();
                if lname == "ancestor" && self.mdepth(m) == target {
                    return Ok(V::Member(Some(m)));
                }
                let mut cur = self.parent(m);
                while let Some(p) = cur {
                    if self.mdepth(p) >= target {
                        chain.push(p);
                    }
                    cur = self.parent(p);
                }
                if lname == "ancestor" {
                    V::Member(chain.into_iter().find(|p| self.mdepth(*p) == target))
                } else {
                    V::Set(self.secure(
                        chain.into_iter().filter(|p| self.mdepth(*p) == target).map(|p| vec![p]).collect(),
                        limit,
                    ))
                }
            }
            Func::Drilldownmember | Func::ExtDrilldownmember => {
                need(2)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let recursive = args
                    .iter()
                    .skip(2)
                    .any(|a| matches!(a, Expr::Id(p) if p.len() == 1 && p[0].name.eq_ignore_ascii_case("RECURSIVE")));
                let drill_all =
                    matches!(&args[1], Expr::Id(p) if p.len() == 1 && p[0].name.eq_ignore_ascii_case("ALL"));
                let targets: Vec<Tuple> = if drill_all { vec![] } else { self.eval_set(&args[1], ctx, None)? };
                let mut out = Vec::new();
                // (As far as is asked for; all of it where elements are
                // hidden from the user.)
                let upto = limit.filter(|_| !self.secured).unwrap_or(usize::MAX);
                for (i, t) in set.iter().enumerate() {
                    if out.len() >= upto {
                        break;
                    }
                    // A member already followed by one of its children is
                    // drilled down already: it is left as it is.
                    let open = t.len() == 1
                        && set.get(i + 1).is_some_and(|next| {
                            next.len() == 1
                                && next[0].h == t[0].h
                                && self.children(t[0]).iter().any(|c| c.same_element(&next[0]))
                        });
                    if open {
                        out.push(t.clone());
                    } else {
                        self.drill(t.clone(), &targets, drill_all, recursive, upto, &mut out);
                    }
                }
                V::Set(self.secure(out, limit))
            }
            Func::Drilldownmembertop | Func::Drilldownmemberbottom => {
                need(3)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let targets: Vec<Mem> =
                    self.eval_set(&args[1], ctx, None)?.into_iter().filter_map(|t| t.first().copied()).collect();
                let n = Self::num(&self.eval_scalar(&args[2], ctx)?).max(0.0) as usize;
                let top = lname.ends_with("top");
                let mut out = Vec::new();
                for t in set {
                    let m = t.first().copied().filter(|m| t.len() == 1 && targets.iter().any(|x| x.same_element(m)));
                    out.push(t);
                    if let Some(m) = m {
                        out.extend(self.ranked_children(m, n, args.get(3), top, ctx)?);
                    }
                }
                V::Set(self.secure(out, limit))
            }
            Func::Drilldownleveltop | Func::Drilldownlevelbottom => {
                need(2)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let n = Self::num(&self.eval_scalar(&args[1], ctx)?).max(0.0) as usize;
                let level = match args.get(2) {
                    Some(Expr::Null) | None => None,
                    Some(a) => match self.eval(a, ctx, None)? {
                        V::Level(_, d) => Some(d),
                        _ => None,
                    },
                };
                let deepest = set.iter().filter_map(|t| t.first().map(|m| self.mdepth(*m))).max().unwrap_or(0);
                let at = level.unwrap_or(deepest);
                let top = lname.ends_with("top");
                let mut out = Vec::new();
                for t in set {
                    let m = t.first().copied().filter(|m| t.len() == 1 && self.mdepth(*m) == at);
                    out.push(t);
                    if let Some(m) = m {
                        out.extend(self.ranked_children(m, n, args.get(3), top, ctx)?);
                    }
                }
                V::Set(self.secure(out, limit))
            }
            Func::Toggledrillstate => {
                // Drilled-down members (followed by a descendant) collapse; others drill down.
                need(2)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let targets: Vec<Mem> =
                    self.eval_set(&args[1], ctx, None)?.into_iter().filter_map(|t| t.first().copied()).collect();
                let mut out: Vec<Tuple> = Vec::new();
                let mut i = 0;
                while i < set.len() {
                    let t = set[i].clone();
                    i += 1;
                    let m = t.first().copied().filter(|m| t.len() == 1 && targets.iter().any(|x| x.same_element(m)));
                    out.push(t);
                    let Some(m) = m else { continue };
                    let below = |e: &Evaluator, x: &Tuple| x.len() == 1 && e.is_ancestor(m, x[0]);
                    if set.get(i).is_some_and(|x| below(self, x)) {
                        while set.get(i).is_some_and(|x| below(self, x)) {
                            i += 1;
                        }
                    } else {
                        out.extend(self.children(m).into_iter().map(|c| vec![c]));
                    }
                }
                V::Set(self.secure(out, limit))
            }
            Func::Drillupmember => {
                need(2)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let targets: Vec<Mem> =
                    self.eval_set(&args[1], ctx, None)?.into_iter().filter_map(|t| t.first().copied()).collect();
                let mut out: Vec<Tuple> = Vec::new();
                // (The single members kept so far, by element.)
                let mut kept: std::collections::HashSet<(u16, MId)> = std::collections::HashSet::new();
                for t in set {
                    let below = t.len() == 1
                        && targets.iter().any(|a| kept.contains(&(a.h, a.id)) && self.is_ancestor(*a, t[0]));
                    if !below {
                        if t.len() == 1 {
                            kept.insert((t[0].h, t[0].id));
                        }
                        out.push(t);
                    }
                }
                V::Set(self.secure(out, limit))
            }
            Func::Stripcalculatedmembers => {
                need(1)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let s = set.into_iter().filter(|t| t.iter().all(|m| matches!(m.id, MId::Element(_)))).collect();
                V::Set(self.secure(s, limit))
            }
            Func::Lastperiods => {
                need(1)?;
                let n = Self::num(&self.eval_scalar(&args[0], ctx)?) as i64;
                let m = match args.get(1) {
                    Some(a) => {
                        let v = self.eval(a, ctx, None)?;
                        self.to_member(v)?
                    }
                    None => None,
                };
                let Some(m) = m else { return Ok(V::Member(None)) };
                let level = self.level(m.h, self.mdepth(m));
                let Some(i) = self.place_in_level(&level, m) else { return Ok(V::Set(vec![])) };
                let i = i as i64;
                let (lo, hi) = if n >= 0 { (i - n + 1, i) } else { (i, i.saturating_sub(n) - 1) };
                let lo = lo.max(0) as usize;
                let hi = (hi.max(-1) + 1).min(level.members.len() as i64) as usize;
                let s = if lo < hi { level.members[lo..hi].iter().map(|m| vec![*m]).collect() } else { vec![] };
                V::Set(self.secure(s, limit))
            }
            Func::Parallelperiod if args.is_empty() => V::Member(None),
            Func::Parallelperiod => {
                need(1)?;
                let lv = self.eval(&args[0], ctx, None)?;
                let n = match args.get(1) {
                    Some(a) => Self::num(&self.eval_scalar(a, ctx)?) as i64,
                    None => 1,
                };
                let m = match args.get(2) {
                    Some(a) => {
                        let v = self.eval(a, ctx, None)?;
                        self.to_member(v)?
                    }
                    None => match lv {
                        V::Level(h, _) => self.current_member(h, ctx),
                        _ => None,
                    },
                };
                let (Some(m), V::Level(_, target)) = (m, lv) else { return Ok(V::Member(None)) };
                // (Past either end of the level: the member itself, as on the
                // reference server; none above the level.)
                let within = self.mdepth(m) >= target;
                V::Member(self.parallel_period(m, target, n).or(within.then_some(m)))
            }
            Func::ExtSubsettoset => {
                need(2)?;
                let h = match self.eval(&args[0], ctx, None)? {
                    V::Hier(h) => h,
                    V::Member(Some(m)) => m.h,
                    _ => return Err(err(format!("{}SubsetToSet() expects a hierarchy", crate::compat::NAME_PREFIX))),
                };
                let name = Self::text(&self.eval_scalar(&args[1], ctx)?);
                // A scope argument ("PUBLIC" / "PRIVATE") is accepted; private subsets win.
                let subset = self.find_subset(h, &name).ok_or_else(|| Error::not_found("Subset", name.clone()))?;
                V::Set(self.subset_set(h, &subset, limit)?)
            }
            Func::ExtSubsetall => {
                need(1)?;
                let v = self.eval(&args[0], ctx, None)?;
                let h = match v {
                    V::Hier(h) => h,
                    V::Member(Some(m)) => m.h,
                    _ => return Err(err(format!("{}SubsetAll() expects a hierarchy", crate::compat::NAME_PREFIX))),
                };
                let s = self.h(h).members().map(|e| vec![Mem::el(h, e)]).collect();
                V::Set(self.secure(s, limit))
            }
            Func::ExtFilterbylevel => {
                need(2)?;
                // (Under a limit the set is asked for as far as is needed:
                // see `pull_first`.)
                let mut ask = self.pull_first(&args[0], limit);
                let mut set = self.eval_set(&args[0], ctx, ask)?;
                let mut levels = Vec::new();
                for a in &args[1..] {
                    levels.push(place_asked(
                        Self::num(&self.eval_scalar(a, ctx)?),
                        &crate::compat::FILTER_BY_LEVEL.to_ascii_uppercase(),
                        191,
                    )? as u32);
                }
                let s = loop {
                    let got = set.len();
                    let s: Vec<Tuple> = set
                        .into_iter()
                        .filter(|t| t.first().is_some_and(|m| levels.contains(&self.member_level_value(*m))))
                        .collect();
                    match Self::pull_more(ask, got, s.len(), limit) {
                        Some(more) => {
                            ask = more;
                            set = self.eval_set(&args[0], ctx, ask)?;
                        }
                        None => break s,
                    }
                };
                V::Set(self.secure(s, limit))
            }
            Func::ExtFilterbypattern => {
                need(2)?;
                let set = self.eval_set(&args[0], ctx, None)?;
                let pattern = Self::text(&self.eval_scalar(&args[1], ctx)?);
                let attr = match args.get(2) {
                    Some(a) => Some(Self::text(&self.eval_scalar(a, ctx)?)),
                    None => None,
                };
                let pattern = crate::name::Wildcard::new(&pattern);
                let mut s = Vec::new();
                for t in set {
                    let Some(m) = t.first() else { continue };
                    let text = match &attr {
                        Some(a) => self.text_to_match(*m, a)?,
                        None => self.member_name(*m),
                    };
                    if !text.is_empty() && pattern.matches(&text) {
                        s.push(t);
                    }
                }
                V::Set(self.secure(s, limit))
            }
            // The member at an index (from 0) of a member or a tuple.
            Func::ExtMember => {
                need(2)?;
                let i = Self::num(&self.eval_scalar(&args[1], ctx)?);
                let t: Tuple = match self.eval(&args[0], ctx, None)? {
                    V::Member(Some(m)) => vec![m],
                    V::Member(None) | V::Empty => vec![],
                    V::Tuple(t) => t,
                    V::Set(s) if s.len() <= 1 => s.into_iter().next().unwrap_or_default(),
                    _ => return Err(err(format!("{}Member expects a member or a tuple", crate::compat::NAME_PREFIX))),
                };
                V::Member(if i < 0.0 { None } else { t.get(i as usize).copied() })
            }
            Func::ExtSort | Func::ExtSortbyindex => {
                need(1)?;
                let mut set = self.eval_set(&args[0], ctx, None)?;
                let desc = match args.get(1) {
                    Some(a) => Self::flag(&self.eval(a, ctx, None)?).as_deref() == Some("DESC"),
                    None => false,
                };
                if lname == crate::compat::SORT {
                    set.sort_by_key(|t| t.first().map(|m| self.member_name(*m).to_lowercase()).unwrap_or_default());
                } else {
                    set.sort_by_key(|t| match t.first().map(|m| (m.h, m.id)) {
                        Some((h, MId::Element(e))) => self.h(h).index_of(e).unwrap_or(usize::MAX),
                        _ => usize::MAX,
                    });
                }
                if desc {
                    set.reverse();
                }
                V::Set(self.secure(set, limit))
            }
            Func::Lookupcube => {
                need(2)?;
                let cube = Self::text(&self.eval_scalar(&args[0], ctx)?);
                let text = Self::text(&self.eval_scalar(&args[1], ctx)?);
                let cube = format!("[{}]", cube.replace(']', "]]"));
                let src = if text.trim_start().starts_with('(') {
                    format!("{cube}.{text}")
                } else {
                    format!("{cube}.({text})")
                };
                let runtime = |e: Error| Error::Invalid(format!("MDX runtime error: LOOKUPCUBE: {e}"));
                let e = crate::mdx::parser::parse_expression(&src).map_err(runtime)?;
                self.eval_scalar(&e, ctx).map_err(runtime)?
            }
            Func::Strtoset | Func::Strtomember | Func::Strtotuple => {
                need(1)?;
                let s = Self::text(&self.eval_scalar(&args[0], ctx)?);
                // Failures inside the string are runtime errors (the reference server code 248).
                let runtime =
                    |e: Error| Error::Invalid(format!("MDX runtime error: {}: {e}", name.to_ascii_uppercase()));
                let e = crate::mdx::parser::parse_expression(&s).map_err(runtime)?;
                match self.eval(&e, ctx, limit).map_err(runtime)? {
                    // (Text that names no member is an error, not nothing.)
                    // (One that is hidden from the caller is none, as a member
                    // named in the query is; as one that is not there where
                    // unknown members are concealed.)
                    V::Member(None)
                        if func == Func::Strtomember
                            && (self.opts.conceal_unknown_members || !self.names_an_element(&e)?) =>
                    {
                        return Err(runtime(Error::not_found("Member", s.clone())))
                    }
                    v => v,
                }
            }
            // ----- values -----
            Func::Iif => {
                need(3)?;
                if Self::truthy(&self.eval_scalar(&args[0], ctx)?) {
                    self.eval(&args[1], ctx, limit)?
                } else {
                    self.eval(&args[2], ctx, limit)?
                }
            }
            Func::Coalesceempty => {
                need(1)?;
                for a in args {
                    // (A cell without text is empty; a text of none is a
                    // text.)
                    let found = self.eval(a, ctx, None)?;
                    let cell = matches!(found, V::Member(_) | V::Tuple(_));
                    let v = self.scalar(found, ctx)?;
                    if !(matches!(v, V::Empty) || cell && Self::is_empty(&v)) {
                        return Ok(v);
                    }
                }
                V::Empty
            }
            Func::Isempty => {
                need(1)?;
                of_values(func, &[self.eval_scalar(&args[0], ctx)?])
            }
            Func::Sum | Func::Aggregate | Func::Avg | Func::Min | Func::Max | Func::Count => {
                need(1)?;
                let shared = self.shared_set(&args[0], ctx)?;
                let owned;
                let set: &[Tuple] = match &shared {
                    Some(set) => set,
                    None => {
                        owned = self.eval_set(&args[0], ctx, None)?;
                        &owned
                    }
                };
                if lname == "aggregate" && args.len() == 1 {
                    if let Some(v) = self.aggregate_cell(set, ctx)? {
                        return Ok(v);
                    }
                }
                if lname == "count" {
                    let exclude = args.get(1).and_then(|a| match a {
                        Expr::Id(p) => Some(p[0].name.eq_ignore_ascii_case("EXCLUDEEMPTY")),
                        _ => None,
                    });
                    if exclude != Some(true) {
                        return Ok(V::Num(set.len() as f64));
                    }
                }
                // Over a set that is the same everywhere: once per context
                // outside the set's hierarchies.
                let tag = match lname {
                    "count" => 1,
                    "avg" => 2,
                    "min" => 3,
                    "max" => 4,
                    _ => 5,
                };
                let key = match &shared {
                    Some(s) => self.kept_key(s, args.get(1), tag, ctx),
                    None => None,
                };
                if let Some(k) = &key {
                    if self.collecting.is_some() {
                        if !self.noted.insert(k.clone()) {
                            return Ok(V::Empty);
                        }
                    } else if let Some((_, v)) = self.kept_aggregates.get(k) {
                        return Ok(v.clone());
                    }
                }
                let mut vals = Vec::new();
                for t in set {
                    let c = self.apply_tuple(ctx, t);
                    let v = match args.get(1) {
                        Some(e) if lname != "count" => self.eval_scalar(e, &c)?,
                        _ => self.cell(&c)?,
                    };
                    // (An empty string is an empty cell: `Count(set,
                    // EXCLUDEEMPTY)` over a string measure counted every
                    // tuple.)
                    let empty = if lname == "count" { Self::is_empty(&v) } else { matches!(v, V::Empty) };
                    if !empty {
                        vals.push(Self::num(&v));
                    }
                }
                let v = match lname {
                    "count" => V::Num(vals.len() as f64),
                    _ if vals.is_empty() => V::Empty,
                    "avg" => V::Num(vals.iter().sum::<f64>() / vals.len() as f64),
                    "min" => V::Num(vals.iter().copied().fold(f64::INFINITY, f64::min)),
                    "max" => V::Num(vals.iter().copied().fold(f64::NEG_INFINITY, f64::max)),
                    _ => V::Num(vals.iter().sum()),
                };
                if let (Some(k), Some(s), None) = (key, &shared, &self.collecting) {
                    self.kept_aggregates.insert(k, (s.clone(), v.clone()));
                }
                v
            }
            Func::Median
            | Func::Stdev
            | Func::Stddev
            | Func::Stdevp
            | Func::Stddevp
            | Func::Var
            | Func::Variance
            | Func::Varp
            | Func::Variancep => {
                need(1)?;
                let set = self.set_to_read(&args[0], ctx)?;
                // Over a set that is the same everywhere: once per context
                // outside the set's hierarchies, as a sum is. (The median
                // of a set of 20,000 was sorted out again in each of 100
                // cells: 0.33 s.)
                let shared = match &set {
                    SetRead::Shared(s) => Some(s.clone()),
                    _ => None,
                };
                let tag = match lname {
                    "median" => 40,
                    "stdev" | "stddev" => 41,
                    "stdevp" | "stddevp" => 42,
                    "var" | "variance" => 43,
                    _ => 44,
                };
                let key = match &shared {
                    Some(s) => self.kept_key(s, args.get(1), tag, ctx),
                    None => None,
                };
                if let Some(k) = &key {
                    if self.collecting.is_some() {
                        if !self.noted.insert(k.clone()) {
                            return Ok(V::Empty);
                        }
                    } else if let Some((_, v)) = self.kept_aggregates.get(k) {
                        return Ok(v.clone());
                    }
                }
                let mut vals = Vec::new();
                for t in set.iter() {
                    let c = self.apply_tuple(ctx, t);
                    let v = match args.get(1) {
                        Some(e) => self.eval_scalar(e, &c)?,
                        None => self.cell(&c)?,
                    };
                    // (An empty cell counts as 0, as on the reference server.)
                    vals.push(Self::num(&v));
                }
                let n = vals.len() as f64;
                let population = matches!(lname, "stdevp" | "stddevp" | "varp" | "variancep");
                let v = if vals.is_empty() {
                    V::Empty
                } else if lname == "median" {
                    vals.sort_by(f64::total_cmp);
                    let k = vals.len();
                    V::Num(if k % 2 == 1 { vals[k / 2] } else { (vals[k / 2 - 1] + vals[k / 2]) / 2.0 })
                } else if !population && vals.len() < 2 {
                    V::Empty
                } else {
                    let mean = vals.iter().sum::<f64>() / n;
                    let ss: f64 = vals.iter().map(|v| (v - mean) * (v - mean)).sum();
                    let var = ss / if population { n } else { n - 1.0 };
                    V::Num(if lname.starts_with("std") { var.sqrt() } else { var })
                };
                if let (Some(k), Some(s), None) = (key, &shared, &self.collecting) {
                    self.kept_aggregates.insert(k, (s.clone(), v.clone()));
                }
                v
            }
            Func::Isleaf => {
                need(1)?;
                let m = self.eval(&args[0], ctx, None)?;
                V::Bool(self.to_member(m)?.is_some_and(|m| self.children(m).is_empty()))
            }
            Func::Isancestor => {
                need(2)?;
                let a = self.eval(&args[0], ctx, None)?;
                let b = self.eval(&args[1], ctx, None)?;
                V::Bool(match (self.to_member(a)?, self.to_member(b)?) {
                    (Some(a), Some(b)) => self.is_ancestor(a, b),
                    _ => false,
                })
            }
            Func::Issibling => {
                need(2)?;
                let a = self.eval(&args[0], ctx, None)?;
                let b = self.eval(&args[1], ctx, None)?;
                // (A member is a sibling of itself, as on the reference server.)
                V::Bool(match (self.to_member(a)?, self.to_member(b)?) {
                    (Some(a), Some(b)) => a.same_element(&b) || self.siblings(a).contains(&b),
                    _ => false,
                })
            }
            Func::Rank => {
                need(2)?;
                let t = self.eval(&args[0], ctx, None)?;
                let t = self.to_tuple(t)?;
                let set = self.set_to_read(&args[1], ctx)?;
                if let SetRead::Shared(shared) = &set {
                    if let Some(r) = self.ranked(shared.clone(), args.get(2), ctx, &t)? {
                        return Ok(V::Num(r));
                    }
                }
                match args.get(2) {
                    None => V::Num(set.iter().position(|x| *x == t).map_or(0.0, |p| (p + 1) as f64)),
                    Some(e) => {
                        // Rank by value, descending; ties share a rank.
                        if !set.contains(&t) {
                            return Ok(V::Num(0.0));
                        }
                        let c = self.apply_tuple(ctx, &t);
                        let own = Self::num(&self.eval_scalar(e, &c)?);
                        let mut higher = 0;
                        for x in set.iter() {
                            let c = self.apply_tuple(ctx, x);
                            if Self::num(&self.eval_scalar(e, &c)?) > own {
                                higher += 1;
                            }
                        }
                        V::Num((higher + 1) as f64)
                    }
                }
            }
            Func::Membertostr | Func::Tupletostr => {
                need(1)?;
                let v = self.eval(&args[0], ctx, None)?;
                let t = self.to_tuple(v)?;
                let names: Vec<String> = t.iter().map(|m| self.unique_name_text(*m)).collect();
                V::Str(if names.len() == 1 { names[0].clone() } else { format!("({})", names.join(", ")) })
            }
            Func::Settostr => {
                need(1)?;
                let s = self.eval_set(&args[0], ctx, None)?;
                let items: Vec<String> = s
                    .iter()
                    .map(|t| {
                        let n: Vec<String> = t.iter().map(|m| self.unique_name_text(*m)).collect();
                        if n.len() == 1 {
                            n[0].clone()
                        } else {
                            format!("({})", n.join(", "))
                        }
                    })
                    .collect();
                V::Str(format!("{{{}}}", items.join(", ")))
            }
            Func::Escapemdxstringliteral => {
                need(1)?;
                V::Str(Self::text(&self.eval_scalar(&args[0], ctx)?).replace('\'', "''").replace('"', "\"\""))
            }
            Func::Escapemdxliteral => {
                need(1)?;
                V::Str(Self::text(&self.eval_scalar(&args[0], ctx)?).replace(']', "]]"))
            }
            Func::Abs | Func::Int | Func::Fix | Func::Sqr | Func::Sgn => {
                need(1)?;
                of_values(func, &[self.eval_scalar(&args[0], ctx)?])
            }
            Func::Round => {
                need(1)?;
                let n = self.eval_scalar(&args[0], ctx)?;
                match args.get(1) {
                    Some(a) => of_values(func, &[n, self.eval_scalar(a, ctx)?]),
                    None => of_values(func, &[n]),
                }
            }
            Func::Len => V::Num(
                Self::text(&self.eval_scalar(args.first().ok_or_else(|| err("Len() expects a string"))?, ctx)?)
                    .chars()
                    .count() as f64,
            ),
            Func::Ucase | Func::Lcase | Func::Trim | Func::Ltrim | Func::Rtrim => {
                need(1)?;
                let s = Self::text(&self.eval_scalar(&args[0], ctx)?);
                V::Str(match lname {
                    "ucase" => s.to_uppercase(),
                    "lcase" => s.to_lowercase(),
                    "trim" => s.trim().to_string(),
                    "ltrim" => s.trim_start().to_string(),
                    _ => s.trim_end().to_string(),
                })
            }
            Func::Left | Func::Right => {
                need(2)?;
                let s: Vec<char> = Self::text(&self.eval_scalar(&args[0], ctx)?).chars().collect();
                let n = (Self::num(&self.eval_scalar(&args[1], ctx)?).max(0.0) as usize).min(s.len());
                V::Str(if lname == "left" { s[..n].iter().collect() } else { s[s.len() - n..].iter().collect() })
            }
            Func::Mid => {
                need(2)?;
                let s: Vec<char> = Self::text(&self.eval_scalar(&args[0], ctx)?).chars().collect();
                let start = (Self::num(&self.eval_scalar(&args[1], ctx)?).max(1.0) as usize - 1).min(s.len());
                let len = match args.get(2) {
                    Some(a) => Self::num(&self.eval_scalar(a, ctx)?).max(0.0) as usize,
                    None => s.len(),
                };
                V::Str(s[start..start.saturating_add(len).min(s.len())].iter().collect())
            }
            Func::Instr => {
                need(2)?;
                // (From a place on, where one is named.)
                let (start, rest) = match args.len() {
                    0..=2 => (1.0, args),
                    _ => match self.eval_scalar(&args[0], ctx)? {
                        V::Str(_) => return Err(Error::invalid("INSTR: Incorrect parameter type(s) (rte 143)")),
                        start => (Self::num(&start), &args[1..]),
                    },
                };
                if start < 1.0 {
                    return Err(Error::invalid("INSTR: Start position must be greater than zero (rte 144)"));
                }
                let hay = Self::text(&self.eval_scalar(&rest[0], ctx)?);
                let needle = Self::text(&self.eval_scalar(&rest[1], ctx)?);
                let from = hay.char_indices().nth(start as usize - 1).map(|(b, _)| b);
                let found = from.and_then(|from| hay[from..].find(&needle).map(|b| from + b));
                V::Num(found.map_or(0.0, |b| (hay[..b].chars().count() + 1) as f64))
            }
            Func::Cstr | Func::Str => {
                V::Str(Self::text(&self.eval_scalar(args.first().ok_or_else(|| err("CStr() expects a value"))?, ctx)?))
            }
            // Text as an expression.
            Func::Strtovalue => {
                need(1)?;
                let text = Self::text(&self.eval_scalar(&args[0], ctx)?);
                let wrong = || Error::invalid("STRTOVALUE: Error in value expression: \"\"  (rte 336)");
                let e = crate::mdx::parser::parse_expression(&text).map_err(|_| wrong())?;
                match self.eval_scalar(&e, ctx) {
                    Err(Error::Invalid(_) | Error::NotFound { .. }) => return Err(wrong()),
                    done => done?,
                }
            }
            Func::Cdbl | Func::Val => {
                let v = self.eval_scalar(args.first().ok_or_else(|| err("CDbl() expects a value"))?, ctx)?;
                // (VAL: the number the text starts with.)
                V::Num(match &v {
                    V::Str(s) if func == Func::Val => leading_number(s),
                    v => Self::num(v),
                })
            }
            _ => return Err(err(format!("unknown function '{name}'"))),
        })
    }

    // ----- queries -----
}

/// Whether the tuples are single elements, no element twice (told by a bit
/// for each; `false`: not known).
pub(super) fn all_different(tuples: &[Tuple]) -> bool {
    let Some([first]) = tuples.first().map(|t| t.as_slice()) else { return tuples.is_empty() };
    let mut seen: Vec<u64> = Vec::new();
    tuples.iter().all(|t| match t.as_slice() {
        [Mem { h, id: MId::Element(e), .. }] if *h == first.h => {
            let (word, bit) = ((*e / 64) as usize, 1u64 << (*e % 64));
            if word >= seen.len() {
                seen.resize((word + 1).next_power_of_two(), 0);
            }
            let new = seen[word] & bit == 0;
            seen[word] |= bit;
            new
        }
        _ => false,
    })
}

/// A place or a count a function is given: one below 0 is an error of the
/// query.
fn place_asked(n: f64, function: &str, code: u32) -> Result<usize> {
    if n < 0.0 {
        return Err(Error::invalid(format!(
            "{function}: Numeric index \"{n}\" out of range for dimension:subset \"<2>\"  (rte {code})"
        )));
    }
    Ok(n as usize)
}

/// The number text starts with (0 where it starts with none).
fn leading_number(text: &str) -> f64 {
    let t = text.trim_start();
    let b = t.as_bytes();
    let mut end = usize::from(matches!(b.first(), Some(b'+' | b'-')));
    let digits = |mut at: usize| {
        while b.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        at
    };
    end = digits(end);
    if b.get(end) == Some(&b'.') {
        end = digits(end + 1);
    }
    if matches!(b.get(end), Some(b'e' | b'E')) {
        let sign = end + 1 + usize::from(matches!(b.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(sign);
        if exponent > sign {
            end = exponent;
        }
    }
    t[..end].parse().unwrap_or(0.0)
}
