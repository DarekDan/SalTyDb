//! A first password written in clear in the configuration file
//! (`Security.AdminPassword`): when the server starts it is hashed, and the
//! file is written again with `AdminPasswordHash` and the hash in its place,
//! everything else in the file as it was. A sealed `AdminPassword` and the
//! password of the environment are not the file's clear text: left alone.

use std::ops::Range;
use std::path::{Path, PathBuf};

use saltydb_core::{Error, Result};

use crate::config::Config;

const KEY: &str = "AdminPassword";
const HASH_KEY: &str = "AdminPasswordHash";

/// Hashes every clear `Security.AdminPassword` of the configuration file
/// and writes the file again without them (see the module). The names of
/// the databases whose password was hashed: none, and the file is not
/// touched. A file that cannot be written again is an error: the server
/// does not run on with a password in clear on the disk.
pub fn hash_in_file(path: &Path) -> Result<Vec<String>> {
    let text =
        std::fs::read_to_string(path).map_err(|e| Error::Config(format!("cannot read {}: {e}", path.display())))?;
    let named = |e: Error| match e {
        Error::Config(msg) => Error::Config(format!("{}: {msg}", path.display())),
        other => other,
    };
    let cfg = Config::from_json(&text).map_err(named)?;
    let mut hashed = Vec::new();
    let mut names = Vec::new();
    for (index, db) in cfg.databases.iter().enumerate() {
        let password = &db.security.admin_password;
        if password.is_empty() || saltydb_core::secrets::is_sealed(password) {
            continue;
        }
        allowed(&db.name, &db.security, password).map_err(named)?;
        hashed.push((index, crate::auth::hash_password(password)));
        names.push(db.name.clone());
    }
    if hashed.is_empty() {
        return Ok(names);
    }
    let rewritten = with_hashes(&text, &hashed).map_err(named)?;
    replace_file(path, &rewritten).map_err(|e| {
        Error::Config(format!(
            "{}: Security.AdminPassword is in clear text and the file cannot be written again with its hash in its place ({e}): let the server write the file and its folder for this start, or give AdminPasswordHash instead (make it with `saltydb --hash-password`), seal the password (`saltydb --seal`), or set SALTYDB_ADMIN_PASSWORD in the environment",
            path.display()
        ))
    })?;
    Ok(names)
}

/// The database's password rules (`PasswordMinimumLength`,
/// `PasswordDenyCommon`), which the password in the file keeps as any other.
fn allowed(database: &str, security: &saltydb_core::config::SecurityConfig, password: &str) -> Result<()> {
    let min = security.password_minimum_length;
    if password.chars().count() < min {
        return Err(Error::Config(format!(
            "database '{database}': Security.AdminPassword must have at least {min} characters (Security.PasswordMinimumLength)"
        )));
    }
    if security.password_deny_common && saltydb_core::security::common_password(password) {
        return Err(Error::Config(format!(
            "database '{database}': Security.AdminPassword is one of the passwords tried first by anyone guessing (Security.PasswordDenyCommon): choose another"
        )));
    }
    Ok(())
}

/// The configuration's text with `AdminPassword` and its value replaced by
/// `AdminPasswordHash` and the hash, for each database given by its place
/// in `Databases`; every other byte as it was. Read again, the result is
/// the configuration that change makes of the first, or it is an error.
fn with_hashes(text: &str, hashed: &[(usize, String)]) -> Result<String> {
    let lost = || Error::Config("Security.AdminPassword is not found in the file's text".into());
    let top = Scan::at(text, 0).members().ok_or_else(lost)?;
    let databases = member(text, &top, "Databases").ok_or_else(lost)?;
    let databases = Scan::at(text, databases.start).elements().ok_or_else(lost)?;
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    for (index, hash) in hashed {
        let database = databases.get(*index).ok_or_else(lost)?;
        let database = Scan::at(text, database.start).members().ok_or_else(lost)?;
        let security = member(text, &database, "Security").ok_or_else(lost)?;
        let security = Scan::at(text, security.start).members().ok_or_else(lost)?;
        let (key, value) = security.iter().find(|(k, _)| key_is(text, k, KEY)).ok_or_else(lost)?;
        edits.push((key.clone(), format!("\"{HASH_KEY}\"")));
        edits.push((value.clone(), serde_json::to_string(hash).map_err(|e| Error::Config(e.to_string()))?));
    }
    let mut out = text.to_string();
    edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
    for (span, with) in edits {
        out.replace_range(span, &with);
    }
    same_but_for_the_hashes(text, &out, hashed)?;
    Ok(out)
}

/// What is written must be the configuration that was read, but for the
/// hashes: both texts read as JSON, whatever found the places to change.
fn same_but_for_the_hashes(before: &str, after: &str, hashed: &[(usize, String)]) -> Result<()> {
    let wrong = || {
        Error::Config(
            "Security.AdminPassword could not be replaced by its hash in the file's text: give AdminPasswordHash instead (make it with `saltydb --hash-password`)".into(),
        )
    };
    let parsed = |t: &str| serde_json::from_str::<serde_json::Value>(t).map_err(|_| wrong());
    let mut expected = parsed(before)?;
    for (index, hash) in hashed {
        let security = expected["Databases"][*index]["Security"].as_object_mut().ok_or_else(wrong)?;
        security.remove(KEY);
        security.insert(HASH_KEY.into(), serde_json::Value::String(hash.clone()));
    }
    if parsed(after)? != expected {
        return Err(wrong());
    }
    Ok(())
}

fn key_is(text: &str, key: &Range<usize>, name: &str) -> bool {
    serde_json::from_str::<String>(&text[key.clone()]).is_ok_and(|k| k == name)
}

/// The value of an object's member, by the member's name.
fn member(text: &str, members: &[(Range<usize>, Range<usize>)], name: &str) -> Option<Range<usize>> {
    members.iter().find(|(k, _)| key_is(text, k, name)).map(|(_, v)| v.clone())
}

/// Where the values of a JSON text are (a text that was read as JSON
/// before: it tells places, not whether the text is JSON).
struct Scan<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Scan<'a> {
    fn at(text: &'a str, at: usize) -> Self {
        Scan { bytes: text.as_bytes(), at }
    }

    fn space(&mut self) {
        while self.bytes.get(self.at).is_some_and(|b| b.is_ascii_whitespace()) {
            self.at += 1;
        }
    }

    fn take(&mut self, byte: u8) -> Option<()> {
        (self.bytes.get(self.at) == Some(&byte)).then(|| self.at += 1)
    }

    /// A string, quotes and all.
    fn string(&mut self) -> Option<Range<usize>> {
        let start = self.at;
        self.take(b'"')?;
        loop {
            match self.bytes.get(self.at)? {
                b'"' => {
                    self.at += 1;
                    return Some(start..self.at);
                }
                b'\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
    }

    /// Any value, the space before it skipped.
    fn value(&mut self) -> Option<Range<usize>> {
        self.space();
        let start = self.at;
        match self.bytes.get(self.at)? {
            b'"' => return self.string(),
            b'{' => {
                self.members()?;
            }
            b'[' => {
                self.elements()?;
            }
            _ => {
                while self.bytes.get(self.at).is_some_and(|b| !b.is_ascii_whitespace() && !b",]}".contains(b)) {
                    self.at += 1;
                }
            }
        }
        (self.at > start).then_some(start..self.at)
    }

    /// An object's members: where each key and each value is.
    fn members(&mut self) -> Option<Vec<(Range<usize>, Range<usize>)>> {
        self.space();
        self.take(b'{')?;
        let mut members = Vec::new();
        self.space();
        if self.take(b'}').is_some() {
            return Some(members);
        }
        loop {
            self.space();
            let key = self.string()?;
            self.space();
            self.take(b':')?;
            members.push((key, self.value()?));
            self.space();
            if self.take(b',').is_none() {
                return self.take(b'}').map(|()| members);
            }
        }
    }

    /// An array's elements.
    fn elements(&mut self) -> Option<Vec<Range<usize>>> {
        self.space();
        self.take(b'[')?;
        let mut elements = Vec::new();
        self.space();
        if self.take(b']').is_some() {
            return Some(elements);
        }
        loop {
            elements.push(self.value()?);
            self.space();
            if self.take(b',').is_none() {
                return self.take(b']').map(|()| elements);
            }
        }
    }
}

/// Writes the file again in one step: the new text to a file beside it,
/// with the old file's permissions, which then takes its place. A reader
/// sees the old file or the new one, never a part of either. A file marked
/// read-only is not replaced.
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    // (A link to the file: the file it leads to is the one replaced.)
    let path = std::fs::canonicalize(path)?;
    let meta = std::fs::metadata(&path)?;
    if meta.permissions().readonly() {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "the file is read-only"));
    }
    // Nor one the server may not write, though its folder lets the server
    // put another file in its place (another owner's file, or one whose
    // owner's write is taken away): replaced, it was the server's own from
    // then on, which the server could change at will.
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|e| std::io::Error::new(e.kind(), format!("the server may not write the file: {e}")))?,
    );
    let beside = beside(&path);
    let _ = std::fs::remove_file(&beside);
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&beside)?;
        file.write_all(text.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            // (The owner too where the server may give files away: else the
            // file is the server's own, which reads it either way.)
            let _ = std::os::unix::fs::fchown(&file, Some(meta.uid()), Some(meta.gid()));
            file.set_permissions(meta.permissions())?;
        }
        file.sync_all()?;
        drop(file);
        put_in_place(&beside, &path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    written
}

/// The file the new text is written to first, in the same folder (so that
/// taking the place of the old one is a rename on one volume).
fn beside(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.new", std::process::id()));
    path.with_file_name(name)
}

#[cfg(not(windows))]
fn put_in_place(new: &Path, old: &Path) -> std::io::Result<()> {
    std::fs::rename(new, old)?;
    // (The folder too: the rename is on the disk when the server goes on.)
    if let Some(folder) = old.parent() {
        std::fs::File::open(folder)?.sync_all()?;
    }
    Ok(())
}

/// (The replaced file's access control list, attributes and owner are the
/// new file's.)
#[cfg(windows)]
fn put_in_place(new: &Path, old: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let (old, new) = (wide(old), wide(new));
    // SAFETY: both names are NUL-terminated UTF-16 that outlive the call;
    // the other pointers are optional and null.
    let done =
        unsafe { ReplaceFileW(old.as_ptr(), new.as_ptr(), std::ptr::null(), 0, std::ptr::null(), std::ptr::null()) };
    if done == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWORD: &str = "harbour-key-of-the-quay";

    fn file(dir: &Path, text: &str) -> PathBuf {
        let path = dir.join("saltydb.json");
        std::fs::write(&path, text).unwrap();
        path
    }

    fn basic(security: &str) -> String {
        format!(r#"{{ "Databases": [{{ "Name": "d", "Security": {{ "Mode": "Basic", {security} }} }}] }}"#)
    }

    /// A clear `AdminPassword` in the file is taken at start: the file then
    /// holds its hash as `AdminPasswordHash` and the password nowhere, every
    /// other byte of it (order, spacing, line ends, the other databases) as
    /// it was; and the configuration read from it signs the password in.
    #[test]
    fn a_clear_admin_password_is_hashed_in_the_file_and_the_rest_of_the_file_kept() {
        let dir = tempfile::tempdir().unwrap();
        let before = format!(
            "{{\r\n\t\"Server\" : {{ \"Port\": 8081 }},\n  \"Databases\": [\n    {{ \"Name\": \"first\",   \"Storage\": {{ \"DataDirectory\": \"a\" }} }},\n    {{ \"Security\": {{ \"AdminUser\":\"Skipper\"  ,  \"AdminPassword\"\n : \t\"{PASSWORD}\" , \"Mode\": \"Basic\" }},\n      \"Name\": \"second\", \"Storage\": {{ \"DataDirectory\": \"b\" }} }}\n  ]\n}}\n\n"
        );
        let path = file(dir.path(), &before);
        assert_eq!(hash_in_file(&path).unwrap(), ["second"]);
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(!after.contains(PASSWORD), "the password is gone from the file");
        let cfg = Config::load(&path).unwrap();
        let security = &cfg.databases[1].security;
        assert!(security.admin_password.is_empty());
        assert!(crate::auth::is_password_hash(&security.admin_password_hash));
        assert!(crate::auth::verify_password(&security.admin_password_hash, PASSWORD));
        assert!(!crate::auth::verify_password(&security.admin_password_hash, "another-password"));
        let expected = before
            .replace("\"AdminPassword\"", "\"AdminPasswordHash\"")
            .replace(&format!("\"{PASSWORD}\""), &format!("\"{}\"", security.admin_password_hash));
        assert_eq!(after, expected, "every other byte is as it was");
        // The next start finds nothing to hash and leaves the file alone.
        assert!(hash_in_file(&path).unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "no file is left beside it");
    }

    /// A password written with JSON escapes, in a key written with them,
    /// is the password hashed; a string elsewhere that looks like the
    /// member is not touched.
    #[test]
    fn a_password_with_escapes_is_hashed_as_the_password_it_spells() {
        let dir = tempfile::tempdir().unwrap();
        let before = r#"{ "Databases": [{ "Name": "d", "Security": { "Mode": "Basic", "AdminUser": "\"AdminPassword\": \"x\"", "Admin\u0050assword": "quay \"\\ \u00e9 } ] , side" } }] }"#;
        let path = file(dir.path(), before);
        assert_eq!(hash_in_file(&path).unwrap(), ["d"]);
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.databases[0].security.admin_user, "\"AdminPassword\": \"x\"");
        assert!(crate::auth::verify_password(
            &cfg.databases[0].security.admin_password_hash,
            "quay \"\\ \u{e9} } ] , side"
        ));
    }

    /// Sealed values, a hash and a file without a password are not the
    /// file's clear text: the file is not written.
    #[test]
    fn a_sealed_password_and_a_hash_are_left_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        for security in [
            r#""AdminPassword": "sealed:v1:abc""#,
            r#""AdminPasswordHash": "$argon2id$v=19$m=19456,t=2,p=1$x$y""#,
            r#""AdminUser": "Skipper""#,
        ] {
            let before = basic(security);
            let path = file(dir.path(), &before);
            let mut read_only = std::fs::metadata(&path).unwrap().permissions();
            read_only.set_readonly(true);
            std::fs::set_permissions(&path, read_only).unwrap();
            assert!(hash_in_file(&path).unwrap().is_empty(), "{security}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
            let mut writable = std::fs::metadata(&path).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            writable.set_readonly(false);
            std::fs::set_permissions(&path, writable).unwrap();
        }
    }

    /// Several databases of one file: each clear password gets a hash of
    /// its own, the sealed one stays.
    #[test]
    fn each_database_of_the_file_gets_its_own_hash() {
        let dir = tempfile::tempdir().unwrap();
        let db = |name: &str, password: &str| {
            format!(
                r#"{{ "Name": "{name}", "Storage": {{ "DataDirectory": "{name}" }}, "Security": {{ "Mode": "Basic", "AdminPassword": "{password}" }} }}"#
            )
        };
        let text = format!(
            r#"{{ "Databases": [{}, {}, {}] }}"#,
            db("one", PASSWORD),
            db("two", "sealed:v1:abc"),
            db("three", PASSWORD)
        );
        let path = file(dir.path(), &text);
        assert_eq!(hash_in_file(&path).unwrap(), ["one", "three"]);
        let cfg = Config::load(&path).unwrap();
        let [one, two, three] = [0, 1, 2].map(|i| &cfg.databases[i].security);
        assert_eq!(two.admin_password, "sealed:v1:abc");
        assert!(two.admin_password_hash.is_empty());
        for s in [one, three] {
            assert!(s.admin_password.is_empty());
            assert!(crate::auth::verify_password(&s.admin_password_hash, PASSWORD));
        }
        assert_ne!(one.admin_password_hash, three.admin_password_hash, "each hash has a salt of its own");
    }

    /// The nodes of a cluster each have a file: each hashes its own, to a
    /// hash of its own that the one password signs in to.
    #[test]
    fn the_nodes_of_a_cluster_each_hash_their_own_file() {
        let dir = tempfile::tempdir().unwrap();
        let node = |id: &str| {
            let text = format!(
                r#"{{ "Databases": [{{ "Name": "d", "Security": {{ "Mode": "Basic", "AdminPassword": "{PASSWORD}" }} }}],
                     "Cluster": {{ "NodeId": "{id}", "CatalogNode": "a", "Secret": "quay-secret",
                                  "Nodes": [{{ "Id": "a", "Address": "127.0.0.1:7101" }}, {{ "Id": "b", "Address": "127.0.0.1:7102" }}] }} }}"#
            );
            let path = dir.path().join(format!("{id}.json"));
            std::fs::write(&path, text).unwrap();
            assert_eq!(hash_in_file(&path).unwrap(), ["d"]);
            Config::load(&path).unwrap()
        };
        let (a, b) = (node("a"), node("b"));
        let hash = |c: &Config| c.databases[0].security.admin_password_hash.clone();
        assert_ne!(hash(&a), hash(&b));
        assert!(crate::auth::verify_password(&hash(&a), PASSWORD) && crate::auth::verify_password(&hash(&b), PASSWORD));
        assert_eq!(b.cluster.unwrap().node_id, "b");
    }

    /// The password in the file keeps the database's password rules, and
    /// neither refusal says the password; the file stays as it was.
    #[test]
    fn a_clear_password_keeps_the_password_rules() {
        let dir = tempfile::tempdir().unwrap();
        let short = basic(r#""AdminPassword": "elevenchars""#);
        let path = file(dir.path(), &short);
        let refused = hash_in_file(&path).unwrap_err().to_string();
        assert!(refused.contains("at least 12 characters") && refused.contains("database 'd'"), "{refused}");
        assert!(!refused.contains("elevenchars"), "{refused}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), short);
        // (Characters, not bytes; and the length the database asks for.)
        for (security, taken) in [
            (r#""AdminPassword": "twelve-chars""#, true),
            (r#""AdminPassword": "ééééééééééé""#, false),
            (r#""AdminPassword": "éééééééééééé""#, true),
            (r#""AdminPassword": "four", "PasswordMinimumLength": 4"#, true),
            (r#""AdminPassword": "four", "PasswordMinimumLength": 5"#, false),
            (r#""AdminPassword": "Qwerty123", "PasswordMinimumLength": 0"#, true),
        ] {
            let path = file(dir.path(), &basic(security));
            assert_eq!(hash_in_file(&path).is_ok(), taken, "{security}");
        }
        let common = basic(r#""AdminPassword": "Qwerty123", "PasswordMinimumLength": 0, "PasswordDenyCommon": true"#);
        let path = file(dir.path(), &common);
        let refused = hash_in_file(&path).unwrap_err().to_string();
        assert!(refused.contains("PasswordDenyCommon") && !refused.contains("Qwerty123"), "{refused}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), common);
    }

    /// Both the password and a hash: an error, and the file stays.
    #[test]
    fn a_password_and_a_hash_together_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let both = basic(&format!(
            r#""AdminPassword": "{PASSWORD}", "AdminPasswordHash": "$argon2id$v=19$m=19456,t=2,p=1$x$y""#
        ));
        let path = file(dir.path(), &both);
        let refused = hash_in_file(&path).unwrap_err().to_string();
        assert!(refused.contains("AdminPassword or AdminPasswordHash, not both"), "{refused}");
        assert!(!refused.contains(PASSWORD), "{refused}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), both);
    }

    /// A file the server may not write is not replaced: the start is
    /// refused with what to do, the password not said, the file as it was
    /// and nothing left beside it.
    #[test]
    fn a_file_that_cannot_be_written_refuses_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let before = basic(&format!(r#""AdminPassword": "{PASSWORD}""#));
        let path = file(dir.path(), &before);
        let mut read_only = std::fs::metadata(&path).unwrap().permissions();
        read_only.set_readonly(true);
        std::fs::set_permissions(&path, read_only).unwrap();
        let refused = hash_in_file(&path).unwrap_err().to_string();
        assert!(refused.contains("cannot be written again") && refused.contains("read-only"), "{refused}");
        assert!(refused.contains("AdminPasswordHash") && refused.contains("SALTYDB_ADMIN_PASSWORD"), "{refused}");
        assert!(!refused.contains(PASSWORD), "{refused}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let mut writable = std::fs::metadata(&path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        writable.set_readonly(false);
        std::fs::set_permissions(&path, writable).unwrap();
    }

    /// A file whose own permissions keep the server from writing it, in a
    /// folder the server writes, is not replaced either (a rename in the
    /// folder took its place and the server owned the file from then on):
    /// the start is refused and the file stays as it was.
    #[cfg(unix)]
    #[test]
    fn a_file_the_server_may_not_write_is_not_replaced_through_its_folder() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let before = basic(&format!(r#""AdminPassword": "{PASSWORD}""#));
        let path = file(dir.path(), &before);
        // (The owner reads it only; the group writes: not read-only.)
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o420)).unwrap();
        assert!(!std::fs::metadata(&path).unwrap().permissions().readonly());
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            // (Run by a user every file is writable to: nothing to see.)
            return;
        }
        let refused = hash_in_file(&path).unwrap_err().to_string();
        assert!(refused.contains("may not write the file"), "{refused}");
        assert!(!refused.contains(PASSWORD), "{refused}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// The file written again has the permissions of the one it replaces.
    #[cfg(unix)]
    #[test]
    fn the_file_written_again_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o640, 0o600, 0o664] {
            let path = file(dir.path(), &basic(&format!(r#""AdminPassword": "{PASSWORD}""#)));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(hash_in_file(&path).unwrap(), ["d"]);
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, mode);
        }
    }

    /// A link to the file: the file it leads to is written again, and the
    /// link stays a link.
    #[cfg(unix)]
    #[test]
    fn a_link_to_the_file_stays_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(dir.path(), &basic(&format!(r#""AdminPassword": "{PASSWORD}""#)));
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(hash_in_file(&link).unwrap(), ["d"]);
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert!(!std::fs::read_to_string(&path).unwrap().contains(PASSWORD));
    }

    /// A text the places of which are not found (it cannot be, of a text
    /// read as a configuration; the check stands all the same) is an error,
    /// not a file written wrong.
    #[test]
    fn a_text_whose_places_are_not_found_is_an_error() {
        assert!(with_hashes(r#"{ "Databases": [] }"#, &[(0, "h".into())]).is_err());
        assert!(with_hashes(r#"{ "Databases": [{ "Security": { "Mode": "Basic" } }] }"#, &[(0, "h".into())]).is_err());
        assert!(with_hashes(r#"{ "Databases": [{ "Security": { "AdminPassword": "p" "#, &[(0, "h".into())]).is_err());
        // The text written is read again and compared, whatever made it.
        let before =
            r#"{"Server":{"Port":1},"Databases":[{"Name":"d","Security":{"AdminPassword":"p","Mode":"Basic"}}]}"#;
        let hashed = [(0, "h".to_string())];
        let good = r#"{ "Databases":[{"Security":{"Mode":"Basic","AdminPasswordHash":"h"},"Name":"d"}], "Server":{"Port":1} }"#;
        assert!(same_but_for_the_hashes(before, good, &hashed).is_ok());
        for bad in [
            before.to_string(),
            good.replace(r#""AdminPasswordHash":"h""#, r#""AdminPasswordHash":"h","AdminPassword":"p""#),
            good.replace(r#""AdminPasswordHash":"h""#, r#""AdminPasswordHash":"i""#),
            good.replace(r#""Port":1"#, r#""Port":2"#),
            good.replace(r#""Name":"d""#, r#""Name":"h""#),
            good.replace(r#","Name":"d""#, ""),
            good[..good.len() - 2].to_string(),
        ] {
            let refused = same_but_for_the_hashes(before, &bad, &hashed).unwrap_err().to_string();
            assert!(refused.contains("could not be replaced by its hash"), "{bad}: {refused}");
        }
        let done = with_hashes(r#"{"Databases":[{"Security":{"AdminPassword":"p"}}]}"#, &[(0, "h".into())]).unwrap();
        assert_eq!(done, r#"{"Databases":[{"Security":{"AdminPasswordHash":"h"}}]}"#);
    }
}
