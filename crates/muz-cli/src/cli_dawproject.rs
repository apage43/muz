//! `mz dawproject`: export a piece as a DAWProject bundle (optionally with
//! rendered stems) or as a Standard MIDI File, reporting what the format
//! cannot carry exactly.

use crate::cli_render::{emit_render_warnings, prepare_render, render_error};
use crate::compile_or_report;
use crate::errors::{check_failed, usage};
use anyhow::{Result, bail};
use muz_interchange::{DawProjectOptions, InterchangeError, export_dawproject, export_smf};
use muz_render::{
    DEFAULT_SAMPLE_RATE, RenderRequest, Selection, VocalFallback, VocalPolicy,
    ensure_renderable_topology,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `mz dawproject` arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct DawprojectCmd {
    /// Path to a `.mz` piece file or piece directory
    path: PathBuf,
    /// Output `.dawproject` or `.mid` file path
    #[arg(short, long)]
    out: PathBuf,
    /// Fail if any part of the piece would be approximated or dropped
    #[arg(long)]
    strict: bool,
    /// Render every track and embed the stems as muted audio tracks (`.dawproject` only)
    #[arg(long)]
    stems: bool,
}

/// `mz dawproject`.
pub(crate) fn run(cmd: DawprojectCmd) -> Result<()> {
    println!(
        "{}",
        run_dawproject(&cmd.path, &cmd.out, cmd.strict, cmd.stems)?
    );
    Ok(())
}

pub fn run_dawproject(path: &Path, out: &Path, strict: bool, with_stems: bool) -> Result<String> {
    let ws = compile_or_report(path)?;
    let topo = ensure_renderable_topology(&ws);
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let is_smf = out.extension().is_some_and(|e| e == "mid" || e == "midi");
    if with_stems && is_smf {
        return Err(usage(
            "`--stems` requires a `.dawproject` output path; `.mid` files cannot embed audio",
        ));
    }
    let res = if is_smf {
        export_smf(&topo, &ws.parts, out, strict)
    } else {
        let mut audio_stems = BTreeMap::new();
        if with_stems {
            let vocals = VocalPolicy {
                fresh: false,
                fallback: VocalFallback::Error,
                ..Default::default()
            };
            let mut prepared = prepare_render(
                muz_perform::PerformancePlan::new(&ws, &topo),
                vocals,
                true,
                false,
                DEFAULT_SAMPLE_RATE,
            )?;
            let output = prepared
                .render(&RenderRequest::full().stems(Selection::All))
                .map_err(render_error)?;
            emit_render_warnings(&output.warnings);
            drop(prepared);
            audio_stems = output
                .stems
                .into_iter()
                .map(|(track_id, (l, r))| (track_id, (DEFAULT_SAMPLE_RATE, l, r)))
                .collect();
        }
        let options = DawProjectOptions {
            strict,
            audio_stems: Some(&audio_stems),
        };
        export_dawproject(&topo, &ws.parts, &options, out)
    };

    let print_issue = |issue: &muz_types::FidelityIssue| {
        eprintln!(
            "fidelity[{:?}:{}]: {}",
            issue.severity, issue.code, issue.node_path
        );
    };
    match res {
        Ok(report) => {
            let non_exact = report.non_exact();
            for &issue in &non_exact {
                print_issue(issue);
            }
            for issue in &report.outside_format {
                eprintln!(
                    "outside format[{:?}:{}]: {}",
                    issue.severity, issue.code, issue.node_path
                );
            }
            Ok(format!(
                "exported `{}` -> {} (strict={}, {} non-exact fidelity issue(s), {} outside the format)",
                topo.piece_name,
                out.display(),
                strict,
                non_exact.len(),
                report.outside_format.len()
            ))
        }
        Err(InterchangeError::StrictFidelityRejected(report)) => {
            let non_exact = report.non_exact();
            for &issue in &non_exact {
                print_issue(issue);
            }
            Err(check_failed(format!(
                "`--strict` export rejected due to {} non-exact fidelity issue(s)",
                non_exact.len()
            )))
        }
        Err(other) => bail!("export failed: {other}"),
    }
}
