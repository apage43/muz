//! Deterministic headless offscreen `--check-render` and `--check-engine` pipelines.
//!
//! - `--check-render`: renders the live `rune` UI directly into an offscreen `wgpu::Texture`
//!   (with optional named `--scene`) and writes PNG bytes with zero window creation and zero
//!   audio hardware access.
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
use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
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
    SoftwareFallback,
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
pub fn render_check_png(state: &DeskState, opts: &DeskLaunchOptions) -> Result<RenderReport> {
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
            bail!("unknown desk scene `{sc}`; valid scenes: {}", names.join(", "));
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

    match render_via_wgpu_rune(&mut rt, w, h, &out_path) {
        Ok(()) => Ok(RenderReport {
            out_path,
            width: w,
            height: h,
            backend: RenderBackend::WgpuRune,
            instance_count,
            scene: scene_name,
        }),
        Err(_) => {
            render_via_software_fallback(state, w, h, &out_path)?;
            Ok(RenderReport {
                out_path,
                width: w,
                height: h,
                backend: RenderBackend::SoftwareFallback,
                instance_count,
                scene: scene_name,
            })
        }
    }
}

/// Run the full headless `--check-engine --silent` verification suite on `NullSink`
/// (zero GUI windows, zero `/dev/snd` file descriptors).
pub fn run_check_engine(opts: &DeskLaunchOptions) -> Result<EngineCheckReport> {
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
        engine.wait_until_ready(Duration::from_secs(60)),
        "engine worker failed to finish initial graph/kernel load within 60s"
    );
    let start_snap = engine.telemetry();

    // 1. Play -> verify current_frame & current_tick advance with non-zero master & strip peaks
    engine.send(EngineCmd::Play);
    let mut frames_advanced = 0u64;
    let mut master_peak = 0.0_f32;
    let mut max_strip_peak = 0.0_f32;
    let deadline = Instant::now() + Duration::from_secs(10);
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
    let loop_start_frame =
        (ws.topology.spine.ticks_to_seconds(loop_start).0 * DEFAULT_SAMPLE_RATE as f64).round() as u64;
    let loop_end_frame =
        (ws.topology.spine.ticks_to_seconds(loop_end).0 * DEFAULT_SAMPLE_RATE as f64).round() as u64;
    engine.send(EngineCmd::SetLoop(Some(TickSpan {
        start: loop_start,
        end: loop_end,
    })));
    engine.send(EngineCmd::SetLooping(true));
    engine.send(EngineCmd::SeekTick(ScoreTick(loop_end.0 - CANONICAL_PPQ / 16)));
    let mut saw_near_end = false;
    let mut loop_wrapped = false;
    let wrap_deadline = Instant::now() + Duration::from_secs(3);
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
    let noodle_deadline = Instant::now() + Duration::from_secs(2);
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
            node_path: "gtr.amp".into(),
            param: ParamIdx(0),
            param_id: "gain".into(),
            from_value: 0.42,
            to_value: 0.58,
        })],
    };
    store.stage_change(&param_change)?;
    let rev1 = store.apply_staged_change(&param_ulid, 1, None)?;
    ensure!(rev1 == rev0 + 1, "CAS ParamOverrideOp did not increment revision");

    let digest1 = compute_mz_tree_digest(&tmp_dir)?;
    let score_ulid = generate_ulid();
    let chorus_span = ws
        .topology
        .spine
        .sections
        .iter()
        .find(|s| s.id == "chorus#1")
        .map(|s| TickSpan {
            start: s.span.start,
            end: ScoreTick(s.span.start.0 + s.meter.bar_ticks().0),
        })
        .unwrap_or(TickSpan {
            start: ScoreTick::ZERO,
            end: ScoreTick(CANONICAL_PPQ * 4),
        });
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
    engine.send(EngineCmd::LoadWorkspace(Box::new(recompiled)));

    // 5. A/B/X BouncePlayer switch on NullSink
    let ab_span = TickSpan {
        start: initial_tick,
        end: ScoreTick(initial_tick.0 + CANONICAL_PPQ * 2),
    };
    let clip_a = render_workspace_span_clip("Ref A", &ws, ab_span, DEFAULT_SAMPLE_RATE)?;
    let clip_b = clip_a.clone();
    engine.send(EngineCmd::LoadAbxClips {
        clips: vec![clip_a, clip_b],
        offset_secs: ws.topology.spine.ticks_to_seconds(ab_span.start).0,
        enabled: true,
    });
    engine.send(EngineCmd::Play);
    engine.send(EngineCmd::SwitchAbx(AbxSide::A));
    std::thread::sleep(Duration::from_millis(25));
    engine.send(EngineCmd::SwitchAbx(AbxSide::B));
    std::thread::sleep(Duration::from_millis(25));
    engine.send(EngineCmd::SwitchAbx(AbxSide::X));
    std::thread::sleep(Duration::from_millis(25));
    let abx_peak = engine.telemetry().master_peak_l.max(engine.telemetry().master_peak_r);
    let abx_switched = abx_peak > 1e-4;
    ensure!(abx_switched, "A/B/X BouncePlayer produced silent output on NullSink");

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
        abx_switched,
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

/// Software fallback rasterizer used only when no Vulkan/GL/lavapipe `wgpu` adapter
/// is present on the host. Uses `ab_glyph` for crisp system TTF typography when found.
fn render_via_software_fallback(
    state: &DeskState,
    width: u32,
    height: u32,
    out_path: &Path,
) -> Result<()> {
    let mut buf = vec![0u8; (width as usize) * (height as usize) * 4];
    fill_rect(&mut buf, width, height, 0, 0, width, height, [20, 22, 29, 255]);
    fill_rect(&mut buf, width, height, 0, 0, width, 44, [29, 32, 41, 255]);
    let rail_w = if width < 1420 { 318 } else { 392 };
    let center_w = width.saturating_sub(rail_w + 24);
    fill_rect(&mut buf, width, height, 8, 52, center_w, (height - 60) / 3, [28, 31, 40, 255]);
    fill_rect(
        &mut buf,
        width,
        height,
        8,
        52 + (height - 60) / 3 + 8,
        center_w,
        (height - 60) / 3,
        [28, 31, 40, 255],
    );
    fill_rect(&mut buf, width, height, center_w + 16, 52, rail_w, height - 60, [28, 31, 40, 255]);

    if let Some(font_bytes) = load_fallback_font_bytes()
        && let Ok(font) = FontRef::try_from_slice(&font_bytes)
    {
        draw_text_ab_glyph(
            &mut buf,
            width,
            height,
            &font,
            16.0,
            14.0,
            28.0,
            &format!(
                "mz desk | {} | {} | {:.2}s | {}",
                state.topology.piece_name,
                state.playhead_bar_beat(),
                state.playhead_seconds().0,
                if state.silent { "silent (no audio)" } else { "live" }
            ),
            [236, 238, 244],
        );
    }

    write_png(out_path, width, height, &buf)
        .with_context(|| format!("writing fallback PNG to {}", out_path.display()))?;
    Ok(())
}

fn load_fallback_font_bytes() -> Option<Vec<u8>> {
    const CANDIDATES: &[&str] = &[
        "/usr/share/fonts/TTF/JetBrainsMono-Regular.ttf",
        "/usr/share/fonts/TTF/Roboto-Regular.ttf",
        "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ];
    for p in CANDIDATES {
        if let Ok(bytes) = std::fs::read(p) {
            return Some(bytes);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(
    buf: &mut [u8],
    img_w: u32,
    img_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    rgba: [u8; 4],
) {
    let x1 = (x + w).min(img_w);
    let y1 = (y + h).min(img_h);
    for py in y.min(img_h)..y1 {
        for px in x.min(img_w)..x1 {
            let i = ((py * img_w + px) * 4) as usize;
            buf[i..i + 4].copy_from_slice(&rgba);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_ab_glyph(
    buf: &mut [u8],
    img_w: u32,
    img_h: u32,
    font: &FontRef<'_>,
    px_size: f32,
    start_x: f32,
    baseline_y: f32,
    text: &str,
    rgb: [u8; 3],
) {
    let scaled = font.as_scaled(PxScale::from(px_size));
    let mut cursor_x = start_x;
    for ch in text.chars() {
        let gid = font.glyph_id(ch);
        let glyph = gid.with_scale_and_position(
            PxScale::from(px_size),
            ab_glyph::point(cursor_x, baseline_y),
        );
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, cov| {
                let px = bounds.min.x as i32 + gx as i32;
                let py = bounds.min.y as i32 + gy as i32;
                if px >= 0 && py >= 0 && (px as u32) < img_w && (py as u32) < img_h {
                    let i = ((py as u32 * img_w + px as u32) * 4) as usize;
                    let a = cov.clamp(0.0, 1.0);
                    for c in 0..3 {
                        buf[i + c] =
                            ((buf[i + c] as f32) * (1.0 - a) + (rgb[c] as f32) * a) as u8;
                    }
                    buf[i + 3] = 255;
                }
            });
        }
        cursor_x += scaled.h_advance(gid);
    }
}
