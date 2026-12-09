//! Focused headless DSP regression tests for:
//! - `fx.stage` spatial overhaul (comb ripple, pre-TOA sub-145 Hz mono coherence,
//!   FDN pre-delay & LFO tail decorrelation, ExactCheckpoint determinism)
//! - `fx.dynamic_eq` band-limited SVF detector & `detect_mode`
//! - `fx.tape` 2x oversampling, dry-delay compensation, `latency_frames()`, & 0 Hz rates
//! - `fx.delay` fractional `ping_pong` crossfeed ratio
//! - `sampler.zones` per-zone `pan` & extended `attack_ms` ceiling (plus `sampler.sfz`)

use muz_kernels::{instantiate_kernel, write_wav_stereo};
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::{
    DefId, DeviceExtraSpec, DeviceInstanceSpec, GestureEvent, GestureKind, NodeId, ParamIdx,
    ParamScale, SampleZoneSpec, ScoreTick, TransportSlice, builtin_device,
};
use rustfft::{FftPlanner, num_complex::Complex};
use std::f64::consts::TAU;
use tempfile::tempdir;

const SR: u32 = 48_000;
const BLOCK: usize = 256;

fn make_device(type_id: &str, overrides: &[(&str, f32)]) -> Box<dyn AudioKernel> {
    let dev = builtin_device(type_id).expect("builtin device");
    let mut param_values = Vec::new();
    for &(name, val) in overrides {
        let (idx, _) = dev
            .param(name)
            .unwrap_or_else(|| panic!("missing param {name} on {type_id}"));
        param_values.push((idx, val));
    }
    let inst = DeviceInstanceSpec {
        node_id: NodeId(1),
        path: format!("test.{type_id}"),
        spec: dev.spec(),
        param_values,
        asset_path: None,
        plugin_bundle_id: None,
        patch: None,
        extra: None,
        voice_mode: Default::default(),
    };
    instantiate_kernel(&inst, SR).expect("instantiate")
}

fn render(
    kernel: &mut dyn AudioKernel,
    in_l: &[f32],
    in_r: &[f32],
    events: &[(usize, GestureKind)],
) -> (Vec<f32>, Vec<f32>) {
    let frames = in_l.len();
    assert_eq!(frames, in_r.len());
    let mut out_l = vec![0.0_f32; frames];
    let mut out_r = vec![0.0_f32; frames];
    let mut pos = 0usize;
    while pos < frames {
        let n = (frames - pos).min(BLOCK);
        let blk_events: Vec<GestureEvent> = events
            .iter()
            .filter(|&&(at, _)| at >= pos && at < pos + n)
            .map(|&(at, kind)| GestureEvent {
                sample_offset: (at - pos) as u32,
                kind,
            })
            .collect();
        let inputs: [&[f32]; 2] = [&in_l[pos..pos + n], &in_r[pos..pos + n]];
        let mut bl = vec![0.0_f32; n];
        let mut br = vec![0.0_f32; n];
        {
            let mut outputs: [&mut [f32]; 2] = [&mut bl, &mut br];
            let mut block = AudioBlock {
                inputs: &inputs,
                sidechain: &[],
                outputs: &mut outputs,
                frames: n,
            };
            let _ = kernel.process(
                TransportSlice {
                    start_frame: pos as u64,
                    frames: n as u32,
                    start_tick: ScoreTick(0),
                    end_tick: ScoreTick(0),
                },
                &blk_events,
                &mut block,
            );
        }
        out_l[pos..pos + n].copy_from_slice(&bl);
        out_r[pos..pos + n].copy_from_slice(&br);
        pos += n;
    }
    (out_l, out_r)
}

fn render_with_sidechain(
    kernel: &mut dyn AudioKernel,
    in_l: &[f32],
    in_r: &[f32],
    sc_l: &[f32],
    sc_r: &[f32],
) -> (Vec<f32>, Vec<f32>) {
    let frames = in_l.len();
    let mut out_l = vec![0.0_f32; frames];
    let mut out_r = vec![0.0_f32; frames];
    let mut pos = 0usize;
    while pos < frames {
        let n = (frames - pos).min(BLOCK);
        let inputs: [&[f32]; 2] = [&in_l[pos..pos + n], &in_r[pos..pos + n]];
        let sidechain: [&[f32]; 2] = [&sc_l[pos..pos + n], &sc_r[pos..pos + n]];
        let mut bl = vec![0.0_f32; n];
        let mut br = vec![0.0_f32; n];
        {
            let mut outputs: [&mut [f32]; 2] = [&mut bl, &mut br];
            let mut block = AudioBlock {
                inputs: &inputs,
                sidechain: &sidechain,
                outputs: &mut outputs,
                frames: n,
            };
            let _ = kernel.process(
                TransportSlice {
                    start_frame: pos as u64,
                    frames: n as u32,
                    start_tick: ScoreTick(0),
                    end_tick: ScoreTick(0),
                },
                &[],
                &mut block,
            );
        }
        out_l[pos..pos + n].copy_from_slice(&bl);
        out_r[pos..pos + n].copy_from_slice(&br);
        pos += n;
    }
    (out_l, out_r)
}

fn rms(xs: &[f32]) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    let s: f64 = xs.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
    (s / xs.len() as f64).sqrt()
}

fn corr(a: &[f32], b: &[f32]) -> f64 {
    let mut ab = 0.0_f64;
    let mut aa = 0.0_f64;
    let mut bb = 0.0_f64;
    for (&x, &y) in a.iter().zip(b) {
        let x = f64::from(x);
        let y = f64::from(y);
        ab += x * y;
        aa += x * x;
        bb += y * y;
    }
    ab / (aa * bb).sqrt().max(1e-30)
}

fn goertzel_amp(xs: &[f32], freq_hz: f64, sr: f64) -> f64 {
    let n = xs.len() as f64;
    let mut re = 0.0_f64;
    let mut im = 0.0_f64;
    let w = TAU * freq_hz / sr;
    for (i, &x) in xs.iter().enumerate() {
        let ang = w * i as f64;
        re += f64::from(x) * ang.cos();
        im += f64::from(x) * ang.sin();
    }
    2.0 * (re * re + im * im).sqrt() / n
}

fn fft_mag_db(signal: &[f32], nfft: usize) -> Vec<f64> {
    let mut planner = FftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(nfft);
    let mut buf: Vec<Complex<f64>> = vec![Complex::new(0.0, 0.0); nfft];
    for (i, &s) in signal.iter().take(nfft).enumerate() {
        buf[i].re = f64::from(s);
    }
    fft.process(&mut buf);
    buf[..nfft / 2]
        .iter()
        .map(|c| 20.0 * c.norm().max(1e-12).log10())
        .collect()
}

#[test]
fn fx_stage_comb_ripple_and_diffused_early_reflections() {
    let seats = [
        ("violins_1", -0.74_f32, 0.22_f32),
        ("cellos", 0.66_f32, 0.24_f32),
        ("basses", 0.78_f32, 0.76_f32),
    ];
    let nfft = 16_384usize;
    let mut imp = vec![0.0_f32; nfft];
    imp[0] = 1.0;

    for (label, sx, sy) in seats {
        let mut stage = make_device(
            "fx.stage",
            &[
                ("stage_x", sx),
                ("stage_y", sy),
                ("spot_mix", 0.42),
                ("tree_mix", 0.64),
                ("outrigger_mix", 0.38),
                ("early_mix", 0.36),
                ("hall_mix", 0.0),
                ("room_size", 1.0),
                ("damping", 0.44),
                ("width", 1.0),
            ],
        );
        let (l, r) = render(stage.as_mut(), &imp, &imp, &[]);

        // Measure 1/3-octave smoothed magnitude ripple across 200 Hz..4 kHz on both channels.
        for (ch_name, sig) in [("L", &l), ("R", &r)] {
            let mag_db = fft_mag_db(sig, nfft);
            let bin_hz = f64::from(SR) / nfft as f64;
            let mut band_db = Vec::new();
            let mut fc = 200.0_f64;
            while fc <= 4000.0 {
                let lo = ((fc / 2.0_f64.powf(1.0 / 6.0)) / bin_hz).floor() as usize;
                let hi = ((fc * 2.0_f64.powf(1.0 / 6.0)) / bin_hz).ceil() as usize;
                let hi = hi.min(mag_db.len() - 1);
                let mean_pow: f64 = (lo..=hi)
                    .map(|k| 10.0_f64.powf(mag_db[k] / 10.0))
                    .sum::<f64>()
                    / (hi - lo + 1) as f64;
                band_db.push(10.0 * mean_pow.max(1e-12).log10());
                fc *= 2.0_f64.powf(1.0 / 3.0);
            }
            let min_db = band_db.iter().copied().fold(f64::INFINITY, f64::min);
            let max_db = band_db.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let ripple = max_db - min_db;
            assert!(
                ripple <= 6.0,
                "fx.stage {label} {ch_name}: 1/3-oct comb ripple {ripple:.2} dB exceeds 6.0 dB ({band_db:?})"
            );
        }

        // No discrete undiffused tap > -24 dB relative to direct peak past 45 ms.
        let peak_dir = l[..2000]
            .iter()
            .chain(&r[..2000])
            .fold(0.0_f32, |m, &v| m.max(v.abs()));
        let after_45ms = (0.045 * f64::from(SR)) as usize;
        let peak_late = l[after_45ms..]
            .iter()
            .chain(&r[after_45ms..])
            .fold(0.0_f32, |m, &v| m.max(v.abs()));
        let late_rel_db = 20.0 * (f64::from(peak_late) / f64::from(peak_dir).max(1e-12)).log10();
        assert!(
            late_rel_db < -24.0,
            "fx.stage {label}: late tap past 45 ms too strong: {late_rel_db:.2} dB"
        );
    }
}

#[test]
fn fx_stage_sub_145hz_mono_coherence_at_extreme_seats() {
    let freqs = [40.0_f64, 55.0, 73.4, 98.0, 120.0, 145.0];
    let seats = [
        ("basses", 0.78_f32, 0.76_f32),
        ("cellos", 0.66_f32, 0.24_f32),
        ("hard_left", -1.0_f32, 0.50_f32),
    ];
    let frames = SR as usize / 2;
    let steady = SR as usize / 5;

    for (label, sx, sy) in seats {
        for &freq in &freqs {
            let mut stage = make_device(
                "fx.stage",
                &[
                    ("stage_x", sx),
                    ("stage_y", sy),
                    ("spot_mix", 0.42),
                    ("tree_mix", 0.64),
                    ("outrigger_mix", 0.38),
                    ("early_mix", 0.36),
                    ("hall_mix", 0.0),
                    ("room_size", 1.0),
                    ("damping", 0.44),
                    ("width", 1.0),
                ],
            );
            let sine: Vec<f32> = (0..frames)
                .map(|i| (TAU * freq * i as f64 / f64::from(SR)).sin() as f32 * 0.5)
                .collect();
            let (l, r) = render(stage.as_mut(), &sine, &sine, &[]);
            let sl = &l[steady..];
            let sr = &r[steady..];

            let c = corr(sl, sr);
            assert!(
                c >= 0.95,
                "fx.stage {label} @ {freq} Hz: L/R corr {c:.4} < 0.95"
            );

            let mono: Vec<f32> = sl.iter().zip(sr).map(|(&a, &b)| a + b).collect();
            let mono_ratio = rms(&mono) / (rms(sl) + rms(sr)).max(1e-12);
            let mono_loss_db = -20.0 * mono_ratio.max(1e-12).log10();
            assert!(
                mono_ratio >= 0.90 && mono_loss_db < 1.0,
                "fx.stage {label} @ {freq} Hz: mono_ratio={mono_ratio:.4}, loss={mono_loss_db:.2} dB >= 1.0 dB"
            );
        }
    }
}

#[test]
fn fx_stage_hall_predelay_lfo_decorrelation_and_checkpoint() {
    let hall_params: [(&str, f32); 9] = [
        ("stage_x", 0.0),
        ("stage_y", 0.45),
        ("room_size", 1.18),
        ("spot_mix", 0.0),
        ("tree_mix", 0.0),
        ("outrigger_mix", 0.0),
        ("early_mix", 0.0),
        ("hall_mix", 1.0),
        ("rt60_s", 2.65),
    ];

    let total = SR as usize; // 1.0 s
    let mut imp1 = vec![0.0_f32; total];
    imp1[0] = 1.0;

    let mut hall_a = make_device("fx.stage", &hall_params);
    let (al, ar) = render(hall_a.as_mut(), &imp1, &imp1, &[]);

    // Pre-delay check: energy in [0, 15 ms] must be < -60 dB relative to tail peak.
    let n_15ms = (0.015 * f64::from(SR)) as usize;
    let pre_rms = rms(&al[..n_15ms]).max(rms(&ar[..n_15ms]));
    let tail_rms = rms(&al[4000..20_000]).max(rms(&ar[4000..20_000]));
    assert!(tail_rms > 1e-3, "hall tail unexpectedly silent: {tail_rms}");
    let pre_rel_db = 20.0 * (pre_rms / tail_rms).max(1e-12).log10();
    assert!(
        pre_rel_db < -60.0,
        "hall pre-delay energy in [0, 15ms] was {pre_rel_db:.2} dB (must be < -60 dB)"
    );

    // Two consecutive impulses spaced 500 ms apart: isolate impulse 2's tail by linearity
    // (y_both - y_first_only) and confirm LFO modulation decorrelates the tails (< 0.75).
    let offset_500ms = SR as usize / 2;
    let mut imp_both = vec![0.0_f32; total];
    imp_both[0] = 1.0;
    imp_both[offset_500ms] = 1.0;

    let mut hall_b = make_device("fx.stage", &hall_params);
    let (bl, _) = render(hall_b.as_mut(), &imp_both, &imp_both, &[]);

    let win_start = (0.060 * f64::from(SR)) as usize;
    let win_len = (0.350 * f64::from(SR)) as usize;
    let tail1 = &al[win_start..win_start + win_len];
    let tail2: Vec<f32> = (0..win_len)
        .map(|i| bl[offset_500ms + win_start + i] - al[offset_500ms + win_start + i])
        .collect();
    let tail_corr = corr(tail1, &tail2).abs();
    assert!(
        tail_corr < 0.75,
        "hall LFO tail correlation {tail_corr:.4} >= 0.75 (stationary metallic FDN)"
    );

    // ExactCheckpoint bit-determinism across mid-tail snapshot restore.
    let split = 12_288usize; // 48 blocks
    let mut k1 = make_device("fx.stage", &hall_params);
    let (full_l, full_r) = render(k1.as_mut(), &imp1[..split * 2], &imp1[..split * 2], &[]);

    let mut k2 = make_device("fx.stage", &hall_params);
    let _ = render(k2.as_mut(), &imp1[..split], &imp1[..split], &[]);
    let mut snap = vec![0u8; k2.snapshot_byte_len()];
    let written = k2.write_snapshot(SR, &mut snap).expect("write snapshot");
    snap.truncate(written);

    let mut k3 = make_device("fx.stage", &hall_params);
    k3.read_snapshot(SR, &snap).expect("read snapshot");
    let (restored_l, restored_r) = render(
        k3.as_mut(),
        &imp1[split..split * 2],
        &imp1[split..split * 2],
        &[],
    );
    assert_eq!(restored_l, &full_l[split..], "fx.stage snapshot L mismatch");
    assert_eq!(restored_r, &full_r[split..], "fx.stage snapshot R mismatch");
}

#[test]
fn fx_dynamic_eq_band_limited_detector_ignores_out_of_band_bass() {
    let frames = SR as usize / 2;
    let steady = SR as usize / 4;
    let amp_60 = 10.0_f64.powf(-6.0 / 20.0); // -6 dBFS
    let amp_3k = 10.0_f64.powf(-30.0 / 20.0); // -30 dBFS

    let sig: Vec<f32> = (0..frames)
        .map(|i| {
            let t = i as f64 / f64::from(SR);
            (amp_60 * (TAU * 60.0 * t).sin() + amp_3k * (TAU * 3000.0 * t).sin()) as f32
        })
        .collect();

    // Default detect_mode = 0 (band): 60 Hz -6 dBFS must not duck 3 kHz probe.
    let mut dyn_band = make_device(
        "fx.dynamic_eq",
        &[
            ("frequency_hz", 3000.0),
            ("q", 2.0),
            ("threshold_db", -18.0),
            ("ratio", 4.0),
            ("max_cut_db", -12.0),
            ("attack_ms", 5.0),
            ("release_ms", 50.0),
            ("mode", 0.0),
            ("detect_mode", 0.0),
        ],
    );
    let (out_band, _) = render_with_sidechain(dyn_band.as_mut(), &sig, &sig, &sig, &sig);
    let probe_in = goertzel_amp(&sig[steady..], 3000.0, f64::from(SR));
    let probe_out = goertzel_amp(&out_band[steady..], 3000.0, f64::from(SR));
    let gr_db = 20.0 * (probe_in / probe_out.max(1e-12)).log10();
    assert!(
        gr_db.abs() < 0.2,
        "fx.dynamic_eq band detector erroneously ducked 3 kHz by {gr_db:.3} dB due to 60 Hz bass"
    );

    // In-band 3 kHz at -6 dBFS MUST trigger strong gain reduction.
    let loud_3k: Vec<f32> = (0..frames)
        .map(|i| (amp_60 * (TAU * 3000.0 * i as f64 / f64::from(SR)).sin()) as f32)
        .collect();
    let mut dyn_inband = make_device(
        "fx.dynamic_eq",
        &[
            ("frequency_hz", 3000.0),
            ("q", 2.0),
            ("threshold_db", -18.0),
            ("ratio", 4.0),
            ("max_cut_db", -12.0),
            ("attack_ms", 5.0),
            ("release_ms", 50.0),
            ("mode", 0.0),
            ("detect_mode", 0.0),
        ],
    );
    let (out_inband, _) =
        render_with_sidechain(dyn_inband.as_mut(), &loud_3k, &loud_3k, &loud_3k, &loud_3k);
    let inband_in = goertzel_amp(&loud_3k[steady..], 3000.0, f64::from(SR));
    let inband_out = goertzel_amp(&out_inband[steady..], 3000.0, f64::from(SR));
    let inband_gr = 20.0 * (inband_in / inband_out.max(1e-12)).log10();
    assert!(
        inband_gr > 5.0,
        "fx.dynamic_eq band detector failed to cut in-band 3 kHz signal: GR={inband_gr:.2} dB"
    );

    // Optional detect_mode = 1 (broadband): 60 Hz -6 dBFS DOES duck 3 kHz probe.
    let mut dyn_bb = make_device(
        "fx.dynamic_eq",
        &[
            ("frequency_hz", 3000.0),
            ("q", 2.0),
            ("threshold_db", -18.0),
            ("ratio", 4.0),
            ("max_cut_db", -12.0),
            ("attack_ms", 5.0),
            ("release_ms", 50.0),
            ("mode", 0.0),
            ("detect_mode", 1.0),
        ],
    );
    let (out_bb, _) = render_with_sidechain(dyn_bb.as_mut(), &sig, &sig, &sig, &sig);
    let bb_out = goertzel_amp(&out_bb[steady..], 3000.0, f64::from(SR));
    let bb_gr = 20.0 * (probe_in / bb_out.max(1e-12)).log10();
    assert!(
        bb_gr > 5.0,
        "fx.dynamic_eq broadband mode failed to react to 60 Hz key: GR={bb_gr:.2} dB"
    );
}

#[test]
fn fx_tape_flat_parallel_mix_aliasing_suppression_latency_and_zero_hz_rates() {
    // Catalogue must accept 0 Hz for wow_hz and flutter_hz.
    let tape_dev = builtin_device("fx.tape").expect("fx.tape");
    for name in ["wow_hz", "flutter_hz"] {
        let (_, p) = tape_dev.param(name).unwrap();
        match p.scale {
            ParamScale::Linear { min, .. } => {
                assert_eq!(min, 0.0, "fx.tape.{name} min must allow 0 Hz, got {min}");
            }
            other => panic!("unexpected scale for fx.tape.{name}: {other:?}"),
        }
    }

    // 1. Bypassed modulation: latency_frames() == 16 (2x OS only, 1 ms base delay bypassed).
    let tape_nomod = make_device(
        "fx.tape",
        &[
            ("wow_hz", 0.0),
            ("flutter_hz", 0.0),
            ("wow_depth", 0.0),
            ("flutter_depth", 0.0),
            ("drive", 1.0),
            ("tone_hz", 20000.0),
            ("hiss_db", -160.0),
            ("mix", 0.5),
        ],
    );
    assert_eq!(
        tape_nomod.latency_frames(),
        16,
        "fx.tape with zero wow/flutter must report 16-frame 2x OS latency"
    );

    // Modulated tape reports 16 + round((1 + wow_depth + flutter_depth) * sr / 1000).
    let tape_mod = make_device(
        "fx.tape",
        &[
            ("wow_depth", 0.15),
            ("flutter_depth", 0.08),
            ("mix", 0.5),
        ],
    );
    let expected_mod_lat = 16 + ((1.0 + 0.15 + 0.08) * 0.001 * f64::from(SR)).round() as u32;
    assert_eq!(tape_mod.latency_frames(), expected_mod_lat);

    // 2. Frequency response sweep 20 Hz..18 kHz at mix = 0.5 (including old 406 Hz comb null)
    //    must stay flat within +/-0.5 dB.
    let test_freqs = [
        20.0_f64, 60.0, 200.0, 406.0, 812.0, 1000.0, 3000.0, 8000.0, 14000.0, 18000.0,
    ];
    let frames = 16_384usize;
    let steady = 4_096usize;
    let mut gains_db = Vec::new();
    for &freq in &test_freqs {
        let mut k = make_device(
            "fx.tape",
            &[
                ("wow_hz", 0.0),
                ("flutter_hz", 0.0),
                ("wow_depth", 0.0),
                ("flutter_depth", 0.0),
                ("drive", 1.0),
                ("tone_hz", 20000.0),
                ("hiss_db", -160.0),
                ("mix", 0.5),
            ],
        );
        let sig: Vec<f32> = (0..frames)
            .map(|i| (TAU * freq * i as f64 / f64::from(SR)).sin() as f32 * 0.05)
            .collect();
        let (out, _) = render(k.as_mut(), &sig, &sig, &[]);
        let amp_in = goertzel_amp(&sig[steady..], freq, f64::from(SR));
        let amp_out = goertzel_amp(&out[steady..], freq, f64::from(SR));
        gains_db.push(20.0 * (amp_out / amp_in.max(1e-12)).log10());
    }
    let min_g = gains_db.iter().copied().fold(f64::INFINITY, f64::min);
    let max_g = gains_db.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    assert!(
        max_g - min_g <= 0.5,
        "fx.tape mix=0.5 20Hz..18kHz sweep ripple {:.3} dB exceeds 0.5 dB ({gains_db:?})",
        max_g - min_g
    );

    // Also verify center delay compensation when wow_depth > 0 with 0 Hz static rate at 406 Hz.
    {
        let mut k = make_device(
            "fx.tape",
            &[
                ("wow_hz", 0.0),
                ("flutter_hz", 0.0),
                ("wow_depth", 0.25),
                ("flutter_depth", 0.0),
                ("drive", 1.0),
                ("tone_hz", 20000.0),
                ("hiss_db", -160.0),
                ("mix", 0.5),
            ],
        );
        let sig_406: Vec<f32> = (0..frames)
            .map(|i| (TAU * 406.0 * i as f64 / f64::from(SR)).sin() as f32 * 0.05)
            .collect();
        let (out_406, _) = render(k.as_mut(), &sig_406, &sig_406, &[]);
        let g_406 = 20.0
            * (goertzel_amp(&out_406[steady..], 406.0, f64::from(SR))
                / goertzel_amp(&sig_406[steady..], 406.0, f64::from(SR)))
            .log10();
        let g_1k = gains_db[5];
        assert!(
            (g_406 - g_1k).abs() < 0.5,
            "fx.tape modulated center-delay compensation failed at 406 Hz: {g_406:.2} dB vs {g_1k:.2} dB"
        );
    }

    // 3. Aliasing suppression at 10 kHz, drive = 8.0: 2x OS must suppress aliasing >= 25 dB
    //    relative to fundamental / 1x non-oversampled reference.
    let nfft = 8192usize;
    let total = nfft + 2048;
    // Choose exact bin-aligned frequency near 10 kHz to avoid spectral leakage.
    let k_bin = (10_000.0 * nfft as f64 / f64::from(SR)).round() as usize;
    let f_10k = k_bin as f64 * f64::from(SR) / nfft as f64;
    let sig_10k: Vec<f32> = (0..total)
        .map(|i| (TAU * f_10k * i as f64 / f64::from(SR)).sin() as f32 * 0.4)
        .collect();

    let mut k_os = make_device(
        "fx.tape",
        &[
            ("wow_hz", 0.0),
            ("flutter_hz", 0.0),
            ("wow_depth", 0.0),
            ("flutter_depth", 0.0),
            ("drive", 8.0),
            ("tone_hz", 20000.0),
            ("hiss_db", -160.0),
            ("mix", 1.0),
        ],
    );
    let (out_os, _) = render(k_os.as_mut(), &sig_10k, &sig_10k, &[]);
    let norm8 = 8.0_f32.tanh();
    let out_1x: Vec<f32> = sig_10k.iter().map(|&v| (8.0 * v).tanh() / norm8).collect();

    let alias_ratio_db = |sig: &[f32]| -> f64 {
        let mut planner = FftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(nfft);
        let mut buf: Vec<Complex<f64>> = sig[2048..2048 + nfft]
            .iter()
            .map(|&s| Complex::new(f64::from(s), 0.0))
            .collect();
        fft.process(&mut buf);
        let fund_p = buf[k_bin].norm_sqr();
        // Exclude DC and fundamental bin +/-2; sum all aliased power up to 20 kHz.
        let max_bin = (20_000.0 * nfft as f64 / f64::from(SR)).round() as usize;
        let alias_p: f64 = (1..=max_bin)
            .filter(|&b| b.abs_diff(k_bin) > 2)
            .map(|b| buf[b].norm_sqr())
            .sum();
        10.0 * (alias_p / fund_p.max(1e-30)).max(1e-15).log10()
    };

    let alias_1x = alias_ratio_db(&out_1x);
    let alias_2x = alias_ratio_db(&out_os);
    let suppression = alias_1x - alias_2x;
    assert!(
        suppression >= 25.0,
        "fx.tape 2x OS aliasing suppression {suppression:.2} dB < 25 dB (1x={alias_1x:.2} dB, 2x={alias_2x:.2} dB)"
    );
}

#[test]
fn fx_delay_fractional_ping_pong_crossfeed() {
    let delay_dev = builtin_device("fx.delay").expect("fx.delay");
    let (_, pp) = delay_dev.param("ping_pong").expect("ping_pong");
    assert_eq!(
        pp.scale,
        ParamScale::Linear { min: 0.0, max: 1.0 },
        "fx.delay.ping_pong must be a 0..1 continuous ratio"
    );

    let frames = 4096usize;
    let mut in_l = vec![0.0_f32; frames];
    let in_r = vec![0.0_f32; frames];
    in_l[0] = 1.0;

    let run = |ping: f32| {
        let mut d = make_device(
            "fx.delay",
            &[
                ("time_s", 0.01),
                ("feedback", 0.6),
                ("mix", 1.0),
                ("ping_pong", ping),
            ],
        );
        render(d.as_mut(), &in_l, &in_r, &[])
    };

    let (_, r_zero) = run(0.0);
    let (_, r_quarter) = run(0.25);
    let (_, r_full) = run(1.0);

    let e0 = rms(&r_zero);
    let e25 = rms(&r_quarter);
    let e100 = rms(&r_full);
    assert!(e0 < 1e-6, "ping_pong=0.0 must keep right silent, got {e0}");
    assert!(
        e25 > 0.001 && e25 > e100 * 0.15 && e25 < e100 * 0.6,
        "ping_pong=0.25 must yield fractional crossfeed between 0 and 1: e25={e25:.4}, e100={e100:.4}"
    );
}

#[test]
fn sampler_zones_per_zone_pan_and_extended_attack_ms() {
    // Catalogue ceilings for both sampler.zones and sampler.sfz must allow 1200ms+.
    for type_id in ["sampler.zones", "sampler.sfz"] {
        let dev = builtin_device(type_id).unwrap();
        let (_, atk) = dev.param("attack_ms").unwrap();
        match atk.scale {
            ParamScale::Linear { max, .. } => {
                assert!(
                    max >= 10000.0,
                    "{type_id}.attack_ms max {max} must be >= 10000 ms"
                );
            }
            other => panic!("unexpected scale for {type_id}.attack_ms: {other:?}"),
        }
    }

    let dir = tempdir().expect("tempdir");
    let wav_path = dir.path().join("tone.wav");
    // 2.0 s constant 440 Hz mono tone
    let tone: Vec<f32> = (0..SR as usize * 2)
        .map(|i| (TAU * 440.0 * i as f64 / f64::from(SR)).sin() as f32 * 0.5)
        .collect();
    write_wav_stereo(&wav_path, SR, &tone, &tone).expect("write wav");

    let zones_dev = builtin_device("sampler.zones").unwrap();
    let (atk_idx, _) = zones_dev.param("attack_ms").unwrap();

    // 1. Per-zone pan: zone 0 at pan = -0.8 (note 60), zone 1 at pan = +0.8 (note 62).
    let inst_pan = DeviceInstanceSpec {
        node_id: NodeId(1),
        path: "test.zones_pan".into(),
        spec: zones_dev.spec(),
        param_values: vec![(atk_idx, 1.0)],
        asset_path: None,
        plugin_bundle_id: None,
        patch: None,
        extra: Some(Box::new(DeviceExtraSpec {
            zones: vec![
                SampleZoneSpec {
                    path: wav_path.to_string_lossy().into_owned(),
                    pan: -0.8,
                    root_midi: 60.0,
                    lokey: 60,
                    hikey: 60,
                    ..SampleZoneSpec::default()
                },
                SampleZoneSpec {
                    path: wav_path.to_string_lossy().into_owned(),
                    pan: 0.8,
                    root_midi: 62.0,
                    lokey: 62,
                    hikey: 62,
                    ..SampleZoneSpec::default()
                },
            ],
            ..DeviceExtraSpec::default()
        })),
        voice_mode: Default::default(),
    };
    let mut k_pan = instantiate_kernel(&inst_pan, SR).expect("instantiate zones pan");
    let zeros = vec![0.0_f32; 8192];
    let (l60, r60) = render(
        k_pan.as_mut(),
        &zeros,
        &zeros,
        &[(
            0,
            GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 60.0,
                velocity: 1.0,
            },
        )],
    );
    assert!(
        rms(&l60[1024..]) > rms(&r60[1024..]) * 4.0,
        "zone pan=-0.8 must lean strongly left: L={:.4}, R={:.4}",
        rms(&l60[1024..]),
        rms(&r60[1024..])
    );

    let mut k_pan2 = instantiate_kernel(&inst_pan, SR).expect("instantiate zones pan 2");
    let (l62, r62) = render(
        k_pan2.as_mut(),
        &zeros,
        &zeros,
        &[(
            0,
            GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(2),
                pitch_midi: 62.0,
                velocity: 1.0,
            },
        )],
    );
    assert!(
        rms(&r62[1024..]) > rms(&l62[1024..]) * 4.0,
        "zone pan=+0.8 must lean strongly right: L={:.4}, R={:.4}",
        rms(&l62[1024..]),
        rms(&r62[1024..])
    );

    // 2. Extended attack_ms = 1200 ms on sampler.zones (must still be rising past 500 ms!).
    let inst_atk = DeviceInstanceSpec {
        node_id: NodeId(1),
        path: "test.zones_attack".into(),
        spec: zones_dev.spec(),
        param_values: vec![(atk_idx, 1200.0)],
        asset_path: None,
        plugin_bundle_id: None,
        patch: None,
        extra: Some(Box::new(DeviceExtraSpec {
            zones: vec![SampleZoneSpec {
                path: wav_path.to_string_lossy().into_owned(),
                root_midi: 60.0,
                ..SampleZoneSpec::default()
            }],
            ..DeviceExtraSpec::default()
        })),
        voice_mode: Default::default(),
    };
    let mut k_atk = instantiate_kernel(&inst_atk, SR).expect("instantiate zones 1200ms");
    let n_frames = (1.5 * f64::from(SR)) as usize;
    let silence = vec![0.0_f32; n_frames];
    let (al, _) = render(
        k_atk.as_mut(),
        &silence,
        &silence,
        &[(
            0,
            GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 60.0,
                velocity: 1.0,
            },
        )],
    );
    let r_300 = rms(&al[(0.28 * f64::from(SR)) as usize..(0.32 * f64::from(SR)) as usize]);
    let r_700 = rms(&al[(0.68 * f64::from(SR)) as usize..(0.72 * f64::from(SR)) as usize]);
    let r_1350 = rms(&al[(1.30 * f64::from(SR)) as usize..(1.40 * f64::from(SR)) as usize]);
    assert!(
        r_300 < r_700 * 0.6 && r_700 < r_1350 * 0.72,
        "sampler.zones attack_ms=1200ms did not ramp smoothly past 500ms: r300={r_300:.4}, r700={r_700:.4}, r1350={r_1350:.4}"
    );

    // 3. Extended attack_ms = 1200 ms on sampler.sfz.
    let sfz_path = dir.path().join("pad.sfz");
    std::fs::write(&sfz_path, "<region> sample=tone.wav pitch_keycenter=60\n").expect("write sfz");
    let sfz_dev = builtin_device("sampler.sfz").unwrap();
    let (sfz_atk_idx, _) = sfz_dev.param("attack_ms").unwrap();
    let inst_sfz = DeviceInstanceSpec {
        node_id: NodeId(1),
        path: "test.sfz_attack".into(),
        spec: sfz_dev.spec(),
        param_values: vec![(sfz_atk_idx, 1200.0)],
        asset_path: Some(sfz_path.to_string_lossy().into_owned()),
        plugin_bundle_id: None,
        patch: None,
        extra: None,
        voice_mode: Default::default(),
    };
    let mut k_sfz = instantiate_kernel(&inst_sfz, SR).expect("instantiate sfz 1200ms");
    let (sl, _) = render(
        k_sfz.as_mut(),
        &silence,
        &silence,
        &[(
            0,
            GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 60.0,
                velocity: 1.0,
            },
        )],
    );
    let sr_300 = rms(&sl[(0.28 * f64::from(SR)) as usize..(0.32 * f64::from(SR)) as usize]);
    let sr_700 = rms(&sl[(0.68 * f64::from(SR)) as usize..(0.72 * f64::from(SR)) as usize]);
    let sr_1350 = rms(&sl[(1.30 * f64::from(SR)) as usize..(1.40 * f64::from(SR)) as usize]);
    assert!(
        sr_300 < sr_700 * 0.6 && sr_700 < sr_1350 * 0.72,
        "sampler.sfz attack_ms=1200ms did not ramp smoothly past 500ms: r300={sr_300:.4}, r700={sr_700:.4}, r1350={sr_1350:.4}"
    );

    // Silence unused imports warning if NodeId/ParamIdx aren't needed directly.
    let _ = (NodeId(0), ParamIdx(0));
}

#[test]
fn fx_stage_mid_dominates_side_across_upper_mid_and_presence() {
    // Regression for broadband direct ITD phase inversion: off-center seats must NOT
    // cancel Mid (L+R) and invert S>M across 1.5–7 kHz on a correlated mono source.
    let n = 16_384usize;
    let mut imp = vec![0.0_f32; n];
    imp[64] = 1.0;

    let mut planner = FftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(n);

    for (label, sx, sy) in [
        ("solo_center_left", -0.20_f32, 0.14_f32),
        ("front_section_left", -0.60_f32, 0.22_f32),
        ("front_section_right", 0.58_f32, 0.26_f32),
    ] {
        let mut stage = make_device(
            "fx.stage",
            &[
                ("stage_x", sx),
                ("stage_y", sy),
                ("room_size", 1.05),
                ("spot_mix", 0.48),
                ("tree_mix", 0.62),
                ("outrigger_mix", 0.30),
                ("early_mix", 0.22),
                ("hall_mix", 0.0),
                ("damping", 0.46),
                ("width", 0.96),
            ],
        );
        let (ol, or) = render(stage.as_mut(), &imp, &imp, &[]);

        let mut mid_buf: Vec<Complex<f64>> = ol
            .iter()
            .zip(&or)
            .map(|(&l, &r)| Complex::new(0.5 * f64::from(l + r), 0.0))
            .collect();
        let mut side_buf: Vec<Complex<f64>> = ol
            .iter()
            .zip(&or)
            .map(|(&l, &r)| Complex::new(0.5 * f64::from(l - r), 0.0))
            .collect();
        fft.process(&mut mid_buf);
        fft.process(&mut side_buf);

        for (lo, hi, max_s_minus_m_db) in [
            (1500.0_f64, 4000.0_f64, -1.5_f64),
            (4000.0_f64, 7000.0_f64, -1.5_f64),
        ] {
            let mut m_e = 0.0_f64;
            let mut s_e = 0.0_f64;
            for k in 1..(n / 2) {
                let f = k as f64 * f64::from(SR) / n as f64;
                if f >= lo && f < hi {
                    m_e += mid_buf[k].norm_sqr();
                    s_e += side_buf[k].norm_sqr();
                }
            }
            let s_minus_m_db = 10.0 * ((s_e + 1e-18) / (m_e + 1e-18)).log10();
            assert!(
                s_minus_m_db <= max_s_minus_m_db,
                "fx.stage {label} (sx={sx}) S-M in {lo}..{hi} Hz = {s_minus_m_db:+.2} dB (expected <= {max_s_minus_m_db:+.2} dB)"
            );
        }
    }
}
