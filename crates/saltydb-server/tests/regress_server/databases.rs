//! Several databases of one server, configuration, logs, restarts.

use saltydb_server::schema_alias;

use saltydb_server::compat::SCHEMA_ALIAS;

use crate::*;

/// Two databases `One` and `Two`, the default one `Two` when asked.
fn two(default: Option<&str>, tune: impl Fn(&mut DatabaseConfig)) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let mut dbs = vec![database(dir.path(), "One"), database(dir.path(), "Two")];
    for d in &mut dbs {
        d.security.admin_password = ADMIN_PASSWORD.into();
        tune(d);
    }
    let mut config = Config { databases: dbs, ..Config::default() };
    config.server.default_database = default.map(String::from);
    serve_config(dir, &config)
}

fn at(s: &Server, db: &str) -> String {
    format!("{}/{db}/api/v1", s.base.trim_end_matches("/api/v1"))
}

/// The database without a name in the address is the one configured.
#[test]
fn the_default_database_is_the_configured_one() {
    let s = two(Some("Two"), |_| {});
    s.ok("POST", "Dimensions", dimension("D", "x", ""));
    assert_eq!(s.get(&format!("{}/Dimensions('D')", at(&s, "Two"))).status, 200);
    assert_eq!(s.get(&format!("{}/Dimensions('D')", at(&s, "One"))).status, 404);
    assert_eq!(s.get(&format!("{}/Dimensions('D')", at(&s, "two"))).status, 200);
    assert_eq!(s.get(&format!("{}/Dimensions('D')", at(&s, "Three"))).status, 404);
}

/// A cellset, a request answered later and a sandbox of one database are
/// not there in the other.
#[test]
fn what_is_kept_is_each_databases_own() {
    let s = two(None, |_| {});
    for db in ["One", "Two"] {
        let root = at(&s, db);
        for (p, b) in [
            ("Dimensions", dimension("A", "a", "")),
            ("Dimensions", dimension("M", "v", "")),
            ("Cubes", cube("C", &["A", "M"])),
        ] {
            assert_eq!(s.post(&format!("{root}/{p}"), b).status, 201);
        }
    }
    let (one, other) = (at(&s, "One"), at(&s, "Two"));
    let cs = s.ok("POST", &format!("{one}/ExecuteMDX"), json!({ "MDX": "SELECT {[A].[A].[a]} ON 0 FROM [C]" }))["ID"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(s.get(&format!("{one}/Cellsets('{cs}')?$select=ID")).status, 200);
    assert_eq!(s.get(&format!("{other}/Cellsets('{cs}')?$select=ID")).status, 404);
    s.ok("POST", &format!("{one}/Sandboxes"), json!({ "Name": "S" }));
    assert!(names(&s.get(&format!("{other}/Sandboxes")).body).is_empty());
    let a = s.send("GET", &format!("{one}/Dimensions"), &[("Prefer", "respond-async")], &Value::Null);
    let id = a.header("Location").unwrap().to_string();
    assert_eq!(s.get(&format!("{other}/{}", id.trim_start_matches("../"))).status, 404);
}

/// Users of one database are nobody in the other.
#[test]
fn users_are_each_databases_own() {
    let s = two(None, |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let (one, other) = (at(&s, "One"), at(&s, "Two"));
    let auth = basic("Admin", ADMIN_PASSWORD);
    let a = s.send(
        "POST",
        &format!("{one}/Users"),
        &[("Authorization", &auth)],
        &json!({ "Name": "ann", "Password": "pw" }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    let ann = basic("ann", "pw");
    let who =
        |root: &str| s.send("GET", &format!("{root}/ActiveUser"), &[("Authorization", &ann)], &Value::Null).status;
    assert_eq!((who(&one), who(&other)), (200, 401));
}

/// A session of one database is none in the other.
#[test]
fn a_session_is_of_one_database() {
    let s = two(None, |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let (one, other) = (at(&s, "One"), at(&s, "Two"));
    let a = s.send(
        "GET",
        &format!("{one}/ActiveUser"),
        &[("Authorization", &basic("Admin", ADMIN_PASSWORD))],
        &Value::Null,
    );
    let c = a.header("Set-Cookie").unwrap().split(';').next().unwrap().to_string();
    let with = |root: &str| s.send("GET", &format!("{root}/ActiveUser"), &[("Cookie", &c)], &Value::Null).status;
    assert_eq!((with(&one), with(&other)), (200, 401));
}

/// A query of another database needs its cube to be there, and reads it as
/// it is.
#[test]
fn a_query_reads_the_other_databases_rules() {
    let s = two(None, |_| {});
    let (one, other) = (at(&s, "One"), at(&s, "Two"));
    for (p, b) in [
        ("Dimensions", dimension("A", "T:C a b", "T>a T>b*2")),
        ("Dimensions", dimension("M", "v w", "")),
        ("Cubes", cube("C", &["A", "M"])),
    ] {
        assert_eq!(s.post(&format!("{other}/{p}"), b).status, 201);
    }
    s.ok("PATCH", &format!("{other}/Cubes('C')"), json!({ "Rules": "['w'] = N: ['v'] + 1;" }));
    s.ok("POST", &format!("{other}/Cubes('C')/{SCHEMA_ALIAS}.Update"), update("b", "v", 4));
    let v = values_at(
        &s,
        &format!("{one}/"),
        &[],
        "SELECT {[A].[A].[T]} ON 0, {[M].[M].[v],[M].[M].[w]} ON 1 FROM [Two].[C]",
    );
    // v: 4 x 2; w: 1 + 5 x 2
    assert_eq!(v, [json!(8), json!(11)]);
    assert_eq!(
        s.post(&format!("{one}/ExecuteMDX"), json!({ "MDX": "SELECT {[A].[A].[T]} ON 0 FROM [C]" })).status,
        400
    );
}

/// A server started again has the model, the cells, the views and the users
/// it had; sessions and cellsets are gone.
#[test]
fn a_restart_keeps_what_is_stored() {
    let s = serve_secured();
    let auth = basic("Admin", ADMIN_PASSWORD);
    small_by(&s, &[("Authorization", &auth)]);
    add_user(&s, "u1", &[]);
    admin(&s, "POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), update("a", "v", 5));
    let cs = admin(&s, "POST", "ExecuteMDX", json!({ "MDX": "SELECT {[A].[A].[a]} ON 0 FROM [C]" }));
    let cookie = cs.header("Set-Cookie").unwrap().split(';').next().unwrap().to_string();
    let id = cs.body["ID"].as_str().unwrap().to_string();
    s.registry.shutdown();
    let Server { dir, registry, .. } = s;
    drop(registry);
    std::thread::sleep(std::time::Duration::from_millis(200));
    let mut c = DatabaseConfig::in_dir("db", dir.path().to_path_buf());
    c.security.mode = saltydb_server::config::SecurityMode::Basic;
    let s = serve_config(dir, &Config { databases: vec![c], ..Config::default() });
    assert_eq!(s.by("u1", "GET", "ActiveUser?$select=Name", Value::Null).body["Name"], "u1");
    assert_eq!(s.send("GET", "ActiveUser", &[("Cookie", &cookie)], &Value::Null).status, 401);
    assert_eq!(s.by("Admin", "GET", &format!("Cellsets('{id}')"), Value::Null).status, 404);
    let v = values_at(&s, "", &[("Authorization", &auth)], "SELECT {[A].[A].[Tot]} ON 0 FROM [C] WHERE ([M].[M].[v])");
    assert_eq!(v, [json!(5)]);
}

/// Configurations that make no sense are refused before anything is opened.
#[test]
fn configurations_that_make_no_sense() {
    let dir = tempfile::tempdir().unwrap();
    let bad: Vec<(&str, Box<dyn Fn(&mut Config)>)> = vec![
        ("no databases", Box::new(|c| c.databases.clear())),
        (
            "a name twice",
            Box::new(|c| {
                let d = c.databases[0].clone();
                c.databases.push(d);
            }),
        ),
        ("an empty name", Box::new(|c| c.databases[0].name.clear())),
        ("a default that is none", Box::new(|c| c.server.default_database = Some("Nope".into()))),
    ];
    for (what, spoil) in bad {
        let mut c = Config { databases: vec![database(dir.path(), "db")], ..Config::default() };
        spoil(&mut c);
        assert!(c.validate().is_err(), "{what}");
    }
}

/// The configuration shows no secret, in any part.
#[test]
fn the_configuration_shows_no_secret() {
    let s = serve_with(|c| {
        c.security.mode = saltydb_server::config::SecurityMode::Basic;
        c.security.admin_password = "a-very-secret-word".into();
    });
    let auth = basic("Admin", "a-very-secret-word");
    for p in ["StaticConfiguration", "ActiveConfiguration", "Configuration", "Server"] {
        let a = s.send("GET", p, &[("Authorization", &auth)], &Value::Null);
        assert_eq!(a.status, 200, "{p}");
        assert!(!a.text.contains("a-very-secret-word"), "{p}");
    }
}

/// The audit log says who changed what, in order, and is filtered.
#[test]
fn the_audit_log_names_changes_and_their_users() {
    let s = serve_secured();
    let auth = basic("Admin", ADMIN_PASSWORD);
    small_by(&s, &[("Authorization", &auth)]);
    add_user(&s, "da", &["DataAdmin"]);
    s.by("da", "POST", "Dimensions", dimension("ByDa", "x", ""));
    let log = admin(&s, "GET", "AuditLogEntries?$filter=ObjectName eq 'ByDa'", Value::Null);
    let first = &log.body["value"][0];
    assert_eq!((&first["UserName"], &first["ObjectType"]), (&json!("da"), &json!("Dimension")), "{}", log.text);
    let ids: Vec<i64> = admin(&s, "GET", "AuditLogEntries?$select=ID", Value::Null).body["value"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["ID"].as_i64())
        .collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "{ids:?}");
}

/// The service document lists its sets, each of which answers.
#[test]
fn every_set_of_the_service_document_answers() {
    let s = serve();
    small(&s);
    let doc = s.ok("GET", "", Value::Null);
    let sets = doc["value"].as_array().unwrap();
    assert!(sets.iter().any(|e| e["url"] == "Cubes"), "{doc}");
    for e in sets {
        let url = e["url"].as_str().unwrap();
        let a = s.get(url);
        assert!(a.status < 300, "{url}: {} {}", a.status, a.text);
    }
}

/// A start of the server and a change of its configuration over REST are
/// in the audit log, with who made the change.
#[test]
fn starts_and_configuration_changes_are_audited() {
    let s = serve();
    let r = s.patch("ActiveConfiguration", json!({ "Server": { "BatchParallelReads": 3 } }));
    assert_eq!(r.status, 200, "{}", r.text);
    let log = s.get("AuditLogEntries").body["value"].as_array().cloned().unwrap_or_default();
    let started = log.iter().find(|e| e["ObjectType"] == "Server").expect("a start");
    assert!(started["Description"].as_str().unwrap().starts_with("Started (version "), "{started}");
    let changed = log.iter().find(|e| e["ObjectType"] == "Configuration").expect("a change");
    assert_eq!(changed["ObjectName"], "Server.BatchParallelReads");
    assert!(changed["Description"].as_str().unwrap().ends_with(" to 3"), "{changed}");
    assert_eq!(changed["UserName"], "Admin");
    // What is refused leaves nothing.
    assert!(s.patch("ActiveConfiguration", json!({ "Server": { "Port": 1 } })).status >= 400);
    let after = s.get("AuditLogEntries").body["value"].as_array().map_or(0, Vec::len);
    assert_eq!(after, log.len());
}
