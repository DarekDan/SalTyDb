//! Object names compatible with the reference server.
//!
//! The reference server compares object names (cubes, dimensions, elements, ...) ignoring case
//! and ignoring spaces: `Net Sales`, `netsales` and `NET SALES` all name the
//! same object. [`NameKey`] is the normalized form used for map lookups while
//! the original spelling is kept for display.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Normalized, comparison-ready form of an object name.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NameKey(std::sync::Arc<str>);

impl NameKey {
    pub fn new(name: &str) -> Self {
        let mut out = String::with_capacity(name.len());
        for ch in name.chars() {
            if ch.is_whitespace() {
                continue;
            }
            // Fast path for ASCII; full Unicode lowercase otherwise.
            if ch.is_ascii() {
                out.push(ch.to_ascii_lowercase());
            } else {
                out.extend(ch.to_lowercase());
            }
        }
        NameKey(out.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The key of a name held as shared text: that text itself where the
    /// name is written as its key is (nothing is copied).
    pub(crate) fn of(name: &std::sync::Arc<str>) -> Self {
        if name.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase() && !(b as char).is_whitespace()) {
            return NameKey(name.clone());
        }
        NameKey::new(name)
    }

    /// The name as shared text: the key's own where the name is written
    /// as the key is.
    pub(crate) fn text_of(&self, name: &str) -> std::sync::Arc<str> {
        if &*self.0 == name {
            return self.0.clone();
        }
        name.into()
    }
}

impl fmt::Debug for NameKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NameKey({:?})", &*self.0)
    }
}

impl std::borrow::Borrow<str> for NameKey {
    fn borrow(&self) -> &str {
        &self.0
    }
}

/// Runs `f` with the normalized form of `name` (as [`NameKey`] has it),
/// without allocating for names that are short and ASCII. Maps keyed by
/// `NameKey` can be searched with it.
#[inline]
pub fn with_key<R>(name: &str, f: impl FnOnce(&str) -> R) -> R {
    let bytes = name.as_bytes();
    if bytes.iter().all(|b| b.is_ascii() && !b.is_ascii_uppercase() && !(*b as char).is_whitespace()) {
        return f(name);
    }
    if name.is_ascii() && bytes.len() <= 128 {
        let mut buf = [0u8; 128];
        let mut n = 0;
        for &b in bytes {
            if !(b as char).is_whitespace() {
                buf[n] = b.to_ascii_lowercase();
                n += 1;
            }
        }
        return f(std::str::from_utf8(&buf[..n]).expect("ASCII"));
    }
    f(NameKey::new(name).as_str())
}

impl From<&str> for NameKey {
    fn from(s: &str) -> Self {
        NameKey::new(s)
    }
}

impl From<&String> for NameKey {
    fn from(s: &String) -> Self {
        NameKey::new(s)
    }
}

/// The name of a hierarchy that owns a consolidation, as the element holds
/// it: four bytes, a place in a table of the names of the process (written
/// out and read back as the name). An element held the name itself, sixteen
/// bytes of every element of every dimension (forty an element, now
/// twenty-four). Names are kept once each for the life of the process: the
/// hierarchies' names that have owned consolidations, few.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Owner(std::num::NonZeroU32);

/// Names a chunk of the table holds, and the most chunks.
const OWNER_CHUNK: usize = 1024;
const OWNER_CHUNKS: usize = 4096;

/// The table, read without a lock: chunks made as they are first needed,
/// each place set once.
#[allow(clippy::type_complexity)]
static OWNER_TABLE: [std::sync::OnceLock<Box<[std::sync::OnceLock<NameKey>]>>; OWNER_CHUNKS] =
    [const { std::sync::OnceLock::new() }; OWNER_CHUNKS];
/// The place of each name in the table, for names given again.
static OWNER_PLACES: std::sync::Mutex<Option<std::collections::HashMap<NameKey, u32>>> = std::sync::Mutex::new(None);

impl Owner {
    /// The owner of this name; `None` past four million names.
    pub fn of(key: &NameKey) -> Option<Owner> {
        thread_local! {
            // (The last name given on this thread: an image's elements come
            // a hierarchy at a time.)
            static LAST: std::cell::RefCell<Option<(NameKey, Owner)>> = const { std::cell::RefCell::new(None) };
        }
        if let Some(o) = LAST.with_borrow(|l| l.as_ref().filter(|(k, _)| k == key).map(|(_, o)| *o)) {
            return Some(o);
        }
        let mut places = OWNER_PLACES.lock().unwrap_or_else(|e| e.into_inner());
        let places = places.get_or_insert_with(Default::default);
        let place = match places.get(key) {
            Some(&p) => p,
            None => {
                let p = places.len() as u32 + 1;
                let at = p as usize - 1;
                let chunk = OWNER_TABLE.get(at / OWNER_CHUNK)?.get_or_init(|| {
                    (0..OWNER_CHUNK).map(|_| std::sync::OnceLock::new()).collect::<Vec<_>>().into_boxed_slice()
                });
                chunk[at % OWNER_CHUNK].set(key.clone()).expect("a new place");
                places.insert(key.clone(), p);
                p
            }
        };
        let owner = Owner(std::num::NonZeroU32::new(place).expect("from 1"));
        LAST.set(Some((key.clone(), owner)));
        Some(owner)
    }

    /// The hierarchy's name (its key).
    pub fn key(self) -> &'static NameKey {
        let at = self.0.get() as usize - 1;
        OWNER_TABLE[at / OWNER_CHUNK].get().and_then(|c| c[at % OWNER_CHUNK].get()).expect("set before it was given")
    }

    pub fn as_str(&self) -> &'static str {
        self.key().as_str()
    }
}

impl fmt::Debug for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Owner({:?})", self.as_str())
    }
}

impl Serialize for Owner {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.key().serialize(s)
    }
}

impl<'de> Deserialize<'de> for Owner {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let key = NameKey::deserialize(d)?;
        Owner::of(&key).ok_or_else(|| serde::de::Error::custom("too many hierarchy names"))
    }
}

/// Returns true when two names refer to the same the reference server object.
pub fn names_equal(a: &str, b: &str) -> bool {
    // (As `NameKey` has them, without making the keys.)
    let folded = |s| str::chars(s).filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase);
    a == b || folded(a).eq(folded(b))
}

/// Characters the reference server rejects in cube, dimension and hierarchy names.
const OBJECT_NAME_FORBIDDEN: &[char] = &['\\', '/', ':', '*', '?', '"', '<', '>', '|', '\''];

/// Validates a user supplied name. Cubes, dimensions and hierarchies follow
/// The reference server's file-name-like rules; elements and attributes may contain any
/// printable character.
pub fn validate_name(kind: &'static str, name: &str) -> crate::Result<()> {
    let invalid = || crate::Error::InvalidName { kind, name: name.to_string() };
    if name.trim().is_empty() || name.len() > 255 || name.chars().any(|c| c.is_control()) {
        return Err(invalid());
    }
    if matches!(kind, "Cube" | "Dimension" | "Hierarchy") && name.contains(OBJECT_NAME_FORBIDDEN) {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn with_key_matches_name_key() {
        for name in ["Net Sales", "netsales", "NET	SALES", "Größe Ä", "a", ""] {
            assert_eq!(super::with_key(name, str::to_string), super::NameKey::new(name).as_str());
        }
    }

    use super::*;

    #[test]
    fn case_and_space_insensitive() {
        assert_eq!(NameKey::new("Net Sales"), NameKey::new("netsales"));
        assert_eq!(NameKey::new("NET  SALES"), NameKey::new("Net Sales"));
        assert_ne!(NameKey::new("Net Sales"), NameKey::new("Net Sale"));
        assert!(names_equal("Ä b", "äB"));
    }

    #[test]
    fn name_rules() {
        assert!(validate_name("Dimension", "Bad/Name").is_err());
        assert!(validate_name("Dimension", "Bad'Name").is_err());
        assert!(validate_name("Dimension", "}Hidden").is_ok());
        assert!(validate_name("Element", "a/b'c;d,e").is_ok());
        assert!(validate_name("Element", " ").is_err());
    }
}

/// A `*` / `?` pattern, compared without case: MDX `compat::FILTER_BY_PATTERN` and
/// the processes' `WildcardFileSearch`. The pattern is lowercased once, not
/// at every member it is compared with.
pub struct Wildcard(Vec<char>);

impl Wildcard {
    pub fn new(pattern: &str) -> Wildcard {
        Wildcard(pattern.to_lowercase().chars().collect())
    }

    /// Whether `text` matches: `*` any run of characters, `?` one.
    pub fn matches(&self, text: &str) -> bool {
        let p = &self.0;
        let t: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
        let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
        while ti < t.len() {
            if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
                pi += 1;
                ti += 1;
            } else if pi < p.len() && p[pi] == '*' {
                star = Some(pi);
                mark = ti;
                pi += 1;
            } else if let Some(s) = star {
                pi = s + 1;
                mark += 1;
                ti = mark;
            } else {
                return false;
            }
        }
        p[pi..].iter().all(|c| *c == '*')
    }
}

#[cfg(test)]
mod wildcard_tests {
    use super::Wildcard;

    #[test]
    fn stars_and_marks_without_case() {
        let w = Wildcard::new("Pr*d?ct*");
        assert!(w.matches("PRODUCT") && w.matches("product line") && w.matches("prXdyct"));
        assert!(!w.matches("prod") && !w.matches("xproduct"));
        assert!(Wildcard::new("*").matches("") && Wildcard::new("").matches(""));
        assert!(!Wildcard::new("").matches("a") && Wildcard::new("a**").matches("A"));
    }
}
