//! What one user's queries hold together is bounded (`UserQueriesMemoryMb`,
//! security audit M7) in a database with security; a database without
//! has no users to tell apart. A test binary of its own: the bound is the
//! process's.

use saltydb_core::config::SyncMode;
use saltydb_server::config::Config;
use saltydb_server::config::{DatabaseConfig, SecurityMode};
use saltydb_server::testkit::http::{self, Answered};
use serde_json::{json, Value};

const ADMIN: &str = "Basic YWRtaW46YWRtaW4tcHc="; // admin:admin-pw

fn call(base: &str, db: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
    let headers = [("Content-Type", "application/json"), ("Authorization", ADMIN)];
    let r =
        http::send(method, &format!("{base}/{db}/api/v1/{path}"), &headers, Some(body.to_string().as_bytes())).unwrap();
    (r.code(), serde_json::from_str(&r.into_string().unwrap_or_default()).unwrap_or(Value::Null))
}

/// A cube of 300 x 300 cells: a grid of all of them is estimated at about
/// 3.6 MB.
fn model(base: &str, db: &str) {
    for d in ["A", "B"] {
        let elements: Vec<Value> = (0..300).map(|i| json!({ "Name": format!("{d}{i}") })).collect();
        let body = json!({ "Name": d, "Hierarchies": [{ "Name": d, "Elements": elements }] });
        assert_eq!(call(base, db, "POST", "Dimensions", body).0, 201);
    }
    let cube = json!({ "Name": "C", "Dimensions@odata.bind": ["Dimensions('A')", "Dimensions('B')"] });
    assert_eq!(call(base, db, "POST", "Cubes", cube).0, 201);
}

#[test]
fn a_users_queries_are_held_to_their_share_of_memory() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.server.user_queries_memory_mb = 1;
    let db = |name: &str, mode: SecurityMode| {
        let mut d = DatabaseConfig::in_dir(name, dir.path().join(name));
        d.storage.sync_mode = SyncMode::Never;
        d.security.mode = mode;
        d.security.admin_password = "admin-pw".into();
        d
    };
    config.databases = vec![db("secured", SecurityMode::Basic), db("open", SecurityMode::None)];
    let base = saltydb_server::testkit::serve(&config).origin();
    let grid = json!({ "MDX": "SELECT {[A].[A].Members} ON 0, {[B].[B].Members} ON 1 FROM [C]" });
    for name in ["secured", "open"] {
        model(&base, name);
    }
    let (s, v) = call(&base, "secured", "POST", "ExecuteMDX", grid.clone());
    assert_eq!(s, 500, "{v}");
    assert_eq!(v["error"]["code"], "88", "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("one user's may hold 1 MB"), "{v}");
    // A smaller query of the same user is answered: what was refused is
    // not held.
    let row = json!({ "MDX": "SELECT {[A].[A].Members} ON 0, {[B].[B].[B0]} ON 1 FROM [C]" });
    assert_eq!(call(&base, "secured", "POST", "ExecuteMDX", row).0, 201);
    // Without security the bound does not apply.
    let (s, v) = call(&base, "open", "POST", "ExecuteMDX", grid);
    assert_eq!(s, 201, "{v}");
    assert_eq!(saltydb_core::mdx::query_memory().held(), 0, "every query gave back what it held");
}
