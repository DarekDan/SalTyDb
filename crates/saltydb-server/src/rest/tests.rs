use super::*;

/// Every property selected (`$select=*`): `*` in the context, before
/// any other named, as on the reference server.
#[test]
fn a_star_selected_is_in_the_context() {
    let opts = |select: &[&str]| QueryOptions {
        select: Some(select.iter().map(|s| s.to_string()).collect()),
        ..QueryOptions::default()
    };
    assert_eq!(select_expand_context("Element", &opts(&["*"]), 0), "(*)");
    assert_eq!(select_expand_context("Element", &opts(&["Name", "*"]), 0), "(*,Name)");
    assert_eq!(select_expand_context("Element", &opts(&["Name"]), 0), "(Name)");
}

/// A thread outside any request is nobody: no name, no groups and not
/// an administrator (code that forgot to carry the caller across a
/// thread ran as one: architecture A11).
#[test]
fn outside_a_request_the_caller_is_nobody() {
    let p = std::thread::spawn(|| {
        let p = principal();
        (p.user.clone(), p.groups.clone(), p.admin)
    })
    .join()
    .unwrap();
    assert_eq!(p, (String::new(), Vec::new(), false));
}

/// Regression: a process or chore run that failed for a name not found
/// or taken was answered again on a node whose catalog had moved (its
/// `404`, and the `400` every "already exists" was marked with), so it ran
/// twice, though it may have committed or written files before failing.
/// A refusal for a name is answered again; a run is not.
#[test]
fn a_failed_run_is_never_answered_again() {
    let req = |path| Request {
        method: "POST",
        path,
        query: None,
        body: b"",
        upload: None,
        conditions: Conditions::default(),
    };
    let exists = || Error::exists("Dimension", "D");
    let missing = || Error::not_found("Dimension", "D");
    assert!(not_found(&Reply::from(exists()), &req("Dimensions")));
    assert!(not_found(&Reply::from(missing()), &req("Dimensions")));
    let run = req(concat!("Processes('p')/", crate::schema_alias!(), ".ExecuteWithReturn"));
    assert!(!not_found(&crate::process::ran(exists()), &run));
    assert!(!not_found(&crate::process::ran(missing()), &run));
    assert!(!not_found(&crate::process::ran(Error::invalid("x")), &req("ExecuteMDX")));
}

#[test]
fn iso_dates() {
    assert_eq!(iso_ms(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(iso_ms(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
    assert_eq!(iso_ms(951_782_400_000), "2000-02-29T00:00:00.000Z");
}

#[test]
fn selected_properties() {
    let entity = || {
        json!({ "@odata.etag": "W/\"1\"", "Name": "p", "HasSecurityAccess": false, "Code": "x" })
            .as_object()
            .cloned()
            .unwrap()
    };
    let sel = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let keys = |m: Map<String, Value>| m.keys().cloned().collect::<Vec<_>>();
    // Without one, or with `*`: everything, and no `@odata.id`.
    assert_eq!(select_props(entity(), None, Some("P('p')".into())), entity());
    assert_eq!(select_props(entity(), Some(&sel(&["*", "Code"])), Some("P('p')".into())), entity());
    // Annotations stay; names match whatever their case.
    assert_eq!(keys(select_props(entity(), Some(&sel(&["code"])), None)), ["@odata.etag", "Code"]);
    // The entity is named where its key is not among them.
    let m = select_props(entity(), Some(&sel(&["Code"])), Some("P('p')".into()));
    assert_eq!(m["@odata.id"], json!("P('p')"));
    assert_eq!(keys(m), ["@odata.id", "@odata.etag", "Code"]);
    assert!(!select_props(entity(), Some(&sel(&["name", "Code"])), Some("P('p')".into())).contains_key("@odata.id"));
    assert_eq!(keys(select_props(entity(), Some(&sel(&["Nothing"])), None)), ["@odata.etag"]);
}

#[test]
fn the_context_comes_first() {
    let mut v = json!({ "Name": "p", "Code": "x" });
    prepend_context(&mut v, "$metadata#P/$entity".into());
    assert_eq!(v.as_object().unwrap().keys().collect::<Vec<_>>(), ["@odata.context", "Name", "Code"]);
    let mut list = json!([1]);
    prepend_context(&mut list, "c".into());
    assert_eq!(list, json!([1]));
}

/// A list read from a body as it comes: each element handed over in
/// order; a body that is not JSON is refused as such even after an
/// element was refused; the first refusal stops the hand-over; a key
/// given twice counts the last time; strict as `parse_body` is.
#[test]
fn lists_are_read_from_bodies_as_they_come() {
    let read = |body: &str, key: Option<&str>, whole: bool, refuse: Option<i64>| {
        let mut seen: Vec<Option<Value>> = Vec::new();
        let r = read_list(body.as_bytes(), key, whole, |e| {
            let refused = refuse.is_some() && e.as_ref().and_then(|v| v.get("n")).and_then(Value::as_i64) == refuse;
            seen.push(e);
            match refused {
                true => Err(bad_request("refused")),
                false => Ok(()),
            }
        });
        (r, seen)
    };
    let (r, seen) = read(r#"{"a": 1, "Updates": [{"n": 1}, {"n": 2}], "b": [3]}"#, Some("Updates"), false, None);
    assert!(matches!(r, Ok(Listed::Under)));
    assert_eq!(seen, vec![None, Some(json!({"n": 1})), Some(json!({"n": 2}))]);
    // The first refusal is the answer, and nothing is handed over after it.
    let (r, seen) = read(r#"{"Updates": [{"n": 1}, {"n": 2}, {"n": 3}]}"#, Some("Updates"), false, Some(2));
    assert_eq!(r.err().map(|e| e.status), Some(400));
    assert_eq!(seen.len(), 3);
    // A body that is not JSON further on: refused as such.
    for bad in [
        r#"{"Updates": [{"n": 2}, {"n": 3},]}"#,
        r#"{"Updates": [{"n": 2}], "x": 1e999}"#,
        "{\"Updates\": [{\"n\": 2}], \"s\": \"a\nb\"}",
        r#"{"Updates": [{"n": 2}]} x"#,
    ] {
        let (r, _) = read(bad, Some("Updates"), false, Some(2));
        let e = r.err().expect(bad);
        assert!(String::from_utf8_lossy(&e.body_bytes()).contains("Invalid JSON"), "{bad}");
    }
    // A key given twice: the last counts (a list, or not one).
    let (r, seen) = read(r#"{"Updates": [{"n": 2}], "Updates": [{"n": 5}]}"#, Some("Updates"), false, Some(2));
    assert!(matches!(r, Ok(Listed::Under)));
    assert_eq!(seen.last(), Some(&Some(json!({"n": 5}))));
    let (r, _) = read(r#"{"Updates": [{"n": 2}], "Updates": 7}"#, Some("Updates"), false, Some(2));
    assert!(matches!(r, Ok(Listed::Other(v)) if v == json!({"Updates": 7})));
    // No such key, or no object: as a tree; an array is the list when allowed.
    assert!(
        matches!(read(r#"{"a": [1]}"#, Some("Updates"), false, None).0, Ok(Listed::Other(v)) if v == json!({"a": [1]}))
    );
    assert!(matches!(read(" \n", Some("Updates"), false, None).0, Ok(Listed::Other(v)) if v == json!({})));
    assert!(matches!(read("[1, 2]", Some("Updates"), false, None).0, Ok(Listed::Other(v)) if v == json!([1, 2])));
    let (r, seen) = read(r#"[{"n": 1}, 2]"#, None, true, None);
    assert!(matches!(r, Ok(Listed::Whole)));
    assert_eq!(seen, vec![None, Some(json!({"n": 1})), Some(json!(2))]);
    assert!(matches!(read(r#"{"": [1]}"#, None, true, None).0, Ok(Listed::Other(v)) if v == json!({"": [1]})));
}

#[test]
fn request_bodies() {
    assert_eq!(parse_body(b"").ok(), Some(json!({})));
    assert_eq!(parse_body(b" \r\n\t").ok(), Some(json!({})));
    assert_eq!(parse_body(br#"{"a":1}"#).ok(), Some(json!({ "a": 1 })));
    assert!(parse_body(b"{").is_err());
    // Strict JSON: no raw line break inside a string.
    assert!(parse_body(b"{\"a\":\"x\ny\"}").is_err());
}

/// A collection and a single entity decide alike whether they are
/// written as they are sent, on each of the conditions (they asked it
/// in their own words, the same conditions in another order).
#[test]
fn written_as_sent_decides_for_collections_and_entities_alike() {
    let model = Model::default();
    let dim = |name: &str, n: usize| {
        let mut d = Dimension::new(name).unwrap();
        for i in 0..n {
            d.add_element(name, &format!("e{i}"), ElementType::Numeric).unwrap();
        }
        Arc::new(d)
    };
    let (wide, narrow) = (dim("Wide", DIRECT_ELEMENTS + 500), dim("Narrow", 10));
    let q = |s: &str| QueryOptions::parse_query(Some(s)).unwrap().0;
    let entity = |node: &Node, opts: &QueryOptions| {
        let one = written_as_sent(&model, std::slice::from_ref(node), 1, opts);
        let streamed = matches!(stream_entity(&Arc::new(model.clone()), node, opts, String::new()), Ok(Some(_)));
        assert_eq!(one, streamed, "a single entity decides as written_as_sent does");
        one
    };
    let hierarchy = |d: &Arc<Dimension>| Node::Hierarchy(d.clone(), d.name().to_string());

    // Nothing listed: nothing to write.
    assert!(!written_as_sent(&model, &[], 0, &q("")));
    // A hierarchy expanding its many elements, as an entity and as a
    // collection of one.
    let all = q("$expand=Elements");
    assert!(entity(&hierarchy(&wide), &all));
    assert!(written_as_sent(&model, &[hierarchy(&wide)], 1, &all));
    // Two levels down.
    let deep = q("$expand=Hierarchies($expand=Elements)");
    assert!(entity(&Node::Dimension(wide.clone()), &deep));
    assert!(written_as_sent(&model, &[Node::Dimension(wide.clone())], 1, &deep));
    // Few elements: made whole.
    assert!(!entity(&hierarchy(&narrow), &all));
    assert!(!written_as_sent(&model, &[hierarchy(&narrow)], 1, &all));
    // The same many elements filtered on the way: an expansion that
    // could fail half way is made whole, large or not.
    let filtered = q("$expand=Elements($filter=Name eq 'e1')");
    assert!(!entity(&hierarchy(&wide), &filtered));
    assert!(!written_as_sent(&model, &[hierarchy(&wide)], 1, &filtered));

    // Many elements listed by themselves.
    let elements = match hierarchy(&wide).nav(&model, "Elements") {
        Some(Nav::Many(list)) => list,
        _ => panic!("elements"),
    };
    let n = elements.len();
    assert!(written_as_sent(&model, &elements, n, &q("")));
    assert!(written_as_sent(&model, &elements, n, &q("$expand=Parents")));
    // Not after a `$top` leaves few of them.
    assert!(!written_as_sent(&model, &elements, 10, &q("")));
    // Not where an expansion is filtered, however many there are.
    assert!(!written_as_sent(&model, &elements, n, &q("$expand=Parents($filter=Name eq 'x')")));
    // Nor where an expansion names nothing there is.
    assert!(!written_as_sent(&model, &elements, n, &q("$expand=Nothing")));
}

#[test]
fn keys_are_escaped() {
    assert_eq!(key("}ElementAttributes_P"), "('%7DElementAttributes_P')");
    assert_eq!(key("it's"), "('it''s')");
}

/// Regression [Bug-C2]: `Backend` decorators (`Secured` and `Sandboxed`)
/// forward `sandbox()` and `session_subsets()` regardless of decorator order.
#[test]
fn backend_decorators_forward_sandbox_and_session_subsets() {
    struct Stub {
        model: Arc<Model>,
    }
    impl Backend for Stub {
        fn model(&self) -> Arc<Model> {
            self.model.clone()
        }
        fn execute(&mut self, _ops: Vec<Op>) -> saltydb_core::Result<()> {
            Ok(())
        }
    }

    let mut stub = Stub { model: Arc::new(Model::default()) };
    let subsets = vec![(
        "D".to_string(),
        "D".to_string(),
        saltydb_core::dimension::Subset { name: "S".into(), elements: vec!["a".into()], expression: None },
    )];
    let mut in_session = InSession { inner: &mut stub, subsets: subsets.clone(), seen: std::cell::RefCell::new(None) };
    let mut sandboxed = Sandboxed { inner: &mut in_session, owner: "u1".into(), name: "sb".into() };
    // Sandboxed wrapping InSession must still expose session_subsets.
    assert_eq!(sandboxed.session_subsets().len(), 1);
    assert_eq!(sandboxed.sandbox(), Some(("u1".into(), "sb".into())));

    // Secured wrapping Sandboxed + InSession must preserve both sandbox() and session_subsets().
    let secured = Secured {
        inner: &mut sandboxed,
        principal: saltydb_core::security::Principal::new("u1".into(), Vec::new(), false).into(),
        fresh: true,
    };
    assert_eq!(secured.sandbox(), Some(("u1".into(), "sb".into())));
    assert_eq!(secured.session_subsets().len(), 1);
}
