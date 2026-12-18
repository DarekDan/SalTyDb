use std::path::PathBuf;
use std::sync::Arc;

use saltydb_server::config::Config;
use saltydb_server::{router, Registry};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};

/// A thread-caching allocator: queries allocate heavily from many threads.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const USAGE: &str = "usage: saltydb [--config <saltydb.json>] [--service] [--test-report] [--hash-password]\n\
       [--verify-audit-log <data directory or audit.ndjson>] [--verify-backup <backup folder>]\n\
       [--issue-node-certificate <node id> [--ca <folder>] [--out <folder>]]\n\
       [--new-secret-key <file> [--protect]] [--protect-secret-key <portable key> <out>]\n\
       [--keyring-add-secret-key <portable key file, or - for input> <description> [--persistent]]\n\
       [--seal] [--seal-file <in> <out>]\n\n\
The config path may also be given with the SALTYDB_CONFIG environment variable.\n\
Without a config file a single database 'SalTyDB' is served on 127.0.0.1:8080.\n\
--service runs the server as a Windows service: it is for the service manager to\n\
start (see docs/installation.md for registering it).\n\
--test-report writes a fault report and sends it as the config says (see\n\
docs/fault-reports.md), then exits: it tells whether reports reach you.\n\
--hash-password reads a password (one line, from the terminal or a pipe) and\n\
prints its hash for Security.AdminPasswordHash, then exits. (A Security.AdminPassword\n\
in clear text in the config file is replaced there by that hash when the server starts.)\n\
--verify-audit-log checks the hash chain of a database's audit log (every file of\n\
it), then exits: 0 when it is whole, 1 with the first entry where it breaks.\n\
--verify-backup checks a backup folder (every file against its manifest, the image\n\
and every run file read through), changes nothing and exits: 0 when it is whole.\n\
--issue-node-certificate makes the certificate a cluster node shows the others\n\
(Cluster.Tls): node.pem, node.key and ca.pem in --out (default: a folder named\n\
as the node), signed by the cluster's certificate authority in --ca (default:\n\
cluster-ca; made there the first time: keep its ca.key where only you read it).\n\
--new-secret-key writes a new secret key to the file (Server.SecretKeyFile), kept\n\
apart from the data; --protect (Windows) has the system protect it for this\n\
machine; --protect-secret-key does so for a copy of a portable key (the one key\n\
of every node of a cluster). --keyring-add-secret-key (Linux) puts a portable key into\n\
the user's kernel keyring (--persistent: the user's persistent keyring), for\n\
Server.SecretKeyring; run it as the server's user at each start. --seal reads a secret (one line) and prints it sealed with the key the\n\
configuration (or SALTYDB_SECRET_KEY_FILE) names, for a configuration value;\n\
--seal-file seals a whole file (a TLS private key). See docs/security.md.";

use saltydb_server::STOP;

struct Args {
    config: Option<PathBuf>,
    service: bool,
    test_report: bool,
    hash_password: bool,
    verify_audit_log: Option<PathBuf>,
    verify_backup: Option<PathBuf>,
    issue_node_certificate: Option<String>,
    ca: Option<PathBuf>,
    out: Option<PathBuf>,
    new_secret_key: Option<PathBuf>,
    protect: bool,
    protect_secret_key: Option<(PathBuf, PathBuf)>,
    keyring_add: Option<(String, String)>,
    persistent: bool,
    seal: bool,
    seal_file: Option<(PathBuf, PathBuf)>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut parsed = Args {
        config: std::env::var_os("SALTYDB_CONFIG").map(PathBuf::from),
        service: false,
        test_report: false,
        hash_password: false,
        verify_audit_log: None,
        verify_backup: None,
        issue_node_certificate: None,
        ca: None,
        out: None,
        new_secret_key: None,
        protect: false,
        protect_secret_key: None,
        keyring_add: None,
        persistent: false,
        seal: false,
        seal_file: None,
    };
    while let Some(a) = args.next() {
        match a.as_str() {
            "-c" | "--config" => parsed.config = Some(args.next().ok_or("--config needs a path")?.into()),
            "--service" => parsed.service = true,
            "--test-report" => parsed.test_report = true,
            "--hash-password" => parsed.hash_password = true,
            "--issue-node-certificate" => {
                parsed.issue_node_certificate = Some(args.next().ok_or("--issue-node-certificate needs a node id")?)
            }
            "--ca" => parsed.ca = Some(args.next().ok_or("--ca needs a folder")?.into()),
            "--new-secret-key" => {
                parsed.new_secret_key = Some(args.next().ok_or("--new-secret-key needs a file")?.into())
            }
            "--protect" => parsed.protect = true,
            "--persistent" => parsed.persistent = true,
            "--keyring-add-secret-key" => {
                let from =
                    args.next().ok_or("--keyring-add-secret-key needs the portable key (or -) and a description")?;
                let name =
                    args.next().ok_or("--keyring-add-secret-key needs the portable key (or -) and a description")?;
                parsed.keyring_add = Some((from, name));
            }
            "--protect-secret-key" => {
                let from = args.next().ok_or("--protect-secret-key needs the portable key and the file to write")?;
                let to = args.next().ok_or("--protect-secret-key needs the portable key and the file to write")?;
                parsed.protect_secret_key = Some((from.into(), to.into()));
            }
            "--seal" => parsed.seal = true,
            "--seal-file" => {
                let from = args.next().ok_or("--seal-file needs the file to seal and the file to write")?;
                let to = args.next().ok_or("--seal-file needs the file to seal and the file to write")?;
                parsed.seal_file = Some((from.into(), to.into()));
            }
            "--out" => parsed.out = Some(args.next().ok_or("--out needs a folder")?.into()),
            "--verify-audit-log" => {
                parsed.verify_audit_log = Some(args.next().ok_or("--verify-audit-log needs a path")?.into())
            }
            "--verify-backup" => {
                parsed.verify_backup = Some(args.next().ok_or("--verify-backup needs a folder")?.into())
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument '{other}'\n\n{USAGE}")),
        }
    }
    Ok(parsed)
}

fn load_config(path: Option<PathBuf>) -> Result<Config, String> {
    match path {
        None => Ok(Config::default()),
        Some(p) => {
            let mut cfg = Config::load(&p).map_err(|e| e.to_string())?;
            let base = p.parent().map(|b| b.to_path_buf()).unwrap_or_default();
            cfg.resolve_paths(&base);
            // The secret key first: the secrets read next may be sealed.
            cfg.install_secret_key().map_err(|e| e.to_string())?;
            cfg.read_secret_files().map_err(|e| e.to_string())?;
            cfg.open_sealed().map_err(|e| e.to_string())?;
            admin_password_from_environment(&mut cfg)?;
            Ok(cfg)
        }
    }
}

/// The administrator's password from the environment, for a database whose
/// configuration gives none: `SALTYDB_ADMIN_PASSWORD`, or the first line of
/// the file `SALTYDB_ADMIN_PASSWORD_FILE` names (a container's secret). So
/// an image's configuration need not hold it.
fn admin_password_from_environment(cfg: &mut Config) -> Result<(), String> {
    let password = match (std::env::var("SALTYDB_ADMIN_PASSWORD"), std::env::var_os("SALTYDB_ADMIN_PASSWORD_FILE")) {
        (Ok(p), _) if !p.is_empty() => p,
        (_, Some(file)) => saltydb_core::secrets::read_text_file(std::path::Path::new(&file))
            .map_err(|e| format!("SALTYDB_ADMIN_PASSWORD_FILE: cannot read {}: {e}", PathBuf::from(&file).display()))?
            .lines()
            .next()
            .unwrap_or_default()
            .to_string(),
        _ => return Ok(()),
    };
    for db in &mut cfg.databases {
        if db.security.admin_password.is_empty() && db.security.admin_password_hash.is_empty() {
            db.security.admin_password = password.clone();
        }
    }
    Ok(())
}

/// A database with users who sign in, no administrator yet and no password
/// to make one with: nobody could ever administer it. Refused at start.
fn check_administrators(registry: &Registry) -> Result<(), String> {
    for db in registry.databases() {
        let security = saltydb_server::config::security(db);
        if !security.admin_password_hash.is_empty()
            && !saltydb_server::auth::is_password_hash(&security.admin_password_hash)
        {
            return Err(format!(
                "database '{}': Security.AdminPasswordHash is not a password hash (make one with saltydb --hash-password)",
                db.name()
            ));
        }
        let model = db.model();
        let any_admin = model.users().any(|u| {
            u.enabled && saltydb_core::security::Principal::for_user(&model, &u.name).is_some_and(|p| p.admin)
        });
        // (The first password serves only while there is no administrator:
        // kept in the file afterwards, it is a password for nothing that
        // anyone who reads the file still learns.)
        if any_admin
            && !security.admin_password.is_empty()
            && security.mode != saltydb_server::config::SecurityMode::None
        {
            tracing::warn!(
                database = db.name(),
                "Security.AdminPassword is given although the database has an administrator: it is no longer used, remove it"
            );
        }
        if security.mode == saltydb_server::config::SecurityMode::None
            || !security.admin_password.is_empty()
            || !security.admin_password_hash.is_empty()
        {
            continue;
        }
        if !any_admin && security.mode != saltydb_server::config::SecurityMode::OAuth {
            return Err(format!(
                "database '{}' has no administrator and its configuration gives no password to make one with: set Databases[].Security.AdminPasswordHash (make it with saltydb --hash-password), or SALTYDB_ADMIN_PASSWORD (SALTYDB_ADMIN_PASSWORD_FILE) in the environment",
                db.name()
            ));
        }
    }
    Ok(())
}

/// Server event log: NDJSON (one JSON object per line), rotated daily, plus
/// optional human-readable console output.
fn init_logging(cfg: &Config) -> Result<tracing_appender::non_blocking::WorkerGuard, String> {
    std::fs::create_dir_all(&cfg.logging.directory).map_err(|e| format!("cannot create log directory: {e}"))?;
    let appender = tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(saltydb_server::logs::EVENT_LOG_PREFIX)
        .build(&cfg.logging.directory)
        .map_err(|e| format!("cannot open the event log: {e}"))?;
    // (Today's file and the days before it, by the dates in their names:
    // pruned by the files' times, a file ForgetUser had rewritten was kept
    // as a new one.)
    let appender =
        saltydb_server::logs::PrunedEventLog::new(appender, cfg.logging.directory.clone(), cfg.logging.keep_days);
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let base = cfg.logging.level.clone();
    // One filter for both outputs, which `Loggers` changes while the server runs.
    let filter = EnvFilter::try_new(&base).unwrap_or_else(|_| EnvFilter::new("info"));
    let (filter, handle) = tracing_subscriber::reload::Layer::new(filter);
    let file_layer = fmt::layer().json().with_current_span(false).with_writer(writer);
    let console = cfg.logging.console.then(|| fmt::layer().compact());
    // (Fault reports remember the last events and report the errors.)
    let reports = cfg.reporting.enabled.then(saltydb_server::reports::layer);
    tracing_subscriber::registry().with(filter).with(file_layer).with(console).with(reports).init();
    saltydb_server::logs::install(saltydb_server::logs::EventLog {
        directory: cfg.logging.directory.clone(),
        set_filter: Box::new(move |s: &str| {
            let f = EnvFilter::try_new(s).map_err(|e| e.to_string())?;
            handle.reload(f).map_err(|e| e.to_string())
        }),
        base,
    });
    Ok(guard)
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("saltydb: {e}");
            std::process::exit(1);
        }
    };
    if let Some(node) = args.issue_node_certificate {
        let ca = args.ca.unwrap_or_else(|| PathBuf::from("cluster-ca"));
        let out = args.out.unwrap_or_else(|| PathBuf::from(&node));
        match saltydb_server::peer_wire::issue_node_certificate(&node, &ca, &out) {
            Ok(()) => println!(
                "saltydb: the certificate of node '{node}' is in {} (node.pem, node.key, ca.pem); the authority is in {}",
                out.display(),
                ca.display()
            ),
            Err(e) => {
                eprintln!("saltydb: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some(path) = args.verify_backup {
        match saltydb_core::database::verify_backup(&path) {
            Ok(r) => println!(
                "saltydb: the backup {} is whole (position {}, {} files, {} bytes)",
                path.display(),
                r.lsn,
                r.files,
                r.bytes
            ),
            Err(e) => {
                eprintln!("saltydb: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some(path) = args.verify_audit_log {
        let path = if path.is_dir() { path.join(saltydb_core::audit::FILE) } else { path };
        match saltydb_core::audit::verify(&path) {
            Ok(n) => println!("saltydb: the audit log {} is whole ({n} entries)", path.display()),
            Err(e) => {
                eprintln!("saltydb: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some(file) = args.new_secret_key {
        let made = (|| -> Result<(), String> {
            if file.exists() {
                return Err(format!(
                    "{} is there already: a new key would leave what was sealed with it unopenable",
                    file.display()
                ));
            }
            let text = saltydb_core::secrets::new_key_text(args.protect).map_err(|e| e.to_string())?;
            saltydb_core::secrets::write_private(&file, &text)
                .map_err(|e| format!("cannot write {}: {e}", file.display()))
        })();
        match made {
            Ok(()) if args.protect => println!(
                "saltydb: a new secret key is in {} (protected by the system for this machine): name it in Server.SecretKeyFile and keep it apart from the data and its backups. It opens on this machine only: should the machine be lost, what was sealed with it is entered again (for a key to keep a copy of, or to share between the nodes of a cluster, make a portable one and --protect-secret-key a copy of it on each machine)",
                file.display()
            ),
            Ok(()) => println!(
                "saltydb: a new secret key is in {}: name it in Server.SecretKeyFile, keep it apart from the data and its backups, and keep a copy of it where only you can read it (without it nothing sealed with it opens)",
                file.display()
            ),
            Err(e) => {
                eprintln!("saltydb: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some((from, description)) = args.keyring_add {
        let added = (|| -> Result<(), String> {
            // From a file, or from the input (`systemd-creds decrypt ... - | saltydb ...`):
            // the key need never be in a file in clear.
            let key = zeroize::Zeroizing::new(if from == "-" {
                let mut text = zeroize::Zeroizing::new(String::new());
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut text).map_err(|e| e.to_string())?;
                saltydb_core::secrets::key_from_text(&text).map_err(|e| e.to_string())?
            } else {
                saltydb_core::secrets::read_key_file(std::path::Path::new(&from)).map_err(|e| e.to_string())?
            });
            saltydb_core::secrets::add_to_keyring(&description, &key, args.persistent).map_err(|e| e.to_string())
        })();
        match added {
            Ok(()) => println!(
                "saltydb: the secret key is in the {} keyring as '{description}': name it in Server.SecretKeyring (it is gone at the next boot: put it there at each start)",
                if args.persistent { "user's persistent" } else { "user's" }
            ),
            Err(e) => {
                eprintln!("saltydb: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some((from, to)) = args.protect_secret_key {
        let made = (|| -> Result<(), String> {
            if to.exists() {
                return Err(format!("{} is there already", to.display()));
            }
            let key = zeroize::Zeroizing::new(saltydb_core::secrets::read_key_file(&from).map_err(|e| e.to_string())?);
            let text = zeroize::Zeroizing::new(saltydb_core::secrets::key_text(&key, true).map_err(|e| e.to_string())?);
            saltydb_core::secrets::write_private(&to, &text).map_err(|e| format!("cannot write {}: {e}", to.display()))
        })();
        match made {
            Ok(()) => println!(
                "saltydb: the key of {} is in {}, protected by the system for this machine: name it in Server.SecretKeyFile here, and keep the portable key apart",
                from.display(),
                to.display()
            ),
            Err(e) => {
                eprintln!("saltydb: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.seal || args.seal_file.is_some() {
        let sealed = (|| -> Result<String, String> {
            let cfg = load_config(args.config.clone())?;
            if !saltydb_core::secrets::installed() && !cfg.install_secret_key().map_err(|e| e.to_string())? {
                return Err("no secret key: name it in Server.SecretKeyFile of the configuration (--config) or in SALTYDB_SECRET_KEY_FILE".into());
            }
            match &args.seal_file {
                Some((from, to)) => {
                    let plain = zeroize::Zeroizing::new(
                        std::fs::read(from).map_err(|e| format!("cannot read {}: {e}", from.display()))?,
                    );
                    let text = saltydb_core::secrets::seal_file_contents(&plain).map_err(|e| e.to_string())?;
                    saltydb_core::secrets::write_private(to, &text)
                        .map_err(|e| format!("cannot write {}: {e}", to.display()))?;
                    Ok(format!("saltydb: {} sealed into {}", from.display(), to.display()))
                }
                None => {
                    let mut line = zeroize::Zeroizing::new(String::new());
                    std::io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        return Err("--seal reads the secret from the first line of its input".into());
                    }
                    saltydb_core::secrets::seal(trimmed).map_err(|e| e.to_string())
                }
            }
        })();
        match sealed {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("saltydb: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.hash_password {
        let mut line = zeroize::Zeroizing::new(String::new());
        if std::io::stdin().read_line(&mut line).is_err() || line.trim_end_matches(['\r', '\n']).is_empty() {
            eprintln!("saltydb: --hash-password reads the password from the first line of its input");
            std::process::exit(1);
        }
        println!("{}", saltydb_server::auth::hash_password(line.trim_end_matches(['\r', '\n'])));
        return;
    }
    if args.test_report {
        match load_config(args.config).and_then(|cfg| saltydb_server::reports::test(&cfg)) {
            Ok(done) => println!("saltydb: test report {done}"),
            Err(e) => {
                eprintln!("saltydb: test report {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    let result = if args.service { service::start(args.config) } else { run(args.config, false, || {}) };
    if let Err(e) = result {
        eprintln!("saltydb: {e}");
        std::process::exit(1);
    }
}

/// Runs the server until it is asked to stop: Ctrl-C, a termination signal,
/// or the service manager. `listening` is called once requests are accepted.
fn run(config: Option<PathBuf>, as_service: bool, listening: impl FnOnce()) -> Result<(), String> {
    // A first password in clear in the file is hashed there before anything
    // else is done with the file: read next, it holds the hash.
    let hashed = match &config {
        Some(file) => saltydb_server::first_password::hash_in_file(file).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let file = config.clone();
    let mut cfg = load_config(config)?;
    if as_service {
        // A service has no console.
        cfg.logging.console = false;
    }
    let _log_guard = init_logging(&cfg)?;
    for database in &hashed {
        tracing::info!(
            database,
            file = %file.as_deref().unwrap_or(std::path::Path::new("")).display(),
            "Security.AdminPassword was in clear text in the configuration file: the file now holds its hash instead (Security.AdminPasswordHash)"
        );
    }
    saltydb_server::clock::watch();
    // (Dropped before the log's guard: what it logs is still written.)
    let _reports = saltydb_server::reports::install(&cfg);
    let result = serve(&cfg, listening);
    if let Err(e) = &result {
        // A service's only voice is the log.
        tracing::error!(error = %e, "SalTyDB cannot run");
    }
    result
}

fn serve(cfg: &Config, listening: impl FnOnce()) -> Result<(), String> {
    tracing::info!(version = env!("CARGO_PKG_VERSION"), databases = cfg.databases.len(), "SalTyDB starting");

    let registry = Arc::new(Registry::open(cfg).map_err(|e| e.to_string())?);
    check_administrators(&registry)?;
    saltydb_server::process::seal_stored_passwords(&registry, cfg.cluster.is_some());
    registry.start_cluster().map_err(|e| e.to_string())?;
    let reported = registry.clone();
    saltydb_server::reports::set_context(Box::new(move |requests| reported.report_context(requests)));
    registry.run_startup_chores();
    for db in registry.databases() {
        tracing::info!(database = db.name(), lsn = db.last_lsn(), "database online");
    }

    let mut rt = tokio::runtime::Builder::new_multi_thread();
    if cfg.server.worker_threads > 0 {
        rt.worker_threads(cfg.server.worker_threads);
    }
    // (Set, not left to the runtime's default: a request waiting for its turn
    // or for a lock holds its thread, and once they are all held reads and
    // logins wait behind the waiting writes; architecture A9.)
    rt.max_blocking_threads(cfg.server.request_threads.max(16));
    let rt = rt.enable_all().build().map_err(|e| e.to_string())?;
    let addr = format!("{}:{}", cfg.server.bind_address, cfg.server.port);
    let reg = registry.clone();
    let tls = cfg.server.tls.clone();
    let max_connections = cfg.server.max_connections;
    let header = std::time::Duration::from_secs(cfg.server.request_header_seconds);
    let grace = {
        let registry = registry.clone();
        saltydb_server::serve::Grace {
            wait: std::time::Duration::from_secs(cfg.server.shutdown_seconds),
            cancel: Box::new(move || registry.cancel_running()),
        }
    };
    // Passwords, tokens and session cookies of users on other machines, on
    // a connection anyone on the way reads: said, not refused (a proxy in
    // front may be the one that speaks TLS).
    if tls.is_none()
        && !cfg.server.binds_loopback()
        && cfg.databases.iter().any(|d| d.security.mode != saltydb_server::config::SecurityMode::None)
    {
        tracing::warn!(
            %addr,
            "users sign in over plain HTTP from other machines: their passwords and sessions can be read on the way \
             (set Server.Tls, or put the server behind a proxy that speaks HTTPS)"
        );
    }
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(&addr).await.map_err(|e| format!("cannot bind {addr}: {e}"))?;
        // (A stall is these threads not coming round to this for a while.)
        tokio::spawn(async {
            loop {
                saltydb_server::reports::beat();
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });
        let shutdown = async {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminated() => {}
                _ = STOP.notified() => {}
            }
            tracing::info!("shutdown requested");
        };
        match &tls {
            Some(tls) => {
                let acceptor = saltydb_server::tls::acceptor(tls)?;
                let listener = saltydb_server::tls::TlsListener::new(listener, acceptor).map_err(|e| e.to_string())?;
                let listener = saltydb_server::tls::Capped::new(listener, max_connections);
                tracing::info!(%addr, "listening (HTTPS)");
                listening();
                saltydb_server::serve::serve(listener, router(reg), header, shutdown, grace).await;
                Ok::<(), String>(())
            }
            None => {
                let listener = saltydb_server::tls::Capped::new(listener, max_connections);
                tracing::info!(%addr, "listening");
                listening();
                saltydb_server::serve::serve(listener, router(reg), header, shutdown, grace).await;
                Ok::<(), String>(())
            }
        }
    })?;
    registry.shutdown();
    tracing::info!("SalTyDB stopped");
    Ok(())
}

/// The termination signal a service manager sends (`systemctl stop`).
#[cfg(unix)]
async fn terminated() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut signal) => {
            signal.recv().await;
        }
        Err(_) => std::future::pending::<()>().await,
    }
}

#[cfg(not(unix))]
async fn terminated() {
    std::future::pending::<()>().await
}

/// Running under the Windows service manager: the server reports its state
/// to it and stops when it says so.
#[cfg(windows)]
mod service {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::OnceLock;
    use std::time::Duration;

    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::{define_windows_service, service_dispatcher};

    /// The name is the registered service's (a process of its own is told
    /// which one it is by the service manager).
    const NAME: &str = "SalTyDB";
    static CONFIG: OnceLock<Option<PathBuf>> = OnceLock::new();

    define_windows_service!(ffi_service_main, service_main);

    pub fn start(config: Option<PathBuf>) -> Result<(), String> {
        let _ = CONFIG.set(config);
        service_dispatcher::start(NAME, ffi_service_main).map_err(|e| {
            format!("--service is for the Windows service manager to start ({e}); run saltydb without it in a console")
        })
    }

    fn service_main(_arguments: Vec<OsString>) {
        let handler = service_control_handler::register(NAME, |control| match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                saltydb_server::STOP.notify_one();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        });
        let Ok(handle) = handler else { return };
        let report = |state: ServiceState, exit: u32| {
            let _ = handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: state,
                controls_accepted: if state == ServiceState::Running {
                    ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
                } else {
                    ServiceControlAccept::empty()
                },
                exit_code: ServiceExitCode::Win32(exit),
                checkpoint: 0,
                // Recovering a large database takes its time.
                wait_hint: if state == ServiceState::StartPending {
                    Duration::from_secs(600)
                } else {
                    Duration::from_secs(60)
                },
                process_id: None,
            });
        };
        report(ServiceState::StartPending, 0);
        let config = CONFIG.get().cloned().flatten();
        let result = super::run(config, true, || report(ServiceState::Running, 0));
        // 1066: a service-specific error (the reason is in the event log file).
        report(ServiceState::Stopped, if result.is_ok() { 0 } else { 1066 });
    }
}

#[cfg(not(windows))]
mod service {
    use std::path::PathBuf;

    pub fn start(_config: Option<PathBuf>) -> Result<(), String> {
        Err("--service is for the Windows service manager; on Linux a systemd unit runs the server as it is (see docs/installation.md)".into())
    }
}
