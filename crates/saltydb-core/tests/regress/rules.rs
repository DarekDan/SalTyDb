//! Rules: text, areas, qualifiers and references in shapes the other rule
//! tests do not have; totals over them checked against the arithmetic;
//! structure and other cubes changing beneath them.

use saltydb_core::{AttrValue, AttributeKind, CellValue, CellWrite, Op};

use crate::*;

/// Cube C of A (Tot{a, b, c*-1}) and M (v, w, s, vw{v, w}) with v at
/// a = 2, b = 3, c = 5.
fn filled() -> Db {
    let db = small();
    for (a, v) in [("a", 2.0), ("b", 3.0), ("c", 5.0)] {
        put(&db, "C", &[a, "v"], v);
    }
    db
}

fn row(db: &Database, m: &str) -> [f64; 4] {
    ["a", "b", "c", "Tot"].map(|a| num(db, "C", &[a, m]))
}

/// Powers in a row group to the left: 2^3^2 is (2^3)^2 = 64 (the reference
/// server's answer, in a process).
#[test]
fn powers_group_to_the_left() {
    let db = filled();
    rules(&db, "C", "['w'] = N: 2 ^ 3 ^ 2;");
    assert_eq!(num(&db, "C", &["a", "w"]), 64.0);
}

/// Division and multiplication in a row group to the left:
/// 100 / 5 * 2 / 4 = 10, and 2 - 3 - 4 + 1 = -4.
#[test]
fn operators_in_a_row_group_to_the_left() {
    let db = filled();
    rules(&db, "C", "['w'] = N: 100 / 5 * 2 / 4 + (2 - 3 - 4 + 1);");
    assert_eq!(num(&db, "C", &["a", "w"]), 6.0);
}

/// A statement over every measure by the measure's index; the stored cells
/// beneath are hidden and come back.
#[test]
fn a_statement_for_the_whole_cube() {
    let db = filled();
    rules(&db, "C", "[] = N: DIMIX('M', !M) * 10 + DIMIX('A', !A);");
    // M: v 1, w 2; A: Tot 1, a 2, b 3, c 4: w at a, b, c
    assert_eq!(row(&db, "w"), [22.0, 23.0, 24.0, 21.0]);
    assert_eq!(num(&db, "C", &["a", "v"]), 12.0);
    db.execute(vec![Op::SetRules { cube: "C".into(), rules: None }]).unwrap();
    assert_eq!(row(&db, "v"), [2.0, 3.0, 5.0, 0.0]);
}

/// An area of one element in the first dimension, over every measure of
/// numbers.
#[test]
fn an_area_of_one_element_over_every_measure() {
    let db = filled();
    rules(&db, "C", "['b'] = N: 7;");
    assert_eq!((num(&db, "C", &["b", "v"]), num(&db, "C", &["b", "w"])), (7.0, 7.0));
    assert_eq!(text(&db, "C", &["b", "s"]), "");
    // 2 + 7 - 5
    assert_eq!(row(&db, "v")[3], 4.0);
}

/// A rule at one total only; the total above it is the sum of its leaves.
#[test]
fn a_rule_at_a_lower_total_does_not_change_the_upper() {
    let db = open();
    dim(&db, "Z", "T:C S:C x y", "T>S T>y S>x");
    dim(&db, "M", "v", "");
    cube(&db, "K", &["Z", "M"]);
    put(&db, "K", &["x", "v"], 1.0);
    put(&db, "K", &["y", "v"], 10.0);
    rules(&db, "K", "['S','v'] = 500;");
    assert_eq!((num(&db, "K", &["S", "v"]), num(&db, "K", &["T", "v"])), (500.0, 11.0));
}

/// An error cell at one leaf makes the total an error and clears when the
/// divisor is there.
#[test]
fn an_error_cell_comes_and_goes() {
    let db = filled();
    rules(&db, "C", "['w'] = N: 10 / ['v'];");
    assert_eq!(row(&db, "w")[0], 5.0);
    put(&db, "C", &["b", "v"], 0.0);
    assert!(!num(&db, "C", &["b", "w"]).is_finite());
    assert!(!num(&db, "C", &["Tot", "w"]).is_finite());
    put(&db, "C", &["b", "v"], 4.0);
    // 5 + 2.5 - 2
    assert_eq!(row(&db, "w"), [5.0, 2.5, 2.0, 5.5]);
}

/// Text rules put text, names, numbers and attributes together, at leaves
/// and totals.
#[test]
fn text_rules_put_text_together() {
    let db = filled();
    db.execute(vec![
        Op::AddAttribute { dimension: "A".into(), name: "Col".into(), kind: AttributeKind::String },
        Op::SetAttribute {
            dimension: "A".into(),
            hierarchy: String::new(),
            element: "a".into(),
            attribute: "Col".into(),
            value: Some(AttrValue::Text("red".into())),
        },
    ])
    .unwrap();
    rules(&db, "C", "['s'] = S: UPPER(!A) | ':' | TRIM(STR(['v'], 8, 1)) | ':' | ATTRS('A', !A, 'Col');");
    assert_eq!(text(&db, "C", &["a", "s"]), "A:2.0:red");
    assert_eq!(text(&db, "C", &["Tot", "s"]), "TOT:0.0:");
}

/// A number rule reads text of its own cube and of another. (Text with an
/// `e` after the digits is no number: the reference server says so too.)
#[test]
fn numbers_read_from_text() {
    let db = filled();
    cube(&db, "D", &["A", "M"]);
    put_s(&db, "D", &["a", "s"], "40 bags");
    put_s(&db, "C", &["b", "s"], "-2.5");
    rules(&db, "C", "['w'] = N: NUMBR(DB('D', !A, 's')) + NUMBR(DB('C', !A, 's'));");
    assert_eq!(row(&db, "w"), [40.0, -2.5, 0.0, 37.5]);
}

/// Conditions on text, length and position.
#[test]
fn conditions_on_text() {
    let db = filled();
    put_s(&db, "C", &["a", "s"], "Priority: high");
    put_s(&db, "C", &["b", "s"], "low");
    rules(&db, "C", "['w'] = N: IF(SCAN('high', DB('C', !A, 's')) > 0, 1, IF(LONG(DB('C', !A, 's')) = 3, 2, 3));");
    assert_eq!(row(&db, "w"), [1.0, 2.0, 3.0, 0.0]);
}

/// A cube of rates by two keys, one of them an attribute of the reading
/// cube's element.
#[test]
fn a_lookup_by_two_keys() {
    let db = filled();
    dim(&db, "Cur", "X Y", "");
    cube(&db, "Rate", &["Cur", "M"]);
    put(&db, "Rate", &["X", "v"], 10.0);
    put(&db, "Rate", &["Y", "v"], 100.0);
    db.execute(vec![Op::AddAttribute { dimension: "A".into(), name: "Cur".into(), kind: AttributeKind::String }])
        .unwrap();
    for (e, c) in [("a", "X"), ("b", "Y")] {
        db.execute(vec![Op::SetAttribute {
            dimension: "A".into(),
            hierarchy: String::new(),
            element: e.into(),
            attribute: "Cur".into(),
            value: Some(AttrValue::Text(c.into())),
        }])
        .unwrap();
    }
    rules(&db, "C", "['w'] = N: ['v'] * DB('Rate', ATTRS('A', !A, 'Cur'), 'v');");
    // 2 x 10, 3 x 100, none; 20 + 300
    assert_eq!(row(&db, "w"), [20.0, 300.0, 0.0, 320.0]);
    // The attribute changes, then the rate.
    db.execute(vec![Op::SetAttribute {
        dimension: "A".into(),
        hierarchy: String::new(),
        element: "b".into(),
        attribute: "Cur".into(),
        value: Some(AttrValue::Text("X".into())),
    }])
    .unwrap();
    assert_eq!(row(&db, "w")[3], 50.0);
    put(&db, "Rate", &["X", "v"], 1.0);
    assert_eq!(row(&db, "w")[3], 5.0);
}

/// The middle cube of the chain is deleted and made again without rules:
/// the third reads the new one.
#[test]
fn a_cube_a_rule_reads_goes_and_comes_back() {
    let db = filled();
    cube(&db, "D", &["A", "M"]);
    put(&db, "D", &["a", "v"], 6.0);
    rules(&db, "C", "['w'] = N: DB('D', !A, 'v');");
    assert_eq!(row(&db, "w")[3], 6.0);
    db.execute(vec![Op::DeleteCube { name: "D".into() }]).unwrap();
    assert_eq!(row(&db, "w")[3], 0.0);
    cube(&db, "D", &["A", "M"]);
    put(&db, "D", &["b", "v"], 9.0);
    assert_eq!(row(&db, "w"), [0.0, 9.0, 0.0, 9.0]);
}

/// Rules read while the cube they look up is gone (compiled to read 0
/// from it) follow it once it is made again and written: leaves and the
/// total. A lookup with too few elements of a cube that is there is read
/// too. (The missing cube was left out of the cubes the rules read, and
/// rules compiled without it kept reading 0 after it was made.)
#[test]
fn rules_compiled_while_the_cube_they_read_is_gone_follow_it_when_made() {
    let db = filled();
    cube(&db, "K0", &["A", "M"]);
    put(&db, "K0", &["a", "v"], 50.0);
    rules(&db, "C", "['w'] = N: DB('K0', !A, 'v') * 2;");
    assert_eq!(row(&db, "w"), [100.0, 0.0, 0.0, 100.0]);
    db.execute(vec![Op::DeleteCube { name: "K0".into() }]).unwrap();
    assert_eq!(row(&db, "w"), [0.0; 4]);
    cube(&db, "K0", &["A", "M"]);
    put(&db, "K0", &["a", "v"], 5.0);
    assert_eq!(row(&db, "w"), [10.0, 0.0, 0.0, 10.0]);
    // Compiled before the cube was ever there (c counts -1 in Tot).
    rules(&db, "C", "['w'] = N: DB('K9', !A, 'v') + 1;");
    assert_eq!(row(&db, "w"), [1.0, 1.0, 1.0, 1.0]);
    cube(&db, "K9", &["A", "M"]);
    put(&db, "K9", &["b", "v"], 7.0);
    assert_eq!(row(&db, "w"), [1.0, 8.0, 1.0, 8.0]);
    // A consolidated function over a cube not there yet (an error cell
    // until it is).
    rules(&db, "C", "['w'] = N: CONSOLIDATEDMAX(0, 'K8', 'Tot', 'v') + 1;");
    assert!(row(&db, "w").iter().all(|v| v.is_nan()), "{:?}", row(&db, "w"));
    cube(&db, "K8", &["A", "M"]);
    put(&db, "K8", &["a", "v"], 4.0);
    assert_eq!(row(&db, "w"), [5.0; 4]);
    // Too few elements for the cube (read as 0), until it is made again
    // with two dimensions.
    dim(&db, "X", "x", "");
    cube(&db, "K7", &["A", "M", "X"]);
    rules(&db, "C", "['w'] = N: DB('K7', !A, 'v') + 1;");
    assert_eq!(row(&db, "w"), [1.0; 4]);
    db.execute(vec![Op::DeleteCube { name: "K7".into() }]).unwrap();
    cube(&db, "K7", &["A", "M"]);
    put(&db, "K7", &["b", "v"], 2.0);
    assert_eq!(row(&db, "w"), [1.0, 3.0, 1.0, 3.0]);
}

/// A total over rule cells of `C` that read a cube `P` beside them, read;
/// then a cell beneath it written three times, the total read after each:
/// brought up to date from the cell written (and right), never worked out
/// again from every leaf. `p` is the rules of `P`.
fn total_brought_up_to_date(db: &Db, p: &str) {
    cube(db, "P", &["A", "M"]);
    rules(db, "P", p);
    // (A product of two leaves, which no closed form over stored totals gives.)
    rules(db, "C", "['w'] = N: ['v'] * ['v'] + DB('P', !A, 'w');");
    // a = 2, b = 3, c = 5 counted -1.
    assert_eq!(num(db, "C", &["Tot", "w"]), 4.0 + 9.0 - 25.0);
    saltydb_core::rules::stats::take();
    for (n, v) in [1.0, 4.0, 9.0].into_iter().enumerate() {
        put(db, "C", &["b", "v"], v);
        assert_eq!(num(db, "C", &["Tot", "w"]), 4.0 + v * v - 25.0, "after write {n}");
    }
    let s = saltydb_core::rules::stats::take();
    assert_eq!((s.consolidations, s.values_updated), (0, 3), "totals worked out again, brought up to date: {s:?}");
}

/// A consolidated function with no cube name (the rules' own cube) in the
/// rules of a cube read leaves totals over rule cells brought up to date
/// after writes. (The empty name is among the cubes the rules read, as one
/// not there, whose version stood among those of private versions: no total
/// over those rules was kept to be brought up to date, and each was worked
/// out again from its leaves after a write, 0.3 s where 10 ms. A rule of
/// the clock in another cube changes nothing of that.)
#[test]
fn a_consolidated_function_of_the_own_cube_leaves_totals_brought_up_to_date() {
    let db = filled();
    cube(&db, "Clock", &["A", "M"]);
    rules(&db, "Clock", "['v'] = N: NOW();");
    total_brought_up_to_date(&db, "['w'] = N: 0;\n['w'] = C: CONSOLIDATEDMAX(0, '', !A, 'v');");
}

/// Rules that read a cube not there (read as 0) leave totals over them
/// brought up to date after writes all the same. (The missing cube's
/// version was taken for a private one: nothing was kept.)
#[test]
fn rules_reading_a_missing_cube_leave_totals_brought_up_to_date() {
    let db = filled();
    total_brought_up_to_date(&db, "['w'] = N: DB('Gone', !A, 'v');");
}

/// Rules replaced by others take effect at once, also in totals read before.
#[test]
fn replaced_rules_take_effect_at_once() {
    let db = filled();
    for (f, total) in [("['v'] * 2", 0.0), ("['v'] + 1", 1.0), ("5", 5.0), ("-['v']", 0.0)] {
        rules(&db, "C", &format!("['w'] = N: {f};"));
        assert_eq!(row(&db, "w")[3], total, "{f}");
    }
}

/// An element a rule names, in an area or a reference, is deleted: the
/// rules no longer compile and none is in force, until the element is
/// there again (checked on the reference server: an area, a list, a
/// reference). One named in a DB or compared as text leaves them in force.
#[test]
fn rules_naming_a_deleted_element_are_off() {
    for rule in ["['b','w'] = N: 4;", "[{'b','c'},'w'] = N: 4;", "['w'] = N: ['b','v'] + 1;"] {
        let db = filled();
        rules(&db, "C", &format!("{rule}\n['w'] = N: 6;"));
        assert_ne!(num(&db, "C", &["c", "w"]), 0.0, "{rule}");
        db.execute(vec![delete("A", "", "b")]).unwrap();
        assert_eq!((num(&db, "C", &["a", "w"]), num(&db, "C", &["c", "w"])), (0.0, 0.0), "{rule}");
        db.execute(vec![add("A", "", "b", ElementType::Numeric)]).unwrap();
        assert_ne!(num(&db, "C", &["c", "w"]), 0.0, "{rule}");
    }
    for rule in ["['w'] = N: DB('C','b','v') + 1;", "['w'] = N: IF(!A @= 'b', 2, 1);"] {
        let db = filled();
        rules(&db, "C", rule);
        db.execute(vec![delete("A", "", "b")]).unwrap();
        assert_eq!(num(&db, "C", &["a", "w"]), 1.0, "{rule}");
    }
}

/// A weight of the hierarchy read by a rule and changed later.
#[test]
fn a_rule_reads_a_weight_that_changes() {
    let db = filled();
    rules(&db, "C", "['w'] = N: ELWEIGHT('A', 'Tot', !A) * 100;");
    assert_eq!(row(&db, "w"), [100.0, 100.0, -100.0, 300.0]);
    db.execute(vec![Op::UpdateEdge {
        dimension: "A".into(),
        hierarchy: "A".into(),
        parent: "Tot".into(),
        child: "a".into(),
        weight: 2.0,
    }])
    .unwrap();
    // 200 x 2 + 100 + 100
    assert_eq!(row(&db, "w"), [200.0, 100.0, -100.0, 600.0]);
}

/// A rule over a wide total by the reading cube's own dimension left out:
/// each leaf reads the whole total.
#[test]
fn every_leaf_reads_the_same_total() {
    let db = filled();
    put(&db, "C", &["c", "v"], 1.0);
    rules(&db, "C", "['w'] = N: ['Tot','v'];");
    // 4 at each; 4 + 4 - 4
    assert_eq!(row(&db, "w"), [4.0; 4]);
}

/// A four-dimensional cube: a rule that drops two dimensions of the cube it
/// reads by fixed elements, summed over all of them, against the plain sum.
#[test]
fn a_total_in_four_dimensions_against_the_arithmetic() {
    let db = open();
    dim(&db, "P", "T:C p1 p2 p3", "T>p1 T>p2*2 T>p3*-1");
    dim(&db, "Q", "T:C q1 q2", "T>q1 T>q2*0.5");
    dim(&db, "R", "T:C r1 r2", "T>r1 T>r2");
    dim(&db, "M", "v w", "");
    cube(&db, "K", &["P", "Q", "R", "M"]);
    cube(&db, "F", &["P", "M"]);
    rules(&db, "K", "['w'] = N: IF(['v'] > 3, ['v'] * DB('F', !P, 'v'), 0 - ['v']);");
    let (wp, wq) = ([1.0, 2.0, -1.0], [1.0, 0.5]);
    let mut want = 0.0;
    for p in 0..3usize {
        put(&db, "F", &[&format!("p{}", p + 1), "v"], p as f64 + 0.5);
        for q in 0..2usize {
            for r in 0..2usize {
                let v = (p * 4 + q * 2 + r) as f64;
                put(&db, "K", &[&format!("p{}", p + 1), &format!("q{}", q + 1), &format!("r{}", r + 1), "v"], v);
                let w = if v > 3.0 { v * (p as f64 + 0.5) } else { -v };
                want += wp[p] * wq[q] * w;
            }
        }
    }
    close(num(&db, "K", &["T", "T", "T", "w"]), want);
}

/// A balance carried forward over a year by the month before, its total a
/// closing balance given by a rule.
#[test]
fn a_balance_over_a_year() {
    let db = open();
    let months: Vec<String> = (1..=12).map(|i| format!("m{i:02}")).collect();
    dim(
        &db,
        "Mo",
        &format!("Y:C {}", months.join(" ")),
        &months.iter().map(|m| format!("Y>{m}")).collect::<Vec<_>>().join(" "),
    );
    dim(&db, "L", "open in out close", "");
    cube(&db, "B", &["Mo", "L"]);
    rules(
        &db,
        "B",
        "['open'] = N: IF(DIMIX('Mo', !Mo) = 2, 0, DB('B', DIMNM('Mo', DIMIX('Mo', !Mo) - 1), 'close')); C: DB('B', ELCOMP('Mo', !Mo, 1), 'open');\n\
         ['close'] = N: ['open'] + ['in'] - ['out']; C: DB('B', ELCOMP('Mo', !Mo, ELCOMPN('Mo', !Mo)), 'close');",
    );
    for (i, m) in months.iter().enumerate() {
        put(&db, "B", &[m, "in"], 10.0 * (i + 1) as f64);
        put(&db, "B", &[m, "out"], 5.0);
    }
    // in: 10 x (1 + ... + 12) = 780; out: 60
    assert_eq!(num(&db, "B", &["m12", "close"]), 720.0);
    assert_eq!(num(&db, "B", &["Y", "close"]), 720.0);
    assert_eq!(num(&db, "B", &["Y", "open"]), 0.0);
    assert_eq!(num(&db, "B", &["Y", "in"]), 780.0);
    put(&db, "B", &["m01", "in"], 1010.0);
    assert_eq!(num(&db, "B", &["Y", "close"]), 1720.0);
}

/// `UNDEFVALS`, `SKIPCHECK` and a feeders section change no value.
#[test]
fn switches_and_feeders_change_no_value() {
    let db = filled();
    for text in [
        "['w'] = N: ['v'] * 2;",
        "SKIPCHECK;\n['w'] = N: ['v'] * 2;\nFEEDERS;\n['v'] => ['w'];",
        "FEEDSTRINGS;\nSKIPCHECK;\n['w'] = N: ['v'] * 2;",
        "UNDEFVALS;\n['w'] = N: ['v'] * 2;",
    ] {
        rules(&db, "C", text);
        assert_eq!(row(&db, "w"), [4.0, 6.0, 10.0, 0.0], "{text}");
    }
}

/// A wrong number of arguments of a function does not compile.
#[test]
fn function_arguments_are_counted() {
    let db = filled();
    let m = db.model();
    for text in ["['w'] = N: LONG(SUBST('abc', 1));", "['w'] = N: ABS('a');"] {
        assert!(!saltydb_core::rules::check(text, &m, m.cube("C").unwrap()).is_empty(), "{text}");
    }
}

/// An operator takes numbers or text, not either: text given to a number's
/// operator, or a number to a text's, does not compile (it was worked out
/// with the text as 0, or the number as its text).
#[test]
fn operators_take_numbers_or_text() {
    let db = filled();
    let m = db.model();
    let check = |text: &str| saltydb_core::rules::check(text, &m, m.cube("C").unwrap());
    for refused in [
        "['w'] = N: 'a' + 1;",
        "['w'] = N: 2 * !M;",
        "['w'] = N: IF(!M = 'v', 1, 2);",
        "['w'] = N: IF(1 < 'b', 1, 2);",
        "['s'] = S: 'a' | 1;",
        "['w'] = N: IF(2 @= 'x', 1, 2);",
        "['w'] = N: IF(1 & 'x', 1, 2);",
    ] {
        let errors = check(refused);
        assert!(errors.iter().any(|e| e.message.contains("must be")), "{refused}: {errors:?}");
    }
    for taken in [
        "['w'] = N: ['v'] + 1;",
        "['w'] = N: IF(!M @= 'v', 1, 2);",
        "['s'] = S: 'a' | !M | DB('C', !A, 's');",
        "['w'] = N: IF(['v'] = 0 % ['v'] > 1, 1, 2);",
    ] {
        assert!(check(taken).is_empty(), "{taken}: {:?}", check(taken));
    }
}

/// ISLEAF in a text rule tells leaves from totals.
#[test]
fn isleaf_in_a_text_rule() {
    let db = filled();
    rules(&db, "C", "['s'] = S: IF(ISLEAF = 1, 'leaf', 'total');");
    assert_eq!(text(&db, "C", &["a", "s"]), "leaf");
    assert_eq!(text(&db, "C", &["Tot", "s"]), "total");
}

/// A cell whose text element is not in the last dimension is a number where
/// the last dimension's element is one (the reference server's reading).
#[test]
fn the_last_dimension_decides_the_kind_of_a_cell() {
    let db = open();
    dim(&db, "Z", "n t:S", "");
    dim(&db, "M", "v", "");
    cube(&db, "K", &["Z", "M"]);
    assert!(matches!(cell(&db, "K", &["t", "v"]), CellValue::Number(_)));
}

/// ... read, written, totalled, looked up from another cube and given by
/// rules as any number, beside the cells of the last dimension's text.
#[test]
fn a_text_element_before_the_last_dimension_is_a_leaf() {
    let db = open();
    dim(&db, "Z", "Tot:C n t:S", "Tot>n");
    dim(&db, "M", "Tm:C v s:S", "Tm>v");
    dim(&db, "M2", "v", "");
    cube(&db, "K", &["Z", "M"]);
    cube(&db, "L", &["M", "Z"]);
    cube(&db, "O", &["Z", "M2"]);
    put(&db, "K", &["t", "v"], 7.0);
    put(&db, "K", &["n", "v"], 5.0);
    put_s(&db, "K", &["t", "s"], "txt");
    put_s(&db, "K", &["Tot", "s"], "tot");
    put_s(&db, "L", &["v", "t"], "q");
    assert_eq!(num(&db, "K", &["t", "Tm"]), 7.0);
    assert_eq!(num(&db, "K", &["Tot", "Tm"]), 5.0);
    assert_eq!((text(&db, "K", &["t", "s"]), text(&db, "K", &["Tot", "s"])), ("txt".into(), "tot".into()));
    assert_eq!(text(&db, "L", &["v", "t"]), "q");
    refused(db.execute(vec![Op::WriteCells {
        cube: "K".into(),
        cells: vec![saltydb_core::CellWrite {
            coords: ids(&db, "K", &["t", "v"]),
            value: CellValue::String("x".into()),
        }],
    }]));
    rules(&db, "K", "['t', 'v'] = N: ['n', 'v'] * 2; ['n', 's'] = S: STR(DB('K', 't', 'v'), 5, 1);");
    rules(&db, "O", "['v'] = N: DB('K', !Z, 'Tm') + 1;");
    assert_eq!(num(&db, "K", &["t", "Tm"]), 10.0);
    assert_eq!(text(&db, "K", &["n", "s"]), " 10.0");
    assert_eq!(num(&db, "O", &["t", "v"]), 11.0);
    assert_eq!(num(&db, "O", &["n", "v"]), 6.0);
    run_ok(&db, "CellPutN(3, 'L', 'v', 'n'); CellPutS('z', 'L', 's', 't');");
    assert_eq!(text(&db, "L", &["s", "t"]), "z");
    assert_eq!(
        values(
            &db,
            "SELECT NON EMPTY {[M].[M].[Tm], [M].[M].[s]} ON 0, NON EMPTY {[Z].[Z].[n], [Z].[Z].[t]} ON 1 FROM [K]"
        ),
        values(&db, "SELECT {[M].[M].[Tm], [M].[M].[s]} ON 0, {[Z].[Z].[n], [Z].[Z].[t]} ON 1 FROM [K]")
    );
}

/// Grids large enough for the kernels read what cells read one by one.
#[test]
fn text_elements_before_the_last_dimension_in_a_large_grid() {
    let db = open();
    let mut names = String::from("T:C");
    let mut edges = String::new();
    for i in 0..600 {
        names.push_str(&format!(" n{i}"));
        edges.push_str(&format!("T>n{i} "));
    }
    for i in 0..600 {
        names.push_str(&format!(" t{i}:S"));
    }
    dim(&db, "Z", &names, edges.trim_end());
    dim(&db, "M", "v w x", "");
    cube(&db, "K", &["Z", "M"]);
    dim(&db, "Y", "Ty:C y1 y2", "Ty>y1 Ty>y2*-1");
    cube(&db, "R", &["Z", "Y", "M"]);
    for i in (0..600).step_by(3) {
        put(&db, "K", &[&format!("t{i}"), "v"], f64::from(i));
        put(&db, "R", &[&format!("t{i}"), "y1", "v"], f64::from(i));
    }
    rules(&db, "R", "['w'] = N: ['v'] * 2; ['x'] = N: DB('K', !Z, 'v') + ['w'];");
    let q = "SELECT {[M].[M].[v], [M].[M].[w], [M].[M].[x]} ON 0, {[Z].[Z].Members} ON 1 FROM [R] WHERE ([Y].[Y].[Ty])";
    let grid = query(&db, q);
    let model = db.model();
    let c = model.cube("R").unwrap();
    for i in 0..grid.cells.len() {
        let k = grid.cells.coords(i).unwrap().to_vec();
        let one = model.read_cell(c, &k).unwrap().as_number().unwrap();
        assert_eq!(grid.cells.value(i).unwrap().as_number().unwrap_or(0.0), one, "{i}");
    }
    assert_eq!(num(&db, "R", &["t3", "Ty", "x"]), 6.0);
    assert_eq!(num(&db, "R", &["t3", "y1", "x"]), 9.0);
}

/// A number of another cube read where a text is asked for gives none, joined
/// to a text or as all a statement says, as on the reference server.
#[test]
fn a_number_of_another_cube_is_no_text() {
    let db = small();
    cube(&db, "D", &["A", "M"]);
    put(&db, "D", &["a", "v"], 10.0);
    put_s(&db, "D", &["a", "s"], "x");
    for (e, expected) in [
        ("DB('D', 'a', 'v')", ""),
        ("'[' | DB('D', 'a', 'v') | ']'", "[]"),
        ("STR(DB('D', 'a', 'v'), 4, 1)", "10.0"),
        ("DB('D', 'a', 's')", "x"),
    ] {
        rules(&db, "C", &format!("['a', 's'] = S: {e};"));
        assert_eq!(text(&db, "C", &["a", "s"]), expected, "{e}");
    }
}

/// The areas a cube's rules give a value whatever the cell: not where a
/// statement before may keep what is stored, or decides for the other kind.
#[test]
fn areas_calculated_whatever_the_cell() {
    let db = filled();
    let m = db.model();
    let cube = m.cube("C").unwrap();
    let areas = |text: &str| -> Vec<String> {
        let dims = m.cube_dimensions(cube).unwrap();
        saltydb_core::rules::calculated_areas(text, &m, cube)
            .iter()
            .map(|a| {
                let at = a
                    .area
                    .iter()
                    .map(|(p, ids)| ids.iter().map(|id| dims[*p].element_name(*id)).collect::<Vec<_>>().join("+"));
                format!("{}{}", if a.strings { "S " } else { "" }, at.collect::<Vec<_>>().join(","))
            })
            .collect()
    };
    let none = Vec::<String>::new();
    assert_eq!(areas("['w'] = N: ['v'] * 2;"), ["w"]);
    assert_eq!(
        areas(
            "['w'] = ['v'] * 2;
[{'a', 'Tot'}] = N: 1;"
        ),
        ["w", "a"]
    );
    assert_eq!(areas("[] = N: 1;"), [""]);
    assert_eq!(areas("['w'] = N: IF(!A @= 'a', STET, 1);"), none);
    assert_eq!(areas("['w'] = N: IF(!A @= 'a', CONTINUE, 1);"), none);
    // After a CONTINUE it is this statement's; after a STET it may be stored.
    assert_eq!(
        areas(
            "['a'] = N: CONTINUE;
['w'] = N: 1;"
        ),
        ["w"]
    );
    assert_eq!(
        areas(
            "['a'] = N: STET;
['w'] = N: 1;"
        ),
        none
    );
    assert_eq!(
        areas(
            "['a', 'v'] = N: STET;
['w'] = N: 1;"
        ),
        ["w"]
    );
    // A statement for totals decides nothing for leaves.
    assert_eq!(
        areas(
            "['w'] = C: 2;
['w'] = N: 1;"
        ),
        ["w"]
    );
    assert_eq!(areas("['w'] = N: 1; C: 2;"), ["w"]);
    assert_eq!(areas("['s', 'a'] = S: 'x';"), ["S s,a"]);
    assert_eq!(areas("['w'] = N: nothing of a rule"), none);
}

/// `[area] = STET;` with no `N:`, `C:` or `S:` keeps the text of its area as
/// it keeps its numbers: a later statement for text does not reach it. (It
/// did: a closed tariff, kept as stored, had a key made for it.)
#[test]
fn a_bare_stet_keeps_the_text_of_its_area() {
    let db = filled();
    put_s(&db, "C", &["a", "s"], "kept");
    rules(&db, "C", "['a'] = STET;\n['b'] = N: STET;\n['s'] = S: 'made';\n['v'] = N: 9;");
    assert_eq!(text(&db, "C", &["a", "s"]), "kept");
    // (For numbers alone: the text goes on to the next statement.)
    assert_eq!(text(&db, "C", &["b", "s"]), "made");
    assert_eq!(text(&db, "C", &["c", "s"]), "made");
    assert_eq!(row(&db, "v"), [2.0, 3.0, 9.0, -4.0]);
    put_s(&db, "C", &["a", "s"], "");
    assert_eq!(text(&db, "C", &["a", "s"]), "");
}

/// The elements under a total, counted without regard to their cells, are
/// all of its leaves: the ones it takes at weight 0 as well.
#[test]
fn elements_counted_under_a_total_include_those_of_no_weight() {
    let db = open();
    dim(&db, "A", "Net:C All:C a b c d", "Net>a Net>b*-1 Net>c*0 Net>d*0.5 All>a All>b All>c All>d");
    dim(&db, "M", "v n vw:C", "vw>v vw>n");
    cube(&db, "C", &["A", "M"]);
    put(&db, "C", &["a", "v"], 2.0);
    put(&db, "C", &["c", "v"], 3.0);
    rules(
        &db,
        "C",
        "['n'] = C: ConsolidatedCountUnique(1, 'A', '', !A, 'v');\n['v'] = C: ConsolidatedCountUnique(3, 'A', '', !A, 'v');",
    );
    assert_eq!((num(&db, "C", &["Net", "n"]), num(&db, "C", &["All", "n"])), (4.0, 4.0));
    // Under a leaf there is none to count, at a total of the measures too.
    rules(&db, "C", "['vw'] = C: ConsolidatedCountUnique(1, 'A', '', !A, 'v');");
    assert_eq!((num(&db, "C", &["a", "vw"]), num(&db, "C", &["Net", "vw"])), (0.0, 4.0));
    rules(
        &db,
        "C",
        "['n'] = C: ConsolidatedCountUnique(1, 'A', '', !A, 'v');
['v'] = C: ConsolidatedCountUnique(3, 'A', '', !A, 'v');",
    );
    // (With the empty cells left out: the ones with a value that counts.)
    assert_eq!((num(&db, "C", &["Net", "v"]), num(&db, "C", &["All", "v"])), (1.0, 2.0));
}

/// The cells of text of a block find the numbers their statement reads
/// worked out together (the totals as one slice), not each by its own
/// read; what they say is the same.
#[test]
fn text_over_figures_reads_the_figures_of_a_block_together() {
    let db = open();
    let (mut names, mut edges) = (String::new(), String::new());
    for t in 0..40 {
        names.push_str(&format!("T{t}:C x{t} y{t} "));
        edges.push_str(&format!("T{t}>x{t} T{t}>y{t} "));
    }
    dim(&db, "A", &names, &edges);
    dim(&db, "M", "v w t:S", "");
    cube(&db, "C", &["A", "M"]);
    for t in 0..40 {
        put(&db, "C", &[&format!("x{t}"), "v"], t as f64);
        put(&db, "C", &[&format!("y{t}"), "v"], 1.0);
    }
    rules(&db, "C", "['w'] = N: ['v'] * 2;\n['t'] = S: IF(['w'] > 40, 'big', IF(['v'] = 1, 'one', 'small'));");
    let totals: Vec<String> = (0..40).map(|t| format!("[A].[A].[T{t}]")).collect();
    let q = format!("SELECT {{[M].[M].[t]}} ON 0, {{{}}} ON 1 FROM [C]", totals.join(", "));
    let _ = saltydb_core::rules::stats::take();
    let got = values(&db, &q);
    let s = saltydb_core::rules::stats::take();
    let want: Vec<&str> = (0..40)
        .map(|t| {
            if (t + 1) * 2 > 40 {
                "'big'"
            } else if t == 0 {
                "'one'"
            } else {
                "'small'"
            }
        })
        .collect();
    assert_eq!(got, want.join(" "));
    // (One read a cell of text: the figures come from the block.)
    assert!(s.slices_computed >= 1 && s.reads <= 40, "{s:?}");
}

/// A rule that reads small totals of another cube, whose leaves rules give
/// from totals of a third, has them read together once that is seen (the
/// leaves wait for those totals): from the cells that can hold something,
/// not every leaf under each worked out, the empty ones too. (A report
/// reading the bills of the 27 meters under each of 1,365 substations for
/// 12 months, a bill seven totals of the readings, worked out 436,000 bills
/// for the 60,728 there are: 31.6 s, 3.8 s read together.)
#[test]
fn small_totals_of_leaves_that_wait_for_totals_are_read_together() {
    let db = open();
    let (mut names, mut edges, mut subs) = (String::new(), String::new(), String::from("All:C "));
    let (mut sub_edges, mut ks, mut k_edges) = (String::new(), String::from("AllK:C "), String::new());
    for t in 0..400 {
        names.push_str(&format!("T{t}:C "));
        for l in 0..10 {
            names.push_str(&format!("m{t}_{l} "));
            edges.push_str(&format!("T{t}>m{t}_{l} "));
        }
        subs.push_str(&format!("{t} "));
        sub_edges.push_str(&format!("All>{t} "));
    }
    for k in 0..100 {
        ks.push_str(&format!("k{k} "));
        k_edges.push_str(&format!("AllK>k{k} "));
    }
    dim(&db, "G", &names, &edges);
    dim(&db, "K", &ks, &k_edges);
    dim(&db, "MP", "g f", "");
    cube(&db, "P", &["G", "K", "MP"]);
    dim(&db, "M", "v w", "");
    cube(&db, "A", &["G", "M"]);
    dim(&db, "S", &subs, &sub_edges);
    dim(&db, "N", "x", "");
    cube(&db, "R", &["S", "N"]);
    // One meter in ten holds something.
    for t in 0..400 {
        put(&db, "A", &[&format!("m{t}_3"), "v"], t as f64 + 1.0);
        put(&db, "P", &[&format!("m{t}_3"), "k5", "g"], 1.002);
    }
    rules(&db, "P", "['f'] = N: ['g'] * 2;");
    // (The totals first: a leaf with no `v` is 0 without them the other
    // way round, and cheap.)
    rules(&db, "A", "['w'] = N: ROUNDP(DB('P', !G, 'AllK', 'f') * ['v'], 0);");
    rules(&db, "R", "['x'] = N: DB('A', 'T' | !S, 'w');");
    let _ = saltydb_core::rules::stats::take();
    let want: f64 = (1..=400).map(|v| (f64::from(v) * 2.004).round()).sum();
    assert_eq!(num(&db, "R", &["All", "x"]), want);
    let s = saltydb_core::rules::stats::take();
    // (4,000 leaves under the 400 totals: a few are walked before it shows.)
    assert!(s.kernel_walked < 1_500, "{s:?}");
    assert_eq!(num(&db, "R", &["7", "x"]), 16.0);
}

/// A statement that takes every leaf of its area (`['B'] = N: STET;`)
/// leaves the statements after it none of those cells: their candidates
/// are not listed there. (The bills of 40,000 meters over the forecast and
/// the budget listed 1.9M cells of the budget, which a statement before
/// the bill keeps as stored: 7.3 s for nothing.)
#[test]
fn cells_a_statement_before_takes_whole_are_not_listed_after_it() {
    let db = open();
    let mut items = String::from("All:C ");
    let mut edges = String::new();
    for i in 0..2000 {
        items.push_str(&format!("i{i} "));
        edges.push_str(&format!("All>i{i} "));
    }
    dim(&db, "I", &items, &edges);
    dim(&db, "V", "Both:C A B", "Both>A Both>B");
    dim(&db, "M", "v x", "");
    cube(&db, "C", &["V", "I", "M"]);
    // Every item holds something in B, one in a hundred in A.
    for i in 0..2000 {
        put(&db, "C", &["B", &format!("i{i}"), "v"], 1.0);
        if i % 100 == 0 {
            put(&db, "C", &["A", &format!("i{i}"), "v"], 3.0);
        }
    }
    rules(&db, "C", "['B'] = N: STET;\n['x'] = N: ROUNDP(['v'] * 2.004, 0);\n['x', 'A', 'i0'] = N: 99;");
    let _ = saltydb_core::rules::stats::take();
    // B's x is as stored (none); A's is 6 for each of 20 items.
    assert_eq!(num(&db, "C", &["Both", "All", "x"]), 120.0);
    let s = saltydb_core::rules::stats::take();
    assert!(s.nonzero_keys < 1_000, "B's 2,000 items are not listed for x: {s:?}");
    // A statement that may hand a cell on takes nothing whole.
    rules(&db, "C", "['B'] = N: IF(['v'] > 5, STET, CONTINUE);\n['x'] = N: ROUNDP(['v'] * 2.004, 0);");
    assert_eq!(num(&db, "C", &["Both", "All", "x"]), 120.0 + 2000.0 * 2.0);
}

/// A product with a factor of 0 is 0, an error cell for the other factor
/// included, in whichever order and however the cell is worked out; and a
/// balance carried forward over every item (paid off in a month with
/// nothing to price, so that any item may hold one) does not look up the
/// rate of the items with nothing to price (a rate found through a key of
/// text cells, while the quantities, totals of another cube, are being
/// fetched).
#[test]
fn a_factor_of_zero_leaves_the_other_unread() {
    let db = open();
    let (items, months) = priced_stock(&db, 400);
    let _ = saltydb_core::rules::stats::take();
    // Paid off the month after: what is left at the twelfth month is the
    // charge of the items that used something in it.
    let want: f64 = (0..items).filter(|i| i % months + 1 == months).map(|i| ((i + 1) * 2) as f64).sum();
    assert_eq!(num(&db, "Stock", &["All", "m12", "bal"]), want);
    let s = saltydb_core::rules::stats::take();
    // 400 items and months to price; 4,800 balances.
    // (The rate's name worked out by the general evaluation, the rate read
    // by the kernels.)
    let asked = s.kernel_foreign + s.kernel_named;
    assert!(asked <= 600, "the rate is looked up for the items with a quantity only: {s:?}");
    assert!(asked >= 300, "the rates went through the kernels: {s:?}");
    // (An error cell times a quantity of 0, as each balance above reads it.)
    assert!(!num(&db, "Stock", &["i0", "m1", "err"]).is_finite());
    for at in [["i0", "m2", "err"], ["i0", "m1", "err2"], ["i0", "m2", "err2"]] {
        assert_eq!(num(&db, "Stock", &at), 0.0, "{at:?}");
    }
}

/// The totals of another cube that the kernels of a rule fetch together,
/// many of them, leave no slices kept with that cube: the kernels keep the
/// values. A few are kept, to be brought up to date after a write. (Each
/// group of a year of balances' band totals, 8.3 million cells, held its
/// cells, tables and sums, 0.7 GB, while the next was worked out, and the
/// last one after the query.)
#[test]
fn totals_the_kernels_fetch_leave_no_slices_kept() {
    // (5,600 items in twelve months: 67,200 totals fetched, more than
    // `FETCH_KEPT_CELLS`; 400: 4,800.)
    for (items, kept) in [(5_600, false), (400, true)] {
        let db = open();
        let (items, months) = priced_stock(&db, items);
        let want: f64 = (0..items).filter(|i| i % months + 1 == months).map(|i| ((i + 1) * 2) as f64).sum();
        let _ = saltydb_core::rules::stats::take();
        assert_eq!(num(&db, "Stock", &["All", "m12", "bal"]), want);
        // (Nor are the totals fetched copied into the kernels' sums: one an
        // item and month.)
        let s = saltydb_core::rules::stats::take();
        assert!(s.kernel_sums < (items * months / 10) as u64, "{items} items: {s:?}");
        let model = db.model();
        let parts = model.cube("Usage").unwrap().kept_parts();
        let slices = parts.iter().find(|(k, _)| *k == "slices").unwrap().1;
        assert_eq!(slices > 0, kept, "{items} items: {parts:?}");
    }
}

/// Items, months, sources and rates; `Stock` prices each item's usage in a
/// month through a key of text cells and carries a balance forward.
fn priced_stock(db: &Db, items: usize) -> (usize, usize) {
    let months = 12usize;
    let mut names = String::from("All:C ");
    let mut edges = String::new();
    for i in 0..items {
        names.push_str(&format!("i{i} "));
        edges.push_str(&format!("All>i{i} "));
    }
    dim(db, "I", &names, &edges);
    let mo: Vec<String> = (1..=months).map(|m| format!("m{m}")).collect();
    dim(db, "Mo", &mo.join(" "), "");
    // (Totals of a cube with rules, of more sources than a kernel reads by
    // itself: fetched in rounds.)
    let sources: Vec<String> = (1..=100).map(|s| format!("s{s}")).collect();
    let under: Vec<String> = sources.iter().map(|s| format!("Both>{s}")).collect();
    dim(db, "S", &format!("Both:C {}", sources.join(" ")), &under.join(" "));
    dim(db, "U", "units twice", "");
    dim(db, "R", "C01 C02", "");
    dim(db, "RM", "rate", "");
    dim(db, "M", "qty charge pay bal none err err2 key:S", "");
    db.execute(vec![Op::AddAttribute { dimension: "Mo".into(), name: "Prev".into(), kind: AttributeKind::String }])
        .unwrap();
    for m in 2..=months {
        db.execute(vec![Op::SetAttribute {
            dimension: "Mo".into(),
            hierarchy: String::new(),
            element: format!("m{m}"),
            attribute: "Prev".into(),
            value: Some(AttrValue::Text(format!("m{}", m - 1))),
        }])
        .unwrap();
    }
    cube(db, "Usage", &["I", "Mo", "S", "U"]);
    cube(db, "Rates", &["R", "RM"]);
    cube(db, "Stock", &["I", "Mo", "M"]);
    // Each item uses something in one month, so that any may hold a
    // balance in any month after it.
    for i in 0..items {
        put(db, "Usage", &[&format!("i{i}"), &format!("m{}", i % months + 1), "s1", "units"], (i + 1) as f64);
    }
    put(db, "Rates", &["C01", "rate"], 2.0);
    rules(db, "Usage", "['twice'] = N: ['units'] * 2;");
    rules(
        db,
        "Stock",
        "['key'] = S: 'C01|' | !Mo;\n\
         ['qty'] = N: DB('Usage', !I, !Mo, 'Both', 'units');\n\
         ['charge'] = N: ['qty'] * DB('Rates', SUBST(['key'], 1, SCAN('|', ['key']) - 1), 'rate');\n\
         ['pay'] = N: IF(ATTRS('Mo', !Mo, 'Prev') @= '', 0,\n\
           IF(['charge'] = 0, DB('Stock', !I, ATTRS('Mo', !Mo, 'Prev'), 'bal'), 0));\n\
         ['bal'] = N: IF(ATTRS('Mo', !Mo, 'Prev') @= '', 0, DB('Stock', !I, ATTRS('Mo', !Mo, 'Prev'), 'bal'))\n\
           + ['charge'] - ['pay'] + ['err2'];\n\
         ['err'] = N: ['qty'] * (1 / ['none']);\n\
         ['err2'] = N: IF(['qty'] = 0, 1 / ['none'], 0) * ['qty'];",
    );
    (items, months)
}

/// A rule leaf reading a small total of a cube without rules of its own
/// (stored cells alone, its rule text feeders) has the totals the kernels
/// summed kept with that cube, by its version: a grid read again sums none
/// of them, and after a write to the cube they are summed afresh. (A grid
/// of 58,400 cells each reading a window of 31 days took 45 ms every time
/// it was read.)
#[test]
fn stored_totals_a_rule_reads_are_kept_with_their_cube() {
    let db = open();
    let (mut days, mut windows, mut edges) = (String::new(), String::new(), String::new());
    for d in 0..60 {
        days.push_str(&format!("d{d} "));
        windows.push_str(&format!("wd{d}:C "));
        for k in d..d + 31 {
            edges.push_str(&format!("wd{d}>d{} ", k % 60));
        }
    }
    let items: String = (0..40).map(|i| format!("i{i} ")).collect();
    dim(&db, "Day", &format!("{days}{windows}"), &edges);
    dim(&db, "Days", &days, "");
    dim(&db, "Item", &items, "");
    dim(&db, "Q", "x", "");
    cube(&db, "A", &["Item", "Day"]);
    cube(&db, "R", &["Item", "Days", "Q"]);
    for i in 0..40 {
        for d in 0..60 {
            put(&db, "A", &[&format!("i{i}"), &format!("d{d}")], f64::from(i * 100 + d));
        }
    }
    rules(&db, "A", "SKIPCHECK;\nFEEDERS;\n");
    rules(&db, "R", "['x'] = N: DB('A', !Item, 'w' | !Days);");
    // Item i, window d: the days d..d+31 (round the 60), each i*100 + day.
    let want = |i: i32, d: i32| f64::from((d..d + 31).map(|k| i * 100 + k % 60).sum::<i32>());
    let q = "SELECT {[Item].[Item].Members} ON 0, {[Days].[Days].Members} ON 1 FROM [R] WHERE ([Q].[Q].[x])";
    let check = |db: &Database, bump: i32| {
        let grid = query(db, q);
        assert_eq!(grid.cells.len(), 2_400);
        for (n, c) in grid.cells.iter().enumerate() {
            let (i, d) = ((n % 40) as i32, (n / 40) as i32);
            let more = if i == 7 && (d..d + 31).any(|k| k % 60 == 3) { bump } else { 0 };
            assert_eq!(c.value, CellValue::Number(want(i, d) + f64::from(more)), "i{i} d{d}");
        }
    };
    let walked = || saltydb_core::rules::stats::take().kernel_stored_walked;
    let _ = saltydb_core::rules::stats::take();
    check(&db, 0);
    assert_eq!(walked(), 2_400 * 31, "every window summed once the first time");
    check(&db, 0);
    assert_eq!(walked(), 0, "the windows summed again");
    // A write to the cube read: a new version, whose windows are summed
    // afresh (and the grid shows the write).
    put(&db, "A", &["i7", "d3"], 703.0 + 1_000.0);
    check(&db, 1_000);
    assert_eq!(walked(), 2_400 * 31, "the windows of the new version");
}

/// Bills over meters, each priced by a tariff named by a key of text cells
/// (`SUBST(DB(.., 'key'), 1, SCAN('|', DB(.., 'key')) - 1)`, twice over in
/// the same rule) and by a text cell itself: `GK` meters `k0..`, under
/// `All`; tariffs `t0..t7` with an alias `Code` (`T-0..`). A meter's tariff
/// is by its number: the name, the alias, the name in other case with
/// spaces round it, a name of no tariff, or nothing.
fn keyed_bills(db: &Db, meters: usize) {
    let months = 12usize;
    dim(db, "GV", "Actual", "");
    let mo: Vec<String> = (1..=months).map(|m| format!("p{m}")).collect();
    let under: Vec<String> = mo.iter().map(|m| format!("Year>{m}")).collect();
    dim(db, "GP", &format!("Year:C {}", mo.join(" ")), &under.join(" "));
    let mut names = String::from("All:C ");
    let mut edges = String::new();
    for i in 0..meters {
        names.push_str(&format!("k{i} "));
        edges.push_str(&format!("All>k{i} "));
    }
    dim(db, "GK", &names, &edges);
    dim(db, "GM", "e1 e2 code:S key:S charge fixed", "");
    dim(db, "GT", "t0 t1 t2 t3 t4 t5 t6 t7", "");
    dim(db, "GB", "b1 b2", "");
    dim(db, "GR", "rate eff fix", "");
    let mut ops = vec![
        Op::AddAttribute { dimension: "GT".into(), name: "Code".into(), kind: AttributeKind::Alias },
        Op::AddAttribute { dimension: "GK".into(), name: "Tariff".into(), kind: AttributeKind::String },
    ];
    let attr = |dimension: &str, element: String, attribute: &str, v: String| Op::SetAttribute {
        dimension: dimension.into(),
        hierarchy: String::new(),
        element,
        attribute: attribute.into(),
        value: Some(AttrValue::Text(v)),
    };
    for t in 0..8 {
        ops.push(attr("GT", format!("t{t}"), "Code", format!("T-{t}")));
    }
    for i in 0..meters {
        let t = i % 8;
        let tariff = match i % 10 {
            0..=5 => format!("t{t}"),
            6 => format!("T-{t}"),
            7 => format!(" T{t} "),
            8 => "zz".to_string(),
            _ => continue,
        };
        ops.push(attr("GK", format!("k{i}"), "Tariff", tariff));
    }
    db.execute(ops).unwrap();
    cube(db, "Tar", &["GT", "GP", "GB", "GR"]);
    cube(db, "Bill", &["GV", "GP", "GK", "GM"]);
    // (Quarters and halves: every product and sum is exact.)
    let mut cells = Vec::new();
    for t in 0..8 {
        for p in 1..=months {
            for b in 1..=2 {
                let at = [format!("t{t}"), format!("p{p}"), format!("b{b}"), "rate".to_string()];
                let at: Vec<&str> = at.iter().map(String::as_str).collect();
                let v = (t + 1) as f64 * 0.25 + p as f64 * 0.5 + b as f64;
                cells.push(CellWrite { coords: ids(db, "Tar", &at), value: CellValue::Number(v) });
            }
            let at = [format!("t{t}"), format!("p{p}"), "b1".to_string(), "fix".to_string()];
            let at: Vec<&str> = at.iter().map(String::as_str).collect();
            let v = t as f64 + p as f64 * 0.25;
            cells.push(CellWrite { coords: ids(db, "Tar", &at), value: CellValue::Number(v) });
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Tar".into(), cells }]).unwrap();
    let mut cells = Vec::new();
    for i in 0..meters {
        for p in 1..=months {
            for (m, v) in [("e1", (i + p) % 7 + 1), ("e2", (i * 3 + p) % 5)] {
                if v == 0 {
                    continue;
                }
                let at = ["Actual".to_string(), format!("p{p}"), format!("k{i}"), m.to_string()];
                let at: Vec<&str> = at.iter().map(String::as_str).collect();
                cells.push(CellWrite { coords: ids(db, "Bill", &at), value: CellValue::Number(v as f64) });
            }
        }
    }
    db.execute(vec![Op::WriteCells { cube: "Bill".into(), cells }]).unwrap();
    rules(db, "Tar", "['eff'] = N: ['rate'] * 2;");
    let key = "DB('Bill', !GV, !GP, !GK, 'key')";
    let tariff = format!("SUBST({key}, 1, SCAN('|', {key}) - 1)");
    rules(
        db,
        "Bill",
        &format!(
            "['code'] = S: ATTRS('GK', !GK, 'Tariff');\n\
             ['key'] = S: DB('Bill', !GV, !GP, !GK, 'code') | '|' | !GP;\n\
             ['charge'] = N: ['e1'] * DB('Tar', {tariff}, !GP, 'b1', 'eff')\n\
               + ['e2'] * DB('Tar', {tariff}, !GP, 'b2', 'eff');\n\
             ['fixed'] = N: DB('Tar', DB('Bill', !GV, !GP, !GK, 'code'), !GP, 'b1', 'fix');"
        ),
    );
}

/// The totals of rule cells that read another cube at an element named by
/// text cells (a key taken apart, a code as it is) are the sums of the
/// cells read one by one: tariffs by name, by alias, in other case with
/// spaces round, unknown or none. The kernels look the names up once per
/// meter and month, not once per reference, and read the tariffs' rule
/// cells themselves.
#[test]
fn kernels_read_cubes_at_elements_named_by_text_cells() {
    const METERS: usize = 1_000;
    let one_by_one = open();
    keyed_bills(&one_by_one, METERS);
    let mut want = [[0.0f64; 13]; 2];
    for (m, measure) in ["charge", "fixed"].iter().enumerate() {
        for p in 1..=12usize {
            for i in 0..METERS {
                let v = num(&one_by_one, "Bill", &["Actual", &format!("p{p}"), &format!("k{i}"), measure]);
                want[m][p] += v;
                want[m][0] += v;
            }
        }
    }
    // (Some of each: none is 0 for every meter. Read one by one, by the
    // general evaluation.)
    assert!(want[0][0] > 0.0 && want[1][0] > 0.0, "{want:?}");
    let s = saltydb_core::rules::stats::take();
    assert_eq!(s.kernel_named + s.kernel_foreign, 0, "{s:?}");
    let db = open();
    keyed_bills(&db, METERS);
    let _ = saltydb_core::rules::stats::take();
    let started = std::time::Instant::now();
    for (m, measure) in ["charge", "fixed"].iter().enumerate() {
        assert_eq!(num(&db, "Bill", &["Actual", "Year", "All", measure]), want[m][0], "{measure}");
    }
    let took = started.elapsed();
    let s = saltydb_core::rules::stats::take();
    eprintln!("totals of {METERS} meters: {took:?} {s:?}");
    // A name per meter and month for each total: the two references of a
    // charge share theirs. None of the references is left to the general
    // evaluation.
    assert_eq!(s.kernel_foreign, 0, "{s:?}");
    assert_eq!(s.kernel_named, (2 * METERS * 12) as u64, "{s:?}");
    for (m, measure) in ["charge", "fixed"].iter().enumerate() {
        for p in 1..=12usize {
            assert_eq!(num(&db, "Bill", &["Actual", &format!("p{p}"), "All", measure]), want[m][p], "{measure} p{p}");
        }
    }
}

/// What `NOW` gives, in milliseconds (it reads the clock to the millisecond).
const NOW_MS: &str = "NOW() * 86400000";

/// Time slept between two reads of a rule of the clock: they differ by
/// about as much (`SPAN` at least).
const SLEPT: std::time::Duration = std::time::Duration::from_millis(50);
const SPAN: f64 = 25.0;

/// Nothing is kept of what the rules of a cube of the clock work out, that
/// no read finds: no totals, kernel cells or leaves (the cube's caches are
/// listed when they hold something; its slices may hold sums of its
/// stored cells).
#[track_caller]
fn nothing_kept_of_its_rules(model: &saltydb_core::Model, cube: &str) {
    let held = saltydb_core::rules::cache_report(model);
    if let Some(at) = held.find(&format!("; {cube}:")) {
        let of = held[at + 2..].split(';').next().unwrap();
        for none in ["kernel cells 0,", "rule totals 0,", "rule leaves 0"] {
            assert!(of.contains(none), "{held}");
        }
    }
}

/// Reads `f` twice with `SLEPT` between: each figure read the second time
/// is later by `SPAN` at least, not one kept from the first (noted in
/// `failures` otherwise).
fn read_twice_moves_on(failures: &mut Vec<String>, what: &str, f: impl Fn() -> Vec<f64>) {
    let first = f();
    std::thread::sleep(SLEPT);
    let second = f();
    if let Some((a, b)) = first.iter().zip(&second).find(|(a, b)| *b - *a < SPAN) {
        failures.push(format!("{what}: {a} and then {b}: a value kept from the first read"));
    }
}

/// `C` with `v` the time now: a total over it is worked out at every read,
/// not given as it was a read before. (A total kept by the cache of rule
/// totals came back unchanged 50 ms later, until the next write.)
#[test]
fn totals_over_a_rule_of_the_clock_are_worked_out_at_every_read() {
    let db = filled();
    rules(&db, "C", &format!("['v'] = N: {NOW_MS};"));
    let mut failures = Vec::new();
    read_twice_moves_on(&mut failures, "a total", || vec![num(&db, "C", &["Tot", "vw"])]);
    read_twice_moves_on(&mut failures, "a total of one leaf", || vec![num(&db, "C", &["a", "vw"])]);
    read_twice_moves_on(&mut failures, "a leaf", || vec![num(&db, "C", &["a", "v"])]);
    // (A grid of totals, read as one slice.)
    let model = db.model();
    let cube = model.cube("C").unwrap();
    let cells: Vec<Vec<ElementId>> = ["Tot", "a", "b"].iter().map(|a| ids(&db, "C", &[a, "vw"])).collect();
    let refs: Vec<&[ElementId]> = cells.iter().map(Vec::as_slice).collect();
    read_twice_moves_on(&mut failures, "totals read together", || {
        model.read_many(cube, &refs).unwrap().iter().map(|v| v.as_number().unwrap()).collect()
    });
    assert!(failures.is_empty(), "{failures:#?}");
    nothing_kept_of_its_rules(&model, "C");
}

/// A grid of a few hundred totals over a rule of the clock (read as a
/// slice, which is kept for the next read of the grid) is worked out again
/// at the next read.
#[test]
fn a_grid_of_totals_over_the_clock_is_worked_out_at_every_read() {
    let db = open();
    let (mut names, mut edges) = (String::new(), String::new());
    for t in 0..300 {
        names.push_str(&format!("T{t}:C x{t} "));
        edges.push_str(&format!("T{t}>x{t} "));
    }
    dim(&db, "P", &names, &edges);
    dim(&db, "M", "v w vw:C", "vw>v vw>w");
    cube(&db, "G", &["P", "M"]);
    rules(&db, "G", &format!("['v'] = N: {NOW_MS};"));
    let model = db.model();
    let cube = model.cube("G").unwrap();
    let cells: Vec<Vec<ElementId>> = (0..300).map(|t| ids(&db, "G", &[&format!("T{t}"), "vw"])).collect();
    let refs: Vec<&[ElementId]> = cells.iter().map(Vec::as_slice).collect();
    let mut failures = Vec::new();
    read_twice_moves_on(&mut failures, "a grid of totals", || {
        model.read_many(cube, &refs).unwrap().iter().map(|v| v.as_number().unwrap()).collect()
    });
    assert!(failures.is_empty(), "{failures:#?}");
    nothing_kept_of_its_rules(&model, "G");
}

/// Rules that read the clock through what they read: a cube whose rules
/// read it (by name, and by a name worked out), and an attribute whose
/// rules read it. Their totals and leaves are worked out at every read.
#[test]
fn rules_that_read_the_clock_through_what_they_read_are_worked_out_at_every_read() {
    let mut failures = Vec::new();
    let mut through = |what: &str, k_rules: &str, attribute_rules: Option<&str>| {
        let db = filled();
        db.execute(vec![
            Op::AddAttribute { dimension: "A".into(), name: "stamp".into(), kind: AttributeKind::Numeric },
            Op::AddAttribute { dimension: "A".into(), name: "src".into(), kind: AttributeKind::String },
        ])
        .unwrap();
        for a in ["a", "b", "c"] {
            db.execute(vec![Op::SetAttribute {
                dimension: "A".into(),
                hierarchy: String::new(),
                element: a.into(),
                attribute: "src".into(),
                value: Some(AttrValue::Text("C".into())),
            }])
            .unwrap();
        }
        rules(&db, "C", &format!("['v'] = N: {NOW_MS};"));
        if let Some(r) = attribute_rules {
            db.execute(vec![Op::SetRules { cube: "}ElementAttributes_A".into(), rules: Some(r.into()) }]).unwrap();
        }
        cube(&db, "K", &["A", "M"]);
        rules(&db, "K", k_rules);
        read_twice_moves_on(&mut failures, &format!("{what}, a total"), || vec![num(&db, "K", &["Tot", "vw"])]);
        read_twice_moves_on(&mut failures, &format!("{what}, a leaf"), || vec![num(&db, "K", &["a", "v"])]);
    };
    through("a cube read by name", "['v'] = N: DB('C', !A, 'v');", None);
    through("a cube read by a name worked out", "['v'] = N: DB(ATTRS('A', !A, 'src'), !A, 'v');", None);
    through(
        "an attribute given by rules",
        "['v'] = N: ATTRN('A', !A, 'stamp');",
        // (Attributes are given by text statements, numbers as text.)
        Some(&format!("['stamp'] = S: STR({NOW_MS}, 20, 0);")),
    );
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Rules that do not read the clock keep their totals as before: the
/// second read of a total finds it kept, by name or by a name worked out
/// (no rules of the model read the clock).
#[test]
fn totals_of_rules_without_the_clock_are_still_kept() {
    for (what, text) in [
        ("a cube read by name", "['w'] = N: ['v'] * 2 + DB('D', !A, 'v');"),
        ("a cube read by a name worked out", "['w'] = N: ['v'] * 2 + DB(ATTRS('A', !A, 'src'), !A, 'v');"),
    ] {
        let db = filled();
        db.execute(vec![Op::AddAttribute { dimension: "A".into(), name: "src".into(), kind: AttributeKind::String }])
            .unwrap();
        for a in ["a", "b", "c"] {
            db.execute(vec![Op::SetAttribute {
                dimension: "A".into(),
                hierarchy: String::new(),
                element: a.into(),
                attribute: "src".into(),
                value: Some(AttrValue::Text("D".into())),
            }])
            .unwrap();
        }
        cube(&db, "D", &["A", "M"]);
        put(&db, "D", &["a", "v"], 1.0);
        rules(&db, "C", text);
        // a: 2 * 2 + 1, b: 3 * 2, c: -(5 * 2)
        let want = 1.0;
        assert_eq!(num(&db, "C", &["Tot", "w"]), want, "{what}");
        let _ = saltydb_core::rules::stats::take();
        assert_eq!(num(&db, "C", &["Tot", "w"]), want, "{what}");
        let s = saltydb_core::rules::stats::take();
        assert!(s.consolidation_hits >= 1, "{what}: the total is not kept: {s:?}");
    }
}

/// What `NOW` gives now, in milliseconds.
fn now_ms() -> f64 {
    saltydb_core::scalar::serial_now() * 86_400_000.0
}

/// A rule of the clock that is 0 until a moment and 1 after it: a total
/// over it read before the moment and after is 0 and then 1 (neither the
/// total nor the cells that can be non-zero under it kept from the first
/// read).
#[test]
fn a_total_over_a_rule_of_the_clock_that_turns_from_zero_follows_it() {
    // (The moment far enough ahead for the first read to come before it.)
    for ahead in [300.0, 1_000.0, 3_000.0] {
        let db = filled();
        let at = (now_ms() + ahead).round();
        rules(&db, "C", &format!("['w'] = N: IF({NOW_MS} > {at}, 1, 0);"));
        let before = num(&db, "C", &["Tot", "w"]);
        if now_ms() >= at {
            continue;
        }
        while now_ms() < at + 5.0 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // a + b - c
        assert_eq!((before, num(&db, "C", &["Tot", "w"]), num(&db, "C", &["a", "w"])), (0.0, 1.0, 1.0));
        return;
    }
    panic!("the first read came after the moment every time");
}
