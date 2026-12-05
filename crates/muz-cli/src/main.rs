mod render_profile;
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use muz_gates::{
    AcousticCheckInput, AudioMeasurements, StaticCheckInput, attach_baseline_deltas,
    evaluate_acoustic_checks, evaluate_static_checks,
};
use muz_graph::{GraphExecutor, StereoBuffer};
use muz_interchange::{
    DawProjectOptions, InterchangeError, export_dawproject_performed, export_smf_performed,
};
use muz_kernels::{
    GainKernel, StudioSynthKernel, builtin_device_specs, instantiate_kernel, write_wav_stereo,
    write_wavpack_stereo,
};
#[cfg(test)]
use muz_perform::lower_to_gestures;
use muz_perform::{
    GestureSchedule, PerformedTone, allocate_voices, lower_part, lower_part_performed,
};
use muz_plugins::stem_cache::DEFAULT_STEM_CACHE_BYTES;
use muz_plugins::vocal_runner::{
    VocalBackendResolution, VocalFallbackReason, mix_vocal_renders, synthesize_vocals_builtin,
    synthesize_vocals_resolved_for_piece,
};
use muz_plugins::{
    ActivationConfig, MainThreadHost, PluginHandle, StemCache, StemKey, VocalAudioBuffer,
    VocalPlaybackKernel, VocalRenderOutput, inspect_plugin_params, plugin_input_fingerprint,
    resolve_external_automations, resolve_plugin,
};
use muz_proto::{
    AnswerRecord, ChangeMutation, ChangeRecord, NoteRecord, ParamOverrideOp, RequestCandidate,
    RequestRecord, VocalSynthRequest,
};
use muz_rt::AudioKernel;
use muz_score::{CompiledWorkspace, ScoreEvent, compile_target};
use muz_syntax::format_source;
use muz_types::{
    AudioEdge, BusBinding, DeviceCategory, DeviceInstanceSpec, DeviceSpec, Diagnostic,
    DiagnosticSeverity, GateMetric, GateRule, GateSeverity, NodeId, ParamIdx, ParamScale,
    SessionTopology, TrackBinding, VoiceMode,
};
use muz_workspace::{
    CANONICAL_VOCAL_SAMPLE_RATE, CollaborationStore, build_vocal_synth_requests,
    compute_mz_tree_digest, generate_ulid, vocal_piece_frames,
};
#[cfg(test)]
use muz_workspace::{
    DEFAULT_VOCAL_VIBRATO_DELAY_S, DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS, build_vocal_synth_request,
};
use muzdesk::{DeskLaunchOptions, run_check_engine, run_desk};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Parser)]
#[command(
    name = "mz",
    version,
    about = "muz2 musical score, synthesis, and studio toolchain"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Typecheck, unit-check, and run static (or `--audio` acoustic) checks on a `.mz` piece or part
    Check {
        path: PathBuf,
        /// Render audio through the exact RenderHorizon graph and run acoustic checks
        #[arg(long)]
        audio: bool,
        /// Limit acoustic check rendering to a specific section (e.g. `chorus#1`); implies `--audio`
        #[arg(long)]
        section: Option<String>,
        /// Compare metrics against a saved JSON baseline; implies `--audio`
        #[arg(long)]
        baseline: Option<PathBuf>,
        /// Save computed metrics as a JSON baseline; implies `--audio`
        #[arg(long)]
        save_baseline: Option<PathBuf>,
        /// Emit structured JSON metrics instead of a human-readable summary/table
        #[arg(long)]
        json: bool,
    },
    /// Evaluate `.mz` expressions or inspect resolved score/performance structures
    Eval {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Format `.mz` source files canonically via the lossless CST
    Fmt {
        #[arg(long)]
        check: bool,
        paths: Vec<PathBuf>,
    },
    /// Render `.mz` piece, part, or section to audio
    Render {
        path: PathBuf,
        #[arg(short, long)]
        out: Option<PathBuf>,
        #[arg(long)]
        section: Option<String>,
        #[arg(long)]
        fresh: bool,
        #[arg(long)]
        preview: bool,
        /// Override export tail duration in seconds (defaults to piece `tail` declaration, or automatic silence detection)
        #[arg(long)]
        tail: Option<f64>,
    },
    /// Export or warm bounded WavPack stems
    Stems {
        path: PathBuf,
        #[arg(short, long)]
        out_dir: Option<PathBuf>,
        /// Also export bus output stems (`bus_<id>.wav` and `bus_<id>.wv`) alongside track stems
        #[arg(long)]
        buses: bool,
    },
    /// Export full-fidelity DAWProject bundle (or `.mid` SMF adapter)
    Dawproject {
        path: PathBuf,
        #[arg(short, long)]
        out: PathBuf,
        #[arg(long)]
        strict: bool,
        /// Render every track and embed the stems as muted audio tracks
        #[arg(long)]
        stems: bool,
    },
    /// Synthesize or warm cached vocal renders via configured JSON-stdio backend
    Vocals {
        path: PathBuf,
        #[arg(short, long)]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        fresh: bool,
    },
    /// List built-in devices or inspect built-in and external CLAP/VST3 plugin parameters
    Devices {
        #[command(subcommand)]
        action: DevicesCommand,
    },
    /// Launch `mz desk` companion UI (or run headless `--check-render` / `--check-engine` verification)
    Desk {
        path: Option<PathBuf>,
        #[arg(long)]
        check_render: Option<PathBuf>,
        #[arg(long)]
        scene: Option<String>,
        #[arg(long)]
        check_engine: bool,
        #[arg(long, default_value = "1680x980")]
        size: String,
        #[arg(long)]
        silent: bool,
        /// Play the desk keyboard from hardware MIDI: every hardware port, or the ports
        /// whose name contains SOURCE
        #[arg(long, value_name = "SOURCE", num_args = 0..=1, default_missing_value = "")]
        midi_in: Option<String>,
    },
    /// Inspect or record `.muzdesk/notes/` entries
    Note {
        path: Option<PathBuf>,
        #[arg(long)]
        add: Option<String>,
        #[arg(long)]
        section: Option<String>,
        #[arg(long)]
        part: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect, create, or answer `.muzdesk/requests/` A/B listening checkpoints
    Request {
        path: Option<PathBuf>,
        #[arg(long)]
        prompt: Option<String>,
        /// Candidate spec `id:label[:audio_path][:recommended]`
        #[arg(long = "candidate")]
        candidates: Vec<String>,
        #[arg(long)]
        answer: Option<String>,
        #[arg(long)]
        pick: Option<String>,
        #[arg(long)]
        comment: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Stage a `.muzdesk/changes/<ulid>.toml` parameter override against the current `.mz` tree
    Stage {
        path: PathBuf,
        #[arg(long)]
        summary: String,
        #[arg(long)]
        node: String,
        #[arg(long)]
        param: String,
        #[arg(long, allow_hyphen_values = true)]
        from: f32,
        #[arg(long, allow_hyphen_values = true)]
        to: f32,
        #[arg(long, default_value_t = 0)]
        param_idx: u16,
        /// Edit this bus even though more than one track feeds it (repeatable)
        #[arg(long = "acknowledge-bus")]
        acknowledge_bus: Vec<String>,
    },
    /// Apply a staged `.muzdesk/changes/<ulid>.toml` override cleanly via CAS guard
    Apply {
        change_ulid: String,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Read bundled `mz` language and stdlib documentation topics
    Docs { topic: Option<String> },
}

#[derive(Debug, Subcommand)]
enum DevicesCommand {
    /// List all built-in devices with categories and parameter names
    List {
        #[arg(long)]
        json: bool,
    },
    /// Inspect a built-in device ID or an external CLAP/VST3 plugin alias or path
    Inspect {
        alias_or_path: String,
        #[arg(long)]
        json: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Check {
            path,
            audio,
            section,
            baseline,
            save_baseline,
            json,
        } => {
            let opts = CheckOptions {
                audio,
                section: section.as_deref(),
                baseline: baseline.as_deref(),
                save_baseline: save_baseline.as_deref(),
                json,
            };
            let (report, failed) = run_check_with_options(&path, &opts)?;
            println!("{report}");
            if failed {
                bail!("one or more verification checks failed");
            }
        }
        Command::Eval { path, json } => {
            let out = run_eval(&path, json)?;
            println!("{out}");
        }
        Command::Fmt { check, paths } => {
            let targets = if paths.is_empty() {
                vec![PathBuf::from(".")]
            } else {
                paths
            };
            let report = run_fmt(&targets, check)?;
            if !report.is_empty() {
                println!("{report}");
            }
        }
        Command::Render {
            path,
            out,
            section,
            fresh,
            preview,
            tail,
        } => {
            let msg = run_render_with_tail(
                &path,
                out.as_deref(),
                section.as_deref(),
                fresh,
                preview,
                tail,
            )?;
            println!("{msg}");
        }
        Command::Stems {
            path,
            out_dir,
            buses,
        } => {
            let msg = run_stems_with_buses(&path, out_dir.as_deref(), buses)?;
            println!("{msg}");
        }
        Command::Dawproject {
            path,
            out,
            strict,
            stems,
        } => {
            let msg = run_dawproject(&path, &out, strict, stems)?;
            println!("{msg}");
        }
        Command::Vocals {
            path,
            out_dir,
            fresh,
        } => {
            let msg = run_vocals(&path, out_dir.as_deref(), fresh)?;
            println!("{msg}");
        }
        Command::Devices { action } => match action {
            DevicesCommand::List { json } => {
                let out = run_devices_list(json)?;
                println!("{out}");
            }
            DevicesCommand::Inspect {
                alias_or_path,
                json,
            } => {
                let out = run_devices_inspect(&alias_or_path, json)?;
                println!("{out}");
            }
        },
        Command::Docs { topic } => {
            let doc = run_docs(topic.as_deref())?;
            println!("{doc}");
        }
        Command::Desk {
            path,
            check_render,
            scene,
            check_engine,
            size,
            silent,
            midi_in,
        } => {
            let (w, h) = parse_viewport_size(&size)?;
            let opts = DeskLaunchOptions {
                project_path: path.map(|p| p.to_string_lossy().into_owned()),
                check_render_out: check_render
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                scene,
                check_engine,
                silent: silent || check_render.is_some() || check_engine,
                viewport: (w, h),
                scale: 1.0,
                midi_input: midi_in
                    .as_deref()
                    .map(muzdesk::MidiInputOptions::from_source_spec),
            };
            if check_engine
                && matches!(
                    std::env::var("MZ_PROFILE").as_deref(),
                    Ok("full" | "audition")
                )
            {
                let path = opts.project_path.as_deref().map(Path::new);
                let (ws, _, _) = muzdesk::engine::compile_default_or_target(path);
                let profile = muzdesk::engine::profile_workspace(
                    ws,
                    std::env::var("MZ_PROFILE").as_deref() == Ok("audition"),
                )?;
                render_profile::report_desk(profile);
            } else if check_engine {
                let rep = run_check_engine(&opts)?;
                println!(
                    "desk check-engine ok: piece=`{}` frames={} master_peak={:.3} strip_peak={:.3} loop_wrap={} noodle_peak={:.3} cas_rev={} abx={} snd_fds={}",
                    rep.piece_name,
                    rep.frames_advanced,
                    rep.master_peak,
                    rep.max_strip_peak,
                    rep.loop_wrapped,
                    rep.paused_noodle_peak,
                    rep.cas_revision_after,
                    rep.abx_switched,
                    rep.snd_fd_count,
                );
            } else if let Some(report) = run_desk(opts)? {
                println!(
                    "desk check-render ok: {}x{} scene=`{}` ({:?}, {} UI instances) -> {}",
                    report.width,
                    report.height,
                    report.scene,
                    report.backend,
                    report.instance_count,
                    check_render.unwrap().display()
                );
            }
        }
        Command::Note {
            path,
            add,
            section,
            part,
            json,
        } => {
            let root = resolve_collab_root(path.as_deref())?;
            let out = run_note(&root, add.as_deref(), section, part, json)?;
            println!("{out}");
        }
        Command::Request {
            path,
            prompt,
            candidates,
            answer,
            pick,
            comment,
            json,
        } => {
            let root = resolve_collab_root(path.as_deref())?;
            let out = run_request(&root, prompt, &candidates, answer, pick, comment, json)?;
            println!("{out}");
        }
        Command::Stage {
            path,
            summary,
            node,
            param,
            from,
            to,
            param_idx,
            acknowledge_bus,
        } => {
            let root = resolve_collab_root(Some(&path))?;
            let target_file = collab_target_file(&path);
            let op = ParamOverrideOp {
                node_path: node,
                param: ParamIdx(param_idx),
                param_id: param,
                from_value: from,
                to_value: to,
            };
            let out = run_stage_param(&root, summary, op, target_file, acknowledge_bus)?;
            println!("{out}");
        }
        Command::Apply { change_ulid, path } => {
            let root = resolve_collab_root(path.as_deref())?;
            let out = run_apply(&root, &change_ulid)?;
            println!("{out}");
        }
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
}

fn resolve_section_id<'a>(spine: &'a muz_types::FormSpine, query: &str) -> Result<&'a str> {
    if let Some(exact) = spine.sections.iter().find(|s| s.id == query) {
        return Ok(exact.id.as_str());
    }
    let matches: Vec<&str> = spine
        .sections
        .iter()
        .filter(|s| s.id.split('#').next() == Some(query))
        .map(|s| s.id.as_str())
        .collect();
    match matches.as_slice() {
        [only] => Ok(*only),
        [] => {
            let avail: Vec<&str> = spine.sections.iter().map(|s| s.id.as_str()).collect();
            bail!(
                "unknown section `{query}`; available sections: {}",
                if avail.is_empty() {
                    "(none)".to_owned()
                } else {
                    avail.join(", ")
                }
            )
        }
        many => bail!(
            "section `{query}` is ambiguous; specify one of: {}",
            many.join(", ")
        ),
    }
}

pub fn run_check(path: &Path) -> Result<String> {
    let (report, failed) = run_check_with_options(path, &CheckOptions::default())?;
    if failed {
        bail!("static verification failed");
    }
    Ok(report)
}

fn format_static_check_warning(w: &GateMetric) -> String {
    let sec_suffix = w
        .section
        .as_deref()
        .map(|s| format!(" in section `{s}`"))
        .unwrap_or_default();
    if w.gate_id == "target.unresolved" {
        format!(
            "warning[check:{}]: target `{}`{sec_suffix} did not match any part or bound track",
            w.gate_id, w.target
        )
    } else if let Some(threshold) = w.threshold {
        format!(
            "warning[check:{}]: target `{}`{sec_suffix} reported static check warning (value={:.3}, threshold={:.3})",
            w.gate_id, w.target, w.value, threshold
        )
    } else {
        format!(
            "warning[check:{}]: target `{}`{sec_suffix} reported static check warning (value={:.3})",
            w.gate_id, w.target, w.value
        )
    }
}

/// Compile warnings as `--json` rows: gate `compile.<code>`, target
/// `<file>:<line>`. They are not part of saved baselines.
fn compile_warning_metrics(warnings: &[Diagnostic]) -> Vec<GateMetric> {
    warnings
        .iter()
        .map(|d| {
            let (line, _, _) = source_location(&d.file, d.span.start as usize);
            let file = Path::new(&d.file)
                .file_name()
                .map_or_else(|| d.file.clone(), |n| n.to_string_lossy().into_owned());
            GateMetric {
                gate_id: format!("compile.{}", d.code),
                target: format!("{file}:{line}"),
                section: None,
                value: 1.0,
                baseline_delta: None,
                threshold: Some(0.0),
                severity: GateSeverity::Warn,
                location: Some(muz_types::SourceLocation {
                    file: d.file.clone(),
                    span: d.span,
                }),
                detail: None,
            }
        })
        .collect()
}

pub fn run_check_with_options(path: &Path, opts: &CheckOptions<'_>) -> Result<(String, bool)> {
    let ws = compile_or_report(path)?;
    // What performing the parts refuses or changes unasked is reported like a
    // compile diagnostic: errors stop the check, warnings join the report.
    let (perform_errors, perform_warnings): (Vec<Diagnostic>, Vec<Diagnostic>) =
        muz_perform::performance_diagnostics(&ws)
            .into_iter()
            .partition(|d| d.severity == DiagnosticSeverity::Error);
    if !perform_warnings.is_empty() {
        eprintln!("{}", render_diagnostics(&perform_warnings));
    }
    if !perform_errors.is_empty() {
        eprintln!("{}", render_diagnostics(&perform_errors));
        bail!(
            "performance failed with {} diagnostic(s)",
            perform_errors.len()
        );
    }
    let compile_warnings: Vec<Diagnostic> = ws
        .warnings
        .iter()
        .cloned()
        .chain(perform_warnings)
        .collect();
    let topo = ensure_renderable_topology(&ws);
    let run_audio = opts.audio
        || opts.section.is_some()
        || opts.baseline.is_some()
        || opts.save_baseline.is_some();

    let mut performed_by_part = BTreeMap::new();
    for (part_id, part) in &ws.parts {
        let tones = lower_part(part, &topo.spine)
            .map_err(|e| anyhow::anyhow!("lowering part `{part_id}` failed: {e}"))?;
        let allocs = allocate_voices(&tones);
        performed_by_part.insert(part_id.clone(), (tones, allocs));
    }

    let mut metrics = evaluate_static_checks(&StaticCheckInput {
        topology: &topo,
        parts: &ws.parts,
        performed: &performed_by_part,
        assertions: &ws.check_assertions,
        root_dir: &ws.root_dir,
    });
    append_monophonic_static_checks(&topo.gates, &topo.tracks, &ws.parts, &mut metrics);

    if !run_audio {
        for m in &mut metrics {
            m.value = sanitize_json_f64(m.value);
            m.threshold = m.threshold.map(sanitize_json_f64);
        }
        let warnings: Vec<&GateMetric> = metrics
            .iter()
            .filter(|m| m.severity == GateSeverity::Warn)
            .collect();
        let failures: Vec<&GateMetric> = metrics
            .iter()
            .filter(|m| m.severity == GateSeverity::Fail)
            .collect();
        let failed = !failures.is_empty();
        if opts.json {
            metrics.extend(compile_warning_metrics(&compile_warnings));
            return Ok((serde_json::to_string_pretty(&metrics)?, failed));
        }
        let mut warn_lines = Vec::with_capacity(warnings.len() + 1);
        if !compile_warnings.is_empty() {
            // Already on stderr from compilation; repeated here for the report.
            warn_lines.push(render_diagnostics(&compile_warnings));
        }
        for w in &warnings {
            let line = format_static_check_warning(w);
            eprintln!("{line}");
            warn_lines.push(line);
        }
        if failed {
            let mut err_lines = Vec::with_capacity(warn_lines.len() + failures.len());
            err_lines.extend(warn_lines);
            for f in &failures {
                let line = format!(
                    "error[check:{}]: target `{}` failed static check (value={:.3}, threshold={:?})",
                    f.gate_id, f.target, f.value, f.threshold
                );
                eprintln!("{line}");
                err_lines.push(line);
            }
            return Ok((err_lines.join("\n"), true));
        }
        let total_voicings: usize = ws.parts.values().map(|p| p.events.len()).sum();
        let total_checks = ws.topology.gates.len() + ws.check_assertions.len();
        let summary = format!(
            "ok: {} ({} file{}, {} sections, {} parts, {} voicings, {} patches, {} tracks, {} checks)",
            ws.topology.piece_name,
            ws.loaded_files.len(),
            if ws.loaded_files.len() == 1 { "" } else { "s" },
            ws.topology.spine.sections.len(),
            ws.parts.len(),
            total_voicings,
            ws.patches.len(),
            ws.topology.tracks.len(),
            total_checks,
        );
        if warn_lines.is_empty() {
            return Ok((summary, false));
        }
        warn_lines.push(summary);
        return Ok((warn_lines.join("\n"), false));
    }

    // Audio mode: render master + stems through exact RenderHorizon graph and run acoustic checks
    let mut topo = topo;
    let (mut prepared, schedule) =
        prepare_graph_with_schedule(&ws, &mut topo, DEFAULT_SAMPLE_RATE, true, false, false)?;
    prepared.executor.reserve_gestures(&schedule);

    let resolved_section: Option<&str> = match opts.section {
        Some(raw) => Some(resolve_section_id(&topo.spine, raw)?),
        None => None,
    };

    // Buses named by an acoustic rule are captured and measured under their bus
    // ids. Section renders do not capture buses yet; such rules then fail as
    // `target.unresolved` (not rendered).
    let bus_nodes: Vec<(String, NodeId)> = topo
        .buses
        .iter()
        .filter(|b| {
            b.bus_id != "master"
                && topo
                    .gates
                    .iter()
                    .any(|g| g.target == b.bus_id && g.rules.iter().any(|r| !r.is_static()))
        })
        .map(|b| {
            let node_id = b.insert_nodes.last().copied().unwrap_or(b.node_id);
            (b.bus_id.clone(), node_id)
        })
        .collect();
    let mut bus_captures: BTreeMap<NodeId, StereoBuffer> = bus_nodes
        .iter()
        .map(|(_, node_id)| (*node_id, (Vec::new(), Vec::new())))
        .collect();
    let mut stems = BTreeMap::new();
    let (master_l, master_r) = render_with_stem_cache_and_nodes(
        &mut prepared,
        &topo,
        &schedule,
        resolved_section,
        false,
        false,
        Some(&mut stems),
        (!bus_nodes.is_empty()).then_some(&mut bus_captures),
    )?;
    drop(prepared);
    for (bus_id, node_id) in &bus_nodes {
        if let Some(buf) = bus_captures.remove(node_id).filter(|(l, _)| !l.is_empty()) {
            stems.insert(bus_id.clone(), buf);
        }
    }

    metrics.extend(evaluate_acoustic_checks(&AcousticCheckInput {
        topology: &topo,
        section: resolved_section,
        sample_rate: DEFAULT_SAMPLE_RATE,
        master: (&master_l, &master_r),
        stems: &stems,
        references: &BTreeMap::new(),
    }));

    // Always append core master acoustic telemetry rows so engineers have full visibility
    let meas = AudioMeasurements::new(&master_l, &master_r, DEFAULT_SAMPLE_RATE);
    let info_row = |gate_id: &str, value: f64| GateMetric {
        gate_id: gate_id.to_owned(),
        target: "master".to_owned(),
        section: resolved_section.map(str::to_owned),
        value,
        baseline_delta: None,
        threshold: None,
        severity: GateSeverity::Info,
        location: None,
        detail: None,
    };
    for (gid, val) in [
        ("telemetry.lufs", meas.integrated_lufs),
        ("telemetry.lra", meas.lra_lu),
        ("telemetry.true_peak_dbtp", meas.true_peak_dbtp),
        ("telemetry.crest_db", meas.crest_db),
        (
            "telemetry.ltas_2k_4k_db",
            meas.ltas_band_db(2_000.0, 4_000.0),
        ),
        (
            "telemetry.ltas_4k_8k_db",
            meas.ltas_band_db(4_000.0, 8_000.0),
        ),
        (
            "telemetry.ltas_8k_16k_db",
            meas.ltas_band_db(8_000.0, 16_000.0),
        ),
        ("telemetry.mid_side_db", meas.mid_side_db),
        ("telemetry.sub_150hz_corr", meas.sub_mono_correlation(150.0)),
    ] {
        if !metrics
            .iter()
            .any(|m| m.target == "master" && m.gate_id == gid)
        {
            metrics.push(info_row(gid, val));
        }
    }

    // Clamp non-finite telemetry/check values (e.g. +inf Mid/Side on dual-mono mixes)
    // so JSON baselines serialize as finite numbers rather than `null`.
    for m in &mut metrics {
        m.value = sanitize_json_f64(m.value);
        m.threshold = m.threshold.map(sanitize_json_f64);
    }

    if let Some(bp) = opts.baseline {
        let raw = std::fs::read_to_string(bp)
            .with_context(|| format!("failed reading baseline `{}`", bp.display()))?;
        let prev: Vec<GateMetric> = serde_json::from_str(&raw)?;
        attach_baseline_deltas(&mut metrics, &prev);
        for m in &mut metrics {
            m.baseline_delta = m.baseline_delta.map(sanitize_json_f64);
        }
    }

    if let Some(sp) = opts.save_baseline {
        if let Some(parent) = sp.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(sp, serde_json::to_string_pretty(&metrics)?)?;
    }

    let failed = metrics.iter().any(|m| m.severity == GateSeverity::Fail);
    if opts.json {
        metrics.extend(compile_warning_metrics(&compile_warnings));
        return Ok((serde_json::to_string_pretty(&metrics)?, failed));
    }

    let mut table = String::new();
    table.push_str(&format!(
        "check report: {} (section: {})\n",
        topo.piece_name,
        resolved_section.unwrap_or("full")
    ));
    table.push_str("| Status | Target | Check | Value | Delta | Threshold |\n");
    table.push_str("| --- | --- | --- | --- | --- | --- |\n");
    for m in &metrics {
        let badge = match m.severity {
            GateSeverity::Pass => "PASS",
            GateSeverity::Info => "INFO",
            GateSeverity::Warn => "WARN",
            GateSeverity::Fail => "FAIL",
        };
        let delta_str = m
            .baseline_delta
            .map_or_else(|| "-".to_owned(), |d| format!("{d:+.2}"));
        let thresh_str = m
            .threshold
            .map_or_else(|| "-".to_owned(), |t| format!("{t:.2}"));
        table.push_str(&format!(
            "| {badge:<4} | {} | {} | {:.2} | {delta_str} | {thresh_str} |\n",
            m.target, m.gate_id, m.value
        ));
    }
    Ok((table.trim_end().to_owned(), failed))
}

fn append_monophonic_static_checks(
    decls: &[muz_types::GateDecl],
    tracks: &[muz_types::TrackBinding],
    parts: &BTreeMap<String, muz_score::PartScore>,
    metrics: &mut Vec<GateMetric>,
) {
    for decl in decls {
        let part = parts.get(&decl.target).or_else(|| {
            tracks
                .iter()
                .find(|t| t.track_id == decl.target)
                .and_then(|t| t.part_id.as_deref())
                .and_then(|pid| parts.get(pid))
        });
        let Some(part) = part else {
            continue;
        };
        for rule in &decl.rules {
            let GateRule::Monophonic { max_overlap_ticks } = *rule else {
                continue;
            };
            if metrics
                .iter()
                .any(|m| m.target == decl.target && m.gate_id == "monophonic")
            {
                continue;
            }
            let mut intervals: Vec<(i64, i64)> = Vec::new();
            for ev in &part.events {
                let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
                let end = at.0.saturating_add(dur.0);
                for _ in tones {
                    intervals.push((at.0, end));
                }
            }
            intervals.sort_unstable();
            let mut max_overlap: u64 = 0;
            let mut active_end: Option<i64> = None;
            for (start, end) in intervals {
                if let Some(prev_end) = active_end {
                    if prev_end > start {
                        let overlap = (prev_end - start) as u64;
                        max_overlap = max_overlap.max(overlap);
                    }
                    active_end = Some(prev_end.max(end));
                } else {
                    active_end = Some(end);
                }
            }
            let severity = if max_overlap > max_overlap_ticks {
                GateSeverity::Fail
            } else {
                GateSeverity::Pass
            };
            metrics.push(GateMetric {
                gate_id: "monophonic".to_owned(),
                target: decl.target.clone(),
                section: None,
                value: max_overlap as f64,
                baseline_delta: None,
                threshold: Some(max_overlap_ticks as f64),
                severity,
                location: None,
                detail: None,
            });
        }
    }
}

const DEFAULT_SAMPLE_RATE: u32 = 48_000;

const RENDER_TAIL_SECONDS: f64 = 4.5;
const TAIL_SILENCE_SECONDS: f64 = 0.5;
const TAIL_SILENCE_PEAK: f32 = 0.000_031_622_777; // -90 dBFS

fn song_end_frame(topo: &SessionTopology, sample_rate: u32) -> u64 {
    let end_tick = topo
        .spine
        .sections
        .last()
        .map_or(muz_types::ScoreTick::ZERO, |s| s.span.end);
    (topo.spine.ticks_to_seconds(end_tick).0 * f64::from(sample_rate)).ceil() as u64
}

fn explicit_tail_seconds(topo: &SessionTopology) -> Option<f64> {
    topo.spine.tail_s.filter(|t| t.is_finite() && *t >= 0.0)
}

fn total_piece_frames(topo: &SessionTopology, sample_rate: u32) -> u64 {
    let tail_s = explicit_tail_seconds(topo).unwrap_or(RENDER_TAIL_SECONDS);
    song_end_frame(topo, sample_rate)
        .saturating_add((tail_s * f64::from(sample_rate)).round() as u64)
        .max(256)
}

fn render_full_piece(
    executor: &mut GraphExecutor,
    topo: &SessionTopology,
    schedule: &GestureSchedule,
    stems: Option<&mut BTreeMap<String, StereoBuffer>>,
) -> StereoBuffer {
    render_full_piece_capturing(executor, topo, schedule, stems, None)
}

fn render_full_piece_capturing(
    executor: &mut GraphExecutor,
    topo: &SessionTopology,
    schedule: &GestureSchedule,
    mut stems: Option<&mut BTreeMap<String, StereoBuffer>>,
    mut node_captures: Option<&mut BTreeMap<NodeId, StereoBuffer>>,
) -> StereoBuffer {
    let rate = DEFAULT_SAMPLE_RATE;
    let end = song_end_frame(topo, rate);
    let explicit_tail = explicit_tail_seconds(topo);
    let limit = total_piece_frames(topo, rate);
    // Keep processing through the last scheduled release or controller gesture.
    let quiet_start = schedule
        .last_event_frame()
        .map_or(end, |last| end.max(last.saturating_add(1)));
    let quiet_frames = (TAIL_SILENCE_SECONDS * f64::from(rate)) as usize;
    let mut emit = |id, t: muz_types::TransportSlice, out: &mut Vec<_>| {
        schedule.events_for_block(id, t.start_frame, t.frames, out)
    };
    let (mut left, mut right) = if stems.is_some() || node_captures.is_some() {
        executor.render_with_events_and_nodes(
            &schedule.tempo,
            rate,
            0,
            end as usize,
            &mut emit,
            stems.as_deref_mut(),
            node_captures.as_deref_mut(),
        )
    } else {
        executor.render_scheduled(schedule, rate, 0, end as usize)
    };
    let mut position = end;
    let mut quiet = 0;
    while position < limit {
        let frames = (limit - position).min(4096) as usize;
        let (tail_l, tail_r) = executor.render_with_events_and_nodes(
            &schedule.tempo,
            rate,
            position,
            frames,
            &mut emit,
            stems.as_deref_mut(),
            node_captures.as_deref_mut(),
        );
        let mut keep = frames;
        if explicit_tail.is_none() {
            for i in 0..frames {
                let frame = position as usize + i;
                if (frame as u64) < quiet_start {
                    continue;
                }
                let below_floor =
                    |l: f32, r: f32| l.abs() < TAIL_SILENCE_PEAK && r.abs() < TAIL_SILENCE_PEAK;
                let quiet_stems = stems.as_ref().is_none_or(|stems| {
                    stems.values().all(|(l, r)| below_floor(l[frame], r[frame]))
                });
                let quiet_nodes = node_captures
                    .as_ref()
                    .is_none_or(|caps| caps.values().all(|(l, r)| below_floor(l[frame], r[frame])));
                quiet = if quiet_stems && quiet_nodes && below_floor(tail_l[i], tail_r[i]) {
                    quiet + 1
                } else {
                    0
                };
                if quiet >= quiet_frames {
                    keep = i + 1;
                    break;
                }
            }
        }
        left.extend_from_slice(&tail_l[..keep]);
        right.extend_from_slice(&tail_r[..keep]);
        if explicit_tail.is_none() && (keep < frames || quiet >= quiet_frames) {
            break;
        }
        position += frames as u64;
    }
    if let Some(stems) = stems {
        for (l, r) in stems.values_mut() {
            l.truncate(left.len());
            r.truncate(right.len());
        }
    }
    if let Some(captures) = node_captures {
        for (l, r) in captures.values_mut() {
            l.truncate(left.len());
            r.truncate(right.len());
        }
    }
    (left, right)
}

fn ensure_renderable_topology(ws: &CompiledWorkspace) -> SessionTopology {
    let mut topo = ws.topology.clone();
    if topo.tracks.is_empty() && !ws.parts.is_empty() {
        let specs = builtin_device_specs();
        let find_spec = |type_id: &str, cat: DeviceCategory| -> DeviceSpec {
            specs
                .iter()
                .find(|s| s.type_id == type_id)
                .cloned()
                .unwrap_or(DeviceSpec {
                    type_id: type_id.to_owned(),
                    category: cat,
                    audio_in_channels: if cat == DeviceCategory::Instrument {
                        0
                    } else {
                        2
                    },
                    audio_out_channels: 2,
                    sidechain_in_channels: 0,
                    params: Vec::new(),
                    supports_exact_checkpoint: true,
                })
        };

        let mut next_id = topo
            .devices
            .iter()
            .map(|d| d.node_id.0)
            .max()
            .unwrap_or(0)
            .saturating_add(1);

        let master_node = if let Some(b) = topo.buses.iter().find(|b| b.bus_id == "master") {
            b.node_id
        } else {
            let id = NodeId(next_id);
            next_id += 1;
            topo.devices.push(DeviceInstanceSpec {
                node_id: id,
                path: "master".to_owned(),
                spec: find_spec("bus.stereo", DeviceCategory::BusFx),
                param_values: Vec::new(),
                voice_mode: VoiceMode::Poly,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            });
            topo.buses.push(BusBinding {
                bus_id: "master".to_owned(),
                node_id: id,
                insert_nodes: Vec::new(),
                output_bus: None,
                gain_db: 0.0,
                pan: 0.0,
            });
            id
        };

        for part_id in ws.parts.keys() {
            let inst_id = NodeId(next_id);
            next_id += 1;
            let is_drum = part_id.contains("drum");
            let type_id = if is_drum {
                "synth.drums"
            } else {
                "synth.studio"
            };
            let vm = ws
                .part_voice_modes
                .get(part_id)
                .cloned()
                .unwrap_or(VoiceMode::Poly);
            topo.devices.push(DeviceInstanceSpec {
                node_id: inst_id,
                path: format!("{part_id}.inst"),
                spec: find_spec(type_id, DeviceCategory::Instrument),
                param_values: Vec::new(),
                voice_mode: vm,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            });
            topo.edges.push(AudioEdge {
                from: inst_id,
                to: master_node,
                gain_db: -3.0,
                is_sidechain: false,
            });
            topo.tracks.push(TrackBinding {
                track_id: part_id.clone(),
                part_id: Some(part_id.clone()),
                instrument_node: Some(inst_id),
                insert_nodes: Vec::new(),
                output_bus: "master".to_owned(),
                send_gain_db: -3.0,
                pan: 0.0,
                mute: false,
                solo: false,
                extra_sends: Vec::new(),
            });
        }
    }
    apply_extra_sends_and_bus_pan(&mut topo);
    topo
}

fn apply_extra_sends_and_bus_pan(topo: &mut SessionTopology) {
    // Route any TrackBinding::extra_sends edges not already present in topology.edges.
    let bus_nodes: BTreeMap<String, NodeId> = topo
        .buses
        .iter()
        .map(|b| (b.bus_id.clone(), b.node_id))
        .collect();
    for tr in &topo.tracks {
        let Some(from_node) = tr.insert_nodes.last().copied().or(tr.instrument_node) else {
            continue;
        };
        for send in &tr.extra_sends {
            let Some(&target_bus_node) = bus_nodes.get(&send.bus_id) else {
                continue;
            };
            let send_dev_path = format!("{}.send.{}", tr.track_id, send.bus_id);
            let already_present = topo
                .edges
                .iter()
                .any(|e| !e.is_sidechain && e.from == from_node && e.to == target_bus_node)
                || topo.devices.iter().any(|d| d.path == send_dev_path);
            if !already_present {
                let effective_gain_db = if send.pre_fader {
                    send.gain_db
                } else {
                    send.gain_db + tr.send_gain_db
                };
                topo.edges.push(AudioEdge {
                    from: from_node,
                    to: target_bus_node,
                    gain_db: effective_gain_db,
                    is_sidechain: false,
                });
            }
        }
    }

    // Apply BusBinding::pan cleanly to each stereo bus output fader's ParamIdx(1) (`pan`).
    for bus in &topo.buses {
        let pan_node = bus.insert_nodes.last().copied().unwrap_or(bus.node_id);
        if bus.pan.is_finite()
            && bus.pan.abs() > 1e-6
            && let Some(dev) = topo.devices.iter_mut().find(|d| d.node_id == pan_node)
            && dev.spec.type_id == "bus.stereo"
        {
            let clamped = bus.pan.clamp(-1.0, 1.0);
            if let Some((_, val)) = dev
                .param_values
                .iter_mut()
                .find(|(idx, _)| *idx == ParamIdx(1))
            {
                *val = clamped;
            } else {
                dev.param_values.push((ParamIdx(1), clamped));
            }
        }
    }
}

struct HostedPluginSession {
    host: MainThreadHost,
    handles: Vec<PluginHandle>,
}

impl Drop for HostedPluginSession {
    fn drop(&mut self) {
        for handle in self.handles.drain(..) {
            let _ = self.host.unload(handle);
        }
    }
}

struct PreparedGraph {
    // Drop order matters: executor owns HostedPluginKernel processors and MUST drop
    // before `_plugin_session` deactivates & destroys main-thread plugin controllers.
    executor: GraphExecutor,
    _plugin_session: HostedPluginSession,
    audition: Option<muz_graph::AuditionCache>,
    plugin_labels: BTreeMap<NodeId, String>,
}

fn is_external_plugin_device(dev: &DeviceInstanceSpec) -> bool {
    dev.plugin_bundle_id
        .as_deref()
        .is_some_and(|s| !s.is_empty())
        || dev.spec.category == DeviceCategory::ExternalPlugin
        || dev.spec.type_id.starts_with("plugin.")
        || dev.spec.type_id == "plugin"
}

fn plugin_reference_label(dev: &DeviceInstanceSpec) -> &str {
    dev.plugin_bundle_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| dev.asset_path.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or(&dev.spec.type_id)
}

fn format_vocal_fallback_warning(
    part_id: &str,
    resolution: &VocalBackendResolution,
    output: &VocalRenderOutput,
    has_lyrics: bool,
) -> Option<String> {
    resolution
        .builtin_fallback_reason(output, has_lyrics)
        .map(|reason| match reason {
            VocalFallbackReason::UnconfiguredBackend { checked_config } => {
                let checked = checked_config
                    .as_deref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "~/.config/mz/vocals.json".to_owned());
                format!(
                    "warning[vocal]: part `{part_id}` fell back to built-in formant synth because no external vocal backend is configured (checked `{checked}`); lyrics will not be intelligible — set $MZ_VOCAL_BACKEND or configure ~/.config/mz/vocals.json (or set MZ_VOCAL_BACKEND=builtin to select builtin explicitly)"
                )
            }
            VocalFallbackReason::ExplicitBuiltin => {
                format!(
                    "warning[vocal]: part `{part_id}` rendered with built-in formant synth (explicit builtin backend)"
                )
            }
        })
}

fn emit_vocal_fallback_warning(
    part_id: &str,
    resolution: &VocalBackendResolution,
    output: &VocalRenderOutput,
    has_lyrics: bool,
) {
    if let Some(msg) = format_vocal_fallback_warning(part_id, resolution, output, has_lyrics) {
        eprintln!("{msg}");
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_FORCE_BUILTIN_VOCAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[allow(clippy::too_many_arguments)]
fn synthesize_vocal_requests_for_part(
    part_id: &str,
    piece_root: Option<&Path>,
    requests: &[VocalSynthRequest],
    has_lyrics: bool,
    fresh: bool,
    sample_rate: u32,
    total_frames: u64,
    fallback_to_builtin_on_err: bool,
) -> Result<VocalRenderOutput> {
    #[cfg(test)]
    let force_builtin = TEST_FORCE_BUILTIN_VOCAL.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let force_builtin = false;

    let mut outputs = Vec::with_capacity(requests.len());
    let mut last_resolution: Option<VocalBackendResolution> = None;
    let mut fell_back_on_error = false;
    for req in requests {
        if force_builtin {
            let out = synthesize_vocals_builtin(req, None, fresh)
                .map_err(|e| anyhow::anyhow!("built-in vocal synthesis failed: {e}"))?;
            outputs.push(out);
            continue;
        }
        match synthesize_vocals_resolved_for_piece(req, piece_root, None, fresh) {
            Ok((out, res)) => {
                last_resolution = Some(res);
                outputs.push(out);
            }
            Err(err) if fallback_to_builtin_on_err && err.is_backend_failure() => {
                if !fell_back_on_error {
                    eprintln!(
                        "warning[vocal]: external vocal backend failed for `{part_id}` ({err}); falling back to built-in formant synth"
                    );
                    fell_back_on_error = true;
                }
                let out = synthesize_vocals_builtin(req, None, fresh)
                    .map_err(|e| anyhow::anyhow!("built-in vocal fallback failed: {e}"))?;
                outputs.push(out);
            }
            Err(err) => return Err(anyhow::anyhow!("vocal synthesis failed: {err}")),
        }
    }
    let mixed = mix_vocal_renders(outputs, sample_rate, total_frames);
    if !fell_back_on_error && let Some(res) = last_resolution.as_ref() {
        emit_vocal_fallback_warning(part_id, res, &mixed, has_lyrics);
    }
    Ok(mixed)
}

fn combine_digest(a: u64, b: u64) -> u64 {
    let mut h = a ^ 0x9e37_79b9_7f4a_7c15;
    h ^= b.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 30)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[allow(dead_code)]
fn render_gestures(
    ws: &CompiledWorkspace,
    topo: &SessionTopology,
) -> Result<(
    GestureSchedule,
    BTreeMap<NodeId, (Vec<PerformedTone>, Vec<(u16, bool)>)>,
)> {
    let mut schedule = GestureSchedule::new(&topo.automations, &topo.spine, DEFAULT_SAMPLE_RATE);
    let mut lowered = BTreeMap::new();
    for tr in topo.tracks.iter().filter(|tr| !tr.mute) {
        if let (Some(part_id), Some(node)) = (&tr.part_id, tr.instrument_node)
            && let Some(part) = ws.parts.get(part_id)
        {
            let performed =
                lower_part_performed(part, ws.part_performance.get(part_id), &topo.spine)
                    .map_err(|e| anyhow::anyhow!("lowering part `{part_id}` failed: {e}"))?;
            schedule.add_part(node, &performed);
            lowered.insert(node, (performed.tones, performed.allocations));
        }
    }
    Ok((schedule, lowered))
}

fn prepare_graph_with_schedule(
    ws: &CompiledWorkspace,
    topo: &mut SessionTopology,
    sample_rate: u32,
    offline_render: bool,
    fresh_vocals: bool,
    attach_audition: bool,
) -> Result<(PreparedGraph, GestureSchedule)> {
    let mut performed_by_inst = BTreeMap::new();
    let mut lowered_by_inst = BTreeMap::new();
    for tr in topo.tracks.iter().filter(|tr| !tr.mute) {
        if let (Some(part_id), Some(node)) = (&tr.part_id, tr.instrument_node)
            && let Some(part) = ws.parts.get(part_id)
        {
            let performed =
                lower_part_performed(part, ws.part_performance.get(part_id), &topo.spine)
                    .map_err(|e| anyhow::anyhow!("lowering part `{part_id}` failed: {e}"))?;
            lowered_by_inst.insert(
                node,
                (performed.tones.clone(), performed.allocations.clone()),
            );
            performed_by_inst.insert(node, performed);
        }
    }

    let instrument_nodes: BTreeSet<NodeId> = topo
        .tracks
        .iter()
        .filter_map(|t| t.instrument_node)
        .collect();
    let track_by_inst: BTreeMap<NodeId, &TrackBinding> = topo
        .tracks
        .iter()
        .filter_map(|t| t.instrument_node.map(|n| (n, t)))
        .collect();
    let vocal_total_frames = vocal_piece_frames(topo, CANONICAL_VOCAL_SAMPLE_RATE);

    let mut plugin_session = HostedPluginSession {
        host: MainThreadHost::new(),
        handles: Vec::new(),
    };
    let mut loaded_handles: BTreeMap<NodeId, PluginHandle> = BTreeMap::new();
    let mut plugin_labels: BTreeMap<NodeId, String> = BTreeMap::new();
    let mut resolved_devs: BTreeMap<NodeId, DeviceInstanceSpec> = BTreeMap::new();

    // Pass 1: Load external plugins so their real parameter tables exist before
    // resolving `ExternalPlugin` automation targets and building `GestureSchedule`.
    for dev in &topo.devices {
        let resolved_dev = muz_score::resolve_device_paths(dev, &ws.root_dir);
        if is_external_plugin_device(&resolved_dev) {
            plugin_labels.insert(
                dev.node_id,
                plugin_reference_label(&resolved_dev).to_owned(),
            );
            match plugin_session.host.load_device(&resolved_dev) {
                Ok(handle) => {
                    loaded_handles.insert(dev.node_id, handle);
                    plugin_session.handles.push(handle);
                }
                Err(err) => {
                    let is_inst =
                        instrument_nodes.contains(&dev.node_id) || dev.spec.audio_in_channels == 0;
                    eprintln!(
                        "warning[plugin]: external plugin `{}` on node `{}` unavailable ({err}); falling back to {}",
                        plugin_reference_label(dev),
                        dev.path,
                        if is_inst {
                            "builtin synth"
                        } else {
                            "unity passthrough"
                        }
                    );
                }
            }
        }
        resolved_devs.insert(dev.node_id, resolved_dev);
    }

    for warn in resolve_external_automations(
        &mut plugin_session.host,
        &loaded_handles,
        &mut topo.automations,
    ) {
        eprintln!("warning[plugin]: {warn}");
    }

    // Build `GestureSchedule` using the resolved external plugin automation parameter indices.
    let mut schedule = GestureSchedule::new(&topo.automations, &topo.spine, sample_rate);
    for (&node, performed) in &performed_by_inst {
        schedule.add_part(node, performed);
    }

    // Compute per-node source digests (scheduled events + external plugin binary/state/params).
    let mut source_digests: BTreeMap<NodeId, u64> = BTreeMap::new();
    for dev in &topo.devices {
        let mut digest = schedule.node_event_digest(dev.node_id);
        if let Some(resolved_dev) = resolved_devs.get(&dev.node_id)
            && is_external_plugin_device(resolved_dev)
        {
            digest = combine_digest(
                digest,
                plugin_input_fingerprint(resolved_dev, sample_rate, offline_render),
            );
        }
        source_digests.insert(dev.node_id, digest);
    }

    // Pass 2: Activate loaded external plugins (fresh activation per render) & instantiate natives.
    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    for dev in &topo.devices {
        let resolved_dev = resolved_devs
            .get(&dev.node_id)
            .cloned()
            .unwrap_or_else(|| muz_score::resolve_device_paths(dev, &ws.root_dir));
        if is_external_plugin_device(&resolved_dev) {
            let is_inst =
                instrument_nodes.contains(&dev.node_id) || dev.spec.audio_in_channels == 0;
            if let Some(&handle) = loaded_handles.get(&dev.node_id) {
                let cfg = ActivationConfig {
                    sample_rate,
                    max_block_frames: 256,
                    offline: offline_render,
                };
                match plugin_session
                    .host
                    .activate_in_mode(handle, cfg, dev.node_id, 0)
                {
                    Ok(mut hosted) => {
                        if matches!(std::env::var("MZ_PROFILE").as_deref(), Ok("1" | "full")) {
                            let mode = plugin_session.host.render_mode(handle)?;
                            eprintln!(
                                "node={} requested_offline={} accepted_mode={mode:?}",
                                dev.node_id.0, cfg.offline
                            );
                        }
                        hosted.set_meter_map(&topo.spine);
                        kernels.insert(dev.node_id, Box::new(hosted));
                        continue;
                    }
                    Err(err) => {
                        eprintln!(
                            "warning[plugin]: failed activating external plugin `{}` on node `{}` ({err}); falling back to {}",
                            plugin_reference_label(dev),
                            dev.path,
                            if is_inst {
                                "builtin synth"
                            } else {
                                "unity passthrough"
                            }
                        );
                    }
                }
            }
            let mut fallback: Box<dyn AudioKernel> = if is_inst {
                Box::new(StudioSynthKernel::new(dev.node_id, sample_rate))
            } else {
                Box::new(GainKernel::new(dev.node_id, 1.0))
            };
            fallback.reset(sample_rate);
            kernels.insert(dev.node_id, fallback);
            continue;
        }

        if (dev.spec.type_id == "vocal.synth" || dev.spec.category == DeviceCategory::VocalSynth)
            && let Some(tr) = track_by_inst.get(&dev.node_id)
            && let Some(part_id) = tr.part_id.as_deref()
            && let Some((tones, _)) = lowered_by_inst.get(&dev.node_id)
            && !tones.is_empty()
        {
            let has_lyrics = tones.iter().any(|t| !t.lyric.trim().is_empty())
                || ws
                    .parts
                    .get(part_id)
                    .is_some_and(|p| !p.syllables.is_empty());
            match build_vocal_synth_requests(
                ws,
                part_id,
                Some(dev),
                tones,
                CANONICAL_VOCAL_SAMPLE_RATE,
                vocal_total_frames,
            )
            .and_then(|reqs| {
                synthesize_vocal_requests_for_part(
                    part_id,
                    Some(&ws.root_dir),
                    &reqs,
                    has_lyrics,
                    fresh_vocals,
                    CANONICAL_VOCAL_SAMPLE_RATE,
                    vocal_total_frames,
                    muz_plugins::vocal_runner::VocalFallbackPolicy::from_env().allows_builtin(),
                )
            })
            .and_then(|out| {
                VocalAudioBuffer::from_render_resampled(out, sample_rate)
                    .map_err(|e| anyhow::anyhow!("vocal buffer failed: {e}"))
            }) {
                Ok(buf) => {
                    let mut vk = Box::new(VocalPlaybackKernel::new(dev.node_id, Arc::new(buf)));
                    vk.reset(sample_rate);
                    // Plugin stems and checkpoints downstream must change with the audio.
                    let source = source_digests.entry(dev.node_id).or_default();
                    *source = combine_digest(*source, vk.content_id());
                    kernels.insert(dev.node_id, vk);
                    continue;
                }
                // A failed vocal render fails the render; the built-in voice
                // stands in only under MZ_VOCAL_ALLOW_FALLBACK, handled above.
                Err(err) => {
                    return Err(err.context(format!("vocal synthesis failed for `{part_id}`")));
                }
            }
        }

        let mut k = instantiate_kernel(&resolved_dev, sample_rate)?;
        k.reset(sample_rate);
        kernels.insert(dev.node_id, k);
    }

    let audition = attach_audition.then(|| {
        muz_graph::AuditionCache::attach(
            topo,
            &mut kernels,
            &schedule,
            song_end_frame(topo, sample_rate) as usize,
        )
    });
    let executor = GraphExecutor::with_source_digests(topo, kernels, &source_digests)
        .map_err(|e| anyhow::anyhow!("graph compilation failed: {e:?}"))?;
    Ok((
        PreparedGraph {
            executor,
            _plugin_session: plugin_session,
            audition,
            plugin_labels,
        },
        schedule,
    ))
}

#[allow(dead_code)]
fn prepare_graph(
    ws: &CompiledWorkspace,
    topo: &SessionTopology,
    lowered_by_inst: &BTreeMap<NodeId, (Vec<PerformedTone>, Vec<(u16, bool)>)>,
    sample_rate: u32,
    offline_render: bool,
    fresh_vocals: bool,
    audition: Option<&GestureSchedule>,
) -> Result<PreparedGraph> {
    let mut topo_owned = topo.clone();
    let _ = lowered_by_inst;
    let (prepared, _schedule) = prepare_graph_with_schedule(
        ws,
        &mut topo_owned,
        sample_rate,
        offline_render,
        fresh_vocals,
        audition.is_some(),
    )?;
    Ok(prepared)
}

fn render_with_stem_cache(
    prepared: &mut PreparedGraph,
    topo: &SessionTopology,
    schedule: &GestureSchedule,
    section: Option<&str>,
    fresh: bool,
    preview: bool,
    stems: Option<&mut BTreeMap<String, StereoBuffer>>,
) -> Result<StereoBuffer> {
    render_with_stem_cache_and_nodes(
        prepared, topo, schedule, section, fresh, preview, stems, None,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_with_stem_cache_and_nodes(
    prepared: &mut PreparedGraph,
    topo: &SessionTopology,
    schedule: &GestureSchedule,
    section: Option<&str>,
    fresh: bool,
    preview: bool,
    mut stems: Option<&mut BTreeMap<String, StereoBuffer>>,
    mut extra_captures: Option<&mut BTreeMap<NodeId, StereoBuffer>>,
) -> Result<StereoBuffer> {
    let stem_cache = StemCache::open_default(DEFAULT_STEM_CACHE_BYTES).ok();
    let full_frames = total_piece_frames(topo, DEFAULT_SAMPLE_RATE) as usize;
    let opaque_nodes = prepared.executor.graph().opaque_stem_nodes();
    let mut missed: Vec<(NodeId, StemKey)> = Vec::new();
    for (node_id, input_digest) in opaque_nodes {
        let plugin_bundle_id = prepared
            .plugin_labels
            .get(&node_id)
            .cloned()
            .unwrap_or_else(|| format!("node-{}", node_id.0));
        let key = StemKey {
            plugin_bundle_id,
            input_digest,
            sample_rate: DEFAULT_SAMPLE_RATE,
            frames: full_frames,
        };
        if !fresh
            && let Some(cache) = &stem_cache
            && let Ok(Some(stem)) = cache.get(&key)
        {
            prepared.executor.set_frozen_stem(node_id, Arc::new(stem));
        } else {
            missed.push((node_id, key));
        }
    }
    // Prune any missed upstream opaque nodes shielded behind a downstream frozen stem so
    // their skipped (zeroed) output buffers are never written into `StemCache`.
    missed.retain(|(id, _)| prepared.executor.is_slot_needed(*id));

    if let Some(sec_id) = section {
        let plan = prepared
            .executor
            .graph()
            .plan_section_render(&topo.spine, sec_id, DEFAULT_SAMPLE_RATE, preview)
            .map_err(|e| anyhow::anyhow!("section `{sec_id}` render planning failed: {e:?}"))?;
        let start_frame = plan.start_frame as usize;
        let end_frame = plan.end_frame as usize;
        let render_frames = end_frame.saturating_sub(start_frame);

        if missed.is_empty() {
            let mut emit = schedule.render_events();
            if plan.render_from_frame < plan.start_frame {
                let pre_frames = (plan.start_frame - plan.render_from_frame) as usize;
                let _ = prepared.executor.render_with_events(
                    &schedule.tempo,
                    DEFAULT_SAMPLE_RATE,
                    plan.render_from_frame,
                    pre_frames,
                    &mut emit,
                    None,
                );
            }
            return Ok(prepared.executor.render_with_events(
                &schedule.tempo,
                DEFAULT_SAMPLE_RATE,
                plan.start_frame,
                render_frames,
                &mut emit,
                stems,
            ));
        }

        // Cold stem cache for an `OpaqueCachedStem` plugin during `--section`:
        // pre-roll from frame 0 through `full_frames` so sequential-syllable / stateful
        // plugins maintain exact alignment, populate `StemCache`, and slice the section.
        let mut captured: BTreeMap<NodeId, StereoBuffer> = missed
            .iter()
            .map(|(id, _)| (*id, (Vec::new(), Vec::new())))
            .collect();
        let mut full_stems = stems.as_ref().map(|_| BTreeMap::new());
        let render_len = full_frames.max(end_frame);
        let mut emit = |id, t: muz_types::TransportSlice, out: &mut Vec<_>| {
            schedule.events_for_block(id, t.start_frame, t.frames, out)
        };
        let (full_l, full_r) = prepared.executor.render_with_events_and_nodes(
            &schedule.tempo,
            DEFAULT_SAMPLE_RATE,
            0,
            render_len,
            &mut emit,
            full_stems.as_mut(),
            Some(&mut captured),
        );
        if let Some(cache) = &stem_cache {
            for (node_id, key) in &missed {
                if let Some((mut l, mut r)) = captured.remove(node_id) {
                    l.resize(key.frames, 0.0);
                    r.resize(key.frames, 0.0);
                    let _ = cache.put(key, &(l, r));
                }
            }
        }
        let slice_channel = |ch: &[f32]| -> Vec<f32> {
            let s = start_frame.min(ch.len());
            let e = end_frame.min(ch.len());
            let mut out = ch[s..e].to_vec();
            out.resize(render_frames, 0.0);
            out
        };
        if let (Some(dst_stems), Some(src_stems)) = (stems.as_deref_mut(), full_stems) {
            for (name, (sl, sr)) in src_stems {
                dst_stems.insert(name, (slice_channel(&sl), slice_channel(&sr)));
            }
        }
        return Ok((slice_channel(&full_l), slice_channel(&full_r)));
    }

    let has_extra = extra_captures.as_ref().is_some_and(|c| !c.is_empty());
    if missed.is_empty() && !has_extra {
        return Ok(render_full_piece(
            &mut prepared.executor,
            topo,
            schedule,
            stems,
        ));
    }

    let mut captured: BTreeMap<NodeId, StereoBuffer> = missed
        .iter()
        .map(|(id, _)| (*id, (Vec::new(), Vec::new())))
        .collect();
    if let Some(extra) = extra_captures.as_ref() {
        for &node_id in extra.keys() {
            captured.entry(node_id).or_default();
        }
    }
    let master = render_full_piece_capturing(
        &mut prepared.executor,
        topo,
        schedule,
        stems,
        Some(&mut captured),
    );
    if let Some(cache) = &stem_cache {
        for (node_id, key) in &missed {
            if let Some((l, r)) = captured.get(node_id) {
                let mut cl = l.clone();
                let mut cr = r.clone();
                cl.resize(key.frames, 0.0);
                cr.resize(key.frames, 0.0);
                let _ = cache.put(key, &(cl, cr));
            }
        }
    }
    if let Some(extra) = extra_captures.as_deref_mut() {
        for (&node_id, dst) in extra.iter_mut() {
            if let Some(buf) = captured.remove(&node_id) {
                *dst = buf;
            }
        }
    }
    Ok(master)
}

pub fn run_render(
    path: &Path,
    out: Option<&Path>,
    section: Option<&str>,
    fresh: bool,
    preview: bool,
) -> Result<String> {
    run_render_with_tail(path, out, section, fresh, preview, None)
}

pub fn run_render_with_tail(
    path: &Path,
    out: Option<&Path>,
    section: Option<&str>,
    fresh: bool,
    preview: bool,
    tail_override_s: Option<f64>,
) -> Result<String> {
    let ws = compile_or_report(path)?;
    let mut topo = ensure_renderable_topology(&ws);
    if let Some(t) = tail_override_s.filter(|t| t.is_finite() && *t >= 0.0) {
        topo.spine.tail_s = Some(t);
    }
    let out_path = out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(format!("{}.wav", topo.piece_name)));
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    if let Ok(mode) = std::env::var("MZ_PROFILE")
        && matches!(mode.as_str(), "1" | "full" | "audition")
    {
        let mut live_topo = topo.clone();
        let (mut live, live_schedule) = prepare_graph_with_schedule(
            &ws,
            &mut live_topo,
            DEFAULT_SAMPLE_RATE,
            false,
            fresh,
            mode == "audition",
        )?;
        live.executor.reserve_gestures(&live_schedule);
        render_profile::measure(
            &mut live.executor,
            &live_topo,
            &live_schedule,
            mode != "1",
            mode == "audition",
            live.audition.as_ref(),
        );
    }
    let (mut prepared, schedule) =
        prepare_graph_with_schedule(&ws, &mut topo, DEFAULT_SAMPLE_RATE, true, fresh, false)?;
    prepared.executor.reserve_gestures(&schedule);
    if std::env::var("MZ_PROFILE").as_deref() == Ok("offline") {
        prepared.executor.set_node_profiling(true);
    }

    let resolved_sec = match section {
        Some(raw) => Some(resolve_section_id(&topo.spine, raw)?),
        None => None,
    };
    let (left, right) = render_with_stem_cache(
        &mut prepared,
        &topo,
        &schedule,
        resolved_sec,
        fresh,
        preview,
        None,
    )?;
    if std::env::var("MZ_PROFILE").as_deref() == Ok("offline") {
        render_profile::offline(&prepared.executor, &topo);
    }
    drop(prepared);

    write_wav_stereo(&out_path, DEFAULT_SAMPLE_RATE, &left, &right)
        .with_context(|| format!("failed writing WAV `{}`", out_path.display()))?;

    let peak = left
        .iter()
        .chain(right.iter())
        .fold(0.0_f32, |acc, &s| acc.max(s.abs()));
    Ok(format!(
        "rendered `{}` -> {} ({} frames @ {}Hz, {:.2}s, peak {:.4})",
        topo.piece_name,
        out_path.display(),
        left.len(),
        DEFAULT_SAMPLE_RATE,
        left.len() as f64 / DEFAULT_SAMPLE_RATE as f64,
        peak
    ))
}

pub fn run_stems(path: &Path, out_dir: Option<&Path>) -> Result<String> {
    run_stems_with_buses(path, out_dir, false)
}

pub fn run_stems_with_buses(
    path: &Path,
    out_dir: Option<&Path>,
    include_buses: bool,
) -> Result<String> {
    let ws = compile_or_report(path)?;
    let mut topo = ensure_renderable_topology(&ws);
    let stems_dir = out_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ws.root_dir.join("stems"));
    std::fs::create_dir_all(&stems_dir)?;

    let (mut prepared, schedule) =
        prepare_graph_with_schedule(&ws, &mut topo, DEFAULT_SAMPLE_RATE, true, false, false)?;
    prepared.executor.reserve_gestures(&schedule);
    let mut stems = BTreeMap::new();
    let bus_nodes: Vec<(String, NodeId)> = if include_buses {
        topo.buses
            .iter()
            .map(|b| {
                let node_id = b.insert_nodes.last().copied().unwrap_or(b.node_id);
                (b.bus_id.clone(), node_id)
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut bus_captures: BTreeMap<NodeId, StereoBuffer> = bus_nodes
        .iter()
        .map(|(_, node_id)| (*node_id, (Vec::new(), Vec::new())))
        .collect();
    let _ = render_with_stem_cache_and_nodes(
        &mut prepared,
        &topo,
        &schedule,
        None,
        false,
        false,
        Some(&mut stems),
        include_buses.then_some(&mut bus_captures),
    )?;
    drop(prepared);

    for (track_id, (l, r)) in &stems {
        let wv_path = stems_dir.join(format!("{track_id}.wv"));
        write_wavpack_stereo(&wv_path, DEFAULT_SAMPLE_RATE, l, r)?;
        let wav_path = stems_dir.join(format!("{track_id}.wav"));
        write_wav_stereo(&wav_path, DEFAULT_SAMPLE_RATE, l, r)?;
    }

    let mut bus_exported = 0usize;
    for (bus_id, node_id) in &bus_nodes {
        if let Some((l, r)) = bus_captures.get(node_id) {
            let stem_name = format!("bus_{bus_id}");
            let wv_path = stems_dir.join(format!("{stem_name}.wv"));
            write_wavpack_stereo(&wv_path, DEFAULT_SAMPLE_RATE, l, r)?;
            let wav_path = stems_dir.join(format!("{stem_name}.wav"));
            write_wav_stereo(&wav_path, DEFAULT_SAMPLE_RATE, l, r)?;
            bus_exported += 1;
        }
    }

    if bus_exported > 0 {
        Ok(format!(
            "exported {} track + {} bus WavPack + WAV stem(s) to {}",
            stems.len(),
            bus_exported,
            stems_dir.display()
        ))
    } else {
        Ok(format!(
            "exported {} WavPack + WAV stem(s) to {}",
            stems.len(),
            stems_dir.display()
        ))
    }
}

pub fn run_devices_list(json: bool) -> Result<String> {
    let specs = builtin_device_specs();
    if json {
        return Ok(serde_json::to_string_pretty(&specs)?);
    }
    let mut out = format!("built-in devices ({}):\n", specs.len());
    out.push_str("| Device | Category | I/O | Params |\n");
    out.push_str("| --- | --- | --- | --- |\n");
    for spec in &specs {
        let io_str = if spec.sidechain_in_channels > 0 {
            format!(
                "{}/{}+sc{}",
                spec.audio_in_channels, spec.audio_out_channels, spec.sidechain_in_channels
            )
        } else {
            format!("{}/{}", spec.audio_in_channels, spec.audio_out_channels)
        };
        let params_str = if spec.params.is_empty() {
            "-".to_owned()
        } else {
            spec.params
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!(
            "| {} | {:?} | {} | {} |\n",
            spec.type_id, spec.category, io_str, params_str
        ));
    }
    Ok(out.trim_end().to_owned())
}

fn format_param_scale(scale: ParamScale) -> String {
    match scale {
        ParamScale::Linear { min, max } => format!("linear({min}..{max})"),
        ParamScale::LogHz { min_hz, max_hz } => format!("log_hz({min_hz}..{max_hz}Hz)"),
        ParamScale::Decibel { min_db, max_db } => format!("dB({min_db}..{max_db})"),
        ParamScale::Stepped { steps } => format!("stepped({steps})"),
        ParamScale::Boolean => "bool".to_owned(),
    }
}

pub fn run_devices_inspect(alias_or_path: &str, json: bool) -> Result<String> {
    let specs = builtin_device_specs();
    if let Some(spec) = specs.into_iter().find(|s| s.type_id == alias_or_path) {
        if json {
            let payload = serde_json::json!({
                "kind": "builtin",
                "type_id": spec.type_id,
                "category": spec.category,
                "audio_in_channels": spec.audio_in_channels,
                "audio_out_channels": spec.audio_out_channels,
                "sidechain_in_channels": spec.sidechain_in_channels,
                "supports_exact_checkpoint": spec.supports_exact_checkpoint,
                "params": spec.params,
            });
            return Ok(serde_json::to_string_pretty(&payload)?);
        }
        let mut out = format!(
            "device: {} (builtin, {:?}, in={}, out={}, sidechain={}, checkpoint={})\n",
            spec.type_id,
            spec.category,
            spec.audio_in_channels,
            spec.audio_out_channels,
            spec.sidechain_in_channels,
            spec.supports_exact_checkpoint
        );
        if spec.params.is_empty() {
            out.push_str("params: (none)");
            return Ok(out);
        }
        out.push_str("| Idx | ID | Label | Default | Scale | Auto | Per-Voice |\n");
        out.push_str("| --- | --- | --- | --- | --- | --- | --- |\n");
        for p in &spec.params {
            out.push_str(&format!(
                "| {} | {} | {} | {:.4} | {} | {} | {} |\n",
                p.index.0,
                p.id,
                p.label,
                p.default_value,
                format_param_scale(p.scale),
                p.automatable,
                p.per_voice
            ));
        }
        return Ok(out.trim_end().to_owned());
    }

    let resolved = resolve_plugin(alias_or_path).map_err(|e| {
        anyhow::anyhow!("unknown built-in device or external plugin `{alias_or_path}`: {e}")
    })?;
    let params = inspect_plugin_params(alias_or_path)
        .map_err(|e| anyhow::anyhow!("failed inspecting external plugin `{alias_or_path}`: {e}"))?;

    if json {
        let param_rows: Vec<serde_json::Value> = params
            .iter()
            .map(|p| {
                serde_json::json!({
                    "key": format!("p{}", p.id),
                    "id": p.id,
                    "name": p.name,
                    "module": p.module,
                    "min": p.min,
                    "max": p.max,
                    "default": p.default,
                    "is_stepped": p.is_stepped,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "kind": "external_plugin",
            "reference": alias_or_path,
            "path": resolved.path.display().to_string(),
            "format": format!("{:?}", resolved.format),
            "plugin_id": resolved.plugin_id,
            "params": param_rows,
        });
        return Ok(serde_json::to_string_pretty(&payload)?);
    }

    let mut out = format!(
        "plugin: {} ({:?}, {}, {} param(s))\n",
        alias_or_path,
        resolved.format,
        resolved.path.display(),
        params.len()
    );
    if params.is_empty() {
        out.push_str("params: (none)");
        return Ok(out);
    }
    out.push_str("| Key | ID | Name | Module | Min | Max | Default | Stepped |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for p in &params {
        out.push_str(&format!(
            "| p{} | {} | {} | {} | {:.4} | {:.4} | {:.4} | {} |\n",
            p.id,
            p.id,
            p.name,
            if p.module.is_empty() { "-" } else { &p.module },
            p.min,
            p.max,
            p.default,
            p.is_stepped
        ));
    }
    Ok(out.trim_end().to_owned())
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
        bail!("`--stems` embeds audio and needs a `.dawproject` output");
    }
    let res = if is_smf {
        export_smf_performed(&topo, &ws.parts, &ws.part_performance, out, strict)
    } else {
        let mut audio_stems = BTreeMap::new();
        if with_stems {
            let mut render_topo = topo.clone();
            let (mut prepared, schedule) = prepare_graph_with_schedule(
                &ws,
                &mut render_topo,
                DEFAULT_SAMPLE_RATE,
                true,
                false,
                false,
            )?;
            prepared.executor.reserve_gestures(&schedule);
            let mut stems: BTreeMap<String, StereoBuffer> = BTreeMap::new();
            let _ = render_with_stem_cache(
                &mut prepared,
                &render_topo,
                &schedule,
                None,
                false,
                false,
                Some(&mut stems),
            )?;
            drop(prepared);
            audio_stems = stems
                .into_iter()
                .map(|(track_id, (l, r))| (track_id, (DEFAULT_SAMPLE_RATE, l, r)))
                .collect();
        }
        let options = DawProjectOptions {
            strict,
            audio_stems: Some(&audio_stems),
        };
        export_dawproject_performed(&topo, &ws.parts, &ws.part_performance, &options, out)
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
            bail!(
                "`--strict` interchange rejected {} non-exact fidelity issue(s)",
                non_exact.len()
            );
        }
        Err(other) => bail!("interchange export failed: {other}"),
    }
}

fn sanitize_json_f64(v: f64) -> f64 {
    if v.is_nan() {
        0.0
    } else {
        v.clamp(-240.0, 240.0)
    }
}

fn parse_viewport_size(spec: &str) -> Result<(u32, u32)> {
    let (w_str, h_str) = spec
        .split_once('x')
        .or_else(|| spec.split_once('X'))
        .ok_or_else(|| anyhow::anyhow!("invalid `--size {spec}` (expected WxH, e.g. 1680x980)"))?;
    let w: u32 = w_str.parse()?;
    let h: u32 = h_str.parse()?;
    if w < 320 || h < 240 {
        bail!("viewport `--size {spec}` too small (minimum 320x240)");
    }
    Ok((w, h))
}

fn resolve_collab_root(path: Option<&Path>) -> Result<PathBuf> {
    let target = path.unwrap_or_else(|| Path::new("."));
    if target.is_dir() {
        return Ok(target.to_path_buf());
    }
    if target.is_file() {
        return Ok(target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf());
    }
    bail!("collaboration root does not exist: {}", target.display());
}

pub fn run_note(
    root: &Path,
    add_body: Option<&str>,
    section: Option<String>,
    part_id: Option<String>,
    json: bool,
) -> Result<String> {
    let store = CollaborationStore::open(root)?;
    if let Some(body) = add_body {
        let rev = store.revision()?;
        let rec = NoteRecord {
            ulid: generate_ulid(),
            base_revision: rev,
            section,
            span: None,
            part_id,
            body: body.to_owned(),
            attached_changes: Vec::new(),
        };
        store.write_note(&rec)?;
        if json {
            return Ok(serde_json::to_string_pretty(&rec)?);
        }
        return Ok(format!(
            "recorded note {} (rev {}): {}",
            rec.ulid, rec.base_revision, rec.body
        ));
    }
    let notes = store.list_notes()?;
    if json {
        return Ok(serde_json::to_string_pretty(&notes)?);
    }
    if notes.is_empty() {
        return Ok("notes: (none)".to_owned());
    }
    let mut out = format!("notes ({}):\n", notes.len());
    for n in &notes {
        out.push_str(&format!(
            "  - [{}] rev={} sec={} part={}: {}\n",
            n.ulid,
            n.base_revision,
            n.section.as_deref().unwrap_or("-"),
            n.part_id.as_deref().unwrap_or("-"),
            n.body
        ));
    }
    Ok(out.trim_end().to_owned())
}

pub fn run_request(
    root: &Path,
    prompt: Option<String>,
    candidate_specs: &[String],
    answer_for: Option<String>,
    pick: Option<String>,
    comment: Option<String>,
    json: bool,
) -> Result<String> {
    let store = CollaborationStore::open(root)?;
    if let Some(request_ulid) = answer_for {
        let ans = AnswerRecord {
            ulid: generate_ulid(),
            request_ulid: request_ulid.clone(),
            chosen_candidate_id: pick.clone(),
            comment,
        };
        store.write_answer(&ans)?;
        if json {
            return Ok(serde_json::to_string_pretty(&ans)?);
        }
        return Ok(format!(
            "recorded answer {} for request {} (chosen={:?})",
            ans.ulid, request_ulid, pick
        ));
    }
    if let Some(prompt_text) = prompt {
        let rev = store.revision()?;
        let mut candidates = Vec::new();
        for (idx, raw) in candidate_specs.iter().enumerate() {
            let parts: Vec<&str> = raw.split(':').collect();
            let id = parts
                .first()
                .copied()
                .unwrap_or(if idx == 0 { "A" } else { "B" });
            let label = parts.get(1).copied().unwrap_or(id);
            let audio_path = parts
                .get(2)
                .copied()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let recommended = parts
                .get(3)
                .is_some_and(|s| matches!(*s, "rec" | "recommended" | "true" | "1"))
                || (candidate_specs.len() > 1 && idx == 0 && parts.len() <= 3);
            candidates.push(RequestCandidate {
                id: id.to_owned(),
                label: label.to_owned(),
                audio_path,
                recommended,
            });
        }
        let req = RequestRecord {
            ulid: generate_ulid(),
            base_revision: rev,
            prompt: prompt_text,
            candidates,
        };
        store.write_request(&req)?;
        if json {
            return Ok(serde_json::to_string_pretty(&req)?);
        }
        return Ok(format!(
            "recorded request {} (rev {}, {} candidates): {}",
            req.ulid,
            req.base_revision,
            req.candidates.len(),
            req.prompt
        ));
    }
    let requests = store.list_requests()?;
    let answers = store.list_answers()?;
    if json {
        return Ok(serde_json::to_string_pretty(&serde_json::json!({
            "requests": requests,
            "answers": answers,
        }))?);
    }
    if requests.is_empty() {
        return Ok("requests: (none)".to_owned());
    }
    let mut out = format!("requests ({}):\n", requests.len());
    for r in &requests {
        let ans_summary = answers
            .iter()
            .filter(|a| a.request_ulid == r.ulid)
            .map(|a| a.chosen_candidate_id.as_deref().unwrap_or("comment"))
            .collect::<Vec<_>>();
        out.push_str(&format!(
            "  - [{}] rev={} ({} candidates, answers={:?}): {}\n",
            r.ulid,
            r.base_revision,
            r.candidates.len(),
            ans_summary,
            r.prompt
        ));
    }
    Ok(out.trim_end().to_owned())
}

/// The `target_file` of a change staged from `path` (the argument `resolve_collab_root` takes):
/// the file's name when it is a file, `.` when it is the root directory itself.
fn collab_target_file(path: &Path) -> Option<String> {
    if path.is_dir() {
        return Some(".".into());
    }
    path.file_name().and_then(|n| n.to_str()).map(str::to_owned)
}

/// Stage one parameter edit. It is resolved against the current tree first, exactly as
/// `mz apply` would resolve it, so an unknown node or parameter, a stale `from` value or an
/// unacknowledged shared bus is refused now instead of at apply time.
pub fn run_stage_param(
    root: &Path,
    summary: String,
    op: ParamOverrideOp,
    target_file: Option<String>,
    acknowledged_shared_buses: Vec<String>,
) -> Result<String> {
    let store = CollaborationStore::open(root)?;
    let rev = store.revision()?;
    let digest = compute_mz_tree_digest(root)?;
    let change = ChangeRecord {
        ulid: generate_ulid(),
        base_revision: rev,
        base_tree_digest: digest,
        summary,
        target_file,
        acknowledged_shared_buses,
        mutations: vec![ChangeMutation::Param(op)],
    };
    if let Some((_, why)) = store
        .preview_changes(std::slice::from_ref(&change))?
        .failures
        .into_iter()
        .next()
    {
        bail!("{why}");
    }
    store.stage_change(&change)?;
    Ok(format!("staged change {}", change.ulid))
}

pub fn run_apply(root: &Path, change_ulid: &str) -> Result<String> {
    let t0 = std::time::Instant::now();
    let store = CollaborationStore::open(root)?;
    let new_rev = store.apply_staged_change(change_ulid, 0, None)?;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    Ok(format!(
        "applied change {change_ulid} -> revision {new_rev} ({elapsed_ms:.2} ms)"
    ))
}

pub fn run_vocals(path: &Path, out_dir: Option<&Path>, fresh: bool) -> Result<String> {
    let ws = compile_or_report(path)?;
    let vocals_dir = out_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ws.root_dir.join("vocals"));
    std::fs::create_dir_all(&vocals_dir)?;

    let total_frames = vocal_piece_frames(&ws.topology, CANONICAL_VOCAL_SAMPLE_RATE);

    let dev_by_id: BTreeMap<NodeId, &DeviceInstanceSpec> =
        ws.topology.devices.iter().map(|d| (d.node_id, d)).collect();
    let dev_by_part: BTreeMap<&str, &DeviceInstanceSpec> = ws
        .topology
        .tracks
        .iter()
        .filter_map(|tr| {
            let pid = tr.part_id.as_deref()?;
            let dev = tr
                .instrument_node
                .and_then(|nid| dev_by_id.get(&nid).copied())?;
            Some((pid, dev))
        })
        .collect();

    let mut rendered_count = 0usize;
    for (part_id, part) in &ws.parts {
        let dev = dev_by_part.get(part_id.as_str()).copied();
        let is_vocal_part = matches!(
            ws.part_voice_modes.get(part_id),
            Some(VoiceMode::Vocal { .. })
        ) || ws
            .part_section_voice_modes
            .get(part_id)
            .is_some_and(|list| {
                list.iter()
                    .any(|s| matches!(s.voice_mode, VoiceMode::Vocal { .. }))
            })
            || dev.is_some_and(|d| {
                d.spec.type_id == "vocal.synth" || d.spec.category == DeviceCategory::VocalSynth
            })
            || !part.syllables.is_empty();
        if !is_vocal_part {
            continue;
        }
        let performed =
            lower_part_performed(part, ws.part_performance.get(part_id), &ws.topology.spine)
                .map_err(|e| anyhow::anyhow!("lowering vocal part `{part_id}` failed: {e}"))?;
        let has_lyrics = performed.tones.iter().any(|t| !t.lyric.trim().is_empty())
            || !part.syllables.is_empty();
        let reqs = build_vocal_synth_requests(
            &ws,
            part_id,
            dev,
            &performed.tones,
            CANONICAL_VOCAL_SAMPLE_RATE,
            total_frames,
        )?;
        let out = synthesize_vocal_requests_for_part(
            part_id,
            Some(&ws.root_dir),
            &reqs,
            has_lyrics,
            fresh,
            CANONICAL_VOCAL_SAMPLE_RATE,
            total_frames,
            false,
        )
        .map_err(|e| anyhow::anyhow!("vocal synthesis failed for `{part_id}`: {e}"))?;
        let wav_path = vocals_dir.join(format!("{part_id}.wav"));
        write_wav_stereo(&wav_path, out.sample_rate, &out.left, &out.right)?;
        rendered_count += 1;
    }

    Ok(format!(
        "synthesized {rendered_count} vocal part(s) into {}",
        vocals_dir.display()
    ))
}

pub fn run_docs(topic: Option<&str>) -> Result<String> {
    const INDEX: &str = include_str!("../../../docs/README.md");
    const ARCH: &str = include_str!("../../../docs/architecture.md");
    const LANG: &str = include_str!("../../../docs/language-reference.md");
    const GATES: &str = include_str!("../../../docs/cli-and-gates.md");
    const DESK: &str = include_str!("../../../docs/desk-and-collaboration.md");
    const FRICTION: &str = include_str!("../../../docs/composer-friction.md");

    let key = topic.unwrap_or("index").trim().to_ascii_lowercase();
    match key.as_str() {
        "" | "index" | "readme" => Ok(format!(
            "{INDEX}\n\nAvailable `mz docs <topic>` topics: index, lang, check, desk, architecture, friction"
        )),
        "lang" | "language" | "language-reference" | "syntax" => Ok(LANG.to_owned()),
        "check" | "checks" | "gates" | "cli" | "cli-and-gates" => Ok(GATES.to_owned()),
        "desk" | "collab" | "desk-and-collaboration" => Ok(DESK.to_owned()),
        "arch" | "architecture" => Ok(ARCH.to_owned()),
        "friction" | "composer-friction" => Ok(FRICTION.to_owned()),
        other => bail!(
            "unknown docs topic `{other}` (expected one of: index, lang, check, desk, architecture, friction)"
        ),
    }
}

fn build_eval_json(ws: &CompiledWorkspace) -> Result<serde_json::Value> {
    let spine = &ws.topology.spine;
    let total_end = spine
        .sections
        .last()
        .map_or(muz_types::ScoreTick::ZERO, |s| s.span.end);
    let total_s = spine.ticks_to_seconds(total_end).0;

    let sections: Vec<serde_json::Value> = spine
        .sections
        .iter()
        .map(|sec| {
            let harmony: Vec<serde_json::Value> = sec
                .harmony
                .iter()
                .map(|(tick, chord)| {
                    serde_json::json!({
                        "at_tick": tick.0,
                        "at_s": spine.ticks_to_seconds(*tick).0,
                        "symbol": chord.symbol,
                        "root": chord.root,
                        "bass": chord.bass,
                        "intervals_semitones": chord.intervals_semitones,
                    })
                })
                .collect();
            serde_json::json!({
                "id": sec.id,
                "start_tick": sec.span.start.0,
                "end_tick": sec.span.end.0,
                "start_s": spine.ticks_to_seconds(sec.span.start).0,
                "end_s": spine.ticks_to_seconds(sec.span.end).0,
                "meter": sec.meter,
                "meter_changes": sec.meter_changes,
                "tempo": sec.tempo,
                "harmony": harmony,
            })
        })
        .collect();

    let automations: Vec<serde_json::Value> = ws
        .topology
        .automations
        .iter()
        .map(|auto| {
            let waypoints: Vec<serde_json::Value> = auto
                .waypoints
                .iter()
                .map(|(tick, value, smooth)| {
                    serde_json::json!({
                        "tick": tick.0,
                        "time_s": muz_perform::ticks_to_seconds_through_tail(spine, *tick).0,
                        "value": value,
                        "smooth": smooth,
                    })
                })
                .collect();
            serde_json::json!({
                "target_node": auto.target_node.0,
                "node_path": auto.node_path,
                "param": auto.param.0,
                "start_tick": auto.span.start.0,
                "end_tick": auto.span.end.0,
                // Automation runs on through the export tail, so its times do
                // not stop at the end of the form.
                "start_s": muz_perform::ticks_to_seconds_through_tail(spine, auto.span.start).0,
                "end_s": muz_perform::ticks_to_seconds_through_tail(spine, auto.span.end).0,
                "from_value": auto.from_value,
                "to_value": auto.to_value,
                "smooth": auto.smooth,
                "waypoints": waypoints,
            })
        })
        .collect();

    let mut performed_parts: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for (part_id, part) in &ws.parts {
        let perf = ws.part_performance.get(part_id);
        let lowered = lower_part_performed(part, perf, spine)
            .map_err(|e| anyhow::anyhow!("lowering part `{part_id}` failed: {e}"))?;
        let tones: Vec<serde_json::Value> = lowered
            .tones
            .iter()
            .map(|t| {
                let meta = lowered.tone_meta.get(&t.tone_id);
                let tags: &[String] = meta.map_or(&[], |m| m.tags.as_slice());
                let articulation = meta.and_then(|m| m.articulation.as_deref());
                let is_slur = tags.iter().any(|tag| tag.eq_ignore_ascii_case("slur"))
                    || articulation.is_some_and(|a| {
                        a.eq_ignore_ascii_case("slur") || a.eq_ignore_ascii_case("legato")
                    });
                let lyric = if !t.lyric.is_empty() {
                    t.lyric.clone()
                } else if meta.and_then(|m| m.keyswitch).is_none() {
                    tags.iter()
                        .find(|tag| {
                            !tag.is_empty()
                                && !tag.eq_ignore_ascii_case("slur")
                                && !tag.eq_ignore_ascii_case("breath")
                                && !tag.eq_ignore_ascii_case("ks")
                        })
                        .cloned()
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                serde_json::json!({
                    "tone_id": t.tone_id.0,
                    "voicing_id": t.voicing_id.0,
                    "start_tick": t.tick_span.start.0,
                    "end_tick": t.tick_span.end.0,
                    "onset_s": t.onset.0,
                    "release_s": t.release.0,
                    "dur_s": (t.release.0 - t.onset.0).max(0.0),
                    "pitch_midi": t.pitch_midi,
                    "velocity": t.velocity,
                    "tie_from": t.tie_from,
                    "lyric": lyric,
                    "phones": t.phones,
                    "tags": tags,
                    "articulation": articulation,
                    "slur": is_slur,
                    "bend_semitones": meta.and_then(|m| m.bend_semitones),
                    "cc": meta.map_or(&[][..], |m| m.cc.as_slice()),
                    "express": meta.map(|m| &m.express),
                })
            })
            .collect();

        let mut gestures_sorted = lowered.extra_gestures.clone();
        gestures_sorted.sort_by(|a, b| a.0.0.total_cmp(&b.0.0));
        let gestures: Vec<serde_json::Value> = gestures_sorted
            .into_iter()
            .map(|(at, kind)| match kind {
                muz_types::GestureKind::PitchBend { semitones } => serde_json::json!({
                    "time_s": at.0,
                    "kind": "pitch_bend",
                    "semitones": semitones,
                }),
                muz_types::GestureKind::ControlChange { cc, value } => serde_json::json!({
                    "time_s": at.0,
                    "kind": "control_change",
                    "cc": cc,
                    "value": value,
                }),
                muz_types::GestureKind::Keyswitch { key } => serde_json::json!({
                    "time_s": at.0,
                    "kind": "keyswitch",
                    "key": key,
                }),
                other => serde_json::json!({
                    "time_s": at.0,
                    "kind": other,
                }),
            })
            .collect();

        performed_parts.insert(
            part_id.clone(),
            serde_json::json!({
                "tones": tones,
                "gestures": gestures,
            }),
        );
    }

    Ok(serde_json::json!({
        "piece": ws.topology.piece_name,
        "loaded_files": ws.loaded_files,
        "topology": ws.topology,
        "parts": ws.parts,
        "part_performance": ws.part_performance,
        "timeline": {
            "total_s": total_s,
            "tail_s": spine.tail_s,
            "sections": sections,
            "automations": automations,
        },
        "performed": performed_parts,
    }))
}

pub fn run_eval(path: &Path, json: bool) -> Result<String> {
    let ws = compile_or_report(path)?;
    if json {
        let payload = build_eval_json(&ws)?;
        return Ok(serde_json::to_string_pretty(&payload)?);
    }

    let mut out = String::new();
    let total_end = ws
        .topology
        .spine
        .sections
        .last()
        .map_or(muz_types::ScoreTick::ZERO, |s| s.span.end);
    let total_s = ws.topology.spine.ticks_to_seconds(total_end).0;
    out.push_str(&format!(
        "piece: {} ({:.2}s total)\n",
        ws.topology.piece_name, total_s
    ));
    if let Some(key) = ws.topology.spine.key {
        out.push_str(&format!("key: {:?} {:?}\n", key.root, key.mode));
    }
    out.push_str("sections:\n");
    for sec in &ws.topology.spine.sections {
        let s0 = ws.topology.spine.ticks_to_seconds(sec.span.start).0;
        let s1 = ws.topology.spine.ticks_to_seconds(sec.span.end).0;
        out.push_str(&format!(
            "  - {:<12} {}/{}  {:.2}s..{:.2}s  ({} chords)\n",
            sec.id,
            sec.meter.beats,
            sec.meter.unit,
            s0,
            s1,
            sec.harmony.len()
        ));
    }
    if !ws.parts.is_empty() {
        out.push_str("parts:\n");
        for (id, part) in &ws.parts {
            let tone_count: usize = part
                .events
                .iter()
                .map(|ev| match ev {
                    ScoreEvent::Voicing { tones, .. } => tones.len(),
                })
                .sum();
            out.push_str(&format!(
                "  - {:<14} {} voicings, {} tones, {} syllables\n",
                id,
                part.events.len(),
                tone_count,
                part.syllables.len()
            ));
        }
    }
    if !ws.patches.is_empty() {
        out.push_str("patches:\n");
        for (name, cp) in &ws.patches {
            out.push_str(&format!(
                "  - {:<14} {} ops, {} state slots, {} delay slots\n",
                name,
                cp.program.ops.len(),
                cp.program.state_f32_slots,
                cp.program.delay_line_slots
            ));
        }
    }
    if !ws.topology.tracks.is_empty() {
        out.push_str("tracks:\n");
        for tr in &ws.topology.tracks {
            out.push_str(&format!(
                "  - {:<14} -> {} @ {:+.1}dB ({} inserts)\n",
                tr.track_id,
                tr.output_bus,
                tr.send_gain_db,
                tr.insert_nodes.len()
            ));
        }
    }
    Ok(out.trim_end().to_owned())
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
                bail!("formatting failed with {} error(s)", diags.len());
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
            bail!("unformatted `.mz` file(s):\n  {}", unformatted.join("\n  "));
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
    bail!("path does not exist: {}", path.display());
}

fn compile_or_report(path: &Path) -> Result<CompiledWorkspace> {
    match compile_target(path) {
        Ok(ws) => {
            if !ws.warnings.is_empty() {
                eprintln!("{}", render_diagnostics(&ws.warnings));
            }
            Ok(ws)
        }
        Err(diags) => {
            let rendered = render_diagnostics(&diags);
            eprintln!("{rendered}");
            bail!("compilation failed with {} diagnostic(s)", diags.len());
        }
    }
}

pub fn render_diagnostics(diags: &[Diagnostic]) -> String {
    let mut out = String::new();
    for d in diags {
        let level = match d.severity {
            DiagnosticSeverity::Error => "error",
            DiagnosticSeverity::Warning => "warning",
            DiagnosticSeverity::Note => "note",
        };
        let (line, col, snippet) = source_location(&d.file, d.span.start as usize);
        out.push_str(&format!("{level}[{}]: {}\n", d.code, d.message));
        out.push_str(&format!("  --> {}:{}:{}\n", d.file, line, col));
        if let Some(line_text) = snippet {
            out.push_str(&format!("   |\n{line:>2} | {line_text}\n   |\n"));
        }
    }
    out.trim_end().to_owned()
}

fn source_location(file: &str, byte_offset: usize) -> (usize, usize, Option<String>) {
    let Ok(src) = std::fs::read_to_string(file) else {
        return (1, 1, None);
    };
    let clamped = byte_offset.min(src.len());
    let prefix = &src[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let col = clamped.saturating_sub(line_start) + 1;
    let line_end = src[line_start..]
        .find('\n')
        .map_or(src.len(), |rel| line_start + rel);
    Some(src[line_start..line_end].to_owned())
        .map(|s| (line, col, Some(s)))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_score::{PartScore, PitchSpec, ToneAtom};
    use muz_types::{DefId, DeviceExtraSpec, GateDecl, ScoreTick, SendRoute};

    #[test]
    fn native_device_catalogs_match() {
        // Every crate reads the one catalogue in `muz-types`; these hold by
        // construction, whatever devices are added.
        let catalogue = muz_types::builtin_device_specs();
        assert_eq!(builtin_device_specs(), catalogue);
        assert_eq!(muz_sema::builtin_device_specs(), catalogue);
        assert!(
            muz_interchange::NATIVE_DEVICE_TYPE_IDS
                .iter()
                .copied()
                .eq(catalogue.iter().map(|spec| spec.type_id.as_str()))
        );
    }

    #[test]
    fn score_lowers_reverb_morph_and_dynamic_eq_sidechain_parameters() {
        let ws = muz_score::compile_source_str(
            "mix.mz",
            r#"
piece routing
meter 4/4
tempo 120bpm
form test:1
part source in test : Poly {
    score { | c4:w | }
}
track key = source -> synth.studio() -> master
track main = source -> synth.studio() -> [
    fx.dynamic_eq(sidechain = key @ -6dB),
    fx.reverb(decay_s = 2s, damping_hz = 6kHz, early = 50%, early_ms = 40ms),
    fx.morph_filter(preset = "band_sculpt", stereo_offset = -0.2, drive_db = 8dB)
] -> master
"#,
        )
        .unwrap();
        let by_type = |name| {
            ws.topology
                .devices
                .iter()
                .find(|d| d.spec.type_id == name)
                .unwrap()
        };
        let eq = by_type("fx.dynamic_eq");
        assert!(
            ws.topology
                .edges
                .iter()
                .any(|e| e.to == eq.node_id && e.is_sidechain && e.gain_db == -6.)
        );
        let reverb = by_type("fx.reverb");
        let read = |d: &DeviceInstanceSpec, i| {
            d.param_values
                .iter()
                .find(|(idx, _)| *idx == ParamIdx(i))
                .unwrap()
                .1
        };
        assert!((read(reverb, 0) - (-6.9078_f32 * 1423. / (48000. * 2.)).exp()).abs() < 1e-7);
        assert!((read(reverb, 1) - (-std::f32::consts::TAU * 6000. / 48000.).exp()).abs() < 1e-7);
        assert_eq!(read(reverb, 5), 0.5);
        assert_eq!(read(reverb, 6), 40.);
        let morph = by_type("fx.morph_filter");
        assert_eq!(read(morph, 3), 8.);
        assert_eq!(read(morph, 5), 5.);
        assert_eq!(read(morph, 6), -0.2);
    }

    #[test]
    fn full_render_tail_stops_after_silence_and_keeps_audible_decay() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("piece.mz");
        let wave = tmp.path().join("out.wav");
        let silent_tail = r#"
piece tail_test
meter 4/4
tempo 120bpm
form verse:1
part lead in verse : Poly {
    score { | c4:w | }
}
track lead = lead -> synth.studio(release = 1ms) -> master
"#;
        std::fs::write(&source, silent_tail).unwrap();
        run_render(&source, Some(&wave), None, false, false).unwrap();
        let quiet = hound::WavReader::open(&wave).unwrap().duration();
        assert!((120_000..121_000).contains(&quiet));

        let with_reverb = silent_tail.replace(
            "-> master",
            "-> [fx.reverb(decay_s = 12s, damping_hz = 16kHz, mix = 1)] -> master",
        );
        std::fs::write(&source, with_reverb).unwrap();
        run_render(&source, Some(&wave), None, false, false).unwrap();
        let sustained = hound::WavReader::open(&wave).unwrap().duration();
        assert!(sustained > quiet + DEFAULT_SAMPLE_RATE, "{sustained}");
        assert!(sustained <= 312_000);
    }

    #[test]
    fn cli_check_eval_and_fmt_roundtrip_with_isolated_part() {
        let dir = tempfile::tempdir().unwrap();
        let spine = dir.path().join("spine.mz");
        let bass = dir.path().join("bass.mz");
        let broken = dir.path().join("broken.mz");

        std::fs::write(
            &spine,
            "piece cli_demo\nmeter 4/4\ntempo 120bpm\nkey E minor\nform verse:4\nharmony verse = | Em7 | Cmaj7 | G | D/F# |\n",
        )
        .unwrap();
        std::fs::write(
            &bass,
            "// Bass part comment\npart   bass  in  verse :  Mono {\n  score {\n    | e2:w | c2:w | g2:w | f#2:w |\n  }\n}\ntrack bass_trk = bass -> synth.studio(cutoff = 800Hz) -> master @ -3.0dB\n",
        )
        .unwrap();
        std::fs::write(&broken, "let fail = drum_grid(\"x...\")\n").unwrap();

        // CLI surface: Option A unified `mz check`, `mz devices`, and `Command::Gate` removed
        assert!(Cli::try_parse_from(["mz", "check", "bass.mz"]).is_ok());
        assert!(Cli::try_parse_from(["mz", "check", "bass.mz", "--audio", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["mz", "gate", "bass.mz"]).is_err());
        assert!(Cli::try_parse_from(["mz", "devices", "list", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["mz", "devices", "inspect", "fx.comp", "--json"]).is_ok());

        // Isolated static `mz check bass.mz` succeeds right beside broken sibling!
        let check_msg = run_check(&bass).unwrap();
        assert!(check_msg.starts_with("ok: cli_demo"));

        // Static `mz check --json` returns valid JSON array
        let (static_json, static_failed) = run_check_with_options(
            &bass,
            &CheckOptions {
                json: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!static_failed);
        let static_parsed: Vec<GateMetric> = serde_json::from_str(&static_json).unwrap();
        assert!(static_parsed.is_empty());

        // `mz check --audio --json` renders audio and returns structured acoustic telemetry
        let (audio_json, audio_failed) = run_check_with_options(
            &bass,
            &CheckOptions {
                audio: true,
                json: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!audio_failed);
        let audio_metrics: Vec<GateMetric> = serde_json::from_str(&audio_json).unwrap();
        assert!(audio_metrics.iter().any(|m| m.gate_id == "telemetry.lufs"));
        assert!(
            audio_metrics
                .iter()
                .any(|m| m.gate_id == "telemetry.mid_side_db")
        );

        // `mz eval bass.mz` works in both text and JSON modes
        let eval_txt = run_eval(&bass, false).unwrap();
        assert!(eval_txt.contains("piece: cli_demo"));
        assert!(eval_txt.contains("bass"));
        let eval_json = run_eval(&bass, true).unwrap();
        assert!(eval_json.contains("\"piece\": \"cli_demo\""));

        // `mz fmt --check` detects messy bass.mz, `mz fmt` normalizes it preserving comment, then `--check` passes!
        assert!(run_fmt(&[bass.clone()], true).is_err());
        run_fmt(&[bass.clone()], false).unwrap();
        let formatted_bass = std::fs::read_to_string(&bass).unwrap();
        assert!(formatted_bass.contains("// Bass part comment"));
        run_fmt(&[bass.clone()], true).unwrap();

        // End-to-end `.mz -> WAV` render beside broken sibling produces valid non-silent WAV!
        let wav_path = dir.path().join("bass.wav");
        let render_msg = run_render(&bass, Some(&wav_path), None, false, false).unwrap();
        assert!(render_msg.contains("rendered `cli_demo`"));
        let reader = hound::WavReader::open(&wav_path).unwrap();
        assert_eq!(reader.spec().sample_rate, 48_000);
        assert_eq!(reader.spec().channels, 2);
        let samples: Vec<f32> = reader.into_samples::<f32>().map(|s| s.unwrap()).collect();
        let peak = samples.iter().fold(0.0_f32, |acc, &x| acc.max(x.abs()));
        assert!(peak > 0.01, "expected audible WAV output, got peak={peak}");

        // Dual-mono `mz check --save-baseline` -> `--baseline` implicitly runs `--audio` and roundtrips with +0.00 deltas!
        let baseline_json = dir.path().join("baseline.json");
        let (rep1, failed1) = run_check_with_options(
            &bass,
            &CheckOptions {
                save_baseline: Some(&baseline_json),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!failed1);
        assert!(rep1.contains("telemetry.mid_side_db"));
        let (rep2, failed2) = run_check_with_options(
            &bass,
            &CheckOptions {
                baseline: Some(&baseline_json),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!failed2);
        assert!(rep2.contains("+0.00"));
    }

    #[test]
    fn cli_devices_list_and_inspect_cover_builtins_and_plugin_errors() {
        let list_txt = run_devices_list(false).unwrap();
        let expected_header = format!("built-in devices ({}):", muz_types::BUILTIN_DEVICES.len());
        assert!(list_txt.contains(&expected_header));
        assert!(list_txt.contains("fx.comp"));
        assert!(list_txt.contains("vocal.synth"));
        assert!(list_txt.contains("fx.gate"));

        let list_json = run_devices_list(true).unwrap();
        let specs: Vec<DeviceSpec> = serde_json::from_str(&list_json).unwrap();
        assert_eq!(specs, muz_types::builtin_device_specs());

        let inspect_txt = run_devices_inspect("fx.comp", false).unwrap();
        assert!(inspect_txt.contains("device: fx.comp (builtin"));
        assert!(inspect_txt.contains("threshold_db"));
        assert!(inspect_txt.contains("ratio"));

        let inspect_json = run_devices_inspect("fx.comp", true).unwrap();
        let val: serde_json::Value = serde_json::from_str(&inspect_json).unwrap();
        assert_eq!(val["kind"], "builtin");
        assert_eq!(val["type_id"], "fx.comp");
        assert!(!val["params"].as_array().unwrap().is_empty());

        let err = run_devices_inspect("nonexistent_plugin_alias_for_test", false).unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown built-in device or external plugin")
        );
    }

    fn with_builtin_vocal_backend<T>(f: impl FnOnce() -> T) -> T {
        struct Guard(bool);
        impl Drop for Guard {
            fn drop(&mut self) {
                TEST_FORCE_BUILTIN_VOCAL.with(|c| c.set(self.0));
            }
        }
        let prev = TEST_FORCE_BUILTIN_VOCAL.with(|c| c.replace(true));
        let _guard = Guard(prev);
        f()
    }

    const VOCAL_CHILD_DIR: &str = "MZ_TEST_FRESH_VOCALS_DIR";

    /// Runs only inside the process spawned by the next test.
    #[test]
    fn fresh_vocals_child() {
        let Some(dir) = std::env::var_os(VOCAL_CHILD_DIR).map(PathBuf::from) else {
            return;
        };
        let piece = dir.join("fresh_demo.mz");
        std::fs::write(
            &piece,
            r#"piece fresh_demo
meter 4/4
tempo 120bpm
form verse:1

part vox in verse : Vocal(voice = "alto", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
}

track vocal = vox -> vocal.synth() -> [hp(110Hz)] -> master
"#,
        )
        .unwrap();
        let sing = |level: f32| {
            let samples = vec![level; DEFAULT_SAMPLE_RATE as usize];
            write_wav_stereo(
                &dir.join("voice.wav"),
                DEFAULT_SAMPLE_RATE,
                &samples,
                &samples,
            )
            .unwrap();
        };
        // The key under which stems of the whole mix would be cached.
        let master_digest = || {
            let ws = compile_or_report(&piece).unwrap();
            let mut topo = ensure_renderable_topology(&ws);
            let master = topo
                .buses
                .iter()
                .find(|b| b.bus_id == "master")
                .unwrap()
                .node_id;
            let (prepared, _) = prepare_graph_with_schedule(
                &ws,
                &mut topo,
                DEFAULT_SAMPLE_RATE,
                true,
                false,
                false,
            )
            .unwrap();
            prepared.executor.graph().node_input_digest(master).unwrap()
        };
        sing(0.5);
        let before = master_digest();
        assert_eq!(
            master_digest(),
            before,
            "unchanged vocals must keep their stems"
        );
        sing(0.25);
        run_vocals(&piece, None, true).unwrap();
        assert_ne!(
            master_digest(),
            before,
            "stems of the old vocals would be replayed"
        );
    }

    #[test]
    fn check_json_lists_compile_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let piece = dir.path().join("short_bar.mz");
        std::fs::write(
            &piece,
            "piece short_bar\nmeter 4/4\ntempo 120bpm\nform a:1\n\
             part p = score { | c4:h | }\ntrack t = p -> synth.studio() -> master\n",
        )
        .unwrap();
        let (json, failed) = run_check_with_options(
            &piece,
            &CheckOptions {
                audio: false,
                section: None,
                baseline: None,
                save_baseline: None,
                json: true,
            },
        )
        .unwrap();
        assert!(!failed);
        let rows: Vec<GateMetric> = serde_json::from_str(&json).unwrap();
        let row = rows.iter().find(|m| m.gate_id == "compile.W0301").unwrap();
        assert_eq!(row.target, "short_bar.mz:5");
        assert_eq!(row.severity, GateSeverity::Warn);
    }

    #[test]
    fn fresh_vocals_replace_what_downstream_caches_were_fed() {
        // A child process receives the variables, so this one is never mutated.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("backend.sh");
        std::fs::write(
            &script,
            format!(
                "read -r line\nprintf '{{\"ok\":true,\"protocol\":3,\"audio_path\":\"{}/voice.wav\"}}\\n'\n",
                dir.path().display()
            ),
        )
        .unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::fresh_vocals_child"])
            .env(VOCAL_CHILD_DIR, dir.path())
            .env("XDG_CACHE_HOME", dir.path().join("cache"))
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("MZ_VOCAL_BACKEND", format!("/bin/sh {}", script.display()))
            .env_remove("MZ_VOCAL_CONFIG")
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn cli_vocal_synth_streams_through_inserts_and_handles_extra_sends_and_bus_pan() {
        with_builtin_vocal_backend(|| {
            let dir = tempfile::tempdir().unwrap();
            let vocal_file = dir.path().join("vocal_demo.mz");
            std::fs::write(
                &vocal_file,
                r#"piece vocal_demo
meter 4/4
tempo 120bpm
key C major
form verse:2
harmony verse = | Cmaj7 | G |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score {
    | c5:h d5:h | e5:w |
  }
  lyrics "hold on | home"
}

track vocal = lead_vox -> vocal.synth() -> [hp(110Hz)] -> master @ -2.0dB
"#,
            )
            .unwrap();

            let wav_path = dir.path().join("vocal_demo.wav");
            let msg = run_render(&vocal_file, Some(&wav_path), None, true, false).unwrap();
            assert!(msg.contains("rendered `vocal_demo`"));
            let reader = hound::WavReader::open(&wav_path).unwrap();
            assert_eq!(reader.spec().sample_rate, 48_000);
            assert_eq!(reader.spec().channels, 2);
            let samples: Vec<f32> = reader.into_samples::<f32>().map(|s| s.unwrap()).collect();
            assert!(samples.iter().all(|s| s.is_finite()));
            let peak = samples.iter().fold(0.0_f32, |acc, &x| acc.max(x.abs()));
            assert!(
                peak > 0.005,
                "expected audible synthesized vocal output via VocalPlaybackKernel, got peak={peak}"
            );

            // Verify extra_sends routing & BusBinding::pan hard-left panning
            let ws = compile_or_report(&vocal_file).unwrap();
            let mut topo = ensure_renderable_topology(&ws);
            let aux_id = NodeId(900);
            let master_id = topo
                .buses
                .iter()
                .find(|b| b.bus_id == "master")
                .unwrap()
                .node_id;
            let bus_spec = builtin_device_specs()
                .into_iter()
                .find(|s| s.type_id == "bus.stereo")
                .unwrap();
            topo.devices.push(DeviceInstanceSpec {
                node_id: aux_id,
                path: "aux_bus".to_owned(),
                spec: bus_spec,
                param_values: vec![(ParamIdx(0), 0.0)],
                voice_mode: VoiceMode::Poly,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            });
            topo.buses.push(BusBinding {
                bus_id: "aux_bus".to_owned(),
                node_id: aux_id,
                insert_nodes: Vec::new(),
                output_bus: Some("master".to_owned()),
                gain_db: 0.0,
                pan: -1.0,
            });
            // Route only via extra_sends -> aux_bus (hard left) -> master
            topo.edges
                .retain(|e| !(e.to == master_id && !e.is_sidechain));
            topo.edges.push(AudioEdge {
                from: aux_id,
                to: master_id,
                gain_db: 0.0,
                is_sidechain: false,
            });
            topo.tracks[0].extra_sends.push(SendRoute {
                bus_id: "aux_bus".to_owned(),
                gain_db: 0.0,
                pre_fader: true,
            });

            apply_extra_sends_and_bus_pan(&mut topo);
            let edge_count_after_first = topo.edges.len();
            apply_extra_sends_and_bus_pan(&mut topo);
            assert_eq!(
                topo.edges.len(),
                edge_count_after_first,
                "extra_sends edge must not be duplicated"
            );

            let mut lowered = BTreeMap::new();
            let inst_id = topo.tracks[0].instrument_node.unwrap();
            let part = ws.parts.get("lead_vox").unwrap();
            let tones = lower_part(part, &topo.spine).unwrap();
            let allocs = allocate_voices(&tones);
            lowered.insert(inst_id, (tones, allocs));

            let mut prepared =
                prepare_graph(&ws, &topo, &lowered, DEFAULT_SAMPLE_RATE, true, false, None)
                    .unwrap();
            let (l, r) = prepared.executor.render(
                &topo.spine,
                DEFAULT_SAMPLE_RATE,
                0,
                DEFAULT_SAMPLE_RATE as usize * 2,
                |_, _| Vec::new(),
                None,
            );
            let l_peak = l.iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
            let r_peak = r.iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
            assert!(
                l_peak > 0.005,
                "expected audible left channel via extra_sends + hard-left aux_bus, got {l_peak}"
            );
            assert!(
                r_peak < 1e-5,
                "expected silent right channel for BusBinding::pan = -1.0, got {r_peak}"
            );
        });
    }

    #[test]
    fn cli_external_plugin_graceful_fallback_and_monophonic_static_check() {
        let dir = tempfile::tempdir().unwrap();
        let piece_file = dir.path().join("plugin_fallback.mz");
        std::fs::write(
            &piece_file,
            r#"piece plugin_demo
meter 4/4
tempo 120bpm
key E minor
form verse:1
harmony verse = | Em7 |

part lead in verse : Mono {
  score {
    | e4:h g4:h |
  }
}

track lead_trk = lead -> synth.studio() -> [hp(80Hz)] -> master @ -3.0dB
"#,
        )
        .unwrap();

        let ws = compile_or_report(&piece_file).unwrap();
        let mut topo = ensure_renderable_topology(&ws);
        // Replace insert FX node with an unavailable external plugin alias carrying full DeviceExtraSpec
        let insert_id = topo.tracks[0].insert_nodes[0];
        let insert_dev = topo
            .devices
            .iter_mut()
            .find(|d| d.node_id == insert_id)
            .unwrap();
        insert_dev.spec.category = DeviceCategory::ExternalPlugin;
        insert_dev.plugin_bundle_id = Some("optional_missing_cab_alias".to_owned());
        insert_dev.extra = Some(Box::new(DeviceExtraSpec {
            plugin_state_path: Some("missing_state.json".to_owned()),
            clap_param_values: vec![(42, 0.5)],
            offline_render: true,
            ..Default::default()
        }));

        let mut lowered = BTreeMap::new();
        let inst_id = topo.tracks[0].instrument_node.unwrap();
        let tones = lower_part(ws.parts.get("lead").unwrap(), &topo.spine).unwrap();
        let allocs = allocate_voices(&tones);
        lowered.insert(inst_id, (tones, allocs));

        let mut prepared =
            prepare_graph(&ws, &topo, &lowered, DEFAULT_SAMPLE_RATE, true, false, None).unwrap();
        let (l, r) = prepared.executor.render(
            &topo.spine,
            DEFAULT_SAMPLE_RATE,
            0,
            DEFAULT_SAMPLE_RATE as usize,
            |node_id, slice| {
                let (t, a) = lowered
                    .get(&node_id)
                    .map_or((&[][..], &[][..]), |(t, a)| (t.as_slice(), a.as_slice()));
                lower_to_gestures(
                    t,
                    a,
                    &topo.automations,
                    Some(node_id),
                    &topo.spine,
                    DEFAULT_SAMPLE_RATE,
                    slice.start_frame,
                    slice.frames,
                )
            },
            None,
        );
        let peak = l
            .iter()
            .chain(r.iter())
            .fold(0.0_f32, |a, &x| a.max(x.abs()));
        assert!(
            peak > 0.01,
            "expected audible signal through external plugin passthrough fallback, got {peak}"
        );

        // Static monophonic overlap check catches overlapping notes
        let mut parts = BTreeMap::new();
        parts.insert(
            "mono_lead".to_owned(),
            PartScore {
                part_id: "mono_lead".to_owned(),
                events: vec![
                    ScoreEvent::Voicing {
                        voicing_id: DefId(1),
                        at: ScoreTick(0),
                        dur: ScoreTick(960_000),
                        tones: vec![ToneAtom {
                            id: DefId(10),
                            pitch: PitchSpec::Midi(60.0),
                            velocity: 0.8,
                            tie_from: None,
                        }],
                        strum: None,
                        gate: 1.0,
                    },
                    ScoreEvent::Voicing {
                        voicing_id: DefId(2),
                        at: ScoreTick(480_000),
                        dur: ScoreTick(960_000),
                        tones: vec![ToneAtom {
                            id: DefId(11),
                            pitch: PitchSpec::Midi(62.0),
                            velocity: 0.8,
                            tie_from: None,
                        }],
                        strum: None,
                        gate: 1.0,
                    },
                ],
                syllables: Vec::new(),
            },
        );
        let decls = vec![GateDecl::new(
            "mono_lead",
            vec![GateRule::Monophonic {
                max_overlap_ticks: 120_000,
            }],
        )];
        let mut metrics = Vec::new();
        append_monophonic_static_checks(&decls, &[], &parts, &mut metrics);
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].gate_id, "monophonic");
        assert_eq!(metrics[0].severity, GateSeverity::Fail);
        assert!((metrics[0].value - 480_000.0).abs() < 1.0);
    }

    #[test]
    fn sampler_zones_relative_wav_renders_audible_from_external_tempdir() {
        let tmp = tempfile::tempdir().unwrap();
        let assets_dir = tmp.path().join("assets");
        std::fs::create_dir_all(&assets_dir).unwrap();
        let wav_path = assets_dir.join("tone_slice.wav");

        // Synthesize a 0.5s 440Hz stereo sine wave inside the isolated project's `assets/` dir
        let n = (DEFAULT_SAMPLE_RATE / 2) as usize;
        let samples: Vec<f32> = (0..n)
            .map(|i| {
                (2.0 * std::f32::consts::PI * 440.0 * i as f32 / DEFAULT_SAMPLE_RATE as f32).sin()
                    * 0.6
            })
            .collect();
        write_wav_stereo(&wav_path, DEFAULT_SAMPLE_RATE, &samples, &samples).unwrap();

        let piece_path = tmp.path().join("slice_piece.mz");
        std::fs::write(
            &piece_path,
            r#"
piece slice_render_test
use "std/mix.mz" as mix

tempo 120bpm
meter 4/4
form main_drop:1

let slicer = sampler.zones([
  { path: "assets/tone_slice.wav", root: C4, lokey: C3, hikey: C5, gain_db: 0dB }
])

part brk = score { | C4:h C4:h | }
track brk = brk -> slicer -> mix.gain(0dB) -> master @ 0dB
"#,
        )
        .unwrap();

        // Check compiles cleanly from a different CWD (repo root vs TempDir)
        let check_msg = run_check(&piece_path).expect("external TempDir piece must pass check");
        assert!(check_msg.starts_with("ok: slice_render_test"));

        // Render using unambiguous `--section main_drop` (without `#1` suffix!)
        let out_wav = tmp.path().join("out.wav");
        let render_msg = run_render(&piece_path, Some(&out_wav), Some("main_drop"), false, false)
            .expect("sampler.zones project-relative WAV must render cleanly");
        assert!(render_msg.contains("rendered"));

        let mut reader = hound::WavReader::open(&out_wav).unwrap();
        let peak = reader
            .samples::<f32>()
            .flatten()
            .fold(0.0_f32, |acc, s| acc.max(s.abs()));
        assert!(
            peak > 0.05,
            "expected non-silent audio from project-relative sampler.zones WAV, got peak={peak}"
        );
    }

    #[test]
    fn resolve_section_id_handles_unambiguous_explicit_and_ambiguous_names() {
        use muz_types::{CANONICAL_PPQ, FormSpine, Meter, SectionSpine, TempoCurve, TickSpan};

        let make_sec = |id: &str, idx: i64| SectionSpine {
            id: id.to_owned(),
            span: TickSpan {
                start: ScoreTick(idx * 4 * CANONICAL_PPQ),
                end: ScoreTick((idx + 1) * 4 * CANONICAL_PPQ),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(120.0),
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        };
        let spine = FormSpine {
            key: None,
            sections: vec![
                make_sec("intro#1", 0),
                make_sec("chorus#1", 1),
                make_sec("bridge#1", 2),
                make_sec("chorus#2", 3),
            ],
            pickup_ticks: ScoreTick::ZERO,
            tail_s: None,
            part_overrides: BTreeMap::new(),
            section_keys: BTreeMap::new(),
        };

        assert_eq!(resolve_section_id(&spine, "intro").unwrap(), "intro#1");
        assert_eq!(resolve_section_id(&spine, "bridge").unwrap(), "bridge#1");
        assert_eq!(resolve_section_id(&spine, "chorus#2").unwrap(), "chorus#2");

        let ambig = resolve_section_id(&spine, "chorus")
            .unwrap_err()
            .to_string();
        assert!(ambig.contains("ambiguous"), "got: {ambig}");
        assert!(
            ambig.contains("chorus#1") && ambig.contains("chorus#2"),
            "got: {ambig}"
        );

        let missing = resolve_section_id(&spine, "outro").unwrap_err().to_string();
        assert!(missing.contains("unknown section"), "got: {missing}");
    }

    #[test]
    fn explicit_tail_declaration_and_cli_override_control_export_length() {
        let tmp = tempfile::tempdir().unwrap();
        let src_path = tmp.path().join("tail_export.mz");
        let wav_declared = tmp.path().join("declared.wav");
        let wav_override = tmp.path().join("override.wav");
        // 1 bar at 120bpm = 2.0s score + 1.25s explicit tail = 3.25s = 156,000 frames @ 48kHz
        std::fs::write(
            &src_path,
            r#"
piece tail_export
tempo 120bpm
meter 4/4
tail 1.25s
form main:1
part p = score { | C4:q r:q r:h | }
track t = p -> synth.studio() -> master
"#,
        )
        .unwrap();

        let msg1 = run_render(&src_path, Some(&wav_declared), None, false, false).unwrap();
        assert!(msg1.contains("3.25s"), "expected 3.25s export, got: {msg1}");

        // CLI `--tail 2.5` overrides declared `tail 1.25s` -> 2.0s + 2.5s = 4.50s
        let msg2 = run_render_with_tail(
            &src_path,
            Some(&wav_override),
            None,
            false,
            false,
            Some(2.5),
        )
        .unwrap();
        assert!(msg2.contains("4.50s"), "expected 4.50s export, got: {msg2}");
    }

    #[test]
    fn vocal_synth_request_forwards_vibrato_and_device_synth_opts() {
        let src = r#"piece vocal_opts_cli
meter 4/4
tempo 120bpm
key C major
form verse:1
harmony verse = | Cmaj7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
  with vibrato(rate = 6.2Hz, depth = 42c, delay = 140ms)
}

track vocal = lead_vox -> vocal.synth(
  prompt_wav = "prompts/custom.wav",
  prompt_text = "la",
  control_mode = "melody",
  cfg = 4.2,
  steps = 55,
  seed = 1337,
  phrase_gap_s = 0.75,
  scoop_cents = -40c,
  fall_cents = -35c
) -> master
"#;
        let ws = muz_score::compile_source_str("vocal_opts_cli.mz", src).unwrap();
        let topo = ensure_renderable_topology(&ws);
        let tr = &topo.tracks[0];
        let dev = topo
            .devices
            .iter()
            .find(|d| Some(d.node_id) == tr.instrument_node)
            .unwrap();
        let part = &ws.parts["lead_vox"];
        let perf = ws.part_performance.get("lead_vox");
        let performed = lower_part_performed(part, perf, &topo.spine).unwrap();
        let total_frames = total_piece_frames(&topo, DEFAULT_SAMPLE_RATE);

        let req = build_vocal_synth_request(
            &ws,
            "lead_vox",
            Some(dev),
            &performed.tones,
            DEFAULT_SAMPLE_RATE,
            total_frames,
        )
        .unwrap();
        assert_eq!(req.voice_id, "alto_warm");
        assert_eq!(req.prompt_wav.as_deref(), Some("prompts/custom.wav"));
        assert_eq!(req.prompt_text.as_deref(), Some("la"));
        assert_eq!(req.control_mode.as_deref(), Some("melody"));
        assert!((req.cfg.unwrap() - 4.2).abs() < 1e-4);
        assert_eq!(req.steps, Some(55));
        assert_eq!(req.seed, Some(1337));
        assert!((req.phrase_gap_s.unwrap() - 0.75).abs() < 1e-6);
        assert_eq!(req.notes.len(), 2);
        for n in &req.notes {
            assert!((n.vibrato_rate_hz - 6.2).abs() < 1e-4);
            assert!((n.vibrato_depth_cents - 42.0).abs() < 1e-3);
            assert!((n.vibrato_delay_s - 0.14).abs() < 1e-4);
            assert!((n.scoop_cents + 40.0).abs() < 1e-3);
            assert!((n.fall_cents + 35.0).abs() < 1e-3);
        }
    }

    #[test]
    fn vocal_synth_requests_preserve_per_section_voices_and_vibrato() {
        let src = r#"piece vocal_sections_cli
meter 4/4
tempo 120bpm
key C major
form verse:1 chorus:1
harmony verse = | Cmaj7 |
harmony chorus = | G7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
  with vibrato(rate = 4.8Hz, depth = 20c, delay = 260ms)
}

part lead_vox in chorus : Vocal(voice = "tenor_bright", mode = Melody) {
  score { | g5:h a5:h | }
  lyrics "fly high"
  with vibrato(rate = 6.0Hz, depth = 44c, delay = 120ms)
}

track vocal = lead_vox -> vocal.synth() -> master
"#;
        let ws = muz_score::compile_source_str("vocal_sections_cli.mz", src).unwrap();
        let topo = ensure_renderable_topology(&ws);
        let tr = &topo.tracks[0];
        let dev = topo
            .devices
            .iter()
            .find(|d| Some(d.node_id) == tr.instrument_node)
            .unwrap();
        let part = &ws.parts["lead_vox"];
        let perf = ws.part_performance.get("lead_vox");
        let performed = lower_part_performed(part, perf, &topo.spine).unwrap();
        let total_frames = total_piece_frames(&topo, DEFAULT_SAMPLE_RATE);

        let reqs = build_vocal_synth_requests(
            &ws,
            "lead_vox",
            Some(dev),
            &performed.tones,
            DEFAULT_SAMPLE_RATE,
            total_frames,
        )
        .unwrap();
        assert_eq!(
            reqs.len(),
            2,
            "two distinct section voices must not collapse"
        );
        assert_eq!(reqs[0].voice_id, "alto_warm");
        assert_eq!(reqs[0].notes.len(), 2);
        assert!((reqs[0].notes[0].vibrato_rate_hz - 4.8).abs() < 1e-4);
        assert!((reqs[0].notes[0].vibrato_depth_cents - 20.0).abs() < 1e-3);
        assert!((reqs[0].notes[0].vibrato_delay_s - 0.26).abs() < 1e-4);

        assert_eq!(reqs[1].voice_id, "tenor_bright");
        assert_eq!(reqs[1].notes.len(), 2);
        assert!((reqs[1].notes[0].vibrato_rate_hz - 6.0).abs() < 1e-4);
        assert!((reqs[1].notes[0].vibrato_depth_cents - 44.0).abs() < 1e-3);
        assert!((reqs[1].notes[0].vibrato_delay_s - 0.12).abs() < 1e-4);
    }

    #[test]
    fn eval_json_exports_performance_timeline_and_performed_events() {
        let tmp = tempfile::tempdir().unwrap();
        let src_path = tmp.path().join("eval_enriched.mz");
        std::fs::write(
            &src_path,
            r#"
piece eval_enriched
meter 4/4
tempo 120bpm
key C major
tail 1.5s
form intro:1 chorus:1
harmony intro = | Cmaj7 |
harmony chorus = | G7 |

let mel = score { | c4:h d4:h | e4:h f4:h | }
let tagged = from_notes(map(notes(mel), fn(nt) => {
  if nt.at == 0beats { merge(nt, { tag: "hel-" }) }
  else if nt.at == 2beats { merge(nt, { tag: "-lo" }) }
  else if nt.at == 4beats { merge(nt, { tag: "slur", slur: true }) }
  else { merge(nt, { tag: "now", bend: -0.5 }) }
}), 8beats)
let bends = stack([bend_event(-0.75, 0beats), bend_event(0.0, 0.5beats)])
part lead = stack([tagged, bends])

track vox = lead -> synth.studio() -> master
automate vox.out.gain_db = curve([[0beats, -3.0dB], [4beats, 0.0dB]], "smooth")
"#,
        )
        .unwrap();

        let raw = run_eval(&src_path, true).unwrap();
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();

        // Backward-compatible top-level keys remain intact
        assert_eq!(val["piece"], "eval_enriched");
        assert!(val["topology"].is_object());
        assert!(val["parts"]["lead"]["events"].is_array());

        // `part_performance` exposes tone_meta tags & gestures
        let perf_gestures = val["part_performance"]["lead"]["gestures"]
            .as_array()
            .unwrap();
        assert_eq!(perf_gestures.len(), 2);

        // `timeline` resolves seconds for sections, harmony chords, and automation waypoints
        assert!((val["timeline"]["total_s"].as_f64().unwrap() - 4.0).abs() < 1e-6);
        assert!((val["timeline"]["tail_s"].as_f64().unwrap() - 1.5).abs() < 1e-6);
        let sections = val["timeline"]["sections"].as_array().unwrap();
        assert_eq!(sections.len(), 2);
        assert!((sections[0]["start_s"].as_f64().unwrap() - 0.0).abs() < 1e-6);
        assert!((sections[0]["end_s"].as_f64().unwrap() - 2.0).abs() < 1e-6);
        assert!((sections[1]["start_s"].as_f64().unwrap() - 2.0).abs() < 1e-6);
        assert!((sections[1]["end_s"].as_f64().unwrap() - 4.0).abs() < 1e-6);
        assert_eq!(sections[1]["harmony"][0]["symbol"], "G7");
        assert!((sections[1]["harmony"][0]["at_s"].as_f64().unwrap() - 2.0).abs() < 1e-6);

        let autos = val["timeline"]["automations"].as_array().unwrap();
        assert_eq!(autos.len(), 1);
        let wps = autos[0]["waypoints"].as_array().unwrap();
        assert_eq!(wps.len(), 2);
        assert!((wps[0]["time_s"].as_f64().unwrap() - 0.0).abs() < 1e-6);
        assert!((wps[1]["time_s"].as_f64().unwrap() - 2.0).abs() < 1e-6);

        // `performed` exposes lowered tones with seconds, resolved lyric/tags/slur, and gestures
        let tones = val["performed"]["lead"]["tones"].as_array().unwrap();
        assert_eq!(tones.len(), 4);
        assert!((tones[0]["onset_s"].as_f64().unwrap() - 0.0).abs() < 1e-6);
        assert_eq!(tones[0]["lyric"], "hel-");
        assert_eq!(tones[0]["tags"][0], "hel-");
        assert_eq!(tones[0]["slur"], false);
        assert_eq!(tones[1]["lyric"], "-lo");
        assert_eq!(tones[2]["slur"], true);
        assert_eq!(tones[2]["lyric"], "");
        assert_eq!(tones[3]["lyric"], "now");
        assert!((tones[3]["bend_semitones"].as_f64().unwrap() + 0.5).abs() < 1e-6);

        let gestures = val["performed"]["lead"]["gestures"].as_array().unwrap();
        assert!(
            gestures.iter().any(|g| {
                g["kind"] == "pitch_bend"
                    && (g["time_s"].as_f64().unwrap() - 0.0).abs() < 1e-6
                    && (g["semitones"].as_f64().unwrap() + 0.75).abs() < 1e-6
            }),
            "expected performed pitch_bend gesture, got: {gestures:?}"
        );
    }

    #[test]
    fn eval_json_automation_times_run_through_the_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let src_path = tmp.path().join("eval_tail.mz");
        // The form is 8 beats (4 s); the last breakpoint is 4 beats past its end.
        std::fs::write(
            &src_path,
            "piece eval_tail\nmeter 4/4\ntempo 120bpm\nform a:2\npart lead in a : Poly {\n  score { | c4:w | c4:w | }\n}\ntrack t = lead -> synth.studio() -> master\nautomate t.out.gain_db = curve([[0beats, 0.0dB], [8beats, 0.0dB], [12beats, -12.0dB]])\n",
        )
        .unwrap();
        let raw = run_eval(&src_path, true).unwrap();
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let autos = val["timeline"]["automations"].as_array().unwrap();
        assert_eq!(autos.len(), 1, "{autos:?}");
        let wps = autos[0]["waypoints"].as_array().unwrap();
        let last = wps.last().unwrap()["time_s"].as_f64().unwrap();
        assert!((last - 6.0).abs() < 1e-6, "{wps:?}");
        assert!(
            (autos[0]["end_s"].as_f64().unwrap() - 6.0).abs() < 1e-6,
            "{autos:?}"
        );
    }

    #[test]
    fn stems_with_buses_exports_bus_wav_and_wv_alongside_tracks() {
        let tmp = tempfile::tempdir().unwrap();
        let src_path = tmp.path().join("stems_buses.mz");
        let default_dir = tmp.path().join("stems_default");
        let buses_dir = tmp.path().join("stems_buses");
        std::fs::write(
            &src_path,
            r#"
piece stems_buses
tempo 120bpm
meter 4/4
tail 0.25s
form main:1

bus sub_bus = [fx.gain(gain_db = -1.0dB)] -> master

part p = score { | C4:q E4:q G4:q C5:q | }
track lead = p -> synth.studio() -> sub_bus
"#,
        )
        .unwrap();

        let msg_default = run_stems(&src_path, Some(&default_dir)).unwrap();
        assert!(
            msg_default.contains("1 WavPack + WAV"),
            "got: {msg_default}"
        );
        assert!(default_dir.join("lead.wav").is_file());
        assert!(default_dir.join("lead.wv").is_file());
        assert!(!default_dir.join("bus_sub_bus.wav").exists());
        assert!(!default_dir.join("bus_master.wav").exists());

        let msg_buses = run_stems_with_buses(&src_path, Some(&buses_dir), true).unwrap();
        assert!(
            msg_buses.contains("1 track + 2 bus"),
            "expected 1 track + 2 bus stems, got: {msg_buses}"
        );
        for name in ["lead", "bus_sub_bus", "bus_master"] {
            assert!(
                buses_dir.join(format!("{name}.wav")).is_file(),
                "missing {name}.wav"
            );
            assert!(
                buses_dir.join(format!("{name}.wv")).is_file(),
                "missing {name}.wv"
            );
        }
        let lead_len = std::fs::metadata(buses_dir.join("lead.wav")).unwrap().len();
        let sub_len = std::fs::metadata(buses_dir.join("bus_sub_bus.wav"))
            .unwrap()
            .len();
        let master_len = std::fs::metadata(buses_dir.join("bus_master.wav"))
            .unwrap()
            .len();
        assert_eq!(
            lead_len, sub_len,
            "bus stem length must match track stem length"
        );
        assert_eq!(
            lead_len, master_len,
            "master bus stem length must match track stem length"
        );
    }

    #[test]
    fn static_check_reports_performance_diagnostics() {
        let tmp = tempfile::tempdir().unwrap();
        let piece = |with: &str| {
            format!(
                "piece perf_diag\nmeter 4/4\ntempo 120bpm\nform a:1\npart lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with {with}\n}}\ntrack lead_trk = lead -> synth.studio() -> master\n"
            )
        };
        let warn_path = tmp.path().join("perf_warn.mz");
        std::fs::write(&warn_path, piece("pocket(-4ms)")).unwrap();
        let (report, failed) =
            run_check_with_options(&warn_path, &CheckOptions::default()).unwrap();
        assert!(!failed, "{report}");
        assert!(report.contains("warning[W0358]: part `lead`"), "{report}");
        assert!(report.contains("ok: perf_diag"), "{report}");

        let err_path = tmp.path().join("perf_err.mz");
        std::fs::write(&err_path, piece("pocket(-1s)")).unwrap();
        let err = run_check_with_options(&err_path, &CheckOptions::default()).unwrap_err();
        assert!(err.to_string().contains("performance failed"), "{err}");
    }

    #[test]
    fn static_check_surfaces_track_prosody_and_rejects_unknown_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let src_path = tmp.path().join("prosody_warn.mz");
        let source = r#"piece prosody_warn
meter 4/4
tempo 120bpm
key C major
form verse:1
harmony verse = | Cmaj7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:e d5:e e5:e f5:e r:h | }
  lyrics "a-lone a-gain"
}

track vocal_trk = lead_vox -> vocal.synth() -> master

check vocal_trk: prosody(max_phrase = 5.0s)
"#;
        // A check on a target that does not exist is a compile error.
        let typo_path = tmp.path().join("typo_target.mz");
        std::fs::write(
            &typo_path,
            format!("{source}check missing_trk: prosody(max_phrase = 5.0s)\n"),
        )
        .unwrap();
        assert!(run_check_with_options(&typo_path, &CheckOptions::default()).is_err());
        std::fs::write(&src_path, source).unwrap();

        let (report, failed) = run_check_with_options(&src_path, &CheckOptions::default()).unwrap();
        assert!(
            !failed,
            "warnings must not cause non-zero check failure; report:\n{report}"
        );
        assert!(
            report.contains("warning[check:prosody.stress_meter]: target `vocal_trk`"),
            "expected track-named prosody stress warning in check output, got:\n{report}"
        );
        assert!(
            report.contains("ok: prosody_warn"),
            "expected summary line alongside warnings, got:\n{report}"
        );
    }

    #[test]
    fn vocal_synth_requests_merge_partial_vibrato_without_cross_section_bleed_and_read_std_seed() {
        let std_vocals = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../std/vocals.mz")
            .canonicalize()
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let src_path = tmp.path().join("vocal_partial_vib.mz");
        std::fs::write(
            &src_path,
            format!(
                r#"piece vocal_partial_vib
use "{}" as vocals
meter 4/4
tempo 120bpm
key C major
form verse:1 bridge:1 chorus:1
harmony verse = | Cmaj7 |
harmony bridge = | Am7 |
harmony chorus = | G7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {{
  score {{ | c5:h d5:h | }}
  lyrics "hold on"
}}

part lead_vox in bridge : Vocal(voice = "alto_warm", mode = Melody) {{
  score {{ | e5:h f5:h | }}
  lyrics "stay warm"
  with {{ vibrato_depth: 40c }}
}}

part lead_vox in chorus : Vocal(voice = "alto_warm", mode = Melody) {{
  score {{ | g5:h a5:h | }}
  lyrics "fly high"
  with vibrato(rate = 6.2Hz, depth = 48c, delay = 110ms)
}}

let seeded_pat = vocals.seed(score {{ | c5:h d5:h | }}, 9001)
part seeded_vox in verse : Vocal(voice = "alto_warm", mode = Melody) = seeded_pat

track vocal = lead_vox -> vocal.synth(vibrato_rate = 5.0Hz) -> master
track seeded = seeded_vox -> vocal.synth(seed = 42) -> master
"#,
                std_vocals.display()
            ),
        )
        .unwrap();

        let ws = compile_or_report(&src_path).unwrap();
        let topo = ensure_renderable_topology(&ws);
        let total_frames = total_piece_frames(&topo, DEFAULT_SAMPLE_RATE);

        let vocal_tr = topo.tracks.iter().find(|t| t.track_id == "vocal").unwrap();
        let vocal_dev = topo
            .devices
            .iter()
            .find(|d| Some(d.node_id) == vocal_tr.instrument_node)
            .unwrap();
        let lead_part = &ws.parts["lead_vox"];
        let lead_perf = ws.part_performance.get("lead_vox");
        let lead_performed = lower_part_performed(lead_part, lead_perf, &topo.spine).unwrap();

        let reqs = build_vocal_synth_requests(
            &ws,
            "lead_vox",
            Some(vocal_dev),
            &lead_performed.tones,
            DEFAULT_SAMPLE_RATE,
            total_frames,
        )
        .unwrap();
        assert_eq!(reqs.len(), 1);
        let notes = &reqs[0].notes;
        assert_eq!(notes.len(), 6);

        // Verse (notes 0..2): inherits device vibrato_rate=5.0Hz + default depth/delay; NO chorus bleed!
        for n in &notes[0..2] {
            assert!(
                (n.vibrato_rate_hz - 5.0).abs() < 1e-4,
                "verse rate={}",
                n.vibrato_rate_hz
            );
            assert!(
                (n.vibrato_depth_cents - DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS).abs() < 1e-3,
                "chorus vibrato bled into verse: depth={}",
                n.vibrato_depth_cents
            );
            assert!(
                (n.vibrato_delay_s - DEFAULT_VOCAL_VIBRATO_DELAY_S).abs() < 1e-4,
                "chorus vibrato bled into verse: delay={}",
                n.vibrato_delay_s
            );
        }

        // Bridge (notes 2..4): partial `with { vibrato_depth: 40c }` merges over device rate=5.0Hz & default delay
        for n in &notes[2..4] {
            assert!(
                (n.vibrato_rate_hz - 5.0).abs() < 1e-4,
                "bridge rate={}",
                n.vibrato_rate_hz
            );
            assert!(
                (n.vibrato_depth_cents - 40.0).abs() < 1e-3,
                "bridge depth={}",
                n.vibrato_depth_cents
            );
            assert!(
                (n.vibrato_delay_s - DEFAULT_VOCAL_VIBRATO_DELAY_S).abs() < 1e-4,
                "bridge delay={}",
                n.vibrato_delay_s
            );
        }

        // Chorus (notes 4..6): explicit full vibrato
        for n in &notes[4..6] {
            assert!((n.vibrato_rate_hz - 6.2).abs() < 1e-4);
            assert!((n.vibrato_depth_cents - 48.0).abs() < 1e-3);
            assert!((n.vibrato_delay_s - 0.11).abs() < 1e-4);
        }

        // `std/vocals.mz::seed(pat, 9001)` overrides device seed=42 cleanly
        let seeded_tr = topo.tracks.iter().find(|t| t.track_id == "seeded").unwrap();
        let seeded_dev = topo
            .devices
            .iter()
            .find(|d| Some(d.node_id) == seeded_tr.instrument_node)
            .unwrap();
        let seeded_part = &ws.parts["seeded_vox"];
        let seeded_perf = ws.part_performance.get("seeded_vox");
        let seeded_performed = lower_part_performed(seeded_part, seeded_perf, &topo.spine).unwrap();
        let seeded_reqs = build_vocal_synth_requests(
            &ws,
            "seeded_vox",
            Some(seeded_dev),
            &seeded_performed.tones,
            DEFAULT_SAMPLE_RATE,
            total_frames,
        )
        .unwrap();
        assert_eq!(seeded_reqs.len(), 1);
        assert_eq!(seeded_reqs[0].seed, Some(9001));
    }

    #[test]
    fn vocal_fallback_warning_reports_unconfigured_and_explicit_builtin_backends() {
        use muz_plugins::vocal_runner::{VocalBackend, VocalBackendOrigin, VocalSource};

        let builtin_out = VocalRenderOutput {
            sample_rate: DEFAULT_SAMPLE_RATE,
            left: vec![0.0; 128],
            right: vec![0.0; 128],
            cache_hit: false,
            audio_path: None,
            phrases: Vec::new(),
            source: VocalSource::BuiltinFormant,
        };
        let ext_out = VocalRenderOutput {
            sample_rate: DEFAULT_SAMPLE_RATE,
            left: vec![0.0; 128],
            right: vec![0.0; 128],
            cache_hit: false,
            audio_path: None,
            phrases: Vec::new(),
            source: VocalSource::ExternalBackend,
        };

        let unconfigured = VocalBackendResolution {
            backend: VocalBackend::Builtin,
            origin: VocalBackendOrigin::UnconfiguredFallback {
                checked_config: Some(PathBuf::from("/tmp/empty-cfg/mz/vocals.json")),
            },
        };
        let warn_msg = format_vocal_fallback_warning("lead_vox", &unconfigured, &builtin_out, true)
            .expect("unconfigured lyric vocal fallback must warn");
        assert!(warn_msg.contains("warning[vocal]"), "got: {warn_msg}");
        assert!(warn_msg.contains("lead_vox"), "got: {warn_msg}");
        assert!(
            warn_msg.contains("/tmp/empty-cfg/mz/vocals.json"),
            "got: {warn_msg}"
        );
        assert!(warn_msg.contains("MZ_VOCAL_BACKEND"), "got: {warn_msg}");
        assert!(
            format_vocal_fallback_warning("lead_vox", &unconfigured, &builtin_out, false).is_none(),
            "lyric-less vocal part must not emit unconfigured fallback warning"
        );
        // Smoke-check the stderr emitter helper itself
        emit_vocal_fallback_warning("lead_vox", &unconfigured, &builtin_out, true);

        let explicit_builtin = VocalBackendResolution {
            backend: VocalBackend::Builtin,
            origin: VocalBackendOrigin::EnvBuiltin,
        };
        let explicit_msg =
            format_vocal_fallback_warning("lead_vox", &explicit_builtin, &builtin_out, true)
                .expect("explicit builtin lyric vocal should emit notice");
        assert!(
            explicit_msg.contains("explicit builtin backend"),
            "got: {explicit_msg}"
        );

        let external = VocalBackendResolution {
            backend: VocalBackend::Builtin,
            origin: VocalBackendOrigin::EnvCommand,
        };
        assert!(
            format_vocal_fallback_warning("lead_vox", &external, &ext_out, true).is_none(),
            "external vocal render must not emit fallback warning"
        );
    }

    #[test]
    fn staging_a_parameter_resolves_it_first_and_records_the_target_file() {
        let tmp = tempfile::tempdir().unwrap();
        let piece = tmp.path().join("piece.mz");
        std::fs::write(
            &piece,
            "piece stage_probe\nmeter 4/4\ntempo 120bpm\nform a:1\n\
part lead in a : Poly { score { | c4:w | } }\n\
part pad in a : Poly { score { | e4:w | } }\n\
track lead_trk = lead -> synth.studio() -> band @ -3dB\n\
track pad_trk = pad -> synth.studio() -> band @ -3dB\n\
bus band = [fx.comp(ratio = 2)] -> master @ -1dB\n",
        )
        .unwrap();
        // Hyphen-leading values parse as numbers, not flags.
        assert!(
            Cli::try_parse_from([
                "mz",
                "stage",
                "piece.mz",
                "--summary",
                "s",
                "--node",
                "lead_trk",
                "--param",
                "gain_db",
                "--from",
                "-3",
                "--to",
                "-6",
            ])
            .is_ok()
        );
        let op = |node: &str, param: &str, from: f32, to: f32| ParamOverrideOp {
            node_path: node.into(),
            param: ParamIdx(0),
            param_id: param.into(),
            from_value: from,
            to_value: to,
        };
        let target = collab_target_file(&piece);
        assert_eq!(target.as_deref(), Some("piece.mz"));
        let stage =
            |op, ack: Vec<String>| run_stage_param(tmp.path(), "s".into(), op, target.clone(), ack);
        // Unknown device, stale source value and an unacknowledged shared bus are refused now.
        let err = stage(op("lead_trk.nowhere", "ratio", 2.0, 3.0), vec![]).unwrap_err();
        assert!(err.to_string().starts_with("store.param_anchor"), "{err:#}");
        let err = stage(op("lead_trk", "gain_db", -1.0, -6.0), vec![]).unwrap_err();
        assert!(err.to_string().contains("staged from"), "{err:#}");
        let err = stage(op("band", "gain_db", -1.0, -2.0), vec![]).unwrap_err();
        assert!(err.to_string().contains("shared"), "{err:#}");
        let store = CollaborationStore::open(tmp.path()).unwrap();
        assert!(store.list_changes().unwrap().is_empty());

        stage(op("band", "gain_db", -1.0, -2.0), vec!["band".into()]).unwrap();
        stage(op("lead_trk", "gain_db", -3.0, -6.0), vec![]).unwrap();
        let staged = store.list_changes().unwrap();
        assert_eq!(staged.len(), 2);
        assert!(
            staged
                .iter()
                .all(|c| c.target_file.as_deref() == Some("piece.mz"))
        );
    }

    #[test]
    fn dawproject_export_writes_the_bundle_with_stems_and_the_smf_adapter() {
        let tmp = tempfile::tempdir().unwrap();
        let piece = tmp.path().join("piece.mz");
        std::fs::write(
            &piece,
            "piece export_probe\nmeter 4/4\ntempo 120bpm\nform a:1\n\
part lead in a : Poly { score { | c4:q e4:q g4:h | } }\n\
track lead_trk = lead -> synth.studio() -> master @ -3dB\n",
        )
        .unwrap();
        let bundle = tmp.path().join("out/piece.dawproject");
        run_dawproject(&piece, &bundle, false, true).unwrap();
        // Zip entry names are stored uncompressed in the archive's headers.
        let bytes = std::fs::read(&bundle).unwrap();
        let has = |name: &[u8]| bytes.windows(name.len()).any(|w| w == name);
        assert!(bytes.starts_with(b"PK"));
        assert!(has(b"project.xml"));
        assert!(has(b".wav"), "stems are embedded");

        let mid = tmp.path().join("out/piece.mid");
        run_dawproject(&piece, &mid, false, false).unwrap();
        assert!(std::fs::read(&mid).unwrap().starts_with(b"MThd"));
        assert!(run_dawproject(&piece, &mid, false, true).is_err());
    }
}
