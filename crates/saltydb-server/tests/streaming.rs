//! Large cellsets are streamed (written cell by cell as the response is
//! sent): the streamed JSON matches what the regular rendering gives.

use saltydb_core::name_prefix;
use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use saltydb_server::compat::SCHEMA_ALIAS;

use saltydb_server::testkit::http::{self, Answered};
use std::sync::Arc;

use saltydb_core::config::SyncMode;
use saltydb_server::config::Config;
use saltydb_server::config::DatabaseConfig;
use saltydb_server::{router, Registry};
use serde_json::{json, Value};

fn start(dir: &std::path::Path) -> (String, Arc<Registry>) {
    let served = saltydb_server::testkit::serve_database("db", dir, |_| {});
    (served.api(), served.registry)
}

fn call(base: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
    let r = http::send(
        method,
        &format!("{base}/{path}"),
        &[("Content-Type", "application/json")],
        Some(body.to_string().as_bytes()),
    );
    let r = match r {
        Ok(r) => r,
        Err(e) => panic!("{e}"),
    };
    let status = r.code();
    // Read as a stream: the body may be larger than a string read allows.
    (status, serde_json::from_reader(r.into_reader()).unwrap_or(Value::Null))
}

#[test]
fn large_cellsets_are_streamed() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let (rows, cols) = (400usize, 300usize);
    for (d, n) in [("R", rows), ("C", cols)] {
        let elements: Vec<Value> = (0..n).map(|i| json!({ "Name": format!("{d}{i}") })).collect();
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
        json!({ "Name": "Big", "Dimensions@odata.bind": ["Dimensions('R')", "Dimensions('C')"] }),
    );
    assert_eq!(s, 201);
    // Every 7th cell holds its ordinal.
    let updates: Vec<Value> = (0..rows * cols)
        .filter(|i| i % 7 == 0)
        .map(|i| {
            json!({ "Tuple@odata.bind": [format!("Dimensions('R')/Hierarchies('R')/Elements('R{}')", i / cols), format!("Dimensions('C')/Hierarchies('C')/Elements('C{}')", i % cols)], "Value": i })
        })
        .collect();
    let (s, _) =
        call(&base, "POST", concat!("Cubes('Big')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    assert!(s < 300, "{s}");
    let mdx = json!({ "MDX": "SELECT {[C].[C].Members} ON 0, {[R].[R].Members} ON 1 FROM [Big]" });
    let (s, v) =
        call(&base, "POST", "ExecuteMDX?$expand=Axes($select=Ordinal),Cells($select=Ordinal,Value)", mdx.clone());
    assert_eq!(s, 201);
    let cells = v["Cells"].as_array().expect("cells");
    assert_eq!(cells.len(), rows * cols);
    for (i, c) in cells.iter().enumerate() {
        assert_eq!(c["Ordinal"], json!(i));
        let want = if i % 7 == 0 && i > 0 { json!(i) } else { Value::Null };
        assert_eq!(c["Value"], want, "cell {i}");
    }
    assert_eq!(v["Axes"].as_array().map(Vec::len), Some(2));
    assert!(v["ID"].is_string() && v["@odata.context"].is_string());
    // $top / $skip on the cells.
    let (_, v) = call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Ordinal;$skip=7;$top=3)", mdx.clone());
    let ords: Vec<Value> = v["Cells"].as_array().unwrap().iter().map(|c| c["Ordinal"].clone()).collect();
    assert_eq!(ords, vec![json!(7), json!(8), json!(9)]);

    // Reading a stored cellset's cells back.
    let (_, v) = call(&base, "POST", "ExecuteMDX", mdx.clone());
    let id = v["ID"].as_str().expect("id").to_string();
    let (s, v) = call(&base, "GET", &format!("Cellsets('{id}')/Cells?$select=Ordinal,Value"), Value::Null);
    assert_eq!(s, 200);
    assert!(v["@odata.context"].as_str().is_some_and(|c| c.contains("Cells")), "{}", v["@odata.context"]);
    let cells = v["value"].as_array().expect("value");
    assert_eq!(cells.len(), rows * cols);
    assert_eq!(cells[14], json!({ "Ordinal": 14, "Value": 14 }));
    let (_, v) = call(&base, "GET", &format!("Cellsets('{id}')/Cells?$select=Ordinal&$skip=5&$top=2"), Value::Null);
    assert_eq!(v["value"], json!([{ "Ordinal": 5 }, { "Ordinal": 6 }]));
    let (s, v) = call(&base, "GET", &format!("Cellsets('{id}')?$expand=Cells($select=Value)"), Value::Null);
    assert_eq!(s, 200);
    assert_eq!(v["ID"], json!(id));
    assert_eq!(v["Cells"].as_array().map(Vec::len), Some(rows * cols));
    assert_eq!(v["Cells"][21]["Value"], json!(21));
    // The compact format, streamed: a cell is the array of its values.
    let compact = concat!("$format=application/json;", schema_alias!(), ".compact=v0");
    let (s, v) =
        call(&base, "POST", &format!("ExecuteMDX?$expand=Cells($select=Ordinal,Value)&{compact}"), mdx.clone());
    assert_eq!(s, 201);
    assert!(v["@odata.context"].is_string());
    let value = v["value"].as_array().expect("value");
    assert!(value[0].is_string(), "the id comes first: {}", value[0]);
    let cells = value[1].as_array().expect("cells");
    assert_eq!(cells.len(), rows * cols);
    assert_eq!(cells[0], json!([0, null]));
    assert_eq!(cells[14], json!([14, 14]));
    assert_eq!(cells[15], json!([15, null]));
    // With the axes before the cells.
    let (_, v) = call(
        &base,
        "POST",
        &format!("ExecuteMDX?$expand=Axes($select=Cardinality),Cells($select=Value;$skip=14;$top=2)&{compact}"),
        mdx.clone(),
    );
    assert_eq!(v["value"][1], json!([[cols], [rows]]));
    assert_eq!(v["value"][2], json!([[14], [null]]));
    // The cells alone (nothing else selected).
    let (_, v) =
        call(&base, "GET", &format!("Cellsets('{id}')/Cells?$select=Value&$top=2&$skip=13&{compact}"), Value::Null);
    assert_eq!(v["value"], json!([[null], [14]]));
    // A partition: the box between two cells, in the order of the ordinals.
    let (begin, end) = (cols + 1, 3 * cols + 3);
    let (s, v) = call(
        &base,
        "GET",
        &format!("Cellsets('{id}')/{SCHEMA_ALIAS}.GetPartition(Begin={begin},End={end})?$select=Ordinal"),
        Value::Null,
    );
    assert_eq!(s, 200);
    let ords: Vec<u64> = v["value"].as_array().unwrap().iter().map(|c| c["Ordinal"].as_u64().unwrap()).collect();
    let want: Vec<u64> = (1..=3u64).flat_map(|r| (1..=3u64).map(move |c| r * cols as u64 + c)).collect();
    assert_eq!(ords, want);
    let (_, v) = call(
        &base,
        "GET",
        &format!("Cellsets('{id}')/{SCHEMA_ALIAS}.GetPartition(Begin=14,End=14)?$select=Ordinal,Value&{compact}"),
        Value::Null,
    );
    assert_eq!(v["value"], json!([[14, 14]]));
    let (s, _) = call(
        &base,
        "GET",
        &format!("Cellsets('{id}')/{SCHEMA_ALIAS}.GetPartition(Begin=0,End={})", rows * cols),
        Value::Null,
    );
    assert_eq!(s, 400);
    // A call cut short is a bad request too, not a failure of the server.
    for cut in [concat!(schema_alias!(), ".GetPartition("), concat!(schema_alias!(), ".GetPartition(Begin=0")] {
        let (s, _) = call(&base, "GET", &format!("Cellsets('{id}')/{cut}"), Value::Null);
        assert_eq!(s, 400, "{cut}");
    }
    // A filter, an order and a count are streamed too (the cells picked
    // first): the same cells as worked out from all of them.
    let (_, v) =
        call(&base, "GET", &format!("Cellsets('{id}')/Cells?$select=Ordinal&$filter=Ordinal lt 2"), Value::Null);
    assert_eq!(v["value"], json!([{ "Ordinal": 0 }, { "Ordinal": 1 }]));
    let held: Vec<usize> = (1..rows * cols).filter(|i| i % 7 == 0).collect();
    let (s, v) = call(
        &base,
        "GET",
        &format!("Cellsets('{id}')/Cells?$select=Ordinal,Value&$filter=Value gt 1000&$count=true&$top=3"),
        Value::Null,
    );
    assert_eq!(s, 200, "{v}");
    let over: Vec<usize> = held.iter().copied().filter(|i| *i > 1000).collect();
    assert_eq!(v["@odata.count"], json!(over.len()), "{}", v["@odata.count"]);
    let want: Vec<Value> = over.iter().take(3).map(|i| json!({ "Ordinal": i, "Value": i })).collect();
    assert_eq!(v["value"], json!(want));
    let (s, v) = call(
        &base,
        "GET",
        &format!("Cellsets('{id}')?$expand=Cells($select=Ordinal;$filter=Value ne null;$orderby=Value desc;$top=2;$count=true)"),
        Value::Null,
    );
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["Cells@odata.count"], json!(held.len()), "{}", v["Cells@odata.count"]);
    let top: Vec<Value> = held.iter().rev().take(2).map(|i| json!({ "Ordinal": i })).collect();
    assert_eq!(v["Cells"], json!(top));
    // A filter that cannot be worked out is refused as before.
    let (s, _) = call(&base, "GET", &format!("Cellsets('{id}')/Cells?$filter=Nonsense(Value)"), Value::Null);
    assert_eq!(s, 400);

    // Executing a view goes through the same streamed form.
    let (s, _) = call(
        &base,
        "POST",
        "Cubes('Big')/Views",
        json!({ "@odata.type": concat!("#", type_namespace!(), ".MDXView"), "Name": "all", "MDX": mdx["MDX"] }),
    );
    assert_eq!(s, 201);
    let (s, v) = call(
        &base,
        "POST",
        concat!("Cubes('Big')/Views('all')/", schema_alias!(), ".Execute?$expand=Cells($select=Ordinal,Value)"),
        json!({}),
    );
    assert_eq!(s, 201);
    assert_eq!(v["Cells"].as_array().map(Vec::len), Some(rows * cols));
    assert_eq!(v["Cells"][7], json!({ "Ordinal": 7, "Value": 7 }));
}

#[test]
fn large_collections_are_streamed() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let n = 60_000usize;
    let elements: Vec<Value> = (0..n).map(|i| json!({ "Name": format!("e{i}") })).collect();
    let (s, _) = call(
        &base,
        "POST",
        "Dimensions",
        json!({ "Name": "Wide", "Hierarchies": [{ "Name": "Wide", "Elements": elements }] }),
    );
    assert_eq!(s, 201);
    let path = "Dimensions('Wide')/Hierarchies('Wide')/Elements";
    let r = http::get(&format!("{base}/{path}?$select=Name&$count=true")).call().unwrap();
    assert!(r.header("ETag").is_some(), "element collections keep their entity tag");
    let v: Value = serde_json::from_reader(r.into_reader()).unwrap();
    assert!(v["@odata.context"].is_string());
    assert_eq!(v["@odata.count"], json!(n));
    let values = v["value"].as_array().expect("value");
    assert_eq!(values.len(), n);
    assert_eq!(values[123]["Name"], json!("e123"));
    assert_eq!(values[n - 1]["Name"], json!(format!("e{}", n - 1)));
    let (_, v) = call(&base, "GET", &format!("{path}?$select=Name&$skip=10&$top=2"), Value::Null);
    let names: Vec<&Value> = v["value"].as_array().unwrap().iter().map(|e| &e["Name"]).collect();
    assert_eq!(names, [&json!("e10"), &json!("e11")]);
    // Filters and ordering apply before the entities are written.
    let (_, v) = call(
        &base,
        "GET",
        &format!("{path}?$select=Name&$filter=startswith(Name,'e1')&$orderby=Name desc"),
        Value::Null,
    );
    let values = v["value"].as_array().expect("value");
    assert_eq!(values.len(), 11_111);
    assert_eq!(values[0]["Name"], json!("e19999"));

    // A single entity expanding a large collection.
    let r = http::get(&format!("{base}/Dimensions('Wide')/Hierarchies('Wide')?$select=Name&$expand=Elements($select=Name;$count=true),Dimension($select=Name)")).call().unwrap();
    assert!(r.header("ETag").is_some());
    let v: Value = serde_json::from_reader(r.into_reader()).unwrap();
    assert_eq!(v["Name"], json!("Wide"));
    assert_eq!(v["Dimension"]["Name"], json!("Wide"), "small expansions stay");
    assert_eq!(v["Elements@odata.count"], json!(n));
    let values = v["Elements"].as_array().expect("elements");
    assert_eq!(values.len(), n);
    assert_eq!(values[7]["Name"], json!("e7"));
    let (_, v) = call(
        &base,
        "GET",
        "Dimensions('Wide')/Hierarchies('Wide')?$select=Name&$expand=Elements($select=Name;$top=2)",
        Value::Null,
    );
    assert_eq!(v["Elements"].as_array().map(Vec::len), Some(2), "small after $top: not streamed");

    // Two levels deep: a dimension with its hierarchies and their elements.
    let (s, v) = call(
        &base,
        "GET",
        "Dimensions('Wide')?$select=Name&$expand=Hierarchies($select=Name;$expand=Elements($select=Name;$count=true))",
        Value::Null,
    );
    assert_eq!(s, 200);
    assert_eq!(v["Name"], json!("Wide"));
    let h = &v["Hierarchies"][0];
    assert_eq!(h["Name"], json!("Wide"));
    assert_eq!(h["Elements@odata.count"], json!(n));
    assert_eq!(h["Elements"].as_array().map(Vec::len), Some(n));
    assert_eq!(h["Elements"][n - 1]["Name"], json!(format!("e{}", n - 1)));
    // The same inside a collection.
    let (s, v) = call(&base, "GET", "Dimensions?$select=Name&$filter=Name eq 'Wide'&$expand=Hierarchies($select=Name;$expand=Elements($select=Name))", Value::Null);
    assert_eq!(s, 200);
    assert_eq!(v["value"][0]["Hierarchies"][0]["Elements"].as_array().map(Vec::len), Some(n));
    assert!(v["@odata.context"].is_string());
}

/// Time to answer `ExecuteMDX` over REST for grids of 40K and 1M cells
/// (server side and transfer of the JSON, without parsing it):
/// `cargo test --release -p saltydb-server --test streaming rest_cellset_times -- --ignored --nocapture`.
#[test]
#[ignore = "performance measurement"]
fn rest_cellset_times() {
    use saltydb_core::{CellValue, CellWrite, ElementType, Op};
    let dir = tempfile::tempdir().unwrap();
    let (base, registry) = start(dir.path());
    let db = registry.get("db").unwrap().clone();
    let mut ops = Vec::new();
    for (d, n) in [("R", 2000usize), ("C", 500)] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(Op::AddElement {
            dimension: d.into(),
            hierarchy: String::new(),
            name: "All".into(),
            element_type: ElementType::Consolidated,
        });
        for i in 0..n {
            ops.push(Op::AddElement {
                dimension: d.into(),
                hierarchy: String::new(),
                name: format!("{d}{i}"),
                element_type: ElementType::Numeric,
            });
            ops.push(Op::AddEdge {
                dimension: d.into(),
                hierarchy: String::new(),
                parent: "All".into(),
                child: format!("{d}{i}"),
                weight: 1.0,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["R".into(), "C".into()] });
    db.execute(ops).unwrap();
    let model = db.model();
    let cube = model.cube("Big").unwrap().clone();
    let r0 = model.resolve(&cube, &["R0".into(), "C0".into()]).unwrap();
    let cells: Vec<CellWrite> = (0..2000u32)
        .flat_map(|r| (0..500u32).filter(move |c| (r * 31 + c * 17) % 5 == 0).map(move |c| (r, c)))
        .map(|(r, c)| CellWrite {
            coords: vec![r0[0] + r, r0[1] + c],
            value: CellValue::Number(f64::from(r * 500 + c) + 0.5),
        })
        .collect();
    db.execute(vec![Op::WriteCells { cube: "Big".into(), cells }]).unwrap();
    drop(model);
    let fetch = |label: &str, mdx: &str, query: &str| {
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let r = http::post(&format!("{base}/ExecuteMDX{query}"))
                .header("Content-Type", "application/json")
                .send(&json!({ "MDX": mdx }).to_string())
                .unwrap();
            let first = t.elapsed();
            let mut n = 0u64;
            let mut reader = r.into_reader();
            let mut buf = vec![0u8; 1 << 16];
            loop {
                let k = std::io::Read::read(&mut reader, &mut buf).unwrap();
                if k == 0 {
                    break;
                }
                n += k as u64;
            }
            println!("{label}: headers after {first:?}, {:.1} MB in {:?}", n as f64 / 1e6, t.elapsed());
        }
    };
    let rows = concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([R].[R])}, 0)}");
    let cols = concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([C].[C])}, 0)}");
    fetch(
        "40K cells, values",
        &format!("SELECT {{HEAD({cols}, 20)}} ON 0, {rows} ON 1 FROM [Big]"),
        "?$expand=Cells($select=Ordinal,Value)",
    );
    fetch(
        "1M cells, values",
        &format!("SELECT {cols} ON 0, {rows} ON 1 FROM [Big]"),
        "?$expand=Cells($select=Ordinal,Value)",
    );
    fetch(
        "1M cells, values and axes",
        &format!("SELECT {cols} ON 0, {rows} ON 1 FROM [Big]"),
        "?$expand=Axes($expand=Tuples($expand=Members($select=Name))),Cells($select=Ordinal,Value,FormattedValue)",
    );
    fetch(
        "1M cells NON EMPTY, values and axes",
        &format!("SELECT NON EMPTY {cols} ON 0, NON EMPTY {rows} ON 1 FROM [Big]"),
        "?$expand=Axes($expand=Tuples($expand=Members($select=Name))),Cells($select=Ordinal,Value)",
    );
    // A long axis: 200,000 tuples of two members, one column.
    // (On one axis: the columns' hierarchy is in the tuples.)
    let long = format!("SELECT {{CROSSJOIN({rows}, {{HEAD({cols}, 100)}})}} ON 0 FROM [Big]");
    fetch(
        "200K rows of two members, names",
        &long,
        "?$expand=Axes($expand=Tuples($expand=Members($select=Name))),Cells($select=Value)",
    );
    fetch("200K rows of two members, tuples only", &long, "?$expand=Axes($expand=Tuples),Cells($select=Value)");
    fetch("200K rows of two members, no axes", &long, "?$expand=Cells($select=Value)");
    fetch(
        "200K rows of two members, all properties",
        &long,
        "?$expand=Axes($expand=Tuples($expand=Members)),Cells($select=Value)",
    );
    // The forms a dashboard client asks for: no metadata, and compact.
    let grid = format!("SELECT {cols} ON 0, {rows} ON 1 FROM [Big]");
    fetch(
        "1M cells, values, no metadata",
        &grid,
        "?$expand=Cells($select=Value)&$format=application/json;odata.metadata=none",
    );
    fetch(
        "1M cells, values, compact",
        &grid,
        concat!("?$expand=Cells($select=Value)&$format=application/json;", schema_alias!(), ".compact=v0"),
    );
    fetch("1M cells, values and axes, compact", &grid, concat!("?$expand=Axes($expand=Tuples($expand=Members($select=Name))),Cells($select=Value)&$format=application/json;", schema_alias!(), ".compact=v0"));
    // Eight 1M-cell queries: one after another, and as one batch (whose
    // reads run in parallel).
    let small = "?$expand=Cells($select=Value;$top=1)&$format=application/json;odata.metadata=none";
    for _ in 0..3 {
        let t = std::time::Instant::now();
        for _ in 0..8 {
            http::post(&format!("{base}/ExecuteMDX{small}"))
                .header("Content-Type", "application/json")
                .send(&json!({ "MDX": grid }).to_string())
                .unwrap()
                .into_string()
                .unwrap();
        }
        let one_by_one = t.elapsed();
        let requests: Vec<serde_json::Value> = (0..8)
            .map(|i| json!({ "id": i.to_string(), "method": "POST", "url": format!("ExecuteMDX{small}"), "headers": { "Content-Type": "application/json" }, "body": { "MDX": grid } }))
            .collect();
        let t = std::time::Instant::now();
        let body = http::post(&format!("{base}/$batch"))
            .header("Content-Type", "application/json")
            .send(&json!({ "requests": requests }).to_string())
            .unwrap()
            .into_string()
            .unwrap();
        assert_eq!(body.matches("\"status\":201").count(), 8, "{}", &body[..body.len().min(300)]);
        println!("eight 1M-cell queries: one by one {one_by_one:?}, as one batch {:?}", t.elapsed());
    }
    // Four of them with all their cells in the answer (compact).
    let full = concat!("?$expand=Cells($select=Value)&$format=application/json;", schema_alias!(), ".compact=v0");
    let read_all = |r: http::Response| {
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut r.into_reader(), &mut bytes).unwrap();
        bytes
    };
    for _ in 0..3 {
        let t = std::time::Instant::now();
        let mut total = 0;
        for _ in 0..4 {
            total += read_all(
                http::post(&format!("{base}/ExecuteMDX{full}"))
                    .header("Content-Type", "application/json")
                    .send(&json!({ "MDX": grid }).to_string())
                    .unwrap(),
            )
            .len();
        }
        let one_by_one = t.elapsed();
        let requests: Vec<serde_json::Value> = (0..4)
            .map(|i| json!({ "id": i.to_string(), "method": "POST", "url": format!("ExecuteMDX{full}"), "headers": { "Content-Type": "application/json" }, "body": { "MDX": grid } }))
            .collect();
        let t = std::time::Instant::now();
        let body = read_all(
            http::post(&format!("{base}/$batch"))
                .header("Content-Type", "application/json")
                .send(&json!({ "requests": requests }).to_string())
                .unwrap(),
        );
        let batch = t.elapsed();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["responses"].as_array().unwrap().len(), 4);
        assert!(
            parsed["responses"][3]["body"]["value"].is_array() || parsed["responses"][3]["body"].is_object(),
            "the bodies are JSON"
        );
        println!("four 1M-cell queries with their cells: one by one {one_by_one:?} ({total} bytes), as one batch {batch:?} ({} bytes)", body.len());
    }
    // A partition of a stored cellset.
    let created = http::post(&format!("{base}/ExecuteMDX?$select=ID"))
        .header("Content-Type", "application/json")
        .send(&json!({ "MDX": grid }).to_string())
        .unwrap()
        .into_string()
        .unwrap();
    let id = serde_json::from_str::<serde_json::Value>(&created).unwrap()["ID"].as_str().unwrap().to_string();
    for (label, query) in [
        (
            "partition of 250K cells",
            concat!(
                schema_alias!(),
                ".GetPartition(Begin=0,End=499999)?$select=Value&$format=application/json;odata.metadata=none"
            ),
        ),
        (
            "partition of 250K cells, compact",
            concat!(
                schema_alias!(),
                ".GetPartition(Begin=0,End=499999)?$select=Value&$format=application/json;",
                schema_alias!(),
                ".compact=v0"
            ),
        ),
    ] {
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let n = http::get(&format!("{base}/Cellsets('{id}')/{query}"))
                .call()
                .unwrap()
                .into_string()
                .map(|s| s.len())
                .unwrap_or(0);
            println!("{label}: {:.1} MB in {:?}", n as f64 / 1e6, t.elapsed());
        }
    }
    // The same grid through a sandbox that changes 20K of its cells.
    http::post(&format!("{base}/Sandboxes"))
        .header("Content-Type", "application/json")
        .send(&json!({ "Name": "S" }).to_string())
        .unwrap();
    let owner = db.model().sandboxes().next().unwrap().owner.clone();
    let cells: Vec<CellWrite> = (0..2000u32)
        .flat_map(|r| (0..10u32).map(move |c| (r, c * 7)))
        .map(|(r, c)| CellWrite { coords: vec![r0[0] + r, r0[1] + c], value: CellValue::Number(1.0) })
        .collect();
    let t = std::time::Instant::now();
    db.execute(vec![Op::SandboxWrite { owner, name: "S".into(), cube: "Big".into(), cells }]).unwrap();
    println!("20K cells written into a sandbox in {:?}", t.elapsed());
    fetch(
        "1M cells in a sandbox, values",
        &grid,
        "?$expand=Cells($select=Value)&$format=application/json;odata.metadata=none&!sandbox=S",
    );
    fetch(
        "totals in a sandbox",
        "SELECT {[C].[C].[All]} ON 0, {[R].[R].[All]} ON 1 FROM [Big]",
        "?$expand=Cells($select=Value)&$format=application/json;odata.metadata=none&!sandbox=S",
    );
    fetch(
        "totals outside",
        "SELECT {[C].[C].[All]} ON 0, {[R].[R].[All]} ON 1 FROM [Big]",
        "?$expand=Cells($select=Value)&$format=application/json;odata.metadata=none",
    );
    let t = std::time::Instant::now();
    http::post(&format!("{base}/Sandboxes('S')/{SCHEMA_ALIAS}.Publish"))
        .header("Content-Type", "application/json")
        .send("{}")
        .unwrap();
    println!("20K cells published in {:?}", t.elapsed());
    fetch(
        "totals after publishing",
        "SELECT {[C].[C].[All]} ON 0, {[R].[R].[All]} ON 1 FROM [Big]",
        "?$expand=Cells($select=Value)&$format=application/json;odata.metadata=none",
    );
}

/// Bulk writes and large element lists over REST:
/// `cargo test --release -p saltydb-server --test streaming rest_bulk_times -- --ignored --nocapture`.
#[test]
#[ignore = "performance measurement"]
fn rest_bulk_times() {
    use saltydb_core::{ElementType, Op};
    let dir = tempfile::tempdir().unwrap();
    let (base, registry) = start(dir.path());
    let db = registry.get("db").unwrap().clone();
    let mut ops = Vec::new();
    for (d, n) in [("R", 200_000usize), ("C", 50)] {
        ops.push(Op::CreateDimension { name: d.into() });
        ops.push(Op::AddElement {
            dimension: d.into(),
            hierarchy: String::new(),
            name: "All".into(),
            element_type: ElementType::Consolidated,
        });
        for i in 0..n {
            ops.push(Op::AddElement {
                dimension: d.into(),
                hierarchy: String::new(),
                name: format!("{d}{i}"),
                element_type: ElementType::Numeric,
            });
            ops.push(Op::AddEdge {
                dimension: d.into(),
                hierarchy: String::new(),
                parent: "All".into(),
                child: format!("{d}{i}"),
                weight: 1.0,
            });
        }
    }
    ops.push(Op::CreateCube { name: "Big".into(), dimensions: vec!["R".into(), "C".into()] });
    let t = std::time::Instant::now();
    db.execute(ops).unwrap();
    println!("model with a 200K-element dimension created in {:?}", t.elapsed());
    let get = |label: &str, path: &str| {
        for _ in 0..2 {
            let t = std::time::Instant::now();
            let r = http::get(&format!("{base}/{path}")).call().unwrap();
            let mut n = 0u64;
            let mut reader = r.into_reader();
            let mut buf = vec![0u8; 1 << 16];
            loop {
                let k = std::io::Read::read(&mut reader, &mut buf).unwrap();
                if k == 0 {
                    break;
                }
                n += k as u64;
            }
            println!("{label}: {:.1} MB in {:?}", n as f64 / 1e6, t.elapsed());
        }
    };
    get("200K element names", "Dimensions('R')/Hierarchies('R')/Elements?$select=Name");
    get("200K elements, all properties", "Dimensions('R')/Hierarchies('R')/Elements");
    get("first 100 of 200K elements", "Dimensions('R')/Hierarchies('R')/Elements?$select=Name&$top=100");
    get(
        "200K elements filtered by name and level",
        "Dimensions('R')/Hierarchies('R')/Elements?$select=Name&$filter=Level%20eq%200%20and%20startswith(Name,'R19')",
    );
    get(
        "200K elements ordered by name, first 100",
        "Dimensions('R')/Hierarchies('R')/Elements?$select=Name&$orderby=Name%20desc&$top=100",
    );
    get("element count", "Dimensions('R')/Hierarchies('R')/Elements/$count");
    get("200K edges", "Dimensions('R')/Hierarchies('R')/Edges");
    let mdx_members = |label: &str, mdx: &str| {
        let t = std::time::Instant::now();
        let r = http::post(&format!("{base}/ExecuteMDXSetExpression?$expand=Tuples($expand=Members($select=Name))"))
            .header("Content-Type", "application/json")
            .send(&json!({ "MDX": mdx }).to_string())
            .unwrap();
        let n = r.into_string().map(|s| s.len()).unwrap_or(0);
        println!("{label}: {:.1} MB in {:?}", n as f64 / 1e6, t.elapsed());
    };
    for _ in 0..2 {
        let t = std::time::Instant::now();
        let axis = saltydb_core::mdx::execute_set_with(
            &db.model(),
            concat!("{", name_prefix!(), "SUBSETALL([R].[R])}"),
            Default::default(),
            &saltydb_core::mdx::AllowAll,
            None,
        )
        .unwrap();
        println!("set expression in the engine: {} tuples in {:?}", axis.tuples.len(), t.elapsed());
    }
    mdx_members("set expression, 200K members", concat!("{", name_prefix!(), "SUBSETALL([R].[R])}"));
    {
        let t = std::time::Instant::now();
        for i in 0..20 {
            let (st, _) =
                call(&base, "POST", "Dimensions('R')/Hierarchies('R')/Elements", json!({ "Name": format!("new{i}") }));
            assert_eq!(st, 201);
        }
        println!("one element added to a 200K-element dimension: {:?} per request", t.elapsed() / 20);
        let t = std::time::Instant::now();
        for i in 0..20 {
            db.execute(vec![saltydb_core::Op::AddElement {
                dimension: "R".into(),
                hierarchy: String::new(),
                name: format!("core{i}"),
                element_type: saltydb_core::ElementType::Numeric,
            }])
            .unwrap();
        }
        println!("one element added in the engine: {:?} each", t.elapsed() / 20);
        let t = std::time::Instant::now();
        for i in 0..20 {
            let (st, _) = call(
                &base,
                "POST",
                "Dimensions('R')/Hierarchies('R')/Edges",
                json!({ "ParentName": "All", "ComponentName": format!("new{i}"), "Weight": 1 }),
            );
            assert!(st < 300, "{st}");
        }
        println!("one edge added: {:?} per request", t.elapsed() / 20);
        let t = std::time::Instant::now();
        for i in 0..20 {
            let (st, _) =
                call(&base, "GET", &format!("Dimensions('R')/Hierarchies('R')/Elements('R{}')", i * 7919), Value::Null);
            assert_eq!(st, 200);
        }
        println!("one element read: {:?} per request", t.elapsed() / 20);
    }
    for size in [1_000usize, 100_000] {
        let updates: Vec<Value> = (0..size)
            .map(|i| json!({ "Tuple@odata.bind": [format!("Dimensions('R')/Hierarchies('R')/Elements('R{}')", i * 2 % 200_000), format!("Dimensions('C')/Hierarchies('C')/Elements('C{}')", i % 50)], "Value": i + 1 }))
            .collect();
        let body = json!({ "Updates": updates }).to_string();
        for _ in 0..2 {
            let t = std::time::Instant::now();
            let r = http::post(&format!("{base}/Cubes('Big')/{SCHEMA_ALIAS}.UpdateCells"))
                .header("Content-Type", "application/json")
                .send(&body)
                .unwrap();
            println!(
                "UpdateCells of {size} cells ({:.1} MB): {} in {:?}",
                body.len() as f64 / 1e6,
                r.status(),
                t.elapsed()
            );
        }
    }
}

/// A long list of elements is written by the direct path: it is what the
/// general rendering gives (the same list asked for in pages too short for
/// the direct path), tags included, with and without attributes, for
/// names that need escaping, whatever is selected.
#[test]
fn elements_listed_match_the_general_rendering() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let n = 2_400usize;
    for d in ["Plain", "Tagged"] {
        let mut elements: Vec<Value> = (0..n).map(|i| json!({ "Name": format!("{d} \"{i}\" it's"), "Type": if i % 50 == 7 { "String" } else { "Numeric" } })).collect();
        elements.push(json!({ "Name": "All", "Type": "Consolidated" }));
        elements.push(json!({ "Name": "Half", "Type": "Consolidated" }));
        let mut edges: Vec<Value> = vec![json!({ "ParentName": "All", "ComponentName": "Half", "Weight": 1 })];
        edges.extend((0..n).filter(|i| i % 50 != 7).map(|i| json!({ "ParentName": if i % 2 == 0 { "Half" } else { "All" }, "ComponentName": format!("{d} \"{i}\" it's"), "Weight": 1 })));
        let (s, b) = call(
            &base,
            "POST",
            "Dimensions",
            json!({ "Name": d, "Hierarchies": [{ "Name": d, "Elements": elements, "Edges": edges }] }),
        );
        assert_eq!(s, 201, "{b}");
    }
    for (name, kind) in [("Region", "String"), ("Rate", "Numeric"), ("Code", "Alias")] {
        let (s, b) = call(
            &base,
            "POST",
            "Dimensions('Tagged')/Hierarchies('Tagged')/ElementAttributes",
            json!({ "Name": name, "Type": kind }),
        );
        assert_eq!(s, 201, "{b}");
    }
    let updates: Vec<Value> = (0..n)
        .step_by(3)
        .flat_map(|i| {
            let e = format!("Tagged \"{i}\" it's");
            [
                json!({ "Tuple@odata.bind": [format!("Dimensions('Tagged')/Hierarchies('Tagged')/Elements('{}')", e.replace('\'', "''")), "Dimensions('}ElementAttributes_Tagged')/Hierarchies('}ElementAttributes_Tagged')/Elements('Region')"], "Value": format!("region {}", i % 9) }),
                json!({ "Tuple@odata.bind": [format!("Dimensions('Tagged')/Hierarchies('Tagged')/Elements('{}')", e.replace('\'', "''")), "Dimensions('}ElementAttributes_Tagged')/Hierarchies('}ElementAttributes_Tagged')/Elements('Rate')"], "Value": i as f64 / 4.0 }),
            ]
        })
        .collect();
    let (s, b) = call(
        &base,
        "POST",
        concat!("Cubes('}ElementAttributes_Tagged')/", schema_alias!(), ".UpdateCells"),
        json!({ "Updates": updates }),
    );
    assert!(s < 300, "{s} {b}");
    for d in ["Plain", "Tagged"] {
        for query in ["", "$select=Name", "$select=name,Level,Index", "$select=Attributes,Name,Type,UniqueName"] {
            let path = format!("Dimensions('{d}')/Hierarchies('{d}')/Elements");
            let sep = if query.is_empty() { "" } else { "&" };
            let (s, direct) = call(&base, "GET", &format!("{path}?{query}"), Value::Null);
            assert_eq!(s, 200, "{direct}");
            let direct = direct["value"].as_array().unwrap().clone();
            assert_eq!(direct.len(), n + 2);
            let mut general = Vec::new();
            for skip in (0..n + 2).step_by(1_000) {
                let (s, page) = call(&base, "GET", &format!("{path}?{query}{sep}$top=1000&$skip={skip}"), Value::Null);
                assert_eq!(s, 200, "{page}");
                general.extend(page["value"].as_array().unwrap().iter().cloned());
            }
            assert_eq!(direct.len(), general.len());
            for (a, b) in direct.iter().zip(&general) {
                assert_eq!(a.to_string(), b.to_string(), "{d} {query}");
            }
        }
        // Edges likewise.
        for query in ["", "$select=ParentName", "$select=weight,ComponentName", "$select=*"] {
            let path = format!("Dimensions('{d}')/Hierarchies('{d}')/Edges");
            let sep = if query.is_empty() { "" } else { "&" };
            let (s, direct) = call(&base, "GET", &format!("{path}?{query}"), Value::Null);
            assert_eq!(s, 200, "{direct}");
            let direct = direct["value"].as_array().unwrap().clone();
            assert_eq!(direct.len(), n - n / 50 + 1);
            let mut general = Vec::new();
            for skip in (0..direct.len()).step_by(1_000) {
                let (s, page) = call(&base, "GET", &format!("{path}?{query}{sep}$top=1000&$skip={skip}"), Value::Null);
                assert_eq!(s, 200, "{page}");
                general.extend(page["value"].as_array().unwrap().iter().cloned());
            }
            assert_eq!(direct.len(), general.len());
            for (a, b) in direct.iter().zip(&general) {
                assert_eq!(a.to_string(), b.to_string(), "{d} {query}");
            }
        }
        // The tag of an element in the list is the tag of the element read by itself.
        let (_, list) =
            call(&base, "GET", &format!("Dimensions('{d}')/Hierarchies('{d}')/Elements?$select=Name"), Value::Null);
        let (_, one) =
            call(&base, "GET", &format!("Dimensions('{d}')/Hierarchies('{d}')/Elements('All')"), Value::Null);
        let listed = list["value"].as_array().unwrap().iter().find(|e| e["Name"] == "All").unwrap();
        assert_eq!(listed["@odata.etag"], one["@odata.etag"]);
    }
}

/// The members of an axis rendered by the direct path (`Members` with a
/// plain `$select` holding the key) are what the general rendering gives:
/// the same request with a `$top` no tuple reaches goes the general way.
#[test]
fn members_selected_match_the_general_rendering() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    for (d, n) in [("R", 6usize), ("C", 3)] {
        let elements: Vec<Value> = (0..n).map(|i| json!({ "Name": format!("{d} {i}'s") })).collect();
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
        "Dimensions('R')/Hierarchies('R')/ElementAttributes",
        json!({ "Name": "Colour", "Type": "String" }),
    );
    assert_eq!(s, 201);
    let (s, _) = call(
        &base,
        "POST",
        "Cubes",
        json!({ "Name": "Small", "Dimensions@odata.bind": ["Dimensions('R')", "Dimensions('C')"] }),
    );
    assert_eq!(s, 201);
    let mdx = "WITH MEMBER [C].[C].[Twice] AS [C].[C].[C 0's] * 2 \
               SELECT {[C].[C].Members, [C].[C].[Twice]} ON 0, {[R].[R].Members} ON 1 FROM [Small]";
    for select in [
        "Name",
        "name,UniqueName",
        "Name,Attributes",
        "Weight,Name,Type,Ordinal,IsPlaceholder,DisplayInfo,DisplayInfoAbove,UniqueName,Attributes",
    ] {
        let ask = |members: &str| {
            let (s, v) = call(
                &base,
                "POST",
                &format!("ExecuteMDX?$expand=Axes($expand=Tuples($expand=Members({members})))"),
                json!({ "MDX": mdx }),
            );
            assert_eq!(s, 201, "{v}");
            v["Axes"].clone()
        };
        let direct = ask(&format!("$select={select}"));
        let general = ask(&format!("$select={select};$top=50"));
        assert_eq!(direct, general, "$select={select}");
        assert_eq!(direct[1]["Tuples"].as_array().unwrap().len(), 6);
        assert_eq!(direct[1]["Tuples"][2]["Members"][0]["Name"], "R 2's");
        assert_eq!(direct[0]["Tuples"][3]["Members"][0]["Name"], "Twice");
    }
    // A long set is written as it is sent, its tuples and their members
    // straight from the axis: the same, and what a short set gives.
    let elements: Vec<Value> = (0..2_100).map(|i| json!({ "Name": format!("L \"{i}\"") })).collect();
    let (s, _) = call(
        &base,
        "POST",
        "Dimensions",
        json!({ "Name": "Long", "Hierarchies": [{ "Name": "Long", "Elements": elements }] }),
    );
    assert_eq!(s, 201);
    let set = "{CROSSJOIN({[Long].[Long].Members}, {[C].[C].[C 1's], [C].[C].[C 2's]})}";
    for select in [
        "Name",
        "UniqueName,name",
        "Weight,Name,Type,Ordinal,IsPlaceholder,DisplayInfo,DisplayInfoAbove,UniqueName,Attributes",
    ] {
        for tuples in ["", "$select=Ordinal;", "$select=*;"] {
            let ask = |mdx: &str, members: &str| {
                let (s, v) = call(
                    &base,
                    "POST",
                    &format!("ExecuteMDXSetExpression?$expand=Tuples({tuples}$expand=Members({members}))"),
                    json!({ "MDX": mdx }),
                );
                assert_eq!(s, 201, "{v}");
                v["Tuples"].as_array().unwrap().clone()
            };
            let direct = ask(set, &format!("$select={select}"));
            let general = ask(set, &format!("$select={select};$top=50"));
            assert_eq!(direct.len(), 4_200);
            assert_eq!(direct, general, "{tuples} $select={select}");
            assert_eq!(direct[4_199]["Ordinal"], 4_199);
            assert_eq!(direct[4_199]["Members"][0]["Name"], "L \"2099\"");
            let short = ask(&format!("{{HEAD({set}, 40)}}"), &format!("$select={select}"));
            assert_eq!(short[..39], direct[..39], "{tuples} $select={select}");
        }
    }
    // Members asked for whole (nothing selected), long set and short.
    for mdx in [set.to_string(), format!("{{HEAD({set}, 40)}}")] {
        let ask = |members: &str| {
            let (s, v) = call(
                &base,
                "POST",
                &format!("ExecuteMDXSetExpression?$expand=Tuples($expand=Members{members})"),
                json!({ "MDX": mdx }),
            );
            assert_eq!(s, 201, "{v}");
            v["Tuples"].clone()
        };
        let direct = ask("");
        assert_eq!(direct, ask("($top=50)"));
        assert_eq!(
            direct[3]["Members"][1]["DisplayInfo"],
            ask("($select=Name,DisplayInfo)")[3]["Members"][1]["DisplayInfo"]
        );
        assert_eq!(direct[3]["Members"][0].as_object().unwrap().len(), 9);
    }
    // The long axis of a cellset sent with its cells is written the same
    // way: what the cellset asked for without its cells gives.
    let (s, _) = call(
        &base,
        "POST",
        "Cubes",
        json!({ "Name": "Tall", "Dimensions@odata.bind": ["Dimensions('Long')", "Dimensions('C')"] }),
    );
    assert_eq!(s, 201);
    let tall = "SELECT {[C].[C].[C 0's]} ON 0, {[Long].[Long].Members} ON 1 FROM [Tall]";
    for axes in [
        "Axes($expand=Tuples($expand=Members($select=Name)))",
        "Axes($expand=Tuples($expand=Members($select=Name,UniqueName,Attributes)),Hierarchies($select=Name))",
        "Axes($expand=Tuples($expand=Members))",
        "Axes($expand=Tuples)",
        "Axes($select=Ordinal;$expand=Tuples($select=Ordinal;$expand=Members($select=Name,Weight)))",
        "Cube($select=Name),Axes($expand=Tuples($expand=Members($select=Name)))",
    ] {
        let (s, with_cells) =
            call(&base, "POST", &format!("ExecuteMDX?$expand={axes},Cells($select=Value)"), json!({ "MDX": tall }));
        assert_eq!(s, 201, "{with_cells}");
        let (s, alone) = call(&base, "POST", &format!("ExecuteMDX?$expand={axes}"), json!({ "MDX": tall }));
        assert_eq!(s, 201, "{alone}");
        assert_eq!(with_cells["Axes"][1]["Tuples"].as_array().unwrap().len(), 2_100, "{axes}");
        assert_eq!(with_cells["Axes"], alone["Axes"], "{axes}");
        assert_eq!(with_cells["Cube"], alone["Cube"], "{axes}");
        assert_eq!(with_cells["Cells"].as_array().unwrap().len(), 2_100);
        let keys = |v: &Value| {
            v.as_object().unwrap().keys().filter(|k| *k != "Cells" && *k != "ID").cloned().collect::<Vec<_>>()
        };
        assert_eq!(keys(&with_cells), keys(&alone), "{axes}");
    }
    let (s, _) = call(
        &base,
        "POST",
        "ExecuteMDX?$expand=Axes($expand=Tuples($expand=Nothing)),Cells($select=Value)",
        json!({ "MDX": tall }),
    );
    assert_eq!(s, 400);
    // A request that cannot be answered is refused, long set or not.
    let (s, _) = call(&base, "POST", "ExecuteMDXSetExpression?$expand=Tuples($expand=Nothing)", json!({ "MDX": set }));
    assert_eq!(s, 400);
}

/// Single-cell writes through REST with every commit synced, from 1, 16
/// and 64 clients, with writes admitted by the reads-first rule and without
/// it: what the rule costs writers that wait for the disk.
#[test]
#[ignore = "performance measurement"]
fn rest_concurrent_durable_writes() {
    for reads_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let mut db = DatabaseConfig::in_dir("db", dir.path().to_path_buf());
        db.storage.sync_mode = SyncMode::Always;
        config.databases = vec![db];
        config.server.read_priority = reads_first;
        let registry = Arc::new(Registry::open(&config).unwrap());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let app = router(registry.clone());
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async move {
                axum::serve(tokio::net::TcpListener::from_std(listener).unwrap(), app).await.unwrap();
            });
        });
        let base = format!("http://127.0.0.1:{port}/api/v1");
        for (d, n) in [("R", 64usize), ("C", 4)] {
            let elements: Vec<Value> = (0..n).map(|i| json!({ "Name": format!("{d}{i}") })).collect();
            assert_eq!(
                call(
                    &base,
                    "POST",
                    "Dimensions",
                    json!({ "Name": d, "Hierarchies": [{ "Name": d, "Elements": elements }] })
                )
                .0,
                201
            );
        }
        assert_eq!(
            call(
                &base,
                "POST",
                "Cubes",
                json!({ "Name": "W", "Dimensions@odata.bind": ["Dimensions('R')", "Dimensions('C')"] })
            )
            .0,
            201
        );
        for writers in [1usize, 16, 64] {
            let seconds = 3;
            let end = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
            let done: usize = std::thread::scope(|s| {
                let workers: Vec<_> = (0..writers)
                    .map(|w| {
                        let base = &base;
                        s.spawn(move || {
                            let agent = http::agent();
                            let body = json!({ "Cells": [{ "Tuple@odata.bind": [format!("Dimensions('R')/Hierarchies('R')/Elements('R{w}')"), "Dimensions('C')/Hierarchies('C')/Elements('C0')"] }], "Value": 1 }).to_string();
                            let mut n = 0;
                            while std::time::Instant::now() < end {
                                let r = agent.post(&format!("{base}/Cubes('W')/{SCHEMA_ALIAS}.Update")).header("Content-Type", "application/json").send(&body).unwrap();
                                assert_eq!(r.status(), 204);
                                n += 1;
                            }
                            n
                        })
                    })
                    .collect();
                workers.into_iter().map(|w| w.join().unwrap()).sum()
            });
            println!(
                "writes admitted reads first: {reads_first}; {writers} clients: {} commits/s",
                done as u64 / seconds
            );
        }
    }
}

/// `UpdateCells` takes a cell by its element names in the cube's order
/// (`Tuple`) as well as by element paths; a name that is no element, or a
/// tuple of the wrong length, is refused and nothing of the request is
/// written.
#[test]
fn cells_are_written_by_their_names() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    for d in ["R", "C"] {
        let elements: Vec<Value> = (0..3).map(|i| json!({ "Name": format!("{d}{i}") })).collect();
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
        json!({ "Name": "Named", "Dimensions@odata.bind": ["Dimensions('R')", "Dimensions('C')"] }),
    );
    assert_eq!(s, 201);
    let updates = json!({ "Updates": [
        { "Tuple": ["R0", "C1"], "Value": 5 },
        { "Tuple@odata.bind": ["Dimensions('R')/Hierarchies('R')/Elements('R2')", "Dimensions('C')/Hierarchies('C')/Elements('C2')"], "Value": 7 },
    ] });
    let (s, _) = call(&base, "POST", concat!("Cubes('Named')/", schema_alias!(), ".UpdateCells"), updates);
    assert!(s < 300, "{s}");
    let value = |r: &str, c: &str| {
        let mdx = json!({ "MDX": format!("SELECT {{[C].[C].[{c}]}} ON 0, {{[R].[R].[{r}]}} ON 1 FROM [Named]") });
        call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", mdx).1["Cells"][0]["Value"].clone()
    };
    assert_eq!((value("R0", "C1"), value("R2", "C2")), (json!(5), json!(7)));
    for bad in [
        json!([{ "Tuple": ["R0", "C9"], "Value": 1 }]),
        json!([{ "Tuple": ["R0"], "Value": 1 }]),
        json!([{ "Tuple": ["R1", "C1"], "Value": 1 }, { "Tuple": ["R1", "nope"], "Value": 2 }]),
    ] {
        let (s, _) =
            call(&base, "POST", concat!("Cubes('Named')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": bad }));
        assert!(s >= 400, "{s}");
    }
    assert_eq!(value("R1", "C1"), Value::Null, "nothing of a refused request is written");
}

/// `saltydb.LoadCells`: cells in a binary body (each position's names
/// once, cells as indexes into them), numbers and strings, in one
/// transaction; an unknown name or a body cut short is refused and nothing
/// of it is written.
#[test]
fn cells_are_loaded_in_bulk() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    let elements = |d: &str, extra: Option<&str>| {
        let mut e: Vec<Value> = (0..3).map(|i| json!({ "Name": format!("{d}{i}") })).collect();
        if let Some(s) = extra {
            e.push(json!({ "Name": s, "Type": "String" }));
        }
        json!({ "Name": d, "Hierarchies": [{ "Name": d, "Elements": e }] })
    };
    assert_eq!(call(&base, "POST", "Dimensions", elements("R", None)).0, 201);
    assert_eq!(call(&base, "POST", "Dimensions", elements("C", Some("Note"))).0, 201);
    assert_eq!(
        call(
            &base,
            "POST",
            "Cubes",
            json!({ "Name": "Bulk", "Dimensions@odata.bind": ["Dimensions('R')", "Dimensions('C')"] })
        )
        .0,
        201
    );
    let body = |names: &[&[&str]], cells: &[(&[u32], Option<f64>, Option<&str>)]| {
        let mut b = b"SDLC\x01".to_vec();
        b.extend((names.len() as u32).to_le_bytes());
        for list in names {
            b.extend((list.len() as u32).to_le_bytes());
            for n in *list {
                b.extend((n.len() as u32).to_le_bytes());
                b.extend(n.as_bytes());
            }
        }
        b.extend((cells.len() as u32).to_le_bytes());
        for (ix, num, text) in cells {
            for i in *ix {
                b.extend(i.to_le_bytes());
            }
            match (num, text) {
                (Some(x), _) => {
                    b.push(0);
                    b.extend(x.to_le_bytes());
                }
                (None, Some(s)) => {
                    b.push(1);
                    b.extend((s.len() as u32).to_le_bytes());
                    b.extend(s.as_bytes());
                }
                _ => unreachable!(),
            }
        }
        b
    };
    let load = |b: &[u8]| -> u16 {
        match http::post(&format!("{base}/Cubes('Bulk')/saltydb.LoadCells"))
            .header("Content-Type", "application/octet-stream")
            .send(b)
        {
            Ok(r) => r.code(),
            Err(ureq::Error::StatusCode(s)) => s,
            Err(e) => panic!("{e}"),
        }
    };
    let good = body(
        &[&["R2", "R0"], &["C1", "Note"]],
        &[(&[0, 0], Some(2.5), None), (&[1, 0], Some(-4.0), None), (&[1, 1], None, Some("née"))],
    );
    assert!(load(&good) < 300);
    let value = |r: &str, c: &str| {
        let mdx = json!({ "MDX": format!("SELECT {{[C].[C].[{c}]}} ON 0, {{[R].[R].[{r}]}} ON 1 FROM [Bulk]") });
        call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", mdx).1["Cells"][0]["Value"].clone()
    };
    assert_eq!((value("R2", "C1"), value("R0", "C1"), value("R0", "Note")), (json!(2.5), json!(-4), json!("née")));
    // Refused whole: an unknown name, an index past the names, a body cut short, another arity.
    let unknown = body(&[&["R1", "R9"], &["C2"]], &[(&[0, 0], Some(1.0), None), (&[1, 0], Some(1.0), None)]);
    let past = body(&[&["R1"], &["C2"]], &[(&[0, 0], Some(1.0), None), (&[1, 0], Some(1.0), None)]);
    let cut = &good[..good.len() - 3];
    let arity = body(&[&["R1"]], &[(&[0], Some(1.0), None)]);
    for (what, b) in [("unknown", &unknown[..]), ("past", &past[..]), ("cut", cut), ("arity", &arity[..])] {
        assert!(load(b) >= 400, "{what}");
    }
    assert_eq!(value("R1", "C2"), Value::Null, "nothing of a refused body is written");
}

/// Cell updates are read as their body comes, with the answers a body
/// read whole gave: a body that is not JSON further on is refused as such
/// (not for an update before it); the first update refused is the answer
/// and nothing is written; `Updates` given twice counts the last time; a
/// list of `Update` entries and a cellset's `PATCH` of cells too.
#[test]
fn cell_updates_read_as_they_come_answer_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _registry) = start(dir.path());
    for d in ["R", "C"] {
        let elements: Vec<Value> = (0..3).map(|i| json!({ "Name": format!("{d}{i}") })).collect();
        let body = json!({ "Name": d, "Hierarchies": [{ "Name": d, "Elements": elements }] });
        assert_eq!(call(&base, "POST", "Dimensions", body).0, 201);
    }
    let cube = json!({ "Name": "Named", "Dimensions@odata.bind": ["Dimensions('R')", "Dimensions('C')"] });
    assert_eq!(call(&base, "POST", "Cubes", cube).0, 201);
    let raw = |path: &str, method: &str, body: &str| -> (u16, String) {
        let r = http::send(
            method,
            &format!("{base}/{path}"),
            &[("Content-Type", "application/json")],
            Some(body.as_bytes()),
        )
        .unwrap();
        let status = r.code();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut r.into_reader(), &mut text).unwrap();
        (status, text)
    };
    let value = |r: &str, c: &str| {
        let mdx = json!({ "MDX": format!("SELECT {{[C].[C].[{c}]}} ON 0, {{[R].[R].[{r}]}} ON 1 FROM [Named]") });
        call(&base, "POST", "ExecuteMDX?$expand=Cells($select=Value)", mdx).1["Cells"][0]["Value"].clone()
    };
    let update = concat!("Cubes('Named')/", schema_alias!(), ".UpdateCells");
    // An element refused, then a body that is not JSON: refused as not JSON.
    let (s, text) = raw(
        update,
        "POST",
        r#"{"Updates": [{"Tuple": ["R0", "C9"], "Value": 1}, {"Tuple": ["R1", "C1"], "Value": 2},]}"#,
    );
    assert_eq!(s, 400);
    assert!(text.contains("Invalid JSON"), "{text}");
    let (s, text) =
        raw(update, "POST", "{\"Updates\": [{\"Tuple\": [\"R0\", \"C9\"], \"Value\": 1}], \"x\": \"a\nb\"}");
    assert!(s == 400 && text.contains("Invalid JSON"), "{text}");
    // A JSON body: the first update refused is the answer.
    let (s, text) = raw(
        update,
        "POST",
        r#"{"Updates": [{"Tuple": ["R0", "C1"], "Value": 1}, {"Tuple": ["R0", "C9"], "Value": 1}, {"Tuple": ["R0", "C1"], "Bad": 1}]}"#,
    );
    assert!(s >= 400, "{text}");
    assert!(!text.contains("Invalid JSON") && !text.contains("does not take"), "{text}");
    assert_eq!(value("R0", "C1"), Value::Null, "nothing of a refused request is written");
    // No list of updates.
    for body in [
        r#"{"Updates": 5}"#,
        r#"{"Other": []}"#,
        "[]",
        " ",
        r#"{"Updates": [{"Tuple": ["R0", "C9"], "Value": 1}], "Updates": {}}"#,
    ] {
        let (s, text) = raw(update, "POST", body);
        assert!(s == 400 && text.contains("No parameters"), "{body}: {text}");
    }
    // Given twice: the last counts.
    let (s, _) = raw(
        update,
        "POST",
        r#"{"Updates": [{"Tuple": ["R0", "C9"], "Value": 1}], "Updates": [{"Tuple": ["R2", "C2"], "Value": 4}]}"#,
    );
    assert!(s < 300);
    assert_eq!(value("R2", "C2"), json!(4));
    // `Update`: a list of entries, or one.
    let (s, _) = raw(
        concat!("Cubes('Named')/", schema_alias!(), ".Update"),
        "POST",
        r#"[{"Cells": [{"Tuple": ["R1", "C1"]}], "Value": 6}, {"Cells": [{"Tuple": ["R1", "C2"]}], "Value": 8}]"#,
    );
    assert!(s < 300);
    assert_eq!((value("R1", "C1"), value("R1", "C2")), (json!(6), json!(8)));
    let (s, text) = raw(
        concat!("Cubes('Named')/", schema_alias!(), ".Update"),
        "POST",
        r#"[{"Cells": [{"Tuple": ["R1", "C9"]}], "Value": 6}, 3"#,
    );
    assert!(s == 400 && text.contains("Invalid JSON"), "{text}");
    let (s, _) = raw(
        concat!("Cubes('Named')/", schema_alias!(), ".Update"),
        "POST",
        r#"{"Cells": [{"Tuple": ["R0", "C0"]}], "Value": 9}"#,
    );
    assert!(s < 300);
    assert_eq!(value("R0", "C0"), json!(9));
    // A cellset's cells: by the action, and by `PATCH`.
    let mdx = json!({ "MDX": "SELECT {[C].[C].[C0], [C].[C].[C1]} ON 0, {[R].[R].[R2]} ON 1 FROM [Named]" });
    let (s, cs) = call(&base, "POST", "ExecuteMDX", mdx);
    assert_eq!(s, 201);
    let id = cs["ID"].as_str().unwrap().to_string();
    let (s, text) = raw(
        &format!("Cellsets('{id}')/{SCHEMA_ALIAS}.UpdateCells"),
        "POST",
        r#"{"Updates": [{"Ordinal": 9, "Value": 1}, {"Ordinal": 0, "Value": 1}"#,
    );
    assert!(s == 400 && text.contains("Invalid JSON"), "{text}");
    let (s, _) = raw(
        &format!("Cellsets('{id}')/{SCHEMA_ALIAS}.UpdateCells"),
        "POST",
        r#"{"Updates": [{"Ordinal": 0, "Value": 11}]}"#,
    );
    assert!(s < 300);
    let (s, _) = raw(&format!("Cellsets('{id}')/Cells"), "PATCH", r#"[{"Ordinal": 1, "Value": 12}]"#);
    assert!(s < 300);
    assert_eq!((value("R2", "C0"), value("R2", "C1")), (json!(11), json!(12)));
    let (s, text) = raw(&format!("Cellsets('{id}')/Cells"), "PATCH", r#"{"Ordinal": 1, "Value": 12}"#);
    assert!(s == 400 && text.contains("No parameters"), "{text}");
}
