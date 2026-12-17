//! What users may do through REST: cubes, dimensions, elements, cells,
//! processes, chores, views and subsets of others, the built-in groups,
//! read-only users.

use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use saltydb_server::compat::SCHEMA_ALIAS;

use crate::*;

fn sec_cube(s: &Server, name: &str, dims: &[&str]) {
    admin(s, "POST", "Cubes", cube(name, dims));
}

fn read_as(s: &Server, who: &str, q: &str) -> Answer {
    s.by(
        who,
        "POST",
        "ExecuteMDX?$expand=Axes($expand=Tuples($expand=Members($select=Name))),Cells($select=Ordinal,Value)",
        json!({ "MDX": q }),
    )
}

/// Without security cubes a user reads and writes cells but changes no
/// model, whichever part of it.
#[test]
fn a_user_changes_no_model() {
    let s = guarded();
    let h = "Dimensions('A')/Hierarchies('A')";
    for (method, path, body) in [
        ("POST", "Dimensions".to_string(), json!({ "Name": "X" })),
        ("DELETE", "Dimensions('A')".into(), Value::Null),
        ("POST", "Cubes".into(), cube("K", &["A", "M"])),
        ("DELETE", "Cubes('C')".into(), Value::Null),
        ("PATCH", "Cubes('C')".into(), json!({ "Rules": "['v'] = N: 1;" })),
        ("POST", format!("{h}/Elements"), json!({ "Name": "x" })),
        ("DELETE", format!("{h}/Elements('a')"), Value::Null),
        ("POST", format!("{h}/Edges"), json!({ "ParentName": "Tot", "ComponentName": "a" })),
        ("POST", format!("{h}/ElementAttributes"), json!({ "Name": "x", "Type": "String" })),
        ("POST", format!("{h}/Subsets"), json!({ "Name": "x", "Expression": "{[A].[A].[a]}" })),
        (
            "POST",
            "Cubes('C')/Views".into(),
            json!({ "@odata.type": concat!("#", type_namespace!(), ".MDXView"), "Name": "x", "MDX": "SELECT {[A].[A].[a]} ON 0 FROM [C]" }),
        ),
        ("POST", "Processes".into(), json!({ "Name": "x" })),
        (
            "POST",
            "Chores".into(),
            json!({ "Name": "x", "StartTime": "2030-01-01T00:00:00Z", "Frequency": "P1DT00H00M00S", "Tasks": [] }),
        ),
        ("POST", "Users".into(), json!({ "Name": "x" })),
        ("POST", "Groups".into(), json!({ "Name": "x" })),
        ("DELETE", "Groups('G1')".into(), Value::Null),
        ("PATCH", "Users('u2')".into(), json!({ "Password": "x" })),
        ("PATCH", "ActiveConfiguration".into(), json!({ "Server": { "BatchParallelReads": 1 } })),
    ] {
        let a = s.by("u1", method, &path, body);
        assert!(a.status >= 400, "{method} {path}: {} {}", a.status, a.text);
    }
    assert_eq!(s.by("u1", "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), update("a", "v", 5)).status, 204);
    assert_eq!(
        read_as(&s, "u1", "SELECT {[A].[A].[Tot]} ON 0 FROM [C] WHERE ([M].[M].[v])").body["Cells"][0]["Value"],
        5
    );
}

/// A cube the user may only read: cells, but no writes by any of the ways.
#[test]
fn a_cube_to_read_takes_no_write_by_any_way() {
    let s = guarded();
    sec_cube(&s, "}CubeSecurity", &["}Cubes", "}Groups"]);
    right(&s, "}CubeSecurity", "C", "G1", "READ");
    let q = "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])";
    let cs = read_as(&s, "u1", q);
    assert_eq!(cs.status, 201);
    let id = cs.body["ID"].as_str().unwrap().to_string();
    for (method, path, body) in [
        ("POST", concat!("Cubes('C')/", schema_alias!(), ".Update").to_string(), update("a", "v", 5)),
        ("POST", concat!("Cubes('C')/", schema_alias!(), ".Update").into(), update("Tot", "v", "S5")),
        (
            "POST",
            concat!("Cubes('C')/", schema_alias!(), ".UpdateCells").into(),
            json!({ "Updates": [{ "Tuple": ["a", "v"], "Value": 5 }] }),
        ),
        (
            "POST",
            format!("Cellsets('{id}')/{SCHEMA_ALIAS}.UpdateCells"),
            json!({ "Updates": [{ "Ordinal": 0, "Value": 5 }] }),
        ),
        ("PATCH", format!("Cellsets('{id}')/Cells"), json!([{ "Ordinal": 0, "Value": 5 }])),
    ] {
        let a = s.by("u1", method, &path, body);
        assert!(a.status >= 400, "{method} {path}: {}", a.status);
    }
    assert_eq!(read_as(&s, "Admin", q).body["Cells"][0]["Value"], Value::Null);
}

/// A cube the user may not read is not listed, not found, not queried, not
/// named by its views, rules or dimensions.
#[test]
fn a_hidden_cube_is_nowhere() {
    let s = guarded();
    admin(&s, "POST", "Cubes", cube("Hidden", &["A", "M"]));
    sec_cube(&s, "}CubeSecurity", &["}Cubes", "}Groups"]);
    right(&s, "}CubeSecurity", "C", "G1", "WRITE");
    let listed = s.by("u1", "GET", "Cubes?$select=Name", Value::Null);
    assert!(names(&listed.body).contains(&"C".to_string()) && !listed.text.contains("Hidden"), "{}", listed.text);
    assert_eq!(s.by("u1", "GET", "Cubes/$count?$filter=Name eq 'Hidden'", Value::Null).text, "0");
    for (m, p) in [
        ("GET", "Cubes('Hidden')"),
        ("GET", "Cubes('Hidden')/Views"),
        ("GET", "Cubes('Hidden')/Dimensions"),
        ("POST", concat!("Cubes('Hidden')/", schema_alias!(), ".Update")),
        ("POST", concat!("Cubes('Hidden')/", schema_alias!(), ".TraceCellCalculation")),
    ] {
        let a = s.by("u1", m, p, if m == "POST" { update("a", "v", 1) } else { Value::Null });
        assert!(a.status >= 400, "{m} {p}: {} {}", a.status, a.text);
    }
    assert_eq!(read_as(&s, "u1", "SELECT {[A].[A].[a]} ON 0 FROM [Hidden]").status, 400);
}

/// A hidden dimension: not listed nor found by itself, while the
/// administrator's view of it stays.
#[test]
fn a_hidden_dimension_is_not_listed() {
    let s = guarded();
    admin(&s, "POST", "Dimensions", dimension("Secret", "x y", ""));
    sec_cube(&s, "}DimensionSecurity", &["}Dimensions", "}Groups"]);
    for d in ["A", "M"] {
        right(&s, "}DimensionSecurity", d, "G1", "READ");
    }
    let listed = s.by("u1", "GET", "Dimensions?$select=Name&$filter=not startswith(Name,'}')", Value::Null);
    assert_eq!(names(&listed.body), ["A", "M"]);
    assert_eq!(s.by("u1", "GET", "Dimensions('Secret')", Value::Null).status, 404);
    assert_eq!(s.by("u1", "GET", "Dimensions('Secret')/Hierarchies('Secret')/Elements", Value::Null).status, 404);
    assert_eq!(s.by("Admin", "GET", "Dimensions('Secret')", Value::Null).status, 200);
}

/// The total over hidden elements is the whole; the hidden ones are not
/// among its children.
#[test]
fn hidden_elements_count_in_totals() {
    let s = guarded();
    for (a, v) in [("a", 1), ("b", 10)] {
        admin(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), update(a, "v", v));
    }
    sec_cube(&s, "}ElementSecurity_A", &["A", "}Groups"]);
    for e in ["Tot", "a"] {
        right(&s, "}ElementSecurity_A", e, "G1", "READ");
    }
    let a = read_as(&s, "u1", "SELECT {[A].[A].[Tot],[A].[A].[Tot].Children} ON 0 FROM [C] WHERE ([M].[M].[v])");
    assert_eq!(a.body["Cells"].as_array().unwrap().len(), 2, "{}", a.text);
    assert_eq!((&a.body["Cells"][0]["Value"], &a.body["Cells"][1]["Value"]), (&json!(11), &json!(1)));
}

/// An element to read only: its cells are not written, those of another
/// are, in one request none of them.
#[test]
fn an_element_to_read_refuses_the_whole_list() {
    let s = guarded();
    sec_cube(&s, "}ElementSecurity_A", &["A", "}Groups"]);
    right(&s, "}ElementSecurity_A", "a", "G1", "READ");
    right(&s, "}ElementSecurity_A", "b", "G1", "WRITE");
    assert_eq!(s.by("u1", "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), update("a", "v", 1)).status, 400);
    assert_eq!(s.by("u1", "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), update("b", "v", 1)).status, 204);
    let both = json!({ "Updates": [{ "Tuple": ["b", "v"], "Value": 7 }, { "Tuple": ["a", "v"], "Value": 7 }] });
    assert!(s.by("u1", "POST", concat!("Cubes('C')/", schema_alias!(), ".UpdateCells"), both).status >= 400);
    assert_eq!(
        read_as(&s, "Admin", "SELECT {[A].[A].[b]} ON 0 FROM [C] WHERE ([M].[M].[v])").body["Cells"][0]["Value"],
        1
    );
}

/// A user runs no unsaved process and compiles none.
#[test]
fn a_user_runs_no_unsaved_process() {
    let s = guarded();
    let p = json!({ "Process": { "Name": "x", "PrologProcedure": "CellPutN(1, 'C', 'a', 'v');" } });
    for path in ["ExecuteProcessWithReturn", "CompileProcess"] {
        assert!(s.by("u1", "POST", path, p.clone()).status >= 400, "{path}");
    }
    assert_eq!(
        read_as(&s, "Admin", "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])").body["Cells"][0]["Value"],
        Value::Null
    );
}

/// The data administrator changes the model, not the users; the security
/// administrator the users, not the model; neither runs the server.
#[test]
fn the_administrators_of_parts() {
    let s = guarded();
    add_user(&s, "da", &["DataAdmin"]);
    add_user(&s, "sa", &["SecurityAdmin"]);
    let dim = |n: &str| dimension(n, "x", "");
    assert_eq!(s.by("da", "POST", "Dimensions", dim("D1")).status, 201);
    assert!(s.by("da", "POST", "Users", json!({ "Name": "x" })).status >= 400);
    assert!(s.by("sa", "POST", "Dimensions", dim("D2")).status >= 400);
    assert_eq!(s.by("sa", "POST", "Users", json!({ "Name": "x" })).status, 201);
    for u in ["da", "sa"] {
        assert!(
            s.by(u, "PATCH", "ActiveConfiguration", json!({ "Server": { "BatchParallelReads": 2 } })).status >= 400
        );
    }
    // Neither takes the administrators' place.
    for u in ["da", "sa"] {
        assert!(
            s.by(u, "PATCH", &format!("Users('{u}')"), json!({ "Groups@odata.bind": ["Groups('ADMIN')"] })).status
                >= 400
        );
    }
}

/// A right taken away counts at once, in a session opened before.
#[test]
fn a_right_taken_away_counts_at_once() {
    let s = guarded();
    sec_cube(&s, "}CubeSecurity", &["}Cubes", "}Groups"]);
    right(&s, "}CubeSecurity", "C", "G1", "WRITE");
    let first = s.by("u1", "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), update("a", "v", 1));
    assert_eq!(first.status, 204);
    let cookie = first.header("Set-Cookie").unwrap().split(';').next().unwrap().to_string();
    right(&s, "}CubeSecurity", "C", "G1", "NONE");
    let again = s.send(
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        &[("Cookie", &cookie)],
        &update("a", "v", 2),
    );
    assert!(again.status >= 400, "{}", again.status);
    right(&s, "}CubeSecurity", "C", "G1", "READ");
    assert_eq!(s.send("GET", "Cubes('C')?$select=Name", &[("Cookie", &cookie)], &Value::Null).status, 200);
}

/// A stored cellset read after its user lost the cube shows nothing new,
/// and is not written through.
#[test]
fn a_cellset_is_not_written_once_the_right_is_gone() {
    let s = guarded();
    let cs = read_as(&s, "u1", "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])");
    let id = cs.body["ID"].as_str().unwrap().to_string();
    sec_cube(&s, "}CubeSecurity", &["}Cubes", "}Groups"]);
    let a = s.by(
        "u1",
        "POST",
        &format!("Cellsets('{id}')/{SCHEMA_ALIAS}.UpdateCells"),
        json!({ "Updates": [{ "Ordinal": 0, "Value": 5 }] }),
    );
    assert!(a.status >= 400, "{}", a.status);
}

/// A batch does each request with the sender's rights.
#[test]
fn a_batch_has_its_senders_rights() {
    let s = guarded();
    sec_cube(&s, "}CubeSecurity", &["}Cubes", "}Groups"]);
    right(&s, "}CubeSecurity", "C", "G1", "READ");
    let a = s.by("u1", "POST", "$batch", json!({ "requests": [
        { "id": "1", "method": "GET", "url": "Cubes('C')?$select=Name" },
        { "id": "2", "method": "POST", "url": concat!("Cubes('C')/", schema_alias!(), ".Update"), "headers": { "Content-Type": "application/json" }, "body": update("a", "v", 1) },
        { "id": "3", "method": "POST", "url": "Dimensions", "headers": { "Content-Type": "application/json" }, "body": { "Name": "X" } } ] }));
    let statuses: Vec<i64> =
        a.body["responses"].as_array().unwrap().iter().map(|r| r["status"].as_i64().unwrap()).collect();
    assert_eq!(statuses[0], 200);
    assert!(statuses[1] >= 400 && statuses[2] >= 400, "{statuses:?}");
}

/// The access review names every user with its groups, roles and the
/// rights they give; it is the administrators' and security
/// administrators' to read.
#[test]
fn an_access_review_says_who_may_do_what() {
    let s = guarded();
    admin(&s, "POST", "Cubes", cube("}CubeSecurity", &["}Cubes", "}Groups"]));
    right(&s, "}CubeSecurity", "C", "G1", "WRITE");
    let r = admin(&s, "POST", "saltydb.AccessReview", json!({}));
    assert_eq!(r.status, 200, "{}", r.text);
    let user = |name: &str| {
        r.body["Users"].as_array().unwrap().iter().find(|u| u["Name"] == name).cloned().unwrap_or(Value::Null)
    };
    assert_eq!(user("u1")["Groups"], json!(["G1"]));
    assert_eq!(user("u1")["Cubes"]["C"], "WRITE");
    assert_eq!(user("u1")["Enabled"], true);
    assert_eq!(user("u1")["Roles"], json!([]));
    // (No right: the cube is not named.)
    assert!(user("u2")["Cubes"].get("C").is_none(), "{}", user("u2"));
    assert_eq!(user("Admin")["Roles"], json!(["ADMIN"]));
    assert_eq!(user("Admin")["Cubes"]["C"], "ADMIN");
    assert!(r.body["CellSecurity"].as_array().unwrap().is_empty());
    assert!(s.by("u1", "POST", "saltydb.AccessReview", json!({})).status >= 400);
}

/// A write into a sandbox needs what a write to the cube needs, in a
/// sandbox that is the user's: refused as the write to the cube is where
/// the user may only read, and no sandbox of another's name is written.
#[test]
fn a_sandbox_write_is_checked_as_a_write_to_the_cube() {
    let s = guarded();
    for u in ["u1", "u2"] {
        let made = s.by(u, "POST", "Sandboxes", json!({ "Name": "S", "IncludeInSandboxDimension": false }));
        assert_eq!(made.status, 201, "{}", made.text);
    }
    let inside = concat!("Cubes('C')/", schema_alias!(), ".Update?!sandbox=S");
    assert_eq!(s.by("u1", "POST", inside, update("a", "v", 5)).status, 204);
    sec_cube(&s, "}CubeSecurity", &["}Cubes", "}Groups"]);
    right(&s, "}CubeSecurity", "C", "G1", "READ");
    right(&s, "}CubeSecurity", "C", "G2", "WRITE");
    let base = s.by("u1", "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), update("a", "v", 6));
    let boxed = s.by("u1", "POST", inside, update("a", "v", 6));
    assert!(base.status >= 400 && base.text.contains("No write access"), "{} {}", base.status, base.text);
    assert_eq!(
        (boxed.status, boxed.body["error"]["code"].clone()),
        (base.status, base.body["error"]["code"].clone()),
        "{}",
        boxed.text
    );
    assert_eq!(s.by("u2", "POST", inside, update("a", "v", 7)).status, 204);
    // What each sees in its own: u1 what it wrote before, u2 its 7.
    let q = "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])";
    let seen = |u: &str| {
        s.by(u, "POST", "ExecuteMDX?$expand=Cells($select=Value)&!sandbox=S", json!({ "MDX": q })).body["Cells"][0]
            ["Value"]
            .clone()
    };
    assert_eq!((seen("u1"), seen("u2")), (json!(5), json!(7)));
    // A sandbox the user has none of.
    let none =
        s.by("u1", "POST", concat!("Cubes('C')/", schema_alias!(), ".Update?!sandbox=Other"), update("a", "v", 8));
    assert!(none.status >= 400, "{} {}", none.status, none.text);
}

/// Publishing a sandbox needs what writes of its changes to the cube need:
/// refused where the user may only read, with the sandbox kept.
#[test]
fn a_publish_is_checked_as_writes_to_the_cube() {
    let s = guarded();
    for u in ["u1", "u2"] {
        let made = s.by(u, "POST", "Sandboxes", json!({ "Name": "S", "IncludeInSandboxDimension": false }));
        assert_eq!(made.status, 201, "{}", made.text);
        assert_eq!(
            s.by(u, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update?!sandbox=S"), update("a", "v", 5)).status,
            204
        );
    }
    sec_cube(&s, "}CubeSecurity", &["}Cubes", "}Groups"]);
    right(&s, "}CubeSecurity", "C", "G1", "READ");
    right(&s, "}CubeSecurity", "C", "G2", "WRITE");
    let refused = s.by("u1", "POST", concat!("Sandboxes('S')/", schema_alias!(), ".Publish"), json!({}));
    assert!(refused.status >= 400 && refused.text.contains("No write access"), "{} {}", refused.status, refused.text);
    let changed =
        |u: &str| s.by(u, "GET", "Sandboxes('S')?$select=ChangedCells", Value::Null).body["ChangedCells"].clone();
    assert_eq!(changed("u1"), 1);
    assert_eq!(s.by("u2", "POST", concat!("Sandboxes('S')/", schema_alias!(), ".Publish"), json!({})).status, 204);
    assert_eq!(changed("u2"), 0);
}
