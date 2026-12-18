//! Texts and files changed at random, given to what reads them: queries,
//! rules and processes to their parsers (and, where they still parse, to
//! the engine), damaged logs and checkpoints to a database that opens.
//! Whatever comes in, the answer is a result or an error, in bounded time:
//! nothing stops the program, runs without end or takes the memory.
//!
//! The changes are made from seeds (`garbled`, `garbled_text`): every run
//! gives the same inputs, and a failure names the input it failed on.
//! `SALTYDB_RANDOM_INPUTS` multiplies how many are tried (1 by default; a
//! long run finds what a short one does not).

use saltydb_core::compat::NAME_PREFIX;

use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::{garbled, garbled_text, rules, Database, DatabaseConfig, ElementSpec, ElementType, Op};
use saltydb_ti::{self as ti, Process};

/// How many inputs a test tries, of `base`.
fn tries(base: usize) -> usize {
    base * std::env::var("SALTYDB_RANDOM_INPUTS").ok().and_then(|n| n.parse().ok()).unwrap_or(1usize)
}

/// Region: Total{North, South, Other{West}}; Month: Q1{Jan, Feb};
/// Measure: Sales, Units, Price, Comment(S). `Sales` holds a few cells.
fn db(dir: &std::path::Path) -> Arc<Database> {
    let mut c = DatabaseConfig::in_dir("M", dir);
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let add = |dim: &str, name: &str, t| Op::AddElement {
        dimension: dim.into(),
        hierarchy: String::new(),
        name: name.into(),
        element_type: t,
    };
    let edge = |dim: &str, p: &str, c: &str| Op::AddEdge {
        dimension: dim.into(),
        hierarchy: String::new(),
        parent: p.into(),
        child: c.into(),
        weight: 1.0,
    };
    let mut ops = vec![
        Op::CreateDimension { name: "Region".into() },
        Op::CreateDimension { name: "Month".into() },
        Op::CreateDimension { name: "Measure".into() },
        add("Region", "Total", ElementType::Consolidated),
        add("Region", "Other", ElementType::Consolidated),
        add("Month", "Q1", ElementType::Consolidated),
    ];
    for r in ["North", "South", "West"] {
        ops.push(add("Region", r, ElementType::Numeric));
    }
    ops.extend([edge("Region", "Total", "North"), edge("Region", "Total", "South")]);
    ops.extend([edge("Region", "Other", "West"), edge("Region", "Total", "Other")]);
    for m in ["Jan", "Feb"] {
        ops.push(add("Month", m, ElementType::Numeric));
        ops.push(edge("Month", "Q1", m));
    }
    for m in ["Sales", "Units", "Price"] {
        ops.push(add("Measure", m, ElementType::Numeric));
    }
    ops.push(add("Measure", "Comment", ElementType::String));
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Region".into(), "Month".into(), "Measure".into()],
    });
    ops.push(Op::CreateCube { name: "Rates".into(), dimensions: vec!["Region".into(), "Month".into()] });
    db.execute(ops).unwrap();
    for (r, m, me, v) in [
        ("North", "Jan", "Units", 10.0),
        ("South", "Jan", "Units", 5.0),
        ("North", "Feb", "Units", 7.0),
        ("North", "Jan", "Price", 2.0),
        ("West", "Feb", "Price", 1.5),
    ] {
        db.write_cell("Sales", &[r.into(), m.into(), me.into()], v).unwrap();
    }
    db.write_cell("Sales", &["North".into(), "Jan".into(), "Comment".into()], "hi").unwrap();
    db.write_cell("Rates", &["North".into(), "Jan".into()], 1.25).unwrap();
    db
}

/// Said past what the test harness keeps to itself: a test that ends the
/// program, or is ended with it, still says why.
fn say(text: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{text}");
}

/// Runs `each` for `count` inputs on a thread of its own; fails, naming the
/// input, where one stops the thread or takes longer than `most` (far
/// longer than any takes on a slow machine in a build without
/// optimization: what it finds is an input that is never answered). Says
/// which input took longest.
fn every(what: &str, count: usize, most: std::time::Duration, mut each: impl FnMut(usize, &dyn Fn(&str)) + Send) {
    let start = std::time::Instant::now();
    let now: parking_lot::Mutex<(String, std::time::Instant)> = parking_lot::Mutex::new((String::new(), start));
    let longest: parking_lot::Mutex<(std::time::Duration, String)> = Default::default();
    let done = std::sync::atomic::AtomicBool::new(false);
    let (now, longest, done) = (&now, &longest, &done);
    // (The input before is answered when the next is noted.)
    let answered = move |next: &str| {
        let mut now = now.lock();
        let took = now.1.elapsed();
        let mut longest = longest.lock();
        if took > longest.0 {
            *longest = (took, std::mem::take(&mut now.0));
        }
        *now = (next.to_string(), std::time::Instant::now());
    };
    std::thread::scope(|s| {
        let work = std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn_scoped(s, move || {
                for n in 0..count {
                    each(n, &answered);
                }
                answered("");
                done.store(true, std::sync::atomic::Ordering::SeqCst);
            })
            .unwrap();
        while !work.is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let (input, since) = now.lock().clone();
            if since.elapsed() > most {
                // (The thread is left to run: the test ends the program.)
                say(&format!(
                    "{what}: no answer after {most:?} to:
{input}"
                ));
                std::process::exit(101);
            }
        }
        if work.join().is_err() || !done.load(std::sync::atomic::Ordering::SeqCst) {
            say(&format!(
                "{what}: stopped on:
{}",
                now.lock().0
            ));
            panic!(
                "stopped on:
{}",
                now.lock().0
            );
        }
    });
    let longest = longest.lock();
    let shown: String = longest.1.chars().take(300).collect();
    say(&format!("{what}: {count} inputs in {:.1?}, the longest {:.2?}: {shown}", start.elapsed(), longest.0));
}

/// The longest an input may take.
const LONGEST: std::time::Duration = std::time::Duration::from_secs(120);

fn short(text: &str) -> String {
    text.chars().take(4000).collect()
}

/// Queries changed at random are parsed or refused, and those that parse
/// are answered or refused.
#[test]
fn queries_changed_at_random() {
    const R: &str = "[Region].[Region]";
    let corpus = [
        format!("SELECT {{{R}.Members}} ON 0, {{[Month].[Month].[Q1].Children}} ON 1 FROM [Sales] WHERE ([Measure].[Measure].[Units])"),
        format!("SELECT NON EMPTY {{{R}.[Total].Children}} * {{[Month].[Month].Members}} ON ROWS, {{[Measure].[Measure].[Units], [Measure].[Measure].[Price]}} ON COLUMNS FROM [Sales]"),
        format!("WITH MEMBER [Measure].[Measure].[Value] AS [Measure].[Measure].[Units] * [Measure].[Measure].[Price], FORMAT_STRING = '#,##0.00' SELECT {{[Measure].[Measure].[Value]}} ON 0, {{{NAME_PREFIX}SUBSETALL({R})}} ON 1 FROM [Sales] WHERE ([Month].[Month].[Jan])"),
        format!("SELECT {{FILTER({{{R}.Members}}, {R}.CurrentMember.Name <> \"north\" AND [Measure].[Measure].[Units] > 1)}} ON 0 FROM [Sales]"),
        format!("SELECT {{ORDER({{DESCENDANTS({R}.[Total], 2, SELF_AND_BEFORE)}}, [Measure].[Measure].[Units], BDESC)}} ON 0, {{HEAD([Month].[Month].Members, 2)}} ON 1 FROM [Sales]"),
        format!("WITH SET [Top] AS TOPCOUNT({{{R}.Members}}, 2, [Measure].[Measure].[Units]) MEMBER {R}.[Rest] AS AGGREGATE(EXCEPT({{{R}.Members}}, [Top])) SELECT {{[Top], {R}.[Rest]}} ON 0 FROM [Sales]"),
        format!("SELECT {{GENERATE({{{R}.[Total].Children}}, {{{R}.CurrentMember, {R}.CurrentMember.Parent}})}} ON 0, {{CASE WHEN 1 > 0 THEN {{[Month].[Month].[Jan]}} ELSE {{[Month].[Month].[Feb]}} END}} ON 1 FROM [Sales]"),
        format!("SELECT {{{NAME_PREFIX}FILTERBYPATTERN({{{R}.Members}}, \"*o*\")}} ON 0, {{STRTOSET(\"{{[Month].[Month].[Jan]}}\")}} ON 1 FROM [Sales] WHERE ([Measure].[Measure].[Comment])"),
        format!("SELECT {{IIF(COUNT({{{R}.Members}}) > 3, {R}.[Total], {R}.[North]).Children}} ON 0 FROM [Sales] WHERE (LOOKUPCUBE(\"Rates\", \"([Region].[Region].[North], [Month].[Month].[Jan])\") > 1)"),
    ];
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let model = db.model();
    for q in &corpus {
        let parsed = mdx::parse_query(q).unwrap_or_else(|e| panic!("{q}: {e}"));
        let _ = mdx::execute(&model, &parsed, MdxOptions::default(), &AllowAll);
    }
    let opts = MdxOptions { max_cells: 20_000, ..MdxOptions::default() };
    let mut seed = 0x51A7_5EED_0000_0001u64;
    every("queries", tries(12_000), LONGEST, |n, note| {
        let mut text = garbled_text(&mut seed, &corpus[n % corpus.len()]);
        if n % 5 == 0 {
            text = garbled_text(&mut seed, &text);
        }
        note(&short(&text));
        let _ = mdx::parse_expression(&text);
        if let Ok(q) = mdx::parse_query(&text) {
            let _ = mdx::execute(&model, &q, opts, &AllowAll);
        }
    });
}

/// Rule texts changed at random are compiled or refused, and those that
/// compile give the cube's cells or errors of theirs.
#[test]
fn rules_changed_at_random() {
    let corpus = [
        "SKIPCHECK;\n['Sales'] = N: ['Units'] * ['Price'];\nFEEDERS;\n['Units'] => ['Sales'];",
        "['Sales'] = N: IF(['Units'] > 5, ['Units'] * DB('Rates', !Region, !Month), 0); C: ConsolidateChildren('Region');",
        "['Price'] = N: IF(!Month @= 'Feb', DB('Sales', !Region, 'Jan', 'Price') * 1.1, STET);\n['Comment'] = S: IF(['Units'] > 0, 'sold ' | STR(['Units'], 6, 0), '');",
        "[{'North', 'South'}, 'Sales'] = N: ['Units'] \\ ['Price'] + ELLEV('Region', !Region) - IF(DNEXT('Month', !Month) @= 'Feb', 1, 0);\n['Sales'] = C: ['Sales', 'Total'] / 2;",
        "#Region\n['Total', 'Sales'] = ['North', 'Sales'] + ['South', 'Sales'];\n['Sales'] = N: ATTRN('Region', !Region, 'Weight') * ['Units'] + ROUNDP(['Price'], 2) + MAX(1, MIN(2, ABS(-3)));",
        "['Sales'] = N: ['Units'] * (['Price'] + DB('Sales', ELPAR('Region', !Region, 1), !Month, 'Price'));\n['Units', 'Q1'] = C: ['Units', 'Jan'] * 2;",
    ];
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    for text in corpus {
        let model = db.model();
        let errors = rules::check(text, &model, model.cube("Sales").unwrap());
        assert!(errors.is_empty(), "{text}: {errors:?}");
    }
    let cells: Vec<Vec<ElementSpec>> =
        [("Total", "Q1", "Sales"), ("North", "Feb", "Price"), ("North", "Jan", "Comment")]
            .iter()
            .map(|(r, m, me)| vec![ElementSpec::new(*r), ElementSpec::new(*m), ElementSpec::new(*me)])
            .collect();
    let mut seed = 0x51A7_5EED_0000_0002u64;
    every("rules", tries(6_000), LONGEST, |n, note| {
        let mut text = garbled_text(&mut seed, corpus[n % corpus.len()]);
        if n % 5 == 0 {
            text = garbled_text(&mut seed, &text);
        }
        note(&short(&text));
        let _ = rules::parser::parse(&text);
        let compiles = {
            let model = db.model();
            rules::check(&text, &model, model.cube("Sales").unwrap()).is_empty()
        };
        // (Every eighth that compiles is set and read: as slow as a write.)
        if compiles && n % 8 == 0 && db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: Some(text) }]).is_ok()
        {
            for cell in &cells {
                let _ = db.read_cell("Sales", cell);
            }
        }
    });
}

/// Process code changed at random is compiled or refused.
#[test]
fn processes_changed_at_random() {
    let corpus = [
        "n = 0;\nWHILE(n < 10);\n  n = n + 1;\n  IF(MOD(n, 2) = 0 & n <> 4);\n    CellPutN(n, 'Sales', 'North', 'Jan', 'Units');\n  ELSEIF(n > 8 % n < 2);\n    ItemSkip;\n  ELSE;\n    s = 'x' | NumberToString(n);\n  ENDIF;\nEND;",
        "pRegion = 'North ';
sName = SUBST(TRIM(pRegion), 1, LONG(pRegion) - 1);\nIF(DIMIX('Region', sName) = 0);\n  DimensionElementInsert('Region', '', sName, 'N');\nENDIF;\nvValue = CellGetN('Sales', sName, 'Jan', 'Units') \\ 3;\nASCIIOutput('out.txt', sName, NumberToStringEx(vValue, '#,##0.00', '.', ','));",
        "#****Begin: Generated Statements***\n#****End: Generated Statements****\nnRet = ExecuteProcess('Other', 'pA', 1, 'pB', 'two');\nIF(nRet <> ProcessExitNormal());\n  ProcessError;\nENDIF;\nViewZeroOut('Sales', 'v');",
        "i = 1;\nnT = 0;\nWHILE(i <= DIMSIZ('Month'));\n  sM = DIMNM('Month', i);\n  nT = nT + ATTRN('Month', sM, 'Days') * 24;\n  i = i + 1;\nEND;\nsT = Expand('%sM% has %nT%');\nLogOutput('INFO', sT);",
    ];
    for code in corpus {
        let mut p = Process::new("p");
        p.prolog = code.into();
        assert!(ti::check(&p).is_none(), "{code}: {:?}", ti::check(&p));
    }
    let mut seed = 0x51A7_5EED_0000_0003u64;
    every("processes", tries(12_000), LONGEST, |n, note| {
        let mut text = garbled_text(&mut seed, corpus[n % corpus.len()]);
        if n % 5 == 0 {
            text = garbled_text(&mut seed, &text);
        }
        note(&short(&text));
        let mut p = Process::new("p");
        // (In each of the procedures in turn.)
        match n % 4 {
            0 => p.prolog = text,
            1 => p.metadata = text,
            2 => p.data = text,
            _ => p.epilog = text,
        }
        let _ = ti::check(&p);
    });
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_dir(&e.path(), &target);
        } else {
            let _ = std::fs::copy(e.path(), target);
        }
    }
}

fn files_under(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        match e.file_type().unwrap().is_dir() {
            true => files_under(&e.path(), out),
            false => out.push(e.path()),
        }
    }
}

/// A database whose files were changed at random (a log, a checkpoint, the
/// catalog: any one file of the folder, or two) opens or says why not;
/// one that opens answers reads and takes a write.
#[test]
fn a_database_of_damaged_files_opens_or_is_refused() {
    // Two folders to damage copies of: a log alone, and a checkpoint with
    // log behind it.
    let build = |checkpointed: bool| {
        let dir = tempfile::tempdir().unwrap();
        let db = db(dir.path());
        if checkpointed {
            db.checkpoint().unwrap();
        }
        db.execute(vec![Op::SetRules {
            cube: "Sales".into(),
            rules: Some("['Sales'] = N: ['Units'] * ['Price'];".into()),
        }])
        .unwrap();
        for n in 0..40 {
            db.write_cell("Sales", &["South".into(), "Feb".into(), "Units".into()], f64::from(n)).unwrap();
        }
        db.shutdown().unwrap();
        drop(db);
        dir
    };
    let sources = [build(false), build(true)];
    let mut seed = 0x51A7_5EED_0000_0004u64;
    let opened = std::sync::atomic::AtomicUsize::new(0);
    let count = tries(400);
    every("damaged files", count, LONGEST, |n, note| {
        let copy = tempfile::tempdir().unwrap();
        copy_dir(sources[n % 2].path(), copy.path());
        let mut files = Vec::new();
        files_under(copy.path(), &mut files);
        files.sort();
        let from = seed;
        let mut damaged = Vec::new();
        for _ in 0..1 + n % 7 / 6 {
            seed = saltydb_core::xorshift(seed);
            let file = &files[(seed % files.len() as u64) as usize];
            let bytes = std::fs::read(file).unwrap();
            std::fs::write(file, garbled(&mut seed, &bytes)).unwrap();
            damaged.push(file.strip_prefix(copy.path()).unwrap().display().to_string());
        }
        note(&format!("input {n} (seed {from:#x}): {}", damaged.join(", ")));
        let mut c = DatabaseConfig::in_dir("M", copy.path());
        c.storage.sync_mode = SyncMode::Never;
        if let Ok(db) = Database::open(c) {
            opened.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _ =
                db.read_cell("Sales", &[ElementSpec::new("Total"), ElementSpec::new("Q1"), ElementSpec::new("Sales")]);
            let _ = db.write_cell("Sales", &["North".into(), "Jan".into(), "Units".into()], 3.0);
            let _ = db.shutdown();
        }
    });
    // (Both happen: damage that is found, and damage that changes nothing
    // a database is opened by.)
    let opened = opened.load(std::sync::atomic::Ordering::Relaxed);
    assert!(opened > 0 && opened < count, "{opened} of {count} opened");
}

/// Edge values an argument is given, by kind: numbers past what an index or
/// a count holds, negative and fractional ones, an infinity (`1/0` reads as
/// zero in rules); texts empty, of characters wider than a byte, long, and
/// of names and syntax the functions look things up by.
const EDGE_NUMBERS: &[&str] = &[
    "0",
    "-1",
    "1",
    "2",
    "0.5",
    "-0.5",
    "4294967296",
    "9223372036854775807",
    "-9223372036854775808",
    "1e300",
    "-1e300",
    "1e308 * 10",
];

fn edge_texts(quote: char) -> Vec<String> {
    let long = "x".repeat(3000);
    ["", "é漢字\u{1F600}", long.as_str(), "North", "Total", "Region", "Sales", "Jan", "*", "%", "{", "[", "'", "\\"]
        .iter()
        .map(|t| {
            let doubled: String = t.chars().flat_map(|c| if c == quote { vec![c, c] } else { vec![c] }).collect();
            format!("{quote}{doubled}{quote}")
        })
        .collect()
}

/// Picks one of `pool` from the seed.
fn pick<'a>(seed: &mut u64, pool: &'a [String]) -> &'a str {
    *seed = saltydb_core::xorshift(*seed);
    &pool[(*seed % pool.len() as u64) as usize]
}

/// Runs `f`, giving what it panicked with (the panic itself is printed by
/// the hook, with where it happened).
fn panicked(f: impl FnOnce()) -> Option<String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).err().map(|e| {
        e.downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default()
    })
}

/// Every MDX function, given from none to four arguments of every kind at
/// their edges (sets empty and not, members, levels, numbers, texts,
/// flags), as a set on an axis and as the value of a calculated member:
/// each query is answered or refused, none panics.
#[test]
fn mdx_functions_given_arguments_at_their_edges() {
    const R: &str = "[Region].[Region]";
    let mut pool: Vec<String> = [
        "{}".to_string(),
        format!("{{{R}.Members}}"),
        format!("{{{R}.[North]}}"),
        format!("{R}.[Total].Children"),
        format!("{{({R}.[North], [Month].[Month].[Jan])}}"),
        format!("{{{R}.[West]}} * {{[Month].[Month].Members}}"),
        format!("{R}.[North]"),
        format!("{R}.[Total]"),
        format!("{R}.CurrentMember"),
        format!("{R}.[Total].FirstChild.PrevMember"),
        "[Month].[Month].[Q1]".into(),
        "[Measure].[Measure].[Comment]".into(),
        format!("{R}.Levels(0)"),
        format!("{R}.Levels(5)"),
        R.into(),
        "[Region]".into(),
        "NULL".into(),
        "1/0".into(),
        "BDESC".into(),
        "SELF_AND_AFTER".into(),
        "LEAVES".into(),
        "RECURSIVE".into(),
        "EXCLUDEEMPTY".into(),
    ]
    .into();
    pool.extend(EDGE_NUMBERS.iter().map(|s| s.to_string()));
    pool.extend(edge_texts('"'));
    let shapes: Vec<String> = [
        "{x}.Item(n)",
        "{x}.Item(n).Item(n)",
        "{x}.Lag(n)",
        "{x}.Lead(n)",
        "{x}.Properties(n)",
        "{x}.Siblings",
        "{x}.Children",
        "{x}.FirstChild",
        "{x}.LastSibling",
        "{x}.Level.Members",
        "{x}.Parent",
        "{x}.Count",
        "{x}.Name",
        "{x}.Ordinal",
        "{x}.Value",
        "{x}.Dimension",
        "{x}.Hierarchy.Levels(n)",
        "{x}.Ancestors",
        "{x}.CurrentMember",
        "{x}.AllMembers",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let model = db.model();
    let opts = MdxOptions { max_cells: 20_000, ..MdxOptions::default() };
    let mut seed = 0x51A7_5EED_0000_0005u64;
    let mut calls: Vec<String> = Vec::new();
    for f in saltydb_core::mdx::func::Func::all() {
        for arity in 0..=4usize {
            for _ in 0..tries(20) {
                let args: Vec<&str> = (0..arity).map(|_| pick(&mut seed, &pool)).collect();
                calls.push(format!("{}({})", f.name(), args.join(", ")));
            }
        }
    }
    for shape in &shapes {
        for _ in 0..tries(24) {
            let x = pick(&mut seed, &pool).to_string();
            let n = pick(&mut seed, &pool).to_string();
            calls.push(shape.replace("{x}", &x).replace("(n)", &format!("({n})")));
        }
    }
    // (A calculated member that reads itself, directly and through a text.)
    calls.extend(
        [
            "[Measure].[Measure].[X] + 1",
            "StrToValue(\"[Measure].[Measure].[X]\")",
            "Aggregate({[Measure].[Measure].[X]})",
            "Sum(Generate({[Measure].[Measure].[X]}, {[Measure].[Measure].CurrentMember}))",
            "StrToMember(\"[Measure].[Measure].[X]\").Value",
            // (Counts and places past what an integer holds: each once
            // overflowed.)
            "[Region].[Region].[North].Lag(-9223372036854775808)",
            "[Region].[Region].[South].Lead(1e300)",
            "Descendants([Region].[Region].[North], 4294967296)",
            "LastPeriods(-9223372036854775808, [Month].[Month].[Jan])",
            "ParallelPeriod([Month].[Month].[Q1].Level, -9223372036854775808, [Month].[Month].[Jan])",
        ]
        .map(String::from),
    );
    let mut panics = Vec::new();
    let mut answered = 0usize;
    every("MDX functions", calls.len() * 2, LONGEST, |n, note| {
        let call = &calls[n / 2];
        let text = if n % 2 == 0 {
            format!("SELECT {{{call}}} ON 0 FROM [Sales]")
        } else {
            format!(
                "WITH MEMBER [Measure].[Measure].[X] AS {call} SELECT {{[Measure].[Measure].[X]}} ON 0, \
                 {{{R}.Members}} ON 1 FROM [Sales]"
            )
        };
        note(&text);
        if let Some(why) = panicked(|| {
            if let Ok(q) = mdx::parse_query(&text) {
                answered += usize::from(mdx::execute(&model, &q, opts, &AllowAll).is_ok());
            }
        }) {
            panics.push(format!("{}: {why}", text.chars().take(240).collect::<String>()));
        }
    });
    say(&format!("MDX functions: {answered} of {} answered", calls.len() * 2));
    assert!(panics.is_empty(), "{} panicked:\n{}", panics.len(), panics.join("\n"));
}

/// The rule functions (as `rules::check` takes them), given from none to
/// four arguments at their edges: those that compile are set and read, and
/// give values or errors, none a panic.
#[test]
fn rule_functions_given_arguments_at_their_edges() {
    const FUNCTIONS: &[&str] = &[
        "IF",
        "ABS",
        "ROUND",
        "ROUNDP",
        "INT",
        "MOD",
        "SQRT",
        "LN",
        "EXP",
        "LOG",
        "MIN",
        "MAX",
        "SIGN",
        "STR",
        "NUMBR",
        "SUBST",
        "SCAN",
        "LONG",
        "TRIM",
        "UPPER",
        "LOWER",
        "CAPIT",
        "CHAR",
        "CODE",
        "FILL",
        "DELET",
        "INSRT",
        "ATTRS",
        "ATTRN",
        "ELLEV",
        "ELPAR",
        "ELPARN",
        "ELCOMP",
        "ELCOMPN",
        "ELISANC",
        "ELISPAR",
        "ELISCOMP",
        "ELWEIGHT",
        "DIMIX",
        "DIMNM",
        "DIMSIZ",
        "DTYPE",
        "ISLEAF",
        "DB",
        "ISUND",
        "UNDEF",
        "CONSOLIDATECHILDREN",
        "CONSOLIDATEDAVG",
        "CONSOLIDATEDCOUNT",
        "CONSOLIDATEDMIN",
        "CONSOLIDATEDMAX",
        "CONSOLIDATEDCOUNTUNIQUE",
        "DAYNO",
        "DATE",
        "DATES",
        "DAY",
        "MONTH",
        "YEAR",
        "TIMST",
        "SIN",
        "COS",
        "TAN",
        "ASIN",
        "ACOS",
        "ATAN",
        "FV",
        "PV",
        "PAYMT",
        "CODEW",
        "CHARW",
        "TIMVL",
        "NOW",
        "TODAY",
        "TIME",
        "TABDIM",
        "DNEXT",
        "DNLEV",
    ];
    let mut pool: Vec<String> = EDGE_NUMBERS.iter().map(|s| s.to_string()).collect();
    pool.extend(edge_texts('\''));
    pool.extend(
        ["!Region", "!Month", "['Units']", "['Comment']", "DB('Sales', !Region, !Month, 'Units')", "1 \\ 0"]
            .map(String::from),
    );
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let cells: Vec<Vec<ElementSpec>> = [
        ("Total", "Q1", "Sales"),
        ("North", "Feb", "Sales"),
        ("West", "Jan", "Sales"),
        ("North", "Jan", "Comment"),
        ("Total", "Jan", "Comment"),
    ]
    .iter()
    .map(|(r, m, me)| vec![ElementSpec::new(*r), ElementSpec::new(*m), ElementSpec::new(*me)])
    .collect();
    let mut seed = 0x51A7_5EED_0000_0006u64;
    let mut texts = Vec::new();
    for f in FUNCTIONS {
        for arity in 0..=4usize {
            for _ in 0..tries(40) {
                let args: Vec<&str> = (0..arity).map(|_| pick(&mut seed, &pool)).collect();
                let call = format!("{f}({})", args.join(", "));
                let model = db.model();
                let cube = model.cube("Sales").unwrap();
                for text in [format!("['Sales'] = {call};"), format!("['Comment'] = S: {call};")] {
                    let _ = rules::parser::parse(&text);
                    if rules::check(&text, &model, cube).is_empty() {
                        texts.push(text);
                    }
                }
            }
        }
    }
    texts.sort();
    texts.dedup();
    let mut panics = Vec::new();
    let mut set = 0usize;
    every("rule functions", texts.len(), LONGEST, |n, note| {
        let text = &texts[n];
        note(text);
        if let Some(why) = panicked(|| {
            if db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: Some(text.clone()) }]).is_ok() {
                set += 1;
                for cell in &cells {
                    let _ = db.read_cell("Sales", cell);
                }
                let model = db.model();
                let q = mdx::parse_query(
                    "SELECT {[Measure].[Measure].Members} ON 0, {[Region].[Region].Members} * \
                     {[Month].[Month].Members} ON 1 FROM [Sales]",
                )
                .unwrap();
                let _ = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll);
            }
        }) {
            panics.push(format!("{}: {why}", text.chars().take(240).collect::<String>()));
        }
    });
    say(&format!("rule functions: {} texts compiled, {set} set", texts.len()));
    assert!(panics.is_empty(), "{} panicked:\n{}", panics.len(), panics.join("\n"));
}

/// Every process function (but those that run programs, sleep, stop the
/// server or reach data sources), given arguments of its kinds at their
/// edges, run in a prolog: each ends or fails, none panics.
#[test]
fn process_functions_given_arguments_at_their_edges() {
    use ti::functions::ArgSpec;
    use ti::parse::Ty;
    let numbers: Vec<String> = EDGE_NUMBERS.iter().map(|s| s.to_string()).chain(["1/0".into()]).collect();
    let mut texts = edge_texts('\'');
    texts.extend(
        ["'Sales'", "'Measure'", "'Units'", "'Region:North'", "'{[Region].[Region].Members}'"].map(String::from),
    );
    let skip = |name: &str| {
        let n = name.to_ascii_lowercase();
        n.starts_with("odbc")
            || n.contains("odbc")
            || ["executecommand", "sleep", "servershutdown", "asyncexecuteprocess", "joinasyncexecuteprocess"]
                .contains(&n.as_str())
    };
    let mut seed = 0x51A7_5EED_0000_0007u64;
    let mut codes: Vec<String> = Vec::new();
    for spec in ti::functions::specs().iter().filter(|s| !skip(s.name)) {
        let arg = |t: Option<Ty>, seed: &mut u64| match t {
            Some(Ty::Num) => pick(seed, &numbers).to_string(),
            Some(Ty::Str) => pick(seed, &texts).to_string(),
            None => {
                *seed = saltydb_core::xorshift(*seed);
                if (*seed).is_multiple_of(2) { pick(seed, &numbers) } else { pick(seed, &texts) }.to_string()
            }
        };
        for _ in 0..tries(30) {
            let mut args: Vec<String> = Vec::new();
            seed = saltydb_core::xorshift(seed);
            let extra = (seed % 4) as usize;
            match spec.args {
                ArgSpec::Fixed(tys) => args.extend(tys.iter().map(|t| arg(Some(*t), &mut seed))),
                ArgSpec::Optional(tys, min) => {
                    let n = (min + extra).min(tys.len());
                    args.extend(tys[..n].iter().map(|t| arg(Some(*t), &mut seed)));
                }
                ArgSpec::Variadic(tys, rest) => {
                    args.extend(tys.iter().map(|t| arg(Some(*t), &mut seed)));
                    args.extend((0..extra).map(|_| arg(rest, &mut seed)));
                }
                ArgSpec::Pairs(tys) => {
                    args.extend(tys.iter().map(|t| arg(Some(*t), &mut seed)));
                    for _ in 0..extra {
                        args.push(arg(Some(Ty::Str), &mut seed));
                        args.push(arg(None, &mut seed));
                    }
                }
            }
            let call = format!("{}({})", spec.name, args.join(", "));
            codes.push(match spec.ret {
                Some(Ty::Num) => format!("nX = {call};"),
                Some(Ty::Str) => format!("sX = {call};"),
                None => format!("{call};"),
            });
        }
    }
    // (A date past every year: once overflowed.)
    codes.extend(["sX = FormatDate(1e300, 'yyyy-MM-dd E D w');", "sX = FormatDate(-1e300, 'yyyy');"].map(String::from));
    let dir = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let env = &mut ti::Env::new(files.path().to_path_buf(), "Admin");
    env.allow_commands = false;
    env.files_anywhere = false;
    let mut db = self::db(&dir.path().join("0"));
    let mut panics = Vec::new();
    let mut compiled = 0usize;
    let mut ran = 0usize;
    every("process functions", codes.len(), LONGEST, |n, note| {
        // (A fresh database every so often: the functions delete what the
        // others are given.)
        if n % 150 == 149 {
            db = self::db(&dir.path().join(n.to_string()));
        }
        let code = &codes[n];
        note(code);
        let mut p = Process::new("p");
        p.prolog = code.clone();
        if ti::check(&p).is_some() {
            return;
        }
        compiled += 1;
        if let Some(why) = panicked(|| {
            ran += usize::from(ti::execute_definition(&db, &p, &[], env).is_ok());
        }) {
            panics.push(format!("{}: {why}", code.chars().take(240).collect::<String>()));
        }
    });
    say(&format!("process functions: {compiled} of {} compiled, {ran} ended", codes.len()));
    assert!(panics.is_empty(), "{} panicked:\n{}", panics.len(), panics.join("\n"));
}

/// A chain of rule cells, each reading the one before, longer than rules
/// may recurse; and a process that runs itself: read and run on a thread of
/// a small stack, each gives a value or an error, and the stack holds.
#[test]
fn chains_past_the_depth_limits_on_a_small_stack() {
    const STEPS: usize = 7_000;
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("M", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "Step".into() }];
    ops.extend((0..STEPS).map(|i| Op::AddElement {
        dimension: "Step".into(),
        hierarchy: String::new(),
        name: format!("s{i}"),
        element_type: ElementType::Numeric,
    }));
    ops.push(Op::CreateDimension { name: "Value".into() });
    ops.push(Op::AddElement {
        dimension: "Value".into(),
        hierarchy: String::new(),
        name: "v".into(),
        element_type: ElementType::Numeric,
    });
    ops.push(Op::CreateCube { name: "Chain".into(), dimensions: vec!["Step".into(), "Value".into()] });
    ops.push(Op::SetRules {
        cube: "Chain".into(),
        rules: Some(
            "[] = N: IF(DIMIX('Step', !Step) = 1, 1, DB('Chain', DIMNM('Step', DIMIX('Step', !Step) - 1), 'v') + 1);"
                .into(),
        ),
    });
    db.execute(ops).unwrap();
    let mut p = Process::new("Again");
    p.prolog = "nRet = ExecuteProcess('Again');".into();
    db.execute(vec![Op::SetProcess { process: p.clone() }]).unwrap();
    let files = tempfile::tempdir().unwrap();
    let env = ti::Env::new(files.path().to_path_buf(), "Admin");
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let last = db.read_cell("Chain", &[ElementSpec::new(format!("s{}", STEPS - 1)), ElementSpec::new("v")]);
            assert!(last.is_err(), "{last:?}");
            let ran = ti::execute_definition(&db, &p, &[], &env);
            assert!(ran.is_ok_and(|o| o.status != ti::Status::CompletedSuccessfully));
            let q = mdx::parse_query(&format!(
                "SELECT {{[Step].[Step].[s{}]}} ON 0 FROM [Chain] WHERE ([Value].[Value].[v])",
                STEPS - 1
            ))
            .unwrap();
            let r = mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll);
            assert!(r.is_err());
        })
        .unwrap()
        .join()
        .unwrap();
}
