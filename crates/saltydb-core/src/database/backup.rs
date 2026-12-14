//! Online backups: a database copied while it takes writes, into a folder
//! that is a data folder of its own.
//!
//! A backup is the database as of one log position, whole: an image
//! written the way a checkpoint is (the model and each cube's recent
//! cells, referring to run files), the run and key-filter files it refers
//! to, the audit log and the documents kept in the data folder, and a
//! manifest (`backup.json`) with the length and CRC-32 of every file. It
//! holds no log: opened as a data folder, it starts at that position.
//!
//! Writers wait only while the cubes' stores are taken (as for a
//! checkpoint). Checkpoints wait while the image is written and the files
//! it refers to are given other names in the data folder (hard links, so
//! a checkpoint or a merge that drops them meanwhile leaves them); the
//! files are copied from those names afterwards, with checkpoints going on.
//! The backup is written under `<folder>.partial` and renamed when whole,
//! after it was read back and checked: a folder of that name without the
//! suffix is a whole backup.

use super::*;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Write};

/// The manifest of a backup.
pub const MANIFEST: &str = "backup.json";
/// The format of the manifest.
const FORMAT: u32 = 1;
/// The data folder's directories of the other names of a backup's files
/// (removed when the database opens, should a backup have stopped half way).
pub(super) const STAGING_PREFIX: &str = "backup-staging-";
/// The extension of a backup being written.
const PARTIAL: &str = "partial";

/// What a backup holds, as its manifest says.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct BackupManifest {
    pub format: u32,
    /// The version of SalTyDB that wrote it (the formats are not kept
    /// across versions while SalTyDB is in beta).
    pub version: String,
    pub database: String,
    /// The catalog log position it is of.
    pub lsn: u64,
    /// The position of every shard log.
    pub shard_lsns: Vec<(u32, u64)>,
    /// When it was taken (UTC, ISO 8601), and as milliseconds since 1970.
    pub created: String,
    pub created_ms: u64,
    pub files: Vec<BackupFile>,
}

/// A file of a backup: where it is in the backup's folder (`/` between
/// names), its length and its CRC-32.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct BackupFile {
    pub path: String,
    pub bytes: u64,
    pub crc32: u32,
}

/// A backup written or checked.
#[derive(Debug, Clone)]
pub struct BackupReport {
    pub path: PathBuf,
    pub lsn: u64,
    pub files: usize,
    pub bytes: u64,
    pub elapsed_ms: u64,
}

impl Database {
    /// Writes a backup into the configured `BackupDirectory`, in a folder
    /// of its own (`<directory>/<database>/<time>-<position>`), and removes
    /// the oldest beyond `BackupKeep`.
    pub fn backup(&self) -> Result<BackupReport> {
        let root = self.backup_root()?;
        // (Cell writes go to the shard logs: two backups can share the
        // catalog position, and a name.)
        let stamp: String = crate::time::iso_ms(now_ms()).chars().filter(char::is_ascii_alphanumeric).collect();
        let base = format!("{stamp}-{:020}", self.wal.last_lsn());
        let mut to = root.join(&base);
        let mut n = 1;
        while to.exists() || to.with_extension(PARTIAL).exists() {
            n += 1;
            to = root.join(format!("{base}-{n}"));
        }
        let report = self.backup_into(&to)?;
        self.prune_backups(&root);
        Ok(report)
    }

    /// The folder of this database's backups.
    fn backup_root(&self) -> Result<PathBuf> {
        let dir =
            self.config.storage.backup_directory.as_ref().ok_or_else(|| {
                Error::invalid("no backup folder is configured (Storage.BackupDirectory)".to_string())
            })?;
        Ok(dir.join(&self.config.name))
    }

    /// The backups in this database's folder, oldest first.
    pub fn backups(&self) -> Result<Vec<(PathBuf, BackupManifest)>> {
        let root = self.backup_root()?;
        let mut out: Vec<(PathBuf, BackupManifest)> = fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_none_or(|x| x != PARTIAL))
            .filter_map(|p| read_manifest(&p).ok().map(|m| (p, m)))
            .collect();
        out.sort_by(|a, b| (a.1.created_ms, &a.0).cmp(&(b.1.created_ms, &b.0)));
        Ok(out)
    }

    /// Removes the oldest backups beyond `BackupKeep`, and backups of this
    /// database that did not finish (no backup is being written: the
    /// caller holds the backup lock or wrote the newest).
    fn prune_backups(&self, root: &Path) {
        let keep = self.config.storage.backup_keep.max(1) as usize;
        if let Ok(all) = self.backups() {
            for (path, _) in all.iter().take(all.len().saturating_sub(keep)) {
                if let Err(e) = fs::remove_dir_all(path) {
                    tracing::warn!(path = %path.display(), error = %e, "an old backup could not be removed");
                }
            }
        }
        for e in fs::read_dir(root).into_iter().flatten().flatten() {
            if e.path().extension().is_some_and(|x| x == PARTIAL) {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }

    /// Writes a backup of the database into the folder `to`, which must not
    /// exist (or be empty) and must lie outside the data folder; it is read
    /// back and checked before it is given its name.
    pub fn backup_into(&self, to: &Path) -> Result<BackupReport> {
        let started = Instant::now();
        let dir = self.config.storage.data_directory.clone();
        let Some(_one) = self.backup_lock.try_lock() else {
            return Err(Error::invalid("a backup of this database is being written".to_string()));
        };
        check_target(&dir, to)?;
        let partial = to.with_extension(PARTIAL);
        if partial.exists() {
            fs::remove_dir_all(&partial)?;
        }
        fs::create_dir_all(checkpoint::runs_dir(&partial))?;
        let staging = dir.join(format!("{STAGING_PREFIX}{}-{}", std::process::id(), now_ms()));
        let written = (|| -> Result<BackupReport> {
            let (lsn, shard_lsns, staged) = self.backup_image(&dir, &partial, &staging)?;
            let mut files = Vec::new();
            // The run and filter files, from the other names given them.
            for name in &staged {
                let rel = format!("runs/{name}");
                let (bytes, crc32) = place(&staging.join(name), &partial.join(&rel))?;
                files.push(BackupFile { path: rel, bytes, crc32 });
            }
            let _ = fs::remove_dir_all(&staging);
            let image = checkpoint::checkpoint_path(&partial, lsn);
            let (bytes, crc32) = hash_file(&image)?;
            files.push(BackupFile { path: file_name(&image), bytes, crc32 });
            // The audit log, with no entry being written meanwhile.
            for copy in self.audit.copy_into(&partial)? {
                let (bytes, crc32) = hash_synced(&copy)?;
                files.push(BackupFile { path: file_name(&copy), bytes, crc32 });
            }
            // Documents kept in the data folder (a \`FileDirectory\` of
            // their own is backed up as the folder it is).
            if self.config.processes.file_directory.as_ref().is_none_or(|d| *d == dir) {
                for e in fs::read_dir(&dir)?.flatten() {
                    let path = e.path();
                    if path.extension().is_some_and(|x| x == "blb") && path.is_file() {
                        let to = partial.join(e.file_name());
                        let (bytes, crc32) = copy_hashed(&path, &to)?;
                        files.push(BackupFile { path: file_name(&to), bytes, crc32 });
                    }
                }
            }
            files.sort_by(|a, b| a.path.cmp(&b.path));
            let created_ms = now_ms();
            let manifest = BackupManifest {
                format: FORMAT,
                version: env!("CARGO_PKG_VERSION").to_string(),
                database: self.config.name.clone(),
                lsn,
                shard_lsns,
                created: crate::time::iso_ms(created_ms),
                created_ms,
                files,
            };
            let text = serde_json::to_vec_pretty(&manifest).map_err(|e| Error::Stored(e.to_string()))?;
            let mut f = File::create(partial.join(MANIFEST))?;
            f.write_all(&text)?;
            f.sync_all()?;
            crate::wal::sync_dir(&checkpoint::runs_dir(&partial));
            crate::wal::sync_dir(&partial);
            // Read back and checked before it is a backup.
            verify_backup(&partial)
        })();
        let _ = fs::remove_dir_all(&staging);
        let report = match written {
            Ok(r) => r,
            Err(e) => {
                let _ = fs::remove_dir_all(&partial);
                return Err(Error::Stored(format!("the backup into {} failed: {e}", to.display())));
            }
        };
        if to.exists() {
            fs::remove_dir(to)?;
        }
        crate::wal::rename_over(&partial, to)?;
        if let Some(parent) = to.parent() {
            crate::wal::sync_dir(parent);
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        tracing::info!(path = %to.display(), lsn = report.lsn, files = report.files, bytes = report.bytes, elapsed_ms, "backup written");
        Ok(BackupReport { path: to.to_path_buf(), elapsed_ms, ..report })
    }

    /// Writes the backup's image into `partial` and gives the files it
    /// refers to other names in `staging`, with no checkpoint meanwhile
    /// (it removes the files no checkpoint refers to). Gives the position,
    /// the shards' positions and the names of the files.
    fn backup_image(&self, dir: &Path, partial: &Path, staging: &Path) -> Result<(u64, Vec<(u32, u64)>, Vec<String>)> {
        if let Some(reason) = self.damage() {
            return Err(Error::Stored(format!("no backup is written: {reason}")));
        }
        let _ckpt = self.checkpoint_lock.lock();
        if self.shutdown.load(Ordering::Acquire) {
            return Err(Error::Stored("no backup is written: the database is shut down".into()));
        }
        let (model, stores, lsn, shard_lsns, sandboxes) = {
            let _gate = crate::cancel::write(&self.gate, || "the database's writers to end".into());
            let lsn = self.wal.last_lsn();
            let shard_lsns: Vec<(u32, u64)> =
                self.shards.all_logs().iter().map(|(id, log)| (*id, log.last_lsn())).collect();
            let model = self.model();
            let stores: Vec<(Arc<Cube>, CellStore)> = model
                .cubes()
                .filter(|c| c.attribute_dimension().is_none())
                .map(|c| (c.clone(), c.clone_store()))
                .collect();
            let sandboxes = sandboxes_now(&model);
            (model, stores, lsn, shard_lsns, sandboxes)
        };
        let data = image_header(&model, &stores, lsn, shard_lsns.clone(), sandboxes);
        let refs: Vec<&CellStore> = stores.iter().map(|(_, s)| s).collect();
        // (Runs with no file yet are written to one in the data folder, as
        // a checkpoint would: the next checkpoint refers to it.)
        let files = checkpoint::RunFiles::new(dir, &self.run_ids);
        checkpoint::write(partial, &data, &refs, &files)?;
        fs::create_dir_all(staging)?;
        let mut names = Vec::new();
        for (_, _, path) in files.used_files() {
            let name = file_name(&path);
            checkpoint::link_or_copy(&path, &staging.join(&name))?;
            names.push(name);
        }
        Ok((lsn, shard_lsns, names))
    }
}

/// Refuses a folder that is not empty, or that lies inside the data folder
/// (or holds it).
fn check_target(dir: &Path, to: &Path) -> Result<()> {
    let full = |p: &Path| -> PathBuf {
        let p = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
        // (The folder and the folders above it may not exist yet: the real
        // path of the nearest that does, and the rest after it, `..` taken
        // back. On Windows a real path is written `\\?\` first: one not
        // made real does not compare with it.)
        let mut base = p.as_path();
        let mut rest = Vec::new();
        let real = loop {
            if let Ok(real) = base.canonicalize() {
                break real;
            }
            match (base.parent(), base.file_name()) {
                (Some(up), Some(name)) => {
                    rest.push(name.to_os_string());
                    base = up;
                }
                _ => return p,
            }
        };
        let mut out = real;
        for name in rest.iter().rev() {
            match Path::new(name).components().next() {
                Some(std::path::Component::ParentDir) => {
                    out.pop();
                }
                Some(std::path::Component::CurDir) => {}
                _ => out.push(name),
            }
        }
        out
    };
    let (dir, to) = (dir.canonicalize().unwrap_or_else(|_| full(dir)), full(to));
    if to.starts_with(&dir) || dir.starts_with(&to) {
        return Err(Error::invalid(format!(
            "a backup is written outside the data folder ({} and {})",
            to.display(),
            dir.display()
        )));
    }
    if fs::read_dir(&to).is_ok_and(|mut d| d.next().is_some()) {
        return Err(Error::invalid(format!("the folder {} is not empty", to.display())));
    }
    Ok(())
}

/// Reads a backup's manifest.
fn read_manifest(dir: &Path) -> Result<BackupManifest> {
    let path = dir.join(MANIFEST);
    let text = fs::read(&path).map_err(|e| Error::Stored(format!("{}: {e}", path.display())))?;
    let m: BackupManifest = serde_json::from_slice(&text)
        .map_err(|e| Error::Stored(format!("{}: not a backup manifest ({e})", path.display())))?;
    if m.format != FORMAT {
        return Err(Error::Stored(format!("{}: format {} is not known", path.display(), m.format)));
    }
    Ok(m)
}

/// Checks a backup: every file the manifest lists is there with its length
/// and CRC-32, nothing else is there that a data folder would read, and the
/// image reads whole, with every run file it refers to read through and
/// checked against its checksums. Nothing in the folder is changed.
pub fn verify_backup(dir: &Path) -> Result<BackupReport> {
    let started = Instant::now();
    let m = read_manifest(dir)?;
    let mut bytes = 0u64;
    for f in &m.files {
        if f.path.split('/').any(|p| p.is_empty() || p == "." || p == "..") {
            return Err(Error::Stored(format!("{}: a file outside the backup ({})", dir.display(), f.path)));
        }
        let path = dir.join(&f.path);
        let (len, crc) = hash_file(&path).map_err(|e| Error::Stored(format!("{}: {e}", path.display())))?;
        if len != f.bytes || crc != f.crc32 {
            return Err(Error::Stored(format!(
                "{} is not as the backup wrote it ({len} bytes, CRC-32 {crc:08x}; written: {} bytes, {:08x})",
                path.display(),
                f.bytes,
                f.crc32
            )));
        }
        bytes += len;
    }
    let listed: std::collections::HashSet<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
    let checkpoints = checkpoint::list_checkpoints(dir)?;
    match checkpoints.as_slice() {
        [(lsn, path)] if *lsn == m.lsn && listed.contains(file_name(path).as_str()) => {
            crate::store::checking_run_files(|| checkpoint::read(path, |_| Ok(()), |_| Ok(())))?;
        }
        _ => {
            return Err(Error::Stored(format!(
                "{}: the image of position {} is not the only one",
                dir.display(),
                m.lsn
            )))
        }
    }
    for e in fs::read_dir(checkpoint::runs_dir(dir)).into_iter().flatten().flatten() {
        let rel = format!("runs/{}", e.file_name().to_string_lossy());
        if !listed.contains(rel.as_str()) {
            return Err(Error::Stored(format!("{}: {rel} is not one of the backup's files", dir.display())));
        }
    }
    Ok(BackupReport {
        path: dir.to_path_buf(),
        lsn: m.lsn,
        files: m.files.len(),
        bytes,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Puts a file given another name in the data folder into the backup:
/// another name again where the file system gives one (the same volume),
/// otherwise a copy. Gives its length and CRC-32.
fn place(from: &Path, to: &Path) -> std::io::Result<(u64, u32)> {
    if fs::hard_link(from, to).is_ok() {
        return hash_file(to);
    }
    copy_hashed(from, to)
}

/// Copies a file, on disk before it returns, giving the length and CRC-32
/// of what was read.
fn copy_hashed(from: &Path, to: &Path) -> std::io::Result<(u64, u32)> {
    let mut r = File::open(from)?;
    let mut w = File::create(to)?;
    let mut h = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut len = 0u64;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        w.write_all(&buf[..n])?;
        len += n as u64;
    }
    w.sync_all()?;
    Ok((len, h.finalize()))
}

/// The length and CRC-32 of a file copied by another means, made durable.
fn hash_synced(path: &Path) -> std::io::Result<(u64, u32)> {
    // (Windows flushes a file only through a handle that may write.)
    fs::OpenOptions::new().write(true).open(path)?.sync_all()?;
    hash_file(path)
}

fn hash_file(path: &Path) -> std::io::Result<(u64, u32)> {
    let mut r = File::open(path)?;
    let mut h = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut len = 0u64;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            return Ok((len, h.finalize()));
        }
        h.update(&buf[..n]);
        len += n as u64;
    }
}

/// Writes backups every `BackupEveryHours` while the database is open: the
/// first that long after the newest one there is (or after the start).
pub(super) fn spawn_backups(db: Weak<Database>, every: Duration) {
    let started = std::thread::Builder::new().name("saltydb-backup".into()).spawn(move || {
        let newest =
            |db: &Database| db.backups().ok().and_then(|b| b.last().map(|(_, m)| m.created_ms)).unwrap_or_else(now_ms);
        let mut due = {
            let Some(db) = db.upgrade() else { return };
            newest(&db).saturating_add(every.as_millis() as u64)
        };
        loop {
            std::thread::sleep(Duration::from_secs(30));
            let Some(db) = db.upgrade() else { return };
            if db.shutdown.load(Ordering::Acquire) {
                return;
            }
            if now_ms() < due {
                continue;
            }
            match db.backup() {
                Ok(_) => due = now_ms().saturating_add(every.as_millis() as u64),
                Err(e) => {
                    tracing::error!(error = %e, "scheduled backup failed: tried again in an hour");
                    due = now_ms().saturating_add(3_600_000);
                }
            }
        }
    });
    not_started("saltydb-backup", started.err());
}
