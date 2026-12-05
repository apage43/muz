mod cli_changes;
mod cli_check;
mod cli_daemon;
mod cli_device_state;
mod cli_diag;
mod cli_eval;
mod cli_kernels;
mod render_profile;
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
pub use cli_diag::render_diagnostics;
use muz_gates::{
    AcousticCheckInput, AudioMeasurements, StaticCheckInput, attach_baseline_deltas,
    evaluate_acoustic_checks, evaluate_static_checks,
};
use muz_interchange::{
    DawProjectOptions, InterchangeError, export_dawproject_performed, export_smf_performed,
};
use muz_kernels::{builtin_device_specs, write_wav_stereo};
use muz_perform::{allocate_voices, lower_part, lower_part_performed};
use muz_plugins::{inspect_plugin_params, resolve_plugin};
use muz_proto::{
    AnswerRecord, ChangeMutation, ChangeRecord, NoteRecord, ParamOverrideOp, RequestCandidate,
    RequestRecord,
};
use muz_render::{
    AudioFileKind, Capture, CaptureFiles, Checkpoints, DEFAULT_SAMPLE_RATE, Exactness,
    PluginHosting, PrepareOptions, PreparedRender, RenderError, RenderOutput, RenderRequest,
    RenderWarning, SampleFormat, SectionMode, Selection, VocalFallback, VocalPolicy,
    acoustic_bus_targets, ensure_renderable_topology, synthesize_vocal_part, write_audio_file,
};
use muz_score::{CompiledWorkspace, ScoreEvent, compile_target};
use muz_syntax::format_source;
use muz_types::{
    DeviceCategory, DeviceInstanceSpec, Diagnostic, DiagnosticSeverity, GateMetric, GateRule,
    GateSeverity, NodeId, ParamIdx, ParamScale, SessionTopology, VoiceMode,
};
use muz_workspace::{
    CANONICAL_VOCAL_SAMPLE_RATE, CollaborationStore, build_vocal_synth_requests, generate_ulid,
    vocal_piece_frames,
};
#[cfg(test)]
use muz_workspace::{
    DEFAULT_VOCAL_VIBRATO_DELAY_S, DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS, build_vocal_synth_request,
};
use muzdesk::{DeskLaunchOptions, run_check_engine, run_desk};
use std::collections::{BTreeMap, BTreeSet};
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
        /// Reference recording that `stem_null` rules on TARGET compare against
        /// (repeatable); implies `--audio`
        #[arg(long = "reference", value_name = "TARGET=WAV")]
        references: Vec<String>,
        /// When the external vocal backend is unavailable, sing vocal parts with the
        /// built-in voice instead of failing; the report says the render used it
        #[arg(long)]
        allow_vocal_fallback: bool,
        #[command(flatten)]
        daemon: cli_daemon::DaemonFlags,
    },
    /// Evaluate `.mz` expressions or inspect resolved score/performance structures
    Eval {
        path: PathBuf,
        /// Print the value of this expression, evaluated in the piece's file
        expr: Option<String>,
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
        /// Render one section (e.g. `chorus#2`, or a name that occurs once),
        /// sample-identical to the same frames of the full render
        #[arg(long)]
        section: Option<String>,
        /// Re-synthesize vocals and re-render external plugins instead of reading their caches
        #[arg(long)]
        fresh: bool,
        /// Audition the section from a cold start one second before it instead of rendering
        /// it exactly: earlier notes are re-attacked and earlier tails are missing
        #[arg(long, requires = "section")]
        preview: bool,
        /// Override export tail duration in seconds (defaults to piece `tail` declaration, or automatic silence detection)
        #[arg(long)]
        tail: Option<f64>,
        /// When the external vocal backend is unavailable, sing vocal parts with the
        /// built-in voice instead of failing; the output says the render used it
        #[arg(long)]
        allow_vocal_fallback: bool,
        #[command(flatten)]
        output: OutputFlags,
        #[command(flatten)]
        daemon: cli_daemon::DaemonFlags,
    },
    /// Export or warm bounded WavPack stems
    Stems {
        path: PathBuf,
        #[arg(short, long)]
        out_dir: Option<PathBuf>,
        /// Also export bus output stems (`bus_<id>.wav` and `bus_<id>.wv`) alongside track stems
        #[arg(long, conflicts_with = "only")]
        buses: bool,
        /// Export only these tracks and buses (comma-separated or repeated ids)
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Export one section, sample-identical to the same frames of the full render
        #[arg(long)]
        section: Option<String>,
        /// File format of each stem
        #[arg(long, value_enum, default_value_t = StemFormat::Both)]
        format: StemFormat,
        /// When the external vocal backend is unavailable, sing vocal parts with the
        /// built-in voice instead of failing; the output says the render used it
        #[arg(long)]
        allow_vocal_fallback: bool,
        #[command(flatten)]
        output: OutputFlags,
        #[command(flatten)]
        daemon: cli_daemon::DaemonFlags,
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
    /// List built-in devices, inspect device and plugin parameters, or write a plugin's state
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
        /// Keep plugin renders in the desk process instead of the project's `mz-daemon`
        #[arg(long)]
        no_daemon: bool,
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
        /// The candidate the answer picks (with `--answer`)
        #[arg(long, requires = "answer")]
        pick: Option<String>,
        /// A comment on the answer (with `--answer`)
        #[arg(long, requires = "answer")]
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
        #[command(flatten)]
        daemon: cli_daemon::DaemonFlags,
    },
    /// List, rebase or discard staged `.muzdesk/changes/` records
    Changes {
        #[command(subcommand)]
        action: cli_changes::ChangesCommand,
    },
    /// Read bundled `mz` language and stdlib documentation topics
    Docs { topic: Option<String> },
    /// Host one external plugin for an offline render over stdin/stdout (`mz` starts this
    /// itself, so a crashing plugin cannot take the render down)
    #[command(hide = true)]
    PluginHost,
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
        #[command(flatten)]
        daemon: cli_daemon::DaemonFlags,
    },
    /// Write the state an external CLAP/VST3 plugin saves (for a project `state = "..."` file)
    State {
        alias_or_path: String,
        /// Plugin id (CLAP) or class id (VST3) inside the module; overrides the alias's
        #[arg(long = "class")]
        class: Option<String>,
        /// Load this state file into the plugin first, so the plugin checks and re-saves it
        #[arg(long)]
        load: Option<PathBuf>,
        /// Where to write the state
        #[arg(short, long)]
        out: PathBuf,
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
            references,
            allow_vocal_fallback,
            daemon,
        } => {
            let opts = CheckOptions {
                audio,
                section: section.as_deref(),
                baseline: baseline.as_deref(),
                save_baseline: save_baseline.as_deref(),
                json,
                vocals: vocal_fallback(allow_vocal_fallback),
                checkpoints: Checkpoints::Default,
                references: references
                    .iter()
                    .map(|spec| cli_check::parse_reference_spec(spec))
                    .collect::<Result<_>>()?,
                daemon: daemon.choice(),
            };
            let (report, failed) = run_check_with_options(&path, &opts)?;
            println!("{report}");
            if failed {
                bail!("one or more verification checks failed");
            }
        }
        Command::Eval { path, expr, json } => {
            let out = match expr {
                Some(expr) => cli_eval::run_eval_expr(&path, &expr, json)?,
                None => run_eval(&path, json)?,
            };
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
            allow_vocal_fallback,
            output,
            daemon,
        } => {
            let args = RenderArgs {
                out: out.as_deref(),
                section: section.as_deref(),
                fresh,
                preview,
                tail,
                vocals: vocal_fallback(allow_vocal_fallback),
                checkpoints: Checkpoints::Default,
                output: output.audio(),
                daemon: daemon.choice(),
            };
            let msg = run_render(&path, &args)?;
            println!("{msg}");
        }
        Command::Stems {
            path,
            out_dir,
            buses,
            only,
            section,
            format,
            allow_vocal_fallback,
            output,
            daemon,
        } => {
            let args = StemArgs {
                out_dir: out_dir.as_deref(),
                buses,
                only: &only,
                section: section.as_deref(),
                format,
                vocals: vocal_fallback(allow_vocal_fallback),
                checkpoints: Checkpoints::Default,
                output: output.audio(),
                daemon: daemon.choice(),
            };
            let msg = run_stems(&path, &args)?;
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
                daemon,
            } => {
                let out = cli_daemon::devices_inspect(&daemon.choice(), &alias_or_path, json)?;
                println!("{out}");
            }
            DevicesCommand::State {
                alias_or_path,
                class,
                load,
                out,
            } => {
                let msg =
                    cli_device_state::run(&alias_or_path, class.as_deref(), load.as_deref(), &out)?;
                println!("{msg}");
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
            no_daemon,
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
                daemon: !no_daemon,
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
        Command::Apply {
            change_ulid,
            path,
            daemon,
        } => {
            let root = resolve_collab_root(path.as_deref())?;
            let out = cli_daemon::apply(&daemon.choice(), &root, &change_ulid)?;
            println!("{out}");
        }
        Command::PluginHost => {
            muz_plugins::serve_plugin_host_stdio(|host, device| host.load_device(device))?;
        }
        Command::Changes { action } => {
            let out = cli_changes::run(action)?;
            println!("{out}");
        }
    }
    Ok(())
}

/// The vocal policy `--allow-vocal-fallback` asks for.
fn vocal_fallback(allow: bool) -> VocalFallback {
    if allow {
        VocalFallback::AllowBuiltin
    } else {
        VocalFallback::Error
    }
}

/// `mz plugin-host`: this executable, hosting one external plugin out of
/// process for an offline render. Never another `mz` found on `PATH`: when
/// this executable's path cannot be read, the render fails.
fn plugin_host_command() -> std::io::Result<std::process::Command> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.arg("plugin-host");
    Ok(command)
}

/// Code of the warning a render raises when the external vocal backend
/// failed and the built-in voice sang instead (`--allow-vocal-fallback`).
const VOCAL_FALLBACK_CODE: &str = "W0364";

/// How many vocal parts a render sang with the built-in voice because the
/// external backend failed, from the codes of its warnings.
fn vocal_fallback_parts<'a>(codes: impl IntoIterator<Item = &'a str>) -> usize {
    codes
        .into_iter()
        .filter(|&code| code == VOCAL_FALLBACK_CODE)
        .count()
}

/// The failed-check row that marks a check render as a vocal fallback
/// render: its acoustic measurements are of the built-in voice.
fn vocal_fallback_metric(parts: usize, section: Option<&str>) -> GateMetric {
    let mut metric = GateMetric::new(
        "render.vocal_fallback",
        "master",
        parts as f64,
        GateSeverity::Warn,
    );
    metric.section = section.map(str::to_owned);
    metric
}

/// A typed failure shown as `error[<code>]: <message>`, once: the wrapped
/// error stays reachable through `downcast_ref::<Coded<E>>()`.
#[derive(Debug)]
pub(crate) struct Coded<E>(pub(crate) E);

/// Errors that carry a diagnostic code.
pub(crate) trait HasCode {
    fn code(&self) -> &str;
}

impl HasCode for RenderError {
    fn code(&self) -> &str {
        RenderError::code(self)
    }
}

impl<E: HasCode + std::fmt::Display> std::fmt::Display for Coded<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "error[{}]: {}", self.0.code(), self.0)
    }
}

impl<E: HasCode + std::error::Error> std::error::Error for Coded<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

#[derive(Debug, Default, Clone)]
pub struct CheckOptions<'a> {
    pub audio: bool,
    pub section: Option<&'a str>,
    pub baseline: Option<&'a Path>,
    pub save_baseline: Option<&'a Path>,
    pub json: bool,
    pub vocals: VocalFallback,
    /// Where exact section renders keep their checkpoints.
    pub checkpoints: Checkpoints,
    /// `stem_null` reference recordings by check target; implies `--audio`.
    pub references: Vec<(String, PathBuf)>,
    /// Where the check render runs (default: in this process).
    pub daemon: muz_workspace::DaemonChoice,
}

pub fn run_check(path: &Path) -> Result<String> {
    let (report, failed) = run_check_with_options(path, &CheckOptions::default())?;
    if failed {
        bail!("static verification failed");
    }
    Ok(report)
}

pub fn run_check_with_options(path: &Path, opts: &CheckOptions<'_>) -> Result<(String, bool)> {
    let run_audio = opts.audio
        || opts.section.is_some()
        || opts.baseline.is_some()
        || opts.save_baseline.is_some()
        || !opts.references.is_empty();
    // Warnings are printed once: in the report (or as `--json` rows) for a
    // static check, on stderr beside an acoustic report table.
    let warnings_to_stderr = run_audio && !opts.json;
    // Only the render of an acoustic check runs in the daemon, so a static check does not
    // look for one; `--daemon` still requires one.
    let mut daemon = if run_audio || opts.daemon.mode == muz_workspace::DaemonMode::Require {
        cli_daemon::attach_render(&opts.daemon, path, "check")?.filter(|_| run_audio)
    } else {
        None
    };
    let ws = compile_workspace(path, warnings_to_stderr)?;
    // What performing the parts refuses or changes unasked is reported like a
    // compile diagnostic: errors stop the check, warnings join the report.
    let (perform_errors, perform_warnings): (Vec<Diagnostic>, Vec<Diagnostic>) =
        muz_perform::performance_diagnostics(&ws)
            .into_iter()
            .partition(|d| d.severity == DiagnosticSeverity::Error);
    if warnings_to_stderr && !perform_warnings.is_empty() {
        eprintln!("{}", render_diagnostics(&perform_warnings));
    }
    if !perform_errors.is_empty() {
        eprintln!("{}", render_diagnostics(&perform_errors));
        bail!(
            "performance failed with {} diagnostic(s)",
            perform_errors.len()
        );
    }
    let mut compile_warnings: Vec<Diagnostic> = ws
        .warnings
        .iter()
        .cloned()
        .chain(perform_warnings)
        .collect();
    let topo = ensure_renderable_topology(&ws);
    let mut metrics = static_check_metrics(&ws, &topo)?;

    let references = cli_check::load_references(&opts.references, &topo, DEFAULT_SAMPLE_RATE)?;

    if !run_audio {
        // Build every device once, as the render would: a missing external
        // asset is a warning, any other device that cannot be built an error.
        let (kernel_errors, kernel_warnings): (Vec<Diagnostic>, Vec<Diagnostic>) =
            cli_kernels::kernel_diagnostics(&ws, &topo, DEFAULT_SAMPLE_RATE)
                .into_iter()
                .partition(|d| d.severity == DiagnosticSeverity::Error);
        compile_warnings.extend(kernel_warnings);
        compile_warnings.extend(cli_kernels::coverage_diagnostics(&ws, &topo));
        let failed =
            !kernel_errors.is_empty() || metrics.iter().any(|m| m.severity == GateSeverity::Fail);
        if opts.json {
            metrics.extend(cli_check::diagnostic_metrics(&compile_warnings));
            metrics.extend(cli_check::diagnostic_metrics(&kernel_errors));
            return Ok((cli_check::metrics_json_string(&metrics)?, failed));
        }
        let mut lines = Vec::new();
        let diagnostics: Vec<Diagnostic> = compile_warnings
            .iter()
            .chain(&kernel_errors)
            .cloned()
            .collect();
        if !diagnostics.is_empty() {
            lines.push(render_diagnostics(&diagnostics));
        }
        // Warnings first, then failures, each once.
        let bounds = cli_check::RuleBounds::of(&topo);
        for severity in [GateSeverity::Warn, GateSeverity::Fail] {
            lines.extend(
                metrics
                    .iter()
                    .filter(|m| m.severity == severity)
                    .map(|m| cli_check::metric_report(m, &bounds)),
            );
        }
        if failed {
            return Ok((lines.join("\n"), true));
        }
        let total_voicings: usize = ws.parts.values().map(|p| p.events.len()).sum();
        let summary = format!(
            "ok: {} ({}, {} sections, {} parts, {} voicings, {} patches, {} tracks, {})",
            ws.topology.piece_name,
            cli_check::counted(ws.loaded_files.len(), "file"),
            ws.topology.spine.sections.len(),
            ws.parts.len(),
            total_voicings,
            ws.patches.len(),
            ws.topology.tracks.len(),
            cli_check::counted(
                cli_check::rule_count(&ws.topology, &ws.check_assertions),
                "check rule"
            ),
        );
        lines.push(summary);
        return Ok((lines.join("\n"), false));
    }

    // Audio mode: render the master, every track stem and the buses acoustic
    // rules measure (a section exactly, through the checkpoint store), then
    // run the acoustic checks.
    let vocals = VocalPolicy {
        fresh: false,
        fallback: opts.vocals,
        ..Default::default()
    };
    let bus_targets: BTreeSet<String> = acoustic_bus_targets(&topo).into_iter().collect();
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
    // A non-finite sample fails the check (`render.non_finite`); there is no
    // audio left to measure.
    let mut fallback_parts = 0;
    let (rendered, topo, section_id) = match daemon.as_mut() {
        Some(session) => {
            let section_id = resolve(&topo)?;
            let rendered =
                match cli_daemon::render(session, &ws, None, vocals, &request, DEFAULT_SAMPLE_RATE)
                {
                    Ok((output, warnings)) => {
                        fallback_parts = vocal_fallback_parts(warnings.iter().map(|w| &*w.code));
                        Some(output)
                    }
                    Err(error) => match error.as_failed_check(section_id.as_deref()) {
                        Some(metric) => {
                            eprintln!("error[{}]: {error}", error.code());
                            metrics.push(metric);
                            None
                        }
                        None => return Err(cli_daemon::render_failure(error)),
                    },
                };
            (rendered, topo, section_id)
        }
        None => {
            let mut prepared = prepare_render(&ws, topo, vocals, true, false, DEFAULT_SAMPLE_RATE)?;
            fallback_parts = vocal_fallback_parts(prepared.warnings.iter().map(|w| w.code()));
            let section_id = resolve(&prepared.topology)?;
            let rendered = match prepared.render(&request) {
                Ok(output) => Some(output),
                Err(error) => match error.as_failed_check(section_id.as_deref()) {
                    Some(metric) => {
                        eprintln!("error[{}]: {error}", error.code());
                        metrics.push(metric);
                        None
                    }
                    None => return Err(render_error(error)),
                },
            };
            (rendered, prepared.topology.clone(), section_id)
        }
    };
    let resolved_section = section_id.as_deref();
    if fallback_parts > 0 {
        metrics.push(vocal_fallback_metric(fallback_parts, resolved_section));
    }
    if let Some(output) = rendered {
        emit_render_warnings(&output.warnings);
        measure_check_render(output, &topo, resolved_section, &references, &mut metrics);
    }

    if let Some(bp) = opts.baseline {
        let raw = std::fs::read_to_string(bp)
            .with_context(|| format!("failed reading baseline `{}`", bp.display()))?;
        let prev = cli_check::metrics_from_json(&raw)
            .with_context(|| format!("failed reading baseline `{}`", bp.display()))?;
        attach_baseline_deltas(&mut metrics, &prev);
    }

    if let Some(sp) = opts.save_baseline {
        if let Some(parent) = sp.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(sp, cli_check::metrics_json_string(&metrics)?)?;
    }

    let failed = metrics.iter().any(|m| m.severity == GateSeverity::Fail);
    if opts.json {
        metrics.extend(cli_check::diagnostic_metrics(&compile_warnings));
        return Ok((cli_check::metrics_json_string(&metrics)?, failed));
    }

    let bounds = cli_check::RuleBounds::of(&topo);
    let table = cli_check::metrics_table(&metrics, &bounds, &topo.piece_name, resolved_section);
    Ok((table, failed))
}

/// The score and performance rules and `check <expr>` assertions of `ws`,
/// judged on the topology that would be rendered.
fn static_check_metrics(ws: &CompiledWorkspace, topo: &SessionTopology) -> Result<Vec<GateMetric>> {
    let mut performed_by_part = BTreeMap::new();
    for (part_id, part) in &ws.parts {
        let tones = lower_part(part, &topo.spine)
            .map_err(|e| anyhow::anyhow!("lowering part `{part_id}` failed: {e}"))?;
        let allocs = allocate_voices(&tones);
        performed_by_part.insert(part_id.clone(), (tones, allocs));
    }
    let mut metrics = evaluate_static_checks(&StaticCheckInput {
        topology: topo,
        parts: &ws.parts,
        performed: &performed_by_part,
        assertions: &ws.check_assertions,
        root_dir: &ws.root_dir,
    });
    append_monophonic_static_checks(&topo.gates, &topo.tracks, &ws.parts, &mut metrics);
    Ok(metrics)
}

/// Runs the acoustic checks on a check render and appends the master's
/// telemetry rows.
fn measure_check_render(
    output: RenderOutput,
    topo: &SessionTopology,
    resolved_section: Option<&str>,
    references: &BTreeMap<String, muz_gates::StereoSignal>,
    metrics: &mut Vec<GateMetric>,
) {
    let RenderOutput {
        master: (master_l, master_r),
        mut stems,
        buses,
        ..
    } = output;
    // Buses are measured under their bus ids.
    stems.extend(buses);

    metrics.extend(evaluate_acoustic_checks(&AcousticCheckInput {
        topology: topo,
        section: resolved_section,
        sample_rate: DEFAULT_SAMPLE_RATE,
        master: (&master_l, &master_r),
        stems: &stems,
        references,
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

/// Reports a render failure with its code, once, keeping the typed error
/// reachable as [`Coded<RenderError>`].
fn render_error(error: RenderError) -> anyhow::Error {
    anyhow::Error::new(Coded(error))
}

fn emit_render_warnings(warnings: &[RenderWarning]) {
    for warning in warnings {
        eprintln!("warning[{}]: {warning}", warning.code());
    }
}

fn prepare_render(
    ws: &CompiledWorkspace,
    topology: SessionTopology,
    vocals: VocalPolicy,
    offline: bool,
    audition: bool,
    sample_rate: u32,
) -> Result<PreparedRender> {
    let options = PrepareOptions {
        sample_rate,
        offline,
        vocals,
        audition,
        // Without a daemon, each plugin runs in its own `mz plugin-host`
        // process, so a crashing plugin fails the render instead of `mz`.
        plugin_hosting: PluginHosting::Isolated(plugin_host_command),
        ..Default::default()
    };
    let prepared = PreparedRender::prepare(ws, topology, &options).map_err(|error| {
        // A refused patch program is shown at the expression it came from.
        if let RenderError::Device(kernel_error) = &error
            && let Some(d) = cli_kernels::patch_rejection(ws, kernel_error)
        {
            eprintln!("{}", render_diagnostics(&[d]));
        }
        render_error(error)
    })?;
    emit_render_warnings(&prepared.warnings);
    if matches!(std::env::var("MZ_PROFILE").as_deref(), Ok("1" | "full")) {
        for (node, mode) in &prepared.plugin_modes {
            eprintln!(
                "node={} requested_offline={offline} accepted_mode={mode:?}",
                node.0
            );
        }
    }
    Ok(prepared)
}

/// Says which frames a section render holds and whether they are exact.
fn describe_section_render(output: &RenderOutput, sample_rate: u32) -> Option<String> {
    let section = output.section.as_deref()?;
    let seconds = |frame: u64| frame as f64 / f64::from(sample_rate);
    let window = format!(
        "frames {}..{} ({:.2}s..{:.2}s)",
        output.start_frame,
        output.end_frame,
        seconds(output.start_frame),
        seconds(output.end_frame)
    );
    Some(match output.exactness {
        Exactness::Exact {
            from_checkpoint: Some(frame),
        } => format!(
            "section `{section}`: exact, {window} of the full render (resumed from the checkpoint at {:.2}s)",
            seconds(frame)
        ),
        Exactness::Exact {
            from_checkpoint: None,
        } => format!(
            "section `{section}`: exact, {window} of the full render (rendered from the start of the piece)"
        ),
        Exactness::Preview { from_frame } => format!(
            "section `{section}`: preview, not exact: {window} rendered from a cold start at {:.2}s (frame {from_frame}); notes struck before then are re-attacked there and anything ringing from earlier is missing",
            seconds(from_frame)
        ),
    })
}

/// Options of `mz render`.
#[derive(Debug, Default, Clone)]
pub struct RenderArgs<'a> {
    pub out: Option<&'a Path>,
    pub section: Option<&'a str>,
    /// Re-synthesize vocals and re-render external plugins instead of
    /// reading their caches.
    pub fresh: bool,
    /// Audition the section from a cold start instead of rendering it exactly.
    pub preview: bool,
    /// Tail in seconds, replacing the piece's `tail` declaration.
    pub tail: Option<f64>,
    pub vocals: VocalFallback,
    pub checkpoints: Checkpoints,
    pub output: AudioOutput,
    /// Where the render runs (default: in this process).
    pub daemon: muz_workspace::DaemonChoice,
}

/// The sample rate a render runs and is written at, and the sample format of
/// the WAV files it writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioOutput {
    pub sample_rate: u32,
    pub format: SampleFormat,
}

impl Default for AudioOutput {
    fn default() -> Self {
        Self {
            sample_rate: DEFAULT_SAMPLE_RATE,
            format: SampleFormat::Float32,
        }
    }
}

/// `--sample-rate` / `--bit-depth`.
#[derive(Debug, Clone, Copy, clap::Args)]
pub struct OutputFlags {
    /// Sample rate to render and write at, in Hz
    #[arg(long, default_value_t = DEFAULT_SAMPLE_RATE, value_parser = clap::value_parser!(u32).range(8_000..=384_000))]
    pub sample_rate: u32,
    /// Sample format of the WAV files written: 16-bit integer (dithered),
    /// 24-bit integer, or 32-bit float
    #[arg(long, value_enum, default_value_t = BitDepth::Float32)]
    pub bit_depth: BitDepth,
}

impl OutputFlags {
    fn audio(self) -> AudioOutput {
        AudioOutput {
            sample_rate: self.sample_rate,
            format: match self.bit_depth {
                BitDepth::Int16 => SampleFormat::Int16,
                BitDepth::Int24 => SampleFormat::Int24,
                BitDepth::Float32 => SampleFormat::Float32,
            },
        }
    }
}

/// `--bit-depth` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum BitDepth {
    #[value(name = "16")]
    Int16,
    #[value(name = "24")]
    Int24,
    #[value(name = "32")]
    Float32,
}

/// W0354 for each written file that clipped.
fn emit_clipped(path: &Path, samples: u64, format: SampleFormat) {
    if samples > 0 {
        emit_render_warnings(&[RenderWarning::Clipped {
            path: path.to_owned(),
            samples,
            bits: format.bits(),
        }]);
    }
}

pub fn run_render(path: &Path, args: &RenderArgs<'_>) -> Result<String> {
    if args.preview && args.section.is_none() {
        bail!("`--preview` auditions one section; name it with `--section`");
    }
    let mut daemon = cli_daemon::attach_render(&args.daemon, path, "render")?;
    let ws = compile_or_report(path)?;
    let mut topo = ensure_renderable_topology(&ws);
    if let Some(tail) = args.tail {
        if !(tail.is_finite() && tail >= 0.0) {
            bail!("`--tail` must be a non-negative number of seconds, got {tail}");
        }
        topo.spine.tail_s = Some(tail);
    }
    let out_path = args
        .out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(format!("{}.wav", topo.piece_name)));
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let vocals = VocalPolicy {
        fresh: args.fresh,
        fallback: args.vocals,
        ..Default::default()
    };

    let request = match args.section {
        Some(section) => RenderRequest::section(
            section,
            if args.preview {
                SectionMode::Preview
            } else {
                SectionMode::Exact
            },
        ),
        None => RenderRequest::full(),
    }
    .checkpoints(args.checkpoints.clone())
    .fresh_stem_cache(args.fresh);
    let rate = args.output.sample_rate;
    let (output, piece_name, fallback_parts) = match daemon.as_mut() {
        Some(session) => {
            let piece_name = topo.piece_name.clone();
            let (output, warnings) =
                cli_daemon::render(session, &ws, args.tail, vocals, &request, rate)
                    .map_err(cli_daemon::render_failure)?;
            let parts = vocal_fallback_parts(warnings.iter().map(|w| &*w.code));
            (output, piece_name, parts)
        }
        None => {
            let profile = std::env::var("MZ_PROFILE").ok();
            if let Some(mode) = profile
                .as_deref()
                .filter(|m| matches!(*m, "1" | "full" | "audition"))
            {
                let mut live =
                    prepare_render(&ws, topo.clone(), vocals, false, mode == "audition", rate)?;
                render_profile::measure(&mut live, mode != "1", mode == "audition")?;
            }
            let mut prepared = prepare_render(&ws, topo, vocals, true, false, rate)?;
            let parts = vocal_fallback_parts(prepared.warnings.iter().map(|w| w.code()));
            let offline_profile = profile.as_deref() == Some("offline");
            if offline_profile {
                prepared.executor.set_node_profiling(true);
            }
            let output = prepared.render(&request).map_err(render_error)?;
            emit_render_warnings(&output.warnings);
            if offline_profile {
                render_profile::offline(&prepared.executor, &prepared.topology);
            }
            (output, prepared.topology.piece_name.clone(), parts)
        }
    };

    let (left, right) = &output.master;
    let format = args.output.format;
    let clipped = write_audio_file(&out_path, AudioFileKind::Wav(format), rate, left, right)
        .with_context(|| format!("failed writing WAV `{}`", out_path.display()))?;
    emit_clipped(&out_path, clipped, format);
    let peak = left
        .iter()
        .chain(right.iter())
        .fold(0.0_f32, |acc, &s| acc.max(s.abs()));
    let mut message = format!(
        "rendered `{piece_name}` -> {} ({} frames @ {}Hz {}, {:.2}s, peak {:.4})",
        out_path.display(),
        left.len(),
        rate,
        describe_sample_format(format),
        left.len() as f64 / f64::from(rate),
        peak
    );
    if let Some(scope) = describe_section_render(&output, rate) {
        message.push('\n');
        message.push_str(&scope);
    }
    if let Some(note) = describe_vocal_fallback(fallback_parts) {
        message.push('\n');
        message.push_str(&note);
    }
    Ok(message)
}

/// Says that a render used the built-in voice for parts whose external
/// vocal backend failed (`--allow-vocal-fallback`).
fn describe_vocal_fallback(parts: usize) -> Option<String> {
    (parts > 0).then(|| {
        format!(
            "vocal fallback: {parts} vocal part{} sung by the built-in voice because the external vocal backend failed (`--allow-vocal-fallback`)",
            if parts == 1 { " was" } else { "s were" }
        )
    })
}

fn describe_sample_format(format: SampleFormat) -> &'static str {
    match format {
        SampleFormat::Int16 => "16-bit",
        SampleFormat::Int24 => "24-bit",
        SampleFormat::Float32 => "32-bit float",
    }
}

/// Audio formats `mz stems` writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum StemFormat {
    /// WAV (32-bit float unless `--bit-depth` says otherwise).
    Wav,
    /// Lossless 32-bit float WavPack.
    Wavpack,
    /// Both, side by side.
    #[default]
    Both,
}

impl StemFormat {
    fn label(self) -> &'static str {
        match self {
            Self::Wav => "WAV",
            Self::Wavpack => "WavPack",
            Self::Both => "WavPack + WAV",
        }
    }
}

/// Options of `mz stems`.
#[derive(Debug, Default, Clone)]
pub struct StemArgs<'a> {
    pub out_dir: Option<&'a Path>,
    /// Every bus as well as every track (ignored with `only`).
    pub buses: bool,
    /// Just these tracks and buses.
    pub only: &'a [String],
    /// Just this section, rendered exactly.
    pub section: Option<&'a str>,
    pub format: StemFormat,
    pub vocals: VocalFallback,
    pub checkpoints: Checkpoints,
    /// Sample rate, and the sample format of WAV stems (WavPack stems stay
    /// 32-bit float).
    pub output: AudioOutput,
    /// Where the render runs (default: in this process).
    pub daemon: muz_workspace::DaemonChoice,
}

/// Which track stems and bus outputs `mz stems` writes.
fn stem_selection(topo: &SessionTopology, args: &StemArgs<'_>) -> Result<(Selection, Selection)> {
    if args.only.is_empty() {
        let buses = if args.buses {
            Selection::All
        } else {
            Selection::None
        };
        return Ok((Selection::All, buses));
    }
    let mut tracks = BTreeSet::new();
    let mut buses = BTreeSet::new();
    for name in args.only {
        let is_track = topo.tracks.iter().any(|t| &t.track_id == name);
        let is_bus = topo.buses.iter().any(|b| &b.bus_id == name);
        if !is_track && !is_bus {
            let available = topo
                .tracks
                .iter()
                .map(|t| t.track_id.clone())
                .chain(topo.buses.iter().map(|b| b.bus_id.clone()))
                .collect();
            return Err(render_error(RenderError::UnknownCapture {
                kind: "track or bus",
                name: name.clone(),
                available,
            }));
        }
        if is_track {
            tracks.insert(name.clone());
        }
        if is_bus {
            buses.insert(name.clone());
        }
    }
    Ok((Selection::Only(tracks), Selection::Only(buses)))
}

pub fn run_stems(path: &Path, args: &StemArgs<'_>) -> Result<String> {
    let mut daemon = cli_daemon::attach_render(&args.daemon, path, "stems")?;
    let ws = compile_or_report(path)?;
    let topo = ensure_renderable_topology(&ws);
    let (tracks, buses) = stem_selection(&topo, args)?;
    let stems_dir = args
        .out_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ws.root_dir.join("stems"));
    std::fs::create_dir_all(&stems_dir)?;

    let vocals = VocalPolicy {
        fresh: false,
        fallback: args.vocals,
        ..Default::default()
    };
    let request = match args.section {
        Some(section) => RenderRequest::section(section, SectionMode::Exact),
        None => RenderRequest::full(),
    }
    .stems(tracks.clone())
    .buses(buses.clone())
    .checkpoints(args.checkpoints.clone());
    let rate = args.output.sample_rate;
    // Each selected track and bus goes to its file(s) as it renders.
    let wav = AudioFileKind::Wav(args.output.format);
    let mut files = CaptureFiles::new(rate);
    let chosen = |selection: &Selection, ids: Vec<String>| match selection {
        Selection::None => Vec::new(),
        Selection::All => ids,
        Selection::Only(only) => only.iter().cloned().collect(),
    };
    let track_ids = chosen(
        &tracks,
        topo.tracks.iter().map(|t| t.track_id.clone()).collect(),
    );
    let bus_ids = chosen(
        &buses,
        topo.buses.iter().map(|b| b.bus_id.clone()).collect(),
    );
    let captures: Vec<(Capture, String)> = track_ids
        .iter()
        .map(|id| (Capture::Stem(id.clone()), id.clone()))
        .chain(
            bus_ids
                .iter()
                .map(|id| (Capture::Bus(id.clone()), format!("bus_{id}"))),
        )
        .collect();
    for (capture, name) in &captures {
        if args.format != StemFormat::Wav {
            files.target(
                capture.clone(),
                stems_dir.join(format!("{name}.wv")),
                AudioFileKind::Wavpack,
            );
        }
        if args.format != StemFormat::Wavpack {
            files.target(capture.clone(), stems_dir.join(format!("{name}.wav")), wav);
        }
    }
    let (section, fallback_parts, written) = match daemon.as_mut() {
        Some(session) => {
            let (output, warnings) = cli_daemon::render(session, &ws, None, vocals, &request, rate)
                .map_err(cli_daemon::render_failure)?;
            let parts = vocal_fallback_parts(warnings.iter().map(|w| &*w.code));
            let RenderOutput {
                section,
                stems,
                buses,
                ..
            } = output;
            let mut sink = files;
            for (capture, (l, r)) in stems
                .into_iter()
                .map(|(id, b)| (Capture::Stem(id), b))
                .chain(buses.into_iter().map(|(id, b)| (Capture::Bus(id), b)))
            {
                muz_render::CaptureSink::append(&mut sink, &capture, &l, &r)
                    .with_context(|| format!("failed writing {capture}"))?;
            }
            let written = sink.finish().context("failed writing stems")?;
            (section, parts, written)
        }
        None => {
            let mut prepared = prepare_render(&ws, topo, vocals, true, false, rate)?;
            let parts = vocal_fallback_parts(prepared.warnings.iter().map(|w| w.code()));
            let output = prepared
                .render_streamed(&request, &mut files, &|_| true)
                .map_err(render_error)?;
            emit_render_warnings(&output.warnings);
            let written = files.finish().context("failed writing stems")?;
            (output.section, parts, written)
        }
    };
    for file in &written {
        let format = if file.path.extension().is_some_and(|e| e == "wav") {
            args.output.format
        } else {
            SampleFormat::Float32
        };
        emit_clipped(&file.path, file.clipped, format);
    }
    let track_count = track_ids.len();
    let bus_count = bus_ids.len();

    let format = args.format.label();
    let scope = section
        .as_deref()
        .map(|s| format!(" of section `{s}`"))
        .unwrap_or_default();
    let mut message = if bus_count == 0 {
        format!(
            "exported {track_count} {format} stem(s){scope} to {}",
            stems_dir.display()
        )
    } else {
        format!(
            "exported {track_count} track + {bus_count} bus {format} stem(s){scope} to {}",
            stems_dir.display()
        )
    };
    if let Some(note) = describe_vocal_fallback(fallback_parts) {
        message.push('\n');
        message.push_str(&note);
    }
    Ok(message)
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
    format_plugin_inspection(
        alias_or_path,
        &resolved.path.display().to_string(),
        &format!("{:?}", resolved.format),
        resolved.plugin_id.as_deref(),
        &params,
        json,
    )
}

/// The `mz devices inspect` report of an external plugin, inspected in-process or by a
/// daemon worker. `format` is `Clap` or `Vst3`.
fn format_plugin_inspection(
    alias_or_path: &str,
    path: &str,
    format: &str,
    plugin_id: Option<&str>,
    params: &[muz_plugins::PluginParamSummary],
    json: bool,
) -> Result<String> {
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
            "path": path,
            "format": format,
            "plugin_id": plugin_id,
            "params": param_rows,
        });
        return Ok(serde_json::to_string_pretty(&payload)?);
    }

    let mut out = format!(
        "plugin: {} ({}, {}, {} param(s))\n",
        alias_or_path,
        format,
        path,
        params.len()
    );
    if params.is_empty() {
        out.push_str("params: (none)");
        return Ok(out);
    }
    out.push_str("| Key | ID | Name | Module | Min | Max | Default | Stepped |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for p in params {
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
            let vocals = VocalPolicy {
                fresh: false,
                fallback: VocalFallback::Error,
                ..Default::default()
            };
            let mut prepared =
                prepare_render(&ws, topo.clone(), vocals, true, false, DEFAULT_SAMPLE_RATE)?;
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
        if pick.is_none() && comment.is_none() {
            bail!("an answer needs `--pick <candidate>`, `--comment <text>`, or both");
        }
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
        let what = match &pick {
            Some(candidate) => format!("picked {candidate}"),
            None => "comment only".to_owned(),
        };
        return Ok(format!(
            "recorded answer {} for request {request_ulid}: {what}",
            ans.ulid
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
        let ans_summary = if ans_summary.is_empty() {
            "none".to_owned()
        } else {
            ans_summary.join(", ")
        };
        out.push_str(&format!(
            "  - [{}] rev={} ({} candidates, answers: {ans_summary}): {}\n",
            r.ulid,
            r.base_revision,
            r.candidates.len(),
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
    let digest = store.base_digest(target_file.as_deref())?;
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
    if let Some(report) = cli_changes::already_applied(root, change_ulid)? {
        return Ok(report);
    }
    let t0 = std::time::Instant::now();
    let store = CollaborationStore::open(root)?;
    let new_rev = store.apply_staged_change(change_ulid, 0, None)?;
    Ok(apply_report(change_ulid, new_rev, t0))
}

/// What `mz apply` prints, in-process or through the daemon.
fn apply_report(change_ulid: &str, new_rev: u64, t0: std::time::Instant) -> String {
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    format!("applied change {change_ulid} -> revision {new_rev} ({elapsed_ms:.2} ms)")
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
        let policy = VocalPolicy {
            fresh,
            fallback: VocalFallback::Error,
            ..Default::default()
        };
        let (out, warnings) = synthesize_vocal_part(
            part_id,
            Some(&ws.root_dir),
            &reqs,
            has_lyrics,
            &policy,
            CANONICAL_VOCAL_SAMPLE_RATE,
            total_frames,
        )
        .map_err(render_error)?;
        emit_render_warnings(&warnings);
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
    const STD: &str = include_str!("../../../std/README.md");
    const PACKS: &str = include_str!("../../../packs/README.md");
    const TOPICS: &str = "index, lang, check, desk, architecture, friction, std, packs";

    let key = topic.unwrap_or("index").trim().to_ascii_lowercase();
    match key.as_str() {
        "" | "index" | "readme" => Ok(format!(
            "{INDEX}\n\nAvailable `mz docs <topic>` topics: {TOPICS}"
        )),
        "std" | "stdlib" | "library" => Ok(STD.to_owned()),
        "packs" | "pack" => Ok(PACKS.to_owned()),
        "lang" | "language" | "language-reference" | "syntax" => Ok(LANG.to_owned()),
        "check" | "checks" | "gates" | "cli" | "cli-and-gates" => Ok(GATES.to_owned()),
        "desk" | "collab" | "desk-and-collaboration" => Ok(DESK.to_owned()),
        "arch" | "architecture" => Ok(ARCH.to_owned()),
        "friction" | "composer-friction" => Ok(FRICTION.to_owned()),
        other => bail!("unknown docs topic `{other}` (expected one of: {TOPICS})"),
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
                        // `null` throughout inside an `NC` span.
                        "symbol": chord.as_ref().map(|c| &c.symbol),
                        "root": chord.as_ref().map(|c| &c.root),
                        "bass": chord.as_ref().map(|c| &c.bass),
                        "intervals_semitones": chord.as_ref().map(|c| &c.intervals_semitones),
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
                // The syllable a `lyrics` line gives the tone, else the note's own
                // `lyric` field; tags never become lyrics.
                let lyric = if !t.lyric.is_empty() {
                    t.lyric.clone()
                } else {
                    meta.and_then(|m| m.vocal.lyric.clone()).unwrap_or_default()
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
                    "vocal": meta.map(|m| &m.vocal),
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
    // Failing checks are shown, not enforced: `mz check` is the gate.
    let topo = ensure_renderable_topology(&ws);
    let bounds = cli_check::RuleBounds::of(&topo);
    let failing: Vec<GateMetric> = static_check_metrics(&ws, &topo)?
        .into_iter()
        .filter(|m| m.severity == GateSeverity::Fail)
        .collect();
    if json {
        let mut payload = build_eval_json(&ws)?;
        payload["failing_checks"] = cli_check::metrics_to_json(&failing)?;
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
    if !failing.is_empty() {
        out.push_str("failing checks:\n");
        for m in &failing {
            out.push_str(&cli_check::metric_report(m, &bounds));
            out.push('\n');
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
    compile_workspace(path, true)
}

/// Compiles `path`. Errors are printed to stderr and fail; warnings are
/// printed to stderr only when `warnings_to_stderr` is set (otherwise the
/// caller reports them).
fn compile_workspace(path: &Path, warnings_to_stderr: bool) -> Result<CompiledWorkspace> {
    match compile_target(path) {
        Ok(ws) => {
            if warnings_to_stderr && !ws.warnings.is_empty() {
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

#[cfg(test)]
#[allow(non_snake_case)]
mod W_render_cli_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod W_render_agreement_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod W_render_verify_cli_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use muz_score::{PartScore, PitchSpec, ToneAtom};
    use muz_types::{DefId, DeviceExtraSpec, DeviceSpec, GateDecl, ScoreTick};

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
        run_render(
            &source,
            &RenderArgs {
                out: Some(&wave),
                ..Default::default()
            },
        )
        .unwrap();
        let quiet = hound::WavReader::open(&wave).unwrap().duration();
        assert!((120_000..121_000).contains(&quiet));

        let with_reverb = silent_tail.replace(
            "-> master",
            "-> [fx.reverb(decay_s = 12s, damping_hz = 16kHz, mix = 1)] -> master",
        );
        std::fs::write(&source, with_reverb).unwrap();
        run_render(
            &source,
            &RenderArgs {
                out: Some(&wave),
                ..Default::default()
            },
        )
        .unwrap();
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
        let render_msg = run_render(
            &bass,
            &RenderArgs {
                out: Some(&wav_path),
                ..Default::default()
            },
        )
        .unwrap();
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
            let topo = ensure_renderable_topology(&ws);
            let master = topo
                .buses
                .iter()
                .find(|b| b.bus_id == "master")
                .unwrap()
                .node_id;
            let prepared = PreparedRender::prepare(&ws, topo, &PrepareOptions::default()).unwrap();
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
                ..Default::default()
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
    fn cli_vocal_synth_streams_through_inserts_sends_and_bus_pan() {
        {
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
            let msg = run_render(
                &vocal_file,
                &RenderArgs {
                    out: Some(&wav_path),
                    fresh: true,
                    vocals: VocalFallback::ForceBuiltin,
                    ..Default::default()
                },
            )
            .unwrap();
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

            // A pre-fader send into a hard-left bus, written in the piece: the
            // compiled topology carries the send and the bus pan.
            let routed_file = dir.path().join("vocal_routed.mz");
            let routed = std::fs::read_to_string(&vocal_file).unwrap().replace(
                "track vocal = lead_vox -> vocal.synth() -> [hp(110Hz)] -> master @ -2.0dB\n",
                "track vocal = lead_vox -> vocal.synth() -> [hp(110Hz)] -> master @ -120dB, \
                 sends = { aux_bus: { gain_db: 0dB, pre_fader: true } }\n\
                 bus aux_bus = [fx.gain()] -> master @ 0dB, pan = -1.0\n",
            );
            std::fs::write(&routed_file, routed).unwrap();
            let ws = compile_or_report(&routed_file).unwrap();
            let topo = ensure_renderable_topology(&ws);
            let options = PrepareOptions {
                vocals: VocalPolicy {
                    fresh: false,
                    fallback: VocalFallback::ForceBuiltin,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut prepared = PreparedRender::prepare(&ws, topo, &options).unwrap();
            let (l, r) = prepared.render(&RenderRequest::full()).unwrap().master;
            let l_peak = l.iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
            let r_peak = r.iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
            assert!(
                l_peak > 0.005,
                "expected audible left channel via the send into the hard-left aux_bus, got {l_peak}"
            );
            assert!(
                r_peak < 1e-5,
                "expected silent right channel for the bus pan -1.0, got {r_peak}"
            );
        }
    }

    #[test]
    fn cli_missing_external_plugin_fails_and_monophonic_static_check() {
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

        // Nothing stands in for a plugin that is not installed: the render fails.
        let error = PreparedRender::prepare(&ws, topo, &PrepareOptions::default())
            .err()
            .expect("a missing plugin must fail the render");
        assert_eq!(error.code(), "E0532", "{error}");
        assert!(error.is_missing_external_asset(), "{error:?}");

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
        let render_msg = run_render(
            &piece_path,
            &RenderArgs {
                out: Some(&out_wav),
                section: Some("main_drop"),
                checkpoints: Checkpoints::Dir(tmp.path().join("checkpoints")),
                ..Default::default()
            },
        )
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
    fn sections_resolve_by_unambiguous_explicit_and_ambiguous_names() {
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

        assert_eq!(
            muz_render::resolve_section(&spine, "intro").unwrap(),
            "intro#1"
        );
        assert_eq!(
            muz_render::resolve_section(&spine, "bridge").unwrap(),
            "bridge#1"
        );
        assert_eq!(
            muz_render::resolve_section(&spine, "chorus#2").unwrap(),
            "chorus#2"
        );

        let ambig = muz_render::resolve_section(&spine, "chorus")
            .unwrap_err()
            .to_string();
        assert!(ambig.contains("ambiguous"), "got: {ambig}");
        assert!(
            ambig.contains("chorus#1") && ambig.contains("chorus#2"),
            "got: {ambig}"
        );

        let missing = muz_render::resolve_section(&spine, "outro")
            .unwrap_err()
            .to_string();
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

        let msg1 = run_render(
            &src_path,
            &RenderArgs {
                out: Some(&wav_declared),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(msg1.contains("3.25s"), "expected 3.25s export, got: {msg1}");

        // CLI `--tail 2.5` overrides declared `tail 1.25s` -> 2.0s + 2.5s = 4.50s
        let msg2 = run_render(
            &src_path,
            &RenderArgs {
                out: Some(&wav_override),
                tail: Some(2.5),
                ..Default::default()
            },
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
        let total_frames = muz_render::total_piece_frames(&topo, DEFAULT_SAMPLE_RATE);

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
        let total_frames = muz_render::total_piece_frames(&topo, DEFAULT_SAMPLE_RATE);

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
  if nt.at == 0beats { merge(nt, { lyric: "hel-", tag: "lead" }) }
  else if nt.at == 2beats { merge(nt, { lyric: "-lo" }) }
  else if nt.at == 4beats { merge(nt, { tag: "slur", slur: true }) }
  else { merge(nt, { lyric: "now", bend: -0.5 }) }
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
        assert_eq!(tones[0]["tags"][0], "lead");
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

        let msg_default = run_stems(
            &src_path,
            &StemArgs {
                out_dir: Some(&default_dir),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            msg_default.contains("1 WavPack + WAV"),
            "got: {msg_default}"
        );
        assert!(default_dir.join("lead.wav").is_file());
        assert!(default_dir.join("lead.wv").is_file());
        assert!(!default_dir.join("bus_sub_bus.wav").exists());
        assert!(!default_dir.join("bus_master.wav").exists());

        let msg_buses = run_stems(
            &src_path,
            &StemArgs {
                out_dir: Some(&buses_dir),
                buses: true,
                ..Default::default()
            },
        )
        .unwrap();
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
        let total_frames = muz_render::total_piece_frames(&topo, DEFAULT_SAMPLE_RATE);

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
        use muz_plugins::VocalRenderOutput;
        use muz_plugins::vocal_runner::{
            VocalBackend, VocalBackendOrigin, VocalBackendResolution, VocalSource,
        };
        let warning = |resolution: &VocalBackendResolution, output, has_lyrics| {
            resolution
                .builtin_fallback_reason(output, has_lyrics)
                .map(|reason| {
                    RenderWarning::VocalBuiltin {
                        part: "lead_vox".to_owned(),
                        reason,
                    }
                    .to_string()
                })
        };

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
        let warn_msg = warning(&unconfigured, &builtin_out, true)
            .expect("unconfigured lyric vocal fallback must warn");
        assert!(warn_msg.contains("lead_vox"), "got: {warn_msg}");
        assert!(
            warn_msg.contains("/tmp/empty-cfg/mz/vocals.json"),
            "got: {warn_msg}"
        );
        assert!(warn_msg.contains("MZ_VOCAL_BACKEND"), "got: {warn_msg}");
        assert!(
            warning(&unconfigured, &builtin_out, false).is_none(),
            "lyric-less vocal part must not emit unconfigured fallback warning"
        );

        let explicit_builtin = VocalBackendResolution {
            backend: VocalBackend::Builtin,
            origin: VocalBackendOrigin::EnvBuiltin,
        };
        let explicit_msg = warning(&explicit_builtin, &builtin_out, true)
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
            warning(&external, &ext_out, true).is_none(),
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
