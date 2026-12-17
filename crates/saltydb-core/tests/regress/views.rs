//! Views and annotations: how a native view is put together, what it gives
//! when what it names changes, private ones beside public ones.

use saltydb_core::name_prefix;

use saltydb_core::annotation::Annotation;
use saltydb_core::view::{NativeView, SubsetRef, View, ViewAxis, ViewExtract, ViewKind, ViewTitle};
use saltydb_core::Op;

use crate::*;

fn ax(dim: &str, hier: &str, subset: SubsetRef) -> ViewAxis {
    ViewAxis { dimension: dim.into(), hierarchy: hier.into(), subset }
}

fn listed(names: &[&str]) -> SubsetRef {
    SubsetRef::Elements(names.iter().map(|s| (*s).to_string()).collect())
}

fn native(columns: Vec<ViewAxis>, rows: Vec<ViewAxis>, titles: Vec<ViewTitle>) -> NativeView {
    NativeView {
        columns,
        rows,
        titles,
        suppress_empty_columns: false,
        suppress_empty_rows: false,
        format_string: String::new(),
        extract: ViewExtract::default(),
    }
}

fn mdx_view(name: &str, q: &str) -> View {
    View { name: name.into(), kind: ViewKind::Mdx { mdx: q.into() } }
}

fn put_view(db: &Database, v: View) -> saltydb_core::Result<u64> {
    db.execute(vec![Op::CreateView { cube: "C".into(), view: v }])
}

/// A title's selected element is the slicer; without one the first of its
/// subset is.
#[test]
fn a_title_takes_its_selected_element_or_the_first() {
    let db = small();
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "C", &["b", "v"], 2.0);
    for (selected, expected) in [(Some("b"), "2"), (None, "1")] {
        let title = ViewTitle { axis: ax("A", "A", listed(&["a", "b"])), selected: selected.map(String::from) };
        let v = native(vec![ax("M", "M", listed(&["v"]))], vec![], vec![title]);
        assert_eq!(values(&db, &v.to_mdx("C")), expected);
    }
}

/// The query of a view as it is run.
fn settled(db: &Database, v: &NativeView) -> Option<String> {
    let m = db.model();
    v.settled(&m, mdx::MdxOptions::default(), &mdx::AllowAll, None).unwrap().map(|v| v.to_mdx("C"))
}

/// A view runs without the elements it names that were deleted, however it
/// names them; an axis left without members keeps its dimension (the slicer
/// does not get it).
#[test]
fn a_view_runs_without_elements_deleted_since() {
    let db = small();
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "C", &["c", "v"], 3.0);
    db.execute(vec![
        Op::CreateSubset {
            dimension: "A".into(),
            hierarchy: "A".into(),
            name: "Dy".into(),
            expression: Some("{[A].[A].[b], [A].[A].[a]}".into()),
            elements: vec![],
        },
        delete("A", "A", "b"),
    ])
    .unwrap();
    let expr = |x: &str| SubsetRef::Expression(x.into());
    for (rows, left) in [
        (listed(&["b", "a"]), "a"),
        (listed(&["b"]), ""),
        (listed(&[]), ""),
        (expr("{[A].[A].[b], [A].[A].[c]}"), "c"),
        (expr("{[A].[A].[b]}"), ""),
        (expr("[A].[A].[b]"), ""),
        (expr("{[A].[A].[b].Children, [A].[A].[a]}"), "a"),
        (expr(concat!("{Except(", name_prefix!(), "SubsetAll([A].[A]), {[A].[A].[b], [A].[A].[Tot]})}")), "a c"),
        (expr("{}"), ""),
        (expr("{["), ""),
        (SubsetRef::Named("Dy".into()), "a"),
    ] {
        for suppress in [false, true] {
            let mut v = native(vec![ax("M", "M", listed(&["v"]))], vec![ax("A", "A", rows.clone())], vec![]);
            v.suppress_empty_rows = suppress;
            let q = settled(&db, &v).unwrap();
            assert_eq!(axis(&db, &q, 1), left, "{rows:?}");
            assert!(query(&db, &q).axes.len() == 2, "{rows:?}");
        }
    }
}

/// A title stands at its selected element while its subset has it, else at
/// the subset's first; without any the view cannot be run.
#[test]
fn a_title_without_its_selected_element() {
    let db = small();
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "C", &["b", "v"], 2.0);
    put(&db, "C", &["c", "v"], 4.0);
    db.execute(vec![delete("A", "A", "b")]).unwrap();
    let expr = |x: &str| SubsetRef::Expression(x.into());
    let all = || expr(concat!("{", name_prefix!(), "SubsetAll([A])}"));
    for (subset, selected, value) in [
        (listed(&["a", "c"]), Some("c"), Some("4")),
        (listed(&["b", "c", "a"]), Some("b"), Some("4")),
        (listed(&["a"]), Some("c"), Some("1")),
        (expr("{[A].[A].[b], [A].[A].[a]}"), Some("b"), Some("1")),
        (expr("{[A].[A].[a]}"), Some("c"), Some("1")),
        (expr("{[A].[A].[a], [A].[A].[c]}"), Some("c"), Some("4")),
        (expr("{[A].[A].[c]}"), None, Some("4")),
        (all(), Some("c"), Some("4")),
        (all(), Some("b"), Some("-3")),
        (listed(&["b"]), Some("b"), None),
        (expr("{[A].[A].[b]}"), None, None),
        (expr("{["), Some("a"), None),
    ] {
        let title = ViewTitle { axis: ax("A", "A", subset.clone()), selected: selected.map(String::from) };
        let v = native(vec![ax("M", "M", listed(&["v"]))], vec![], vec![title]);
        let got = settled(&db, &v).map(|q| values(&db, &q));
        assert_eq!(got.as_deref(), value, "{subset:?} {selected:?}");
    }
}

/// A process changes a view that names an element deleted since.
#[test]
fn a_process_changes_a_view_of_a_deleted_element() {
    let db = small();
    let title = ViewTitle { axis: ax("M", "M", listed(&["v", "w"])), selected: Some("w".into()) };
    let v = native(vec![], vec![ax("A", "A", listed(&["a", "b"]))], vec![title]);
    put_view(&db, View { name: "V".into(), kind: ViewKind::Native(v) }).unwrap();
    db.execute(vec![delete("A", "A", "b"), delete("M", "M", "w")]).unwrap();
    run_ok(&db, "ViewRowSuppressZeroesSet('C', 'V', 1);");
    let m = db.model();
    let view = m.view(m.cube("C").unwrap(), "V").unwrap();
    let ViewKind::Native(n) = &view.kind else { panic!() };
    assert!(n.suppress_empty_rows);
    assert_eq!(n.rows[0].subset, listed(&["a"]));
    assert_eq!((&n.titles[0].axis.subset, &n.titles[0].selected), (&listed(&["v"]), &None));
}

/// Names with brackets and quotes are written so that they are read back.
#[test]
fn a_view_of_names_with_brackets_and_quotes() {
    let db = open();
    dim(&db, "D]x", "p]q r", "");
    dim(&db, "M", "v", "");
    cube(&db, "Kc", &["D]x", "M"]);
    put(&db, "Kc", &["p]q", "v"], 4.0);
    let v = native(vec![ax("D]x", "D]x", listed(&["p]q"]))], vec![ax("M", "M", listed(&["v"]))], vec![]);
    assert_eq!(values(&db, &v.to_mdx("Kc")), "4");
}

/// Suppression of one axis only, then of the other.
#[test]
fn each_axis_is_suppressed_by_itself() {
    let db = small();
    put(&db, "C", &["b", "v"], 2.0);
    let mut v = native(vec![ax("M", "M", listed(&["v", "w"]))], vec![ax("A", "A", listed(&["a", "b", "c"]))], vec![]);
    v.suppress_empty_rows = true;
    let q = v.to_mdx("C");
    assert_eq!((axis(&db, &q, 0), axis(&db, &q, 1)), ("v w".into(), "b".into()));
    v.suppress_empty_rows = false;
    v.suppress_empty_columns = true;
    let q = v.to_mdx("C");
    assert_eq!((axis(&db, &q, 0), axis(&db, &q, 1)), ("v".into(), "a b c".into()));
}

/// A view over a second hierarchy and one over a public subset of it.
#[test]
fn a_view_of_a_second_hierarchy() {
    let db = small();
    hierarchy(&db, "A", "Alt", "X:C a c", "X>a X>c*2");
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "C", &["c", "v"], 10.0);
    db.execute(vec![Op::CreateSubset {
        dimension: "A".into(),
        hierarchy: "Alt".into(),
        name: "Sub".into(),
        expression: Some("{[A].[Alt].[X],[A].[Alt].[c]}".into()),
        elements: vec![],
    }])
    .unwrap();
    let v = native(vec![ax("M", "M", listed(&["v"]))], vec![ax("A", "Alt", SubsetRef::Named("Sub".into()))], vec![]);
    let q = v.to_mdx("C");
    assert_eq!(axis(&db, &q, 1), "X c");
    // 1 + 10 x 2, and 10
    assert_eq!(values(&db, &q), "21 10");
}

/// A view is made under a name no view of its cube has (names read
/// without case): one replaced is deleted first. A view of another cube of
/// that name is another view.
#[test]
fn a_view_is_replaced_under_its_name() {
    let db = small();
    cube(&db, "D", &["A", "M"]);
    put_view(&db, mdx_view("V", "SELECT {[M].[M].[v]} ON 0 FROM [C]")).unwrap();
    db.execute(vec![Op::CreateView { cube: "D".into(), view: mdx_view("V", "SELECT {[M].[M].[w]} ON 0 FROM [D]") }])
        .unwrap();
    refused(put_view(&db, mdx_view("v", "SELECT {[A].[A].[b]} ON 0 FROM [C]")));
    db.execute(vec![Op::DeleteView { cube: "C".into(), name: "v".into() }]).unwrap();
    put_view(&db, mdx_view("v", "SELECT {[A].[A].[b]} ON 0 FROM [C]")).unwrap();
    let m = db.model();
    let of = |c: &str| m.view(m.cube(c).unwrap(), "V").unwrap().mdx(c);
    assert!(of("C").contains("[b]") && of("D").contains("[w]"));
    assert_eq!(m.views(m.cube("C").unwrap()).len(), 1);
}

/// A deleted view is gone; deleting it again, or a view of no cube, is
/// refused.
#[test]
fn views_are_deleted_once() {
    let db = small();
    put_view(&db, mdx_view("V", "SELECT {[M].[M].[v]} ON 0 FROM [C]")).unwrap();
    let drop_it = || db.execute(vec![Op::DeleteView { cube: "C".into(), name: "V".into() }]);
    drop_it().unwrap();
    refused(drop_it());
    refused(db.execute(vec![Op::DeleteView { cube: "Nope".into(), name: "V".into() }]));
}

/// Views go with their cube and do not come back with one of its name.
#[test]
fn views_go_with_their_cube() {
    let db = small();
    put_view(&db, mdx_view("V", "SELECT {[M].[M].[v]} ON 0 FROM [C]")).unwrap();
    db.execute(vec![Op::DeleteCube { name: "C".into() }]).unwrap();
    cube(&db, "C", &["A", "M"]);
    let m = db.model();
    assert!(m.views(m.cube("C").unwrap()).is_empty());
}

/// A private view and a public one of one name are two views, the private
/// one its user's alone.
#[test]
fn a_private_view_is_its_users() {
    let db = small();
    put_view(&db, mdx_view("V", "SELECT {[M].[M].[v]} ON 0 FROM [C]")).unwrap();
    db.execute(vec![Op::CreatePrivateView {
        user: "ann".into(),
        cube: "C".into(),
        view: mdx_view("V", "SELECT {[M].[M].[w]} ON 0 FROM [C]"),
    }])
    .unwrap();
    let m = db.model();
    let c = m.cube("C").unwrap();
    assert!(m.private_view("ann", c, "v").unwrap().mdx("C").contains("[w]"));
    assert!(m.view(c, "v").unwrap().mdx("C").contains("[v]"));
    assert!(m.private_view("bob", c, "v").is_err());
    db.execute(vec![Op::DeleteView { cube: "C".into(), name: "V".into() }]).unwrap();
    assert!(db.model().private_view("ann", c, "V").is_ok());
}

/// Private subsets: one name for two users, each with its own elements.
#[test]
fn private_subsets_of_two_users() {
    let db = small();
    let make = |u: &str, e: &str| Op::CreatePrivateSubset {
        user: u.into(),
        dimension: "A".into(),
        hierarchy: "A".into(),
        name: "Mine".into(),
        expression: None,
        elements: vec![e.into()],
    };
    db.execute(vec![make("ann", "a"), make("bob", "b")]).unwrap();
    let of = |u: &str| db.model().private_subset(u, "A", "A", "mine").map(|s| s.elements.clone());
    assert_eq!(of("ann"), Some(vec!["a".to_string()]));
    assert_eq!(of("BOB"), Some(vec!["b".to_string()]));
    assert_eq!(of("cy"), None);
    db.execute(vec![Op::DeletePrivateSubset {
        user: "ann".into(),
        dimension: "A".into(),
        hierarchy: "A".into(),
        name: "Mine".into(),
    }])
    .unwrap();
    assert_eq!(of("ann"), None);
    assert_eq!(of("bob"), Some(vec!["b".to_string()]));
}

fn note(db: &Database, id: &str, at: &[&str], text: &str) -> Op {
    Op::SetAnnotation {
        annotation: Annotation {
            id: id.into(),
            cube: "C".into(),
            coords: ids(db, "C", at),
            text: text.into(),
            creator: "ann".into(),
            created_ms: 1,
            updated_by: None,
            updated_ms: None,
            extra: vec![],
        },
    }
}

/// Several notes of one cell, one changed and one taken away; the cell is
/// annotated until the last goes.
#[test]
fn a_cell_is_annotated_until_its_last_note_goes() {
    let db = small();
    db.execute(vec![note(&db, "1", &["a", "v"], "one"), note(&db, "2", &["a", "v"], "two")]).unwrap();
    db.execute(vec![note(&db, "1", &["a", "v"], "changed")]).unwrap();
    let at = ids(&db, "C", &["a", "v"]);
    let m = db.model();
    assert_eq!(m.annotations().len(), 2);
    assert_eq!(m.annotations().get("1").unwrap().text, "changed");
    for (id, left) in [("1", true), ("2", false)] {
        db.execute(vec![Op::DeleteAnnotation { id: id.into() }]).unwrap();
        assert_eq!(db.model().annotations().annotated("C", &at), left);
    }
}

/// A note changed to another cell marks that one and not the first.
#[test]
fn a_note_moved_to_another_cell() {
    let db = small();
    db.execute(vec![note(&db, "1", &["a", "v"], "x")]).unwrap();
    db.execute(vec![note(&db, "1", &["b", "v"], "x")]).unwrap();
    let m = db.model();
    assert!(!m.annotations().annotated("C", &ids(&db, "C", &["a", "v"])));
    assert!(m.annotations().annotated("C", &ids(&db, "C", &["b", "v"])));
}

/// Notes of a deleted element's cells are gone, and an element put back
/// under its name has none.
#[test]
fn notes_of_a_deleted_element() {
    let db = small();
    db.execute(vec![note(&db, "1", &["a", "v"], "x"), note(&db, "2", &["b", "v"], "y")]).unwrap();
    db.execute(vec![delete("A", "", "a"), add("A", "", "a", ElementType::Numeric)]).unwrap();
    let m = db.model();
    assert!(!m.annotations().annotated("C", &ids(&db, "C", &["a", "v"])));
    assert!(m.annotations().annotated("C", &ids(&db, "C", &["b", "v"])));
}
