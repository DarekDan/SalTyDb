//! Annotations through REST: their cells, errors, rights and what becomes of
//! them when the model changes.

use saltydb_server::schema_alias;

use crate::*;

fn note(text: &str, members: &[(&str, &str)]) -> Value {
    let m: Vec<String> =
        members.iter().map(|(d, e)| format!("Dimensions('{d}')/Hierarchies('{d}')/Members('{e}')")).collect();
    json!({ "Text": text, "ApplicationContext": [{ "Facet@odata.bind": "ApplicationContextFacets('}Cubes')", "Value": "C" }], "DimensionalContext@odata.bind": m })
}

/// A note is changed by who reads its cube; its creator stays, who changed
/// it is named.
#[test]
fn a_changed_note_names_who_changed_it() {
    let s = guarded();
    let a = s.by("u1", "POST", "Annotations", note("mine", &[("A", "a"), ("M", "v")]));
    assert_eq!(a.status, 201, "{}", a.text);
    let id = a.body["ID"].as_str().unwrap().to_string();
    let b = s.by("u2", "PATCH", &format!("Annotations('{id}')"), json!({ "Text": "ours" }));
    assert_eq!(b.status, 200, "{}", b.text);
    assert_eq!(
        (&b.body["Creator"], &b.body["LastUpdatedBy"], &b.body["Text"]),
        (&json!("u1"), &json!("u2"), &json!("ours"))
    );
}

/// Notes of a cube the user may not read are not listed nor found.
#[test]
fn notes_of_a_hidden_cube_are_hidden() {
    let s = guarded();
    let a = admin(&s, "POST", "Annotations", note("secret", &[("A", "a"), ("M", "v")]));
    let id = a.body["ID"].as_str().unwrap().to_string();
    admin(&s, "POST", "Cubes", cube("}CubeSecurity", &["}Cubes", "}Groups"]));
    let l = s.by("u1", "GET", "Annotations", Value::Null);
    assert!(!l.text.contains("secret"), "{}", l.text);
    assert!(s.by("u1", "GET", &format!("Annotations('{id}')"), Value::Null).status >= 400);
    assert!(s.by("u1", "DELETE", &format!("Annotations('{id}')"), Value::Null).status >= 400);
    assert_eq!(admin(&s, "GET", "Annotations/$count", Value::Null).text, "1");
}

/// A note goes with its element and with its cube.
#[test]
fn notes_go_with_what_they_are_about() {
    let s = serve();
    small(&s);
    for e in ["a", "b"] {
        s.ok("POST", "Annotations", note(e, &[("A", e), ("M", "v")]));
    }
    s.ok("DELETE", "Dimensions('A')/Hierarchies('A')/Elements('a')", Value::Null);
    assert_eq!(s.get("Annotations/$count").text, "1");
    s.ok("DELETE", "Cubes('C')", Value::Null);
    assert_eq!(s.get("Annotations/$count").text, "0");
}

/// Regression [Sec-S4]: annotations obey `}ElementSecurity`, `}CellSecurity`,
/// and `ReadOnlyUser` in `}ClientProperties`.
#[test]
fn notes_respect_element_cell_security_and_read_only_users() {
    let s = guarded();
    let a_cell = admin(&s, "POST", "Annotations", note("cell-secret", &[("A", "a"), ("M", "v")]));
    let id_cell = a_cell.body["ID"].as_str().unwrap().to_string();
    let a_elem = admin(&s, "POST", "Annotations", note("elem-secret", &[("A", "b"), ("M", "v")]));
    let id_elem = a_elem.body["ID"].as_str().unwrap().to_string();
    let a_open = admin(&s, "POST", "Annotations", note("public-note", &[("A", "c"), ("M", "v")]));
    let id_open = a_open.body["ID"].as_str().unwrap().to_string();

    // Hide element "b" from G1 via }ElementSecurity_A
    admin(&s, "POST", "Cubes", cube("}ElementSecurity_A", &["A", "}Groups"]));
    right(&s, "}ElementSecurity_A", "a", "G1", "READ");
    right(&s, "}ElementSecurity_A", "c", "G1", "READ");

    // Hide cell ("a", "v") from G1 via }CellSecurity_C
    admin(&s, "POST", "Cubes", cube("}CellSecurity_C", &["A", "M", "}Groups"]));
    admin(
        &s,
        "POST",
        concat!("Cubes('}CellSecurity_C')/", schema_alias!(), ".UpdateCells"),
        json!({
            "Updates": [
                { "Tuple": ["a", "v", "G1"], "Value": "NONE" },
                { "Tuple": ["c", "v", "G1"], "Value": "READ" }
            ]
        }),
    );

    // u1 must only see "public-note", not "cell-secret" or "elem-secret"
    let list = s.by("u1", "GET", "Annotations?$expand=DimensionalContext($select=Name)", Value::Null);
    assert_eq!(list.status, 200, "{}", list.text);
    assert!(!list.text.contains("cell-secret") && !list.text.contains("elem-secret"), "{}", list.text);
    assert!(list.text.contains("public-note"), "{}", list.text);

    for hidden_id in [&id_cell, &id_elem] {
        assert!(s.by("u1", "GET", &format!("Annotations('{hidden_id}')"), Value::Null).status >= 400);
        assert!(
            s.by("u1", "GET", &format!("Annotations('{hidden_id}')/DimensionalContext"), Value::Null).status >= 400
        );
        assert!(s.by("u1", "PATCH", &format!("Annotations('{hidden_id}')"), json!({ "Text": "tamper" })).status >= 400);
        assert!(s.by("u1", "DELETE", &format!("Annotations('{hidden_id}')"), Value::Null).status >= 400);
    }

    // u1 cannot create an annotation on hidden cell ("a", "v")
    let post_hidden = s.by("u1", "POST", "Annotations", note("sneak", &[("A", "a"), ("M", "v")]));
    assert!(post_hidden.status >= 400, "created note on hidden cell: {} {}", post_hidden.status, post_hidden.text);

    // Mark u1 as ReadOnlyUser -> cannot POST, PATCH, or DELETE even on readable ("c", "v")
    admin(
        &s,
        "POST",
        concat!("Cubes('}ClientProperties')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["u1", "ReadOnlyUser"] }], "Value": 1 }),
    );
    assert!(s.by("u1", "POST", "Annotations", note("ro", &[("A", "c"), ("M", "v")])).status >= 400);
    assert!(s.by("u1", "PATCH", &format!("Annotations('{id_open}')"), json!({ "Text": "ro" })).status >= 400);
    assert!(s.by("u1", "DELETE", &format!("Annotations('{id_open}')"), Value::Null).status >= 400);
}
