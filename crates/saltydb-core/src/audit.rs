//! The audit log: model changes (objects created, changed, deleted; users
//! and groups) with the user who made them, as NDJSON lines in
//! `audit.ndjson` in the data folder, when `Engine.AuditLog` is on.
//!
//! The user a change is recorded for is the one the calling thread acts for
//! ([`act_as`]); changes made without one are recorded for `Admin`.

use std::cell::RefCell;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub const FILE: &str = "audit.ndjson";

/// Entries numbered in the order they are logged, each carrying a hash of
/// itself and of the entry before it.
pub trait Numbered: Serialize + DeserializeOwned {
    fn id(&self) -> u64;
    fn set_id(&mut self, id: u64);
    fn hash(&self) -> &str;
    fn set_hash(&mut self, hash: String);
}

/// One model change, sign-in or other event (the audit log).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: u64,
    pub time: u64,
    pub user: String,
    pub description: String,
    pub object_type: String,
    pub object_name: String,
    /// SHA-256 (hex) of the hash of the entry before it and of this entry
    /// written without it: an entry changed, removed or put in between
    /// breaks the chain from there on (see [`verify`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hash: String,
}

impl Numbered for AuditEntry {
    fn id(&self) -> u64 {
        self.id
    }
    fn set_id(&mut self, id: u64) {
        self.id = id;
    }
    fn hash(&self) -> &str {
        &self.hash
    }
    fn set_hash(&mut self, hash: String) {
        self.hash = hash;
    }
}

pub type AuditLog = Log<AuditEntry>;

/// The hash an entry carries: of the previous one's and of the entry as
/// written without its own.
fn chained(previous: &str, entry_without_hash: &[u8]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(previous.as_bytes());
    ctx.update(entry_without_hash);
    ctx.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// How long the log keeps itself.
#[derive(Debug, Clone, Copy)]
pub struct Keeping {
    /// The current file is put aside (renamed with the time) past this size.
    pub max_bytes: u64,
    /// Files put aside are deleted after this many days (0: never).
    pub keep_days: u32,
}

impl Default for Keeping {
    fn default() -> Self {
        Keeping { max_bytes: 100 << 20, keep_days: 0 }
    }
}

struct Writer {
    out: Option<BufWriter<File>>,
    /// Bytes in the current file.
    len: u64,
    /// The last entry's hash.
    last: String,
}

/// An append-only log of entries, one JSON line each, chained by hash, the
/// current file put aside past a size and the old ones deleted after a
/// time.
pub struct Log<T> {
    path: PathBuf,
    keeping: Keeping,
    out: Mutex<Writer>,
    next: AtomicU64,
    _of: std::marker::PhantomData<fn() -> T>,
}

/// The files of a log, oldest first: those put aside, then the current one.
fn files_of(path: &std::path::Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (path.parent(), path.file_stem().map(|s| s.to_string_lossy().into_owned())) else {
        return vec![path.to_path_buf()];
    };
    let prefix = format!("{stem}-");
    let mut aside: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".ndjson"))
        })
        .collect();
    aside.sort();
    aside.push(path.to_path_buf());
    aside
}

/// When a file of the log was put aside, by its name
/// (`<stem>-20261215T102030Z-000000000042.ndjson`), in seconds since the
/// Unix epoch.
fn put_aside_at(path: &std::path::Path, file: &std::path::Path) -> Option<u64> {
    let stem = path.file_stem()?.to_str()?;
    let name = file.file_name()?.to_str()?;
    let stamp = name.strip_prefix(stem)?.strip_prefix('-')?.split('-').next()?.as_bytes();
    if stamp.len() != 16 || stamp[8] != b'T' || stamp[15] != b'Z' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u32> {
        let digits = &stamp[r];
        digits.iter().all(u8::is_ascii_digit).then(|| digits.iter().fold(0, |n, d| n * 10 + u32::from(d - b'0')))
    };
    let (y, m, d) = (i64::from(num(0..4)?), num(4..6)?, num(6..8)?);
    let (h, min, sec) = (num(9..11)?, num(11..13)?, num(13..15)?);
    let day = crate::time::days_from_civil(y, m, d);
    if crate::time::civil_from_days(day) != (y, m, d) || h > 23 || min > 59 || sec > 59 {
        return None;
    }
    u64::try_from(day * 86_400 + i64::from(h * 3600 + min * 60 + sec)).ok()
}

/// Deletes the files of the log put aside more than `keep_days` before
/// `now` (seconds since the Unix epoch; `keep_days` 0: none), by the time
/// in their names: a rewrite puts its copies in place of the files, with the
/// times of new files. Files whose names hold no time are left.
fn prune_aside(path: &std::path::Path, keep_days: u32, now: u64) {
    if keep_days == 0 {
        return;
    }
    let keep = u64::from(keep_days) * 86_400;
    for old in files_of(path).into_iter().filter(|p| p != path) {
        if put_aside_at(path, &old).is_some_and(|at| now.saturating_sub(at) > keep) {
            let _ = fs::remove_file(&old);
        }
    }
}

/// The copy a rewrite writes of one of the log's files, beside it.
fn rewritten_copy(file: &std::path::Path) -> PathBuf {
    file.with_extension("ndjson.rewritten")
}

/// The mark a rewrite leaves while it puts its copies in place: present,
/// every copy was whole on the disk before the first was put in place.
fn rewrite_mark(path: &std::path::Path) -> PathBuf {
    path.with_extension("ndjson.rewriting")
}

/// Puts a rewrite's copies in place of their files, then takes its mark away.
fn put_rewritten(path: &std::path::Path, made: &[(PathBuf, PathBuf)]) -> std::io::Result<()> {
    // (A file a scanner or a backup agent holds a moment is waited out:
    // one refused would leave the chain broken between files.)
    for (aside, file) in made {
        crate::wal::rename_over(aside, file)?;
    }
    if let Some(dir) = path.parent() {
        crate::wal::sync_dir(dir);
    }
    fs::remove_file(rewrite_mark(path))
}

/// What a rewrite left when the server stopped in it: with its mark, the
/// copies not yet in place are put there (all were whole: the rewrite is
/// finished); without it, copies left half written are removed.
fn finish_rewrite(path: &std::path::Path) -> std::io::Result<()> {
    let left: Vec<(PathBuf, PathBuf)> =
        files_of(path).into_iter().map(|f| (rewritten_copy(&f), f)).filter(|(aside, _)| aside.is_file()).collect();
    if rewrite_mark(path).exists() {
        tracing::warn!(files = left.len(), "an audit log rewrite the server stopped in is finished");
        return put_rewritten(path, &left);
    }
    for (aside, _) in left {
        fs::remove_file(aside)?;
    }
    Ok(())
}

/// Takes a line that was not written whole off the end of a log's current
/// file (a write that failed half way, a server that stopped in one): the
/// next entry would be written onto its end, one line of two that is no
/// entry, and the chain would be reported broken there with nothing
/// changed. The file's length afterwards.
fn trim_partial_line(path: &std::path::Path) -> std::io::Result<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let len = f.metadata()?.len();
    // (A line is far shorter than what is read of the end.)
    let from = len.saturating_sub(1 << 20);
    f.seek(SeekFrom::Start(from))?;
    let mut tail = Vec::new();
    f.read_to_end(&mut tail)?;
    let whole = match tail.iter().rposition(|b| *b == b'\n') {
        Some(at) => from + at as u64 + 1,
        // (No line end in a file this short: all of it is the partial line.)
        None if from == 0 => 0,
        None => return Ok(len),
    };
    if whole < len {
        tracing::warn!(path = %path.display(), bytes = len - whole, "a partly written line taken off the end of the log");
        f.set_len(whole)?;
        f.sync_data()?;
    }
    Ok(whole)
}

/// The last entry of a log (only the end of the newest file with one is read).
fn last_entry<T: Numbered>(path: &std::path::Path) -> Option<T> {
    files_of(path).iter().rev().find_map(|p| {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = File::open(p).ok()?;
        let len = f.metadata().ok()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(1 << 16))).ok()?;
        let mut tail = Vec::new();
        f.read_to_end(&mut tail).ok()?;
        String::from_utf8_lossy(&tail).lines().rev().find_map(|l| serde_json::from_str::<T>(l).ok())
    })
}

impl<T: Numbered> Log<T> {
    pub fn open(path: PathBuf) -> Log<T> {
        Self::open_keeping(path, Keeping::default())
    }

    pub fn open_keeping(path: PathBuf, keeping: Keeping) -> Log<T> {
        // (A rewrite the server stopped in is finished, or its copies let go.)
        if let Err(e) = finish_rewrite(&path) {
            tracing::warn!(error = %e, "an audit log rewrite the server stopped in could not be finished");
        }
        // (What a stop in the middle of a line left goes first.)
        let trimmed = trim_partial_line(&path);
        if let Err(e) = &trimmed {
            tracing::warn!(error = %e, "the end of the audit log could not be checked");
        }
        // The last entry: the next id follows its id, the next hash its hash.
        let last = last_entry::<T>(&path);
        let next = last.as_ref().map_or(0, |e| e.id() + 1);
        let hash = last.map(|e| e.hash().to_string()).unwrap_or_default();
        let len = trimmed.unwrap_or_else(|_| fs::metadata(&path).map_or(0, |m| m.len()));
        Log {
            path,
            keeping,
            out: Mutex::new(Writer { out: None, len, last: hash }),
            next: AtomicU64::new(next),
            _of: std::marker::PhantomData,
        }
    }

    /// Appends changes (their ids and hashes are given here).
    pub fn append(&self, entries: Vec<T>) {
        if !entries.is_empty() {
            self.append_iter(entries.into_iter());
        }
    }

    /// Appends changes as they come (nothing is held but the line being
    /// written).
    pub fn append_iter(&self, entries: impl Iterator<Item = T>) {
        let mut w = self.out.lock();
        if w.len >= self.keeping.max_bytes {
            self.put_aside(&mut w);
        }
        if w.out.is_none() {
            match OpenOptions::new().create(true).append(true).open(&self.path) {
                Ok(f) => w.out = Some(BufWriter::with_capacity(1 << 16, f)),
                Err(e) => {
                    tracing::warn!(error = %e, "audit log cannot be written");
                    return;
                }
            }
        }
        for mut e in entries {
            e.set_id(self.next.fetch_add(1, Ordering::Relaxed));
            e.set_hash(String::new());
            let Ok(bare) = serde_json::to_vec(&e) else { continue };
            let hash = chained(&w.last, &bare);
            e.set_hash(hash.clone());
            let Ok(line) = serde_json::to_vec(&e) else { continue };
            let out = w.out.as_mut().expect("opened");
            if let Err(e) = out.write_all(&line).and_then(|()| out.write_all(b"\n")) {
                return self.after_failed_write(&mut w, &e);
            }
            w.len += line.len() as u64 + 1;
            w.last = hash;
        }
        if let Some(Err(e)) = w.out.as_mut().map(|out| out.flush()) {
            self.after_failed_write(&mut w, &e);
        }
    }

    /// After a write that failed: what may have reached the file of a line
    /// is taken off it, and the chain goes on from the last entry that is
    /// in the file (entries of this call that did not reach it are lost,
    /// and the log says so; the next entry was chained to them before, and
    /// written onto the end of half a line).
    fn after_failed_write(&self, w: &mut Writer, e: &std::io::Error) {
        tracing::warn!(error = %e, "an audit log entry could not be written");
        // (Nothing more of the buffer is written: not flushed as it goes.)
        if let Some(out) = w.out.take() {
            drop(out.into_parts());
        }
        match trim_partial_line(&self.path) {
            Ok(len) => w.len = len,
            Err(e) => tracing::warn!(error = %e, "the end of the audit log could not be checked"),
        }
        // (An empty current file: the chain goes on from the file put aside.)
        w.last = last_entry::<T>(&self.path).map(|e| e.hash().to_string()).unwrap_or_default();
    }

    /// Renames the current file with the time it was put aside (the chain
    /// goes on in the next one), and deletes files put aside longer ago
    /// than the log keeps them.
    fn put_aside(&self, w: &mut Writer) {
        if let Some(mut out) = w.out.take() {
            if let Err(e) = out.flush() {
                tracing::warn!(error = %e, "the audit log could not be flushed before being put aside");
            }
        }
        let stamp: String = crate::time::utc(crate::time::now_secs() as i64)
            .iso()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let stem = self.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let aside =
            self.path.with_file_name(format!("{stem}-{stamp}-{:012}.ndjson", self.next.load(Ordering::Relaxed)));
        match fs::rename(&self.path, &aside) {
            Ok(()) => w.len = 0,
            Err(e) => tracing::warn!(error = %e, "the audit log could not be put aside: it goes on growing"),
        }
        prune_aside(&self.path, self.keeping.keep_days, crate::time::now_secs());
    }

    /// Copies every file of the log into `dir`, with no entry being written
    /// meanwhile (a copy ends with a whole line). Gives the copies.
    pub fn copy_into(&self, dir: &std::path::Path) -> std::io::Result<Vec<PathBuf>> {
        let mut w = self.out.lock();
        if let Some(out) = w.out.as_mut() {
            out.flush()?;
        }
        let mut copies = Vec::new();
        for file in files_of(&self.path) {
            let Some(name) = file.file_name() else { continue };
            if !file.exists() {
                continue;
            }
            let to = dir.join(name);
            fs::copy(&file, &to)?;
            copies.push(to);
        }
        Ok(copies)
    }

    /// Changes entries where they lie, every file of the log, and makes the
    /// chain again over them (each entry's hash from the one before it, as
    /// written): `change` says whether it changed an entry. Gives how many
    /// were changed and the id of the first. A log whose chain is broken
    /// is not rewritten (that would make what was changed in it look
    /// whole). No entry is written meanwhile. A file without a change, and
    /// none before it, is left as it was. Every file is written aside
    /// before any takes the place of its old one: a write that fails leaves
    /// the log as it was (rather than its chain broken between a file
    /// rewritten and the next).
    pub fn rewrite(&self, change: impl FnMut(&mut T) -> bool) -> std::io::Result<(usize, Option<u64>)> {
        let mut w = self.out.lock();
        if let Some(mut out) = w.out.take() {
            out.flush()?;
        }
        verify(&self.path).map_err(|e| std::io::Error::other(format!("not rewritten: {e}")))?;
        let mut made = Vec::new();
        let written = self.write_rewritten(change, &mut made);
        let (previous, changed, first) = match written {
            Ok(done) => done,
            Err(e) => {
                for (aside, _) in &made {
                    let _ = fs::remove_file(aside);
                }
                return Err(e);
            }
        };
        if !made.is_empty() {
            // Every copy is on the disk: marked so, the copies left are put
            // in place when the log is opened next, if the server stops among
            // the renames (some files of the new chain, the rest of the old:
            // the chain broken between them for good, as no broken log is
            // rewritten, and the name left in the files not yet replaced).
            if let Err(e) = self.mark_rewritten() {
                for (aside, _) in &made {
                    let _ = fs::remove_file(aside);
                }
                return Err(e);
            }
            if let Err(e) = put_rewritten(&self.path, &made) {
                // (Not finished at the next open either: entries written
                // on meanwhile would be lost under the copies.)
                for (aside, _) in &made {
                    let _ = fs::remove_file(aside);
                }
                let _ = fs::remove_file(rewrite_mark(&self.path));
                return Err(e);
            }
        }
        w.last = previous;
        w.len = fs::metadata(&self.path).map_or(0, |m| m.len());
        Ok((changed, first))
    }

    /// Notes that the copies `rewrite` wrote are whole (see `finish_rewrite`).
    fn mark_rewritten(&self) -> std::io::Result<()> {
        File::create(rewrite_mark(&self.path))?.sync_all()?;
        if let Some(dir) = self.path.parent() {
            crate::wal::sync_dir(dir);
        }
        Ok(())
    }

    /// `rewrite`'s files, written aside (`made`: each beside the file it is
    /// to replace): the chain's last hash, how many entries were changed and
    /// the id of the first.
    fn write_rewritten(
        &self,
        mut change: impl FnMut(&mut T) -> bool,
        made: &mut Vec<(PathBuf, PathBuf)>,
    ) -> std::io::Result<(String, usize, Option<u64>)> {
        let (mut previous, mut changed, mut first) = (String::new(), 0usize, None);
        for file in files_of(&self.path) {
            let Ok(f) = File::open(&file) else { continue };
            let aside = rewritten_copy(&file);
            let mut out = BufWriter::with_capacity(1 << 16, File::create(&aside)?);
            made.push((aside.clone(), file.clone()));
            for line in BufReader::new(f).lines() {
                let line = line?;
                match serde_json::from_str::<T>(&line) {
                    Ok(mut e) => {
                        if change(&mut e) {
                            changed += 1;
                            first.get_or_insert(e.id());
                        }
                        e.set_hash(String::new());
                        let bare = serde_json::to_vec(&e).map_err(std::io::Error::other)?;
                        let hash = chained(&previous, &bare);
                        e.set_hash(hash.clone());
                        previous = hash;
                        out.write_all(&serde_json::to_vec(&e).map_err(std::io::Error::other)?)?;
                    }
                    // (Only an empty line: the chain was checked whole.)
                    Err(_) => out.write_all(line.as_bytes())?,
                }
                out.write_all(b"\n")?;
            }
            let out = out.into_inner().map_err(|e| e.into_error())?;
            if first.is_none() {
                drop(out);
                made.pop();
                fs::remove_file(&aside)?;
                continue;
            }
            out.sync_all()?;
        }
        Ok((previous, changed, first))
    }

    /// The entries `keep` accepts, oldest first, from every file.
    pub fn read(&self, mut keep: impl FnMut(&T) -> bool) -> Vec<T> {
        let mut out = Vec::new();
        self.each(|e| {
            if keep(&e) {
                out.push(e);
            }
            true
        });
        out
    }

    /// Gives every entry to `visit`, oldest first, as it is read (none is
    /// held), until `visit` answers false.
    pub fn each(&self, mut visit: impl FnMut(T) -> bool) {
        if let Some(w) = self.out.lock().out.as_mut() {
            let _ = w.flush();
        }
        for file in files_of(&self.path) {
            let Ok(f) = File::open(file) else { continue };
            for line in BufReader::new(f).lines().map_while(std::result::Result::ok) {
                if let Ok(e) = serde_json::from_str::<T>(&line) {
                    if !visit(e) {
                        return;
                    }
                }
            }
        }
    }
}

/// `text` with `name` replaced by `stand_in` wherever it stands alone, in
/// any case of letters (not inside a longer name: next to a letter or a
/// digit it is not the name); `None` where it is nowhere.
pub fn replace_name(text: &str, name: &str, stand_in: &str) -> Option<String> {
    let wanted: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
    if wanted.is_empty() {
        return None;
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let word = |c: char| c.is_alphanumeric();
    let mut out = String::new();
    let (mut at, mut copied, mut found) = (0, 0, false);
    while at < chars.len() {
        // The name's letters from here, as many as it has once lowered.
        let mut lowered = Vec::with_capacity(wanted.len());
        let mut end = at;
        while lowered.len() < wanted.len() && end < chars.len() {
            lowered.extend(chars[end].1.to_lowercase());
            end += 1;
        }
        let alone = at == 0 || !word(chars[at - 1].1);
        if lowered == wanted && alone && (end == chars.len() || !word(chars[end].1)) {
            let (from, to) = (chars[at].0, chars.get(end).map_or(text.len(), |c| c.0));
            out.push_str(&text[copied..from]);
            out.push_str(stand_in);
            copied = to;
            found = true;
            at = end;
        } else {
            at += 1;
        }
    }
    found.then(|| {
        out.push_str(&text[copied..]);
        out
    })
}

/// Checks an audit log's chain, every file of it, oldest first: the number
/// of entries checked, or where it breaks. An entry without a hash breaks
/// it: one put in without the chain's hash is one put in between.
pub fn verify(path: &std::path::Path) -> std::result::Result<usize, String> {
    let mut previous = String::new();
    let mut count = 0usize;
    for file in files_of(path) {
        let Ok(f) = File::open(&file) else { continue };
        for (n, line) in BufReader::new(f).lines().enumerate() {
            let line = line.map_err(|e| format!("{}: {e}", file.display()))?;
            if line.trim().is_empty() {
                continue;
            }
            let mut e: AuditEntry = serde_json::from_str(&line)
                .map_err(|e| format!("{} line {}: not an entry ({e})", file.display(), n + 1))?;
            count += 1;
            let given = std::mem::take(&mut e.hash);
            let bare = serde_json::to_vec(&e).map_err(|e| e.to_string())?;
            if chained(&previous, &bare) != given {
                return Err(format!(
                    "{} line {} (entry {}): the chain breaks here: this entry, or one before it, was changed, removed or put in between",
                    file.display(),
                    n + 1,
                    e.id
                ));
            }
            previous = given;
        }
    }
    Ok(count)
}

thread_local! {
    static ACTOR: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Runs `f` with this thread's changes recorded for `user`.
pub fn act_as<T>(user: &str, f: impl FnOnce() -> T) -> T {
    let prev = ACTOR.with(|a| a.replace(Some(user.to_string())));
    let out = f();
    ACTOR.with(|a| *a.borrow_mut() = prev);
    out
}

/// The user this thread acts for, if it was told (`act_as`).
pub fn acting() -> Option<String> {
    ACTOR.with(|a| a.borrow().clone())
}

/// Runs `f` acting for `user` when there is one (work handed to another
/// thread takes its caller's user with it).
pub fn acting_as<T>(user: Option<String>, f: impl FnOnce() -> T) -> T {
    match user {
        Some(u) => act_as(&u, f),
        None => f(),
    }
}

/// The user this thread's changes are recorded for.
pub fn actor() -> String {
    ACTOR.with(|a| a.borrow().clone()).unwrap_or_else(|| "Admin".to_string())
}

#[cfg(test)]
mod chain_tests {
    use super::*;

    fn entry(n: u32) -> AuditEntry {
        AuditEntry {
            id: 0,
            time: 1_795_000_000_000 + u64::from(n),
            user: "rowan".into(),
            description: format!("Cube created {n}"),
            object_type: "Cube".into(),
            object_name: format!("C{n}"),
            hash: String::new(),
        }
    }

    /// A line that was not written whole is taken off the end of the log
    /// where the server opens it and after a write that failed: the chain
    /// holds over what was written before and what is written after. (The
    /// next entry was written onto the end of the half line: the check
    /// reported a break with nothing changed.)
    #[test]
    fn a_partly_written_line_does_not_break_the_chain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let half = |path: &std::path::Path| {
            let mut f = OpenOptions::new().append(true).open(path).unwrap();
            f.write_all(br#"{"ID":99,"TimeStamp":1,"User":"row"#).unwrap();
        };
        {
            let log: AuditLog = Log::open(path.clone());
            log.append((0..3).map(entry).collect());
        }
        // The server stopped in the middle of a line.
        half(&path);
        assert!(verify(&path).is_err());
        let log: AuditLog = Log::open(path.clone());
        log.append(vec![entry(3)]);
        assert_eq!(verify(&path), Ok(4));
        // A write failed half way while the log was open.
        half(&path);
        {
            let mut w = log.out.lock();
            log.after_failed_write(&mut w, &std::io::Error::other("disk full"));
            assert_eq!(w.len, fs::metadata(&path).unwrap().len());
        }
        log.append(vec![entry(4), entry(5)]);
        assert_eq!(verify(&path), Ok(6));
        assert_eq!(log.read(|_| true).iter().map(|e| e.id).collect::<Vec<_>>(), [0, 1, 2, 3, 4, 5]);
        // A file that is half a line and nothing else.
        let other = dir.path().join("other.ndjson");
        fs::write(&other, b"{\"ID\":0,").unwrap();
        let log: AuditLog = Log::open(other.clone());
        log.append(vec![entry(0)]);
        assert_eq!(verify(&other), Ok(1));
    }

    /// A name is replaced where it stands alone, in any case of letters, not
    /// inside a longer name.
    #[test]
    fn a_name_is_replaced_where_it_stands_alone() {
        let r = |t: &str| replace_name(t, "Ann", "erased-1");
        assert_eq!(r("ann").as_deref(), Some("erased-1"));
        assert_eq!(r("Signed in: ANN, then Ann.").as_deref(), Some("Signed in: erased-1, then erased-1."));
        assert_eq!(r("Groups of 'ann' set"), Some("Groups of 'erased-1' set".into()));
        assert_eq!(r("Joanna and annex and ann2 and Joann"), None);
        assert_eq!(replace_name("x jo.doe@x.org y", "Jo.Doe@x.org", "s"), Some("x s y".into()));
        assert_eq!(replace_name("Ünal and ünal", "ÜNAL", "s"), Some("s and s".into()));
        assert_eq!(replace_name("anything", "", "s"), None);
    }

    /// A file of the log another program holds for a moment (a scanner, a
    /// backup agent) is rewritten once it is let go: the rewrite is not
    /// refused half way, its chain broken between the files replaced and
    /// the rest.
    #[test]
    fn a_rewrite_waits_out_a_file_held_for_a_moment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let log: AuditLog = Log::open_keeping(path.clone(), Keeping { max_bytes: 600, keep_days: 0 });
        for n in 0..12 {
            log.append(vec![entry(n)]);
        }
        let files = files_of(&path);
        assert!(files.len() > 2, "{files:?}");
        // (Held without leave to replace it, as such programs hold files on
        // Windows; elsewhere a held file is replaced at once.)
        #[cfg(windows)]
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            OpenOptions::new().read(true).share_mode(1).open(&files[1]).unwrap()
        };
        #[cfg(not(windows))]
        let held = File::open(&files[1]).unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(held);
        });
        let (changed, first) = log
            .rewrite(|e| {
                e.user = "erased".into();
                true
            })
            .unwrap();
        holder.join().unwrap();
        assert_eq!((changed, first), (12, Some(0)));
        assert_eq!(verify(&path), Ok(12));
        assert_eq!(log.read(|e| e.user == "erased").len(), 12);
    }

    /// Regression (robustness X15): files of the log put aside were deleted
    /// after `Engine.AuditLogKeepDays` by the time they were last written,
    /// and a rewrite (ForgetUser) puts new files in their place: those
    /// outlived the days kept. They go by the time in their names, whatever
    /// their times; files whose names hold none are left.
    #[test]
    fn files_put_aside_are_deleted_by_the_time_in_their_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let aside = |stamp: &str, id: u32| dir.path().join(format!("{stem}-{stamp}-{id:012}.ndjson"));
        let now = 1_797_336_000; // 2026-12-15T12:00:00Z
        let names = [
            aside("20261114T115959Z", 1),
            aside("20261114T120001Z", 2),
            aside("20261215T110000Z", 3),
            aside("20261131T000000Z", 4),
            aside("20261114", 5),
            dir.path().join(format!("{stem}-old.ndjson")),
            path.clone(),
        ];
        for f in &names {
            fs::write(f, "").unwrap();
        }
        // (The newest by name written long ago, the oldest just now.)
        let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(86_400);
        let file = fs::OpenOptions::new().write(true).open(&names[2]).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(long_ago)).unwrap();
        drop(file);
        prune_aside(&path, 31, now);
        let left: Vec<bool> = names.iter().map(|f| f.exists()).collect();
        assert_eq!(left, [false, true, true, true, true, true, true]);
        prune_aside(&path, 0, now + 1_000 * 86_400);
        assert!(names[1].exists(), "0: kept");
    }

    /// Entries rewritten where they lie, across the files the log was put
    /// aside into: the chain is made again and checks whole, the entries
    /// before the first changed file are left as they were, and the log goes
    /// on from the new chain; a log whose chain was broken is not rewritten.
    #[test]
    fn a_rewritten_log_checks_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let keeping = Keeping { max_bytes: 600, keep_days: 0 };
        let log: AuditLog = Log::open_keeping(path.clone(), keeping);
        for n in 0..12 {
            log.append(vec![entry(n)]);
        }
        let files = files_of(&path);
        assert!(files.len() > 2, "{files:?}");
        let first_file = fs::read(&files[0]).unwrap();
        let (changed, first) = log
            .rewrite(|e| {
                let hit = e.object_name == "C7" || e.object_name == "C9";
                if hit {
                    e.user = "erased".into();
                }
                hit
            })
            .unwrap();
        assert_eq!((changed, first), (2, Some(7)));
        assert_eq!(verify(&path), Ok(12));
        assert_eq!(fs::read(&files[0]).unwrap(), first_file, "a file before the first change is left");
        let users: Vec<String> = log.read(|_| true).into_iter().map(|e| e.user).collect();
        assert_eq!(users.iter().filter(|u| *u == "erased").count(), 2);
        // Written on from the new chain, and after reopening.
        log.append(vec![entry(12)]);
        assert_eq!(verify(&path), Ok(13));
        drop(log);
        let log: AuditLog = Log::open_keeping(path.clone(), keeping);
        log.append(vec![entry(13)]);
        assert_eq!(verify(&path), Ok(14));
        // Broken first: refused, nothing written.
        let aside = files_of(&path)[0].clone();
        let text = fs::read_to_string(&aside).unwrap();
        fs::write(&aside, text.replacen("Cube created 1", "Cube created 8", 1)).unwrap();
        assert!(log.rewrite(|_| true).is_err());
        assert!(fs::read_to_string(&aside).unwrap().contains("Cube created 8"));
        assert_eq!(log.read(|e| e.user == "rowan").len(), 12);
    }

    /// A rewrite that cannot write its last file leaves every file as it
    /// was: the chain still checks whole, the entries keep their user, and
    /// nothing written aside is left behind.
    #[test]
    fn a_rewrite_that_fails_leaves_the_log_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let keeping = Keeping { max_bytes: 600, keep_days: 0 };
        let log: AuditLog = Log::open_keeping(path.clone(), keeping);
        for n in 0..12 {
            log.append(vec![entry(n)]);
        }
        let files = files_of(&path);
        assert!(files.len() > 2, "{files:?}");
        let before: Vec<Vec<u8>> = files.iter().map(|f| fs::read(f).unwrap()).collect();
        // (The current file's copy cannot be made: a folder is in its way.)
        let blocked = path.with_extension("ndjson.rewritten");
        fs::create_dir(&blocked).unwrap();
        assert!(log
            .rewrite(|e| {
                e.user = "erased".into();
                true
            })
            .is_err());
        assert_eq!(verify(&path), Ok(12));
        let after: Vec<Vec<u8>> = files.iter().map(|f| fs::read(f).unwrap()).collect();
        assert!(before == after, "a file was changed");
        let aside: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().ends_with(".rewritten") && p.is_file())
            .collect();
        assert!(aside.is_empty(), "{aside:?}");
        // Written on whole.
        fs::remove_dir(&blocked).unwrap();
        log.append(vec![entry(12)]);
        assert_eq!(verify(&path), Ok(13));
    }

    /// Regression: a server that stopped among a rewrite's renames left the
    /// files put in place on the new chain and the rest on the old, the
    /// chain broken between them for good (a broken log is not rewritten)
    /// and the name in the files not yet replaced. Its copies, marked whole,
    /// are put in place when the log is opened; copies not marked whole
    /// (stopped while writing them) are removed and the log left as it was.
    #[test]
    fn a_rewrite_the_server_stopped_in_is_finished_at_the_next_open() {
        let erase = |e: &mut AuditEntry| {
            e.user = "erased".into();
            true
        };
        for marked in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(FILE);
            let keeping = Keeping { max_bytes: 600, keep_days: 0 };
            let log: AuditLog = Log::open_keeping(path.clone(), keeping);
            for n in 0..12 {
                log.append(vec![entry(n)]);
            }
            let files = files_of(&path);
            assert!(files.len() > 2, "{files:?}");
            let before: Vec<Vec<u8>> = files.iter().map(|f| fs::read(f).unwrap()).collect();
            {
                let mut w = log.out.lock();
                if let Some(mut out) = w.out.take() {
                    out.flush().unwrap();
                }
                let mut made = Vec::new();
                log.write_rewritten(erase, &mut made).unwrap();
                assert_eq!(made.len(), files.len());
                if marked {
                    // Stopped after the first file was put in place.
                    log.mark_rewritten().unwrap();
                    fs::rename(&made[0].0, &made[0].1).unwrap();
                }
            }
            drop(log);
            let log: AuditLog = Log::open_keeping(path.clone(), keeping);
            assert_eq!(verify(&path), Ok(12), "marked {marked}");
            let users: Vec<String> = log.read(|_| true).into_iter().map(|e| e.user).collect();
            let erased = users.iter().filter(|u| *u == "erased").count();
            assert_eq!(erased, if marked { 12 } else { 0 });
            if !marked {
                let after: Vec<Vec<u8>> = files.iter().map(|f| fs::read(f).unwrap()).collect();
                assert!(before == after, "a file was changed");
            }
            let left: Vec<_> = fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.to_string_lossy().ends_with(".rewritten") || p.to_string_lossy().ends_with(".rewriting"))
                .collect();
            assert!(left.is_empty(), "{left:?}");
            log.append(vec![entry(12)]);
            assert_eq!(verify(&path), Ok(13));
        }
    }

    /// Entries chain by hash across the files the log is put aside into and
    /// across reopening; a changed or removed entry breaks the chain there
    /// (security R5).
    #[test]
    fn the_chain_holds_and_shows_where_it_was_broken() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let keeping = Keeping { max_bytes: 600, keep_days: 0 };
        {
            let log: AuditLog = Log::open_keeping(path.clone(), keeping);
            log.append((0..6).map(entry).collect());
            for n in 6..12 {
                log.append(vec![entry(n)]);
            }
        }
        // Reopened: ids and the chain go on.
        let log: AuditLog = Log::open_keeping(path.clone(), keeping);
        log.append(vec![entry(12)]);
        let all = log.read(|_| true);
        assert_eq!(all.iter().map(|e| e.id).collect::<Vec<_>>(), (0..13).collect::<Vec<u64>>());
        assert!(files_of(&path).len() > 2, "put aside: {:?}", files_of(&path));
        assert_eq!(verify(&path), Ok(13));
        // One entry changed in a file put aside: the chain breaks at it.
        let aside = files_of(&path)[0].clone();
        let text = fs::read_to_string(&aside).unwrap();
        fs::write(&aside, text.replacen("Cube created 1", "Cube created 9", 1)).unwrap();
        let broken = verify(&path).unwrap_err();
        assert!(broken.contains("(entry 1)"), "{broken}");
        // Put back, then one removed: the next one breaks.
        fs::write(&aside, &text).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        fs::write(&aside, format!("{}\n{}\n", lines[0], lines[2..].join("\n"))).unwrap();
        assert!(verify(&path).unwrap_err().contains("(entry 2)"));
    }
}
