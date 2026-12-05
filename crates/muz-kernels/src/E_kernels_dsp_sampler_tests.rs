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

fn keyswitch(offset: u32, key: u8) -> GestureEvent {
    GestureEvent {
        sample_offset: offset,
        kind: GestureKind::Keyswitch { key },
    }
}

/// A keyswitch master in the common shape: one `<global>` per articulation carrying the switch
/// opcodes, then an `#include` of a stand-alone articulation program with its own `<control>`
/// and `<group>` headers. Articulations are sines at 440, 660 and 880 Hz.
fn keyswitch_program(dir: &Path, staccato_extra: &str) -> std::path::PathBuf {
    let articulations = [
        ("Sustain", 440., "c2"),
        ("Legato", 660., "c#2"),
        ("Staccato", 880., "d2"),
    ];
    let mut master = String::new();
    for (name, hz, key) in articulations {
        write_sine(dir, &format!("{name}.wav"), hz, 1.);
        let extra = if name == "Staccato" {
            staccato_extra
        } else {
            ""
        };
        std::fs::write(
            dir.join(format!("{name}.sfz")),
            format!(
                "// articulation\n<control>\nlabel_cc1=Dynamics\nset_cc1=96\n\n<group>\n\
                 loop_mode=no_loop\nampeg_release=0.05\n{extra}\n<region>\nsample={name}.wav\n\
                 lokey=48\nhikey=84\npitch_keycenter=69\n"
            ),
        )
        .unwrap();
        master.push_str(&format!(
            "<global>\nsw_default=c2\nsw_lokey=c2\nsw_hikey=d#2\nsw_last={key}\nsw_label={name}\n\n\
             #include \"{name}.sfz\"\n\n"
        ));
    }
    let path = dir.join("Solo KS.sfz");
    std::fs::write(&path, master).unwrap();
    path
}

#[test]
fn E_kernels_dsp_sfz_keyswitch_program_selects_each_articulation() {
    let dir = tempfile::tempdir().unwrap();
    let path = keyswitch_program(dir.path(), "");
    let mut k = SfzKernel::from_path(NodeId(1), RATE, &path).unwrap();
    assert_eq!(
        k.keyswitches(),
        [
            (36, Some("Sustain")),
            (37, Some("Legato")),
            (38, Some("Staccato"))
        ]
    );
    assert_eq!(k.default_keyswitch(), Some(36));
    let hz = [440., 660., 880.];
    let mut frame = 0;
    // No keyswitch yet plays `sw_default`; each declared key then selects only its articulation.
    for (n, ks) in [None, Some(37), Some(38), Some(36)].into_iter().enumerate() {
        let slot = n as u16;
        let mut events: Vec<_> = ks.map(|key| keyswitch(0, key)).into_iter().collect();
        events.push(note_on(0, slot, 69.));
        events.push(note_off(9_000, slot));
        let silent = vec![0.; 14_400];
        let [y, _] = render(&mut k, &events, &silent, &silent);
        frame += y.len();
        let levels = hz.map(|f| tone_level(&y[512..8_704], f));
        let expected = [0, 1, 2, 0][n];
        assert!(
            levels[expected] > 0.05,
            "ks {ks:?}: {levels:?} at frame {frame}"
        );
        for (i, &level) in levels.iter().enumerate() {
            if i != expected {
                assert!(level < 0.01 * levels[expected], "ks {ks:?}: {levels:?}");
            }
        }
    }
}

#[test]
fn E_kernels_dsp_sfz_malformed_line_names_its_file_and_line() {
    // One stray token (an opcode missing its `=`) in one included articulation used to fail the
    // whole keyswitch program with a bare "invalid data", which the host rendered as silence.
    let dir = tempfile::tempdir().unwrap();
    let path = keyswitch_program(dir.path(), "volume-1");
    let err = SfzKernel::from_path(NodeId(1), RATE, &path).err().unwrap();
    let parse = err
        .get_ref()
        .and_then(|e| e.downcast_ref::<SfzParseError>())
        .unwrap_or_else(|| panic!("untyped error: {err}"));
    assert_eq!(parse.kind, SfzParseErrorKind::MalformedLine);
    assert!(parse.path.as_ref().unwrap().ends_with("Staccato.sfz"));
    assert_eq!((parse.line, parse.text.as_str()), (9, "volume-1"));
    assert!(err.to_string().contains("Staccato.sfz:9"), "{err}");
}

#[test]
fn E_kernels_dsp_sfz_parse_errors_are_located() {
    let dir = tempfile::tempdir().unwrap();
    let kind = |text: &str| {
        let err = SfzKernel::from_text(NodeId(1), RATE, text, dir.path())
            .err()
            .unwrap();
        let parse = err
            .get_ref()
            .and_then(|e| e.downcast_ref::<SfzParseError>())
            .cloned();
        parse.map(|p| (p.kind, p.line))
    };
    use SfzParseErrorKind::*;
    assert_eq!(kind("<region>\nlokey=1"), Some((MissingSample, 1)));
    assert_eq!(
        kind("\n<region> sample=$MISSING.wav"),
        Some((UndefinedDefine, 2))
    );
    assert_eq!(kind("#include \"nope.sfz\""), Some((IncludeNotFound, 1)));
    assert_eq!(kind("<control> set_cc1=loud"), Some((BadValue, 1)));
    assert_eq!(
        kind("<region> sample=a.wav\n/* open"),
        Some((UnterminatedComment, 2))
    );
}
