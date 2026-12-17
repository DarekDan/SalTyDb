//! REST features checked over HTTP against an in-process server.

use saltydb_core::name_prefix;
use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use saltydb_core::compat::NAME_PREFIX;
use saltydb_server::compat::SCHEMA_ALIAS;

use saltydb_server::testkit::http::{self, Answered};
use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_server::config::Config;
use saltydb_server::config::DatabaseConfig;
use saltydb_server::{router, Registry};
use serde_json::{json, Value};

fn start(dir: &std::path::Path) -> (String, Arc<Registry>) {
    start_with(dir, |_| {})
}

/// The configured administrator's password where a test turns security on
/// (an empty one makes no administrator).
const ADMIN_PASSWORD: &str = "admin-pw";

fn start_with(dir: &std::path::Path, tune: impl FnOnce(&mut DatabaseConfig)) -> (String, Arc<Registry>) {
    let served = saltydb_server::testkit::serve_database("db", dir, |c| {
        c.security.admin_password = ADMIN_PASSWORD.into();
        tune(c)
    });
    (served.api(), served.registry)
}

struct Answer {
    status: u16,
    content_type: String,
    location: Option<String>,
    etag: Option<String>,
    text: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }
}

fn send(base: &str, method: &str, path: &str, headers: &[(&str, &str)], body: Value) -> Answer {
    let mut all = vec![("Content-Type", "application/json")];
    all.extend_from_slice(headers);
    let text = (!body.is_null()).then(|| body.to_string());
    let url = format!("{base}/{path}");
    if http::encoded(&url).len() > http::LONGEST_URI {
        // (Past what the HTTP client sends: written to the socket.)
        let (status, text) = http::raw(method, &url, &all, text.as_deref().map(str::as_bytes)).unwrap();
        return Answer { status, content_type: String::new(), location: None, etag: None, text };
    }
    let r = http::send(method, &url, &all, text.as_deref().map(str::as_bytes));
    let r = match r {
        Ok(r) => r,
        Err(e) => panic!("{e}"),
    };
    Answer {
        status: r.code(),
        content_type: r.content_type().to_string(),
        location: r.header("Location").map(String::from),
        etag: r.header("ETag").map(String::from),
        text: r.into_string().unwrap_or_default(),
    }
}

fn call(base: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
    let a = send(base, method, path, &[], body);
    (a.status, a.json())
}

fn small_model(base: &str) {
    for (d, names) in [("Region", vec!["North", "South"]), ("Measure", vec!["Units", "Note"])] {
        let elements: Vec<Value> = names
            .iter()
            .map(|n| json!({ "Name": n, "Type": if *n == "Note" { "String" } else { "Numeric" } }))
            .collect();
        let (s, _) = call(
            base,
            "POST",
            "Dimensions",
            json!({ "Name": d, "Hierarchies": [{ "Name": d, "Elements": elements }] }),
        );
        assert_eq!(s, 201);
    }
    let (s, _) = call(
        base,
        "POST",
        "Cubes",
        json!({ "Name": "Sales", "Dimensions@odata.bind": ["Dimensions('Region')", "Dimensions('Measure')"] }),
    );
    assert_eq!(s, 201);
}

/// An `_async` result is the finished request's own response when the
/// client accepts JSON, and the embedded HTTP message otherwise.
#[test]
fn async_results_as_json() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let started = send(&base, "GET", "Dimensions('Region')", &[("Prefer", "respond-async")], Value::Null);
    assert_eq!(started.status, 202);
    let location = started.location.expect("location");
    let wait = |accept: Option<&str>| {
        let headers: Vec<(&str, &str)> = accept.iter().map(|a| ("Accept", *a)).collect();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let a = send(&base, "GET", &location, &headers, Value::Null);
            if a.status != 202 {
                return a;
            }
            assert!(std::time::Instant::now() < deadline, "the request never finished");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    // The default: the response as an HTTP message.
    let embedded = wait(None);
    assert_eq!(embedded.status, 200);
    assert_eq!(embedded.content_type, "application/http");
    assert!(embedded.text.starts_with("HTTP/1.1 200 OK\r\n"), "{}", embedded.text);
    // Accepting JSON: the response itself, with its entity tag.
    for accept in ["application/json", "application/json;charset=utf-8", "application/json; odata.metadata=minimal"] {
        let a = wait(Some(accept));
        assert_eq!(a.status, 200, "{accept}");
        assert_eq!(a.content_type, "application/json", "{accept}");
        assert_eq!(a.json()["Name"], "Region", "{accept}");
        assert!(a.json()["@odata.etag"].is_string(), "{accept}");
        assert!(a.etag.is_some(), "{accept}");
    }
    // `odata.metadata=none`: without the entity tags.
    for accept in [
        "application/json;charset=utf-8;odata.metadata=none",
        "application/json;odata.metadata=none",
        "text/plain, application/json; odata.metadata=none",
    ] {
        let a = wait(Some(accept));
        assert_eq!(a.status, 200, "{accept}");
        assert_eq!(a.json()["Name"], "Region", "{accept}");
        assert!(a.json().get("@odata.etag").is_none(), "{accept}");
        assert!(a.etag.is_none(), "{accept}");
    }
    // A failed request keeps its status.
    let failed = send(&base, "GET", "Dimensions('Nope')", &[("Prefer", "respond-async")], Value::Null);
    let location = failed.location.expect("location");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let a = loop {
        let a = send(
            &base,
            "GET",
            &location,
            &[("Accept", "application/json;charset=utf-8;odata.metadata=none")],
            Value::Null,
        );
        if a.status != 202 {
            break a;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(a.status, 404);
    assert!(a.json()["error"]["message"].is_string());
}

/// HTTPS: the server answers over TLS with the configured certificate, and
/// refuses a certificate and key that do not belong together.
#[test]
fn serves_over_tls() {
    let dir = tempfile::tempdir().unwrap();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let (cert_file, key_file) = (dir.path().join("server.crt"), dir.path().join("server.key"));
    std::fs::write(&cert_file, cert.cert.pem()).unwrap();
    std::fs::write(&key_file, cert.signing_key.serialize_pem()).unwrap();
    let tls = saltydb_server::config::TlsConfig {
        certificate_file: cert_file.to_string_lossy().into_owned(),
        key_file: key_file.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let acceptor = saltydb_server::tls::acceptor(&tls).unwrap();

    let mut config = Config::default();
    let mut db = DatabaseConfig::in_dir("db", dir.path().join("data"));
    db.storage.sync_mode = SyncMode::Never;
    config.databases = vec![db];
    // (As the configuration of a server that serves HTTPS has it.)
    config.server.tls = Some(saltydb_server::config::TlsConfig {
        certificate_file: tls.certificate_file.clone(),
        key_file: tls.key_file.clone(),
        ..Default::default()
    });
    let registry = Arc::new(Registry::open(&config).unwrap());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let app = router(registry.clone());
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async move {
            let listener =
                saltydb_server::tls::TlsListener::new(tokio::net::TcpListener::from_std(listener).unwrap(), acceptor)
                    .unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    // A client that trusts exactly this certificate.
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let agent = http::trusting(cert.cert.der());
    let base = format!("https://localhost:{port}/api/v1");
    let r = agent.post(&format!("{base}/Dimensions")).header("Content-Type", "application/json").send(
        &json!({ "Name": "Region", "Hierarchies": [{ "Name": "Region", "Elements": [{ "Name": "North" }] }] })
            .to_string(),
    );
    let r = r.unwrap();
    assert_eq!(r.status(), 201);
    // (Over HTTPS every answer says to come back over HTTPS only.)
    assert_eq!(r.header("Strict-Transport-Security"), Some("max-age=31536000"));
    let v: Value = serde_json::from_str(
        &agent
            .get(&format!("{base}/Dimensions('Region')/Hierarchies('Region')/Elements"))
            .call()
            .unwrap()
            .into_string()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v["value"][0]["Name"], "North");
    // Several requests on fresh connections.
    for _ in 0..5 {
        let fresh = http::trusting(cert.cert.der());
        assert_eq!(fresh.get(&format!("{base}/Dimensions('Region')")).call().unwrap().status(), 200);
    }
    // Plain HTTP on the TLS port gets no answer.
    assert!(http::get(&format!("http://localhost:{port}/api/v1/Dimensions"))
        .config()
        .timeout_global(Some(std::time::Duration::from_secs(3)))
        .build()
        .call()
        .is_err());
    // A client that does not trust the certificate refuses the connection
    // (one that trusts another certificate: the tests' client has no others).
    let stranger = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    assert!(http::trusting(stranger.cert.der()).get(&format!("{base}/Dimensions")).call().is_err());

    // A key that is not the certificate's.
    let other = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(&key_file, other.signing_key.serialize_pem()).unwrap();
    assert!(saltydb_server::tls::acceptor(&tls).is_err());
    let missing = saltydb_server::config::TlsConfig {
        certificate_file: "nowhere.crt".into(),
        key_file: "nowhere.key".into(),
        ..Default::default()
    };
    assert!(saltydb_server::tls::acceptor(&missing).is_err());
}

/// Region: Total{North, South (-1)} with attributes Colour (string), Size
/// (numeric) and Label (alias); Measure: v, s (string); cube Props.
fn property_model(base: &str) {
    let (s, _) = call(
        base,
        "POST",
        "Dimensions",
        json!({ "Name": "Area", "Hierarchies": [{ "Name": "Area",
            "Elements": [{ "Name": "Total", "Type": "Consolidated" }, { "Name": "North" }, { "Name": "South" }],
            "Edges": [{ "ParentName": "Total", "ComponentName": "North", "Weight": 1 }, { "ParentName": "Total", "ComponentName": "South", "Weight": -1 }] }] }),
    );
    assert_eq!(s, 201);
    let (s, _) = call(
        base,
        "POST",
        "Dimensions",
        json!({ "Name": "Figure", "Hierarchies": [{ "Name": "Figure", "Elements": [{ "Name": "v" }, { "Name": "s", "Type": "String" }] }] }),
    );
    assert_eq!(s, 201);
    let (s, _) = call(
        base,
        "POST",
        "Cubes",
        json!({ "Name": "Props", "Dimensions@odata.bind": ["Dimensions('Area')", "Dimensions('Figure')"] }),
    );
    assert_eq!(s, 201);
    for (name, kind) in [("Colour", "String"), ("Size", "Numeric"), ("Label", "Alias")] {
        let (s, _) = call(
            base,
            "POST",
            "Dimensions('Area')/Hierarchies('Area')/ElementAttributes",
            json!({ "Name": name, "Type": kind }),
        );
        assert_eq!(s, 201);
    }
    let put = |cube: &str, dims: [&str; 2], elements: [&str; 2], value: Value| {
        let tuple: Vec<String> = dims
            .iter()
            .zip(elements)
            .map(|(d, e)| format!("Dimensions('{d}')/Hierarchies('{d}')/Elements('{e}')"))
            .collect();
        let (s, v) = call(
            base,
            "POST",
            &format!("Cubes('{cube}')/{SCHEMA_ALIAS}.Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": tuple }], "Value": value }),
        );
        assert!(s < 300, "{s}: {v}");
    };
    let attrs = "}ElementAttributes_Area";
    put(attrs, ["Area", attrs], ["North", "Colour"], json!("red"));
    put(attrs, ["Area", attrs], ["South", "Colour"], json!("blue"));
    put(attrs, ["Area", attrs], ["North", "Size"], json!(3));
    put(attrs, ["Area", attrs], ["South", "Size"], json!(1234567.891));
    put(attrs, ["Area", attrs], ["Total", "Size"], json!(-0.5));
    put(attrs, ["Area", attrs], ["North", "Label"], json!("N-alias"));
    put("Props", ["Area", "Figure"], ["North", "v"], json!(5));
    put("Props", ["Area", "Figure"], ["South", "v"], json!(2));
    put("Props", ["Area", "Figure"], ["North", "s"], json!("txt"));
}

/// Member properties read with `.Properties(...)`: the intrinsic ones and
/// the attributes, as the reference server answers them (always text
/// without TYPED, numeric attributes with six decimals).
#[test]
fn member_properties() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    property_model(&base);
    let props = [
        ("MEMBER_NAME", ["Total", "North", "South"]),
        // (Unique names carry the path from the root, a documented difference.)
        ("MEMBER_UNIQUE_NAME", ["[Area].[Total]", "[Area].[North]", "[Area].[South]"]),
        ("MEMBER_CAPTION", ["Total", "North", "South"]),
        ("LEVEL_NUMBER", ["0", "1", "1"]),
        ("PARENT_UNIQUE_NAME", ["", "[Area].[Total]", "[Area].[Total]"]),
        ("CHILDREN_CARDINALITY", ["2", "0", "0"]),
        ("MEMBER_TYPE", ["1", "1", "1"]),
        ("MEMBER_ORDINAL", ["1", "2", "3"]),
        ("HIERARCHY_UNIQUE_NAME", ["[Area]", "[Area]", "[Area]"]),
        ("DIMENSION_UNIQUE_NAME", ["[Area]", "[Area]", "[Area]"]),
        ("LEVEL_UNIQUE_NAME", ["[Area].[level000]", "[Area].[level001]", "[Area].[level001]"]),
        ("PARENT_LEVEL", ["0", "0", "0"]),
        ("MEMBER_KEY", ["", "", ""]),
        ("PARENT_COUNT", ["1", "1", "1"]),
        ("ELEMENT_TYPE", ["3", "1", "1"]),
        ("ELEMENT_LEVEL", ["1", "0", "0"]),
        ("ELEMENT_INDEX", ["1", "2", "3"]),
        ("Colour", ["", "red", "blue"]),
        ("Size", ["-0.500000", "3.000000", "1234567.891000"]),
        ("Label", ["", "N-alias", ""]),
        ("Nope", ["", "", ""]),
    ];
    let members: Vec<String> = props
        .iter()
        .enumerate()
        .map(|(i, (p, _))| format!("MEMBER [Figure].[Figure].[p{i}] AS [Area].[Area].CurrentMember.Properties('{p}')"))
        .collect();
    let columns: Vec<String> = (0..props.len()).map(|i| format!("[Figure].[Figure].[p{i}]")).collect();
    let mdx = format!(
        "WITH {} SELECT {{{}}} ON 0, {{[Area].[Area].Members}} ON 1 FROM [Props]",
        members.join(" "),
        columns.join(",")
    );
    let (s, v) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", json!({ "MDX": mdx }));
    assert_eq!(s, 201, "{v}");
    let cells = v["Cells"].as_array().unwrap();
    for (row, member) in ["Total", "North", "South"].iter().enumerate() {
        for (col, (p, want)) in props.iter().enumerate() {
            assert_eq!(cells[row * props.len() + col]["Value"], json!(want[row]), "{p} of {member}");
        }
    }
    // TYPED: numeric attributes as numbers (none: null); the intrinsic
    // ones stay text. A calculated member has its own answers.
    let mdx = "WITH MEMBER [Figure].[Figure].[a] AS [Area].[Area].CurrentMember.Properties('Size', TYPED) \
               MEMBER [Figure].[Figure].[b] AS [Area].[Area].CurrentMember.Properties('LEVEL_NUMBER', TYPED) \
               MEMBER [Figure].[Figure].[c] AS [Figure].[Figure].CurrentMember.Properties('MEMBER_NAME') \
               MEMBER [Figure].[Figure].[d] AS [Figure].[Figure].CurrentMember.Properties('MEMBER_TYPE') \
               MEMBER [Figure].[Figure].[e] AS [Figure].[Figure].[s].Properties('ELEMENT_TYPE') \
               SELECT {[Figure].[Figure].[a],[Figure].[Figure].[b],[Figure].[Figure].[c],[Figure].[Figure].[d],[Figure].[Figure].[e]} ON 0, \
               {[Area].[Area].[North]} ON 1 FROM [Props]";
    let (s, v) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", json!({ "MDX": mdx }));
    assert_eq!(s, 201, "{v}");
    let values: Vec<&Value> = v["Cells"].as_array().unwrap().iter().map(|c| &c["Value"]).collect();
    assert_eq!(values, [&json!(3), &json!("1"), &json!("c"), &json!("4"), &json!("2")]);
    // Attributes filter sets like any value.
    let mdx = "SELECT {[Figure].[Figure].[v]} ON 0, {Filter([Area].[Area].Members, [Area].[Area].CurrentMember.Properties('Colour') = 'blue')} ON 1 FROM [Props]";
    let (_, v) = call(
        &base,
        "POST",
        "ExecuteMDX?$expand=Axes($expand=Tuples($expand=Members($select=Name)))",
        json!({ "MDX": mdx }),
    );
    assert_eq!(v["Axes"][1]["Tuples"].as_array().unwrap().len(), 1);
    assert_eq!(v["Axes"][1]["Tuples"][0]["Members"][0]["Name"], "South");
}

/// `DIMENSION PROPERTIES` narrows the attributes members carry; `CELL
/// PROPERTIES` sets the properties cells show when a request selects none.
#[test]
fn dimension_and_cell_properties() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    property_model(&base);
    let members = "?$expand=Axes($expand=Tuples($expand=Members))";
    // Without the clause members carry every attribute.
    let (_, v) = call(
        &base,
        "POST",
        &format!("ExecuteMDX{members}"),
        json!({ "MDX": "SELECT {[Figure].[Figure].[v]} ON 0, {[Area].[Area].[North]} ON 1 FROM [Props]" }),
    );
    let attrs = v["Axes"][1]["Tuples"][0]["Members"][0]["Attributes"].as_object().unwrap();
    assert_eq!(attrs["Colour"], "red");
    assert_eq!(attrs["Size"], 3);
    assert_eq!(attrs["Label"], "N-alias");
    // With it: the listed attributes only; intrinsic properties are accepted
    // and change nothing (members always carry their name and unique name).
    let mdx = "SELECT {[Figure].[Figure].[v]} DIMENSION PROPERTIES MEMBER_NAME ON 0, \
               {[Area].[Area].Members} DIMENSION PROPERTIES [Area].[Area].[Colour], MEMBER_NAME, MEMBER_UNIQUE_NAME, LEVEL_NUMBER ON 1 FROM [Props]";
    let (s, v) = call(&base, "POST", &format!("ExecuteMDX{members}"), json!({ "MDX": mdx }));
    assert_eq!(s, 201, "{v}");
    let north = &v["Axes"][1]["Tuples"][1]["Members"][0];
    assert_eq!(north["Attributes"], json!({ "Colour": "red" }));
    assert_eq!(north["Name"], "North");
    assert_eq!(north["UniqueName"], "[Area].[Area].[North]");
    assert_eq!(v["Axes"][0]["Tuples"][0]["Members"][0]["Attributes"], json!({}));
    assert_eq!(v["Axes"][1]["Tuples"][0]["Members"][0]["Attributes"], json!({ "Colour": null }));

    // Cell properties.
    let query = |clause: &str| json!({ "MDX": format!("SELECT {{[Figure].[Figure].[v]}} ON 0, {{[Area].[Area].[North]}} ON 1 FROM [Props] {clause}") });
    let cell = |clause: &str, options: &str| {
        let (s, v) = call(&base, "POST", &format!("ExecuteMDX?$expand=Cells{options}"), query(clause));
        assert_eq!(s, 201, "{clause}: {v}");
        v["Cells"][0].clone()
    };
    assert_eq!(cell("", ""), json!({ "Ordinal": 0, "Value": 5, "FormattedValue": "5.00" }));
    let only_value = cell("CELL PROPERTIES VALUE", "");
    assert_eq!(only_value["Value"], 5);
    assert!(only_value["@odata.id"].as_str().unwrap().ends_with("/Cells(0)"));
    assert_eq!(only_value.as_object().unwrap().len(), 2);
    assert_eq!(
        cell("CELL PROPERTIES FORMATTED_VALUE, CELL_ORDINAL", ""),
        json!({ "Ordinal": 0, "FormattedValue": "5.00" })
    );
    let many =
        cell("CELL PROPERTIES VALUE, FORMATTED_VALUE, FORMAT_STRING, UPDATEABLE, BACK_COLOR, LANGUAGE, FONT_NAME", "");
    let keys: Vec<&String> = many.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["@odata.id", "Value", "FormatString", "FormattedValue", "Updateable", "Language"]);
    assert_eq!(many["FormatString"], "0.00");
    assert_eq!(many["Language"], 1033);
    // A request's own $select wins.
    assert_eq!(
        cell("CELL PROPERTIES VALUE", "($select=Ordinal,Value,Updateable)"),
        json!({ "Ordinal": 0, "Value": 5, "Updateable": 258 })
    );
    // The cellset keeps its default for later reads.
    let (_, v) = call(&base, "POST", "ExecuteMDX", query("CELL PROPERTIES FORMATTED_VALUE, CELL_ORDINAL"));
    let id = v["ID"].as_str().unwrap().to_string();
    let (_, cells) = call(&base, "GET", &format!("Cellsets('{id}')/Cells"), Value::Null);
    assert_eq!(cells["value"][0], json!({ "Ordinal": 0, "FormattedValue": "5.00" }));
    // An unknown cell property is a syntax error.
    let (s, v) = call(&base, "POST", "ExecuteMDX", query("CELL PROPERTIES NOPE"));
    assert_eq!(s, 400);
    assert_eq!(v["error"]["code"], "501");
}

/// Cell annotations: created against a cell through the `}Cubes` facet and
/// the cell's members, listed, changed and deleted; cells report them.
#[test]
fn cell_annotations() {
    let dir = tempfile::tempdir().unwrap();
    let (base, registry) = start(dir.path());
    property_model(&base);
    let member = |d: &str, e: &str| format!("Dimensions('{d}')/Hierarchies('{d}')/Members('{e}')");
    let note = |text: &str, area: &str| {
        json!({
            "Text": text,
            "ApplicationContext": [{ "Facet@odata.bind": "ApplicationContextFacets('}Cubes')", "Value": "Props" }],
            "DimensionalContext@odata.bind": [member("Area", area), member("Figure", "v")],
        })
    };
    let (_, v) = call(&base, "GET", "Annotations", Value::Null);
    assert_eq!(v, json!({ "@odata.context": "$metadata#Annotations", "value": [] }));
    let (_, v) = call(&base, "GET", "ApplicationContextFacets", Value::Null);
    assert_eq!(v, json!({ "@odata.context": "$metadata#ApplicationContextFacets", "value": [{ "Name": "}Cubes" }] }));

    // Create, with properties of the client's own.
    let mut body = note("first note", "North");
    body["objectName"] = json!("Props");
    body["commentValue"] = json!("first note");
    body["commentType"] = json!("ANNOTATION");
    body["commentLocation"] = json!("North,v");
    let created = send(&base, "POST", "Annotations", &[], body);
    assert_eq!(created.status, 201, "{}", created.text);
    let first = created.json();
    let id = first["ID"].as_str().unwrap().to_string();
    assert_eq!(created.location.as_deref(), Some(format!("Annotations('{id}')").as_str()));
    let keys: Vec<&String> = first.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "@odata.context",
            "ID",
            "Text",
            "Creator",
            "Created",
            "LastUpdatedBy",
            "LastUpdated",
            "commentLocation",
            "commentType",
            "commentValue",
            "objectName"
        ]
    );
    assert_eq!(first["@odata.context"], "$metadata#Annotations/$entity");
    assert_eq!((&first["Text"], &first["Creator"]), (&json!("first note"), &json!("Admin")));
    assert_eq!((&first["LastUpdatedBy"], &first["LastUpdated"]), (&Value::Null, &Value::Null));
    assert!(first["Created"].as_str().unwrap().ends_with('Z'));
    assert_eq!(first["commentLocation"], "North,v");

    // Read back, with the cell's members.
    let (s, v) = call(
        &base,
        "GET",
        &format!("Annotations('{id}')?$expand=DimensionalContext($select=Name,UniqueName),ApplicationContext"),
        Value::Null,
    );
    assert_eq!(s, 200);
    assert_eq!(
        v["@odata.context"],
        "$metadata#Annotations(ApplicationContext,DimensionalContext(Name,UniqueName))/$entity"
    );
    assert_eq!(v["ApplicationContext"], json!([]));
    assert_eq!(
        v["DimensionalContext"],
        json!([{ "Name": "North", "UniqueName": "[Area].[Area].[North]" }, { "Name": "v", "UniqueName": "[Figure].[Figure].[v]" }])
    );
    let (_, v) = call(&base, "GET", &format!("Annotations('{id}')/DimensionalContext?$select=Name"), Value::Null);
    assert_eq!(v["value"], json!([{ "Name": "North" }, { "Name": "v" }]));
    assert_eq!(v["@odata.context"], format!("../$metadata#Annotations('{id}')/DimensionalContext(Name)"));
    let (_, v) = call(&base, "GET", &format!("Annotations('{id}')/ApplicationContext"), Value::Null);
    assert_eq!(v["value"], json!([]));

    // A second one, on a consolidated cell; the lists and the facet.
    let (s, second) = call(&base, "POST", "Annotations", note("second", "Total"));
    assert_eq!(s, 201);
    assert_eq!(second.as_object().unwrap().len(), 7);
    let (_, v) = call(&base, "GET", "Annotations?$select=ID,Text", Value::Null);
    let mut texts: Vec<&str> = v["value"].as_array().unwrap().iter().map(|a| a["Text"].as_str().unwrap()).collect();
    texts.sort_unstable();
    assert_eq!(texts, ["first note", "second"]);
    assert_eq!(v["@odata.context"], "$metadata#Annotations(ID,Text)");
    let ids: Vec<&str> = v["value"].as_array().unwrap().iter().map(|a| a["ID"].as_str().unwrap()).collect();
    assert!(ids[0] < ids[1], "by id");
    let (_, v) = call(&base, "GET", "Cubes('Props')/Annotations?$select=Text", Value::Null);
    assert_eq!(v["@odata.context"], "../$metadata#Annotations(Text)");
    assert_eq!(v["value"].as_array().unwrap().len(), 2);
    assert!(v["value"][0]["@odata.id"].as_str().unwrap().starts_with("Annotations('"));
    let count = send(&base, "GET", "Cubes('Props')/Annotations/$count", &[], Value::Null);
    assert_eq!((count.status, count.text.as_str()), (200, "2"));
    let (_, v) = call(&base, "GET", "Annotations?$filter=Text eq 'second'&$count=true", Value::Null);
    assert_eq!((v["@odata.count"].as_i64(), v["value"].as_array().unwrap().len()), (Some(1), 1));
    let (_, v) = call(&base, "GET", "ApplicationContextFacets('%7DCubes')/Values", Value::Null);
    assert_eq!(
        v,
        json!({ "@odata.context": "../$metadata#ApplicationContextFacets('%7DCubes')/Values", "value": [{ "Value": "Props" }] })
    );
    let (_, v) = call(&base, "GET", "ApplicationContextFacets('%7DCubes')?$expand=Values", Value::Null);
    assert_eq!(v["Values"], json!([{ "Value": "Props" }]));

    // Cells report their annotations.
    let mdx = json!({ "MDX": "SELECT {[Figure].[Figure].Members} ON 0, {[Area].[Area].Members} ON 1 FROM [Props]" });
    let (_, v) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Ordinal,Annotated)", mdx.clone());
    let flags: Vec<bool> = v["Cells"].as_array().unwrap().iter().map(|c| c["Annotated"].as_bool().unwrap()).collect();
    assert_eq!(flags, [true, false, true, false, false, false]);

    // Change: the text, or a property of the client's own.
    let (s, v) = call(&base, "PATCH", &format!("Annotations('{id}')"), json!({ "Text": "changed" }));
    assert_eq!(s, 200);
    assert_eq!(
        (&v["Text"], &v["LastUpdatedBy"], &v["commentValue"]),
        (&json!("changed"), &json!("Admin"), &json!("first note"))
    );
    assert!(v["LastUpdated"].is_string());
    let (_, v) = call(&base, "PATCH", &format!("Annotations('{id}')"), json!({ "commentValue": "changed value" }));
    assert_eq!((&v["Text"], &v["commentValue"]), (&json!("changed"), &json!("changed value")));

    // What the reference server refuses.
    let refuse = |body: Value, status: u16, code: &str, message: &str| {
        let (s, v) = call(&base, "POST", "Annotations", body);
        assert_eq!(
            (s, v["error"]["code"].as_str(), v["error"]["message"].as_str()),
            (status, Some(code), Some(message))
        );
    };
    let mut no_cube = note("x", "South");
    no_cube.as_object_mut().unwrap().remove("ApplicationContext");
    refuse(
        no_cube,
        400,
        "248",
        "Dimensional context for element annotation can only contain one element for one dimension!",
    );
    refuse(note("x", "Nope"), 404, "278", "Member 'Nope' does not exist.");
    let mut partial = note("x", "South");
    partial["DimensionalContext@odata.bind"] = json!([member("Area", "South")]);
    refuse(partial, 400, "248", "No element specified for at least one of the dimensions in the cube!");
    let mut bad_cube = note("x", "South");
    bad_cube["ApplicationContext"][0]["Value"] = json!("NoCube");
    refuse(bad_cube, 400, "248", "User does not have access to cube NoCube!");
    let (s, v) = call(&base, "GET", "Annotations('nope')", Value::Null);
    assert_eq!((s, v["error"]["message"].as_str()), (400, Some("Invalid annotation id!")));

    // (They live in the catalog.)
    let db = registry.databases().next().unwrap().clone();
    assert_eq!(db.model().annotations().len(), 2);

    // Delete: the cell is no longer annotated; the cube's deletion takes
    // the rest along.
    let (s, _) = call(&base, "DELETE", &format!("Annotations('{id}')"), Value::Null);
    assert_eq!(s, 204);
    let (s, _) = call(&base, "DELETE", &format!("Annotations('{id}')"), Value::Null);
    assert_eq!(s, 400);
    let (_, v) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Ordinal,Annotated)", mdx);
    let flags: Vec<bool> = v["Cells"].as_array().unwrap().iter().map(|c| c["Annotated"].as_bool().unwrap()).collect();
    assert_eq!(flags, [true, false, false, false, false, false]);
    let (s, _) = call(&base, "DELETE", "Cubes('Props')", Value::Null);
    assert_eq!(s, 204);
    let (_, v) = call(&base, "GET", "Annotations", Value::Null);
    assert_eq!(v["value"], json!([]));
    let (_, v) = call(&base, "GET", "ApplicationContextFacets('%7DCubes')/Values", Value::Null);
    assert_eq!(v["value"], json!([]));
}

/// The server describes itself (`Configuration`, `Server`) and its
/// configuration, shaped as the configuration file is (`StaticConfiguration`,
/// `ActiveConfiguration`), without its secrets.
#[test]
fn configuration_resources() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.admin_password = "harbour-key".into());
    let (s, v) = call(&base, "GET", "Configuration", Value::Null);
    assert_eq!(s, 200);
    assert_eq!(v["@odata.context"], json!("$metadata#Configuration"));
    assert_eq!(v["ServerName"], json!("db"));
    assert_eq!(v["ProductVersion"], json!(env!("CARGO_PKG_VERSION")));
    assert_eq!(v["SecurityMode"], json!("None"));
    // Only what the server is: none of another product's placeholders.
    assert!(v.get("DisableSandboxing").is_none() && v.get("ServerCAMURI").is_none(), "{v}");
    let (_, v) = call(&base, "GET", "Configuration?$select=ServerName,ProductVersion", Value::Null);
    assert_eq!(
        v,
        json!({ "@odata.context": "$metadata#Configuration(ServerName,ProductVersion)", "ServerName": "db", "ProductVersion": env!("CARGO_PKG_VERSION") })
    );
    let (s, v) = call(&base, "GET", "Configuration/ProductVersion", Value::Null);
    assert_eq!((s, &v["value"]), (200, &json!(env!("CARGO_PKG_VERSION"))));
    assert_eq!(v["@odata.context"], json!("../$metadata#Configuration/ProductVersion"));
    let a = send(&base, "GET", "Configuration/ProductVersion/$value", &[], Value::Null);
    assert_eq!((a.status, a.text.as_str()), (200, env!("CARGO_PKG_VERSION")));
    let (s, v) = call(&base, "GET", "Server", Value::Null);
    assert_eq!((s, &v["ServerName"], &v["UsingSSL"]), (200, &json!("db"), &json!(false)));
    // The configuration file's sections, this database's entry as `Database`.
    let (s, v) = call(&base, "GET", "StaticConfiguration", Value::Null);
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["Database"]["Name"], json!("db"), "{v}");
    assert!(v["Server"]["MaxRequestBytes"].is_u64() && v["Logging"].is_object() && v["Reporting"].is_object(), "{v}");
    assert_eq!(v["Database"]["Security"]["AdminPassword"], json!("(set)"), "a secret is not shown");
    assert!(!v.to_string().contains("harbour-key"));
    let (s, v) = call(&base, "GET", "StaticConfiguration/Database/Storage/SyncMode", Value::Null);
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["@odata.context"], json!("../../../$metadata#StaticConfiguration/Database/Storage/SyncMode"));
    let (s, v) = call(&base, "GET", "ActiveConfiguration?$select=Database", Value::Null);
    assert_eq!((s, v.get("Server")), (200, None), "{v}");
    // Unknown settings and changes are refused.
    let (s, _) = call(&base, "GET", "Server?$select=Nope", Value::Null);
    assert_eq!(s, 400);
    let (s, _) = call(&base, "GET", "Configuration/Nope", Value::Null);
    assert_eq!(s, 404);
    let (s, _) = call(&base, "GET", "StaticConfiguration/Database/Nope", Value::Null);
    assert_eq!(s, 404);
    let (s, _) = call(&base, "PATCH", "StaticConfiguration", json!({ "Server": { "Port": 1 } }));
    assert_eq!(s, 405);
    let (s, _) = call(&base, "PATCH", "Configuration", json!({ "ServerName": "other" }));
    assert_eq!(s, 405);
}

/// Whether a batch's reads run in parallel is the server's setting, changed
/// while it runs through `ActiveConfiguration`, and a batch's own choice
/// with `Prefer`. The results are the same either way.
#[test]
fn batch_parallelism_is_configurable() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let (s, v) = call(&base, "GET", "ActiveConfiguration", Value::Null);
    assert_eq!((s, &v["Server"]["BatchParallelReads"]), (200, &json!(8)), "{v}");
    let requests: Vec<Value> = (0..6)
        .map(|i| json!({ "id": format!("r{i}"), "method": "GET", "url": if i % 2 == 0 { "Dimensions?$select=Name" } else { "Cubes?$select=Name" } }))
        .collect();
    let batch = |prefer: Option<&str>| {
        let headers: Vec<(&str, &str)> = prefer.iter().map(|p| ("Prefer", *p)).collect();
        let a = send(&base, "POST", "$batch", &headers, json!({ "requests": requests }));
        assert_eq!(a.status, 200, "{}", a.text);
        serde_json::from_str::<Value>(&a.text).unwrap()
    };
    let parallel = batch(None);
    assert_eq!(parallel["responses"].as_array().unwrap().len(), 6);
    assert_eq!(batch(Some("saltydb.batch=serial")), parallel);
    // One after another for every batch, until set back.
    let (s, v) = call(&base, "PATCH", "ActiveConfiguration", json!({ "Server": { "BatchParallelReads": 1 } }));
    assert_eq!((s, &v["Server"]["BatchParallelReads"]), (200, &json!(1)), "{v}");
    assert_eq!(batch(None), parallel);
    assert_eq!(batch(Some("saltydb.batch=parallel")), parallel);
    let (_, v) = call(&base, "GET", "ActiveConfiguration/Server/BatchParallelReads", Value::Null);
    assert_eq!(v["value"], json!(1));
    let (_, v) = call(&base, "GET", "StaticConfiguration", Value::Null);
    assert_eq!(v["Server"]["BatchParallelReads"], json!(8), "what the configuration file says");
    for bad in [
        json!({ "Server": { "BatchParallelReads": 0 } }),
        json!({ "Server": { "BatchParallelReads": "many" } }),
        json!({ "Server": { "Port": 1 } }),
        json!({ "Database": { "Engine": {} } }),
        json!({ "Server": 1 }),
    ] {
        let (s, v) = call(&base, "PATCH", "ActiveConfiguration", bad.clone());
        assert_eq!(s, 400, "{bad}: {v}");
    }
    let (s, v) = call(&base, "PATCH", "ActiveConfiguration", json!({ "Server": { "BatchParallelReads": 4 } }));
    assert_eq!((s, &v["Server"]["BatchParallelReads"]), (200, &json!(4)));
}

/// Session subsets belong to the session that made them, are found in MDX
/// before private and public subsets of the same name, and are not part
/// of the database.
#[test]
fn session_subsets() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let h = "Dimensions('Region')/Hierarchies('Region')";
    let el = |e: &str| format!("{h}/Elements('{e}')");
    let names = |mdx: &str| -> Vec<String> {
        let (s, v) = call(
            &base,
            "POST",
            "ExecuteMDXSetExpression?$expand=Tuples($expand=Members($select=Name))",
            json!({ "MDX": mdx }),
        );
        assert_eq!(s, 201, "{v}");
        v["Tuples"].as_array().unwrap().iter().map(|t| t["Members"][0]["Name"].as_str().unwrap().to_string()).collect()
    };
    let pick = concat!("{", name_prefix!(), "SUBSETTOSET([Region].[Region], \"Pick\")}");
    // A public subset of the name, then the session's own.
    let (s, _) =
        call(&base, "POST", &format!("{h}/Subsets"), json!({ "Name": "Pick", "Elements@odata.bind": [el("North")] }));
    assert_eq!(s, 201);
    assert_eq!(names(pick), ["North"]);
    let (s, v) = call(
        &base,
        "POST",
        &format!("{h}/{SCHEMA_ALIAS}.CreateSessionSubset?$select=Name,UniqueName&$format=application/json;odata.metadata=none"),
        json!({ "Subset": { "Name": "Pick", "Elements@odata.bind": [el("South")] } }),
    );
    assert_eq!(s, 201, "{v}");
    assert_eq!((&v["Name"], &v["UniqueName"]), (&json!("Pick"), &json!("[Region].[Region].[Pick]")));
    assert!(v["@odata.context"].as_str().unwrap().ends_with("SessionSubsets(Name,UniqueName)/$entity"), "{v}");
    assert_eq!(names(pick), ["South"], "the session's subset comes first");
    assert_eq!(names("{[Region].[Region].[Pick]}"), ["South"]);
    // Listed under SessionSubsets only.
    let (_, v) = call(
        &base,
        "GET",
        &format!("{h}/SessionSubsets?$select=Name&$format=application/json;odata.metadata=none"),
        Value::Null,
    );
    assert_eq!(v["value"], json!([{ "Name": "Pick" }]));
    let (_, v) = call(&base, "GET", &format!("{h}/SessionSubsets('Pick')?$select=Name&$expand=Elements($select=Name)&$format=application/json;odata.metadata=none"), Value::Null);
    assert_eq!(v["Elements"], json!([{ "Name": "South" }]));
    let (_, v) = call(
        &base,
        "GET",
        &format!("{h}/PrivateSubsets?$select=Name&$format=application/json;odata.metadata=none"),
        Value::Null,
    );
    assert_eq!(v["value"], json!([]));
    let (_, v) = call(
        &base,
        "GET",
        &format!("{h}/Subsets('Pick')?$expand=Elements($select=Name)&$format=application/json;odata.metadata=none"),
        Value::Null,
    );
    assert_eq!(v["Elements"], json!([{ "Name": "North" }]), "the public subset is as it was");
    // A dynamic one without a name gets one; a second of a name is refused,
    // and so is an element that is not there.
    let (s, v) = call(
        &base,
        "POST",
        &format!("{h}/{SCHEMA_ALIAS}.CreateSessionSubset"),
        json!({ "Subset": { "Expression": "{[Region].[Region].Members}" } }),
    );
    assert_eq!(s, 201, "{v}");
    let generated = v["Name"].as_str().unwrap().to_string();
    assert!(!generated.is_empty());
    assert_eq!(names(&format!("{{{NAME_PREFIX}SUBSETTOSET([Region].[Region], \"{generated}\")}}")), ["North", "South"]);
    let (s, _) = call(
        &base,
        "POST",
        &format!("{h}/{SCHEMA_ALIAS}.CreateSessionSubset"),
        json!({ "Subset": { "Name": "pick" } }),
    );
    assert_eq!(s, 400);
    let (s, _) = call(
        &base,
        "POST",
        &format!("{h}/{SCHEMA_ALIAS}.CreateSessionSubset"),
        json!({ "Subset": { "Name": "Other", "Elements@odata.bind": [el("Nope")] } }),
    );
    assert!(s >= 400);
    let (s, _) = call(&base, "POST", &format!("{h}/{SCHEMA_ALIAS}.CreateSessionSubset"), json!({}));
    assert_eq!(s, 400);
    // Deleted: the public subset shows again.
    let (s, _) = call(&base, "DELETE", &format!("{h}/SessionSubsets('Pick')"), Value::Null);
    assert_eq!(s, 204);
    assert_eq!(names(pick), ["North"]);
    let (s, _) = call(&base, "GET", &format!("{h}/SessionSubsets('Pick')"), Value::Null);
    assert_eq!(s, 404);
}

/// MDX comments (`/* */`, `//` and `--`) are skipped wherever MDX is
/// read: set expressions, the expressions of dynamic subsets, queries, MDX
/// views and the subsets of native views (one ending in a line comment
/// too, though a native view's query is put together around it).
#[test]
fn mdx_comments_are_skipped_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let h = "Dimensions('Region')/Hierarchies('Region')";
    let names_of = |tuples: &Value| -> Vec<String> {
        tuples.as_array().unwrap().iter().map(|t| t["Members"][0]["Name"].as_str().unwrap().to_string()).collect()
    };
    // Comments holding what would change the set if read, and one at the end.
    let set = "/* a set of\n { [Region].[Region].[South] } */ {[Region].[Region].[North] /* , [Region].[Region].[North] */,\n\
               -- [Region].[Region].[North],\n [Region].[Region].[South]} // the end, no } after";
    let both = ["North", "South"];

    let (s, v) = call(
        &base,
        "POST",
        "ExecuteMDXSetExpression?$expand=Tuples($expand=Members($select=Name))",
        json!({ "MDX": set }),
    );
    assert_eq!(s, 201, "{v}");
    assert_eq!(names_of(&v["Tuples"]), both, "a set expression");

    let (s, v) = call(&base, "POST", &format!("{h}/Subsets"), json!({ "Name": "Noted", "Expression": set }));
    assert_eq!(s, 201, "{v}");
    let (s, v) = call(&base, "GET", &format!("{h}/Subsets('Noted')?$expand=Elements($select=Name)"), Value::Null);
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["Expression"], json!(set), "the expression is kept as written");
    let elements: Vec<&str> = v["Elements"].as_array().unwrap().iter().map(|e| e["Name"].as_str().unwrap()).collect();
    assert_eq!(elements, both, "a dynamic subset");
    let (s, v) = call(
        &base,
        "POST",
        "ExecuteMDXSetExpression?$expand=Tuples($expand=Members($select=Name))",
        json!({ "MDX": concat!("{", name_prefix!(), "SubsetToSet([Region].[Region], \"Noted\")} // through the subset") }),
    );
    assert_eq!(s, 201, "{v}");
    assert_eq!(names_of(&v["Tuples"]), both, "a dynamic subset in a set expression");

    let query = "/* rows: South only */ SELECT {[Measure].[Measure].[Units]} /* ON 1 */ ON 0,\n\
                 {[Region].[Region].[South] -- , [Region].[Region].[North]\n} ON 1 FROM [Sales] // WHERE ([Region].[Region].[North])";
    let axes = "$expand=Axes($expand=Tuples($expand=Members($select=Name)))";
    let (s, v) = call(&base, "POST", &format!("ExecuteMDX?{axes}"), json!({ "MDX": query }));
    assert_eq!(s, 201, "{v}");
    assert_eq!(names_of(&v["Axes"][1]["Tuples"]), ["South"], "a query");

    let (s, v) = call(
        &base,
        "POST",
        "Cubes('Sales')/Views",
        json!({ "@odata.type": concat!(type_namespace!(), ".MDXView"), "Name": "Noted", "MDX": query }),
    );
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["MDX"], json!(query), "the query is kept as written");
    let (s, v) =
        call(&base, "POST", &format!("Cubes('Sales')/Views('Noted')/{SCHEMA_ALIAS}.Execute?{axes}"), Value::Null);
    assert_eq!(s, 201, "{v}");
    assert_eq!(names_of(&v["Axes"][1]["Tuples"]), ["South"], "an MDX view");

    for (name, rows) in [("NativeSet", set.to_string()), ("NativeMembers", "{[Region].[Region].[South]} -- one".into())]
    {
        let (s, v) = call(
            &base,
            "POST",
            "Cubes('Sales')/Views",
            json!({
                "@odata.type": concat!(type_namespace!(), ".NativeView"),
                "Name": name,
                "Columns": [{ "Subset": {
                    "Hierarchy@odata.bind": "Dimensions('Measure')/Hierarchies('Measure')",
                    "Expression": "{[Measure].[Measure].[Units]} /* a column */"
                } }],
                "Rows": [{ "Subset": { "Hierarchy@odata.bind": h, "Expression": rows } }]
            }),
        );
        assert_eq!(s, 201, "{v}");
        let (s, v) =
            call(&base, "POST", &format!("Cubes('Sales')/Views('{name}')/{SCHEMA_ALIAS}.Execute?{axes}"), Value::Null);
        assert_eq!(s, 201, "{name}: {v}");
        let want: &[&str] = if name == "NativeSet" { &both } else { &["South"] };
        assert_eq!(names_of(&v["Axes"][0]["Tuples"]), ["Units"], "{name}");
        assert_eq!(names_of(&v["Axes"][1]["Tuples"]), want, "{name}: a native view");
    }
}

/// The reads of a batch run in parallel; their responses keep the order of
/// the requests, and every request sees the writes before it.
#[test]
fn batch_reads_run_in_parallel() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let cell = |region: &str| {
        json!({ "Tuple@odata.bind": [
        format!("Dimensions('Region')/Hierarchies('Region')/Elements('{region}')"),
        "Dimensions('Measure')/Hierarchies('Measure')/Elements('Units')"
    ] })
    };
    let read = |id: &str, region: &str| {
        json!({
            "id": id, "method": "POST",
            "url": "ExecuteMDX?$expand=Cells($select=Value)&$format=application/json;odata.metadata=none",
            "headers": { "Content-Type": "application/json" },
            "body": { "MDX": format!("SELECT {{[Region].[Region].[{region}]}} ON 0 FROM [Sales] WHERE ([Measure].[Measure].[Units])") }
        })
    };
    let write = |id: &str, region: &str, v: f64| {
        json!({
            "id": id, "method": "POST", "url": concat!("Cubes('Sales')/", schema_alias!(), ".Update"),
            "headers": { "Content-Type": "application/json" },
            "body": { "Cells": [cell(region)], "Value": v }
        })
    };
    let mut requests = vec![write("w1", "North", 1.0), write("w2", "South", 2.0)];
    for i in 0..12 {
        requests.push(read(&format!("r{i}"), if i % 2 == 0 { "North" } else { "South" }));
    }
    requests.push(json!({ "id": "names", "method": "GET", "url": "Dimensions?$select=Name" }));
    requests.push(json!({ "id": "missing", "method": "GET", "url": "Cubes('Nope')" }));
    requests.push(write("w3", "North", 10.0));
    for i in 12..20 {
        requests.push(read(&format!("r{i}"), "North"));
    }
    let (s, v) = call(&base, "POST", "$batch", json!({ "requests": requests }));
    assert_eq!(s, 200, "{v}");
    let responses = v["responses"].as_array().unwrap();
    assert_eq!(responses.len(), requests.len());
    for (request, response) in requests.iter().zip(responses) {
        assert_eq!(request["id"], response["id"], "responses are in the order of the requests");
    }
    let value =
        |id: &str| responses.iter().find(|r| r["id"] == json!(id)).unwrap()["body"]["Cells"][0]["Value"].clone();
    for i in 0..12 {
        assert_eq!(value(&format!("r{i}")), if i % 2 == 0 { json!(1) } else { json!(2) }, "r{i}");
    }
    for i in 12..20 {
        assert_eq!(value(&format!("r{i}")), json!(10), "a read after a write sees it (r{i})");
    }
    let status = |id: &str| responses.iter().find(|r| r["id"] == json!(id)).unwrap()["status"].clone();
    assert_eq!((status("names"), status("missing"), status("w3")), (json!(200), json!(404), json!(204)));
}

/// A process run inside a sandbox (`!sandbox=`) reads the data as the
/// sandbox shows it and leaves its cell writes there.
#[test]
fn processes_run_inside_a_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let cells = json!({ "Cells": [{ "Tuple@odata.bind": [
        "Dimensions('Region')/Hierarchies('Region')/Elements('North')",
        "Dimensions('Measure')/Hierarchies('Measure')/Elements('Units')"
    ] }] });
    let mut write = cells.clone();
    write["Value"] = json!(5);
    let (s, _) = call(&base, "POST", concat!("Cubes('Sales')/", schema_alias!(), ".Update"), write);
    assert_eq!(s, 204);
    let (s, _) = call(&base, "POST", "Sandboxes", json!({ "Name": "Plan" }));
    assert_eq!(s, 201);
    let north = |sandbox: &str| {
        let path = format!("ExecuteMDX?$expand=Cells($select=Value){}", sandbox.replace('?', "&"));
        let mdx = "SELECT {[Measure].[Measure].[Units]} ON 0 FROM [Sales] WHERE ([Region].[Region].[North])";
        let (s, v) = call(&base, "POST", &path, json!({ "MDX": mdx }));
        assert_eq!(s, 201, "{v}");
        v["Cells"][0]["Value"].clone()
    };
    let (s, v) = call(
        &base,
        "POST",
        "Processes",
        json!({ "Name": "double", "PrologProcedure": "CellPutN(CellGetN('Sales', 'North', 'Units') * 2, 'Sales', 'North', 'Units');" }),
    );
    assert_eq!(s, 201, "{v}");
    // Twice inside the sandbox: 5 -> 10 -> 20 there, the base data as it was.
    for expected in [10, 20] {
        let (s, v) = call(
            &base,
            "POST",
            concat!("Processes('double')/", schema_alias!(), ".ExecuteWithReturn?!sandbox=Plan"),
            json!({}),
        );
        assert_eq!((s, &v["ProcessExecuteStatusCode"]), (201, &json!("CompletedSuccessfully")), "{v}");
        assert_eq!((north("?!sandbox=Plan"), north("")), (json!(expected), json!(5)));
    }
    // Without the sandbox: the base data, and the sandbox keeps its own value.
    let (s, v) = call(&base, "POST", concat!("Processes('double')/", schema_alias!(), ".ExecuteWithReturn"), json!({}));
    assert_eq!((s, &v["ProcessExecuteStatusCode"]), (201, &json!("CompletedSuccessfully")), "{v}");
    assert_eq!((north("?!sandbox=Plan"), north("")), (json!(20), json!(10)));
    // A process chooses its sandbox itself, too.
    let (s, v) = call(
        &base,
        "POST",
        "ExecuteProcessWithReturn",
        json!({ "Process": { "PrologProcedure": "ServerActiveSandboxSet('Plan');\nSetUseActiveSandboxProperty(1);\nCellPutN(1, 'Sales', 'North', 'Units');" } }),
    );
    assert_eq!((s, &v["ProcessExecuteStatusCode"]), (201, &json!("CompletedSuccessfully")), "{v}");
    assert_eq!((north("?!sandbox=Plan"), north("")), (json!(1), json!(10)));
    let (s, _) = call(
        &base,
        "POST",
        concat!("Processes('double')/", schema_alias!(), ".ExecuteWithReturn?!sandbox=Nope"),
        json!({}),
    );
    assert_eq!(s, 400);
}

/// Element paths in `Tuple@odata.bind` written percent-encoded (a dimension
/// with a space in its name) address the same cell as written plainly, as
/// on the reference server.
#[test]
fn percent_encoded_element_paths_address_cells() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    for (d, names) in [("Sales Area", vec!["North", "South West"]), ("Fig", vec!["Units"])] {
        let elements: Vec<Value> = names.iter().map(|n| json!({ "Name": n, "Type": "Numeric" })).collect();
        let (s, _) = call(
            &base,
            "POST",
            "Dimensions",
            json!({ "Name": d, "Hierarchies": [{ "Name": d, "Elements": elements }] }),
        );
        assert_eq!(s, 201);
    }
    let (s, _) = call(
        &base,
        "POST",
        "Cubes",
        json!({ "Name": "Wharf", "Dimensions@odata.bind": ["Dimensions('Sales Area')", "Dimensions('Fig')"] }),
    );
    assert_eq!(s, 201);
    let encoded = json!({ "Cells": [{ "Tuple@odata.bind": [
        "Dimensions('Sales%20Area')/Hierarchies('Sales%20Area')/Elements('South%20West')",
        "Dimensions('Fig')/Hierarchies('Fig')/Elements('Units')"
    ] }], "Value": 7 });
    let (s, v) = call(&base, "POST", concat!("Cubes('Wharf')/", schema_alias!(), ".Update"), encoded);
    assert_eq!(s, 204, "{v}");
    let (s, v) = call(
        &base,
        "POST",
        "ExecuteMDX?$expand=Cells($select=Value)",
        json!({ "MDX": "SELECT {[Fig].[Fig].[Units]} ON 0 FROM [Wharf] WHERE ([Sales Area].[Sales Area].[South West])" }),
    );
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["Cells"][0]["Value"].as_f64(), Some(7.0), "{v}");
}

/// Cube attributes a process sets show in the cube's `Attributes`; the
/// error log a run names with `GetProcessErrorFilename` is stored under
/// that name.
#[test]
fn cube_attributes_and_error_file_names() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let (s, v) = call(
        &base,
        "POST",
        "ExecuteProcessWithReturn",
        json!({ "Process": { "PrologProcedure": "CubeAttrInsert('', 'Owner', 'S'); CubeAttrPutS('Bob', 'Sales', 'Owner');" } }),
    );
    assert_eq!((s, &v["ProcessExecuteStatusCode"]), (201, &json!("CompletedSuccessfully")), "{v}");
    let (s, v) = call(&base, "GET", "Cubes('Sales')?$select=Attributes", Value::Null);
    let v = v["Attributes"].clone();
    assert_eq!((s, &v["Caption"], &v["Owner"]), (200, &json!("Sales"), &json!("Bob")), "{v}");
    let (s, v) = call(
        &base,
        "POST",
        "ExecuteProcessWithReturn?$expand=ErrorLogFile",
        json!({ "Process": { "Name": "named", "PrologProcedure": "CellPutN(1, 'Sales', 'Nowhere', 'Units'); CellPutS(GetProcessErrorFilename, 'Sales', 'North', 'Note');" } }),
    );
    assert_eq!(s, 201, "{v}");
    let file = v["ErrorLogFile"]["Filename"].as_str().unwrap().to_string();
    let (_, note) = call(
        &base,
        "POST",
        "ExecuteMDX?$expand=Cells($select=Value)",
        json!({ "MDX": "SELECT {[Measure].[Measure].[Note]} ON 0, {[Region].[Region].[North]} ON 1 FROM [Sales]" }),
    );
    assert_eq!(note["Cells"][0]["Value"], json!(file), "{note} {v}");
    assert!(file.starts_with("ProcessError_") && file.ends_with("_named.log"), "{file}");
}

/// Drill-through: the cube's drill rules name the drill processes of a
/// cell; a cube drill answers with the cellset of the view its process
/// returns, a relational drill with the rows of its data source.
#[test]
fn drill_through() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let rules = "['Units'] = S: 'Detail';\n['Note'] = S: 'Rows' | '&' | 'Missing';";
    let (s, v) = call(&base, "PATCH", "Cubes('Sales')", json!({ "DrillthroughRules": rules }));
    assert_eq!(s, 200, "{v}");
    let (_, v) = call(&base, "GET", "Cubes('Sales')?$select=DrillthroughRules", Value::Null);
    assert_eq!(v["DrillthroughRules"], json!(rules));
    let params = |names: &[&str]| -> Value {
        names.iter().map(|n| json!({ "Name": n, "Value": "", "Type": "String" })).collect()
    };
    let (s, v) = call(
        &base,
        "POST",
        "Processes",
        json!({
            "Name": "}Drill_Detail",
            "Parameters": params(&["cube", "Region", "Measure"]),
            "PrologProcedure": "IF(ViewExists('Sales', 'dv') = 1); ViewDestroy('Sales', 'dv'); ENDIF; IF(SubsetExists('Region', 'ds') = 1); SubsetDestroy('Region', 'ds'); ENDIF;\nViewCreate('Sales', 'dv'); SubsetCreate('Region', 'ds'); SubsetElementInsert('Region', 'ds', Region, 1);\nViewSubsetAssign('Sales', 'dv', 'Region', 'ds'); ViewRowDimensionSet('Sales', 'dv', 'Region', 1); ViewColumnDimensionSet('Sales', 'dv', 'Measure', 1);",
            "EpilogProcedure": "ReturnViewHandle('Sales', 'dv');"
        }),
    );
    assert_eq!(s, 201, "{v}");
    let file = dir.path().join("rows.csv");
    std::fs::write(&file, "x,1\ny,2\n").unwrap();
    let (s, v) = call(
        &base,
        "POST",
        "Processes",
        json!({
            "Name": "}Drill_Rows",
            "Parameters": params(&["cube", "Region", "Measure"]),
            "DataSource": { "Type": "ASCII", "dataSourceNameForServer": file.display().to_string(), "asciiDelimiterChar": ",", "asciiDelimiterType": "Character" },
            "Variables": [
                { "Name": "vLabelRow", "Type": "String", "Position": 1, "StartByte": 0, "EndByte": 0 },
                { "Name": "vQtyRow", "Type": "String", "Position": 2, "StartByte": 0, "EndByte": 0 }
            ],
            "EpilogProcedure": "ReturnSQLTableHandle;"
        }),
    );
    assert_eq!(s, 201, "{v}");
    let (s, v) = call(
        &base,
        "POST",
        "ExecuteMDX?$expand=Cells($select=Ordinal,HasDrillthrough)",
        json!({ "MDX": "SELECT {[Measure].[Measure].[Units], [Measure].[Measure].[Note]} ON 0, {[Region].[Region].[North]} ON 1 FROM [Sales]" }),
    );
    assert_eq!(s, 201, "{v}");
    assert_eq!(
        (&v["Cells"][0]["HasDrillthrough"], &v["Cells"][1]["HasDrillthrough"]),
        (&json!(true), &json!(true)),
        "{v}"
    );
    let id = v["ID"].as_str().unwrap().to_string();
    let (s, v) = call(&base, "GET", &format!("Cellsets('{id}')/Cells(1)/DrillthroughScripts"), Value::Null);
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        v["value"].as_array().unwrap().iter().map(|x| x["Name"].clone()).collect::<Vec<_>>(),
        [json!("Rows")],
        "{v}"
    );
    let (s, v) = call(
        &base,
        "POST",
        &format!("Cellsets('{id}')/Cells(0)/DrillthroughScripts('Detail')/{SCHEMA_ALIAS}.Execute?$expand=Axes($expand=Tuples($expand=Members($select=Name))),Cells($select=Value)"),
        json!({}),
    );
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["Axes"][1]["Tuples"][0]["Members"][0]["Name"], json!("North"), "{v}");
    let (s, v) = call(
        &base,
        "POST",
        &format!("Cellsets('{id}')/Cells(1)/DrillthroughScripts('Rows')/{SCHEMA_ALIAS}.Execute"),
        json!({}),
    );
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["value"], json!([{ "vLabelRow": "x", "vQtyRow": "1" }, { "vLabelRow": "y", "vQtyRow": "2" }]));
    // Cleared: no drill any more.
    let (s, _) = call(&base, "PATCH", "Cubes('Sales')", json!({ "DrillthroughRules": "" }));
    assert_eq!(s, 200);
    let (_, v) = call(&base, "GET", "Cubes('Sales')?$select=DrillthroughRules", Value::Null);
    assert_eq!(v["DrillthroughRules"], Value::Null);
}

/// The write-ahead log's cell changes and the audit log as query sources, the file manager's
/// documents, the loggers, and startup chores.
#[test]
fn logs_documents_and_startup_chores() {
    let dir = tempfile::tempdir().unwrap();
    let (base, registry) = start_with(dir.path(), |c| {
        c.engine.audit_log = true;
        c.processes.startup_chores = vec!["Warm".into()];
    });
    small_model(&base);
    let cells = |v: i64| {
        json!({ "Cells": [{ "Tuple@odata.bind": [
        "Dimensions('Region')/Hierarchies('Region')/Elements('North')",
        "Dimensions('Measure')/Hierarchies('Measure')/Elements('Units')"
    ] }], "Value": v })
    };
    assert_eq!(call(&base, "POST", concat!("Cubes('Sales')/", schema_alias!(), ".Update"), cells(3)).0, 204);
    assert_eq!(call(&base, "POST", concat!("Cubes('Sales')/", schema_alias!(), ".Update"), cells(4)).0, 204);
    let (s, v) = call(
        &base,
        "GET",
        "TransactionLogEntries?$filter=Cube%20eq%20'Sales'&$orderby=TimeStamp%20desc&$count=true",
        Value::Null,
    );
    assert_eq!(s, 200, "{v}");
    let e = &v["value"][0];
    assert_eq!((&e["Tuple"], &e["NewValue"]), (&json!(["North", "Units"]), &json!(4)), "{v}");
    assert_eq!(v["@odata.count"], json!(2), "{v}");
    // Only what the log holds: who made the change, no old value.
    assert!(e["User"].is_string() && e.get("OldValue").is_none() && e["LSN"].is_u64(), "{v}");
    let (_, v) = call(&base, "GET", "TransactionLogEntries?$filter=Cube%20eq%20'Sales'&$top=1", Value::Null);
    assert_eq!(v["value"].as_array().map(Vec::len), Some(1), "{v}");
    // A later page in log order, counted whole.
    let (_, v) =
        call(&base, "GET", "TransactionLogEntries?$filter=Cube%20eq%20'Sales'&$skip=1&$top=5&$count=true", Value::Null);
    assert_eq!(v["@odata.count"], json!(2), "{v}");
    assert_eq!(v["value"].as_array().map(Vec::len), Some(1), "{v}");
    assert_eq!(v["value"][0]["NewValue"], json!(4), "{v}");
    // An ordered page of many changes: the page a sort of all of them
    // gives, though only what can be on it is kept while the log is read.
    for batch in 0..3 {
        let updates: Vec<Value> = (0..500)
            .map(|i| json!({ "Tuple": ["North", "Units"], "Value": 1000 + (batch * 500 + i) * 7 % 1500 }))
            .collect();
        let (s, v) = call(
            &base,
            "POST",
            concat!("Cubes('Sales')/", schema_alias!(), ".UpdateCells"),
            json!({ "Updates": updates }),
        );
        assert!(s < 300, "{v}");
    }
    let (s, v) = call(
        &base,
        "GET",
        "TransactionLogEntries?$filter=Cube%20eq%20'Sales'&$orderby=NewValue%20desc,LSN&$skip=1&$top=3&$count=true",
        Value::Null,
    );
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["@odata.count"], json!(1502), "{v}");
    let page: Vec<i64> = v["value"].as_array().unwrap().iter().filter_map(|e| e["NewValue"].as_i64()).collect();
    assert_eq!(page, [2498, 2497, 2496], "{v}");
    assert!(!dir.path().join("transactions.ndjson").exists());
    let (s, v) = call(&base, "GET", "AuditLogEntries?$filter=ObjectType%20eq%20'Cube'", Value::Null);
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["value"][0]["ObjectName"], json!("Sales"), "{v}");
    assert_eq!(v["value"][0]["Description"], json!("Cube created"), "{v}");
    let (s, v) = call(&base, "GET", "Loggers", Value::Null);
    assert_eq!((s, &v["value"][0]["Name"]), (200, &json!("SalTyDB")), "{v}");
    // A document: created, filled, read, listed, deleted; a process reads it as a file.
    let (s, v) = call(
        &base,
        "POST",
        "Contents('Blobs')/Contents",
        json!({ "@odata.type": concat!("#", type_namespace!(), ".Document"), "ID": "tariffs.csv", "Name": "tariffs.csv" }),
    );
    assert_eq!(s, 201, "{v}");
    let put =
        http::put(&format!("{base}/Contents('Blobs')/Contents('tariffs.csv')/Content")).send(b"North,7\n").unwrap();
    assert_eq!(put.status(), 204);
    let got = http::get(&format!("{base}/Contents('Blobs')/Contents('tariffs.csv')/Content")).call().unwrap();
    assert_eq!(got.content_type(), "application/octet-stream");
    assert_eq!(got.into_string().unwrap(), "North,7\n");
    let (_, v) = call(&base, "GET", "Contents('Blobs')/Contents", Value::Null);
    assert_eq!((&v["value"][0]["ID"], &v["value"][0]["Size"]), (&json!("tariffs.csv"), &json!(8)), "{v}");
    assert!(dir.path().join("tariffs.csv.blb").exists());
    assert_eq!(call(&base, "DELETE", "Contents('Blobs')/Contents('tariffs.csv')", Value::Null).0, 204);
    assert_eq!(call(&base, "GET", "Contents('Blobs')/Contents('tariffs.csv')", Value::Null).0, 404);
    let (s, _) = call(
        &base,
        "POST",
        "Contents('Blobs')/Contents",
        json!({ "@odata.type": concat!("#", type_namespace!(), ".Document"), "ID": "../x" }),
    );
    assert_eq!(s, 400);
    // A startup chore runs when asked for at start.
    let (s, v) = call(
        &base,
        "POST",
        "Processes",
        json!({ "Name": "warm", "PrologProcedure": "CellPutN(42, 'Sales', 'South', 'Units');" }),
    );
    assert_eq!(s, 201, "{v}");
    let (s, v) = call(
        &base,
        "POST",
        "Chores",
        json!({ "Name": "Warm", "StartTime": "2026-01-01T00:00:00Z", "DSTSensitive": false, "Active": false, "ExecutionMode": "MultipleCommit", "Frequency": "P1DT00H00M00S", "Tasks": [{ "Process@odata.bind": "Processes('warm')", "Parameters": [] }] }),
    );
    assert_eq!(s, 201, "{v}");
    registry.run_startup_chores();
    let (_, v) = call(
        &base,
        "POST",
        "ExecuteMDX?$expand=Cells($select=Value)",
        json!({ "MDX": "SELECT {[Measure].[Measure].[Units]} ON 0, {[Region].[Region].[South]} ON 1 FROM [Sales]" }),
    );
    assert_eq!(v["Cells"][0]["Value"], json!(42), "{v}");
}

/// Behind a trusted reverse proxy wrong passwords hold off the client that
/// sent them (the address `X-Forwarded-For` names), not every client of
/// the proxy; from a sender that is no trusted proxy the header is not
/// read.
#[test]
fn wrong_passwords_hold_off_the_client_behind_a_trusted_proxy() {
    use base64::Engine;
    let auth = |pw: &str| format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("Admin:{pw}")));
    let serve = |dir: &std::path::Path, trusted: Vec<String>| {
        let mut db = DatabaseConfig::in_dir("db", dir.to_path_buf());
        db.storage.sync_mode = SyncMode::Never;
        db.security.mode = saltydb_server::config::SecurityMode::Basic;
        db.security.admin_password = ADMIN_PASSWORD.into();
        let mut config = Config { databases: vec![db], ..Default::default() };
        config.server.trusted_proxies = trusted;
        saltydb_server::testkit::serve(&config).api()
    };
    let who = |base: &str, pw: &str, client: &str| {
        send(
            base,
            "GET",
            "ActiveUser",
            &[("Authorization", auth(pw).as_str()), ("X-Forwarded-For", client)],
            Value::Null,
        )
        .status
    };
    for (trusted, other_client_let_in) in
        [(vec!["10.0.0.0/8".to_string(), "127.0.0.1".to_string()], true), (vec![], false)]
    {
        let dir = tempfile::tempdir().unwrap();
        let base = serve(dir.path(), trusted);
        assert_eq!(who(&base, ADMIN_PASSWORD, "203.0.113.5"), 200);
        for _ in 0..6 {
            assert_eq!(who(&base, "wrong", "198.51.100.7, 10.1.2.3"), 401);
        }
        // (The guesser is held off: even the right password is refused.)
        assert_eq!(who(&base, ADMIN_PASSWORD, "198.51.100.7"), 401);
        let other = who(&base, ADMIN_PASSWORD, "203.0.113.5");
        assert_eq!(other == 200, other_client_let_in, "{other}");
    }
}

/// Without `PasswordMinimumLength` configured a password has 12 characters
/// at least (a one-letter password was taken).
#[test]
fn a_password_has_twelve_characters_unless_configured() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let admin =
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("Admin:{ADMIN_PASSWORD}")));
    let user = |name: &str, pw: &str| {
        send(&base, "POST", "Users", &[("Authorization", admin.as_str())], json!({ "Name": name, "Password": pw }))
    };
    let short = user("ann", "eleven-char");
    assert_eq!(short.status, 400, "{}", short.text);
    assert!(short.text.contains("at least 12 characters"), "{}", short.text);
    assert_eq!(user("ann", "twelve-chars").status, 201);
}

/// Capabilities (`}Capabilities`) take features away from groups;
/// OperationsAdmin may read the logs; passwords have a minimum length and
/// failed logins in a row disable an account.
#[test]
fn capabilities_operations_admin_and_password_policy() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| {
        c.security.mode = saltydb_server::config::SecurityMode::Basic;
        c.security.password_minimum_length = 8;
        c.security.maximum_login_attempts = 2;
    });
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let as_user = |who: &str, method: &str, path: &str, body: Value| -> (u16, Value) {
        let a = send(&base, method, path, &[("Authorization", who)], body);
        (a.status, a.json())
    };
    assert_eq!(as_user(&admin, "GET", "ActiveSession", Value::Null).0, 200);
    small_model_as(&base, &admin);
    assert_eq!(as_user(&admin, "POST", "Groups", json!({ "Name": "Forecasters" })).0, 201);
    let (s, v) = as_user(
        &admin,
        "POST",
        "Users",
        json!({ "Name": "ann", "Password": "short", "Groups@odata.bind": ["Groups('Forecasters')"] }),
    );
    assert_eq!(s, 400, "{v}");
    let (s, v) = as_user(
        &admin,
        "POST",
        "Users",
        json!({ "Name": "ann", "Password": "long enough", "Groups@odata.bind": ["Groups('Forecasters')"] }),
    );
    assert_eq!(s, 201, "{v}");
    let (s, v) = as_user(
        &admin,
        "POST",
        "Users",
        json!({ "Name": "ops", "Password": "long enough", "Groups@odata.bind": ["Groups('OperationsAdmin')"] }),
    );
    assert_eq!(s, 201, "{v}");
    let deny = |feature: &str| {
        json!({ "Cells": [{ "Tuple@odata.bind": [
            format!("Dimensions('}}Features')/Hierarchies('}}Features')/Elements('{feature}')"),
            "Dimensions('}Permissions')/Hierarchies('}Permissions')/Elements('EXECUTE')",
            "Dimensions('}Groups')/Hierarchies('}Groups')/Elements('Forecasters')"
        ] }], "Value": "DENY" })
    };
    assert_eq!(
        as_user(&admin, "POST", concat!("Cubes('}Capabilities')/", schema_alias!(), ".Update"), deny("UseSandbox")).0,
        204
    );
    assert_eq!(
        as_user(
            &admin,
            "POST",
            concat!("Cubes('}Capabilities')/", schema_alias!(), ".Update"),
            deny("Allow Spreading")
        )
        .0,
        204
    );
    let ann = auth("ann", "long enough");
    let (s, v) = as_user(&ann, "POST", "Sandboxes", json!({ "Name": "Mine" }));
    assert!(s >= 400 && v["error"]["code"] == json!("63"), "{s} {v}");
    let spread = json!({ "Cells": [{ "Tuple@odata.bind": [
        "Dimensions('Region')/Hierarchies('Region')/Elements('North')",
        "Dimensions('Measure')/Hierarchies('Measure')/Elements('Units')"
    ] }], "Value": "P100" });
    assert_eq!(as_user(&ann, "POST", concat!("Cubes('Sales')/", schema_alias!(), ".Update"), spread).0, 403);
    // The logs: OperationsAdmin, not a planner.
    let ops = auth("ops", "long enough");
    assert_eq!(as_user(&ops, "GET", "MessageLogEntries?$top=1", Value::Null).0, 200);
    assert_eq!(as_user(&ann, "GET", "MessageLogEntries?$top=1", Value::Null).0, 403);
    // Two failed logins disable the account.
    let wrong = auth("ann", "not it at all");
    assert_eq!(as_user(&wrong, "GET", "ActiveSession", Value::Null).0, 401);
    assert_eq!(as_user(&wrong, "GET", "ActiveSession", Value::Null).0, 401);
    assert_eq!(as_user(&ann, "GET", "ActiveSession", Value::Null).0, 401);
    let (_, v) = as_user(&admin, "GET", "Users('ann')?$select=Enabled", Value::Null);
    assert_eq!(v["Enabled"], json!(false), "{v}");
}

fn small_model_as(base: &str, auth: &str) {
    for (d, names) in [("Region", vec!["North", "South"]), ("Measure", vec!["Units", "Note"])] {
        let elements: Vec<Value> = names
            .iter()
            .map(|n| json!({ "Name": n, "Type": if *n == "Note" { "String" } else { "Numeric" } }))
            .collect();
        let a = send(
            base,
            "POST",
            "Dimensions",
            &[("Authorization", auth)],
            json!({ "Name": d, "Hierarchies": [{ "Name": d, "Elements": elements }] }),
        );
        assert_eq!(a.status, 201, "{}", a.text);
    }
    let a = send(
        base,
        "POST",
        "Cubes",
        &[("Authorization", auth)],
        json!({ "Name": "Sales", "Dimensions@odata.bind": ["Dimensions('Region')", "Dimensions('Measure')"] }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
}

/// Where the passwords everyone tries first are refused: for a new user,
/// for a change of one's own, in any case of letters, however long; any
/// other password of the length asked for is taken; and nothing is refused
/// where the setting is off.
#[test]
fn passwords_everyone_tries_first_are_refused_where_asked() {
    use base64::Engine;
    let admin =
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("Admin:{ADMIN_PASSWORD}")));
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| {
        c.security.mode = saltydb_server::config::SecurityMode::Basic;
        c.security.password_minimum_length = 8;
        c.security.password_deny_common = true;
    });
    let call = |method: &str, path: &str, body: Value| send(&base, method, path, &[("Authorization", &admin)], body);
    for tried in ["password123", "PASSWORD123", "Qwerty123", "1234567890", "welcome123"] {
        let a = call("POST", "Users", json!({ "Name": "ann", "Password": tried }));
        assert_eq!(a.status, 400, "{tried}: {}", a.text);
        assert!(a.text.contains("tried first by anyone guessing"), "{}", a.text);
    }
    let a = call("POST", "Users", json!({ "Name": "ann", "Password": "a harbour of my own" }));
    assert_eq!(a.status, 201, "{}", a.text);
    assert_eq!(call("PATCH", "Users('ann')", json!({ "Password": "password123" })).status, 400);
    assert!(call("PATCH", "Users('ann')", json!({ "Password": "another quay entirely" })).status < 300);
    // (Still too short is said as too short.)
    let a = call("POST", "Users", json!({ "Name": "bo", "Password": "qwerty" }));
    assert!(a.status == 400 && a.text.contains("at least 8 characters"), "{}", a.text);
    // A process that sets one is told the same, as a minor error.
    let a = call(
        "POST",
        "ExecuteProcessWithReturn",
        json!({ "Process": { "PrologProcedure": "AssignClientPassword('ann', 'password123');" } }),
    );
    assert!(a.text.contains("HasMinorErrors") || a.text.contains("MinorErrors"), "{}", a.text);

    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| {
        c.security.mode = saltydb_server::config::SecurityMode::Basic;
        c.security.password_minimum_length = 8;
    });
    let a =
        send(&base, "POST", "Users", &[("Authorization", &admin)], json!({ "Name": "ann", "Password": "password123" }));
    assert_eq!(a.status, 201, "{}", a.text);
}

/// `Accept-Language` changes nothing: attribute values per language are
/// not kept (a deliberate deviation), and one written for a language is a
/// minor error of the process.
#[test]
fn accept_language_is_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let (s, v) = call(
        &base,
        "POST",
        "ExecuteProcessWithReturn",
        json!({ "Process": { "PrologProcedure": "AttrInsert('Region', '', 'Caption', 'A'); AttrPutS('North EN', 'Region', 'North', 'Caption'); AttrPutS('Nord', 'Region', 'North', 'Caption', 'fr');" } }),
    );
    assert_eq!((s, &v["ProcessExecuteStatusCode"]), (201, &json!("HasMinorErrors")), "{v}");
    let caption = |lang: Option<&str>| {
        let headers: Vec<(&str, &str)> = lang.iter().map(|l| ("Accept-Language", *l)).collect();
        send(
            &base,
            "GET",
            "Dimensions('Region')/Hierarchies('Region')/Elements('North')?$select=Name,Attributes",
            &headers,
            Value::Null,
        )
        .json()["Attributes"]["Caption"]
            .clone()
    };
    assert_eq!((caption(Some("fr-FR")), caption(None)), (json!("North EN"), json!("North EN")));
}

/// Application tokens: a user makes one for an application (the token is
/// shown once), the application signs in with it as the user (`Bearer`),
/// and it stops working when revoked, expired, or its user is disabled.
/// Administrators and data administrators act as another user with the
/// impersonation header, as on the reference server.
#[test]
fn application_tokens_and_impersonation() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let call = |who: &[(&str, &str)], method: &str, path: &str, body: Value| send(&base, method, path, who, body);
    for (name, groups) in [
        ("kim", json!([])),
        ("lee", json!([])),
        ("boss", json!(["Groups('ADMIN')"])),
        ("quill", json!(["Groups('DataAdmin')"])),
        ("quill2", json!(["Groups('DataAdmin')"])),
        ("keeper", json!(["Groups('SecurityAdmin')"])),
        ("watcher", json!(["Groups('OperationsAdmin')"])),
    ] {
        let a = call(
            &[("Authorization", &admin)],
            "POST",
            "Users",
            json!({ "Name": name, "Password": "pw-of-some-length", "Groups@odata.bind": groups }),
        );
        assert_eq!(a.status, 201, "{}", a.text);
    }
    let kim = auth("kim", "pw-of-some-length");
    let lee = auth("lee", "pw-of-some-length");
    let who = |headers: &[(&str, &str)]| {
        let a = call(headers, "GET", "ActiveUser?$select=Name", Value::Null);
        (a.status, a.json()["Name"].clone())
    };

    // Made by its user; the secret is in the answer once.
    let made = call(
        &[("Authorization", &kim)],
        "POST",
        "ActiveUser/saltydb.CreateApiToken",
        json!({ "Name": "nightly import" }),
    );
    assert_eq!(made.status, 201, "{}", made.text);
    let made = made.json();
    let token = made["Token"].as_str().unwrap().to_string();
    assert!(token.starts_with("sdb_") && token.len() > 40, "{token}");
    let bearer = format!("Bearer {token}");
    assert_eq!(who(&[("Authorization", &bearer)]), (200, json!("kim")));
    let listed = call(&[("Authorization", &kim)], "GET", "ActiveUser/saltydb.ApiTokens", Value::Null).json();
    assert_eq!(listed["value"].as_array().unwrap().len(), 1);
    assert_eq!(listed["value"][0]["Name"], json!("nightly import"));
    assert!(listed["value"][0].get("Token").is_none() && listed["value"][0].get("Hash").is_none(), "{listed}");
    // Another user's tokens are not anyone's business but a security admin's
    // (to anyone else that user is not there).
    let a = call(&[("Authorization", &lee)], "GET", "Users('kim')/saltydb.ApiTokens", Value::Null);
    assert_eq!(a.status, 404, "{}", a.text);
    let a = call(&[("Authorization", &lee)], "POST", "Users('kim')/saltydb.CreateApiToken", json!({ "Name": "x" }));
    assert_eq!(a.status, 404, "{}", a.text);
    assert_eq!(call(&[("Authorization", &admin)], "GET", "Users('kim')/saltydb.ApiTokens", Value::Null).status, 200);
    // A wrong token is no sign-in; nor is one revoked.
    assert_eq!(who(&[("Authorization", "Bearer sdb_not-a-real-token")]).0, 401);
    let a =
        call(&[("Authorization", &admin)], "POST", "Users('kim')/saltydb.RevokeApiToken", json!({ "ID": made["ID"] }));
    assert_eq!(a.status, 204, "{}", a.text);
    assert_eq!(who(&[("Authorization", &bearer)]).0, 401);
    // Expired.
    let short = call(
        &[("Authorization", &kim)],
        "POST",
        "ActiveUser/saltydb.CreateApiToken",
        json!({ "Name": "brief", "ExpiresInDays": 0.000_000_1 }),
    )
    .json();
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(who(&[("Authorization", &format!("Bearer {}", short["Token"].as_str().unwrap()))]).0, 401);
    // Its user disabled.
    let lees =
        call(&[("Authorization", &admin)], "POST", "Users('lee')/saltydb.CreateApiToken", json!({ "Name": "for lee" }))
            .json();
    let lee_bearer = format!("Bearer {}", lees["Token"].as_str().unwrap());
    assert_eq!(who(&[("Authorization", &lee_bearer)]), (200, json!("lee")));
    assert_eq!(call(&[("Authorization", &admin)], "PATCH", "Users('lee')", json!({ "Enabled": false })).status, 200);
    assert_eq!(who(&[("Authorization", &lee_bearer)]).0, 401);
    assert_eq!(call(&[("Authorization", &admin)], "PATCH", "Users('lee')", json!({ "Enabled": true })).status, 200);

    // Impersonation: an administrator acts as a user.
    assert_eq!(
        who(&[("Authorization", &admin), (saltydb_server::compat::IMPERSONATE_HEADER, "kim")]),
        (200, json!("kim"))
    );
    assert_eq!(
        who(&[("Authorization", &admin), (saltydb_server::compat::IMPERSONATE_HEADER, "")]),
        (200, json!("Admin"))
    );
    let a = call(
        &[("Authorization", &admin), (saltydb_server::compat::IMPERSONATE_HEADER, "nobody")],
        "GET",
        "ActiveUser",
        Value::Null,
    );
    assert!(a.status == 400 && a.text.contains("does not exist"), "{} {}", a.status, a.text);
    let a = call(
        &[("Authorization", &kim), (saltydb_server::compat::IMPERSONATE_HEADER, "lee")],
        "GET",
        "ActiveUser",
        Value::Null,
    );
    assert!(a.status == 403 && a.text.contains("administrator"), "{} {}", a.status, a.text);
    let a = call(
        &[("Authorization", &admin), (saltydb_server::compat::IMPERSONATE_HEADER, "boss")],
        "GET",
        "ActiveUser",
        Value::Null,
    );
    assert!(a.status == 403 && a.text.contains("insufficient rights"), "{} {}", a.status, a.text);
    // With a token too.
    let boss = auth("boss", "pw-of-some-length");
    let bt =
        call(&[("Authorization", &boss)], "POST", "ActiveUser/saltydb.CreateApiToken", json!({ "Name": "admin tool" }))
            .json();
    let boss_bearer = format!("Bearer {}", bt["Token"].as_str().unwrap());
    assert_eq!(
        who(&[("Authorization", &boss_bearer), (saltydb_server::compat::IMPERSONATE_HEADER, "lee")]),
        (200, json!("lee"))
    );

    // A data administrator may too, but not as a user with rights it does
    // not have; administrators act as any administrator but a full one.
    let as_ = |caller: &str, target: &str| {
        let a = call(
            &[
                ("Authorization", &auth(caller, "pw-of-some-length")),
                (saltydb_server::compat::IMPERSONATE_HEADER, target),
            ],
            "GET",
            "ActiveUser?$select=Name",
            Value::Null,
        );
        (a.status, if a.status == 200 { a.json()["Name"].as_str().unwrap_or_default().to_string() } else { a.text })
    };
    assert_eq!(as_("quill", "kim"), (200, "kim".to_string()));
    assert_eq!(as_("quill", "quill2"), (200, "quill2".to_string()));
    assert_eq!(as_("quill", "watcher"), (200, "watcher".to_string()));
    for target in ["keeper", "boss", "Admin"] {
        let (status, text) = as_("quill", target);
        assert!(status == 403 && text.contains("insufficient rights"), "{target}: {status} {text}");
    }
    assert_eq!(as_("boss", "keeper"), (200, "keeper".to_string()));
    assert_eq!(as_("boss", "quill"), (200, "quill".to_string()));
    for caller in ["keeper", "watcher"] {
        let (status, text) = as_(caller, "kim");
        assert!(status == 403 && text.contains("(data-)administrator"), "{caller}: {status} {text}");
    }
}

/// A key pair as an identity provider has it: the signing key, and the key
/// set it publishes.
fn provider_key(kid: &str) -> (jsonwebtoken::EncodingKey, Value) {
    use base64::Engine;
    use ring::signature::KeyPair;
    let rng = ring::rand::SystemRandom::new();
    let alg = &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING;
    let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
    let pair = ring::signature::EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap();
    let point = pair.public_key().as_ref();
    assert_eq!((point.len(), point[0]), (65, 4));
    let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    let jwk = json!({ "kty": "EC", "crv": "P-256", "use": "sig", "alg": "ES256", "kid": kid, "x": b64(&point[1..33]), "y": b64(&point[33..]) });
    (jsonwebtoken::EncodingKey::from_ec_der(pkcs8.as_ref()), jwk)
}

fn signed(key: &jsonwebtoken::EncodingKey, kid: &str, claims: Value) -> String {
    saltydb_server::jwt::install();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
    header.kid = Some(kid.into());
    format!("Bearer {}", jsonwebtoken::encode(&header, &claims, key).unwrap())
}

fn in_an_hour() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 3600
}

/// Bearer tokens of an identity provider: verified against its published
/// keys, its issuer and this audience; the user is made at the first
/// sign-in, with the token's groups that exist here, named by its subject;
/// and the requests of a token share one session.
#[test]
fn bearer_tokens_of_an_identity_provider() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let keys = dir.path().join("keys.json");
    let (key, jwk) = provider_key("k1");
    let (stranger, _) = provider_key("k1");
    std::fs::write(&keys, json!({ "keys": [jwk] }).to_string()).unwrap();
    let data = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(data.path(), |c| {
        c.security.mode = saltydb_server::config::SecurityMode::Mixed;
        c.security.oauth = Some(saltydb_server::config::OAuthConfig {
            issuer: "https://id.example.test".into(),
            audience: "cubes".into(),
            jwks_file: Some(keys.clone()),
            administrator_groups_from_token: true,
            ..Default::default()
        });
    });
    let admin =
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("Admin:{ADMIN_PASSWORD}")));
    let call =
        |auth: &str, method: &str, path: &str, body: Value| send(&base, method, path, &[("Authorization", auth)], body);
    let who = |auth: &str| {
        let a = call(auth, "GET", "ActiveUser?$select=Name&$expand=Groups($select=Name)", Value::Null);
        (a.status, a.json())
    };
    let claims = |user: &str, groups: Value| json!({ "iss": "https://id.example.test", "aud": "cubes", "exp": in_an_hour(), "sub": user, "preferred_username": format!("{user} (renamed)"), "groups": groups });
    assert_eq!(call(&admin, "POST", "Groups", json!({ "Name": "tide-watchers" })).status, 201);

    // Signed in, and made a user, by the token alone.
    let dana = signed(&key, "k1", claims("dana", json!(["tide-watchers", "not a group here"])));
    let (status, me) = who(&dana);
    assert_eq!(status, 200, "{me}");
    assert_eq!(me["Name"], json!("dana"));
    assert_eq!(call(&admin, "GET", "Users('dana')", Value::Null).status, 200);
    // Not an administrator: the token's groups that exist here, no more.
    let a = call(&dana, "POST", "Groups", json!({ "Name": "mine" }));
    assert!(
        a.status >= 400 && a.json()["error"]["message"] == json!("ObjectSecurityNoAdminRights"),
        "{} {}",
        a.status,
        a.text
    );
    let boss = signed(&key, "k1", claims("erin", json!("ADMIN")));
    assert_eq!(call(&boss, "POST", "Groups", json!({ "Name": "kite-flyers" })).status, 201);

    // One session however many requests the token makes.
    for _ in 0..5 {
        assert_eq!(who(&dana).0, 200);
    }
    let sessions = call(&boss, "GET", "Sessions?$expand=User($select=Name)", Value::Null).json();
    let of =
        |name: &str| sessions["value"].as_array().unwrap().iter().filter(|s| s["User"]["Name"] == json!(name)).count();
    assert_eq!((of("dana"), of("erin")), (1, 1), "{sessions}");

    // Not this provider's, not for here, past its time, or another's key.
    let mut wrong = claims("dana", json!([]));
    wrong["iss"] = json!("https://elsewhere.example.test");
    assert_eq!(who(&signed(&key, "k1", wrong)).0, 401);
    let mut wrong = claims("dana", json!([]));
    wrong["aud"] = json!("another service");
    assert_eq!(who(&signed(&key, "k1", wrong)).0, 401);
    let mut wrong = claims("dana", json!([]));
    wrong["exp"] = json!(in_an_hour() - 7200);
    assert_eq!(who(&signed(&key, "k1", wrong)).0, 401);
    assert_eq!(who(&signed(&stranger, "k1", claims("dana", json!(["ADMIN"])))).0, 401);
    assert_eq!(who("Bearer not.a.token").0, 401);
    let mut nameless = claims("dana", json!([]));
    nameless.as_object_mut().unwrap().remove("sub");
    // (The user is the token's subject by default: a name the provider
    // lets its users change, `preferred_username`, is not taken for it.)
    assert_eq!(who(&signed(&key, "k1", nameless)).0, 401);

    // A disabled user's token is no sign-in.
    assert_eq!(call(&admin, "PATCH", "Users('dana')", json!({ "Enabled": false })).status, 200);
    assert_eq!(who(&dana).0, 401);

    // Keys rotate: a token naming a new key has them read again.
    let (next, jwk2) = provider_key("k2");
    std::fs::write(&keys, json!({ "keys": [jwk2] }).to_string()).unwrap();
    assert_eq!(who(&signed(&next, "k2", claims("erin", json!([])))).0, 200);
    // (Not at every such token: the keys were read a moment ago.)
    assert_eq!(who(&signed(&key, "k9", claims("dana", json!([])))).0, 401, "a key the provider does not publish");
    assert_eq!(who(&signed(&key, "k1", claims("erin", json!([])))).0, 401, "a key no longer published");
}

/// Where users are not made at sign-in, a token of someone unknown is
/// refused; and tokens are not taken at all where only passwords are.
#[test]
fn bearer_tokens_of_unknown_users() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let keys = dir.path().join("keys.json");
    let (key, jwk) = provider_key("k1");
    std::fs::write(&keys, json!({ "keys": [jwk] }).to_string()).unwrap();
    let oauth = saltydb_server::config::OAuthConfig {
        jwks_file: Some(keys.clone()),
        auto_create_users: false,
        username_claim: "email".into(),
        issuer: "https://id.example.test".into(),
        audience: "cubes".into(),
        ..Default::default()
    };
    let admin =
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("Admin:{ADMIN_PASSWORD}")));
    let claims = |user: &str| json!({ "iss": "https://id.example.test", "aud": "cubes", "exp": in_an_hour(), "email": user, "groups": ["ADMIN"] });
    let token = |user: &str| signed(&key, "k1", claims(user));

    let data = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(data.path(), |c| {
        c.security.mode = saltydb_server::config::SecurityMode::Mixed;
        c.security.oauth = Some(oauth.clone());
    });
    let who = |auth: &str| send(&base, "GET", "ActiveUser?$select=Name", &[("Authorization", auth)], Value::Null);
    assert_eq!(who(&token("finn")).status, 401);
    let a = send(&base, "POST", "Users", &[("Authorization", &admin)], json!({ "Name": "finn" }));
    assert_eq!(a.status, 201, "{}", a.text);
    assert_eq!(who(&token("FINN")).json()["Name"], json!("finn"));
    // The token's claim does not make an administrator of its user (not
    // unless the configuration says a provider's groups may).
    let a = send(&base, "POST", "Groups", &[("Authorization", &token("finn"))], json!({ "Name": "mine" }));
    assert!(a.status >= 400, "{} {}", a.status, a.text);
    // A user with a password here is not the provider's account of that
    // name: the administrator least of all.
    assert_eq!(who(&admin).status, 200);
    assert_eq!(who(&token("Admin")).status, 401);
    // Signed with the key's name left out where there is one key: taken;
    // signed with a shared secret, or an algorithm not listed: not.
    saltydb_server::jwt::install();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    header.kid = Some("k1".into());
    let secret = jsonwebtoken::EncodingKey::from_secret(b"published, so no secret at all").unwrap();
    let forged = format!("Bearer {}", jsonwebtoken::encode(&header, &claims("finn"), &secret).unwrap());
    assert_eq!(who(&forged).status, 401);

    let data = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(data.path(), |c| {
        c.security.mode = saltydb_server::config::SecurityMode::Basic;
        c.security.oauth = Some(oauth.clone());
    });
    let who = |auth: &str| send(&base, "GET", "ActiveUser?$select=Name", &[("Authorization", auth)], Value::Null);
    assert_eq!(who(&admin).status, 200);
    assert_eq!(who(&token("Admin")).status, 401);
}

/// `saltydb.AddElements` adds elements and edges to a hierarchy that has
/// some, in one change; `saltydb.RuleWarnings` lists the statements of a
/// cube's rules that are likely not what was meant.
#[test]
fn elements_added_in_bulk_and_rule_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let add =
        |body: Value| send(&base, "POST", "Dimensions('Region')/Hierarchies('Region')/saltydb.AddElements", &[], body);
    let a = add(json!({
        "Elements": [{ "Name": "East" }, { "Name": "All", "Type": "Consolidated" }],
        "Edges": [
            { "ParentName": "All", "ComponentName": "North" },
            { "ParentName": "All", "ComponentName": "South", "Weight": -1 },
            { "ParentName": "All", "ComponentName": "East" },
        ],
    }));
    assert_eq!(a.status, 204, "{}", a.text);
    let (_, list) =
        call(&base, "GET", "Dimensions('Region')/Hierarchies('Region')/Elements?$select=Name,Type", Value::Null);
    let names: Vec<(&str, &str)> = list["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["Name"].as_str().unwrap(), e["Type"].as_str().unwrap()))
        .collect();
    assert_eq!(names, [("North", "Numeric"), ("South", "Numeric"), ("East", "Numeric"), ("All", "Consolidated")]);
    let (_, edges) = call(&base, "GET", "Dimensions('Region')/Hierarchies('Region')/Edges", Value::Null);
    let edges: Vec<(&str, f64)> = edges["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["ComponentName"].as_str().unwrap(), e["Weight"].as_f64().unwrap()))
        .collect();
    assert_eq!(edges, [("North", 1.0), ("South", -1.0), ("East", 1.0)]);
    // All of it or none: an edge to an element that is not there.
    let a = add(
        json!({ "Elements": [{ "Name": "West" }], "Edges": [{ "ParentName": "All", "ComponentName": "Nowhere" }] }),
    );
    assert!(a.status >= 400 && a.status < 500, "{} {}", a.status, a.text);
    assert_eq!(call(&base, "GET", "Dimensions('Region')/Hierarchies('Region')/Elements('West')", Value::Null).0, 404);
    assert!(add(json!({ "Elements": [{ "Type": "Numeric" }] })).status >= 400);
    assert_eq!(add(json!({})).status, 204, "nothing to add");

    // No rules: no warnings.
    let warnings = || call(&base, "POST", "Cubes('Sales')/saltydb.RuleWarnings", Value::Null);
    assert_eq!(warnings(), (200, json!({ "value": [] })));
    // A leaf statement reading the dimension only through a total of it.
    let rules = "SKIPCHECK;\n['Units', 'East'] = N: ['North'] * 2;\n['Units'] = N: ['All'] \\ 2;\n";
    let (s, _) = call(&base, "PATCH", "Cubes('Sales')", json!({ "Rules": rules }));
    assert!(s == 200 || s == 204, "{s}");
    let (s, w) = warnings();
    assert_eq!(s, 200);
    let w = w["value"].as_array().unwrap();
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!(w[0]["LineNumber"], json!(3));
    assert!(w[0]["Message"].as_str().unwrap().contains("'All' of Region"), "{}", w[0]);
    assert_eq!(call(&base, "POST", "Cubes('Nowhere')/saltydb.RuleWarnings", Value::Null).0, 404);
}

/// `saltydb.StorageAdvice`: the bytes a cell would take with the cube's
/// dimensions in each other order, fewest first, the order as it is marked;
/// nothing changes.
#[test]
fn storage_advice_weighs_the_orders_of_a_cubes_dimensions() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let mut write = json!({ "Cells": [{ "Tuple@odata.bind": [
        "Dimensions('Region')/Hierarchies('Region')/Elements('North')",
        "Dimensions('Measure')/Hierarchies('Measure')/Elements('Units')"
    ] }] });
    write["Value"] = json!(5);
    assert_eq!(call(&base, "POST", concat!("Cubes('Sales')/", schema_alias!(), ".Update"), write).0, 204);
    let (s, advice) = call(&base, "POST", "Cubes('Sales')/saltydb.StorageAdvice", Value::Null);
    assert_eq!(s, 200, "{advice}");
    assert!(advice["BytesPerCell"].as_f64().unwrap() > 0.0, "{advice}");
    let orders = advice["value"].as_array().unwrap();
    assert_eq!(orders.len(), 2, "{advice}");
    let current: Vec<&Value> = orders.iter().filter(|o| o["Current"] == json!(true)).collect();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["Dimensions"], json!(["Region", "Measure"]));
    let bytes: Vec<f64> = orders.iter().map(|o| o["BytesPerCell"].as_f64().unwrap()).collect();
    assert!(bytes[0] <= bytes[1], "{advice}");
    assert_eq!(call(&base, "POST", "Cubes('Nowhere')/saltydb.StorageAdvice", Value::Null).0, 404);
}

/// A page of another site cannot change anything through its visitor's
/// browser: a request that names another origin is refused unless the
/// configuration allows that origin; reads, and programs (which name none),
/// are answered.
#[test]
fn requests_from_pages_of_other_sites_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let host = base.trim_start_matches("http://").split('/').next().unwrap().to_string();
    let own = format!("http://{host}");
    let group = |origin: Option<&str>, name: &str| {
        let headers: Vec<(&str, &str)> = origin.map(|o| ("Origin", o)).into_iter().collect();
        send(&base, "POST", "Dimensions", &headers, json!({ "Name": name })).status
    };
    assert_eq!(group(None, "d1"), 201);
    assert_eq!(group(Some(&own), "d2"), 201);
    assert_eq!(group(Some(&format!("HTTP://{}/", host.to_uppercase())), "d3"), 201);
    for foreign in
        ["http://elsewhere.example", "null", &format!("http://{host}.elsewhere.example"), "https://127.0.0.1:1"]
    {
        assert_eq!(group(Some(foreign), "d4"), 403, "{foreign}");
        for method in ["PATCH", "DELETE", "PUT"] {
            let a = send(&base, method, "Dimensions('Region')", &[("Origin", foreign)], json!({ "Name": "Region" }));
            assert_eq!(a.status, 403, "{method} {foreign}");
        }
        assert_eq!(send(&base, "GET", "Dimensions('Region')", &[("Origin", foreign)], Value::Null).status, 200);
    }
    assert_eq!(call(&base, "GET", "Dimensions('d4')", Value::Null).0, 404);
    assert_eq!(call(&base, "GET", "Dimensions('Region')", Value::Null).0, 200);
}

/// A request refused before its body is read is still answered, and so is
/// the next request on its connection: the body is read and thrown away
/// first (or the connection said to close). Left unread, the connection
/// was closed under a client that took it to be open, and on Windows the
/// close could take the refusal or the next request with it: "an
/// established connection was aborted".
#[test]
fn requests_refused_before_their_bodies_are_answered() {
    fn lost(base: &str, root: &str, cases: &[(Option<(&str, &str)>, bool, u16)], rounds: usize) -> Vec<String> {
        let mut lost = Vec::new();
        for i in 0..rounds {
            let (header, own_path, want) = cases[i % cases.len()];
            // (Small bodies and bodies of a few packets: the refusal is
            // decided on the headers, before the rest has come.)
            let body = json!({ "Name": "x".repeat(if i % 2 == 0 { 8 } else { 20_000 }) }).to_string();
            let url = if own_path { format!("{base}/Dimensions") } else { format!("{root}/nothing/here") };
            let mut all = vec![("Content-Type", "application/json")];
            all.extend(header);
            match http::send("PATCH", &url, &all, Some(body.as_bytes())) {
                Ok(r) if r.code() == want => {}
                Ok(r) => lost.push(format!("{i}: {} for {want}", r.code())),
                Err(e) => lost.push(format!("{i}: {e} for {want}")),
            }
        }
        lost
    }
    // Without security, on several threads at once, each refusal followed
    // by another request on the client's kept connections.
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let root: String = base.splitn(4, '/').take(3).collect::<Vec<_>>().join("/");
    let cases = [(Some(("Origin", "http://elsewhere.example")), true, 403), (None, false, 404)];
    let all: Vec<String> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..8).map(|_| s.spawn(|| lost(&base, &root, &cases, 400))).collect();
        threads.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    assert!(all.is_empty(), "{} of 3,200 requests lost: {:?}", all.len(), &all[..all.len().min(5)]);
    // Refused for want of credentials.
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let lost = lost(&base, &root, &[(None, true, 401)], 200);
    assert!(lost.is_empty(), "{} of 200 requests lost: {:?}", lost.len(), &lost[..lost.len().min(5)]);
}

/// A refusal sent before the request's body has come either reads the
/// body and keeps the connection, or says the connection closes: the
/// client is never left holding a connection the server has dropped (its
/// next request on it was aborted).
#[test]
fn a_refusal_before_the_body_says_whether_the_connection_stays() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let authority = base.trim_start_matches("http://").split('/').next().unwrap().to_string();
    let path = format!("/{}/Dimensions", base.splitn(4, '/').nth(3).unwrap());
    let read_answer = |s: &mut std::net::TcpStream| -> String {
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = s.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&got);
            if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                let len = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())
                    })
                    .unwrap_or(0usize);
                if rest.len() >= len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&got).into_owned()
    };
    for body_after in [false, true] {
        let mut s = std::net::TcpStream::connect(&authority).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        let body = "{\"Name\":\"Region\"}";
        let head = format!(
            "PATCH {path} HTTP/1.1\r\nHost: {authority}\r\nOrigin: http://elsewhere.example\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        s.write_all(head.as_bytes()).unwrap();
        if !body_after {
            // (The head alone, the body late: the refusal is sent first.)
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let answer = if body_after {
            s.write_all(body.as_bytes()).unwrap();
            read_answer(&mut s)
        } else {
            let a = read_answer(&mut s);
            let _ = s.write_all(body.as_bytes());
            a
        };
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
        let closes = answer.to_ascii_lowercase().contains("connection: close");
        // The next request on the connection: answered, unless the refusal
        // said it closes.
        let next = format!("GET {path}?$top=1 HTTP/1.1\r\nHost: {authority}\r\n\r\n");
        let sent = s.write_all(next.as_bytes()).is_ok();
        let second = if sent { read_answer(&mut s) } else { String::new() };
        assert!(
            closes || second.starts_with("HTTP/1.1 200"),
            "body {}: the refusal kept the connection, which then did not answer: {second:?}",
            if body_after { "with the head" } else { "after the refusal" }
        );
    }
}

/// A security administrator manages users and groups, but not the
/// administrators: it cannot make itself or anyone one, nor take an
/// administrator's place by its password, a token, its groups or its account.
#[test]
fn administrators_are_out_of_a_security_administrators_reach() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let call =
        |who: &str, method: &str, path: &str, body: Value| send(&base, method, path, &[("Authorization", who)], body);
    for (name, groups) in
        [("boss", json!(["Groups('ADMIN')"])), ("keeper", json!(["Groups('SecurityAdmin')"])), ("kim", json!([]))]
    {
        let a = call(
            &admin,
            "POST",
            "Users",
            json!({ "Name": name, "Password": "a-long-password", "Groups@odata.bind": groups }),
        );
        assert_eq!(a.status, 201, "{}", a.text);
    }
    let keeper = auth("keeper", "a-long-password");
    let refused =
        |a: Answer, what: &str| assert!(a.status == 403 || a.status == 400, "{what}: {} {}", a.status, a.text);
    // What it may: users and groups that are no administrators'.
    assert_eq!(call(&keeper, "POST", "Groups", json!({ "Name": "Stevedores" })).status, 201);
    let a = call(&keeper, "PATCH", "Users('kim')", json!({ "Groups@odata.bind": ["Groups('Stevedores')"] }));
    assert!(a.status < 300, "{} {}", a.status, a.text);
    assert!(call(&keeper, "PATCH", "Users('kim')", json!({ "Password": "another-long-one" })).status < 300);
    assert_eq!(call(&keeper, "POST", "Users('kim')/saltydb.CreateApiToken", json!({ "Name": "t" })).status, 201);
    // What it may not.
    for (who, groups) in [
        ("keeper", json!(["Groups('ADMIN')", "Groups('SecurityAdmin')"])),
        ("kim", json!(["Groups('ADMIN')"])),
        ("boss", json!([])),
    ] {
        refused(call(&keeper, "PATCH", &format!("Users('{who}')"), json!({ "Groups@odata.bind": groups })), who);
    }
    refused(call(&keeper, "PATCH", "Users('boss')", json!({ "Password": "mine now, all of it" })), "password");
    refused(call(&keeper, "PATCH", "Users('boss')", json!({ "Enabled": false })), "disable");
    refused(call(&keeper, "POST", "Users('boss')/saltydb.CreateApiToken", json!({ "Name": "t" })), "token");
    refused(call(&keeper, "DELETE", "Users('boss')", Value::Null), "delete");
    refused(
        call(
            &keeper,
            "POST",
            concat!("Cubes('%7DClientGroups')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": ["Dimensions('}Clients')/Hierarchies('}Clients')/Elements('keeper')", "Dimensions('}Groups')/Hierarchies('}Groups')/Elements('ADMIN')"] }], "Value": "ADMIN" }),
        ),
        "membership as a cell",
    );
    // Nothing of it took: boss signs in as before, keeper is no administrator.
    assert_eq!(call(&auth("boss", "a-long-password"), "POST", "Dimensions", json!({ "Name": "d1" })).status, 201);
    refused(call(&keeper, "POST", "Dimensions", json!({ "Name": "d2" })), "model change");
    // An administrator still may all of it.
    assert!(call(&admin, "PATCH", "Users('kim')", json!({ "Groups@odata.bind": ["Groups('ADMIN')"] })).status < 300);
    assert_eq!(call(&admin, "DELETE", "Users('boss')", Value::Null).status, 204);
    // The configured administrator is made at its first sign-in while there
    // is no administrator, not again once there are others: deleted (by
    // kim, an administrator now), its configured password signs nobody in.
    let kim = auth("kim", "another-long-one");
    assert_eq!(call(&kim, "DELETE", "Users('Admin')", Value::Null).status, 204);
    assert_eq!(call(&admin, "GET", "Dimensions", Value::Null).status, 401);
    assert_eq!(call(&kim, "GET", "Users('Admin')", Value::Null).status, 404);
}

/// A session is its user's as the user is now: an administrator taken out
/// of the administrators is none in the session opened before, and a user
/// disabled or deleted has no session left.
#[test]
fn sessions_follow_what_their_user_may_do_now() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let as_admin =
        |method: &str, path: &str, body: Value| send(&base, method, path, &[("Authorization", &admin)], body);
    let made = as_admin(
        "POST",
        "Users",
        json!({ "Name": "bo", "Password": "a-long-password", "Groups@odata.bind": ["Groups('ADMIN')"] }),
    );
    assert_eq!(made.status, 201, "{}", made.text);
    // bo signs in once; from then on the session's cookie alone.
    let signed_in = http::get(&format!("{base}/Dimensions"))
        .header("Authorization", &auth("bo", "a-long-password"))
        .call()
        .unwrap();
    let cookie = signed_in.header("Set-Cookie").expect("a session").split(';').next().unwrap().to_string();
    assert!(signed_in.header("Set-Cookie").unwrap().contains("SameSite=Strict"));
    let with_session = |method: &str, path: &str, body: Value| send(&base, method, path, &[("Cookie", &cookie)], body);
    assert_eq!(with_session("POST", "Dimensions", json!({ "Name": "d1" })).status, 201);
    // No administrator any more: the session is an ordinary user's.
    let demoted = as_admin("PATCH", "Users('bo')", json!({ "Groups@odata.bind": [] }));
    assert!(demoted.status < 300, "{} {}", demoted.status, demoted.text);
    let refused = with_session("POST", "Dimensions", json!({ "Name": "d2" }));
    assert!(refused.status == 403 || refused.status == 400, "{} {}", refused.status, refused.text);
    assert_eq!(as_admin("GET", "Dimensions('d2')", Value::Null).status, 404);
    assert_eq!(with_session("GET", "Dimensions('d1')", Value::Null).status, 200);
    // Made one again.
    let promoted = as_admin("PATCH", "Users('bo')", json!({ "Groups@odata.bind": ["Groups('ADMIN')"] }));
    assert!(promoted.status < 300, "{}", promoted.text);
    assert_eq!(with_session("POST", "Dimensions", json!({ "Name": "d3" })).status, 201);
    // Disabled: no session. Enabled again: a new sign-in is needed.
    assert_eq!(as_admin("PATCH", "Users('bo')", json!({ "Enabled": false })).status, 200);
    assert_eq!(with_session("GET", "Dimensions('d1')", Value::Null).status, 401);
    assert_eq!(as_admin("PATCH", "Users('bo')", json!({ "Enabled": true })).status, 200);
    assert_eq!(with_session("GET", "Dimensions('d1')", Value::Null).status, 401);
    // Deleted: the same for a session opened since.
    let again = http::get(&format!("{base}/Dimensions"))
        .header("Authorization", &auth("bo", "a-long-password"))
        .call()
        .unwrap();
    let cookie = again.header("Set-Cookie").expect("a session").split(';').next().unwrap().to_string();
    let with_session = |path: &str| send(&base, "GET", path, &[("Cookie", &cookie)], Value::Null);
    assert_eq!(with_session("Dimensions('d1')").status, 200);
    assert_eq!(as_admin("DELETE", "Users('bo')", Value::Null).status, 204);
    assert_eq!(with_session("Dimensions('d1')").status, 401);
}

/// The result of a request answered later is its sender's: another user is
/// told there is none. Documents are listed and read by those who may put
/// them there.
#[test]
fn async_results_and_documents_are_not_everyones() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let (admin, other) = (auth("Admin", ADMIN_PASSWORD), auth("ada", "a-long-password"));
    let as_user = |who: &str, method: &str, path: &str, extra: &[(&str, &str)], body: Value| {
        let mut headers = vec![("Authorization", who)];
        headers.extend_from_slice(extra);
        send(&base, method, path, &headers, body)
    };
    assert_eq!(
        as_user(&admin, "POST", "Users", &[], json!({ "Name": "ada", "Password": "a-long-password" })).status,
        201
    );
    let started = as_user(&admin, "GET", "Users", &[("Prefer", "respond-async")], Value::Null);
    assert_eq!(started.status, 202, "{}", started.text);
    let location = started.location.expect("location");
    let wait = |who: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let a = as_user(who, "GET", &location, &[("Accept", "application/json")], Value::Null);
            if a.status != 202 {
                break a;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    assert_eq!(wait(&other).status, 404);
    // The members of a group, to a user who does not manage security: oneself.
    let members = |who: &str| {
        let a = as_user(who, "GET", "Groups('ADMIN')/Users?$select=Name", &[], Value::Null);
        a.json()["value"].as_array().map(|v| v.len())
    };
    assert_eq!(members(&admin), Some(1));
    assert_eq!(members(&other), Some(0));
    assert_eq!(as_user(&other, "DELETE", &location, &[], Value::Null).status, 404);
    let mine = wait(&admin);
    assert_eq!(mine.status, 200, "{}", mine.text);
    assert!(mine.text.contains("ada"));

    // A document of the administrator's.
    let made = as_user(
        &admin,
        "POST",
        "Contents('Blobs')/Contents",
        &[],
        json!({ "@odata.type": concat!("#", type_namespace!(), ".Document"), "ID": "ledger.csv", "Name": "ledger.csv" }),
    );
    assert!(made.status == 201, "{} {}", made.status, made.text);
    let listed = |who: &str| as_user(who, "GET", "Contents('Blobs')/Contents", &[], Value::Null);
    assert_eq!(listed(&admin).json()["value"].as_array().map(Vec::len), Some(1));
    assert_eq!(listed(&other).json()["value"].as_array().map(Vec::len), Some(0), "{}", listed(&other).text);
    for path in ["Contents('Blobs')/Contents('ledger.csv')", "Contents('Blobs')/Contents('ledger.csv')/Content"] {
        assert_eq!(as_user(&admin, "GET", path, &[], Value::Null).status, 200, "{path}");
        assert_eq!(as_user(&other, "GET", path, &[], Value::Null).status, 403, "{path}");
    }
}

/// Without metadata an entity shows no tag, and only what is selected of it
/// is worked out: the response is the one with metadata, less its tags and
/// ids, whatever is selected or expanded.
#[test]
fn responses_without_metadata_are_the_same_less_their_tags() {
    fn bare(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(
                m.iter()
                    .filter(|(k, _)| *k != "@odata.etag" && *k != "@odata.id")
                    .map(|(k, v)| (k.clone(), bare(v)))
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.iter().map(bare).collect()),
            other => other.clone(),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let (s, _) = call(
        &base,
        "PATCH",
        "Cubes('Sales')",
        json!({ "Rules": "SKIPCHECK;
['Units', 'South'] = N: 2;
" }),
    );
    assert!(s == 200 || s == 204);
    for path in [
        "Dimensions",
        "Dimensions?$select=Name",
        "Dimensions?$select=UniqueName,Attributes/Caption",
        "Dimensions('Region')?$expand=Hierarchies($select=Name,Cardinality;$expand=Elements($select=Name,Type))",
        "Dimensions('Region')?$select=AllLeavesHierarchyName&$expand=Hierarchies($expand=Elements,Levels($select=Cardinality))",
        "Dimensions('Region')/Hierarchies('Region')?$select=Structure",
        "Dimensions('Region')/Hierarchies('Region')/Elements?$select=Level,Index,Attributes",
        "Dimensions('Region')/Hierarchies('Region')/Elements('North')?$select=UniqueName",
        "Dimensions('Region')/Hierarchies('Region')/Elements('North')",
        "Cubes",
        "Cubes?$select=Name,LastDataUpdate",
        "Cubes('Sales')?$select=Rules",
        "Cubes('Sales')?$select=Name&$expand=Dimensions($select=Name)",
        "Cubes?$filter=Name eq 'Sales'&$select=LastSchemaUpdate",
        "Cubes?$orderby=Name desc&$select=Attributes",
    ] {
        let with = send(&base, "GET", path, &[], Value::Null);
        let none = format!("{path}{}$format=application/json;odata.metadata=none", if path.contains('?') { '&' } else { '?' });
        let without = send(&base, "GET", &none, &[], Value::Null);
        assert_eq!((with.status, without.status), (200, 200), "{path}: {} {}", with.text, without.text);
        assert_eq!(without.json(), bare(&with.json()), "{path}");
        assert!(!without.text.contains("@odata.etag"), "{path}");
    }
    assert!(send(&base, "GET", "Cubes('Sales')?$select=Rules", &[], Value::Null).text.contains("SKIPCHECK"));
}

/// Whether a rule gives a cell is worked out with the query only where the
/// request shows it; a later request for it gets what the query would have
/// given, for a cellset written whole and for one written as it is sent,
/// and a write to such a cell is refused all the same.
#[test]
fn cell_properties_left_out_of_a_query_are_there_when_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let bays: Vec<Value> = (0..1_100).map(|i| json!({ "Name": format!("b{i:04}") })).collect();
    let (s, _) = call(
        &base,
        "POST",
        "Dimensions",
        json!({ "Name": "Bay", "Hierarchies": [{ "Name": "Bay", "Elements": bays }] }),
    );
    assert_eq!(s, 201);
    let (s, _) = call(
        &base,
        "POST",
        "Cubes",
        json!({ "Name": "Dock", "Dimensions@odata.bind": ["Dimensions('Bay')", "Dimensions('Measure')"] }),
    );
    assert_eq!(s, 201);
    for (cube, rules) in [
        (
            "Sales",
            "SKIPCHECK;
['Units', 'South'] = N: ['Units', 'North'] * 2;
",
        ),
        (
            "Dock",
            "SKIPCHECK;
['Units'] = N: IF(DIMIX('Bay', !Bay) > 600, STET, 4);
",
        ),
    ] {
        let (s, v) = call(&base, "PATCH", &format!("Cubes('{cube}')"), json!({ "Rules": rules }));
        assert!(s == 200 || s == 204, "{s} {v}");
    }
    let (s, v) = call(
        &base,
        "POST",
        concat!("Cubes('Sales')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple@odata.bind": ["Dimensions('Region')/Hierarchies('Region')/Elements('North')", "Dimensions('Measure')/Hierarchies('Measure')/Elements('Units')"] }], "Value": 3 }),
    );
    assert!(s < 300, "{s} {v}");
    let flags = "Ordinal,Value,RuleDerived,Updateable,HasPicklist";
    for (cells, mdx) in [
        (2, "SELECT {[Region].[Region].Members} ON 0 FROM [Sales] WHERE ([Measure].[Measure].[Units])"),
        (2_200, "SELECT {[Measure].[Measure].Members} ON 0, {[Bay].[Bay].Members} ON 1 FROM [Dock]"),
    ] {
        // Asked for with the query.
        let (s, direct) =
            call(&base, "POST", &format!("ExecuteMDX?$expand=Cells($select={flags})"), json!({ "MDX": mdx }));
        assert_eq!(s, 201, "{direct}");
        let direct = direct["Cells"].as_array().unwrap().clone();
        assert_eq!(direct.len(), cells);
        assert!(direct.iter().any(|c| c["RuleDerived"] == true) && direct.iter().any(|c| c["RuleDerived"] == false));
        // Values only, with the query or without its cells at all; the
        // rest asked of the cellset afterwards.
        for first in ["?$expand=Cells($select=Ordinal,Value)", ""] {
            let (s, v) = call(&base, "POST", &format!("ExecuteMDX{first}"), json!({ "MDX": mdx }));
            assert_eq!(s, 201, "{v}");
            let id = v["ID"].as_str().unwrap().to_string();
            if !first.is_empty() {
                let shown = v["Cells"].as_array().unwrap();
                assert_eq!(shown.len(), cells);
                assert!(shown
                    .iter()
                    .zip(&direct)
                    .all(|(a, b)| a["Value"] == b["Value"] && a.get("RuleDerived").is_none()));
            }
            let (s, later) = call(&base, "GET", &format!("Cellsets('{id}')/Cells?$select={flags}"), Value::Null);
            assert_eq!(s, 200, "{later}");
            assert_eq!(later["value"].as_array().unwrap(), &direct, "{mdx} {first}");
            let (s, one) =
                call(&base, "GET", &format!("Cellsets('{id}')?$expand=Cells($select={flags};$top=2)"), Value::Null);
            assert_eq!(s, 200, "{one}");
            assert_eq!(one["Cells"].as_array().unwrap()[..], direct[..2], "{mdx} {first}");
        }
    }
    // A cell a rule gives takes no value, asked about or not.
    let mdx = "SELECT {[Region].[Region].[North], [Region].[Region].[South]} ON 0 FROM [Sales] WHERE ([Measure].[Measure].[Units])";
    let (s, v) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", json!({ "MDX": mdx }));
    assert_eq!((s, &v["Cells"][1]["Value"]), (201, &json!(6)), "{v}");
    let id = v["ID"].as_str().unwrap().to_string();
    let update = |ordinal: usize, value: i64| {
        call(
            &base,
            "POST",
            &format!("Cellsets('{id}')/{SCHEMA_ALIAS}.UpdateCells"),
            json!({ "Updates": [{ "Ordinal": ordinal, "Value": value }] }),
        )
    };
    let (s, v) = update(1, 9);
    assert_eq!(s, 400, "{v}");
    let (s, v) = update(0, 4);
    assert_eq!(s, 204, "{v}");
    let (s, v) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", json!({ "MDX": mdx }));
    assert_eq!((s, &v["Cells"][0]["Value"], &v["Cells"][1]["Value"]), (201, &json!(4), &json!(8)), "{v}");
}

/// Responses large enough to be written as they are sent (here a hierarchy
/// expanded with more elements than are held whole) apply the caller's
/// security as any other response: they are written after the request was
/// dispatched, on a thread of their own.
#[test]
fn streamed_responses_keep_the_callers_security() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let call =
        |who: &str, method: &str, path: &str, body: Value| send(&base, method, path, &[("Authorization", who)], body);
    let n = 50_100;
    let elements: Vec<Value> = (0..n).map(|i| json!({ "Name": format!("p{i:05}") })).collect();
    let a = call(
        &admin,
        "POST",
        "Dimensions",
        json!({ "Name": "Parcel", "Hierarchies": [{ "Name": "Parcel", "Elements": elements }] }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    assert_eq!(call(&admin, "POST", "Groups", json!({ "Name": "surveyors" })).status, 201);
    let a = call(
        &admin,
        "POST",
        "Users",
        json!({ "Name": "rowan", "Password": "pw-of-some-length", "Groups@odata.bind": ["Groups('surveyors')"] }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    let a = call(
        &admin,
        "POST",
        "Cubes",
        json!({ "Name": "}ElementSecurity_Parcel", "Dimensions@odata.bind": ["Dimensions('Parcel')", "Dimensions('}Groups')"] }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    // Every element readable to the group but one.
    let cells: Vec<Value> = (0..n)
        .filter(|&i| i != 7)
        .map(|i| json!({ "Tuple": [format!("p{i:05}"), "surveyors"], "Value": "READ" }))
        .collect();
    let a = call(
        &admin,
        "POST",
        concat!("Cubes('%7DElementSecurity_Parcel')/", schema_alias!(), ".UpdateCells"),
        json!({ "Updates": cells }),
    );
    assert!(a.status < 300, "{} {}", a.status, a.text);
    let rowan = auth("rowan", "pw-of-some-length");
    // Held whole: the hidden element is not there.
    let a =
        call(&rowan, "GET", "Dimensions('Parcel')/Hierarchies('Parcel')/Elements?$select=Name&$top=10", Value::Null);
    assert_eq!(a.status, 200, "{}", a.text);
    assert!(!a.text.contains("p00007") && a.text.contains("p00006"), "{}", a.text);
    // Streamed: nor here.
    let a = call(
        &rowan,
        "GET",
        "Dimensions('Parcel')/Hierarchies('Parcel')?$select=Name&$expand=Elements($select=Name)",
        Value::Null,
    );
    assert_eq!(a.status, 200, "{}", &a.text[..a.text.len().min(300)]);
    let names = a.json()["Elements"].as_array().unwrap().len();
    assert!(a.text.contains("p00006"));
    assert!(!a.text.contains("p00007"), "a streamed expansion shows an element the caller may not read");
    assert_eq!(names, n - 1);
}

/// A binding is a path in a body, and its names may come percent-encoded
/// (`Dimensions('Pier%20Ware')`): the reference server decodes them, and
/// so does every binding here, as plainly written ones are read (cube
/// creation took `Pier%20Ware` for the name, and a model whose dimension
/// names have spaces could not be ported).
#[test]
fn bindings_are_read_decoded() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    for d in ["Pier Ware", "Quay Toll"] {
        let (status, v) = call(
            &base,
            "POST",
            "Dimensions",
            json!({ "Name": d, "Hierarchies": [{ "Name": d, "Elements": [{ "Name": "a b" }, { "Name": "c" }] }] }),
        );
        assert_eq!(status, 201, "{v}");
    }
    let (status, v) = call(
        &base,
        "POST",
        "Cubes",
        json!({ "Name": "Berths", "Dimensions@odata.bind": ["Dimensions('Pier%20Ware')", "Dimensions('Quay Toll')"] }),
    );
    assert_eq!(status, 201, "{v}");
    let (status, v) = call(&base, "GET", "Cubes('Berths')/Dimensions?$select=Name", Value::Null);
    assert_eq!((status, v["value"][0]["Name"].as_str()), (200, Some("Pier Ware")), "{v}");
    // A cell bound both ways.
    let (status, v) = call(
        &base,
        "POST",
        concat!("Cubes('Berths')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple@odata.bind": [
            "Dimensions('Pier%20Ware')/Hierarchies('Pier%20Ware')/Elements('a%20b')",
            "Dimensions('Quay Toll')/Hierarchies('Quay Toll')/Elements('c')",
        ] }], "Value": "7" }),
    );
    assert!(status < 300, "{status} {v}");
    let (status, v) = call(
        &base,
        "POST",
        "ExecuteMDX?$expand=Cells($select=Value)",
        json!({ "MDX": "SELECT {[Pier Ware].[Pier Ware].[a b]} ON 0, {[Quay Toll].[Quay Toll].[c]} ON 1 FROM [Berths]" }),
    );
    assert_eq!((status, v["Cells"][0]["Value"].as_f64()), (201, Some(7.0)), "{v}");
    // A group, and a view's subset, bound encoded.
    assert_eq!(call(&base, "POST", "Groups", json!({ "Name": "Pier Crew" })).0, 201);
    let (status, v) =
        call(&base, "POST", "Users", json!({ "Name": "pierhand", "Groups@odata.bind": ["Groups('Pier%20Crew')"] }));
    assert_eq!(status, 201, "{v}");
    let (status, v) = call(&base, "GET", "Users('pierhand')/Groups?$select=Name", Value::Null);
    assert_eq!(v["value"][0]["Name"].as_str(), Some("Pier Crew"), "{status} {v}");
    let (status, v) = call(
        &base,
        "POST",
        "Cubes('Berths')/Views",
        json!({ "@odata.type": concat!("#", type_namespace!(), ".NativeView"), "Name": "Plain",
                "Columns": [{ "Subset": { "Hierarchy@odata.bind": "Dimensions('Pier%20Ware')/Hierarchies('Pier%20Ware')",
                                          "Elements@odata.bind": ["Dimensions('Pier%20Ware')/Hierarchies('Pier%20Ware')/Elements('a%20b')"] } }],
                "Rows": [{ "Subset": { "Hierarchy@odata.bind": "Dimensions('Quay Toll')/Hierarchies('Quay Toll')", "Expression": "{[Quay Toll].[Quay Toll].Members}" } }],
                "Titles": [] }),
    );
    assert_eq!(status, 201, "{v}");
}

/// A query naming an element hidden from its user leaves it out, and one
/// naming what is no element is an error: which tells the user that the
/// first name is an element. With `Security.HideUnknownMembers` the two
/// are answered alike (and an administrator still hears of a wrong name).
#[test]
fn names_cannot_be_tried_for_hidden_elements() {
    use base64::Engine;
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let ines = auth("ines", "pw-of-some-length");
    let answers = |conceal: bool| {
        let dir = tempfile::tempdir().unwrap();
        let (base, _registry) = start_with(dir.path(), |c| {
            c.security.mode = saltydb_server::config::SecurityMode::Basic;
            c.security.hide_unknown_members = conceal;
        });
        let call = |who: &str, method: &str, path: &str, body: Value| {
            send(&base, method, path, &[("Authorization", who)], body)
        };
        let dim = |name: &str, elements: &[&str]| {
            let elements: Vec<Value> = elements.iter().map(|e| json!({ "Name": e })).collect();
            let a = call(
                &admin,
                "POST",
                "Dimensions",
                json!({ "Name": name, "Hierarchies": [{ "Name": name, "Elements": elements }] }),
            );
            assert_eq!(a.status, 201, "{}", a.text);
        };
        dim("Berth", &["b1", "b2", "b3"]);
        dim("Quayfee", &["Fee"]);
        let cube = |name: &str, dims: [&str; 2]| {
            let bind: Vec<String> = dims.iter().map(|d| format!("Dimensions('{d}')")).collect();
            let a = call(&admin, "POST", "Cubes", json!({ "Name": name, "Dimensions@odata.bind": bind }));
            assert_eq!(a.status, 201, "{}", a.text);
        };
        cube("Moorings", ["Berth", "Quayfee"]);
        assert_eq!(call(&admin, "POST", "Groups", json!({ "Name": "wardens" })).status, 201);
        let a = call(
            &admin,
            "POST",
            "Users",
            json!({ "Name": "ines", "Password": "pw-of-some-length", "Groups@odata.bind": ["Groups('wardens')"] }),
        );
        assert_eq!(a.status, 201, "{}", a.text);
        cube("}ElementSecurity_Berth", ["Berth", "}Groups"]);
        let rights: Vec<Value> =
            ["b1", "b3"].iter().map(|e| json!({ "Tuple": [e, "wardens"], "Value": "READ" })).collect();
        let a = call(
            &admin,
            "POST",
            concat!("Cubes('%7DElementSecurity_Berth')/", schema_alias!(), ".UpdateCells"),
            json!({ "Updates": rights }),
        );
        assert!(a.status < 300, "{} {}", a.status, a.text);
        let values: Vec<Value> = ["b1", "b2", "b3"]
            .iter()
            .enumerate()
            .map(|(i, e)| json!({ "Tuple": [e, "Fee"], "Value": i + 1 }))
            .collect();
        let a = call(
            &admin,
            "POST",
            concat!("Cubes('Moorings')/", schema_alias!(), ".UpdateCells"),
            json!({ "Updates": values }),
        );
        assert!(a.status < 300, "{} {}", a.status, a.text);
        let ask = |who: &str, name: &str| -> Vec<(u16, String)> {
            [
                format!("SELECT {{[Berth].[Berth].[b1],[Berth].[Berth].[{name}]}} ON 0 FROM [Moorings] WHERE ([Quayfee].[Quayfee].[Fee])"),
                format!("SELECT {{[Quayfee].[Quayfee].[Fee]}} ON 0 FROM [Moorings] WHERE ([Berth].[Berth].[{name}])"),
                format!("WITH MEMBER [Quayfee].[Quayfee].[x] AS ([Berth].[Berth].[{name}],[Quayfee].[Quayfee].[Fee]) SELECT {{[Quayfee].[Quayfee].[x]}} ON 0 FROM [Moorings] WHERE ([Berth].[Berth].[b1])"),
            ]
            .iter()
            .map(|q| {
                let a = call(
                    who,
                    "POST",
                    "ExecuteMDX?$expand=Axes($expand=Tuples($expand=Members($select=Name))),Cells($select=Value)&$format=application/json;odata.metadata=none",
                    json!({ "MDX": q }),
                );
                let mut v = a.json();
                if let Some(m) = v.as_object_mut() {
                    m.remove("ID");
                }
                (a.status, v.to_string().replace(name, "NAME"))
            })
            .collect()
        };
        (ask(&ines, "b2"), ask(&ines, "b9"), ask(&admin, "b9"))
    };
    // As the reference server: the hidden element is left out, the name
    // that is none is an error.
    let (hidden, unknown, admins) = answers(false);
    assert_eq!(hidden[0].0, 201, "{hidden:?}");
    assert!(hidden[0].1.contains("b1") && !hidden[0].1.contains("b3"), "{hidden:?}");
    assert_eq!(unknown[0].0, 400, "{unknown:?}");
    assert_ne!(hidden, unknown);
    assert!(admins.iter().all(|(status, _)| *status == 400), "{admins:?}");
    // Concealed: nothing tells the two apart.
    let (hidden, unknown, admins) = answers(true);
    assert_eq!(hidden[0].0, 201, "{hidden:?}");
    assert_eq!(hidden, unknown);
    assert!(admins.iter().all(|(status, _)| *status == 400), "{admins:?}");
}

/// A cellset is its user's, as on the reference server: another user does
/// not find it (to read or delete), while its user does from any session.
#[test]
fn cellsets_are_their_users() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    small_model_as(&base, &admin);
    let a = send(
        &base,
        "POST",
        "Users",
        &[("Authorization", &admin)],
        json!({ "Name": "sasha", "Password": "pw-of-some-length", "Groups@odata.bind": ["Groups('ADMIN')"] }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    let sasha = auth("sasha", "pw-of-some-length");
    let a = send(
        &base,
        "POST",
        "ExecuteMDX",
        &[("Authorization", &admin)],
        json!({ "MDX": "SELECT {[Region].[Region].[North]} ON 0 FROM [Sales]" }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    let id = a.json()["ID"].as_str().unwrap().to_string();
    let path = format!("Cellsets('{id}')");
    for method in ["GET", "DELETE"] {
        let a = send(&base, method, &path, &[("Authorization", &sasha)], Value::Null);
        assert_eq!(a.status, 404, "{method}: {}", a.text);
        assert!(a.text.contains("Cellset '") && a.text.contains("does not exist"), "{}", a.text);
    }
    assert_eq!(
        send(&base, "GET", &format!("{path}/Cells(0)/saltydb.DrillThrough"), &[("Authorization", &sasha)], Value::Null)
            .status
            / 100,
        4
    );
    // Its user reads it, with a session of another request too.
    assert_eq!(send(&base, "GET", &path, &[("Authorization", &admin)], Value::Null).status, 200);
    assert_eq!(send(&base, "DELETE", &path, &[("Authorization", &admin)], Value::Null).status, 204);
}

/// The cluster's membership and where its cubes lie are for full
/// administrators; its status for operations administrators too. Data
/// administrators change the model, not the cluster.
#[test]
fn cluster_actions_are_for_administrators() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    for (name, group) in [("tamsin", "DataAdmin"), ("odell", "OperationsAdmin")] {
        let a = send(
            &base,
            "POST",
            "Users",
            &[("Authorization", &admin)],
            json!({ "Name": name, "Password": "pw-of-some-length", "Groups@odata.bind": [format!("Groups('{group}')")] }),
        );
        assert_eq!(a.status, 201, "{}", a.text);
    }
    let call = |who: &str, action: &str, body: Value| {
        send(&base, "POST", action, &[("Authorization", &auth(who, "pw-of-some-length"))], body)
    };
    let denied = |a: &Answer| a.json()["error"]["message"] == json!("ObjectSecurityNoAdminRights");
    for action in ["saltydb.Rebalance", "saltydb.AddNode", "saltydb.RemoveNode"] {
        for who in ["tamsin", "odell"] {
            let a = call(who, action, json!({ "Id": "x", "Address": "127.0.0.1:1" }));
            assert!(denied(&a), "{who} {action}: {} {}", a.status, a.text);
        }
    }
    assert!(denied(&call("tamsin", "saltydb.ClusterStatus", json!({}))));
    // Allowed, on a server that is not part of a cluster.
    let a = call("odell", "saltydb.ClusterStatus", json!({}));
    assert!(a.status == 400 && a.text.contains("not part of a cluster"), "{} {}", a.status, a.text);
    let a = send(&base, "POST", "saltydb.Rebalance", &[("Authorization", &admin)], json!({}));
    assert_eq!(a.status, 200, "{}", a.text);
    for action in ["saltydb.Backup", "saltydb.PurgeDeleted"] {
        for who in ["tamsin", "odell"] {
            assert!(denied(&call(who, action, json!({}))), "{who} {action}");
        }
    }
}

/// A backup taken over the API lands in the configured folder and checks
/// whole; a purge answers with what it did. Without a backup folder, a
/// backup is refused.
#[test]
fn backups_and_purges_are_taken_over_the_api() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let backups = tempfile::tempdir().unwrap();
    let folder = backups.path().to_path_buf();
    let (base, _registry) = start_with(dir.path(), |c| {
        c.security.mode = saltydb_server::config::SecurityMode::Basic;
        c.storage.backup_directory = Some(folder);
    });
    let admin =
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("Admin:{ADMIN_PASSWORD}")));
    let a = send(&base, "POST", "saltydb.Backup", &[("Authorization", &admin)], json!({}));
    assert_eq!(a.status, 200, "{}", a.text);
    let v = a.json();
    let path = std::path::PathBuf::from(v["Path"].as_str().unwrap());
    assert!(path.starts_with(backups.path()), "{}", path.display());
    let report = saltydb_core::database::verify_backup(&path).unwrap();
    assert_eq!(json!(report.lsn), v["Position"]);
    assert_eq!(json!(report.files), v["Files"]);
    let a = send(&base, "POST", "saltydb.PurgeDeleted", &[("Authorization", &admin)], json!({}));
    assert_eq!(a.status, 200, "{}", a.text);
    assert_eq!(a.json()["Left"], json!([]));
    let other = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(other.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let a = send(&base, "POST", "saltydb.Backup", &[("Authorization", &admin)], json!({}));
    assert!(a.status == 400 && a.text.contains("BackupDirectory"), "{} {}", a.status, a.text);
}

/// Element security hides an element everywhere it would show: among a
/// hierarchy's elements, edges, members and levels' members, an element's
/// components and parents, a member's children, a subset's elements (static
/// or dynamic). As the reference server answers, checked navigation by
/// navigation.
#[test]
fn element_security_hides_elements_in_every_navigation() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let ok = |method: &str, path: &str, body: Value| {
        let a = send(&base, method, path, &[("Authorization", &admin)], body);
        assert!(a.status < 300, "{method} {path}: {} {}", a.status, a.text);
    };
    ok(
        "POST",
        "Dimensions",
        json!({ "Name": "Plot", "Hierarchies": [{ "Name": "Plot", "Elements": [{ "Name": "A" }, { "Name": "B" }, { "Name": "Tot", "Type": "Consolidated" }], "Edges": [{ "ParentName": "Tot", "ComponentName": "A", "Weight": 1 }, { "ParentName": "Tot", "ComponentName": "B", "Weight": 1 }] }] }),
    );
    ok("POST", "Groups", json!({ "Name": "gleaners" }));
    ok(
        "POST",
        "Users",
        json!({ "Name": "piper", "Password": "pw-of-some-length", "Groups@odata.bind": ["Groups('gleaners')"] }),
    );
    ok(
        "POST",
        "Cubes",
        json!({ "Name": "}ElementSecurity_Plot", "Dimensions@odata.bind": ["Dimensions('Plot')", "Dimensions('}Groups')"] }),
    );
    for (e, level) in [("A", "READ"), ("Tot", "READ"), ("B", "NONE")] {
        ok(
            "POST",
            concat!("Cubes('%7DElementSecurity_Plot')/", schema_alias!(), ".UpdateCells"),
            json!({ "Updates": [{ "Tuple": [e, "gleaners"], "Value": level }] }),
        );
    }
    let el = |e: &str| format!("Dimensions('Plot')/Hierarchies('Plot')/Elements('{e}')");
    ok(
        "POST",
        "Dimensions('Plot')/Hierarchies('Plot')/Subsets",
        json!({ "Name": "Both", "Elements@odata.bind": [el("A"), el("B")] }),
    );
    ok(
        "POST",
        "Dimensions('Plot')/Hierarchies('Plot')/Subsets",
        json!({ "Name": "Dyn", "Expression": concat!("{", name_prefix!(), "SUBSETALL([Plot].[Plot])}") }),
    );
    let piper = auth("piper", "pw-of-some-length");
    let get = |path: &str| {
        let a = send(
            &base,
            "GET",
            &format!("Dimensions('Plot')/Hierarchies('Plot')/{path}"),
            &[("Authorization", &piper)],
            Value::Null,
        );
        (a.status, a.json())
    };
    let names = |path: &str| {
        let (status, v) = get(path);
        assert_eq!(status, 200, "{path}: {v}");
        v["value"].as_array().unwrap().iter().map(|x| x["Name"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    assert_eq!(names("Elements?$select=Name"), ["A", "Tot"]);
    assert_eq!(names("Elements('Tot')/Components?$select=Name"), ["A"]);
    assert_eq!(names("Elements('A')/Parents?$select=Name"), ["Tot"]);
    assert_eq!(names("Subsets('Both')/Elements?$select=Name"), ["A"]);
    assert_eq!(names("Subsets('Dyn')/Elements?$select=Name"), ["A", "Tot"]);
    assert_eq!(names("Levels(0)/Members?$select=Name"), ["Tot"]);
    assert_eq!(names("Members?$select=Name"), ["Tot", "A"]);
    assert_eq!(names("Members('Tot')/Children?$select=Name"), ["A"]);
    let (_, edges) = get("Edges");
    assert_eq!(edges["value"], json!([{ "ParentName": "Tot", "ComponentName": "A", "Weight": 1 }]));
    assert_eq!(get("Edges(ParentName='Tot',ComponentName='B')").0, 404);
    assert_eq!(get("Elements('B')?$select=Name").0, 404);
    assert_eq!(get("Members('B')?$select=Name").0, 404);
    // An administrator sees all of it.
    let a =
        send(&base, "GET", "Dimensions('Plot')/Hierarchies('Plot')/Edges", &[("Authorization", &admin)], Value::Null);
    assert_eq!(a.json()["value"].as_array().unwrap().len(), 2);
}

/// A user changes their own password and friendly name, as on the
/// reference server; not whether they are enabled, nor their groups, nor
/// anything of another user.
#[test]
fn users_change_their_own_password() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    for name in ["juno", "kai"] {
        let a = send(
            &base,
            "POST",
            "Users",
            &[("Authorization", &admin)],
            json!({ "Name": name, "Password": "first-password" }),
        );
        assert_eq!(a.status, 201, "{}", a.text);
    }
    let patch = |who: &str, pw: &str, path: &str, body: Value| {
        send(&base, "PATCH", path, &[("Authorization", &auth(who, pw))], body)
    };
    let a =
        patch("juno", "first-password", "Users('juno')", json!({ "Password": "second-password", "FriendlyName": "J" }));
    assert_eq!(a.status, 200, "{}", a.text);
    assert_eq!(a.json()["FriendlyName"], json!("J"));
    let a = patch("juno", "second-password", "ActiveUser", json!({ "Password": "third-password" }));
    assert_eq!(a.status, 200, "{}", a.text);
    assert_eq!(patch("juno", "second-password", "ActiveUser", json!({})).status, 401);
    let denied = |a: &Answer| a.status >= 400 && a.status != 401;
    assert!(denied(&patch("juno", "third-password", "Users('juno')", json!({ "Enabled": true }))));
    assert!(denied(&patch(
        "juno",
        "third-password",
        "Users('juno')",
        json!({ "Groups@odata.bind": ["Groups('ADMIN')"] })
    )));
    assert!(denied(&patch("juno", "third-password", "Users('kai')", json!({ "Password": "taken-over" }))));
    assert_eq!(
        send(&base, "GET", "ActiveUser", &[("Authorization", &auth("kai", "first-password"))], Value::Null).status,
        200
    );
}

/// A request cannot take the server's stack with a deeply nested
/// expression (which would end the process): past a depth it is refused,
/// and up to it the request is answered.
#[test]
fn deeply_nested_expressions_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let filter = |n: usize| format!("Dimensions?$filter={}Name eq 'Region'{}", "(".repeat(n), ")".repeat(n));
    let mdx = |n: usize| json!({ "MDX": format!("SELECT {}{{[Region].[Region].[North]}}{} ON 0 FROM [Sales]", "(".repeat(n), ")".repeat(n)) });
    let not = |n: usize| format!("Dimensions?$filter={}Name eq 'Region'", "not ".repeat(n));
    for n in [100_000, 1_000] {
        // (A URL that long is refused before it is read at all.)
        let (s, v) = call(&base, "GET", &filter(n), Value::Null);
        assert!([400, 414, 431].contains(&s), "{s} {v}");
        let (s, v) = call(&base, "POST", "ExecuteMDX", mdx(n));
        assert_eq!(s, 400, "{v}");
        assert!(v.to_string().contains("nested too deeply"), "{v}");
        let s = call(&base, "GET", &not(n), Value::Null).0;
        assert!([400, 414, 431].contains(&s), "{s}");
    }
    // Just under the limits: answered.
    let (s, v) = call(&base, "GET", &filter(60), Value::Null);
    assert_eq!((s, v["value"].as_array().map(Vec::len)), (200, Some(1)), "{v}");
    assert_eq!(call(&base, "GET", &not(61), Value::Null).0, 200);
    let (s, v) = call(&base, "POST", "ExecuteMDX", mdx(60));
    assert_eq!(s, 201, "{v}");
    // The server is still there.
    assert_eq!(call(&base, "GET", "Dimensions?$select=Name", Value::Null).0, 200);
}

/// Nor with operators in a row (`1+1+1+...` reads into a tree as deep as it
/// is long) or with the numbers it gives a string function: a long chain is
/// answered, one past the limit refused, and the server is still there.
#[test]
fn long_operator_chains_and_huge_arguments_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let cell = |expr: String| {
        let mdx = format!(
            "WITH MEMBER [Measure].[Measure].[x] AS {expr} SELECT {{[Measure].[Measure].[x]}} ON 0 FROM [Sales] WHERE ([Region].[Region].[North])"
        );
        let (s, v) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", json!({ "MDX": mdx }));
        (s, v)
    };
    let (s, v) = cell(format!("1{}", "+1".repeat(499)));
    assert_eq!((s, v["Cells"][0]["Value"].as_f64()), (201, Some(500.0)), "{v}");
    let (s, v) = cell(format!("1{}", " * (1 + 1 - 1)".repeat(160)));
    assert_eq!((s, v["Cells"][0]["Value"].as_f64()), (201, Some(1.0)), "{v}");
    for long in [
        format!("1{}", "+1".repeat(200_000)),
        format!("1{}", "*1".repeat(200_000)),
        format!("1=1{}", " AND 1=1".repeat(200_000)),
        format!("(1{}){}", "+1".repeat(300), "+1".repeat(300)),
        format!("[Region].[Region].[North]{}.Name", ".Parent".repeat(200_000)),
    ] {
        let (s, v) = cell(long);
        assert_eq!(s, 400, "{v}");
        assert!(v.to_string().contains("too many operators"), "{v}");
    }
    // Lengths and positions no string has.
    for (expr, expected) in [
        ("Mid(\"abc\", 2, 1e30)", "bc"),
        ("Mid(\"abc\", 1e30, 1e30)", ""),
        ("Left(\"abc\", 1e30)", "abc"),
        ("Right(\"abc\", 1e30)", "abc"),
    ] {
        let (s, v) = cell(expr.to_string());
        assert_eq!((s, v["Cells"][0]["Value"].as_str()), (201, Some(expected)), "{expr}: {v}");
    }
    assert_eq!(call(&base, "GET", "Dimensions?$select=Name", Value::Null).0, 200);
}

/// The cube's update action takes a list of updates too: each value goes to
/// the first cell of its entry, and one entry that cannot be written leaves
/// all of them unwritten (as on the reference server).
#[test]
fn a_list_of_updates_is_written_as_one() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    small_model(&base);
    let cell = |region: &str| {
        json!({ "Tuple@odata.bind": [
            format!("Dimensions('Region')/Hierarchies('Region')/Elements('{region}')"),
            "Dimensions('Measure')/Hierarchies('Measure')/Elements('Units')"
        ] })
    };
    let units = || {
        let mdx = "SELECT {[Region].[Region].[North], [Region].[Region].[South]} ON 0 FROM [Sales] WHERE ([Measure].[Measure].[Units])";
        let (s, v) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", json!({ "MDX": mdx }));
        assert_eq!(s, 201, "{v}");
        (v["Cells"][0]["Value"].clone(), v["Cells"][1]["Value"].clone())
    };
    let update = concat!("Cubes('Sales')/", schema_alias!(), ".Update");
    // (The second entry names two cells: its value goes to the first.)
    let (s, v) = call(
        &base,
        "POST",
        update,
        json!([{ "Cells": [cell("North")], "Value": 5 }, { "Cells": [cell("South"), cell("North")], "Value": "7" }]),
    );
    assert_eq!(s, 204, "{v}");
    assert_eq!(units(), (json!(5), json!(7)));
    // One entry names an element that is not there: nothing is written.
    let (s, v) = call(
        &base,
        "POST",
        update,
        json!([{ "Cells": [cell("North")], "Value": 50 }, { "Cells": [cell("Nowhere")], "Value": 1 }]),
    );
    assert_eq!(s, 404, "{v}");
    let (s, v) = call(&base, "POST", update, json!([{ "Cells": [cell("North")], "Value": 50 }, { "Value": 1 }]));
    assert_eq!(s, 400, "{v}");
    assert_eq!(units(), (json!(5), json!(7)));
    // An empty list writes nothing.
    let (s, v) = call(&base, "POST", update, json!([]));
    assert_eq!(s, 204, "{v}");
    assert_eq!(units(), (json!(5), json!(7)));
}

#[test]
fn documents_go_to_and_come_from_their_files_as_sent() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _reg) = start(dir.path());
    let (s, v) = call(
        &base,
        "POST",
        "Contents('Blobs')/Contents",
        json!({ "@odata.type": concat!("#", type_namespace!(), ".Document"), "ID": "ledger.bin" }),
    );
    assert_eq!(s, 201, "{v}");
    // A few megabytes of every byte value, sent and read back whole.
    let sent: Vec<u8> = (0..5_000_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
    let url = format!("{base}/Contents('Blobs')/Contents('ledger.bin')/Content");
    assert_eq!(http::put(&url).send(&sent).unwrap().status(), 204);
    let mut got = Vec::new();
    std::io::Read::read_to_end(&mut http::get(&url).call().unwrap().into_reader(), &mut got).unwrap();
    assert!(got == sent, "read back {} bytes of {}", got.len(), sent.len());
    // An upload to a document that is not there leaves nothing behind.
    let missing = format!("{base}/Contents('Blobs')/Contents('none.bin')/Content");
    let refused = http::put(&missing).send(b"x");
    assert!(matches!(refused, Err(ureq::Error::StatusCode(404))), "{refused:?}");
    let left: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".upload-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    let (_, v) = call(&base, "GET", "Contents('Blobs')/Contents", Value::Null);
    assert_eq!(v["value"].as_array().map(Vec::len), Some(1), "{v}");
    assert_eq!(v["value"][0]["Size"], json!(5_000_000), "{v}");
}

#[test]
fn a_page_of_a_filtered_or_ordered_collection_is_the_start_of_the_whole() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _reg) = start(dir.path());
    // Leaves under a few consolidations: names, levels and ties to order by.
    let mut elements: Vec<Value> = (0..300).map(|i| json!({ "Name": format!("p{i:03}"), "Type": "Numeric" })).collect();
    let mut edges = Vec::new();
    for g in 0..6 {
        elements.push(json!({ "Name": format!("g{g}"), "Type": "Consolidated" }));
        for i in (g..300).step_by(6) {
            edges.push(json!({ "ParentName": format!("g{g}"), "ComponentName": format!("p{i:03}"), "Weight": 1 }));
        }
    }
    let (s, v) = call(
        &base,
        "POST",
        "Dimensions",
        json!({ "Name": "Parcel", "Hierarchies": [{ "Name": "Parcel", "Elements": elements, "Edges": edges }] }),
    );
    assert_eq!(s, 201, "{v}");
    let names = |query: &str| -> Vec<String> {
        let (s, v) = call(
            &base,
            "GET",
            &format!("Dimensions('Parcel')/Hierarchies('Parcel')/Elements?$select=Name&{query}"),
            Value::Null,
        );
        assert_eq!(s, 200, "{v}");
        v["value"].as_array().unwrap().iter().map(|e| e["Name"].as_str().unwrap().to_string()).collect()
    };
    for (whole, page, skip, top) in [
        ("$filter=endswith(Name,'7')", "$filter=endswith(Name,'7')&$top=4", 0, 4),
        ("$filter=endswith(Name,'7')", "$filter=endswith(Name,'7')&$skip=3&$top=4", 3, 4),
        ("$orderby=Name%20desc", "$orderby=Name%20desc&$top=5", 0, 5),
        // Ties (every leaf is level 0) keep the order they came in.
        ("$orderby=Level%20desc", "$orderby=Level%20desc&$skip=2&$top=9", 2, 9),
        ("$filter=Level%20eq%200&$orderby=Level", "$filter=Level%20eq%200&$orderby=Level&$top=3", 0, 3),
    ] {
        let all = names(whole);
        let expected: Vec<String> = all.iter().skip(skip).take(top).cloned().collect();
        assert_eq!(names(page), expected, "{page}");
    }
    // A count is still of every match.
    let (_, v) = call(
        &base,
        "GET",
        "Dimensions('Parcel')/Hierarchies('Parcel')/Elements?$filter=endswith(Name,'7')&$top=2&$count=true",
        Value::Null,
    );
    assert_eq!((v["@odata.count"].as_u64(), v["value"].as_array().map(Vec::len)), (Some(30), Some(2)), "{v}");
}

/// A numeric attribute set to 0: cleared, as writing 0 to any cell is; with
/// `Engine.KeepNumericAttributeZeros`, kept and shown as 0 where one never
/// set is left out, as on the reference server. Its value in a rule or a
/// process is 0 either way.
#[test]
fn numeric_attributes_set_to_zero() {
    for keep in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (base, _reg) = start_with(dir.path(), |c| c.engine.keep_numeric_attribute_zeros = keep);
        let elements: Vec<Value> =
            ["a", "b", "c", "d"].iter().map(|n| json!({ "Name": n, "Type": "Numeric" })).collect();
        let (s, v) = call(
            &base,
            "POST",
            "Dimensions",
            json!({ "Name": "Gauge", "Hierarchies": [{ "Name": "Gauge", "Elements": elements }] }),
        );
        assert_eq!(s, 201, "{v}");
        let (s, v) = call(
            &base,
            "POST",
            "Dimensions('Gauge')/Hierarchies('Gauge')/ElementAttributes",
            json!({ "Name": "Reading", "Type": "Numeric" }),
        );
        assert_eq!(s, 201, "{v}");
        let (s, v) = call(
            &base,
            "POST",
            "ExecuteProcessWithReturn",
            json!({ "Process": { "PrologProcedure": "AttrPutN(0, 'Gauge', 'a', 'Reading'); AttrPutN(5, 'Gauge', 'c', 'Reading'); AttrPutN(0, 'Gauge', 'c', 'Reading');" } }),
        );
        assert_eq!(s, 201, "{v}");
        let (s, v) = call(
            &base,
            "POST",
            concat!("Cubes('}ElementAttributes_Gauge')/", schema_alias!(), ".Update"),
            json!({ "Cells": [{ "Tuple@odata.bind": ["Dimensions('Gauge')/Hierarchies('Gauge')/Elements('d')", "Dimensions('}ElementAttributes_Gauge')/Hierarchies('}ElementAttributes_Gauge')/Elements('Reading')"] }], "Value": "0" }),
        );
        assert_eq!(s, 204, "{v}");
        let (_, v) = call(
            &base,
            "GET",
            "Dimensions('Gauge')/Hierarchies('Gauge')/Elements?$select=Name,Attributes",
            Value::Null,
        );
        let reading: Vec<Option<Value>> =
            v["value"].as_array().unwrap().iter().map(|e| e["Attributes"].get("Reading").cloned()).collect();
        let zero = keep.then(|| json!(0));
        assert_eq!(reading, [zero.clone(), None, zero.clone(), zero], "keep {keep}: {v}");
        let (s, v) = call(
            &base,
            "POST",
            "ExecuteProcessWithReturn",
            json!({ "Process": { "PrologProcedure": "IF(ATTRN('Gauge', 'a', 'Reading') + ATTRN('Gauge', 'b', 'Reading') + ATTRN('Gauge', 'c', 'Reading') <> 0); ProcessError; ENDIF;" } }),
        );
        assert_eq!((s, &v["ProcessExecuteStatusCode"]), (201, &json!("CompletedSuccessfully")), "{v}");
    }
}

/// With shard workers of their own (one per shard here), queries and writes
/// of one cube at once all finish: a query no longer takes its snapshot on a
/// worker, where it waited for a commit lock held by a writer that waited
/// for that worker (a deadlock of the shard).
#[test]
fn queries_and_writes_on_dedicated_shard_workers_all_finish() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| {
        c.sharding.executors = saltydb_core::config::ExecutorMode::Dedicated;
        c.sharding.threads_per_shard = 1;
    });
    small_model(&base);
    let (done_tx, done) = std::sync::mpsc::channel();
    let mdx =
        json!({ "MDX": "SELECT {[Region].[Region].Members} ON 0 FROM [Sales] WHERE ([Measure].[Measure].[Units])" });
    for reader in 0..6 {
        let (base, mdx, done_tx) = (base.clone(), mdx.clone(), done_tx.clone());
        std::thread::spawn(move || {
            for _ in 0..40 {
                let (s, v) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", mdx.clone());
                assert_eq!(s, 201, "reader {reader}: {v}");
            }
            done_tx.send(()).unwrap();
        });
    }
    {
        let (base, done_tx) = (base.clone(), done_tx.clone());
        std::thread::spawn(move || {
            for i in 0..80 {
                let cell = json!({ "Cells": [{ "Tuple@odata.bind": ["Dimensions('Region')/Hierarchies('Region')/Elements('North')", "Dimensions('Measure')/Hierarchies('Measure')/Elements('Units')"] }], "Value": i.to_string() });
                let (s, v) = call(&base, "POST", concat!("Cubes('Sales')/", schema_alias!(), ".Update"), cell);
                assert_eq!(s, 204, "write {i}: {v}");
            }
            done_tx.send(()).unwrap();
        });
    }
    for n in 0..7 {
        done.recv_timeout(std::time::Duration::from_secs(120))
            .unwrap_or_else(|_| panic!("{n} of 7 finished: the shard is stuck"));
    }
}

/// A dimension the caller may not read stays closed when it is reached
/// through a cube that uses it: its name shows, its hierarchies, elements
/// and attributes do not (security M6).
#[test]
fn unreadable_dimensions_stay_closed_through_their_cubes() {
    use base64::Engine;
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let odile = auth("odile", "pw-of-some-length");
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let call =
        |who: &str, method: &str, path: &str, body: Value| send(&base, method, path, &[("Authorization", who)], body);
    for (name, elements) in [("Slipway", ["s1", "s2"]), ("Hoistfee", ["Fee", "Tax"])] {
        let elements: Vec<Value> = elements.iter().map(|e| json!({ "Name": e })).collect();
        let a = call(
            &admin,
            "POST",
            "Dimensions",
            json!({ "Name": name, "Hierarchies": [{ "Name": name, "Elements": elements }] }),
        );
        assert_eq!(a.status, 201, "{}", a.text);
    }
    let cube = |name: &str, dims: [&str; 2]| {
        let bind: Vec<String> = dims.iter().map(|d| format!("Dimensions('{d}')")).collect();
        let a = call(&admin, "POST", "Cubes", json!({ "Name": name, "Dimensions@odata.bind": bind }));
        assert_eq!(a.status, 201, "{}", a.text);
    };
    cube("Launches", ["Slipway", "Hoistfee"]);
    assert_eq!(call(&admin, "POST", "Groups", json!({ "Name": "slipcrew" })).status, 201);
    let a = call(
        &admin,
        "POST",
        "Users",
        json!({ "Name": "odile", "Password": "pw-of-some-length", "Groups@odata.bind": ["Groups('slipcrew')"] }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    cube("}DimensionSecurity", ["}Dimensions", "}Groups"]);
    let a = call(
        &admin,
        "POST",
        concat!("Cubes('%7DDimensionSecurity')/", schema_alias!(), ".UpdateCells"),
        json!({ "Updates": [{ "Tuple": ["Hoistfee", "slipcrew"], "Value": "READ" }] }),
    );
    assert!(a.status < 300, "{} {}", a.status, a.text);

    let names = |a: &Answer| -> Vec<String> {
        a.json()["value"]
            .as_array()
            .map_or(Vec::new(), |v| v.iter().map(|d| d["Name"].as_str().unwrap().to_string()).collect())
    };
    // The administrator sees both; the user the one she may read.
    assert_eq!(
        names(&call(&admin, "GET", "Cubes('Launches')/Dimensions?$select=Name", json!({}))),
        ["Slipway", "Hoistfee"]
    );
    let listed = names(&call(&odile, "GET", "Dimensions?$select=Name", json!({})));
    assert!(listed.contains(&"Hoistfee".to_string()) && !listed.contains(&"Slipway".to_string()), "{listed:?}");
    assert_eq!(names(&call(&odile, "GET", "Cubes('Launches')/Dimensions?$select=Name", json!({}))), ["Hoistfee"]);
    for path in [
        "Cubes('Launches')/Dimensions('Slipway')",
        "Cubes('Launches')/Dimensions('Slipway')/Hierarchies('Slipway')/Elements",
        "Dimensions('Slipway')/Hierarchies('Slipway')/Elements",
    ] {
        assert_eq!(call(&odile, "GET", path, json!({})).status, 404, "{path}");
    }
    let a = call(
        &odile,
        "GET",
        "Cubes('Launches')/Dimensions('Hoistfee')/Hierarchies('Hoistfee')/Elements?$select=Name",
        json!({}),
    );
    assert_eq!(names(&a), ["Fee", "Tax"], "{}", a.text);
    // A cellset's hierarchy of that dimension gives its name and no elements.
    let a = call(
        &odile,
        "POST",
        "ExecuteMDX?$expand=Axes($expand=Hierarchies($select=Name;$expand=Elements($select=Name),Subsets($select=Name)))",
        json!({ "MDX": "SELECT {[Slipway].[Slipway].Members} ON 0, {[Hoistfee].[Hoistfee].Members} ON 1 FROM [Launches]" }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    let v = a.json();
    let h = &v["Axes"][0]["Hierarchies"][0];
    assert_eq!((h["Name"].as_str(), h["Elements"].as_array().map(Vec::len)), (Some("Slipway"), Some(0)), "{}", a.text);
    let h = &v["Axes"][1]["Hierarchies"][0];
    assert_eq!((h["Name"].as_str(), h["Elements"].as_array().map(Vec::len)), (Some("Hoistfee"), Some(2)), "{}", a.text);
}

/// The control cubes that hold the security model are security
/// administrators' (security L1), and whoever may only run a process sees
/// its name and parameters, not its code or data source (security L10).
#[test]
fn security_cubes_and_process_code_are_kept_from_users() {
    use base64::Engine;
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let brannock = auth("brannock", "pw-of-some-length");
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let call =
        |who: &str, method: &str, path: &str, body: Value| send(&base, method, path, &[("Authorization", who)], body);
    assert_eq!(call(&admin, "POST", "Groups", json!({ "Name": "tallyhands" })).status, 201);
    let a = call(
        &admin,
        "POST",
        "Users",
        json!({ "Name": "brannock", "Password": "pw-of-some-length", "Groups@odata.bind": ["Groups('tallyhands')"] }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    let a = call(
        &admin,
        "POST",
        "Processes",
        json!({ "Name": "Tallyroll", "PrologProcedure": "n = 1;",
                "DataSource": { "Type": "ASCII", "dataSourceNameForServer": "shelf.csv", "asciiDelimiterChar": ",", "asciiDelimiterType": "Character" } }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    let a = call(
        &admin,
        "POST",
        "Cubes",
        json!({ "Name": "}ProcessSecurity", "Dimensions@odata.bind": ["Dimensions('}Processes')", "Dimensions('}Groups')"] }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    let a = call(
        &admin,
        "POST",
        concat!("Cubes('%7DProcessSecurity')/", schema_alias!(), ".UpdateCells"),
        json!({ "Updates": [{ "Tuple": ["Tallyroll", "tallyhands"], "Value": "READ" }] }),
    );
    assert!(a.status < 300, "{} {}", a.status, a.text);

    // The process: run by the user, read whole by the administrator.
    let seen = call(&admin, "GET", "Processes('Tallyroll')", json!({})).json();
    assert_eq!(seen["PrologProcedure"], "n = 1;");
    assert_eq!(seen["DataSource"]["dataSourceNameForServer"], "shelf.csv", "{seen}");
    let seen = call(&brannock, "GET", "Processes('Tallyroll')", json!({})).json();
    assert_eq!(seen["Name"], "Tallyroll", "{seen}");
    assert_eq!(seen["PrologProcedure"], "", "{seen}");
    assert_eq!(seen["DataSource"], json!({ "Type": "ASCII" }), "{seen}");
    let listed = call(&brannock, "GET", "Processes?$select=Name,PrologProcedure", json!({})).json();
    let first = &listed["value"][0];
    assert_eq!((first["Name"].as_str(), first["PrologProcedure"].as_str()), (Some("Tallyroll"), Some("")), "{listed}");
    let ran =
        call(&brannock, "POST", concat!("Processes('Tallyroll')/", schema_alias!(), ".ExecuteWithReturn"), json!({}));
    assert!(ran.status < 300, "{} {}", ran.status, ran.text);

    // Memberships and rights: not the user's to read.
    let mdx = "SELECT {[}Groups].Members} ON 0, {[}Clients].Members} ON 1 FROM [}ClientGroups]";
    let a = call(&brannock, "POST", "ExecuteMDX?$expand=Cells", json!({ "MDX": mdx }));
    assert!(a.status >= 400, "{} {}", a.status, a.text);
    let a = call(&admin, "POST", "ExecuteMDX?$expand=Cells", json!({ "MDX": mdx }));
    assert!(a.status < 300, "{} {}", a.status, a.text);
    for cube in ["%7DClientGroups", "%7DProcessSecurity", "%7DClientProperties"] {
        let a = call(&brannock, "GET", &format!("Cubes('{cube}')"), json!({}));
        assert_eq!(a.status, 404, "{cube}: {}", a.text);
    }
    let listed = call(&brannock, "GET", "Cubes?$select=Name", json!({}));
    assert!(!listed.text.contains("}ClientGroups") && !listed.text.contains("}ProcessSecurity"), "{}", listed.text);
}

/// A cellset larger than `Server.MaxCellsetCells` fails its query before
/// its cells are made (security M7).
#[test]
fn a_cellset_past_its_limit_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = DatabaseConfig::in_dir("db", dir.path().to_path_buf());
    db.storage.sync_mode = SyncMode::Never;
    let mut config = Config { databases: vec![db], ..Config::default() };
    config.server.max_cellset_cells = 3;
    let served = saltydb_server::testkit::serve(&config);
    let base = served.api();
    let (s, v) = call(
        &base,
        "POST",
        "Dimensions",
        json!({ "Name": "Quayside", "Hierarchies": [{ "Name": "Quayside", "Elements": [{ "Name": "q1" }, { "Name": "q2" }, { "Name": "q3" }, { "Name": "q4" }] }] }),
    );
    assert_eq!(s, 201, "{v}");
    let (s, v) = call(
        &base,
        "POST",
        "Dimensions",
        json!({ "Name": "Berth", "Hierarchies": [{ "Name": "Berth", "Elements": [{ "Name": "b1" }] }] }),
    );
    assert_eq!(s, 201, "{v}");
    let (s, v) = call(
        &base,
        "POST",
        "Cubes",
        json!({ "Name": "Moorings", "Dimensions@odata.bind": ["Dimensions('Quayside')", "Dimensions('Berth')"] }),
    );
    assert_eq!(s, 201, "{v}");
    let (s, v) = call(
        &base,
        "POST",
        "ExecuteMDX?$expand=Cells",
        json!({ "MDX": "SELECT {[Quayside].[Quayside].[q1]} ON 0 FROM [Moorings]" }),
    );
    assert_eq!(s, 201, "{v}");
    let (s, v) = call(
        &base,
        "POST",
        "ExecuteMDX?$expand=Cells",
        json!({ "MDX": "SELECT {[Quayside].[Quayside].[q1], [Quayside].[Quayside].[q2], [Quayside].[Quayside].[q3], [Quayside].[Quayside].[q4]} ON 0 FROM [Moorings]" }),
    );
    assert_eq!((s, v["error"]["code"].as_str()), (500, Some("88")), "{v}");
}

/// The first administrator's password may be configured as its hash: the
/// configuration then holds no password, and nothing shows the hash
/// (security H6).
#[test]
fn the_first_administrator_from_a_hashed_password() {
    use base64::Engine;
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let hash = saltydb_server::auth::hash_password("gangway-pass");
    assert!(saltydb_server::auth::is_password_hash(&hash) && !saltydb_server::auth::is_password_hash("gangway-pass"));
    let dir = tempfile::tempdir().unwrap();
    let served = saltydb_server::testkit::serve_database("db", dir.path(), |c| {
        c.security.mode = saltydb_server::config::SecurityMode::Basic;
        c.security.admin_password_hash = hash.clone();
    });
    let base = served.api();
    let get = |who: &str, path: &str| send(&base, "GET", path, &[("Authorization", who)], Value::Null);
    assert_eq!(get(&auth("Admin", "not-it"), "Cubes").status, 401);
    let a = get(&auth("Admin", "gangway-pass"), "Cubes");
    assert_eq!(a.status, 200, "{}", a.text);
    let a = get(&auth("Admin", "gangway-pass"), "StaticConfiguration");
    assert_eq!(a.json()["Database"]["Security"]["AdminPasswordHash"], json!("(set)"), "{}", a.text);
    assert!(!a.text.contains(&hash));
    // Both at once: refused.
    let mut both = DatabaseConfig::in_dir("db", dir.path().join("other"));
    both.security.admin_password = "x".into();
    both.security.admin_password_hash = hash;
    assert!(both.validate().is_err());
}

/// A client that accepts gzip gets its responses compressed, by default,
/// a cellset streamed as it is produced as much as a body held whole; one
/// that does not gets them as they are.
#[test]
fn responses_are_compressed_for_clients_that_accept_it() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let elements: Vec<Value> = (0..400).map(|i| json!({ "Name": format!("Bollard{i:03}") })).collect();
    let (s, v) = call(
        &base,
        "POST",
        "Dimensions",
        json!({ "Name": "Bollard", "Hierarchies": [{ "Name": "Bollard", "Elements": elements }] }),
    );
    assert_eq!(s, 201, "{v}");
    let (s, v) = call(
        &base,
        "POST",
        "Dimensions",
        json!({ "Name": "Tide", "Hierarchies": [{ "Name": "Tide", "Elements": [{ "Name": "t1" }] }] }),
    );
    assert_eq!(s, 201, "{v}");
    let (s, v) = call(
        &base,
        "POST",
        "Cubes",
        json!({ "Name": "Berths", "Dimensions@odata.bind": ["Dimensions('Bollard')", "Dimensions('Tide')"] }),
    );
    assert_eq!(s, 201, "{v}");
    // (Raw HTTP: the client library would unpack the body and take the header away.)
    let origin = base.trim_start_matches("http://").split('/').next().unwrap().to_string();
    let path = base.trim_start_matches("http://").split_once('/').unwrap().1.to_string();
    let ask = |method: &str, resource: &str, body: &str, accept: Option<&str>| -> (String, Vec<u8>) {
        let mut s = std::net::TcpStream::connect(&origin).unwrap();
        let accept = accept.map_or(String::new(), |a| format!("Accept-Encoding: {a}\r\n"));
        write!(
            s,
            "{method} /{path}/{resource} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: application/json\r\n{accept}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        let split = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (String::from_utf8_lossy(&all[..split]).to_ascii_lowercase(), all[split + 4..].to_vec())
    };
    let gunzip = |body: &[u8], head: &str| -> String {
        // (Chunked when streamed: the chunks put back together first.)
        let mut bytes = body.to_vec();
        if head.contains("transfer-encoding: chunked") {
            let mut out = Vec::new();
            let mut rest = body;
            loop {
                let line = rest.windows(2).position(|w| w == b"\r\n").unwrap();
                let n = usize::from_str_radix(std::str::from_utf8(&rest[..line]).unwrap().trim(), 16).unwrap();
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&rest[line + 2..line + 2 + n]);
                rest = &rest[line + 2 + n + 2..];
            }
            bytes = out;
        }
        let mut text = String::new();
        flate2::read::GzDecoder::new(&bytes[..]).read_to_string(&mut text).unwrap();
        text
    };
    // A body held whole.
    let (head, body) =
        ask("GET", "Dimensions('Bollard')/Hierarchies('Bollard')/Elements?$select=Name", "", Some("gzip, deflate"));
    assert!(head.contains("content-encoding: gzip") && head.contains("vary: accept-encoding"), "{head}");
    assert!(gunzip(&body, &head).contains("Bollard399"));
    let (head, body) = ask("GET", "Dimensions('Bollard')/Hierarchies('Bollard')/Elements?$select=Name", "", None);
    assert!(!head.contains("content-encoding"), "{head}");
    assert!(String::from_utf8_lossy(&body).contains("Bollard399"));
    // A cellset, streamed.
    let mdx = r#"{"MDX":"SELECT {[Bollard].[Bollard].Members} ON 0, {[Tide].[Tide].[t1]} ON 1 FROM [Berths]"}"#;
    let (head, body) =
        ask("POST", "ExecuteMDX?$expand=Axes($expand=Tuples($expand=Members($select=Name))),Cells", mdx, Some("gzip"));
    assert!(head.contains("content-encoding: gzip"), "{head}");
    assert!(gunzip(&body, &head).contains("Bollard399"));
}

/// Every logged cell change names who made it (security R2).
#[test]
fn logged_changes_name_their_user() {
    use base64::Engine;
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let rowan = auth("rowan", "pw-of-some-length");
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let call =
        |who: &str, method: &str, path: &str, body: Value| send(&base, method, path, &[("Authorization", who)], body);
    for (name, elements) in [("Wharfside", vec!["w1", "w2"]), ("Toll", vec!["Fee"])] {
        let elements: Vec<Value> = elements.iter().map(|e| json!({ "Name": e })).collect();
        let a = call(
            &admin,
            "POST",
            "Dimensions",
            json!({ "Name": name, "Hierarchies": [{ "Name": name, "Elements": elements }] }),
        );
        assert_eq!(a.status, 201, "{}", a.text);
    }
    let a = call(
        &admin,
        "POST",
        "Cubes",
        json!({ "Name": "Tolls", "Dimensions@odata.bind": ["Dimensions('Wharfside')", "Dimensions('Toll')"] }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    let a = call(
        &admin,
        "POST",
        "Users",
        json!({ "Name": "rowan", "Password": "pw-of-some-length", "Groups@odata.bind": ["Groups('ADMIN')"] }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    let write = |who: &str, at: &str, v: f64| {
        let a = call(
            who,
            "POST",
            concat!("Cubes('Tolls')/", schema_alias!(), ".UpdateCells"),
            json!({ "Updates": [{ "Tuple": [at, "Fee"], "Value": v }] }),
        );
        assert!(a.status < 300, "{} {}", a.status, a.text);
    };
    write(&admin, "w1", 1.0);
    write(&rowan, "w2", 2.0);
    // A process's writes are its runner's.
    let a = call(
        &rowan,
        "POST",
        "ExecuteProcessWithReturn",
        json!({ "Process": { "PrologProcedure": "CellPutN(3, 'Tolls', 'w1', 'Fee');" } }),
    );
    assert!(a.status < 300, "{} {}", a.status, a.text);
    let a = call(&admin, "GET", "TransactionLogEntries?$filter=Cube%20eq%20'Tolls'&$orderby=TimeStamp", Value::Null);
    let entries = a.json();
    let users: Vec<&str> = entries["value"]
        .as_array()
        .map(|v| v.iter().filter_map(|e| e["User"].as_str()).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .map(|u| if u.eq_ignore_ascii_case("admin") { "Admin" } else { u })
        .collect();
    assert_eq!(users, ["Admin", "rowan", "rowan"], "{}", a.text);
}

/// Sign-ins, refused sign-ins and sign-outs are in the audit log, with how
/// and from where (security R3).
#[test]
fn sign_ins_are_in_the_audit_log() {
    use base64::Engine;
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let call =
        |who: &str, method: &str, path: &str, body: Value| send(&base, method, path, &[("Authorization", who)], body);
    assert_eq!(call(&admin, "GET", "Cubes", Value::Null).status, 200);
    assert_eq!(call(&auth("Admin", "not-it"), "GET", "Cubes", Value::Null).status, 401);
    assert_eq!(call(&auth("nobody", "x"), "GET", "Cubes", Value::Null).status, 401);
    assert!(call(&admin, "POST", concat!("ActiveSession/", schema_alias!(), ".Close"), json!({})).status < 300);
    let a = call(&admin, "GET", "AuditLogEntries?$filter=ObjectType%20eq%20'User'", Value::Null);
    let lines: Vec<String> = a.json()["value"]
        .as_array()
        .map(|v| {
            v.iter()
                .map(|e| {
                    format!("{} | {}", e["UserName"].as_str().unwrap_or(""), e["Description"].as_str().unwrap_or(""))
                })
                .collect()
        })
        .unwrap_or_default();
    let has = |user: &str, text: &str| lines.iter().any(|l| l.starts_with(&format!("{user} |")) && l.contains(text));
    assert!(has("Admin", "Signed in with a password from 127.0.0.1"), "{lines:#?}");
    assert!(has("Admin", "Sign-in refused (a password) from 127.0.0.1"), "{lines:#?}");
    assert!(has("nobody", "Sign-in refused"), "{lines:#?}");
    assert!(has("Admin", "Signed out"), "{lines:#?}");
}

/// A request refused for its user's rights is in the audit log, with what
/// was asked: one answered `400` as the reference server answers (a change
/// of the model by a user who may not), and one answered `403` (an
/// administrator's act as a user it may not act as).
#[test]
fn refused_requests_are_in_the_audit_log() {
    use base64::Engine;
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let call = |who: &[(&str, &str)], method: &str, path: &str, body: Value| send(&base, method, path, who, body);
    let as_admin = [("Authorization", admin.as_str())];
    let a = call(&as_admin, "POST", "Users", json!({ "Name": "wren", "Password": "a-long-password" }));
    assert_eq!(a.status, 201, "{}", a.text);
    let wren = auth("wren", "a-long-password");
    let a = call(&[("Authorization", wren.as_str())], "POST", "Groups", json!({ "Name": "kites" }));
    assert_eq!(a.status, 400, "{}", a.text);
    let a = call(
        &[("Authorization", admin.as_str()), (saltydb_server::compat::IMPERSONATE_HEADER, "Admin")],
        "GET",
        "Cubes",
        Value::Null,
    );
    assert_eq!(a.status, 403, "{}", a.text);
    let a = call(&as_admin, "GET", "AuditLogEntries?$filter=ObjectType%20eq%20'Request'", Value::Null);
    let lines: Vec<String> = a.json()["value"]
        .as_array()
        .map(|v| {
            v.iter()
                .map(|e| {
                    format!("{} | {}", e["UserName"].as_str().unwrap_or(""), e["Description"].as_str().unwrap_or(""))
                })
                .collect()
        })
        .unwrap_or_default();
    assert!(lines.iter().any(|l| l == "wren | Refused: POST Groups"), "{lines:#?} {}", a.text);
    assert!(lines.iter().any(|l| l == "Admin | Refused: act as Admin"), "{lines:#?}");
}

/// The caches of all cubes together stay within `Server.CacheMemoryMb`:
/// past it, the cubes used longest ago give theirs up, and what they then
/// answer is the same (memory audit 1, 2, 8).
#[test]
fn caches_are_kept_within_their_budget() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = DatabaseConfig::in_dir("db", dir.path().to_path_buf());
    db.storage.sync_mode = SyncMode::Never;
    let mut config = Config { databases: vec![db], ..Config::default() };
    config.server.cache_memory_mb = 1;
    let served = saltydb_server::testkit::serve(&config);
    let base = served.api();
    let dim = |name: &str| {
        let mut elements: Vec<Value> = (0..300).map(|i| json!({ "Name": format!("{name}{i:03}") })).collect();
        let mut edges = Vec::new();
        for g in 0..30 {
            elements.push(json!({ "Name": format!("{name}G{g:02}"), "Type": "Consolidated" }));
            for i in 0..10 {
                edges.push(json!({ "ParentName": format!("{name}G{g:02}"), "ComponentName": format!("{name}{:03}", g * 10 + i), "Weight": 1 }));
            }
        }
        let (s, v) = call(
            &base,
            "POST",
            "Dimensions",
            json!({ "Name": name, "Hierarchies": [{ "Name": name, "Elements": elements, "Edges": edges }] }),
        );
        assert_eq!(s, 201, "{v}");
    };
    dim("Berm");
    dim("Sluice");
    let (s, v) = call(
        &base,
        "POST",
        "Cubes",
        json!({ "Name": "Levee", "Dimensions@odata.bind": ["Dimensions('Berm')", "Dimensions('Sluice')"] }),
    );
    assert_eq!(s, 201, "{v}");
    let cells: Vec<Value> = (0..150)
        .map(|i| json!({ "Cells": [{ "Tuple@odata.bind": [format!("Dimensions('Berm')/Hierarchies('Berm')/Elements('Berm{i:03}')"), format!("Dimensions('Sluice')/Hierarchies('Sluice')/Elements('Sluice{:03}')", (i * 7) % 150)] }], "Value": i + 1 }))
        .collect();
    for c in cells {
        let (s, v) = call(&base, "POST", concat!("Cubes('Levee')/", schema_alias!(), ".Update"), c);
        assert!(s < 300, "{v}");
    }
    let mdx = json!({ "MDX": concat!("SELECT {", name_prefix!(), "SUBSETALL([Berm].[Berm])} ON 0, {", name_prefix!(), "SUBSETALL([Sluice].[Sluice])} ON 1 FROM [Levee]") });
    let total = |v: &Value| -> f64 { v["Cells"].as_array().unwrap().iter().filter_map(|c| c["Value"].as_f64()).sum() };
    let (s, first) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", mdx.clone());
    assert_eq!(s, 201, "{first}");
    let held = || -> usize {
        served.registry.databases().flat_map(|d| d.model().cubes().map(|c| c.kept_bytes()).collect::<Vec<_>>()).sum()
    };
    // (The query fills them past the budget; under load the keeper may
    // have been round already.)
    println!("held after the query: {}", held());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while held() > 1 << 20 {
        assert!(std::time::Instant::now() < deadline, "caches still hold {} bytes", held());
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let (_, again) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", mdx);
    assert_eq!(total(&again), total(&first));
}

/// Wrong passwords for a name are free five times, then each one holds its
/// sender off for longer (the right password too, while it lasts); the only
/// administrator is never disabled by them (security M10).
#[test]
fn guessed_passwords_are_held_off() {
    use base64::Engine;
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| {
        c.security.mode = saltydb_server::config::SecurityMode::Basic;
        c.security.maximum_login_attempts = 3;
    });
    let status =
        |who: &str| send(&base, "GET", "Dimensions?$top=1&$select=Name", &[("Authorization", who)], json!({})).status;
    assert_eq!(status(&admin), 200);
    let a = send(
        &base,
        "POST",
        "Users",
        &[("Authorization", &admin)],
        json!({ "Name": "ottoline", "Password": "pw-of-some-length" }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    // Three wrong passwords disable a user...
    for _ in 0..3 {
        assert_eq!(status(&auth("ottoline", "wrong")), 401);
    }
    assert_eq!(status(&auth("ottoline", "pw-of-some-length")), 401, "disabled after three");
    // ...but not the only administrator, who signs in after them.
    for _ in 0..4 {
        assert_eq!(status(&auth("Admin", "wrong")), 401);
    }
    assert_eq!(status(&admin), 200, "the only administrator stays enabled");
    // Five in a row and the sixth attempt is not looked at, right or wrong,
    // for a second; then the right password signs in again.
    for _ in 0..5 {
        assert_eq!(status(&auth("Admin", "wrong")), 401);
    }
    assert_eq!(status(&admin), 401, "held off after five wrong passwords in a row");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while status(&admin) != 200 {
        assert!(std::time::Instant::now() < deadline, "the hold never ended");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // A name that is nobody's is held off the same way (it tells nothing).
    for _ in 0..5 {
        assert_eq!(status(&auth("nobody-here", "wrong")), 401);
    }
    assert_eq!(status(&auth("nobody-here", "wrong")), 401);
}

/// With `Security.PasswordChangeNeedsCurrent`, a user's change of their own
/// password gives the current one (`CurrentPassword`); a wrong or missing
/// one changes nothing. An administrator changing another user's password
/// gives none.
#[test]
fn a_change_of_ones_own_password_can_need_the_current_one() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| {
        c.security.mode = saltydb_server::config::SecurityMode::Basic;
        c.security.password_change_needs_current = true;
    });
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let a = send(
        &base,
        "POST",
        "Users",
        &[("Authorization", &admin)],
        json!({ "Name": "juno", "Password": "first-password" }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    let patch = |who: &str, pw: &str, path: &str, body: Value| {
        send(&base, "PATCH", path, &[("Authorization", &auth(who, pw))], body)
    };
    for body in [
        json!({ "Password": "second-password" }),
        json!({ "Password": "second-password", "CurrentPassword": "not-it" }),
    ] {
        let a = patch("juno", "first-password", "ActiveUser", body);
        assert!(a.status == 403 && a.text.contains("CurrentPassword"), "{} {}", a.status, a.text);
    }
    let a = patch(
        "juno",
        "first-password",
        "ActiveUser",
        json!({ "Password": "second-password", "CurrentPassword": "first-password" }),
    );
    assert_eq!(a.status, 200, "{}", a.text);
    assert!(a.json().get("CurrentPassword").is_none());
    // The administrator sets another user's password without theirs.
    let a =
        send(&base, "PATCH", "Users('juno')", &[("Authorization", &admin)], json!({ "Password": "third-password" }));
    assert_eq!(a.status, 200, "{}", a.text);
    assert_eq!(patch("juno", "third-password", "ActiveUser", json!({ "FriendlyName": "J" })).status, 200);
}

/// `Server.Tls.MinVersion` `1.3` refuses a client that speaks TLS 1.2 only
/// and serves one that speaks 1.3; by default both are served.
#[test]
fn the_oldest_tls_version_can_be_set() {
    let dir = tempfile::tempdir().unwrap();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let (cert_file, key_file) = (dir.path().join("server.crt"), dir.path().join("server.key"));
    std::fs::write(&cert_file, cert.cert.pem()).unwrap();
    std::fs::write(&key_file, cert.signing_key.serialize_pem()).unwrap();
    let parsed: saltydb_server::config::TlsConfig = serde_json::from_value(json!({
        "CertificateFile": cert_file.to_string_lossy(),
        "KeyFile": key_file.to_string_lossy(),
        "MinVersion": "1.3"
    }))
    .unwrap();
    assert_eq!(parsed.min_version, saltydb_server::config::TlsVersion::V13);
    let serve = |tls: &saltydb_server::config::TlsConfig| -> u16 {
        let acceptor = saltydb_server::tls::acceptor(tls).unwrap();
        let mut config = Config::default();
        let mut db = DatabaseConfig::in_dir("db", dir.path().join(format!("data-{:?}", tls.min_version)));
        db.storage.sync_mode = SyncMode::Never;
        config.databases = vec![db];
        let registry = Arc::new(Registry::open(&config).unwrap());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let app = router(registry);
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async move {
                let listener = saltydb_server::tls::TlsListener::new(
                    tokio::net::TcpListener::from_std(listener).unwrap(),
                    acceptor,
                )
                .unwrap();
                axum::serve(listener, app).await.unwrap();
            });
        });
        port
    };
    // (A client held to one version: rustls itself, the HTTP client takes
    // no protocol versions.)
    let get = |port: u16, version: &'static rustls::SupportedProtocolVersion| -> Result<u16, String> {
        use std::io::{Read, Write};
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        let client = rustls::ClientConfig::builder_with_provider(Arc::new(saltydb_server::tls::crypto_provider()))
            .with_protocol_versions(&[version])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let conn = rustls::ClientConnection::new(Arc::new(client), name).map_err(|e| e.to_string())?;
        let sock = std::net::TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())?;
        sock.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let mut tls = rustls::StreamOwned::new(conn, sock);
        tls.write_all(b"GET /api/v1/Dimensions HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .map_err(|e| e.to_string())?;
        let mut head = [0u8; 12];
        tls.read_exact(&mut head).map_err(|e| e.to_string())?;
        std::str::from_utf8(&head[9..12])
            .map_err(|e| e.to_string())?
            .parse()
            .map_err(|e: std::num::ParseIntError| e.to_string())
    };
    let strict = serve(&parsed);
    assert!(get(strict, &rustls::version::TLS12).is_err(), "TLS 1.2 refused");
    assert_eq!(get(strict, &rustls::version::TLS13), Ok(200));
    let usual = serve(&saltydb_server::config::TlsConfig { min_version: Default::default(), ..parsed.clone() });
    for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
        assert_eq!(get(usual, version), Ok(200));
    }
}

/// With `Engine.LogOldValues`, `TransactionLogEntries` shows what each cell
/// held before its change beside who changed it (security audit R2).
#[test]
fn transaction_log_entries_show_old_values_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.engine.log_old_values = true);
    small_model(&base);
    let cells = |v: i64| {
        json!({ "Cells": [{ "Tuple@odata.bind": [
        "Dimensions('Region')/Hierarchies('Region')/Elements('North')",
        "Dimensions('Measure')/Hierarchies('Measure')/Elements('Units')"
    ] }], "Value": v })
    };
    assert_eq!(call(&base, "POST", concat!("Cubes('Sales')/", schema_alias!(), ".Update"), cells(3)).0, 204);
    assert_eq!(call(&base, "POST", concat!("Cubes('Sales')/", schema_alias!(), ".Update"), cells(4)).0, 204);
    let (s, v) = call(&base, "GET", "TransactionLogEntries?$filter=Cube%20eq%20'Sales'&$orderby=LSN", Value::Null);
    assert_eq!(s, 200, "{v}");
    let pairs: Vec<(Value, Value)> =
        v["value"].as_array().unwrap().iter().map(|e| (e["OldValue"].clone(), e["NewValue"].clone())).collect();
    assert_eq!(pairs, [(json!(0), json!(3)), (json!(3), json!(4))], "{v}");
    assert!(v["value"][1]["User"].is_string(), "{v}");
}

/// The engine's diagnostic switches are loggers: switched while the server
/// runs, their lines go to the event log (technical debt 13).
#[test]
fn diagnostic_switches_are_switched_as_loggers() {
    use saltydb_core::diagnostics::{on, Switch};
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let level = |name: &str| call(&base, "GET", &format!("Loggers('{name}')"), Value::Null).1["Level"].clone();
    let (s, v) = call(&base, "GET", "Loggers", Value::Null);
    assert_eq!(s, 200, "{v}");
    assert!(v["value"].as_array().unwrap().iter().any(|l| l["Name"] == "SalTyDB.CacheReport"), "{v}");
    let (s, v) = call(&base, "PATCH", "Loggers('SalTyDB.CacheReport')", json!({ "Level": "Debug" }));
    assert_eq!(s, 204, "{v}");
    assert!(on(Switch::CacheReport));
    assert_eq!(level("SalTyDB.CacheReport"), json!("Debug"));
    let (s, _) = call(&base, "PATCH", "Loggers('SalTyDB.CacheReport')", json!({ "Level": "Off" }));
    assert_eq!(s, 204);
    assert!(!on(Switch::CacheReport));
    assert_eq!(level("SalTyDB.CacheReport"), json!("Off"));
}

/// A long list of elements is written as it is sent, each with its
/// expansions: what it shows is what the same list shows a page at a time
/// (made the other way), with tags and without metadata. (Without metadata
/// the long list showed entity tags, and an element with an expansion was
/// made as a short list's is: 20,000 with their parents took 143 ms.)
#[test]
fn a_long_list_of_elements_shows_what_its_pages_show() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let mut elements = vec![json!({ "Name": "All", "Type": "Consolidated" })];
    let mut edges = Vec::new();
    for g in 0..10 {
        elements.push(json!({ "Name": format!("Group {g}"), "Type": "Consolidated" }));
        edges.push(json!({ "ParentName": "All", "ComponentName": format!("Group {g}"), "Weight": 1 }));
    }
    for e in 0..2_100 {
        elements.push(json!({ "Name": format!("Item {e}"), "Type": "Numeric" }));
        edges.push(
            json!({ "ParentName": format!("Group {}", e % 10), "ComponentName": format!("Item {e}"), "Weight": 1 }),
        );
        if e % 7 == 0 {
            // (Under a second parent.)
            edges.push(json!({ "ParentName": format!("Group {}", (e + 3) % 10), "ComponentName": format!("Item {e}"), "Weight": 2 }));
        }
    }
    let body = json!({ "Name": "Long", "Hierarchies": [{ "Name": "Long", "Elements": elements, "Edges": edges }] });
    let (s, v) = call(&base, "POST", "Dimensions", body);
    assert_eq!(s, 201, "{v}");
    let list = "Dimensions('Long')/Hierarchies('Long')/Elements";
    for query in [
        "$select=Name&$expand=Parents($select=Name)",
        "$select=Name,Level&$expand=Parents($select=Name,Level),Components($select=Name;$top=2)",
        "$expand=Parents",
        "$select=Name&$expand=Components($select=Name;$count=true),Hierarchy($select=Name)",
        "$select=Name",
        "",
    ] {
        for accept in ["application/json", "application/json;odata.metadata=none"] {
            let get = |more: &str| {
                let sep = if query.is_empty() || more.is_empty() { "" } else { "&" };
                let a = send(&base, "GET", &format!("{list}?{query}{sep}{more}"), &[("Accept", accept)], Value::Null);
                assert_eq!(a.status, 200, "{query} {more}: {}", a.text);
                a
            };
            let whole = get("");
            let all = whole.json()["value"].as_array().cloned().unwrap();
            assert_eq!(all.len(), 2_111, "{query}");
            let mut paged = Vec::new();
            for skip in (0..2_111).step_by(500) {
                paged.extend(get(&format!("$top=500&$skip={skip}")).json()["value"].as_array().cloned().unwrap());
            }
            assert_eq!(all, paged, "{query} ({accept})");
            let tagged = whole.text.contains("@odata.etag");
            assert_eq!(tagged, !accept.contains("none"), "{query} ({accept}): {}", &whole.text[..300]);
        }
    }
    // The hierarchy read whole, with its elements and edges (written as it
    // is sent from 2,000 on): the elements are those of the list, and its
    // tag is the header's, which a read naming it finds unchanged.
    let whole = "Dimensions('Long')/Hierarchies('Long')";
    let expand = "$expand=Elements($select=Name;$expand=Parents($select=Name)),Edges($select=ParentName,ComponentName)";
    let a = send(&base, "GET", &format!("{whole}?{expand}"), &[], Value::Null);
    assert_eq!(a.status, 200, "{}", a.text);
    let v = a.json();
    let listed = call(&base, "GET", &format!("{list}?$select=Name&$expand=Parents($select=Name)"), Value::Null).1;
    assert_eq!(v["Elements"], listed["value"]);
    assert_eq!(v["Edges"].as_array().unwrap().len(), 10 + 2_100 + 300);
    assert_eq!(v["Name"], json!("Long"));
    let tag = a.etag.clone().expect("a tag");
    assert_eq!(json!(tag), v["@odata.etag"]);
    let again = send(&base, "GET", &format!("{whole}?{expand}"), &[("If-None-Match", &tag)], Value::Null);
    assert_eq!(again.status, 304, "{}", again.text);
    // A request that cannot be answered is refused before anything is sent,
    // whichever way the answer would be written.
    for bad in [
        "$expand=Elements($filter=Bogus eq 1)",
        "$expand=Elements($select=Name;$orderby=Bogus)",
        "$expand=Elements($select=Name;$expand=Parents($filter=Bogus eq 1))",
        "$expand=Elements($select=Name;$expand=Bogus)",
        "$expand=Edges,Elements($top=3;$expand=Bogus)",
        "$expand=Edges,Elements($top=3;$expand=Parents($filter=Bogus eq 1))",
    ] {
        let a = send(&base, "GET", &format!("{whole}?{bad}"), &[], Value::Null);
        assert_eq!(a.status, 400, "{bad}: {}", &a.text[..a.text.len().min(300)]);
        // (The list by itself, with what it expands.)
        if let Some(inner) = bad.strip_prefix("$expand=Elements($select=Name;") {
            let inner = inner.strip_suffix(')').unwrap();
            let a = send(&base, "GET", &format!("{list}?$select=Name&{inner}"), &[], Value::Null);
            assert_eq!(a.status, 400, "{inner}: {}", &a.text[..a.text.len().min(300)]);
        }
    }
}

/// A page of the latest changes, by time or by LSN, is what the same page
/// is when every change of the logs is read and put in order: records of
/// one cell and of many (whose changes share a time and an LSN), over
/// several segments of the log, pages of every size and place. (It is made
/// from the end of the logs alone; every record was read for it before.)
#[test]
fn a_page_of_the_latest_changes_is_read_from_the_end_of_the_logs() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| c.storage.log_segment_bytes = 4096);
    small_model(&base);
    for region in ["East", "West"] {
        let (s, v) = call(
            &base,
            "POST",
            "Dimensions('Region')/Hierarchies('Region')/Elements",
            json!({ "Name": region, "Type": "Numeric" }),
        );
        assert_eq!(s, 201, "{v}");
    }
    let cell = |region: &str, measure: &str| {
        json!({ "Tuple@odata.bind": [
            format!("Dimensions('Region')/Hierarchies('Region')/Elements('{region}')"),
            format!("Dimensions('Measure')/Hierarchies('Measure')/Elements('{measure}')")
        ] })
    };
    let mut written = 0;
    // (The last are a record of four cells and two of one: a page of five
    // takes the two and the first three of the four.)
    for n in (0..400i64).chain([7, 1, 3]) {
        // One cell, or four in one record (every seventh), or three (every fifth).
        let body = if n % 7 == 0 {
            json!([
                { "Cells": [cell("North", "Units")], "Value": n },
                { "Cells": [cell("South", "Units")], "Value": n + 1 },
                { "Cells": [cell("East", "Units")], "Value": n + 2 },
                { "Cells": [cell("West", "Units")], "Value": n + 3 }
            ])
        } else if n % 5 == 0 {
            json!([
                { "Cells": [cell("West", "Units")], "Value": n },
                { "Cells": [cell("East", "Units")], "Value": n + 1 },
                { "Cells": [cell("South", "Units")], "Value": n + 2 }
            ])
        } else {
            json!({ "Cells": [cell(if n % 2 == 0 { "North" } else { "South" }, "Units")], "Value": n })
        };
        written += body.as_array().map_or(1, Vec::len);
        let (s, v) = call(&base, "POST", concat!("Cubes('Sales')/", schema_alias!(), ".Update"), body);
        assert_eq!(s, 204, "{v}");
    }
    // (Over several segments of a log.)
    fn segments(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).fold(0, |n, p| {
            n + if p.is_dir() { segments(&p) } else { usize::from(p.extension().is_some_and(|x| x == "sdtl")) }
        })
    }
    assert!(segments(dir.path()) > 3, "{} segments", segments(dir.path()));
    for order in ["TimeStamp%20desc", "LSN%20desc"] {
        for (top, skip) in [(1, 0), (2, 0), (3, 1), (5, 0), (4, 3), (7, 2), (10, 5), (40, 0), (200, 0), (5, 150)] {
            let page = format!("$orderby={order}&$top={top}&$skip={skip}");
            let (s, quick) = call(&base, "GET", &format!("TransactionLogEntries?{page}"), Value::Null);
            assert_eq!(s, 200, "{quick}");
            // (Counted: every change is read.)
            let (s, whole) = call(&base, "GET", &format!("TransactionLogEntries?{page}&$count=true"), Value::Null);
            assert_eq!(s, 200, "{whole}");
            assert!(whole["@odata.count"].as_u64().unwrap() >= written as u64, "{}", whole["@odata.count"]);
            assert_eq!(quick["value"], whole["value"], "{page}");
            assert!(!quick["value"].as_array().unwrap().is_empty() || skip >= written, "{page}");
        }
    }
}

/// With `Security.ReauthMinutes`, a session whose user gave their
/// credentials longer ago than that changes no user, group, security cell
/// or token, and takes no backup or configuration change (`401`, a
/// challenge), nor deletes a control cube; the same request with the
/// credentials sent again does. What
/// is not guarded (a read, a model change) goes on with the cookie alone.
/// Without the setting an old session may all of it.
#[test]
fn sensitive_changes_can_need_credentials_given_lately() {
    use base64::Engine;
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    for minutes in [0, 5] {
        let dir = tempfile::tempdir().unwrap();
        // (Outside the data folder, as a backup must be.)
        let outside = tempfile::tempdir().unwrap();
        let backups = outside.path().join("backups");
        let (base, registry) = start_with(dir.path(), |c| {
            c.security.mode = saltydb_server::config::SecurityMode::Basic;
            c.security.reauth_minutes = minutes;
            c.storage.backup_directory = Some(backups.clone());
        });
        let signed_in = http::get(&format!("{base}/Dimensions")).header("Authorization", &admin).call().unwrap();
        let cookie = signed_in.header("Set-Cookie").expect("a session").split(';').next().unwrap().to_string();
        let with_session =
            |method: &str, path: &str, body: Value| send(&base, method, path, &[("Cookie", &cookie)], body);
        // Just signed in: allowed.
        let a = with_session("POST", "Users", json!({ "Name": "ana", "Password": "a-long-password" }));
        assert_eq!(a.status, 201, "{}", a.text);
        registry.age_sign_ins(std::time::Duration::from_secs(600));
        let membership = json!({ "Cells": [{ "Tuple@odata.bind": [
            "Dimensions('}Clients')/Hierarchies('}Clients')/Elements('ana')",
            "Dimensions('}Groups')/Hierarchies('}Groups')/Elements('DataAdmin')"] }], "Value": "DataAdmin" });
        let guarded: Vec<(&str, &str, Value)> = vec![
            ("POST", "Users", json!({ "Name": "bea", "Password": "a-long-password" })),
            ("PATCH", "Users('ana')", json!({ "Enabled": false })),
            ("PATCH", "Users('ana')", json!({ "Groups@odata.bind": ["Groups('DataAdmin')"] })),
            ("POST", "Groups", json!({ "Name": "Auditors" })),
            ("POST", "Users('ana')/saltydb.CreateApiToken", json!({ "Name": "t" })),
            ("POST", concat!("Cubes('%7DClientGroups')/", schema_alias!(), ".Update"), membership.clone()),
            ("PATCH", "Cubes('%7DClientGroups')", json!({ "Rules": "" })),
            ("POST", "saltydb.Backup", json!({})),
            ("PATCH", "ActiveConfiguration", json!({ "Server": { "BatchParallelReads": 2 } })),
            ("DELETE", "Users('ana')", Value::Null),
            // (A group's element deleted: the group goes with its memberships.)
            ("DELETE", "Dimensions('%7DGroups')/Hierarchies('%7DGroups')/Elements('DataAdmin')", Value::Null),
            // (A control cube deleted: its memberships go as a clear takes them.)
            ("DELETE", "Cubes('%7DClientGroups')", Value::Null),
        ];
        for (method, path, body) in &guarded {
            let a = with_session(method, path, body.clone());
            if minutes == 0 {
                assert!(a.status < 300, "{method} {path}: {} {}", a.status, a.text);
            } else {
                assert!(
                    a.status == 401 && a.text.contains("ReauthMinutes"),
                    "{method} {path}: {} {}",
                    a.status,
                    a.text
                );
            }
        }
        if minutes == 0 {
            continue;
        }
        // A process run for the session changes no user, group or right
        // either, however it is told (a client added at the procedure's
        // end, a membership cell): the run fails and is rolled back. One
        // that changes the model only runs.
        for prolog in [
            "AddClient('cara');",
            "CellPutS('DataAdmin', '}ClientGroups', 'ana', 'DataAdmin');",
            "AssignClientToGroup('ana', 'DataAdmin');",
            "DimensionElementDelete('}Groups', 'DataAdmin');",
        ] {
            let a =
                with_session("POST", "ExecuteProcessWithReturn", json!({ "Process": { "PrologProcedure": prolog } }));
            assert!(a.status == 401 && a.text.contains("ReauthMinutes"), "{prolog}: {} {}", a.status, a.text);
        }
        let a = with_session(
            "POST",
            "ExecuteProcessWithReturn",
            json!({ "Process": { "PrologProcedure": "DimensionCreate('d0');" } }),
        );
        assert!(a.status < 300 && !a.text.contains("Aborted"), "{} {}", a.status, a.text);
        assert_eq!(send(&base, "GET", "Users('cara')", &[("Authorization", &admin)], Value::Null).status, 404);
        assert_eq!(send(&base, "GET", "Groups('DataAdmin')", &[("Authorization", &admin)], Value::Null).status, 200);
        // Nothing of it took.
        let v = send(&base, "GET", "Users('ana')?$expand=Groups", &[("Authorization", &admin)], Value::Null).json();
        assert_eq!(v["Enabled"], true, "{v}");
        assert_eq!(v["Groups"].as_array().map(Vec::len), Some(0), "{v}");
        // Not guarded: reads and model changes.
        assert_eq!(with_session("GET", "Dimensions", Value::Null).status, 200);
        assert_eq!(with_session("POST", "Dimensions", json!({ "Name": "d1" })).status, 201);
        // The credentials sent again with the request (and the cookie):
        // allowed, and the session counts as signed in lately from then on.
        let a = send(
            &base,
            "PATCH",
            "Users('ana')",
            &[("Cookie", &cookie), ("Authorization", &admin)],
            json!({ "Enabled": false }),
        );
        assert_eq!(a.status, 200, "{}", a.text);
        let a =
            with_session("POST", concat!("Cubes('%7DClientGroups')/", schema_alias!(), ".Update"), membership.clone());
        assert!(a.status < 300, "{} {}", a.status, a.text);
        let a = with_session("POST", "saltydb.Backup", json!({}));
        assert_eq!(a.status, 200, "{}", a.text);
        let a = with_session(
            "POST",
            "ExecuteProcessWithReturn",
            json!({ "Process": { "PrologProcedure": "AddClient('cara');" } }),
        );
        assert!(a.status < 300, "{} {}", a.status, a.text);
        assert_eq!(send(&base, "GET", "Users('cara')", &[("Authorization", &admin)], Value::Null).status, 200);
    }
}

/// `Security.PasswordHistory` refuses a user's last passwords (the current
/// one among them) over REST and in processes, and lets go of those past
/// it; `Security.PasswordMaxAgeDays` refuses a Basic sign-in with an older
/// password, and `Security.MaxInactiveDays` disables an account unused
/// longer at its next sign-in, the only administrator excepted from both;
/// `saltydb.AccessReview` shows when each account was last used and its
/// password set.
#[test]
fn account_rules_remember_expire_and_disable() {
    use base64::Engine;
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start_with(dir.path(), |c| {
        c.security.mode = saltydb_server::config::SecurityMode::Basic;
        c.security.password_history = 3;
        c.security.password_max_age_days = 30;
        c.security.max_inactive_days = 60;
    });
    let as_admin =
        |method: &str, path: &str, body: Value| send(&base, method, path, &[("Authorization", &admin)], body);
    let sign_in =
        |user: &str, pw: &str| send(&base, "GET", "Dimensions", &[("Authorization", &auth(user, pw))], Value::Null);
    for (name, pw) in [("rue", "rue-password-1"), ("sol", "sol-password-1")] {
        let a = as_admin("POST", "Users", json!({ "Name": name, "Password": pw }));
        assert_eq!(a.status, 201, "{}", a.text);
    }
    // History: the current password and the two before it are refused.
    let set = |pw: &str| as_admin("PATCH", "Users('rue')", json!({ "Password": pw }));
    assert_eq!(set("rue-password-2").status, 200);
    assert_eq!(set("rue-password-3").status, 200);
    for old in ["rue-password-1", "rue-password-2", "rue-password-3"] {
        let a = set(old);
        assert!(a.status == 400 && a.text.contains("one of the last 3"), "{old}: {} {}", a.status, a.text);
    }
    // A process is told the same, and changes nothing.
    let a = as_admin(
        "POST",
        "ExecuteProcessWithReturn",
        json!({ "Process": { "PrologProcedure": "AssignClientPassword('rue', 'rue-password-2');" } }),
    );
    assert!(a.text.contains("MinorErrors"), "{}", a.text);
    assert_eq!(sign_in("rue", "rue-password-3").status, 200);
    // Her own change, the same.
    let a = send(
        &base,
        "PATCH",
        "ActiveUser",
        &[("Authorization", &auth("rue", "rue-password-3"))],
        json!({ "Password": "rue-password-2" }),
    );
    assert_eq!(a.status, 400, "{}", a.text);
    // A fourth one lets the first go.
    assert_eq!(set("rue-password-4").status, 200);
    assert_eq!(set("rue-password-1").status, 200);
    assert_eq!(sign_in("rue", "rue-password-1").status, 200);
    assert_eq!(sign_in("sol", "sol-password-1").status, 200);
    let review = as_admin("POST", "saltydb.AccessReview", json!({})).json();
    let rue = review["Users"].as_array().unwrap().iter().find(|u| u["Name"] == "rue").unwrap().clone();
    assert!(rue["LastActive"].as_str().is_some_and(|t| t.starts_with("20")), "{rue}");
    assert!(rue["PasswordSet"].as_str().is_some_and(|t| t.starts_with("20")), "{rue}");
    // A sign-in is noted as a use once a day: not again the same day, and
    // again a day on.
    let last_active = |name: &str| {
        let review = as_admin("POST", "saltydb.AccessReview", json!({})).json();
        review["Users"].as_array().unwrap().iter().find(|u| u["Name"] == name).unwrap()["LastActive"].clone()
    };
    let before = last_active("sol");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(sign_in("sol", "sol-password-1").status, 200);
    assert_eq!(last_active("sol"), before);
    saltydb_server::auth::judge_accounts_days_ahead(1);
    assert_eq!(sign_in("sol", "sol-password-1").status, 200);
    assert_ne!(last_active("sol"), before);

    // 31 days on: a password set today is past its 30 days; the right one
    // is refused, the account stays enabled; the only administrator is
    // let in.
    saltydb_server::auth::judge_accounts_days_ahead(31);
    assert_eq!(sign_in("rue", "rue-password-1").status, 401);
    assert_eq!(sign_in("Admin", ADMIN_PASSWORD).status, 200);
    let users = as_admin("GET", "Users?$select=Name,Enabled", Value::Null).json();
    assert!(users["value"].as_array().unwrap().iter().all(|u| u["Enabled"] == true), "{users}");
    // 61 days on: unused for longer than 60, disabled at the sign-in.
    saltydb_server::auth::judge_accounts_days_ahead(61);
    assert_eq!(sign_in("sol", "sol-password-1").status, 401);
    let a = as_admin("GET", "Users('sol')?$select=Enabled", Value::Null).json();
    assert_eq!(a["Enabled"], false, "{a}");
    assert_eq!(as_admin("GET", "Users('Admin')?$select=Enabled", Value::Null).json()["Enabled"], true);
    let log = as_admin("GET", "AuditLogEntries?$filter=ObjectType%20eq%20'User'", Value::Null).json();
    let said: Vec<String> =
        log["value"].as_array().unwrap().iter().map(|e| e["Description"].as_str().unwrap_or("").to_string()).collect();
    assert!(said.iter().any(|d| d == "Disabled after 60 days unused"), "{said:?}");
    assert!(said.iter().any(|d| d.contains("the password is older than 30 days")), "{said:?}");
    // Today again: rue's password set anew lets her in.
    saltydb_server::auth::judge_accounts_days_ahead(0);
    assert_eq!(set("rue-password-5").status, 200);
    assert_eq!(sign_in("rue", "rue-password-5").status, 200);
    assert_eq!(sign_in("sol", "sol-password-1").status, 401);
}

/// `saltydb.ForgetUser` replaces a deleted user's name by one stand-in in
/// the audit log (its chain made again, checking whole), and as the author
/// of annotations; it says what it did in the audit log without the name.
/// A user that still exists is refused, and only a full administrator may.
#[test]
fn a_deleted_users_name_can_be_forgotten() {
    use base64::Engine;
    let auth = |user: &str, pw: &str| {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pw}")))
    };
    let admin = auth("Admin", ADMIN_PASSWORD);
    let dir = tempfile::tempdir().unwrap();
    let (base, registry) = start_with(dir.path(), |c| c.security.mode = saltydb_server::config::SecurityMode::Basic);
    let as_admin =
        |method: &str, path: &str, body: Value| send(&base, method, path, &[("Authorization", &admin)], body);
    for d in ["Area", "Figure"] {
        let e = if d == "Area" { "North" } else { "v" };
        let a = as_admin(
            "POST",
            "Dimensions",
            json!({ "Name": d, "Hierarchies": [{ "Name": d, "Elements": [{ "Name": e }] }] }),
        );
        assert_eq!(a.status, 201, "{}", a.text);
    }
    let a = as_admin(
        "POST",
        "Cubes",
        json!({ "Name": "Props", "Dimensions@odata.bind": ["Dimensions('Area')", "Dimensions('Figure')"] }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    // A dimension of the user's name keeps its own in the audit log.
    assert_eq!(as_admin("POST", "Dimensions", json!({ "Name": "WREN" })).status, 201);
    let a = as_admin(
        "POST",
        "Users",
        json!({ "Name": "wren", "Password": "wren-password-1", "Groups@odata.bind": ["Groups('ADMIN')"] }),
    );
    assert_eq!(a.status, 201, "{}", a.text);
    let wren = auth("wren", "wren-password-1");
    let member = |d: &str, e: &str| format!("Dimensions('{d}')/Hierarchies('{d}')/Members('{e}')");
    let note = json!({
        "Text": "checked by wren",
        "ApplicationContext": [{ "Facet@odata.bind": "ApplicationContextFacets('}Cubes')", "Value": "Props" }],
        "DimensionalContext@odata.bind": [member("Area", "North"), member("Figure", "v")],
    });
    let a = send(&base, "POST", "Annotations", &[("Authorization", &wren)], note);
    assert_eq!(a.status, 201, "{}", a.text);
    assert_eq!(send(&base, "POST", "Dimensions", &[("Authorization", &wren)], json!({ "Name": "d1" })).status, 201);
    // Still a user: refused. Not an administrator: refused.
    let a = as_admin("POST", "saltydb.ForgetUser", json!({ "Name": "wren" }));
    assert!(a.status == 400 && a.text.contains("delete the user first"), "{} {}", a.status, a.text);
    assert_eq!(as_admin("DELETE", "Users('wren')", Value::Null).status, 204);
    let log = registry.default_db().config().storage.data_directory.join(saltydb_core::audit::FILE);
    let before = std::fs::read_to_string(&log).unwrap();
    assert!(before.matches("wren").count() >= 4, "{before}");
    let a = as_admin("POST", "saltydb.ForgetUser", json!({ "Name": "WREN" }));
    assert_eq!(a.status, 200, "{}", a.text);
    let v = a.json();
    let stand_in = v["StandIn"].as_str().unwrap().to_string();
    assert!(stand_in.starts_with("erased-") && stand_in.len() == 17, "{v}");
    assert!(v["AuditLogEntries"].as_u64().unwrap() >= 4, "{v}");
    assert_eq!(v["Annotations"], 1, "{v}");
    let after = std::fs::read_to_string(&log).unwrap();
    assert_eq!(after.to_lowercase().matches("wren").count(), 1, "{after}");
    assert!(after.contains("\"object_type\":\"Dimension\",\"object_name\":\"WREN\""), "{after}");
    assert!(after.contains(&format!("\"{stand_in}\"")), "{after}");
    assert!(after.contains("A deleted user's name replaced by"), "{after}");
    assert_eq!(after.lines().count(), before.lines().count() + 1);
    assert!(saltydb_core::audit::verify(&log).is_ok(), "{:?}", saltydb_core::audit::verify(&log));
    let notes = as_admin("GET", "Annotations", Value::Null).json();
    assert_eq!(notes["value"][0]["Creator"], stand_in.as_str(), "{notes}");
    // The log goes on whole.
    assert_eq!(as_admin("POST", "Dimensions", json!({ "Name": "d2" })).status, 201);
    assert!(saltydb_core::audit::verify(&log).is_ok());
}
