//! Recovery: every kind of object and change from the log, from a
//! checkpoint, and from a checkpoint with a log after it; logs cut short;
//! repeated reopening.

use saltydb_core::name_prefix;

use saltydb_core::view::{NativeView, SubsetRef, View, ViewAxis, ViewExtract, ViewKind, ViewTitle};
use saltydb_core::{AttrValue, AttributeKind, Op};

use crate::*;

/// Runs a check after the log alone, after a checkpoint, and after a
/// checkpoint with more log behind it.
fn each_way(build: impl Fn(&Db), check: impl Fn(&Db, &str)) {
    let db = small();
    build(&db);
    check(&db, "before");
    let db = db.reopen();
    check(&db, "from the log");
    db.checkpoint().unwrap();
    let db = db.reopen();
    check(&db, "from a checkpoint");
    put(&db, "C", &["c", "w"], 77.0);
    let db = db.reopen();
    check(&db, "from a checkpoint and a log");
    assert_eq!(num(&db, "C", &["c", "w"]), 77.0);
}

/// Cells of every kind, removals among them.
#[test]
fn cells_and_removals() {
    each_way(
        |db| {
            put(db, "C", &["a", "v"], 1.25);
            put(db, "C", &["b", "v"], 2.0);
            put(db, "C", &["b", "v"], 0.0);
            put_s(db, "C", &["a", "s"], "x");
            put_s(db, "C", &["a", "s"], "");
            put_s(db, "C", &["Tot", "s"], "total");
        },
        |db, how| {
            assert_eq!(num(db, "C", &["Tot", "v"]), 1.25, "{how}");
            assert_eq!(text(db, "C", &["a", "s"]), "", "{how}");
            assert_eq!(text(db, "C", &["Tot", "s"]), "total", "{how}");
        },
    );
}

/// Elements deleted and put back: the new ones have no old cells.
#[test]
fn elements_deleted_and_put_back() {
    each_way(
        |db| {
            put(db, "C", &["a", "v"], 5.0);
            db.execute(vec![delete("A", "", "a")]).unwrap();
            db.execute(vec![add("A", "", "a", ElementType::Numeric), edge("A", "", "Tot", "a", 2.0)]).unwrap();
            put(db, "C", &["a", "v"], 3.0);
        },
        |db, how| assert_eq!(num(db, "C", &["Tot", "v"]), 6.0, "{how}"),
    );
}

/// Weights changed, edges taken out, the order of elements.
#[test]
fn structure_changes() {
    each_way(
        |db| {
            put(db, "C", &["a", "v"], 1.0);
            put(db, "C", &["b", "v"], 10.0);
            put(db, "C", &["c", "v"], 100.0);
            db.execute(vec![
                Op::UpdateEdge {
                    dimension: "A".into(),
                    hierarchy: "A".into(),
                    parent: "Tot".into(),
                    child: "c".into(),
                    weight: 0.5,
                },
                Op::DeleteEdge {
                    dimension: "A".into(),
                    hierarchy: "A".into(),
                    parent: "Tot".into(),
                    child: "b".into(),
                },
                Op::ReorderElements { dimension: "A".into(), hierarchy: "A".into(), names: vec!["c".into()] },
            ])
            .unwrap();
        },
        |db, how| {
            // 1 + 100 x 0.5
            assert_eq!(num(db, "C", &["Tot", "v"]), 51.0, "{how}");
            assert_eq!(
                axis(db, concat!("SELECT {", name_prefix!(), "SUBSETALL([A].[A])} ON 0 FROM [C]"), 0),
                "c Tot a b",
                "{how}"
            );
        },
    );
}

/// A second hierarchy, with an element of its own and a level name.
#[test]
fn hierarchies_and_their_properties() {
    each_way(
        |db| {
            hierarchy(db, "A", "Alt", "X:C a own", "X>a*3 X>own");
            put(db, "C", &["a", "v"], 2.0);
            put(db, "C", &["Alt::own", "v"], 1.0);
            db.execute(vec![Op::SetHierarchyProperties {
                dimension: "A".into(),
                hierarchy: "A".into(),
                level_names: vec!["Top".into()],
                default_member: "b".into(),
            }])
            .unwrap();
        },
        |db, how| {
            assert_eq!(num(db, "C", &["Alt::X", "v"]), 7.0, "{how}");
            assert_eq!(axis(db, "SELECT {[A].[A].[Top].Members} ON 0 FROM [C]", 0), "Tot", "{how}");
        },
    );
}

/// Attributes of every type, one of them cleared again.
#[test]
fn attributes_and_aliases() {
    let set = |e: &str, a: &str, v: Option<AttrValue>| Op::SetAttribute {
        dimension: "A".into(),
        hierarchy: String::new(),
        element: e.into(),
        attribute: a.into(),
        value: v,
    };
    each_way(
        move |db| {
            db.execute(vec![
                Op::AddAttribute { dimension: "A".into(), name: "Col".into(), kind: AttributeKind::String },
                Op::AddAttribute { dimension: "A".into(), name: "Num".into(), kind: AttributeKind::Numeric },
                Op::AddAttribute { dimension: "A".into(), name: "Ali".into(), kind: AttributeKind::Alias },
                set("a", "Col", Some(AttrValue::Text("red".into()))),
                set("b", "Col", Some(AttrValue::Text("blue".into()))),
                set("b", "Col", None),
                set("Tot", "Num", Some(AttrValue::Number(-2.5))),
                set("c", "Ali", Some(AttrValue::Text("Third".into()))),
            ])
            .unwrap();
            put(db, "C", &["Third", "v"], 4.0);
        },
        |db, how| {
            let m = db.model();
            let d = m.dimension("A").unwrap();
            let get = |e: &str, a: &str| d.attribute_value(a, d.lookup("A", e).unwrap()).cloned();
            assert_eq!(get("a", "Col"), Some(AttrValue::Text("red".into())), "{how}");
            assert_eq!(get("b", "Col"), None, "{how}");
            assert_eq!(get("Tot", "Num"), Some(AttrValue::Number(-2.5)), "{how}");
            assert_eq!(num(db, "C", &["third", "v"]), 4.0, "{how}");
        },
    );
}

/// Static and dynamic subsets, one deleted.
#[test]
fn subsets() {
    let make = |n: &str, x: Option<&str>, e: &[&str]| Op::CreateSubset {
        dimension: "A".into(),
        hierarchy: "A".into(),
        name: n.into(),
        expression: x.map(String::from),
        elements: e.iter().map(|s| (*s).to_string()).collect(),
    };
    each_way(
        move |db| {
            db.execute(vec![
                make("St", None, &["c", "a"]),
                make("Dy", Some("{[A].[A].[Tot].Children}"), &[]),
                make("Gone", None, &["a"]),
                Op::DeleteSubset { dimension: "A".into(), hierarchy: "A".into(), name: "Gone".into() },
            ])
            .unwrap();
        },
        |db, how| {
            let m = db.model();
            let h = m.dimension("A").unwrap().hierarchy("A").unwrap().clone();
            let names: Vec<_> = h.subsets().map(|s| s.name.clone()).collect();
            assert_eq!(names.len(), 2, "{how}");
            assert_eq!(
                axis(db, concat!("SELECT {", name_prefix!(), "SUBSETTOSET([A].[A],\"St\")} ON 0 FROM [C]"), 0),
                "c a",
                "{how}"
            );
            assert_eq!(
                axis(db, concat!("SELECT {", name_prefix!(), "SUBSETTOSET([A].[A],\"Dy\")} ON 0 FROM [C]"), 0),
                "a b c",
                "{how}"
            );
        },
    );
}

/// Views of both kinds with their settings.
#[test]
fn views_and_their_settings() {
    let ax = |d: &str, s: SubsetRef| ViewAxis { dimension: d.into(), hierarchy: d.into(), subset: s };
    each_way(
        move |db| {
            let native = NativeView {
                columns: vec![ax("M", SubsetRef::Elements(vec!["v".into(), "w".into()]))],
                rows: vec![],
                titles: vec![ViewTitle {
                    axis: ax("A", SubsetRef::Expression("{[A].[A].[Tot].Children}".into())),
                    selected: Some("b".into()),
                }],
                suppress_empty_columns: true,
                suppress_empty_rows: false,
                format_string: "0.0".into(),
                extract: ViewExtract {
                    skip_zeroes: false,
                    skip_calcs: false,
                    skip_rule_values: true,
                    skip_consolidated_strings: true,
                },
            };
            db.execute(vec![
                Op::CreateView { cube: "C".into(), view: View { name: "N".into(), kind: ViewKind::Native(native) } },
                Op::CreateView {
                    cube: "C".into(),
                    view: View {
                        name: "Q".into(),
                        kind: ViewKind::Mdx { mdx: "SELECT {[M].[M].[v]} ON 0 FROM [C]".into() },
                    },
                },
            ])
            .unwrap();
        },
        |db, how| {
            let m = db.model();
            let c = m.cube("C").unwrap();
            assert_eq!(m.views(c).len(), 2, "{how}");
            let v = m.view(c, "n").unwrap();
            let ViewKind::Native(n) = &v.kind else { panic!("{how}") };
            assert!(n.suppress_empty_columns && !n.suppress_empty_rows, "{how}");
            assert_eq!(n.titles[0].selected.as_deref(), Some("b"), "{how}");
            assert_eq!(n.format_string, "0.0", "{how}");
            let x = &n.extract;
            assert!(!x.skip_zeroes && !x.skip_calcs && x.skip_rule_values && x.skip_consolidated_strings, "{how}");
        },
    );
}

/// A process and a chore with everything they hold; the process replaced.
#[test]
fn processes_and_chores() {
    each_way(
        |db| {
            let mut p = Process::new("Loader");
            p.prolog = "x = 1;".into();
            db.execute(vec![Op::SetProcess { process: p.clone() }]).unwrap();
            p.epilog = "# a comment\r\ny = 'ü';".into();
            p.parameters.push(ti::Parameter {
                name: "pN".into(),
                prompt: "how many".into(),
                value: ti::ParamValue::Number(2.5),
                kind: ti::VarKind::Numeric,
            });
            db.execute(vec![Op::SetProcess { process: p }]).unwrap();
            let mut chore = ti::Chore::new("Nightly", 1_700_000_000_000);
            chore.frequency_secs = 86_400;
            chore.active = false;
            chore.multiple_commit = true;
            chore.tasks.push(ti::ChoreTask {
                process: "Loader".into(),
                parameters: vec![("pN".into(), ti::ParamValue::Number(9.0))],
            });
            db.execute(vec![Op::SetChore { chore }]).unwrap();
        },
        |db, how| {
            let m = db.model();
            let p = m.process("loader").unwrap();
            assert_eq!((p.prolog.as_str(), p.epilog.as_str()), ("x = 1;", "# a comment\r\ny = 'ü';"), "{how}");
            assert_eq!(p.parameters[0].value, ti::ParamValue::Number(2.5), "{how}");
            let c = m.chore("NIGHTLY").unwrap();
            assert_eq!((c.frequency_secs, c.multiple_commit, c.tasks.len()), (86_400, true, 1), "{how}");
            assert_eq!(c.tasks[0].parameters[0].1, ti::ParamValue::Number(9.0), "{how}");
        },
    );
}

/// Rules, of two cubes that read each other's cells, and rules taken away.
#[test]
fn rules_set_and_taken_away() {
    each_way(
        |db| {
            cube(db, "D", &["A", "M"]);
            put(db, "D", &["a", "v"], 4.0);
            rules(db, "C", "['a','w'] = N: DB('D', !A, 'v') * 10;");
            rules(db, "D", "['w'] = N: 5;");
            db.execute(vec![Op::SetRules { cube: "D".into(), rules: None }]).unwrap();
        },
        |db, how| {
            assert_eq!(num(db, "C", &["a", "w"]), 40.0, "{how}");
            assert_eq!(num(db, "D", &["a", "w"]), 0.0, "{how}");
        },
    );
}

/// Rules that do not compile stay stored, inactive and as they were written.
#[test]
fn rules_that_do_not_compile() {
    let bad = "['v'] = N: NOPE(1);";
    each_way(
        |db| {
            put(db, "C", &["a", "v"], 2.0);
            db.execute(vec![Op::SetRules { cube: "C".into(), rules: Some(bad.into()) }]).unwrap();
        },
        |db, how| {
            let m = db.model();
            let errors = saltydb_core::rules::check(bad, &m, m.cube("C").unwrap());
            assert_eq!(errors.len(), 1, "{how}");
            assert_eq!(num(db, "C", &["a", "v"]), 2.0, "{how}");
        },
    );
}

/// Users, groups and memberships, one of each taken away again.
#[test]
fn users_and_groups() {
    let user = |n: &str, enabled| Op::CreateUser {
        name: n.into(),
        friendly_name: Some(format!("The {n}")),
        password_hash: Some(format!("hash-{n}")),
        enabled,
    };
    each_way(
        move |db| {
            db.execute(vec![
                Op::CreateGroup { name: "G1".into() },
                Op::CreateGroup { name: "G2".into() },
                user("u1", true),
                user("u2", false),
                user("u3", true),
                Op::SetUserGroups { user: "u1".into(), groups: vec!["G1".into(), "G2".into()] },
            ])
            .unwrap();
            db.execute(vec![
                Op::UpdateUser {
                    name: "u1".into(),
                    friendly_name: Some("Changed".into()),
                    password_hash: None,
                    enabled: None,
                    earlier_kept: 0,
                },
                Op::DeleteUser { name: "u3".into() },
                Op::DeleteGroup { name: "G2".into() },
            ])
            .unwrap();
        },
        |db, how| {
            let m = db.model();
            let u = m.user("U1").unwrap();
            assert_eq!(u.friendly_name.as_str(), "Changed", "{how}");
            assert_eq!(u.password_hash.as_deref(), Some("hash-u1"), "{how}");
            assert!(!m.user("u2").unwrap().enabled && m.user("u3").is_none(), "{how}");
            let p = saltydb_core::security::Principal::for_user(&m, "u1").unwrap();
            assert_eq!(p.groups, ["G1"], "{how}");
        },
    );
}

/// What the account rules keep of a user (Security.PasswordHistory,
/// PasswordMaxAgeDays, MaxInactiveDays): the earlier passwords as many as
/// asked for, newest first, when the password was set, and the last use
/// (a sign-in, being enabled again; not being disabled).
#[test]
fn password_records() {
    let user = |n: &str, hash: Option<&str>| Op::CreateUser {
        name: n.into(),
        friendly_name: None,
        password_hash: hash.map(String::from),
        enabled: true,
    };
    let set = |n: &str, hash: Option<&str>, enabled: Option<bool>, kept: u32| Op::UpdateUser {
        name: n.into(),
        friendly_name: None,
        password_hash: hash.map(String::from),
        enabled,
        earlier_kept: kept,
    };
    let pause = || std::thread::sleep(std::time::Duration::from_millis(20));
    each_way(
        move |db| {
            db.execute(vec![user("u1", Some("h1")), user("u2", None), user("u3", Some("h1"))]).unwrap();
            db.execute(vec![user("u4", Some("h1")), user("u5", Some("h1")), user("u6", Some("h1"))]).unwrap();
            pause();
            for h in ["h2", "h3", "h4"] {
                db.execute(vec![set("u1", Some(h), None, 2)]).unwrap();
            }
            db.execute(vec![set("u3", Some("h2"), None, 2), set("u3", Some("h3"), None, 0)]).unwrap();
            db.execute(vec![set("u4", None, Some(false), 0)]).unwrap();
            db.execute(vec![set("u4", None, Some(true), 0)]).unwrap();
            db.execute(vec![Op::UserSignedIn { name: "u5".into() }]).unwrap();
            db.execute(vec![set("u6", None, Some(false), 0)]).unwrap();
            assert!(db.execute(vec![Op::UserSignedIn { name: "nobody".into() }]).is_err());
        },
        |db, how| {
            let m = db.model();
            let u1 = m.user("u1").unwrap();
            assert_eq!(u1.password_hash.as_deref(), Some("h4"), "{how}");
            assert_eq!(u1.earlier_passwords, ["h3", "h2"], "{how}");
            assert!(
                u1.password_set_ms.is_some_and(|t| t > 0) && u1.last_active_ms >= u1.password_set_ms.unwrap(),
                "{how}"
            );
            assert!(
                m.user("u2").unwrap().password_set_ms.is_none() && m.user("u2").unwrap().last_active_ms > 0,
                "{how}"
            );
            assert!(m.user("u3").unwrap().earlier_passwords.is_empty(), "{how}");
            // (Set again after the pause: later than one never set again.)
            assert!(u1.password_set_ms > m.user("u6").unwrap().password_set_ms, "{how}");
            let used_later = |n: &str| {
                let u = m.user(n).unwrap();
                u.last_active_ms > u.password_set_ms.unwrap()
            };
            assert!(used_later("u4") && used_later("u5") && !used_later("u6"), "{how}");
            assert!(m.user("u1").unwrap().had_password("h2", 2, |h, p| h == p), "{how}");
            assert!(!m.user("u1").unwrap().had_password("h2", 1, |h, p| h == p), "{how}");
            assert!(m.user("u1").unwrap().had_password("h4", 0, |h, p| h == p), "{how}");
        },
    );
}

/// Holds of a user on a cube.
#[test]
fn spreading_holds() {
    use saltydb_core::spread::{HoldAction, HoldChange};
    each_way(
        |db| {
            let cells = vec![ids(db, "C", &["Tot", "v"])];
            db.execute(vec![Op::SetHolds {
                user: "ann".into(),
                cube: "C".into(),
                change: HoldChange { action: HoldAction::Hold, cells },
            }])
            .unwrap();
        },
        |db, how| {
            let m = db.model();
            // The three leaves under Tot.
            assert_eq!(m.holds("ANN", "C").unwrap().leaves.len(), 3, "{how}");
            assert!(m.holds("bob", "C").is_none(), "{how}");
        },
    );
}

/// A cube deleted and another made under its name.
#[test]
fn a_cube_made_again() {
    each_way(
        |db| {
            cube(db, "D", &["A", "M"]);
            put(db, "D", &["a", "v"], 1.0);
            db.execute(vec![Op::DeleteCube { name: "D".into() }]).unwrap();
            cube(db, "D", &["M", "A"]);
            put(db, "D", &["v", "b"], 2.0);
        },
        |db, how| {
            assert_eq!(num(db, "D", &["v", "Tot"]), 2.0, "{how}");
            assert_eq!(db.model().cube("D").unwrap().stored_cells(), (1, 0), "{how}");
        },
    );
}

/// A cube cleared with writes on both sides of it.
#[test]
fn a_clear_between_writes() {
    each_way(
        |db| {
            put(db, "C", &["a", "v"], 1.0);
            db.execute(vec![Op::ClearCube { cube: "C".into() }]).unwrap();
            put(db, "C", &["b", "v"], 2.0);
        },
        |db, how| assert_eq!(num(db, "C", &["Tot", "v"]), 2.0, "{how}"),
    );
}

/// Object attributes (of cubes and dimensions) and their removal.
#[test]
fn cube_and_dimension_attributes() {
    each_way(
        |db| {
            db.execute(vec![
                Op::AddObjectAttribute { cubes: true, name: "Owner".into(), kind: AttributeKind::String },
                Op::AddObjectAttribute { cubes: false, name: "Kind".into(), kind: AttributeKind::Numeric },
            ])
            .unwrap();
            put_s(db, "}CubeAttributes", &["C", "Owner"], "ann");
            put(db, "}DimensionAttributes", &["A", "Kind"], 3.0);
        },
        |db, how| {
            assert_eq!(text(db, "}CubeAttributes", &["C", "Owner"]), "ann", "{how}");
            assert_eq!(num(db, "}DimensionAttributes", &["A", "Kind"]), 3.0, "{how}");
        },
    );
}

/// Opening and closing without a change adds nothing that shows.
#[test]
fn reopening_ten_times_changes_nothing() {
    let mut db = small();
    put(&db, "C", &["a", "v"], 1.0);
    for i in 0..10 {
        db = db.reopen();
        if i % 3 == 0 {
            db.checkpoint().unwrap();
        }
        assert_eq!(num(&db, "C", &["Tot", "v"]), 1.0);
    }
    put(&db, "C", &["b", "v"], 2.0);
    assert_eq!(num(&db.reopen(), "C", &["Tot", "v"]), 3.0);
}

/// Two checkpoints in a row, and one after every write.
#[test]
fn checkpoints_in_a_row() {
    let db = small();
    for i in 1..=5 {
        put(&db, "C", &["a", "v"], f64::from(i));
        db.checkpoint().unwrap();
        db.checkpoint().unwrap();
    }
    let files = std::fs::read_dir(db.dir.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("checkpoint-"))
        .count();
    assert_eq!(files, 1, "the old checkpoints are removed");
    assert_eq!(num(&db.reopen(), "C", &["a", "v"]), 5.0);
}

fn shard_log(dir: &Path) -> std::path::PathBuf {
    let mut segs: Vec<_> = std::fs::read_dir(dir.join("shards").join("0"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "sdtl") && std::fs::metadata(p).unwrap().len() > 12)
        .collect();
    segs.sort();
    segs.pop().unwrap()
}

/// The log of a shard cut at every length of its last records: what is
/// left is a prefix of the writes, never anything else.
#[test]
fn a_log_cut_anywhere_gives_a_prefix_of_the_writes() {
    let db = small();
    for i in 1..=6 {
        put(&db, "C", &["a", "v"], f64::from(i));
        put(&db, "C", &["b", "v"], f64::from(i) * 100.0);
    }
    db.shutdown().unwrap();
    let Db { dir, db } = db;
    drop(db);
    let log = shard_log(dir.path());
    let whole = std::fs::read(&log).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for cut in (whole.len() - 160..=whole.len()).step_by(7) {
        let copy = tempfile::tempdir().unwrap();
        copy_dir(dir.path(), copy.path());
        std::fs::write(shard_log(copy.path()), &whole[..cut]).unwrap();
        let db = Database::open(config(copy.path())).unwrap();
        let (a, b) = (num(&db, "C", &["a", "v"]), num(&db, "C", &["b", "v"]));
        // a was written first in each round: b is of this round or the one before.
        assert!(b == a * 100.0 || b == (a - 1.0) * 100.0, "cut at {cut}: {a} and {b}");
        seen.insert(a as i64);
        db.shutdown().unwrap();
    }
    assert!(seen.contains(&6) && seen.len() > 1, "{seen:?}");
}

fn copy_dir(from: &Path, to: &Path) {
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_dir(&e.path(), &target);
        } else {
            let _ = std::fs::copy(e.path(), target);
        }
    }
}

/// A log of another version (format 3, without the account records) is refused
/// when the database opens, not read, with an error that says so (formats
/// are not kept across versions in the beta).
#[test]
fn a_log_of_another_version_is_refused() {
    let db = small();
    put(&db, "C", &["a", "v"], 2.0);
    db.shutdown().unwrap();
    let Db { dir, db } = db;
    drop(db);
    fn as_other(dir: &Path) -> usize {
        let mut changed = 0;
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let path = e.path();
            if path.is_dir() {
                changed += as_other(&path);
            } else if path.extension().is_some_and(|x| x == "sdtl") {
                let mut bytes = std::fs::read(&path).unwrap();
                assert_eq!(bytes[8..12], 5u32.to_le_bytes());
                bytes[8] = 3;
                std::fs::write(&path, bytes).unwrap();
                changed += 1;
            }
        }
        changed
    }
    assert!(as_other(dir.path()) > 0, "a log to change");
    let refused = match Database::open(config(dir.path())) {
        Ok(_) => panic!("a log of another version was read"),
        Err(e) => e.to_string(),
    };
    assert!(refused.contains("unsupported log version 3"), "{refused}");
    assert!(refused.contains("written by another version of SalTyDB"), "{refused}");
}

/// A checkpoint of another version (format 12, without the count of a store's loose cells) is
/// refused when the database opens, not read, with an error that says so
/// rather than one of a damaged file.
#[test]
fn a_checkpoint_of_another_version_is_refused() {
    let db = small();
    put(&db, "C", &["a", "v"], 2.0);
    db.checkpoint().unwrap();
    db.shutdown().unwrap();
    let Db { dir, db } = db;
    drop(db);
    let mut changed = 0;
    for e in std::fs::read_dir(dir.path()).unwrap().flatten() {
        let path = e.path();
        if path.extension().is_some_and(|x| x == "sdcp") {
            let mut bytes = std::fs::read(&path).unwrap();
            assert_eq!(bytes[8..12], 13u32.to_le_bytes());
            bytes[8] = 12;
            std::fs::write(&path, bytes).unwrap();
            changed += 1;
        }
    }
    assert!(changed > 0, "a checkpoint to change");
    let refused = match Database::open(config(dir.path())) {
        Ok(_) => panic!("a checkpoint of another version was read"),
        Err(e) => e.to_string(),
    };
    assert!(refused.contains("unsupported image version 12"), "{refused}");
    assert!(refused.contains("written by another version of SalTyDB"), "{refused}");
    assert!(!refused.contains("from a backup"), "{refused}");
}

/// A checkpoint says how many numeric cells of a cube follow as numbers (a
/// frame of kind 11 before the first of them), so that the store they are
/// loaded into is sized once (it is told as the image is read); the cells
/// are read back.
#[test]
fn a_checkpoint_says_how_many_loose_cells_follow() {
    let db = small();
    put(&db, "C", &["a", "v"], 2.0);
    put(&db, "C", &["b", "v"], 3.0);
    put(&db, "C", &["c", "w"], 4.5);
    db.checkpoint().unwrap();
    db.shutdown().unwrap();
    let Db { dir, db } = db;
    drop(db);
    let mut images = 0;
    for e in std::fs::read_dir(dir.path()).unwrap().flatten() {
        let path = e.path();
        if path.extension().is_none_or(|x| x != "sdcp") {
            continue;
        }
        images += 1;
        let bytes = std::fs::read(&path).unwrap();
        // (A header of 12 bytes, then frames: kind, length, checksum, payload.)
        let mut at = 12usize;
        // Per cube: the cells said, and those its numbers frames hold.
        let mut said = std::collections::HashMap::<u32, u64>::new();
        let mut held = std::collections::HashMap::<u32, u64>::new();
        while at + 9 <= bytes.len() {
            let len = u32::from_le_bytes(bytes[at + 1..at + 5].try_into().unwrap()) as usize;
            let payload = &bytes[at + 9..at + 9 + len];
            match bytes[at] {
                11 => {
                    let cube = u32::from_le_bytes(payload[..4].try_into().unwrap());
                    let count = u64::from_le_bytes(payload[4..12].try_into().unwrap());
                    assert!(said.insert(cube, count).is_none(), "said once");
                    assert!(!held.contains_key(&cube), "said before the cells");
                }
                4 => {
                    // (Cube, positions and cells as varints: a byte each here.)
                    assert!(payload[..3].iter().all(|b| *b < 0x80));
                    assert!(said.contains_key(&u32::from(payload[0])), "cells without their count");
                    *held.entry(u32::from(payload[0])).or_default() += u64::from(payload[2]);
                }
                _ => {}
            }
            at += 9 + len;
        }
        assert_eq!(said, held);
        assert!(said.values().any(|n| *n == 3), "{said:?}");
    }
    assert!(images > 0, "a checkpoint to read");
    let told = saltydb_core::store::loaders_told();
    let db = Database::open(config(dir.path())).unwrap();
    assert!(saltydb_core::store::loaders_told() > told, "the store was not told its cells");
    assert_eq!(num(&db, "C", &["a", "v"]), 2.0);
    assert_eq!(num(&db, "C", &["b", "v"]), 3.0);
    assert_eq!(num(&db, "C", &["c", "w"]), 4.5);
    assert_eq!(num(&db, "C", &["Tot", "vw"]), 0.5);
}

/// Cuts the last record off the newest segment of a log that has one.
fn cut_last_record(dir: &std::path::Path) {
    let mut segments: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "sdtl"))
        .collect();
    segments.sort();
    for path in segments.into_iter().rev() {
        let bytes = std::fs::read(&path).unwrap();
        // (A header of 12 bytes, then frames: length, checksum, payload.)
        let (mut at, mut last) = (12usize, None);
        while at + 8 <= bytes.len() {
            last = Some(at);
            at += 8 + u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        }
        if let Some(last) = last {
            std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(last as u64).unwrap();
            return;
        }
    }
    panic!("no record in {}", dir.display());
}

/// A crash that kept a write of cells and lost the record of the model
/// change before it (they are in files of their own, and the write is
/// acknowledged only when both are on disk): the write is left out, the
/// ones before it stay, and it does not come back when the model change
/// after the restart takes the number of the one that was lost.
#[test]
fn a_write_that_outlived_its_model_change_is_left_out() {
    let db = small();
    put(&db, "C", &["a", "v"], 1.0);
    put(&db, "C", &["b", "v"], 7.0);
    // Lost: an element, and what was written after it.
    db.execute(vec![add("A", "", "lost", ElementType::Numeric)]).unwrap();
    put(&db, "C", &["lost", "v"], 5.0);
    put(&db, "C", &["a", "v"], 2.0);
    let dir = db.dir.path().to_path_buf();
    db.db.shutdown().unwrap();
    cut_last_record(&dir);
    {
        let again = Database::open(config(&dir)).unwrap();
        let m = again.model();
        let d = m.dimension("A").unwrap();
        assert!(d.find_in(d.default_hierarchy().unwrap(), "lost").is_none());
        assert_eq!((num(&again, "C", &["a", "v"]), num(&again, "C", &["b", "v"])), (1.0, 7.0));
        // The next element takes the place, and its change the number, of
        // the ones that were lost.
        again.execute(vec![add("A", "", "new", ElementType::Numeric)]).unwrap();
        assert_eq!(num(&again, "C", &["new", "v"]), 0.0);
        put(&again, "C", &["b", "v"], 8.0);
        again.shutdown().unwrap();
    }
    for _ in 0..2 {
        let again = Database::open(config(&dir)).unwrap();
        let cells = ["a", "b", "new"].map(|e| num(&again, "C", &[e, "v"]));
        assert_eq!(cells, [1.0, 8.0, 0.0]);
        again.shutdown().unwrap();
    }
}

/// A crash that kept a write of cells and lost a write into a sandbox
/// logged before it: the cells do not depend on it (they did not wait for
/// it to be on disk before they were acknowledged), so they stay. The
/// catalog record after the restart takes the lost one's number, and the
/// write kept is not put after it by the next restart.
#[test]
fn a_write_that_outlived_a_sandbox_write_before_it_stays() {
    let db = small();
    put(&db, "C", &["a", "v"], 1.0);
    db.execute(vec![Op::CreateSandbox { owner: "ann".into(), name: "S".into() }]).unwrap();
    // Lost: the write into the sandbox.
    db.execute(vec![Op::SandboxWrite {
        owner: "ann".into(),
        name: "S".into(),
        cube: "C".into(),
        cells: vec![saltydb_core::CellWrite { coords: ids(&db, "C", &["b", "v"]), value: CellValue::Number(9.0) }],
    }])
    .unwrap();
    put(&db, "C", &["a", "v"], 2.0);
    let dir = db.dir.path().to_path_buf();
    db.db.shutdown().unwrap();
    cut_last_record(&dir);
    let sandboxed = |db: &Database| {
        let model = db.model();
        let view = model.sandbox("ann", "S").unwrap().view(&model);
        let c = view.cube("C").unwrap();
        view.read_cell(c, &view.resolve(c, &specs(&["b", "v"])).unwrap()).unwrap().as_number().unwrap()
    };
    {
        let again = Database::open(config(&dir)).unwrap();
        assert_eq!(num(&again, "C", &["a", "v"]), 2.0, "the write after the lost sandbox write");
        assert_eq!(sandboxed(&again), 0.0);
        // A catalog record takes the lost one's number; a write after it.
        again.execute(vec![add("A", "", "new", ElementType::Numeric)]).unwrap();
        put(&again, "C", &["new", "v"], 3.0);
        put(&again, "C", &["a", "v"], 4.0);
        again.shutdown().unwrap();
    }
    for _ in 0..2 {
        let again = Database::open(config(&dir)).unwrap();
        assert_eq!([num(&again, "C", &["a", "v"]), num(&again, "C", &["new", "v"])], [4.0, 3.0]);
        again.shutdown().unwrap();
    }
}

/// Nothing is left out of logs that are whole, whatever was written by
/// several threads beside model changes.
#[test]
fn writes_beside_model_changes_are_all_there_after_a_restart() {
    let db = open_with(|c| c.storage.sync_mode = saltydb_core::config::SyncMode::Always);
    dim(&db, "A", "Tot:C a b c d", "Tot>a Tot>b Tot>c Tot>d");
    dim(&db, "M", "v", "");
    cube(&db, "C", &["A", "M"]);
    std::thread::scope(|s| {
        for (t, e) in ["a", "b", "c", "d"].into_iter().enumerate() {
            let db = &db;
            s.spawn(move || {
                for i in 0..60 {
                    if t == 3 && i % 2 == 0 {
                        db.execute(vec![add("M", "", &format!("m{i}"), ElementType::Numeric)]).unwrap();
                    }
                    put(db, "C", &[e, "v"], f64::from(i + 1));
                }
            });
        }
    });
    let dir = db.dir.path().to_path_buf();
    db.db.shutdown().unwrap();
    let again = Database::open(config(&dir)).unwrap();
    // 60 x 4
    assert_eq!(num(&again, "C", &["Tot", "v"]), 240.0);
    assert_eq!(again.model().dimension("M").unwrap().default_hierarchy().unwrap().len(), 31);
    again.shutdown().unwrap();
}

/// The folder of an open database can be copied, and the copy opened.
#[test]
fn the_folder_of_an_open_database_is_copied() {
    let db = small();
    put(&db, "C", &["a", "v"], 4.0);
    db.checkpoint().unwrap();
    let copy = tempfile::tempdir().unwrap();
    let mut todo = vec![db.dir.path().to_path_buf()];
    while let Some(from) = todo.pop() {
        for entry in std::fs::read_dir(&from).unwrap() {
            let entry = entry.unwrap();
            let to = copy.path().join(entry.path().strip_prefix(db.dir.path()).unwrap());
            if entry.file_type().unwrap().is_dir() {
                std::fs::create_dir_all(&to).unwrap();
                todo.push(entry.path());
            } else {
                std::fs::copy(entry.path(), &to).unwrap();
            }
        }
    }
    let other = Database::open(config(copy.path())).unwrap();
    assert_eq!(num(&other, "C", &["Tot", "v"]), 4.0);
}

/// A second process cannot open a database that is open: its files are
/// locked, and the first goes on.
#[test]
fn an_open_database_is_not_opened_twice() {
    let db = small();
    assert!(Database::open(config(db.dir.path())).is_err());
    put(&db, "C", &["a", "v"], 1.0);
    assert_eq!(num(&db, "C", &["a", "v"]), 1.0);
}

/// Logged changes are listed in order, with the values written.
#[test]
fn logged_changes_are_in_order() {
    let db = small();
    db.checkpoint().unwrap();
    for (a, v) in [("a", 1.0), ("b", 2.0), ("a", 3.0)] {
        put(&db, "C", &[a, "v"], v);
    }
    let mut seen = Vec::new();
    db.logged_changes(|c| {
        seen.push((c.cube.to_string(), c.lsn));
        true
    })
    .unwrap();
    assert_eq!(seen.len(), 3);
    assert!(seen.windows(2).all(|w| w[0].1 < w[1].1), "{seen:?}");
    assert!(seen.iter().all(|(c, _)| c == "C"));
}

/// The engine's settings hold while the log is replayed: a numeric attribute
/// of 0 is kept, text is trimmed, and a leaf that only a `C:` statement names
/// takes its value again. (The replay ran with the settings' defaults.)
#[test]
fn settings_of_the_engine_hold_in_a_replay() {
    let settings = |c: &mut saltydb_core::DatabaseConfig| {
        c.engine.keep_numeric_attribute_zeros = true;
        c.engine.trim_text = true;
    };
    let db = open_with(settings);
    dim(&db, "A", "Tot:C a b", "Tot>a Tot>b");
    dim(&db, "M", "v s:S", "");
    cube(&db, "C", &["A", "M"]);
    rules(&db, "C", "['v'] = C: 5;");
    run_ok(
        &db,
        "AttrInsert('A', '', 'Num', 'N'); AttrInsert('A', '', 'Txt', 'S'); AttrInsert('A', '', 'Al', 'A');
         DimensionElementInsertDirect('A', '', ' c  d ', 'N');",
    );
    run_ok(
        &db,
        "AttrPutN(0, 'A', 'a', 'Num'); AttrPutS(' t t ', 'A', 'a', 'Txt'); AttrPutS(' al ', 'A', 'a', 'Al');
         CellPutS(CHAR(9) | ' x ', 'C', 'a', 's'); CellPutS('  ', 'C', 'b', 's');",
    );
    put(&db, "C", &["a", "v"], 2.0);
    let holds = |db: &Db| {
        assert_eq!(text(db, "C", &["a", "s"]), "x");
        assert_eq!(text(db, "C", &["b", "s"]), "");
        assert_eq!((num(db, "C", &["a", "v"]), num(db, "C", &["Tot", "v"])), (2.0, 5.0));
        let m = db.model();
        let d = m.dimension("A").unwrap();
        let a = d.lookup("A", "a").unwrap();
        assert_eq!(d.attribute_value("Num", a), Some(&AttrValue::Number(0.0)));
        assert_eq!(d.attribute_value("Txt", a), Some(&AttrValue::Text("t t".into())));
        assert_eq!(d.attribute_value("Al", a), Some(&AttrValue::Text("al".into())));
        assert_eq!(d.element_name(d.lookup("A", "c d").unwrap()), "c  d");
    };
    holds(&db);
    let db = db.reopen_with(settings);
    holds(&db);
    // With the settings as they are by default, texts stay as they are written.
    let db = open();
    dim(&db, "A", "a", "");
    dim(&db, "M", "v s:S", "");
    cube(&db, "C", &["A", "M"]);
    put_s(&db, "C", &["a", "s"], " x ");
    assert_eq!(text(&db, "C", &["a", "s"]), " x ");
}
