//! Tests of a large command's pieces around a stop of the node and a
//! count of pieces that is not the command's own.

use super::*;
use saltydb_core::Op;

thread_local! {
    /// The node "stops" right after a large command was applied: the
    /// entry's work ends there with an error (this thread's only).
    pub(super) static STOPS_AFTER_APPLYING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The node "stops" right after a large command's pieces were marked
    /// as done, before the command is applied.
    pub(super) static STOPS_BEFORE_APPLYING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// How long the pieces of a command applied are kept (`None`: as a
    /// node keeps them).
    pub(super) static DONE_KEPT: std::cell::Cell<Option<std::time::Duration>> = const { std::cell::Cell::new(None) };
}

fn database(dir: &Path) -> Arc<Database> {
    let mut cfg = saltydb_core::DatabaseConfig::in_dir("Pieces", dir.join("data"));
    cfg.storage.sync_mode = SyncMode::Never;
    Database::open(cfg).unwrap()
}

/// A command that makes a dimension of `n` elements, as its pieces.
fn pieces(db: &Database, dim: &str, n: u32, at: u64) -> Vec<Cmd> {
    let mut ops = vec![Op::CreateDimension { name: dim.into() }];
    ops.extend((0..n).map(|i| Op::AddElement {
        dimension: dim.into(),
        hierarchy: String::new(),
        name: format!("element number {i}"),
        element_type: saltydb_core::ElementType::Numeric,
    }));
    let ops = db.prepare_catalog(ops).unwrap();
    let whole = Cmd { timestamp_us: at, ops, shard: None, batch: Vec::new(), part: None, user: None };
    let pieces = whole.pieces(8_192).unwrap();
    assert!(pieces.len() >= 4);
    pieces
}

fn part(c: &Cmd) -> Part {
    c.part.clone().unwrap()
}

fn names(staged: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        std::fs::read_dir(staged).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// Regression (robustness X13): a node that stopped right after a large
/// command was applied, before its pieces were marked as done, came back
/// with the command in its database and the pieces still as a command
/// coming: it built no snapshot until an entry an hour later dropped them.
/// The pieces are marked before the command is applied; a node that
/// stopped between the two is given the last piece again and applies the
/// command from the pieces marked.
#[test]
fn a_stop_around_a_large_commands_last_piece_leaves_no_command_coming() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let folder = dir.path().join("staged");
    let t0 = 1_700_000_000_000_000u64;
    let mut at = db.last_lsn();

    // Stopped right after the command was applied.
    let staged = Staged::new(folder.clone());
    let first = pieces(&db, "First", 3_000, t0);
    for (i, p) in first.iter().enumerate() {
        at += 1;
        let last = i + 1 == first.len();
        STOPS_AFTER_APPLYING.with(|s| s.set(last));
        let applied = staged.apply(&db, None, at, p.timestamp_us, &part(p));
        STOPS_AFTER_APPLYING.with(|s| s.set(false));
        assert_eq!(applied.is_err(), last);
    }
    assert!(db.model().dimension("First").is_ok(), "the command is in the database");
    assert_eq!(db.last_lsn(), at);
    let restarted = Staged::new(folder.clone());
    assert_eq!(restarted.if_none_open(0, || 1), Some(1), "no command is still coming: a snapshot is built");
    assert!(names(&folder).iter().all(|n| n.starts_with("done-")), "{:?}", names(&folder));

    // Stopped after the pieces were marked and before the command was in
    // the database (what the disk then holds): the last piece, given
    // again, applies it.
    let second = pieces(&db, "Second", 3_000, t0 + 5);
    let (last, before) = second.split_last().unwrap();
    for p in before {
        at += 1;
        assert!(restarted.apply(&db, None, at, p.timestamp_us, &part(p)).unwrap().error.is_none());
    }
    assert_eq!(restarted.if_none_open(0, || 1), None);
    let key = part(last);
    std::fs::rename(restarted.path(false, key.started_us, key.id), restarted.path(true, key.started_us, key.id))
        .unwrap();
    let again = Staged::new(folder.clone());
    assert_eq!(again.if_none_open(0, || 1), Some(1));
    at += 1;
    let reply = again.apply(&db, None, at, last.timestamp_us, &key).unwrap();
    assert!(reply.error.is_none(), "{:?}", reply.error);
    assert_eq!((reply.lsn, db.last_lsn()), (at, at));
    assert!(db.model().dimension("Second").unwrap().id_capacity() >= 3_000);
    assert_eq!(again.if_none_open(0, || 1), Some(1));
}

/// Regression: the pieces are marked as done before the command is applied,
/// and the pieces of commands done were cleaned away by age alone (when a
/// snapshot is built). A node that stopped between the mark and the apply,
/// and was down for longer than they are kept (or whose pieces had come
/// slowly), built a snapshot as it came back, before it was given the last
/// piece again: the pieces were gone and the command was refused on it
/// alone. They are kept until the database is past the last piece's entry.
#[test]
fn pieces_marked_done_are_kept_until_the_database_is_past_their_command() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let folder = dir.path().join("staged");
    let t0 = 1_700_000_000_000_000u64;
    let mut at = db.last_lsn();
    let staged = Staged::new(folder.clone());
    let fourth = pieces(&db, "Fourth", 3_000, t0);
    let (last, before) = fourth.split_last().unwrap();
    for p in before {
        at += 1;
        assert!(staged.apply(&db, None, at, p.timestamp_us, &part(p)).unwrap().error.is_none());
    }
    at += 1;
    STOPS_BEFORE_APPLYING.with(|s| s.set(true));
    let stopped = staged.apply(&db, None, at, last.timestamp_us, &part(last));
    STOPS_BEFORE_APPLYING.with(|s| s.set(false));
    assert!(stopped.is_err());
    assert!(db.model().dimension("Fourth").is_err(), "stopped before the command was applied");
    assert_eq!(db.applied_lsn(None), at - 1);

    // Back, and down longer than pieces are kept: a snapshot first.
    std::thread::sleep(std::time::Duration::from_millis(30));
    DONE_KEPT.with(|k| k.set(Some(std::time::Duration::from_millis(1))));
    let restarted = Staged::new(folder.clone());
    assert_eq!(restarted.if_none_open(db.applied_lsn(None), || 1), Some(1));
    let reply = restarted.apply(&db, None, at, last.timestamp_us, &part(last));
    let kept = names(&folder);
    // Once the database is past it, they go.
    std::thread::sleep(std::time::Duration::from_millis(30));
    let built = restarted.if_none_open(db.applied_lsn(None), || 1);
    let after = std::fs::read_dir(&folder).map_or(0, |d| d.count());
    DONE_KEPT.with(|k| k.set(None));
    let reply = reply.unwrap();
    assert!(reply.error.is_none(), "{:?}", reply.error);
    assert_eq!((reply.lsn, db.last_lsn()), (at, at));
    assert!(db.model().dimension("Fourth").unwrap().id_capacity() >= 3_000);
    assert!(kept.iter().all(|n| n.starts_with("done-")), "{kept:?}");
    assert_eq!((built, after), (Some(1), 0));
}

/// Regression (robustness X14): room was made for as many files as the
/// last piece's count said (4 billion: the node stopped where that much
/// memory is not to be had). A last piece whose count is not its
/// command's is refused, or for a command still coming a storage error,
/// with no room made by the count.
#[test]
fn a_last_piece_with_a_count_that_is_not_its_commands_makes_no_room() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let staged = Staged::new(dir.path().join("staged"));
    let t0 = 1_700_000_000_000_000u64;
    let mut at = db.last_lsn();
    // Of a command no piece came of.
    let alone = Part { id: 7, started_us: t0, seq: u32::MAX - 1, of: u32::MAX, bytes: Bytes(vec![1, 2, 3]) };
    at += 1;
    let reply = staged.apply(&db, None, at, t0, &alone).unwrap();
    assert!(reply.error.is_some());
    assert_eq!(db.last_lsn(), at, "a refused command leaves an empty record");
    // Of a command still coming.
    let coming = pieces(&db, "Third", 3_000, t0 + 5);
    for p in &coming[..2] {
        at += 1;
        staged.apply(&db, None, at, p.timestamp_us, &part(p)).unwrap();
    }
    let mut last = part(coming.last().unwrap());
    (last.seq, last.of) = (u32::MAX - 1, u32::MAX);
    let lost = staged.apply(&db, None, at + 1, t0 + 5, &last).expect_err("a storage error").to_string();
    assert!(lost.contains("piece 2 of a large command is missing"), "{lost}");
    assert!(db.model().dimension("Third").is_err());
    assert_eq!(staged.if_none_open(0, || 1), None, "the command is still coming");
}

/// The pieces of a command are kept as their entries are applied (an
/// empty record each), and the command is applied with the last one,
/// at its position. A command whose pieces stop coming is dropped by a
/// later entry's time, and its last piece is then refused; no snapshot
/// is built in between.
#[test]
fn pieces_are_applied_as_one_command() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = saltydb_core::DatabaseConfig::in_dir("Pieces", dir.path().join("data"));
    cfg.storage.sync_mode = SyncMode::Never;
    let db = Database::open(cfg).unwrap();
    let staged = Staged::new(dir.path().join("staged"));
    let command = |dim: &str, n: u32, at: u64| {
        let mut ops = vec![Op::CreateDimension { name: dim.into() }];
        ops.extend((0..n).map(|i| Op::AddElement {
            dimension: dim.into(),
            hierarchy: String::new(),
            name: format!("element number {i}"),
            element_type: saltydb_core::ElementType::Numeric,
        }));
        Cmd {
            timestamp_us: at,
            ops: db.prepare_catalog(ops).unwrap(),
            shard: None,
            batch: Vec::new(),
            part: None,
            user: None,
        }
    };
    let part = |c: &Cmd| c.part.clone().unwrap();
    let base = db.last_lsn();
    let t0 = 1_700_000_000_000_000u64;

    // All pieces in turn.
    let pieces = command("First", 3_000, t0).pieces(8_192).unwrap();
    assert!(pieces.len() >= 4);
    assert_eq!(staged.if_none_open(0, || 1), Some(1));
    for (i, p) in pieces.iter().enumerate() {
        let index = base + 1 + i as u64;
        let reply = staged.apply(&db, None, index, p.timestamp_us, &part(p)).unwrap();
        assert!(reply.error.is_none(), "{:?}", reply.error);
        assert_eq!((reply.lsn, db.last_lsn()), (index, index));
        let last = i + 1 == pieces.len();
        assert_eq!(db.model().dimension("First").is_ok(), last, "the command is applied with its last piece");
        assert_eq!(staged.if_none_open(0, || 1).is_some(), last, "no snapshot between the pieces");
    }
    assert!(db.model().dimension("First").unwrap().id_capacity() >= 3_000);
    let mut at = base + pieces.len() as u64;

    // The last piece given again (a node that stopped before its
    // database had the command on disk): the pieces are still there.
    let again = Staged::new(dir.path().join("staged"));
    assert_eq!(again.if_none_open(0, || 1), Some(1));
    assert!(dir
        .path()
        .join("staged")
        .read_dir()
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("done-")));

    // A command left unfinished: read again from the directory by a
    // node that starts, dropped by an entry an hour later, its last
    // piece refused from then on (with an empty record).
    let pieces = command("Second", 3_000, t0 + 5).pieces(8_192).unwrap();
    for p in &pieces[..2] {
        at += 1;
        staged.apply(&db, None, at, p.timestamp_us, &part(p)).unwrap();
    }
    let restarted = Staged::new(dir.path().join("staged"));
    assert_eq!(restarted.if_none_open(0, || 1), None);
    restarted.expire(t0 + 5 + PART_TTL_US);
    assert_eq!(restarted.if_none_open(0, || 1), None, "kept for as long as its last piece may come");
    restarted.expire(t0 + 6 + PART_TTL_US);
    assert_eq!(restarted.if_none_open(0, || 1), Some(1));
    at += 1;
    let last = pieces.last().unwrap();
    let reply = restarted.apply(&db, None, at, last.timestamp_us, &part(last)).unwrap();
    assert!(reply.error.is_some());
    assert_eq!(db.last_lsn(), at, "a refused command leaves an empty record");
    assert!(db.model().dimension("Second").is_err());

    // A piece of a command still coming lost from this node's disk: a
    // storage error (the other replicas have it), not a refusal.
    let pieces = command("Third", 3_000, t0 + 10).pieces(8_192).unwrap();
    for (i, p) in pieces.iter().enumerate() {
        at += 1;
        if i + 1 < pieces.len() {
            let reply = restarted.apply(&db, None, at, p.timestamp_us, &part(p)).unwrap();
            assert!(reply.error.is_none());
            continue;
        }
        let open = restarted.path(false, t0 + 10, part(p).id);
        std::fs::remove_file(open.join(format!("{:08x}", 1))).unwrap();
        assert!(restarted.apply(&db, None, at, p.timestamp_us, &part(p)).is_err());
        at -= 1;
    }
    assert!(db.model().dimension("Third").is_err());
    let mut wrong = part(&pieces[0]);
    wrong.seq = wrong.of;
    at += 1;
    assert!(restarted.apply(&db, None, at, t0, &wrong).unwrap().error.is_some());
    assert_eq!(db.last_lsn(), at);

    // A snapshot installed: nothing is kept.
    restarted.wipe();
    assert_eq!(restarted.if_none_open(0, || 1), Some(1));
    assert!(!dir.path().join("staged").exists());
}
