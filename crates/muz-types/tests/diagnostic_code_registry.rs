//! Every diagnostic code written anywhere in the workspace's Rust sources is
//! registered in [`DiagCode`] (or reserved in [`RETIRED_CODES`]), and every
//! registered code is used somewhere.

use muz_types::{DiagCode, RETIRED_CODES};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy();
        if path.is_dir() {
            if name != "target" && !name.starts_with('.') {
                rust_files(&path, out);
            }
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

/// Every code-shaped token in `text` (`E` or `W` and four digits, not part
/// of a longer word), with its line.
fn code_tokens(text: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        let bytes = line.as_bytes();
        for i in 0..bytes.len() {
            let is_code = matches!(bytes[i], b'E' | b'W')
                && bytes.len() >= i + 5
                && bytes[i + 1..i + 5].iter().all(u8::is_ascii_digit)
                && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
                && bytes
                    .get(i + 5)
                    .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'));
            if is_code {
                found.push((line_no + 1, &line[i..i + 5]));
            }
        }
    }
    found
}

#[test]
fn every_code_in_the_workspace_is_registered_and_every_registered_code_is_used() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let registry = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/diagnostic_codes.rs");
    let mut files = Vec::new();
    rust_files(crates, &mut files);
    assert!(files.len() > 50, "found only {} source files", files.len());

    let retired: BTreeSet<&str> = RETIRED_CODES.iter().map(|(code, _)| *code).collect();
    let mut unknown = Vec::new();
    let mut uses: BTreeMap<&str, usize> = BTreeMap::new();
    let texts: Vec<(PathBuf, String)> = files
        .into_iter()
        .filter(|f| *f != registry)
        .map(|f| {
            let text = std::fs::read_to_string(&f).unwrap();
            (f, text)
        })
        .collect();
    for (file, text) in &texts {
        for (line, token) in code_tokens(text) {
            match DiagCode::parse(token) {
                Some(code) => *uses.entry(code.as_str()).or_default() += 1,
                None if retired.contains(token) => {}
                None => unknown.push(format!("{}:{line}: {token}", file.display())),
            }
        }
    }
    assert!(
        unknown.is_empty(),
        "codes missing from the registry in muz-types/src/diagnostic_codes.rs:\n{}",
        unknown.join("\n")
    );
    let unused: Vec<&str> = DiagCode::ALL
        .iter()
        .map(|c| c.as_str())
        .filter(|c| !uses.contains_key(c))
        .collect();
    assert!(
        unused.is_empty(),
        "registered codes used nowhere (retire them): {unused:?}"
    );
}

#[test]
fn registered_and_retired_codes_are_unique() {
    let mut seen = BTreeSet::new();
    for code in DiagCode::ALL
        .iter()
        .map(|c| c.as_str())
        .chain(RETIRED_CODES.iter().map(|(c, _)| *c))
    {
        assert!(seen.insert(code), "{code} is listed twice");
    }
}
