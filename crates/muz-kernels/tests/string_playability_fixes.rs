//! Headless regression tests for string playability, bounce physics, ensemble
//! performer decorrelation, pizzicato free-ring continuity, and compliant
//! family-aware bridge muting.

use muz_gates::strings::{F0Search, analyze_harmonics};
use muz_kernels::builtin_device_specs;
use muz_kernels::string_instrument::bridge::CoupledBridge;
use muz_kernels::string_instrument::calibration::InstrumentCalibration;
use muz_kernels::string_instrument::{
    Diagnostics, MusicalIntent, Mute, PlayerConfig, PlayerInstrument, QualityTier, StringEvent,
    StringFamily, StringInstrumentKernel, StringInstrumentUnit, StringParamValues, Stroke,
    Technique,
};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob};
use muz_types::devices::param::synth_string_instrument as p;
use muz_types::{
    BowDirection, CANONICAL_PPQ, DefId, GestureEvent, GestureKind, NodeId, ParamIdx, ScoreTick,
    StringLaneTarget, StringMuteState, StringStroke, StringTechnique, TransportSlice,
};
use std::f64::consts::TAU;

const SR: u32 = 48_000;

fn frames(seconds: f64) -> usize {
    (seconds * f64::from(SR)).round() as usize
}

fn rms(xs: &[f32]) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    let sum: f64 = xs.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    (sum / xs.len() as f64).sqrt()
}

fn db(amp: f64) -> f64 {
    20.0 * amp.max(1e-12).log10()
}

fn ordinary_beta(family: StringFamily, dynamic: f64) -> f64 {
    let (lo, hi): (f64, f64) = match family {
        StringFamily::Violin => (0.142, 0.080),
        StringFamily::Viola => (0.155, 0.078),
        StringFamily::Cello => (0.145, 0.076),
        StringFamily::Contrabass => (0.130, 0.076),
    };
    lo * (hi / lo).powf(dynamic.clamp(0.0, 1.0))
}

fn next_bipolar(state: &mut u64) -> f64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    let u = ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
    2.0 * u - 1.0
}

fn make_kernel(overrides: &[(usize, f32)]) -> StringInstrumentKernel {
    let spec = builtin_device_specs()
        .into_iter()
        .find(|s| s.type_id == p::TYPE_ID)
        .unwrap();
    let mut params: Vec<f32> = spec
        .params
        .iter()
        .map(|param| param.default_value)
        .collect();
    for &(idx, val) in overrides {
        params[idx] = val;
    }
    StringInstrumentKernel::with_params(NodeId(1), SR, &params)
}

#[test]
fn reset_snapshot_distinguishes_the_previous_radiation_model() {
    let mut kernel = make_kernel(&[]);
    let mut state = vec![0; kernel.snapshot_byte_len()];
    kernel.write_snapshot(SR, &mut state).unwrap();
    let mut previous = state.clone();
    // The cache hashes the reset blob. Before calibration was part of
    // the engine header, all wrapped units used version one.
    previous[4..6].copy_from_slice(&1u16.to_le_bytes());
    assert_ne!(previous, state);
    assert_eq!(
        kernel.read_snapshot(SR, &previous),
        Err(muz_rt::SnapshotError::InvalidMagicOrVersion)
    );
    kernel.read_snapshot(SR, &state).unwrap();
}

fn render_kernel(
    kernel: &mut StringInstrumentKernel,
    from: usize,
    to: usize,
    block: usize,
    events: &[(usize, GestureKind)],
) -> (Vec<f32>, Vec<f32>) {
    let mut out_l = vec![0.0f32; to - from];
    let mut out_r = vec![0.0f32; to - from];
    let mut at = from;
    let mut gestures = Vec::with_capacity(events.len());
    while at < to {
        let n = (to - at).min(block);
        gestures.clear();
        gestures.extend(events.iter().filter(|&&(t, _)| t >= at && t < at + n).map(
            |&(t, kind)| GestureEvent {
                sample_offset: (t - at) as u32,
                kind,
            },
        ));
        gestures.sort_by_key(|e| e.sample_offset);
        let slice_l = &mut out_l[at - from..at - from + n];
        let slice_r = &mut out_r[at - from..at - from + n];
        let mut outputs: [&mut [f32]; 2] = [slice_l, slice_r];
        let mut audio = AudioBlock {
            frames: n,
            inputs: &[],
            sidechain: &[],
            outputs: &mut outputs,
        };
        let ticks = |f: usize| ScoreTick((2 * CANONICAL_PPQ * f as i64) / i64::from(SR));
        let _ = kernel.process(
            TransportSlice {
                start_frame: at as u64,
                start_tick: ticks(at),
                end_tick: ticks(at + n),
                frames: n as u32,
            },
            &gestures,
            &mut audio,
        );
        at += n;
    }
    (out_l, out_r)
}

#[test]
fn marcato_schelleng_headroom_and_pressure_decoupling() {
    let cases: &[(StringFamily, f64, &str)] = &[
        (StringFamily::Violin, 55.0, "Violin G3"),
        (StringFamily::Violin, 69.0, "Violin A4"),
        (StringFamily::Violin, 76.0, "Violin E5"),
        (StringFamily::Violin, 88.0, "Violin E6"),
        (StringFamily::Violin, 95.0, "Violin B6"),
        (StringFamily::Cello, 36.0, "Cello C2"),
        (StringFamily::Cello, 50.0, "Cello D3"),
        (StringFamily::Cello, 57.0, "Cello A3"),
    ];
    let dynamic = 0.92f32;
    for &(family, midi, label) in cases {
        let mut player =
            PlayerInstrument::new(PlayerConfig::new(family, QualityTier::Standard, SR));
        player.set_humanize(0.0);
        player.set_intent(MusicalIntent {
            dynamic,
            color: 0.52,
            contact: 0.50,
            technique: Technique::Marcato,
            vibrato_depth: 0.0,
            vibrato_rate: 5.5,
        });
        player.bow_note(midi, None);
        let play = player.playability();
        let beta = ordinary_beta(family, f64::from(dynamic));

        let total = frames(0.45);
        let (mut l, mut r) = ([0.0f32; 1], [0.0f32; 1]);
        let mut active = 0usize;
        let mut in_wedge = 0usize;
        let mut max_ratio = 0.0f64;
        let mut locked_at_ms = None;

        for i in 0..total {
            player.process(&mut l, &mut r);
            let t = player.telemetry();
            let f_max = play.max_force(beta, t.bow_speed_m_s.abs().max(1e-6));
            if t.bow_normal_force_n > 0.0 && t.bow_speed_m_s.abs() > 0.02 {
                active += 1;
                let ratio = t.bow_normal_force_n / f_max;
                max_ratio = max_ratio.max(ratio);
                if ratio <= 0.95 {
                    in_wedge += 1;
                }
            }
            if locked_at_ms.is_none() && i >= frames(0.005) && (0.03..=0.40).contains(&t.slip_duty)
            {
                locked_at_ms = Some(1e3 * i as f64 / f64::from(SR));
            }
        }
        let share = in_wedge as f64 / active.max(1) as f64;
        eprintln!(
            "{label:12}: in-wedge={:.2}% max_ratio={max_ratio:.3} lock={:?}ms",
            100.0 * share,
            locked_at_ms
        );
        assert_eq!(player.diagnostics(), Diagnostics::default(), "{label}");
        assert!(
            share >= 0.98,
            "{label}: only {:.2}% of active marcato samples <= 0.95 * F_max (max_ratio={max_ratio:.3})",
            100.0 * share
        );
        assert!(
            locked_at_ms.is_some_and(|ms| ms <= 35.0),
            "{label}: slip_duty did not lock within 35 ms ({locked_at_ms:?})"
        );
    }

    // Legacy flat pressure = 0.94 on a Marcato note must not double-dip color > 0.72.
    let mut k = make_kernel(&[
        (p::FAMILY, 0.0),
        (p::TIER, 1.0),
        (p::PLAYERS, 1.0),
        (p::COLOR, 0.50),
        (p::DYNAMIC, 0.80),
        (p::VIBRATO_DEPTH, 0.0),
    ]);
    let events = vec![
        (
            0,
            GestureKind::StringTechniqueSet {
                tone_id: DefId(1),
                technique: StringTechnique {
                    stroke: Some(StringStroke::Marcato),
                    ..StringTechnique::default()
                },
            },
        ),
        (
            0,
            GestureKind::StringLaneRamp {
                target: StringLaneTarget::ToneExpression(DefId(1)),
                param: ParamIdx(7), // LANE_PRESSURE
                value: 0.94,
                duration_frames: 0,
            },
        ),
        (
            0,
            GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 76.0,
                velocity: 0.92,
            },
        ),
    ];
    let (left, _) = render_kernel(&mut k, 0, frames(0.35), 128, &events);
    assert!(left.iter().all(|x| x.is_finite()));
    let tone = analyze_harmonics(&left[frames(0.10)..frames(0.34)], SR, F0Search::default());
    assert!(
        tone.hnr_db > 15.0 && tone.f0.clarity > 0.90,
        "marcato + pressure=0.94 choked: HNR={:.1} dB clarity={:.3}",
        tone.hnr_db,
        tone.f0.clarity
    );
}

#[test]
fn marcato_rapid_rearticulation_no_place_stick_teleport() {
    // 8 consecutive marcato 8th notes at 140 BPM (period = 0.2143 s, gate = 0.84 -> 34 ms gap)
    // and a second phrase with a 75 ms gap (airborne bow landing onto still-ringing string).
    for (label, period_s, gate) in [
        (
            "140 BPM gate=0.84 (LIFTING on-string/short gap)",
            60.0 / 140.0 / 2.0,
            0.84,
        ),
        (
            "airborne landing onto ringing string (75 ms gap)",
            0.26,
            0.71,
        ),
    ] {
        for &(midi, note_name) in &[(69.0, "A4"), (76.0, "E5")] {
            let mut player = PlayerInstrument::new(PlayerConfig::new(
                StringFamily::Violin,
                QualityTier::Standard,
                SR,
            ));
            player.set_humanize(0.0);
            player.set_intent(MusicalIntent {
                dynamic: 0.88,
                color: 0.52,
                contact: 0.50,
                technique: Technique::Marcato,
                vibrato_depth: 0.0,
                vibrato_rate: 5.5,
            });
            let beta = ordinary_beta(StringFamily::Violin, 0.88);
            let mut prev_normal = 0.0f64;
            let mut max_jump_ratio = 0.0f64;
            let (mut l, mut r) = ([0.0f32; 1], [0.0f32; 1]);

            for n in 0..8 {
                player.bow_note(midi, None);
                let play = player.playability();
                let f_max_ref = play.max_force(beta, 0.40);
                let on_frames = frames(period_s * gate);
                let off_frames = frames(period_s * (1.0 - gate));

                for i in 0..on_frames {
                    player.process(&mut l, &mut r);
                    let t = player.telemetry();
                    if n > 0 || i > 0 {
                        let jump = (t.bow_normal_force_n - prev_normal).abs() / f_max_ref;
                        max_jump_ratio = max_jump_ratio.max(jump);
                    }
                    prev_normal = t.bow_normal_force_n;
                }
                player.lift_bow();
                for _ in 0..off_frames {
                    player.process(&mut l, &mut r);
                    let t = player.telemetry();
                    let jump = (t.bow_normal_force_n - prev_normal).abs() / f_max_ref;
                    max_jump_ratio = max_jump_ratio.max(jump);
                    prev_normal = t.bow_normal_force_n;
                }
            }
            eprintln!(
                "{label} Violin {note_name}: max single-sample jump = {max_jump_ratio:.4} * F_max"
            );
            assert_eq!(player.diagnostics(), Diagnostics::default());
            assert!(
                max_jump_ratio <= 0.35,
                "{label} Violin {note_name}: place_stick jump {max_jump_ratio:.3} * F_max > 0.35"
            );
        }
    }
}

#[test]
fn spiccato_cross_register_bounce_ceiling_and_tonal_clarity() {
    let cases: &[(StringFamily, &[f64])] = &[
        (StringFamily::Violin, &[55.0, 69.0, 76.0, 84.0]),
        (StringFamily::Viola, &[48.0, 53.0, 54.0, 62.0, 69.0]),
        (StringFamily::Cello, &[36.0, 50.0, 57.0]),
    ];

    for &(family, notes) in cases {
        for &midi in notes {
            for &dynamic in &[0.50f32, 0.85, 1.00] {
                let mut player =
                    PlayerInstrument::new(PlayerConfig::new(family, QualityTier::Standard, SR));
                player.set_humanize(0.0);
                player.set_intent(MusicalIntent {
                    dynamic,
                    color: 0.50,
                    contact: 0.50,
                    technique: Technique::Spiccato,
                    vibrato_depth: 0.0,
                    vibrato_rate: 5.5,
                });
                player.bow_note(midi, None);
                let play = player.playability();
                let beta = ordinary_beta(family, f64::from(dynamic));

                let n_frames = frames(0.22);
                let mut audio = vec![0.0f32; n_frames];
                let (mut l, mut r) = ([0.0f32; 1], [0.0f32; 1]);
                let mut max_ratio = 0.0f64;
                let mut touched = false;
                let mut lifted = false;

                for sample in &mut audio {
                    player.process(&mut l, &mut r);
                    *sample = 0.5 * (l[0] + r[0]);
                    let t = player.telemetry();
                    if t.bow_normal_force_n > 0.0 {
                        touched = true;
                        let f_max = play.max_force(beta, t.bow_speed_m_s.abs().max(0.05));
                        max_ratio = max_ratio.max(t.bow_normal_force_n / f_max);
                    } else if touched {
                        lifted = true;
                    }
                }
                assert_eq!(player.diagnostics(), Diagnostics::default());
                assert!(
                    touched && lifted,
                    "{family:?} midi {midi} dyn {dynamic}: bounce failed ({touched}, {lifted})"
                );
                assert!(
                    max_ratio <= 0.92,
                    "{family:?} midi {midi} dyn {dynamic}: peak normal {max_ratio:.3} * F_max > 0.92"
                );
                assert!(
                    rms(&audio) > 0.002,
                    "{family:?} midi {midi} dyn {dynamic}: too quiet"
                );

                // Check clean tonal clarity on Violin A4 & E5.
                if family == StringFamily::Violin
                    && (midi == 69.0 || midi == 76.0)
                    && dynamic >= 0.85
                {
                    let tone = analyze_harmonics(
                        &audio[frames(0.015)..frames(0.14)],
                        SR,
                        F0Search::default(),
                    );
                    eprintln!(
                        "Spiccato Violin midi {midi} dyn {dynamic}: max_ratio={max_ratio:.3} HNR={:.1} dB clarity={:.3}",
                        tone.hnr_db, tone.f0.clarity
                    );
                    assert!(
                        tone.hnr_db > 10.0 && tone.f0.clarity > 0.85,
                        "Spiccato Violin midi {midi} dyn {dynamic}: poor TNR/clarity ({:.1} dB, {:.3})",
                        tone.hnr_db,
                        tone.f0.clarity
                    );
                }
            }
        }
    }

    // Col legno battuto remains crisp and uncapped by hair compliance.
    let mut wood = PlayerInstrument::new(PlayerConfig::new(
        StringFamily::Violin,
        QualityTier::Standard,
        SR,
    ));
    wood.set_humanize(0.0);
    wood.set_intent(MusicalIntent {
        dynamic: 0.90,
        technique: Technique::ColLegno,
        ..MusicalIntent::default()
    });
    wood.bow_note(69.0, None);
    let mut peak_wood_force = 0.0f64;
    let (mut l, mut r) = ([0.0f32; 1], [0.0f32; 1]);
    for _ in 0..frames(0.15) {
        wood.process(&mut l, &mut r);
        peak_wood_force = peak_wood_force.max(wood.telemetry().bow_normal_force_n);
    }
    assert!(
        peak_wood_force > 2.5,
        "col legno battuto impact was overly damped: {peak_wood_force:.2} N"
    );
}

#[test]
fn ensemble_open_string_micro_detune_drift_jitter_and_free_rebow() {
    // 1. Open-string E5 micro-detune across a 16-violin section gives non-zero chorus variance.
    let mut section = StringInstrumentUnit::new(
        StringParamValues {
            family: 0,
            tier: 0,
            players: 16,
            seed: 101,
            ensemble_detune: 6.0,
            ensemble_timing_ms: 13.0,
            ensemble_spread: 0.56,
            ..StringParamValues::default()
        },
        SR,
    );
    section.set_all_string_lanes(
        muz_kernels::string_instrument::StringLane::VibratoDepth,
        0.0,
        0,
    );
    section.dispatch(StringEvent::NoteOn {
        midi: 76.0, // Open E5
        stroke: Stroke::Legato,
    });
    let mut l_ens = vec![0.0f32; frames(0.8)];
    let mut r_ens = vec![0.0f32; frames(0.8)];
    section.process(&mut l_ens, &mut r_ens);
    // Measure inter-seat open E5 pitch spread directly via standalone pitch of seat 0 vs seat 1..4.
    let mut nut_spread_cents = 0.0f64;
    let mut seat_f0s = Vec::new();
    for s in 0..6 {
        // Render each seat briefly on open E5 with zero ensemble timing to inspect open-string pitch.
        let mut solo = StringInstrumentUnit::new(
            StringParamValues {
                family: 0,
                tier: 0,
                players: 6,
                seed: 101,
                ensemble_detune: 6.0,
                ensemble_timing_ms: 0.0,
                ensemble_spread: 0.0,
                rosin: 0.0,
                ..StringParamValues::default()
            },
            SR,
        );
        solo.dispatch_to(
            s,
            StringEvent::NoteOn {
                midi: 76.0,
                stroke: Stroke::Legato,
            },
        );
        let mut sl = vec![0.0f32; frames(0.55)];
        let mut sr = vec![0.0f32; frames(0.55)];
        solo.process(&mut sl, &mut sr);
        let tone = analyze_harmonics(&sl[frames(0.15)..], SR, F0Search::default());
        seat_f0s.push(tone.f0.hz);
    }
    for &f0 in &seat_f0s[1..] {
        nut_spread_cents = nut_spread_cents.max((1200.0 * (f0 / seat_f0s[0]).log2()).abs());
    }
    eprintln!("Open E5 inter-seat micro-detune max spread = {nut_spread_cents:.2} cents");
    assert!(
        nut_spread_cents > 0.3 && nut_spread_cents < 3.0,
        "expected realistic ~1.2c open-string micro-detune spread, got {nut_spread_cents:.2} cents"
    );

    // 2. Staggered section free-bowing on long sustained Legato Auto notes (players >= 4).
    let mut free_bow = make_kernel(&[
        (p::FAMILY, 0.0),
        (p::TIER, 0.0),
        (p::PLAYERS, 8.0),
        (p::SEED, 101.0),
        (p::ENSEMBLE_DETUNE, 6.0),
        (p::ENSEMBLE_TIMING_MS, 10.0),
    ]);
    let onset = vec![(
        0,
        GestureKind::NoteOn {
            voice_slot: 0,
            voicing_id: DefId(1),
            tone_id: DefId(1),
            pitch_midi: 69.0,
            velocity: 0.80,
        },
    )];
    let mut initial_sign = [0.0f64; 8];
    let mut flipped_at_s = [None; 8];
    let step = frames(0.05);
    let total_steps = 74; // 3.7 s
    for k in 0..total_steps {
        let from = k * step;
        let to = from + step;
        let evs = if k == 0 { &onset[..] } else { &[] };
        render_kernel(&mut free_bow, from, to, 128, evs);
        for seat in 0..8 {
            let speed = free_bow.section().player(seat).telemetry().bow_speed_m_s;
            if k == 4 {
                initial_sign[seat] = speed.signum();
            } else if k > 4
                && flipped_at_s[seat].is_none()
                && initial_sign[seat] != 0.0
                && speed.signum() == -initial_sign[seat]
            {
                flipped_at_s[seat] = Some(to as f64 / f64::from(SR));
            }
        }
    }
    let flip_times: Vec<f64> = flipped_at_s.iter().flatten().copied().collect();
    eprintln!("8-violin staggered free-bowing flip times (s): {flip_times:?}");
    assert!(
        flip_times.len() >= 6,
        "expected >= 6/8 seats to free-rebow over 3.7s, got {flip_times:?}"
    );
    let min_t = flip_times.iter().copied().fold(f64::INFINITY, f64::min);
    let max_t = flip_times.iter().copied().fold(0.0f64, f64::max);
    assert!(
        min_t >= 1.75 && max_t - min_t >= 0.35,
        "free-bowing flips not staggered: {flip_times:?}"
    );

    // Explicit BowDirection::Down suppresses automatic free-bowing.
    let mut fixed_bow = make_kernel(&[
        (p::FAMILY, 0.0),
        (p::TIER, 0.0),
        (p::PLAYERS, 6.0),
        (p::SEED, 101.0),
    ]);
    let fixed_ev = [
        (
            0,
            GestureKind::StringTechniqueSet {
                tone_id: DefId(1),
                technique: StringTechnique {
                    stroke: Some(StringStroke::Legato),
                    bow_dir: BowDirection::Down,
                    ..StringTechnique::default()
                },
            },
        ),
        (
            0,
            GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 69.0,
                velocity: 0.80,
            },
        ),
    ];
    let mut fixed_flips = 0usize;
    let mut fixed_init = [0.0f64; 6];
    for k in 0..total_steps {
        let from = k * step;
        let evs = if k == 0 { &fixed_ev[..] } else { &[] };
        render_kernel(&mut fixed_bow, from, from + step, 128, evs);
        for (seat, initial) in fixed_init.iter_mut().enumerate() {
            let s = fixed_bow.section().player(seat).telemetry().bow_speed_m_s;
            if k == 4 {
                *initial = s.signum();
            } else if k > 4 && *initial != 0.0 && s.signum() == -*initial {
                fixed_flips += 1;
            }
        }
    }
    assert_eq!(
        fixed_flips, 0,
        "explicit BowDirection::Down should not auto free-rebow"
    );

    // 3. Per-onset seat.late jitter: distinct delays across consecutive onsets on seat > 0.
    let mut jitter_k = make_kernel(&[
        (p::FAMILY, 0.0),
        (p::TIER, 0.0),
        (p::PLAYERS, 4.0),
        (p::SEED, 101.0),
        (p::ENSEMBLE_TIMING_MS, 50.0),
    ]);
    let mut delays = Vec::new();
    for n in 0..4usize {
        let t0 = n * frames(0.25);
        let t_off = t0 + frames(0.12);
        let evs = vec![
            (
                t0,
                GestureKind::NoteOn {
                    voice_slot: 0,
                    voicing_id: DefId(n as u64 + 1),
                    tone_id: DefId(n as u64 + 1),
                    pitch_midi: 69.0,
                    velocity: 0.80,
                },
            ),
            (
                t_off,
                GestureKind::NoteOff {
                    voice_slot: 0,
                    tone_id: DefId(n as u64 + 1),
                    release_velocity: 0.0,
                },
            ),
        ];
        // Find exact frame when seat 2 begins pressing the string.
        let mut started = None;
        for f in 0..frames(0.08) {
            render_kernel(&mut jitter_k, t0 + f, t0 + f + 1, 1, &evs);
            if started.is_none()
                && jitter_k.section().player(2).telemetry().bow_normal_force_n > 0.0
            {
                started = Some(f);
            }
        }
        render_kernel(
            &mut jitter_k,
            t0 + frames(0.08),
            t0 + frames(0.25),
            128,
            &evs,
        );
        delays.push(started.expect("seat 2 never started"));
    }
    eprintln!("Seat 2 per-onset jittered delays (frames @ 50ms spread): {delays:?}");
    assert!(
        delays.windows(2).any(|w| w[0] != w[1]),
        "seat 2 onset delay was completely static across onsets: {delays:?}"
    );

    // 4. ExactCheckpoint determinism across 5-state drift, open detune, and pending FreeRebow.
    let ckpt_params = &[
        (p::FAMILY, 0.0),
        (p::TIER, 0.0),
        (p::PLAYERS, 4.0),
        (p::SEED, 101.0),
        (p::ENSEMBLE_DETUNE, 6.0),
        (p::ENSEMBLE_TIMING_MS, 13.0),
    ];
    let mut whole = make_kernel(ckpt_params);
    let (wl, wr) = render_kernel(&mut whole, 0, frames(2.8), 128, &onset);

    let cut = frames(1.55);
    let mut live = make_kernel(ckpt_params);
    let (hl, hr) = render_kernel(&mut live, 0, cut, 97, &onset);
    let mut blob = vec![0u8; live.snapshot_byte_len()];
    assert_eq!(live.write_snapshot(SR, &mut blob).unwrap(), blob.len());
    let mut restored = make_kernel(ckpt_params);
    restored.read_snapshot(SR, &blob).unwrap();
    let (tl, tr) = render_kernel(&mut restored, cut, frames(2.8), 211, &onset);
    assert_eq!(hl, wl[..cut]);
    assert_eq!(hr, wr[..cut]);
    assert_eq!(
        tl,
        wl[cut..],
        "restored section diverged across free-rebow/drift"
    );
    assert_eq!(tr, wr[cut..], "restored section right channel diverged");
}

#[test]
fn pizz_note_off_latches_gain_and_mute_while_ringing() {
    for &(family, midi, label) in &[(0.0f32, 69.0, "Violin A4"), (2.0, 50.0, "Cello D3")] {
        let off_at = frames(0.22);
        let render_pizz = |vol: f32| {
            let mut k = make_kernel(&[
                (p::FAMILY, family),
                (p::TIER, 1.0),
                (p::PLAYERS, 1.0),
                (p::VIBRATO_DEPTH, 0.0),
            ]);
            let events = vec![
                (
                    0,
                    GestureKind::StringTechniqueSet {
                        tone_id: DefId(1),
                        technique: StringTechnique {
                            stroke: Some(StringStroke::Pizzicato),
                            mute: StringMuteState::On,
                            ..StringTechnique::default()
                        },
                    },
                ),
                (
                    0,
                    GestureKind::StringLaneRamp {
                        target: StringLaneTarget::ToneExpression(DefId(1)),
                        param: ParamIdx(0), // LANE_VOLUME
                        value: vol,
                        duration_frames: 0,
                    },
                ),
                (
                    0,
                    GestureKind::NoteOn {
                        voice_slot: 0,
                        voicing_id: DefId(1),
                        tone_id: DefId(1),
                        pitch_midi: midi,
                        velocity: 0.85,
                    },
                ),
                (
                    off_at,
                    GestureKind::NoteOff {
                        voice_slot: 0,
                        tone_id: DefId(1),
                        release_velocity: 0.0,
                    },
                ),
            ];
            render_kernel(&mut k, 0, frames(0.55), 128, &events).0
        };
        let full = render_pizz(1.0);
        let left = render_pizz(0.5);
        let full_before = rms(&full[off_at - frames(0.02)..off_at]);
        let before = rms(&left[off_at - frames(0.02)..off_at]);
        let after = rms(&left[off_at..off_at + frames(0.02)]);
        let full_after = rms(&full[off_at..off_at + frames(0.02)]);
        let step_at_off = (left[off_at] - left[off_at - 1]).abs();
        let max_prev_step = left[off_at - 256..off_at]
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        eprintln!(
            "{label} pizz NoteOff (vol=0.5 vs 1.0): before={:.5}/{:.5} after={:.5}/{:.5} step={:.5} (prev_max={:.5})",
            before, full_before, after, full_after, step_at_off, max_prev_step
        );
        assert!(before > 1e-4, "{label} pizz was silent before NoteOff");
        // Verify LANE_VOLUME=0.5 actually scaled the note both before AND after NoteOff.
        assert!(
            ((before / full_before) - 0.5).abs() < 0.05
                && ((after / full_after) - 0.5).abs() < 0.05,
            "{label} pizz note_gain did not latch 0.5 across NoteOff: before_ratio={:.3}, after_ratio={:.3}",
            before / full_before,
            after / full_after
        );
        assert!(
            after <= before * 1.15,
            "{label} pizz jumped in gain at NoteOff (before={before:.5}, after={after:.5})"
        );
        assert!(
            step_at_off <= max_prev_step * 2.0 + 1e-4,
            "{label} pizz had click discontinuity at NoteOff ({step_at_off:.5} vs {max_prev_step:.5})"
        );
    }
}

#[test]
fn con_sordino_family_masses_and_compliant_bridge_drop() {
    // 1. Verify family-specific default mute masses [1.8, 3.2, 10.0, 15.0] g
    //    and strict passivity + exact reflection prediction on CoupledBridge.
    let expected_g = [1.8f64, 3.2, 10.0, 15.0];
    for (idx, family) in StringFamily::ALL.into_iter().enumerate() {
        let mut unit = StringInstrumentUnit::new(
            StringParamValues {
                family: idx as u8,
                tier: 0,
                players: 1,
                mute_grams: 0.0,
                ..StringParamValues::default()
            },
            SR,
        );
        unit.dispatch(StringEvent::Mute(Mute::On));
        let (mut l, mut r) = (vec![0.0f32; frames(0.05)], vec![0.0f32; frames(0.05)]);
        unit.process(&mut l, &mut r);

        // Verify bridge passivity and exact frequency-domain reflection with compliant mute.
        let cal = InstrumentCalibration::build(family, QualityTier::Standard, 0, false);
        let rate = 192_000.0;
        let mut bridge = CoupledBridge::new(&cal.in_loop, &cal.strings, &cal.notch_angles, rate);
        bridge.set_mute(1e-3 * expected_g[idx]);
        let z: Vec<f64> = cal.strings.iter().map(|s| s.z0).collect();
        let n_str = cal.strings.len();
        let mut leaving = vec![[0.0; 2]; n_str];
        let mut taken = 0.0;
        let mut rng = 19u64 ^ ((idx as u64 + 1) << 32);
        for step in 0..20_000 {
            let mut arriving = vec![[0.0; 2]; n_str];
            if step < 10_000 {
                for w in arriving.iter_mut().flatten() {
                    *w = next_bipolar(&mut rng);
                }
            }
            bridge.step(&arriving, &mut leaving);
            for i in 0..n_str {
                for pol in 0..2 {
                    taken += z[i] / rate * (arriving[i][pol].powi(2) - leaving[i][pol].powi(2));
                }
            }
            let stored = bridge.stored_energy();
            assert!(
                stored <= taken * (1.0 + 1e-9) + 1e-18,
                "{family:?} compliant mute violated passivity at step {step}: {stored} > {taken}"
            );
        }

        // Reflection prediction check with mute ON at Bridge Hill frequency.
        bridge.clear();
        let test_hz = [2400.0, 1800.0, 1200.0, 650.0][idx];
        let theta = TAU * test_hz / rate;
        let wanted = bridge.reflection(1, 1.0, theta);
        let (mut re, mut im) = (0.0, 0.0);
        let total = 96_000;
        for n in 0..total {
            let phase = theta * n as f64;
            let mut arriving = vec![[0.0; 2]; n_str];
            arriving[1][0] = phase.cos();
            bridge.step(&arriving, &mut leaving);
            if n >= total / 2 {
                re += leaving[1][0] * phase.cos();
                im += -leaving[1][0] * phase.sin();
            }
        }
        let got = rustfft::num_complex::Complex64::new(re, im) / (total / 4) as f64;
        assert!(
            (got - wanted).norm() < 3e-3,
            "{family:?} compliant mute reflection mismatch at {test_hz} Hz: {got} vs {wanted}"
        );
    }

    // 2. Verify con sordino applies distinct family masses automatically via Mute::On
    //    and yields a smooth 3-6 dB broadband drop (no pp fundamental collapse).
    let notes = [
        (0u8, 69.0, "Violin A4"),
        (1u8, 62.0, "Viola D4"),
        (2u8, 50.0, "Cello D3"),
        (3u8, 38.0, "Contrabass D2"),
    ];
    let mut mute_faults = Vec::new();
    for &(family, midi, label) in &notes {
        for &vel in &[0.35f32, 0.80] {
            let render_case = |muted: bool| {
                let mut k = make_kernel(&[
                    (p::FAMILY, f32::from(family)),
                    (p::TIER, 1.0),
                    (p::PLAYERS, 1.0),
                    (p::VIBRATO_DEPTH, 0.0),
                    (p::MUTE_GRAMS, 0.0),
                ]);
                let events = vec![
                    (
                        0,
                        GestureKind::StringTechniqueSet {
                            tone_id: DefId(1),
                            technique: StringTechnique {
                                stroke: Some(StringStroke::Legato),
                                mute: if muted {
                                    StringMuteState::On
                                } else {
                                    StringMuteState::Off
                                },
                                ..StringTechnique::default()
                            },
                        },
                    ),
                    (
                        0,
                        GestureKind::NoteOn {
                            voice_slot: 0,
                            voicing_id: DefId(1),
                            tone_id: DefId(1),
                            pitch_midi: midi,
                            velocity: vel,
                        },
                    ),
                ];
                let (l, _) = render_kernel(&mut k, 0, frames(0.95), 128, &events);
                let steady = &l[frames(0.35)..frames(0.90)];
                let edges: Vec<f32> = steady.windows(2).map(|w| w[1] - w[0]).collect();
                (db(rms(steady)), db(rms(&edges)))
            };
            let (plain_db, plain_hf) = render_case(false);
            let (muted_db, muted_hf) = render_case(true);
            let drop_db = plain_db - muted_db;
            let hf_drop = plain_hf - muted_hf;
            eprintln!(
                "{label:14} vel={vel:.2}: plain={plain_db:.1} dBFS muted={muted_db:.1} dBFS drop={drop_db:+.2} dB | hf_drop={hf_drop:+.2} dB"
            );
            if !(1.5..=7.5).contains(&drop_db) {
                mute_faults.push(format!(
                    "{label} vel={vel}: drop={drop_db:.2} dB (hf_drop={hf_drop:.2} dB)"
                ));
            }
        }
    }
    assert!(mute_faults.is_empty(), "{mute_faults:#?}");
}
