//! Attribute cubes: read by rules of other cubes, and with rules of their own.

use saltydb_core::name_prefix;

use saltydb_core::config::SyncMode;
use saltydb_core::dimension::AttributeKind;
use saltydb_core::mdx::{AllowAll, MdxOptions};
use saltydb_core::view::{View, ViewKind};
use saltydb_core::{CellValue, CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Error, Op};

fn open(dir: &std::path::Path) -> std::sync::Arc<Database> {
    let mut c = DatabaseConfig::in_dir("Attributes", dir);
    c.storage.sync_mode = SyncMode::Never;
    Database::open(c).unwrap()
}

fn add(dim: &str, name: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: dim.into(), hierarchy: String::new(), name: name.into(), element_type: t }
}

fn edge(dim: &str, p: &str, c: &str) -> Op {
    Op::AddEdge { dimension: dim.into(), hierarchy: String::new(), parent: p.into(), child: c.into(), weight: 1.0 }
}

fn attribute(name: &str, kind: AttributeKind) -> Op {
    Op::AddAttribute { dimension: "Place".into(), name: name.into(), kind }
}

/// Place (a, b, c under All; Code, Size, Label), Measure (Units, Amount,
/// Note), cube Stock.
fn build(db: &Database) {
    let mut ops = vec![
        Op::CreateDimension { name: "Place".into() },
        Op::CreateDimension { name: "Measure".into() },
        add("Place", "All", ElementType::Consolidated),
    ];
    for e in ["a", "b", "c"] {
        ops.push(add("Place", e, ElementType::Numeric));
        ops.push(edge("Place", "All", e));
    }
    ops.push(add("Measure", "Units", ElementType::Numeric));
    ops.push(add("Measure", "Amount", ElementType::Numeric));
    ops.push(add("Measure", "Note", ElementType::String));
    ops.push(Op::CreateCube { name: "Stock".into(), dimensions: vec!["Place".into(), "Measure".into()] });
    ops.push(attribute("Code", AttributeKind::String));
    ops.push(attribute("Size", AttributeKind::Numeric));
    ops.push(attribute("Label", AttributeKind::Alias));
    db.execute(ops).unwrap();
}

const ATTRIBUTES: &str = "}ElementAttributes_Place";

fn write(db: &Database, cube: &str, at: [&str; 2], v: impl Into<CellValue>) {
    let model = db.model();
    let coords = model.resolve(model.cube(cube).unwrap(), &[at[0].into(), at[1].into()]).unwrap();
    db.execute(vec![Op::WriteCells { cube: cube.into(), cells: vec![CellWrite { coords, value: v.into() }] }]).unwrap();
}

fn rules(db: &Database, cube: &str, text: &str) {
    db.execute(vec![Op::SetRules { cube: cube.into(), rules: Some(text.into()) }]).unwrap();
}

fn cell(db: &Database, cube: &str, e: &str, m: &str) -> CellValue {
    db.read_cell(cube, &[ElementSpec::new(e), ElementSpec::new(m)]).unwrap()
}

fn num(db: &Database, e: &str) -> f64 {
    cell(db, "Stock", e, "Amount").as_number().unwrap()
}

fn mdx(db: &Database, q: &str) -> Vec<String> {
    let query = saltydb_core::mdx::parse_query(q).unwrap();
    let r = saltydb_core::mdx::execute(&db.model(), &query, MdxOptions::default(), &AllowAll).unwrap();
    r.cells
        .iter()
        .map(|c| match &c.value {
            _ if c.is_null => "null".to_string(),
            CellValue::Number(n) => format!("{n}"),
            CellValue::String(s) => format!("'{s}'"),
        })
        .collect()
}

/// The places a set holds.
fn set(db: &Database, set: &str) -> Vec<String> {
    let q = format!("SELECT {{{set}}} ON 0 FROM [Stock]");
    let query = saltydb_core::mdx::parse_query(&q).unwrap();
    let r = saltydb_core::mdx::execute(&db.model(), &query, MdxOptions::default(), &AllowAll).unwrap();
    r.axes[0].tuples.iter().map(|t| t.iter().next().unwrap().name.to_string()).collect()
}

#[test]
fn a_constant_attribute_read_as_a_cell_is_in_the_totals_and_not_stale() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    build(&db);
    write(&db, ATTRIBUTES, ["a", "Size"], 3.0);
    write(&db, "Stock", ["a", "Units"], 20.0);
    write(&db, "Stock", ["b", "Units"], 30.0);
    for rule in [
        "DB('}ElementAttributes_Place', 'a', 'Size')",
        "DB('}ElementAttributes_Place', 'a', 'Si' | 'ze')",
        "ATTRN('Place', 'a', 'Size')",
        "ELEMENTATTRN('Place', 'Place', 'a', 'Size')",
    ] {
        rules(&db, "Stock", &format!("['Amount'] = N: {rule};"));
        for size in [3.0, 4.0, 0.0, 3.0] {
            write(&db, ATTRIBUTES, ["a", "Size"], size);
            assert_eq!((num(&db, "b"), num(&db, "All")), (size, 3.0 * size), "{rule}");
        }
        // As a factor, in a condition and in a sum.
        rules(&db, "Stock", &format!("['Amount'] = N: ['Units'] * {rule} + IF({rule} > 3, 100, 0);"));
        for (size, all) in [(3.0, 150.0), (4.0, 500.0)] {
            write(&db, ATTRIBUTES, ["a", "Size"], size);
            assert_eq!(num(&db, "All"), all, "{rule}");
        }
    }
}

#[test]
fn a_total_of_figures_over_other_cells_follows_them() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    build(&db);
    write(&db, "Stock", ["a", "Units"], 10.0);
    rules(&db, "Stock", "['Amount'] = N: ConsolidatedMax(0, 'Stock', 'All', 'Units');");
    assert_eq!((num(&db, "b"), num(&db, "All")), (10.0, 30.0));
    for v in [20.0, 5.0] {
        write(&db, "Stock", ["a", "Units"], v);
        assert_eq!((num(&db, "b"), num(&db, "All")), (v, 3.0 * v));
    }
}

#[test]
fn rules_give_attributes_as_text_wherever_they_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    build(&db);
    write(&db, ATTRIBUTES, ["a", "Code"], "AA");
    write(&db, ATTRIBUTES, ["a", "Size"], 3.0);
    write(&db, ATTRIBUTES, ["b", "Size"], 4.0);
    write(&db, "Stock", ["a", "Units"], 10.0);
    write(&db, "Stock", ["b", "Units"], 20.0);
    rules(
        &db,
        "Stock",
        "['Amount'] = N: ATTRN('Place', !Place, 'Size') * ['Units'];
         ['Note'] = S: ATTRS('Place', !Place, 'Code') | '/' | DB('}ElementAttributes_Place', !Place, 'Code');",
    );
    let grid = |db: &Database| {
        mdx(
            db,
            "SELECT {[}ElementAttributes_Place].[}ElementAttributes_Place].[Code],
                     [}ElementAttributes_Place].[}ElementAttributes_Place].[Size]} ON 0,
             {[Place].[Place].[a],[Place].[Place].[b],[Place].[Place].[All]} ON 1 FROM [}ElementAttributes_Place]",
        )
        .join(" ")
    };
    let amounts = |db: &Database| (num(db, "a"), num(db, "b"), num(db, "All"));
    let note = |e: &str| cell(&db, "Stock", e, "Note");
    assert_eq!(amounts(&db), (30.0, 80.0, 110.0));
    // Statements for numbers do not hold the cells, whatever the attribute.
    for text in ["['Size'] = 7;", "['Size'] = N: 7;", "['Size'] = C: 7;", "['Code'] = 'x';"] {
        rules(&db, ATTRIBUTES, text);
        assert_eq!(amounts(&db), (30.0, 80.0, 110.0), "{text}");
        assert_eq!(note("a"), CellValue::from("AA/AA"), "{text}");
    }
    // Text: of leaves and consolidations, a number for a numeric attribute.
    rules(
        &db,
        ATTRIBUTES,
        "['Size'] = S: '7';\n['All','Code'] = S: 'total of ' | ['a','Code'];\n['Code'] = S: 'x' | !Place;",
    );
    assert_eq!(grid(&db), "'xa' 7 'xb' 7 'total of xa' 7");
    assert_eq!(amounts(&db), (70.0, 140.0, 210.0));
    assert_eq!(note("b"), CellValue::from("xb/xb"));
    assert_eq!(
        mdx(
            &db,
            "WITH MEMBER [Measure].[Measure].[p] AS [Place].[Place].CurrentMember.Properties(\"Code\")
                  MEMBER [Measure].[Measure].[q] AS [Place].[Place].CurrentMember.Properties(\"Size\", TYPED)
             SELECT {[Measure].[Measure].[p],[Measure].[Measure].[q]} ON 0, {[Place].[Place].[b]} ON 1 FROM [Stock]"
        ),
        ["'xb'", "7"]
    );
    assert_eq!(
        set(&db, "Filter([Place].[Place].Members, [Place].[Place].CurrentMember.Properties(\"Code\") = \"xb\")"),
        ["b"]
    );
    assert_eq!(
        set(
            &db,
            concat!(
                name_prefix!(),
                "FilterByPattern(",
                name_prefix!(),
                "SubsetAll([Place].[Place]), \"x*\", \"Code\")"
            )
        ),
        ["a", "b", "c"]
    );
    // What is no number is none.
    rules(&db, ATTRIBUTES, "['Size'] = S: 'x';");
    assert_eq!(amounts(&db), (0.0, 0.0, 0.0));
    // The stored value where a statement leaves it, the first that holds the cell.
    rules(&db, ATTRIBUTES, "['a','Size'] = S: STET;\n['Size'] = S: STR(DB('Stock', !Place, 'Units'), 4, 0);");
    assert_eq!(amounts(&db), (30.0, 400.0, 430.0));
    // ... and what it depends on is followed.
    write(&db, "Stock", ["b", "Units"], 5.0);
    assert_eq!(amounts(&db), (30.0, 25.0, 55.0));
    write(&db, ATTRIBUTES, ["a", "Size"], 6.0);
    assert_eq!(amounts(&db), (60.0, 25.0, 85.0));
    // A dimension or an attribute that is computed.
    rules(&db, "Stock", "['Amount'] = N: ATTRN('Pl' | 'ace', !Place, 'Size');");
    assert_eq!(amounts(&db), (6.0, 5.0, 11.0));
    write(&db, "Stock", ["b", "Units"], 9.0);
    assert_eq!(amounts(&db), (6.0, 9.0, 15.0));
    rules(&db, "Stock", "['Amount'] = N: DB('}ElementAttributes_Place', !Place, 'Si' | 'ze');");
    assert_eq!(amounts(&db), (6.0, 9.0, 15.0));
    write(&db, "Stock", ["b", "Units"], 8.0);
    assert_eq!(amounts(&db), (6.0, 8.0, 14.0));
    // Through another cube's rules.
    db.execute(vec![Op::CreateCube { name: "Second".into(), dimensions: vec!["Place".into(), "Measure".into()] }])
        .unwrap();
    rules(&db, "Second", "['Amount'] = N: DB('Stock', !Place, 'Amount') * 2;");
    assert_eq!(cell(&db, "Second", "All", "Amount"), CellValue::from(28.0));
    write(&db, "Stock", ["b", "Units"], 1.0);
    assert_eq!(cell(&db, "Second", "All", "Amount"), CellValue::from(14.0));
    rules(&db, ATTRIBUTES, "");
    assert_eq!(amounts(&db), (6.0, 4.0, 10.0));
    assert_eq!(cell(&db, "Second", "All", "Amount"), CellValue::from(20.0));
}

#[test]
fn attributes_in_a_circle_are_errors_not_an_endless_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    build(&db);
    rules(&db, "Stock", "['Amount'] = N: ATTRN('Place', !Place, 'Size');");
    rules(&db, ATTRIBUTES, "['Size'] = S: STR(DB('Stock', !Place, 'Amount'), 4, 0);\n['Code'] = S: ATTRS('Place', !Place, 'Label');\n['Label'] = S: ATTRS('Place', !Place, 'Code');");
    let _ = db.read_cell("Stock", &["a".into(), "Amount".into()]);
    let _ = db.read_cell("Stock", &["All".into(), "Amount".into()]);
    let _ = db.read_cell(ATTRIBUTES, &["a".into(), "Code".into()]);
}

#[test]
fn a_cell_a_rule_gives_is_not_written() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    build(&db);
    rules(&db, ATTRIBUTES, "['Code'] = S: IF(!Place @= 'c', STET, 'x');\n['Size'] = N: 4;");
    let put = |e: &str, a: &str, v: CellValue| {
        let model = db.model();
        let coords = model.resolve(model.cube(ATTRIBUTES).unwrap(), &[e.into(), a.into()]).unwrap();
        db.execute(vec![Op::WriteCells { cube: ATTRIBUTES.into(), cells: vec![CellWrite { coords, value: v }] }])
    };
    assert!(matches!(put("a", "Code", "y".into()), Err(Error::StringCellUpdate(_))));
    assert!(matches!(put("All", "Code", "y".into()), Err(Error::RuleApplies(_))));
    put("c", "Code", "y".into()).unwrap();
    put("a", "Size", 5.0.into()).unwrap();
    assert_eq!(cell(&db, ATTRIBUTES, "a", "Size"), CellValue::from(5.0));
}

#[test]
fn rules_and_views_of_an_attribute_cube_outlive_a_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    build(&db);
    rules(&db, ATTRIBUTES, "['Code'] = S: 'x' | !Place;");
    let view =
        View { name: "V".into(), kind: ViewKind::Mdx { mdx: "SELECT {} ON 0 FROM [}ElementAttributes_Place]".into() } };
    db.execute(vec![Op::CreateView { cube: ATTRIBUTES.into(), view }]).unwrap();
    db.checkpoint().unwrap();
    db.shutdown().unwrap();
    for _ in 0..2 {
        let db = open(dir.path());
        assert_eq!(cell(&db, ATTRIBUTES, "b", "Code"), CellValue::from("xb"));
        let model = db.model();
        assert_eq!(model.views(model.cube(ATTRIBUTES).unwrap()).len(), 1);
        db.checkpoint().unwrap();
        db.shutdown().unwrap();
    }
    // They go with the attributes, not over to a dimension made again.
    let db = open(dir.path());
    let all = |db: &Database| {
        for a in ["Code", "Size", "Label"] {
            db.execute(vec![Op::DeleteAttribute { dimension: "Place".into(), name: a.into() }]).unwrap();
        }
    };
    all(&db);
    db.execute(vec![attribute("Code", AttributeKind::String)]).unwrap();
    assert_eq!(cell(&db, ATTRIBUTES, "b", "Code"), CellValue::from(""));
    let model = db.model();
    assert_eq!(model.views(model.cube(ATTRIBUTES).unwrap()).len(), 0);
}

#[test]
fn an_alias_a_rule_gives_is_a_name_of_its_element() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    build(&db);
    write(&db, ATTRIBUTES, ["a", "Label"], "Written");
    write(&db, ATTRIBUTES, ["b", "Code"], "one");
    write(&db, "Stock", ["b", "Units"], 4.0);
    rules(
        &db,
        ATTRIBUTES,
        "['Label'] = S: 'The ' | ATTRS('Place', !Place, 'Code') | STR(DB('Stock', !Place, 'Units'), 2, 0);",
    );
    assert_eq!(set(&db, "[Place].[Place].[The one 4]"), ["b"]);
    assert_eq!(cell(&db, "Stock", "The one 4", "Units"), CellValue::from(4.0));
    // The alias written is one still, and the names come first.
    assert_eq!(set(&db, "[Place].[Place].[Written]"), ["a"]);
    // What the rule reads is followed.
    write(&db, ATTRIBUTES, ["b", "Code"], "two");
    write(&db, "Stock", ["The two 4", "Units"], 5.0);
    assert_eq!(set(&db, "[Place].[Place].[The two 5]"), ["b"]);
    let missing = |name: &str| db.read_cell("Stock", &[name.into(), "Units".into()]).is_err();
    assert!(missing("The one 4") && missing("The two 4"));
    // In another process, and gone with the rule.
    db.checkpoint().unwrap();
    db.shutdown().unwrap();
    drop(db);
    let db = open(dir.path());
    assert_eq!(cell(&db, "Stock", "The two 5", "Units"), CellValue::from(5.0));
    rules(&db, ATTRIBUTES, "");
    assert!(db.read_cell("Stock", &["The two 5".into(), "Units".into()]).is_err());
}
