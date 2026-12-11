#![allow(non_snake_case)]
//! The modeled bowed string: per-note keyswitches and expression lanes, glide targets and
//! register stability.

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

fn at(frame: u32, kind: GestureKind) -> GestureEvent {
    GestureEvent {
        sample_offset: frame,
        kind,
    }
}

fn on(frame: u32, slot: u16, tone: u64, pitch: f64) -> GestureEvent {
    at(
        frame,
        GestureKind::NoteOn {
            voice_slot: slot,
            voicing_id: DefId(tone),
            tone_id: DefId(tone),
            pitch_midi: pitch,
            velocity: 0.8,
        },
    )
}

fn off(frame: u32, slot: u16, tone: u64) -> GestureEvent {
    at(
        frame,
        GestureKind::NoteOff {
            voice_slot: slot,
            tone_id: DefId(tone),
            release_velocity: 0.,
        },
    )
}

/// Mono mix of `frames` frames; event offsets are absolute.
fn play(k: &mut dyn AudioKernel, events: &[GestureEvent], frames: usize) -> Vec<f32> {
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
                start_frame: (b * BLOCK) as u64,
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

/// Peak DFT magnitude within +-2% of `hz`.
fn band(x: &[f32], hz: f64) -> f64 {
    (-8..=8)
        .map(|i| {
            let f = hz * (1. + 0.0025 * f64::from(i));
            let w = std::f64::consts::TAU * f / f64::from(RATE);
            let (mut re, mut im) = (0., 0.);
            for (n, &v) in x.iter().enumerate() {
                let hann = 0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / x.len() as f64).cos();
                re += f64::from(v) * hann * (w * n as f64).cos();
                im += f64::from(v) * hann * (w * n as f64).sin();
            }
            (re * re + im * im).sqrt()
        })
        .fold(0., f64::max)
}

fn hz(midi: f64) -> f64 {
    440. * ((midi - 69.) / 12.).exp2()
}

/// Energy in the odd harmonics of `f0` over the energy in the even ones. A string that sounds
/// its fundamental has both; one that has jumped up an octave has no odd harmonics.
fn odd_even(x: &[f32], f0: f64) -> f64 {
    let sum = |ks: [f64; 3]| -> f64 {
        ks.iter()
            .filter(|&&k| k * f0 < 0.45 * f64::from(RATE))
            .map(|&k| band(x, k * f0).powi(2))
            .sum()
    };
    (sum([1., 3., 5.]) / sum([2., 4., 6.]).max(1e-18)).sqrt()
}

fn glide(
    frame: u32,
    slot: u16,
    predecessor: u64,
    tone: u64,
    target: f64,
    frames: u32,
) -> GestureEvent {
    at(
        frame,
        GestureKind::NoteGlide {
            voice_slot: slot,
            voicing_id: DefId(tone),
            tone_id: DefId(tone),
            predecessor_tone_id: DefId(predecessor),
            target_pitch_midi: target,
            glide_frames: frames,
            velocity: 0.8,
        },
    )
}

fn lane(frame: u32, slot: u16, lane: u16, value: f32) -> GestureEvent {
    at(
        frame,
        GestureKind::VoiceExpression {
            voice_slot: slot,
            param: ParamIdx(lane),
            value,
        },
    )
}

const VOLUME: u16 = 0;
const PRESSURE: u16 = 7;

/// An octave-high string has almost no odd-harmonic energy (< 0.05); a bowed fundamental
/// retains substantial odd-harmonic energy even over strong H2 body resonances.
const FUNDAMENTAL: f64 = 0.15;

fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

#[test]
fn W_kernels_bowed_string_keeps_its_fundamental_across_the_register() {
    let mut octave_high = Vec::new();
    for players in [1., 4.] {
        for (color, pressure) in [(0.25, None), (0.5, None), (0.85, None), (0.5, Some(0.2))] {
            for midi in [60., 72., 79., 84., 88., 92., 96.] {
                let mut k = kernel(&[
                    (bs::TIER, 0.),
                    (bs::PLAYERS, players),
                    (bs::COLOR, color),
                    (bs::VIBRATO_DEPTH, 0.),
                ]);
                let mut events = vec![on(0, 0, 1, midi)];
                events.extend(pressure.map(|v| lane(0, 0, PRESSURE, v)));
                let x = play(k.as_mut(), &events, 24_000);
                let r = odd_even(&x[12_000..], hz(midi));
                if r < FUNDAMENTAL {
                    octave_high.push(format!(
                        "players {players}, color {color}, pressure {pressure:?}, midi {midi}: {r:.3}"
                    ));
                }
            }
        }
    }
    assert!(
        octave_high.is_empty(),
        "notes sounding their octave:\n  {}",
        octave_high.join("\n  ")
    );
}

/// The same in the upper register of every family, across contact points,
/// pressures, strokes and bow weights.
#[test]
fn W_kernels_every_string_family_keeps_its_fundamental_up_high() {
    let families: [(f32, [f64; 4]); 4] = [
        (0., [81., 86., 91., 96.]),
        (1., [72., 76., 81., 86.]),
        (2., [62., 67., 72., 76.]),
        (3., [43., 48., 52., 55.]),
    ];
    let mut octave_high = Vec::new();
    for (family, notes) in families {
        for (contact, pressure, color) in [
            (0.15, None, 0.5),
            (0.85, None, 0.5),
            (0.5, Some(0.5), 0.5),
            (0.5, None, 0.25),
            (0.5, None, 0.8),
        ] {
            for midi in notes {
                let mut k = kernel(&[
                    (bs::TIER, 0.),
                    (bs::FAMILY, family),
                    (bs::CONTACT, contact),
                    (bs::COLOR, color),
                    (bs::VIBRATO_DEPTH, 0.),
                ]);
                let mut events = vec![on(0, 0, 1, midi)];
                events.extend(pressure.map(|v| lane(0, 0, PRESSURE, v)));
                let x = play(k.as_mut(), &events, 24_000);
                let r = odd_even(&x[12_000..], hz(midi));
                if r < FUNDAMENTAL || rms(&x[12_000..]) < 1e-4 {
                    octave_high.push(format!(
                        "family {family}, contact {contact}, pressure {pressure:?}, \
                         color {color}, midi {midi}: {r:.3} (rms {:.5})",
                        rms(&x[12_000..])
                    ));
                }
            }
        }
    }
    assert!(
        octave_high.is_empty(),
        "notes sounding their octave (or silent):\n  {}",
        octave_high.join("\n  ")
    );
}

#[test]
fn W_kernels_bowed_string_glides_settle_on_the_target_fundamental() {
    let mut octave_high = Vec::new();
    for players in [1., 4.] {
        for color in [0.35, 0.5] {
            for (from, to) in [(67., 79.), (72., 84.), (76., 88.), (84., 76.), (79., 91.)] {
                let mut k = kernel(&[
                    (bs::TIER, 0.),
                    (bs::PLAYERS, players),
                    (bs::COLOR, color),
                    (bs::VIBRATO_DEPTH, 0.),
                ]);
                let events = [on(0, 0, 1, from), glide(12_000, 0, 1, 2, to, 2_400)];
                let x = play(k.as_mut(), &events, 36_000);
                let r = odd_even(&x[22_000..], hz(to));
                if r < FUNDAMENTAL {
                    octave_high.push(format!(
                        "players {players}, color {color}, {from} -> {to}: {r:.3}"
                    ));
                }
            }
        }
    }
    assert!(
        octave_high.is_empty(),
        "glides settling on the octave:\n  {}",
        octave_high.join("\n  ")
    );
}

const PIZZICATO: u8 = 28;
const SECOND: u32 = 24_000;

/// Level of the note struck at [`SECOND`], half a second into it.
fn second_note_level(events: &[GestureEvent]) -> f64 {
    let mut k = kernel(&[(bs::VIBRATO_DEPTH, 0.)]);
    let x = play(k.as_mut(), events, 60_000);
    rms(&x[SECOND as usize + 20_000..SECOND as usize + 30_000])
}

#[test]
fn W_kernels_bowed_string_keyswitch_belongs_to_its_note() {
    let ks = |frame| at(frame, GestureKind::Keyswitch { key: PIZZICATO });
    let legato = second_note_level(&[on(SECOND, 1, 2, 67.)]);
    // A note's own keyswitch: the note after it is bowed again (the `articulation` param).
    let after_own = second_note_level(&[
        ks(0),
        on(0, 0, 1, 60.),
        off(12_000, 0, 1),
        on(SECOND, 1, 2, 67.),
    ]);
    // A note that takes its own keyswitch is plucked: its sustain dies away.
    let own = second_note_level(&[ks(SECOND), on(SECOND, 1, 2, 67.)]);
    // A keyswitch sent on its own latches for later notes.
    let latched = second_note_level(&[ks(100), on(SECOND, 1, 2, 67.)]);
    assert!(legato > 1e-3, "bowed reference level {legato}");
    assert!(
        after_own > 0.5 * legato,
        "the previous note's keyswitch carried over: {after_own} vs bowed {legato}"
    );
    assert!(own < 0.2 * legato, "own pizzicato {own} vs bowed {legato}");
    assert!(
        latched < 0.2 * legato,
        "latched pizzicato {latched} vs bowed {legato}"
    );
}

#[test]
fn W_kernels_bowed_string_expression_lanes_belong_to_their_note() {
    let plain = second_note_level(&[on(SECOND, 0, 2, 67.)]);
    let after_normal =
        second_note_level(&[on(0, 0, 1, 60.), off(12_000, 0, 1), on(SECOND, 0, 2, 67.)]);
    // The first note is played quietly through its own volume lane; the second sets none.
    let after_soft = second_note_level(&[
        on(0, 0, 1, 60.),
        lane(0, 0, VOLUME, 0.1),
        off(12_000, 0, 1),
        on(SECOND, 0, 2, 67.),
    ]);
    // Lanes sent just before their note, in the same frame, still belong to it.
    let soft_first = second_note_level(&[lane(SECOND, 0, VOLUME, 0.1), on(SECOND, 0, 2, 67.)]);
    let soft_after = second_note_level(&[on(SECOND, 0, 2, 67.), lane(SECOND, 0, VOLUME, 0.1)]);
    assert!(
        (after_soft / after_normal - 1.).abs() < 0.05,
        "the previous note's expression carried over: {after_soft} vs {after_normal}"
    );
    assert!(
        soft_after < 0.3 * plain,
        "soft lane {soft_after} vs {plain}"
    );
    assert!(
        (soft_first / soft_after - 1.).abs() < 0.05,
        "a lane sent before its note in the same frame was dropped: {soft_first} vs {soft_after}"
    );
}
