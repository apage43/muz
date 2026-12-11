//! Runs `mz check` (static or `--audio`) on a shipped or extracted `.mz`
//! target and judges the JSON report: a target is clean when `mz` exits 0,
//! prints no error or warning diagnostic, and every report row passes (or is
//! telemetry).

#![allow(dead_code)]

use crate::W_cli_common::{Project, Run};
use muz_types::GateSeverity;
use std::path::{Path, PathBuf};

#[path = "../../src/check_report/decode.rs"]
mod decode;

/// The repository root.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

/// The `.mz` files directly inside `dir`, sorted.
pub fn mz_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.expect("read shipped target"))
        .map(|entry| entry.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "mz"))
        .collect();
    files.sort();
    files
}

/// The directories directly inside `dir`, sorted.
pub fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.expect("read shipped target"))
        .map(|entry| entry.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// Runs `mz check --no-daemon --json [extra..] <target>` in `project` and
/// returns `None` when the target is clean, or the reasons it is not. A
/// diagnostic line on stderr that names one of the `expected` codes (for
/// example `warning[W0363]`) is tolerated.
pub fn check_problems(
    project: &Project,
    target: &Path,
    extra: &[&str],
    expected: &[&str],
) -> Option<String> {
    let target_text = target.to_str().expect("UTF-8 path");
    let mut args = vec!["check", "--no-daemon", "--json"];
    args.extend_from_slice(extra);
    args.push(target_text);
    report_problems(&project.mz(&args), expected)
}

/// A valid empty array means the target had no checks. Missing output means
/// we never saw a report, even when the process succeeded.
pub fn report_problems(run: &Run, expected: &[&str]) -> Option<String> {
    let mut problems = Vec::new();
    if !run.ok {
        problems.push("`mz check` exited with failure".to_string());
    }
    let mut lines = run.stderr.lines().peekable();
    while let Some(line) = lines.next() {
        let line = line.trim_start();
        let diagnostic =
            line.starts_with("error") || line.starts_with("warning") || line.starts_with("Error");
        let tolerated = expected
            .iter()
            .any(|code| line.starts_with(&format!("warning[{code}]")));
        if diagnostic && !tolerated {
            // Keep the `--> file:line:column` location that follows a diagnostic.
            match lines.peek() {
                Some(at) if at.trim_start().starts_with("-->") => {
                    problems.push(format!("{line} ({})", at.trim()))
                }
                _ => problems.push(line.to_string()),
            }
        }
    }
    match decode::metrics_from_json(&run.stdout) {
        Ok(rows) => {
            for row in rows {
                match row.severity {
                    GateSeverity::Info | GateSeverity::Pass => continue,
                    GateSeverity::Warn if expected.contains(&row.gate_id.as_str()) => continue,
                    GateSeverity::Warn | GateSeverity::Fail => problems.push(format!(
                        "{:?} {} on `{}`: value {}, threshold {:?}, detail {:?}",
                        row.severity, row.gate_id, row.target, row.value, row.threshold, row.detail
                    )),
                }
            }
        }
        Err(error) => problems.push(format!(
            "invalid or missing JSON report on stdout ({error}):\n{}\n{}",
            run.stdout, run.stderr
        )),
    }
    if problems.is_empty() {
        None
    } else {
        Some(problems.join("\n    "))
    }
}
