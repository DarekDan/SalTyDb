//! Dimensions: names, order, types, edges, weights, levels, hierarchies and
//! what deleting or changing any of them does to cells, totals, subsets,
//! attributes and the dimensions' users.

use saltydb_core::name_prefix;

use saltydb_core::{AttrValue, AttributeKind, Error, Op};

use crate::*;

pub fn names(db: &Database, dim: &str, hier: &str) -> String {
    let m = db.model();
    let d = m.dimension(dim).unwrap();
    let h = d.hierarchy(hier).unwrap();
    h.members().map(|id| d.element_name(id).to_string()).collect::<Vec<_>>().join(" ")
}

fn attribute(dim: &str, name: &str, kind: AttributeKind) -> Op {
    Op::AddAttribute { dimension: dim.into(), name: name.into(), kind }
}

fn set_attr(dim: &str, element: &str, attribute: &str, value: Option<AttrValue>) -> Op {
    Op::SetAttribute {
        dimension: dim.into(),
        hierarchy: String::new(),
        element: element.into(),
        attribute: attribute.into(),
        value,
    }
}

fn subset(dim: &str, name: &str, expression: Option<&str>, elements: &[&str]) -> Op {
    Op::CreateSubset {
        dimension: dim.into(),
        hierarchy: dim.into(),
        name: name.into(),
        expression: expression.map(String::from),
        elements: elements.iter().map(|e| (*e).to_string()).collect(),
    }
}

/// A dimension, cube or hierarchy name may not hold any of `\ / : * ? " < > | '`.
#[test]
fn object_names_refuse_the_reserved_signs() {
    let db = small();
    for sign in ['\\', '/', ':', '*', '?', '"', '<', '>', '|', '\''] {
        let name = format!("x{sign}y");
        for op in [
            Op::CreateDimension { name: name.clone() },
            Op::CreateCube { name: name.clone(), dimensions: vec!["A".into(), "M".into()] },
            Op::CreateHierarchy { dimension: "A".into(), name: name.clone() },
        ] {
            assert!(matches!(refused(db.execute(vec![op])), Error::InvalidName { .. }), "{name}");
        }
    }
}

/// Element names may hold those signs, and are found by them.
#[test]
fn element_names_take_any_sign() {
    let db = small();
    for (i, n) in ["a/b", "c:d", "e*f?", "g'h", "\"i\"", "j|k", "l<m>"].iter().enumerate() {
        db.execute(vec![add("A", "", n, ElementType::Numeric)]).unwrap();
        put(&db, "C", &[n, "v"], i as f64 + 1.0);
        assert_eq!(num(&db, "C", &[n, "v"]), i as f64 + 1.0, "{n}");
    }
}

/// Two names that differ by case and spaces only are one dimension.
#[test]
fn a_dimension_name_that_differs_by_case_and_spaces_is_taken() {
    let db = small();
    for n in ["a", "A ", " a"] {
        assert!(matches!(
            refused(db.execute(vec![Op::CreateDimension { name: n.into() }])),
            Error::AlreadyExists { .. } | Error::InvalidName { .. }
        ));
    }
}

/// The elements keep the order they were added in.
#[test]
fn elements_keep_the_order_they_came_in() {
    let db = open();
    dim(&db, "Z", "z y:C x m:S a", "y>a y>z");
    assert_eq!(names(&db, "Z", "Z"), "z y x m a");
}

/// `ReorderElements` puts the named elements first, in the order given,
/// and the others after them as they were.
#[test]
fn reordering_puts_the_named_elements_first() {
    let db = open();
    dim(&db, "Z", "a b c d e", "");
    db.execute(vec![Op::ReorderElements {
        dimension: "Z".into(),
        hierarchy: "Z".into(),
        names: vec!["d".into(), "b".into()],
    }])
    .unwrap();
    assert_eq!(names(&db, "Z", "Z"), "d b a c e");
}

/// Reordering moves no cell and no total.
#[test]
fn reordering_keeps_cells_and_totals() {
    let db = small();
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "C", &["b", "v"], 10.0);
    put(&db, "C", &["c", "v"], 100.0);
    db.execute(vec![Op::ReorderElements {
        dimension: "A".into(),
        hierarchy: "A".into(),
        names: vec!["c".into(), "a".into()],
    }])
    .unwrap();
    assert_eq!(
        (num(&db, "C", &["a", "v"]), num(&db, "C", &["b", "v"]), num(&db, "C", &["c", "v"])),
        (1.0, 10.0, 100.0)
    );
    // 1 + 10 - 100
    assert_eq!(num(&db, "C", &["Tot", "v"]), -89.0);
}

/// A reorder naming an element that is not there changes nothing.
#[test]
fn reordering_by_an_unknown_name_is_refused() {
    let db = open();
    dim(&db, "Z", "a b c", "");
    refused(db.execute(vec![Op::ReorderElements {
        dimension: "Z".into(),
        hierarchy: "Z".into(),
        names: vec!["c".into(), "nope".into()],
    }]));
    assert_eq!(names(&db, "Z", "Z"), "a b c");
}

/// Sorted by name in either direction, whatever the case.
#[test]
fn sorting_by_name_ignores_case() {
    let db = open();
    dim(&db, "Z", "beta Alpha gamma Delta", "");
    let sort = |down| Op::SortDimension {
        dimension: "Z".into(),
        elements: "ByName".into(),
        elements_descending: down,
        components: String::new(),
        components_descending: false,
    };
    db.execute(vec![sort(false)]).unwrap();
    assert_eq!(names(&db, "Z", "Z"), "Alpha beta Delta gamma");
    db.execute(vec![sort(true)]).unwrap();
    assert_eq!(names(&db, "Z", "Z"), "gamma Delta beta Alpha");
}

/// Levels count from the leaves: the longest way down decides.
#[test]
fn a_level_is_the_longest_way_to_a_leaf() {
    let db = open();
    dim(&db, "Z", "Top:C Mid:C Low:C x y", "Top>Mid Top>y Mid>Low Low>x");
    let m = db.model();
    let d = m.dimension("Z").unwrap();
    let h = d.hierarchy("Z").unwrap();
    let level = |n: &str| d.element_level(h, d.lookup("Z", n).unwrap());
    assert_eq!((level("Top"), level("Mid"), level("Low"), level("x"), level("y")), (3, 2, 1, 0, 0));
}

/// Taking the deepest branch away lowers the levels above it.
#[test]
fn levels_fall_when_the_deepest_branch_goes() {
    let db = open();
    dim(&db, "Z", "Top:C Mid:C Low:C x y", "Top>Mid Top>y Mid>Low Low>x");
    db.execute(vec![delete("Z", "", "Mid")]).unwrap();
    let m = db.model();
    let d = m.dimension("Z").unwrap();
    let h = d.hierarchy("Z").unwrap();
    assert_eq!(d.element_level(h, d.lookup("Z", "Top").unwrap()), 1);
    assert_eq!(d.element_level(h, d.lookup("Z", "Low").unwrap()), 1);
}

/// A hierarchy with leaves at two depths is unbalanced (2), one with all
/// at the same depth balanced (0).
#[test]
fn structure_follows_edges_coming_and_going() {
    let db = open();
    dim(&db, "Z", "T:C S:C a b", "T>S S>a S>b");
    let structure = || db.model().dimension("Z").unwrap().hierarchy("Z").unwrap().structure();
    assert_eq!(structure(), 0);
    db.execute(vec![add("Z", "", "c", ElementType::Numeric), edge("Z", "", "T", "c", 1.0)]).unwrap();
    assert_eq!(structure(), 2);
    db.execute(vec![delete("Z", "", "c")]).unwrap();
    assert_eq!(structure(), 0);
}

/// A circle over three levels is refused, and one made within a single
/// transaction too.
#[test]
fn circles_within_one_transaction_are_refused() {
    let db = open();
    dim(&db, "Z", "p:C q:C r:C", "");
    let e = refused(db.execute(vec![
        edge("Z", "", "p", "q", 1.0),
        edge("Z", "", "q", "r", 1.0),
        edge("Z", "", "r", "p", 1.0),
    ]));
    assert!(matches!(e, Error::Cycle { .. }), "{e}");
    // Nothing of it stays.
    let m = db.model();
    assert_eq!(m.dimension("Z").unwrap().hierarchy("Z").unwrap().edges().count(), 0);
}

/// `UpdateEdge` of an edge that is not there is refused.
#[test]
fn the_weight_of_no_edge_cannot_change() {
    let db = small();
    refused(db.execute(vec![Op::UpdateEdge {
        dimension: "A".into(),
        hierarchy: "A".into(),
        parent: "Tot".into(),
        child: "Tot".into(),
        weight: 2.0,
    }]));
}

/// Fractional and large weights multiply along the way down:
/// 2 x 0.25 x 8 = 4.
#[test]
fn weights_multiply_along_the_path() {
    let db = open();
    dim(&db, "Z", "T:C S:C R:C x", "T>S*2 S>R*0.25 R>x*-8");
    dim(&db, "M", "v", "");
    cube(&db, "K", &["Z", "M"]);
    put(&db, "K", &["x", "v"], 3.0);
    // 3 x -8 x 0.25 x 2
    assert_eq!(num(&db, "K", &["T", "v"]), -12.0);
}

/// A leaf reached over two paths counts once per path, each with the
/// product of its weights: 1 x 2 + 3 x -1 = -1.
#[test]
fn a_leaf_over_two_paths_adds_up_their_weights() {
    let db = open();
    dim(&db, "Z", "T:C P:C Q:C x", "T>P T>Q*3 P>x*2 Q>x*-1");
    dim(&db, "M", "v", "");
    cube(&db, "K", &["Z", "M"]);
    put(&db, "K", &["x", "v"], 10.0);
    assert_eq!(num(&db, "K", &["T", "v"]), -10.0);
}

/// Deleting a total keeps its children and their cells.
#[test]
fn deleting_a_total_keeps_the_cells_beneath_it() {
    let db = small();
    put(&db, "C", &["a", "v"], 4.0);
    db.execute(vec![delete("A", "", "Tot")]).unwrap();
    assert_eq!(num(&db, "C", &["a", "v"]), 4.0);
    assert_eq!(names(&db, "A", "A"), "a b c");
}

/// A deleted leaf put back under its old name is empty.
#[test]
fn a_leaf_put_back_is_empty() {
    let db = small();
    put(&db, "C", &["a", "v"], 4.0);
    put_s(&db, "C", &["a", "s"], "kept?");
    db.execute(vec![delete("A", "", "a")]).unwrap();
    db.execute(vec![add("A", "", "a", ElementType::Numeric), edge("A", "", "Tot", "a", 1.0)]).unwrap();
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
    assert_eq!(text(&db, "C", &["a", "s"]), "");
    assert_eq!(num(&db, "C", &["Tot", "v"]), 0.0);
}

/// Deleted and put back within one transaction, a leaf is empty too.
#[test]
fn a_leaf_deleted_and_put_back_at_once_is_empty() {
    let db = small();
    put(&db, "C", &["b", "v"], 7.0);
    db.execute(vec![delete("A", "", "b"), add("A", "", "b", ElementType::Numeric), edge("A", "", "Tot", "b", 1.0)])
        .unwrap();
    assert_eq!(num(&db, "C", &["Tot", "v"]), 0.0);
}

/// Text stored at a total goes with the total.
#[test]
fn text_at_a_total_goes_with_the_total() {
    let db = small();
    put_s(&db, "C", &["Tot", "s"], "note");
    db.execute(vec![delete("A", "", "Tot")]).unwrap();
    db.execute(vec![add("A", "", "Tot", ElementType::Consolidated)]).unwrap();
    assert_eq!(text(&db, "C", &["Tot", "s"]), "");
}

/// A deleted element is gone from every cube that has the dimension, the
/// ones where it is not the first dimension included.
#[test]
fn a_deleted_element_is_gone_from_every_cube() {
    let db = small();
    dim(&db, "B", "x y", "");
    cube(&db, "D", &["B", "A", "M"]);
    put(&db, "D", &["x", "b", "v"], 1.0);
    put(&db, "D", &["y", "c", "v"], 2.0);
    db.execute(vec![delete("A", "", "b")]).unwrap();
    let m = db.model();
    assert_eq!(m.cube("D").unwrap().stored_cells(), (1, 0));
    assert_eq!(num(&db, "D", &["y", "c", "v"]), 2.0);
}

/// A dimension in use cannot be deleted; once its last cube is gone it can.
#[test]
fn a_dimension_goes_after_its_last_cube() {
    let db = small();
    cube(&db, "C2", &["M", "A"]);
    let drop_dim = || db.execute(vec![Op::DeleteDimension { name: "A".into() }]);
    assert!(matches!(refused(drop_dim()), Error::InUse(_)));
    db.execute(vec![Op::DeleteCube { name: "C".into() }]).unwrap();
    assert!(matches!(refused(drop_dim()), Error::InUse(_)));
    db.execute(vec![Op::DeleteCube { name: "C2".into() }]).unwrap();
    drop_dim().unwrap();
    assert!(db.model().dimension("A").is_err());
}

/// A cube and its dimensions may go in one transaction.
#[test]
fn a_cube_and_its_dimensions_go_at_once() {
    let db = small();
    db.execute(vec![
        Op::DeleteCube { name: "C".into() },
        Op::DeleteDimension { name: "A".into() },
        Op::DeleteDimension { name: "M".into() },
    ])
    .unwrap();
    assert!(db.model().cube("C").is_err() && db.model().dimension("M").is_err());
}

/// A leaf of two hierarchies keeps its cells while one of them holds it.
#[test]
fn a_leaf_stays_while_one_hierarchy_holds_it() {
    let db = small();
    hierarchy(&db, "A", "Alt", "X:C a", "X>a");
    put(&db, "C", &["a", "v"], 2.0);
    db.execute(vec![delete("A", "A", "a")]).unwrap();
    assert_eq!(num(&db, "C", &["Alt::a", "v"]), 2.0);
    assert_eq!(num(&db, "C", &["Alt::X", "v"]), 2.0);
    assert_eq!(num(&db, "C", &["Tot", "v"]), 0.0);
}

/// A leaf that no hierarchy but `Leaves` holds any more keeps its cells and
/// its attribute values, and is the same leaf when it is put back.
#[test]
fn a_leaf_stays_in_leaves() {
    let db = small();
    hierarchy(&db, "A", "Alt", "X:C a only", "X>a X>only");
    run_ok(&db, "AttrInsert('A', '', 'At', 'S'); AttrInsert('A', '', 'Al', 'A');");
    run_ok(&db, "AttrPutS('kept', 'A', 'a', 'At'); AttrPutS('alias', 'A', 'a', 'Al');");
    put(&db, "C", &["a", "v"], 2.0);
    put_s(&db, "C", &["a", "s"], "text");
    db.execute(vec![delete("A", "A", "a"), delete("A", "Alt", "a")]).unwrap();
    let left = |db: &Db| {
        assert_eq!(names(db, "A", "A"), "Tot b c");
        assert_eq!(names(db, "A", "Alt"), "X only");
        assert_eq!(names(db, "A", "Leaves"), "a b c only");
        assert_eq!((num(db, "C", &["Tot", "v"]), num(db, "C", &["Alt::X", "v"])), (0.0, 0.0));
        assert_eq!(num(db, "C", &["Leaves::a", "v"]), 2.0);
        assert_eq!(text(db, "C", &["Leaves::alias", "s"]), "text");
        assert_eq!(values(db, "SELECT {[A].[Leaves].MEMBERS} ON 0 FROM [C] WHERE ([M].[M].[v])"), "2 - - -");
        assert!(try_query(db, "SELECT {[A].[A].[a]} ON 0 FROM [C]").is_err());
    };
    left(&db);
    let db = db.reopen();
    left(&db);
    db.checkpoint().unwrap();
    let db = db.reopen();
    left(&db);
    // Another of its name is refused: its type is taken.
    assert!(matches!(refused(db.execute(vec![add("A", "A", "a", ElementType::String)])), Error::LeafTypeConflict(_)));
    for h in ["A", "Alt"] {
        assert!(matches!(
            refused(db.execute(vec![add("A", h, "a", ElementType::Consolidated)])),
            Error::LeafConsolidation(_)
        ));
    }
    db.execute(vec![add("A", "A", "a", ElementType::Numeric), edge("A", "A", "Tot", "a", 1.0)]).unwrap();
    assert_eq!((num(&db, "C", &["a", "v"]), num(&db, "C", &["Tot", "v"])), (2.0, 2.0));
    assert_eq!(text(&db, "C", &["alias", "s"]), "text");
    // Deleted from `Leaves` it is gone from every hierarchy.
    db.execute(vec![delete("A", "Leaves", "a")]).unwrap();
    assert_eq!((names(&db, "A", "A"), names(&db, "A", "Leaves")), ("Tot b c".into(), "b c only".into()));
    assert_eq!(db.model().cube("C").unwrap().stored_cells(), (0, 0));
    db.execute(vec![add("A", "A", "a", ElementType::Numeric)]).unwrap();
    assert_eq!((num(&db, "C", &["a", "v"]), text(&db, "C", &["a", "s"])), (0.0, String::new()));
    assert_eq!(names(&db, "A", "Leaves"), "b c only a");
}

/// Leaves are put into `Leaves` itself, totals are not; one name is a leaf
/// of the dimension or totals of its hierarchies.
#[test]
fn leaves_are_put_into_leaves() {
    let db = small();
    hierarchy(&db, "A", "Alt", "X:C a", "X>a");
    db.execute(vec![add("A", "Leaves", "n", ElementType::Numeric), add("A", "Leaves", "t", ElementType::String)])
        .unwrap();
    put(&db, "C", &["Leaves::n", "v"], 7.0);
    assert_eq!((names(&db, "A", "A"), names(&db, "A", "Leaves")), ("Tot a b c".into(), "a b c n t".into()));
    db.execute(vec![add("A", "", "n", ElementType::Numeric)]).unwrap();
    assert_eq!(num(&db, "C", &["n", "v"]), 7.0);
    let conflict = |op: Op| matches!(refused(db.execute(vec![op])), Error::LeafConsolidation(_));
    assert!(matches!(
        refused(db.execute(vec![add("A", "Leaves", "q", ElementType::Consolidated)])),
        Error::LeavesConsolidation
    ));
    assert!(conflict(add("A", "Leaves", "Tot", ElementType::Numeric)));
    assert!(conflict(add("A", "Alt", "Tot", ElementType::Numeric)));
    assert!(conflict(add("A", "Alt", "b", ElementType::Consolidated)));
    assert!(conflict(edge("A", "Leaves", "a", "b", 1.0)));
    assert!(conflict(edge("A", "A", "a", "b", 1.0)));
    // A total of the same name in the next hierarchy is another total.
    db.execute(vec![add("A", "Alt", "Tot", ElementType::Consolidated)]).unwrap();
    // A leaf of one hierarchy becomes a total: it is no leaf any more.
    db.execute(vec![edge("A", "A", "b", "c", 1.0)]).unwrap();
    assert_eq!(names(&db, "A", "Leaves"), "a c n t");
}

/// What processes do with `Leaves`.
#[test]
fn processes_and_leaves() {
    let db = small();
    hierarchy(&db, "A", "Alt", "X:C a o", "X>a X>o");
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "C", &["b", "v"], 2.0);
    run_ok(&db, "DimensionElementDelete('A', 'a');");
    run_ok(&db, "HierarchyElementDelete('A', 'Alt', 'a');");
    assert_eq!((names(&db, "A", "A"), names(&db, "A", "Leaves")), ("Tot b c".into(), "a b c o".into()));
    run_ok(&db, "DimensionElementInsert('A', '', 'a', 'N');");
    assert_eq!(num(&db, "C", &["a", "v"]), 1.0);
    // Deleted from `Leaves` and put back in one procedure, it is the same.
    run_ok(&db, "HierarchyElementDelete('A', 'Leaves', 'a'); DimensionElementInsert('A', '', 'a', 'N');");
    assert_eq!((names(&db, "A", "A"), names(&db, "A", "Leaves")), ("Tot b c a".into(), "b c o a".into()));
    assert_eq!(num(&db, "C", &["a", "v"]), 1.0);
    run_ok(&db, "HierarchyElementDelete('A', 'Leaves', 'a');");
    assert_eq!((names(&db, "A", "A"), names(&db, "A", "Leaves")), ("Tot b c".into(), "b c o".into()));
    run_ok(
        &db,
        "HierarchyElementInsert('A', 'Leaves', '', 'q', 'N'); HierarchyElementInsert('A', 'Leaves', 'b', 'p', 'N');",
    );
    assert_eq!(names(&db, "A", "Leaves"), "p b c o q");
    run_ok(&db, "x = 1; HierarchyElementDeleteDirect('A', 'Leaves', 'p');");
    assert_eq!(names(&db, "A", "Leaves"), "b c o q");
    // A dimension taken apart, queried, and made again.
    run_ok(&db, "DimensionDeleteAllElements('A');");
    assert_eq!((names(&db, "A", "A"), names(&db, "A", "Leaves")), (String::new(), "b c o q".into()));
    assert_eq!(values(&db, "SELECT {[A].[Leaves].MEMBERS} ON 0 FROM [C] WHERE ([M].[M].[v])"), "2 - - -");
    for (code, says) in [
        ("DimensionElementInsert('A', '', 'n', 'N'); DimensionElementInsert('A', '', 'b', 'S');",
         "Insertion of element \"b\" into hierarchy \"A\" failed because the leaf already exists in the dimension and is of a different leaf type."),
        ("DimensionElementInsert('A', '', 'b', 'C');",
         "Insertion of leaf \"b\" into hierarchy \"A\" failed because a consolidated element by that name already exists in the dimension."),
        ("HierarchyElementInsert('A', 'Leaves', '', 'qc', 'C');",
         "Cannot insert a consolidated element (\"qc\") into an all leaves hierarchy (\"A:Leaves\")"),
        ("HierarchyElementComponentAdd('A', 'Leaves', 'b', 'c', 1);",
         "Cannot insert a consolidated element (\"b\") into an all leaves hierarchy (\"A:Leaves\")"),
    ] {
        let o = run(&db, &prolog(code));
        assert_eq!(o.status, ti::Status::Aborted, "{code}");
        let lines = o.log.map(|l| l.lines).unwrap_or_default();
        assert!(lines.iter().any(|l| l.contains(says)), "{code}: {lines:?}");
        assert_eq!((names(&db, "A", "A"), names(&db, "A", "Leaves")), (String::new(), "b c o q".into()));
    }
    run_ok(&db, "DimensionElementInsert('A', '', 'T', 'C'); DimensionElementComponentAdd('A', 'T', 'b', 3);");
    assert_eq!(num(&db, "C", &["T", "v"]), 6.0);
}

/// A cell's address names a leaf of another hierarchy by its name alone, in
/// processes and in rules; the element functions do not.
#[test]
fn a_cell_of_a_leaf_of_another_hierarchy() {
    let db = small();
    hierarchy(&db, "A", "Alt", "X:C a o", "X>a X>o");
    run_ok(&db, "CellPutN(3, 'C', 'o', 'v'); CellPutN(CellGetN('C', 'o', 'v') + 1, 'C', 'b', 'v');");
    assert_eq!((num(&db, "C", &["Alt::X", "v"]), num(&db, "C", &["b", "v"])), (3.0, 4.0));
    let o = run(&db, &prolog("CellPutN(3, 'C', 'X', 'v'); CellPutN(3, 'C', 'Alt:b', 'v');"));
    assert_eq!((o.status, o.log.map_or(0, |l| l.lines.len())), (ti::Status::HasMinorErrors, 2));
    rules(&db, "C", "['a','v'] = N: DB('C', 'o', 'v') * 10 + DIMIX('A', 'o');");
    assert_eq!(num(&db, "C", &["a", "v"]), 30.0);
    assert_eq!(num(&db, "C", &["Alt::X", "v"]), 33.0);
    rules(&db, "C", "['o','v'] = N: 77;");
    assert_eq!(num(&db, "C", &["Alt::X", "v"]), 77.0);
    rules(&db, "C", "['o'] = N: 78;");
    assert_eq!(num(&db, "C", &["Alt::X", "v"]), 78.0);
}

/// Deleting a hierarchy takes its own totals; the leaves only it holds stay
/// in `Leaves`, and the first hierarchy's cells stay.
#[test]
fn a_deleted_hierarchy_leaves_its_leaves() {
    let db = small();
    hierarchy(&db, "A", "Alt", "X:C a only", "X>a X>only");
    put(&db, "C", &["a", "v"], 2.0);
    put(&db, "C", &["Alt::only", "v"], 9.0);
    db.execute(vec![Op::DeleteHierarchy { dimension: "A".into(), name: "Alt".into() }]).unwrap();
    assert_eq!(names(&db, "A", "Leaves"), "a b c only");
    assert_eq!(num(&db, "C", &["only", "v"]), 9.0);
    assert_eq!(num(&db, "C", &["a", "v"]), 2.0);
    assert!(db.read_cell("C", &specs(&["Alt::X", "v"])).is_err());
    assert_eq!(names(&db, "A", "A"), "Tot a b c");
}

/// One name cannot be a leaf of numbers in one hierarchy and of text in
/// another.
#[test]
fn a_leaf_has_one_type_in_every_hierarchy() {
    let db = small();
    db.execute(vec![Op::CreateHierarchy { dimension: "A".into(), name: "Alt".into() }]).unwrap();
    assert!(matches!(refused(db.execute(vec![add("A", "Alt", "a", ElementType::String)])), Error::LeafTypeConflict(_)));
}

/// A name may be a total in one hierarchy and another total in the next:
/// each has the children of its hierarchy.
#[test]
fn a_total_of_one_name_in_two_hierarchies_has_its_own_children() {
    let db = small();
    hierarchy(&db, "A", "Alt", "Tot:C b", "Tot>b*100");
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "C", &["b", "v"], 2.0);
    assert_eq!(num(&db, "C", &["Tot", "v"]), 3.0);
    assert_eq!(num(&db, "C", &["Alt::Tot", "v"]), 200.0);
}

/// Attributes are kept for totals and leaves, per type; an unset one is
/// nothing.
#[test]
fn attributes_hold_text_numbers_and_aliases() {
    let db = small();
    db.execute(vec![
        attribute("A", "Col", AttributeKind::String),
        attribute("A", "Num", AttributeKind::Numeric),
        attribute("A", "Ali", AttributeKind::Alias),
        set_attr("A", "Tot", "Col", Some(AttrValue::Text("red".into()))),
        set_attr("A", "a", "Num", Some(AttrValue::Number(2.5))),
        set_attr("A", "a", "Ali", Some(AttrValue::Text("First".into()))),
    ])
    .unwrap();
    let m = db.model();
    let d = m.dimension("A").unwrap();
    let id = |n: &str| d.lookup("A", n).unwrap();
    assert_eq!(d.attribute_value("Col", id("Tot")), Some(&AttrValue::Text("red".into())));
    assert_eq!(d.attribute_value("num", id("a")), Some(&AttrValue::Number(2.5)));
    assert_eq!(d.attribute_value("Col", id("a")), None);
    assert_eq!(id("FIRST"), id("a"));
}

/// An alias may not be the name of another element or another's alias.
#[test]
fn an_alias_names_one_element_only() {
    let db = small();
    db.execute(vec![
        attribute("A", "Ali", AttributeKind::Alias),
        set_attr("A", "a", "Ali", Some(AttrValue::Text("First".into()))),
    ])
    .unwrap();
    for taken in ["First", "f irst", "c"] {
        refused(db.execute(vec![set_attr("A", "b", "Ali", Some(AttrValue::Text(taken.into())))]));
    }
    // Freed, it can be another's.
    db.execute(vec![set_attr("A", "a", "Ali", None)]).unwrap();
    db.execute(vec![set_attr("A", "b", "Ali", Some(AttrValue::Text("First".into())))]).unwrap();
}

/// An element may not take the name an alias has.
#[test]
fn a_new_element_may_not_take_an_alias() {
    let db = small();
    db.execute(vec![
        attribute("A", "Ali", AttributeKind::Alias),
        set_attr("A", "a", "Ali", Some(AttrValue::Text("First".into()))),
    ])
    .unwrap();
    refused(db.execute(vec![add("A", "", "FIRST", ElementType::Numeric)]));
}

/// A number attribute takes no text, a text attribute no number.
#[test]
fn attribute_values_are_of_their_type() {
    let db = small();
    db.execute(vec![attribute("A", "Num", AttributeKind::Numeric)]).unwrap();
    refused(db.execute(vec![set_attr("A", "a", "Num", Some(AttrValue::Text("x".into())))]));
}

/// A deleted attribute takes its values and, for an alias, its names; one
/// of the same name starts empty.
#[test]
fn a_deleted_attribute_takes_its_values() {
    let db = small();
    db.execute(vec![
        attribute("A", "Ali", AttributeKind::Alias),
        set_attr("A", "a", "Ali", Some(AttrValue::Text("First".into()))),
    ])
    .unwrap();
    let drop_it = Op::DeleteAttribute { dimension: "A".into(), name: "Ali".into() };
    db.execute(vec![drop_it]).unwrap();
    assert!(db.read_cell("C", &specs(&["First", "v"])).is_err());
    db.execute(vec![attribute("A", "Ali", AttributeKind::Alias)]).unwrap();
    assert!(db.read_cell("C", &specs(&["First", "v"])).is_err());
}

/// A deleted element's attributes do not come back with its name.
#[test]
fn attributes_go_with_their_element() {
    let db = small();
    db.execute(vec![
        attribute("A", "Col", AttributeKind::String),
        set_attr("A", "a", "Col", Some(AttrValue::Text("red".into()))),
    ])
    .unwrap();
    db.execute(vec![delete("A", "", "a"), add("A", "", "a", ElementType::Numeric)]).unwrap();
    let m = db.model();
    let d = m.dimension("A").unwrap();
    assert_eq!(d.attribute_value("Col", d.lookup("A", "a").unwrap()), None);
}

/// A static subset loses the elements that are deleted, and does not get
/// them back with their name.
#[test]
fn a_static_subset_loses_deleted_elements() {
    let db = small();
    db.execute(vec![subset("A", "S", None, &["c", "a", "b"])]).unwrap();
    db.execute(vec![delete("A", "", "a")]).unwrap();
    assert_eq!(axis(&db, concat!("SELECT {", name_prefix!(), "SUBSETTOSET([A].[A],\"S\")} ON 0 FROM [C]"), 0), "c b");
}

/// A subset may name the same element twice; the order is kept.
#[test]
fn a_static_subset_keeps_order_and_repeats() {
    let db = small();
    db.execute(vec![subset("A", "S", None, &["c", "a", "c"])]).unwrap();
    assert_eq!(axis(&db, concat!("SELECT {", name_prefix!(), "SUBSETTOSET([A].[A],\"S\")} ON 0 FROM [C]"), 0), "c a c");
}

/// A subset of an element that is not there is refused.
#[test]
fn a_subset_of_no_element_is_refused() {
    let db = small();
    refused(db.execute(vec![subset("A", "S", None, &["a", "nope"])]));
    assert!(db.model().dimension("A").unwrap().hierarchy("A").unwrap().subset("S").is_none());
}

/// A dynamic subset follows the dimension.
#[test]
fn a_dynamic_subset_follows_the_dimension() {
    let db = small();
    db.execute(vec![subset(
        "A",
        "Leaves",
        Some(concat!("{", name_prefix!(), "FILTERBYLEVEL({", name_prefix!(), "SUBSETALL([A].[A])},0)}")),
        &[],
    )])
    .unwrap();
    let q = concat!("SELECT {", name_prefix!(), "SUBSETTOSET([A].[A],\"Leaves\")} ON 0 FROM [C]");
    assert_eq!(axis(&db, q, 0), "a b c");
    db.execute(vec![add("A", "", "d", ElementType::Numeric), delete("A", "", "b")]).unwrap();
    assert_eq!(axis(&db, q, 0), "a c d");
}

/// Subsets belong to their hierarchy: one name in two hierarchies.
#[test]
fn one_subset_name_in_two_hierarchies() {
    let db = small();
    hierarchy(&db, "A", "Alt", "X:C a c", "X>a X>c");
    db.execute(vec![
        subset("A", "S", None, &["b"]),
        Op::CreateSubset {
            dimension: "A".into(),
            hierarchy: "Alt".into(),
            name: "S".into(),
            expression: None,
            elements: vec!["c".into()],
        },
    ])
    .unwrap();
    assert_eq!(axis(&db, concat!("SELECT {", name_prefix!(), "SUBSETTOSET([A].[A],\"S\")} ON 0 FROM [C]"), 0), "b");
    assert_eq!(axis(&db, concat!("SELECT {", name_prefix!(), "SUBSETTOSET([A].[Alt],\"S\")} ON 0 FROM [C]"), 0), "c");
}

/// A text element takes no children.
#[test]
fn a_text_element_is_no_part_of_a_total() {
    let db = small();
    refused(db.execute(vec![edge("M", "", "vw", "s", 1.0)]));
}

/// A dimension deleted and made again under its name is a new one: cells of
/// a new cube over it start empty, and its attributes are gone.
#[test]
fn a_dimension_made_again_starts_afresh() {
    let db = small();
    put(&db, "C", &["a", "v"], 1.0);
    db.execute(vec![attribute("A", "Col", AttributeKind::String)]).unwrap();
    db.execute(vec![Op::DeleteCube { name: "C".into() }, Op::DeleteDimension { name: "A".into() }]).unwrap();
    dim(&db, "A", "a z", "");
    cube(&db, "C", &["A", "M"]);
    assert_eq!(num(&db, "C", &["a", "v"]), 0.0);
    assert!(db.model().dimension("A").unwrap().attribute("Col").is_none());
}

/// A thousand elements under one parent, half of them deleted, total what
/// is left: 0 + 2 + ... + 998 = 249,500.
#[test]
fn many_deletes_leave_the_right_total() {
    let db = open();
    let mut ops = vec![Op::CreateDimension { name: "Z".into() }, add("Z", "", "T", ElementType::Consolidated)];
    for i in 0..1000 {
        ops.push(add("Z", "", &format!("e{i}"), ElementType::Numeric));
        ops.push(edge("Z", "", "T", &format!("e{i}"), 1.0));
    }
    db.execute(ops).unwrap();
    dim(&db, "M", "v", "");
    cube(&db, "K", &["Z", "M"]);
    let mut tx = db.begin();
    for i in 0..1000 {
        tx.write_one("K", ids(&db, "K", &[&format!("e{i}"), "v"]), CellValue::Number(f64::from(i)), false).unwrap();
    }
    tx.commit().unwrap();
    db.execute((0..1000).filter(|i| i % 2 == 1).map(|i| delete("Z", "", &format!("e{i}"))).collect()).unwrap();
    assert_eq!(num(&db, "K", &["T", "v"]), 249_500.0);
}

/// An element in the middle of a path is moved to another parent: both
/// totals follow.
#[test]
fn a_branch_moved_to_another_parent() {
    let db = open();
    dim(&db, "Z", "P:C Q:C S:C x y", "P>S S>x Q>y");
    dim(&db, "M", "v", "");
    cube(&db, "K", &["Z", "M"]);
    put(&db, "K", &["x", "v"], 1.0);
    put(&db, "K", &["y", "v"], 10.0);
    assert_eq!((num(&db, "K", &["P", "v"]), num(&db, "K", &["Q", "v"])), (1.0, 10.0));
    db.execute(vec![
        Op::DeleteEdge { dimension: "Z".into(), hierarchy: "Z".into(), parent: "P".into(), child: "S".into() },
        edge("Z", "", "Q", "S", 2.0),
    ])
    .unwrap();
    assert_eq!((num(&db, "K", &["P", "v"]), num(&db, "K", &["Q", "v"])), (0.0, 12.0));
}
