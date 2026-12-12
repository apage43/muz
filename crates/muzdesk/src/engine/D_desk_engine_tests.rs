//! Engine regression tests for the desk lane: output-ring fill target, de-zippered live
//! parameter moves, reported part-lowering failures and the engine side of the blind
//! A/B/X assignment. Silent sinks only.

use super::*;
use muz_score::PitchSpec;
use muz_types::{LIVE_PARAM_RAMP_SECONDS, ParamScale};

const TWO_PART_PIECE: &str = r#"piece desk_engine_probe
meter 4/4
tempo 120bpm
key C major
form main:4

part bass in main : Mono {
  score {
    | c2:w | g2:w | c2:w | g2:w |
  }
}

part pad in main : Poly {
  score {
    | c4:w | e4:w | g4:w | e4:w |
  }
}

track bass_trk = bass -> synth.studio() -> master @ -6.0dB
track pad_trk = pad -> synth.studio() -> master @ -6.0dB
"#;

fn probe_workspace() -> CompiledWorkspace {
    compile_source_str("desk_engine_probe.mz", TWO_PART_PIECE).expect("probe piece compiles")
}

/// The same piece with every `bass` tone rewritten to a chord degree. The piece declares
/// no harmony, so those tones cannot be resolved to a pitch and the part fails to lower.
fn workspace_with_unlowerable_bass() -> CompiledWorkspace {
    let mut ws = probe_workspace();
    for ev in &mut std::sync::Arc::make_mut(ws.parts.get_mut("bass").expect("bass part"))
        .score
        .events
    {
        let ScoreEvent::Voicing { tones, .. } = ev;
        for tone in tones {
            tone.pitch = PitchSpec::ChordDegree {
                degree: 0,
                octave: 2,
            };
        }
    }
    ws
}

// ---------------------------------------------------------------- L7: ring fill target

#[test]
fn D_desk_ring_target_is_one_callback_plus_slack_never_the_whole_ring() {
    assert_eq!(ring_target_fill_frames(256), 768);
    assert_eq!(ring_target_fill_frames(480), 1024);
    assert_eq!(ring_target_fill_frames(1024), 1536);
    assert_eq!(
        ring_target_fill_frames(0),
        RING_SLACK_FRAMES + ENGINE_BLOCK_FRAMES
    );
    // A callback larger than the ring cannot be covered; the target saturates at capacity.
    assert_eq!(ring_target_fill_frames(1 << 20), RING_CAPACITY_FRAMES);
    for callback in [64, 128, 256, 441, 480, 512, 1024, 2048] {
        let target = ring_target_fill_frames(callback);
        assert!(target >= callback + RING_SLACK_FRAMES, "{callback}");
        assert!(
            target < callback + RING_SLACK_FRAMES + ENGINE_BLOCK_FRAMES,
            "{callback}"
        );
        assert_eq!(target % ENGINE_BLOCK_FRAMES, 0);
    }
}

#[test]
fn D_desk_live_playback_keeps_the_output_queue_near_its_target() {
    // Real-time paced silent sink, so the producer is the one deciding how much is queued.
    let engine = EngineHandle::start(probe_workspace(), ScoreTick::ZERO, true, false, None)
        .expect("start silent engine");
    assert!(engine.wait_until_ready(Duration::from_secs(10)));
    let target = engine.output_queue_target_frames();
    assert_eq!(target, 1024, "480-frame silent sink callback plus slack");

    engine.send(EngineCmd::Play);
    let mut deepest = 0u64;
    let mut frames_seen = 0u64;
    let start = engine.telemetry().current_frame;
    let deadline = Instant::now() + Duration::from_millis(600);
    while Instant::now() < deadline {
        deepest = deepest.max(engine.output_queue_frames());
        frames_seen = engine.telemetry().current_frame.saturating_sub(start);
        std::thread::sleep(Duration::from_millis(2));
    }
    engine.shutdown();

    assert!(
        frames_seen > 4 * RING_CAPACITY_FRAMES as u64,
        "playback advanced ({frames_seen})"
    );
    assert!(deepest > 0);
    assert!(
        deepest < (target + ENGINE_BLOCK_FRAMES) as u64,
        "queue reached {deepest} frames; the producer must stop at its {target}-frame target, \
         not fill the {RING_CAPACITY_FRAMES}-frame ring"
    );
}

// ---------------------------------------------------------------- live parameter ramps

#[test]
fn D_desk_live_param_moves_glide_continuous_params_and_step_discrete_ones() {
    let ramp_frames = (LIVE_PARAM_RAMP_SECONDS * 48_000.0).round() as u32;
    for scale in [
        ParamScale::Linear { min: 0.0, max: 1.0 },
        ParamScale::LogHz {
            min_hz: 20.0,
            max_hz: 20_000.0,
        },
        ParamScale::Decibel {
            min_db: -60.0,
            max_db: 6.0,
        },
    ] {
        assert_eq!(
            live_param_gesture(Some(scale), ParamIdx(3), 0.5, 48_000),
            GestureKind::ParamLinearRamp {
                param: ParamIdx(3),
                target: 0.5,
                duration_frames: ramp_frames,
            }
        );
    }
    for scale in [
        Some(ParamScale::Stepped { steps: 4 }),
        Some(ParamScale::Boolean),
        None,
    ] {
        assert_eq!(
            live_param_gesture(scale, ParamIdx(3), 1.0, 48_000),
            GestureKind::ParamSet {
                param: ParamIdx(3),
                value: 1.0
            }
        );
    }

    // What that buys: a 24 dB fader-style drop on a gain stage carrying a steady signal.
    let largest_step = |kind: GestureKind| -> (f32, f32) {
        let mut kernel = GainKernel::new(NodeId(1), 1.0);
        kernel.reset(48_000);
        let input = [1.0_f32; ENGINE_BLOCK_FRAMES];
        let mut previous = 1.0_f32;
        let mut worst = 0.0_f32;
        for block in 0..8u64 {
            let mut out_l = [0.0_f32; ENGINE_BLOCK_FRAMES];
            let mut out_r = [0.0_f32; ENGINE_BLOCK_FRAMES];
            let events = [GestureEvent {
                sample_offset: 0,
                kind,
            }];
            let mut outputs = [&mut out_l[..], &mut out_r[..]];
            let _ = kernel.process(
                TransportSlice {
                    start_tick: ScoreTick::ZERO,
                    end_tick: ScoreTick::ZERO,
                    start_frame: block * ENGINE_BLOCK_FRAMES as u64,
                    frames: ENGINE_BLOCK_FRAMES as u32,
                },
                if block == 1 { &events } else { &[] },
                &mut AudioBlock {
                    inputs: &[&input, &input],
                    sidechain: &[],
                    outputs: &mut outputs,
                    frames: ENGINE_BLOCK_FRAMES,
                },
            );
            for &sample in &out_l {
                worst = worst.max((sample - previous).abs());
                previous = sample;
            }
        }
        (worst, previous)
    };
    let db = ParamScale::Decibel {
        min_db: -60.0,
        max_db: 6.0,
    };
    let (glide_step, glide_end) =
        largest_step(live_param_gesture(Some(db), ParamIdx(0), -24.0, 48_000));
    let (bare_step, bare_end) = largest_step(GestureKind::ParamSet {
        param: ParamIdx(0),
        value: -24.0,
    });
    let settled = 10.0_f32.powf(-24.0 / 20.0);
    assert!((glide_end - settled).abs() < 1e-3 && (bare_end - settled).abs() < 1e-3);
    assert!(
        bare_step > 0.9,
        "a bare step jumps the whole way in one sample ({bare_step})"
    );
    assert!(
        glide_step < 0.01,
        "the glide never moves more than 1% per sample ({glide_step})"
    );
}

// ---------------------------------------------------------------- part lowering failures

#[test]
fn D_desk_unlowerable_part_is_reported_by_offline_renders() {
    let ws = workspace_with_unlowerable_bass();

    let span = TickSpan {
        start: ScoreTick::ZERO,
        end: ScoreTick(CANONICAL_PPQ * 4),
    };
    let err = render_workspace_span_clip("probe", &ws, span, DEFAULT_SAMPLE_RATE)
        .expect_err("a render missing a whole part must not be handed back as the piece");
    assert!(
        matches!(
            err.downcast_ref::<RenderError>(),
            Some(RenderError::Perform { part, .. }) if part == "bass"
        ),
        "{err:#}"
    );
    assert_eq!(
        err.to_string(),
        "error[E0520]: performing part `bass` failed: no active chord at tick"
    );

    let cancel = AtomicBool::new(false);
    let progress = AtomicU8::new(0);
    assert!(
        render_piece_bounce_offline("probe", &ws, DEFAULT_SAMPLE_RATE, &cancel, &progress).is_err()
    );
    assert!(
        render_track_stem_offline(&ws, "pad_trk", DEFAULT_SAMPLE_RATE, &cancel, &progress).is_err()
    );
    assert!(measure_piece_cpu_offline(&ws, DEFAULT_SAMPLE_RATE).is_err());

    // The intact piece renders.
    assert!(
        render_workspace_span_clip("probe", &probe_workspace(), span, DEFAULT_SAMPLE_RATE).is_ok()
    );
}

#[test]
fn D_desk_unlowerable_part_raises_an_error_on_live_load() {
    let engine = EngineHandle::start(
        workspace_with_unlowerable_bass(),
        ScoreTick::ZERO,
        true,
        true,
        None,
    )
    .expect("start silent engine");
    assert!(engine.wait_until_ready(Duration::from_secs(10)));
    let error = engine.take_error();
    engine.shutdown();
    assert_eq!(
        error.as_deref(),
        Some("performing part `bass` failed: no active chord at tick; track `bass_trk` is silent")
    );
}

// External-automation resolution order is guarded where it now lives:
// muz-render's `external_automation_resolves_against_the_loaded_plugin_before_scheduling`.

// ---------------------------------------------------------------- A/B/X engine side

#[test]
fn D_desk_engine_plays_the_hidden_clip_it_is_told_for_x() {
    // Clip A sounds only on the left, clip B only on the right, so the meters say which
    // clip X is without the test depending on loudness matching.
    let rate = DEFAULT_SAMPLE_RATE;
    let tone: Vec<f32> = (0..rate as usize * 4)
        .map(|i| 0.3 * (i as f32 * 220.0 * std::f32::consts::TAU / rate as f32).sin())
        .collect();
    let silence = vec![0.0_f32; tone.len()];
    let clips = [
        BounceClip::from_planar("left", &tone, &silence, rate),
        BounceClip::from_planar("right", &silence, &tone, rate),
    ];

    let engine = EngineHandle::start(probe_workspace(), ScoreTick::ZERO, true, true, None)
        .expect("start silent engine");
    assert!(engine.wait_until_ready(Duration::from_secs(10)));
    engine.send(EngineCmd::SetLooping(true));
    engine.send(EngineCmd::LoadAbxClips {
        clips: MatchedPair::new(clips).unwrap(),
        generation: 1,
        offset_secs: 0.0,
        enabled: true,
        hidden_x_is_b: false.into(),
    });
    engine.send(EngineCmd::SwitchAbx(AbxSide::X));
    engine.send(EngineCmd::Play);

    let wait_for_side = |want_right: bool| -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let snap = engine.telemetry();
            let (heard, other) = if want_right {
                (snap.master_peak_r, snap.master_peak_l)
            } else {
                (snap.master_peak_l, snap.master_peak_r)
            };
            if heard > 0.02 && other < 0.002 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    };
    assert!(
        wait_for_side(false),
        "X plays clip A while the trial says so"
    );
    engine.send(EngineCmd::SetAbxHiddenX(true.into(), 2));
    assert!(wait_for_side(true), "a new trial can make X clip B");
    engine.send(EngineCmd::SetAbxHiddenX(false.into(), 3));
    assert!(wait_for_side(false), "and clip A again");
    engine.shutdown();
}

#[test]
fn D_desk_a_live_checkpoint_saves_only_when_the_ring_covers_it() {
    use live_chase::{RingRoom, SaveDecision, save_decision};
    let room = |queued| RingRoom {
        queued,
        base: 1024,
        capacity: RING_CAPACITY_FRAMES,
        sample_rate: DEFAULT_SAMPLE_RATE,
        guarded: true,
    };
    assert_eq!(
        save_decision(room(1024 + 480), 480, 0, 96_000),
        SaveDecision::Save
    );
    assert_eq!(
        save_decision(room(1024), 480, 0, 96_000),
        SaveDecision::Wait
    );
    // It waits for the producer to fill the ring deeper, but not forever.
    assert_eq!(
        save_decision(room(1024), 480, 96_001, 96_000),
        SaveDecision::Skip
    );
    // A save longer than a full ring can cover never runs.
    assert_eq!(
        save_decision(room(RING_CAPACITY_FRAMES), RING_CAPACITY_FRAMES, 0, 96_000),
        SaveDecision::Skip
    );
}

#[test]
fn D_desk_sink_credits_only_nonzero_output_under_the_current_trial() {
    let mut heard = 0;
    let mut emit = |generation: u64, side: AbxSide, samples, channels: usize| {
        let mut out = [0.0; 2];
        OutputFrame {
            samples,
            source: OutputSource::Trial(generation, side).tag(),
        }
        .write_to(&mut out[..channels], &mut heard);
        heard
    };
    assert_eq!(emit(1, AbxSide::A, [0.0; 2], 2), 0);
    assert_eq!(emit(1, AbxSide::A, [0.0, 0.25], 1), 0);
    assert_eq!(emit(1, AbxSide::A, [0.0, 0.25], 2), 9);
    assert_eq!(emit(1, AbxSide::X, [0.25; 2], 2), 13);
    assert_eq!(emit(2, AbxSide::B, [0.25; 2], 2), 18);
}

#[test]
fn D_desk_output_identity_survives_the_ring_without_granting_hearing_credit() {
    let mut heard = 0;
    for source in [
        OutputSource::Idle,
        OutputSource::Live(9, SeekMode::PreRoll),
        OutputSource::Live(10, SeekMode::Exact),
        OutputSource::Bounce(77),
        OutputSource::Crossfade,
    ] {
        let frame = OutputFrame {
            samples: [0.25; 2],
            source: source.tag(),
        };
        frame.write_to(&mut [0.0; 2], &mut heard);
        assert_eq!(OutputSource::decode(frame.source), source);
        assert_eq!(heard, 0);
    }
}
