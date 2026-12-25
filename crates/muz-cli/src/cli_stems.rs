//! `mz stems`: render every track (and the chosen buses) of a piece, or of
//! one section, to WAV and/or WavPack files as it renders.

use crate::cli_render::{
    AudioOutput, OutputFlags, describe_section_render, describe_vocal_fallback, emit_clipped,
    emit_performance_warnings, emit_render_warnings, prepare_render, render_error, vocal_fallback,
    vocal_fallback_parts,
};
use crate::errors::usage;
use crate::{cli_daemon, compile_or_report};
use anyhow::{Context, Result};
use muz_render::{
    AudioFileKind, Capture, CaptureFiles, Checkpoints, RenderError, RenderOnly, RenderOutput,
    RenderRequest, SampleFormat, SectionMode, Selection, VocalFallback, VocalPolicy,
    ensure_renderable_topology,
};
use muz_types::SessionTopology;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// `mz stems` arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct StemsCmd {
    /// Path to a `.mz` piece or part file, or piece directory
    path: PathBuf,
    /// Output directory for exported stems (default: `<piece_root>/stems`)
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
    /// Audition `--section` from a cold start one second before it, rendering only what the
    /// exported tracks and buses need: earlier notes are re-attacked and earlier tails are missing
    #[arg(long, requires = "section")]
    preview: bool,
    /// File format of each stem
    #[arg(long, value_enum, default_value_t = StemFormat::Both)]
    format: StemFormat,
    /// Fall back to the built-in voice when the external vocal backend is unavailable (noted in the output)
    #[arg(long)]
    allow_vocal_fallback: bool,
    #[command(flatten)]
    output: OutputFlags,
    #[command(flatten)]
    daemon: cli_daemon::DaemonFlags,
}

/// `mz stems`.
pub(crate) fn run(cmd: StemsCmd) -> Result<()> {
    let args = StemArgs {
        out_dir: cmd.out_dir.as_deref(),
        buses: cmd.buses,
        only: &cmd.only,
        section: cmd.section.as_deref(),
        preview: cmd.preview,
        format: cmd.format,
        vocals: vocal_fallback(cmd.allow_vocal_fallback),
        checkpoints: Checkpoints::Default,
        output: cmd.output.audio(),
        daemon: cmd.daemon.choice(),
    };
    crate::cli_output::report(run_stems(&cmd.path, &args)?)
}

/// Audio formats `mz stems` writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum StemFormat {
    /// WAV (32-bit float unless `--bit-depth` says otherwise)
    Wav,
    /// Lossless 32-bit float WavPack
    Wavpack,
    /// Both WAV and WavPack, side by side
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
    /// Just this section, rendered exactly unless `preview` is set.
    pub section: Option<&'a str>,
    /// Audition the section from a cold start, without the tracks and buses
    /// the stems do not need.
    pub preview: bool,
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
    if args.preview && args.section.is_none() {
        return Err(usage(
            "`--preview` auditions one section; name it with `--section`",
        ));
    }
    let mut daemon = cli_daemon::attach_render(&args.daemon, path, "stems")?;
    let mut ws = compile_or_report(path)?;
    let (tracks, buses) = stem_selection(&ensure_renderable_topology(&ws), args)?;
    let request = match (args.section, args.preview) {
        (Some(section), true) => {
            RenderRequest::section(section, SectionMode::Preview).only(RenderOnly::Captures)
        }
        (Some(section), false) => RenderRequest::section(section, SectionMode::Exact),
        (None, _) => RenderRequest::full(),
    }
    .stems(tracks.clone())
    .buses(buses.clone())
    .checkpoints(args.checkpoints.clone());
    let topo = request.narrow(&mut ws).map_err(render_error)?;
    let plan = muz_perform::PerformancePlan::owned(&ws, topo);
    let topo = plan.topology();
    emit_performance_warnings(&plan);
    let stems_dir = args
        .out_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ws.source.root_dir.join("stems"));
    std::fs::create_dir_all(&stems_dir)?;

    let vocals = VocalPolicy {
        fresh: false,
        fallback: args.vocals,
        ..Default::default()
    };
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
    // An exact section says so by its scope; a preview says what it lacks.
    let preview_note = |output: &RenderOutput| {
        args.preview
            .then(|| describe_section_render(output, rate))?
    };
    let (section, note, fallback_parts, written) = match daemon.as_mut() {
        Some(session) => {
            let (output, warnings) = cli_daemon::render(session, &ws, None, vocals, &request, rate)
                .map_err(cli_daemon::render_failure)?;
            let parts = vocal_fallback_parts(warnings.iter().map(|w| w.code));
            let note = preview_note(&output);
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
            (section, note, parts, written)
        }
        None => {
            let mut prepared = prepare_render(plan, vocals, true, false, rate)?;
            let parts = vocal_fallback_parts(prepared.warnings.iter().map(|w| w.code()));
            let output = prepared
                .render_streamed(&request, &mut files, &|_| true)
                .map_err(render_error)?;
            emit_render_warnings(&output.warnings);
            let written = files.finish().context("failed writing stems")?;
            (
                output.section.clone(),
                preview_note(&output),
                parts,
                written,
            )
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
    if let Some(note) = note {
        message.push('\n');
        message.push_str(&note);
    }
    if let Some(note) = describe_vocal_fallback(fallback_parts) {
        message.push('\n');
        message.push_str(&note);
    }
    Ok(message)
}
