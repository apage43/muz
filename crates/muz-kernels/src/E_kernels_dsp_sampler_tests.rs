//! Synthetic sampler tests: transposition aliasing, expression lanes, keyswitches, legato joins.
use super::E_kernels_dsp_tests::{RATE, render, sine, tone_level};
use super::*;
use muz_types::*;
use std::path::Path;

pub(crate) fn note_on(offset: u32, slot: u16, pitch: f64) -> GestureEvent {
    GestureEvent {
        sample_offset: offset,
        kind: GestureKind::NoteOn {
            voice_slot: slot,
            voicing_id: DefId(1),
            tone_id: DefId(u64::from(slot) + 1),
            pitch_midi: pitch,
            velocity: 1.,
        },
    }
}

pub(crate) fn note_off(offset: u32, slot: u16) -> GestureEvent {
    GestureEvent {
        sample_offset: offset,
        kind: GestureKind::NoteOff {
            voice_slot: slot,
            tone_id: DefId(u64::from(slot) + 1),
            release_velocity: 0.,
        },
    }
}

pub(crate) fn play(k: &mut dyn AudioKernel, frames: usize, events: &[GestureEvent]) -> Vec<f32> {
    let silent = vec![0.; frames];
    let [l, _] = render(k, events, &silent, &silent);
    l
}

pub(crate) fn write_sine(dir: &Path, name: &str, hz: f32, seconds: f32) {
    let x = sine((RATE as f32 * seconds) as usize, hz, 0.5);
    write_wav_stereo(&dir.join(name), RATE, &x, &x).unwrap();
}

/// Level of the alias a 15 kHz recording folds to (18 kHz) when played an octave up, relative
/// to the level of a 5 kHz recording played an octave up (10 kHz, well inside the passband).
fn octave_up_alias_db(make: impl Fn(&Path, &str) -> Box<dyn AudioKernel>) -> f64 {
    let dir = tempfile::tempdir().unwrap();
    write_sine(dir.path(), "high.wav", 15_000., 1.);
    write_sine(dir.path(), "low.wav", 5_000., 1.);
    let level = |name: &str, hz: f64| {
        let mut k = make(dir.path(), name);
        let y = play(&mut *k, 16_384, &[note_on(0, 0, 72.)]);
        tone_level(&y[2_048..], hz)
    };
    let passband = level("low.wav", 10_000.);
    assert!(passband > 0.1, "octave-up 5 kHz tone missing ({passband})");
    20. * (level("high.wav", 18_000.) / passband).log10()
}

#[test]
fn E_kernels_dsp_sfz_octave_up_does_not_alias() {
    let alias = octave_up_alias_db(|dir, name| {
        let text = format!("<region> sample={name} pitch_keycenter=60");
        Box::new(SfzKernel::from_text(NodeId(1), RATE, &text, dir).unwrap())
    });
    assert!(alias < -60., "sfz alias at {alias:.1} dB");
}

#[test]
fn E_kernels_dsp_zone_sampler_octave_up_does_not_alias() {
    let alias = octave_up_alias_db(|dir, name| {
        let spec = SampleZoneSpec {
            path: dir.join(name).to_string_lossy().into_owned(),
            root_midi: 60.,
            ..Default::default()
        };
        Box::new(SampleZoneKernel::new(NodeId(1), RATE, vec![spec]).unwrap())
    });
    assert!(alias < -60., "zone alias at {alias:.1} dB");
}

#[test]
fn E_kernels_dsp_unity_and_downward_playback_is_unchanged() {
    // At or below the native pitch the four-tap Catmull-Rom read is used bit for bit.
    let dir = tempfile::tempdir().unwrap();
    let x: Vec<f32> = (0..4_000)
        .map(|i| ((i * 37) % 101) as f32 / 101. - 0.5)
        .collect();
    write_wav_stereo(&dir.path().join("n.wav"), RATE, &x, &x).unwrap();
    let mut k = SfzKernel::from_text(NodeId(1), RATE, "<region> sample=n.wav", dir.path()).unwrap();
    let y = play(&mut k, 512, &[note_on(0, 0, 60.)]);
    assert_eq!(&y[..512], &x[..512]);
    let mut k = SfzKernel::from_text(NodeId(1), RATE, "<region> sample=n.wav", dir.path()).unwrap();
    let y = play(&mut k, 512, &[note_on(0, 0, 55.)]);
    let step = 2f64.powf(-5. / 12.);
    for (n, &v) in y.iter().enumerate().skip(1).take(200) {
        let expected = samples::interpolate(n as f64 * step, x.len(), None, |i| [x[i]; 2])[0];
        assert!((v - expected).abs() < 1e-6, "frame {n}: {v} vs {expected}");
    }
}
