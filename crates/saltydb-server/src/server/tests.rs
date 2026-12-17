use super::*;

/// Caches go by what a byte of them cost over how long ago they were
/// used: totals that took seconds stay over a larger, cheaper cache
/// used as recently or a little later, and of caches that cost alike a
/// byte the one used longest ago goes first.
#[test]
fn caches_that_cost_more_a_byte_are_kept_longer() {
    let ms = Duration::from_millis;
    let cubes = [
        // 0: totals that took 20 s, 100 MB, used three ticks ago.
        (7, 100 << 20, ms(20_000)),
        // 1: slices that took 30 ms, 400 MB, used now.
        (10, 400 << 20, ms(30)),
        // 2: nothing held.
        (10, 0, ms(5)),
        // 3, 4: alike a byte, 3 used longer ago.
        (2, 10 << 20, ms(100)),
        (9, 10 << 20, ms(100)),
    ];
    let order = eviction_order(10, &cubes);
    assert_eq!(order, vec![1, 3, 4, 0], "{order:?}");
    // Used long enough ago, the dear one goes too, before the cheap
    // one used now.
    let old = [(100_000, 400 << 20, ms(30)), (1, 100 << 20, ms(20_000))];
    assert_eq!(eviction_order(100_000, &old), vec![1, 0]);
}

/// Turns are given up to the most at once; those past it wait in line
/// without a thread, up to the most waiting, and the rest are refused.
/// A turn given back goes to one that waits, and one that stops waiting
/// leaves the line.
#[test]
fn turns_are_waited_for_in_a_line_of_bounded_length() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    runtime.block_on(async {
        let turns = std::sync::Arc::new(Turns::new(2, 2));
        let (a, b) = (turns.enter().await.unwrap(), turns.enter().await.unwrap());
        let wait = |turns: std::sync::Arc<Turns>| {
            tokio::spawn(async move {
                let turn = turns.enter().await;
                turn.is_some()
            })
        };
        let (c, d) = (wait(turns.clone()), wait(turns.clone()));
        tokio::task::yield_now().await;
        assert_eq!(turns.waiting.load(std::sync::atomic::Ordering::Relaxed), 2);
        // The line is full: no turn, and at once.
        assert!(turns.enter().await.is_none());
        assert!(!c.is_finished() && !d.is_finished());
        // One that stops waiting leaves the line; another may join it.
        d.abort();
        let _ = d.await;
        assert_eq!(turns.waiting.load(std::sync::atomic::Ordering::Relaxed), 1);
        let e = wait(turns.clone());
        tokio::task::yield_now().await;
        drop(a);
        drop(b);
        assert!(c.await.unwrap() && e.await.unwrap());
        assert_eq!(turns.waiting.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(turns.enter().await.is_some());
    });
}

/// A body of the pieces given, which then says nothing more, or ends.
fn body(pieces: &[&'static str], ends: bool) -> AxumBody {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    for p in pieces {
        tx.try_send(Ok(axum::body::Bytes::from_static(p.as_bytes()))).unwrap();
    }
    if !ends {
        // (Kept open for as long as the test runs.)
        std::mem::forget(tx);
    }
    AxumBody::new(ChannelBody(rx))
}

#[test]
fn a_users_requests_beyond_their_share_wait() {
    let lines = Arc::new(UserLines::new(1));
    let first = lines.enter("Plan", "rowan");
    // Another user, another database: not held.
    drop(lines.enter("Plan", "ilse"));
    drop(lines.enter("Other", "rowan"));
    let (tx, rx) = std::sync::mpsc::channel();
    let waiting = {
        let lines = lines.clone();
        std::thread::spawn(move || {
            let _second = lines.enter("plan", "ROWAN");
            tx.send(()).unwrap();
        })
    };
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "the second waits for the first");
    drop(first);
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    waiting.join().unwrap();
    assert!(lines.running.lock().is_empty());
    // No limit: no waiting.
    let open = UserLines::new(0);
    let _a = open.enter("Plan", "rowan");
    let _b = open.enter("Plan", "rowan");
}

#[test]
fn finished_async_results_past_their_memory_are_let_go_oldest_first() {
    let mut jobs = HashMap::new();
    let start = Instant::now();
    let job =
        |state, finished, bytes| Job { state, working: false, finished, bytes, user: "rowan".into(), principal: None };
    // (By when they were finished, not started: the second finished first.)
    for (i, (bytes, at)) in [(400usize, 2u64), (300, 0), (200, 1)].into_iter().enumerate() {
        let done = JobState::Done(Arc::new(keep(Reply::json(200, serde_json::json!({})))));
        jobs.insert(format!("j{i}"), job(done, start + Duration::from_millis(at), bytes));
    }
    jobs.insert("running".into(), Job { working: true, ..job(JobState::Running, start, 0) });
    release_oldest(&mut jobs, 600);
    assert!(matches!(jobs["j1"].state, JobState::Deleted));
    assert!(matches!(jobs["j0"].state, JobState::Done(_)) && matches!(jobs["j2"].state, JobState::Done(_)));
    assert!(matches!(jobs["running"].state, JobState::Running));
    // A streamed reply is kept as what it wrote.
    let reply = Reply::new(200, crate::rest::Body::Stream(Arc::new(|w| w.write_all(b"[1,2,3]"))));
    assert_eq!(keep(reply).bytes.len(), 7);
    assert_eq!(keep(Reply::json(200, serde_json::json!({ "a": 1 }))).bytes.len(), 7);
}

#[tokio::test]
async fn a_body_that_stops_arriving_ends_its_request() {
    let idle = Some(Duration::from_millis(50));
    // (Nobody's share: nothing is counted.)
    let free = &mut Arc::new(bodies::BodyBudget::new(0, 0)).hold("db", "", false);
    let whole = receive(body(&["{\"a\":", "1", "}"], true), None, 64, idle, free).await;
    assert!(matches!(&whole, Ok(b) if &b[..] == b"{\"a\":1}"));
    let one = receive(body(&["{}"], true), None, 64, idle, free).await;
    assert!(matches!(&one, Ok(b) if &b[..] == b"{}"));
    assert!(matches!(receive(body(&[], true), None, 64, idle, free).await, Ok(b) if b.is_empty()));
    assert!(matches!(receive(body(&["{\"a\":"], false), None, 64, idle, free).await, Err(Receive::Stalled)));
    let long = receive(body(&["0123456789", "0123456789"], true), None, 16, idle, free).await;
    assert!(matches!(long, Err(Receive::TooLarge)));
    // The length a request states is room made, not a bound: the body is
    // what came, with or without idle time to wait, whatever was stated.
    for idle in [idle, None] {
        for stated in [None, Some(7), Some(2), Some(1 << 40)] {
            let whole = receive(body(&["{\"a\":", "1", "}"], true), stated, 64, idle, free).await;
            assert!(matches!(&whole, Ok(b) if &b[..] == b"{\"a\":1}"), "{stated:?}");
        }
        let long = receive(body(&["0123456789", "0123456789"], true), Some(20), 16, idle, free).await;
        assert!(matches!(long, Err(Receive::TooLarge)));
    }
    // A body that passes its user's share as it arrives is refused there
    // (security M7), and holds nothing of the share afterwards.
    let piece: &'static str = "x".repeat(400 << 10).leak();
    let budget = Arc::new(bodies::BodyBudget::new(1, 1 << 20));
    let mut first = budget.hold("db", "bo", true);
    let taken = receive(body(&[piece, piece], true), None, 1 << 20, idle, &mut first).await;
    assert!(matches!(&taken, Ok(b) if b.len() == 800 << 10));
    let mut second = budget.hold("db", "bo", true);
    let refused = receive(body(&[piece, piece], true), None, 1 << 20, idle, &mut second).await;
    assert!(matches!(refused, Err(Receive::OverBudget)));
    drop((taken, first));
    let again = receive(body(&[piece, piece], true), None, 1 << 20, idle, &mut second).await;
    assert!(again.is_ok());
    // An upload, likewise.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("upload");
    let e = receive_into(body(&["half"], false), &file, 0, idle).await.unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    receive_into(body(&["all ", "of it"], true), &file, 0, idle).await.unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "all of it");
    let capped = receive_into(body(&["all ", "of it"], true), &file, 5, idle).await.unwrap_err();
    assert_eq!(capped.kind(), std::io::ErrorKind::FileTooLarge);
}

/// The room made for a body from the length its request states counts
/// against its user's share before it is made: a request that states more
/// than the share has left gets room for what came only, and the room made
/// is what is held until the request ends (not only the bytes that came).
#[tokio::test]
async fn the_room_made_for_a_stated_length_counts_against_the_share_first() {
    let kib = 1 << 10;
    let quarter: &'static str = "x".repeat(256 * kib).leak();
    let budget = Arc::new(bodies::BodyBudget::new(2, 1 << 20));
    // The length stated is made whole at the second piece, and held whole
    // (the body said 1 MiB and sent half of it).
    let mut hold = budget.hold("db", "bo", true);
    let half = receive(body(&[quarter, quarter], true), Some(1 << 20), 1 << 20, None, &mut hold).await;
    assert!(matches!(&half, Ok(b) if b.len() == 512 * kib));
    assert_eq!(budget.held_by("db", "bo"), 1 << 20);
    drop((half, hold));
    assert_eq!(budget.held_by("db", "bo"), 0);
    // With 1.5 MiB of the user's 2 MiB held by another body, the 1 MiB
    // stated does not fit: room for what came only, which does.
    let mut other = budget.hold("db", "bo", true);
    assert!(other.grow_to(1536 * kib));
    let mut hold = budget.hold("db", "bo", true);
    let half = receive(body(&[quarter, quarter], true), Some(1 << 20), 1 << 20, None, &mut hold).await;
    assert!(matches!(&half, Ok(b) if b.len() == 512 * kib));
    assert_eq!(budget.held_by("db", "bo"), 2048 * kib);
    drop(hold);
    // What came past the share is refused, the room or not.
    let mut hold = budget.hold("db", "bo", true);
    let three = receive(body(&[quarter, quarter, quarter], true), Some(1 << 20), 1 << 20, None, &mut hold).await;
    assert!(matches!(three, Err(Receive::OverBudget)));
    drop((hold, other));
    assert_eq!(budget.held_by("db", "bo"), 0);
}

/// The room made for a body that comes in pieces is the length its request
/// states, made once (no more than the largest body), or, past or without
/// one, twice what it held: the block a body is put together in ends as
/// long as the body, and holds no more than the body on the way when its
/// length is stated.
#[test]
fn the_room_made_for_a_body_is_its_stated_length_made_once() {
    let largest = 64 << 20;
    for stated in [None, Some(largest), Some(9_000_000), Some(1 << 40), Some(10)] {
        for piece in [7usize, 1000, 16 << 10, 400 << 10] {
            let (mut came, mut room, mut most, mut made_times) = (piece, piece, piece, 0);
            while came < stated.unwrap_or(20 << 20).min(largest) {
                came += piece;
                if came > room {
                    let made = room_for(came, room, stated, largest);
                    assert!(made >= came && made <= largest.max(came), "{stated:?} {piece} {came} {made}");
                    match stated {
                        Some(s) if s >= came && came <= largest => assert_eq!(made, s.min(largest), "{piece} {came}"),
                        _ => assert!(made <= 2 * came, "{stated:?} {piece} {came} {made}"),
                    }
                    // (The piece kept as it came is let go once copied.)
                    most = most.max(made + if made_times == 0 { piece } else { room });
                    room = made;
                    made_times += 1;
                }
            }
            if let Some(stated) = stated.filter(|&s| s <= largest && s > piece && s % piece == 0) {
                assert_eq!((room, made_times), (stated, 1), "{piece}");
                assert!(most <= stated + piece, "{piece} {most}");
            }
        }
    }
}
