use super::*;

/// The age of a leader's last acknowledgement by a majority is worked
/// out when it is asked for, from when that acknowledged request was
/// sent: the same published state reads older as time passes (a leader
/// whose consensus task is held up does not keep a fresh-looking lease).
/// A sole voter needs no acknowledgement; a node that is not it has none.
#[test]
fn a_leaders_acknowledgement_ages_as_it_is_read() {
    let members = |ids: &[NodeId]| {
        Arc::new(crate::raft::StoredMembership::new(
            None,
            openraft::Membership::new_with_defaults(vec![ids.iter().copied().collect()], ids.iter().copied()),
        ))
    };
    let mut m = openraft::RaftMetrics::<TypeConfig>::new_initial(1);
    m.membership_config = members(&[1, 2, 3]);
    assert_eq!(acknowledged_for(&m, 1), None, "none acknowledged yet");
    let at =
        <openraft::type_config::alias::InstantOf<TypeConfig> as openraft::Instant>::now() - Duration::from_millis(300);
    m.last_quorum_acked = Some(openraft::metrics::SerdeInstant::new(at));
    let first = acknowledged_for(&m, 1).unwrap();
    assert!(first >= Duration::from_millis(300), "{first:?}");
    std::thread::sleep(Duration::from_millis(60));
    let later = acknowledged_for(&m, 1).unwrap();
    assert!(later >= first + Duration::from_millis(60), "{first:?} then {later:?}");
    m.membership_config = members(&[1]);
    m.last_quorum_acked = None;
    assert_eq!(acknowledged_for(&m, 1), Some(Duration::ZERO));
    assert_eq!(acknowledged_for(&m, 2), None);
}

#[test]
fn secrets_compare_whole() {
    assert!(crate::auth::same_text("s3cret", "s3cret") && crate::auth::same_text("", ""));
    assert!(
        !crate::auth::same_text("s3cret", "s3creT")
            && !crate::auth::same_text("s3cret", "s3cre")
            && !crate::auth::same_text("", "x")
    );
}

/// A message larger than a whole frame is written onto the connection
/// as it is encoded, with its length counted first; a message is read
/// from the connection as it arrives, and must be the whole frame.
#[test]
fn frames_are_written_and_read_as_they_go() {
    let cells: Vec<CellValue> = (0..20_000).map(|i| CellValue::Number(f64::from(i) + 0.5)).collect();
    let msg = Msg::CellsAt { cells: cells.clone(), positions: vec![(1, 2)] };
    let mut whole = Vec::new();
    write_frame(&mut whole, &msg, usize::MAX).unwrap();
    // Larger than a whole frame: written out twice, the same bytes.
    let mut streamed = Vec::new();
    write_frame(&mut streamed, &msg, 1_000).unwrap();
    assert!(whole.len() > 100_000 && streamed == whole);
    let len = u32::from_le_bytes(whole[..4].try_into().unwrap()) as usize;
    assert_eq!(len, whole.len() - 4);
    // Read as it arrives, a few bytes at a time.
    struct Dribble<'a>(&'a [u8]);
    impl Read for Dribble<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.0.len()).min(7);
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }
    let mut r = Dribble(&whole[4..]);
    match decode_frame::<_, Msg>(&mut r, len, || None).unwrap() {
        Msg::CellsAt { cells: back, positions } => assert!(back == cells && positions == [(1, 2)]),
        other => panic!("{}", other.kind()),
    }
    // A frame longer than its message, one cut short, one that does not
    // decode: refused (the connection is then dropped).
    let mut longer = whole[4..].to_vec();
    longer.push(0);
    assert!(decode_frame::<_, Msg>(&mut Dribble(&longer), len + 1, || None).is_err());
    assert!(decode_frame::<_, Msg>(&mut Dribble(&whole[4..len]), len, || None).is_err());
    assert!(decode_frame::<_, Msg>(&mut Dribble(&[0xff; 64]), 64, || None).is_err());
    // Nothing more of the connection than the frame is read.
    let mut two = whole[4..].to_vec();
    two.extend_from_slice(b"next");
    let mut r = Dribble(&two);
    assert!(decode_frame::<_, Msg>(&mut r, len, || None).is_ok());
    assert_eq!(r.0, b"next");
    // A wait given up while the frame comes says why.
    struct Silent;
    impl Read for Silent {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(ErrorKind::WouldBlock, "nothing yet"))
        }
    }
    let e = decode_frame::<_, Msg>(&mut Silent, 10, || Some(io_err("the leader changed"))).unwrap_err();
    assert!(e.to_string().contains("the leader changed"), "{e}");
}

/// A peer that stops halfway through a frame, on a connection with a
/// read timeout (a handshake), fails the read when the timeout runs
/// out: the thread is not held for good.
#[test]
fn a_frame_stopped_halfway_times_out() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        // The first half of a message that decodes, then nothing.
        let msg = Msg::CellsAt { cells: vec![CellValue::Number(1.5); 100], positions: Vec::new() };
        let mut frame = Vec::new();
        write_frame(&mut frame, &msg, usize::MAX).unwrap();
        s.write_all(&frame[..frame.len() / 2]).unwrap();
        std::thread::sleep(Duration::from_secs(5));
    });
    let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
    s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_msg(&mut s).is_err());
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(3)), Ok(true));
    peer.join().unwrap();
}

/// Places of cells and leaves go as one block of ids each, and come
/// back as they went; blocks that do not divide into places are
/// refused as they are read.
#[test]
fn places_of_cells_go_as_one_block() {
    let coords = Places::of(&[vec![1, 2, 3], vec![4, 5, 6]]).unwrap();
    let msg = Msg::ReadCells { db: "D".into(), cube: "C".into(), coords: coords.clone(), sandbox: None, catalog: 7 };
    let mut buf = Vec::new();
    ciborium::into_writer(&msg, &mut buf).unwrap();
    match ciborium::from_reader::<Msg, _>(&buf[..]).unwrap() {
        Msg::ReadCells { coords: back, .. } => assert_eq!(back, coords),
        other => panic!("{other:?}"),
    }
    let leaves = vec![(vec![1, 2], 1.5), (vec![3, 4], -2.0)];
    let msg = Msg::LeavesAt { leaves: LeafCells::of(&leaves, 2).unwrap(), positions: vec![] };
    let mut buf = Vec::new();
    ciborium::into_writer(&msg, &mut buf).unwrap();
    match ciborium::from_reader::<Msg, _>(&buf[..]).unwrap() {
        Msg::LeavesAt { leaves: back, .. } => assert_eq!(back.into_pairs(), leaves),
        other => panic!("{other:?}"),
    }
    // A block cut short (five ids of places three wide) is refused.
    #[derive(Serialize)]
    struct Raw {
        width: u32,
        ids: Vec<u32>,
    }
    let mut buf = Vec::new();
    ciborium::into_writer(&Raw { width: 3, ids: vec![1, 2, 3, 4, 5] }, &mut buf).unwrap();
    assert!(ciborium::from_reader::<Places, _>(&buf[..]).is_err());
}

fn handshake_config(node: &str, secret: &str) -> ClusterConfig {
    let cfg = crate::config::Config::from_json(&format!(
        r#"{{"Cluster":{{"NodeId":"{node}","CatalogNode":"a","Secret":"{secret}","Nodes":[{{"Id":"a","Address":"127.0.0.1:1"}},{{"Id":"b","Address":"127.0.0.1:2"}}]}},
                "Databases":[{{"Name":"P","Storage":{{"DataDirectory":"x"}}}}]}}"#
    ))
    .unwrap();
    cfg.cluster.unwrap()
}

/// A member the catalog saved at an address of another machine (added
/// by `AddNode` while it was allowed) is not spoken to in clear by a
/// node whose configuration has neither `Tls` nor `AllowUnencrypted`:
/// the connection is refused before anything is sent.
#[test]
fn a_saved_member_on_another_machine_is_not_spoken_to_in_clear() {
    let cluster = Cluster::new(handshake_config("a", "a-secret-nobody-guesses"));
    let mut m = cluster.membership();
    m.nodes.push(MemberNode { id: 9, name: "far".into(), address: "192.0.2.7:7101".into() });
    cluster.apply_membership(&m);
    let peer = cluster.peers.read().get("far").cloned().expect("the saved member is a peer");
    let refused = cluster.connect(&peer).err().expect("refused").to_string();
    assert!(refused.contains("Cluster.Tls") && refused.contains("192.0.2.7:7101"), "{refused}");
    // (One on this machine is tried as before.)
    let near = cluster.peers.read().get("b").cloned().unwrap();
    let tried = cluster.connect(&near).err().map(|e| e.to_string()).unwrap_or_default();
    assert!(!tried.contains("Cluster.Tls"), "{tried}");
}

/// A result sent to another node arrives as it was: the same axes,
/// tuple for tuple and flag for flag, with each member written once
/// however many tuples it is in; and one whose rows do not fit its
/// members is refused, not read wrongly.
#[test]
fn an_axis_travels_as_its_members_and_rows() {
    use saltydb_core::{mdx, DatabaseConfig, ElementType, Op};
    let dir = tempfile::tempdir().unwrap();
    let mut c = DatabaseConfig::in_dir("W", dir.path());
    c.storage.sync_mode = saltydb_core::config::SyncMode::Never;
    let db = saltydb_core::Database::open(c).unwrap();
    let mut ops = Vec::new();
    for (d, n) in [("Berth", 200usize), ("Tide", 100), ("Gauge", 1)] {
        ops.push(Op::CreateDimension { name: d.into() });
        for i in 0..n {
            ops.push(Op::AddElement {
                dimension: d.into(),
                hierarchy: String::new(),
                name: format!("{d} number {i}"),
                element_type: ElementType::Numeric,
            });
        }
    }
    ops.push(Op::CreateCube {
        name: "Moorings".into(),
        dimensions: vec!["Berth".into(), "Tide".into(), "Gauge".into()],
    });
    db.execute(ops).unwrap();
    let model = db.model();
    let q = mdx::parse_query(concat!(
        "SELECT {[Gauge].[Gauge].[Gauge number 0]} ON 0,              {",
        saltydb_core::name_prefix!(),
        "SUBSETALL([Berth].[Berth])} * {",
        saltydb_core::name_prefix!(),
        "SUBSETALL([Tide].[Tide])} ON 1 FROM [Moorings]"
    ))
    .unwrap();
    let result = mdx::execute(&model, &q, mdx::MdxOptions::default(), &mdx::AllowAll).unwrap();
    let shape = |r: &CellsetResult| -> Vec<Vec<Vec<(String, i64, i64, i64)>>> {
        r.axes
            .iter()
            .map(|a| {
                a.tuples
                    .iter()
                    .map(|t| {
                        t.iter()
                            .map(|m| (m.unique_name.to_string(), m.ordinal, m.display_info, m.display_info_above))
                            .collect()
                    })
                    .collect()
            })
            .collect()
    };
    let before = shape(&result);
    assert_eq!(before[1].len(), 20_000);
    // (What the axes took with every member of every tuple written
    // out, as they were sent before: for the figure alone.)
    if std::env::var_os("SALTYDB_WIRE_SIZES").is_some() {
        #[derive(Serialize)]
        struct Whole {
            dimension: String,
            hierarchy: String,
            element: Option<ElementId>,
            name: String,
            unique_name: String,
            ordinal: i64,
            weight: f64,
            display_info: i64,
            display_info_above: i64,
            attributes_only: Option<Vec<String>>,
        }
        let whole: Vec<Vec<Vec<Whole>>> = result
            .axes
            .iter()
            .map(|a| {
                a.tuples
                    .iter()
                    .map(|t| {
                        t.iter()
                            .map(|m| Whole {
                                dimension: m.dimension.name().to_string(),
                                hierarchy: (&*m.hierarchy).into(),
                                element: m.element,
                                name: (&*m.name).into(),
                                unique_name: (&*m.unique_name).into(),
                                ordinal: m.ordinal,
                                weight: m.weight,
                                display_info: m.display_info,
                                display_info_above: m.display_info_above,
                                attributes_only: None,
                            })
                            .collect()
                    })
                    .collect()
            })
            .collect();
        let mut bytes = Vec::new();
        ciborium::into_writer(&whole, &mut bytes).unwrap();
        println!("the same with every member of every tuple written out: {} bytes", bytes.len());
    }
    let wire = WireCellset::from(result);
    assert_eq!(wire.axes[1].members.len(), 300, "each member once");
    let mut bytes = Vec::new();
    ciborium::into_writer(&wire.axes, &mut bytes).unwrap();
    // (Every member of every tuple written out in full, these axes were
    // 7.2 MB; 0.2 MB now.)
    assert!(bytes.len() < 400_000, "{} bytes for two axes", bytes.len());
    if std::env::var_os("SALTYDB_WIRE_SIZES").is_some() {
        println!("axes of 20,000 tuples of two members out of 300: {} bytes", bytes.len());
    }
    let back = wire.into_result(&model).unwrap();
    assert_eq!(shape(&back), before);
    // Rows that name a member the axis does not carry, or are cut short.
    let mut broken = WireCellset::from(mdx::execute(&model, &q, mdx::MdxOptions::default(), &mdx::AllowAll).unwrap());
    broken.axes[1].places[0] = 300;
    assert!(broken.into_result(&model).is_err());
    let mut short = WireCellset::from(mdx::execute(&model, &q, mdx::MdxOptions::default(), &mdx::AllowAll).unwrap());
    short.axes[1].places.pop();
    assert!(short.into_result(&model).is_err());
}

/// Nodes prove the secret to each other without sending it; a node
/// that does not know it is refused, and a node sent to an address
/// where something else answers gives nothing of it away (security M3).
#[test]
fn the_secret_is_proven_not_sent() {
    const SECRET: &str = "a-secret-nobody-guesses";
    let serve_one = |cluster: Arc<Cluster>| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut s = Wire::Plain(s);
            admit(&mut s, &cluster, Instant::now() + HANDSHAKE_DEADLINE)
        });
        (addr, t)
    };
    let reached = Cluster::new(handshake_config("a", SECRET));
    // A member with the secret.
    let (addr, t) = serve_one(reached.clone());
    let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert!(introduce(&mut s, &handshake_config("b", SECRET)).is_ok());
    assert!(t.join().unwrap());
    // A member with another secret: refused, and it learns so.
    let (addr, t) = serve_one(reached.clone());
    let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert!(matches!(
        introduce(&mut s, &handshake_config("b", "another-secret-entirely")),
        Err(Introduced::Refused(_))
    ));
    assert!(!t.join().unwrap());
    // The handshake of earlier releases (the secret as it is): refused.
    let (addr, t) = serve_one(reached.clone());
    let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    use ciborium::Value as C;
    let hello = C::Map(vec![(
        C::Text("Hello".into()),
        C::Map(vec![(C::Text("node".into()), C::Text("b".into())), (C::Text("secret".into()), C::Text(SECRET.into()))]),
    )]);
    let mut frame = vec![0u8; 4];
    ciborium::into_writer(&hello, &mut frame).unwrap();
    let len = (frame.len() - 4) as u32;
    frame[..4].copy_from_slice(&len.to_le_bytes());
    s.write_all(&frame).unwrap();
    assert!(!t.join().unwrap());

    // Something else answering: it hears the node's name and a random
    // number, and gets no proof of the secret.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let impostor = std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        let mut s = Wire::Plain(s);
        let mut heard = Vec::new();
        let greet = read_msg(&mut s).unwrap();
        heard.push(format!("{greet:?}"));
        write_msg(&mut s, &Msg::Prove { nonce: vec![7; 32], mac: vec![0; 32] }).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let mut rest = Vec::new();
        let _ = s.read_to_end(&mut rest);
        heard.push(String::from_utf8_lossy(&rest).into_owned());
        heard
    });
    let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert!(matches!(introduce(&mut s, &handshake_config("b", SECRET)), Err(Introduced::Refused(_))));
    drop(s);
    let heard = impostor.join().unwrap();
    assert!(heard[0].starts_with("Greet"), "{heard:?}");
    assert!(heard.iter().all(|h| !h.contains(SECRET)) && heard[1].is_empty(), "{heard:?}");

    // A connection that sends its handshake slowly is let go.
    let (addr, t) = serve_one(reached);
    let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
    let started = Instant::now();
    let dribble = std::thread::spawn(move || {
        for b in 64u32.to_le_bytes() {
            if s.write_all(&[b]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        s
    });
    assert!(!t.join().unwrap());
    assert!(started.elapsed() < HANDSHAKE_DEADLINE + Duration::from_secs(2), "{:?}", started.elapsed());
    drop(dribble.join().unwrap());
}

/// A shard's group is started once however many ask for it at once (a
/// node given a shard asked as the membership was applied and as the
/// first entry came: two groups wrote the same files, and one renamed
/// the other's vote away), and an entry for a shard the database does
/// not hold yet starts no group.
#[test]
fn a_group_is_started_once_and_only_for_a_shard_held() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("p").to_string_lossy().replace('\\', "/");
    let cfg = crate::config::Config::from_json(&format!(
        r#"{{"Cluster":{{"NodeId":"a","CatalogNode":"a","Secret":"0123456789abcdef","Shards":2,"Replicas":1,
                 "Nodes":[{{"Id":"a","Address":"127.0.0.1:1"}},{{"Id":"b","Address":"127.0.0.1:2"}}]}},
                "Databases":[{{"Name":"P","Storage":{{"DataDirectory":"{data}","SyncMode":"Never"}}}}]}}"#
    ))
    .unwrap();
    let held = cfg.cluster.as_ref().unwrap().local_shards();
    assert_eq!(held.len(), 1, "{held:?}");
    let (mine, other) = (held[0], 1 - held[0]);
    let registry = Arc::new(crate::server::Registry::open(&cfg).unwrap());
    let cluster = registry.cluster().unwrap().clone();
    let db = registry.get("P").unwrap().clone();
    let weak = Arc::downgrade(&registry);

    // The shard of another node: refused, nothing started.
    let Err(e) = raft_for(&weak, &cluster, "P", Some(other)) else { panic!("another node's shard started here") };
    assert!(e.to_string().contains("not held here yet"), "{e}");
    assert!(cluster.raft("P", Some(other)).is_none());

    // Its own shard, asked for by many at once: one group, which elects
    // itself (a vote saved) and keeps running.
    let dir_of = crate::raft::group_dir(&db, Some(mine));
    let gate = std::sync::Barrier::new(8);
    std::thread::scope(|s| {
        for _ in 0..8 {
            let (cluster, db, gate) = (&cluster, &db, &gate);
            s.spawn(move || {
                gate.wait();
                start_group(cluster, db, Some(mine), true).unwrap();
            });
        }
    });
    // (An entry for it now finds the group there.)
    drop(raft_for(&weak, &cluster, "P", Some(mine)).unwrap());
    assert_eq!(started_at(&dir_of), 1, "groups started on the same files");
    let raft = cluster.raft("P", Some(mine)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let m = raft.metrics().borrow_watched().clone();
        assert!(m.running_state.is_ok(), "{:?}", m.running_state);
        if m.current_leader == Some(cluster.me) {
            break;
        }
        assert!(Instant::now() < deadline, "no leader: {m:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(registry);
}

/// A read routed to the leader of a shard's group that finds this node
/// the leader (elected while the read was routed: a node started again
/// won its group back) is answered here: it went from member to member,
/// each naming this node, and gave up after the routing timeout with "no
/// leader". (Here the shard's only member; the cube asked for does not
/// exist, so the answer is the error this node's own handling gives.)
#[test]
fn a_read_routed_to_this_node_as_the_leader_is_answered_here() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("p").to_string_lossy().replace('\\', "/");
    let cfg = crate::config::Config::from_json(&format!(
        r#"{{"Cluster":{{"NodeId":"a","CatalogNode":"a","Secret":"0123456789abcdef","Shards":2,"Replicas":1,
                 "Nodes":[{{"Id":"a","Address":"127.0.0.1:1"}},{{"Id":"b","Address":"127.0.0.1:2"}}]}},
                "Databases":[{{"Name":"P","Storage":{{"DataDirectory":"{data}","SyncMode":"Never"}}}}]}}"#
    ))
    .unwrap();
    let mine = cfg.cluster.as_ref().unwrap().local_shards()[0];
    let registry = Arc::new(crate::server::Registry::open(&cfg).unwrap());
    let cluster = registry.cluster().unwrap().clone();
    let db = registry.get("P").unwrap().clone();
    // (As the peer service does when it starts.)
    *cluster.registry.lock() = Arc::downgrade(&registry);
    start_group(&cluster, &db, Some(mine), true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while cluster.leader_hint("P", Some(mine)) != Some(cluster.me) {
        assert!(Instant::now() < deadline, "no leader");
        std::thread::sleep(Duration::from_millis(10));
    }
    let started = Instant::now();
    let e = cluster
        .read_cells_from("P", mine, "Nowhere", saltydb_core::places::Places::one(&[0]), None)
        .unwrap_err()
        .to_string();
    let leaves = cluster.leaf_cells("P", mine, "Nowhere", vec![0]).unwrap_err().to_string();
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    for e in [e, leaves] {
        assert!(e.contains("Nowhere") && !e.contains("no leader"), "{e}");
    }
    drop(registry);
}

/// A transfer of a snapshot whose piece was being written when the
/// leader gave up waiting and began another is not put back over that
/// one: the later transfer goes on with its files, the earlier one is
/// given up and its files removed.
#[test]
fn a_transfer_written_while_another_began_does_not_give_that_one_up() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("p").to_string_lossy().replace('\\', "/");
    let cfg = crate::config::Config::from_json(&format!(
        r#"{{"Cluster":{{"NodeId":"a","CatalogNode":"a","Secret":"0123456789abcdef","Shards":2,"Replicas":1,
                 "Nodes":[{{"Id":"a","Address":"127.0.0.1:1"}},{{"Id":"b","Address":"127.0.0.1:2"}}]}},
                "Databases":[{{"Name":"P","Storage":{{"DataDirectory":"{data}","SyncMode":"Never"}}}}]}}"#
    ))
    .unwrap();
    let registry = Arc::new(crate::server::Registry::open(&cfg).unwrap());
    let cluster = registry.cluster().unwrap().clone();
    let groups = tempfile::tempdir().unwrap();
    let log = LogStore::open(groups.path(), saltydb_core::config::SyncMode::Never).unwrap();
    let transfer = |id: u64| {
        let data = log.receive_snapshot().unwrap();
        let files = (data.data_path().unwrap().to_path_buf(), data.parts_dir().unwrap().to_path_buf());
        Transfer { id, next: 4, data: Some(data), files, log: log.clone() }
    };
    let key = ("P".to_string(), Some(0));
    let (earlier, later) = (transfer(1), transfer(2));
    let (earlier_files, later_files) = (earlier.files.clone(), later.files.clone());
    // (The later one began, and wrote its first piece, while a piece of
    // the earlier one was being written.)
    cluster.receiving.lock().insert(key.clone(), later);
    let e = cluster.keep_receiving(key.clone(), earlier).unwrap_err().to_string();
    assert!(e.contains("given up for a later one"), "{e}");
    assert_eq!(cluster.receiving.lock().get(&key).map(|t| t.id), Some(2));
    assert!(later_files.0.exists(), "the later transfer's files are kept");
    assert!(!earlier_files.0.exists() && !earlier_files.1.exists(), "the earlier transfer's files are removed");
    // With none under way, a transfer is put back.
    cluster.receiving.lock().clear();
    assert!(!later_files.0.exists());
    cluster.keep_receiving(key.clone(), transfer(3)).unwrap();
    assert_eq!(cluster.receiving.lock().get(&key).map(|t| t.id), Some(3));
    cluster.receiving.lock().clear();
    drop(registry);
}

/// A group whose log holds entries until a snapshot's install is done
/// (its consensus runtime waits with them, minutes for a large shard)
/// refuses consensus messages at once: handed to it, each waited there
/// with a thread parked, as many as its leader tried again. The node
/// that stops refuses those entries without telling of a group stopped
/// by an error, and starts no group once it stops.
#[test]
fn a_group_waiting_for_an_install_refuses_messages_and_stops_quietly() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("p").to_string_lossy().replace('\\', "/");
    let cfg = crate::config::Config::from_json(&format!(
        r#"{{"Cluster":{{"NodeId":"a","CatalogNode":"a","Secret":"0123456789abcdef","Shards":2,"Replicas":1,
                 "Nodes":[{{"Id":"a","Address":"127.0.0.1:1"}},{{"Id":"b","Address":"127.0.0.1:2"}}]}},
                "Databases":[{{"Name":"P","Storage":{{"DataDirectory":"{data}","SyncMode":"Never"}}}}]}}"#
    ))
    .unwrap();
    let mine = cfg.cluster.as_ref().unwrap().local_shards()[0];
    let registry = Arc::new(crate::server::Registry::open(&cfg).unwrap());
    let cluster = registry.cluster().unwrap().clone();
    let db = registry.get("P").unwrap().clone();
    let weak = Arc::downgrade(&registry);
    start_group(&cluster, &db, Some(mine), true).unwrap();
    let raft = cluster.raft("P", Some(mine)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let applied = loop {
        let m = raft.metrics().borrow_watched().clone();
        if let Some(applied) = m.last_applied.filter(|_| m.current_leader == Some(cluster.me)) {
            break applied;
        }
        assert!(Instant::now() < deadline, "no leader: {m:?}");
        std::thread::sleep(Duration::from_millis(10));
    };
    let message = move || Msg::Append {
        db: "P".into(),
        group: Some(mine),
        req: AppendEntriesRequest {
            vote: openraft::Vote::new_committed(0, 9),
            prev_log_id: None,
            entries: Vec::new(),
            leader_commit: None,
        },
    };
    // (Taken at once while nothing is held.)
    assert!(handle(&weak, &cluster, message()).is_ok());

    // A purge during an install, and a write after it: held.
    let log = cluster.logs.lock().get(&("P".to_string(), Some(mine))).unwrap().clone();
    log.defer_a_purge(applied).unwrap();
    let r = raft.clone();
    cluster.handle.spawn(async move {
        let cmd = crate::raft::Cmd {
            timestamp_us: 1,
            ops: Vec::new(),
            shard: None,
            batch: Vec::new(),
            part: None,
            user: None,
        };
        let _ = r.client_write(cmd).await;
    });
    wait_for(|| log.holds_acks());
    // (Told by the flag kept beside the group, read without a lock.)
    let (_, held) = cluster.group("P", Some(mine)).unwrap();
    assert!(held.load(Ordering::Acquire));
    // Messages for it are refused at once, however many come (handed
    // to it, the first would wait as long as it does).
    let (tx, rx) = std::sync::mpsc::channel();
    let (w, c) = (weak.clone(), cluster.clone());
    std::thread::spawn(move || {
        let mut answers = Vec::new();
        for _ in 0..50 {
            let vote =
                Msg::Vote { db: "P".into(), group: Some(mine), req: VoteRequest::new(openraft::Vote::new(9, 9), None) };
            for m in [message(), vote] {
                answers.push(handle(&w, &c, m).map(|_| ()).map_err(|e| e.to_string()));
            }
        }
        let _ = tx.send(answers);
    });
    let answers = rx.recv_timeout(Duration::from_secs(5)).expect("a message handed to a waiting group waits with it");
    assert_eq!(answers.len(), 100);
    for a in answers {
        assert!(a.as_ref().is_err_and(|e| e.contains("until a snapshot's install is done")), "{a:?}");
    }

    // The node stops (its first steps): the entries held are refused,
    // the group ends with a storage error, and that is not told.
    cluster.stop.store(true, Ordering::Release);
    {
        let _starting = cluster.starting.lock();
        cluster.stop_logs();
    }
    assert!(!held.load(Ordering::Acquire), "a group that refused what it held still refuses messages");
    let name = group_name("P", Some(mine));
    wait_for(|| serve::WATCHED.lock().iter().any(|(n, _)| *n == name));
    assert!(serve::WATCHED.lock().iter().all(|(n, told)| *n != name || !told), "a group stopped at a stop was told");
    // No group is started once it stops.
    let dir_of = crate::raft::group_dir(&db, Some(1 - mine));
    assert!(start_group(&cluster, &db, Some(1 - mine), false).is_err());
    assert_eq!(started_at(&dir_of), 0, "a group started on a node that stops");
    cluster.stop.store(false, Ordering::Release);
    cluster.stop();
    drop(registry);
}

fn wait_for(what: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !what() {
        assert!(Instant::now() < deadline, "not in time");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A peer that has not shown the secret gets no more than a hello's
/// worth of memory: a larger first frame is refused before it is read.
#[test]
fn a_first_frame_is_small() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let sender = std::thread::spawn(move || {
        let mut s = Wire::Plain(TcpStream::connect(addr).unwrap());
        s.write_all(&((1u32 << 30) - 1).to_le_bytes()).unwrap();
        s
    });
    let (s, _) = listener.accept().unwrap();
    let mut s = Wire::Plain(s);
    let mut len = [0u8; 4];
    s.read_exact(&mut len).unwrap();
    let refused = read_frame_within(&mut s, len, MAX_HELLO);
    assert!(refused.is_err_and(|e| e.to_string().contains("frame too large")));
    drop(sender.join().unwrap());
}

/// A cluster of one node that leads its catalog and its shard, with a
/// cube `K` on the shard.
fn one_node_with_a_cube(dir: &std::path::Path) -> (Arc<crate::server::Registry>, Arc<Cluster>, Arc<Database>) {
    use saltydb_core::{ElementType, Op};
    let data = dir.join("p").to_string_lossy().replace('\\', "/");
    let cfg = crate::config::Config::from_json(&format!(
        r#"{{"Cluster":{{"NodeId":"a","CatalogNode":"a","Secret":"0123456789abcdef","Shards":1,"Replicas":1,
                 "Nodes":[{{"Id":"a","Address":"127.0.0.1:1"}}]}},
                "Databases":[{{"Name":"P","Storage":{{"DataDirectory":"{data}","SyncMode":"Never"}}}}]}}"#
    ))
    .unwrap();
    let registry = Arc::new(crate::server::Registry::open(&cfg).unwrap());
    let cluster = registry.cluster().unwrap().clone();
    let db = registry.get("P").unwrap().clone();
    // (As the peer service does when it starts.)
    *cluster.registry.lock() = Arc::downgrade(&registry);
    for group in [None, Some(0)] {
        start_group(&cluster, &db, group, true).unwrap();
    }
    wait_for(|| [None, Some(0)].iter().all(|g| cluster.raft("P", *g).is_some_and(|raft| cluster.is_leader(&raft))));
    let element = |dimension: &str| Op::AddElement {
        dimension: dimension.into(),
        hierarchy: String::new(),
        name: "x".into(),
        element_type: ElementType::Numeric,
    };
    db.execute(vec![Op::CreateDimension { name: "D".into() }, element("D")]).unwrap();
    db.execute(vec![Op::CreateDimension { name: "M".into() }, element("M")]).unwrap();
    db.execute(vec![Op::CreateCube { name: "K".into(), dimensions: vec!["D".into(), "M".into()] }]).unwrap();
    assert_eq!(db.model().cube("K").unwrap().shard(), 0);
    (registry, cluster, db)
}

/// A cube given up at a node that has come to lead the cube's shard and
/// has yet to take up what the leaders before it granted is given up once
/// that is done: the ownership was taken up afterwards, from the node that
/// had granted it, and held for the rest of its lease (fifteen seconds as
/// configured), with every writer of the cube waiting for a transaction
/// that had ended. (Here the taking up is under way when the cube is given
/// up, and takes the ownership up as another node tells it.)
#[test]
fn a_cube_given_up_at_a_new_leader_is_given_up_once_it_has_taken_the_ownerships_up() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, cluster, db) = one_node_with_a_cube(dir.path());
    let key = ("P".to_string(), 0);
    let term = cluster.raft("P", Some(0)).unwrap().metrics().borrow_watched().current_term;
    cluster.settled.lock().remove(&key);
    let one = cluster.settling.lock().entry(key.clone()).or_default().clone();
    let taking_up = one.lock();
    std::thread::scope(|s| {
        let given_up = s.spawn(|| cluster.unlock_local(&db, "K", 5).map(|_| ()));
        std::thread::sleep(Duration::from_millis(300));
        db.adopt_owners(0, &saltydb_core::ShardOwners { owned: vec![("K".to_string(), 5, 13_000)], ended: vec![] });
        cluster.settled.lock().insert(key.clone(), term);
        drop(taking_up);
        given_up.join().unwrap().unwrap();
    });
    assert_eq!(db.owners_of_shard(0), saltydb_core::ShardOwners::default());
    drop(registry);
}

/// A node that comes to lead a shard takes up what its transactions own
/// at the shard's leader, not what its own copy of the shard has owned
/// (that is held there already): a transaction that let go of its cube
/// while the other nodes were asked got it back for a lease (fifteen
/// seconds as configured), and every writer of the cube waited for a
/// transaction that had ended.
#[test]
fn a_cube_let_go_while_a_new_leader_asks_the_other_nodes_stays_let_go() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, cluster, db) = one_node_with_a_cube(dir.path());
    let c = db.model().cube("K").unwrap().clone();
    db.own_cube(&c, 5, Duration::ZERO, None).unwrap();
    assert_eq!(db.owners_of_shard(0).owned, vec![("K".to_string(), 5, 15_000)]);
    cluster.take_up_owners(&db, 0, || {
        db.release_cube(&c, 5);
        Vec::new()
    });
    assert_eq!(db.owners_of_shard(0), saltydb_core::ShardOwners::default());
    drop(registry);
}

/// Regression [Sec-S5]: a peer connection that stalls mid-frame after the
/// first length byte is dropped within the frame read timeout instead of
/// parking a peer thread indefinitely.
#[test]
fn a_peer_stalled_mid_frame_after_first_byte_is_dropped() {
    const SECRET: &str = "a-secret-nobody-guesses";
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("p").to_string_lossy().replace('\\', "/");
    let cfg = crate::config::Config::from_json(&format!(
        r#"{{"Cluster":{{"NodeId":"a","CatalogNode":"a","Secret":"{SECRET}","Shards":1,"Replicas":1,
                 "Nodes":[{{"Id":"a","Address":"127.0.0.1:1"}},{{"Id":"b","Address":"127.0.0.1:2"}}]}},
                "Databases":[{{"Name":"P","Storage":{{"DataDirectory":"{data}","SyncMode":"Never"}}}}]}}"#
    ))
    .unwrap();
    let registry = Arc::new(crate::server::Registry::open(&cfg).unwrap());
    let cluster = registry.cluster().unwrap().clone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let weak = Arc::downgrade(&registry);
    let c = cluster.clone();
    let handshakes = Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let peers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let peers2 = peers.clone();
    let server = std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        serve_with_timeout(s, None, weak, c, handshakes, peers2, Duration::from_millis(250));
    });

    let mut client = Wire::Plain(TcpStream::connect(addr).unwrap());
    client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert!(introduce(&mut client, &handshake_config("b", SECRET)).is_ok());
    // Send only 1 byte of the 4-byte length prefix and stall completely.
    client.write_all(&[16u8]).unwrap();
    let started = Instant::now();
    server.join().expect("peer server thread terminated on mid-frame stall");
    assert!(started.elapsed() < Duration::from_secs(2), "stalled too long: {:?}", started.elapsed());
    assert_eq!(peers.load(Ordering::Acquire), 0);
    drop(client);
    drop(registry);
}
