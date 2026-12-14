//! Rules at consolidated cells (`C:`) against what the reference server
//! gives with N: and C: rules separate: a `C:` statement after an `N:` one
//! for the same area calculates every consolidated cell of it, in whichever
//! dimension the cell is consolidated.

use saltydb_core::config::SyncMode;
use saltydb_core::{CellValue, CellWrite, Database, DatabaseConfig, ElementSpec, ElementType, Op};

fn db(dir: &std::path::Path) -> std::sync::Arc<Database> {
    let mut c = DatabaseConfig::in_dir("L", dir);
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let add = |d: &str, n: &str, t| Op::AddElement {
        dimension: d.into(),
        hierarchy: String::new(),
        name: n.into(),
        element_type: t,
    };
    let edge = |d: &str, p: &str, c: &str| Op::AddEdge {
        dimension: d.into(),
        hierarchy: String::new(),
        parent: p.into(),
        child: c.into(),
        weight: 1.0,
    };
    let mut ops = vec![
        Op::CreateDimension { name: "Year".into() },
        Op::CreateDimension { name: "E".into() },
        Op::CreateDimension { name: "M".into() },
    ];
    ops.push(add("Year", "All", ElementType::Consolidated));
    ops.push(add("E", "Tot", ElementType::Consolidated));
    for y in ["y1", "y2", "y3"] {
        ops.push(add("Year", y, ElementType::Numeric));
        ops.push(edge("Year", "All", y));
    }
    for e in ["e1", "e2"] {
        ops.push(add("E", e, ElementType::Numeric));
        ops.push(edge("E", "Tot", e));
    }
    ops.push(add("M", "v", ElementType::Numeric));
    ops.push(add("M", "pct", ElementType::Numeric));
    ops.push(Op::CreateCube { name: "D".into(), dimensions: vec!["Year".into(), "E".into(), "M".into()] });
    db.execute(ops).unwrap();
    db
}

fn put(db: &Database, y: &str, e: &str, m: &str, v: f64) {
    let model = db.model();
    let c = model.cube("D").unwrap();
    let coords = model.resolve(c, &[y.into(), e.into(), m.into()]).unwrap();
    db.execute(vec![Op::WriteCells { cube: "D".into(), cells: vec![CellWrite { coords, value: v.into() }] }]).unwrap();
}

fn get(db: &Database, y: &str, e: &str, m: &str) -> f64 {
    match db.read_cell("D", &[ElementSpec::new(y), ElementSpec::new(e), ElementSpec::new(m)]).unwrap() {
        CellValue::Number(n) => n,
        CellValue::String(_) => f64::NAN,
    }
}

/// A share: a leaf's value over the total; at consolidations of `E` the
/// same ratio, and at the total of years too (the rule is not summed over
/// years: `All` is consolidated, so the `C:` rule calculates it).
#[test]
fn a_consolidated_rule_calculates_cells_consolidated_in_other_dimensions() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    for (y, e, v) in [("y1", "e1", 1.0), ("y1", "e2", 3.0), ("y2", "e1", 2.0), ("y2", "e2", 2.0), ("y3", "e1", 5.0)] {
        put(&db, y, e, "v", v);
    }
    db.execute(vec![Op::SetRules {
        cube: "D".into(),
        rules: Some(
            r"SKIPCHECK;
['pct'] = N: ['v'] \ DB('D', !Year, 'Tot', 'v');
['pct'] = C: IF(ELLEV('E', !E) = 0, CONTINUE, ['v'] \ DB('D', !Year, 'Tot', 'v'));
"
            .into(),
        ),
    }])
    .unwrap();
    assert_eq!(get(&db, "y1", "e1", "pct"), 0.25);
    assert_eq!(get(&db, "y1", "Tot", "pct"), 1.0);
    assert_eq!(get(&db, "All", "Tot", "pct"), 1.0);
    // Leaves of E at All: the rule CONTINUEs, so the children are summed.
    assert_eq!(get(&db, "All", "e1", "pct"), 0.25 + 0.5 + 1.0);
}

/// A statement whose qualifier does not fit the cell is passed over: the
/// next one whose area holds the cell is tried (the reference server gives
/// 7 at every consolidation for `N: 1; C: 7`, and 4 at a leaf for
/// `C: 9; N: 4`).
#[test]
fn later_statements_are_tried_when_a_qualifier_does_not_fit() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    put(&db, "y1", "e1", "v", 2.0);
    db.execute(vec![Op::SetRules {
        cube: "D".into(),
        rules: Some(
            "SKIPCHECK;
['pct'] = N: 1;
['pct'] = C: 7;
['v'] = C: 9;
['v'] = N: 4;
"
            .into(),
        ),
    }])
    .unwrap();
    for (y, e) in [("All", "Tot"), ("y1", "Tot"), ("All", "e1")] {
        assert_eq!(get(&db, y, e, "pct"), 7.0, "{y}/{e}");
        assert_eq!(get(&db, y, e, "v"), 9.0, "{y}/{e}");
    }
    assert_eq!(get(&db, "y1", "e1", "pct"), 1.0);
    assert_eq!(get(&db, "y1", "e1", "v"), 4.0);
}

/// Consolidated statistics of the rules' own cube (an empty cube name), as
/// the reference server gives them: leaves 2 (weight 1), 4 (weight 2), empty
/// (weight 1) and -3 (weight -1); the flag's 1 weights, its 2 leaves empty
/// cells out. A leaf weighted 0 (holding 100) is not counted.
#[test]
fn consolidated_statistics_of_the_own_cube() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("S", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let add = |d: &str, n: &str, t| Op::AddElement {
        dimension: d.into(),
        hierarchy: String::new(),
        name: n.into(),
        element_type: t,
    };
    let ms = ["v", "a0", "a1", "a2", "a3", "x0", "x1", "x2", "n0", "n2", "c0", "c2"];
    let mut ops = vec![
        Op::CreateDimension { name: "I".into() },
        Op::CreateDimension { name: "M".into() },
        add("I", "T", ElementType::Consolidated),
    ];
    for (i, w) in [("i1", 1.0), ("i2", 2.0), ("i3", 1.0), ("i4", -1.0), ("i5", 0.0)] {
        ops.push(add("I", i, ElementType::Numeric));
        ops.push(Op::AddEdge {
            dimension: "I".into(),
            hierarchy: String::new(),
            parent: "T".into(),
            child: i.into(),
            weight: w,
        });
    }
    for m in ms {
        ops.push(add("M", m, ElementType::Numeric));
    }
    ops.push(Op::CreateCube { name: "A".into(), dimensions: vec!["I".into(), "M".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("A").unwrap();
    let cells = [("i1", 2.0), ("i2", 4.0), ("i4", -3.0), ("i5", 100.0)]
        .iter()
        .map(|(i, v)| CellWrite {
            coords: model.resolve(cube, &[(*i).into(), "v".into()]).unwrap(),
            value: (*v).into(),
        })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "A".into(), cells }]).unwrap();
    let rule = |m: &str, f: &str, flag: u8| format!("['{m}'] = C: {f}({flag}, '', !I, 'v');");
    let rules = [
        rule("a0", "ConsolidatedAvg", 0),
        rule("a1", "ConsolidatedAvg", 1),
        rule("a2", "ConsolidatedAvg", 2),
        rule("a3", "ConsolidatedAvg", 3),
        rule("x0", "ConsolidatedMax", 0),
        rule("x1", "ConsolidatedMax", 1),
        rule("x2", "ConsolidatedMax", 2),
        rule("n0", "ConsolidatedMin", 0),
        rule("n2", "ConsolidatedMin", 2),
        rule("c0", "ConsolidatedCount", 0),
        rule("c2", "ConsolidatedCount", 2),
    ];
    db.execute(vec![Op::SetRules { cube: "A".into(), rules: Some(rules.join("\n")) }]).unwrap();
    let got: Vec<f64> = ms
        .iter()
        .map(|m| match db.read_cell("A", &[ElementSpec::new("T"), ElementSpec::new(*m)]).unwrap() {
            CellValue::Number(n) => n,
            CellValue::String(_) => f64::NAN,
        })
        .collect();
    let expected = [13.0, 0.75, 3.25, 1.0, 13.0 / 3.0, 4.0, 8.0, 4.0, -3.0, -3.0, 4.0, 3.0];
    for ((m, g), e) in ms.iter().zip(&got).zip(expected) {
        assert!((g - e).abs() < 1e-12, "{m}: {g} (expected {e})");
    } // A figure is worked out again after a write (unweighted average of
      // the non-empty leaves: 2, 4, 6 and -3).
    let i3 = model.resolve(cube, &["i3".into(), "v".into()]).unwrap();
    db.execute(vec![Op::WriteCells { cube: "A".into(), cells: vec![CellWrite { coords: i3, value: 6.0.into() }] }])
        .unwrap();
    match db.read_cell("A", &[ElementSpec::new("T"), ElementSpec::new("a2")]).unwrap() {
        CellValue::Number(n) => assert!((n - 2.25).abs() < 1e-12, "{n}"),
        other => panic!("{other:?}"),
    }
}

/// An `N:` or `C:` statement whose area holds a string cell does not hold
/// it: the `S:` statement after it gives the text,
/// at leaves and at totals of the other dimensions alike, as on the
/// reference server.
#[test]
fn text_passes_over_number_statements() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    db.execute(vec![Op::AddElement {
        dimension: "M".into(),
        hierarchy: String::new(),
        name: "note".into(),
        element_type: ElementType::String,
    }])
    .unwrap();
    put(&db, "y1", "e1", "v", -2.0);
    db.execute(vec![Op::SetRules {
        cube: "D".into(),
        rules: Some(
            "SKIPCHECK;\n['e1'] = C: 0;\n['y1'] = N: 4;\n['note'] = S: IF(['v'] < 0, 'low ' | !Year, 'fine');\n".into(),
        ),
    }])
    .unwrap();
    let text = |y: &str, e: &str| match db
        .read_cell("D", &[ElementSpec::new(y), ElementSpec::new(e), ElementSpec::new("note")])
        .unwrap()
    {
        CellValue::String(s) => s,
        other => panic!("{other:?}"),
    };
    // (v at y1/e1 is 4: a leaf passes over the C: statement to the N: one.)
    assert_eq!(text("y1", "e1"), "fine");
    assert_eq!(text("y2", "e1"), "fine");
    assert_eq!(text("All", "e1"), "fine");
    assert_eq!(text("y2", "e2"), "fine");
    db.execute(vec![Op::SetRules {
        cube: "D".into(),
        rules: Some("SKIPCHECK;\n['e1'] = C: 0;\n['note'] = S: IF(['v'] < 0, 'low ' | !Year, 'fine');\n".into()),
    }])
    .unwrap();
    assert_eq!(text("y1", "e1"), "low y1");
    assert_eq!(text("All", "Tot"), "low All");
}

/// `ELISANC` of an element and itself is 0, as on the reference server.
#[test]
fn an_element_is_not_its_own_ancestor() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    db.execute(vec![Op::SetRules {
        cube: "D".into(),
        rules: Some("['v'] = N: ELISANC('E', 'Tot', !E) * 10 + ELISANC('E', 'e1', !E);\n".into()),
    }])
    .unwrap();
    assert_eq!(get(&db, "y1", "e1", "v"), 10.0);
    assert_eq!(get(&db, "y1", "e2", "v"), 10.0);
}

/// A consolidation without children is no leaf: `N:` statements do not give
/// its cell, it adds nothing to the totals above it, and `Consolidated...`
/// functions count no leaves under it, as on the reference server.
#[test]
fn a_consolidation_without_children_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    db.execute(vec![
        Op::AddElement {
            dimension: "Year".into(),
            hierarchy: String::new(),
            name: "Bare".into(),
            element_type: ElementType::Consolidated,
        },
        Op::AddEdge {
            dimension: "Year".into(),
            hierarchy: String::new(),
            parent: "All".into(),
            child: "Bare".into(),
            weight: 1.0,
        },
    ])
    .unwrap();
    db.execute(vec![Op::SetRules {
        cube: "D".into(),
        rules: Some("SKIPCHECK;\n['v'] = N: 1;\n['pct'] = C: ConsolidatedCount(0, '', !Year, !E, 'v');\n".into()),
    }])
    .unwrap();
    assert_eq!(get(&db, "Bare", "e1", "v"), 0.0);
    assert_eq!(get(&db, "All", "e1", "v"), 3.0);
    assert_eq!(get(&db, "Bare", "e1", "pct"), 0.0);
    assert_eq!(get(&db, "All", "e1", "pct"), 3.0);
}

/// A total over a consolidation of few leaves is summed from the totals at
/// those leaves, with their weights, where those are wanted anyway; where a statement gives one of those
/// totals, its value is not a sum of leaves and the total is summed from
/// the leaves themselves.
#[test]
fn a_total_over_few_leaves_is_summed_from_their_totals() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    db.execute(vec![
        Op::AddElement {
            dimension: "E".into(),
            hierarchy: String::new(),
            name: "Var".into(),
            element_type: ElementType::Consolidated,
        },
        Op::AddEdge {
            dimension: "E".into(),
            hierarchy: String::new(),
            parent: "Var".into(),
            child: "e1".into(),
            weight: 1.0,
        },
        Op::AddEdge {
            dimension: "E".into(),
            hierarchy: String::new(),
            parent: "Var".into(),
            child: "e2".into(),
            weight: -0.5,
        },
    ])
    .unwrap();
    for (y, e, v) in [("y1", "e1", 1.0), ("y1", "e2", 3.0), ("y2", "e1", 2.0), ("y2", "e2", 2.0), ("y3", "e1", 5.0)] {
        put(&db, y, e, "v", v);
    }
    db.execute(vec![Op::SetRules {
        cube: "D".into(),
        rules: Some("SKIPCHECK;\n['pct'] = N: ['v'] * ['v'];\n".into()),
    }])
    .unwrap();
    // e1: 1 + 4 + 25; e2: 9 + 4. (A part read first: the totals after it
    // are split, a total alone is not.)
    assert_eq!(get(&db, "All", "e1", "pct"), 30.0);
    assert_eq!(get(&db, "All", "Tot", "pct"), 43.0);
    assert_eq!(get(&db, "All", "Var", "pct"), 30.0 - 6.5);
    db.execute(vec![Op::SetRules {
        cube: "D".into(),
        rules: Some("SKIPCHECK;\n['pct'] = N: ['v'] * ['v'];\n['pct', 'e1'] = C: 100;\n".into()),
    }])
    .unwrap();
    assert_eq!(get(&db, "All", "e1", "pct"), 100.0);
    assert_eq!(get(&db, "All", "Tot", "pct"), 43.0);
    assert_eq!(get(&db, "All", "Var", "pct"), 30.0 - 6.5);
}

/// Dimension and cube functions, the clock and the shared scalar functions
/// in rules, with the reference server's values.
#[test]
fn dimension_clock_and_finance_functions() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    db.execute(vec![Op::SetRules {
        cube: "D".into(),
        rules: Some(
            "['v'] = N: DNLEV('E') * 100 + IF(DNEXT('E', !E) @= 'e2', 10, 0) + IF(TABDIM('D', 2) @= 'E', 1, 0);\n\
             ['pct'] = N: FV(100, 0.05, 10) + IF(ABS(NOW() - DAYNO(TODAY(1))) < 1.01, 0, 1000) + TIMVL(21550.7604, 'I') + SIN(0);\n"
                .into(),
        ),
    }])
    .unwrap();
    assert_eq!(get(&db, "y1", "e1", "v"), 211.0);
    assert_eq!(get(&db, "y1", "e2", "v"), 201.0);
    let fv = get(&db, "y1", "e1", "pct");
    assert!((fv - (1257.789253554884 + 14.0)).abs() < 1e-9, "{fv}");
}

/// A leaf statement reading a dimension only through a total of it (the
/// same value at every leaf, counted once per leaf in totals) is listed for
/// the port's report; one that also reads the element, or covers one leaf,
/// is not.
#[test]
fn a_total_read_at_every_leaf_is_warned_about() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let warn = |text: &str| {
        let model = db.model();
        let cube = model.cube("D").unwrap();
        saltydb_core::rules::warnings(text, &model, cube).into_iter().map(|e| (e.line, e.message)).collect::<Vec<_>>()
    };
    let w = warn("SKIPCHECK;\n['pct'] = N: DB('D', !Year, 'Tot', 'v') \\ 2;\n");
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!(w[0].0, 2);
    assert!(w[0].1.contains("'Tot' of E without !E") && w[0].1.contains("2 times"), "{}", w[0].1);
    assert_eq!(warn("SKIPCHECK;\n['pct'] = N: ['Tot', 'v'];\n").len(), 1);
    assert!(warn("SKIPCHECK;\n['pct'] = N: DB('D', !Year, !E, 'v') \\ DB('D', !Year, 'Tot', 'v');\n").is_empty());
    assert!(warn("SKIPCHECK;\n['pct', 'e1'] = N: ['Tot', 'v'];\n").is_empty());
    assert!(warn("SKIPCHECK;\n['pct'] = C: ['Tot', 'v'];\n").is_empty());
}

/// A leaf statement that is not zero where the cells it reads are empty
/// (`1 - x`) adds that value for every leaf of a total, where the
/// reference server adds it only where feeders reach: listed for the port.
#[test]
fn a_value_on_empty_cells_is_warned_about() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let warn = |text: &str| {
        let model = db.model();
        let cube = model.cube("D").unwrap();
        saltydb_core::rules::warnings(text, &model, cube).into_iter().map(|e| (e.line, e.message)).collect::<Vec<_>>()
    };
    let w = warn("SKIPCHECK;\n['pct'] = N: 1 - (['v'] + ['v'] * 2);\n");
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].1.starts_with("gives 1 where every cell it reads is empty"), "{}", w[0].1);
    assert!(warn("SKIPCHECK;\n['pct'] = N: IF(['v'] < 0, 1, ['v'] \\ 2);\n").is_empty());
    assert!(warn("SKIPCHECK;\n['pct'] = N: IF(['v'] = 0, 0, 1 - ['v']);\n").is_empty());
    assert!(warn("SKIPCHECK;\n['pct'] = N: IF(ELLEV('E', !E) = 0, 1, 0);\n").is_empty());
    assert!(warn("SKIPCHECK;\n['pct'] = C: 1 - ['v'];\n").is_empty());
}

/// `@` comparisons ignore case and spaces, in rules and processes alike, as
/// on the reference server: 'a b' @= 'AB', 'Y' @= 'Y ', 'ab' @< 'A C'.
#[test]
fn text_comparisons_ignore_case_and_spaces() {
    use saltydb_core::scalar::text_order;
    use std::cmp::Ordering;
    assert_eq!(text_order("a b", "AB"), Ordering::Equal);
    assert_eq!(text_order("Y", "Y "), Ordering::Equal);
    assert_eq!(text_order(" Y", "y"), Ordering::Equal);
    assert_eq!(text_order("ab", "A C"), Ordering::Less);
    assert_eq!(text_order("Ab", "a"), Ordering::Greater);
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let rules = "['v'] = N: IF('a b' @= 'AB', 1, 0) + 10 * IF('Y' @= 'Y ', 1, 0) + 100 * IF(' Y' @<> 'y', 1, 0) + 1000 * IF('ab' @< 'A C', 1, 0) + 10000 * IF('Ab' @> 'a', 1, 0);";
    db.execute(vec![Op::SetRules { cube: "D".into(), rules: Some(rules.into()) }]).unwrap();
    // As the reference server answers the same rule.
    assert_eq!(
        db.read_cell("D", &["y1".into(), "e1".into(), "v".into()]).unwrap(),
        saltydb_core::CellValue::Number(11011.0)
    );
}

/// An area naming two elements of one dimension is rejected, as on the
/// reference server.
#[test]
fn an_area_names_each_dimension_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let model = db.model();
    let errors = saltydb_core::rules::check("['e1', 'e2', 'v'] = N: 1;", &model, model.cube("D").unwrap());
    assert!(errors.iter().any(|e| e.message.contains("referenced more than once")), "{errors:?}");
}

/// `ConsolidateChildren` over a dimension whose element is a leaf at the
/// cell: the cell consolidates as without the rule (and totals over that
/// dimension add those values), as on the reference server.
#[test]
fn consolidate_children_at_a_leaf_is_the_plain_consolidation() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    put(&db, "y1", "e1", "v", 1.0);
    put(&db, "y1", "e2", "v", 2.0);
    put(&db, "y2", "e1", "v", 10.0);
    put(&db, "y2", "e2", "v", 20.0);
    db.execute(vec![Op::SetRules {
        cube: "D".into(),
        rules: Some("['Tot'] = C: ConsolidateChildren('Year');".into()),
    }])
    .unwrap();
    let get = |y: &str| db.read_cell("D", &[y.into(), "Tot".into(), "v".into()]).unwrap();
    assert_eq!((get("y1"), get("All")), (saltydb_core::CellValue::Number(3.0), saltydb_core::CellValue::Number(33.0)));
}

/// Element functions on a dimension that does not exist read as nothing
/// (empty text, 0), as on the reference server: the cell is not an error.
#[test]
fn element_functions_on_a_missing_dimension_read_as_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let rules = "['v'] = N: IF(ATTRS('Nowhere', 'a', 'b') @= '', 7, 8) + ELCOMPN('Nowhere', 'a') + ATTRN('Nowhere', 'a', 'b') + DIMIX('Nowhere', 'a') + ELLEV('Nowhere', 'a') + DIMSIZ('Nowhere') + ELISANC('Nowhere', 'a', 'b');";
    db.execute(vec![Op::SetRules { cube: "D".into(), rules: Some(rules.into()) }]).unwrap();
    assert_eq!(
        db.read_cell("D", &["y1".into(), "e1".into(), "v".into()]).unwrap(),
        saltydb_core::CellValue::Number(7.0)
    );
}

/// A Consolidated function on an element or cube that is not there is an
/// error cell, and the error carries through arithmetic (a comparison with
/// it is false); DB reads a missing element as empty. As on the reference
/// server.
#[test]
fn consolidated_functions_on_missing_elements_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let read = |rule: &str| {
        db.execute(vec![Op::SetRules { cube: "D".into(), rules: Some(rule.into()) }]).unwrap();
        match db.read_cell("D", &["y1".into(), "e1".into(), "v".into()]).unwrap() {
            saltydb_core::CellValue::Number(n) => n,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(read("['v'] = N: DB('D', 'y1', 'nope', 'pct') + 1;"), 1.0);
    assert!(read("['v'] = N: ConsolidatedAvg(2, 'D', 'y1', 'nope', 'pct') + 1;").is_nan());
    assert!(read("['v'] = N: ConsolidatedMax(2, 'Nowhere', 'y1', 'e1', 'pct') + 1;").is_nan());
    assert_eq!(read("['v'] = N: IF(ConsolidatedAvg(2, 'D', 'y1', 'nope', 'pct') = 0, 1, 2);"), 2.0);
}

/// A grid of totals given by `ConsolidateChildren` (an average of quarters,
/// each an average of months) and by a formula reading several totals and
/// a number found through the attributes of an attribute: read together
/// (where they are worked out in batches) as each is read alone.
#[test]
fn a_grid_of_child_averages_reads_as_each_cell_alone() {
    use saltydb_core::{AttrValue, AttributeKind};
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("L", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let add = |d: &str, n: &str, t| Op::AddElement {
        dimension: d.into(),
        hierarchy: String::new(),
        name: n.into(),
        element_type: t,
    };
    let edge = |d: &str, p: &str, c: &str| Op::AddEdge {
        dimension: d.into(),
        hierarchy: String::new(),
        parent: p.into(),
        child: c.into(),
        weight: 1.0,
    };
    let mut ops = vec![
        Op::CreateDimension { name: "Ver".into() },
        Op::CreateDimension { name: "Per".into() },
        Op::CreateDimension { name: "Me".into() },
    ];
    for v in 1..=20 {
        ops.push(add("Ver", &format!("v{v}"), ElementType::Numeric));
    }
    for n in ["FY", "Q1", "Q2"] {
        ops.push(add("Per", n, ElementType::Consolidated));
    }
    ops.push(edge("Per", "FY", "Q1"));
    ops.push(edge("Per", "FY", "Q2"));
    for m in 1..=6 {
        ops.push(add("Per", &format!("m{m}"), ElementType::Numeric));
        ops.push(edge("Per", if m <= 3 { "Q1" } else { "Q2" }, &format!("m{m}")));
    }
    ops.push(add("Me", "hc", ElementType::Numeric));
    ops.push(add("Me", "x", ElementType::Numeric));
    ops.push(Op::CreateCube { name: "G".into(), dimensions: vec!["Ver".into(), "Per".into(), "Me".into()] });
    ops.push(Op::AddAttribute { dimension: "Per".into(), name: "First".into(), kind: AttributeKind::String });
    ops.push(Op::AddAttribute { dimension: "Per".into(), name: "Number".into(), kind: AttributeKind::Numeric });
    let attr = |e: &str, a: &str, v: AttrValue| Op::SetAttribute {
        dimension: "Per".into(),
        hierarchy: String::new(),
        element: e.into(),
        attribute: a.into(),
        value: Some(v),
    };
    ops.push(attr("FY", "First", AttrValue::Text("m1".into())));
    ops.push(attr("m1", "Number", AttrValue::Number(2.0)));
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("G").unwrap();
    let mut cells = Vec::new();
    for v in 1..=20 {
        for m in 1..=6 {
            let coords = model
                .resolve(
                    cube,
                    &[ElementSpec::new(format!("v{v}")), ElementSpec::new(format!("m{m}")), ElementSpec::new("hc")],
                )
                .unwrap();
            cells.push(CellWrite { coords, value: f64::from(v + m).into() });
        }
    }
    db.execute(vec![Op::WriteCells { cube: "G".into(), cells }]).unwrap();
    db.execute(vec![Op::SetRules {
        cube: "G".into(),
        rules: Some(
            "SKIPCHECK;\n\
             ['hc'] = C: IF(ELLEV('Per', !Per) >= 1, ConsolidateChildren('Per') \\ ELCOMPN('Per', !Per), CONTINUE);\n\
             ['x'] = C: ['hc'] * DB('}ElementAttributes_Per', DB('}ElementAttributes_Per', 'FY', 'First'), 'Number') + ['hc', 'Q1'] + ['hc', 'Q2'];\n"
                .into(),
        ),
    }])
    .unwrap();
    let model = db.model();
    let cube = model.cube("G").unwrap();
    let mut grid = Vec::new();
    let mut expected = Vec::new();
    for v in 1..=20 {
        let v_ = f64::from(v);
        let (q1, q2) = (v_ + 2.0, v_ + 5.0);
        for (p, hc) in [("FY", v_ + 3.5), ("Q1", q1), ("Q2", q2)] {
            for (m, want) in [("hc", hc), ("x", hc * 2.0 + q1 + q2)] {
                grid.push(
                    model
                        .resolve(cube, &[ElementSpec::new(format!("v{v}")), ElementSpec::new(p), ElementSpec::new(m)])
                        .unwrap(),
                );
                expected.push(want);
            }
        }
    }
    let together = db.read_cells(&model, cube, saltydb_core::places::Places::of(&grid).unwrap()).unwrap();
    for ((coords, got), want) in grid.iter().zip(&together).zip(&expected) {
        let alone = db.read_cell_ids(&model, cube, coords).unwrap();
        assert_eq!(*got, CellValue::Number(*want), "{coords:?}");
        assert_eq!(alone, CellValue::Number(*want), "{coords:?}");
    }
}

/// `'Dim:'` (an empty hierarchy name, as an empty attribute makes it)
/// names no dimension: the element functions read nothing. `':Element'` is
/// the element of the default hierarchy. As on the reference server.
#[test]
fn an_empty_hierarchy_name() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    put(&db, "y1", "e2", "v", 6.0);
    let rules = "['pct'] = N: IF(ELISANC('E:', 'Tot', 'e1') = 0 & DIMIX('E:', 'e1') = 0 & ATTRS('E:', 'e1', 'x') @= '', DB('D', !Year, ':e2', 'v'), -1);";
    db.execute(vec![Op::SetRules { cube: "D".into(), rules: Some(rules.into()) }]).unwrap();
    assert_eq!(get(&db, "y1", "e1", "pct"), 6.0);
}

/// Whether a write may land is decided by the conditions on the way to the
/// branch a statement takes, not by working out the branch's value.
#[test]
fn a_write_is_refused_by_the_branch_a_statement_takes() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let rules = "['v'] = N: IF(!E @= 'e1', ['Year':'All', 'E':'Tot', 'M':'pct'] * 2, CONTINUE);";
    db.execute(vec![Op::SetRules { cube: "D".into(), rules: Some(rules.into()) }]).unwrap();
    let model = db.model();
    let c = model.cube("D").unwrap();
    let at = |e: &str| model.resolve(c, &["y1".into(), e.into(), "v".into()]).unwrap();
    assert!(model.rule_applies(c, &at("e1")).unwrap());
    assert!(!model.rule_applies(c, &at("e2")).unwrap());
    put(&db, "y1", "e2", "v", 3.0);
    assert_eq!(get(&db, "y1", "e2", "v"), 3.0);
}

/// A value stored before a rule came to calculate its cell stays beneath
/// the rule, through a checkpoint and a reopen, and shows again once the
/// rule is gone. As on the reference server.
#[test]
fn a_value_stored_beneath_a_rule_stays() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = db(dir.path());
        put(&db, "y1", "e1", "v", 5.0);
        db.execute(vec![Op::SetRules { cube: "D".into(), rules: Some("['v'] = N: 1;".into()) }]).unwrap();
        assert_eq!(get(&db, "y1", "e1", "v"), 1.0);
        db.checkpoint().unwrap();
    }
    let mut c = DatabaseConfig::in_dir("L", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    assert_eq!(get(&db, "y1", "e1", "v"), 1.0);
    db.execute(vec![Op::SetRules { cube: "D".into(), rules: None }]).unwrap();
    assert_eq!(get(&db, "y1", "e1", "v"), 5.0);
}
