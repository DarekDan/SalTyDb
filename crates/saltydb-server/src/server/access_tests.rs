use super::*;
use tower::ServiceExt;

/// What a test's subscriber writes.
#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Written {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Written {
    type Writer = Written;
    fn make_writer(&'a self) -> Written {
        self.clone()
    }
}

/// The access line of a request names its user once it is known, and
/// none before (security R3).
#[test]
fn the_access_line_names_the_user() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let mut db = crate::config::DatabaseConfig::in_dir("db", dir.path().to_path_buf());
    db.storage.sync_mode = saltydb_core::config::SyncMode::Never;
    db.security.mode = crate::config::SecurityMode::Basic;
    db.security.admin_password = "admin-password".into();
    let registry = Arc::new(Registry::open(&Config { databases: vec![db], ..Config::default() }).unwrap());
    let app = crate::router(registry);
    let written = Written::default();
    let subscriber = tracing_subscriber::fmt().with_writer(written.clone()).with_ansi(false).finish();
    let basic = |pw: &str| format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("Admin:{pw}")));
    tracing::subscriber::with_default(subscriber, || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            for pw in ["admin-password", "wrong"] {
                let request = Request::builder()
                    .uri("/api/v1/Cubes")
                    .header(header::AUTHORIZATION, basic(pw))
                    .body(AxumBody::empty())
                    .unwrap();
                let _ = app.clone().oneshot(request).await.unwrap();
            }
        });
    });
    let text = String::from_utf8(written.0.lock().clone()).unwrap();
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("saltydb::http")).collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[0].contains("user=\"Admin\"") || lines[0].contains("user=Admin"), "{}", lines[0]);
    assert!(lines[0].contains("status=200"), "{}", lines[0]);
    assert!(lines[1].contains("user=\"\"") || lines[1].contains("user= "), "{}", lines[1]);
    assert!(lines[1].contains("status=401"), "{}", lines[1]);
}

/// The client behind trusted proxies: the last address of
/// `X-Forwarded-For` no trusted proxy has; the header is not read from
/// a sender that is no trusted proxy (security M10).
#[test]
fn the_client_is_found_behind_trusted_proxies() {
    let trusted: Vec<Network> =
        ["10.0.0.0/8", "192.0.2.1", "fd00::/8"].iter().filter_map(|n| Network::parse(n)).collect();
    assert_eq!(trusted.len(), 3);
    for bad in ["10.0.0.0/33", "proxy", "::/129", "10.0.0.1/x"] {
        assert!(Network::parse(bad).is_none(), "{bad}");
    }
    let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
    let with = |forwarded: &[&str]| {
        let mut h = HeaderMap::new();
        for f in forwarded {
            h.append("x-forwarded-for", HeaderValue::from_str(f).unwrap());
        }
        h
    };
    let client = |peer: &str, forwarded: &[&str]| client_address(ip(peer), &with(forwarded), &trusted);
    assert_eq!(client("10.1.1.1", &["198.51.100.7"]), ip("198.51.100.7"));
    assert_eq!(client("10.1.1.1", &["6.6.6.6, 198.51.100.7, 10.2.2.2"]), ip("198.51.100.7"));
    assert_eq!(client("10.1.1.1", &["6.6.6.6", "198.51.100.7, 192.0.2.1"]), ip("198.51.100.7"));
    assert_eq!(client("::ffff:10.1.1.1", &["198.51.100.7"]), ip("198.51.100.7"));
    assert_eq!(client("fd12::1", &["2001:db8::5"]), ip("2001:db8::5"));
    // Not from a trusted proxy: the header is anyone's word.
    assert_eq!(client("203.0.113.9", &["198.51.100.7"]), ip("203.0.113.9"));
    // No header, or one that is no address: the proxy, or the hop before.
    assert_eq!(client("10.1.1.1", &[]), ip("10.1.1.1"));
    assert_eq!(client("10.1.1.1", &["198.51.100.7, unknown"]), ip("10.1.1.1"));
    assert_eq!(client("10.1.1.1", &["10.3.3.3"]), ip("10.3.3.3"));
    assert!(Network::parse("0.0.0.0/0").unwrap().holds(ip("8.8.8.8")));
}
