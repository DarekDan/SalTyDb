//! The `$metadata` document against what the server answers.

use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use super::*;

/// A model with one of everything the service lists.
pub fn everything(s: &Server) {
    small(s);
    put(s, "a", "v", 3);
    let h = "Dimensions('A')/Hierarchies('A')";
    s.ok("POST", &format!("{h}/ElementAttributes"), json!({ "Name": "Caption", "Type": "Alias" }));
    s.ok("POST", &format!("{h}/Subsets"), json!({ "Name": "Some", "Expression": "{[A].[A].[a]}" }));
    s.ok(
        "POST",
        "Cubes('C')/Views",
        json!({ "@odata.type": concat!("#", type_namespace!(), ".MDXView"), "Name": "V", "MDX": "SELECT {[A].[A].Members} ON 0, {[M].[M].[v]} ON 1 FROM [C]" }),
    );
    s.ok("POST", "Processes", json!({ "Name": "P", "PrologProcedure": "x = 1;" }));
    s.ok(
        "POST",
        "Chores",
        json!({ "Name": "Ch", "StartTime": "2030-01-01T00:00:00Z", "Frequency": "P1DT00H00M00S", "Tasks": [{ "Process@odata.bind": "Processes('P')", "Parameters": [] }] }),
    );
    s.ok("POST", "Sandboxes", json!({ "Name": "Box", "IncludeInSandboxDimension": false }));
    s.ok("POST", "Groups", json!({ "Name": "G1" }));
    s.ok("POST", "Users", json!({ "Name": "u1", "Password": "pw", "Groups@odata.bind": ["Groups('G1')"] }));
    s.ok(
        "POST",
        "Annotations",
        json!({ "Text": "n", "ApplicationContext": [{ "Facet@odata.bind": "ApplicationContextFacets('}Cubes')", "Value": "C" }],
            "DimensionalContext@odata.bind": ["Dimensions('A')/Hierarchies('A')/Members('a')", "Dimensions('M')/Hierarchies('M')/Members('v')"] }),
    );
    s.ok("POST", concat!("Processes('P')/", schema_alias!(), ".ExecuteWithReturn"), json!({}));
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "double",
        Value::Number(_) => "int",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// What each collection and entity answers with: the names and kinds of
/// their properties (`--ignored --nocapture`), to write the schema from.
#[test]
#[ignore]
fn what_the_service_answers() {
    let s = serve();
    everything(&s);
    let cellset = s.post("ExecuteMDX", json!({ "MDX": "SELECT {[A].[A].Members} ON 0, {[M].[M].[v]} ON 1 FROM [C]" }));
    let id = cellset.body["ID"].as_str().unwrap_or("").to_string();
    let h = "Dimensions('A')/Hierarchies('A')";
    let paths: Vec<String> = [
        "",
        "Dimensions",
        "Cubes",
        "Users",
        "Groups",
        "Cellsets",
        "Processes",
        "Chores",
        "Sandboxes",
        "Sessions",
        "Threads",
        "Annotations",
        "ApplicationContextFacets",
        "Contents",
        "ProcessDebugContexts",
        "MessageLogEntries",
        "TransactionLogEntries",
        "AuditLogEntries",
        "ErrorLogFiles",
        "Loggers",
        "Configuration",
        "Server",
        "ActiveConfiguration",
        "StaticConfiguration",
        "ActiveUser",
        "ActiveSession",
    ]
    .iter()
    .map(|p| p.to_string())
    .chain([
        h.to_string(),
        format!("{h}/Elements"),
        format!("{h}/Edges"),
        format!("{h}/ElementAttributes"),
        format!("{h}/Subsets"),
        format!("{h}/Levels"),
        format!("{h}/Members"),
        format!("{h}/Elements('a')/LocalizedAttributes"),
        "Cubes('C')/Views".to_string(),
        format!("Cellsets('{id}')"),
        format!("Cellsets('{id}')/Axes"),
        format!("Cellsets('{id}')/Axes(0)/Tuples"),
        format!("Cellsets('{id}')/Axes(0)/Tuples(0)/Members"),
        format!("Cellsets('{id}')/Cells"),
        "Processes('P')".to_string(),
        "Chores('Ch')".to_string(),
        "Chores('Ch')/Tasks".to_string(),
        "Sessions?$expand=*".to_string(),
        "Threads?$expand=*".to_string(),
    ])
    .collect();
    for path in paths {
        let a = s.get(&path);
        let one = match a.body.get("value") {
            Some(Value::Array(items)) => items.first().cloned().unwrap_or(Value::Null),
            _ => a.body.clone(),
        };
        let keys: Vec<String> = one
            .as_object()
            .map(|o| o.iter().filter(|(k, _)| !k.starts_with('@')).map(|(k, v)| format!("{k}:{}", kind(v))).collect())
            .unwrap_or_default();
        let many = a.body.get("value").and_then(Value::as_array).map(Vec::len);
        println!(
            "## {path} [{}{}] {}",
            a.status,
            many.map(|n| format!(", {n} items")).unwrap_or_default(),
            keys.join(" ")
        );
    }
}

/// What the service answers is what `$metadata` declares: every entity
/// set and singleton of the schema answers, the service document lists
/// them, no entity holds a property its type does not declare (but the
/// open types), and every navigation property declared for the entities of
/// the model can be followed.
#[test]
fn the_service_answers_what_its_schema_declares() {
    use saltydb_server::schema;
    let s = serve();
    everything(&s);
    let cellset = s.post("ExecuteMDX", json!({ "MDX": "SELECT {[A].[A].Members} ON 0, {[M].[M].[v]} ON 1 FROM [C]" }));
    let id = cellset.body["ID"].as_str().expect("a cellset").to_string();
    let mut wrong: Vec<String> = Vec::new();
    let mut check = |path: &str, of: &str| -> Vec<Value> {
        let a = s.get(path);
        if a.status != 200 {
            wrong.push(format!("{path}: {} {}", a.status, a.text.chars().take(120).collect::<String>()));
            return Vec::new();
        }
        let items = match a.body.get("value") {
            Some(Value::Array(items)) => items.clone(),
            _ => vec![a.body.clone()],
        };
        let Some((declared, open)) = schema::declared(of) else {
            wrong.push(format!("{path}: no type {of}"));
            return items;
        };
        for item in &items {
            for key in item.as_object().into_iter().flat_map(|o| o.keys()) {
                if !key.contains('@') && !open && !declared.contains(&key.as_str()) {
                    wrong.push(format!("{path}: {of} does not declare {key}"));
                }
            }
        }
        items
    };
    // The sets and singletons.
    let mut seen_sets = 0;
    for (set, of) in schema::SETS {
        // (A cellset is read by its id: there is no list of them.)
        let path = if *set == "Cellsets" { format!("Cellsets('{id}')") } else { set.to_string() };
        check(&path, of);
        seen_sets += 1;
    }
    for (single, of) in schema::SINGLETONS {
        if !schema::SECTIONS.contains(of) {
            check(single, of);
        }
    }
    assert_eq!(seen_sets, schema::SETS.len());
    // The entities of the graph, and where each navigation property leads.
    let h = "Dimensions('A')/Hierarchies('A')";
    let entities: Vec<(String, &str)> = vec![
        ("Dimensions('A')".into(), "Dimension"),
        (h.into(), "Hierarchy"),
        (format!("{h}/Elements('Tot')"), "Element"),
        (format!("{h}/Edges"), "Edge"),
        (format!("{h}/ElementAttributes"), "ElementAttribute"),
        (format!("{h}/Subsets('Some')"), "Subset"),
        (format!("{h}/Levels"), "Level"),
        (format!("{h}/Members('a')"), "Member"),
        (format!("{h}/Elements('a')/LocalizedAttributes"), "LocalizedAttributes"),
        ("Cubes('C')".into(), "Cube"),
        ("Cubes('C')/Views('V')".into(), "View"),
        (format!("Cellsets('{id}')"), "Cellset"),
        (format!("Cellsets('{id}')/Axes(0)"), "CellsetAxis"),
        (format!("Cellsets('{id}')/Axes(0)/Tuples(0)"), "CellsetAxisTuple"),
        (format!("Cellsets('{id}')/Axes(0)/Tuples(0)/Members"), "TupleMember"),
        (format!("Cellsets('{id}')/Cells"), "CellsetCell"),
        ("Users('u1')".into(), "User"),
        ("Groups('G1')".into(), "Group"),
        ("Chores('Ch')".into(), "Chore"),
        ("Chores('Ch')/Tasks".into(), "ChoreTask"),
        ("Processes('P')".into(), "Process"),
    ];
    for (path, of) in &entities {
        let items = check(path, of);
        assert!(!items.is_empty(), "{path}: nothing to check");
    }
    // (Followed where the path names one entity.)
    let mut follow: Vec<String> = Vec::new();
    for (path, of) in entities.iter().filter(|(p, _)| p.ends_with(')')) {
        let e = schema::entity_type(of).unwrap();
        for nav in e.navigation {
            let a = s.get(&format!("{path}/{}", nav.name));
            // (A property that leads to one entity may lead to none.)
            let fine = a.status == 200 || (!nav.many && matches!(a.status, 204 | 404));
            if !fine {
                follow.push(format!(
                    "{path}/{}: {} {}",
                    nav.name,
                    a.status,
                    a.text.chars().take(100).collect::<String>()
                ));
            } else if a.status == 200 {
                let target = schema::declared(nav.target).unwrap();
                let items = match a.body.get("value") {
                    Some(Value::Array(items)) => items.clone(),
                    _ => vec![a.body.clone()],
                };
                for key in items.iter().flat_map(|i| i.as_object().into_iter().flat_map(|o| o.keys())) {
                    if !key.contains('@') && !target.1 && !target.0.contains(&key.as_str()) {
                        follow.push(format!("{path}/{}: {} does not declare {key}", nav.name, nav.target));
                    }
                }
            }
        }
    }
    wrong.extend(follow);
    wrong.sort();
    wrong.dedup();
    assert!(wrong.is_empty(), "{} differences:\n{}", wrong.len(), wrong.join("\n"));
    // The service document and `$metadata`.
    let listed = names_of(&s.get("").body);
    for (name, _) in schema::SETS.iter().chain(schema::SINGLETONS) {
        assert!(listed.iter().any(|n| n == name), "{name} is not in the service document");
    }
    let doc = s.get("$metadata");
    assert_eq!(doc.status, 200);
    for e in schema::ENTITIES {
        assert!(doc.text.contains(&format!("<EntityType Name=\"{}\"", e.name)), "{}", e.name);
    }
}

fn names_of(v: &Value) -> Vec<String> {
    v["value"].as_array().into_iter().flatten().filter_map(|x| x["name"].as_str().map(String::from)).collect()
}
