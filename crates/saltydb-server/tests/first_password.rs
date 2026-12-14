//! The server's start with an administrator's first password in clear text
//! in the configuration file: the server program itself, started on a file.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use saltydb_server::testkit::http::{self, Answered as _};

const PASSWORD: &str = "harbour-key-of-the-quay";
/// `Admin:harbour-key-of-the-quay`, as HTTP Basic sends it.
const BASIC: &str = "Basic QWRtaW46aGFyYm91ci1rZXktb2YtdGhlLXF1YXk=";
/// `Admin:another-key-of-the-quay`.
const BASIC_OTHER: &str = "Basic QWRtaW46YW5vdGhlci1rZXktb2YtdGhlLXF1YXk=";

fn configuration(dir: &Path, port: u16) -> PathBuf {
    let text = format!(
        "{{\n  \"Server\": {{ \"BindAddress\": \"127.0.0.1\", \"Port\": {port} }},\n  \"Logging\": {{ \"Directory\": \"logs\", \"Console\": false }},\n  \"Databases\": [\n    {{ \"Name\": \"Quay\", \"Storage\": {{ \"DataDirectory\": \"data\" }},\n      \"Security\": {{ \"Mode\": \"Basic\",   \"AdminPassword\":  \"{PASSWORD}\" }} }}\n  ]\n}}\n"
    );
    let path = dir.join("saltydb.json");
    std::fs::write(&path, text).unwrap();
    path
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn server(config: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_saltydb"));
    c.arg("--config").arg(config).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for name in ["SALTYDB_ADMIN_PASSWORD", "SALTYDB_ADMIN_PASSWORD_FILE", "SALTYDB_CONFIG", "SALTYDB_SECRET_KEY_FILE"] {
        c.env_remove(name);
    }
    c
}

/// Stops the server when the test ends, however it ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(t) = found() {
            return t;
        }
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn log_text(dir: &Path) -> String {
    let Ok(files) = std::fs::read_dir(dir.join("logs")) else { return String::new() };
    files.flatten().filter_map(|f| std::fs::read_to_string(f.path()).ok()).collect()
}

/// Started on a file with the password in clear, the server writes the
/// file again with the hash, signs the password in, says in its log what it
/// did and the password nowhere; started again on the file it left, it
/// signs the password in still and leaves the file alone.
#[test]
fn the_server_hashes_a_clear_admin_password_in_its_file_and_signs_it_in() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = configuration(dir.path(), port);
    let before = std::fs::read_to_string(&config).unwrap();
    let url = format!("http://127.0.0.1:{port}/api/v1/Configuration");
    let code =
        |authorization: &str| http::send("GET", &url, &[("Authorization", authorization)], None).ok().map(|a| a.code());

    let first = Running(server(&config).spawn().unwrap());
    assert_eq!(until("the server answers", || code(BASIC)), 200);
    assert_eq!(code(BASIC_OTHER), Some(401));
    let after = std::fs::read_to_string(&config).unwrap();
    assert!(!after.contains(PASSWORD), "{after}");
    let hash = after
        .split("\"AdminPasswordHash\":  \"")
        .nth(1)
        .and_then(|t| t.split('"').next())
        .expect("the hash, where the password was");
    assert!(saltydb_server::auth::is_password_hash(hash), "{hash}");
    assert_eq!(after, before.replace("\"AdminPassword\"", "\"AdminPasswordHash\"").replace(PASSWORD, hash));
    let said = until("the log says the password was hashed", || {
        Some(log_text(dir.path())).filter(|t| t.contains("the file now holds its hash instead"))
    });
    let line = said.lines().find(|l| l.contains("the file now holds its hash instead")).unwrap();
    assert!(line.contains("\"database\":\"Quay\"") && line.contains("saltydb.json"), "{line}");
    drop(first);
    assert!(!log_text(dir.path()).contains(PASSWORD), "the password is not in the log");

    let _second = Running(server(&config).spawn().unwrap());
    assert_eq!(until("the server answers again", || code(BASIC)), 200);
    assert_eq!(std::fs::read_to_string(&config).unwrap(), after);
    let lines = log_text(dir.path());
    assert_eq!(lines.matches("the file now holds its hash instead").count(), 1, "said once, at the start that did it");
}

/// A file the server may not write: it does not start, says why and what
/// to do (not the password), and leaves the file and the data folder alone.
#[test]
fn the_server_does_not_start_on_a_clear_password_it_cannot_replace() {
    let dir = tempfile::tempdir().unwrap();
    let config = configuration(dir.path(), free_port());
    let before = std::fs::read_to_string(&config).unwrap();
    let mut read_only = std::fs::metadata(&config).unwrap().permissions();
    read_only.set_readonly(true);
    std::fs::set_permissions(&config, read_only).unwrap();
    let out = server(&config).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("cannot be written again") && said.contains("AdminPasswordHash"), "{said}");
    assert!(!said.contains(PASSWORD) && !String::from_utf8_lossy(&out.stdout).contains(PASSWORD), "{said}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
    assert!(!dir.path().join("data").exists(), "nothing was opened");
    let mut writable = std::fs::metadata(&config).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    writable.set_readonly(false);
    std::fs::set_permissions(&config, writable).unwrap();
}

/// A password shorter than the database's passwords may be: no start.
#[test]
fn the_server_does_not_start_on_a_clear_password_shorter_than_the_rule() {
    let dir = tempfile::tempdir().unwrap();
    let config = configuration(dir.path(), free_port());
    let short = std::fs::read_to_string(&config).unwrap().replace(PASSWORD, "elevenchars");
    std::fs::write(&config, &short).unwrap();
    let out = server(&config).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("at least 12 characters") && !said.contains("elevenchars"), "{said}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), short);
}
