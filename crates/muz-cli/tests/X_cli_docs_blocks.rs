//! Docs as tests: every ```` ```mz ```` block in README.md and docs/*.md is a
//! complete `.mz` file that passes static `mz check` with no error, warning
//! or failing rule.
//!
//! A block that only shows part of a file opts out with the info string
//! ```` ```mz fragment ````. Any other word after `mz` is refused, so a typo
//! cannot silently skip a block.
//!
//! The compile test runs only with `MZ_DOCS_TESTS=1` while the docs are being
//! rewritten; the fence parsing test always runs.

#![allow(non_snake_case)]

mod W_cli_common;
mod X_cli_shipped;

use W_cli_common::Project;
use X_cli_shipped::{check_problems, repo_root};
use std::path::PathBuf;

/// One ```` ```mz ```` block: where it starts and what it holds.
#[derive(Debug, PartialEq)]
struct Block {
    /// 1-based line of the opening fence.
    line: usize,
    fragment: bool,
    text: String,
}

/// The `mz` blocks of a Markdown file, or why the fences are malformed.
fn mz_blocks(markdown: &str) -> Result<Vec<Block>, String> {
    let mut blocks = Vec::new();
    let mut open: Option<(usize, Option<bool>, String)> = None;
    for (index, raw) in markdown.lines().enumerate() {
        let line = raw.trim_start();
        let number = index + 1;
        match open.as_mut() {
            Some((start, kind, text)) => {
                if line.starts_with("```") && line.trim_end() == "```" {
                    if let Some(fragment) = *kind {
                        blocks.push(Block {
                            line: *start,
                            fragment,
                            text: std::mem::take(text),
                        });
                    }
                    open = None;
                } else {
                    text.push_str(raw);
                    text.push('\n');
                }
            }
            None => {
                let Some(info) = line.strip_prefix("```") else {
                    continue;
                };
                let mut words = info.split_whitespace();
                let kind = match words.next() {
                    Some("mz") => match (words.next(), words.next()) {
                        (None, _) => Some(false),
                        (Some("fragment"), None) => Some(true),
                        _ => {
                            return Err(format!(
                                "line {number}: unknown marker in `{}` (expected ```mz or ```mz fragment)",
                                line.trim_end()
                            ));
                        }
                    },
                    _ => None,
                };
                open = Some((number, kind, String::new()));
            }
        }
    }
    match open {
        Some((start, _, _)) => Err(format!("line {start}: code fence is never closed")),
        None => Ok(blocks),
    }
}

/// README.md and every Markdown file directly under docs/.
fn documents() -> Vec<PathBuf> {
    let root = repo_root();
    let mut docs: Vec<PathBuf> = std::fs::read_dir(root.join("docs"))
        .expect("docs directory")
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    docs.sort();
    docs.insert(0, root.join("README.md"));
    docs
}

#[test]
fn X_cli_fences_are_read_with_their_markers() {
    let md = "intro\n```mz\npiece a\n```\n\n```sh\nmz check a.mz\n```\n  ```mz fragment\n  let x = 1\n  ```\n";
    assert_eq!(
        mz_blocks(md).unwrap(),
        vec![
            Block {
                line: 2,
                fragment: false,
                text: "piece a\n".into()
            },
            Block {
                line: 9,
                fragment: true,
                text: "  let x = 1\n".into()
            },
        ]
    );
    let typo = mz_blocks("```mz fragmnet\nlet x = 1\n```\n").unwrap_err();
    assert!(typo.contains("line 1: unknown marker"), "{typo}");
    let open = mz_blocks("text\n```mz\npiece a\n").unwrap_err();
    assert!(
        open.contains("line 2: code fence is never closed"),
        "{open}"
    );
}

#[test]
fn X_cli_doc_fences_are_well_formed() {
    let mut total = 0;
    for doc in documents() {
        let text = std::fs::read_to_string(&doc).unwrap();
        match mz_blocks(&text) {
            Ok(blocks) => total += blocks.len(),
            Err(why) => panic!("{}: {why}", doc.display()),
        }
    }
    assert!(total > 0, "no ```mz blocks found in README.md or docs/");
}

#[test]
fn X_cli_doc_blocks_pass_static_check() {
    if std::env::var_os("MZ_DOCS_TESTS").is_none_or(|v| v != "1") {
        eprintln!("skipped: set MZ_DOCS_TESTS=1 to check the ```mz blocks of README.md and docs/");
        return;
    }
    let root = repo_root();
    let p = Project::new();
    let mut checked = 0;
    let mut failures = Vec::new();
    for doc in documents() {
        let text = std::fs::read_to_string(&doc).unwrap();
        let rel = doc
            .strip_prefix(&root)
            .unwrap_or(&doc)
            .display()
            .to_string();
        for block in mz_blocks(&text).unwrap_or_else(|why| panic!("{rel}: {why}")) {
            if block.fragment {
                continue;
            }
            checked += 1;
            let file = p.write("block.mz", &block.text);
            if let Some(why) = check_problems(&p, &file, &[], &[]) {
                failures.push(format!("{rel}:{}:\n    {why}", block.line));
            }
        }
    }
    assert!(checked > 0, "no complete ```mz blocks to check");
    assert!(
        failures.is_empty(),
        "{} of {checked} doc blocks fail `mz check`:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
