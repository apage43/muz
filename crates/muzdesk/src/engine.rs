//! Live multi-threaded audio synthesis engine (`DeskAudioEngine`) decoupled from
//! the audio output sink via an `rtrb` SPSC ring buffer and `muz_rt::PcmRingCursors`.
//!
//! - When `silent == false`: opens `cpal` default output device; callback only pops
//!   from the SPSC ring (zero allocation, zero locks).
//! - When `silent == true`: runs [`NullSink`] draining 480-frame blocks at real-time
//!   48kHz pace without ever touching `cpal` or `/dev/snd`.

mod dependencies;
mod live_chase;
mod media;
mod plugin_control;
mod remote;
mod remote_meter;
use plugin_control::{PluginControl, report_lost_events, service_plugins};
pub use remote::serve_live_engine;
mod profile;
#[cfg(test)]
mod qualification;
mod telemetry;
use live_chase::{ChaseContext, LiveChase, catch_up, live_param_events, score_events};
pub use live_chase::{
    LIVE_CHECKPOINT_BUDGET_BYTES, LIVE_CHECKPOINT_INTERVAL_SECS, LIVE_PRE_ROLL_SECS, SeekMode,
};
pub use profile::{DeskBlockProfile, profile_workspace};
use telemetry::{Latest, redraw_relay};

use crate::daemon_link::{DaemonLink, ShmPublisher, TelemetryRegion, daemon_job};
use crate::mix::LiveMixState;
use crate::player::{BounceClip, BouncePlayer, MatchedPair};
use crate::rt_sched::{RealtimeScheduling, promote_current_thread};
use crate::state::{AbxSide, BgJobEntry, OfflineMix};
use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use muz_graph::{AuditionCache, GraphError, GraphExecutor, LiveMixOverride, WorkerSetup};
use muz_kernels::GainKernel;
#[cfg(test)]
use muz_perform::lower_part_performed;
use muz_perform::{GestureSchedule, PerformedTone};
use muz_proto::{ShmTelemetrySnapshot, VocalSynthRequest};
pub use muz_render::ensure_renderable_topology;
use muz_render::{
    LivePlugins, PerformFailures, PluginLoader, PrepareOptions, PreparedRender, RenderError,
    RenderProgress, RenderRequest, RenderScope, RenderWarning, SectionMode, Selection,
    VocalFallback, VocalPolicy, explicit_tail_seconds, synthesize_vocal_part,
};
use muz_rt::{AudioBlock, AudioKernel, PcmRingCursors, SnapshotBlob, SnapshotError};
use muz_score::{CompiledWorkspace, ScoreEvent, compile_source_str, compile_target};
use muz_types::{
    CANONICAL_PPQ, DefId, DeviceCategory, DeviceInstanceSpec, FormSpine, GestureEvent, GestureKind,
    NodeId, ParamIdx, RenderHorizon, ScoreTick, Seconds, SessionTopology, TickSpan, TransportSlice,
    live_param_gesture,
};
use muz_workspace::{
    CANONICAL_VOCAL_SAMPLE_RATE, build_vocal_synth_requests, telemetry_shm_path, vocal_piece_frames,
};
#[cfg(test)]
use muz_workspace::{DEFAULT_VOCAL_VIBRATO_DELAY_S, DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS};
use rune::Waker;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;
pub const ENGINE_BLOCK_FRAMES: usize = 256;
pub const RING_CAPACITY_FRAMES: usize = 4096;
/// Live blocks between per-node CPU measurements: the mixer's meters are sampled, so the
/// node clocks do not run on every block.
pub const NODE_CPU_SAMPLE_BLOCKS: u64 = 8;
/// How long the telemetry keeps reporting the slowest block's load.
pub const LOAD_PEAK_HOLD: Duration = Duration::from_secs(2);
/// Longest stretch of seek catch-up rendering between two looks at the command queue.
const CATCH_UP_SLICE: Duration = Duration::from_millis(4);

/// Frames the producer keeps queued beyond one output callback, so a callback that arrives
/// a little early still finds its audio.
pub const RING_SLACK_FRAMES: usize = 2 * ENGINE_BLOCK_FRAMES;
/// Output callback size assumed until the sink has asked for audio once.
pub const RING_ASSUMED_CALLBACK_FRAMES: usize = 512;

/// Queue depth the producer fills the output ring to: the largest callback the sink has
/// asked for plus [`RING_SLACK_FRAMES`], rounded up to whole engine blocks. Everything
/// queued is monitoring latency, so the ring is never kept full for its own sake.
pub fn ring_target_fill_frames(callback_frames: usize) -> usize {
    (callback_frames.max(1) + RING_SLACK_FRAMES)
        .div_ceil(ENGINE_BLOCK_FRAMES)
        .saturating_mul(ENGINE_BLOCK_FRAMES)
        .min(RING_CAPACITY_FRAMES)
}

/// Embedded fallback score (`examples/centrifuge_band.mz`) used when launched without
/// a project path and no local `.mz` files exist on disk.
pub const EMBEDDED_CENTRIFUGE: &str = include_str!("../../../examples/centrifuge_band.mz");

/// Compile a resolved concrete `.mz` file or piece directory (falling back to the
/// embedded `examples/centrifuge_band.mz` piece when `target` is `None` or fails).
pub fn compile_concrete_target(
    target: Option<&Path>,
    status_override: Option<String>,
) -> (CompiledWorkspace, Option<PathBuf>, String) {
    if let Some(p) = target {
        let has_mz = if p.is_file() {
            p.extension().is_some_and(|e| e == "mz")
        } else if p.is_dir() {
            crate::library::is_piece_dir(p) || crate::library::dir_has_direct_mz(p)
        } else {
            false
        };
        if has_mz {
            let short_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("piece.mz");
            match compile_target(p) {
                Ok(ws) if !ws.topology.spine.sections.is_empty() => {
                    let root = if p.is_file() {
                        p.parent().unwrap_or(p).to_path_buf()
                    } else {
                        p.to_path_buf()
                    };
                    let msg = status_override.unwrap_or_else(|| format!("Loaded {short_name}"));
                    return (ws, Some(root), msg);
                }
                Ok(ws) => {
                    let root = if p.is_file() {
                        p.parent().unwrap_or(p).to_path_buf()
                    } else {
                        p.to_path_buf()
                    };
                    let msg = status_override
                        .unwrap_or_else(|| format!("Loaded {short_name} (empty form)"));
                    return (ws, Some(root), msg);
                }
                Err(diags) => {
                    let err_msg = diags
                        .first()
                        .map(|d| d.message.clone())
                        .unwrap_or_else(|| "compile failed".into());
                    let fallback = compile_embedded_centrifuge();
                    return (
                        fallback,
                        Some(if p.is_file() {
                            p.parent().unwrap_or(p).to_path_buf()
                        } else {
                            p.to_path_buf()
                        }),
                        format!("Compile error in {short_name}: {err_msg}"),
                    );
                }
            }
        } else {
            let short_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("folder");
            let fallback = compile_embedded_centrifuge();
            let root = if p.is_dir() {
                Some(p.to_path_buf())
            } else {
                p.parent().map(Path::to_path_buf)
            };
            return (
                fallback,
                root,
                format!("No .mz in {short_name}; loaded demo piece"),
            );
        }
    }

    let ws = compile_embedded_centrifuge();
    (ws, None, "Loaded embedded centrifuge_band.mz".into())
}

/// Resolve and compile the target `.mz` workspace:
/// 1. Explicit `path` if provided (supports single `.mz` file, piece dir with
///    `spine.mz`/`piece.mz`/`song.mz`, or a multi-piece library directory).
/// 2. `default_library` in `$XDG_CONFIG_HOME/mz/desk.toml`.
/// 3. `$MZ_LIBRARY`.
/// 4. Current working directory if it is a piece.
/// 5. `examples/centrifuge_band.mz` on disk if present.
/// 6. Embedded `examples/centrifuge_band.mz` compiled in-memory.
pub fn compile_default_or_target(
    path: Option<&Path>,
) -> (CompiledWorkspace, Option<PathBuf>, String) {
    if path.is_some_and(Path::is_file) {
        return compile_concrete_target(path, None);
    }
    let (_, resolved) = crate::library::LibraryQuery::for_launch(path).scan();
    compile_concrete_target(resolved.compile_target.as_deref(), None)
}

pub fn compile_embedded_centrifuge() -> CompiledWorkspace {
    compile_source_str("examples/centrifuge_band.mz", EMBEDDED_CENTRIFUGE)
        .expect("embedded examples/centrifuge_band.mz must compile cleanly")
}

/// Real-time adapter around `VocalPlaybackKernel` that silences output while
/// `mz desk` transport is paused (e.g. during live QWERTY auditioning on a fixed frame).
struct DeskVocalKernel {
    inner: Box<dyn AudioKernel>,
    playing: Arc<AtomicBool>,
}

impl SnapshotBlob for DeskVocalKernel {
    fn snapshot_byte_len(&self) -> usize {
        self.inner.snapshot_byte_len()
    }

    fn write_snapshot(&self, sample_rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        self.inner.write_snapshot(sample_rate, dst)
    }

    fn read_snapshot(&mut self, sample_rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        self.inner.read_snapshot(sample_rate, src)
    }
}

impl AudioKernel for DeskVocalKernel {
    fn node_id(&self) -> NodeId {
        self.inner.node_id()
    }

    fn horizon(&self) -> RenderHorizon {
        self.inner.horizon()
    }

    fn reset(&mut self, sample_rate: u32) {
        self.inner.reset(sample_rate);
    }

    fn process(
        &mut self,
        transport: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        if !self.playing.load(Ordering::Relaxed) {
            for out in audio.outputs.iter_mut() {
                let n = audio.frames.min(out.len());
                out[..n].fill(0.0);
            }
            return muz_rt::ProcessStatus::SOUNDING;
        }
        self.inner.process(transport, events, audio)
    }
}

/// Minimum ring-out window past score end before silence-detection sleeps live playback.
const LIVE_TAIL_MIN_SECS: f64 = 0.25;
/// Continuous quiet duration below `LIVE_TAIL_SILENCE_PEAK` required to auto-stop live ring-out.
const LIVE_TAIL_SILENCE_HOLD_SECS: f64 = 0.60;
/// Peak floor for auto-sleeping live playback ring-out (-80 dBFS).
const LIVE_TAIL_SILENCE_PEAK: f32 = 1e-4;
/// Safety cap so infinite-feedback effects eventually sleep (extended if declared `tail` is longer).
const LIVE_TAIL_MAX_SECS: f64 = 30.0;

pub(crate) fn build_vocal_synth_requests_for_track(
    ws: &CompiledWorkspace,
    part_id: &str,
    dev: Option<&DeviceInstanceSpec>,
    tones: &[PerformedTone],
    _sample_rate: u32,
    topo: &SessionTopology,
) -> Result<Vec<VocalSynthRequest>> {
    let total_frames = vocal_piece_frames(topo, CANONICAL_VOCAL_SAMPLE_RATE);
    build_vocal_synth_requests(
        ws,
        part_id,
        dev,
        tones,
        CANONICAL_VOCAL_SAMPLE_RATE,
        total_frames,
    )
}

/// Synthesize all vocal tracks in `ws` off the UI thread (warming the shared 48 kHz
/// disk `VocalCache` so reloading the audio engine and CLI renders share the exact
/// synthesized audio immediately).
pub fn synthesize_workspace_vocals_offline(
    plan: &muz_perform::PerformancePlan<'_>,
    fresh: bool,
    cancel: &AtomicBool,
    mut progress: impl FnMut(&str, usize),
) -> Result<usize> {
    let ws = plan.workspace();
    let topo = plan.topology();
    let dev_by_id: BTreeMap<NodeId, _> = topo.devices.iter().map(|d| (d.node_id, d)).collect();
    let total_frames = vocal_piece_frames(topo, CANONICAL_VOCAL_SAMPLE_RATE);
    let mut synthesized_tracks = 0usize;
    for tr in &topo.tracks {
        ensure_render_running(cancel)?;
        let Some(nid) = tr.instrument_node else {
            continue;
        };
        let Some(dev) = dev_by_id.get(&nid) else {
            continue;
        };
        if dev.spec.category != DeviceCategory::VocalSynth {
            continue;
        }
        let Some(part_id) = tr.part_id.as_deref() else {
            continue;
        };
        let Some(version) = plan.track(&tr.track_id) else {
            continue;
        };
        let part = version.written();
        let performed = version
            .performed()
            .map_err(|e| anyhow::anyhow!("vocal lower failed for `{part_id}`: {e}"))?;
        let reqs = build_vocal_synth_requests(
            ws,
            part_id,
            Some(dev),
            &performed.tones,
            CANONICAL_VOCAL_SAMPLE_RATE,
            total_frames,
        )?;
        let has_lyrics = performed.tones.iter().any(|t| !t.lyric.trim().is_empty())
            || !part.score.syllables.is_empty();
        let policy = VocalPolicy {
            fresh,
            fallback: VocalFallback::Error,
            ..Default::default()
        };
        progress(&tr.track_id, 0);
        let (_, warnings) = synthesize_vocal_part(
            part_id,
            Some(&ws.source.root_dir),
            &reqs,
            has_lyrics,
            &policy,
            CANONICAL_VOCAL_SAMPLE_RATE,
            total_frames,
            Some(&mut |done| progress(&tr.track_id, done)),
        )
        .map_err(render_error)?;
        report_warnings(&warnings);
        synthesized_tracks += 1;
    }
    Ok(synthesized_tracks)
}

/// Reports a render failure with its code, keeping the typed error in the chain.
fn render_error(error: RenderError) -> anyhow::Error {
    let message = error.to_diagnostic().to_string();
    anyhow::Error::new(error).context(message)
}

pub(crate) fn warning_location(d: &muz_types::Diagnostic) -> String {
    if d.file.is_empty() {
        return String::new();
    }
    format!(" ({} bytes {}..{})", d.file, d.span.start, d.span.end)
}

/// Problems that did not stop a render, on stderr; returns their text for the desk.
fn report_warnings(warnings: &[RenderWarning]) -> Vec<String> {
    warnings
        .iter()
        .map(|warning| {
            let d = warning.to_diagnostic();
            let message = warning_location(&d);
            eprintln!("{}{}", d, message);
            format!("{}{message}", d.message)
        })
        .collect()
}

/// All local offline jobs, including unsaved edits and CPU sampling, keep
/// their graph here but host each external module in a supervised child.
pub(crate) fn offline_options(sample_rate: u32) -> PrepareOptions {
    PrepareOptions {
        plugin_hosting: muz_render::PluginHosting::isolated_mz(),
        #[cfg(test)]
        plugin_loader: Some(muz_render::testing::fake_plugin_loader),
        sample_rate,
        vocals: VocalPolicy {
            fallback: VocalFallback::AllowBuiltin,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Prepares `ws` for an offline desk render (A/B clips, freeze, Render & Play, CPU
/// profile) through the shared render pipeline: the same topology, performed events,
/// vocals and plugins as `mz render`. These are auditions, so a failing external
/// vocal backend does not stop them: the built-in voice sings and the render reports
/// it ([`RenderWarning::VocalBackendFailed`]); `mz render` and the desk's explicit
/// vocal synthesis keep failing instead.
fn prepare_offline(ws: &CompiledWorkspace, sample_rate: u32) -> Result<PreparedRender> {
    let options = offline_options(sample_rate);
    let prepared = PreparedRender::prepare(ws, ensure_renderable_topology(ws), &options)
        .map_err(render_error)?;
    report_warnings(&prepared.warnings);
    Ok(prepared)
}

fn ensure_render_running(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(render_error(RenderError::Cancelled));
    }
    Ok(())
}

/// A progress monitor for a cancellable background render: stores the percentage
/// done (2..=99) in `progress_pct` and stops when `cancel` is set.
pub(crate) fn job_monitor(job: &BgJobEntry) -> impl Fn(RenderProgress) -> bool + '_ {
    let update = background_monitor(&job.cancel, &job.progress_pct);
    move |progress| {
        job.prepass.store(progress.prepass, Ordering::Relaxed);
        update(progress)
    }
}

pub(crate) fn background_monitor<'a>(
    cancel: &'a AtomicBool,
    progress_pct: &'a AtomicU8,
) -> impl Fn(RenderProgress) -> bool + 'a {
    move |progress| {
        let pct = (progress.fraction() * 98.0).clamp(2.0, 99.0) as u8;
        progress_pct.store(pct, Ordering::Relaxed);
        !cancel.load(Ordering::Relaxed)
    }
}

/// Only an unmodified score can share the daemon render or its cached state.
/// A saved score can still use local caches while disconnected.
pub(crate) enum RenderOrigin<'a> {
    Score(Option<&'a DaemonLink>),
    Modified,
}

pub(crate) struct DeskAudio {
    pub output: muz_render::RenderOutput,
    /// What plugins heard in this audio lost. Kept on disk, it would play again
    /// without the warning, so it is not to be kept.
    pub damage: Option<String>,
}

/// What a render's captures (its master, when it names none) are made from.
struct CaptureRoute {
    /// The edges that sound: not those a mute or a solo closes.
    edges: Vec<muz_types::AudioEdge>,
    captures: Vec<NodeId>,
    paths: BTreeMap<NodeId, String>,
}

impl CaptureRoute {
    fn new(topology: &SessionTopology, mix: &OfflineMix, request: &RenderRequest) -> Self {
        let mut captures = request.nodes.clone();
        if captures.is_empty() {
            let master = topology.buses.iter().find(|bus| bus.bus_id == "master");
            captures.extend(master.map(muz_render::bus_output_node));
        }
        let live = &mix.live;
        let silent = |node| live.overrides.get(node).is_some_and(|mix| !mix.audible);
        Self {
            edges: topology
                .edges
                .iter()
                .filter(|edge| {
                    !silent(&edge.from) && !live.muted_edges.contains(&(edge.from, edge.to))
                })
                .cloned()
                .collect(),
            captures,
            paths: topology
                .devices
                .iter()
                .map(|device| (device.node_id, device.path.clone()))
                .collect(),
        }
    }

    /// Names the plugins whose lost events are heard in the captures.
    fn damage(&self, lost: &BTreeMap<NodeId, u64>) -> Option<String> {
        let heard: Vec<_> = lost
            .iter()
            .filter(|&(&node, _)| {
                let reached = muz_render::downstream(&self.edges, [node]);
                self.captures
                    .iter()
                    .any(|capture| reached.contains(capture))
            })
            .map(|(node, &count)| {
                let device = self.paths.get(node).cloned();
                lost_events_message(device.unwrap_or_else(|| format!("node {}", node.0)), count)
            })
            .collect();
        (!heard.is_empty()).then(|| heard.join("; "))
    }
}

pub(crate) fn lost_events_message(device: String, count: u64) -> String {
    RenderWarning::PluginEventsDropped { device, count }.to_string()
}

pub(crate) fn render_desk_audio(
    ws: &CompiledWorkspace,
    mut topology: SessionTopology,
    mix: OfflineMix,
    origin: RenderOrigin<'_>,
    request: &RenderRequest,
    sample_rate: u32,
    job: &BgJobEntry,
) -> Result<DeskAudio> {
    ensure_render_running(&job.cancel)?;
    let route = CaptureRoute::new(&topology, &mix, request);
    let origin = if mix.is_neutral() {
        origin
    } else {
        RenderOrigin::Modified
    };
    if let RenderOrigin::Score(daemon) = origin
        && let Some(output) = daemon_job(
            daemon,
            ws,
            request,
            sample_rate,
            &job.cancel,
            (&job.progress_pct, Some(&job.prepass)),
            None,
        )
    {
        return output.map(|r| DeskAudio {
            damage: route.damage(&r.output.lost_events),
            output: r.output,
        });
    }
    for track in &mut topology.tracks {
        if mix.score_muted.contains(&track.track_id) {
            track.part_id = None;
        }
    }
    for device in &mut topology.devices {
        for (&(_, param), &value) in mix
            .params
            .range((device.node_id, ParamIdx(0))..=(device.node_id, ParamIdx(u16::MAX)))
        {
            if let Some(existing) = device.param_values.iter_mut().find(|(id, _)| *id == param) {
                existing.1 = value;
            } else {
                device.param_values.push((param, value));
            }
        }
    }
    topology
        .automations
        .retain(|lane| !mix.params.contains_key(&(lane.target_node, lane.param)));
    let options = offline_options(sample_rate);
    let mut prepared = PreparedRender::prepare(ws, topology, &options)?;
    let mut request = request.clone();
    if matches!(origin, RenderOrigin::Modified) {
        prepared
            .executor
            .set_render_mix(mix.live.overrides, mix.live.muted_edges);
        request = request
            .checkpoints(muz_render::Checkpoints::Off)
            .stem_cache(muz_render::StemCaching::Off);
    }
    report_warnings(&prepared.warnings);
    let output = prepared.render_monitored(&request, &job_monitor(job))?;
    report_warnings(&output.warnings);
    Ok(DeskAudio {
        damage: route.damage(&output.lost_events),
        output,
    })
}

/// Earliest `ScoreTick` across all parts that has a sounding event (aligned to its section start
/// if it is in the first bar of that section, otherwise the event tick itself). Returns 0 if empty.
pub fn first_sounding_tick(ws: &CompiledWorkspace) -> ScoreTick {
    let mut earliest: Option<ScoreTick> = None;
    for part in ws.parts.values() {
        for ev in &part.score.events {
            let ScoreEvent::Voicing { at, tones, .. } = ev;
            if !tones.is_empty() {
                earliest = Some(match earliest {
                    Some(cur) if cur <= *at => cur,
                    _ => *at,
                });
            }
        }
    }
    let Some(tick) = earliest else {
        return ScoreTick::ZERO;
    };
    // Snap to section start if within the first bar of that section so PLAY starts cleanly on a downbeat.
    for sec in &ws.topology.spine.sections {
        if tick >= sec.span.start && tick < sec.span.end {
            if tick.0 - sec.span.start.0 < sec.meter.bar_ticks().0 {
                return sec.span.start;
            }
            return tick;
        }
    }
    tick
}

/// The exact render of `span` (at least half a second, at most 30 s) that an A/B clip plays.
pub fn span_clip_request(spine: &FormSpine, span: TickSpan, sample_rate: u32) -> RenderRequest {
    let start_sec = spine.ticks_to_seconds(span.start).0;
    let end_sec = spine.ticks_to_seconds(span.end).0.max(start_sec + 0.5);
    let start_frame = (start_sec * sample_rate as f64).round().max(0.0) as u64;
    let frames = (((end_sec - start_sec) * sample_rate as f64).ceil() as u64)
        .clamp(256, u64::from(sample_rate) * 30);
    RenderRequest {
        scope: RenderScope::Span {
            frames: start_frame..start_frame + frames,
            mode: SectionMode::Exact,
        },
        ..RenderRequest::full()
    }
}

/// Render a `TickSpan` of a `CompiledWorkspace` offline into a `BounceClip` (for
/// live-vs-staged A/B/X). The span is rendered exactly: notes struck before it that
/// sound into it are heard, as in the full render.
pub fn render_workspace_span_clip(
    label: impl Into<String>,
    ws: &CompiledWorkspace,
    span: TickSpan,
    sample_rate: u32,
) -> Result<BounceClip> {
    render_workspace_span_monitored(
        label,
        ws,
        span,
        sample_rate,
        &AtomicBool::new(false),
        &AtomicU8::new(0),
    )
}

pub(crate) fn render_workspace_span_monitored(
    label: impl Into<String>,
    ws: &CompiledWorkspace,
    span: TickSpan,
    sample_rate: u32,
    cancel: &AtomicBool,
    progress_pct: &AtomicU8,
) -> Result<BounceClip> {
    ensure_render_running(cancel)?;
    let mut prepared = prepare_offline(ws, sample_rate)?;
    let request = span_clip_request(&prepared.topology.spine, span, sample_rate);
    let output = prepared
        .render_monitored(&request, &background_monitor(cancel, progress_pct))
        .map_err(render_error)?;
    report_warnings(&output.warnings);
    let (l, r) = output.master;
    Ok(BounceClip::from_planar(label, &l, &r, sample_rate))
}

/// Offline-render a single track's stereo stem (from frame 0 through the piece's
/// tail) so [`EngineCmd::SetFrozenInput`] can substitute cached PCM while keeping
/// downstream fader, pan, sends, M/S, and meters completely live.
pub fn render_track_stem_offline(
    ws: &CompiledWorkspace,
    track_id: &str,
    sample_rate: u32,
    cancel: &AtomicBool,
    progress_pct: &AtomicU8,
) -> Result<FrozenStem> {
    ensure_render_running(cancel)?;
    progress_pct.store(2, Ordering::Relaxed);
    let mut prepared = prepare_offline(ws, sample_rate)?;
    let request = RenderRequest::full().stems(Selection::Only([track_id.to_owned()].into()));
    let mut output = prepared
        .render_monitored(&request, &background_monitor(cancel, progress_pct))
        .map_err(render_error)?;
    report_warnings(&output.warnings);
    let stem = output.stems.remove(track_id).unwrap_or_default();
    progress_pct.store(100, Ordering::Relaxed);
    Ok(Arc::new(stem))
}

/// Offline-render the entire piece and its tail for glitch-free "Render & Play"
/// playback, with progress reporting and cancellation.
pub fn render_piece_bounce_offline(
    label: impl Into<String>,
    ws: &CompiledWorkspace,
    sample_rate: u32,
    cancel: &AtomicBool,
    progress_pct: &AtomicU8,
) -> Result<BounceClip> {
    ensure_render_running(cancel)?;
    progress_pct.store(2, Ordering::Relaxed);
    let mut prepared = prepare_offline(ws, sample_rate)?;
    let output = prepared
        .render_monitored(
            &RenderRequest::full(),
            &background_monitor(cancel, progress_pct),
        )
        .map_err(render_error)?;
    report_warnings(&output.warnings);
    let (l, r) = output.master;
    progress_pct.store(100, Ordering::Relaxed);
    Ok(BounceClip::from_planar(label, &l, &r, sample_rate))
}

/// Offline CPU profiling pass measuring per-node CPU % across a representative slice
/// of 64 engine blocks from the first sounding note.
pub fn measure_piece_cpu_offline(
    ws: &CompiledWorkspace,
    sample_rate: u32,
) -> Result<BTreeMap<NodeId, f32>> {
    measure_piece_cpu_monitored(ws, sample_rate, &AtomicBool::new(false), &AtomicU8::new(0))
}

pub(crate) fn measure_piece_cpu_monitored(
    ws: &CompiledWorkspace,
    sample_rate: u32,
    cancel: &AtomicBool,
    progress_pct: &AtomicU8,
) -> Result<BTreeMap<NodeId, f32>> {
    ensure_render_running(cancel)?;
    let mut prepared = prepare_offline(ws, sample_rate)?;
    prepared.executor.set_node_profiling(true);
    let start_tick = first_sounding_tick(ws);
    let start_sec = prepared.topology.spine.ticks_to_seconds(start_tick).0;
    let start_frame = (start_sec * sample_rate as f64).round().max(0.0) as u64;
    let blocks = 64usize;
    let block_budget_us = (ENGINE_BLOCK_FRAMES as f64 / sample_rate as f64) * 1_000_000.0;
    let mut totals: BTreeMap<NodeId, f64> = BTreeMap::new();
    for b in 0..blocks {
        ensure_render_running(cancel)?;
        progress_pct.store((b * 100 / blocks) as u8, Ordering::Relaxed);
        prepared
            .executor
            .try_render_scheduled(
                &prepared.schedule,
                sample_rate,
                start_frame + (b * ENGINE_BLOCK_FRAMES) as u64,
                ENGINE_BLOCK_FRAMES,
            )
            .map_err(|e| anyhow::anyhow!("CPU profile render failed: {e:?}"))?;
        // Profiling drives the executor directly and bypasses render's
        // monitor. A silent block from a failed host is not a valid sample.
        if let Some(error) = prepared.plugin_failure() {
            return Err(render_error(error));
        }
        for &(nid, us) in prepared.executor.node_micros() {
            *totals.entry(nid).or_insert(0.0) += us as f64;
        }
    }
    let out = totals
        .into_iter()
        .map(|(nid, sum_us)| {
            let avg_us = sum_us / blocks as f64;
            let pct = ((avg_us / block_budget_us.max(1.0)) * 100.0) as f32;
            (nid, pct)
        })
        .collect();
    Ok(out)
}

/// Equal-power crossfade length (~10.67 ms at 48 kHz = 2 engine blocks) used when
/// seamlessly hot-swapping a freshly built revision during active playback.
const REVISION_CROSSFADE_FRAMES: usize = ENGINE_BLOCK_FRAMES * 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapMode {
    Seek(ScoreTick),
    Gapless,
}

/// Background-prepared workspace ready for zero-stall swap onto the audio producer thread.
pub struct PreparedRevision {
    seq: u64,
    is_initial: bool,
    mode: SwapMode,
    mix: Option<LiveMixState>,
    frozen: FrozenInputs,
    topo: SessionTopology,
    executor: Option<GraphExecutor>,
    /// The loader's plugin session for this revision, if it hosts plugins.
    plugins: Option<u64>,
    restart_slots: Vec<RestartSlot>,
    schedule: GestureSchedule,
    audition_cache: AuditionCache,
    strip_nodes: Vec<NodeId>,
    total_frames: u64,
    warnings: Vec<String>,
}

impl std::fmt::Debug for PreparedRevision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedRevision")
            .field("seq", &self.seq)
            .field("piece", &self.topo.piece_name)
            .field("total_frames", &self.total_frames)
            .finish_non_exhaustive()
    }
}

/// Previous revision held briefly across `REVISION_CROSSFADE_FRAMES` (~10.67 ms) so
/// hot-swapping mid-playback has zero dropout and zero click, then retired off-thread.
struct FadingRevision {
    /// The outgoing revision's topology, which names the devices of its executor.
    topo: SessionTopology,
    executor: Option<GraphExecutor>,
    plugins: Option<u64>,
    schedule: GestureSchedule,
    audition_cache: AuditionCache,
    frame: u64,
    mix: Option<BTreeMap<NodeId, LiveMixOverride>>,
    xfade_pos: usize,
    xfade_len: usize,
}

/// A frozen track's left and right channels.
pub type FrozenStem = Arc<(Vec<f32>, Vec<f32>)>;

#[derive(Clone, Debug)]
pub struct FrozenInput {
    pub pcm: FrozenStem,
    pub captured: Arc<BTreeSet<NodeId>>,
}

pub type FrozenInputs = Vec<Option<FrozenInput>>;

pub(crate) fn frozen_input_slots(topo: &SessionTopology) -> FrozenInputs {
    let len = topo
        .devices
        .iter()
        .map(|device| device.node_id.0 as usize + 1)
        .max()
        .unwrap_or(0);
    vec![None; len]
}

enum RetiredFrozen {
    Input(FrozenInput),
    Slots(FrozenInputs),
}

impl RetiredFrozen {
    fn release(self) {
        match self {
            Self::Input(input) => drop(input),
            Self::Slots(slots) => drop(slots),
        }
    }
}

fn same_frozen_input(a: Option<&FrozenInput>, b: Option<&FrozenInput>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(&a.pcm, &b.pcm) && Arc::ptr_eq(&a.captured, &b.captured),
        (None, None) => true,
        _ => false,
    }
}

#[derive(Clone)]
pub struct BouncePlayback {
    pub(crate) record_id: u64,
    pcm: FrozenStem,
    start: u64,
    rate: u32,
    tempo: Arc<muz_perform::TempoMap>,
    spine: Arc<FormSpine>,
}

impl std::fmt::Debug for BouncePlayback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BouncePlayback")
            .field("start_frame", &self.start)
            .field("frames", &self.pcm.0.len())
            .field("rate", &self.rate)
            .finish()
    }
}

impl BouncePlayback {
    pub fn new(start: u64, pcm: FrozenStem, rate: u32, spine: &FormSpine) -> Self {
        Self {
            record_id: 0,
            pcm,
            start,
            rate,
            tempo: Arc::new(muz_perform::TempoMap::new(spine)),
            spine: Arc::new(spine.clone()),
        }
    }

    pub fn duration_secs(&self) -> f64 {
        self.pcm.0.len() as f64 / f64::from(self.rate)
    }

    pub(crate) fn start_frame(&self) -> u64 {
        self.start
    }

    #[cfg(test)]
    pub(crate) fn pcm(&self) -> &FrozenStem {
        &self.pcm
    }

    fn end(&self) -> u64 {
        self.start + self.pcm.0.len() as u64
    }

    fn tick_at(&self, frame: u64) -> ScoreTick {
        self.tempo
            .seconds_to_tick(Seconds(frame as f64 / f64::from(self.rate)))
    }

    fn frame_at(&self, tick: ScoreTick) -> u64 {
        (self.spine.ticks_to_seconds(tick).0 * f64::from(self.rate)).round() as u64
    }

    fn render_block(
        &self,
        frame: &mut u64,
        playing: &mut bool,
        looping: bool,
        span: Option<(u64, u64)>,
        left: &mut [f32],
        right: &mut [f32],
    ) -> (f32, f32) {
        let (start, end) = if looping {
            span.map(|(start, end)| (start.max(self.start), end.min(self.end())))
                .filter(|(start, end)| start < end)
                .unwrap_or((self.start, self.end()))
        } else {
            (self.start, self.end())
        };
        let mut peaks = (0.0_f32, 0.0_f32);
        for (left, right) in left.iter_mut().zip(right.iter_mut()) {
            if *frame >= end && looping {
                *frame = start;
            }
            if let Some(index) = frame.checked_sub(self.start).filter(|_| *frame < end) {
                *left = self.pcm.0[index as usize];
                *right = self.pcm.1[index as usize];
                peaks.0 = peaks.0.max(left.abs());
                peaks.1 = peaks.1.max(right.abs());
                *frame += 1;
            } else {
                *left = 0.0;
                *right = 0.0;
                *playing = false;
            }
        }
        if *frame >= end {
            if looping {
                *frame = start;
            } else {
                *playing = false;
            }
        }
        peaks
    }
}

// `Retire` is sent from the audio callback, which must not allocate to box the executor.
#[allow(clippy::large_enum_variant)]
enum LoaderMsg {
    PluginControl(Box<PluginControl>),
    Prepare {
        seq: u64,
        ws: Box<CompiledWorkspace>,
        is_initial: bool,
        mode: SwapMode,
        mix: Option<LiveMixState>,
        frozen: BTreeMap<NodeId, FrozenInput>,
    },
    Retire {
        executor: Option<GraphExecutor>,
        plugins: Option<u64>,
    },
    RetirePrepared(Box<PreparedRevision>),
    /// A hosted plugin asked to be restarted: `old` is its kernel, taken out of the
    /// live graph at a block boundary.
    RestartPlugin {
        session: u64,
        node: NodeId,
        old: Box<dyn AudioKernel>,
    },
    /// A restarted kernel reached the block loop; `leftover` (a kernel for a revision
    /// already retired) is dropped here, next to its plugin.
    RestartSettled {
        session: u64,
        leftover: Option<Box<dyn AudioKernel>>,
    },
    Shutdown,
}

/// One hosted plugin of the active revision, polled at block boundaries.
struct RestartSlot {
    node: NodeId,
    /// The plugin's restart request flag (lock-free).
    flag: Arc<AtomicBool>,
    /// Passthrough kernel that stands in while the plugin is reactivated.
    spare: Option<Box<dyn AudioKernel>>,
    in_flight: bool,
}

/// A plugin kernel reactivated by the loader for the block loop.
#[doc(hidden)]
pub struct RestartedPlugin {
    session: u64,
    node: NodeId,
    result: Result<Box<dyn AudioKernel>, String>,
}

impl std::fmt::Debug for RestartedPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestartedPlugin")
            .field("session", &self.session)
            .field("node", &self.node)
            .field("ok", &self.result.is_ok())
            .finish()
    }
}

/// Keep a trial assignment out of command traces.
#[derive(Clone, Copy)]
pub struct HiddenX(bool);

impl From<bool> for HiddenX {
    fn from(is_b: bool) -> Self {
        Self(is_b)
    }
}

impl std::fmt::Debug for HiddenX {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("(hidden)")
    }
}

/// Commands sent from the UI thread (or headless test harness) to `DeskAudioEngine`.
#[derive(Debug)]
pub enum EngineCmd {
    #[doc(hidden)]
    Fence(u64),
    #[doc(hidden)]
    RestorePosition(u64, ScoreTick),
    Play,
    Pause,
    Toggle,
    SeekTick(ScoreTick),
    SetFrozenInput(NodeId, Option<FrozenInput>),
    SetFrozenInputs(FrozenInputs),
    SetLoop(Option<TickSpan>),
    SetLooping(bool),
    /// How seeks reach the playhead (see [`SeekMode`]).
    SetSeekMode(SeekMode),
    SetTrackMix {
        node_id: NodeId,
        mix: LiveMixOverride,
    },
    SetAllMix {
        overrides: BTreeMap<NodeId, LiveMixOverride>,
        muted_edges: BTreeSet<(NodeId, NodeId)>,
    },
    SetDeviceParam {
        node_id: NodeId,
        param: ParamIdx,
        value: f32,
    },
    LiveGesture {
        node_id: NodeId,
        kind: GestureKind,
    },
    AllNotesOff,
    /// Silence compiled score notes on these instrument nodes while keeping their audio,
    /// FX, sends, and live `LiveGesture` auditioning active (live play-through / noodling).
    SetScoreMutedNodes(BTreeSet<NodeId>),
    /// Audition captured noodle replay notes through `node_id`'s live instrument & FX chain.
    PlayNoodleReplay {
        node_id: NodeId,
        /// `(start_ticks_rel, dur_ticks, pitch_midi, velocity)`
        notes: Vec<(i64, i64, u8, f32)>,
        bpm: f64,
    },
    /// Stop any active noodle replay audition immediately.
    StopNoodleReplay,
    LoadWorkspace(Box<CompiledWorkspace>, SwapMode),
    CancelLoad(u64),
    #[doc(hidden)]
    SwapPrepared(Box<PreparedRevision>),
    #[doc(hidden)]
    PluginRestarted(Box<RestartedPlugin>),
    #[doc(hidden)]
    PluginControl(Box<PluginControl>),
    LoadAbxClips {
        clips: MatchedPair,
        generation: u64,
        offset_secs: f64,
        enabled: bool,
        /// Which clip X plays for the trial these clips start.
        hidden_x_is_b: HiddenX,
    },
    /// New blind trial on the loaded clips: which clip X plays from now on.
    SetAbxHiddenX(HiddenX, u64),
    SwitchAbx(AbxSide),
    SetAbxCompareActive(bool),
    SetCachedBounce(Option<BouncePlayback>),
    Shutdown,
}

struct RecentUnderruns {
    origin: Instant,
    cursor: AtomicU64,
    times: [AtomicU64; 3],
}

impl RecentUnderruns {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            cursor: AtomicU64::new(0),
            times: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    fn stamp(&self, at: Instant) -> u64 {
        (at.saturating_duration_since(self.origin).as_nanos() as u64).saturating_add(1)
    }

    // There is only one sink callback writing these slots.
    fn record(&self, now: Instant) {
        let index = self.cursor.fetch_add(1, Ordering::Relaxed) % self.times.len() as u64;
        self.times[index as usize].store(self.stamp(now), Ordering::Release);
    }

    fn has_recent(&self, now: Instant, since: Option<Instant>) -> bool {
        let earliest = now
            .checked_sub(Duration::from_secs(5))
            .unwrap_or(self.origin);
        let threshold = self.stamp(since.map_or(earliest, |since| since.max(earliest)));
        self.times
            .iter()
            .all(|stamp| stamp.load(Ordering::Acquire) >= threshold)
    }
}

// One word travels with each frame. Only the device callback publishes it.
// The three low bits distinguish the source. A/B/X retain their hearing masks.
// X carries no information about the hidden assignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputSource {
    Idle,
    Live(u64, SeekMode),
    Bounce(u64),
    Trial(u64, AbxSide),
    Crossfade,
}
impl OutputSource {
    fn tag(self) -> u64 {
        match self {
            Self::Idle => 0,
            Self::Live(g, SeekMode::PreRoll) => g << 3,
            Self::Live(g, SeekMode::Exact) => (g << 3) | 6,
            Self::Trial(g, side) => (g << 3) | side.playback_mask(),
            Self::Bounce(id) => (id << 3) | 3,
            Self::Crossfade => 5,
        }
    }
    fn decode(tag: u64) -> Self {
        let id = tag >> 3;
        match tag & 7 {
            0 if id != 0 => Self::Live(id, SeekMode::PreRoll),
            6 => Self::Live(id, SeekMode::Exact),
            1 => Self::Trial(id, AbxSide::A),
            2 => Self::Trial(id, AbxSide::B),
            4 => Self::Trial(id, AbxSide::X),
            3 => Self::Bounce(id),
            5 => Self::Crossfade,
            _ => Self::Idle,
        }
    }
}
#[derive(Clone, Copy)]
struct OutputFrame {
    samples: [f32; 2],
    source: u64,
}

impl OutputFrame {
    fn write_to(self, frame: &mut [f32], heard: &mut u64) {
        let [l, r] = self.samples;
        for (ch, slot) in frame.iter_mut().enumerate() {
            *slot = if ch == 0 { l } else { r };
        }
        if matches!(self.source & 7, 1 | 2 | 4) && (l != 0.0 || (frame.len() > 1 && r != 0.0)) {
            if *heard >> 3 != self.source >> 3 {
                *heard = 0;
            }
            *heard |= self.source;
        }
    }
}

/// Block peak above which an A/B/X side counts as sounding.
const TRIAL_AUDIBLE_PEAK: f32 = 1e-4;

/// Adds a trial side's tag to a mask of sides; another trial starts it over.
fn merge_trial_tag(mask: &AtomicU64, tag: u64) {
    let seen = mask.load(Ordering::Relaxed);
    let merged = if seen >> 3 == tag >> 3 {
        seen | tag
    } else {
        tag
    };
    mask.store(merged, Ordering::Relaxed);
}

impl AbxSide {
    pub(crate) const fn playback_mask(self) -> u64 {
        match self {
            Self::A => 1,
            Self::B => 2,
            Self::X => 4,
        }
    }
}

// Sample once at callback entry so a simultaneous transport change cannot
// reclassify a period. Startup is idle until the first block is submitted.
const SINK_IDLE: u8 = 0;
const SINK_LIVE: u8 = 1;
const SINK_OTHER: u8 = 2;

/// Events a live plugin lost in its latest spell of losing them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct LostEvents {
    /// Counts the spells, so that a new one can be told from more of the last.
    pub spell: u64,
    pub count: u64,
    ongoing: bool,
}

/// Shared telemetry published from the render worker to the UI.
pub struct SharedTelemetry {
    completed: AtomicU64,
    fatal: std::sync::OnceLock<muz_proto::live::Fault>,
    editors: Mutex<BTreeSet<NodeId>>,
    plugin_edits: Mutex<(u64, BTreeSet<NodeId>)>,
    heard: AtomicU64,
    /// Sides of the loaded A/B/X trial that rendered a block above
    /// [`TRIAL_AUDIBLE_PEAK`] on their own, tagged like `heard`. The producer
    /// writes it, so it also works with the null sink. It is no evidence that
    /// anyone listened.
    sounded: AtomicU64,
    last_output: AtomicU64,
    snapshot: Latest<ShmTelemetrySnapshot>,
    #[cfg(test)]
    probe: std::sync::OnceLock<qualification::Probe>,
    node_cpu_pct: Latest<BTreeMap<NodeId, f32>>,
    seq: AtomicU64,
    loaded_generation: AtomicU64,
    loaded_seq: AtomicU64,
    failed_load_seq: AtomicU64,
    cancelled_load_seq: AtomicU64,
    active_playing: AtomicBool,
    sink_demand: AtomicU8,
    live_underruns: RecentUnderruns,
    live_auditioning: AtomicBool,
    /// `0` = inactive; `1..=10001` = noodle replay progress in `[0.0, 1.0]`.
    noodle_replay_progress: AtomicU32,
    /// What each plugin of the live graph lost, by path. Apart from the error
    /// queue, which a lasting flood would fill.
    lost_events: Mutex<BTreeMap<String, LostEvents>>,
    audio_error_tx: mpsc::SyncSender<String>,
    audio_error_rx: Mutex<mpsc::Receiver<String>>,
    output_label: Mutex<String>,
    /// Largest frame count one output callback has asked for (`0` until the first one).
    sink_callback_frames: AtomicU32,
    /// Scheduling the `mz-desk-engine` producer thread obtained when it started.
    realtime: Mutex<RealtimeScheduling>,
    /// Scheduling of the live graph's DSP workers: the first refusal, else the last grant.
    dsp_realtime: Mutex<RealtimeScheduling>,
    /// A seek is rendering the score up to the playhead; nothing is heard until it lands.
    catching_up: AtomicBool,
    /// How the engine uses the shared telemetry region (written by its [`ShmPublisher`]).
    region: Arc<Mutex<TelemetryRegion>>,
}

impl SharedTelemetry {
    fn stream_error(&self, kind: cpal::ErrorKind, error: &dyn std::fmt::Display) {
        if cpal_error_is_fatal(kind) {
            let _ = self.fatal.set(muz_proto::live::Fault::Device(format!(
                "Audio stream error: {error}"
            )));
        }
    }
    fn sink_period<const AUDIBLE: bool>(
        &self,
        consumer: &mut rtrb::Consumer<OutputFrame>,
        cursors: &PcmRingCursors,
        out: &mut [f32],
        channels: usize,
    ) {
        let demand = self.sink_demand.load(Ordering::Acquire);
        let frames = out.len().div_ceil(channels.max(1));
        self.note_sink_callback(frames);
        let popped = self.write_device::<AUDIBLE>(consumer, out, channels);
        self.finish_period(cursors, demand, frames as u64, popped);
    }

    fn write_device<const AUDIBLE: bool>(
        &self,
        consumer: &mut rtrb::Consumer<OutputFrame>,
        out: &mut [f32],
        channels: usize,
    ) -> u64 {
        let mut popped = 0u64;
        // Only the device callback writes this value. The null sink never votes.
        let previous = self.heard.load(Ordering::Relaxed);
        let mut heard = previous;
        let mut last_output = 0;
        for frame in out.chunks_mut(channels.max(1)) {
            if let Ok(output) = consumer.pop() {
                popped += 1;
                output.write_to(frame, &mut heard);
                last_output = output.source;
            } else {
                frame.fill(0.0);
            }
        }
        if AUDIBLE {
            self.last_output.store(last_output, Ordering::Relaxed);
            if previous != heard {
                self.heard.store(heard, Ordering::Relaxed);
            }
        }
        popped
    }

    fn new(initial: ShmTelemetrySnapshot, output_label: String) -> Self {
        let (audio_error_tx, audio_error_rx) = mpsc::sync_channel(8);
        Self {
            editors: Mutex::default(),
            plugin_edits: Mutex::default(),
            heard: AtomicU64::new(0),
            sounded: AtomicU64::new(0),
            last_output: AtomicU64::new(0),
            snapshot: Latest::new(initial),
            #[cfg(test)]
            probe: Default::default(),
            node_cpu_pct: Latest::new(BTreeMap::new()),
            seq: AtomicU64::new(initial.sequence),
            completed: AtomicU64::new(0),
            fatal: std::sync::OnceLock::new(),
            loaded_generation: AtomicU64::new(0),
            loaded_seq: AtomicU64::new(0),
            failed_load_seq: AtomicU64::new(0),
            cancelled_load_seq: AtomicU64::new(0),
            active_playing: AtomicBool::new(initial.playing != 0),
            sink_demand: AtomicU8::new(SINK_IDLE),
            live_underruns: RecentUnderruns::new(),
            live_auditioning: AtomicBool::new(false),
            noodle_replay_progress: AtomicU32::new(0),
            lost_events: Mutex::default(),
            audio_error_tx,
            audio_error_rx: Mutex::new(audio_error_rx),
            output_label: Mutex::new(output_label),
            sink_callback_frames: AtomicU32::new(0),
            realtime: Mutex::new(RealtimeScheduling::NotRequested),
            dsp_realtime: Mutex::new(RealtimeScheduling::NotRequested),
            catching_up: AtomicBool::new(false),
            region: Arc::new(Mutex::new(TelemetryRegion::Off)),
        }
    }

    /// Called by the output sink for every callback; lock-free.
    fn note_sink_callback(&self, frames: usize) {
        self.sink_callback_frames
            .fetch_max(frames.min(u32::MAX as usize) as u32, Ordering::Relaxed);
    }

    fn finish_period(&self, cursors: &PcmRingCursors, demand: u8, requested: u64, delivered: u64) {
        let expected = if demand == SINK_IDLE {
            delivered
        } else {
            requested
        };
        let missing = cursors.commit_read(expected, delivered);
        if missing != 0 && demand == SINK_LIVE {
            self.live_underruns.record(Instant::now());
        }
    }

    /// Queue depth the producer currently fills the output ring to.
    pub fn ring_target_frames(&self) -> usize {
        let seen = self.sink_callback_frames.load(Ordering::Relaxed) as usize;
        ring_target_fill_frames(if seen == 0 {
            RING_ASSUMED_CALLBACK_FRAMES
        } else {
            seen
        })
    }

    pub fn noodle_replay_progress(&self) -> Option<f32> {
        let v = self.noodle_replay_progress.load(Ordering::Relaxed);
        if v == 0 {
            None
        } else {
            Some(((v - 1) as f32 / 10_000.0).clamp(0.0, 1.0))
        }
    }

    fn set_noodle_replay_progress(&self, progress: Option<f32>) {
        let raw = match progress {
            None => 0,
            Some(p) => 1 + (p.clamp(0.0, 1.0) * 10_000.0).round() as u32,
        };
        self.noodle_replay_progress.store(raw, Ordering::Relaxed);
    }

    pub fn read(&self) -> ShmTelemetrySnapshot {
        self.snapshot.read()
    }

    pub fn read_node_cpu(&self) -> BTreeMap<NodeId, f32> {
        self.node_cpu_pct.read()
    }

    fn publish_node_cpu(&self, map: &BTreeMap<NodeId, f32>) {
        self.node_cpu_pct.publish(|published| {
            if published.keys().eq(map.keys()) {
                for (out, value) in published.values_mut().zip(map.values()) {
                    *out = *value;
                }
            } else {
                // A graph change can replace the meter layout.
                published.clone_from(map);
            }
        });
    }

    pub fn sequence(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    pub fn loaded_generation(&self) -> u64 {
        self.loaded_generation.load(Ordering::Acquire)
    }

    pub fn loaded_seq(&self) -> u64 {
        self.loaded_seq.load(Ordering::Acquire)
    }

    pub fn is_ready(&self) -> bool {
        self.loaded_generation() > 0
    }

    fn mark_loaded(&self, seq: u64) {
        self.loaded_seq.store(seq, Ordering::Release);
        self.loaded_generation.fetch_add(1, Ordering::Release);
    }

    fn mark_load_failed(&self, seq: u64, message: String) {
        self.report(message);
        self.failed_load_seq.store(seq, Ordering::Release);
    }

    pub fn is_active(&self) -> bool {
        self.active_playing.load(Ordering::Relaxed) || self.live_auditioning.load(Ordering::Relaxed)
    }

    pub fn output_label(&self) -> String {
        self.output_label.lock().unwrap().clone()
    }

    pub fn take_error(&self) -> Option<String> {
        self.audio_error_rx.lock().unwrap().try_recv().ok()
    }

    fn set_realtime(&self, sched: RealtimeScheduling) {
        *self.realtime.lock().unwrap() = sched;
    }

    fn realtime(&self) -> RealtimeScheduling {
        *self.realtime.lock().unwrap()
    }

    fn note_dsp_realtime(&self, sched: RealtimeScheduling) {
        let mut seen = self.dsp_realtime.lock().unwrap();
        if !matches!(
            *seen,
            RealtimeScheduling::Denied { .. } | RealtimeScheduling::Unsupported
        ) {
            *seen = sched;
        }
    }

    pub fn dsp_realtime(&self) -> RealtimeScheduling {
        *self.dsp_realtime.lock().unwrap()
    }

    pub fn is_catching_up(&self) -> bool {
        self.catching_up.load(Ordering::Relaxed)
    }

    pub(crate) fn lost_events(&self) -> BTreeMap<String, LostEvents> {
        self.lost_events.lock().unwrap().clone()
    }

    /// Takes the losses since the last call, one entry a plugin. A plugin that
    /// has none ends its spell. Returns those that start one.
    fn note_lost_events(&self, lost: Vec<(String, u64)>) -> Vec<(String, u64)> {
        let mut all = self.lost_events.lock().unwrap();
        for (device, entry) in all.iter_mut() {
            entry.ongoing &= lost.iter().any(|(path, _)| path == device);
        }
        let mut started = Vec::new();
        for (device, count) in lost {
            let entry = all.entry(device.clone()).or_default();
            if entry.ongoing {
                entry.count += count;
            } else {
                *entry = LostEvents {
                    spell: entry.spell + 1,
                    count,
                    ongoing: true,
                };
                started.push((device, count));
            }
        }
        started
    }

    /// Reports a live engine failure in the status line.
    fn report(&self, message: String) {
        let _ = self.audio_error_tx.try_send(message);
    }

    fn publish(&self, snap: ShmTelemetrySnapshot, auditioning: bool) {
        self.snapshot.publish(|slot| *slot = snap);
        self.active_playing
            .store(snap.playing != 0, Ordering::Relaxed);
        self.live_auditioning.store(auditioning, Ordering::Relaxed);
        self.seq.store(snap.sequence, Ordering::Release);
    }
}

/// Handle to the running background audio engine and sink. Cloneable so `DeskState` stays `Clone`.
#[derive(Clone)]
pub struct EngineHandle {
    inner: Arc<EngineInner>,
}

impl std::fmt::Debug for EngineHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineHandle")
            .field("silent", &self.inner.silent)
            .finish_non_exhaustive()
    }
}

struct EngineInner {
    remote: Option<remote::Proxy>,
    sample_rate: u32,
    cmd_tx: mpsc::Sender<EngineCmd>,
    loader_tx: mpsc::Sender<LoaderMsg>,
    load_seq: Arc<AtomicU64>,
    telemetry: Arc<SharedTelemetry>,
    cursors: Arc<PcmRingCursors>,
    silent: bool,
    stop_flag: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
    loader: Mutex<Option<JoinHandle<()>>>,
    sink: Mutex<Option<OutputSink>>,
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        if let Some(proxy) = &self.remote {
            proxy.stop();
        }
        self.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(EngineCmd::Shutdown);
        if let Some(sink) = self.sink.lock().unwrap().take() {
            drop(sink);
        }
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
        let _ = self.loader_tx.send(LoaderMsg::Shutdown);
        if let Some(handle) = self.loader.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

#[allow(dead_code)]
enum OutputSink {
    Cpal(cpal::Stream),
    Null(NullSink),
}

struct NullSink {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl NullSink {
    const BLOCK: usize = 480;

    fn start(
        mut consumer: rtrb::Consumer<OutputFrame>,
        cursors: Arc<PcmRingCursors>,
        telemetry: Arc<SharedTelemetry>,
        sample_rate: u32,
        fast_mode: bool,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let quit = stop.clone();
        telemetry.note_sink_callback(Self::BLOCK);
        let thread = std::thread::Builder::new()
            .name("mz-desk-null-sink".into())
            .spawn(move || {
                let t0 = Instant::now();
                let mut drained: u64 = 0;
                let mut out = [0.0; Self::BLOCK * 2];
                while !quit.load(Ordering::Relaxed) {
                    if fast_mode {
                        let mut popped = 0u64;
                        for _ in 0..Self::BLOCK {
                            if consumer.pop().is_ok() {
                                popped += 1;
                            } else {
                                break;
                            }
                        }
                        if popped > 0 {
                            cursors.commit_read(popped, popped);
                        } else {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    } else {
                        let due = (t0.elapsed().as_secs_f64() * sample_rate as f64) as u64;
                        while drained + Self::BLOCK as u64 <= due {
                            #[cfg(test)]
                            let start = Instant::now();
                            telemetry.sink_period::<false>(&mut consumer, &cursors, &mut out, 2);
                            drained += Self::BLOCK as u64;
                            #[cfg(test)]
                            if let Some(probe) = telemetry.probe.get() {
                                probe.period(start, t0, drained, sample_rate, consumer.slots());
                            }
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for NullSink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn cpal_error_is_fatal(kind: cpal::ErrorKind) -> bool {
    !matches!(
        kind,
        cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied
    )
}

impl EngineHandle {
    /// Start the live synthesis worker and audio output sink (`cpal` if `!silent`, else `NullSink`).
    ///
    /// **Safety:** When `silent == true`, `cpal` is NEVER called and zero audio devices are opened.
    pub fn start(
        ws: CompiledWorkspace,
        initial_tick: ScoreTick,
        silent: bool,
        fast_null_sink: bool,
        waker: Option<Waker>,
    ) -> Result<Self> {
        Self::start_session(ws, initial_tick, silent, fast_null_sink, waker, None)
    }

    /// [`Self::start`], loading external plugins through `plugin_loader` first.
    fn start_with(
        ws: CompiledWorkspace,
        initial_tick: ScoreTick,
        silent: bool,
        fast_null_sink: bool,
        waker: Option<Waker>,
        plugin_loader: Option<PluginLoader>,
    ) -> Result<Self> {
        let (producer, consumer) = rtrb::RingBuffer::<OutputFrame>::new(RING_CAPACITY_FRAMES);
        let cursors = Arc::new(PcmRingCursors::new(RING_CAPACITY_FRAMES as u64));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCmd>();

        let topo = ensure_renderable_topology(&ws);
        let initial_secs = topo.spine.ticks_to_seconds(initial_tick).0;
        let initial_frame = (initial_secs * DEFAULT_SAMPLE_RATE as f64).round().max(0.0) as u64;
        let mut init_snap = ShmTelemetrySnapshot {
            sequence: 1,
            playing: 0,
            sample_rate: DEFAULT_SAMPLE_RATE,
            current_frame: initial_frame,
            current_tick: initial_tick.0,
            underrun_count: 0,
            cpu_load_permille: 0,
            active_strips: (topo.tracks.len() + topo.buses.len().saturating_sub(1)).min(64) as u32,
            ..ShmTelemetrySnapshot::default()
        };
        init_snap.sample_rate = DEFAULT_SAMPLE_RATE;

        let telemetry = Arc::new(SharedTelemetry::new(
            init_snap,
            if silent {
                "silent (no audio)".into()
            } else {
                "live".into()
            },
        ));

        let (sink, out_rate) = if silent {
            let null = NullSink::start(
                consumer,
                cursors.clone(),
                telemetry.clone(),
                DEFAULT_SAMPLE_RATE,
                fast_null_sink,
            )?;
            (OutputSink::Null(null), DEFAULT_SAMPLE_RATE)
        } else {
            match open_cpal_sink(consumer, cursors.clone(), telemetry.clone()) {
                Ok((stream, sr, name)) => {
                    *telemetry.output_label.lock().unwrap() = name;
                    (OutputSink::Cpal(stream), sr)
                }
                Err(err) => return Err(err.context("Audio device unavailable")),
            }
        };

        let worker_cursors = cursors.clone();
        let worker_tel = telemetry.clone();
        let worker_stop = stop_flag.clone();
        let vocal_playing_flag = Arc::new(AtomicBool::new(false));
        let load_seq = Arc::new(AtomicU64::new(1));
        let waker = waker.map(redraw_relay).transpose()?;
        let (loader_tx, loader_rx) = mpsc::channel::<LoaderMsg>();
        let (frozen_reaper, retired_frozen) = rtrb::RingBuffer::new(64);

        // Dedicated background loader + reaper thread owning `MainThreadHost`:
        // prepares fresh revisions (SFZ/FLAC decoding, kernel & CLAP instantiation, GraphExecutor)
        // AND unloads/drops retired revisions completely off the audio producer thread!
        let loader_telemetry = telemetry.clone();
        let loader_cmd_tx = cmd_tx.clone();
        let loader_seq = load_seq.clone();
        let loader_vocal_flag = vocal_playing_flag.clone();
        let loader_stop = stop_flag.clone();
        // Live sessions give the graph's DSP workers the producer's scheduling.
        let worker_setup = (!silent).then(|| dsp_worker_setup(telemetry.clone()));
        let loader = std::thread::Builder::new()
            .name("mz-desk-loader".into())
            .spawn(move || {
                run_loader_reaper_thread(
                    loader_rx,
                    retired_frozen,
                    loader_cmd_tx,
                    loader_telemetry,
                    loader_seq,
                    out_rate,
                    loader_vocal_flag,
                    loader_stop,
                    plugin_loader,
                    worker_setup,
                );
            })
            .context("spawning mz-desk-loader background thread")?;

        // Enqueue initial revision build onto the loader thread (worker waits for it synchronously
        // during EngineWorker::new so startup/tests remain deterministic, while subsequent
        // hot-reloads run completely asynchronously with zero audio stall!).
        let _ = loader_tx.send(LoaderMsg::Prepare {
            seq: 1,
            ws: Box::new(ws),
            is_initial: true,
            mode: SwapMode::Seek(initial_tick),
            mix: None,
            frozen: BTreeMap::new(),
        });

        let worker_loader_tx = loader_tx.clone();
        let worker_load_seq = load_seq.clone();
        let worker_vocal_flag = vocal_playing_flag;
        let worker = std::thread::Builder::new()
            .name("mz-desk-engine".into())
            .spawn(move || {
                worker_tel.set_realtime(engine_thread_setup(silent));
                let mut rt = EngineWorker::new(
                    out_rate,
                    producer,
                    worker_cursors,
                    worker_tel,
                    waker,
                    !silent,
                    worker_vocal_flag,
                    worker_loader_tx,
                    worker_load_seq,
                    frozen_reaper,
                );
                rt.run(cmd_rx, worker_stop);
            })
            .context("spawning mz-desk-engine worker thread")?;

        Ok(Self {
            inner: Arc::new(EngineInner {
                remote: None,
                sample_rate: out_rate,
                cmd_tx,
                loader_tx,
                load_seq,
                telemetry,
                cursors,
                silent,
                stop_flag,
                worker: Mutex::new(Some(worker)),
                loader: Mutex::new(Some(loader)),
                sink: Mutex::new(Some(sink)),
            }),
        })
    }

    /// Dispatch a compiled workspace onto the background loader thread (latest-wins).
    /// The audio producer keeps rendering the previous revision smoothly until the new
    /// revision is ready, then crossfades seamlessly (~10.67 ms) and retires the old
    /// revision off-thread.
    pub fn load_workspace(&self, ws: Box<CompiledWorkspace>, mode: SwapMode) -> u64 {
        self.load_workspace_with_mix(ws, mode, None)
    }

    pub fn load_workspace_with_mix(
        &self,
        ws: Box<CompiledWorkspace>,
        mode: SwapMode,
        mix: Option<LiveMixState>,
    ) -> u64 {
        self.load_workspace_with_frozen(ws, mode, mix, BTreeMap::new())
    }

    pub(crate) fn load_workspace_with_frozen(
        &self,
        ws: Box<CompiledWorkspace>,
        mode: SwapMode,
        mix: Option<LiveMixState>,
        frozen: BTreeMap<NodeId, FrozenInput>,
    ) -> u64 {
        let seq = self.inner.load_seq.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(proxy) = &self.inner.remote {
            proxy.install(seq, ws, mode, mix, frozen);
            return seq;
        }
        let _ = self.inner.loader_tx.send(LoaderMsg::Prepare {
            seq,
            ws,
            is_initial: false,
            mode,
            mix,
            frozen,
        });
        seq
    }

    pub fn send(&self, cmd: EngineCmd) {
        match cmd {
            EngineCmd::LoadWorkspace(ws, mode) => {
                self.load_workspace(ws, mode);
            }
            other => {
                if let Some(proxy) = &self.inner.remote {
                    proxy.send(other);
                } else {
                    let _ = self.inner.cmd_tx.send(other);
                }
            }
        }
    }

    pub fn loaded_seq(&self) -> u64 {
        self.inner.telemetry.loaded_seq()
    }

    pub fn latest_load_seq(&self) -> u64 {
        self.inner.load_seq.load(Ordering::Acquire)
    }

    pub(crate) fn failed_load_seq(&self) -> u64 {
        self.inner.telemetry.failed_load_seq.load(Ordering::Acquire)
    }

    pub(crate) fn cancel_load(&self, seq: u64) {
        self.send(EngineCmd::CancelLoad(seq));
    }

    pub fn sample_rate(&self) -> u32 {
        if self.inner.remote.is_some() {
            self.telemetry().sample_rate
        } else {
            self.inner.sample_rate
        }
    }

    pub(crate) fn last_output(&self) -> OutputSource {
        OutputSource::decode(self.inner.telemetry.last_output.load(Ordering::Relaxed))
    }

    pub(crate) fn heard(&self) -> u64 {
        self.inner.telemetry.heard.load(Ordering::Relaxed)
    }

    /// Whether `side` of trial `generation` has rendered audio.
    pub(crate) fn trial_side_sounded(&self, generation: u64, side: AbxSide) -> bool {
        let sounded = self.inner.telemetry.sounded.load(Ordering::Relaxed);
        sounded >> 3 == generation && sounded & side.playback_mask() != 0
    }

    pub fn telemetry(&self) -> ShmTelemetrySnapshot {
        self.inner.telemetry.read()
    }

    pub fn node_cpu_pct(&self) -> BTreeMap<NodeId, f32> {
        self.inner.telemetry.read_node_cpu()
    }

    pub fn telemetry_seq(&self) -> u64 {
        self.inner.telemetry.sequence()
    }

    pub fn loaded_generation(&self) -> u64 {
        self.inner.telemetry.loaded_generation()
    }

    pub fn is_ready(&self) -> bool {
        self.inner.telemetry.is_ready()
    }

    /// Returns `true` while a queued initial load or workspace switch is still being prepared
    /// off-thread by the audio loader (SFZ/FLAC/CLAP instantiation) and has not yet swapped in.
    pub fn is_load_pending(&self) -> bool {
        let seq = self.latest_load_seq();
        self.loaded_seq() < seq
            && self.failed_load_seq() < seq
            && self
                .inner
                .telemetry
                .cancelled_load_seq
                .load(Ordering::Acquire)
                < seq
    }

    /// Wait up to `timeout` for the background engine worker to finish compiling
    /// and instantiating its initial graph/kernels (including SFZ & external plugins).
    pub fn wait_until_ready(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !self.is_ready() && self.is_load_pending() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.is_ready()
    }

    pub fn is_active(&self) -> bool {
        self.inner.telemetry.is_active()
    }

    pub fn noodle_replay_progress(&self) -> Option<f32> {
        self.inner.telemetry.noodle_replay_progress()
    }

    pub fn output_label(&self) -> String {
        self.inner.telemetry.output_label()
    }

    pub fn take_error(&self) -> Option<String> {
        self.inner.telemetry.take_error()
    }

    pub(crate) fn lost_events(&self) -> BTreeMap<String, LostEvents> {
        self.inner.telemetry.lost_events()
    }

    /// How this engine uses the shared telemetry region.
    pub fn telemetry_region(&self) -> TelemetryRegion {
        self.inner
            .telemetry
            .region
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn has_recent_live_underruns(&self, now: Instant, since: Option<Instant>) -> bool {
        self.inner.telemetry.live_underruns.has_recent(now, since)
    }

    pub fn underrun_count(&self) -> u64 {
        self.inner.remote.as_ref().map_or_else(
            || self.inner.cursors.underrun_count(),
            |r| r.underrun_count(),
        )
    }

    /// Frames rendered but not yet taken by the output sink.
    pub fn output_queue_frames(&self) -> u64 {
        self.inner.remote.as_ref().map_or_else(
            || self.inner.cursors.available_to_read(),
            |r| r.output_queue_frames(),
        )
    }

    /// Queue depth the producer fills the output ring to (see [`ring_target_fill_frames`]).
    pub fn output_queue_target_frames(&self) -> usize {
        self.inner.telemetry.ring_target_frames()
    }

    pub fn is_silent(&self) -> bool {
        self.inner.silent
    }

    /// Scheduling the live graph's DSP worker threads obtained (`NotRequested` in silent
    /// sessions and for graphs that run on the producer thread alone).
    pub fn dsp_realtime_scheduling(&self) -> RealtimeScheduling {
        self.inner.telemetry.dsp_realtime()
    }

    /// A seek or resume is rendering the score up to the playhead.
    pub fn is_catching_up(&self) -> bool {
        self.inner.telemetry.is_catching_up()
    }

    /// Scheduling the audio producer thread obtained (`NotRequested` until it has started,
    /// and always in a silent session).
    pub fn realtime_scheduling(&self) -> RealtimeScheduling {
        self.inner.telemetry.realtime()
    }

    pub fn shutdown(&self) {
        self.stop_remote();
        self.inner.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.inner.cmd_tx.send(EngineCmd::Shutdown);
    }
}

fn open_cpal_sink(
    mut consumer: rtrb::Consumer<OutputFrame>,
    cursors: Arc<PcmRingCursors>,
    telemetry: Arc<SharedTelemetry>,
) -> Result<(cpal::Stream, u32, String)> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .context("no default audio output device")?;
    let dev_name = device
        .description()
        .ok()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|| "audio out".into());
    let config = device.default_output_config()?.config();
    let channels = config.channels as usize;
    let out_rate = config.sample_rate;
    let err_tel = telemetry.clone();

    let stream = device.build_output_stream::<f32, _, _>(
        config,
        move |out: &mut [f32], _| {
            telemetry.sink_period::<true>(&mut consumer, &cursors, out, channels);
        },
        move |err| {
            err_tel.stream_error(err.kind(), &err);
        },
        None,
    )?;
    stream.play()?;
    Ok((stream, out_rate, dev_name))
}

/// A revision built for the live engine, before the loader files its plugin session.
struct BuiltRevision {
    topo: SessionTopology,
    executor: Option<GraphExecutor>,
    schedule: GestureSchedule,
    audition_cache: AuditionCache,
    restart_slots: Vec<RestartSlot>,
    plugins: Option<LivePlugins>,
    warnings: Vec<String>,
    strip_nodes: Vec<NodeId>,
    total_frames: u64,
}

/// The producer thread's setup: subnormal flushing for its whole life, and in live
/// sessions a best-effort real-time promotion (a refusal leaves normal scheduling and is
/// reported through the telemetry, never retried in a loop).
fn engine_thread_setup(silent: bool) -> RealtimeScheduling {
    muz_graph::enable_denormal_flush_for_thread();
    if silent {
        RealtimeScheduling::NotRequested
    } else {
        promote_current_thread()
    }
}

/// Runs on every DSP worker of a live graph: the producer waits on these threads each
/// block, so they ask for the same real-time scheduling.
fn dsp_worker_setup(telemetry: Arc<SharedTelemetry>) -> WorkerSetup {
    Arc::new(move || telemetry.note_dsp_realtime(promote_current_thread()))
}

/// Builds a revision's live graph through the shared render pipeline. Live executors
/// hand each node the events of the audio it is processing (latency compensation), and
/// `worker_setup` runs on their DSP workers.
fn build_revision(
    ws: &CompiledWorkspace,
    sample_rate: u32,
    vocal_playing_flag: &Arc<AtomicBool>,
    plugin_loader: Option<PluginLoader>,
    worker_setup: Option<&WorkerSetup>,
) -> BuiltRevision {
    let topology = ensure_renderable_topology(ws);
    let options = PrepareOptions {
        sample_rate,
        offline: false,
        vocals: VocalPolicy {
            preview: true,
            ..Default::default()
        },
        audition: true,
        perform_failures: PerformFailures::Skip,
        plugin_loader,
        plugin_hosting: muz_render::PluginHosting::InProcess,
    };
    // A device that cannot be instantiated leaves no executor; its error is
    // the revision's first warning.
    let (topo, mut executor, schedule, audition_cache, restart_slots, plugins, warnings) =
        match PreparedRender::prepare(ws, topology.clone(), &options) {
            Ok(prepared) => {
                let (mut live, plugins) = prepared.into_live();
                // Vocal playback follows the transport.
                for &node in &live.vocal_nodes {
                    if let Ok(inner) = live
                        .executor
                        .replace_kernel(node, Box::new(GainKernel::new(node, 1.0)))
                    {
                        let gated = Box::new(DeskVocalKernel {
                            inner,
                            playing: vocal_playing_flag.clone(),
                        });
                        let _ = live.executor.replace_kernel(node, gated);
                    }
                }
                let slots = live
                    .restart_signals
                    .iter()
                    .map(|(node, flag)| RestartSlot {
                        node: *node,
                        flag: flag.clone(),
                        spare: Some(Box::new(GainKernel::new(*node, 1.0))),
                        in_flight: false,
                    })
                    .collect();
                let warnings = report_warnings(&live.warnings);
                (
                    live.topology,
                    Some(live.executor),
                    live.schedule,
                    live.audition.unwrap_or_default(),
                    slots,
                    (!plugins.is_empty()).then_some(plugins),
                    warnings,
                )
            }
            Err(err) => {
                let msg = err.to_string();
                eprintln!("{}", err.to_diagnostic());
                (
                    topology,
                    None,
                    GestureSchedule::default(),
                    AuditionCache::default(),
                    Vec::new(),
                    None,
                    vec![msg],
                )
            }
        };
    if let Some(exec) = &mut executor {
        exec.set_live_event_compensation(true);
        if let Some(setup) = worker_setup {
            exec.setup_dsp_workers(setup.clone());
        }
    }
    let end_tick = topo
        .spine
        .sections
        .last()
        .map(|s| s.span.end)
        .unwrap_or(ScoreTick(CANONICAL_PPQ * 16));
    let total_secs = topo.spine.ticks_to_seconds(end_tick).0.max(0.5);
    let total_frames = ((total_secs * sample_rate as f64).ceil() as u64).max(256);

    let mut strip_nodes = Vec::new();
    for tr in &topo.tracks {
        if let Some(nid) = tr.insert_nodes.last().copied().or(tr.instrument_node) {
            strip_nodes.push(nid);
        }
    }
    for bus in &topo.buses {
        if bus.bus_id != "master" {
            strip_nodes.push(bus.insert_nodes.last().copied().unwrap_or(bus.node_id));
        }
    }
    strip_nodes.truncate(64);
    BuiltRevision {
        topo,
        executor,
        schedule,
        audition_cache,
        restart_slots,
        plugins,
        warnings,
        strip_nodes,
        total_frames,
    }
}

/// Dedicated background loader & reaper thread owning every revision's hosted plugins.
///
/// Builds new revisions through the shared render pipeline (topology, performed events,
/// SFZ/FLAC sample decoding, DSP/CLAP kernel instantiation, `GraphExecutor`), reactivates
/// plugins that asked for a restart, and retires old revisions (`GraphExecutor` drop,
/// then the plugins) completely off the audio producer thread.
#[allow(clippy::too_many_arguments)]
fn run_loader_reaper_thread(
    loader_rx: mpsc::Receiver<LoaderMsg>,
    mut retired_frozen: rtrb::Consumer<RetiredFrozen>,
    cmd_tx: mpsc::Sender<EngineCmd>,
    telemetry: Arc<SharedTelemetry>,
    load_seq: Arc<AtomicU64>,
    sample_rate: u32,
    vocal_playing_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    plugin_loader: Option<PluginLoader>,
    worker_setup: Option<WorkerSetup>,
) {
    // Plugin sessions by revision. A retired session whose restarted kernel is still on
    // its way to the block loop is kept until that kernel settles.
    let mut sessions: BTreeMap<u64, LivePlugins> = BTreeMap::new();
    let mut in_flight: BTreeMap<u64, usize> = BTreeMap::new();
    let mut retired: BTreeSet<u64> = BTreeSet::new();
    let mut last_idle = Instant::now();
    let mut last_report = Instant::now();
    loop {
        // A flood ends its spell after a second without losses.
        if last_report.elapsed() >= Duration::from_secs(1) {
            report_lost_events(&sessions, &telemetry);
            last_report = Instant::now();
        }
        if last_idle.elapsed() >= Duration::from_millis(10) {
            service_plugins(&mut sessions, &telemetry);
            last_idle = Instant::now();
        }
        while let Ok(retired) = retired_frozen.pop() {
            retired.release();
        }
        let msg = match loader_rx.recv_timeout(Duration::from_millis(10)) {
            Ok(msg) => msg,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match msg {
            LoaderMsg::Prepare {
                seq,
                ws,
                is_initial,
                mode,
                mix,
                frozen,
            } => {
                // Latest-wins: skip superseded builds before doing expensive work
                if !is_initial
                    && (stop_flag.load(Ordering::Relaxed) || load_seq.load(Ordering::Acquire) > seq)
                {
                    continue;
                }
                let BuiltRevision {
                    topo,
                    mut executor,
                    schedule,
                    audition_cache,
                    restart_slots,
                    plugins,
                    warnings,
                    strip_nodes,
                    total_frames,
                } = build_revision(
                    &ws,
                    sample_rate,
                    &vocal_playing_flag,
                    plugin_loader,
                    worker_setup.as_ref(),
                );

                // Check again after building: if a newer save superseded us, retire immediately!
                if !is_initial
                    && (stop_flag.load(Ordering::Relaxed) || load_seq.load(Ordering::Acquire) > seq)
                {
                    drop(executor);
                    drop(plugins);
                    continue;
                }

                let session = plugins.map(|plugins| {
                    sessions.insert(seq, plugins);
                    seq
                });
                let mut freeze_slots = frozen_input_slots(&topo);
                for (node, input) in frozen {
                    if let Some(slot) = freeze_slots.get_mut(node.0 as usize) {
                        if let Some(exec) = executor.as_mut() {
                            exec.set_frozen_input(node, input.pcm.clone(), input.captured.clone());
                        }
                        *slot = Some(input);
                    }
                }
                let prep = Box::new(PreparedRevision {
                    seq,
                    is_initial,
                    mode,
                    mix,
                    frozen: freeze_slots,
                    topo,
                    executor,
                    plugins: session,
                    restart_slots,
                    schedule,
                    audition_cache,
                    strip_nodes,
                    total_frames,
                    warnings,
                });
                if cmd_tx.send(EngineCmd::SwapPrepared(prep)).is_err() {
                    break;
                }
            }
            LoaderMsg::RetirePrepared(prep) => {
                let session = prep.plugins;
                drop(prep);
                // A prepared revision has never requested a plugin restart.
                if let Some(session) = session {
                    sessions.remove(&session);
                }
            }
            LoaderMsg::Retire { executor, plugins } => {
                // Drop executor (and HostedPluginKernel audio processors) BEFORE the
                // plugins' main-thread controllers.
                drop(executor);
                if let Some(session) = plugins {
                    if in_flight.get(&session).is_some_and(|n| *n > 0) {
                        retired.insert(session);
                    } else {
                        sessions.remove(&session);
                    }
                }
            }
            LoaderMsg::RestartPlugin { session, node, old } => {
                let result = match sessions.get_mut(&session) {
                    Some(plugins) => plugins.restart(node, old).map_err(|err| {
                        let msg = err.to_string();
                        eprintln!("{}", err.to_diagnostic());
                        msg
                    }),
                    None => {
                        drop(old);
                        Err(format!("node {} has no plugin session", node.0))
                    }
                };
                *in_flight.entry(session).or_default() += 1;
                let done = Box::new(RestartedPlugin {
                    session,
                    node,
                    result,
                });
                if cmd_tx.send(EngineCmd::PluginRestarted(done)).is_err() {
                    break;
                }
            }
            LoaderMsg::RestartSettled { session, leftover } => {
                drop(leftover);
                let count = in_flight.entry(session).or_default();
                *count = count.saturating_sub(1);
                if *count == 0 {
                    in_flight.remove(&session);
                    if retired.remove(&session) {
                        sessions.remove(&session);
                    }
                }
            }
            LoaderMsg::PluginControl(request) => request.run(&mut sessions, &telemetry),
            LoaderMsg::Shutdown => break,
        }
    }
}

struct NoodleReplayEvent {
    frame: u64,
    kind: GestureKind,
}

struct NoodleReplayState {
    node_id: NodeId,
    events: Vec<NoodleReplayEvent>,
    cursor: usize,
    frame: u64,
    end_frame: u64,
    active_slots: BTreeSet<(u16, u64)>,
}

fn is_score_note_gesture(kind: &GestureKind) -> bool {
    matches!(
        kind,
        GestureKind::NoteOn { .. }
            | GestureKind::NoteGlide { .. }
            | GestureKind::NoteOff { .. }
            | GestureKind::VoiceExpression { .. }
            | GestureKind::VoiceExpressionRamp { .. }
            | GestureKind::StringTechniqueSet { .. }
            | GestureKind::StringLaneRamp { .. }
            | GestureKind::StringBowTurn { .. }
            | GestureKind::PitchBend { .. }
            | GestureKind::Keyswitch { .. }
    )
}

struct EngineWorker {
    plugin_stop: Option<plugin_control::StateTransfer>,
    topo: SessionTopology,
    // Active revision (retired off-thread via `loader_tx`, never dropped on audio thread)
    executor: Option<GraphExecutor>,
    plugins: Option<u64>,
    restart_slots: Vec<RestartSlot>,
    fading_out: Option<FadingRevision>,
    active_load_seq: u64,
    user_seeked: bool,
    /// Exact musical position of a seek between audio sample boundaries.
    seek_position: Option<(u64, ScoreTick)>,
    loader_tx: mpsc::Sender<LoaderMsg>,
    requested_load_seq: Arc<AtomicU64>,
    frozen_reaper: rtrb::Producer<RetiredFrozen>,
    vocal_playing_flag: Arc<AtomicBool>,
    schedule: GestureSchedule,
    /// How the active executor's state relates to the score (see [`live_chase`]).
    live: LiveChase,
    /// A revision that arrived mid-playback, catching up to the playhead in spare time
    /// while the active one keeps playing; it is crossfaded in once it stands there.
    staged: Option<(Box<PreparedRevision>, LiveChase)>,
    /// Live blocks rendered through the executor, for sampling the node CPU meters.
    blocks_rendered: u64,
    /// Time every node of every block (the headless profiler), not one block in
    /// [`NODE_CPU_SAMPLE_BLOCKS`].
    profile_nodes: bool,
    /// See [`live_chase::RingRoom::guarded`].
    checkpoint_ring_guard: bool,
    /// The highest block load of the last [`LOAD_PEAK_HOLD`], and when it stops counting.
    load_peak_permille: u32,
    load_peak_until: Instant,
    /// Device parameters moved live (desk knobs) in this revision. Saved states and resets
    /// may predate them, so they are set again after every catch-up or reset.
    live_params: BTreeMap<(NodeId, ParamIdx), f32>,
    audition_cache: AuditionCache,
    warm_next: Option<u64>,
    warm_completed: Option<u64>,
    strip_nodes: Vec<NodeId>,
    mix_overrides: BTreeMap<NodeId, LiveMixOverride>,
    muted_edges: BTreeSet<(NodeId, NodeId)>,
    score_muted_nodes: BTreeSet<NodeId>,
    noodle_replay: Option<NoodleReplayState>,
    pending_gestures: Vec<(NodeId, GestureEvent)>,
    active_live_voices: BTreeSet<(NodeId, u16, u64)>,
    audition_tail_frames: usize,
    bounce_player: BouncePlayer,
    cached_bounce: Option<BouncePlayback>,
    frozen_inputs: FrozenInputs,
    abx_side: AbxSide,
    abx_generation: u64,
    abx_hidden_x_is_b: bool,
    sample_rate: u32,
    playing: bool,
    looping: bool,
    loop_span: Option<TickSpan>,
    loop_frames: Option<(u64, u64)>,
    current_frame: u64,
    total_frames: u64,
    tail_quiet_frames: usize,
    seq: u64,
    shortages: (u64, u64),
    producer: rtrb::Producer<OutputFrame>,
    cursors: Arc<PcmRingCursors>,
    telemetry: Arc<SharedTelemetry>,
    shm: Option<ShmPublisher>,
    waker: Option<Waker>,
    out_l: [f32; ENGINE_BLOCK_FRAMES],
    out_r: [f32; ENGINE_BLOCK_FRAMES],
    xfade_l: [f32; ENGINE_BLOCK_FRAMES],
    xfade_r: [f32; ENGINE_BLOCK_FRAMES],
    strip_peaks_l: [f32; 64],
    strip_peaks_r: [f32; 64],
    smooth_master_l: f32,
    smooth_master_r: f32,
    smooth_strip_l: [f32; 64],
    smooth_strip_r: [f32; 64],
    smooth_node_cpu: BTreeMap<NodeId, f32>,
}

impl EngineWorker {
    #[allow(clippy::too_many_arguments)]
    fn new(
        sample_rate: u32,
        producer: rtrb::Producer<OutputFrame>,
        cursors: Arc<PcmRingCursors>,
        telemetry: Arc<SharedTelemetry>,
        waker: Option<Waker>,
        enable_shm: bool,
        vocal_playing_flag: Arc<AtomicBool>,
        loader_tx: mpsc::Sender<LoaderMsg>,
        requested_load_seq: Arc<AtomicU64>,
        frozen_reaper: rtrb::Producer<RetiredFrozen>,
    ) -> Self {
        // The region is shared with other tools; a desk that cannot create or own it says so
        // in its status line and keeps its own meters.
        let shm = enable_shm
            .then(|| ShmPublisher::new(telemetry_shm_path(None), telemetry.region.clone()));
        Self {
            topo: SessionTopology::default(),
            executor: None,
            plugins: None,
            restart_slots: Vec::new(),
            fading_out: None,
            plugin_stop: None,
            active_load_seq: 0,
            user_seeked: false,
            seek_position: None,
            loader_tx,
            requested_load_seq,
            frozen_reaper,
            vocal_playing_flag,
            schedule: GestureSchedule::default(),
            live: LiveChase::new(sample_rate.max(8_000), SeekMode::PreRoll),
            staged: None,
            blocks_rendered: 0,
            profile_nodes: false,
            checkpoint_ring_guard: true,
            load_peak_permille: 0,
            load_peak_until: Instant::now(),
            live_params: BTreeMap::new(),
            audition_cache: AuditionCache::default(),
            warm_next: None,
            warm_completed: None,
            strip_nodes: Vec::new(),
            mix_overrides: BTreeMap::new(),
            muted_edges: BTreeSet::new(),
            score_muted_nodes: BTreeSet::new(),
            noodle_replay: None,
            pending_gestures: Vec::new(),
            active_live_voices: BTreeSet::new(),
            audition_tail_frames: 0,
            bounce_player: BouncePlayer::default(),
            cached_bounce: None,
            frozen_inputs: Vec::new(),
            abx_side: AbxSide::A,
            abx_generation: 0,
            abx_hidden_x_is_b: false,
            sample_rate: sample_rate.max(8_000),
            playing: false,
            looping: false,
            loop_span: None,
            loop_frames: None,
            current_frame: 0,
            total_frames: sample_rate as u64 * 8,
            tail_quiet_frames: 0,
            seq: 1,
            shortages: (0, 0),
            producer,
            cursors,
            telemetry,
            shm,
            waker,
            out_l: [0.0; ENGINE_BLOCK_FRAMES],
            out_r: [0.0; ENGINE_BLOCK_FRAMES],
            xfade_l: [0.0; ENGINE_BLOCK_FRAMES],
            xfade_r: [0.0; ENGINE_BLOCK_FRAMES],
            strip_peaks_l: [0.0; 64],
            strip_peaks_r: [0.0; 64],
            smooth_master_l: 0.0,
            smooth_master_r: 0.0,
            smooth_strip_l: [0.0; 64],
            smooth_strip_r: [0.0; 64],
            smooth_node_cpu: BTreeMap::new(),
        }
    }

    fn retire_off_thread(&self, executor: Option<GraphExecutor>, plugins: Option<u64>) {
        if executor.is_none() && plugins.is_none() {
            return;
        }
        let _ = self.loader_tx.send(LoaderMsg::Retire { executor, plugins });
    }

    fn retire_frozen_off_thread(&mut self, value: RetiredFrozen) {
        // The command loop reserves a slot before accepting more work.
        assert!(self.frozen_reaper.push(value).is_ok());
    }

    fn fail_load(&self, seq: u64, message: String) {
        self.telemetry.mark_load_failed(seq, message);
        if let Some(wake) = &self.waker {
            wake();
        }
    }

    fn retire_prepared(&self, prep: Box<PreparedRevision>) {
        let _ = self.loader_tx.send(LoaderMsg::RetirePrepared(prep));
    }

    /// Block-boundary poll of the active revision's hosted plugins: a plugin that asked
    /// to be restarted has its kernel swapped for a passthrough and sent to the loader,
    /// which reactivates the plugin and sends the new kernel back.
    fn poll_plugin_restarts(&mut self) {
        let (Some(session), Some(exec)) = (self.plugins, self.executor.as_mut()) else {
            return;
        };
        for slot in &mut self.restart_slots {
            if slot.in_flight || !slot.flag.load(Ordering::Acquire) {
                continue;
            }
            let Some(spare) = slot.spare.take() else {
                continue;
            };
            if let Ok(old) = exec.replace_kernel(slot.node, spare) {
                slot.in_flight = true;
                let _ = self.loader_tx.send(LoaderMsg::RestartPlugin {
                    session,
                    node: slot.node,
                    old,
                });
            }
        }
    }

    /// Puts a reactivated plugin kernel back into the graph and recompensates latency.
    fn install_restarted_plugin(&mut self, done: RestartedPlugin) {
        let RestartedPlugin {
            session,
            node,
            result,
        } = done;
        let mut failure = None;
        let mut leftover = None;
        let slot = self.restart_slots.iter_mut().find(|s| s.node == node);
        match (
            result,
            self.plugins == Some(session),
            self.executor.as_mut(),
            slot,
        ) {
            (Ok(kernel), true, Some(exec), Some(slot)) => match exec.replace_kernel(node, kernel) {
                Ok(placeholder) => {
                    slot.spare = Some(placeholder);
                    slot.in_flight = false;
                    exec.refresh_latency();
                }
                Err(err) => {
                    failure = Some(format!("restarting plugin node {} failed: {err:?}", node.0));
                }
            },
            (Ok(kernel), ..) => leftover = Some(kernel),
            (Err(message), true, ..) => failure = Some(message),
            (Err(_), false, ..) => {}
        }
        if let Some(detail) = failure {
            self.stop_stream();
            self.playing = false;
            self.telemetry.report(detail.clone());
            let _ = self
                .telemetry
                .fatal
                .set(muz_proto::live::Fault::Plugin { node, detail });
            self.publish_snapshot(0);
        }
        let _ = self
            .loader_tx
            .send(LoaderMsg::RestartSettled { session, leftover });
    }

    /// Takes a background-prepared revision. Mid-playback of the same piece it is staged:
    /// the active revision keeps playing while the new one renders its score up to the
    /// playhead in spare time, then [`Self::install_prepared`] crossfades it in. Otherwise
    /// it is installed at once and catches up before it is heard.
    fn swap_prepared(&mut self, prep: Box<PreparedRevision>) {
        if prep.seq < self.active_load_seq
            || (!prep.is_initial && prep.seq < self.requested_load_seq.load(Ordering::Acquire))
        {
            self.retire_prepared(prep);
            return;
        }
        self.active_load_seq = prep.seq;
        if let Some((superseded, _)) = self.staged.take() {
            self.retire_prepared(superseded);
        }
        if prep.executor.is_none() {
            let message = prep.warnings.first().cloned().unwrap_or_default();
            self.fail_load(prep.seq, message);
            self.retire_prepared(prep);
            return;
        }
        if self.playing
            && prep.mode == SwapMode::Gapless
            && self.executor.is_some()
            && prep.executor.is_some()
            && !self.bounce_player.enabled
            && self.cached_bounce.is_none()
        {
            let mut prep = prep;
            if let (Some(mix), Some(exec)) = (&prep.mix, &mut prep.executor) {
                exec.set_muted_edges(&mix.muted_edges);
            }
            self.staged = Some((prep, LiveChase::new(self.sample_rate, self.live.mode())));
            return;
        }
        self.install_prepared(*prep, LiveChase::new(self.sample_rate, self.live.mode()));
    }

    /// Installs a revision, crossfading from the active one (~10.67 ms, equal power) when
    /// playing the same piece. `live` describes the new executor's state.
    fn install_prepared(&mut self, prep: PreparedRevision, live: LiveChase) {
        // Flush any already-fading previous revision off-thread before starting a new crossfade
        if let Some(old_fade) = self.fading_out.take() {
            self.retire_off_thread(old_fade.executor, old_fade.plugins);
        }

        let should_crossfade = self.playing
            && prep.mode == SwapMode::Gapless
            && self.executor.is_some()
            && prep.executor.is_some()
            && !self.bounce_player.enabled
            && self.cached_bounce.is_none();

        let old_frame = self.current_frame;
        let mapped_tick = self.tick_at_playhead();
        let new_frame = self.frame_in_revision(&prep);
        if let Some(first_warn) = prep.warnings.into_iter().next() {
            self.telemetry.report(first_warn);
        }
        let old_mix = prep.mix.map(|mix| {
            self.muted_edges = mix.muted_edges;
            std::mem::replace(&mut self.mix_overrides, mix.overrides)
        });
        let old_executor = self.executor.take();
        let old_plugins = self.plugins.take();
        let old_schedule = std::mem::replace(&mut self.schedule, prep.schedule);
        let old_cache = std::mem::replace(&mut self.audition_cache, prep.audition_cache);

        if should_crossfade {
            self.fading_out = Some(FadingRevision {
                topo: std::mem::take(&mut self.topo),
                executor: old_executor,
                plugins: old_plugins,
                schedule: old_schedule,
                audition_cache: old_cache,
                frame: old_frame,
                mix: old_mix,
                xfade_pos: 0,
                xfade_len: REVISION_CROSSFADE_FRAMES,
            });
        } else {
            self.retire_off_thread(old_executor, old_plugins);
        }

        self.topo = prep.topo;
        self.total_frames = prep.total_frames;
        self.tail_quiet_frames = 0;
        self.executor = prep.executor;
        let prior_frozen = std::mem::replace(&mut self.frozen_inputs, prep.frozen);
        self.retire_frozen_off_thread(RetiredFrozen::Slots(prior_frozen));
        if let Some(exec) = self.executor.as_mut() {
            exec.set_muted_edges(&self.muted_edges);
        }
        self.plugins = prep.plugins;
        self.restart_slots = prep.restart_slots;
        self.strip_nodes = prep.strip_nodes;
        self.live = live;
        self.live_params.clear();
        self.update_loop_frames();

        self.smooth_node_cpu = self
            .executor
            .iter()
            .flat_map(|exec| exec.node_micros())
            .map(|&(id, _)| (id, 0.))
            .collect();
        self.telemetry.publish_node_cpu(&self.smooth_node_cpu);
        match prep.mode {
            SwapMode::Seek(tick) if !prep.is_initial || !self.user_seeked => {
                self.cached_bounce = None;
                self.set_seek_position(tick, self.topo.spine.ticks_to_seconds(tick).0);
            }
            SwapMode::Gapless => {
                let frame = if self.cached_bounce.is_some() && !self.bounce_player.enabled {
                    old_frame
                } else {
                    new_frame
                };
                self.current_frame = frame;
                self.seek_position = Some((frame, mapped_tick));
            }
            _ => {}
        }
        self.warm_completed = None;
        self.warm_next = None;
        self.start_warming();
        self.publish_snapshot(0);
        self.telemetry.mark_loaded(prep.seq);
        if let Some(wake) = &self.waker {
            wake();
        }
    }

    fn start_warming(&mut self) {
        if !self.playing
            && self.pending_gestures.is_empty()
            && self.active_live_voices.is_empty()
            && !self.audition_cache.is_empty()
            && self.warm_completed != Some(self.current_frame)
        {
            self.audition_cache.set_transport_active(true);
            self.warm_next = Some(self.current_frame);
        }
    }

    /// Stops warming. The executor has moved past the playhead; the next start catches
    /// up to it again.
    fn finish_warming(&mut self) {
        self.warm_next = None;
    }

    // Render one idle block at a time so a transport command can interrupt warmup. Warming
    // continues the exact stream from the playhead, so it never re-strikes held notes.
    fn warm_one(&mut self) -> bool {
        let Some(frame) = self.warm_next else {
            return false;
        };
        let frames = self
            .total_frames
            .saturating_sub(frame)
            .min(ENGINE_BLOCK_FRAMES as u64) as usize;
        if frames == 0 {
            self.warm_completed = Some(self.current_frame);
            self.finish_warming();
            return false;
        }
        if self.live.position() != Some(frame) {
            // Reach the playhead first (idle catch-up), or give up if something else moved
            // the executor.
            if frame != self.current_frame {
                self.finish_warming();
                return false;
            }
            return self.catch_up_slice(self.current_frame);
        }
        let Some(exec) = self.executor.as_mut() else {
            return false;
        };
        self.vocal_playing_flag.store(true, Ordering::Relaxed);
        let (schedule, score_muted) = (&self.schedule, &self.score_muted_nodes);
        let result = exec.try_render_block_live(
            &schedule.tempo,
            self.sample_rate,
            frame,
            frames,
            |id, slice, events| score_events(schedule, score_muted, id, slice, events),
            &self.mix_overrides,
            &[],
            &mut self.out_l[..frames],
            &mut self.out_r[..frames],
            &mut [],
            &mut [],
        );
        self.vocal_playing_flag.store(false, Ordering::Relaxed);
        if let Err(error) = result {
            self.live_render_failed(error);
            return false;
        }
        self.live.advanced(frame, frames);
        if self.live.due(frame, frames) {
            self.live
                .checkpoint(exec, self.sample_rate, frame + frames as u64);
        }
        self.warm_next = Some(frame + frames as u64);
        true
    }

    /// Renders up to [`CATCH_UP_SLICE`] of the active executor's catch-up to `target`.
    /// Returns whether there was catch-up work to do.
    fn catch_up_slice(&mut self, target: u64) -> bool {
        let Some(exec) = self.executor.as_mut() else {
            return false;
        };
        if self.live.is_exact_at(target) {
            self.telemetry.catching_up.store(false, Ordering::Relaxed);
            return false;
        }
        self.telemetry.catching_up.store(true, Ordering::Relaxed);
        self.vocal_playing_flag.store(true, Ordering::Relaxed);
        self.audition_cache.set_transport_active(true);
        let cx = ChaseContext {
            schedule: &self.schedule,
            score_muted: &self.score_muted_nodes,
            mix: &self.mix_overrides,
            live_params: &self.live_params,
            sample_rate: self.sample_rate,
        };
        let result = catch_up(
            exec,
            &mut self.live,
            &cx,
            target,
            Some(Instant::now() + CATCH_UP_SLICE),
        );
        self.vocal_playing_flag
            .store(self.playing, Ordering::Relaxed);
        match result {
            Ok(done) => {
                if done {
                    self.telemetry.catching_up.store(false, Ordering::Relaxed);
                }
            }
            Err(error) => self.live_render_failed(error),
        }
        true
    }

    /// Idle work while nothing is heard: catch the executor up to the playhead, so a
    /// start is immediate, then warm the audition cache. Returns whether work was done.
    fn idle_step(&mut self) -> bool {
        if self.executor.is_none() {
            return false;
        }
        if self.warm_next.is_some() {
            return self.warm_one();
        }
        if self.current_frame < self.total_frames {
            return self.catch_up_slice(self.current_frame);
        }
        false
    }

    /// Spare-time catch-up of a staged revision to the playhead; crossfades it in once it
    /// stands there. Returns whether work was done.
    fn staged_step(&mut self, budget: Duration) -> bool {
        if self.frozen_reaper.slots() == 0 {
            return false;
        }
        let Some((prep, _)) = self.staged.as_ref() else {
            return false;
        };
        let target = self.frame_in_revision(prep);
        let (prep, live) = self.staged.as_mut().unwrap();
        let result = match prep.executor.as_mut() {
            Some(exec) => {
                prep.audition_cache.set_transport_active(true);
                // Knob moves belong to the revision they were made on.
                let cx = ChaseContext {
                    schedule: &prep.schedule,
                    score_muted: &self.score_muted_nodes,
                    mix: prep
                        .mix
                        .as_ref()
                        .map_or(&self.mix_overrides, |mix| &mix.overrides),
                    live_params: &BTreeMap::new(),
                    sample_rate: self.sample_rate,
                };
                catch_up(exec, live, &cx, target, Some(Instant::now() + budget))
            }
            None => Ok(true),
        };
        match result {
            Ok(true) => {
                if let Some((prep, live)) = self.staged.take() {
                    self.finish_staged(prep, live);
                }
            }
            Ok(false) => {}
            Err(error) => {
                if let Some((prep, _)) = self.staged.take() {
                    self.fail_load(prep.seq, live_fault_message(&error, &prep.topo));
                    self.retire_prepared(prep);
                }
            }
        }
        true
    }

    fn finish_staged(&mut self, prep: Box<PreparedRevision>, live: LiveChase) {
        if prep.seq < self.requested_load_seq.load(Ordering::Acquire) {
            self.retire_prepared(prep);
        } else {
            self.install_prepared(*prep, live);
        }
    }

    /// The active executor failed (a kernel panicked or a worker was lost): it refuses all
    /// further work. Report it, stop the transport and retire the revision, so the loop
    /// renders silence until the next revision instead of taking the engine down.
    fn live_render_failed(&mut self, error: GraphError) {
        let detail = live_fault_message(&error, &self.topo);
        let _ = self
            .telemetry
            .fatal
            .set(muz_proto::live::Fault::Exited(detail.clone()));
        self.telemetry.report(detail);
        self.playing = false;
        self.warm_next = None;
        self.telemetry.catching_up.store(false, Ordering::Relaxed);
        self.live.lose_position();
        self.restart_slots.clear();
        let executor = self.executor.take();
        let plugins = self.plugins.take();
        self.retire_off_thread(executor, plugins);
        self.publish_snapshot(0);
    }

    fn audition_active(&self) -> bool {
        !self.active_live_voices.is_empty()
            || self.audition_tail_frames > 0
            || !self.pending_gestures.is_empty()
            || self.noodle_replay.is_some()
    }

    fn run(&mut self, cmd_rx: mpsc::Receiver<EngineCmd>, stop_flag: Arc<AtomicBool>) {
        while !stop_flag.load(Ordering::Relaxed) {
            // Drain all pending commands
            let mut should_exit = false;
            while !self.plugin_state_busy() && self.frozen_reaper.slots() > 0 {
                match cmd_rx.try_recv() {
                    Ok(cmd) => {
                        if self.handle_cmd(cmd) {
                            should_exit = true;
                            break;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        should_exit = true;
                        break;
                    }
                }
            }
            if should_exit {
                break;
            }

            // A stopped graph belongs to the loader until capture or
            // restore completes. Keep the sink independent and silent.
            if self.plugin_state_busy() {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            let audition_active = self.audition_active();
            let active = self.playing || audition_active;

            if !self.playing
                && self.frozen_reaper.slots() > 0
                && let Some((prep, live)) = self.staged.take()
            {
                self.finish_staged(prep, live);
            }
            if !active {
                if self.idle_step() {
                    continue;
                }
                // Smoothly decay meters to 0 when paused & idle
                let mut changed = false;
                if self.smooth_master_l > 0.001 || self.smooth_master_r > 0.001 {
                    self.smooth_master_l *= 0.72;
                    self.smooth_master_r *= 0.72;
                    if self.smooth_master_l < 0.001 {
                        self.smooth_master_l = 0.0;
                    }
                    if self.smooth_master_r < 0.001 {
                        self.smooth_master_r = 0.0;
                    }
                    changed = true;
                }
                for i in 0..self.strip_nodes.len().min(64) {
                    if self.smooth_strip_l[i] > 0.001 || self.smooth_strip_r[i] > 0.001 {
                        self.smooth_strip_l[i] *= 0.72;
                        self.smooth_strip_r[i] *= 0.72;
                        if self.smooth_strip_l[i] < 0.001 {
                            self.smooth_strip_l[i] = 0.0;
                        }
                        if self.smooth_strip_r[i] < 0.001 {
                            self.smooth_strip_r[i] = 0.0;
                        }
                        changed = true;
                    }
                }
                if changed {
                    self.publish_snapshot(0);
                }
                if self.frozen_reaper.slots() == 0 {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                match cmd_rx.recv_timeout(Duration::from_millis(16)) {
                    Ok(cmd) => {
                        if self.handle_cmd(cmd) {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                continue;
            }

            // Fill the ring to its target depth, not to capacity: every queued frame is
            // monitoring latency on top of the device's own buffer.
            let free = self.producer.slots();
            let queued = RING_CAPACITY_FRAMES.saturating_sub(free);
            if free < ENGINE_BLOCK_FRAMES || queued >= self.fill_target() {
                // Spare time goes to a staged revision's catch-up.
                if !self.staged_step(Duration::from_millis(1)) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                continue;
            }

            #[cfg(test)]
            let start = Instant::now();
            self.render_one_block();
            #[cfg(test)]
            if let Some(probe) = self.telemetry.probe.get() {
                probe.block(start, &self.live);
            }
        }
    }

    /// Returns `true` on Shutdown.
    fn handle_cmd(&mut self, cmd: EngineCmd) -> bool {
        let changed_mix = match &cmd {
            EngineCmd::SetTrackMix { node_id, mix } => {
                self.mix_overrides.get(node_id).copied().unwrap_or_default() != *mix
            }
            EngineCmd::SetAllMix {
                overrides,
                muted_edges,
            } => {
                muted_edges != &self.muted_edges
                    || overrides.iter().chain(&self.mix_overrides).any(|(id, _)| {
                        overrides.get(id).copied().unwrap_or_default()
                            != self.mix_overrides.get(id).copied().unwrap_or_default()
                    })
            }
            _ => false,
        };
        let edits_audio = changed_mix
            || matches!(
                &cmd,
                EngineCmd::SetFrozenInput(..)
                    | EngineCmd::SetFrozenInputs(..)
                    | EngineCmd::SetDeviceParam { .. }
                    | EngineCmd::LiveGesture { .. }
                    | EngineCmd::SetScoreMutedNodes(_)
                    | EngineCmd::PlayNoodleReplay { .. }
                    | EngineCmd::StopNoodleReplay
            );
        let transport_changed = matches!(
            &cmd,
            EngineCmd::Play
                | EngineCmd::Pause
                | EngineCmd::Toggle
                | EngineCmd::SeekTick(_)
                | EngineCmd::AllNotesOff
                | EngineCmd::Shutdown
                | EngineCmd::LoadWorkspace(..)
                | EngineCmd::SwapPrepared(_)
        );
        let restart = self.warm_next.is_some() && changed_mix;
        if edits_audio {
            self.warm_completed = None;
        }
        if edits_audio || transport_changed {
            self.finish_warming();
        }
        match cmd {
            EngineCmd::Fence(seq) => {
                self.telemetry.completed.store(seq, Ordering::Release);
            }
            EngineCmd::RestorePosition(frame, tick) => {
                self.current_frame = frame.min(self.total_frames.saturating_sub(1));
                self.seek_position = Some((self.current_frame, tick));
                self.live.lose_position();
                self.publish_snapshot(0);
            }

            EngineCmd::SetFrozenInput(id, input) => {
                self.set_frozen_input(id, input);
            }
            EngineCmd::SetFrozenInputs(inputs) => self.set_frozen_inputs(inputs),
            EngineCmd::Play => {
                if self.bounce_player.enabled {
                    if self.bounce_player.ended() {
                        self.bounce_player.seek_secs(0.0);
                    }
                } else if let Some(bounce) = &self.cached_bounce {
                    if self.current_frame < bounce.start || self.current_frame >= bounce.end() {
                        self.current_frame = bounce.start;
                        self.seek_position = None;
                    }
                } else if !self.looping && self.current_frame >= self.total_frames {
                    self.current_frame = 0;
                    self.bounce_player.seek_secs(0.0);
                    if let Some(exec) = self.executor.as_mut() {
                        exec.reset_all(self.sample_rate);
                        self.live.lose_position();
                    }
                }
                self.tail_quiet_frames = 0;
                self.playing = true;
                self.publish_snapshot(0);
            }
            EngineCmd::Pause => {
                self.playing = false;
                self.tail_quiet_frames = 0;
                if self.current_frame > self.total_frames {
                    self.current_frame = self.total_frames;
                }
                self.stop_stream();
                self.publish_snapshot(0);
            }
            EngineCmd::Toggle => {
                self.playing = !self.playing;
                self.tail_quiet_frames = 0;
                if self.playing {
                    if self.bounce_player.enabled {
                        if self.bounce_player.ended() {
                            self.bounce_player.seek_secs(0.0);
                        }
                    } else if !self.looping && self.current_frame >= self.total_frames {
                        self.current_frame = 0;
                        self.bounce_player.seek_secs(0.0);
                        if let Some(bounce) = &self.cached_bounce {
                            self.current_frame = bounce.start;
                        }
                        if let Some(exec) = self.executor.as_mut() {
                            exec.reset_all(self.sample_rate);
                            self.live.lose_position();
                        }
                    }
                } else {
                    if self.current_frame > self.total_frames {
                        self.current_frame = self.total_frames;
                    }
                    self.stop_stream();
                }
                self.publish_snapshot(0);
            }
            EngineCmd::SeekTick(tick) => {
                self.user_seeked = true;
                self.tail_quiet_frames = 0;
                if let Some(old_fade) = self.fading_out.take() {
                    self.retire_off_thread(old_fade.executor, old_fade.plugins);
                }
                let secs = self.topo.spine.ticks_to_seconds(tick).0;
                self.set_seek_position(tick, secs);
                self.bounce_player.seek_secs(secs);
                if let Some(bounce) = &self.cached_bounce {
                    self.current_frame = bounce.frame_at(tick).clamp(bounce.start, bounce.end());
                    self.seek_position = Some((self.current_frame, tick));
                }
                if let Some(exec) = self.executor.as_mut() {
                    exec.reset_all(self.sample_rate);
                    self.live.lose_position();
                }
                self.start_warming();
                self.publish_snapshot(0);
            }
            EngineCmd::SetLoop(span) => {
                self.loop_span = span;
                self.update_loop_frames();
            }
            EngineCmd::SetLooping(l) => {
                self.looping = l;
            }
            EngineCmd::SetSeekMode(mode) => {
                self.live.set_mode(mode, self.sample_rate);
                if let Some((_, staged)) = self.staged.as_mut() {
                    staged.set_mode(mode, self.sample_rate);
                }
            }
            EngineCmd::SetTrackMix { node_id, mix } => {
                if changed_mix {
                    self.audition_cache.invalidate(node_id, false);
                }
                self.mix_overrides.insert(node_id, mix);
            }
            EngineCmd::SetAllMix {
                overrides,
                muted_edges,
            } => {
                for (id, _) in overrides.iter().chain(&self.mix_overrides) {
                    if overrides.get(id).copied().unwrap_or_default()
                        != self.mix_overrides.get(id).copied().unwrap_or_default()
                    {
                        self.audition_cache.invalidate(*id, false);
                    }
                }
                if muted_edges != self.muted_edges {
                    for &(from, to) in muted_edges.symmetric_difference(&self.muted_edges) {
                        self.audition_cache.invalidate(from, false);
                        self.audition_cache.invalidate(to, true);
                    }
                    self.muted_edges = muted_edges;
                    if let Some(exec) = self.executor.as_mut() {
                        exec.set_muted_edges(&self.muted_edges);
                    }
                }
                self.mix_overrides = overrides;
            }
            EngineCmd::SetDeviceParam {
                node_id,
                param,
                value,
            } => {
                self.audition_cache.invalidate(node_id, true);
                let scale = self
                    .topo
                    .devices
                    .iter()
                    .find(|d| d.node_id == node_id)
                    .and_then(|d| d.spec.params.iter().find(|p| p.index == param))
                    .map(|p| p.scale);
                let kind = live_param_gesture(scale, param, value, self.sample_rate);
                self.live_params.insert((node_id, param), value);
                // While paused, keep rendering until the glide has landed so it does not
                // finish audibly at the next start.
                let glide_frames = match kind {
                    GestureKind::ParamLinearRamp {
                        duration_frames, ..
                    } => duration_frames as usize,
                    _ => 0,
                };
                self.pending_gestures.push((
                    node_id,
                    GestureEvent {
                        sample_offset: 0,
                        kind,
                    },
                ));
                self.audition_tail_frames = self
                    .audition_tail_frames
                    .max(glide_frames + ENGINE_BLOCK_FRAMES);
            }
            EngineCmd::LiveGesture { node_id, kind } => {
                #[cfg(test)]
                if let Some(probe) = self.telemetry.probe.get() {
                    probe.gesture();
                }
                self.audition_cache.invalidate(node_id, true);
                match kind {
                    GestureKind::NoteOn {
                        voice_slot,
                        tone_id,
                        ..
                    } => {
                        self.active_live_voices
                            .insert((node_id, voice_slot, tone_id.0));
                        self.audition_tail_frames = self.sample_rate as usize;
                    }
                    GestureKind::NoteOff {
                        voice_slot,
                        tone_id,
                        ..
                    } => {
                        self.active_live_voices
                            .remove(&(node_id, voice_slot, tone_id.0));
                        self.audition_tail_frames =
                            self.audition_tail_frames.max(self.sample_rate as usize / 2);
                    }
                    _ => {
                        self.audition_tail_frames =
                            self.audition_tail_frames.max(ENGINE_BLOCK_FRAMES);
                    }
                }
                self.pending_gestures.push((
                    node_id,
                    GestureEvent {
                        sample_offset: 0,
                        kind,
                    },
                ));
            }
            EngineCmd::AllNotesOff => {
                if let Some(replay) = self.noodle_replay.take() {
                    for (slot, tone_id) in replay.active_slots {
                        self.pending_gestures.push((
                            replay.node_id,
                            GestureEvent {
                                sample_offset: 0,
                                kind: GestureKind::NoteOff {
                                    voice_slot: slot,
                                    tone_id: DefId(tone_id),
                                    release_velocity: 0.0,
                                },
                            },
                        ));
                    }
                    self.telemetry.set_noodle_replay_progress(None);
                }
                let voices: Vec<_> = self.active_live_voices.iter().copied().collect();
                self.active_live_voices.clear();
                for (node_id, voice_slot, tone_id) in voices {
                    self.pending_gestures.push((
                        node_id,
                        GestureEvent {
                            sample_offset: 0,
                            kind: GestureKind::NoteOff {
                                voice_slot,
                                tone_id: DefId(tone_id),
                                release_velocity: 0.0,
                            },
                        },
                    ));
                }
                self.audition_tail_frames = self.audition_tail_frames.min(ENGINE_BLOCK_FRAMES * 4);
            }
            EngineCmd::SetScoreMutedNodes(nodes) => {
                if nodes != self.score_muted_nodes {
                    for &nid in nodes.symmetric_difference(&self.score_muted_nodes) {
                        self.audition_cache.invalidate(nid, true);
                    }
                    if let Some(exec) = self.executor.as_mut() {
                        for &nid in nodes.difference(&self.score_muted_nodes) {
                            exec.reset_node(nid, self.sample_rate);
                        }
                    }
                    self.score_muted_nodes = nodes;
                    // The score the saved states were rendered from changed.
                    self.live.invalidate();
                }
            }
            EngineCmd::PlayNoodleReplay {
                node_id,
                notes,
                bpm,
            } => {
                if let Some(old) = self.noodle_replay.take() {
                    for (slot, tone_id) in old.active_slots {
                        self.pending_gestures.push((
                            old.node_id,
                            GestureEvent {
                                sample_offset: 0,
                                kind: GestureKind::NoteOff {
                                    voice_slot: slot,
                                    tone_id: DefId(tone_id),
                                    release_velocity: 0.0,
                                },
                            },
                        ));
                    }
                }
                if notes.is_empty() {
                    self.telemetry.set_noodle_replay_progress(None);
                } else {
                    self.audition_cache.invalidate(node_id, true);
                    let bpm_clamped = bpm.clamp(20.0, 360.0);
                    let secs_per_tick = (60.0 / bpm_clamped) / CANONICAL_PPQ as f64;
                    let mut events: Vec<(u64, u8, GestureKind)> =
                        Vec::with_capacity(notes.len() * 2);
                    let mut end_frame = 0u64;
                    for (idx, &(start_rel, dur_ticks, pitch, vel)) in notes.iter().enumerate() {
                        let start_f =
                            ((start_rel.max(0) as f64) * secs_per_tick * self.sample_rate as f64)
                                .round() as u64;
                        let dur_f = ((dur_ticks.max(CANONICAL_PPQ / 16) as f64)
                            * secs_per_tick
                            * self.sample_rate as f64)
                            .round()
                            .max(64.0) as u64;
                        let off_f = start_f.saturating_add(dur_f);
                        end_frame = end_frame.max(off_f);
                        let slot = crate::noodle::AUDITION_VOICE_BASE
                            + (pitch as u16 % crate::noodle::AUDITION_VOICE_COUNT);
                        let tone_raw =
                            0xE000_0000_0000_0000 | ((pitch as u64) << 32) | ((idx as u64) + 1);
                        events.push((
                            start_f,
                            1,
                            GestureKind::NoteOn {
                                voice_slot: slot,
                                voicing_id: DefId(tone_raw),
                                tone_id: DefId(tone_raw),
                                pitch_midi: pitch as f64,
                                velocity: vel.clamp(0.05, 1.0),
                            },
                        ));
                        events.push((
                            off_f,
                            0,
                            GestureKind::NoteOff {
                                voice_slot: slot,
                                tone_id: DefId(tone_raw),
                                release_velocity: 0.0,
                            },
                        ));
                    }
                    events.sort_by_key(|(f, ord, _)| (*f, *ord));
                    let replay_events = events
                        .into_iter()
                        .map(|(frame, _, kind)| NoodleReplayEvent { frame, kind })
                        .collect();
                    self.noodle_replay = Some(NoodleReplayState {
                        node_id,
                        events: replay_events,
                        cursor: 0,
                        frame: 0,
                        end_frame: end_frame.max(1),
                        active_slots: BTreeSet::new(),
                    });
                    self.audition_tail_frames = self.sample_rate as usize;
                    self.telemetry.set_noodle_replay_progress(Some(0.0));
                }
            }
            EngineCmd::StopNoodleReplay => {
                if let Some(old) = self.noodle_replay.take() {
                    for (slot, tone_id) in old.active_slots {
                        self.pending_gestures.push((
                            old.node_id,
                            GestureEvent {
                                sample_offset: 0,
                                kind: GestureKind::NoteOff {
                                    voice_slot: slot,
                                    tone_id: DefId(tone_id),
                                    release_velocity: 0.0,
                                },
                            },
                        ));
                    }
                    self.audition_tail_frames =
                        self.audition_tail_frames.max(ENGINE_BLOCK_FRAMES * 4);
                }
                self.telemetry.set_noodle_replay_progress(None);
            }
            EngineCmd::LoadWorkspace(ws, mode) => {
                // Fallback if sent directly on channel: dispatch onto background loader thread
                let next_seq = self.requested_load_seq.fetch_add(1, Ordering::AcqRel) + 1;
                let _ = self.loader_tx.send(LoaderMsg::Prepare {
                    seq: next_seq,
                    ws,
                    is_initial: false,
                    mode,
                    mix: None,
                    frozen: BTreeMap::new(),
                });
            }
            EngineCmd::SwapPrepared(prep) => {
                self.swap_prepared(prep);
            }
            EngineCmd::CancelLoad(seq) => {
                if self.telemetry.loaded_seq() < seq
                    && self
                        .requested_load_seq
                        .compare_exchange(seq, seq + 1, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    self.telemetry
                        .cancelled_load_seq
                        .store(seq + 1, Ordering::Release);
                    if self
                        .staged
                        .as_ref()
                        .is_some_and(|(prep, _)| prep.seq == seq)
                        && let Some((prep, _)) = self.staged.take()
                    {
                        self.retire_prepared(prep);
                    }
                    if let Some(wake) = &self.waker {
                        wake();
                    }
                }
            }
            EngineCmd::PluginControl(request) => self.dispatch_plugin(request),
            EngineCmd::PluginRestarted(done) => {
                self.install_restarted_plugin(*done);
            }
            EngineCmd::LoadAbxClips {
                clips,
                generation,
                offset_secs,
                enabled,
                hidden_x_is_b,
            } => {
                self.abx_hidden_x_is_b = hidden_x_is_b.0;
                self.abx_generation = generation;
                self.abx_side = AbxSide::A;
                self.bounce_player.load(clips, offset_secs, enabled);
                self.apply_abx_side();
                self.publish_snapshot(0);
            }
            EngineCmd::SetAbxHiddenX(hidden_x_is_b, generation) => {
                self.abx_generation = generation;
                self.abx_hidden_x_is_b = hidden_x_is_b.0;
                self.apply_abx_side();
            }
            EngineCmd::SwitchAbx(side) => {
                self.abx_side = side;
                self.apply_abx_side();
            }
            EngineCmd::SetAbxCompareActive(active) => {
                self.bounce_player.enabled = active && self.bounce_player.has_clips();
            }
            EngineCmd::SetCachedBounce(bounce) => {
                let had_bounce = self.cached_bounce.is_some();
                self.cached_bounce = bounce.filter(|bounce| bounce.rate == self.sample_rate);
                if had_bounce && self.cached_bounce.is_none() {
                    self.live.lose_position();
                    self.start_warming();
                }
                self.update_loop_frames();
                self.publish_snapshot(0);
            }
            EngineCmd::Shutdown => return true,
        }
        if restart {
            self.start_warming();
        }
        false
    }

    fn set_frozen_input(&mut self, id: NodeId, input: Option<FrozenInput>) {
        if let Some(slot) = self.frozen_inputs.get_mut(id.0 as usize) {
            if same_frozen_input(slot.as_ref(), input.as_ref()) {
                if let Some(input) = input {
                    self.retire_frozen_off_thread(RetiredFrozen::Input(input));
                }
                return;
            }
            let prior = std::mem::replace(slot, input);
            self.apply_frozen_input(id);
            if let Some(prior) = prior {
                self.retire_frozen_off_thread(RetiredFrozen::Input(prior));
            }
        } else if let Some(input) = input {
            self.retire_frozen_off_thread(RetiredFrozen::Input(input));
        }
    }

    fn set_frozen_inputs(&mut self, inputs: FrozenInputs) {
        if self.frozen_inputs.len() != inputs.len() {
            self.retire_frozen_off_thread(RetiredFrozen::Slots(inputs));
            return;
        }
        let prior = std::mem::replace(&mut self.frozen_inputs, inputs);
        for (index, old) in prior.iter().enumerate() {
            if !same_frozen_input(old.as_ref(), self.frozen_inputs[index].as_ref()) {
                self.apply_frozen_input(NodeId(index as u32));
            }
        }
        self.retire_frozen_off_thread(RetiredFrozen::Slots(prior));
    }

    fn apply_frozen_input(&mut self, id: NodeId) {
        self.audition_cache.invalidate(id, true);
        self.live.frozen_changed();
        if let Some(input) = &self.frozen_inputs[id.0 as usize] {
            if let Some(exec) = &mut self.executor {
                exec.set_frozen_input(id, input.pcm.clone(), input.captured.clone());
            }
        } else {
            if let Some(exec) = &mut self.executor {
                exec.clear_frozen_stem(id);
                self.live.lose_position();
            }
        }
    }

    /// Stops the stream at the playhead: its state is kept as a checkpoint (so the next
    /// start resumes it exactly) and the kernels are silenced.
    fn stop_stream(&mut self) {
        if let Some(exec) = self.executor.as_mut() {
            self.live
                .checkpoint(exec, self.sample_rate, self.current_frame);
            exec.reset_all(self.sample_rate);
            self.live.lose_position();
        }
    }

    fn apply_abx_side(&mut self) {
        let idx = match self.abx_side {
            AbxSide::A => 0,
            AbxSide::B => 1,
            AbxSide::X => usize::from(self.abx_hidden_x_is_b),
        };
        self.bounce_player.switch(idx);
    }

    /// Queue depth the producer fills the output ring to: the sink's usual depth, deeper
    /// while a checkpoint waits for room to be saved without the output running dry.
    fn fill_target(&self) -> usize {
        let base = self.telemetry.ring_target_frames();
        self.live
            .wanted_headroom(self.sample_rate)
            .map_or(base, |headroom| {
                base.saturating_add(headroom).min(RING_CAPACITY_FRAMES)
            })
    }

    fn render_one_block(&mut self) {
        let t_start = Instant::now();
        self.poll_plugin_restarts();
        let mut n = ENGINE_BLOCK_FRAMES;
        if self.playing
            && !self.bounce_player.enabled
            && self.cached_bounce.is_none()
            && self.looping
        {
            let end = self.loop_frames.map_or(self.total_frames, |(_, end)| end);
            n = (n as u64).min(end.saturating_sub(self.current_frame).max(1)) as usize;
        }
        let sample_rate = self.sample_rate;
        self.vocal_playing_flag
            .store(self.playing, Ordering::Relaxed);

        let mut source = OutputSource::Idle;
        let mut mixed = 0;
        let (master_l, master_r) = if self.playing
            && self.bounce_player.enabled
            && self.bounce_player.has_clips()
        {
            source = OutputSource::Trial(self.abx_generation, self.abx_side);
            mixed = self.bounce_player.mixed_prefix();
            let (ml, mr) = self.bounce_player.render_block(
                sample_rate,
                &mut self.out_l[..n],
                &mut self.out_r[..n],
                self.looping,
            );
            if mixed == 0 && ml.max(mr) > TRIAL_AUDIBLE_PEAK {
                merge_trial_tag(&self.telemetry.sounded, source.tag());
            }
            if !self.looping && self.bounce_player.ended() {
                self.playing = false;
            }
            let piece_secs = self.bounce_player.offset_secs + self.bounce_player.pos_secs;
            self.current_frame = (piece_secs * sample_rate as f64).round().max(0.0) as u64;
            self.strip_peaks_l.fill(0.0);
            self.strip_peaks_r.fill(0.0);
            (ml, mr)
        } else if self.playing
            && let Some(bounce) = &self.cached_bounce
            && self.current_frame >= bounce.start
            && self.current_frame < bounce.end()
        {
            self.seek_position = None;
            self.strip_peaks_l.fill(0.0);
            self.strip_peaks_r.fill(0.0);
            source = OutputSource::Bounce(bounce.record_id);
            bounce.render_block(
                &mut self.current_frame,
                &mut self.playing,
                self.looping,
                self.loop_frames.or(Some((0, self.total_frames))),
                &mut self.out_l[..n],
                &mut self.out_r[..n],
            )
        } else if self.executor.is_some() {
            source = OutputSource::Live(self.telemetry.loaded_generation(), self.live.mode());
            let playing = self.playing;
            if playing && self.live.position() != Some(self.current_frame) {
                // A seek, resume or loop start: the executor first renders the score
                // up to the playhead, so held notes continue instead of re-sounding.
                // Nothing is pushed until it stands there.
                self.catch_up_slice(self.current_frame);
                if self.live.position() != Some(self.current_frame) {
                    self.publish_snapshot(0);
                    return;
                }
            }
            if !playing && self.live.position().is_some() {
                // An audition while stopped must not hear the score state a catch-up
                // or warm-up left in the kernels.
                if let Some(exec) = self.executor.as_mut() {
                    exec.reset_all(sample_rate);
                }
                self.live.lose_position();
                self.live.params_due = true;
            }
            let Some(exec) = self.executor.as_mut() else {
                return;
            };
            self.audition_cache.set_transport_active(playing);
            let frame_pos = self.current_frame;
            if playing
                && self.looping
                && let Some((loop_start, _)) = self.loop_frames
                && (frame_pos..frame_pos + n as u64).contains(&loop_start)
            {
                // Every wrap restores this, a block or less before the loop start.
                self.live.checkpoint(exec, sample_rate, frame_pos);
            }
            let schedule = &self.schedule;
            let pending = &self.pending_gestures;
            let score_muted = &self.score_muted_nodes;
            let replay_ref = self.noodle_replay.as_ref();
            let live_params =
                std::mem::take(&mut self.live.params_due).then_some(&self.live_params);
            let sample_cpu =
                self.profile_nodes || self.blocks_rendered.is_multiple_of(NODE_CPU_SAMPLE_BLOCKS);
            self.blocks_rendered += 1;
            if sample_cpu && !self.profile_nodes {
                exec.set_node_profiling(true);
            }

            let rendered = exec.try_render_block_live(
                &schedule.tempo,
                sample_rate,
                frame_pos,
                n,
                |node_id, slice, out_events| {
                    if playing {
                        score_events(schedule, score_muted, node_id, slice, out_events);
                    }
                    if let Some(params) = live_params {
                        live_param_events(params, node_id, out_events);
                    }
                    // Live input is played now, in whatever slice the node is on.
                    let last = slice.frames.saturating_sub(1) as u64;
                    if let Some(replay) = replay_ref
                        && replay.node_id == node_id
                    {
                        let r_start = replay.frame;
                        let r_end = r_start.saturating_add(n as u64);
                        for ev in &replay.events[replay.cursor..] {
                            if ev.frame >= r_end {
                                break;
                            }
                            if ev.frame >= r_start {
                                let ge = GestureEvent {
                                    sample_offset: (ev.frame - r_start).min(last) as u32,
                                    kind: ev.kind,
                                };
                                let at = out_events
                                    .partition_point(|e| e.sample_offset <= ge.sample_offset);
                                out_events.insert(at, ge);
                            }
                        }
                    }
                    for &(target_node, ev) in pending {
                        if target_node == node_id {
                            let ev = GestureEvent {
                                sample_offset: ev.sample_offset.min(last as u32),
                                ..ev
                            };
                            let at =
                                out_events.partition_point(|e| e.sample_offset <= ev.sample_offset);
                            out_events.insert(at, ev);
                        }
                    }
                },
                &self.mix_overrides,
                &self.strip_nodes,
                &mut self.out_l[..n],
                &mut self.out_r[..n],
                &mut self.strip_peaks_l[..self.strip_nodes.len()],
                &mut self.strip_peaks_r[..self.strip_nodes.len()],
            );
            let (mut ml, mut mr) = match rendered {
                Ok(peaks) => peaks,
                Err(error) => {
                    self.live_render_failed(error);
                    return;
                }
            };
            if sample_cpu {
                let block_budget = ((n as f64 / sample_rate as f64) * 1_000_000.0).max(1.0);
                for &(nid, us) in exec.node_micros() {
                    let pct = ((us as f64 / block_budget) * 100.0).clamp(0.0, 999.0) as f32;
                    if let Some(entry) = self.smooth_node_cpu.get_mut(&nid) {
                        *entry = *entry * 0.5 + pct * 0.5;
                    }
                }
                if !self.profile_nodes {
                    exec.set_node_profiling(false);
                }
                self.telemetry.publish_node_cpu(&self.smooth_node_cpu);
            }
            if playing {
                self.live.advanced(frame_pos, n);
                if !self.pending_gestures.is_empty() || self.noodle_replay.is_some() {
                    self.live.mark_inexact();
                }
                // A due checkpoint waits until the ring holds enough audio to cover the
                // save (the producer fills it deeper meanwhile, see `fill_target`).
                self.live.playing_block(exec, frame_pos, n);
                let room = live_chase::RingRoom {
                    queued: RING_CAPACITY_FRAMES.saturating_sub(self.producer.slots()) + n,
                    base: self.telemetry.ring_target_frames(),
                    capacity: RING_CAPACITY_FRAMES,
                    sample_rate,
                    guarded: self.checkpoint_ring_guard,
                };
                self.live
                    .checkpoint_when_safe(exec, frame_pos + n as u64, room);
            } else {
                self.live.lose_position();
            }
            self.pending_gestures.clear();

            // Equal-power crossfade from retiring revision -> freshly swapped revision (~10.67 ms)
            if let Some(mut old) = self.fading_out.take() {
                if let Some(old_exec) = old.executor.as_mut() {
                    old.audition_cache.set_transport_active(playing);
                    let old_sched = &old.schedule;
                    let faded = old_exec.try_render_block_live(
                        &old_sched.tempo,
                        sample_rate,
                        old.frame,
                        n,
                        |node_id, slice, out_events| {
                            if playing {
                                old_sched.events_for_block(
                                    node_id,
                                    slice.start_frame,
                                    slice.frames,
                                    out_events,
                                );
                            }
                        },
                        old.mix.as_ref().unwrap_or(&self.mix_overrides),
                        &[],
                        &mut self.xfade_l[..n],
                        &mut self.xfade_r[..n],
                        &mut [],
                        &mut [],
                    );
                    old.frame += n as u64;
                    match faded {
                        Ok(_) => {
                            mixed = old.xfade_len.saturating_sub(old.xfade_pos);
                            let mut peak_l = 0.0_f32;
                            let mut peak_r = 0.0_f32;
                            for i in 0..n {
                                let pos = old.xfade_pos + i;
                                if pos < old.xfade_len {
                                    let t = (pos as f32 + 0.5) / old.xfade_len as f32;
                                    let angle = t * std::f32::consts::FRAC_PI_2;
                                    let g_old = angle.cos();
                                    let g_new = angle.sin();
                                    self.out_l[i] = self.xfade_l[i] * g_old + self.out_l[i] * g_new;
                                    self.out_r[i] = self.xfade_r[i] * g_old + self.out_r[i] * g_new;
                                }
                                peak_l = peak_l.max(self.out_l[i].abs());
                                peak_r = peak_r.max(self.out_r[i].abs());
                            }
                            ml = peak_l;
                            mr = peak_r;
                        }
                        // The outgoing revision broke; the new one carries on alone.
                        Err(error) => {
                            self.telemetry.report(live_fault_message(&error, &old.topo));
                            old.xfade_pos = old.xfade_len;
                        }
                    }
                }
                old.xfade_pos = old.xfade_pos.saturating_add(n);
                if old.xfade_pos >= old.xfade_len {
                    self.retire_off_thread(old.executor, old.plugins);
                } else {
                    self.fading_out = Some(old);
                }
            }

            if playing {
                self.advance_playhead(n as u64, ml.max(mr));
            }
            // Advance active noodle replay audition clock & track active slots
            if let Some(replay) = self.noodle_replay.as_mut() {
                let r_end = replay.frame.saturating_add(n as u64);
                while replay.cursor < replay.events.len()
                    && replay.events[replay.cursor].frame < r_end
                {
                    match replay.events[replay.cursor].kind {
                        GestureKind::NoteOn {
                            voice_slot,
                            tone_id,
                            ..
                        } => {
                            replay.active_slots.insert((voice_slot, tone_id.0));
                        }
                        GestureKind::NoteOff {
                            voice_slot,
                            tone_id,
                            ..
                        } => {
                            replay.active_slots.remove(&(voice_slot, tone_id.0));
                        }
                        _ => {}
                    }
                    replay.cursor += 1;
                }
                replay.frame = r_end;
                let prog = (replay.frame as f32 / replay.end_frame.max(1) as f32).clamp(0.0, 1.0);
                self.telemetry.set_noodle_replay_progress(Some(prog));
                if replay.frame >= replay.end_frame && replay.cursor >= replay.events.len() {
                    self.noodle_replay = None;
                    self.telemetry.set_noodle_replay_progress(None);
                    self.audition_tail_frames = self.sample_rate as usize;
                }
            }
            if self.active_live_voices.is_empty()
                && self.noodle_replay.is_none()
                && self.audition_tail_frames > 0
            {
                self.audition_tail_frames = self.audition_tail_frames.saturating_sub(n);
            }
            (ml, mr)
        } else {
            self.out_l[..n].fill(0.0);
            self.out_r[..n].fill(0.0);
            if self.playing {
                self.advance_playhead(n as u64, 0.0);
            }
            (0.0, 0.0)
        };

        let tag = source.tag();
        // Push stereo block into SPSC ring buffer
        let mut written = 0u64;
        for i in 0..n {
            if self
                .producer
                .push(OutputFrame {
                    samples: [self.out_l[i], self.out_r[i]],
                    source: if i < mixed {
                        OutputSource::Crossfade.tag()
                    } else {
                        tag
                    },
                })
                .is_ok()
            {
                written += 1;
            } else {
                break;
            }
        }
        if written > 0 {
            self.cursors.commit_write(written);
            let demand =
                if self.playing && !self.bounce_player.enabled && self.cached_bounce.is_none() {
                    SINK_LIVE
                } else if self.playing || self.auditioning() {
                    SINK_OTHER
                } else {
                    SINK_IDLE
                };
            self.telemetry.sink_demand.store(demand, Ordering::Release);
        }

        // Smooth meter ballistics (fast attack, smooth release)
        self.smooth_master_l = master_l.max(self.smooth_master_l * 0.86);
        self.smooth_master_r = master_r.max(self.smooth_master_r * 0.86);
        for i in 0..self.strip_nodes.len().min(64) {
            self.smooth_strip_l[i] = self.strip_peaks_l[i].max(self.smooth_strip_l[i] * 0.86);
            self.smooth_strip_r[i] = self.strip_peaks_r[i].max(self.smooth_strip_r[i] * 0.86);
        }

        let block_budget_us = (n as f64 / sample_rate as f64) * 1_000_000.0;
        let elapsed_us = t_start.elapsed().as_secs_f64() * 1_000_000.0;
        let cpu_permille =
            ((elapsed_us / block_budget_us.max(1.0)) * 1000.0).clamp(0.0, 9999.0) as u32;
        let now = Instant::now();
        if cpu_permille >= self.load_peak_permille || now >= self.load_peak_until {
            self.load_peak_permille = cpu_permille;
            self.load_peak_until = now + LOAD_PEAK_HOLD;
        }

        self.publish_snapshot(cpu_permille);
    }

    fn update_loop_frames(&mut self) {
        let frame = |t| {
            self.cached_bounce.as_ref().map_or_else(
                || (self.topo.spine.ticks_to_seconds(t).0 * self.sample_rate as f64).round() as u64,
                |bounce| bounce.frame_at(t),
            )
        };
        self.loop_frames = self.loop_span.filter(|s| s.end > s.start).map(|s| {
            let start = frame(s.start);
            (start, frame(s.end).max(start.saturating_add(1)))
        });
    }

    fn set_seek_position(&mut self, tick: ScoreTick, secs: f64) {
        let frame = (secs * self.sample_rate as f64).round().max(0.0) as u64;
        self.current_frame = frame.min(self.total_frames.saturating_sub(1));
        self.seek_position = (tick.0 >= 0 && frame == self.current_frame).then_some((frame, tick));
    }

    fn advance_playhead(&mut self, frames: u64, block_peak: f32) {
        self.seek_position = None;
        let next = self.current_frame.saturating_add(frames);
        if self.looping
            && let Some((loop_start, loop_end)) = self.loop_frames
            && next >= loop_end
        {
            self.current_frame = loop_start;
            self.tail_quiet_frames = 0;
            if let Some(exec) = self.executor.as_mut() {
                exec.reset_all(self.sample_rate);
                self.live.lose_position();
            }
            return;
        }
        if next >= self.total_frames {
            if self.looping {
                self.current_frame = 0;
                self.tail_quiet_frames = 0;
                if let Some(exec) = self.executor.as_mut() {
                    exec.reset_all(self.sample_rate);
                    self.live.lose_position();
                }
            } else {
                // Keep rendering past score end so reverbs, delays, and natural note
                // releases ring out completely, sleeping playback once audio goes quiet.
                let quiet_start = self
                    .schedule
                    .last_event_frame()
                    .map_or(self.total_frames, |last| {
                        self.total_frames.max(last.saturating_add(1))
                    });
                let past = next.saturating_sub(quiet_start);
                let min_tail = (LIVE_TAIL_MIN_SECS * self.sample_rate as f64) as u64;
                let max_tail_secs = explicit_tail_seconds(&self.topo)
                    .unwrap_or(0.0)
                    .max(LIVE_TAIL_MAX_SECS);
                let max_tail = (max_tail_secs * self.sample_rate as f64) as u64;
                let silence_hold = (LIVE_TAIL_SILENCE_HOLD_SECS * self.sample_rate as f64) as usize;

                if next >= quiet_start && past >= min_tail && block_peak < LIVE_TAIL_SILENCE_PEAK {
                    self.tail_quiet_frames = self.tail_quiet_frames.saturating_add(frames as usize);
                } else {
                    self.tail_quiet_frames = 0;
                }

                if self.tail_quiet_frames >= silence_hold || past >= max_tail {
                    self.current_frame = self.total_frames;
                    self.playing = false;
                    self.tail_quiet_frames = 0;
                    if let Some(exec) = self.executor.as_mut() {
                        exec.reset_all(self.sample_rate);
                        self.live.lose_position();
                    }
                } else {
                    self.current_frame = next;
                }
            }
        } else {
            self.current_frame = next;
            self.tail_quiet_frames = 0;
        }
    }

    fn frame_in_revision(&self, prep: &PreparedRevision) -> u64 {
        let tick = self.tick_at_playhead();
        let seconds = prep.topo.spine.ticks_to_seconds(tick).0;
        let frame = (seconds * self.sample_rate as f64).round() as u64;
        frame.min(prep.total_frames.saturating_sub(1))
    }

    fn tick_at_playhead(&self) -> ScoreTick {
        let tick_frame = if let Some(bounce) = self
            .cached_bounce
            .as_ref()
            .filter(|_| !self.bounce_player.enabled)
        {
            self.current_frame.min(bounce.end())
        } else {
            self.current_frame.min(self.total_frames)
        };
        let secs = Seconds(tick_frame as f64 / self.sample_rate as f64);
        self.seek_position
            .filter(|(frame, _)| *frame == tick_frame)
            .map(|(_, tick)| tick)
            .unwrap_or_else(|| {
                self.cached_bounce
                    .as_ref()
                    .filter(|_| !self.bounce_player.enabled)
                    .map_or_else(
                        || self.schedule.tempo.seconds_to_tick(secs),
                        |bounce| bounce.tick_at(tick_frame),
                    )
            })
    }

    fn auditioning(&self) -> bool {
        !self.active_live_voices.is_empty()
            || self.audition_tail_frames > 0
            || self.noodle_replay.is_some()
    }

    fn publish_snapshot(&mut self, cpu_permille: u32) {
        self.seq = self.seq.wrapping_add(1);
        let tick = self.tick_at_playhead();
        if let Some(pair) = self.cursors.shortages() {
            self.shortages = pair;
        }
        let mut snap = ShmTelemetrySnapshot {
            sequence: self.seq,
            playing: u32::from(self.playing),
            sample_rate: self.sample_rate,
            current_frame: self.current_frame,
            current_tick: tick.0,
            underrun_count: self.shortages.0,
            missing_frames: self.shortages.1,
            cpu_load_permille: cpu_permille,
            peak_load_permille: self.load_peak_permille,
            skipped_checkpoints: u32::try_from(self.live.skipped).unwrap_or(u32::MAX),
            active_strips: self.strip_nodes.len().min(64) as u32,
            master_peak_l: self.smooth_master_l,
            master_peak_r: self.smooth_master_r,
            strip_peak_l: self.smooth_strip_l,
            strip_peak_r: self.smooth_strip_r,
            ..ShmTelemetrySnapshot::default()
        };
        if snap.sample_rate == 0 {
            snap.sample_rate = DEFAULT_SAMPLE_RATE;
        }
        let auditioning = self.auditioning();
        if !self.playing && !auditioning {
            self.telemetry
                .sink_demand
                .store(SINK_IDLE, Ordering::Release);
        }
        self.telemetry.publish(snap, auditioning);
        if let Some(shm) = &mut self.shm {
            shm.publish(&snap);
        }
        if let Some(waker) = &self.waker {
            waker();
        }
    }
}

impl Drop for EngineWorker {
    fn drop(&mut self) {
        if let Some(old_fade) = self.fading_out.take() {
            let _ = self.loader_tx.send(LoaderMsg::Retire {
                executor: old_fade.executor,
                plugins: old_fade.plugins,
            });
        }
        let exec = self.executor.take();
        let plugins = self.plugins.take();
        if exec.is_some() || plugins.is_some() {
            let _ = self.loader_tx.send(LoaderMsg::Retire {
                executor: exec,
                plugins,
            });
        }
    }
}

/// Status-line text for a live executor failure, naming the device.
fn live_fault_message(error: &GraphError, topo: &SessionTopology) -> String {
    let path = |node: NodeId| {
        topo.devices
            .iter()
            .find(|d| d.node_id == node)
            .map_or_else(|| format!("node {}", node.0), |d| d.path.clone())
    };
    match error {
        GraphError::KernelPanicked { node } => {
            format!("Live playback stopped: `{}` panicked", path(*node))
        }
        GraphError::WorkerLost => "Live playback stopped: a DSP worker thread was lost".into(),
        other => format!("Live playback stopped: {other:?}"),
    }
}

/// Invert `FormSpine::ticks_to_seconds` monotonically via binary search so telemetry
/// `current_tick` matches exact tempo curves (including `LinearRamp`).
pub fn seconds_to_tick(spine: &FormSpine, target: Seconds) -> ScoreTick {
    let end = spine
        .sections
        .last()
        .map(|s| s.span.end.0)
        .unwrap_or(CANONICAL_PPQ * 16);
    if target.0 <= 0.0 || end <= 0 {
        return ScoreTick::ZERO;
    }
    let total_s = spine.ticks_to_seconds(ScoreTick(end)).0;
    if target.0 >= total_s {
        return ScoreTick(end);
    }
    let mut lo: i64 = 0;
    let mut hi: i64 = end;
    for _ in 0..36 {
        let mid = lo + (hi - lo) / 2;
        if spine.ticks_to_seconds(ScoreTick(mid)).0 < target.0 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    ScoreTick(hi)
}

#[cfg(test)]
#[allow(non_snake_case)]
mod D_desk_engine_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod W_render_desk_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod X_desk_live_engine_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use muz_kernels::builtin_device_specs;
    use muz_plugins::{VocalAudioBuffer, VocalPlaybackKernel};
    use muz_types::{AudioEdge, BusBinding, DeviceExtraSpec, VoiceMode};

    #[test]
    fn desk_engine_wires_vocal_playback_external_plugin_fallback_and_bus_pan() {
        let src = r#"piece desk_wiring_demo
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
"#;
        let mut ws = compile_source_str("desk_wiring_demo.mz", src).expect("compile fixture");
        // An insert that is an external plugin not installed here fails the
        // bounce: nothing stands in for it.
        let mut missing = ws.clone();
        let insert_id = missing.topology.tracks[0].insert_nodes[0];
        let insert_dev = std::sync::Arc::make_mut(&mut missing.topology)
            .devices
            .iter_mut()
            .find(|d| d.node_id == insert_id)
            .unwrap();
        insert_dev.spec.category = DeviceCategory::ExternalPlugin;
        insert_dev.plugin_bundle_id = Some("missing_desk_optional_fx".to_owned());
        insert_dev.extra = Some(Box::new(DeviceExtraSpec {
            plugin_state_path: Some("missing.json".to_owned()),
            clap_param_values: vec![(7, 0.25)],
            offline_render: false,
            ..Default::default()
        }));
        let span = missing.topology.spine.sections[0].span;
        assert!(
            render_workspace_span_clip("vocal_test", &missing, span, DEFAULT_SAMPLE_RATE).is_err(),
            "a missing external plugin must fail the bounce"
        );

        // Add a hard-right aux bus that the track feeds directly
        let aux_id = NodeId(901);
        let master_id = ws
            .topology
            .buses
            .iter()
            .find(|b| b.bus_id == "master")
            .unwrap()
            .node_id;
        let bus_spec = builtin_device_specs()
            .into_iter()
            .find(|s| s.type_id == "bus.stereo")
            .unwrap();
        std::sync::Arc::make_mut(&mut ws.topology)
            .devices
            .push(DeviceInstanceSpec {
                node_id: aux_id,
                path: "aux_r".to_owned(),
                spec: bus_spec,
                param_values: vec![(ParamIdx(0), 0.0), (ParamIdx(1), 1.0)],
                voice_mode: VoiceMode::Poly,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            });
        std::sync::Arc::make_mut(&mut ws.topology)
            .buses
            .push(BusBinding {
                bus_id: "aux_r".to_owned(),
                node_id: aux_id,
                insert_nodes: Vec::new(),
                output_bus: Some("master".to_owned()),
                gain_db: 0.0,
                pan: 1.0,
            });
        std::sync::Arc::make_mut(&mut ws.topology)
            .edges
            .retain(|e| !(e.to == master_id && !e.is_sidechain));
        std::sync::Arc::make_mut(&mut ws.topology)
            .edges
            .push(AudioEdge {
                from: aux_id,
                to: master_id,
                gain_db: 0.0,
                is_sidechain: false,
            });
        let track = &ws.topology.tracks[0];
        let track_out = track
            .insert_nodes
            .last()
            .copied()
            .or(track.instrument_node)
            .unwrap();
        std::sync::Arc::make_mut(&mut ws.topology)
            .edges
            .push(AudioEdge {
                from: track_out,
                to: aux_id,
                gain_db: 0.0,
                is_sidechain: false,
            });

        let span = ws.topology.spine.sections[0].span;
        let clip = render_workspace_span_clip("vocal_test", &ws, span, DEFAULT_SAMPLE_RATE)
            .expect("bounce clip succeeds with vocal playback");
        let l_peak = clip
            .frames
            .iter()
            .fold(0.0_f32, |acc, &[l, _]| acc.max(l.abs()));
        let r_peak = clip
            .frames
            .iter()
            .fold(0.0_f32, |acc, &[_, r]| acc.max(r.abs()));
        assert!(
            l_peak < 1e-5,
            "hard-right bus pan should silence left channel, got {l_peak}"
        );
        assert!(
            r_peak > 0.005,
            "hard-right bus pan + VocalPlaybackKernel should produce audible right channel, got {r_peak}"
        );

        // Verify DeskVocalKernel outputs silence when paused and audio when playing
        let playing = Arc::new(AtomicBool::new(false));
        let buf = Arc::new(VocalAudioBuffer::new(48_000, vec![0.5; 256], vec![-0.5; 256]).unwrap());
        let mut vk = DeskVocalKernel {
            inner: Box::new(VocalPlaybackKernel::new(NodeId(42), buf)),
            playing: playing.clone(),
        };
        vk.reset(48_000);
        let mut out_l = [0.0_f32; 64];
        let mut out_r = [0.0_f32; 64];
        let slice = TransportSlice {
            start_tick: ScoreTick::ZERO,
            end_tick: ScoreTick(1000),
            start_frame: 0,
            frames: 64,
        };
        {
            let mut outputs = [&mut out_l[..], &mut out_r[..]];
            let _ = vk.process(
                slice,
                &[],
                &mut AudioBlock {
                    inputs: &[],
                    sidechain: &[],
                    outputs: &mut outputs,
                    frames: 64,
                },
            );
        }
        assert!(out_l.iter().all(|&s| s == 0.0));
        playing.store(true, Ordering::Relaxed);
        {
            let mut outputs = [&mut out_l[..], &mut out_r[..]];
            let _ = vk.process(
                slice,
                &[],
                &mut AudioBlock {
                    inputs: &[],
                    sidechain: &[],
                    outputs: &mut outputs,
                    frames: 64,
                },
            );
        }
        assert!((out_l[0] - 0.5).abs() < 1e-6);
        assert!((out_r[0] + 0.5).abs() < 1e-6);
    }

    #[test]
    fn hot_reload_mid_playback_has_zero_dropout_and_swaps_to_new_revision() {
        let src_v1 = r#"piece seamless_reload_test
meter 4/4
tempo 120bpm
key C major
form main:8
harmony main = | Cmaj7 | Cmaj7 | Fmaj7 | G7 | Cmaj7 | Am7 | Dm7 | G7 |

part pad in main : Poly {
  score {
    | c4:w | e4:w | f4:w | g4:w | c4:w | a3:w | d4:w | g4:w |
  }
}

track pad = pad -> synth.studio() -> master @ -4.0dB
"#;
        let src_v2 = src_v1
            .replace("seamless_reload_test", "seamless_variant")
            .replace("@ -4.0dB", "@ -1.0dB");
        let ws1 = compile_source_str("seamless_reload_test.mz", src_v1).expect("compile v1");
        let ws2 = compile_source_str("seamless_reload_test.mz", &src_v2).expect("compile v2");

        // Real-time paced silent NullSink (`fast_null_sink = false`) so ring-buffer underruns
        // would show up immediately if the audio producer thread ever stalled on reload!
        let engine = EngineHandle::start(ws1, ScoreTick::ZERO, true, false, None)
            .expect("start silent engine");
        assert!(
            engine.wait_until_ready(Duration::from_secs(10)),
            "initial workspace load ready"
        );
        let gen1 = engine.loaded_generation();
        assert!(gen1 >= 1);

        engine.send(EngineCmd::Play);
        let warmup_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < warmup_deadline {
            let snap = engine.telemetry();
            if snap.current_frame >= 2048 && snap.master_peak_l.max(snap.master_peak_r) > 1e-4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let pre = engine.telemetry();
        assert!(
            pre.playing != 0,
            "engine should be playing before hot-reload"
        );
        assert!(
            pre.master_peak_l.max(pre.master_peak_r) > 1e-4,
            "v1 audio must be audible before hot-reload"
        );
        let underruns_before = engine.underrun_count();

        // Trigger off-thread hot-reload mid-playback!
        engine.load_workspace(Box::new(ws2), SwapMode::Gapless);

        let swap_deadline = Instant::now() + Duration::from_secs(5);
        let mut min_peak_during_swap = f32::MAX;
        let mut swapped = false;
        while Instant::now() < swap_deadline {
            let snap = engine.telemetry();
            let pk = snap.master_peak_l.max(snap.master_peak_r);
            min_peak_during_swap = min_peak_during_swap.min(pk);
            if engine.loaded_generation() > gen1 {
                swapped = true;
                // Let crossfade complete and render a few blocks of v2
                std::thread::sleep(Duration::from_millis(40));
                break;
            }
            std::thread::sleep(Duration::from_millis(3));
        }

        let post = engine.telemetry();
        let underruns_after = engine.underrun_count();
        engine.shutdown();

        assert!(swapped, "background loader must swap in v2 revision");
        assert_eq!(
            underruns_after, underruns_before,
            "mid-playback hot-reload must produce ZERO ring-buffer underruns"
        );
        assert!(
            post.playing != 0,
            "playing state must be preserved across same-piece reload"
        );
        assert!(
            post.current_frame > pre.current_frame,
            "playhead must continue advancing smoothly across reload"
        );
        assert!(
            min_peak_during_swap > 1e-4 && post.master_peak_l.max(post.master_peak_r) > 1e-4,
            "audio output must remain continuously audible through crossfade (min={min_peak_during_swap}, post={})",
            post.master_peak_l.max(post.master_peak_r)
        );
    }

    #[test]
    fn live_playback_rings_out_past_score_end_and_auto_sleeps_when_quiet() {
        // 1 beat at 120bpm (= 0.5s = 24,000 frames) with a long reverb tail and NO `tail` decl.
        let src = r#"
piece ring_out_test
tempo 120bpm
meter 1/4
form main:1
part p in main : Poly { score { | C4:q | } }
track t = p -> synth.studio({ release: 0.4s }) -> [fx.reverb({ mix: 0.65, decay: 0.85 })] -> master
"#;
        let ws = compile_source_str("ring_out_test.mz", src).expect("compile");
        let score_frames = (0.5 * DEFAULT_SAMPLE_RATE as f64).ceil() as u64;

        let engine = EngineHandle::start(ws, ScoreTick::ZERO, true, true, None)
            .expect("start fast silent engine");
        assert!(engine.wait_until_ready(Duration::from_secs(5)));

        engine.send(EngineCmd::Play);
        let mut saw_ringing_past_end = false;
        let mut saw_audible_in_tail = false;
        let mut auto_stopped = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let snap = engine.telemetry();
            if snap.playing != 0 && snap.current_frame > score_frames + 4096 {
                saw_ringing_past_end = true;
                if snap.master_peak_l.max(snap.master_peak_r) > 1e-4 {
                    saw_audible_in_tail = true;
                }
            }
            if saw_ringing_past_end && snap.playing == 0 {
                auto_stopped = true;
                assert_eq!(
                    snap.current_frame, score_frames,
                    "auto-stop should park playhead cleanly at score end"
                );
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        engine.shutdown();

        assert!(
            saw_ringing_past_end,
            "live playback must continue past score end instead of cutting off abruptly"
        );
        assert!(
            saw_audible_in_tail,
            "reverb/release tail must remain audibly ringing past score end"
        );
        assert!(
            auto_stopped,
            "live playback must automatically sleep once tail decays below silence floor"
        );
    }

    #[test]
    fn score_mute_silences_written_notes_while_keeping_live_noodle_and_replay_audible() {
        let src = r#"
piece score_mute_test
tempo 120bpm
meter 4/4
form main:4
part p in main : Poly { score { | C4:w | E4:w | G4:w | C5:w | } }
track lead = p -> synth.studio() -> master
"#;
        let ws = compile_source_str("score_mute_test.mz", src).expect("compile");
        let lead_node = ws.topology.tracks[0]
            .instrument_node
            .expect("instrument node");

        let engine = EngineHandle::start(ws, ScoreTick::ZERO, true, true, None)
            .expect("start fast silent engine");
        assert!(engine.wait_until_ready(Duration::from_secs(5)));

        // 1. Mute lead's written score BEFORE playing -> playback advances silently!
        let mut muted = BTreeSet::new();
        muted.insert(lead_node);
        engine.send(EngineCmd::SetScoreMutedNodes(muted));
        engine.send(EngineCmd::Play);

        let mut peak_while_score_muted = 0.0_f32;
        let d1 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < d1 {
            let snap = engine.telemetry();
            peak_while_score_muted =
                peak_while_score_muted.max(snap.master_peak_l.max(snap.master_peak_r));
            if snap.current_frame >= 16_384 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            peak_while_score_muted < 1e-4,
            "score-muted track must silence written score notes during playback, got peak {peak_while_score_muted}"
        );

        // 2. While STILL score-muted and playing, trigger a LiveGesture on the exact same node -> MUST sound!
        engine.send(EngineCmd::LiveGesture {
            node_id: lead_node,
            kind: GestureKind::NoteOn {
                voice_slot: crate::noodle::AUDITION_VOICE_BASE,
                voicing_id: DefId(999),
                tone_id: DefId(999),
                pitch_midi: 69.0,
                velocity: 0.9,
            },
        });
        let mut peak_live_noodle = 0.0_f32;
        let d2 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < d2 {
            let snap = engine.telemetry();
            peak_live_noodle = peak_live_noodle.max(snap.master_peak_l.max(snap.master_peak_r));
            if peak_live_noodle > 1e-3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            peak_live_noodle > 1e-3,
            "live noodling on a score-muted track must sound through its instrument & FX, got {peak_live_noodle}"
        );

        // 3. Pause and audition a Replay Buffer phrase via PlayNoodleReplay -> MUST sound!
        engine.send(EngineCmd::Pause);
        engine.send(EngineCmd::AllNotesOff);
        std::thread::sleep(Duration::from_millis(30));
        engine.send(EngineCmd::PlayNoodleReplay {
            node_id: lead_node,
            notes: vec![
                (0, CANONICAL_PPQ / 2, 60, 0.85),
                (CANONICAL_PPQ / 2, CANONICAL_PPQ / 2, 64, 0.85),
            ],
            bpm: 120.0,
        });
        let mut peak_replay = 0.0_f32;
        let d3 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < d3 {
            let snap = engine.telemetry();
            peak_replay = peak_replay.max(snap.master_peak_l.max(snap.master_peak_r));
            if peak_replay > 1e-3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        engine.shutdown();

        assert!(
            peak_replay > 1e-3,
            "PlayNoodleReplay must audition captured notes cleanly, got {peak_replay}"
        );
    }

    #[test]
    fn desk_vocal_synth_requests_forward_opts_and_preserve_section_voices() {
        let src = r#"piece desk_vocal_sections
meter 4/4
tempo 120bpm
key C major
form verse:1 chorus:1
harmony verse = | Cmaj7 |
harmony chorus = | G7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
  with vibrato(rate = 5.1Hz, depth = 24c, delay = 210ms)
}

part lead_vox in chorus : Vocal(voice = "tenor_bright", mode = Melody) {
  score { | g5:h a5:h | }
  lyrics "fly high"
  with vibrato(rate = 5.9Hz, depth = 38c, delay = 150ms)
}

track vocal = lead_vox -> vocal.synth(
  control_mode = "melody",
  cfg = 4.1,
  steps = 48,
  seed = 707,
  scoop_cents = -50c,
  fall_cents = -25c
) -> master
"#;
        let ws = compile_source_str("desk_vocal_sections.mz", src).unwrap();
        let topo = ensure_renderable_topology(&ws);
        let tr = &topo.tracks[0];
        let dev = topo
            .devices
            .iter()
            .find(|d| Some(d.node_id) == tr.instrument_node)
            .unwrap();
        let part = &ws.parts["lead_vox"].score;
        let perf = ws.parts.get("lead_vox").map(|p| &p.performance);
        let performed = lower_part_performed(part, perf, &topo.spine).unwrap();

        let reqs = build_vocal_synth_requests_for_track(
            &ws,
            "lead_vox",
            Some(dev),
            &performed.tones,
            DEFAULT_SAMPLE_RATE,
            &topo,
        )
        .unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].voice_id, "alto_warm");
        assert_eq!(reqs[1].voice_id, "tenor_bright");
        for req in &reqs {
            assert_eq!(req.control_mode.as_deref(), Some("melody"));
            assert!((req.cfg.unwrap() - 4.1).abs() < 1e-4);
            assert_eq!(req.steps, Some(48));
            assert_eq!(req.seed, Some(707));
        }
        assert!((reqs[0].notes[0].vibrato_rate_hz - 5.1).abs() < 1e-4);
        assert!((reqs[0].notes[0].vibrato_depth_cents - 24.0).abs() < 1e-3);
        assert!((reqs[0].notes[0].scoop_cents + 50.0).abs() < 1e-3);
        assert!((reqs[0].notes[0].fall_cents + 25.0).abs() < 1e-3);
        assert!((reqs[1].notes[0].vibrato_rate_hz - 5.9).abs() < 1e-4);
        assert!((reqs[1].notes[0].vibrato_depth_cents - 38.0).abs() < 1e-3);
    }

    #[test]
    fn extract_vocals_merges_partial_vibrato_without_cross_section_bleed() {
        let src = r#"piece desk_vocal_partial_vib
meter 4/4
tempo 120bpm
key C major
form verse:1 bridge:1 chorus:1
harmony verse = | Cmaj7 |
harmony bridge = | Am7 |
harmony chorus = | G7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
}

part lead_vox in bridge : Vocal(voice = "alto_warm", mode = Melody) {
  score { | e5:h f5:h | }
  lyrics "stay warm"
  with { vibrato_depth: 40c }
}

part lead_vox in chorus : Vocal(voice = "alto_warm", mode = Melody) {
  score { | g5:h a5:h | }
  lyrics "fly high"
  with vibrato(rate = 6.1Hz, depth = 46c, delay = 120ms)
}

track vocal = lead_vox -> vocal.synth(vibrato_rate = 5.0Hz) -> master
"#;
        let ws = compile_source_str("desk_vocal_partial_vib.mz", src).unwrap();
        let topo = ensure_renderable_topology(&ws);
        let tr = &topo.tracks[0];
        let dev = topo
            .devices
            .iter()
            .find(|d| Some(d.node_id) == tr.instrument_node)
            .unwrap();
        let part = &ws.parts["lead_vox"].score;
        let perf = ws.parts.get("lead_vox").map(|p| &p.performance);
        let performed = lower_part_performed(part, perf, &topo.spine).unwrap();

        let reqs = build_vocal_synth_requests_for_track(
            &ws,
            "lead_vox",
            Some(dev),
            &performed.tones,
            DEFAULT_SAMPLE_RATE,
            &topo,
        )
        .unwrap();
        assert_eq!(reqs.len(), 1);
        let notes = &reqs[0].notes;
        assert_eq!(notes.len(), 6);

        // Verse: inherits device vibrato_rate=5.0Hz + default depth/delay, no bleed from chorus
        for n in &notes[0..2] {
            assert!((n.vibrato_rate_hz - 5.0).abs() < 1e-4);
            assert!((n.vibrato_depth_cents - DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS).abs() < 1e-3);
            assert!((n.vibrato_delay_s - DEFAULT_VOCAL_VIBRATO_DELAY_S).abs() < 1e-4);
        }
        // Bridge: partial vibrato_depth=40c merges over device rate=5.0Hz + default delay
        for n in &notes[2..4] {
            assert!((n.vibrato_rate_hz - 5.0).abs() < 1e-4);
            assert!((n.vibrato_depth_cents - 40.0).abs() < 1e-3);
            assert!((n.vibrato_delay_s - DEFAULT_VOCAL_VIBRATO_DELAY_S).abs() < 1e-4);
        }
        // Chorus: full explicit vibrato
        for n in &notes[4..6] {
            assert!((n.vibrato_rate_hz - 6.1).abs() < 1e-4);
            assert!((n.vibrato_depth_cents - 46.0).abs() < 1e-3);
            assert!((n.vibrato_delay_s - 0.12).abs() < 1e-4);
        }
    }
}
