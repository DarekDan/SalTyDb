use super::*;
use http_body_util::BodyExt;
use std::io::Read;

/// Writes leave a quarter of the request threads to reads.
#[test]
fn writes_hold_three_quarters_of_the_request_threads() {
    assert_eq!((write_threads(2048), write_threads(16), write_threads(0)), (1536, 12, 12));
}

fn body_of(resp: Response<AxumBody>) -> (Option<String>, Vec<u8>) {
    let encoding = resp.headers().get(header::CONTENT_ENCODING).map(|v| v.to_str().unwrap().to_string());
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let bytes = rt.block_on(async { resp.into_body().collect().await.unwrap().to_bytes().to_vec() });
    (encoding, bytes)
}

/// A body held in memory and sent as it is goes into the response
/// where it is: text and bytes are moved, not copied (a reply's body
/// and its copy were held together).
#[test]
fn a_held_body_is_moved_into_the_response() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let first_chunk =
        |resp: Response<AxumBody>| rt.block_on(async { resp.into_body().collect().await.unwrap().to_bytes() });
    let bytes = vec![7u8; 1 << 20];
    let at = bytes.as_ptr();
    let sent = first_chunk(response_with(Reply::new(200, crate::rest::Body::Bytes(bytes)), None));
    assert_eq!((sent.as_ptr(), sent.len()), (at, 1 << 20));
    let text = "x".repeat(1 << 20);
    let at = text.as_ptr();
    // (Asked for compressed, but not worth compressing: sent as it is.)
    let small = "y".repeat(100);
    let small_at = small.as_ptr();
    let sent = first_chunk(response_with(Reply::new(200, crate::rest::Body::Text(text)), None));
    assert_eq!((sent.as_ptr(), sent.len()), (at, 1 << 20));
    let sent = first_chunk(response_with(Reply::new(200, crate::rest::Body::Text(small)), Some(Coding::Gzip)));
    assert_eq!((sent.as_ptr(), &sent[..]), (small_at, "y".repeat(100).as_bytes()));
    // A kept result (an asynchronous one) is sent where it is, and
    // stays whole.
    let kept = keep(Reply::new(200, crate::rest::Body::Text("z".repeat(1 << 20))));
    let sent = first_chunk(response_of_kept(&kept, None));
    assert_eq!((sent.as_ptr(), sent.len()), (kept.bytes.as_ptr(), 1 << 20));
    assert_eq!(kept.bytes, "z".repeat(1 << 20).as_bytes());
}

fn unpacked(bytes: &[u8], coding: &str) -> Vec<u8> {
    let mut out = Vec::new();
    match coding {
        "gzip" => flate2::read::GzDecoder::new(bytes).read_to_end(&mut out).unwrap(),
        _ => brotli::Decompressor::new(bytes, 1 << 16).read_to_end(&mut out).unwrap(),
    };
    out
}

/// Compressed bodies unpack to what is sent without compression, for
/// bodies held in memory and for streamed ones, in each coding; small
/// bodies and clients that did not ask are left alone.
#[test]
fn compressed_bodies_unpack_to_the_plain_ones() {
    let rows: Vec<serde_json::Value> =
        (0..5000).map(|i| serde_json::json!({ "Ordinal": i, "Value": i as f64 * 1.5 })).collect();
    let held = Reply::json(200, serde_json::json!({ "value": rows }));
    let plain = held.body_bytes();
    for coding in [Coding::Gzip, Coding::Brotli(1)] {
        let (encoding, bytes) = body_of(response_with(held.clone(), Some(coding)));
        assert_eq!(encoding.as_deref(), Some(coding.name()));
        assert!(bytes.len() * 3 < plain.len(), "{coding:?}: {} of {}", bytes.len(), plain.len());
        assert_eq!(unpacked(&bytes, coding.name()), plain);

        let produced = plain.clone();
        let streamed = Reply::new(
            200,
            crate::rest::Body::Stream(Arc::new(move |w: &mut dyn std::io::Write| {
                produced.chunks(700).try_for_each(|c| w.write_all(c))
            })),
        );
        let (encoding, bytes) = body_of(response_with(streamed.clone(), Some(coding)));
        assert_eq!(encoding.as_deref(), Some(coding.name()));
        assert_eq!(unpacked(&bytes, coding.name()), plain);
        assert_eq!(body_of(response_with(streamed.clone(), None)), (None, plain.clone()));

        let small = Reply::json(200, serde_json::json!({ "Name": "x" }));
        assert_eq!(body_of(response_with(small.clone(), Some(coding))), (None, small.body_bytes()));
    }
    assert_eq!(body_of(response_with(held.clone(), None)), (None, plain));
}

/// A streamed body whose writing fails ends in an error, compressed or
/// not: the client is not left with what looks like a whole answer (a
/// failed part of a batch came out as `null` under its success status:
/// architecture A7).
#[test]
fn a_streamed_body_that_fails_ends_in_an_error() {
    let streamed = Reply::new(
        200,
        crate::rest::Body::Stream(Arc::new(|w: &mut dyn std::io::Write| {
            w.write_all(b"{\"value\":[1,")?;
            Err(std::io::Error::other("the cells could not be read"))
        })),
    );
    for coding in [None, Some(Coding::Gzip), Some(Coding::Brotli(1))] {
        let resp = response_with(streamed.clone(), coding);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let read = rt.block_on(async { resp.into_body().collect().await });
        assert!(read.is_err(), "{coding:?}: the body ended as if it were whole");
    }
}

/// A streamed body is written on one of the runtime's threads for work
/// that blocks, which are bounded, not on a thread made for it (one
/// more thread per request, and nothing bounded them: architecture
/// A9); outside a runtime, on a thread of its own.
#[test]
fn a_streamed_body_is_written_on_a_request_thread() {
    let wrote_on = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let streamed = {
        let wrote_on = wrote_on.clone();
        Reply::new(
            200,
            crate::rest::Body::Stream(Arc::new(move |w: &mut dyn std::io::Write| {
                wrote_on.lock().unwrap().push(std::thread::current().name().unwrap_or("").to_string());
                w.write_all(b"[1,2,3]")
            })),
        )
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(2)
        .thread_name("request-thread")
        .enable_all()
        .build()
        .unwrap();
    for _ in 0..8 {
        let bytes = rt.block_on(async {
            tokio::spawn({
                let resp = response_with(streamed.clone(), None);
                async move { resp.into_body().collect().await.unwrap().to_bytes().to_vec() }
            })
            .await
            .unwrap()
        });
        assert_eq!(bytes, b"[1,2,3]");
    }
    assert_eq!(*wrote_on.lock().unwrap(), vec!["request-thread".to_string(); 8]);
    wrote_on.lock().unwrap().clear();
    assert_eq!(body_of(response_with(streamed.clone(), None)).1, b"[1,2,3]");
    assert_eq!(*wrote_on.lock().unwrap(), ["saltydb-stream"]);
}

/// A streamed body past `BESIDE_FROM_BYTES` is compressed on a thread
/// beside the one that writes it and unpacks to the same bytes; a body
/// nobody reads to its end leaves no compressing thread behind.
#[test]
fn a_large_streamed_body_is_compressed_beside_its_writer() {
    let plain: Vec<u8> =
        (0..400_000u32).flat_map(|i| format!("{{\"Ordinal\":{i},\"Value\":{}}},", i % 977).into_bytes()).collect();
    assert!(plain.len() > 4 * BESIDE_FROM_BYTES);
    let produced = plain.clone();
    let streamed = Reply::new(
        200,
        crate::rest::Body::Stream(Arc::new(move |w: &mut dyn std::io::Write| {
            produced.chunks(700).try_for_each(|c| w.write_all(c))
        })),
    );
    for coding in [Coding::Gzip, Coding::Brotli(1)] {
        let (encoding, bytes) = body_of(response_with(streamed.clone(), Some(coding)));
        assert_eq!(encoding.as_deref(), Some(coding.name()));
        assert!(unpacked(&bytes, coding.name()) == plain, "{coding:?}");
        // The client gone before the body's end.
        drop(response_with(streamed.clone(), Some(coding)));
    }
    let t = std::time::Instant::now();
    while BESIDE.load(Ordering::Acquire) != 0 {
        assert!(t.elapsed().as_secs() < 20, "a compressing thread was left running");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn accept_encoding_is_read() {
    let with = |v: &str| {
        let mut h = axum::http::HeaderMap::new();
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_str(v).unwrap());
        response_coding(&h, 1).map(Coding::name)
    };
    assert_eq!(with("gzip"), Some("gzip"));
    assert_eq!(with("gzip, deflate, br"), Some("br"));
    assert_eq!(with("deflate, GZIP;q=0.8, br;q=0.5"), Some("gzip"));
    assert_eq!(with("br;q=0, gzip"), Some("gzip"));
    assert_eq!(with("*"), Some("br"));
    assert_eq!(with("*, br;q=0"), Some("gzip"));
    assert_eq!(with("br"), Some("br"));
    assert_eq!(with("deflate"), None);
    assert_eq!(with("gzip;q=0"), None);
    assert_eq!(with("identity"), None);
    assert_eq!(response_coding(&axum::http::HeaderMap::new(), 1), None);
}

/// What compressing costs (`--ignored --nocapture`).
#[test]
#[ignore = "performance measurement"]
fn compression_speed() {
    let rows: Vec<serde_json::Value> = (0..1_000_000)
        .map(|i| serde_json::json!({ "Ordinal": i, "Value": ((i * 7919) % 100_003) as f64 + 0.5 }))
        .collect();
    let reply = Reply::json(200, serde_json::json!({ "value": rows }));
    let plain = reply.body_bytes();
    // Brotli's levels on the body alone.
    for quality in [0, 1, 2, 4, 5] {
        let t = std::time::Instant::now();
        let mut z = brotli::CompressorWriter::new(Vec::new(), 1 << 16, quality, BROTLI_WINDOW);
        std::io::Write::write_all(&mut z, &plain).unwrap();
        let packed = z.into_inner();
        println!("brotli {quality}: {:.1} MB in {:?}", packed.len() as f64 / 1e6, t.elapsed());
    }
    for level in 1..=6 {
        let t = std::time::Instant::now();
        let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(level));
        std::io::Write::write_all(&mut z, &plain).unwrap();
        println!("gzip {level}: {:.1} MB in {:?}", z.finish().unwrap().len() as f64 / 1e6, t.elapsed());
    }
    for coding in [Coding::Gzip, Coding::Brotli(1)] {
        let t = std::time::Instant::now();
        let (_, packed) = body_of(response_with(reply.clone(), Some(coding)));
        let took = t.elapsed();
        println!(
            "{coding:?}: {:.1} MB to {:.1} MB in {took:?} ({:.0} MB/s, serialization included)",
            plain.len() as f64 / 1e6,
            packed.len() as f64 / 1e6,
            plain.len() as f64 / 1e6 / took.as_secs_f64()
        );
    }
}
