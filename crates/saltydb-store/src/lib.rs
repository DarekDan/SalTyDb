//! SalTyDB's cell storage: the bottom layer of the engine, below cubes,
//! dimensions, rules and the log.
//!
//! * [`store`]: a cube's cells, numbers in sorted runs of packed keys
//!   (with a buffer of recent writes) and text in a map, their merges, and
//!   the run files a checkpoint writes them to and maps them back from.
//! * [`value`]: a cell's value.
//! * [`mapped`]: run files mapped into memory and their checksums.
//! * [`cow`]: a map shared in parts between copies of a store.
//!
//! It knows nothing of the model: a cell is addressed by element ids, one
//! per dimension of its cube, and the engine above gives them meaning.

pub mod cow;
pub mod mapped;
pub mod store;
pub mod value;

/// An element's id within its dimension: what a cell's address is made of.
pub type ElementId = u32;

/// What went wrong reading or writing stored cells.
#[derive(Debug)]
pub enum Error {
    /// Stored data that is not as it was written (a run file damaged, a
    /// layout missing).
    Stored(String),
    /// A file could not be read or written.
    Io(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Stored(s) => write!(f, "Stored data: {s}"),
            Error::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// The next of a sequence of numbers that look random and are the same on
/// every run (xorshift; never zero from a seed that is not): what the
/// tests and the measurements make their data and their choices from. (The
/// three lines of it were written out at fifty places.)
#[doc(hidden)]
#[inline]
pub fn xorshift(mut seed: u64) -> u64 {
    seed ^= seed << 13;
    seed ^= seed >> 7;
    seed ^= seed << 17;
    seed
}

/// Bytes changed at random, the same on every run from one seed (which is
/// moved on): one to three of a byte changed, a stretch taken out, a
/// stretch written twice, bytes put in, the end cut off. What the tests
/// give the readers of files that may be damaged.
#[doc(hidden)]
pub fn garbled(seed: &mut u64, bytes: &[u8]) -> Vec<u8> {
    let mut next = |below: usize| {
        *seed = xorshift(*seed);
        (*seed % below.max(1) as u64) as usize
    };
    let mut out = bytes.to_vec();
    for _ in 0..1 + next(3) {
        if out.is_empty() {
            out.push(next(256) as u8);
            continue;
        }
        let at = next(out.len());
        let len = (1 + next(16)).min(out.len() - at);
        match next(5) {
            0 => out[at] ^= 1 << next(8),
            1 => drop(out.drain(at..at + len)),
            2 => {
                let again = out[at..at + len].to_vec();
                out.splice(at..at, again);
            }
            3 => {
                let put: Vec<u8> = (0..len).map(|_| next(256) as u8).collect();
                out.splice(at..at, put);
            }
            _ => out.truncate(at),
        }
    }
    out
}

/// A text changed at random, word by word and sign by sign, the same on
/// every run from one seed (which is moved on): one to three of a word or
/// sign taken out, written twice, exchanged with another, replaced by a
/// sign, or written some thousand times over (what is nested then is
/// nested deep). What the tests give the parsers.
#[doc(hidden)]
pub fn garbled_text(seed: &mut u64, text: &str) -> String {
    const SIGNS: &[&str] = &[
        "(", ")", "[", "]", "{", "}", "'", "\"", ",", ";", ".", "!", "@", "$", "&", "|", "~", "%", "\\", "/", "*", "+",
        "-", "<", ">", "=", ":", "#", "^", "?", " ", "\n", "0", "9e999", "-0", "\u{e9}", "\u{2603}", "\u{0}",
    ];
    let mut next = |below: usize| {
        *seed = xorshift(*seed);
        (*seed % below.max(1) as u64) as usize
    };
    // Words (letters, digits, `_`) and single signs.
    let mut parts: Vec<String> = Vec::new();
    let mut in_word = false;
    for c in text.chars() {
        let word = c.is_alphanumeric() || c == '_';
        match parts.last_mut() {
            Some(last) if word && in_word => last.push(c),
            _ => parts.push(c.to_string()),
        }
        in_word = word;
    }
    for _ in 0..1 + next(3) {
        if parts.is_empty() {
            parts.push(SIGNS[next(SIGNS.len())].to_string());
            continue;
        }
        let at = next(parts.len());
        match next(16) {
            0..=3 => drop(parts.remove(at)),
            4..=6 => parts.insert(at, parts[at].clone()),
            7..=9 => {
                let other = next(parts.len());
                parts.swap(at, other);
            }
            10..=14 => parts[at] = SIGNS[next(SIGNS.len())].to_string(),
            // (A word that is long already is not made longer: a text
            // changed twice stays some tens of thousands of characters.)
            _ if parts[at].len() <= 16 => parts[at] = parts[at].repeat(500 + next(3000)),
            _ => drop(parts.remove(at)),
        }
    }
    parts.concat()
}
