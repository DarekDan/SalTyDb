//! Processes and chores through REST: definitions kept as sent, error logs,
//! files, debugging, chores' times, documents, message log.

use saltydb_server::schema_alias;
use saltydb_server::type_namespace;

use saltydb_server::compat::SCHEMA_ALIAS;

use crate::*;

pub fn process(s: &Server, name: &str, prolog: &str) {
    s.ok("POST", "Processes", json!({ "Name": name, "PrologProcedure": prolog }));
}

pub fn run(s: &Server, name: &str) -> Value {
    s.ok("POST", &format!("Processes('{name}')/{SCHEMA_ALIAS}.ExecuteWithReturn?$expand=ErrorLogFile"), json!({}))
}

/// A definition of every part comes back as it was sent, after a change of
/// one part too.
#[test]
fn a_definition_comes_back_as_sent() {
    let s = serve();
    let def = json!({
        "Name": "P", "HasSecurityAccess": true,
        "PrologProcedure": "# prolog\r\nx = 1;", "MetadataProcedure": "y = 2;", "DataProcedure": "z = 'ü';", "EpilogProcedure": "",
        "DataSource": { "Type": "ASCII", "asciiDelimiterType": "Character", "asciiDelimiterChar": ";", "asciiHeaderRecords": 2, "dataSourceNameForServer": "in.csv", "dataSourceNameForClient": "in.csv", "asciiDecimalSeparator": ",", "asciiThousandSeparator": ".", "asciiQuoteCharacter": "'" },
        "Parameters": [{ "Name": "pA", "Prompt": "which", "Value": "x", "Type": "String" }, { "Name": "pN", "Prompt": "", "Value": -1.5, "Type": "Numeric" }],
        "Variables": [{ "Name": "v1", "Type": "String", "Position": 1, "StartByte": 0, "EndByte": 0 }] });
    s.ok("POST", "Processes", def.clone());
    let keys = [
        "HasSecurityAccess",
        "PrologProcedure",
        "MetadataProcedure",
        "DataProcedure",
        "EpilogProcedure",
        "DataSource",
        "Parameters",
        "Variables",
    ];
    let check = |skip: &str| {
        let got = s.ok("GET", "Processes('P')", Value::Null);
        for k in keys.iter().filter(|k| **k != skip) {
            assert_eq!(got[*k], def[*k], "{k}");
        }
        got
    };
    check("");
    s.ok("PATCH", "Processes('P')", json!({ "EpilogProcedure": "e = 9;" }));
    assert_eq!(check("EpilogProcedure")["EpilogProcedure"], "e = 9;");
}

/// The error log of a run is found by its name, by its process, and is
/// gone when newer ones take its place.
#[test]
fn error_logs_are_kept_up_to_their_number() {
    let s = serve_with(|c| c.processes.max_error_logs = 2);
    small(&s);
    process(&s, "Bad", "CellPutN(1, 'C', 'ghost', 'v');");
    let logs: Vec<String> =
        (0..3).map(|_| run(&s, "Bad")["ErrorLogFile"]["Filename"].as_str().unwrap().to_string()).collect();
    let content = |i: usize| s.get(&format!("ErrorLogFiles('{}')/Content", logs[i]));
    assert_eq!(content(0).status, 404);
    for i in [1, 2] {
        assert!(content(i).text.contains("ghost"), "{}", content(i).text);
    }
    assert_eq!(s.get("Processes('Bad')/ErrorLogs").body["value"].as_array().unwrap().len(), 2);
}

/// A run without errors has no log.
#[test]
fn a_clean_run_has_no_log() {
    let s = serve();
    process(&s, "Good", "x = 1;");
    let r = run(&s, "Good");
    assert_eq!(r["ProcessExecuteStatusCode"], "CompletedSuccessfully");
    assert_eq!(r["ErrorLogFile"], Value::Null);
}

/// `<alias>.Execute` tells a run that was aborted or rolled back by its status
/// (400 on the reference server).
#[test]
fn execute_tells_failures_apart() {
    let s = serve();
    small(&s);
    for (name, code, good) in [
        ("Ok", "x = 1;", true),
        ("Quit", "ProcessQuit;", true),
        ("Error", "ProcessError;", false),
        ("Reject", "ItemReject('x');", true),
        ("Back", "ProcessRollback;", false),
        ("NoCube", "CellPutN(1, 'Nope', 'a', 'v');", false),
    ] {
        process(&s, name, code);
        let a = s.post(&format!("Processes('{name}')/{SCHEMA_ALIAS}.Execute"), json!({}));
        assert_eq!(a.status < 300, good, "{name}: {} {}", a.status, a.text);
    }
}

/// The number of a process's error logs, as the number of any collection.
#[test]
fn the_number_of_error_logs() {
    let s = serve();
    process(&s, "Bad", "ProcessError;");
    run(&s, "Bad");
    assert_eq!(s.get("Processes('Bad')/ErrorLogs/$count").text, "1");
}

/// A process that does not compile: running it is an error, whichever way.
#[test]
fn execute_of_a_process_that_does_not_compile() {
    let s = serve();
    process(&s, "Wrong", "x = ;");
    assert_eq!(s.post(concat!("Processes('Wrong')/", schema_alias!(), ".Execute"), json!({})).status, 400);
}

/// A document is written, read by a process, changed and deleted.
#[test]
fn a_document_is_a_file_to_a_process() {
    let s = serve();
    small(&s);
    s.ok(
        "POST",
        "Contents('Blobs')/Contents",
        json!({ "@odata.type": concat!("#", type_namespace!(), ".Document"), "ID": "in.csv", "Name": "in.csv" }),
    );
    let put_doc = |t: &str| {
        s.send_text(
            "PUT",
            "Contents('Blobs')/Contents('in.csv')/Content",
            &[("Content-Type", "application/octet-stream")],
            Some(t),
        )
    };
    assert!(put_doc("a,4\nb,5\n").status < 300);
    s.ok("POST", "Processes", json!({ "Name": "Load", "DataProcedure": "CellPutN(vN, 'C', vA, 'v');",
        "DataSource": { "Type": "ASCII", "asciiDelimiterType": "Character", "asciiDelimiterChar": ",", "dataSourceNameForServer": "in.csv.blb", "dataSourceNameForClient": "in.csv.blb" },
        "Variables": [{ "Name": "vA", "Type": "String", "Position": 1, "StartByte": 0, "EndByte": 0 }, { "Name": "vN", "Type": "Numeric", "Position": 2, "StartByte": 0, "EndByte": 0 }] }));
    assert_eq!(run(&s, "Load")["ProcessExecuteStatusCode"], "CompletedSuccessfully");
    assert_eq!(cell(&s, "Tot", "v"), 9);
    assert!(put_doc("a,40\n").status < 300);
    run(&s, "Load");
    assert_eq!(cell(&s, "Tot", "v"), 45);
    assert_eq!(s.delete("Contents('Blobs')/Contents('in.csv')").status, 204);
    assert_eq!(run(&s, "Load")["ProcessExecuteStatusCode"], "Aborted");
}

/// A document's name cannot reach outside the folder.
#[test]
fn a_document_stays_in_its_folder() {
    let s = serve();
    for name in ["../evil", "..\\evil", "a/b", "C:evil", "/evil"] {
        let a = s.post(
            "Contents('Blobs')/Contents",
            json!({ "@odata.type": concat!("#", type_namespace!(), ".Document"), "ID": name, "Name": name }),
        );
        let p = s.dir.path().parent().unwrap().join("evil.blb");
        assert!(a.status >= 400 || !p.exists(), "{name}");
        assert!(!p.exists(), "{name}");
    }
}

/// Chores: their times as they were sent, in UTC, with and without an
/// offset; durations as they were sent.
#[test]
fn a_chores_times_come_back() {
    let s = serve();
    process(&s, "P", "x = 1;");
    for (i, (start, freq)) in [
        ("2031-05-06T07:08:09Z", "P1DT02H03M04S"),
        ("2031-05-06T07:08:09+00:00", "P0DT00H00M30S"),
        ("2031-05-06T09:08:09+02:00", "P7DT00H00M00S"),
    ]
    .iter()
    .enumerate()
    {
        let name = format!("C{i}");
        s.ok("POST", "Chores", json!({ "Name": name, "StartTime": start, "Frequency": freq, "Active": false, "ExecutionMode": "MultipleCommit", "Tasks": [{ "Step": 0, "Process@odata.bind": "Processes('P')", "Parameters": [] }] }));
        let c = s.ok("GET", &format!("Chores('{name}')"), Value::Null);
        assert!(c["StartTime"].as_str().unwrap().starts_with("2031-05-06T07:08"), "{c}");
        assert_eq!((&c["Frequency"], &c["ExecutionMode"]), (&json!(freq), &json!("MultipleCommit")));
    }
}

/// Chore definitions that make no sense are refused.
#[test]
fn chores_that_make_no_sense() {
    let s = serve();
    process(&s, "P", "x = 1;");
    let good = json!({ "Name": "C", "StartTime": "2031-01-01T00:00:00Z", "Frequency": "P1DT00H00M00S", "Tasks": [{ "Step": 0, "Process@odata.bind": "Processes('P')" }] });
    for (k, v) in [
        ("StartTime", json!("tomorrow")),
        ("StartTime", json!("2031-13-01T00:00:00Z")),
        ("Frequency", json!("daily")),
        ("Frequency", json!("P1M")),
        ("ExecutionMode", json!("Sometimes")),
        ("Tasks", json!([{ "Step": 0 }])),
        ("Tasks", json!("x")),
        ("Tasks", json!({ "Step": 0 })),
    ] {
        let mut bad = good.clone();
        bad[k] = v.clone();
        assert!(s.post("Chores", bad).status >= 400, "{k} {v}");
    }
    assert_eq!(s.post("Chores", good).status, 201);
}

/// The tasks of a chore are replaced, run in their order and deleted with it.
#[test]
fn a_chore_runs_its_tasks_in_order() {
    let s = serve();
    small(&s);
    s.ok("POST", "Processes", json!({ "Name": "Set", "PrologProcedure": "CellPutN(CellGetN('C','a','v') * 10 + pN, 'C', 'a', 'v');", "Parameters": [{ "Name": "pN", "Value": 0, "Type": "Numeric", "Prompt": "" }] }));
    let task = |i: usize, n: i32| json!({ "Step": i, "Process@odata.bind": "Processes('Set')", "Parameters": [{ "Name": "pN", "Value": n }] });
    s.ok("POST", "Chores", json!({ "Name": "C", "StartTime": "2031-01-01T00:00:00Z", "Frequency": "P1DT00H00M00S", "Tasks": [task(0, 1), task(1, 2), task(2, 3)] }));
    assert_eq!(s.post(concat!("Chores('C')/", schema_alias!(), ".Execute"), json!({})).status, 204);
    assert_eq!(cell(&s, "a", "v"), 123);
}

/// A process text with letters of every kind is kept and run as it is.
#[test]
fn a_process_of_letters_beyond_ascii() {
    let s = serve();
    small(&s);
    process(&s, "Žluť", "CellPutS('Ωmega 漢字 🚢', 'C', 'a', 's');");
    let a = s.post(concat!("Processes('%C5%BDlu%C5%A5')/", schema_alias!(), ".ExecuteWithReturn"), json!({}));
    assert_eq!(a.body["ProcessExecuteStatusCode"], "CompletedSuccessfully", "{}", a.text);
    assert_eq!(cell(&s, "a", "s"), "Ωmega 漢字 🚢");
}
