//! `mz fmt`: canonical formatting of `.mz` files through the lossless CST.

use crate::errors::{check_failed, compile_failed, usage};
use crate::render_diagnostics;
use anyhow::Result;
use muz_syntax::format_source;
use std::path::{Path, PathBuf};

/// `mz fmt` arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct FmtCmd {
    /// Check formatting without modifying files (exits non-zero if any file differs)
    #[arg(long)]
    check: bool,
    /// Paths to `.mz` files or directories to format (default: `.`)
    paths: Vec<PathBuf>,
}

/// `mz fmt`: formats the given files and directories (default: `.`).
pub(crate) fn run(cmd: FmtCmd) -> Result<()> {
    let targets = if cmd.paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        cmd.paths
    };
    let report = run_fmt(&targets, cmd.check)?;
    if !report.is_empty() {
        crate::cli_output::report(report)?;
    }
    Ok(())
}

pub fn run_fmt(paths: &[PathBuf], check: bool) -> Result<String> {
    let mut mz_files = Vec::new();
    for p in paths {
        collect_mz_files(p, &mut mz_files)?;
    }
    mz_files.sort();
    mz_files.dedup();

    let mut unformatted = Vec::new();
    let mut changed = 0usize;

    for file in &mz_files {
        let src = std::fs::read_to_string(file)?;
        let path_str = file.to_string_lossy().to_string();
        let formatted = match format_source(&path_str, &src) {
            Ok(f) => f,
            Err(diags) => {
                let rendered = render_diagnostics(&diags);
                eprintln!("{rendered}");
                return Err(compile_failed(format!(
                    "formatting failed with {} error(s)",
                    diags.len()
                )));
            }
        };
        if formatted != src {
            if check {
                unformatted.push(file.display().to_string());
            } else {
                std::fs::write(file, formatted)?;
                changed += 1;
            }
        }
    }

    if check {
        if !unformatted.is_empty() {
            return Err(check_failed(format!(
                "unformatted `.mz` file(s):\n  {}",
                unformatted.join("\n  ")
            )));
        }
        return Ok(format!(
            "ok: {} `.mz` file(s) canonically formatted",
            mz_files.len()
        ));
    }

    Ok(format!(
        "formatted {} of {} `.mz` file(s)",
        changed,
        mz_files.len()
    ))
}

fn collect_mz_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if path.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if path.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let p = entry.path();
            if p.is_dir() {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if !name.starts_with('.') && name != "target" {
                    collect_mz_files(&p, out)?;
                }
            } else if p.extension().is_some_and(|e| e == "mz") {
                out.push(p);
            }
        }
        return Ok(());
    }
    Err(usage(format!("path does not exist: {}", path.display())))
}
