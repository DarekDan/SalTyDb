//! The connection between two nodes of a cluster: plain TCP, or TLS with
//! both sides showing a certificate (`Cluster.Tls`; security M3, regulatory
//! R7).
//!
//! Every node has a certificate that names its node id, signed by the
//! cluster's own certificate authority (`saltydb --issue-node-certificate`
//! makes both). A node that
//! connects checks that the certificate it is shown names the node it meant
//! to reach; a node that is reached checks that the certificate names the
//! node the other side says it is. A certificate taken from one node lets
//! nobody be another.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::ClusterTlsConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};

/// A connection to another node.
pub(crate) enum Wire {
    Plain(TcpStream),
    Client(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
    Server(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>),
}

impl Wire {
    fn tcp(&self) -> &TcpStream {
        match self {
            Wire::Plain(s) => s,
            Wire::Client(s) => &s.sock,
            Wire::Server(s) => &s.sock,
        }
    }

    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.tcp().set_read_timeout(timeout)
    }

    /// Whether a connection kept for reuse is still open: the other side has
    /// not closed it (a node that restarted) and has sent nothing unasked.
    pub(crate) fn still_open(&self) -> bool {
        let s = self.tcp();
        if s.set_nonblocking(true).is_err() {
            return false;
        }
        let open = matches!(s.peek(&mut [0u8; 1]), Err(e) if e.kind() == ErrorKind::WouldBlock);
        s.set_nonblocking(false).is_ok() && open
    }

    /// Whether the node at the other end of a connection that reached this
    /// node may call itself `node`: over TLS, its certificate names it (a
    /// plain connection shows nothing; the handshake of the secret is all).
    pub(crate) fn names(&self, node: &str) -> bool {
        match self {
            Wire::Plain(_) | Wire::Client(_) => true,
            Wire::Server(s) => {
                let Some(cert) = s.conn.peer_certificates().and_then(|c| c.first()) else { return false };
                let Ok(name) = ServerName::try_from(node.to_string()) else { return false };
                rustls::server::ParsedCertificate::try_from(cert)
                    .is_ok_and(|parsed| rustls::client::verify_server_name(&parsed, &name).is_ok())
            }
        }
    }
}

impl Read for Wire {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Wire::Plain(s) => s.read(buf),
            Wire::Client(s) => s.read(buf),
            Wire::Server(s) => s.read(buf),
        }
    }
}

impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Wire::Plain(s) => s.write(buf),
            Wire::Client(s) => s.write(buf),
            Wire::Server(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Wire::Plain(s) => s.flush(),
            Wire::Client(s) => s.flush(),
            Wire::Server(s) => s.flush(),
        }
    }
}

/// What a node speaks TLS to the others with.
pub(crate) struct PeerTls {
    client: Arc<rustls::ClientConfig>,
    server: Arc<rustls::ServerConfig>,
}

fn bad(what: &str, file: &str, e: impl std::fmt::Display) -> String {
    format!("Cluster.Tls: cannot read the {what} '{file}': {e}")
}

fn certificates(what: &str, file: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(file)
        .map_err(|e| bad(what, file, e))?
        .collect::<Result<_, _>>()
        .map_err(|e| bad(what, file, e))?;
    if certs.is_empty() {
        return Err(format!("Cluster.Tls: the {what} '{file}' holds no certificate"));
    }
    Ok(certs)
}

impl PeerTls {
    /// Reads a node's certificate, key and the cluster's certificate
    /// authority; `node` is this node's id, which its certificate must name
    /// (said at start, not at the first connection another node refuses).
    pub(crate) fn load(cfg: &ClusterTlsConfig, node: &str) -> Result<PeerTls, String> {
        let chain = certificates("certificate file", &cfg.certificate_file)?;
        let authorities = certificates("certificate authority file", &cfg.ca_file)?;
        // (Sealed as a whole or not: see `saltydb_core::secrets`.)
        let key = || {
            saltydb_core::secrets::read_file(std::path::Path::new(&cfg.key_file))
                .map_err(|e| format!("Cluster.Tls: the private key file {}: {e}", cfg.key_file))
                .and_then(|pem| {
                    PrivateKeyDer::from_pem_slice(&pem).map_err(|e| bad("private key file", &cfg.key_file, e))
                })
        };
        let name = ServerName::try_from(node.to_string()).map_err(|_| {
            format!("Cluster.Tls: the node id '{node}' cannot be named in a certificate (letters, digits, '-', '_' and '.')")
        })?;
        let named = rustls::server::ParsedCertificate::try_from(&chain[0])
            .is_ok_and(|parsed| rustls::client::verify_server_name(&parsed, &name).is_ok());
        if !named {
            return Err(format!(
                "Cluster.Tls: the certificate '{}' does not name this node ('{node}'): each node has its own (saltydb --issue-node-certificate {node})",
                cfg.certificate_file
            ));
        }
        let mut roots = rustls::RootCertStore::empty();
        for ca in authorities {
            roots.add(ca).map_err(|e| bad("certificate authority file", &cfg.ca_file, e))?;
        }
        let roots = Arc::new(roots);
        let provider = Arc::new(crate::tls::crypto_provider());
        let wrong = |e: rustls::Error| format!("Cluster.Tls: {e}");
        let client = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(wrong)?
            .with_root_certificates(roots.clone())
            .with_client_auth_cert(chain.clone(), key()?)
            .map_err(wrong)?;
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(roots, provider.clone())
            .build()
            .map_err(|e| format!("Cluster.Tls: {e}"))?;
        let mut server = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(wrong)?
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain, key()?)
            .map_err(wrong)?;
        // (Nothing is sent unasked after the handshake: a kept connection
        // with bytes waiting is taken for one its node has closed.)
        server.send_tls13_tickets = 0;
        Ok(PeerTls { client: Arc::new(client), server: Arc::new(server) })
    }

    /// The connecting side: the node reached must show a certificate that
    /// names `node`. (The stream's read timeout bounds each step.)
    pub(crate) fn connect(&self, mut tcp: TcpStream, node: &str) -> std::io::Result<Wire> {
        let name = ServerName::try_from(node.to_string())
            .map_err(|_| std::io::Error::other(format!("the node id '{node}' cannot be named in a certificate")))?;
        let mut conn = rustls::ClientConnection::new(self.client.clone(), name).map_err(std::io::Error::other)?;
        while conn.is_handshaking() {
            conn.complete_io(&mut tcp)?;
        }
        Ok(Wire::Client(Box::new(rustls::StreamOwned::new(conn, tcp))))
    }

    /// The side reached: the handshake whole by `deadline`, however slowly
    /// its bytes come.
    pub(crate) fn accept(&self, mut tcp: TcpStream, deadline: Instant) -> std::io::Result<Wire> {
        let mut conn = rustls::ServerConnection::new(self.server.clone()).map_err(std::io::Error::other)?;
        while conn.is_handshaking() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(std::io::Error::new(ErrorKind::TimedOut, "the TLS handshake took too long"));
            }
            tcp.set_read_timeout(Some(left))?;
            conn.complete_io(&mut tcp)?;
        }
        Ok(Wire::Server(Box::new(rustls::StreamOwned::new(conn, tcp))))
    }
}

/// Makes the cluster's certificate authority in `ca_dir` when it has none
/// (`ca.pem`, and `ca.key`, which signs and is to be kept where only the
/// cluster's administrator reads it), and a certificate for `node` signed by
/// it in `out`: `node.pem`, `node.key` and a copy of `ca.pem`, what
/// `Cluster.Tls` of that node names.
pub fn issue_node_certificate(node: &str, ca_dir: &std::path::Path, out: &std::path::Path) -> Result<(), String> {
    use rcgen::{BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose};
    if ServerName::try_from(node.to_string()).is_err() || node.parse::<std::net::IpAddr>().is_ok() {
        return Err(format!(
            "the node id '{node}' cannot be named in a certificate (letters, digits, '-', '_' and '.')"
        ));
    }
    let io = |what: &str, p: &std::path::Path, e: std::io::Error| format!("cannot {what} {}: {e}", p.display());
    let made = |e: rcgen::Error| format!("cannot make the certificate: {e}");
    // The authority as it signs: its name and its key (the certificate
    // written when it was made has the same two, which is what a
    // certificate it signs is checked against).
    let authority = || -> Result<CertificateParams, String> {
        let mut p = CertificateParams::new(Vec::<String>::new()).map_err(made)?;
        p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        p.distinguished_name.push(DnType::CommonName, "SalTyDB cluster certificate authority");
        p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        Ok(p)
    };
    std::fs::create_dir_all(ca_dir).map_err(|e| io("create", ca_dir, e))?;
    std::fs::create_dir_all(out).map_err(|e| io("create", out, e))?;
    let (ca_pem, ca_key_file) = (ca_dir.join("ca.pem"), ca_dir.join("ca.key"));
    let ca_key = match std::fs::read_to_string(&ca_key_file) {
        Ok(pem) => {
            let key = KeyPair::from_pem(&pem).map_err(|e| format!("cannot read {}: {e}", ca_key_file.display()))?;
            // (A run stopped between the key and its certificate: the
            // certificate is made again of the key, the authority's name and
            // key the same. It stopped the next run, the key kept and of no
            // use, until someone deleted it.)
            if !ca_pem.exists() {
                let cert = authority()?.self_signed(&key).map_err(made)?;
                write_whole(&ca_pem, &cert.pem(), false).map_err(|e| io("write", &ca_pem, e))?;
            }
            key
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if ca_pem.exists() {
                return Err(format!(
                    "{} is there without its key {}: certificates are issued where the authority's key is",
                    ca_pem.display(),
                    ca_key_file.display()
                ));
            }
            let key = KeyPair::generate().map_err(made)?;
            let cert = authority()?.self_signed(&key).map_err(made)?;
            write_whole(&ca_key_file, &key.serialize_pem(), true).map_err(|e| io("write", &ca_key_file, e))?;
            write_whole(&ca_pem, &cert.pem(), false).map_err(|e| io("write", &ca_pem, e))?;
            key
        }
        Err(e) => return Err(io("read", &ca_key_file, e)),
    };
    let issuer = rcgen::Issuer::new(authority()?, &ca_key);
    let mut params = CertificateParams::new(vec![node.to_string()]).map_err(made)?;
    params.distinguished_name.push(DnType::CommonName, format!("SalTyDB node {node}"));
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth];
    let key = KeyPair::generate().map_err(made)?;
    let cert = params.signed_by(&key, &issuer).map_err(made)?;
    let (node_pem, node_key) = (out.join("node.pem"), out.join("node.key"));
    write_whole(&node_key, &key.serialize_pem(), true).map_err(|e| io("write", &node_key, e))?;
    write_whole(&node_pem, &cert.pem(), false).map_err(|e| io("write", &node_pem, e))?;
    let copy = out.join("ca.pem");
    if copy != ca_pem {
        // (Written as the others are: whole, and on the disk.)
        let text = std::fs::read_to_string(&ca_pem).map_err(|e| io("read", &ca_pem, e))?;
        write_whole(&copy, &text, false).map_err(|e| io("write", &copy, e))?;
    }
    Ok(())
}

/// Writes a file whole or not at all (beside it first, on the disk, then in
/// its place: a run stopped half way left half a key, which no later run
/// could read); a private key its owner's alone where the system has file
/// modes. The folder is synced after: the file's name in it is the
/// folder's change, and a machine that lost power after a run ended could
/// come back without a file the run had reported written (a node's
/// certificate kept and its authority's key gone).
fn write_whole(path: &std::path::Path, text: &str, private: bool) -> std::io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".new");
    let beside = path.with_file_name(name);
    let _ = std::fs::remove_file(&beside);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if private { 0o600 } else { 0o644 });
    }
    #[cfg(not(unix))]
    let _ = private;
    let written = (|| {
        let mut f = options.open(&beside)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&beside, path)?;
        sync_folder(path.parent().unwrap_or(std::path::Path::new(".")))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    written
}

#[cfg(test)]
thread_local! {
    /// The folders synced on this thread.
    static SYNCED: std::cell::RefCell<Vec<std::path::PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Makes a folder's entries durable (a file renamed into it). Windows
/// keeps a file's name with the file; a folder cannot be synced there.
fn sync_folder(dir: &std::path::Path) -> std::io::Result<()> {
    #[cfg(test)]
    SYNCED.with(|s| s.borrow_mut().push(dir.to_path_buf()));
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(any(unix, test)))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression (robustness X16): the files a certificate run writes
    /// were renamed into place and their folders not synced (the copy of
    /// the authority's certificate was not synced at all). Each file
    /// written is followed by a sync of its folder.
    #[test]
    fn a_folder_is_synced_after_each_file_written_into_it() {
        let dir = tempfile::tempdir().unwrap();
        let (ca, out) = (dir.path().join("authority"), dir.path().join("a"));
        SYNCED.with(|s| s.borrow_mut().clear());
        issue_node_certificate("a", &ca, &out).unwrap();
        let synced = SYNCED.with(|s| s.borrow().clone());
        // (The authority's key and certificate; the node's key, its
        // certificate and its copy of the authority's.)
        assert_eq!(synced, [ca.clone(), ca.clone(), out.clone(), out.clone(), out.clone()]);
        assert_eq!(std::fs::read(out.join("ca.pem")).unwrap(), std::fs::read(ca.join("ca.pem")).unwrap());
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 3, "no file left beside");
    }

    fn tls(dir: &std::path::Path, node: &str) -> ClusterTlsConfig {
        let d = dir.join(node);
        ClusterTlsConfig {
            certificate_file: d.join("node.pem").to_string_lossy().into_owned(),
            key_file: d.join("node.key").to_string_lossy().into_owned(),
            ca_file: d.join("ca.pem").to_string_lossy().into_owned(),
        }
    }

    /// One side connects to `reaching`'s listener meaning to reach `meant`;
    /// what each side got.
    fn meet(a: &PeerTls, b: &PeerTls, meant: &str) -> (std::io::Result<Wire>, std::io::Result<Wire>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::scope(|s| {
            let reached = s.spawn(|| {
                let (tcp, _) = listener.accept().unwrap();
                let wire = b.accept(tcp, Instant::now() + Duration::from_secs(5));
                // (A refusal of the client's certificate shows when it is read.)
                wire.and_then(|mut w| {
                    w.set_read_timeout(Some(Duration::from_secs(5)))?;
                    let mut one = [0u8; 1];
                    w.read_exact(&mut one)?;
                    Ok(w)
                })
            });
            let tcp = TcpStream::connect(addr).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let connecting = a.connect(tcp, meant).and_then(|mut w| {
                w.write_all(b"x")?;
                w.flush()?;
                Ok(w)
            });
            (connecting, reached.join().unwrap())
        })
    }

    /// Nodes of one authority reach each other, each named by its
    /// certificate; a certificate does not let its holder be another node,
    /// and one of another authority is no node's (security M3).
    #[test]
    fn nodes_show_certificates_that_name_them() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("authority");
        for node in ["a", "b"] {
            issue_node_certificate(node, &ca, &dir.path().join(node)).unwrap();
        }
        // (The authority's key is used again, not made again.)
        let authority = std::fs::read(ca.join("ca.pem")).unwrap();
        issue_node_certificate("c", &ca, &dir.path().join("c")).unwrap();
        assert_eq!(std::fs::read(ca.join("ca.pem")).unwrap(), authority);
        let (a, b) = (
            PeerTls::load(&tls(dir.path(), "a"), "a").map_err(drop).unwrap(),
            PeerTls::load(&tls(dir.path(), "b"), "b").unwrap(),
        );
        let (connecting, reached) = meet(&a, &b, "b");
        let reached = reached.unwrap();
        assert!(connecting.is_ok());
        assert!(reached.names("a") && !reached.names("b") && !reached.names("c"));
        // b's listener is not node c.
        let (connecting, _) = meet(&a, &b, "c");
        assert!(connecting.is_err());
        // A node's certificate is its own: a's is not b's.
        let mut swapped = tls(dir.path(), "a");
        swapped.ca_file = tls(dir.path(), "b").ca_file;
        assert!(PeerTls::load(&swapped, "b").err().is_some_and(|e| e.contains("does not name this node")));
        // Another authority's node is refused by both sides.
        let other = dir.path().join("other");
        issue_node_certificate("a", &other.join("authority"), &other.join("a")).unwrap();
        let stranger = PeerTls::load(&tls(&other, "a"), "a").unwrap();
        let (connecting, reached) = meet(&stranger, &b, "b");
        assert!(connecting.is_err() || reached.is_err());
        let (connecting, reached) = meet(&a, &stranger, "a");
        assert!(connecting.is_err() || reached.is_err());
        // Names no certificate can hold.
        assert!(issue_node_certificate("node a", &ca, &dir.path().join("x")).is_err());
    }

    /// Regression: a run stopped after the authority's key was written and
    /// before its certificate left a key no later run would use ("is there
    /// without"): the certificate is made again of the key, and a node
    /// issued before it and one issued after reach each other.
    #[test]
    fn an_authority_key_without_its_certificate_has_it_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("authority");
        issue_node_certificate("a", &ca, &dir.path().join("a")).unwrap();
        let key = std::fs::read(ca.join("ca.key")).unwrap();
        std::fs::remove_file(ca.join("ca.pem")).unwrap();
        issue_node_certificate("b", &ca, &dir.path().join("b")).unwrap();
        assert_eq!(std::fs::read(ca.join("ca.key")).unwrap(), key, "the key is kept");
        let names: Vec<_> = std::fs::read_dir(&ca).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
        let (a, b) = (
            PeerTls::load(&tls(dir.path(), "a"), "a").map_err(drop).unwrap(),
            PeerTls::load(&tls(dir.path(), "b"), "b").unwrap(),
        );
        let (connecting, reached) = meet(&a, &b, "b");
        assert!(connecting.is_ok() && reached.unwrap().names("a"));
        let (connecting, reached) = meet(&b, &a, "a");
        assert!(connecting.is_ok() && reached.unwrap().names("b"));
    }
}
