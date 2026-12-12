//! `mz check`: compile a piece or part, perform it, and judge its static
//! rules; with `--audio` (or anything that implies it) render it and judge
//! the acoustic rules too. The report formatting lives in [`check_report`].

use crate::check_report;
use crate::cli_daemon;
use crate::cli_render::{
    emit_render_warnings, prepare_render, render_error, vocal_fallback, vocal_fallback_metric,
    vocal_fallback_parts,
};
use crate::errors::{check_failed, compile_failed};
use crate::{compile_workspace, render_diagnostics};
use anyhow::{Context, Result};
use muz_gates::{
    AcousticCheckInput, AudioMeasurements, StaticCheckInput, StereoSignal, attach_baseline_deltas,
    evaluate_acoustic_checks, evaluate_static_checks,
};
use muz_render::{
    Checkpoints, DEFAULT_SAMPLE_RATE, RenderOutput, RenderRequest, SectionMode, Selection,
    VocalFallback, VocalPolicy, acoustic_bus_targets, ensure_renderable_topology,
};
use muz_score::CompiledWorkspace;
use muz_types::{
    Diagnostic, DiagnosticSeverity, GateMetric, GateSeverity, GateStatus, SessionTopology,
};
use muz_workspace::{DaemonChoice, DaemonMode, Session};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// `mz check` arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct CheckCmd {
    /// Path to a `.mz` piece or part file, or piece directory
    path: PathBuf,
    /// Also run in-scope acoustic rules and measure the master at 48 kHz
    #[arg(long)]
    audio: bool,
    /// Render and check one section (e.g. `chorus#1`); implies `--audio`
    #[arg(long)]
    section: Option<String>,
    /// Compare metrics with a JSON baseline for the same scope; implies `--audio`
    #[arg(long)]
    baseline: Option<PathBuf>,
    /// Save computed metrics as a JSON baseline; implies `--audio`
    #[arg(long)]
    save_baseline: Option<PathBuf>,
    /// Write a JSON inventory of playback resources and cached vocal alignment before rendering
    #[arg(long, value_name = "FILE")]
    resources: Option<PathBuf>,
    /// Print JSON including status, measured values and available deltas
    #[arg(long)]
    json: bool,
    /// Compare `stem_null` rules on TARGET against a reference WAV file (repeatable); implies `--audio`
    #[arg(long = "reference", value_name = "TARGET=WAV")]
    references: Vec<String>,
    /// Fall back to the built-in voice when the external vocal backend is unavailable (noted in the report)
    #[arg(long)]
    allow_vocal_fallback: bool,
    #[command(flatten)]
    daemon: cli_daemon::DaemonFlags,
}

/// `mz check`: prints the report, and fails when a check failed.
pub(crate) fn run(cmd: CheckCmd) -> Result<()> {
    let opts = CheckOptions {
        audio: cmd.audio,
        section: cmd.section.as_deref(),
        baseline: cmd.baseline.as_deref(),
        save_baseline: cmd.save_baseline.as_deref(),
        json: cmd.json,
        resources: cmd.resources.as_deref(),
        vocals: vocal_fallback(cmd.allow_vocal_fallback),
        checkpoints: Checkpoints::Default,
        references: cmd
            .references
            .iter()
            .map(|spec| check_report::parse_reference_spec(spec))
            .collect::<Result<_>>()?,
        daemon: cmd.daemon.choice(),
    };
    let (report, failed) = run_check_with_options(&cmd.path, &opts)?;
    println!("{report}");
    if failed {
        return Err(check_failed("one or more checks failed"));
    }
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct CheckOptions<'a> {
    pub audio: bool,
    pub section: Option<&'a str>,
    pub baseline: Option<&'a Path>,
    pub save_baseline: Option<&'a Path>,
    pub json: bool,
    pub resources: Option<&'a Path>,
    pub vocals: VocalFallback,
    /// Where exact section renders keep their checkpoints.
    pub checkpoints: Checkpoints,
    /// `stem_null` reference recordings by check target; implies `--audio`.
    pub references: Vec<(String, PathBuf)>,
    /// Where the check render runs (default: in this process).
    pub daemon: DaemonChoice,
}

impl CheckOptions<'_> {
    /// Whether the check renders audio: `--audio`, or an option that needs a render.
    fn runs_audio(&self) -> bool {
        self.audio
            || self.section.is_some()
            || self.baseline.is_some()
            || self.save_baseline.is_some()
            || !self.references.is_empty()
    }
}

#[cfg(test)]
pub fn run_check(path: &Path) -> Result<String> {
    let (report, failed) = run_check_with_options(path, &CheckOptions::default())?;
    if failed {
        return Err(check_failed("static verification failed"));
    }
    Ok(report)
}

/// Runs `mz check` on `path`: the report, and whether a check failed.
pub fn run_check_with_options(path: &Path, opts: &CheckOptions<'_>) -> Result<(String, bool)> {
    let run_audio = opts.runs_audio();
    let mut daemon = attach_check_daemon(opts, path, run_audio)?;
    let ws = compile_workspace(path, false)?;
    let plan = muz_perform::PerformancePlan::owned(&ws, ensure_renderable_topology(&ws));
    if let Some(path) = opts.resources {
        crate::resources::write(&plan, path)?;
    }
    let events = performance_warnings(&plan)?;
    let mut compile_warnings = ws.warnings.clone();
    if !opts.json {
        compile_warnings.extend(check_report::group_performance(&events));
    }
    let mut metrics = static_check_metrics(&plan)?;
    let references =
        check_report::load_references(&opts.references, plan.topology(), DEFAULT_SAMPLE_RATE)?;

    if !run_audio {
        if opts.json {
            metrics.extend(events.into_iter().map(check_report::performance_metric));
        }
        return static_report(&plan, metrics, &mut compile_warnings, opts.json);
    }
    if !opts.json && !compile_warnings.is_empty() {
        eprintln!("{}", render_diagnostics(&compile_warnings));
    }

    let (topo, section) = run_check_render(plan, opts, daemon.as_mut(), &references, &mut metrics)?;
    let comparison = apply_baselines(opts, &ws, &mut metrics);
    if let Err(error) = &comparison {
        eprintln!("error: {error:#}");
    }
    let failed = comparison.is_err() || metrics.iter().any(|m| m.severity == GateSeverity::Fail);
    if opts.json {
        metrics.extend(compile_warnings.iter().map(check_report::diagnostic_metric));
        metrics.extend(events.into_iter().map(check_report::performance_metric));
        return Ok((check_report::metrics_json_string(&metrics)?, failed));
    }
    let bounds = check_report::RuleBounds::of(&topo);
    let table =
        check_report::metrics_table(&metrics, &bounds, &topo.piece_name, section.as_deref());
    Ok((table, failed))
}

/// The daemon session the check render runs in. Only the render of an
/// acoustic check runs in the daemon, so a static check does not look for
/// one; `--daemon` still requires one.
fn attach_check_daemon(
    opts: &CheckOptions<'_>,
    path: &Path,
    run_audio: bool,
) -> Result<Option<Session>> {
    if run_audio || opts.daemon.mode == DaemonMode::Require {
        Ok(cli_daemon::attach_render(&opts.daemon, path, "check")?.filter(|_| run_audio))
    } else {
        Ok(None)
    }
}

/// Performance errors stop the check. Keep the original warning events until
/// the caller has chosen text or JSON.
fn performance_warnings(
    plan: &muz_perform::PerformancePlan<'_>,
) -> Result<Vec<muz_perform::PerformanceEvent>> {
    let (errors, warnings): (Vec<_>, Vec<_>) = muz_perform::planned_events(plan)
        .into_iter()
        .partition(|e| e.diagnostic.severity == DiagnosticSeverity::Error);
    if !errors.is_empty() {
        let errors: Vec<_> = errors.into_iter().map(|e| e.diagnostic).collect();
        eprintln!("{}", render_diagnostics(&errors));
        return Err(compile_failed(format!(
            "performance failed with {} diagnostic(s)",
            errors.len()
        )));
    }
    Ok(warnings)
}

/// The report of a check without a render: every device is built once, as
/// the render would build it (a missing external asset is a warning, any
/// other device that cannot be built an error), then the diagnostics, the
/// rule rows and the summary line.
fn static_report(
    plan: &muz_perform::PerformancePlan<'_>,
    mut metrics: Vec<GateMetric>,
    compile_warnings: &mut Vec<Diagnostic>,
    json: bool,
) -> Result<(String, bool)> {
    let ws = plan.workspace();
    let topo = plan.topology();
    let (kernel_errors, kernel_warnings): (Vec<Diagnostic>, Vec<Diagnostic>) =
        crate::cli_kernels::kernel_diagnostics(ws, topo, DEFAULT_SAMPLE_RATE)
            .into_iter()
            .partition(|d| d.severity == DiagnosticSeverity::Error);
    compile_warnings.extend(kernel_warnings);
    compile_warnings.extend(crate::cli_kernels::coverage_diagnostics(plan));
    let failed =
        !kernel_errors.is_empty() || metrics.iter().any(|m| m.severity == GateSeverity::Fail);
    if json {
        metrics.extend(
            compile_warnings
                .iter()
                .chain(&kernel_errors)
                .map(check_report::diagnostic_metric),
        );
        return Ok((check_report::metrics_json_string(&metrics)?, failed));
    }
    let mut lines = Vec::new();
    let bounds = check_report::RuleBounds::of(topo);
    let (missing, warnings): (Vec<_>, Vec<_>) = compile_warnings
        .drain(..)
        .partition(|d| d.code == crate::cli_kernels::MISSING_ASSET_CODE);
    for (status, mut diagnostics) in [
        (GateStatus::Failed, kernel_errors),
        (GateStatus::Unverified, missing),
        (GateStatus::Warned, warnings),
    ] {
        if !diagnostics.is_empty() {
            if status == GateStatus::Unverified {
                for d in &mut diagnostics {
                    d.message.push_str(" (unverified)");
                }
            }
            lines.push(render_diagnostics(&diagnostics));
        }
        lines.extend(
            metrics
                .iter()
                .filter(|m| m.status() == status)
                .map(|m| check_report::metric_report(m, &bounds)),
        );
    }
    if !failed {
        lines.push(static_summary(ws));
    }
    Ok((lines.join("\n"), failed))
}

/// The `ok: ...` line of a static check that passed.
fn static_summary(ws: &CompiledWorkspace) -> String {
    let total_voicings: usize = ws.parts.values().map(|p| p.score.events.len()).sum();
    format!(
        "ok: {} ({}, {} sections, {} parts, {} voicings, {} patches, {} tracks, {})",
        ws.topology.piece_name,
        check_report::counted(ws.source.loaded_files.len(), "file"),
        ws.topology.spine.sections.len(),
        ws.parts.len(),
        total_voicings,
        ws.patches.len(),
        ws.topology.tracks.len(),
        check_report::counted(
            check_report::rule_count(&ws.topology, &ws.check_assertions),
            "check rule"
        ),
    )
}

/// Renders the master, every track stem and the buses acoustic rules measure
/// (a section exactly, through the checkpoint store), in the daemon when one
/// is attached, and runs the acoustic checks on the result. A render that
/// fails as a check (a non-finite sample: `render.non_finite`) adds its row
/// and leaves no audio to measure. Returns the rendered topology and the
/// resolved section id.
fn run_check_render(
    plan: muz_perform::PerformancePlan<'_>,
    opts: &CheckOptions<'_>,
    daemon: Option<&mut Session>,
    references: &BTreeMap<String, StereoSignal>,
    metrics: &mut Vec<GateMetric>,
) -> Result<(SessionTopology, Option<String>)> {
    let ws = plan.workspace();
    let topo = plan.topology();
    let vocals = VocalPolicy {
        fresh: false,
        fallback: opts.vocals,
        ..Default::default()
    };
    let bus_targets: BTreeSet<String> = acoustic_bus_targets(topo).into_iter().collect();
    let request = match opts.section {
        Some(section) => RenderRequest::section(section, SectionMode::Exact),
        None => RenderRequest::full(),
    }
    .stems(Selection::All)
    .buses(Selection::Only(bus_targets))
    .checkpoints(opts.checkpoints.clone());
    let resolve = |topo: &SessionTopology| {
        opts.section
            .map(|s| muz_render::resolve_section(&topo.spine, s).map(str::to_owned))
            .transpose()
            .map_err(render_error)
    };
    let mut fallback_parts = 0;
    let (rendered, topo, section_id) = match daemon {
        Some(session) => {
            let section_id = resolve(topo)?;
            let rendered = match cli_daemon::render(
                session,
                ws,
                None,
                vocals,
                &request,
                DEFAULT_SAMPLE_RATE,
            ) {
                Ok((output, warnings)) => {
                    fallback_parts = vocal_fallback_parts(warnings.iter().map(|w| w.code));
                    Some(output)
                }
                Err(error) => match error.as_failed_check(section_id.as_deref()) {
                    Some(metric) => {
                        eprintln!("{}", render_diagnostics(&[error.to_diagnostic()]));
                        metrics.push(metric);
                        None
                    }
                    None => return Err(cli_daemon::render_failure(error)),
                },
            };
            (rendered, plan.into_topology(), section_id)
        }
        None => {
            let mut prepared = prepare_render(plan, vocals, true, false, DEFAULT_SAMPLE_RATE)?;
            fallback_parts = vocal_fallback_parts(prepared.warnings.iter().map(|w| w.code()));
            let section_id = resolve(&prepared.topology)?;
            let rendered = match prepared.render(&request) {
                Ok(output) => Some(output),
                Err(error) => match error.as_failed_check(section_id.as_deref()) {
                    Some(metric) => {
                        eprintln!("{}", render_diagnostics(&[error.to_diagnostic()]));
                        metrics.push(metric);
                        None
                    }
                    None => return Err(render_error(error)),
                },
            };
            (rendered, prepared.topology.clone(), section_id)
        }
    };
    if fallback_parts > 0 {
        metrics.push(vocal_fallback_metric(fallback_parts, section_id.as_deref()));
    }
    if let Some(output) = rendered {
        emit_render_warnings(&output.warnings);
        measure_check_render(output, &topo, section_id.as_deref(), references, metrics);
    }
    Ok((topo, section_id))
}

/// Source and executable hashes identify the run. They may differ across a
/// comparison, whereas the declared piece and measurement settings must agree.
#[derive(serde::Serialize, serde::Deserialize)]
struct Baseline<T> {
    piece: String,
    source_sha256: String,
    engine_sha256: String,
    metrics: Vec<T>,
}

fn apply_baselines(
    opts: &CheckOptions<'_>,
    ws: &CompiledWorkspace,
    metrics: &mut [GateMetric],
) -> Result<()> {
    let piece = &ws.topology.piece_name;
    if let Some(bp) = opts.baseline {
        let raw = std::fs::read_to_string(bp)
            .with_context(|| format!("failed reading baseline `{}`", bp.display()))?;
        let saved: Baseline<serde_json::Value> = serde_json::from_str(&raw)
            .with_context(|| format!("invalid baseline `{}`. Run --save-baseline on the original score to create a new file", bp.display()))?;
        let prev = check_report::decode_rows(saved.metrics)?;
        attach_baseline_deltas(piece, metrics, &saved.piece, &prev)?;
    }
    if let Some(sp) = opts.save_baseline {
        use sha2::{Digest, Sha256};
        let mut engine = Sha256::new();
        std::io::copy(
            &mut std::fs::File::open(std::env::current_exe()?)?,
            &mut engine,
        )?;
        let saved = Baseline {
            piece: piece.clone(),
            source_sha256: muz_workspace::attach::source_digest(ws),
            engine_sha256: format!("{:x}", engine.finalize()),
            metrics: metrics.iter().map(check_report::MetricRow::from).collect(),
        };
        if let Some(parent) = sp.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(sp, serde_json::to_vec_pretty(&saved)?)?;
    }
    Ok(())
}

/// The score and performance rules and `check <expr>` assertions of `ws`,
/// judged on the topology that would be rendered.
pub(crate) fn static_check_metrics(
    plan: &muz_perform::PerformancePlan<'_>,
) -> Result<Vec<GateMetric>> {
    // The score rules judge the parts as performed, `with` modifiers included.
    let ws = plan.workspace();
    let topo = plan.topology();
    let performed = muz_gates::performed_parts(plan)
        .map_err(|e| compile_failed(format!("error[{}]: {e}", e.code())))?;
    Ok(evaluate_static_checks(&StaticCheckInput {
        topology: topo,
        parts: &ws.parts,
        performed: &performed,
        assertions: &ws.check_assertions,
        root_dir: &ws.source.root_dir,
    }))
}

/// The master telemetry rows every acoustic report carries, unless a rule
/// already measured the same quantity on the master.
const TELEMETRY_ROWS: [&str; 9] = [
    "telemetry.lufs",
    "telemetry.lra",
    "telemetry.true_peak_dbtp",
    "telemetry.crest_db",
    "telemetry.ltas_2k_4k_db",
    "telemetry.ltas_4k_8k_db",
    "telemetry.ltas_8k_16k_db",
    "telemetry.mid_side_db",
    "telemetry.sub_150hz_corr",
];

/// Runs the acoustic checks on a check render and appends the master's
/// telemetry rows.
fn measure_check_render(
    output: RenderOutput,
    topo: &SessionTopology,
    resolved_section: Option<&str>,
    references: &BTreeMap<String, StereoSignal>,
    metrics: &mut Vec<GateMetric>,
) {
    let RenderOutput {
        start_frame,
        master: (master_l, master_r),
        mut stems,
        buses,
        ..
    } = output;
    // Buses are measured under their bus ids.
    stems.extend(buses);

    metrics.extend(evaluate_acoustic_checks(&AcousticCheckInput {
        topology: topo,
        start_frame,
        section: resolved_section,
        sample_rate: DEFAULT_SAMPLE_RATE,
        master: (&master_l, &master_r),
        stems: &stems,
        references,
    }));

    let meas = AudioMeasurements::new(&master_l, &master_r, DEFAULT_SAMPLE_RATE);
    let values = [
        meas.integrated_lufs,
        meas.lra_lu,
        meas.true_peak_dbtp,
        meas.crest_db,
        meas.ltas_band_db(2_000.0, 4_000.0),
        meas.ltas_band_db(4_000.0, 8_000.0),
        meas.ltas_band_db(8_000.0, 16_000.0),
        meas.mid_side_db,
        meas.sub_mono_correlation(150.0),
    ];
    for (gate_id, value) in TELEMETRY_ROWS.into_iter().zip(values) {
        if !metrics
            .iter()
            .any(|m| m.target == "master" && m.gate_id == gate_id)
        {
            let mut row = GateMetric::new(gate_id, "master", value, GateSeverity::Info);
            row.section = resolved_section.map(str::to_owned);
            row.analysis = Some(muz_types::GateAnalysis {
                sample_rate: DEFAULT_SAMPLE_RATE,
                start_frame,
                frames: master_l.len() as u64,
                settings: muz_types::AnalysisSettings::Standard,
            });
            metrics.push(row);
        }
    }
}
