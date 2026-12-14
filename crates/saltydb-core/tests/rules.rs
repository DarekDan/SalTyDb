//! Cube rules: persistence, feeder-less consolidation correctness,
//! recursion and a performance smoke test.

use saltydb_core::config::SyncMode;
use saltydb_core::{CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Op};

fn cfg(dir: &std::path::Path) -> DatabaseConfig {
    let mut c = DatabaseConfig::in_dir("Rules", dir);
    c.storage.sync_mode = SyncMode::Never;
    c
}

fn add(dim: &str, name: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: dim.into(), hierarchy: String::new(), name: name.into(), element_type: t }
}

fn edge(dim: &str, p: &str, c: &str) -> Op {
    Op::AddEdge { dimension: dim.into(), hierarchy: String::new(), parent: p.into(), child: c.into(), weight: 1.0 }
}

/// Item (i0..i{n-1} under Total), Measure (Units, Price, Revenue, Fixed,
/// Kept, Double, Ext), cube Sales; cube Ext (Item, Factor).
fn build(db: &Database, items: usize) {
    let mut ops = vec![
        Op::CreateDimension { name: "Item".into() },
        Op::CreateDimension { name: "Measure".into() },
        Op::CreateDimension { name: "Factor".into() },
    ];
    ops.push(add("Item", "Total", ElementType::Consolidated));
    for i in 0..items {
        ops.push(add("Item", &format!("i{i}"), ElementType::Numeric));
        ops.push(edge("Item", "Total", &format!("i{i}")));
    }
    for m in ["Units", "Price", "Revenue", "Fixed", "Kept", "Double", "Ext"] {
        ops.push(add("Measure", m, ElementType::Numeric));
    }
    ops.push(add("Factor", "f", ElementType::Numeric));
    ops.push(Op::CreateCube { name: "Sales".into(), dimensions: vec!["Item".into(), "Measure".into()] });
    ops.push(Op::CreateCube { name: "Ext".into(), dimensions: vec!["Item".into(), "Factor".into()] });
    db.execute(ops).unwrap();
}

const RULES: &str = "SKIPCHECK;
['Revenue'] = N: ['Units'] * ['Price'];
['Fixed'] = N: 2;
['Kept'] = N: IF(['Units'] > 50, STET, ['Units']);
['Double'] = N: ['Revenue'] * 2 + ['Kept'];
['Ext'] = N: ['Units'] * DB('Ext', !Item, 'f');
FEEDERS;
['Units'] => ['Revenue'];
";

fn set_rules(db: &Database, rules: Option<&str>) {
    db.execute(vec![Op::SetRules { cube: "Sales".into(), rules: rules.map(String::from) }]).unwrap();
}

fn write(db: &Database, cube: &str, item: &str, m: &str, v: f64) {
    let model = db.model();
    let c = model.cube(cube).unwrap();
    let coords = model.resolve(c, &[item.into(), m.into()]).unwrap();
    db.execute(vec![Op::WriteCells { cube: cube.into(), cells: vec![CellWrite { coords, value: v.into() }] }]).unwrap();
}

fn num(db: &Database, item: &str, m: &str) -> f64 {
    db.read_cell("Sales", &[ElementSpec::new(item), ElementSpec::new(m)]).unwrap().as_number().unwrap()
}

#[test]
fn consolidations_equal_the_sum_of_rule_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let n = 40;
    build(&db, n);
    for i in 0..n {
        if i % 3 != 0 {
            write(&db, "Sales", &format!("i{i}"), "Units", (i * 7 % 97) as f64);
        }
        if i % 2 == 0 {
            write(&db, "Sales", &format!("i{i}"), "Price", (i % 5 + 1) as f64);
        }
        if i % 4 == 1 {
            write(&db, "Sales", &format!("i{i}"), "Kept", 1000.0);
            write(&db, "Ext", &format!("i{i}"), "f", 0.5);
        }
    }
    set_rules(&db, Some(RULES));
    for m in ["Units", "Price", "Revenue", "Fixed", "Kept", "Double", "Ext"] {
        let brute: f64 = (0..n).map(|i| num(&db, &format!("i{i}"), m)).sum();
        assert_eq!(num(&db, "Total", m), brute, "measure {m}");
    }
    assert_eq!(num(&db, "Total", "Fixed"), 2.0 * n as f64, "dense rule counts every leaf");
    // Writing an input updates rule consolidations (cache invalidation),
    // including through DB() into another cube.
    let before = num(&db, "Total", "Ext");
    write(&db, "Ext", "i2", "f", 10.0);
    assert!(num(&db, "Total", "Ext") > before);
    write(&db, "Sales", "i0", "Units", 3.0);
    let brute: f64 = (0..n).map(|i| num(&db, &format!("i{i}"), "Double")).sum();
    assert_eq!(num(&db, "Total", "Double"), brute);
    // Rule cells cannot be written; STET cells can.
    let model = db.model();
    let c = model.cube("Sales").unwrap();
    let coords = model.resolve(c, &["i1".into(), "Revenue".into()]).unwrap();
    let err =
        db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells: vec![CellWrite { coords, value: 1.0.into() }] }]);
    assert!(matches!(err, Err(saltydb_core::Error::RuleApplies(_))), "{err:?}");
}

#[test]
fn rules_survive_restart_and_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Database::open(cfg(dir.path())).unwrap();
        build(&db, 3);
        write(&db, "Sales", "i1", "Units", 4.0);
        write(&db, "Sales", "i1", "Price", 5.0);
        set_rules(&db, Some("['Revenue'] = N: ['Units'] * ['Price'];"));
        db.checkpoint().unwrap();
        set_rules(&db, Some("['Revenue'] = N: ['Units'] * ['Price'] * 10;"));
        db.shutdown().unwrap();
    }
    let db = Database::open(cfg(dir.path())).unwrap();
    assert_eq!(num(&db, "i1", "Revenue"), 200.0);
    assert_eq!(num(&db, "Total", "Revenue"), 200.0);
    db.checkpoint().unwrap();
    drop(db);
    let db = Database::open(cfg(dir.path())).unwrap();
    assert_eq!(num(&db, "Total", "Revenue"), 200.0);
    set_rules(&db, None);
    assert_eq!(num(&db, "Total", "Revenue"), 0.0);
}

#[test]
/// A circular reference is an error cell (shown empty, poisoning its totals), as on the
/// reference server; it does not fail the read.
fn recursive_rules_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build(&db, 2);
    set_rules(&db, Some("['Units'] = N: ['Price'] + 1; ['Price'] = N: ['Units'] + 1;"));
    for (item, measure) in [("i0", "Units"), ("i1", "Price"), ("Total", "Units")] {
        match db.read_cell("Sales", &[ElementSpec::new(item), ElementSpec::new(measure)]).unwrap() {
            saltydb_core::CellValue::Number(n) => assert!(n.is_nan(), "{item} {measure}: {n}"),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn sparse_rule_consolidation_is_fast() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let n = 50_000;
    build(&db, n);
    let model = db.model();
    let c = model.cube("Sales").unwrap();
    let mut cells = Vec::new();
    for i in (0..n).step_by(2) {
        for (m, v) in [("Units", (i % 13 + 1) as f64), ("Price", 2.0)] {
            let coords = model.resolve(c, &[format!("i{i}").as_str().into(), m.into()]).unwrap();
            cells.push(CellWrite { coords, value: v.into() });
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Sales".into(), cells }]).unwrap();
    set_rules(&db, Some("['Revenue'] = N: ['Units'] * ['Price'];"));
    let started = std::time::Instant::now();
    let total = num(&db, "Total", "Revenue");
    let first = started.elapsed();
    let started = std::time::Instant::now();
    assert_eq!(num(&db, "Total", "Revenue"), total);
    let cached = started.elapsed();
    let expected: f64 = (0..n).step_by(2).map(|i| (i % 13 + 1) as f64 * 2.0).sum();
    assert_eq!(total, expected);
    eprintln!("feeder-less consolidation over {} rule leaves: {first:?} (cached: {cached:?})", n / 2);
    assert!(cached < first);
}

#[test]
fn consolidate_children_uses_the_children_values() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    // Item: All > (Group > (a, b), c); Measure as in build().
    db.execute(vec![
        Op::CreateDimension { name: "Item".into() },
        Op::CreateDimension { name: "Measure".into() },
        add("Item", "All", ElementType::Consolidated),
        add("Item", "Group", ElementType::Consolidated),
        add("Item", "a", ElementType::Numeric),
        add("Item", "b", ElementType::Numeric),
        add("Item", "c", ElementType::Numeric),
        edge("Item", "All", "Group"),
        edge("Item", "All", "c"),
        edge("Item", "Group", "a"),
        edge("Item", "Group", "b"),
        add("Measure", "Units", ElementType::Numeric),
        Op::CreateCube { name: "Sales".into(), dimensions: vec!["Item".into(), "Measure".into()] },
    ])
    .unwrap();
    for (i, v) in [("a", 1.0), ("b", 2.0), ("c", 3.0)] {
        write(&db, "Sales", i, "Units", v);
    }
    // Group is overridden; All consolidates its children's values, not the leaves.
    set_rules(&db, Some("['Group'] = C: 100;\n['All'] = C: ConsolidateChildren('Item');"));
    assert_eq!(num(&db, "Group", "Units"), 100.0);
    assert_eq!(num(&db, "All", "Units"), 103.0);
    set_rules(&db, Some("['Group'] = C: 100;"));
    assert_eq!(num(&db, "All", "Units"), 6.0);
}

#[test]
fn db_reads_hierarchy_qualified_elements() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build(&db, 2);
    db.execute(vec![
        Op::CreateHierarchy { dimension: "Item".into(), name: "Alt".into() },
        Op::AddElement {
            dimension: "Item".into(),
            hierarchy: "Alt".into(),
            name: "Pair".into(),
            element_type: ElementType::Consolidated,
        },
        Op::AddElement {
            dimension: "Item".into(),
            hierarchy: "Alt".into(),
            name: "i0".into(),
            element_type: ElementType::Numeric,
        },
        Op::AddElement {
            dimension: "Item".into(),
            hierarchy: "Alt".into(),
            name: "i1".into(),
            element_type: ElementType::Numeric,
        },
        Op::AddEdge {
            dimension: "Item".into(),
            hierarchy: "Alt".into(),
            parent: "Pair".into(),
            child: "i0".into(),
            weight: 1.0,
        },
        Op::AddEdge {
            dimension: "Item".into(),
            hierarchy: "Alt".into(),
            parent: "Pair".into(),
            child: "i1".into(),
            weight: 1.0,
        },
    ])
    .unwrap();
    write(&db, "Sales", "i0", "Units", 4.0);
    write(&db, "Sales", "i1", "Units", 6.0);
    set_rules(
        &db,
        Some(
            "['Fixed'] = N: DB('Sales', 'Alt' | ':Pair', 'Units');
['Kept'] = N: ELISANC('Item:Alt', 'Pair', !Item) + ELCOMPN('Item:Alt', 'Pair') * 10;",
        ),
    );
    assert_eq!(num(&db, "i0", "Fixed"), 10.0);
    // Element functions accept 'Dim:Hierarchy'.
    assert_eq!(num(&db, "i1", "Kept"), 21.0);
    // An element named with its hierarchy ('Hierarchy:Element') is asked about
    // in that hierarchy: 'Pair' has its children there, none in the default one
    // (as the reference server answers, function by function).
    set_rules(
        &db,
        Some(
            "['Fixed'] = N: ELCOMPN('Item', 'Alt:Pair') * 100 + ELLEV('Item', 'Alt:Pair') * 10 + ELPARN('Item', 'Alt:i0');
['Kept'] = N: IF(ELCOMP('Item', 'Alt:Pair', 2) @= 'i1' & ELPAR('Item', 'Alt:i0', 1) @= 'Pair', 1, 0);",
        ),
    );
    assert_eq!(num(&db, "i0", "Fixed"), 211.0);
    assert_eq!(num(&db, "i1", "Kept"), 1.0);
}

#[test]
fn conditions_bound_rule_sparsity() {
    // 300 x 300 x 300 leaves: too many to evaluate densely. The rule is a
    // constant guarded by a flag, so only flagged cells can be non-zero.
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = Vec::new();
    for d in ["X", "Y", "Z"] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, "All", ElementType::Consolidated));
        for i in 0..300 {
            ops.push(add(d, &format!("{d}{i}"), ElementType::Numeric));
            ops.push(edge(d, "All", &format!("{d}{i}")));
        }
    }
    ops.push(Op::CreateDimension { name: "M".into() });
    for m in ["Flag", "Out", "Other"] {
        ops.push(add("M", m, ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["X".into(), "Y".into(), "Z".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap();
    let mut cells = Vec::new();
    for (x, y, z) in [(1, 2, 3), (4, 5, 6), (7, 8, 9)] {
        let coords = model
            .resolve(
                cube,
                &[
                    ElementSpec::new(format!("X{x}")),
                    ElementSpec::new(format!("Y{y}")),
                    ElementSpec::new(format!("Z{z}")),
                    "Flag".into(),
                ],
            )
            .unwrap();
        cells.push(CellWrite { coords, value: 1.0.into() });
    }
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Big".into(),
        rules: Some("['Out'] = N: IF(['Flag'] = 1 & DB('Big', !X, !Y, !Z, 'Flag') > 0, 7, CONTINUE);".into()),
    }])
    .unwrap();
    let total = |m: &str| {
        db.read_cell(
            "Big",
            &[ElementSpec::new("All"), ElementSpec::new("All"), ElementSpec::new("All"), ElementSpec::new(m)],
        )
        .unwrap()
        .as_number()
        .unwrap_or(0.0)
    };
    let t = std::time::Instant::now();
    assert_eq!(total("Out"), 21.0);
    assert!(t.elapsed() < std::time::Duration::from_secs(10), "took {:?}", t.elapsed());
}

#[test]
fn sparsity_follows_consolidated_references() {
    // Revenue reads a consolidated item through DB(): it is non-zero
    // wherever any leaf under that consolidation is.
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build(&db, 3);
    write(&db, "Ext", "i2", "f", 5.0);
    set_rules(&db, Some("['Ext'] = N: IF(DB('Ext', 'Total', 'f') > 0, ['Units'] + 1, CONTINUE);"));
    // Units is empty everywhere, so only the rule makes Ext non-zero (1 per item).
    assert_eq!(num(&db, "Total", "Ext"), 3.0);
}

#[test]
fn dimension_predicates_bound_rule_sparsity() {
    // Same 27M-cell cube; the rule is a constant for one X element chosen by
    // a dimension-only condition, so it needs no data to be bounded.
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = Vec::new();
    for d in ["X", "Y", "Z"] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, "All", ElementType::Consolidated));
        for i in 0..300 {
            ops.push(add(d, &format!("{d}{i}"), ElementType::Numeric));
            ops.push(edge(d, "All", &format!("{d}{i}")));
        }
    }
    ops.push(Op::CreateDimension { name: "M".into() });
    ops.push(add("M", "Out", ElementType::Numeric));
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["X".into(), "Y".into(), "Z".into(), "M".into()] });
    db.execute(ops).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Big".into(),
        rules: Some("['Out'] = N: IF(!X @= 'X7' & DIMIX('Y', !Y) <= 2 & !Z @= 'Z9', 5, CONTINUE);".into()),
    }])
    .unwrap();
    let t = std::time::Instant::now();
    let v = db
        .read_cell(
            "Big",
            &[ElementSpec::new("All"), ElementSpec::new("All"), ElementSpec::new("All"), ElementSpec::new("Out")],
        )
        .unwrap()
        .as_number()
        .unwrap_or(0.0);
    // DIMIX counts the consolidation first: All=1, Y0=2.
    assert_eq!(v, 5.0);
    assert!(t.elapsed() < std::time::Duration::from_secs(10), "took {:?}", t.elapsed());
}

#[test]
fn comparison_binds_tighter_than_logic() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build(&db, 2);
    write(&db, "Sales", "i0", "Kept", 3.0);
    // The reference server: comparisons (=, @=, ...) bind tighter than & and %.
    set_rules(
        &db,
        Some("['Kept'] = N: IF(1 = 1 & 'a' @= 'b' & 'c' @= 'c', 5, CONTINUE);\n['Fixed'] = N: IF(1 = 2 % 'x' @= 'x', 9, 0);"),
    );
    assert_eq!(num(&db, "i0", "Kept"), 3.0, "condition is false: the stored value shows");
    assert_eq!(num(&db, "i0", "Fixed"), 9.0);
}

#[test]
fn self_referencing_rules_consolidate() {
    // A running balance: each item adds its units to the previous item's
    // balance (read from the same cube). Its sparsity is a fixpoint.
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build(&db, 5);
    write(&db, "Sales", "i1", "Units", 1.0);
    write(&db, "Sales", "i3", "Units", 2.0);
    set_rules(
        &db,
        Some(
            "['Kept'] = N: IF(DIMIX('Item', !Item) <= 2, ['Units'], \
             DB('Sales', DIMNM('Item', DIMIX('Item', !Item) - 1), 'Kept') + ['Units']);",
        ),
    );
    // Item order: Total, i0..i4. Balances: i0 0, i1 1, i2 1, i3 3, i4 3.
    assert_eq!(num(&db, "i4", "Kept"), 3.0);
    assert_eq!(num(&db, "Total", "Kept"), 8.0);
}

#[test]
fn continue_inside_an_expression_abandons_the_statement() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build(&db, 2);
    write(&db, "Sales", "i0", "Kept", 4.0);
    write(&db, "Sales", "i1", "Kept", 6.0);
    // CONTINUE nested in a DB() argument falls through to the stored value.
    set_rules(&db, Some("['Kept'] = N: DB('Sales', IF(!Item @= 'i0', CONTINUE, 'i0'), 'Kept') + 100;"));
    assert_eq!(num(&db, "i0", "Kept"), 4.0);
    assert_eq!(num(&db, "i1", "Kept"), 104.0);
}

#[test]
fn numbr_ignores_non_numeric_characters() {
    // Verified against the reference server.
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build(&db, 2);
    for (text, want) in [
        ("Q4", 4.0),
        ("12abc", 12.0),
        ("abc", 0.0),
        (" 1,234.5 ", 1234.5),
        ("-7x", -7.0),
        ("1e3", 1000.0),
        ("$5", 5.0),
        ("3 4", 34.0),
    ] {
        set_rules(&db, Some(&format!("['Fixed'] = N: NUMBR('{text}');")));
        assert_eq!(num(&db, "i0", "Fixed"), want, "NUMBR('{text}')");
    }
}

/// Consolidation and rule caches survive unrelated model changes but follow
/// every change they depend on: the cube's dimensions, dimensions the rules
/// name (literally or computed), rules of the cubes they read.
#[test]
fn caches_follow_the_structure_they_depend_on() {
    use saltydb_core::{AttrValue, AttributeKind};
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build(&db, 3);
    db.execute(vec![
        Op::CreateDimension { name: "Knob".into() },
        add("Knob", "k", ElementType::Numeric),
        Op::AddAttribute { dimension: "Knob".into(), name: "w".into(), kind: AttributeKind::Numeric },
        Op::AddAttribute { dimension: "Knob".into(), name: "dim".into(), kind: AttributeKind::String },
        Op::CreateDimension { name: "Unrelated".into() },
    ])
    .unwrap();
    let attr = |name: &str, v: AttrValue| Op::SetAttribute {
        dimension: "Knob".into(),
        hierarchy: String::new(),
        element: "k".into(),
        attribute: name.into(),
        value: Some(v),
    };
    db.execute(vec![attr("w", AttrValue::Number(2.0)), attr("dim", AttrValue::Text("Knob".into()))]).unwrap();
    set_rules(
        &db,
        Some(
            "['Revenue'] = N: ['Units'] * ATTRN('Knob', 'k', 'w');\n\
             ['Double'] = N: ['Units'] * ATTRN(ATTRS('Knob', 'k', 'dim'), 'k', 'w');\n",
        ),
    );
    for i in 0..3 {
        write(&db, "Sales", &format!("i{i}"), "Units", 10.0);
    }
    assert_eq!(num(&db, "Total", "Revenue"), 60.0);
    assert_eq!(num(&db, "Total", "Double"), 60.0);
    // Unrelated changes keep the caches (and must not change results).
    db.execute(vec![add("Unrelated", "u1", ElementType::Numeric)]).unwrap();
    assert_eq!(num(&db, "Total", "Revenue"), 60.0);
    // A literally named dimension changes: rules see it.
    db.execute(vec![attr("w", AttrValue::Number(3.0))]).unwrap();
    assert_eq!(num(&db, "Total", "Revenue"), 90.0);
    // So does a dimension named through a computed argument.
    assert_eq!(num(&db, "Total", "Double"), 90.0);
    // The cube's own dimension changes: consolidations follow.
    db.execute(vec![add("Item", "i3", ElementType::Numeric), edge("Item", "Total", "i3")]).unwrap();
    write(&db, "Sales", "i3", "Units", 10.0);
    assert_eq!(num(&db, "Total", "Units"), 40.0);
    assert_eq!(num(&db, "Total", "Revenue"), 120.0);
}

/// A balance rolled forward over 300 periods (opening = previous closing):
/// deeper than the old nesting limit, and its non-zero set converges.
#[test]
fn long_roll_forwards() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let n = 300;
    let mut ops = vec![
        Op::CreateDimension { name: "Period".into() },
        Op::CreateDimension { name: "Bm".into() },
        add("Period", "All", ElementType::Consolidated),
    ];
    for i in 0..n {
        ops.push(add("Period", &format!("p{i}"), ElementType::Numeric));
        ops.push(edge("Period", "All", &format!("p{i}")));
    }
    for m in ["Opening", "Move", "Closing"] {
        ops.push(add("Bm", m, ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "Bal".into(), dimensions: vec!["Period".into(), "Bm".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let c = model.cube("Bal").unwrap();
    let cells = (0..n)
        .step_by(10)
        .map(|i| CellWrite {
            coords: model.resolve(c, &[format!("p{i}").as_str().into(), "Move".into()]).unwrap(),
            value: 1.0.into(),
        })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Bal".into(), cells }]).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Bal".into(),
        rules: Some(
            "['Closing'] = N: ['Opening'] + ['Move'];\n\
             ['Opening'] = N: IF(DIMIX('Period', !Period) = 2, 0, DB('Bal', DIMNM('Period', DIMIX('Period', !Period) - 1), 'Closing'));"
                .into(),
        ),
    }])
    .unwrap();
    let read = |p: &str, m: &str| db.read_cell("Bal", &[ElementSpec::new(p), ElementSpec::new(m)]).unwrap();
    // 30 moves of 1, at p0, p10, ..., p290.
    assert_eq!(read("p299", "Closing"), saltydb_core::CellValue::Number(30.0));
    assert_eq!(read("p15", "Opening"), saltydb_core::CellValue::Number(2.0));
    // Closing summed over the periods: sum over i of (moves up to i).
    let expected: f64 = (0..n).map(|i| (i / 10 + 1) as f64).sum();
    assert_eq!(read("All", "Closing"), saltydb_core::CellValue::Number(expected));
}

/// Soundness of the sparsity analysis: for random rule expressions over a
/// random sparse cube, a consolidation (which visits only the cells the
/// analysis says can be non-zero) equals the sum of every leaf evaluated one
/// by one. A derived set missing a non-zero cell would make them differ.
#[test]
fn sparsity_is_sound_for_random_rules() {
    // Kernels (and their threads) evaluate the leaves of this small model too.
    use saltydb_core::rules::tuning;
    let _kernels = (tuning::hold(&tuning::KERNEL_MIN_CELLS, 1), tuning::hold(&tuning::KERNEL_PARALLEL_CELLS, 8));
    // (And sets of regions inside one already listed are taken from it.)
    let _sets = tuning::hold_time(&tuning::WIDE_SET_MICROS, 0);
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let (na, nb) = (12, 10);
    let mut ops = vec![
        Op::CreateDimension { name: "A".into() },
        Op::CreateDimension { name: "B".into() },
        Op::CreateDimension { name: "M".into() },
        add("A", "TA", ElementType::Consolidated),
        add("B", "TB", ElementType::Consolidated),
    ];
    for i in 0..na {
        ops.push(add("A", &format!("a{i}"), ElementType::Numeric));
        ops.push(edge("A", "TA", &format!("a{i}")));
    }
    for i in 0..nb {
        ops.push(add("B", &format!("b{i}"), ElementType::Numeric));
        ops.push(edge("B", "TB", &format!("b{i}")));
    }
    for m in ["m0", "m1", "m2", "m3", "r"] {
        ops.push(add("M", m, ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "S".into(), dimensions: vec!["A".into(), "B".into(), "M".into()] });
    // The same cube with its dimensions in the opposite order: the store's
    // key order, and so the order leaves are evaluated in, differs.
    ops.push(Op::CreateCube { name: "S2".into(), dimensions: vec!["M".into(), "B".into(), "A".into()] });
    // A price cube read through DB (another cube, followed by kernels too).
    ops.push(Op::CreateDimension { name: "PM".into() });
    ops.push(add("PM", "Price", ElementType::Numeric));
    ops.push(Op::CreateCube { name: "P".into(), dimensions: vec!["A".into(), "PM".into()] });
    db.execute(ops).unwrap();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut rnd = move |n: u64| {
        seed = saltydb_core::xorshift(seed);
        seed % n
    };
    let model = db.model();
    let cube = model.cube("S").unwrap();
    let values = [1.0, 2.0, -3.0, 0.5, 7.0];
    let mut cells = Vec::new();
    for a in 0..na {
        for b in 0..nb {
            // (`r` too: what `STET` leaves.)
            for m in ["m0", "m1", "m2", "m3", "r"] {
                if rnd(100) < 15 {
                    let coords = model
                        .resolve(cube, &[format!("a{a}").as_str().into(), format!("b{b}").as_str().into(), m.into()])
                        .unwrap();
                    cells.push(CellWrite { coords, value: values[rnd(5) as usize].into() });
                }
            }
        }
    }
    let mirrored = |cells: &[CellWrite]| {
        cells
            .iter()
            .map(|c| CellWrite { coords: vec![c.coords[2], c.coords[1], c.coords[0]], value: c.value.clone() })
            .collect::<Vec<_>>()
    };
    db.execute(vec![Op::WriteCells { cube: "S2".into(), cells: mirrored(&cells) }]).unwrap();
    db.execute(vec![Op::WriteCells { cube: "S".into(), cells }]).unwrap();
    let mut prices = Vec::new();
    for a in 0..na {
        if rnd(2) == 0 {
            let coords =
                model.resolve(model.cube("P").unwrap(), &[format!("a{a}").as_str().into(), "Price".into()]).unwrap();
            prices.push(CellWrite { coords, value: values[rnd(5) as usize].into() });
        }
    }
    db.execute(vec![Op::WriteCells { cube: "P".into(), cells: prices }]).unwrap();

    fn expr(rnd: &mut dyn FnMut(u64) -> u64, depth: u32) -> String {
        let k = |rnd: &mut dyn FnMut(u64) -> u64| ["0", "1", "-1", "2", "3.5"][rnd(5) as usize].to_string();
        if depth == 0 || rnd(4) == 0 {
            return match rnd(13) {
                0..=3 => format!("['m{}']", rnd(4)),
                // Text put together from two dimensions (left to the
                // general evaluation by the kernels).
                11 => "IF(SUBST(!B, 2, 1) | SUBST(!A, 2, 1) @= '31', 3, 1)".into(),
                // A `DB` argument chosen per cell, and a text comparison.
                9 => "DB('P', IF(DIMIX('B', !B) > 5, !A, 'a0'), 'Price')".into(),
                10 => "IF(!B @= 'b3', 2, 1)".into(),
                4 => k(rnd),
                5 => "DIMIX('A', !A)".into(),
                // (The cube's own DB reference, written per cube below.)
                6 => format!("DBSELF(m{})", rnd(4)),
                7 => "DB('P', !A, 'Price')".into(),
                8 => format!("['TA', 'm{}']", rnd(4)),
                _ => "IF(DIMIX('B', !B) > 5, 1, 0)".into(),
            };
        }
        let (x, y) = (expr(rnd, depth - 1), expr(rnd, depth - 1));
        match rnd(13) {
            0 => format!("({x} + {y})"),
            1 => format!("({x} - {y})"),
            2 => format!("({x} * {y})"),
            3 => format!("({x} / {y})"),
            4 => format!("({x} \\ {y})"),
            5 => format!("({x} ^ 2)"),
            6 => format!("MIN({x}, {y})"),
            7 => format!("MAX({x}, {y})"),
            8 => format!("MOD({x}, {y})"),
            9 => format!("SQRT({x})"),
            10 => format!("ABS({x})"),
            11 => format!("({x} > 1)"),
            _ => format!("IF({}, {x}, {y})", cond(rnd, depth - 1)),
        }
    }
    fn cond(rnd: &mut dyn FnMut(u64) -> u64, depth: u32) -> String {
        if depth > 0 && rnd(4) == 0 {
            let (a, b) = (cond(rnd, depth - 1), cond(rnd, depth - 1));
            return match rnd(3) {
                0 => format!("({a} & {b})"),
                1 => format!("({a} % {b})"),
                _ => format!("~({a})"),
            };
        }
        let ops = [">", ">=", "<", "<=", "=", "<>"];
        let k = ["0", "1", "-1", "2"][rnd(4) as usize];
        format!("({} {} {k})", expr(rnd, depth.min(1)), ops[rnd(6) as usize])
    }

    let read = |a: &str, b: &str| match db
        .read_cell("S", &[ElementSpec::new(a), ElementSpec::new(b), ElementSpec::new("r")])
        .unwrap()
    {
        saltydb_core::CellValue::Number(n) => n,
        other => panic!("{other:?}"),
    };
    let read2 = |a: &str, b: &str| match db
        .read_cell("S2", &[ElementSpec::new("r"), ElementSpec::new(b), ElementSpec::new(a)])
        .unwrap()
    {
        saltydb_core::CellValue::Number(n) => n,
        other => panic!("{other:?}"),
    };
    let dbself = |e: &str, cube: &str, order: &dyn Fn(&str) -> String| -> String {
        let mut out = String::new();
        let mut rest = e;
        while let Some(i) = rest.find("DBSELF(") {
            out.push_str(&rest[..i]);
            let m = &rest[i + 7..i + 9];
            out.push_str(&format!("DB('{cube}', {})", order(m)));
            rest = &rest[i + 10..];
        }
        out + rest
    };
    let _ = saltydb_core::rules::stats::take();
    for trial in 0..400 {
        let mut e = expr(&mut rnd, 3);
        // `STET` as the result (the stored value, read by kernels too).
        if rnd(4) == 0 {
            e = format!("IF({}, STET, {e})", cond(&mut rnd, 1));
        }
        // `CONTINUE` to a second statement, and a statement for totals the
        // others read (`['TA', 'm0']`): 0 for some, on to the sum for the rest.
        let mut statements = vec![e];
        if rnd(4) == 0 {
            statements[0] = format!("IF({}, CONTINUE, {})", cond(&mut rnd, 1), statements[0]);
            statements.push(expr(&mut rnd, 2));
        }
        let totals =
            if rnd(3) == 0 { "\n['m0'] = C: IF(ELLEV('B', !B) > 0 % DIMIX('B', !B) > 5, 0, CONTINUE);" } else { "" };
        let rules = |cube: &str, order: &dyn Fn(&str) -> String| {
            statements.iter().map(|e| format!("['r'] = N: {};", dbself(e, cube, order))).collect::<Vec<_>>().join("\n")
                + totals
        };
        let text = rules("S", &|m| format!("DIMNM('A', DIMIX('A', !A) - 1), !B, '{m}'"));
        let text2 = rules("S2", &|m| format!("'{m}', !B, DIMNM('A', DIMIX('A', !A) - 1)"));
        db.execute(vec![
            Op::SetRules { cube: "S".into(), rules: Some(text.clone()) },
            Op::SetRules { cube: "S2".into(), rules: Some(text2) },
        ])
        .unwrap();
        // As set, then twice more after writes (new cells, changed values
        // and cells set to zero): the sets of the first read are brought up
        // to date from the changed cells.
        for round in 0..3 {
            if round > 0 {
                let cells: Vec<CellWrite> = (0..1 + rnd(4))
                    .map(|_| {
                        let names = [format!("a{}", rnd(na)), format!("b{}", rnd(nb)), format!("m{}", rnd(4))];
                        let coords = model.resolve(cube, &names.each_ref().map(|n| n.as_str().into())).unwrap();
                        let value = if rnd(4) == 0 { 0.0 } else { values[rnd(5) as usize] };
                        CellWrite { coords, value: value.into() }
                    })
                    .collect();
                db.execute(vec![Op::WriteCells { cube: "S2".into(), cells: mirrored(&cells) }]).unwrap();
                db.execute(vec![Op::WriteCells { cube: "S".into(), cells }]).unwrap();
                // Now and then a price changes too (another cube the rules read).
                if rnd(3) == 0 {
                    let coords = model
                        .resolve(model.cube("P").unwrap(), &[format!("a{}", rnd(na)).as_str().into(), "Price".into()])
                        .unwrap();
                    let value = if rnd(3) == 0 { 0.0 } else { values[rnd(5) as usize] };
                    db.execute(vec![Op::WriteCells {
                        cube: "P".into(),
                        cells: vec![CellWrite { coords, value: value.into() }],
                    }])
                    .unwrap();
                }
            }
            let mut dense = 0.0;
            for a in 0..na {
                for b in 0..nb {
                    dense += read(&format!("a{a}"), &format!("b{b}"));
                }
            }
            // Error cells (infinite or NaN leaves) make the total an error cell.
            let same =
                |a: f64, b: f64| a == b || (a.is_nan() && b.is_nan()) || (a - b).abs() <= 1e-9 * b.abs().max(1.0);
            let total = read("TA", "TB");
            assert!(
                same(total, dense),
                "trial {trial}, round {round}: {text}\n  consolidated {total}, sum of leaves {dense}"
            );
            // The same model with the dimensions reversed gives the same total.
            let total2 = read2("TA", "TB");
            assert!(
                same(total2, dense),
                "trial {trial}, round {round} (dimensions reversed): {text}\n  consolidated {total2}, sum of leaves {dense}"
            );
        }
    }
    let s = saltydb_core::rules::stats::take();
    // (A set the cache kept for the version before was copied at every
    // update, both kept: memory audit 26.)
    assert!(s.nonzero_updates_in_place > 0, "sets brought up to date in place: none");
    assert!(s.nonzero_updates > 100, "sets brought up to date: {}", s.nonzero_updates);
    assert!(s.values_updated > 100, "values brought up to date: {}", s.values_updated);
}

/// Statements bounded by the zero-propagation rules (negated conditions in
/// IF, comparisons used as values, division) consolidate over a 25M-cell
/// area by visiting only the stored cells.
#[test]
fn negated_conditions_and_comparisons_bound_sparsity() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let n = 5000;
    let mut ops = vec![
        Op::CreateDimension { name: "A".into() },
        Op::CreateDimension { name: "B".into() },
        Op::CreateDimension { name: "M".into() },
        add("A", "TA", ElementType::Consolidated),
        add("B", "TB", ElementType::Consolidated),
    ];
    for i in 0..n {
        ops.push(add("A", &format!("a{i}"), ElementType::Numeric));
        ops.push(edge("A", "TA", &format!("a{i}")));
        ops.push(add("B", &format!("b{i}"), ElementType::Numeric));
        ops.push(edge("B", "TB", &format!("b{i}")));
    }
    for m in ["Units", "Price", "Flag", "Big", "NotZero", "Ratio"] {
        ops.push(add("M", m, ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "G".into(), dimensions: vec!["A".into(), "B".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let c = model.cube("G").unwrap();
    let cell = |a: &str, b: &str, m: &str, v: f64| CellWrite {
        coords: model.resolve(c, &[a.into(), b.into(), m.into()]).unwrap(),
        value: v.into(),
    };
    db.execute(vec![Op::WriteCells {
        cube: "G".into(),
        cells: vec![
            cell("a1", "b1", "Units", 5.0),
            cell("a2", "b7", "Units", -3.0),
            cell("a3", "b3", "Units", 2.0),
            cell("a1", "b1", "Price", 4.0),
        ],
    }])
    .unwrap();
    db.execute(vec![Op::SetRules {
        cube: "G".into(),
        rules: Some(
            "['Flag'] = N: IF(['Units'] = 0, 0, 1);\n\
             ['Big'] = N: ['Units'] > 1;\n\
             ['NotZero'] = N: ~(['Units'] = 0);\n\
             ['Ratio'] = N: 10 / ['Units'] * ['Price'];"
                .into(),
        ),
    }])
    .unwrap();
    let total =
        |m: &str| db.read_cell("G", &[ElementSpec::new("TA"), ElementSpec::new("TB"), ElementSpec::new(m)]).unwrap();
    assert_eq!(total("Flag"), saltydb_core::CellValue::Number(3.0));
    assert_eq!(total("Big"), saltydb_core::CellValue::Number(2.0));
    assert_eq!(total("NotZero"), saltydb_core::CellValue::Number(3.0));
    assert_eq!(total("Ratio"), saltydb_core::CellValue::Number(8.0));
}

/// Linear statements, constants and dimension-only values consolidate in
/// closed form: a 25M-cell area is answered from a few sums, no leaf is
/// visited, and constants over the whole area need no enumeration.
#[test]
fn linear_rules_consolidate_in_closed_form() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let n = 5000;
    let mut ops = vec![
        Op::CreateDimension { name: "A".into() },
        Op::CreateDimension { name: "B".into() },
        Op::CreateDimension { name: "K".into() },
        Op::CreateDimension { name: "M".into() },
        add("A", "TA", ElementType::Consolidated),
        add("B", "TB", ElementType::Consolidated),
        add("K", "TK", ElementType::Consolidated),
    ];
    for i in 0..n {
        ops.push(add("A", &format!("a{i}"), ElementType::Numeric));
        ops.push(edge("A", "TA", &format!("a{i}")));
        ops.push(add("B", &format!("b{i}"), ElementType::Numeric));
        ops.push(edge("B", "TB", &format!("b{i}")));
    }
    for k in ["k1", "k2", "k3"] {
        ops.push(add("K", k, ElementType::Numeric));
        ops.push(edge("K", "TK", k));
    }
    for m in ["Units", "Rev", "Margin", "Flat", "Scaled", "Part", "Own", "Squared"] {
        ops.push(add("M", m, ElementType::Numeric));
    }
    ops.push(add("M", "Both", ElementType::Consolidated));
    ops.push(edge("M", "Both", "Units"));
    ops.push(edge("M", "Both", "Rev"));
    ops.push(Op::CreateCube { name: "L".into(), dimensions: vec!["A".into(), "B".into(), "K".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let c = model.cube("L").unwrap();
    let cell = |a: &str, b: &str, k: &str, v: f64| CellWrite {
        coords: model.resolve(c, &[a.into(), b.into(), k.into(), "Units".into()]).unwrap(),
        value: v.into(),
    };
    db.execute(vec![Op::WriteCells {
        cube: "L".into(),
        cells: vec![
            cell("a1", "b1", "k1", 5.0),
            cell("a2", "b7", "k2", -3.0),
            cell("a3", "b3", "k3", 2.0),
            cell("a3", "b4", "k3", 8.0),
        ],
    }])
    .unwrap();
    db.execute(vec![Op::SetRules {
        cube: "L".into(),
        rules: Some(
            "['Rev'] = N: ['Units'] * 2;\n\
             ['Margin'] = N: ['Rev'] - ['Units'] / 4 + 1;\n\
             ['Flat'] = N: 3;\n\
             ['Scaled'] = N: ['Units'] * DIMIX('K', !K);\n\
             ['Part', 'k1'] = N: ['Units'] + 1;\n\
             ['Own'] = N: DB('L', !A, !B, !K, 'Rev') * 3;\n\
             ['Squared'] = N: ['Units'] * ['Units'];"
                .into(),
        ),
    }])
    .unwrap();
    let total = |m: &str| match db
        .read_cell("L", &[ElementSpec::new("TA"), ElementSpec::new("TB"), ElementSpec::new("TK"), ElementSpec::new(m)])
        .unwrap()
    {
        saltydb_core::CellValue::Number(n) => n,
        other => panic!("{other:?}"),
    };
    let cells = (n * n * 3) as f64;
    let _ = saltydb_core::rules::stats::take();
    assert_eq!(total("Units"), 12.0);
    assert_eq!(total("Rev"), 24.0);
    assert_eq!(total("Margin"), 24.0 - 3.0 + cells);
    assert_eq!(total("Flat"), 3.0 * cells);
    // TK is element 1 of K: k1, k2, k3 are 2, 3, 4.
    assert_eq!(total("Scaled"), 5.0 * 2.0 - 3.0 * 3.0 + 10.0 * 4.0);
    // The statement covers k1 only: k2 and k3 are stored (nothing there).
    assert_eq!(total("Part"), 5.0 + (n * n) as f64);
    assert_eq!(total("Own"), 72.0);
    assert_eq!(total("Both"), 36.0);
    let s = saltydb_core::rules::stats::take();
    assert!(s.closed_forms >= 8, "closed forms: {}", s.closed_forms);
    assert_eq!((s.consolidated_cells, s.dense_cells), (0, 0), "no leaf is visited");
    // Not linear: by the leaves that can be non-zero.
    assert_eq!(total("Squared"), 25.0 + 9.0 + 4.0 + 64.0);
    let s = saltydb_core::rules::stats::take();
    assert_eq!((s.consolidated_cells, s.dense_cells), (4, 0));
    // A write shows in every closed form.
    db.execute(vec![Op::WriteCells { cube: "L".into(), cells: vec![cell("a9", "b9", "k1", 1.0)] }]).unwrap();
    assert_eq!(total("Rev"), 26.0);
    assert_eq!(total("Part"), 6.0 + (n * n) as f64);
    assert_eq!(total("Own"), 78.0);
}

/// A balance rolled forward over 2,000 periods for several accounts: within
/// one consolidation each period's closing balance is worked out once (the
/// next period reads it back), not once per later period.
#[test]
fn roll_forwards_evaluate_each_cell_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let (n, accounts) = (2000usize, 8usize);
    let mut ops = vec![
        Op::CreateDimension { name: "Period".into() },
        Op::CreateDimension { name: "Acc".into() },
        Op::CreateDimension { name: "Bm".into() },
        add("Period", "All", ElementType::Consolidated),
        add("Acc", "TA", ElementType::Consolidated),
    ];
    for i in 0..n {
        ops.push(add("Period", &format!("p{i}"), ElementType::Numeric));
        ops.push(edge("Period", "All", &format!("p{i}")));
    }
    for a in 0..accounts {
        ops.push(add("Acc", &format!("a{a}"), ElementType::Numeric));
        ops.push(edge("Acc", "TA", &format!("a{a}")));
    }
    for m in ["Opening", "Move", "Closing"] {
        ops.push(add("Bm", m, ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "Roll".into(), dimensions: vec!["Period".into(), "Acc".into(), "Bm".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let c = model.cube("Roll").unwrap();
    let mut cells = Vec::new();
    for a in 0..accounts {
        for i in (0..n).step_by(7) {
            let coords = model
                .resolve(c, &[format!("p{i}").as_str().into(), format!("a{a}").as_str().into(), "Move".into()])
                .unwrap();
            cells.push(CellWrite { coords, value: ((a + 1) as f64).into() });
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Roll".into(), cells }]).unwrap();
    let read = |p: &str, a: &str| match db
        .read_cell("Roll", &[ElementSpec::new(p), ElementSpec::new(a), ElementSpec::new("Closing")])
        .unwrap()
    {
        saltydb_core::CellValue::Number(n) => n,
        other => panic!("{other:?}"),
    };
    let expected: f64 = (0..accounts).map(|a| (0..n).map(|i| ((a + 1) * (i / 7 + 1)) as f64).sum::<f64>()).sum();
    // The first period by its index (leaves are evaluated by kernels), and
    // by its name (a string test: the general evaluation).
    for first in ["DIMIX('Period', !Period) = 2", "!Period @= 'p0'"] {
        db.execute(vec![Op::SetRules {
            cube: "Roll".into(),
            rules: Some(format!(
                "['Closing'] = N: ['Opening'] + ['Move'];\n\
                 ['Opening'] = N: IF({first}, 0, DB('Roll', DIMNM('Period', DIMIX('Period', !Period) - 1), !Acc, 'Closing'));"
            )),
        }])
        .unwrap();
        let _ = saltydb_core::rules::stats::take();
        assert_eq!(read("All", "TA"), expected, "{first}");
        let s = saltydb_core::rules::stats::take();
        assert!(s.reads < (5 * n * accounts) as u64, "{first}: rule cells read: {}", s.reads);
        assert_eq!(read("p1999", "a2"), (3 * (1999 / 7 + 1)) as f64);
    }
}

/// `DB` arguments computed from one dimension (the previous period, an
/// attribute) are followed element by element: only the cells whose source
/// is non-zero are visited, not every element of that dimension.
#[test]
fn computed_db_arguments_bound_sparsity() {
    use saltydb_core::{AttrValue, AttributeKind};
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let n = 3000;
    let mut ops = vec![
        Op::CreateDimension { name: "Product".into() },
        Op::CreateDimension { name: "Period".into() },
        Op::CreateDimension { name: "M".into() },
        Op::CreateDimension { name: "Group".into() },
        Op::CreateDimension { name: "SM".into() },
        add("Product", "TP", ElementType::Consolidated),
    ];
    for i in 0..n {
        ops.push(add("Product", &format!("p{i}"), ElementType::Numeric));
        ops.push(edge("Product", "TP", &format!("p{i}")));
    }
    // The months first: m1 is element 1 of the dimension.
    for i in 1..=12 {
        ops.push(add("Period", &format!("m{i}"), ElementType::Numeric));
    }
    ops.push(add("Period", "TY", ElementType::Consolidated));
    for i in 1..=12 {
        ops.push(edge("Period", "TY", &format!("m{i}")));
    }
    for m in ["Units", "Prev", "Pull"] {
        ops.push(add("M", m, ElementType::Numeric));
    }
    ops.push(add("Group", "g1", ElementType::Numeric));
    ops.push(add("Group", "g2", ElementType::Numeric));
    ops.push(add("SM", "Val", ElementType::Numeric));
    ops.push(Op::AddAttribute { dimension: "Product".into(), name: "Grp".into(), kind: AttributeKind::String });
    ops.push(Op::CreateCube { name: "Dst".into(), dimensions: vec!["Product".into(), "Period".into(), "M".into()] });
    ops.push(Op::CreateCube { name: "Src".into(), dimensions: vec!["Group".into(), "Period".into(), "SM".into()] });
    db.execute(ops).unwrap();
    let group = |p: &str, g: &str| Op::SetAttribute {
        dimension: "Product".into(),
        hierarchy: String::new(),
        element: p.into(),
        attribute: "Grp".into(),
        value: Some(AttrValue::Text(g.into())),
    };
    db.execute(vec![group("p5", "g1"), group("p6", "g1"), group("p7", "g1"), group("p9", "g2")]).unwrap();
    let model = db.model();
    let cell = |cube: &str, names: [&str; 3], v: f64| CellWrite {
        coords: model.resolve(model.cube(cube).unwrap(), &names.map(Into::into)).unwrap(),
        value: v.into(),
    };
    db.execute(vec![
        Op::WriteCells {
            cube: "Dst".into(),
            cells: vec![
                cell("Dst", ["p1", "m1", "Units"], 5.0),
                cell("Dst", ["p2", "m12", "Units"], 7.0),
                cell("Dst", ["p3", "m6", "Units"], 2.0),
            ],
        },
        Op::WriteCells {
            cube: "Src".into(),
            cells: vec![cell("Src", ["g1", "m3", "Val"], 10.0), cell("Src", ["g1", "m4", "Val"], 1.0)],
        },
    ])
    .unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Dst".into(),
        rules: Some(
            "['Prev'] = N: IF(DIMIX('Period', !Period) = 1, 0, DB('Dst', !Product, DIMNM('Period', DIMIX('Period', !Period) - 1), 'Units'));\n\
             ['Pull'] = N: DB('Src', ATTRS('Product', !Product, 'Grp'), !Period, 'Val');"
                .into(),
        ),
    }])
    .unwrap();
    let read = |p: &str, t: &str, m: &str| match db
        .read_cell("Dst", &[ElementSpec::new(p), ElementSpec::new(t), ElementSpec::new(m)])
        .unwrap()
    {
        saltydb_core::CellValue::Number(n) => n,
        other => panic!("{other:?}"),
    };
    assert_eq!((read("p1", "m2", "Prev"), read("p3", "m7", "Prev"), read("p6", "m3", "Pull")), (5.0, 2.0, 10.0));
    let _ = saltydb_core::rules::stats::take();
    // Units of m1 and m6 show a month later; m12 has no next month.
    assert_eq!(read("TP", "TY", "Prev"), 7.0);
    let s = saltydb_core::rules::stats::take();
    assert_eq!((s.consolidated_cells, s.dense_cells), (2, 0));
    // Three products of group g1, two months each.
    assert_eq!(read("TP", "TY", "Pull"), 33.0);
    let s = saltydb_core::rules::stats::take();
    assert_eq!((s.consolidated_cells, s.dense_cells), (6, 0));
}

/// A cube read through another cube's rules: its writes show in the rule
/// values two cubes away (caches follow every cube the rules lead to).
#[test]
fn caches_follow_cubes_read_through_other_rules() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = vec![
        Op::CreateDimension { name: "Item".into() },
        Op::CreateDimension { name: "V".into() },
        add("Item", "All", ElementType::Consolidated),
    ];
    for i in 0..4 {
        ops.push(add("Item", &format!("i{i}"), ElementType::Numeric));
        ops.push(edge("Item", "All", &format!("i{i}")));
    }
    for v in ["x", "y"] {
        ops.push(add("V", v, ElementType::Numeric));
    }
    for cube in ["Far", "Mid", "Near"] {
        ops.push(Op::CreateCube { name: cube.into(), dimensions: vec!["Item".into(), "V".into()] });
    }
    ops.push(Op::SetRules { cube: "Mid".into(), rules: Some("['y'] = N: DB('Far', !Item, 'x') * 2;".into()) });
    ops.push(Op::SetRules { cube: "Near".into(), rules: Some("['y'] = N: DB('Mid', !Item, 'y') + 1;".into()) });
    db.execute(ops).unwrap();
    let write = |item: &str, v: f64| {
        let model = db.model();
        let coords = model.resolve(model.cube("Far").unwrap(), &[item.into(), "x".into()]).unwrap();
        db.execute(vec![Op::WriteCells { cube: "Far".into(), cells: vec![CellWrite { coords, value: v.into() }] }])
            .unwrap();
    };
    let read = |cube: &str, item: &str| db.read_cell(cube, &[ElementSpec::new(item), ElementSpec::new("y")]).unwrap();
    write("i1", 5.0);
    assert_eq!(read("Near", "All"), saltydb_core::CellValue::Number(14.0));
    assert_eq!(read("Near", "i1"), saltydb_core::CellValue::Number(11.0));
    write("i1", 6.0);
    write("i2", 1.0);
    assert_eq!(read("Mid", "All"), saltydb_core::CellValue::Number(14.0));
    assert_eq!(read("Near", "i1"), saltydb_core::CellValue::Number(13.0));
    assert_eq!(read("Near", "All"), saltydb_core::CellValue::Number(18.0));
    // Rules two cubes away changing show too.
    db.execute(vec![Op::SetRules { cube: "Mid".into(), rules: Some("['y'] = N: DB('Far', !Item, 'x') * 10;".into()) }])
        .unwrap();
    assert_eq!(read("Near", "All"), saltydb_core::CellValue::Number(74.0));
}

/// How the engine treats each leaf statement is reported for diagnostics.
#[test]
fn statements_are_classified() {
    use saltydb_core::rules::{describe, Sparsity};
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build(&db, 3);
    set_rules(
        &db,
        Some(
            "['Revenue'] = N: ['Units'] * 2;\n\
             ['Fixed'] = N: ['Units'] * ['Price'];\n\
             ['Kept'] = N: STET;\n\
             ['Double'] = N: IF(['Units'] < 10, 1, 0);\n\
             ['Ext'] = N: DB('Sales', DIMNM('Item', DIMIX('Item', !Item) - 1), 'Units') * ['Price'];\n\
             ['Ext'] = C: 1;",
        ),
    );
    let model = db.model();
    let cube = model.cube("Sales").unwrap();
    let compiled = model.compiled_rules(cube).unwrap();
    let got: Vec<(usize, Sparsity, bool, bool)> = describe(cube, compiled.as_ref().as_ref().unwrap())
        .into_iter()
        .map(|s| (s.line, s.sparsity, s.kernel, s.reads_own_cube))
        .collect();
    assert_eq!(
        got,
        vec![
            (1, Sparsity::ClosedForm, true, false),
            (2, Sparsity::Sources, true, false),
            (3, Sparsity::Stored, true, false),
            (4, Sparsity::Dense, true, false),
            (5, Sparsity::Sources, true, true),
        ]
    );
}

/// Mirrors between two dimensions sharing element names (receivables seen
/// from the partner's payables) and a plug consolidate like their leaves.
#[test]
fn mirrored_references_consolidate() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = vec![
        Op::CreateDimension { name: "Entity".into() },
        Op::CreateDimension { name: "Partner".into() },
        Op::CreateDimension { name: "ICM".into() },
    ];
    ops.push(add("Entity", "Group", ElementType::Consolidated));
    ops.push(add("Partner", "AllPartners", ElementType::Consolidated));
    for e in ["E1", "E2", "E3"] {
        ops.push(add("Entity", e, ElementType::Numeric));
        ops.push(edge("Entity", "Group", e));
        ops.push(add("Partner", e, ElementType::Numeric));
        ops.push(edge("Partner", "AllPartners", e));
    }
    for m in ["Rec", "Pay", "Mirror", "Plug"] {
        ops.push(add("ICM", m, ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "IC".into(), dimensions: vec!["Entity".into(), "Partner".into(), "ICM".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let c = model.cube("IC").unwrap();
    let cell = |e: &str, p: &str, m: &str, v: f64| CellWrite {
        coords: model.resolve(c, &[e.into(), p.into(), m.into()]).unwrap(),
        value: v.into(),
    };
    db.execute(vec![Op::WriteCells {
        cube: "IC".into(),
        cells: vec![
            cell("E1", "E2", "Rec", 100.0),
            cell("E2", "E1", "Pay", 90.0),
            cell("E1", "E3", "Rec", 50.0),
            cell("E3", "E1", "Pay", 50.0),
            cell("E2", "E3", "Rec", 30.0),
            cell("E3", "E2", "Pay", 45.0),
        ],
    }])
    .unwrap();
    db.execute(vec![Op::SetRules {
        cube: "IC".into(),
        rules: Some("['Mirror'] = N: DB('IC', !Partner, !Entity, 'Pay');\n['Plug'] = N: ['Rec'] - ['Mirror'];".into()),
    }])
    .unwrap();
    let read = |e: &str, p: &str, m: &str| match db
        .read_cell("IC", &[ElementSpec::new(e), ElementSpec::new(p), ElementSpec::new(m)])
        .unwrap()
    {
        saltydb_core::CellValue::Number(n) => n,
        other => panic!("{other:?}"),
    };
    assert_eq!(read("E1", "E2", "Mirror"), 90.0);
    assert_eq!(read("E1", "E2", "Plug"), 10.0);
    assert_eq!(read("Group", "AllPartners", "Mirror"), 185.0);
    assert_eq!(read("Group", "E2", "Plug"), 10.0);
    assert_eq!(read("Group", "AllPartners", "Plug"), -5.0);
}

/// `ConsolidatedAvg`, `ConsolidatedCount`, `ConsolidatedMin`, `ConsolidatedMax`
/// and `ConsolidatedCountUnique` work over the leaf cells under a cell:
/// stored and rule-calculated, weighted or not, with or without the empty
/// ones.
#[test]
fn consolidated_functions_over_leaf_cells() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "Shop".into() }, Op::CreateDimension { name: "Figure".into() }];
    ops.push(add("Shop", "All", ElementType::Consolidated));
    ops.push(add("Shop", "Net", ElementType::Consolidated));
    for i in 0..6 {
        ops.push(add("Shop", &format!("s{i}"), ElementType::Numeric));
        ops.push(edge("Shop", "All", &format!("s{i}")));
    }
    // Net = s0 - s1.
    ops.push(edge("Shop", "Net", "s0"));
    ops.push(Op::AddEdge {
        dimension: "Shop".into(),
        hierarchy: String::new(),
        parent: "Net".into(),
        child: "s1".into(),
        weight: -1.0,
    });
    for m in [
        "Score",
        "Twice",
        "Avg",
        "AvgAll",
        "Count",
        "CountAll",
        "Min",
        "MinAll",
        "Max",
        "Unique",
        "UniqueAll",
        "Weighted",
        "TwiceAvg",
    ] {
        ops.push(add("Figure", m, ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "Survey".into(), dimensions: vec!["Shop".into(), "Figure".into()] });
    db.execute(ops).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Survey".into(),
        rules: Some(
            "SKIPCHECK;
['Twice'] = N: ['Score'] * 2;
['Avg'] = C: ConsolidatedAvg(2, 'Survey', !Shop, 'Score');
['AvgAll'] = C: ConsolidatedAvg(0, 'Survey', !Shop, 'Score');
['Count'] = C: ConsolidatedCount(2, 'Survey', !Shop, 'Score');
['CountAll'] = C: ConsolidatedCount(0, 'Survey', !Shop, 'Score');
['Min'] = C: ConsolidatedMin(2, 'Survey', !Shop, 'Score');
['MinAll'] = C: ConsolidatedMin(0, 'Survey', !Shop, 'Score');
['Max'] = C: ConsolidatedMax(2, 'Survey', !Shop, 'Score');
['Unique'] = C: ConsolidatedCountUnique(2, 'Shop', 'Survey', !Shop, 'Score');
['UniqueAll'] = C: ConsolidatedCountUnique(0, 'Shop', 'Survey', !Shop, 'Score');
['Weighted'] = C: ConsolidatedAvg(3, 'Survey', !Shop, 'Score');
['TwiceAvg'] = C: ConsolidatedAvg(2, 'Survey', !Shop, 'Twice');
"
            .into(),
        ),
    }])
    .unwrap();
    let put = |shop: &str, v: f64| {
        let model = db.model();
        let c = model.cube("Survey").unwrap();
        let coords = model.resolve(c, &[shop.into(), "Score".into()]).unwrap();
        db.execute(vec![Op::WriteCells { cube: "Survey".into(), cells: vec![CellWrite { coords, value: v.into() }] }])
            .unwrap();
    };
    let get = |shop: &str, m: &str| {
        db.read_cell("Survey", &[ElementSpec::new(shop), ElementSpec::new(m)]).unwrap().as_number().unwrap()
    };
    // Nothing stored yet.
    assert_eq!(get("All", "Avg"), 0.0);
    assert_eq!(get("All", "Count"), 0.0);
    assert_eq!(get("All", "CountAll"), 6.0);
    put("s0", 8.0);
    put("s1", 2.0);
    put("s3", 5.0);
    assert_eq!(get("All", "Avg"), 5.0);
    assert_eq!(get("All", "AvgAll"), 2.5);
    assert_eq!(get("All", "Count"), 3.0);
    assert_eq!(get("All", "CountAll"), 6.0);
    assert_eq!(get("All", "Min"), 2.0);
    assert_eq!(get("All", "MinAll"), 0.0);
    assert_eq!(get("All", "Max"), 8.0);
    assert_eq!(get("All", "Unique"), 3.0);
    assert_eq!(get("All", "UniqueAll"), 6.0);
    // Rule-calculated leaves count like stored ones.
    assert_eq!(get("All", "TwiceAvg"), 10.0);
    // Weighted: Net = s0 - s1, two cells.
    assert_eq!(get("Net", "Avg"), 5.0);
    assert_eq!(get("Net", "Weighted"), 3.0);
    // The figures follow the data.
    put("s5", 1.0);
    assert_eq!(get("All", "Avg"), 4.0);
    assert_eq!(get("All", "Count"), 4.0);
    assert_eq!(get("All", "Min"), 1.0);
    put("s5", 0.0);
    assert_eq!(get("All", "Count"), 3.0);
    // An unknown function is still an error.
    let errors = saltydb_core::rules::check(
        "['Avg'] = C: ConsolidatedMedian(2, 'Survey', !Shop, 'Score');",
        &db.model(),
        db.model().cube("Survey").unwrap(),
    );
    assert!(!errors.is_empty());
}

/// A rule consolidated over a store large enough for the parallel scan, in
/// a cube of six dimensions (its keys are packed by the store's bits per
/// position, not 32 each): the total is the sum worked out here, and a
/// part of the cube gives its part of it.
#[test]
fn rule_totals_in_a_wide_cube() {
    use saltydb_core::{CellValue, CellWrite};
    let dir = tempfile::tempdir().unwrap();
    let mut c = saltydb_core::DatabaseConfig::in_dir("W", dir.path());
    c.storage.sync_mode = saltydb_core::config::SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = Vec::new();
    let sizes = [("P", 300usize), ("Q", 300), ("X", 3), ("Y", 2), ("Z", 2)];
    for (d, n) in sizes {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(Op::AddElement {
            dimension: d.into(),
            hierarchy: String::new(),
            name: "All".into(),
            element_type: ElementType::Consolidated,
        });
        for i in 0..n {
            ops.push(Op::AddElement {
                dimension: d.into(),
                hierarchy: String::new(),
                name: format!("{d}{i}"),
                element_type: ElementType::Numeric,
            });
            ops.push(Op::AddEdge {
                dimension: d.into(),
                hierarchy: String::new(),
                parent: "All".into(),
                child: format!("{d}{i}"),
                weight: 1.0,
            });
        }
    }
    ops.push(Op::CreateDimension { name: "F".into() });
    for m in ["Units", "Price", "Revenue"] {
        ops.push(Op::AddElement {
            dimension: "F".into(),
            hierarchy: String::new(),
            name: m.into(),
            element_type: ElementType::Numeric,
        });
    }
    ops.push(Op::CreateCube {
        name: "Wide".into(),
        dimensions: vec!["P".into(), "Q".into(), "X".into(), "Y".into(), "Z".into(), "F".into()],
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Wide").unwrap().clone();
    let id = |pos: usize, name: &str| {
        let mut spec: Vec<saltydb_core::ElementSpec> =
            vec!["P0".into(), "Q0".into(), "X0".into(), "Y0".into(), "Z0".into(), "Units".into()];
        spec[pos] = name.into();
        model.resolve(&cube, &spec).unwrap()[pos]
    };
    let ids: Vec<Vec<u32>> =
        sizes.iter().enumerate().map(|(pos, (d, n))| (0..*n).map(|i| id(pos, &format!("{d}{i}"))).collect()).collect();
    let (units, price) = (id(5, "Units"), id(5, "Price"));
    let mut seed = 11u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    // 90,000 addresses, each with units and a price: 180,000 cells or so.
    let mut values: std::collections::HashMap<Vec<u32>, (f64, f64)> = std::collections::HashMap::new();
    for _ in 0..90_000 {
        let at: Vec<u32> = ids.iter().map(|d| d[rnd(d.len())]).collect();
        values.insert(at, ((rnd(9) + 1) as f64, (rnd(4) + 1) as f64));
    }
    let mut cells = Vec::new();
    for (at, (u, p)) in &values {
        for (m, v) in [(units, *u), (price, *p)] {
            let mut coords = at.clone();
            coords.push(m);
            cells.push(CellWrite { coords, value: CellValue::Number(v) });
        }
    }
    for chunk in cells.chunks(40_000) {
        db.execute(vec![Op::WriteCells { cube: "Wide".into(), cells: chunk.to_vec() }]).unwrap();
    }
    db.execute(vec![Op::SetRules {
        cube: "Wide".into(),
        rules: Some("['Revenue'] = N: ['Units'] * ['Price'];\n".into()),
    }])
    .unwrap();
    drop(model);
    let read = |x: &str| {
        db.read_cell("Wide", &["All".into(), "All".into(), x.into(), "All".into(), "All".into(), "Revenue".into()])
            .unwrap()
            .as_number()
            .unwrap()
    };
    let x1 = ids[2][1];
    let want_all: f64 = values.values().map(|(u, p)| u * p).sum();
    let want_x1: f64 = values.iter().filter(|(at, _)| at[2] == x1).map(|(_, (u, p))| u * p).sum();
    assert_eq!(read("All"), want_all);
    assert_eq!(read("X1"), want_x1);
    assert!(want_x1 > 0.0 && want_x1 < want_all);
}

/// A consolidation of a rule that reads another cube stays right through a
/// run of writes to that other cube alone (each read brings the kept value
/// up to date from the read before it), to this cube, and to both.
#[test]
fn consolidation_follows_writes_to_the_cube_its_rule_reads() {
    use saltydb_core::CellValue;
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = Vec::new();
    for d in ["Acct", "Site"] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, "All", ElementType::Consolidated));
        for i in 0..40 {
            ops.push(add(d, &format!("{d}{i}"), ElementType::Numeric));
            ops.push(edge(d, "All", &format!("{d}{i}")));
        }
    }
    ops.push(Op::CreateDimension { name: "Fig".into() });
    for m in ["Units", "Value"] {
        ops.push(add("Fig", m, ElementType::Numeric));
    }
    ops.push(Op::CreateDimension { name: "RateFig".into() });
    ops.push(add("RateFig", "Rate", ElementType::Numeric));
    ops.push(Op::CreateCube { name: "Stock".into(), dimensions: vec!["Acct".into(), "Site".into(), "Fig".into()] });
    ops.push(Op::CreateCube { name: "Rates".into(), dimensions: vec!["Acct".into(), "RateFig".into()] });
    db.execute(ops).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Stock".into(),
        rules: Some("['Value'] = N: ['Units'] * DB('Rates', !Acct, 'Rate');\n".into()),
    }])
    .unwrap();
    let mut units = vec![vec![0.0f64; 40]; 40];
    let mut rates = vec![0.0f64; 40];
    let mut seed = 21u64;
    let mut rnd = |n: usize| {
        seed = saltydb_core::xorshift(seed);
        (seed % n as u64) as usize
    };
    let total = |db: &Database| {
        db.read_cell("Stock", &["All".into(), "All".into(), "Value".into()]).unwrap().as_number().unwrap()
    };
    let want = |units: &[Vec<f64>], rates: &[f64]| -> f64 {
        units.iter().zip(rates).map(|(row, r)| row.iter().sum::<f64>() * r).sum()
    };
    for round in 0..120 {
        // Rates alone for the first rounds, then units, then both.
        if round < 60 || round % 2 == 0 {
            let a = rnd(40);
            rates[a] = rnd(5) as f64;
            db.write_cell("Rates", &[format!("Acct{a}").as_str().into(), "Rate".into()], CellValue::Number(rates[a]))
                .unwrap();
        }
        if round >= 40 {
            let (a, s) = (rnd(40), rnd(40));
            units[a][s] = rnd(7) as f64;
            db.write_cell(
                "Stock",
                &[format!("Acct{a}").as_str().into(), format!("Site{s}").as_str().into(), "Units".into()],
                CellValue::Number(units[a][s]),
            )
            .unwrap();
        }
        assert_eq!(total(&db), want(&units, &rates), "round {round}");
    }
    assert!(total(&db) > 0.0);
}

/// Requests for the same consolidations at once (one works them out, the
/// others wait for it) all get the right values: a single total, a grid of
/// totals, and totals that differ per thread, over and over after writes.
#[test]
fn concurrent_requests_for_the_same_consolidations_agree() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build(&db, 400);
    db.execute(vec![Op::SetRules {
        cube: "Sales".into(),
        rules: Some("['Revenue'] = N: IF(['Units'] > 3, ['Units'] * ['Price'], ['Price']);\n".into()),
    }])
    .unwrap();
    let mut units = vec![0.0f64; 400];
    for i in 0..400 {
        units[i] = (i % 9) as f64;
        db.write_cell("Sales", &[format!("i{i}").as_str().into(), "Units".into()], units[i]).unwrap();
        db.write_cell("Sales", &[format!("i{i}").as_str().into(), "Price".into()], 2.0).unwrap();
    }
    let want = |units: &[f64], range: std::ops::Range<usize>| -> f64 {
        range.map(|i| if units[i] > 3.0 { units[i] * 2.0 } else { 2.0 }).sum()
    };
    for round in 0..25 {
        units[round] += 5.0;
        db.write_cell("Sales", &[format!("i{round}").as_str().into(), "Units".into()], units[round]).unwrap();
        let (db, units) = (&db, &units);
        std::thread::scope(|s| {
            for thread in 0..8usize {
                s.spawn(move || {
                    let total =
                        db.read_cell("Sales", &["Total".into(), "Revenue".into()]).unwrap().as_number().unwrap();
                    assert_eq!(total, want(units, 0..400), "round {round}, thread {thread}");
                    // A cell of its own beside the shared one.
                    let own = db
                        .read_cell("Sales", &[format!("i{}", thread * 7).as_str().into(), "Revenue".into()])
                        .unwrap()
                        .as_number()
                        .unwrap();
                    assert_eq!(own, want(units, thread * 7..thread * 7 + 1));
                });
            }
        });
    }
}

/// A large block of cells of a cube with rules is read as each cell is
/// read by itself: stored leaves, rule leaves (a product, a condition that
/// falls back to the stored value, a reference to a total), totals and
/// string cells, in the order asked for and in another.
#[test]
fn blocks_of_cells_read_as_single_cells_do() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let n = 90usize;
    let mut ops = Vec::new();
    for d in ["Row", "Col"] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, &format!("Every{d}"), ElementType::Consolidated));
        for i in 0..n {
            ops.push(add(d, &format!("{d}{i}"), ElementType::Numeric));
            ops.push(edge(d, &format!("Every{d}"), &format!("{d}{i}")));
        }
    }
    ops.push(Op::CreateDimension { name: "Fig".into() });
    for m in ["Units", "Price", "Revenue", "Capped", "Mean"] {
        ops.push(add("Fig", m, ElementType::Numeric));
    }
    ops.push(add("Fig", "Note", ElementType::String));
    ops.push(Op::CreateCube { name: "Block".into(), dimensions: vec!["Row".into(), "Col".into(), "Fig".into()] });
    db.execute(ops).unwrap();
    let m = db.model();
    let cube = m.cube("Block").unwrap().clone();
    let at = |r: &str, c: &str, f: &str| m.resolve(&cube, &[r.into(), c.into(), f.into()]).unwrap();
    let mut cells = Vec::new();
    for r in 0..n {
        for c in 0..n {
            if (r * 7 + c * 3) % 4 != 0 {
                cells.push(CellWrite {
                    coords: at(&format!("Row{r}"), &format!("Col{c}"), "Units"),
                    value: ((r + c) as f64 + 1.0).into(),
                });
                cells.push(CellWrite {
                    coords: at(&format!("Row{r}"), &format!("Col{c}"), "Price"),
                    value: (1.5 + (c % 5) as f64).into(),
                });
            }
            if (r + c) % 9 == 0 {
                cells.push(CellWrite {
                    coords: at(&format!("Row{r}"), &format!("Col{c}"), "Capped"),
                    value: 7.25.into(),
                });
                cells.push(CellWrite {
                    coords: at(&format!("Row{r}"), &format!("Col{c}"), "Note"),
                    value: format!("n{r}-{c}").into(),
                });
            }
        }
    }
    drop(m);
    db.execute(vec![Op::WriteCells { cube: "Block".into(), cells }]).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "Block".into(),
        rules: Some(
            "['Revenue'] = N: ['Units'] * ['Price'];\n\
             ['Capped'] = N: IF(['Units'] > 60, 60 * ['Price'], STET);\n\
             ['Mean'] = N: ['EveryCol', 'Units'] / 90;\n"
                .into(),
        ),
    }])
    .unwrap();
    let m = db.model();
    let cube = m.cube("Block").unwrap().clone();
    let mut coords: Vec<Vec<u32>> = Vec::new();
    for f in ["Units", "Revenue", "Capped", "Mean", "Note", "Price"] {
        for r in 0..n {
            for c in 0..n {
                coords.push(
                    m.resolve(&cube, &[format!("Row{r}").as_str().into(), format!("Col{c}").as_str().into(), f.into()])
                        .unwrap(),
                );
            }
        }
        coords.push(m.resolve(&cube, &["EveryRow".into(), "EveryCol".into(), f.into()]).unwrap());
        coords.push(m.resolve(&cube, &["Row3".into(), "EveryCol".into(), f.into()]).unwrap());
    }
    let single: Vec<saltydb_core::CellValue> = coords.iter().map(|c| m.read_cell(&cube, c).unwrap()).collect();
    assert!(coords.len() > 40_000, "enough for the kernels, on several threads");
    let check = |order: &[usize]| {
        let refs: Vec<&[u32]> = order.iter().map(|&i| coords[i].as_slice()).collect();
        let block = m.read_many(&cube, &refs).unwrap();
        for (&i, v) in order.iter().zip(&block) {
            match (v, &single[i]) {
                (saltydb_core::CellValue::Number(a), saltydb_core::CellValue::Number(b)) => {
                    assert!((a - b).abs() <= 1e-9 * b.abs().max(1.0), "{:?}: {a} against {b}", coords[i])
                }
                (a, b) => assert_eq!(a, b, "{:?}", coords[i]),
            }
        }
    };
    let forward: Vec<usize> = (0..coords.len()).collect();
    check(&forward);
    let mut scattered = forward.clone();
    let mut seed = 11u64;
    for i in (1..scattered.len()).rev() {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        scattered.swap(i, (seed >> 33) as usize % (i + 1));
    }
    check(&scattered);
    // The rules do what they say (not both sides wrong alike).
    let value = |r: &str, c: &str, f: &str| match m
        .read_cell(&cube, &m.resolve(&cube, &[r.into(), c.into(), f.into()]).unwrap())
        .unwrap()
    {
        saltydb_core::CellValue::Number(x) => x,
        other => panic!("{other:?}"),
    };
    assert_eq!(value("Row1", "Col1", "Revenue"), 3.0 * 2.5);
    assert_eq!(value("Row80", "Col81", "Capped"), 60.0 * 2.5);
    assert_eq!(value("Row0", "Col9", "Capped"), 7.25);
    assert!(value("Row3", "Col0", "Mean") > 0.0);
}

/// A rule that reads another cube by one of the reading cube's dimensions
/// can make every combination of the others non-zero: a cost per product,
/// read at every entity and customer, is 300 x 400 x 400 = 48M cells. A total
/// of what it is multiplied by is bounded by the multiplier's cells instead
/// (the candidates of the cost alone are not listed: listing them asked for
/// the space of all of them at once, and on a larger cube for a terabyte).
#[test]
fn rules_reading_another_cube_widely_are_bounded_by_the_other_factor() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let mut ops = Vec::new();
    for (d, n) in [("Prod", 300usize), ("Ent", 400), ("Cust", 400)] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(add(d, &format!("All {d}"), ElementType::Consolidated));
        for i in 0..n {
            ops.push(add(d, &format!("{d}{i}"), ElementType::Numeric));
            ops.push(edge(d, &format!("All {d}"), &format!("{d}{i}")));
        }
    }
    for (d, ms) in [("Fig", &["Units", "Cost", "COGS"][..]), ("PriceFig", &["StdCost"][..])] {
        ops.push(Op::CreateDimension { name: d.into() });
        for m in ms {
            ops.push(add(d, m, ElementType::Numeric));
        }
    }
    ops.push(Op::CreateCube { name: "Prices".into(), dimensions: vec!["Prod".into(), "PriceFig".into()] });
    ops.push(Op::CreateCube {
        name: "Orders".into(),
        dimensions: vec!["Prod".into(), "Ent".into(), "Cust".into(), "Fig".into()],
    });
    db.execute(ops).unwrap();
    for p in 0..300 {
        db.write_cell("Prices", &[format!("Prod{p}").as_str().into(), "StdCost".into()], (p % 7 + 1) as f64).unwrap();
    }
    let mut expected = 0.0;
    for i in 0..500usize {
        let (p, e, c) = (i * 7 % 300, i * 13 % 400, i * 29 % 400);
        let at: Vec<ElementSpec> = vec![
            format!("Prod{p}").as_str().into(),
            format!("Ent{e}").as_str().into(),
            format!("Cust{c}").as_str().into(),
            "Units".into(),
        ];
        db.write_cell("Orders", &at, 2.0).unwrap();
        expected += 2.0 * (p % 7 + 1) as f64;
    }
    db.execute(vec![Op::SetRules {
        cube: "Orders".into(),
        rules: Some("['Cost'] = N: DB('Prices', !Prod, 'StdCost');\n['COGS'] = N: ['Units'] * ['Cost'];\n".into()),
    }])
    .unwrap();
    let total = |m: &str| {
        db.read_cell("Orders", &["All Prod".into(), "All Ent".into(), "All Cust".into(), m.into()])
            .unwrap()
            .as_number()
            .unwrap()
    };
    let started = std::time::Instant::now();
    assert_eq!(total("COGS"), expected);
    assert!(started.elapsed() < std::time::Duration::from_secs(20), "{:?}", started.elapsed());
}

/// Date functions in rules: DAYNO of a date string, the year of the date
/// DATE gives back, a date made by DATES.
#[test]
fn rules_compute_with_dates() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    build(&db, 2);
    set_rules(
        &db,
        Some(
            "SKIPCHECK;
['Fixed'] = N: DAYNO('98-03-26');
['Kept'] = N: YEAR(DATE(['Units'], 1));
['Double'] = N: DAYNO(DATES(2024, 2, 29)) - DAYNO('2024-01-01');
",
        ),
    );
    write(&db, "Sales", "i0", "Units", 13964.0);
    assert_eq!(num(&db, "i0", "Fixed"), 13964.0);
    assert_eq!(num(&db, "i0", "Kept"), 1998.0);
    assert_eq!(num(&db, "i0", "Double"), 59.0);
}

/// Rules nested past a depth are refused, not followed until the stack
/// runs out (which would end the server).
#[test]
fn deeply_nested_rules_are_refused() {
    let deep = |n: usize| format!("['a'] = N: {}1{};", "(".repeat(n), ")".repeat(n));
    let run = |text: String| {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || saltydb_core::rules::parser::parse(&text).map(|_| ()).map_err(|e| e.message))
            .unwrap()
            .join()
            .unwrap()
    };
    assert!(run(deep(30)).is_ok());
    assert!(run(deep(100_000)).is_err_and(|m| m.contains("nested too deeply")));
    assert!(run(format!("['a'] = N: {}1;", "-".repeat(100_000))).is_err_and(|m| m.contains("nested too deeply")));
}

/// Operators in a row read into a tree as deep as the row is long: a long
/// row is worked out, one past the limit refused (as is a row of `~` or
/// `^`, which the reader itself follows a call at a time).
#[test]
fn long_operator_chains_are_refused() {
    let run = |text: String| {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || saltydb_core::rules::parser::parse(&text).map(|_| ()).map_err(|e| e.message))
            .unwrap()
            .join()
            .unwrap()
    };
    for (unit, n) in [("+1", 200_000), ("*1", 200_000), ("|'a'", 200_000)] {
        let text = if unit == "|'a'" {
            format!("['a'] = S: 'a'{};", unit.repeat(n))
        } else {
            format!("['a'] = N: 1{};", unit.repeat(n))
        };
        assert!(run(text).is_err_and(|m| m.contains("too many operators")), "{unit}");
    }
    assert!(run(format!("['a'] = N: IF(1=1{}, 1, 0);", " & 1=1".repeat(200_000)))
        .is_err_and(|m| m.contains("too many operators")));
    assert!(run(format!("['a'] = N: (1{}){};", "+1".repeat(1200), "+1".repeat(1200)))
        .is_err_and(|m| m.contains("too many operators")));
    assert!(run(format!("['a'] = N: IF({}1=1, 1, 0);", "~".repeat(200_000)))
        .is_err_and(|m| m.contains("nested too deeply")));
    assert!(run(format!("['a'] = N: 2{};", "^2".repeat(200_000))).is_err_and(|m| m.contains("too many operators")));

    // Up to the limit: read and worked out, on a stack the size of a request's.
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(|| {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(cfg(dir.path())).unwrap();
            build(&db, 2);
            set_rules(
                &db,
                Some(&format!(
                    "SKIPCHECK;\n['Fixed'] = N: 1{};\n['Kept'] = N: ['Units']{};\n",
                    "+1".repeat(1999),
                    " * (1 + 1 - 1)".repeat(600)
                )),
            );
            write(&db, "Sales", "i0", "Units", 7.0);
            assert_eq!(num(&db, "i0", "Fixed"), 2000.0);
            assert_eq!(num(&db, "i0", "Kept"), 7.0);
            assert_eq!(num(&db, "Total", "Fixed"), 4000.0);
        })
        .unwrap()
        .join()
        .unwrap();
}

/// A running balance (this period's = movements + the previous period's own)
/// over many items of which few hold anything: a total visits the items that
/// do, period by period, not every cell of its area. The previous period is
/// an attribute, read with `ATTRS` or through the attributes' cube.
#[test]
fn running_balances_over_sparse_items_stay_sparse() {
    use saltydb_core::{AttrValue, AttributeKind};
    for prev in ["ATTRS('Span', !Span, 'Before')", "DB('}ElementAttributes_Span', !Span, 'Before')"] {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(cfg(dir.path())).unwrap();
        let (items, spans) = (20_000usize, 24usize);
        let mut ops = vec![
            Op::CreateDimension { name: "Crate".into() },
            Op::CreateDimension { name: "Span".into() },
            Op::CreateDimension { name: "Tally".into() },
            add("Crate", "Every", ElementType::Consolidated),
            add("Span", "Whole", ElementType::Consolidated),
        ];
        for i in 0..items {
            ops.push(add("Crate", &format!("c{i}"), ElementType::Numeric));
            ops.push(edge("Crate", "Every", &format!("c{i}")));
        }
        for i in 0..spans {
            ops.push(add("Span", &format!("s{i}"), ElementType::Numeric));
            ops.push(edge("Span", "Whole", &format!("s{i}")));
        }
        for m in ["In", "Out", "Held"] {
            ops.push(add("Tally", m, ElementType::Numeric));
        }
        ops.push(Op::AddAttribute { dimension: "Span".into(), name: "Before".into(), kind: AttributeKind::String });
        ops.push(Op::CreateCube {
            name: "Stock".into(),
            dimensions: vec!["Crate".into(), "Span".into(), "Tally".into()],
        });
        db.execute(ops).unwrap();
        let before = (1..spans)
            .map(|i| Op::SetAttribute {
                dimension: "Span".into(),
                hierarchy: String::new(),
                element: format!("s{i}"),
                attribute: "Before".into(),
                value: Some(AttrValue::Text(format!("s{}", i - 1))),
            })
            .collect();
        db.execute(before).unwrap();
        let model = db.model();
        let cube = model.cube("Stock").unwrap();
        // 40 crates hold something: 10 in at one span, 4 out two spans later.
        let mut cells = Vec::new();
        let mut expected = 0.0;
        for k in 0..40usize {
            let (c, at) = (format!("c{}", k * 487), k % 20);
            let mut put = |s: usize, m: &str, v: f64| {
                cells.push(CellWrite {
                    coords: model
                        .resolve(cube, &[c.as_str().into(), format!("s{s}").as_str().into(), m.into()])
                        .unwrap(),
                    value: v.into(),
                })
            };
            put(at, "In", 10.0);
            put(at + 2, "Out", 4.0);
            // Held: 10 for two spans, then 6 to the end.
            expected += 10.0 * 2.0 + 6.0 * (spans - at - 2) as f64;
        }
        db.execute(vec![Op::WriteCells { cube: "Stock".into(), cells }]).unwrap();
        db.execute(vec![Op::SetRules {
            cube: "Stock".into(),
            rules: Some(format!("['Held'] = N: ['In'] - ['Out'] + DB('Stock', !Crate, {prev}, 'Held');")),
        }])
        .unwrap();
        let read = |c: &str, s: &str| match db
            .read_cell("Stock", &[ElementSpec::new(c), ElementSpec::new(s), ElementSpec::new("Held")])
            .unwrap()
        {
            saltydb_core::CellValue::Number(n) => n,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            (read("c487", "s1"), read("c487", "s2"), read("c487", "s3"), read("c1", "s9")),
            (10.0, 10.0, 6.0, 0.0),
            "{prev}"
        );
        let _ = saltydb_core::rules::stats::take();
        let started = std::time::Instant::now();
        assert_eq!(read("Every", "Whole"), expected, "{prev}");
        let s = saltydb_core::rules::stats::take();
        // 40 crates over at most 24 spans, of 480,000 cells.
        assert_eq!(s.dense_cells, 0, "{prev}: {s:?}");
        assert!(s.consolidated_cells <= 40 * spans as u64, "{prev}: {s:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "{prev}: {:?}", started.elapsed());
    }
}

/// A total in closed form reads the leaves its statements do not give in
/// closed form as one block: each of them reads a total of its own cube,
/// which was a consolidation of its own when the leaves were read one at a
/// time.
#[test]
fn leaves_a_closed_form_reads_are_read_together() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let yards = 3_000usize;
    let mut ops = vec![
        Op::CreateDimension { name: "Yard".into() },
        Op::CreateDimension { name: "Lane".into() },
        Op::CreateDimension { name: "Gauge".into() },
        add("Yard", "AllYards", ElementType::Consolidated),
    ];
    for i in 0..yards {
        ops.push(add("Yard", &format!("y{i}"), ElementType::Numeric));
        ops.push(edge("Yard", "AllYards", &format!("y{i}")));
    }
    for l in ["a", "b", "c"] {
        ops.push(add("Lane", l, ElementType::Numeric));
    }
    ops.push(add("Lane", "Pair", ElementType::Consolidated));
    ops.push(add("Lane", "AllLanes", ElementType::Consolidated));
    ops.extend([edge("Lane", "Pair", "a"), edge("Lane", "Pair", "b"), edge("Lane", "AllLanes", "Pair")]);
    ops.push(edge("Lane", "AllLanes", "c"));
    for g in ["Ours", "Theirs"] {
        ops.push(add("Gauge", g, ElementType::Numeric));
    }
    ops.push(add("Gauge", "Gap", ElementType::Consolidated));
    ops.push(edge("Gauge", "Gap", "Ours"));
    ops.push(Op::AddEdge {
        dimension: "Gauge".into(),
        hierarchy: String::new(),
        parent: "Gap".into(),
        child: "Theirs".into(),
        weight: -1.0,
    });
    ops.push(Op::CreateCube { name: "Siding".into(), dimensions: vec!["Yard".into(), "Lane".into(), "Gauge".into()] });
    db.execute(ops).unwrap();
    let m = db.model();
    let cube = m.cube("Siding").unwrap().clone();
    let at =
        |y: usize, l: &str, g: &str| m.resolve(&cube, &[format!("y{y}").as_str().into(), l.into(), g.into()]).unwrap();
    let mut cells = Vec::new();
    for y in 0..yards {
        cells.push(CellWrite { coords: at(y, "a", "Ours"), value: (y as f64 + 1.0).into() });
        cells.push(CellWrite { coords: at(y, "b", "Ours"), value: 2.0.into() });
        if y % 3 == 0 {
            cells.push(CellWrite { coords: at(y, "c", "Theirs"), value: 0.5.into() });
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Siding".into(), cells }]).unwrap();
    // What lane c holds of ours is what the pair leaves of 5,000.
    db.execute(vec![Op::SetRules {
        cube: "Siding".into(),
        rules: Some(
            "['c', 'Ours'] = N: IF(['Theirs'] > 1000000, STET, 5000 - DB('Siding', !Yard, 'Pair', 'Ours'));".into(),
        ),
    }])
    .unwrap();
    let m = db.model();
    let cube = m.cube("Siding").unwrap().clone();
    let grid: Vec<_> = (0..yards)
        .map(|y| m.resolve(&cube, &[format!("y{y}").as_str().into(), "AllLanes".into(), "Gap".into()]).unwrap())
        .collect();
    let refs: Vec<&[_]> = grid.iter().map(|c| &c[..]).collect();
    let _ = saltydb_core::rules::stats::take();
    let values = m.read_many(&cube, &refs).unwrap();
    let s = saltydb_core::rules::stats::take();
    for (y, v) in values.iter().enumerate() {
        let expected = 5000.0 - if y % 3 == 0 { 0.5 } else { 0.0 };
        assert_eq!(*v, saltydb_core::CellValue::Number(expected), "y{y}");
    }
    // (One at a time: a read and a consolidation for each of the 3,000.)
    assert!(s.reads < 100, "{s:?}");
    // The cells one by one give the same.
    for y in [0usize, 1, 2999] {
        let v = db
            .read_cell(
                "Siding",
                &[ElementSpec::new(format!("y{y}")), ElementSpec::new("AllLanes"), ElementSpec::new("Gap")],
            )
            .unwrap();
        assert_eq!(v, values[y], "y{y}");
    }
}

/// Rules set again to a text that calculates the same (a comment, spacing
/// or the feeders edited) keep what was worked out from them: a total read
/// again is answered from the cache of rule totals, not summed again. The
/// text read back is the new one, and an edit to the calculation, or to
/// the feeders that stops the rules compiling, is worked out afresh.
#[test]
fn rules_set_again_without_a_calculation_change_keep_their_totals() {
    use saltydb_core::rules::stats;
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let n = 30;
    build(&db, n);
    for i in 0..n {
        write(&db, "Sales", &format!("i{i}"), "Units", (i + 1) as f64);
        write(&db, "Sales", &format!("i{i}"), "Price", 2.0);
    }
    let rules = "SKIPCHECK;\n['Revenue'] = N: ['Units'] * ['Price'];\nFEEDERS;\n['Units'] => ['Revenue'];\n";
    set_rules(&db, Some(rules));
    let expected: f64 = (1..=n).map(|u| u as f64 * 2.0).sum();
    assert_eq!(num(&db, "Total", "Revenue"), expected);
    let text = |db: &Database| {
        let model = db.model();
        model.cube_rules(model.cube("Sales").unwrap()).map(|r| r.text.clone())
    };
    // (Whether the total was answered from the cache or summed again.)
    let read_again = |db: &Database| {
        let _ = stats::take();
        let v = num(db, "Total", "Revenue");
        let s = stats::take();
        (v, s.consolidation_hits, s.consolidations)
    };
    for same in [
        rules.to_string(),
        "SKIPCHECK;\n['Revenue'] = N: ['Units']*['Price'];   # units by price\nFEEDERS;\n['Units'] => ['Revenue'];\n"
            .to_string(),
        "SKIPCHECK;\n['Revenue'] = N: ['Units'] * ['Price'];\nFEEDERS;\n['Price'] => ['Revenue'];\n# fed by price\n"
            .to_string(),
    ] {
        set_rules(&db, Some(&same));
        assert_eq!(text(&db).as_deref(), Some(same.as_str()));
        let (v, hits, summed) = read_again(&db);
        assert_eq!(v, expected);
        assert!(hits >= 1 && summed <= hits, "{same:?}: {hits} hits of {summed} consolidations");
    }
    // The calculation changed: summed again, to the new value.
    let doubled = "SKIPCHECK;\n['Revenue'] = N: ['Units'] * ['Price'] * 2;\nFEEDERS;\n['Units'] => ['Revenue'];\n";
    set_rules(&db, Some(doubled));
    let (v, hits, _) = read_again(&db);
    assert_eq!((v, hits), (expected * 2.0, 0));
    // A character the rule language does not have, among the feeders: the
    // rules no longer compile (they never did, whatever was kept) and give
    // nothing.
    set_rules(
        &db,
        Some("SKIPCHECK;\n['Revenue'] = N: ['Units'] * ['Price'] * 2;\nFEEDERS;\n['Units'] => ['Revenue'] $;\n"),
    );
    assert_eq!(num(&db, "Total", "Revenue"), 0.0);
}

/// A row of operators at the limit, read for a total through the kernels
/// on a thread of a small stack: the walks of the expression a
/// level at a time that ask for no room as they go (the kernels' index of
/// it among them) are given room by the length of the row, as its
/// compilation is, and the stack never runs out (which ends the server).
#[test]
fn rows_at_the_limit_are_read_through_the_kernels_on_a_small_stack() {
    use saltydb_core::rules::tuning;
    let _kernels = tuning::hold(&tuning::KERNEL_MIN_CELLS, 1);
    // (More than the room every evaluation keeps, so the row's own is what
    // is asked: an unoptimized build keeps a megabyte.)
    let stack = if cfg!(debug_assertions) { 2 << 20 } else { 1 << 20 };
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(|| {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(cfg(dir.path())).unwrap();
            build(&db, 2);
            set_rules(&db, Some(&format!("SKIPCHECK;\n['Fixed'] = N: 1{};\n", "+1".repeat(1999))));
            assert_eq!(num(&db, "i0", "Fixed"), 2000.0);
            assert_eq!(num(&db, "Total", "Fixed"), 4000.0);
        })
        .unwrap()
        .join()
        .unwrap();
}

/// What is worked out from rules is let go only where an edit can change
/// it: a dimension no rule of a cube leads to, or the rules of a cube its
/// rules do not read, leave its totals cached; the rules of a cube it reads
/// from, or a dimension of its own, have them worked out again.
#[test]
fn an_edit_lets_go_only_of_the_totals_it_can_change() {
    use saltydb_core::rules::stats;
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(cfg(dir.path())).unwrap();
    let n = 30;
    build(&db, n);
    // A cube of its own (Side: by zone) and one that reads Sales (Copy).
    let mut ops = vec![
        Op::CreateDimension { name: "Zone".into() },
        Op::CreateDimension { name: "Gauge".into() },
        add("Zone", "AllZones", ElementType::Consolidated),
    ];
    for z in 0..5 {
        ops.push(add("Zone", &format!("z{z}"), ElementType::Numeric));
        ops.push(edge("Zone", "AllZones", &format!("z{z}")));
    }
    ops.extend([add("Gauge", "A", ElementType::Numeric), add("Gauge", "B", ElementType::Numeric)]);
    ops.push(Op::CreateCube { name: "Side".into(), dimensions: vec!["Zone".into(), "Gauge".into()] });
    ops.push(Op::CreateCube { name: "Copy".into(), dimensions: vec!["Item".into(), "Gauge".into()] });
    db.execute(ops).unwrap();
    for i in 0..n {
        write(&db, "Sales", &format!("i{i}"), "Units", (i + 1) as f64);
        write(&db, "Sales", &format!("i{i}"), "Price", 2.0);
    }
    for z in 0..5 {
        write(&db, "Side", &format!("z{z}"), "A", (z + 1) as f64);
    }
    set_rules(&db, Some("['Revenue'] = N: ['Units'] * ['Price'];\n"));
    let side = |db: &Database, rules: &str| {
        db.execute(vec![Op::SetRules { cube: "Side".into(), rules: Some(rules.into()) }]).unwrap();
    };
    side(&db, "['B'] = N: ['A'] * 2;\n");
    db.execute(vec![Op::SetRules {
        cube: "Copy".into(),
        rules: Some("['A'] = N: DB('Sales', !Item, 'Revenue') + 1;\n".into()),
    }])
    .unwrap();
    // Each total read: its value, and whether it came from the cache.
    let read = |db: &Database, cube: &str, at: [&str; 2]| {
        let _ = stats::take();
        let v = db.read_cell(cube, &[ElementSpec::new(at[0]), ElementSpec::new(at[1])]).unwrap();
        let s = stats::take();
        (v.as_number().unwrap(), s.consolidation_hits >= 1 && s.consolidations == 0)
    };
    let revenue: f64 = (1..=n).map(|u| u as f64 * 2.0).sum();
    let totals = |db: &Database| {
        [read(db, "Sales", ["Total", "Revenue"]), read(db, "Side", ["AllZones", "B"]), read(db, "Copy", ["Total", "A"])]
    };
    let first = totals(&db);
    assert_eq!(first.map(|t| t.0), [revenue, 30.0, revenue + n as f64]);
    assert_eq!(totals(&db).map(|t| t.1), [true; 3]);
    // A zone added: only Side's totals are worked out again.
    db.execute(vec![add("Zone", "z5", ElementType::Numeric), edge("Zone", "AllZones", "z5")]).unwrap();
    assert_eq!(totals(&db).map(|t| t.1), [true, false, true]);
    // Side's rules changed: Sales and Copy keep theirs.
    side(&db, "['B'] = N: ['A'] * 3;\n");
    let after = totals(&db);
    assert_eq!(after.map(|t| t.0), [revenue, 45.0, revenue + n as f64]);
    assert_eq!(after.map(|t| t.1), [true, false, true]);
    // Sales's rules changed: Copy, which reads them, is worked out again.
    set_rules(&db, Some("['Revenue'] = N: ['Units'] * ['Price'] * 2;\n"));
    let after = totals(&db);
    assert_eq!(after.map(|t| t.0), [revenue * 2.0, 45.0, revenue * 2.0 + n as f64]);
    assert_eq!(after.map(|t| t.1), [false, true, false]);
    // An item added: Sales and Copy, which are by item, are worked out
    // again; Side keeps its totals.
    db.execute(vec![add("Item", "i30", ElementType::Numeric), edge("Item", "Total", "i30")]).unwrap();
    assert_eq!(totals(&db).map(|t| t.1), [false, true, false]);
}
