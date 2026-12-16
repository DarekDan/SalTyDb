//! The model through REST where a change has more than one part: whole
//! requests that fail, copies, sort settings, drill-through, picklists,
//! locks, rules, bulk additions.

use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use saltydb_server::compat::SCHEMA_ALIAS;

use crate::runs::{process, run};
use crate::*;

const H: &str = "Dimensions('A')/Hierarchies('A')";

/// A dimension whose second hierarchy is wrong is not made at all.
#[test]
fn a_dimension_is_made_whole_or_not() {
    let s = serve();
    let a = s.post(
        "Dimensions",
        json!({ "Name": "D", "Hierarchies": [
        hierarchy("D", "T:C a", "T>a"),
        hierarchy("H2", "T:C a", "T>missing") ] }),
    );
    assert!(a.status >= 400, "{}", a.status);
    assert_eq!(s.get("Dimensions('D')").status, 404);
    assert_eq!(s.post("Dimensions", dimension("D", "a", "")).status, 201);
}

/// A view places every dimension of its cube once; its query can be read
/// and is of its cube (what it names is looked up when it is run).
#[test]
fn views_that_cannot_be_are_refused() {
    let s = serve();
    small(&s);
    s.ok("POST", "Cubes", cube("D", &["A", "M"]));
    let entry = |d: &str, e: &str| json!({ "Subset": { "Hierarchy@odata.bind": format!("Dimensions('{d}')/Hierarchies('{d}')"), "Elements@odata.bind": [format!("Dimensions('{d}')/Hierarchies('{d}')/Elements('{e}')")] } });
    let native = |columns: Vec<Value>, rows: Vec<Value>| json!({ "@odata.type": concat!("#", type_namespace!(), ".NativeView"), "Name": "N", "Columns": columns, "Rows": rows, "Titles": [] });
    let query = |q: &str| json!({ "@odata.type": concat!("#", type_namespace!(), ".MDXView"), "Name": "Q", "MDX": q });
    let (a, m) = (|| entry("A", "a"), || entry("M", "v"));
    for views in ["Cubes('C')/Views", "Cubes('C')/PrivateViews"] {
        for (body, code) in [
            (native(vec![m()], vec![]), "278"),
            (native(vec![], vec![]), "278"),
            (native(vec![m()], vec![a(), a()]), "278"),
            (native(vec![m()], vec![m()]), "190"),
            (query("SELECT {"), "92"),
            (query(""), "92"),
            (query("SELECT {[A].[A].[a]} ON 0 FROM [D]"), "92"),
            (query("SELECT {[A].[A].[a]} ON 0 FROM [Nope]"), "92"),
        ] {
            let r = s.post(views, body.clone());
            assert_eq!((r.status, &r.body["error"]["code"]), (400, &json!(code)), "{body}: {}", r.text);
        }
        s.ok("POST", views, native(vec![m()], vec![a()]));
        s.ok("POST", views, query("SELECT {[A].[A].[nope]} ON 0 FROM [c]"));
        let r = s.patch(
            &format!("{views}('Q')"),
            json!({ "@odata.type": concat!("#", type_namespace!(), ".MDXView"), "MDX": "SELECT {" }),
        );
        assert_eq!((r.status, &r.body["error"]["code"]), (400, &json!("248")), "{}", r.text);
        assert!(s.get(&format!("{views}('Q')")).body["MDX"].as_str().unwrap().contains("nope"));
    }
}

/// A thousand elements and edges in one request, counted and totalled.
#[test]
fn a_thousand_elements_in_one_request() {
    let s = serve();
    let names: String = (0..1000).map(|i| format!("e{i} ")).collect();
    let edges: String = (0..1000).map(|i| format!("T>e{i}*{} ", i % 3)).collect();
    s.ok("POST", "Dimensions", dimension("A", &format!("T:C {names}"), &edges));
    s.ok("POST", "Dimensions", dimension("M", "v", ""));
    s.ok("POST", "Cubes", cube("C", &["A", "M"]));
    assert_eq!(s.get(&format!("{H}/Elements/$count")).text, "1001");
    assert_eq!(s.get(&format!("{H}/Edges/$count")).text, "1000");
    let updates: Vec<Value> = (0..1000).map(|i| json!({ "Tuple": [format!("e{i}"), "v"], "Value": 1 })).collect();
    assert_eq!(
        s.post(concat!("Cubes('C')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates })).status,
        204
    );
    // 333 x 1 + 333 x 2
    assert_eq!(cell(&s, "T", "v"), 999);
}

/// A copy of a dimension has its attributes and their values; changing the
/// copy leaves the original.
#[test]
fn a_copied_dimension_is_its_own() {
    let s = serve();
    small(&s);
    s.ok("POST", &format!("{H}/ElementAttributes"), json!({ "Name": "Col", "Type": "String" }));
    s.ok(
        "POST",
        concat!("Cubes('}ElementAttributes_A')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["a", "Col"] }], "Value": "red" }),
    );
    let a = s.post(concat!("Dimensions('A')/", schema_alias!(), ".SaveAs"), json!({ "Name": "B" }));
    assert_eq!(a.status, 201, "{}", a.text);
    let b = "Dimensions('B')/Hierarchies('B')";
    assert_eq!(s.get(&format!("{b}/Elements('a')?$select=Attributes/Col")).body["Attributes"]["Col"], "red");
    assert_eq!(s.delete(&format!("{b}/Elements('a')")).status, 204);
    assert_eq!(s.get(&format!("{H}/Elements('a')?$select=Attributes/Col")).body["Attributes"]["Col"], "red");
    assert!(s.post(concat!("Dimensions('A')/", schema_alias!(), ".SaveAs"), json!({ "Name": "B" })).status >= 400);
}

/// `SetComponent` moves a weight, adds a component, and refuses a circle.
#[test]
fn set_component_adds_and_reweights() {
    let s = serve();
    small(&s);
    put(&s, "a", "v", 10);
    let set = |p: &str, c: &str, w: f64| {
        s.post(
            &format!("{H}/Elements('{p}')/{SCHEMA_ALIAS}.SetComponent"),
            json!({ "Element@odata.bind": format!("{H}/Elements('{c}')"), "Weight": w }),
        )
    };
    assert_eq!(set("Tot", "a", 3.0).status, 204);
    assert_eq!(cell(&s, "Tot", "v"), 30);
    s.ok("POST", &format!("{H}/Elements"), json!({ "Name": "Up", "Type": "Consolidated" }));
    assert_eq!(set("Up", "Tot", -1.0).status, 204);
    assert_eq!(cell(&s, "Up", "v"), -30);
    assert!(set("Tot", "Up", 1.0).status >= 400);
    assert_eq!(cell(&s, "Up", "v"), -30);
}

/// `SetElement` puts an element of one hierarchy into another, where it has
/// the same cells.
#[test]
fn set_element_shares_a_leaf() {
    let s = serve();
    small(&s);
    s.ok("POST", "Dimensions('A')/Hierarchies", hierarchy("Alt", "X:C a", "X>a"));
    put(&s, "b", "v", 4);
    let a = s.post(
        concat!("Dimensions('A')/Hierarchies('Alt')/", schema_alias!(), ".SetElement"),
        json!({ "Element@odata.bind": format!("{H}/Elements('b')") }),
    );
    assert_eq!(a.status, 204, "{}", a.text);
    assert_eq!(values(&s, "SELECT {[A].[Alt].[b]} ON 0 FROM [C] WHERE ([M].[M].[v])"), [json!(4)]);
}

/// A picklist of a subset follows the subset.
#[test]
fn a_picklist_follows_its_subset() {
    let s = serve();
    small(&s);
    s.ok("POST", &format!("{H}/Subsets"), json!({ "Name": "Pick", "Expression": "{[A].[A].[Tot].Children}" }));
    s.ok("POST", "Dimensions('M')/Hierarchies('M')/ElementAttributes", json!({ "Name": "Picklist", "Type": "String" }));
    s.ok(
        "POST",
        concat!("Cubes('}ElementAttributes_M')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["s", "Picklist"] }], "Value": "subset:A:Pick" }),
    );
    let list = || {
        let v = s.ok(
            "POST",
            "ExecuteMDX?$expand=Cells($select=PicklistValues)",
            json!({ "MDX": "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[s])" }),
        );
        v["Cells"][0]["PicklistValues"].clone()
    };
    assert_eq!(list(), json!(["a", "b", "c"]));
    s.ok("DELETE", &format!("{H}/Elements('b')"), Value::Null);
    assert_eq!(list(), json!(["a", "c"]));
}

/// The trace of a stored cell, a total and a rule cell.
#[test]
fn a_trace_says_how_a_cell_gets_its_value() {
    let s = serve();
    small(&s);
    put(&s, "a", "v", 2);
    s.ok("PATCH", "Cubes('C')", json!({ "Rules": "['w'] = N: ['v'] * 3;" }));
    let trace = |a: &str, m: &str| {
        s.ok("POST", concat!("Cubes('C')/", schema_alias!(), ".TraceCellCalculation"), json!({ "Tuple@odata.bind": [format!("{H}/Elements('{a}')"), format!("Dimensions('M')/Hierarchies('M')/Elements('{m}')")] }))
    };
    let (t, u, w) = (trace("a", "v"), trace("Tot", "v"), trace("a", "w"));
    assert_eq!((&t["Type"], &t["Value"]), (&json!("Simple"), &json!(2)));
    assert_eq!((&u["Type"], &u["Value"]), (&json!("Consolidation"), &json!(2)));
    assert_eq!((&w["Type"], &w["Value"]), (&json!("Rule"), &json!(6)));
    assert!(w["Statements"].to_string().contains("* 3"), "{w}");
}

/// A locked cube takes no write and no rule; unlocked it does again.
#[test]
fn a_locked_cube_is_unchanged() {
    let s = serve();
    small(&s);
    assert_eq!(s.post(concat!("Cubes('C')/", schema_alias!(), ".Lock"), json!({})).status, 204);
    assert!(s.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), update("a", "v", 1)).status >= 400);
    assert_eq!(s.post(concat!("Cubes('C')/", schema_alias!(), ".Unlock"), json!({})).status, 204);
    put(&s, "a", "v", 1);
    assert_eq!(cell(&s, "a", "v"), 1);
}

/// The stamps of a cube move with its data and its schema.
#[test]
fn the_stamps_of_a_cube() {
    let s = serve();
    small(&s);
    let stamp = || {
        let v = s.ok("GET", "Cubes('C')?$select=LastDataUpdate,LastSchemaUpdate", Value::Null);
        (v["LastDataUpdate"].as_str().unwrap().to_string(), v["LastSchemaUpdate"].as_str().unwrap().to_string())
    };
    let (d0, m0) = stamp();
    std::thread::sleep(std::time::Duration::from_millis(20));
    put(&s, "a", "v", 1);
    let (d1, m1) = stamp();
    assert!(d1 > d0 && m1 == m0, "{d0} {d1} {m0} {m1}");
}

/// An entity's tag moves when it is changed and not when another is.
#[test]
fn a_tag_moves_with_its_object() {
    let s = serve();
    small(&s);
    let tag = |d: &str| {
        s.get(&format!("Dimensions('{d}')/Hierarchies('{d}')?$select=Name")).header("ETag").unwrap().to_string()
    };
    let (a, m) = (tag("A"), tag("M"));
    s.ok("POST", &format!("{H}/Elements"), json!({ "Name": "z", "Type": "Numeric" }));
    assert_ne!(tag("A"), a);
    assert_eq!(tag("M"), m);
}

/// A language asked for changes nothing: the plain attributes are given.
#[test]
fn an_unknown_language_gives_the_plain_attribute() {
    let s = serve();
    small(&s);
    s.ok("POST", &format!("{H}/ElementAttributes"), json!({ "Name": "Caption", "Type": "Alias" }));
    s.ok(
        "POST",
        concat!("Cubes('}ElementAttributes_A')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["a", "Caption"] }], "Value": "First" }),
    );
    let a = s.send(
        "GET",
        &format!("{H}/Elements('a')?$select=Attributes/Caption"),
        &[("Accept-Language", "xx-YY")],
        &Value::Null,
    );
    assert_eq!(a.body["Attributes"]["Caption"], "First");
}

/// Deleting an element that a view, a subset and a rule use: the model goes
/// on, and what does not use it answers as before.
#[test]
fn deleting_an_element_in_use_by_a_subset() {
    let s = serve();
    small(&s);
    put(&s, "a", "v", 1);
    put(&s, "b", "v", 2);
    s.ok(
        "POST",
        &format!("{H}/Subsets"),
        json!({ "Name": "S", "Elements@odata.bind": [format!("{H}/Elements('b')"), format!("{H}/Elements('a')")] }),
    );
    s.ok("DELETE", &format!("{H}/Elements('b')"), Value::Null);
    assert_eq!(names(&s.get(&format!("{H}/Subsets('S')/Elements?$select=Name")).body), ["a"]);
    assert_eq!(cell(&s, "Tot", "v"), 1);
}

/// Nothing written to a number clears it, and a comma may part its
/// thousands; a value that is neither number nor text is refused.
#[test]
fn values_that_are_no_plain_numbers() {
    let s = serve();
    small(&s);
    let at =
        json!(["Dimensions('A')/Hierarchies('A')/Elements('a')", "Dimensions('M')/Hierarchies('M')/Elements('v')"]);
    let write = |value: Value| {
        s.ok(
            "POST",
            concat!("Cubes('C')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": at }], "Value": 9 }),
        );
        s.post(
            concat!("Cubes('C')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": at }], "Value": value }),
        )
        .status
    };
    for (value, status, expect) in [
        (Value::Null, 204, Value::Null),
        (json!(""), 204, Value::Null),
        (json!(" "), 204, Value::Null),
        (json!("1,234"), 204, json!(1234)),
        (json!(" 5 "), 204, json!(5)),
        (json!(true), 400, json!(9)),
        (json!("x"), 400, json!(9)),
    ] {
        assert_eq!((write(value.clone()), cell(&s, "a", "v")), (status, expect), "{value}");
    }
    // A change without a value is none.
    assert_eq!(
        s.post(
            concat!("Cubes('C')/", schema_alias!(), ".UpdateCells"),
            json!({ "Updates": [{ "Tuple@odata.bind": at }] })
        )
        .status,
        400
    );
    let cleared = json!({ "Updates": [{ "Tuple@odata.bind": at, "Value": null }] });
    assert_eq!(s.post(concat!("Cubes('C')/", schema_alias!(), ".UpdateCells"), cleared).status, 204);
    assert_eq!(cell(&s, "a", "v"), Value::Null);
}

/// A value written to a cell with a picklist is in it, whatever its case;
/// an empty one always is, and a process writes what it likes.
#[test]
fn values_out_of_a_picklist() {
    let s = serve();
    small(&s);
    process(
        &s,
        "Lists",
        "AttrInsert('M', '', 'Picklist', 'S'); AttrPutS('static:1:2', 'M', 'v', 'Picklist');
         CellPutN(7, 'C', 'a', 'v');",
    );
    run(&s, "Lists");
    assert_eq!(cell(&s, "a", "v"), 7);
    let at =
        json!(["Dimensions('A')/Hierarchies('A')/Elements('a')", "Dimensions('M')/Hierarchies('M')/Elements('v')"]);
    let write = |value: Value| {
        s.post(
            concat!("Cubes('C')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": at }], "Value": value }),
        )
        .status
    };
    assert_eq!((write(json!(8)), cell(&s, "a", "v")), (400, json!(7)));
    assert_eq!((write(json!(1)), cell(&s, "a", "v")), (204, json!(1)));
    assert_eq!((write(json!("2")), cell(&s, "a", "v")), (204, json!(2)));
    assert_eq!((write(json!(0)), cell(&s, "a", "v")), (204, Value::Null));
    // Through a cellset: 278 with the reference server's text as it is
    // (no full stop added).
    let cs = s.post("ExecuteMDX", json!({ "MDX": "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])" }));
    assert_eq!(cs.status, 201);
    let id = cs.body["ID"].as_str().unwrap().to_string();
    let refused = s.post(
        &format!("Cellsets('{id}')/{SCHEMA_ALIAS}.UpdateCells"),
        json!({ "Updates": [{ "Ordinal": 0, "Value": 8 }] }),
    );
    assert_eq!(refused.status, 400);
    assert_eq!(refused.body["error"]["code"], "278");
    assert_eq!(refused.body["error"]["message"], "ValueNotInPickList");
    assert_eq!(cell(&s, "a", "v"), Value::Null);
}

/// Elements given to a dynamic subset are added to what it holds, in a
/// static one; both at once make none.
#[test]
fn elements_given_to_a_dynamic_subset() {
    let s = serve();
    small(&s);
    let subsets = "Dimensions('A')/Hierarchies('A')/Subsets";
    s.ok("POST", subsets, json!({ "Name": "D", "Expression": "{[A].[A].[a]}" }));
    let b = json!(["Dimensions('A')/Hierarchies('A')/Elements('b')"]);
    s.ok("PATCH", &format!("{subsets}('D')"), json!({ "Elements@odata.bind": b }));
    let d = s.ok("GET", &format!("{subsets}('D')?$expand=Elements($select=Name)"), Value::Null);
    let names: Vec<_> = d["Elements"].as_array().unwrap().iter().map(|e| e["Name"].clone()).collect();
    assert_eq!((d["Expression"].clone(), names), (Value::Null, vec![json!("a"), json!("b")]));
    let both = json!({ "Name": "Both", "Expression": "{[A].[A].[a]}", "Elements@odata.bind": b });
    assert_eq!(s.post(subsets, both).status, 400);
    assert_eq!(s.get(&format!("{subsets}('Both')")).status, 404);
}

/// The rules given to be checked are the ones checked.
#[test]
fn rules_given_to_be_checked() {
    let s = serve();
    small(&s);
    let errors = |body: Value| {
        let a = s.ok("POST", concat!("Cubes('C')/", schema_alias!(), ".CheckRules"), body);
        a["value"].as_array().unwrap().len()
    };
    assert_eq!(errors(json!({ "Rules": "['v'] = N: nope;" })), 1);
    assert_eq!(errors(json!({ "Rules": "['v'] = N: IF(1 = 1, 2);" })), 1);
    assert_eq!(errors(json!({ "Rules": "['v'] = N: 1;" })), 0);
    assert_eq!(errors(json!({})), 0);
}

/// An element deleted through a subset's elements leaves the subset, not
/// its dimension (it was deleted from the dimension, with its cells).
#[test]
fn an_element_taken_out_of_a_subset_stays_in_its_dimension() {
    let s = serve();
    small(&s);
    put(&s, "b", "v", 7.0);
    let el = |e: &str| format!("{H}/Elements('{e}')");
    let listed = |name: &str| -> Vec<String> {
        let r = s.get(&format!("{H}/Subsets('{name}')/Elements?$select=Name"));
        r.body["value"].as_array().unwrap().iter().map(|e| e["Name"].as_str().unwrap().to_string()).collect()
    };
    s.ok(
        "POST",
        &format!("{H}/Subsets"),
        json!({ "Name": "S", "Elements@odata.bind": [el("a"), el("b"), el("c"), el("a")] }),
    );
    for (path, left) in [("Elements('b')", vec!["a", "c", "a"]), ("Elements('a')/$ref", vec!["c"])] {
        assert_eq!(s.delete(&format!("{H}/Subsets('S')/{path}")).status, 204);
        assert_eq!(listed("S"), left, "{path}");
    }
    assert_eq!(s.delete(&format!("{H}/Subsets('S')/Elements('b')")).status, 404);
    assert_eq!(s.delete(&format!("{H}/Subsets('S')/Elements/$ref")).status, 204);
    assert!(listed("S").is_empty());
    // Of an expression: its members then, less the one taken out.
    s.ok("POST", &format!("{H}/Subsets"), json!({ "Name": "E", "Expression": "{[A].[A].[a],[A].[A].[b]}" }));
    assert_eq!(s.delete(&format!("{H}/Subsets('E')/Elements('a')/$ref")).status, 204);
    assert_eq!(listed("E"), ["b"]);
    assert!(s.get(&format!("{H}/Subsets('E')?$select=Expression")).body["Expression"].is_null());
    // The elements and their cells are all there.
    for e in ["a", "b", "c"] {
        assert_eq!(s.get(&el(e)).status, 200, "{e}");
    }
    assert_eq!(values_at(&s, "", &[], "SELECT {[M].[M].[v]} ON 0, {[A].[A].[b]} ON 1 FROM [C]"), [json!(7)]);
}
