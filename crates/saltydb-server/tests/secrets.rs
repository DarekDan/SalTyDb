//! Secrets sealed with the server's secret key (security audit R4). In a
//! test program of its own: the key is the process's.

use saltydb_server::schema_alias;

use saltydb_core::secrets;
use saltydb_server::config::Config;
use saltydb_server::testkit::http::{self, Answered};
use serde_json::{json, Value};

fn call(base: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
    let text = (!body.is_null()).then(|| body.to_string());
    let r = http::send(
        method,
        &format!("{base}/{path}"),
        &[("Content-Type", "application/json")],
        text.as_deref().map(str::as_bytes),
    );
    let r = match r {
        Ok(r) => r,
        Err(e) => panic!("{e}"),
    };
    let status = r.code();
    (status, serde_json::from_str(&r.into_string().unwrap_or_default()).unwrap_or(Value::Null))
}

/// Every byte of the files under `dir`.
fn bytes_under(dir: &std::path::Path) -> Vec<u8> {
    let mut all = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            all.extend(bytes_under(&p));
        } else if let Ok(b) = std::fs::read(&p) {
            all.extend(b);
        }
    }
    all
}

fn holds(haystack: &[u8], needle: &str) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// The key comes from a file kept apart from the data (refused inside a
/// data folder); sealed values of the configuration and sealed files open
/// with it; a process's data-source password is sealed as it is stored, so
/// neither the log nor a checkpoint holds it, and the process reads it
/// clear; passwords stored in clear before are sealed at start.
#[test]
fn secrets_are_sealed_with_the_servers_key() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let keys = dir.path().join("keys");
    std::fs::create_dir_all(&keys).unwrap();
    let key = keys.join("secret.key");
    secrets::write_private(&key, &secrets::new_key_text(cfg!(windows)).unwrap()).unwrap();

    // A key in the data folder: refused.
    std::fs::create_dir_all(&data).unwrap();
    let inside = data.join("secret.key");
    std::fs::copy(&key, &inside).unwrap();
    let mut cfg = Config {
        databases: vec![saltydb_server::config::DatabaseConfig::in_dir("Db", data.clone())],
        ..Default::default()
    };
    cfg.server.secret_key_file = Some(inside.clone());
    let e = cfg.install_secret_key().unwrap_err();
    assert!(e.to_string().contains("data folder"), "{e}");
    std::fs::remove_file(&inside).unwrap();

    // Apart from it: installed; the configuration's sealed values open.
    cfg.server.secret_key_file = Some(key.clone());
    assert!(cfg.install_secret_key().unwrap());
    let sealed_admin = secrets::seal("first-admin-pw").unwrap();
    cfg.databases[0].security.admin_password = sealed_admin.clone();
    cfg.open_sealed().unwrap();
    assert_eq!(cfg.databases[0].security.admin_password, "first-admin-pw");
    // A file of a secret, sealed on its first line, and a whole file.
    let secret_file = keys.join("cluster.secret");
    std::fs::write(&secret_file, format!("{}\n", secrets::seal("a-cluster-secret").unwrap())).unwrap();
    assert_eq!(secrets::read_text_file(&secret_file).unwrap(), "a-cluster-secret");
    // A TLS private key sealed as a whole: the server speaks HTTPS with it.
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let (crt, pem) = (keys.join("server.crt"), keys.join("server.key.sealed"));
    std::fs::write(&crt, cert.cert.pem()).unwrap();
    std::fs::write(&pem, secrets::seal_file_contents(cert.signing_key.serialize_pem().as_bytes()).unwrap()).unwrap();
    assert!(!std::fs::read_to_string(&pem).unwrap().contains("PRIVATE KEY-----\n"));
    let tls = saltydb_server::config::TlsConfig {
        certificate_file: crt.to_string_lossy().into_owned(),
        key_file: pem.to_string_lossy().into_owned(),
        min_version: Default::default(),
    };
    assert!(saltydb_server::tls::acceptor(&tls).is_ok());

    // A process's data-source password: sealed in the model, the log and a
    // checkpoint; masked over REST; clear to the process that runs.
    let served = saltydb_server::testkit::serve_database("Db", &data, |_| {});
    let base = served.api();
    let password = "odbc-pw-7f3a9c";
    let (s, v) = call(
        &base,
        "POST",
        "Processes",
        json!({
            "Name": "load",
            "PrologProcedure": "ASCIIOutput('out.txt', DatasourcePassword);",
            "DataSource": { "Type": "ODBC", "dataSourceNameForServer": "dsn", "userName": "u", "password": password }
        }),
    );
    assert_eq!(s, 201, "{v}");
    let db = served.registry.databases().next().unwrap().clone();
    let stored = db.model().process("load").unwrap().data_source.text("password").unwrap();
    assert!(secrets::is_sealed(&stored), "{stored}");
    assert_eq!(secrets::open(&stored).unwrap(), password);
    let (_, v) = call(&base, "GET", "Processes('load')?$select=DataSource", Value::Null);
    assert_eq!(v["DataSource"]["password"], json!("********"), "{v}");
    assert!(!holds(&bytes_under(&data), password), "the log holds the password");
    db.checkpoint().unwrap();
    assert!(!holds(&bytes_under(&data), password), "a checkpoint holds the password");
    // (The process sees it clear: its prolog runs before the source opens.)
    let (s, v) = call(&base, "POST", concat!("Processes('load')/", schema_alias!(), ".ExecuteWithReturn"), json!({}));
    assert!(s < 300, "{v}");
    let out = std::fs::read_to_string(data.join("out.txt")).unwrap();
    assert!(out.contains(password), "{out}");
    std::fs::remove_file(data.join("out.txt")).unwrap();

    // Stored in clear before the server had a key: sealed at start.
    let mut clear = (*db.model().process("load").unwrap().clone()).clone();
    clear.name = "older".into();
    for (k, v) in clear.data_source.properties.iter_mut() {
        if k == "password" {
            *v = saltydb_core::ti::SourceValue::Text("older-pw-55".into());
        }
    }
    db.execute(vec![saltydb_core::Op::SetProcess { process: clear }]).unwrap();
    saltydb_server::process::seal_stored_passwords(&served.registry, false);
    let stored = db.model().process("older").unwrap().data_source.text("password").unwrap();
    assert_eq!(secrets::open(&stored).unwrap(), "older-pw-55");
    assert!(secrets::is_sealed(&stored));

    // Without the key nothing opens: the process sees the sealed text (and
    // its data source, opened, says why it cannot be).
    secrets::uninstall();
    assert!(secrets::open(&stored).is_err());
    let (s, v) = call(&base, "POST", concat!("Processes('load')/", schema_alias!(), ".ExecuteWithReturn"), json!({}));
    assert!(s < 300, "{v}");
    let out = std::fs::read_to_string(data.join("out.txt")).unwrap();
    assert!(out.contains(secrets::PREFIX) && !out.contains(password), "{out}");
}
