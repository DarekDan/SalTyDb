//! The reference server's product prefix and its vendor's name appear in the
//! sources only in the `compat.rs` modules, which hold the wire names users
//! write verbatim (REST actions, types and headers; MDX and process
//! functions). Every other file names them through those modules.

use std::path::{Path, PathBuf};

/// The names looked for, in lower case, as ASCII codes (so that this file
/// does not hold them itself): the product prefix and the vendor's name.
const NAMES: [[u8; 3]; 2] = [[0x74, 0x6d, 0x31], [0x69, 0x62, 0x6d]];

/// Where a name is found in a text: compared without case, and only as the
/// start of a word (the byte before is no letter or digit, or ends an
/// escape such as `\n`; `_` and punctuation count as word breaks), not followed by a digit (the product
/// prefix glued to a following name, `<prefix>SubsetAll`, is found; a longer
/// number is not); the vendor's name also not followed by a letter.
fn found(text: &str) -> Vec<usize> {
    let lower = text.to_ascii_lowercase();
    let b = lower.as_bytes();
    let mut at = Vec::new();
    for (k, name) in NAMES.iter().enumerate() {
        let mut i = 0;
        while i + name.len() <= b.len() {
            if b[i..i + name.len()] == name[..] {
                let before = i.checked_sub(1).map(|j| b[j]);
                let after = b.get(i + name.len()).copied();
                // (After an escape such as `\n` in a string a word starts.)
                let escaped = i >= 2 && b[i - 2] == b'\\';
                let starts = escaped || !before.is_some_and(|c| c.is_ascii_alphanumeric());
                let ends = match k {
                    0 => !after.is_some_and(|c| c.is_ascii_digit()),
                    _ => !after.is_some_and(|c| c.is_ascii_alphanumeric()),
                };
                if starts && ends {
                    at.push(i);
                }
            }
            i += 1;
        }
    }
    at
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "target") {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") && path.file_name().is_some_and(|n| n != "compat.rs") {
            out.push(path);
        }
    }
}

/// Every `.rs` file of every crate (sources, tests, benches; recorded
/// traffic and other data files are not sources) but the `compat.rs`
/// modules.
#[test]
fn wire_names_only_in_compat_modules() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    rust_files(crates, &mut files);
    assert!(files.len() > 100, "{} files under {}", files.len(), crates.display());
    let mut bad = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        for (n, line) in text.lines().enumerate() {
            if !found(line).is_empty() {
                bad.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(bad.is_empty(), "names outside the compat modules:\n{}", bad.join("\n"));
}

/// What counts as the name and what does not.
#[test]
fn what_the_guard_finds() {
    let name = |k: usize| String::from_utf8(NAMES[k].to_vec()).unwrap();
    let (p, v) = (name(0), name(1));
    let up = p.to_ascii_uppercase();
    for hit in [
        format!("{up}SUBSETALL"),
        format!("{{{up}FilterByLevel("),
        format!("Cubes('C')/{p}.Update"),
        format!("{up}-Sandbox"),
        format!("fn {p}_member()"),
        format!("#{v}.{p}.api"),
        format!("docs/{p}-notes.md"),
        format!("\\n{up}SORT"),
        v.to_ascii_uppercase(),
    ] {
        assert!(!found(&hit).is_empty(), "{hit}");
    }
    for miss in [
        format!("0x7f{p}"),
        format!("x{p}"),
        format!("{p}0"),
        format!("{up}23"),
        format!("{v}x"),
        format!("lib{v}"),
        "time, team 1, atm 1".to_string(),
        "0xdeadbeef".to_string(),
    ] {
        assert!(found(&miss).is_empty(), "{miss}");
    }
}
