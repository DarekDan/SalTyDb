//! Malformed, huge, deeply nested and odd requests: each is refused (or
//! taken) without a panic, and the server answers as before afterwards.

use saltydb_core::name_prefix;
use saltydb_server::sandbox_header;
use saltydb_server::schema_alias;

use crate::*;

fn srv() -> Arc<Server> {
    Arc::new(small_server())
}

fn b(x: &str) -> Option<String> {
    Some(x.to_string())
}

// --- Malformed JSON --------------------------------------------------------

#[test]
fn json_truncated() {
    let s = srv();
    refused(&s, "POST", "Dimensions", b(r#"{"Name": "X""#));
}

#[test]
fn json_empty_body() {
    let s = srv();
    refused(&s, "POST", "Dimensions", b(""));
}

#[test]
fn json_null_body() {
    let s = srv();
    refused(&s, "POST", "Dimensions", b("null"));
}

#[test]
fn json_array_body() {
    let s = srv();
    refused(&s, "POST", "Cubes", b("[]"));
}

#[test]
fn json_string_body() {
    let s = srv();
    refused(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), b(r#""abc""#));
}

#[test]
fn json_trailing_garbage() {
    let s = srv();
    refused(&s, "POST", "Dimensions", b(r#"{"Name": "X"} trailing"#));
}

#[test]
fn json_raw_newline_in_string_is_refused() {
    let s = srv();
    refused(&s, "POST", "Dimensions", b("{\"Name\": \"a\nb\"}"));
}

#[test]
fn json_duplicate_keys() {
    let s = srv();
    endured(&s, "POST", "Dimensions", b(r#"{"Name": "D1", "Name": "D2"}"#));
}

#[test]
fn json_nested_arrays_100k_deep() {
    let s = srv();
    let body = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
    refused(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), Some(body));
}

#[test]
fn json_nested_objects_100k_deep() {
    let s = srv();
    let body = format!("{}1{}", r#"{"a":"#.repeat(100_000), "}".repeat(100_000));
    refused(&s, "POST", "Dimensions", Some(body));
}

#[test]
fn json_nested_value_inside_a_cell_write() {
    let s = srv();
    let deep = format!("{}1{}", "[".repeat(120), "]".repeat(120));
    refused(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        Some(format!(r#"{{"Cells":[{{"Tuple":["a","v"]}}],"Value":{deep}}}"#)),
    );
}

#[test]
fn json_lone_surrogate_escape() {
    let s = srv();
    endured(&s, "POST", "Dimensions", b(r#"{"Name": "x\ud800y"}"#));
}

#[test]
fn json_unclosed_string_at_end() {
    let s = srv();
    refused(&s, "POST", "ExecuteMDX", b(r#"{"MDX": "SELECT"#));
}

#[test]
fn json_invalid_utf8_bytes() {
    let s = srv();
    let a = timed(&s, 30, "invalid UTF-8", |s| {
        let r = s
            .agent
            .post(&format!("{}/Dimensions", s.base))
            .header("Content-Type", "application/json")
            .config()
            .http_status_as_error(false)
            .build()
            .send(b"{\"Name\": \"\xff\xfe\xc3\x28\"}");
        match r {
            Ok(r) => r.code(),
            Err(_) => 0,
        }
    });
    assert!((400..500).contains(&a), "{a}");
    alive(&s);
}

// --- Values ----------------------------------------------------------------

#[test]
fn value_overflowing_number() {
    let s = srv();
    endured(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        b(r#"{"Cells":[{"Tuple":["a","v"]}],"Value":1e999}"#),
    );
    let v = cell(&s, "a", "v");
    assert!(v.is_number() || v.is_null(), "{v}");
}

#[test]
fn value_huge_integer() {
    let s = srv();
    endured(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        b(r#"{"Cells":[{"Tuple":["a","v"]}],"Value":123456789012345678901234567890123456789012345678901234567890}"#),
    );
    let _ = cell(&s, "a", "v");
}

#[test]
fn value_nan_literal_is_refused() {
    let s = srv();
    refused(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        b(r#"{"Cells":[{"Tuple":["a","v"]}],"Value":NaN}"#),
    );
}

#[test]
fn value_as_object_is_refused() {
    let s = srv();
    refused(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        b(r#"{"Cells":[{"Tuple":["a","v"]}],"Value":{"x":1}}"#),
    );
}

#[test]
fn value_as_array_is_refused() {
    let s = srv();
    refused(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        b(r#"{"Cells":[{"Tuple":["a","v"]}],"Value":[1,2]}"#),
    );
}

#[test]
fn value_as_bool() {
    let s = srv();
    endured(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        b(r#"{"Cells":[{"Tuple":["a","v"]}],"Value":true}"#),
    );
}

#[test]
fn value_megabyte_text_into_a_numeric_cell() {
    let s = srv();
    let big = "9".repeat(1 << 20);
    endured(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        Some(json!({ "Cells": [{ "Tuple": ["a", "v"] }], "Value": big }).to_string()),
    );
}

#[test]
fn value_longest_text_survives_restart_and_longer_is_refused() {
    let s = small_server();
    // (5 bytes a repeat: 13107 of them fill the 65535 bytes a text cell holds.)
    let big: String = "é漢".repeat(13_107);
    put(&s, "a", "s", big.clone());
    let a = s.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), update("b", "s", "é漢".repeat(200_000)));
    assert_eq!(a.status, 400, "{}", a.text);
    let s = s.restart();
    assert_eq!(cell(&s, "a", "s"), json!(big));
}

#[test]
fn value_negative_zero_and_subnormal() {
    let s = small_server();
    put(&s, "a", "v", -0.0);
    put(&s, "b", "v", 5e-324);
    let tot = num(&s, "Tot", "v");
    assert!(tot.abs() < 1e-300, "{tot}");
    alive(&s);
}

#[test]
fn values_overflowing_into_an_infinite_total() {
    let s = small_server();
    put(&s, "a", "v", 1.7e308);
    put(&s, "b", "v", 1.7e308);
    let a = s.post(
        "ExecuteMDX?$expand=Cells($select=Value)",
        json!({ "MDX": "SELECT {[A].[A].[Tot]} ON 0 FROM [C] WHERE ([M].[M].[v])" }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    assert!(a.body.is_object(), "the answer is valid JSON: {}", a.text);
    alive(&s);
}

// --- Tuples ----------------------------------------------------------------

#[test]
fn tuple_too_short() {
    let s = srv();
    refused(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        Some(json!({ "Cells": [{ "Tuple": ["a"] }], "Value": 1 }).to_string()),
    );
}

#[test]
fn tuple_too_long() {
    let s = srv();
    refused(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        Some(json!({ "Cells": [{ "Tuple": ["a", "v", "v"] }], "Value": 1 }).to_string()),
    );
}

#[test]
fn tuple_of_an_unknown_element() {
    let s = srv();
    refused(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), Some(update("ghost", "v", 1).to_string()));
}

#[test]
fn tuple_of_empty_names() {
    let s = srv();
    refused(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), Some(update("", "", 1).to_string()));
}

#[test]
fn update_without_cells() {
    let s = srv();
    endured(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        Some(json!({ "Cells": [], "Value": 1 }).to_string()),
    );
    endured(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), Some(json!({ "Value": 1 }).to_string()));
}

#[test]
fn update_cells_empty() {
    let s = srv();
    endured(
        &s,
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".UpdateCells"),
        Some(json!({ "Updates": [] }).to_string()),
    );
}

#[test]
fn update_cells_with_one_bad_cell_writes_none() {
    let s = small_server();
    let a = s.post(
        concat!("Cubes('C')/", schema_alias!(), ".UpdateCells"),
        json!({ "Updates": [
            { "Tuple@odata.bind": bind(&[("A", "a"), ("M", "v")]), "Value": 5 },
            { "Tuple@odata.bind": bind(&[("A", "ghost"), ("M", "v")]), "Value": 6 },
        ] }),
    );
    assert!(a.status >= 400, "{}", a.text);
    assert_eq!(num(&s, "a", "v"), 0.0, "half a refused batch was written");
}

#[test]
fn update_cells_fifty_thousand_in_one_request() {
    let s = Arc::new(serve());
    let leaves: Vec<String> = (0..1000).map(|i| format!("r{i}")).collect();
    let mut els: Vec<Value> = leaves.iter().map(|l| json!({ "Name": l })).collect();
    els.push(json!({ "Name": "All", "Type": "Consolidated" }));
    let edges: Vec<Value> = leaves.iter().map(|l| json!({ "ParentName": "All", "ComponentName": l })).collect();
    s.ok(
        "POST",
        "Dimensions",
        json!({ "Name": "R", "Hierarchies": [{ "Name": "R", "Elements": els, "Edges": edges }] }),
    );
    let cols: Vec<String> = (0..50).map(|i| format!("k{i}")).collect();
    let els: Vec<Value> = cols.iter().map(|l| json!({ "Name": l })).collect();
    s.ok("POST", "Dimensions", json!({ "Name": "K", "Hierarchies": [{ "Name": "K", "Elements": els }] }));
    s.ok("POST", "Cubes", cube("Big", &["R", "K"]));
    let mut updates = Vec::new();
    for r in &leaves {
        for k in &cols {
            updates.push(json!({ "Tuple@odata.bind": bind(&[("R", r), ("K", k)]), "Value": 1 }));
        }
    }
    let body = json!({ "Updates": updates }).to_string();
    let a = raw(&s, "POST", concat!("Cubes('Big')/", schema_alias!(), ".UpdateCells"), Some(body));
    assert!(a.status < 300, "{}", a.text);
    let v = values(&s, "SELECT {[R].[R].[All]} ON 0 FROM [Big] WHERE ([K].[K].[k7])");
    assert_eq!(v, vec![json!(1000)]);
}

#[test]
fn spread_codes_that_make_no_sense() {
    let s = small_server();
    put(&s, "a", "v", 1);
    put(&s, "b", "v", 2);
    let s = Arc::new(s);
    for code in ["P", "PX", "R-1", "S1e308", "P1e999", "GR", "~", "P 5 5", "LS*0", "RP%", "C", "P-0", "PNaN"] {
        endured(
            &s,
            "POST",
            concat!("Cubes('C')/", schema_alias!(), ".Update"),
            Some(update("Tot", "v", code).to_string()),
        );
    }
    let tot = num(&s, "Tot", "v");
    assert!(tot.is_finite(), "{tot}");
}

// --- Names -----------------------------------------------------------------

#[test]
fn dimension_of_an_empty_name() {
    let s = srv();
    refused(&s, "POST", "Dimensions", Some(dimension("", "x", "").to_string()));
}

#[test]
fn dimension_of_a_hundred_thousand_character_name() {
    let s = srv();
    let name = "d".repeat(100_000);
    endured(&s, "POST", "Dimensions", Some(dimension(&name, "x", "").to_string()));
}

#[test]
fn dimension_name_with_a_nul_character() {
    let s = srv();
    endured(&s, "POST", "Dimensions", Some(dimension("a\u{0}b", "x", "").to_string()));
}

#[test]
fn dimension_name_with_quotes_is_refused() {
    let s = srv();
    refused(&s, "POST", "Dimensions", Some(dimension("O'Brien", "x", "").to_string()));
    endured(&s, "GET", "Dimensions('O''Brien')", None);
}

#[test]
fn unicode_names_round_trip_and_restart() {
    let s = serve();
    let names = ["Région ⚡", "ملخص", "e\u{301}cole", "漢字の次元", "👨‍👩‍👧"];
    for (i, n) in names.iter().enumerate() {
        s.ok("POST", "Dimensions", dimension(n, &format!("x{i} y{i}"), ""));
    }
    s.ok("POST", "Cubes", cube("Uni", &names[..2]));
    let s = s.restart();
    for n in names {
        let enc: String = n.replace('\'', "''");
        let a = s.get(&format!("Dimensions('{}')", common_encode(&enc)));
        assert_eq!(a.status, 200, "{n}: {}", a.text);
    }
}

fn common_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~'".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[test]
fn element_names_equal_but_for_case_and_spaces_are_one() {
    let s = srv();
    let a = raw(&s, "POST", "Dimensions", Some(dimension("Dup", "North north NO_RTH", "").to_string()));
    survived(&s, &a, "duplicates");
    let b = raw(&s, "POST", "Dimensions", Some(dimension("Dup2", "North n_orth", "").to_string()));
    survived(&s, &b, "duplicates");
    let c = raw(&s, "POST", "Dimensions", Some(dimension("Dup3", "Big Ben", "").to_string()));
    assert_eq!(c.status, 201, "{}", c.text);
    let d = raw(&s, "POST", "Dimensions", Some(json!({ "Name": "Dup4", "Hierarchies": [{ "Name": "Dup4", "Elements": [{ "Name": "North" }, { "Name": "NORTH" }] }] }).to_string()));
    assert!((400..500).contains(&d.status), "two elements that are one name: {} {}", d.status, d.text);
}

#[test]
fn element_names_with_mdx_brackets_are_queried() {
    let s = serve();
    s.ok("POST", "Dimensions", json!({ "Name": "B", "Hierarchies": [{ "Name": "B", "Elements": [{ "Name": "x]y" }, { "Name": "[z" }, { "Name": "q.r" }] }] }));
    s.ok("POST", "Dimensions", dimension("M", "v", ""));
    s.ok("POST", "Cubes", cube("Br", &["B", "M"]));
    s.ok(
        "POST",
        concat!("Cubes('Br')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["x]y", "v"] }], "Value": 3 }),
    );
    assert_eq!(values(&s, "SELECT {[B].[B].[x]]y]} ON 0 FROM [Br] WHERE ([M].[M].[v])"), vec![json!(3)]);
    let a = s.post("ExecuteMDX", json!({ "MDX": "SELECT {[B].[B].[x]y]} ON 0 FROM [Br]" }));
    assert_ne!(a.status, 0);
    assert_eq!(values(&s, "SELECT {[B].[B].[[z]} ON 0 FROM [Br] WHERE ([M].[M].[v])"), vec![Value::Null]);
}

#[test]
fn cube_of_no_dimensions() {
    let s = srv();
    refused(&s, "POST", "Cubes", Some(cube("Z", &[]).to_string()));
}

#[test]
fn cube_of_one_dimension() {
    let s = srv();
    endured(&s, "POST", "Cubes", Some(cube("One", &["A"]).to_string()));
}

#[test]
fn cube_of_the_same_dimension_twice() {
    let s = srv();
    endured(&s, "POST", "Cubes", Some(cube("Twice", &["A", "A"]).to_string()));
    if s.get("Cubes('Twice')").status == 200 {
        let a = s.post(
            concat!("Cubes('Twice')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple": ["a", "b"] }], "Value": 1 }),
        );
        survived(&s, &a, "a write to a cube of one dimension twice");
    }
}

#[test]
fn cube_of_an_unknown_dimension() {
    let s = srv();
    refused(&s, "POST", "Cubes", Some(cube("Ghostly", &["A", "Nope"]).to_string()));
}

#[test]
fn cube_of_sixty_four_dimensions() {
    let s = Arc::new(serve());
    let mut dims = Vec::new();
    for i in 0..64 {
        let d = format!("D{i}");
        s.ok("POST", "Dimensions", dimension(&d, "x y T:C", "T>x T>y"));
        dims.push(d);
    }
    let refs: Vec<&str> = dims.iter().map(String::as_str).collect();
    let a = raw(&s, "POST", "Cubes", Some(cube("Wide", &refs).to_string()));
    survived(&s, &a, "a wide cube");
    if a.status == 201 {
        let tuple: Vec<&str> = (0..64).map(|i| if i % 2 == 0 { "x" } else { "y" }).collect();
        s.ok(
            "POST",
            concat!("Cubes('Wide')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple": tuple }], "Value": 2 }),
        );
        let where_: Vec<String> = (1..64).map(|i| format!("[D{i}].[D{i}].[T]")).collect();
        let q = format!("SELECT {{[D0].[D0].[T]}} ON 0 FROM [Wide] WHERE ({})", where_.join(","));
        let v = timed(&s, 60, "a total over 64 dimensions", move |s| values(s, &q));
        assert_eq!(v, vec![json!(2)]);
    }
}

#[test]
fn control_object_names_cannot_be_made_by_clients() {
    let s = srv();
    endured(&s, "POST", "Dimensions", Some(dimension("}Fake", "x", "").to_string()));
}

// --- Hierarchies -----------------------------------------------------------

#[test]
fn hierarchy_self_edge_is_refused() {
    let s = srv();
    refused(&s, "POST", "Dimensions", Some(dimension("Self", "T:C", "T>T").to_string()));
}

#[test]
fn hierarchy_cycle_is_refused() {
    let s = srv();
    refused(&s, "POST", "Dimensions", Some(dimension("Cyc", "X:C Y:C Z:C a", "X>Y Y>Z Z>X X>a").to_string()));
}

#[test]
fn hierarchy_edge_added_later_that_closes_a_cycle() {
    let s = srv();
    s.ok("POST", "Dimensions", dimension("Cy2", "X:C Y:C a", "X>Y Y>a"));
    let a = raw(
        &s,
        "POST",
        "Dimensions('Cy2')/Hierarchies('Cy2')/Edges",
        Some(json!({ "ParentName": "Y", "ComponentName": "X", "Weight": 1 }).to_string()),
    );
    survived(&s, &a, "a cycle");
    assert!(a.status >= 400, "a cycle was taken: {}", a.text);
}

#[test]
fn hierarchy_edge_to_a_missing_element() {
    let s = srv();
    endured(&s, "POST", "Dimensions", Some(dimension("Miss", "T:C a", "T>a T>ghost").to_string()));
}

#[test]
fn hierarchy_weights_nan_and_huge() {
    let s = srv();
    let body = r#"{"Name":"W","Hierarchies":[{"Name":"W","Elements":[{"Name":"T","Type":"Consolidated"},{"Name":"a"}],"Edges":[{"ParentName":"T","ComponentName":"a","Weight":1e308}]}]}"#;
    endured(&s, "POST", "Dimensions", b(body));
    endured(&s, "POST", "Dimensions", b(&body.replace("1e308", "\"NaN\"").replace("\"W\"", "\"W2\"")));
}

#[test]
fn hierarchy_two_hundred_thousand_elements() {
    let s = Arc::new(serve());
    let els: Vec<Value> = (0..200_000).map(|i| json!({ "Name": format!("e{i}") })).collect();
    let body = json!({ "Name": "Huge", "Hierarchies": [{ "Name": "Huge", "Elements": els }] }).to_string();
    let a = raw(&s, "POST", "Dimensions", Some(body));
    assert_eq!(a.status, 201, "{}", a.text);
    let a = s.get("Dimensions('Huge')/Hierarchies('Huge')/Elements?$top=3&$select=Name");
    assert_eq!(names(&a.body).len(), 3);
}

#[test]
fn hierarchy_chain_five_thousand_levels_deep() {
    let s = Arc::new(serve());
    let n = 5000;
    let mut els = vec![json!({ "Name": "leaf" })];
    let mut edges = Vec::new();
    for i in 0..n {
        els.push(json!({ "Name": format!("L{i}"), "Type": "Consolidated" }));
        let child = if i == 0 { "leaf".to_string() } else { format!("L{}", i - 1) };
        edges.push(json!({ "ParentName": format!("L{i}"), "ComponentName": child }));
    }
    s.ok(
        "POST",
        "Dimensions",
        json!({ "Name": "Deep", "Hierarchies": [{ "Name": "Deep", "Elements": els, "Edges": edges }] }),
    );
    s.ok("POST", "Dimensions", dimension("M", "v", ""));
    s.ok("POST", "Cubes", cube("DeepC", &["Deep", "M"]));
    s.ok(
        "POST",
        concat!("Cubes('DeepC')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["leaf", "v"] }], "Value": 7 }),
    );
    let q = format!("SELECT {{[Deep].[Deep].[L{}]}} ON 0 FROM [DeepC] WHERE ([M].[M].[v])", n - 1);
    let v = timed(&s, 60, "a total 5000 levels up", move |s| values(s, &q));
    assert_eq!(v, vec![json!(7)]);
    // Every member of the chain on an axis: its display flags ask which
    // member is above which (a minute each, cubic in the depth, before).
    for (p, q) in [
        (
            "ExecuteMDXSetExpression?$expand=Tuples($expand=Members($select=Name))",
            concat!("{", name_prefix!(), "SUBSETALL([Deep].[Deep])}").to_string(),
        ),
        (
            "ExecuteMDXSetExpression?$expand=Tuples($expand=Members($select=Name))",
            format!("{{DESCENDANTS([Deep].[Deep].[L{}])}}", n - 1),
        ),
        (
            "ExecuteMDX?$expand=Cells($select=Value)",
            concat!("SELECT {", name_prefix!(), "SUBSETALL([Deep].[Deep])} ON 0 FROM [DeepC]").to_string(),
        ),
    ] {
        let body = json!({ "MDX": q }).to_string();
        let a = timed(&s, 15, "every member of a deep chain", move |s| s.send_text("POST", p, &[], Some(&body)));
        assert_eq!(a.status, 201, "{q}: {}", a.text);
    }
}

#[test]
fn hierarchy_one_parent_of_a_hundred_thousand_children() {
    let s = Arc::new(serve());
    let mut els: Vec<Value> = (0..100_000).map(|i| json!({ "Name": format!("c{i}") })).collect();
    els.push(json!({ "Name": "P", "Type": "Consolidated" }));
    let edges: Vec<Value> =
        (0..100_000).map(|i| json!({ "ParentName": "P", "ComponentName": format!("c{i}") })).collect();
    let body =
        json!({ "Name": "Flat", "Hierarchies": [{ "Name": "Flat", "Elements": els, "Edges": edges }] }).to_string();
    let a = raw(&s, "POST", "Dimensions", Some(body));
    assert_eq!(a.status, 201, "{}", a.text);
    s.ok("POST", "Dimensions", dimension("M", "v", ""));
    s.ok("POST", "Cubes", cube("FlatC", &["Flat", "M"]));
    s.ok(
        "POST",
        concat!("Cubes('FlatC')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["c99999", "v"] }], "Value": 1 }),
    );
    assert_eq!(values(&s, "SELECT {[Flat].[Flat].[P]} ON 0 FROM [FlatC] WHERE ([M].[M].[v])"), vec![json!(1)]);
}

#[test]
fn deleting_a_dimension_a_cube_uses_is_refused() {
    let s = srv();
    refused(&s, "DELETE", "Dimensions('A')", None);
    put(&s, "a", "v", 3);
    assert_eq!(num(&s, "Tot", "v"), 3.0);
}

// --- URLs and OData options ------------------------------------------------

#[test]
fn url_unbalanced_quote() {
    let s = srv();
    refused(&s, "GET", "Cubes('C", None);
}

#[test]
fn url_doubled_quote_at_the_end() {
    let s = srv();
    endured(&s, "GET", "Cubes('C'')", None);
}

#[test]
fn url_bad_percent_escape() {
    let s = srv();
    endured(&s, "GET", "Cubes('%ZZ%')", None);
}

#[test]
fn url_negative_top() {
    let s = srv();
    endured(&s, "GET", "Dimensions?$top=-1", None);
}

#[test]
fn url_top_beyond_any_integer() {
    let s = srv();
    endured(&s, "GET", "Dimensions?$top=99999999999999999999999999", None);
    endured(&s, "GET", "Dimensions?$skip=18446744073709551615", None);
}

#[test]
fn url_filter_ten_thousand_parentheses() {
    let s = srv();
    let f = format!("{}Name eq 'A'{}", "(".repeat(10_000), ")".repeat(10_000));
    endured(&s, "GET", &format!("Dimensions?$filter={}", common_encode(&f)), None);
}

#[test]
fn url_expand_two_hundred_deep() {
    let s = srv();
    let mut e = String::from("Elements");
    for _ in 0..200 {
        e = format!("Hierarchies($expand={e})");
    }
    endured(&s, "GET", &format!("Dimensions?$expand={}", common_encode(&e)), None);
}

#[test]
fn url_empty_select_and_expand() {
    let s = srv();
    endured(&s, "GET", "Cubes?$select=&$expand=", None);
}

#[test]
fn url_ten_thousand_segments() {
    let s = srv();
    let path = vec!["Dimensions('A')"; 10_000].join("/");
    endured(&s, "GET", &path, None);
}

#[test]
fn url_path_traversal_in_error_log_names() {
    let s = srv();
    for name in [
        "..%2F..%2FCargo.toml",
        "../../Cargo.toml",
        "..\\..\\Cargo.toml",
        "%2e%2e%2f%2e%2e%2fsecret",
        "C:%5CWindows%5Cwin.ini",
    ] {
        let a = endured(&s, "GET", &format!("ErrorLogFiles('{name}')/Content"), None);
        assert!(a.status >= 400, "{name}: {}", &a.text[..a.text.len().min(200)]);
    }
}

#[test]
fn url_path_traversal_in_contents() {
    let s = srv();
    for p in ["Contents('Files')/Contents('..')/Content", "Contents('Files')/Contents('..%2F..%2FCargo.toml')/Content"]
    {
        let a = endured(&s, "GET", p, None);
        assert!(a.status >= 400 || a.text.is_empty(), "{p}: {}", &a.text[..a.text.len().min(200)]);
    }
}

#[test]
fn unknown_http_method() {
    let s = srv();
    endured(&s, "BREW", "Cubes", None);
    endured(&s, "OPTIONS", "Cubes", None);
}

#[test]
fn sandbox_header_naming_no_sandbox() {
    let s = srv();
    let a = timed(&s, 30, "unknown sandbox", |s| {
        s.send(
            "POST",
            concat!("Cubes('C')/", schema_alias!(), ".Update"),
            &[(sandbox_header!(), "NoSuchBox")],
            &update("a", "v", 1),
        )
    });
    survived(&s, &a, "an unknown sandbox");
    assert!(a.status >= 400, "{}", a.text);
    assert_eq!(num(&s, "a", "v"), 0.0, "a write meant for a sandbox landed in the base");
}

#[test]
fn header_of_sixty_four_kilobytes() {
    let s = srv();
    let big = "x".repeat(64 * 1024);
    let a = timed(&s, 30, "huge header", move |s| s.send("GET", "Cubes", &[("X-Pad", &big)], &Value::Null));
    assert_ne!(a.status, 0, "{}", a.text);
    alive(&s);
}

#[test]
fn text_plain_content_type() {
    let s = srv();
    let a = timed(&s, 30, "text/plain", |s| {
        s.send_text(
            "POST",
            concat!("Cubes('C')/", schema_alias!(), ".Update"),
            &[("Content-Type", "text/plain")],
            Some(&update("a", "v", 1).to_string()),
        )
    });
    survived(&s, &a, "text/plain");
}

#[test]
fn gzip_encoding_of_a_body_not_gzipped() {
    let s = srv();
    let a = timed(&s, 30, "bad gzip", |s| {
        s.send_text(
            "POST",
            concat!("Cubes('C')/", schema_alias!(), ".Update"),
            &[("Content-Encoding", "gzip")],
            Some(&update("a", "v", 1).to_string()),
        )
    });
    survived(&s, &a, "bad gzip");
    // (Refused, or the encoding ignored and the body taken as it is.)
    assert!(a.status >= 400 || a.status == 204, "{} {}", a.status, a.text);
}

#[test]
fn ten_megabyte_body() {
    let s = srv();
    let pad = "a".repeat(10 << 20);
    endured(
        &s,
        "POST",
        "Dimensions",
        Some(json!({ "Name": "Pad", "Description": pad, "Hierarchies": [] }).to_string()),
    );
}

#[test]
fn garbage_authorization_on_an_open_server() {
    let s = srv();
    for auth in ["Basic !!!", "Basic", "Bearer", "CAMNamespace ===", "Basic YTpi:extra", ""] {
        let a = timed(&s, 30, "bad auth", move |s| s.send("GET", "Cubes", &[("Authorization", auth)], &Value::Null));
        assert_ne!(a.status, 0);
    }
    alive(&s);
}

// --- Batches -----------------------------------------------------------------

#[test]
fn batch_inside_a_batch() {
    let s = srv();
    let inner = json!({ "requests": [{ "id": "1", "method": "GET", "url": "Cubes" }] });
    let body = json!({ "requests": [{ "id": "1", "method": "POST", "url": "$batch", "headers": { "Content-Type": "application/json" }, "body": inner }] });
    endured(&s, "POST", "$batch", Some(body.to_string()));
}

#[test]
fn batch_of_two_thousand_parts() {
    let s = srv();
    let parts: Vec<Value> = (0..2000)
        .map(|i| json!({ "id": i.to_string(), "method": "POST", "url": concat!("Cubes('C')/", schema_alias!(), ".Update"), "headers": { "Content-Type": "application/json" }, "body": update(if i % 2 == 0 { "a" } else { "b" }, "v", i) }))
        .collect();
    let a = endured(&s, "POST", "$batch", Some(json!({ "requests": parts }).to_string()));
    if a.status == 200 {
        assert_eq!(num(&s, "a", "v"), 1998.0);
        assert_eq!(num(&s, "b", "v"), 1999.0);
    }
}

#[test]
fn batch_of_parts_that_are_not_requests() {
    let s = srv();
    endured(&s, "POST", "$batch", b(r#"{"requests": [1, "x", null, {"id": "1"}]}"#));
    endured(&s, "POST", "$batch", b(r#"{"requests": {"id": "1"}}"#));
}

#[test]
fn batch_parts_depending_on_themselves() {
    let s = srv();
    let body = json!({ "requests": [
        { "id": "1", "dependsOn": ["2"], "method": "GET", "url": "Cubes" },
        { "id": "2", "dependsOn": ["1"], "method": "GET", "url": "Cubes" },
        { "id": "3", "dependsOn": ["3"], "method": "GET", "url": "Cubes" },
    ] });
    endured(&s, "POST", "$batch", Some(body.to_string()));
}
