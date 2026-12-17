//! Security as the engine gives it: levels, groups, what is left open when
//! nothing is assigned, the strongest group, capabilities, element and cell
//! rights in queries, rights by rules, members of several groups.

use saltydb_core::name_prefix;

use saltydb_core::security::{ElementFilter, Level, Principal, ADMIN, DATA_ADMIN, SECURITY_ADMIN};
use saltydb_core::Op;

use crate::*;

/// The small cube with groups G1 and G2, users u1 (G1), u2 (G2), both
/// (G1, G2) and none, and cells a = 1, b = 10, c = 100.
fn guarded() -> Db {
    let db = small();
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "C", &["b", "v"], 10.0);
    put(&db, "C", &["c", "v"], 100.0);
    let user = |n: &str| Op::CreateUser { name: n.into(), friendly_name: None, password_hash: None, enabled: true };
    let groups =
        |u: &str, g: &[&str]| Op::SetUserGroups { user: u.into(), groups: g.iter().map(|s| (*s).into()).collect() };
    db.execute(vec![
        Op::CreateGroup { name: "G1".into() },
        Op::CreateGroup { name: "G2".into() },
        user("u1"),
        user("u2"),
        user("both"),
        user("none"),
    ])
    .unwrap();
    db.execute(vec![groups("u1", &["G1"]), groups("u2", &["G2"]), groups("both", &["G1", "G2"])]).unwrap();
    db
}

fn who(db: &Database, user: &str) -> Principal {
    Principal::for_user(&db.model(), user).unwrap()
}

fn member(db: &Database, user: &str, groups: &[&str]) {
    db.execute(vec![Op::SetUserGroups { user: user.into(), groups: groups.iter().map(|s| (*s).into()).collect() }])
        .unwrap();
}

/// What a query gives a user: the members of its columns and their values.
fn as_user(db: &Database, user: &str, q: &str) -> (String, String) {
    let model = db.model();
    let p = who(db, user);
    let filter = ElementFilter::new(&model, &p);
    let query = mdx::parse_query(q).unwrap();
    let r = mdx::execute(&model, &query, MdxOptions::default(), &filter).unwrap();
    let mut names = Vec::new();
    for t in r.axes[0].tuples.iter() {
        names.push(t[0].name.to_string());
    }
    let values = r
        .cells
        .iter()
        .map(|c| match &c.value {
            _ if c.is_null => "-".into(),
            CellValue::Number(n) => n.to_string(),
            CellValue::String(s) => s.clone(),
        })
        .collect::<Vec<String>>()
        .join(" ");
    (names.join(" "), values)
}

const ALL: &str = concat!("SELECT {", name_prefix!(), "SUBSETALL([A].[A])} ON 0 FROM [C] WHERE ([M].[M].[v])");

/// The levels in their order, however they are written; anything else is none.
#[test]
fn levels_are_ordered_and_read_whatever_their_case() {
    let l = ["none", " Read ", "WRITE", "reserve", "Lock", "ADMIN"].map(Level::parse);
    assert!(l.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(Level::parse("OWNER"), Level::None);
    assert_eq!(Level::parse(""), Level::None);
    assert!(!Level::None.can_read() && Level::Read.can_read() && !Level::Read.can_write());
    assert!(Level::Reserve.can_write() && !Level::Reserve.can_lock() && Level::Lock.can_lock());
}

/// Without any security cube everyone may write cells and read dimensions;
/// processes and chores are closed.
#[test]
fn what_is_open_when_nothing_is_assigned() {
    let db = guarded();
    let m = db.model();
    let p = who(&db, "none");
    assert_eq!(p.cube_level(&m, "C"), Level::Write);
    assert_eq!(p.dimension_level(&m, "A"), Level::Write);
    assert_eq!(p.process_level(&m, "Any"), Level::None);
    assert_eq!(p.chore_level(&m, "Any"), Level::None);
}

/// With a cube security cube, a cube nothing is assigned for is closed.
#[test]
fn a_security_cube_closes_what_it_does_not_name() {
    let db = guarded();
    cube(&db, "D", &["A", "M"]);
    cube(&db, "}CubeSecurity", &["}Cubes", "}Groups"]);
    put_s(&db, "}CubeSecurity", &["C", "G1"], "READ");
    let m = db.model();
    assert_eq!(who(&db, "u1").cube_level(&m, "C"), Level::Read);
    assert_eq!(who(&db, "u1").cube_level(&m, "D"), Level::None);
    assert_eq!(who(&db, "u2").cube_level(&m, "C"), Level::None);
    assert_eq!(who(&db, "none").cube_level(&m, "C"), Level::None);
}

/// Of several groups the strongest right counts.
#[test]
fn the_strongest_group_counts() {
    let db = guarded();
    cube(&db, "}CubeSecurity", &["}Cubes", "}Groups"]);
    put_s(&db, "}CubeSecurity", &["C", "G1"], "READ");
    put_s(&db, "}CubeSecurity", &["C", "G2"], "WRITE");
    assert_eq!(who(&db, "both").cube_level(&db.model(), "C"), Level::Write);
    put_s(&db, "}CubeSecurity", &["C", "G1"], "ADMIN");
    assert_eq!(who(&db, "both").cube_level(&db.model(), "C"), Level::Admin);
}

/// `NONE` in one group does not take what another gives.
#[test]
fn none_takes_nothing_another_group_gives() {
    let db = guarded();
    cube(&db, "}CubeSecurity", &["}Cubes", "}Groups"]);
    put_s(&db, "}CubeSecurity", &["C", "G1"], "NONE");
    put_s(&db, "}CubeSecurity", &["C", "G2"], "READ");
    assert_eq!(who(&db, "both").cube_level(&db.model(), "C"), Level::Read);
}

/// The administrators' group makes an administrator whatever is assigned;
/// the other built-in groups give their own rights only.
#[test]
fn the_built_in_groups() {
    let db = guarded();
    for (g, model, security) in [(ADMIN, true, true), (DATA_ADMIN, true, false), (SECURITY_ADMIN, false, true)] {
        member(&db, "none", &[g]);
        let p = who(&db, "none");
        assert_eq!((p.can_change_model(), p.can_manage_security()), (model, security), "{g}");
        assert_eq!(p.admin, g == ADMIN);
    }
}

/// A user without groups in the model is no principal; one found by other
/// case is the same.
#[test]
fn a_user_is_found_whatever_the_case() {
    let db = guarded();
    let m = db.model();
    assert!(Principal::for_user(&m, "nobody").is_none());
    assert_eq!(Principal::for_user(&m, "U1").unwrap().user, "u1");
    assert!(who(&db, "none").groups.is_empty());
}

/// Replacing a user's groups takes the old ones; a group that is not there
/// is refused and changes nothing.
#[test]
fn groups_are_replaced_as_a_whole() {
    let db = guarded();
    member(&db, "both", &["G2"]);
    assert_eq!(who(&db, "both").groups, ["G2"]);
    refused(db.execute(vec![Op::SetUserGroups { user: "both".into(), groups: vec!["G1".into(), "Nope".into()] }]));
    assert_eq!(who(&db, "both").groups, ["G2"]);
}

/// A deleted group takes its rights with it; a new one of its name has none.
#[test]
fn a_deleted_group_takes_its_rights() {
    let db = guarded();
    cube(&db, "}CubeSecurity", &["}Cubes", "}Groups"]);
    put_s(&db, "}CubeSecurity", &["C", "G1"], "WRITE");
    db.execute(vec![Op::DeleteGroup { name: "G1".into() }]).unwrap();
    assert!(who(&db, "u1").groups.is_empty());
    db.execute(vec![Op::CreateGroup { name: "G1".into() }]).unwrap();
    member(&db, "u1", &["G1"]);
    assert_eq!(who(&db, "u1").cube_level(&db.model(), "C"), Level::None);
}

/// A cube made again under its name has none of the old one's rights.
#[test]
fn a_cube_made_again_has_no_rights() {
    let db = guarded();
    cube(&db, "}CubeSecurity", &["}Cubes", "}Groups"]);
    put_s(&db, "}CubeSecurity", &["C", "G1"], "WRITE");
    db.execute(vec![Op::DeleteCube { name: "C".into() }]).unwrap();
    cube(&db, "C", &["A", "M"]);
    assert_eq!(who(&db, "u1").cube_level(&db.model(), "C"), Level::None);
}

/// Users and groups that are taken, or are not there, are refused.
#[test]
fn users_and_groups_are_unique_and_must_exist() {
    let db = guarded();
    refused(db.execute(vec![Op::CreateGroup { name: "g1".into() }]));
    refused(db.execute(vec![Op::CreateUser {
        name: "U1".into(),
        friendly_name: None,
        password_hash: None,
        enabled: true,
    }]));
    refused(db.execute(vec![Op::DeleteGroup { name: "Nope".into() }]));
    refused(db.execute(vec![Op::DeleteUser { name: "Nope".into() }]));
}

/// Elements a user may not read are no members for them; totals of them
/// are still the whole totals.
#[test]
fn element_rights_hide_members_not_amounts() {
    let db = guarded();
    cube(&db, "}ElementSecurity_A", &["A", "}Groups"]);
    for e in ["Tot", "a", "c"] {
        put_s(&db, "}ElementSecurity_A", &[e, "G1"], "READ");
    }
    // 1 + 10 - 100
    assert_eq!(as_user(&db, "u1", ALL), ("Tot a c".into(), "-89 1 100".into()));
    // Without any member to stand at, a query has no meaning.
    let model = db.model();
    let p = who(&db, "none");
    let filter = ElementFilter::new(&model, &p);
    let query = mdx::parse_query(ALL).unwrap();
    assert!(mdx::execute(&model, &query, MdxOptions::default(), &filter).is_err());
}

/// Two groups' elements are put together for a member of both.
#[test]
fn a_member_of_two_groups_sees_the_elements_of_both() {
    let db = guarded();
    cube(&db, "}ElementSecurity_A", &["A", "}Groups"]);
    put_s(&db, "}ElementSecurity_A", &["a", "G1"], "READ");
    put_s(&db, "}ElementSecurity_A", &["b", "G2"], "WRITE");
    assert_eq!(as_user(&db, "both", ALL).0, "a b");
    let m = db.model();
    let d = m.dimension("A").unwrap();
    let p = who(&db, "both");
    assert_eq!(p.element_level(&m, "A", d.lookup("A", "a").unwrap()), Level::Read);
    assert!(p.element_allows(&m, "A", d.lookup("A", "b").unwrap(), Level::Write));
    assert!(!p.element_allows(&m, "A", d.lookup("A", "c").unwrap(), Level::Read));
}

/// Element rights given by a rule: every element whose name is b or later.
#[test]
fn element_rights_by_a_rule() {
    let db = guarded();
    cube(&db, "}ElementSecurity_A", &["A", "}Groups"]);
    rules(&db, "}ElementSecurity_A", "['G1'] = S: IF(!A @>= 'b' & !A @<> 'Tot', 'READ', 'NONE');");
    assert_eq!(as_user(&db, "u1", ALL).0, "b c");
    put_s(&db, "}ElementSecurity_A", &["a", "G2"], "READ");
    assert_eq!(as_user(&db, "u2", ALL).0, "a");
    assert_eq!(as_user(&db, "both", ALL).0, "a b c");
}

/// Set functions of a user count and order only what the user may see.
#[test]
fn set_functions_see_visible_members_only() {
    let db = guarded();
    cube(&db, "}ElementSecurity_A", &["A", "}Groups"]);
    for e in ["a", "c", "Tot"] {
        put_s(&db, "}ElementSecurity_A", &[e, "G1"], "READ");
    }
    let q = "WITH MEMBER [M].[M].[n] AS COUNT({[A].[A].[Tot].Children}) SELECT {[M].[M].[n]} ON 0 FROM [C] WHERE ([A].[A].[a])";
    assert_eq!(as_user(&db, "u1", q).1, "2");
    let q = "SELECT {HEAD({[A].[A].[Tot].Children},2)} ON 0 FROM [C] WHERE ([M].[M].[v])";
    assert_eq!(as_user(&db, "u1", q).0, "a c");
}

/// Cell rights over some of the cube's dimensions hold for every element of
/// the others.
#[test]
fn cell_rights_over_one_dimension() {
    let db = guarded();
    cube(&db, "}CellSecurity_C", &["M", "}Groups"]);
    put_s(&db, "}CellSecurity_C", &["w", "G1"], "READ");
    let m = db.model();
    let c = m.cube("C").unwrap();
    for a in ["a", "b", "Tot"] {
        assert_eq!(who(&db, "u1").cell_level(&m, c, &ids(&db, "C", &[a, "w"])), Some(Level::Read));
    }
}

/// Features are granted until a group denies them; a grant in another group
/// opens them again; administrators are never denied.
#[test]
fn capabilities_are_denied_and_granted_by_group() {
    let db = guarded();
    let m = db.model();
    let feature = saltydb_core::security::FEATURE_NAMES[0];
    assert!(who(&db, "u1").capability(&m, feature));
    put_s(&db, "}Capabilities", &[feature, "EXECUTE", "G1"], "DENY");
    let m = db.model();
    assert!(!who(&db, "u1").capability(&m, feature));
    assert!(who(&db, "u2").capability(&m, feature));
    assert!(!who(&db, "both").capability(&m, feature));
    put_s(&db, "}Capabilities", &[feature, "EXECUTE", "G2"], "GRANT");
    assert!(who(&db, "both").capability(&db.model(), feature));
    member(&db, "u1", &["G1", ADMIN]);
    assert!(who(&db, "u1").capability(&db.model(), feature));
}

/// The cubes that hold the security model are closed to users who do not
/// manage security, whatever is assigned for them.
#[test]
fn security_cubes_are_closed_to_users() {
    let db = guarded();
    cube(&db, "}CubeSecurity", &["}Cubes", "}Groups"]);
    let m = db.model();
    for c in ["}CubeSecurity", "}ClientGroups", "}clientgroups"] {
        assert_eq!(who(&db, "u1").cube_level(&m, c), Level::None, "{c}");
    }
    member(&db, "u2", &[SECURITY_ADMIN]);
    assert!(who(&db, "u2").cube_level(&db.model(), "}ClientGroups").can_read());
}

/// Reservations: overlapping ones are refused unless forced, and one within
/// an address is released with it.
#[test]
fn reservations_overlap_and_are_forced() {
    let db = guarded();
    let reserve = |user: &str, at: &[&str], force| {
        db.execute(vec![Op::ReserveData {
            cube: "C".into(),
            user: user.into(),
            address: at.iter().map(|s| (*s).to_string()).collect(),
            force,
            time: 1,
        }])
    };
    reserve("u1", &["Tot", "v"], false).unwrap();
    refused(reserve("u2", &["a", "v"], false));
    reserve("u2", &["a", "w"], false).unwrap();
    reserve("u2", &["a", "v"], true).unwrap();
    let m = db.model();
    let mut held: Vec<_> = m.reservations("C").map(|r| format!("{}:{}", r.user, r.address.join("."))).collect();
    held.sort();
    assert_eq!(held, ["u2:a.v", "u2:a.w"]);
    db.execute(vec![Op::ReleaseData {
        cube: "C".into(),
        user: "u2".into(),
        address: vec![String::new(), String::new()],
        all: true,
    }])
    .unwrap();
    assert_eq!(db.model().reservations("C").count(), 0);
}
