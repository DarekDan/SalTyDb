//! The model and users of the concurrency measurements (the engine's
//! `concurrency_perf` and the server's): a chain of rule cubes, two
//! hierarchies of Region and of Product, string rules, an attribute
//! lookup, and users of different rights. See `concurrency_perf.rs`.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use saltydb_core::config::SyncMode;
use saltydb_core::{AttrValue, AttributeKind, CellValue, CellWrite, Database, DatabaseConfig, ElementType, Op};

pub const TERRITORIES: usize = 8;
pub const FAMILIES: usize = 12;
pub const ZONES: usize = 5;
pub const BRANDS: usize = 10;
pub const CURRENCIES: usize = 4;
pub const VERSIONS: [&str; 3] = ["Actual", "Budget", "Forecast"];

pub fn env_or<T: std::str::FromStr>(name: &str, fallback: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(fallback)
}

#[derive(Clone, Copy)]
pub struct Sizes {
    pub per_territory: usize,
    pub per_family: usize,
    pub users: usize,
    pub seconds: f64,
}

pub fn sizes() -> Sizes {
    let scale: f64 = env_or("SALTYDB_CONC_SCALE", 1.0);
    Sizes {
        per_territory: ((12.0 * scale) as usize).max(2),
        per_family: ((20.0 * scale) as usize).max(2),
        users: env_or("SALTYDB_CONC_USERS", 96usize).max(1),
        seconds: env_or("SALTYDB_CONC_SECONDS", 1.5f64),
    }
}

pub fn month(m: usize) -> String {
    format!("M{:02}", m + 1)
}
pub fn region(t: usize, i: usize) -> String {
    format!("r{t}x{i}")
}
pub fn product(f: usize, j: usize) -> String {
    format!("p{f}x{j}")
}

pub fn add(d: &str, h: &str, n: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: d.into(), hierarchy: h.into(), name: n.into(), element_type: t }
}
pub fn edge(d: &str, h: &str, p: &str, c: &str) -> Op {
    Op::AddEdge { dimension: d.into(), hierarchy: h.into(), parent: p.into(), child: c.into(), weight: 1.0 }
}
pub fn flat(ops: &mut Vec<Op>, d: &str, names: &[String]) {
    ops.push(Op::CreateDimension { name: d.into() });
    for n in names {
        ops.push(add(d, "", n, ElementType::Numeric));
    }
}

/// A user of the model: the slices it reads and writes, and its groups.
#[derive(Clone)]
pub struct User {
    pub name: String,
    pub territory: usize,
    pub family: usize,
    /// The version it plans in (viewers: Actual).
    pub version: &'static str,
    pub groups: Vec<String>,
    pub admin: bool,
}

pub fn users(s: &Sizes) -> Vec<User> {
    (0..s.users)
        .map(|u| {
            let viewer = u % 3 == 0;
            let partial = u % 2 == 1;
            let mut groups = vec![
                format!("T{}", u % TERRITORIES),
                if viewer { "Viewers" } else { "Planners" }.to_string(),
                if partial { "Partial" } else { "Full" }.to_string(),
            ];
            let admin = u % 16 == 15;
            if admin {
                groups.push("ADMIN".into());
            }
            User {
                name: format!("user{u}"),
                territory: u % TERRITORIES,
                // (Partial users see neither F0 nor F1.)
                family: if partial { 2 + u % (FAMILIES - 2) } else { u % FAMILIES },
                version: if viewer {
                    "Actual"
                } else if u % 2 == 0 {
                    "Budget"
                } else {
                    "Forecast"
                },
                groups,
                admin,
            }
        })
        .collect()
}

/// The model, its data, rules, users and rights.
pub fn build(dir: &std::path::Path, s: &Sizes) -> Arc<Database> {
    let mut c = DatabaseConfig::in_dir("Conc", dir);
    // (`SALTYDB_CONC_SYNC=always`: each commit on disk before it returns,
    // several per sync of the log, as a server keeps them by default.)
    c.storage.sync_mode = match std::env::var("SALTYDB_CONC_SYNC").as_deref() {
        Ok("always") => SyncMode::Always,
        _ => SyncMode::Never,
    };
    let db = Database::open(c).unwrap();
    fill(&db, s, None);
    db
}

/// Makes the model in an empty database: dimensions, cubes, data, rules,
/// users (with `password_hash`, when given) and their rights.
pub fn fill(db: &Database, s: &Sizes, password_hash: Option<&str>) {
    let mut ops = Vec::new();
    // Region: World > T0..T7 > leaves; Zones: Z0..Z4 over the same leaves.
    ops.push(Op::CreateDimension { name: "Region".into() });
    ops.push(add("Region", "", "World", ElementType::Consolidated));
    for t in 0..TERRITORIES {
        ops.push(add("Region", "", &format!("T{t}"), ElementType::Consolidated));
        ops.push(edge("Region", "", "World", &format!("T{t}")));
        for i in 0..s.per_territory {
            ops.push(add("Region", "", &region(t, i), ElementType::Numeric));
            ops.push(edge("Region", "", &format!("T{t}"), &region(t, i)));
        }
    }
    ops.push(Op::CreateHierarchy { dimension: "Region".into(), name: "Zones".into() });
    ops.push(add("Region", "Zones", "AllZones", ElementType::Consolidated));
    for z in 0..ZONES {
        ops.push(add("Region", "Zones", &format!("Z{z}"), ElementType::Consolidated));
        ops.push(edge("Region", "Zones", "AllZones", &format!("Z{z}")));
    }
    for t in 0..TERRITORIES {
        for i in 0..s.per_territory {
            ops.push(add("Region", "Zones", &region(t, i), ElementType::Numeric));
            ops.push(edge("Region", "Zones", &format!("Z{}", (t * s.per_territory + i) % ZONES), &region(t, i)));
        }
    }
    ops.push(Op::AddAttribute { dimension: "Region".into(), name: "Currency".into(), kind: AttributeKind::String });
    // Product: AllProducts > F0..F11 > leaves; Brand: B0..B9 over the same leaves.
    ops.push(Op::CreateDimension { name: "Product".into() });
    ops.push(add("Product", "", "AllProducts", ElementType::Consolidated));
    for f in 0..FAMILIES {
        ops.push(add("Product", "", &format!("F{f}"), ElementType::Consolidated));
        ops.push(edge("Product", "", "AllProducts", &format!("F{f}")));
        for j in 0..s.per_family {
            ops.push(add("Product", "", &product(f, j), ElementType::Numeric));
            ops.push(edge("Product", "", &format!("F{f}"), &product(f, j)));
        }
    }
    ops.push(Op::CreateHierarchy { dimension: "Product".into(), name: "Brand".into() });
    ops.push(add("Product", "Brand", "AllBrands", ElementType::Consolidated));
    for b in 0..BRANDS {
        ops.push(add("Product", "Brand", &format!("B{b}"), ElementType::Consolidated));
        ops.push(edge("Product", "Brand", "AllBrands", &format!("B{b}")));
    }
    for f in 0..FAMILIES {
        for j in 0..s.per_family {
            ops.push(add("Product", "Brand", &product(f, j), ElementType::Numeric));
            ops.push(edge("Product", "Brand", &format!("B{}", (f * 7 + j) % BRANDS), &product(f, j)));
        }
    }
    flat(&mut ops, "Version", &VERSIONS.map(String::from));
    // Month: Year > Q1..Q4 > M01..M12.
    ops.push(Op::CreateDimension { name: "Month".into() });
    ops.push(add("Month", "", "Year", ElementType::Consolidated));
    for q in 0..4 {
        ops.push(add("Month", "", &format!("Q{}", q + 1), ElementType::Consolidated));
        ops.push(edge("Month", "", "Year", &format!("Q{}", q + 1)));
        for m in q * 3..q * 3 + 3 {
            ops.push(add("Month", "", &month(m), ElementType::Numeric));
            ops.push(edge("Month", "", &format!("Q{}", q + 1), &month(m)));
        }
    }
    flat(&mut ops, "Currency", &(0..CURRENCIES).map(|c| format!("C{c}")).collect::<Vec<_>>());
    flat(&mut ops, "RateM", &["Rate".to_string()]);
    flat(&mut ops, "PriceM", &["Price".to_string()]);
    flat(&mut ops, "PoolM", &["Overhead".to_string()]);
    flat(&mut ops, "AllocM", &["Share".to_string(), "Allocated".to_string()]);
    ops.push(Op::CreateDimension { name: "SalesM".into() });
    for m in ["Units", "Price", "Revenue", "RevenueUSD"] {
        ops.push(add("SalesM", "", m, ElementType::Numeric));
    }
    ops.push(add("SalesM", "", "Note", ElementType::String));
    ops.push(Op::CreateDimension { name: "SumM".into() });
    for m in ["Revenue", "Overhead", "Margin"] {
        ops.push(add("SumM", "", m, ElementType::Numeric));
    }
    ops.push(add("SumM", "", "Grade", ElementType::String));
    let cube = |name: &str, dims: &[&str]| Op::CreateCube {
        name: name.into(),
        dimensions: dims.iter().map(|d| (*d).to_string()).collect(),
    };
    ops.push(cube("Rates", &["Currency", "Month", "RateM"]));
    ops.push(cube("Prices", &["Product", "Month", "PriceM"]));
    ops.push(cube("Pool", &["Version", "Month", "PoolM"]));
    ops.push(cube("Sales", &["Region", "Product", "Version", "Month", "SalesM"]));
    ops.push(cube("Alloc", &["Region", "Version", "Month", "AllocM"]));
    ops.push(cube("Summary", &["Region", "Version", "Month", "SumM"]));
    // (Sales' shape, read by nothing: writes that leave every reader's
    // kept results as they are.)
    ops.push(cube("Scratch", &["Region", "Product", "Version", "Month", "SalesM"]));
    // Groups, users and the security cubes.
    let mut groups: Vec<String> = (0..TERRITORIES).map(|t| format!("T{t}")).collect();
    groups.extend(["Planners", "Viewers", "Full", "Partial"].map(String::from));
    for g in &groups {
        ops.push(Op::CreateGroup { name: g.clone() });
    }
    for u in users(s) {
        ops.push(Op::CreateUser {
            name: u.name.clone(),
            friendly_name: None,
            password_hash: password_hash.map(String::from),
            enabled: true,
        });
        ops.push(Op::SetUserGroups { user: u.name, groups: u.groups });
    }
    ops.push(cube("}ElementSecurity_Region", &["Region", "}Groups"]));
    ops.push(cube("}ElementSecurity_Product", &["Product", "}Groups"]));
    ops.push(cube("}CellSecurity_Sales", &["Version", "}Groups"]));
    ops.push(cube("}CellSecurity_Summary", &["Version", "}Groups"]));
    db.execute(ops).unwrap();

    let mut ops: Vec<Op> = Vec::new();
    for t in 0..TERRITORIES {
        for i in 0..s.per_territory {
            ops.push(Op::SetAttribute {
                dimension: "Region".into(),
                hierarchy: String::new(),
                element: region(t, i),
                attribute: "Currency".into(),
                value: Some(AttrValue::Text(format!("C{}", (t + i) % CURRENCIES))),
            });
        }
    }
    db.execute(ops).unwrap();

    // Data.
    let model = db.model();
    let ids = |cube: &str, at: &[&str]| -> Vec<u32> {
        let c = model.cube(cube).unwrap();
        model.resolve(c, &at.iter().map(|n| (*n).into()).collect::<Vec<_>>()).unwrap()
    };
    let n = |cube: &str, at: &[&str], v: f64| CellWrite { coords: ids(cube, at), value: CellValue::Number(v) };
    // (Rights are by element, whichever hierarchy it is in.)
    let element = |dim: &str, name: &str| -> u32 {
        let d = model.dimension(dim).unwrap();
        d.default_hierarchy()
            .and_then(|h| d.lookup_in(h, name).ok())
            .or_else(|| ["Zones", "Brand"].iter().find_map(|h| d.lookup(h, name).ok()))
            .unwrap_or_else(|| panic!("{dim} {name}"))
    };
    let grant = |cube: &'static str, at: &[&str], v: &str| {
        let dim = cube.rsplit('_').next().unwrap();
        let dim = if dim == "Region" || dim == "Product" { dim } else { "Version" };
        let coords = vec![element(dim, at[0]), element("}Groups", at[1])];
        (cube, CellWrite { coords, value: CellValue::String(v.into()) })
    };
    let mut rates = Vec::new();
    for c in 0..CURRENCIES {
        for m in 0..12 {
            rates.push(n("Rates", &[&format!("C{c}"), &month(m), "Rate"], 1.0 + c as f64 * 0.1 + m as f64 * 0.01));
        }
    }
    let mut prices = Vec::new();
    for f in 0..FAMILIES {
        for j in 0..s.per_family {
            for m in 0..12 {
                prices.push(n("Prices", &[&product(f, j), &month(m), "Price"], 1.0 + (j % 7) as f64 + m as f64 * 0.1));
            }
        }
    }
    let mut pool = Vec::new();
    for v in VERSIONS {
        for m in 0..12 {
            pool.push(n("Pool", &[v, &month(m), "Overhead"], 1000.0 + m as f64));
        }
    }
    let mut sales = Vec::new();
    for t in 0..TERRITORIES {
        for i in 0..s.per_territory {
            for f in 0..FAMILIES {
                for j in 0..s.per_family {
                    if (i + j + f) % 4 != 0 {
                        continue;
                    }
                    for v in VERSIONS {
                        for m in 0..12 {
                            let units = ((i * 7 + j * 3 + m + t) % 50 + 1) as f64;
                            sales.push(n("Sales", &[&region(t, i), &product(f, j), v, &month(m), "Units"], units));
                        }
                    }
                }
            }
        }
    }
    // Rights: each territory's groups WRITE on their own territory, READ
    // on World and the zones; Full READ on every product, Partial on all
    // but F0 and F1; Sales by version (viewers see no forecast) and
    // Summary (viewers see no budget).
    let mut rights = Vec::new();
    for t in 0..TERRITORIES {
        let g = format!("T{t}");
        rights.push(grant("}ElementSecurity_Region", &["World", &g], "READ"));
        rights.push(grant("}ElementSecurity_Region", &[&g, &g], "WRITE"));
        for i in 0..s.per_territory {
            rights.push(grant("}ElementSecurity_Region", &[&region(t, i), &g], "WRITE"));
        }
        rights.push(grant("}ElementSecurity_Region", &["AllZones", &g], "READ"));
        for z in 0..ZONES {
            rights.push(grant("}ElementSecurity_Region", &[&format!("Z{z}"), &g], "READ"));
        }
    }
    for g in ["Full", "Partial"] {
        rights.push(grant("}ElementSecurity_Product", &["AllProducts", g], "READ"));
        rights.push(grant("}ElementSecurity_Product", &["AllBrands", g], "READ"));
        for b in 0..BRANDS {
            rights.push(grant("}ElementSecurity_Product", &[&format!("B{b}"), g], "READ"));
        }
        for f in 0..FAMILIES {
            if g == "Partial" && f < 2 {
                continue;
            }
            rights.push(grant("}ElementSecurity_Product", &[&format!("F{f}"), g], "WRITE"));
            for j in 0..s.per_family {
                rights.push(grant("}ElementSecurity_Product", &[&product(f, j), g], "WRITE"));
            }
        }
    }
    for (v, planners, viewers) in
        [("Actual", "READ", "READ"), ("Budget", "WRITE", "READ"), ("Forecast", "WRITE", "NONE")]
    {
        rights.push(grant("}CellSecurity_Sales", &[v, "Planners"], planners));
        rights.push(grant("}CellSecurity_Sales", &[v, "Viewers"], viewers));
    }
    rights.push(grant("}CellSecurity_Summary", &["Budget", "Viewers"], "NONE"));
    rights.push(grant("}CellSecurity_Summary", &["Budget", "Planners"], "READ"));
    drop(model);
    let write = |cube: &str, cells: Vec<CellWrite>| {
        for chunk in cells.chunks(200_000) {
            db.execute(vec![Op::WriteCells { cube: cube.into(), cells: chunk.to_vec() }]).unwrap();
        }
    };
    write("Rates", rates);
    write("Prices", prices);
    write("Pool", pool);
    write("Sales", sales);
    let mut by_cube: std::collections::BTreeMap<&str, Vec<CellWrite>> = Default::default();
    for (cube, w) in rights {
        by_cube.entry(cube).or_default().push(w);
    }
    for (cube, cells) in by_cube {
        write(cube, cells);
    }
    let rules = |cube: &str, text: &str| {
        db.execute(vec![Op::SetRules { cube: cube.into(), rules: Some(text.into()) }]).unwrap();
    };
    rules(
        "Sales",
        "['Price'] = N: DB('Prices', !Product, !Month, 'Price');\n\
         ['Revenue'] = N: ['Units'] * ['Price'];\n\
         ['RevenueUSD'] = N: ['Revenue'] * DB('Rates', ATTRS('Region', !Region, 'Currency'), !Month, 'Rate');\n\
         ['Note'] = S: IF(['Units'] > 25, 'High', IF(['Units'] > 0, 'Low', ''));\n",
    );
    rules(
        "Alloc",
        "['Share'] = N: DB('Sales', !Region, 'AllProducts', !Version, !Month, 'RevenueUSD') \\ \
         DB('Sales', 'World', 'AllProducts', !Version, !Month, 'RevenueUSD');\n\
         ['Allocated'] = N: ['Share'] * DB('Pool', !Version, !Month, 'Overhead');\n",
    );
    rules(
        "Summary",
        "['Revenue'] = DB('Sales', !Region, 'AllProducts', !Version, !Month, 'RevenueUSD');\n\
         ['Overhead'] = DB('Alloc', !Region, !Version, !Month, 'Allocated');\n\
         ['Margin'] = ['Revenue'] - ['Overhead'];\n\
         ['Grade'] = S: IF(['Margin'] > 0, 'A', 'B');\n",
    );
}

/// The queries a user runs, in the order it runs them: its own slices and
/// the shared hot one.
pub fn query_texts(u: &User) -> Vec<(&'static str, String)> {
    let t = u.territory;
    let f = u.family;
    let v = u.version;
    let m = month(u.name.len() % 12);
    let plan = if v == "Actual" { "Actual" } else { "Forecast" };
    let q = (u.territory % 4) + 1;
    let texts = [
        (
            "grid",
            format!(
                "SELECT {{[Month].[Month].[Q1], [Month].[Month].[Q2], [Month].[Month].[Q3], [Month].[Month].[Q4], \
                 [Month].[Month].[Year]}} ON 0, {{[Region].[Region].[T{t}].Children}} ON 1 FROM [Sales] \
                 WHERE ([Product].[Product].[F{f}], [Version].[Version].[{v}], [SalesM].[SalesM].[RevenueUSD])"
            ),
        ),
        (
            "cell",
            format!(
                "SELECT {{[SumM].[SumM].[Margin]}} ON 0 FROM [Summary] WHERE ([Region].[Region].[T{t}], \
                 [Version].[Version].[{plan}], [Month].[Month].[Year])"
            ),
        ),
        (
            "non empty",
            format!(
                "SELECT NON EMPTY {{[SalesM].[SalesM].[Units], [SalesM].[SalesM].[Revenue], [SalesM].[SalesM].[Note]}} ON 0, \
                 NON EMPTY {{[Region].[Region].[T{t}].Children}} * {{[Product].[Product].[F{f}].Children}} ON 1 \
                 FROM [Sales] WHERE ([Version].[Version].[{v}], [Month].[Month].[{m}])"
            ),
        ),
        (
            "hierarchies",
            format!(
                "SELECT {{[Product].[Brand].[AllBrands].Children}} ON 0, {{[Region].[Zones].[AllZones].Children}} ON 1 \
                 FROM [Sales] WHERE ([Version].[Version].[{v}], [Month].[Month].[Q{q}], [SalesM].[SalesM].[Units])"
            ),
        ),
        (
            "allocation",
            format!(
                "SELECT {{[AllocM].[AllocM].[Share], [AllocM].[AllocM].[Allocated]}} ON 0, \
                 {{[Region].[Region].[T{t}].Children}} ON 1 FROM [Alloc] \
                 WHERE ([Version].[Version].[{v}], [Month].[Month].[Year])"
            ),
        ),
        (
            "hot",
            "SELECT {[Month].[Month].[Q1], [Month].[Month].[Q2], [Month].[Month].[Q3], [Month].[Month].[Q4], \
             [Month].[Month].[Year]} ON 0, {[Region].[Region].[World], [Region].[Region].[World].Children} ON 1 \
             FROM [Summary] WHERE ([Version].[Version].[Actual], [SumM].[SumM].[Margin])"
                .to_string(),
        ),
    ];
    texts.into_iter().collect()
}

/// Thread counts: doubling up to the machine's threads, and those.
pub fn thread_counts() -> Vec<usize> {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut counts: Vec<usize> =
        std::iter::successors(Some(1usize), |n| Some(n * 2)).take_while(|n| *n < cores).collect();
    counts.push(cores);
    counts
}

/// What the threads of a measured point did.
#[derive(Default)]
pub struct Tally {
    pub reads: u64,
    pub writes: u64,
    pub cells: u64,
    /// Readers' query times (µs), while the others ran.
    pub latencies: Vec<u32>,
}

impl Tally {
    fn add(&mut self, o: Tally) {
        self.reads += o.reads;
        self.writes += o.writes;
        self.cells += o.cells;
        self.latencies.extend(o.latencies);
    }
}

/// Runs `work` on `threads` threads until `seconds` pass, best of two
/// runs (by `score`); returns the tally and the seconds it took.
pub fn measure(
    threads: usize,
    seconds: f64,
    score: impl Fn(&Tally) -> u64,
    work: impl Fn(usize, Instant) -> Tally + Sync,
) -> (Tally, f64) {
    let mut best: Option<(Tally, f64)> = None;
    for _ in 0..2 {
        let start = Instant::now();
        let until = start + Duration::from_secs_f64(seconds);
        let mut tally = Tally::default();
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..threads)
                .map(|i| {
                    s.spawn({
                        let work = &work;
                        move || work(i, until)
                    })
                })
                .collect();
            for h in handles {
                tally.add(h.join().unwrap());
            }
        });
        let took = start.elapsed().as_secs_f64();
        if best.as_ref().is_none_or(|(b, bt)| score(&tally) as f64 / took > score(b) as f64 / bt) {
            best = Some((tally, took));
        }
    }
    best.unwrap()
}

pub fn ms(us: u32) -> String {
    format!("{:.3}ms", us as f64 / 1000.0)
}

/// p50, p99 and the slowest of the readers' query times.
pub fn percentiles(latencies: &mut [u32]) -> String {
    if latencies.is_empty() {
        return "no reads".into();
    }
    latencies.sort_unstable();
    let at = |p: f64| latencies[((latencies.len() - 1) as f64 * p).round() as usize];
    format!("p50 {}, p99 {}, max {}", ms(at(0.5)), ms(at(0.99)), ms(*latencies.last().unwrap()))
}

/// The users a thread plays: `i`, `i + threads`, ... (every user is busy
/// whatever the thread count), taking turns query by query.
pub fn played(i: usize, threads: usize, users: usize) -> Vec<usize> {
    (i..users.max(threads)).step_by(threads).map(|u| u % users).collect()
}

/// A writer's cells, by name: its own slice (leaves of its territory, its
/// family, its version: Budget for viewers), a batch over its territory,
/// a cell every writer writes (the hot slice), and the pool cell every
/// allocation reads.
pub struct Slices {
    pub own: Vec<[String; 5]>,
    pub batch: Vec<[String; 5]>,
    pub hot: [String; 5],
    pub pool: [String; 3],
}

pub fn slices(s: &Sizes, u: &User) -> Slices {
    let v = if u.version == "Actual" { "Budget" } else { u.version };
    let at = |r: String, p: String, v: &str, m: String| [r, p, v.to_string(), m, "Units".to_string()];
    let own = (0..12)
        .map(|m| at(region(u.territory, m % s.per_territory), product(u.family, m % s.per_family), v, month(m)))
        .collect();
    let batch = (0..s.per_territory)
        .flat_map(|i| (0..s.per_family.min(10)).map(move |j| (i, j)))
        .map(|(i, j)| at(region(u.territory, i), product(u.family, j), v, month((i + j) % 12)))
        .collect();
    let hot = at(region(0, 0), product(2, 0), "Budget", month(0));
    let pool = ["Forecast".to_string(), month(u.territory), "Overhead".to_string()];
    Slices { own, batch, hot, pool }
}

/// The prolog of the process a user runs: reads its territory's margin
/// (the whole chain) and a budget cell, writes two forecast cells of its
/// own slice.
pub fn process_prolog(s: &Sizes, u: &User) -> String {
    let r = region(u.territory, u.name.len() % s.per_territory);
    let p = product(u.family, 0);
    let t = u.territory;
    format!(
        "nB = CellGetN('Sales', '{r}', '{p}', 'Budget', 'M01', 'Units');\n\
         nM = CellGetN('Summary', 'T{t}', 'Budget', 'Year', 'Margin');\n\
         CellPutN(nB + 1, 'Sales', '{r}', '{p}', 'Forecast', 'M01', 'Units');\n\
         CellPutN(nB + 2, 'Sales', '{r}', '{p}', 'Forecast', 'M02', 'Units');\n\
         IF(nM = -1);\n  CellPutN(0, 'Sales', '{r}', '{p}', 'Forecast', 'M03', 'Units');\nENDIF;\n"
    )
}
