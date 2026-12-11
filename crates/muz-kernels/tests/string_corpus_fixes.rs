//! Focused regression tests for string corpus calibration, HF residual FIR
//! cleanliness, Bridge-Hill ensemble decorrelation, and high-position
//! torsional/finger-pad damping.

use std::f64::consts::TAU;

use muz_kernels::string_instrument::{
    Diagnostics, DirectionalCorpus, FrictionLawKind, FrictionParams, InstrumentCalibration,
    MusicalIntent, PhysicalString, PlayerConfig, PlayerInstrument, QualityTier, StringFamily,
    calibration::{RADIATION_SPLIT_HZ, family_strings, midi_hz},
    waveguide::StringDrive,
};
use rustfft::{FftPlanner, num_complex::Complex64};

const SR: u32 = 48_000;
const SR_F: f64 = 48_000.0;

fn rms(xs: &[f32]) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    let sum: f64 = xs.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    (sum / xs.len() as f64).sqrt()
}

fn fft_real(signal: &[f64], n: usize) -> Vec<Complex64> {
    let mut buf = vec![Complex64::new(0.0, 0.0); n];
    for (i, &x) in signal.iter().take(n).enumerate() {
        buf[i] = Complex64::new(x, 0.0);
    }
    let mut planner = FftPlanner::<f64>::new();
    planner.plan_fft_forward(n).process(&mut buf);
    buf
}

fn third_octave_rms(spec: &[Complex64], sr: f64, fc_hz: f64) -> f64 {
    let n = spec.len();
    let df = sr / n as f64;
    let half = 2f64.powf(1.0 / 6.0);
    let lo = ((fc_hz / half / df).floor() as usize).max(1);
    let hi = ((fc_hz * half / df).ceil() as usize).min(n / 2);
    let sum: f64 = (lo..=hi).map(|k| spec[k].norm_sqr()).sum();
    (sum / (hi - lo + 1).max(1) as f64).sqrt()
}

fn measure_f0_hz(sig: &[f32], target_hz: f64, sr: f64) -> f64 {
    let min_lag = ((sr / (target_hz * 1.35)).floor() as usize).max(8);
    let max_lag = ((sr / (target_hz * 0.70)).ceil() as usize).min(sig.len() / 2 - 2);
    let win = sig.len() - max_lag - 2;
    let mut best_lag = min_lag;
    let mut best_err = f64::INFINITY;
    let mut errs = vec![0.0_f64; max_lag + 2];

    for lag in min_lag..=max_lag {
        let mut diff = 0.0_f64;
        let mut norm = 0.0_f64;
        for i in 0..win {
            let a = f64::from(sig[i]);
            let b = f64::from(sig[i + lag]);
            let d = a - b;
            diff += d * d;
            norm += a * a + b * b;
        }
        let e = if norm > 1e-12 { diff / norm } else { 1.0 };
        errs[lag] = e;
        if e < best_err {
            best_err = e;
            best_lag = lag;
        }
    }
    let refined = if best_lag > min_lag && best_lag < max_lag {
        let y0 = errs[best_lag - 1];
        let y1 = errs[best_lag];
        let y2 = errs[best_lag + 1];
        let denom = y0 - 2.0 * y1 + y2;
        if denom.abs() > 1e-12 {
            best_lag as f64 + 0.5 * (y0 - y2) / denom
        } else {
            best_lag as f64
        }
    } else {
        best_lag as f64
    };
    sr / refined
}

fn render_solo_note(
    family: StringFamily,
    seed: u64,
    midi: f64,
    dynamic: f64,
    seconds: f64,
) -> (Vec<f32>, Vec<f32>) {
    let mut player = PlayerInstrument::new(PlayerConfig {
        instrument_seed: seed,
        ..PlayerConfig::new(family, QualityTier::Standard, SR)
    });
    player.set_intent(MusicalIntent {
        dynamic: dynamic as f32,
        vibrato_depth: 0.0,
        ..MusicalIntent::default()
    });
    player.set_humanize(0.0);
    player.bow_note(midi, None);
    let frames = (seconds * SR_F).round() as usize;
    let mut left = vec![0.0f32; frames];
    let mut right = vec![0.0f32; frames];
    let mut at = 0;
    while at < frames {
        let end = (at + 256).min(frames);
        player.process(&mut left[at..end], &mut right[at..end]);
        at = end;
    }
    assert_eq!(player.diagnostics(), Diagnostics::default());
    (left, right)
}

#[test]
fn residual_fir_onset_zero_and_strictly_causal_group_delay() {
    for family in StringFamily::ALL {
        for tier in QualityTier::ALL {
            for rate in [44_100.0, 48_000.0, 96_000.0] {
                for seed in [0u64, 1, 7, 42] {
                    let cal = InstrumentCalibration::build(family, tier, seed, false);
                    let [fir_l, fir_r] = cal.residual_fir(rate);
                    assert_eq!(
                        fir_l[0], 0.0,
                        "{family:?} {tier:?} rate={rate} seed={seed}: fir_l[0] != 0"
                    );
                    assert_eq!(
                        fir_r[0], 0.0,
                        "{family:?} {tier:?} rate={rate} seed={seed}: fir_r[0] != 0"
                    );

                    // Compute exact passband energy-weighted group delay:
                    // tau_g(w) = Re(DFT(n * h[n]) / DFT(h[n])) / rate.
                    let n = (fir_l.len() * 4).next_power_of_two();
                    let h: Vec<f64> = fir_l.iter().map(|&x| f64::from(x)).collect();
                    let nh: Vec<f64> = h.iter().enumerate().map(|(i, &x)| i as f64 * x).collect();
                    let spec_h = fft_real(&h, n);
                    let spec_nh = fft_real(&nh, n);
                    let df = rate / n as f64;
                    let lo = ((2_500.0 / df).ceil() as usize).max(1);
                    let hi = ((12_000.0_f64.min(0.45 * rate) / df).floor() as usize).min(n / 2);
                    let mut num = 0.0;
                    let mut den = 0.0;
                    for k in lo..=hi {
                        let p = spec_h[k].norm_sqr();
                        if p > 1e-24 {
                            let gd_samples = (spec_nh[k] * spec_h[k].conj()).re / p;
                            num += p * gd_samples;
                            den += p;
                        }
                    }
                    assert!(den > 1e-12, "{family:?} {tier:?} {seed}: empty HF passband");
                    let mean_gd_ms = 1000.0 * (num / den) / rate;
                    assert!(
                        mean_gd_ms > 0.0,
                        "{family:?} {tier:?} rate={rate} seed={seed}: non-causal group delay {mean_gd_ms:.3} ms"
                    );

                    // For seeded instruments, causal propagation delay keeps the
                    // leading samples strictly zero and yields >= 0.15 ms group delay.
                    if seed != 0 {
                        let first_nz = fir_l.iter().position(|&x| x != 0.0).unwrap_or(fir_l.len());
                        let onset_ms = 1000.0 * first_nz as f64 / rate;
                        assert!(
                            (0.10..=0.90).contains(&onset_ms),
                            "{family:?} {tier:?} rate={rate} seed={seed}: unexpected causal delay {onset_ms:.3} ms"
                        );
                        assert!(
                            mean_gd_ms >= 0.15,
                            "{family:?} {tier:?} rate={rate} seed={seed}: seeded group delay too small {mean_gd_ms:.3} ms"
                        );
                    } else {
                        // Seed 0 ramps cleanly from 0 across the raised-cosine onset.
                        let onset = (6.0 * rate / 48_000.0).round().max(4.0) as usize;
                        assert!(
                            rms(&fir_l[..2]) < rms(&fir_l[2..(onset + 4).min(fir_l.len())]),
                            "{family:?} {tier:?} rate={rate}: onset not smoothly ramped"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn corpus_hf_slope_narrowband_ripple_and_lr_diversity() {
    let n = 4096;
    let df = SR_F / n as f64;
    let half_third = 2f64.powf(1.0 / 6.0);

    for family in StringFamily::ALL {
        for tier in [QualityTier::Standard, QualityTier::Hq] {
            for seed in [0u64, 1, 7, 42] {
                let cal = InstrumentCalibration::build(family, tier, seed, false);
                let [fir_l, fir_r] = cal.residual_fir(SR_F);

                // Verify L/R directional diversity is preserved (not mono clones).
                let (mut ll, mut rr, mut lr) = (0.0, 0.0, 0.0);
                for (&a, &b) in fir_l.iter().zip(&fir_r) {
                    let (a, b) = (f64::from(a), f64::from(b));
                    ll += a * a;
                    rr += b * b;
                    lr += a * b;
                }
                let lr_corr = lr / (ll * rr).sqrt().max(1e-24);
                assert!(
                    lr_corr.abs() < 0.85,
                    "{family:?} {tier:?} seed={seed}: L/R residual too correlated ({lr_corr:.3})"
                );

                // Measure narrowband ripple around the 1/3-octave envelope across 2.5-14 kHz.
                for (ch_name, fir) in [("L", &fir_l), ("R", &fir_r)] {
                    let h: Vec<f64> = fir.iter().map(|&x| f64::from(x)).collect();
                    let spec = fft_real(&h, n);
                    let lo_bin = (2_500.0 / df).ceil() as usize;
                    let hi_bin = (14_000.0 / df).floor() as usize;
                    let mut min_dev_db = f64::INFINITY;
                    let mut max_dev_db = f64::NEG_INFINITY;
                    for k in lo_bin..=hi_bin {
                        let hz = k as f64 * df;
                        let smooth = third_octave_rms(&spec, SR_F, hz);
                        let dev_db = 20.0 * (spec[k].norm().max(1e-12) / smooth.max(1e-12)).log10();
                        min_dev_db = min_dev_db.min(dev_db);
                        max_dev_db = max_dev_db.max(dev_db);
                    }
                    let span_db = max_dev_db - min_dev_db;
                    assert!(
                        span_db <= 8.0,
                        "{family:?} {tier:?} seed={seed} {ch_name}: HF ripple span {span_db:.2} dB (> 8 dB; min={min_dev_db:+.2}, max={max_dev_db:+.2})"
                    );
                    assert!(
                        max_dev_db <= 4.0 && min_dev_db >= -4.5,
                        "{family:?} {tier:?} seed={seed} {ch_name}: HF narrowband deviation out of bounds ({min_dev_db:+.2}..{max_dev_db:+.2} dB)"
                    );
                }

                // Violin 10 kHz vs 2.6 kHz 1/3-octave ratio: -6..-11 dB (not -15..-19 dB).
                if family == StringFamily::Violin {
                    let hl: Vec<f64> = fir_l.iter().map(|&x| f64::from(x)).collect();
                    let hr: Vec<f64> = fir_r.iter().map(|&x| f64::from(x)).collect();
                    let spec_l = fft_real(&hl, n);
                    let spec_r = fft_real(&hr, n);
                    let band_2k6 = (0.5
                        * (third_octave_rms(&spec_l, SR_F, 2_600.0).powi(2)
                            + third_octave_rms(&spec_r, SR_F, 2_600.0).powi(2)))
                    .sqrt();
                    let band_10k = (0.5
                        * (third_octave_rms(&spec_l, SR_F, 10_000.0).powi(2)
                            + third_octave_rms(&spec_r, SR_F, 10_000.0).powi(2)))
                    .sqrt();
                    let ratio_db = 20.0 * (band_10k / band_2k6).log10();
                    assert!(
                        (-11.0..=-5.5).contains(&ratio_db),
                        "Violin {tier:?} seed={seed}: 10kHz/2.6kHz residual ratio {ratio_db:+.2} dB outside [-11, -5.5] dB"
                    );

                    // Verify smooth rolloff above 14 kHz (16 kHz lower than 10 kHz).
                    let band_16k = (0.5
                        * (third_octave_rms(&spec_l, SR_F, 16_000.0).powi(2)
                            + third_octave_rms(&spec_r, SR_F, 16_000.0).powi(2)))
                    .sqrt();
                    assert!(
                        band_16k < band_10k * 0.75,
                        "Violin {tier:?} seed={seed}: expected smooth rolloff above 14 kHz"
                    );
                }
            }
        }
    }

    // Also verify full DirectionalCorpus impulse response stays finite and clean.
    let cal = InstrumentCalibration::build(StringFamily::Violin, QualityTier::Standard, 3, false);
    let mut corpus = DirectionalCorpus::new(&cal, SR_F);
    let mut frames = vec![[0.0; 4]; 1024];
    frames[0] = [0.0, 0.0, 1.0, 0.0];
    let mut out_l = vec![0.0f32; 1024];
    let mut out_r = vec![0.0f32; 1024];
    corpus.process_block(&frames, &mut out_l, &mut out_r);
    assert!(out_l.iter().chain(&out_r).all(|x| x.is_finite()));
    let _ = (RADIATION_SPLIT_HZ, half_third);
}

#[test]
fn ensemble_16_violin_bridge_hill_decorrelation_and_sqrt_n_scaling() {
    // 1. Verify calibration invariants: A0 & low Corpus stay phase-coherent while
    // in-loop Bridge-Hill modes decorrelate in polarity, frequency, Q, and level.
    let nominal =
        InstrumentCalibration::build(StringFamily::Violin, QualityTier::Standard, 0, false);
    let seats: Vec<InstrumentCalibration> = (1u64..=16)
        .map(|s| {
            InstrumentCalibration::build(
                StringFamily::Violin,
                QualityTier::Standard,
                s * 37 + 1,
                false,
            )
        })
        .collect();

    // Index 0 is A0 (271 Hz): must remain strictly phase-coherent (0.0 rad) and tightly clustered.
    for cal in &seats {
        assert_eq!(cal.in_loop[0].rad_phase_l, 0.0);
        assert_eq!(cal.in_loop[0].rad_phase_r, 0.0);
        let a0_shift = (cal.in_loop[0].freq_hz / nominal.in_loop[0].freq_hz - 1.0).abs();
        assert!(a0_shift < 0.025, "A0 shifted too far: {a0_shift}");
    }
    // Low Corpus modes (B1-/B1+, ~477 & ~522 Hz, indices 3 and 4) keep nominal polarity.
    for &idx in &[3usize, 4] {
        for cal in &seats {
            let dp = (cal.in_loop[idx].rad_phase_l - nominal.in_loop[idx].rad_phase_l).abs();
            assert!(dp < 1e-12, "low Corpus mode {idx} polarity flipped: {dp}");
        }
    }
    // Bridge-Hill modes (~2250, ~2620, ~3080 Hz, indices 5, 6, 7) must have both
    // polarities represented and wider frequency spread across 16 instruments.
    for &idx in &[5usize, 6, 7] {
        let mut flipped = 0usize;
        let mut min_f = f64::INFINITY;
        let mut max_f = 0.0f64;
        for cal in &seats {
            let dp = (cal.in_loop[idx].rad_phase_l - nominal.in_loop[idx].rad_phase_l).abs();
            if (dp - std::f64::consts::PI).abs() < 1e-9 {
                flipped += 1;
            }
            min_f = min_f.min(cal.in_loop[idx].freq_hz);
            max_f = max_f.max(cal.in_loop[idx].freq_hz);
        }
        assert!(
            (3..=13).contains(&flipped),
            "Hill mode {idx} polarity not balanced across 16 seeds: {flipped}/16 flipped"
        );
        let rel_span = (max_f - min_f) / nominal.in_loop[idx].freq_hz;
        assert!(
            rel_span > 0.04,
            "Hill mode {idx} frequency spread too narrow: {rel_span:.4}"
        );
    }

    // 2. Render 16 independent violins playing fff sustained A4 (69) with small
    // natural section micro-detune (+/-3 cents) and distinct instrument seeds,
    // verifying 2.0-3.5 kHz inter-player correlation < 0.25 and 2.2-3.1 kHz
    // ensemble RMS scaling near incoherent sqrt(16) = +12.04 dB.
    let n_players = 16usize;
    let seconds = 1.05;
    let steady_start = (0.35 * SR_F) as usize;
    let fft_len = 8_192usize;
    let hop = 4_096usize;
    let frames = 6usize;
    let df = SR_F / fft_len as f64;
    let lo_corr = (2_000.0 / df).ceil() as usize;
    let hi_corr = (3_500.0 / df).floor() as usize;
    let lo_rms = (2_200.0 / df).ceil() as usize;
    let hi_rms = (3_100.0 / df).floor() as usize;

    let mut signals: Vec<Vec<f32>> = Vec::with_capacity(n_players);
    for i in 0..n_players {
        let seed = (i as u64 + 1) * 97 + 13;
        let detune_semitones = 0.03 * (2.0 * (i as f64 / (n_players - 1) as f64) - 1.0);
        let (l, _) = render_solo_note(
            StringFamily::Violin,
            seed,
            69.0 + detune_semitones,
            0.95,
            seconds,
        );
        signals.push(l);
    }

    // Average pairwise spectral correlation and ensemble 2.2-3.1 kHz power
    // scaling across multiple steady-state frames to measure true ensemble
    // incoherence without single-frame phase variance.
    let mut corr_sum = 0.0;
    let mut corr_count = 0usize;
    let mut total_sum_energy = 0.0;
    let mut total_single_energy = 0.0;

    for f in 0..frames {
        let start = steady_start + f * hop;
        let mut spectra: Vec<Vec<Complex64>> = Vec::with_capacity(n_players);
        for sig in &signals {
            let slice = &sig[start..start + fft_len];
            let win: Vec<f64> = slice
                .iter()
                .enumerate()
                .map(|(k, &x)| {
                    let w = 0.5 - 0.5 * (TAU * k as f64 / fft_len as f64).cos();
                    f64::from(x) * w
                })
                .collect();
            let spec = fft_real(&win, fft_len);
            let e: f64 = (lo_rms..=hi_rms).map(|k| spec[k].norm_sqr()).sum();
            total_single_energy += e;
            spectra.push(spec);
        }

        for i in 0..n_players {
            let ei: f64 = (lo_corr..=hi_corr).map(|k| spectra[i][k].norm_sqr()).sum();
            for j in (i + 1)..n_players {
                let ej: f64 = (lo_corr..=hi_corr).map(|k| spectra[j][k].norm_sqr()).sum();
                let cross: f64 = (lo_corr..=hi_corr)
                    .map(|k| (spectra[i][k] * spectra[j][k].conj()).re)
                    .sum();
                corr_sum += cross / (ei * ej).sqrt().max(1e-24);
                corr_count += 1;
            }
        }

        for k in lo_rms..=hi_rms {
            let mut s = Complex64::new(0.0, 0.0);
            for spec in &spectra {
                s += spec[k];
            }
            total_sum_energy += s.norm_sqr();
        }
    }

    let mean_corr = corr_sum / corr_count as f64;
    assert!(
        mean_corr < 0.25,
        "16-violin 2.0-3.5 kHz inter-player correlation too high: {mean_corr:+.3} (>= 0.25)"
    );

    let mean_single_power = total_single_energy / n_players as f64;
    let scaling_db = 10.0 * (total_sum_energy / mean_single_power.max(1e-24)).log10();
    // Incoherent sqrt(16) = +12.04 dB (finite-sample 16-voice variance ~+/-3 dB);
    // coherent 16x would be +24.08 dB.
    assert!(
        (8.5..=15.0).contains(&scaling_db),
        "16-violin 2.2-3.1 kHz RMS scaling {scaling_db:+.2} dB (expected near sqrt(16) = +12.0 dB)"
    );
}

#[test]
fn stopped_torsional_damping_and_high_position_violin_polish() {
    // 1. Calibrated torsion_q across all families & strings: 14.0..=22.0,
    // monotonically increasing from lowest wound string to highest string.
    for family in StringFamily::ALL {
        let strings = family_strings(family, false);
        for s in &strings {
            assert!(
                (14.0..=22.0).contains(&s.torsion_q),
                "{family:?} {} torsion_q={} outside [14, 22]",
                s.name,
                s.torsion_q
            );
        }
        for w in strings.windows(2) {
            assert!(
                w[1].torsion_q >= w[0].torsion_q,
                "{family:?}: torsion_q should not decrease toward thinner strings"
            );
        }
    }

    // 2. Passive stopped torsional reflection decays strictly faster than rigid
    // open-nut reflection and never gains energy during free decay.
    let e5 = family_strings(StringFamily::Violin, false)[3];
    let loop_rate = SR_F * QualityTier::Standard.oversampling() as f64;
    let friction = FrictionParams::rosin(0.8, 0.3);

    let decay_energy = |stopped: bool| -> f64 {
        let mut s = PhysicalString::new(&e5, QualityTier::Standard, loop_rate, 0.011, 1);
        let mut diag = Diagnostics::default();
        let stop_cells = 0.45 * s.nut_cells();
        let disp = s.dispersion_for(if stopped { 0.45 } else { 1.0 });
        // Brief bow excitation to populate torsional waves.
        let mut drive = StringDrive {
            stop_cells,
            finger_pressure: if stopped { 1.0 } else { 0.0 },
            dispersion: disp,
            bow_cells: 0.10 * if stopped { stop_cells } else { s.nut_cells() },
            bow_velocity: 0.35,
            site_force: [0.35, 0.35, 0.0],
            ..StringDrive::default()
        };
        for _ in 0..2000 {
            let arr = s.excite(&drive, FrictionLawKind::ElastoPlastic, &friction, &mut diag);
            s.advance([-arr[0], -arr[1]]);
        }
        let e_start = s.stored_energy();
        assert!(e_start > 1e-9, "string failed to excite");

        // Lift bow and verify strict passivity during free decay.
        drive.site_force = [0.0; 3];
        drive.bow_velocity = 0.0;
        let mut prev = e_start;
        for step in 0..8000 {
            let arr = s.excite(&drive, FrictionLawKind::ElastoPlastic, &friction, &mut diag);
            s.advance([-arr[0], -arr[1]]);
            let now = s.stored_energy();
            assert!(
                now <= prev * (1.0 + 1e-11) + 1e-24,
                "stopped={stopped} step={step}: energy rose {prev} -> {now}"
            );
            prev = now;
        }
        assert_eq!(diag, Diagnostics::default());
        prev / e_start
    };

    let open_remain = decay_energy(false);
    let stopped_remain = decay_energy(true);
    assert!(
        stopped_remain < open_remain * 0.85,
        "stopped decay ({stopped_remain:.5}) should damp significantly faster than open ({open_remain:.5})"
    );

    // 3. Position-dependent high-position flesh_loss increases damping below alpha = 0.5
    // while leaving alpha >= 0.5 unchanged.
    let s = PhysicalString::new(&e5, QualityTier::Standard, loop_rate, 0.011, 1);
    let refl = Complex64::new(-1.0, 0.0);
    let gain_at = |alpha: f64| -> f64 {
        let cells = alpha * s.nut_cells();
        let theta = TAU * e5.f0_hz / (loop_rate * alpha);
        s.loop_gain(cells, 1.0, theta, refl).norm()
    };
    let g_low_pos = gain_at(0.75);
    let g_mid_pos = gain_at(0.50);
    let g_high_pos = gain_at(0.30);
    assert!(
        (g_low_pos - g_mid_pos).abs() < 0.015,
        "alpha >= 0.5 should share base flesh_loss: {g_low_pos:.5} vs {g_mid_pos:.5}"
    );
    assert!(
        g_high_pos < g_mid_pos - 0.005,
        "high position alpha=0.30 ({g_high_pos:.5}) must damp more than alpha=0.50 ({g_mid_pos:.5})"
    );

    // 4. Solo Violin Bridge-Hill Qs are softened (10.5, 9.5, 11.0) and A5-F#6
    // notes speak cleanly without runaway 1.2-3.2 kHz excess.
    let cal = InstrumentCalibration::build(StringFamily::Violin, QualityTier::Standard, 0, false);
    assert!((cal.in_loop[5].q - 10.5).abs() < 1e-9);
    assert!((cal.in_loop[6].q - 9.5).abs() < 1e-9);
    assert!((cal.in_loop[7].q - 11.0).abs() < 1e-9);

    for &midi in &[81.0, 85.0, 90.0] {
        let (l, _) = render_solo_note(StringFamily::Violin, 0, midi, 0.80, 0.70);
        let steady = &l[(0.28 * SR_F) as usize..(0.65 * SR_F) as usize];
        let level = rms(steady);
        assert!(
            level > 0.005,
            "violin midi {midi} failed to speak (rms={level:.5})"
        );
        let n = 16_384usize;
        let win: Vec<f64> = steady
            .iter()
            .take(n)
            .enumerate()
            .map(|(k, &x)| f64::from(x) * (0.5 - 0.5 * (TAU * k as f64 / n as f64).cos()))
            .collect();
        let spec = fft_real(&win, n);
        let df = SR_F / n as f64;
        let f0 = midi_hz(midi);
        let lo_f0 = ((f0 * 0.9 / df).floor() as usize).max(1);
        let hi_f0 = ((f0 * 1.1 / df).ceil() as usize).min(n / 2);
        let f0_e: f64 = (lo_f0..=hi_f0).map(|k| spec[k].norm_sqr()).sum();
        let lo_hill = (1_200.0 / df).ceil() as usize;
        let hi_hill = (3_200.0 / df).floor() as usize;
        let hill_e: f64 = (lo_hill..=hi_hill).map(|k| spec[k].norm_sqr()).sum();
        let hill_over_f0_db = 10.0 * (hill_e / f0_e.max(1e-24)).log10();
        assert!(
            hill_over_f0_db < 14.0,
            "violin midi {midi}: 1.2-3.2 kHz excess too high ({hill_over_f0_db:+.2} dB over f0)"
        );
    }
}

#[test]
fn high_position_stopped_tuning_accuracy() {
    let cases: [(StringFamily, &[f64]); 2] = [
        (StringFamily::Violin, &[81.0, 84.0, 88.0, 90.0, 93.0]),
        (StringFamily::Cello, &[69.0, 74.0]),
    ];
    for (family, notes) in cases {
        for &midi in notes {
            let target_hz = midi_hz(midi);
            let (l, _) = render_solo_note(family, 0, midi, 0.72, 0.70);
            let steady = &l[(0.28 * SR_F) as usize..(0.66 * SR_F) as usize];
            assert!(
                rms(steady) > 0.004,
                "{family:?} midi {midi} ({target_hz:.1} Hz) too quiet"
            );
            let f0 = measure_f0_hz(steady, target_hz, SR_F);
            let cents = 1200.0 * (f0 / target_hz).log2();
            assert!(
                cents.abs() < 6.0,
                "{family:?} high-position midi {midi} ({target_hz:.2} Hz) out of tune: {f0:.2} Hz ({cents:+.2} cents)"
            );
        }
    }
}
