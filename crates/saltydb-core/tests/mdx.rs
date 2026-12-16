use saltydb_core::compat::NAME_PREFIX;
use saltydb_core::name_prefix;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions, MemberFilter};
use saltydb_core::{CellValue, Database, DatabaseConfig, ElementId, ElementType, Op};

fn add(dim: &str, name: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: dim.into(), hierarchy: String::new(), name: name.into(), element_type: t }
}

fn edge(dim: &str, p: &str, c: &str, w: f64) -> Op {
    Op::AddEdge { dimension: dim.into(), hierarchy: String::new(), parent: p.into(), child: c.into(), weight: w }
}

/// Region: Total{North, South, Other{West}}; Month: Q1{Jan, Feb};
/// Measure: Sales, Units, Comment(S).
fn db() -> (tempfile::TempDir, Arc<Database>) {
    db_comparing(true)
}

/// The same, with `Engine.MdxCaseSensitive` as given.
fn db_comparing(case_sensitive: bool) -> (tempfile::TempDir, Arc<Database>) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("M", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    c.engine.mdx_case_sensitive = case_sensitive;
    let db = Database::open(c).unwrap();
    let mut ops = vec![
        Op::CreateDimension { name: "Region".into() },
        Op::CreateDimension { name: "Month".into() },
        Op::CreateDimension { name: "Measure".into() },
        add("Region", "Total", ElementType::Consolidated),
        add("Region", "North", ElementType::Numeric),
        add("Region", "South", ElementType::Numeric),
        add("Region", "Other", ElementType::Consolidated),
        add("Region", "West", ElementType::Numeric),
        edge("Region", "Total", "North", 1.0),
        edge("Region", "Total", "South", 1.0),
        edge("Region", "Other", "West", 1.0),
        edge("Region", "Total", "Other", 1.0),
        add("Month", "Q1", ElementType::Consolidated),
        add("Month", "Jan", ElementType::Numeric),
        add("Month", "Feb", ElementType::Numeric),
        edge("Month", "Q1", "Jan", 1.0),
        edge("Month", "Q1", "Feb", 1.0),
        add("Measure", "Sales", ElementType::Numeric),
        add("Measure", "Units", ElementType::Numeric),
        add("Measure", "Comment", ElementType::String),
    ];
    ops.push(Op::CreateCube {
        name: "Sales".into(),
        dimensions: vec!["Region".into(), "Month".into(), "Measure".into()],
    });
    db.execute(ops).unwrap();
    for (r, m, me, v) in [
        ("North", "Jan", "Sales", 10.0),
        ("South", "Jan", "Sales", 5.0),
        ("North", "Feb", "Sales", 7.0),
        ("North", "Jan", "Units", 2.0),
        ("West", "Feb", "Sales", 1.0),
    ] {
        db.write_cell("Sales", &[r.into(), m.into(), me.into()], v).unwrap();
    }
    db.write_cell("Sales", &["North".into(), "Jan".into(), "Comment".into()], "hi").unwrap();
    (dir, db)
}

fn run(db: &Database, q: &str) -> mdx::CellsetResult {
    let model = db.model();
    let query = mdx::parse_query(q).unwrap();
    mdx::execute(&model, &query, MdxOptions::default(), &AllowAll).unwrap()
}

fn values(r: &mdx::CellsetResult) -> Vec<String> {
    r.cells
        .iter()
        .map(|c| match &c.value {
            _ if c.is_null => "null".to_string(),
            CellValue::Number(n) => format!("{n}"),
            CellValue::String(s) => format!("'{s}'"),
        })
        .collect()
}

fn names(r: &mdx::CellsetResult, axis: usize) -> Vec<String> {
    r.axes[axis].tuples.iter().map(|t| t.iter().map(|m| m.name.to_string()).collect::<Vec<_>>().join("|")).collect()
}

/// Texts compared in a query are told apart by case, and are not with
/// `Engine.MdxCaseSensitive` off (the reference server's way): `=`, `<>`,
/// the operators of order, and the `WHEN`s of a `CASE` with an operand, of
/// names and of string cells, through the interpreter and where a
/// calculated member is worked out over cells read in blocks. A sort is
/// without regard to case either way, and so is the finding of names.
#[test]
fn texts_are_compared_by_case_unless_the_setting_is_off() {
    let set = "{[Region].[Region].[north], [Region].[Region].[SOUTH], [Region].[Region].[West]}";
    let name = "[Region].[Region].CurrentMember.Name";
    let filter = |cond: &str| format!("SELECT FILTER({set}, {cond}) ON 0 FROM [Sales]");
    // (Query, what it gives told apart by case, what without.)
    let sets: [(String, &[&str], &[&str]); 7] = [
        (filter(&format!("{name} = \"north\"")), &[], &["North"]),
        (filter(&format!("{name} = \"North\"")), &["North"], &["North"]),
        (filter(&format!("{name} <> \"NORTH\"")), &["North", "South", "West"], &["South", "West"]),
        // ("a" is after "S" and "W" by case, before them without.)
        (filter(&format!("\"a\" < {name}")), &[], &["North", "South", "West"]),
        (filter(&format!("{name} >= \"south\"")), &[], &["South", "West"]),
        (
            filter(&format!("CASE {name} WHEN \"WEST\" THEN 1 WHEN \"South\" THEN 1 ELSE 0 END = 1")),
            &["South"],
            &["South", "West"],
        ),
        // A sort: "apple" before "NORTH" and "WEST" whatever the setting.
        (
            format!("SELECT ORDER({set}, IIF({name} = \"South\", \"apple\", UCASE({name})), BASC) ON 0 FROM [Sales]"),
            &["South", "North", "West"],
            &["South", "North", "West"],
        ),
    ];
    // A calculated member over a string cell (`hi` at North, Jan; a 0 shows as nothing).
    let calc = |text: &str| {
        format!(
            "WITH MEMBER [Measure].[Measure].[Said] AS IIF([Measure].[Measure].[Comment] = \"{text}\", 1, 0) \
             SELECT {{[Measure].[Measure].[Said]}} ON 0, {{[Region].[Region].[North], [Region].[Region].[South]}} ON 1 \
             FROM [Sales] WHERE ([Month].[Month].[Jan])"
        )
    };
    for sensitive in [true, false] {
        let (_dir, db) = db_comparing(sensitive);
        // (A second string cell, to compare two cells read in a block.)
        db.execute(vec![add("Measure", "Note", ElementType::String)]).unwrap();
        db.write_cell("Sales", &["North".into(), "Jan".into(), "Note".into()], "HI").unwrap();
        for opts in [MdxOptions::default(), MdxOptions { cell_by_cell: true, ..MdxOptions::default() }] {
            let run = |q: &str| mdx::execute(&db.model(), &mdx::parse_query(q).unwrap(), opts, &AllowAll).unwrap();
            for (q, apart, together) in &sets {
                let want = if sensitive { apart } else { together };
                assert_eq!(names(&run(q), 0), *want, "case sensitive {sensitive}, {q}");
            }
            // Two cells compared over a grid of 30 cells: no text of the
            // query's, so the member is worked out over the cells read in
            // blocks. (The texts differ at North, Jan alone, and only by case.)
            let cells = "WITH MEMBER [Measure].[Measure].[Differs] AS                  IIF([Measure].[Measure].[Comment] <> [Measure].[Measure].[Note], 1, 0)                  SELECT {[Measure].[Measure].[Differs], [Measure].[Measure].[Units]} ON 0,                  {[Region].[Region].Members} * {[Month].[Month].Members} ON 1 FROM [Sales]";
            let differing = values(&run(cells)).iter().filter(|v| *v == "1").count();
            assert_eq!(differing, usize::from(sensitive), "case sensitive {sensitive}");
            for (text, apart, together) in [("hi", "1", "1"), ("HI", "null", "1"), ("ho", "null", "null")] {
                let want = if sensitive { apart } else { together };
                assert_eq!(values(&run(&calc(text))), [want, "null"], "case sensitive {sensitive}, {text}");
            }
        }
    }
}

const R: &str = "[Region].[Region]";
const MO: &str = "[Month].[Month]";
const ME: &str = "[Measure].[Measure]";

/// A grid of elements is held by column (see `mdx::Cells`): a number, a
/// byte and its coordinates a cell, whether or not NON EMPTY leaves some
/// out; a string cell is its text besides.
#[test]
fn a_grid_is_held_by_column() {
    let (_d, db) = db();
    let q = |ne: &str| {
        format!(
            "SELECT {ne} {{{MO}.Members}} * {{{ME}.[Sales],{ME}.[Units]}} ON 0, {ne} {{{R}.Members}} ON 1 FROM [Sales]"
        )
    };
    let per_cell = 8 + 1 + 3 * std::mem::size_of::<ElementId>();
    let r = run(&db, &q(""));
    assert_eq!(r.cells.len(), 30);
    assert!(r.cells.bytes() <= 30 * per_cell + 64, "{} bytes", r.cells.bytes());
    assert_eq!(values(&r).iter().filter(|v| *v != "null").count(), 16);
    for i in 0..30 {
        let c = r.cells.at(i);
        assert_eq!(c.coords.as_deref(), r.cells.coords(i));
        assert_eq!(c.coords.as_ref().map(|k| k.len()), Some(3));
    }
    let some = run(&db, &q("NON EMPTY"));
    assert!(some.cells.len() < 30 && !some.cells.is_empty());
    assert!(some.cells.bytes() <= some.cells.len() * per_cell + 64, "{} bytes", some.cells.bytes());
    // Every cell kept is the cell of the whole grid at its members.
    let whole: std::collections::HashMap<Vec<ElementId>, String> =
        (0..30).map(|i| (r.cells.coords(i).unwrap().to_vec(), values(&r)[i].clone())).collect();
    for (i, v) in values(&some).iter().enumerate() {
        assert_eq!(Some(v), whole.get(some.cells.coords(i).unwrap()), "cell {i}");
    }
    let text = run(&db, &format!("SELECT {{{MO}.Members}} ON 0, {{{R}.Members}} * {{{ME}.Members}} ON 1 FROM [Sales]"));
    assert_eq!(text.cells.len(), 45);
    assert_eq!(values(&text).iter().filter(|v| *v == "'hi'").count(), 1);
    assert_eq!(values(&text).iter().filter(|v| *v == "''").count(), 14);
    assert!(text.cells.bytes() <= 45 * per_cell + 2 + 8 + 64, "{} bytes", text.cells.bytes());
}

#[test]
fn grid_slicer_and_defaults() {
    let (_d, db) = db();
    let r = run(
        &db,
        &format!(
            "SELECT {{{MO}.[Jan],{MO}.[Q1]}} ON 0, {{{R}.[North],{R}.[Total]}} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"
        ),
    );
    assert_eq!(values(&r), ["10", "17", "15", "23"]);
    assert_eq!(r.axes.len(), 3, "two axes plus the slicer");
    assert_eq!(names(&r, 2), ["Sales"]);
    assert!(r.cells.at(3).consolidated);
    assert_eq!(r.cells.at(0).formatted(), "10.00");
    // Omitted dimensions use their first element and appear on the slicer.
    let r = run(&db, &format!("SELECT {{{ME}.[Sales]}} ON 0 FROM [Sales]"));
    assert_eq!(names(&r, 1), ["Total|Q1"]);
    assert_eq!(values(&r), ["23"]);
}

/// A member that occurs once is named by its element alone, as on the
/// reference server (an element under several parents: see
/// `multi_parent_members_are_path_aware`).
#[test]
fn unique_names_are_the_reference_servers() {
    let (_d, db) = db();
    let r = run(&db, &format!("SELECT {{{R}.[Total],{R}.[West]}} ON 0 FROM [Sales]"));
    let u: Vec<_> = r.axes[0].tuples.iter().map(|t| t[0].unique_name.to_string()).collect();
    assert_eq!(u, ["[Region].[Region].[Total]", "[Region].[Region].[West]"]);
    // Caret paths are accepted on input.
    let r = run(&db, &format!("SELECT {{{R}.[Total^Other^West]}} ON 0 FROM [Sales]"));
    assert_eq!(names(&r, 0), ["West"]);
}

/// The unique names of a member's hierarchy and level: the dimension's
/// name alone where the hierarchy is the dimension's own, as the reference
/// server gives them; with strict names the dimension and the hierarchy.
#[test]
fn hierarchies_and_levels_have_unique_names() {
    let (_d, db) = db();
    let model = db.model();
    let named = |what: &str, strict_names: bool| -> String {
        let q = format!(
            "WITH MEMBER {ME}.[n] AS {R}.CURRENTMEMBER.{what}.UNIQUENAME SELECT {{{ME}.[n]}} ON 0 FROM [Sales] WHERE ({R}.[North])"
        );
        let q = mdx::parse_query(&q).unwrap();
        let r = mdx::execute(&model, &q, MdxOptions { strict_names, ..Default::default() }, &AllowAll).unwrap();
        values(&r)[0].trim_matches('\'').to_string()
    };
    assert_eq!(named("HIERARCHY", false), "[Region]");
    assert_eq!(named("HIERARCHY", true), "[Region].[Region]");
    let (lenient, strict) = (named("LEVEL", false), named("LEVEL", true));
    assert!(lenient.starts_with("[Region].[") && !lenient.starts_with("[Region].[Region].["), "{lenient}");
    assert!(strict.starts_with("[Region].[Region].[") && strict.ends_with(']'), "{strict}");
    assert_eq!(lenient.rsplit('.').next(), strict.rsplit('.').next());
}

#[test]
fn strict_names_require_hierarchy() {
    let (_d, db) = db();
    let model = db.model();
    let q = mdx::parse_query("SELECT {[Region].[North]} ON 0 FROM [Sales]").unwrap();
    assert!(mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).is_err());
    let relaxed =
        mdx::execute(&model, &q, MdxOptions { strict_names: false, ..Default::default() }, &AllowAll).unwrap();
    assert_eq!(names(&relaxed, 0), ["North"]);
}

#[test]
fn calculated_members_and_named_sets() {
    let (_d, db) = db();
    let r = run(
        &db,
        &format!(
            "WITH MEMBER {ME}.[Avg] AS {ME}.[Sales] / {ME}.[Units], FORMAT_STRING = '0.0' \
             MEMBER {ME}.[Txt] AS \"x\" \
             MEMBER {R}.[NS] AS {R}.[North] + {R}.[South], SOLVE_ORDER = 1 \
             SET [Pair] AS {{{R}.[North], {R}.[NS]}} \
             SELECT {{{ME}.[Sales], {ME}.[Avg], {ME}.[Txt]}} ON 0, [Pair] ON 1 FROM [Sales] WHERE ({MO}.[Jan])"
        ),
    );
    // NS (solve order 1) wins over Avg (0): (NS, Avg) = (North, Avg) + (South, Avg)
    // = 5 + empty = 5, and (NS, Txt) = "x" + "x".
    assert_eq!(values(&r), ["10", "5", "'x'", "15", "5", "'xx'"]);
    assert_eq!(r.cells.at(1).formatted(), "5.0");
    assert!(r.cells.at(1).calculated && r.cells.at(1).coords.is_none());
    assert_eq!(r.axes[0].tuples.at(1)[0].ordinal, 7, "calculated members are numbered from 2 x cardinality + 1");
}

#[test]
fn non_empty_and_set_functions() {
    let (_d, db) = db();
    let r =
        run(&db, &format!("SELECT NON EMPTY {R}.[Total].Children ON 0 FROM [Sales] WHERE ({MO}.[Feb], {ME}.[Sales])"));
    assert_eq!(names(&r, 0), ["North", "Other"]);
    let cases: &[(&str, &[&str])] = &[
        (concat!(name_prefix!(), "SubsetAll([Region].[Region])"), &["Total", "North", "South", "Other", "West"]),
        ("[Region].[Region].Members", &["Total", "North", "South", "Other", "West"]),
        ("Descendants([Region].[Region].[Total], 1)", &["North", "South", "Other"]),
        ("Descendants([Region].[Region].[Total], 2, SELF_AND_BEFORE)", &["Total", "North", "South", "Other", "West"]),
        ("Descendants([Region].[Region].[Total], , LEAVES)", &["North", "South", "West"]),
        (concat!(name_prefix!(), "FilterByLevel(", name_prefix!(), "SubsetAll([Region].[Region]), 0)"), &["North", "South", "West"]),
        (concat!(name_prefix!(), "FilterByPattern(", name_prefix!(), "SubsetAll([Region].[Region]), \"*th\")"), &["North", "South"]),
        (concat!(name_prefix!(), "Sort(", name_prefix!(), "SubsetAll([Region].[Region]), DESC)"), &["West", "Total", "South", "Other", "North"]),
        ("Filter([Region].[Region].[Total].Children, ([Month].[Month].[Jan], [Measure].[Measure].[Sales]) > 6)", &["North"]),
        ("Order([Region].[Region].[Total].Children, ([Month].[Month].[Q1], [Measure].[Measure].[Sales]), BDESC)", &["North", "South", "Other"]),
        ("TopCount([Region].[Region].[Total].Children, 2, ([Month].[Month].[Q1], [Measure].[Measure].[Sales]))", &["North", "South"]),
        ("Head([Region].[Region].Members, 2)", &["Total", "North"]),
        ("Tail([Region].[Region].Members, 2)", &["Other", "West"]),
        ("Subset([Region].[Region].Members, 1, 2)", &["North", "South"]),
        ("Hierarchize({[Region].[Region].[West], [Region].[Region].[Total], [Region].[Region].[North]})", &["Total", "North", "West"]),
        ("Except([Region].[Region].Members, {[Region].[Region].[Total]})", &["North", "South", "Other", "West"]),
        ("{[Region].[Region].[North] : [Region].[Region].[Other]}", &["North", "South", "Other"]),
        ("Ancestors([Region].[Region].[West], 2)", &["Total"]),
        ("DrillDownMember({[Region].[Region].[Total]}, {[Region].[Region].[Total]})", &["Total", "North", "South", "Other"]),
        ("Generate({[Region].[Region].[Total], [Region].[Region].[Other]}, [Region].[Region].CurrentMember.Children)", &["North", "South", "Other", "West"]),
        ("StrToSet(\"{[Region].[Region].[North]}\")", &["North"]),
        ("{[Region].[Region].[North].NextMember, [Region].[Region].[West].Parent, [Region].[Region].[South].FirstSibling}", &["South", "Other", "North"]),
    ];
    for (set, want) in cases {
        let r = run(&db, &format!("SELECT {set} ON 0 FROM [Sales]"));
        assert_eq!(names(&r, 0), *want, "{set}");
    }
    let r = run(
        &db,
        &format!("SELECT {{{R}.[North]}} * {{{MO}.[Jan], {MO}.[Feb]}} ON 0 FROM [Sales] WHERE ({ME}.[Sales])"),
    );
    assert_eq!(names(&r, 0), ["North|Jan", "North|Feb"]);
    assert_eq!(values(&r), ["10", "7"]);
}

#[test]
fn value_functions() {
    let (_d, db) = db();
    let r = run(
        &db,
        &format!(
            "WITH MEMBER {ME}.[A] AS IIF({ME}.[Sales] > 8, 'big', 'small') \
             MEMBER {ME}.[B] AS Sum({R}.[Total].Children, {ME}.[Sales]) \
             MEMBER {ME}.[C] AS Count({R}.[Total].Children) \
             MEMBER {ME}.[D] AS {R}.CurrentMember.Name + '/' + ESCAPEMDXLITERAL('a]b') \
             MEMBER {ME}.[E] AS ESCAPEMDXSTRINGLITERAL(\"it's\") \
             MEMBER {ME}.[F] AS CoalesceEmpty({ME}.[Units], -1) \
             MEMBER {ME}.[G] AS Len(UCase('abc')) \
             SELECT {{{ME}.[A], {ME}.[B], {ME}.[C], {ME}.[D], {ME}.[E], {ME}.[F], {ME}.[G]}} ON 0 FROM [Sales] \
             WHERE ({R}.[South], {MO}.[Jan])"
        ),
    );
    assert_eq!(values(&r), ["'small'", "15", "3", "'South/a]]b'", "'it''s'", "-1", "3"]);
}

/// `Abs` and the numeric functions beside it (beyond the reference server,
/// whose MDX takes none of them): of numbers, of cells, of an empty cell.
#[test]
fn abs_and_its_numeric_neighbours() {
    let (_d, db) = db();
    let r = run(
        &db,
        &format!(
            "WITH MEMBER {ME}.[A] AS Abs(-3.5) \
             MEMBER {ME}.[B] AS ABS(0 - {ME}.[Sales]) \
             MEMBER {ME}.[C] AS abs({ME}.[Units]) \
             MEMBER {ME}.[D] AS Abs(2) * Sgn(-4) \
             MEMBER {ME}.[E] AS Int(-3.5) + Fix(-3.5) \
             SELECT {{{ME}.[A], {ME}.[B], {ME}.[C], {ME}.[D], {ME}.[E]}} ON 0 FROM [Sales] \
             WHERE ({R}.[South], {MO}.[Jan])"
        ),
    );
    // (An empty cell stays empty.)
    assert_eq!(values(&r), ["3.5", "5", "null", "-2", "-7"]);
}

#[test]
fn display_info_matches_reference() {
    let (_d, db) = db();
    let info = |set: &str| -> Vec<(String, i64, i64)> {
        let r = run(&db, &format!("SELECT {set} ON 0 FROM [Sales]"));
        r.axes[0]
            .tuples
            .iter()
            .map(|t| (t[0].name.to_string(), t.first().unwrap().display_info, t.first().unwrap().display_info_above))
            .collect()
    };
    let m = |n: &str| format!("{R}.[{n}]");
    // Values observed on the reference server for the same hierarchy.
    assert_eq!(
        info(&format!("{{{},{},{},{},{}}}", m("Total"), m("North"), m("South"), m("Other"), m("West"))),
        [
            ("Total".into(), 65536, 0),
            ("North".into(), 262401, 131072),
            ("South".into(), 393473, 131072),
            ("Other".into(), 196865, 0),
            ("West".into(), 514, 0)
        ]
    );
    assert_eq!(
        info(&format!("{{{},{}}}", m("North"), m("Total"))),
        [("North".into(), 0, 257), ("Total".into(), 0, 65536)]
    );
    assert_eq!(
        info(&format!("{{{},{}}}", m("Total"), m("West"))),
        [("Total".into(), 65536, 0), ("West".into(), 513, 0)]
    );
    assert_eq!(
        info(&format!("{{{},{},{},{}}}", m("Total"), m("Other"), m("West"), m("North"))),
        [("Total".into(), 65536, 0), ("Other".into(), 327937, 0), ("West".into(), 514, 0), ("North".into(), 257, 0)]
    );
    assert_eq!(
        info(&format!("{{{},{},{},{}}}", m("Total"), m("North"), m("Total"), m("South"))),
        [
            ("Total".into(), 65536, 0),
            ("North".into(), 257, 257),
            ("Total".into(), 65536, 65536),
            ("South".into(), 257, 0)
        ]
    );
    assert_eq!(
        info(&format!("{{{},{}}}", m("North"), m("South"))),
        [("North".into(), 0, 131072), ("South".into(), 131072, 0)]
    );
}

/// Hides one element and counts visibility checks.
struct Hide {
    hidden: ElementId,
    calls: AtomicUsize,
}

impl MemberFilter for Hide {
    fn visible(&self, dim: &str, _h: &str, e: ElementId) -> bool {
        self.calls.fetch_add(1, Ordering::Relaxed);
        !(dim == "Region" && e == self.hidden)
    }
}

#[test]
fn sets_are_filtered_for_security_after_every_step() {
    let (_d, db) = db();
    let model = db.model();
    let south = model.dimension("Region").unwrap().lookup("Region", "South").unwrap();
    let hide = Hide { hidden: south, calls: AtomicUsize::new(0) };
    let exec = |q: &str| {
        let q = mdx::parse_query(q).unwrap();
        mdx::execute(&model, &q, MdxOptions::default(), &hide).unwrap()
    };
    let r = exec(&format!("SELECT {R}.[Total].Children ON 0 FROM [Sales]"));
    assert_eq!(names(&r, 0), ["North", "Other"]);
    // Counts and Head see the filtered set.
    let r = exec(&format!("SELECT Head({R}.[Total].Children, 2) ON 0 FROM [Sales]"));
    assert_eq!(names(&r, 0), ["North", "Other"]);
    let r = exec(&format!("WITH MEMBER {ME}.[N] AS Count({R}.[Total].Children) SELECT {{{ME}.[N]}} ON 0 FROM [Sales]"));
    assert_eq!(values(&r), ["2"]);
}

/// An element hidden from the user is no member wherever a query names it
/// or reaches it: its cells are not read through a tuple, a slicer, a
/// function that steps to it, a name put together as text, the cube's name
/// or a default member.
#[test]
fn hidden_elements_are_not_read_by_naming_them() {
    let (_d, db) = db();
    let model = db.model();
    let region = model.dimension("Region").unwrap();
    let hide = |name: &str| Hide { hidden: region.lookup("Region", name).unwrap(), calls: AtomicUsize::new(0) };
    let south = hide("South");
    let member = |formula: &str| {
        format!("WITH MEMBER {ME}.[x] AS {formula} SELECT {{{ME}.[x]}} ON 0 FROM [Sales] WHERE ({MO}.[Jan])")
    };
    let cell = |filter: &dyn MemberFilter, q: &str| {
        let q = mdx::parse_query(q).unwrap();
        mdx::execute(&model, &q, MdxOptions::default(), filter).map(|r| values(&r))
    };
    // South's sales in Jan are 5: whoever sees South reads them every way.
    // Whoever does not reads what a member that is not there gives: the
    // cell without it (a tuple read for its value, as for the member before
    // a level's first: here the total, which the user sees), or no cell.
    for (formula, seen, unseen) in [
        (format!("({R}.[South], {ME}.[Sales])"), "5", "15"),
        (format!("({R}.[North].NextMember, {ME}.[Sales])"), "5", "15"),
        (format!("({R}.[Other].PrevMember, {ME}.[Sales])"), "5", "15"),
        (format!("(StrToMember(\"{R}.[South]\"), {ME}.[Sales])"), "5", "15"),
        (format!("[Sales].({R}.[South], {MO}.[Jan], {ME}.[Sales])"), "5", "null"),
        (format!("({R}.[North].Lead(1), {ME}.[Sales]) + 0"), "5", "null"),
        (format!("Sum({{{R}.[North], {R}.[South]}}, {ME}.[Sales])"), "15", "10"),
        (format!("Sum({{{R}.[South]}}, {ME}.[Sales])"), "5", "null"),
        (format!("Count({{{R}.[South]}})"), "1", "null"),
        (format!("{R}.[North].NextMember.Name"), "'South'", "''"),
    ] {
        assert_eq!(cell(&AllowAll, &member(&formula)).unwrap(), [seen], "{formula}");
        assert_eq!(cell(&south, &member(&formula)).unwrap(), [unseen], "{formula}");
    }
    // A set that names it is without it; a slicer at it is no slice.
    let q = mdx::parse_query(&format!(
        "SELECT {{{ME}.[Sales]}} ON 0, {{{R}.[North], {R}.[South], {R}.[West]}} ON 1 FROM [Sales] WHERE ({MO}.[Jan])"
    ))
    .unwrap();
    assert_eq!(names(&mdx::execute(&model, &q, MdxOptions::default(), &south).unwrap(), 1), ["North", "West"]);
    let slice = format!("SELECT {{{ME}.[Sales]}} ON 0 FROM [Sales] WHERE ({R}.[South], {MO}.[Jan])");
    assert_eq!(cell(&AllowAll, &slice).unwrap(), ["5"]);
    assert!(cell(&south, &slice).is_err());
    // A name that is no element's is an error, by which the user tells it
    // from a hidden element's; asked to conceal that, the engine answers
    // both alike in every place a name is written, and still says so to
    // whoever nothing is hidden from.
    let conceal = MdxOptions { conceal_unknown_members: true, ..MdxOptions::default() };
    let with = |filter: &dyn MemberFilter, q: &str| {
        let q = mdx::parse_query(q).unwrap();
        mdx::execute(&model, &q, conceal, filter).map(|r| (values(&r), names(&r, 0))).map_err(|e| e.to_string())
    };
    let shapes = |name: &str| {
        vec![
            member(&format!("({R}.[{name}], {ME}.[Sales])")),
            member(&format!("(StrToMember(\"{R}.[{name}]\"), {ME}.[Sales])")),
            member(&format!("Sum({{{R}.[North], {R}.[{name}]}}, {ME}.[Sales])")),
            member(&format!("Count({{{R}.[{name}].Children}})")),
            member(&format!("{R}.[{name}].Name")),
            format!("SELECT {{{R}.[North], {R}.[{name}]}} ON 0 FROM [Sales] WHERE ({MO}.[Jan], {ME}.[Sales])"),
            format!("SELECT {{{R}.[{name}]}} ON 0 FROM [Sales] WHERE ({MO}.[Jan], {ME}.[Sales])"),
            format!("SELECT {{{ME}.[Sales]}} ON 0 FROM [Sales] WHERE ({R}.[{name}], {MO}.[Jan])"),
        ]
    };
    for (hidden, unknown) in shapes("South").iter().zip(shapes("Nowhere")) {
        if let (Ok(unknown), Ok(hidden)) = (cell(&south, &unknown), cell(&south, hidden)) {
            assert_ne!(unknown, hidden);
        }
        assert_eq!(
            with(&south, hidden),
            with(&south, &unknown).map_err(|e| e.replace("Nowhere", "South")),
            "{unknown}"
        );
        // (What is wrong in one calculated cell is what that cell says.)
        match with(&AllowAll, &unknown) {
            Err(_) => {}
            Ok((cells, _)) => {
                assert!(cells.iter().all(|c| format!("{c:?}").contains("(rte 340)")), "{unknown}: {cells:?}")
            }
        }
    }
    // The default member (the first root, Total: 15 in Jan) hidden: the
    // first member the user sees stands for the dimension.
    let total = hide("Total");
    let unnamed = format!("SELECT {{{ME}.[Sales]}} ON 0 FROM [Sales] WHERE ({MO}.[Jan])");
    assert_eq!(cell(&AllowAll, &unnamed).unwrap(), ["15"]);
    assert_eq!(cell(&total, &unnamed).unwrap(), ["10"]);
    let default = member(&format!("({R}.DefaultMember, {ME}.[Sales])"));
    assert_eq!(cell(&AllowAll, &default).unwrap(), ["15"]);
    assert_eq!(cell(&total, &default).unwrap(), ["10"]);
    let parent = member(&format!("({R}.[North].Parent, {ME}.[Sales])"));
    assert_eq!(cell(&AllowAll, &parent).unwrap(), ["15"]);
    assert_eq!(cell(&total, &parent).unwrap(), ["10"]);
}

/// A set of the query (`WITH SET`) is worked out once, however often the
/// axes and the calculated members refer to it (members are evaluated at
/// every cell), and not at all when nothing refers to it; what reads it
/// (counts, items, sums, heads and tails) gives what it gave when each
/// reference was a copy, for a user who may not see one of its members too.
#[test]
fn query_sets_are_worked_out_once() {
    let (_d, db) = db();
    let model = db.model();
    let query = format!(
        "WITH SET [Leaves] AS {{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL({R})}}, 0)}} \
         SET [Unused] AS {{{NAME_PREFIX}SUBSETALL({MO})}} \
         MEMBER {ME}.[Counted] AS COUNT([Leaves]) \
         MEMBER {ME}.[Count of] AS [Leaves].Count \
         MEMBER {ME}.[Summed] AS SUM([Leaves], {ME}.[Sales]) \
         MEMBER {ME}.[Summed in braces] AS SUM({{[Leaves]}}, {ME}.[Sales]) \
         MEMBER {ME}.[First] AS ([Leaves].ITEM(0), {ME}.[Sales]) \
         MEMBER {ME}.[Last] AS (TAIL([Leaves], 1).ITEM(0), {ME}.[Sales]) \
         MEMBER {ME}.[Second] AS (SUBSET([Leaves], 1, 1).ITEM(0), {ME}.[Sales]) \
         MEMBER {ME}.[Most] AS MAX([Leaves], {ME}.[Sales]) \
         SELECT {{{ME}.[Counted], {ME}.[Count of], {ME}.[Summed], {ME}.[Summed in braces], {ME}.[First], {ME}.[Last], {ME}.[Second], {ME}.[Most]}} ON 0, \
         {{HEAD([Leaves], 2), TAIL([Leaves], 1), SUBSET([Leaves], 1, 1), [Leaves]}} ON 1 FROM [Sales] WHERE ({MO}.[Jan])"
    );
    let parsed = mdx::parse_query(&query).unwrap();
    let before = mdx::eval::named_sets_made();
    let r = mdx::execute(&model, &parsed, MdxOptions::default(), &AllowAll).unwrap();
    assert_eq!(mdx::eval::named_sets_made() - before, 1, "one set referred to, worked out once");
    // Leaves: North, South, West. Jan: North 10, South 5, West nothing.
    assert_eq!(names(&r, 1), ["North", "South", "West", "South", "North", "South", "West"]);
    let row = ["3", "3", "15", "15", "10", "null", "5", "10"];
    assert_eq!(values(&r), row.iter().cycle().take(row.len() * 7).map(|s| s.to_string()).collect::<Vec<_>>());

    // A user who may not see South: the set is without it wherever it is read.
    let south = model.dimension("Region").unwrap().lookup("Region", "South").unwrap();
    let hide = Hide { hidden: south, calls: AtomicUsize::new(0) };
    let before = mdx::eval::named_sets_made();
    let r = mdx::execute(&model, &parsed, MdxOptions::default(), &hide).unwrap();
    assert_eq!(mdx::eval::named_sets_made() - before, 1);
    assert_eq!(names(&r, 1), ["North", "West", "West", "West", "North", "West"]);
    let row = ["2", "2", "10", "10", "10", "null", "null", "10"];
    assert_eq!(values(&r), row.iter().cycle().take(row.len() * 6).map(|s| s.to_string()).collect::<Vec<_>>());

    // A set that reads another: each once.
    let q = mdx::parse_query(&format!(
        "WITH SET [All] AS {{{NAME_PREFIX}SUBSETALL({R})}} SET [Low] AS {{{NAME_PREFIX}FILTERBYLEVEL([All], 0)}} \
         MEMBER {ME}.[N] AS COUNT([Low]) + COUNT([All]) \
         SELECT {{{ME}.[N]}} ON 0, [Low] ON 1 FROM [Sales]"
    ))
    .unwrap();
    let before = mdx::eval::named_sets_made();
    let r = mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).unwrap();
    assert_eq!(mdx::eval::named_sets_made() - before, 2);
    assert_eq!(values(&r), ["8", "8", "8"]);
}

/// A set written out inside a condition or a calculated member is
/// evaluated at every tuple or cell. When it is the same wherever it is
/// evaluated (members named outright, the query's sets, functions of
/// those) it is kept from its second evaluation on; a set that reads the
/// current member, or cells, is evaluated every time; a set evaluated once
/// is not kept. The results are what they were.
#[test]
fn inline_sets_that_cannot_change_are_kept() {
    let (_d, db) = db();
    let model = db.model();
    let exec = |q: &str, filter: &dyn MemberFilter| {
        let q = mdx::parse_query(q).unwrap();
        let before = mdx::eval::inline_sets_kept();
        let r = mdx::execute(&model, &q, MdxOptions::default(), filter).unwrap();
        (r, mdx::eval::inline_sets_kept() - before)
    };
    let leaves = format!("{{{R}.[North], {R}.[South], {R}.[West]}}");
    // An item of a set written out in a filter's condition, compared with
    // the current member: the set is evaluated for each of three tuples.
    let (r, kept) = exec(
        &format!("SELECT {{{ME}.[Sales]}} ON 0, {{FILTER({leaves}, {{{R}.[South], {R}.[West]}}.Item(0).Item(0).Name = {R}.CurrentMember.Name)}} ON 1 FROM [Sales]"),
        &AllowAll,
    );
    assert_eq!(names(&r, 1), ["South"]);
    assert_eq!(kept, 1, "the condition's set, not the set filtered (evaluated once)");
    // A function of sets written out, counted in the condition.
    let (r, kept) = exec(
        &format!("SELECT {{{ME}.[Sales]}} ON 0, {{FILTER({leaves}, COUNT(EXCEPT({leaves}, {{{R}.[West]}})) = 2 AND {R}.CurrentMember.Name <> \"West\")}} ON 1 FROM [Sales]"),
        &AllowAll,
    );
    assert_eq!(names(&r, 1), ["North", "South"]);
    assert!(kept >= 1, "{kept}");
    // A calculated member summing over a set written out: the set is kept,
    // the sum is still each cell's own (the months differ).
    let (r, kept) = exec(
        &format!(
            "WITH MEMBER {ME}.[Both] AS SUM({{{R}.[North], {R}.[South]}}, {ME}.[Sales]) \
             SELECT {{{ME}.[Both]}} ON 0, {{{MO}.[Jan], {MO}.[Feb], {MO}.[Q1]}} ON 1 FROM [Sales]"
        ),
        &AllowAll,
    );
    assert_eq!(values(&r), ["15", "7", "22"]);
    assert_eq!(kept, 1);
    // A set that reads the current member is evaluated at every cell.
    let (r, kept) = exec(
        &format!(
            "WITH MEMBER {ME}.[With north] AS SUM({{{R}.CurrentMember, {R}.[North]}}, {ME}.[Sales]) \
             MEMBER {ME}.[Selling] AS COUNT(FILTER({leaves}, {ME}.[Sales] > 0)) \
             SELECT {{{ME}.[With north], {ME}.[Selling]}} ON 0, {{{R}.[South], {R}.[West], {R}.[North]}} ON 1 FROM [Sales] WHERE ({MO}.[Jan])"
        ),
        &AllowAll,
    );
    assert_eq!(values(&r), ["15", "2", "10", "2", "20", "2"]);
    // (The set the inner filter reads is the same everywhere; the filter and the set with the current member are not.)
    assert_eq!(kept, 1);
    // A user who may not see South: the kept set is without it.
    let south = model.dimension("Region").unwrap().lookup("Region", "South").unwrap();
    let hide = Hide { hidden: south, calls: AtomicUsize::new(0) };
    let (r, kept) = exec(
        &format!(
            "WITH MEMBER {ME}.[N] AS COUNT({leaves}) MEMBER {ME}.[First] AS {leaves}.Item(1).Item(0).Name \
             SELECT {{{ME}.[N], {ME}.[First]}} ON 0, {{{MO}.[Jan], {MO}.[Feb], {MO}.[Q1]}} ON 1 FROM [Sales]"
        ),
        &hide,
    );
    assert_eq!(values(&r), ["2", "'West'", "2", "'West'", "2", "'West'"]);
    assert_eq!(kept, 1, "one set, written twice the same way");
    // An item of a tuple is a member of it, kept set or not.
    let (r, _) = exec(
        &format!(
            "WITH MEMBER {ME}.[Month of] AS {{({R}.[North], {MO}.[Feb])}}.Item(0).Item(1).Name \
             MEMBER {ME}.[Region of] AS {{({R}.[North], {MO}.[Feb])}}.Item(0).Item(0).Name \
             SELECT {{{ME}.[Month of], {ME}.[Region of]}} ON 0, {{{R}.[South], {R}.[West], {R}.[North]}} ON 1 FROM [Sales]"
        ),
        &AllowAll,
    );
    assert_eq!(values(&r), ["'Feb'", "'North'", "'Feb'", "'North'", "'Feb'", "'North'"]);
    // Nothing is kept of sets evaluated once.
    let (_, kept) = exec(
        &format!("SELECT {{{ME}.[Sales]}} ON 0, {{HEAD({leaves}, 2), TAIL({leaves}, 1)}} ON 1 FROM [Sales]"),
        &AllowAll,
    );
    assert!(kept <= 1, "{kept}");
}

/// Set functions that look tuples and members up (where they searched a
/// list for each): what is kept, and in what order, is what it was.
#[test]
fn sets_by_lookup_keep_their_order_and_their_members() {
    let (_d, db) = db();
    let rows = |set: &str| names(&run(&db, &format!("SELECT {{{ME}.[Sales]}} ON 0, {set} ON 1 FROM [Sales]")), 1);
    // Generate: the first of every tuple, in the order they come; ALL keeps the rest.
    let both = format!("GENERATE({{{R}.[North], {R}.[South], {R}.[North]}}, {{{R}.CurrentMember, {R}.[West]}}");
    assert_eq!(rows(&format!("{{{both})}}")), ["North", "West", "South"]);
    assert_eq!(rows(&format!("{{{both}, ALL)}}")), ["North", "West", "South", "West", "North", "West"]);
    // The difference of two sets, as an operator and as a function.
    let leaves = format!("{{{R}.[North], {R}.[South], {R}.[West]}}");
    assert_eq!(rows(&format!("{{{leaves} - {{{R}.[South]}}}}")), ["North", "West"]);
    assert_eq!(rows(&format!("{{EXCEPT({leaves}, {{{R}.[South]}})}}")), ["North", "West"]);
    // (Empty without a missing member: no tuples, as on the reference server.)
    assert!(rows(&format!("{{{leaves} - {leaves}}}")).is_empty());
    // Extract: each member of the hierarchy once, as first met.
    let pairs = format!("{{({R}.[South], {MO}.[Jan]), ({R}.[North], {MO}.[Feb]), ({R}.[South], {MO}.[Feb])}}");
    assert_eq!(rows(&format!("{{EXTRACT({pairs}, {R})}}")), ["South", "North"]);
    // DrillupMember: what lies under a member of the second set goes.
    let tree = format!("{{{R}.[Total], {R}.[North], {R}.[Other], {R}.[West]}}");
    assert_eq!(rows(&format!("{{DRILLUPMEMBER({tree}, {{{R}.[Other]}})}}")), ["Total", "North", "Other"]);
    // DistinctCount: tuples that repeat count once.
    let r = run(&db, &format!("WITH MEMBER {ME}.[N] AS DISTINCTCOUNT({{{R}.[North], {R}.[South], {R}.[North]}}) SELECT {{{ME}.[N]}} ON 0 FROM [Sales]"));
    assert_eq!(values(&r), ["2"]);
    // Neighbours within a level, and what lies past its ends: no previous
    // or next member there, while Lag and Lead stop at the level's first and
    // last member (as on the reference server).
    let months = |set: &str| {
        names(&run(&db, &format!("SELECT {{{ME}.[Sales]}} ON 0, {set} ON 1 FROM [Sales] WHERE ({R}.[North])")), 1)
    };
    assert_eq!(months(&format!("{{{MO}.[Jan].NextMember}}")), ["Feb"]);
    assert_eq!(months(&format!("{{{MO}.[Feb].PrevMember}}")), ["Jan"]);
    assert_eq!(months(&format!("{{{MO}.[Jan].Lead(1), {MO}.[Feb].Lag(1)}}")), ["Feb", "Jan"]);
    assert_eq!(months(&format!("{{{MO}.[Jan].PrevMember, {MO}.[Feb].NextMember, {MO}.[Jan].Lag(5)}}")), ["Jan"]);
    assert_eq!(months(&format!("{{{MO}.[Feb].Lead(3), {MO}.[Feb].Lag(-1)}}")), ["Feb", "Feb"]);
    // (Q1 is alone on its level.)
    // (Nothing: an empty set on an axis, one tuple of no members.)
    assert_eq!(months(&format!("{{{MO}.[Q1].NextMember, {MO}.[Q1].PrevMember}}")), [""]);
    // A range either way round, and the last periods.
    assert_eq!(months(&format!("{{{MO}.[Jan]:{MO}.[Feb]}}")), ["Jan", "Feb"]);
    assert_eq!(months(&format!("{{{MO}.[Feb]:{MO}.[Jan]}}")), ["Jan", "Feb"]);
    assert_eq!(months(&format!("{{{MO}.[Feb]:{MO}.[Feb]}}")), ["Feb"]);
    assert_eq!(months(&format!("{{LASTPERIODS(2, {MO}.[Feb])}}")), ["Jan", "Feb"]);
    assert_eq!(months(&format!("{{LASTPERIODS(5, {MO}.[Feb])}}")), ["Jan", "Feb"]);
    assert_eq!(months(&format!("{{LASTPERIODS(1, {MO}.[Jan])}}")), ["Jan"]);
    // The previous member at every cell of a column: January has none, and
    // the tuple is read as if it were left out (January's own cell).
    let r = run(
        &db,
        &format!(
            "WITH MEMBER {ME}.[Change] AS {ME}.[Sales] - ({ME}.[Sales], {MO}.CurrentMember.PrevMember) \
             SELECT {{{ME}.[Change]}} ON 0, {{{MO}.[Jan], {MO}.[Feb]}} ON 1 FROM [Sales] WHERE ({R}.[North])"
        ),
    );
    assert_eq!(values(&r), ["null", "-3"]);
}

/// Counts how often a calculated member's filter condition runs.
#[test]
fn head_of_filter_short_circuits() {
    let (_d, db) = db();
    let model = db.model();
    let counter = Hide { hidden: u32::MAX, calls: AtomicUsize::new(0) };
    let q = mdx::parse_query(&format!("SELECT Head(Filter({NAME_PREFIX}SubsetAll({R}), 1 = 1), 2) ON 0 FROM [Sales]"))
        .unwrap();
    let r = mdx::execute(&model, &q, MdxOptions::default(), &counter).unwrap();
    assert_eq!(names(&r, 0), ["Total", "North"]);
    let short = counter.calls.load(Ordering::Relaxed);
    let full = Hide { hidden: u32::MAX, calls: AtomicUsize::new(0) };
    let q = mdx::parse_query(&format!("SELECT Filter({NAME_PREFIX}SubsetAll({R}), 1 = 1) ON 0 FROM [Sales]")).unwrap();
    mdx::execute(&model, &q, MdxOptions::default(), &full).unwrap();
    assert!(
        short < full.calls.load(Ordering::Relaxed),
        "Head(Filter(...)) must stop early ({short} vs {})",
        full.calls.load(Ordering::Relaxed)
    );
}

#[test]
fn errors() {
    let (_d, db) = db();
    let model = db.model();
    for q in [
        "SELECT {[Region].[Region].[Nope]} ON 0 FROM [Sales]",
        "SELECT {[Region].[Region].[North]} ON 0 FROM [Nope]",
        "SELECT Bogus([Region].[Region].[North]) ON 0 FROM [Sales]",
    ] {
        let parsed = mdx::parse_query(q).unwrap();
        assert!(mdx::execute(&model, &parsed, MdxOptions::default(), &AllowAll).is_err(), "{q}");
    }
    // A member that leads back to itself is no error of the query: its
    // cell shows one, and what its own formula adds to it is nothing.
    for (formula, shown) in
        [("[Measure].[Measure].[R]", Some("#error (recursion)")), ("[Measure].[Measure].[R] + 1", None)]
    {
        let q = format!(
            "WITH MEMBER [Measure].[Measure].[R] AS {formula} SELECT {{[Measure].[Measure].[R]}} ON 0 FROM [Sales]"
        );
        let r = mdx::execute(&model, &mdx::parse_query(&q).unwrap(), MdxOptions::default(), &AllowAll).unwrap();
        match shown {
            Some(text) => assert_eq!(r.cells.at(0).value, saltydb_core::CellValue::String(text.into()), "{q}"),
            None => assert!(r.cells.at(0).is_null, "{q}"),
        }
    }
}

#[test]
fn multi_parent_members_are_path_aware() {
    let (_d, db) = db();
    // North also under Other (weight -2): now a member under each parent.
    db.execute(vec![edge("Region", "Other", "North", -2.0)]).unwrap();
    let r = run(&db, &format!("SELECT {R}.Members ON 0 FROM [Sales]"));
    assert_eq!(names(&r, 0), ["Total", "North", "South", "Other", "West", "North"]);
    let u: Vec<_> = r.axes[0].tuples.iter().map(|t| t[0].unique_name.to_string()).collect();
    // Named up to the first ancestor that tells the occurrences apart.
    assert_eq!(u[1], "[Region].[Region].[Total^North]");
    assert_eq!(u[5], "[Region].[Region].[Other^North]");
    assert_eq!(r.axes[0].tuples.at(5)[0].weight, -2.0);
    // The subset of all members stays unique, in index order.
    let r = run(&db, &format!("SELECT {NAME_PREFIX}SubsetAll({R}) ON 0 FROM [Sales]"));
    assert_eq!(names(&r, 0), ["Total", "North", "South", "Other", "West"]);
    // A caret path picks the member under that parent.
    let r = run(&db, &format!("SELECT {{{R}.[Other^North].Parent}} ON 0 FROM [Sales]"));
    assert_eq!(names(&r, 0), ["Other"]);
    // Set expressions are lenient about unknown members (the reference server behavior).
    let model = db.model();
    let s =
        mdx::execute_set(&model, &format!("{{{R}.[Nope], {R}.[North]}}"), MdxOptions::default(), &AllowAll).unwrap();
    assert_eq!(s.tuples.len(), 1);
}

/// `Union`, `Except`, `Intersect` and `+` take an element under two parents
/// for one member, keeping the first occurrence met, as the reference server
/// does (the leaves of a second root intersected with all leaves are those
/// leaves, not nothing); `Distinct` and a set written out keep each
/// occurrence.
#[test]
fn set_operators_compare_elements_under_two_parents() {
    let (_d, db) = db();
    db.execute(vec![edge("Region", "Other", "North", -2.0)]).unwrap();
    let leaves = format!("{{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL({R})}}, 0)}}");
    let other = format!("{{DESCENDANTS({R}.[Other])}}");
    let rows = |set: String| {
        let r = run(&db, &format!("SELECT {{{ME}.[Sales]}} ON 0, {set} ON 1 FROM [Sales]"));
        r.axes[1].tuples.iter().map(|t| t[0].unique_name.to_string()).collect::<Vec<_>>()
    };
    let n = |s: &str| format!("[Region].[Region].[{s}]");
    assert_eq!(rows(format!("{{INTERSECT({other}, {leaves})}}")), [n("West"), n("Other^North")]);
    assert_eq!(rows(format!("{{INTERSECT({leaves}, {other})}}")), [n("Total^North"), n("West")]);
    assert_eq!(rows(format!("{{EXCEPT({leaves}, {other})}}")), [n("South")]);
    assert_eq!(rows(format!("{{EXCEPT({other}, {leaves})}}")), [n("Other")]);
    let union = [n("Total^North"), n("South"), n("West"), n("Other")];
    assert_eq!(rows(format!("{{UNION({leaves}, {other})}}")), union);
    assert_eq!(rows(format!("{{{leaves} + {other}}}")), union);
    // (Duplicates within the first set go too.)
    assert_eq!(
        rows(format!("{{EXCEPT({{{leaves}, {other}}}, {{{R}.[South]}})}}")),
        [n("Total^North"), n("West"), n("Other")]
    );
    // Every occurrence stays where the operators are not used.
    assert_eq!(rows(format!("{{DISTINCT({{{leaves}, {other}}})}}")).len(), 5);
    assert_eq!(rows(format!("{{UNION({leaves}, {other}, ALL)}}")).len(), 6);
}

#[test]
fn oversized_sets_fail_instead_of_exhausting_memory() {
    let (_d, db) = db();
    let model = db.model();
    // 5^11 ≈ 48.8 million tuples: more than a query may materialize.
    let set = vec![format!("{{{R}.Members}}"); 11].join(" * ");
    let parsed = mdx::parse_query(&format!("SELECT {set} ON 0 FROM [Sales]")).unwrap();
    let err = mdx::execute(&model, &parsed, MdxOptions::default(), &AllowAll).unwrap_err();
    assert!(matches!(err, saltydb_core::Error::MemoryLimit(_)), "{err}");
    // More cells than a cellset may hold, of sets that are each small.
    let parsed = mdx::parse_query(&format!("SELECT {{{R}.Members}} ON 0, {{{MO}.Members}} ON 1 FROM [Sales]")).unwrap();
    let few = MdxOptions { max_cells: 4, ..MdxOptions::default() };
    let err = mdx::execute(&model, &parsed, few, &AllowAll).unwrap_err();
    assert!(matches!(err, saltydb_core::Error::MemoryLimit(_)), "{err}");
    // (A hierarchy twice in a tuple is refused for what it is.)
    let set = vec![format!("{{{R}.Members}}"); 2].join(", ");
    let parsed = mdx::parse_query(&format!("SELECT CrossJoin({set}) ON 0 FROM [Sales]")).unwrap();
    let err = mdx::execute(&model, &parsed, MdxOptions::default(), &AllowAll).unwrap_err().to_string();
    assert!(err.contains("Duplicate dimension in tuple"), "{err}");
}

/// A zero-suppressed grid much larger than the stored cells finds its
/// candidate tuples from the cells that can be non-zero: the result is the
/// same as evaluating the whole grid (forced here by an unused calculated
/// member), for leaves and consolidations, crossjoins of several factors,
/// string cells, totals that cancel out, and leaf rules.
#[test]
fn sparse_non_empty_equals_the_full_grid() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("S", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (d, n) in [("A", 150usize), ("B", 150), ("C", 60)] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, "All", ElementType::Consolidated));
        for g in 0..5 {
            ops.push(add(d, &format!("{d}G{g}"), ElementType::Consolidated));
            ops.push(edge(d, "All", &format!("{d}G{g}"), 1.0));
        }
        for i in 0..n {
            ops.push(add(d, &format!("{d}{i}"), ElementType::Numeric));
            ops.push(edge(d, &format!("{d}G{}", i % 5), &format!("{d}{i}"), 1.0));
        }
    }
    ops.push(add("C", "Note", ElementType::String));
    ops.push(add("C", "Flag", ElementType::String));
    ops.push(Op::CreateCube { name: "Plain".into(), dimensions: vec!["A".into(), "B".into(), "C".into()] });
    ops.push(Op::CreateCube { name: "Ruled".into(), dimensions: vec!["A".into(), "B".into(), "C".into()] });
    db.execute(ops).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Ruled".into(),
        rules: Some(
            "['C1'] = N: ['C0'] * 2;\n['Flag'] = S: IF(['C0'] = 0, '', 'set');\n['C2'] = ['C0'] \\ ['C1'] - ['C4'];\n"
                .into(),
        ),
    }])
    .unwrap();
    let mut seed = 3u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    for cube in ["Plain", "Ruled"] {
        for _ in 0..400 {
            let (a, b, c) = (rnd(150), rnd(150), if cube == "Ruled" { 0 } else { rnd(60) });
            db.write_cell(
                cube,
                &[format!("A{a}").as_str().into(), format!("B{b}").as_str().into(), format!("C{c}").as_str().into()],
                (rnd(9) + 1) as f64,
            )
            .unwrap();
        }
        // A total that cancels out, and a string cell.
        db.write_cell(cube, &["A5".into(), "B7".into(), "C0".into()], 4.0).unwrap();
        db.write_cell(cube, &["A10".into(), "B7".into(), "C0".into()], -4.0).unwrap();
    }
    db.write_cell("Plain", &["A3".into(), "B3".into(), "Note".into()], "text").unwrap();
    let leaves = |d: &str| format!("{{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([{d}].[{d}])}}, 0)}}");
    let all = |d: &str| format!("{{{NAME_PREFIX}SUBSETALL([{d}].[{d}])}}");
    let queries = [
        format!(
            "SELECT {} ON 0, NON EMPTY {{CROSSJOIN({}, {})}} ON 1 FROM [CUBE]",
            leaves("C"),
            leaves("A"),
            leaves("B")
        ),
        format!("SELECT NON EMPTY {} ON 0, NON EMPTY {{{} * {}}} ON 1 FROM [CUBE]", all("C"), all("A"), all("B")),
        format!("SELECT NON EMPTY {{{} * {} * {}}} ON 0 FROM [CUBE]", leaves("A"), leaves("B"), leaves("C")),
        format!(
            "SELECT {{[C].[C].[C0], [C].[C].[C1]}} ON 0, NON EMPTY {{{} * {}}} ON 1 FROM [CUBE]",
            all("A"),
            all("B")
        ),
        format!("SELECT NON EMPTY {{{} * {}}} ON 0 FROM [CUBE] WHERE ([A].[A].[AG0])", all("B"), all("C")),
        format!("SELECT NON EMPTY {{{} * {} * {}}} ON 0 FROM [CUBE]", all("A"), leaves("B"), all("C")),
        // (A ratio at every level: non-zero only where a cell it reads is.)
        format!("SELECT {{[C].[C].[C2]}} ON 0, NON EMPTY {{CROSSJOIN({}, {})}} ON 1 FROM [CUBE]", all("A"), all("B")),
        // (A text rule empty where C0 is: its cells listed with the others.)
        format!(
            "SELECT {{[C].[C].[C0], [C].[C].[Flag]}} ON 0, NON EMPTY {{CROSSJOIN({}, {})}} ON 1 FROM [CUBE]",
            leaves("A"),
            leaves("B")
        ),
    ];
    let opts = MdxOptions::default();
    // (Large grids find their candidates from the cells: taken here at any size.)
    saltydb_core::mdx::eval::SPARSE_NON_EMPTY_CELLS.store(100, std::sync::atomic::Ordering::Relaxed);
    for cube in ["Plain", "Ruled"] {
        for q in &queries {
            let q = q.replace("[CUBE]", &format!("[{cube}]"));
            let sparse = mdx::execute(&db.model(), &mdx::parse_query(&q).unwrap(), opts, &AllowAll).unwrap();
            let dense = MdxOptions { dense_non_empty: true, ..opts };
            let full = mdx::execute(&db.model(), &mdx::parse_query(&q).unwrap(), dense, &AllowAll).unwrap();
            assert_eq!(sparse.axes.len(), full.axes.len(), "{q}");
            for (s, f) in sparse.axes.iter().zip(&full.axes) {
                let names = |a: &mdx::AxisResult| -> Vec<Vec<String>> {
                    a.tuples.iter().map(|t| t.iter().map(|m| m.name.to_string()).collect()).collect()
                };
                assert_eq!(names(s), names(f), "{cube}: {q}");
            }
            let values = |r: &mdx::CellsetResult| -> Vec<(CellValue, bool)> {
                r.cells.iter().map(|c| (c.value.clone(), c.is_null)).collect()
            };
            assert_eq!(values(&sparse), values(&full), "{cube}: {q}");
            assert!(!sparse.cells.is_empty(), "{cube}: {q}");
        }
    }
}

/// `NON EMPTY` on an axis leaves out the axis tuples whose cells are all
/// empty, looking across the tuples the other axes keep.
#[test]
fn non_empty_axes_suppress_empty_tuples() {
    let (_d, db) = db();
    let regions = format!("{{{R}.[North],{R}.[South],{R}.[West]}}");
    let months = format!("{{{MO}.[Jan],{MO}.[Feb]}}");
    // Rows only: the columns stay, empty or not.
    let r = run(&db, &format!("SELECT {months} ON 0, NON EMPTY {regions} ON 1 FROM [Sales] WHERE ({ME}.[Units])"));
    assert_eq!(names(&r, 0), ["Jan", "Feb"]);
    assert_eq!(names(&r, 1), ["North"]);
    assert_eq!(values(&r), ["2", "null"]);
    // Both axes.
    let r = run(
        &db,
        &format!("SELECT NON EMPTY {months} ON 0, NON EMPTY {regions} ON 1 FROM [Sales] WHERE ({ME}.[Units])"),
    );
    assert_eq!((names(&r, 0), names(&r, 1)), (vec!["Jan".to_string()], vec!["North".to_string()]));
    assert_eq!(values(&r), ["2"]);
    // Columns only: a column stays when any row has a value in it.
    let r = run(
        &db,
        &format!("SELECT NON EMPTY {months} ON 0, {{{R}.[South],{R}.[West]}} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"),
    );
    assert_eq!(names(&r, 0), ["Jan", "Feb"]);
    assert_eq!(values(&r), ["5", "null", "null", "1"]);
    let r =
        run(&db, &format!("SELECT NON EMPTY {months} ON 0, {{{R}.[South]}} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"));
    assert_eq!(names(&r, 0), ["Jan"]);
    assert_eq!(values(&r), ["5"]);
    // Nothing left: an axis without tuples, and no cells.
    let r = run(
        &db,
        &format!("SELECT {months} ON 0, NON EMPTY {{{R}.[South],{R}.[West]}} ON 1 FROM [Sales] WHERE ({ME}.[Units])"),
    );
    assert!(names(&r, 1).is_empty());
    assert!(r.cells.is_empty());
    assert_eq!(names(&r, 0), ["Jan", "Feb"]);
    // A stored string keeps its tuple.
    let r = run(&db, &format!("SELECT {months} ON 0, NON EMPTY {regions} ON 1 FROM [Sales] WHERE ({ME}.[Comment])"));
    assert_eq!(names(&r, 1), ["North"]);
    assert_eq!(values(&r), ["'hi'", "''"]);
    // Consolidations count by their value: Other has nothing in Jan.
    let r = run(&db, &format!("SELECT {{{MO}.[Jan]}} ON 0, NON EMPTY {{{R}.[Total],{R}.[Other],{R}.[North]}} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"));
    assert_eq!(names(&r, 1), ["Total", "North"]);
    assert_eq!(values(&r), ["15", "10"]);
    // A crossjoin on the axis is suppressed tuple by tuple, in its order.
    let r = run(&db, &format!("SELECT {{{ME}.[Sales]}} ON 0, NON EMPTY {{{regions} * {months}}} ON 1 FROM [Sales]"));
    assert_eq!(names(&r, 1), ["North|Jan", "North|Feb", "South|Jan", "West|Feb"]);
    assert_eq!(values(&r), ["10", "7", "5", "1"]);
    // The axis order of the query stays (a set in another order).
    let r = run(&db, &format!("SELECT {{{ME}.[Sales]}} ON 0, NON EMPTY {{{R}.[West],{R}.[South],{R}.[North]}} ON 1 FROM [Sales] WHERE ({MO}.[Jan])"));
    assert_eq!(names(&r, 1), ["South", "North"]);
    // Three axes: each suppressed against the other two.
    let r = run(
        &db,
        &format!("SELECT NON EMPTY {{{ME}.[Sales],{ME}.[Units]}} ON 0, NON EMPTY {regions} ON 1, NON EMPTY {months} ON 2 FROM [Sales]"),
    );
    assert_eq!(names(&r, 0), ["Sales", "Units"]);
    assert_eq!(names(&r, 1), ["North", "South", "West"]);
    assert_eq!(names(&r, 2), ["Jan", "Feb"]);
    assert_eq!(values(&r), ["10", "2", "5", "null", "null", "null", "7", "null", "null", "null", "1", "null"]);
    // A stored zero is empty.
    db.write_cell("Sales", &["South".into(), "Feb".into(), "Units".into()], 0.0).unwrap();
    let r =
        run(&db, &format!("SELECT {{{MO}.[Feb]}} ON 0, NON EMPTY {regions} ON 1 FROM [Sales] WHERE ({ME}.[Units])"));
    assert!(names(&r, 1).is_empty());
    // Calculated members count by what they evaluate to.
    let r = run(
        &db,
        &format!("WITH MEMBER {ME}.[One] AS 1 SELECT {{{ME}.[One]}} ON 0, NON EMPTY {regions} ON 1 FROM [Sales] WHERE ({MO}.[Jan])"),
    );
    assert_eq!(names(&r, 1), ["North", "South", "West"]);
    let r = run(
        &db,
        &format!(
            "WITH MEMBER {ME}.[Twice] AS {ME}.[Units] * 2 SELECT {{{ME}.[Twice]}} ON 0, NON EMPTY {regions} ON 1 FROM [Sales] WHERE ({MO}.[Jan])"
        ),
    );
    assert_eq!(names(&r, 1), ["North"]);
    assert_eq!(values(&r), ["4"]);
    // The slicer is never suppressed, and takes part in what is empty.
    let r = run(&db, &format!("SELECT NON EMPTY {regions} ON 0 FROM [Sales] WHERE ({MO}.[Feb], {ME}.[Sales])"));
    assert_eq!(names(&r, 0), ["North", "West"]);
    assert_eq!(names(&r, 1), ["Feb|Sales"]);
}

/// Shapes that client tools generate: `Item` chains over sets and subsets,
/// tuples of such members, and differences of tuples.
#[test]
fn generated_query_shapes() {
    let (_d, db) = db();
    db.execute(vec![Op::CreateSubset {
        dimension: "Month".into(),
        hierarchy: String::new(),
        name: "Open Months".into(),
        expression: None,
        elements: vec!["Feb".into(), "Jan".into()],
    }])
    .unwrap();
    let probe = |q: &str| {
        let model = db.model();
        let query = mdx::parse_query(q).unwrap_or_else(|e| panic!("{q}: {e}"));
        mdx::execute(&model, &query, MdxOptions::default(), &AllowAll).unwrap_or_else(|e| panic!("{q}: {e}"))
    };
    // A member picked from a set: the first of the intersection, else the
    // first of the set.
    let r = probe(&format!(
        "WITH SET [s] AS {{{ME}.[Units], {ME}.[Sales]}} SELECT {{{MO}.[Jan]}} ON 0 FROM [Sales] WHERE ({R}.[North], {{Intersect({{{ME}.[Sales]}}, [s]), [s]}}.Item(0).Item(0))"
    ));
    assert_eq!(values(&r), ["10"]);
    // The first member of a subset, and the one before it.
    let r = probe(&format!(
        "SELECT {{{NAME_PREFIX}SubsetToSet({MO}, \"Open Months\", \"public\").Item(0).Item(0)}} ON 0 FROM [Sales] WHERE ({R}.[North], {ME}.[Sales])"
    ));
    assert_eq!(names(&r, 0), ["Feb"]);
    let r = probe(&format!(
        "SELECT {{{NAME_PREFIX}SubsetToSet({MO}, \"Open Months\", \"public\").Item(0).Item(0).Lag(1)}} ON 0 FROM [Sales] WHERE ({R}.[North], {ME}.[Sales])"
    ));
    assert_eq!(names(&r, 0), ["Jan"]);
    assert_eq!(values(&r), ["10"]);
    // A calculated member as the difference of two tuples built that way.
    let r = probe(&format!(
        "WITH MEMBER {R}.[Gap] AS ({NAME_PREFIX}SubsetToSet({MO}, \"Open Months\", \"public\").Item(0).Item(0), {R}.[North]) - ({NAME_PREFIX}SubsetToSet({MO}, \"Open Months\", \"public\").Item(0).Item(0).Lag(1), {R}.[North]), SOLVE_ORDER=7 \
         MEMBER {MO}.[Blank] AS null, SOLVE_ORDER=6 \
         SELECT NON EMPTY({{{{{MO}.[Jan]}} * {{{R}.[North]}}, {{{MO}.[Blank]}} * {{{R}.[Gap]}}}}) DIMENSION PROPERTIES MEMBER_NAME ON 0 FROM [Sales] WHERE ({ME}.[Sales])"
    ));
    assert_eq!(names(&r, 0), ["Jan|North", "Blank|Gap"]);
    assert_eq!(values(&r), ["10", "-3"]);
}

/// A previous or next member that does not exist (before the first, after
/// the last) is left out of sets, and a tuple read for its value with one is
/// read as if it were left out; Lag and Lead stop at the level's first and
/// last member. (Q1 is alone on its level: its lag is itself.) As on the
/// reference server.
#[test]
fn missing_members_drop_out() {
    let (_d, db) = db();
    let probe = |q: &str| {
        let model = db.model();
        let query = mdx::parse_query(q).unwrap_or_else(|e| panic!("{q}: {e}"));
        mdx::execute(&model, &query, MdxOptions::default(), &AllowAll).unwrap_or_else(|e| panic!("{q}: {e}"))
    };
    let r =
        probe(&format!("SELECT {{{MO}.[Q1].Lag(1), {MO}.[Jan]}} ON 0 FROM [Sales] WHERE ({R}.[North], {ME}.[Sales])"));
    assert_eq!(names(&r, 0), ["Q1", "Jan"]);
    let r = probe(&format!(
        "SELECT {{{MO}.[Q1].PrevMember, {MO}.[Jan]}} ON 0 FROM [Sales] WHERE ({R}.[North], {ME}.[Sales])"
    ));
    assert_eq!(names(&r, 0), ["Jan"]);
    let r = probe(&format!("SELECT {{{MO}.[Q1].PrevMember}} * {{{R}.[North]}} ON 0 FROM [Sales] WHERE ({ME}.[Sales])"));
    // (An empty set: one tuple of no members.)
    assert_eq!(names(&r, 0), [""]);
    let r = probe(&format!(
        "WITH SET [before] AS {{{MO}.[Q1].PrevMember}} SET [region] AS {{{R}.[North]}} SELECT NON EMPTY({{{{[before] * [region]}}, {{{{{MO}.[Jan]}} * [region]}}}}) ON 0 FROM [Sales] WHERE ({ME}.[Sales])"
    ));
    assert_eq!(names(&r, 0), ["Jan|North"]);
    let r = probe(&format!(
        "WITH MEMBER {R}.[Gap] AS ({MO}.[Jan], {R}.[North]) - ({MO}.[Q1].Lag(1), {R}.[North]) SELECT {{{R}.[Gap]}} ON 0 FROM [Sales] WHERE ({ME}.[Sales])"
    ));
    // January's 10 less Q1's 17.
    assert_eq!(values(&r), ["-7"]);
    // A month before January read in a tuple: as if left out, January
    // itself at the month on the axis.
    let r = probe(&format!(
        "WITH MEMBER {R}.[Before] AS ({MO}.[Jan].PrevMember, {R}.[North]) SELECT {{{R}.[Before]}} ON 0, {{{MO}.[Jan], {MO}.[Feb]}} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"
    ));
    assert_eq!(values(&r), ["10", "7"]);
    let r = probe(&format!("SELECT {{{MO}.[Feb].Lead(1), {MO}.[Feb].NextMember, {MO}.[Q1].PrevMember, {MO}.[Q1].Parent, {MO}.[Feb]}} ON 0 FROM [Sales] WHERE ({R}.[North], {ME}.[Sales])"));
    assert_eq!(names(&r, 0), ["Feb", "Feb"]);
}

/// A consolidation made in the query is a calculated member that
/// aggregates a set (`UserDefinedRollup`, which only spelled that, is gone).
#[test]
fn rollups_defined_in_a_query() {
    let (_d, db) = db();
    let r = run(
        &db,
        &format!(
            "WITH MEMBER {R}.[Outside] AS Aggregate({{{R}.[South], {R}.[West]}}) \
             SELECT {{{MO}.[Jan],{MO}.[Q1]}} ON 0, {{{R}.[North], {R}.[Outside], {R}.[Total]}} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"
        ),
    );
    assert_eq!(names(&r, 1), ["North", "Outside", "Total"]);
    // South + West: Jan 5 + 0, Q1 5 + 1.
    assert_eq!(values(&r), ["10", "17", "5", "6", "15", "23"]);
    assert!(r.cells.at(2).calculated && !r.cells.at(0).calculated);
    // Over a set that depends on the data, and twice the same one.
    let r = run(
        &db,
        &format!(
            "WITH MEMBER {R}.[Big] AS Aggregate(FILTER({{{NAME_PREFIX}FILTERBYLEVEL({{{R}.Members}}, 0)}}, {ME}.[Sales] > 4)) \
             MEMBER {R}.[One] AS Aggregate({{{R}.[North]}}) \
             SELECT {{{R}.[Big], {R}.[One]}} ON 0 FROM [Sales] WHERE ({MO}.[Jan], {ME}.[Sales])"
        ),
    );
    assert_eq!(names(&r, 0), ["Big", "One"]);
    assert_eq!(values(&r), ["15", "10"]);
    // The function is not one any more.
    let bad = format!("SELECT {{USERDEFINEDROLLUP({{{R}.[North]}}, \"x\")}} ON 0 FROM [Sales]");
    let q = mdx::parse_query(&bad).unwrap();
    assert!(mdx::execute(&db.model(), &q, MdxOptions::default(), &AllowAll).is_err(), "{bad}");
}

/// Grids with calculated members read in blocks give what the interpreter
/// gives cell by cell: differences, ratios (and divisions by nothing),
/// conditions, constants, calculated members reading each other, tuples
/// that set other dimensions, rules and string cells beside them, with
/// and without NON EMPTY, and large zero-suppressed crossjoins. Shapes the
/// block path leaves to the interpreter are compared too.
#[test]
fn calculated_members_in_blocks_equal_the_interpreter() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("K", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (d, n) in [("A", 150usize), ("B", 150), ("C", 12)] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, "All", ElementType::Consolidated));
        for g in 0..3 {
            ops.push(add(d, &format!("{d}G{g}"), ElementType::Consolidated));
            ops.push(edge(d, "All", &format!("{d}G{g}"), 1.0));
        }
        for i in 0..n {
            ops.push(add(d, &format!("{d}{i}"), ElementType::Numeric));
            ops.push(edge(d, &format!("{d}G{}", i % 3), &format!("{d}{i}"), 1.0));
        }
    }
    ops.push(add("C", "Note", ElementType::String));
    ops.push(Op::CreateCube { name: "Plain".into(), dimensions: vec!["A".into(), "B".into(), "C".into()] });
    ops.push(Op::CreateCube { name: "Ruled".into(), dimensions: vec!["A".into(), "B".into(), "C".into()] });
    db.execute(ops).unwrap();
    // (Text and the totals of another measure given by rules too.)
    db.execute(vec![Op::SetRules {
        cube: "Ruled".into(),
        rules: Some("['C1'] = N: ['C0'] * 2;\n['Note'] = S: 'x';\n['C3'] = C: 5;\n".into()),
    }])
    .unwrap();
    let mut seed = 5u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    for cube in ["Plain", "Ruled"] {
        for _ in 0..900 {
            let (a, b, c) = (rnd(150), rnd(150), if cube == "Ruled" { rnd(2) * 2 } else { rnd(4) });
            db.write_cell(
                cube,
                &[format!("A{a}").as_str().into(), format!("B{b}").as_str().into(), format!("C{c}").as_str().into()],
                (rnd(9) + 1) as f64,
            )
            .unwrap();
        }
        // Cells that cancel out in a difference and in a total.
        db.write_cell(cube, &["A5".into(), "B7".into(), "C0".into()], 4.0).unwrap();
        db.write_cell(cube, &["A5".into(), "B7".into(), "C2".into()], 4.0).unwrap();
    }
    db.write_cell("Plain", &["A3".into(), "B3".into(), "Note".into()], "text").unwrap();
    let cm = "[C].[C]";
    let with = format!(
        "WITH MEMBER {cm}.[Diff] AS {cm}.[C0] - {cm}.[C2] \
         MEMBER {cm}.[Share] AS {cm}.[C0] / {cm}.[All], FORMAT_STRING = '0.0%' \
         MEMBER {cm}.[Flag] AS IIF({cm}.[C0] > {cm}.[C2] AND NOT ({cm}.[C1] = 3), 1, 0) \
         MEMBER {cm}.[Neg] AS -({cm}.[C0] * 2) \
         MEMBER {cm}.[Plus] AS {cm}.[C0] + 1          MEMBER {cm}.[Mag] AS ABS({cm}.[C2] - {cm}.[C0])          MEMBER {cm}.[Near] AS ROUND({cm}.[C0] / 3, 1) + ROUND({cm}.[C2] / 7)          MEMBER {cm}.[Whole] AS INT({cm}.[Diff] / 2) + SGN({cm}.[Diff]) + FIX({cm}.[Diff] / 3) + SQR({cm}.[C0])          MEMBER {cm}.[Has] AS IIF(ISEMPTY({cm}.[C1]), -1, {cm}.[C1])          MEMBER {cm}.[Or] AS COALESCEEMPTY({cm}.[C1], {cm}.[C2], 7) \
         MEMBER {cm}.[Twice] AS {cm}.[Diff] * 2 + {cm}.[Share] \
         MEMBER {cm}.[First] AS ({cm}.[C0], [B].[B].[B0]) + ({cm}.[Diff], [B].[B].[BG1]) \
         MEMBER {cm}.[Gone] AS {cm}.[C0] / {cm}.[C3] \
         MEMBER {cm}.[Here] AS {cm}.CurrentMember.Name \
         MEMBER {cm}.[Text] AS {cm}.[Note] \
         MEMBER [A].[A].[Both] AS [A].[A].[A0] + [A].[A].[A1]          MEMBER {cm}.[Before] AS ({cm}.[C0], [A].[A].CurrentMember.PrevMember)          MEMBER {cm}.[Some] AS SUM({{{cm}.[C0], {cm}.[C2], {cm}.[CG1]}}) 
         SET [As] AS {{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([A].[A])}}, 0)}} 
         MEMBER {cm}.[Place] AS RANK([A].[A].CurrentMember, [As], {cm}.[C0]) 
         MEMBER {cm}.[Pos] AS RANK([A].[A].CurrentMember, [As]) 
         MEMBER {cm}.[Part] AS {cm}.[C0] / SUM({{[A].[A].[AG0], [A].[A].[AG1], [A].[A].[AG2]}}, {cm}.[C0]) 
         MEMBER {cm}.[Top] AS MAX([As], {cm}.[C0]) + AVG([As], {cm}.[C2]) 
         MEMBER {cm}.[Best] AS TOPCOUNT([As], 3, {cm}.[C0]).ITEM(1).ITEM(0).Name 
         MEMBER {cm}.[Last] AS ORDER([As], {cm}.[C0], BASC).ITEM(0).ITEM(0).Name 
         MEMBER {cm}.[Left] AS COUNT(EXCEPT([As], {{[A].[A].CurrentMember}})) + COUNT(INTERSECT([As], {{[A].[A].CurrentMember, [A].[A].[A1]}})) "
    );
    let leaves = |d: &str| format!("{{{NAME_PREFIX}FILTERBYLEVEL({{{NAME_PREFIX}SUBSETALL([{d}].[{d}])}}, 0)}}");
    let all = |d: &str| format!("{{{NAME_PREFIX}SUBSETALL([{d}].[{d}])}}");
    let simple =
        format!("{cm}.[C0], {cm}.[CG0], {cm}.[Diff], {cm}.[Share], {cm}.[Flag], {cm}.[Neg], {cm}.[Twice], {cm}.[Gone], {cm}.[Mag], {cm}.[Near], {cm}.[Whole], {cm}.[Has], {cm}.[Or]");
    let queries = [
        format!("SELECT {{{simple}}} ON 0, {} ON 1 FROM [CUBE] WHERE ([B].[B].[All])", all("A")),
        format!("SELECT {{{simple}}} ON 0, NON EMPTY {} ON 1 FROM [CUBE] WHERE ([B].[B].[B7])", leaves("A")),
        format!("SELECT NON EMPTY {{{simple}}} ON 0, NON EMPTY {} ON 1 FROM [CUBE] WHERE ([B].[B].[B7])", leaves("A")),
        format!("SELECT {} ON 0, {{{cm}.[Diff], {cm}.[First], {cm}.[Plus]}} ON 1 FROM [CUBE] WHERE ([B].[B].[BG2])", all("A")),
        format!("SELECT {{{cm}.[Plus], {cm}.[C1]}} ON 0, NON EMPTY {} ON 1 FROM [CUBE] WHERE ([B].[B].[B7])", leaves("A")),
        format!("SELECT {{{cm}.[Note], {cm}.[Text], {cm}.[C1], {cm}.[Diff]}} ON 0, NON EMPTY {{[A].[A].[A3], [A].[A].[A4], [A].[A].[A5], [A].[A].[AG0], [A].[A].[All]}} ON 1 FROM [CUBE] WHERE ([B].[B].[B3])"),
        format!("SELECT {{CROSSJOIN({{[B].[B].[BG0], [B].[B].[B7]}}, {{{cm}.[C0], {cm}.[Diff], {cm}.[Flag]}})}} ON 0, {} ON 1 FROM [CUBE]", leaves("A")),
        // Large zero-suppressed crossjoins: the candidates come from the
        // cells the calculated members read.
        format!("SELECT {{{cm}.[C0], {cm}.[Diff], {cm}.[Share], {cm}.[Twice]}} ON 0, NON EMPTY {{CROSSJOIN({}, {})}} ON 1 FROM [CUBE]", all("A"), all("B")),
        format!("SELECT NON EMPTY {{{cm}.[C1], {cm}.[Diff], {cm}.[Gone]}} ON 0, NON EMPTY {{{} * {}}} ON 1 FROM [CUBE]", leaves("A"), leaves("B")),
        format!("SELECT {{{cm}.[Diff], {cm}.[C0], {cm}.[C1]}} ON 0, NON EMPTY {{{} * {}}} ON 1 FROM [CUBE]", leaves("B"), all("A")),
        // Left to the interpreter: a value over empty cells in a large
        // crossjoin, the current member, calculated members on two axes.
        format!("SELECT {{{cm}.[C0], {cm}.[Flag]}} ON 0, NON EMPTY {{CROSSJOIN({{[A].[A].[AG0].Children}}, {{[B].[B].[BG0].Children}})}} ON 1 FROM [CUBE]"),
        // Ranks (ties, members outside the set), a share of a sum and aggregates over a set.
        format!("SELECT {{{cm}.[Place], {cm}.[Pos], {cm}.[Part], {cm}.[Top], {cm}.[C0]}} ON 0, {} ON 1 FROM [CUBE] WHERE ([B].[B].[B7])", all("A")),
        format!("SELECT {{{cm}.[Place], {cm}.[Part]}} ON 0, {{CROSSJOIN({{[B].[B].[B3], [B].[B].[BG1]}}, {})}} ON 1 FROM [CUBE]", leaves("A")),
        // Zero suppression where rules give text and totals of other measures, and
        // where a rule gives this measure's totals (a constant: every row stays).
        format!("SELECT {{{cm}.[C0]}} ON 0, NON EMPTY {{{} * {}}} ON 1 FROM [CUBE]", leaves("A"), all("B")),
        format!("SELECT {{{cm}.[C3]}} ON 0, NON EMPTY {{{} * {{[B].[B].[BG0], [B].[B].[All]}}}} ON 1 FROM [CUBE]", leaves("A")),
        // Every row suppressed (nothing is written to C11): the rows' dimensions stay off the slicer.
        format!("SELECT {{{cm}.[C11]}} ON 0, NON EMPTY {{{} * {}}} ON 1 FROM [CUBE]", leaves("A"), leaves("B")),
        // Kept set results inside calculated members; filters on one hierarchy's members.
        format!("SELECT {{{cm}.[Best], {cm}.[Last], {cm}.[Left]}} ON 0, {} ON 1 FROM [CUBE] WHERE ([B].[B].[B3])", all("A")),
        format!("SELECT {{{cm}.[C0]}} ON 0, {{FILTER(CROSSJOIN({}, {{[B].[B].[BG0].Children}}), [A].[A].CurrentMember.Parent.Name = 'AG1' OR [A].[A].CurrentMember.Name = 'A4')}} ON 1 FROM [CUBE]", all("A")),
        format!("SELECT {{{cm}.[C0]}} ON 0, {{FILTER({}, LEN([A].[A].CurrentMember.Name) > 2)}} ON 1 FROM [CUBE] WHERE ([B].[B].[B7])", leaves("A")),
        format!("SELECT {{{cm}.[C0]}} ON 0, {{EXCEPT({}, {})}} ON 1 FROM [CUBE] WHERE ([B].[B].[B7])", all("A"), leaves("A")),
        // The non-empty set functions, over leaves, totals and a second set.
        format!("SELECT {{{cm}.[C0], {cm}.[C1]}} ON 0, {{NONEMPTYCROSSJOIN({}, {})}} ON 1 FROM [CUBE]", leaves("A"), leaves("B")),
        format!("SELECT {{{cm}.[C0]}} ON 0, {{NONEMPTY({} * {})}} ON 1 FROM [CUBE]", all("A"), all("B")),
        format!("SELECT {{{cm}.[C0]}} ON 0, {{NONEMPTY({} * {}, {{{cm}.[C2], {cm}.[Note]}})}} ON 1 FROM [CUBE]", leaves("A"), leaves("B")),
        format!("SELECT {{{cm}.[C0]}} ON 0, {{HEAD(NONEMPTY({} * {}), 7)}} ON 1 FROM [CUBE]", leaves("A"), leaves("B")),
        format!("SELECT {{NONEMPTY({{[A].[A].[AG1].Children}} * {{[B].[B].[BG0], [B].[B].[B4]}} * {{{cm}.[C0], {cm}.[Diff]}})}} ON 0 FROM [CUBE]"),
        format!("SELECT {{{cm}.[C0], {cm}.[Here], {cm}.[Diff]}} ON 0, {{[A].[A].[AG0].Children}} ON 1 FROM [CUBE] WHERE ([B].[B].[All])"),
        format!("SELECT {{{cm}.[C0], {cm}.[Diff]}} ON 0, {{[A].[A].[Both], [A].[A].[AG0].Children}} ON 1 FROM [CUBE] WHERE ([B].[B].[All])"),
        // The same kinds in grids whose tuples of elements are read as a
        // block beside them: on the first axis, on the second, on both,
        // among string cells, with a calculated member in a crossjoin.
        format!("SELECT {{{cm}.[C0], {cm}.[Before], {cm}.[CG0], {cm}.[Some], {cm}.[C1]}} ON 0, {} ON 1 FROM [CUBE] WHERE ([B].[B].[All])", all("A")),
        format!("SELECT {} ON 0, {{{cm}.[Some], {cm}.[C0], {cm}.[Before], {cm}.[C2]}} ON 1 FROM [CUBE] WHERE ([B].[B].[BG1])", leaves("A")),
        format!("SELECT {{{cm}.[Before], {cm}.[C0], {cm}.[Note], {cm}.[Text]}} ON 0, {{[A].[A].[A2], [A].[A].[Both], [A].[A].[A3], [A].[A].[AG0], [A].[A].[All]}} ON 1 FROM [CUBE] WHERE ([B].[B].[B3])"),
        format!("SELECT {{CROSSJOIN({{[B].[B].[BG0], [B].[B].[B7]}}, {{{cm}.[C0], {cm}.[Some], {cm}.[Here]}})}} ON 0, {{[A].[A].[Both], [A].[A].[AG1].Children}} ON 1 FROM [CUBE]"),
    ];
    let opts = MdxOptions::default();
    for cube in ["Plain", "Ruled"] {
        for q in &queries {
            let q = format!("{with}{}", q.replace("[CUBE]", &format!("[{cube}]")));
            let parsed = mdx::parse_query(&q).unwrap();
            let blocks = mdx::execute(&db.model(), &parsed, opts, &AllowAll).unwrap();
            let one_by_one =
                mdx::execute(&db.model(), &parsed, MdxOptions { cell_by_cell: true, ..opts }, &AllowAll).unwrap();
            let names = |r: &mdx::CellsetResult| -> Vec<Vec<Vec<String>>> {
                r.axes
                    .iter()
                    .map(|a| a.tuples.iter().map(|t| t.iter().map(|m| m.name.to_string()).collect()).collect())
                    .collect()
            };
            assert_eq!(names(&blocks), names(&one_by_one), "{cube}: {q}");
            assert_eq!(blocks.cells.len(), one_by_one.cells.len(), "{cube}: {q}");
            for (i, (b, o)) in blocks.cells.iter().zip(&one_by_one.cells).enumerate() {
                let all = |c: &mdx::CellResult| {
                    (
                        c.value.clone(),
                        c.is_null,
                        c.calculated,
                        c.consolidated,
                        c.rule_derived,
                        c.format_string.to_string(),
                        c.coords.as_ref().map(|x| x.to_vec()),
                    )
                };
                assert_eq!(all(&b), all(&o), "{cube}: cell {i} of {q}");
            }
            assert!(!blocks.cells.is_empty() || q.contains("[C11]"), "{cube}: {q}");
        }
    }
}

/// The members of a level in an uneven hierarchy are in the hierarchy's
/// order (a leaf beside the consolidations of its region, made last, comes
/// after them in its region, not after every other region), and a tuple
/// read for its value with a member that does not exist (the previous
/// member of a level's first) reads the cell at the current member there,
/// as the reference server does. Checked against values worked out here,
/// through the interpreter and the block paths.
#[test]
fn previous_members_follow_the_hierarchy_and_a_missing_member_is_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("P", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "Vane".into() }, add("Vane", "Total", ElementType::Consolidated)];
    for (region, country, leaves) in [("RegA", "CtyA", vec!["l1", "l2"]), ("RegB", "CtyB", vec!["l3"])] {
        ops.push(add("Vane", region, ElementType::Consolidated));
        ops.push(edge("Vane", "Total", region, 1.0));
        ops.push(add("Vane", country, ElementType::Consolidated));
        ops.push(edge("Vane", region, country, 1.0));
        for l in leaves {
            ops.push(add("Vane", l, ElementType::Numeric));
            ops.push(edge("Vane", country, l, 1.0));
        }
    }
    // The leaves beside the countries, made last.
    for (region, elim) in [("RegA", "ElimA"), ("RegB", "ElimB")] {
        ops.push(add("Vane", elim, ElementType::Numeric));
        ops.push(edge("Vane", region, elim, 1.0));
    }
    ops.push(Op::CreateDimension { name: "Fig".into() });
    ops.push(add("Fig", "v", ElementType::Numeric));
    ops.push(Op::CreateCube { name: "Wharf".into(), dimensions: vec!["Vane".into(), "Fig".into()] });
    db.execute(ops).unwrap();
    for (e, v) in [("l1", 1.0), ("l2", 2.0), ("l3", 4.0), ("ElimA", 8.0), ("ElimB", 16.0)] {
        db.write_cell("Wharf", &[e.into(), "v".into()], v).unwrap();
    }
    let q = mdx::parse_query(
        "WITH MEMBER [Fig].[Fig].[Prev] AS ([Fig].[Fig].[v], [Vane].[Vane].CurrentMember.PrevMember) \
         MEMBER [Fig].[Fig].[Lagged] AS ([Fig].[Fig].[v], [Vane].[Vane].CurrentMember.Lag(1)) \
         SELECT {[Fig].[Fig].[v], [Fig].[Fig].[Prev], [Fig].[Fig].[Lagged]} ON 0, \
         {[Vane].[Vane].[CtyA], [Vane].[Vane].[ElimA], [Vane].[Vane].[CtyB], [Vane].[Vane].[ElimB], [Vane].[Vane].[l1], [Vane].[Vane].[l2], [Vane].[Vane].[l3]} ON 1 FROM [Wharf]",
    )
    .unwrap();
    // Level 2 in the hierarchy's order: CtyA, ElimA, CtyB, ElimB; level 3: l1, l2, l3.
    // The first of a level has no previous member: its own cell.
    let expected = [
        [3.0, 3.0, 3.0],
        [8.0, 3.0, 3.0],
        [4.0, 8.0, 8.0],
        [16.0, 4.0, 4.0],
        [1.0, 1.0, 1.0],
        [2.0, 1.0, 1.0],
        [4.0, 2.0, 2.0],
    ];
    for opts in [MdxOptions::default(), MdxOptions { cell_by_cell: true, ..MdxOptions::default() }] {
        let r = mdx::execute(&db.model(), &q, opts, &AllowAll).unwrap();
        let got: Vec<f64> = r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).collect();
        let want: Vec<f64> = expected.iter().flatten().copied().collect();
        assert_eq!(got, want, "cell by cell: {}", opts.cell_by_cell);
    }
}

/// An element under two parents is, as a member standing alone, its first
/// occurrence walking the hierarchy depth first (here under its region,
/// though a later root lists it first among its parents): named by that
/// parent, at that depth, and its previous member is the one before it
/// there. As on the reference server.
#[test]
fn a_member_under_two_parents_is_its_first_occurrence() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Q", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let ops = vec![
        Op::CreateDimension { name: "Kite".into() },
        add("Kite", "Total", ElementType::Consolidated),
        add("Kite", "Launch", ElementType::Consolidated),
        add("Kite", "CtyA", ElementType::Consolidated),
        add("Kite", "a1", ElementType::Numeric),
        add("Kite", "a2", ElementType::Numeric),
        // The later root takes a2 first, so it heads a2's parents.
        edge("Kite", "Launch", "a2", 1.0),
        edge("Kite", "Total", "CtyA", 1.0),
        edge("Kite", "CtyA", "a1", 1.0),
        edge("Kite", "CtyA", "a2", 1.0),
        Op::CreateDimension { name: "Fig".into() },
        add("Fig", "v", ElementType::Numeric),
        Op::CreateCube { name: "Wharf".into(), dimensions: vec!["Kite".into(), "Fig".into()] },
    ];
    db.execute(ops).unwrap();
    db.write_cell("Wharf", &["a1".into(), "v".into()], 1.0).unwrap();
    db.write_cell("Wharf", &["a2".into(), "v".into()], 2.0).unwrap();
    let q = mdx::parse_query(concat!(
        "WITH MEMBER [Fig].[Fig].[Prev] AS ([Fig].[Fig].[v], [Kite].[Kite].CurrentMember.PrevMember) \
         SELECT {[Fig].[Fig].[v], [Fig].[Fig].[Prev]} ON 0, {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([Kite].[Kite])}, 0)} ON 1 FROM [Wharf]"
    ))
    .unwrap();
    for opts in [MdxOptions::default(), MdxOptions { cell_by_cell: true, ..MdxOptions::default() }] {
        let r = mdx::execute(&db.model(), &q, opts, &AllowAll).unwrap();
        let rows: Vec<String> = r.axes[1].tuples.iter().map(|t| t[0].unique_name.to_string()).collect();
        // (a1 occurs once; a2 is named by the parent of the occurrence it is.)
        assert_eq!(rows, ["[Kite].[Kite].[a1]", "[Kite].[Kite].[CtyA^a2]"], "cell by cell: {}", opts.cell_by_cell);
        let got: Vec<f64> = r.cells.iter().map(|c| c.value.as_number().unwrap_or(0.0)).collect();
        // a1 is the first at its depth (its own cell); a2's previous is a1.
        assert_eq!(got, [1.0, 1.0, 2.0, 1.0], "cell by cell: {}", opts.cell_by_cell);
    }
}

/// An axis whose set is empty (the children of a leaf) is one tuple of no
/// members, as on the reference server: the cells are read at the context
/// there; its own NON EMPTY leaves it; NON EMPTY on the other axis drops
/// what is empty, and when nothing is left the empty axis goes too. A
/// calculated member with a value stays under NON EMPTY (the reference
/// server drops calculated members there: a fault not copied).
#[test]
fn an_empty_axis_is_one_empty_tuple() {
    let (_d, db) = db();
    let empty = format!("{{{R}.[North].Children}}");
    for opts in [MdxOptions::default(), MdxOptions { cell_by_cell: true, ..MdxOptions::default() }] {
        let go = |q: &str| {
            let parsed = mdx::parse_query(q).unwrap();
            mdx::execute(&db.model(), &parsed, opts, &AllowAll).unwrap()
        };
        // Read at the default region (Total): January 15, February 8.
        let r = go(&format!("SELECT {{{MO}.[Jan], {MO}.[Feb]}} ON 0, {empty} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"));
        assert_eq!(names(&r, 1), [""]);
        assert_eq!(values(&r), ["15", "8"]);
        // Units: January 2, February nothing.
        let r = go(&format!(
            "SELECT NON EMPTY {{{MO}.[Jan], {MO}.[Feb]}} ON 0, {empty} ON 1 FROM [Sales] WHERE ({ME}.[Units])"
        ));
        assert_eq!(
            (names(&r, 0), names(&r, 1), values(&r)),
            (vec!["Jan".to_string()], vec![String::new()], vec!["2".to_string()])
        );
        let r = go(&format!("SELECT NON EMPTY {{{MO}.[Feb]}} ON 0, {empty} ON 1 FROM [Sales] WHERE ({ME}.[Units])"));
        assert!(names(&r, 0).is_empty() && names(&r, 1).is_empty() && r.cells.is_empty(), "all suppressed");
        let r = go(&format!("SELECT {{{MO}.[Feb]}} ON 0, NON EMPTY {empty} ON 1 FROM [Sales] WHERE ({ME}.[Units])"));
        assert_eq!(names(&r, 1), [""]);
        assert_eq!(r.cells.len(), 1);
        let r = go(&format!(
            "WITH MEMBER {MO}.[Twice] AS {MO}.[Jan] * 2 MEMBER {MO}.[Nought] AS 0 \
             SELECT NON EMPTY {{{MO}.[Feb], {MO}.[Twice], {MO}.[Nought]}} ON 0, {empty} ON 1 FROM [Sales] WHERE ({ME}.[Units])"
        ));
        assert_eq!(names(&r, 0), ["Twice"], "cell by cell: {}", opts.cell_by_cell);
        assert_eq!(values(&r), ["4"]);
        // Both axes empty: one cell.
        let r = go(&format!("SELECT {empty} ON 0, {empty} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"));
        assert_eq!(values(&r), ["23"]);
        // A set written empty is no tuples and no cells.
        let r = go(&format!("SELECT {{}} ON 0, {{{MO}.[Jan]}} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"));
        assert!(names(&r, 0).is_empty() && r.cells.is_empty());
        let r = go(&format!("SELECT {{{MO}.[Jan]}} ON 0, {{{{}}}} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"));
        assert!(names(&r, 1).is_empty() && r.cells.is_empty());
        // Empty without a missing member (descendants of a leaf, a filter
        // nothing passes): no tuples. With one (the parent of the root, an
        // item past the end, a filter of a leaf's children): one.
        for (set, tuples) in [
            (format!("{{Descendants({R}.[North], 1)}}"), 0),
            (format!("{{Filter({{{R}.[North], {R}.[South]}}, 1 = 0)}}"), 0),
            ("{StrToSet(\"{}\")}".to_string(), 0),
            (format!("{{{R}.[Total].Parent}}"), 1),
            (format!("{{{R}.[Total].Children.Item(99)}}"), 1),
            (format!("{{Filter({R}.[North].Children, 1 = 1)}}"), 1),
            (format!("{{Head({R}.[North].FirstChild, 3)}}"), 1),
        ] {
            let r = go(&format!("SELECT {{{MO}.[Jan]}} ON 0, {set} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"));
            assert_eq!((names(&r, 1).len(), r.cells.len()), (tuples, tuples), "{set}");
        }
    }
}

/// `compat::MEMBER` gives the member at an index of a member or a tuple; an
/// axis marked `compat::IGNORE_BAD_TUPLES` leaves out the tuples that name
/// members that do not exist (unmarked, the query fails), as on the
/// reference server.
#[test]
fn member_at_index_and_ignore_bad_tuples() {
    let (_d, db) = db();
    let r = run(&db, &format!("SELECT {{{NAME_PREFIX}Member({R}.[North], 0)}} ON 0, {{{NAME_PREFIX}Member(({R}.[South], {MO}.[Jan]), 1)}} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"));
    assert_eq!((names(&r, 0), names(&r, 1)), (vec!["North".to_string()], vec!["Jan".to_string()]));
    // (Members of different hierarchies are no set: refused, as on the
    // reference server, "Tuple has incorrect dimensionality for its set".)
    let mixed = mdx::parse_query(&format!("SELECT {{{R}.[North], {MO}.[Jan]}} ON 0 FROM [Sales]")).unwrap();
    let refused = mdx::execute(&db.model(), &mixed, MdxOptions::default(), &AllowAll).unwrap_err().to_string();
    assert!(refused.contains("incorrect dimensionality"), "{refused}");
    // (A set expression by itself too: laid out by its first tuple, the
    // others ran past their end.)
    let refused = mdx::execute_set(
        &db.model(),
        &format!("{{{R}.[North], ({R}.[South], {MO}.[Jan])}}"),
        MdxOptions::default(),
        &AllowAll,
    );
    assert!(refused.unwrap_err().to_string().contains("incorrect dimensionality"));
    // The tuples of an axis put together again from their members, as
    // another node's result is: a member that repeats is held once.
    let r = run(
        &db,
        &format!("SELECT {{{R}.Members}} * {{{MO}.[Jan], {MO}.[Feb]}} ON 0 FROM [Sales] WHERE ({ME}.[Sales])"),
    );
    let sent: Vec<Vec<_>> = r.axes[0]
        .tuples
        .iter()
        .map(|t| t.iter().map(|m| (m.member.clone(), m.display_info, m.display_info_above)).collect())
        .collect();
    let again = mdx::Tuples::from_members(sent);
    let shown = |t: &mdx::Tuples| -> Vec<String> {
        t.iter()
            .flat_map(|t| {
                t.iter()
                    .map(|m| format!("{} {} {}", m.unique_name, m.display_info, m.display_info_above))
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    assert_eq!(shown(&again), shown(&r.axes[0].tuples));
    assert_eq!((again.len(), again.members().len()), (r.axes[0].tuples.len(), r.axes[0].tuples.members().len()));
    assert!(again.members().len() < again.len() * 2);
    assert_eq!(shown(&again.head(3)), shown(&again)[..6]);
    assert!(again.get(again.len()).is_none());
    let r = run(&db, &format!("SELECT {NAME_PREFIX}IGNORE_BADTUPLES {{{R}.[North], {R}.[Nowhere], {R}.[South]}} ON 0 FROM [Sales] WHERE ({MO}.[Jan], {ME}.[Sales])"));
    assert_eq!(names(&r, 0), ["North", "South"]);
    let r = run(&db, &format!("SELECT NON EMPTY {NAME_PREFIX}Ignore_BadTuples {{({R}.[North], {MO}.[Jan]), ({R}.[Nowhere], {MO}.[Jan])}} ON 0 FROM [Sales] WHERE ({ME}.[Sales])"));
    assert_eq!(names(&r, 0), ["North|Jan"]);
    let model = db.model();
    let q = mdx::parse_query(&format!("SELECT {{{R}.[North], {R}.[Nowhere]}} ON 0 FROM [Sales]")).unwrap();
    assert!(mdx::execute(&model, &q, MdxOptions::default(), &AllowAll).is_err());
}

/// With `UNDEFVALS` a zero a rule gives is a value (not an empty cell);
/// without it, empty, as on the reference server.
#[test]
fn undefvals_makes_rule_zeros_values() {
    let (_d, db) = db();
    let q = format!("SELECT {{{R}.[North], {R}.[South]}} ON 0 FROM [Sales] WHERE ({MO}.[Jan], {ME}.[Units])");
    db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: Some("['Units'] = N: ['Sales'] * 0;".into()) }])
        .unwrap();
    assert_eq!(values(&run(&db, &q)), ["null", "null"]);
    db.execute(vec![Op::SetRules {
        cube: "Sales".into(),
        rules: Some("UNDEFVALS;\n['Units'] = N: ['Sales'] * 0;".into()),
    }])
    .unwrap();
    assert_eq!(values(&run(&db, &q)), ["0", "0"]);
}

/// A cell's format comes from its members' `Format` attribute: the column
/// axis's first, then the rows', then the slicer's (a `b:` prefix dropped),
/// as on the reference server.
#[test]
fn element_formats_give_cell_formats() {
    let (_d, db) = db();
    let set = |dim: &str, el: &str, v: &str| Op::SetAttribute {
        dimension: dim.into(),
        hierarchy: String::new(),
        element: el.into(),
        attribute: "Format".into(),
        value: Some(saltydb_core::dimension::AttrValue::Text(v.into())),
    };
    db.execute(vec![
        Op::AddAttribute {
            dimension: "Measure".into(),
            name: "Format".into(),
            kind: saltydb_core::dimension::AttributeKind::String,
        },
        Op::AddAttribute {
            dimension: "Region".into(),
            name: "Format".into(),
            kind: saltydb_core::dimension::AttributeKind::String,
        },
        set("Measure", "Sales", "#,##0.000"),
        set("Measure", "Units", "b:0.0%"),
        set("Region", "North", "0"),
    ])
    .unwrap();
    let formats = |q: &str| run(&db, q).cells.iter().map(|c| c.format_string.to_string()).collect::<Vec<_>>();
    assert_eq!(
        formats(&format!("SELECT {{{ME}.[Sales], {ME}.[Units]}} ON 0, {{{R}.[North], {R}.[South]}} ON 1 FROM [Sales] WHERE ({MO}.[Jan])")),
        ["#,##0.000", "0.0%", "#,##0.000", "0.0%"]
    );
    assert_eq!(
        formats(&format!(
            "SELECT {{{R}.[North], {R}.[South]}} ON 0, {{{ME}.[Sales]}} ON 1 FROM [Sales] WHERE ({MO}.[Jan])"
        )),
        ["0", "#,##0.000"]
    );
    assert_eq!(
        formats(&format!("SELECT {{{MO}.[Jan]}} ON 0 FROM [Sales] WHERE ({R}.[South], {ME}.[Units])")),
        ["0.0%"]
    );
}

/// Of two calculated members of equal solve order a cell names, the one of
/// the cube's earlier dimension is worked out last (it decides the cell),
/// whichever is defined first and whichever axis either is on, as on the
/// reference server; a higher solve order still decides first.
#[test]
fn equal_solve_orders_go_to_the_earlier_dimension() {
    let (_d, db) = db();
    db.write_cell("Sales", &["South".into(), "Feb".into(), "Sales".into()], 4.0).unwrap();
    let gap = format!("MEMBER {R}.[Gap] AS {R}.[North] - {R}.[South]");
    let ratio = format!("MEMBER {MO}.[Ratio] AS {MO}.[Jan] / {MO}.[Feb]");
    // Region is the cube's first dimension: (Gap, Ratio) = Ratio at North
    // less Ratio at South = 10/7 - 5/4, not (10-5)/(7-4).
    let region_last = 10.0 / 7.0 - 5.0 / 4.0;
    for (first, second, rows, cols) in [
        (&gap, &ratio, format!("{R}.[Gap]"), format!("{MO}.[Ratio]")),
        (&ratio, &gap, format!("{R}.[Gap]"), format!("{MO}.[Ratio]")),
        (&gap, &ratio, format!("{MO}.[Ratio]"), format!("{R}.[Gap]")),
    ] {
        let r = run(
            &db,
            &format!("WITH {first} {second} SELECT {{{cols}}} ON 0, {{{rows}}} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"),
        );
        let CellValue::Number(n) = r.cells.at(0).value else { panic!("{:?}", values(&r)) };
        assert!((n - region_last).abs() < 1e-12, "{first} {second}: {n}");
    }
    let r = run(
        &db,
        &format!(
            "WITH {gap} {ratio}, SOLVE_ORDER = 1 SELECT {{{MO}.[Ratio]}} ON 0, {{{R}.[Gap]}} ON 1 FROM [Sales] WHERE ({ME}.[Sales])"
        ),
    );
    assert_eq!(values(&r), [format!("{}", 5.0 / 3.0)]);
}

/// MDX's scalar functions given extreme arguments answer or fail the query,
/// never panic (one query must not end the server; architecture A2), and
/// make no text larger than a cell holds.
#[test]
fn extreme_scalar_arguments_do_not_panic() {
    let (_d, db) = db();
    let model = db.model();
    let exprs = [
        "Left(\"abc\", 1e30)",
        "Left(\"abc\", -1e30)",
        "Right(\"abc\", 1e30)",
        "Right(\"abc\", -5)",
        "Mid(\"abc\", 2, 1e30)",
        "Mid(\"abc\", -1e30, 2)",
        "Mid(\"abc\", 1e30, 1e30)",
        "Mid(\"\", 0, 0)",
        "InStr(1e30, \"abc\", \"b\")",
        "InStr(-5, \"abc\", \"b\")",
        "InStr(\"abc\", \"\")",
        "Len(\"é漢\")",
        "UCase(\"é\")",
        "Space(1e15)",
        "String(1e15, \"x\")",
        "Format(1e300, \"0.00\")",
        "Format(1e-300, \"#,##0.000000\")",
        "Format(-1e300, \"0.0%\")",
        "Round(1e300, 1e9)",
        "Round(2.5, -1e9)",
        "StrToValue(\"1e400\")",
        "StrToValue(\"x\")",
        "Power(10, 1e10)",
        "Power(-8, 0.5)",
        "Int(1e300)",
        "Abs(-1e300)",
        "Log10(-1)",
        "Sqrt(-1)",
        "Exp(1e300)",
        "1e300 * 1e300",
        "1 / 0",
        "0 / 0",
        "Str(1e300)",
        "CStr(1e300)",
        "Val(\"1e999\")",
    ];
    for e in exprs {
        let q = format!(
            "WITH MEMBER {ME}.[X] AS {e} SELECT {{{ME}.[X]}} ON 0 FROM [Sales] WHERE ({R}.[North], {MO}.[Jan])"
        );
        let Ok(query) = mdx::parse_query(&q) else { continue };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            mdx::execute(&model, &query, MdxOptions::default(), &AllowAll)
        }));
        match r {
            Err(_) => panic!("{e} panicked"),
            Ok(Ok(cs)) => {
                if let CellValue::String(s) = &cs.cells.at(0).value {
                    assert!(s.len() <= 1 << 20, "{e} made {} bytes", s.len());
                }
            }
            Ok(Err(_)) => {}
        }
    }
}
