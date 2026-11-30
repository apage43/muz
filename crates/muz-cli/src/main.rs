use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use muz_gates::{
    AudioMeasurements, attach_baseline_deltas, evaluate_acoustic_gates, evaluate_static_gates,
};
use muz_graph::GraphExecutor;
use muz_interchange::{InterchangeError, export_dawproject, export_smf};
use muz_kernels::{
    builtin_device_specs, instantiate_kernel, write_wav_stereo, write_wavpack_stereo,
};
use muz_perform::{PerformedTone, allocate_voices, lower_part, lower_to_gestures};
use muz_plugins::synthesize_vocals;
use muz_proto::{VocalNoteSegment, VocalSynthRequest};
use muz_rt::AudioKernel;
use muz_score::{CompiledWorkspace, ScoreEvent, compile_target};
use muz_syntax::format_source;
use muz_types::{
    AudioEdge, BusBinding, DeviceCategory, DeviceInstanceSpec, DeviceSpec, Diagnostic,
    DiagnosticSeverity, FidelitySeverity, GateMetric, GateSeverity, NodeId, SessionTopology,
    TrackBinding, VoiceMode,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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
    /// Typecheck, unit-check, and verify prosody/assets on a `.mz` piece or single part
    Check { path: PathBuf },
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
    },
    /// Export or warm bounded WavPack stems
    Stems {
        path: PathBuf,
        #[arg(short, long)]
        out_dir: Option<PathBuf>,
    },
    /// Run static and acoustic verification gates with optional baseline delta comparison
    Gate {
        path: PathBuf,
        #[arg(long)]
        section: Option<String>,
        #[arg(long)]
        baseline: Option<PathBuf>,
        #[arg(long)]
        save_baseline: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Export full-fidelity DAWProject bundle (or `.mid` SMF adapter)
    Dawproject {
        path: PathBuf,
        #[arg(short, long)]
        out: PathBuf,
        #[arg(long)]
        strict: bool,
    },
    /// Synthesize or warm cached vocal renders via configured JSON-stdio backend
    Vocals {
        path: PathBuf,
        #[arg(short, long)]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        fresh: bool,
    },
    /// Launch `mz desk` companion UI (or run headless `--check-render` verification)
    Desk {
        path: Option<PathBuf>,
        #[arg(long)]
        check_render: Option<PathBuf>,
        #[arg(long)]
        silent: bool,
    },
    /// Inspect or record `.muzdesk/notes/` entries
    Note { path: Option<PathBuf> },
    /// Inspect or create `.muzdesk/requests/` A/B listening checkpoints
    Request { path: Option<PathBuf> },
    /// Apply a staged `.muzdesk/changes/<ulid>.toml` override cleanly via CAS guard
    Apply { change_ulid: String },
    /// Read bundled `mz` language and stdlib documentation topics
    Docs { topic: Option<String> },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Check { path } => {
            let summary = run_check(&path)?;
            println!("{summary}");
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
            fresh: _,
            preview,
        } => {
            let msg = run_render(&path, out.as_deref(), section.as_deref(), preview)?;
            println!("{msg}");
        }
        Command::Stems { path, out_dir } => {
            let msg = run_stems(&path, out_dir.as_deref())?;
            println!("{msg}");
        }
        Command::Gate {
            path,
            section,
            baseline,
            save_baseline,
            json,
        } => {
            let (report, failed) = run_gate(
                &path,
                section.as_deref(),
                baseline.as_deref(),
                save_baseline.as_deref(),
                json,
            )?;
            println!("{report}");
            if failed {
                bail!("one or more verification gates failed");
            }
        }
        Command::Dawproject { path, out, strict } => {
            let msg = run_dawproject(&path, &out, strict)?;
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
        Command::Docs { topic } => {
            let doc = run_docs(topic.as_deref())?;
            println!("{doc}");
        }
        other => {
            bail!("subcommand not yet wired in wave 1A front-end: {other:?}");
        }
    }
    Ok(())
}

pub fn run_check(path: &Path) -> Result<String> {
    let ws = compile_or_report(path)?;
    let mut performed_map = BTreeMap::new();
    for (part_id, part) in &ws.parts {
        let tones = lower_part(part, &ws.topology.spine)
            .map_err(|e| anyhow::anyhow!("lowering part `{part_id}` failed: {e}"))?;
        let allocs = allocate_voices(&tones);
        performed_map.insert(part_id.clone(), (tones, allocs));
    }
    let static_metrics = evaluate_static_gates(
        &ws.topology.gates,
        &ws.parts,
        &performed_map,
        &ws.topology.spine,
    );
    let failures: Vec<&GateMetric> = static_metrics
        .iter()
        .filter(|m| m.severity == GateSeverity::Fail)
        .collect();
    if !failures.is_empty() {
        for f in &failures {
            eprintln!(
                "error[gate:{}]: target `{}` failed static check (value={:.3}, threshold={:?})",
                f.gate_id, f.target, f.value, f.threshold
            );
        }
        bail!("static verification failed with {} gate error(s)", failures.len());
    }
    let total_voicings: usize = ws.parts.values().map(|p| p.events.len()).sum();
    Ok(format!(
        "ok: {} ({} file{}, {} sections, {} parts, {} voicings, {} patches, {} tracks, {} gates)",
        ws.topology.piece_name,
        ws.loaded_files.len(),
        if ws.loaded_files.len() == 1 { "" } else { "s" },
        ws.topology.spine.sections.len(),
        ws.parts.len(),
        total_voicings,
        ws.patches.len(),
        ws.topology.tracks.len(),
        ws.topology.gates.len(),
    ))
}

const DEFAULT_SAMPLE_RATE: u32 = 48_000;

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
                    audio_in_channels: if cat == DeviceCategory::Instrument { 0 } else { 2 },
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
            });
            topo.buses.push(BusBinding {
                bus_id: "master".to_owned(),
                node_id: id,
                insert_nodes: Vec::new(),
                output_bus: None,
                gain_db: 0.0,
            });
            id
        };

        for part_id in ws.parts.keys() {
            let inst_id = NodeId(next_id);
            next_id += 1;
            let is_drum = part_id.contains("drum");
            let type_id = if is_drum { "synth.drums" } else { "synth.studio" };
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
            });
        }
    }
    topo
}

pub fn run_render(
    path: &Path,
    out: Option<&Path>,
    section: Option<&str>,
    preview: bool,
) -> Result<String> {
    let ws = compile_or_report(path)?;
    let topo = ensure_renderable_topology(&ws);
    let out_path = out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(format!("{}.wav", topo.piece_name)));
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let mut lowered_by_inst: BTreeMap<NodeId, (Vec<PerformedTone>, Vec<(u16, bool)>)> =
        BTreeMap::new();
    for tr in &topo.tracks {
        if tr.mute {
            continue;
        }
        if let (Some(part_id), Some(inst_node)) = (&tr.part_id, tr.instrument_node)
            && let Some(part) = ws.parts.get(part_id)
        {
            let tones = lower_part(part, &topo.spine)
                .map_err(|e| anyhow::anyhow!("lowering part `{part_id}` failed: {e}"))?;
            let allocs = allocate_voices(&tones);
            lowered_by_inst.insert(inst_node, (tones, allocs));
        }
    }

    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    for dev in &topo.devices {
        let mut k = instantiate_kernel(dev, DEFAULT_SAMPLE_RATE);
        k.reset(DEFAULT_SAMPLE_RATE);
        kernels.insert(dev.node_id, k);
    }

    let mut executor = GraphExecutor::new(&topo, kernels)
        .map_err(|e| anyhow::anyhow!("graph compilation failed: {e:?}"))?;

    let (start_frame, render_frames) = if let Some(sec_id) = section {
        let plan = executor
            .graph()
            .plan_section_render(&topo.spine, sec_id, DEFAULT_SAMPLE_RATE, preview)
            .map_err(|e| anyhow::anyhow!("section `{sec_id}` render planning failed: {e:?}"))?;
        if plan.render_from_frame < plan.start_frame {
            let pre_frames = (plan.start_frame - plan.render_from_frame) as usize;
            let _ = executor.render(
                &topo.spine,
                DEFAULT_SAMPLE_RATE,
                plan.render_from_frame,
                pre_frames,
                |node_id, slice| {
                    let (tones, allocs) = lowered_by_inst
                        .get(&node_id)
                        .map_or((&[][..], &[][..]), |(t, a)| (t.as_slice(), a.as_slice()));
                    lower_to_gestures(
                        tones,
                        allocs,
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
        }
        (
            plan.start_frame,
            plan.end_frame.saturating_sub(plan.start_frame) as usize,
        )
    } else {
        let end_tick = topo
            .spine
            .sections
            .last()
            .map_or(muz_types::ScoreTick::ZERO, |s| s.span.end);
        let tail_seconds = 0.25;
        let total_seconds = topo.spine.ticks_to_seconds(end_tick).0 + tail_seconds;
        let total_frames = ((total_seconds * DEFAULT_SAMPLE_RATE as f64).ceil() as usize).max(256);
        (0, total_frames)
    };

    let (left, right) = executor.render(
        &topo.spine,
        DEFAULT_SAMPLE_RATE,
        start_frame,
        render_frames,
        |node_id, slice| {
            let (tones, allocs) = lowered_by_inst
                .get(&node_id)
                .map_or((&[][..], &[][..]), |(t, a)| (t.as_slice(), a.as_slice()));
            lower_to_gestures(
                tones,
                allocs,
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
    let ws = compile_or_report(path)?;
    let topo = ensure_renderable_topology(&ws);
    let stems_dir = out_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ws.root_dir.join("stems"));
    std::fs::create_dir_all(&stems_dir)?;

    let mut lowered_by_inst: BTreeMap<NodeId, (Vec<PerformedTone>, Vec<(u16, bool)>)> =
        BTreeMap::new();
    for tr in &topo.tracks {
        if tr.mute {
            continue;
        }
        if let (Some(part_id), Some(inst_node)) = (&tr.part_id, tr.instrument_node)
            && let Some(part) = ws.parts.get(part_id)
        {
            let tones = lower_part(part, &topo.spine)
                .map_err(|e| anyhow::anyhow!("lowering part `{part_id}` failed: {e}"))?;
            let allocs = allocate_voices(&tones);
            lowered_by_inst.insert(inst_node, (tones, allocs));
        }
    }

    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    for dev in &topo.devices {
        let mut k = instantiate_kernel(dev, DEFAULT_SAMPLE_RATE);
        k.reset(DEFAULT_SAMPLE_RATE);
        kernels.insert(dev.node_id, k);
    }

    let mut executor = GraphExecutor::new(&topo, kernels)
        .map_err(|e| anyhow::anyhow!("graph compilation failed: {e:?}"))?;
    let end_tick = topo
        .spine
        .sections
        .last()
        .map_or(muz_types::ScoreTick::ZERO, |s| s.span.end);
    let total_frames =
        (((topo.spine.ticks_to_seconds(end_tick).0 + 0.25) * DEFAULT_SAMPLE_RATE as f64).ceil()
            as usize)
            .max(256);

    let mut stems = BTreeMap::new();
    let _ = executor.render(
        &topo.spine,
        DEFAULT_SAMPLE_RATE,
        0,
        total_frames,
        |node_id, slice| {
            let (tones, allocs) = lowered_by_inst
                .get(&node_id)
                .map_or((&[][..], &[][..]), |(t, a)| (t.as_slice(), a.as_slice()));
            lower_to_gestures(
                tones,
                allocs,
                &topo.automations,
                Some(node_id),
                &topo.spine,
                DEFAULT_SAMPLE_RATE,
                slice.start_frame,
                slice.frames,
            )
        },
        Some(&mut stems),
    );

    for (track_id, (l, r)) in &stems {
        let wv_path = stems_dir.join(format!("{track_id}.wv"));
        write_wavpack_stereo(&wv_path, DEFAULT_SAMPLE_RATE, l, r)?;
        let wav_path = stems_dir.join(format!("{track_id}.wav"));
        write_wav_stereo(&wav_path, DEFAULT_SAMPLE_RATE, l, r)?;
    }

    Ok(format!(
        "exported {} WavPack + WAV stem(s) to {}",
        stems.len(),
        stems_dir.display()
    ))
}

pub fn run_gate(
    path: &Path,
    section: Option<&str>,
    baseline_path: Option<&Path>,
    save_baseline_path: Option<&Path>,
    json: bool,
) -> Result<(String, bool)> {
    let ws = compile_or_report(path)?;
    let topo = ensure_renderable_topology(&ws);

    let mut performed_by_part = BTreeMap::new();
    for (part_id, part) in &ws.parts {
        let tones = lower_part(part, &topo.spine)
            .map_err(|e| anyhow::anyhow!("lowering part `{part_id}` failed: {e}"))?;
        let allocs = allocate_voices(&tones);
        performed_by_part.insert(part_id.clone(), (tones, allocs));
    }

    let mut metrics =
        evaluate_static_gates(&topo.gates, &ws.parts, &performed_by_part, &topo.spine);

    // Render master + stems for acoustic measurements
    let mut lowered_by_inst: BTreeMap<NodeId, (Vec<PerformedTone>, Vec<(u16, bool)>)> =
        BTreeMap::new();
    for tr in &topo.tracks {
        if tr.mute {
            continue;
        }
        if let (Some(part_id), Some(inst_node)) = (&tr.part_id, tr.instrument_node)
            && let Some(pair) = performed_by_part.get(part_id)
        {
            lowered_by_inst.insert(inst_node, pair.clone());
        }
    }

    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    for dev in &topo.devices {
        let mut k = instantiate_kernel(dev, DEFAULT_SAMPLE_RATE);
        k.reset(DEFAULT_SAMPLE_RATE);
        kernels.insert(dev.node_id, k);
    }
    let mut executor = GraphExecutor::new(&topo, kernels)
        .map_err(|e| anyhow::anyhow!("graph compilation failed: {e:?}"))?;

    let (start_frame, render_frames) = if let Some(sec_id) = section {
        let plan = executor
            .graph()
            .plan_section_render(&topo.spine, sec_id, DEFAULT_SAMPLE_RATE, false)
            .map_err(|e| anyhow::anyhow!("section `{sec_id}` render planning failed: {e:?}"))?;
        if plan.render_from_frame < plan.start_frame {
            let pre_frames = (plan.start_frame - plan.render_from_frame) as usize;
            let _ = executor.render(
                &topo.spine,
                DEFAULT_SAMPLE_RATE,
                plan.render_from_frame,
                pre_frames,
                |node_id, slice| {
                    let (tones, allocs) = lowered_by_inst
                        .get(&node_id)
                        .map_or((&[][..], &[][..]), |(t, a)| (t.as_slice(), a.as_slice()));
                    lower_to_gestures(
                        tones,
                        allocs,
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
        }
        (
            plan.start_frame,
            plan.end_frame.saturating_sub(plan.start_frame) as usize,
        )
    } else {
        let end_tick = topo
            .spine
            .sections
            .last()
            .map_or(muz_types::ScoreTick::ZERO, |s| s.span.end);
        let total_frames = (((topo.spine.ticks_to_seconds(end_tick).0 + 0.25)
            * DEFAULT_SAMPLE_RATE as f64)
            .ceil() as usize)
            .max(256);
        (0, total_frames)
    };

    let mut stems = BTreeMap::new();
    let (master_l, master_r) = executor.render(
        &topo.spine,
        DEFAULT_SAMPLE_RATE,
        start_frame,
        render_frames,
        |node_id, slice| {
            let (tones, allocs) = lowered_by_inst
                .get(&node_id)
                .map_or((&[][..], &[][..]), |(t, a)| (t.as_slice(), a.as_slice()));
            lower_to_gestures(
                tones,
                allocs,
                &topo.automations,
                Some(node_id),
                &topo.spine,
                DEFAULT_SAMPLE_RATE,
                slice.start_frame,
                slice.frames,
            )
        },
        Some(&mut stems),
    );

    metrics.extend(evaluate_acoustic_gates(
        &topo.gates,
        "master",
        section,
        &master_l,
        &master_r,
        DEFAULT_SAMPLE_RATE,
        None,
    ));
    for (track_id, (sl, sr)) in &stems {
        metrics.extend(evaluate_acoustic_gates(
            &topo.gates,
            track_id,
            section,
            sl,
            sr,
            DEFAULT_SAMPLE_RATE,
            None,
        ));
    }

    // Always append core master acoustic telemetry rows so engineers have full visibility
    let meas = AudioMeasurements::new(&master_l, &master_r, DEFAULT_SAMPLE_RATE);
    let info_row = |gate_id: &str, value: f64| GateMetric {
        gate_id: gate_id.to_owned(),
        target: "master".to_owned(),
        section: section.map(str::to_owned),
        value,
        baseline_delta: None,
        threshold: None,
        severity: GateSeverity::Info,
    };
    for (gid, val) in [
        ("telemetry.lufs", meas.integrated_lufs),
        ("telemetry.lra", meas.lra_lu),
        ("telemetry.true_peak_dbtp", meas.true_peak_dbtp),
        ("telemetry.crest_db", meas.crest_db),
        ("telemetry.ltas_2k_4k_db", meas.ltas_band_db(2_000.0, 4_000.0)),
        ("telemetry.ltas_4k_8k_db", meas.ltas_band_db(4_000.0, 8_000.0)),
        ("telemetry.ltas_8k_16k_db", meas.ltas_band_db(8_000.0, 16_000.0)),
        ("telemetry.mid_side_db", meas.mid_side_db),
        ("telemetry.sub_150hz_corr", meas.sub_mono_correlation(150.0)),
    ] {
        if !metrics.iter().any(|m| m.target == "master" && m.gate_id == gid) {
            metrics.push(info_row(gid, val));
        }
    }

    // Clamp non-finite telemetry/gate values (e.g. +inf Mid/Side on dual-mono mixes)
    // so JSON baselines serialize as finite numbers rather than `null`.
    for m in &mut metrics {
        m.value = sanitize_json_f64(m.value);
        m.threshold = m.threshold.map(sanitize_json_f64);
    }

    if let Some(bp) = baseline_path {
        let raw = std::fs::read_to_string(bp)
            .with_context(|| format!("failed reading baseline `{}`", bp.display()))?;
        let prev: Vec<GateMetric> = serde_json::from_str(&raw)?;
        attach_baseline_deltas(&mut metrics, &prev);
        for m in &mut metrics {
            m.baseline_delta = m.baseline_delta.map(sanitize_json_f64);
        }
    }

    if let Some(sp) = save_baseline_path {
        if let Some(parent) = sp.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(sp, serde_json::to_string_pretty(&metrics)?)?;
    }

    let failed = metrics.iter().any(|m| m.severity == GateSeverity::Fail);
    if json {
        return Ok((serde_json::to_string_pretty(&metrics)?, failed));
    }

    let mut table = String::new();
    table.push_str(&format!(
        "gate report: {} (section: {})\n",
        topo.piece_name,
        section.unwrap_or("full")
    ));
    table.push_str("| Status | Target | Gate | Value | Delta | Threshold |\n");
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

pub fn run_dawproject(path: &Path, out: &Path, strict: bool) -> Result<String> {
    let ws = compile_or_report(path)?;
    let topo = ensure_renderable_topology(&ws);
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let is_smf = out.extension().is_some_and(|e| e == "mid" || e == "midi");
    let res = if is_smf {
        export_smf(&topo, &ws.parts, out, strict)
    } else {
        let empty_stems = BTreeMap::new();
        export_dawproject(&topo, &ws.parts, &empty_stems, out, strict)
    };

    match res {
        Ok(report) => Ok(format!(
            "exported `{}` -> {} (strict={}, {} fidelity record(s))",
            topo.piece_name,
            out.display(),
            strict,
            report.issues.len()
        )),
        Err(InterchangeError::StrictFidelityRejected(report)) => {
            let mut non_exact = 0usize;
            for issue in &report.issues {
                if issue.severity != FidelitySeverity::Exact {
                    non_exact += 1;
                    eprintln!(
                        "fidelity[{:?}:{}]: {}",
                        issue.severity, issue.code, issue.node_path
                    );
                }
            }
            bail!("`--strict` interchange rejected {non_exact} non-exact fidelity issue(s)");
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

pub fn run_vocals(path: &Path, out_dir: Option<&Path>, fresh: bool) -> Result<String> {
    use sha2::{Digest, Sha256};

    let ws = compile_or_report(path)?;
    let vocals_dir = out_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ws.root_dir.join("vocals"));
    std::fs::create_dir_all(&vocals_dir)?;

    let end_tick = ws
        .topology
        .spine
        .sections
        .last()
        .map_or(muz_types::ScoreTick::ZERO, |s| s.span.end);
    let total_frames = (((ws.topology.spine.ticks_to_seconds(end_tick).0 + 0.25)
        * DEFAULT_SAMPLE_RATE as f64)
        .ceil() as u64)
        .max(256);

    let mut rendered_count = 0usize;
    for (part_id, part) in &ws.parts {
        let voice_id = match ws.part_voice_modes.get(part_id) {
            Some(VoiceMode::Vocal { voice, .. }) => voice.clone(),
            _ if !part.syllables.is_empty() => "default_vocal".to_owned(),
            _ => continue,
        };
        let tones = lower_part(part, &ws.topology.spine)
            .map_err(|e| anyhow::anyhow!("lowering vocal part `{part_id}` failed: {e}"))?;

        let mut notes = Vec::with_capacity(tones.len());
        let mut prev_by_id = BTreeMap::new();
        for t in &tones {
            prev_by_id.insert(t.tone_id, t.pitch_midi);
        }
        for t in &tones {
            let (glide_from_midi, glide_s) = match t.tie_from {
                Some(tf) => (prev_by_id.get(&tf.prev_tone).copied(), tf.glide.0),
                None => (None, 0.0),
            };
            notes.push(VocalNoteSegment {
                onset_s: t.onset.0,
                release_s: t.release.0,
                pitch_midi: t.pitch_midi,
                glide_from_midi,
                glide_s,
                phones: if t.phones.is_empty() {
                    vec!["AH1".to_owned()]
                } else {
                    t.phones.clone()
                },
                vibrato_rate_hz: 5.4,
                vibrato_depth_cents: 28.0,
                vibrato_delay_s: 0.20,
            });
        }

        let mut hasher = Sha256::new();
        hasher.update(voice_id.as_bytes());
        hasher.update(DEFAULT_SAMPLE_RATE.to_le_bytes());
        hasher.update(total_frames.to_le_bytes());
        hasher.update(serde_json::to_vec(&notes)?);
        let request_digest = format!("{:x}", hasher.finalize());

        let req = VocalSynthRequest {
            request_digest,
            voice_id: voice_id.clone(),
            sample_rate: DEFAULT_SAMPLE_RATE,
            total_frames,
            notes,
        };
        let out = synthesize_vocals(&req, None, fresh)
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
    const PLAN: &str = include_str!("../../../docs/implementation-plan.md");
    const FRICTION: &str = include_str!("../../../docs/composer-friction.md");

    let key = topic.unwrap_or("index").trim().to_ascii_lowercase();
    match key.as_str() {
        "" | "index" | "readme" => Ok(format!(
            "{INDEX}\n\nAvailable `mz docs <topic>` topics: index, lang, gates, desk, architecture, plan, friction"
        )),
        "lang" | "language" | "language-reference" | "syntax" => Ok(LANG.to_owned()),
        "gates" | "cli" | "cli-and-gates" => Ok(GATES.to_owned()),
        "desk" | "collab" | "desk-and-collaboration" => Ok(DESK.to_owned()),
        "arch" | "architecture" => Ok(ARCH.to_owned()),
        "plan" | "implementation-plan" => Ok(PLAN.to_owned()),
        "friction" | "composer-friction" => Ok(FRICTION.to_owned()),
        other => bail!(
            "unknown docs topic `{other}` (expected one of: index, lang, gates, desk, architecture, plan, friction)"
        ),
    }
}

pub fn run_eval(path: &Path, json: bool) -> Result<String> {
    let ws = compile_or_report(path)?;
    if json {
        let payload = serde_json::json!({
            "piece": ws.topology.piece_name,
            "loaded_files": ws.loaded_files,
            "topology": ws.topology,
            "parts": ws.parts,
        });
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
            bail!(
                "unformatted `.mz` file(s):\n  {}",
                unformatted.join("\n  ")
            );
        }
        return Ok(format!("ok: {} `.mz` file(s) canonically formatted", mz_files.len()));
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
        Ok(ws) => Ok(ws),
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

        // Isolated `mz check bass.mz` succeeds right beside broken sibling!
        let check_msg = run_check(&bass).unwrap();
        assert!(check_msg.starts_with("ok: cli_demo"));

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
        let render_msg = run_render(&bass, Some(&wav_path), None, false).unwrap();
        assert!(render_msg.contains("rendered `cli_demo`"));
        let reader = hound::WavReader::open(&wav_path).unwrap();
        assert_eq!(reader.spec().sample_rate, 48_000);
        assert_eq!(reader.spec().channels, 2);
        let samples: Vec<f32> = reader.into_samples::<f32>().map(|s| s.unwrap()).collect();
        let peak = samples.iter().fold(0.0_f32, |acc, &x| acc.max(x.abs()));
        assert!(peak > 0.01, "expected audible WAV output, got peak={peak}");

        // Dual-mono `mz gate --save-baseline` -> `--baseline` roundtrips cleanly with +0.00 deltas!
        let baseline_json = dir.path().join("baseline.json");
        let (rep1, failed1) =
            run_gate(&bass, None, None, Some(&baseline_json), false).unwrap();
        assert!(!failed1);
        assert!(rep1.contains("telemetry.mid_side_db"));
        let (rep2, failed2) =
            run_gate(&bass, None, Some(&baseline_json), None, false).unwrap();
        assert!(!failed2);
        assert!(rep2.contains("+0.00"));
    }
}
