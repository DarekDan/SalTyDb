//! Rules built to hurt: cells defined by themselves (directly, through
//! other cells, cubes and totals), chains deep enough to exhaust a stack,
//! malformed and huge rule texts, rules over objects that go away.
//! Reading such cells ends (with an error or a value) within the deadline
//! and the server answers as before.

use saltydb_server::schema_alias;

use crate::*;

fn srv() -> Arc<Server> {
    let s = small_server();
    put(&s, "a", "v", 1);
    put(&s, "b", "v", 2);
    put(&s, "c", "v", 4);
    Arc::new(s)
}

/// Sets cube C's rules: the answer (refusals are fine).
fn set_rules(s: &Arc<Server>, cube: &str, rules: &str) -> Answer {
    endured(s, "PATCH", &format!("Cubes('{cube}')"), Some(json!({ "Rules": rules }).to_string()))
}

/// Reads cells of C, bounded: the answer.
fn read(s: &Arc<Server>, q: &str) -> Answer {
    endured(s, "POST", "ExecuteMDX?$expand=Cells($select=Value)", Some(json!({ "MDX": q }).to_string()))
}

/// Reads one cell of C as a number (an empty cell, null, is 0), if the
/// read was answered with one.
fn read_num(s: &Arc<Server>, a: &str, m: &str) -> Option<f64> {
    let r = read(s, &format!("SELECT {{[A].[A].[{a}]}} ON 0 FROM [C] WHERE ([M].[M].[{m}])"));
    match &r.body["Cells"][0]["Value"] {
        Value::Null if r.status == 201 => Some(0.0),
        v => v.as_f64(),
    }
}

#[test]
fn a_cell_defined_by_itself() {
    let s = srv();
    set_rules(&s, "C", "['w'] = N: ['w'] + 1;\n");
    let v = read_num(&s, "a", "w");
    assert!(v.is_none_or(f64::is_finite), "{v:?}");
    read(&s, "SELECT {[A].[A].[Tot]} ON 0 FROM [C] WHERE ([M].[M].[w])");
}

#[test]
fn two_cells_defined_by_each_other() {
    let s = srv();
    set_rules(&s, "C", "['w'] = N: ['v'] + ['s2'];\n['v'] = N: ['w'] * 2;\n");
    set_rules(&s, "C", "['w'] = N: ['v'];\n['v'] = N: ['w'];\n");
    read_num(&s, "a", "w");
    read_num(&s, "Tot", "v");
}

#[test]
fn a_leaf_defined_by_its_own_total() {
    let s = srv();
    set_rules(&s, "C", "['a', 'w'] = N: ['Tot', 'w'] + 1;\n['b', 'w'] = N: 1;\n");
    read_num(&s, "a", "w");
    read_num(&s, "Tot", "w");
}

#[test]
fn a_total_defined_by_itself() {
    let s = srv();
    set_rules(&s, "C", "['Tot'] = C: ['Tot'] * 2;\n");
    read_num(&s, "Tot", "v");
}

#[test]
fn two_cubes_defined_by_each_other() {
    let s = srv();
    s.ok("POST", "Cubes", cube("D", &["A", "M"]));
    set_rules(&s, "C", "['w'] = N: DB('D', !A, 'w') + 1;\n");
    set_rules(&s, "D", "['w'] = N: DB('C', !A, 'w') + 1;\n");
    read_num(&s, "a", "w");
    read(&s, "SELECT {[A].[A].[Tot]} ON 0 FROM [D] WHERE ([M].[M].[w])");
}

#[test]
fn a_cycle_through_three_cubes_and_totals() {
    let s = srv();
    s.ok("POST", "Cubes", cube("D", &["A", "M"]));
    s.ok("POST", "Cubes", cube("E", &["A", "M"]));
    set_rules(&s, "C", "['w'] = N: DB('D', 'Tot', 'w');\n");
    set_rules(&s, "D", "['w'] = N: DB('E', !A, 'w');\n");
    set_rules(&s, "E", "['w'] = N: DB('C', 'Tot', 'w') + 1;\n");
    read_num(&s, "b", "w");
    read(&s, "SELECT {[A].[A].Members} ON 0, {[M].[M].Members} ON 1 FROM [E]");
}

#[test]
fn a_chain_two_thousand_cells_deep() {
    let s = Arc::new(serve());
    let n = 2000;
    let names: Vec<String> = (0..n).map(|i| format!("m{i}")).collect();
    s.ok("POST", "Dimensions", dimension("A", "a", ""));
    s.ok("POST", "Dimensions", dimension("M", &names.join(" "), ""));
    s.ok("POST", "Cubes", cube("Chain", &["A", "M"]));
    let mut rules = String::new();
    for i in 1..n {
        rules.push_str(&format!("['m{i}'] = N: ['m{}'] + 1;\n", i - 1));
    }
    s.ok("PATCH", "Cubes('Chain')", json!({ "Rules": rules }));
    s.ok(
        "POST",
        concat!("Cubes('Chain')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["a", "m0"] }], "Value": 5 }),
    );
    let q = format!("SELECT {{[M].[M].[m{}]}} ON 0 FROM [Chain] WHERE ([A].[A].[a])", n - 1);
    let a = read(&s, &q);
    assert_eq!(a.body["Cells"][0]["Value"], json!(5 + n - 1), "{}", a.text);
}

#[test]
fn ten_thousand_rule_statements() {
    let s = srv();
    let mut rules = String::new();
    for i in 0..10_000 {
        rules.push_str(&format!("['a', 'w'] = N: {i};\n"));
    }
    set_rules(&s, "C", &rules);
    if let Some(v) = read_num(&s, "a", "w") {
        assert_eq!(v, 0.0, "the first statement that applies wins");
    }
}

#[test]
fn a_megabyte_rule_expression() {
    let s = srv();
    let expr = vec!["['v']"; 150_000].join(" + ");
    set_rules(&s, "C", &format!("['w'] = N: {expr};\n"));
    read_num(&s, "a", "w");
}

#[test]
fn deeply_nested_if_in_a_rule() {
    let s = srv();
    let mut e = String::from("1");
    for _ in 0..5000 {
        e = format!("IF(['v'] > -1, {e}, 0)");
    }
    set_rules(&s, "C", &format!("['w'] = N: {e};\n"));
    read_num(&s, "a", "w");
}

#[test]
fn deeply_nested_parentheses_in_a_rule() {
    let s = srv();
    let e = format!("{}['v']{}", "(".repeat(50_000), ")".repeat(50_000));
    set_rules(&s, "C", &format!("['w'] = N: {e};\n"));
    read_num(&s, "a", "w");
}

#[test]
fn malformed_rule_texts() {
    let s = srv();
    for r in [
        "['w'] = ;",
        "[[[[",
        "['w'] = N: 'unterminated;",
        "SKIPCHECK;",
        "FEEDERS;\n['v'] => ['w'] garbage;",
        "['w'] = N: DB('C');",
        "['w'] = N: DB('C', 'a', 'v', 'extra', 'more');",
        "['w'] = N: UNKNOWNFUNCTION(1);",
        "['ghost'] = N: 1;",
        "['w'] = N: ['ghost'];",
        "['w'] = N: DB('NoCube', !A, 'v');",
        "['w'] = N: !NoDim;",
        "[] = N: 1;",
        "['w'] = X: 1;",
        "['w'] = N: 1 1;",
        "\u{0}",
        "['w'] = N: 1;\u{0}['v'] = N: 2;",
        "# only a comment",
        "['ẅ'] = N: 1;",
        "['w', 'w', 'w', 'w'] = N: 1;",
    ] {
        set_rules(&s, "C", r);
        read_num(&s, "a", "w");
        endured(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".CheckRules"), Some("{}".into()));
    }
}

#[test]
fn division_by_zero_and_overflow_in_rules() {
    let s = srv();
    set_rules(&s, "C", "['a', 'w'] = N: ['v'] / 0;\n['b', 'w'] = N: ['v'] \\ 0;\n['c', 'w'] = N: 1e308 * 1e308;\n");
    for e in ["a", "b", "c", "Tot"] {
        let v = read_num(&s, e, "w");
        assert!(v.is_none_or(f64::is_finite), "{e}: {v:?}");
    }
}

#[test]
fn text_rules_on_numeric_cells_and_back() {
    let s = srv();
    set_rules(&s, "C", "['w'] = S: 'text';\n['s'] = N: 5;\n");
    read(&s, "SELECT {[A].[A].Members} ON 0, {[M].[M].Members} ON 1 FROM [C]");
}

#[test]
fn stet_and_continue_everywhere() {
    let s = srv();
    set_rules(&s, "C", "[] = N: CONTINUE;\n['w'] = N: CONTINUE;\n['w'] = N: ['v'];\n[] = N: STET;\n");
    assert_eq!(read_num(&s, "a", "w"), Some(1.0));
    set_rules(&s, "C", "[] = N: STET;\n['w'] = N: ['v'];\n");
    assert_eq!(read_num(&s, "a", "w"), Some(0.0), "STET over everything leaves the stored cells");
}

#[test]
fn a_rule_over_a_cube_that_is_deleted() {
    let s = srv();
    s.ok("POST", "Cubes", cube("D", &["A", "M"]));
    s.ok("POST", concat!("Cubes('D')/", schema_alias!(), ".Update"), update("a", "v", 9));
    set_rules(&s, "C", "['w'] = N: DB('D', !A, 'v');\n");
    assert_eq!(read_num(&s, "a", "w"), Some(9.0));
    let a = endured(&s, "DELETE", "Cubes('D')", None);
    read_num(&s, "a", "w");
    if a.status == 204 {
        // Made again empty: the rule reads the new cube, not the old cells.
        s.ok("POST", "Cubes", cube("D", &["A", "M"]));
        let v = read_num(&s, "a", "w");
        assert!(v.is_none() || v == Some(0.0), "old cells came back: {v:?}");
    }
}

#[test]
fn a_rule_over_an_element_that_is_deleted() {
    let s = srv();
    set_rules(&s, "C", "['w'] = N: ['a', 'v'] * 10;\n");
    assert_eq!(read_num(&s, "b", "w"), Some(10.0));
    s.ok("DELETE", "Dimensions('A')/Hierarchies('A')/Elements('a')", Value::Null);
    let v = read_num(&s, "b", "w");
    assert!(v.is_none_or(|v| v == 0.0), "{v:?}");
    s.ok("POST", "Dimensions('A')/Hierarchies('A')/Elements", json!({ "Name": "a", "Type": "Numeric" }));
    assert_eq!(read_num(&s, "b", "w"), Some(0.0), "the element made again has no old cells");
}

#[test]
fn writing_a_cell_a_rule_computes_is_refused() {
    let s = srv();
    set_rules(&s, "C", "['w'] = N: ['v'] * 2;\n");
    let a = s.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), update("a", "w", 1));
    assert!(a.status >= 400, "{}", a.text);
    assert_eq!(read_num(&s, "a", "w"), Some(2.0));
}

#[test]
fn tracing_a_recursive_cell_ends() {
    let s = srv();
    set_rules(&s, "C", "['w'] = N: ['w'] + ['v'];\n");
    let body = json!({ "Tuple@odata.bind": bind(&[("A", "a"), ("M", "w")]) });
    endured(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".TraceCellCalculation?$expand=Components($levels=max)"),
        Some(body.to_string()),
    );
}

#[test]
fn rules_changed_while_queries_read_them() {
    let s = srv();
    let reader = s.clone();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let h = std::thread::spawn(move || {
        let mut bad = Vec::new();
        while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
            let a = reader.post(
                "ExecuteMDX?$expand=Cells($select=Value)",
                json!({ "MDX": "SELECT {[A].[A].[a], [A].[A].[Tot]} ON 0 FROM [C] WHERE ([M].[M].[w])" }),
            );
            if a.status != 201 {
                bad.push(format!("{} {}", a.status, a.text));
                continue;
            }
            // Under either rule, Tot = a + b - c of the same rule: never a mix.
            let (x, tot) = (a.body["Cells"][0]["Value"].as_f64(), a.body["Cells"][1]["Value"].as_f64());
            match (x, tot) {
                (Some(1.0), Some(-1.0)) | (Some(10.0), Some(-10.0)) | (None, None) => {}
                other => bad.push(format!("mixed: {other:?}")),
            }
        }
        bad
    });
    timed(&s, 60, "rule churn", |s| {
        for_ms(1500, |i| {
            let r = if i % 2 == 0 { "['w'] = N: ['v'];\n" } else { "['w'] = N: ['v'] * 10;\n" };
            s.ok("PATCH", "Cubes('C')", json!({ "Rules": r }));
        });
    });
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let bad = within(30, "reader", move || h.join().unwrap());
    assert!(bad.is_empty(), "{:?}", &bad[..bad.len().min(5)]);
}

#[test]
fn rules_and_their_results_survive_restart_and_checkpoint() {
    let s = small_server();
    put(&s, "a", "v", 3);
    s.ok("PATCH", "Cubes('C')", json!({ "Rules": "['w'] = N: ['v'] * 7;\n" }));
    s.registry.default_db().checkpoint().unwrap();
    put(&s, "b", "v", 1);
    let s = s.restart();
    assert_eq!(cell(&s, "Tot", "w"), json!(28));
    let s = s.restart();
    assert_eq!(cell(&s, "a", "w"), json!(21));
}

#[test]
fn an_attribute_defined_by_itself() {
    let s = srv();
    s.ok("POST", "Dimensions('A')/Hierarchies('A')/ElementAttributes", json!({ "Name": "Size", "Type": "Numeric" }));
    set_rules(&s, "}ElementAttributes_A", "['Size'] = S: STR(ATTRN('A', !A, 'Size') + 1, 9, 0);\n");
    endured(&s, "GET", "Dimensions('A')/Hierarchies('A')/Elements?$select=Name,Attributes/Size", None);
    set_rules(&s, "}ElementAttributes_A", "['Size'] = S: ATTRS('A', !A, 'Size') | 'x';\n");
    endured(&s, "GET", "Dimensions('A')/Hierarchies('A')/Elements?$select=Name,Attributes/Size", None);
    let q = "SELECT {[A].[A].Members} ON 0 FROM [}ElementAttributes_A] WHERE ([}ElementAttributes_A].[}ElementAttributes_A].[Size])";
    read(&s, q);
    // A rule of C reading the attribute.
    set_rules(&s, "C", "['w'] = N: ATTRN('A', !A, 'Size');\n");
    read_num(&s, "a", "w");
}

#[test]
fn an_attribute_rule_over_another_attribute_after_restart() {
    let s = small_server();
    s.ok("POST", "Dimensions('A')/Hierarchies('A')/ElementAttributes", json!({ "Name": "Base", "Type": "Numeric" }));
    s.ok("POST", "Dimensions('A')/Hierarchies('A')/ElementAttributes", json!({ "Name": "Twice", "Type": "Numeric" }));
    s.ok(
        "POST",
        concat!("Cubes('}ElementAttributes_A')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["a", "Base"] }], "Value": 21 }),
    );
    // (Attribute cubes' cells are text to their rules: S: statements.)
    s.ok(
        "PATCH",
        "Cubes('}ElementAttributes_A')",
        json!({ "Rules": "['Twice'] = S: STR(ATTRN('A', !A, 'Base') * 2, 6, 0);\n" }),
    );
    s.ok("PATCH", "Cubes('C')", json!({ "Rules": "['w'] = N: ATTRN('A', !A, 'Twice');\n" }));
    assert_eq!(cell(&s, "a", "w"), json!(42));
    let s = s.restart();
    assert_eq!(cell(&s, "a", "w"), json!(42));
    s.ok(
        "POST",
        concat!("Cubes('}ElementAttributes_A')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["a", "Base"] }], "Value": 1 }),
    );
    assert_eq!(cell(&s, "a", "w"), json!(2), "a stale attribute value after the base changed");
}

#[test]
fn a_rule_reading_a_million_leaf_area_sparsely() {
    let s = Arc::new(serve());
    let n = 200_000;
    let mut els: Vec<Value> = (0..n).map(|i| json!({ "Name": format!("x{i}") })).collect();
    els.push(json!({ "Name": "All", "Type": "Consolidated" }));
    let edges: Vec<Value> = (0..n).map(|i| json!({ "ParentName": "All", "ComponentName": format!("x{i}") })).collect();
    s.ok(
        "POST",
        "Dimensions",
        json!({ "Name": "X", "Hierarchies": [{ "Name": "X", "Elements": els, "Edges": edges }] }),
    );
    s.ok("POST", "Dimensions", dimension("Y", "y1 y2 y3", ""));
    s.ok("POST", "Dimensions", dimension("M", "v w", ""));
    s.ok("POST", "Cubes", cube("Sp", &["X", "Y", "M"]));
    s.ok(
        "POST",
        concat!("Cubes('Sp')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["x77", "y2", "v"] }], "Value": 3 }),
    );
    s.ok("PATCH", "Cubes('Sp')", json!({ "Rules": "['w'] = N: ['v'] * 2 + IF(['v'] = 0, 0, 1);\n" }));
    let q = "SELECT {[Y].[Y].[y2]} ON 0 FROM [Sp] WHERE ([X].[X].[All], [M].[M].[w])";
    let a = timed(&s, 60, "a sparse rule total", move |s| values(s, q));
    assert_eq!(a, vec![json!(7)]);
}

#[test]
fn rules_on_a_cube_of_text_cells_only() {
    let s = srv();
    set_rules(&s, "C", "['s'] = S: ['s'] | ['s'];\n");
    read(&s, "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[s])");
    set_rules(&s, "C", "['s'] = S: IF(LONG(['s']) < 1000000, ['s'] | 'x', 'end');\n");
    read(&s, "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[s])");
}

/// A running total by a rule over the previous element, 5,000 elements
/// long: a recursion that ends, as deep as the dimension.
#[test]
fn a_running_total_recursing_five_thousand_elements_deep() {
    let s = Arc::new(serve());
    let n = 5000;
    let names: Vec<String> = (1..=n).map(|i| format!("d{i}")).collect();
    s.ok("POST", "Dimensions", dimension("Day", &names.join(" "), ""));
    s.ok("POST", "Dimensions", dimension("M", "v run", ""));
    s.ok("POST", "Cubes", cube("Run", &["Day", "M"]));
    s.ok(
        "PATCH",
        "Cubes('Run')",
        json!({ "Rules": "['run'] = N: IF(DIMIX('Day', !Day) = 1, ['v'], DB('Run', DIMNM('Day', DIMIX('Day', !Day) - 1), 'run') + ['v']);\n" }),
    );
    let updates: Vec<Value> =
        names.iter().map(|d| json!({ "Tuple@odata.bind": bind(&[("Day", d), ("M", "v")]), "Value": 1 })).collect();
    s.ok("POST", concat!("Cubes('Run')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    let q = format!("SELECT {{[Day].[Day].[d{n}]}} ON 0 FROM [Run] WHERE ([M].[M].[run])");
    let a = read(&s, &q);
    let v = &a.body["Cells"][0]["Value"];
    assert!(*v == json!(n) || a.status >= 400 || v.is_string(), "{}", a.text);
}
