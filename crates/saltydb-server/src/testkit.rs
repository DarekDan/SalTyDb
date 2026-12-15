//! A server started inside a test (the `test-support` feature: the tests
//! of this crate and of the port tool, which each wrote this out).

use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;

use crate::config::Config;
use crate::config::DatabaseConfig;
use saltydb_core::config::SyncMode;

use crate::{router, Registry};

/// A server answering on a port of this machine, for as long as the test
/// process lives.
pub struct Served {
    pub port: u16,
    pub registry: Arc<Registry>,
}

impl Served {
    /// `http://127.0.0.1:<port>`.
    pub fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The service root of a server of one database:
    /// `http://127.0.0.1:<port>/api/v1`.
    pub fn api(&self) -> String {
        format!("{}/api/v1", self.origin())
    }
}

/// Opens the databases of a configuration and serves them on a port the
/// system picks (bound here and handed to the server: no other program can
/// take it in between).
pub fn serve(config: &Config) -> Served {
    let registry = Arc::new(Registry::open(config).expect("the test's databases open"));
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port of this machine");
    let port = listener.local_addr().expect("the listener's address").port();
    listener.set_nonblocking(true).expect("a listener that does not block");
    let app = router(registry.clone());
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("a runtime").block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("the listener, for the runtime");
            // (The server's own accept loop, as the program serves.)
            crate::serve::serve(
                listener,
                app,
                std::time::Duration::from_secs(30),
                std::future::pending(),
                crate::serve::Grace::unbounded(),
            )
            .await;
        });
    });
    Served { port, registry }
}

/// What the bodies of every user's requests hold of their shares together
/// (`Server.UserRequestBodiesMemoryMb`), in bytes: 0 once no request with
/// a counted body is left (a share not given back would keep its user
/// from sending a large body for good).
pub fn request_bodies_held(registry: &Registry) -> usize {
    registry.request_bodies_held()
}

/// Serves one database kept in `dir`, its log not synced (a test's data
/// need not outlive it), as `tune` changes its configuration.
pub fn serve_database(name: &str, dir: &Path, tune: impl FnOnce(&mut DatabaseConfig)) -> Served {
    let mut db = DatabaseConfig::in_dir(name, dir.to_path_buf());
    db.storage.sync_mode = SyncMode::Never;
    tune(&mut db);
    serve(&Config { databases: vec![db], ..Config::default() })
}

/// A port nothing listens on at the moment, for what must be told a port
/// before it binds one (the nodes of a cluster name each other's). Another
/// program can take it before the test does: bind a listener and pass it
/// on (see [`serve`]) wherever that is possible.
///
/// No port is given twice in a process, and none from the range the system
/// gives to outgoing connections and to listeners that ask for any port.
/// (It was a port the system chose, let go of at once: two tests running
/// side by side were given the same one, or a connection of another test
/// took it as its own end, and the nodes of two test clusters, named alike,
/// then spoke to each other.)
///
/// Nor is a port given to two test processes alive at once: the ports come
/// in blocks, and a process takes a block by locking a file of the system's
/// temporary folder that stays locked until it exits (two copies of one
/// test program, run side by side from two working copies, were each given
/// a port the other's node had been told and had not yet bound, and their
/// clusters joined).
pub fn free_port() -> u16 {
    use std::sync::Mutex;
    const FIRST: u32 = 10_000;
    const BLOCK: u32 = 100;
    const BLOCKS: u32 = 200;
    struct Ports {
        /// The lock files of the blocks taken, held for the process's life.
        held: Vec<std::fs::File>,
        /// The next port of the block taken last, and the end of it.
        next: u32,
        end: u32,
        /// The next block to try, and how many were tried.
        block: u32,
        tried: u32,
    }
    static PORTS: Mutex<Option<Ports>> = Mutex::new(None);
    let mut guard = PORTS.lock().unwrap_or_else(|e| e.into_inner());
    // (Each process starts at a place of its own: fewer blocks are found
    // taken on the way. `SALTYDB_TEST_PORT_BLOCK` names the place, for the
    // test of this.)
    let ports = guard.get_or_insert_with(|| Ports {
        held: Vec::new(),
        next: 0,
        end: 0,
        block: std::env::var("SALTYDB_TEST_PORT_BLOCK")
            .ok()
            .and_then(|b| b.parse().ok())
            .unwrap_or_else(|| std::process::id().wrapping_mul(2_654_435_761) % BLOCKS),
        tried: 0,
    });
    let dir = std::env::temp_dir().join("saltydb-test-ports");
    loop {
        while ports.next < ports.end {
            let port = ports.next as u16;
            ports.next += 1;
            if TcpListener::bind(("127.0.0.1", port)).is_ok() {
                return port;
            }
        }
        assert!(ports.tried < BLOCKS, "no block of ports is free of other test processes");
        let block = ports.block % BLOCKS;
        ports.block += 1;
        ports.tried += 1;
        let _ = std::fs::create_dir_all(&dir);
        let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{block}.lock")))
        else {
            continue;
        };
        if file.try_lock().is_ok() {
            ports.held.push(file);
            ports.next = FIRST + block * BLOCK;
            ports.end = ports.next + BLOCK;
        }
    }
}

/// The secret of the test clusters of this process: its own, so that the
/// nodes of two test processes never admit each other, whatever ports they
/// were told.
pub fn cluster_secret() -> &'static str {
    use std::sync::OnceLock;
    static SECRET: OnceLock<String> = OnceLock::new();
    SECRET.get_or_init(|| {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        // (A stack address differs from run to run too.)
        let here = &nanos as *const u128 as usize;
        format!("test-cluster-{:x}-{nanos:x}-{here:x}", std::process::id())
    })
}

/// HTTP for the tests: no proxy is taken from the environment; any method
/// name is sent; an answer of 400 or more is an error
/// (`ureq::Error::StatusCode`) except through `send` and `request`, where
/// every status is an answer; a body is read whole however large; what a
/// URI may not hold is percent-encoded (`encoded`).
pub mod http {
    use std::borrow::Cow;
    use std::sync::OnceLock;

    use ureq::typestate::{WithBody, WithoutBody};
    use ureq::RequestBuilder;

    pub type Response = ureq::http::Response<ureq::Body>;

    /// The settings of the tests' agents, to add to.
    pub fn config() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
        ureq::Agent::config_builder().proxy(None).allow_non_standard_methods(true)
    }

    /// `url` with what a URI may not hold percent-encoded (spaces, quotes,
    /// braces, bytes past ASCII), as a browser sends it; what is encoded
    /// already is left as it is.
    pub fn encoded(url: &str) -> Cow<'_, str> {
        let keep = |b: u8| b.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(&b);
        if url.bytes().all(keep) {
            return Cow::Borrowed(url);
        }
        let mut out = String::with_capacity(url.len() + 16);
        for b in url.bytes() {
            if keep(b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        Cow::Owned(out)
    }

    /// The longest URI the HTTP client takes (the `http` crate's bound).
    pub const LONGEST_URI: usize = u16::MAX as usize - 1;

    /// A request written straight to the socket (plain HTTP only), for what
    /// the HTTP client cannot send, such as a URI past `LONGEST_URI`: the
    /// status and the body (`Connection: close`, so read to the end).
    pub fn raw(
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> std::io::Result<(u16, String)> {
        use std::io::{Read, Write};
        let bad = || std::io::Error::other(format!("not a plain HTTP address: {}", &url[..url.len().min(80)]));
        let rest = url.strip_prefix("http://").ok_or_else(bad)?;
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let mut sock = std::net::TcpStream::connect(host)?;
        sock.set_read_timeout(Some(std::time::Duration::from_secs(60)))?;
        let mut head = format!("{method} {} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n", encoded(path));
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        let body = body.unwrap_or_default();
        head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
        sock.write_all(head.as_bytes())?;
        sock.write_all(body)?;
        let mut answer = Vec::new();
        // (A server that closes the connection on a request it refuses may
        // reset it: what was read is the answer.)
        if let Err(e) = sock.read_to_end(&mut answer) {
            if answer.is_empty() {
                return Err(e);
            }
        }
        let text = String::from_utf8_lossy(&answer);
        let (head, body) = text.split_once("\r\n\r\n").ok_or_else(|| std::io::Error::other("no answer"))?;
        let status =
            head.split(' ').nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| std::io::Error::other("no status"))?;
        let chunked = head.lines().any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding: chunked"));
        Ok((status, if chunked { unchunked(body) } else { body.to_string() }))
    }

    /// A chunked body put back together.
    fn unchunked(mut body: &str) -> String {
        let mut out = String::new();
        while let Some((size, rest)) = body.split_once("\r\n") {
            let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
            if n == 0 || rest.len() < n {
                break;
            }
            out.push_str(&rest[..n]);
            body = rest[n..].trim_start_matches("\r\n");
        }
        out
    }

    /// A new agent with the tests' settings.
    pub fn agent() -> ureq::Agent {
        config().build().new_agent()
    }

    /// An agent that trusts `cert` alone (the tests' HTTPS servers).
    pub fn trusting(cert: &[u8]) -> ureq::Agent {
        config().tls_config(tls_trusting(cert)).build().new_agent()
    }

    /// The TLS settings that trust `cert` alone.
    pub fn tls_trusting(cert: &[u8]) -> ureq::tls::TlsConfig {
        let root = ureq::tls::Certificate::from_der(cert).to_owned();
        ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .root_certs(ureq::tls::RootCerts::from([root]))
            .unversioned_rustls_crypto_provider(std::sync::Arc::new(crate::tls::crypto_provider()))
            .build()
    }

    fn shared() -> &'static ureq::Agent {
        static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
        AGENT.get_or_init(agent)
    }

    pub fn get(url: &str) -> RequestBuilder<WithoutBody> {
        shared().get(encoded(url).as_ref())
    }
    pub fn delete(url: &str) -> RequestBuilder<WithoutBody> {
        shared().delete(encoded(url).as_ref())
    }
    pub fn post(url: &str) -> RequestBuilder<WithBody> {
        shared().post(encoded(url).as_ref())
    }
    pub fn put(url: &str) -> RequestBuilder<WithBody> {
        shared().put(encoded(url).as_ref())
    }
    pub fn patch(url: &str) -> RequestBuilder<WithBody> {
        shared().patch(encoded(url).as_ref())
    }

    /// A request by the name of its method on the shared agent.
    pub fn send(
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Response, ureq::Error> {
        request(shared(), method, url, headers, body)
    }

    /// A request by the name of its method, with `headers` and `body`;
    /// every status is an answer.
    pub fn request(
        agent: &ureq::Agent,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Response, ureq::Error> {
        let url = encoded(url);
        let url = url.as_ref();
        let mut req = ureq::http::Request::builder().method(method).uri(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        match (method, body) {
            // (A body on these is sent only when asked for by name.)
            ("GET" | "DELETE" | "HEAD" | "OPTIONS", Some(b)) => {
                let mut with = match method {
                    "GET" => agent.get(url),
                    "DELETE" => agent.delete(url),
                    "HEAD" => agent.head(url),
                    _ => agent.options(url),
                }
                .force_send_body();
                for (k, v) in headers {
                    with = with.header(*k, *v);
                }
                with.config().http_status_as_error(false).build().send(b)
            }
            (_, Some(b)) => {
                let req = req.body(b).map_err(ureq::Error::Http)?;
                agent.run(agent.configure_request(req).http_status_as_error(false).build())
            }
            (_, None) => {
                let req = req.body(()).map_err(ureq::Error::Http)?;
                agent.run(agent.configure_request(req).http_status_as_error(false).build())
            }
        }
    }

    /// What the tests read of an answer.
    pub trait Answered {
        /// The body as text, whole.
        fn into_string(self) -> std::io::Result<String>;
        /// The body, whole.
        fn into_bytes(self) -> std::io::Result<Vec<u8>>;
        /// The body as it comes.
        fn into_reader(self) -> ureq::BodyReader<'static>;
        /// A header's value, when it is text.
        fn header(&self, name: &str) -> Option<&str>;
        /// The content type without its parameters.
        fn content_type(&self) -> &str;
        /// The names of the headers.
        fn headers_names(&self) -> Vec<String>;
        /// The status as a number.
        fn code(&self) -> u16;
    }

    impl Answered for Response {
        fn into_string(self) -> std::io::Result<String> {
            self.into_body().with_config().limit(u64::MAX).read_to_string().map_err(std::io::Error::other)
        }
        fn into_bytes(self) -> std::io::Result<Vec<u8>> {
            self.into_body().with_config().limit(u64::MAX).read_to_vec().map_err(std::io::Error::other)
        }
        fn into_reader(self) -> ureq::BodyReader<'static> {
            self.into_body().into_reader()
        }
        fn header(&self, name: &str) -> Option<&str> {
            self.headers().get(name).and_then(|v| v.to_str().ok())
        }
        fn content_type(&self) -> &str {
            self.header("content-type").map_or("", |t| t.split(';').next().unwrap_or_default().trim())
        }
        fn headers_names(&self) -> Vec<String> {
            self.headers().keys().map(|k| k.as_str().to_string()).collect()
        }
        fn code(&self) -> u16 {
            self.status().as_u16()
        }
    }
}
