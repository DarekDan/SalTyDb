//! Picklists from element attributes and the }PickList_<cube> control cube.

use saltydb_core::config::SyncMode;
use saltydb_core::mdx::{self, AllowAll, MdxOptions};
use saltydb_core::{AttrValue, AttributeKind, CellWrite, Database, DatabaseConfig, ElementType, Op};

fn add(dim: &str, name: &str, t: ElementType) -> Op {
    Op::AddElement { dimension: dim.into(), hierarchy: String::new(), name: name.into(), element_type: t }
}

#[test]
fn picklists_from_attributes_and_control_cube() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Pick", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "R".into() }, Op::CreateDimension { name: "M".into() }];
    for r in ["A", "B"] {
        ops.push(add("R", r, ElementType::Numeric));
    }
    for m in ["Status", "Owner", "Region", "Plain"] {
        ops.push(add("M", m, ElementType::String));
    }
    ops.push(Op::CreateSubset {
        dimension: "R".into(),
        hierarchy: String::new(),
        name: "OnlyB".into(),
        expression: Some("{[R].[R].[B]}".into()),
        elements: vec![],
    });
    ops.push(Op::AddAttribute { dimension: "M".into(), name: "Picklist".into(), kind: AttributeKind::String });
    ops.push(Op::CreateCube { name: "C".into(), dimensions: vec!["R".into(), "M".into()] });
    for (m, def) in [("Status", "static:Open:Closed:On Hold"), ("Owner", "dimension:R"), ("Region", "subset:R:OnlyB")] {
        ops.push(Op::SetAttribute {
            dimension: "M".into(),
            hierarchy: String::new(),
            element: m.into(),
            attribute: "Picklist".into(),
            value: Some(AttrValue::Text(def.into())),
        });
    }
    db.execute(ops).unwrap();
    let run = |db: &Database| {
        let model = db.model();
        let q = mdx::parse_query("SELECT {[M].[M].Members} ON 0, {[R].[R].[A]} ON 1 FROM [C]").unwrap();
        mdx::execute(&model, &q, MdxOptions::default(), &AllowAll)
            .unwrap()
            .cells
            .into_iter()
            .map(|c| c.picklist.map(|p| *p))
            .collect::<Vec<_>>()
    };
    let s = |v: &[&str]| Some(v.iter().map(|x| x.to_string()).collect::<Vec<_>>());
    assert_eq!(run(&db), vec![s(&["Open", "Closed", "On Hold"]), s(&["A", "B"]), s(&["B"]), None]);

    // The control cube takes precedence for the cells it defines.
    db.execute(vec![
        Op::CreateDimension { name: "}PickList".into() },
        add("}PickList", "Value", ElementType::String),
        Op::CreateCube { name: "}PickList_C".into(), dimensions: vec!["R".into(), "M".into(), "}PickList".into()] },
    ])
    .unwrap();
    let model = db.model();
    let pc = model.cube("}PickList_C").unwrap();
    let coords = model.resolve(pc, &["A".into(), "Plain".into(), "Value".into()]).unwrap();
    db.execute(vec![Op::WriteCells {
        cube: "}PickList_C".into(),
        cells: vec![CellWrite { coords, value: "static|x|y".into() }],
    }])
    .unwrap();
    assert_eq!(run(&db)[3], s(&["x", "y"]));
    assert_eq!(run(&db)[0], s(&["Open", "Closed", "On Hold"]));
}

/// A cell put together from a result's columns is 80 bytes (a response
/// that reads cells one by one makes as many of them): the value, the
/// coordinates, the format, a pointer for the picklist few cells have, the
/// flags.
#[test]
fn a_result_cell_stays_small() {
    assert!(
        std::mem::size_of::<saltydb_core::mdx::CellResult>() <= 80,
        "{} bytes",
        std::mem::size_of::<saltydb_core::mdx::CellResult>()
    );
    assert!(std::mem::size_of::<saltydb_core::CellValue>() <= 24);
}

/// Hides the element `B` of the dimension `R`.
struct HideB(saltydb_core::ElementId);

impl mdx::MemberFilter for HideB {
    fn visible(&self, dimension: &str, _hierarchy: &str, element: saltydb_core::ElementId) -> bool {
        !(dimension == "R" && element == self.0)
    }
}

/// A picklist naming a dimension or a subset (static or dynamic) offers the
/// elements the asking user may read, not every element (architecture A11).
#[test]
fn a_picklist_of_elements_offers_those_the_user_may_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("Pick", dir.path());
    c.storage.sync_mode = SyncMode::Never;
    let db = Database::open(c).unwrap();
    let mut ops = vec![Op::CreateDimension { name: "R".into() }, Op::CreateDimension { name: "M".into() }];
    for r in ["A", "B", "C"] {
        ops.push(add("R", r, ElementType::Numeric));
    }
    for m in ["Owner", "Listed", "Queried"] {
        ops.push(add("M", m, ElementType::String));
    }
    ops.push(Op::CreateSubset {
        dimension: "R".into(),
        hierarchy: String::new(),
        name: "AB".into(),
        expression: None,
        elements: vec!["A".into(), "B".into()],
    });
    ops.push(Op::CreateSubset {
        dimension: "R".into(),
        hierarchy: String::new(),
        name: "BC".into(),
        expression: Some("{[R].[R].[B], [R].[R].[C]}".into()),
        elements: vec![],
    });
    ops.push(Op::AddAttribute { dimension: "M".into(), name: "Picklist".into(), kind: AttributeKind::String });
    ops.push(Op::CreateCube { name: "C".into(), dimensions: vec!["R".into(), "M".into()] });
    for (m, def) in [("Owner", "dimension:R"), ("Listed", "subset:R:AB"), ("Queried", "subset:R:BC")] {
        ops.push(Op::SetAttribute {
            dimension: "M".into(),
            hierarchy: String::new(),
            element: m.into(),
            attribute: "Picklist".into(),
            value: Some(AttrValue::Text(def.into())),
        });
    }
    db.execute(ops).unwrap();
    let model = db.model();
    let b = model.dimension("R").unwrap().lookup("R", "B").unwrap();
    let q = mdx::parse_query("SELECT {[M].[M].Members} ON 0, {[R].[R].[A]} ON 1 FROM [C]").unwrap();
    let lists = |filter: &dyn mdx::MemberFilter| {
        mdx::execute(&model, &q, MdxOptions::default(), filter)
            .unwrap()
            .cells
            .into_iter()
            .map(|c| c.picklist.map(|p| p.join(",")).unwrap_or_default())
            .collect::<Vec<_>>()
    };
    assert_eq!(lists(&AllowAll), ["A,B,C", "A,B", "B,C"]);
    assert_eq!(lists(&HideB(b)), ["A,C", "A", "C"]);
}
