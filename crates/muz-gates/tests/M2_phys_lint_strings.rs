//! Physical-modeling lint suite applied to the registered
//! `synth.string_instrument` (`AudioKernel`) across multi-gesture solo and
//! section phrases, low-register bass notes, and `48 kHz` vs `96 kHz` renders.
//!
//! Run with `--nocapture` to inspect per-phrase measurements:
//! `cargo test --release -p muz-gates --test M2_phys_lint_strings -- --nocapture`
#![allow(non_snake_case)]

use muz_gates::phys_lint::{
    ContinuityConfig, PhysLintThresholds, PhysLintVerdict, analyze_continuity, analyze_resonance,
    analyze_sweep_zipper, check_sample_rate_parity, to_interleaved,
};
use muz_gates::strings::{F0Search, estimate_f0, midi_hz};
use muz_kernels::{StringInstrumentKernel, builtin_device_specs, instantiate_kernel};
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::devices::param::synth_string_instrument as p;
use muz_types::{
    BowDirection, DefId, DeviceInstanceSpec, GestureEvent, GestureKind, NodeId, ParamIdx,
    ScoreTick, StringLaneTarget, StringMuteState, StringStroke, StringTechnique, TransportSlice,
    VoiceMode,
};

const SR_48K: u32 = 48_000;
const SR_96K: u32 = 96_000;
const BLOCK: usize = 256;

fn frame_at(seconds: f64, sr: u32) -> u32 {
    (seconds * f64::from(sr)).round() as u32
}

fn string_device(params: &[(usize, f32)]) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(1),
        path: p::TYPE_ID.into(),
        spec: builtin_device_specs()
            .into_iter()
            .find(|s| s.type_id == p::TYPE_ID)
            .expect("synth.string_instrument must be registered"),
        param_values: params
            .iter()
            .map(|&(idx, v)| (ParamIdx(idx as u16), v))
            .collect(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    }
}

fn render_kernel(
    params: &[(usize, f32)],
    sample_rate: u32,
    seconds: f64,
    mut events: Vec<GestureEvent>,
) -> Vec<[f32; 2]> {
    let spec = string_device(params);
    let mut kernel: Box<dyn AudioKernel> =
        instantiate_kernel(&spec, sample_rate).expect("instantiate synth.string_instrument");
    let frames = (seconds * f64::from(sample_rate)).round() as usize;
    let mut left = vec![0.0f32; frames];
    let mut right = vec![0.0f32; frames];
    let silence = vec![0.0f32; BLOCK];

    events.sort_by_key(|e| e.sample_offset);
    let mut next = 0usize;
    let mut start = 0usize;
    let mut block_events = Vec::new();
    while start < frames {
        let n = BLOCK.min(frames - start);
        block_events.clear();
        while next < events.len() && (events[next].sample_offset as usize) < start + n {
            let mut e = events[next];
            e.sample_offset -= start as u32;
            block_events.push(e);
            next += 1;
        }
        let _ = kernel.process(
            TransportSlice {
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
                start_frame: start as u64,
                frames: n as u32,
            },
            &block_events,
            &mut AudioBlock {
                inputs: &[&silence[..n], &silence[..n]],
                sidechain: &[],
                outputs: &mut [&mut left[start..start + n], &mut right[start..start + n]],
                frames: n,
            },
        );
        start += n;
    }

    to_interleaved(&left, &right)
}

fn note_on(at_s: f64, sr: u32, slot: u16, midi: f64, velocity: f32) -> GestureEvent {
    GestureEvent {
        sample_offset: frame_at(at_s, sr),
        kind: GestureKind::NoteOn {
            voice_slot: slot,
            voicing_id: DefId(1),
            tone_id: DefId(1 + u64::from(frame_at(at_s, sr))),
            pitch_midi: midi,
            velocity,
        },
    }
}

fn note_glide(
    at_s: f64,
    started: f64,
    sr: u32,
    slot: u16,
    target_midi: f64,
    glide_s: f64,
    velocity: f32,
) -> GestureEvent {
    GestureEvent {
        sample_offset: frame_at(at_s, sr),
        kind: GestureKind::NoteGlide {
            voice_slot: slot,
            voicing_id: DefId(1),
            tone_id: DefId(1 + u64::from(frame_at(at_s, sr))),
            predecessor_tone_id: DefId(1 + u64::from(frame_at(started, sr))),
            target_pitch_midi: target_midi,
            glide_frames: frame_at(glide_s, sr),
            velocity,
        },
    }
}

fn note_off(at_s: f64, started: f64, sr: u32, slot: u16) -> GestureEvent {
    GestureEvent {
        sample_offset: frame_at(at_s, sr),
        kind: GestureKind::NoteOff {
            voice_slot: slot,
            tone_id: DefId(1 + u64::from(frame_at(started, sr))),
            release_velocity: 0.5,
        },
    }
}

fn tech(at_s: f64, sr: u32, technique: StringTechnique) -> GestureEvent {
    GestureEvent {
        sample_offset: frame_at(at_s, sr),
        kind: GestureKind::StringTechniqueSet {
            tone_id: DefId(1 + u64::from(frame_at(at_s, sr))),
            technique,
        },
    }
}

fn lane_ramp(at_s: f64, sr: u32, param: usize, value: f32, dur_s: f64) -> GestureEvent {
    GestureEvent {
        sample_offset: frame_at(at_s, sr),
        kind: GestureKind::StringLaneRamp {
            target: StringLaneTarget::AllPlayers,
            param: ParamIdx(param as u16),
            value,
            duration_frames: frame_at(dur_s, sr),
        },
    }
}

/// 1. Multi-gesture Violin phrase: cantabile + portamento shift + tied `pp -> ff`
///    bow reversal + mute toggle.
#[test]
fn violin_multi_gesture_phrase_passes_phys_lint() {
    let sr = SR_48K;
    let params = [
        (p::FAMILY, 0.0), // Violin
        (p::TIER, 1.0),   // Standard
        (p::PLAYERS, 1.0),
        (p::DYNAMIC, 0.62),
        (p::VIBRATO_DEPTH, 22.0),
    ];

    let events = vec![
        // Cantabile opening on A4 (down bow, bow span 1).
        tech(
            0.0,
            sr,
            StringTechnique {
                stroke: Some(StringStroke::Legato),
                bow_dir: BowDirection::Down,
                bow_span_id: 1,
                ..StringTechnique::default()
            },
        ),
        note_on(0.0, sr, 0, 69.0, 0.65),
        // Expressive portamento shift A4 -> E5 over 180 ms (same bow span).
        tech(
            1.1,
            sr,
            StringTechnique {
                stroke: Some(StringStroke::Legato),
                bow_span_id: 1,
                ..StringTechnique::default()
            },
        ),
        note_glide(1.1, 0.0, sr, 0, 76.0, 0.18, 0.72),
        // Smooth dim to pp on D5 before the tied bow reversal.
        lane_ramp(2.0, sr, p::DYNAMIC, 0.24, 0.35),
        tech(
            2.1,
            sr,
            StringTechnique {
                stroke: Some(StringStroke::Legato),
                bow_span_id: 1,
                ..StringTechnique::default()
            },
        ),
        note_glide(2.1, 1.1, sr, 0, 74.0, 0.06, 0.24),
        // Tied pp -> ff bow reversal on D5 (new bow span + Up bow + ff surge).
        tech(
            2.8,
            sr,
            StringTechnique {
                stroke: Some(StringStroke::Legato),
                bow_dir: BowDirection::Up,
                bow_span_id: 2,
                ..StringTechnique::default()
            },
        ),
        lane_ramp(2.8, sr, p::DYNAMIC, 0.94, 0.20),
        note_glide(2.8, 2.1, sr, 0, 74.0, 0.0, 0.95),
        // Mute toggle On on a slurred C5, then Off on B4.
        tech(
            3.8,
            sr,
            StringTechnique {
                stroke: Some(StringStroke::Legato),
                bow_span_id: 2,
                mute: StringMuteState::On,
                ..StringTechnique::default()
            },
        ),
        lane_ramp(3.8, sr, p::DYNAMIC, 0.62, 0.15),
        note_glide(3.8, 2.8, sr, 0, 72.0, 0.05, 0.62),
        tech(
            4.7,
            sr,
            StringTechnique {
                stroke: Some(StringStroke::Legato),
                bow_span_id: 3,
                bow_dir: BowDirection::Down,
                mute: StringMuteState::Off,
                ..StringTechnique::default()
            },
        ),
        note_glide(4.7, 3.8, sr, 0, 71.0, 0.05, 0.65),
        note_off(5.5, 4.7, sr, 0),
    ];

    let stereo = render_kernel(&params, sr, 5.9, events);
    let continuity = analyze_continuity(&stereo, sr, &ContinuityConfig::default());
    let resonance = analyze_resonance(&stereo, sr);

    println!(
        "Violin multi-gesture: subsonic_pop={:.2} dB (@{:.2}s), click={:.2} (@{:.2}s), \
         max_5ms_step={:.2} dB (@{:.2}s), raucous={:.3} ({}/{}), \
         peak_to_median={:.2} dB, mid_side={:+.2} dB, low_coh={:.3}, hi_corr={:.3}",
        continuity.subsonic_pop_db,
        continuity.subsonic_pop_at_s,
        continuity.click_outlier_ratio,
        continuity.click_outlier_at_s,
        continuity.max_5ms_step_db,
        continuity.max_5ms_step_at_s,
        continuity.raucous_share,
        continuity.raucous_frames,
        continuity.active_frames,
        resonance.peak_to_median_db,
        resonance.mid_side_db,
        resonance.low_coherence,
        resonance.high_correlation,
    );

    let thresholds = PhysLintThresholds {
        // Violin A4–E5 has primary fundamentals above 440 Hz; skip strict sub-300 Hz floor.
        min_low_coherence: None,
        ..PhysLintThresholds::default()
    };
    let verdict = PhysLintVerdict::new(thresholds)
        .with_continuity(continuity)
        .with_resonance(resonance);
    let failed = verdict.failed_metrics("synth.string_instrument.violin_phrase");
    assert!(
        failed.is_empty(),
        "Violin multi-gesture phrase failed phys_lint: {failed:#?}\n\
         continuity={continuity:#?}\nresonance={resonance:#?}"
    );
}

/// 2. Viola `marcato@ff` + high `color` (`0.92`) phrase — asserts zero
///    unintended sustained raucous scrape.
#[test]
fn viola_marcato_ff_high_color_has_no_raucous_scrape() {
    let sr = SR_48K;
    let params = [
        (p::FAMILY, 1.0), // Viola
        (p::TIER, 1.0),
        (p::PLAYERS, 1.0),
        (p::DYNAMIC, 0.94),
        (p::COLOR, 0.92),
        (p::VIBRATO_DEPTH, 18.0),
    ];

    let notes = [55.0, 57.0, 60.0, 62.0, 64.0, 62.0]; // G3..E4..D4
    let mut events = Vec::new();
    let mut exclude_windows = Vec::new();
    for (idx, &midi) in notes.iter().enumerate() {
        let t = idx as f64 * 0.65;
        // Exclude deliberate marcato bow-strike onset and abrupt bow-lift release edges.
        exclude_windows.push((t, t + 0.08));
        exclude_windows.push((t + 0.56, t + 0.65));
        events.push(tech(
            t,
            sr,
            StringTechnique {
                stroke: Some(StringStroke::Marcato),
                bow_dir: if idx % 2 == 0 {
                    BowDirection::Down
                } else {
                    BowDirection::Up
                },
                bow_span_id: (idx + 1) as u32,
                ..StringTechnique::default()
            },
        ));
        events.push(note_on(t, sr, 0, midi, 0.96));
        events.push(note_off(t + 0.56, t, sr, 0));
    }

    let stereo = render_kernel(&params, sr, notes.len() as f64 * 0.65 + 0.4, events);
    let cfg = ContinuityConfig {
        exclude_windows_s: exclude_windows,
        ..ContinuityConfig::default()
    };
    let continuity = analyze_continuity(&stereo, sr, &cfg);
    let resonance = analyze_resonance(&stereo, sr);

    println!(
        "Viola marcato@ff color=0.92: subsonic_pop={:.2} dB, click={:.2}, \
         max_5ms_step={:.2} dB, raucous={:.3} ({}/{}), peak_to_median={:.2} dB, mid_side={:+.2} dB",
        continuity.subsonic_pop_db,
        continuity.click_outlier_ratio,
        continuity.max_5ms_step_db,
        continuity.raucous_share,
        continuity.raucous_frames,
        continuity.active_frames,
        resonance.peak_to_median_db,
        resonance.mid_side_db,
    );

    assert_eq!(
        continuity.raucous_frames, 0,
        "Viola marcato@ff + high color must have zero sustained raucous scrape: {continuity:#?}"
    );
    let verdict = PhysLintVerdict::new(PhysLintThresholds::default())
        .with_continuity(continuity)
        .with_resonance(resonance);
    let failed = verdict.failed_metrics("synth.string_instrument.viola_marcato_ff");
    assert!(
        failed.is_empty(),
        "Viola marcato@ff high color failed phys_lint: {failed:#?}\n\
         continuity={continuity:#?}\nresonance={resonance:#?}"
    );
}

/// 3. Cello & Contrabass (`C1/D1/E1/D2`) low-register phrases — asserts clean
///    pitch lock and continuity.
#[test]
fn cello_and_contrabass_low_register_pitch_lock_and_continuity() {
    let sr = SR_48K;

    // Cello low register: C2 (36), D2 (38), G2 (43), D3 (50).
    let cello_notes = [36.0, 38.0, 43.0, 50.0];
    let mut cello_events = vec![
        tech(
            0.0,
            sr,
            StringTechnique {
                stroke: Some(StringStroke::Legato),
                bow_span_id: 1,
                ..StringTechnique::default()
            },
        ),
        note_on(0.0, sr, 0, cello_notes[0], 0.72),
    ];
    for (idx, &midi) in cello_notes.iter().enumerate().skip(1) {
        let t = idx as f64 * 0.9;
        cello_events.push(tech(
            t,
            sr,
            StringTechnique {
                stroke: Some(StringStroke::Legato),
                bow_span_id: (idx + 1) as u32,
                ..StringTechnique::default()
            },
        ));
        cello_events.push(note_glide(
            t,
            (idx - 1) as f64 * 0.9,
            sr,
            0,
            midi,
            0.04,
            0.72,
        ));
    }
    cello_events.push(note_off(
        cello_notes.len() as f64 * 0.9,
        (cello_notes.len() - 1) as f64 * 0.9,
        sr,
        0,
    ));

    let cello_stereo = render_kernel(
        &[
            (p::FAMILY, 2.0), // Cello
            (p::TIER, 1.0),
            (p::PLAYERS, 1.0),
            (p::VIBRATO_DEPTH, 12.0),
        ],
        sr,
        cello_notes.len() as f64 * 0.9 + 0.4,
        cello_events,
    );
    let cello_cont = analyze_continuity(&cello_stereo, sr, &ContinuityConfig::default());
    let cello_res = analyze_resonance(&cello_stereo, sr);
    println!(
        "Cello low register: subsonic_pop={:.2} dB (@{:.2}s), click={:.2}, step={:.2} dB, raucous={:.3}, \
         peak_to_med={:.2} dB, mid_side={:+.2} dB, low_coh={:.3}",
        cello_cont.subsonic_pop_db,
        cello_cont.subsonic_pop_at_s,
        cello_cont.click_outlier_ratio,
        cello_cont.max_5ms_step_db,
        cello_cont.raucous_share,
        cello_res.peak_to_median_db,
        cello_res.mid_side_db,
        cello_res.low_coherence,
    );
    let cello_verdict = PhysLintVerdict::new(PhysLintThresholds::default())
        .with_continuity(cello_cont)
        .with_resonance(cello_res);
    let cello_failed = cello_verdict.failed_metrics("cello_low");

    // Contrabass extended low register: C1 (24), D1 (26), E1 (28), D2 (38).
    let bass_notes = [24.0, 26.0, 28.0, 38.0];
    let note_dur = 1.4;
    let mut bass_events = vec![
        tech(
            0.0,
            sr,
            StringTechnique {
                stroke: Some(StringStroke::Legato),
                bow_span_id: 1,
                ..StringTechnique::default()
            },
        ),
        note_on(0.0, sr, 0, bass_notes[0], 0.72),
    ];
    for (idx, &midi) in bass_notes.iter().enumerate().skip(1) {
        let t = idx as f64 * note_dur;
        bass_events.push(tech(
            t,
            sr,
            StringTechnique {
                stroke: Some(StringStroke::Legato),
                bow_span_id: (idx + 1) as u32,
                ..StringTechnique::default()
            },
        ));
        bass_events.push(note_glide(
            t,
            (idx - 1) as f64 * note_dur,
            sr,
            0,
            midi,
            0.05,
            0.72,
        ));
    }
    bass_events.push(note_off(
        bass_notes.len() as f64 * note_dur,
        (bass_notes.len() - 1) as f64 * note_dur,
        sr,
        0,
    ));

    let bass_stereo = render_kernel(
        &[
            (p::FAMILY, 3.0), // Contrabass
            (p::TIER, 1.0),
            (p::PLAYERS, 1.0),
            (p::VIBRATO_DEPTH, 0.0), // Clean pitch-lock verification
        ],
        sr,
        bass_notes.len() as f64 * note_dur + 0.4,
        bass_events,
    );

    // Verify clean pitch lock on each sustained Contrabass note (C1/D1/E1/D2).
    let bass_mono: Vec<f32> = bass_stereo.iter().map(|&[l, r]| 0.5 * (l + r)).collect();
    let search = F0Search {
        min_hz: 28.0,
        max_hz: 200.0,
    };
    for (idx, &midi) in bass_notes.iter().enumerate() {
        let lo = frame_at(idx as f64 * note_dur + 0.65, sr) as usize;
        let hi = frame_at(idx as f64 * note_dur + 1.25, sr) as usize;
        let est = estimate_f0(&bass_mono[lo..hi], sr, search);
        let expected = midi_hz(midi);
        let err_cents = 1200.0 * (est.hz / expected).log2();
        println!(
            "Contrabass MIDI {midi:.0} ({expected:.2} Hz): est={:.2} Hz ({:+.1} c), clarity={:.3}",
            est.hz, err_cents, est.clarity
        );
        assert!(
            est.hz.is_finite() && err_cents.abs() < 20.0,
            "Contrabass MIDI {midi} pitch lock failed: est={:.2} Hz vs expected {expected:.2} Hz ({err_cents:+.1} c)",
            est.hz
        );
        assert!(
            est.clarity >= 0.85,
            "Contrabass MIDI {midi} low clarity: {:.3}",
            est.clarity
        );
    }

    // Use a 20 Hz subsonic cutoff for Contrabass so genuine C1 (32.7 Hz) fundamental
    // stays well above the subsonic pop detector.
    let bass_cfg = ContinuityConfig {
        subsonic_cutoff_hz: 20.0,
        ..ContinuityConfig::default()
    };
    let bass_cont = analyze_continuity(&bass_stereo, sr, &bass_cfg);
    let bass_res = analyze_resonance(&bass_stereo, sr);
    println!(
        "Contrabass C1/D1/E1/D2: subsonic_pop={:.2} dB (@{:.2}s), click={:.2}, step={:.2} dB, \
         raucous={:.3}, peak_to_med={:.2} dB, mid_side={:+.2} dB, low_coh={:.3}",
        bass_cont.subsonic_pop_db,
        bass_cont.subsonic_pop_at_s,
        bass_cont.click_outlier_ratio,
        bass_cont.max_5ms_step_db,
        bass_cont.raucous_share,
        bass_res.peak_to_median_db,
        bass_res.mid_side_db,
        bass_res.low_coherence,
    );
    let bass_verdict = PhysLintVerdict::new(PhysLintThresholds::default())
        .with_continuity(bass_cont)
        .with_resonance(bass_res);
    assert!(
        cello_failed.is_empty(),
        "Cello low-register failed: {cello_failed:#?}"
    );
    assert!(
        bass_verdict.passed(),
        "Contrabass low-register failed: {:#?}",
        bass_verdict.failed_metrics("contrabass_low")
    );
}

/// 4. `48 kHz` vs `96 kHz` sample-rate parity check on Cello & Violin, plus
///    slow-modulation sweep zipper check.
#[test]
fn sample_rate_parity_48k_vs_96k_on_cello_and_violin() {
    for (name, family, midi) in [("Cello D3", 2.0, 50.0), ("Violin A4", 0.0, 69.0)] {
        let params = [
            (p::FAMILY, family),
            (p::TIER, 1.0),
            (p::PLAYERS, 1.0),
            (p::DYNAMIC, 0.70),
            (p::VIBRATO_DEPTH, 16.0),
        ];
        let make_events = |sr: u32| {
            vec![
                tech(
                    0.0,
                    sr,
                    StringTechnique {
                        stroke: Some(StringStroke::Legato),
                        bow_span_id: 1,
                        ..StringTechnique::default()
                    },
                ),
                note_on(0.0, sr, 0, midi, 0.75),
                note_off(1.6, 0.0, sr, 0),
            ]
        };

        let r48 = render_kernel(&params, SR_48K, 1.8, make_events(SR_48K));
        let r96 = render_kernel(&params, SR_96K, 1.8, make_events(SR_96K));
        let parity = check_sample_rate_parity(&r48, &r96);

        println!(
            "{name} 48k vs 96k: f0={:.2} vs {:.2} Hz ({:+.2} c), \
             centroid={:.1} vs {:.1} Hz ({:.1}%, diff {:.2}%), \
             dom_peak={:.1} vs {:.1} Hz (shift {:.2}%)",
            parity.f0_48k_hz,
            parity.f0_96k_hz,
            parity.pitch_diff_cents,
            parity.centroid_48k_hz,
            parity.centroid_96k_hz,
            parity.centroid_ratio_pct,
            parity.centroid_diff_pct,
            parity.dominant_peak_48k_hz,
            parity.dominant_peak_96k_hz,
            parity.resonance_peak_shift_pct,
        );

        let verdict =
            PhysLintVerdict::new(PhysLintThresholds::default()).with_sample_rate_parity(parity);
        let failed = verdict.failed_metrics(name);
        assert!(
            failed.is_empty(),
            "{name} failed 48k vs 96k parity: {failed:#?}\nparity={parity:#?}"
        );
    }

    // Slow contact-point sweep on Violin A4 (noise-free bow + damped free
    // strings, matching `ProbeGesture::NoiseFree` so broadband rosin noise does
    // not mask `-55 dBc` deterministic control-rate staircase sidebands).
    let mut defaults: Vec<f32> = builtin_device_specs()
        .into_iter()
        .find(|s| s.type_id == p::TYPE_ID)
        .expect("synth.string_instrument spec")
        .params
        .into_iter()
        .map(|param| param.default_value)
        .collect();
    defaults[p::FAMILY] = 0.0;
    defaults[p::TIER] = 1.0;
    defaults[p::PLAYERS] = 1.0;
    defaults[p::CONTACT] = 0.35;
    defaults[p::ROSIN] = 0.0; // Disables rosin micro-roughness + humanize for deterministic spur check
    defaults[p::VIBRATO_DEPTH] = 0.0;
    let mut kernel = StringInstrumentKernel::with_params(NodeId(1), SR_48K, &defaults);
    {
        let player = kernel.section().player(0);
        let (sounding, _) = player.fingering(69.0, None);
        for s in 0..player.string_count() {
            player.damp_string(s, s != sounding);
        }
    }
    let sweep_events = [
        tech(
            0.0,
            SR_48K,
            StringTechnique {
                stroke: Some(StringStroke::Legato),
                bow_span_id: 1,
                ..StringTechnique::default()
            },
        ),
        note_on(0.0, SR_48K, 0, 69.0, 0.72),
        lane_ramp(0.45, SR_48K, p::CONTACT, 0.70, 1.1),
        note_off(1.7, 0.0, SR_48K, 0),
    ];
    let frames = (1.8 * f64::from(SR_48K)).round() as usize;
    let (mut l_buf, mut r_buf) = (vec![0.0f32; frames], vec![0.0f32; frames]);
    let silence = vec![0.0f32; BLOCK];
    let mut next = 0usize;
    let mut start = 0usize;
    let mut block_events = Vec::new();
    while start < frames {
        let n = BLOCK.min(frames - start);
        block_events.clear();
        while next < sweep_events.len() && (sweep_events[next].sample_offset as usize) < start + n {
            let mut e = sweep_events[next];
            e.sample_offset -= start as u32;
            block_events.push(e);
            next += 1;
        }
        let _ = kernel.process(
            TransportSlice {
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
                start_frame: start as u64,
                frames: n as u32,
            },
            &block_events,
            &mut AudioBlock {
                inputs: &[&silence[..n], &silence[..n]],
                sidechain: &[],
                outputs: &mut [&mut l_buf[start..start + n], &mut r_buf[start..start + n]],
                frames: n,
            },
        );
        start += n;
    }
    let steady_start = frame_at(0.45, SR_48K) as usize;
    let steady_end = frame_at(1.55, SR_48K) as usize;
    let sweep_mono: Vec<f32> = l_buf[steady_start..steady_end]
        .iter()
        .zip(&r_buf[steady_start..steady_end])
        .map(|(&l, &r)| 0.5 * (l + r))
        .collect();
    let zipper = analyze_sweep_zipper(&sweep_mono, SR_48K, midi_hz(69.0));
    println!(
        "Violin A4 contact sweep zipper (noise-free): worst_sideband={:.2} dBc @ {:.1} Hz, floor={:.2} dBc",
        zipper.worst_sideband_dbc, zipper.worst_sideband_hz, zipper.inharmonic_floor_dbc
    );
    assert!(
        zipper.worst_sideband_dbc <= -55.0,
        "Violin contact sweep has zipper sideband {:.2} dBc @ {:.1} Hz",
        zipper.worst_sideband_dbc,
        zipper.worst_sideband_hz
    );
}

/// 5. 1-player vs 8-player section comb-spike decorrelation check: verifies
///    section `peak_to_median_db <= solo` (no coherent comb-filter spiking).
#[test]
fn eight_player_section_decorrelates_below_solo_prominence() {
    let sr = SR_48K;
    let make_events = || {
        vec![
            tech(
                0.0,
                sr,
                StringTechnique {
                    stroke: Some(StringStroke::Legato),
                    bow_span_id: 1,
                    ..StringTechnique::default()
                },
            ),
            note_on(0.0, sr, 0, 69.0, 0.72),
            note_glide(1.0, 0.0, sr, 0, 72.0, 0.08, 0.72),
            note_glide(2.0, 1.0, sr, 0, 74.0, 0.08, 0.72),
            note_off(2.9, 2.0, sr, 0),
        ]
    };

    let solo = render_kernel(
        &[
            (p::FAMILY, 0.0), // Violin
            (p::TIER, 1.0),
            (p::PLAYERS, 1.0),
            (p::VIBRATO_DEPTH, 22.0),
        ],
        sr,
        3.1,
        make_events(),
    );
    let section = render_kernel(
        &[
            (p::FAMILY, 0.0), // Violin
            (p::TIER, 1.0),
            (p::PLAYERS, 8.0),
            (p::VIBRATO_DEPTH, 22.0),
            (p::ENSEMBLE_SPREAD, 0.6),
            (p::ENSEMBLE_DETUNE, 8.0),
            (p::ENSEMBLE_TIMING_MS, 14.0),
        ],
        sr,
        3.1,
        make_events(),
    );

    let solo_res = analyze_resonance(&solo, sr);
    let section_res = analyze_resonance(&section, sr);
    println!(
        "1-player vs 8-player Violin: solo peak_to_median={:.2} dB (M/S {:+.2} dB), \
         8-player peak_to_median={:.2} dB (M/S {:+.2} dB)",
        solo_res.peak_to_median_db,
        solo_res.mid_side_db,
        section_res.peak_to_median_db,
        section_res.mid_side_db,
    );

    assert!(
        section_res.peak_to_median_db <= solo_res.peak_to_median_db,
        "8-player section must decorrelate (peak_to_median {:.2} dB > solo {:.2} dB)",
        section_res.peak_to_median_db,
        solo_res.peak_to_median_db
    );
}
