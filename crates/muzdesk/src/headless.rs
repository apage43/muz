//! Deterministic headless offscreen `--check-render` and `--check-engine` pipelines.
//!
//! - `--check-render`: renders the live `rune` UI directly into an offscreen `wgpu::Texture`
//!   (with optional named `--scene`) and writes PNG bytes with zero window creation and zero
//!   audio hardware access. When that render path fails the check fails: there is no
//!   substitute image.
//! - `--check-engine`: boots `DeskAudioEngine` in strictly silent (`NullSink`) mode with zero
//!   window and zero `/dev/snd` FDs, exercising playback, seek, loop wrap, paused `LiveGesture`
//!   auditioning, staging + CAS apply, and A/B/X bounce switching.

use crate::engine::{
    DEFAULT_SAMPLE_RATE, EMBEDDED_CENTRIFUGE, EngineCmd, EngineHandle, compile_default_or_target,
    first_sounding_tick, render_workspace_span_clip,
};
use crate::noodle::AUDITION_VOICE_BASE;
use crate::scenes;
use crate::state::{AbxSide, DeskLaunchOptions, DeskState};
use crate::view::desk_view;
use anyhow::{Context, Result, bail, ensure};
use muz_proto::{
    ChangeMutation, ChangeRecord, ParamOverrideOp, ScoreOverrideMode, ScoreOverrideOp,
    SketchCoordinateSpace, SketchNoteAtom,
};
use muz_types::{
    BoundaryPolicy, CANONICAL_PPQ, DefId, GestureKind, OccurrencePath, ParamIdx, ScoreTick,
    TickSpan,
};
use muz_workspace::{CollaborationStore, compute_mz_tree_digest, generate_ulid};
use rune::render::{Gpu, OFFSCREEN_FORMAT, Offscreen, Renderer, write_png};
use rune::runtime::{Env, Runtime};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderBackend {
    WgpuRune,
}

#[derive(Clone, Debug)]
pub struct RenderReport {
    pub out_path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub backend: RenderBackend,
    pub instance_count: usize,
    pub scene: String,
}

#[derive(Clone, Debug)]
pub struct EngineCheckReport {
    pub piece_name: String,
    pub frames_advanced: u64,
    pub master_peak: f32,
    pub max_strip_peak: f32,
    pub loop_wrapped: bool,
    pub paused_noodle_peak: f32,
    pub cas_revision_after: u64,
    pub abx_switched: bool,
    pub snd_fd_count: usize,
}

/// Count open file descriptors under `/proc/self/fd` pointing to `/dev/snd` (Linux).
pub fn count_dev_snd_fds() -> usize {
    let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            std::fs::read_link(e.path())
                .ok()
                .and_then(|p| p.to_str().map(|s| s.starts_with("/dev/snd")))
                .unwrap_or(false)
        })
        .count()
}

/// Render `state` offscreen into `opts.check_render_out` at `opts.viewport`
/// without opening any GUI window or audio device.
///
/// Fails when the `wgpu` render or the PNG write fails; a failed check leaves no image at
/// the output path.
pub fn render_check_png(state: &DeskState, opts: &DeskLaunchOptions) -> Result<RenderReport> {
    render_check_png_with(state, opts, render_via_wgpu_rune)
}

/// [`render_check_png`] with the rasteriser passed in, so its failure path can be exercised
/// on hosts that do have a `wgpu` adapter.
pub(crate) fn render_check_png_with(
    state: &DeskState,
    opts: &DeskLaunchOptions,
    rasterise: impl FnOnce(&mut Runtime<DeskState>, u32, u32, &Path) -> Result<()>,
) -> Result<RenderReport> {
    let out_str = opts
        .check_render_out
        .as_deref()
        .context("DeskLaunchOptions::check_render_out must be set for headless render")?;
    let out_path = PathBuf::from(out_str);
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    // An image left by an earlier run must never be read as this check's result, whichever
    // step below fails.
    match std::fs::remove_file(&out_path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(anyhow::Error::from(e)
                .context(format!("removing stale check image {}", out_path.display())));
        }
        _ => {}
    }

    let (w, h) = opts.viewport;
    let scale = opts.scale.max(0.5);
    let logical_w = w as f32 / scale;
    let logical_h = h as f32 / scale;

    let mut render_state = state.clone();
    render_state.viewport = (logical_w, logical_h);
    let scene_name = opts.scene.as_deref().unwrap_or("default").to_owned();
    if let Some(sc) = opts.scene.as_deref() {
        if !scenes::apply_scene(&mut render_state, sc) {
            let names: Vec<&str> = scenes::SCENES.iter().map(|(n, _)| *n).collect();
            bail!(
                "unknown desk scene `{sc}`; valid scenes: {}",
                names.join(", ")
            );
        }
    } else {
        render_state.sync_live_bindings();
    }

    let mut rt = Runtime::new(
        render_state,
        desk_view,
        (logical_w, logical_h),
        Env::new(true, scale),
    );
    rt.frame(0.0);
    rt.frame(0.016);
    let instance_count = rt.instances.len();

    if let Err(err) = rasterise(&mut rt, w, h, &out_path) {
        // Leave nothing at the output path that could be read as this check's image.
        let _ = std::fs::remove_file(&out_path);
        return Err(err.context(format!(
            "desk check-render of scene `{scene_name}` at {w}x{h} failed"
        )));
    }
    Ok(RenderReport {
        out_path,
        width: w,
        height: h,
        backend: RenderBackend::WgpuRune,
        instance_count,
        scene: scene_name,
    })
}

/// Longest wait for a graph (SFZ, plugins, vocals) to load.
const LOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest wait for one playback stage to show its result. Only a failing check waits this
/// long, so it leaves room for a machine that is busy with other work.
const STAGE_TIMEOUT: Duration = Duration::from_secs(20);

/// Polls `done` until it holds or `timeout` passes.
fn wait_for(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Switches the playing A/B/X trial to each side and waits until that side has rendered
/// audio of its own. Master meters cannot show this: they decay from whatever played
/// before, and one reading can fall into a rest of the looping clip.
pub(crate) fn check_abx_sides(
    engine: &EngineHandle,
    generation: u64,
    timeout: Duration,
) -> Result<()> {
    for side in [AbxSide::A, AbxSide::B, AbxSide::X] {
        engine.send(EngineCmd::SwitchAbx(side));
        ensure!(
            wait_for(timeout, || engine.trial_side_sounded(generation, side)),
            "A/B/X BouncePlayer produced silent output on NullSink (side {side:?}, waited {}s)",
            timeout.as_secs_f32()
        );
    }
    Ok(())
}

/// Run the full headless `--check-engine --silent` verification suite on `NullSink`
/// (zero GUI windows, zero `/dev/snd` file descriptors).
pub fn run_check_engine(opts: &DeskLaunchOptions) -> Result<EngineCheckReport> {
    ensure!(
        opts.midi_input.is_none(),
        "hardware MIDI input needs a live session; it is off with --check-engine"
    );
    let target = opts.project_path.as_deref().map(Path::new);
    let (ws, _, _) = compile_default_or_target(target);
    let piece_name = ws.topology.piece_name.clone();
    let initial_tick = first_sounding_tick(&ws);

    // Strictly silent NullSink in fast drain mode for deterministic CI speed
    let engine = EngineHandle::start(ws.clone(), initial_tick, true, true, None)?;
    // Wait for background worker to finish compiling and instantiating SFZ/plugin kernels
    // before starting Play/Loop/Noodle/CAS/ABX verification (fast pieces return in <50ms,
    // while large multi-track SFZ/CLAP/VST3 arrangements have headroom to load cleanly).
    ensure!(
        engine.wait_until_ready(LOAD_TIMEOUT),
        "engine worker failed to finish initial graph/kernel load within {}s",
        LOAD_TIMEOUT.as_secs()
    );
    let start_snap = engine.telemetry();

    // 1. Play -> verify current_frame & current_tick advance with non-zero master & strip peaks
    engine.send(EngineCmd::Play);
    let mut frames_advanced = 0u64;
    let mut master_peak = 0.0_f32;
    let mut max_strip_peak = 0.0_f32;
    let deadline = Instant::now() + STAGE_TIMEOUT;
    while Instant::now() < deadline {
        let snap = engine.telemetry();
        frames_advanced = snap.current_frame.saturating_sub(start_snap.current_frame);
        master_peak = master_peak.max(snap.master_peak_l).max(snap.master_peak_r);
        for &p in snap.strip_peak_l.iter().chain(snap.strip_peak_r.iter()) {
            max_strip_peak = max_strip_peak.max(p);
        }
        if frames_advanced >= 8_192 && master_peak > 1e-4 && max_strip_peak > 1e-4 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    ensure!(
        frames_advanced >= 2_048,
        "engine failed to advance frames during Play (advanced={frames_advanced})"
    );
    ensure!(
        master_peak > 1e-4,
        "master peak remained silent during Play ({master_peak})"
    );
    ensure!(
        max_strip_peak > 1e-4,
        "strip peaks remained silent during Play ({max_strip_peak})"
    );

    // 2. Seek + SetLoop -> verify loop wraps cleanly back to loop_start
    let loop_start = initial_tick;
    let loop_end = ScoreTick(initial_tick.0 + CANONICAL_PPQ / 2);
    let loop_start_frame = (ws.topology.spine.ticks_to_seconds(loop_start).0
        * DEFAULT_SAMPLE_RATE as f64)
        .round() as u64;
    let loop_end_frame = (ws.topology.spine.ticks_to_seconds(loop_end).0
        * DEFAULT_SAMPLE_RATE as f64)
        .round() as u64;
    engine.send(EngineCmd::SetLoop(Some(TickSpan {
        start: loop_start,
        end: loop_end,
    })));
    engine.send(EngineCmd::SetLooping(true));
    engine.send(EngineCmd::SeekTick(ScoreTick(
        loop_end.0 - CANONICAL_PPQ / 16,
    )));
    let mut saw_near_end = false;
    let mut loop_wrapped = false;
    let wrap_deadline = Instant::now() + STAGE_TIMEOUT;
    while Instant::now() < wrap_deadline {
        let f = engine.telemetry().current_frame;
        if f >= loop_start_frame + (loop_end_frame - loop_start_frame) / 2 {
            saw_near_end = true;
        }
        if saw_near_end && f < loop_start_frame + (loop_end_frame - loop_start_frame) / 2 {
            loop_wrapped = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    ensure!(loop_wrapped, "engine failed to wrap playhead at loop end");

    // 3. Pause + LiveGesture auditioning -> transient non-zero peak on target strip
    engine.send(EngineCmd::Pause);
    std::thread::sleep(Duration::from_millis(40));
    let target_node = ws
        .topology
        .tracks
        .iter()
        .find_map(|t| t.instrument_node)
        .context("workspace has no instrument node for LiveGesture check")?;
    engine.send(EngineCmd::LiveGesture {
        node_id: target_node,
        kind: GestureKind::NoteOn {
            voice_slot: AUDITION_VOICE_BASE,
            voicing_id: DefId(0xF000_0001),
            tone_id: DefId(0xF000_0001),
            pitch_midi: 64.0,
            velocity: 0.92,
        },
    });
    let mut paused_noodle_peak = 0.0_f32;
    let noodle_deadline = Instant::now() + STAGE_TIMEOUT;
    while Instant::now() < noodle_deadline {
        let snap = engine.telemetry();
        let pk = snap
            .master_peak_l
            .max(snap.master_peak_r)
            .max(snap.strip_peak_l.iter().copied().fold(0.0_f32, f32::max));
        paused_noodle_peak = paused_noodle_peak.max(pk);
        if paused_noodle_peak > 1e-4 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    engine.send(EngineCmd::AllNotesOff);
    ensure!(
        paused_noodle_peak > 1e-4,
        "paused LiveGesture produced no audio peak ({paused_noodle_peak})"
    );

    // 4. Staging ParamOverrideOp + ScoreOverrideOp & Apply (CAS) on isolated temp workspace
    let tmp_dir = std::env::temp_dir().join(format!("mz-desk-check-{}", generate_ulid()));
    std::fs::create_dir_all(&tmp_dir).context("creating temp workspace for CAS check")?;
    struct TempDirCleanup(PathBuf);
    impl Drop for TempDirCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = TempDirCleanup(tmp_dir.clone());
    let piece_file = tmp_dir.join("centrifuge_band.mz");
    std::fs::write(&piece_file, EMBEDDED_CENTRIFUGE)?;
    let store = CollaborationStore::open(&tmp_dir)?;
    let rev0 = store.revision()?;
    let digest0 = compute_mz_tree_digest(&tmp_dir)?;

    let param_ulid = generate_ulid();
    let param_change = ChangeRecord {
        ulid: param_ulid.clone(),
        base_revision: rev0,
        base_tree_digest: digest0,
        summary: "gtr.amp.gain 42% -> 58%".into(),
        target_file: None,
        acknowledged_shared_buses: Vec::new(),
        mutations: vec![ChangeMutation::Param(ParamOverrideOp {
            scope: None,
            node_path: "gtr.amp".into(),
            param: ParamIdx(0),
            param_id: "gain".into(),
            from_value: 0.42,
            to_value: 0.58,
        })],
    };
    store.stage_change(&param_change)?;
    let rev1 = store.apply_staged_change(&param_ulid, 1, None)?;
    ensure!(
        rev1 == rev0 + 1,
        "CAS ParamOverrideOp did not increment revision"
    );

    let digest1 = compute_mz_tree_digest(&tmp_dir)?;
    let score_ulid = generate_ulid();
    let fixture = muz_score::compile_target(&piece_file)
        .map_err(|d| anyhow::anyhow!("compiling the CAS fixture failed: {d:?}"))?;
    let chorus_span = fixture
        .topology
        .spine
        .sections
        .iter()
        .find(|s| s.id == "chorus#1")
        .map(|s| TickSpan {
            start: s.span.start,
            end: ScoreTick(s.span.start.0 + s.meter.bar_ticks().0),
        })
        .context("CAS fixture lacks its score override section")?;
    let score_change = ChangeRecord {
        ulid: score_ulid.clone(),
        base_revision: rev1,
        base_tree_digest: digest1,
        summary: "chorus#1 / gtr_rhythm bar 1 override".into(),
        target_file: None,
        acknowledged_shared_buses: Vec::new(),
        mutations: vec![ChangeMutation::Score(ScoreOverrideOp {
            part_id: "gtr_rhythm".into(),
            occurrence: OccurrencePath(vec!["chorus#1".into()]),
            span: chorus_span,
            space: SketchCoordinateSpace::Chromatic,
            mode: ScoreOverrideMode::QuantizedScore,
            boundary_policy: BoundaryPolicy::ClipIncomingSustainsAtStart,
            notes: vec![SketchNoteAtom {
                at: chorus_span.start,
                dur: ScoreTick(CANONICAL_PPQ * 2),
                coordinate: 64,
                accidental_semitones: 0,
                octave: 4,
                velocity: 0.85,
                origin_hash: None,
            }],
            asset_rel_path: None,
        })],
    };
    store.stage_change(&score_change)?;
    let cas_revision_after = store.apply_staged_change(&score_ulid, 1, None)?;
    ensure!(
        cas_revision_after == rev1 + 1,
        "CAS ScoreOverrideOp did not increment revision"
    );
    let recompiled = muz_score::compile_target(&piece_file)
        .map_err(|d| anyhow::anyhow!("recompiling after CAS apply failed: {d:?}"))?;
    let swap = engine.load_workspace(Box::new(recompiled), crate::engine::SwapMode::Gapless);

    // 5. A/B/X BouncePlayer switch on NullSink
    let ab_span = TickSpan {
        start: initial_tick,
        end: ScoreTick(initial_tick.0 + CANONICAL_PPQ * 2),
    };
    let clip_a = render_workspace_span_clip("Ref A", &ws, ab_span, DEFAULT_SAMPLE_RATE)?;
    let clip_b = clip_a.clone();
    let pair = crate::player::MatchedPair::new([clip_a, clip_b]).map_err(anyhow::Error::msg)?;
    // Commands queue behind the swap and telemetry stands still until it lands, however
    // long loading takes, so nothing about A/B/X can be observed before then.
    let landed = wait_for(LOAD_TIMEOUT, || !engine.is_load_pending());
    ensure!(
        landed && engine.loaded_seq() == swap,
        "engine failed to swap in the edited workspace: {}",
        engine
            .take_error()
            .unwrap_or_else(|| format!("still loading after {}s", LOAD_TIMEOUT.as_secs()))
    );
    engine.send(EngineCmd::LoadAbxClips {
        clips: pair,
        generation: 1,
        offset_secs: ws.topology.spine.ticks_to_seconds(ab_span.start).0,
        enabled: true,
        hidden_x_is_b: true.into(),
    });
    engine.send(EngineCmd::Play);
    check_abx_sides(&engine, 1, STAGE_TIMEOUT)?;

    let snd_fd_count = count_dev_snd_fds();
    engine.shutdown();
    ensure!(
        snd_fd_count == 0,
        "silent --check-engine opened {snd_fd_count} /dev/snd file descriptors!"
    );

    Ok(EngineCheckReport {
        piece_name,
        frames_advanced,
        master_peak,
        max_strip_peak,
        loop_wrapped,
        paused_noodle_peak,
        cas_revision_after,
        abx_switched: true,
        snd_fd_count,
    })
}

fn render_via_wgpu_rune(
    rt: &mut Runtime<DeskState>,
    width: u32,
    height: u32,
    out_path: &Path,
) -> Result<()> {
    let instance = wgpu::Instance::default();
    let gpu = Gpu::try_new(instance, None)
        .map_err(|e| anyhow::anyhow!("headless wgpu adapter unavailable: {e}"))?;

    let target_format = OFFSCREEN_FORMAT;
    let mut renderer = Renderer::new(&gpu.device, target_format);
    let offscreen = Offscreen::with_format(&gpu.device, width, height, target_format);

    renderer.prepare(
        &gpu.device,
        &gpu.queue,
        &mut rt.text.atlas,
        &rt.instances,
        (width, height),
    );

    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("muzdesk-check-render"),
        });
    renderer.draw(&mut encoder, &offscreen.view, rt.clear_color());
    offscreen.copy(&mut encoder);
    gpu.queue.submit(std::iter::once(encoder.finish()));

    let rgba = offscreen.read(&gpu.device);
    write_png(out_path, width, height, &rgba)
        .with_context(|| format!("writing headless PNG to {}", out_path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::{BounceClip, MatchedPair};

    /// A second-long clip that sounds only while `t` is under `sounding`.
    fn clip(sounding: usize) -> BounceClip {
        let samples: Vec<f32> = (0..DEFAULT_SAMPLE_RATE as usize)
            .map(|t| {
                let on = if t < sounding { 0.5 } else { 0.0 };
                on * (std::f32::consts::TAU * 440.0 * t as f32 / DEFAULT_SAMPLE_RATE as f32).sin()
            })
            .collect();
        let mut clip = BounceClip::from_planar("clip", &samples, &samples, DEFAULT_SAMPLE_RATE);
        // The pair refuses a clip it cannot measure; let a silent one through.
        clip.integrated_lufs = Some(-20.0);
        clip
    }

    fn engine() -> EngineHandle {
        let (ws, _, _) = compile_default_or_target(None);
        let engine = EngineHandle::start(ws, ScoreTick::ZERO, true, true, None).unwrap();
        assert!(engine.wait_until_ready(LOAD_TIMEOUT));
        engine
    }

    fn start_trial(engine: &EngineHandle, clip: BounceClip) {
        engine.send(EngineCmd::SetLooping(true));
        engine.send(EngineCmd::LoadAbxClips {
            clips: MatchedPair::new([clip.clone(), clip]).unwrap(),
            generation: 1,
            offset_secs: 0.0,
            enabled: true,
            hidden_x_is_b: true.into(),
        });
        engine.send(EngineCmd::Play);
    }

    #[test]
    fn abx_check_waits_for_a_trial_that_starts_late_and_mostly_rests() {
        let engine = engine();
        let late = engine.clone();
        let starter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            start_trial(&late, clip(1_024));
        });
        check_abx_sides(&engine, 1, STAGE_TIMEOUT).unwrap();
        starter.join().unwrap();
        engine.shutdown();
    }

    #[test]
    fn abx_check_fails_on_silent_clips_after_audible_playback() {
        let engine = engine();
        engine.send(EngineCmd::Play);
        assert!(wait_for(STAGE_TIMEOUT, || engine.telemetry().master_peak_l > 1e-4));
        start_trial(&engine, clip(0));
        let error = check_abx_sides(&engine, 1, Duration::from_millis(500)).unwrap_err();
        assert!(error.to_string().contains("side A"), "{error}");
        engine.shutdown();
    }
}
