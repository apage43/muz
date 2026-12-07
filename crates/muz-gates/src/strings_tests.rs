//! Each measurement against a synthetic signal whose answer is known by
//! construction.

use super::*;

const SR: u32 = 48_000;

fn seconds_of(i: usize) -> f64 {
    i as f64 / f64::from(SR)
}

/// Partials `1..=partials` of `f0` at `amplitude(k)`, sine phase.
fn harmonic_tone(
    f0: f64,
    seconds: f64,
    partials: usize,
    amplitude: impl Fn(usize) -> f64,
) -> Vec<f32> {
    (0..frames(SR, seconds))
        .map(|i| {
            let t = seconds_of(i);
            (1..=partials)
                .map(|k| amplitude(k) * (TAU * k as f64 * f0 * t).sin())
                .sum::<f64>() as f32
        })
        .collect()
}

/// A band-limited sawtooth of amplitude roughly `gain`.
fn saw_tone(f0: f64, seconds: f64, gain: f64) -> Vec<f32> {
    let partials = (16_000.0 / f0) as usize;
    harmonic_tone(f0, seconds, partials, |k| gain / k as f64)
}

fn white(seed: u64, len: usize, gain: f64) -> Vec<f32> {
    let mut rng = Xorshift::new(seed);
    (0..len).map(|_| (gain * rng.next()) as f32).collect()
}

fn mix(a: &[f32], b: &[f32]) -> Vec<f32> {
    a.iter().zip(b).map(|(x, y)| x + y).collect()
}

/// Rising ramp of `hz` with one flyback per period, -1..1.
fn ramp(hz: f64, phase: f64, i: usize) -> f64 {
    2.0 * (hz * seconds_of(i) + phase).fract() - 1.0
}

fn close(value: f64, expected: f64, tolerance: f64) -> bool {
    (value - expected).abs() <= tolerance
}

#[test]
fn f0_is_found_without_being_told() {
    let a4 = estimate_f0(&saw_tone(440.37, 0.4, 0.2), SR, F0Search::default());
    assert!(cents(a4.hz / 440.37).abs() < 0.5, "{a4:?}");
    assert!(a4.clarity > 0.995 && a4.octave_confidence > 0.5, "{a4:?}");
    assert!(a4.subharmonic_confidence > 0.95, "{a4:?}");

    // The low and the high end of the instruments.
    for hz in [65.41, 196.0, 2637.02, 3520.0] {
        let found = estimate_f0(&saw_tone(hz, 0.4, 0.2), SR, F0Search::default());
        assert!(cents(found.hz / hz).abs() < 1.0, "{hz}: {found:?}");
    }

    // The period is that of the series, whether or not its first member sounds.
    let headless = harmonic_tone(220.0, 0.4, 8, |k| if k == 1 { 0.0 } else { 0.1 / k as f64 });
    let found = estimate_f0(&headless, SR, F0Search::default());
    assert!(cents(found.hz / 220.0).abs() < 1.0, "{found:?}");

    // A tone that is all even partials is a tone an octave up.
    let even = harmonic_tone(220.0, 0.4, 8, |k| if k % 2 == 0 { 0.1 } else { 0.0 });
    let found = estimate_f0(&even, SR, F0Search::default());
    assert!(cents(found.hz / 440.0).abs() < 1.0, "{found:?}");

    let noise = estimate_f0(&white(3, 16_384, 0.3), SR, F0Search::default());
    assert!(noise.clarity < 0.5, "{noise:?}");

    let nothing = estimate_f0(&[0.0; 32], SR, F0Search::default());
    assert!(nothing.hz.is_nan() && nothing.clarity == 0.0);
    let silence = estimate_f0(&[0.0; 8192], SR, F0Search::default());
    assert!(silence.clarity == 0.0, "{silence:?}");
}

#[test]
fn period_doubling_lowers_subharmonic_confidence() {
    // Every other period 30% weaker: the pitch is still 220, but the signal
    // repeats better over two periods than over one.
    let f0 = 220.0;
    let doubled: Vec<f32> = saw_tone(f0, 0.4, 0.2)
        .into_iter()
        .enumerate()
        .map(|(i, x)| {
            let period = (f0 * seconds_of(i)) as usize;
            if period.is_multiple_of(2) { x } else { 0.7 * x }
        })
        .collect();
    let steady = estimate_f0(&saw_tone(f0, 0.4, 0.2), SR, F0Search::default());
    let found = estimate_f0(&doubled, SR, F0Search::default());
    assert!(cents(found.hz / f0).abs() < 3.0, "{found:?}");
    assert!(
        steady.subharmonic_confidence > 0.95 && found.subharmonic_confidence < 0.6,
        "{found:?} {steady:?}"
    );
}

#[test]
fn harmonic_levels_centroid_and_parity() {
    let f0 = 220.0;
    let partials = 30;
    let tone = harmonic_tone(f0, 0.7, partials, |k| 0.2 / k as f64);
    let seen = analyze_harmonics(&tone, SR, F0Search::default());
    assert!(cents(seen.f0.hz / f0).abs() < 0.5);
    for k in 1..=PARTIALS {
        let expected = -20.0 * (k as f64).log10();
        assert!(
            close(seen.harmonics_db_re_h1[k - 1], expected, 0.2),
            "partial {k}: {seen:?}"
        );
        assert!(
            close(seen.harmonics_db_re_max[k - 1], expected, 0.2),
            "partial {k}: {seen:?}"
        );
    }
    assert_eq!(seen.strongest_partial, 1);
    assert!(close(seen.h1_dominance_db, 6.02, 0.2), "{seen:?}");
    let power = |k: usize| 1.0 / (k * k) as f64;
    let centroid = (1..=partials)
        .map(|k| k as f64 * f0 * power(k))
        .sum::<f64>()
        / (1..=partials).map(power).sum::<f64>();
    assert!(
        close(seen.centroid_hz, centroid, 0.01 * centroid),
        "{} vs {centroid}",
        seen.centroid_hz
    );
    let odd: f64 = (1..=12).filter(|k| k % 2 == 1).map(power).sum();
    let even: f64 = (1..=12).filter(|k| k % 2 == 0).map(power).sum();
    assert!(
        close(seen.odd_even_db, 10.0 * (odd / even).log10(), 0.2),
        "{seen:?}"
    );
    assert!(seen.hnr_db > 70.0, "{seen:?}");
    assert!(
        close(seen.level_dbfs, amplitude_db(rms(&tone)), 0.3),
        "{seen:?}"
    );

    // A hollow tone and one whose octave outweighs its fundamental.
    let hollow = harmonic_tone(
        f0,
        0.7,
        30,
        |k| if k % 2 == 1 { 0.2 / k as f64 } else { 0.0 },
    );
    assert!(analyze_harmonics(&hollow, SR, F0Search::default()).odd_even_db > 40.0);
    let octave = harmonic_tone(f0, 0.7, 12, |k| if k == 2 { 0.2 } else { 0.05 / k as f64 });
    let seen = analyze_harmonics(&octave, SR, F0Search::default());
    assert_eq!(seen.strongest_partial, 2);
    assert!(close(seen.h1_dominance_db, -12.04, 0.3), "{seen:?}");
    assert!(
        close(seen.harmonics_db_re_max[1], 0.0, 1e-9)
            && close(seen.harmonics_db_re_h1[1], 12.04, 0.3)
    );
}

#[test]
fn harmonics_to_noise_follows_the_noise() {
    let tone = saw_tone(220.0, 0.7, 0.2);
    let signal = rms(&tone);
    for noise_db in [-20.0, -40.0] {
        let gain = signal * 10f64.powf(noise_db / 20.0) * 3f64.sqrt();
        let noisy = mix(&tone, &white(7, tone.len(), gain));
        let seen = analyze_harmonics(&noisy, SR, F0Search::default());
        // Part of the noise hides under the partials, so the ratio reads a
        // little over the truth.
        assert!(
            seen.hnr_db > -noise_db - 0.5 && seen.hnr_db < -noise_db + 4.0,
            "{noise_db}: {}",
            seen.hnr_db
        );
    }
    let unpitched = analyze_harmonics(&white(9, 32_768, 0.2), SR, F0Search::default());
    assert!(
        unpitched.f0.clarity < 0.5 && unpitched.hnr_db < 10.0,
        "{unpitched:?}"
    );
}

#[test]
fn alias_floor_sees_what_lies_off_the_series() {
    assert_eq!(stretched_partial_hz(100.0, 0.0, 3), 300.0);
    assert!(close(
        stretched_partial_hz(100.0, 0.01, 10),
        1000.0 * 2f64.sqrt(),
        1e-9
    ));

    let f0 = 2637.02;
    let clean = saw_tone(f0, 0.7, 0.2);
    let floor = alias_floor(&clean, SR, f0, 0.0);
    assert!(floor.inharmonic_floor_db < -90.0, "{floor:?}");
    assert!(
        floor.analyzed_fraction > 0.5 && floor.analyzed_fraction < 1.0,
        "{floor:?}"
    );

    // One component off the series, 50 dB under the strongest partial.
    let spur_hz = 1234.5;
    let spurred: Vec<f32> = clean
        .iter()
        .enumerate()
        .map(|(i, x)| x + (0.2 * 10f64.powf(-2.5) * (TAU * spur_hz * seconds_of(i)).sin()) as f32)
        .collect();
    let floor = alias_floor(&spurred, SR, f0, 0.0);
    assert!(close(floor.worst_spur_dbc, -50.0, 0.5), "{floor:?}");
    assert!(close(floor.worst_spur_hz, spur_hz, 3.0), "{floor:?}");
    assert!(close(floor.inharmonic_floor_db, -50.0, 1.0), "{floor:?}");

    // A sawtooth that was never band-limited folds back all over the spectrum.
    let naive: Vec<f32> = (0..clean.len())
        .map(|i| (0.2 * ramp(f0, 0.0, i)) as f32)
        .collect();
    let floor = alias_floor(&naive, SR, f0, 0.0);
    assert!(
        floor.inharmonic_floor_db > -30.0 && floor.worst_spur_dbc > -40.0,
        "{floor:?}"
    );

    // Stretched partials are the string's own when the stretch is declared.
    let b = 1.0e-3;
    let stiff: Vec<f32> = (0..frames(SR, 0.7))
        .map(|i| {
            (1..=20)
                .map(|k| {
                    0.2 / k as f64 * (TAU * stretched_partial_hz(220.0, b, k) * seconds_of(i)).sin()
                })
                .sum::<f64>() as f32
        })
        .collect();
    assert!(alias_floor(&stiff, SR, 220.0, b).inharmonic_floor_db < -80.0);
    assert!(alias_floor(&stiff, SR, 220.0, 0.0).inharmonic_floor_db > -40.0);

    let undefined = alias_floor(&clean, SR, f64::NAN, 0.0);
    assert!(undefined.inharmonic_floor_db.is_nan() && undefined.worst_spur_dbc.is_nan());
}

#[test]
fn noise_synchrony_tells_gated_noise_from_hiss() {
    let f0 = 220.0;
    let tone = saw_tone(f0, 0.7, 0.2);
    let hiss = white(11, tone.len(), 0.02);
    let steady = analyze_noise_synchrony(&mix(&tone, &hiss), SR, f0);
    assert!(steady.synchrony < 0.1, "{steady:?}");
    assert!(
        close(
            steady.residual_db,
            amplitude_db(rms(&hiss) / rms(&tone)),
            2.0
        ),
        "{steady:?}"
    );

    // The same hiss let through for a fifth of each period.
    let gated: Vec<f32> = hiss
        .iter()
        .enumerate()
        .map(|(i, x)| {
            if (f0 * seconds_of(i)).fract() < 0.2 {
                2.0 * x
            } else {
                0.0
            }
        })
        .collect();
    let bursts = analyze_noise_synchrony(&mix(&tone, &gated), SR, f0);
    assert!(bursts.synchrony > 0.6, "{bursts:?}");

    let clean = analyze_noise_synchrony(&tone, SR, f0);
    assert!(
        clean.synchrony.is_nan() && clean.residual_db < -60.0,
        "{clean:?}"
    );
    assert!(
        analyze_noise_synchrony(&tone[..512], SR, f0)
            .residual_db
            .is_nan()
    );
}

#[test]
fn onset_times_are_read_off_the_envelope_and_the_period() {
    let f0 = 220.0;
    let tone = saw_tone(f0, 1.0, 0.2);
    let level = rms(&tone);
    let hiss = white(5, tone.len(), level * 3f64.sqrt());
    let (silent_until, noisy_until) = (frames(SR, 0.03), frames(SR, 0.08));
    // 30 ms of nothing, 50 ms of scratch at the level of the note, the note.
    let scratchy: Vec<f32> = (0..tone.len())
        .map(|i| match i {
            i if i < silent_until => 0.0,
            i if i < noisy_until => hiss[i],
            i => tone[i],
        })
        .collect();
    let seen = analyze_onset(&scratchy, SR, f0, &OnsetConfig::default());
    assert!(close(seen.dead_time_ms, 30.0, 5.0), "{seen:?}");
    assert!(
        close(seen.t50_ms, 30.0, 6.0) && close(seen.t90_ms, 30.0, 8.0),
        "{seen:?}"
    );
    assert!(close(seen.helmholtz_lock_ms, 80.0, 12.0), "{seen:?}");
    assert!(close(seen.pre_helmholtz_ms, 50.0, 15.0), "{seen:?}");
    assert!(
        close(seen.sustain_dbfs, amplitude_db(level), 0.2),
        "{seen:?}"
    );
    assert!(seen.attack_peak_vs_sustain_db.abs() < 2.0, "{seen:?}");

    // A note that is there from the first sample.
    let prompt = analyze_onset(&tone, SR, f0, &OnsetConfig::default());
    assert!(
        prompt.dead_time_ms == 0.0 && prompt.pre_helmholtz_ms <= 10.0,
        "{prompt:?}"
    );

    // An accent: twice the level for 60 ms, easing to the sustain by 160 ms.
    let accented: Vec<f32> = tone
        .iter()
        .enumerate()
        .map(|(i, x)| {
            let t = seconds_of(i);
            let gain = 1.0 + (1.0 - ((t - 0.06) / 0.1).clamp(0.0, 1.0));
            gain as f32 * x
        })
        .collect();
    let seen = analyze_onset(&accented, SR, f0, &OnsetConfig::default());
    assert!(close(seen.attack_peak_vs_sustain_db, 6.0, 1.0), "{seen:?}");

    // A slow swell peaks at its sustain: nothing to report as an accent.
    let swell: Vec<f32> = tone
        .iter()
        .enumerate()
        .map(|(i, x)| (seconds_of(i) / 0.45).min(1.0) as f32 * x)
        .collect();
    let seen = analyze_onset(&swell, SR, f0, &OnsetConfig::default());
    assert!(seen.attack_peak_vs_sustain_db < -4.0, "{seen:?}");
    assert!(
        close(seen.t50_ms, 225.0, 15.0) && close(seen.t90_ms, 405.0, 20.0),
        "{seen:?}"
    );

    // Noise never locks, and a time that never comes is not zero.
    let never = analyze_onset(&hiss, SR, f0, &OnsetConfig::default());
    assert!(
        never.helmholtz_lock_ms.is_nan() && never.pre_helmholtz_ms.is_nan(),
        "{never:?}"
    );
    let silence = analyze_onset(&vec![0.0; tone.len()], SR, f0, &OnsetConfig::default());
    assert!(
        silence.dead_time_ms.is_nan() && silence.t50_ms.is_nan(),
        "{silence:?}"
    );
}

#[test]
fn repeated_attacks_are_compared_sample_by_sample() {
    let strike: Vec<f32> = saw_tone(220.0, 0.3, 0.2)
        .into_iter()
        .enumerate()
        .map(|(i, x)| (seconds_of(i) / 0.05).min(1.0) as f32 * x)
        .collect();
    let same = attack_repeatability(&[&strike, &strike, &strike], SR, 300.0);
    assert_eq!(same.strikes, 3);
    assert!(
        same.min_envelope_correlation > 0.999_999 && same.waveform_null_db <= -200.0,
        "{same:?}"
    );

    // The same strike with its own noise each time, 20 dB under the tone: the
    // difference of two is 3 dB over one noise.
    let gain = rms(&strike) * 0.1 * 3f64.sqrt();
    let varied: Vec<Vec<f32>> = (0..3)
        .map(|i| mix(&strike, &white(20 + i, strike.len(), gain)))
        .collect();
    let cuts: Vec<&[f32]> = varied.iter().map(Vec::as_slice).collect();
    let alike = attack_repeatability(&cuts, SR, 300.0);
    assert!(close(alike.waveform_null_db, -17.0, 1.0), "{alike:?}");
    assert!(
        alike.mean_envelope_correlation > 0.99 && alike.mean_envelope_correlation < 1.0,
        "{alike:?}"
    );
    assert!(alike.min_envelope_correlation <= alike.mean_envelope_correlation);
    assert!(alike.mean_envelope_correlation <= alike.max_envelope_correlation);

    let (a, b) = (white(30, 14_400, 0.2), white(31, 14_400, 0.2));
    let unrelated = attack_repeatability(&[&a, &b], SR, 300.0);
    assert!(close(unrelated.waveform_null_db, 3.0, 0.5), "{unrelated:?}");

    let alone = attack_repeatability(&[&strike], SR, 300.0);
    assert!(alone.mean_envelope_correlation.is_nan() && alone.waveform_null_db.is_nan());
}

/// A vibrated tone: 5.5 Hz, 50 cents peak to peak, each of partials 2..=10
/// swinging `depth_db(k)` either side of its level at `phase(k)`.
fn vibrated(depth_db: impl Fn(usize) -> f64, phase: impl Fn(usize) -> f64) -> Vec<f32> {
    let (f0, rate) = (440.0, 5.5);
    let mut cycles = 0.0f64;
    (0..frames(SR, 1.6))
        .map(|i| {
            let lfo = TAU * rate * seconds_of(i);
            cycles += f0 * 2f64.powf(25.0 * lfo.sin() / 1200.0) / f64::from(SR);
            (1..=10)
                .map(|k| {
                    let swing = if k == 1 {
                        0.0
                    } else {
                        depth_db(k) * (lfo + phase(k)).sin()
                    };
                    0.1 / k as f64 * 10f64.powf(swing / 20.0) * (TAU * k as f64 * cycles).sin()
                })
                .sum::<f64>() as f32
        })
        .collect()
}

#[test]
fn vibrato_shimmer_is_tracked_partial_by_partial() {
    // A body: every partial its own depth and its own phase.
    let depth = |k: usize| 0.5 * k as f64;
    let body = analyze_vibrato(&vibrated(depth, |k| 2.4 * k as f64), SR, 440.0);
    assert!(close(body.rate_hz, 5.5, 0.15), "{body:?}");
    // The tracking window averages a tenth off the excursion.
    assert!(
        body.extent_cents_pp > 43.0 && body.extent_cents_pp < 51.0,
        "{body:?}"
    );
    assert_eq!(body.partials_tracked, SHIMMER_PARTIALS);
    for k in 2..=10 {
        let expected = 2.0 * depth(k);
        assert!(
            close(
                body.partial_swing_db[k - 2],
                expected,
                0.15 * expected + 0.3
            ),
            "partial {k}: {body:?}"
        );
    }
    assert!(close(body.mean_swing_db, 6.0, 0.6), "{body:?}");
    assert!(close(body.am_depth_sd_db, 2.6, 0.5), "{body:?}");
    assert!(body.am_phase_dispersion_deg > 70.0, "{body:?}");

    // One gain LFO for everything: deep, but all alike and all in step.
    let tremolo = analyze_vibrato(&vibrated(|_| 3.0, |_| 0.7), SR, 440.0);
    assert!(close(tremolo.mean_swing_db, 6.0, 0.6), "{tremolo:?}");
    assert!(
        tremolo.am_depth_sd_db < 0.3 && tremolo.am_phase_dispersion_deg < 10.0,
        "{tremolo:?}"
    );

    // Pitch alone moves no partial's level.
    let dry = analyze_vibrato(&vibrated(|_| 0.0, |_| 0.0), SR, 440.0);
    assert!(
        close(dry.extent_cents_pp, body.extent_cents_pp, 1.0) && dry.mean_swing_db < 0.5,
        "{dry:?}"
    );

    // No vibrato: no rate to report. No pitch: nothing at all.
    let straight = analyze_vibrato(&saw_tone(440.0, 1.6, 0.2), SR, 440.0);
    assert!(straight.extent_cents_pp < 2.0, "{straight:?}");
    let noise = analyze_vibrato(&white(40, 76_800, 0.2), SR, 440.0);
    assert!(
        noise.rate_hz.is_nan() && noise.mean_swing_db.is_nan() && noise.am_depth_sd_db.is_nan(),
        "{noise:?}"
    );
}

/// Sines of `(hz, amplitude, t60_s)` struck together at time zero.
fn ringing(seconds: f64, partials: &[(f64, f64, f64)]) -> Vec<f32> {
    (0..frames(SR, seconds))
        .map(|i| {
            let t = seconds_of(i);
            partials
                .iter()
                .map(|&(hz, amplitude, t60)| {
                    amplitude * 10f64.powf(-3.0 * t / t60) * (TAU * hz * t).sin()
                })
                .sum::<f64>() as f32
        })
        .collect()
}

#[test]
fn decay_times_are_fitted_per_band() {
    let pluck = ringing(
        1.5,
        &[
            (220.0, 0.3, 2.0),
            (440.0, 0.1, 1.2),
            (3960.0, 0.1, 0.5),
            (4400.0, 0.05, 0.5),
        ],
    );
    let seen = analyze_decay(&pluck, SR, &DecayConfig::default());
    assert!(
        close(seen.low.t60_s, 2.0, 0.1) && close(seen.low.t30_s, 2.0, 0.1),
        "{seen:?}"
    );
    assert!(
        close(seen.high.t60_s, 0.5, 0.03) && close(seen.high.t20_s, 0.5, 0.03),
        "{seen:?}"
    );
    assert!(close(seen.tilt_ratio, 0.25, 0.03), "{seen:?}");
    assert!(
        seen.overall.t60_s > 0.5 && seen.overall.t60_s < 2.1,
        "{seen:?}"
    );
    assert!(
        seen.high.reached_db < -60.0 && close(seen.low.reached_db, -45.0, 3.0),
        "{seen:?}"
    );

    // A click in the high band, gone within one analysis hop, is a very short
    // decay and not an unmeasured one.
    let click: Vec<f32> = ringing(1.5, &[(220.0, 0.3, 2.0)])
        .into_iter()
        .enumerate()
        .map(|(i, x)| {
            x + if i < 96 {
                (0.2 * (TAU * 4000.0 * seconds_of(i)).sin()) as f32
            } else {
                0.0
            }
        })
        .collect();
    let seen = analyze_decay(&click, SR, &DecayConfig::default());
    assert!(seen.high.t60_s < 0.1 && seen.tilt_ratio < 0.05, "{seen:?}");

    // Every band dying together is a gain envelope, not a string.
    let faded = ringing(1.5, &[(220.0, 0.3, 0.8), (3960.0, 0.1, 0.8)]);
    assert!(close(
        analyze_decay(&faded, SR, &DecayConfig::default()).tilt_ratio,
        1.0,
        0.05
    ));

    // A band that falls too little to fit a slope over 20 dB reports what it has.
    let brief = analyze_decay(
        &ringing(0.3, &[(220.0, 0.3, 2.0)]),
        SR,
        &DecayConfig::default(),
    );
    assert!(
        brief.low.t20_s.is_nan() && close(brief.low.t60_s, 2.0, 0.4),
        "{brief:?}"
    );
    assert!(
        brief.high.t60_s.is_nan() && brief.tilt_ratio.is_nan(),
        "{brief:?}"
    );

    // A held tone does not decay.
    let held = analyze_decay(&saw_tone(220.0, 1.0, 0.2), SR, &DecayConfig::default());
    assert!(
        held.overall.t20_s.is_nan() && (held.overall.t60_s.is_nan() || held.overall.t60_s >= 60.0),
        "{held:?}"
    );
}

#[test]
fn directional_width_separates_low_coherence_from_high_decorrelation() {
    let len = frames(SR, 1.0);
    let mono = white(50, len, 0.2);
    let same = analyze_directional_width(&mono, &mono, SR);
    assert!(
        same.low_coherence > 0.999 && same.high_correlation > 0.999 && same.high_coherence > 0.999
    );

    // What a body does: one source for the lows, a different mix of modes at
    // each ear above.
    let lows = {
        let (mut a, mut b) = (
            Biquad::low_pass(SR, 200.0, 0.7),
            Biquad::low_pass(SR, 200.0, 0.7),
        );
        white(51, len, 1.0)
            .into_iter()
            .map(|x| b.process(a.process(f64::from(x))))
            .collect::<Vec<f64>>()
    };
    let highs = |seed: u64| -> Vec<f64> {
        let (mut a, mut b) = (
            Biquad::band_pass(SR, 3000.0, 0.7),
            Biquad::band_pass(SR, 3000.0, 0.7),
        );
        white(seed, len, 0.3)
            .into_iter()
            .map(|x| b.process(a.process(f64::from(x))))
            .collect()
    };
    let channel = |seed: u64| -> Vec<f32> {
        lows.iter()
            .zip(highs(seed))
            .map(|(l, h)| (l + h) as f32)
            .collect()
    };
    let wide = analyze_directional_width(&channel(52), &channel(53), SR);
    assert!(wide.low_coherence > 0.9, "{wide:?}");
    assert!(
        wide.high_correlation.abs() < 0.15 && wide.high_coherence < 0.4,
        "{wide:?}"
    );

    // A delay between the channels decorrelates the highs sample for sample
    // but leaves them coherent: one source, heard twice.
    let late: Vec<f32> = (0..len)
        .map(|i| if i < 9 { 0.0 } else { mono[i - 9] })
        .collect();
    let delayed = analyze_directional_width(&mono, &late, SR);
    assert!(
        delayed.high_correlation.abs() < 0.4 && delayed.high_coherence > 0.95,
        "{delayed:?}"
    );

    let silent = analyze_directional_width(&vec![0.0; len], &vec![0.0; len], SR);
    assert!(silent.low_coherence.is_nan() && silent.high_correlation.is_nan());
}

/// Ten partials following `hz(t)` with gain `gain(t)`, phase continuous.
fn gliding(seconds: f64, hz: impl Fn(f64) -> f64, gain: impl Fn(f64) -> f64) -> Vec<f32> {
    let mut cycles = 0.0f64;
    (0..frames(SR, seconds))
        .map(|i| {
            let t = seconds_of(i);
            cycles += hz(t) / f64::from(SR);
            (1..=10)
                .map(|k| gain(t) * 0.1 / k as f64 * (TAU * k as f64 * cycles).sin())
                .sum::<f64>() as f32
        })
        .collect()
}

#[test]
fn transitions_time_the_pitch_and_weigh_the_level() {
    let (from, to, at) = (440.0, 493.88, 0.6);
    let config = TransitionConfig::default();
    // A finger coming down: the pitch is the new one at once.
    let clean = gliding(1.0, |t| if t < at { from } else { to }, |_| 1.0);
    let seen = analyze_transition(&clean, SR, at, from, to, &config);
    assert!(
        seen.pitch_settle_ms <= 6.0 && seen.intermediate_pitch_ms <= 3.0,
        "{seen:?}"
    );
    assert!(
        seen.amplitude_dip_db > -1.5 && seen.amplitude_overshoot_db < 1.5,
        "{seen:?}"
    );

    // A portamento over 48 ms that nobody asked for.
    for glide in [0.024, 0.048, 0.096] {
        let smeared = gliding(
            1.0,
            |t| from * (to / from).powf(((t - at) / glide).clamp(0.0, 1.0)),
            |_| 1.0,
        );
        let seen = analyze_transition(&smeared, SR, at, from, to, &config);
        let (ms, arrives) = (1000.0 * glide, 1000.0 * glide * (1.0 - 10.0 / 200.0));
        assert!(
            seen.pitch_settle_ms > 0.7 * arrives && seen.pitch_settle_ms < ms + 8.0,
            "{ms}: {seen:?}"
        );
        assert!(
            seen.intermediate_pitch_ms > 0.4 * ms && seen.intermediate_pitch_ms < ms + 8.0,
            "{ms}: {seen:?}"
        );
    }

    // The new note never comes.
    let stuck = analyze_transition(&gliding(1.0, |_| from, |_| 1.0), SR, at, from, to, &config);
    assert!(stuck.pitch_settle_ms.is_nan(), "{stuck:?}");

    // A new stroke on the same note: a 20 dB hole for 30 ms, then an accent.
    let rebowed = gliding(
        1.0,
        |_| from,
        |t| match t - at {
            d if d < 0.0 => 1.0,
            d if d < 0.03 => 0.1,
            d if d < 0.09 => 1.5,
            _ => 1.0,
        },
    );
    let seen = analyze_transition(&rebowed, SR, at, from, from, &config);
    assert!(close(seen.amplitude_dip_db, -20.0, 1.5), "{seen:?}");
    assert!(close(seen.amplitude_overshoot_db, 3.5, 1.0), "{seen:?}");
    let seamless = analyze_transition(
        &gliding(1.0, |_| from, |_| 1.0),
        SR,
        at,
        from,
        from,
        &config,
    );
    assert!(
        seamless.amplitude_dip_db > -1.0 && seamless.pitch_settle_ms == 0.0,
        "{seamless:?}"
    );
}

#[test]
fn sympathetic_ring_and_control_response() {
    let at = 0.6;
    let released = |t60: f64| {
        gliding(
            1.0,
            |_| 220.0,
            |t| {
                if t < at {
                    1.0
                } else {
                    10f64.powf(-3.0 * (t - at) / t60)
                }
            },
        )
    };
    let seen = analyze_sympathetic_contrast(&released(1.0), &released(0.1), SR, at);
    // 150 to 350 ms into a 60 dB per second decay.
    assert!(close(seen.open_ring_db, -14.5, 1.5), "{seen:?}");
    assert!(
        seen.stopped_ring_db < -90.0
            && close(
                seen.contrast_db,
                seen.open_ring_db - seen.stopped_ring_db,
                1e-9
            )
    );
    let alike = analyze_sympathetic_contrast(&released(0.3), &released(0.3), SR, at);
    assert!(alike.contrast_db == 0.0, "{alike:?}");

    let soft = harmonic_tone(220.0, 0.4, 30, |k| 0.1 / (k * k) as f64);
    let hard = harmonic_tone(220.0, 0.4, 30, |k| 0.2 / k as f64);
    let seen = analyze_control_response(&soft, &hard, SR);
    assert!(
        close(
            seen.level_span_db,
            amplitude_db(rms(&hard) / rms(&soft)),
            1e-9
        ) && seen.level_span_db > 6.0
    );
    assert!(seen.centroid_ratio > 2.0, "{seen:?}");
    let same = analyze_control_response(&hard, &hard, SR);
    assert!(same.level_span_db == 0.0 && same.centroid_ratio == 1.0);
}

const STRING_HZ: f64 = 200.0;
const FORCE_SR: u32 = 16_000;

/// Half a second of a bridge-force-like waveform built from flyback ramps.
fn bridge_wave(mut shape: impl FnMut(usize) -> f64) -> Vec<f32> {
    (0..8000).map(|i| shape(i) as f32).collect()
}

fn force_ramp(hz: f64, phase: f64, i: usize) -> f64 {
    2.0 * (hz * i as f64 / f64::from(FORCE_SR) + phase).fract() - 1.0
}

fn helmholtz() -> Vec<f32> {
    bridge_wave(|i| force_ramp(STRING_HZ, 0.0, i))
}

fn double_slip() -> Vec<f32> {
    bridge_wave(|i| 0.55 * force_ramp(STRING_HZ, 0.0, i) + 0.45 * force_ramp(STRING_HZ, 0.45, i))
}

fn scratch() -> Vec<f32> {
    let mut rng = Xorshift::new(77);
    bridge_wave(|_| rng.next())
}

#[test]
fn regimes_are_told_apart() {
    let classifier = RegimeClassifier::bridge_force(FORCE_SR, STRING_HZ, 1e-3);
    let seen = classifier.classify(&helmholtz());
    assert_eq!(seen.regime, BowRegime::Helmholtz, "{seen:?}");
    // Sixteen periods are looked at; a slip on the edge is not counted.
    assert!(
        close(seen.slips_per_period, 1.0, 0.07) && close(seen.period_ratio, 1.0, 0.01),
        "{seen:?}"
    );
    assert!(
        seen.clarity > 0.98 && close(seen.rms, 1.0 / 3f64.sqrt(), 0.01),
        "{seen:?}"
    );

    let seen = classifier.classify(&double_slip());
    assert_eq!(seen.regime, BowRegime::MultipleSlip, "{seen:?}");
    assert!(close(seen.slips_per_period, 2.0, 0.13), "{seen:?}");

    let seen = classifier.classify(&scratch());
    assert_eq!(seen.regime, BowRegime::Raucous, "{seen:?}");
    assert!(seen.period_ratio.is_nan(), "{seen:?}");

    assert_eq!(classifier.classify(&[0.0; 8000]).regime, BowRegime::Silent);
    assert_eq!(
        classifier
            .classify(&bridge_wave(|i| 1e-4 * force_ramp(STRING_HZ, 0.0, i)))
            .regime,
        BowRegime::Silent
    );

    // An octave under the string, and the string's period doubled.
    let seen = classifier.classify(&bridge_wave(|i| force_ramp(0.5 * STRING_HZ, 0.0, i)));
    assert_eq!(seen.regime, BowRegime::Subharmonic, "{seen:?}");
    assert!(close(seen.period_ratio, 2.0, 0.02), "{seen:?}");
    let alternating = bridge_wave(|i| {
        let period = (STRING_HZ * i as f64 / f64::from(FORCE_SR)) as usize;
        if period.is_multiple_of(2) {
            force_ramp(STRING_HZ, 0.0, i)
        } else {
            0.5 * force_ramp(STRING_HZ, 0.0, i)
        }
    });
    assert_eq!(
        classifier.classify(&alternating).regime,
        BowRegime::Subharmonic
    );

    // An octave over it is the string split in two: two slips per period.
    let seen = classifier.classify(&bridge_wave(|i| force_ramp(2.0 * STRING_HZ, 0.0, i)));
    assert_eq!(seen.regime, BowRegime::MultipleSlip, "{seen:?}");

    // Heavy bowing flattens the note a little; it is still the note. A mean
    // force on the bridge is not part of the motion.
    for (detune, offset) in [(0.96, 0.0), (1.03, 0.0), (1.0, 5.0), (1.0, -5.0)] {
        let seen = classifier.classify(&bridge_wave(|i| {
            offset + force_ramp(detune * STRING_HZ, 0.0, i)
        }));
        assert_eq!(
            seen.regime,
            BowRegime::Helmholtz,
            "{detune} {offset}: {seen:?}"
        );
    }
    // A falling ramp is the same motion bowed the other way.
    let seen = classifier.classify(&bridge_wave(|i| -force_ramp(STRING_HZ, 0.0, i)));
    assert_eq!(seen.regime, BowRegime::Helmholtz, "{seen:?}");

    // Radiated audio does not show its slips.
    let by_ear = RegimeClassifier::audio(FORCE_SR, STRING_HZ, 1e-3);
    let seen = by_ear.classify(&double_slip());
    assert!(
        seen.regime == BowRegime::Helmholtz && seen.slips_per_period.is_nan(),
        "{seen:?}"
    );
    assert_eq!(by_ear.classify(&scratch()).regime, BowRegime::Raucous);
}

/// A string whose playable band runs from `0.001 / beta^2` to `0.05 / beta`.
fn schelleng_model(point: BowSweepPoint) -> Vec<f32> {
    let beta = point.bow_position;
    if point.bow_force > 1.0001 * 0.05 / beta {
        scratch()
    } else if point.bow_force < 0.9999 * 0.001 / (beta * beta) {
        double_slip()
    } else {
        helmholtz()
    }
}

#[test]
fn schelleng_scan_recovers_a_known_wedge() {
    let scanner = SchellengScanner {
        bow_positions: vec![0.05, 0.1, 0.2],
        bow_forces: (0..9).map(|i| 0.0125 * 2f64.powi(i)).collect(),
        bow_speed: 0.2,
        settle_s: 0.1,
        classifier: RegimeClassifier::bridge_force(FORCE_SR, STRING_HZ, 1e-3),
    };
    let map = scanner.scan(schelleng_model);
    assert_eq!(map.cells.len(), 27);
    assert_eq!(
        map.force_bounds(),
        vec![Some((0.4, 0.8)), Some((0.1, 0.4)), Some((0.025, 0.2))]
    );
    assert!(map.dead_positions().is_empty());
    assert_eq!(
        (
            map.count(BowRegime::Helmholtz),
            map.count(BowRegime::MultipleSlip),
            map.count(BowRegime::Raucous)
        ),
        (9, 9, 9)
    );
    assert_eq!(
        map.count(BowRegime::Silent) + map.count(BowRegime::Subharmonic),
        0
    );
    assert!(close(map.playable_fraction(), 1.0 / 3.0, 1e-12));
    assert_eq!(map.regime(0, 4), BowRegime::MultipleSlip);
    assert_eq!(map.regime(0, 5), BowRegime::Helmholtz);
    assert_eq!(map.regime(0, 7), BowRegime::Raucous);
    assert!(
        close(map.max_force_slope(), -1.0, 1e-9),
        "{}",
        map.max_force_slope()
    );
    assert!(
        close(map.min_force_slope(), -2.0, 1e-9),
        "{}",
        map.min_force_slope()
    );
    // Nine cells, each an octave of force by an octave of position.
    let octave = 2f64.log10();
    assert!(
        close(map.wedge_area_decades(), 9.0 * octave * octave, 1e-9),
        "{}",
        map.wedge_area_decades()
    );

    // The scan hands the model its own grid.
    let echoed = scanner.scan(|point| {
        assert!(point.bow_speed == 0.2 && point.bow_accel == 0.0);
        assert!(scanner.bow_positions.contains(&point.bow_position));
        assert!(scanner.bow_forces.contains(&point.bow_force));
        helmholtz()
    });
    assert_eq!(echoed.playable_fraction(), 1.0);

    // So near the bridge that the least force is over the most: no note there.
    let near = SchellengScanner {
        bow_positions: vec![0.01, 0.1],
        ..scanner.clone()
    };
    let map = near.scan(schelleng_model);
    assert_eq!(map.dead_positions(), vec![0.01]);
    assert_eq!(map.force_bounds()[0], None);
    assert!(map.max_force_slope().is_nan() && map.min_force_slope().is_nan());

    // A render shorter than the settling time is silence, not a panic.
    let short = scanner.scan(|_| vec![0.5; 100]);
    assert_eq!(short.count(BowRegime::Silent), 27);
}

/// A stroke that first slips at `first_ms`, slips off the beat for
/// `transient_ms`, then settles into one slip per period (or never does).
/// Until the first slip the bridge force climbs as the bow drags the string
/// aside (`dragging`), or nothing is heard.
fn onset_model(first_ms: f64, transient_ms: Option<f64>, dragging: bool) -> Vec<f32> {
    let first = first_ms / 1000.0;
    let mut cycles = 0.0f64;
    (0..9600)
        .map(|i| {
            let t = i as f64 / f64::from(FORCE_SR);
            if t < first {
                return if dragging { (t / first) as f32 } else { 0.0 };
            }
            let settled = transient_ms.is_some_and(|ms| t >= first + ms / 1000.0);
            cycles += if settled { STRING_HZ } else { 1.37 * STRING_HZ } / f64::from(FORCE_SR);
            (1.0 - 2.0 * cycles.fract()) as f32
        })
        .collect()
}

fn guettler_model(point: BowSweepPoint, dragging: bool) -> Vec<f32> {
    let ratio = point.bow_force / point.bow_accel;
    let transient = if ratio == 1.0 {
        Some(20.0)
    } else if ratio == 2.0 || ratio == 0.5 {
        Some(80.0)
    } else {
        None
    };
    onset_model(10.0 * point.bow_force, transient, dragging)
}

#[test]
fn guettler_scan_times_known_onsets() {
    for detector in [
        OnsetDetector::SlipIntervals,
        OnsetDetector::Periodicity { clarity: 0.92 },
    ] {
        let scanner = GuettlerScanner {
            bow_position: 0.1,
            bow_accels: vec![1.0, 2.0, 4.0],
            bow_forces: vec![1.0, 2.0, 4.0],
            bow_speed: 0.2,
            sample_rate: FORCE_SR,
            f0_hz: STRING_HZ,
            detector,
            acceptable_ms: 50.0,
        };
        let dragging = detector == OnsetDetector::SlipIntervals;
        let map = scanner.scan(|point| guettler_model(point, dragging));
        let picture = format!("{detector:?} {:?}", map.onsets);
        for accel in 0..3 {
            for force in 0..3 {
                let seen = map.onset(accel, force);
                let ratio = map.bow_forces[force] / map.bow_accels[accel];
                assert!(
                    close(seen.first_slip_ms, 10.0 * map.bow_forces[force], 8.0),
                    "{picture}"
                );
                if ratio == 1.0 {
                    assert!(close(seen.pre_helmholtz_ms, 20.0, 12.0), "{picture}");
                } else if ratio == 2.0 || ratio == 0.5 {
                    assert!(close(seen.pre_helmholtz_ms, 80.0, 12.0), "{picture}");
                } else {
                    assert!(seen.pre_helmholtz_ms.is_nan(), "{picture}");
                }
                assert_eq!(map.is_acceptable(accel, force), accel == force, "{picture}");
            }
        }
        assert!(close(map.acceptable_fraction(), 1.0 / 3.0, 1e-12));
        let octave = 2f64.log10();
        assert!(close(
            map.acceptable_area_decades(),
            3.0 * octave * octave,
            1e-9
        ));
        let spread = map.pre_helmholtz_distribution();
        assert!(close(spread.never_fraction, 2.0 / 9.0, 1e-12), "{spread:?}");
        assert!(
            close(spread.median_ms, 80.0, 12.0) && close(spread.p90_ms, 80.0, 12.0),
            "{spread:?}"
        );
    }
}

#[test]
fn battery_orders_its_gestures_and_measures_what_it_renders() {
    let battery = StringBattery::violin(SR);
    let gestures = battery.gestures();
    assert!(matches!(gestures[0], ProbeGesture::Sustain { midi, .. } if midi == 69.0));
    assert!(matches!(gestures[4], ProbeGesture::Pluck { midi, .. } if midi == 55.0));
    assert!(
        matches!(gestures[5], ProbeGesture::Slur { from_midi, to_midi, .. } if from_midi == 69.0 && to_midi == 71.0)
    );
    assert!(matches!(gestures[12], ProbeGesture::NoiseFree { midi, .. } if midi == 100.0));
    for (i, a) in gestures.iter().enumerate() {
        assert!(
            gestures[i + 1..].iter().all(|b| a != b),
            "gesture {i} is rendered twice"
        );
    }
    assert!(close(midi_hz(69.0), 440.0, 1e-12) && close(midi_hz(57.0), 220.0, 1e-9));
    assert!(close(midi_hz(StringBattery::cello(SR).midi), 146.83, 0.01));

    // The probe set holds each render under the gesture that asked for it.
    struct Tagged;
    impl StringUnderTest for Tagged {
        fn render(&self, gesture: &ProbeGesture, sample_rate: u32) -> StereoSignal {
            let tag = StringBattery::violin(sample_rate)
                .gestures()
                .iter()
                .position(|g| g == gesture)
                .unwrap() as f32;
            (vec![tag], vec![-tag])
        }
    }
    let set = battery.capture(&Tagged);
    let order = [
        &set.sustain,
        &set.vibrato,
        &set.accent,
        &set.strikes,
        &set.pluck,
        &set.slur,
        &set.rebow,
        &set.release_open,
        &set.release_stopped,
        &set.force_light,
        &set.force_heavy,
        &set.ponticello,
        &set.high,
    ];
    for (i, render) in order.into_iter().enumerate() {
        assert_eq!(render, &(vec![i as f32], vec![-(i as f32)]));
    }
    // Renders too short to measure give undefined measurements, not a panic,
    // and undefined measurements fail.
    let report = StringGateSuite::solo_grade().evaluate("stub", &set.measure());
    assert!(!report.all_solo_targets_passed());
    assert!(report.fails("strings.pitch.error_cents") && report.fails("strings.decay.tilt_ratio"));
}

#[test]
fn negative_controls_are_rejected_each_by_its_own_gate() {
    let verdicts = verify_negative_controls(SR);
    assert_eq!(
        verdicts.iter().map(|v| v.control).collect::<Vec<_>>(),
        NegativeControl::ALL
    );
    for verdict in &verdicts {
        assert!(
            verdict.rejected,
            "{:?} passed for a string",
            verdict.control
        );
        assert!(
            verdict.signature_rejected
                && verdict
                    .failed_gates
                    .contains(&verdict.control.signature_gate()),
            "{:?} got past {}: {:?}",
            verdict.control,
            verdict.control.signature_gate(),
            verdict.failed_gates
        );
    }
    let by = |control: NegativeControl| {
        &verdicts
            .iter()
            .find(|v| v.control == control)
            .unwrap()
            .measurements
    };

    // Each impostor is what it claims to be, so each is caught for the right
    // reason: the equalized sawtooth plays in tune with a level LFO that moves
    // every partial alike ...
    let saw = by(NegativeControl::EqualizedSawtooth);
    assert!(
        saw.harmonics.f0.clarity > 0.99 && saw.pitch_error_cents.abs() < 3.0,
        "{saw:?}"
    );
    assert!(
        saw.vibrato.extent_cents_pp > 10.0 && saw.vibrato.am_depth_sd_db < 1.0,
        "{saw:?}"
    );
    assert!(
        saw.vibrato.am_phase_dispersion_deg < 30.0 && saw.noise.synchrony.is_nan(),
        "{saw:?}"
    );
    // ... the hiss is there and has nothing to do with the period ...
    let hiss = by(NegativeControl::SawtoothWithHiss);
    assert!(
        hiss.noise.synchrony < 0.1 && hiss.noise.residual_db > -60.0,
        "{hiss:?}"
    );
    assert!(
        hiss.harmonics.hnr_db < saw.harmonics.hnr_db - 10.0,
        "{hiss:?}"
    );
    // ... the restarted loop repeats itself to the last bit ...
    let restarted = by(NegativeControl::ColdRestartOscillator);
    assert!(
        restarted.repeatability.waveform_null_db <= -200.0,
        "{restarted:?}"
    );
    assert!(
        restarted.repeatability.min_envelope_correlation > 0.999_999,
        "{restarted:?}"
    );
    // ... and the noise has a level and an envelope but no note.
    let noise = by(NegativeControl::PitchlessNoise);
    assert!(
        noise.harmonics.f0.clarity < 0.5 && noise.harmonics.level_dbfs > -40.0,
        "{noise:?}"
    );

    // Asked for a noise-free note, the hiss control switches its hiss off and
    // is the bare sawtooth; the band-limiting of both leaves folded partials
    // far above the solo-grade floor, which is one more thing they fail.
    assert_eq!(hiss.alias, saw.alias);
    assert!(saw.alias.inharmonic_floor_db > -70.0, "{:?}", saw.alias);

    // The same seed is the same signal.
    let gesture = StringBattery::violin(SR).gestures()[1];
    for control in NegativeControl::ALL {
        let a = NegativeControls { seed: 4 }.render(control, &gesture, SR);
        assert_eq!(
            a,
            NegativeControls { seed: 4 }
                .instrument(control)
                .render(&gesture, SR)
        );
        assert_eq!(a.0.len(), frames(SR, 2.4));
        assert!(a.0.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
    }
}

/// The equalized sawtooth's measurements moved inside every solo-grade bound.
fn passing_report() -> StringTruthReport {
    let mut r = StringBattery::violin(SR)
        .capture(&NegativeControls { seed: 1 }.instrument(NegativeControl::EqualizedSawtooth))
        .measure();
    r.alias.inharmonic_floor_db = -80.0;
    r.harmonics.f0.clarity = 0.99;
    r.harmonics.f0.hz = 440.0;
    r.pitch_error_cents = 1.0;
    r.harmonics.centroid_hz = 1500.0;
    r.harmonics.h1_dominance_db = 3.0;
    r.harmonics.hnr_db = 30.0;
    r.harmonics.odd_even_db = 2.0;
    r.noise.synchrony = 0.5;
    r.onset.dead_time_ms = 5.0;
    r.onset.pre_helmholtz_ms = 30.0;
    r.accent.attack_peak_vs_sustain_db = 3.0;
    r.repeatability.waveform_null_db = -20.0;
    r.repeatability.mean_envelope_correlation = 0.98;
    r.vibrato.mean_swing_db = 5.0;
    r.vibrato.am_depth_sd_db = 3.0;
    r.vibrato.am_phase_dispersion_deg = 80.0;
    r.decay.overall.t60_s = 2.0;
    r.decay.tilt_ratio = 0.2;
    r.width.low_coherence = 0.97;
    r.width.high_correlation = 0.3;
    r.slur.pitch_settle_ms = 4.0;
    r.slur.intermediate_pitch_ms = 0.0;
    r.rebow.amplitude_dip_db = -6.0;
    r.sympathetic.contrast_db = 12.0;
    r.bow_force.centroid_ratio = 1.6;
    r.ponticello.f0.clarity = 0.95;
    r.ponticello.level_db_re_ordinario = -6.0;
    r
}

#[test]
fn gate_suite_judges_every_check_once() {
    let suite = StringGateSuite::solo_grade();
    let ids: Vec<&str> = suite.checks.iter().map(|c| c.gate_id).collect();
    assert_eq!(ids.len(), 27);
    for (i, id) in ids.iter().enumerate() {
        assert!(
            id.starts_with("strings.") && !ids[i + 1..].contains(id),
            "{id}"
        );
    }
    for control in NegativeControl::ALL {
        assert!(ids.contains(&control.signature_gate()));
    }
    for layer in [
        VerificationLayer::V0,
        VerificationLayer::V1,
        VerificationLayer::V2,
    ] {
        assert!(suite.checks.iter().any(|c| c.layer == layer));
    }

    let good = passing_report();
    let report = suite.evaluate("violin", &good);
    assert!(report.all_solo_targets_passed(), "{:?}", report.failed());
    assert_eq!(report.metrics().len(), 27);
    for (check, metric) in suite.checks.iter().zip(report.metrics()) {
        assert_eq!(
            (metric.gate_id.as_str(), metric.target.as_str()),
            (check.gate_id, "violin")
        );
        assert_eq!(
            metric.threshold,
            Some(check.bound.nearest_limit(metric.value))
        );
        assert_eq!(metric.value, (check.measure)(&good));
        assert_eq!(metric.severity, GateSeverity::Pass);
    }

    // Each check reads its own measurement: pushing one out fails that check
    // and no other.
    type Spoil = fn(&mut StringTruthReport);
    let spoil: [(&str, Spoil); 27] = [
        ("strings.alias.inharmonic_floor_db", |r| {
            r.alias.inharmonic_floor_db = -60.0
        }),
        ("strings.pitch.clarity", |r| r.harmonics.f0.clarity = 0.9),
        ("strings.pitch.error_cents", |r| r.pitch_error_cents = -11.0),
        ("strings.spectrum.centroid_ratio", |r| {
            r.harmonics.centroid_hz = 527.0
        }),
        ("strings.spectrum.h1_dominance_db", |r| {
            r.harmonics.h1_dominance_db = 17.0
        }),
        ("strings.noise.synchrony", |r| r.noise.synchrony = f64::NAN),
        ("strings.onset.dead_time_ms", |r| {
            r.onset.dead_time_ms = 35.0
        }),
        ("strings.onset.pre_helmholtz_ms", |r| {
            r.onset.pre_helmholtz_ms = f64::NAN
        }),
        ("strings.accent.peak_vs_sustain_db", |r| {
            r.accent.attack_peak_vs_sustain_db = -5.0
        }),
        ("strings.attack.waveform_null_db", |r| {
            r.repeatability.waveform_null_db = DB_FLOOR
        }),
        ("strings.vibrato.mean_swing_db", |r| {
            r.vibrato.mean_swing_db = 1.9
        }),
        ("strings.vibrato.am_depth_sd_db", |r| {
            r.vibrato.am_depth_sd_db = 0.2
        }),
        ("strings.vibrato.am_phase_dispersion_deg", |r| {
            r.vibrato.am_phase_dispersion_deg = 8.0
        }),
        ("strings.decay.t60_s", |r| {
            r.decay.overall.t60_s = f64::INFINITY
        }),
        ("strings.decay.tilt_ratio", |r| r.decay.tilt_ratio = 1.0),
        ("strings.width.low_coherence", |r| {
            r.width.low_coherence = 0.5
        }),
        ("strings.width.high_correlation", |r| {
            r.width.high_correlation = 1.0
        }),
        ("strings.slur.pitch_settle_ms", |r| {
            r.slur.pitch_settle_ms = 38.0
        }),
        ("strings.slur.intermediate_pitch_ms", |r| {
            r.slur.intermediate_pitch_ms = 38.0
        }),
        ("strings.rebow.amplitude_dip_db", |r| {
            r.rebow.amplitude_dip_db = -15.0
        }),
        ("strings.sympathetic.contrast_db", |r| {
            r.sympathetic.contrast_db = -1.0
        }),
        ("strings.force.centroid_ratio", |r| {
            r.bow_force.centroid_ratio = 1.1
        }),
        ("strings.ponticello.clarity", |r| {
            r.ponticello.f0.clarity = 0.04
        }),
        ("strings.ponticello.level_db", |r| {
            r.ponticello.level_db_re_ordinario = -32.0
        }),
        ("strings.noise.hnr_db", |r| r.harmonics.hnr_db = 66.0),
        ("strings.attack.envelope_correlation", |r| {
            r.repeatability.mean_envelope_correlation = 1.0
        }),
        ("strings.spectrum.odd_even_db", |r| {
            r.harmonics.odd_even_db = 15.0
        }),
    ];
    for ((id, spoil), check) in spoil.into_iter().zip(&suite.checks) {
        assert_eq!(id, check.gate_id);
        let mut bad = good;
        spoil(&mut bad);
        let report = suite.evaluate("violin", &bad);
        let failed: Vec<&str> = report.failed().iter().map(|m| m.gate_id.as_str()).collect();
        assert_eq!(failed, [id]);
        assert!(report.fails(id) && !report.all_solo_targets_passed());
        for layer in [
            VerificationLayer::V0,
            VerificationLayer::V1,
            VerificationLayer::V2,
        ] {
            assert_eq!(report.layer_passed(layer), layer != check.layer, "{id}");
        }
        let value = report.metric(id).unwrap().value;
        assert!(value.is_nan() || !check.bound.admits(value), "{id}");
    }
    assert!(
        report.metric("strings.no_such_gate").is_none() && !report.fails("strings.no_such_gate")
    );
}
