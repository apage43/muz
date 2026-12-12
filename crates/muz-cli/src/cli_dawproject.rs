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
    /// Reject approximations and losses in the selected format. MIDI omits the audio graph even in strict mode.
    #[arg(long)]
    strict: bool,
    /// Print a JSON fidelity report, including on strict refusal
    #[arg(long)]
    json: bool,
    /// Render every track and embed the stems as muted audio tracks (`.dawproject` only)
    #[arg(long)]
    stems: bool,
}

/// `mz dawproject`.
pub(crate) fn run(cmd: DawprojectCmd) -> Result<()> {
    let summary = run_dawproject(&cmd.path, &cmd.out, cmd.strict, cmd.stems, cmd.json)?;
    if !cmd.json {
        println!("{summary}");
    }
    Ok(())
}

pub fn run_dawproject(
    path: &Path,
    out: &Path,
    strict: bool,
    with_stems: bool,
    json: bool,
) -> Result<String> {
    let ws = compile_or_report(path)?;
    let plan = muz_perform::PerformancePlan::owned(&ws, ensure_renderable_topology(&ws));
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
        export_smf(&plan, out, strict)
    } else {
        let mut audio_stems = BTreeMap::new();
        if with_stems {
            let vocals = VocalPolicy {
                fresh: false,
                fallback: VocalFallback::Error,
                ..Default::default()
            };
            let mut prepared =
                prepare_render(plan.clone(), vocals, true, false, DEFAULT_SAMPLE_RATE)?;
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
        export_dawproject(&plan, &options, out)
    };

    let (report, exported) = match res {
        Ok(report) => (report, true),
        Err(InterchangeError::StrictFidelityRejected(report)) => (report, false),
        Err(other) => bail!("export failed: {other}"),
    };
    let format = if is_smf { "midi" } else { "dawproject" };
    let blockers = report.non_exact();
    let outside = &report.outside_format;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "format":format,"strict":strict,"exported":exported,
                "passes_strict":report.passes_strict(),
                "issues":report.issues,"strict_blockers":blockers,"outside_format":outside,
            }))?
        );
    } else {
        for issue in &blockers {
            eprintln!(
                "strict blocker[{:?}:{}]: {}",
                issue.severity, issue.code, issue.node_path
            );
        }
        for issue in outside {
            eprintln!(
                "outside format[{:?}:{}]: {}",
                issue.severity, issue.code, issue.node_path
            );
        }
    }
    let scope = format!(
        "{} strict blocker(s), {} outside the format",
        blockers.len(),
        outside.len()
    );
    if !exported {
        return Err(check_failed(format!(
            "`--strict` {format} export rejected ({scope})"
        )));
    }
    Ok(format!(
        "exported `{}` -> {} (strict={strict}, {scope})",
        plan.topology().piece_name,
        out.display()
    ))
}
