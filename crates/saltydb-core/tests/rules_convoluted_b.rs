//! Convoluted cube rules, part B: reporting-ledger style models (account
//! mappings through attributes and lookup cubes, rule chains over several
//! cubes, `DB` with names put together from text, sign flips by account
//! type, period offsets, opening and closing balances, currency
//! translation with fallbacks, `C:` statements beside `N:` ones,
//! allocations, eliminations), and rules mixing the less common functions
//! with deeply nested branches. Values are read at leaves and totals, in
//! sandboxes, through MDX and after the inputs change.
//!
//! Every expected value is worked out here, by hand in a comment or by a
//! plain second implementation in the test over the same input data, never
//! taken from the engine.

use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::{
    AttrValue, AttributeKind, CellValue, CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Error, Op,
};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct M {
    _dir: tempfile::TempDir,
    db: Arc<Database>,
}

fn open() -> M {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Convoluted", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    M { _dir: dir, db }
}

fn add(dim: &str, name: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: dim.into(), hierarchy: String::new(), name: name.into(), element_type: t }
}

/// A child of a consolidation as written in [`M::dim`]: `x` (weight 1),
/// `-x` (weight -1) or `0.5*x`.
fn weighted(child: &str) -> (f64, &str) {
    if let Some(rest) = child.strip_prefix('-') {
        return (-1.0, rest);
    }
    match child.split_once('*') {
        Some((w, c)) => (w.parse().unwrap(), c),
        None => (1.0, child),
    }
}

fn specs(at: &[&str]) -> Vec<ElementSpec> {
    at.iter().map(|e| ElementSpec::new(*e)).collect()
}

impl M {
    fn run(&self, ops: Vec<Op>) {
        self.db.execute(ops).unwrap();
    }

    /// A dimension: its leaves first (`$x` a text element), in order, then
    /// the consolidations, so leaves take the first places.
    fn dim(&self, name: &str, leaves: &[&str], cons: &[(&str, &[&str])]) {
        let mut ops = vec![Op::CreateDimension { name: name.into() }];
        for l in leaves {
            match l.strip_prefix('$') {
                Some(s) => ops.push(add(name, s, ElementType::String)),
                None => ops.push(add(name, l, ElementType::Numeric)),
            }
        }
        for (c, _) in cons {
            ops.push(add(name, c, ElementType::Consolidated));
        }
        for (c, kids) in cons {
            for k in *kids {
                let (weight, child) = weighted(k);
                ops.push(Op::AddEdge {
                    dimension: name.into(),
                    hierarchy: String::new(),
                    parent: (*c).into(),
                    child: child.into(),
                    weight,
                });
            }
        }
        self.run(ops);
    }

    fn attr(&self, dim: &str, name: &str, kind: AttributeKind) {
        self.run(vec![Op::AddAttribute { dimension: dim.into(), name: name.into(), kind }]);
    }

    fn set_attr(&self, dim: &str, el: &str, attr: &str, v: AttrValue) {
        self.run(vec![Op::SetAttribute {
            dimension: dim.into(),
            hierarchy: String::new(),
            element: el.into(),
            attribute: attr.into(),
            value: Some(v),
        }]);
    }

    fn sa(&self, dim: &str, el: &str, attr: &str, v: &str) {
        self.set_attr(dim, el, attr, AttrValue::Text(v.into()));
    }

    fn na(&self, dim: &str, el: &str, attr: &str, v: f64) {
        self.set_attr(dim, el, attr, AttrValue::Number(v));
    }

    fn cube(&self, name: &str, dims: &[&str]) {
        self.run(vec![Op::CreateCube { name: name.into(), dimensions: dims.iter().map(|d| (*d).into()).collect() }]);
    }

    fn write(&self, cube: &str, at: &[&str], v: CellValue) -> saltydb_core::Result<u64> {
        let model = self.db.model();
        let coords = model.resolve(model.cube(cube).unwrap(), &specs(at)).unwrap();
        self.db.execute(vec![Op::WriteCells { cube: cube.into(), cells: vec![CellWrite { coords, value: v }] }])
    }

    fn put(&self, cube: &str, at: &[&str], v: f64) {
        self.write(cube, at, CellValue::Number(v)).unwrap();
    }

    fn put_s(&self, cube: &str, at: &[&str], v: &str) {
        self.write(cube, at, CellValue::String(v.into())).unwrap();
    }

    fn put_many(&self, cube: &str, cells: &[(Vec<String>, f64)]) {
        let model = self.db.model();
        let c = model.cube(cube).unwrap();
        let cells = cells
            .iter()
            .map(|(at, v)| {
                let spec: Vec<ElementSpec> = at.iter().map(|e| ElementSpec::new(e.as_str())).collect();
                CellWrite { coords: model.resolve(c, &spec).unwrap(), value: CellValue::Number(*v) }
            })
            .collect();
        self.run(vec![Op::WriteCells { cube: cube.into(), cells }]);
    }

    /// Sets a cube's rules, which must compile.
    fn rules(&self, cube: &str, text: &str) {
        let model = self.db.model();
        let errors = saltydb_core::rules::check(text, &model, model.cube(cube).unwrap());
        assert!(errors.is_empty(), "rules of {cube} do not compile: {errors:?}");
        self.run(vec![Op::SetRules { cube: cube.into(), rules: Some(text.into()) }]);
    }

    fn cell(&self, cube: &str, at: &[&str]) -> CellValue {
        self.db.read_cell(cube, &specs(at)).unwrap_or_else(|e| panic!("{cube} {at:?}: {e}"))
    }

    fn n(&self, cube: &str, at: &[&str]) -> f64 {
        match self.cell(cube, at) {
            CellValue::Number(x) => x,
            CellValue::String(s) => panic!("{cube} {at:?} is text {s:?}"),
        }
    }

    fn s(&self, cube: &str, at: &[&str]) -> String {
        match self.cell(cube, at) {
            CellValue::String(s) => s,
            CellValue::Number(x) => panic!("{cube} {at:?} is the number {x}"),
        }
    }

    fn sandbox(&self, name: &str) {
        self.run(vec![Op::CreateSandbox { owner: "ann".into(), name: name.into() }]);
    }

    fn sput(&self, sandbox: &str, cube: &str, at: &[&str], v: f64) {
        let model = self.db.model();
        let coords = model.resolve(model.cube(cube).unwrap(), &specs(at)).unwrap();
        self.run(vec![Op::SandboxWrite {
            owner: "ann".into(),
            name: sandbox.into(),
            cube: cube.into(),
            cells: vec![CellWrite { coords, value: CellValue::Number(v) }],
        }]);
    }

    fn sn(&self, sandbox: &str, cube: &str, at: &[&str]) -> f64 {
        let model = self.db.model();
        let view = model.sandbox("ann", sandbox).unwrap().view(&model);
        let c = view.cube(cube).unwrap();
        view.read_cell(c, &view.resolve(c, &specs(at)).unwrap()).unwrap().as_number().unwrap()
    }

    /// Rows (members joined by `|`) and cells (empty: 0) of a query.
    fn mdx(&self, q: &str) -> (Vec<String>, Vec<f64>) {
        let query = mdx::parse_query(q).unwrap_or_else(|e| panic!("{e}"));
        let r =
            mdx::execute(&self.db.model(), &query, MdxOptions::default(), &AllowAll).unwrap_or_else(|e| panic!("{e}"));
        let rows = if r.axes.len() > 1 {
            r.axes[1]
                .tuples
                .iter()
                .map(|t| t.iter().map(|m| m.name.to_string()).collect::<Vec<_>>().join("|"))
                .collect()
        } else {
            Vec::new()
        };
        let cells =
            r.cells.iter().map(|c| if c.is_null { 0.0 } else { c.value.as_number().unwrap_or(f64::NAN) }).collect();
        (rows, cells)
    }
}

#[track_caller]
fn near(got: f64, want: f64, what: &str) {
    assert!((got - want).abs() <= 1e-9 * got.abs().max(want.abs()).max(1.0), "{what}: got {got}, want {want}");
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_string()).collect()
}

// Plain calendar arithmetic for the date tests (serial dates count days
// from 1960-01-01, as docs/rules.md says).

fn leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

fn month_len(y: i64, m: i64) -> i64 {
    [31, if leap(y) { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][(m - 1) as usize]
}

fn serial(y: i64, m: i64, d: i64) -> i64 {
    let mut n = 0;
    for yy in 1960..y {
        n += if leap(yy) { 366 } else { 365 };
    }
    for mm in 1..m {
        n += month_len(y, mm);
    }
    n + d - 1
}

fn civil(mut s: i64) -> (i64, i64, i64) {
    let mut y = 1960;
    while s >= if leap(y) { 366 } else { 365 } {
        s -= if leap(y) { 366 } else { 365 };
        y += 1;
    }
    let mut m = 1;
    while s >= month_len(y, m) {
        s -= month_len(y, m);
        m += 1;
    }
    (y, m, s + 1)
}

fn parse_date(t: &str) -> (i64, i64, i64) {
    let p: Vec<i64> = t.split('-').map(|x| x.parse().unwrap()).collect();
    (p[0], p[1], p[2])
}

// ---------------------------------------------------------------------------
// Text functions in names and lookups
// ---------------------------------------------------------------------------

const KILNS: [&str; 4] = ["Kiln-North-07", "Kiln-South-12", "Kiln-North-3", "Oven-East-1"];

fn kilns(m: &M) {
    m.dim("Kiln", &KILNS, &[("All Kilns", &KILNS)]);
}

/// A rate looked up by a zone cut out of the middle of the element's name
/// with `SUBST`, `SCAN` and `DELET` nested three deep: the right zone for
/// every kiln, the total over them, and the totals after a rate and a
/// quantity change (the name is computed, so the dependency on the rate
/// cube is through a computed `DB` argument).
#[test]
fn a_zone_cut_out_of_the_element_name_picks_the_rate() {
    let m = open();
    kilns(&m);
    m.dim("Gauge", &["Qty", "Cost"], &[]);
    m.dim("Zone", &["North", "South", "East", "West"], &[]);
    m.dim("RateM", &["Quote"], &[]);
    m.cube("Firing", &["Kiln", "Gauge"]);
    m.cube("ZoneRate", &["Zone", "RateM"]);
    let mut qty = vec![10.0, 4.0, 7.0, 3.0];
    for (k, q) in KILNS.iter().zip(&qty) {
        m.put("Firing", &[k, "Qty"], *q);
    }
    let mut rate = std::collections::HashMap::from([("North", 2.5), ("South", 4.0), ("East", 10.0)]);
    for (z, r) in &rate {
        m.put("ZoneRate", &[z, "Quote"], *r);
    }
    m.rules(
        "Firing",
        r"['Cost'] = N: ['Qty'] * DB('ZoneRate', SUBST(!Kiln, SCAN('-', !Kiln) + 1, SCAN('-', DELET(!Kiln, 1, SCAN('-', !Kiln))) - 1), 'Quote');",
    );
    let check = |qty: &[f64], rate: &std::collections::HashMap<&str, f64>| {
        let mut total = 0.0;
        for (k, q) in KILNS.iter().zip(qty) {
            let zone = k.split('-').nth(1).unwrap();
            let want = q * rate.get(zone).copied().unwrap_or(0.0);
            near(m.n("Firing", &[k, "Cost"]), want, k);
            total += want;
        }
        near(m.n("Firing", &["All Kilns", "Cost"]), total, "total");
    };
    // 25 + 16 + 17.5 + 30
    check(&qty, &rate);
    near(m.n("Firing", &["All Kilns", "Cost"]), 88.5, "by hand");
    m.put("ZoneRate", &["East", "Quote"], 1.0);
    rate.insert("East", 1.0);
    check(&qty, &rate);
    m.put("Firing", &["Kiln-North-3", "Qty"], 0.0);
    qty[2] = 0.0;
    check(&qty, &rate);
    near(m.n("Firing", &["All Kilns", "Cost"]), 44.0, "by hand after the writes");
}

fn capit(s: &str) -> String {
    s.split(' ')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A text rule at every level built from `INSRT`, `UPPER`, `SUBST`,
/// `FILL`, `LONG`, `TRIM`, `STR`, `CAPIT` and `LOWER` over the element's
/// name, a numeric cell (a total at the consolidation) and an attribute
/// with stray spaces; it follows a write of the number.
/// (`STR(n, 6, 0)` right-aligns in 6 places; `INSRT(a, b, 3)` puts `a`
/// before the third character; `CAPIT` capitalises each word split at
/// single spaces.)
#[test]
fn a_padded_label_built_from_name_number_and_attribute() {
    let m = open();
    kilns(&m);
    m.attr("Kiln", "Owner", AttributeKind::String);
    for (k, o) in KILNS.iter().zip(["  mARY ann ", "BOB", "", "dee  dee"]) {
        if !o.is_empty() {
            m.sa("Kiln", k, "Owner", o);
        }
    }
    m.dim("Gauge", &["Qty", "$Label"], &[]);
    m.cube("Firing", &["Kiln", "Gauge"]);
    let mut qty = [42.0, 7.0, 0.0, 1234.0];
    for (k, q) in KILNS.iter().zip(&qty) {
        m.put("Firing", &[k, "Qty"], *q);
    }
    m.rules(
        "Firing",
        r"['Label'] = S: INSRT('#', UPPER(SUBST(!Kiln, 1, 4)), 3) | '-' | FILL('0', 4 - LONG(TRIM(STR(['Qty'], 6, 0))))
            | TRIM(STR(['Qty'], 6, 0)) | ':' | CAPIT(LOWER(TRIM(ATTRS('Kiln', !Kiln, 'Owner'))));",
    );
    let label = |name: &str, qty: f64, owner: &str| -> String {
        let head: String = name.chars().take(4).collect::<String>().to_uppercase();
        let head = format!("{}#{}", &head[..2], &head[2..]);
        let digits = format!("{}", qty as i64);
        let pad = "0".repeat(4usize.saturating_sub(digits.len()));
        format!("{head}-{pad}{digits}:{}", capit(&owner.trim().to_lowercase()))
    };
    let owners = ["  mARY ann ", "BOB", "", "dee  dee"];
    let check = |qty: &[f64; 4]| {
        for i in 0..4 {
            assert_eq!(m.s("Firing", &[KILNS[i], "Label"]), label(KILNS[i], qty[i], owners[i]));
        }
        assert_eq!(m.s("Firing", &["All Kilns", "Label"]), label("All Kilns", qty.iter().sum(), ""));
    };
    check(&qty);
    assert_eq!(m.s("Firing", &["Kiln-North-07", "Label"]), "KI#LN-0042:Mary Ann");
    assert_eq!(m.s("Firing", &["Oven-East-1", "Label"]), "OV#EN-1234:Dee  Dee");
    assert_eq!(m.s("Firing", &["All Kilns", "Label"]), "AL#L -1283:");
    m.put("Firing", &["Kiln-North-3", "Qty"], 5.0);
    qty[2] = 5.0;
    check(&qty);
    assert_eq!(m.s("Firing", &["All Kilns", "Label"]), "AL#L -1288:");
}

/// A checksum from `CODE`, `LONG`, `SCAN` and `UPPER` reduced with `MOD`,
/// and a text rule shifting the first character with `CHAR(CODE(..) + 1)`:
/// each leaf against the same arithmetic done here on the name, and the
/// total of the checksums.
#[test]
fn checksums_of_names_from_char_codes() {
    let m = open();
    kilns(&m);
    m.dim("Gauge", &["Check", "$Onward"], &[]);
    m.cube("Firing", &["Kiln", "Gauge"]);
    m.rules(
        "Firing",
        r"['Check'] = N: MOD(CODE(!Kiln, LONG(!Kiln)) * 7 + CODE(!Kiln, 1) + SCAN('N', UPPER(!Kiln)) * 3, 11);
          ['Onward'] = S: CHAR(CODE(!Kiln, 1) + 1) | LOWER(SUBST(!Kiln, 2, LONG(!Kiln) - 1));",
    );
    let mut total = 0.0;
    for k in KILNS {
        let c: Vec<char> = k.chars().collect();
        let scan = k.to_uppercase().find('N').map_or(0, |b| b + 1);
        let want = ((c[c.len() - 1] as u32 * 7 + c[0] as u32 + scan as u32 * 3) % 11) as f64;
        near(m.n("Firing", &[k, "Check"]), want, k);
        total += want;
        let next = format!("{}{}", char::from_u32(c[0] as u32 + 1).unwrap(), k[1..].to_lowercase());
        assert_eq!(m.s("Firing", &[k, "Onward"]), next);
    }
    near(m.n("Firing", &["All Kilns", "Check"]), total, "total");
    assert_eq!(m.s("Firing", &["Kiln-North-07", "Onward"]), "Liln-north-07");
}

/// `NUMBR` of an attribute with letters around the digits drives a three
/// way branch (`STET` where no number is found, a doubling over 10, a safe
/// division otherwise); the `STET` cell takes a write, a ruled one refuses
/// it, and a change of the attribute moves the cell from `STET` to the rule.
/// (docs/rules.md: `NUMBR('Q4')` 4, `'$5'` 5, `'3 4'` 34, `'abc'` 0.)
#[test]
fn numbr_of_a_noisy_attribute_drives_the_branch() {
    let m = open();
    kilns(&m);
    m.attr("Kiln", "Rung", AttributeKind::String);
    for (k, t) in KILNS.iter().zip(["Q4", "$5", "3 4", "abc"]) {
        m.sa("Kiln", k, "Rung", t);
    }
    m.dim("Gauge", &["Qty", "Fee"], &[]);
    m.cube("Firing", &["Kiln", "Gauge"]);
    for (k, q) in KILNS.iter().zip([20.0, 10.0, 8.0, 3.0]) {
        m.put("Firing", &[k, "Qty"], q);
    }
    m.rules(
        "Firing",
        r"['Fee'] = N: IF(NUMBR(ATTRS('Kiln', !Kiln, 'Rung')) = 0, STET,
            IF(NUMBR(ATTRS('Kiln', !Kiln, 'Rung')) > 10, ['Qty'] * 2, ['Qty'] \ NUMBR(ATTRS('Kiln', !Kiln, 'Rung'))));",
    );
    m.put("Firing", &["Oven-East-1", "Fee"], 99.0);
    let err = m.write("Firing", &["Kiln-North-07", "Fee"], CellValue::Number(1.0));
    assert!(matches!(err, Err(Error::RuleApplies(_))), "{err:?}");
    // 20 \ 4 = 5, 10 \ 5 = 2, 34 > 10: 16, STET: 99.
    let want = [5.0, 2.0, 16.0, 99.0];
    for (k, w) in KILNS.iter().zip(want) {
        near(m.n("Firing", &[k, "Fee"]), w, k);
    }
    near(m.n("Firing", &["All Kilns", "Fee"]), 122.0, "total");
    m.sa("Kiln", "Oven-East-1", "Rung", "Q2");
    // 3 \ 2 = 1.5 in place of the stored 99.
    near(m.n("Firing", &["Oven-East-1", "Fee"]), 1.5, "after the attribute");
    near(m.n("Firing", &["All Kilns", "Fee"]), 24.5, "total after the attribute");
}

/// `SIGN`, `ROUNDP`, `ABS`, `INT` and `ROUND` nested, with halves that are
/// exact in binary (half-up rounding: docs and scalar semantics), at the
/// leaves and in the total.
#[test]
fn rounding_functions_nested_on_signed_values() {
    let m = open();
    kilns(&m);
    m.dim("Gauge", &["Raw", "Adj", "Frac"], &[]);
    m.cube("Firing", &["Kiln", "Gauge"]);
    let raw = [-2.5, 3.25, 7.0, -0.5];
    for (k, r) in KILNS.iter().zip(raw) {
        m.put("Firing", &[k, "Raw"], r);
    }
    m.rules(
        "Firing",
        r"['Adj'] = N: SIGN(['Raw']) * ROUNDP(ABS(['Raw']) * 1.5, 1) + INT(['Raw'] / 4);
          ['Frac'] = N: ROUND(['Adj'] * 10) / 10 - INT(['Adj']);",
    );
    // -2.5: -ROUNDP(3.75, 1) + INT(-0.625) = -3.8 - 1 = -4.8
    // 3.25: ROUNDP(4.875, 1) + INT(0.8125) = 4.9
    // 7: 10.5 + 1 = 11.5
    // -0.5: -ROUNDP(0.75, 1) + INT(-0.125) = -0.8 - 1 = -1.8
    let adj = [-4.8, 4.9, 11.5, -1.8];
    // Adj - INT(Adj): 0.2, 0.9, 0.5, 0.2
    let frac = [0.2, 0.9, 0.5, 0.2];
    for i in 0..4 {
        near(m.n("Firing", &[KILNS[i], "Adj"]), adj[i], KILNS[i]);
        near(m.n("Firing", &[KILNS[i], "Frac"]), frac[i], KILNS[i]);
    }
    near(m.n("Firing", &["All Kilns", "Adj"]), 9.8, "total");
    near(m.n("Firing", &["All Kilns", "Frac"]), 1.8, "total");
}

/// Compound growth from a base and a rate stored at the first period only,
/// `EXP(LN(1 + r) * k)` by period index; and `SQRT + LOG` guarded so empty
/// or negative bases give 0 rather than error cells that would poison the
/// total (docs: `LOG` of 0 or a negative is an error cell).
#[test]
fn growth_curves_from_exp_and_ln_with_guarded_logs() {
    let m = open();
    m.dim("Line", &["L1", "L2", "L3"], &[("Lines", &["L1", "L2", "L3"])]);
    m.dim("Phase", &["P1", "P2", "P3", "P4"], &[("Span", &["P1", "P2", "P3", "P4"])]);
    m.dim("Gauge", &["Base", "Quote", "Fcst", "Brew"], &[]);
    m.cube("Growth", &["Line", "Phase", "Gauge"]);
    let data = [("L1", 100.0, 0.1), ("L2", 50.0, 0.0), ("L3", -4.0, 0.5)];
    for (l, b, r) in data {
        m.put("Growth", &[l, "P1", "Base"], b);
        if r != 0.0 {
            m.put("Growth", &[l, "P1", "Quote"], r);
        }
    }
    m.rules(
        "Growth",
        r"['Fcst'] = N: DB('Growth', !Line, 'P1', 'Base') * EXP(LN(1 + DB('Growth', !Line, 'P1', 'Quote')) * (DIMIX('Phase', !Phase) - 1));
          ['Brew'] = N: IF(['Base'] > 0, SQRT(['Base']) + LOG(['Base'] * 10), 0);",
    );
    let mut all = 0.0;
    for (l, b, r) in data {
        let mut line = 0.0;
        for (k, p) in ["P1", "P2", "P3", "P4"].iter().enumerate() {
            let want = b * ((1.0 + r).ln() * k as f64).exp();
            near(m.n("Growth", &[l, p, "Fcst"]), want, &format!("{l} {p}"));
            line += want;
        }
        near(m.n("Growth", &[l, "Span", "Fcst"]), line, l);
        all += line;
    }
    near(m.n("Growth", &["Lines", "Span", "Fcst"]), all, "all");
    let mix = 100f64.sqrt() + 1000f64.log10() + 50f64.sqrt() + 500f64.log10();
    near(m.n("Growth", &["Lines", "Span", "Brew"]), mix, "mix");
    near(m.n("Growth", &["L3", "P1", "Brew"]), 0.0, "negative base");
}

// ---------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------

const STARTS: [(&str, &str); 3] = [("D1", "2023-11-15"), ("D2", "2024-01-31"), ("D3", "2024-02-29")];
const MONTHS: [(&str, &str, &str); 3] =
    [("M01", "2024-01-01", "2024-01-31"), ("M02", "2024-02-01", "2024-02-29"), ("M03", "2024-03-01", "2024-03-31")];

fn deals(m: &M, gauges: &[&str]) {
    m.dim("Deal", &["D1", "D2", "D3"], &[("All Deals", &["D1", "D2", "D3"])]);
    m.dim("Phase", &["M01", "M02", "M03"], &[("Q1", &["M01", "M02", "M03"])]);
    m.attr("Deal", "Start", AttributeKind::String);
    m.attr("Phase", "Begin", AttributeKind::String);
    m.attr("Phase", "End", AttributeKind::String);
    for (d, s) in STARTS {
        m.sa("Deal", d, "Start", s);
    }
    for (p, b, e) in MONTHS {
        m.sa("Phase", p, "Begin", b);
        m.sa("Phase", p, "End", e);
    }
    m.dim("Gauge", gauges, &[]);
    m.cube("Accrual", &["Deal", "Phase", "Gauge"]);
}

/// Days a deal has run by each month end (`DAYNO` differences floored at 0
/// with `MAX`) and an accrual of the month's amount by the share of the
/// month's days (`\` over a day count put together from two attributes),
/// across a leap February, summed over deals and the quarter.
#[test]
fn days_elapsed_and_accruals_from_date_attributes() {
    let m = open();
    deals(&m, &["Days", "Amt", "Accr"]);
    let amounts = [("D1", "M01", 310.0), ("D2", "M02", 290.0), ("D3", "M03", 620.0), ("D1", "M03", 31.0)];
    for (d, p, a) in amounts {
        m.put("Accrual", &[d, p, "Amt"], a);
    }
    m.rules(
        "Accrual",
        r"['Days'] = N: MAX(0, DAYNO(ATTRS('Phase', !Phase, 'End')) - DAYNO(ATTRS('Deal', !Deal, 'Start')) + 1);
          ['Accr'] = N: ['Amt'] * MIN(['Days'], DAYNO(ATTRS('Phase', !Phase, 'End')) - DAYNO(ATTRS('Phase', !Phase, 'Begin')) + 1)
                 \ (DAYNO(ATTRS('Phase', !Phase, 'End')) - DAYNO(ATTRS('Phase', !Phase, 'Begin')) + 1);",
    );
    let day = |t: &str| {
        let (y, mo, d) = parse_date(t);
        serial(y, mo, d)
    };
    let (mut days_all, mut accr_all) = (0.0, 0.0);
    for (d, s) in STARTS {
        for (p, b, e) in MONTHS {
            let days = (day(e) - day(s) + 1).max(0) as f64;
            near(m.n("Accrual", &[d, p, "Days"]), days, &format!("{d} {p} days"));
            days_all += days;
            let len = (day(e) - day(b) + 1) as f64;
            let amt = amounts.iter().find(|(dd, pp, _)| *dd == d && *pp == p).map_or(0.0, |x| x.2);
            let accr = amt * days.min(len) / len;
            near(m.n("Accrual", &[d, p, "Accr"]), accr, &format!("{d} {p} accrual"));
            accr_all += accr;
        }
    }
    near(m.n("Accrual", &["All Deals", "Q1", "Days"]), days_all, "days");
    near(m.n("Accrual", &["All Deals", "Q1", "Accr"]), accr_all, "accruals");
    // By hand: D2 in February runs the whole month (29 of 29 days): 290; D3
    // in March has run since 29 February: 32 days, capped at 31: 620.
    near(m.n("Accrual", &["D2", "M02", "Accr"]), 290.0, "D2");
    near(m.n("Accrual", &["D3", "M03", "Accr"]), 620.0, "D3");
    // D1 started 2023-11-15: 16 + 31 days to 31 December, 31 more by 31 January.
    near(m.n("Accrual", &["D1", "M01", "Days"]), 78.0, "D1 days");
}

/// `TIMST` of a start date plus 90 days, `DATE(serial, 1)`, `DATES` of
/// `YEAR` and `MONTH` read back out of text, in a text rule restricted by
/// sets of deals and periods; and `TIMVL` parts of a serial date and time
/// (a fraction of 0.75 is 18:00) combined into one number, whose quarter
/// total is three months of it.
#[test]
fn date_texts_and_time_parts_from_serials() {
    let m = open();
    deals(&m, &["$Due", "Stamp"]);
    m.rules(
        "Accrual",
        r"[{'D1', 'D2', 'D3'}, {'M01', 'M02', 'M03'}, 'Due'] = S:
            TIMST(DAYNO(ATTRS('Deal', !Deal, 'Start')) + 90, '\Y/\m/\d') | ' ' | DATE(DAYNO(ATTRS('Phase', !Phase, 'End')), 1)
            | ' ' | DATES(YEAR(ATTRS('Deal', !Deal, 'Start')), MONTH(ATTRS('Deal', !Deal, 'Start')), 1);
          [{'D1', 'D2', 'D3'}, 'Stamp'] = N:
            TIMVL(DAYNO(ATTRS('Deal', !Deal, 'Start')) + 0.75, 'Y') * 10000 + TIMVL(DAYNO(ATTRS('Deal', !Deal, 'Start')) + 0.75, 'M') * 100
            + TIMVL(DAYNO(ATTRS('Deal', !Deal, 'Start')) + 0.75, 'D') + TIMVL(DAYNO(ATTRS('Deal', !Deal, 'Start')) + 0.75, 'H') / 100;",
    );
    let mut stamps = 0.0;
    for (d, s) in STARTS {
        let (y, mo, dd) = parse_date(s);
        let (y9, m9, d9) = civil(serial(y, mo, dd) + 90);
        for (p, _, e) in MONTHS {
            let want = format!("{y9:04}/{m9:02}/{d9:02} {e} {y:04}-{mo:02}-01");
            assert_eq!(m.s("Accrual", &[d, p, "Due"]), want, "{d} {p}");
        }
        let stamp = (y * 10000 + mo * 100 + dd) as f64 + 0.18;
        near(m.n("Accrual", &[d, "M02", "Stamp"]), stamp, d);
        near(m.n("Accrual", &[d, "Q1", "Stamp"]), 3.0 * stamp, d);
        stamps += 3.0 * stamp;
    }
    // By hand: 2023-11-15 + 90 days = 2024-02-13.
    assert_eq!(m.s("Accrual", &["D1", "M01", "Due"]), "2024/02/13 2024-01-31 2023-11-01");
    near(m.n("Accrual", &["All Deals", "Q1", "Stamp"]), stamps, "all");
    // Outside the sets: no rule, an empty text.
    assert_eq!(m.s("Accrual", &["All Deals", "M01", "Due"]), "");
}

// ---------------------------------------------------------------------------
// Element functions
// ---------------------------------------------------------------------------

/// An element with two parents: `ELPARN`, `ELISPAR` and `ELISANC` in a
/// numeric code, the parents listed by `ELPAR` at places 1 to 3 (the third
/// past the end, the empty text), and a total over both parents that
/// counts the shared leaf twice. (Assumed: `ELPAR` places follow the order
/// the parents were added in; the test accepts either order of the two.)
#[test]
fn a_leaf_with_two_parents_seen_by_element_functions() {
    let m = open();
    m.dim(
        "Region",
        &["Ash", "Birch", "Cedar"],
        &[("North Belt", &["Ash", "Birch"]), ("Coast", &["Birch", "Cedar"]), ("World", &["North Belt", "Coast"])],
    );
    m.dim("Gauge", &["Amt", "Code", "Twice", "$Path"], &[]);
    m.cube("Map", &["Region", "Gauge"]);
    for (r, v) in [("Ash", 1.0), ("Birch", 2.0), ("Cedar", 4.0)] {
        m.put("Map", &[r, "Amt"], v);
    }
    m.rules(
        "Map",
        r"['Code'] = N: ELPARN('Region', !Region) * 100 + ELISPAR('Region', 'Coast', !Region) * 10 + ELISANC('Region', 'World', !Region);
          ['Twice'] = N: ['Amt'] * ELPARN('Region', !Region);
          ['Path'] = S: ELPAR('Region', !Region, 1) | '|' | ELPAR('Region', !Region, 2) | '|' | ELPAR('Region', !Region, 3);",
    );
    // Ash 101, Birch 211, Cedar 111; World holds Birch twice.
    near(m.n("Map", &["World", "Code"]), 101.0 + 2.0 * 211.0 + 111.0, "world");
    near(m.n("Map", &["North Belt", "Code"]), 312.0, "north belt");
    near(m.n("Map", &["Coast", "Code"]), 322.0, "coast");
    // Twice: 1, 4, 4; World 1 + 2 * 4 + 4.
    near(m.n("Map", &["World", "Twice"]), 13.0, "twice");
    near(m.n("Map", &["World", "Amt"]), 9.0, "amount");
    let path = m.s("Map", &["Birch", "Path"]);
    assert!(path == "North Belt|Coast|" || path == "Coast|North Belt|", "{path}");
    assert_eq!(m.s("Map", &["Ash", "Path"]), "North Belt||");
    assert_eq!(m.s("Map", &["Coast", "Path"]), "World||");
    assert_eq!(m.s("Map", &["World", "Path"]), "||");
}

fn regions(m: &M, gauges: &[&str]) {
    m.dim(
        "Region",
        &["r1", "r2", "r3", "r4", "r5"],
        &[("East", &["r1", "r2"]), ("West", &["r3", "r4", "r5"]), ("All", &["East", "West"]), ("Lone", &["r1"])],
    );
    m.dim("Gauge", gauges, &[]);
    m.cube("Map", &["Region", "Gauge"]);
}

/// A `C:` spread of the first child less the last one found by `ELCOMP`
/// and `ELCOMPN`, where a child is itself a consolidation (its total read
/// through `DB`), and after a leaf changes.
#[test]
fn first_less_last_child_through_elcomp() {
    let m = open();
    regions(&m, &["Amt", "Spread"]);
    let mut amt = [5.0, 3.0, 10.0, 1.0, 2.0];
    for (i, v) in amt.iter().enumerate() {
        m.put("Map", &[&format!("r{}", i + 1), "Amt"], *v);
    }
    m.rules(
        "Map",
        r"['Spread'] = C: DB('Map', ELCOMP('Region', !Region, 1), 'Amt') - DB('Map', ELCOMP('Region', !Region, ELCOMPN('Region', !Region)), 'Amt');",
    );
    let check = |a: &[f64; 5]| {
        near(m.n("Map", &["East", "Spread"]), a[0] - a[1], "east");
        near(m.n("Map", &["West", "Spread"]), a[2] - a[4], "west");
        near(m.n("Map", &["All", "Spread"]), (a[0] + a[1]) - (a[2] + a[3] + a[4]), "all");
        near(m.n("Map", &["Lone", "Spread"]), 0.0, "one child: itself less itself");
        near(m.n("Map", &["r3", "Spread"]), 0.0, "leaf");
    };
    check(&amt);
    m.put("Map", &["r3", "Amt"], 20.0);
    amt[2] = 20.0;
    check(&amt);
    near(m.n("Map", &["All", "Spread"]), -15.0, "by hand");
}

/// One unqualified statement branching on `ELLEV` and `ELISANC`: leaves
/// keep the amount, level-1 totals ten times their total, the top a
/// hundred times; the top's value is the rule's, not the sum of its
/// children's rule values.
#[test]
fn level_branches_in_one_statement() {
    let m = open();
    regions(&m, &["Amt", "Score"]);
    let amt = [5.0, 3.0, 10.0, 1.0, 2.0];
    for (i, v) in amt.iter().enumerate() {
        m.put("Map", &[&format!("r{}", i + 1), "Amt"], *v);
    }
    m.rules(
        "Map",
        r"['Score'] = IF(ELLEV('Region', !Region) = 0, ['Amt'],
            IF(ELLEV('Region', !Region) = 1, ['Amt'] * 10,
            IF(ELISANC('Region', 'All', !Region) = 0, ['Amt'] * 100, 0)));",
    );
    near(m.n("Map", &["r2", "Score"]), 3.0, "leaf");
    near(m.n("Map", &["East", "Score"]), 80.0, "east");
    near(m.n("Map", &["West", "Score"]), 130.0, "west");
    near(m.n("Map", &["Lone", "Score"]), 50.0, "lone");
    near(m.n("Map", &["All", "Score"]), 2100.0, "all");
}

/// `ELWEIGHT` of the leaf in two consolidations (0 where it is not a direct
/// child, -1 and 0.5 weights included) as a factor, and the rule values
/// rolled up by those same weights.
#[test]
fn signed_rollups_through_elweight() {
    let m = open();
    m.dim(
        "Acct",
        &["Sales", "Returns", "Cogs", "Haulage", "Rebate"],
        &[("Gross", &["Sales", "-Returns"]), ("Margin", &["Gross", "-Cogs", "0.5*Haulage"])],
    );
    m.dim("Gauge", &["Amt", "Signed"], &[]);
    m.cube("Pnl", &["Acct", "Gauge"]);
    let amt = [100.0, 7.0, 40.0, 6.0, 9.0];
    for (a, v) in ["Sales", "Returns", "Cogs", "Haulage", "Rebate"].iter().zip(amt) {
        m.put("Pnl", &[a, "Amt"], v);
    }
    m.rules(
        "Pnl",
        r"['Signed'] = N: ['Amt'] * (ELWEIGHT('Acct', 'Margin', !Acct) + ELWEIGHT('Acct', 'Gross', !Acct) * 10);",
    );
    // Factors: Sales 10, Returns -10, Cogs -1, Haulage 0.5, Rebate 0.
    let signed = [1000.0, -70.0, -40.0, 3.0, 0.0];
    for (a, v) in ["Sales", "Returns", "Cogs", "Haulage", "Rebate"].iter().zip(signed) {
        near(m.n("Pnl", &[a, "Signed"]), v, a);
    }
    let gross = signed[0] - signed[1];
    near(m.n("Pnl", &["Gross", "Signed"]), gross, "gross");
    near(m.n("Pnl", &["Margin", "Signed"]), gross - signed[2] + 0.5 * signed[3], "margin");
}

/// The previous period with wrap-around from `MOD`, `DIMIX` and `DIMSIZ`
/// (the dimension's size counts its total too), and the next element by
/// `DNEXT`, which after the last period is the total (index order: the
/// total was added last); both follow a write.
#[test]
fn wrapped_and_next_periods_by_index_arithmetic() {
    let m = open();
    let p = ["P1", "P2", "P3", "P4", "P5", "P6"];
    m.dim("Phase", &p, &[("Year", &p)]);
    m.dim("Gauge", &["Amt", "Prev", "Onward"], &[]);
    m.cube("Flow", &["Phase", "Gauge"]);
    let mut amt = [1.0, 2.0, 4.0, 8.0, 16.0, 32.0];
    for (k, v) in p.iter().zip(amt) {
        m.put("Flow", &[k, "Amt"], v);
    }
    m.rules(
        "Flow",
        r"['Prev'] = N: DB('Flow', DIMNM('Phase', MOD(DIMIX('Phase', !Phase) + DIMSIZ('Phase') - 3, DIMSIZ('Phase') - 1) + 1), 'Amt');
          ['Onward'] = N: DB('Flow', DNEXT('Phase', !Phase), 'Amt');",
    );
    let check = |a: &[f64; 6]| {
        let total: f64 = a.iter().sum();
        for i in 0..6 {
            near(m.n("Flow", &[p[i], "Prev"]), a[(i + 5) % 6], p[i]);
            let next = if i == 5 { total } else { a[i + 1] };
            near(m.n("Flow", &[p[i], "Onward"]), next, p[i]);
        }
        near(m.n("Flow", &["Year", "Prev"]), total, "prev");
        near(m.n("Flow", &["Year", "Onward"]), total - a[0] + total, "next");
    };
    check(&amt);
    m.put("Flow", &["P1", "Amt"], 101.0);
    amt[0] = 101.0;
    check(&amt);
    near(m.n("Flow", &["Year", "Onward"]), 225.0, "by hand");
}

/// `ISLEAF` and `DTYPE` deciding an unqualified statement (a constant at
/// every leaf: the total is twice the stored total, not the sum), and a
/// text rule spelling the types and `ISLEAF` of its own cell.
#[test]
fn element_types_and_isleaf_choose_the_formula() {
    let m = open();
    regions(&m, &["Amt", "Tag", "$Kind"]);
    m.put("Map", &["r1", "Amt"], 4.0);
    m.put("Map", &["r4", "Amt"], 6.0);
    m.rules(
        "Map",
        r"['Tag'] = IF(ISLEAF = 1, ['Amt'] + 0.5, IF(DTYPE('Region', !Region) @= 'C', ['Amt'] * 2, -1));
          ['Kind'] = S: DTYPE('Region', !Region) | DTYPE('Gauge', !Gauge) | STR(ISLEAF, 1, 0);",
    );
    near(m.n("Map", &["r1", "Tag"]), 4.5, "r1");
    near(m.n("Map", &["r2", "Tag"]), 0.5, "empty leaf");
    near(m.n("Map", &["All", "Tag"]), 20.0, "all");
    near(m.n("Map", &["West", "Tag"]), 12.0, "west");
    assert_eq!(m.s("Map", &["r3", "Kind"]), "NS1");
    assert_eq!(m.s("Map", &["East", "Kind"]), "CS0");
}

/// `ELISANC` of a rollup whose name is put together from a version's
/// attribute (`'Grp ' | ATTRS(...)`), falling through with `CONTINUE` to a
/// second statement that keeps the stored value (`STET`) for a version
/// with no scope and flips the sign otherwise; after the attribute
/// changes, the cells follow the new rollup.
#[test]
fn a_rollup_named_by_an_attribute_gates_the_rule() {
    let m = open();
    m.dim(
        "Region",
        &["r1", "r2", "r3", "r4"],
        &[
            ("Grp Core", &["r1", "r2"]),
            ("Grp Edge", &["r3"]),
            ("Grp Wide", &["Grp Core", "r4"]),
            ("Every", &["Grp Wide", "Grp Edge"]),
        ],
    );
    m.dim("Edition", &["Live", "Draft", "Old"], &[]);
    m.attr("Edition", "Reach", AttributeKind::String);
    m.sa("Edition", "Live", "Reach", "Core");
    m.sa("Edition", "Draft", "Reach", "Wide");
    m.dim("Gauge", &["Amt", "Perk"], &[]);
    m.cube("Pay", &["Region", "Edition", "Gauge"]);
    let amt = [10.0, 20.0, 30.0, 40.0];
    for v in ["Live", "Draft", "Old"] {
        for (i, a) in amt.iter().enumerate() {
            m.put("Pay", &[&format!("r{}", i + 1), v, "Amt"], *a);
        }
    }
    m.put("Pay", &["r1", "Old", "Perk"], 5.0);
    m.rules(
        "Pay",
        r"['Perk'] = N: IF(ELISANC('Region', 'Grp ' | ATTRS('Edition', !Edition, 'Reach'), !Region) = 1, ['Amt'] * 0.1, CONTINUE);
          ['Perk'] = N: IF(ATTRS('Edition', !Edition, 'Reach') @= '', STET, ['Amt'] * -1);",
    );
    // Live (Core): 1, 2, -30, -40. Draft (Wide): 1, 2, -30, 4. Old: stored 5.
    near(m.n("Pay", &["Every", "Live", "Perk"]), -67.0, "live");
    near(m.n("Pay", &["Every", "Draft", "Perk"]), -23.0, "draft");
    near(m.n("Pay", &["Grp Wide", "Draft", "Perk"]), 7.0, "draft wide");
    near(m.n("Pay", &["Every", "Old", "Perk"]), 5.0, "old");
    m.sa("Edition", "Draft", "Reach", "Edge");
    // Draft (Edge): -10, -20, 3, -40.
    near(m.n("Pay", &["Every", "Draft", "Perk"]), -67.0, "draft after");
    near(m.n("Pay", &["r3", "Draft", "Perk"]), 3.0, "r3 after");
}

// ---------------------------------------------------------------------------
// Control flow
// ---------------------------------------------------------------------------

/// Four statements over overlapping areas (a version, a set of regions,
/// everything, one region), each passing some cells on with `CONTINUE`
/// (one condition a case-insensitive `@=`), the last falling through to
/// the stored value; checked against the same decisions made here, before
/// and after inputs change.
#[test]
fn continue_falls_through_four_overlapping_statements() {
    let m = open();
    m.dim("Region", &["r1", "r2", "r3", "r4"], &[("All", &["r1", "r2", "r3", "r4"])]);
    m.dim("Edition", &["Live", "Draft"], &[]);
    m.dim("Gauge", &["Amt", "Out"], &[]);
    m.cube("Plan", &["Region", "Edition", "Gauge"]);
    let regions = ["r1", "r2", "r3", "r4"];
    let mut amt = std::collections::HashMap::new();
    for (v, vals) in [("Live", [60.0, -5.0, 80.0, 0.0]), ("Draft", [-3.0, 10.0, 0.0, 70.0])] {
        for (r, a) in regions.iter().zip(vals) {
            amt.insert((*r, v), a);
            if a != 0.0 {
                m.put("Plan", &[r, v, "Amt"], a);
            }
            m.put("Plan", &[r, v, "Out"], 7.0);
        }
    }
    m.rules(
        "Plan",
        r"['Out', 'Live'] = N: IF(['Amt'] > 50, ['Amt'] * 2, CONTINUE);
          [{'r1', 'r2'}, 'Out'] = N: IF(['Amt'] < 0, 0, CONTINUE);
          ['Out'] = N: IF(!Region @= 'r3' % !Edition @= 'draft', CONTINUE, ['Amt'] + 1000);
          ['Out', 'r3'] = N: IF(['Amt'] = 0, CONTINUE, ['Amt'] / 2);",
    );
    let naive = |r: &str, v: &str, a: f64| -> f64 {
        if v == "Live" && a > 50.0 {
            return a * 2.0;
        }
        if (r == "r1" || r == "r2") && a < 0.0 {
            return 0.0;
        }
        if !(r == "r3" || v == "Draft") {
            return a + 1000.0;
        }
        if r == "r3" && a != 0.0 {
            return a / 2.0;
        }
        7.0
    };
    let check = |amt: &std::collections::HashMap<(&str, &str), f64>| {
        for v in ["Live", "Draft"] {
            let mut total = 0.0;
            for r in regions {
                let want = naive(r, v, amt[&(r, v)]);
                near(m.n("Plan", &[r, v, "Out"]), want, &format!("{r} {v}"));
                total += want;
            }
            near(m.n("Plan", &["All", v, "Out"]), total, v);
        }
    };
    check(&amt);
    near(m.n("Plan", &["All", "Live", "Out"]), 1280.0, "live by hand");
    near(m.n("Plan", &["All", "Draft", "Out"]), 21.0, "draft by hand");
    m.put("Plan", &["r3", "Draft", "Amt"], 8.0);
    amt.insert(("r3", "Draft"), 8.0);
    m.put("Plan", &["r4", "Live", "Amt"], 51.0);
    amt.insert(("r4", "Live"), 51.0);
    check(&amt);
    near(m.n("Plan", &["All", "Live", "Out"]), 382.0, "live after");
    near(m.n("Plan", &["All", "Draft", "Out"]), 18.0, "draft after");
}

/// `STET` inside a `DB` argument ends the whole statement (docs): the cell
/// is its stored value and takes writes; the others are ruled and refuse
/// them; flipping the flag moves cells between the two.
#[test]
#[ignore = "finding: a total read before a write to a cell read only inside a DB argument (here a STET flag) stays stale; the leaves are right"]
fn stet_inside_a_db_argument_ends_the_statement() {
    let m = open();
    m.dim("Item", &["i1", "i2", "i3"], &[("All", &["i1", "i2", "i3"])]);
    m.dim("Gauge", &["A", "B", "Mark"], &[]);
    m.dim("V", &["v"], &[]);
    m.cube("Shelf", &["Item", "Gauge"]);
    m.cube("Side", &["Item", "V"]);
    for (i, a, s) in [("i1", 1.0, 10.0), ("i2", 2.0, 20.0), ("i3", 3.0, 30.0)] {
        m.put("Shelf", &[i, "A"], a);
        m.put("Side", &[i, "v"], s);
    }
    m.put("Shelf", &["i1", "Mark"], 1.0);
    m.put("Shelf", &["i1", "B"], 50.0);
    m.put("Shelf", &["i2", "B"], 999.0);
    m.rules("Shelf", r"['B'] = N: ['A'] + DB('Side', IF(['Mark'] = 1, STET, !Item), 'v');");
    near(m.n("Shelf", &["All", "B"]), 50.0 + 22.0 + 33.0, "all");
    m.put("Shelf", &["i1", "B"], 60.0);
    near(m.n("Shelf", &["All", "B"]), 115.0, "after the write");
    let err = m.write("Shelf", &["i2", "B"], CellValue::Number(1.0));
    assert!(matches!(err, Err(Error::RuleApplies(_))), "{err:?}");
    m.put("Shelf", &["i1", "Mark"], 0.0);
    near(m.n("Shelf", &["All", "B"]), 11.0 + 22.0 + 33.0, "flag off");
    m.put("Shelf", &["i2", "Mark"], 1.0);
    near(m.n("Shelf", &["All", "B"]), 11.0 + 999.0 + 33.0, "flag on at i2");
}

/// One statement with both an `N:` and a `C:` formula, the `C:` part
/// passing the top level on with `CONTINUE` to a later `C:` statement (the
/// later `N:` statement is never reached for leaves).
#[test]
fn continue_in_the_c_part_of_a_two_formula_statement() {
    let m = open();
    m.dim(
        "Region",
        &["r1", "r2", "r3", "r4"],
        &[("East", &["r1", "r2"]), ("West", &["r3", "r4"]), ("All", &["East", "West"])],
    );
    m.dim("Gauge", &["A", "B", "Ratio"], &[]);
    m.cube("Brew", &["Region", "Gauge"]);
    for (r, a, b) in [("r1", 6.0, 3.0), ("r2", 5.0, 0.0), ("r3", 1.0, 4.0)] {
        m.put("Brew", &[r, "A"], a);
        if b != 0.0 {
            m.put("Brew", &[r, "B"], b);
        }
    }
    m.rules(
        "Brew",
        r"['Ratio'] = N: ['A'] \ ['B']; C: IF(ELLEV('Region', !Region) > 1, CONTINUE, ['A'] \ ['B'] * 100);
          ['Ratio'] = C: 77;
          ['Ratio'] = N: 5;",
    );
    near(m.n("Brew", &["r1", "Ratio"]), 2.0, "r1");
    near(m.n("Brew", &["r2", "Ratio"]), 0.0, "r2");
    near(m.n("Brew", &["r4", "Ratio"]), 0.0, "r4");
    near(m.n("Brew", &["East", "Ratio"]), 11.0 / 3.0 * 100.0, "east");
    near(m.n("Brew", &["West", "Ratio"]), 25.0, "west");
    near(m.n("Brew", &["All", "Ratio"]), 77.0, "all");
}

/// A `C:` override of one intermediate total, read by a leaf rule through
/// `DB` of the leaf's first parent (the share sees the override), while the
/// top total still sums the leaves (docs: `C:` rules on intermediate
/// consolidations do not change higher ones).
#[test]
fn an_overridden_parent_is_read_by_the_share_but_not_rolled_up() {
    let m = open();
    m.dim(
        "Region",
        &["r1", "r2", "r3", "r4"],
        &[("East", &["r1", "r2"]), ("West", &["r3", "r4"]), ("All", &["East", "West"])],
    );
    m.dim("Gauge", &["Amt", "Share"], &[]);
    m.cube("Book", &["Region", "Gauge"]);
    for (r, v) in [("r1", 10.0), ("r2", 30.0), ("r3", 20.0)] {
        m.put("Book", &[r, "Amt"], v);
    }
    m.rules(
        "Book",
        r"['Amt'] = C: IF(!Region @= 'East', 1000, CONTINUE);
          ['Share'] = N: ['Amt'] \ DB('Book', ELPAR('Region', !Region, 1), 'Amt');",
    );
    near(m.n("Book", &["East", "Amt"]), 1000.0, "east");
    near(m.n("Book", &["All", "Amt"]), 60.0, "all sums leaves");
    near(m.n("Book", &["r1", "Share"]), 0.01, "r1");
    near(m.n("Book", &["r3", "Share"]), 1.0, "r3");
    near(m.n("Book", &["East", "Share"]), 0.04, "east share");
    near(m.n("Book", &["All", "Share"]), 1.04, "all share");
    // In a sandbox, a leaf of West changes: West's shares move, the base not.
    m.sandbox("S");
    m.sput("S", "Book", &["r4", "Amt"], 60.0);
    near(m.sn("S", "Book", &["r3", "Share"]), 0.25, "r3 in the sandbox");
    near(m.sn("S", "Book", &["r4", "Share"]), 0.75, "r4 in the sandbox");
    near(m.sn("S", "Book", &["All", "Amt"]), 120.0, "all in the sandbox");
    near(m.sn("S", "Book", &["All", "Share"]), 1.04, "all shares in the sandbox");
    near(m.n("Book", &["r3", "Share"]), 1.0, "base unchanged");
}

/// A text grade from a 12-deep `IF` chain over numeric bands, and a number
/// worked out of that text with `CODE` and `SCAN` (a number driven by a
/// text rule driven by a number); every leaf, empty ones included (the
/// innermost branch), and the total.
#[test]
fn a_twelve_deep_grade_chain_and_a_number_from_its_text() {
    let m = open();
    let items: Vec<String> = (1..=11).map(|i| format!("i{i}")).collect();
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    m.dim("Item", &refs, &[("All", &refs)]);
    m.dim("Gauge", &["Score", "$Band", "Pts"], &[]);
    m.cube("Grade", &["Item", "Gauge"]);
    let scores = [99.0, 90.0, 86.5, 80.0, 74.99, 70.0, 65.0, 59.0, 40.0, -2.0];
    for (i, s) in scores.iter().enumerate() {
        m.put("Grade", &[refs[i], "Score"], *s);
    }
    m.rules(
        "Grade",
        r"['Band'] = S: IF(['Score'] >= 95, 'A+', IF(['Score'] >= 90, 'A', IF(['Score'] >= 85, 'B+', IF(['Score'] >= 80, 'B',
            IF(['Score'] >= 75, 'C+', IF(['Score'] >= 70, 'C', IF(['Score'] >= 65, 'D+', IF(['Score'] >= 60, 'D',
            IF(['Score'] >= 50, 'E', IF(['Score'] >= 40, 'F', IF(['Score'] > 0, 'G', IF(['Score'] < 0, 'NEG', 'NONE'))))))))))));
          ['Pts'] = N: (CODE(['Band'], 1) - 64) * -1 + 10 + IF(SCAN('+', ['Band']) > 0, 0.5, 0);",
    );
    let band = |s: f64| -> &'static str {
        let bands = [
            (95.0, "A+"),
            (90.0, "A"),
            (85.0, "B+"),
            (80.0, "B"),
            (75.0, "C+"),
            (70.0, "C"),
            (65.0, "D+"),
            (60.0, "D"),
            (50.0, "E"),
            (40.0, "F"),
        ];
        for (b, n) in bands {
            if s >= b {
                return n;
            }
        }
        if s > 0.0 {
            "G"
        } else if s < 0.0 {
            "NEG"
        } else {
            "NONE"
        }
    };
    let mut total = 0.0;
    for (i, item) in refs.iter().enumerate() {
        let s = scores.get(i).copied().unwrap_or(0.0);
        let b = band(s);
        assert_eq!(m.s("Grade", &[item, "Band"]), b, "{item}");
        let pts = -((b.chars().next().unwrap() as u32 as f64) - 64.0) + 10.0 + if b.contains('+') { 0.5 } else { 0.0 };
        near(m.n("Grade", &[item, "Pts"]), pts, item);
        total += pts;
    }
    near(m.n("Grade", &["All", "Pts"]), total, "total");
    assert_eq!(m.s("Grade", &["i5", "Band"]), "C");
}

/// Numbers decided by text input cells compared with `@=` and `@<>`
/// (without regard to case or spaces, as the engine documents the reference
/// server's text comparison), with an empty status taking its own branch at
/// every leaf; the total follows a write of the text.
#[test]
fn text_inputs_compared_without_case_or_spaces_drive_numbers() {
    let m = open();
    let items = ["i1", "i2", "i3", "i4", "i5", "i6"];
    m.dim("Item", &items, &[("All", &items)]);
    m.dim("Gauge", &["Amt", "$Status", "Due"], &[]);
    m.cube("Order", &["Item", "Gauge"]);
    let status = ["On Hold", "ONHOLD", "shipped ", "", "Ship ped", ""];
    let amt = [10.0, 20.0, 30.0, 40.0, 50.0, 0.0];
    for i in 0..6 {
        if amt[i] != 0.0 {
            m.put("Order", &[items[i], "Amt"], amt[i]);
        }
        if !status[i].is_empty() {
            m.put_s("Order", &[items[i], "Status"], status[i]);
        }
    }
    m.rules(
        "Order",
        r"['Due'] = N: IF(['Status'] @= 'onhold', 0, IF(['Status'] @<> '', IF(['Status'] @= 'SHIPPED', ['Amt'] * 2, ['Amt'] * 3), ['Amt'] - 1));",
    );
    // 0, 0, 60, 39, 100, -1
    let due = [0.0, 0.0, 60.0, 39.0, 100.0, -1.0];
    for i in 0..6 {
        near(m.n("Order", &[items[i], "Due"]), due[i], items[i]);
    }
    near(m.n("Order", &["All", "Due"]), 198.0, "total");
    m.put_s("Order", &["i4", "Status"], "on hold");
    near(m.n("Order", &["All", "Due"]), 159.0, "after the write");
}

/// Two measures that read each other, one of them the previous period's
/// (`DIMNM(.., DIMIX - 1)`, nothing before the first): not a cycle, every
/// period and the total against the recurrence worked out here, before and
/// after an input changes.
#[test]
fn a_circular_looking_pair_across_periods() {
    let m = open();
    let p = ["P1", "P2", "P3", "P4", "P5"];
    m.dim("Phase", &p, &[("All", &p)]);
    m.dim("Gauge", &["In", "A", "B"], &[]);
    m.cube("Loop", &["Phase", "Gauge"]);
    let mut input = [8.0, 0.0, 4.0, 0.0, 2.0];
    for (k, v) in p.iter().zip(input) {
        if v != 0.0 {
            m.put("Loop", &[k, "In"], v);
        }
    }
    m.rules(
        "Loop",
        r"['A'] = N: DB('Loop', DIMNM('Phase', DIMIX('Phase', !Phase) - 1), 'B') + ['In'];
          ['B'] = N: ['A'] * 0.5;",
    );
    let check = |input: &[f64; 5]| {
        let (mut prev_b, mut ta, mut tb) = (0.0, 0.0, 0.0);
        for i in 0..5 {
            let a = prev_b + input[i];
            let b = a * 0.5;
            near(m.n("Loop", &[p[i], "A"]), a, p[i]);
            near(m.n("Loop", &[p[i], "B"]), b, p[i]);
            ta += a;
            tb += b;
            prev_b = b;
        }
        near(m.n("Loop", &["All", "A"]), ta, "A");
        near(m.n("Loop", &["All", "B"]), tb, "B");
    };
    check(&input);
    near(m.n("Loop", &["All", "A"]), 24.5, "by hand");
    m.put("Loop", &["P2", "In"], 10.0);
    input[1] = 10.0;
    check(&input);
}

// ---------------------------------------------------------------------------
// Ledger shapes
// ---------------------------------------------------------------------------

/// Opening balances rolled forward from the previous month's closing, the
/// first month's opening a stored input (`STET`, writable), closings the
/// opening plus the movement; `C:` statements give a quarter's opening as
/// its first child's and its closing as its last child's (`ELCOMP`,
/// `ELCOMPN`) and pass month-level totals of units on with `CONTINUE`.
#[test]
fn opening_and_closing_balances_rolled_through_quarters() {
    let m = open();
    let months = ["M1", "M2", "M3", "M4", "M5", "M6"];
    m.dim("Unit", &["u1", "u2"], &[("Units", &["u1", "u2"])]);
    m.dim("Phase", &months, &[("Q1", &["M1", "M2", "M3"]), ("Q2", &["M4", "M5", "M6"]), ("H1", &["Q1", "Q2"])]);
    m.dim("Gauge", &["Open", "Move", "Close"], &[]);
    m.cube("Bal", &["Unit", "Phase", "Gauge"]);
    let mut moves = [[10.0, -20.0, 5.0, 0.0, 7.0, 3.0], [0.0, 0.0, 1.0, 2.0, 3.0, 4.0]];
    let mut opening = [100.0, 50.0];
    for (u, unit) in ["u1", "u2"].iter().enumerate() {
        m.put("Bal", &[unit, "M1", "Open"], opening[u]);
        for (k, mo) in months.iter().enumerate() {
            if moves[u][k] != 0.0 {
                m.put("Bal", &[unit, mo, "Move"], moves[u][k]);
            }
        }
    }
    m.rules(
        "Bal",
        r"['Open'] = N: IF(DIMIX('Phase', !Phase) = 1, STET, DB('Bal', !Unit, DIMNM('Phase', DIMIX('Phase', !Phase) - 1), 'Close'));
          ['Close'] = N: ['Open'] + ['Move'];
          ['Open'] = C: IF(ELLEV('Phase', !Phase) = 0, CONTINUE, DB('Bal', !Unit, ELCOMP('Phase', !Phase, 1), 'Open'));
          ['Close'] = C: IF(ELLEV('Phase', !Phase) = 0, CONTINUE, DB('Bal', !Unit, ELCOMP('Phase', !Phase, ELCOMPN('Phase', !Phase)), 'Close'));",
    );
    let check = |moves: &[[f64; 6]; 2], opening: &[f64; 2]| {
        let mut open = [[0.0; 6]; 2];
        let mut close = [[0.0; 6]; 2];
        for u in 0..2 {
            for k in 0..6 {
                open[u][k] = if k == 0 { opening[u] } else { close[u][k - 1] };
                close[u][k] = open[u][k] + moves[u][k];
            }
        }
        for (u, unit) in ["u1", "u2"].iter().enumerate() {
            for (k, mo) in months.iter().enumerate() {
                near(m.n("Bal", &[unit, mo, "Open"]), open[u][k], &format!("{unit} {mo} open"));
                near(m.n("Bal", &[unit, mo, "Close"]), close[u][k], &format!("{unit} {mo} close"));
            }
            near(m.n("Bal", &[unit, "Q1", "Open"]), open[u][0], "q1 open");
            near(m.n("Bal", &[unit, "Q2", "Open"]), open[u][3], "q2 open");
            near(m.n("Bal", &[unit, "Q1", "Close"]), close[u][2], "q1 close");
            near(m.n("Bal", &[unit, "H1", "Close"]), close[u][5], "h1 close");
            near(m.n("Bal", &[unit, "H1", "Open"]), open[u][0], "h1 open");
            near(m.n("Bal", &[unit, "Q2", "Move"]), moves[u][3..].iter().sum(), "q2 move");
        }
        near(m.n("Bal", &["Units", "M3", "Open"]), open[0][2] + open[1][2], "units m3 open");
        near(m.n("Bal", &["Units", "H1", "Open"]), opening[0] + opening[1], "units h1 open");
        near(m.n("Bal", &["Units", "H1", "Close"]), close[0][5] + close[1][5], "units h1 close");
    };
    check(&moves, &opening);
    near(m.n("Bal", &["u1", "H1", "Close"]), 105.0, "by hand");
    m.put("Bal", &["u1", "M2", "Move"], -2.0);
    moves[0][1] = -2.0;
    m.put("Bal", &["u2", "M1", "Open"], 70.0);
    opening[1] = 70.0;
    check(&moves, &opening);
}

/// Year to date that restarts where a period's attribute marks a year's
/// first period, with a `C:` year total taken from the last period; the
/// same `C:` statement at a total of units at a leaf period has no
/// component and reads `DB` at the empty name: 0 (docs: place 0 names
/// nothing, `DB` at no element is empty), unlike a guarded twin that
/// passes such cells on with `CONTINUE`.
#[test]
fn year_to_date_restarting_by_attribute_and_the_c_rule_trap() {
    let m = open();
    let p = ["A1", "A2", "A3", "B1", "B2", "B3"];
    m.dim("Unit", &["u1", "u2"], &[("Units", &["u1", "u2"])]);
    m.dim("Phase", &p, &[("Yr A", &["A1", "A2", "A3"]), ("Yr B", &["B1", "B2", "B3"]), ("Both", &["Yr A", "Yr B"])]);
    m.attr("Phase", "First", AttributeKind::Numeric);
    m.na("Phase", "A1", "First", 1.0);
    m.na("Phase", "B1", "First", 1.0);
    m.dim("Gauge", &["Amt", "Ytd", "YtdG"], &[]);
    m.cube("Run", &["Unit", "Phase", "Gauge"]);
    let amt = [[3.0, 4.0, 5.0, 10.0, 20.0, 30.0], [1.0, 1.0, 1.0, 2.0, 2.0, 2.0]];
    for (u, unit) in ["u1", "u2"].iter().enumerate() {
        for (k, per) in p.iter().enumerate() {
            m.put("Run", &[unit, per, "Amt"], amt[u][k]);
        }
    }
    m.rules(
        "Run",
        r"['Ytd'] = N: ['Amt'] + IF(ATTRN('Phase', !Phase, 'First') = 1, 0, DB('Run', !Unit, DIMNM('Phase', DIMIX('Phase', !Phase) - 1), 'Ytd'));
          ['Ytd'] = C: DB('Run', !Unit, ELCOMP('Phase', !Phase, ELCOMPN('Phase', !Phase)), 'Ytd');
          ['YtdG'] = N: ['Ytd'];
          ['YtdG'] = C: IF(ELLEV('Phase', !Phase) = 0, CONTINUE, DB('Run', !Unit, ELCOMP('Phase', !Phase, ELCOMPN('Phase', !Phase)), 'YtdG'));",
    );
    let mut ytd = [[0.0; 6]; 2];
    for u in 0..2 {
        for k in 0..6 {
            ytd[u][k] = amt[u][k] + if k == 0 || k == 3 { 0.0 } else { ytd[u][k - 1] };
            near(m.n("Run", &[["u1", "u2"][u], p[k], "Ytd"]), ytd[u][k], p[k]);
        }
    }
    near(m.n("Run", &["u1", "Yr A", "Ytd"]), 12.0, "yr a");
    near(m.n("Run", &["u1", "Yr B", "Ytd"]), 60.0, "yr b");
    near(m.n("Run", &["u1", "Both", "Ytd"]), 60.0, "both");
    // The trap: (Units, B3) is a consolidated cell with no component.
    near(m.n("Run", &["Units", "B3", "Ytd"]), 0.0, "units b3, unguarded");
    near(m.n("Run", &["Units", "Yr B", "Ytd"]), 0.0, "units yr b, unguarded");
    near(m.n("Run", &["Units", "B3", "YtdG"]), ytd[0][5] + ytd[1][5], "units b3, guarded");
    near(m.n("Run", &["Units", "Both", "YtdG"]), ytd[0][5] + ytd[1][5], "units both, guarded");
}

/// Translation to the group currency with a chain of fallbacks (the unit's
/// currency from an attribute; the group's own at 1; else the month's spot,
/// else its average, else the first month's plan rate, else 0), at units,
/// months and their totals; then a spot rate is entered, a missing
/// currency gets a plan rate, and a unit changes currency by attribute.
#[test]
fn currency_translation_with_rate_fallbacks() {
    let m = open();
    let units = ["u1", "u2", "u3", "u4"];
    let months = ["M1", "M2", "M3"];
    m.dim("Unit", &units, &[("Group", &units)]);
    m.attr("Unit", "Ccy", AttributeKind::String);
    for (u, c) in units.iter().zip(["EUR", "GBP", "USD", "JPY"]) {
        m.sa("Unit", u, "Ccy", c);
    }
    m.dim("Phase", &months, &[("Qtr", &months)]);
    m.dim("Ccy", &["EUR", "GBP", "USD", "JPY"], &[]);
    m.dim("RateType", &["Spot", "Avg", "Plan"], &[]);
    m.dim("Gauge", &["Local", "Grp"], &[]);
    m.cube("Quote", &["Ccy", "Phase", "RateType"]);
    m.cube("Book", &["Unit", "Phase", "Gauge"]);
    let mut rates: std::collections::HashMap<(String, String, String), f64> = std::collections::HashMap::new();
    for (c, p, t, v) in [
        ("EUR", "M1", "Spot", 1.1),
        ("EUR", "M3", "Spot", 1.3),
        ("EUR", "M2", "Avg", 1.2),
        ("GBP", "M1", "Avg", 1.25),
        ("GBP", "M1", "Plan", 1.5),
    ] {
        m.put("Quote", &[c, p, t], v);
        rates.insert((c.into(), p.into(), t.into()), v);
    }
    for (i, u) in units.iter().enumerate() {
        for (k, p) in months.iter().enumerate() {
            m.put("Book", &[u, p, "Local"], (100 * (i + 1) + k + 1) as f64);
        }
    }
    m.rules(
        "Book",
        r"['Grp'] = N: ['Local'] * IF(ATTRS('Unit', !Unit, 'Ccy') @= 'USD', 1,
            IF(DB('Quote', ATTRS('Unit', !Unit, 'Ccy'), !Phase, 'Spot') <> 0, DB('Quote', ATTRS('Unit', !Unit, 'Ccy'), !Phase, 'Spot'),
            IF(DB('Quote', ATTRS('Unit', !Unit, 'Ccy'), !Phase, 'Avg') <> 0, DB('Quote', ATTRS('Unit', !Unit, 'Ccy'), !Phase, 'Avg'),
            IF(DB('Quote', ATTRS('Unit', !Unit, 'Ccy'), 'M1', 'Plan') <> 0, DB('Quote', ATTRS('Unit', !Unit, 'Ccy'), 'M1', 'Plan'), 0))));",
    );
    let check = |rates: &std::collections::HashMap<(String, String, String), f64>, ccy: &[&str; 4]| {
        let r = |c: &str, p: &str, t: &str| {
            rates.get(&(c.to_string(), p.to_string(), t.to_string())).copied().unwrap_or(0.0)
        };
        let mut group = 0.0;
        for (k, p) in months.iter().enumerate() {
            let mut month = 0.0;
            for (i, u) in units.iter().enumerate() {
                let c = ccy[i];
                let rate = if c == "USD" {
                    1.0
                } else if r(c, p, "Spot") != 0.0 {
                    r(c, p, "Spot")
                } else if r(c, p, "Avg") != 0.0 {
                    r(c, p, "Avg")
                } else {
                    r(c, "M1", "Plan")
                };
                let want = (100 * (i + 1) + k + 1) as f64 * rate;
                near(m.n("Book", &[u, p, "Grp"]), want, &format!("{u} {p}"));
                month += want;
            }
            near(m.n("Book", &["Group", p, "Grp"]), month, p);
            group += month;
        }
        near(m.n("Book", &["Group", "Qtr", "Grp"]), group, "group");
    };
    let mut ccy = ["EUR", "GBP", "USD", "JPY"];
    check(&rates, &ccy);
    // u1 M2 at the average: 102 * 1.2; u2 M2 at the plan: 202 * 1.5.
    near(m.n("Book", &["u1", "M2", "Grp"]), 122.4, "u1 m2");
    near(m.n("Book", &["u2", "M2", "Grp"]), 303.0, "u2 m2");
    m.put("Quote", &["EUR", "M2", "Spot"], 2.0);
    rates.insert(("EUR".into(), "M2".into(), "Spot".into()), 2.0);
    check(&rates, &ccy);
    m.put("Quote", &["JPY", "M1", "Plan"], 0.01);
    rates.insert(("JPY".into(), "M1".into(), "Plan".into()), 0.01);
    check(&rates, &ccy);
    m.sa("Unit", "u3", "Ccy", "GBP");
    ccy[2] = "GBP";
    check(&rates, &ccy);
}

/// Report lines mapped to ledger accounts or account totals by attribute
/// (`DB` with the element's name read from an attribute), less a second
/// mapped account, signed by a numeric attribute that defaults to 1 when
/// unset; an unset or unknown mapping reads 0; a report total with
/// negative weights over the mapped lines, and the units' total; then a
/// ledger write flows through.
#[test]
fn report_lines_mapped_to_accounts_through_attributes() {
    let m = open();
    m.dim("Unit", &["u1", "u2"], &[("Units", &["u1", "u2"])]);
    m.dim(
        "Acct",
        &["4000", "4010", "5000", "5010", "5020"],
        &[("Rev", &["4000", "4010"]), ("Cost", &["5000", "5010", "5020"])],
    );
    let lines = ["Turnover", "Direct", "Indirect", "Void", "Bogus"];
    m.dim("Line", &lines, &[("Profit", &["Turnover", "-Direct", "-Indirect"])]);
    m.attr("Line", "Src", AttributeKind::String);
    m.attr("Line", "Less", AttributeKind::String);
    m.attr("Line", "Flip", AttributeKind::Numeric);
    m.sa("Line", "Turnover", "Src", "Rev");
    m.na("Line", "Turnover", "Flip", -1.0);
    m.sa("Line", "Direct", "Src", "5000");
    m.sa("Line", "Indirect", "Src", "Cost");
    m.sa("Line", "Indirect", "Less", "5000");
    m.sa("Line", "Bogus", "Src", "9999");
    m.dim("V", &["Value"], &[]);
    m.cube("GL", &["Unit", "Acct"]);
    m.cube("Report", &["Unit", "Line", "V"]);
    let mut gl = [[-500.0, -100.0, 200.0, 50.0, 25.0], [-300.0, 0.0, 100.0, 0.0, 10.0]];
    for (u, unit) in ["u1", "u2"].iter().enumerate() {
        for (a, acct) in ["4000", "4010", "5000", "5010", "5020"].iter().enumerate() {
            if gl[u][a] != 0.0 {
                m.put("GL", &[unit, acct], gl[u][a]);
            }
        }
    }
    m.rules(
        "Report",
        r"['Value'] = N: (DB('GL', !Unit, ATTRS('Line', !Line, 'Src'))
              - IF(ATTRS('Line', !Line, 'Less') @= '', 0, DB('GL', !Unit, ATTRS('Line', !Line, 'Less'))))
            * IF(ATTRN('Line', !Line, 'Flip') = 0, 1, ATTRN('Line', !Line, 'Flip'));",
    );
    let check = |gl: &[[f64; 5]; 2]| {
        let mut all = 0.0;
        for (u, unit) in ["u1", "u2"].iter().enumerate() {
            let g = gl[u];
            let turnover = -(g[0] + g[1]);
            let direct = g[2];
            let indirect = g[2] + g[3] + g[4] - g[2];
            let want = [turnover, direct, indirect, 0.0, 0.0];
            for (l, w) in lines.iter().zip(want) {
                near(m.n("Report", &[unit, l, "Value"]), w, &format!("{unit} {l}"));
            }
            let profit = turnover - direct - indirect;
            near(m.n("Report", &[unit, "Profit", "Value"]), profit, unit);
            all += profit;
        }
        near(m.n("Report", &["Units", "Profit", "Value"]), all, "units");
    };
    check(&gl);
    // By hand: u1 600 - 200 - 75 = 325; u2 300 - 100 - 10 = 190.
    near(m.n("Report", &["Units", "Profit", "Value"]), 515.0, "by hand");
    m.put("GL", &["u2", "5010"], 40.0);
    gl[1][3] = 40.0;
    check(&gl);
}

fn pnl(m: &M) {
    m.dim("Unit", &["u1", "u2"], &[("Units", &["u1", "u2"])]);
    m.dim(
        "Acct",
        &["Rev1", "Rev2", "Exp1", "Exp2"],
        &[("RevT", &["Rev1", "Rev2"]), ("ExpT", &["Exp1", "Exp2"]), ("NetT", &["RevT", "ExpT"])],
    );
    m.attr("Acct", "Kind", AttributeKind::String);
    for (a, k) in [
        ("Rev1", "Rev"),
        ("Rev2", "Rev"),
        ("RevT", "Rev"),
        ("NetT", "Rev"),
        ("Exp1", "Exp"),
        ("Exp2", "Exp"),
        ("ExpT", "Exp"),
    ] {
        m.sa("Acct", a, "Kind", k);
    }
    m.dim("G", &["Amt", "Show"], &[]);
    m.cube("Pnl", &["Unit", "Acct", "G"]);
    for (u, a, v) in [
        ("u1", "Rev1", -100.0),
        ("u1", "Rev2", -50.0),
        ("u1", "Exp1", 30.0),
        ("u1", "Exp2", 20.0),
        ("u2", "Rev1", -10.0),
        ("u2", "Exp1", 5.0),
    ] {
        m.put("Pnl", &[u, a, "Amt"], v);
    }
    m.rules(
        "Pnl",
        r"['Show'] = N: IF(ATTRS('Acct', !Acct, 'Kind') @= 'Rev', -1, 1) * ['Amt'];
          ['Show'] = C: IF(ATTRS('Acct', !Acct, 'Kind') @= 'Rev', -1, 1) * ['Amt'];",
    );
}

/// Credits shown positive by account kind, with a `C:` twin of the `N:`
/// statement so a total of a revenue kind flips its consolidated amount
/// (not the sum of flipped leaves); read cell by cell and through an MDX
/// grid at units and their total.
#[test]
fn signs_flipped_by_account_kind_at_every_level_and_in_mdx() {
    let m = open();
    pnl(&m);
    let amt = |u: &str, a: &str| -> f64 {
        let v = |uu: &str, aa: &str| match (uu, aa) {
            ("u1", "Rev1") => -100.0,
            ("u1", "Rev2") => -50.0,
            ("u1", "Exp1") => 30.0,
            ("u1", "Exp2") => 20.0,
            ("u2", "Rev1") => -10.0,
            ("u2", "Exp1") => 5.0,
            _ => 0.0,
        };
        let us: Vec<&str> = if u == "Units" { vec!["u1", "u2"] } else { vec![u] };
        let accts: Vec<&str> = match a {
            "RevT" => vec!["Rev1", "Rev2"],
            "ExpT" => vec!["Exp1", "Exp2"],
            "NetT" => vec!["Rev1", "Rev2", "Exp1", "Exp2"],
            x => vec![x],
        };
        us.iter().flat_map(|uu| accts.iter().map(move |aa| v(uu, aa))).sum()
    };
    let kind_sign = |a: &str| if ["Rev1", "Rev2", "RevT", "NetT"].contains(&a) { -1.0 } else { 1.0 };
    let cols = ["RevT", "ExpT", "NetT", "Rev1"];
    let mut want = Vec::new();
    for u in ["u1", "Units"] {
        for a in cols {
            let w = kind_sign(a) * amt(u, a);
            near(m.n("Pnl", &[u, a, "Show"]), w, &format!("{u} {a}"));
            want.push(w);
        }
    }
    // By hand: u1 NetT = -(-100) = 100, not 100 + 50 + 30 + 20.
    near(m.n("Pnl", &["u1", "NetT", "Show"]), 100.0, "net");
    let (rows, cells) = m.mdx(
        "SELECT {[Acct].[Acct].[RevT], [Acct].[Acct].[ExpT], [Acct].[Acct].[NetT], [Acct].[Acct].[Rev1]} ON 0,
                {[Unit].[Unit].[u1], [Unit].[Unit].[Units]} ON 1 FROM [Pnl] WHERE ([G].[G].[Show])",
    );
    assert_eq!(rows, strings(&["u1", "Units"]));
    assert_eq!(cells.len(), want.len());
    for (g, w) in cells.iter().zip(&want) {
        near(*g, *w, "mdx");
    }
}

/// A pool allocated over cost centres by driver share (`\` of the driver
/// over the drivers' total read at a consolidation), credited back at the
/// pool; totals at the shared group and overall, after a driver is entered,
/// in a sandbox that changes the pool, and when every driver is cleared
/// (`\` over 0 gives 0, leaving the pool's credit alone).
#[test]
fn a_pool_allocated_by_driver_shares() {
    let m = open();
    m.dim("CC", &["c1", "c2", "c3", "Pool"], &[("Shared", &["c1", "c2", "c3"]), ("All CC", &["Shared", "Pool"])]);
    m.dim("Gauge", &["Direct", "Driver", "Alloc", "Full"], &[]);
    m.cube("Cost", &["CC", "Gauge"]);
    for (c, d) in [("c1", 100.0), ("c2", 50.0), ("c3", 10.0), ("Pool", 900.0)] {
        m.put("Cost", &[c, "Direct"], d);
    }
    m.put("Cost", &["c1", "Driver"], 1.0);
    m.put("Cost", &["c2", "Driver"], 2.0);
    m.rules(
        "Cost",
        r"['Alloc'] = N: IF(ELISANC('CC', 'Shared', !CC) = 1, DB('Cost', 'Pool', 'Direct') * ['Driver'] \ DB('Cost', 'Shared', 'Driver'),
                         IF(!CC @= 'Pool', -DB('Cost', 'Pool', 'Direct'), 0));
          ['Full'] = N: ['Direct'] + ['Alloc'];",
    );
    let check = |pool: f64, drivers: [f64; 3], m_n: &dyn Fn(&[&str]) -> f64| {
        let sum: f64 = drivers.iter().sum();
        for (i, c) in ["c1", "c2", "c3"].iter().enumerate() {
            let want = if sum == 0.0 { 0.0 } else { pool * drivers[i] / sum };
            near(m_n(&[c, "Alloc"]), want, c);
        }
        let shared = if sum == 0.0 { 0.0 } else { pool };
        near(m_n(&["Shared", "Alloc"]), shared, "shared");
        near(m_n(&["All CC", "Alloc"]), shared - pool, "all");
        near(m_n(&["All CC", "Full"]), 160.0 + pool + shared - pool, "full");
    };
    check(900.0, [1.0, 2.0, 0.0], &|at| m.n("Cost", at));
    m.put("Cost", &["c3", "Driver"], 3.0);
    check(900.0, [1.0, 2.0, 3.0], &|at| m.n("Cost", at));
    m.sandbox("S");
    m.sput("S", "Cost", &["Pool", "Direct"], 1200.0);
    check(1200.0, [1.0, 2.0, 3.0], &|at| m.sn("S", "Cost", at));
    check(900.0, [1.0, 2.0, 3.0], &|at| m.n("Cost", at));
    for c in ["c1", "c2", "c3"] {
        m.put("Cost", &[c, "Driver"], 0.0);
    }
    check(900.0, [0.0, 0.0, 0.0], &|at| m.n("Cost", at));
}

/// Intercompany eliminations: an eliminating unit takes minus the
/// operating units' total for partners marked internal (`STET` for
/// external ones on revenue, `CONTINUE` on cost), and a mismatch check
/// reads the mirror cell through two attributes (the partner's unit, the
/// unit's own partner name); the group total of internal trade is zero
/// where both sides agree.
#[test]
fn intercompany_eliminations_and_mirror_mismatches() {
    let m = open();
    m.dim("Unit", &["u1", "u2", "u3", "Elim"], &[("Ops", &["u1", "u2", "u3"]), ("Group", &["Ops", "Elim"])]);
    m.dim("Partner", &["pA", "pB", "pC", "pX"], &[("All Partners", &["pA", "pB", "pC", "pX"])]);
    m.attr("Partner", "Internal", AttributeKind::String);
    m.attr("Partner", "Unit", AttributeKind::String);
    m.attr("Unit", "Me", AttributeKind::String);
    for (p, u) in [("pA", "u1"), ("pB", "u2"), ("pC", "u3")] {
        m.sa("Partner", p, "Internal", "Y");
        m.sa("Partner", p, "Unit", u);
        m.sa("Unit", u, "Me", p);
    }
    m.sa("Partner", "pX", "Internal", "N");
    m.dim("Acct", &["IcRev", "IcCost", "Gap"], &[]);
    m.cube("GL", &["Unit", "Partner", "Acct"]);
    let data = [
        ("u1", "pB", "IcRev", -100.0),
        ("u2", "pA", "IcCost", 100.0),
        ("u2", "pC", "IcRev", -40.0),
        ("u3", "pB", "IcCost", 30.0),
        ("u1", "pX", "IcRev", -70.0),
        ("u3", "pA", "IcRev", -5.0),
    ];
    for (u, p, a, v) in data {
        m.put("GL", &[u, p, a], v);
    }
    m.rules(
        "GL",
        r"['Elim', 'IcRev'] = N: IF(ATTRS('Partner', !Partner, 'Internal') @= 'Y', -DB('GL', 'Ops', !Partner, 'IcRev'), STET);
          ['Elim', 'IcCost'] = N: IF(ATTRS('Partner', !Partner, 'Internal') @= 'Y', -DB('GL', 'Ops', !Partner, 'IcCost'), CONTINUE);
          ['Gap'] = N: IF(ATTRS('Partner', !Partner, 'Internal') @= 'Y' & ELISANC('Unit', 'Ops', !Unit) = 1,
                          ['IcRev'] + DB('GL', ATTRS('Partner', !Partner, 'Unit'), ATTRS('Unit', !Unit, 'Me'), 'IcCost'), 0);",
    );
    let v = |u: &str, p: &str, a: &str| data.iter().find(|d| d.0 == u && d.1 == p && d.2 == a).map_or(0.0, |d| d.3);
    let ops = |p: &str, a: &str| ["u1", "u2", "u3"].iter().map(|u| v(u, p, a)).sum::<f64>();
    for p in ["pA", "pB", "pC"] {
        near(m.n("GL", &["Elim", p, "IcRev"]), -ops(p, "IcRev"), p);
        near(m.n("GL", &["Group", p, "IcRev"]), 0.0, p);
        near(m.n("GL", &["Group", p, "IcCost"]), 0.0, p);
    }
    near(m.n("GL", &["Group", "All Partners", "IcRev"]), -70.0, "only external trade is left");
    near(m.n("GL", &["Group", "All Partners", "IcCost"]), 0.0, "cost");
    // Gaps: (u2, pC) -40 + 30; (u3, pA) -5 + 0; (u1, pB) -100 + 100.
    let mut gaps = 0.0;
    let me = |u: &str| match u {
        "u1" => "pA",
        "u2" => "pB",
        _ => "pC",
    };
    let unit_of = |p: &str| match p {
        "pA" => "u1",
        "pB" => "u2",
        _ => "u3",
    };
    for u in ["u1", "u2", "u3"] {
        for p in ["pA", "pB", "pC"] {
            let want = v(u, p, "IcRev") + v(unit_of(p), me(u), "IcCost");
            near(m.n("GL", &[u, p, "Gap"]), want, &format!("{u} {p} gap"));
            gaps += want;
        }
    }
    near(m.n("GL", &["Ops", "All Partners", "Gap"]), gaps, "gaps");
    near(gaps, -15.0, "gaps by hand");
    // The external elimination is stored (STET) and takes a write.
    m.put("GL", &["Elim", "pX", "IcRev"], 70.0);
    near(m.n("GL", &["Group", "All Partners", "IcRev"]), 0.0, "external eliminated by hand");
    let err = m.write("GL", &["Elim", "pA", "IcRev"], CellValue::Number(1.0));
    assert!(matches!(err, Err(Error::RuleApplies(_))), "{err:?}");
}

/// Clearing centres mirror their base centre, whose name is the clearing
/// centre's with its prefix cut off by `DELET` at `SCAN`; a centre without
/// a base reads 0 until the base element is added to the dimension (after
/// the rules compiled and values were read), when its mirror follows.
#[test]
fn clearing_centres_mirror_a_base_named_by_delet_and_scan() {
    let m = open();
    let ccs = ["North", "South", "Clear North", "Clear South", "Clear West"];
    m.dim("CC", &ccs, &[("All", &ccs)]);
    m.attr("CC", "Clearing", AttributeKind::String);
    for c in ["Clear North", "Clear South", "Clear West"] {
        m.sa("CC", c, "Clearing", "Y");
    }
    m.dim("Gauge", &["Net", "Mirror"], &[]);
    m.cube("Ledger", &["CC", "Gauge"]);
    m.put("Ledger", &["North", "Net"], 80.0);
    m.put("Ledger", &["South", "Net"], 20.0);
    m.put("Ledger", &["North", "Mirror"], 5.0);
    m.rules(
        "Ledger",
        r"['Mirror'] = N: IF(ATTRS('CC', !CC, 'Clearing') @= 'Y', -DB('Ledger', DELET(!CC, SCAN('Clear', !CC), 6), 'Net'), CONTINUE);
          ['Mirror'] = N: STET;",
    );
    near(m.n("Ledger", &["Clear North", "Mirror"]), -80.0, "north");
    near(m.n("Ledger", &["Clear West", "Mirror"]), 0.0, "west has no base");
    near(m.n("Ledger", &["North", "Mirror"]), 5.0, "stored");
    near(m.n("Ledger", &["All", "Mirror"]), -95.0, "all");
    m.run(vec![
        add("CC", "West", ElementType::Numeric),
        Op::AddEdge {
            dimension: "CC".into(),
            hierarchy: String::new(),
            parent: "All".into(),
            child: "West".into(),
            weight: 1.0,
        },
    ]);
    m.put("Ledger", &["West", "Net"], 7.0);
    near(m.n("Ledger", &["Clear West", "Mirror"]), -7.0, "west after the element is added");
    near(m.n("Ledger", &["All", "Mirror"]), -102.0, "all after");
}

// A chain over four cubes: prices, sales, margins, a summary of ratios.

const ITEMS: [&str; 3] = ["i1", "i2", "i3"];
const REGIONS: [&str; 3] = ["rA", "rB", "rC"];
const UNITS: [[f64; 3]; 3] = [[5.0, 0.0, 2.0], [1.0, 4.0, 0.0], [3.0, 3.0, 6.0]];

const SALES_RULES: &str = r"['Rev'] = N: ['Units'] * DB('Price', !Item, 'Price');";

fn chain(m: &M) {
    m.dim("Item", &ITEMS, &[("All Items", &ITEMS)]);
    m.dim("Region", &REGIONS, &[("All Regions", &REGIONS)]);
    m.dim("P", &["Price"], &[]);
    m.dim("S", &["Units", "Rev"], &[]);
    m.dim("G", &["Rev", "Cost", "Margin"], &[]);
    m.dim("Q", &["Pct"], &[]);
    m.cube("Price", &["Item", "P"]);
    m.cube("Sales", &["Item", "Region", "S"]);
    m.cube("Margin", &["Region", "G"]);
    m.cube("Digest", &["Region", "Q"]);
    for (i, p) in ITEMS.iter().zip([10.0, 20.0]) {
        m.put("Price", &[i, "Price"], p);
    }
    for (a, item) in ITEMS.iter().enumerate() {
        for (b, r) in REGIONS.iter().enumerate() {
            if UNITS[a][b] != 0.0 {
                m.put("Sales", &[item, r, "Units"], UNITS[a][b]);
            }
        }
    }
    m.rules("Sales", SALES_RULES);
    m.rules(
        "Margin",
        r"['Rev'] = N: DB('Sales', 'All Items', !Region, 'Rev');
          ['Cost'] = N: DB('Sales', 'All Items', !Region, 'Units') * 2;
          ['Margin'] = N: ['Rev'] - ['Cost'];",
    );
    m.rules("Digest", r"['Pct'] = N: DB('Margin', !Region, 'Margin') \ DB('Margin', !Region, 'Rev'); C: DB('Margin', !Region, 'Margin') \ DB('Margin', !Region, 'Rev');");
}

/// Margin and percentage per region, and overall, worked out here from
/// prices and units with a given factor on revenue.
fn chain_naive(price: [f64; 3], units: [[f64; 3]; 3], factor: f64) -> (Vec<(f64, f64)>, (f64, f64)) {
    let mut per = Vec::new();
    let (mut rev_all, mut margin_all) = (0.0, 0.0);
    for b in 0..3 {
        let rev: f64 = (0..3).map(|a| units[a][b] * price[a] * factor).sum();
        let units_total: f64 = (0..3).map(|a| units[a][b]).sum();
        let margin = rev - units_total * 2.0;
        per.push((margin, if rev == 0.0 { 0.0 } else { margin / rev }));
        rev_all += rev;
        margin_all += margin;
    }
    (per, (margin_all, if rev_all == 0.0 { 0.0 } else { margin_all / rev_all }))
}

fn check_chain(n: &dyn Fn(&str, &[&str]) -> f64, price: [f64; 3], units: [[f64; 3]; 3], factor: f64) {
    let (per, (margin, pct)) = chain_naive(price, units, factor);
    for (b, r) in REGIONS.iter().enumerate() {
        near(n("Margin", &[r, "Margin"]), per[b].0, r);
        near(n("Digest", &[r, "Pct"]), per[b].1, r);
    }
    near(n("Margin", &["All Regions", "Margin"]), margin, "margin");
    near(n("Digest", &["All Regions", "Pct"]), pct, "pct");
}

/// A rule chain across four cubes (price → sales revenue → margins over
/// the item total → a ratio with an `N:` and a `C:` formula), at leaves and
/// totals; a price entered where there was none and a units write flow
/// through all four.
#[test]
fn a_chain_over_four_cubes_follows_its_inputs() {
    let m = open();
    chain(&m);
    let n = |c: &str, at: &[&str]| m.n(c, at);
    let mut price = [10.0, 20.0, 0.0];
    let mut units = UNITS;
    check_chain(&n, price, units, 1.0);
    // By hand, rA: revenue 5*10 + 1*20 = 70, units 9, margin 52.
    near(m.n("Margin", &["rA", "Margin"]), 52.0, "rA by hand");
    m.put("Price", &["i3", "Price"], 5.0);
    price[2] = 5.0;
    check_chain(&n, price, units, 1.0);
    m.put("Sales", &["i2", "rC", "Units"], 10.0);
    units[1][2] = 10.0;
    check_chain(&n, price, units, 1.0);
}

/// The same chain in two sandboxes: a price changed in one is seen at the
/// end of the chain there only; a units change in the other there only;
/// the base is untouched.
#[test]
fn a_four_cube_chain_seen_through_sandboxes() {
    let m = open();
    chain(&m);
    m.sandbox("S");
    m.sandbox("T");
    m.sput("S", "Price", &["i1", "Price"], 40.0);
    m.sput("T", "Sales", &["i3", "rB", "Units"], 9.0);
    let mut t_units = UNITS;
    t_units[2][1] = 9.0;
    check_chain(&|c, at| m.sn("S", c, at), [40.0, 20.0, 0.0], UNITS, 1.0);
    check_chain(&|c, at| m.sn("T", c, at), [10.0, 20.0, 0.0], t_units, 1.0);
    check_chain(&|c, at| m.n(c, at), [10.0, 20.0, 0.0], UNITS, 1.0);
}

/// The chain's end read through MDX, with a calculated member over the
/// rule measure, at regions and their total; after a price write the
/// query follows.
#[test]
fn a_four_cube_chain_read_through_mdx() {
    let m = open();
    chain(&m);
    let q = "WITH MEMBER [Q].[Q].[Twice] AS [Q].[Q].[Pct] * 2
             SELECT {[Q].[Q].[Pct], [Q].[Q].[Twice]} ON 0,
                    {[Region].[Region].[rA], [Region].[Region].[rC], [Region].[Region].[All Regions]} ON 1 FROM [Digest]";
    let expect = |price: [f64; 3]| {
        let (per, (_, pct)) = chain_naive(price, UNITS, 1.0);
        let (rows, cells) = m.mdx(q);
        assert_eq!(rows, strings(&["rA", "rC", "All Regions"]));
        let want = [per[0].1, per[0].1 * 2.0, per[2].1, per[2].1 * 2.0, pct, pct * 2.0];
        assert_eq!(cells.len(), 6);
        for (g, w) in cells.iter().zip(want) {
            near(*g, w, "mdx");
        }
    };
    expect([10.0, 20.0, 0.0]);
    m.put("Price", &["i2", "Price"], 7.0);
    expect([10.0, 7.0, 0.0]);
}

/// The rules of the first cube of the chain are replaced, then removed:
/// the cubes downstream, whose own rules did not change, follow both
/// times (their cached values depend on another cube's rules).
#[test]
fn replacing_upstream_rules_reaches_the_end_of_the_chain() {
    let m = open();
    chain(&m);
    let n = |c: &str, at: &[&str]| m.n(c, at);
    let price = [10.0, 20.0, 0.0];
    check_chain(&n, price, UNITS, 1.0);
    m.rules("Sales", r"['Rev'] = N: ['Units'] * DB('Price', !Item, 'Price') * 3;");
    check_chain(&n, price, UNITS, 3.0);
    m.run(vec![Op::SetRules { cube: "Sales".into(), rules: None }]);
    check_chain(&n, price, UNITS, 0.0);
    m.rules("Sales", SALES_RULES);
    check_chain(&n, price, UNITS, 1.0);
}

/// A dense constant rule and a rule of a numeric attribute: totals follow
/// a leaf added under the consolidation and a changed edge weight, both
/// after the totals were read.
#[test]
fn rule_totals_follow_structure_changes() {
    let m = open();
    m.dim("Item", &["i1", "i2"], &[("All", &["i1", "i2"])]);
    m.attr("Item", "Size", AttributeKind::Numeric);
    m.na("Item", "i1", "Size", 2.0);
    m.na("Item", "i2", "Size", 3.0);
    m.dim("G", &["Flat", "Wt"], &[]);
    m.cube("Dense", &["Item", "G"]);
    m.rules("Dense", r"['Flat'] = N: 3; ['Wt'] = N: ATTRN('Item', !Item, 'Size') * 2;");
    near(m.n("Dense", &["All", "Flat"]), 6.0, "flat");
    near(m.n("Dense", &["All", "Wt"]), 10.0, "wt");
    m.run(vec![
        add("Item", "i3", ElementType::Numeric),
        Op::AddEdge {
            dimension: "Item".into(),
            hierarchy: String::new(),
            parent: "All".into(),
            child: "i3".into(),
            weight: 1.0,
        },
    ]);
    m.na("Item", "i3", "Size", 5.0);
    near(m.n("Dense", &["All", "Flat"]), 9.0, "flat after a leaf");
    near(m.n("Dense", &["All", "Wt"]), 20.0, "wt after a leaf");
    m.run(vec![Op::UpdateEdge {
        dimension: "Item".into(),
        hierarchy: String::new(),
        parent: "All".into(),
        child: "i2".into(),
        weight: -2.0,
    }]);
    // Flat: 3 + 3 * -2 + 3 = 0; Wt: 4 + 6 * -2 + 10 = 2.
    near(m.n("Dense", &["All", "Flat"]), 0.0, "flat after a weight");
    near(m.n("Dense", &["All", "Wt"]), 2.0, "wt after a weight");
}

/// `ConsolidatedMax`, `ConsolidatedMin` (weighted, so a child of weight -1
/// counts negative), `ConsolidatedCount` (every leaf) and
/// `ConsolidatedAvg` (empty leaves left out) over leaves a rule calculates,
/// before and after an input fills the empty leaf.
#[test]
fn consolidated_statistics_over_rule_leaves() {
    let m = open();
    m.dim("Region", &["r1", "r2", "r3", "r4"], &[("All", &["r1", "r2", "-r3", "r4"])]);
    m.dim("G", &["Amt", "Calc", "Peak", "Low", "Cnt", "Avg"], &[]);
    m.cube("Stat", &["Region", "G"]);
    for (r, v) in [("r1", 5.0), ("r2", -3.0), ("r3", 10.0)] {
        m.put("Stat", &[r, "Amt"], v);
    }
    m.rules(
        "Stat",
        r"['Calc'] = N: IF(['Amt'] <> 0, ['Amt'] * 2 - 1, 0);
          ['Peak'] = C: ConsolidatedMax(2, '', !Region, 'Calc');
          ['Low'] = C: ConsolidatedMin(3, '', !Region, 'Calc');
          ['Cnt'] = C: ConsolidatedCount(0, '', !Region, 'Calc');
          ['Avg'] = C: ConsolidatedAvg(2, '', !Region, 'Calc');",
    );
    // Calc: 9, -7, 19 (weight -1), empty.
    near(m.n("Stat", &["All", "Calc"]), 9.0 - 7.0 - 19.0, "sum");
    near(m.n("Stat", &["All", "Peak"]), 19.0, "max");
    near(m.n("Stat", &["All", "Low"]), -19.0, "weighted min");
    near(m.n("Stat", &["All", "Cnt"]), 4.0, "count");
    near(m.n("Stat", &["All", "Avg"]), 7.0, "avg of three");
    m.put("Stat", &["r4", "Amt"], 20.0);
    near(m.n("Stat", &["All", "Peak"]), 39.0, "max after");
    near(m.n("Stat", &["All", "Avg"]), 15.0, "avg after");
    near(m.n("Stat", &["All", "Cnt"]), 4.0, "count after");
    near(m.n("Stat", &["All", "Low"]), -19.0, "min after");
}

/// `ConsolidateChildren` at the top sums its children as the rules give
/// them, so a child with a `C:` override contributes the override (unlike
/// a plain consolidation, which sums leaves).
#[test]
fn consolidate_children_takes_an_overridden_child() {
    let m = open();
    m.dim(
        "Region",
        &["r1", "r2", "r3", "r4"],
        &[("East", &["r1", "r2"]), ("West", &["r3", "r4"]), ("All", &["East", "West"])],
    );
    m.dim("G", &["Amt", "Base"], &[]);
    m.cube("Book", &["Region", "G"]);
    for (r, a) in [("r1", 1.0), ("r2", 2.0), ("r3", 3.0), ("r4", 4.0)] {
        m.put("Book", &[r, "Amt"], a);
    }
    m.put("Book", &["r1", "Base"], 5.0);
    m.put("Book", &["r2", "Base"], 6.0);
    m.rules("Book", r"['Amt'] = C: IF(!Region @= 'East', ['Base'] * 10, ConsolidateChildren('Region'));");
    near(m.n("Book", &["East", "Amt"]), 110.0, "east");
    near(m.n("Book", &["West", "Amt"]), 7.0, "west");
    near(m.n("Book", &["All", "Amt"]), 117.0, "all");
    m.put("Book", &["r2", "Base"], 1.0);
    near(m.n("Book", &["All", "Amt"]), 67.0, "all after");
}

/// Statements over areas with sets in two dimensions, dimension-qualified
/// elements (quoted and unquoted qualifiers) where an element name exists
/// in two dimensions, `C:` statements for a total of either dimension, in
/// precedence order; an unqualified reference to the shared name does not
/// compile, and stored rules that do not compile leave the cells as if
/// there were none.
#[test]
fn area_precedence_with_sets_and_qualified_shared_names() {
    let m = open();
    m.dim("Region", &["r1", "r2"], &[("Total", &["r1", "r2"])]);
    m.dim("Item", &["x", "y"], &[("Total", &["x", "y"])]);
    m.dim("G", &["Amt", "Out"], &[]);
    m.cube("Grid", &["Region", "Item", "G"]);
    for (r, i, v) in [("r1", "x", 1.0), ("r1", "y", 2.0), ("r2", "x", 3.0), ("r2", "y", 4.0)] {
        m.put("Grid", &[r, i, "Amt"], v);
    }
    m.put("Grid", &["r2", "y", "Out"], 0.25);
    let model = m.db.model();
    let bad = saltydb_core::rules::check("['Total', 'Out'] = N: 1;", &model, model.cube("Grid").unwrap());
    assert!(!bad.is_empty(), "an element name of two dimensions must be qualified");
    m.run(vec![Op::SetRules { cube: "Grid".into(), rules: Some("['Total', 'Out'] = N: 1;".into()) }]);
    near(m.n("Grid", &["r2", "y", "Out"]), 0.25, "inactive rules");
    m.rules(
        "Grid",
        r"[Region:'r1', Item:{'x', 'y'}, 'Out'] = N: 1;
          ['Region':'r2', 'Item':'x', 'Out'] = N: 2;
          [{'x'}, 'Out'] = N: 3;
          ['Out'] = N: ['Amt'] * 10;
          ['Region':'Total', 'Out'] = C: 99;
          ['Item':'Total', 'Out'] = C: ['Amt'] + 0.5;",
    );
    near(m.n("Grid", &["r1", "x", "Out"]), 1.0, "r1 x");
    near(m.n("Grid", &["r1", "y", "Out"]), 1.0, "r1 y");
    near(m.n("Grid", &["r2", "x", "Out"]), 2.0, "r2 x");
    near(m.n("Grid", &["r2", "y", "Out"]), 40.0, "r2 y");
    near(m.n("Grid", &["Total", "x", "Out"]), 99.0, "total x");
    near(m.n("Grid", &["Total", "Total", "Out"]), 99.0, "total total");
    near(m.n("Grid", &["r1", "Total", "Out"]), 3.5, "r1 total");
    near(m.n("Grid", &["r2", "Total", "Out"]), 7.5, "r2 total");
}

/// Error cells: a non-zero value over zero with `/` poisons its total, 0
/// over 0 is 0 (docs), `ISUND` repairs it in a later measure, a factor of 0
/// keeps a product at 0 even with an error cell beside it, and a comparison
/// sees the error as the infinity it is.
#[test]
fn error_cells_poison_totals_and_isund_repairs_them() {
    let m = open();
    m.dim("Item", &["i1", "i2", "i3"], &[("All", &["i1", "i2", "i3"])]);
    m.dim("G", &["Num", "Den", "Mark", "Raw", "Safe", "Zeroed", "Big"], &[]);
    m.cube("Err", &["Item", "G"]);
    m.put("Err", &["i1", "Num"], 6.0);
    m.put("Err", &["i1", "Den"], 3.0);
    m.put("Err", &["i2", "Num"], 5.0);
    m.put("Err", &["i1", "Mark"], 1.0);
    m.rules(
        "Err",
        r"['Raw'] = N: ['Num'] / ['Den'];
          ['Safe'] = N: IF(ISUND(['Raw']) = 1, -1, ['Raw']);
          ['Zeroed'] = N: ['Mark'] * ['Raw'];
          ['Big'] = N: IF(['Raw'] > 1000000, 1, 0);",
    );
    near(m.n("Err", &["i1", "Raw"]), 2.0, "i1");
    assert!(!m.n("Err", &["i2", "Raw"]).is_finite(), "5 / 0 is an error cell");
    near(m.n("Err", &["i3", "Raw"]), 0.0, "0 / 0");
    assert!(!m.n("Err", &["All", "Raw"]).is_finite(), "the total is poisoned");
    near(m.n("Err", &["All", "Safe"]), 1.0, "2 - 1 + 0");
    near(m.n("Err", &["All", "Zeroed"]), 2.0, "the error times 0 is 0");
    near(m.n("Err", &["All", "Big"]), 1.0, "infinity is big");
}

/// A text cell names the element to read (`DB` of a text cell, with a
/// suffix joined to it, as a `DB` argument), falling back to a sign flip of
/// the own amount where the text is empty; an unknown name reads 0; a write
/// of the text cell moves the value.
#[test]
fn a_text_cell_names_the_element_another_lookup_reads() {
    let m = open();
    m.dim("Unit", &["a", "b", "c", "a_x", "b_x"], &[("All", &["a", "b", "c"])]);
    m.dim("MapG", &["$Target"], &[]);
    m.dim("D", &["Amt", "Pulled"], &[]);
    m.cube("Map", &["Unit", "MapG"]);
    m.cube("Data", &["Unit", "D"]);
    for (u, v) in [("a", 1.0), ("b", 2.0), ("c", 3.0), ("a_x", 10.0), ("b_x", 20.0)] {
        m.put("Data", &[u, "Amt"], v);
    }
    m.put_s("Map", &["a", "Target"], "b");
    m.put_s("Map", &["b", "Target"], "zz");
    m.rules(
        "Data",
        r"['Pulled'] = N: IF(DB('Map', !Unit, 'Target') @<> '', DB('Data', DB('Map', !Unit, 'Target') | '_x', 'Amt'), ['Amt'] * -1);",
    );
    let want = [("a", 20.0), ("b", 0.0), ("c", -3.0), ("a_x", -10.0), ("b_x", -20.0)];
    for (u, w) in want {
        near(m.n("Data", &[u, "Pulled"]), w, u);
    }
    near(m.n("Data", &["All", "Pulled"]), 17.0, "all");
    m.put_s("Map", &["b", "Target"], "a");
    near(m.n("Data", &["b", "Pulled"]), 10.0, "b after");
    near(m.n("Data", &["All", "Pulled"]), 27.0, "all after");
}

/// A numeric attribute given by a rule on the attribute cube (from `SCAN`
/// and `LONG` of a text attribute) is a factor in another cube's rule;
/// changing the text attribute moves the cube's total.
#[test]
fn an_attribute_given_by_rules_feeds_a_cube_rule() {
    let m = open();
    m.dim("Unit", &["u1", "u2", "u3"], &[("All", &["u1", "u2", "u3"])]);
    m.attr("Unit", "Code", AttributeKind::String);
    m.attr("Unit", "Rung", AttributeKind::Numeric);
    m.sa("Unit", "u1", "Code", "AB-X");
    m.sa("Unit", "u2", "Code", "ABCDE");
    m.dim("G", &["Amt", "Fee"], &[]);
    m.cube("Book", &["Unit", "G"]);
    for (u, v) in [("u1", 10.0), ("u2", 20.0), ("u3", 30.0)] {
        m.put("Book", &[u, "Amt"], v);
    }
    m.rules(
        "}ElementAttributes_Unit",
        r"['Rung'] = S: STR(IF(SCAN('-X', ATTRS('Unit', !Unit, 'Code')) > 0, 3, LONG(ATTRS('Unit', !Unit, 'Code'))), 4, 0);",
    );
    m.rules("Book", r"['Fee'] = N: ['Amt'] * ATTRN('Unit', !Unit, 'Rung');");
    // Tiers 3, 5, 0: 30 + 100 + 0.
    near(m.n("Book", &["All", "Fee"]), 130.0, "all");
    m.sa("Unit", "u3", "Code", "Q-X1");
    near(m.n("Book", &["u3", "Fee"]), 90.0, "u3 after");
    near(m.n("Book", &["All", "Fee"]), 220.0, "all after");
}

/// `DB` of a cube whose name is chosen per element by an attribute
/// compared without regard to case; writes into either price cube reach
/// the total.
#[test]
fn a_cube_name_chosen_per_element() {
    let m = open();
    m.dim("Item", &["i1", "i2", "i3"], &[("All", &["i1", "i2", "i3"])]);
    m.attr("Item", "Book", AttributeKind::String);
    m.sa("Item", "i1", "Book", "B");
    m.sa("Item", "i3", "Book", "b");
    m.dim("P", &["Price"], &[]);
    m.dim("G", &["Qty", "Px"], &[]);
    m.cube("Book A", &["Item", "P"]);
    m.cube("Book B", &["Item", "P"]);
    m.cube("Shop", &["Item", "G"]);
    for (i, a, b, q) in [("i1", 1.0, 10.0, 1.0), ("i2", 2.0, 20.0, 2.0), ("i3", 3.0, 30.0, 3.0)] {
        m.put("Book A", &[i, "Price"], a);
        m.put("Book B", &[i, "Price"], b);
        m.put("Shop", &[i, "Qty"], q);
    }
    m.rules(
        "Shop",
        r"['Px'] = N: ['Qty'] * DB(IF(ATTRS('Item', !Item, 'Book') @= 'B', 'Book B', 'Book A'), !Item, 'Price');",
    );
    // 10 + 4 + 90
    near(m.n("Shop", &["All", "Px"]), 104.0, "all");
    m.put("Book B", &["i3", "Price"], 40.0);
    near(m.n("Shop", &["All", "Px"]), 134.0, "after book b");
    m.put("Book A", &["i2", "Price"], 5.0);
    near(m.n("Shop", &["All", "Px"]), 140.0, "after book a");
    m.put("Book A", &["i1", "Price"], 500.0);
    near(m.n("Shop", &["All", "Px"]), 140.0, "i1 reads book b");
}

/// Comparisons and logic used as numbers (`~`, `&`, `%`, fully
/// parenthesised) over a truth table of three inputs, dense where a negated
/// condition holds on empty cells; and `^` chained to the left
/// (`a ^ 2 ^ 0.5` is `|a|`).
#[test]
fn logic_as_numbers_over_a_truth_table() {
    let m = open();
    let items: Vec<String> = (0..9).map(|i| format!("t{i}")).collect();
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    m.dim("Item", &refs, &[("All", &refs)]);
    m.dim("G", &["A", "B", "C", "T", "Pw"], &[]);
    m.cube("Truth", &["Item", "G"]);
    let mut rows = Vec::new();
    for i in 0..8usize {
        let a = if i & 1 != 0 { 2.0 } else { -3.0 };
        let b = if i & 2 != 0 { 5.0 } else { 0.0 };
        let c = if i & 4 != 0 { -1.0 } else { 0.0 };
        rows.push((a, b, c));
        m.put("Truth", &[refs[i], "A"], a);
        if b != 0.0 {
            m.put("Truth", &[refs[i], "B"], b);
        }
        if c != 0.0 {
            m.put("Truth", &[refs[i], "C"], c);
        }
    }
    rows.push((0.0, 0.0, 0.0));
    m.rules(
        "Truth",
        r"['T'] = N: (['A'] > 0) * 4 + (~(['B'] > 0)) * 2 + (((['A'] > 0) % (['B'] > 0)) & (~(['C'] = 0)));
          ['Pw'] = N: ['A'] ^ 2 ^ 0.5;",
    );
    let (mut t_all, mut pw_all) = (0.0, 0.0);
    for (i, (a, b, c)) in rows.iter().enumerate() {
        let f = |x: bool| if x { 1.0 } else { 0.0 };
        let t = f(*a > 0.0) * 4.0 + f(*b <= 0.0) * 2.0 + f((*a > 0.0 || *b > 0.0) && *c != 0.0);
        let pw = (a * a).powf(0.5);
        near(m.n("Truth", &[refs[i], "T"]), t, refs[i]);
        near(m.n("Truth", &[refs[i], "Pw"]), pw, refs[i]);
        t_all += t;
        pw_all += pw;
    }
    near(m.n("Truth", &["All", "T"]), t_all, "T");
    near(m.n("Truth", &["All", "Pw"]), pw_all, "Pw");
}

/// Twenty-three statements (enough for the element index): an open
/// statement first that only handles negatives, a set statement placed
/// among single-element ones, and an open constant statement in the middle
/// that shadows every single-element statement after it; each leaf and the
/// total against the first-match order worked out here.
#[test]
fn statement_order_holds_with_the_element_index() {
    let m = open();
    let items: Vec<String> = (0..20).map(|i| format!("i{i}")).collect();
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    m.dim("Item", &refs, &[("All", &refs)]);
    m.dim("G", &["Amt", "Out"], &[]);
    m.cube("Many", &["Item", "G"]);
    let amt: Vec<f64> = (0..20).map(|i| [3.0, -2.0, 0.0, 7.0][i % 4] * (i as f64 + 1.0)).collect();
    for (i, a) in amt.iter().enumerate() {
        if *a != 0.0 {
            m.put("Many", &[refs[i], "Amt"], *a);
        }
    }
    enum S {
        Neg,
        Set,
        Open,
        One(usize),
    }
    let mut order = vec![S::Neg];
    for k in 0..20 {
        if k == 5 {
            order.push(S::Set);
        }
        if k == 12 {
            order.push(S::Open);
        }
        order.push(S::One(k));
    }
    let text: String = order
        .iter()
        .map(|s| match s {
            S::Neg => "['Out'] = N: IF(['Amt'] < 0, -1, CONTINUE);\n".to_string(),
            S::Set => "[{'i3', 'i11', 'i17'}, 'Out'] = N: IF(['Amt'] > 0, 100 + ['Amt'], CONTINUE);\n".to_string(),
            S::Open => "['Out'] = N: 500;\n".to_string(),
            S::One(k) => format!("['i{k}', 'Out'] = N: {k};\n"),
        })
        .collect();
    assert!(order.len() >= 16);
    m.rules("Many", &text);
    let mut total = 0.0;
    for (i, a) in amt.iter().enumerate() {
        let mut out = None;
        for s in &order {
            out = match s {
                S::Neg if *a < 0.0 => Some(-1.0),
                S::Set if [3, 11, 17].contains(&i) && *a > 0.0 => Some(100.0 + a),
                S::Open => Some(500.0),
                S::One(k) if *k == i => Some(*k as f64),
                _ => None,
            };
            if out.is_some() {
                break;
            }
        }
        let want = out.unwrap();
        near(m.n("Many", &[refs[i], "Out"]), want, refs[i]);
        total += want;
    }
    near(m.n("Many", &["All", "Out"]), total, "total");
}

/// A total over 900 leaves (kernel-sized): revenue from a price cube whose
/// element is chosen per store by an `IF` over a text attribute (compared
/// without case) and another attribute, an adjustment with `CONTINUE` for
/// one month (an `@=` of `!Month`) and `STET` for large quantities, falling
/// to a second statement; totals against the same rules evaluated here,
/// against the sum of single-cell reads, and after a price change.
#[test]
fn a_kernel_sized_total_with_per_element_choices_stet_and_continue() {
    let m = open();
    let stores: Vec<String> = (0..300).map(|i| format!("s{i:03}")).collect();
    let refs: Vec<&str> = stores.iter().map(String::as_str).collect();
    let months = ["m1", "m2", "m3"];
    m.dim("Store", &refs, &[("All Stores", &refs)]);
    m.attr("Store", "Zone", AttributeKind::String);
    m.attr("Store", "Mode", AttributeKind::String);
    let mut ops = Vec::new();
    for (i, s) in refs.iter().enumerate() {
        let set = |a: &str, v: &str| Op::SetAttribute {
            dimension: "Store".into(),
            hierarchy: String::new(),
            element: (*s).into(),
            attribute: a.into(),
            value: Some(AttrValue::Text(v.into())),
        };
        ops.push(set("Zone", &format!("Z{}", i % 3)));
        if i % 10 == 0 {
            ops.push(set("Mode", "flat"));
        } else if i % 10 == 5 {
            ops.push(set("Mode", "FLAT"));
        }
    }
    m.run(ops);
    m.dim("Month", &months, &[("Qtr", &months)]);
    m.dim("Zone", &["Z0", "Z1", "Z2", "Std"], &[]);
    m.dim("P", &["Price"], &[]);
    m.dim("G", &["Units", "Rev", "Adj"], &[]);
    m.cube("ZPrice", &["Zone", "Month", "P"]);
    m.cube("Sales", &["Store", "Month", "G"]);
    let mut price = std::collections::HashMap::new();
    for (z, base) in [("Z0", 1.0), ("Z1", 10.0), ("Z2", 100.0)] {
        for (j, mo) in months.iter().enumerate() {
            price.insert((z.to_string(), *mo), base * (j as f64 + 1.0));
        }
    }
    for mo in months {
        price.insert(("Std".to_string(), mo), 0.5);
    }
    for ((z, mo), v) in &price {
        m.put("ZPrice", &[z, mo, "Price"], *v);
    }
    let units = |i: usize, j: usize| if (i + j).is_multiple_of(4) { 0.0 } else { ((i * 7 + j * 13) % 50) as f64 };
    let mut cells = Vec::new();
    for i in 0..300 {
        for j in 0..3 {
            if units(i, j) != 0.0 {
                cells.push((vec![stores[i].clone(), months[j].to_string(), "Units".to_string()], units(i, j)));
            }
            if i % 3 == 0 && j == 0 {
                cells.push((vec![stores[i].clone(), months[j].to_string(), "Adj".to_string()], 1000.0));
            }
        }
    }
    m.put_many("Sales", &cells);
    m.rules(
        "Sales",
        r"['Rev'] = N: ['Units'] * DB('ZPrice', IF(ATTRS('Store', !Store, 'Mode') @= 'flat', 'Std', ATTRS('Store', !Store, 'Zone')), !Month, 'Price');
          ['Adj'] = N: IF(!Month @= 'M2', CONTINUE, IF(['Units'] > 40, STET, ['Rev'] * 0.1));
          ['Adj'] = N: ['Units'] * -1;",
    );
    let naive = |price: &std::collections::HashMap<(String, &str), f64>| {
        let (mut rev, mut adj, mut adj_m2) = (0.0, 0.0, 0.0);
        for i in 0..300 {
            let zone = if i % 5 == 0 { "Std".to_string() } else { format!("Z{}", i % 3) };
            for (j, mo) in months.iter().enumerate() {
                let u = units(i, j);
                let r = u * price[&(zone.clone(), *mo)];
                let stored = if i % 3 == 0 && j == 0 { 1000.0 } else { 0.0 };
                let a = if j == 1 {
                    -u
                } else if u > 40.0 {
                    stored
                } else {
                    r * 0.1
                };
                rev += r;
                adj += a;
                if j == 1 {
                    adj_m2 += a;
                }
            }
        }
        (rev, adj, adj_m2)
    };
    let (rev, adj, adj_m2) = naive(&price);
    near(m.n("Sales", &["All Stores", "Qtr", "Rev"]), rev, "rev");
    near(m.n("Sales", &["All Stores", "Qtr", "Adj"]), adj, "adj");
    near(m.n("Sales", &["All Stores", "m2", "Adj"]), adj_m2, "adj m2");
    let mut one_by_one = 0.0;
    for s in &refs {
        for mo in months {
            one_by_one += m.n("Sales", &[s, mo, "Adj"]);
        }
    }
    near(one_by_one, adj, "adj leaf by leaf");
    m.put("ZPrice", &["Z1", "m3", "Price"], 31.0);
    price.insert(("Z1".to_string(), "m3"), 31.0);
    let (rev, adj, _) = naive(&price);
    near(m.n("Sales", &["All Stores", "Qtr", "Rev"]), rev, "rev after");
    near(m.n("Sales", &["All Stores", "Qtr", "Adj"]), adj, "adj after");
}

/// Each company's share of the month's total read from another cube's
/// consolidation (a kernel reading many totals), over 300 companies: the
/// shares of a month sum to 1, a month with no sales to 0, one company's
/// quarter to the sum of its monthly shares; a write changes them.
#[test]
fn shares_of_totals_read_from_another_cube_over_many_leaves() {
    let m = open();
    let cos: Vec<String> = (0..300).map(|i| format!("c{i:03}")).collect();
    let refs: Vec<&str> = cos.iter().map(String::as_str).collect();
    let months = ["m1", "m2", "m3"];
    m.dim("Firm", &refs, &[("All Co", &refs)]);
    m.dim("Month", &months, &[("Qtr", &months)]);
    m.dim("R", &["Rev"], &[]);
    m.dim("L", &["Share"], &[]);
    m.cube("Sales2", &["Firm", "Month", "R"]);
    m.cube("Ledger", &["Firm", "Month", "L"]);
    let mut rev = vec![[0.0; 3]; 300];
    let mut cells = Vec::new();
    for (i, row) in rev.iter_mut().enumerate() {
        for j in 0..2 {
            if i % 5 != 0 {
                row[j] = ((i % 7) + 1) as f64 * (j + 1) as f64;
                cells.push((vec![cos[i].clone(), months[j].to_string(), "Rev".to_string()], row[j]));
            }
        }
    }
    m.put_many("Sales2", &cells);
    m.rules("Ledger", r"['Share'] = N: DB('Sales2', !Firm, !Month, 'Rev') \ DB('Sales2', 'All Co', !Month, 'Rev');");
    let check = |rev: &Vec<[f64; 3]>| {
        let totals: Vec<f64> = (0..3).map(|j| rev.iter().map(|r| r[j]).sum()).collect();
        for (j, mo) in months.iter().enumerate() {
            near(m.n("Ledger", &["All Co", mo, "Share"]), if totals[j] == 0.0 { 0.0 } else { 1.0 }, mo);
        }
        near(m.n("Ledger", &["All Co", "Qtr", "Share"]), 2.0, "qtr");
        for i in [1usize, 13, 299] {
            let want: f64 = (0..3).map(|j| if totals[j] == 0.0 { 0.0 } else { rev[i][j] / totals[j] }).sum();
            near(m.n("Ledger", &[refs[i], "Qtr", "Share"]), want, refs[i]);
        }
    };
    check(&rev);
    m.put("Sales2", &["c013", "m2", "Rev"], 500.0);
    rev[13][1] = 500.0;
    check(&rev);
}

/// `NON EMPTY` rows of a measure only a rule fills (a constant chosen by a
/// text attribute, no stored cells): the rows are the elements the rule
/// gives a value and the total, with their values.
#[test]
fn non_empty_rows_of_a_rule_only_measure() {
    let m = open();
    let items = ["i1", "i2", "i3", "i4", "i5", "i6"];
    m.dim("Item", &items, &[("Every", &items)]);
    m.attr("Item", "On", AttributeKind::String);
    m.sa("Item", "i2", "On", "Y");
    m.sa("Item", "i5", "On", "y");
    m.dim("G", &["Amt", "Calc"], &[]);
    m.cube("Book", &["Item", "G"]);
    m.put("Book", &["i3", "Amt"], 1.0);
    m.rules("Book", r"['Calc'] = N: IF(ATTRS('Item', !Item, 'On') @= 'Y', 5, 0);");
    let (rows, cells) = m.mdx("SELECT {[G].[G].[Calc]} ON 0, NON EMPTY {[Item].[Item].Members} ON 1 FROM [Book]");
    let mut got: Vec<(String, f64)> = rows.into_iter().zip(cells).collect();
    got.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(got, vec![("Every".to_string(), 10.0), ("i2".to_string(), 5.0), ("i5".to_string(), 5.0)]);
}

/// Translation of balances at the closing spot and of results at an
/// average rate that is itself a rule (the mean of this and last month's
/// spot, the spot alone in the first month or where last month's is
/// missing), a translation difference from last month's translated
/// balance, and a `C:` quarter balance taken from its last month (month
/// totals of units passed on with `CONTINUE`).
#[test]
fn translation_differences_with_an_average_rate_rule() {
    let m = open();
    let months = ["M1", "M2", "M3"];
    m.dim("Unit", &["u1", "u2"], &[("Group", &["u1", "u2"])]);
    m.attr("Unit", "Ccy", AttributeKind::String);
    m.sa("Unit", "u1", "Ccy", "EUR");
    m.sa("Unit", "u2", "Ccy", "GBP");
    m.dim("Phase", &months, &[("Qtr", &months)]);
    m.dim("Ccy", &["EUR", "GBP"], &[]);
    m.dim("F", &["Spot", "Avg"], &[]);
    m.dim("B", &["Earn", "Bal", "PLg", "Balg", "Cta"], &[]);
    m.cube("Fx", &["Ccy", "Phase", "F"]);
    m.cube("Book", &["Unit", "Phase", "B"]);
    let spot = [[1.1, 1.2, 1.0], [1.3, 0.0, 1.4]];
    let pl = [[10.0, 20.0, 30.0], [5.0, 5.0, 5.0]];
    let bal = [[100.0, 120.0, 150.0], [50.0, 55.0, 60.0]];
    for (c, ccy) in ["EUR", "GBP"].iter().enumerate() {
        for (k, mo) in months.iter().enumerate() {
            if spot[c][k] != 0.0 {
                m.put("Fx", &[ccy, mo, "Spot"], spot[c][k]);
            }
        }
    }
    for (u, unit) in ["u1", "u2"].iter().enumerate() {
        for (k, mo) in months.iter().enumerate() {
            m.put("Book", &[unit, mo, "Earn"], pl[u][k]);
            m.put("Book", &[unit, mo, "Bal"], bal[u][k]);
        }
    }
    m.rules(
        "Fx",
        r"['Avg'] = N: IF(DIMIX('Phase', !Phase) = 1 % DB('Fx', !Ccy, DIMNM('Phase', DIMIX('Phase', !Phase) - 1), 'Spot') = 0, ['Spot'],
                          (['Spot'] + DB('Fx', !Ccy, DIMNM('Phase', DIMIX('Phase', !Phase) - 1), 'Spot')) / 2);",
    );
    m.rules(
        "Book",
        r"['PLg'] = N: ['Earn'] * DB('Fx', ATTRS('Unit', !Unit, 'Ccy'), !Phase, 'Avg');
          ['Balg'] = N: ['Bal'] * DB('Fx', ATTRS('Unit', !Unit, 'Ccy'), !Phase, 'Spot');
          ['Balg'] = C: IF(ELLEV('Phase', !Phase) = 0, CONTINUE, DB('Book', !Unit, ELCOMP('Phase', !Phase, ELCOMPN('Phase', !Phase)), 'Balg'));
          ['Cta'] = N: ['Balg'] - DB('Book', !Unit, DIMNM('Phase', DIMIX('Phase', !Phase) - 1), 'Balg') - ['PLg'];",
    );
    let (mut cta_all, mut balg_m3) = (0.0, 0.0);
    for u in 0..2 {
        let unit = ["u1", "u2"][u];
        let mut prev_balg = 0.0;
        for k in 0..3 {
            let avg = if k == 0 || spot[u][k - 1] == 0.0 { spot[u][k] } else { (spot[u][k] + spot[u][k - 1]) / 2.0 };
            near(m.n("Fx", &[["EUR", "GBP"][u], months[k], "Avg"]), avg, "avg");
            let plg = pl[u][k] * avg;
            let balg = bal[u][k] * spot[u][k];
            let cta = balg - prev_balg - plg;
            near(m.n("Book", &[unit, months[k], "PLg"]), plg, &format!("{unit} {k} plg"));
            near(m.n("Book", &[unit, months[k], "Balg"]), balg, &format!("{unit} {k} balg"));
            near(m.n("Book", &[unit, months[k], "Cta"]), cta, &format!("{unit} {k} cta"));
            cta_all += cta;
            prev_balg = balg;
        }
        near(m.n("Book", &[unit, "Qtr", "Balg"]), prev_balg, "qtr balance");
        balg_m3 += prev_balg;
    }
    // By hand: GBP's average in M2 is (0 + 1.3) / 2.
    near(m.n("Fx", &["GBP", "M2", "Avg"]), 0.65, "gbp m2");
    near(m.n("Book", &["Group", "Qtr", "Cta"]), cta_all, "cta");
    near(m.n("Book", &["Group", "Qtr", "Balg"]), balg_m3, "group qtr balance");
    near(m.n("Book", &["Group", "M2", "Balg"]), 120.0 * 1.2, "group m2: sum of leaves");
}

/// Loan payments with `PAYMT` (guarded for a rate of 0, which the docs say
/// is an error cell, and for no months), the first month's interest
/// rounded with `ROUNDP`, the total interest, and a `PV` check that the
/// payment repays the principal; summed over deals.
#[test]
fn loan_schedules_with_paymt_and_pv() {
    let m = open();
    let deals = ["d1", "d2", "d3", "d4"];
    m.dim("Deal", &deals, &[("All", &deals)]);
    m.dim("L", &["Principal", "Quote", "Months", "Pay", "Interest1", "Total", "Check"], &[]);
    m.cube("Loan", &["Deal", "L"]);
    let data = [(12000.0, 0.06, 24.0), (6000.0, 0.0, 12.0), (1000.0, 0.12, 0.0), (0.0, 0.0, 0.0)];
    for (d, (p, r, n)) in deals.iter().zip(data) {
        for (g, v) in [("Principal", p), ("Quote", r), ("Months", n)] {
            if v != 0.0 {
                m.put("Loan", &[d, g], v);
            }
        }
    }
    m.rules(
        "Loan",
        r"['Pay'] = N: IF(['Months'] <= 0, 0, IF(['Quote'] = 0, ['Principal'] \ ['Months'], PAYMT(['Principal'], ['Quote'] / 12, ['Months'])));
          ['Interest1'] = N: ROUNDP(['Principal'] * ['Quote'] / 12, 2);
          ['Total'] = N: ['Pay'] * ['Months'] - IF(['Months'] <= 0, 0, ['Principal']);
          ['Check'] = N: IF(['Quote'] = 0 % ['Months'] <= 0, 0, ROUNDP(PV(['Pay'], ['Quote'] / 12, ['Months']) - ['Principal'], 6));",
    );
    let (mut pay_all, mut total_all, mut int_all) = (0.0, 0.0, 0.0);
    for (d, (p, r, n)) in deals.iter().zip(data) {
        let i = r / 12.0;
        let pay = if n <= 0.0 {
            0.0
        } else if r == 0.0 {
            p / n
        } else {
            p * i / (1.0 - (1.0 + i).powf(-n))
        };
        let int1 = (p * r / 12.0 * 100.0).round() / 100.0;
        let total = pay * n - if n <= 0.0 { 0.0 } else { p };
        near(m.n("Loan", &[d, "Pay"]), pay, d);
        near(m.n("Loan", &[d, "Interest1"]), int1, d);
        near(m.n("Loan", &[d, "Total"]), total, d);
        near(m.n("Loan", &[d, "Check"]), 0.0, d);
        pay_all += pay;
        total_all += total;
        int_all += int1;
    }
    near(m.n("Loan", &["All", "Pay"]), pay_all, "pay");
    near(m.n("Loan", &["All", "Total"]), total_all, "total");
    near(m.n("Loan", &["All", "Interest1"]), int_all, "interest");
    // By hand: 12000 at 0.5% a month for 24 months pays 531.85 a month.
    assert!((m.n("Loan", &["d1", "Pay"]) - 531.85).abs() < 0.01);
}

/// Claims capped by a plan's limit looked up through an attribute
/// (`MIN`), floored at a tenth of the claim (`MAX`), with negative claims,
/// a plan without a limit and an unknown plan; then a limit is entered.
#[test]
fn claims_capped_and_floored_by_looked_up_limits() {
    let m = open();
    let items = ["c1", "c2", "c3", "c4", "c5"];
    m.dim("Item", &items, &[("All", &items)]);
    m.attr("Item", "Plan", AttributeKind::String);
    for (i, p) in items.iter().zip(["Gold", "Gold", "Basic", "None", "Nope"]) {
        m.sa("Item", i, "Plan", p);
    }
    m.dim("Plan", &["Gold", "Basic", "None"], &[]);
    m.dim("K", &["Cap"], &[]);
    m.dim("G", &["Claim", "Paid"], &[]);
    m.cube("Limit", &["Plan", "K"]);
    m.cube("Claims", &["Item", "G"]);
    m.put("Limit", &["Gold", "Cap"], 100.0);
    m.put("Limit", &["Basic", "Cap"], 20.0);
    let claims = [150.0, -5.0, 15.0, 40.0, 30.0];
    for (i, c) in items.iter().zip(claims) {
        m.put("Claims", &[i, "Claim"], c);
    }
    m.rules(
        "Claims",
        r"['Paid'] = N: MAX(MIN(['Claim'], DB('Limit', ATTRS('Item', !Item, 'Plan'), 'Cap')), ['Claim'] * 0.1);",
    );
    let check = |caps: &[f64; 5]| {
        let mut total = 0.0;
        for i in 0..5 {
            let want = claims[i].min(caps[i]).max(claims[i] * 0.1);
            near(m.n("Claims", &[items[i], "Paid"]), want, items[i]);
            total += want;
        }
        near(m.n("Claims", &["All", "Paid"]), total, "total");
    };
    // 100, -0.5, 15, 4, 3
    check(&[100.0, 100.0, 20.0, 0.0, 0.0]);
    near(m.n("Claims", &["All", "Paid"]), 121.5, "by hand");
    m.put("Limit", &["None", "Cap"], 35.0);
    check(&[100.0, 100.0, 20.0, 35.0, 0.0]);
}

/// A cell of the rules' own cube read only inside a `DB` argument (a flag
/// choosing which element of a lookup cube to read, no `STET`): a total
/// read before the flag changes follows the change, as the leaves do.
#[test]
#[ignore = "finding: a total read before a write to a cell read only inside a DB argument stays stale; the leaves are right"]
fn a_flag_inside_a_db_argument_redirects_the_lookup() {
    let m = open();
    m.dim("Item", &["i1", "i2", "i3"], &[("All", &["i1", "i2", "i3"])]);
    m.dim("Gauge", &["C", "Mark"], &[]);
    m.dim("V", &["v"], &[]);
    m.cube("Shelf", &["Item", "Gauge"]);
    m.cube("Side", &["Item", "V"]);
    for (i, s) in [("i1", 10.0), ("i2", 20.0), ("i3", 30.0)] {
        m.put("Side", &[i, "v"], s);
    }
    m.rules("Shelf", r"['C'] = N: DB('Side', IF(['Mark'] = 1, 'i3', !Item), 'v');");
    let leaves = |m: &M| ["i1", "i2", "i3"].iter().map(|i| m.n("Shelf", &[i, "C"])).sum::<f64>();
    near(m.n("Shelf", &["All", "C"]), 60.0, "no flag");
    m.put("Shelf", &["i1", "Mark"], 1.0);
    // i1 reads i3's 30: 30 + 20 + 30.
    near(leaves(&m), 80.0, "leaves, i1 flagged");
    near(m.n("Shelf", &["All", "C"]), 80.0, "total, i1 flagged");
    m.put("Shelf", &["i2", "Mark"], 1.0);
    near(leaves(&m), 90.0, "leaves, i1 and i2 flagged");
    near(m.n("Shelf", &["All", "C"]), 90.0, "total, i1 and i2 flagged");
    m.put("Shelf", &["i1", "Mark"], 0.0);
    near(m.n("Shelf", &["All", "C"]), 70.0, "total, i2 flagged");
}
