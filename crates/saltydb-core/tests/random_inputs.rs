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
        format!("WITH MEMBER [Measure].[Measure].[Value] AS [Measure].[Measure].[Units] * [Measure].[Measure].[Price], FORMAT_STRING = '#,##0.00' SELECT {{[Measure].[Measure].[Value]}} ON 0, {{TM1SUBSETALL({R})}} ON 1 FROM [Sales] WHERE ([Month].[Month].[Jan])"),
        format!("SELECT {{FILTER({{{R}.Members}}, {R}.CurrentMember.Name <> \"north\" AND [Measure].[Measure].[Units] > 1)}} ON 0 FROM [Sales]"),
        format!("SELECT {{ORDER({{DESCENDANTS({R}.[Total], 2, SELF_AND_BEFORE)}}, [Measure].[Measure].[Units], BDESC)}} ON 0, {{HEAD([Month].[Month].Members, 2)}} ON 1 FROM [Sales]"),
        format!("WITH SET [Top] AS TOPCOUNT({{{R}.Members}}, 2, [Measure].[Measure].[Units]) MEMBER {R}.[Rest] AS AGGREGATE(EXCEPT({{{R}.Members}}, [Top])) SELECT {{[Top], {R}.[Rest]}} ON 0 FROM [Sales]"),
        format!("SELECT {{GENERATE({{{R}.[Total].Children}}, {{{R}.CurrentMember, {R}.CurrentMember.Parent}})}} ON 0, {{CASE WHEN 1 > 0 THEN {{[Month].[Month].[Jan]}} ELSE {{[Month].[Month].[Feb]}} END}} ON 1 FROM [Sales]"),
        format!("SELECT {{TM1FILTERBYPATTERN({{{R}.Members}}, \"*o*\")}} ON 0, {{STRTOSET(\"{{[Month].[Month].[Jan]}}\")}} ON 1 FROM [Sales] WHERE ([Measure].[Measure].[Comment])"),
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
