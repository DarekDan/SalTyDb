//! Sandboxes through REST: views, cellsets, batches, processes and requests
//! answered later inside one; publishing beside other writes.

use saltydb_server::sandbox_header;
use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use saltydb_server::compat::SCHEMA_ALIAS;

use crate::*;

fn make(s: &Server, name: &str) {
    let a = s.post("Sandboxes", json!({ "Name": name, "IncludeInSandboxDimension": false }));
    assert_eq!(a.status, 201, "{}", a.text);
}

const IN: (&str, &str) = (sandbox_header!(), "S");

fn put_in(s: &Server, a: &str, m: &str, v: impl Into<Value>) -> Answer {
    s.send("POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), &[IN], &update(a, m, v))
}

fn seen(s: &Server, a: &str, m: &str) -> Value {
    values_at(s, "", &[IN], &format!("SELECT {{[A].[A].[{a}]}} ON 0 FROM [C] WHERE ([M].[M].[{m}])")).remove(0)
}

/// A server with a = 1, b = 2 and an empty sandbox S.
fn boxed() -> Server {
    let s = serve();
    small(&s);
    put(&s, "a", "v", 1);
    put(&s, "b", "v", 2);
    make(&s, "S");
    s
}

/// The parameter and the header mean the same sandbox; `[Base]` means none.
#[test]
fn a_sandbox_by_parameter_header_and_none() {
    let s = boxed();
    assert_eq!(put_in(&s, "a", "v", 10).status, 204);
    let q = json!({ "MDX": "SELECT {[A].[A].[Tot]} ON 0 FROM [C] WHERE ([M].[M].[v])" });
    let by = |path: &str, h: &[(&str, &str)]| s.send("POST", path, h, &q).body["Cells"][0]["Value"].clone();
    let x = "ExecuteMDX?$expand=Cells($select=Value)";
    assert_eq!(by(&format!("{x}&!sandbox=S"), &[]), 12);
    assert_eq!(by(x, &[(sandbox_header!(), "s")]), 12);
    assert_eq!(by(x, &[(sandbox_header!(), "[Base]")]), 3);
    assert_eq!(by(x, &[]), 3);
}

/// A view executed inside a sandbox shows the sandbox.
#[test]
fn a_view_inside_a_sandbox() {
    let s = boxed();
    s.ok("POST", "Cubes('C')/Views", json!({ "@odata.type": concat!("#", type_namespace!(), ".MDXView"), "Name": "V", "MDX": "SELECT {[A].[A].[Tot]} ON 0 FROM [C] WHERE ([M].[M].[v])" }));
    put_in(&s, "b", "v", 100);
    let run = |h: &[(&str, &str)]| {
        s.send(
            "POST",
            concat!("Cubes('C')/Views('V')/", schema_alias!(), ".Execute?$expand=Cells($select=Value)"),
            h,
            &json!({}),
        )
        .body["Cells"][0]["Value"]
            .clone()
    };
    assert_eq!((run(&[IN]), run(&[])), (json!(101), json!(3)));
}

/// A cellset made inside a sandbox is written through into it.
#[test]
fn a_cellset_of_a_sandbox_writes_into_it() {
    let s = boxed();
    let cs = s.send(
        "POST",
        "ExecuteMDX",
        &[IN],
        &json!({ "MDX": "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])" }),
    );
    let id = cs.body["ID"].as_str().unwrap().to_string();
    let a = s.send(
        "POST",
        &format!("Cellsets('{id}')/{SCHEMA_ALIAS}.UpdateCells"),
        &[IN],
        &json!({ "Updates": [{ "Ordinal": 0, "Value": 50 }] }),
    );
    assert!(a.status < 300, "{}", a.text);
    assert_eq!((seen(&s, "a", "v"), cell(&s, "a", "v")), (json!(50), json!(1)));
}

/// A request answered later stays in the sandbox it named.
#[test]
fn a_request_answered_later_stays_in_its_sandbox() {
    let s = boxed();
    let a = s.send(
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        &[IN, ("Prefer", "respond-async")],
        &update("a", "v", 9),
    );
    assert_eq!(a.status, 202);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while seen(&s, "a", "v") != json!(9) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(cell(&s, "a", "v"), 1);
}

/// Publishing writes the sandbox's cells over the base and empties it; base
/// cells it did not change keep what others wrote.
#[test]
fn publishing_writes_only_what_was_changed() {
    let s = boxed();
    put_in(&s, "a", "v", 10);
    put_in(&s, "b", "v", 0);
    put_in(&s, "a", "s", "text");
    put(&s, "c", "v", 4);
    assert_eq!(s.post(concat!("Sandboxes('S')/", schema_alias!(), ".Publish"), json!({})).status, 204);
    assert_eq!((cell(&s, "a", "v"), cell(&s, "b", "v"), cell(&s, "c", "v")), (json!(10), Value::Null, json!(4)));
    assert_eq!(cell(&s, "a", "s"), "text");
    // Empty now: a change of the base shows inside.
    put(&s, "a", "v", 11);
    assert_eq!(seen(&s, "a", "v"), 11);
}

/// Publishing into a cube that takes no write any more (a lock) leaves the
/// sandbox as it was.
#[test]
fn a_publish_that_fails_keeps_the_sandbox() {
    let s = boxed();
    put_in(&s, "a", "v", 10);
    s.ok("POST", concat!("Cubes('C')/", schema_alias!(), ".Lock"), json!({}));
    assert!(s.post(concat!("Sandboxes('S')/", schema_alias!(), ".Publish"), json!({})).status >= 400);
    s.ok("POST", concat!("Cubes('C')/", schema_alias!(), ".Unlock"), json!({}));
    assert_eq!((seen(&s, "a", "v"), cell(&s, "a", "v")), (json!(10), json!(1)));
    assert_eq!(s.post(concat!("Sandboxes('S')/", schema_alias!(), ".Publish"), json!({})).status, 204);
    assert_eq!(cell(&s, "a", "v"), 10);
}

/// What the base refuses the sandbox refuses, with the same codes.
#[test]
fn refusals_inside_are_those_outside() {
    let s = boxed();
    for (a, m, v) in [("Tot", "v", json!(5)), ("a", "v", json!("abc")), ("nope", "v", json!(1))] {
        let inside = put_in(&s, a, m, v.clone());
        let outside = s.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), update(a, m, v));
        assert!(inside.status >= 400);
        assert_eq!((inside.status, inside.code()), (outside.status, outside.code()), "{a} {m}");
    }
}

/// A spread inside a sandbox reads the sandbox's leaves: 30 over 10 and 2.
#[test]
fn a_spread_inside_reads_the_sandbox() {
    let s = boxed();
    put_in(&s, "a", "v", 10);
    let a = put_in(&s, "Tot", "v", "P24");
    assert!(a.status < 300, "{}", a.text);
    assert_eq!((seen(&s, "a", "v"), seen(&s, "b", "v")), (json!(20), json!(4)));
    assert_eq!((cell(&s, "a", "v"), cell(&s, "b", "v")), (json!(1), json!(2)));
}

/// Model changes do not go into a sandbox: they are everyone's.
#[test]
fn model_changes_are_everyones() {
    let s = boxed();
    let a = s.send("POST", "Dimensions", &[IN], &dimension("New", "x", ""));
    assert_eq!(a.status, 201, "{}", a.text);
    assert_eq!(s.get("Dimensions('New')").status, 200);
}

/// The parts of a batch may name sandboxes of their own.
#[test]
fn a_batch_over_two_sandboxes() {
    let s = boxed();
    make(&s, "T");
    let w = |id: &str, sb: &str, v: i32| json!({ "id": id, "method": "POST", "url": format!("Cubes('C')/{SCHEMA_ALIAS}.Update?!sandbox={sb}"), "headers": { "Content-Type": "application/json" }, "body": update("a", "v", v) });
    let a = s.post("$batch", json!({ "requests": [w("1", "S", 5), w("2", "T", 6)] }));
    assert_eq!(a.status, 200);
    assert_eq!(seen(&s, "a", "v"), 5);
    let t = values_at(&s, "", &[(sandbox_header!(), "T")], "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([M].[M].[v])");
    assert_eq!((t[0].clone(), cell(&s, "a", "v")), (json!(6), json!(1)));
}

/// A sandbox comes back after the server is started again.
#[test]
fn a_sandbox_survives_a_restart() {
    let s = boxed();
    put_in(&s, "a", "v", 10);
    s.registry.shutdown();
    let Server { dir, registry, .. } = s;
    drop(registry);
    std::thread::sleep(std::time::Duration::from_millis(200));
    let mut c = DatabaseConfig::in_dir("db", dir.path().to_path_buf());
    c.security.admin_password = ADMIN_PASSWORD.into();
    let s = serve_config(dir, &Config { databases: vec![c], ..Config::default() });
    assert_eq!((seen(&s, "a", "v"), cell(&s, "a", "v")), (json!(10), json!(1)));
}

/// One user's sandboxes hold at most `Server.MaxSandboxCellsPerUser`
/// changed cells together in a database with security: a write past it is
/// refused (`500`, code 88) and changes nothing, a cell held already is
/// written again. A database without security has no such limit (every
/// request there is the administrator's, as for the bodies of requests).
#[test]
fn a_users_sandbox_cells_are_limited_where_users_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let mut dbs = vec![database(dir.path(), "Signed"), database(dir.path(), "Open")];
    for d in &mut dbs {
        d.security.admin_password = ADMIN_PASSWORD.into();
    }
    dbs[0].security.mode = saltydb_server::config::SecurityMode::Basic;
    let mut config = Config { databases: dbs, ..Config::default() };
    config.server.max_sandbox_cells_per_user = 2;
    let s = serve_config(dir, &config);
    let auth = basic("Admin", ADMIN_PASSWORD);
    for (db, limited) in [("Signed", true), ("Open", false)] {
        let root = format!("{}/{db}/api/v1", s.base.trim_end_matches("/api/v1"));
        let plain = [("Authorization", auth.as_str())];
        for (path, body) in [
            ("Dimensions", dimension("A", "Tot:C a b c", "Tot>a Tot>b Tot>c*-1")),
            ("Dimensions", dimension("M", "v w s:S", "")),
            ("Cubes", cube("C", &["A", "M"])),
            ("Sandboxes", json!({ "Name": "S" })),
        ] {
            let r = s.send("POST", &format!("{root}/{path}"), &plain, &body);
            assert_eq!(r.status, 201, "{}", r.text);
        }
        let inside = [("Authorization", auth.as_str()), IN];
        let put = |a: &str, v: i32| {
            s.send(
                "POST",
                &format!(concat!("{}/Cubes('C')/", schema_alias!(), ".Update"), root),
                &inside,
                &update(a, "v", v),
            )
        };
        assert_eq!(put("a", 1).status, 204);
        assert_eq!(put("b", 2).status, 204);
        let third = put("c", 3);
        if limited {
            assert_eq!(third.status, 500, "{}", third.text);
            assert_eq!(third.body["error"]["code"], "88", "{}", third.text);
            assert!(third.text.contains("MaxSandboxCellsPerUser"), "{}", third.text);
            assert_eq!(put("a", 5).status, 204);
        } else {
            assert_eq!(third.status, 204, "{}", third.text);
        }
        let shown = s.send("GET", &format!("{root}/Sandboxes('S')?$select=ChangedCells"), &plain, &Value::Null);
        assert_eq!(shown.body["ChangedCells"], if limited { 2 } else { 3 }, "{}", shown.text);
    }
}

/// The sandbox's changed cells, by `$select`.
fn changed(s: &Server, name: &str) -> Value {
    s.get(&format!("Sandboxes('{name}')?$select=ChangedCells")).body["ChangedCells"].clone()
}

/// S with a's w and b's w changed, and a rule that calculates a's w from
/// then on (it was written while the rule left it alone).
fn ruled() -> Server {
    let s = boxed();
    s.ok("PATCH", "Cubes('C')", json!({ "Rules": "['w'] = N: IF(['v'] > 10, ['v'] * 2, STET);" }));
    assert_eq!(put_in(&s, "a", "w", 5).status, 204);
    assert_eq!(put_in(&s, "b", "w", 6).status, 204);
    put(&s, "a", "v", 20);
    assert_eq!(seen(&s, "a", "w"), 40);
    s
}

/// Publishing a sandbox that holds a cell a rule calculates publishes the
/// other cells and leaves that one out, discarded with the rest: 204, an
/// empty sandbox, the rule's value in the base. (It failed whole, and the
/// cell could not be cleared inside either.)
#[test]
fn a_publish_leaves_out_a_cell_a_rule_calculates() {
    let s = ruled();
    let a = s.post(concat!("Sandboxes('S')/", schema_alias!(), ".Publish"), json!({}));
    assert_eq!(a.status, 204, "{}", a.text);
    assert_eq!((cell(&s, "a", "w"), cell(&s, "b", "w"), changed(&s, "S")), (json!(40), json!(6), json!(0)));
    // The rule lets go of a's w: nothing was written there.
    put(&s, "a", "v", 1);
    assert_eq!(cell(&s, "a", "w"), Value::Null);
}

/// A merge into another sandbox leaves the same cells out, and the
/// sandbox merged keeps its own.
#[test]
fn a_merge_leaves_out_a_cell_a_rule_calculates() {
    let s = ruled();
    make(&s, "T");
    let a =
        s.post(concat!("Sandboxes('S')/", schema_alias!(), ".Merge"), json!({ "Target@odata.bind": "Sandboxes('T')" }));
    assert_eq!(a.status, 204, "{}", a.text);
    assert_eq!((changed(&s, "T"), changed(&s, "S")), (json!(1), json!(2)));
    put(&s, "a", "v", 1);
    let in_t = |m: &str| {
        values_at(
            &s,
            "",
            &[(sandbox_header!(), "T")],
            &format!("SELECT {{[A].[A].[{m}]}} ON 0 FROM [C] WHERE ([M].[M].[w])"),
        )
        .remove(0)
    };
    assert_eq!((in_t("a"), in_t("b")), (Value::Null, json!(6)));
}
