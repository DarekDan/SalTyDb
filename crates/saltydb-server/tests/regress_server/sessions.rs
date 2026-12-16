//! Sessions and signing in: cookies, sign-outs, limits of what a request
//! may carry, passwords, impersonation, application tokens.

use saltydb_server::schema_alias;

use saltydb_server::compat::SCHEMA_ALIAS;

use crate::*;

fn cookie(a: &Answer) -> String {
    a.header("Set-Cookie").expect("a session").split(';').next().unwrap().to_string()
}

/// A request without credentials is refused with a challenge and no data.
#[test]
fn no_credentials_are_challenged() {
    let s = guarded();
    for path in ["Cubes", "Dimensions('A')", "Cubes('C')", "Users", "$metadata"] {
        let a = s.get(path);
        assert_eq!(a.status, 401, "{path}");
        assert!(a.header("WWW-Authenticate").is_some(), "{path}");
        assert!(!a.text.contains("Tot"), "{path}");
    }
}

/// Credentials that are no credentials are refused, never an error of the
/// server.
#[test]
fn malformed_credentials_are_refused() {
    let s = guarded();
    for h in ["Basic", "Basic ", "Basic !!!", "Basic YWRtaW4=", "Bearer", "Bearer abc", "Digest x", "basic"] {
        let a = s.send("GET", "Cubes", &[("Authorization", h)], &Value::Null);
        assert_eq!(a.status, 401, "{h:?}");
    }
}

/// A password with a colon, letters beyond ASCII and spaces.
#[test]
fn passwords_hold_any_sign() {
    let s = guarded();
    for (i, pw) in ["a:b:c", "čtyři slova", " lead", "\"quoted\""].iter().enumerate() {
        let name = format!("p{i}");
        admin(&s, "POST", "Users", json!({ "Name": name, "Password": pw }));
        let a = s.send("GET", "ActiveUser?$select=Name", &[("Authorization", &basic(&name, pw))], &Value::Null);
        assert_eq!((a.status, &a.body["Name"]), (200, &json!(name)), "{pw}");
        let a = s.send("GET", "ActiveUser", &[("Authorization", &basic(&name, &format!("{pw}x")))], &Value::Null);
        assert_eq!(a.status, 401);
    }
}

/// A user signs in under their name whatever its case, and is the user of
/// the name as it was made.
#[test]
fn names_are_signed_in_whatever_their_case() {
    let s = guarded();
    let a = s.send("GET", "ActiveUser?$select=Name", &[("Authorization", &basic("U1", "pw"))], &Value::Null);
    assert_eq!((a.status, &a.body["Name"]), (200, &json!("u1")));
}

/// A cookie that was changed by one character is no session.
#[test]
fn a_changed_cookie_is_refused() {
    let s = guarded();
    let c = cookie(&s.by("u1", "GET", "ActiveUser", Value::Null));
    for at in [c.len() - 2, c.len() / 2, c.len() / 3] {
        let mut b: Vec<char> = c.chars().collect();
        b[at] = if b[at] == 'A' { 'B' } else { 'A' };
        let changed: String = b.into_iter().collect();
        assert_eq!(s.send("GET", "ActiveUser", &[("Cookie", &changed)], &Value::Null).status, 401, "{at}");
    }
}

/// One user's sessions are listed to them alone, all of them to the
/// administrator.
#[test]
fn sessions_are_listed_to_their_users() {
    let s = guarded();
    s.by("u1", "GET", "ActiveUser", Value::Null);
    s.by("u2", "GET", "ActiveUser", Value::Null);
    let users = |who: &str| -> std::collections::BTreeSet<String> {
        let a = s.by(who, "GET", "Sessions?$expand=User($select=Name)", Value::Null);
        a.body["value"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["User"]["Name"].as_str().unwrap_or("").to_string())
            .collect()
    };
    assert_eq!(users("u1"), ["u1".to_string()].into());
    let all = users("Admin");
    assert!(all.contains("u1") && all.contains("u2") && all.contains("Admin"), "{all:?}");
}

/// Another user's session cannot be closed by an ordinary user.
#[test]
fn a_session_is_closed_by_its_user_or_an_administrator() {
    let s = guarded();
    let c = cookie(&s.by("u1", "GET", "ActiveUser", Value::Null));
    let id = s.send("GET", "ActiveSession", &[("Cookie", &c)], &Value::Null).body["ID"].clone();
    let path = format!(
        "Sessions({})/{SCHEMA_ALIAS}.Close",
        id.as_i64().map_or(id.as_str().unwrap_or("0").to_string(), |n| n.to_string())
    );
    assert!(s.by("u2", "POST", &path, json!({})).status >= 400);
    assert_eq!(s.send("GET", "ActiveUser", &[("Cookie", &c)], &Value::Null).status, 200);
    assert!(s.by("Admin", "POST", &path, json!({})).status < 300);
    assert_eq!(s.send("GET", "ActiveUser", &[("Cookie", &c)], &Value::Null).status, 401);
}

/// A password never shows, in no form, to anyone.
#[test]
fn passwords_never_show() {
    let s = guarded();
    for (who, path) in
        [("Admin", "Users"), ("Admin", "Users('u1')"), ("u1", "ActiveUser"), ("Admin", "Users?$select=Name,Password")]
    {
        let a = s.by(who, "GET", path, Value::Null);
        assert_eq!(a.status, 200);
        assert!(!a.text.contains("argon2") && !a.text.contains("\"pw\""), "{path}: {}", a.text);
    }
}

/// A session subset is gone with its session.
#[test]
fn a_session_subset_goes_with_its_session() {
    let s = guarded();
    let c = cookie(&s.by("Admin", "GET", "ActiveUser", Value::Null));
    let h = "Dimensions('A')/Hierarchies('A')";
    let with = |m: &str, p: &str, b: Value| s.send(m, p, &[("Cookie", &c)], &b);
    let made = with(
        "POST",
        &format!("{h}/{SCHEMA_ALIAS}.CreateSessionSubset"),
        json!({ "Subset": { "Name": "Tmp", "Expression": "{[A].[A].[b]}" } }),
    );
    assert_eq!(made.status, 201, "{}", made.text);
    assert_eq!(
        with("GET", &format!("{h}/SessionSubsets('Tmp')/Elements?$select=Name"), Value::Null).body["value"][0]["Name"],
        "b"
    );
    assert_eq!(s.by("Admin", "GET", &format!("{h}/SessionSubsets('Tmp')"), Value::Null).status, 404);
    s.send("POST", concat!("ActiveSession/", schema_alias!(), ".Close"), &[("Cookie", &c)], &json!({}));
    let m = admin(&s, "GET", &format!("{h}/Subsets?$select=Name"), Value::Null);
    assert!(names(&m.body).is_empty());
}

/// A change of a user's password ends their other sessions (security L5):
/// the one that changed it goes on, and so does no session of another user.
#[test]
fn a_new_password_ends_the_other_sessions() {
    let s = guarded();
    let with = |c: &str, method: &str, path: &str, body: Value| s.send(method, path, &[("Cookie", c)], &body);
    let (first, second) =
        (cookie(&s.by("u1", "GET", "ActiveUser", Value::Null)), cookie(&s.by("u1", "GET", "ActiveUser", Value::Null)));
    let other = cookie(&s.by("u2", "GET", "ActiveUser", Value::Null));
    for c in [&first, &second, &other] {
        assert_eq!(with(c, "GET", "ActiveUser", Value::Null).status, 200);
    }
    let a = with(&first, "PATCH", "Users('u1')", json!({ "Password": "pw2" }));
    assert!(a.status < 300, "{} {}", a.status, a.text);
    assert_eq!(with(&first, "GET", "ActiveUser", Value::Null).status, 200, "the session that changed it");
    assert_eq!(with(&second, "GET", "ActiveUser", Value::Null).status, 401, "another session of the user");
    assert_eq!(with(&other, "GET", "ActiveUser", Value::Null).status, 200, "another user's");
    // Changed by the administrator: every session of the user ends.
    admin(&s, "PATCH", "Users('u2')", json!({ "Password": "pw3" }));
    assert_eq!(with(&other, "GET", "ActiveUser", Value::Null).status, 401);
    // A change of something else ends nothing.
    admin(&s, "PATCH", "Users('u1')", json!({ "FriendlyName": "One" }));
    assert_eq!(with(&first, "GET", "ActiveUser", Value::Null).status, 200);
}
