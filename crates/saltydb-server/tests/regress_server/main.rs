//! Regression tests of the server over HTTP by area, each module one area:
//! every test starts a server of its own on a port of its own. Expected
//! values are worked out by hand or were read from the reference server.

use saltydb_server::schema_alias;

use saltydb_server::compat::SCHEMA_ALIAS;

use saltydb_server::testkit::http::{self, Answered};
use std::path::Path;
use std::sync::Arc;

use saltydb_server::config::Config;
use saltydb_server::config::DatabaseConfig;
use saltydb_server::Registry;
use serde_json::{json, Value};

mod access;
mod annotations;
mod databases;
mod model;
mod requests;
mod runs;
mod sandboxes;
mod schema;
mod sessions;

pub struct Server {
    pub base: String,
    pub registry: Arc<Registry>,
    pub dir: tempfile::TempDir,
    agent: ureq::Agent,
}

pub struct Answer {
    pub status: u16,
    pub body: Value,
    pub text: String,
    pub headers: Vec<(String, String)>,
}

impl Answer {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or("")
    }
}

/// The administrator's password where a test turns security on.
pub const ADMIN_PASSWORD: &str = "admin-pw";

pub fn serve_with(tune: impl FnOnce(&mut DatabaseConfig)) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let served = saltydb_server::testkit::serve_database("db", dir.path(), |c| {
        c.security.admin_password = ADMIN_PASSWORD.into();
        // (The users these tests make have short passwords.)
        c.security.password_minimum_length = 0;
        tune(c);
    });
    Server { base: served.api(), registry: served.registry, dir, agent: http::agent() }
}

pub fn serve() -> Server {
    serve_with(|_| {})
}

/// A server whose users sign in.
pub fn serve_secured() -> Server {
    serve_with(|c| c.security.mode = saltydb_server::config::SecurityMode::Basic)
}

pub fn database(dir: &Path, name: &str) -> DatabaseConfig {
    let mut c = DatabaseConfig::in_dir(name, dir.join(name));
    c.storage.sync_mode = saltydb_core::config::SyncMode::Never;
    // (The users these tests make have short passwords.)
    c.security.password_minimum_length = 0;
    c
}

pub fn serve_config(dir: tempfile::TempDir, config: &Config) -> Server {
    let served = saltydb_server::testkit::serve(config);
    Server { base: served.api(), registry: served.registry, dir, agent: http::agent() }
}

pub fn basic(user: &str, password: &str) -> String {
    use base64::Engine;
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}")))
}

impl Server {
    pub fn send_text(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> Answer {
        let url = if path.starts_with("http") { path.to_string() } else { format!("{}/{path}", self.base) };
        let mut all = Vec::with_capacity(headers.len() + 1);
        if body.is_some() && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
            all.push(("Content-Type", "application/json"));
        }
        all.extend_from_slice(headers);
        let r = match http::request(&self.agent, method, &url, &all, body.map(str::as_bytes)) {
            Ok(r) => r,
            Err(e) => panic!("{e}"),
        };
        let headers =
            r.headers_names().iter().map(|n| (n.clone(), r.header(n).unwrap_or_default().to_string())).collect();
        let status = r.code();
        let text = r.into_string().unwrap_or_default();
        Answer { status, body: serde_json::from_str(&text).unwrap_or(Value::Null), text, headers }
    }

    pub fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &Value) -> Answer {
        let text = (!body.is_null()).then(|| body.to_string());
        self.send_text(method, path, headers, text.as_deref())
    }

    pub fn get(&self, path: &str) -> Answer {
        self.send("GET", path, &[], &Value::Null)
    }

    pub fn post(&self, path: &str, body: Value) -> Answer {
        self.send("POST", path, &[], &body)
    }

    pub fn patch(&self, path: &str, body: Value) -> Answer {
        self.send("PATCH", path, &[], &body)
    }

    pub fn delete(&self, path: &str) -> Answer {
        self.send("DELETE", path, &[], &Value::Null)
    }

    /// A request as a user (or the administrator), signed in with it.
    pub fn by(&self, who: &str, method: &str, path: &str, body: Value) -> Answer {
        let auth = basic(who, if who == "Admin" { ADMIN_PASSWORD } else { "pw" });
        self.send(method, path, &[("Authorization", &auth)], &body)
    }

    #[track_caller]
    pub fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let a = self.send(method, path, &[], &body);
        assert!(a.status < 300, "{method} {path}: {} {}", a.status, a.text);
        a.body
    }
}

/// A hierarchy of `a`, `s:S` (text), `T:C` (total) and edges `T>a*weight`.
pub fn hierarchy(name: &str, elements: &str, edges: &str) -> Value {
    let els: Vec<Value> = elements
        .split_whitespace()
        .map(|e| match e.split_once(':') {
            Some((n, "S")) => json!({ "Name": n, "Type": "String" }),
            Some((n, _)) => json!({ "Name": n, "Type": "Consolidated" }),
            None => json!({ "Name": e, "Type": "Numeric" }),
        })
        .collect();
    let edges: Vec<Value> = edges
        .split_whitespace()
        .map(|e| {
            let (p, rest) = e.split_once('>').unwrap();
            let (c, w) = rest.split_once('*').unwrap_or((rest, "1"));
            json!({ "ParentName": p, "ComponentName": c, "Weight": w.parse::<f64>().unwrap() })
        })
        .collect();
    json!({ "Name": name, "Elements": els, "Edges": edges })
}

pub fn dimension(name: &str, elements: &str, edges: &str) -> Value {
    json!({ "Name": name, "Hierarchies": [hierarchy(name, elements, edges)] })
}

pub fn cube(name: &str, dims: &[&str]) -> Value {
    let binds: Vec<String> = dims.iter().map(|d| format!("Dimensions('{d}')")).collect();
    json!({ "Name": name, "Dimensions@odata.bind": binds })
}

/// One cell of cube C (dimensions A and M) and its value.
pub fn update(a: &str, m: &str, v: impl Into<Value>) -> Value {
    json!({ "Cells": [{ "Tuple": [a, m] }], "Value": v.into() })
}

/// Cube C of A (Tot{a, b, c*-1}) and M (v, w, s text), made by whoever the
/// headers say.
#[track_caller]
pub fn small_by(s: &Server, headers: &[(&str, &str)]) {
    for (path, body) in [
        ("Dimensions", dimension("A", "Tot:C a b c", "Tot>a Tot>b Tot>c*-1")),
        ("Dimensions", dimension("M", "v w s:S", "")),
        ("Cubes", cube("C", &["A", "M"])),
    ] {
        let r = s.send("POST", path, headers, &body);
        assert_eq!(r.status, 201, "{}", r.text);
    }
}

pub fn small(s: &Server) {
    small_by(s, &[]);
}

#[track_caller]
pub fn put(s: &Server, a: &str, m: &str, v: impl Into<Value>) {
    let r = s.post(concat!("Cubes('C')/", schema_alias!(), ".Update"), update(a, m, v));
    assert_eq!(r.status, 204, "{}", r.text);
}

/// The values of a query.
#[track_caller]
pub fn values_at(s: &Server, root: &str, headers: &[(&str, &str)], q: &str) -> Vec<Value> {
    let r = s.send(
        "POST",
        &format!("{root}ExecuteMDX?$expand=Cells($select=Ordinal,Value)"),
        headers,
        &json!({ "MDX": q }),
    );
    assert_eq!(r.status, 201, "{}", r.text);
    r.body["Cells"].as_array().unwrap().iter().map(|c| c["Value"].clone()).collect()
}

#[track_caller]
pub fn values(s: &Server, q: &str) -> Vec<Value> {
    values_at(s, "", &[], q)
}

/// The value of one cell of cube C.
#[track_caller]
pub fn cell(s: &Server, a: &str, m: &str) -> Value {
    values(s, &format!("SELECT {{[A].[A].[{a}]}} ON 0 FROM [C] WHERE ([M].[M].[{m}])")).remove(0)
}

/// The names in a collection.
pub fn names(v: &Value) -> Vec<String> {
    v["value"]
        .as_array()
        .map(|a| a.iter().map(|x| x["Name"].as_str().unwrap_or("").to_string()).collect())
        .unwrap_or_default()
}

/// Adds a user of groups with the password `pw` (as the administrator).
#[track_caller]
pub fn add_user(s: &Server, name: &str, groups: &[&str]) {
    let binds: Vec<String> = groups.iter().map(|g| format!("Groups('{g}')")).collect();
    let r = s.by("Admin", "POST", "Users", json!({ "Name": name, "Password": "pw", "Groups@odata.bind": binds }));
    assert_eq!(r.status, 201, "{}", r.text);
}

#[track_caller]
pub fn admin(s: &Server, method: &str, path: &str, body: Value) -> Answer {
    let r = s.by("Admin", method, path, body);
    assert!(r.status < 300, "{method} {path}: {} {}", r.status, r.text);
    r
}

/// The small cube, groups G1 and G2, users u1 (G1) and u2 (G2).
pub fn guarded() -> Server {
    let s = serve_secured();
    let auth = basic("Admin", ADMIN_PASSWORD);
    small_by(&s, &[("Authorization", &auth)]);
    for g in ["G1", "G2"] {
        admin(&s, "POST", "Groups", json!({ "Name": g }));
    }
    add_user(&s, "u1", &["G1"]);
    add_user(&s, "u2", &["G2"]);
    s
}

/// Gives a right in a security cube of two dimensions (as the administrator).
#[track_caller]
pub fn right(s: &Server, cube: &str, object: &str, group: &str, level: &str) {
    admin(
        s,
        "POST",
        &format!("Cubes('{cube}')/{SCHEMA_ALIAS}.Update"),
        json!({ "Cells": [{ "Tuple": [object, group] }], "Value": level }),
    );
}
