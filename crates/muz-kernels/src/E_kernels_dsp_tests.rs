//! Synthetic-signal tests for kernel DSP fixes: dry passes, aliasing, denormals, sampler voices.
use super::*;
use muz_types::*;

pub(crate) const RATE: u32 = 48000;

pub(crate) fn device(id: &str, params: &[(u16, f32)]) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(1),
        path: id.into(),
        spec: builtin_device_specs()
            .into_iter()
            .find(|s| s.type_id == id)
            .unwrap(),
        param_values: params.iter().map(|&(i, v)| (ParamIdx(i), v)).collect(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    }
}

pub(crate) fn set(offset: u32, param: u16, value: f32) -> GestureEvent {
    GestureEvent {
        sample_offset: offset,
        kind: GestureKind::ParamSet {
            param: ParamIdx(param),
            value,
        },
    }
}

/// Renders `left`/`right` through `k` in 256-frame blocks; events use absolute frame offsets.
pub(crate) fn render(
    k: &mut dyn AudioKernel,
    events: &[GestureEvent],
    left: &[f32],
    right: &[f32],
) -> [Vec<f32>; 2] {
    let frames = left.len();
    let mut out = [vec![0.; frames], vec![0.; frames]];
    let mut start = 0;
    while start < frames {
        let n = 256.min(frames - start);
        let block: Vec<_> = events
            .iter()
            .filter(|e| (start..start + n).contains(&(e.sample_offset as usize)))
            .map(|e| GestureEvent {
                sample_offset: e.sample_offset - start as u32,
                kind: e.kind,
            })
            .collect();
        let [l, r] = &mut out;
        k.process(
            TransportSlice {
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
                start_frame: start as u64,
                frames: n as u32,
            },
            &block,
            &mut AudioBlock {
                inputs: &[&left[start..start + n], &right[start..start + n]],
                sidechain: &[],
                outputs: &mut [&mut l[start..start + n], &mut r[start..start + n]],
                sample_rate: RATE,
                frames: n,
            },
        );
        start += n;
    }
    out
}

pub(crate) fn sine(frames: usize, hz: f32, amp: f32) -> Vec<f32> {
    (0..frames)
        .map(|i| amp * (std::f32::consts::TAU * hz * i as f32 / RATE as f32).sin())
        .collect()
}

/// Single-bin DFT magnitude (normalised so a full-scale sine reads 1) over a Hann window.
pub(crate) fn tone_level(x: &[f32], hz: f64) -> f64 {
    let n = x.len() as f64;
    let (mut re, mut im, mut wsum) = (0., 0., 0.);
    for (i, &v) in x.iter().enumerate() {
        let w = 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / n).cos();
        let phase = std::f64::consts::TAU * hz * i as f64 / f64::from(RATE);
        re += w * f64::from(v) * phase.cos();
        im += w * f64::from(v) * phase.sin();
        wsum += w;
    }
    2. * (re * re + im * im).sqrt() / wsum
}

#[test]
fn E_kernels_dsp_inactive_stutter_with_static_tape_stop_is_a_dry_null() {
    // Static tape_stop 0.85 and mix 1, active automated on for one short window only.
    let mut k = instantiate_kernel(&device("fx.stutter", &[(4, 0.85), (6, 1.)]), RATE).unwrap();
    let x = sine(48_000, 110., 0.5);
    let y = render(&mut *k, &[], &x, &x);
    for ch in &y {
        assert!(
            ch.iter().zip(&x).all(|(a, b)| a.to_bits() == b.to_bits()),
            "inactive stutter must pass dry audio bit-exactly"
        );
    }

    let mut k = instantiate_kernel(&device("fx.stutter", &[(4, 0.85), (6, 1.)]), RATE).unwrap();
    let mut x = sine(96_000, 110., 0.5);
    x[60_000..].fill(0.);
    let y = render(&mut *k, &[set(20_000, 0, 1.), set(24_000, 0, 0.)], &x, &x);
    // Once the release crossfade has finished, the output is the dry input again.
    let fade = (0.004 * RATE as f32) as usize + 1;
    assert!(
        y[0][24_000 + fade..]
            .iter()
            .zip(&x[24_000 + fade..])
            .all(|(a, b)| a.to_bits() == b.to_bits())
    );
    // Nothing buffered bleeds into the silent tail.
    assert!(y[0][60_000..].iter().all(|&v| v == 0.));
}

fn subnormal(v: f32) -> bool {
    v != 0. && v.abs() < f32::MIN_POSITIVE
}

#[test]
fn E_kernels_dsp_reverb_keeps_stereo_input_sides() {
    let frames = 4_800;
    let mut impulse = vec![0.; frames];
    impulse[0] = 1.;
    let silent = vec![0.; frames];
    let energy = |x: &[f32]| x.iter().map(|v| v * v).sum::<f32>();
    let render_side = |left: bool| {
        let mut k = instantiate_kernel(&device("fx.reverb", &[(2, 1.), (5, 1.)]), RATE).unwrap();
        if left {
            render(&mut *k, &[], &impulse, &silent)
        } else {
            render(&mut *k, &[], &silent, &impulse)
        }
    };
    let [ll, lr] = render_side(true);
    let [rl, rr] = render_side(false);
    // A one-sided source reaches its own side first and loudest in the first 100 ms.
    assert!(
        energy(&ll) > 2. * energy(&lr),
        "{} {}",
        energy(&ll),
        energy(&lr)
    );
    assert!(
        energy(&rr) > 2. * energy(&rl),
        "{} {}",
        energy(&rr),
        energy(&rl)
    );
}

#[test]
fn E_kernels_dsp_reverb_tail_never_goes_subnormal_and_falls_asleep() {
    let frames = RATE as usize * 12;
    let mut x = vec![0.; frames];
    x[0] = 1.;
    let mut k = instantiate_kernel(&device("fx.reverb", &[(0, 0.9), (2, 1.)]), RATE).unwrap();
    let y = render(&mut *k, &[], &x, &x);
    for ch in &y {
        assert!(ch[..RATE as usize].iter().any(|v| v.abs() > 1e-3));
        assert!(
            !ch.iter().copied().any(subnormal),
            "subnormal reverb output"
        );
        // The silence fast path has taken over well before the end.
        assert!(ch[frames - RATE as usize..].iter().all(|&v| v == 0.));
    }
    let mut blob = vec![0; k.snapshot_byte_len()];
    k.write_snapshot(RATE, &mut blob).unwrap();
    // A sleeping reverb wakes on new input.
    let mut again = vec![0.; 9_600];
    again[0] = 0.5;
    let woke = render(&mut *k, &[], &again, &again);
    assert!(woke[0].iter().any(|v| v.abs() > 1e-3));
    // And a restored sleeping reverb wakes identically.
    let mut restored =
        instantiate_kernel(&device("fx.reverb", &[(0, 0.9), (2, 1.)]), RATE).unwrap();
    restored.read_snapshot(RATE, &blob).unwrap();
    assert_eq!(render(&mut *restored, &[], &again, &again), woke);
}

#[test]
fn E_kernels_dsp_reverb_silence_fast_path_matches_per_sample_path() {
    let frames = RATE as usize * 8;
    let mut x = sine(frames, 220., 0.3);
    x[RATE as usize / 4..].fill(0.);
    let x2: Vec<f32> = x.iter().map(|v| -0.5 * v).collect();
    let mut fast = instantiate_kernel(&device("fx.reverb", &[(2, 0.5)]), RATE).unwrap();
    let a = render(&mut *fast, &[], &x, &x2);
    // An event in every block forces the per-sample path throughout.
    let events: Vec<_> = (0..frames)
        .step_by(256)
        .map(|i| set(i as u32, 2, 0.5))
        .collect();
    let mut slow = instantiate_kernel(&device("fx.reverb", &[(2, 0.5)]), RATE).unwrap();
    let b = render(&mut *slow, &events, &x, &x2);
    assert!(a[0][frames - 256..].iter().all(|&v| v == 0.));
    assert_eq!(a, b);
}

/// The pre-fix `fx.amp_crunch`: linear interpolation up to 4x, drop-sample decimation down.
fn legacy_crunch(x: &[f32], drive: f32, tone_hz: f32) -> Vec<f32> {
    let rate = RATE as f32;
    let blend = -(-std::f32::consts::TAU * (tone_hz / (rate * 4.)).clamp(0.00001, 0.11)).exp_m1();
    let (mut last, mut tone) = (0., 0.);
    x.iter()
        .map(|&v| {
            for step in 1..=4 {
                let input = last + (v - last) * step as f32 * 0.25;
                tone += blend * ((drive * input).tanh() - tone);
            }
            last = v;
            tone
        })
        .collect()
}

/// Largest in-band alias of a driven 5 kHz tone relative to its fundamental, in dB.
/// Harmonics at 35, 45, 55 and 65 kHz fold to 13, 3, 7 and 17 kHz at 48 kHz.
fn worst_alias_db(y: &[f32]) -> f64 {
    let fundamental = tone_level(y, 5_000.);
    let alias = [3_000., 7_000., 13_000., 17_000.]
        .iter()
        .map(|&hz| tone_level(y, hz))
        .fold(0., f64::max);
    20. * (alias / fundamental).log10()
}

#[test]
fn E_kernels_dsp_amp_crunch_oversampling_rejects_aliases() {
    let (drive, tone_hz) = (8., 20_000.);
    let x = sine(16_384, 5_000., 0.8);
    let mut k = instantiate_kernel(
        &device("fx.amp_crunch", &[(0, drive), (1, tone_hz), (2, 0.)]),
        RATE,
    )
    .unwrap();
    let [y, _] = render(&mut *k, &[], &x, &x);
    let settled = &y[1_024..];
    let legacy = legacy_crunch(&x, drive, tone_hz);
    let (new_db, old_db) = (worst_alias_db(settled), worst_alias_db(&legacy[1_024..]));
    assert!(
        new_db < -70.,
        "aliases at {new_db:.1} dB (legacy {old_db:.1} dB)"
    );
    assert!(
        new_db < old_db - 30.,
        "aliases at {new_db:.1} dB (legacy {old_db:.1} dB)"
    );
    // The 5 kHz fundamental itself passes the half-band filters essentially untouched.
    assert!(tone_level(settled, 5_000.) > 0.5 * tone_level(&legacy[1_024..], 5_000.));
}

#[test]
fn E_kernels_dsp_amp_crunch_reports_its_filter_latency() {
    let mut k = instantiate_kernel(
        &device("fx.amp_crunch", &[(0, 0.1), (1, 20_000.), (2, 0.)]),
        RATE,
    )
    .unwrap();
    let mut x = vec![0.; 256];
    x[0] = 1.;
    let [y, _] = render(&mut *k, &[], &x, &x);
    let peak = (0..y.len())
        .max_by(|&a, &b| y[a].abs().total_cmp(&y[b].abs()))
        .unwrap();
    assert_eq!(k.latency_frames(), 24);
    assert!((24..=25).contains(&peak), "impulse peak at {peak}");
    // Once the filters drain, silence takes the settled fast path and the snapshot round-trips.
    let silent = vec![0.; 1_024];
    assert!(
        render(&mut *k, &[], &silent, &silent)[0][256..]
            .iter()
            .all(|&v| v == 0.)
    );
}

#[test]
fn E_kernels_dsp_inactive_stutter_ignores_every_shaping_parameter() {
    // Reversed, negative-rate, fully stopped, with feedback and a partial mix: still dry.
    let params = [(2, -2.), (3, 1.), (4, 1.), (5, 0.9), (6, 0.6)];
    let mut k = instantiate_kernel(&device("fx.stutter", &params), RATE).unwrap();
    let mut x = sine(72_000, 330., 0.5);
    let x2: Vec<f32> = x.iter().map(|v| -0.25 * v).collect();
    let y = render(&mut *k, &[], &x, &x2);
    assert_eq!(y, [x.clone(), x2.clone()]);
    // A held slice released under a full tape stop fades into dry, then nothing replays.
    let mut k = instantiate_kernel(&device("fx.stutter", &params), RATE).unwrap();
    x[40_000..].fill(0.);
    let y = render(&mut *k, &[set(10_000, 0, 1.), set(20_000, 0, 0.)], &x, &x);
    let fade = (0.004 * RATE as f32) as usize + 1;
    assert_eq!(&y[0][20_000 + fade..], &x[20_000 + fade..]);
    assert!(y[1][40_000..].iter().all(|&v| v == 0.));
}
