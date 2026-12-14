//! Tests of a large command's pieces around a stop of the node and a
//! count of pieces that is not the command's own.

use super::*;
use saltydb_core::Op;

thread_local! {
    /// The node "stops" right after a large command was applied: the
    /// entry's work ends there with an error (this thread's only).
    pub(super) static STOPS_AFTER_APPLYING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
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
    assert_eq!(restarted.if_none_open(|| 1), Some(1), "no command is still coming: a snapshot is built");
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
    assert_eq!(restarted.if_none_open(|| 1), None);
    let key = part(last);
    std::fs::rename(restarted.path(false, key.started_us, key.id), restarted.path(true, key.started_us, key.id))
        .unwrap();
    let again = Staged::new(folder.clone());
    assert_eq!(again.if_none_open(|| 1), Some(1));
    at += 1;
    let reply = again.apply(&db, None, at, last.timestamp_us, &key).unwrap();
    assert!(reply.error.is_none(), "{:?}", reply.error);
    assert_eq!((reply.lsn, db.last_lsn()), (at, at));
    assert!(db.model().dimension("Second").unwrap().id_capacity() >= 3_000);
    assert_eq!(again.if_none_open(|| 1), Some(1));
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
    assert_eq!(staged.if_none_open(|| 1), None, "the command is still coming");
}
