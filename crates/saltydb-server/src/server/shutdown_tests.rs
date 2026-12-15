use super::*;

/// A stopping server waits for the work still running (a chore, a
/// process `RunProcess` started) before it shuts its databases down,
/// and cancels what goes on past `Server.ShutdownSeconds` (robustness
/// D2).
#[test]
fn running_work_is_joined_before_the_databases_shut_down() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = crate::config::DatabaseConfig::in_dir("db", dir.path().to_path_buf());
    db.storage.sync_mode = saltydb_core::config::SyncMode::Never;
    let mut config = Config { databases: vec![db], ..Config::default() };
    config.server.shutdown_seconds = 1;
    let registry = Registry::open(&config).unwrap();
    // Work that ends on its own a moment after the server stops.
    let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let work = registry.threads.register("db", "Process", "Admin", "RunProcess: p".into(), None);
    let flag = ended.clone();
    let worker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, Ordering::SeqCst);
        drop(work);
    });
    registry.shutdown();
    assert!(ended.load(Ordering::SeqCst), "the databases were shut down while the work ran");
    worker.join().unwrap();
    // Work that does not end is cancelled after the time given.
    let work = registry.threads.register("db", "Chore", "Admin", "Chore: c".into(), None);
    let token = work.info.token.clone();
    let worker = std::thread::spawn(move || {
        while !token.is_cancelled() {
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(work);
    });
    let started = Instant::now();
    registry.shutdown();
    assert!(started.elapsed() >= Duration::from_secs(1), "{:?}", started.elapsed());
    worker.join().unwrap();
}
