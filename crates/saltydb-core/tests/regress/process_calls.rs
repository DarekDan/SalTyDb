//! What calls of process functions do where they fail, or stand at the edge
//! of what they take: some six hundred of them, each with what the reference
//! server made of it (`process_calls.json`, read from it call by call). Every
//! run is rolled back, so that each call finds what the first found.

use saltydb_core::name_prefix;

use saltydb_core::compat::NAME_PREFIX;

use saltydb_core::Op;
use saltydb_ti::{self as ti, ParamValue, Parameter, Process, Status, VarKind};

use crate::*;

/// A cube `zC` of `zD` (Tot{a, b}, c; a second hierarchy Alt with G{a}) and
/// `zM` (v, s text), with attributes, subsets, a view and processes to call.
fn model(called: &str) -> Db {
    let db = open();
    dim(&db, "zD", "Tot:C a b c", "Tot>a Tot>b");
    hierarchy(&db, "zD", "Alt", "G:C a", "G>a");
    dim(&db, "zM", "v s:S", "");
    dim(&db, "zE", "e", "");
    cube(&db, "zC", &["zD", "zM"]);
    let parameter =
        |name: &str, value: ParamValue, kind| Parameter { name: name.into(), prompt: String::new(), value, kind };
    for (name, code) in [
        ("zP", called),
        ("zQ", "ProcessQuit;"),
        ("zM1", "CellPutN(1, 'zC', 'nope', 'v');"),
        ("zCR", "ItemReject('x');"),
        ("zCB", "ProcessBreak;"),
        ("zCE", "ProcessError;"),
        ("zCK", "ProcessRollback;"),
        ("zCOK", "zz = 1;"),
    ] {
        let mut p = Process::new(name);
        p.prolog = code.into();
        p.parameters = vec![
            parameter("pN", ParamValue::Number(1.0), VarKind::Numeric),
            parameter("pT", ParamValue::Text("x".into()), VarKind::String),
        ];
        db.execute(vec![Op::SetProcess { process: p }]).unwrap();
    }
    run_ok(
        &db,
        "AttrInsert('zD', '', 'Num', 'N'); AttrInsert('zD', '', 'Txt', 'S'); AttrInsert('zD', '', 'Al', 'A');
         SubsetCreate('zD', 'S'); SubsetElementInsert('zD', 'S', 'a', 1); SubsetElementInsert('zD', 'S', 'b', 2);
         SubsetCreateByMDX('Y', '{[zD].[zD].[a], [zD].[zD].[c]}', 'zD');
         ViewCreate('zC', 'W');",
    );
    run_ok(
        &db,
        "AttrPutN(5, 'zD', 'a', 'Num'); AttrPutS('txt', 'zD', 'a', 'Txt');
         CellPutS('12', 'zC', 'b', 's'); CellPutN(12, 'zC', 'b', 'v');",
    );
    db
}

/// How a call ended, and the value it gave: what the statements after it
/// say in the run's log.
fn outcome(db: &Db, text: &str) -> (String, Option<String>) {
    let mut p = prolog(&format!("{text}\nCellPutN(1, 'zC', 'AFTER', 'v');"));
    p.epilog = "CellPutN(1, 'zC', 'EPI', 'v');\nProcessRollback;".into();
    let o = run(db, &p);
    let lines = o.log.map(|l| l.lines).unwrap_or_default();
    let key =
        |of: &str| lines.iter().find_map(|l| l.split_once(&format!("(Key): \"{of}")).map(|(_, rest)| rest.to_string()));
    let value = key("V=").and_then(|rest| rest.split('"').next().map(String::from));
    let others =
        lines.iter().any(|l| !["\"AFTER", "\"EPI", "\"V=", "ProcessRollback"].iter().any(|own| l.contains(own)));
    let end = match (key("AFTER"), others) {
        // (`ItemReject` ends the Prolog, not the run.)
        (None, _) => {
            assert!(o.status == Status::Aborted || text.starts_with("ItemReject"), "{text}: {lines:?}");
            "ABORT"
        }
        (Some(_), true) => "minor",
        (Some(_), false) => "ok",
    };
    (end.into(), value)
}

/// Whether a text compiles, and the line of the error.
fn compiled(text: &str) -> String {
    match ti::check(&prolog(text)) {
        None => "compiles".into(),
        Some(e) => format!("nocompile {}", e.line),
    }
}

#[test]
fn calls_end_as_on_the_reference_server() {
    let sets: serde_json::Value = serde_json::from_str(include_str!("process_calls.json")).unwrap();
    let mut wrong = Vec::new();
    let mut told = 0;
    for (set, calls) in sets.as_object().unwrap() {
        // (The last set counts the calls of `zP`.)
        let db = model(if set == "set4" { "CellIncrementN(1, 'zC', 'c', 'v');" } else { "" });
        for call in calls.as_array().unwrap() {
            let text = call[0].as_str().unwrap();
            let expected = call[1].as_str().unwrap();
            let got = match expected.contains("compile") {
                true => (compiled(text), None),
                false => outcome(&db, text),
            };
            told += 1;
            if (got.0.as_str(), got.1.as_deref()) != (expected, call[2].as_str()) {
                wrong.push(format!("{text}\n   expected {expected} {:?}, got {got:?}", call[2].as_str()));
            }
        }
    }
    assert!(told > 600, "{told}");
    assert!(wrong.is_empty(), "{} of {told}:\n{}", wrong.len(), wrong.join("\n"));
}

/// A `WHILE` whose condition fails ends (the reference server goes round
/// for ever).
#[test]
fn a_failing_while_ends() {
    let db = model("");
    let o = run(&db, &prolog("WHILE(CellGetN('zC', 'nope', 'v') = 0); CellIncrementN(1, 'zC', 'a', 'v'); END;"));
    assert_eq!(o.status, Status::HasMinorErrors);
    assert_eq!(num(&db, "zC", &["a", "v"]), 0.0);
}

/// A temporary subset or view of a taken name hides what has it: that is
/// there, as it was, when the run is over. (It was deleted.)
#[test]
fn a_temporary_object_hides_one_of_its_name() {
    let db = model("");
    run_ok(
        &db,
        "SubsetCreate('zD', 'S', 1); SubsetElementInsert('zD', 'S', 'c', 1);
         SubsetCreateByMDX('Y', '{[zD].[zD].[b]}', 'zD', 1);
         HierarchySubsetCreate('zD', 'Alt', 'T', 1);
         ViewCreate('zC', 'W', 1); ViewSubsetAssign('zC', 'W', 'zD', 'S');
         ViewCreateByMDX('zC', 'Q', 'SELECT {[zD].[zD].[a]} ON 0 FROM [zC]', 1);
         IF(SubsetGetSize('zD', 'S') <> 1 % SubsetGetElementName('zD', 'Y', 1) @<> 'b'); ProcessError; ENDIF;",
    );
    let m = db.model();
    let d = m.dimension("zD").unwrap();
    let h = d.default_hierarchy().unwrap();
    assert_eq!(h.subset("S").unwrap().elements, ["a", "b"]);
    assert!(h.subset("Y").unwrap().expression.as_ref().unwrap().contains("[c]"));
    assert!(d.hierarchy("Alt").unwrap().subset("T").is_none());
    let c = m.cube("zC").unwrap();
    let saltydb_core::view::ViewKind::Native(w) = &m.view(c, "W").unwrap().kind else { panic!() };
    assert!(w.titles.iter().all(|t| !matches!(&t.axis.subset, saltydb_core::view::SubsetRef::Named(_))));
    assert!(m.view(c, "Q").is_err());
    // One that failed to be made takes nothing with it.
    let o = run(&db, &prolog("SubsetCreate('zD', 'q', 1);\nSubsetCreate('zD', 'q', 1);"));
    assert_eq!(o.status, Status::Aborted);
    assert!(db.model().dimension("zD").unwrap().default_hierarchy().unwrap().subset("S").is_some());
}

/// `ViewZeroOut` of an MDX view empties the leaves it shows, not those
/// beneath a total of it, nor what a rule gives.
#[test]
fn an_mdx_view_is_zeroed_out() {
    let db = model("");
    put(&db, "zC", &["a", "v"], 5.0);
    put(&db, "zC", &["c", "v"], 7.0);
    let view = |of: &str| {
        format!("ViewCreateByMDX('zC', 'Z', 'SELECT {{{of}}} ON 0 FROM [zC] WHERE ([zM].[zM].[v])', 1); ViewZeroOut('zC', 'Z');")
    };
    run_ok(&db, &view("[zD].[zD].[Tot]"));
    assert_eq!(num(&db, "zC", &["Tot", "v"]), 17.0);
    run_ok(&db, &view("[zD].[zD].[a], [zD].[zD].[Tot]"));
    assert_eq!(["a", "b", "c"].map(|e| num(&db, "zC", &[e, "v"])), [0.0, 12.0, 7.0]);
}

/// Views of 90,000 cells: zeroed out whole, as an MDX view and as a native
/// one; and an MDX view of as many cells is read as a source record by
/// record, each made when it is its turn. (One list of every record was
/// made first.)
#[test]
fn views_of_many_cells_are_zeroed_out_and_read() {
    let db = open();
    let names = |p: &str| (1..=300).map(|i| format!("{p}{i}")).collect::<Vec<_>>().join(" ");
    let under: String = (1..=300).map(|i| format!("T>a{i} ")).collect();
    dim(&db, "bA", &format!("{} T:C", names("a")), &under);
    dim(&db, "bB", &names("b"), "");
    cube(&db, "big", &["bA", "bB"]);
    cube(&db, "big2", &["bA", "bB"]);
    run_ok(
        &db,
        "i = 1; WHILE(i <= 300); j = 1; WHILE(j <= 300);
           CellPutN(i * 1000 + j, 'big', 'a' | NumberToString(i), 'b' | NumberToString(j));
         j = j + 1; END; i = i + 1; END;",
    );
    let columns = |cube: &str| [1, 150, 300].map(|j| num(&db, cube, &["T", &format!("b{j}")]));
    let whole = [1, 150, 300].map(|j| (45_150_000 + 300 * j) as f64);
    assert_eq!(columns("big"), whole);
    let leaves = |cube: &str| {
        format!("SELECT {{{NAME_PREFIX}FILTERBYLEVEL({NAME_PREFIX}SUBSETALL([bA]), 0)}} ON 0, {{{NAME_PREFIX}SUBSETALL([bB])}} ON 1 FROM [{cube}]")
    };
    // Read as a source: 90,000 records, each cell once.
    let mut p = Process::new("Reader");
    p.data_source = ti::DataSource {
        kind: concat!(name_prefix!(), "CubeView").into(),
        properties: vec![
            ("dataSourceNameForServer".into(), ti::SourceValue::Text("big".into())),
            ("view".into(), ti::SourceValue::Text("src".into())),
        ],
    };
    let var =
        |name: &str, kind, position| ti::Variable { name: name.into(), kind, position, start_byte: 0, end_byte: 0 };
    p.variables = vec![var("vA", VarKind::String, 1), var("vB", VarKind::String, 2), var("vN", VarKind::Numeric, 3)];
    p.prolog = format!(
        "ViewCreateByMDX('big', 'src', '{}', 1);
         DatasourceType = 'VIEW'; DatasourceNameForServer = 'big'; DatasourceCubeview = 'src'; n = 0;",
        leaves("big")
    );
    p.data = "n = n + 1; CellPutN(vN * 2, 'big2', vA, vB);".into();
    p.epilog = "CellPutN(n, 'big2', 'a1', 'b1');".into();
    let o = run(&db, &p);
    assert_eq!(o.status, Status::CompletedSuccessfully, "{:?}", o.log.map(|l| l.lines));
    assert_eq!(num(&db, "big2", &["a1", "b1"]), 90_000.0);
    assert_eq!(columns("big2")[1..], whole.map(|w| w * 2.0)[1..]);
    // Zeroed out: the MDX view, then the native one.
    run_ok(&db, &format!("ViewCreateByMDX('big2', 'Z', '{}', 1); ViewZeroOut('big2', 'Z');", leaves("big2")));
    assert_eq!(columns("big2"), [0.0; 3]);
    run_ok(&db, "ViewCreate('big', 'all', 1); ViewZeroOut('big', 'all');");
    assert_eq!(columns("big"), [0.0; 3]);
}
