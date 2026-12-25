//! `mz render`, and the render plumbing `check --audio`, `stems`,
//! `dawproject --stems` and `vocals` share: preparing a render, reporting
//! its warnings and errors, and describing what it wrote.

use crate::errors::Coded;
use crate::errors::usage;
use crate::{cli_daemon, cli_kernels, compile_or_report, render_diagnostics, render_profile};
use anyhow::{Context, Result};
use muz_perform::PerformancePlan;
use muz_render::{
    AudioFileKind, Checkpoints, DEFAULT_SAMPLE_RATE, Exactness, PluginHosting, PrepareOptions,
    PreparedRender, RenderError, RenderOnly, RenderOutput, RenderRequest, RenderWarning,
    SampleFormat, SectionMode, VocalFallback, VocalPolicy, write_audio_file,
};
use muz_types::{DiagCode, DiagnosticSeverity};
use muz_types::{GateMetric, GateSeverity};
use std::path::{Path, PathBuf};

/// `mz render` arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct RenderCmd {
    /// Path to a `.mz` piece or part file, or piece directory
    path: PathBuf,
    /// Output WAV file path (default: `<piece>.wav`)
    #[arg(short, long)]
    out: Option<PathBuf>,
    /// Render one section (e.g. `chorus#2`, or a name that occurs once),
    /// sample-identical to the same frames of the full render
    #[arg(long)]
    section: Option<String>,
    /// Save hashes, cache decisions and playback details next to the WAV as .receipt.json
    #[arg(long)]
    receipt: bool,
    /// Bypass plugin/native stem reads. Cached vocal phrases still play without calling the
    /// vocal backend, and exact section checkpoints remain enabled
    #[arg(long)]
    fresh: bool,
    /// Sing every vocal phrase again through the vocal backend instead of reading the
    /// vocal cache
    #[arg(long)]
    fresh_vocals: bool,
    /// Audition `--section` from a cold start one second before it instead of rendering
    /// it exactly: earlier notes are re-attacked and earlier tails are missing
    #[arg(long, requires = "section")]
    preview: bool,
    /// Render the mix of these tracks alone (comma-separated or repeated ids), through the
    /// buses and sends they use. Nothing else is prepared except sidechain sources, unheard
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
    /// Override export tail duration in seconds (defaults to piece `tail` declaration, or automatic silence detection)
    #[arg(long)]
    tail: Option<f64>,
    /// Fall back to the built-in voice when the external vocal backend is unavailable (noted in the output)
    #[arg(long)]
    allow_vocal_fallback: bool,
    #[command(flatten)]
    output: OutputFlags,
    #[command(flatten)]
    daemon: cli_daemon::DaemonFlags,
}

/// `mz render`.
pub(crate) fn run(cmd: RenderCmd) -> Result<()> {
    let args = RenderArgs {
        out: cmd.out.as_deref(),
        receipt: cmd.receipt,
        section: cmd.section.as_deref(),
        fresh: cmd.fresh,
        fresh_vocals: cmd.fresh_vocals,
        preview: cmd.preview,
        only: &cmd.only,
        tail: cmd.tail,
        vocals: vocal_fallback(cmd.allow_vocal_fallback),
        checkpoints: Checkpoints::Default,
        output: cmd.output.audio(),
        daemon: cmd.daemon.choice(),
    };
    crate::cli_output::report(run_render(&cmd.path, &args)?)
}

/// The vocal policy `--allow-vocal-fallback` asks for.
pub(crate) fn vocal_fallback(allow: bool) -> VocalFallback {
    if allow {
        VocalFallback::AllowBuiltin
    } else {
        VocalFallback::Error
    }
}

/// How many vocal parts a render sang with the built-in voice because the
/// external backend failed (`--allow-vocal-fallback`), from the codes of its
/// warnings.
pub(crate) fn vocal_fallback_parts(codes: impl IntoIterator<Item = DiagCode>) -> usize {
    codes
        .into_iter()
        .filter(|&code| code == DiagCode::W0364)
        .count()
}

/// The failed-check row that marks a check render as a vocal fallback
/// render: its acoustic measurements are of the built-in voice.
pub(crate) fn vocal_fallback_metric(parts: usize, section: Option<&str>) -> GateMetric {
    let mut metric = GateMetric::new(
        "render.vocal_fallback",
        "master",
        parts as f64,
        GateSeverity::Warn,
    );
    metric.section = section.map(str::to_owned);
    metric
}

/// Reports a render failure with its code, once, keeping the typed error
/// reachable as [`Coded<RenderError>`].
pub(crate) fn render_error(error: RenderError) -> anyhow::Error {
    anyhow::Error::new(Coded(error))
}

/// Prints on stderr, as `mz check` reports them, what performing the parts
/// changes unasked: a note clamped at the start, a stolen voice, notes that
/// start after the render ends. Performance errors fail the render itself.
pub(crate) fn emit_performance_warnings(plan: &PerformancePlan<'_>) {
    let events: Vec<_> = muz_perform::planned_events(plan)
        .into_iter()
        .filter(|e| e.diagnostic.severity == DiagnosticSeverity::Warning)
        .collect();
    let warnings = crate::check_report::group_performance(&events);
    if !warnings.is_empty() {
        eprintln!("{}", render_diagnostics(&warnings));
    }
}

/// Prints render warnings on stderr as diagnostics.
pub(crate) fn emit_render_warnings(warnings: &[RenderWarning]) {
    if !warnings.is_empty() {
        let diagnostics: Vec<_> = warnings.iter().map(RenderWarning::to_diagnostic).collect();
        eprintln!("{}", render_diagnostics(&diagnostics));
    }
}

pub(crate) fn prepare_render(
    plan: PerformancePlan<'_>,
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
        plugin_hosting: PluginHosting::isolated_mz(),
        ..Default::default()
    };
    let ws = plan.workspace();
    let prepared = PreparedRender::prepare_planned(plan, &options).map_err(|error| {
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
pub(crate) fn describe_section_render(output: &RenderOutput, sample_rate: u32) -> Option<String> {
    let section = output.section.as_deref()?;
    let seconds = |frame: u64| frame as f64 / f64::from(sample_rate);
    let window = format!(
        "frames {}..{} ({:.2}s..{:.2}s)",
        output.start_frame,
        output.end_frame,
        seconds(output.start_frame),
        seconds(output.end_frame)
    );
    let exact_tail = if output.tail_frames > 0 {
        format!(", plus a {:.2}s tail", seconds(output.tail_frames))
    } else {
        String::new()
    };
    let preview_tail = if output.tail_frames > 0 {
        format!(", plus a {:.2}s tail,", seconds(output.tail_frames))
    } else {
        String::new()
    };
    Some(match output.exactness {
        Exactness::Exact {
            from_checkpoint: Some(frame),
        } => format!(
            "section `{section}`: exact, {window} of the full render{exact_tail} (resumed from the checkpoint at {:.2}s)",
            seconds(frame)
        ),
        Exactness::Exact {
            from_checkpoint: None,
        } => format!(
            "section `{section}`: exact, {window} of the full render{exact_tail} (rendered from the start of the piece)"
        ),
        Exactness::Preview { from_frame } => format!(
            "section `{section}`: preview, not exact: {window}{preview_tail} rendered from a cold start at {:.2}s (frame {from_frame}); notes struck before then are re-attacked there and anything ringing from earlier is missing",
            seconds(from_frame)
        ),
    })
}

/// Options of `mz render`.
#[derive(Debug, Default, Clone)]
pub struct RenderArgs<'a> {
    pub out: Option<&'a Path>,
    pub receipt: bool,
    pub section: Option<&'a str>,
    /// Skip native or plugin stem reads. Vocal phrases and checkpoints remain eligible.
    pub fresh: bool,
    /// Skip vocal phrase reads, so the vocal backend sings every phrase.
    pub fresh_vocals: bool,
    /// Audition the section from a cold start instead of rendering it exactly.
    pub preview: bool,
    /// Just the mix of these tracks (all of them when empty).
    pub only: &'a [String],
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
    pub(crate) fn audio(self) -> AudioOutput {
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
pub(crate) fn emit_clipped(path: &Path, samples: u64, format: SampleFormat) {
    if samples > 0 {
        emit_render_warnings(&[RenderWarning::Clipped {
            path: path.to_owned(),
            samples,
            bits: format.bits(),
        }]);
    }
}

/// The same progress signal serves direct renders and worker telemetry.
#[derive(Default)]
pub(crate) struct PrepassProgress(std::sync::atomic::AtomicU8);

impl PrepassProgress {
    pub(crate) fn update(&self, p: muz_render::RenderProgress) -> bool {
        use std::sync::atomic::Ordering;
        if p.prepass {
            let bucket = (p.fraction() * 10.0) as u8;
            if self.0.fetch_max(bucket + 1, Ordering::Relaxed) <= bucket {
                eprintln!(
                    "Preparing missing plugin stems across the full piece ({}%, {} of {} frames)",
                    bucket * 10,
                    p.frame,
                    p.last_frame
                );
            }
        } else if self.0.swap(0, Ordering::Relaxed) > 0 {
            eprintln!("Rendering the requested interval");
        }
        true
    }
}

fn write_receipt(wav: &Path, mut receipt: Box<muz_proto::RecordingReceipt>) -> Result<PathBuf> {
    use std::io::Write;
    let mut name = wav.as_os_str().to_owned();
    name.push(".receipt.json");
    let path = PathBuf::from(name);
    receipt.file_sha256 = Some(muz_render::file_sha256(wav)?);
    let temp = path.with_file_name(format!(".{}.tmp", muz_workspace::generate_ulid()));
    let mut file = std::fs::File::create_new(&temp)?;
    let result = (|| -> Result<()> {
        serde_json::to_writer_pretty(&mut file, &receipt)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        std::fs::rename(&temp, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result?;
    Ok(path)
}

pub fn run_render(path: &Path, args: &RenderArgs<'_>) -> Result<String> {
    if args.preview && args.section.is_none() {
        return Err(usage(
            "`--preview` auditions one section; name it with `--section`",
        ));
    }
    let mut daemon = cli_daemon::attach_render(&args.daemon, path, "render")?;
    let mut ws = compile_or_report(path)?;
    let mut request = match args.section {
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
    if !args.only.is_empty() {
        request = request.only(RenderOnly::Tracks(args.only.iter().cloned().collect()));
        request.overrides.insert("only".into(), args.only.join(","));
    }
    let mut topo = request.narrow(&mut ws).map_err(render_error)?;
    if let Some(tail) = args.tail {
        if !(tail.is_finite() && tail >= 0.0) {
            return Err(usage(format!(
                "`--tail` must be a non-negative number of seconds, found {tail}"
            )));
        }
        topo.spine.tail_s = Some(tail);
        std::sync::Arc::make_mut(&mut ws.topology).spine.tail_s = Some(tail);
    }
    let plan = PerformancePlan::owned(&ws, topo);
    let topo = plan.topology();
    emit_performance_warnings(&plan);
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
        fresh: args.fresh_vocals,
        fallback: args.vocals,
        ..Default::default()
    };

    request.receipt = args.receipt;
    if let Some(tail) = args.tail {
        request.overrides.insert("tail_s".into(), tail.to_string());
    }
    if args.fresh {
        request.overrides.insert("fresh".into(), "true".into());
    }
    if args.fresh_vocals {
        request
            .overrides
            .insert("fresh_vocals".into(), "true".into());
    }
    let rate = args.output.sample_rate;
    let (output, piece_name, fallback_parts) = match daemon.as_mut() {
        Some(session) => {
            let piece_name = topo.piece_name.clone();
            let (output, warnings) =
                cli_daemon::render(session, &ws, args.tail, vocals, &request, rate)
                    .map_err(cli_daemon::render_failure)?;
            let parts = vocal_fallback_parts(warnings.iter().map(|w| w.code));
            (output, piece_name, parts)
        }
        None => {
            let profile = std::env::var("MZ_PROFILE").ok();
            if let Some(mode) = profile
                .as_deref()
                .filter(|m| matches!(*m, "1" | "full" | "audition"))
            {
                let mut live =
                    prepare_render(plan.clone(), vocals, false, mode == "audition", rate)?;
                render_profile::measure(&mut live, mode != "1", mode == "audition")?;
            }
            let mut prepared = prepare_render(plan, vocals, true, false, rate)?;
            let parts = vocal_fallback_parts(prepared.warnings.iter().map(RenderWarning::code));
            let offline_profile = profile.as_deref() == Some("offline");
            if offline_profile {
                prepared.executor.set_node_profiling(true);
            }
            let progress = PrepassProgress::default();
            let output = prepared
                .render_monitored(&request, &|p| progress.update(p))
                .map_err(render_error)?;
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
    if !args.only.is_empty() {
        message.push_str(&format!("\nonly: {}", args.only.join(", ")));
    }
    if let Some(scope) = describe_section_render(&output, rate) {
        message.push('\n');
        message.push_str(&scope);
    }
    if let Some(note) = describe_vocal_fallback(fallback_parts) {
        message.push('\n');
        message.push_str(&note);
    }
    if args.receipt {
        use std::fmt::Write;
        let receipt = output
            .receipt
            .context("render returned no recording evidence")?;
        for (id, decision) in &receipt.cache {
            write!(
                &mut message,
                "\n{id} {} {} ({})",
                decision.kind, decision.lookup, decision.action
            )?;
        }
        let path = write_receipt(&out_path, receipt)?;
        write!(
            &mut message,
            "\nRecording receipt saved to {}",
            path.display()
        )?;
    }
    Ok(message)
}

/// Says that a render used the built-in voice for parts whose external
/// vocal backend failed (`--allow-vocal-fallback`).
pub(crate) fn describe_vocal_fallback(parts: usize) -> Option<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_section_report_counts_the_tail_it_writes() {
        let output = RenderOutput {
            receipt: None,
            section: Some("outro".into()),
            master: (Vec::new(), Vec::new()),
            stems: Default::default(),
            buses: Default::default(),
            nodes: Default::default(),
            start_frame: 6_912_000,
            end_frame: 7_142_400,
            tail_frames: 153_600,
            exactness: Exactness::Exact {
                from_checkpoint: None,
            },
            checkpoints_written: 0,
            warnings: Vec::new(),
            lost_events: Default::default(),
        };
        let text = describe_section_render(&output, 48_000).unwrap();
        assert!(
            text.contains("(144.00s..148.80s) of the full render, plus a 3.20s tail"),
            "{text}"
        );
    }
}
