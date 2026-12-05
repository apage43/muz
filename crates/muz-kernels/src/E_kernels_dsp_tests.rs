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
    let mut k = instantiate_kernel(&device("fx.stutter", &[(4, 0.85), (6, 1.)]), RATE);
    let x = sine(48_000, 110., 0.5);
    let y = render(&mut *k, &[], &x, &x);
    for ch in &y {
        assert!(
            ch.iter().zip(&x).all(|(a, b)| a.to_bits() == b.to_bits()),
            "inactive stutter must pass dry audio bit-exactly"
        );
    }

    let mut k = instantiate_kernel(&device("fx.stutter", &[(4, 0.85), (6, 1.)]), RATE);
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
