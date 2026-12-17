//! Queries: clauses, properties, limits, several hierarchies, sandwiches of
//! set functions with rules, text cells, errors that must not panic.

use saltydb_core::name_prefix;

use saltydb_core::compat::NAME_PREFIX;

use saltydb_core::{AttrValue, AttributeKind, Op};

use crate::*;

/// Cube C of A (Tot{a, b, c*-1}) and M (v, w, s, vw{v, w}): v a 2, b 3,
/// c 5; w a 10; text at a and at the total; attributes Col and Rank.
fn filled() -> Db {
    let db = small();
    for (a, m, v) in [("a", "v", 2.0), ("b", "v", 3.0), ("c", "v", 5.0), ("a", "w", 10.0)] {
        put(&db, "C", &[a, m], v);
    }
    put_s(&db, "C", &["a", "s"], "note");
    put_s(&db, "C", &["Tot", "s"], "all");
    let mut ops = vec![
        Op::AddAttribute { dimension: "A".into(), name: "Col".into(), kind: AttributeKind::String },
        Op::AddAttribute { dimension: "A".into(), name: "Rank".into(), kind: AttributeKind::Numeric },
    ];
    for (e, col, rank) in [("a", "red", 3.0), ("b", "blue", 1.0), ("c", "red", 2.0)] {
        for (n, v) in [("Col", AttrValue::Text(col.into())), ("Rank", AttrValue::Number(rank))] {
            ops.push(Op::SetAttribute {
                dimension: "A".into(),
                hierarchy: String::new(),
                element: e.into(),
                attribute: n.into(),
                value: Some(v),
            });
        }
    }
    db.execute(ops).unwrap();
    db
}

const LEAVES: &str = "{[A].[A].[Tot].Children}";

/// A count of members by an attribute, through a filter, per colour.
#[test]
fn counts_by_an_attribute() {
    let db = filled();
    let q = "WITH MEMBER [M].[M].[reds] AS COUNT(FILTER({[A].[A].[Tot].Children}, [A].[A].CurrentMember.Properties(\"Col\") = \"red\")) SELECT {[M].[M].[reds]} ON 0 FROM [C]";
    assert_eq!(values(&db, q), "2");
}

/// A weighted average: the sum of products over the sum, 5 x 2 + 1 x 3 ...
#[test]
fn a_weighted_average_over_a_set() {
    let db = filled();
    let q = "WITH MEMBER [M].[M].[avg] AS SUM({[A].[A].[Tot].Children}, [M].[M].[v] * [A].[A].CurrentMember.Properties(\"Rank\", TYPED)) / SUM({[A].[A].[Tot].Children}, [M].[M].[v]) SELECT {[M].[M].[avg]} ON 0 FROM [C]";
    // (2 x 3 + 3 x 1 + 5 x 2) / 10
    assert_eq!(values(&db, q), "1.9");
}

/// A filter by a cell of another measure than the slicer's.
#[test]
fn a_filter_by_another_measure() {
    let db = filled();
    let q = format!("SELECT {{FILTER({LEAVES}, ([M].[M].[w]) > 0)}} ON 0 FROM [C] WHERE ([M].[M].[v])");
    assert_eq!((axis(&db, &q, 0), values(&db, &q)), ("a".into(), "2".into()));
}

/// Text cells at leaves and totals; an empty one is no value.
#[test]
fn text_cells_on_an_axis() {
    let db = filled();
    let q = concat!("SELECT {", name_prefix!(), "SUBSETALL([A].[A])} ON 0 FROM [C] WHERE ([M].[M].[s])");
    assert_eq!(values(&db, q), "'all' 'note' '' ''");
    let q = concat!("SELECT NON EMPTY {", name_prefix!(), "SUBSETALL([A].[A])} ON 0 FROM [C] WHERE ([M].[M].[s])");
    assert_eq!(axis(&db, q, 0), "Tot a");
}

/// A member on an axis twice shows its cells twice; in a set function that
/// counts, twice.
#[test]
fn members_listed_twice() {
    let db = filled();
    let q = "WITH MEMBER [M].[M].[n] AS COUNT({[A].[A].[a],[A].[A].[a]}) MEMBER [M].[M].[t] AS SUM({[A].[A].[a],[A].[A].[a]},[M].[M].[v]) SELECT {[M].[M].[n],[M].[M].[t]} ON 0, {[A].[A].[b],[A].[A].[b]} ON 1 FROM [C]";
    assert_eq!(values(&db, q), "2 4 2 4");
}

/// The default member of every dimension the query leaves out is its first
/// root: Tot of A, and s of M (v and w are under vw).
#[test]
fn dimensions_left_out_take_their_first_member() {
    let db = filled();
    // Tot v = 2 + 3 - 5 = 0; Tot w = 10
    assert_eq!(values(&db, "SELECT {[M].[M].[v],[M].[M].[w]} ON 0 FROM [C]"), "- 10");
    assert_eq!(values(&db, "SELECT {[A].[A].[a]} ON 0 FROM [C]"), "'note'");
}

/// `NonEmpty` against a set of another dimension.
#[test]
fn nonempty_against_another_dimension() {
    let db = filled();
    let q = format!("SELECT {{NONEMPTY({LEAVES}, {{[M].[M].[w]}})}} ON 0 FROM [C]");
    assert_eq!(axis(&db, &q, 0), "a");
    let q = format!("SELECT {{NONEMPTY({LEAVES}, {{[M].[M].[v],[M].[M].[w]}})}} ON 0 FROM [C]");
    assert_eq!(axis(&db, &q, 0), "a b c");
}

/// A crossjoin of a set with itself is refused, of two hierarchies of one
/// dimension allowed.
#[test]
fn a_crossjoin_of_one_hierarchy_twice() {
    let db = filled();
    hierarchy(&db, "A", "Alt", "X:C a b", "X>a X>b");
    assert!(try_query(&db, &format!("SELECT {{{LEAVES} * {LEAVES}}} ON 0 FROM [C]")).is_err());
    let q = "SELECT {{[A].[A].[Tot]} * {[A].[Alt].[X]}} ON 0 FROM [C] WHERE ([M].[M].[v])";
    // The leaves under both: a and b.
    assert_eq!(values(&db, q), "5");
}

/// A range over members that were reordered follows the new order.
#[test]
fn a_range_follows_the_order_of_the_members() {
    let db = open();
    dim(&db, "T", "t1 t2 t3 t4", "");
    dim(&db, "M", "v", "");
    cube(&db, "K", &["T", "M"]);
    let q = "SELECT {[T].[T].[t1]:[T].[T].[t3]} ON 0 FROM [K]";
    assert_eq!(axis(&db, q, 0), "t1 t2 t3");
    db.execute(vec![Op::ReorderElements {
        dimension: "T".into(),
        hierarchy: "T".into(),
        names: vec!["t1".into(), "t3".into()],
    }])
    .unwrap();
    assert_eq!(axis(&db, q, 0), "t1 t3");
}

/// Names without brackets where they are plain words.
#[test]
fn plain_names_need_no_brackets() {
    let db = filled();
    assert_eq!(values(&db, "SELECT {A.A.a} ON COLUMNS FROM C WHERE (M.M.v)"), "2");
}

/// A calculated member of text, and one that compares it.
#[test]
fn text_in_calculated_members() {
    let db = filled();
    let q = "WITH MEMBER [M].[M].[t] AS [M].[M].[s] + \"!\" MEMBER [M].[M].[l] AS LEN([M].[M].[s]) SELECT {[M].[M].[t],[M].[M].[l]} ON 0, {[A].[A].[a],[A].[A].[Tot]} ON 1 FROM [C]";
    assert_eq!(values(&db, q), "'note!' 4 'all!' 3");
}

/// Calculated members of one query do not reach the next.
#[test]
fn calculated_members_end_with_their_query() {
    let db = filled();
    values(&db, "WITH MEMBER [M].[M].[x] AS 1 SELECT {[M].[M].[x]} ON 0 FROM [C]");
    assert!(try_query(&db, "SELECT {[M].[M].[x]} ON 0 FROM [C]").is_err());
}

/// A calculated member that names one defined after it.
#[test]
fn calculated_members_in_any_order() {
    let db = filled();
    let q = "WITH MEMBER [M].[M].[x] AS [M].[M].[y] * 2 MEMBER [M].[M].[y] AS [M].[M].[v] + 1 SELECT {[M].[M].[x]} ON 0 FROM [C] WHERE ([A].[A].[b])";
    assert_eq!(values(&db, q), "8");
}

/// Queries cut off at every character, and with one character taken out,
/// are answers or errors, never a panic.
#[test]
fn damaged_queries_do_not_panic() {
    let db = filled();
    let q = "WITH MEMBER [M].[M].[x] AS IIF([M].[M].[v] > 2, \"hi\", SUM({[A].[A].[a]:[A].[A].[c]}, [M].[M].[v]) / 2), FORMAT_STRING = '0.0' SET [z] AS ORDER(FILTER({[A].[A].Members}, NOT ISEMPTY([M].[M].[v])), [M].[M].[v], BDESC) SELECT NON EMPTY {[z]} * {[M].[M].[x]} ON 0 FROM [C]";
    query(&db, q);
    for i in 0..q.len() {
        let _ = try_query(&db, &q[..i]);
        let _ = try_query(&db, &format!("{}{}", &q[..i], &q[i + 1..]));
    }
}

/// Queries of signs in a row, long and short, do not panic.
#[test]
fn queries_of_nonsense_do_not_panic() {
    let db = filled();
    for part in ["(", "{", "[", "]", ")", "}", ",", "*", "\"", "'", ".", "-", "SELECT ", "WITH ", "[A]", "\u{0}", "é"]
    {
        for n in [1usize, 3, 40] {
            let s = part.repeat(n);
            for q in [s.clone(), format!("SELECT {s} ON 0 FROM [C]"), format!("SELECT {{{s}}} ON 0 FROM [C]")] {
                let _ = try_query(&db, &q);
            }
        }
    }
}

/// The same query from eight threads at once while cells are written gives
/// totals that fit one state of the cells: v of a, b and c move together.
#[test]
fn queries_beside_writes_see_one_state() {
    let db = small();
    let write = |db: &Database, v: f64| {
        let cells = ["a", "b", "c"]
            .map(|a| saltydb_core::CellWrite { coords: ids(db, "C", &[a, "v"]), value: CellValue::Number(v) })
            .to_vec();
        db.execute(vec![Op::WriteCells { cube: "C".into(), cells }]).unwrap();
    };
    write(&db, 1.0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let v = values(
                        &db,
                        concat!("SELECT {", name_prefix!(), "SUBSETALL([A].[A])} ON 0 FROM [C] WHERE ([M].[M].[v])"),
                    );
                    let parts: Vec<&str> = v.split(' ').collect();
                    // The total of three equal values weighted 1, 1 and -1 is that value.
                    assert!(parts.iter().all(|p| p == &parts[0]), "{v}");
                }
            });
        }
        for i in 2..200 {
            write(&db, f64::from(i));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    });
}

/// Rules that give text and numbers in one grid, with a calculated column.
#[test]
fn rules_of_both_kinds_in_one_grid() {
    let db = filled();
    rules(&db, "C", "['w'] = N: ['v'] * 10;\n['s'] = S: 'of ' | !A;");
    let q = "WITH MEMBER [M].[M].[d] AS [M].[M].[w] - [M].[M].[v] SELECT {[M].[M].[v],[M].[M].[w],[M].[M].[s],[M].[M].[d]} ON 0, {[A].[A].[a],[A].[A].[Tot]} ON 1 FROM [C]";
    // Tot v = 0, w = 0
    assert_eq!(values(&db, q), "2 20 'of a' 18 - - 'of Tot' -");
}

/// A set of every leaf of two dimensions that is larger than the cube's
/// cells is answered with its cells only.
#[test]
fn a_large_empty_grid_under_non_empty() {
    let db = open();
    let names: Vec<String> = (0..300).map(|i| format!("e{i}")).collect();
    for d in ["P", "Q", "R"] {
        dim(&db, d, &names.join(" "), "");
    }
    cube(&db, "K", &["P", "Q", "R"]);
    put(&db, "K", &["e7", "e8", "e9"], 1.0);
    put(&db, "K", &["e299", "e0", "e150"], 2.0);
    let q = "SELECT NON EMPTY {[P].[P].Members} * {[Q].[Q].Members} ON 0, NON EMPTY {[R].[R].Members} ON 1 FROM [K]";
    assert_eq!((axis(&db, q, 0), axis(&db, q, 1)), ("e7|e8 e299|e0".into(), "e9 e150".into()));
    assert_eq!(values(&db, q), "1 - - 2");
}

/// A negative section, a currency sign and optional decimals of a format
/// (the reference server's answers).
#[test]
fn formats_with_sections_and_signs() {
    use saltydb_core::mdx::format::format_number as of;
    assert_eq!(of(-5.0, "0.0;(0.0)"), "(5.0)");
    assert_eq!(of(5.0, "$#,##0.00"), "$5.00");
    assert_eq!(of(0.5, "#.##"), "0.5");
}

/// Text is compared without regard to case in a filter and ordered so (the
/// reference server's answers).
#[test]
fn text_comparisons_ignore_case() {
    let db = filled();
    let q = format!("SELECT {{FILTER({LEAVES}, [A].[A].CurrentMember.Properties(\"Col\") = \"RED\")}} ON 0 FROM [C]");
    assert_eq!(axis(&db, &q, 0), "a c");
    // (Each checked on the reference server: spaces count, letters compare
    // as upper case, INSTR regards case.)
    for (condition, holds) in [
        ("'first' = 'FIRST'", true),
        ("'a b' = 'ab'", false),
        ("'a' < 'B'", true),
        ("'B' < 'a'", false),
        ("'a' <> 'A'", false),
        ("'' = ' '", false),
        ("'10' < '9'", true),
        ("'a_' < 'aB'", false),
        ("INSTR('abc', 'B') > 0", false),
        ("CASE 'x' WHEN 'X' THEN 1 ELSE 0 END = 1", true),
    ] {
        let q = format!("WITH MEMBER [M].[M].[t] AS IIF({condition}, 1, 2) SELECT {{[M].[M].[t]}} ON 0 FROM [C]");
        assert_eq!(values(&db, &q), if holds { "1" } else { "2" }, "{condition}");
    }
}

/// What text functions and powers give in queries.
#[test]
fn text_and_powers_in_queries() {
    let db = small();
    let shown = |e: &str| {
        values(&db, &format!("WITH MEMBER [M].[M].[x] AS {e} SELECT {{[M].[M].[x]}} ON 0 FROM [C] WHERE ([A].[A].[a])"))
    };
    let same = |a: &str, b: &str| assert_eq!(shown(a), shown(b), "{a} and {b}");
    same("INSTR(3, \"abcabc\", \"b\")", "5");
    same("INSTR(1, \"abc\", \"z\")", "0");
    same("INSTR(9, \"abc\", \"a\")", "0");
    for (text, number) in [("7x", "7"), ("x7", "0"), ("-1.5e3z", "-1500"), ("1,234", "1"), ("1 2", "1"), (".5", "0.5")]
    {
        same(&format!("VAL(\"{text}\")"), number);
    }
    for (power, number) in
        [("2 ^ 3 ^ 2", "64"), ("-2 ^ 2", "4"), ("2 * 3 ^ 2", "18"), ("2 ^ 3 * 2", "16"), ("10 - 3 + 2", "9")]
    {
        same(power, number);
    }
    same("1 + \"a\"", "NULL");
    same("\"1\" + 1", "NULL");
    same("\"a\" + \"b\"", "\"ab\"");
    let set = "{[A].[A].[a], [A].[A].[b]}";
    same(&format!("Generate({set}, [A].[A].CurrentMember.Name, \",\")"), "\"a,b\"");
    same(&format!("Generate({set}, [A].[A].CurrentMember.Name)"), "\"ab\"");
    let of = |set: &str| axis(&db, &format!("SELECT {set} ON 0 FROM [C]"), 0);
    let twice = "{[A].[A].[a], [A].[A].[a], [A].[A].[b]}";
    assert_eq!(of(&format!("Intersect({twice}, {{[A].[A].[a]}}, ALL)")), of("{[A].[A].[a], [A].[A].[a]}"));
    assert_eq!(of(&format!("Intersect({twice}, {{[A].[A].[a]}})")), of("{[A].[A].[a]}"));
}

/// A set of missing members with `compat::IGNORE_BAD_TUPLES` has no hierarchy:
/// the dimension is on the slicer (an empty set made by a function keeps
/// its hierarchy).
#[test]
fn a_set_of_missing_members_left_out() {
    let db = small();
    let axes = |set: &str| query(&db, &format!("SELECT {NAME_PREFIX}IGNORE_BADTUPLES {set} ON 0 FROM [C]")).axes.len();
    let slicer = |set: &str| {
        let r = query(&db, &format!("SELECT {NAME_PREFIX}IGNORE_BADTUPLES {set} ON 0 FROM [C]"));
        r.axes[1].tuples.first().map(|t| t.len())
    };
    assert_eq!((axes("{[A].[A].[nope]}"), slicer("{[A].[A].[nope]}")), (2, Some(2)));
    assert_eq!(slicer("{Head([A].[A].Members, 0)}"), Some(1));
}

/// `NonEmpty` over a product of more tuples than are tested at once
/// (65,536), where the cells are not used to narrow it: the tuples that
/// hold something, in the product's order, the same as where they are; with
/// a limit its first ones, and with a second set those that hold something
/// at one of its tuples. (The whole product was made before any was tested.)
#[test]
fn non_empty_of_a_product_walked_in_blocks() {
    let db = open();
    let names = |p: &str| (1..=300).map(|i| format!("{p}{i}")).collect::<Vec<_>>().join(" ");
    dim(&db, "nA", &names("a"), "");
    dim(&db, "nB", &names("b"), "");
    dim(&db, "nM", "v w", "");
    cube(&db, "nC", &["nA", "nB", "nM"]);
    // Cells scattered over the product, the last ones in its last block.
    let mut held: Vec<(usize, usize, &str)> =
        (0..150).map(|i| (1 + (i * 37) % 300, 1 + (i * 101) % 300, "v")).collect();
    held.extend([(300, 299, "w"), (300, 300, "v"), (219, 137, "w")]);
    let mut cells = Vec::new();
    for (a, b, m) in &held {
        let at = [format!("a{a}"), format!("b{b}"), m.to_string()];
        cells.push(saltydb_core::CellWrite {
            coords: ids(&db, "nC", &[&at[0], &at[1], &at[2]]),
            value: CellValue::Number((a * 1000 + b) as f64),
        });
    }
    db.execute(vec![Op::WriteCells { cube: "nC".into(), cells }]).unwrap();
    let expected = |m: &[&str], first: usize| {
        let mut at: Vec<(usize, usize)> = held.iter().filter(|h| m.contains(&h.2)).map(|h| (h.0, h.1)).collect();
        at.sort();
        at.dedup();
        at.iter().take(first).map(|(a, b)| format!("a{a}|b{b}")).collect::<Vec<_>>().join(" ")
    };
    let product = concat!("CrossJoin(", name_prefix!(), "SUBSETALL([nA]), ", name_prefix!(), "SUBSETALL([nB]))");
    let d = MdxOptions::default();
    for opts in [d, MdxOptions { dense_non_empty: true, ..d }, MdxOptions { cell_by_cell: true, ..d }] {
        let rows = |set: &str| {
            let q = format!("SELECT {{[nM].[nM].[v]}} ON 0, {{{set}}} ON 1 FROM [nC]");
            let r = mdx::execute(&db.model(), &mdx::parse_query(&q).unwrap(), opts, &AllowAll).unwrap();
            let names = |t: mdx::TupleRef<'_>| t.iter().map(|m| m.name.to_string()).collect::<Vec<_>>().join("|");
            r.axes[1].tuples.iter().map(names).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(rows(&format!("NonEmpty({product}, {{[nM].[nM].[v]}})")), expected(&["v"], usize::MAX));
        assert_eq!(
            rows(&format!("NonEmpty({product}, {{[nM].[nM].[v], [nM].[nM].[w]}})")),
            expected(&["v", "w"], usize::MAX)
        );
        assert_eq!(rows(&format!("NonEmpty({product}, {{[nM].[nM].[w]}})")), expected(&["w"], usize::MAX));
        assert_eq!(rows(&format!("Head(NonEmpty({product}, {{[nM].[nM].[v]}}), 7)")), expected(&["v"], 7));
        // (All three sets kept, on the one axis.)
        let q = concat!(
            "SELECT {NonEmptyCrossJoin(",
            name_prefix!(),
            "SUBSETALL([nA]), ",
            name_prefix!(),
            "SUBSETALL([nB]), {[nM].[nM].[w]})} ON 0 FROM [nC]"
        );
        let r = mdx::execute(&db.model(), &mdx::parse_query(q).unwrap(), opts, &AllowAll).unwrap();
        let kept: Vec<String> = r.axes[0]
            .tuples
            .iter()
            .map(|t| t.iter().map(|m| m.name.to_string()).collect::<Vec<_>>().join("|"))
            .collect();
        assert_eq!(kept.join(" "), "a219|b137|w a300|b299|w");
    }
    assert_eq!(expected(&["w"], usize::MAX), "a219|b137 a300|b299");
}

/// `Generate` gives each tuple once, where it first came, unless `ALL` is
/// said; a limit takes its first ones.
#[test]
fn generate_gives_a_tuple_once_in_the_order_it_first_came() {
    let db = small();
    let on = |set: &str| axis(&db, &format!("SELECT {{{set}}} ON 0 FROM [C] WHERE ([M].[M].[v])"), 0);
    let (a, b, c) = ("[A].[A].[a]", "[A].[A].[b]", "[A].[A].[c]");
    assert_eq!(on(&format!("Generate({{{a}, {b}}}, {{{c}, {a}}})")), "c a");
    assert_eq!(on(&format!("Generate({{{a}, {b}}}, {{{c}, {a}}}, ALL)")), "c a c a");
    let each = format!("{{{a}, {b}, {c}}}, {{[A].[A].CurrentMember, {a}}}");
    assert_eq!(on(&format!("Generate({each})")), "a b c");
    assert_eq!(on(&format!("Generate({each}, ALL)")), "a a b a c a");
    assert_eq!(on(&format!("Head(Generate({each}), 2)")), "a b");
    assert_eq!(on(&format!("Head(Generate({each}, ALL), 3)")), "a a b");
    // Tuples of two: the same pair once.
    let pairs =
        format!("Generate({{{a}, {b}, {a}}}, CrossJoin({{[A].[A].CurrentMember}}, {{[M].[M].[w], [M].[M].[w]}}))");
    assert_eq!(axis(&db, &format!("SELECT {{{pairs}}} ON 0 FROM [C]"), 0), "a|w b|w");
}

/// NON EMPTY over a cube whose rules calculate finds its tuples from the
/// cells that can be non-zero from a smaller grid on than over a plain
/// cube: not every tuple's formula is worked out where few hold anything.
#[test]
fn non_empty_over_rule_cells_starts_from_the_cells_that_can_hold_something() {
    let db = open();
    let (mut a, mut b) = (String::new(), String::new());
    for i in 0..200 {
        a.push_str(&format!("a{i} "));
        b.push_str(&format!("b{i} "));
    }
    dim(&db, "A", &a, "");
    dim(&db, "B", &b, "");
    dim(&db, "M", "v w", "");
    cube(&db, "C", &["A", "B", "M"]);
    for i in 0..200 {
        put(&db, "C", &[&format!("a{i}"), &format!("b{}", (i * 7) % 200), "v"], i as f64 + 1.0);
    }
    rules(&db, "C", "['w'] = N: ['v'] * 2;");
    let q = concat!(
        "SELECT {[M].[M].[w]} ON 0, NON EMPTY {CROSSJOIN({",
        name_prefix!(),
        "SUBSETALL([A].[A])}, {",
        name_prefix!(),
        "SUBSETALL([B].[B])})} ON 1 FROM [C]"
    );
    let _ = saltydb_core::rules::stats::take();
    let r = query(&db, q);
    let s = saltydb_core::rules::stats::take();
    assert_eq!(r.cells.len(), 200);
    // (40,000 tuples: listed from the 200 cells, not each worked out.)
    assert!(s.nonzero_sets >= 1 && s.reads + s.kernel_walked < 2_000, "{s:?}");
}
