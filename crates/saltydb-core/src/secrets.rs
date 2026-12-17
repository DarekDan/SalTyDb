//! Secrets kept sealed (security audit R4): encrypted with the server's
//! secret key, a file kept apart from the data (`Server.SecretKeyFile`), so
//! that what the data folder, its backups and the configuration hold is no
//! secret without that file.
//!
//! A sealed text is `sealed:v1:` and the base64 of a random nonce, the
//! ChaCha20-Poly1305 ciphertext and its tag; a sealed file is the line
//! `SALTYDB SEALED v1` and the same base64 over the lines after it. A text
//! or file without the mark is taken as it is (clear), so a configuration
//! can be sealed a value at a time.
//!
//! The key file holds `saltydb-key-v1:` and the base64 of 32 random bytes
//! (portable: the same file on every node of a cluster), or on Windows
//! `saltydb-key-dpapi-v1:` and those bytes protected by the operating
//! system for this machine (Data Protection API): such a file opens on the
//! machine that made it only, so a copy of it, or a backup of it, is of no
//! use elsewhere.
//!
//! On Linux the key can be kept in the kernel's keyrings instead of a file
//! (`Server.SecretKeyring`): a `user` key of that description, in the
//! process's or session's keyrings, the user's keyring or the user's
//! persistent keyring. It is then in kernel memory only, and gone at the next
//! boot: it is put there at each start (`saltydb --keyring-add-secret-key`),
//! from where the key really lives (a TPM-sealed systemd credential, a
//! vault).

use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use parking_lot::RwLock;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305, NONCE_LEN};
use ring::rand::{SecureRandom, SystemRandom};

use crate::{Error, Result};

/// The mark of a sealed text.
pub const PREFIX: &str = "sealed:v1:";
/// The first line of a sealed file.
pub const FILE_HEADER: &str = "SALTYDB SEALED v1";
const KEY_PORTABLE: &str = "saltydb-key-v1:";
const KEY_PROTECTED: &str = "saltydb-key-dpapi-v1:";
/// Bound to every sealed text: one sealed for something else does not open.
const AAD: &[u8] = b"saltydb sealed v1";

static KEY: RwLock<Option<Arc<LessSafeKey>>> = RwLock::new(None);

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

/// Makes `key` the server's secret key: what is sealed from now on is
/// sealed with it, and what is opened is opened with it.
pub fn install(mut key: [u8; 32]) {
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key).expect("a key of 32 bytes");
    zeroize::Zeroize::zeroize(&mut key);
    let key = LessSafeKey::new(unbound);
    *KEY.write() = Some(Arc::new(key));
}

/// Forgets the key (tests).
#[doc(hidden)]
pub fn uninstall() {
    *KEY.write() = None;
}

/// Whether the server has a secret key.
pub fn installed() -> bool {
    KEY.read().is_some()
}

fn key() -> Result<Arc<LessSafeKey>> {
    KEY.read().clone().ok_or_else(|| {
        Error::invalid(
            "a sealed secret needs the server's secret key (Server.SecretKeyFile or SALTYDB_SECRET_KEY_FILE)",
        )
    })
}

/// Whether `text` is sealed.
pub fn is_sealed(text: &str) -> bool {
    text.starts_with(PREFIX)
}

fn seal_bytes(plain: &[u8]) -> Result<Vec<u8>> {
    let key = key()?;
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new().fill(&mut nonce).map_err(|_| Error::invalid("no random numbers from the system"))?;
    let mut out = plain.to_vec();
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(AAD), &mut out)
        .map_err(|_| Error::invalid("the secret could not be sealed"))?;
    let mut all = nonce.to_vec();
    all.extend(out);
    Ok(all)
}

fn open_bytes(sealed: &[u8]) -> Result<Vec<u8>> {
    let key = key()?;
    if sealed.len() < NONCE_LEN {
        return Err(Error::invalid("a sealed secret is cut short"));
    }
    let (nonce, rest) = sealed.split_at(NONCE_LEN);
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| Error::invalid("a sealed secret is damaged"))?;
    let mut buf = rest.to_vec();
    let plain = key.open_in_place(nonce, Aad::from(AAD), &mut buf).map_err(|_| {
        Error::invalid(
            "a sealed secret does not open with the server's secret key (sealed with another key, or damaged)",
        )
    })?;
    Ok(plain.to_vec())
}

/// `plain` sealed with the server's key (an error without one).
pub fn seal(plain: &str) -> Result<String> {
    Ok(format!("{PREFIX}{}", b64().encode(seal_bytes(plain.as_bytes())?)))
}

/// `text` sealed where the server has a key and it is a clear, non-empty
/// text; otherwise as it is.
pub fn seal_if_possible(text: &str) -> String {
    if text.is_empty() || is_sealed(text) || !installed() {
        return text.to_string();
    }
    seal(text).unwrap_or_else(|_| text.to_string())
}

/// The clear text of `text`: opened when it is sealed, as it is otherwise.
pub fn open(text: &str) -> Result<String> {
    let Some(body) = text.strip_prefix(PREFIX) else { return Ok(text.to_string()) };
    let bytes = b64().decode(body.trim()).map_err(|_| Error::invalid("a sealed secret is not base64"))?;
    String::from_utf8(open_bytes(&bytes)?).map_err(|_| Error::invalid("a sealed secret is not text"))
}

/// The contents of a file sealed as a whole (see [`read_file`]).
pub fn seal_file_contents(plain: &[u8]) -> Result<String> {
    let body = b64().encode(seal_bytes(plain)?);
    let mut out = format!("{FILE_HEADER}\n");
    for line in body.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
        out.push('\n');
    }
    Ok(out)
}

/// A file's contents, opened when it is sealed as a whole (a TLS private
/// key, a file of a secret), as they are otherwise.
pub fn read_file(path: &Path) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some(FILE_HEADER) {
        return Ok(bytes);
    }
    let body: String = lines.map(str::trim).collect();
    let sealed =
        b64().decode(body).map_err(|_| Error::invalid(format!("{}: the sealed file is damaged", path.display())))?;
    open_bytes(&sealed).map_err(|e| Error::invalid(format!("{}: {e}", path.display())))
}

/// A file's text, opened when the file, or its first line, is sealed.
pub fn read_text_file(path: &Path) -> Result<String> {
    let text =
        String::from_utf8(read_file(path)?).map_err(|_| Error::invalid(format!("{}: not text", path.display())))?;
    match text.lines().next() {
        Some(first) if is_sealed(first.trim()) => open(first.trim()),
        _ => Ok(text),
    }
}

/// Writes a new file only its owner reads (on Unix, mode 600; on Windows
/// the folder's permissions apply): a key, a sealed file.
pub fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// The key a key file holds.
pub fn read_key_file(path: &Path) -> Result<[u8; 32]> {
    let text = zeroize::Zeroizing::new(
        std::fs::read_to_string(path)
            .map_err(|e| Error::invalid(format!("the secret key file {}: {e}", path.display())))?,
    );
    parse_key(&text).map_err(|why| Error::invalid(format!("the secret key file {}: {why}", path.display())))
}

/// The key a key file's text holds (given on an input, say).
pub fn key_from_text(text: &str) -> Result<[u8; 32]> {
    parse_key(text).map_err(|why| Error::invalid(format!("the secret key given: {why}")))
}

fn parse_key(text: &str) -> std::result::Result<[u8; 32], String> {
    let text = text.trim();
    let said = |why: &str| why.to_string();
    let mut raw = if let Some(body) = text.strip_prefix(KEY_PORTABLE) {
        b64().decode(body).map_err(|_| said("not base64"))?
    } else if let Some(body) = text.strip_prefix(KEY_PROTECTED) {
        let blob = b64().decode(body).map_err(|_| said("not base64"))?;
        unprotect(&blob).map_err(|e| said(&e))?
    } else {
        return Err(said("not a SalTyDB secret key (make one with saltydb --new-secret-key)"));
    };
    let result = if raw.len() == 32 {
        let mut out = [0u8; 32];
        out.copy_from_slice(&raw);
        Ok(out)
    } else {
        Err(said("the key is not 32 bytes"))
    };
    zeroize::Zeroize::zeroize(&mut raw);
    result
}

/// The key a `user` key of the kernel's keyrings holds (Linux; see the
/// module's documentation): its 32 bytes, or a portable key file's text.
pub fn read_keyring(description: &str) -> Result<[u8; 32]> {
    let said = |why: &str| Error::invalid(format!("the secret key '{description}' of the kernel keyrings: {why}"));
    let mut payload = keyring::read(description).map_err(|e| said(&e))?;
    if payload.len() == 32 {
        let mut out = [0u8; 32];
        out.copy_from_slice(&payload);
        zeroize::Zeroize::zeroize(&mut payload);
        return Ok(out);
    }
    let text =
        zeroize::Zeroizing::new(String::from_utf8(payload).map_err(|_| said("neither 32 bytes nor a key's text"))?);
    let body =
        text.trim().strip_prefix(KEY_PORTABLE).ok_or_else(|| said("neither 32 bytes nor a portable key's text"))?;
    let mut decoded = b64().decode(body).map_err(|_| said("not base64"))?;
    let res = if decoded.len() == 32 {
        let mut out = [0u8; 32];
        out.copy_from_slice(&decoded);
        Ok(out)
    } else {
        Err(said("the key is not 32 bytes"))
    };
    zeroize::Zeroize::zeroize(&mut decoded);
    res
}

/// Puts `key` into the user's keyring (or, `persistent`, the user's
/// persistent keyring, which outlives the user's sessions for a few days)
/// as a `user` key of `description`, readable by the user's processes
/// (Linux). Replaces a key of that description there.
pub fn add_to_keyring(description: &str, key: &[u8; 32], persistent: bool) -> Result<()> {
    keyring::add(description, key, persistent).map_err(|e| {
        Error::invalid(format!("the secret key '{description}' could not be put in the kernel keyrings: {e}"))
    })
}

/// Takes the key of `description` out of the keyrings it is found in
/// (Linux; tests).
#[doc(hidden)]
pub fn remove_from_keyring(description: &str) -> Result<()> {
    keyring::remove(description).map_err(Error::invalid)
}

#[cfg(target_os = "linux")]
mod keyring {
    use std::ffi::CString;

    use libc::{c_long, syscall, SYS_add_key, SYS_keyctl, SYS_request_key};

    const KEY_SPEC_PROCESS_KEYRING: c_long = -2;
    const KEY_SPEC_USER_KEYRING: c_long = -4;
    const KEYCTL_SETPERM: c_long = 5;
    const KEYCTL_LINK: c_long = 8;
    const KEYCTL_UNLINK: c_long = 9;
    const KEYCTL_SEARCH: c_long = 10;
    const KEYCTL_READ: c_long = 11;
    const KEYCTL_INVALIDATE: c_long = 21;
    const KEYCTL_GET_PERSISTENT: c_long = 22;
    /// Its possessor may do anything; the user's other processes may find
    /// and read it (a service's own session keyring does not possess what
    /// was put in the user's keyring from a shell).
    const PERMISSIONS: c_long = 0x3f0b_0000;

    fn text(s: &str) -> Result<CString, String> {
        CString::new(s).map_err(|_| "a description holds no NUL".to_string())
    }

    fn last() -> String {
        std::io::Error::last_os_error().to_string()
    }

    /// The user's persistent keyring (linked into the process's keyring).
    fn persistent() -> Result<c_long, String> {
        // SAFETY: plain integer arguments.
        let id = unsafe { syscall(SYS_keyctl, KEYCTL_GET_PERSISTENT, -1 as c_long, KEY_SPEC_PROCESS_KEYRING) };
        if id < 0 {
            return Err(format!("no persistent keyring ({})", last()));
        }
        Ok(id)
    }

    /// The key's serial number: through the process's and session's
    /// keyrings, then the user's, then the user's persistent keyring.
    fn find(description: &str) -> Result<c_long, String> {
        let (kind, desc) = (text("user")?, text(description)?);
        // SAFETY: NUL-terminated strings that outlive the calls.
        let id = unsafe { syscall(SYS_request_key, kind.as_ptr(), desc.as_ptr(), std::ptr::null::<u8>(), 0 as c_long) };
        if id > 0 {
            return Ok(id);
        }
        let search = |ring: c_long| {
            // SAFETY: as above.
            unsafe { syscall(SYS_keyctl, KEYCTL_SEARCH, ring, kind.as_ptr(), desc.as_ptr(), 0 as c_long) }
        };
        let id = search(KEY_SPEC_USER_KEYRING);
        if id > 0 {
            return Ok(id);
        }
        if let Ok(ring) = persistent() {
            let id = search(ring);
            if id > 0 {
                return Ok(id);
            }
        }
        Err(format!("not found ({}): put it there with saltydb --keyring-add-secret-key, as the server's user", last()))
    }

    pub(super) fn read(description: &str) -> Result<Vec<u8>, String> {
        let id = find(description)?;
        let mut buf = vec![0u8; 256];
        // SAFETY: the buffer is as long as said.
        let n = unsafe { syscall(SYS_keyctl, KEYCTL_READ, id, buf.as_mut_ptr(), buf.len() as c_long) };
        if n < 0 {
            return Err(format!("cannot be read ({})", last()));
        }
        if n as usize > buf.len() {
            return Err("longer than a key".into());
        }
        buf.truncate(n as usize);
        Ok(buf)
    }

    /// Puts the key in the user's keyring (or the persistent one), where a
    /// key of the same description is replaced.
    ///
    /// It is made in the process's keyring first: only a key the process
    /// possesses (one its own keyrings reach) may have its permissions set,
    /// and a session keyring need not reach the user's (a service's, a CI
    /// runner's). Then it is linked where it belongs and the process's
    /// link dropped.
    pub(super) fn add(description: &str, key: &[u8; 32], persistent_ring: bool) -> Result<(), String> {
        let ring = if persistent_ring { persistent()? } else { KEY_SPEC_USER_KEYRING };
        let (kind, desc) = (text("user")?, text(description)?);
        let made = KEY_SPEC_PROCESS_KEYRING;
        // SAFETY: the strings and the key outlive the call.
        let id = unsafe { syscall(SYS_add_key, kind.as_ptr(), desc.as_ptr(), key.as_ptr(), key.len() as c_long, made) };
        if id < 0 {
            return Err(last());
        }
        let unlink = || {
            // SAFETY: plain integer arguments.
            unsafe { syscall(SYS_keyctl, KEYCTL_UNLINK, id, made) }
        };
        // SAFETY: plain integer arguments.
        if unsafe { syscall(SYS_keyctl, KEYCTL_SETPERM, id, PERMISSIONS) } < 0 {
            let why = last();
            unlink();
            return Err(format!("its permissions could not be set ({why})"));
        }
        // SAFETY: plain integer arguments.
        if unsafe { syscall(SYS_keyctl, KEYCTL_LINK, id, ring) } < 0 {
            let why = last();
            unlink();
            return Err(format!("it could not be linked into the keyring ({why})"));
        }
        unlink();
        Ok(())
    }

    pub(super) fn remove(description: &str) -> Result<(), String> {
        while let Ok(id) = find(description) {
            // SAFETY: plain integer arguments.
            if unsafe { syscall(SYS_keyctl, KEYCTL_INVALIDATE, id) } < 0 {
                return Err(last());
            }
        }
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
mod keyring {
    const LINUX: &str = "the kernel keyrings are Linux's: keep the key in a file (Server.SecretKeyFile)";

    pub(super) fn read(_: &str) -> Result<Vec<u8>, String> {
        Err(LINUX.into())
    }

    pub(super) fn add(_: &str, _: &[u8; 32], _: bool) -> Result<(), String> {
        Err(LINUX.into())
    }

    pub(super) fn remove(_: &str) -> Result<(), String> {
        Err(LINUX.into())
    }
}

/// A new key file's text: 32 random bytes, protected for this machine
/// (`protect`, Windows only) or portable.
pub fn new_key_text(protect: bool) -> Result<String> {
    let mut key = zeroize::Zeroizing::new([0u8; 32]);
    SystemRandom::new().fill(&mut *key).map_err(|_| Error::invalid("no random numbers from the system"))?;
    key_text(&key, protect)
}

/// A key file's text for `key`.
pub fn key_text(key: &[u8; 32], protect: bool) -> Result<String> {
    Ok(match protect {
        true => format!("{KEY_PROTECTED}{}\n", b64().encode(protect_bytes(key).map_err(Error::invalid)?)),
        false => format!("{KEY_PORTABLE}{}\n", b64().encode(key)),
    })
}

#[cfg(windows)]
fn protect_bytes(data: &[u8]) -> std::result::Result<Vec<u8>, String> {
    dpapi(data, true)
}

#[cfg(windows)]
fn unprotect(data: &[u8]) -> std::result::Result<Vec<u8>, String> {
    dpapi(data, false)
}

/// The Data Protection API, for this machine (any account on it; the file's
/// permissions say which may read it).
#[cfg(windows)]
fn dpapi(data: &[u8], protect: bool) -> std::result::Result<Vec<u8>, String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    let flags = CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN;
    // SAFETY: the input points at `data` for the call; the output is the
    // system's allocation, copied out and freed below.
    let ok = unsafe {
        match protect {
            true => CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                flags,
                &mut output,
            ),
            false => CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                flags,
                &mut output,
            ),
        }
    };
    if ok == 0 {
        return Err(format!(
            "the system could not {} it ({}): a protected key opens on the machine that made it only",
            if protect { "protect" } else { "open" },
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: on success the system wrote `cbData` bytes at `pbData`.
    let out = unsafe {
        let slice = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let vec = slice.to_vec();
        zeroize::Zeroize::zeroize(slice);
        vec
    };
    // SAFETY: allocated by the call above, freed once.
    unsafe { LocalFree(output.pbData as _) };
    Ok(out)
}

#[cfg(not(windows))]
fn protect_bytes(_: &[u8]) -> std::result::Result<Vec<u8>, String> {
    Err("a key protected by the system is made on Windows only: on Linux keep the key file to the server's account (mode 600), or give it as a systemd credential".into())
}

#[cfg(not(windows))]
fn unprotect(_: &[u8]) -> std::result::Result<Vec<u8>, String> {
    Err("the key was protected by Windows for the machine that made it".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test for the key: it is the process's.
    #[test]
    fn sealed_texts_and_files_open_with_their_key_only() {
        uninstall();
        assert_eq!(seal_if_possible("pw"), "pw");
        assert!(seal("pw").is_err());
        assert_eq!(open("clear").unwrap(), "clear");
        install([7; 32]);
        let s = seal("hunter2-long").unwrap();
        assert!(is_sealed(&s) && !s.contains("hunter2"));
        assert_eq!(open(&s).unwrap(), "hunter2-long");
        assert_ne!(seal("hunter2-long").unwrap(), s, "a nonce of its own each time");
        assert_eq!(seal_if_possible(&s), s);
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("k.pem");
        std::fs::write(&f, seal_file_contents(b"-----BEGIN PRIVATE KEY-----\nabc\n").unwrap()).unwrap();
        assert_eq!(read_file(&f).unwrap(), b"-----BEGIN PRIVATE KEY-----\nabc\n");
        let pw = dir.path().join("pw.txt");
        std::fs::write(&pw, format!("{s}\n")).unwrap();
        assert_eq!(read_text_file(&pw).unwrap(), "hunter2-long");
        // Another key: nothing opens.
        install([8; 32]);
        assert!(open(&s).is_err());
        assert!(read_file(&dir.path().join("k.pem")).is_err());
        // A key file, portable and (on Windows) protected for the machine.
        let kf = dir.path().join("secret.key");
        std::fs::write(&kf, key_text(&[9; 32], false).unwrap()).unwrap();
        assert_eq!(read_key_file(&kf).unwrap(), [9; 32]);
        if cfg!(windows) {
            std::fs::write(&kf, key_text(&[9; 32], true).unwrap()).unwrap();
            assert!(!std::fs::read_to_string(&kf).unwrap().contains(&b64().encode([9u8; 32])));
            assert_eq!(read_key_file(&kf).unwrap(), [9; 32]);
        }
        std::fs::write(&kf, "not a key").unwrap();
        assert!(read_key_file(&kf).is_err());
        uninstall();
    }

    /// A key put into the user's keyring is found and read back; one of
    /// another description is not there (Linux; elsewhere it is refused).
    #[test]
    fn a_key_in_the_kernel_keyrings_is_read() {
        let description = format!("saltydb-test-{}", std::process::id());
        if !cfg!(target_os = "linux") {
            assert!(read_keyring(&description).is_err());
            assert!(add_to_keyring(&description, &[1; 32], false).is_err());
            return;
        }
        // In a session keyring of its own, which reaches no other keyring
        // (as a service's or a CI runner's may not reach the user's).
        // SAFETY: KEYCTL_JOIN_SESSION_KEYRING (1) with no name: an anonymous one.
        #[cfg(target_os = "linux")]
        assert!(unsafe { libc::syscall(libc::SYS_keyctl, 1 as libc::c_long, std::ptr::null::<libc::c_char>()) } > 0);
        add_to_keyring(&description, &[5; 32], false).unwrap();
        assert_eq!(read_keyring(&description).unwrap(), [5; 32]);
        // Put there again: replaced.
        add_to_keyring(&description, &[6; 32], false).unwrap();
        assert_eq!(read_keyring(&description).unwrap(), [6; 32]);
        remove_from_keyring(&description).unwrap();
        assert!(read_keyring(&description).is_err());
        assert!(read_keyring("saltydb-test-none-such").is_err());
    }
}
