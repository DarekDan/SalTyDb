//! Requests as such: limits, kinds of content, headers, batches, requests
//! answered later, compression, conflicts, odd addresses.

use saltydb_server::schema_alias;

use saltydb_server::compat::SCHEMA_ALIAS;

use crate::*;
use std::time::{Duration, Instant};

fn finished(s: &Server, location: &str) -> Answer {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let a = s.send("GET", location, &[("Accept", "application/json")], &Value::Null);
        if a.status != 202 {
            return a;
        }
        assert!(Instant::now() < deadline, "the request never finished");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Bodies that are no JSON, or not the JSON asked for, are 400 and change
/// nothing.
#[test]
fn bodies_that_are_not_json() {
    let s = serve();
    small(&s);
    for body in
        ["", "{", "[", "null", "5", "\"x\"", "{\"Name\":}", "{\"Name\":\"X\",}", "\u{0}", "{\"Name\":\"X\"}}", "<xml/>"]
    {
        let a = s.send_text("POST", "Dimensions", &[], Some(body));
        assert_eq!(a.status, 400, "{body:?}: {}", a.text);
    }
    assert_eq!(s.get("Dimensions/$count?$filter=not startswith(Name,'}')").text, "2");
}

/// A body nested a thousand deep is refused, not followed.
#[test]
fn a_body_nested_too_deep() {
    let s = serve();
    let deep = format!("{}1{}", "[".repeat(5000), "]".repeat(5000));
    let a = s.send_text("POST", "Dimensions", &[], Some(&format!("{{\"Name\":{deep}}}")));
    assert_eq!(a.status, 400);
    assert_eq!(s.get("Dimensions/$count").status, 200);
}

/// A body past the server's limit is refused without being read whole.
#[test]
fn a_body_past_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config { databases: vec![database(dir.path(), "db")], ..Config::default() };
    config.server.max_request_bytes = 2000;
    let s = serve_config(dir, &config);
    let name = "x".repeat(5000);
    let a = s.post("Dimensions", json!({ "Name": name }));
    assert!(a.status == 413 || a.status == 400, "{}", a.status);
    assert_eq!(s.post("Dimensions", dimension("Short", "a", "")).status, 201);
}

/// A batch past its limit of requests is refused as a whole.
#[test]
fn a_batch_past_its_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config { databases: vec![database(dir.path(), "db")], ..Config::default() };
    config.server.max_batch_requests = 3;
    let s = serve_config(dir, &config);
    let of = |n: usize| {
        let r: Vec<Value> = (0..n).map(|i| json!({ "id": i.to_string(), "method": "POST", "url": "Dimensions", "headers": { "Content-Type": "application/json" }, "body": { "Name": format!("D{i}") } })).collect();
        s.post("$batch", json!({ "requests": r }))
    };
    assert_eq!(of(4).status, 400);
    assert_eq!(s.get("Dimensions/$count?$filter=startswith(Name,'D')").text, "0");
    let a = of(3);
    assert_eq!(a.status, 200);
    assert_eq!(s.get("Dimensions/$count?$filter=startswith(Name,'D')").text, "3");
}

/// A dependent request runs after what it names, uses its location, and is
/// not run when that failed.
#[test]
fn dependent_requests_of_a_batch() {
    let s = serve();
    small(&s);
    let json_header = json!({ "Content-Type": "application/json" });
    let a = s.post("$batch", json!({ "requests": [
        { "id": "d", "method": "POST", "url": "Dimensions", "headers": json_header, "body": dimension("New", "x", "") },
        { "id": "e", "method": "POST", "url": "$d/Hierarchies('New')/Elements", "dependsOn": ["d"], "headers": json_header, "body": { "Name": "y" } },
        { "id": "bad", "method": "DELETE", "url": "Dimensions('Nope')" },
        { "id": "not", "method": "POST", "url": "Dimensions", "dependsOn": ["bad"], "headers": json_header, "body": { "Name": "Never" } } ] }));
    let st: Vec<i64> = a.body["responses"].as_array().unwrap().iter().map(|r| r["status"].as_i64().unwrap()).collect();
    assert_eq!(st, [201, 201, 404, 424], "{}", a.text);
    assert_eq!(names(&s.get("Dimensions('New')/Hierarchies('New')/Elements?$select=Name").body), ["x", "y"]);
    assert_eq!(s.get("Dimensions('Never')").status, 404);
}

/// An atomic group of cell writes: one that is refused undoes the others.
#[test]
fn an_atomic_group_of_cell_writes() {
    let s = serve();
    small(&s);
    let w = |id: &str, a: &str, v: i32| json!({ "id": id, "atomicityGroup": "g", "method": "POST", "url": concat!("Cubes('C')/", schema_alias!(), ".Update"), "headers": { "Content-Type": "application/json" }, "body": update(a, "v", v) });
    let a = s.post("$batch", json!({ "requests": [w("1", "a", 1), w("2", "Tot", 2), w("3", "b", 3)] }));
    let st: Vec<i64> = a.body["responses"].as_array().unwrap().iter().map(|r| r["status"].as_i64().unwrap()).collect();
    assert_eq!(st, [424, 400, 424], "{}", a.text);
    assert_eq!((cell(&s, "a", "v"), cell(&s, "b", "v")), (Value::Null, Value::Null));
    let a = s.post("$batch", json!({ "requests": [w("1", "a", 1), w("3", "b", 3)] }));
    assert_eq!(a.status, 200);
    assert_eq!(cell(&s, "Tot", "v"), 4);
}

/// A write answered later is done once however often its result is read.
#[test]
fn a_write_answered_later_is_done_once() {
    let s = serve();
    small(&s);
    let a = s.send(
        "POST",
        concat!("Cubes('C')/", schema_alias!(), ".Update"),
        &[("Prefer", "respond-async")],
        &update("a", "v", 5),
    );
    assert_eq!(a.status, 202);
    assert_eq!(a.header("Preference-Applied"), Some("respond-async"));
    let location = a.header("Location").unwrap().to_string();
    let location = location.trim_start_matches("../").to_string();
    for _ in 0..3 {
        assert!(finished(&s, &location).status < 300);
    }
    assert_eq!(cell(&s, "a", "v"), 5);
}

/// More requests answered later than the server keeps: the ones too many
/// are refused.
#[test]
fn requests_answered_later_have_a_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config { databases: vec![database(dir.path(), "db")], ..Config::default() };
    config.server.max_async_jobs = 2;
    let s = serve_config(dir, &config);
    let later = || s.send("GET", "Dimensions", &[("Prefer", "respond-async")], &Value::Null);
    let first = later();
    assert_eq!(first.status, 202);
    let location = first.header("Location").unwrap().to_string();
    finished(&s, &location);
    assert_eq!(later().status, 202);
    let third = later();
    assert_eq!(third.status, 503);
}

/// There is room again when a result is let go (the limit is of requests
/// "pending or retained").
#[test]
fn a_result_let_go_makes_room() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config { databases: vec![database(dir.path(), "db")], ..Config::default() };
    config.server.max_async_jobs = 1;
    let s = serve_config(dir, &config);
    let later = || s.send("GET", "Dimensions", &[("Prefer", "respond-async")], &Value::Null);
    let first = later();
    let location = first.header("Location").unwrap().to_string();
    finished(&s, &location);
    assert_eq!(s.delete(&location).status, 204);
    assert_eq!(later().status, 202);
}

/// A client that takes no compressed answer gets none; one that takes
/// several gets one of them, and the same content.
#[test]
fn compression_is_as_the_client_takes_it() {
    let s = serve();
    let names: String = (0..400).map(|i| format!("element{i} ")).collect();
    s.ok("POST", "Dimensions", dimension("Big", &names, ""));
    let path = "Dimensions('Big')/Hierarchies('Big')/Elements?$select=Name";
    let plain = s.send("GET", path, &[("Accept-Encoding", "identity")], &Value::Null);
    assert_eq!(plain.header("Content-Encoding"), None);
    let gz = s.send("GET", path, &[("Accept-Encoding", "gzip")], &Value::Null);
    assert_eq!(gz.body, plain.body);
    let none = s.send("GET", path, &[("Accept-Encoding", "gzip;q=0, identity")], &Value::Null);
    assert_eq!(none.header("Content-Encoding"), None);
    assert_eq!(none.body, plain.body);
}

/// The headers every answer carries.
#[test]
fn every_answer_carries_the_protocol_version() {
    let s = serve();
    small(&s);
    for (path, status) in [
        ("Dimensions", 200),
        ("Dimensions('A')", 200),
        ("Dimensions('No')", 404),
        ("Nonsense", 404),
        ("$metadata", 200),
    ] {
        let a = s.get(path);
        assert_eq!(a.status, status, "{path}");
        assert_eq!(a.header("OData-Version"), Some("4.0"), "{path}");
    }
}

/// An error is JSON with a code and a message, whatever the request.
#[test]
fn errors_have_a_code_and_a_message() {
    let s = serve();
    small(&s);
    for (m, p, b) in [
        ("GET", "Dimensions('No')", Value::Null),
        ("POST", "Dimensions", json!({})),
        ("POST", "ExecuteMDX", json!({ "MDX": "nonsense" })),
        ("GET", "Dimensions?$filter=(", Value::Null),
        ("DELETE", "Cubes('No')", Value::Null),
        ("POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), update("a", "nope", 1)),
        ("PATCH", "Cubes('No')", json!({ "Rules": null })),
    ] {
        let a = s.send(m, p, &[], &b);
        assert!(a.status >= 400, "{m} {p}");
        assert!(
            !a.code().is_empty() && a.body["error"]["message"].as_str().is_some_and(|t| !t.is_empty()),
            "{m} {p}: {}",
            a.text
        );
    }
}

/// Odd addresses are answered with an error, never with the server's end.
#[test]
fn odd_addresses_are_answered() {
    let s = serve();
    small(&s);
    for p in [
        "Dimensions('",
        "Dimensions('A'",
        "Dimensions(A)",
        "Dimensions('A')('B')",
        "Dimensions()",
        "Dimensions('%')",
        "Dimensions('%ZZ')",
        "Dimensions('A')/Hierarchies('A')/Elements('%00')",
        "Dimensions?$top=99999999999999999999",
        "Dimensions?$skip=-99999999999999999999",
        "Dimensions?$expand=(((((",
        "Dimensions?$select=,,,",
        "Dimensions?$orderby=,",
        "Dimensions?$filter=Name eq ''''''",
        "Cellsets('x')/Cells(99999999999999999999)",
        concat!("Cubes('C')/", schema_alias!(), "."),
        "Cubes('C')/..",
        "Dimensions('A')/Hierarchies('A')/Edges(ParentName=)",
        "Dimensions('A')/Hierarchies('A')/Levels(-1)",
        "_async('')",
        "$batch",
        "Threads('x')",
        "Sessions(x)",
        "Sessions(99999999999999999999)",
    ] {
        let p = p.replace(' ', "%20");
        let a = s.get(&p);
        assert!((200..600).contains(&a.status), "{p}");
        assert_ne!(a.status, 500, "{p}: {}", a.text);
    }
    assert_eq!(s.get("Dimensions('A')?$select=Name").status, 200);
}

/// The same change sent by eight clients at once is done by one of them;
/// the others are told that it is there.
#[test]
fn one_of_many_creates_an_object() {
    let s = serve();
    let statuses: Vec<u16> = std::thread::scope(|t| {
        let all: Vec<_> = (0..8)
            .map(|_| {
                t.spawn(|| {
                    http::post(&format!("{}/Dimensions", s.base))
                        .header("Content-Type", "application/json")
                        .send(&dimension("One", "x", "").to_string())
                        .map_or_else(|e| if let ureq::Error::StatusCode(c) = e { c } else { 0 }, |r| r.code())
                })
            })
            .collect();
        all.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert_eq!(statuses.iter().filter(|s| **s == 201).count(), 1, "{statuses:?}");
    assert_eq!(statuses.iter().filter(|s| **s == 400).count(), 7, "{statuses:?}");
}

/// Writes from many clients to different cells all land: 8 x 10 cells of 1.
#[test]
fn writes_from_many_clients_all_land() {
    let s = serve();
    let names: String = (0..80).map(|i| format!("e{i} ")).collect();
    let edges: String = (0..80).map(|i| format!("T>e{i} ")).collect();
    s.ok("POST", "Dimensions", dimension("A", &format!("T:C {names}"), &edges));
    s.ok("POST", "Dimensions", dimension("M", "v", ""));
    s.ok("POST", "Cubes", cube("C", &["A", "M"]));
    std::thread::scope(|t| {
        for c in 0..8 {
            let s = &s;
            t.spawn(move || {
                let agent = http::agent();
                for i in 0..10 {
                    let body = update(&format!("e{}", c * 10 + i), "v", 1).to_string();
                    agent
                        .post(&format!("{}/Cubes('C')/{SCHEMA_ALIAS}.Update", s.base))
                        .header("Content-Type", "application/json")
                        .send(&body)
                        .unwrap();
                }
            });
        }
    });
    assert_eq!(cell(&s, "T", "v"), 80);
}

/// A cellset that was let go for a newer one is not found; the newer is.
#[test]
fn the_oldest_cellset_makes_room() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config { databases: vec![database(dir.path(), "db")], ..Config::default() };
    config.server.max_cellsets = 2;
    let s = serve_config(dir, &config);
    small(&s);
    let ids: Vec<String> = (0..3)
        .map(|_| {
            s.ok("POST", "ExecuteMDX", json!({ "MDX": "SELECT {[A].[A].[a]} ON 0 FROM [C]" }))["ID"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let status = |i: usize| s.get(&format!("Cellsets('{}')?$select=ID", ids[i])).status;
    assert_eq!((status(0), status(1), status(2)), (404, 200, 200));
}

/// `If-Match` with another tag than the object's: nothing is changed.
#[test]
fn a_change_with_an_old_tag_is_refused() {
    let s = serve();
    small(&s);
    let a = s.send("PATCH", "Cubes('C')", &[("If-Match", "W/\"0\"")], &json!({ "Rules": "['v'] = N: 1;" }));
    assert_eq!(a.status, 412);
    assert_eq!(cell(&s, "a", "v"), Value::Null);
}

/// `odata.metadata=none` in Accept takes the tags off a collection, as it
/// does off one entity.
#[test]
fn no_metadata_on_a_collection_by_accept() {
    let s = serve();
    small(&s);
    let a =
        s.send("GET", "Dimensions?$select=Name", &[("Accept", "application/json;odata.metadata=none")], &Value::Null);
    assert!(!a.text.contains("etag"), "{}", a.text);
}

/// The batch's answers are in the order of its requests though its reads
/// run beside each other.
#[test]
fn a_batch_of_many_reads_keeps_their_order() {
    let s = serve();
    let names: String = (0..50).map(|i| format!("e{i} ")).collect();
    s.ok("POST", "Dimensions", dimension("D", &names, ""));
    let reqs: Vec<Value> = (0..50).map(|i| json!({ "id": format!("r{i}"), "method": "GET", "url": format!("Dimensions('D')/Hierarchies('D')/Elements('e{i}')?$select=Name") })).collect();
    for prefer in ["saltydb.batch=parallel", "saltydb.batch=serial"] {
        let a = s.send("POST", "$batch", &[("Prefer", prefer)], &json!({ "requests": reqs }));
        for (i, r) in a.body["responses"].as_array().unwrap().iter().enumerate() {
            assert_eq!((&r["id"], &r["body"]["Name"]), (&json!(format!("r{i}")), &json!(format!("e{i}"))));
        }
    }
}

/// A request from a page of another site is refused before it is done, one
/// from an allowed origin is done.
#[test]
fn allowed_origins_may_change_things() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config { databases: vec![database(dir.path(), "db")], ..Config::default() };
    config.server.allowed_origins = vec!["https://plans.example".into()];
    let s = serve_config(dir, &config);
    let from = |o: &str, n: &str| s.send("POST", "Dimensions", &[("Origin", o)], &dimension(n, "x", "")).status;
    assert!(from("https://other.example", "D1") >= 400);
    assert_eq!(from("https://plans.example", "D2"), 201);
    assert_eq!(s.get("Dimensions('D1')").status, 404);
}

/// The tag an object has is taken, by itself or among others; one it does
/// not have, what has none, and what is no tag are not. Each answer is the
/// reference server's.
#[test]
fn changes_by_tag() {
    let s = serve();
    small(&s);
    let body = json!({ "Rules": "['v'] = N: 1;" });
    let patch = |name: &str, value: &str| s.send("PATCH", "Cubes('C')", &[(name, value)], &body).status;
    let tag = || s.get("Cubes('C')").header("ETag").unwrap().to_string();
    let old = tag();
    assert_eq!(patch("If-Match", &old.replace("W/", "")), 412);
    assert_eq!(patch("If-Match", "junk"), 400);
    assert_eq!(patch("If-None-Match", "*"), 400);
    assert_eq!(patch("If-None-Match", &old), 412);
    assert_eq!(patch("If-Match", &format!("W/\"0\", {old}")), 200);
    assert_ne!(tag(), old);
    assert_eq!(patch("If-Match", &old), 412);
    assert_eq!(patch("If-Match", &tag()), 200);
    assert_eq!(patch("If-Match", "*"), 200);
    let send = |method: &str, path: &str, value: &str| {
        s.send(method, path, &[("If-Match", value)], &json!({ "Name": "x" })).status
    };
    assert_eq!(send("DELETE", "Cubes('C')", "W/\"0\""), 412);
    assert_eq!(send("POST", "Dimensions", "W/\"0\""), 412);
    assert_eq!(send("GET", "Cubes('C')", "W/\"0\""), 412);
    assert_eq!(send("PATCH", "Cubes('Nothing')", "*"), 404);
    assert_eq!(send("DELETE", "Cubes('Nothing')", "W/\"0\""), 412);
    assert_eq!(send("DELETE", "Cubes('C')", &tag()), 204);
}

/// A read of what has not changed since is not answered again.
#[test]
fn reads_of_what_is_known() {
    let s = serve();
    small(&s);
    let path = "Dimensions('A')/Hierarchies('A')";
    let get = |tag: &str| s.send("GET", path, &[("If-None-Match", tag)], &Value::Null);
    let tag = s.get(path).header("ETag").unwrap().to_string();
    let same = get(&tag);
    assert_eq!((same.status, same.text.as_str()), (304, ""));
    assert_eq!(get("W/\"0\"").status, 200);
    assert_eq!(get(&format!("W/\"0\",{tag}")).status, 304);
    assert_eq!(get("*").status, 400);
    // A weight is part of a hierarchy's tag though no property shows it.
    let edges = s.ok("GET", &format!("{path}/Edges"), Value::Null);
    let first = &edges["value"][0];
    let (p, c) = (first["ParentName"].as_str().unwrap(), first["ComponentName"].as_str().unwrap());
    s.ok("PATCH", &format!("{path}/Edges(ParentName='{p}',ComponentName='{c}')"), json!({ "Weight": 7 }));
    assert_eq!(get(&tag).status, 200);
}

/// Two changes of one tag at once: one of them is made.
#[test]
fn of_two_changes_by_one_tag_one_is_made() {
    let s = serve();
    small(&s);
    for round in 0..10 {
        let tag = s.get("Cubes('C')").header("ETag").unwrap().to_string();
        let made: Vec<u16> = std::thread::scope(|t| {
            let runs: Vec<_> = (0..4)
                .map(|i| {
                    let (s, tag) = (&s, &tag);
                    t.spawn(move || {
                        let body = json!({ "Rules": format!("['v'] = N: {};", round * 10 + i) });
                        s.send("PATCH", "Cubes('C')", &[("If-Match", tag)], &body).status
                    })
                })
                .collect();
            runs.into_iter().map(|r| r.join().unwrap()).collect()
        });
        assert_eq!(made.iter().filter(|s| **s == 200).count(), 1, "{made:?}");
        assert_eq!(made.iter().filter(|s| **s == 412).count(), 3, "{made:?}");
    }
}

/// A part of a batch is made on its own conditions.
#[test]
fn a_batch_part_by_tag() {
    let s = serve();
    small(&s);
    let part = |id: &str, tag: &str| {
        json!({ "id": id, "method": "PATCH", "url": "Cubes('C')", "headers": { "if-match": tag },
            "body": { "Rules": "['v'] = N: 1;" } })
    };
    let tag = s.get("Cubes('C')").header("ETag").unwrap().to_string();
    let out = s.ok("POST", "$batch", json!({ "requests": [part("1", "W/\"0\""), part("2", &tag)] }));
    let status: Vec<_> = out["responses"].as_array().unwrap().iter().map(|r| r["status"].clone()).collect();
    assert_eq!(status, [412, 200]);
}
