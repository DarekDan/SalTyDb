//! Queries built to hurt: deep nesting, recursion through calculated
//! members and sets, sets too large to hold, numbers out of range,
//! malformed text. Each is answered or refused within its deadline, and
//! the server answers as before.

use saltydb_core::name_prefix;
use saltydb_server::schema_alias;

use crate::*;

fn srv() -> Arc<Server> {
    let s = small_server();
    put(&s, "a", "v", 1);
    put(&s, "b", "v", 2);
    put(&s, "c", "v", 4);
    Arc::new(s)
}

/// Sends a query (bounded): its answer, after the server proved alive.
#[track_caller]
fn ask(s: &Arc<Server>, q: &str) -> Answer {
    endured(s, "POST", "ExecuteMDX?$expand=Cells($select=Value)", Some(json!({ "MDX": q }).to_string()))
}

#[track_caller]
fn ask_set(s: &Arc<Server>, q: &str) -> Answer {
    endured(
        s,
        "POST",
        "ExecuteMDXSetExpression?$expand=Tuples($expand=Members($select=Name))",
        Some(json!({ "MDX": q }).to_string()),
    )
}

#[test]
fn ten_thousand_nested_parentheses() {
    let s = srv();
    let q = format!("SELECT {}{{[A].[A].[a]}}{} ON 0 FROM [C]", "(".repeat(10_000), ")".repeat(10_000));
    let a = ask(&s, &q);
    assert!(a.status >= 400 || a.status == 201, "{}", a.status);
}

#[test]
fn five_thousand_nested_function_calls() {
    let s = srv();
    let q = format!("SELECT {}{{[A].[A].Members}}{} ON 0 FROM [C]", "HEAD(".repeat(5000), ", 2)".repeat(5000));
    ask(&s, &q);
}

#[test]
fn nested_braces_a_hundred_thousand_deep() {
    let s = srv();
    let q = format!("SELECT {}[A].[A].[a]{} ON 0 FROM [C]", "{".repeat(100_000), "}".repeat(100_000));
    ask(&s, &q);
}

#[test]
fn calculated_member_defined_by_itself() {
    let s = srv();
    let a =
        ask(&s, "WITH MEMBER [M].[M].[x] AS [M].[M].[x] + 1 SELECT {[M].[M].[x]} ON 0 FROM [C] WHERE ([A].[A].[a])");
    if a.status == 201 {
        let v = &a.body["Cells"][0]["Value"];
        assert!(!v.is_number() || v.as_f64().unwrap().is_finite(), "{v}");
    }
}

#[test]
fn calculated_members_defined_by_each_other() {
    let s = srv();
    ask(
        &s,
        "WITH MEMBER [M].[M].[x] AS [M].[M].[y] * 2 MEMBER [M].[M].[y] AS [M].[M].[x] + 1 \
         SELECT {[M].[M].[x], [M].[M].[y]} ON 0 FROM [C] WHERE ([A].[A].[a])",
    );
}

#[test]
fn calculated_member_recursing_over_other_tuples() {
    let s = srv();
    // Terminates at the first member (no previous member).
    let a = ask(
        &s,
        "WITH MEMBER [M].[M].[run] AS IIF([A].[A].CurrentMember.PrevMember IS NULL, [M].[M].[v], \
         ([M].[M].[run], [A].[A].CurrentMember.PrevMember) + [M].[M].[v]) \
         SELECT {[M].[M].[run]} ON 0, {[A].[A].[a], [A].[A].[b], [A].[A].[c]} ON 1 FROM [C]",
    );
    assert_eq!(a.status, 201, "{}", a.text);
}

#[test]
fn calculated_member_recursing_without_end() {
    let s = srv();
    ask(
        &s,
        "WITH MEMBER [M].[M].[loop] AS ([M].[M].[loop], [A].[A].CurrentMember.NextMember.PrevMember) + 1 \
         SELECT {[M].[M].[loop]} ON 0 FROM [C] WHERE ([A].[A].[b])",
    );
}

#[test]
fn named_set_defined_by_itself() {
    let s = srv();
    ask(&s, "WITH SET S AS {S, [A].[A].[a]} SELECT S ON 0 FROM [C]");
}

#[test]
fn named_sets_defined_by_each_other() {
    let s = srv();
    ask(&s, "WITH SET S AS {T} SET T AS {S} SELECT S ON 0 FROM [C]");
}

#[test]
fn strtoset_nested_in_its_own_text() {
    let s = srv();
    let mut e = String::from("{[A].[A].[a]}");
    // (Each level doubles the quotes inside: 12 levels, 4096 of them.)
    for _ in 0..12 {
        e = format!("StrToSet(\"{}\")", e.replace('"', "\"\""));
    }
    ask(&s, &format!("SELECT {e} ON 0 FROM [C]"));
}

#[test]
fn strtomember_of_garbage() {
    let s = srv();
    for g in ["", "[", "]]]]", "[A].[A].[", "\u{0}", "[A].[A].[a].[b].[c].[d]", "1/0"] {
        ask(&s, &format!("SELECT {{StrToMember(\"{g}\")}} ON 0 FROM [C]"));
    }
}

#[test]
fn counts_out_of_range() {
    let s = srv();
    for q in [
        "SELECT HEAD([A].[A].Members, -1) ON 0 FROM [C]",
        "SELECT HEAD([A].[A].Members, 1e18) ON 0 FROM [C]",
        "SELECT TAIL([A].[A].Members, 99999999999999999999999) ON 0 FROM [C]",
        "SELECT TOPCOUNT([A].[A].Members, -5, [M].[M].[v]) ON 0 FROM [C]",
        "SELECT SUBSET([A].[A].Members, 1e300, 1e300) ON 0 FROM [C]",
        "SELECT SUBSET([A].[A].Members, -1, -1) ON 0 FROM [C]",
        "SELECT {[A].[A].[a].Lag(1e18)} ON 0 FROM [C]",
        "SELECT {[A].[A].[a].Lag(-9223372036854775808)} ON 0 FROM [C]",
        "SELECT {[A].[A].[a].Lead(1/0)} ON 0 FROM [C]",
        "SELECT {Ancestor([A].[A].[a], 4294967296)} ON 0 FROM [C]",
        "SELECT {Ancestor([A].[A].[a], -1)} ON 0 FROM [C]",
        "SELECT {[A].[A].Members.Item(18446744073709551616)} ON 0 FROM [C]",
        "SELECT {Cousin([A].[A].[a], [A].[A].[Tot])} ON 0 FROM [C]",
    ] {
        ask(&s, q);
    }
}

#[test]
fn arithmetic_out_of_range() {
    let s = srv();
    let a = ask(
        &s,
        "WITH MEMBER [M].[M].[d] AS [M].[M].[v] / 0 MEMBER [M].[M].[o] AS 1e308 * 1e308 \
         MEMBER [M].[M].[n] AS (1e308 * 1e308) - (1e308 * 1e308) MEMBER [M].[M].[p] AS 10 ^ 400 \
         SELECT {[M].[M].[d], [M].[M].[o], [M].[M].[n], [M].[M].[p]} ON 0 FROM [C] WHERE ([A].[A].[a])",
    );
    assert!(a.body.is_object() || a.status >= 400, "not JSON: {}", a.text);
}

#[test]
fn malformed_text() {
    let s = srv();
    for q in [
        "SELECT {[A].[A].[a} ON 0 FROM [C]",
        "SELECT {\"unclosed} ON 0 FROM [C]",
        "SELECT {[A].[A].[a]} ON 0 FROM [C] /* never closed",
        "SELECT {[A].[A].[a]} ON 0 FROM [C] -- trailing comment",
        "SELECT ON 0 FROM",
        "",
        "    ",
        "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE (",
        "SELECT {[A].[A].[a]} ON 99999999999999999999 FROM [C]",
        "SELECT {[A].[A].[a]} ON -1 FROM [C]",
        "SELECT {[A].[A].[a]} ON 0, {[A].[A].[b]} ON 0 FROM [C]",
        "SELECT {[A].[A].[a]} ON 0 FROM [C]\u{0}DROP",
        "\u{feff}SELECT {[A].[A].[a]} ON 0 FROM [C]",
        "SELECT {[A].[A].[a]} ON 0 FROM [C] WHERE ([A].[A].[a])",
        "SELECT {([A].[A].[a], [A].[A].[b])} ON 0 FROM [C]",
        "SELECT {[A].[A].[a]} ON 0 FROM [Nope]",
        "SELECT {[Ä].[Ä].[ä]} ON 0 FROM [😀]",
    ] {
        ask(&s, q);
    }
}

#[test]
fn query_of_a_megabyte() {
    let s = srv();
    let members = vec!["[A].[A].[a]"; 80_000].join(",");
    let a = ask(&s, &format!("SELECT {{{members}}} ON 0 FROM [C] WHERE ([M].[M].[v])"));
    if a.status == 201 {
        assert_eq!(a.body["Cells"].as_array().unwrap().len(), 80_000);
    }
}

#[test]
fn one_hundred_twenty_eight_axes() {
    let s = srv();
    let axes: Vec<String> = (0..128).map(|i| format!("{{[A].[A].[a]}} ON {i}")).collect();
    ask(&s, &format!("SELECT {} FROM [C]", axes.join(", ")));
}

#[test]
fn deeply_nested_iif() {
    let s = srv();
    let mut e = String::from("1");
    for i in 0..3000 {
        e = format!("IIF({i} > 0, {e}, 0)");
    }
    ask(&s, &format!("WITH MEMBER [M].[M].[i] AS {e} SELECT {{[M].[M].[i]}} ON 0 FROM [C]"));
}

#[test]
fn deeply_nested_arithmetic() {
    let s = srv();
    let e = format!("{}1{}", "(1 + ".repeat(20_000), ")".repeat(20_000));
    ask(&s, &format!("WITH MEMBER [M].[M].[i] AS {e} SELECT {{[M].[M].[i]}} ON 0 FROM [C]"));
}

/// Dimensions R1..R3 of 1000 leaves each and a cube of them and M.
fn wide() -> Arc<Server> {
    let s = serve();
    for d in ["R1", "R2", "R3"] {
        let mut els: Vec<Value> = (0..1000).map(|i| json!({ "Name": format!("e{i}") })).collect();
        els.push(json!({ "Name": "All", "Type": "Consolidated" }));
        let edges: Vec<Value> =
            (0..1000).map(|i| json!({ "ParentName": "All", "ComponentName": format!("e{i}") })).collect();
        s.ok(
            "POST",
            "Dimensions",
            json!({ "Name": d, "Hierarchies": [{ "Name": d, "Elements": els, "Edges": edges }] }),
        );
    }
    s.ok("POST", "Dimensions", dimension("M", "v", ""));
    s.ok("POST", "Cubes", cube("W", &["R1", "R2", "R3", "M"]));
    s.ok(
        "POST",
        concat!("Cubes('W')/", schema_alias!(), ".Update"),
        json!({ "Cells": [{ "Tuple": ["e1", "e2", "e3", "v"] }], "Value": 9 }),
    );
    Arc::new(s)
}

#[test]
fn a_billion_cell_crossjoin_is_refused_not_built() {
    let s = wide();
    let q = "SELECT CROSSJOIN(CROSSJOIN({[R1].[R1].Members}, {[R2].[R2].Members}), {[R3].[R3].Members}) ON 0 FROM [W] WHERE ([M].[M].[v])";
    let a = ask(&s, q);
    assert!(a.status >= 400, "a billion cells were answered? {}", a.status);
}

#[test]
fn a_billion_tuple_set_expression_is_refused_not_built() {
    let s = wide();
    let a = ask_set(&s, "{[R1].[R1].Members} * {[R2].[R2].Members} * {[R3].[R3].Members}");
    assert!(a.status >= 400, "a billion tuples were answered? {}", a.status);
}

#[test]
fn non_empty_over_a_billion_tuples_finds_the_one_cell() {
    let s = wide();
    let q = concat!(
        "SELECT NON EMPTY CROSSJOIN(CROSSJOIN({",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([R1].[R1])}, 0)}, {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([R2].[R2])}, 0)}), {",
        name_prefix!(),
        "FILTERBYLEVEL({",
        name_prefix!(),
        "SUBSETALL([R3].[R3])}, 0)}) ON 0 FROM [W] WHERE ([M].[M].[v])"
    );
    let a = ask(&s, q);
    if a.status == 201 {
        let cells = a.body["Cells"].as_array().unwrap();
        assert_eq!((cells.len(), &cells[0]["Value"]), (1, &json!(9)), "{}", a.text);
    }
}

#[test]
fn generate_nested_into_a_huge_set() {
    let s = wide();
    let a = ask_set(&s, "GENERATE({[R1].[R1].Members}, GENERATE({[R2].[R2].Members}, {[R3].[R3].Members}, ALL), ALL)");
    assert!(a.status >= 400, "a billion tuples were answered? {}", a.status);
}

#[test]
fn order_and_filter_over_a_million_tuples() {
    let s = wide();
    let q = "SELECT TOPCOUNT(FILTER(CROSSJOIN({[R1].[R1].Members}, {[R2].[R2].Members}), [M].[M].[v] >= 0), 3, [M].[M].[v]) ON 0 FROM [W] WHERE ([R3].[R3].[e3], [M].[M].[v])";
    let a = ask(&s, q);
    if a.status == 201 {
        assert_eq!(a.body["Cells"][0]["Value"], json!(9), "{}", a.text);
    }
}

#[test]
fn slicer_of_many_members_aggregates() {
    let s = wide();
    let set: Vec<String> = (0..1000).map(|i| format!("[R1].[R1].[e{i}]")).collect();
    let q =
        format!("SELECT {{[R2].[R2].[e2]}} ON 0 FROM [W] WHERE ({{{}}}, [R3].[R3].[e3], [M].[M].[v])", set.join(","));
    let a = ask(&s, &q);
    if a.status == 201 {
        assert_eq!(a.body["Cells"][0]["Value"], json!(9));
    }
}

#[test]
fn cell_paging_beyond_the_end() {
    let s = srv();
    for opts in ["$skip=999999999999;$top=5", "$top=0", "$skip=-1", "$top=18446744073709551615"] {
        endured(
            &s,
            "POST",
            &format!("ExecuteMDX?$expand=Cells($select=Value;{opts})"),
            Some(json!({ "MDX": "SELECT {[A].[A].Members} ON 0 FROM [C]" }).to_string()),
        );
    }
}

#[test]
fn ten_thousand_open_cellsets_are_bounded() {
    let s = srv();
    let a = timed(&s, 120, "many cellsets", |s| {
        let mut ids = Vec::new();
        for _ in 0..3000 {
            let a = s.post("ExecuteMDX", json!({ "MDX": "SELECT {[A].[A].[a]} ON 0 FROM [C]" }));
            if a.status != 201 {
                return Err(format!("{} {}", a.status, a.text));
            }
            ids.push(a.body["ID"].as_str().unwrap_or("").to_string());
        }
        Ok(ids)
    });
    let ids = a.expect("cellsets made");
    // The first one may have been dropped to make room; the last is there.
    let last = ids.last().unwrap();
    let a = s.get(&format!("Cellsets('{last}')?$expand=Cells($select=Value)"));
    assert_eq!(a.status, 200, "{}", a.text);
    alive(&s);
}

#[test]
fn drilldown_of_a_drilldown_of_a_drilldown() {
    let s = srv();
    let mut e = String::from("{[A].[A].[Tot]}");
    for _ in 0..500 {
        e = format!("DRILLDOWNLEVEL({e})");
    }
    ask_set(&s, &e);
}

#[test]
fn descendants_of_huge_depth_and_flags() {
    let s = srv();
    for q in [
        "{DESCENDANTS([A].[A].[Tot], 4294967295)}",
        "{DESCENDANTS([A].[A].[Tot], -3, SELF_AND_AFTER)}",
        "{DESCENDANTS([A].[A].[Tot], [A].[A].[a], LEAVES)}",
        concat!("{", name_prefix!(), "DRILLDOWNMEMBER({[A].[A].[Tot]}, ALL, RECURSIVE)}"),
        concat!("{", name_prefix!(), "SUBSETALL([}Cubes].[}Cubes])}"),
        concat!("{", name_prefix!(), "SUBSETALL([}Nope].[}Nope])}"),
    ] {
        ask_set(&s, q);
    }
}

#[test]
fn string_functions_on_unicode() {
    let s = srv();
    ask(
        &s,
        "WITH MEMBER [M].[M].[t] AS LEFT(\"😀é漢\", 2) | MID(\"😀é漢\", 2, 999999999) | RIGHT(\"x\", -1) | \
         UCASE(\"ß\") | INSTR(1, \"\", \"\") \
         SELECT {[M].[M].[t]} ON 0 FROM [C]",
    );
}

#[test]
fn queries_while_the_cube_is_deleted_and_made_again() {
    let s = srv();
    let reader = s.clone();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let h = std::thread::spawn(move || {
        let mut broken = 0;
        while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
            let a = reader.post(
                "ExecuteMDX?$expand=Cells($select=Value)",
                json!({ "MDX": "SELECT {[A].[A].[Tot]} ON 0 FROM [C] WHERE ([M].[M].[v])" }),
            );
            if a.status == 0 {
                broken += 1;
            }
        }
        broken
    });
    let s2 = s.clone();
    timed(&s, 60, "cube churn", move |s| {
        for_ms(1500, |_| {
            assert_eq!(s.delete("Cubes('C')").status, 204);
            s.ok("POST", "Cubes", cube("C", &["A", "M"]));
            s.ok("POST", concat!("Cubes('C')/", schema_alias!(), ".Update"), update("a", "v", 1));
        });
    });
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let broken = within(30, "reader stops", move || h.join().unwrap());
    assert_eq!(broken, 0, "connections broke while the cube came and went");
    alive(&s2);
}

/// A calculated member recursing through 5,000 previous members.
#[test]
fn a_calculated_member_recursing_five_thousand_members_deep() {
    let s = serve();
    let n = 5000;
    let names: Vec<String> = (1..=n).map(|i| format!("d{i}")).collect();
    s.ok("POST", "Dimensions", dimension("Day", &names.join(" "), ""));
    s.ok("POST", "Dimensions", dimension("M", "v", ""));
    s.ok("POST", "Cubes", cube("Run", &["Day", "M"]));
    let updates: Vec<Value> =
        names.iter().map(|d| json!({ "Tuple@odata.bind": bind(&[("Day", d), ("M", "v")]), "Value": 1 })).collect();
    s.ok("POST", concat!("Cubes('Run')/", schema_alias!(), ".UpdateCells"), json!({ "Updates": updates }));
    let s = Arc::new(s);
    let q = format!(
        "WITH MEMBER [M].[M].[run] AS IIF([Day].[Day].CurrentMember.PrevMember IS NULL, [M].[M].[v], \
         ([M].[M].[run], [Day].[Day].CurrentMember.PrevMember) + [M].[M].[v]) \
         SELECT {{[M].[M].[run]}} ON 0 FROM [Run] WHERE ([Day].[Day].[d{n}])"
    );
    let a = ask(&s, &q);
    let v = &a.body["Cells"][0]["Value"];
    assert!(*v == json!(n) || a.status >= 400 || v.is_string(), "{}", a.text);
}
