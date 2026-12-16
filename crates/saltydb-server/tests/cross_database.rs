//! Cross-database MDX (`FROM [database].[cube]`) and cellset write-back run
//! as the caller's user in the target database, with that database's rights,
//! where the target takes the caller's database's users for its own.

use saltydb_server::schema_alias;

use saltydb_server::compat::SCHEMA_ALIAS;

use saltydb_core::config::SyncMode;
use saltydb_server::config::Config;
use saltydb_server::config::{DatabaseConfig, SecurityMode};
use saltydb_server::testkit::http::{self, Answered};
use serde_json::{json, Value};

fn start(dir: &std::path::Path) -> String {
    let mut config = Config::default();
    let db = |name: &str, mode: SecurityMode| {
        let mut d = DatabaseConfig::in_dir(name, dir.join(name));
        d.storage.sync_mode = SyncMode::Never;
        d.security.mode = mode;
        d.security.admin_password = "admin-pw".into();
        // (The users these tests make have short passwords.)
        d.security.password_minimum_length = 0;
        // b takes a's users for its own; a does not take b's.
        if name == "b" {
            d.security.trust_users_of = vec!["A".into()];
        }
        d
    };
    config.databases = vec![db("a", SecurityMode::Basic), db("b", SecurityMode::Basic), db("open", SecurityMode::None)];
    saltydb_server::testkit::serve(&config).origin()
}

const ADMIN: &str = "Basic YWRtaW46YWRtaW4tcHc="; // admin:admin-pw
const U: &str = "Basic dTpw"; // u:p

fn call(base: &str, db: &str, auth: Option<&str>, method: &str, path: &str, body: Value) -> (u16, Value) {
    let mut headers = vec![("Content-Type", "application/json")];
    if let Some(a) = auth {
        headers.push(("Authorization", a));
    }
    let r = match http::send(method, &format!("{base}/{db}/api/v1/{path}"), &headers, Some(body.to_string().as_bytes()))
    {
        Ok(r) => r,
        Err(e) => panic!("{e}"),
    };
    (r.code(), serde_json::from_str(&r.into_string().unwrap_or_default()).unwrap_or(Value::Null))
}

#[test]
fn cross_database_queries_use_the_target_rights() {
    let dir = tempfile::tempdir().unwrap();
    let base = start(dir.path());
    let adm = |db: &str, method: &str, path: &str, body: Value| {
        let (s, v) = call(&base, db, Some(ADMIN), method, path, body);
        assert!(s < 300, "{db} {method} {path}: {s} {v}");
        v
    };
    // The cube lives in b.
    adm(
        "b",
        "POST",
        "Dimensions",
        json!({ "Name": "R", "Hierarchies": [{ "Name": "R", "Elements": [{ "Name": "r1" }, { "Name": "r2" }] }] }),
    );
    adm(
        "b",
        "POST",
        "Dimensions",
        json!({ "Name": "M", "Hierarchies": [{ "Name": "M", "Elements": [{ "Name": "v" }] }] }),
    );
    adm("b", "POST", "Cubes", json!({ "Name": "C", "Dimensions@odata.bind": ["Dimensions('R')", "Dimensions('M')"] }));
    adm(
        "b",
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple@odata.bind": ["Dimensions('R')/Hierarchies('R')/Elements('r1')", "Dimensions('M')/Hierarchies('M')/Elements('v')"] }], "Value": 5 }),
    );
    adm("a", "POST", "Users", json!({ "Name": "u", "Password": "p" }));
    let mdx = json!({ "MDX": "SELECT {[R].[R].[r1]} ON 0 FROM [b].[C]" });
    let path = "ExecuteMDX?$expand=Cells($select=Value)";

    // u exists only in a.
    let (s, v) = call(&base, "a", Some(U), "POST", path, mdx.clone());
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("65")), "{v}");
    // The admin of a is the admin of b as well (the same user exists there).
    let (s, v) = call(&base, "a", Some(ADMIN), "POST", path, mdx.clone());
    assert_eq!((s, &v["Cells"][0]["Value"]), (201, &json!(5)), "{v}");

    // a does not take b's users for its own: b's administrator, who is one
    // by b's password alone, is nobody in a (security H5).
    adm(
        "a",
        "POST",
        "Dimensions",
        json!({ "Name": "K", "Hierarchies": [{ "Name": "K", "Elements": [{ "Name": "k" }] }] }),
    );
    adm(
        "a",
        "POST",
        "Dimensions",
        json!({ "Name": "L", "Hierarchies": [{ "Name": "L", "Elements": [{ "Name": "l" }] }] }),
    );
    adm("a", "POST", "Cubes", json!({ "Name": "KL", "Dimensions@odata.bind": ["Dimensions('K')", "Dimensions('L')"] }));
    let (s, v) =
        call(&base, "b", Some(ADMIN), "POST", path, json!({ "MDX": "SELECT {[K].[K].[k]} ON 0 FROM [a].[KL]" }));
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("65")), "{v}");
    let reach = "WITH MEMBER [M].[M].[x] AS [a].[KL].([K].[K].[k],[L].[L].[l]) SELECT {[M].[M].[x]} ON 0 FROM [C]";
    let (s, v) = call(&base, "b", Some(ADMIN), "POST", path, json!({ "MDX": reach }));
    assert!(s >= 400 || v["Cells"][0]["Value"].is_null(), "{s} {v}");

    // u in b, but without rights on C once }CubeSecurity exists.
    adm("b", "POST", "Groups", json!({ "Name": "G" }));
    adm("b", "POST", "Users", json!({ "Name": "u", "Password": "other", "Groups@odata.bind": ["Groups('G')"] }));
    adm(
        "b",
        "POST",
        "Cubes",
        json!({ "Name": "}CubeSecurity", "Dimensions@odata.bind": ["Dimensions('}Cubes')", "Dimensions('}Groups')"] }),
    );
    let level = |v: &str| {
        adm(
            "b",
            "POST",
            concat!("Cubes('%7DCubeSecurity')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": ["Dimensions('}Cubes')/Hierarchies('}Cubes')/Elements('C')", "Dimensions('}Groups')/Hierarchies('}Groups')/Elements('G')"] }], "Value": v }),
        );
    };
    let (s, _) = call(&base, "a", Some(U), "POST", path, mdx.clone());
    assert_eq!(s, 400);

    // READ in b: the query works, writing back through the cellset does not.
    level("READ");
    let (s, v) = call(&base, "a", Some(U), "POST", "ExecuteMDX?$expand=Cells($select=Value)", mdx.clone());
    assert_eq!((s, &v["Cells"][0]["Value"]), (201, &json!(5)), "{v}");
    let id = v["ID"].as_str().unwrap().to_string();
    let update = json!({ "Updates": [{ "Ordinal": 0, "Value": 7 }] });
    let (s, v) =
        call(&base, "a", Some(U), "POST", &format!("Cellsets('{id}')/{SCHEMA_ALIAS}.UpdateCells"), update.clone());
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("144")), "{v}");

    // WRITE in b: the write-back lands in b.
    level("WRITE");
    let (s, v) = call(&base, "a", Some(U), "POST", &format!("Cellsets('{id}')/{SCHEMA_ALIAS}.UpdateCells"), update);
    assert_eq!(s, 204, "{v}");
    let v = adm(
        "b",
        "POST",
        "ExecuteMDX?$expand=Cells($select=Value)",
        json!({ "MDX": "SELECT {[R].[R].[r1]} ON 0 FROM [C]" }),
    );
    assert_eq!(v["Cells"][0]["Value"], json!(7));

    // A database without security cannot reach one with security.
    let (s, v) = call(&base, "open", None, "POST", path, mdx);
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("65")), "{v}");
    // The other way around is open.
    adm(
        "open",
        "POST",
        "Dimensions",
        json!({ "Name": "O", "Hierarchies": [{ "Name": "O", "Elements": [{ "Name": "o" }] }] }),
    );
    adm(
        "open",
        "POST",
        "Dimensions",
        json!({ "Name": "O2", "Hierarchies": [{ "Name": "O2", "Elements": [{ "Name": "x" }] }] }),
    );
    adm(
        "open",
        "POST",
        "Cubes",
        json!({ "Name": "OC", "Dimensions@odata.bind": ["Dimensions('O')", "Dimensions('O2')"] }),
    );
    let (s, v) =
        call(&base, "a", Some(U), "POST", path, json!({ "MDX": "SELECT {[O].[O].[o]} ON 0 FROM [open].[OC]" }));
    assert_eq!(s, 201, "{v}");
}

/// `[database].[cube].(tuple)` inside an expression reads a cube of another
/// database: the tuple is resolved there, dimensions it leaves out follow
/// the query's current members by name, and the caller needs rights there.
#[test]
fn cube_tuples_reach_other_databases() {
    let dir = tempfile::tempdir().unwrap();
    let base = start(dir.path());
    let adm = |db: &str, method: &str, path: &str, body: Value| {
        let (s, v) = call(&base, db, Some(ADMIN), method, path, body);
        assert!(s < 300, "{db} {method} {path}: {s} {v}");
        v
    };
    let put = |db: &str, cube: &str, dims: [&str; 2], elements: [&str; 2], value: Value| {
        let tuple: Vec<String> = dims
            .iter()
            .zip(elements)
            .map(|(d, e)| format!("Dimensions('{d}')/Hierarchies('{d}')/Elements('{e}')"))
            .collect();
        adm(
            db,
            "POST",
            &format!("Cubes('{cube}')/{SCHEMA_ALIAS}.Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": tuple }], "Value": value }),
        );
    };
    // a: Sales (Period x Measure). b: Rates (Period x Kind), with one
    // period more and one less than a.
    adm(
        "a",
        "POST",
        "Dimensions",
        json!({ "Name": "Period", "Hierarchies": [{ "Name": "Period", "Elements": [{ "Name": "Jan" }, { "Name": "Feb" }, { "Name": "Mar" }] }] }),
    );
    adm(
        "a",
        "POST",
        "Dimensions",
        json!({ "Name": "Measure", "Hierarchies": [{ "Name": "Measure", "Elements": [{ "Name": "Units" }] }] }),
    );
    adm(
        "a",
        "POST",
        "Cubes",
        json!({ "Name": "Sales", "Dimensions@odata.bind": ["Dimensions('Period')", "Dimensions('Measure')"] }),
    );
    for (p, v) in [("Jan", 10), ("Feb", 20), ("Mar", 30)] {
        put("a", "Sales", ["Period", "Measure"], [p, "Units"], json!(v));
    }
    adm(
        "b",
        "POST",
        "Dimensions",
        json!({ "Name": "Period", "Hierarchies": [{ "Name": "Period", "Elements": [{ "Name": "Year" }, { "Name": "Jan" }, { "Name": "Feb" }] }] }),
    );
    adm(
        "b",
        "POST",
        "Dimensions",
        json!({ "Name": "Kind", "Hierarchies": [{ "Name": "Kind", "Elements": [{ "Name": "plan" }, { "Name": "rate" }] }] }),
    );
    adm(
        "b",
        "POST",
        "Cubes",
        json!({ "Name": "Rates", "Dimensions@odata.bind": ["Dimensions('Period')", "Dimensions('Kind')"] }),
    );
    for (p, k, v) in [("Year", "rate", 9), ("Jan", "rate", 2), ("Feb", "rate", 3), ("Jan", "plan", 100)] {
        put("b", "Rates", ["Period", "Kind"], [p, k], json!(v));
    }
    let path = "ExecuteMDX?$expand=Cells($select=Value)";
    let mdx = "WITH MEMBER [Measure].[Measure].[Rate] AS [b].[Rates].([Kind].[Kind].[rate]) \
               MEMBER [Measure].[Measure].[Value] AS [Measure].[Measure].[Units] * [b].[Rates].([Kind].[Kind].[rate]) \
               MEMBER [Measure].[Measure].[Feb rate] AS [b].[Rates].([Period].[Period].[Feb], [Kind].[Kind].[rate]) \
               MEMBER [Measure].[Measure].[Default] AS [b].[Rates].([Period].[Period].[Jan]) \
               MEMBER [Measure].[Measure].[Own] AS [a].[Sales].([Period].[Period].[Jan], [Measure].[Measure].[Units]) \
               SELECT {[Measure].[Measure].[Units], [Measure].[Measure].[Rate], [Measure].[Measure].[Value], [Measure].[Measure].[Feb rate], [Measure].[Measure].[Default], [Measure].[Measure].[Own]} ON 0, \
               {[Period].[Period].Members} ON 1 FROM [Sales]";
    let v = adm("a", "POST", path, json!({ "MDX": mdx }));
    let values: Vec<&Value> = v["Cells"].as_array().unwrap().iter().map(|c| &c["Value"]).collect();
    // Jan and Feb take b's rate of the same period; Mar is not in b, so the
    // default member there (Year) answers. Kind left out: its default (plan).
    assert_eq!(
        values,
        [
            &json!(10),
            &json!(2),
            &json!(20),
            &json!(3),
            &json!(100),
            &json!(10),
            &json!(20),
            &json!(3),
            &json!(60),
            &json!(3),
            &json!(100),
            &json!(10),
            &json!(30),
            &json!(9),
            &json!(270),
            &json!(3),
            &json!(100),
            &json!(10),
        ]
    );
    // In a filter.
    let v = adm(
        "a",
        "POST",
        "ExecuteMDX?$expand=Axes($expand=Tuples($expand=Members($select=Name)))",
        json!({ "MDX": "SELECT {Filter([Period].[Period].Members, [b].[Rates].([Kind].[Kind].[rate]) >= 3)} ON 0 FROM [Sales]" }),
    );
    let names: Vec<&str> =
        v["Axes"][0]["Tuples"].as_array().unwrap().iter().map(|t| t["Members"][0]["Name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Feb", "Mar"]);
    // Unknown databases, cubes and members are errors.
    for (bad, status) in [
        ("[nowhere].[Rates].([Kind].[Kind].[rate])", 404),
        ("[b].[Nope].([Kind].[Kind].[rate])", 400),
        ("[b].[Rates].([Kind].[Kind].[nope])", 400),
    ] {
        let q = format!(
            "WITH MEMBER [Measure].[Measure].[X] AS {bad} SELECT {{[Measure].[Measure].[X]}} ON 0 FROM [Sales]"
        );
        let (s, v) = call(&base, "a", Some(ADMIN), "POST", path, json!({ "MDX": q }));
        assert_eq!(s, status, "{bad}: {v}");
    }
    // A user of a who is nobody in b reads nothing there.
    adm("a", "POST", "Users", json!({ "Name": "u", "Password": "p" }));
    let one = json!({ "MDX": "WITH MEMBER [Measure].[Measure].[Rate] AS [b].[Rates].([Kind].[Kind].[rate]) SELECT {[Measure].[Measure].[Rate]} ON 0, {[Period].[Period].[Jan]} ON 1 FROM [Sales]" });
    let (s, v) = call(&base, "a", Some(U), "POST", path, one.clone());
    assert_eq!(v["error"]["code"].as_str(), Some("65"), "{s} {v}");
    // Known in b, and allowed to read the cube: the value.
    adm("b", "POST", "Users", json!({ "Name": "u", "Password": "other" }));
    let (s, v) = call(&base, "a", Some(U), "POST", path, one);
    assert_eq!((s, &v["Cells"][0]["Value"]), (201, &json!(2)), "{v}");
}

/// A cube an expression names (`[cube].(tuple)`, `LookupCube`) is read with
/// the caller's rights, as the cube of the query is: no rights on the cube
/// is an error, and a cell hidden by cell security is empty, by the query's
/// own cube's name as well.
#[test]
fn cubes_named_in_expressions_keep_their_security() {
    let dir = tempfile::tempdir().unwrap();
    let base = start(dir.path());
    let adm = |method: &str, path: &str, body: Value| {
        let (s, v) = call(&base, "a", Some(ADMIN), method, path, body);
        assert!(s < 300, "{method} {path}: {s} {v}");
        v
    };
    let dim = |name: &str, elements: &[&str]| {
        let elements: Vec<Value> = elements.iter().map(|e| json!({ "Name": e })).collect();
        adm("POST", "Dimensions", json!({ "Name": name, "Hierarchies": [{ "Name": name, "Elements": elements }] }));
    };
    dim("Berth", &["b1", "b2"]);
    dim("Tally", &["v"]);
    let cell = |cube: &str, dims: &[(&str, &str)], value: Value| {
        let tuple: Vec<String> =
            dims.iter().map(|(d, e)| format!("Dimensions('{d}')/Hierarchies('{d}')/Elements('{e}')")).collect();
        adm(
            "POST",
            &format!("Cubes('{}')/{SCHEMA_ALIAS}.Update", cube.replace('}', "%7D")),
            json!({ "Cells": [{ "Tuple@odata.bind": tuple }], "Value": value }),
        );
    };
    for (cube, values) in [("Seen", [5, 6]), ("Kept", [7, 8])] {
        adm(
            "POST",
            "Cubes",
            json!({ "Name": cube, "Dimensions@odata.bind": ["Dimensions('Berth')", "Dimensions('Tally')"] }),
        );
        cell(cube, &[("Berth", "b1"), ("Tally", "v")], json!(values[0]));
        cell(cube, &[("Berth", "b2"), ("Tally", "v")], json!(values[1]));
    }
    adm("POST", "Groups", json!({ "Name": "G" }));
    adm("POST", "Users", json!({ "Name": "u", "Password": "p", "Groups@odata.bind": ["Groups('G')"] }));
    adm(
        "POST",
        "Cubes",
        json!({ "Name": "}CubeSecurity", "Dimensions@odata.bind": ["Dimensions('}Cubes')", "Dimensions('}Groups')"] }),
    );
    cell("}CubeSecurity", &[("}Cubes", "Seen"), ("}Groups", "G")], json!("READ"));
    adm(
        "POST",
        "Cubes",
        json!({ "Name": "}CellSecurity_Seen", "Dimensions@odata.bind": ["Dimensions('Berth')", "Dimensions('Tally')", "Dimensions('}Groups')"] }),
    );
    cell("}CellSecurity_Seen", &[("Berth", "b2"), ("Tally", "v"), ("}Groups", "G")], json!("NONE"));

    let member = |expr: &str| json!({ "MDX": format!("WITH MEMBER [Tally].[Tally].[x] AS {expr} SELECT {{[Tally].[Tally].[x]}} ON 0 FROM [Seen] WHERE ([Berth].[Berth].[b1])") });
    let path = "ExecuteMDX?$expand=Cells($select=Value)";
    let ask = |who: &str, expr: &str| call(&base, "a", Some(who), "POST", path, member(expr));

    // The administrator reads all of it.
    for (expr, expected) in [
        ("[Kept].([Berth].[Berth].[b2], [Tally].[Tally].[v])", 8),
        ("[Seen].([Berth].[Berth].[b2], [Tally].[Tally].[v])", 6),
        ("LookupCube(\"Kept\", \"([Berth].[Berth].[b1], [Tally].[Tally].[v])\")", 7),
    ] {
        let (s, v) = ask(ADMIN, expr);
        assert_eq!((s, &v["Cells"][0]["Value"]), (201, &json!(expected)), "{expr}: {v}");
    }
    // u: the cube without rights is an error, however it is named.
    for expr in [
        "[Kept].([Berth].[Berth].[b2], [Tally].[Tally].[v])",
        "[Kept].([Tally].[Tally].[v])",
        "LookupCube(\"Kept\", \"([Berth].[Berth].[b1], [Tally].[Tally].[v])\")",
        "IIF([Kept].([Berth].[Berth].[b1], [Tally].[Tally].[v]) > 6, 1, 2)",
    ] {
        // (LookupCube gives the reason inside its own error.)
        let (s, v) = ask(U, expr);
        assert_eq!(s, 400, "{expr}: {v}");
        let error = &v["error"];
        assert!(
            error["code"] == "65"
                || error["message"].as_str().is_some_and(|m| m.contains("ObjectSecurityNoReadRights")),
            "{expr}: {v}"
        );
    }
    // u: the cell it may read, and the hidden one, empty by the cube's name
    // as it is by its members alone.
    let (s, v) = ask(U, "[Seen].([Berth].[Berth].[b1], [Tally].[Tally].[v])");
    assert_eq!((s, &v["Cells"][0]["Value"]), (201, &json!(5)), "{v}");
    for expr in [
        "[Seen].([Berth].[Berth].[b2], [Tally].[Tally].[v])",
        "([Berth].[Berth].[b2], [Tally].[Tally].[v])",
        "LookupCube(\"Seen\", \"([Berth].[Berth].[b2], [Tally].[Tally].[v])\")",
    ] {
        let (s, v) = ask(U, expr);
        assert_eq!((s, &v["Cells"][0]["Value"]), (201, &Value::Null), "{expr}: {v}");
    }
    let (s, v) = ask(U, "IIF([Seen].([Berth].[Berth].[b2], [Tally].[Tally].[v]) > 5, 1, 2)");
    assert_eq!((s, &v["Cells"][0]["Value"]), (201, &json!(2)), "{v}");
    // A set worked out without a cube of its own: the same.
    let set = json!({ "MDX": "{Filter({[Berth].[Berth].Members}, [Kept].([Tally].[Tally].[v]) > 7)}" });
    let (s, v) = call(
        &base,
        "a",
        Some(U),
        "POST",
        "ExecuteMDXSetExpression?$expand=Tuples($expand=Members($select=Name))",
        set.clone(),
    );
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("65")), "{v}");
    let (s, v) = call(
        &base,
        "a",
        Some(ADMIN),
        "POST",
        "ExecuteMDXSetExpression?$expand=Tuples($expand=Members($select=Name))",
        set,
    );
    assert_eq!((s, v["Tuples"].as_array().map(Vec::len)), (201, Some(1)), "{v}");
}

/// The event log and the loggers are the server's: an operator of another
/// database than the default one sets no logger (security L3).
#[test]
fn loggers_are_set_by_the_servers_operators() {
    let dir = tempfile::tempdir().unwrap();
    let base = start(dir.path());
    let level = json!({ "Level": "Debug" });
    let (s, v) = call(&base, "b", Some(ADMIN), "PATCH", "Loggers('SalTyDB.Server')", level.clone());
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("63")), "{v}");
    let (s, _) = call(&base, "b", Some(ADMIN), "GET", "Loggers", Value::Null);
    assert_eq!(s, 200);
    let (s, v) = call(&base, "b", Some(ADMIN), "GET", "MessageLogEntries", Value::Null);
    assert_eq!(s, 200, "{v}");
    // The default database's operator: allowed (the test runs no event log).
    let (s, v) = call(&base, "a", Some(ADMIN), "PATCH", "Loggers('SalTyDB.Server')", level);
    assert_ne!(s, 403, "{v}");
}
