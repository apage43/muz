//! Composer friction report "No slur or legato join for sampled instruments": a slur to a
//! key that another zone or region covers continues in that zone, chosen for the new note
//! as for any note, without its recorded attack and without the instrument's attack
//! envelope, while the sounding sample fades out. A glide still slides the sounding sample.
#![allow(non_snake_case)]

use muz_kernels::{SampleZoneKernel, SfzKernel, write_wav_stereo};
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::*;
use std::f32::consts::TAU;
use std::path::Path;

const RATE: u32 = 48_000;
const LOW: f32 = 440.;
const FIFTH: f32 = 659.255;
/// A partial only the upper recording has, at its own pitch.
const MARKER: f32 = 1_500.;
/// The upper recording's own attack: a burst in its first 100 ms.
const BURST: f32 = 3_000.;
/// Where the slur lands: 300 ms into the first note.
const JOIN: usize = 14_400;

fn write(dir: &Path, name: &str, f: impl Fn(f32) -> f32) {
    let x: Vec<f32> = (0..2 * RATE).map(|i| f(i as f32 / RATE as f32)).collect();
    write_wav_stereo(&dir.join(name), RATE, &x, &x).unwrap();
}

/// A low recording (440 Hz, keys up to 71) and an upper one (keys 72 and up, root 76) with
/// an attack burst, its fundamental and a marker partial.
fn recordings(dir: &Path) {
    write(dir, "low.wav", |t| 0.4 * (TAU * LOW * t).sin());
    write(dir, "high.wav", |t| {
        let burst = if t < 0.1 {
            0.5 * (TAU * BURST * t).sin()
        } else {
            0.
        };
        burst + 0.3 * (TAU * FIFTH * t).sin() + 0.2 * (TAU * MARKER * t).sin()
    });
}

fn samplers(dir: &Path) -> Vec<(&'static str, Box<dyn AudioKernel>)> {
    recordings(dir);
    let zone = |name: &str, lokey, hikey, root_midi| SampleZoneSpec {
        path: dir.join(name).to_string_lossy().into_owned(),
        lokey,
        hikey,
        root_midi,
        ..Default::default()
    };
    let mut zones = SampleZoneKernel::new(
        NodeId(1),
        RATE,
        vec![zone("low.wav", 0, 71, 69.), zone("high.wav", 72, 127, 76.)],
    )
    .unwrap();
    // A slow attack, so that a new attack would be plain to see.
    zones.configure(ParamIdx(4), 200.);
    let sfz = dir.join("pair.sfz");
    std::fs::write(
        &sfz,
        "<group> ampeg_attack=0.2 ampeg_release=0.01\n\
         <region> sample=low.wav lokey=0 hikey=71 pitch_keycenter=69\n\
         <region> sample=high.wav lokey=72 hikey=127 pitch_keycenter=76\n",
    )
    .unwrap();
    vec![
        ("sampler.zones", Box::new(zones)),
        (
            "sampler.sfz",
            Box::new(SfzKernel::from_path(NodeId(2), RATE, &sfz).unwrap()),
        ),
    ]
}

fn play(k: &mut dyn AudioKernel, frames: usize, events: &[GestureEvent]) -> Vec<f32> {
    let mut out = vec![0.; frames];
    let _ = k.process(
        TransportSlice {
            start_tick: ScoreTick(0),
            end_tick: ScoreTick(0),
            start_frame: 0,
            frames: frames as u32,
        },
        events,
        &mut AudioBlock {
            inputs: &[],
            outputs: &mut [&mut out],
            sidechain: &[],
            frames,
        },
    );
    assert!(out.iter().all(|y| y.is_finite()));
    out
}

/// Amplitude of the `hz` component of `y`.
fn level(y: &[f32], hz: f32) -> f32 {
    let (mut re, mut im) = (0f64, 0f64);
    for (n, &v) in y.iter().enumerate() {
        let phase = f64::from(TAU * hz) * n as f64 / f64::from(RATE);
        re += f64::from(v) * phase.cos();
        im -= f64::from(v) * phase.sin();
    }
    (2. * (re * re + im * im).sqrt() / y.len() as f64) as f32
}

fn slur(glide_frames: u32) -> [GestureEvent; 2] {
    [
        GestureEvent {
            sample_offset: 0,
            kind: GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 69.,
                velocity: 1.,
            },
        },
        GestureEvent {
            sample_offset: JOIN as u32,
            kind: GestureKind::NoteGlide {
                voice_slot: 0,
                voicing_id: DefId(2),
                tone_id: DefId(2),
                predecessor_tone_id: DefId(1),
                target_pitch_midi: 76.,
                glide_frames,
                velocity: 1.,
            },
        },
    ]
}

#[test]
fn W_vm_a_slur_continues_in_the_zone_of_the_new_key_without_an_attack() {
    let dir = tempfile::tempdir().unwrap();
    for (type_id, mut k) in samplers(dir.path()) {
        let y = play(&mut *k, 48_000, &slur(0));
        let ms = |m: usize| JOIN + m * 48;
        // The upper recording sounds, at its own pitch: its marker partial is there.
        let early = level(&y[ms(10)..ms(60)], MARKER);
        let late = level(&y[ms(400)..ms(450)], MARKER);
        assert!(late > 0.1, "{type_id}: upper recording missing ({late})");
        // Already at full level 10 ms in: no 200 ms attack ramp.
        assert!(early > 0.9 * late, "{type_id}: {early} vs {late}");
        // Its recorded attack burst is skipped.
        let burst = level(&y[ms(0)..ms(100)], BURST);
        assert!(burst < 0.02 * late, "{type_id}: attack burst {burst}");
        // And the first note's recording has faded out.
        let old = level(&y[ms(20)..ms(220)], LOW);
        assert!(old < 0.02, "{type_id}: first note still sounds ({old})");
    }
}

#[test]
fn W_vm_a_glide_across_zones_still_slides_the_sounding_sample() {
    let dir = tempfile::tempdir().unwrap();
    for (type_id, mut k) in samplers(dir.path()) {
        let y = play(&mut *k, 48_000, &slur(960));
        let at = JOIN + 200 * 48;
        // The first recording, slid up a fifth: no marker partial, full level at once.
        assert!(level(&y[at..at + 4_800], FIFTH) > 0.2, "{type_id}");
        assert!(level(&y[at..at + 4_800], MARKER) < 0.01, "{type_id}");
    }
}
