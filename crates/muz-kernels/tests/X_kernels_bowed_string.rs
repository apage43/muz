#![allow(non_snake_case)]
//! The modeled bowed string sounds the pitch it is asked for, up to the top
//! of the register, and its tone does not depend on the renderer's tone ids.

use muz_kernels::*;
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::{devices::param::synth_string_instrument as bs, *};

const RATE: u32 = 48_000;
const BLOCK: usize = 256;

fn kernel(params: &[(usize, f32)]) -> Box<dyn AudioKernel> {
    let spec = DeviceInstanceSpec {
        node_id: NodeId(5),
        path: "strings.dev".into(),
        spec: builtin_device_spec(bs::TYPE_ID).unwrap(),
        param_values: params
            .iter()
            .map(|&(i, v)| (ParamIdx(i as u16), v))
            .collect(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    };
    instantiate_kernel(&spec, RATE).unwrap()
}

fn on(frame: u32, slot: u16, tone: u64, pitch: f64) -> GestureEvent {
    GestureEvent {
        sample_offset: frame,
        kind: GestureKind::NoteOn {
            voice_slot: slot,
            voicing_id: DefId(tone),
            tone_id: DefId(tone),
            pitch_midi: pitch,
            velocity: 0.8,
        },
    }
}

/// Mono mix of `frames` frames starting at timeline frame `start`; event
/// offsets are relative to `start`.
fn play_from(
    k: &mut dyn AudioKernel,
    start: u64,
    events: &[GestureEvent],
    frames: usize,
) -> Vec<f32> {
    k.reset(RATE);
    let mut out = Vec::with_capacity(frames);
    for b in 0..frames.div_ceil(BLOCK) {
        let mut l = vec![0.; BLOCK];
        let mut r = vec![0.; BLOCK];
        let ev: Vec<GestureEvent> = events
            .iter()
            .filter(|e| e.sample_offset as usize / BLOCK == b)
            .map(|e| GestureEvent {
                sample_offset: e.sample_offset % BLOCK as u32,
                ..*e
            })
            .collect();
        let _ = k.process(
            TransportSlice {
                start_frame: start + (b * BLOCK) as u64,
                frames: BLOCK as u32,
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
            },
            &ev,
            &mut AudioBlock {
                inputs: &[],
                sidechain: &[],
                outputs: &mut [&mut l, &mut r],
                frames: BLOCK,
            },
        );
        out.extend(l.iter().zip(&r).map(|(a, b)| 0.5 * (a + b)));
    }
    out.truncate(frames);
    out
}

fn play(k: &mut dyn AudioKernel, events: &[GestureEvent], frames: usize) -> Vec<f32> {
    play_from(k, 0, events, frames)
}

fn hz(midi: f64) -> f64 {
    440. * ((midi - 69.) / 12.).exp2()
}

/// Hann-windowed DFT magnitude of `x` at `f` Hz.
fn magnitude(x: &[f32], f: f64) -> f64 {
    let w = std::f64::consts::TAU * f / f64::from(RATE);
    let (mut re, mut im) = (0., 0.);
    for (n, &v) in x.iter().enumerate() {
        let hann = 0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / x.len() as f64).cos();
        re += f64::from(v) * hann * (w * n as f64).cos();
        im += f64::from(v) * hann * (w * n as f64).sin();
    }
    (re * re + im * im).sqrt()
}

/// The strongest frequency within `+-cents` of `around`, in 0.5-cent steps.
fn peak_hz(x: &[f32], around: f64, cents: f64) -> f64 {
    let steps = (2. * cents / 0.5) as i32;
    (0..=steps)
        .map(|i| around * ((-cents + 0.5 * f64::from(i)) / 1200.).exp2())
        .map(|f| (f, magnitude(x, f)))
        .fold((around, -1.), |best, c| if c.1 > best.1 { c } else { best })
        .0
}

fn cents(found: f64, expected: f64) -> f64 {
    1200. * (found / expected).log2()
}

/// Every note from the middle of the violin's register to B7 sounds within a few cents of its
/// pitch. The top used to stop near 3.2 kHz (G#7 and above all sounded about 3.2 kHz), and the
/// two polarizations, rotated once per round trip, split each mode by about 15 cents so that C6
/// and its neighbours sounded about 12 cents sharp.
#[test]
fn X_kernels_the_violin_plays_in_tune_to_the_top_of_its_register() {
    let mut out_of_tune = Vec::new();
    for midi in [67., 79., 84., 85., 88., 93., 96., 100.] {
        let mut k = kernel(&[(bs::FAMILY, 0.), (bs::VIBRATO_DEPTH, 0.)]);
        let x = play(k.as_mut(), &[on(0, 0, 1, midi)], 30_000);
        let error = cents(peak_hz(&x[12_000..], hz(midi), 100.), hz(midi));
        if error.abs() > 12. {
            out_of_tune.push(format!("midi {midi}: {error:+.1} cents"));
        }
    }
    assert!(
        out_of_tune.is_empty(),
        "out of tune:\n  {}",
        out_of_tune.join("\n  ")
    );
}

fn device(type_id: &str, params: &[(usize, f32)]) -> Box<dyn AudioKernel> {
    let spec = DeviceInstanceSpec {
        node_id: NodeId(6),
        path: "t.dev".into(),
        spec: builtin_device_spec(type_id).unwrap(),
        param_values: params
            .iter()
            .map(|&(i, v)| (ParamIdx(i as u16), v))
            .collect(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    };
    instantiate_kernel(&spec, RATE).unwrap()
}

/// Per-note variation (noise, ensemble jitter, detune) is seeded from what a host sees of a
/// note, its pitch and onset frame, never from the renderer's tone id: `Muz2.clap` numbers the
/// notes a host sends itself and must still sound like the render. Repeated notes still vary.
#[test]
fn X_kernels_note_variation_follows_the_onset_not_the_tone_id() {
    #[allow(clippy::type_complexity)] // a literal table of test rows
    let instruments: [(&str, Vec<(usize, f32)>, f64); 3] = [
        (bs::TYPE_ID, vec![(bs::TIER, 0.), (bs::PLAYERS, 4.)], 67.),
        ("synth.drums", vec![], 38.),
        ("synth.waveguide", vec![], 57.),
    ];
    for (type_id, params, pitch) in instruments {
        let render = |tone: u64, start: u64| {
            let mut k = device(type_id, &params);
            play_from(k.as_mut(), start, &[on(100, 0, tone, pitch)], 9_600)
        };
        let reference = render(1, 0);
        assert!(
            reference.iter().any(|v| v.abs() > 1e-3),
            "{type_id} is silent"
        );
        assert!(
            render(0x5eed_0000_0101, 0) == reference,
            "{type_id} varies with the tone id"
        );
        assert!(
            render(1, 48_000) != reference,
            "{type_id} plays every onset alike"
        );
    }
}

fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

/// At the default bow force every note of the violin's and viola's upper register speaks, in
/// tune, whatever the seed. A rotation between the two polarizations used to split each mode,
/// and undoing it at the nut left the bow unable to lock onto either half for some notes and
/// seeds: A6, B6 and C#7 on the violin and G#5 to F#6 on the viola stayed about 25 times
/// quieter than their neighbours and sounded no steady pitch.
#[test]
fn X_kernels_every_upper_note_speaks_in_tune_at_every_seed() {
    let mut failures = Vec::new();
    for (family, notes) in [(0., 84..=96), (1., 74..=86)] {
        for seed in [1., 7., 100.] {
            for midi in notes.clone() {
                let midi = f64::from(midi);
                let mut k = kernel(&[
                    (bs::TIER, 0.),
                    (bs::FAMILY, family),
                    (bs::VIBRATO_DEPTH, 0.),
                    (bs::SEED, seed),
                ]);
                let x = play(k.as_mut(), &[on(0, 0, 1, midi)], 24_000);
                let level = rms(&x[12_000..]);
                let error = cents(peak_hz(&x[12_000..], hz(midi), 60.), hz(midi));
                if level < 0.005 || error.abs() > 15. {
                    failures.push(format!(
                        "family {family}, seed {seed}, midi {midi}: rms {level:.4}, {error:+.1} cents"
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "notes that do not speak in tune:\n  {}",
        failures.join("\n  ")
    );
}
