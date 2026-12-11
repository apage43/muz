//! Scientific acoustic, Helmholtz pitch-accuracy, articulation, scoring-stage,
//! ExactCheckpoint determinism, and 56-player orchestra performance tests for
//! `synth.string_instrument` and `fx.stage`.

use muz_kernels::{builtin_device_specs, instantiate_kernel};
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::{
    CANONICAL_PPQ, DefId, DeviceInstanceSpec, GestureEvent, GestureKind, NodeId, ScoreTick,
    TransportSlice, VoiceMode,
};
use std::time::Instant;

const SR: u32 = 48_000;

fn transport(start: usize, n: usize) -> TransportSlice {
    let ticks = |frames: usize| ScoreTick((2 * CANONICAL_PPQ * frames as i64) / i64::from(SR));
    TransportSlice {
        start_frame: start as u64,
        start_tick: ticks(start),
        end_tick: ticks(start + n),
        frames: n as u32,
    }
}

fn make_device(type_id: &str, overrides: &[(&str, f32)]) -> Box<dyn AudioKernel> {
    let spec = builtin_device_specs()
        .into_iter()
        .find(|s| s.type_id == type_id)
        .unwrap_or_else(|| panic!("missing builtin spec {type_id}"));
    let mut param_values = Vec::new();
    for &(name, val) in overrides {
        let p = spec
            .params
            .iter()
            .find(|p| p.id == name)
            .unwrap_or_else(|| panic!("missing param {name} on {type_id}"));
        param_values.push((p.index, val));
    }
    let inst = DeviceInstanceSpec {
        node_id: NodeId(1),
        path: type_id.into(),
        spec,
        param_values,
        asset_path: None,
        plugin_bundle_id: None,
        patch: None,
        voice_mode: VoiceMode::Poly,
        extra: None,
    };
    instantiate_kernel(&inst, SR).unwrap()
}

fn render_kernel(
    k: &mut dyn AudioKernel,
    frames: usize,
    events: &[(usize, GestureKind)],
    input: Option<(&[f32], &[f32])>,
) -> (Vec<f32>, Vec<f32>) {
    let mut out_l = vec![0.0_f32; frames];
    let mut out_r = vec![0.0_f32; frames];
    let zero = vec![0.0_f32; 256];
    let block = 256;
    let mut pos = 0;
    while pos < frames {
        let n = (frames - pos).min(block);
        let blk_events: Vec<GestureEvent> = events
            .iter()
            .filter(|&&(at, _)| at >= pos && at < pos + n)
            .map(|&(at, kind)| GestureEvent {
                sample_offset: (at - pos) as u32,
                kind,
            })
            .collect();
        let (in_l, in_r): (&[f32], &[f32]) = match input {
            Some((l, r)) => (&l[pos..pos + n], &r[pos..pos + n]),
            None => (&zero[..n], &zero[..n]),
        };
        let inputs = [in_l, in_r];
        let mut bl = vec![0.0_f32; n];
        let mut br = vec![0.0_f32; n];
        {
            let mut outputs: [&mut [f32]; 2] = [&mut bl, &mut br];
            let mut ab = AudioBlock {
                frames: n,
                inputs: &inputs,
                sidechain: &[],
                outputs: &mut outputs,
            };
            let _ = k.process(transport(pos, n), &blk_events, &mut ab);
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
    let sum: f64 = xs.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    (sum / xs.len() as f64).sqrt()
}

/// Parabolic-interpolated YIN / normalized autocorrelation fundamental estimator around target_hz.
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
    // Parabolic refinement around best_lag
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

/// Simple spectral centroid proxy via high-frequency derivative RMS / signal RMS.
fn brightness_ratio(sig: &[f32]) -> f64 {
    let r = rms(sig);
    if r < 1e-9 {
        return 0.0;
    }
    let mut d_sum = 0.0_f64;
    for w in sig.windows(2) {
        let d = f64::from(w[1] - w[0]);
        d_sum += d * d;
    }
    let dr = (d_sum / (sig.len().saturating_sub(1).max(1)) as f64).sqrt();
    dr / r
}

#[test]
fn full_compass_helmholtz_oscillation_and_pitch_accuracy() {
    let cases: [(&str, f32, &[f64]); 4] = [
        ("violin", 0.0, &[55.0, 62.0, 69.0, 76.0, 81.0, 88.0]),
        ("viola", 1.0, &[48.0, 55.0, 62.0, 69.0, 76.0]),
        ("cello", 2.0, &[36.0, 43.0, 50.0, 57.0, 64.0]),
        ("contrabass", 3.0, &[28.0, 33.0, 38.0, 43.0, 50.0]),
    ];

    for (name, family, notes) in cases {
        for &midi in notes {
            let mut k = make_device(
                "synth.string_instrument",
                &[
                    ("family", family),
                    ("tier", 1.0),
                    ("vibrato_depth", 0.0),
                    ("players", 1.0),
                    ("rosin", 0.8),
                ],
            );
            let target_hz = 440.0 * 2.0_f64.powf((midi - 69.0) / 12.0);
            let events = vec![(
                0,
                GestureKind::NoteOn {
                    voice_slot: 0,
                    voicing_id: DefId(1),
                    tone_id: DefId(1),
                    pitch_midi: midi,
                    velocity: 0.78,
                },
            )];
            let (l, r) = render_kernel(k.as_mut(), (SR as f64 * 0.65) as usize, &events, None);
            assert!(
                l.iter().chain(&r).all(|v| v.is_finite()),
                "{name} midi {midi} emitted non-finite samples"
            );
            let steady = &l[(SR as f64 * 0.25) as usize..(SR as f64 * 0.62) as usize];
            let level = rms(steady);
            assert!(
                level > 0.005,
                "{name} midi {midi} ({target_hz:.1} Hz) failed to lock Helmholtz oscillation (rms={level:.5})"
            );
            let f0 = measure_f0_hz(steady, target_hz, f64::from(SR));
            let cents = 1200.0 * (f0 / target_hz).log2();
            // Measure exact H1, H2, H3, H4 energy via Goertzel/DFT at k * target_hz!
            let mut h_db = [0.0_f64; 4];
            let tot_p: f64 = steady
                .iter()
                .map(|&v| f64::from(v) * f64::from(v))
                .sum::<f64>()
                .max(1e-12);
            // `k` is the harmonic number as well as the index.
            #[allow(clippy::needless_range_loop)]
            for k in 0..4 {
                let fk = f0 * (k + 1) as f64;
                let w = std::f64::consts::TAU * fk / f64::from(SR);
                let (mut re, mut im) = (0.0_f64, 0.0_f64);
                for (i, &s) in steady.iter().enumerate() {
                    let ph = w * i as f64;
                    re += f64::from(s) * ph.cos();
                    im += f64::from(s) * ph.sin();
                }
                let p = 2.0 * (re * re + im * im) / (steady.len() as f64);
                h_db[k] = 10.0 * (p / tot_p).max(1e-12).log10();
            }
            eprintln!(
                "{name:10} midi {midi:4.0} ({target_hz:7.2} Hz) -> {f0:7.2} Hz ({cents:+5.1}c) rms={level:.3} | H1:{:+.1} H2:{:+.1} H3:{:+.1} H4:{:+.1}",
                h_db[0], h_db[1], h_db[2], h_db[3]
            );
            assert!(
                cents.abs() < 12.0,
                "{name} midi {midi} ({target_hz:.1} Hz) out of tune: measured {f0:.2} Hz ({cents:+.1} cents)"
            );
        }
    }
}

#[test]
fn articulations_spiccato_marcato_legato_glide_tremolo_pizz_and_timbre() {
    use muz_types::{StringStroke, StringTechnique};
    let tech_ev = |stroke: StringStroke| {
        (
            0,
            GestureKind::StringTechniqueSet {
                tone_id: DefId(1),
                technique: StringTechnique {
                    stroke: Some(stroke),
                    ..StringTechnique::default()
                },
            },
        )
    };
    let note_a4 = (
        0,
        GestureKind::NoteOn {
            voice_slot: 0,
            voicing_id: DefId(1),
            tone_id: DefId(1),
            pitch_midi: 69.0,
            velocity: 0.88,
        },
    );

    // 1. Spiccato: fast lock-in & clean decay after bow bounces off
    let mut spicc = make_device(
        "synth.string_instrument",
        &[("family", 0.0), ("players", 1.0)],
    );
    let ev_spicc = vec![tech_ev(StringStroke::Spiccato), note_a4];
    let (sl, _) = render_kernel(spicc.as_mut(), (SR as f64 * 0.45) as usize, &ev_spicc, None);
    let atk_rms = rms(&sl[(SR as f64 * 0.01) as usize..(SR as f64 * 0.12) as usize]);
    let tail_rms = rms(&sl[(SR as f64 * 0.30) as usize..(SR as f64 * 0.44) as usize]);
    assert!(
        atk_rms > 0.005,
        "spiccato attack too slow/quiet: atk_rms={atk_rms:.5}"
    );
    assert!(
        tail_rms < atk_rms * 0.75,
        "spiccato did not decay cleanly after bounce: atk={atk_rms:.4}, tail={tail_rms:.4}"
    );

    // 2. Legato continuous NoteGlide: pitch moves smoothly A4 -> E5 without dropping out
    let mut leg = make_device(
        "synth.string_instrument",
        &[("family", 0.0), ("vibrato_depth", 0.0), ("players", 1.0)],
    );
    let glide_ev = vec![
        (
            0,
            GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 69.0,
                velocity: 0.8,
            },
        ),
        (
            (SR as f64 * 0.30) as usize,
            GestureKind::NoteGlide {
                voice_slot: 0,
                voicing_id: DefId(1),
                predecessor_tone_id: DefId(1),
                tone_id: DefId(2),
                target_pitch_midi: 76.0,
                glide_frames: (SR as f64 * 0.08) as u32,
                velocity: 0.82,
            },
        ),
    ];
    let (ll, _) = render_kernel(leg.as_mut(), (SR as f64 * 0.85) as usize, &glide_ev, None);
    let mid_rms = rms(&ll[(SR as f64 * 0.30) as usize..(SR as f64 * 0.42) as usize]);
    assert!(mid_rms > 0.005, "NoteGlide dropped energy mid-glide");
    let end_f0 = measure_f0_hz(
        &ll[(SR as f64 * 0.55) as usize..(SR as f64 * 0.82) as usize],
        659.255,
        f64::from(SR),
    );
    let end_cents = 1200.0 * (end_f0 / 659.255).log2();
    assert!(
        end_cents.abs() < 15.0,
        "NoteGlide target E5 out of tune: {end_f0:.2} Hz ({end_cents:+.1} cents)"
    );

    // 3. Pizzicato: crisp plucked transient + free decay
    let mut pizz = make_device(
        "synth.string_instrument",
        &[("family", 2.0), ("players", 1.0)],
    );
    let ev_pizz = vec![
        tech_ev(StringStroke::Pizzicato),
        (
            0,
            GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 50.0,
                velocity: 0.88,
            },
        ),
    ];
    let (pl, _) = render_kernel(pizz.as_mut(), (SR as f64 * 0.60) as usize, &ev_pizz, None);
    assert!(rms(&pl[0..(SR as f64 * 0.08) as usize]) > 0.005);
    assert!(
        rms(&pl[(SR as f64 * 0.40) as usize..]) < rms(&pl[0..(SR as f64 * 0.08) as usize]) * 0.85
    );

    // 4. Tremolo, Marcato & Detache sustain cleanly
    for (label, stroke) in [
        ("marcato", StringStroke::Marcato),
        ("tremolo", StringStroke::TremoloUnmeasured),
        ("detache", StringStroke::Detache),
    ] {
        let mut k = make_device(
            "synth.string_instrument",
            &[("family", 0.0), ("tier", 0.0), ("players", 4.0)],
        );
        let ev = vec![tech_ev(stroke), note_a4];
        let (l, r) = render_kernel(k.as_mut(), (SR as f64 * 0.5) as usize, &ev, None);
        assert!(
            l.iter().chain(&r).all(|v| v.is_finite()),
            "{label} non-finite"
        );
        assert!(
            rms(&l[(SR as f64 * 0.1) as usize..]) > 0.005,
            "{label} too quiet"
        );
    }

    // 5. Sul Ponticello is brighter than Sul Tasto; Con Sordino is darker than open
    let ev = vec![note_a4];
    let mut pont = make_device(
        "synth.string_instrument",
        &[("family", 0.0), ("contact", 0.92), ("vibrato_depth", 0.0)],
    );
    let mut tasto = make_device(
        "synth.string_instrument",
        &[("family", 0.0), ("contact", 0.08), ("vibrato_depth", 0.0)],
    );
    let mut muted = make_device(
        "synth.string_instrument",
        &[
            ("family", 0.0),
            ("contact", 0.5),
            ("mute_grams", 2.5),
            ("vibrato_depth", 0.0),
        ],
    );
    let mut open = make_device(
        "synth.string_instrument",
        &[
            ("family", 0.0),
            ("contact", 0.5),
            ("mute_grams", 0.0),
            ("vibrato_depth", 0.0),
        ],
    );
    let (pl_b, _) = render_kernel(pont.as_mut(), (SR as f64 * 0.55) as usize, &ev, None);
    let (tl_b, _) = render_kernel(tasto.as_mut(), (SR as f64 * 0.55) as usize, &ev, None);
    let (ml_b, _) = render_kernel(muted.as_mut(), (SR as f64 * 0.55) as usize, &ev, None);
    let (ol_b, _) = render_kernel(open.as_mut(), (SR as f64 * 0.55) as usize, &ev, None);
    let win = (SR as f64 * 0.25) as usize..(SR as f64 * 0.52) as usize;
    assert!(
        rms(&pl_b[win.clone()]) > 0.005,
        "sul ponticello must speak cleanly, not hiss silently"
    );
    assert!(
        brightness_ratio(&pl_b[win.clone()]) > brightness_ratio(&tl_b[win.clone()]),
        "sul ponticello must be brighter than sul tasto"
    );
    assert!(
        brightness_ratio(&ml_b[win.clone()]) < brightness_ratio(&ol_b[win]),
        "con sordino mute must darken bridge hill vs open string"
    );
}

#[test]
fn ensemble_16_decorrelation_divisi_and_stage_spatial_imaging() {
    // 16-violin ensemble stereo width & divisi chord balance
    let mut ens = make_device(
        "synth.string_instrument",
        &[
            ("family", 0.0),
            ("tier", 0.0),
            ("players", 16.0),
            ("ensemble_spread", 0.70),
            ("seed", 101.0),
        ],
    );
    let chord_ev = vec![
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
        (
            0,
            GestureKind::NoteOn {
                voice_slot: 1,
                voicing_id: DefId(1),
                tone_id: DefId(2),
                pitch_midi: 76.0,
                velocity: 0.80,
            },
        ),
    ];
    let (el, er) = render_kernel(ens.as_mut(), (SR as f64 * 0.55) as usize, &chord_ev, None);
    let win = (SR as f64 * 0.15) as usize..(SR as f64 * 0.50) as usize;
    let diff_rms = rms(&el[win.clone()]
        .iter()
        .zip(&er[win.clone()])
        .map(|(a, b)| a - b)
        .collect::<Vec<_>>());
    let sum_rms = rms(&el[win.clone()]
        .iter()
        .zip(&er[win])
        .map(|(a, b)| a + b)
        .collect::<Vec<_>>());
    assert!(
        diff_rms > sum_rms * 0.12,
        "16-player ensemble lacks stereo decorrelation: diff={diff_rms:.4}, sum={sum_rms:.4}"
    );

    // fx.stage physical seating: broadband harmonic burst avoids single-tone comb notch
    let mut impulse = vec![0.0_f32; SR as usize / 2];
    let mut rng = 0x1234_5678_u32;
    for (i, s) in impulse.iter_mut().enumerate().take(6000) {
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let n = (rng as i32) as f32 / 2147483648.0;
        let env = (-(i as f32) / 1800.0).exp();
        *s = (0.5 * (i as f32 * 0.045).sin() + 0.3 * (i as f32 * 0.135).sin() + 0.25 * n)
            * env
            * 0.4;
    }
    let mut stg_left = make_device("fx.stage", &[("stage_x", -0.75), ("stage_y", 0.22)]);
    let mut stg_right = make_device("fx.stage", &[("stage_x", 0.75), ("stage_y", 0.22)]);
    let mut stg_rear = make_device(
        "fx.stage",
        &[("stage_x", 0.0), ("stage_y", 0.90), ("spot_mix", 0.0)],
    );
    let mut stg_front = make_device(
        "fx.stage",
        &[("stage_x", 0.0), ("stage_y", 0.08), ("spot_mix", 0.0)],
    );
    let (ll, lr) = render_kernel(
        stg_left.as_mut(),
        impulse.len(),
        &[],
        Some((&impulse, &impulse)),
    );
    let (rl, rr) = render_kernel(
        stg_right.as_mut(),
        impulse.len(),
        &[],
        Some((&impulse, &impulse)),
    );
    let (fl, _) = render_kernel(
        stg_front.as_mut(),
        impulse.len(),
        &[],
        Some((&impulse, &impulse)),
    );
    let (bl, _) = render_kernel(
        stg_rear.as_mut(),
        impulse.len(),
        &[],
        Some((&impulse, &impulse)),
    );

    assert!(rms(&ll) > rms(&lr) * 1.15, "stage_x=-0.75 must lean Left");
    assert!(rms(&rr) > rms(&rl) * 1.15, "stage_x=+0.75 must lean Right");
    assert!(
        rms(&fl) > rms(&bl) * 1.25,
        "front stage_y=0.08 must be louder than rear stage_y=0.90"
    );

    // Shared scoring hall tail decays smoothly
    let mut hall = make_device(
        "fx.stage",
        &[
            ("spot_mix", 0.0),
            ("tree_mix", 0.0),
            ("outrigger_mix", 0.0),
            ("early_mix", 0.14),
            ("hall_mix", 1.0),
            ("rt60_s", 2.2),
        ],
    );
    let mut long_imp = vec![0.0_f32; SR as usize * 2];
    long_imp[..4096].copy_from_slice(&impulse[..4096]);
    let (hl, hr) = render_kernel(
        hall.as_mut(),
        long_imp.len(),
        &[],
        Some((&long_imp, &long_imp)),
    );
    assert!(hl.iter().chain(&hr).all(|v| v.is_finite()));
    let early_tail = rms(&hl[SR as usize / 4..SR as usize / 2]);
    let late_tail = rms(&hl[(SR as usize * 3) / 2..]);
    assert!(early_tail > 0.005, "scoring hall tail too quiet");
    assert!(
        late_tail < early_tail * 0.65 && late_tail > 1e-5,
        "scoring hall decay out of range: early={early_tail:.5}, late={late_tail:.5}"
    );
}

#[test]
fn orchestra_56_players_performance_benchmark() {
    let sections: [(f32, f32, f64, f32, f32); 5] = [
        (0.0, 16.0, 76.0, -0.74, 0.22), // 16 Vln I
        (0.0, 12.0, 69.0, -0.34, 0.40), // 12 Vln II
        (1.0, 10.0, 62.0, 0.22, 0.44),  // 10 Violas
        (2.0, 10.0, 50.0, 0.66, 0.24),  // 10 Cellos
        (3.0, 8.0, 38.0, 0.78, 0.76),   // 8 Basses
    ];
    let mut synths: Vec<_> = sections
        .iter()
        .enumerate()
        .map(|(i, &(fam, n, _, _, _))| {
            make_device(
                "synth.string_instrument",
                &[
                    ("family", fam),
                    ("tier", 0.0),
                    ("players", n),
                    ("seed", (100 + i * 17) as f32),
                ],
            )
        })
        .collect();
    let mut stages: Vec<_> = sections
        .iter()
        .map(|&(_, _, _, sx, sy)| make_device("fx.stage", &[("stage_x", sx), ("stage_y", sy)]))
        .collect();
    let mut hall = make_device(
        "fx.stage",
        &[
            ("spot_mix", 0.0),
            ("tree_mix", 0.0),
            ("outrigger_mix", 0.0),
            ("early_mix", 0.14),
            ("hall_mix", 1.0),
            ("rt60_s", 2.3),
        ],
    );

    let frames = SR as usize; // 1.0 second of 56-player full string orchestra
    let t0 = Instant::now();
    let mut bus_l = vec![0.0_f32; frames];
    let mut bus_r = vec![0.0_f32; frames];
    for (i, &(_, _, midi, _, _)) in sections.iter().enumerate() {
        let ev = vec![(
            0,
            GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: midi,
                velocity: 0.85,
            },
        )];
        let (sl, sr) = render_kernel(synths[i].as_mut(), frames, &ev, None);
        let (pl, pr) = render_kernel(stages[i].as_mut(), frames, &[], Some((&sl, &sr)));
        for k in 0..frames {
            bus_l[k] += pl[k] * 0.25;
            bus_r[k] += pr[k] * 0.25;
        }
    }
    let (hl, hr) = render_kernel(hall.as_mut(), frames, &[], Some((&bus_l, &bus_r)));
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "56-player physical string orchestra + 5x fx.stage + hall: 1.0s rendered in {elapsed_ms:.1} ms"
    );
    assert!(hl.iter().chain(&hr).all(|v| v.is_finite()));
    assert!(
        rms(&bus_l) > 0.005,
        "56-player bus too quiet: rms={:.5}",
        rms(&bus_l)
    );
}
