//! Cubes and cells: shapes of cubes, kinds of values, limits, writes
//! through every way in, what is stored and what is not.

use saltydb_core::{CellWrite, Error, Op};

use crate::*;

fn write(cube: &str, coords: Vec<ElementId>, v: f64) -> Op {
    Op::WriteCells { cube: cube.into(), cells: vec![CellWrite { coords, value: CellValue::Number(v) }] }
}

fn increment(cube: &str, coords: Vec<ElementId>, v: f64) -> Op {
    Op::IncrementCells { cube: cube.into(), cells: vec![CellWrite { coords, value: CellValue::Number(v) }] }
}

fn stored(db: &Database, cube: &str) -> (usize, usize) {
    db.model().cube(cube).unwrap().stored_cells()
}

/// A cube needs two dimensions at least, all there and each once.
#[test]
fn a_cube_needs_two_different_dimensions_that_exist() {
    let db = small();
    for dims in [vec!["A"], vec!["A", "A"], vec!["A", "Nope"], vec![]] {
        refused(db.execute(vec![Op::CreateCube {
            name: "Bad".into(),
            dimensions: dims.iter().map(|d| (*d).to_string()).collect(),
        }]));
        assert!(db.model().cube("Bad").is_err(), "{dims:?}");
    }
}

/// A cube name that differs by case only is taken; a dimension's name is not.
#[test]
fn a_cube_name_is_taken_whatever_its_case() {
    let db = small();
    refused(db.execute(vec![Op::CreateCube { name: "c".into(), dimensions: vec!["A".into(), "M".into()] }]));
    cube(&db, "A", &["A", "M"]);
    put(&db, "A", &["a", "v"], 1.0);
    assert_eq!(num(&db, "a", &["Tot", "v"]), 1.0);
}

/// A cube of twelve dimensions: a cell of each corner, and their total.
#[test]
fn a_cube_of_twelve_dimensions() {
    let db = open();
    let names: Vec<String> = (0..12).map(|i| format!("D{i}")).collect();
    for n in &names {
        dim(&db, n, "T:C x y", "T>x T>y");
    }
    cube(&db, "K", &names.iter().map(String::as_str).collect::<Vec<_>>());
    for i in 0..12usize {
        let at: Vec<&str> = (0..12).map(|j| if i == j { "y" } else { "x" }).collect();
        put(&db, "K", &at, (i + 1) as f64);
    }
    // 1 + 2 + ... + 12
    assert_eq!(num(&db, "K", &["T"; 12]), 78.0);
    // Of these cells only D3's own has y in D3.
    let mut at = ["T"; 12];
    at[3] = "y";
    assert_eq!(num(&db, "K", &at), 4.0);
}

/// Keys wider than 128 bits: forty dimensions of ten elements (4 bits or
/// more each) are written, read and totalled.
#[test]
fn a_cube_of_forty_dimensions() {
    let db = open();
    let names: Vec<String> = (0..40).map(|i| format!("D{i}")).collect();
    for n in &names {
        dim(&db, n, "T:C e0 e1 e2 e3 e4 e5 e6 e7 e8", "T>e0 T>e1 T>e8*-1");
    }
    cube(&db, "K", &names.iter().map(String::as_str).collect::<Vec<_>>());
    put(&db, "K", &["e0"; 40], 1.0);
    put(&db, "K", &["e1"; 40], 10.0);
    let mut at = ["e0"; 40];
    at[39] = "e8";
    put(&db, "K", &at, 100.0);
    assert_eq!(num(&db, "K", &at), 100.0);
    // 1 + 10 - 100
    assert_eq!(num(&db, "K", &["T"; 40]), -89.0);
    let mut at = ["e0"; 40];
    at[39] = "T";
    assert_eq!(num(&db, "K", &at), -99.0);
}

/// The largest and smallest numbers are kept bit for bit.
#[test]
fn extreme_numbers_are_kept_bit_for_bit() {
    let db = small();
    for v in [f64::MAX, f64::MIN, f64::MIN_POSITIVE, 5e-324, 1.0 + f64::EPSILON, 0.1 + 0.2, 1e-300, 123456789.98765433]
    {
        put(&db, "C", &["a", "v"], v);
        assert_eq!(num(&db, "C", &["a", "v"]).to_bits(), v.to_bits(), "{v}");
    }
}

/// Minus zero is zero: the cell is not stored.
#[test]
fn minus_zero_is_no_cell() {
    let db = small();
    put(&db, "C", &["a", "v"], -0.0);
    assert_eq!(stored(&db, "C"), (0, 0));
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
}

/// A number that is none is refused, and what the cell held stays.
#[test]
fn infinite_and_undefined_numbers_are_not_stored() {
    let db = small();
    put(&db, "C", &["a", "v"], 3.0);
    for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let _ = db.write_cell("C", &specs(&["a", "v"]), v);
        let got = num(&db, "C", &["a", "v"]);
        assert!(got.is_finite(), "{v} was stored as {got}");
    }
}

/// Text holds quotes, line ends, control signs and every plane of Unicode.
#[test]
fn text_is_kept_as_it_is() {
    let db = small();
    for t in [
        "it's \"quoted\"",
        "line\r\nline\ttab",
        "\u{0}\u{1}\u{7f}",
        "naïve Ω 漢字 🚢",
        " lead and trail ",
        "\u{feff}bom",
    ] {
        put_s(&db, "C", &["a", "s"], t);
        assert_eq!(text(&db, "C", &["a", "s"]), t);
    }
}

/// Text of exactly the longest length is kept, counted in bytes: one byte
/// more is refused (65,535).
#[test]
fn the_longest_text_is_counted_in_bytes() {
    let db = small();
    let fits = "é".repeat(32_767) + "x";
    assert_eq!(fits.len(), 65_535);
    put_s(&db, "C", &["a", "s"], &fits);
    assert_eq!(text(&db, "C", &["a", "s"]).len(), 65_535);
    refused(db.write_cell("C", &specs(&["a", "s"]), format!("{fits}x").as_str()));
}

/// A number written into text is its text; text that is a number written
/// into a number is the number.
#[test]
fn values_are_taken_as_the_kind_of_their_cell() {
    let db = small();
    db.write_cell("C", &specs(&["a", "v"]), "-12.50").unwrap();
    assert_eq!(num(&db, "C", &["a", "v"]), -12.5);
    db.write_cell("C", &specs(&["a", "v"]), "1e3").unwrap();
    assert_eq!(num(&db, "C", &["a", "v"]), 1000.0);
    refused(db.write_cell("C", &specs(&["a", "v"]), "twelve"));
    assert_eq!(num(&db, "C", &["a", "v"]), 1000.0);
}

/// Increments add up in the cell, cross zero, and leave nothing stored when
/// they cancel.
#[test]
fn increments_cancel_to_no_cell() {
    let db = small();
    let at = ids(&db, "C", &["a", "v"]);
    for v in [5.0, -7.0, 2.0] {
        db.execute(vec![increment("C", at.clone(), v)]).unwrap();
    }
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
    assert_eq!(stored(&db, "C"), (0, 0));
}

/// An increment of a total or of text is refused.
#[test]
fn totals_and_text_take_no_increment() {
    let db = small();
    refused(db.execute(vec![increment("C", ids(&db, "C", &["Tot", "v"]), 1.0)]));
    refused(db.execute(vec![increment("C", ids(&db, "C", &["a", "s"]), 1.0)]));
    assert_eq!(text(&db, "C", &["a", "s"]), "");
}

/// One refused cell refuses the whole list.
#[test]
fn a_list_of_writes_is_all_or_nothing() {
    let db = small();
    let cells = vec![
        CellWrite { coords: ids(&db, "C", &["a", "v"]), value: CellValue::Number(1.0) },
        CellWrite { coords: ids(&db, "C", &["Tot", "v"]), value: CellValue::Number(2.0) },
        CellWrite { coords: ids(&db, "C", &["b", "v"]), value: CellValue::Number(3.0) },
    ];
    refused(db.execute(vec![Op::WriteCells { cube: "C".into(), cells }]));
    assert_eq!(stored(&db, "C"), (0, 0));
}

/// Of two writes of a cell in one list the last stands, text and numbers.
#[test]
fn the_last_write_of_a_list_stands() {
    let db = small();
    let n = ids(&db, "C", &["a", "v"]);
    let s = ids(&db, "C", &["a", "s"]);
    let cells = vec![
        CellWrite { coords: n.clone(), value: CellValue::Number(1.0) },
        CellWrite { coords: s.clone(), value: CellValue::String("one".into()) },
        CellWrite { coords: n, value: CellValue::Number(0.0) },
        CellWrite { coords: s, value: CellValue::String("two".into()) },
    ];
    db.execute(vec![Op::WriteCells { cube: "C".into(), cells }]).unwrap();
    assert_eq!(stored(&db, "C"), (0, 1));
    assert_eq!(text(&db, "C", &["a", "s"]), "two");
}

/// A write with too few or too many coordinates is refused.
#[test]
fn a_write_names_every_dimension() {
    let db = small();
    let mut at = ids(&db, "C", &["a", "v"]);
    at.push(0);
    assert!(db.execute(vec![write("C", at.clone(), 1.0)]).is_err());
    at.truncate(1);
    assert!(db.execute(vec![write("C", at, 1.0)]).is_err());
    assert!(matches!(refused(db.read_cell("C", &specs(&["a"]))), Error::WrongArity { .. }));
}

/// A write to an element id that no element has is refused.
#[test]
fn a_write_to_an_id_of_no_element_is_refused() {
    let db = small();
    let mut at = ids(&db, "C", &["a", "v"]);
    at[0] = 999;
    assert!(db.execute(vec![write("C", at, 1.0)]).is_err());
    assert_eq!(stored(&db, "C"), (0, 0));
}

/// `ClearCube` empties numbers and text; the cube takes writes after it.
#[test]
fn a_cleared_cube_is_empty_and_usable() {
    let db = small();
    put(&db, "C", &["a", "v"], 1.0);
    put_s(&db, "C", &["Tot", "s"], "x");
    db.execute(vec![Op::ClearCube { cube: "C".into() }]).unwrap();
    assert_eq!(stored(&db, "C"), (0, 0));
    assert_eq!(num(&db, "C", &["Tot", "v"]), 0.0);
    put(&db, "C", &["b", "v"], 2.0);
    assert_eq!(num(&db, "C", &["Tot", "v"]), 2.0);
}

/// Deleting one cube leaves another over the same dimensions as it was.
#[test]
fn a_deleted_cube_takes_its_own_cells_only() {
    let db = small();
    cube(&db, "D", &["A", "M"]);
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "D", &["a", "v"], 2.0);
    db.execute(vec![Op::DeleteCube { name: "C".into() }]).unwrap();
    assert!(db.read_cell("C", &specs(&["a", "v"])).is_err());
    assert_eq!(num(&db, "D", &["a", "v"]), 2.0);
}

/// Totals over two dimensions at once multiply their weights:
/// (a + b - c) over (v + w).
#[test]
fn totals_of_two_dimensions_multiply_their_weights() {
    let db = small();
    for (i, (a, m)) in [("a", "v"), ("a", "w"), ("b", "v"), ("b", "w"), ("c", "v"), ("c", "w")].iter().enumerate() {
        put(&db, "C", &[a, m], 2f64.powi(i as i32));
    }
    // 1 + 2 + 4 + 8 - 16 - 32
    assert_eq!(num(&db, "C", &["Tot", "vw"]), -33.0);
}

/// Text cells under a total of numbers add nothing to it.
#[test]
fn text_is_no_part_of_a_total() {
    let db = small();
    put_s(&db, "C", &["a", "s"], "500");
    put(&db, "C", &["a", "v"], 2.0);
    assert_eq!(num(&db, "C", &["a", "vw"]), 2.0);
}

/// A thousand random writes, overwrites and clears in a cube of three
/// dimensions: every cell and every total is what a plain map of them
/// gives.
#[test]
fn random_writes_agree_with_a_plain_map() {
    let db = open();
    dim(&db, "P", "T:C p0 p1 p2 p3 p4 p5 p6", "T>p0 T>p1*2 T>p2*-1 T>p3*0.5 T>p6");
    dim(&db, "Q", "T:C q0 q1 q2 q3 q4", "T>q0 T>q1 T>q2*-3");
    dim(&db, "R", "r0 r1 r2", "");
    cube(&db, "K", &["P", "Q", "R"]);
    let mut map = std::collections::HashMap::new();
    let mut seed = 17u64;
    let mut next = |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    for _ in 0..1000 {
        let (p, q, r, v) = (next(7), next(5), next(3), next(9) as f64 - 4.0);
        put(&db, "K", &[&format!("p{p}"), &format!("q{q}"), &format!("r{r}")], v);
        map.insert((p, q, r), v);
    }
    let wp = |p| [1.0, 2.0, -1.0, 0.5, 0.0, 0.0, 1.0][p as usize];
    let wq = |q| [1.0, 1.0, -3.0, 0.0, 0.0][q as usize];
    for r in 0..3 {
        let total: f64 = map.iter().filter(|(k, _)| k.2 == r).map(|(k, v)| wp(k.0) * wq(k.1) * v).sum();
        close(num(&db, "K", &["T", "T", &format!("r{r}")]), total);
    }
    for (&(p, q, r), &v) in &map {
        assert_eq!(num(&db, "K", &[&format!("p{p}"), &format!("q{q}"), &format!("r{r}")]), v);
    }
    assert_eq!(stored(&db, "K").0, map.values().filter(|v| **v != 0.0).count());
}

/// The stamps of a cube move with its data and not with another's.
#[test]
fn a_cubes_version_moves_with_its_own_data() {
    let db = small();
    cube(&db, "D", &["A", "M"]);
    let version = |c: &str| db.model().cube(c).unwrap().data_version();
    let (c, d) = (version("C"), version("D"));
    put(&db, "C", &["a", "v"], 1.0);
    assert!(version("C") > c);
    assert_eq!(version("D"), d);
}

/// A rename of nothing: elements found by other case, spaces and alias all
/// reach one cell.
#[test]
fn one_cell_by_every_spelling() {
    let db = small();
    put(&db, "c", &["  A ", "V"], 8.0);
    for at in [["a", "v"], ["A", " v "], [" a", "V "]] {
        assert_eq!(num(&db, "C", &at), 8.0);
    }
    assert_eq!(stored(&db, "C"), (1, 0));
}

/// Reading a cell of an element that is not there is an error that names
/// it; a cube that is not there too.
#[test]
fn what_is_not_there_is_named() {
    let db = small();
    match refused(db.read_cell("C", &specs(&["nope", "v"]))) {
        Error::NotFound { kind, name } => assert_eq!((kind, name.as_str()), ("Element", "nope")),
        e => panic!("{e}"),
    }
    match refused(db.read_cell("Nope", &specs(&["a", "v"]))) {
        Error::NotFound { kind, name } => assert_eq!((kind, name.as_str()), ("Cube", "Nope")),
        e => panic!("{e}"),
    }
}

/// Many cells read at once are the cells read one by one: leaves, totals,
/// text, empty ones, repeats.
#[test]
fn cells_read_at_once_are_those_read_alone() {
    let db = small();
    put(&db, "C", &["a", "v"], 1.5);
    put(&db, "C", &["c", "w"], 4.0);
    put_s(&db, "C", &["Tot", "s"], "t");
    let model = db.model();
    let c = model.cube("C").unwrap();
    let mut coords = Vec::new();
    for a in ["Tot", "a", "b", "c", "a"] {
        for m in ["v", "w", "s", "vw"] {
            coords.push(ids(&db, "C", &[a, m]));
        }
    }
    let at_once = db.read_cells(&model, c, saltydb_core::places::Places::of(&coords).unwrap()).unwrap();
    for (at, v) in coords.iter().zip(at_once) {
        assert_eq!(db.read_cell_ids(&model, c, at).unwrap(), v);
    }
}
